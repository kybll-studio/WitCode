//! `subagents` service (`ISubagentsService`), native port of upstream
//! `packages/services/src/subagents/subagentsService.ts`.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::{Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{from_io, invalid_params, plain_error, AssetResult};
use crate::plugins::{
    read_installed_plugin_records, read_plugin_manifest_any, scan_official_plugin_cache_roots,
    InstalledPluginRecord,
};
use crate::subagent_markdown::{
    create_agent_state_id, create_plugin_agent_state_id, normalize_model_selection,
    parse_model_selection_strict, parse_saved_agent, parse_subagent_markdown,
    parse_subagent_markdown_selection, serialize_subagent_markdown, validate_and_normalize_config,
    AgentDiagnostic, AgentSummary, ModelSelection, ParseSubagentMarkdownInput, SubAgentConfigInput,
};
use crate::util::{
    args_from_value, ensure_dir, is_default_enabled_official_plugin, locale_compare,
    normalize_lexical, path_exists, path_is_inside, path_to_string, read_json_object_lossy,
    required_arg, resolve_config_path, to_wire, value_to_json, void_result, write_text_atomic,
};

const WITCODE_OFFICIAL_PLUGIN_MARKETPLACE: &str = "zcode-plugins-official";
const BUILT_IN_MODEL_DEFAULTS_REVISION: u32 = 1;

