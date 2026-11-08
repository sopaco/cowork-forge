// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex};
use std::fs;
use tauri::{Emitter, Manager, State, Window};
use cowork_core::interaction::{InteractiveBackend, InputResponse, MessageContext, MessageType};
use std::collections::{HashMap, HashSet};
use tokio::sync::oneshot;
use anyhow::Context;
use serde_json::Value;

// GUI-specific modules
mod gui_types;
mod ui_state;
mod commands;
mod autonomy_host;
mod project_runner;
mod project_manager;
mod iteration_commands;
mod static_server;
mod config_commands;
mod tray;

use project_manager::*;
use gui_types::{PendingInputRecord, SubmitInputResult, INPUT_REQUEST_TIMEOUT_SECS};

// Re-export commands from new module structure
use commands::{init_app_handle, init_path_for_app_bundle, file, preview, runner, memory, template, pm, system, import_cmd, autonomy};

/// Emit an event and surface delivery failures without ever failing a pipeline.
///
/// `tauri::Emitter::emit` returns `Result`; silently discarding that result is
/// what made "the round looked finished but nothing arrived" possible. This
/// helper logs a warning and returns `()` so callers stay non-blocking.
pub(crate) fn emit_checked<S: serde::Serialize + Clone>(
    app: &tauri::AppHandle,
    event: &str,
    payload: S,
) {
    if let Err(e) = app.emit(event, payload) {
        tracing::warn!("[GUI] emit {} failed: {}", event, e);
        // Best-effort: also tell the frontend that an event was lost, so the
        // failure is visible to the user rather than only to the log file.
        if event != "event_delivery_error" {
            let _ = app.emit(
                "event_delivery_error",
                serde_json::json!({ "event": event, "error": e.to_string() }),
            );
        }
    }
}

// ============================================================================
// Queueing is a first-class interaction state, not a failure
//
// 底层刻意串行（ExecutionGuard 全局单槽），因此「另一个迭代正在执行」应当
// 呈现为可等待、可重试，而不是 `iteration_failed` + `Failed`。以下三个 helper
// 让所有启动入口用同一套语义，避免排队被误报为失败或误改迭代状态。
// ============================================================================

pub(crate) fn emit_execution_busy(
    app: &tauri::AppHandle,
    requested_iteration_id: &str,
    busy: &cowork_core::execution_guard::ExecutionBusy,
) {
    emit_checked(app, "iteration_busy", serde_json::json!({
        "iteration_id": requested_iteration_id,
        "busy_iteration_id": busy.iteration_id,
        "holder": busy.holder,
    }));
}

/// 启动前快速检查。返回 true 表示本次请求已被排队提示取代，调用方应直接返回，
/// 不得发 `iteration_started`、不得设置 working、不得写任何迭代状态。
pub(crate) fn reject_if_execution_busy(
    app: &tauri::AppHandle,
    requested_iteration_id: &str,
) -> bool {
    match cowork_core::execution_guard::current_execution() {
        Some((holder, iteration_id)) => {
            emit_execution_busy(
                app,
                requested_iteration_id,
                &cowork_core::execution_guard::ExecutionBusy { holder, iteration_id },
            );
            true
        }
        None => false,
    }
}

/// Err 分支统一分流。返回 true 表示是排队冲突，调用方不应清 working 状态——
/// 真正在执行的那个任务仍持有托盘状态。
pub(crate) fn report_execution_failure(
    app: &tauri::AppHandle,
    iteration_id: &str,
    err: &anyhow::Error,
) -> bool {
    match cowork_core::execution_guard::busy_info(err) {
        Some(busy) => {
            emit_execution_busy(app, iteration_id, &busy);
            // 竞态下 Err 分支可能已清掉托盘状态，恢复给真正仍在执行的任务。
            crate::tray::set_working(true);
            true
        }
        None => {
            emit_checked(app, "iteration_failed", (iteration_id, err.to_string()));
            false
        }
    }
}

// ============================================================================
// HITL confirmation contracts
// ============================================================================

/// What happens when a confirmation gate is not answered in time.
const INPUT_TIMEOUT_ACTION: &str = "pause_and_resume";
const INPUT_TIMEOUT_HINT: &str =
    "超时后本轮自动暂停，已完成的工作不会丢失；请在 Iterations 页（或顶部）点击 Continue 恢复本轮，确认门会重新打开。";
// The gate card has its own "Continue" option (id `yes`, meaning "confirm the
// artifact and advance"). Naming that same word here made users click the dead
// option over and over. Always name the *location* of the recovery action.
const INPUT_RECOVERY_HINT: &str =
    "请在 Iterations 页（或顶部）点击 Continue 恢复本轮，或 Retry 重跑当前阶段；确认门卡片内的 Continue 是「确认产物」，不能用于恢复。";

/// Only a gate that was still waiting when its owner died is a recoverable
/// orphan. Finalised records (timeout / answered / dismissed) are history:
/// re-labelling them resurrects an unanswerable confirmation card.
fn is_recoverable_orphan(status: &str) -> bool {
    status == "pending"
}

#[cfg(test)]
mod hitl_state_tests {
    use super::is_recoverable_orphan;

    #[test]
    fn only_a_pending_request_can_be_recovered_as_orphan() {
        assert!(is_recoverable_orphan("pending"));
        for status in ["orphaned", "timeout", "answered", "dismissed", "cancelled", ""] {
            assert!(
                !is_recoverable_orphan(status),
                "a {status:?} record must not resurrect a dead confirmation gate"
            );
        }
    }
}

/// Persist the new status of a pending request. Never returns an error to the
/// caller: a UI-state write failure must not change the outcome of a round.
fn mark_pending_status(
    pending_meta: &Arc<Mutex<HashMap<String, PendingInputRecord>>>,
    request_id: &str,
    status: &str,
) {
    let updated = pending_meta.lock().ok().and_then(|mut meta| {
        meta.get_mut(request_id).map(|record| {
            record.status = status.to_string();
            record.clone()
        })
    });
    if let Some(record) = updated {
        if let Err(e) = ui_state::save_pending_input(&record) {
            tracing::warn!("[HITL] failed to persist pending input status: {}", e);
        }
    }
}

