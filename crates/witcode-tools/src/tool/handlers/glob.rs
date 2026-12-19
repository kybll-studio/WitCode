//! Glob tool handler (glob pattern file matching, real filesystem).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError};
use crate::paths::{resolve_tool_working_directory, resolve_workspace_path};
use crate::tool::cancel::CancelToken;
use crate::tool::context::ToolContext;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    DenyPriority, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
    ToolPermissionSpec,
};

pub const MAX_GLOB_RESULTS: usize = 100;
const VCS_DIRECTORIES_TO_EXCLUDE: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];
/// Generated/heavy dependency directories that are never worth walking for
/// source searches (matches ripgrep/glob defaults for these ecosystems).
const HEAVY_DIRECTORIES_TO_EXCLUDE: &[&str] = &["node_modules", "target"];
/// Maximum filesystem entries visited by a single Glob/Grep walk.
pub(crate) const DEFAULT_WALK_ENTRY_LIMIT: usize = 200_000;
/// Active wall-clock budget for a single Glob/Grep directory walk. Kept well
/// below the 30s tool timeout so callers get an honest truncated result first.
pub(crate) const DEFAULT_WALK_TIME_BUDGET: Duration = Duration::from_secs(8);

pub fn normalize_glob_pattern(pattern: &str) -> String {
    let replaced = pattern.replace('\\', "/");
    replaced.strip_prefix("./").unwrap_or(&replaced).to_string()
}

fn escape_regex_char(c: char) -> String {
    regex::escape(&c.to_string())
}

/// Port of adapter `globPatternToRegExp`.
pub fn glob_pattern_to_regex(pattern: &str) -> Result<Regex, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        let next = chars.get(index + 1).copied();
        if ch == '*' {
            if next == Some('*') {
                let after = chars.get(index + 2).copied();
                if after == Some('/') {
                    out.push_str("(?:.*/)?");
                    index += 3;
                } else {
                    out.push_str(".*");
                    index += 2;
                }
            } else {
                out.push_str("[^/]*");
                index += 1;
            }
            continue;
        }
        if ch == '?' {
            out.push_str("[^/]");
            index += 1;
            continue;
        }
        if ch == '{' {
            if let Some(rel_end) = chars[index + 1..].iter().position(|c| *c == '}') {
                let end = index + 1 + rel_end;
                let inside: String = chars[index + 1..end].iter().collect();
                let alternatives: Vec<String> = inside.split(',').map(regex::escape).collect();
                out.push_str("(?:");
                out.push_str(&alternatives.join("|"));
                out.push(')');
                index = end + 1;
                continue;
            }
        }
        out.push_str(&escape_regex_char(ch));
        index += 1;
    }
    out.push('$');
    Regex::new(&out).map_err(|error| format!("Invalid glob pattern: {pattern} ({error})"))
}

pub struct GlobMatcher {
    full: Regex,
    basename: Option<Regex>,
}

impl GlobMatcher {
    pub fn new(pattern: &str) -> Result<Self, String> {
        let normalized = normalize_glob_pattern(pattern);
        let full = glob_pattern_to_regex(&normalized)?;
        let basename = if normalized.contains('/') {
            None
        } else {
            Some(glob_pattern_to_regex(&normalized)?)
        };
        Ok(Self { full, basename })
    }

    pub fn is_match(&self, relative_path: &str, file_name: &str) -> bool {
        self.full.is_match(relative_path)
            || self
                .basename
                .as_ref()
                .is_some_and(|regex| regex.is_match(file_name))
    }
}

pub fn path_slash_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Display path relative to the working directory when contained, otherwise raw.
pub fn to_display_path(file_path: &Path, working_directory: &Path) -> String {
    if let Ok(relative) = file_path.strip_prefix(working_directory) {
        let text = path_slash_string(relative);
        if !text.is_empty() {
            return text;
        }
    }
    path_slash_string(file_path)
}

/// Limits for a cancellable, budgeted filesystem walk.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WalkLimits {
    pub max_entries: usize,
    pub max_duration: Duration,
}

impl Default for WalkLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_WALK_ENTRY_LIMIT,
            max_duration: DEFAULT_WALK_TIME_BUDGET,
        }
    }
}

/// How a directory walk ended. Callers must surface `BudgetExhausted` as a
/// truncated/incomplete result rather than pretending the walk was complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkOutcome {
    Completed,
    BudgetExhausted,
    Cancelled,
}

