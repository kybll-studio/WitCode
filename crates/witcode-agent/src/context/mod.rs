//! Context assembly ported from WitCode v4.2.0 `core/src/context/**`.
//!
//! Sections are assembled in the upstream order and ordered for injection by
//! `(injectionTarget, cacheHint)`: system/stable -> system/dynamic ->
//! meta_user/stable -> meta_user/dynamic.

pub mod builder;
pub mod instructions;
pub mod sections;

use serde::{Deserialize, Serialize};

use crate::compact::AutoCompactPolicyConfig;
use crate::types::ModelInputMessage;

pub use builder::{build_meta_user_attachments, ContextBuilder};
pub use instructions::{
    create_instruction_file, format_project_memory_index_content, instruction_file_record,
    normalized_instruction_sources, parse_instruction_announcement,
    render_instruction_announcement, render_instruction_delta, render_instruction_file,
    INSTRUCTIONS_PREAMBLE, INSTRUCTION_TYPE_AUTO_MEMORY, INSTRUCTION_TYPE_PROJECT,
    INSTRUCTION_TYPE_USER,
};
pub use sections::*;

/// Upstream `ESTIMATED_TOKEN_CHAR_DIVISOR = 3` (`packages/shared`).
pub const ESTIMATED_TOKEN_CHAR_DIVISOR: usize = 3;

/// Shared token estimate: Chinese characters count double, then ceil(n / 3).
pub fn estimate_tokens(text: &str) -> usize {
    let mut chinese_chars = 0usize;
    let mut total_chars = 0usize;
    for ch in text.chars() {
        total_chars += 1;
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            chinese_chars += 1;
        }
    }
    let other_chars = total_chars - chinese_chars;
    (chinese_chars * 2 + other_chars).div_ceil(ESTIMATED_TOKEN_CHAR_DIVISOR)
}

/// Upstream `ContextSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    CliPrefix,
    Identity,
    ReplyLanguage,
    EnvInfo,
    SessionContext,
    Model,
    Tools,
    RequestUserContext,
    Memory,
    CurrentDate,
    CustomSystemPrompt,
    WorkflowActorIdentity,
    SubagentAgentPrompt,
    SubagentNotes,
    DynamicBehavior,
    SessionGuidance,
    ContextManagement,
    FinishingWork,
    MemoryNotes,
    TotalTokens,
    DesktopContext,
}

impl ContextSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CliPrefix => "cli_prefix",
            Self::Identity => "identity",
            Self::ReplyLanguage => "reply_language",
            Self::EnvInfo => "env_info",
            Self::SessionContext => "session_context",
            Self::Model => "model",
            Self::Tools => "tools",
            Self::RequestUserContext => "request_user_context",
            Self::Memory => "memory",
            Self::CurrentDate => "current_date",
            Self::CustomSystemPrompt => "custom_system_prompt",
            Self::WorkflowActorIdentity => "workflow_actor_identity",
            Self::SubagentAgentPrompt => "subagent_agent_prompt",
            Self::SubagentNotes => "subagent_notes",
            Self::DynamicBehavior => "dynamic_behavior",
            Self::SessionGuidance => "session_guidance",
            Self::ContextManagement => "context_management",
            Self::FinishingWork => "finishing_work",
            Self::MemoryNotes => "memory_notes",
            Self::TotalTokens => "total_tokens",
            Self::DesktopContext => "desktop_context",
        }
    }
}

/// Upstream `ContextInjectionTarget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextInjectionTarget {
    System,
    MetaUser,
}

/// Upstream `ContextCacheHint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContextCacheHint {
    Stable,
    Dynamic,
}

/// Upstream `PresentationSurface`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentationSurface {
    Terminal,
    WitcodeDesktop,
}

/// Upstream `EnvInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvInfo {
    pub cwd: String,
    pub platform: String,
    pub shell: String,
    pub os_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_git_repository: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_main_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_status: Option<GitStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_status_lines: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_commits: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitStatus {
    Clean,
    Dirty,
    NotRepo,
}

impl EnvInfo {
    pub fn basic(cwd: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            platform: std::env::consts::OS.to_string(),
            shell: String::new(),
            os_version: String::new(),
            node_version: None,
            is_git_repository: None,
            git_branch: None,
            git_main_branch: None,
            git_user: None,
            git_status: None,
            git_status_lines: None,
            recent_commits: None,
        }
    }
}

impl Default for EnvInfo {
    fn default() -> Self {
        Self {
            cwd: String::new(),
            platform: std::env::consts::OS.to_string(),
            shell: String::new(),
            os_version: String::new(),
            node_version: None,
            is_git_repository: None,
            git_branch: None,
            git_main_branch: None,
            git_user: None,
            git_status: None,
            git_status_lines: None,
            recent_commits: None,
        }
    }
}

/// Upstream `Model` identity used by the context builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelIdentity {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

impl ModelIdentity {
    pub fn new(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            display_name: None,
        }
    }
}

