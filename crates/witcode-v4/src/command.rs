//! V4 command envelope, all 39 command payload schemas, ACK/results and command query types
//! (`command.ts`, `workflow-run-settings-command.ts`, `workspace-hook-review.ts`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants::{
    BACKGROUND_WORK_CANCEL_REJECTED_FAULT_PREFIX, COMMAND_QUERY_UNAVAILABLE_REASON,
    PERMISSION_GRANT_COMMITTED_GUARDED, PERMISSION_GRANT_COMMITTED_YOLO,
    WORKFLOW_RUN_SETTINGS_REJECTED_FAULT_PREFIX,
};
use crate::model::{
    is_non_empty, is_sha256_hex, require_keys, validate_conversation_quotes,
    validate_gen_ui_context, validate_unique_non_empty, AutomationBotDeliveryTarget,
    BotGroupInputSource, ConversationInputSource, ConversationQuote, ConversationRowTarget,
    CreateSessionRequestedConfig, GenUiContextEntry, HighspeedMessageMeta, InputOrigin,
    LocalTtftClock, LocalTtftContext, ModelExecution, ModelSelection,
    RequestWorkspaceHookReviewTarget, SharedContextRef, SubmissionMode, ValidationResult,
    WorkspaceHookReviewCommandTarget, WorkspaceHookReviewDecision, WorkspaceHookTrustRevokeTarget,
    WorkspaceRef,
};

// ── CommandType (39 commands) ──

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandType {
    CreateSession,
    CreateSelectionSideSession,
    SendText,
    SendGoalCommand,
    Stop,
    StopSubagent,
    Compact,
    ForkAssistant,
    ApplyFileRewind,
    EditUserQuery,
    RetryTurn,
    SetAssistantFeedback,
    SetHighspeedMetrics,
    SendQueuedNow,
    LockQueueItemEdit,
    ReleaseQueueItemEdit,
    EditQueueItem,
    ApplyQueueItemsConfig,
    ReorderQueueItem,
    DeleteQueueItem,
    SetAutoDrain,
    ResolveInteraction,
    RespondWorkspaceHookReview,
    ToggleWorkspaceHookReviewItem,
    RevokeWorkspaceHookTrust,
    RequestWorkspaceHookReview,
    SnoozeInteractionAutoResolution,
    SwitchModelConfig,
    SwitchCollaborationMode,
    SetFollowupMode,
    PauseGoal,
    ResumeGoal,
    CancelBackgroundWork,
    ResumeWorkflowRun,
    StartSavedWorkflow,
    AmendWorkflowRunSettings,
    RenameSession,
    DeleteSession,
    DiscardSharedContext,
}

impl CommandType {
    pub const ALL: [CommandType; 39] = [
        CommandType::CreateSession,
        CommandType::CreateSelectionSideSession,
        CommandType::SendText,
        CommandType::SendGoalCommand,
        CommandType::Stop,
        CommandType::StopSubagent,
        CommandType::Compact,
        CommandType::ForkAssistant,
        CommandType::ApplyFileRewind,
        CommandType::EditUserQuery,
        CommandType::RetryTurn,
        CommandType::SetAssistantFeedback,
        CommandType::SetHighspeedMetrics,
        CommandType::SendQueuedNow,
        CommandType::LockQueueItemEdit,
        CommandType::ReleaseQueueItemEdit,
        CommandType::EditQueueItem,
        CommandType::ApplyQueueItemsConfig,
        CommandType::ReorderQueueItem,
        CommandType::DeleteQueueItem,
        CommandType::SetAutoDrain,
        CommandType::ResolveInteraction,
        CommandType::RespondWorkspaceHookReview,
        CommandType::ToggleWorkspaceHookReviewItem,
        CommandType::RevokeWorkspaceHookTrust,
        CommandType::RequestWorkspaceHookReview,
        CommandType::SnoozeInteractionAutoResolution,
        CommandType::SwitchModelConfig,
        CommandType::SwitchCollaborationMode,
        CommandType::SetFollowupMode,
        CommandType::PauseGoal,
        CommandType::ResumeGoal,
        CommandType::CancelBackgroundWork,
        CommandType::ResumeWorkflowRun,
        CommandType::StartSavedWorkflow,
        CommandType::AmendWorkflowRunSettings,
        CommandType::RenameSession,
        CommandType::DeleteSession,
        CommandType::DiscardSharedContext,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CommandType::CreateSession => "createSession",
            CommandType::CreateSelectionSideSession => "createSelectionSideSession",
            CommandType::SendText => "sendText",
            CommandType::SendGoalCommand => "sendGoalCommand",
            CommandType::Stop => "stop",
            CommandType::StopSubagent => "stopSubagent",
            CommandType::Compact => "compact",
            CommandType::ForkAssistant => "forkAssistant",
            CommandType::ApplyFileRewind => "applyFileRewind",
            CommandType::EditUserQuery => "editUserQuery",
            CommandType::RetryTurn => "retryTurn",
            CommandType::SetAssistantFeedback => "setAssistantFeedback",
            CommandType::SetHighspeedMetrics => "setHighspeedMetrics",
            CommandType::SendQueuedNow => "sendQueuedNow",
            CommandType::LockQueueItemEdit => "lockQueueItemEdit",
            CommandType::ReleaseQueueItemEdit => "releaseQueueItemEdit",
            CommandType::EditQueueItem => "editQueueItem",
            CommandType::ApplyQueueItemsConfig => "applyQueueItemsConfig",
            CommandType::ReorderQueueItem => "reorderQueueItem",
            CommandType::DeleteQueueItem => "deleteQueueItem",
            CommandType::SetAutoDrain => "setAutoDrain",
            CommandType::ResolveInteraction => "resolveInteraction",
            CommandType::RespondWorkspaceHookReview => "respondWorkspaceHookReview",
            CommandType::ToggleWorkspaceHookReviewItem => "toggleWorkspaceHookReviewItem",
            CommandType::RevokeWorkspaceHookTrust => "revokeWorkspaceHookTrust",
            CommandType::RequestWorkspaceHookReview => "requestWorkspaceHookReview",
            CommandType::SnoozeInteractionAutoResolution => "snoozeInteractionAutoResolution",
            CommandType::SwitchModelConfig => "switchModelConfig",
            CommandType::SwitchCollaborationMode => "switchCollaborationMode",
            CommandType::SetFollowupMode => "setFollowupMode",
            CommandType::PauseGoal => "pauseGoal",
            CommandType::ResumeGoal => "resumeGoal",
            CommandType::CancelBackgroundWork => "cancelBackgroundWork",
            CommandType::ResumeWorkflowRun => "resumeWorkflowRun",
            CommandType::StartSavedWorkflow => "startSavedWorkflow",
            CommandType::AmendWorkflowRunSettings => "amendWorkflowRunSettings",
            CommandType::RenameSession => "renameSession",
            CommandType::DeleteSession => "deleteSession",
            CommandType::DiscardSharedContext => "discardSharedContext",
        }
    }

    pub fn requires_base_revision(self) -> bool {
        matches!(
            self,
            CommandType::ApplyFileRewind
                | CommandType::ForkAssistant
                | CommandType::EditUserQuery
                | CommandType::RetryTurn
                | CommandType::SetAssistantFeedback
                | CommandType::SendQueuedNow
                | CommandType::ReorderQueueItem
                | CommandType::DeleteQueueItem
                | CommandType::SetAutoDrain
                | CommandType::SwitchModelConfig
                | CommandType::SwitchCollaborationMode
                | CommandType::SetFollowupMode
                | CommandType::PauseGoal
                | CommandType::ResumeGoal
        )
    }

    pub fn targets_row(self) -> bool {
        matches!(
            self,
            CommandType::ApplyFileRewind
                | CommandType::ForkAssistant
                | CommandType::EditUserQuery
                | CommandType::RetryTurn
                | CommandType::SetAssistantFeedback
                | CommandType::SetHighspeedMetrics
        )
    }
}

