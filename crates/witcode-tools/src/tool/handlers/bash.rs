//! Bash / shell execution tool (non-interactive foreground only).
//! Ported from `core/src/tool/handlers/bash.ts` and `bash-semantics.ts` for the
//! permission/approval layer and non-interactive execution. PTY interaction and
//! background lifecycles are intentionally not implemented (fail-closed).

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::permission::rule_matching::wildcard_matches;
use crate::permission::service::ToolPermissionRulePolicy;
use crate::tool::context::{
    detect_shell_selection_from_env, ShellDialect, ToolContext, ToolRuntimeContext,
    ToolValidationContext,
};
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    CollaborationMode, DenyPriority, PermissionRuleBehavior, PermissionRuleValue, PermissionUpdate,
    RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionCapabilityPatch, ToolPermissionSpec,
    ToolRuntimePermissionCapability,
};

use super::bash_cmd_readonly::{is_cmd_shell_read_only_command, CmdReadonlyCommandContext};
use super::bash_parser::{
    analyze_bash_command, is_bash_command_permission_safe, BashCommandAnalysis,
};
use super::bash_readonly::{is_runtime_read_only_bash_command, BashReadonlyRuntimeContext};

pub const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;
pub const MAX_BASH_TIMEOUT_MS: u64 = 600_000;
const MAX_INLINE_OUTPUT_BYTES: usize = 30_000;

#[derive(Debug, Clone)]
pub struct BashInput {
    pub command: String,
    pub timeout: Option<f64>,
    pub description: Option<String>,
    pub run_in_background: bool,
    pub dangerously_disable_sandbox: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashOutput {
    pub stdout: String,
    pub stderr: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_bytes: Option<usize>,
    pub interrupted: bool,
    pub is_image: bool,
    pub no_output_expected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dangerously_disable_sandbox: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_code_interpretation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_task_id: Option<String>,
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

fn parse_semantic_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
        }
        _ => None,
    }
}

/// Strictly parse the Bash tool input with upstream semantic coercion.
pub fn parse_bash_input(input: &Value) -> Result<BashInput, String> {
    let Some(object) = input.as_object() else {
        return Err("Bash input must be an object".to_string());
    };
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "command"
                | "timeout"
                | "description"
                | "run_in_background"
                | "dangerouslyDisableSandbox"
        ) {
            return Err(format!("Unknown Bash input field: {key}"));
        }
    }
    let Some(command) = object.get("command") else {
        return Err("Bash input requires a string `command` field".to_string());
    };
    let Some(command) = command.as_str() else {
        return Err("`command` must be a string".to_string());
    };
    let timeout = match object.get("timeout") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let parsed = parse_semantic_number(value)
                .ok_or_else(|| "`timeout` must be a finite number of milliseconds".to_string())?;
            if parsed < 0.0 {
                return Err("`timeout` must not be negative".to_string());
            }
            Some(parsed)
        }
    };
    let description = match object.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("`description` must be a string".to_string()),
    };
    let run_in_background = match object.get("run_in_background") {
        None | Some(Value::Null) => false,
        Some(value) => parse_semantic_bool(value)
            .ok_or_else(|| "`run_in_background` must be a boolean".to_string())?,
    };
    let dangerously_disable_sandbox = match object.get("dangerouslyDisableSandbox") {
        None | Some(Value::Null) => false,
        Some(value) => parse_semantic_bool(value)
            .ok_or_else(|| "`dangerouslyDisableSandbox` must be a boolean".to_string())?,
    };
    Ok(BashInput {
        command: command.to_string(),
        timeout,
        description,
        run_in_background,
        dangerously_disable_sandbox,
    })
}

pub fn resolve_bash_timeout_ms(input_timeout_ms: Option<f64>, max_ms: u64) -> u64 {
    let default_or_input = match input_timeout_ms {
        Some(value) if value > 0.0 => value,
        _ => DEFAULT_BASH_TIMEOUT_MS as f64,
    };
    default_or_input.min(max_ms as f64).max(0.0) as u64
}