/// Upstream `OutputStylePromptConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputStylePromptConfig {
    pub name: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_coding_instructions: Option<bool>,
}

/// Upstream `WorkflowActorContext`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowActorContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UserInstructionSourceScope {
    User,
    Workspace,
}

/// Upstream `ResolvedUserInstructionSource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedUserInstructionSource {
    pub scope: UserInstructionSourceScope,
    pub file_path: String,
    pub file_name: String,
    pub content: String,
    pub bytes_read: u64,
    pub size_bytes: u64,
    pub truncated: bool,
}

/// Upstream `ResolvedUserInstructions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedUserInstructions {
    pub file_path: String,
    pub file_name: String,
    pub content: String,
    pub bytes_read: u64,
    pub size_bytes: u64,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<ResolvedUserInstructionSource>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectType {
    Node,
    Python,
    Rust,
    Go,
    Java,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageManager {
    Npm,
    Yarn,
    Pnpm,
    Bun,
}

/// Upstream `ProjectContext`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProjectContext {
    #[serde(rename = "type")]
    pub project_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<PackageManager>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scripts: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_files: Option<Vec<String>>,
}

/// Upstream `SkillMetadata` subset used by listing helpers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Upstream `SkillLoadOutcome` (only the skill list is needed by the builder).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLoadOutcome {
    #[serde(default)]
    pub skills: Vec<SkillMetadata>,
}

/// Upstream `ContextSection`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSection {
    pub name: String,
    pub source: ContextSource,
    pub injection_target: ContextInjectionTarget,
    pub cache_hint: ContextCacheHint,
    pub chars: usize,
    pub tokens: usize,
    pub content: String,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_files: Option<Vec<InstructionFile>>,
}

/// Upstream `InstructionFile` (`type` field carries the instruction type).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionFile {
    pub path: String,
    #[serde(rename = "type")]
    pub instruction_type: String,
    pub body: String,
    pub hash: String,
}

/// Upstream `InstructionRefreshReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionRefreshReason {
    SessionStart,
    Compaction,
}

/// Upstream `InstructionAnnouncement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionAnnouncement {
    pub files: Vec<InstructionAnnouncementFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<InstructionRefreshReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionAnnouncementFile {
    pub path: String,
    #[serde(rename = "type")]
    pub instruction_type: String,
    pub hash: String,
}

/// Upstream `ContextMetaUserAttachmentSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMetaUserAttachmentSource {
    ContextPrefix,
    SessionContext,
}

/// Upstream `ContextMetaUserAttachment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMetaUserAttachment {
    pub source: ContextMetaUserAttachmentSource,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<InstructionFile>>,
}

/// Upstream `ContextBuildResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextBuildResult {
    pub sections: Vec<ContextSection>,
    pub total_chars: usize,
    pub total_tokens: usize,
    pub system_messages: Vec<ModelInputMessage>,
    pub meta_user_attachments: Vec<ContextMetaUserAttachment>,
}

/// Upstream `ContextBuilderConfig`.
#[derive(Debug, Clone, Default)]
pub struct ContextBuilderConfig {
    pub working_directory: String,
    pub additional_directories: Vec<String>,
    pub env_info: EnvInfo,
    pub model: Option<ModelIdentity>,
    /// `None` defaults to `true` (mid-conversation system delivery).
    pub mid_conversation_system: Option<bool>,
    pub presentation_surface: Option<PresentationSurface>,
    pub gen_ui_output_directory: Option<String>,
    pub current_date: Option<String>,
    pub user_instructions: Option<ResolvedUserInstructions>,
    pub project_context: Option<ProjectContext>,
    pub memory_root: Option<String>,
    pub memory_index_content: Option<String>,
    pub skills: Option<SkillLoadOutcome>,
    pub embedded_search_enabled: Option<bool>,
    pub custom_system_prompt: Option<String>,
    pub workflow_actor: Option<WorkflowActorContext>,
    pub output_style: Option<OutputStylePromptConfig>,
    pub compact: Option<AutoCompactPolicyConfig>,
    pub guidance_tool_names: Vec<String>,
    pub total_tokens_reminder: bool,
    /// User-selected reply language (`replyLanguage` setting). When present,
    /// the context builder injects a high-priority language consistency
    /// section and the runtime adds a per-request reminder.
    pub reply_language: Option<String>,
}

/// Upstream `createSection`: fills char/token counts and 100-char preview.
pub fn create_section(
    name: impl Into<String>,
    source: ContextSource,
    injection_target: ContextInjectionTarget,
    cache_hint: ContextCacheHint,
    content: String,
) -> ContextSection {
    let preview = content.chars().take(100).collect();
    let chars = content.chars().count();
    let tokens = estimate_tokens(&content);
    ContextSection {
        name: name.into(),
        source,
        injection_target,
        cache_hint,
        chars,
        tokens,
        content,
        preview,
        instruction_files: None,
    }
}
