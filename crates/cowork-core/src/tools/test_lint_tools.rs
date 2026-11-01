// Test and lint tools
//
// These tools are the verification half of the actor/critic loop, so they MUST
// run against the iteration workspace — never the process CWD. Running them in
// the wrong directory produces results about the framework's own repository,
// which silently turns "tests pass" into a lie.

use adk_core::{Tool, ToolContext};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use super::file_tools::validate_path_security_within_workspace;

/// Default timeout for a test run. Test suites legitimately take minutes.
const DEFAULT_TEST_TIMEOUT_SECS: u64 = 600;

/// Default timeout for a lint run.
const DEFAULT_LINT_TIMEOUT_SECS: u64 = 300;

/// Hard ceiling for a caller-supplied timeout.
const MAX_TIMEOUT_SECS: u64 = 1800;

/// Per-stream character budget returned to the model (head + tail kept).
const MAX_STREAM_CHARS: usize = 6000;

/// Portion of `MAX_STREAM_CHARS` reserved for the tail, where errors usually are.
const TAIL_CHARS: usize = 2000;

// ============================================================================
// Shared helpers
// ============================================================================

/// Truncate a stream while keeping both the beginning and the end.
///
/// Tool output is unbounded: `cargo test` or a noisy build can emit megabytes,
/// which would blow up the context window and drown the actual failure. We keep
/// the head for progress/context and the tail because compiler errors and test
/// failure summaries live there.
fn truncate_stream(text: &str, max_chars: usize) -> (String, bool) {
    super::truncate_tool_output(text, max_chars, TAIL_CHARS)
}

/// Resolve the directory a command should run in.
///
/// `path` is interpreted relative to the iteration workspace and may not escape
/// it. Returns a clear tool error instead of silently falling back to CWD.
fn resolve_exec_dir(path: &str, tool_name: &str) -> adk_core::Result<PathBuf> {
    let workspace = super::current_workspace_dir()?;

    let safe = validate_path_security_within_workspace(path, &workspace).map_err(|e| {
        adk_core::AdkError::tool(format!("{}: {}", tool_name, e))
    })?;

    let dir = workspace.join(safe);

    if !dir.exists() {
        return Err(adk_core::AdkError::tool(format!(
            "{}: path does not exist in workspace: {}",
            tool_name, path
        )));
    }

    Ok(dir)
}

/// Run a shell command inside `dir` with a hard timeout.
///
/// Returns `(stdout, stderr, exit_code, timed_out)`.
async fn run_shell_command(
    command: &str,
    dir: &Path,
    timeout_secs: u64,
) -> adk_core::Result<(String, String, Option<i32>, bool)> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", command]);
        c
    };

    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(command);
        c
    };

    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await {
        Ok(Ok(output)) => Ok((
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
            output.status.code(),
            false,
        )),
        Ok(Err(e)) => Err(adk_core::AdkError::tool(format!(
            "Failed to execute command '{}': {}",
            command, e
        ))),
        Err(_) => Ok((String::new(), String::new(), None, true)),
    }
}

fn resolve_timeout(args: &Value, default_secs: u64) -> u64 {
    args.get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(default_secs)
        .clamp(1, MAX_TIMEOUT_SECS)
}

// ============================================================================
// CheckTestsTool
// ============================================================================

pub struct CheckTestsTool;

#[async_trait]
impl Tool for CheckTestsTool {
    fn name(&self) -> &str {
        "check_tests"
    }

    fn description(&self) -> &str {
        "Run the project's test suite inside the iteration workspace and return results. \
         Automatically detects project type (Rust, Node.js, Python, Go) and picks the \
         appropriate command. Output is truncated to the most relevant head/tail. \
         Use this to VERIFY your changes actually work instead of assuming they do."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Subdirectory to run in, relative to workspace (default: \".\")"
                },
                "test_command": {
                    "type": "string",
                    "description": "Optional: override the auto-detected command (e.g. 'cargo test --lib')"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Timeout in seconds (default: 600, max: 1800)"
                }
            }
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let dir = resolve_exec_dir(path, "check_tests")?;

        let test_command = match args.get("test_command").and_then(|v| v.as_str()) {
            Some(cmd) => cmd.to_string(),
            None => detect_test_command(&dir)?,
        };

        let timeout_secs = resolve_timeout(&args, DEFAULT_TEST_TIMEOUT_SECS);

        super::notify_tool_call("check_tests", &json!({"command": test_command}));

        let (stdout_raw, stderr_raw, exit_code, timed_out) =
            run_shell_command(&test_command, &dir, timeout_secs).await?;

        if timed_out {
            super::notify_tool_result(
                "check_tests",
                &Err(adk_core::AdkError::tool("timeout".to_string())),
            );
            return Ok(json!({
                "status": "timeout",
                "command": test_command,
                "timeout_secs": timeout_secs,
                "workspace": dir.to_string_lossy().to_string(),
                "message": format!(
                    "Test command exceeded {}s and was killed. Narrow the scope (e.g. 'cargo test --lib', a single test name) or raise timeout_secs.",
                    timeout_secs
                )
            }));
        }

