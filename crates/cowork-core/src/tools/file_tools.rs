// File operation tools with workspace support

use adk_core::{Tool, ToolContext};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;

use super::get_required_string_param;
use crate::persistence::IterationStore;
use crate::persistence::get_iteration_id;

// ============================================================================
// Output budgets
// ============================================================================

/// Lines returned when `read_file` is called without an explicit `limit`.
///
/// Comfortably above a typical source file, far below a generated bundle. When
/// this trips, the caller is told which lines it got and how to page.
const DEFAULT_READ_MAX_LINES: usize = 2_000;

/// Hard character cap for a single `read_file` result (~60k chars ≈ 15k tokens).
const MAX_READ_CHARS: usize = 60_000;

/// Maximum paths returned by one `list_files` call.
const LIST_FILES_MAX_ENTRIES: usize = 1_000;

// ============================================================================
// Helper Functions
// ============================================================================

/// Helper function to strip UNC path prefix on Windows
/// Windows uses \\?\ prefix for paths > 260 characters, but this can cause
/// issues with path comparison. This function removes the prefix if present.
pub fn strip_unc_prefix(path: &Path) -> PathBuf {
    let path_str = path.display().to_string();
    if path_str.starts_with(r"\\?\") {
        PathBuf::from(&path_str[4..])
    } else {
        path.to_path_buf()
    }
}

// ============================================================================
// Security Helper - Path Validation
// ============================================================================

/// Validate that a path is safe to access within a workspace
/// Rules:
/// 1. Must be relative path (no absolute paths like /tmp, C:\)
/// 2. Must not escape workspace directory (no ..)
/// 3. Must be within the provided workspace directory
pub(crate) fn validate_path_security_within_workspace(
    path: &str,
    workspace_dir: &Path,
) -> Result<PathBuf, String> {
    let path_obj = Path::new(path);

    // Rule 0: Reject empty or whitespace-only paths
    let trimmed_path = path.trim();
    if trimmed_path.is_empty() {
        return Err(format!(
            "Security: Empty path is not allowed. Path '{}' must be a valid relative path.",
            path
        ));
    }

    // Rule 1: Reject absolute paths
    if path_obj.is_absolute() {
        return Err(format!(
            "Security: Absolute paths are not allowed. Path '{}' must be relative to workspace. Use relative paths like 'src/index.html' or 'components/Button.jsx'.",
            path
        ));
    }

    // Rule 2: Reject parent directory access (..)
    if path.contains("..") {
        return Err(format!(
            "Security: Parent directory access (..) is not allowed. Path: '{}'. Files must be within the iteration workspace directory.",
            path
        ));
    }

    // Rule 2.5: Warn about paths that might contain workspace directory
    if path.contains(".cowork-v2") || path.contains("iterations") {
        return Err(format!(
            "Security: Path '{}' appears to contain workspace directory structure. Use relative paths within workspace only (e.g., 'src/index.html' instead of '.cowork-v2/iterations/iter-X/workspace/src/index.html').",
            path
        ));
    }

    // CRITICAL: workspace_dir might be relative (e.g., ".cowork-v2/...")
    // We need to canonicalize it to get the absolute path for comparison
    let workspace_dir_absolute = workspace_dir
        .canonicalize()
        .map_err(|e| format!("Failed to canonicalize workspace directory: {}", e))?;

    // Construct the absolute path of full_path
    // Since full_path might not exist, we construct it by joining workspace_dir_absolute with the relative path
    let full_path_absolute = workspace_dir_absolute.join(path);

    // Verify the full_path is within workspace_dir_absolute
    // Strip UNC prefixes for comparison
    let full_path_stripped = strip_unc_prefix(&full_path_absolute);
    let workspace_stripped = strip_unc_prefix(&workspace_dir_absolute);

    if !full_path_stripped.starts_with(&workspace_stripped) {
        return Err(format!(
            "Security: Path escapes workspace directory. Path '{}' resolves to '{}', expected to be within workspace: '{}'",
            path,
            full_path_stripped.display(),
            workspace_stripped.display()
        ));
    }

    // Return the original path (relative to workspace)

    // The caller will join it with workspace_dir to get the full path

    Ok(PathBuf::from(path))
}

// ============================================================================
// ListFilesTool
// ============================================================================

pub struct ListFilesTool;

#[async_trait]
impl Tool for ListFilesTool {
    fn name(&self) -> &str {
        "list_files"
    }

