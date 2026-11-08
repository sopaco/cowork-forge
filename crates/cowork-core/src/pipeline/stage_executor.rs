// Stage Executor - Configuration-driven stage execution
//
// This module provides a unified execution framework for all stages:
// - Uses configuration registry to create agents
// - Supports both Simple and Actor-Critic stage types
// - Handles feedback and iteration
// - Saves artifacts
// - Sends real-time streaming output

use crate::config::{get_language_instruction};
use crate::config_definition::{global_registry, create_agents_for_stage};
use crate::interaction::{InteractiveBackend, MessageContext};
use crate::llm::{create_llm_client, get_execution_llm};
use crate::llm::config::load_config;
use crate::pipeline::stage_session::StageSession;
use crate::pipeline::{PipelineContext, StageResult, clear_goto_stage_signal, take_goto_stage_signal};
use crate::persistence::{set_iteration_id, load_feedback_history};
use crate::tools::{set_current_agent_name, set_interaction_backend};
use adk_core::{Content, Event, Session};
use futures::StreamExt;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use walkdir::WalkDir;

// ============================================================================
// Workspace snapshot — evidence that a stage actually produced something
// ============================================================================

/// Directories that never count as agent output.
const SNAPSHOT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".cache",
    ".cowork",
    ".cowork-v2",
    "vendor",
    "__pycache__",
    ".venv",
    "venv",
    ".pytest_cache",
    ".mypy_cache",
    "coverage",
    ".turbo",
    ".parcel-cache",
    ".idea",
    ".vscode",
    "Pods",
];

/// Upper bound on tracked files; protects against pathological workspaces.
const SNAPSHOT_MAX_FILES: usize = 20_000;

/// A cheap fingerprint of the workspace (path -> size + mtime).
///
/// Stages without a single artifact file (coding) can only be judged by what
/// they left on disk. Text output alone is NOT evidence of work: the model can
/// chat about what it "would" do, or die halfway through with a 500, and the
/// pipeline would happily record the stage as complete.
#[derive(Debug, Default, Clone)]
struct WorkspaceSnapshot {
    files: HashMap<String, (u64, u64)>,
    truncated: bool,
}

impl WorkspaceSnapshot {
    fn capture(root: &Path) -> Self {
        let mut snapshot = Self::default();

        if !root.exists() {
            return snapshot;
        }

        let walker = WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if entry.file_type().is_dir() {
                    return entry
                        .file_name()
                        .to_str()
                        .map(|name| !SNAPSHOT_IGNORED_DIRS.contains(&name))
                        .unwrap_or(true);
                }
                true
            });

        for entry in walker.filter_map(|e| e.ok()) {
            if !entry.file_type().is_file() {
                continue;
            }

            let Ok(metadata) = entry.metadata() else {
                continue;
            };

            let mtime_millis = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            let relative = entry
                .path()
                .strip_prefix(root)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .replace('\\', "/");

            snapshot
                .files
                .insert(relative, (metadata.len(), mtime_millis));

            if snapshot.files.len() >= SNAPSHOT_MAX_FILES {
                snapshot.truncated = true;
                break;
            }
        }

        snapshot
    }

    /// Files that were created, modified, or deleted since this snapshot.
    fn changed_paths(&self, root: &Path) -> Vec<String> {
        let current = Self::capture(root);
        let mut changed = Vec::new();

        for (path, signature) in &current.files {
            match self.files.get(path) {
                Some(previous) if previous == signature => {}
                _ => changed.push(path.clone()),
            }
        }

        for path in self.files.keys() {
            if !current.files.contains_key(path) {
                changed.push(format!("{} (deleted)", path));
            }
        }

        changed.sort();
        changed
    }
}

/// Build a short, model-readable summary of stream failures.
fn summarize_stream_errors(errors: &[String]) -> String {
    let shown: Vec<String> = errors
        .iter()
        .take(3)
        .map(|e| {
            let single_line = e.replace('\n', " ");
            if single_line.chars().count() > 300 {
                format!("{}…", single_line.chars().take(300).collect::<String>())
            } else {
                single_line
            }
        })
        .collect();

    let suffix = if errors.len() > shown.len() {
        format!(" (+{} more)", errors.len() - shown.len())
    } else {
        String::new()
    };

    format!("{}{}", shown.join(" | "), suffix)
}

fn check_event_for_goto_stage(event: &Event) -> Option<(String, String)> {
    if event.actions.escalate {
        if let Some(target) = event.actions.state_delta.get("goto_stage").and_then(|v| v.as_str()) {
            let reason = event.actions.state_delta.get("goto_reason")
                .and_then(|v| v.as_str())
                .unwrap_or("Stage jump requested");
            return Some((target.to_string(), reason.to_string()));
        }
    }
    take_goto_stage_signal()
}

/// Map stage name to the corresponding save tool name
fn get_save_tool_name(stage_name: &str) -> &'static str {
    match stage_name {
        "idea" => "save_idea",
        "prd" => "save_prd_doc",
        "design" => "save_design_doc",
        "plan" => "save_plan_doc",
        "check" => "save_check_report",
        "delivery" => "save_delivery_report",
        _ => "save_idea", // fallback
    }
}

/// Map stage name to the artifact filename used by save_* tools in persistence/iteration_data.rs
/// Returns None for stages that don't have a single artifact file (e.g., coding)
fn get_artifact_filename(stage_name: &str) -> Option<&'static str> {
    match stage_name {
        "idea" => Some("idea.md"),
        "prd" => Some("prd.md"),
        "design" => Some("design.md"),
        "plan" => Some("plan.md"),
        "check" => Some("check_report.md"),
        "delivery" => Some("delivery_report.md"),
        "coding" => None, // Coding stage doesn't have a single artifact file
        _ => None,
    }
}

/// Emit the end-of-turn marker for a streaming sequence.
///
/// `content` is empty: this is a signal, not a chunk. The GUI uses it to flip
/// `isStreaming` off (which enables the full rehype plugin set: GFM tables,
/// code highlighting) and to make the next `is_first` a separate message.
pub(crate) async fn end_stream(interaction: &Arc<dyn InteractiveBackend>, agent_name: &str) {
    interaction
        .send_streaming(String::new(), agent_name, false, false, true)
        .await;
}

/// Publish a context-omission notice over the existing backend channel.
///
/// The Tauri backend recognises the `[CONTEXT_NOTICE:kind]` prefix and turns
/// it into a structured `context_notice` event; the CLI simply prints it.
async fn emit_context_notice(
    interaction: &Arc<dyn InteractiveBackend>,
    kind: &str,
    message: &str,
    stage_name: &str,
) {
    interaction
        .show_message_with_context(
            crate::interaction::MessageLevel::Info,
            format!("[CONTEXT_NOTICE:{}] {}", kind, message),
            MessageContext::new("Pipeline Controller").with_stage(stage_name),
        )
        .await;
}

/// Map internal agent names to user-friendly display names
fn get_display_name(agent_name: &str) -> String {
    // Try to get agent name from registry first
    let registry = global_registry();
    if let Some(agent_def) = registry.get_agent(agent_name) {
        return agent_def.name.clone();
    }

    // Fallback to hardcoded names for system agents
    match agent_name {
        // System agents
        "Pipeline Controller" => "Pipeline".to_string(),
        "Memory System" => "Memory".to_string(),
        "Knowledge System" => "Knowledge".to_string(),
        // Fallback
        _ => format!("{} Agent", agent_name.replace("_", " ").split_whitespace().map(|s| {
            let mut c = s.chars();
            match c.next() {
                None => String::new(),
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            }
        }).collect::<Vec<_>>().join(" ")),
    }
}

fn check_pending_critic_feedback(stage_name: &str) -> Option<String> {
    if let Ok(history) = load_feedback_history() {
        if let Some(fb) = history.feedbacks.iter()
            .filter(|f| f.stage == stage_name)
            .max_by_key(|f| f.timestamp)
        {
            return Some(fb.details.clone());
        }
    }
    None
}

/// Execute a stage using real adk-rust Agent
pub async fn execute_stage_with_instruction(
    ctx: &PipelineContext,
    interaction: Arc<dyn InteractiveBackend>,
    stage_name: &str,
    instruction: &str,
    feedback: Option<&str>,
) -> StageResult {
    execute_stage_with_instruction_and_context(ctx, interaction, stage_name, instruction, feedback, None).await
}