struct WalkState<'a> {
    cancel: &'a CancelToken,
    limits: WalkLimits,
    started: Instant,
    visited_entries: usize,
}

impl WalkState<'_> {
    fn check_stop(&self) -> Option<WalkOutcome> {
        if self.cancel.is_cancelled() {
            return Some(WalkOutcome::Cancelled);
        }
        if self.started.elapsed() >= self.limits.max_duration {
            return Some(WalkOutcome::BudgetExhausted);
        }
        None
    }

    fn remaining_entries(&self) -> usize {
        self.limits.max_entries.saturating_sub(self.visited_entries)
    }
}

fn is_excluded_directory(name: &str) -> bool {
    VCS_DIRECTORIES_TO_EXCLUDE.contains(&name) || HEAVY_DIRECTORIES_TO_EXCLUDE.contains(&name)
}

fn walk_files_inner(
    root: &Path,
    state: &mut WalkState<'_>,
    visitor: &mut dyn FnMut(PathBuf, &fs::Metadata),
) -> WalkOutcome {
    if let Some(outcome) = state.check_stop() {
        return outcome;
    }
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return WalkOutcome::Completed,
    };
    // Read one directory's immediate children first so they can be sorted for
    // deterministic traversal order, while still checking cancellation and the
    // entry budget on every iteration (a single directory can be huge).
    let mut children = Vec::new();
    let mut budget_hit = false;
    for entry in entries {
        if let Some(outcome) = state.check_stop() {
            return outcome;
        }
        if state.remaining_entries() == 0 {
            // Stop reading this directory, but still process the children that
            // were collected within budget so callers get honest partial results.
            budget_hit = true;
            break;
        }
        if let Ok(entry) = entry {
            children.push(entry);
        }
        state.visited_entries += 1;
    }
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        if let Some(outcome) = state.check_stop() {
            return outcome;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if is_excluded_directory(&name) {
                continue;
            }
            let outcome = walk_files_inner(&path, state, visitor);
            if outcome != WalkOutcome::Completed {
                return outcome;
            }
            continue;
        }
        if !file_type.is_file() {
            // Preserve the existing no-follow behavior: symlinks (including
            // directory symlinks/junctions) are neither traversed nor visited.
            continue;
        }
        if let Ok(meta) = fs::metadata(&path) {
            visitor(path, &meta);
        }
    }
    if budget_hit {
        return WalkOutcome::BudgetExhausted;
    }
    WalkOutcome::Completed
}

/// Cancellable, budgeted directory walk shared by Glob and Grep.
///
/// The walker never follows directory symlinks, skips VCS and heavy generated
/// directories (`node_modules`, `target`), checks the cancellation token and
/// time budget for every entry, and stops with `BudgetExhausted` after
/// `limits.max_entries` entries have been visited.
pub(crate) fn walk_files_controlled(
    root: &Path,
    cancel: &CancelToken,
    limits: WalkLimits,
    visitor: &mut dyn FnMut(PathBuf, &fs::Metadata),
) -> WalkOutcome {
    if cancel.is_cancelled() {
        return WalkOutcome::Cancelled;
    }
    let mut state = WalkState {
        cancel,
        limits,
        started: Instant::now(),
        visited_entries: 0,
    };
    walk_files_inner(root, &mut state, visitor)
}

/// Legacy budgeted walk wrapper kept for compatibility; new callers should use
/// `walk_files_controlled` so they can observe cancellation and truncation.
pub fn walk_files(root: &Path, visitor: &mut dyn FnMut(PathBuf, &fs::Metadata)) {
    let cancel = CancelToken::new();
    let _ = walk_files_controlled(root, &cancel, WalkLimits::default(), visitor);
}