pub fn format_bash_timeout_duration(ms: u64) -> String {
    if ms < 60_000 {
        if ms == 0 {
            return "0s".to_string();
        }
        if ms < 1 {
            return "0.0s".to_string();
        }
        return format!("{}s", ms / 1000);
    }
    let days = ms / 86_400_000;
    let mut hours = (ms % 86_400_000) / 3_600_000;
    let mut minutes = (ms % 3_600_000) / 60_000;
    let mut seconds = ((ms % 60_000) as f64 / 1000.0).round() as u64;
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 || hours > 0 || days > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

fn readonly_runtime_context(
    runtime_ctx: Option<&ToolRuntimeContext>,
) -> BashReadonlyRuntimeContext {
    BashReadonlyRuntimeContext {
        working_directory: runtime_ctx
            .and_then(|ctx| ctx.working_directory.as_ref())
            .map(|path| path.to_string_lossy().to_string()),
        workspace_root: runtime_ctx
            .and_then(|ctx| ctx.workspace_root.as_ref())
            .map(|path| path.to_string_lossy().to_string()),
    }
}

/// Whether the command is provably read-only in the runtime shell context.
pub fn bash_command_is_runtime_read_only(
    command: &str,
    runtime_ctx: Option<&ToolRuntimeContext>,
) -> bool {
    if command.trim().is_empty() {
        return false;
    }
    let dialect = runtime_ctx
        .and_then(|ctx| ctx.bash_shell_selection.as_ref())
        .map(|selection| selection.dialect);
    // PowerShell can execute arbitrary cmdlets/expressions for any command
    // string, so no command under this dialect is provably read-only.
    if matches!(dialect, Some(ShellDialect::PowerShell)) {
        return false;
    }
    if matches!(
        dialect,
        Some(ShellDialect::Cmd) | Some(ShellDialect::LegacyShell)
    ) {
        let selection = runtime_ctx.and_then(|ctx| ctx.bash_shell_selection.as_ref());
        let working_directory = runtime_ctx
            .and_then(|ctx| ctx.working_directory.as_ref())
            .map(|path| path.to_string_lossy().to_string());
        let workspace_root = runtime_ctx
            .and_then(|ctx| ctx.workspace_root.as_ref())
            .map(|path| path.to_string_lossy().to_string());
        let context = CmdReadonlyCommandContext {
            shell_selection: selection,
            working_directory: working_directory.as_deref(),
            workspace_root: workspace_root.as_deref(),
        };
        let host = runtime_ctx.map(|ctx| &ctx.cmd_host);
        return is_cmd_shell_read_only_command(command, Some(&context), host);
    }
    let context = readonly_runtime_context(runtime_ctx);
    is_runtime_read_only_bash_command(command, Some(&context))
}

fn readonly_capability() -> ToolRuntimePermissionCapability {
    let patch = ToolPermissionCapabilityPatch {
        needs_approval: Some(false),
        risk_level: Some(RiskLevel::Low),
        side_effect_scope: Some(SideEffectScope::None),
        always_ask: None,
        permission: None,
        reason: None,
        confirmation_handled_by_tool: None,
    };
    ToolRuntimePermissionCapability {
        user_approval_rule: None,
        allowed_in_plan_mode: None,
        destructive: Some(false),
        needs_approval: Some(false),
        read_only: Some(true),
        requires_user_interaction: None,
        risk_level: Some(RiskLevel::Low),
        side_effect_scope: Some(SideEffectScope::None),
        permission: Some(patch),
    }
}

/// Runtime permission capability for Bash (upstream `resolveBashPermissionCapability`).
///
/// Guarded mode fail-closed deviation: the upstream dangerous-command matcher
/// (`guarded/*.ts`) is not yet ported. Every non-read-only command in guarded
/// mode therefore receives a single-use user approval rule instead of being
/// silently allowed by the guarded/YOLO branch. Read-only commands keep the
/// read-only capability. This only tightens approvals, never weakens them.
pub fn resolve_bash_permission_capability(
    input: &Value,
    runtime_ctx: &ToolRuntimeContext,
) -> Option<ToolRuntimePermissionCapability> {
    let command = input.get("command")?.as_str()?;
    let read_only = bash_command_is_runtime_read_only(command, Some(runtime_ctx));
    if runtime_ctx.mode == CollaborationMode::Guarded && !read_only {
        return Some(ToolRuntimePermissionCapability {
            user_approval_rule: Some("safety.bash.guarded-review".to_string()),
            ..Default::default()
        });
    }
    if !read_only {
        return None;
    }
    Some(readonly_capability())
}

struct BashRulePolicy {
    exact_commands: Vec<String>,
    all_subject_groups: Vec<Vec<String>>,
    required_subject_groups: Vec<Vec<String>>,
    safe: bool,
    allow_parsed_rules: bool,
    suggested: Vec<PermissionUpdate>,
}

fn invoke_subject(invocation: &super::bash_parser::BashCommandInvocation) -> String {
    let mut parts: Vec<String> = Vec::new();
    for assignment in &invocation.env_assignments {
        if let (Some(name), Some(value)) = (&assignment.name, &assignment.value) {
            parts.push(format!("{name}={value}"));
        }
    }
    parts.extend(invocation.argv.iter().cloned());
    parts.join(" ")
}

fn is_safe_for_prefix(analysis: &BashCommandAnalysis) -> bool {
    is_bash_command_permission_safe(analysis)
        && !analysis.has_redirects
        && !analysis.commands.is_empty()
        && analysis.commands.iter().all(|invocation| {
            !invocation.has_redirects
                && !invocation.has_dynamic_words
                && invocation
                    .env_assignments
                    .iter()
                    .all(|assignment| assignment.name.is_some() && assignment.value.is_some())
        })
}

fn build_bash_rule_policy(
    command: &str,
    runtime_ctx: Option<&ToolRuntimeContext>,
) -> Arc<dyn ToolPermissionRulePolicy> {
    let raw_command = command.trim().to_string();
    let exact_commands = if command == raw_command {
        vec![raw_command.clone()]
    } else {
        vec![command.to_string(), raw_command.clone()]
    };
    let analysis = analyze_bash_command(command);
    let safe = is_safe_for_prefix(&analysis);
    let dialect = runtime_ctx
        .and_then(|ctx| ctx.bash_shell_selection.as_ref())
        .map(|selection| selection.dialect);
    let allow_parsed_rules = !matches!(
        dialect,
        Some(ShellDialect::Cmd) | Some(ShellDialect::LegacyShell) | Some(ShellDialect::PowerShell)
    );
    let all_subject_groups: Vec<Vec<String>> = if safe {
        analysis
            .commands
            .iter()
            .map(|invocation| vec![invoke_subject(invocation)])
            .collect()
    } else {
        Vec::new()
    };
    let required_subject_groups: Vec<Vec<String>> = if safe {
        analysis
            .commands
            .iter()
            .filter(|invocation| {
                !bash_command_is_runtime_read_only(&invocation.command_text, runtime_ctx)
            })
            .map(|invocation| vec![invoke_subject(invocation)])
            .collect()
    } else {
        Vec::new()
    };
    let suggested = if raw_command.is_empty() {
        Vec::new()
    } else {
        vec![PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue {
                tool_name: "Bash".to_string(),
                rule_content: Some(raw_command),
            }],
        }]
    };
    Arc::new(BashRulePolicy {
        exact_commands,
        all_subject_groups,
        required_subject_groups,
        safe,
        allow_parsed_rules,
        suggested,
    })
}

