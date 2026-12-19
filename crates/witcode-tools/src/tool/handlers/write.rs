//! Write tool handler (create or overwrite regular text files).

use std::fs;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{CoreError, ToolError};
use crate::paths::resolve_workspace_path;
use crate::tool::context::ToolContext;
use crate::tool::diff::create_structured_patch;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    DenyPriority, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
    ToolPermissionSpec,
};

use super::file_common::{
    apply_line_endings, handler_failure, path_to_string, read_existing_text,
    record_post_write_state, validate_read_state_for_write, write_text_file_checked,
};

const WRITE_NOT_READ_MESSAGE: &str =
    "File has not been read yet. Read it first before writing to it.";
const WRITE_STALE_MESSAGE: &str = "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it.";
const WRITE_STORAGE_SUFFIX: &str =
    " (file state is current in your context — no need to Read it back)";

pub const WRITE_ERROR_FILE_NOT_READ: i64 = 2;
pub const WRITE_ERROR_STALE_FILE: i64 = 3;
pub const WRITE_ERROR_IS_DIRECTORY: i64 = 17;
pub const WRITE_ERROR_NOT_REGULAR_FILE: i64 = 18;

pub struct WriteHandler;

#[async_trait]
impl ToolHandler for WriteHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Write input must be an object"));
        };
        let Some(file_path) = object.get("file_path").and_then(Value::as_str) else {
            return Err(handler_failure(1, "`file_path` must be a string"));
        };
        let Some(content) = object.get("content").and_then(Value::as_str) else {
            return Err(handler_failure(1, "`content` must be a string"));
        };
        let working_directory = path_to_string(&context.working_directory);
        let workspace_root = path_to_string(&context.workspace_root);
        let resolved =
            resolve_workspace_path(file_path, &working_directory, &workspace_root, "write")?;

        // Target type checks before reading.
        if let Ok(meta) = fs::metadata(&resolved) {
            if meta.is_dir() {
                return Err(handler_failure(
                    WRITE_ERROR_IS_DIRECTORY,
                    format!(
                        "{file_path} is a directory, not a file. To create a file inside it, include the file name in file_path."
                    ),
                ));
            }
            if !meta.is_file() {
                return Err(handler_failure(
                    WRITE_ERROR_NOT_REGULAR_FILE,
                    format!(
                        "{file_path} exists but is not a regular file (a device, FIFO or socket). Write only creates or overwrites regular files."
                    ),
                ));
            }
        }

        let existing = match read_existing_text(&resolved) {
            Ok(existing) => existing,
            Err(ToolError::Core(error)) if error.code.as_deref() == Some("is_directory") => {
                return Err(handler_failure(
                    WRITE_ERROR_IS_DIRECTORY,
                    format!(
                        "{file_path} is a directory, not a file. To create a file inside it, include the file name in file_path."
                    ),
                ))
            }
            Err(ToolError::Core(error)) if error.code.as_deref() == Some("not_file") => {
                return Err(handler_failure(
                    WRITE_ERROR_NOT_REGULAR_FILE,
                    format!(
                        "{file_path} exists but is not a regular file (a device, FIFO or socket). Write only creates or overwrites regular files."
                    ),
                ))
            }
            Err(ToolError::Core(error)) if error.code.as_deref() == Some("unsupported_encoding") => {
                return Err(ToolError::Core(
                    CoreError::tool_execution(
                        "File is not valid UTF-8 or a supported legacy encoding (GB2312, GBK, GB18030), or it is binary. Write never converts a file's encoding on its own, so nothing was written.",
                    )
                    .code("unsupported_encoding")
                    .recoverable(true),
                ))
            }
            Err(other) => return Err(other),
        };

        if let Some(snapshot) = &existing {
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
                WRITE_ERROR_FILE_NOT_READ,
                WRITE_ERROR_STALE_FILE,
                WRITE_NOT_READ_MESSAGE,
                WRITE_STALE_MESSAGE,
            ) {
                return Err(ToolError::HandlerFailure(failure));
            }
        }

        let content_to_write = content.to_string();
        let disk_content = match &existing {
            Some(snapshot) => apply_line_endings(&content_to_write, snapshot.line_endings),
            None => content_to_write.clone(),
        };
        let meta =
            write_text_file_checked(&resolved, &disk_content, &context.working_directory, true)?;
        let resolved_display = path_to_string(&resolved);
        {
            let mut state = context
                .read_file_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            record_post_write_state(
                &mut state,
                &resolved_display,
                file_path,
                &content_to_write,
                "Write",
                &meta,
            );
        }

        let is_update = existing
            .as_ref()
            .map(|snapshot| !snapshot.content.is_empty())
            .unwrap_or(false);
        let output = if is_update {
            let original = existing
                .as_ref()
                .map(|s| s.content.clone())
                .unwrap_or_default();
            let patch = create_structured_patch(&original, &content_to_write);
            json!({
                "type": "update",
                "filePath": file_path,
                "content": content_to_write,
                "structuredPatch": patch,
                "originalFile": original,
                "userModified": false
            })
        } else {
            json!({
                "type": "create",
                "filePath": file_path,
                "content": content_to_write,
                "structuredPatch": [],
                "originalFile": Value::Null,
                "userModified": false
            })
        };
        Ok(output)
    }
}