// ── Wire / state types ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsCapability {
    pub user_scope_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_scope_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsListResult {
    pub agents: Vec<AgentSummary>,
    pub user_agents: Vec<AgentSummary>,
    pub plugin_agents: Vec<AgentSummary>,
    pub capability: AgentsCapability,
    pub diagnostics: Vec<AgentDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentResult {
    pub agent: AgentSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentDirectoryResult {
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentsStateFile {
    built_in_model_defaults_revision: u32,
    built_in_model_selection_overrides: Map<String, Json>,
    built_in_model_inherit_parent: Vec<String>,
    plugin_agent_model_selection_overrides: Map<String, Json>,
    disabled_agent_ids: Vec<String>,
}

impl Default for AgentsStateFile {
    fn default() -> Self {
        Self {
            built_in_model_defaults_revision: BUILT_IN_MODEL_DEFAULTS_REVISION,
            built_in_model_selection_overrides: Map::new(),
            built_in_model_inherit_parent: Vec::new(),
            plugin_agent_model_selection_overrides: Map::new(),
            disabled_agent_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubagentsServiceOptions {
    pub paths: WitcodePaths,
    pub is_desktop_runtime: bool,
}

impl SubagentsServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            is_desktop_runtime: true,
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }

    pub fn with_desktop_runtime(mut self, value: bool) -> Self {
        self.is_desktop_runtime = value;
        self
    }
}

#[derive(Debug, Clone)]
pub struct SubagentsListParams {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub provider: Option<String>,
    pub mode: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgentSetEnabledParams {
    pub agent_id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct BuiltInModelOverrideParams {
    pub agent_name: String,
    pub model_selection: Option<Json>,
    pub inherit_parent_model: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct PluginAgentModelOverrideParams {
    pub agent_id: String,
    pub model_selection: Option<Json>,
}

#[derive(Debug, Clone)]
pub struct AgentConfigParams {
    pub agent_id: Option<String>,
    pub config: SubAgentConfigInput,
    pub old_file_path: Option<String>,
    pub provider: Option<String>,
    pub scope: Option<String>,
    pub workspace_path: Option<String>,
    pub workspace_identity: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgentDeleteParams {
    pub agent_id: String,
    pub file_path: String,
}

pub struct SubagentsService {
    paths: WitcodePaths,
    is_desktop_runtime: bool,
    write_lock: Mutex<()>,
}

impl SubagentsService {
    pub fn new(options: SubagentsServiceOptions) -> Self {
        Self {
            paths: options.paths,
            is_desktop_runtime: options.is_desktop_runtime,
            write_lock: Mutex::new(()),
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(SubagentsServiceOptions::with_base_dir(base_dir))
    }

    fn home_dir(&self) -> PathBuf {
        self.paths.agent_user_instructions_home_dir()
    }

    fn cli_config_path(&self) -> PathBuf {
        self.home_dir()
            .join(DATA_ROOT_DIR_NAME)
            .join("cli")
            .join("config.json")
    }

    fn witcode_storage_root(&self) -> PathBuf {
        let config = read_json_object_lossy(&self.cli_config_path()).unwrap_or_default();
        let storage_dir = config
            .get("storage")
            .and_then(Json::as_object)
            .and_then(|storage| storage.get("dir"))
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("~/.witcode");
        resolve_config_path(&self.home_dir(), storage_dir)
    }

    fn user_agents_root(&self) -> PathBuf {
        self.witcode_storage_root().join("agents")
    }

    fn state_file(&self) -> PathBuf {
        self.witcode_storage_root()
            .join("v2")
            .join("agents-state.json")
    }

    // ── RPC dispatch ────────────────────────────────────────────────────────

    pub async fn dispatch(
        &self,
        command: &str,
        arg: &witcode_rpc::Value,
    ) -> Result<witcode_rpc::Value, Error> {
        let args = args_from_value(arg);
        match command {
            "list" => {
                let params = parse_list_params(&args)?;
                to_wire(&self.list(params)?)
            }
            "setEnabled" => {
                let params = parse_set_enabled_params(&args)?;
                self.set_enabled(params)?;
                Ok(void_result())
            }
            "setBuiltInModelOverride" => {
                let params = parse_builtin_override_params(&args)?;
                self.set_built_in_model_override(params)?;
                Ok(void_result())
            }
            "setPluginAgentModelOverride" => {
                let params = parse_plugin_override_params(&args)?;
                self.set_plugin_agent_model_override(params)?;
                Ok(void_result())
            }
            "getPrimaryUserAgentsDirectory" => to_wire(&self.get_primary_user_agents_directory()?),
            "createAgent" => {
                let params = parse_agent_config_params(&args, "createAgent")?;
                to_wire(&self.create_agent(params)?)
            }
            "updateAgent" => {
                let params = parse_agent_config_params(&args, "updateAgent")?;
                to_wire(&self.update_agent(params)?)
            }
            "deleteAgent" => {
                let params = parse_delete_params(&args)?;
                self.delete_agent(params)?;
                Ok(void_result())
            }
            other => Err(crate::util::method_not_found(other)),
        }
    }

    // ── State persistence ───────────────────────────────────────────────────

    fn read_state(&self) -> AssetResult<AgentsStateFile> {
        read_agent_state_at_path(&self.state_file())
    }

    fn write_state(&self, state: &AgentsStateFile) -> AssetResult<()> {
        let path = self.state_file();
        if let Some(parent) = path.parent() {
            ensure_dir(parent)?;
        }
        let content = serde_json::to_string_pretty(state)
            .map_err(|error| plain_error(format!("Unable to serialize agent state: {error}")))?;
        write_text_atomic(&path, &content)
    }

    fn capability(&self) -> AgentsCapability {
        if self.is_desktop_runtime {
            AgentsCapability {
                user_scope_available: true,
                user_scope_reason: None,
            }
        } else {
            AgentsCapability {
                user_scope_available: false,
                user_scope_reason: Some("desktop_only".to_owned()),
            }
        }
    }

    // ── list ────────────────────────────────────────────────────────────────

    pub fn list(&self, params: SubagentsListParams) -> AssetResult<AgentsListResult> {
        let capability = self.capability();
        let mode = params.mode.as_deref().unwrap_or("allRuntimeScopes");
        if mode != "allRuntimeScopes" && mode != "settingsUserOnly" {
            return Err(invalid_params("list", "unknown mode"));
        }
        let mut diagnostics: Vec<AgentDiagnostic> = Vec::new();
        let state = self.read_state()?;
        let built_in_agents = create_built_in_agents(&state);

        let file_agents = self.discover_file_agents(
            &params.workspace_path,
            capability.user_scope_available,
            mode == "allRuntimeScopes",
            &mut diagnostics,
        );
        let mut sorted_user: Vec<AgentSummary> = file_agents
            .iter()
            .filter(|agent| agent.scope == "user")
            .cloned()
            .collect();
        sorted_user.sort_by(|left, right| locale_compare(&left.name, &right.name));
        let mut sorted_workspace: Vec<AgentSummary> = file_agents
            .iter()
            .filter(|agent| agent.scope == "workspace")
            .cloned()
            .collect();
        sorted_workspace.sort_by(|left, right| locale_compare(&left.name, &right.name));

        let mut reserved_names: Vec<String> = built_in_agents
            .iter()
            .map(|agent| agent.name.clone())
            .collect();
        reserved_names.extend(sorted_user.iter().map(|agent| agent.name.clone()));
        reserved_names.extend(sorted_workspace.iter().map(|agent| agent.name.clone()));

        let plugin_discovery =
            self.discover_plugin_agents(&state, &reserved_names, &mut diagnostics);

        let discovered_agents: Vec<AgentSummary> = if mode == "settingsUserOnly" {
            built_in_agents
                .iter()
                .cloned()
                .chain(sorted_user.iter().cloned())
                .collect()
        } else {
            let mut combined = Vec::new();
            combined.extend(built_in_agents.iter().cloned());
            combined.extend(sorted_user.iter().cloned());
            combined.extend(sorted_workspace.iter().cloned());
            combined.extend(plugin_discovery.runtime_agents.iter().cloned());
            apply_runtime_precedence(combined)
        };
        let agents = attach_enabled_state(discovered_agents, &state);
        let user_agents: Vec<AgentSummary> = agents
            .iter()
            .filter(|agent| agent.source == "user")
            .cloned()
            .collect();
        let plugin_agents = attach_enabled_state(plugin_discovery.profiles, &state);
        Ok(AgentsListResult {
            agents,
            user_agents,
            plugin_agents,
            capability,
            diagnostics,
        })
    }

    fn discover_file_agents(
        &self,
        workspace_path: &str,
        include_user_agents: bool,
        include_workspace_agents: bool,
        diagnostics: &mut Vec<AgentDiagnostic>,
    ) -> Vec<AgentSummary> {
        let mut roots: Vec<(&str, PathBuf)> = Vec::new();
        if include_user_agents {
            roots.push(("user", self.user_agents_root()));
        }
        if include_workspace_agents {
            roots.push((
                "workspace",
                PathBuf::from(workspace_path)
                    .join(".witcode")
                    .join("agents"),
            ));
        }
        let mut agents = Vec::new();
        for (scope, root_path) in roots {
            for agent_path in collect_agent_markdown_paths(&root_path, false) {
                let markdown = match std::fs::read_to_string(&agent_path) {
                    Ok(content) => content,
                    Err(_) => {
                        diagnostics.push(AgentDiagnostic {
                            code: "agent_read_failed".to_owned(),
                            message: format!("Failed to read agent Markdown: {agent_path}"),
                            path: Some(agent_path.clone()),
                        });
                        continue;
                    }
                };
                let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
                    content: &markdown,
                    path: &agent_path,
                    scope,
                });
                if let Some(diagnostic) = parsed.diagnostic {
                    diagnostics.push(diagnostic);
                    continue;
                }
                if let Some(mut agent) = parsed.agent {
                    if scope == "workspace" {
                        agent.project_path = Some(workspace_path.to_owned());
                    }
                    agents.push(agent);
                }
            }
        }
        agents
    }

    fn discover_plugin_agents(
        &self,
        state: &AgentsStateFile,
        reserved_names: &[String],
        diagnostics: &mut Vec<AgentDiagnostic>,
    ) -> PluginAgentDiscovery {
        let storage_root = self.witcode_storage_root();
        let cli_storage_root = if storage_root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "cli")
        {
            storage_root.clone()
        } else {
            storage_root.join("cli")
        };
        let plugin_storage_root = cli_storage_root.join("plugins");
        let plugin_config = self.read_plugin_config_summary();
        let records = self.read_enabled_plugin_records(&plugin_storage_root, &plugin_config);

        let mut parsed_agents: Vec<ParsedPluginAgent> = Vec::new();
        for record in &records {
            for agent_path in collect_plugin_agent_markdown_paths(Path::new(&record.install_path)) {
                let markdown = match std::fs::read_to_string(&agent_path) {
                    Ok(content) => content,
                    Err(_) => {
                        diagnostics.push(AgentDiagnostic {
                            code: "agent_read_failed".to_owned(),
                            message: format!("Failed to read plugin agent Markdown: {agent_path}"),
                            path: Some(agent_path.clone()),
                        });
                        continue;
                    }
                };
                let scope = if record.scope.as_deref() == Some("workspace") {
                    "workspace"
                } else {
                    "user"
                };
                let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
                    content: &markdown,
                    path: &agent_path,
                    scope,
                });
                if let Some(diagnostic) = parsed.diagnostic {
                    diagnostics.push(diagnostic);
                    continue;
                }
                if let Some(mut agent) = parsed.agent {
                    let id = create_plugin_agent_state_id(&record.id, &agent.name);
                    let bare_name = agent.name.clone();
                    agent.id = id;
                    agent.name = format!("{}:{}", record.name, bare_name);
                    agent.read_only = Some(true);
                    agent.source = "plugin".to_owned();
                    agent.plugin_id = Some(record.id.clone());
                    agent.plugin_name = Some(record.name.clone());
                    if record.scope.as_deref() == Some("workspace") {
                        agent.project_path = record.project_path.clone();
                    }
                    let agent = apply_plugin_agent_overrides(agent, state);
                    parsed_agents.push(ParsedPluginAgent {
                        agent,
                        bare_name,
                        plugin_name: record.name.clone(),
                    });
                }
            }
        }

        let mut reserved: HashSet<String> = ["general-purpose".to_owned(), "Explore".to_owned()]
            .into_iter()
            .collect();
        reserved.extend(reserved_names.iter().cloned());
        let mut bare_name_counts: HashMap<String, usize> = HashMap::new();
        for parsed in &parsed_agents {
            *bare_name_counts
                .entry(parsed.bare_name.clone())
                .or_insert(0) += 1;
        }

        let mut profiles: Vec<AgentSummary> = Vec::new();
        let mut runtime_agents: Vec<AgentSummary> = Vec::new();
        for parsed in parsed_agents {
            let count = bare_name_counts
                .get(&parsed.bare_name)
                .copied()
                .unwrap_or(0);
            profiles.push(parsed.agent.clone());
            runtime_agents.push(parsed.agent.clone());
            if count == 1 && !reserved.contains(&parsed.bare_name) {
                let alias_id = create_plugin_agent_state_id(
                    &format!("{}:alias", parsed.agent.id),
                    &parsed.bare_name,
                );
                let mut alias = parsed.agent.clone();
                alias.id = alias_id;
                alias.name = parsed.bare_name.clone();
                runtime_agents.push(alias);
            } else if reserved.contains(&parsed.bare_name) {
                diagnostics.push(AgentDiagnostic {
                    code: "agent_ambiguous_name".to_owned(),
                    message: format!(
                        "Plugin agent bare name conflicts with an existing profile; use {}:{}",
                        parsed.plugin_name, parsed.bare_name
                    ),
                    path: Some(parsed.agent.path.clone()),
                });
            } else if count > 1 {
                diagnostics.push(AgentDiagnostic {
                    code: "agent_ambiguous_name".to_owned(),
                    message: format!(
                        "Plugin agent bare name is ambiguous; use {}:{}",
                        parsed.plugin_name, parsed.bare_name
                    ),
                    path: Some(parsed.agent.path.clone()),
                });
            }
        }
        profiles.sort_by(|left, right| locale_compare(&left.name, &right.name));
        runtime_agents.sort_by(|left, right| locale_compare(&left.name, &right.name));
        PluginAgentDiscovery {
            profiles,
            runtime_agents,
        }
    }

    fn read_plugin_config_summary(&self) -> PluginConfigSummary {
        let Some(config) = read_json_object_lossy(&self.cli_config_path()) else {
            return PluginConfigSummary::default();
        };
        let plugins = config.get("plugins").and_then(Json::as_object);
        let mut enabled_plugins = HashMap::new();
        let mut suppressed_builtins = Vec::new();
        if let Some(plugins) = plugins {
            if let Some(Json::Object(map)) = plugins.get("enabledPlugins") {
                for (key, value) in map {
                    if let Some(flag) = value.as_bool() {
                        enabled_plugins.insert(key.clone(), flag);
                    }
                }
            }
            if let Some(Json::Array(items)) = plugins.get("suppressedBuiltins") {
                suppressed_builtins = items
                    .iter()
                    .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                    .collect();
            }
        }
        PluginConfigSummary {
            enabled_plugins,
            suppressed_builtins,
        }
    }

    fn read_enabled_plugin_records(
        &self,
        plugin_storage_root: &Path,
        config: &PluginConfigSummary,
    ) -> Vec<InstalledPluginRecord> {
        let installed = read_installed_plugin_records(plugin_storage_root);
        let mut records: Vec<InstalledPluginRecord> = installed
            .into_iter()
            .filter(|record| {
                let official_id = format!("@{WITCODE_OFFICIAL_PLUGIN_MARKETPLACE}");
                config.enabled_plugins.get(&record.id).copied() == Some(true)
                    && !(record.id.ends_with(&official_id)
                        && config.suppressed_builtins.contains(&record.id))
            })
            .collect();
        let mut seen_ids: HashSet<String> =
            records.iter().map(|record| record.id.clone()).collect();
        for cache_root in scan_official_plugin_cache_roots(plugin_storage_root) {
            let id = format!("{}@{WITCODE_OFFICIAL_PLUGIN_MARKETPLACE}", cache_root.name);
            if seen_ids.contains(&id) || config.suppressed_builtins.contains(&id) {
                continue;
            }
            let enabled = config
                .enabled_plugins
                .get(&id)
                .copied()
                .unwrap_or_else(|| is_default_enabled_official_plugin(&id));
            if !enabled {
                continue;
            }
            for version_root in &cache_root.version_roots {
                let Some(manifest) = read_plugin_manifest_any(version_root) else {
                    continue;
                };
                if manifest.get("name").and_then(Json::as_str) != Some(cache_root.name.as_str()) {
                    continue;
                }
                records.push(InstalledPluginRecord {
                    id: id.clone(),
                    install_path: path_to_string(version_root),
                    name: cache_root.name.clone(),
                    scope: Some("user".to_owned()),
                    project_path: None,
                });
                seen_ids.insert(id.clone());
                break;
            }
        }
        records
    }

    // ── Mutations ───────────────────────────────────────────────────────────

    pub fn set_enabled(&self, params: AgentSetEnabledParams) -> AssetResult<()> {
        let _guard = self.lock_writes();
        let mut state = self.read_state()?;
        let mut disabled: HashSet<String> = state.disabled_agent_ids.iter().cloned().collect();
        if params.enabled {
            disabled.remove(&params.agent_id);
        } else {
            disabled.insert(params.agent_id);
        }
        let mut next: Vec<String> = disabled.into_iter().collect();
        next.sort();
        state.disabled_agent_ids = next;
        self.write_state(&state)
    }

    pub fn set_built_in_model_override(
        &self,
        params: BuiltInModelOverrideParams,
    ) -> AssetResult<()> {
        let _guard = self.lock_writes();
        let mut state = self.read_state()?;
        let selection = normalize_model_selection(params.model_selection.as_ref())
            .map_err(|message| invalid_params("setBuiltInModelOverride", message))?;
        let mut inherit: HashSet<String> = state
            .built_in_model_inherit_parent
            .iter()
            .cloned()
            .collect();
        inherit.remove(&params.agent_name);
        if let Some(selection) = selection {
            let value = serde_json::to_value(&selection).map_err(|error| {
                plain_error(format!("Unable to serialize model selection: {error}"))
            })?;
            state
                .built_in_model_selection_overrides
                .insert(params.agent_name, value);
        } else {
            state
                .built_in_model_selection_overrides
                .remove(&params.agent_name);
            if params.inherit_parent_model == Some(true) {
                inherit.insert(params.agent_name);
            }
        }
        let inherit_values: Vec<String> = inherit.into_iter().collect();
        state.built_in_model_inherit_parent = parse_built_in_model_inherit_parent(&inherit_values);
        self.write_state(&state)
    }

    pub fn set_plugin_agent_model_override(
        &self,
        params: PluginAgentModelOverrideParams,
    ) -> AssetResult<()> {
        let _guard = self.lock_writes();
        if !params.agent_id.starts_with("plugin:") || params.agent_id.trim() != params.agent_id {
            return Err(plain_error("无效插件 Subagent 身份"));
        }
        let selection = normalize_model_selection(params.model_selection.as_ref())
            .map_err(|message| invalid_params("setPluginAgentModelOverride", message))?;
        let mut state = self.read_state()?;
        match selection {
            Some(selection) => {
                let value = serde_json::to_value(&selection).map_err(|error| {
                    plain_error(format!("Unable to serialize model selection: {error}"))
                })?;
                state
                    .plugin_agent_model_selection_overrides
                    .insert(params.agent_id, value);
            }
            None => {
                state
                    .plugin_agent_model_selection_overrides
                    .remove(&params.agent_id);
            }
        }
        self.write_state(&state)
    }

    pub fn get_primary_user_agents_directory(&self) -> AssetResult<AgentDirectoryResult> {
        let path = self.user_agents_root();
        ensure_dir(&path)?;
        Ok(AgentDirectoryResult {
            path: path_to_string(&path),
        })
    }

    pub fn create_agent(&self, params: AgentConfigParams) -> AssetResult<AgentResult> {
        let _guard = self.lock_writes();
        let normalized =
            validate_and_normalize_config(&params.config, true).map_err(plain_error)?;
        let scope = params.scope.as_deref().unwrap_or("user");
        if scope != "user" && scope != "workspace" {
            return Err(invalid_params("createAgent", "unknown scope"));
        }
        let workspace_path = if scope == "workspace" {
            Some(require_workspace_path(params.workspace_path.as_deref())?)
        } else {
            None
        };
        let agent_dir = if let Some(workspace_path) = workspace_path.as_deref() {
            PathBuf::from(workspace_path)
                .join(".witcode")
                .join("agents")
        } else {
            self.user_agents_root()
        };
        let file_name = format!("{}.md", normalized.name.trim().to_lowercase());
        let file_path = agent_dir.join(&file_name);
        ensure_dir(&agent_dir)?;
        if path_exists(&file_path) {
            return Err(plain_error(format!(
                "Agent file \"{file_name}\" already exists"
            )));
        }
        let content = serialize_subagent_markdown(&normalized);
        let agent = parse_saved_agent(
            &content,
            &path_to_string(&file_path),
            scope,
            workspace_path.as_deref(),
        )
        .map_err(plain_error)?;
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(plain_error(format!(
                    "Agent file \"{file_name}\" already exists"
                )))
            }
            Err(error) => return Err(from_io(error, "open", &file_path)),
        };
        file.write_all(content.as_bytes())
            .map_err(|error| from_io(error, "write", &file_path))?;
        file.flush()
            .map_err(|error| from_io(error, "write", &file_path))?;
        Ok(AgentResult { agent })
    }

    pub fn update_agent(&self, params: AgentConfigParams) -> AssetResult<AgentResult> {
        let _guard = self.lock_writes();
        let normalized =
            validate_and_normalize_config(&params.config, true).map_err(plain_error)?;
        let scope = params.scope.as_deref().unwrap_or("user");
        if scope != "user" && scope != "workspace" {
            return Err(invalid_params("updateAgent", "unknown scope"));
        }
        let workspace_path = if scope == "workspace" {
            Some(require_workspace_path(params.workspace_path.as_deref())?)
        } else {
            None
        };
        let agent_dir = if let Some(workspace_path) = workspace_path.as_deref() {
            PathBuf::from(workspace_path)
                .join(".witcode")
                .join("agents")
        } else {
            self.user_agents_root()
        };
        let file_name = format!("{}.md", normalized.name.trim().to_lowercase());
        let file_path = agent_dir.join(&file_name);
        ensure_dir(&agent_dir)?;

        let old_file_path = match params.old_file_path.as_deref() {
            Some(path) => Some(validate_agent_file_path(
                path,
                &self.user_agents_root(),
                "updateAgent",
            )?),
            None => None,
        };
        let changed_path = old_file_path
            .as_ref()
            .is_some_and(|old| normalize_lexical(old) != normalize_lexical(&file_path));
        if old_file_path.is_some() && changed_path && path_exists(&file_path) {
            return Err(plain_error(format!(
                "Agent file \"{file_name}\" already exists"
            )));
        }

        let content = serialize_subagent_markdown(&normalized);
        let agent = parse_saved_agent(
            &content,
            &path_to_string(&file_path),
            scope,
            workspace_path.as_deref(),
        )
        .map_err(plain_error)?;
        write_text_atomic(&file_path, &content)?;

        let previous_id = params.agent_id.unwrap_or_default();
        if !previous_id.is_empty() && previous_id != agent.id {
            self.migrate_disabled_agent_id(&previous_id, &agent.id)?;
        }
        if let Some(old_path) = old_file_path.as_ref() {
            if changed_path {
                match std::fs::remove_file(old_path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(from_io(error, "unlink", old_path)),
                }
            }
        }
        Ok(AgentResult { agent })
    }

    pub fn delete_agent(&self, params: AgentDeleteParams) -> AssetResult<()> {
        let _guard = self.lock_writes();
        let file_path =
            validate_agent_file_path(&params.file_path, &self.user_agents_root(), "deleteAgent")?;
        match std::fs::remove_file(&file_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(from_io(error, "unlink", &file_path)),
        }
        let mut state = self.read_state()?;
        let mut disabled: HashSet<String> = state.disabled_agent_ids.iter().cloned().collect();
        disabled.remove(&params.agent_id);
        let mut next: Vec<String> = disabled.into_iter().collect();
        next.sort();
        state.disabled_agent_ids = next;
        self.write_state(&state)
    }

    fn migrate_disabled_agent_id(&self, previous_id: &str, next_id: &str) -> AssetResult<()> {
        if previous_id == next_id {
            return Ok(());
        }
        let mut state = self.read_state()?;
        let mut disabled: HashSet<String> = state.disabled_agent_ids.iter().cloned().collect();
        if !disabled.remove(previous_id) {
            return Ok(());
        }
        disabled.insert(next_id.to_owned());
        let mut next: Vec<String> = disabled.into_iter().collect();
        next.sort();
        state.disabled_agent_ids = next;
        self.write_state(&state)
    }

    fn lock_writes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

// ── Free helpers ────────────────────────────────────────────────────────────

#[derive(Default)]
struct PluginConfigSummary {
    enabled_plugins: HashMap<String, bool>,
    suppressed_builtins: Vec<String>,
}

struct ParsedPluginAgent {
    agent: AgentSummary,
    bare_name: String,
    plugin_name: String,
}

struct PluginAgentDiscovery {
    profiles: Vec<AgentSummary>,
    runtime_agents: Vec<AgentSummary>,
}

fn read_agent_state_at_path(path: &Path) -> AssetResult<AgentsStateFile> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AgentsStateFile::default())
        }
        Err(error) => return Err(from_io(error, "open", path)),
    };
    let parsed: Json = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => return Ok(AgentsStateFile::default()),
    };
    let Json::Object(object) = parsed else {
        return Ok(AgentsStateFile::default());
    };

    let current_present = object.contains_key("builtInModelSelectionOverrides");
    let mut built_in_overrides: Map<String, Json> = Map::new();
    for name in ["general-purpose", "Explore"] {
        let selection = if current_present {
            object
                .get("builtInModelSelectionOverrides")
                .and_then(Json::as_object)
                .and_then(|map| map.get(name))
                .and_then(parse_model_selection_strict)
        } else {
            legacy_selection(&object, name)
        };
        if let Some(selection) = selection {
            if let Ok(value) = serde_json::to_value(&selection) {
                built_in_overrides.insert(name.to_owned(), value);
            }
        }
    }

    let stored_revision = object
        .get("builtInModelDefaultsRevision")
        .and_then(Json::as_f64)
        .unwrap_or(0.0);
    let revision_applied = stored_revision >= BUILT_IN_MODEL_DEFAULTS_REVISION as f64;
    if !revision_applied {
        built_in_overrides.clear();
    }

    let inherit_names = parse_built_in_model_inherit_parent(
        &object
            .get("builtInModelInheritParent")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
    );
    let built_in_model_inherit_parent: Vec<String> = inherit_names
        .into_iter()
        .filter(|name| !built_in_overrides.contains_key(name))
        .collect();

    let plugin_overrides_present = object.contains_key("pluginAgentModelSelectionOverrides");
    let mut plugin_overrides: Map<String, Json> = Map::new();
    if plugin_overrides_present {
        if let Some(Json::Object(map)) = object.get("pluginAgentModelSelectionOverrides") {
            for (id, candidate) in map {
                if !id.starts_with("plugin:") {
                    continue;
                }
                if let Some(selection) = parse_model_selection_strict(candidate) {
                    if let Ok(value) = serde_json::to_value(&selection) {
                        plugin_overrides.insert(id.clone(), value);
                    }
                }
            }
        }
    } else if let Some(Json::Object(legacy)) = object.get("pluginAgentModelOverrides") {
        for (id, value) in legacy {
            let Some(model) = value.as_str() else {
                continue;
            };
            if !id.starts_with("plugin:") {
                continue;
            }
            let thought = object
                .get("pluginAgentThoughtLevelOverrides")
                .and_then(Json::as_object)
                .and_then(|map| map.get(id))
                .and_then(Json::as_str);
            let mut frontmatter = Map::new();
            frontmatter.insert("model".to_owned(), Json::String(model.to_owned()));
            if let Some(thought) = thought {
                frontmatter.insert("thoughtLevel".to_owned(), Json::String(thought.to_owned()));
            }
            if let Some(selection) = parse_subagent_markdown_selection(&frontmatter) {
                if let Ok(value) = serde_json::to_value(&selection) {
                    plugin_overrides.insert(id.clone(), value);
                }
            }
        }
    }

    let disabled_agent_ids = match object.get("disabledAgentIds") {
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .filter(|text| !text.trim().is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    };

    Ok(AgentsStateFile {
        built_in_model_defaults_revision: BUILT_IN_MODEL_DEFAULTS_REVISION,
        built_in_model_selection_overrides: built_in_overrides,
        built_in_model_inherit_parent,
        plugin_agent_model_selection_overrides: plugin_overrides,
        disabled_agent_ids,
    })
}

