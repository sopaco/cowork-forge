// Code search tools: grep (content search) and glob (file discovery)
//
// Why these exist: without them the agent can only guess paths and then read
// entire files, which is both slow and context-expensive. Every mainstream
// coding agent exposes content search + file matching, and those two tools are
// what make "explore the repo before editing" actually feasible.

use adk_core::{Tool, ToolContext};
use async_trait::async_trait;
use globset::{Glob, GlobSetBuilder};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::get_required_string_param;

/// Files larger than this are skipped by search tools.
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Hard ceiling on returned results, regardless of what the model asks for.
const MAX_RESULTS_CEILING: usize = 500;

/// Default number of results when the model does not specify.
const DEFAULT_MAX_RESULTS: usize = 100;

/// Convert an absolute path into a workspace-relative, forward-slash path.
fn to_display_path(path: &Path, workspace: &Path) -> String {
    let rel = path.strip_prefix(workspace).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

/// Skip binary files without reading the whole thing twice.
fn looks_binary(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(8192)];
    probe.contains(&0u8)
}

/// Build a walker rooted at `root` that honours .gitignore and skips hidden dirs.
fn build_walker(root: &Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .parents(false)
        .ignore(false)
        .max_filesize(Some(MAX_SEARCH_FILE_BYTES))
        .follow_links(false)
        .build()
}

/// Compile a glob pattern. A pattern without a path separator is treated as
/// `**/<pattern>` so that `*.rs` matches nested files instead of only the root.
fn compile_glob(pattern: &str) -> Result<globset::GlobSet, String> {
    let normalized = if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{}", pattern)
    };

    let glob = Glob::new(&normalized).map_err(|e| format!("Invalid glob pattern '{}': {}", pattern, e))?;
    let mut builder = GlobSetBuilder::new();
    builder.add(glob);
    builder
        .build()
        .map_err(|e| format!("Failed to build glob matcher: {}", e))
}

// ============================================================================
// GrepTool
// ============================================================================

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents with a regular expression and return matching lines with \
         file paths and line numbers. Use this to FIND code before editing it instead of \
         guessing paths or reading whole files. Respects .gitignore and skips binary files. \
         Example: grep(pattern=\"fn handle_request\", glob=\"*.rs\")."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regular expression to search for (literal text also works)"
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search, relative to workspace (default: \".\")"
                },
                "glob": {
                    "type": "string",
                    "description": "Only search files matching this glob, e.g. \"*.rs\" or \"src/**/*.ts\""
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "Case-insensitive matching (default: false)"
                },
                "context_lines": {
                    "type": "integer",
                    "description": "Lines of context around each match, 0-5 (default: 0)"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum matching lines to return (default: 100)"
                },
                "files_only": {
                    "type": "boolean",
                    "description": "Return only the list of matching file paths (default: false)"
                }
            },
            "required": ["pattern"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let pattern = get_required_string_param(&args, "pattern")?;
        let rel_path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let file_glob = args.get("glob").and_then(|v| v.as_str());
        let case_insensitive = args
            .get("case_insensitive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let context_lines = args
            .get("context_lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(5) as usize;
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_MAX_RESULTS as u64)
            .min(MAX_RESULTS_CEILING as u64) as usize;
        let files_only = args
            .get("files_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let re = match RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .build()
        {
            Ok(re) => re,
            Err(e) => {
                return Ok(json!({
                    "status": "error",
                    "message": format!("Invalid regular expression '{}': {}", pattern, e)
                }));
            }
        };

        let glob_set = match file_glob.map(compile_glob).transpose() {
            Ok(g) => g,
            Err(e) => {
                return Ok(json!({
                    "status": "error",
                    "message": e
                }));
            }
        };

        let workspace = super::current_workspace_dir()?;
        let root = match super::file_tools::validate_path_security_within_workspace(
            rel_path, &workspace,
        ) {
            Ok(p) => workspace.join(p),
            Err(e) => {
                return Ok(json!({
                    "status": "security_error",
                    "message": e
                }));
            }
        };

        if !root.exists() {
            return Ok(json!({
                "status": "error",
                "message": format!("Path not found in workspace: {}", rel_path)
            }));
        }

        let mut results: Vec<String> = Vec::new();
        let mut matched_files: Vec<String> = Vec::new();
        let mut total_matches = 0usize;
        let mut truncated = false;

        let files: Vec<PathBuf> = if root.is_file() {
            vec![root.clone()]
        } else {
            build_walker(&root)
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .map(|e| e.into_path())
                .filter(|p| {
                    glob_set
                        .as_ref()
                        .map(|g| g.is_match(to_display_path(p, &workspace)))
                        .unwrap_or(true)
                })
                .collect()
        };

        'files: for file in files {
            if results.len() >= max_results {
                truncated = true;
                break;
            }

            let bytes = match std::fs::read(&file) {
                Ok(b) => b,
                Err(_) => continue,
            };
            if looks_binary(&bytes) {
                continue;
            }

            let content = String::from_utf8_lossy(&bytes);
            let display = to_display_path(&file, &workspace);

            let lines: Vec<&str> = content.lines().collect();
            let match_indices: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, line)| re.is_match(line))
                .map(|(i, _)| i)
                .collect();

            if match_indices.is_empty() {
                continue;
            }

            if files_only {
                matched_files.push(display);
                total_matches += match_indices.len();
                continue;
            }

            // Merge overlapping context windows so we do not print duplicate lines.
            let mut windows: Vec<(usize, usize)> = Vec::new();
            for idx in &match_indices {
                let start = idx.saturating_sub(context_lines);
                let end = (*idx + context_lines).min(lines.len().saturating_sub(1));
                match windows.last_mut() {
                    Some((_, last_end)) if start <= *last_end + 1 => {
                        *last_end = (*last_end).max(end);
                    }
                    _ => windows.push((start, end)),
                }
            }

            let match_set: std::collections::HashSet<usize> = match_indices.iter().copied().collect();

            for (start, end) in windows {
                if results.len() >= max_results {
                    truncated = true;
                    break 'files;
                }
                if context_lines > 0 {
                    results.push(format!("{}:{}-", display, start + 1));
                }
                for (i, line) in lines.iter().enumerate().take(end + 1).skip(start) {
                    let separator = if match_set.contains(&i) { ':' } else { '-' };
                    results.push(format!("{}{}{}: {}", display, separator, i + 1, line));
                    if match_set.contains(&i) {
                        total_matches += 1;
                    }
                }
            }
        }

        if total_matches == 0 && matched_files.is_empty() {
            return Ok(json!({
                "status": "no_matches",
                "pattern": pattern,
                "path": rel_path,
                "message": format!(
                    "No matches for '{}'. Try a shorter/literal pattern, drop the glob filter, or use glob to locate files first.",
                    pattern
                )
            }));
        }

        if files_only {
            return Ok(json!({
                "status": "success",
                "pattern": pattern,
                "files": matched_files,
                "total_files": matched_files.len(),
                "total_matches": total_matches,
                "truncated": truncated
            }));
        }

        Ok(json!({
            "status": "success",
            "pattern": pattern,
            "results": results,
            "total_matches": total_matches,
            "truncated": truncated,
            "note": if truncated {
                "Results were capped. Narrow the pattern, add a glob filter, or raise max_results."
            } else {
                ""
            }
        }))
    }
}