pub async fn execute_stage_with_instruction_and_context(
    ctx: &PipelineContext,
    interaction: Arc<dyn InteractiveBackend>,
    stage_name: &str,
    _instruction: &str,
    feedback: Option<&str>,
    extra_context: Option<&str>,
) -> StageResult {
    // C01: turn boundaries. `stream_started` is reset after the main turn so
    // the save-artifact follow-up becomes its own streaming message.
    let mut stream_started = false;
    let mut final_agent_name = String::new();
    let result: StageResult = 'stage: {
    // Set iteration ID for data tools (V2 architecture)
    set_iteration_id(ctx.iteration.id.clone());
    clear_goto_stage_signal();

    // Register the backend for the HITL tools (review_with_feedback_content,
    // ask_user). They reach the backend through a process-wide slot, because
    // adk-core's ToolContext offers no way to carry one down to a tool
    // invocation. Every stage funnels through here, so registering here makes
    // the slot valid for the whole stage — including the actor's mandatory
    // "show the draft and collect feedback" step.
    set_interaction_backend(interaction.clone());

    // A stop requested before this stage began must not be swallowed by starting
    // new work: the pipeline is being torn down.
    if crate::cancellation::is_cancelled() {
        let reason = crate::cancellation::cancellation_message();
        interaction
            .show_message_with_context(
                crate::interaction::MessageLevel::Warning,
                format!("⏹ Stage '{}' not started ({})", stage_name, reason),
                MessageContext::new(stage_name).with_stage(stage_name),
            )
            .await;
        break 'stage StageResult::Cancelled(reason);
    }

    // Bounds "stuck forever". ADK's LlmAgent polls `is_cancelled()` before each
    // turn, between stream chunks and before tool dispatch, so an overrunning
    // stage stops at the next safe boundary instead of needing a process kill.
    let _watchdog = crate::cancellation::StageWatchdog::start(
        stage_name,
        crate::cancellation::stage_timeout_from_env(),
    );

    // One conversation per (iteration, stage). Re-executions of the same stage —
    // critic feedback, retries, the save-artifact follow-up — continue inside it.
    let session = StageSession::open(&ctx.iteration.id, stage_name);

    // Fingerprint the workspace before the agent runs, so a stage without an
    // artifact file can be judged by concrete evidence (changed files) rather
    // than by "the model said something".
    let workspace_snapshot = WorkspaceSnapshot::capture(&ctx.workspace_path);

    // Check for restart mode (GotoStage mechanism)
    if let Ok(Some(session_meta)) = crate::persistence::load_session_meta()
        && let Some(restart_reason) = session_meta.restart_reason
    {
        // This is a restart from a previous stage
        interaction
            .show_message(
                crate::interaction::MessageLevel::Warning,
                format!(
                    "🔄 RESTART MODE: Restarting {} stage due to: {}",
                    stage_name, restart_reason
                ),
            )
            .await;

        // Clear the restart reason after displaying it
        if let Ok(mut meta) = crate::persistence::load_session_meta()
            && let Some(ref mut m) = meta
        {
            m.restart_reason = None;
            let _ = crate::persistence::save_session_meta(m);
        }
    }

    // Wrap everything in an async block to handle ? operator
    let result = async {
        // Get iteration directory (parent of workspace)
        // workspace_path is .cowork-v2/iterations/{id}/workspace
        // artifacts should be in .cowork-v2/iterations/{id}/artifacts
        let iteration_dir = ctx.workspace_path.parent().unwrap_or(&ctx.workspace_path);

        // Ensure artifacts directory exists - use PathBuf for proper path handling
        let artifacts_dir = iteration_dir.join("artifacts");
        if let Err(e) = std::fs::create_dir_all(&artifacts_dir) {
            return Err(format!("Failed to create artifacts directory: {}", e));
        }

        // Prepare artifact path - V2 architecture: .cowork-v2/iterations/{iteration_id}/artifacts/{artifact_filename}
        // Must match the filename used by the save_* tools in persistence/iteration_data.rs
        // Some stages (e.g., coding) don't have a single artifact file
        let artifact_filename = get_artifact_filename(stage_name);
        let artifact_path = artifact_filename.map(|f| artifacts_dir.join(f));

        // Load LLM client - reuse execution-scoped client if available, otherwise create new
        let model = if let Some(cached) = get_execution_llm() {
            cached
        } else {
            let llm_config = load_config().map_err(|e| format!("Failed to load config: {}", e))?;
            create_llm_client(&llm_config.llm)
                .map_err(|e| format!("Failed to create LLM client: {}", e))?
        };

        // Create agent using configuration registry
        let agents = create_agents_for_stage(stage_name, model, ctx.iteration.id.clone())
            .map_err(|e| format!("Failed to create agent for stage '{}': {}", stage_name, e))?;

        Ok((agents, artifact_path))
    }
    .await;

    let (agents, artifact_path) = match result {
        Ok(v) => v,
        Err(e) => break 'stage StageResult::Failed(e),
    };
    let agent = agents.main.clone();
    let writer = agents.writer.clone();

    // Get the actual agent name and map to user-friendly display name
    let internal_name = agent.name();
    let display_name = get_display_name(internal_name);
    final_agent_name = display_name.clone();
    set_current_agent_name(&display_name);

    // Build the prompt. Whether this run continues an existing attempt is a
    // question about evidence, not about the transcript: a turn recorded by an
    // attempt that never produced its artifact is not "the work already in
    // context", and pretending it is leaves the retry without the documents it
    // needs to do the job.
    let continuing = match artifact_path {
        Some(ref path) => path.exists(),
        // Code stages have no single artifact; a prior turn is the best cheap
        // indicator that work already exists in the workspace.
        None => session.has_prior_turns(),
    };

    // A stage that never produced its artifact starts over: the previous turns
    // are abandoned drafts and a critic's complaints about a file that does not
    // exist — context that makes the retry imitate its own failure.
    if !continuing && session.has_prior_turns() {
        tracing::info!(
            "[StageExecutor] Stage '{}' has no artifact yet — discarding {} failed attempt(s) instead of continuing them",
            stage_name,
            session.conversation_history().len()
        );
        session.reset_history();
    }

    // A continuation prompt injects no artifacts at all, so it has nothing to
    // report. Previously the notice was derived from file sizes on disk, which
    // made every resume/retry claim a preview that was never in the prompt.
    let (mut prompt, previewed) = if continuing {
        tracing::info!(
            "[StageExecutor] Stage '{}' resuming inside its existing conversation ({})",
            stage_name,
            session.path().display()
        );
        (
            build_continuation_prompt(ctx, stage_name, feedback, extra_context),
            Vec::new(),
        )
    } else {
        build_prompt(ctx, stage_name, feedback, extra_context)
    };

    // C02: make silent context loss visible, both to the model and the user.
    if let Some(notice) = session.context_notice() {
        prompt.push_str(&format!("\n===== CONTEXT NOTICE =====\n{}\n", notice));
        emit_context_notice(&interaction, "history_omitted", &notice, stage_name).await;
    }
    if !previewed.is_empty() {
        let notice = format!(
            "上游产物已降为预览（仅前 {} 字符）：{}；完整内容需通过对应 load 工具读取",
            PREVIEW_MAX_CHARS,
            previewed.join(", ")
        );
        emit_context_notice(&interaction, "artifact_preview", &notice, stage_name).await;
    }

    // Execute agent - send start notification with user-friendly name
    let status_msg = if continuing {
        format!("Continuing {}...", stage_name.to_uppercase())
    } else if feedback.is_some() {
        format!("Regenerating {}...", stage_name.to_uppercase())
    } else {
        format!("Generating {}...", stage_name.to_uppercase())
    };

    interaction
        .show_message_with_context(
            crate::interaction::MessageLevel::Info,
            status_msg,
            MessageContext::new(&display_name).with_stage(stage_name),
        )
        .await;

    // Create initial content with the prompt and record the user turn before the
    // run — this is what the ADK runtime does when it drives an agent, and it is
    // what `LlmAgent` expects: it replaces the *last* user message in history
    // with the current content, so that message must already be there.
    let initial_content = Content::new("user").with_text(prompt);
    session.begin_user_turn(initial_content.clone());

    // Execute agent - Agent::run() takes Arc<dyn InvocationContext>
    let invocation_ctx = Arc::new(SimpleInvocationContext::new(
        ctx,
        &initial_content,
        agent.clone(),
        session.clone(),
    ));
    let stream = match agent.run(invocation_ctx).await {
        Ok(s) => s,
        Err(e) => {
            let err_msg = format!("{}", e);
            if err_msg.contains("GOTO_STAGE_REQUESTED") {
                if let Some((target_stage, reason)) = take_goto_stage_signal() {
                    interaction
                        .show_message_with_context(
                            crate::interaction::MessageLevel::Warning,
                            format!("🔄 Stage jump requested: {} → {}", stage_name, target_stage),
                            MessageContext::new(&display_name).with_stage(stage_name),
                        )
                        .await;
                    break 'stage StageResult::GotoStage(target_stage, reason);
                }
            }
            break 'stage StageResult::Failed(format!("Agent execution failed: {}", e));
        }
    };

    let mut generated_text = String::new();
    let mut event_count = 0u32;
    let mut text_event_count = 0u32;
    let mut tool_call_count = 0u32;
    let mut stream_errors: Vec<String> = Vec::new();
    let mut turns = TurnLog::default();
    let mut leaked_marker: Option<&'static str> = None;

    let mut stream = std::pin::pin!(stream);
    while let Some(result) = stream.next().await {
        // `LlmAgent` polls the same flag and stops producing events once it is
        // set; this check is the consumer side of the same contract, so we stop
        // reading even if a provider keeps flushing buffered chunks.
        if crate::cancellation::is_cancelled() {
            tracing::info!(
                "[StageExecutor] Stage '{}' cancelled while streaming ({} chars so far)",
                stage_name,
                generated_text.len()
            );
            break;
        }

        match result {
            Ok(event) => {
                event_count += 1;

                // The final chunk of a turn replays the whole turn; the deltas
                // before it already carried that text and those tool calls.
                let is_aggregate = is_content_aggregate(&event);
                if !is_aggregate {
                    tool_call_count += event.tool_calls().len() as u32;
                }

                if let Some(content) = event.content() {
                    if let Some(text) = extract_text_from_content(content) {
                        if !text.trim().is_empty() {
                            if is_aggregate && text_event_count > 0 {
                                tracing::debug!(
                                    "[StageExecutor] Skipping aggregate content replay ({} chars) from '{}'",
                                    text.len(),
                                    event.author
                                );
                                continue;
                            }
                            text_event_count += 1;
                            if leaked_marker.is_none() {
                                leaked_marker = leaked_tool_call_marker(&text);
                            }
                            generated_text.push_str(&text);
                            turns.record(&event.author, &text);
                            let is_first = !stream_started;
                            stream_started = true;
                            interaction
                                .send_streaming(text.clone(), &display_name, false, is_first, false)
                                .await;
                        }
                    } else if event.tool_calls().is_empty() {
                        tracing::debug!(
                            "[StageExecutor] Event #{} has content but neither text nor tool calls",
                            event_count
                        );
                    }
                } else if let Some(text) = extract_text_from_event(&event) {
                    if !text.trim().is_empty() {
                        if is_aggregate && text_event_count > 0 {
                            continue;
                        }
                        text_event_count += 1;
                        if leaked_marker.is_none() {
                            leaked_marker = leaked_tool_call_marker(&text);
                        }
                        generated_text.push_str(&text);
                        turns.record(&event.author, &text);
                        let is_first = !stream_started;
                        stream_started = true;
                        interaction
                            .send_streaming(text, &display_name, false, is_first, false)
                            .await;
                    }
                }

                if let Some((target_stage, reason)) = check_event_for_goto_stage(&event) {
                    interaction
                        .show_message_with_context(
                            crate::interaction::MessageLevel::Warning,
                            format!("🔄 Stage jump requested: {} → {}", stage_name, target_stage),
                            MessageContext::new(&display_name).with_stage(stage_name),
                        )
                        .await;
                    break 'stage StageResult::GotoStage(target_stage, reason);
                }
            }
            Err(e) => {
                // Transport errors can embed full MCP endpoint URLs, including
                // API keys in the query string. Mask before the text reaches
                // tracing, the GUI banner or the persisted chat transcript.
                let err_msg = crate::tools::redact_credentials(&e.to_string());
                if err_msg.contains("GOTO_STAGE_REQUESTED") {
                    if let Some((target_stage, reason)) = take_goto_stage_signal() {
                        interaction
                            .show_message_with_context(
                                crate::interaction::MessageLevel::Warning,
                                format!("🔄 Stage jump requested: {} → {}", stage_name, target_stage),
                                MessageContext::new(&display_name).with_stage(stage_name),
                            )
                            .await;
                        break 'stage StageResult::GotoStage(target_stage, reason);
                    }
                }

                interaction
                    .show_message_with_context(
                        crate::interaction::MessageLevel::Error,
                        format!("Stream error: {}", err_msg),
                        MessageContext::new(&display_name).with_stage(stage_name),
                    )
                    .await;

                // A stream-level error is fatal, not cosmetic: the model call
                // failed or the agent aborted. Recorded so the stage can no
                // longer be reported as "completed".
                tracing::warn!(
                    "[StageExecutor] Stage '{}' received stream error: {}",
                    stage_name,
                    err_msg
                );
                stream_errors.push(err_msg);
            }
        }
    }

    // Close the main turn. The follow-up run (if any) then starts a fresh
    // `is_first` sequence instead of being appended to this bubble.
    if stream_started {
        end_stream(&interaction, &display_name).await;
        stream_started = false;
    }

    // ========================================================================
    // Cancellation
    //
    // Stop before judging the result: a cancelled run has not failed, it simply
    // did not finish. Returning `Success` here would be the "fake success" bug in
    // a different costume; returning `Failed` would trigger the retry loop and
    // immediately cancel again.
    // ========================================================================
    if crate::cancellation::is_cancelled() {
        let reason = crate::cancellation::cancellation_message();

        // Keep the partial answer in the transcript, otherwise the next attempt
        // opens with the same user prompt and no assistant turn — which is
        // exactly the state `begin_user_turn` has to repair.
        if generated_text.trim().is_empty() {
            session.record_activity("run stopped before producing output");
        } else {
            record_turns(&session, &turns, &generated_text);
        }

        interaction
            .show_message_with_context(
                crate::interaction::MessageLevel::Warning,
                format!("⏹ Stage '{}' stopped ({})", stage_name, reason),
                MessageContext::new(&display_name).with_stage(stage_name),
            )
            .await;

        break 'stage StageResult::Cancelled(reason);
    }

    // The assistant's turn belongs in the conversation: this is what turns the
    // next run (follow-up, critic revision, retry) into a continuation instead
    // of a cold start.
    record_turns(&session, &turns, &generated_text);

    // A control token in the prose means the model *did* try to call a tool but
    // the endpoint delivered the call as text, so nothing executed. Logged here,
    // surfaced to the user only if the stage ends without its artifact — a stray
    // token in earlier narration is not worth an alarm when the save worked.
    if let Some(marker) = leaked_marker {
        tracing::warn!(
            "[StageExecutor] Stage '{}' received tool-call markup '{}' as text — a call may have been dropped by the provider",
            stage_name,
            marker
        );
    }

    // ========================================================================
    // Stage completion decision
    //
    // Evidence on disk beats text output. A stage counts as completed only when
    // it produced something verifiable: a validated artifact for document
    // stages, changed files in the workspace for code stages. Text output and
    // tool calls are not evidence — the model can describe work it never did,
    // and a mid-stream failure must not be recorded as success.
    // ========================================================================

    let stream_failed = !stream_errors.is_empty();

    match artifact_path {
        // ---------------- Document stages: one artifact file ----------------
        Some(ref path) => {
            let saved_content = path
                .exists()
                .then(|| std::fs::read_to_string(path).ok())
                .flatten()
                .filter(|c| !c.trim().is_empty());

            if let Some(content) = saved_content {
                if let Err(e) = validate_artifact_content(stage_name, &content) {
                    break 'stage StageResult::Failed(e);
                }

                if stream_failed {
                    // The artifact passed structural validation, so the deliverable
                    // exists. Surface the stream failure but do not throw away work.
                    tracing::warn!(
                        "[StageExecutor] Stage '{}' saved its artifact but the stream reported errors: {}. Artifact is the source of truth.",
                        stage_name,
                        summarize_stream_errors(&stream_errors)
                    );
                }

                tracing::info!(
                    "[StageExecutor] Artifact saved via tool call ({:?}, {} chars)",
                    path,
                    content.len()
                );

                if let Some(feedback_msg) = check_pending_critic_feedback(stage_name) {
                    interaction
                        .show_message_with_context(
                            crate::interaction::MessageLevel::Warning,
                            "🔄 Critic found issues, triggering revision...".to_string(),
                            MessageContext::new(&display_name).with_stage(stage_name),
                        )
                        .await;
                    break 'stage StageResult::NeedsRevision(feedback_msg);
                }

                interaction
                    .show_message_with_context(
                        crate::interaction::MessageLevel::Success,
                        format!("✓ Completed (artifact saved via tool, {} chars)", content.len()),
                        MessageContext::new(&display_name).with_stage(stage_name),
                    )
                    .await;

                break 'stage StageResult::Success(Some(path.to_string_lossy().to_string()));
            }

            // No artifact on disk.
            if stream_failed {
                let summary = summarize_stream_errors(&stream_errors);
                interaction
                    .show_message_with_context(
                        crate::interaction::MessageLevel::Error,
                        format!("❌ Stage '{}' failed before saving its artifact: {}", stage_name, summary),
                        MessageContext::new(&display_name).with_stage(stage_name),
                    )
                    .await;
                break 'stage StageResult::Failed(format!(
                    "Stage '{}' aborted with a stream error before saving its artifact: {}",
                    stage_name, summary
                ));
            }

            if generated_text.is_empty() {
                tracing::warn!(
                    "[StageExecutor] Agent produced no text output and no artifact was saved. total_events={}, text_events={}, tool_calls={}.",
                    event_count, text_event_count, tool_call_count
                );
                break 'stage StageResult::Failed(format!(
                    "Agent produced no text output and no artifact was saved ({} events, {} tool calls)",
                    event_count, tool_call_count
                ));
            }

            // Text output exists but the save tool was never called — fall through
            // to the follow-up prompt below.
            interaction
                .show_message_with_context(
                    crate::interaction::MessageLevel::Success,
                    format!("✓ Completed ({} chars generated)", generated_text.len()),
                    MessageContext::new(&display_name).with_stage(stage_name),
                )
                .await;
        }

        // ---------------- Code stages: the workspace is the deliverable ------
        None => {
            let changed = workspace_snapshot.changed_paths(&ctx.workspace_path);

            if stream_failed {
                let summary = summarize_stream_errors(&stream_errors);
                interaction
                    .show_message_with_context(
                        crate::interaction::MessageLevel::Error,
                        format!(
                            "❌ Stage '{}' aborted with a stream error. {} file(s) touched, work may be incomplete: {}",
                            stage_name,
                            changed.len(),
                            summary
                        ),
                        MessageContext::new(&display_name).with_stage(stage_name),
                    )
                    .await;
                break 'stage StageResult::Failed(format!(
                    "Stage '{}' aborted with a stream error: {}. {} file(s) were touched but the work is unverified.",
                    stage_name,
                    summary,
                    changed.len()
                ));
            }

            if changed.is_empty() {
                tracing::warn!(
                    "[StageExecutor] Code stage '{}' produced no file changes. total_events={}, text_events={}, tool_calls={}.",
                    stage_name, event_count, text_event_count, tool_call_count
                );
                interaction
                    .show_message_with_context(
                        crate::interaction::MessageLevel::Error,
                        format!(
                            "❌ Stage '{}' finished without creating or modifying any file in the workspace.",
                            stage_name
                        ),
                        MessageContext::new(&display_name).with_stage(stage_name),
                    )
                    .await;
                break 'stage StageResult::Failed(format!(
                    "Stage '{}' produced no file changes in the workspace ({} events, {} tool calls). \
                     The agent must actually create or modify files, not just describe the work.",
                    stage_name, event_count, tool_call_count
                ));
            }

            tracing::info!(
                "[StageExecutor] Code stage '{}' changed {} file(s): {:?}",
                stage_name,
                changed.len(),
                changed.iter().take(10).collect::<Vec<_>>()
            );

            // Code stages often end with nothing but tool calls. Record what was
            // actually touched so the next turn (critic revision) knows the work
            // exists instead of reading an unanswered user prompt.
            if generated_text.trim().is_empty() {
                session.record_activity(&format!(
                    "modified {} file(s): {}",
                    changed.len(),
                    changed.iter().take(20).cloned().collect::<Vec<_>>().join(", ")
                ));
            }

            if let Some(feedback_msg) = check_pending_critic_feedback(stage_name) {
                interaction
                    .show_message_with_context(
                        crate::interaction::MessageLevel::Warning,
                        "🔄 Critic found issues, triggering revision...".to_string(),
                        MessageContext::new(&display_name).with_stage(stage_name),
                    )
                    .await;
                break 'stage StageResult::NeedsRevision(feedback_msg);
            }

            interaction
                .show_message_with_context(
                    crate::interaction::MessageLevel::Success,
                    format!("✓ Completed ({} file(s) changed in workspace)", changed.len()),
                    MessageContext::new(&display_name).with_stage(stage_name),
                )
                .await;

            break 'stage StageResult::Success(None);
        }
    }

    // Reaching here means: document stage, text generated, artifact not saved yet.
    let artifact_path = artifact_path.expect("document stage always has an artifact path");

    // Agent produced text output but didn't call the save tool.
    // Send a follow-up message to the same agent to save the artifact.
    tracing::warn!(
        "[StageExecutor] Agent completed but artifact not saved. Sending follow-up to prompt save tool call."
    );

    interaction
        .show_message_with_context(
            crate::interaction::MessageLevel::Warning,
            "⚠️ Artifact not saved, prompting agent to save...".to_string(),
            MessageContext::new(&display_name).with_stage(stage_name),
        )
        .await;

    // Build follow-up prompt
    let save_tool_name = get_save_tool_name(stage_name);
    let mut followup_prompt = format!(
        "CRITICAL: You completed the {} stage but did NOT call the {} tool to save your artifact. \
         Your work will be LOST unless you call {} now. \
         Call {}(content=<your complete {} document in markdown>) IMMEDIATELY. \
         Do NOT output any more text — just call the save tool with your complete document content.",
        stage_name, save_tool_name, save_tool_name, save_tool_name, stage_name
    );
    if let Some(marker) = leaked_marker {
        followup_prompt.push_str(&format!(
            "\n\nNOTE: your previous answer contained the raw tool-call token '{}' as text, so the \
             call was never executed. Emit a real function call this time, not markup in your reply.",
            marker
        ));
    }

    let followup_content = Content::new("user").with_text(followup_prompt);
    // Same conversation: the agent must see the answer it just produced in order
    // to turn it into a `save_*` call. A fresh session made this turn a cold
    // start, so the model had to regenerate the document from scratch.
    //
    // The turn goes to `writer` (the actor), not to `main`. For an actor-critic
    // stage `main` is the loop, so the follow-up would run the critic again on an
    // artifact that still does not exist.
    session.begin_user_turn(followup_content.clone());
    let followup_ctx = Arc::new(SimpleInvocationContext::new(
        ctx,
        &followup_content,
        writer.clone(),
        session.clone(),
    ));

    let followup_stream = match writer.run(followup_ctx).await {
        Ok(s) => s,
        Err(e) => {
            let err_msg = format!("{}", e);
            if err_msg.contains("GOTO_STAGE_REQUESTED") {
                if let Some((target_stage, reason)) = take_goto_stage_signal() {
                    interaction
                        .show_message_with_context(
                            crate::interaction::MessageLevel::Warning,
                            format!("🔄 Stage jump requested: {} → {}", stage_name, target_stage),
                            MessageContext::new(&display_name).with_stage(stage_name),
                        )
                        .await;
                    break 'stage StageResult::GotoStage(target_stage, reason);
                }
            }
            tracing::warn!("[StageExecutor] Follow-up agent run failed: {}", e);
            break 'stage StageResult::Failed(format!(
                "Agent completed but did not save artifact, and follow-up failed: {}", e
            ));
        }
    };

    let mut followup_text = String::new();
    let mut followup_turns = TurnLog::default();
    let mut followup_leak: Option<&'static str> = None;
    let mut followup_stream = std::pin::pin!(followup_stream);
    while let Some(result) = followup_stream.next().await {
        if crate::cancellation::is_cancelled() {
            tracing::info!("[StageExecutor] Follow-up for '{}' cancelled", stage_name);
            break;
        }

        match result {
            Ok(event) => {
                if let Some(content) = event.content()
                    && let Some(text) = extract_text_from_content(content)
                    && !text.trim().is_empty()
                {
                    // Same aggregate rule as the main run: the final chunk of the
                    // turn replays everything already streamed.
                    if is_content_aggregate(&event) && !followup_text.is_empty() {
                        continue;
                    }
                    if followup_leak.is_none() {
                        followup_leak = leaked_tool_call_marker(&text);
                    }
                    followup_text.push_str(&text);
                    followup_turns.record(&event.author, &text);
                    let is_first = !stream_started;
                    stream_started = true;
                    interaction
                        .send_streaming(text, &display_name, false, is_first, false)
                        .await;
                }
                if let Some((target_stage, reason)) = check_event_for_goto_stage(&event) {
                    interaction
                        .show_message_with_context(
                            crate::interaction::MessageLevel::Warning,
                            format!("🔄 Stage jump requested: {} → {}", stage_name, target_stage),
                            MessageContext::new(&display_name).with_stage(stage_name),
                        )
                        .await;
                    break 'stage StageResult::GotoStage(target_stage, reason);
                }
            }
            Err(e) => {
                let err_msg = format!("{}", e);
                if err_msg.contains("GOTO_STAGE_REQUESTED") {
                    if let Some((target_stage, reason)) = take_goto_stage_signal() {
                        interaction
                            .show_message_with_context(
                                crate::interaction::MessageLevel::Warning,
                                format!("🔄 Stage jump requested: {} → {}", stage_name, target_stage),
                                MessageContext::new(&display_name).with_stage(stage_name),
                            )
                            .await;
                        break 'stage StageResult::GotoStage(target_stage, reason);
                    }
                }
                tracing::debug!("[StageExecutor] Follow-up stream error: {}", e);
            }
        }
    }

    // Keep the follow-up answer in the transcript as well.
    record_turns(&session, &followup_turns, &followup_text);

    if crate::cancellation::is_cancelled() {
        let reason = crate::cancellation::cancellation_message();
        interaction
            .show_message_with_context(
                crate::interaction::MessageLevel::Warning,
                format!("⏹ Stage '{}' stopped during save follow-up ({})", stage_name, reason),
                MessageContext::new(&display_name).with_stage(stage_name),
            )
            .await;
        break 'stage StageResult::Cancelled(reason);
    }

    // Check artifact again after follow-up
    if artifact_path.exists()
        && let Ok(content) = std::fs::read_to_string(&artifact_path)
        && !content.trim().is_empty()
    {
        if let Err(e) = validate_artifact_content(stage_name, &content) {
            break 'stage StageResult::Failed(e);
        }
        if let Some(feedback_msg) = check_pending_critic_feedback(stage_name) {
            interaction
                .show_message_with_context(
                    crate::interaction::MessageLevel::Warning,
                    format!("🔄 Critic found issues, triggering revision..."),
                    MessageContext::new(&display_name).with_stage(stage_name),
                )
                .await;
            break 'stage StageResult::NeedsRevision(feedback_msg);
        }
        tracing::info!(
            "[StageExecutor] Artifact saved after follow-up ({:?}, {} chars)",
            artifact_path, content.len()
        );
        interaction
            .show_message_with_context(
                crate::interaction::MessageLevel::Success,
                format!("✓ Artifact saved ({} chars)", content.len()),
                MessageContext::new(&display_name).with_stage(stage_name),
            )
            .await;
        break 'stage StageResult::Success(Some(artifact_path.to_string_lossy().to_string()));
    }

    tracing::warn!(
        "[StageExecutor] Agent still did not save artifact after follow-up. Artifact path: {:?}",
        artifact_path
    );

    // Last resort: the document may exist in the transcript even though the save
    // tool was never called — some endpoints stall while streaming the arguments
    // of a very long tool call, leaving the model's text behind but no file.
    if let Some(recovered) = recover_artifact_from_turns(&turns, &followup_turns)
        && validate_artifact_content(stage_name, &recovered).is_ok()
    {
        if let Err(e) = write_artifact(&artifact_path, &recovered) {
            tracing::warn!("[StageExecutor] Failed to write recovered artifact: {}", e);
        } else {
            tracing::info!(
                "[StageExecutor] Recovered artifact from the model's text ({} chars) — the save tool was never called",
                recovered.len()
            );
            interaction
                .show_message_with_context(
                    crate::interaction::MessageLevel::Warning,
                    format!(
                        "⚠️ {} tool was never called; the document was recovered from the model's own output ({} chars)",
                        save_tool_name,
                        recovered.len()
                    ),
                    MessageContext::new(&display_name).with_stage(stage_name),
                )
                .await;
            break 'stage StageResult::Success(Some(artifact_path.to_string_lossy().to_string()));
        }
    }

    let leak_hint = match followup_leak.or(leaked_marker) {
        Some(marker) => format!(
            " The model emitted tool-call markup '{}' as text on at least one attempt, \
             which means the endpoint delivered its tool call as plain content instead of \
             executing it — check that the configured model/endpoint supports native tool calling.",
            marker
        ),
        None => String::new(),
    };
    StageResult::Failed(format!(
        "Agent completed but did not save artifact via {} tool.{}",
        save_tool_name, leak_hint
    ))
    };

    // Every exit path (Success / GotoStage / stream error / cancel /
    // NeedsRevision / follow-up end) funnels through this single point.
    if stream_started {
        let agent = if final_agent_name.is_empty() {
            "AI Agent".to_string()
        } else {
            final_agent_name
        };
        end_stream(&interaction, &agent).await;
    }
    result
}