fn legacy_selection(object: &Map<String, Json>, name: &str) -> Option<ModelSelection> {
    let model = object
        .get("builtInModelOverrides")
        .and_then(Json::as_object)
        .and_then(|map| map.get(name))
        .and_then(Json::as_str)?;
    let thought = object
        .get("builtInThoughtLevelOverrides")
        .and_then(Json::as_object)
        .and_then(|map| map.get(name))
        .and_then(Json::as_str);
    let mut frontmatter = Map::new();
    frontmatter.insert("model".to_owned(), Json::String(model.to_owned()));
    if let Some(thought) = thought {
        frontmatter.insert("thoughtLevel".to_owned(), Json::String(thought.to_owned()));
    }
    parse_subagent_markdown_selection(&frontmatter)
}

fn parse_built_in_model_inherit_parent(values: &[String]) -> Vec<String> {
    let names: HashSet<&str> = values.iter().map(String::as_str).collect();
    ["general-purpose", "Explore"]
        .into_iter()
        .filter(|name| names.contains(name))
        .map(ToOwned::to_owned)
        .collect()
}

fn create_built_in_agents(state: &AgentsStateFile) -> Vec<AgentSummary> {
    let general_override = state
        .built_in_model_selection_overrides
        .get("general-purpose")
        .and_then(parse_model_selection_strict);
    let explore_override = state
        .built_in_model_selection_overrides
        .get("Explore")
        .and_then(parse_model_selection_strict);
    vec![
        AgentSummary {
            id: create_agent_state_id("general-purpose", "built-in", "built-in"),
            name: "general-purpose".to_owned(),
            description: "General-purpose agent for researching complex questions, searching for code, and executing multi-step tasks.".to_owned(),
            system_prompt: String::new(),
            color: Some("blue".to_owned()),
            model_selection: general_override.clone(),
            default_model_selection: None,
            model_selection_override: general_override.clone(),
            inherit_parent_model: state
                .built_in_model_inherit_parent
                .iter()
                .any(|name| name == "general-purpose")
                .then_some(true),
            tools: Some(vec!["*".to_owned()]),
            disallowed_tools: None,
            inject_agents_md: Some(true),
            skills: None,
            permission_mode: None,
            max_turns: None,
            max_tokens: None,
            timeout_ms: None,
            background: None,
            mcp_servers: None,
            path: "built-in:general-purpose".to_owned(),
            scope: "built-in".to_owned(),
            source: "built-in".to_owned(),
            enabled: true,
            read_only: Some(true),
            project_path: None,
            plugin_id: None,
            plugin_name: None,
            diagnostics: None,
        },
        AgentSummary {
            id: create_agent_state_id("Explore", "built-in", "built-in"),
            name: "Explore".to_owned(),
            description: "Read-only search agent for broad fan-out searches.".to_owned(),
            system_prompt: String::new(),
            color: Some("cyan".to_owned()),
            model_selection: explore_override.clone(),
            default_model_selection: None,
            model_selection_override: explore_override.clone(),
            inherit_parent_model: state
                .built_in_model_inherit_parent
                .iter()
                .any(|name| name == "Explore")
                .then_some(true),
            tools: Some(vec![
                "Bash".to_owned(),
                "Glob".to_owned(),
                "Grep".to_owned(),
                "Read".to_owned(),
                "WebFetch".to_owned(),
                "WebSearch".to_owned(),
                "TodoWrite".to_owned(),
            ]),
            disallowed_tools: None,
            inject_agents_md: Some(false),
            skills: None,
            permission_mode: None,
            max_turns: None,
            max_tokens: None,
            timeout_ms: None,
            background: None,
            mcp_servers: None,
            path: "built-in:Explore".to_owned(),
            scope: "built-in".to_owned(),
            source: "built-in".to_owned(),
            enabled: true,
            read_only: Some(true),
            project_path: None,
            plugin_id: None,
            plugin_name: None,
            diagnostics: None,
        },
    ]
}

