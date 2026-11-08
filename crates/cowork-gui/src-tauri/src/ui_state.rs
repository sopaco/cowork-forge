// UI-only persistence for the desktop shell.
//
// This is deliberately independent from `cowork_core::persistence::SCHEMA_VERSION`:
// chat transcripts and pending confirmation records are presentation state, not
// domain state. A bad or outdated file here must never abort a pipeline run, so
// every read degrades to `None` with a warning and every write is best-effort.

use crate::gui_types::PendingInputRecord;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Schema version of the UI state files. Bump only when the on-disk shape
/// changes incompatibly; readers reject mismatches instead of guessing.
pub const UI_STATE_SCHEMA_VERSION: u32 = 1;

const CHAT_HISTORY_FILE: &str = "chat_history.json";
const PENDING_INPUT_FILE: &str = "pending_input.json";

/// Chat transcript for one iteration, as stored on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ChatHistoryFile {
    pub schema_version: u32,
    pub iteration_id: String,
    pub messages: Vec<Value>,
    pub omitted_count: usize,
    pub updated_at: String,
}

/// Pending confirmation record for one iteration, as stored on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PendingInputFile {
    pub schema_version: u32,
    pub request: PendingInputRecord,
    pub updated_at: String,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn ui_dir(iteration_id: &str) -> anyhow::Result<PathBuf> {
    Ok(cowork_core::persistence::get_cowork_dir()?
        .join("iterations")
        .join(iteration_id)
        .join("ui"))
}

fn chat_history_path(iteration_id: &str) -> anyhow::Result<PathBuf> {
    Ok(ui_dir(iteration_id)?.join(CHAT_HISTORY_FILE))
}

fn pending_input_path(iteration_id: &str) -> anyhow::Result<PathBuf> {
    Ok(ui_dir(iteration_id)?.join(PENDING_INPUT_FILE))
}

/// Write JSON atomically: create parents, write `*.json.tmp`, then rename.
///
/// A crash between write and rename leaves the previous valid file intact.
fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path, label: &str) -> Option<T> {
    let body = match std::fs::read_to_string(path) {
        Ok(body) => body,
        Err(e) => {
            // A missing file is the normal "nothing saved yet" case.
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("[UIState] failed to read {} at {}: {}", label, path.display(), e);
            }
            return None;
        }
    };
    match serde_json::from_str::<T>(&body) {
        Ok(value) => Some(value),
        Err(e) => {
            tracing::warn!("[UIState] failed to parse {} at {}: {}", label, path.display(), e);
            None
        }
    }
}

/// Load the persisted chat transcript for `id`.
///
/// Returns `None` when the file is missing, unreadable, malformed, written by a
/// different schema version, or belongs to another iteration.
pub fn load_chat_history(id: &str) -> Option<ChatHistoryFile> {
    let path = match chat_history_path(id) {
        Ok(path) => path,
        Err(e) => {
            tracing::warn!("[UIState] cannot resolve chat history path for {}: {}", id, e);
            return None;
        }
    };
    let file: ChatHistoryFile = read_json(&path, "chat history")?;
    if file.schema_version != UI_STATE_SCHEMA_VERSION {
        tracing::warn!(
            "[UIState] ignoring chat history for {} with schema_version {} (expected {})",
            id,
            file.schema_version,
            UI_STATE_SCHEMA_VERSION
        );
        return None;
    }
    if file.iteration_id != id {
        tracing::warn!(
            "[UIState] ignoring chat history for {}: file belongs to {}",
            id,
            file.iteration_id
        );
        return None;
    }
    Some(file)
}

/// Persist a chat transcript. Failures are returned to the caller so the Tauri
/// command can report them, but never propagated into the pipeline itself.
pub fn save_chat_history(file: &ChatHistoryFile) -> anyhow::Result<()> {
    let path = chat_history_path(&file.iteration_id)?;
    atomic_write_json(&path, file)
}

/// Load the persisted pending confirmation for `id`.
///
/// Kept as the single-record counterpart of [`load_all_pending_inputs`]:
/// startup recovery currently scans every iteration at once, so this helper
/// has no in-tree caller yet, but it is part of the C02 read API and is used
/// when a specific iteration's confirmation gate needs to be rehydrated.
#[allow(dead_code)]
pub fn load_pending_input(id: &str) -> Option<PendingInputFile> {
    let path = match pending_input_path(id) {
        Ok(path) => path,
        Err(e) => {
            tracing::warn!("[UIState] cannot resolve pending input path for {}: {}", id, e);
            return None;
        }
    };
    let file: PendingInputFile = read_json(&path, "pending input")?;
    if file.schema_version != UI_STATE_SCHEMA_VERSION {
        tracing::warn!(
            "[UIState] ignoring pending input for {} with schema_version {} (expected {})",
            id,
            file.schema_version,
            UI_STATE_SCHEMA_VERSION
        );
        return None;
    }
    Some(file)
}