    fn description(&self) -> &str {
        "List files in a directory (recursively or non-recursively). \
         SECURITY: Only works within current directory. \
         Useful for understanding project structure."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Directory path to list (default: current directory). Must be relative path."
                },
                "recursive": {
                    "type": "boolean",
                    "description": "Whether to list files recursively (default: false)"
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Maximum depth for recursive listing (default: 3)"
                }
            }
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");

        // Get iteration workspace path
        let iteration_id = get_iteration_id().ok_or_else(|| {
            adk_core::AdkError::tool(
                "Iteration ID not set. Cannot list files without an active iteration.".to_string(),
            )
        })?;

        let iteration_store = IterationStore::new();
        let workspace_dir = iteration_store.workspace_path(&iteration_id).map_err(|e| {
            adk_core::AdkError::tool(format!("Failed to get workspace path: {}", e))
        })?;

        // Ensure workspace exists
        fs::create_dir_all(&workspace_dir)
            .map_err(|e| adk_core::AdkError::tool(format!("Failed to create workspace: {}", e)))?;

        // Handle the case where Agent passes the workspace path itself
        // If the path equals the workspace directory, treat it as "."
        let path_str = path.trim();
        let safe_path = if path_str == workspace_dir.display().to_string()
            || path_str == workspace_dir.to_string_lossy().as_ref()
        {
            "."
        } else if path_str.contains(".cowork-v2/iterations") && path_str.contains("workspace") {
            // Agent might have passed the full workspace path, extract just "."
            "."
        } else {
            path_str
        };

        // Security check - ensure path doesn't escape workspace
        let validated_path =
            match validate_path_security_within_workspace(&safe_path, &workspace_dir) {
                Ok(p) => p,
                Err(e) => {
                    return Ok(json!({
                        "status": "security_error",
                        "message": e
                    }));
                }
            };

        // Construct full path in workspace
        let full_path = workspace_dir.join(&validated_path);

        let recursive = args
            .get("recursive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let max_depth = args.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(3) as usize;

        if !full_path.exists() {
            return Ok(json!({
                "status": "error",
                "message": format!("Path not found: {} (in workspace: {})", path, iteration_id)
            }));
        }

        let mut files = Vec::new();
        let mut directories = Vec::new();
        let mut truncated = false;

        // Cap the listing: a recursive listing of a real project easily runs to
        // thousands of paths, which is noise in the context window. The caller
        // can narrow the path or use glob to be specific.
        fn budget_left(files: &[String], dirs: &[String]) -> bool {
            files.len() + dirs.len() < LIST_FILES_MAX_ENTRIES
        }

        if recursive {
            // Recursive listing with max depth
            for entry in WalkDir::new(&full_path)
                .max_depth(max_depth)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    // Prune hidden directories early (except the root itself)
                    if let Some(name) = e.file_name().to_str() {
                        if name.starts_with('.') && name != "." {
                            return false;
                        }
                    }
                    true
                })
                .filter_map(|e| e.ok())
            {
                if !budget_left(&files, &directories) {
                    truncated = true;
                    break;
                }

                // Convert to relative path (relative to workspace)
                // Strip UNC prefixes for reliable comparison
                let entry_path = entry.path();
                let entry_path_stripped = strip_unc_prefix(entry_path);
                let workspace_dir_stripped = strip_unc_prefix(&workspace_dir);

                let rel = entry_path_stripped
                    .strip_prefix(&workspace_dir_stripped)
                    .unwrap_or(&entry_path_stripped);
                let rel_str = rel.to_string_lossy();
                let path_str = format!("./{}", rel_str.trim_start_matches("./"));

                // Skip hidden files and common ignore patterns
                if should_ignore(&path_str) {
                    continue;
                }

                if entry.file_type().is_dir() {
                    directories.push(path_str);
                } else {
                    files.push(path_str);
                }
            }
        } else {
            // Non-recursive listing
            let entries = fs::read_dir(&full_path).map_err(|e| {
                adk_core::AdkError::tool(format!("Failed to read directory: {}", e))
            })?;

            for entry in entries {
                if !budget_left(&files, &directories) {
                    truncated = true;
                    break;
                }

                let entry = entry.map_err(|e| adk_core::AdkError::tool(e.to_string()))?;

                // Skip hidden at top-level
                if let Some(name) = entry.file_name().to_str() {
                    if name.starts_with('.') {
                        continue;
                    }
                }

                let full = entry.path().to_path_buf();
                // Strip UNC prefixes for reliable comparison
                let full_stripped = strip_unc_prefix(&full);
                let workspace_dir_stripped = strip_unc_prefix(&workspace_dir);

                let rel = full_stripped
                    .strip_prefix(&workspace_dir_stripped)
                    .unwrap_or(&full_stripped);
                let rel_str = rel.to_string_lossy();
                let path_str = format!("./{}", rel_str.trim_start_matches("./"));

                if should_ignore(&path_str) {
                    continue;
                }

                if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    directories.push(path_str);
                } else {
                    files.push(path_str);
                }
            }
        }

        Ok(json!({
            "status": "success",
            "path": path,
            "files": files,
            "directories": directories,
            "total_files": files.len(),
            "total_directories": directories.len(),
            "truncated": truncated,
            "hint": if truncated {
                format!(
                    "Listing stopped after {} entries. Narrow the path, lower max_depth, or use glob(path=\"...\", pattern=\"...\") to search.",
                    LIST_FILES_MAX_ENTRIES
                )
            } else {
                String::new()
            },
            "workspace": workspace_dir.to_string_lossy().to_string()
        }))
    }
}

