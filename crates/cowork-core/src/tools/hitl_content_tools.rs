// HITL tools (content-based) using InteractiveBackend
use adk_core::{Tool, ToolContext};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use once_cell::sync::Lazy;

use crate::interaction::{InteractiveBackend, InputOption, InputResponse, MessageLevel};

// Global InteractiveBackend for HITL tools
static INTERACTION_BACKEND: Lazy<Mutex<Option<Arc<dyn InteractiveBackend + Send + Sync>>>> = 
    Lazy::new(|| Mutex::new(None));

/// Set the global InteractiveBackend
pub fn set_interaction_backend(backend: Arc<dyn InteractiveBackend + Send + Sync>) {
    *INTERACTION_BACKEND.lock().unwrap() = Some(backend);
}

/// Get the global InteractiveBackend
pub(crate) fn get_interaction_backend() -> Option<Arc<dyn InteractiveBackend + Send + Sync>> {
    INTERACTION_BACKEND.lock().unwrap().clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend that answers without touching the terminal.
    struct SilentBackend;

    #[async_trait]
    impl InteractiveBackend for SilentBackend {
        async fn show_message(&self, _level: MessageLevel, _content: String) {}

        async fn request_input(
            &self,
            _prompt: &str,
            _options: Vec<InputOption>,
            _initial_content: Option<String>,
        ) -> anyhow::Result<InputResponse> {
            Ok(InputResponse::Text("pass".to_string()))
        }

        async fn show_progress(&self, _task_id: String, _progress: crate::interaction::ProgressInfo) {}

        async fn submit_response(&self, _request_id: String, _response: String) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// The HITL tools resolve the backend through a process-wide slot. If a
    /// stage never registers one, every call fails with "InteractiveBackend not
    /// set" and the actor's mandatory review step is silently skipped.
    #[tokio::test]
    async fn registered_backend_is_visible_to_hitl_tools() {
        let backend: Arc<dyn InteractiveBackend + Send + Sync> = Arc::new(SilentBackend);
        set_interaction_backend(backend.clone());

        let resolved = get_interaction_backend().expect("backend must be registered");
        assert!(
            Arc::ptr_eq(&resolved, &backend),
            "the registered backend must be the one the tools resolve"
        );

        let response = resolved
            .request_input("review", Vec::new(), None)
            .await
            .expect("request_input must succeed");
        assert!(matches!(response, InputResponse::Text(_)));
    }

    // --- C01-09: bounded HITL content preview ------------------------------

    #[test]
    fn preview_content_marks_lines_omitted_beyond_cap() {
        let content = (1..=250)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let preview = preview_content(&content, 200);

        assert!(preview.contains("line-1"), "first line must be visible");
        assert!(preview.contains("line-200"), "line 200 must be visible");
        assert!(!preview.contains("line-201"), "line 201 must be dropped");
        assert!(
            preview.contains("已省略 50 行，共 250 行"),
            "omission must be stated with an exact count, got: {preview}"
        );
    }

    #[test]
    fn preview_content_keeps_short_content_verbatim() {
        let content = "alpha\nbeta\ngamma";
        let preview = preview_content(content, 200);
        assert_eq!(preview, content);
        assert!(!preview.contains("已省略"));
    }
}

/// Build a bounded preview of the content shown at a HITL review gate.
///
/// The old 15-line cap silently hid almost all of a real artifact, so the
/// reviewer was effectively approving something they could not read. Show up
/// to `max_lines` lines and always state how much was omitted, so the user
/// knows to open the artifact itself when the preview is truncated.
///
/// This is purely presentational: the response-handling semantics below
/// (pass / edit / feedback / cancel) are intentionally left untouched.
fn preview_content(content: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    let shown: Vec<&str> = lines.iter().take(max_lines).copied().collect();
    let mut text = shown.join("\n");
    if total > max_lines {
        text.push_str(&format!(
            "\n…[已省略 {} 行，共 {} 行；完整内容见 artifacts/ 下对应产物]",
            total - max_lines,
            total
        ));
    }
    text
}

/// review_and_edit_content
/// - Shows content to user
/// - Lets user choose: edit, pass, or provide feedback
/// - Returns action and content/feedback
pub struct ReviewAndEditContentTool;

#[async_trait]
impl Tool for ReviewAndEditContentTool {
    fn name(&self) -> &str {
        "review_and_edit_content"
    }

    fn description(&self) -> &str {
        "Let the user review content and choose: edit, pass, or provide feedback."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "Title shown to user"},
                "content": {"type": "string", "description": "Content to review"}
            },
            "required": ["title", "content"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let title = args["title"].as_str()
            .ok_or_else(|| adk_core::AdkError::tool("Missing required parameter: title".to_string()))?;
        let content = args["content"].as_str()
            .ok_or_else(|| adk_core::AdkError::tool("Missing required parameter: content".to_string()))?;

        // Get InteractiveBackend
        let interaction = get_interaction_backend()
            .ok_or_else(|| adk_core::AdkError::tool("InteractiveBackend not set".to_string()))?;

        // Show content to user
        interaction.show_message(
            MessageLevel::Info,
            format!("\n📝 {}\n{}\n---\n{}",
                title,
                "─".repeat(40),
                preview_content(content, 200)
            )
        ).await;

        // Request user input
        let options = vec![
            InputOption {
                id: "pass".to_string(),
                label: "✓ Pass".to_string(),
                description: Some("Continue without changes".to_string()),
            },
        ];

        let response = interaction.request_input(
            "Type 'edit' to open editor, 'pass' to continue, or provide feedback:",
            options,
            Some(content.to_string())
        ).await.map_err(|e| adk_core::AdkError::tool(format!("Input error: {}", e)))?;

        match response {
            InputResponse::Selection(id) => match id.as_str() {
                "pass" => Ok(json!({
                    "action": "pass",
                    "content": content,
                    "message": "User passed"
                })),
                _ => Ok(json!({
                    "action": "pass",
                    "content": content,
                    "message": "Unknown action"
                }))
            },
            InputResponse::Text(text) => {
                let text = text.trim();
                // Check if text looks like edited content (multiline) or feedback (short)
                if text.contains('\n') || text.len() > 100 {
                    // Assume this is edited content
                    Ok(json!({
                        "action": "edit",
                        "content": text,
                        "message": "User provided edited content"
                    }))
                } else {
                    // Assume this is feedback
                    Ok(json!({
                        "action": "feedback",
                        "feedback": text,
                        "content": content,
                        "message": "User provided feedback"
                    }))
                }
            },
            InputResponse::Cancel => Ok(json!({
                "action": "pass",
                "content": content,
                "message": "User cancelled"
            })),
        }
    }
}