/// Budget for pre-injected upstream artifacts, in Unicode characters (not bytes).
/// 16K chars keeps a full PRD/design/plan in the prompt on 512K-context models.
/// Measuring UTF-8 bytes instead would shrink a Chinese document to ~5.5K chars,
/// i.e. a regression against the old 12K-char limit. Artifacts up to this size
/// are injected in their entirety.
const FULL_INJECTION_MAX_CHARS: usize = 16 * 1024;

/// How much of an oversized artifact is shown before the agent must call the
/// corresponding load tool. Kept at the same budget as full injection so an
/// over-budget document still gets a 16K-char window instead of a 2K-char stub.
const PREVIEW_MAX_CHARS: usize = 16 * 1024;

/// Get truncated message in current language
fn get_truncated_message() -> String {
    let locale = crate::config::get_system_locale();
    if locale.starts_with("zh") {
        "...[已截断，完整内容可通过工具加载]".to_string()
    } else if locale.starts_with("ja") {
        "...[一部切り捨て、完全な内容はツールで読み込めます]".to_string()
    } else {
        "...[truncated, full content available via tool]".to_string()
    }
}

/// Truncate content to a maximum number of characters (UTF-8 safe).
/// This is kept for backward compatibility; new code should use
/// `format_artifact_block` so callers can distinguish full vs. preview content.
fn truncate_content(content: &str, max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        content.to_string()
    } else {
        let truncated: String = content.chars().take(max_chars).collect();
        format!("{}{}", truncated, get_truncated_message())
    }
}

