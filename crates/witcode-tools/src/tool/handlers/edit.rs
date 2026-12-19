//! Edit tool handler (exact-ish string replacement with multi-strategy matchers
//! ported from `edit-matchers.ts`).

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

use crate::error::{CoreError, ToolError, ToolHandlerFailure};
use crate::paths::resolve_workspace_path;
use crate::tool::context::ToolContext;
use crate::tool::diff::create_structured_patch;
use crate::tool::edit_matchers::{
    find_edit_match, normalize_line_endings, normalize_replacement_for_match, preserve_quote_style,
    EditMatchResult,
};
use crate::tool::read_state::detect_line_endings;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    DenyPriority, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
    ToolPermissionSpec,
};

use super::file_common::{
    apply_line_endings, find_similar_filename, format_file_size, handler_failure, path_to_string,
    read_existing_text, record_post_write_state, validate_read_state_for_write,
    write_text_file_checked,
};

const EDIT_NOT_READ_MESSAGE: &str =
    "File has not been read yet. Read it first before writing to it.";
const EDIT_STALE_MESSAGE: &str = "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it.";
const EDIT_FRESHNESS_SUFFIX: &str =
    " (file state is current in your context — no need to Read it back)";
const EDIT_NOTEBOOK_MESSAGE: &str = "File is a Jupyter Notebook. Edit does not change .ipynb files; change the notebook JSON with a shell command or script instead.";
const EDIT_UNSUPPORTED_ENCODING_MESSAGE: &str = "File is not valid UTF-8 or a supported legacy encoding (GB2312, GBK, GB18030), or it is binary. Edit and Write never convert a file's encoding on their own, so nothing was written. If the file is text, make the change with a shell command that reads and writes it in its own encoding (iconv, or PowerShell Get-Content/Set-Content -Encoding), or ask the user whether to convert it to UTF-8 first. To replace the whole file with new UTF-8 text anyway, delete it first, then Write it.";
const NON_UNIQUE_OLD_STRING_MESSAGE: &str =
    "old_string is not unique in the file. Provide more surrounding context or set replace_all to true.";
const EDIT_ESCAPE_NOTE: &str = "\n(note: Edit also tried swapping \\uXXXX escapes and their characters; neither form matched, so the mismatch is likely elsewhere in old_string. Re-read the file and copy the exact surrounding text.)";
const MAX_EDIT_FILE_SIZE_BYTES: u64 = 1024 * 1024 * 1024;

pub const EDIT_ERROR_NO_CHANGE: i64 = 1;
pub const EDIT_ERROR_FILE_EXISTS_NO_OLD_STRING: i64 = 3;
pub const EDIT_ERROR_FILE_NOT_EXIST: i64 = 4;
pub const EDIT_ERROR_NOTEBOOK_FILE: i64 = 5;
pub const EDIT_ERROR_FILE_NOT_READ: i64 = 6;
pub const EDIT_ERROR_STALE_FILE: i64 = 7;
pub const EDIT_ERROR_OLD_STRING_NOT_FOUND: i64 = 8;
pub const EDIT_ERROR_AMBIGUOUS_REPLACE: i64 = 9;
pub const EDIT_ERROR_FILE_TOO_LARGE: i64 = 10;
pub const EDIT_ERROR_INVALID_PATH: i64 = 13;
pub const EDIT_ERROR_UNSUPPORTED_ENCODING: i64 = 15;

fn create_ambiguous_edit_message(match_count: usize, old_string: &str) -> String {
    if match_count > 0 {
        format!(
            "Found {match_count} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance.\nString: {old_string}"
        )
    } else {
        NON_UNIQUE_OLD_STRING_MESSAGE.to_string()
    }
}

fn parse_semantic_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => {
            if n.as_f64() == Some(1.0) {
                Some(true)
            } else if n.as_f64() == Some(0.0) {
                Some(false)
            } else {
                None
            }
        }
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" => Some(true),
            "false" | "0" | "no" | "n" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn apply_edit_to_content(content: &str, old: &str, new: &str, replace_all: bool) -> String {
    if replace_all {
        content.replace(old, new)
    } else {
        content.replacen(old, new, 1)
    }
}

struct EditOutputSpec<'a> {
    file_path: &'a str,
    original_file: String,
    actual_old_string: String,
    actual_new_string: String,
    new_content: String,
    replace_all: bool,
    match_strategy: Option<&'static str>,
    match_candidate_count: Option<usize>,
}

