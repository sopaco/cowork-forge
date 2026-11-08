// Tools module - adk-rust Tool implementations
//
// Includes a tool notification system that broadcasts tool calls to the GUI

use adk_core::AdkError;
use serde_json::Value;
use std::sync::RwLock;
use std::sync::LazyLock;

static CURRENT_AGENT_NAME: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new(String::new()));

pub fn set_current_agent_name(name: &str) {
    if let Ok(mut guard) = CURRENT_AGENT_NAME.write() {
        *guard = name.to_string();
    }
}

fn get_current_agent_name() -> String {
    CURRENT_AGENT_NAME.read().map(|g| g.clone()).unwrap_or_default()
}

// Helper functions for safe parameter extraction
/// Safely get a required string parameter from args
pub fn get_required_string_param<'a>(args: &'a Value, key: &str) -> Result<&'a str, AdkError> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| AdkError::tool(format!("Missing required parameter: {}", key)))
}

/// Safely get an optional string parameter from args
pub fn get_optional_string_param(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Safely get a required array parameter from args
pub fn get_required_array_param<'a>(args: &'a Value, key: &str) -> Result<&'a Vec<Value>, AdkError> {
    args.get(key)
        .and_then(|v| v.as_array())
        .ok_or_else(|| AdkError::tool(format!("Missing required parameter: {}", key)))
}

/// Resolve the current iteration workspace directory.
///
/// All filesystem-facing tools MUST operate inside this directory. Using the
/// process CWD instead silently targets the wrong project: the agent would
/// edit/read/test the framework's own repository rather than the iteration
/// workspace it is supposed to be building.
pub fn current_workspace_dir() -> Result<std::path::PathBuf, AdkError> {
    let iteration_id = crate::persistence::get_iteration_id().ok_or_else(|| {
        AdkError::tool(
            "Iteration ID not set. Filesystem tools require an active iteration.".to_string(),
        )
    })?;

    let workspace = crate::persistence::IterationStore::new()
        .workspace_path(&iteration_id)
        .map_err(|e| AdkError::tool(format!("Failed to resolve workspace path: {}", e)))?;

    std::fs::create_dir_all(&workspace)
        .map_err(|e| AdkError::tool(format!("Failed to create workspace: {}", e)))?;

    Ok(workspace)
}

/// Truncate command/tool output while keeping both the head and the tail.
///
/// Build and test output is unbounded. Feeding it back verbatim blows up the
/// context window and buries the actual error; dropping the tail loses the
/// compiler error. Keeping both ends is the compromise every coding agent uses.
pub fn truncate_tool_output(text: &str, max_chars: usize, tail_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max_chars {
        return (text.to_string(), false);
    }

    let tail_budget = tail_chars.min(max_chars / 2);
    let head_budget = max_chars.saturating_sub(tail_budget);

    let head: String = text.chars().take(head_budget).collect();
    let tail: String = text
        .chars()
        .skip(total.saturating_sub(tail_budget))
        .collect();

    (
        format!(
            "{}\n\n...[{} characters omitted]...\n\n{}",
            head,
            total - head_budget - tail_budget,
            tail
        ),
        true,
    )
}

// ============================================================================
// Tool Notification System
// ============================================================================

/// Type alias for tool notification callback
type ToolNotifyFn = Box<dyn Fn(&str, &Value, bool, &str, &str) + Send + Sync>;

/// Global tool notification callback storage
static TOOL_NOTIFIER: RwLock<Option<ToolNotifyFn>> = RwLock::new(None);

/// Set the global tool notification callback
/// This should be called once at application startup (GUI backend)
pub fn set_tool_notify_callback<F>(callback: F)
where
    F: Fn(&str, &Value, bool, &str, &str) + Send + Sync + 'static,
{
    let mut guard = TOOL_NOTIFIER.write().unwrap();
    *guard = Some(Box::new(callback));
}

/// Notify about a tool call (call this before tool execution)
pub fn notify_tool_call(tool_name: &str, args: &Value) {
    let agent_name = get_current_agent_name();
    let args_str = if args.is_object() {
        let keys: Vec<&str> = args.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        format!("{:?}", keys)
    } else {
        args.to_string()
    };
    tracing::debug!("🔧 [{}] Tool call: {} {}", agent_name, tool_name, args_str);

    if let Ok(guard) = TOOL_NOTIFIER.read() {
        if let Some(ref callback) = *guard {
            callback(tool_name, args, true, "", &agent_name);
        }
    }
}