fn should_ignore(path: &str) -> bool {
    // Normalize: we mostly work with "./..." relative paths now

    // 1) Hide dotfiles / dot-directories broadly
    // (We still keep root path "." out of this function; callers handle it)
    if let Some(name) = Path::new(path).file_name().and_then(|n| n.to_str()) {
        if name.starts_with('.') {
            return true;
        }
    }

    // 2) Common ignore patterns
    let ignore_patterns = [
        "./.git",
        "./target",
        "./node_modules",
        "./.litho",
        "./.idea",
        "./.vscode",
        "./dist",
        "./build",
        "./docs",
        "./.archived",
        ".DS_Store",
        "Thumbs.db",
    ];
    // Note: .cowork-v2 is NOT ignored - it's the V2 architecture directory structure

    ignore_patterns.iter().any(|pattern| path.contains(pattern))
}

// ============================================================================
// ReadFileTool
// ============================================================================

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read the contents of a file. Supports pagination for large files via \
         `offset` (1-based start line) and `limit` (number of lines). \
         SECURITY: Only works within current directory."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path to read (must be relative path within current directory)"
                },
                "offset": {
                    "type": "integer",
                    "description": "1-based line number to start reading from (default: 1)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to return (default: all remaining lines)"
                }
            },
            "required": ["path"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let path = get_required_string_param(&args, "path")?;

        // Get iteration workspace path
        let iteration_id = get_iteration_id().ok_or_else(|| {
            adk_core::AdkError::tool(
                "Iteration ID not set. Cannot read files without an active iteration.".to_string(),
            )
        })?;

        let iteration_store = IterationStore::new();
        let workspace_dir = iteration_store.workspace_path(&iteration_id).map_err(|e| {
            adk_core::AdkError::tool(format!("Failed to get workspace path: {}", e))
        })?;

        // Security check - ensure path is within workspace
        let safe_path = match validate_path_security_within_workspace(path, &workspace_dir) {
            Ok(p) => p,
            Err(e) => {
                return Ok(json!({
                    "status": "security_error",
                    "message": e
                }));
            }
        };

        // Construct full path in workspace
        let full_path = workspace_dir.join(&safe_path);

        if !full_path.exists() {
            return Ok(json!({
                "status": "error",
                "message": format!("File not found: {} (in workspace: {})", path, iteration_id)
            }));
        }

        match fs::read_to_string(&full_path) {
            Ok(content) => {
                let total_lines = content.lines().count();
                let total_chars = content.chars().count();

                let offset = args
                    .get("offset")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1)
                    .max(1) as usize;

                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);

                // A "read the whole file" call on a generated bundle, a lockfile
                // or a minified asset can be megabytes. That is not context, it
                // is noise: it evicts the actual task and can exceed the model's
                // window. Cap the default read and tell the caller how to page.
                let (body, start_line, end_line, truncated) = match limit {
                    None if offset == 1 && total_chars <= MAX_READ_CHARS && total_lines <= DEFAULT_READ_MAX_LINES => {
                        (content.clone(), 1, total_lines, false)
                    }
                    _ => {
                        let start_idx = offset.saturating_sub(1).min(total_lines);
                        let end_idx = match limit {
                            Some(l) => (start_idx + l).min(total_lines),
                            None => (start_idx + DEFAULT_READ_MAX_LINES).min(total_lines),
                        };

                        let slice: Vec<&str> = content
                            .lines()
                            .skip(start_idx)
                            .take(end_idx.saturating_sub(start_idx))
                            .collect();

                        let joined = slice.join("\n");
                        let (capped, char_truncated) =
                            super::truncate_tool_output(&joined, MAX_READ_CHARS, MAX_READ_CHARS / 4);

                        (
                            capped,
                            start_idx + 1,
                            end_idx,
                            end_idx < total_lines || char_truncated,
                        )
                    }
                };

                Ok(json!({
                    "status": "success",
                    "path": path,
                    "workspace_path": full_path.to_string_lossy().to_string(),
                    "content": body,
                    "start_line": start_line,
                    "end_line": end_line,
                    "total_lines": total_lines,
                    "total_chars": total_chars,
                    "truncated": truncated,
                    "hint": if truncated {
                        format!(
                            "Only lines {}-{} of {} are shown. Call read_file again with offset/limit to read the rest, or use grep to locate the relevant section.",
                            start_line, end_line, total_lines
                        )
                    } else {
                        String::new()
                    },
                    "workspace": workspace_dir.to_string_lossy().to_string()
                }))
            }
            Err(e) => Ok(json!({
                "status": "error",
                "message": format!("Failed to read file: {}", e)
            })),
        }
    }
}