fn finalize_edit(
    spec: EditOutputSpec<'_>,
    context: &ToolContext,
    resolved: &Path,
    existing_line_endings: Option<&str>,
) -> Result<Value, ToolError> {
    let line_endings = existing_line_endings
        .map(str::to_string)
        .unwrap_or_else(|| detect_line_endings(&spec.original_file).to_string());
    let disk_content = apply_line_endings(&spec.new_content, &line_endings);
    let meta = write_text_file_checked(resolved, &disk_content, &context.working_directory, true)?;
    {
        let mut state = context
            .read_file_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        record_post_write_state(
            &mut state,
            &path_to_string(resolved),
            spec.file_path,
            &spec.new_content,
            "Edit",
            &meta,
        );
    }
    let patch = create_structured_patch(&spec.original_file, &spec.new_content);
    let mut output = json!({
        "filePath": spec.file_path,
        "oldString": spec.actual_old_string,
        "newString": spec.actual_new_string,
        "originalFile": spec.original_file,
        "structuredPatch": patch,
        "userModified": false,
        "replaceAll": spec.replace_all
    });
    if let Some(strategy) = spec.match_strategy {
        output["matchStrategy"] = json!(strategy);
    }
    if let Some(count) = spec.match_candidate_count {
        output["matchCandidateCount"] = json!(count);
    }
    Ok(output)
}

pub struct EditHandler;