fn matches_invocation_rule(subject: &str, rule_content: Option<&str>) -> bool {
    let Some(rule_content) = rule_content else {
        return true;
    };
    if let Some(prefix) = rule_content.strip_suffix(":*") {
        return subject == prefix
            || subject.starts_with(&format!("{prefix} "))
            || subject.starts_with(&format!("{prefix}\t"));
    }
    if rule_content.contains('*') {
        return wildcard_matches(rule_content, subject);
    }
    subject == rule_content
}

impl ToolPermissionRulePolicy for BashRulePolicy {
    fn evaluate_rules(
        &self,
        behavior: PermissionRuleBehavior,
        rules: &[PermissionRuleValue],
    ) -> bool {
        if rules
            .iter()
            .any(|rule| rule.rule_content.as_deref().unwrap_or("").is_empty())
        {
            return true;
        }
        if self.exact_commands.iter().any(|command| {
            !command.is_empty()
                && rules
                    .iter()
                    .any(|rule| rule.rule_content.as_deref() == Some(command.as_str()))
        }) {
            return true;
        }
        let safe =
            self.safe && (behavior != PermissionRuleBehavior::Allow || self.allow_parsed_rules);
        if !safe {
            return false;
        }
        let subject_groups = if behavior == PermissionRuleBehavior::Allow {
            &self.required_subject_groups
        } else {
            &self.all_subject_groups
        };
        if subject_groups.is_empty() {
            return false;
        }
        let group_matches = |subjects: &Vec<String>| {
            subjects.iter().any(|subject| {
                rules
                    .iter()
                    .any(|rule| matches_invocation_rule(subject, rule.rule_content.as_deref()))
            })
        };
        if behavior != PermissionRuleBehavior::Allow {
            return subject_groups.iter().any(group_matches);
        }
        subject_groups.iter().all(group_matches)
    }

    fn suggested_permission_updates(&self) -> Vec<PermissionUpdate> {
        self.suggested.clone()
    }
}

pub fn resolve_bash_permission_rule_policy(
    input: &Value,
    runtime_ctx: &ToolRuntimeContext,
) -> Option<Arc<dyn ToolPermissionRulePolicy>> {
    let command = input.get("command")?.as_str()?;
    Some(build_bash_rule_policy(command, Some(runtime_ctx)))
}

fn validate_bash_input(
    input: &Value,
    ctx: &ToolValidationContext,
) -> Result<(), ToolHandlerFailure> {
    let parsed = parse_bash_input(input).map_err(|message| ToolHandlerFailure::new(1, message))?;
    if parsed.run_in_background && !ctx.allow_background_bash {
        return Err(ToolHandlerFailure::new(
            1,
            "ExecutionPort does not support the Bash background lifecycle",
        ));
    }
    Ok(())
}

fn is_silent_bash_command(command: &str) -> bool {
    const SILENT: &[&str] = &[
        "cd", "chgrp", "chmod", "chown", "cp", "export", "ln", "mkdir", "mv", "rm", "rmdir",
        "touch", "unset", "wait",
    ];
    let analysis = analyze_bash_command(command);
    if !is_bash_command_permission_safe(&analysis) || analysis.commands.is_empty() {
        return false;
    }
    let mut has_non_fallback = false;
    for part in &analysis.commands {
        if part.name.is_empty() {
            continue;
        }
        if part.operator_before == Some(super::bash_parser::BashCommandOperator::Or)
            && matches!(
                part.name.as_str(),
                "" | ":" | "echo" | "false" | "printf" | "true"
            )
        {
            continue;
        }
        has_non_fallback = true;
        if !SILENT.contains(&part.name.as_str()) {
            return false;
        }
    }
    has_non_fallback
}

fn interpret_return_code(
    command: &str,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Option<String> {
    let code = exit_code?;
    if code == 0 {
        return None;
    }
    let name = command.split_whitespace().next().unwrap_or("");
    if code == 1 && stdout.is_empty() && stderr.is_empty() {
        if matches!(name, "grep" | "egrep" | "fgrep" | "rg") {
            return Some("No matches found".to_string());
        }
        if name == "diff" {
            return Some("Files differ".to_string());
        }
        if matches!(name, "test" | "[") {
            return Some("Condition is false".to_string());
        }
    }
    if code == 2 && name == "ls" {
        return Some("Some directories were inaccessible".to_string());
    }
    None
}

fn truncate_utf8(bytes: &[u8], max_bytes: usize) -> (String, bool) {
    if bytes.len() <= max_bytes {
        return (String::from_utf8_lossy(bytes).to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    let mut text = String::from_utf8_lossy(&bytes[..end]).to_string();
    text.push_str("\n[output truncated]");
    (text, true)
}

async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> Vec<u8> {
    let mut buffer = Vec::new();
    let _ = reader.read_to_end(&mut buffer).await;
    buffer
}

async fn collect_pipe(task: tokio::task::JoinHandle<Vec<u8>>) -> Vec<u8> {
    match tokio::time::timeout(Duration::from_millis(2000), task).await {
        Ok(Ok(bytes)) => bytes,
        _ => Vec::new(),
    }
}

fn powershell_args() -> Vec<String> {
    vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-Command".into(),
    ]
}

fn resolve_shell(context: &ToolContext) -> (String, Vec<String>) {
    match context.shell_selection.dialect {
        ShellDialect::Cmd => {
            let shell = context
                .shell_selection
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "cmd.exe".to_string());
            (shell, vec!["/d".into(), "/s".into(), "/c".into()])
        }
        ShellDialect::LegacyShell => {
            if cfg!(windows) {
                let shell = context
                    .cmd_host
                    .get_env("ComSpec")
                    .map(|s| s.to_string())
                    .or_else(|| {
                        context
                            .shell_selection
                            .path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                    })
                    .unwrap_or_else(|| "cmd.exe".to_string());
                (shell, vec!["/d".into(), "/s".into(), "/c".into()])
            } else {
                let shell = context
                    .shell_selection
                    .path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| "/bin/sh".to_string());
                (shell, vec!["-c".into()])
            }
        }
        ShellDialect::PowerShell => {
            let shell = context
                .shell_selection
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "powershell.exe".to_string());
            (shell, powershell_args())
        }
        ShellDialect::Posix | ShellDialect::GitBash => {
            if let Some(path) = &context.shell_selection.path {
                return (path.to_string_lossy().to_string(), vec!["-c".into()]);
            }
            if cfg!(windows) {
                // A Windows caller that did not populate `shell_selection` still
                // must not spawn a bare `bash` that may be missing from PATH.
                let detected = detect_shell_selection_from_env();
                return match detected.dialect {
                    ShellDialect::PowerShell => {
                        let shell = detected
                            .path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| "powershell.exe".to_string());
                        (shell, powershell_args())
                    }
                    ShellDialect::Cmd => {
                        let shell = detected
                            .path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| "cmd.exe".to_string());
                        (shell, vec!["/d".into(), "/s".into(), "/c".into()])
                    }
                    ShellDialect::LegacyShell | ShellDialect::Posix | ShellDialect::GitBash => {
                        let shell = detected
                            .path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| "bash".to_string());
                        (shell, vec!["-c".into()])
                    }
                };
            }
            ("/bin/sh".to_string(), vec!["-c".into()])
        }
    }
}

