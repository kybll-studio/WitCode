//! `commands` service (`ICommandsService`), native port of upstream
//! `packages/services/src/commands/{commandsService,commandFileParser}.ts`.
//!
//! Reads and writes user command Markdown files (`~/.witcode/commands`,
//! `<workspace>/.witcode/commands` with `~/.agents/commands` / `.agents/commands`
//! fallback), persists per-file enable overrides in `~/.witcode/cli/config.json`
//! and discovers plugin-provided commands from installed plugins.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{coded_error, invalid_params, plain_error, AssetResult};
use crate::plugins::{
    parse_path_list, read_installed_plugin_roots, read_plugin_config, read_plugin_manifest_strict,
    resolve_config_path, resolve_inside, resolve_plugin_storage_root,
    scan_official_plugin_cache_root_paths,
};
use crate::util::{
    args_from_value, ensure_dir, is_default_enabled_official_plugin, locale_compare,
    normalize_lexical, optional_arg, optional_string_field, path_exists, path_is_inside,
    path_to_string, read_user_config_lossy, require_string_field, required_arg, safe_relative_join,
    to_wire, update_json_object_file_with, validate_absolute_file_path, value_to_json,
    write_text_atomic, WITCODE_INLINE_PLUGIN_MARKETPLACE, WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID,
};

pub const DEFAULT_COMMAND_AGENT_SOURCE: &str = "witcodeAgent";
const COMMAND_FILE_EXTENSION: &str = ".md";