/// Single cleanup path for every way an `input_request` can finish.
///
/// The record is kept (never silently deleted) so a user who comes back after
/// a timeout can still see what was asked and how to resume.
fn finalize_pending_request(
    pending_requests: &Arc<Mutex<HashMap<String, oneshot::Sender<InputResponse>>>>,
    pending_meta: &Arc<Mutex<HashMap<String, PendingInputRecord>>>,
    app_handle: &tauri::AppHandle,
    request_id: &str,
    status: &str,
    reason: &str,
) {
    if let Ok(mut pending) = pending_requests.lock() {
        pending.remove(request_id);
    }
    mark_pending_status(pending_meta, request_id, status);
    emit_checked(
        app_handle,
        "input_request_state",
        serde_json::json!({
            "request_id": request_id,
            "status": status,
            "reason": reason,
            "hint": INPUT_RECOVERY_HINT,
        }),
    );
}

/// Mark pending requests recovered from disk as `orphaned`.
///
/// After a process restart there is no `oneshot::Sender` for them, so they can
/// no longer be answered directly. Keeping them visible with an explicit hint
/// is what lets the user click Continue instead of staring at a dead gate.
fn restore_pending_metadata(state: &AppState) {
    for file in ui_state::load_all_pending_inputs() {
        let mut record = file.request;
        // Only a gate that was still waiting when its owner died is an orphan.
        // A finalised record (timeout / answered / dismissed) is history;
        // re-labelling it "orphaned" resurrects a dead, unanswerable card.
        if !is_recoverable_orphan(&record.status) {
            continue;
        }
        record.status = "orphaned".to_string();
        if let Ok(mut meta) = state.pending_meta.lock() {
            meta.entry(record.request_id.clone())
                .or_insert_with(|| record.clone());
        }
        if let Err(e) = ui_state::save_pending_input(&record) {
            tracing::warn!("[HITL] failed to mark restored request orphaned: {}", e);
        }
    }
}

// ============================================================================
// TauriBackend - GUI implementation of InteractiveBackend
// ============================================================================

pub struct TauriBackend {
    app_handle: tauri::AppHandle,
    pending_requests: Arc<Mutex<HashMap<String, oneshot::Sender<InputResponse>>>>,
    pending_meta: Arc<Mutex<HashMap<String, PendingInputRecord>>>,
}

impl TauriBackend {
    pub fn new(
        app_handle: tauri::AppHandle,
        pending_requests: Arc<Mutex<HashMap<String, oneshot::Sender<InputResponse>>>>,
        pending_meta: Arc<Mutex<HashMap<String, PendingInputRecord>>>,
    ) -> Self {
        Self {
            app_handle,
            pending_requests,
            pending_meta,
        }
    }
}

#[async_trait::async_trait]
impl InteractiveBackend for TauriBackend {
    async fn show_message(&self, level: cowork_core::interaction::MessageLevel, content: String) {
        // Emit without agent context (used by show_message default impl)
        emit_checked(&self.app_handle, "agent_event", serde_json::json!({
            "content": content,
            "agent_name": "System",
            "message_type": "normal",
            "level": format!("{:?}", level)
        }));
    }

    async fn show_message_with_context(&self, level: cowork_core::interaction::MessageLevel, content: String, context: MessageContext) {
        // C02: context truncation notices ride the existing backend channel
        // but need their own event so the UI can show a persistent system
        // message (and persist it with the chat history).
        if let Some(rest) = content.strip_prefix("[CONTEXT_NOTICE:") {
            if let Some((kind, message)) = rest.split_once(']') {
                emit_checked(&self.app_handle, "context_notice", serde_json::json!({
                    "kind": kind.trim(),
                    "message": message.trim(),
                    "stage_name": context.stage_name,
                }));
                return;
            }
        }

        // Use the actual agent name from context (not inferred from keywords)
        let message_type_str = match &context.message_type {
            MessageType::Normal => "normal",
            MessageType::Thinking => "thinking",
            MessageType::ToolCall { .. } => "tool_call",
            MessageType::ToolResult { .. } => "tool_result",
            MessageType::Streaming { .. } => "streaming",
        };

        // Update tray icon to reflect the current agent (dynamic agent icon)
        crate::tray::set_current_agent(Some(context.agent_name.clone()));

        // Emit agent_event for frontend processing display
        emit_checked(&self.app_handle, "agent_event", serde_json::json!({
            "content": content,
            "agent_name": context.agent_name,
            "message_type": message_type_str,
            "stage_name": context.stage_name,
            "level": format!("{:?}", level),
            "details": &context.message_type
        }));
    }

    async fn send_streaming(
        &self,
        content: String,
        agent_name: &str,
        is_thinking: bool,
        is_first: bool,
        is_last: bool,
    ) {
        // Update tray icon to reflect the current agent (dynamic agent icon).
        // set_current_agent skips work when the agent hasn't changed, so this
        // is safe to call on every streaming chunk.
        crate::tray::set_current_agent(Some(agent_name.to_string()));

        // Full streaming contract. `commands/pm.rs::TauriStreamCallback` is the
        // reference implementation and already emits all five fields.
        emit_checked(&self.app_handle, "agent_streaming", serde_json::json!({
            "content": content,
            "agent_name": agent_name,
            "is_thinking": is_thinking,
            "is_first": is_first,
            "is_last": is_last
        }));
    }

    async fn send_tool_call(&self, tool_name: &str, arguments: &Value, agent_name: &str) {
        // Emit tool call event
        emit_checked(&self.app_handle, "tool_call", serde_json::json!({
            "tool_name": tool_name,
            "arguments": arguments,
            "agent_name": agent_name
        }));
    }

    async fn send_tool_result(&self, tool_name: &str, result: &str, success: bool, agent_name: &str) {
        // Emit tool result event
        emit_checked(&self.app_handle, "tool_result", serde_json::json!({
            "tool_name": tool_name,
            "result": result,
            "success": success,
            "agent_name": agent_name
        }));
    }

