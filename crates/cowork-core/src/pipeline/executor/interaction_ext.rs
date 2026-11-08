// Interaction extension traits for iteration executor

use crate::interaction::{InputOption, InputResponse, InteractionError, InteractiveBackend};

/// Confirmation action for user interaction
#[derive(Debug, Clone)]
pub enum ConfirmationAction {
    Continue,                // User confirmed to continue
    ViewArtifact,            // User wants to view the artifact
    ProvideFeedback(String), // User provided feedback for revision
    Cancel,                  // Legacy catch-all (kept for compatibility)
    /// The user actively declined / cancelled. This is a *pause*, not a failure.
    Cancelled { reason: String },
    /// The request could not be answered (timeout, dropped channel). Also a pause.
    Paused { reason: String },
}

/// Turn a raw `request_input` result into a confirmation action.
///
/// Previously every error and every unexpected response collapsed into
/// `ConfirmationAction::Cancel`, which the executor turned into `Err(..)` and
/// the GUI reported as `iteration_failed` while the iteration file said
/// `Paused`. Distinguishing an infrastructure-level `InteractionError` from a
/// deliberate user action is what makes both ends agree on the outcome.
fn classify_response(
    result: anyhow::Result<InputResponse>,
    request_id_hint: &str,
) -> ConfirmationAction {
    match result {
        Err(e) => {
            if e.downcast_ref::<InteractionError>().is_some() {
                ConfirmationAction::Paused {
                    reason: format!("{:#}", e),
                }
            } else {
                ConfirmationAction::Cancelled {
                    reason: format!("{:#}", e),
                }
            }
        }
        Ok(InputResponse::Cancel) => ConfirmationAction::Cancelled {
            reason: "user_cancelled".to_string(),
        },
        Ok(InputResponse::Selection(id)) if id == "no" => ConfirmationAction::Cancelled {
            reason: "user_declined".to_string(),
        },
        Ok(InputResponse::Selection(id)) => ConfirmationAction::Cancelled {
            reason: format!("unexpected_selection:{} (at {})", id, request_id_hint),
        },
        Ok(InputResponse::Text(_)) => ConfirmationAction::Cancelled {
            reason: format!("unexpected_text_response (at {})", request_id_hint),
        },
    }
}

/// Extension trait for InteractiveBackend to support confirmation dialogs
#[async_trait::async_trait]
pub trait InteractionExt {
    async fn request_confirmation(&self, prompt: &str) -> bool;
    async fn request_confirmation_with_artifact(&self, prompt: &str, artifact_type: &str) -> bool;
    async fn request_confirmation_with_feedback(
        &self,
        prompt: &str,
        artifact_type: &str,
    ) -> ConfirmationAction;
}

#[async_trait::async_trait]
impl InteractionExt for dyn InteractiveBackend {
    async fn request_confirmation(&self, prompt: &str) -> bool {
        let options = vec![
            InputOption {
                id: "yes".to_string(),
                label: "Continue".to_string(),
                description: Some("Proceed to next stage".to_string()),
            },
            InputOption {
                id: "no".to_string(),
                label: "Cancel".to_string(),
                description: Some("Stop the iteration".to_string()),
            },
        ];

        match self.request_input(prompt, options, None).await {
            Ok(InputResponse::Selection(id)) => id == "yes",
            Err(e) => {
                // A timeout here is a pause signal, not a silent "user said no".
                // This helper only returns bool, so log the classification while
                // keeping the historical `false` return value.
                let is_pause = e.downcast_ref::<InteractionError>().is_some();
                tracing::warn!(
                    "[InteractionExt] confirmation request failed (pause_signal={}): {:#}",
                    is_pause,
                    e
                );
                false
            }
            _ => false,
        }
    }

    async fn request_confirmation_with_artifact(&self, prompt: &str, artifact_type: &str) -> bool {
        let options = vec![
            InputOption {
                id: "yes".to_string(),
                label: "Continue".to_string(),
                description: Some("Confirm and proceed to next stage".to_string()),
            },
            InputOption {
                id: "view_artifact".to_string(),
                label: "View Artifact".to_string(),
                description: Some(format!("Open {} tab to review", artifact_type)),
            },
            InputOption {
                id: "no".to_string(),
                label: "Cancel".to_string(),
                description: Some("Stop the iteration".to_string()),
            },
        ];

        let full_prompt = format!("{}\n[ARTIFACT_TYPE:{}]", prompt, artifact_type);

        match self.request_input(&full_prompt, options, None).await {
            Ok(InputResponse::Selection(id)) => match id.as_str() {
                "yes" => true,
                "view_artifact" => {
                    let _ = self
                        .show_message(
                            crate::interaction::MessageLevel::Info,
                            format!("[VIEW_ARTIFACT:{}]", artifact_type),
                        )
                        .await;
                    false
                }
                _ => false,
            },
            Err(e) => {
                let is_pause = e.downcast_ref::<InteractionError>().is_some();
                tracing::warn!(
                    "[InteractionExt] artifact confirmation failed (pause_signal={}): {:#}",
                    is_pause,
                    e
                );
                false
            }
            _ => false,
        }
    }

