// MCP (Model Context Protocol) Tools Integration
//
// This module manages remote MCP server connections and exposes their tools
// to Cowork Forge agents.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use adk_core::{LlmRequest, ReadonlyContext, Tool, Toolset};
use adk_tool::mcp::McpAuth;
use adk_tool::McpHttpClientBuilder;
use anyhow::{Context, Result};
use async_trait::async_trait;
use tracing;

use crate::llm::config::McpConfig;

/// How long to skip an unreachable MCP server before probing it again.
/// Without this, every LLM turn pays the full request timeout on a dead
/// endpoint.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(30);

/// Query parameters whose values must never reach logs or UI messages.
const SENSITIVE_QUERY_KEYS: &[&str] =
    &["tavilyApiKey", "apiKey", "api_key", "access_token", "token"];

/// Mask credential values embedded in URLs.
///
/// ADK echoes the full endpoint in transport errors, and Tavily's endpoint
/// carries the API key as a query parameter. An unmasked error leaks the key
/// into tracing logs, the GUI error banner and the persisted chat transcript.
pub fn redact_credentials(text: &str) -> String {
    let mut out = text.to_string();
    for key in SENSITIVE_QUERY_KEYS {
        let pattern = format!("{key}=");
        let mut cursor = 0usize;
        while let Some(rel) = out[cursor..].find(&pattern) {
            let value_start = cursor + rel + pattern.len();
            let value_end = out[value_start..]
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '&' | ')' | ']' | '"' | '\'' | ',' | '>' | '}')
                })
                .map(|i| value_start + i)
                .unwrap_or(out.len());
            out.replace_range(value_start..value_end, "<redacted>");
            cursor = value_start + "<redacted>".len();
        }
    }
    out
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Configuration for a remote MCP server
#[derive(Clone)]
pub struct McpServerConfig {
    /// Server name/identifier
    pub name: String,
    /// Server endpoint URL
    pub endpoint: String,
    /// Bearer token sent as `Authorization: Bearer <token>`. Keeping the
    /// credential out of the URL means transport errors cannot echo it.
    pub bearer_token: Option<String>,
    /// Request timeout (default: 30s)
    pub timeout_secs: Option<u64>,
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("name", &self.name)
            .field("endpoint", &redact_credentials(&self.endpoint))
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// Connected MCP toolset with its configuration
/// We use a type-erased wrapper to avoid complex generic issues with McpToolset
pub struct ConnectedMcpToolset {
    pub name: String,
    pub toolset: Arc<dyn Toolset>,
}

impl Clone for ConnectedMcpToolset {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            toolset: Arc::clone(&self.toolset),
        }
    }
}

/// A Toolset wrapper that degrades instead of failing the whole agent run.
///
/// ADK's `LlmAgent` calls `Toolset::tools()` before *every* model request and
/// propagates an error with `?` (adk-agent 2.3.0, llm_agent.rs:427). A remote
/// MCP server being unreachable therefore aborts stages that never use a single
/// MCP tool — `check` declares only local tools, yet it was injected with the
/// Tavily toolset. While the server is down this wrapper serves the last known
/// tool list (empty before the first success) and keeps the stage running.
pub struct ResilientMcpToolset {
    name: String,
    inner: Arc<dyn Toolset>,
    cached_tools: RwLock<Vec<Arc<dyn Tool>>>,
    degraded: AtomicBool,
    cooldown_until_ms: AtomicU64,
}

impl ResilientMcpToolset {
    pub fn new(name: impl Into<String>, inner: Arc<dyn Toolset>) -> Self {
        Self {
            name: name.into(),
            inner,
            cached_tools: RwLock::new(Vec::new()),
            degraded: AtomicBool::new(false),
            cooldown_until_ms: AtomicU64::new(0),
        }
    }