fn apply_plugin_agent_overrides(mut agent: AgentSummary, state: &AgentsStateFile) -> AgentSummary {
    agent.default_model_selection = agent.model_selection.clone();
    let override_selection = state
        .plugin_agent_model_selection_overrides
        .get(&agent.id)
        .and_then(parse_model_selection_strict);
    if let Some(selection) = override_selection {
        agent.model_selection = Some(selection.clone());
        agent.model_selection_override = Some(selection);
    }
    agent
}

fn attach_enabled_state(agents: Vec<AgentSummary>, state: &AgentsStateFile) -> Vec<AgentSummary> {
    let disabled: HashSet<&str> = state
        .disabled_agent_ids
        .iter()
        .map(String::as_str)
        .collect();
    agents
        .into_iter()
        .map(|mut agent| {
            if agent.scope == "user" {
                agent.enabled = !disabled.contains(agent.id.as_str());
            } else {
                agent.enabled = true;
            }
            agent
        })
        .collect()
}

fn apply_runtime_precedence(agents: Vec<AgentSummary>) -> Vec<AgentSummary> {
    let mut ordered: Vec<(String, AgentSummary)> = Vec::new();
    for agent in agents {
        if let Some(existing) = ordered.iter_mut().find(|(name, _)| *name == agent.name) {
            existing.1 = agent;
        } else {
            ordered.push((agent.name.clone(), agent));
        }
    }
    ordered.into_iter().map(|(_, agent)| agent).collect()
}

