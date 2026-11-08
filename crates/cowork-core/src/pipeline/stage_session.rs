//! Per-stage conversation session.
//!
//! ADK's execution model separates two things that are easy to conflate:
//!
//! * `Session::append_to_history` — a hook for *workflow* agents (sequential /
//!   loop) to hand a turn to the next agent. Nothing else calls it.
//! * The runtime's job (in `adk-runner`) — append the user event **before**
//!   invoking the agent, then append every model/tool event the agent emits.
//!
//! Because this project drives `Agent::run(ctx)` directly instead of going
//! through `Runner`, that second half was missing: the user prompt was written
//! to disk, but the assistant's answer never was. The next run therefore saw a
//! stack of consecutive user messages (each stage prompt embeds the previous
//! artifact), which is both bloated and self-contradictory — `LlmAgent`
//! replaces only the *last* user message with the current one and leaves the
//! rest in place.
//!
//! This module fixes that by doing explicitly what `Runner` does implicitly:
//!
//! 1. `begin_user_turn` before each run (replacing a dangling user turn left by
//!    a run that produced nothing);
//! 2. `record_model_turn` after each run, so the conversation reads
//!    `user -> assistant -> user -> assistant`.
//!
//! Sessions are keyed by `(iteration, stage)`, so the PRD conversation is not
//! polluted by the design conversation, and a stage that is re-executed after
//! critic feedback continues *inside* its own conversation instead of starting
//! over from a blank context.

use adk_core::{Content, Session, State};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Number of messages handed to the LLM in one request.
///
/// This is only a view cap — the file keeps more, so diagnostics can still see
/// the full conversation. The first message is always kept to preserve the
/// original task framing.
const MAX_HISTORY_MESSAGES: usize = 60;

/// Messages kept on disk. Beyond this the oldest middle section is dropped.
const MAX_PERSISTED_MESSAGES: usize = 200;

/// Upper bound on a single persisted model turn.
///
/// Assistants occasionally dump an entire document into the chat message. The
/// authoritative copy is the artifact / workspace, so the transcript only needs
/// enough to reconstruct the thread of reasoning.
const MAX_PERSISTED_CHARS: usize = 12_000;

/// A conversation scoped to one stage of one iteration, persisted to disk.
pub struct StageSession {
    id: String,
    app_name: String,
    user_id: String,
    state: StageState,
    messages: Mutex<Vec<Content>>,
    path: PathBuf,
    /// One-shot agents (research, knowledge generation) get a scratch session:
    /// they need a `Session` to satisfy the context trait, but nothing should
    /// be written to disk for them.
    persistent: bool,
    /// Middle turns dropped from the LLM-visible window (high-water mark).
    omitted_view: std::sync::atomic::AtomicUsize,
    /// Middle turns dropped from the on-disk transcript (high-water mark).
    omitted_persisted: std::sync::atomic::AtomicUsize,
    /// Model turns whose text was cut at `MAX_PERSISTED_CHARS`.
    truncated_chars: std::sync::atomic::AtomicUsize,
}