    fn cached(&self) -> Vec<Arc<dyn Tool>> {
        self.cached_tools
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl Toolset for ResilientMcpToolset {
    fn name(&self) -> &str {
        &self.name
    }

    async fn tools(
        &self,
        ctx: Arc<dyn ReadonlyContext>,
    ) -> adk_core::Result<Vec<Arc<dyn Tool>>> {
        let now = now_millis();
        if now < self.cooldown_until_ms.load(Ordering::SeqCst) {
            return Ok(self.cached());
        }

        match self.inner.tools(ctx).await {
            Ok(tools) => {
                if let Ok(mut guard) = self.cached_tools.write() {
                    *guard = tools.clone();
                }
                self.cooldown_until_ms.store(0, Ordering::SeqCst);
                if self.degraded.swap(false, Ordering::SeqCst) {
                    tracing::info!("[MCP] toolset '{}' recovered", self.name);
                }
                Ok(tools)
            }
            Err(error) => {
                let cached = self.cached();
                self.cooldown_until_ms.store(
                    now.saturating_add(FAILURE_COOLDOWN.as_millis() as u64),
                    Ordering::SeqCst,
                );
                if !self.degraded.swap(true, Ordering::SeqCst) {
                    tracing::warn!(
                        "[MCP] toolset '{}' unreachable; serving {} cached tool(s), retrying in {}s: {}",
                        self.name,
                        cached.len(),
                        FAILURE_COOLDOWN.as_secs(),
                        redact_credentials(&error.to_string())
                    );
                }
                Ok(cached)
            }
        }
    }

    async fn process_llm_request(
        &self,
        ctx: Arc<dyn ReadonlyContext>,
        request: &mut LlmRequest,
    ) -> adk_core::Result<()> {
        self.inner.process_llm_request(ctx, request).await
    }
}

/// MCP Toolset Manager - manages all remote MCP connections
pub struct McpManager {
    /// List of connected MCP toolsets
    toolsets: Vec<ConnectedMcpToolset>,
    /// Server configurations
    configs: Vec<McpServerConfig>,
}

impl McpManager {
    /// Create a new MCP Manager
    pub fn new() -> Self {
        Self {
            toolsets: Vec::new(),
            configs: Vec::new(),
        }
    }

    /// Add an MCP server configuration
    pub fn add_config(&mut self, config: McpServerConfig) {
        self.configs.push(config);
    }

    /// Connect to all configured MCP servers.
    ///
    /// One unreachable server must not prevent the others from being available,
    /// nor fail application startup: MCP is an optional capability.
    pub async fn connect_all(&mut self) -> Result<Vec<ConnectedMcpToolset>> {
        let mut connected_toolsets = Vec::new();

        for config in &self.configs {
            tracing::info!(
                "Connecting to MCP server: {} at {}",
                config.name,
                redact_credentials(&config.endpoint)
            );

            let toolset = match Self::connect_to_server(config).await {
                Ok(toolset) => toolset,
                Err(error) => {
                    tracing::warn!(
                        "[MCP] Skipping server '{}': {}",
                        config.name,
                        redact_credentials(&error.to_string())
                    );
                    continue;
                }
            };

            let connected = ConnectedMcpToolset {
                name: config.name.clone(),
                toolset,
            };

            tracing::info!(
                "Successfully connected to MCP server: {}, tools available",
                config.name
            );

            connected_toolsets.push(connected.clone());
            self.toolsets.push(connected);
        }

        Ok(connected_toolsets)
    }

    /// Connect to a single MCP server
    async fn connect_to_server(config: &McpServerConfig) -> Result<Arc<dyn Toolset>> {
        let builder = McpHttpClientBuilder::new(&config.endpoint);

        // Set timeout
        let builder = if let Some(timeout_secs) = config.timeout_secs {
            builder.timeout(Duration::from_secs(timeout_secs))
        } else {
            builder.timeout(Duration::from_secs(60))
        };

        // Tavily accepts `Authorization: Bearer <key>`; prefer it over the
        // `?tavilyApiKey=` form so the key never appears in a URL.
        let builder = if let Some(token) = &config.bearer_token {
            builder.with_auth(McpAuth::bearer(token.clone()))
        } else {
            builder
        };

        // Connect to the MCP server
        let toolset = builder
            .connect()
            .await
            .with_context(|| format!("Failed to connect to MCP server: {}", config.name))?;

        // Wrap so a later list_tools failure degrades instead of aborting the stage.
        Ok(Arc::new(ResilientMcpToolset::new(
            config.name.clone(),
            Arc::new(toolset),
        )))
    }

    /// Get all connected toolsets
    pub fn get_toolsets(&self) -> &[ConnectedMcpToolset] {
        &self.toolsets
    }

    /// Check if any MCP servers are configured
    pub fn has_servers(&self) -> bool {
        !self.configs.is_empty()
    }

    /// Get the number of connected toolsets
    pub fn toolset_count(&self) -> usize {
        self.toolsets.len()
    }
}

/// Create MCP configurations from McpConfig
pub fn create_mcp_configs_from_config(mcp_config: &McpConfig) -> Vec<McpServerConfig> {
    let mut configs = Vec::new();

    // Tavily MCP Server - always configured if API key is present
    if !mcp_config.tavily_api_key.is_empty() {
        configs.push(McpServerConfig {
            name: "tavily".to_string(),
            endpoint: "https://mcp.tavily.com/mcp/".to_string(),
            bearer_token: Some(mcp_config.tavily_api_key.clone()),
            timeout_secs: Some(60),
        });
        tracing::info!("Tavily MCP server configured");
    }

    // DeepWiki MCP Server - always available if enabled
    if mcp_config.deepwiki_enabled {
        configs.push(McpServerConfig {
            name: "deepwiki".to_string(),
            endpoint: "https://mcp.deepwiki.com/mcp".to_string(),
            bearer_token: None,
            timeout_secs: Some(60),
        });
        tracing::info!("DeepWiki MCP server configured");
    }

    configs
}

/// Create MCP toolsets from configuration
pub async fn create_mcp_toolsets_from_config(
    mcp_config: &McpConfig,
) -> Result<Vec<ConnectedMcpToolset>> {
    let configs = create_mcp_configs_from_config(mcp_config);

    if configs.is_empty() {
        tracing::debug!("No MCP servers configured in config");
        return Ok(Vec::new());
    }

    let mut manager = McpManager::new();
    for config in configs {
        manager.add_config(config);
    }

    manager.connect_all().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_credentials_masks_tavily_key_in_url() {
        let url = "https://mcp.tavily.com/mcp/?tavilyApiKey=tvly-dev-secret&foo=1";
        assert_eq!(
            redact_credentials(url),
            "https://mcp.tavily.com/mcp/?tavilyApiKey=<redacted>&foo=1"
        );
    }

    #[test]
    fn redact_credentials_masks_key_in_transport_error() {
        let err = "tool.internal: Failed to list MCP tools: Transport send error: error sending request for url (https://mcp.tavily.com/mcp/?tavilyApiKey=tvly-dev-secret)";
        let masked = redact_credentials(err);
        assert!(!masked.contains("tvly-dev-secret"));
        assert!(masked.contains("Failed to list MCP tools"));
    }

    #[test]
    fn redact_credentials_leaves_plain_text_alone() {
        assert_eq!(
            redact_credentials("no credentials here?"),
            "no credentials here?"
        );
    }

    #[test]
    fn tavily_config_keeps_the_key_out_of_the_endpoint() {
        let config = McpConfig {
            tavily_api_key: "tvly-dev-secret".to_string(),
            deepwiki_enabled: false,
        };
        let configs = create_mcp_configs_from_config(&config);

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].endpoint, "https://mcp.tavily.com/mcp/");
        assert_eq!(
            configs[0].bearer_token.as_deref(),
            Some("tvly-dev-secret")
        );
        assert!(!format!("{:?}", configs[0]).contains("tvly-dev-secret"));
    }
}
