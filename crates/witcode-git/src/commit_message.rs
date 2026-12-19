//! Commit message generation pipeline (mirrors upstream
//! `gitCommitMessageGenerator.ts` and `commitMessageFileScope.ts`).
//!
//! The git-side logic (file scope filtering, diff collection, prompt
//! construction, Conventional Commit validation) is implemented natively.
//! The actual model call is provided by the host through
//! [`CommitMessageCurrentModelProvider`] / [`CommitMessageTextGenerator`],
//! wired together by [`GitCommitMessageGenerator`].

use std::collections::HashSet;
use std::sync::Arc;

use witcode_rpc::{BoxFuture, Error};

use crate::config::{
    is_absolute_path_str, normalize_git_path, normalize_workspace_in_repo_path, relative_path_posix,
};
use crate::types::{
    GitChangeKind, GitCommitMessageConversationContext, GitDiffResult, GitFileChange,
    GitGenerateCommitMessageResult,
};

pub const COMMIT_MESSAGE_QUERY_SOURCE: &str = "git_commit_message";
const MAX_PROMPT_FILES: usize = 20;
const MAX_DIFF_FILES: usize = 8;
const MAX_DIFF_CHARS: usize = 12_000;
const MAX_DIFF_CHARS_PER_FILE: usize = 2_000;
const MAX_CONVERSATION_CONTEXT_MESSAGES: usize = 12;
const MAX_CONVERSATION_CONTEXT_CHARS: usize = 4_000;
const MAX_CONVERSATION_CONTEXT_CHARS_PER_MESSAGE: usize = 600;
const MAX_COMMIT_MESSAGE_CHARS: usize = 1_000;
const CONVENTIONAL_COMMIT_TYPES: [&str; 11] = [
    "feat", "fix", "docs", "style", "refactor", "perf", "test", "build", "ci", "chore", "revert",
];

// ── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitMessageGenerationError {
    pub message: String,
    pub reason: String,
    pub detail: Option<String>,
}

impl CommitMessageGenerationError {
    pub fn new(
        message: impl Into<String>,
        reason: impl Into<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            message: message.into(),
            reason: reason.into(),
            detail,
        }
    }

    pub fn into_rpc_error(self) -> Error {
        let mut error = Error::named("GitCommitMessageGenerationError", self.message);
        if let Some(detail) = self.detail {
            error = error.with_detail(detail);
        }
        error.with_data(serde_json::json!({ "reason": self.reason }))
    }
}

impl std::fmt::Display for CommitMessageGenerationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CommitMessageGenerationError {}

// ── Inputs / traits ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct GitCommitMessageInput {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub locale: Option<String>,
    pub branch_name: Option<String>,
    pub files: Vec<GitFileChange>,
    pub diffs: Vec<GitDiffResult>,
    pub conversation_context: Option<GitCommitMessageConversationContext>,
}

/// Host-provided commit message generator (usually built from
/// [`GitCommitMessageGenerator`]).
pub trait CommitMessageGenerator: Send + Sync + 'static {
    fn generate<'a>(
        &'a self,
        input: GitCommitMessageInput,
    ) -> BoxFuture<'a, Result<GitGenerateCommitMessageResult, CommitMessageGenerationError>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommitMessageModelSelection {
    pub provider_id: String,
    pub model_id: String,
    pub options: Option<serde_json::Value>,
}

pub struct CommitMessageTextParams {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub selection: CommitMessageModelSelection,
    pub prompt: String,
    pub query_source: String,
}

pub trait CommitMessageCurrentModelProvider: Send + Sync + 'static {
    fn read_current_model<'a>(
        &'a self,
        workspace_path: &'a str,
        workspace_identity: Option<&'a str>,
    ) -> BoxFuture<'a, Option<CommitMessageModelSelection>>;
}

pub trait CommitMessageTextGenerator: Send + Sync + 'static {
    fn generate_text<'a>(
        &'a self,
        params: CommitMessageTextParams,
    ) -> BoxFuture<'a, Result<String, String>>;
}