/// Format an artifact block for injection into the agent prompt.
///
/// - If the artifact is small enough, inject it in full and tell the agent it
///   is pre-loaded.
/// - If it is too large, inject only a preview and explicitly instruct the
///   agent to use `load_tool` to read the complete document. This prevents
///   the agent from making decisions on a silently truncated artifact.
fn format_artifact_block(label: &str, content: &str, load_tool: &str) -> String {
    let char_count = content.chars().count();

    if char_count <= FULL_INJECTION_MAX_CHARS {
        format!(
            "═══════════════════════════════════════════════════════════════\n\
             📋 PRE-LOADED: {} ({} characters, complete)\n\
             ═══════════════════════════════════════════════════════════════\n\
             {}\n\
             ═══════════════════════════════════════════════════════════════\n\n",
            label, char_count, content
        )
    } else {
        let preview: String = content.chars().take(PREVIEW_MAX_CHARS).collect();
        format!(
            "═══════════════════════════════════════════════════════════════\n\
             📋 PREVIEW: {} ({} characters total — ONLY FIRST {} CHARACTERS SHOWN)\n\
             ═══════════════════════════════════════════════════════════════\n\
             {}\n\
             ...[TRUNCATED]\n\
             ═══════════════════════════════════════════════════════════════\n\
             ⚠️ CRITICAL: The full {} is too large to pre-load. You MUST call `{}` \
             to read the complete document before making any decisions. Do NOT assume \
             the preview above contains all requirements or details.\n\n",
            label, char_count, PREVIEW_MAX_CHARS, preview, label, load_tool
        )
    }
}

/// Load artifact content from the artifacts directory
fn load_artifact_content(ctx: &PipelineContext, artifact_name: &str) -> Option<String> {
    let iteration_dir = ctx.workspace_path.parent().unwrap_or(&ctx.workspace_path);
    let artifact_path = iteration_dir.join("artifacts").join(artifact_name);

    if artifact_path.exists() {
        match std::fs::read_to_string(&artifact_path) {
            Ok(content) if !content.trim().is_empty() => {
                return Some(content);
            }
            _ => {}
        }
    }
    None
}