pub fn format_write_model_content(output: &Value) -> String {
    let Some(object) = output.as_object() else {
        return "The file has been written successfully.".to_string();
    };
    let file_path = object
        .get("filePath")
        .and_then(Value::as_str)
        .unwrap_or("the file");
    if object.get("type").and_then(Value::as_str) == Some("create") {
        format!("File created successfully at: {file_path}{WRITE_STORAGE_SUFFIX}")
    } else {
        format!("The file {file_path} has been updated successfully.{WRITE_STORAGE_SUFFIX}")
    }
}

pub fn create_write_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "Write",
        false,
        false,
        false,
        SideEffectScope::Workspace,
        RiskLevel::Medium,
        true,
    )
    .description(
        "Writes a file to the local filesystem, overwriting if one exists.\n\nWhen to use: creating a new file, or fully replacing one you've already Read. Overwriting an existing file you haven't Read will fail. For partial changes, use Edit instead.",
    )
    .timeout_ms(30_000)
    .max_output_bytes(1_000_000);
    let permission = ToolPermissionSpec {
        permission: "edit".to_string(),
        reason: "Write creates or overwrites files through the file-system adapter".to_string(),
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
            "file_path": {"type": "string", "description": "The absolute path to the file to write (must be absolute, not relative)"},
            "content": {"type": "string", "description": "The content to write to the file"}
        },
        "required": ["file_path", "content"],
        "additionalProperties": false
    });
    let mut spec = ToolSpec::new(
        metadata,
        "write",
        permission,
        Arc::new(WriteHandler),
        input_schema,
    );
    spec.format_model_content = Some(Arc::new(format_write_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::handlers::read::ReadHandler;
    use crate::tool::read_state::ReadFileStateMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn context(dir: &Path) -> ToolContext {
        let mut ctx = ToolContext::new(dir, dir, "session-write");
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
    async fn creates_new_file_and_updates_after_read() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = dir.path().join("new.txt");
        let created = WriteHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "content": "hello\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(created["type"], "create");
        assert_eq!(created["originalFile"], Value::Null);
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello\n");
        assert_eq!(
            format_write_model_content(&created),
            format!("File created successfully at: {} (file state is current in your context — no need to Read it back)", path.to_string_lossy())
        );

        // Overwrite without a known read state → FILE_NOT_READ.
        {
            let mut state = ctx
                .read_file_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.clear();
        }
        let error = WriteHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "content": "changed\n"}),
                &ctx,
            )
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, WRITE_ERROR_FILE_NOT_READ);
                assert_eq!(failure.message, WRITE_NOT_READ_MESSAGE);
            }
            other => panic!("unexpected error {other:?}"),
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello\n");

        // Read then overwrite succeeds with structured patch.
        read_file(&ctx, &path).await;
        let updated = WriteHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "content": "hello\nworld\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(updated["type"], "update");
        assert_eq!(updated["originalFile"], "hello\n");
        assert!(!updated["structuredPatch"].as_array().unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello\nworld\n");
        assert_eq!(
            format_write_model_content(&updated),
            format!("The file {} has been updated successfully. (file state is current in your context — no need to Read it back)", path.to_string_lossy())
        );

        // External modification makes the recorded state stale.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "hello\nworld\nexternal\n").unwrap();
        let stale = WriteHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "content": "x"}),
                &ctx,
            )
            .await
            .unwrap_err();
        match stale {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, WRITE_ERROR_STALE_FILE);
                assert_eq!(failure.message, WRITE_STALE_MESSAGE);
            }
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[tokio::test]
    async fn preserves_crlf_and_rejects_directories() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = dir.path().join("crlf.txt");
        fs::write(&path, "one\r\ntwo\r\n").unwrap();
        read_file(&ctx, &path).await;
        let result = WriteHandler
            .handle(
                json!({"file_path": path.to_string_lossy(), "content": "one\ntwo\nthree\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result["type"], "update");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "one\r\ntwo\r\nthree\r\n"
        );

        let dir_error = WriteHandler
            .handle(
                json!({"file_path": dir.path().to_string_lossy(), "content": "x"}),
                &ctx,
            )
            .await
            .unwrap_err();
        match dir_error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, WRITE_ERROR_IS_DIRECTORY);
            }
            other => panic!("unexpected error {other:?}"),
        }
    }
}