/// Kills the shell process tree on timeout, cancellation, or when the handler
/// future is dropped (for example when the executor cancels the call). On Windows
/// the shell spawns grandchildren that inherit stdout/stderr pipes, so killing only
/// the shell would leave the pipes open and hang output collection.
struct ProcessTreeGuard {
    pid: Option<u32>,
}

impl ProcessTreeGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }

    fn kill_tree(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_process_tree(pid);
        }
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_process_tree(pid);
        }
    }
}

fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let taskkill = std::env::var_os("SystemRoot")
            .map(|root| {
                std::path::PathBuf::from(root)
                    .join("System32")
                    .join("taskkill.exe")
            })
            .filter(|path| path.exists())
            .unwrap_or_else(|| std::path::PathBuf::from("taskkill.exe"));
        let _ = std::process::Command::new(taskkill)
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Windows `CREATE_NO_WINDOW` process creation flag.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns the process creation flags for the Bash tool shell child.
///
/// On Windows the tool shell is a console-subsystem program (`pwsh.exe`,
/// `powershell.exe`, `cmd.exe`, ...); the desktop host is a GUI-subsystem
/// executable, so without `CREATE_NO_WINDOW` every command would allocate a
/// visible console window.
fn bash_shell_creation_flags() -> u32 {
    #[cfg(windows)]
    {
        CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Applies the Bash tool shell creation flags to a pending spawn command.
fn apply_bash_shell_creation_flags(command: &mut tokio::process::Command) {
    let flags = bash_shell_creation_flags();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: hide the shell console window.
        command.as_std_mut().creation_flags(flags);
    }
    #[cfg(not(windows))]
    {
        let _ = (command, flags);
    }
}

async fn execute_command(
    parsed: &BashInput,
    context: &ToolContext,
    timeout_ms: u64,
) -> Result<BashOutput, ToolError> {
    let (shell, mut args) = resolve_shell(context);
    args.push(parsed.command.clone());
    let mut command = tokio::process::Command::new(&shell);
    command
        .args(&args)
        .current_dir(&context.working_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("CLAUDE_CODE_SESSION_ID", &context.session_id)
        .env("CLAUDE_SESSION_ID", &context.session_id)
        .env("CLAUDE_PROJECT_DIR", &context.workspace_root)
        .env("WITCODE_PROJECT_DIR", &context.workspace_root)
        .env("WITCODE_SESSION_ID", &context.session_id);
    let overrides = context
        .preinstalled_environment
        .child_env_overrides()
        .map_err(|error| ToolError::Core(CoreError::tool_execution(error.to_string())))?;
    command.envs(overrides);
    apply_bash_shell_creation_flags(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Ok(BashOutput {
                stdout: String::new(),
                stderr: format!("Failed to start shell `{shell}`: {error}"),
                status: "spawn_error".to_string(),
                exit_code: None,
                signal: None,
                timed_out: Some(false),
                cancelled: Some(false),
                stdout_truncated: None,
                stderr_truncated: None,
                stdout_bytes: Some(0),
                stderr_bytes: Some(0),
                interrupted: false,
                is_image: false,
                no_output_expected: false,
                dangerously_disable_sandbox: parsed.dangerously_disable_sandbox.then_some(true),
                return_code_interpretation: None,
                background_task_id: None,
            });
        }
    };
    let mut process_guard = ProcessTreeGuard::new(child.id());
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(pipe) => read_pipe(pipe).await,
            None => Vec::new(),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_pipe(pipe).await,
            None => Vec::new(),
        }
    });

    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let mut was_cancelled = false;
    let mut exit_status: Option<std::process::ExitStatus> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {}
            Err(error) => {
                process_guard.kill_tree();
                let _ = child.start_kill();
                return Err(ToolError::Core(CoreError::tool_execution(format!(
                    "Failed to wait for Bash process: {error}"
                ))));
            }
        }
        if context.cancel.is_cancelled() {
            was_cancelled = true;
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        tokio::select! {
            _ = context.cancel.cancelled() => {},
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    if timed_out || was_cancelled {
        process_guard.kill_tree();
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(2000), child.wait()).await;
    } else {
        // The direct child exited; leftover background descendants are not awaited.
        process_guard.disarm();
    }
    let stdout_bytes = collect_pipe(stdout_task).await;
    let stderr_bytes = collect_pipe(stderr_task).await;

    let stdout_total = stdout_bytes.len();
    let stderr_total = stderr_bytes.len();
    let (stdout_text, stdout_truncated) = truncate_utf8(&stdout_bytes, MAX_INLINE_OUTPUT_BYTES);
    let (mut stderr_text, stderr_truncated) = truncate_utf8(&stderr_bytes, MAX_INLINE_OUTPUT_BYTES);

    let (status, exit_code, signal, return_code_interpretation) = if timed_out {
        if stderr_text.is_empty() {
            stderr_text = format!(
                "Command timed out after {}",
                format_bash_timeout_duration(timeout_ms)
            );
        }
        ("timed_out".to_string(), None, None, None)
    } else if was_cancelled {
        if stderr_text.is_empty() {
            stderr_text = "Command was cancelled".to_string();
        }
        ("cancelled".to_string(), None, None, None)
    } else if let Some(exit_status) = exit_status {
        let code = exit_status.code();
        let signal = {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                exit_status.signal().map(|sig| sig.to_string())
            }
            #[cfg(not(unix))]
            {
                let _ = &exit_status;
                None
            }
        };
        let status = if code == Some(0) {
            "completed"
        } else {
            "failed"
        };
        let interpretation =
            interpret_return_code(&parsed.command, code, &stdout_text, &stderr_text);
        (status.to_string(), code, signal, interpretation)
    } else {
        ("failed".to_string(), None, None, None)
    };
    let interrupted = timed_out || was_cancelled;
    Ok(BashOutput {
        stdout: stdout_text,
        stderr: stderr_text,
        status,
        exit_code,
        signal,
        timed_out: Some(timed_out),
        cancelled: Some(was_cancelled),
        stdout_truncated: Some(stdout_truncated),
        stderr_truncated: Some(stderr_truncated),
        stdout_bytes: Some(stdout_total),
        stderr_bytes: Some(stderr_total),
        interrupted,
        is_image: false,
        no_output_expected: is_silent_bash_command(&parsed.command),
        dangerously_disable_sandbox: parsed.dangerously_disable_sandbox.then_some(true),
        return_code_interpretation,
        background_task_id: None,
    })
}