/// Build prompt with iteration context and pre-injected artifacts.
///
/// Returns the prompt together with the artifacts that had to be injected as
/// previews *in this turn*. The caller uses that list for the user-facing
/// notice, keeping the notice tied to what actually went into the prompt.
fn build_prompt(
    ctx: &PipelineContext,
    stage_name: &str,
    feedback: Option<&str>,
    extra_context: Option<&str>,
) -> (String, Vec<&'static str>) {
    let mut prompt = format!(
        "You are working on iteration #{} - '{}'.\n",
        ctx.iteration.number, ctx.iteration.title
    );

    prompt.push_str(&format!("Iteration ID: {}\n\n", ctx.iteration.id));

    // For evolution iterations, inject strong EVOLUTION context at the beginning
    // This is CRITICAL for agents to understand they should NOT rewrite from scratch
    if let Some(base_id) = &ctx.iteration.base_iteration_id {
        let inheritance_mode_name = match ctx.iteration.inheritance {
            crate::domain::InheritanceMode::None => "None",
            crate::domain::InheritanceMode::Full => "Full",
            crate::domain::InheritanceMode::Partial => "Partial",
        };

        prompt.push_str("═══════════════════════════════════════════════════════════════\n");
        prompt.push_str("🚨🚨🚨 CRITICAL: THIS IS AN EVOLUTION ITERATION 🚨🚨🚨\n");
        prompt.push_str("═══════════════════════════════════════════════════════════════\n");
        prompt.push('\n');
        prompt.push_str("⚠️ DO NOT CREATE NEW PROJECT - BUILD ON EXISTING CODE ⚠️\n\n");
        prompt.push_str(&format!("Base Iteration: {}\n", base_id));
        prompt.push_str(&format!("Inheritance Mode: {}\n\n", inheritance_mode_name));
        
        match ctx.iteration.inheritance {
            crate::domain::InheritanceMode::Partial => {
                prompt.push_str("📋 PARTIAL INHERITANCE:\n");
                prompt.push_str("- Code files from the base iteration have been COPIED to the workspace\n");
                prompt.push_str("- You MUST preserve existing code and add new features incrementally\n");
                prompt.push_str("- DO NOT rewrite the project from scratch\n");
                prompt.push_str("- DO NOT delete existing files unless absolutely necessary\n\n");
            }
            crate::domain::InheritanceMode::Full => {
                prompt.push_str("📋 FULL INHERITANCE:\n");
                prompt.push_str("- All files (code + artifacts) from base iteration are available\n");
                prompt.push_str("- You MUST preserve existing code and only make necessary modifications\n");
                prompt.push_str("- DO NOT rewrite the project from scratch\n\n");
            }
            crate::domain::InheritanceMode::None => {}
        }
        
        prompt.push_str("🎯 YOUR APPROACH FOR THIS ITERATION:\n");
        prompt.push_str("1. FIRST: Use list_files() to see the existing project structure\n");
        prompt.push_str("2. Read relevant existing files before making ANY changes\n");
        prompt.push_str("3. Identify where new features should be added\n");
        prompt.push_str("4. Add new features incrementally - DO NOT regenerate existing code\n");
        prompt.push_str("5. Only modify files that need changes for the new features\n\n");
        prompt.push_str("═══════════════════════════════════════════════════════════════\n\n");
        
        // Also try to load project_context insight if available
        if let Ok(iter_memory) = crate::persistence::MemoryStore::new()
            .load_iteration_memory(&ctx.iteration.id)
        {
            for insight in &iter_memory.insights {
                if insight.stage == "project_context" {
                    prompt.push_str("═══════════════════════════════════════════════════════════════\n");
                    prompt.push_str("📋 PROJECT CONTEXT (from base iteration)\n");
                    prompt.push_str("═══════════════════════════════════════════════════════════════\n");
                    prompt.push_str(&truncate_content(&insight.content, 2000));
                    prompt.push_str("\n═══════════════════════════════════════════════════════════════\n\n");
                    break;
                }
            }
        }
    }

    // Inject iteration goal/description for ALL stages (not just idea)
    prompt.push_str("═══════════════════════════════════════════════════════════════\n");
    prompt.push_str("🎯 ITERATION GOAL\n");
    prompt.push_str("═══════════════════════════════════════════════════════════════\n");
    prompt.push_str(&ctx.iteration.description);
    prompt.push_str("\n═══════════════════════════════════════════════════════════════\n\n");

    // Pre-inject artifacts from previous stages (Optimization: reduces tool calls)
    // We also track which artifacts were injected only as previews so the agent
    // knows it must load the full document before making decisions.
    let mut injected_artifacts: Vec<&'static str> = Vec::new();
    let mut preview_artifacts: Vec<&'static str> = Vec::new();

    // Helper to inject an artifact and track whether it was a preview.
    let mut inject = |filename: &'static str, label: &'static str, load_tool: &'static str| {
        if let Some(content) = load_artifact_content(ctx, filename) {
            let was_preview = content.chars().count() > FULL_INJECTION_MAX_CHARS;
            prompt.push_str(&format_artifact_block(label, &content, load_tool));
            injected_artifacts.push(filename);
            if was_preview {
                preview_artifacts.push(filename);
            }
        }
    };

    match stage_name {
        "prd" => {
            // PRD needs Idea
            inject("idea.md", "Idea Document (from previous stage)", "load_idea()");
        }
        "design" => {
            // Design needs PRD
            inject("prd.md", "PRD Document (from previous stage)", "load_prd_doc()");
        }
        "plan" => {
            // Plan needs Design (PRD can be loaded if needed)
            inject("design.md", "Design Document (from previous stage)", "load_design_doc()");
        }
        "coding" => {
            // Coding needs Plan (most important) and Design for architecture context
            inject("plan.md", "Implementation Plan (from previous stage)", "load_plan_doc()");
            inject("design.md", "Design Document (architecture reference)", "load_design_doc()");
        }
        "check" | "delivery" => {
            // Check and Delivery need all artifacts
            inject("idea.md", "Idea Document", "load_idea()");
            inject("prd.md", "PRD Document", "load_prd_doc()");
            inject("design.md", "Design Document", "load_design_doc()");
            inject("plan.md", "Implementation Plan", "load_plan_doc()");
        }
        _ => {}
    }

    // Build a human-readable note about which artifacts were preview-only.
    let preview_note = if preview_artifacts.is_empty() {
        String::new()
    } else {
        format!(
            " NOTE: The following pre-loaded documents were truncated previews: {}. \
             Use the corresponding load tool to read the full content before making decisions.",
            preview_artifacts.join(", ")
        )
    };

    // Provide stage-specific guidance
    match stage_name {
        "idea" => {
            prompt.push_str("========================================\n");
            prompt.push_str("STAGE: Idea\n");
            prompt.push_str("========================================\n");
            prompt.push_str("The iteration goal is provided above.\n\n");
            prompt.push_str("YOUR TASK:\n");
            prompt.push_str("1. Read and understand the iteration goal\n");
            prompt.push_str("2. Generate a structured idea document\n");
            prompt.push_str("3. SAVE IT using the save_idea() tool (MANDATORY)\n\n");
        }
        "prd" => {
            prompt.push_str("========================================\n");
            prompt.push_str("STAGE: PRD (Product Requirements Document)\n");
            prompt.push_str("========================================\n");
            if injected_artifacts.contains(&"idea.md") {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str(&format!(
                    "1. The Idea document is provided above (pre-loaded or preview).{}\n",
                    preview_note
                ));
            } else {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str("1. Load idea using load_idea() tool\n");
            }
            prompt.push_str("2. Analyze the idea and create requirements\n");
            prompt.push_str("3. SAVE PRD using save_prd_doc() tool (MANDATORY)\n\n");
        }
        "design" => {
            prompt.push_str("========================================\n");
            prompt.push_str("STAGE: Design (System Architecture)\n");
            prompt.push_str("========================================\n");
            if injected_artifacts.contains(&"prd.md") {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str(&format!(
                    "1. The PRD document is provided above (pre-loaded or preview).{}\n",
                    preview_note
                ));
            } else {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str("1. Load requirements using get_requirements() tool\n");
            }
            prompt.push_str("2. Design system architecture (2-4 components max)\n");
            prompt.push_str("3. SAVE DESIGN using save_design_doc() tool (MANDATORY)\n\n");
        }
        "plan" => {
            prompt.push_str("========================================\n");
            prompt.push_str("STAGE: Plan (Implementation Tasks)\n");
            prompt.push_str("========================================\n");
            if injected_artifacts.contains(&"design.md") {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str(&format!(
                    "1. The Design document is provided above (pre-loaded or preview).{}\n",
                    preview_note
                ));
            } else {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str("1. Load design using get_design() tool\n");
            }
            prompt.push_str("2. Create 5-12 simple implementation tasks\n");
            prompt.push_str("3. SAVE PLAN using save_plan_doc() tool (MANDATORY)\n\n");
        }
        "coding" => {
            prompt.push_str("========================================\n");
            prompt.push_str("STAGE: Coding (Implementation)\n");
            prompt.push_str("========================================\n");
            if injected_artifacts.contains(&"plan.md") {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str(&format!(
                    "1. The Plan and Design documents are provided above (pre-loaded or preview).{}\n",
                    preview_note
                ));
            } else {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str("1. Load plan using get_plan() tool\n");
            }
            prompt.push_str("2. Implement tasks one by one\n");
            prompt.push_str("3. Update task status using update_task_status() tool\n\n");
        }
        "check" => {
            prompt.push_str("========================================\n");
            prompt.push_str("STAGE: Check (Quality Assurance)\n");
            prompt.push_str("========================================\n");
            if injected_artifacts.len() >= 4 {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str(&format!(
                    "1. All artifacts are provided above (pre-loaded or preview).{}\n",
                    preview_note
                ));
            } else {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str("1. Load all artifacts (requirements, design, plan)\n");
            }
            prompt.push_str("2. Run quality checks\n");
            prompt.push_str("3. Use goto_stage() if issues found\n\n");
        }
        "delivery" => {
            prompt.push_str("========================================\n");
            prompt.push_str("STAGE: Delivery (Final Report)\n");
            prompt.push_str("========================================\n");
            if injected_artifacts.len() >= 4 {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str(&format!(
                    "1. All artifacts are provided above (pre-loaded or preview).{}\n",
                    preview_note
                ));
            } else {
                prompt.push_str("YOUR TASK:\n");
                prompt.push_str("1. Load all artifacts\n");
            }
            prompt.push_str("2. Generate delivery report\n");
            prompt.push_str("3. SAVE using save_delivery_report() tool\n");
            prompt.push_str("4. Copy files using copy_workspace_to_project() tool\n\n");
        }
        _ => {
            prompt.push_str(&format!(
                "Original request: {}\n\n",
                ctx.iteration.description
            ));
        }
    }

    prompt.push_str(&format!("Workspace: {}\n\n", ctx.workspace_path.display()));

    // Add artifact path information
    prompt.push_str(&format!(
        "Artifacts directory: .cowork-v2/iterations/{}/artifacts/\n\n",
        ctx.iteration.id
    ));

    // Add explicit instruction to use tools
    prompt.push_str("IMPORTANT: You have access to tools and MUST use them to save your work.\n");
    prompt.push_str("For the ");
    prompt.push_str(stage_name);
    prompt.push_str(
        " stage, you MUST use the appropriate save tool (e.g., save_idea for idea stage).\n\n",
    );

    if let Some(feedback_text) = feedback {
        prompt.push_str(&format!("USER FEEDBACK: {}\n\n", feedback_text));
        prompt.push_str("Please revise your previous work based on this feedback.\n");
    }

    if let Some(extra) = extra_context {
        prompt.push_str("\n═══════════════════════════════════════════════════════════════\n");
        prompt.push_str("📋 ADDITIONAL CONTEXT FROM EXTERNAL AGENT FALLBACK\n");
        prompt.push_str("═══════════════════════════════════════════════════════════════\n");
        prompt.push_str(extra);
        prompt.push_str("\n═══════════════════════════════════════════════════════════════\n");
    }

    // Add language preference instruction
    let lang_instruction = get_language_instruction();
    prompt.push_str(&format!("\n{}\n", lang_instruction));

    (prompt, preview_artifacts)
}

/// Build the prompt for a turn that continues an existing conversation.
///
/// Re-injecting the iteration goal and every upstream artifact made sense when
/// each run started from an empty session — it was the only way the agent could
/// see the PRD. Now that the transcript survives, re-injecting duplicates what
/// is already in context: the previous prompt in this same conversation already
/// contains those documents, so a revision would pay for them twice and the
/// model would see the goal stated twice with slightly different wording.
///
/// So a continuation turn carries only the delta (feedback / new context) plus
/// the reminder that the artifact must be saved again.
fn build_continuation_prompt(
    ctx: &PipelineContext,
    stage_name: &str,
    feedback: Option<&str>,
    extra_context: Option<&str>,
) -> String {
    let mut prompt = format!(
        "You are continuing the {} stage of iteration #{} - '{}'.\n\
         This conversation already contains the iteration goal, the documents you were \
         given and the work you produced. Do NOT re-read those documents and do NOT \
         restate them — work from what is already in context.\n\n",
        stage_name, ctx.iteration.number, ctx.iteration.title
    );

    match feedback {
        Some(text) => {
            prompt.push_str("═══════════════════════════════════════════════════════════════\n");
            prompt.push_str("REVIEW FEEDBACK ON YOUR PREVIOUS WORK\n");
            prompt.push_str("═══════════════════════════════════════════════════════════════\n");
            prompt.push_str(text);
            prompt.push_str("\n═══════════════════════════════════════════════════════════════\n\n");
            prompt.push_str(
                "Address every point above. Keep what already works and change only what \
                 the feedback requires.\n\n",
            );
        }
        None => {
            // Neither feedback nor new context: the run was resumed (after a stop,
            // a provider failure, or a retry). The previous turn may have finished
            // the work or died halfway, and this prompt cannot tell which — so it
            // asks for the cheap check instead of asserting "you were interrupted".
            prompt.push_str(
                "Resume the stage. If the work in this conversation is already complete, \
                 verify it against the files on disk and save it again; otherwise finish \
                 what is still missing.\n\n",
            );
        }
    }

    // Ground truth beats memory: a resumed conversation can outlive the artifact it
    // describes (stage re-run, artifact edited or deleted in between).
    prompt.push_str(&format!(
        "Ground truth is the file system: artifacts live in \
         .cowork-v2/iterations/{}/artifacts/, the code lives in {}. If this conversation \
         and a file disagree, the file wins — re-read it.\n\n",
        ctx.iteration.id,
        ctx.workspace_path.display()
    ));

    prompt.push_str(&format!(
        "IMPORTANT: when you are done you MUST call {} with the complete, updated \
         content — otherwise your revision is lost.\n\n",
        get_save_tool_name(stage_name)
    ));

    if let Some(extra) = extra_context {
        prompt.push_str("\n═══════════════════════════════════════════════════════════════\n");
        prompt.push_str("📋 ADDITIONAL CONTEXT\n");
        prompt.push_str("═══════════════════════════════════════════════════════════════\n");
        prompt.push_str(extra);
        prompt.push_str("\n═══════════════════════════════════════════════════════════════\n");
    }

    prompt.push_str(&format!("\n{}\n", get_language_instruction()));

    prompt
}

/// Simple InvocationContext implementation
pub struct SimpleInvocationContext {
    invocation_id: String,
    agent_name: String,
    user_id: String,
    app_name: String,
    session_id: String,
    branch: String,
    user_content: Content,
    agent: Arc<dyn adk_core::Agent>,
    memory: Option<Arc<dyn adk_core::Memory>>,
    session: Arc<StageSession>,
    run_config: adk_core::RunConfig,
    ended: std::sync::atomic::AtomicBool,
    artifacts: Option<Arc<dyn adk_core::Artifacts>>,
}

impl SimpleInvocationContext {
    /// Build a context for an agent that runs outside the stage pipeline.
    ///
    /// Research / knowledge-generation agents are one-shot: they get a scratch
    /// session that is never persisted, so they do not litter
    /// `iterations/<id>/sessions/` with single-turn transcripts.
    pub fn new_ephemeral(
        ctx: &PipelineContext,
        content: &Content,
        agent: Arc<dyn adk_core::Agent>,
        label: &str,
    ) -> Self {
        // A stop aimed at a pipeline run that already ended must not make the
        // next independent run (PM chat, knowledge regeneration) abort on its
        // very first cancellation check.
        crate::cancellation::clear_stale_cancel_if_idle();
        let session = StageSession::in_memory(&ctx.iteration.id, label);
        Self::new(ctx, content, agent, session)
    }