        let (stdout, stdout_truncated) = truncate_stream(&stdout_raw, MAX_STREAM_CHARS);
        let (stderr, stderr_truncated) = truncate_stream(&stderr_raw, MAX_STREAM_CHARS);
        let success = exit_code == Some(0);

        let (passed, failed, ignored) = parse_test_output(&stdout_raw, &stderr_raw);

        super::notify_tool_result(
            "check_tests",
            &Ok(json!({"status": if success { "passed" } else { "failed" }})),
        );

        Ok(json!({
            "status": if success { "passed" } else { "failed" },
            "command": test_command,
            "exit_code": exit_code,
            "tests_passed": passed,
            "tests_failed": failed,
            "tests_ignored": ignored,
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "workspace": dir.to_string_lossy().to_string()
        }))
    }
}

// ============================================================================
// CheckLintTool
// ============================================================================

pub struct CheckLintTool;

#[async_trait]
impl Tool for CheckLintTool {
    fn name(&self) -> &str {
        "check_lint"
    }

    fn description(&self) -> &str {
        "Run the project's linter inside the iteration workspace and return findings. \
         Automatically detects project type (clippy for Rust, eslint for Node.js, etc.). \
         Output is truncated to the most relevant head/tail."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Subdirectory to run in, relative to workspace (default: \".\")"
                },
                "lint_command": {
                    "type": "string",
                    "description": "Optional: override the auto-detected command (e.g. 'cargo clippy', 'npm run lint')"
                },
                "fix": {
                    "type": "boolean",
                    "description": "Auto-fix issues when supported (default: false)"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Timeout in seconds (default: 300, max: 1800)"
                }
            }
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let dir = resolve_exec_dir(path, "check_lint")?;

        let fix = args.get("fix").and_then(|v| v.as_bool()).unwrap_or(false);
        let timeout_secs = resolve_timeout(&args, DEFAULT_LINT_TIMEOUT_SECS);

        let lint_command = match args.get("lint_command").and_then(|v| v.as_str()) {
            Some(cmd) => cmd.to_string(),
            None => detect_lint_command(&dir, fix)?,
        };

        super::notify_tool_call("check_lint", &json!({"command": lint_command}));

        let (stdout_raw, stderr_raw, exit_code, timed_out) =
            run_shell_command(&lint_command, &dir, timeout_secs).await?;

        if timed_out {
            super::notify_tool_result(
                "check_lint",
                &Err(adk_core::AdkError::tool("timeout".to_string())),
            );
            return Ok(json!({
                "status": "timeout",
                "command": lint_command,
                "timeout_secs": timeout_secs,
                "workspace": dir.to_string_lossy().to_string(),
                "message": format!(
                    "Lint command exceeded {}s and was killed. Narrow the scope or raise timeout_secs.",
                    timeout_secs
                )
            }));
        }

        let (stdout, stdout_truncated) = truncate_stream(&stdout_raw, MAX_STREAM_CHARS);
        let (stderr, stderr_truncated) = truncate_stream(&stderr_raw, MAX_STREAM_CHARS);
        let success = exit_code == Some(0);

        let (warnings, errors) = parse_lint_output(&stdout_raw, &stderr_raw);

        super::notify_tool_result(
            "check_lint",
            &Ok(json!({"status": if success { "clean" } else { "issues_found" }})),
        );

        Ok(json!({
            "status": if success { "clean" } else { "issues_found" },
            "command": lint_command,
            "exit_code": exit_code,
            "warnings": warnings,
            "errors": errors,
            "total_issues": warnings + errors,
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "workspace": dir.to_string_lossy().to_string()
        }))
    }
}

// ============================================================================
// Detection helpers
// ============================================================================

/// Detect appropriate test command based on project type
fn detect_test_command(dir: &std::path::Path) -> adk_core::Result<String> {
    if dir.join("Cargo.toml").exists() {
        return Ok("cargo test".to_string());
    }

    if dir.join("package.json").exists() {
        return package_manager_command(dir, "test");
    }

    if dir.join("pytest.ini").exists()
        || dir.join("pyproject.toml").exists()
        || dir.join("setup.py").exists()
    {
        return Ok("pytest".to_string());
    }

    if dir.join("go.mod").exists() {
        return Ok("go test ./...".to_string());
    }

    Err(adk_core::AdkError::tool(
        "Could not detect project type in the workspace. Create the project files first, or pass test_command explicitly.".to_string()
    ))
}

/// Detect appropriate lint command based on project type
fn detect_lint_command(dir: &std::path::Path, fix: bool) -> adk_core::Result<String> {
    if dir.join("Cargo.toml").exists() {
        return Ok(if fix {
            "cargo clippy --fix --allow-dirty --allow-staged".to_string()
        } else {
            "cargo clippy -- -D warnings".to_string()
        });
    }

    if dir.join("package.json").exists() {
        return package_manager_command(dir, if fix { "lint:fix" } else { "lint" });
    }

    if dir.join("setup.py").exists() || dir.join("pyproject.toml").exists() {
        return Ok(if fix {
            "black . && isort .".to_string()
        } else {
            "flake8 .".to_string()
        });
    }

    if dir.join("go.mod").exists() {
        return Ok("golangci-lint run".to_string());
    }

    Err(adk_core::AdkError::tool(
        "Could not detect project type in the workspace. Create the project files first, or pass lint_command explicitly.".to_string()
    ))
}