fn collect_agent_markdown_paths(root_path: &Path, recursive: bool) -> Vec<String> {
    if !path_exists(root_path) {
        return Vec::new();
    }
    let Ok(metadata) = std::fs::symlink_metadata(root_path) else {
        return Vec::new();
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Vec::new();
    }
    let Ok(read_dir) = std::fs::read_dir(root_path) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    let mut result = Vec::new();
    for entry in entries {
        let entry_path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if recursive {
                result.extend(collect_agent_markdown_paths(&entry_path, true));
            }
            continue;
        }
        if file_type.is_file() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".md") || name.ends_with(".markdown") {
                result.push(path_to_string(&entry_path));
            }
        }
    }
    result.sort_by(|left, right| locale_compare(left, right));
    result
}

fn collect_plugin_agent_markdown_paths(root_path: &Path) -> Vec<String> {
    let manifest = read_plugin_manifest_any(root_path);
    let manifest_agents = manifest.as_ref().and_then(|map| map.get("agents"));
    let roots = collect_plugin_agent_roots(root_path, manifest_agents);
    let mut paths: Vec<String> = Vec::new();
    for root in roots {
        paths.extend(collect_agent_markdown_paths(&root, true));
    }
    paths.sort_by(|left, right| locale_compare(left, right));
    paths
}