/// Default generator implementation: reads the current model selection,
/// builds the upstream prompt, invokes the text generator and validates the
/// returned Conventional Commit message.
pub struct GitCommitMessageGenerator {
    current_model_provider: Arc<dyn CommitMessageCurrentModelProvider>,
    text_generator: Arc<dyn CommitMessageTextGenerator>,
}

impl GitCommitMessageGenerator {
    pub fn new(
        current_model_provider: Arc<dyn CommitMessageCurrentModelProvider>,
        text_generator: Arc<dyn CommitMessageTextGenerator>,
    ) -> Self {
        Self {
            current_model_provider,
            text_generator,
        }
    }
}

fn resolve_current_model(
    current: Option<CommitMessageModelSelection>,
) -> Result<CommitMessageModelSelection, CommitMessageGenerationError> {
    let Some(current) = current else {
        return Err(CommitMessageGenerationError::new(
            "未读取到当前模型。",
            "model-unavailable",
            None,
        ));
    };
    let provider_id = current.provider_id.trim();
    let model_id = current.model_id.trim();
    if provider_id.is_empty() || model_id.is_empty() {
        return Err(CommitMessageGenerationError::new(
            "未读取到当前模型。",
            "model-unavailable",
            None,
        ));
    }
    Ok(CommitMessageModelSelection {
        provider_id: provider_id.to_owned(),
        model_id: model_id.to_owned(),
        options: current.options,
    })
}

impl CommitMessageGenerator for GitCommitMessageGenerator {
    fn generate<'a>(
        &'a self,
        input: GitCommitMessageInput,
    ) -> BoxFuture<'a, Result<GitGenerateCommitMessageResult, CommitMessageGenerationError>> {
        Box::pin(async move {
            let current = self
                .current_model_provider
                .read_current_model(&input.workspace_path, input.workspace_identity.as_deref())
                .await;
            let selection = resolve_current_model(current)?;
            let prompt = build_git_commit_message_generation_prompt(
                input.branch_name.as_deref(),
                input.locale.as_deref(),
                &input.files,
                &input.diffs,
                input.conversation_context.as_ref(),
            );
            let generated = self
                .text_generator
                .generate_text(CommitMessageTextParams {
                    workspace_path: input.workspace_path.clone(),
                    workspace_identity: input.workspace_identity.clone(),
                    selection: selection.clone(),
                    prompt,
                    query_source: COMMIT_MESSAGE_QUERY_SOURCE.to_owned(),
                })
                .await;
            let raw_message = match generated {
                Ok(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        return Err(CommitMessageGenerationError::new(
                            "模型请求失败。",
                            "request-failed",
                            Some("模型响应缺少文本内容。".to_owned()),
                        ));
                    }
                    trimmed.to_owned()
                }
                Err(error) => {
                    return Err(CommitMessageGenerationError::new(
                        "模型请求失败。",
                        "request-failed",
                        Some(error),
                    ));
                }
            };
            let message = match validate_generated_git_commit_message(&raw_message) {
                Ok(message) => message,
                Err(validation) => {
                    return Err(CommitMessageGenerationError::new(
                        "模型没有返回可用的 Conventional Commit 提交消息。",
                        "invalid-output",
                        validation.preview,
                    ));
                }
            };
            Ok(GitGenerateCommitMessageResult {
                message,
                provider_id: selection.provider_id,
                model: selection.model_id,
            })
        })
    }
}

// ── Current-session file scope ──────────────────────────────────────────────

fn normalize_commit_message_scope_path(path: &str) -> String {
    let normalized = normalize_git_path(path.trim());
    let without_leading = if let Some(rest) = normalized.strip_prefix("./") {
        rest.to_owned()
    } else if let Some(rest) = normalized.strip_prefix('/') {
        rest.to_owned()
    } else {
        normalized
    };
    without_leading.trim_end_matches('/').to_owned()
}