fn execute_background_command(
    parsed: &BashInput,
    context: &ToolContext,
) -> Result<BashOutput, ToolError> {
    let Some(manager) = context.ports.background_tasks.clone() else {
        return Err(ToolError::Core(
            CoreError::new(
                CoreErrorType::ConfigurationError,
                "ExecutionPort does not support the Bash background lifecycle",
            )
            .code("bash_background_unsupported"),
        ));
    };
    let (shell, mut args) = resolve_shell(context);
    args.push(parsed.command.clone());
    let mut env = vec![
        (
            "CLAUDE_CODE_SESSION_ID".to_string(),
            context.session_id.clone(),
        ),
        ("CLAUDE_SESSION_ID".to_string(), context.session_id.clone()),
        (
            "CLAUDE_PROJECT_DIR".to_string(),
            context.workspace_root.to_string_lossy().to_string(),
        ),
        (
            "WITCODE_PROJECT_DIR".to_string(),
            context.workspace_root.to_string_lossy().to_string(),
        ),
        ("WITCODE_SESSION_ID".to_string(), context.session_id.clone()),
    ];
    for (key, value) in context
        .preinstalled_environment
        .child_env_overrides()
        .map_err(|error| ToolError::Core(CoreError::tool_execution(error.to_string())))?
    {
        let value = value.to_string_lossy().into_owned();
        if let Some(existing) = env.iter_mut().find(|(candidate, _)| candidate == &key) {
            existing.1 = value;
        } else {
            env.push((key, value));
        }
    }
    let snapshot = manager
        .spawn_command(crate::tool::background::BackgroundCommandSpec {
            program: shell,
            args,
            working_directory: context.working_directory.clone(),
            env,
            command: parsed.command.clone(),
            description: parsed.description.clone(),
            task_type: "bash".to_string(),
            session_id: Some(context.session_id.clone()),
        })
        .map_err(ToolError::Core)?;
    Ok(BashOutput {
        stdout: String::new(),
        stderr: String::new(),
        status: "backgrounded".to_string(),
        exit_code: None,
        signal: None,
        timed_out: Some(false),
        cancelled: Some(false),
        stdout_truncated: None,
        stderr_truncated: None,
        stdout_bytes: Some(0),
        stderr_bytes: Some(0),
        interrupted: false,
        is_image: false,
        no_output_expected: false,
        dangerously_disable_sandbox: parsed.dangerously_disable_sandbox.then_some(true),
        return_code_interpretation: None,
        background_task_id: Some(snapshot.task_id),
    })
}

pub struct BashHandler;

#[async_trait]
impl ToolHandler for BashHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_bash_input(&input)
            .map_err(|message| ToolError::HandlerFailure(ToolHandlerFailure::new(1, message)))?;
        if parsed.command.trim().is_empty() {
            let output = BashOutput {
                stdout: String::new(),
                stderr: String::new(),
                status: "completed".to_string(),
                interrupted: false,
                is_image: false,
                no_output_expected: false,
                dangerously_disable_sandbox: parsed.dangerously_disable_sandbox.then_some(true),
                ..Default::default()
            };
            return serde_json::to_value(output)
                .map_err(|e| ToolError::Core(CoreError::tool_execution(e.to_string())));
        }
        if parsed.run_in_background {
            let output = execute_background_command(&parsed, context)?;
            return serde_json::to_value(output)
                .map_err(|e| ToolError::Core(CoreError::tool_execution(e.to_string())));
        }
        let timeout_ms = resolve_bash_timeout_ms(parsed.timeout, MAX_BASH_TIMEOUT_MS);
        let output = execute_command(&parsed, context, timeout_ms).await?;
        serde_json::to_value(output)
            .map_err(|e| ToolError::Core(CoreError::tool_execution(e.to_string())))
    }
}