    async fn request_confirmation_with_feedback(
        &self,
        prompt: &str,
        artifact_type: &str,
    ) -> ConfirmationAction {
        let options = vec![
            InputOption {
                id: "yes".to_string(),
                label: "Continue".to_string(),
                description: Some("Confirm and proceed to next stage".to_string()),
            },
            InputOption {
                id: "view_artifact".to_string(),
                label: "View Artifact".to_string(),
                description: Some(format!("Open {} tab to review", artifact_type)),
            },
            InputOption {
                id: "feedback".to_string(),
                label: "Provide Feedback".to_string(),
                description: Some("Enter feedback to regenerate".to_string()),
            },
            InputOption {
                id: "no".to_string(),
                label: "Cancel".to_string(),
                description: Some("Stop the iteration".to_string()),
            },
        ];

        let full_prompt = format!("{}\n[ARTIFACT_TYPE:{}]", prompt, artifact_type);

        // Bind the result so its error can be classified instead of being
        // swallowed by a `_ => Cancel` arm.
        let response = self.request_input(&full_prompt, options, None).await;
        let hint = "confirmation_gate";

        match response {
            Ok(InputResponse::Selection(id)) => match id.as_str() {
                "yes" => ConfirmationAction::Continue,
                "view_artifact" => ConfirmationAction::ViewArtifact,
                "feedback" => {
                    // CLI-only second prompt. The GUI keeps a single request:
                    // it flips to `isFeedbackMode` locally and submits the text
                    // with the *same* request id. Do not add or pre-submit a
                    // second request here — doing so would emit a second
                    // `input_request` that overwrites the first one.
                    let feedback_options = vec![InputOption {
                        id: "submit".to_string(),
                        label: "Submit Feedback".to_string(),
                        description: Some("Submit your feedback".to_string()),
                    }];

                    let feedback_prompt = "Please enter your feedback or suggestions for improvement:";

                    let feedback_response = self
                        .request_input(feedback_prompt, feedback_options, Some(String::new()))
                        .await;
                    match feedback_response {
                        Ok(InputResponse::Text(feedback)) => {
                            ConfirmationAction::ProvideFeedback(feedback)
                        }
                        Ok(InputResponse::Selection(_)) => ConfirmationAction::ViewArtifact,
                        other => classify_response(other, hint),
                    }
                }
                other => classify_response(Ok(InputResponse::Selection(other.to_string())), hint),
            },
            Ok(InputResponse::Text(feedback)) => ConfirmationAction::ProvideFeedback(feedback),
            other => classify_response(other, hint),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::{InputResponse, InteractionError};

    fn interaction_error(kind: &str) -> anyhow::Error {
        match kind {
            "timeout" => anyhow::Error::new(InteractionError::Timeout {
                request_id: "req-test".to_string(),
                timeout_seconds: 900,
            }),
            _ => anyhow::Error::new(InteractionError::ChannelClosed {
                request_id: "req-test".to_string(),
            }),
        }
    }

    // C03-07: infrastructure failures mean "pause", never "user cancelled".
    // A timeout must not be reported as a stage failure to the GUI.
    #[test]
    fn classify_response_maps_interaction_errors_to_paused() {
        for kind in ["timeout", "closed"] {
            match classify_response(Err(interaction_error(kind)), "confirmation_gate") {
                ConfirmationAction::Paused { reason } => assert!(!reason.is_empty()),
                other => panic!("expected Paused for {kind}, got {other:?}"),
            }
        }
    }

    // C03-07: deliberate user actions and unexpected non-interaction errors
    // must not be reported as a pause; both are Cancelled with an explicit reason.
    #[test]
    fn classify_response_maps_user_actions_and_other_errors_to_cancelled() {
        let cases = [
            (Ok(InputResponse::Cancel), "user_cancelled"),
            (
                Ok(InputResponse::Selection("no".to_string())),
                "user_declined",
            ),
            (
                Ok(InputResponse::Selection("bogus".to_string())),
                "unexpected_selection",
            ),
            (Err(anyhow::anyhow!("disk exploded")), "disk exploded"),
        ];
        for (result, expected) in cases {
            match classify_response(result, "confirmation_gate") {
                ConfirmationAction::Cancelled { reason } => assert!(
                    reason.contains(expected),
                    "reason {reason:?} must contain {expected:?}"
                ),
                other => panic!("expected Cancelled, got {other:?}"),
            }
        }
    }
}