/// Build a package-manager command, preferring the lockfile that is present.
///
/// Also verifies the script actually exists — otherwise the model gets an opaque
/// "missing script" failure and may conclude the code is broken.
fn package_manager_command(dir: &std::path::Path, script: &str) -> adk_core::Result<String> {
    let pkg_path = dir.join("package.json");
    let raw = std::fs::read_to_string(&pkg_path).map_err(|e| {
        adk_core::AdkError::tool(format!("Failed to read package.json: {}", e))
    })?;

    let has_script = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("scripts").and_then(|s| s.get(script)).cloned())
        .is_some();

    if !has_script {
        return Err(adk_core::AdkError::tool(format!(
            "package.json has no \"{}\" script. Add one, or pass the command explicitly.",
            script
        )));
    }

    let runner = if dir.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if dir.join("yarn.lock").exists() {
        "yarn"
    } else if dir.join("bun.lockb").exists() {
        "bun run"
    } else {
        "npm run"
    };

    Ok(format!("{} {}", runner, script))
}

// ============================================================================
// Output parsing
// ============================================================================

/// Parse test output to extract pass/fail/ignored counts.
///
/// `cargo test` emits one `test result:` line per target (lib, bins, integration
/// tests), so all of them are summed instead of only the first one.
fn parse_test_output(stdout: &str, stderr: &str) -> (u32, u32, u32) {
    let combined = format!("{}\n{}", stdout, stderr);

    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut ignored = 0u32;
    let mut found = false;

    for line in combined.lines().filter(|l| l.contains("test result:")) {
        found = true;
        let parts: Vec<&str> = line.split_whitespace().collect();

        let count_before = |keyword: &str| -> u32 {
            parts
                .iter()
                .position(|&s| s == keyword)
                .and_then(|i| parts.get(i.saturating_sub(1)))
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0)
        };

        passed += count_before("passed;");
        failed += count_before("failed;");
        ignored += count_before("ignored;");
    }

    if found {
        return (passed, failed, ignored);
    }

    // Jest / Vitest style summary: "Tests: 3 failed, 12 passed, 15 total"
    for line in combined.lines().filter(|l| l.trim_start().starts_with("Tests:")) {
        for segment in line.split(',') {
            let segment = segment.trim();
            let segment = segment
                .strip_prefix("Tests:")
                .unwrap_or(segment)
                .trim();

            let Some(count) = segment
                .split_whitespace()
                .next()
                .and_then(|s| s.trim_start_matches('(').parse::<u32>().ok())
            else {
                continue;
            };

            if segment.contains("failed") {
                failed += count;
            } else if segment.contains("passed") {
                passed += count;
            }
        }
    }

    (passed, failed, ignored)
}

/// Parse lint output to extract warning/error counts, ignoring summary lines that
/// would otherwise double count (e.g. "warning: 3 warnings emitted").
fn parse_lint_output(stdout: &str, stderr: &str) -> (u32, u32) {
    let combined = format!("{}\n{}", stdout, stderr);

    let mut warnings = 0u32;
    let mut errors = 0u32;

    for line in combined.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("warning:") {
            warnings += 1;
        } else if trimmed.starts_with("error:") || trimmed.starts_with("error[") {
            errors += 1;
        }
    }

    if warnings > 0 || errors > 0 {
        return (warnings, errors);
    }

    // Generic fallback for linters that use other formats.
    let generic_warnings = combined.matches("warn").count() as u32;
    let generic_errors = combined.matches("error").count() as u32;

    (generic_warnings, generic_errors)
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_stream_keeps_head_and_tail() {
        let text = format!("HEAD{}TAIL", "x".repeat(20_000));
        let (out, truncated) = truncate_stream(&text, 1000);
        assert!(truncated);
        assert!(out.starts_with("HEAD"));
        assert!(out.ends_with("TAIL"));
        assert!(out.contains("characters omitted"));
    }

    #[test]
    fn test_truncate_stream_short_passthrough() {
        let (out, truncated) = truncate_stream("short", 1000);
        assert!(!truncated);
        assert_eq!(out, "short");
    }

    #[test]
    fn test_parse_test_output_sums_multiple_targets() {
        let stdout = "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n\
                      test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out";
        let (passed, failed, ignored) = parse_test_output(stdout, "");
        assert_eq!((passed, failed, ignored), (5, 1, 1));
    }

    #[test]
    fn test_parse_test_output_empty() {
        assert_eq!(parse_test_output("no tests here", ""), (0, 0, 0));
    }

    #[test]
    fn test_parse_lint_output_counts_lines_only() {
        let stdout = "warning: unused variable\nwarning: 1 warning emitted\nerror: mismatched types";
        let (warnings, errors) = parse_lint_output(stdout, "");
        assert_eq!((warnings, errors), (2, 1));
    }
}