fn is_relative_path_inside_scope(path: &str) -> bool {
    let normalized = normalize_git_path(path);
    !normalized.is_empty()
        && normalized != ".."
        && !normalized.starts_with("../")
        && !is_absolute_path_str(&normalized)
}

fn add_commit_message_scope_candidate(scope: &mut HashSet<String>, path: &str) {
    let normalized = normalize_commit_message_scope_path(path);
    if !normalized.is_empty() {
        scope.insert(normalized);
    }
}

fn build_commit_message_file_scope(
    workspace_path: &str,
    repo_root: &str,
    workspace_in_repo_path: &str,
    current_session_file_paths: Option<&[String]>,
) -> Option<HashSet<String>> {
    let source_paths: Vec<String> = current_session_file_paths?
        .iter()
        .map(|path| path.trim().to_owned())
        .filter(|path| !path.is_empty())
        .collect();
    if source_paths.is_empty() {
        return None;
    }

    let mut scope: HashSet<String> = HashSet::new();
    let normalized_workspace_in_repo_path =
        normalize_workspace_in_repo_path(workspace_in_repo_path);

    for path in &source_paths {
        add_commit_message_scope_candidate(&mut scope, path);

        if is_absolute_path_str(path) {
            let repo_relative_path = relative_path_posix(repo_root, path);
            if is_relative_path_inside_scope(&repo_relative_path) {
                add_commit_message_scope_candidate(&mut scope, &repo_relative_path);
            }
            let workspace_relative_path = relative_path_posix(workspace_path, path);
            if is_relative_path_inside_scope(&workspace_relative_path) {
                add_commit_message_scope_candidate(&mut scope, &workspace_relative_path);
            }
            continue;
        }

        let normalized_path = normalize_commit_message_scope_path(path);
        if normalized_workspace_in_repo_path != "."
            && !normalized_path.starts_with(&format!("{normalized_workspace_in_repo_path}/"))
        {
            add_commit_message_scope_candidate(
                &mut scope,
                &format!("{normalized_workspace_in_repo_path}/{normalized_path}"),
            );
        }
    }

    if scope.is_empty() {
        None
    } else {
        Some(scope)
    }
}

fn is_commit_message_file_in_scope(file: &GitFileChange, scope: &Option<HashSet<String>>) -> bool {
    let Some(scope) = scope else {
        return true;
    };
    [
        &file.path,
        &file.repo_relative_path,
        &file.workspace_relative_path,
    ]
    .iter()
    .any(|path| scope.contains(&normalize_commit_message_scope_path(path)))
}

/// Filters changed files down to the current session file scope when one is
/// provided (mirrors `filterCommitMessageFilesByCurrentSession`).
pub fn filter_commit_message_files_by_current_session(
    files: &[GitFileChange],
    workspace_path: &str,
    repo_root: &str,
    workspace_in_repo_path: &str,
    current_session_file_paths: Option<&[String]>,
) -> Vec<GitFileChange> {
    let scope = build_commit_message_file_scope(
        workspace_path,
        repo_root,
        workspace_in_repo_path,
        current_session_file_paths,
    );
    files
        .iter()
        .filter(|file| is_commit_message_file_in_scope(file, &scope))
        .cloned()
        .collect()
}

// ── Prompt builder ──────────────────────────────────────────────────────────

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn utf16_slice(text: &str, offset: usize, length: usize) -> String {
    if length == 0 {
        return String::new();
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    if offset >= units.len() {
        return String::new();
    }
    let end = offset.saturating_add(length).min(units.len());
    String::from_utf16_lossy(&units[offset..end])
}

fn clip_text(value: &str, max_chars: usize, marker: &str) -> String {
    if utf16_len(value) <= max_chars {
        return value.to_owned();
    }
    let keep = max_chars.saturating_sub(marker.len()).saturating_sub(1);
    let head = utf16_slice(value, 0, keep);
    format!("{}\n{}", head.trim_end(), marker)
}

fn change_kind_name(kind: GitChangeKind) -> &'static str {
    match kind {
        GitChangeKind::Modified => "modified",
        GitChangeKind::Added => "added",
        GitChangeKind::Deleted => "deleted",
        GitChangeKind::Renamed => "renamed",
    }
}