// ============================================================================
// WriteFileTool
// ============================================================================

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Write content to a file. Creates parent directories if needed. \
         SECURITY: Only works within current directory. Absolute paths and .. are forbidden."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path to write (must be relative path within current directory)"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write"
                }
            },
            "required": ["path", "content"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let path = get_required_string_param(&args, "path")?;
        let content = get_required_string_param(&args, "content")?;

        // Notify tool call
        super::notify_tool_call("write_file", &json!({"path": path}));

        // Get iteration workspace path
        let iteration_id = get_iteration_id().ok_or_else(|| {
            adk_core::AdkError::tool(
                "Iteration ID not set. Cannot write files without an active iteration.".to_string(),
            )
        })?;

        let iteration_store = IterationStore::new();
        let workspace_dir = iteration_store.workspace_path(&iteration_id).map_err(|e| {
            adk_core::AdkError::tool(format!("Failed to get workspace path: {}", e))
        })?;

        // Ensure workspace exists
        fs::create_dir_all(&workspace_dir)
            .map_err(|e| adk_core::AdkError::tool(format!("Failed to create workspace: {}", e)))?;

        // Security check - ensure path is within workspace
        let safe_path = match validate_path_security_within_workspace(path, &workspace_dir) {
            Ok(p) => p,
            Err(e) => {
                super::notify_tool_result(
                    "write_file",
                    &Err(adk_core::AdkError::tool("security error".to_string())),
                );
                return Ok(json!({
                    "status": "security_error",
                    "message": e
                }));
            }
        };

        // Construct full path in workspace
        let full_path = workspace_dir.join(&safe_path);

        // Create parent directories if needed
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).map_err(|e| adk_core::AdkError::tool(e.to_string()))?;
        }

        let result = match fs::write(&full_path, content) {
            Ok(_) => {
                // Log file creation for user visibility
                println!(
                    "📝 Writing file: {} ({} lines) [iteration: {}]",
                    path,
                    content.lines().count(),
                    iteration_id
                );
                Ok(json!({
                    "status": "success",
                    "path": path,
                    "workspace_path": full_path.to_string_lossy().to_string(),
                    "lines_written": content.lines().count(),
                    "workspace": workspace_dir.to_string_lossy().to_string()
                }))
            }
            Err(e) => Ok(json!({
                "status": "error",
                "message": format!("Failed to write file: {}", e)
            })),
        };

        // Notify tool result
        if result.is_ok() {
            super::notify_tool_result("write_file", &Ok(json!({"status": "success"})));
        } else {
            super::notify_tool_result(
                "write_file",
                &Err(adk_core::AdkError::tool("error".to_string())),
            );
        }

        result
    }
}

// ============================================================================
// EditFileTool - surgical string replacement (avoid full-file rewrites)
// ============================================================================

/// Count non-overlapping occurrences of `needle` in `haystack`
fn count_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack.matches(needle).count()
}

/// 1-based line numbers where `needle` starts
fn find_occurrence_lines(haystack: &str, needle: &str, limit: usize) -> Vec<usize> {
    let mut lines = Vec::new();
    let mut search_from = 0usize;

    while search_from <= haystack.len() {
        let Some(idx) = haystack[search_from..].find(needle) else {
            break;
        };
        let absolute = search_from + idx;
        let line_no = haystack[..absolute].matches('\n').count() + 1;
        lines.push(line_no);
        if lines.len() >= limit {
            break;
        }
        search_from = absolute + needle.len().max(1);
    }

    lines
}

/// Find lines that contain the first non-empty line of `old_string` (trimmed).
/// Used to give the model a concrete anchor when exact matching fails.
fn find_anchor_lines(content: &str, old_string: &str, limit: usize) -> Vec<(usize, String)> {
    let anchor = old_string
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");

    if anchor.is_empty() {
        return Vec::new();
    }

    content
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(anchor))
        .take(limit)
        .map(|(i, line)| (i + 1, line.trim().to_string()))
        .collect()
}

pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Replace an exact string inside an existing file. This is the PREFERRED way to \
         modify code: it sends only the changed fragment instead of the whole file, which \
         is cheaper and avoids accidentally dropping unrelated code. \
         `old_string` must match the file content EXACTLY (including indentation) and must \
         be unique in the file — include a few surrounding lines to disambiguate. \
         Set `replace_all` to true to replace every occurrence instead. \
         Prefer this over `write_file` for any edit to an existing file."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path to edit (relative to workspace)"
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact text to replace, including original indentation. Must be unique unless replace_all is true."
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text. Use an empty string to delete the matched text."
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace every occurrence instead of requiring uniqueness (default: false)"
                }
            },
            "required": ["path", "old_string", "new_string"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let path = get_required_string_param(&args, "path")?;
        let old_string = get_required_string_param(&args, "old_string")?;
        let new_string = get_required_string_param(&args, "new_string")?;
        let replace_all = args
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        super::notify_tool_call("edit_file", &json!({"path": path}));

        if old_string.is_empty() {
            return Ok(json!({
                "status": "error",
                "message": "old_string must not be empty. For new files use write_file; to insert text, anchor on existing surrounding lines."
            }));
        }

        if old_string == new_string {
            return Ok(json!({
                "status": "error",
                "message": "old_string and new_string are identical — nothing to change."
            }));
        }

        let workspace_dir = super::current_workspace_dir()?;

        let safe_path = match validate_path_security_within_workspace(path, &workspace_dir) {
            Ok(p) => p,
            Err(e) => {
                return Ok(json!({
                    "status": "security_error",
                    "message": e
                }));
            }
        };

        let full_path = workspace_dir.join(&safe_path);

        if !full_path.exists() {
            return Ok(json!({
                "status": "error",
                "message": format!(
                    "File not found: {}. Use list_files / glob to locate it, or write_file to create it.",
                    path
                )
            }));
        }

        let original = match fs::read_to_string(&full_path) {
            Ok(c) => c,
            Err(e) => {
                return Ok(json!({
                    "status": "error",
                    "message": format!("Failed to read {}: {}", path, e)
                }));
            }
        };

        let occurrences = count_occurrences(&original, old_string);

        if occurrences == 0 {
            let anchors = find_anchor_lines(&original, old_string, 3);
            let hint = if anchors.is_empty() {
                "No line in the file resembles the start of old_string; re-read the file and copy the exact text.".to_string()
            } else {
                format!(
                    "Closest matching lines: {}. Re-read those lines and copy them verbatim (indentation included).",
                    anchors
                        .iter()
                        .map(|(n, t)| format!("L{}: {}", n, t))
                        .collect::<Vec<_>>()
                        .join(" | ")
                )
            };
            return Ok(json!({
                "status": "no_match",
                "path": path,
                "message": format!(
                    "old_string was not found in {}. {}. Do NOT fall back to rewriting the whole file blindly — read the file first.",
                    path, hint
                )
            }));
        }

        if occurrences > 1 && !replace_all {
            let lines = find_occurrence_lines(&original, old_string, 20);
            return Ok(json!({
                "status": "ambiguous_match",
                "path": path,
                "occurrences": occurrences,
                "lines": lines,
                "message": format!(
                    "old_string appears {} times in {} (lines {:?}). Add surrounding context to make it unique, or set replace_all=true.",
                    occurrences, path, lines
                )
            }));
        }

        let updated = if replace_all {
            original.replace(old_string, new_string)
        } else {
            original.replacen(old_string, new_string, 1)
        };

        let replacements = if replace_all { occurrences } else { 1 };

        if let Err(e) = fs::write(&full_path, &updated) {
            super::notify_tool_result(
                "edit_file",
                &Err(adk_core::AdkError::tool("write failed".to_string())),
            );
            return Ok(json!({
                "status": "error",
                "message": format!("Failed to write {}: {}", path, e)
            }));
        }

        super::notify_tool_result("edit_file", &Ok(json!({"status": "success"})));

        println!(
            "✏️  Editing file: {} ({} replacement{})",
            path,
            replacements,
            if replacements == 1 { "" } else { "s" }
        );

        Ok(json!({
            "status": "success",
            "path": path,
            "replacements": replacements,
            "lines_before": original.lines().count(),
            "lines_after": updated.lines().count()
        }))
    }
}

// ============================================================================
// RunCommandTool with blocking detection
// ============================================================================

pub struct RunCommandTool;

/// Default command timeout. Builds on a cold cache routinely exceed 30s, and a
/// timeout that is too aggressive makes the agent believe its code is broken.
const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 120;

/// Upper bound for a caller-supplied timeout.
const MAX_COMMAND_TIMEOUT_SECS: u64 = 1800;

/// Per-stream character budget returned to the model.
const MAX_COMMAND_OUTPUT_CHARS: usize = 8000;

/// Portion of the budget reserved for the tail (where errors live).
const COMMAND_OUTPUT_TAIL_CHARS: usize = 3000;

/// Split a shell command into tokens, dropping quotes and shell separators.
fn tokenize_command(command: &str) -> Vec<String> {
    command
        .split(|c: char| c.is_whitespace() || matches!(c, '&' | '|' | ';' | '(' | ')'))
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect()
}