    async fn request_input(&self, prompt: &str, options: Vec<cowork_core::interaction::InputOption>, _initial_content: Option<String>) -> anyhow::Result<InputResponse> {
        use std::time::Duration;

        // A UUID avoids collisions between two gates opened within the same
        // millisecond (the old timestamp-based id could overwrite the sender).
        let request_id = format!("req-{}", uuid::Uuid::new_v4());
        let now = chrono::Utc::now();
        let created_at = now.to_rfc3339();
        let expires_at = (now + chrono::Duration::seconds(INPUT_REQUEST_TIMEOUT_SECS as i64))
            .to_rfc3339();

        let iteration_id = cowork_core::persistence::get_iteration_id();
        // Resolve the stage from the persisted iteration, never from a literal.
        let stage_name = iteration_id
            .as_deref()
            .and_then(|id| cowork_core::persistence::IterationStore::new().load(id).ok())
            .and_then(|iteration| iteration.current_stage);

        println!("[HITL] Requesting input: {} (ID: {})", prompt, request_id);
        println!("[HITL] Options: {:?}", options.iter().map(|o| &o.id).collect::<Vec<_>>());

        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending_requests.lock()
                .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
            pending.insert(request_id.clone(), tx);
        }

        let record = PendingInputRecord {
            request_id: request_id.clone(),
            iteration_id,
            stage_name,
            prompt: prompt.to_string(),
            options: options.clone(),
            created_at: created_at.clone(),
            expires_at: expires_at.clone(),
            timeout_seconds: INPUT_REQUEST_TIMEOUT_SECS,
            timeout_action: INPUT_TIMEOUT_ACTION.to_string(),
            timeout_hint: INPUT_TIMEOUT_HINT.to_string(),
            recovery_hint: INPUT_RECOVERY_HINT.to_string(),
            status: "pending".to_string(),
        };
        if let Ok(mut meta) = self.pending_meta.lock() {
            meta.insert(request_id.clone(), record.clone());
        }
        if let Err(e) = ui_state::save_pending_input(&record) {
            // Persistence is best-effort: never bail into the pipeline.
            tracing::warn!("[HITL] failed to persist pending input: {}", e);
        }

        // Structured payload (replaces the old tuple). The prompt keeps its
        // trailing [ARTIFACT_TYPE:xxx] marker for the frontend to strip.
        emit_checked(&self.app_handle, "input_request", serde_json::json!({
            "request_id": request_id,
            "prompt": prompt,
            "options": options,
            "iteration_id": record.iteration_id.clone(),
            "stage_name": record.stage_name.clone(),
            "created_at": created_at,
            "expires_at": expires_at,
            "timeout_seconds": INPUT_REQUEST_TIMEOUT_SECS,
            "timeout_action": INPUT_TIMEOUT_ACTION,
            "timeout_hint": INPUT_TIMEOUT_HINT,
            "recovery_hint": INPUT_RECOVERY_HINT,
        }));
        println!("[HITL] Request sent to frontend");

        let (outcome, status, reason) = tokio::select! {
            result = rx => match result {
                Ok(response) => {
                    println!("[HITL] Received response: {:?}", response);
                    (Ok(response), "answered".to_string(), "user responded".to_string())
                }
                Err(_) => (
                    Err(cowork_core::interaction::InteractionError::ChannelClosed {
                        request_id: request_id.clone(),
                    }.into()),
                    "cancelled".to_string(),
                    "channel closed".to_string(),
                ),
            },
            _ = tokio::time::sleep(Duration::from_secs(INPUT_REQUEST_TIMEOUT_SECS)) => {
                println!("[HITL] Request timeout after {} seconds", INPUT_REQUEST_TIMEOUT_SECS);
                (
                    Err(cowork_core::interaction::InteractionError::Timeout {
                        request_id: request_id.clone(),
                        timeout_seconds: INPUT_REQUEST_TIMEOUT_SECS,
                    }.into()),
                    "timeout".to_string(),
                    format!("timed out after {}s", INPUT_REQUEST_TIMEOUT_SECS),
                )
            }
        };

        // Every exit path goes through the same cleanup: no silent invalidation.
        finalize_pending_request(
            &self.pending_requests,
            &self.pending_meta,
            &self.app_handle,
            &request_id,
            &status,
            &reason,
        );
        outcome
    }

    async fn show_progress(&self, task_id: String, progress: cowork_core::interaction::ProgressInfo) {
        // Structured object (not a tuple) so the frontend can read stage_id /
        // stage_label without knowing the tuple layout.
        emit_checked(&self.app_handle, "progress", serde_json::json!({
            "task_id": task_id,
            "current": progress.current,
            "total": progress.total,
            "message": progress.message,
            "stage_id": progress.stage_id,
            "stage_label": progress.stage_label,
        }));
    }

    async fn submit_response(&self, _request_id: String, _response: String) -> anyhow::Result<()> {
        // CLI doesn't use async HITL, responses are handled synchronously
        Ok(())
    }


}
// ============================================================================
// AppState
// ============================================================================

pub struct AppState {
    pub pending_requests: Arc<Mutex<HashMap<String, oneshot::Sender<InputResponse>>>>,
    pub project_registry_manager: Arc<Mutex<ProjectRegistryManager>>,
    pub workspace_path: Arc<Mutex<Option<String>>>,
    /// Tracks whether config registry has finished loading
    pub config_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Iteration IDs whose knowledge generation is currently running.
    ///
    /// This is the source of truth for the GUI's "generating" UI state: the
    /// frontend component can be unmounted/remounted freely (tab switches) and
    /// re-sync from here instead of relying on transient component state.
    pub knowledge_generating: Arc<Mutex<HashSet<String>>>,
    /// Metadata for in-flight confirmation requests, keyed by request id.
    /// Kept separately from the oneshot senders so a timed-out / answered
    /// request can still be described to the UI and persisted to disk.
    pub pending_meta: Arc<Mutex<HashMap<String, PendingInputRecord>>>,
}

impl AppState {
    pub fn new() -> Result<Self, anyhow::Error> {
        let project_registry_manager = ProjectRegistryManager::new()
            .context("Failed to initialize project registry manager")?;

        Ok(Self {
            pending_requests: Arc::new(Mutex::new(HashMap::new())),
            project_registry_manager: Arc::new(Mutex::new(project_registry_manager)),
            workspace_path: Arc::new(Mutex::new(None)),
            config_ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            knowledge_generating: Arc::new(Mutex::new(HashSet::new())),
            pending_meta: Arc::new(Mutex::new(HashMap::new())),
        })
    }
}

// ============================================================================
// Tauri Commands
// ============================================================================

// ============================================================================
// Project Manager Commands
// ============================================================================