#[async_trait]
impl ToolHandler for EditHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Edit input must be an object"));
        };
        let Some(file_path) = object.get("file_path").and_then(Value::as_str) else {
            return Err(handler_failure(1, "`file_path` must be a string"));
        };
        let Some(old_string) = object.get("old_string").and_then(Value::as_str) else {
            return Err(handler_failure(1, "`old_string` must be a string"));
        };
        let Some(new_string) = object.get("new_string").and_then(Value::as_str) else {
            return Err(handler_failure(1, "`new_string` must be a string"));
        };
        let replace_all = match object.get("replace_all") {
            None | Some(Value::Null) => false,
            Some(value) => parse_semantic_bool(value)
                .ok_or_else(|| handler_failure(1, "`replace_all` must be a boolean"))?,
        };

        if old_string == new_string {
            return Err(handler_failure(
                EDIT_ERROR_NO_CHANGE,
                "No changes to make: old_string and new_string are exactly the same.",
            ));
        }
        if file_path.is_empty() {
            return Err(handler_failure(
                EDIT_ERROR_INVALID_PATH,
                "Tool path must not be empty",
            ));
        }
        let working_directory = path_to_string(&context.working_directory);
        let workspace_root = path_to_string(&context.workspace_root);
        let resolved =
            resolve_workspace_path(file_path, &working_directory, &workspace_root, "write")?;

        // Determine target existence and type.
        let target_meta = match fs::metadata(&resolved) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(ToolError::Core(CoreError::tool_execution(format!(
                    "Failed to stat {}: {error}",
                    resolved.display()
                ))))
            }
        };
        if target_meta.as_ref().is_some_and(|meta| meta.is_dir()) {
            return Err(ToolError::Core(
                CoreError::tool_execution(format!(
                    "Cannot read directory as text file: {}",
                    resolved.display()
                ))
                .code("is_directory"),
            ));
        }
        if target_meta.as_ref().is_some_and(|meta| !meta.is_file()) {
            return Err(ToolError::Core(
                CoreError::tool_execution(format!(
                    "Cannot read non-file path as text: {}",
                    resolved.display()
                ))
                .code("not_file"),
            ));
        }

        if target_meta.is_none() {
            if old_string.is_empty() {
                return finalize_edit(
                    EditOutputSpec {
                        file_path,
                        original_file: String::new(),
                        actual_old_string: String::new(),
                        actual_new_string: new_string.to_string(),
                        new_content: new_string.to_string(),
                        replace_all,
                        match_strategy: None,
                        match_candidate_count: None,
                    },
                    context,
                    &resolved,
                    None,
                );
            }
            let suggestion = find_similar_filename(&resolved);
            let base = format!(
                "File does not exist. Note: your current working directory is {}.",
                context.working_directory.display()
            );
            let message = match suggestion {
                Some(suggestion) => format!("{base} Did you mean {suggestion}?"),
                None => base,
            };
            return Err(handler_failure(EDIT_ERROR_FILE_NOT_EXIST, message));
        }

        let snapshot = match read_existing_text(&resolved) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                return Err(handler_failure(
                    EDIT_ERROR_FILE_NOT_EXIST,
                    format!(
                        "File does not exist. Note: your current working directory is {}.",
                        context.working_directory.display()
                    ),
                ))
            }
            Err(ToolError::Core(error))
                if error.code.as_deref() == Some("unsupported_encoding") =>
            {
                return Err(handler_failure(
                    EDIT_ERROR_UNSUPPORTED_ENCODING,
                    EDIT_UNSUPPORTED_ENCODING_MESSAGE,
                ))
            }
            Err(other) => return Err(other),
        };
        if snapshot.size_bytes > MAX_EDIT_FILE_SIZE_BYTES {
            let max_size = format_file_size(MAX_EDIT_FILE_SIZE_BYTES);
            let size = format_file_size(snapshot.size_bytes);
            let size_text = if size == max_size {
                format!("{} bytes", snapshot.size_bytes)
            } else {
                size
            };
            return Err(handler_failure(
                EDIT_ERROR_FILE_TOO_LARGE,
                format!(
                    "File is too large to edit ({size_text}). Maximum editable file size is {max_size}."
                ),
            ));
        }

        let content = normalize_line_endings(&snapshot.content);
        let old_normalized = normalize_line_endings(old_string);
        let requested_new = normalize_line_endings(new_string);

        let check_read_state = || -> Result<(), ToolError> {
            let state = context
                .read_file_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(failure) = validate_read_state_for_write(
                &state,
                &path_to_string(&resolved),
                &snapshot.content,
                snapshot.mtime_ms,
                snapshot.size_bytes,
                &snapshot.revision_id,
                EDIT_ERROR_FILE_NOT_READ,
                EDIT_ERROR_STALE_FILE,
                EDIT_NOT_READ_MESSAGE,
                EDIT_STALE_MESSAGE,
            ) {
                return Err(ToolError::HandlerFailure(failure));
            }
            Ok(())
        };

        if old_normalized.is_empty() {
            if !content.trim().is_empty() {
                return Err(handler_failure(
                    EDIT_ERROR_FILE_EXISTS_NO_OLD_STRING,
                    "Cannot create new file - file already exists.",
                ));
            }
            check_read_state()?;
            return finalize_edit(
                EditOutputSpec {
                    file_path,
                    original_file: content,
                    actual_old_string: String::new(),
                    actual_new_string: requested_new.clone(),
                    new_content: requested_new,
                    replace_all,
                    match_strategy: None,
                    match_candidate_count: None,
                },
                context,
                &resolved,
                Some(snapshot.line_endings),
            );
        }

        if file_path.ends_with(".ipynb") {
            return Err(handler_failure(
                EDIT_ERROR_NOTEBOOK_FILE,
                EDIT_NOTEBOOK_MESSAGE,
            ));
        }
        check_read_state()?;

        let matched = find_edit_match(&content, &old_normalized, replace_all);
        let (actual_old, strategy, candidate_count) = match matched {
            EditMatchResult::Matched {
                actual_string,
                strategy,
                candidate_count,
            } => (actual_string, strategy, candidate_count),
            EditMatchResult::NotFound => {
                static UNICODE_ESCAPE: LazyLock<Regex> =
                    LazyLock::new(|| Regex::new(r"\\u[0-9a-fA-F]{4}").unwrap());
                let escape_note = if UNICODE_ESCAPE.is_match(&old_normalized) {
                    EDIT_ESCAPE_NOTE
                } else {
                    ""
                };
                return Err(handler_failure(
                    EDIT_ERROR_OLD_STRING_NOT_FOUND,
                    format!(
                        "String to replace not found in file.\nString: {old_normalized}{escape_note}"
                    ),
                ));
            }
            EditMatchResult::Ambiguous {
                candidate_count, ..
            } => {
                return Err(handler_failure(
                    EDIT_ERROR_AMBIGUOUS_REPLACE,
                    create_ambiguous_edit_message(candidate_count, &old_normalized),
                ));
            }
        };
        let match_count = content.matches(actual_old.as_str()).count();
        if !replace_all && match_count > 1 {
            return Err(handler_failure(
                EDIT_ERROR_AMBIGUOUS_REPLACE,
                create_ambiguous_edit_message(match_count, &old_normalized),
            ));
        }
        let normalized_new = normalize_replacement_for_match(strategy, &requested_new);
        let actual_new = preserve_quote_style(&old_normalized, &actual_old, &normalized_new);
        let new_content = apply_edit_to_content(&content, &actual_old, &actual_new, replace_all);
        finalize_edit(
            EditOutputSpec {
                file_path,
                original_file: content.clone(),
                actual_old_string: actual_old,
                actual_new_string: actual_new,
                new_content,
                replace_all,
                match_strategy: Some(strategy.as_str()),
                match_candidate_count: Some(candidate_count),
            },
            context,
            &resolved,
            Some(snapshot.line_endings),
        )
    }
}