/// Match a whole token sequence, so `vitest run` does NOT match `vite`.
fn contains_token_sequence(tokens: &[String], pattern: &str) -> bool {
    let expected: Vec<&str> = pattern.split_whitespace().collect();
    if expected.is_empty() || expected.len() > tokens.len() {
        return false;
    }

    tokens.windows(expected.len()).any(|window| {
        window
            .iter()
            .zip(&expected)
            .all(|(actual, wanted)| actual == wanted)
    })
}

#[cfg(test)]
mod blocking_tests {
    use super::*;

    #[test]
    fn test_vitest_is_not_blocking() {
        assert!(!is_blocking_service_command("npx vitest run"));
        assert!(!is_blocking_service_command("npm test -- --run"));
    }

    #[test]
    fn test_cargo_run_is_allowed() {
        // `cargo run` is how a Rust CLI gets exercised; the timeout guards it.
        assert!(!is_blocking_service_command("cargo run -- --help"));
        assert!(!is_blocking_service_command("cargo build"));
    }

    #[test]
    fn test_dev_servers_are_blocked() {
        assert!(is_blocking_service_command("npm run dev"));
        assert!(is_blocking_service_command("pnpm dev --host"));
        assert!(is_blocking_service_command("python -m http.server 8080"));
        assert!(is_blocking_service_command("uvicorn app:main"));
    }

    #[test]
    fn test_token_matching_avoids_substring_false_positives() {
        // "vite" used to match "vitest"; token matching fixes that.
        assert!(!contains_token_sequence(&tokenize_command("npx vitest"), "vite"));
        assert!(contains_token_sequence(&tokenize_command("npx vite dev"), "vite dev"));
    }
}

/// Detect if a command is a long-running service that would block execution.
///
/// Matching is token-based on purpose: the previous substring matching rejected
/// `vitest` (contains "vite") and `cargo run` (a legitimate way to exercise a
/// CLI), which pushed the agent away from verifying its own work.
fn is_blocking_service_command(command: &str) -> bool {
    const BLOCKING_SEQUENCES: &[&str] = &[
        "npm run dev",
        "npm start",
        "yarn dev",
        "yarn start",
        "pnpm dev",
        "pnpm start",
        "bun dev",
        "bun start",
        "python -m http.server",
        "http-server",
        "uvicorn",
        "gunicorn",
        "flask run",
        "django runserver",
        "manage.py runserver",
        "rails server",
        "webpack-dev-server",
        "next dev",
        "nuxt dev",
        "astro dev",
        "php -S",
    ];

    let tokens = tokenize_command(command);
    BLOCKING_SEQUENCES
        .iter()
        .any(|pattern| contains_token_sequence(&tokens, pattern))
}

#[async_trait]
impl Tool for RunCommandTool {
    fn name(&self) -> &str {
        "run_command"
    }

    fn description(&self) -> &str {
        "Execute a shell command inside the iteration workspace and return its output. \
         Use this for building, testing, and inspecting the project (e.g. 'cargo build', \
         'npm run build', 'cargo test --lib'). Long-running dev servers are rejected — \
         run one-off build/verify commands instead. Output is truncated head+tail."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute (must not start a long-running service)"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Timeout in seconds (default: 120, max: 1800). Raise it for cold builds."
                }
            },
            "required": ["command"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let command = get_required_string_param(&args, "command")?;

        // Check if command would block
        if is_blocking_service_command(command) {
            return Ok(json!({
                "status": "rejected",
                "message": format!(
                    "BLOCKED: This command starts a long-running service: '{}'. \
                     Starting a server would block the agent until timeout. \
                     To verify your work, run a one-off build or test command instead \
                     (e.g. 'cargo build', 'npm run build', 'cargo test').",
                    command
                )
            }));
        }

        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
            .clamp(1, MAX_COMMAND_TIMEOUT_SECS);

        // Get iteration workspace path
        let workspace_dir = super::current_workspace_dir()?;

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

        cmd.current_dir(&workspace_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            cmd.output(),
        )
        .await;

        match output {
            Ok(Ok(output)) => {
                let stdout_raw = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr_raw = String::from_utf8_lossy(&output.stderr).to_string();

                let (stdout, stdout_truncated) = super::truncate_tool_output(
                    &stdout_raw,
                    MAX_COMMAND_OUTPUT_CHARS,
                    COMMAND_OUTPUT_TAIL_CHARS,
                );
                let (stderr, stderr_truncated) = super::truncate_tool_output(
                    &stderr_raw,
                    MAX_COMMAND_OUTPUT_CHARS,
                    COMMAND_OUTPUT_TAIL_CHARS,
                );

                Ok(json!({
                    "status": if output.status.success() { "success" } else { "failed" },
                    "exit_code": output.status.code(),
                    "stdout": stdout,
                    "stderr": stderr,
                    "stdout_truncated": stdout_truncated,
                    "stderr_truncated": stderr_truncated,
                    "workspace": workspace_dir.to_string_lossy().to_string()
                }))
            }
            Ok(Err(e)) => Ok(json!({
                "status": "error",
                "message": format!("Failed to execute command: {}", e)
            })),
            Err(_) => Ok(json!({
                "status": "timeout",
                "timeout_secs": timeout_secs,
                "message": format!(
                    "Command exceeded {}s and was killed. If this is a legitimate long build, \
                     retry with a larger timeout_secs (max {}). If it never terminates, it is \
                     probably a dev server — do not start servers to verify work.",
                    timeout_secs, MAX_COMMAND_TIMEOUT_SECS
                )
            })),
        }
    }
}