/// Notify about a tool result (call this after tool execution)
pub fn notify_tool_result(tool_name: &str, result: &Result<Value, AdkError>) {
    let agent_name = get_current_agent_name();
    match result {
        Ok(v) => {
            let preview = if v.is_object() {
                let keys: Vec<&str> = v.as_object().unwrap().keys().map(|s| s.as_str()).collect();
                format!("{:?}", keys)
            } else if v.is_string() {
                let s = v.as_str().unwrap_or("");
                if s.chars().count() > 50 {
                    format!("{}...", s.chars().take(50).collect::<String>())
                } else {
                    s.to_string()
                }
            } else {
                v.to_string()
            };
            tracing::debug!("✓ [{}] Tool result: {} -> {}", agent_name, tool_name, preview);
        }
        Err(e) => tracing::warn!("✗ [{}] Tool result: {} - error: {}", agent_name, tool_name, e),
    }

    if let Ok(guard) = TOOL_NOTIFIER.read() {
        if let Some(ref callback) = *guard {
            let success = result.is_ok();
            let result_str = match result {
                Ok(v) => v.to_string(),
                Err(e) => e.to_string(),
            };
            callback(tool_name, &Value::Null, success, &result_str, &agent_name);
        }
    }
}

// ============================================================================
// NotifiedTool — wraps a tool so its call/result are always visible
// ============================================================================

/// Wrap any ADK tool with `notify_tool_call` / `notify_tool_result`.
///
/// Some tools come from external crates (`adk_tool::ExitLoopTool`) and cannot
/// be instrumented at their source. The wrapper forwards every trait method
/// unchanged and only adds the two notifications around `execute`, so the
/// wrapped tool's behaviour is bit-for-bit identical.
pub struct NotifiedTool<T: adk_tool::Tool> {
    inner: T,
    tool_name: &'static str,
}

impl<T: adk_tool::Tool> NotifiedTool<T> {
    pub fn new(inner: T, tool_name: &'static str) -> Self {
        Self { inner, tool_name }
    }
}

#[async_trait::async_trait]
impl<T: adk_tool::Tool> adk_tool::Tool for NotifiedTool<T> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> Option<Value> {
        self.inner.parameters_schema()
    }

    fn declaration(&self) -> Value {
        self.inner.declaration()
    }

    fn enhanced_description(&self) -> String {
        self.inner.enhanced_description()
    }

    fn is_long_running(&self) -> bool {
        self.inner.is_long_running()
    }

    fn is_builtin(&self) -> bool {
        self.inner.is_builtin()
    }

    fn response_schema(&self) -> Option<Value> {
        self.inner.response_schema()
    }

    fn required_scopes(&self) -> &[&str] {
        self.inner.required_scopes()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }

    fn is_agent_delegation(&self) -> bool {
        self.inner.is_agent_delegation()
    }

    async fn execute(
        &self,
        ctx: std::sync::Arc<dyn adk_tool::ToolContext>,
        args: Value,
    ) -> adk_core::Result<Value> {
        notify_tool_call(self.tool_name, &args);
        let result = self.inner.execute(ctx, args).await;
        notify_tool_result(self.tool_name, &result);
        result
    }
}

// Core tools
pub mod file_tools;
pub mod hitl_content_tools;
pub mod test_lint_tools;
pub mod search_tools;

// Data operation tools
pub mod data_tools;

// Validation tools
pub mod validation_tools;

// Control tools
pub mod control_tools;

// Artifact tools
pub mod artifact_tools;

// Load artifact tools
pub mod load_artifacts;

// Deployment tools
pub mod deployment_tools;

// Control tools
pub mod goto_stage_tool;
pub mod memory_tools;

// Knowledge generation tools
pub mod knowledge_tools;

// Project Manager Agent tools
pub mod pm_tools;
pub mod idea_tools;

// Legacy Project Analyzer tools
pub mod legacy_project_analyzer_tools;

// MCP (Model Context Protocol) tools - remote MCP server integration
pub mod mcp_tools;

// Re-exports
pub use file_tools::*;
pub use hitl_content_tools::*;
pub use test_lint_tools::*;
pub use search_tools::*;
pub use data_tools::*;
pub use validation_tools::*;
pub use control_tools::*;
pub use artifact_tools::*;
pub use load_artifacts::*;
pub use deployment_tools::*;
pub use goto_stage_tool::*;
pub use memory_tools::*;
pub use knowledge_tools::*;
pub use pm_tools::*;
pub use idea_tools::*;
pub use legacy_project_analyzer_tools::*;
pub use mcp_tools::*;