pub fn format_edit_model_content(output: &Value) -> String {
    let file_path = output
        .get("filePath")
        .and_then(Value::as_str)
        .unwrap_or("the file");
    let user_modified = output
        .get("userModified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let replace_all = output
        .get("replaceAll")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let modified_note = if user_modified {
        ".  The user modified your proposed changes before accepting them. "
    } else {
        ""
    };
    let freshness_suffix = if user_modified {
        ""
    } else {
        EDIT_FRESHNESS_SUFFIX
    };
    if replace_all {
        format!(
            "The file {file_path} has been updated{modified_note}. All occurrences were successfully replaced.{freshness_suffix}"
        )
    } else {
        format!(
            "The file {file_path} has been updated successfully{modified_note}.{freshness_suffix}"
        )
    }
}

fn validate_edit_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    let Some(object) = input.as_object() else {
        return Err(ToolHandlerFailure::new(1, "Edit input must be an object"));
    };
    for field in ["file_path", "old_string", "new_string"] {
        if object.get(field).and_then(Value::as_str).is_none() {
            return Err(ToolHandlerFailure::new(
                1,
                format!("`{field}` must be a string"),
            ));
        }
    }
    if let Some(value) = object.get("replace_all") {
        if !value.is_null() && parse_semantic_bool(value).is_none() {
            return Err(ToolHandlerFailure::new(
                1,
                "`replace_all` must be a boolean",
            ));
        }
    }
    Ok(())
}