    /// Build a context bound to `session`.
    ///
    /// The session is shared (`Arc`) with the caller rather than created here:
    /// the executor must be able to append the assistant turn *after* the run,
    /// and must reuse the same conversation for the follow-up turn and for a
    /// critic-driven retry. Constructing a fresh session per invocation is what
    /// previously produced a transcript of prompt-after-prompt with no answers.
    pub fn new(
        ctx: &PipelineContext,
        content: &Content,
        agent: Arc<dyn adk_core::Agent>,
        session: Arc<StageSession>,
    ) -> Self {
        Self {
            invocation_id: uuid::Uuid::new_v4().to_string(),
            agent_name: agent.name().to_string(),
            user_id: "default_user".to_string(),
            app_name: "cowork_forge".to_string(),
            session_id: session.id().to_string(),
            branch: "main".to_string(),
            user_content: content.clone(),
            agent,
            // Memory and Artifacts are ALSO available through dedicated tools
            // (QueryMemoryTool, LoadArtifactTool, etc.). We wire them into the
            // InvocationContext so that framework callbacks, plugins, or future
            // agents that rely on ctx.memory() / ctx.artifacts() work correctly.
            memory: Some(Arc::new(SimpleMemory::new(&ctx.iteration.id))),
            session,
            run_config: adk_core::RunConfig {
                streaming_mode: adk_core::StreamingMode::SSE,
                ..adk_core::RunConfig::default()
            },
            ended: std::sync::atomic::AtomicBool::new(false),
            artifacts: Some(Arc::new(SimpleArtifacts::new(&ctx.iteration.id))),
        }
    }
}

// Implement Clone for SimpleInvocationContext
impl Clone for SimpleInvocationContext {
    fn clone(&self) -> Self {
        Self {
            invocation_id: self.invocation_id.clone(),
            agent_name: self.agent_name.clone(),
            user_id: self.user_id.clone(),
            app_name: self.app_name.clone(),
            session_id: self.session_id.clone(),
            branch: self.branch.clone(),
            user_content: self.user_content.clone(),
            agent: self.agent.clone(),
            memory: self.memory.clone(),
            // Shared, not re-created: a cloned context must observe the same
            // conversation as its origin (workflow agents clone contexts).
            session: self.session.clone(),
            run_config: self.run_config.clone(),
            ended: std::sync::atomic::AtomicBool::new(
                self.ended.load(std::sync::atomic::Ordering::SeqCst),
            ),
            artifacts: self.artifacts.clone(),
        }
    }
}

// Implement InvocationContext trait and its supertraits
#[async_trait::async_trait]
impl adk_core::InvocationContext for SimpleInvocationContext {
    fn agent(&self) -> Arc<dyn adk_core::Agent> {
        self.agent.clone()
    }

    fn memory(&self) -> Option<Arc<dyn adk_core::Memory>> {
        self.memory.clone()
    }

    fn session(&self) -> &dyn adk_core::Session {
        self.session.as_ref()
    }

    fn run_config(&self) -> &adk_core::RunConfig {
        &self.run_config
    }

    fn end_invocation(&self) {
        self.ended.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn ended(&self) -> bool {
        self.ended.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Drives ADK's cooperative cancellation.
    ///
    /// `LlmAgent` polls this before each turn, between stream chunks and before
    /// dispatching tools; workflow wrappers (`LoopAgent`) forward to this
    /// context. Returning the real flag is what makes a stop request or the
    /// stage watchdog actually end the run instead of waiting for the model.
    fn is_cancelled(&self) -> bool {
        crate::cancellation::is_cancelled()
    }
}

// Implement CallbackContext
#[async_trait::async_trait]
impl adk_core::CallbackContext for SimpleInvocationContext {
    fn artifacts(&self) -> Option<Arc<dyn adk_core::Artifacts>> {
        self.artifacts.clone()
    }
}

// Implement ReadonlyContext
#[async_trait::async_trait]
impl adk_core::ReadonlyContext for SimpleInvocationContext {
    fn invocation_id(&self) -> &str {
        &self.invocation_id
    }

    fn agent_name(&self) -> &str {
        &self.agent_name
    }

    fn user_id(&self) -> &str {
        &self.user_id
    }

    fn app_name(&self) -> &str {
        &self.app_name
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn branch(&self) -> &str {
        &self.branch
    }

    fn user_content(&self) -> &Content {
        &self.user_content
    }
}



/// Minimal in-memory + file-backed artifact store for the InvocationContext.
///
/// This is a thin adapter over the iteration's artifacts directory. Most agents
/// should continue to use dedicated artifact tools (load_artifact, save_artifact)
/// for validation and schema enforcement; this store exists so that framework
/// callbacks and plugins can access artifacts through `CallbackContext::artifacts()`.
struct SimpleArtifacts {
    artifacts_dir: std::path::PathBuf,
}

impl SimpleArtifacts {
    fn new(iteration_id: &str) -> Self {
        let artifacts_dir = crate::persistence::get_cowork_dir()
            .map(|dir| dir.join("iterations").join(iteration_id).join("artifacts"))
            .unwrap_or_else(|_| {
                std::path::PathBuf::from(".cowork-v2")
                    .join("iterations")
                    .join(iteration_id)
                    .join("artifacts")
            });
        // 不在这里建目录：只要构造一次调用上下文就会落下 iterations/<id>/artifacts。
        // 自主调研用的临时迭代（iter-N-<ts>）因此每次都留下一个空壳目录，
        // 在 .cowork-v2/iterations 里越积越多。改到第一次真正写入时再建。
        Self { artifacts_dir }
    }

    fn safe_name(name: &str) -> Option<String> {
        let sanitized: String = name
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
            .collect();
        if sanitized.is_empty() || sanitized != name {
            None
        } else {
            Some(sanitized)
        }
    }

    fn path_for(&self, name: &str) -> Option<std::path::PathBuf> {
        Self::safe_name(name).map(|n| self.artifacts_dir.join(n))
    }
}

#[async_trait::async_trait]
impl adk_core::Artifacts for SimpleArtifacts {
    async fn save(&self, name: &str, data: &adk_core::Part) -> adk_core::Result<i64> {
        let path = self.path_for(name).ok_or_else(|| {
            adk_core::AdkError::tool(format!("Invalid artifact name: {}", name))
        })?;
        // 目录按需创建（构造时不再落盘，见 `new`）
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                adk_core::AdkError::tool(format!("Failed to create artifacts dir: {}", e))
            })?;
        }

        match data {
            adk_core::Part::Text { text } => {
                std::fs::write(&path, text).map_err(|e| {
                    adk_core::AdkError::tool(format!("Failed to write artifact {}: {}", name, e))
                })?;
            }
            adk_core::Part::InlineData { mime_type, data, .. } => {
                let ext = match mime_type.as_str() {
                    "text/markdown" | "text/plain" => "txt",
                    "application/json" => "json",
                    "image/png" => "png",
                    "image/jpeg" => "jpg",
                    _ => "bin",
                };
                let path = path.with_extension(ext);
                std::fs::write(&path, data).map_err(|e| {
                    adk_core::AdkError::tool(format!("Failed to write artifact {}: {}", name, e))
                })?;
            }
            adk_core::Part::FileData { file_uri, .. } => {
                // We cannot meaningfully save a URI reference to local disk.
                return Err(adk_core::AdkError::tool(format!(
                    "Cannot save FileData artifact with URI: {}",
                    file_uri
                )));
            }
            _ => {
                return Err(adk_core::AdkError::tool(
                    "Unsupported artifact part type".to_string(),
                ));
            }
        }
        Ok(1)
    }

    async fn load(&self, name: &str) -> adk_core::Result<adk_core::Part> {
        let path = self.path_for(name).ok_or_else(|| {
            adk_core::AdkError::tool(format!("Invalid artifact name: {}", name))
        })?;

        let data = std::fs::read(&path).map_err(|e| {
            adk_core::AdkError::tool(format!("Failed to read artifact {}: {}", name, e))
        })?;

        // Try to return as text for UTF-8 content, otherwise inline binary.
        if let Ok(text) = String::from_utf8(data.clone()) {
            Ok(adk_core::Part::Text { text })
        } else {
            let mime_type = match path.extension().and_then(|e| e.to_str()) {
                Some("png") => "image/png",
                Some("jpg") | Some("jpeg") => "image/jpeg",
                _ => "application/octet-stream",
            }
            .to_string();
            Ok(adk_core::Part::InlineData {
                mime_type,
                data,
                uri: None,
                annotations: None,
            })
        }
    }

    async fn list(&self) -> adk_core::Result<Vec<String>> {
        let mut names = Vec::new();
        if self.artifacts_dir.exists() {
            for entry in std::fs::read_dir(&self.artifacts_dir).map_err(|e| {
                adk_core::AdkError::tool(format!("Failed to list artifacts: {}", e))
            })? {
                let entry = entry.map_err(|e| adk_core::AdkError::tool(format!("Failed to read artifact entry: {}", e)))?;
                if entry.file_type().map(|t| t.is_file()).unwrap_or(false)
                    && let Some(name) = entry.file_name().to_str()
                {
                    names.push(name.to_string());
                }
            }
        }
        Ok(names)
    }
}

/// Minimal memory adapter for the InvocationContext.
///
/// Delegates to the project's persisted memory store. Agents should prefer the
/// dedicated `query_memory` tool for richer filtering; this adapter lets the
/// framework call `InvocationContext::memory()` without returning `None`.
struct SimpleMemory {
    iteration_id: String,
}

impl SimpleMemory {
    fn new(iteration_id: &str) -> Self {
        Self {
            iteration_id: iteration_id.to_string(),
        }
    }
}

#[async_trait::async_trait]
impl adk_core::Memory for SimpleMemory {
    async fn search(&self, query: &str) -> adk_core::Result<Vec<adk_core::MemoryEntry>> {
        let store = crate::persistence::MemoryStore::new();
        let memory_query = crate::domain::MemoryQuery {
            scope: crate::domain::MemoryScope::Smart,
            query_type: crate::domain::MemoryQueryType::All,
            keywords: query.split_whitespace().map(|s| s.to_string()).collect(),
            limit: Some(20),
        };

        let result = store.query(&memory_query, Some(&self.iteration_id)).map_err(|e| {
            adk_core::AdkError::memory(format!("Failed to query memory: {}", e))
        })?;

        let mut entries = Vec::new();
        for decision in result.decisions {
            let decision_text = format!(
                "Decision: {}\nContext: {}\nOutcome: {}\nConsequences: {}",
                decision.title,
                decision.context,
                decision.decision,
                if decision.consequences.is_empty() {
                    "None recorded".to_string()
                } else {
                    decision.consequences.join(", ")
                }
            );
            entries.push(adk_core::MemoryEntry {
                content: adk_core::Content::new("model").with_text(decision_text),
                author: "project".to_string(),
            });
        }
        for pattern in result.patterns {
            let pattern_text = format!(
                "Pattern: {}\nDescription: {}\nUsage: {}\nTags: {}",
                pattern.name,
                pattern.description,
                if pattern.usage.is_empty() {
                    "Not specified".to_string()
                } else {
                    pattern.usage.join(", ")
                },
                if pattern.tags.is_empty() {
                    "None".to_string()
                } else {
                    pattern.tags.join(", ")
                }
            );
            entries.push(adk_core::MemoryEntry {
                content: adk_core::Content::new("model").with_text(pattern_text),
                author: "project".to_string(),
            });
        }
        for insight in result.insights {
            entries.push(adk_core::MemoryEntry {
                content: adk_core::Content::new("model").with_text(insight.content),
                author: insight.stage,
            });
        }
        Ok(entries)
    }
}