fn resolve_commit_message_language(locale: Option<&str>) -> &'static str {
    let candidate = locale.map(str::to_owned).or_else(read_runtime_locale);
    match candidate {
        Some(value) if value.to_lowercase().starts_with("zh") => "Chinese",
        _ => "English",
    }
}

fn read_runtime_locale() -> Option<String> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn normalize_conversation_context_text(value: &str) -> String {
    let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
    let stripped_lines: Vec<String> = normalized
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']).to_owned())
        .collect();
    let joined = stripped_lines.join("\n");

    let mut collapsed = String::with_capacity(joined.len());
    let mut newline_run = 0usize;
    for character in joined.chars() {
        if character == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                collapsed.push('\n');
            }
        } else {
            newline_run = 0;
            collapsed.push(character);
        }
    }
    collapsed.trim().to_owned()
}

fn build_diff_summary(diffs: &[GitDiffResult]) -> String {
    let mut total_chars = 0usize;
    let mut chunks: Vec<String> = Vec::new();
    for diff in diffs.iter().take(MAX_DIFF_FILES) {
        let header = format!("--- {}", diff.path);
        let body = diff
            .patch
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                diff.summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or("(diff unavailable)");
        let remaining_chars = MAX_DIFF_CHARS.saturating_sub(total_chars);
        if remaining_chars == 0 {
            break;
        }
        let clipped_body = clip_text(
            body,
            MAX_DIFF_CHARS_PER_FILE.min(remaining_chars),
            "...diff truncated...",
        );
        let chunk = format!("{header}\n{clipped_body}");
        total_chars += utf16_len(&chunk);
        chunks.push(chunk);
    }
    chunks.join("\n\n")
}