// ============================================================================
// ReadFileTruncatedTool - Smart truncated file reading for knowledge generation
// ============================================================================

pub struct ReadFileTruncatedTool;

#[async_trait]
impl Tool for ReadFileTruncatedTool {
    fn name(&self) -> &str {
        "read_file_truncated"
    }

    fn description(&self) -> &str {
        "Read a file with intelligent truncation to prevent context overflow. \
         This tool automatically summarizes large files and provides a structured output. \
         Use this when you need to read files for knowledge generation but want to avoid \
         excessive token consumption."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to the file within workspace"
                },
                "max_chars": {
                    "type": "number",
                    "description": "Maximum characters to return (default: 2000)",
                    "default": 2000
                },
                "prefer_structure": {
                    "type": "boolean",
                    "description": "If true, prefer structure over content for code files (default: true)",
                    "default": true
                }
            },
            "required": ["path"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let path = get_required_string_param(&args, "path")?;
        let max_chars = args
            .get("max_chars")
            .and_then(|v| v.as_i64())
            .unwrap_or(2000) as usize;
        let prefer_structure = args
            .get("prefer_structure")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        // Get iteration workspace path
        let iteration_id = get_iteration_id()
            .ok_or_else(|| adk_core::AdkError::tool("Iteration ID not set".to_string()))?;

        let iteration_store = IterationStore::new();
        let workspace_dir = iteration_store
            .workspace_path(&iteration_id)
            .map_err(|e| adk_core::AdkError::tool(format!("Failed to get workspace: {}", e)))?;

        // Validate path security
        let safe_path = validate_path_security_within_workspace(&path, &workspace_dir)
            .map_err(|e| adk_core::AdkError::tool(e))?;

        // Construct full path in workspace
        let full_path = workspace_dir.join(&safe_path);

        // Read file content
        let content = fs::read_to_string(&full_path)
            .map_err(|e| adk_core::AdkError::tool(format!("Failed to read file: {}", e)))?;
        let file_ext = full_path.extension().and_then(|e| e.to_str()).unwrap_or("");

        let is_code_file = matches!(
            file_ext,
            "rs" | "js" | "jsx" | "ts" | "tsx" | "py" | "java" | "go" | "cpp" | "c" | "h"
        );

        // Smart truncation based on file type and preferences
        let truncated_content = if content.len() <= max_chars {
            content.clone()
        } else if is_code_file && prefer_structure {
            // For code files, extract structure (functions, classes, etc.)
            extract_code_structure(&content, max_chars, file_ext)
        } else {
            // For other files, simple truncation with context
            truncate_with_context(&content, max_chars)
        };

        let total_chars = content.len();
        let truncated = total_chars > max_chars;

        Ok(json!({
            "path": path,
            "file_size": total_chars,
            "returned_size": truncated_content.len(),
            "truncated": truncated,
            "is_code_file": is_code_file,
            "content": truncated_content,
            "original_lines": content.lines().count(),
            "returned_lines": truncated_content.lines().count()
        }))
    }
}

// ============================================================================
// ReadFileWithLimitTool - File reading with call count tracking
// ============================================================================