fn mtime_ms(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GlobLimits {
    pub walk: WalkLimits,
}

struct GlobSearchOutcome {
    files: Vec<PathBuf>,
    truncated: bool,
}

fn glob_cancelled_error() -> ToolError {
    ToolError::Core(
        CoreError::new(CoreErrorType::ToolCancelled, "Glob was cancelled").recoverable(true),
    )
}

pub struct GlobHandler;

impl GlobHandler {
    pub(crate) async fn handle_with_limits(
        &self,
        input: Value,
        context: &ToolContext,
        limits: GlobLimits,
    ) -> Result<Value, ToolError> {
        let Some(object) = input.as_object() else {
            return Err(ToolError::Core(CoreError::tool_execution(
                "Glob input must be an object",
            )));
        };
        let Some(pattern_raw) = object.get("pattern").and_then(Value::as_str) else {
            return Err(ToolError::Core(
                CoreError::tool_execution("`pattern` must be a string").code("invalid_pattern"),
            ));
        };
        let path_arg = match object.get("path") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) => Some(path.as_str()),
            Some(_) => {
                return Err(ToolError::Core(
                    CoreError::tool_execution("`path` must be a string").code("invalid_path"),
                ))
            }
        };
        let started = Instant::now();
        let pattern = pattern_raw.trim();
        if pattern.is_empty() {
            return Err(ToolError::Core(
                CoreError::tool_execution("Glob pattern must not be empty")
                    .code("glob_invalid_pattern")
                    .recoverable(true),
            ));
        }
        let working_directory = context.working_directory.to_string_lossy().to_string();
        let workspace_root = context.workspace_root.to_string_lossy().to_string();
        let search_path = match path_arg {
            Some(path) => {
                resolve_workspace_path(path, &working_directory, &workspace_root, "read")?
            }
            None => {
                resolve_tool_working_directory(None, &working_directory, &workspace_root, "read")?
            }
        };
        let matcher = GlobMatcher::new(pattern).map_err(|message| {
            ToolError::Core(
                CoreError::tool_execution(message)
                    .code("glob_invalid_pattern")
                    .recoverable(true),
            )
        })?;

        if context.cancel.is_cancelled() {
            return Err(glob_cancelled_error());
        }
        let cancel = context.cancel.clone();
        let cancel_waiter = context.cancel.clone();
        let walk_limits = limits.walk;
        // Keep all filesystem access (metadata, directory traversal, sorting)
        // off the async worker thread.
        let mut blocking =
            tokio::task::spawn_blocking(move || -> Result<GlobSearchOutcome, ToolError> {
                if cancel.is_cancelled() {
                    return Err(glob_cancelled_error());
                }
                let meta = fs::metadata(&search_path).map_err(|error| {
                    ToolError::Core(
                        CoreError::tool_execution(format!(
                            "Glob search path is not accessible: {} ({error})",
                            search_path.display()
                        ))
                        .code("glob_io_error"),
                    )
                })?;
                if !meta.is_dir() {
                    return Err(ToolError::Core(
                        CoreError::tool_execution(format!(
                            "Glob search path must be a directory: {}",
                            search_path.display()
                        ))
                        .code("glob_invalid_path")
                        .recoverable(true),
                    ));
                }
                let mut matches: Vec<(PathBuf, u128)> = Vec::new();
                let walk_outcome = walk_files_controlled(
                    &search_path,
                    &cancel,
                    walk_limits,
                    &mut |file_path, file_meta| {
                        let relative = file_path
                            .strip_prefix(&search_path)
                            .map(path_slash_string)
                            .unwrap_or_else(|_| path_slash_string(&file_path));
                        let file_name = file_path
                            .file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if matcher.is_match(&relative, &file_name) {
                            matches.push((file_path, mtime_ms(file_meta)));
                        }
                    },
                );
                if walk_outcome == WalkOutcome::Cancelled {
                    return Err(glob_cancelled_error());
                }
                let budget_exhausted = walk_outcome == WalkOutcome::BudgetExhausted;
                matches.sort_by(|left, right| {
                    right
                        .1
                        .cmp(&left.1)
                        .then_with(|| left.0.to_string_lossy().cmp(&right.0.to_string_lossy()))
                });
                let truncated = budget_exhausted || matches.len() > MAX_GLOB_RESULTS;
                let files: Vec<PathBuf> = matches
                    .into_iter()
                    .take(MAX_GLOB_RESULTS)
                    .map(|(path, _)| path)
                    .collect();
                Ok(GlobSearchOutcome { files, truncated })
            });

        let joined = tokio::select! {
            biased;
            joined = &mut blocking => Some(joined),
            _ = cancel_waiter.cancelled() => None,
        };
        let joined = match joined {
            Some(joined) => joined,
            None => {
                // Wait for the blocking traversal to observe cancellation and
                // exit before returning, so no worker thread is left behind.
                let _ = blocking.await;
                return Err(glob_cancelled_error());
            }
        };
        let outcome = joined.map_err(|error| {
            ToolError::Core(CoreError::tool_execution(format!(
                "Glob search task failed: {error}"
            )))
        })??;
        let filenames: Vec<String> = outcome
            .files
            .iter()
            .map(|path| to_display_path(path, &context.working_directory))
            .collect();
        let duration_ms = started.elapsed().as_millis() as u64;
        Ok(json!({
            "durationMs": duration_ms,
            "numFiles": filenames.len(),
            "filenames": filenames,
            "truncated": outcome.truncated
        }))
    }
}