#[tauri::command]
async fn register_project(
    workspace_path: String,
    name: String,
    description: Option<String>,
    state: State<'_, AppState>,
) -> Result<ProjectRecord, String> {
    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    registry.register_project(workspace_path, name, description)
        .map_err(|e| format!("Failed to register project: {}", e))
}

#[tauri::command]
async fn get_all_projects(
    status: Option<String>,
    search: Option<String>,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<ProjectRecord>, String> {
    let registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    let options = ProjectQueryOptions {
        status: status.and_then(|s| serde_json::from_str(&s).ok()),
        search,
        limit,
    };

    Ok(registry.get_all_projects(Some(options)))
}

#[tauri::command]
async fn delete_project(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    registry.delete_project(&project_id)
        .map_err(|e| format!("Failed to delete project: {}", e))
}

#[tauri::command]
async fn update_project(
    project_id: String,
    name: Option<String>,
    description: Option<String>,
    status: Option<String>,
    state: State<'_, AppState>,
) -> Result<ProjectRecord, String> {
    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    let status = status.and_then(|s| serde_json::from_str(&s).ok());

    registry.update_project(&project_id, name, description, status)
        .map_err(|e| format!("Failed to update project: {}", e))
}

#[tauri::command]
async fn open_project(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    // Get project
    let project = registry.get_project(&project_id)
        .ok_or_else(|| "Project not found".to_string())?;

    // Update last opened time
    registry.update_last_opened(&project_id)
        .map_err(|e| format!("Failed to update last opened time: {}", e))?;

    // Drop the lock before spawning new process
    drop(registry);

    // Get current executable path
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Failed to get executable path: {}", e))?;

    // Spawn new process with --workspace parameter
    std::process::Command::new(&exe_path)
        .arg("--workspace")
        .arg(&project.workspace_path)
        .spawn()
        .map_err(|e| format!("Failed to open project: {}", e))?;

    Ok(())
}

#[tauri::command]
async fn auto_register_current_project(
    state: State<'_, AppState>,
) -> Result<Option<ProjectRecord>, String> {
    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    registry.auto_register_current_project()
        .map_err(|e| format!("Failed to auto-register project: {}", e))
}

#[tauri::command]
async fn set_workspace(
    workspace_path: String,
    state: State<'_, AppState>,
    window: Window,
) -> Result<(), String> {
    use std::path::Path;

    tracing::info!("[GUI] Setting workspace to: {}", workspace_path);

    let path = Path::new(&workspace_path);
    if !path.exists() {
        // Create the directory if it doesn't exist
        fs::create_dir_all(path)
            .map_err(|e| format!("Failed to create workspace directory: {}", e))?;
    }

    if !path.is_dir() {
        return Err(format!("Path is not a directory: {}", workspace_path));
    }

    // Check if workspace is already set
    let workspace = state.workspace_path.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;
    if workspace.is_some() {
        drop(workspace);
        return Err("This window already has a project opened. Please open a new window to work on another project.".to_string());
    }
    drop(workspace);

    // Set the global workspace path in cowork-core
    // This is critical for macOS app bundle launches where current_dir() returns unexpected values
    cowork_core::persistence::set_workspace_path(path.to_path_buf());
    tracing::info!("[GUI] Set global workspace path in cowork-core: {:?}", path);

    // Change current directory
    std::env::set_current_dir(path)
        .map_err(|e| format!("Failed to set current directory: {}", e))?;

    // Initialize project using new V2 API
    let project_name = path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cowork_project")
        .to_string();

    // Use new persistence API to check if initialized
    let cowork_v2_path = path.join(".cowork-v2");
    if !cowork_v2_path.exists() {
        println!("[GUI] Project not initialized, initializing with V2 API...");

        // Create .cowork-v2 directory structure
        std::fs::create_dir_all(&cowork_v2_path)
            .map_err(|e| format!("Failed to create .cowork-v2 directory: {}", e))?;

        let project_file = cowork_v2_path.join("project.json");
        let iterations_dir = cowork_v2_path.join("iterations");
        std::fs::create_dir_all(&iterations_dir)
            .map_err(|e| format!("Failed to create iterations directory: {}", e))?;

        // Create initial project file
        let project = cowork_core::domain::Project::new(&project_name);
        let project_json = cowork_core::persistence::to_versioned_json(&project)
            .map_err(|e| format!("Failed to serialize project: {}", e))?;
        std::fs::write(&project_file, project_json)
            .map_err(|e| format!("Failed to write project.json: {}", e))?;

        println!("[GUI] Project initialized successfully with V2 API");
    } else {
        println!("[GUI] Project already initialized with V2");
    }

    // Auto-register project to registry
    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    // Check if already registered
    let workspace_path_str = workspace_path.clone();
    if !registry.get_all_projects(None).iter().any(|p| p.workspace_path == workspace_path_str) {
        println!("[GUI] Auto-registering project to registry");
        if let Err(e) = registry.register_project(
            workspace_path.clone(),
            project_name.clone(),
            Some(format!("Cowork project at {}", workspace_path))
        ) {
            tracing::warn!("[GUI] Failed to auto-register project: {}", e);
            // Don't fail the whole operation if registration fails
        } else {
            println!("[GUI] Project registered successfully");
        }
    } else {
        println!("[GUI] Project already registered");
    }
    drop(registry);

    // Reset any "running" iterations to "paused" since there's no actual execution after reopening
    reset_running_iterations();
    // Recover confirmation gates left behind by a previous process.
    restore_pending_metadata(&state);

    // Store in app state
    let mut workspace = state.workspace_path.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;
    *workspace = Some(workspace_path.clone());
    drop(workspace);

    // Update window title to include the project name
    let project_name = read_project_name_from_workspace(path)
        .or_else(|| Some(project_name.clone()));
    if let Err(e) = window.set_title(&format_window_title(project_name.as_deref())) {
        tracing::warn!("[GUI] Failed to update window title: {}", e);
    }

    // Update tray menu with the project name
    crate::tray::set_project_name(project_name.clone());

    // Emit event to trigger reload
    emit_checked(window.app_handle(), "project_loaded", ());

    println!("[GUI] Workspace set successfully");
    Ok(())
}

/// Read project name from `.cowork-v2/project.json` in the given workspace path.
/// Returns `None` if the project is not yet initialized or the file cannot be read.
pub(crate) fn read_project_name_from_workspace(workspace_path: &std::path::Path) -> Option<String> {
    let project_file = workspace_path.join(".cowork-v2").join("project.json");
    if !project_file.exists() {
        return None;
    }
    let content = fs::read_to_string(&project_file).ok()?;
    let project: cowork_core::domain::Project = serde_json::from_str(&content).ok()?;
    let name = project.name.trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

/// Build the window title based on the (optional) project name.
/// - `Some(name)` => `"Cowork Forge - <name>"`
/// - `None`       => `"Cowork Forge"` (default app name)
pub(crate) fn format_window_title(project_name: Option<&str>) -> String {
    match project_name {
        Some(name) if !name.is_empty() => format!("Cowork Forge - {}", name),
        _ => "Cowork Forge".to_string(),
    }
}

/// Reset all "running" iterations to paused state
/// This should be called when opening a project to ensure no "orphaned" running states
fn reset_running_iterations() {
    use cowork_core::persistence::IterationStore;

    // Nothing is executing in this process at project-open time, so a `Running`
    // iteration on disk was left behind by a run that was killed. The core keeps
    // the single implementation of that recovery, shared with the CLI.
    match IterationStore::new().heal_stale_running() {
        Ok(healed) if !healed.is_empty() => {
            println!("[GUI] Reset {} running iteration(s) to paused: {:?}", healed.len(), healed);
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("[GUI] Failed to reset running iterations: {}", e);
        }
    }
}

#[tauri::command]
async fn has_open_project(
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let workspace = state.workspace_path.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;
    Ok(workspace.is_some())
}

#[tauri::command]
async fn is_config_ready(
    state: State<'_, AppState>,
) -> Result<bool, String> {
    Ok(state.config_ready.load(std::sync::atomic::Ordering::Acquire))
}

#[tauri::command]
async fn open_project_in_current_window(
    project_id: String,
    state: State<'_, AppState>,
    window: Window,
) -> Result<(), String> {
    use std::path::Path;

    // Check if window already has a project
    let workspace = state.workspace_path.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;
    if workspace.is_some() {
        drop(workspace);
        return Err("This window already has a project opened. Please open a new window to work on another project.".to_string());
    }
    drop(workspace);

    // Get project from registry
    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    let project = registry.get_project(&project_id)
        .ok_or_else(|| "Project not found".to_string())?;

    // Update last opened time
    registry.update_last_opened(&project_id)
        .map_err(|e| format!("Failed to update last opened time: {}", e))?;

    let workspace_path = project.workspace_path.clone();
    drop(registry);

    // Log for debugging
    tracing::info!("[GUI] Project opened in current window: {}", workspace_path);

    // Set workspace in current window
    let path = Path::new(&workspace_path);
    if !path.exists() {
        return Err(format!("Project path does not exist: {}", workspace_path));
    }

    // Set the global workspace path in cowork-core
    // This is critical for macOS app bundle launches where current_dir() returns unexpected values
    cowork_core::persistence::set_workspace_path(path.to_path_buf());
    tracing::info!("[GUI] Set global workspace path in cowork-core: {:?}", path);

    std::env::set_current_dir(path)
        .map_err(|e| format!("Failed to set current directory: {}", e))?;

    // Reset any "running" iterations to "paused" since there's no actual execution after reopening
    reset_running_iterations();
    // Recover confirmation gates left behind by a previous process.
    restore_pending_metadata(&state);

    let mut workspace = state.workspace_path.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;
    *workspace = Some(workspace_path.clone());
    drop(workspace);

    // Update window title to include the project name.
    // Prefer the name stored in `.cowork-v2/project.json` (the source of truth for
    // `gui_get_project`); fall back to the registry record's name.
    let project_name = read_project_name_from_workspace(path).unwrap_or_else(|| project.name.clone());
    if let Err(e) = window.set_title(&format_window_title(Some(&project_name))) {
        tracing::warn!("[GUI] Failed to update window title: {}", e);
    }

    // Update tray menu with the project name
    crate::tray::set_project_name(Some(project_name));

    // Emit event to trigger reload
    emit_checked(window.app_handle(), "project_loaded", ());

    Ok(())
}

#[tauri::command]
async fn get_workspace(
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let workspace = state.workspace_path.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;
    Ok(workspace.clone())
}

#[tauri::command]
async fn path_exists(path: String) -> Result<bool, String> {
    use std::path::Path;
    Ok(Path::new(&path).exists())
}

#[derive(serde::Serialize)]
struct CreateProjectResult {
    project_id: String,
    created_dir: bool,
}

#[tauri::command]
async fn create_project_at_path(
    path: String,
    name: String,
    description: Option<String>,
    state: State<'_, AppState>,
) -> Result<CreateProjectResult, String> {
    use std::path::Path;

    let project_path = Path::new(&path);
    let created_dir = if !project_path.exists() {
        fs::create_dir_all(project_path)
            .map_err(|e| format!("Failed to create directory: {}", e))?;
        true
    } else {
        false
    };

    let cowork_v2_path = project_path.join(".cowork-v2");
    if !cowork_v2_path.exists() {
        fs::create_dir_all(&cowork_v2_path)
            .map_err(|e| format!("Failed to create .cowork-v2 directory: {}", e))?;

        let project_file = cowork_v2_path.join("project.json");
        let iterations_dir = cowork_v2_path.join("iterations");
        fs::create_dir_all(&iterations_dir)
            .map_err(|e| format!("Failed to create iterations directory: {}", e))?;

        let project = cowork_core::domain::Project::new(&name);
        let project_json = cowork_core::persistence::to_versioned_json(&project)
            .map_err(|e| format!("Failed to serialize project: {}", e))?;
        fs::write(&project_file, project_json)
            .map_err(|e| format!("Failed to write project.json: {}", e))?;
    }

    let mut registry = state.project_registry_manager.lock()
        .map_err(|e| format!("Failed to acquire lock: {}", e))?;

    let project_record = registry.register_project(
        path.clone(),
        name,
        description,
    ).map_err(|e| format!("Failed to register project: {}", e))?;

    Ok(CreateProjectResult {
        project_id: project_record.project_id,
        created_dir,
    })
}





// ============================================================================
// HITL Input Response Handler - resolves user input via oneshot channel
// ============================================================================

#[tauri::command]
async fn submit_input_response(
    request_id: String,
    response: String,
    response_type: String,
    state: State<'_, AppState>,
    window: Window,
) -> Result<SubmitInputResult, String> {
    let input_response = match response_type.as_str() {
        "text" => InputResponse::Text(response),
        "selection" => InputResponse::Selection(response),
        "cancel" => InputResponse::Cancel,
        // Legacy frontends sent unknown types for Cancel; keep the behaviour.
        _ => InputResponse::Cancel,
    };

    let current_status = state
        .pending_meta
        .lock()
        .ok()
        .and_then(|meta| meta.get(&request_id).map(|r| r.status.clone()))
        .unwrap_or_default();

    // Idempotent: a double click must not produce a second response or an
    // error toast. The user's text stays in the input box either way.
    if current_status == "answered" {
        return Ok(SubmitInputResult {
            delivered: false,
            status: "answered".to_string(),
            message: "该请求已提交过".to_string(),
        });
    }

    let sender = state
        .pending_requests
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?
        .remove(&request_id);

    if let Some(tx) = sender {
        let _ = tx.send(input_response);
        mark_pending_status(&state.pending_meta, &request_id, "answered");
        Ok(SubmitInputResult {
            delivered: true,
            status: "answered".to_string(),
            message: "已提交".to_string(),
        })
    } else {
        // No sender: the gate timed out, was dismissed, or belonged to a
        // previous process. Never report an error——the user needs an action.
        let status = if current_status.is_empty() {
            "not_found".to_string()
        } else {
            current_status.clone()
        };
        mark_pending_status(&state.pending_meta, &request_id, &status);
        // A finalised gate was already announced by finalize_pending_request
        // (or by the startup restore). Re-emitting on every click is what made
        // the "click Continue" hint pile up into an apparent infinite loop.
        let already_announced = matches!(
            current_status.as_str(),
            "orphaned" | "timeout" | "dismissed" | "cancelled" | "answered"
        );
        if !already_announced {
            emit_checked(
                window.app_handle(),
                "input_request_state",
                serde_json::json!({
                    "request_id": request_id,
                    "status": status,
                    "reason": "no active channel",
                    "hint": INPUT_RECOVERY_HINT,
                }),
            );
        }
        Ok(SubmitInputResult {
            delivered: false,
            status,
            message: "该确认门已结束；卡片内的 Continue 是「确认产物」。请在 Iterations 页（或顶部）点击 Continue 恢复本轮".to_string(),
        })
    }
}

/// Return live and recovered pending confirmation requests.
///
/// In-memory records win; disk-only records (left by a previous process) are
/// merged in and explicitly labelled `orphaned` so the UI can tell the user
/// to click Continue rather than pretending the gate is answerable.
#[tauri::command]
async fn gui_get_pending_input_requests(
    state: State<'_, AppState>,
) -> Result<Vec<PendingInputRecord>, String> {
    let mut result: Vec<PendingInputRecord> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Ok(meta) = state.pending_meta.lock() {
        for record in meta.values() {
            seen.insert(record.request_id.clone());
            result.push(record.clone());
        }
    }

    for file in ui_state::load_all_pending_inputs() {
        let mut record = file.request;
        if seen.contains(&record.request_id) {
            continue;
        }
        // A finalised record is not an answerable gate. Re-labelling every
        // disk record as `orphaned` on each listPending call is what kept
        // putting a timed-out card back in front of the user.
        if !is_recoverable_orphan(&record.status) {
            continue;
        }
        record.status = "orphaned".to_string();
        seen.insert(record.request_id.clone());
        if let Ok(mut meta) = state.pending_meta.lock() {
            meta.insert(record.request_id.clone(), record.clone());
        }
        if let Err(e) = ui_state::save_pending_input(&record) {
            tracing::warn!("[HITL] failed to persist orphaned request: {}", e);
        }
        result.push(record);
    }

    // Answerable requests first; historical ones last for a stable UI.
    result.sort_by(|a, b| {
        let rank = |status: &str| -> u8 {
            if status == "pending" {
                0
            } else if status == "orphaned" {
                1
            } else {
                2
            }
        };
        rank(&a.status)
            .cmp(&rank(&b.status))
            .then_with(|| a.created_at.cmp(&b.created_at))
    });
    Ok(result)
}

// ============================================================================
// Chat history persistence commands (C02)
// ============================================================================

/// Persist a chat transcript. The frontend sends `JSON.stringify(messages)`;
/// we validate it before writing so a malformed payload cannot corrupt the
/// file. A validation failure is reported to the caller but never aborts a run.
#[tauri::command]
async fn gui_save_chat_history(
    iteration_id: String,
    messages_json: String,
    omitted_count: usize,
) -> Result<(), String> {
    let messages: Vec<Value> = serde_json::from_str(&messages_json)
        .map_err(|e| format!("Invalid chat history JSON: {}", e))?;
    let file = ui_state::ChatHistoryFile {
        schema_version: ui_state::UI_STATE_SCHEMA_VERSION,
        iteration_id,
        messages,
        omitted_count,
        updated_at: chrono::Utc::now().to_rfc3339(),
    };
    ui_state::save_chat_history(&file)
        .map_err(|e| format!("Failed to save chat history: {}", e))
}

/// Load a chat transcript. `None` means "no saved history" (fresh round).
#[tauri::command]
async fn gui_load_chat_history(
    iteration_id: String,
) -> Result<Option<ui_state::ChatHistoryFile>, String> {
    Ok(ui_state::load_chat_history(&iteration_id))
}

/// Drop a chat transcript (e.g. when an iteration is removed).
#[tauri::command]
async fn gui_clear_chat_history(iteration_id: String) -> Result<(), String> {
    ui_state::clear_chat_history(&iteration_id)
        .map_err(|e| format!("Failed to clear chat history: {}", e))
}

/// Dismiss a confirmation gate without answering it.
///
/// Dropping the sender makes `request_input` resolve with
/// `InteractionError::ChannelClosed`, which the executor treats as a pause.
#[tauri::command]
async fn gui_dismiss_pending_input(
    request_id: String,
    state: State<'_, AppState>,
    window: Window,
) -> Result<(), String> {
    if let Ok(mut pending) = state.pending_requests.lock() {
        pending.remove(&request_id);
    }
    mark_pending_status(&state.pending_meta, &request_id, "dismissed");
    emit_checked(
        window.app_handle(),
        "input_request_state",
        serde_json::json!({
            "request_id": request_id,
            "status": "dismissed",
            "reason": "dismissed by user",
            "hint": INPUT_RECOVERY_HINT,
        }),
    );
    Ok(())
}

// ============================================================================
// Run Application
// ============================================================================

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Initialize PATH for macOS App Bundle compatibility
    // This MUST be called first, before any other initialization
    // On macOS, GUI apps launched from Finder have a limited PATH
    init_path_for_app_bundle();
    
    let app_state = AppState::new()
        .expect("Failed to initialize application state");

    // Check for --workspace argument
    let args: Vec<String> = std::env::args().collect();
    let workspace_path = args.iter()
        .position(|arg| arg == "--workspace")
        .and_then(|pos| args.get(pos + 1))
        .cloned();

    let workspace_path_clone = workspace_path.clone();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .setup(move |app| {
            // Initialize app handle for project runner
            init_app_handle(app.handle().clone());

            // 自主循环宿主需要 AppHandle 才能把调研进度推给前端
            commands::AUTONOMY_HOST.set_app_handle(app.handle().clone());

            // Initialize system tray (per-window, one tray per process)
            tray::init_tray(app.handle());

            // Intercept window close: hide to tray instead of exiting the app.
            // The user can quit via the tray menu's "Quit" item.
            if let Some(window) = app.get_webview_window("main") {
                let window_clone = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = window_clone.hide();
                    }
                });
            }

            // Initialize system locale at startup
            system::init_system_locale();
            
            // Get config_ready flag for async initialization
            let config_ready = app.state::<AppState>().config_ready.clone();
            
            // Initialize config registry asynchronously to avoid blocking startup
            // Use tauri::async_runtime::spawn instead of tokio::spawn for Tauri 2.x compatibility
            tauri::async_runtime::spawn(async move {
                println!("[GUI] Starting async config registry initialization...");
                let start = std::time::Instant::now();

                match cowork_core::config_definition::initialize_config_registry() {
                    Ok(()) => {
                        let elapsed = start.elapsed();
                        println!("[GUI] Config registry initialized in {:?}", elapsed);
                        config_ready.store(true, std::sync::atomic::Ordering::Release);
                    }
                    Err(e) => {
                        tracing::error!("[GUI] Failed to initialize config registry: {}", e);
                        // Still mark as ready so the app doesn't hang
                        config_ready.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
            });

            // Initialize MCP asynchronously
            tauri::async_runtime::spawn(async move {
                println!("[GUI] Starting MCP initialization...");
                match cowork_core::initialize_mcp_toolsets().await {
                    Ok(count) => {
                        if count > 0 {
                            println!("[GUI] MCP initialized with {} toolset(s)", count);
                        } else {
                            println!("[GUI] No MCP servers configured");
                        }
                    }
                    Err(e) => {
                        tracing::error!("[GUI] Failed to initialize MCP: {}", e);
                    }
                }
            });

            // Initialize tool notification callback
            let app_handle = app.handle().clone();
            cowork_core::tools::set_tool_notify_callback(move |tool_name: &str, args: &Value, is_call: bool, result: &str, agent_name: &str| {
                if is_call {
                    emit_checked(&app_handle, "tool_call", serde_json::json!({
                        "tool_name": tool_name,
                        "arguments": args,
                        "agent_name": agent_name
                    }));
                } else {
                    emit_checked(&app_handle, "tool_result", serde_json::json!({
                        "tool_name": tool_name,
                        "success": args.is_null() || result.is_empty() || !result.contains("error"),
                        "result": result,
                        "agent_name": agent_name
                    }));
                }
            });

            // Set workspace if provided via command line
            if let Some(workspace) = workspace_path_clone {
                use std::path::Path;
                let path = Path::new(&workspace);
                if path.exists() && path.is_dir() {
                    // Set the global workspace path in cowork-core
                    // This is critical for macOS app bundle launches where current_dir() returns unexpected values
                    cowork_core::persistence::set_workspace_path(path.to_path_buf());
                    tracing::info!("[GUI] Set global workspace path in cowork-core: {:?}", path);
                    
                    if let Err(e) = std::env::set_current_dir(path) {
                        tracing::error!("[GUI] Failed to set workspace directory: {}", e);
                    } else {
                        tracing::info!("[GUI] Working directory set to: {}", workspace);
                        // Store in app state
                        if let Some(state) = app.try_state::<AppState>() {
                            if let Ok(mut ws) = state.workspace_path.lock() {
                                *ws = Some(workspace.clone());
                            }
                        }
                        
                        // Reset any "running" iterations to "paused" since there's no actual execution after reopening
                        reset_running_iterations();
                        if let Some(state) = app.try_state::<AppState>() {
                            restore_pending_metadata(&state);
                        }

                        // Update window title to include the project name and emit project_loaded
                        // event to notify frontend to navigate to iterations page.
                        if let Some(window) = app.get_webview_window("main") {
                            let title_project_name = read_project_name_from_workspace(path);
                            if let Err(e) = window.set_title(&format_window_title(title_project_name.as_deref())) {
                                tracing::warn!("[GUI] Failed to update window title: {}", e);
                            }
                            // Update tray menu with the project name
                            crate::tray::set_project_name(title_project_name);
                            emit_checked(window.app_handle(), "project_loaded", ());
                            tracing::debug!("[GUI] Emitted project_loaded event for workspace: {}", workspace);
                        }
                    }
                } else {
                    tracing::warn!("[GUI] Invalid workspace path: {}", workspace);
                }
            }

            // 自主循环：上次是开启状态则恢复常驻宿主（幂等续跑，设计 R7）。
            // 配置路径依赖工作区，所以必须在上面的 workspace 设置之后执行；
            // workspace 已在同步段设置完毕，任务投递时即可见。
            // 放进 Tauri async runtime 的原因：setup 在 macOS 由 tao 的
            // applicationDidFinishLaunching（extern "C" 回调）驱动，任何 panic
            // 都无法 unwind、会直接 abort 整个进程；移到 task 后，恢复逻辑的
            // 异常只会结束这个后台任务，不再拖垮窗口。
            tauri::async_runtime::spawn(async move {
                use cowork_core::autonomy::AutonomyController;
                match AutonomyController::new() {
                    Ok(mut controller) => {
                        // 复位上次异常退出遗留的"正在调研"僵尸状态
                        if let Err(e) = controller.recover_stale_state() {
                            tracing::warn!("[GUI] 复位自主模式状态失败: {}", e);
                        }
                        let enabled = controller.config().map(|c| c.enabled).unwrap_or(false);
                        if enabled {
                            match commands::AUTONOMY_HOST.start() {
                                Ok(_) => tracing::info!("[GUI] 自主循环已恢复"),
                                Err(e) => tracing::warn!("[GUI] 自主循环恢复失败: {}", e),
                            }
                        }
                    }
                    Err(e) => tracing::warn!("[GUI] 读取自主模式配置失败: {}", e),
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Input/Interaction commands
            submit_input_response,
            gui_get_pending_input_requests,
            gui_dismiss_pending_input,
            gui_save_chat_history,
            gui_load_chat_history,
            gui_clear_chat_history,
            // New Iteration-based commands
            iteration_commands::gui_init_project,
            iteration_commands::gui_get_project,
            iteration_commands::gui_delete_project,
            iteration_commands::gui_create_iteration,
            iteration_commands::gui_get_iterations,
            iteration_commands::gui_get_iteration,
            iteration_commands::gui_execute_iteration,
            iteration_commands::gui_cancel_iteration,
            iteration_commands::gui_continue_iteration,
            iteration_commands::gui_retry_iteration,
            iteration_commands::gui_delete_iteration,
            iteration_commands::gui_get_project_knowledge,
            iteration_commands::gui_get_knowledge_generation_status,
            iteration_commands::gui_regenerate_knowledge,
            // File commands
            file::open_in_file_manager,
            file::get_iteration_artifacts,
            file::read_iteration_file,
            file::save_iteration_file,
            file::get_iteration_file_tree,
            file::read_local_file,
            // Preview commands
            preview::start_iteration_preview,
            preview::stop_iteration_preview,
            preview::check_preview_status,
            preview::get_project_runtime_info,
            // Runner commands
            runner::start_iteration_project,
            runner::stop_iteration_project,
            runner::check_project_status,
            runner::format_code,
            runner::check_formatter_available,
            // Memory commands
            memory::query_memory_index,
            memory::load_memory_detail,
            memory::save_session_memory,
            memory::promote_to_project_memory,
            memory::get_memory_context,
            memory::get_available_stages,
            // Template commands
            template::get_templates,
            template::export_template,
            template::import_template,
            template::delete_template,
            template::apply_template,
            // Project manager commands
            register_project,
            get_all_projects,
            delete_project,
            update_project,
            open_project,
            open_project_in_current_window,
            auto_register_current_project,
            set_workspace,
            get_workspace,
            has_open_project,
            is_config_ready,
            // PM Agent commands
            pm::pm_send_message,
            pm::pm_restart_iteration,
            pm::pm_get_iteration_context,
            pm::pm_get_welcome_message,
            // Autonomy commands
            autonomy::autonomy_start,
            autonomy::autonomy_stop,
            autonomy::autonomy_pause,
            autonomy::autonomy_resume,
            autonomy::autonomy_get_status,
            autonomy::autonomy_reset_trip,
            autonomy::autonomy_update_config,
            autonomy::autonomy_run_cycle,
            autonomy::autonomy_list_ideas,
            autonomy::autonomy_get_idea,
            autonomy::autonomy_decide_idea,
            autonomy::autonomy_undo_decision,
            autonomy::autonomy_propose_idea,
            autonomy::autonomy_get_budget,
            autonomy::autonomy_list_cycles,
            // Import commands
            import_cmd::preview_import,
            import_cmd::analyze_existing_project,
            import_cmd::import_project,
            import_cmd::get_default_artifact_options,
            // System commands
            system::get_system_locale,
            // Config commands
            config_commands::get_app_config,
            config_commands::save_app_config,
            config_commands::get_config_path,
            config_commands::get_default_config,
            config_commands::open_config_folder,
            config_commands::test_llm_connection,
            config_commands::has_valid_config,
            // Config commands
            config_commands::gui_get_config_registry,
            config_commands::gui_reset_config_registry,
            config_commands::gui_save_agent_config,
            config_commands::gui_delete_agent_config,
            config_commands::gui_save_stage_config,
            config_commands::gui_delete_stage_config,
            config_commands::gui_save_flow_config,
            config_commands::gui_delete_flow_config,
            config_commands::gui_set_default_flow,
            config_commands::gui_install_skill,
            config_commands::gui_uninstall_skill,
            config_commands::gui_save_integration_config,
            config_commands::gui_delete_integration_config,
            config_commands::gui_validate_agent_config,
            config_commands::gui_validate_flow_config,
            config_commands::gui_export_config,
            config_commands::gui_import_config,
            config_commands::gui_get_builtin_instructions,
            config_commands::gui_get_available_tools,
            // MCP commands
            config_commands::gui_get_mcp_config,
            config_commands::gui_update_mcp_config,
            config_commands::gui_test_tavily_connection,
            config_commands::gui_test_deepwiki_connection,
            // Project creation commands
            path_exists,
            create_project_at_path,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // Use the callback form of `run` so we can intercept app-exit events and
    // clean up child processes (dev servers, static servers) that would
    // otherwise be orphaned and keep holding their ports.
    app.run(|app_handle, event| {
        match event {
            tauri::RunEvent::Exit => cleanup_on_exit(),
            // macOS Dock icon click after hide-to-tray (CloseRequested → hide).
            // Tray menu already calls show_main_window; Dock needs Reopen.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => tray::show_main_window(app_handle),
            _ => {}
        }
    });
}

/// Kill all running project dev-server processes and stop all static file
/// servers. Called when the app is about to exit so that no child processes
/// are orphaned.
fn cleanup_on_exit() {
    println!("[GUI] Exit cleanup: stopping all project processes and static servers");
    // Kill all tracked dev-server process trees (synchronous, no async runtime needed)
    commands::PROJECT_RUNNER.stop_all_sync();
    // Stop all static file servers
    static_server::stop_all_static_servers();
    // Clear fullstack process metadata
    static_server::stop_all_fullstack_registrations();
    println!("[GUI] Exit cleanup complete");
}