pub struct ReadFileWithLimitTool {
    max_calls: usize,
    call_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl ReadFileWithLimitTool {
    pub fn new(max_calls: usize) -> Self {
        Self {
            max_calls,
            call_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    pub fn reset(&self) {
        self.call_count
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn calls_remaining(&self) -> usize {
        let current = self.call_count.load(std::sync::atomic::Ordering::SeqCst);
        if current >= self.max_calls {
            0
        } else {
            self.max_calls - current
        }
    }
}

#[async_trait]
impl Tool for ReadFileWithLimitTool {
    fn name(&self) -> &str {
        "read_file_with_limit"
    }

    fn description(&self) -> &str {
        "Read a file with a call limit to prevent excessive file reading. \
         This tool tracks the number of calls and enforces a maximum limit. \
         Use this when you need to read multiple files but want to control token usage."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path to the file within workspace"
                },
                "max_chars": {
                    "type": "number",
                    "description": "Maximum characters to return (default: 3000)",
                    "default": 3000
                }
            },
            "required": ["path"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        // Check call limit
        let current_calls = self
            .call_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        if current_calls >= self.max_calls {
            return Ok(json!({
                "status": "limit_exceeded",
                "message": format!(
                    "File reading limit exceeded (max {} calls). Please use the information you've already gathered.",
                    self.max_calls
                ),
                "calls_made": current_calls + 1,
                "max_calls": self.max_calls
            }));
        }

        let path = get_required_string_param(&args, "path")?;
        let max_chars = args
            .get("max_chars")
            .and_then(|v| v.as_i64())
            .unwrap_or(3000) as usize;

        // Get iteration workspace path
        let iteration_id = get_iteration_id()
            .ok_or_else(|| adk_core::AdkError::tool("Iteration ID not set".to_string()))?;

        let iteration_store = IterationStore::new();
        let workspace_dir = iteration_store
            .workspace_path(&iteration_id)
            .map_err(|e| adk_core::AdkError::tool(format!("Failed to get workspace: {}", e)))?;

        // Validate path security
        let safe_path = validate_path_security_within_workspace(&path, &workspace_dir)
            .map_err(|e| adk_core::AdkError::tool(e))?;

        // Construct full path in workspace
        let full_path = workspace_dir.join(&safe_path);

        // Read file content
        let content = fs::read_to_string(&full_path)
            .map_err(|e| adk_core::AdkError::tool(format!("Failed to read file: {}", e)))?;

        // Smart truncation
        let truncated_content = if content.len() <= max_chars {
            content.clone()
        } else {
            truncate_with_context(&content, max_chars)
        };

        Ok(json!({
            "status": "success",
            "path": path,
            "file_size": content.len(),
            "returned_size": truncated_content.len(),
            "truncated": content.len() > max_chars,
            "content": truncated_content,
            "calls_remaining": self.max_calls - (current_calls + 1)
        }))
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Extract code structure (functions, classes, etc.) instead of full content
fn extract_code_structure(content: &str, max_chars: usize, file_ext: &str) -> String {
    let mut structure = String::new();

    // Define patterns for different languages
    let patterns = match file_ext {
        "rs" => vec![
            (r"(?m)^(pub )?(async )?fn \w+.*?\{", "Function"),
            (r"(?m)^pub (struct|enum|trait) \w+", "Type"),
            (r"(?m)^impl \w+", "Implementation"),
        ],
        "js" | "jsx" | "ts" | "tsx" => vec![
            (r"(?m)^(export )?(async )?function \w+.*?\{", "Function"),
            (
                r"(?m)^(export )?(const|let|var) \w+.*?=.*=>",
                "Arrow Function",
            ),
            (r"(?m)^class \w+", "Class"),
            (r"(?m)^interface \w+", "Interface"),
        ],
        "py" => vec![
            (r"(?m)^def \w+.*?\:", "Function"),
            (r"(?m)^class \w+.*?\:", "Class"),
        ],
        _ => vec![],
    };

    let lines: Vec<&str> = content.lines().collect();
    let mut char_count = 0;

    for line in &lines {
        // Check if line matches any pattern
        let mut is_structure = false;
        for (pattern, _) in &patterns {
            if let Ok(re) = regex::Regex::new(pattern) {
                if re.is_match(line) {
                    is_structure = true;
                    break;
                }
            }
        }

        // Include structure lines and important comments
        if is_structure || line.trim().starts_with("//") || line.trim().starts_with("#") {
            let line_with_newline = format!("{}\n", line);
            if char_count + line_with_newline.len() > max_chars {
                structure.push_str("...\n");
                break;
            }
            structure.push_str(&line_with_newline);
            char_count += line_with_newline.len();
        }
    }

    // If no structure found, return first N lines
    if structure.is_empty() {
        let mut result = String::new();
        for line in lines.iter().take(20) {
            if result.len() + line.len() > max_chars {
                break;
            }
            result.push_str(line);
            result.push('\n');
        }
        result
    } else {
        structure
    }
}

/// Truncate content with context preservation
/// Uses character-safe truncation to avoid splitting multi-byte UTF-8 characters
fn truncate_with_context(content: &str, max_chars: usize) -> String {
    let char_count = content.chars().count();
    
    if char_count <= max_chars {
        return content.to_string();
    }

    // For longer content, return beginning and end with ellipsis
    let keep_start = max_chars / 2;
    let keep_end = max_chars - keep_start - 10; // 10 for ellipsis

    // Use chars() iterator for UTF-8 safe truncation
    let start: String = content.chars().take(keep_start).collect();
    let end: String = content.chars().skip(char_count.saturating_sub(keep_end)).collect();

    format!("{}\n\n[... content truncated ...]\n\n{}", start, end)
}
