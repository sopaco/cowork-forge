//! Cooperative cancellation for agent runs.
//!
//! ADK exposes cancellation through
//! [`InvocationContext::is_cancelled`](adk_core::InvocationContext::is_cancelled).
//! `LlmAgent` polls it at three boundaries — before each turn, between model
//! stream chunks, and before dispatching tools — and returns early when it
//! flips. Wrappers (`LoopAgent`, `ParallelAgent`, …) forward the call to their
//! parent context, so a single implementation on the root context is enough to
//! stop an entire actor-critic stage.
//!
//! The runtime normally supplies this flag via `Runner::interrupt()` /
//! `RunConfig::cancellation_token`. This project drives `Agent::run(ctx)`
//! directly, so nothing was ever setting it: `is_cancelled()` fell back to the
//! trait default `false`, and the only way to stop a runaway stage was to kill
//! the process.
//!
//! This module provides the missing piece: a process-wide cancel flag plus a
//! per-stage watchdog that sets it when a stage exceeds its time budget.

use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Set once a cancel is requested; cleared when a new run starts.
static CANCELLED: AtomicBool = AtomicBool::new(false);

/// Why the run was cancelled — surfaced to the user instead of a bare "stopped".
static REASON: Mutex<Option<String>> = Mutex::new(None);

fn set_reason(reason: Option<String>) {
    let mut guard = REASON.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = reason;
}

/// Ask every running agent loop to stop at its next cancellation check.
///
/// Idempotent: repeated requests keep the first reason, which is the useful one
/// for diagnostics (e.g. the watchdog firing before a later manual stop).
pub fn request_cancel(reason: impl Into<String>) {
    let reason = reason.into();
    let mut guard = REASON.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.is_none() {
        *guard = Some(reason);
    }
    drop(guard);
    CANCELLED.store(true, Ordering::SeqCst);
}

/// True when a cancel has been requested and not yet cleared.
pub fn is_cancelled() -> bool {
    CANCELLED.load(Ordering::SeqCst)
}

/// Human-readable reason for the pending cancellation, if any.
pub fn cancel_reason() -> Option<String> {
    REASON
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Clear the flag. Called at the start of a pipeline run, never mid-stage —
/// clearing inside a stage would silently swallow a stop request that arrived
/// between stages.
pub fn reset_cancel() {
    set_reason(None);
    CANCELLED.store(false, Ordering::SeqCst);
}

/// Default ceiling on a single stage.
///
/// Generous on purpose: a coding stage legitimately runs dozens of tool turns.
/// This exists to bound "stuck forever", not to police normal work.
pub const DEFAULT_STAGE_TIMEOUT: Duration = Duration::from_secs(3600);

/// Resolve the stage budget from the environment.
///
/// `COWORK_STAGE_TIMEOUT_SECS=0` disables the watchdog entirely.
pub fn stage_timeout_from_env() -> Option<Duration> {
    match std::env::var("COWORK_STAGE_TIMEOUT_SECS") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => {
                tracing::warn!(
                    "Invalid COWORK_STAGE_TIMEOUT_SECS='{}', falling back to {}s",
                    raw,
                    DEFAULT_STAGE_TIMEOUT.as_secs()
                );
                Some(DEFAULT_STAGE_TIMEOUT)
            }
        },
        Err(_) => Some(DEFAULT_STAGE_TIMEOUT),
    }
}

/// Cancels the current run if the stage it guards overruns its budget.
///
/// Dropping the guard disarms it, so the normal path (stage finished) never
/// leaves a timer behind that would kill the *next* stage.
pub struct StageWatchdog {
    disarmed: std::sync::Arc<AtomicBool>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl StageWatchdog {
    /// Start a watchdog for `stage_name`. `None` timeout disables it.
    pub fn start(stage_name: &str, timeout: Option<Duration>) -> Self {
        let disarmed = std::sync::Arc::new(AtomicBool::new(false));

        let timeout = match timeout {
            Some(t) => t,
            None => {
                return Self {
                    disarmed,
                    handle: None,
                };
            }
        };

        let flag = disarmed.clone();
        let stage = stage_name.to_string();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            if !flag.load(Ordering::SeqCst) {
                tracing::warn!(
                    "[Cancel] Stage '{}' exceeded {}s, requesting cancellation",
                    stage,
                    timeout.as_secs()
                );
                request_cancel(format!(
                    "stage '{}' exceeded its {}s budget",
                    stage,
                    timeout.as_secs()
                ));
            }
        });