#[async_trait]
impl ToolHandler for GlobHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        self.handle_with_limits(input, context, GlobLimits::default())
            .await
    }
}

pub fn format_glob_model_content(output: &Value) -> String {
    let filenames: Vec<&str> = output
        .get("filenames")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let truncated = output
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if filenames.is_empty() {
        return if truncated {
            "(Results are truncated. Consider using a more specific path or pattern.)".to_string()
        } else {
            "No files found".to_string()
        };
    }
    let mut lines: Vec<String> = filenames.iter().map(|s| s.to_string()).collect();
    if truncated {
        lines.push(
            "(Results are truncated. Consider using a more specific path or pattern.)".to_string(),
        );
    }
    lines.join("\n")
}

fn validate_glob_input(input: &Value) -> Result<(), crate::error::ToolHandlerFailure> {
    let Some(object) = input.as_object() else {
        return Err(crate::error::ToolHandlerFailure::new(
            1,
            "Glob input must be an object",
        ));
    };
    if object.get("pattern").and_then(Value::as_str).is_none() {
        return Err(crate::error::ToolHandlerFailure::new(
            1,
            "`pattern` must be a string",
        ));
    }
    if let Some(path) = object.get("path") {
        if !path.is_null() && path.as_str().is_none() {
            return Err(crate::error::ToolHandlerFailure::new(
                1,
                "`path` must be a string",
            ));
        }
    }
    Ok(())
}