fn format_bash_model_content(output: &Value) -> String {
    let stdout = output.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = output.get("stderr").and_then(Value::as_str).unwrap_or("");
    let mut parts: Vec<String> = Vec::new();
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, true) => parts.push(stdout.to_string()),
        (true, false) => parts.push(stderr.to_string()),
        (false, false) => parts.push(format!("{stdout}\n{stderr}")),
        (true, true) => {}
    }
    for (stream, truncated_key, bytes_key) in [
        ("stdout", "stdoutTruncated", "stdoutBytes"),
        ("stderr", "stderrTruncated", "stderrBytes"),
    ] {
        if output.get(truncated_key).and_then(Value::as_bool) != Some(true) {
            continue;
        }
        match output.get(bytes_key).and_then(Value::as_u64) {
            Some(total) => parts.push(format!(
                "[{stream} truncated: showing first {MAX_INLINE_OUTPUT_BYTES} of {total} bytes]"
            )),
            None => parts.push(format!(
                "[{stream} truncated: showing first {MAX_INLINE_OUTPUT_BYTES} bytes]"
            )),
        }
    }
    let status = output.get("status").and_then(Value::as_str).unwrap_or("");
    let exit_code = output.get("exitCode").and_then(Value::as_i64);
    if let Some(code) = exit_code.filter(|code| *code != 0) {
        // 非零退出码是命令结果的一部分：既有契约保持 handler 成功（命令已执行），
        // 但必须在可见输出里带上退出码，UI 会拆成“退出码 N”状态行。
        parts.push(format!("<exit_code>{code}</exit_code>"));
    } else if parts.is_empty()
        && matches!(status, "failed" | "timed_out" | "cancelled" | "spawn_error")
    {
        // 失败但既无输出也无退出码时给出显式状态，避免卡片展开后空白。
        parts.push(format!("<status>{status}</status>"));
    }
    parts.join("\n")
}

pub fn bash_input_schema() -> Value {
    let semantic_bool = json!({
        "anyOf": [
            {"type": "boolean"},
            {"type": "number"},
            {"type": "string"}
        ]
    });
    json!({
        "type": "object",
        "properties": {
            "command": {"type": "string", "description": "The command to execute"},
            "timeout": {
                "anyOf": [{"type": "number"}, {"type": "string"}],
                "description": "Optional timeout in milliseconds (max 600000 for a foreground command)"
            },
            "description": {"type": "string", "description": "Clear, concise description of what this command does in active voice."},
            "run_in_background": semantic_bool.clone(),
            "dangerouslyDisableSandbox": semantic_bool
        },
        "required": ["command"],
        "additionalProperties": false
    })
}