fn build_conversation_context_summary(
    context: Option<&GitCommitMessageConversationContext>,
) -> String {
    let Some(context) = context else {
        return String::new();
    };
    let messages = &context.messages;
    if messages.is_empty() {
        return String::new();
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let declared_omitted = context.omitted_message_count.unwrap_or(0).max(0) as usize;
    let omitted_message_count = declared_omitted
        + messages
            .len()
            .saturating_sub(MAX_CONVERSATION_CONTEXT_MESSAGES);
    if omitted_message_count > 0 {
        chunks.push(format!(
            "- {omitted_message_count} earlier messages omitted"
        ));
    }

    let start = messages
        .len()
        .saturating_sub(MAX_CONVERSATION_CONTEXT_MESSAGES);
    for message in &messages[start..] {
        let content = normalize_conversation_context_text(&message.content);
        if content.is_empty() {
            continue;
        }
        let role = if message.role == "assistant" {
            "Assistant"
        } else {
            "User"
        };
        let clipped_content = clip_text(
            &content,
            MAX_CONVERSATION_CONTEXT_CHARS_PER_MESSAGE,
            "...message truncated...",
        );
        let next_chunk = format!("{role}: {clipped_content}");
        let remaining_chars = MAX_CONVERSATION_CONTEXT_CHARS.saturating_sub(total_chars);
        if remaining_chars == 0 {
            break;
        }
        let clipped_chunk = clip_text(&next_chunk, remaining_chars, "...conversation truncated...");
        total_chars += utf16_len(&clipped_chunk) + 1;
        chunks.push(clipped_chunk);
    }
    chunks.join("\n")
}

/// Builds the exact prompt used by upstream `GitCommitMessageGenerator`.
pub fn build_git_commit_message_generation_prompt(
    branch_name: Option<&str>,
    locale: Option<&str>,
    files: &[GitFileChange],
    diffs: &[GitDiffResult],
    conversation_context: Option<&GitCommitMessageConversationContext>,
) -> String {
    let normalized_branch_name = branch_name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("(detached or unknown)");
    let language = resolve_commit_message_language(locale);
    let visible_files = &files[..files.len().min(MAX_PROMPT_FILES)];
    let omitted_file_count = files.len().saturating_sub(visible_files.len());
    let file_summary = visible_files
        .iter()
        .map(|file| {
            format!(
                "- {} {} (+{}/-{})",
                change_kind_name(file.kind),
                file.repo_relative_path,
                file.added,
                file.removed
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let diff_summary = build_diff_summary(diffs);
    let conversation_summary = build_conversation_context_summary(conversation_context);
    let omitted_line = if omitted_file_count > 0 {
        format!("- ... {omitted_file_count} more files")
    } else {
        String::new()
    };

    let lines = [
        "Write exactly one Git commit message for the workspace changes below.".to_owned(),
        "Return only the commit message text.".to_owned(),
        String::new(),
        "Hard requirements:".to_owned(),
        "- The first line must be a valid Conventional Commit subject.".to_owned(),
        "- Use one of: feat, fix, docs, style, refactor, perf, test, build, ci, chore, revert."
            .to_owned(),
        "- Keep the Conventional Commit type and optional scope in English.".to_owned(),
        "- Write the subject and any body in the current language.".to_owned(),
        "- Keep the subject under 72 characters.".to_owned(),
        "- Use the current session conversation context only to infer user intent.".to_owned(),
        "- Do not mention the conversation, chat, prompt, or user request explicitly.".to_owned(),
        "- Do not explain your reasoning.".to_owned(),
        "- Do not repeat these instructions.".to_owned(),
        String::new(),
        format!("Current branch: {normalized_branch_name}"),
        format!("Current language: {language}"),
        String::new(),
        "Current session conversation context:".to_owned(),
        if conversation_summary.is_empty() {
            "(not provided)".to_owned()
        } else {
            conversation_summary
        },
        String::new(),
        "Changed files:".to_owned(),
        if file_summary.is_empty() {
            "- (no file summary available)".to_owned()
        } else {
            file_summary
        },
        omitted_line,
        String::new(),
        "Diff excerpts:".to_owned(),
        if diff_summary.is_empty() {
            "(diff unavailable; infer only from the changed file summary)".to_owned()
        } else {
            diff_summary
        },
    ];
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

// ── Validation ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitMessageValidationError {
    pub reason: &'static str,
    pub preview: Option<String>,
}

fn strip_code_fence(value: &str) -> Option<String> {
    let inner = value.strip_prefix("```")?.strip_suffix("```")?;
    let token_len: usize = inner
        .chars()
        .take_while(|character| {
            character.is_ascii_alphanumeric() || *character == '_' || *character == '-'
        })
        .map(char::len_utf8)
        .sum();
    let content = if token_len > 0 {
        &inner[token_len..]
    } else {
        inner
    };
    Some(content.trim().to_owned())
}

fn strip_generated_commit_message_decorations(value: &str) -> String {
    let trimmed = value.trim();
    let fenced = strip_code_fence(trimmed);
    let without_fence = fenced.as_deref().unwrap_or(trimmed);
    let without_prefix = if without_fence
        .to_ascii_lowercase()
        .starts_with("commit message:")
    {
        &without_fence["commit message:".len()..]
    } else {
        without_fence
    }
    .trim();

    let mut chars = without_prefix.chars();
    let first = chars.next();
    let last = without_prefix.chars().last();
    if let (Some(first), Some(last)) = (first, last) {
        if (first == '"' || first == '\'') && first == last {
            if without_prefix.len() < first.len_utf8() * 2 {
                return String::new();
            }
            return without_prefix[first.len_utf8()..without_prefix.len() - last.len_utf8()]
                .to_owned();
        }
    }
    without_prefix.to_owned()
}

fn is_conventional_commit_subject(subject: &str) -> bool {
    if subject.contains('\n') {
        return false;
    }
    for commit_type in CONVENTIONAL_COMMIT_TYPES {
        let Some(mut rest) = subject.strip_prefix(commit_type) else {
            continue;
        };
        if let Some(after_open) = rest.strip_prefix('(') {
            let Some(close_index) = after_open.find(')') else {
                return false;
            };
            if close_index == 0 {
                return false;
            }
            rest = &after_open[close_index + 1..];
        }
        if let Some(after_bang) = rest.strip_prefix('!') {
            rest = after_bang;
        }
        let Some(content) = rest.strip_prefix(": ") else {
            return false;
        };
        let content_len = utf16_len(content);
        return (1..=100).contains(&content_len);
    }
    false
}

/// Strips decorations and validates the first line as a Conventional Commit
/// subject (mirrors upstream `validateGeneratedGitCommitMessage`).
pub fn validate_generated_git_commit_message(
    raw_message: &str,
) -> Result<String, CommitMessageValidationError> {
    let stripped = strip_generated_commit_message_decorations(raw_message);
    let clamped = utf16_slice(stripped.trim(), 0, MAX_COMMIT_MESSAGE_CHARS);
    let message = clamped.trim().to_owned();
    if message.is_empty() {
        return Err(CommitMessageValidationError {
            reason: "empty",
            preview: None,
        });
    }
    let subject = message.split('\n').next().unwrap_or("").trim().to_owned();
    if !is_conventional_commit_subject(&subject) {
        return Err(CommitMessageValidationError {
            reason: "invalid",
            preview: Some(if subject.is_empty() {
                utf16_slice(&message, 0, 120)
            } else {
                subject
            }),
        });
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_conventional_commit_messages() {
        assert_eq!(
            validate_generated_git_commit_message("feat(git): add checkpoint support"),
            Ok("feat(git): add checkpoint support".to_owned())
        );
        assert_eq!(
            validate_generated_git_commit_message("fix!: breaking change\n\nbody"),
            Ok("fix!: breaking change\n\nbody".to_owned())
        );
        assert!(validate_generated_git_commit_message("update things").is_err());
        assert!(validate_generated_git_commit_message("").is_err());
        assert_eq!(
            validate_generated_git_commit_message("```text\nfeat: fenced message\n```"),
            Ok("feat: fenced message".to_owned())
        );
        assert_eq!(
            validate_generated_git_commit_message("Commit message: \"docs: quoted\""),
            Ok("docs: quoted".to_owned())
        );
        let long_subject = format!("feat: {}", "a".repeat(101));
        assert!(validate_generated_git_commit_message(&long_subject).is_err());
    }

    #[test]
    fn builds_prompt_with_files_and_diffs() {
        let file = GitFileChange {
            path: "/repo/a.txt".to_owned(),
            repo_relative_path: "a.txt".to_owned(),
            workspace_relative_path: "a.txt".to_owned(),
            x: None,
            y: None,
            kind: GitChangeKind::Modified,
            section: crate::types::GitChangeSectionId::Unstaged,
            added: 2,
            removed: 1,
            is_staged: false,
            is_untracked: false,
            is_conflicted: false,
        };
        let diff = GitDiffResult {
            path: "/repo/a.txt".to_owned(),
            availability: crate::types::GitDiffAvailability::Patch,
            patch: Some("@@ -1 +1 @@\n-old\n+new".to_owned()),
            before_content: None,
            after_content: None,
            summary: None,
        };
        let prompt = build_git_commit_message_generation_prompt(
            Some("main"),
            Some("zh-CN"),
            &[file],
            &[diff],
            None,
        );
        assert!(prompt.contains("Current branch: main"));
        assert!(prompt.contains("Current language: Chinese"));
        assert!(prompt.contains("- modified a.txt (+2/-1)"));
        assert!(prompt.contains("@@ -1 +1 @@"));
        assert!(prompt.contains("Current session conversation context:\n(not provided)"));
    }
}