// ── Wire types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDirectoryLocation {
    pub source: String,
    pub scope: String,
    pub directory_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UserCommand {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub content: String,
    pub file_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub source: String,
    pub agent_source: String,
    pub location: SettingsDirectoryLocation,
    pub enabled: bool,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCommand {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub content: String,
    pub file_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub source: String,
    pub enabled: bool,
    pub plugin_name: String,
    pub plugin_marketplace: String,
    pub plugin_enabled: bool,
    pub scope: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum WitCodeCommand {
    User(UserCommand),
    Plugin(PluginCommand),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandsCapability {
    pub user_scope_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_scope_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandsListResult {
    pub commands: Vec<WitCodeCommand>,
    pub user_commands: Vec<UserCommand>,
    pub plugin_commands: Vec<PluginCommand>,
    pub capability: CommandsCapability,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandResult {
    pub command: UserCommand,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectoryPathResult {
    pub path: String,
}

// ── Markdown command file parser ────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommandFile {
    pub name: String,
    pub prompt: String,
    pub content: String,
    pub file_path: String,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
}

struct MarkdownCommandParts<'a> {
    frontmatter_lines: Vec<&'a str>,
    content_lines: Vec<&'a str>,
}

fn get_cross_platform_basename(file_path: &str) -> &str {
    file_path.rsplit(['/', '\\']).next().unwrap_or("")
}

fn split_markdown_command_content(content: &str) -> MarkdownCommandParts<'_> {
    let lines: Vec<&str> = content.split('\n').collect();
    let frontmatter_start = lines.iter().position(|line| line.trim() == "---");
    let frontmatter_end = frontmatter_start.and_then(|start| {
        lines
            .iter()
            .enumerate()
            .skip(start + 1)
            .find(|(_, line)| line.trim() == "---")
            .map(|(index, _)| index)
    });

    match (frontmatter_start, frontmatter_end) {
        (Some(start), Some(end)) => MarkdownCommandParts {
            frontmatter_lines: lines[start + 1..end].to_vec(),
            content_lines: lines[end + 1..].to_vec(),
        },
        _ => MarkdownCommandParts {
            frontmatter_lines: Vec::new(),
            content_lines: lines,
        },
    }
}

fn read_frontmatter_key(line: &str) -> Option<String> {
    if line.starts_with(' ') || line.starts_with('\t') {
        return None;
    }
    let trimmed = line.trim();
    let mut end = 0;
    for (index, ch) in trimmed.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    let rest = trimmed[end..].trim_start();
    if !rest.starts_with(':') {
        return None;
    }
    Some(trimmed[..end].to_ascii_lowercase())
}

fn read_frontmatter_multiline_value(lines: &[&str], target_key: &str) -> Option<String> {
    let mut collected: Vec<String> = Vec::new();
    let mut collecting = false;

    for line in lines {
        if let Some(key) = read_frontmatter_key(line) {
            if collecting {
                break;
            }
            if key == target_key {
                collecting = true;
                let value = line
                    .split(':')
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join(":")
                    .trim()
                    .to_owned();
                if !value.is_empty() {
                    collected.push(value);
                }
            }
            continue;
        }
        if collecting && (line.starts_with(' ') || line.starts_with('\t')) {
            collected.push(line.trim().to_owned());
        }
    }

    let value = collected.join(" ").trim().to_owned();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn preserve_frontmatter_lines(
    existing_content: Option<&str>,
    replaced_keys: &[&str],
) -> Vec<String> {
    let mut preserved = Vec::new();
    let mut skip_until_next_key = false;
    let parts = split_markdown_command_content(existing_content.unwrap_or(""));
    for line in parts.frontmatter_lines {
        if let Some(key) = read_frontmatter_key(line) {
            skip_until_next_key = replaced_keys.iter().any(|replaced| *replaced == key);
        }
        if !skip_until_next_key {
            preserved.push(line.to_owned());
        }
    }
    preserved
}

pub fn parse_command_file(content: &str, file_path: &str) -> Option<ParsedCommandFile> {
    let parts = split_markdown_command_content(content);
    let file_name = get_cross_platform_basename(file_path);
    let stem =
        if file_name.len() >= 3 && file_name[file_name.len() - 3..].eq_ignore_ascii_case(".md") {
            &file_name[..file_name.len() - 3]
        } else {
            file_name
        };
    let name = format!("/{stem}");
    let joined_content = parts.content_lines.join("\n");
    let prompt = joined_content.trim().to_owned();
    Some(ParsedCommandFile {
        name,
        prompt,
        content: joined_content,
        file_path: file_path.to_owned(),
        description: read_frontmatter_multiline_value(&parts.frontmatter_lines, "description"),
        argument_hint: read_frontmatter_multiline_value(&parts.frontmatter_lines, "argument-hint"),
    })
}

pub fn generate_command_file_content(
    prompt: &str,
    description: Option<&str>,
    argument_hint: Option<&str>,
    existing_content: Option<&str>,
) -> String {
    let mut frontmatter_lines =
        preserve_frontmatter_lines(existing_content, &["description", "argument-hint"]);
    if let Some(description) = description.map(str::trim).filter(|value| !value.is_empty()) {
        frontmatter_lines.push(format!("description: {description}"));
    }
    if let Some(hint) = argument_hint
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        frontmatter_lines.push(format!("argument-hint: {hint}"));
    }
    if frontmatter_lines.is_empty() {
        return prompt.to_owned();
    }
    format!("---\n{}\n---\n\n{}", frontmatter_lines.join("\n"), prompt)
}

// ── Service ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct CommandsServiceOptions {
    pub paths: WitcodePaths,
}

impl CommandsServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self { paths }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommandsListParams {
    pub agent_source: Option<String>,
    pub workspace_path: Option<String>,
    pub workspace_identity: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommandConfigInput {
    pub name: String,
    pub prompt: String,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommandWriteParams {
    pub config: CommandConfigInput,
    pub agent_source: Option<String>,
    pub storage_level: Option<String>,
    pub workspace_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommandUpdateParams {
    pub command_id: Option<String>,
    pub config: CommandConfigInput,
    pub agent_source: Option<String>,
    pub old_file_path: Option<String>,
    pub storage_level: Option<String>,
    pub workspace_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommandDeleteParams {
    pub command_id: Option<String>,
    pub file_path: String,
    pub agent_source: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommandSetEnabledParams {
    pub command_id: Option<String>,
    pub file_path: String,
    pub enabled: bool,
    pub agent_source: Option<String>,
}

pub struct CommandsService {
    paths: WitcodePaths,
}

impl CommandsService {
    pub fn new(options: CommandsServiceOptions) -> Self {
        Self {
            paths: options.paths,
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(CommandsServiceOptions::with_base_dir(base_dir))
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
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

    fn user_commands_root(&self, _agent_source: &str) -> PathBuf {
        self.home_dir().join(DATA_ROOT_DIR_NAME).join("commands")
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
            "writeCommandFile" => {
                let params = parse_write_params(&args, "writeCommandFile")?;
                to_wire(&self.write_command_file(params)?)
            }
            "updateCommandFile" => {
                let params = parse_update_params(&args)?;
                to_wire(&self.update_command_file(params)?)
            }
            "deleteCommandFile" => {
                let params = parse_delete_params(&args)?;
                self.delete_command_file(params)?;
                Ok(crate::util::void_result())
            }
            "setCommandEnabled" => {
                let params = parse_set_enabled_params(&args)?;
                self.set_command_enabled(params)?;
                Ok(crate::util::void_result())
            }
            "getPrimaryUserCommandsDirectory" => {
                let agent_source = optional_object_string(
                    &args,
                    "agentSource",
                    "getPrimaryUserCommandsDirectory",
                )?;
                to_wire(&self.get_primary_user_commands_directory(agent_source.as_deref())?)
            }
            other => Err(crate::util::method_not_found(other)),
        }
    }

    // ── Methods ─────────────────────────────────────────────────────────────

    pub fn list(&self, params: CommandsListParams) -> AssetResult<CommandsListResult> {
        if let Some(source) = params.agent_source.as_deref() {
            ensure_known_agent_source(source)?;
        }
        let enabled_overrides = self.read_enabled_overrides();
        let mut user_commands: Vec<UserCommand> = Vec::new();

        if let Some(workspace_path) = params.workspace_path.as_deref() {
            let root_for = |descriptor: &CommandDirectoryDescriptor| {
                PathBuf::from(workspace_path)
                    .join(descriptor.workspace_directory_segments[0])
                    .join(descriptor.workspace_directory_segments[1])
            };
            discover_commands_from_directory_sources(
                &root_for,
                "project",
                Some(workspace_path),
                &mut user_commands,
                &enabled_overrides,
            );
        }
        let home = self.home_dir();
        let user_root_for = |descriptor: &CommandDirectoryDescriptor| {
            home.join(descriptor.user_directory_segments[0])
                .join(descriptor.user_directory_segments[1])
        };
        discover_commands_from_directory_sources(
            &user_root_for,
            "global",
            None,
            &mut user_commands,
            &enabled_overrides,
        );

        let deduped = dedupe_commands_by_name(user_commands);
        let plugin_commands = if params
            .agent_source
            .as_deref()
            .is_none_or(|source| source == DEFAULT_COMMAND_AGENT_SOURCE)
        {
            self.discover_plugin_commands(&enabled_overrides)
        } else {
            Vec::new()
        };

        let mut commands: Vec<WitCodeCommand> =
            deduped.iter().cloned().map(WitCodeCommand::User).collect();
        commands.extend(plugin_commands.iter().cloned().map(WitCodeCommand::Plugin));

        Ok(CommandsListResult {
            commands,
            user_commands: deduped,
            plugin_commands,
            capability: CommandsCapability {
                user_scope_available: true,
                user_scope_reason: None,
            },
        })
    }

    pub fn write_command_file(&self, params: CommandWriteParams) -> AssetResult<CommandResult> {
        let agent_source = params
            .agent_source
            .as_deref()
            .unwrap_or(DEFAULT_COMMAND_AGENT_SOURCE);
        ensure_known_agent_source(agent_source)?;
        let target = self.commands_root_for_storage(
            params.storage_level.as_deref(),
            params.workspace_path.as_deref(),
        )?;
        ensure_dir(&target.commands_root)?;

        let file_name = get_command_file_name(&params.config.name);
        let file_path = safe_relative_join(&target.commands_root, &file_name, "writeCommandFile")?;

        match std::fs::metadata(&file_path) {
            Ok(_) => {
                return Err(plain_error(format!(
                    "Command file already exists: {file_name}"
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(crate::error::from_io(error, "access", &file_path)),
        }

        let content = generate_command_file_content(
            &params.config.prompt,
            params.config.description.as_deref(),
            params.config.argument_hint.as_deref(),
            None,
        );
        if !file_path.parent().is_some_and(Path::is_dir) {
            return Err(coded_error(
                "ENOENT",
                format!(
                    "ENOENT: no such file or directory, open '{}'",
                    path_to_string(&file_path)
                ),
            ));
        }
        write_text_atomic(&file_path, &content)?;
        self.update_cli_config(|mut config| {
            set_command_enabled_override(&mut config, &path_to_string(&file_path), true);
            config
        })?;

        let parsed = parse_command_file(&content, &path_to_string(&file_path))
            .ok_or_else(|| plain_error("Failed to parse written command file"))?;
        let name = get_command_name(&target.commands_root, &file_path, "/");
        let location = build_command_location(
            "witcode",
            &target.commands_root,
            &target.scope,
            target.project_path.as_deref(),
        );
        let command = UserCommand {
            id: build_command_id(agent_source, &target.scope, &name, &location),
            name,
            prompt: parsed.prompt,
            content: parsed.content,
            file_path: path_to_string(&file_path),
            description: parsed.description,
            argument_hint: parsed.argument_hint,
            source: "user".to_owned(),
            agent_source: agent_source.to_owned(),
            location,
            enabled: true,
            scope: target.scope,
            project_path: target.project_path,
        };
        Ok(CommandResult { command })
    }

    pub fn update_command_file(&self, params: CommandUpdateParams) -> AssetResult<CommandResult> {
        let agent_source = params
            .agent_source
            .as_deref()
            .unwrap_or(DEFAULT_COMMAND_AGENT_SOURCE);
        ensure_known_agent_source(agent_source)?;
        let target = self.commands_root_for_storage(
            params.storage_level.as_deref(),
            params.workspace_path.as_deref(),
        )?;
        let file_name = get_command_file_name(&params.config.name);
        let new_file_path =
            safe_relative_join(&target.commands_root, &file_name, "updateCommandFile")?;
        let new_file_path_text = path_to_string(&new_file_path);

        let enabled_overrides = self.read_enabled_overrides();
        let old_file_path = match params.old_file_path.as_deref() {
            Some(path) => {
                let validated = validate_absolute_file_path(path, "updateCommandFile")?;
                Some(path_to_string(&validated))
            }
            None => None,
        };
        let existing_content = old_file_path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok());

        let changed_file_name = old_file_path
            .as_deref()
            .is_some_and(|old| !paths_equal(old, &new_file_path_text));
        if let Some(old) = old_file_path.as_deref() {
            if changed_file_name {
                let _ = std::fs::remove_file(old);
            }
        }
        if old_file_path.is_none() || changed_file_name {
            match std::fs::metadata(&new_file_path) {
                Ok(_) => {
                    return Err(plain_error(format!(
                        "Command file already exists: {file_name}"
                    )))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(crate::error::from_io(error, "access", &new_file_path)),
            }
        }

        let content = generate_command_file_content(
            &params.config.prompt,
            params.config.description.as_deref(),
            params.config.argument_hint.as_deref(),
            existing_content.as_deref(),
        );
        if let Some(parent) = new_file_path.parent() {
            ensure_dir(parent)?;
        }
        write_text_atomic(&new_file_path, &content)?;

        if let Some(old) = old_file_path.as_deref() {
            if changed_file_name {
                if let Some(old_enabled) = enabled_overrides.get(old).copied() {
                    self.update_cli_config(|mut config| {
                        set_command_enabled_override(&mut config, old, true);
                        set_command_enabled_override(&mut config, &new_file_path_text, old_enabled);
                        config
                    })?;
                }
            }
        }

        let parsed = parse_command_file(&content, &new_file_path_text)
            .ok_or_else(|| plain_error("Failed to parse written command file"))?;
        let name = get_command_name(&target.commands_root, &new_file_path, "/");
        let location = build_command_location(
            "witcode",
            &target.commands_root,
            &target.scope,
            target.project_path.as_deref(),
        );
        let enabled = self
            .read_enabled_overrides()
            .get(&new_file_path_text)
            .copied()
            .unwrap_or(true);
        let command = UserCommand {
            id: build_command_id(agent_source, &target.scope, &name, &location),
            name,
            prompt: parsed.prompt,
            content: parsed.content,
            file_path: new_file_path_text,
            description: parsed.description,
            argument_hint: parsed.argument_hint,
            source: "user".to_owned(),
            agent_source: agent_source.to_owned(),
            location,
            enabled,
            scope: target.scope,
            project_path: target.project_path,
        };
        Ok(CommandResult { command })
    }

    pub fn delete_command_file(&self, params: CommandDeleteParams) -> AssetResult<()> {
        let file_path = validate_command_file_path(&params.file_path, &self.home_dir())?;
        match std::fs::remove_file(&file_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(crate::error::from_io(error, "unlink", &file_path)),
        }
        self.update_cli_config(|mut config| {
            set_command_enabled_override(&mut config, &params.file_path, true);
            config
        })
    }

    pub fn set_command_enabled(&self, params: CommandSetEnabledParams) -> AssetResult<()> {
        let file_path = params.file_path;
        self.update_cli_config(|mut config| {
            set_command_enabled_override(&mut config, &file_path, params.enabled);
            config
        })
    }

    pub fn get_primary_user_commands_directory(
        &self,
        agent_source: Option<&str>,
    ) -> AssetResult<DirectoryPathResult> {
        if let Some(source) = agent_source {
            ensure_known_agent_source(source)?;
        }
        let path = self.user_commands_root(DEFAULT_COMMAND_AGENT_SOURCE);
        ensure_dir(&path)?;
        Ok(DirectoryPathResult {
            path: path_to_string(&path),
        })
    }

    // ── Internal helpers ────────────────────────────────────────────────────

    fn commands_root_for_storage(
        &self,
        storage_level: Option<&str>,
        workspace_path: Option<&str>,
    ) -> AssetResult<StorageTarget> {
        if storage_level == Some("project") {
            let workspace_path = workspace_path
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| plain_error("Missing workspace path for project command"))?;
            let root = PathBuf::from(workspace_path)
                .join(".witcode")
                .join("commands");
            return Ok(StorageTarget {
                commands_root: normalize_lexical(&root),
                scope: "project".to_owned(),
                project_path: Some(workspace_path.to_owned()),
            });
        }
        Ok(StorageTarget {
            commands_root: self.user_commands_root(DEFAULT_COMMAND_AGENT_SOURCE),
            scope: "global".to_owned(),
            project_path: None,
        })
    }

    fn read_enabled_overrides(&self) -> HashMap<String, bool> {
        let config = read_user_config_lossy(&self.cli_config_path());
        read_command_enabled_overrides(&config)
    }

    fn update_cli_config<F>(&self, update: F) -> AssetResult<()>
    where
        F: FnOnce(Map<String, Json>) -> Map<String, Json>,
    {
        update_json_object_file_with(&self.cli_config_path(), update)
    }

    fn discover_plugin_commands(
        &self,
        enabled_overrides: &HashMap<String, bool>,
    ) -> Vec<PluginCommand> {
        let config_map = read_user_config_lossy(&self.cli_config_path());
        let config = read_plugin_config(&config_map);
        if !config.enabled {
            return Vec::new();
        }
        let home = self.home_dir();
        let plugin_storage_root = resolve_plugin_storage_root(&home, &config.storage_dir);

        let mut candidates: Vec<PluginRootCandidate> = Vec::new();
        for dir in &config.dirs {
            candidates.push(PluginRootCandidate {
                default_enabled: true,
                marketplace: WITCODE_INLINE_PLUGIN_MARKETPLACE.to_owned(),
                root_path: resolve_config_path(&home, dir),
            });
        }
        for root_path in scan_official_plugin_cache_root_paths(&plugin_storage_root) {
            candidates.push(PluginRootCandidate {
                default_enabled: false,
                marketplace: WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID.to_owned(),
                root_path,
            });
        }
        for installed in read_installed_plugin_roots(&plugin_storage_root) {
            candidates.push(PluginRootCandidate {
                default_enabled: installed.default_enabled,
                marketplace: installed.marketplace,
                root_path: installed.root_path,
            });
        }

        let mut descriptors: Vec<PluginCommandRootDescriptor> = Vec::new();
        let mut seen_plugin_ids: HashSet<String> = HashSet::new();
        for candidate in candidates {
            let Some(manifest) = read_plugin_manifest_strict(&candidate.root_path) else {
                continue;
            };
            let plugin_id = format!("{}@{}", manifest.name, candidate.marketplace);
            if candidate.marketplace == WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID
                && config.suppressed_builtins.iter().any(|id| id == &plugin_id)
            {
                continue;
            }
            if !seen_plugin_ids.insert(plugin_id.clone()) {
                continue;
            }
            let default_enabled =
                candidate.default_enabled || is_default_enabled_official_plugin(&plugin_id);
            let enabled = config
                .enabled_plugins
                .get(&plugin_id)
                .copied()
                .unwrap_or(default_enabled);
            if !enabled {
                continue;
            }
            let roots = resolve_plugin_command_roots(&candidate.root_path, &manifest);
            for root_path in roots {
                descriptors.push(PluginCommandRootDescriptor {
                    plugin_enabled: enabled,
                    plugin_marketplace: candidate.marketplace.clone(),
                    plugin_name: manifest.name.clone(),
                    root_path,
                });
            }
        }

        let mut commands: Vec<PluginCommand> = Vec::new();
        let mut seen_file_paths: HashSet<String> = HashSet::new();
        for descriptor in &descriptors {
            discover_plugin_commands_recursive(
                &descriptor.root_path,
                &descriptor.root_path,
                descriptor,
                enabled_overrides,
                &mut seen_file_paths,
                &mut commands,
            );
        }
        commands.sort_by(|left, right| locale_compare(&left.name, &right.name));
        commands
    }
}

struct StorageTarget {
    commands_root: PathBuf,
    scope: String,
    project_path: Option<String>,
}

struct PluginRootCandidate {
    default_enabled: bool,
    marketplace: String,
    root_path: PathBuf,
}

struct PluginCommandRootDescriptor {
    plugin_enabled: bool,
    plugin_marketplace: String,
    plugin_name: String,
    root_path: PathBuf,
}

struct CommandDirectoryDescriptor {
    directory_source: &'static str,
    user_directory_segments: [&'static str; 2],
    workspace_directory_segments: [&'static str; 2],
}

const COMMAND_DESCRIPTORS: [CommandDirectoryDescriptor; 2] = [
    CommandDirectoryDescriptor {
        directory_source: "witcode",
        user_directory_segments: [DATA_ROOT_DIR_NAME, "commands"],
        workspace_directory_segments: [".witcode", "commands"],
    },
    CommandDirectoryDescriptor {
        directory_source: "agents",
        user_directory_segments: [".agents", "commands"],
        workspace_directory_segments: [".agents", "commands"],
    },
];

fn ensure_known_agent_source(source: &str) -> AssetResult<()> {
    if source == DEFAULT_COMMAND_AGENT_SOURCE {
        Ok(())
    } else {
        Err(plain_error(format!(
            "Unknown command agent source: {source}"
        )))
    }
}

fn discover_commands_from_directory_sources(
    root_for_descriptor: &dyn Fn(&CommandDirectoryDescriptor) -> PathBuf,
    scope: &str,
    project_path: Option<&str>,
    commands: &mut Vec<UserCommand>,
    enabled_overrides: &HashMap<String, bool>,
) {
    for descriptor in &COMMAND_DESCRIPTORS {
        let root = root_for_descriptor(descriptor);
        let before = commands.len();
        if path_exists(&root) {
            discover_user_commands_recursive(&root, &root, &mut |parsed, full_path| {
                push_discovered_command(
                    &root,
                    parsed,
                    full_path,
                    descriptor,
                    scope,
                    project_path,
                    enabled_overrides,
                    commands,
                );
            });
        }
        let discovered = commands.len() - before;
        if descriptor.directory_source == "witcode" && discovered > 0 {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_discovered_command(
    root: &Path,
    parsed: ParsedCommandFile,
    full_path: &Path,
    descriptor: &CommandDirectoryDescriptor,
    scope: &str,
    workspace_path: Option<&str>,
    enabled_overrides: &HashMap<String, bool>,
    commands: &mut Vec<UserCommand>,
) {
    let file_path_text = path_to_string(full_path);
    let name = get_command_name(root, full_path, "/");
    let location = build_command_location(descriptor.directory_source, root, scope, workspace_path);
    let enabled = enabled_overrides
        .get(&file_path_text)
        .copied()
        .unwrap_or(true);
    commands.push(UserCommand {
        id: build_command_id(DEFAULT_COMMAND_AGENT_SOURCE, scope, &name, &location),
        name,
        prompt: parsed.prompt,
        content: parsed.content,
        file_path: file_path_text,
        description: parsed.description,
        argument_hint: parsed.argument_hint,
        source: "user".to_owned(),
        agent_source: DEFAULT_COMMAND_AGENT_SOURCE.to_owned(),
        location,
        enabled,
        scope: scope.to_owned(),
        project_path: workspace_path.map(ToOwned::to_owned),
    });
}

fn discover_user_commands_recursive(
    root_dir: &Path,
    current_dir: &Path,
    on_parsed: &mut dyn FnMut(ParsedCommandFile, &Path),
) {
    let Ok(read_dir) = std::fs::read_dir(current_dir) else {
        return;
    };
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name.starts_with('.') {
            continue;
        }
        let full_path = current_dir.join(&entry_name);
        let Ok(metadata) = std::fs::symlink_metadata(&full_path) else {
            continue;
        };
        let is_dir = !metadata.file_type().is_symlink() && metadata.is_dir();
        if is_dir {
            discover_user_commands_recursive(root_dir, &full_path, on_parsed);
            continue;
        }
        if entry_name
            .to_ascii_lowercase()
            .ends_with(COMMAND_FILE_EXTENSION)
        {
            if let Ok(content) = std::fs::read_to_string(&full_path) {
                let path_text = path_to_string(&full_path);
                if let Some(parsed) = parse_command_file(&content, &path_text) {
                    let _ = root_dir;
                    on_parsed(parsed, &full_path);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn discover_plugin_commands_recursive(
    root_dir: &Path,
    current_dir: &Path,
    descriptor: &PluginCommandRootDescriptor,
    enabled_overrides: &HashMap<String, bool>,
    seen_file_paths: &mut HashSet<String>,
    commands: &mut Vec<PluginCommand>,
) {
    let Ok(read_dir) = std::fs::read_dir(current_dir) else {
        return;
    };
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name.starts_with('.') {
            continue;
        }
        let full_path = current_dir.join(&entry_name);
        let Ok(metadata) = std::fs::symlink_metadata(&full_path) else {
            continue;
        };
        let is_dir = !metadata.file_type().is_symlink() && metadata.is_dir();
        if is_dir {
            discover_plugin_commands_recursive(
                root_dir,
                &full_path,
                descriptor,
                enabled_overrides,
                seen_file_paths,
                commands,
            );
            continue;
        }
        if !entry_name
            .to_ascii_lowercase()
            .ends_with(COMMAND_FILE_EXTENSION)
        {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&full_path) else {
            continue;
        };
        let file_path_text = path_to_string(&full_path);
        let Some(parsed) = parse_command_file(&content, &file_path_text) else {
            continue;
        };
        let name = get_command_name(root_dir, &full_path, "/");
        let command_key = file_path_text.replace('\\', "/").to_ascii_lowercase();
        if !seen_file_paths.insert(command_key) {
            continue;
        }
        let enabled = descriptor.plugin_enabled
            && enabled_overrides
                .get(&file_path_text)
                .copied()
                .unwrap_or(true);
        commands.push(PluginCommand {
            id: format!(
                "plugin:{}:{}:{}:{}",
                descriptor.plugin_marketplace, descriptor.plugin_name, name, file_path_text
            ),
            name,
            prompt: parsed.prompt,
            content: parsed.content,
            file_path: file_path_text,
            description: parsed.description,
            argument_hint: parsed.argument_hint,
            source: "plugin".to_owned(),
            enabled,
            plugin_name: descriptor.plugin_name.clone(),
            plugin_marketplace: descriptor.plugin_marketplace.clone(),
            plugin_enabled: descriptor.plugin_enabled,
            scope: "global".to_owned(),
        });
    }
}

fn resolve_plugin_command_roots(
    root_path: &Path,
    manifest: &crate::plugins::PluginManifestSummary,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for raw_path in parse_path_list(manifest.commands.as_ref()) {
        if let Some(resolved) = resolve_inside(root_path, &raw_path) {
            roots.push(resolved);
        }
    }
    if roots.is_empty() && manifest.commands.is_none() {
        let default_root = root_path.join("commands");
        if path_exists(&default_root) {
            roots.push(default_root);
        }
    }
    roots
}

fn dedupe_commands_by_name(commands: Vec<UserCommand>) -> Vec<UserCommand> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for command in commands {
        if seen.insert(command.name.clone()) {
            result.push(command);
        }
    }
    result
}

fn get_command_file_name(name: &str) -> String {
    let raw_name = name.strip_prefix('/').unwrap_or(name);
    format!("{raw_name}{COMMAND_FILE_EXTENSION}")
}

fn get_command_name(root_dir: &Path, file_path: &Path, separator: &str) -> String {
    let relative = file_path
        .strip_prefix(root_dir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| file_path.to_path_buf());
    let relative_text = relative.to_string_lossy().replace('\\', "/");
    let without_extension = if relative_text
        .to_ascii_lowercase()
        .ends_with(COMMAND_FILE_EXTENSION)
    {
        &relative_text[..relative_text.len() - COMMAND_FILE_EXTENSION.len()]
    } else {
        &relative_text
    };
    let joined = without_extension
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join(separator);
    format!("/{joined}")
}

fn build_command_location(
    source: &str,
    commands_root: &Path,
    scope: &str,
    project_path: Option<&str>,
) -> SettingsDirectoryLocation {
    SettingsDirectoryLocation {
        source: source.to_owned(),
        scope: if scope == "project" {
            "project"
        } else {
            "user"
        }
        .to_owned(),
        directory_path: path_to_string(commands_root),
        project_path: project_path.map(ToOwned::to_owned),
    }
}

fn build_command_id(
    agent_source: &str,
    scope: &str,
    name: &str,
    location: &SettingsDirectoryLocation,
) -> String {
    let _ = location;
    format!("{agent_source}:{}:{}:{name}", location.source, scope)
}

fn paths_equal(left: &str, right: &str) -> bool {
    normalize_lexical(Path::new(left)) == normalize_lexical(Path::new(right))
}

fn read_command_enabled_overrides(config: &Map<String, Json>) -> HashMap<String, bool> {
    let mut overrides = HashMap::new();
    let Some(Json::Object(command_config)) = config.get("command") else {
        return overrides;
    };
    for (file_path, entry) in command_config {
        let Json::Object(entry) = entry else {
            continue;
        };
        if let Some(enabled) = entry.get("enable").and_then(Json::as_bool) {
            overrides.insert(file_path.clone(), enabled);
        }
    }
    overrides
}

fn set_command_enabled_override(config: &mut Map<String, Json>, file_path: &str, enabled: bool) {
    let mut command_config = match config.remove("command") {
        Some(Json::Object(map)) => map,
        _ => Map::new(),
    };
    if enabled {
        command_config.remove(file_path);
    } else {
        let mut entry = Map::new();
        entry.insert("enable".to_owned(), Json::Bool(false));
        command_config.insert(file_path.to_owned(), Json::Object(entry));
    }
    if !command_config.is_empty() {
        config.insert("command".to_owned(), Json::Object(command_config));
    }
}

fn validate_command_file_path(file_path: &str, home_dir: &Path) -> AssetResult<PathBuf> {
    let path = validate_absolute_file_path(file_path, "deleteCommandFile")?;
    // Only Markdown command files inside known command roots may be removed.
    let path_text = path_to_string(&path).replace('\\', "/");
    let lower = path_text.to_ascii_lowercase();
    let is_markdown = lower.ends_with(".md") || lower.ends_with(".markdown");
    if !is_markdown {
        return Err(invalid_params(
            "deleteCommandFile",
            "filePath must point to a command Markdown file",
        ));
    }
    let user_roots = [
        home_dir.join(DATA_ROOT_DIR_NAME).join("commands"),
        home_dir.join(".agents").join("commands"),
    ];
    let in_user_root = user_roots.iter().any(|root| path_is_inside(root, &path));
    let has_command_segment =
        lower.contains("/.witcode/commands/") || lower.contains("/.agents/commands/");
    if !in_user_root && !has_command_segment {
        return Err(invalid_params(
            "deleteCommandFile",
            "filePath escapes allowed command directory",
        ));
    }
    Ok(path)
}

// ── Parameter parsing ───────────────────────────────────────────────────────

fn optional_object_string(
    args: &[&witcode_rpc::Value],
    key: &str,
    method: &str,
) -> AssetResult<Option<String>> {
    let Some(value) = optional_arg(args, 0) else {
        return Ok(None);
    };
    if matches!(
        value,
        witcode_rpc::Value::Undefined | witcode_rpc::Value::Null
    ) {
        return Ok(None);
    }
    let json = value_to_json(value);
    optional_string_field(&json, key, method)
}

fn parse_command_config(config_value: &Json, method: &str) -> AssetResult<CommandConfigInput> {
    if !config_value.is_object() {
        return Err(invalid_params(method, "config must be an object"));
    }
    let name = require_string_field(config_value, "name", method)?;
    let prompt = require_string_field(config_value, "prompt", method)?;
    let description = optional_string_field(config_value, "description", method)?;
    let argument_hint = optional_string_field(config_value, "argumentHint", method)?;
    Ok(CommandConfigInput {
        name,
        prompt,
        description,
        argument_hint,
    })
}

fn parse_list_params(args: &[&witcode_rpc::Value]) -> AssetResult<CommandsListParams> {
    let Some(value) = optional_arg(args, 0) else {
        return Ok(CommandsListParams::default());
    };
    let json = value_to_json(value);
    let Json::Object(_) = json else {
        if json.is_null() {
            return Ok(CommandsListParams::default());
        }
        return Err(invalid_params("list", "params must be an object"));
    };
    Ok(CommandsListParams {
        agent_source: optional_string_field(&json, "agentSource", "list")?,
        workspace_path: optional_string_field(&json, "workspacePath", "list")?,
        workspace_identity: optional_string_field(&json, "workspaceIdentity", "list")?,
    })
}

fn parse_write_params(
    args: &[&witcode_rpc::Value],
    method: &str,
) -> AssetResult<CommandWriteParams> {
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let config_value = json
        .get("config")
        .ok_or_else(|| invalid_params(method, "missing required field 'config'"))?;
    Ok(CommandWriteParams {
        config: parse_command_config(config_value, method)?,
        agent_source: optional_string_field(&json, "agentSource", method)?,
        storage_level: optional_string_field(&json, "storageLevel", method)?,
        workspace_path: optional_string_field(&json, "workspacePath", method)?,
    })
}

fn parse_update_params(args: &[&witcode_rpc::Value]) -> AssetResult<CommandUpdateParams> {
    let method = "updateCommandFile";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let config_value = json
        .get("config")
        .ok_or_else(|| invalid_params(method, "missing required field 'config'"))?;
    Ok(CommandUpdateParams {
        command_id: optional_string_field(&json, "commandId", method)?,
        config: parse_command_config(config_value, method)?,
        agent_source: optional_string_field(&json, "agentSource", method)?,
        old_file_path: optional_string_field(&json, "oldFilePath", method)?,
        storage_level: optional_string_field(&json, "storageLevel", method)?,
        workspace_path: optional_string_field(&json, "workspacePath", method)?,
    })
}

fn parse_delete_params(args: &[&witcode_rpc::Value]) -> AssetResult<CommandDeleteParams> {
    let method = "deleteCommandFile";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    Ok(CommandDeleteParams {
        command_id: optional_string_field(&json, "commandId", method)?,
        file_path: require_string_field(&json, "filePath", method)?,
        agent_source: optional_string_field(&json, "agentSource", method)?,
    })
}

fn parse_set_enabled_params(args: &[&witcode_rpc::Value]) -> AssetResult<CommandSetEnabledParams> {
    let method = "setCommandEnabled";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let file_path = require_string_field(&json, "filePath", method)?;
    let enabled = match json.get("enabled") {
        Some(Json::Bool(flag)) => *flag,
        Some(_) => return Err(invalid_params(method, "field 'enabled' must be a boolean")),
        None => return Err(invalid_params(method, "missing required field 'enabled'")),
    };
    Ok(CommandSetEnabledParams {
        command_id: optional_string_field(&json, "commandId", method)?,
        file_path,
        enabled,
        agent_source: optional_string_field(&json, "agentSource", method)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_prompt() {
        let parsed = parse_command_file(
            "---\ndescription: A test command\nargument-hint: \"[file]\"\n---\n\nSay hello to $1\n",
            "/tmp/hello.md",
        )
        .unwrap();
        assert_eq!(parsed.name, "/hello");
        assert_eq!(parsed.description.as_deref(), Some("A test command"));
        assert_eq!(parsed.argument_hint.as_deref(), Some("\"[file]\""));
        assert_eq!(parsed.prompt, "Say hello to $1");
        assert_eq!(parsed.content, "\nSay hello to $1\n");
    }

    #[test]
    fn multiline_frontmatter_values_join_with_space() {
        let parsed = parse_command_file(
            "---\ndescription: first line\n  second line\n---\nbody",
            "C:\\tmp\\my-cmd.md",
        )
        .unwrap();
        assert_eq!(
            parsed.description.as_deref(),
            Some("first line second line")
        );
        assert_eq!(parsed.name, "/my-cmd");
    }

    #[test]
    fn generate_preserves_unknown_frontmatter() {
        let existing = "---\nmodel: dontAsk\ndescription: old\n  continuation\nargument-hint: old\n---\nold body";
        let content = generate_command_file_content(
            "new prompt",
            Some("new desc"),
            Some("[x]"),
            Some(existing),
        );
        assert_eq!(
            content,
            "---\nmodel: dontAsk\ndescription: new desc\nargument-hint: [x]\n---\n\nnew prompt"
        );
    }

    #[test]
    fn generates_plain_prompt_without_frontmatter() {
        let content = generate_command_file_content("just prompt", None, Some("  "), None);
        assert_eq!(content, "just prompt");
    }
}