fn collect_plugin_agent_roots(root_path: &Path, manifest_agents: Option<&Json>) -> Vec<PathBuf> {
    let root = resolve_existing_base(root_path);
    let mut roots: Vec<PathBuf> = Vec::new();
    let add = |roots: &mut Vec<PathBuf>, raw: &str| {
        let relative = raw.strip_prefix("./").unwrap_or(raw);
        let resolved = if Path::new(relative).is_absolute() {
            normalize_lexical(Path::new(relative))
        } else {
            normalize_lexical(&root.join(relative))
        };
        if !path_is_inside(&root, &resolved) {
            return;
        }
        if !roots.iter().any(|existing| existing == &resolved) {
            roots.push(resolved);
        }
    };
    add(&mut roots, "agents");
    match manifest_agents {
        Some(Json::String(value)) => add(&mut roots, value),
        Some(Json::Array(items)) => {
            for item in items {
                if let Json::String(value) = item {
                    add(&mut roots, value);
                }
            }
        }
        _ => {}
    }
    roots
}

fn resolve_existing_base(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&cwd.join(path))
    }
}

fn require_workspace_path(workspace_path: Option<&str>) -> AssetResult<String> {
    let value = workspace_path.map(str::trim).unwrap_or("");
    if value.is_empty() {
        Err(plain_error(
            "Workspace path is required for workspace subagents",
        ))
    } else {
        Ok(value.to_owned())
    }
}