pub fn commands_requiring_base_revision() -> Vec<CommandType> {
    CommandType::ALL
        .into_iter()
        .filter(|command| command.requires_base_revision())
        .collect()
}

pub fn row_targeting_commands() -> Vec<CommandType> {
    CommandType::ALL
        .into_iter()
        .filter(|command| command.targets_row())
        .collect()
}

// ── shared payload sub-schemas ──

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EmptyPayload {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeCreationRecord {
    pub path: String,
    pub sha: String,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    pub output: String,
}

impl WorktreeCreationRecord {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.path) || !is_non_empty(&self.sha) {
            return Err("worktreeCreation.path/sha must be non-empty".to_string());
        }
        if let Some(reference) = &self.reference {
            if reference.is_empty() {
                return Err("worktreeCreation.ref must be non-empty or null".to_string());
            }
        }
        if self.output.len() > 64 * 1024 {
            return Err("worktreeCreation.output must be <= 64KiB".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForkTargetCwd {
    pub cwd: String,
    pub child_session_id: String,
    pub worktree_creation: WorktreeCreationRecord,
}

impl ForkTargetCwd {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.cwd) || !is_non_empty(&self.child_session_id) {
            return Err("targetCwd.cwd/childSessionId must be non-empty".to_string());
        }
        self.worktree_creation.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionFirstInput {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<crate::model::AttachmentRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ConversationInputSource>,
}

impl CreateSessionFirstInput {
    pub fn validate(&self) -> ValidationResult {
        if let Some(attachments) = &self.attachments {
            for attachment in attachments {
                attachment.validate()?;
            }
        }
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        if let Some(source) = &self.source {
            source.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_directories: Option<Vec<String>>,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_creation: Option<WorktreeCreationRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_scope: Option<SessionPermissionScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_input: Option<CreateSessionFirstInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<CreateSessionRequestedConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_peak_tool_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_workflow_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_workflow_mode: Option<DynamicWorkflowMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionPermissionScope {
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DynamicWorkflowMode {
    Disabled,
    OnDemand,
    AlwaysOn,
}

impl CreateSessionPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(session_id) = &self.session_id {
            if session_id.is_empty() {
                return Err("sessionId must be non-empty".to_string());
            }
        }
        if let Some(dirs) = &self.additional_directories {
            if dirs.len() > 256 || dirs.iter().any(|dir| dir.is_empty()) {
                return Err("additionalDirectories must be <= 256 non-empty strings".to_string());
            }
        }
        if let Some(cwd) = &self.cwd {
            if !is_non_empty(cwd) {
                return Err("cwd must be a non-empty string".to_string());
            }
        }
        if let Some(record) = &self.worktree_creation {
            record.validate()?;
        }
        if let Some(first_input) = &self.first_input {
            first_input.validate()?;
        }
        if let Some(config) = &self.config {
            if let Some(selection) = &config.model_selection {
                selection.validate()?;
            }
            if let Some(mode) = &config.mode {
                let _ = mode;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSelectionSideSessionPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_input: Option<CreateSelectionSideFirstInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSelectionSideFirstInput {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
}

impl CreateSelectionSideSessionPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(first) = &self.first_input {
            if !is_non_empty(&first.text) {
                return Err("firstInput.text must be a non-empty string".to_string());
            }
            if let Some(selection) = &first.model_selection {
                selection.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RequestedDelivery {
    StartNow,
    Queue,
    Guide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HeldQueueDisposition {
    ClearQueueAndSend,
    KeepQueueAndSend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OffPeakRunType {
    Init,
    Resume,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendTextPayload {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<crate::model::AttachmentRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_delivery: Option<RequestedDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ui_context: Option<Vec<GenUiContextEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_ambient_context: Option<Value>,
    #[serde(
        rename = "context_refs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub context_refs: Option<Vec<SharedContextRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ConversationInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_queue_disposition: Option<HeldQueueDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_held_queue_item_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection_basis: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_execution: Option<ModelExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed_meta: Option<HighspeedMessageMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_peak_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_peak_run_type: Option<OffPeakRunType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_delivery_target: Option<AutomationBotDeliveryTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<InputOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_group_source: Option<BotGroupInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_quotes: Option<Vec<ConversationQuote>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_disallowlist: Option<Vec<String>>,
}

impl SendTextPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(attachments) = &self.attachments {
            for attachment in attachments {
                attachment.validate()?;
            }
        }
        if let Some(refs) = &self.context_refs {
            if refs.len() > 1 {
                return Err("context_refs max 1".to_string());
            }
            for item in refs {
                item.validate()?;
            }
        }
        if let Some(gen_ui) = &self.gen_ui_context {
            validate_gen_ui_context(gen_ui)?;
        }
        if let Some(source) = &self.source {
            source.validate()?;
        }
        if let Some(ids) = &self.expected_held_queue_item_ids {
            if ids.iter().any(|id| id.is_empty()) {
                return Err("expectedHeldQueueItemIds must be non-empty strings".to_string());
            }
        }
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        if let Some(selection) = &self.model_selection_basis {
            selection.validate()?;
        }
        if let Some(execution) = &self.model_execution {
            execution.validate()?;
            if self.model_selection.is_none() {
                return Err("modelExecution requires modelSelection".to_string());
            }
        }
        if let Some(meta) = &self.highspeed_meta {
            meta.validate()?;
        }
        for (name, value) in [
            ("automationId", self.automation_id.as_ref()),
            ("offPeakTaskId", self.off_peak_task_id.as_ref()),
            ("toolDisallowlist", None),
        ] {
            if let Some(value) = value {
                if value.is_empty() {
                    return Err(format!("{name} must be non-empty"));
                }
            }
        }
        if let Some(target) = &self.bot_delivery_target {
            target.validate()?;
        }
        if let Some(bot) = &self.bot_group_source {
            bot.validate()?;
        }
        if let Some(quotes) = &self.conversation_quotes {
            validate_conversation_quotes(quotes)?;
        }
        if let Some(list) = &self.tool_disallowlist {
            if list.iter().any(|id| id.is_empty()) {
                return Err("toolDisallowlist must be non-empty strings".to_string());
            }
        }
        if self.automation_id.is_some() && self.off_peak_task_id.is_some() {
            return Err("automationId and offPeakTaskId are mutually exclusive".to_string());
        }
        if self.off_peak_run_type.is_some() && self.off_peak_task_id.is_none() {
            return Err("offPeakRunType requires offPeakTaskId".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendGoalCommandPayload {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_queue_disposition: Option<HeldQueueDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_held_queue_item_ids: Option<Vec<String>>,
}

impl SendGoalCommandPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        if let Some(ids) = &self.expected_held_queue_item_ids {
            if ids.iter().any(|id| id.is_empty()) {
                return Err("expectedHeldQueueItemIds must be non-empty strings".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_foreground_execution_id: Option<String>,
}

impl StopPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(id) = &self.expected_foreground_execution_id {
            if id.is_empty() {
                return Err("expectedForegroundExecutionId must be non-empty".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopSubagentPayload {
    pub task_id: String,
    pub execution_id: String,
}

impl StopSubagentPayload {
    pub fn validate(&self) -> ValidationResult {
        if self.task_id.is_empty() || self.execution_id.is_empty() {
            return Err("taskId/executionId must be non-empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
}

impl CompactPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkAssistantPayload {
    pub target: ConversationRowTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cwd: Option<ForkTargetCwd>,
}

impl ForkAssistantPayload {
    pub fn validate(&self) -> ValidationResult {
        self.target.validate()?;
        if let Some(target) = &self.target_cwd {
            target.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyFileRewindPayload {
    pub target: ConversationRowTarget,
}

impl ApplyFileRewindPayload {
    pub fn validate(&self) -> ValidationResult {
        self.target.validate()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReplacementInputKind {
    SendText,
    SendGoalCommand,
    Compact,
    ResumeGoal,
    CreateSelectionSideSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditWorkspaceMode {
    Preserve,
    Rewind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditUserQueryPayload {
    pub target: ConversationRowTarget,
    pub new_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_kind: Option<ReplacementInputKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_attachment_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ui_context: Option<Vec<GenUiContextEntry>>,
    #[serde(
        rename = "context_refs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub context_refs: Option<Vec<SharedContextRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ConversationInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_quotes: Option<Vec<ConversationQuote>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<crate::model::AttachmentRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_execution: Option<ModelExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed_meta: Option<HighspeedMessageMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<EditWorkspaceMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
}

impl EditUserQueryPayload {
    pub fn validate(&self) -> ValidationResult {
        self.target.validate()?;
        if let Some(gen_ui) = &self.gen_ui_context {
            validate_gen_ui_context(gen_ui)?;
        }
        if let Some(refs) = &self.context_refs {
            if refs.len() > 1 {
                return Err("context_refs max 1".to_string());
            }
            for item in refs {
                item.validate()?;
            }
        }
        if let Some(source) = &self.source {
            source.validate()?;
        }
        if let Some(quotes) = &self.conversation_quotes {
            validate_conversation_quotes(quotes)?;
        }
        if let Some(attachments) = &self.attachments {
            for attachment in attachments {
                attachment.validate()?;
            }
        }
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        if let Some(execution) = &self.model_execution {
            execution.validate()?;
            if self.model_selection.is_none() {
                return Err("modelExecution requires modelSelection".to_string());
            }
        }
        if let Some(meta) = &self.highspeed_meta {
            meta.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryTurnPayload {
    pub target: ConversationRowTarget,
}

impl RetryTurnPayload {
    pub fn validate(&self) -> ValidationResult {
        self.target.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAssistantFeedbackPayload {
    pub target: ConversationRowTarget,
    pub feedback: Option<AssistantFeedbackValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssistantFeedbackValue {
    Like,
    Dislike,
}

impl SetAssistantFeedbackPayload {
    pub fn validate(&self) -> ValidationResult {
        self.target.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetHighspeedMetricsPayload {
    pub target: ConversationRowTarget,
    pub regular_tps: f64,
    pub output_tokens: u64,
    pub duration_ms: f64,
    pub highspeed_tps: f64,
    pub saved_duration_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_duration_ms: Option<f64>,
}

impl SetHighspeedMetricsPayload {
    pub fn validate(&self) -> ValidationResult {
        self.target.validate()?;
        if !(self.regular_tps.is_finite() && self.regular_tps > 0.0) {
            return Err("regularTps must be positive".to_string());
        }
        if !(self.highspeed_tps.is_finite() && self.highspeed_tps > 0.0) {
            return Err("highspeedTps must be positive".to_string());
        }
        for (name, value) in [
            ("durationMs", Some(self.duration_ms)),
            ("savedDurationMs", Some(self.saved_duration_ms)),
            ("modelDurationMs", self.model_duration_ms),
            ("toolDurationMs", self.tool_duration_ms),
            ("otherDurationMs", self.other_duration_ms),
        ] {
            if let Some(value) = value {
                if !(value.is_finite() && value >= 0.0) {
                    return Err(format!("{name} must be non-negative"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendQueuedNowPayload {
    pub queue_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_execution: Option<ModelExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed_meta: Option<HighspeedMessageMeta>,
}

impl SendQueuedNowPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        if let Some(execution) = &self.model_execution {
            execution.validate()?;
            if self.model_selection.is_none() {
                return Err("modelExecution requires modelSelection".to_string());
            }
        }
        if let Some(meta) = &self.highspeed_meta {
            meta.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockQueueItemEditPayload {
    pub queue_item_id: String,
    pub editor_id: String,
}

impl LockQueueItemEditPayload {
    pub fn validate(&self) -> ValidationResult {
        if self.editor_id.is_empty() {
            return Err("editorId must be non-empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseQueueItemEditPayload {
    pub queue_item_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditQueueItemPayload {
    pub queue_item_id: String,
    pub new_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<crate::model::AttachmentRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_quotes: Option<Vec<ConversationQuote>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
}

impl EditQueueItemPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(editor_id) = &self.editor_id {
            if editor_id.is_empty() {
                return Err("editorId must be non-empty".to_string());
            }
        }
        if let Some(attachments) = &self.attachments {
            for attachment in attachments {
                attachment.validate()?;
            }
        }
        if let Some(quotes) = &self.conversation_quotes {
            validate_conversation_quotes(quotes)?;
        }
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyQueueItemsConfigPayload {
    pub queue_item_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
}

impl ApplyQueueItemsConfigPayload {
    pub fn validate(&self) -> ValidationResult {
        if self.queue_item_ids.is_empty() {
            return Err("queueItemIds must be non-empty".to_string());
        }
        if self.model_selection.is_none() && self.mode.is_none() {
            return Err("applyQueueItemsConfig requires modelSelection or mode".to_string());
        }
        if let Some(selection) = &self.model_selection {
            selection.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReorderQueueItemPayload {
    pub queue_item_id: String,
    pub before_queue_item_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteQueueItemPayload {
    pub queue_item_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAutoDrainPayload {
    pub auto_drain: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveInteractionAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ResolveInteractionAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolveInteractionAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveInteractionPayload {
    pub interaction_id: String,
    pub answer: ResolveInteractionAnswer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RespondWorkspaceHookReviewPayload {
    pub session_id: String,
    pub task_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_identity: String,
    pub bundle_digest: String,
    pub review_flow_id: String,
    pub generation: i64,
    pub interaction_id: String,
    pub decision: WorkspaceHookReviewDecision,
}

#[allow(clippy::too_many_arguments)]
fn validate_hook_target_fields(
    session_id: &str,
    task_id: &str,
    run_id: &str,
    remote_session_id: &Option<String>,
    workspace_identity: &str,
    bundle_digest: &str,
    review_flow_id: &str,
    generation: i64,
    interaction_id: &str,
) -> ValidationResult {
    WorkspaceHookReviewCommandTarget {
        session_id: session_id.to_string(),
        task_id: task_id.to_string(),
        run_id: run_id.to_string(),
        remote_session_id: remote_session_id.clone(),
        workspace_identity: workspace_identity.to_string(),
        bundle_digest: bundle_digest.to_string(),
        review_flow_id: review_flow_id.to_string(),
        generation,
        interaction_id: interaction_id.to_string(),
    }
    .validate()
}

impl RespondWorkspaceHookReviewPayload {
    pub fn validate(&self) -> ValidationResult {
        validate_hook_target_fields(
            &self.session_id,
            &self.task_id,
            &self.run_id,
            &self.remote_session_id,
            &self.workspace_identity,
            &self.bundle_digest,
            &self.review_flow_id,
            self.generation,
            &self.interaction_id,
        )?;
        self.decision.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToggleWorkspaceHookReviewItemPayload {
    pub session_id: String,
    pub task_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_identity: String,
    pub bundle_digest: String,
    pub review_flow_id: String,
    pub generation: i64,
    pub interaction_id: String,
    pub review_item_id: String,
    pub enabled: bool,
}

impl ToggleWorkspaceHookReviewItemPayload {
    pub fn validate(&self) -> ValidationResult {
        validate_hook_target_fields(
            &self.session_id,
            &self.task_id,
            &self.run_id,
            &self.remote_session_id,
            &self.workspace_identity,
            &self.bundle_digest,
            &self.review_flow_id,
            self.generation,
            &self.interaction_id,
        )?;
        if !is_non_empty(&self.review_item_id) {
            return Err("reviewItemId must be non-empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RevokeWorkspaceHookTrustPayload {
    /// Flow target + reviewItemIds (first union member).
    Flow {
        session_id: String,
        task_id: String,
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_session_id: Option<String>,
        workspace_identity: String,
        bundle_digest: String,
        review_flow_id: String,
        generation: i64,
        interaction_id: String,
        review_item_ids: Vec<String>,
    },
    /// Non-flow target with hookDeclarationDigests.
    Direct(WorkspaceHookTrustRevokeTarget),
}

impl RevokeWorkspaceHookTrustPayload {
    pub fn validate(&self) -> ValidationResult {
        match self {
            RevokeWorkspaceHookTrustPayload::Flow {
                session_id,
                task_id,
                run_id,
                remote_session_id,
                workspace_identity,
                bundle_digest,
                review_flow_id,
                generation,
                interaction_id,
                review_item_ids,
            } => {
                validate_hook_target_fields(
                    session_id,
                    task_id,
                    run_id,
                    remote_session_id,
                    workspace_identity,
                    bundle_digest,
                    review_flow_id,
                    *generation,
                    interaction_id,
                )?;
                if review_item_ids.is_empty() {
                    return Err("reviewItemIds must be non-empty".to_string());
                }
                validate_unique_non_empty("reviewItemIds", review_item_ids)
            }
            RevokeWorkspaceHookTrustPayload::Direct(target) => target.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestWorkspaceHookReviewPayload {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_identity: String,
    pub bundle_digest: String,
}

impl RequestWorkspaceHookReviewPayload {
    pub fn validate(&self) -> ValidationResult {
        RequestWorkspaceHookReviewTarget {
            session_id: self.session_id.clone(),
            remote_session_id: self.remote_session_id.clone(),
            workspace_identity: self.workspace_identity.clone(),
            bundle_digest: self.bundle_digest.clone(),
        }
        .validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnoozeInteractionAutoResolutionPayload {
    pub interaction_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchModelConfigPayload {
    pub provider: String,
    pub model: String,
    pub thought: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwitchableCollaborationMode {
    Build,
    Edit,
    Plan,
    #[serde(
        alias = "full-access",
        alias = "full_access",
        alias = "fullAccess",
        alias = "fullaccess",
        alias = "agent-full-access",
        alias = "agent_full_access",
        alias = "agentFullAccess",
        alias = "bypassPermissions",
        alias = "bypass_permissions",
        alias = "dontAsk",
        alias = "dont_ask",
        alias = "full-auto",
        alias = "full_auto"
    )]
    Yolo,
    Guarded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchCollaborationModePayload {
    pub mode: SwitchableCollaborationMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetFollowupModePayload {
    pub mode: crate::model::FollowupMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelBackgroundWorkPayload {
    pub work_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeWorkflowRunPayload {
    pub work_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSavedWorkflowPayload {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SavedWorkflowScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedWorkflowScope {
    Project,
    Global,
}

impl StartSavedWorkflowPayload {
    pub fn validate(&self) -> ValidationResult {
        if self.name.is_empty() {
            return Err("name must be non-empty".to_string());
        }
        Ok(())
    }
}

pub const MAX_SUBAGENT_MODEL_LENGTH: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AmendWorkflowRunSettingsPayload {
    pub work_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<Option<i64>>,
}

impl AmendWorkflowRunSettingsPayload {
    pub fn validate(&self) -> ValidationResult {
        if let Some(Some(model)) = &self.subagent_model {
            if model.is_empty() || model.len() > MAX_SUBAGENT_MODEL_LENGTH {
                return Err("subagentModel must be 1..=256 chars".to_string());
            }
        }
        if let Some(Some(limit)) = &self.max_concurrency {
            if *limit < 1 {
                return Err("maxConcurrency must be >= 1".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameSessionPayload {
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscardSharedContextPayload {
    pub context_id: String,
}

impl DiscardSharedContextPayload {
    pub fn validate(&self) -> ValidationResult {
        if !is_non_empty(&self.context_id) {
            return Err("contextId must be non-empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowRunSettingsRejectionReason {
    NotFound,
    NotConfigurable,
    Unchanged,
    ScriptMissing,
    ModelUnavailable,
    CompileFailed,
    MissingBoundaries,
    StartFailed,
}

/// Typed payload union.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum CommandPayload {
    CreateSession(CreateSessionPayload),
    CreateSelectionSideSession(CreateSelectionSideSessionPayload),
    SendText(SendTextPayload),
    SendGoalCommand(SendGoalCommandPayload),
    Stop(StopPayload),
    StopSubagent(StopSubagentPayload),
    Compact(CompactPayload),
    ForkAssistant(ForkAssistantPayload),
    ApplyFileRewind(ApplyFileRewindPayload),
    EditUserQuery(EditUserQueryPayload),
    RetryTurn(RetryTurnPayload),
    SetAssistantFeedback(SetAssistantFeedbackPayload),
    SetHighspeedMetrics(SetHighspeedMetricsPayload),
    SendQueuedNow(SendQueuedNowPayload),
    LockQueueItemEdit(LockQueueItemEditPayload),
    ReleaseQueueItemEdit(ReleaseQueueItemEditPayload),
    EditQueueItem(EditQueueItemPayload),
    ApplyQueueItemsConfig(ApplyQueueItemsConfigPayload),
    ReorderQueueItem(ReorderQueueItemPayload),
    DeleteQueueItem(DeleteQueueItemPayload),
    SetAutoDrain(SetAutoDrainPayload),
    ResolveInteraction(ResolveInteractionPayload),
    RespondWorkspaceHookReview(RespondWorkspaceHookReviewPayload),
    ToggleWorkspaceHookReviewItem(ToggleWorkspaceHookReviewItemPayload),
    RevokeWorkspaceHookTrust(RevokeWorkspaceHookTrustPayload),
    RequestWorkspaceHookReview(RequestWorkspaceHookReviewPayload),
    SnoozeInteractionAutoResolution(SnoozeInteractionAutoResolutionPayload),
    SwitchModelConfig(SwitchModelConfigPayload),
    SwitchCollaborationMode(SwitchCollaborationModePayload),
    SetFollowupMode(SetFollowupModePayload),
    PauseGoal(EmptyPayload),
    ResumeGoal(EmptyPayload),
    CancelBackgroundWork(CancelBackgroundWorkPayload),
    ResumeWorkflowRun(ResumeWorkflowRunPayload),
    StartSavedWorkflow(StartSavedWorkflowPayload),
    AmendWorkflowRunSettings(AmendWorkflowRunSettingsPayload),
    RenameSession(RenameSessionPayload),
    DeleteSession(EmptyPayload),
    DiscardSharedContext(DiscardSharedContextPayload),
}

impl CommandPayload {
    pub fn command_type(&self) -> CommandType {
        match self {
            CommandPayload::CreateSession(_) => CommandType::CreateSession,
            CommandPayload::CreateSelectionSideSession(_) => {
                CommandType::CreateSelectionSideSession
            }
            CommandPayload::SendText(_) => CommandType::SendText,
            CommandPayload::SendGoalCommand(_) => CommandType::SendGoalCommand,
            CommandPayload::Stop(_) => CommandType::Stop,
            CommandPayload::StopSubagent(_) => CommandType::StopSubagent,
            CommandPayload::Compact(_) => CommandType::Compact,
            CommandPayload::ForkAssistant(_) => CommandType::ForkAssistant,
            CommandPayload::ApplyFileRewind(_) => CommandType::ApplyFileRewind,
            CommandPayload::EditUserQuery(_) => CommandType::EditUserQuery,
            CommandPayload::RetryTurn(_) => CommandType::RetryTurn,
            CommandPayload::SetAssistantFeedback(_) => CommandType::SetAssistantFeedback,
            CommandPayload::SetHighspeedMetrics(_) => CommandType::SetHighspeedMetrics,
            CommandPayload::SendQueuedNow(_) => CommandType::SendQueuedNow,
            CommandPayload::LockQueueItemEdit(_) => CommandType::LockQueueItemEdit,
            CommandPayload::ReleaseQueueItemEdit(_) => CommandType::ReleaseQueueItemEdit,
            CommandPayload::EditQueueItem(_) => CommandType::EditQueueItem,
            CommandPayload::ApplyQueueItemsConfig(_) => CommandType::ApplyQueueItemsConfig,
            CommandPayload::ReorderQueueItem(_) => CommandType::ReorderQueueItem,
            CommandPayload::DeleteQueueItem(_) => CommandType::DeleteQueueItem,
            CommandPayload::SetAutoDrain(_) => CommandType::SetAutoDrain,
            CommandPayload::ResolveInteraction(_) => CommandType::ResolveInteraction,
            CommandPayload::RespondWorkspaceHookReview(_) => {
                CommandType::RespondWorkspaceHookReview
            }
            CommandPayload::ToggleWorkspaceHookReviewItem(_) => {
                CommandType::ToggleWorkspaceHookReviewItem
            }
            CommandPayload::RevokeWorkspaceHookTrust(_) => CommandType::RevokeWorkspaceHookTrust,
            CommandPayload::RequestWorkspaceHookReview(_) => {
                CommandType::RequestWorkspaceHookReview
            }
            CommandPayload::SnoozeInteractionAutoResolution(_) => {
                CommandType::SnoozeInteractionAutoResolution
            }
            CommandPayload::SwitchModelConfig(_) => CommandType::SwitchModelConfig,
            CommandPayload::SwitchCollaborationMode(_) => CommandType::SwitchCollaborationMode,
            CommandPayload::SetFollowupMode(_) => CommandType::SetFollowupMode,
            CommandPayload::PauseGoal(_) => CommandType::PauseGoal,
            CommandPayload::ResumeGoal(_) => CommandType::ResumeGoal,
            CommandPayload::CancelBackgroundWork(_) => CommandType::CancelBackgroundWork,
            CommandPayload::ResumeWorkflowRun(_) => CommandType::ResumeWorkflowRun,
            CommandPayload::StartSavedWorkflow(_) => CommandType::StartSavedWorkflow,
            CommandPayload::AmendWorkflowRunSettings(_) => CommandType::AmendWorkflowRunSettings,
            CommandPayload::RenameSession(_) => CommandType::RenameSession,
            CommandPayload::DeleteSession(_) => CommandType::DeleteSession,
            CommandPayload::DiscardSharedContext(_) => CommandType::DiscardSharedContext,
        }
    }

    pub fn validate(&self) -> ValidationResult {
        match self {
            CommandPayload::CreateSession(p) => p.validate(),
            CommandPayload::CreateSelectionSideSession(p) => p.validate(),
            CommandPayload::SendText(p) => p.validate(),
            CommandPayload::SendGoalCommand(p) => p.validate(),
            CommandPayload::Stop(p) => p.validate(),
            CommandPayload::StopSubagent(p) => p.validate(),
            CommandPayload::Compact(p) => p.validate(),
            CommandPayload::ForkAssistant(p) => p.validate(),
            CommandPayload::ApplyFileRewind(p) => p.validate(),
            CommandPayload::EditUserQuery(p) => p.validate(),
            CommandPayload::RetryTurn(p) => p.validate(),
            CommandPayload::SetAssistantFeedback(p) => p.validate(),
            CommandPayload::SetHighspeedMetrics(p) => p.validate(),
            CommandPayload::SendQueuedNow(p) => p.validate(),
            CommandPayload::LockQueueItemEdit(p) => p.validate(),
            CommandPayload::ReleaseQueueItemEdit(_) => Ok(()),
            CommandPayload::EditQueueItem(p) => p.validate(),
            CommandPayload::ApplyQueueItemsConfig(p) => p.validate(),
            CommandPayload::ReorderQueueItem(_) => Ok(()),
            CommandPayload::DeleteQueueItem(_) => Ok(()),
            CommandPayload::SetAutoDrain(_) => Ok(()),
            CommandPayload::ResolveInteraction(_) => Ok(()),
            CommandPayload::RespondWorkspaceHookReview(p) => p.validate(),
            CommandPayload::ToggleWorkspaceHookReviewItem(p) => p.validate(),
            CommandPayload::RevokeWorkspaceHookTrust(p) => p.validate(),
            CommandPayload::RequestWorkspaceHookReview(p) => p.validate(),
            CommandPayload::SnoozeInteractionAutoResolution(_) => Ok(()),
            CommandPayload::SwitchModelConfig(_) => Ok(()),
            CommandPayload::SwitchCollaborationMode(_) => Ok(()),
            CommandPayload::SetFollowupMode(_) => Ok(()),
            CommandPayload::PauseGoal(_) => Ok(()),
            CommandPayload::ResumeGoal(_) => Ok(()),
            CommandPayload::CancelBackgroundWork(_) => Ok(()),
            CommandPayload::ResumeWorkflowRun(_) => Ok(()),
            CommandPayload::StartSavedWorkflow(p) => p.validate(),
            CommandPayload::AmendWorkflowRunSettings(p) => p.validate(),
            CommandPayload::RenameSession(_) => Ok(()),
            CommandPayload::DeleteSession(_) => Ok(()),
            CommandPayload::DiscardSharedContext(p) => p.validate(),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            CommandPayload::CreateSession(p) => serde_json::to_value(p),
            CommandPayload::CreateSelectionSideSession(p) => serde_json::to_value(p),
            CommandPayload::SendText(p) => serde_json::to_value(p),
            CommandPayload::SendGoalCommand(p) => serde_json::to_value(p),
            CommandPayload::Stop(p) => serde_json::to_value(p),
            CommandPayload::StopSubagent(p) => serde_json::to_value(p),
            CommandPayload::Compact(p) => serde_json::to_value(p),
            CommandPayload::ForkAssistant(p) => serde_json::to_value(p),
            CommandPayload::ApplyFileRewind(p) => serde_json::to_value(p),
            CommandPayload::EditUserQuery(p) => serde_json::to_value(p),
            CommandPayload::RetryTurn(p) => serde_json::to_value(p),
            CommandPayload::SetAssistantFeedback(p) => serde_json::to_value(p),
            CommandPayload::SetHighspeedMetrics(p) => serde_json::to_value(p),
            CommandPayload::SendQueuedNow(p) => serde_json::to_value(p),
            CommandPayload::LockQueueItemEdit(p) => serde_json::to_value(p),
            CommandPayload::ReleaseQueueItemEdit(p) => serde_json::to_value(p),
            CommandPayload::EditQueueItem(p) => serde_json::to_value(p),
            CommandPayload::ApplyQueueItemsConfig(p) => serde_json::to_value(p),
            CommandPayload::ReorderQueueItem(p) => serde_json::to_value(p),
            CommandPayload::DeleteQueueItem(p) => serde_json::to_value(p),
            CommandPayload::SetAutoDrain(p) => serde_json::to_value(p),
            CommandPayload::ResolveInteraction(p) => serde_json::to_value(p),
            CommandPayload::RespondWorkspaceHookReview(p) => serde_json::to_value(p),
            CommandPayload::ToggleWorkspaceHookReviewItem(p) => serde_json::to_value(p),
            CommandPayload::RevokeWorkspaceHookTrust(p) => serde_json::to_value(p),
            CommandPayload::RequestWorkspaceHookReview(p) => serde_json::to_value(p),
            CommandPayload::SnoozeInteractionAutoResolution(p) => serde_json::to_value(p),
            CommandPayload::SwitchModelConfig(p) => serde_json::to_value(p),
            CommandPayload::SwitchCollaborationMode(p) => serde_json::to_value(p),
            CommandPayload::SetFollowupMode(p) => serde_json::to_value(p),
            CommandPayload::PauseGoal(p) => serde_json::to_value(p),
            CommandPayload::ResumeGoal(p) => serde_json::to_value(p),
            CommandPayload::CancelBackgroundWork(p) => serde_json::to_value(p),
            CommandPayload::ResumeWorkflowRun(p) => serde_json::to_value(p),
            CommandPayload::StartSavedWorkflow(p) => serde_json::to_value(p),
            CommandPayload::AmendWorkflowRunSettings(p) => serde_json::to_value(p),
            CommandPayload::RenameSession(p) => serde_json::to_value(p),
            CommandPayload::DeleteSession(p) => serde_json::to_value(p),
            CommandPayload::DiscardSharedContext(p) => serde_json::to_value(p),
        }
        .unwrap_or(Value::Null)
    }
}

// ── Envelope ──

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCommandEnvelope {
    pub workspace: Option<WorkspaceRef>,
    pub plugin_discovery_ui: Option<bool>,
    pub input_origin: Option<InputOrigin>,
    pub ttft: Option<LocalTtftContext>,
    pub command_id: String,
    pub client_id: String,
    pub session_id: Option<String>,
    pub base_revision: Option<i64>,
    pub base_log_epoch: Option<String>,
    pub command_type: CommandType,
    pub payload: CommandPayload,
    pub issued_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvelopeParseError {
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for EnvelopeParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.path, self.message)
    }
}

fn parse_error(path: &str, message: impl Into<String>) -> EnvelopeParseError {
    EnvelopeParseError {
        path: path.to_string(),
        message: message.into(),
    }
}

fn parse_payload(
    command_type: CommandType,
    payload: Value,
) -> Result<CommandPayload, EnvelopeParseError> {
    let parse = |value: Value| -> Result<CommandPayload, EnvelopeParseError> {
        macro_rules! parse_variant {
            ($variant:ident, $ty:ty, $raw:expr) => {{
                let parsed: $ty = serde_json::from_value($raw)
                    .map_err(|error| parse_error("payload", error.to_string()))?;
                let payload = CommandPayload::$variant(parsed);
                payload
                    .validate()
                    .map_err(|message| parse_error("payload", message))?;
                Ok(payload)
            }};
        }
        match command_type {
            CommandType::CreateSession => {
                parse_variant!(CreateSession, CreateSessionPayload, value)
            }
            CommandType::CreateSelectionSideSession => {
                parse_variant!(
                    CreateSelectionSideSession,
                    CreateSelectionSideSessionPayload,
                    value
                )
            }
            CommandType::SendText => parse_variant!(SendText, SendTextPayload, value),
            CommandType::SendGoalCommand => {
                parse_variant!(SendGoalCommand, SendGoalCommandPayload, value)
            }
            CommandType::Stop => parse_variant!(Stop, StopPayload, value),
            CommandType::StopSubagent => parse_variant!(StopSubagent, StopSubagentPayload, value),
            CommandType::Compact => parse_variant!(Compact, CompactPayload, value),
            CommandType::ForkAssistant => {
                parse_variant!(ForkAssistant, ForkAssistantPayload, value)
            }
            CommandType::ApplyFileRewind => {
                parse_variant!(ApplyFileRewind, ApplyFileRewindPayload, value)
            }
            CommandType::EditUserQuery => {
                parse_variant!(EditUserQuery, EditUserQueryPayload, value)
            }
            CommandType::RetryTurn => parse_variant!(RetryTurn, RetryTurnPayload, value),
            CommandType::SetAssistantFeedback => {
                if let Err(message) = require_keys(&value, &["feedback"]) {
                    return Err(parse_error("payload", message));
                }
                parse_variant!(SetAssistantFeedback, SetAssistantFeedbackPayload, value)
            }
            CommandType::SetHighspeedMetrics => {
                parse_variant!(SetHighspeedMetrics, SetHighspeedMetricsPayload, value)
            }
            CommandType::SendQueuedNow => {
                parse_variant!(SendQueuedNow, SendQueuedNowPayload, value)
            }
            CommandType::LockQueueItemEdit => {
                parse_variant!(LockQueueItemEdit, LockQueueItemEditPayload, value)
            }
            CommandType::ReleaseQueueItemEdit => {
                parse_variant!(ReleaseQueueItemEdit, ReleaseQueueItemEditPayload, value)
            }
            CommandType::EditQueueItem => {
                parse_variant!(EditQueueItem, EditQueueItemPayload, value)
            }
            CommandType::ApplyQueueItemsConfig => {
                parse_variant!(ApplyQueueItemsConfig, ApplyQueueItemsConfigPayload, value)
            }
            CommandType::ReorderQueueItem => {
                parse_variant!(ReorderQueueItem, ReorderQueueItemPayload, value)
            }
            CommandType::DeleteQueueItem => {
                parse_variant!(DeleteQueueItem, DeleteQueueItemPayload, value)
            }
            CommandType::SetAutoDrain => parse_variant!(SetAutoDrain, SetAutoDrainPayload, value),
            CommandType::ResolveInteraction => {
                parse_variant!(ResolveInteraction, ResolveInteractionPayload, value)
            }
            CommandType::RespondWorkspaceHookReview => parse_variant!(
                RespondWorkspaceHookReview,
                RespondWorkspaceHookReviewPayload,
                value
            ),
            CommandType::ToggleWorkspaceHookReviewItem => parse_variant!(
                ToggleWorkspaceHookReviewItem,
                ToggleWorkspaceHookReviewItemPayload,
                value
            ),
            CommandType::RevokeWorkspaceHookTrust => parse_variant!(
                RevokeWorkspaceHookTrust,
                RevokeWorkspaceHookTrustPayload,
                value
            ),
            CommandType::RequestWorkspaceHookReview => parse_variant!(
                RequestWorkspaceHookReview,
                RequestWorkspaceHookReviewPayload,
                value
            ),
            CommandType::SnoozeInteractionAutoResolution => parse_variant!(
                SnoozeInteractionAutoResolution,
                SnoozeInteractionAutoResolutionPayload,
                value
            ),
            CommandType::SwitchModelConfig => {
                parse_variant!(SwitchModelConfig, SwitchModelConfigPayload, value)
            }
            CommandType::SwitchCollaborationMode => parse_variant!(
                SwitchCollaborationMode,
                SwitchCollaborationModePayload,
                value
            ),
            CommandType::SetFollowupMode => {
                parse_variant!(SetFollowupMode, SetFollowupModePayload, value)
            }
            CommandType::PauseGoal => parse_variant!(PauseGoal, EmptyPayload, value),
            CommandType::ResumeGoal => parse_variant!(ResumeGoal, EmptyPayload, value),
            CommandType::CancelBackgroundWork => {
                parse_variant!(CancelBackgroundWork, CancelBackgroundWorkPayload, value)
            }
            CommandType::ResumeWorkflowRun => {
                parse_variant!(ResumeWorkflowRun, ResumeWorkflowRunPayload, value)
            }
            CommandType::StartSavedWorkflow => {
                parse_variant!(StartSavedWorkflow, StartSavedWorkflowPayload, value)
            }
            CommandType::AmendWorkflowRunSettings => parse_variant!(
                AmendWorkflowRunSettings,
                AmendWorkflowRunSettingsPayload,
                value
            ),
            CommandType::RenameSession => {
                parse_variant!(RenameSession, RenameSessionPayload, value)
            }
            CommandType::DeleteSession => parse_variant!(DeleteSession, EmptyPayload, value),
            CommandType::DiscardSharedContext => {
                parse_variant!(DiscardSharedContext, DiscardSharedContextPayload, value)
            }
        }
    };
    parse(payload)
}

/// `parseCommandEnvelope`: envelope validation, payload validation by type, CAS field rules.
pub fn parse_command_envelope(value: Value) -> Result<ParsedCommandEnvelope, EnvelopeParseError> {
    let Some(object) = value.as_object() else {
        return Err(parse_error("", "command envelope must be an object"));
    };
    let command_id = object
        .get("commandId")
        .and_then(Value::as_str)
        .ok_or_else(|| parse_error("commandId", "expected string"))?
        .to_string();
    let client_id = object
        .get("clientId")
        .and_then(Value::as_str)
        .ok_or_else(|| parse_error("clientId", "expected string"))?
        .to_string();
    let session_id_value = object
        .get("sessionId")
        .ok_or_else(|| parse_error("sessionId", "required"))?;
    let session_id = match session_id_value {
        Value::Null => None,
        Value::String(value) => Some(value.clone()),
        _ => return Err(parse_error("sessionId", "expected string or null")),
    };
    let issued_at = object
        .get("issuedAt")
        .and_then(Value::as_i64)
        .ok_or_else(|| parse_error("issuedAt", "expected number"))?;
    let workspace = match object.get("workspace") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let parsed: WorkspaceRef = serde_json::from_value(value.clone())
                .map_err(|error| parse_error("workspace", error.to_string()))?;
            parsed
                .validate()
                .map_err(|message| parse_error("workspace", message))?;
            Some(parsed)
        }
    };
    let plugin_discovery_ui = match object.get("pluginDiscoveryUi") {
        None => None,
        Some(Value::Bool(true)) => Some(true),
        Some(_) => return Err(parse_error("pluginDiscoveryUi", "must be literal true")),
    };
    let input_origin = match object.get("inputOrigin") {
        None => None,
        Some(value) => Some(
            serde_json::from_value::<InputOrigin>(value.clone())
                .map_err(|error| parse_error("inputOrigin", error.to_string()))?,
        ),
    };
    let ttft = match object.get("ttft") {
        None => None,
        Some(value) => {
            let parsed: LocalTtftContext = serde_json::from_value(value.clone())
                .map_err(|error| parse_error("ttft", error.to_string()))?;
            parsed
                .validate()
                .map_err(|message| parse_error("ttft", message))?;
            Some(parsed)
        }
    };
    let base_revision = match object.get("baseRevision") {
        None => None,
        Some(Value::Number(number)) => Some(
            number
                .as_i64()
                .ok_or_else(|| parse_error("baseRevision", "expected integer number"))?,
        ),
        Some(_) => return Err(parse_error("baseRevision", "expected number")),
    };
    let base_log_epoch = match object.get("baseLogEpoch") {
        None => None,
        Some(Value::String(value)) => {
            if !is_non_empty(value) {
                return Err(parse_error("baseLogEpoch", "must be a non-empty string"));
            }
            Some(value.clone())
        }
        Some(_) => return Err(parse_error("baseLogEpoch", "expected string")),
    };
    let command_type_value = object
        .get("type")
        .ok_or_else(|| parse_error("type", "required"))?
        .clone();
    let command_type: CommandType = serde_json::from_value(command_type_value)
        .map_err(|_| parse_error("type", "unknown command type"))?;
    let payload_value = object
        .get("payload")
        .cloned()
        .ok_or_else(|| parse_error("payload", "required"))?;
    if !payload_value.is_object() {
        return Err(parse_error("payload", "expected object"));
    }
    let payload = parse_payload(command_type, payload_value)?;

    if command_type.requires_base_revision() && base_revision.is_none() {
        return Err(parse_error(
            "baseRevision",
            "CAS commands require baseRevision and baseLogEpoch",
        ));
    }
    if command_type.targets_row() && base_log_epoch.is_none() {
        return Err(parse_error(
            "baseLogEpoch",
            "CAS commands require baseRevision and baseLogEpoch",
        ));
    }

    Ok(ParsedCommandEnvelope {
        workspace,
        plugin_discovery_ui,
        input_origin,
        ttft,
        command_id,
        client_id,
        session_id,
        base_revision,
        base_log_epoch,
        command_type,
        payload,
        issued_at,
    })
}

/// Extracts `commandId` from arbitrary raw input for invalid-payload ACKs.
pub fn extract_command_id(raw: &Value) -> String {
    raw.get("commandId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

// ── ACK / results ──

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandAckStatus {
    Accepted,
    Rejected,
    Stale,
    Duplicate,
    Noop,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputDelivery {
    StartNow,
    Queue,
    Guide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreatedInputAck {
    pub delivery: InputDelivery,
    pub input_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedBy {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileRewindIgnoredFile {
    pub operation_count: i64,
    pub path: String,
    pub reason: FileRewindIgnoredReason,
    pub tool_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRewindIgnoredReason {
    BashIgnored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileRewindSafeFile {
    pub action: FileRewindSafeAction,
    pub operation_count: i64,
    pub path: String,
    pub tool_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileRewindSafeAction {
    Restore,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileRewindUnsafeFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub operation_count: i64,
    pub path: String,
    pub reason: FileRewindUnsafeReason,
    pub tool_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRewindUnsafeReason {
    CheckpointMissing,
    CheckpointUnreadable,
    ExternalModified,
    FileReadFailed,
    UnsupportedCheckpoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileRewindPreviewResult {
    pub can_apply: bool,
    pub ignored_files: Vec<FileRewindIgnoredFile>,
    pub safe_files: Vec<FileRewindSafeFile>,
    pub unsafe_files: Vec<FileRewindUnsafeFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditUserQueryDisposition {
    Rewind,
    Fork,
    Blocked,
}

/// `commandResultSchema` discriminated union on `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum CommandResult {
    #[serde(rename = "createSession")]
    CreateSession {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<SessionCreatedInputAck>,
    },
    #[serde(rename = "createSelectionSideSession")]
    CreateSelectionSideSession {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<SessionCreatedInputAck>,
    },
    #[serde(rename = "forkAssistant")]
    ForkAssistant {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<SessionCreatedInputAck>,
    },
    #[serde(rename = "resolveInteraction")]
    ResolveInteraction { resolved_by: ResolvedBy },
    #[serde(rename = "applyFileRewind")]
    ApplyFileRewind {
        applied: bool,
        preview: FileRewindPreviewResult,
        response: String,
    },
    #[serde(rename = "editUserQuery")]
    EditUserQuery {
        disposition: EditUserQueryDisposition,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replacement_kind: Option<ReplacementInputKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<FileRewindPreviewResult>,
    },
    #[serde(rename = "startSavedWorkflow")]
    StartSavedWorkflow {
        run_id: String,
        tool_call_id: String,
    },
    #[serde(rename = "amendWorkflowRunSettings")]
    AmendWorkflowRunSettings {
        run_id: String,
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        superseded_run_id: Option<String>,
    },
    #[serde(rename = "inputAccepted")]
    InputAccepted {
        delivery: InputDelivery,
        input_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    #[serde(rename = "inputDisposition")]
    InputDisposition { delivery: InputDelivery },
}

impl CommandResult {
    pub fn validate(&self) -> ValidationResult {
        match self {
            CommandResult::CreateSession { session_id, .. }
            | CommandResult::CreateSelectionSideSession { session_id, .. }
            | CommandResult::ForkAssistant { session_id, .. } => {
                if session_id.is_empty() {
                    return Err("sessionId required".to_string());
                }
                Ok(())
            }
            CommandResult::EditUserQuery {
                session_id,
                reason_code,
                ..
            } => {
                if session_id.is_empty() {
                    return Err("editUserQuery result sessionId must be non-empty".to_string());
                }
                if let Some(code) = reason_code {
                    if code.is_empty() {
                        return Err("editUserQuery reasonCode must be non-empty".to_string());
                    }
                }
                Ok(())
            }
            CommandResult::StartSavedWorkflow {
                run_id,
                tool_call_id,
            }
            | CommandResult::AmendWorkflowRunSettings {
                run_id,
                tool_call_id,
                ..
            } => {
                if run_id.is_empty() || tool_call_id.is_empty() {
                    return Err("runId/toolCallId must be non-empty".to_string());
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// `commandAckSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandAck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_excluded: Option<TtftExcluded>,
    pub command_id: String,
    pub status: CommandAckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub revision_at_decision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<CommandResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TtftExcluded {
    Capacity,
}

impl CommandAck {
    pub fn accepted(command_id: impl Into<String>, revision_at_decision: i64) -> Self {
        Self {
            memory_enabled: None,
            ttft_excluded: None,
            command_id: command_id.into(),
            status: CommandAckStatus::Accepted,
            reason_code: None,
            message: None,
            revision_at_decision,
            result: None,
        }
    }

    pub fn rejected(
        command_id: impl Into<String>,
        reason_code: impl Into<String>,
        revision_at_decision: i64,
    ) -> Self {
        Self {
            memory_enabled: None,
            ttft_excluded: None,
            command_id: command_id.into(),
            status: CommandAckStatus::Rejected,
            reason_code: Some(reason_code.into()),
            message: None,
            revision_at_decision,
            result: None,
        }
    }
}

/// `CommandFinal` fields provided on settle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandFinal {
    pub status: Option<CommandAckStatus>,
    pub reason_code: Option<String>,
    pub message: Option<String>,
    pub result: Option<CommandResult>,
    pub memory_enabled: Option<bool>,
}

impl CommandFinal {
    pub fn accepted() -> Self {
        Self {
            status: Some(CommandAckStatus::Accepted),
            ..Self::default()
        }
    }
}

/// `permissionGrantCommittedReasons` helpers.
pub fn committed_permission_grant_mode(reason_code: Option<&str>) -> Option<&'static str> {
    match reason_code {
        Some(PERMISSION_GRANT_COMMITTED_GUARDED) => Some("guarded"),
        Some(PERMISSION_GRANT_COMMITTED_YOLO) => Some("yolo"),
        _ => None,
    }
}

// ── commands/query ──

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandKey {
    pub session_id: Option<String>,
    pub command_id: String,
}

impl CommandKey {
    pub fn validate(&self) -> ValidationResult {
        if self.command_id.is_empty() {
            return Err("commandId must be non-empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandsQueryParams {
    pub commands: Vec<CommandKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<bool>,
}

impl CommandsQueryParams {
    pub fn validate(&self) -> ValidationResult {
        if self.commands.is_empty() || self.commands.len() > 64 {
            return Err("commands must contain 1..=64 keys".to_string());
        }
        for key in &self.commands {
            key.validate()?;
        }
        if self.clock == Some(true) && self.commands.iter().any(|key| key.session_id.is_some()) {
            return Err("clock probes cannot query session commands".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandQueryTurn {
    pub turn_id: String,
    pub state: crate::rows::TurnHeaderState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum CommandQueryResultValue {
    Ack(CommandAck),
    Unknown,
}

impl Serialize for CommandQueryResultValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            CommandQueryResultValue::Ack(ack) => ack.serialize(serializer),
            CommandQueryResultValue::Unknown => serializer.serialize_str("unknown"),
        }
    }
}

impl<'de> Deserialize<'de> for CommandQueryResultValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value == Value::String("unknown".to_string()) {
            return Ok(CommandQueryResultValue::Unknown);
        }
        serde_json::from_value::<CommandAck>(value)
            .map(CommandQueryResultValue::Ack)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandQueryItem {
    pub key: CommandKey,
    pub result: CommandQueryResultValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<CommandQueryTurn>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandsQueryResult {
    pub results: Vec<CommandQueryItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<LocalTtftClock>,
}

// Keep constants exported for callers/tests.
pub fn query_unavailable_reason() -> &'static str {
    COMMAND_QUERY_UNAVAILABLE_REASON
}

pub fn background_work_cancel_rejected_reason(reason: &str) -> String {
    format!("{BACKGROUND_WORK_CANCEL_REJECTED_FAULT_PREFIX}{reason}")
}

pub fn workflow_run_settings_rejected_reason(reason: &str) -> String {
    format!("{WORKFLOW_RUN_SETTINGS_REJECTED_FAULT_PREFIX}{reason}")
}

/// Helper for validating hook target directly from parsed payload types.
pub fn validate_workspace_hook_target(
    target: &WorkspaceHookReviewCommandTarget,
) -> ValidationResult {
    target.validate()
}

#[allow(dead_code)]
fn _sha_anchor(value: &str) -> bool {
    is_sha256_hex(value)
}