pub fn create_glob_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "Glob",
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(
        "Fast file pattern matching. Supports glob patterns like \"**/*.js\" or \"src/**/*.ts\". Returns matching file paths sorted by modification time.",
    )
    .timeout_ms(30_000)
    .max_output_bytes(100_000);
    let permission = ToolPermissionSpec {
        permission: "read".to_string(),
        reason: "Glob only lists file paths and has no external side effects".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::None,
        needs_approval: false,
        pattern_sources: vec![
            ToolPermissionPatternSource::Path,
            ToolPermissionPatternSource::Input,
        ],
        always_allow_pattern_sources: vec![
            ToolPermissionPatternSource::Path,
            ToolPermissionPatternSource::Input,
        ],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let input_schema = json!({
        "type": "object",
        "properties": {
            "pattern": {"type": "string", "description": "The glob pattern to match files against"},
            "path": {"type": "string", "description": "Optional directory to search. Defaults to the current working directory."}
        },
        "required": ["pattern"],
        "additionalProperties": false
    });
    let mut spec = ToolSpec::new(
        metadata,
        "glob",
        permission,
        Arc::new(GlobHandler),
        input_schema,
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_glob_input(input)));
    spec.format_model_content = Some(Arc::new(format_glob_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn glob_matches_recursive_patterns_sorted_and_limited() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join("src/a.ts"), "a").unwrap();
        fs::write(dir.path().join("src/nested/b.ts"), "b").unwrap();
        fs::write(dir.path().join("src/c.js"), "c").unwrap();
        fs::write(dir.path().join(".git/hidden.ts"), "h").unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "s");
        let output = GlobHandler
            .handle(json!({"pattern": "**/*.ts"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["numFiles"], 2);
        let names: Vec<&str> = output["filenames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(names.contains(&"src/a.ts"));
        assert!(names.contains(&"src/nested/b.ts"));
        assert!(!names.iter().any(|n| n.contains("hidden")));
        assert_eq!(output["truncated"], false);
        assert!(format_glob_model_content(&output).contains("src/a.ts"));

        // Non-recursive pattern with a subdirectory jumps via **/ omission:
        let output = GlobHandler
            .handle(json!({"pattern": "*.ts", "path": "src"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["numFiles"], 2); // matches basename anywhere under src
        let nested = GlobHandler
            .handle(json!({"pattern": "nested/*.ts", "path": "src"}), &ctx)
            .await
            .unwrap();
        assert_eq!(nested["numFiles"], 1);
    }

    #[test]
    fn glob_pattern_conversion_handles_braces_and_globs() {
        let matcher = GlobMatcher::new("src/**/*.{ts,tsx}").unwrap();
        assert!(matcher.is_match("src/a.ts", "a.ts"));
        assert!(matcher.is_match("src/x/y/b.tsx", "b.tsx"));
        assert!(!matcher.is_match("src/a.js", "a.js"));
        let matcher = GlobMatcher::new("*.md").unwrap();
        assert!(matcher.is_match("docs/readme.md", "readme.md"));
        assert!(!matcher.is_match("docs/readme.txt", "readme.txt"));
    }

    fn create_nested_tree(root: &Path, dirs: usize, files_per_dir: usize) {
        for dir_index in 0..dirs {
            let sub = root.join(format!("dir_{dir_index:03}"));
            fs::create_dir_all(&sub).unwrap();
            for file_index in 0..files_per_dir {
                fs::write(sub.join(format!("file_{file_index:03}.txt")), "needle").unwrap();
            }
        }
    }

    #[test]
    fn walk_files_controlled_cancels_mid_traversal() {
        let dir = tempfile::tempdir().unwrap();
        create_nested_tree(dir.path(), 10, 10);
        let cancel = CancelToken::new();
        let mut visited = 0usize;
        let started = Instant::now();
        let outcome = walk_files_controlled(
            dir.path(),
            &cancel,
            WalkLimits {
                max_entries: 10_000,
                max_duration: Duration::from_secs(60),
            },
            &mut |_path, _meta| {
                visited += 1;
                if visited == 5 {
                    cancel.cancel();
                }
            },
        );
        assert_eq!(outcome, WalkOutcome::Cancelled);
        assert_eq!(visited, 5, "walk must stop promptly after cancellation");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn glob_budget_exhaustion_marks_truncated_honestly() {
        let dir = tempfile::tempdir().unwrap();
        create_nested_tree(dir.path(), 2, 10);
        let ctx = ToolContext::new(dir.path(), dir.path(), "s");
        let started = Instant::now();
        let output = GlobHandler
            .handle_with_limits(
                json!({"pattern": "**/*"}),
                &ctx,
                GlobLimits {
                    walk: WalkLimits {
                        max_entries: 6,
                        max_duration: Duration::from_secs(60),
                    },
                },
            )
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(output["truncated"], true);
        let partial = output["numFiles"].as_u64().unwrap();
        assert!(
            partial > 0 && partial < 20,
            "expected honest partial results, got {partial}"
        );
        let model = format_glob_model_content(&output);
        assert!(model.contains("truncated"), "model content: {model}");

        // Time budget exhaustion also reports truncated rather than complete.
        let time_limited = GlobHandler
            .handle_with_limits(
                json!({"pattern": "**/*"}),
                &ctx,
                GlobLimits {
                    walk: WalkLimits {
                        max_entries: 10_000,
                        max_duration: Duration::ZERO,
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(time_limited["truncated"], true);
        assert_eq!(time_limited["numFiles"], 0);
        assert!(format_glob_model_content(&time_limited).contains("truncated"));
    }

    #[tokio::test]
    async fn glob_double_star_star_skips_heavy_dirs() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join("src/ok.rs"), "fn ok() {}").unwrap();
        for index in 0..50 {
            fs::write(
                dir.path().join(format!("node_modules/pkg/a_{index}.js")),
                "module.exports = 1;",
            )
            .unwrap();
            fs::write(
                dir.path().join(format!("target/debug/b_{index}.rs")),
                "fn generated() {}",
            )
            .unwrap();
        }
        fs::write(dir.path().join(".git/config"), "[core]").unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "s");
        let started = Instant::now();
        let output = GlobHandler
            .handle(json!({"pattern": "**/*"}), &ctx)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(output["truncated"], false);
        let names: Vec<&str> = output["filenames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["src/ok.rs"]);
        let js = GlobHandler
            .handle(json!({"pattern": "**/*.js"}), &ctx)
            .await
            .unwrap();
        assert_eq!(js["numFiles"], 0);
    }
}