/// review_with_feedback_content
/// - Shows content to user
/// - Allows edit/pass/feedback
/// - Returns edited content OR feedback text
pub struct ReviewWithFeedbackContentTool;

#[async_trait]
impl Tool for ReviewWithFeedbackContentTool {
    fn name(&self) -> &str {
        "review_with_feedback_content"
    }

    fn description(&self) -> &str {
        "Review content and allow user to: edit, pass, or provide feedback text."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "title": {"type": "string"},
                "content": {"type": "string"},
                "prompt": {"type": "string"}
            },
            "required": ["title", "content"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let title = args["title"].as_str()
            .ok_or_else(|| adk_core::AdkError::tool("Missing required parameter: title".to_string()))?;
        let content = args["content"].as_str()
            .ok_or_else(|| adk_core::AdkError::tool("Missing required parameter: content".to_string()))?;
        let default_prompt = "Type 'edit' to open editor, 'pass' to continue, or provide feedback:";
        let prompt = args.get("prompt").and_then(|v| v.as_str()).unwrap_or(default_prompt);

        // Get InteractiveBackend
        let interaction = get_interaction_backend()
            .ok_or_else(|| adk_core::AdkError::tool("InteractiveBackend not set".to_string()))?;

        // Show content to user
        interaction.show_message(
            MessageLevel::Info,
            format!("\n📝 {}\n{}\n---\n{}",
                title,
                "─".repeat(40),
                preview_content(content, 200)
            )
        ).await;

        // Request user input
        let options = vec![
            InputOption {
                id: "pass".to_string(),
                label: "✓ Pass".to_string(),
                description: Some("Continue without changes".to_string()),
            },
        ];

        let response = interaction.request_input(prompt, options, Some(content.to_string()))
            .await.map_err(|e| adk_core::AdkError::tool(format!("Input error: {}", e)))?;

        match response {
            InputResponse::Selection(id) => match id.as_str() {
                "pass" => Ok(json!({
                    "action": "pass",
                    "content": content,
                    "message": "User passed"
                })),
                _ => Ok(json!({
                    "action": "pass",
                    "content": content,
                    "message": "Unknown action"
                }))
            },
            InputResponse::Text(text) => {
                let text = text.trim();
                // Check if text looks like edited content (multiline) or feedback (short)
                if text.contains('\n') || text.len() > 100 {
                    // Assume this is edited content
                    Ok(json!({
                        "action": "edit",
                        "content": text,
                        "message": "User provided edited content"
                    }))
                } else {
                    // Assume this is feedback
                    Ok(json!({
                        "action": "feedback",
                        "feedback": text,
                        "content": content,
                        "message": "User provided feedback"
                    }))
                }
            },
            InputResponse::Cancel => Ok(json!({
                "action": "pass",
                "content": content,
                "message": "User cancelled"
            })),
        }
    }
}