pub fn create_bash_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        "Bash",
        false,
        true,
        false,
        SideEffectScope::System,
        RiskLevel::High,
        true,
    )
    .description("Executes a shell command and returns its output. Supports non-interactive foreground execution only.")
    .timeout_ms(MAX_BASH_TIMEOUT_MS);
    let permission = ToolPermissionSpec {
        permission: "bash.execute".to_string(),
        reason: "Execute a shell command".to_string(),
        risk_level: RiskLevel::High,
        side_effect_scope: SideEffectScope::System,
        needs_approval: true,
        pattern_sources: Vec::new(),
        always_allow_pattern_sources: Vec::new(),
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let mut spec = ToolSpec::new(
        metadata,
        "bash",
        permission,
        Arc::new(BashHandler),
        bash_input_schema(),
    );
    spec.validate_input = Some(Arc::new(validate_bash_input));
    spec.resolve_permission_capability = Some(Arc::new(resolve_bash_permission_capability));
    spec.resolve_permission_rule_policy = Some(Arc::new(resolve_bash_permission_rule_policy));
    spec.format_model_content = Some(Arc::new(format_bash_model_content));
    spec.timeout = crate::tool::spec::ToolTimeoutPolicy::Timed {
        default_ms: DEFAULT_BASH_TIMEOUT_MS,
        max_ms: Some(MAX_BASH_TIMEOUT_MS),
        allow_call_override: true,
        cleanup_grace_ms: Some(1000),
    };
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::context::ShellSelection;
    use std::path::PathBuf;
    use witcode_shared::PreinstalledEnvironment;

    #[test]
    fn preinstalled_environment_overrides_fail_closed_and_inject_marker_when_available() {
        let unavailable = PreinstalledEnvironment::new(Some(PathBuf::from("candidate-bin")), false);
        assert!(unavailable
            .child_env_overrides()
            .expect("overrides")
            .is_empty());
        let available = PreinstalledEnvironment::new(Some(PathBuf::from("candidate-bin")), true);
        let overrides = available.child_env_overrides().expect("overrides");
        assert!(overrides
            .iter()
            .any(|(key, value)| key == "WITCODE_PREINSTALLED_TOOLS_AVAILABLE" && value == "1"));
    }

    #[test]
    fn parses_semantic_inputs_strictly() {
        let parsed = parse_bash_input(&json!({
            "command": "echo hi",
            "timeout": "1500",
            "run_in_background": "false",
            "dangerouslyDisableSandbox": 0
        }))
        .unwrap();
        assert_eq!(parsed.command, "echo hi");
        assert_eq!(parsed.timeout, Some(1500.0));
        assert!(!parsed.run_in_background);
        assert!(!parsed.dangerously_disable_sandbox);
        assert!(parse_bash_input(&json!({"command": "ls", "unknown": true})).is_err());
        assert!(parse_bash_input(&json!({"command": 5})).is_err());
        assert!(parse_bash_input(&json!({"command": "ls", "timeout": -1})).is_err());
    }

    #[test]
    fn timeout_resolution_matches_policy() {
        assert_eq!(resolve_bash_timeout_ms(None, 600_000), 120_000);
        assert_eq!(resolve_bash_timeout_ms(Some(0.0), 600_000), 120_000);
        assert_eq!(resolve_bash_timeout_ms(Some(5000.0), 600_000), 5000);
        assert_eq!(resolve_bash_timeout_ms(Some(900_000.0), 600_000), 600_000);
        assert_eq!(format_bash_timeout_duration(1500), "1s");
        assert_eq!(format_bash_timeout_duration(90_000), "1m 30s");
    }

    #[test]
    fn capability_resolution_for_readonly_and_guarded() {
        let mut runtime = ToolRuntimeContext {
            mode: CollaborationMode::Build,
            bash_shell_selection: Some(ShellSelection::posix()),
            ..Default::default()
        };
        let readonly = resolve_bash_permission_capability(&json!({"command": "ls -la"}), &runtime)
            .expect("readonly capability");
        assert_eq!(readonly.read_only, Some(true));
        assert_eq!(readonly.needs_approval, Some(false));
        assert!(
            resolve_bash_permission_capability(&json!({"command": "rm -rf x"}), &runtime).is_none()
        );

        runtime.mode = CollaborationMode::Guarded;
        let guarded_readonly =
            resolve_bash_permission_capability(&json!({"command": "ls -la"}), &runtime).unwrap();
        assert_eq!(guarded_readonly.read_only, Some(true));
        assert_eq!(guarded_readonly.user_approval_rule, None);
        let guarded_write =
            resolve_bash_permission_capability(&json!({"command": "rm -rf x"}), &runtime).unwrap();
        assert!(guarded_write.user_approval_rule.is_some());
        assert_eq!(guarded_write.read_only, None);
    }

    #[test]
    fn bash_rule_policy_matches_exact_and_prefix_rules() {
        let policy = build_bash_rule_policy("git status && npm test", None);
        let allow_all = vec![PermissionRuleValue {
            tool_name: "Bash".to_string(),
            rule_content: Some("git status:*".to_string()),
        }];
        // The second command still needs its own allow rule.
        assert!(!policy.evaluate_rules(PermissionRuleBehavior::Allow, &allow_all));
        let rules = vec![
            PermissionRuleValue {
                tool_name: "Bash".to_string(),
                rule_content: Some("git status:*".to_string()),
            },
            PermissionRuleValue {
                tool_name: "Bash".to_string(),
                rule_content: Some("npm test".to_string()),
            },
        ];
        assert!(policy.evaluate_rules(PermissionRuleBehavior::Allow, &rules));
        assert!(policy.evaluate_rules(
            PermissionRuleBehavior::Deny,
            &[PermissionRuleValue {
                tool_name: "Bash".to_string(),
                rule_content: Some("git status:*".to_string()),
            }]
        ));
        // Exact full-command rules always match.
        assert!(policy.evaluate_rules(
            PermissionRuleBehavior::Allow,
            &[PermissionRuleValue {
                tool_name: "Bash".to_string(),
                rule_content: Some("git status && npm test".to_string()),
            }]
        ));
        // Unparseable compound command cannot be allow-matched by prefix rules.
        let unsafe_policy = build_bash_rule_policy("echo $(rm -rf /)", None);
        assert!(!unsafe_policy.evaluate_rules(PermissionRuleBehavior::Allow, &allow_all));
    }

    #[test]
    fn powershell_dialect_fails_closed_for_readonly_and_prefix_rules() {
        let powershell = ShellSelection {
            dialect: ShellDialect::PowerShell,
            path: Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into()),
            source: Some("fallback".into()),
        };
        let mut runtime = ToolRuntimeContext {
            mode: CollaborationMode::Build,
            bash_shell_selection: Some(powershell),
            ..Default::default()
        };
        assert!(!bash_command_is_runtime_read_only("ls -la", Some(&runtime)));
        assert!(!bash_command_is_runtime_read_only(
            "echo hello",
            Some(&runtime)
        ));
        assert!(
            resolve_bash_permission_capability(&json!({"command": "echo hello"}), &runtime)
                .is_none()
        );

        runtime.mode = CollaborationMode::Guarded;
        let guarded =
            resolve_bash_permission_capability(&json!({"command": "echo hello"}), &runtime)
                .expect("guarded non-readonly command requires approval");
        assert_eq!(
            guarded.user_approval_rule.as_deref(),
            Some("safety.bash.guarded-review")
        );
        assert_eq!(guarded.read_only, None);

        let prefix_rules = vec![PermissionRuleValue {
            tool_name: "Bash".to_string(),
            rule_content: Some("npm test:*".to_string()),
        }];
        let ps_policy = build_bash_rule_policy("npm test", Some(&runtime));
        assert!(!ps_policy.evaluate_rules(PermissionRuleBehavior::Allow, &prefix_rules));

        let posix_runtime = ToolRuntimeContext {
            bash_shell_selection: Some(ShellSelection::posix()),
            ..runtime.clone()
        };
        let posix_policy = build_bash_rule_policy("npm test", Some(&posix_runtime));
        assert!(posix_policy.evaluate_rules(PermissionRuleBehavior::Allow, &prefix_rules));
    }

    #[test]
    fn resolve_shell_uses_powershell_flags_and_keeps_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let powershell = ToolContext::new(root.clone(), root.clone(), "shell-resolve")
            .with_shell_selection(ShellSelection {
                dialect: ShellDialect::PowerShell,
                path: Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into()),
                source: Some("fallback".into()),
            });
        let (shell, args) = resolve_shell(&powershell);
        assert_eq!(
            shell,
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
        );
        assert_eq!(
            args,
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-Command".to_string(),
            ]
        );

        let bare = ToolContext::new(root.clone(), root.clone(), "shell-resolve")
            .with_shell_selection(ShellSelection {
                dialect: ShellDialect::PowerShell,
                path: None,
                source: Some("fallback".into()),
            });
        let (shell, args) = resolve_shell(&bare);
        assert_eq!(shell, "powershell.exe");
        assert_eq!(args.first().map(String::as_str), Some("-NoProfile"));
        assert_eq!(args.last().map(String::as_str), Some("-Command"));

        let explicit = ToolContext::new(root.clone(), root, "shell-resolve").with_shell_selection(
            ShellSelection {
                dialect: ShellDialect::Posix,
                path: Some(r"C:\custom\bash.exe".into()),
                source: Some("user-config".into()),
            },
        );
        let (shell, args) = resolve_shell(&explicit);
        assert_eq!(shell, r"C:\custom\bash.exe");
        assert_eq!(args, vec!["-c".to_string()]);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn detected_windows_shell_executes_echo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let default_context = ToolContext::new(root.clone(), root.clone(), "shell-default");
        assert!(
            matches!(
                default_context.shell_selection.dialect,
                ShellDialect::GitBash | ShellDialect::PowerShell
            ),
            "ToolContext::new must select a Windows shell: {:?}",
            default_context.shell_selection
        );
        let selection = detect_shell_selection_from_env();
        assert!(
            matches!(
                selection.dialect,
                ShellDialect::GitBash | ShellDialect::PowerShell
            ),
            "unexpected shell selection: {selection:?}"
        );
        let context =
            ToolContext::new(root.clone(), root, "shell-detected").with_shell_selection(selection);
        let parsed = parse_bash_input(&json!({"command": "echo WITCODE_SHELL_OK"})).unwrap();
        let output = execute_command(&parsed, &context, 15_000)
            .await
            .expect("execute detected shell");
        assert_eq!(output.status, "completed", "output: {output:?}");
        assert!(
            output.stdout.contains("WITCODE_SHELL_OK"),
            "stdout: {:?}, stderr: {:?}",
            output.stdout,
            output.stderr
        );
    }

    #[test]
    fn model_content_keeps_stdout_stderr_and_surfaces_exit_code_and_truncation() {
        let success = serde_json::to_value(BashOutput {
            stdout: "hello\n".to_string(),
            stderr: "warn\n".to_string(),
            status: "completed".to_string(),
            exit_code: Some(0),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(format_bash_model_content(&success), "hello\n\nwarn\n");

        let empty = serde_json::to_value(BashOutput {
            status: "completed".to_string(),
            exit_code: Some(0),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(format_bash_model_content(&empty), "");

        let nonzero = serde_json::to_value(BashOutput {
            stdout: "PY_OK".to_string(),
            stderr: "ERR_LINE".to_string(),
            status: "failed".to_string(),
            exit_code: Some(2),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            format_bash_model_content(&nonzero),
            "PY_OK\nERR_LINE\n<exit_code>2</exit_code>"
        );

        let nonzero_silent = serde_json::to_value(BashOutput {
            status: "failed".to_string(),
            exit_code: Some(3),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            format_bash_model_content(&nonzero_silent),
            "<exit_code>3</exit_code>"
        );

        let spawn_error = serde_json::to_value(BashOutput {
            stderr: "Failed to start shell `bash`: program not found".to_string(),
            status: "spawn_error".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            format_bash_model_content(&spawn_error),
            "Failed to start shell `bash`: program not found"
        );

        let timed_out = serde_json::to_value(BashOutput {
            status: "timed_out".to_string(),
            stderr: "Command timed out after 1s".to_string(),
            timed_out: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            format_bash_model_content(&timed_out),
            "Command timed out after 1s"
        );

        // 失败且没有任何文本时仍返回可见状态标记，不留空。
        let status_only = serde_json::to_value(BashOutput {
            status: "failed".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            format_bash_model_content(&status_only),
            "<status>failed</status>"
        );

        let truncated = serde_json::to_value(BashOutput {
            stdout: "A".repeat(MAX_INLINE_OUTPUT_BYTES),
            status: "completed".to_string(),
            exit_code: Some(0),
            stdout_truncated: Some(true),
            stdout_bytes: Some(45_678),
            stderr_truncated: Some(false),
            stderr_bytes: Some(0),
            ..Default::default()
        })
        .unwrap();
        let formatted = format_bash_model_content(&truncated);
        assert!(formatted.starts_with(&"A".repeat(64)));
        assert!(formatted.contains("[stdout truncated: showing first 30000 of 45678 bytes]"));
        assert!(!formatted.contains("stderr truncated"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_selection_executes_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let powershell_path = std::env::var_os("SystemRoot")
            .map(|system_root| {
                std::path::PathBuf::from(system_root)
                    .join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0")
                    .join("powershell.exe")
            })
            .filter(|candidate| candidate.is_file());
        let selection = ShellSelection {
            dialect: ShellDialect::PowerShell,
            path: powershell_path,
            source: Some("test".into()),
        };
        let context = ToolContext::new(root.clone(), root, "shell-powershell")
            .with_shell_selection(selection);
        let parsed = parse_bash_input(&json!({"command": "Write-Output WITCODE_PS_OK"})).unwrap();
        let output = execute_command(&parsed, &context, 15_000)
            .await
            .expect("execute powershell");
        assert_eq!(output.status, "completed", "output: {output:?}");
        assert!(
            output.stdout.contains("WITCODE_PS_OK"),
            "stdout: {:?}, stderr: {:?}",
            output.stdout,
            output.stderr
        );
    }

    #[test]
    fn bash_shell_creation_flags_hide_console_window_on_windows() {
        #[cfg(windows)]
        assert_eq!(bash_shell_creation_flags(), 0x0800_0000);
        #[cfg(not(windows))]
        assert_eq!(bash_shell_creation_flags(), 0);
    }
}