// ============================================================================
// GlobTool
// ============================================================================

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files by path pattern (e.g. \"**/*.ts\", \"src/**/mod.rs\"). \
         Use this to discover project structure and locate the files you need before \
         reading or editing them. A pattern without \"/\" is matched recursively. \
         Respects .gitignore."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern, e.g. \"**/*.rs\", \"src/**/*.tsx\", \"*.json\""
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search under, relative to workspace (default: \".\")"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of paths to return (default: 200)"
                }
            },
            "required": ["pattern"]
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> adk_core::Result<Value> {
        let pattern = get_required_string_param(&args, "pattern")?;
        let rel_path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(200)
            .min(MAX_RESULTS_CEILING as u64) as usize;

        let glob_set = match compile_glob(pattern) {
            Ok(g) => g,
            Err(e) => {
                return Ok(json!({
                    "status": "error",
                    "message": e
                }));
            }
        };

        let workspace = super::current_workspace_dir()?;
        let root = match super::file_tools::validate_path_security_within_workspace(
            rel_path, &workspace,
        ) {
            Ok(p) => workspace.join(p),
            Err(e) => {
                return Ok(json!({
                    "status": "security_error",
                    "message": e
                }));
            }
        };

        if !root.exists() {
            return Ok(json!({
                "status": "error",
                "message": format!("Path not found in workspace: {}", rel_path)
            }));
        }

        let mut matches: Vec<String> = Vec::new();
        let mut truncated = false;

        for entry in build_walker(&root).filter_map(|e| e.ok()) {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let display = to_display_path(entry.path(), &workspace);
            if !glob_set.is_match(&display) {
                continue;
            }
            matches.push(display);
            if matches.len() >= max_results {
                truncated = true;
                break;
            }
        }

        if matches.is_empty() {
            return Ok(json!({
                "status": "no_matches",
                "pattern": pattern,
                "path": rel_path,
                "message": format!(
                    "No files match '{}'. Try a broader pattern like \"**/*\" or use list_files to inspect the tree.",
                    pattern
                )
            }));
        }

        matches.sort();

        Ok(json!({
            "status": "success",
            "pattern": pattern,
            "files": matches,
            "total_files": matches.len(),
            "truncated": truncated
        }))
    }
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn test_compile_glob_without_separator_is_recursive() {
        let set = compile_glob("*.rs").unwrap();
        assert!(set.is_match("src/main.rs"));
        assert!(set.is_match("main.rs"));
        assert!(!set.is_match("src/main.ts"));
    }

    #[test]
    fn test_compile_glob_with_separator_is_anchored() {
        let set = compile_glob("src/**/*.rs").unwrap();
        assert!(set.is_match("src/a/b.rs"));
        assert!(!set.is_match("other/a.rs"));
    }

    #[test]
    fn test_looks_binary() {
        assert!(looks_binary(b"abc\0def"));
        assert!(!looks_binary(b"plain text"));
    }

    #[test]
    fn test_to_display_path_is_relative_and_forward_slashed() {
        let workspace = Path::new("/tmp/ws");
        let file = Path::new("/tmp/ws/src/main.rs");
        assert_eq!(to_display_path(file, workspace), "src/main.rs");
    }

    #[test]
    fn test_walker_skips_hidden_and_binary() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let mut f = std::fs::File::create(root.join("src/lib.rs")).unwrap();
        f.write_all(b"fn hello() {}\n").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::File::create(root.join(".git/config")).unwrap();

        let files: Vec<String> = build_walker(root)
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| to_display_path(e.path(), root))
            .collect();

        assert!(files.contains(&"src/lib.rs".to_string()));
        assert!(!files.iter().any(|p| p.starts_with(".git")));
    }
}