        Self {
            disarmed,
            handle: Some(handle),
        }
    }

    /// Stop the timer without cancelling anything.
    pub fn disarm(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        self.disarmed.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl Drop for StageWatchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Error text used when a stage is cancelled, so callers can distinguish a
/// stop from a genuine failure.
pub fn cancellation_message() -> String {
    match cancel_reason() {
        Some(reason) => format!("cancelled: {}", reason),
        None => "cancelled by user".to_string(),
    }
}

/// Clear a stop left over from a run that has already ended.
///
/// The flag is process-global and survives the run it was aimed at, which is
/// what lets the caller report *why* a run stopped. The flip side is that the
/// next independent run would read it as its own stop and abort immediately —
/// e.g. pressing Stop during a pipeline run, then asking the PM agent a
/// question. While a pipeline run is actually in progress the flag means what
/// it says, so it is left alone.
pub fn clear_stale_cancel_if_idle() {
    clear_stale_cancel_unless(crate::execution_guard::is_execution_in_progress());
}

/// Testable core of [`clear_stale_cancel_if_idle`].
fn clear_stale_cancel_unless(run_in_progress: bool) {
    if !run_in_progress && is_cancelled() {
        tracing::debug!("[Cancel] Clearing stale cancel flag before an independent run");
        reset_cancel();
    }
}

/// Turn the first Ctrl+C into a cooperative stop instead of a killed process.
///
/// Without this, `SIGINT` terminates the CLI mid-write: the iteration is left
/// `Running` on disk, the stage transcript ends on a dangling user turn and the
/// next `cowork continue` cannot tell a crash from a stop. With it the agent
/// loop exits at its next safe boundary and the executor records `Paused`.
///
/// The spawned task ends after the first signal, so a second Ctrl+C falls back
/// to the default disposition — which is what someone who presses it twice
/// actually wants.
///
/// Call once per process, before the pipeline starts.
pub fn install_ctrl_c_handler() {
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            request_cancel("Ctrl+C");
            eprintln!("\n⏹ Stopping after the current step — press Ctrl+C again to quit immediately.");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cancel flag is process-global and `cargo test` runs these in
    /// parallel, so every test that touches it takes this lock first.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn request_and_reset_round_trip() {
        let _guard = lock();
        reset_cancel();
        assert!(!is_cancelled());
        assert!(cancel_reason().is_none());

        request_cancel("user pressed stop");
        assert!(is_cancelled());
        assert_eq!(cancel_reason().as_deref(), Some("user pressed stop"));

        reset_cancel();
        assert!(!is_cancelled());
        assert!(cancel_reason().is_none());
    }

    #[test]
    fn first_reason_wins() {
        let _guard = lock();
        reset_cancel();
        request_cancel("watchdog");
        request_cancel("second caller");
        assert_eq!(cancel_reason().as_deref(), Some("watchdog"));
        reset_cancel();
    }

    #[test]
    fn cancellation_message_falls_back_when_no_reason() {
        let _guard = lock();
        reset_cancel();
        assert_eq!(cancellation_message(), "cancelled by user");

        request_cancel("stage 'coding' exceeded its 60s budget");
        assert!(cancellation_message().contains("coding"));
        reset_cancel();
    }

    #[test]
    fn stale_cancel_is_cleared_for_independent_runs_only() {
        let _guard = lock();

        // No pipeline run in flight: the flag belongs to a run that is over.
        reset_cancel();
        request_cancel("stopped the previous run");
        clear_stale_cancel_unless(false);
        assert!(!is_cancelled(), "a finished run's stop must not leak forward");

        // A pipeline run is in flight: the stop means what it says.
        reset_cancel();
        request_cancel("user pressed stop");
        clear_stale_cancel_unless(true);
        assert!(
            is_cancelled(),
            "clearing the flag mid-run would swallow the user's stop"
        );

        reset_cancel();
    }

    /// A stop request that arrives before a stage begins must stop the stage,
    /// not be silently dropped by starting work anyway.
    #[tokio::test]
    async fn cancelled_request_stops_a_stage_before_it_starts() {
        let _guard = lock();
        reset_cancel();
        request_cancel("user pressed stop");

        let project = crate::domain::Project::new("temp");
        let iteration =
            crate::domain::Iteration::create_genesis(&project, "t".into(), "d".into());
        let ctx = crate::pipeline::PipelineContext::new(
            project,
            iteration,
            std::path::PathBuf::from("/tmp/cowork-cancel-test"),
        );

        let result = crate::pipeline::stage_executor::execute_stage_with_instruction(
            &ctx,
            std::sync::Arc::new(silent_backend()),
            "prd",
            "unused",
            None,
        )
        .await;

        match result {
            crate::pipeline::StageResult::Cancelled(reason) => {
                assert!(
                    reason.contains("user pressed stop"),
                    "the user's reason must survive to the result: {reason}"
                );
            }
            other => panic!("expected Cancelled, got {other:?}"),
        }

        reset_cancel();
    }

    struct SilentBackend;

    #[async_trait::async_trait]
    impl crate::interaction::InteractiveBackend for SilentBackend {
        async fn show_message(
            &self,
            _level: crate::interaction::MessageLevel,
            _content: String,
        ) {
        }

        async fn request_input(
            &self,
            _prompt: &str,
            _options: Vec<crate::interaction::InputOption>,
            _initial_content: Option<String>,
        ) -> anyhow::Result<crate::interaction::InputResponse> {
            Ok(crate::interaction::InputResponse::Cancel)
        }

        async fn show_progress(
            &self,
            _task_id: String,
            _progress: crate::interaction::ProgressInfo,
        ) {
        }

        async fn submit_response(&self, _request_id: String, _response: String) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn silent_backend() -> SilentBackend {
        SilentBackend
    }
}