/// Helper to extract text from Content object
pub fn extract_text_from_content(content: &Content) -> Option<String> {
    let mut text = String::new();
    for part in &content.parts {
        if let Some(part_text) = part.text() {
            text.push_str(part_text);
        }
    }
    if text.is_empty() { None } else { Some(text) }
}

/// Text produced by each agent in one stage run.
///
/// A stage can be a whole workflow — PRD is `LoopAgent[prd_actor, prd_critic]` —
/// and the two voices must not be merged into one transcript entry: the actor
/// would read the critic's verdict as something it said itself, and the critic's
/// complaints would read back as the actor's own conclusions.
#[derive(Default)]
struct TurnLog {
    /// `(author, text)`, in the order each author first produced text.
    entries: Vec<(String, String)>,
}

impl TurnLog {
    fn record(&mut self, author: &str, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let author = if author.trim().is_empty() { "assistant" } else { author };

        // Deltas of the same turn arrive back to back: appending to the last
        // entry keeps the message boundaries intact without merging separate
        // turns of the same agent.
        if let Some((last_author, last_text)) = self.entries.last_mut()
            && last_author == author
        {
            last_text.push_str(text);
            return;
        }
        self.entries.push((author.to_string(), text.to_string()));
    }

    /// True when more than one agent contributed, i.e. the transcript needs
    /// author labels to be readable.
    fn is_multi_author(&self) -> bool {
        self.entries.len() > 1
    }
}

/// Persist one transcript entry per agent, with leaked tool-call markup removed.
fn record_turns(session: &StageSession, turns: &TurnLog, fallback: &str) {
    if turns.entries.is_empty() {
        session.record_model_turn(&strip_leaked_tool_call_markup(fallback));
        return;
    }

    let multi = turns.is_multi_author();
    for (author, text) in &turns.entries {
        let cleaned = strip_leaked_tool_call_markup(text);
        if cleaned.is_empty() {
            continue;
        }
        if multi {
            session.record_model_turn(&format!("[{}]\n{}", author, cleaned));
        } else {
            session.record_model_turn(&cleaned);
        }
    }
}

/// Try to recover a document the model wrote but never saved.
///
/// Only a fragment that begins with a level-1 heading is considered: narration
/// without one is not a document, and writing it would manufacture exactly the
/// "the artifact exists" signal that validation is meant to protect.
fn recover_artifact_from_turns(turns: &TurnLog, followup: &TurnLog) -> Option<String> {
    let mut best: Option<String> = None;
    for log in [turns, followup] {
        for (_, text) in &log.entries {
            let cleaned = strip_leaked_tool_call_markup(text);
            if let Some(doc) = markdown_body(&cleaned)
                && best.as_ref().is_none_or(|current| doc.len() > current.len())
            {
                best = Some(doc);
            }
        }
    }
    best
}

/// Slice the text from its first level-1 heading to the end.
fn markdown_body(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.trim_start().starts_with("# "))?;
    let body = lines[start..].join("\n");
    let body = body.trim();
    if body.is_empty() {
        None
    } else {
        Some(body.to_string())
    }
}

fn write_artifact(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)
}

/// True when this event replays the whole turn instead of a delta.
///
/// In SSE mode `LlmAgent` yields every chunk and then, on the final
/// non-`partial` chunk, substitutes the **accumulated** content so the consumer
/// can persist a complete turn. Appending that event to the deltas that produced
/// it duplicates the whole answer — once in the UI and once in the transcript
/// that the next turn reads back.
fn is_content_aggregate(event: &Event) -> bool {
    event
        .llm_response
        .provider_metadata
        .as_ref()
        .and_then(|meta| meta.get("content_complete"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Control tokens models use for tool calling, which leak into text when the
/// serving endpoint fails to turn them into a `tool_calls` entry.
///
/// DeepSeek's DSML markup is the one actually observed on
/// NVIDIA's OpenAI-compatible endpoint with `deepseek-v4.1-flash`: the model
/// emitted `<｜DSML｜function_calls>` (only `<｜DSML｜ calls>` survived) as
/// *content*, so `save_prd_doc` never ran and the artifact was never written.
const LEAKED_TOOL_CALL_MARKERS: &[&str] = &[
    "<｜DSML｜",
    "<｜tool▁",
    "<tool_call>",
    "<|python_tag|>",
    "[TOOL_CALLS]",
    "<|action_start|>",
];

/// Which marker leaked into `text`, if any.
fn leaked_tool_call_marker(text: &str) -> Option<&'static str> {
    LEAKED_TOOL_CALL_MARKERS
        .iter()
        .find(|marker| text.contains(**marker))
        .copied()
}

/// Drop leaked tool-call markup from text that is about to be stored.
///
/// The transcript is fed back to the model on the next turn; keeping a mangled
/// control token in it invites the model to produce the same broken syntax
/// again.
fn strip_leaked_tool_call_markup(text: &str) -> String {
    let mut cleaned = text.to_string();
    for marker in LEAKED_TOOL_CALL_MARKERS {
        if cleaned.contains(marker) {
            cleaned = cleaned.replace(marker, "");
        }
    }
    cleaned.trim().to_string()
}

/// Helper to extract text from Event
pub fn extract_text_from_event(event: &Event) -> Option<String> {
    // Event has methods to extract different types of content
    // Only extract text content, ignore tool calls/results/errors
    if let Some(content) = event.content() {
        // Extract text from Content parts
        let mut text = String::new();
        for part in &content.parts {
            if let Some(part_text) = part.text() {
                text.push_str(part_text);
            }
        }
        Some(text)
    } else {
        // Not a content event (could be tool call, result, or error)
        None
    }
}

/// Validate that a stage artifact contains meaningful content.
///
/// This prevents downstream stages from consuming placeholder output such as
/// "TODO", "FIXME", or near-empty documents. Returns `Ok(())` when the
/// content looks valid, otherwise returns an error message describing the issue.
fn validate_artifact_content(stage_name: &str, content: &str) -> std::result::Result<(), String> {
    const PLACEHOLDER_MARKERS: &[&str] = &[
        "TODO",
        "TBD",
        "FIXME",
        "PLACEHOLDER",
        "NOT IMPLEMENTED",
        "LOREM IPSUM",
        "<insert",
        "待补充",
        "待完善",
    ];

    let trimmed = content.trim();

    if trimmed.is_empty() {
        return Err(format!("Stage '{}' produced an empty artifact", stage_name));
    }

    // Structural expectations per document stage. These thresholds are set to
    // reject stubs, NOT to judge writing quality — a concise but complete
    // document must pass. Quality judgement belongs to the critic agent, which
    // can read context; a character counter cannot.
    let (min_chars, min_headings, min_body_chars) = match stage_name {
        "idea" => (120, 1, 50),
        "prd" => (400, 2, 200),
        "design" => (400, 2, 200),
        "plan" => (400, 2, 200),
        "check" => (200, 1, 80),
        "delivery" => (200, 1, 80),
        _ => (150, 1, 60),
    };

    let char_count = trimmed.chars().count();
    if char_count < min_chars {
        return Err(format!(
            "Stage '{}' artifact is too short: {} characters, expected at least {}. Write the complete document.",
            stage_name, char_count, min_chars
        ));
    }

    let num_lines = trimmed.lines().filter(|l| !l.trim().is_empty()).count();

    let headings = count_markdown_headings(trimmed);
    if headings < min_headings {
        return Err(format!(
            "Stage '{}' artifact has {} markdown heading(s), expected at least {}. Use a clear '#'/'##' structure.",
            stage_name, headings, min_headings
        ));
    }

    // Placeholder detection: a document that is mostly TODOs is not a deliverable.
    // A few TODO mentions inside real content are legitimate (e.g. a roadmap),
    // so we look at the ratio instead of naive substring matching.
    let placeholder_lines = trimmed
        .lines()
        .filter(|line| {
            let upper = line.to_uppercase();
            !line.trim().is_empty() && PLACEHOLDER_MARKERS.iter().any(|m| upper.contains(&m.to_uppercase()))
        })
        .count();

    let body_chars = body_char_count(trimmed, PLACEHOLDER_MARKERS);

    let placeholder_ratio = if num_lines > 0 {
        placeholder_lines as f64 / num_lines as f64
    } else {
        0.0
    };

    if placeholder_ratio > 0.3 {
        return Err(format!(
            "Stage '{}' artifact is mostly placeholders: {} of {} non-empty lines contain TODO/TBD/placeholder markers. Fill in the real content.",
            stage_name, placeholder_lines, num_lines
        ));
    }

    if body_chars < min_body_chars {
        return Err(format!(
            "Stage '{}' artifact has only {} characters of body text (excluding headings and placeholders), expected at least {}. Expand the actual content.",
            stage_name, body_chars, min_body_chars
        ));
    }

    Ok(())
}

/// Count markdown ATX headings (`#` … `######` followed by a space).
fn count_markdown_headings(content: &str) -> usize {
    content
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            hashes > 0 && hashes <= 6 && trimmed[hashes..].starts_with(' ')
        })
        .count()
}

/// Characters of actual prose, excluding headings and placeholder-only lines.
fn body_char_count(content: &str, placeholder_markers: &[&str]) -> usize {
    content
        .lines()
        .map(|line| line.trim())
        .filter(|line| {
            if line.is_empty() || line.starts_with('#') {
                return false;
            }
            let upper = line.to_uppercase();
            !placeholder_markers.iter().any(|m| upper.contains(&m.to_uppercase()))
        })
        .map(|line| line.chars().count())
        .sum()
}