fn validate_agent_file_path(
    file_path: &str,
    user_agents_root: &Path,
    method: &str,
) -> AssetResult<PathBuf> {
    let path = crate::util::validate_absolute_file_path(file_path, method)?;
    let normalized_path = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if !(normalized_path.ends_with(".md") || normalized_path.ends_with(".markdown")) {
        return Err(invalid_params(
            method,
            "filePath must point to an agent Markdown file",
        ));
    }
    let in_user_root = path_is_inside(&resolve_existing_base(user_agents_root), &path);
    let has_workspace_segment = normalized_path.contains("/.witcode/agents/");
    if !in_user_root && !has_workspace_segment {
        return Err(invalid_params(
            method,
            "filePath escapes allowed agents directory",
        ));
    }
    Ok(path)
}

// ── Parameter parsing ───────────────────────────────────────────────────────

fn optional_string_field_checked(
    json: &Json,
    key: &str,
    method: &str,
) -> AssetResult<Option<String>> {
    match json.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a string"),
        )),
    }
}

fn required_string_field(json: &Json, key: &str, method: &str) -> AssetResult<String> {
    match json.get(key) {
        Some(Json::String(text)) => Ok(text.clone()),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a string"),
        )),
        None => Err(invalid_params(
            method,
            format!("missing required field '{key}'"),
        )),
    }
}

fn optional_bool_checked(json: &Json, key: &str, method: &str) -> AssetResult<Option<bool>> {
    match json.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a boolean"),
        )),
    }
}

fn optional_positive_u64_field(json: &Json, key: &str, method: &str) -> AssetResult<Option<u64>> {
    match json.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => number
            .as_u64()
            .filter(|value| *value > 0)
            .map(Some)
            .ok_or_else(|| {
                invalid_params(method, format!("field '{key}' must be a positive integer"))
            }),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a positive integer"),
        )),
    }
}

