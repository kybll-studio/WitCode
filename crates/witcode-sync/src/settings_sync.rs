//! `settings-sync` service (upstream `settings-sync/settingsSyncService.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value as Json};
use witcode_assets::parse_command_file;
use witcode_rpc::{Error, Value};
use witcode_settings::{SettingService, SettingServiceOptions};
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{plain_error, SyncResult};
use crate::layout::{
    exists_readdir, home_dir, json_string_array, optional_string_field, read_json_file_or_empty,
    required_string_field, user_witcode_cli_config_path,
};
use crate::text::{parse_toml_object, parse_yaml_object, strip_yaml_scalar_quotes};
use crate::util::{
    args_from_value, copy_dir_recursive_no_overwrite, copy_file_no_overwrite,
    create_directory_symlink, create_file_symlink_with_fallback, dedupe_strings, format_js_number,
    locale_compare, lstat_exists, method_not_found, optional_object, path_to_string,
    relative_path_string, remove_dir_all_if_exists, required_object, resolve_path, to_wire,
    update_json_object_file_result, void_result,
};

// ── Structured output types ──────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeAgentsFileMigrationStatus {
    pub source_path: String,
    pub target_path: String,
    pub source_exists: bool,
    pub target_exists: bool,
    pub supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeAgentsFileCopyResult {
    pub source_path: String,
    pub target_path: String,
    pub status: &'static str,
    pub overwritten: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FirstRunPromptState {
    pub handled: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceSkillSummary {
    name: String,
    path: String,
    importable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceCommandSummary {
    name: String,
    path: String,
    importable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    argument_hint: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourcePluginSummary {
    name: String,
    path: String,
    importable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceMcpServerSummary {
    name: String,
    path: String,
    importable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceRootSummary {
    scope: &'static str,
    path: String,
    discovered_count: usize,
    importable_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skills: Option<Vec<SourceSkillSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commands: Option<Vec<SourceCommandSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugins: Option<Vec<SourcePluginSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_servers: Option<Vec<SourceMcpServerSummary>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CategorySummary {
    category: &'static str,
    discovered_count: usize,
    importable_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_roots: Option<Vec<SourceRootSummary>>,
    selected_by_default: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentSummary {
    agent: String,
    discovered: bool,
    categories: Vec<CategorySummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryResult {
    agents: Vec<AgentSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SkillImportResult {
    name: String,
    path: String,
    source_scope: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CommandImportResult {
    name: String,
    path: String,
    source_scope: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginImportResult {
    name: String,
    path: String,
    source_scope: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct McpServerImportResult {
    name: String,
    path: String,
    source_scope: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskImportResult {
    agent: String,
    category: String,
    status: &'static str,
    imported_count: usize,
    skipped_count: usize,
    failed_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    skill_results: Option<Vec<SkillImportResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command_results: Option<Vec<CommandImportResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin_results: Option<Vec<PluginImportResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_server_results: Option<Vec<McpServerImportResult>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportResult {
    success_count: usize,
    skipped_count: usize,
    failed_count: usize,
    task_results: Vec<TaskImportResult>,
}

// ── External agent source tables ─────────────────────────────────────────────

struct ExternalAgentPathSource {
    agent: &'static str,
    project_path: &'static [&'static str],
    global_path: &'static [&'static str],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpConfigFormat {
    McpServersJson,
    McpJson,
    CodexToml,
}

struct ExternalAgentMcpPathSource {
    agent: &'static str,
    project_files: &'static [&'static [&'static str]],
    global_files: &'static [&'static [&'static str]],
    format: McpConfigFormat,
}

const SKILL_AGENT_SOURCES: [ExternalAgentPathSource; 16] = [
    ExternalAgentPathSource {
        agent: "claudeCode",
        project_path: &[".claude", "skills"],
        global_path: &[".claude", "skills"],
    },
    ExternalAgentPathSource {
        agent: "codexCli",
        project_path: &[".codex", "skills"],
        global_path: &[".codex", "skills"],
    },
    ExternalAgentPathSource {
        agent: "openCode",
        project_path: &[".opencode", "skills"],
        global_path: &[".config", "opencode", "skills"],
    },
    ExternalAgentPathSource {
        agent: "openClaw",
        project_path: &["skills"],
        global_path: &[".openclaw", "skills"],
    },
    ExternalAgentPathSource {
        agent: "augment",
        project_path: &[".augment", "skills"],
        global_path: &[".augment", "skills"],
    },
    ExternalAgentPathSource {
        agent: "continue",
        project_path: &[".continue", "skills"],
        global_path: &[".continue", "skills"],
    },
    ExternalAgentPathSource {
        agent: "goose",
        project_path: &[".goose", "skills"],
        global_path: &[".config", "goose", "skills"],
    },
    ExternalAgentPathSource {
        agent: "qwenCode",
        project_path: &[".qwen", "skills"],
        global_path: &[".qwen", "skills"],
    },
    ExternalAgentPathSource {
        agent: "qode",
        project_path: &[".qoder", "skills"],
        global_path: &[".qoder", "skills"],
    },
    ExternalAgentPathSource {
        agent: "qodeCn",
        project_path: &[".qoder", "skills"],
        global_path: &[".qoder-cn", "skills"],
    },
    ExternalAgentPathSource {
        agent: "windsurf",
        project_path: &[".windsurf", "skills"],
        global_path: &[".codeium", "windsurf", "skills"],
    },
    ExternalAgentPathSource {
        agent: "trae",
        project_path: &[".trae", "skills"],
        global_path: &[".trae", "skills"],
    },
    ExternalAgentPathSource {
        agent: "traeCn",
        project_path: &[".trae", "skills"],
        global_path: &[".trae-cn", "skills"],
    },
    ExternalAgentPathSource {
        agent: "kiroCli",
        project_path: &[".kiro", "skills"],
        global_path: &[".kiro", "skills"],
    },
    ExternalAgentPathSource {
        agent: "roo",
        project_path: &[".roo", "skills"],
        global_path: &[".roo", "skills"],
    },
    ExternalAgentPathSource {
        agent: "codeBuddy",
        project_path: &[".codebuddy", "skills"],
        global_path: &[".codebuddy", "skills"],
    },
];

const COMMAND_AGENT_SOURCES: [ExternalAgentPathSource; 15] = [
    ExternalAgentPathSource {
        agent: "claudeCode",
        project_path: &[".claude", "commands"],
        global_path: &[".claude", "commands"],
    },
    ExternalAgentPathSource {
        agent: "codexCli",
        project_path: &[".codex", "commands"],
        global_path: &[".codex", "commands"],
    },
    ExternalAgentPathSource {
        agent: "openCode",
        project_path: &[".opencode", "commands"],
        global_path: &[".config", "opencode", "commands"],
    },
    ExternalAgentPathSource {
        agent: "openClaw",
        project_path: &["commands"],
        global_path: &[".openclaw", "commands"],
    },
    ExternalAgentPathSource {
        agent: "augment",
        project_path: &[".augment", "commands"],
        global_path: &[".augment", "commands"],
    },
    ExternalAgentPathSource {
        agent: "continue",
        project_path: &[".continue", "commands"],
        global_path: &[".continue", "commands"],
    },
    ExternalAgentPathSource {
        agent: "goose",
        project_path: &[".goose", "commands"],
        global_path: &[".config", "goose", "commands"],
    },
    ExternalAgentPathSource {
        agent: "qwenCode",
        project_path: &[".qwen", "commands"],
        global_path: &[".qwen", "commands"],
    },
    ExternalAgentPathSource {
        agent: "qode",
        project_path: &[".qoder", "commands"],
        global_path: &[".qoder", "commands"],
    },
    ExternalAgentPathSource {
        agent: "qodeCn",
        project_path: &[".qoder", "commands"],
        global_path: &[".qoder-cn", "commands"],
    },
    ExternalAgentPathSource {
        agent: "windsurf",
        project_path: &[".windsurf", "commands"],
        global_path: &[".codeium", "windsurf", "commands"],
    },
    ExternalAgentPathSource {
        agent: "trae",
        project_path: &[".trae", "commands"],
        global_path: &[".trae", "commands"],
    },
    ExternalAgentPathSource {
        agent: "kiroCli",
        project_path: &[".kiro", "commands"],
        global_path: &[".kiro", "commands"],
    },
    ExternalAgentPathSource {
        agent: "roo",
        project_path: &[".roo", "commands"],
        global_path: &[".roo", "commands"],
    },
    ExternalAgentPathSource {
        agent: "codeBuddy",
        project_path: &[".codebuddy", "commands"],
        global_path: &[".codebuddy", "commands"],
    },
];

const PLUGIN_AGENT_SOURCES: [ExternalAgentPathSource; 15] = [
    ExternalAgentPathSource {
        agent: "claudeCode",
        project_path: &[".claude", "plugins"],
        global_path: &[".claude", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "codexCli",
        project_path: &[".codex", "plugins"],
        global_path: &[".codex", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "openCode",
        project_path: &[".opencode", "plugins"],
        global_path: &[".config", "opencode", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "openClaw",
        project_path: &["plugins"],
        global_path: &[".openclaw", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "augment",
        project_path: &[".augment", "plugins"],
        global_path: &[".augment", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "continue",
        project_path: &[".continue", "plugins"],
        global_path: &[".continue", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "goose",
        project_path: &[".goose", "plugins"],
        global_path: &[".config", "goose", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "qwenCode",
        project_path: &[".qwen", "plugins"],
        global_path: &[".qwen", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "qode",
        project_path: &[".qoder", "plugins"],
        global_path: &[".qoder", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "qodeCn",
        project_path: &[".qoder", "plugins"],
        global_path: &[".qoder-cn", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "windsurf",
        project_path: &[".windsurf", "plugins"],
        global_path: &[".codeium", "windsurf", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "trae",
        project_path: &[".trae", "plugins"],
        global_path: &[".trae", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "kiroCli",
        project_path: &[".kiro", "plugins"],
        global_path: &[".kiro", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "roo",
        project_path: &[".roo", "plugins"],
        global_path: &[".roo", "plugins"],
    },
    ExternalAgentPathSource {
        agent: "codeBuddy",
        project_path: &[".codebuddy", "plugins"],
        global_path: &[".codebuddy", "plugins"],
    },
];

const MCP_AGENT_SOURCES: [ExternalAgentMcpPathSource; 12] = [
    ExternalAgentMcpPathSource {
        agent: "claudeCode",
        project_files: &[&[".claude", "settings.json"], &[".mcp.json"]],
        global_files: &[&[".claude", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "codexCli",
        project_files: &[&[".codex", "config.toml"]],
        global_files: &[&[".codex", "config.toml"]],
        format: McpConfigFormat::CodexToml,
    },
    ExternalAgentMcpPathSource {
        agent: "openCode",
        project_files: &[&[".opencode", "opencode.json"]],
        global_files: &[&[".config", "opencode", "opencode.json"]],
        format: McpConfigFormat::McpJson,
    },
    ExternalAgentMcpPathSource {
        agent: "openClaw",
        project_files: &[&["settings.json"]],
        global_files: &[&[".openclaw", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "qwenCode",
        project_files: &[&[".qwen", "settings.json"]],
        global_files: &[&[".qwen", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "qode",
        project_files: &[&[".qoder", "settings.json"]],
        global_files: &[&[".qoder", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "qodeCn",
        project_files: &[&[".qoder", "settings.json"]],
        global_files: &[&[".qoder-cn", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "trae",
        project_files: &[&[".trae", "settings.json"]],
        global_files: &[&[".trae", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "kiroCli",
        project_files: &[&[".kiro", "settings.json"]],
        global_files: &[&[".kiro", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "roo",
        project_files: &[&[".roo", "settings.json"]],
        global_files: &[&[".roo", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "codeBuddy",
        project_files: &[&[".codebuddy", "settings.json"]],
        global_files: &[&[".codebuddy", "settings.json"]],
        format: McpConfigFormat::McpServersJson,
    },
    ExternalAgentMcpPathSource {
        agent: "agents",
        project_files: &[&[".agents", "mcp.json"]],
        global_files: &[&[".agents", "mcp.json"]],
        format: McpConfigFormat::McpServersJson,
    },
];

const INLINE_PLUGIN_MARKETPLACE: &str = "inline";

// ── Service ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct SettingsSyncOptions {
    pub paths: WitcodePaths,
    pub setting_service: Option<Arc<SettingService>>,
}

impl SettingsSyncOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            setting_service: None,
        }
    }
}

/// Service backing the `settings-sync` channel.
#[derive(Clone)]
pub struct SettingsSyncService {
    paths: WitcodePaths,
    setting_service: Arc<SettingService>,
}

impl SettingsSyncService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(SettingsSyncOptions::new(paths))
    }

    pub fn with_options(options: SettingsSyncOptions) -> Self {
        let setting_service = options.setting_service.unwrap_or_else(|| {
            Arc::new(SettingService::new(SettingServiceOptions::new(
                options.paths.clone(),
            )))
        });
        Self {
            paths: options.paths,
            setting_service,
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    fn home(&self) -> PathBuf {
        home_dir(&self.paths)
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "copyClaudeAgentsFileToWitcodeAgentsFile" => self.copy_claude_agents_file(&args),
            "detect" => self.detect(&args),
            "getClaudeAgentsFileMigrationStatus" => self.migration_status(&args),
            "getFirstRunPromptState" => self.get_first_run_prompt_state().await,
            "importSelected" => self.import_selected(&args),
            "markFirstRunPromptHandled" => self.mark_first_run_prompt_handled().await,
            other => Err(method_not_found(other)),
        }
    }

    fn migration_status(&self, _args: &[&Value]) -> SyncResult<Value> {
        let home = self.home();
        let source_path = home.join(".claude").join("CLAUDE.md");
        let target_path = home.join(DATA_ROOT_DIR_NAME).join("AGENTS.md");
        let source_exists = lstat_exists(&source_path);
        let target_exists = lstat_exists(&target_path);
        let status = ClaudeAgentsFileMigrationStatus {
            source_path: path_to_string(&source_path),
            target_path: path_to_string(&target_path),
            source_exists,
            target_exists,
            supported: source_exists,
            unavailable_reason: if source_exists {
                None
            } else {
                Some("missingSource")
            },
        };
        to_wire(&status)
    }

    fn copy_claude_agents_file(&self, args: &[&Value]) -> SyncResult<Value> {
        let request = optional_object(args, 0, "request")?.unwrap_or_default();
        let overwrite = matches!(request.get("overwrite"), Some(Json::Bool(true)));
        let home = self.home();
        let source_path = home.join(".claude").join("CLAUDE.md");
        let target_path = home.join(DATA_ROOT_DIR_NAME).join("AGENTS.md");
        let source_exists = lstat_exists(&source_path);
        let target_exists = lstat_exists(&target_path);
        let source_string = path_to_string(&source_path);
        let target_string = path_to_string(&target_path);
        if !source_exists {
            return to_wire(&ClaudeAgentsFileCopyResult {
                source_path: source_string,
                target_path: target_string,
                status: "skipped",
                overwritten: false,
                skipped_reason: Some("missingSource"),
            });
        }
        if target_exists && !overwrite {
            return to_wire(&ClaudeAgentsFileCopyResult {
                source_path: source_string,
                target_path: target_string,
                status: "skipped",
                overwritten: false,
                skipped_reason: Some("targetExists"),
            });
        }
        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| plain_error(error.to_string()))?;
        }
        std::fs::copy(&source_path, &target_path)
            .map_err(|error| plain_error(error.to_string()))?;
        to_wire(&ClaudeAgentsFileCopyResult {
            source_path: source_string,
            target_path: target_string,
            status: "copied",
            overwritten: target_exists,
            skipped_reason: None,
        })
    }

    fn detect(&self, args: &[&Value]) -> SyncResult<Value> {
        let request = required_object(args, 0, "request")?;
        let home = self.home();
        let workspace_path =
            optional_string_field(&request, "workspacePath").filter(|value| !value.is_empty());
        let categories = json_string_array(&request, "categories")?.unwrap_or_default();
        let intent = optional_string_field(&request, "intent");
        let should_scan = |category: &str| {
            intent == Some("manualImport") && categories.iter().any(|entry| entry == category)
        };
        let result = if should_scan("skills") {
            build_skills_discovery(&home, workspace_path)
        } else if should_scan("commands") {
            build_commands_discovery(&home, workspace_path)
        } else if should_scan("plugins") {
            build_plugins_discovery(&home, workspace_path)
        } else if should_scan("mcpServers") {
            build_mcp_discovery(&home, workspace_path)
        } else {
            DiscoveryResult { agents: Vec::new() }
        };
        to_wire(&result)
    }

    fn import_selected(&self, args: &[&Value]) -> SyncResult<Value> {
        let request = required_object(args, 0, "request")?;
        let home = self.home();
        let workspace_path =
            optional_string_field(&request, "workspacePath").filter(|value| !value.is_empty());
        let selections_json = match request.get("selections") {
            Some(Json::Array(items)) => items.clone(),
            Some(other) => {
                return Err(plain_error(format!(
                    "selections must be an array (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing selections")),
        };
        let mut task_results: Vec<TaskImportResult> = Vec::with_capacity(selections_json.len());
        for selection in &selections_json {
            let Json::Object(object) = selection else {
                return Err(plain_error("selections must contain objects"));
            };
            let agent = required_string_field(object, "agent")?;
            let category = required_string_field(object, "category")?;
            let source_scope = optional_string_field(object, "sourceScope");
            let target_scope = optional_string_field(object, "targetScope");
            let import_mode = optional_string_field(object, "importMode").unwrap_or("symlink");
            match category.as_str() {
                "skills" => {
                    let paths = json_string_array(object, "skillPaths")?;
                    task_results.push(import_skills_for_agent(
                        &home,
                        workspace_path,
                        &agent,
                        source_scope,
                        target_scope,
                        import_mode,
                        paths.as_deref(),
                    ));
                }
                "commands" => {
                    let paths = json_string_array(object, "commandPaths")?;
                    task_results.push(import_commands_for_agent(
                        &home,
                        workspace_path,
                        &agent,
                        source_scope,
                        target_scope,
                        import_mode,
                        paths.as_deref(),
                    ));
                }
                "plugins" => {
                    let paths = json_string_array(object, "pluginPaths")?;
                    task_results.push(import_plugins_for_agent(
                        &home,
                        workspace_path,
                        &agent,
                        source_scope,
                        target_scope,
                        import_mode,
                        paths.as_deref(),
                    ));
                }
                "mcpServers" => {
                    let paths = json_string_array(object, "mcpServerPaths")?;
                    task_results.push(import_mcp_servers_for_agent(
                        &home,
                        workspace_path,
                        &agent,
                        source_scope,
                        target_scope,
                        paths.as_deref(),
                    ));
                }
                _ => task_results.push(TaskImportResult {
                    agent,
                    category,
                    status: "skipped",
                    imported_count: 0,
                    skipped_count: 1,
                    failed_count: 0,
                    skill_results: None,
                    command_results: None,
                    plugin_results: None,
                    mcp_server_results: None,
                }),
            }
        }
        let result = ImportResult {
            success_count: task_results.iter().map(|task| task.imported_count).sum(),
            skipped_count: task_results.iter().map(|task| task.skipped_count).sum(),
            failed_count: task_results.iter().map(|task| task.failed_count).sum(),
            task_results,
        };
        to_wire(&result)
    }

    async fn get_first_run_prompt_state(&self) -> SyncResult<Value> {
        let settings = self
            .setting_service
            .get()
            .await
            .map_err(|error| plain_error(error.to_string()))?;
        let handled = settings
            .get("settingsSyncFirstRunPromptHandled")
            .and_then(Json::as_bool)
            == Some(true);
        to_wire(&FirstRunPromptState { handled })
    }

    async fn mark_first_run_prompt_handled(&self) -> SyncResult<Value> {
        self.setting_service
            .update(
                &serde_json::json!({ "settingsSyncFirstRunPromptHandled": true }),
                None,
            )
            .await
            .map_err(|error| plain_error(error.to_string()))?;
        Ok(void_result())
    }
}

// ── Path helpers ─────────────────────────────────────────────────────────────

fn join_segments(base: &Path, segments: &[&str]) -> PathBuf {
    let mut path = base.to_path_buf();
    for segment in segments {
        path.push(segment);
    }
    path
}

fn workspace_witcode_skill_root(workspace_path: &str) -> PathBuf {
    join_segments(Path::new(workspace_path), &[".witcode", "skills"])
}

fn workspace_witcode_command_root(workspace_path: &str) -> PathBuf {
    join_segments(Path::new(workspace_path), &[".witcode", "commands"])
}

fn workspace_witcode_plugin_root(workspace_path: &str) -> PathBuf {
    join_segments(Path::new(workspace_path), &[".witcode", "plugins"])
}

fn workspace_witcode_config_path(workspace_path: &str) -> PathBuf {
    join_segments(Path::new(workspace_path), &[".witcode", "config.json"])
}

fn resolve_target_root_for_scope(
    target_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if target_scope == "global" {
        return Some(join_segments(home, &[DATA_ROOT_DIR_NAME, "skills"]));
    }
    workspace_path.map(workspace_witcode_skill_root)
}

fn resolve_candidate_target_root(
    source_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if source_scope == "workspace" {
        workspace_path.map(workspace_witcode_skill_root)
    } else {
        Some(join_segments(home, &[DATA_ROOT_DIR_NAME, "skills"]))
    }
}

fn resolve_command_target_root_for_scope(
    target_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if target_scope == "global" {
        return Some(join_segments(home, &[DATA_ROOT_DIR_NAME, "commands"]));
    }
    workspace_path.map(workspace_witcode_command_root)
}

fn resolve_command_candidate_target_root(
    source_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if source_scope == "workspace" {
        workspace_path.map(workspace_witcode_command_root)
    } else {
        Some(join_segments(home, &[DATA_ROOT_DIR_NAME, "commands"]))
    }
}

fn resolve_plugin_target_root_for_scope(
    target_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if target_scope == "global" {
        return Some(join_segments(home, &[DATA_ROOT_DIR_NAME, "plugins"]));
    }
    workspace_path.map(workspace_witcode_plugin_root)
}

fn resolve_plugin_candidate_target_root(
    source_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if source_scope == "workspace" {
        workspace_path.map(workspace_witcode_plugin_root)
    } else {
        Some(join_segments(home, &[DATA_ROOT_DIR_NAME, "plugins"]))
    }
}

fn resolve_plugin_config_path_for_scope(
    target_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if target_scope == "global" {
        return Some(user_witcode_cli_config_path(home));
    }
    workspace_path.map(workspace_witcode_config_path)
}

fn resolve_mcp_config_path_for_scope(
    target_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> Option<PathBuf> {
    if target_scope == "global" {
        return Some(user_witcode_cli_config_path(home));
    }
    workspace_path.map(workspace_witcode_config_path)
}

// ── Import primitives ────────────────────────────────────────────────────────

fn import_skill_directory(
    source_path: &Path,
    target_path: &Path,
    import_mode: &str,
) -> std::io::Result<()> {
    if import_mode == "symlink" {
        create_directory_symlink(source_path, target_path)
    } else {
        copy_dir_recursive_no_overwrite(source_path, target_path)
    }
}

fn import_command_file(
    source_path: &Path,
    target_path: &Path,
    import_mode: &str,
) -> std::io::Result<()> {
    if import_mode == "symlink" {
        create_file_symlink_with_fallback(source_path, target_path)
    } else {
        copy_file_no_overwrite(source_path, target_path)
    }
}

fn import_plugin_directory(
    source_path: &Path,
    target_path: &Path,
    import_mode: &str,
) -> std::io::Result<()> {
    import_skill_directory(source_path, target_path, import_mode)
}

// ── External roots ───────────────────────────────────────────────────────────

struct SkillSourceRoot {
    agent: &'static str,
    root_path: PathBuf,
    scope: &'static str,
}

struct CommandSourceRoot {
    agent: &'static str,
    root_path: PathBuf,
    scope: &'static str,
}

struct PluginSourceRoot {
    agent: &'static str,
    root_path: PathBuf,
    scope: &'static str,
}

struct McpSourceRoot {
    agent: &'static str,
    root_path: PathBuf,
    scope: &'static str,
    format: McpConfigFormat,
}

fn external_skill_roots(home: &Path, workspace_path: Option<&str>) -> Vec<SkillSourceRoot> {
    let mut roots: Vec<SkillSourceRoot> = SKILL_AGENT_SOURCES
        .iter()
        .map(|source| SkillSourceRoot {
            agent: source.agent,
            root_path: join_segments(home, source.global_path),
            scope: "user",
        })
        .collect();
    if let Some(workspace_path) = workspace_path {
        roots.extend(SKILL_AGENT_SOURCES.iter().map(|source| SkillSourceRoot {
            agent: source.agent,
            root_path: join_segments(Path::new(workspace_path), source.project_path),
            scope: "workspace",
        }));
    }
    roots
}

fn external_command_roots(home: &Path, workspace_path: Option<&str>) -> Vec<CommandSourceRoot> {
    let mut roots: Vec<CommandSourceRoot> = COMMAND_AGENT_SOURCES
        .iter()
        .map(|source| CommandSourceRoot {
            agent: source.agent,
            root_path: join_segments(home, source.global_path),
            scope: "user",
        })
        .collect();
    if let Some(workspace_path) = workspace_path {
        roots.extend(
            COMMAND_AGENT_SOURCES
                .iter()
                .map(|source| CommandSourceRoot {
                    agent: source.agent,
                    root_path: join_segments(Path::new(workspace_path), source.project_path),
                    scope: "workspace",
                }),
        );
    }
    roots
}

fn external_plugin_roots(home: &Path, workspace_path: Option<&str>) -> Vec<PluginSourceRoot> {
    let mut roots: Vec<PluginSourceRoot> = PLUGIN_AGENT_SOURCES
        .iter()
        .map(|source| PluginSourceRoot {
            agent: source.agent,
            root_path: join_segments(home, source.global_path),
            scope: "user",
        })
        .collect();
    if let Some(workspace_path) = workspace_path {
        roots.extend(PLUGIN_AGENT_SOURCES.iter().map(|source| PluginSourceRoot {
            agent: source.agent,
            root_path: join_segments(Path::new(workspace_path), source.project_path),
            scope: "workspace",
        }));
    }
    roots
}

fn external_mcp_roots(home: &Path, workspace_path: Option<&str>) -> Vec<McpSourceRoot> {
    let mut roots: Vec<McpSourceRoot> = Vec::new();
    for source in &MCP_AGENT_SOURCES {
        for global_file in source.global_files {
            roots.push(McpSourceRoot {
                agent: source.agent,
                root_path: join_segments(home, global_file),
                scope: "user",
                format: source.format,
            });
        }
    }
    if let Some(workspace_path) = workspace_path {
        for source in &MCP_AGENT_SOURCES {
            for project_file in source.project_files {
                roots.push(McpSourceRoot {
                    agent: source.agent,
                    root_path: join_segments(Path::new(workspace_path), project_file),
                    scope: "workspace",
                    format: source.format,
                });
            }
        }
    }
    roots
}

// ── Collectors ───────────────────────────────────────────────────────────────

fn collect_skill_markdown_paths(root_path: &Path) -> Vec<PathBuf> {
    let mut discovered: Vec<PathBuf> = crate::skill_sync::walk_skill_markdown_paths(root_path);
    discovered.sort_by(|left, right| locale_compare(&path_to_string(left), &path_to_string(right)));
    discovered
}

fn collect_command_markdown_paths(root_path: &Path) -> Vec<PathBuf> {
    let mut discovered: HashSet<PathBuf> = HashSet::new();
    let mut stack: Vec<PathBuf> = vec![root_path.to_path_buf()];
    while let Some(current_dir) = stack.pop() {
        let Ok(reader) = std::fs::read_dir(&current_dir) else {
            continue;
        };
        for entry in reader {
            let Ok(entry) = entry else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let full_path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(full_path);
                continue;
            }
            if file_type.is_file() && name.to_lowercase().ends_with(".md") {
                discovered.insert(full_path);
            }
        }
    }
    let mut paths: Vec<PathBuf> = discovered.into_iter().collect();
    paths.sort_by(|left, right| locale_compare(&path_to_string(left), &path_to_string(right)));
    paths
}

fn find_plugin_manifest_path(plugin_path: &Path) -> Option<PathBuf> {
    let candidates = [
        plugin_path.join(".witcode-plugin").join("plugin.json"),
        plugin_path.join(".claude-plugin").join("plugin.json"),
        plugin_path.join(".codex-plugin").join("plugin.json"),
    ];
    candidates
        .into_iter()
        .find(|candidate| lstat_exists(candidate))
}

fn collect_plugin_paths(root_path: &Path) -> Vec<PathBuf> {
    let Ok(reader) = std::fs::read_dir(root_path) else {
        return Vec::new();
    };
    let mut discovered = Vec::new();
    for entry in reader {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() && !file_type.is_symlink() {
            continue;
        }
        if name.starts_with('.') {
            continue;
        }
        let plugin_path = entry.path();
        if find_plugin_manifest_path(&plugin_path).is_some() {
            discovered.push(plugin_path);
        }
    }
    discovered.sort_by(|left, right| locale_compare(&path_to_string(left), &path_to_string(right)));
    discovered
}

// ── Skill metadata ───────────────────────────────────────────────────────────

fn normalize_skill_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn frontmatter_lines(frontmatter_text: &str) -> impl Iterator<Item = &str> {
    frontmatter_text.split('\n')
}

fn loose_scalar_value(frontmatter_text: &str, key: &str) -> Option<String> {
    for line in frontmatter_lines(frontmatter_text) {
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let rest = rest.trim_start_matches(|character: char| character.is_whitespace());
        let Some(after_colon) = rest.strip_prefix(':') else {
            continue;
        };
        if after_colon.is_empty() {
            continue;
        }
        let value = strip_yaml_scalar_quotes(after_colon);
        return Some(value);
    }
    None
}

fn read_loose_skill_name(frontmatter_text: &str, fallback_name: &str) -> String {
    match loose_scalar_value(frontmatter_text, "name") {
        Some(value) if !value.is_empty() => value,
        _ => fallback_name.to_owned(),
    }
}

fn read_loose_skill_version(frontmatter_text: &str) -> Option<String> {
    match loose_scalar_value(frontmatter_text, "version") {
        Some(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

fn extract_frontmatter_normalized(content: &str) -> Option<String> {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    if lines.first().copied() != Some("---") {
        return None;
    }
    for index in 2..lines.len() {
        if lines[index] == "---" {
            return Some(lines[1..index].join("\n"));
        }
    }
    None
}

fn number_to_js_string(number: &serde_json::Number) -> String {
    if let Some(integer) = number.as_i64() {
        return integer.to_string();
    }
    if let Some(integer) = number.as_u64() {
        return integer.to_string();
    }
    number
        .as_f64()
        .map(format_js_number)
        .unwrap_or_else(|| "null".to_owned())
}

fn read_skill_metadata_from_markdown(
    content: &str,
    fallback_name: &str,
) -> (String, Option<String>) {
    let Some(frontmatter_text) = extract_frontmatter_normalized(content) else {
        return (fallback_name.to_owned(), None);
    };
    match parse_yaml_object(&frontmatter_text) {
        Ok(parsed) => {
            let name = parsed
                .get("name")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| read_loose_skill_name(&frontmatter_text, fallback_name));
            let parsed_version = match parsed.get("version") {
                Some(Json::String(text)) => text.trim().to_owned(),
                Some(Json::Number(number)) => number_to_js_string(number).trim().to_owned(),
                _ => String::new(),
            };
            let version = if !parsed_version.is_empty() {
                Some(parsed_version)
            } else {
                read_loose_skill_version(&frontmatter_text)
            };
            (name, version)
        }
        Err(_) => (
            read_loose_skill_name(&frontmatter_text, fallback_name),
            read_loose_skill_version(&frontmatter_text),
        ),
    }
}

fn read_skill_metadata(skill_path: &Path) -> (String, Option<String>) {
    let fallback_name = skill_path
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match std::fs::read_to_string(skill_path) {
        Ok(content) => read_skill_metadata_from_markdown(&content, &fallback_name),
        Err(_) => (fallback_name, None),
    }
}

fn collect_existing_skill_name_keys(root_path: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    if !exists_readdir(root_path) {
        return keys;
    }
    for skill_path in collect_skill_markdown_paths(root_path) {
        let (name, _) = read_skill_metadata(&skill_path);
        keys.insert(normalize_skill_name_key(&name));
    }
    keys
}

// ── Command metadata ─────────────────────────────────────────────────────────

fn normalize_command_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn strip_md_extension(value: &str) -> &str {
    if value.len() >= 3 && value[value.len() - 3..].eq_ignore_ascii_case(".md") {
        &value[..value.len() - 3]
    } else {
        value
    }
}

fn get_command_name_from_path(root_path: &Path, file_path: &Path) -> String {
    let relative = relative_path_string(root_path, file_path);
    let stripped = strip_md_extension(&relative);
    let segments: Vec<&str> = stripped
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .collect();
    format!("/{}", segments.join("/"))
}

struct CommandMetadata {
    name: String,
    description: Option<String>,
    argument_hint: Option<String>,
}

fn read_command_metadata(file_path: &Path, root_path: &Path) -> CommandMetadata {
    let name = get_command_name_from_path(root_path, file_path);
    let Ok(content) = std::fs::read_to_string(file_path) else {
        return CommandMetadata {
            name,
            description: None,
            argument_hint: None,
        };
    };
    let parsed = parse_command_file(&content, &path_to_string(file_path));
    match parsed {
        Some(parsed) => CommandMetadata {
            name,
            description: parsed.description.filter(|value| !value.is_empty()),
            argument_hint: parsed.argument_hint.filter(|value| !value.is_empty()),
        },
        None => CommandMetadata {
            name,
            description: None,
            argument_hint: None,
        },
    }
}

fn collect_existing_command_name_keys(root_path: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    if !exists_readdir(root_path) {
        return keys;
    }
    for command_path in collect_command_markdown_paths(root_path) {
        keys.insert(normalize_command_name_key(&get_command_name_from_path(
            root_path,
            &command_path,
        )));
    }
    keys
}

// ── Plugin/MCP metadata ──────────────────────────────────────────────────────

struct PluginMetadata {
    id: String,
    name: String,
    version: Option<String>,
}

fn read_plugin_metadata(plugin_path: &Path) -> Option<PluginMetadata> {
    let manifest_path = find_plugin_manifest_path(plugin_path)?;
    let raw = std::fs::read_to_string(&manifest_path).ok()?;
    let parsed: Json = serde_json::from_str(&raw).ok()?;
    let Json::Object(object) = parsed else {
        return None;
    };
    let name = object
        .get("name")
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return None;
    }
    let version = object
        .get("version")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    Some(PluginMetadata {
        id: format!("{name}@{INLINE_PLUGIN_MARKETPLACE}"),
        name,
        version,
    })
}

fn normalize_mcp_server_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn normalize_mcp_server_map(value: Option<&Json>) -> Map<String, Json> {
    let map = match value {
        Some(Json::Object(map)) => map,
        _ => return Map::new(),
    };
    let mut servers = Map::new();
    for (name, config) in map {
        if name.trim().is_empty() || !config.is_object() {
            continue;
        }
        servers.insert(name.clone(), config.clone());
    }
    servers
}

fn strip_external_mcp_timeout_fields(config: &Json) -> Json {
    let Json::Object(object) = config else {
        return config.clone();
    };
    let mut next = object.clone();
    next.remove("timeout");
    next.remove("startup_timeout_sec");
    Json::Object(next)
}

fn read_witcode_mcp_servers(parsed: &Map<String, Json>) -> Map<String, Json> {
    let Some(Json::Object(mcp)) = parsed.get("mcp") else {
        return Map::new();
    };
    normalize_mcp_server_map(mcp.get("servers"))
}

fn read_wrapped_mcp_servers(parsed: &Map<String, Json>) -> Map<String, Json> {
    normalize_mcp_server_map(parsed.get("mcpServers"))
}

fn normalize_open_code_mcp_config(config: &Json) -> Json {
    let Json::Object(object) = config else {
        return config.clone();
    };
    if let Some(Json::Array(raw_command)) = object.get("command") {
        let strings: Vec<String> = raw_command
            .iter()
            .filter_map(Json::as_str)
            .map(ToOwned::to_owned)
            .collect();
        if let Some((first, args)) = strings.split_first() {
            if !first.is_empty() {
                let original_type = object.get("type").cloned();
                let mut rest = object.clone();
                rest.remove("command");
                rest.remove("type");
                rest.insert("command".to_owned(), Json::String(first.clone()));
                rest.insert(
                    "args".to_owned(),
                    Json::Array(args.iter().cloned().map(Json::String).collect()),
                );
                if let Some(Json::String(kind)) = original_type {
                    if kind == "local" {
                        rest.insert("type".to_owned(), Json::String("stdio".to_owned()));
                    } else if kind == "remote" {
                        rest.insert("type".to_owned(), Json::String("http".to_owned()));
                    }
                }
                return Json::Object(rest);
            }
        }
    }
    if matches!(object.get("type"), Some(Json::String(kind)) if kind == "local") {
        if let Some(raw_command) = object.get("command").and_then(Json::as_str) {
            let trimmed = raw_command.trim();
            if !trimmed.is_empty() {
                let mut next = object.clone();
                next.insert("type".to_owned(), Json::String("stdio".to_owned()));
                next.insert("command".to_owned(), Json::String(trimmed.to_owned()));
                return Json::Object(next);
            }
        }
    }
    config.clone()
}

fn read_open_code_mcp_servers(parsed: &Map<String, Json>) -> Map<String, Json> {
    let servers = normalize_mcp_server_map(parsed.get("mcp"));
    let mut normalized = Map::new();
    for (name, config) in servers {
        normalized.insert(name, normalize_open_code_mcp_config(&config));
    }
    normalized
}

fn read_toml_mcp_servers(parsed: &Map<String, Json>) -> Map<String, Json> {
    let value = match parsed.get("mcp_servers") {
        Some(Json::Null) | None => parsed.get("mcpServers"),
        Some(value) => Some(value),
    };
    normalize_mcp_server_map(value)
}

fn read_mcp_servers_from_source_file(
    file_path: &Path,
    format: McpConfigFormat,
) -> Map<String, Json> {
    let Ok(raw) = std::fs::read_to_string(file_path) else {
        return Map::new();
    };
    if format == McpConfigFormat::CodexToml {
        let Ok(parsed) = parse_toml_object(&raw) else {
            return Map::new();
        };
        return read_toml_mcp_servers(&parsed);
    }
    let Ok(parsed) = serde_json::from_str::<Json>(&raw) else {
        return Map::new();
    };
    let Json::Object(object) = parsed else {
        return Map::new();
    };
    if format == McpConfigFormat::McpJson {
        read_open_code_mcp_servers(&object)
    } else {
        read_wrapped_mcp_servers(&object)
    }
}

fn collect_existing_mcp_server_name_keys(
    target_scope: &str,
    workspace_path: Option<&str>,
    home: &Path,
) -> HashSet<String> {
    let mut name_keys = HashSet::new();
    if let Some(target_config_path) =
        resolve_mcp_config_path_for_scope(target_scope, workspace_path, home)
    {
        let parsed = read_json_file_or_empty(&target_config_path);
        for name in read_witcode_mcp_servers(&parsed).keys() {
            name_keys.insert(normalize_mcp_server_name_key(name));
        }
    }
    name_keys
}

// ── Config mutation helpers ──────────────────────────────────────────────────

fn add_mcp_server_to_witcode_config(file_path: &Path, name: &str, config: &Json) -> SyncResult<()> {
    update_json_object_file_result(file_path, |current| {
        let mut mcp = current
            .get("mcp")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let mut servers = read_witcode_mcp_servers(&current);
        servers.insert(name.to_owned(), config.clone());
        mcp.insert("servers".to_owned(), Json::Object(servers));
        let mut next = current.clone();
        next.insert("mcp".to_owned(), Json::Object(mcp));
        Ok(next)
    })
}

fn read_string_array(value: Option<&Json>) -> Vec<String> {
    match value {
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(Json::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn add_plugin_dir_to_config(file_path: &Path, plugin_path: &Path) -> SyncResult<()> {
    let resolved_plugin_path = resolve_path(plugin_path);
    update_json_object_file_result(file_path, |current| {
        let mut plugins = current
            .get("plugins")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let dirs = read_string_array(plugins.get("dirs"));
        if dirs
            .iter()
            .any(|item| resolve_path(item) == resolved_plugin_path)
        {
            return Ok(current);
        }
        let mut next_dirs = dirs;
        next_dirs.push(path_to_string(&resolved_plugin_path));
        plugins.insert(
            "dirs".to_owned(),
            Json::Array(next_dirs.into_iter().map(Json::String).collect()),
        );
        let mut next = current.clone();
        next.insert("plugins".to_owned(), Json::Object(plugins));
        Ok(next)
    })
}

fn collect_configured_plugin_ids(config_path: &Path) -> HashSet<String> {
    let parsed = read_json_file_or_empty(config_path);
    let plugins = parsed.get("plugins").and_then(Json::as_object);
    let mut ids = HashSet::new();
    for plugin_path in read_string_array(plugins.and_then(|plugins| plugins.get("dirs"))) {
        if let Some(metadata) = read_plugin_metadata(&resolve_path(&plugin_path)) {
            ids.insert(metadata.id.to_lowercase());
        }
    }
    ids
}

// ── Candidates ───────────────────────────────────────────────────────────────

struct SkillImportCandidate {
    agent: &'static str,
    name: String,
    name_key: String,
    version: Option<String>,
    source_root_scope: &'static str,
    source_root_path: PathBuf,
    source_path: PathBuf,
    target_root: PathBuf,
    target_path: PathBuf,
    scope: &'static str,
}

struct CommandImportCandidate {
    agent: &'static str,
    argument_hint: Option<String>,
    description: Option<String>,
    name: String,
    name_key: String,
    source_path: PathBuf,
    source_relative_path: PathBuf,
    source_root_path: PathBuf,
    source_root_scope: &'static str,
    target_path: PathBuf,
    target_root: PathBuf,
    scope: &'static str,
}

struct PluginImportCandidate {
    agent: &'static str,
    id: String,
    name: String,
    source_path: PathBuf,
    source_root_path: PathBuf,
    source_root_scope: &'static str,
    target_path: PathBuf,
    version: Option<String>,
    scope: &'static str,
}

struct McpImportCandidate {
    agent: &'static str,
    name: String,
    name_key: String,
    config: Json,
    source_root_scope: &'static str,
    source_root_path: PathBuf,
    source_path: String,
}

fn collect_skill_import_candidates(
    home: &Path,
    workspace_path: Option<&str>,
) -> Vec<SkillImportCandidate> {
    let mut candidates = Vec::new();
    let mut seen_source_paths: HashSet<PathBuf> = HashSet::new();
    for root in external_skill_roots(home, workspace_path) {
        if !exists_readdir(&root.root_path) {
            continue;
        }
        for skill_path in collect_skill_markdown_paths(&root.root_path) {
            if !seen_source_paths.insert(skill_path.clone()) {
                continue;
            }
            let Some(source_dir) = skill_path.parent() else {
                continue;
            };
            let Some(target_root) = resolve_candidate_target_root(root.scope, workspace_path, home)
            else {
                continue;
            };
            let (name, version) = read_skill_metadata(&skill_path);
            let directory_name = source_dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let target_path = target_root.join(directory_name);
            candidates.push(SkillImportCandidate {
                agent: root.agent,
                name_key: normalize_skill_name_key(&name),
                name,
                version,
                source_root_scope: if root.scope == "workspace" {
                    "project"
                } else {
                    "global"
                },
                source_root_path: root.root_path.clone(),
                source_path: source_dir.to_path_buf(),
                target_root,
                target_path,
                scope: root.scope,
            });
        }
    }
    candidates
}

fn collect_command_import_candidates(
    home: &Path,
    workspace_path: Option<&str>,
) -> Vec<CommandImportCandidate> {
    let mut candidates = Vec::new();
    let mut seen_source_paths: HashSet<PathBuf> = HashSet::new();
    for root in external_command_roots(home, workspace_path) {
        if !exists_readdir(&root.root_path) {
            continue;
        }
        for command_path in collect_command_markdown_paths(&root.root_path) {
            if !seen_source_paths.insert(command_path.clone()) {
                continue;
            }
            let Some(target_root) =
                resolve_command_candidate_target_root(root.scope, workspace_path, home)
            else {
                continue;
            };
            let metadata = read_command_metadata(&command_path, &root.root_path);
            let source_relative_path = command_path
                .strip_prefix(&root.root_path)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| {
                    PathBuf::from(relative_path_string(&root.root_path, &command_path))
                });
            let target_path = target_root.join(&source_relative_path);
            candidates.push(CommandImportCandidate {
                agent: root.agent,
                argument_hint: metadata.argument_hint,
                description: metadata.description,
                name_key: normalize_command_name_key(&metadata.name),
                name: metadata.name,
                source_path: command_path,
                source_relative_path,
                source_root_path: root.root_path.clone(),
                source_root_scope: if root.scope == "workspace" {
                    "project"
                } else {
                    "global"
                },
                target_path,
                target_root,
                scope: root.scope,
            });
        }
    }
    candidates
}

fn collect_plugin_import_candidates(
    home: &Path,
    workspace_path: Option<&str>,
) -> Vec<PluginImportCandidate> {
    let mut candidates = Vec::new();
    let mut seen_source_paths: HashSet<PathBuf> = HashSet::new();
    for root in external_plugin_roots(home, workspace_path) {
        if !exists_readdir(&root.root_path) {
            continue;
        }
        for plugin_path in collect_plugin_paths(&root.root_path) {
            if !seen_source_paths.insert(plugin_path.clone()) {
                continue;
            }
            let Some(target_root) =
                resolve_plugin_candidate_target_root(root.scope, workspace_path, home)
            else {
                continue;
            };
            let Some(metadata) = read_plugin_metadata(&plugin_path) else {
                continue;
            };
            let directory_name = plugin_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let target_path = target_root.join(directory_name);
            candidates.push(PluginImportCandidate {
                agent: root.agent,
                id: metadata.id,
                name: metadata.name,
                version: metadata.version,
                source_root_scope: if root.scope == "workspace" {
                    "project"
                } else {
                    "global"
                },
                source_root_path: root.root_path.clone(),
                source_path: plugin_path,
                target_path,
                scope: root.scope,
            });
        }
    }
    candidates
}

fn collect_mcp_import_candidates(
    home: &Path,
    workspace_path: Option<&str>,
) -> Vec<McpImportCandidate> {
    let mut candidates = Vec::new();
    let mut seen_source_names: HashSet<String> = HashSet::new();
    for root in external_mcp_roots(home, workspace_path) {
        if !lstat_exists(&root.root_path) {
            continue;
        }
        let server_map = read_mcp_servers_from_source_file(&root.root_path, root.format);
        for (name, config) in server_map {
            let source_path = format!("{}#{}", path_to_string(&root.root_path), name);
            let seen_key = format!("{}:{}", root.agent, source_path);
            if !seen_source_names.insert(seen_key) {
                continue;
            }
            candidates.push(McpImportCandidate {
                agent: root.agent,
                name_key: normalize_mcp_server_name_key(&name),
                config: strip_external_mcp_timeout_fields(&config),
                name,
                source_root_scope: if root.scope == "workspace" {
                    "project"
                } else {
                    "global"
                },
                source_root_path: root.root_path.clone(),
                source_path,
            });
        }
    }
    candidates
}

// ── Skip reasons ─────────────────────────────────────────────────────────────

fn skill_skip_reason(
    candidate: &SkillImportCandidate,
    existing_name_keys: &mut HashMap<PathBuf, HashSet<String>>,
) -> Option<&'static str> {
    if exists_readdir(&candidate.target_path) {
        return Some("targetExists");
    }
    if !existing_name_keys.contains_key(&candidate.target_root) {
        let keys = collect_existing_skill_name_keys(&candidate.target_root);
        existing_name_keys.insert(candidate.target_root.clone(), keys);
    }
    if existing_name_keys
        .get(&candidate.target_root)
        .is_some_and(|keys| keys.contains(&candidate.name_key))
    {
        return Some("sameNameExists");
    }
    None
}

fn command_skip_reason(
    candidate: &CommandImportCandidate,
    existing_name_keys: &mut HashMap<PathBuf, HashSet<String>>,
) -> Option<&'static str> {
    if lstat_exists(&candidate.target_path) {
        return Some("targetExists");
    }
    if !existing_name_keys.contains_key(&candidate.target_root) {
        let keys = collect_existing_command_name_keys(&candidate.target_root);
        existing_name_keys.insert(candidate.target_root.clone(), keys);
    }
    if existing_name_keys
        .get(&candidate.target_root)
        .is_some_and(|keys| keys.contains(&candidate.name_key))
    {
        return Some("sameNameExists");
    }
    None
}

fn plugin_skip_reason(
    candidate: &PluginImportCandidate,
    existing_plugin_ids: &mut HashMap<PathBuf, HashSet<String>>,
    workspace_path: Option<&str>,
    home: &Path,
    target_scope: &str,
) -> Option<&'static str> {
    if lstat_exists(&candidate.target_path) {
        return Some("targetExists");
    }
    let Some(config_path) =
        resolve_plugin_config_path_for_scope(target_scope, workspace_path, home)
    else {
        return Some("targetExists");
    };
    if !existing_plugin_ids.contains_key(&config_path) {
        let ids = collect_configured_plugin_ids(&config_path);
        existing_plugin_ids.insert(config_path.clone(), ids);
    }
    if existing_plugin_ids
        .get(&config_path)
        .is_some_and(|ids| ids.contains(&candidate.id.to_lowercase()))
    {
        return Some("sameNameExists");
    }
    None
}

fn mcp_skip_reason(
    candidate: &McpImportCandidate,
    existing_name_keys: &mut HashMap<String, HashSet<String>>,
    workspace_path: Option<&str>,
    home: &Path,
    target_scope: &str,
) -> Option<&'static str> {
    if !existing_name_keys.contains_key(target_scope) {
        let keys = collect_existing_mcp_server_name_keys(target_scope, workspace_path, home);
        existing_name_keys.insert(target_scope.to_owned(), keys);
    }
    if existing_name_keys
        .get(target_scope)
        .is_some_and(|keys| keys.contains(&candidate.name_key))
    {
        return Some("sameNameExists");
    }
    None
}

// ── Root summaries ───────────────────────────────────────────────────────────

fn sort_summaries(summaries: &mut [SourceRootSummary]) {
    summaries.sort_by(|left, right| {
        locale_compare(left.scope, right.scope)
            .then_with(|| locale_compare(&left.path, &right.path))
    });
}

fn build_skill_source_root_summaries(
    candidates: &[&SkillImportCandidate],
) -> Vec<SourceRootSummary> {
    let mut existing_name_keys: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut grouped: Vec<(&'static str, PathBuf, Vec<&SkillImportCandidate>)> = Vec::new();
    for candidate in candidates {
        if let Some((_, _, group)) = grouped.iter_mut().find(|(scope, path, _)| {
            *scope == candidate.source_root_scope && *path == candidate.source_root_path
        }) {
            group.push(candidate);
        } else {
            grouped.push((
                candidate.source_root_scope,
                candidate.source_root_path.clone(),
                vec![*candidate],
            ));
        }
    }
    let mut summaries = Vec::new();
    for (scope, path, group) in grouped {
        let mut importable_count = 0usize;
        let mut skills = Vec::new();
        for candidate in &group {
            let skip_reason = skill_skip_reason(candidate, &mut existing_name_keys);
            let importable = skip_reason.is_none();
            if importable {
                importable_count += 1;
            }
            skills.push(SourceSkillSummary {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                importable,
                skip_reason,
                version: candidate.version.clone(),
            });
        }
        skills.sort_by(|left, right| locale_compare(&left.name, &right.name));
        summaries.push(SourceRootSummary {
            scope,
            path: path_to_string(&path),
            discovered_count: group.len(),
            importable_count,
            skipped_count: Some(group.len() - importable_count),
            skills: Some(skills),
            commands: None,
            plugins: None,
            mcp_servers: None,
        });
    }
    sort_summaries(&mut summaries);
    summaries
}

fn build_command_source_root_summaries(
    candidates: &[&CommandImportCandidate],
) -> Vec<SourceRootSummary> {
    let mut existing_name_keys: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut grouped: Vec<(&'static str, PathBuf, Vec<&CommandImportCandidate>)> = Vec::new();
    for candidate in candidates {
        if let Some((_, _, group)) = grouped.iter_mut().find(|(scope, path, _)| {
            *scope == candidate.source_root_scope && *path == candidate.source_root_path
        }) {
            group.push(candidate);
        } else {
            grouped.push((
                candidate.source_root_scope,
                candidate.source_root_path.clone(),
                vec![*candidate],
            ));
        }
    }
    let mut summaries = Vec::new();
    for (scope, path, group) in grouped {
        let mut importable_count = 0usize;
        let mut commands = Vec::new();
        for candidate in &group {
            let skip_reason = command_skip_reason(candidate, &mut existing_name_keys);
            let importable = skip_reason.is_none();
            if importable {
                importable_count += 1;
            }
            commands.push(SourceCommandSummary {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                importable,
                skip_reason,
                description: candidate.description.clone(),
                argument_hint: candidate.argument_hint.clone(),
            });
        }
        commands.sort_by(|left, right| locale_compare(&left.name, &right.name));
        summaries.push(SourceRootSummary {
            scope,
            path: path_to_string(&path),
            discovered_count: group.len(),
            importable_count,
            skipped_count: Some(group.len() - importable_count),
            skills: None,
            commands: Some(commands),
            plugins: None,
            mcp_servers: None,
        });
    }
    sort_summaries(&mut summaries);
    summaries
}

fn build_plugin_source_root_summaries(
    candidates: &[&PluginImportCandidate],
    workspace_path: Option<&str>,
    home: &Path,
) -> Vec<SourceRootSummary> {
    let mut existing_plugin_ids: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut grouped: Vec<(&'static str, PathBuf, Vec<&PluginImportCandidate>)> = Vec::new();
    for candidate in candidates {
        if let Some((_, _, group)) = grouped.iter_mut().find(|(scope, path, _)| {
            *scope == candidate.source_root_scope && *path == candidate.source_root_path
        }) {
            group.push(candidate);
        } else {
            grouped.push((
                candidate.source_root_scope,
                candidate.source_root_path.clone(),
                vec![*candidate],
            ));
        }
    }
    let mut summaries = Vec::new();
    for (scope, path, group) in grouped {
        let mut importable_count = 0usize;
        let mut plugins = Vec::new();
        for candidate in &group {
            let skip_reason = plugin_skip_reason(
                candidate,
                &mut existing_plugin_ids,
                workspace_path,
                home,
                candidate.source_root_scope,
            );
            let importable = skip_reason.is_none();
            if importable {
                importable_count += 1;
            }
            plugins.push(SourcePluginSummary {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                importable,
                skip_reason,
                version: candidate.version.clone(),
            });
        }
        plugins.sort_by(|left, right| locale_compare(&left.name, &right.name));
        summaries.push(SourceRootSummary {
            scope,
            path: path_to_string(&path),
            discovered_count: group.len(),
            importable_count,
            skipped_count: Some(group.len() - importable_count),
            skills: None,
            commands: None,
            plugins: Some(plugins),
            mcp_servers: None,
        });
    }
    sort_summaries(&mut summaries);
    summaries
}

fn build_mcp_source_root_summaries(
    candidates: &[&McpImportCandidate],
    workspace_path: Option<&str>,
    home: &Path,
) -> Vec<SourceRootSummary> {
    let mut existing_name_keys: HashMap<String, HashSet<String>> = HashMap::new();
    let mut grouped: Vec<(&'static str, PathBuf, Vec<&McpImportCandidate>)> = Vec::new();
    for candidate in candidates {
        if let Some((_, _, group)) = grouped.iter_mut().find(|(scope, path, _)| {
            *scope == candidate.source_root_scope && *path == candidate.source_root_path
        }) {
            group.push(candidate);
        } else {
            grouped.push((
                candidate.source_root_scope,
                candidate.source_root_path.clone(),
                vec![*candidate],
            ));
        }
    }
    let mut summaries = Vec::new();
    for (scope, path, group) in grouped {
        let mut importable_count = 0usize;
        let mut mcp_servers = Vec::new();
        for candidate in &group {
            let skip_reason = mcp_skip_reason(
                candidate,
                &mut existing_name_keys,
                workspace_path,
                home,
                candidate.source_root_scope,
            );
            let importable = skip_reason.is_none();
            if importable {
                importable_count += 1;
            }
            mcp_servers.push(SourceMcpServerSummary {
                name: candidate.name.clone(),
                path: candidate.source_path.clone(),
                importable,
                skip_reason,
            });
        }
        mcp_servers.sort_by(|left, right| locale_compare(&left.name, &right.name));
        summaries.push(SourceRootSummary {
            scope,
            path: path_to_string(&path),
            discovered_count: group.len(),
            importable_count,
            skipped_count: Some(group.len() - importable_count),
            skills: None,
            commands: None,
            plugins: None,
            mcp_servers: Some(mcp_servers),
        });
    }
    sort_summaries(&mut summaries);
    summaries
}

// ── Discovery builders ───────────────────────────────────────────────────────

fn sorted_source_paths(candidates: impl Iterator<Item = PathBuf>) -> Vec<String> {
    let mut paths = dedupe_strings(candidates.map(|path| path_to_string(&path)));
    paths.sort_by(|left, right| locale_compare(left, right));
    paths
}

fn build_skills_discovery(home: &Path, workspace_path: Option<&str>) -> DiscoveryResult {
    let candidates = collect_skill_import_candidates(home, workspace_path);
    let mut agents = Vec::new();
    for source in &SKILL_AGENT_SOURCES {
        let agent = source.agent;
        let agent_candidates: Vec<&SkillImportCandidate> = candidates
            .iter()
            .filter(|candidate| candidate.agent == agent)
            .collect();
        let discovered_count = agent_candidates.len();
        let source_paths = sorted_source_paths(
            agent_candidates
                .iter()
                .map(|candidate| candidate.source_root_path.clone()),
        );
        let source_roots = build_skill_source_root_summaries(&agent_candidates);
        let mut existing_name_keys: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        let importable_count = agent_candidates
            .iter()
            .filter(|candidate| skill_skip_reason(candidate, &mut existing_name_keys).is_none())
            .count();
        agents.push(AgentSummary {
            agent: agent.to_owned(),
            discovered: discovered_count > 0,
            categories: vec![CategorySummary {
                category: "skills",
                discovered_count,
                importable_count,
                skipped_count: Some(discovered_count - importable_count),
                source_paths: Some(source_paths),
                source_roots: Some(source_roots),
                selected_by_default: importable_count > 0,
            }],
        });
    }
    DiscoveryResult {
        agents: agents
            .into_iter()
            .filter(|agent| agent.discovered)
            .collect(),
    }
}

fn build_commands_discovery(home: &Path, workspace_path: Option<&str>) -> DiscoveryResult {
    let candidates = collect_command_import_candidates(home, workspace_path);
    let mut agents = Vec::new();
    for source in &COMMAND_AGENT_SOURCES {
        let agent = source.agent;
        let agent_candidates: Vec<&CommandImportCandidate> = candidates
            .iter()
            .filter(|candidate| candidate.agent == agent)
            .collect();
        let discovered_count = agent_candidates.len();
        let source_paths = sorted_source_paths(
            agent_candidates
                .iter()
                .map(|candidate| candidate.source_root_path.clone()),
        );
        let source_roots = build_command_source_root_summaries(&agent_candidates);
        let mut existing_name_keys: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        let importable_count = agent_candidates
            .iter()
            .filter(|candidate| command_skip_reason(candidate, &mut existing_name_keys).is_none())
            .count();
        agents.push(AgentSummary {
            agent: agent.to_owned(),
            discovered: discovered_count > 0,
            categories: vec![CategorySummary {
                category: "commands",
                discovered_count,
                importable_count,
                skipped_count: Some(discovered_count - importable_count),
                source_paths: Some(source_paths),
                source_roots: Some(source_roots),
                selected_by_default: false,
            }],
        });
    }
    DiscoveryResult {
        agents: agents
            .into_iter()
            .filter(|agent| agent.discovered)
            .collect(),
    }
}

fn build_plugins_discovery(home: &Path, workspace_path: Option<&str>) -> DiscoveryResult {
    let candidates = collect_plugin_import_candidates(home, workspace_path);
    let mut agents = Vec::new();
    for source in &PLUGIN_AGENT_SOURCES {
        let agent = source.agent;
        let agent_candidates: Vec<&PluginImportCandidate> = candidates
            .iter()
            .filter(|candidate| candidate.agent == agent)
            .collect();
        let discovered_count = agent_candidates.len();
        let source_paths = sorted_source_paths(
            agent_candidates
                .iter()
                .map(|candidate| candidate.source_root_path.clone()),
        );
        let source_roots =
            build_plugin_source_root_summaries(&agent_candidates, workspace_path, home);
        let mut existing_plugin_ids: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        let importable_count = agent_candidates
            .iter()
            .filter(|candidate| {
                plugin_skip_reason(
                    candidate,
                    &mut existing_plugin_ids,
                    workspace_path,
                    home,
                    candidate.source_root_scope,
                )
                .is_none()
            })
            .count();
        agents.push(AgentSummary {
            agent: agent.to_owned(),
            discovered: discovered_count > 0,
            categories: vec![CategorySummary {
                category: "plugins",
                discovered_count,
                importable_count,
                skipped_count: Some(discovered_count - importable_count),
                source_paths: Some(source_paths),
                source_roots: Some(source_roots),
                selected_by_default: false,
            }],
        });
    }
    DiscoveryResult {
        agents: agents
            .into_iter()
            .filter(|agent| agent.discovered)
            .collect(),
    }
}

fn build_mcp_discovery(home: &Path, workspace_path: Option<&str>) -> DiscoveryResult {
    let candidates = collect_mcp_import_candidates(home, workspace_path);
    let mut agents = Vec::new();
    for source in &MCP_AGENT_SOURCES {
        let agent = source.agent;
        let agent_candidates: Vec<&McpImportCandidate> = candidates
            .iter()
            .filter(|candidate| candidate.agent == agent)
            .collect();
        let discovered_count = agent_candidates.len();
        let source_paths = sorted_source_paths(
            agent_candidates
                .iter()
                .map(|candidate| candidate.source_root_path.clone()),
        );
        let source_roots = build_mcp_source_root_summaries(&agent_candidates, workspace_path, home);
        let mut existing_name_keys: HashMap<String, HashSet<String>> = HashMap::new();
        let importable_count = agent_candidates
            .iter()
            .filter(|candidate| {
                mcp_skip_reason(
                    candidate,
                    &mut existing_name_keys,
                    workspace_path,
                    home,
                    candidate.source_root_scope,
                )
                .is_none()
            })
            .count();
        agents.push(AgentSummary {
            agent: agent.to_owned(),
            discovered: discovered_count > 0,
            categories: vec![CategorySummary {
                category: "mcpServers",
                discovered_count,
                importable_count,
                skipped_count: Some(discovered_count - importable_count),
                source_paths: Some(source_paths),
                source_roots: Some(source_roots),
                selected_by_default: false,
            }],
        });
    }
    DiscoveryResult {
        agents: agents
            .into_iter()
            .filter(|agent| agent.discovered)
            .collect(),
    }
}

// ── Import task implementations ──────────────────────────────────────────────

fn path_selected(selected: Option<&[String]>, path: &Path) -> bool {
    match selected {
        None => true,
        Some(selected) => {
            let path_string = path_to_string(path);
            selected.iter().any(|entry| entry == &path_string)
        }
    }
}

fn import_skills_for_agent(
    home: &Path,
    workspace_path: Option<&str>,
    agent: &str,
    source_scope: Option<&str>,
    target_scope: Option<&str>,
    import_mode: &str,
    skill_paths: Option<&[String]>,
) -> TaskImportResult {
    let candidates: Vec<SkillImportCandidate> =
        collect_skill_import_candidates(home, workspace_path)
            .into_iter()
            .filter(|candidate| {
                candidate.agent == agent
                    && source_scope.is_none_or(|scope| candidate.source_root_scope == scope)
                    && path_selected(skill_paths, &candidate.source_path)
            })
            .collect();
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let mut failed_count = 0usize;
    let mut skill_results = Vec::new();
    let mut existing_name_keys: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for candidate in candidates {
        let selected_target_root = match target_scope {
            Some(scope) => resolve_target_root_for_scope(scope, workspace_path, home),
            None => Some(candidate.target_root.clone()),
        };
        let Some(selected_target_root) = selected_target_root else {
            skipped_count += 1;
            skill_results.push(SkillImportResult {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some("targetExists"),
                version: candidate.version.clone(),
            });
            continue;
        };
        let directory_name = candidate
            .source_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let target_candidate = SkillImportCandidate {
            agent: candidate.agent,
            name: candidate.name.clone(),
            name_key: candidate.name_key.clone(),
            version: candidate.version.clone(),
            source_root_scope: candidate.source_root_scope,
            source_root_path: candidate.source_root_path.clone(),
            source_path: candidate.source_path.clone(),
            target_root: selected_target_root.clone(),
            target_path: selected_target_root.join(directory_name),
            scope: candidate.scope,
        };
        if let Some(skip_reason) = skill_skip_reason(&target_candidate, &mut existing_name_keys) {
            skipped_count += 1;
            skill_results.push(SkillImportResult {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some(skip_reason),
                version: candidate.version.clone(),
            });
            continue;
        }
        let attempt = (|| -> std::io::Result<()> {
            if let Some(parent) = target_candidate.target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            import_skill_directory(
                &candidate.source_path,
                &target_candidate.target_path,
                import_mode,
            )
        })();
        match attempt {
            Ok(()) => {
                imported_count += 1;
                if let Some(keys) = existing_name_keys.get_mut(&target_candidate.target_root) {
                    keys.insert(candidate.name_key.clone());
                }
                skill_results.push(SkillImportResult {
                    name: candidate.name.clone(),
                    path: path_to_string(&candidate.source_path),
                    source_scope: candidate.source_root_scope,
                    status: "imported",
                    skip_reason: None,
                    version: candidate.version.clone(),
                });
            }
            Err(_) => {
                failed_count += 1;
                skill_results.push(SkillImportResult {
                    name: candidate.name.clone(),
                    path: path_to_string(&candidate.source_path),
                    source_scope: candidate.source_root_scope,
                    status: "failed",
                    skip_reason: None,
                    version: candidate.version.clone(),
                });
            }
        }
    }
    TaskImportResult {
        agent: agent.to_owned(),
        category: "skills".to_owned(),
        status: task_status(imported_count, failed_count),
        imported_count,
        skipped_count,
        failed_count,
        skill_results: Some(skill_results),
        command_results: None,
        plugin_results: None,
        mcp_server_results: None,
    }
}

fn task_status(imported_count: usize, failed_count: usize) -> &'static str {
    if failed_count > 0 {
        "failed"
    } else if imported_count > 0 {
        "success"
    } else {
        "skipped"
    }
}

fn import_commands_for_agent(
    home: &Path,
    workspace_path: Option<&str>,
    agent: &str,
    source_scope: Option<&str>,
    target_scope: Option<&str>,
    import_mode: &str,
    command_paths: Option<&[String]>,
) -> TaskImportResult {
    let candidates: Vec<CommandImportCandidate> =
        collect_command_import_candidates(home, workspace_path)
            .into_iter()
            .filter(|candidate| {
                candidate.agent == agent
                    && source_scope.is_none_or(|scope| candidate.source_root_scope == scope)
                    && path_selected(command_paths, &candidate.source_path)
            })
            .collect();
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let mut failed_count = 0usize;
    let mut command_results = Vec::new();
    let mut existing_name_keys: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for candidate in candidates {
        let selected_target_root = match target_scope {
            Some(scope) => resolve_command_target_root_for_scope(scope, workspace_path, home),
            None => Some(candidate.target_root.clone()),
        };
        let Some(selected_target_root) = selected_target_root else {
            skipped_count += 1;
            command_results.push(CommandImportResult {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some("targetExists"),
            });
            continue;
        };
        let target_candidate = CommandImportCandidate {
            agent: candidate.agent,
            argument_hint: candidate.argument_hint.clone(),
            description: candidate.description.clone(),
            name: candidate.name.clone(),
            name_key: candidate.name_key.clone(),
            source_path: candidate.source_path.clone(),
            source_relative_path: candidate.source_relative_path.clone(),
            source_root_path: candidate.source_root_path.clone(),
            source_root_scope: candidate.source_root_scope,
            target_path: selected_target_root.join(&candidate.source_relative_path),
            target_root: selected_target_root,
            scope: candidate.scope,
        };
        if let Some(skip_reason) = command_skip_reason(&target_candidate, &mut existing_name_keys) {
            skipped_count += 1;
            command_results.push(CommandImportResult {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some(skip_reason),
            });
            continue;
        }
        let attempt = (|| -> std::io::Result<()> {
            if let Some(parent) = target_candidate.target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            import_command_file(
                &candidate.source_path,
                &target_candidate.target_path,
                import_mode,
            )
        })();
        match attempt {
            Ok(()) => {
                imported_count += 1;
                if let Some(keys) = existing_name_keys.get_mut(&target_candidate.target_root) {
                    keys.insert(candidate.name_key.clone());
                }
                command_results.push(CommandImportResult {
                    name: candidate.name.clone(),
                    path: path_to_string(&candidate.source_path),
                    source_scope: candidate.source_root_scope,
                    status: "imported",
                    skip_reason: None,
                });
            }
            Err(_) => {
                failed_count += 1;
                command_results.push(CommandImportResult {
                    name: candidate.name.clone(),
                    path: path_to_string(&candidate.source_path),
                    source_scope: candidate.source_root_scope,
                    status: "failed",
                    skip_reason: None,
                });
            }
        }
    }
    TaskImportResult {
        agent: agent.to_owned(),
        category: "commands".to_owned(),
        status: task_status(imported_count, failed_count),
        imported_count,
        skipped_count,
        failed_count,
        skill_results: None,
        command_results: Some(command_results),
        plugin_results: None,
        mcp_server_results: None,
    }
}

fn import_plugins_for_agent(
    home: &Path,
    workspace_path: Option<&str>,
    agent: &str,
    source_scope: Option<&str>,
    target_scope: Option<&str>,
    import_mode: &str,
    plugin_paths: Option<&[String]>,
) -> TaskImportResult {
    let candidates: Vec<PluginImportCandidate> =
        collect_plugin_import_candidates(home, workspace_path)
            .into_iter()
            .filter(|candidate| {
                candidate.agent == agent
                    && source_scope.is_none_or(|scope| candidate.source_root_scope == scope)
                    && path_selected(plugin_paths, &candidate.source_path)
            })
            .collect();
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let mut failed_count = 0usize;
    let mut plugin_results = Vec::new();
    let mut existing_plugin_ids: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for candidate in candidates {
        let selected_target_scope = target_scope.unwrap_or(candidate.source_root_scope);
        let selected_target_root =
            resolve_plugin_target_root_for_scope(selected_target_scope, workspace_path, home);
        let selected_config_path =
            resolve_plugin_config_path_for_scope(selected_target_scope, workspace_path, home);
        let (Some(selected_target_root), Some(selected_config_path)) =
            (selected_target_root, selected_config_path)
        else {
            skipped_count += 1;
            plugin_results.push(PluginImportResult {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some("targetExists"),
                version: candidate.version.clone(),
            });
            continue;
        };
        let directory_name = candidate
            .source_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let target_candidate = PluginImportCandidate {
            agent: candidate.agent,
            id: candidate.id.clone(),
            name: candidate.name.clone(),
            source_path: candidate.source_path.clone(),
            source_root_path: candidate.source_root_path.clone(),
            source_root_scope: candidate.source_root_scope,
            target_path: selected_target_root.join(directory_name),
            version: candidate.version.clone(),
            scope: candidate.scope,
        };
        if let Some(skip_reason) = plugin_skip_reason(
            &target_candidate,
            &mut existing_plugin_ids,
            workspace_path,
            home,
            selected_target_scope,
        ) {
            skipped_count += 1;
            plugin_results.push(PluginImportResult {
                name: candidate.name.clone(),
                path: path_to_string(&candidate.source_path),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some(skip_reason),
                version: candidate.version.clone(),
            });
            continue;
        }
        let attempt = (|| -> SyncResult<()> {
            if let Some(parent) = target_candidate.target_path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| plain_error(error.to_string()))?;
            }
            import_plugin_directory(
                &candidate.source_path,
                &target_candidate.target_path,
                import_mode,
            )
            .map_err(|error| plain_error(error.to_string()))?;
            if let Err(error) =
                add_plugin_dir_to_config(&selected_config_path, &target_candidate.target_path)
            {
                let _ = remove_dir_all_if_exists(&target_candidate.target_path);
                return Err(error);
            }
            Ok(())
        })();
        match attempt {
            Ok(()) => {
                imported_count += 1;
                if let Some(ids) = existing_plugin_ids.get_mut(&selected_config_path) {
                    ids.insert(candidate.id.to_lowercase());
                }
                plugin_results.push(PluginImportResult {
                    name: candidate.name.clone(),
                    path: path_to_string(&candidate.source_path),
                    source_scope: candidate.source_root_scope,
                    status: "imported",
                    skip_reason: None,
                    version: candidate.version.clone(),
                });
            }
            Err(_) => {
                failed_count += 1;
                plugin_results.push(PluginImportResult {
                    name: candidate.name.clone(),
                    path: path_to_string(&candidate.source_path),
                    source_scope: candidate.source_root_scope,
                    status: "failed",
                    skip_reason: None,
                    version: candidate.version.clone(),
                });
            }
        }
    }
    TaskImportResult {
        agent: agent.to_owned(),
        category: "plugins".to_owned(),
        status: task_status(imported_count, failed_count),
        imported_count,
        skipped_count,
        failed_count,
        skill_results: None,
        command_results: None,
        plugin_results: Some(plugin_results),
        mcp_server_results: None,
    }
}

fn import_mcp_servers_for_agent(
    home: &Path,
    workspace_path: Option<&str>,
    agent: &str,
    source_scope: Option<&str>,
    target_scope: Option<&str>,
    mcp_server_paths: Option<&[String]>,
) -> TaskImportResult {
    let candidates: Vec<McpImportCandidate> = collect_mcp_import_candidates(home, workspace_path)
        .into_iter()
        .filter(|candidate| {
            candidate.agent == agent
                && source_scope.is_none_or(|scope| candidate.source_root_scope == scope)
                && match mcp_server_paths {
                    None => true,
                    Some(selected) => selected.iter().any(|entry| entry == &candidate.source_path),
                }
        })
        .collect();
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let mut failed_count = 0usize;
    let mut mcp_server_results = Vec::new();
    let mut existing_name_keys: HashMap<String, HashSet<String>> = HashMap::new();
    for candidate in candidates {
        let selected_target_scope = target_scope.unwrap_or(candidate.source_root_scope);
        let selected_config_path =
            resolve_mcp_config_path_for_scope(selected_target_scope, workspace_path, home);
        let Some(selected_config_path) = selected_config_path else {
            skipped_count += 1;
            mcp_server_results.push(McpServerImportResult {
                name: candidate.name.clone(),
                path: candidate.source_path.clone(),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some("sameNameExists"),
            });
            continue;
        };
        if let Some(skip_reason) = mcp_skip_reason(
            &candidate,
            &mut existing_name_keys,
            workspace_path,
            home,
            selected_target_scope,
        ) {
            skipped_count += 1;
            mcp_server_results.push(McpServerImportResult {
                name: candidate.name.clone(),
                path: candidate.source_path.clone(),
                source_scope: candidate.source_root_scope,
                status: "skipped",
                skip_reason: Some(skip_reason),
            });
            continue;
        }
        match add_mcp_server_to_witcode_config(
            &selected_config_path,
            &candidate.name,
            &candidate.config,
        ) {
            Ok(()) => {
                imported_count += 1;
                if let Some(keys) = existing_name_keys.get_mut(selected_target_scope) {
                    keys.insert(candidate.name_key.clone());
                }
                mcp_server_results.push(McpServerImportResult {
                    name: candidate.name.clone(),
                    path: candidate.source_path.clone(),
                    source_scope: candidate.source_root_scope,
                    status: "imported",
                    skip_reason: None,
                });
            }
            Err(_) => {
                failed_count += 1;
                mcp_server_results.push(McpServerImportResult {
                    name: candidate.name.clone(),
                    path: candidate.source_path.clone(),
                    source_scope: candidate.source_root_scope,
                    status: "failed",
                    skip_reason: None,
                });
            }
        }
    }
    TaskImportResult {
        agent: agent.to_owned(),
        category: "mcpServers".to_owned(),
        status: task_status(imported_count, failed_count),
        imported_count,
        skipped_count,
        failed_count,
        skill_results: None,
        command_results: None,
        plugin_results: None,
        mcp_server_results: Some(mcp_server_results),
    }
}