// ============================================================================
// Unit tests — completion evidence & artifact validation
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_file(dir: &Path, name: &str, content: &str) {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
    }

    #[test]
    fn test_snapshot_detects_created_file() {
        let dir = TempDir::new().unwrap();
        let snapshot = WorkspaceSnapshot::capture(dir.path());

        assert!(snapshot.changed_paths(dir.path()).is_empty());

        write_file(dir.path(), "src/main.rs", "fn main() {}");
        assert_eq!(snapshot.changed_paths(dir.path()), vec!["src/main.rs"]);
    }

    #[test]
    fn test_snapshot_detects_modified_file() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "a.txt", "v1");
        let snapshot = WorkspaceSnapshot::capture(dir.path());

        // Different length guarantees detection even with coarse mtime.
        write_file(dir.path(), "a.txt", "v2-with-more-content");
        assert_eq!(snapshot.changed_paths(dir.path()), vec!["a.txt"]);
    }

    #[test]
    fn test_snapshot_ignores_build_and_dependency_dirs() {
        let dir = TempDir::new().unwrap();
        let snapshot = WorkspaceSnapshot::capture(dir.path());

        write_file(dir.path(), "node_modules/pkg/index.js", "x");
        write_file(dir.path(), "target/debug/app", "x");
        write_file(dir.path(), ".git/HEAD", "x");

        assert!(
            snapshot.changed_paths(dir.path()).is_empty(),
            "build/dependency dirs must not count as agent output"
        );
    }

    #[test]
    fn test_complete_prd_passes_validation() {
        let content = r#"# Product Requirements Document

## Overview
This iteration builds a task tracker for small teams, covering creation,
assignment and completion of tasks with a shared board.

## Requirements
- Users can create, edit and archive tasks with title, assignee and due date.
- The board groups tasks by status and supports drag-free status changes.
- Every change is persisted locally and restored on restart.

## Acceptance Criteria
A reviewer can create three tasks, move them across columns and confirm the
state survives an application restart.
"#;
        assert!(validate_artifact_content("prd", content).is_ok());
    }

    #[test]
    fn test_short_artifact_is_rejected() {
        let err = validate_artifact_content("prd", "# PRD\n\nTiny.").unwrap_err();
        assert!(err.contains("too short"), "unexpected error: {err}");
    }

    #[test]
    fn test_placeholder_heavy_artifact_is_rejected() {
        let mut content = String::from("# PRD\n\n## Overview\n");
        for _ in 0..12 {
            content.push_str("- TODO: fill in this section later\n");
        }
        content.push_str("## Notes\nSome real content that is long enough to look plausible.\n");

        let err = validate_artifact_content("prd", &content).unwrap_err();
        assert!(
            err.contains("placeholder") || err.contains("body text"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_todo_mentioned_as_roadmap_item_is_allowed() {
        // A real document may legitimately mention TODO in one line out of many.
        let content = r#"# Delivery Report

## Summary
The iteration delivered a working task board with persistence and filtering.

## Known Limitations
- TODO management is not part of this scope.
- Bulk import is deferred to the next iteration.

## Verification
All acceptance tests pass and the build is clean.
"#;
        assert!(validate_artifact_content("delivery", content).is_ok());
    }

    #[test]
    fn test_missing_headings_is_rejected() {
        let content = "Just a wall of text without any markdown structure. ".repeat(20);
        let err = validate_artifact_content("plan", &content).unwrap_err();
        assert!(err.contains("heading"), "unexpected error: {err}");
    }

    #[test]
    fn test_count_markdown_headings() {
        assert_eq!(count_markdown_headings("# A\n## B\n#### D\nnot a heading\n"), 3);
        // `#include` is code, not a heading
        assert_eq!(count_markdown_headings("#include <stdio.h>\n"), 0);
    }

    fn test_context(workspace: &Path) -> PipelineContext {
        let project = crate::domain::Project::new("temp");
        let iteration =
            crate::domain::Iteration::create_genesis(&project, "Test iteration".into(), "Build a task board".into());
        PipelineContext::new(project, iteration, workspace.to_path_buf())
    }

    #[test]
    fn continuation_prompt_drops_the_reinjected_artifacts() {
        // The whole point of keeping the transcript: a revision turn must not
        // pay for the upstream documents a second time.
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        write_file(
            dir.path(),
            "artifacts/idea.md",
            "# Idea\n\nA task board with columns, drag-free status changes and local persistence.",
        );

        let ctx = test_context(&workspace);

        let (first_turn, previews) = build_prompt(&ctx, "prd", None, None);
        assert!(
            previews.is_empty(),
            "a small artifact is injected in full and must not raise a preview notice"
        );
        assert!(
            first_turn.contains("A task board with columns"),
            "the first turn must carry the upstream artifact"
        );

        let revision = build_continuation_prompt(&ctx, "prd", Some("add offline mode"), None);
        assert!(
            !revision.contains("A task board with columns"),
            "a continuation must not re-inject the artifact"
        );
        assert!(revision.contains("add offline mode"), "feedback must survive");
        assert!(
            revision.contains("save_prd_doc"),
            "a revision must still remember to persist the artifact"
        );
        assert!(
            revision.chars().count() < first_turn.chars().count(),
            "continuation prompt must be strictly smaller than a full re-injection"
        );
    }

    // ------------------------------------------------------------------
    // Upstream artifact injection budget (C02)
    // ------------------------------------------------------------------

    #[test]
    fn artifact_at_injection_budget_is_preloaded_in_full() {
        let content = "x".repeat(FULL_INJECTION_MAX_CHARS);
        let block = format_artifact_block("PRD Document", &content, "load_prd_doc()");

        assert!(
            block.contains("PRE-LOADED"),
            "an artifact at the 16K budget must not be downgraded to a preview"
        );
        assert!(block.contains(", complete)"));
        assert!(!block.contains("PREVIEW"));
        assert!(block.contains(&content), "the full document must be present");
    }

    #[test]
    fn artifact_over_budget_gets_full_preview_and_load_instruction() {
        let head = "a".repeat(PREVIEW_MAX_CHARS);
        let tail = "b".repeat(64);
        let content = format!("{head}{tail}");
        let block = format_artifact_block("PRD Document", &content, "load_prd_doc()");

        assert!(
            block.contains("PREVIEW"),
            "an over-budget artifact must still be marked as a preview"
        );
        assert!(block.contains(&head), "the whole 16K preview must be present");
        assert!(
            !block.contains(&tail),
            "content beyond the preview budget must be omitted"
        );
        assert!(
            block.contains("load_prd_doc()"),
            "the agent must be told to load the full document"
        );
        assert!(block.contains(&PREVIEW_MAX_CHARS.to_string()));
    }

    #[test]
    fn first_turn_prompt_carries_the_iteration_goal() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let ctx = test_context(&workspace);

        let prompt = build_prompt(&ctx, "idea", None, None).0;
        assert!(prompt.contains("Build a task board"));
        assert!(prompt.contains("save_idea"));
    }

    #[test]
    fn preview_notice_tracks_only_artifacts_injected_this_turn() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let artifacts = dir.path().join("artifacts");
        std::fs::create_dir_all(&artifacts).unwrap();
        let ctx = test_context(&workspace);

        // Exactly at the budget: injected complete, so no notice is warranted.
        std::fs::write(
            artifacts.join("idea.md"),
            "x".repeat(FULL_INJECTION_MAX_CHARS),
        )
        .unwrap();
        let (prompt, previews) = build_prompt(&ctx, "prd", None, None);
        assert!(previews.is_empty(), "an at-budget artifact is complete");
        assert!(prompt.contains("PRE-LOADED"));

        // One character over: this turn really did inject only a preview.
        std::fs::write(
            artifacts.join("idea.md"),
            "x".repeat(FULL_INJECTION_MAX_CHARS + 1),
        )
        .unwrap();
        let (prompt, previews) = build_prompt(&ctx, "prd", None, None);
        assert_eq!(previews, vec!["idea.md"]);
        assert!(prompt.contains("PREVIEW:"));

        // check_report.md is over budget but build_prompt never injects it.
        // The old disk-size scan listed it anyway; the notice must not.
        std::fs::write(
            artifacts.join("check_report.md"),
            "y".repeat(FULL_INJECTION_MAX_CHARS + 1),
        )
        .unwrap();
        let (_, check_previews) = build_prompt(&ctx, "check", None, None);
        assert!(check_previews.contains(&"idea.md"));
        assert!(!check_previews.contains(&"check_report.md"));
    }

    #[test]
    fn resume_prompt_without_feedback_points_at_the_files() {        // A resumed run cannot know whether the previous turn finished, so the
        // prompt must offer both branches and say which source wins on conflict.
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let ctx = test_context(&workspace);

        let prompt = build_continuation_prompt(&ctx, "prd", None, None);

        assert!(
            prompt.contains("already complete"),
            "the prompt must not assume the previous turn died halfway"
        );
        assert!(
            prompt.contains("the file wins"),
            "conflicting context must defer to disk"
        );
        assert!(prompt.contains(&workspace.display().to_string()));
    }

    #[test]
    fn test_summarize_stream_errors_truncates() {
        let errors = vec![
            "first error".to_string(),
            "x".repeat(1000),
            "third".to_string(),
            "fourth".to_string(),
        ];
        let summary = summarize_stream_errors(&errors);
        assert!(summary.contains("first error"));
        assert!(summary.contains("(+1 more)"));
        assert!(summary.len() < 800);
    }

    // ------------------------------------------------------------------
    // Stream assembly: aggregate replay, author attribution, leaked markup
    // ------------------------------------------------------------------

    fn event_with_metadata(author: &str, text: &str, complete: bool) -> Event {
        let mut event = Event::new("inv-1");
        event.author = author.to_string();
        event.set_content(Content::new("model").with_text(text));
        if complete {
            event.llm_response.provider_metadata =
                Some(serde_json::json!({ "content_complete": true }));
        }
        event
    }

    #[test]
    fn aggregate_event_is_detected_but_deltas_are_not() {
        // `LlmAgent` marks the final chunk of a turn with `content_complete` and
        // puts the whole turn in it. Appending that to the deltas it repeats the
        // answer — which is exactly what the UI and the transcript showed.
        assert!(is_content_aggregate(&event_with_metadata("prd_actor", "a", true)));
        assert!(!is_content_aggregate(&event_with_metadata("prd_actor", "a", false)));
    }

    #[test]
    fn turn_log_merges_deltas_but_not_authors() {
        let mut turns = TurnLog::default();
        turns.record("prd_actor", "Writing ");
        turns.record("prd_actor", "the doc.");
        turns.record("prd_critic", "Artifact missing.");

        assert_eq!(turns.entries.len(), 2, "one entry per contiguous turn");
        assert_eq!(turns.entries[0].1, "Writing the doc.");
        assert_eq!(turns.entries[1].0, "prd_critic");
        assert!(turns.is_multi_author());
    }

    #[test]
    fn transcript_labels_each_agent_so_the_actor_does_not_own_the_critique() {
        let session = StageSession::in_memory("iter-test", "prd");
        let mut turns = TurnLog::default();
        turns.record("prd_actor", "PRD drafted, saving now.");
        turns.record("prd_critic", "load_prd_doc failed: file not found.");

        record_turns(&session, &turns, "");

        let history = session.conversation_history();
        assert_eq!(history.len(), 2);
        let first = history[0].parts[0].text().unwrap_or_default();
        let second = history[1].parts[0].text().unwrap_or_default();
        assert!(first.starts_with("[prd_actor]"), "got: {first}");
        assert!(second.starts_with("[prd_critic]"), "got: {second}");
    }

    #[test]
    fn single_author_transcript_stays_unlabelled() {
        let session = StageSession::in_memory("iter-test", "idea");
        let mut turns = TurnLog::default();
        turns.record("idea_agent", "Idea recorded.");

        record_turns(&session, &turns, "");

        let history = session.conversation_history();
        let text = history[0].parts[0].text().unwrap_or_default();
        assert_eq!(text, "Idea recorded.");
    }

    #[test]
    fn leaked_tool_call_markup_is_recognised_and_stripped() {
        // Observed on NVIDIA's OpenAI-compatible endpoint with
        // deepseek-v4.1-flash: the model's `save_prd_doc` call arrived as
        // content starting with this token, so the file was never written.
        let raw = "<｜DSML｜ calls>\nNow let me generate and save the PRD.";
        assert_eq!(leaked_tool_call_marker(raw), Some("<｜DSML｜"));
        assert_eq!(
            strip_leaked_tool_call_markup(raw),
            "calls>\nNow let me generate and save the PRD."
        );

        let clean = "The PRD has been written to artifacts/prd.md.";
        assert!(leaked_tool_call_marker(clean).is_none());
        assert_eq!(strip_leaked_tool_call_markup(clean), clean);
    }

    #[test]
    fn artifact_is_recoverable_from_prose_but_not_from_narration() {
        let mut turns = TurnLog::default();
        turns.record(
            "prd_actor",
            "Now let me generate the document.\n\n# Task Board PRD\n\n## Overview\n\
             A board with columns, drag-free status changes and local persistence, built \
             for a single user who wants to keep track of work without a server.\n\n\
             ## Requirements\n\
             Users can create, move and archive tasks. Every change is persisted locally \
             and restored on restart. Columns are fixed to the three workflow states so \
             the board stays readable on a small screen.\n\n\
             ## Acceptance Criteria\n\
             A reviewer can create three tasks, move them across columns and confirm the \
             state survives an application restart.\n",
        );

        let recovered = recover_artifact_from_turns(&turns, &TurnLog::default())
            .expect("a heading-flanked document must be recoverable");
        assert!(recovered.starts_with("# Task Board PRD"));
        assert!(!recovered.contains("Now let me generate"));
        assert!(validate_artifact_content("prd", &recovered).is_ok());

        // Pure narration has no document in it and must not land on disk as one.
        let mut narration = TurnLog::default();
        narration.record(
            "prd_actor",
            "I'll start by detecting the mode, then load the existing codebase.",
        );
        assert!(recover_artifact_from_turns(&narration, &TurnLog::default()).is_none());
    }
}