impl StageSession {
    /// Open (or start) the session for `stage_name` within `iteration_id`.
    ///
    /// Prior messages are loaded from disk; nothing is appended at construction
    /// time. Callers must explicitly mark the turn boundary with
    /// [`begin_user_turn`](Self::begin_user_turn).
    pub fn open(iteration_id: &str, stage_name: &str) -> Arc<Self> {
        let path = session_path(iteration_id, stage_name);
        let messages = match load_messages(&path) {
            Ok(messages) => messages,
            Err(e) => {
                tracing::warn!(
                    "[StageSession] Failed to load history for {}/{}: {}",
                    iteration_id,
                    stage_name,
                    e
                );
                Vec::new()
            }
        };

        tracing::debug!(
            "[StageSession] Opened {}/{} with {} prior message(s) ({})",
            iteration_id,
            stage_name,
            messages.len(),
            path.display()
        );

        Arc::new(Self {
            id: format!("{}::{}", iteration_id, stage_name),
            app_name: "cowork_forge".to_string(),
            user_id: "default_user".to_string(),
            state: StageState::new(),
            messages: Mutex::new(messages),
            path,
            persistent: true,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// A session that satisfies the `Session` trait but is never written to disk.
    ///
    /// Used by one-shot agents (research, knowledge generation) that run outside
    /// the stage pipeline: they get a fresh context per invocation and must not
    /// leave transcript files behind.
    pub fn in_memory(iteration_id: &str, label: &str) -> Arc<Self> {
        Arc::new(Self {
            id: format!("{}::{}", iteration_id, label),
            app_name: "cowork_forge".to_string(),
            user_id: "default_user".to_string(),
            state: StageState::new(),
            messages: Mutex::new(Vec::new()),
            path: PathBuf::new(),
            persistent: false,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Location of the backing transcript.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True when the agent has already taken at least one turn in this stage.
    ///
    /// Used to decide whether the next prompt needs the full context injection
    /// again, or only the delta (feedback) on top of what is already in context.
    pub fn has_prior_turns(&self) -> bool {
        self.lock().iter().any(|m| m.role == "model")
    }

    /// Discard the transcript and start this stage's conversation over.
    ///
    /// Used when the stage is about to run a fresh attempt at a stage that never
    /// produced its artifact. Keeping the previous attempts in context is worse
    /// than useless there: they contain abandoned drafts, the critic's complaints
    /// about a file that does not exist, and — on some endpoints — mangled
    /// tool-call tokens, all of which the model then imitates.
    pub fn reset_history(&self) {
        let mut messages = self.lock();
        messages.clear();
        self.persist(&messages);
        tracing::info!(
            "[StageSession] Reset conversation for {}",
            self.path.display()
        );
    }

    /// Mark the start of a user turn.
    ///
    /// A dangling user message means the previous run consumed it without
    /// producing an assistant turn (crash, stream error, cancellation). Keeping
    /// both would leave two consecutive user messages, which models read as
    /// contradictory instructions — so the stale one is replaced.
    pub fn begin_user_turn(&self, content: Content) {
        let mut messages = self.lock();
        if messages.last().is_some_and(|m| m.role == "user") {
            messages.pop();
        }
        messages.push(content);
        self.persist(&messages);
    }

    /// Record the assistant's answer for the turn that just finished.
    pub fn record_model_turn(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.chars().count() > MAX_PERSISTED_CHARS {
            self.truncated_chars
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.push_model_message(truncate_chars(trimmed, MAX_PERSISTED_CHARS));
    }

    /// A human-readable summary of what this stage's context has dropped.
    ///
    /// Returns `None` when nothing was dropped, so callers do not emit a noisy
    /// "everything is fine" notice on every turn.
    pub fn context_notice(&self) -> Option<String> {
        use std::sync::atomic::Ordering;

        let omitted_view = self.omitted_view.load(Ordering::Relaxed);
        let omitted_persisted = self.omitted_persisted.load(Ordering::Relaxed);
        let truncated_chars = self.truncated_chars.load(Ordering::Relaxed);
        if omitted_view == 0 && omitted_persisted == 0 && truncated_chars == 0 {
            return None;
        }
        let omitted = omitted_view.max(omitted_persisted);
        Some(format!(
            "已省略 {} 条中间会话 / {} 条超长内容被截断；早期决策与约束请以会话首条与 artifacts/ 下的产物为准",
            omitted, truncated_chars
        ))
    }

    /// Record what the agent *did* when it produced no prose of its own.
    ///
    /// Code stages often end with the model reporting nothing but tool calls.
    /// Without a note, the next turn would see a user prompt followed by no
    /// answer — indistinguishable from a failed run.
    pub fn record_activity(&self, summary: &str) {
        if summary.trim().is_empty() {
            return;
        }
        self.push_model_message(format!("[tool activity] {}", summary.trim()));
    }

    fn push_model_message(&self, text: String) {
        let mut messages = self.lock();
        messages.push(Content::new("model").with_text(text));
        self.persist(&messages);
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Content>> {
        self.messages.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Rewrite the transcript.
    ///
    /// Rewriting (rather than appending) keeps the file consistent when the
    /// last user turn is replaced, and lets `MAX_PERSISTED_MESSAGES` trim the
    /// middle of a long conversation. The file is small and written once per
    /// turn, so the cost is irrelevant next to an LLM call.
    fn persist(&self, messages: &[Content]) {
        if !self.persistent {
            return;
        }
        // High-water mark, not a cumulative sum: `persist` runs on every turn
        // with the full in-memory history, so adding each time would inflate
        // the count reported to the user.
        let omitted = messages.len().saturating_sub(MAX_PERSISTED_MESSAGES);
        self.omitted_persisted
            .fetch_max(omitted, std::sync::atomic::Ordering::Relaxed);
        let trimmed = trim_for_storage(messages);
        if let Err(e) = write_messages(&self.path, &trimmed) {
            tracing::warn!(
                "[StageSession] Failed to persist history to {}: {}",
                self.path.display(),
                e
            );
        }
    }
}

impl Session for StageSession {
    fn id(&self) -> &str {
        &self.id
    }

    fn app_name(&self) -> &str {
        &self.app_name
    }

    fn user_id(&self) -> &str {
        &self.user_id
    }

    fn state(&self) -> &dyn State {
        &self.state
    }

    fn conversation_history(&self) -> Vec<Content> {
        let messages = self.lock();
        let omitted = messages.len().saturating_sub(MAX_HISTORY_MESSAGES);
        self.omitted_view
            .fetch_max(omitted, std::sync::atomic::Ordering::Relaxed);
        truncate_for_view(&messages)
    }

    fn append_to_history(&self, content: Content) {
        let mut messages = self.lock();
        messages.push(content);
        self.persist(&messages);
    }
}

/// Sliding window over the conversation as presented to the model.
fn truncate_for_view(messages: &[Content]) -> Vec<Content> {
    if messages.len() <= MAX_HISTORY_MESSAGES {
        return messages.to_vec();
    }

    let mut view = Vec::with_capacity(MAX_HISTORY_MESSAGES);
    // The first user turn carries the task framing; never drop it.
    view.push(messages[0].clone());
    let tail_start = messages.len().saturating_sub(MAX_HISTORY_MESSAGES - 1);
    view.extend_from_slice(&messages[tail_start..]);
    tracing::debug!(
        "[StageSession] truncated view from {} to {} messages",
        messages.len(),
        view.len()
    );
    view
}

/// Keep the head and the tail when the transcript grows past the storage cap.
fn trim_for_storage(messages: &[Content]) -> Vec<Content> {
    if messages.len() <= MAX_PERSISTED_MESSAGES {
        return messages.to_vec();
    }

    let mut out = Vec::with_capacity(MAX_PERSISTED_MESSAGES);
    out.push(messages[0].clone());
    let tail_start = messages.len().saturating_sub(MAX_PERSISTED_MESSAGES - 1);
    out.extend_from_slice(&messages[tail_start..]);
    out
}

fn session_path(iteration_id: &str, stage_name: &str) -> PathBuf {
    let base = crate::persistence::get_cowork_dir().unwrap_or_else(|_| PathBuf::from(".cowork-v2"));
    base.join("iterations")
        .join(iteration_id)
        .join("sessions")
        .join(format!("{}.jsonl", stage_name))
}

fn load_messages(path: &Path) -> std::io::Result<Vec<Content>> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    let contents = std::fs::read_to_string(path)?;
    let mut messages = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Content>(line) {
            Ok(content) => messages.push(content),
            Err(e) => tracing::warn!(
                "[StageSession] Skipping malformed history line in {}: {}",
                path.display(),
                e
            ),
        }
    }
    Ok(messages)
}

/// Write the transcript atomically (temp file + rename) so a crash mid-write
/// cannot leave a half-parsed conversation behind.
fn write_messages(path: &Path, messages: &[Content]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut body = String::new();
    for message in messages {
        let line = serde_json::to_string(message)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        body.push_str(&line);
        body.push('\n');
    }

    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{}\n...[transcript truncated]", kept)
}

/// Session state: kept in memory only.
///
/// Nothing in the pipeline depends on state surviving a restart, and `Runner`
/// (which would persist it) is intentionally not in the call path.
struct StageState {
    data: std::collections::HashMap<String, serde_json::Value>,
}

impl StageState {
    fn new() -> Self {
        Self {
            data: std::collections::HashMap::new(),
        }
    }
}

impl State for StageState {
    fn get(&self, key: &str) -> Option<serde_json::Value> {
        self.data.get(key).cloned()
    }

    fn set(&mut self, key: String, value: serde_json::Value) {
        self.data.insert(key, value);
    }

    fn all(&self) -> std::collections::HashMap<String, serde_json::Value> {
        self.data.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(role: &str, text: &str) -> Content {
        Content::new(role).with_text(text)
    }

    fn text_of(content: &Content) -> String {
        content
            .parts
            .iter()
            .filter_map(|p| p.text())
            .collect::<String>()
    }

    #[test]
    fn begin_user_turn_replaces_dangling_user_message() {
        // A run that produced no assistant turn must not leave two user
        // messages stacked: the model would read them as conflicting orders.
        let session = StageSession {
            id: "t".into(),
            app_name: "app".into(),
            user_id: "u".into(),
            state: StageState::new(),
            messages: Mutex::new(vec![content("user", "first")]),
            path: PathBuf::from("/tmp/never-written.jsonl"),
            persistent: false,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        };

        session.begin_user_turn(content("user", "second"));

        let history = session.conversation_history();
        assert_eq!(history.len(), 1);
        assert_eq!(text_of(&history[0]), "second");
    }

    #[test]
    fn model_turn_follows_user_turn() {
        let session = StageSession {
            id: "t".into(),
            app_name: "app".into(),
            user_id: "u".into(),
            state: StageState::new(),
            messages: Mutex::new(vec![content("user", "do the thing")]),
            path: PathBuf::from("/tmp/never-written.jsonl"),
            persistent: false,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        };

        session.record_model_turn("done");
        session.begin_user_turn(content("user", "revise it"));

        let roles: Vec<_> = session
            .conversation_history()
            .iter()
            .map(|m| m.role.clone())
            .collect();
        assert_eq!(roles, vec!["user", "model", "user"]);
        assert!(session.has_prior_turns());
    }

    #[test]
    fn empty_model_turn_is_not_recorded() {
        let session = StageSession {
            id: "t".into(),
            app_name: "app".into(),
            user_id: "u".into(),
            state: StageState::new(),
            messages: Mutex::new(vec![content("user", "hi")]),
            path: PathBuf::from("/tmp/never-written.jsonl"),
            persistent: false,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        };

        session.record_model_turn("   ");
        assert_eq!(session.conversation_history().len(), 1);
        assert!(!session.has_prior_turns());
    }

    #[test]
    fn view_window_keeps_first_and_latest_turns() {
        let messages: Vec<Content> = (0..MAX_HISTORY_MESSAGES + 20)
            .map(|i| content(if i % 2 == 0 { "user" } else { "model" }, &format!("m{i}")))
            .collect();

        let view = truncate_for_view(&messages);
        assert_eq!(view.len(), MAX_HISTORY_MESSAGES);
        assert_eq!(text_of(&view[0]), "m0");
        assert_eq!(
            text_of(&view[view.len() - 1]),
            format!("m{}", MAX_HISTORY_MESSAGES + 19)
        );
    }

    #[test]
    fn storage_trim_keeps_head_and_tail() {
        let messages: Vec<Content> = (0..MAX_PERSISTED_MESSAGES + 10)
            .map(|i| content("model", &format!("m{i}")))
            .collect();

        let trimmed = trim_for_storage(&messages);
        assert_eq!(trimmed.len(), MAX_PERSISTED_MESSAGES);
        assert_eq!(text_of(&trimmed[0]), "m0");
        assert_eq!(
            text_of(&trimmed[trimmed.len() - 1]),
            format!("m{}", MAX_PERSISTED_MESSAGES + 9)
        );
    }

    #[test]
    fn round_trip_through_disk_preserves_turns() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("sessions").join("prd.jsonl");

        let session = StageSession {
            id: "t".into(),
            app_name: "app".into(),
            user_id: "u".into(),
            state: StageState::new(),
            messages: Mutex::new(Vec::new()),
            path: path.clone(),
            persistent: true,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        };
        session.begin_user_turn(content("user", "write the prd"));
        session.record_model_turn("here it is");

        let loaded = load_messages(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(text_of(&loaded[0]), "write the prd");
        assert_eq!(loaded[1].role, "model");
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("bad.jsonl");
        std::fs::write(&path, "not json\n{\"role\":\"user\",\"parts\":[]}\n").unwrap();

        let loaded = load_messages(&path).unwrap();
        assert_eq!(loaded.len(), 1);
    }

    #[test]
    fn reset_history_clears_attempts_on_disk_and_in_memory() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("prd.jsonl");
        let session = StageSession {
            id: "t".into(),
            app_name: "app".into(),
            user_id: "u".into(),
            state: StageState::new(),
            messages: Mutex::new(Vec::new()),
            path: path.clone(),
            persistent: true,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        };

        session.begin_user_turn(content("user", "write the prd"));
        session.record_model_turn("a draft that was never saved");
        assert!(session.has_prior_turns());

        session.reset_history();

        assert!(!session.has_prior_turns());
        assert!(session.conversation_history().is_empty());
        assert!(
            load_messages(&path).unwrap().is_empty(),
            "a reset must also clear the file, otherwise the next process reads the failure again"
        );
    }

    // C02-04/05/08: silent context loss must become an assertable notice.
    // StageState itself stays memory-only (decision A) and is untouched here.
    #[test]
    fn context_notice_is_absent_until_truncation_then_reports_counts() {
        let msgs = (0..65)
            .map(|i| content("user", &format!("turn-{i}")))
            .collect::<Vec<_>>();
        let session = StageSession {
            id: "t".into(),
            app_name: "app".into(),
            user_id: "u".into(),
            state: StageState::new(),
            messages: Mutex::new(msgs),
            path: PathBuf::from("/tmp/never-written.jsonl"),
            persistent: false,
            omitted_view: std::sync::atomic::AtomicUsize::new(0),
            omitted_persisted: std::sync::atomic::AtomicUsize::new(0),
            truncated_chars: std::sync::atomic::AtomicUsize::new(0),
        };

        assert!(session.context_notice().is_none(), "nothing dropped yet");

        let history = session.conversation_history();
        assert_eq!(
            history.len(),
            MAX_HISTORY_MESSAGES,
            "the 60-message view cap must still apply"
        );

        session.record_model_turn(&"x".repeat(MAX_PERSISTED_CHARS + 1));

        let notice = session.context_notice().expect("notice after truncation");
        assert!(notice.contains("已省略"), "omission must be stated: {notice}");
        assert!(notice.contains("5 条"), "65-60=5 omitted turns: {notice}");
        assert!(
            notice.contains("1 条超长内容被截断"),
            "one long turn must be reported: {notice}"
        );
    }
}