fn parse_string_vec_field(
    json: &Json,
    key: &str,
    method: &str,
) -> AssetResult<Option<Vec<String>>> {
    match json.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Array(items)) => {
            let mut values = Vec::new();
            for item in items {
                let Json::String(text) = item else {
                    return Err(invalid_params(
                        method,
                        format!("field '{key}' must be an array of strings"),
                    ));
                };
                values.push(text.clone());
            }
            Ok(Some(values))
        }
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be an array"),
        )),
    }
}

fn parse_optional_json_field(json: &Json, key: &str) -> Option<Json> {
    match json.get(key) {
        None | Some(Json::Null) => None,
        Some(value) => Some(value.clone()),
    }
}

fn parse_list_params(args: &[&witcode_rpc::Value]) -> AssetResult<SubagentsListParams> {
    let method = "list";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    Ok(SubagentsListParams {
        workspace_path: required_string_field(&json, "workspacePath", method)?,
        workspace_identity: optional_string_field_checked(&json, "workspaceIdentity", method)?,
        provider: optional_string_field_checked(&json, "provider", method)?,
        mode: optional_string_field_checked(&json, "mode", method)?,
    })
}

fn parse_set_enabled_params(args: &[&witcode_rpc::Value]) -> AssetResult<AgentSetEnabledParams> {
    let method = "setEnabled";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let agent_id = required_string_field(&json, "agentId", method)?;
    let enabled = match json.get("enabled") {
        Some(Json::Bool(flag)) => *flag,
        Some(_) => return Err(invalid_params(method, "field 'enabled' must be a boolean")),
        None => return Err(invalid_params(method, "missing required field 'enabled'")),
    };
    Ok(AgentSetEnabledParams { agent_id, enabled })
}

fn parse_builtin_override_params(
    args: &[&witcode_rpc::Value],
) -> AssetResult<BuiltInModelOverrideParams> {
    let method = "setBuiltInModelOverride";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let agent_name = required_string_field(&json, "agentName", method)?;
    Ok(BuiltInModelOverrideParams {
        agent_name,
        model_selection: parse_optional_json_field(&json, "modelSelection"),
        inherit_parent_model: optional_bool_checked(&json, "inheritParentModel", method)?,
    })
}

fn parse_plugin_override_params(
    args: &[&witcode_rpc::Value],
) -> AssetResult<PluginAgentModelOverrideParams> {
    let method = "setPluginAgentModelOverride";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let agent_id = required_string_field(&json, "agentId", method)?;
    Ok(PluginAgentModelOverrideParams {
        agent_id,
        model_selection: parse_optional_json_field(&json, "modelSelection"),
    })
}

fn parse_agent_config(json: &Json, method: &str) -> AssetResult<SubAgentConfigInput> {
    let config = json
        .get("config")
        .ok_or_else(|| invalid_params(method, "missing required field 'config'"))?;
    if !config.is_object() {
        return Err(invalid_params(method, "config must be an object"));
    }
    let name = required_string_field(config, "name", method)?;
    let description = required_string_field(config, "description", method)?;
    let system_prompt = required_string_field(config, "systemPrompt", method)?;
    let color = optional_string_field_checked(config, "color", method)?;
    let permission_mode = optional_string_field_checked(config, "permissionMode", method)?;
    let inject_agents_md = optional_bool_checked(config, "injectAgentsMd", method)?;
    let background = optional_bool_checked(config, "background", method)?;
    let tools = parse_string_vec_field(config, "tools", method)?;
    let disallowed_tools = parse_string_vec_field(config, "disallowedTools", method)?;
    let skills = parse_string_vec_field(config, "skills", method)?;
    let max_turns = match config.get("maxTurns") {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => {
            let value = number.as_u64().ok_or_else(|| {
                invalid_params(method, "field 'maxTurns' must be a positive integer")
            })?;
            if value == 0 || value > u32::MAX as u64 {
                return Err(invalid_params(
                    method,
                    "field 'maxTurns' must be a positive integer",
                ));
            }
            Some(value as u32)
        }
        Some(_) => return Err(invalid_params(method, "field 'maxTurns' must be a number")),
    };
    let max_tokens = optional_positive_u64_field(config, "maxTokens", method)?;
    let timeout_ms = optional_positive_u64_field(config, "timeoutMs", method)?;
    let mcp_servers = match config.get("mcpServers") {
        None | Some(Json::Null) => None,
        Some(Json::Array(items)) => Some(items.clone()),
        Some(_) => {
            return Err(invalid_params(
                method,
                "field 'mcpServers' must be an array",
            ))
        }
    };
    Ok(SubAgentConfigInput {
        name,
        description,
        system_prompt,
        color,
        model_selection: parse_optional_json_field(config, "modelSelection"),
        tools,
        disallowed_tools,
        inject_agents_md,
        skills,
        permission_mode,
        max_turns,
        max_tokens,
        timeout_ms,
        background,
        mcp_servers,
    })
}

fn parse_agent_config_params(
    args: &[&witcode_rpc::Value],
    method: &str,
) -> AssetResult<AgentConfigParams> {
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    Ok(AgentConfigParams {
        agent_id: optional_string_field_checked(&json, "agentId", method)?,
        config: parse_agent_config(&json, method)?,
        old_file_path: optional_string_field_checked(&json, "oldFilePath", method)?,
        provider: optional_string_field_checked(&json, "provider", method)?,
        scope: optional_string_field_checked(&json, "scope", method)?,
        workspace_path: optional_string_field_checked(&json, "workspacePath", method)?,
        workspace_identity: optional_string_field_checked(&json, "workspaceIdentity", method)?,
    })
}

fn parse_delete_params(args: &[&witcode_rpc::Value]) -> AssetResult<AgentDeleteParams> {
    let method = "deleteAgent";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    Ok(AgentDeleteParams {
        agent_id: required_string_field(&json, "agentId", method)?,
        file_path: required_string_field(&json, "filePath", method)?,
    })
}
