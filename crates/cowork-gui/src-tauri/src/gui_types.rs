// GUI-specific data types for enhanced functionality
use serde::{Deserialize, Serialize};

// ============================================================================
// HITL confirmation / UI persistence contracts
// ============================================================================

/// How long a confirmation gate stays answerable before it pauses the round.
pub const INPUT_REQUEST_TIMEOUT_SECS: u64 = 900;

/// A confirmation request that must survive a webview reload.
///
/// `status` is a UI/persistence label only (`pending` / `answered` / `timeout`
/// / `cancelled` / `orphaned` / `dismissed`). The domain `IterationStatus`
/// enum is intentionally left untouched: on disk a cancelled round is always
/// `Paused`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PendingInputRecord {
    pub request_id: String,
    pub iteration_id: Option<String>,
    pub stage_name: Option<String>,
    pub prompt: String,
    pub options: Vec<cowork_core::interaction::InputOption>,
    pub created_at: String,
    pub expires_at: String,
    pub timeout_seconds: u64,
    pub timeout_action: String,
    pub timeout_hint: String,
    pub recovery_hint: String,
    pub status: String,
}

/// Outcome of `submit_input_response`.
///
/// `delivered: false` is a normal, non-error outcome: the request was already
/// answered, timed out, or belongs to a previous process. The caller must keep
/// the user's text and show `message` instead of silently discarding it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct SubmitInputResult {
    pub delivered: bool,
    pub status: String,
    pub message: String,
}

// ============================================================================
// Iteration Artifacts
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IterationArtifacts {
    pub iteration_id: String,
    pub idea: Option<String>,
    pub requirements: Option<String>, // Simplified to markdown string
    pub design: Option<String>,       // Simplified to markdown string
    pub plan: Option<String>,         // Simplified to markdown string
    pub code_files: Vec<FileInfo>,
    pub check_report: Option<String>,
    pub delivery_report: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    pub language: Option<String>,
    pub modified_at: Option<String>,
}

// ============================================================================
// Preview
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewInfo {
    pub url: String,
    pub port: u16,
    pub status: PreviewStatus,
    pub project_type: ProjectType,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewStatus {
    Running,
    Stopped,
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectType {
    Html,
    React,
    Vue,
    Angular,
    Static,
    Unknown,
}

// ============================================================================
// Project Runner
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    pub status: RunStatus,
    pub process_id: Option<u32>,
    pub command: Option<String>,

    // Fullstack support
    pub frontend_pid: Option<u32>,
    pub backend_pid: Option<u32>,
    pub frontend_url: Option<String>,
    pub backend_url: Option<String>,
    pub is_fullstack: bool,
}

impl Default for RunInfo {
    fn default() -> Self {
        Self {
            status: RunStatus::Stopped,
            process_id: None,
            command: None,
            frontend_pid: None,
            backend_pid: None,
            frontend_url: None,
            backend_url: None,
            is_fullstack: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Running,
    Stopped,
    Failed(String),
    Success,
}

// ============================================================================
// File Tree
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileTreeNode {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub children: Option<Vec<FileTreeNode>>,
    pub is_expanded: bool,
    pub language: Option<String>,
}

// ============================================================================
// File Operations
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileReadResult {
    pub content: String,
    pub offset: u64,
    pub total_size: u64,
    pub is_partial: bool,
}

// ============================================================================
// Code Formatting
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatResult {
    pub formatted_files: Vec<String>,
    pub errors: Vec<String>,
    pub success: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatterAvailability {
    pub prettier: bool,
    pub rustfmt: bool,
}

// ============================================================================
// Project Templates
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectTemplate {
    pub id: String,
    pub name: String,
    pub description: String,
    pub category: String,
    pub technology_stack: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub is_built_in: bool,
    pub files: Vec<TemplateFile>,
    pub config: TemplateConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateFile {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub is_binary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateConfig {
    pub variables: Vec<TemplateVariable>,
    pub post_creation_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateVariable {
    pub name: String,
    pub description: String,
    pub default_value: String,
    pub required: bool,
}

// ============================================================================
// Project Runtime Info
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRuntimeInfo {
    pub has_frontend: bool,
    pub has_backend: bool,
    pub preview_url: Option<String>,
    pub frontend_port: Option<u16>,
    pub backend_port: Option<u16>,
    pub start_command: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // C03-03/12: the 900s timeout and the submit-result field names are
    // contracts shared with the frontend; a rename silently breaks recovery.
    #[test]
    fn confirmation_contracts_are_stable() {
        assert_eq!(INPUT_REQUEST_TIMEOUT_SECS, 900);

        let value = serde_json::to_value(SubmitInputResult {
            delivered: false,
            status: "answered".to_string(),
            message: "该请求已提交过".to_string(),
        })
        .unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["delivered", "message", "status"]);
        assert_eq!(object["delivered"], serde_json::json!(false));
    }
}