pub fn create_edit_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "Edit",
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description(
        "Performs exact string replacement in a file.\n\n- You must Read the file in this conversation before editing, or the call will fail.\n- `old_string` must match the file exactly, including indentation, and be unique — the edit fails otherwise. Strip the Read line prefix (line number + tab) before matching.\n- `replace_all: true` replaces every occurrence instead.",
    )
    .timeout_ms(30_000)
    .max_output_bytes(1_000_000);
    let permission = ToolPermissionSpec {
        permission: "edit".to_string(),
        reason: "Edit modifies file content through the file-system adapter".to_string(),
        risk_level: RiskLevel::Medium,
        side_effect_scope: SideEffectScope::Workspace,
        needs_approval: true,
        pattern_sources: vec![ToolPermissionPatternSource::Path],
        always_allow_pattern_sources: vec![ToolPermissionPatternSource::Path],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let input_schema = json!({
        "type": "object",
        "properties": {
            "file_path": {"type": "string", "description": "The absolute path to the file to modify"},
            "old_string": {"type": "string", "description": "The text to replace"},
            "new_string": {"type": "string", "description": "The text to replace it with (must be different from old_string)"},
            "replace_all": {
                "anyOf": [{"type": "boolean"}, {"type": "number"}, {"type": "string"}],
                "description": "Replace all occurrences of old_string (default false)"
            }
        },
        "required": ["file_path", "old_string", "new_string"],
        "additionalProperties": false
    });
    let mut spec = ToolSpec::new(
        metadata,
        "edit",
        permission,
        Arc::new(EditHandler),
        input_schema,
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_edit_input(input)));
    spec.format_model_content = Some(Arc::new(format_edit_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::handlers::read::ReadHandler;
    use crate::tool::handlers::write::WriteHandler;
    use crate::tool::read_state::ReadFileStateMap;
    use std::sync::Mutex;

    fn context(dir: &Path) -> ToolContext {
        let mut ctx = ToolContext::new(dir, dir, "session-edit");
        ctx.read_file_state = Arc::new(Mutex::new(ReadFileStateMap::default()));
        ctx
    }

    async fn read_file(ctx: &ToolContext, path: &Path) {
        ReadHandler
            .handle(json!({"file_path": path.to_string_lossy()}), ctx)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn edit_requires_read_then_replaces_and_tracks_state() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = dir.path().join("code.txt");
        fs::write(&path, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();

        let unread = EditHandler
            .handle(
                json!({
                    "file_path": path.to_string_lossy(),
                    "old_string": "hi",
                    "new_string": "hello"
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        match unread {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, EDIT_ERROR_FILE_NOT_READ)
            }
            other => panic!("unexpected {other:?}"),
        }

        read_file(&ctx, &path).await;
        let result = EditHandler
            .handle(
                json!({
                    "file_path": path.to_string_lossy(),
                    "old_string": "\"hi\"",
                    "new_string": "\"hello\"",
                    "replace_all": "false"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result["matchStrategy"], "exact");
        assert_eq!(result["replaceAll"], false);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n    println!(\"hello\");\n}\n"
        );
        assert!(format_edit_model_content(&result).contains("updated successfully"));

        // Second edit without re-reading still works because Edit updated file state.
        let second = EditHandler
            .handle(
                json!({
                    "file_path": path.to_string_lossy(),
                    "old_string": "main",
                    "new_string": "entry"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(second["oldString"], "main");
    }

    #[tokio::test]
    async fn edit_error_codes_and_replace_all() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = dir.path().join("dup.txt");
        fs::write(&path, "a\na\n").unwrap();
        read_file(&ctx, &path).await;

        let same = EditHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "old_string": "x", "new_string": "x"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(same, ToolError::HandlerFailure(ref f) if f.error_code == EDIT_ERROR_NO_CHANGE)
        );

        let ambiguous = EditHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "old_string": "a", "new_string": "b"}),
                &ctx,
            )
            .await
            .unwrap_err();
        match ambiguous {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, EDIT_ERROR_AMBIGUOUS_REPLACE);
                assert!(failure.message.contains("Found 2 matches"));
            }
            other => panic!("unexpected {other:?}"),
        }

        let missing = EditHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "old_string": "zzz", "new_string": "b"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(missing, ToolError::HandlerFailure(ref f) if f.error_code == EDIT_ERROR_OLD_STRING_NOT_FOUND)
        );

        let all = EditHandler
            .handle(
                json!({
                    "file_path": path.to_string_lossy(),
                    "old_string": "a",
                    "new_string": "b",
                    "replace_all": true
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(all["replaceAll"], true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "b\nb\n");
        assert!(
            format_edit_model_content(&all).contains("All occurrences were successfully replaced.")
        );

        // Create new file via empty old_string.
        let new_path = dir.path().join("created.txt");
        let created = EditHandler
            .handle(
                json!({"file_path": new_path.to_string_lossy(), "old_string": "", "new_string": "fresh\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(created["oldString"], "");
        assert_eq!(fs::read_to_string(&new_path).unwrap(), "fresh\n");

        // Existing non-empty file with empty old_string fails.
        let exists = EditHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "old_string": "", "new_string": "x"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(exists, ToolError::HandlerFailure(ref f) if f.error_code == EDIT_ERROR_FILE_EXISTS_NO_OLD_STRING)
        );
    }

    #[tokio::test]
    async fn edit_multistrategy_quote_normalization_and_notebook_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = dir.path().join("smart.txt");
        fs::write(&path, "say \u{201C}hello\u{201D}\n").unwrap();
        read_file(&ctx, &path).await;
        let result = EditHandler
            .handle(
                json!({
                    "file_path": path.to_string_lossy(),
                    "old_string": "say \"hello\"",
                    "new_string": "say \"bye\""
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result["matchStrategy"], "quote_normalized");
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("bye"));

        let notebook = dir.path().join("nb.ipynb");
        fs::write(&notebook, "{}").unwrap();
        // Notebook rejection happens before the read-state check.
        let error = EditHandler
            .handle(
                json!({"file_path": notebook.to_string_lossy(), "old_string": "{}", "new_string": "[]"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, ToolError::HandlerFailure(ref f) if f.error_code == EDIT_ERROR_NOTEBOOK_FILE)
        );

        // Write-created empty file then edit through empty old_string.
        let empty = dir.path().join("empty.txt");
        fs::write(&empty, "").unwrap();
        read_file(&ctx, &empty).await;
        let filled = EditHandler
            .handle(
                json!({"file_path": empty.to_string_lossy(), "old_string": "", "new_string": "content\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(filled["newString"], "content\n");
        assert_eq!(fs::read_to_string(&empty).unwrap(), "content\n");

        // Write a new file through Write and ensure it exists (sanity cross-tool).
        let write_path = dir.path().join("written.txt");
        WriteHandler
            .handle(
                json!({"file_path": write_path.to_string_lossy(), "content": "w\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&write_path).unwrap(), "w\n");
    }
}