/// Persist a pending confirmation record.
///
/// The iteration id comes from the record itself, falling back to the global
/// current iteration id. If neither is available there is nowhere safe to
/// write, so the caller gets `Ok(())` and a warning instead of a pipeline error.
pub fn save_pending_input(record: &PendingInputRecord) -> anyhow::Result<()> {
    let iteration_id = record
        .iteration_id
        .clone()
        .or_else(cowork_core::persistence::get_iteration_id)
        .unwrap_or_default();
    if iteration_id.is_empty() {
        tracing::warn!(
            "[UIState] skipping pending input persistence for {}: no iteration id",
            record.request_id
        );
        return Ok(());
    }

    let path = pending_input_path(&iteration_id)?;
    let file = PendingInputFile {
        schema_version: UI_STATE_SCHEMA_VERSION,
        request: record.clone(),
        updated_at: now_rfc3339(),
    };
    atomic_write_json(&path, &file)
}

/// Scan all iteration UI directories for pending confirmation files.
///
/// Used at startup to recover requests whose owner process died. The records
/// are returned verbatim; the caller is responsible for marking them
/// `orphaned` before exposing them to the frontend.
pub fn load_all_pending_inputs() -> Vec<PendingInputFile> {
    let base = match cowork_core::persistence::get_cowork_dir() {
        Ok(base) => base.join("iterations"),
        Err(e) => {
            tracing::warn!("[UIState] cannot resolve cowork dir for pending scan: {}", e);
            return Vec::new();
        }
    };
    let entries = match std::fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("[UIState] failed to scan {}: {}", base.display(), e);
            }
            return Vec::new();
        }
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let path = entry.path().join("ui").join(PENDING_INPUT_FILE);
        let Some(file) = read_json::<PendingInputFile>(&path, "pending input") else {
            continue;
        };
        if file.schema_version == UI_STATE_SCHEMA_VERSION {
            out.push(file);
        }
    }
    out
}

/// Remove the stored transcript for `id` (e.g. when an iteration is deleted).
pub fn clear_chat_history(id: &str) -> anyhow::Result<()> {
    let path = chat_history_path(id)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "cowork_ui_state_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn sample_history() -> ChatHistoryFile {
        ChatHistoryFile {
            schema_version: UI_STATE_SCHEMA_VERSION,
            iteration_id: "iter-1".to_string(),
            messages: vec![serde_json::json!({"type": "user", "content": "hello"})],
            omitted_count: 3,
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    // C02-01/09: atomic write then read-back, no leftover .tmp, and a
    // second write replaces rather than appends.
    #[test]
    fn chat_history_roundtrips_through_atomic_write() {
        let dir = scratch_dir("roundtrip");
        let path = dir.join("nested").join("chat_history.json");
        let file = sample_history();

        atomic_write_json(&path, &file).unwrap();
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the tmp file must be renamed away"
        );

        let back: ChatHistoryFile = read_json(&path, "chat history").unwrap();
        assert_eq!(back.schema_version, UI_STATE_SCHEMA_VERSION);
        assert_eq!(UI_STATE_SCHEMA_VERSION, 1, "UI schema stays independent of core");
        assert_eq!(back.iteration_id, "iter-1");
        assert_eq!(back.omitted_count, 3);
        assert_eq!(back.messages.len(), 1);

        let mut updated = back.clone();
        updated.omitted_count = 9;
        atomic_write_json(&path, &updated).unwrap();
        let again: ChatHistoryFile = read_json(&path, "chat history").unwrap();
        assert_eq!(again.omitted_count, 9);

        std::fs::remove_dir_all(&dir).ok();
    }

    // C02-09: malformed / incomplete files degrade to None, never abort a run.
    #[test]
    fn read_json_degrades_to_none_on_bad_payloads() {
        let dir = scratch_dir("degrade");
        let path = dir.join("chat_history.json");

        std::fs::write(&path, "{ not json").unwrap();
        assert!(read_json::<ChatHistoryFile>(&path, "chat history").is_none());

        std::fs::write(&path, r#"{"schema_version":1}"#).unwrap();
        assert!(
            read_json::<ChatHistoryFile>(&path, "chat history").is_none(),
            "missing required fields must be rejected, not guessed"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
