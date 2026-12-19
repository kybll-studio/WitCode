//! Conversation rows (`rows.ts`): self-contained wire rows plus display fallback rows.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::model::{
    is_non_empty, is_sha256_hex, validate_conversation_quotes, AttachmentRef, BotGroupInputSource,
    ConversationInputSource, ConversationQuote, HighspeedMessageMeta, InputOrigin, ModelSelection,
    SubmissionMode, ValidationResult,
};

/// Optional `actions` flags: only keys set to `true` are emitted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RowActions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_fork: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_edit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_retry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_rewind_files: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_disposition: Option<EditDisposition>,
}

impl RowActions {
    pub fn validate(&self) -> ValidationResult {
        for (name, value) in [
            ("canFork", self.can_fork),
            ("canEdit", self.can_edit),
            ("canRetry", self.can_retry),
            ("canRewindFiles", self.can_rewind_files),
        ] {
            if value == Some(false) {
                return Err(format!("actions.{name} must be literal true when present"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditDisposition {
    Rewind,
    Fork,
}

/// Fields shared by every row (`rowBaseFields`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowBase {
    pub row_id: i64,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<VisibleLiteral>,
    pub created_at: i64,
    pub created_at_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<RowActions>,
}

impl RowBase {
    pub fn validate(&self) -> ValidationResult {
        if let Some(entity_id) = &self.entity_id {
            if entity_id.is_empty() {
                return Err("entityId must be non-empty".to_string());
            }
        }
        if let Some(product_turn_id) = &self.product_turn_id {
            if product_turn_id.is_empty() {
                return Err("productTurnId must be non-empty".to_string());
            }
        }
        if let Some(actions) = &self.actions {
            actions.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VisibleLiteral {
    Visible,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnWorkSegment {
    pub segment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_entity_id: Option<String>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChangesSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discontinuous: Option<bool>,
    pub additions: f64,
    pub deletions: f64,
    pub files: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<FileChangesState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileChangesState {
    Active,
    Reverted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnHeaderOrigin {
    UserInput,
    BackgroundResult,
    GoalContinuation,
    EditRerun,
    WorkflowLaunch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionKind {
    Agent,
    ControlOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnHeaderState {
    Running,
    CompletedSuccess,
    CompletedInterrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnHeaderRow {
    #[serde(flatten)]
    pub base: RowBase,
    pub origin: TurnHeaderOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_kind: Option<ExecutionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_round_count: Option<i64>,
    pub state: TurnHeaderState,
    /// Terminal result kind reported by the runtime (`success`, `cancelled`,
    /// `error_max_turns`, `error_max_budget`, `error_max_tool_calls`,
    /// `error_during_execution`, ...). Optional for older snapshots; `state`
    /// stays the coarse status while this explains *why* a turn ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_type: Option<String>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_segments: Option<Vec<TurnWorkSegment>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_meta: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_launch: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_changes: Option<FileChangesSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UserInputKind {
    SendText,
    SendGoalCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UserInputOrigin {
    RealUser,
    BackgroundResult,
    GoalContinuation,
    Mailbox,
    Synthetic,
    WorkflowLaunch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputRow {
    #[serde(flatten)]
    pub base: RowBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_kind: Option<UserInputKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<InputOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_group_source: Option<BotGroupInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_quotes: Option<Vec<ConversationQuote>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epilogue_start: Option<i64>,
    pub origin: UserInputOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_meta: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_launch: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guided: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_source_command_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed: Option<HighspeedMessageMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<AttachmentRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ConversationInputSource>,
}

impl UserInputRow {
    pub fn validate(&self) -> ValidationResult {
        self.base.validate()?;
        if self.guided == Some(false) {
            return Err("guided must be literal true when present".to_string());
        }
        if let Some(quotes) = &self.conversation_quotes {
            validate_conversation_quotes(quotes)?;
        }
        if let Some(source) = &self.source {
            source.validate()?;
        }
        if let Some(bot) = &self.bot_group_source {
            bot.validate()?;
        }
        if let Some(meta) = &self.highspeed {
            meta.validate()?;
        }
        if let Some(attachments) = &self.attachments {
            for attachment in attachments {
                attachment.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssistantTextState {
    Streaming,
    Complete,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Feedback {
    Like,
    Dislike,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantTextRow {
    #[serde(flatten)]
    pub base: RowBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_response_id: Option<String>,
    pub text: String,
    pub state: AssistantTextState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<Feedback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningState {
    Streaming,
    Complete,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningRow {
    #[serde(flatten)]
    pub base: RowBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_response_id: Option<String>,
    pub text: String,
    pub state: ReasoningState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolCallStatus {
    InputStreaming,
    PendingApproval,
    Running,
    Success,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CuaAppIdentity {
    pub pid: i64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutput {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<ToolOutputTruncated>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutputTruncated {
    pub total_bytes: f64,
    #[serde(rename = "ref")]
    pub reference: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub updated_at: i64,
}

impl ToolProgress {
    pub fn validate(&self) -> ValidationResult {
        if let Some(fraction) = self.fraction {
            if !(0.0..=1.0).contains(&fraction) {
                return Err("progress.fraction must be within [0, 1]".to_string());
            }
        }
        if let Some(message) = &self.message {
            if message.chars().count() > 200 {
                return Err("progress.message must be <= 200 chars".to_string());
            }
        }
        Ok(())
    }
}

/// `executionOutputPreviewSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecutionOutputPreview {
    pub text: String,
    pub full_text: String,
    pub total_lines: i64,
    pub total_bytes: i64,
    pub lines_estimated: bool,
}

impl ExecutionOutputPreview {
    pub fn validate(&self) -> ValidationResult {
        const MAX: usize = 4096;
        if self.text.chars().count() > MAX || self.full_text.chars().count() > MAX {
            return Err("outputPreview exceeds 4096 chars".to_string());
        }
        if self.total_lines < 0 || self.total_bytes < 0 {
            return Err("outputPreview counters must be non-negative".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolCallError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallRow {
    #[serde(flatten)]
    pub base: RowBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_response_id: Option<String>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub status: ToolCallStatus,
    pub input_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cua_app: Option<CuaAppIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<ToolOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolCallError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<ToolProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<ExecutionOutputPreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_interaction_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backgrounded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
}

impl ToolCallRow {
    pub fn validate(&self) -> ValidationResult {
        self.base.validate()?;
        if self.backgrounded == Some(false) {
            return Err("backgrounded must be literal true when present".to_string());
        }
        if let Some(cua_app) = &self.cua_app {
            if cua_app.pid <= 0 {
                return Err("cuaApp.pid must be positive".to_string());
            }
            if !is_non_empty(&cua_app.name) || cua_app.name.chars().count() > 256 {
                return Err("cuaApp.name must be 1..=256 chars".to_string());
            }
            if let Some(bundle) = &cua_app.bundle_id {
                if !is_non_empty(bundle) || bundle.chars().count() > 512 {
                    return Err("cuaApp.bundleId must be 1..=512 chars".to_string());
                }
            }
        }
        if let Some(progress) = &self.progress {
            progress.validate()?;
        }
        if let Some(preview) = &self.output_preview {
            preview.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConversationArtifactType {
    Pdf,
    Pptx,
    Docx,
    Xlsx,
    Image,
    Html,
    Md,
    Text,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactRow {
    #[serde(flatten)]
    pub base: RowBase,
    pub artifact_version_id: String,
    pub logical_artifact_key: String,
    pub display_name: String,
    pub artifact_type: ConversationArtifactType,
    pub mime_type: String,
    pub size_bytes: i64,
    pub sha256: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub state: ArtifactState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactState {
    Current,
}

impl ArtifactRow {
    pub fn validate(&self) -> ValidationResult {
        self.base.validate()?;
        for (name, value) in [
            ("artifactVersionId", &self.artifact_version_id),
            ("logicalArtifactKey", &self.logical_artifact_key),
            ("displayName", &self.display_name),
            ("mimeType", &self.mime_type),
            ("ref", &self.reference),
        ] {
            if !is_non_empty(value) {
                return Err(format!("{name} must be non-empty"));
            }
        }
        if self.size_bytes < 0 {
            return Err("sizeBytes must be non-negative".to_string());
        }
        if !is_sha256_hex(&self.sha256) {
            return Err("sha256 must be 64 lowercase hex chars".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStatus {
    Running,
    Success,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentRow {
    #[serde(flatten)]
    pub base: RowBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub subagent_type: String,
    pub status: SubagentStatus,
    pub summary_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backgrounded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
}

impl SubagentRow {
    pub fn validate(&self) -> ValidationResult {
        self.base.validate()?;
        if self.backgrounded == Some(false) {
            return Err("backgrounded must be literal true when present".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEventName {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookRunState {
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookOutcome {
    Success,
    Blocked,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HookExecutionProjection {
    pub hook_run_id: String,
    pub hook_index: i64,
    pub did_execute: bool,
    pub state: HookRunState,
    #[serde(rename = "outcome", default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<HookOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<String>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    pub display_name: String,
    pub source_kind: HookSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookSourceKind {
    User,
    Plugin,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HookInvocationLane {
    AssistantWork,
    ToolBefore,
    ToolAfter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookInvocationRow {
    #[serde(flatten)]
    pub base: RowBase,
    pub hook_invocation_id: String,
    pub hook_event_name: HookEventName,
    pub hook_count: i64,
    pub state: HookRunState,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    pub lane: HookInvocationLane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_tool_call_id: Option<String>,
    pub executions: Vec<HookExecutionProjection>,
}

impl HookInvocationRow {
    pub fn validate(&self) -> ValidationResult {
        self.base.validate()?;
        if self.hook_invocation_id.is_empty() {
            return Err("hookInvocationId must be non-empty".to_string());
        }
        if self.hook_count <= 0 {
            return Err("hookCount must be positive".to_string());
        }
        for execution in &self.executions {
            if execution.hook_run_id.is_empty() || execution.hook_index < 0 {
                return Err("invalid hook execution projection".to_string());
            }
            if !is_non_empty(&execution.display_name) {
                return Err("execution.displayName must be non-empty".to_string());
            }
            if let Some(reason) = &execution.block_reason {
                if !is_non_empty(reason) {
                    return Err("execution.blockReason must be non-empty".to_string());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TimelineMarkerLane {
    AssistantWork,
    TurnTailBoundary,
    LightBoundary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum TimelineMarkerPayload {
    #[serde(rename = "compact")]
    Compact {
        origin: CompactOrigin,
        status: CompactMarkerStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary_ref: Option<String>,
    },
    #[serde(rename = "forkNotice")]
    ForkNotice {
        parent_session_id: String,
        parent_row_id: f64,
    },
    #[serde(rename = "forkCreated")]
    ForkCreated {
        child_session_id: String,
        at_row_id: f64,
    },
    #[serde(rename = "modelChange")]
    ModelChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_model: Option<String>,
        to_provider: String,
        to_model: String,
        to_thought: String,
    },
    #[serde(rename = "worktreeCreated")]
    WorktreeCreated {
        path: String,
        sha: String,
        #[serde(rename = "ref")]
        reference: Option<String>,
        output: String,
    },
    #[serde(rename = "goalSet")]
    GoalSet {
        objective: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_objective: Option<String>,
    },
    #[serde(rename = "goalVerify")]
    GoalVerify {
        iteration: f64,
        outcome: GoalVerifyOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    #[serde(rename = "retryNotice")]
    RetryNotice { attempt: f64, reason_code: String },
    #[serde(rename = "checkpointRestored")]
    CheckpointRestored { checkpoint_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactOrigin {
    Manual,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactMarkerStatus {
    Running,
    Success,
    Failed,
    Noop,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalVerifyOutcome {
    Running,
    Pass,
    NotSatisfied,
    Failed,
}

impl TimelineMarkerPayload {
    pub fn validate(&self) -> ValidationResult {
        if let TimelineMarkerPayload::ModelChange {
            from_provider,
            from_model,
            ..
        } = self
        {
            if from_provider.is_some() != from_model.is_some() {
                return Err("modelChange fromProvider/fromModel must appear together".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineMarkerRow {
    #[serde(flatten)]
    pub base: RowBase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<TimelineMarkerLane>,
    pub marker: TimelineMarkerPayload,
}

/// The nine wire row kinds (`conversationRowSchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
#[allow(clippy::large_enum_variant)]
pub enum ConversationRow {
    #[serde(rename = "turnHeader")]
    TurnHeader(TurnHeaderRow),
    #[serde(rename = "userInput")]
    UserInput(UserInputRow),
    #[serde(rename = "assistantText")]
    AssistantText(AssistantTextRow),
    #[serde(rename = "reasoning")]
    Reasoning(ReasoningRow),
    #[serde(rename = "toolCall")]
    ToolCall(ToolCallRow),
    #[serde(rename = "artifact")]
    Artifact(ArtifactRow),
    #[serde(rename = "subagent")]
    Subagent(SubagentRow),
    #[serde(rename = "hookInvocation")]
    HookInvocation(HookInvocationRow),
    #[serde(rename = "timelineMarker")]
    TimelineMarker(TimelineMarkerRow),
}

impl ConversationRow {
    pub fn row_id(&self) -> i64 {
        match self {
            ConversationRow::TurnHeader(row) => row.base.row_id,
            ConversationRow::UserInput(row) => row.base.row_id,
            ConversationRow::AssistantText(row) => row.base.row_id,
            ConversationRow::Reasoning(row) => row.base.row_id,
            ConversationRow::ToolCall(row) => row.base.row_id,
            ConversationRow::Artifact(row) => row.base.row_id,
            ConversationRow::Subagent(row) => row.base.row_id,
            ConversationRow::HookInvocation(row) => row.base.row_id,
            ConversationRow::TimelineMarker(row) => row.base.row_id,
        }
    }

    pub fn turn_id(&self) -> &str {
        match self {
            ConversationRow::TurnHeader(row) => &row.base.turn_id,
            ConversationRow::UserInput(row) => &row.base.turn_id,
            ConversationRow::AssistantText(row) => &row.base.turn_id,
            ConversationRow::Reasoning(row) => &row.base.turn_id,
            ConversationRow::ToolCall(row) => &row.base.turn_id,
            ConversationRow::Artifact(row) => &row.base.turn_id,
            ConversationRow::Subagent(row) => &row.base.turn_id,
            ConversationRow::HookInvocation(row) => &row.base.turn_id,
            ConversationRow::TimelineMarker(row) => &row.base.turn_id,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            ConversationRow::TurnHeader(_) => "turnHeader",
            ConversationRow::UserInput(_) => "userInput",
            ConversationRow::AssistantText(_) => "assistantText",
            ConversationRow::Reasoning(_) => "reasoning",
            ConversationRow::ToolCall(_) => "toolCall",
            ConversationRow::Artifact(_) => "artifact",
            ConversationRow::Subagent(_) => "subagent",
            ConversationRow::HookInvocation(_) => "hookInvocation",
            ConversationRow::TimelineMarker(_) => "timelineMarker",
        }
    }

    pub fn validate(&self) -> ValidationResult {
        match self {
            ConversationRow::TurnHeader(row) => {
                row.base.validate()?;
                Ok(())
            }
            ConversationRow::UserInput(row) => row.validate(),
            ConversationRow::AssistantText(row) => {
                row.base.validate()?;
                if let Some(id) = &row.assistant_response_id {
                    if id.is_empty() {
                        return Err("assistantResponseId must be non-empty".to_string());
                    }
                }
                Ok(())
            }
            ConversationRow::Reasoning(row) => {
                row.base.validate()?;
                if let Some(id) = &row.assistant_response_id {
                    if id.is_empty() {
                        return Err("assistantResponseId must be non-empty".to_string());
                    }
                }
                Ok(())
            }
            ConversationRow::ToolCall(row) => row.validate(),
            ConversationRow::Artifact(row) => row.validate(),
            ConversationRow::Subagent(row) => row.validate(),
            ConversationRow::HookInvocation(row) => row.validate(),
            ConversationRow::TimelineMarker(row) => {
                row.base.validate()?;
                row.marker.validate()
            }
        }
    }
}

/// Client-synthesized placeholder row (`unreadableRowSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnreadableConversationRow {
    pub kind: UnreadableKind,
    pub row_id: i64,
    pub turn_id: String,
    pub created_at: i64,
    pub created_at_seq: i64,
    pub source_kind: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnreadableKind {
    Unreadable,
}

/// Row held by consumers; adds `unreadable` placeholder to the wire union.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum ConversationRowOrUnreadable {
    Wire(ConversationRow),
    Unreadable(UnreadableConversationRow),
}

impl Serialize for ConversationRowOrUnreadable {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ConversationRowOrUnreadable::Wire(row) => row.serialize(serializer),
            ConversationRowOrUnreadable::Unreadable(row) => row.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ConversationRowOrUnreadable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        parse_display_row(value).map_err(serde::de::Error::custom)
    }
}

/// Parses a display row: strict wire row first, then `unreadable` placeholder per closed rule 13.
pub fn parse_display_row(value: Value) -> Result<ConversationRowOrUnreadable, String> {
    match serde_json::from_value::<ConversationRow>(value.clone()) {
        Ok(row) => Ok(ConversationRowOrUnreadable::Wire(row)),
        Err(wire_error) => {
            let Some(object) = value.as_object() else {
                return Err(format!("invalid conversation row: {wire_error}"));
            };
            let kind = object.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "unreadable" {
                let row = serde_json::from_value::<UnreadableConversationRow>(value)
                    .map_err(|error| format!("invalid unreadable row: {error}"))?;
                return Ok(ConversationRowOrUnreadable::Unreadable(row));
            }
            let row_id = object.get("rowId").and_then(Value::as_i64);
            let turn_id = object.get("turnId").and_then(Value::as_str);
            let created_at = object.get("createdAt").and_then(Value::as_i64);
            let created_at_seq = object.get("createdAtSeq").and_then(Value::as_i64);
            match (row_id, turn_id, created_at, created_at_seq) {
                (Some(row_id), Some(turn_id), Some(created_at), Some(created_at_seq)) => Ok(
                    ConversationRowOrUnreadable::Unreadable(UnreadableConversationRow {
                        kind: UnreadableKind::Unreadable,
                        row_id,
                        turn_id: turn_id.to_string(),
                        created_at,
                        created_at_seq,
                        source_kind: kind.to_string(),
                    }),
                ),
                _ => Err(format!("invalid conversation row: {wire_error}")),
            }
        }
    }
}

pub fn row_base(row_id: i64, turn_id: &str, created_at: i64, created_at_seq: i64) -> RowBase {
    RowBase {
        row_id,
        turn_id: turn_id.to_string(),
        entity_id: None,
        product_turn_id: None,
        visibility: None,
        created_at,
        created_at_seq,
        actions: None,
    }
}

/// `isWireConversationRow`.
pub fn is_wire_row(row: &ConversationRowOrUnreadable) -> bool {
    matches!(row, ConversationRowOrUnreadable::Wire(_))
}
