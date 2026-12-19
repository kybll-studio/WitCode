//! Native MCP configuration in user/workspace directories
//! (`~/.witcode/cli/config.json` `mcp.servers`, `~/.agents/mcp.json` `mcpServers`,
//! workspace `.witcode/config.json` / `.agents/mcp.json`) plus legacy Common MCP migration.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tauri::Manager;
use witcode_host::WitcodePaths;

use crate::platform::settings::write_json_atomic;
use crate::platform::system::resolve_home_dir;
use crate::platform::util;

const LEGACY_ENABLE_KEY: &str = "enable";
const ENABLED_KEY: &str = "enabled";

#[derive(Debug, Clone, Copy)]
pub struct McpDescriptor {
    pub source: &'static str,
    pub directory_source: &'static str,
    pub user_segments: &'static [&'static str],
    pub workspace_segments: &'static [&'static str],
    pub file_name: &'static str,
    pub config_key: &'static str,
}

pub const WITCODE_DESCRIPTOR: McpDescriptor = McpDescriptor {
    source: "witcodeagentmcp",
    directory_source: "witcode",
    user_segments: &[".witcode", "cli"],
    workspace_segments: &[".witcode"],
    file_name: "config.json",
    config_key: "mcp.servers",
};

pub const AGENTS_DESCRIPTOR: McpDescriptor = McpDescriptor {
    source: "witcodeagentmcp",
    directory_source: "agents",
    user_segments: &[".agents"],
    workspace_segments: &[".agents"],
    file_name: "mcp.json",
    config_key: "mcpServers",
};

fn descriptor_by_directory_source(source: &str) -> Option<&'static McpDescriptor> {
    match source {
        "witcode" => Some(&WITCODE_DESCRIPTOR),
        "agents" => Some(&AGENTS_DESCRIPTOR),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// User-directory resolution shared with the Host
// ---------------------------------------------------------------------------

/// 用户级 MCP 配置的两个根，与 Host 端
/// `McpConfigPaths::from_witcode_paths(WitcodePaths)` 的 user 部分完全同源：
///
/// - `witcode_config_file` = `WitcodePaths::cli_config_file()`，即
///   `{WITCODE_DATA_BASE_DIR 或 HOME}/.witcode/cli/config.json`（尊重 `WITCODE_DATA_BASE_DIR`）；
/// - `agents_home` = `WitcodePaths::agent_user_instructions_home_dir()`，即
///   `{HOME 或 USERPROFILE}/.agents/mcp.json` 的根（Host 语义下
///   `WITCODE_DATA_BASE_DIR` / `WITCODE_DESKTOP_HOME_DIR` 都不参与该路径）。
///
/// 历史上桌面端用单一 home（`WITCODE_DESKTOP_HOME_DIR > HOME > USERPROFILE`）拼两处路径，
/// 只设置 `WITCODE_DATA_BASE_DIR` 时会写到 Host 看不到的文件；拆成两个根后，
/// Host 读取的文件与这里读写的文件始终一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpUserRoots {
    /// Host 的 `McpConfigPaths::user_config`。
    pub witcode_config_file: PathBuf,
    /// Host 的 `McpConfigPaths::user_agents_config` 的父目录（即 `~`）。
    pub agents_home: PathBuf,
}

impl McpUserRoots {
    /// 从与 Host 相同的 [`WitcodePaths`] 派生用户级 MCP 路径。
    pub fn from_witcode_paths(paths: &WitcodePaths) -> Self {
        Self {
            witcode_config_file: paths.cli_config_file(),
            agents_home: paths.agent_user_instructions_home_dir(),
        }
    }

    /// 测试用：两处路径共享同一个 home（与旧行为一致）。
    #[cfg(test)]
    pub fn from_home(home: &Path) -> Self {
        Self {
            witcode_config_file: home.join(".witcode").join("cli").join("config.json"),
            agents_home: home.to_path_buf(),
        }
    }
}

/// 生产解析：使用与 `HostState` 初始化相同的 `WitcodePaths::from_env()`。
///
/// 环境变量需在进程启动前设置；Host 在首次使用时缓存同一份 `WitcodePaths`，
/// 运行期修改环境变量不会同步到已初始化的 Host。
pub fn resolve_user_roots() -> Option<McpUserRoots> {
    WitcodePaths::from_env()
        .ok()
        .map(|paths| McpUserRoots::from_witcode_paths(&paths))
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadMcpRequest {
    pub workspace_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveAction {
    Upsert,
    Delete,
    SetEnabled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpLocation {
    pub source: String,
    pub scope: String,
    pub directory_path: String,
    pub project_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SaveMcpRequest {
    pub action: SaveAction,
    pub name: String,
    pub config: Option<Map<String, Value>>,
    pub enabled: Option<bool>,
    pub project_path: Option<String>,
    pub location: Option<McpLocation>,
}

impl SaveMcpRequest {
    /// 本次保存实际落盘的 workspace；用户级保存返回 `None`。
    ///
    /// 用于保存成功后按需触发 Host 重建对应 workspace 的 MCP 运行时
    /// （用户级配置影响所有 workspace，交给 Host 的指纹机制处理）。
    pub fn target_workspace_path(&self) -> Option<&str> {
        match self.action {
            SaveAction::SetEnabled => match &self.location {
                // scope 为 user 时即使带了顶层 projectPath，写入的也是用户级文件。
                Some(location) if location.scope == "project" => location.project_path.as_deref(),
                Some(_) => None,
                None => self.project_path.as_deref(),
            },
            SaveAction::Upsert | SaveAction::Delete => self.project_path.as_deref(),
        }
    }
}

fn require_object_string(
    map: &Map<String, Value>,
    method: &str,
    key: &str,
) -> Result<String, String> {
    match map.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(Value::Null) | None => Err(format!("invalid arguments for {method}: missing {key}")),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {key} must be a string"
        )),
    }
}

fn optional_non_empty_path(
    value: Option<&Value>,
    method: &str,
    name: &str,
) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.contains('\0') {
                return Err(format!(
                    "invalid arguments for {method}: {name} contains NUL"
                ));
            }
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be a string"
        )),
    }
}

pub fn parse_load_request(args: &[Value]) -> Result<LoadMcpRequest, String> {
    const METHOD: &str = "loadMcpFromUserDirectory";
    match args.first() {
        None | Some(Value::Null) => Ok(LoadMcpRequest::default()),
        Some(Value::Object(map)) => Ok(LoadMcpRequest {
            workspace_path: optional_non_empty_path(
                map.get("workspacePath"),
                METHOD,
                "workspacePath",
            )?,
        }),
        Some(_) => Err(format!(
            "invalid arguments for {METHOD}: payload must be an object"
        )),
    }
}

fn parse_location(value: &Value, method: &str) -> Result<McpLocation, String> {
    let Value::Object(map) = value else {
        return Err(format!(
            "invalid arguments for {method}: location must be an object"
        ));
    };
    let source = require_object_string(map, method, "source")?;
    if descriptor_by_directory_source(&source).is_none() {
        return Err(format!(
            "invalid arguments for {method}: unsupported location.source: {source}"
        ));
    }
    let scope = require_object_string(map, method, "scope")?;
    if scope != "user" && scope != "project" {
        return Err(format!(
            "invalid arguments for {method}: location.scope must be user or project"
        ));
    }
    let directory_path = require_object_string(map, method, "directoryPath")?;
    let project_path =
        optional_non_empty_path(map.get("projectPath"), method, "location.projectPath")?;
    Ok(McpLocation {
        source,
        scope,
        directory_path,
        project_path,
    })
}

pub fn parse_save_request(args: &[Value]) -> Result<SaveMcpRequest, String> {
    const METHOD: &str = "saveMcpToUserDirectory";
    let map = util::arg_object(args, METHOD, 0, "payload")?;
    let action_text = require_object_string(map, METHOD, "action")?;
    let action = match action_text.as_str() {
        "upsert" => SaveAction::Upsert,
        "delete" => SaveAction::Delete,
        "set-enabled" => SaveAction::SetEnabled,
        other => {
            return Err(format!(
                "invalid arguments for {METHOD}: unsupported action: {other}"
            ));
        }
    };
    let source = require_object_string(map, METHOD, "source")?;
    if !matches!(
        source.as_str(),
        "witcodeagentmcp" | "claudeclimcp" | "geminiclimcp" | "codexclimcp" | "opencodemcp"
    ) {
        return Err(format!(
            "invalid arguments for {METHOD}: unsupported source: {source}"
        ));
    }
    let name = require_object_string(map, METHOD, "name")?;
    if name.is_empty() || name.contains('\0') {
        return Err(format!("invalid arguments for {METHOD}: invalid name"));
    }
    let project_path = optional_non_empty_path(map.get("projectPath"), METHOD, "projectPath")?;
    let mut config = None;
    let mut enabled = None;
    let mut location = None;
    match action {
        SaveAction::Upsert => match map.get("config") {
            Some(Value::Object(object)) => config = Some(object.clone()),
            _ => {
                return Err(format!(
                    "invalid arguments for {METHOD}: Missing MCP config for upsert action"
                ));
            }
        },
        SaveAction::SetEnabled => {
            enabled = match map.get("enabled") {
                Some(Value::Bool(value)) => Some(*value),
                _ => {
                    return Err(format!(
                        "invalid arguments for {METHOD}: Missing enabled value for MCP set-enabled action"
                    ));
                }
            };
            if let Some(value) = map.get("location").filter(|value| !value.is_null()) {
                location = Some(parse_location(value, METHOD)?);
            }
        }
        SaveAction::Delete => {}
    }
    Ok(SaveMcpRequest {
        action,
        name,
        config,
        enabled,
        project_path,
        location,
    })
}

// ---------------------------------------------------------------------------
// File helpers
// ---------------------------------------------------------------------------

fn read_json_object_for_update(path: &Path) -> Result<Map<String, Value>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let value: Value = serde_json::from_str(&raw)
                .map_err(|error| format!("failed to parse JSON in {}: {error}", path.display()))?;
            match value {
                Value::Object(map) => Ok(map),
                _ => Err(format!("{} must contain a JSON object", path.display())),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(format!("failed to read {}: {error}", path.display())),
    }
}

fn is_object(value: &Value) -> bool {
    value.is_object()
}

fn read_server_map(parsed: &Map<String, Value>, config_key: &str) -> Map<String, Value> {
    let raw = if config_key == "mcp.servers" {
        parsed
            .get("mcp")
            .and_then(Value::as_object)
            .and_then(|mcp| mcp.get("servers"))
            .and_then(Value::as_object)
    } else {
        parsed.get(config_key).and_then(Value::as_object)
    };
    let mut servers = Map::new();
    if let Some(raw) = raw {
        for (name, config) in raw {
            servers.insert(name.clone(), config.clone());
        }
    }
    servers
}

fn write_server_map(
    current: &Map<String, Value>,
    config_key: &str,
    servers: Map<String, Value>,
) -> Map<String, Value> {
    let mut next = current.clone();
    if config_key == "mcp.servers" {
        let mut mcp = current
            .get("mcp")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        mcp.insert("servers".to_owned(), Value::Object(servers));
        next.insert("mcp".to_owned(), Value::Object(mcp));
    } else {
        next.insert(config_key.to_owned(), Value::Object(servers));
    }
    next
}

fn read_server_enabled(config: &Map<String, Value>) -> bool {
    !matches!(config.get(ENABLED_KEY), Some(Value::Bool(false)))
}

fn set_server_enabled(config: &Map<String, Value>, enabled: bool) -> Map<String, Value> {
    let mut next = config.clone();
    next.remove(LEGACY_ENABLE_KEY);
    next.remove(ENABLED_KEY);
    if !enabled {
        next.insert(ENABLED_KEY.to_owned(), Value::Bool(false));
    }
    next
}

fn migrate_legacy_enable_flag(server_map: Map<String, Value>) -> (Map<String, Value>, bool) {
    let mut changed = false;
    let mut migrated = Map::new();
    for (name, config) in server_map {
        let Value::Object(object) = config else {
            migrated.insert(name, config);
            continue;
        };
        if !object.contains_key(LEGACY_ENABLE_KEY) {
            migrated.insert(name, Value::Object(object));
            continue;
        }
        changed = true;
        // When `enable` and `enabled` disagree, disabled wins so a server the user turned off is
        // never resurrected by a stale field.
        let disabled = matches!(object.get(LEGACY_ENABLE_KEY), Some(Value::Bool(false)))
            || matches!(object.get(ENABLED_KEY), Some(Value::Bool(false)));
        migrated.insert(name, Value::Object(set_server_enabled(&object, !disabled)));
    }
    (migrated, changed)
}

fn build_directory_config_path(
    descriptor: &McpDescriptor,
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<PathBuf, String> {
    if scope == "user" {
        // 与 Host 的 `McpConfigPaths::from_witcode_paths` 完全同源：
        // WitCode 用户配置直接复用 `WitcodePaths::cli_config_file()`；
        // `.agents` 用户配置以 `agent_user_instructions_home_dir()` 为根。
        if descriptor.directory_source == "agents" {
            let mut path = roots.agents_home.clone();
            for segment in descriptor.user_segments {
                path.push(segment);
            }
            path.push(descriptor.file_name);
            return Ok(path);
        }
        return Ok(roots.witcode_config_file.clone());
    }
    let workspace = workspace_path
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            format!(
                "Missing workspace path for {} workspace MCP config",
                descriptor.directory_source
            )
        })?;
    let mut path = PathBuf::from(workspace);
    for segment in descriptor.workspace_segments {
        path.push(segment);
    }
    path.push(descriptor.file_name);
    Ok(path)
}

fn build_location_value(
    descriptor: &McpDescriptor,
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<Value, String> {
    let file_path = build_directory_config_path(descriptor, scope, workspace_path, roots)?;
    let directory_path = file_path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut location = json!({
        "source": descriptor.directory_source,
        "scope": if scope == "workspace" { "project" } else { "user" },
        "directoryPath": directory_path,
    });
    if let Some(workspace) = workspace_path.filter(|path| !path.is_empty()) {
        if let Value::Object(map) = &mut location {
            map.insert(
                "projectPath".to_owned(),
                Value::String(workspace.to_owned()),
            );
        }
    }
    Ok(location)
}

fn remove_legacy_mcp_enabled_override(
    config: &Map<String, Value>,
    directory_path: &str,
    name: &str,
) -> (Map<String, Value>, bool) {
    let Some(mcp_object) = config.get("mcp").and_then(Value::as_object) else {
        return (config.clone(), false);
    };
    let Some(path_config) = mcp_object.get(directory_path).and_then(Value::as_object) else {
        return (config.clone(), false);
    };
    if !path_config.contains_key(name) {
        return (config.clone(), false);
    }
    let mut next_mcp = mcp_object.clone();
    let mut next_path = path_config.clone();
    next_path.remove(name);
    if next_path.is_empty() {
        next_mcp.remove(directory_path);
    } else {
        next_mcp.insert(directory_path.to_owned(), Value::Object(next_path));
    }
    let mut next = config.clone();
    next.insert("mcp".to_owned(), Value::Object(next_mcp));
    (next, true)
}

// ---------------------------------------------------------------------------
// Load / save
// ---------------------------------------------------------------------------

fn read_directory_servers_from_file(
    descriptor: &'static McpDescriptor,
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<Vec<Value>, String> {
    let file_path = build_directory_config_path(descriptor, scope, workspace_path, roots)?;
    let raw = match fs::read_to_string(&file_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!("failed to read {}: {error}", file_path.display()));
        }
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "failed to parse MCP config {}: {error}",
            file_path.display()
        )
    })?;
    let empty = Map::new();
    let parsed_object = parsed.as_object().unwrap_or(&empty);

    let (server_map, changed) =
        migrate_legacy_enable_flag(read_server_map(parsed_object, descriptor.config_key));
    if changed {
        // Best-effort in-place migration of the legacy `enable` flag; failures do not block load.
        if let Ok(current) = read_json_object_for_update(&file_path) {
            let (migrated, _) =
                migrate_legacy_enable_flag(read_server_map(&current, descriptor.config_key));
            let next = write_server_map(&current, descriptor.config_key, migrated);
            let _ = write_json_atomic(&file_path, &Value::Object(next));
        }
    }

    let location = build_location_value(descriptor, scope, workspace_path, roots)?;
    let file_path_string = file_path.to_string_lossy().into_owned();
    let mut records = Vec::with_capacity(server_map.len());
    for (name, config) in server_map {
        let Some(config_object) = config.as_object() else {
            continue;
        };
        let enabled = read_server_enabled(config_object);
        let mut record = json!({
            "source": descriptor.source,
            "scope": scope,
            "name": name,
            "config": config,
            "enabled": enabled,
            "location": location,
            "file": { "format": "json", "filePath": file_path_string },
        });
        if scope == "workspace" {
            if let (Some(workspace), Value::Object(map)) = (workspace_path, &mut record) {
                map.insert(
                    "projectPath".to_owned(),
                    Value::String(workspace.to_owned()),
                );
            }
        }
        records.push(record);
    }
    Ok(records)
}

fn read_preferred_servers(
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<Vec<Value>, String> {
    let witcode_servers =
        read_directory_servers_from_file(&WITCODE_DESCRIPTOR, scope, workspace_path, roots)?;
    if !witcode_servers.is_empty() {
        return Ok(witcode_servers);
    }
    read_directory_servers_from_file(&AGENTS_DESCRIPTOR, scope, workspace_path, roots)
}

pub fn load_mcp_with_roots(
    roots: &McpUserRoots,
    request: &LoadMcpRequest,
) -> Result<Value, String> {
    let mut servers = Vec::new();
    if let Some(workspace) = request.workspace_path.as_deref() {
        servers.extend(read_preferred_servers("workspace", Some(workspace), roots)?);
    }
    servers.extend(read_preferred_servers(
        "user",
        request.workspace_path.as_deref(),
        roots,
    )?);
    Ok(json!({ "servers": servers }))
}

#[cfg(test)]
pub fn load_mcp_in(home: &Path, request: &LoadMcpRequest) -> Result<Value, String> {
    load_mcp_with_roots(&McpUserRoots::from_home(home), request)
}

struct EnableTarget<'a> {
    descriptor: &'static McpDescriptor,
    scope: &'a str,
    workspace_path: Option<&'a str>,
    directory_path: &'a str,
}

fn write_server_enabled_to_file(
    target: &EnableTarget<'_>,
    name: &str,
    enabled: bool,
    roots: &McpUserRoots,
) -> Result<(), String> {
    let file_path = build_directory_config_path(
        target.descriptor,
        target.scope,
        target.workspace_path,
        roots,
    )?;
    let current = read_json_object_for_update(&file_path)?;
    if !read_server_map(&current, target.descriptor.config_key)
        .get(name)
        .is_some_and(is_object)
    {
        return Ok(());
    }
    let (server_map, _) =
        migrate_legacy_enable_flag(read_server_map(&current, target.descriptor.config_key));
    let existing = server_map.get(name).and_then(Value::as_object).cloned();
    let Some(existing) = existing else {
        return Ok(());
    };
    let mut next_map = server_map;
    next_map.insert(
        name.to_owned(),
        Value::Object(set_server_enabled(&existing, enabled)),
    );
    let next = write_server_map(&current, target.descriptor.config_key, next_map);
    let (cleaned, _) = remove_legacy_mcp_enabled_override(&next, target.directory_path, name);
    write_json_atomic(&file_path, &Value::Object(cleaned))
}

fn cleanup_legacy_mcp_enabled_override(
    location: &McpLocation,
    name: &str,
    roots: &McpUserRoots,
) -> Result<(), String> {
    let file_path = build_directory_config_path(&WITCODE_DESCRIPTOR, "user", None, roots)?;
    let current = read_json_object_for_update(&file_path)?;
    let (next, changed) =
        remove_legacy_mcp_enabled_override(&current, &location.directory_path, name);
    if !changed {
        return Ok(());
    }
    write_json_atomic(&file_path, &Value::Object(next))
}

fn update_witcode_servers_in_file(
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
    update: impl FnOnce(&mut Map<String, Value>),
) -> Result<(), String> {
    let file_path = build_directory_config_path(&WITCODE_DESCRIPTOR, scope, workspace_path, roots)?;
    let current = read_json_object_for_update(&file_path)?;
    let (mut servers, _) =
        migrate_legacy_enable_flag(read_server_map(&current, WITCODE_DESCRIPTOR.config_key));
    update(&mut servers);
    let next = write_server_map(&current, WITCODE_DESCRIPTOR.config_key, servers);
    write_json_atomic(&file_path, &Value::Object(next))
}

pub fn save_mcp_with_roots(roots: &McpUserRoots, request: &SaveMcpRequest) -> Result<(), String> {
    match request.action {
        SaveAction::SetEnabled => {
            let enabled = request
                .enabled
                .ok_or_else(|| "Missing enabled value for MCP set-enabled action".to_owned())?;
            let scope = if request.project_path.is_some() {
                "workspace"
            } else {
                "user"
            };
            let default_lookup = build_location_value(
                &WITCODE_DESCRIPTOR,
                scope,
                request.project_path.as_deref(),
                roots,
            )?;
            let (descriptor, location) = match &request.location {
                Some(location) => {
                    let descriptor =
                        descriptor_by_directory_source(&location.source).ok_or_else(|| {
                            format!(
                                "Unsupported MCP settings directory source: {}",
                                location.source
                            )
                        })?;
                    (descriptor, location.clone())
                }
                None => {
                    let directory_path = default_lookup
                        .get("directoryPath")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    (
                        &WITCODE_DESCRIPTOR,
                        McpLocation {
                            source: "witcode".to_owned(),
                            scope: if scope == "workspace" {
                                "project".to_owned()
                            } else {
                                "user".to_owned()
                            },
                            directory_path,
                            project_path: request.project_path.clone(),
                        },
                    )
                }
            };
            let target_scope = if location.scope == "project" {
                "workspace"
            } else {
                "user"
            };
            let workspace_path = match target_scope {
                "workspace" => location.project_path.clone(),
                _ => None,
            };
            let target = EnableTarget {
                descriptor,
                scope: target_scope,
                workspace_path: workspace_path.as_deref(),
                directory_path: &location.directory_path,
            };
            write_server_enabled_to_file(&target, &request.name, enabled, roots)?;
            cleanup_legacy_mcp_enabled_override(&location, &request.name, roots)
        }
        SaveAction::Upsert | SaveAction::Delete => {
            let scope = if request.project_path.is_some() {
                "workspace"
            } else {
                "user"
            };
            let config = request.config.clone();
            let name = request.name.clone();
            let action = request.action;
            update_witcode_servers_in_file(
                scope,
                request.project_path.as_deref(),
                roots,
                move |servers| match action {
                    SaveAction::Upsert => {
                        if let Some(config) = config {
                            servers.insert(name, Value::Object(config));
                        }
                    }
                    _ => {
                        servers.remove(&name);
                    }
                },
            )
        }
    }
}

#[cfg(test)]
pub fn save_mcp_in(home: &Path, request: &SaveMcpRequest) -> Result<(), String> {
    save_mcp_with_roots(&McpUserRoots::from_home(home), request)
}

// ---------------------------------------------------------------------------
// Legacy Common MCP migration
// ---------------------------------------------------------------------------

fn extract_balanced_json(text: &str, start_index: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes.get(start_index) != Some(&b'{') {
        return None;
    }
    let mut depth = 0_i32;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in bytes[start_index..].iter().enumerate() {
        let ch = *byte as char;
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let end = start_index + offset + 1;
                    if !text.is_char_boundary(start_index) || !text.is_char_boundary(end) {
                        return None;
                    }
                    return Some(&text[start_index..end]);
                }
            }
            _ => {}
        }
    }
    None
}

fn get_legacy_common_servers(value: &Value) -> Option<Map<String, Value>> {
    let object = value.as_object()?;
    let mcp = object.get("mcp")?.as_object()?;
    let raw_servers = mcp.get("mcpServers")?;
    let raw_map = raw_servers.as_object()?;
    let mut servers = Map::new();
    for (name, config) in raw_map {
        if is_object(config) {
            servers.insert(name.clone(), config.clone());
        }
    }
    Some(servers)
}

fn extract_legacy_common_mcp_from_text(text: &str) -> Option<Map<String, Value>> {
    let mut search_start = 0_usize;
    while search_start < text.len() {
        let key_index = text[search_start..].find("mcp-config")? + search_start;
        let json_start = text[key_index..].find('{')? + key_index;
        if let Some(json_text) = extract_balanced_json(text, json_start) {
            if let Ok(parsed) = serde_json::from_str::<Value>(json_text) {
                if let Some(servers) = get_legacy_common_servers(&parsed) {
                    return Some(servers);
                }
            }
        }
        search_start = key_index + "mcp-config".len();
    }
    None
}

fn read_legacy_store_json(store_json_path: &Path) -> Option<(Map<String, Value>, String)> {
    let raw = fs::read_to_string(store_json_path).ok()?;
    let store_root: Value = serde_json::from_str(&raw).ok()?;
    let store_object = store_root.as_object()?;
    let mcp_storage_raw = store_object.get("mcp-storage")?.as_str()?;
    let mcp_storage: Value = serde_json::from_str(mcp_storage_raw).ok()?;
    let state = mcp_storage.as_object()?.get("state")?.as_object()?;
    let config = state.get("config")?;
    let servers = get_legacy_common_servers(config)?;
    if servers.is_empty() {
        return None;
    }
    Some((servers, store_json_path.to_string_lossy().into_owned()))
}

enum NaturalToken {
    Number(u128),
    Text(String),
}

fn natural_tokens(value: &str) -> Vec<NaturalToken> {
    let chars: Vec<char> = value.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_ascii_digit() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            let text: String = chars[start..index].iter().collect();
            tokens.push(NaturalToken::Number(text.parse::<u128>().unwrap_or(0)));
        } else {
            let start = index;
            while index < chars.len() && !chars[index].is_ascii_digit() {
                index += 1;
            }
            let text: String = chars[start..index]
                .iter()
                .flat_map(|ch| ch.to_lowercase())
                .collect();
            tokens.push(NaturalToken::Text(text));
        }
    }
    tokens
}

fn natural_compare(left: &str, right: &str) -> Ordering {
    let left_tokens = natural_tokens(left);
    let right_tokens = natural_tokens(right);
    for (left_token, right_token) in left_tokens.iter().zip(right_tokens.iter()) {
        let ordering = match (left_token, right_token) {
            (NaturalToken::Number(a), NaturalToken::Number(b)) => a.cmp(b),
            (NaturalToken::Text(a), NaturalToken::Text(b)) => a.cmp(b),
            (NaturalToken::Number(_), NaturalToken::Text(_)) => Ordering::Less,
            (NaturalToken::Text(_), NaturalToken::Number(_)) => Ordering::Greater,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left_tokens.len().cmp(&right_tokens.len())
}

fn latin1_decode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| *byte as char).collect()
}

fn read_legacy_leveldb_dir(directory_path: &Path) -> Option<(Map<String, Value>, String)> {
    let mut entries: Vec<(String, PathBuf)> = fs::read_dir(directory_path)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".ldb") || lower.ends_with(".log") {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();
    entries.sort_by(|(left, _), (right, _)| natural_compare(right, left));
    for (_, path) in entries {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let text = latin1_decode(&bytes);
        if let Some(servers) = extract_legacy_common_mcp_from_text(&text) {
            return Some((servers, path.to_string_lossy().into_owned()));
        }
    }
    None
}

pub fn build_legacy_storage_candidates(
    legacy_storage_dir: Option<&str>,
    app_data: &Path,
    local_app_data: &Path,
) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = legacy_storage_dir.filter(|dir| !dir.trim().is_empty()) {
        candidates.push(PathBuf::from(dir));
    }
    candidates.push(app_data.join("ai.z.witcode").join("store.json"));
    candidates.push(
        local_app_data
            .join("ai.z.work")
            .join("EBWebView")
            .join("Default")
            .join("Local Storage")
            .join("leveldb"),
    );
    candidates.push(
        app_data
            .join("WitCode")
            .join("Local Storage")
            .join("leveldb"),
    );
    candidates.push(
        app_data
            .join("WitCode")
            .join("Partitions")
            .join("witcode-embedded-browser")
            .join("Local Storage")
            .join("leveldb"),
    );
    candidates.push(
        app_data
            .join("WitCode Dev")
            .join("Local Storage")
            .join("leveldb"),
    );
    candidates.push(
        app_data
            .join("WitCode Dev")
            .join("Partitions")
            .join("witcode-embedded-browser")
            .join("Local Storage")
            .join("leveldb"),
    );
    let mut deduped = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if !deduped.contains(&candidate) {
            deduped.push(candidate);
        }
    }
    deduped
}

pub fn migrate_legacy_common_mcp_from_candidates(candidates: &[PathBuf]) -> Value {
    for candidate in candidates {
        let found = if candidate.to_string_lossy().ends_with("store.json") {
            read_legacy_store_json(candidate)
        } else {
            read_legacy_leveldb_dir(candidate)
        };
        if let Some((servers, source_path)) = found {
            let total_count = servers.len();
            return json!({
                "servers": servers,
                "sourcePath": source_path,
                "totalCount": total_count,
                "importedCount": 0,
                "skippedCount": 0,
            });
        }
    }
    json!({
        "servers": {},
        "totalCount": 0,
        "importedCount": 0,
        "skippedCount": 0,
    })
}

// ---------------------------------------------------------------------------
// Tauri handlers
// ---------------------------------------------------------------------------

/// 读取 MCP 配置。用户级路径使用与 Host 相同的 [`resolve_user_roots`]。
pub fn load_user_mcp(request: &LoadMcpRequest) -> Result<Value, String> {
    let roots =
        resolve_user_roots().ok_or_else(|| "unable to resolve home directory".to_owned())?;
    load_mcp_with_roots(&roots, request)
}

/// 保存 MCP 配置并返回 `{ success }`。用户级路径与 Host 完全同源。
///
/// workspace 级保存成功后，如宿主已在本进程初始化，会请其重建该 workspace 的
/// MCP 运行时；用户级保存影响所有 workspace，依赖 Host 端的配置文件指纹
/// （mtime(ms)+len，每次查询 / agent turn 都会比较）在下一次使用时自动生效。
pub fn save_user_mcp(app: &tauri::AppHandle, request: &SaveMcpRequest) -> Result<Value, String> {
    let roots =
        resolve_user_roots().ok_or_else(|| "unable to resolve home directory".to_owned())?;
    match save_mcp_with_roots(&roots, request) {
        Ok(()) => {
            if let Some(workspace) = request.target_workspace_path() {
                reload_host_workspace_if_initialized(app, workspace);
            }
            Ok(json!({ "success": true }))
        }
        Err(error) => Ok(json!({ "success": false, "error": error })),
    }
}

/// 保存 workspace 级 MCP 配置后，如宿主已在本进程初始化，则请求其立即重建
/// 该 workspace 的 MCP 运行时（`HostMcpRuntime::reload_workspace`）。
///
/// 保存结果不依赖本函数：失败只记录日志。即使宿主尚未初始化或本次重建失败，
/// Host 端每次 `ensure_workspace*` / 状态查询都会比较 4 个配置文件的
/// mtime(ms)+len 指纹，因此新配置也会在下一次查询 / agent turn 时自动生效。
fn reload_host_workspace_if_initialized(app: &tauri::AppHandle, workspace_path: &str) {
    let Some(state) = app.try_state::<crate::host::HostState>() else {
        return;
    };
    // 只刷新已经初始化的宿主：未初始化时没有运行时需要重建，
    // 也不应因一次保存触发宿主冷启动。
    let Some(services) = state.initialized_services() else {
        return;
    };
    let mcp = Arc::clone(&services.mcp);
    let workspace = PathBuf::from(workspace_path);
    tauri::async_runtime::spawn(async move {
        if let Err(error) = mcp.reload_workspace(&workspace).await {
            eprintln!(
                "witcode: failed to reload MCP runtime for {}: {error}",
                workspace.display()
            );
        }
    });
}

#[allow(dead_code)]
pub fn load_mcp_from_user_directory(
    _app: &tauri::AppHandle,
    args: &[Value],
) -> Result<Value, String> {
    let request = parse_load_request(args)?;
    load_user_mcp(&request)
}

#[allow(dead_code)]
pub fn save_mcp_to_user_directory(app: &tauri::AppHandle, args: &[Value]) -> Result<Value, String> {
    let request = parse_save_request(args)?;
    save_user_mcp(app, &request)
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn parse_migrate_request(args: &[Value]) -> Result<Option<String>, String> {
    const METHOD: &str = "migrateLegacyCommonMcp";
    match args.first() {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => match map.get("legacyStorageDir") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(dir)) => {
                if dir.contains('\0') {
                    return Err(format!(
                        "invalid arguments for {METHOD}: legacyStorageDir contains NUL"
                    ));
                }
                let trimmed = dir.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(dir.clone()))
                }
            }
            Some(_) => Err(format!(
                "invalid arguments for {METHOD}: legacyStorageDir must be a string"
            )),
        },
        Some(_) => Err(format!(
            "invalid arguments for {METHOD}: payload must be an object"
        )),
    }
}

pub fn migrate_legacy_common_mcp_for_dir(
    app: &tauri::AppHandle,
    legacy_storage_dir: Option<String>,
) -> Value {
    let home = resolve_home_dir(app).unwrap_or_default();
    let app_data = non_empty_env("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Roaming"));
    let local_app_data = non_empty_env("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Local"));
    let candidates =
        build_legacy_storage_candidates(legacy_storage_dir.as_deref(), &app_data, &local_app_data);
    migrate_legacy_common_mcp_from_candidates(&candidates)
}

#[allow(dead_code)]
pub fn migrate_legacy_common_mcp(app: &tauri::AppHandle, args: &[Value]) -> Result<Value, String> {
    let legacy_storage_dir = parse_migrate_request(args)?;
    Ok(migrate_legacy_common_mcp_for_dir(app, legacy_storage_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("witcode-mcp-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    /// 用注入的 env 快照解析 roots，避免测试竞争进程级环境变量。
    fn roots_from_env(pairs: &[(&str, &str)], system_home: &Path) -> McpUserRoots {
        let env = witcode_host::WitcodeEnv::from_pairs(pairs.iter().copied());
        let paths = WitcodePaths::from_env_map_with_system_home(env, system_home.to_path_buf());
        McpUserRoots::from_witcode_paths(&paths)
    }

    #[test]
    fn user_roots_follow_host_witcode_paths_precedence() {
        let system_home = PathBuf::from("/system/home");

        // 只设置 WITCODE_DATA_BASE_DIR：.witcode 配置跟随数据目录，.agents 仍落在系统 home。
        let roots = roots_from_env(&[("WITCODE_DATA_BASE_DIR", "/data/base")], &system_home);
        assert_eq!(
            roots.witcode_config_file,
            PathBuf::from("/data/base/.witcode/cli/config.json")
        );
        assert_eq!(roots.agents_home, system_home);

        // HOME 同时作为默认数据目录与 .agents 根。
        let roots = roots_from_env(&[("HOME", "/home/user")], &system_home);
        assert_eq!(
            roots.witcode_config_file,
            PathBuf::from("/home/user/.witcode/cli/config.json")
        );
        assert_eq!(roots.agents_home, PathBuf::from("/home/user"));

        // 两者都设置：数据目录用 WITCODE_DATA_BASE_DIR，.agents 用 HOME。
        let roots = roots_from_env(
            &[
                ("HOME", "/home/user"),
                ("WITCODE_DATA_BASE_DIR", "/data/base"),
            ],
            &system_home,
        );
        assert_eq!(
            roots.witcode_config_file,
            PathBuf::from("/data/base/.witcode/cli/config.json")
        );
        assert_eq!(roots.agents_home, PathBuf::from("/home/user"));

        // WITCODE_DESKTOP_HOME_DIR 不参与 MCP 路径（与 Host 语义一致）。
        let roots = roots_from_env(
            &[
                ("WITCODE_DESKTOP_HOME_DIR", "/desktop/home"),
                ("HOME", "/home/user"),
            ],
            &system_home,
        );
        assert_eq!(
            roots.witcode_config_file,
            PathBuf::from("/home/user/.witcode/cli/config.json")
        );
        assert_eq!(roots.agents_home, PathBuf::from("/home/user"));

        // 只有 USERPROFILE 时：data_base_dir 的默认值来自系统 home（Host 语义），
        // .agents 根取 USERPROFILE。
        let roots = roots_from_env(&[("USERPROFILE", "/users/u")], &system_home);
        assert_eq!(
            roots.witcode_config_file,
            system_home.join(".witcode").join("cli").join("config.json")
        );
        assert_eq!(roots.agents_home, PathBuf::from("/users/u"));
    }

    #[test]
    fn split_user_roots_round_trip_matches_host_layouts() {
        let base = temp_dir("split-roots");
        let roots = McpUserRoots {
            witcode_config_file: base
                .join("data")
                .join(".witcode")
                .join("cli")
                .join("config.json"),
            agents_home: base.join("home"),
        };
        fs::create_dir_all(&roots.agents_home).unwrap();

        // WitCode 用户级保存 / 读取都使用 Host 的 cli_config_file()。
        let parsed = parse_save_request(&[json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "user-srv",
            "config": {"command": "node"}
        })])
        .unwrap();
        save_mcp_with_roots(&roots, &parsed).unwrap();
        assert!(roots.witcode_config_file.is_file());
        let loaded = load_mcp_with_roots(&roots, &LoadMcpRequest::default()).unwrap();
        let servers = loaded["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], json!("user-srv"));
        assert_eq!(
            servers[0]["file"]["filePath"],
            json!(roots.witcode_config_file.to_string_lossy())
        );
        assert_eq!(
            servers[0]["location"]["directoryPath"],
            json!(roots
                .witcode_config_file
                .parent()
                .unwrap()
                .to_string_lossy())
        );

        // 删除 WitCode 文件后回退到 `.agents`，读写都使用 agents_home。
        fs::remove_file(&roots.witcode_config_file).unwrap();
        let agents_file = roots.agents_home.join(".agents").join("mcp.json");
        fs::create_dir_all(agents_file.parent().unwrap()).unwrap();
        fs::write(
            &agents_file,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {"agents-srv": {"command": "uvx"}}
            }))
            .unwrap(),
        )
        .unwrap();
        let loaded = load_mcp_with_roots(&roots, &LoadMcpRequest::default()).unwrap();
        let servers = loaded["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], json!("agents-srv"));
        assert_eq!(
            servers[0]["file"]["filePath"],
            json!(agents_file.to_string_lossy())
        );

        let parsed = parse_save_request(&[json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "agents-srv", "enabled": false,
            "location": {
                "source": "agents", "scope": "user",
                "directoryPath": agents_file.parent().unwrap().to_string_lossy()
            }
        })])
        .unwrap();
        save_mcp_with_roots(&roots, &parsed).unwrap();
        assert_eq!(
            read_json(&agents_file)["mcpServers"]["agents-srv"]["enabled"],
            json!(false)
        );

        // workspace 级保存仍落在 workspace 下，与两个用户根无关。
        let workspace = base.join("ws");
        let parsed = parse_save_request(&[json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "ws-srv",
            "config": {"command": "x"},
            "projectPath": workspace.to_string_lossy()
        })])
        .unwrap();
        save_mcp_with_roots(&roots, &parsed).unwrap();
        assert!(workspace.join(".witcode").join("config.json").is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn save_request_reports_workspace_for_host_reload() {
        let user = parse_save_request(&[json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "s", "config": {"command": "x"}
        })])
        .unwrap();
        assert_eq!(user.target_workspace_path(), None);

        // user scope 的显式 location 即使带了顶层 projectPath 也只写用户级文件。
        let user_location = parse_save_request(&[json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "s", "enabled": true,
            "projectPath": "/ws",
            "location": {"source": "agents", "scope": "user", "directoryPath": "/agents"}
        })])
        .unwrap();
        assert_eq!(user_location.target_workspace_path(), None);

        let workspace = parse_save_request(&[json!({
            "action": "delete", "source": "witcodeagentmcp", "name": "s", "projectPath": "/ws"
        })])
        .unwrap();
        assert_eq!(workspace.target_workspace_path(), Some("/ws"));

        let workspace_location = parse_save_request(&[json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "s", "enabled": true,
            "location": {
                "source": "witcode", "scope": "project",
                "directoryPath": "/ws/.witcode", "projectPath": "/ws"
            }
        })])
        .unwrap();
        assert_eq!(workspace_location.target_workspace_path(), Some("/ws"));
    }

    #[test]
    fn request_parsing_validates_shapes() {
        assert_eq!(parse_load_request(&[]).unwrap(), LoadMcpRequest::default());
        assert_eq!(
            parse_load_request(&[json!({"workspacePath": " /ws "})])
                .unwrap()
                .workspace_path
                .as_deref(),
            Some(" /ws ")
        );
        assert_eq!(
            parse_load_request(&[json!({"workspacePath": ""})])
                .unwrap()
                .workspace_path,
            None
        );
        assert!(parse_load_request(&[json!("bad")]).is_err());
        assert!(parse_load_request(&[json!({"workspacePath": 1})]).is_err());

        let upsert = parse_save_request(&[json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "srv",
            "config": {"command": "npx", "args": ["-y", "pkg"]},
            "projectPath": "/ws"
        })])
        .unwrap();
        assert_eq!(upsert.action, SaveAction::Upsert);
        assert_eq!(upsert.name, "srv");
        assert_eq!(upsert.project_path.as_deref(), Some("/ws"));
        assert!(upsert.config.is_some());

        let enabled = parse_save_request(&[json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "srv",
            "enabled": false,
            "location": {"source": "agents", "scope": "project", "directoryPath": "/x", "projectPath": "/ws"}
        })])
        .unwrap();
        assert_eq!(enabled.enabled, Some(false));
        assert_eq!(enabled.location.unwrap().source, "agents");

        for bad in [
            json!({"action": "upsert", "source": "witcodeagentmcp", "name": "srv"}),
            json!({"action": "set-enabled", "source": "witcodeagentmcp", "name": "srv"}),
            json!({"action": "bogus", "source": "witcodeagentmcp", "name": "srv"}),
            json!({"action": "delete", "source": "unknown", "name": "srv"}),
            json!({"action": "delete", "source": "witcodeagentmcp", "name": ""}),
            json!({"action": "set-enabled", "source": "witcodeagentmcp", "name": "s", "enabled": true,
                   "location": {"source": "claude", "scope": "user", "directoryPath": "/x"}}),
            json!({"action": "set-enabled", "source": "witcodeagentmcp", "name": "s", "enabled": true,
                   "location": {"source": "witcode", "scope": "global", "directoryPath": "/x"}}),
        ] {
            assert!(
                parse_save_request(std::slice::from_ref(&bad)).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn user_directory_round_trip_preserves_other_config_and_migrates_legacy_enable() {
        let home = temp_dir("user");
        let config_path = home.join(".witcode").join("cli").join("config.json");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            serde_json::to_string_pretty(&json!({
                "provider": {"token": "keep-me"},
                "mcp": {"servers": {
                    "legacy-off": {"command": "a", "enable": false, "enabled": true},
                    "legacy-on": {"command": "b", "enable": true}
                }, "other": 1}
            }))
            .unwrap(),
        )
        .unwrap();

        let loaded = load_mcp_in(&home, &LoadMcpRequest::default()).unwrap();
        let servers = loaded["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 2);
        let legacy_off = servers.iter().find(|s| s["name"] == "legacy-off").unwrap();
        assert_eq!(legacy_off["enabled"], json!(false));
        assert_eq!(legacy_off["scope"], json!("user"));
        assert_eq!(legacy_off["source"], json!("witcodeagentmcp"));
        assert_eq!(legacy_off["file"]["format"], json!("json"));
        assert_eq!(legacy_off["location"]["source"], json!("witcode"));
        assert_eq!(legacy_off["location"]["scope"], json!("user"));
        assert!(legacy_off["config"].get("enable").is_none());
        let legacy_on = servers.iter().find(|s| s["name"] == "legacy-on").unwrap();
        assert_eq!(legacy_on["enabled"], json!(true));
        // Migration persisted and kept unrelated fields.
        let migrated = read_json(&config_path);
        assert_eq!(migrated["provider"]["token"], json!("keep-me"));
        assert_eq!(migrated["mcp"]["other"], json!(1));
        assert!(migrated["mcp"]["servers"]["legacy-off"]
            .get("enable")
            .is_none());

        let save = |request: Value| {
            let parsed = parse_save_request(&[request]).unwrap();
            save_mcp_in(&home, &parsed)
        };
        save(json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "srv",
            "config": {"command": "npx", "args": ["-y", "server"], "env": {"A": "1"}}
        }))
        .unwrap();
        let after_upsert = read_json(&config_path);
        assert_eq!(after_upsert["provider"]["token"], json!("keep-me"));
        assert_eq!(after_upsert["mcp"]["other"], json!(1));
        assert_eq!(
            after_upsert["mcp"]["servers"]["srv"]["command"],
            json!("npx")
        );
        assert!(after_upsert["mcp"]["servers"]["srv"]
            .as_object()
            .unwrap()
            .get("enabled")
            .is_none());

        save(json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "srv", "enabled": false
        }))
        .unwrap();
        assert_eq!(
            read_json(&config_path)["mcp"]["servers"]["srv"]["enabled"],
            json!(false)
        );
        save(json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "srv", "enabled": true
        }))
        .unwrap();
        assert!(read_json(&config_path)["mcp"]["servers"]["srv"]
            .get("enabled")
            .is_none());

        // Enabling a missing server is a no-op and does not create entries.
        save(json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "ghost", "enabled": false
        }))
        .unwrap();
        assert!(read_json(&config_path)["mcp"]["servers"]
            .get("ghost")
            .is_none());

        save(json!({
            "action": "delete", "source": "witcodeagentmcp", "name": "srv"
        }))
        .unwrap();
        let after_delete = read_json(&config_path);
        assert!(after_delete["mcp"]["servers"].get("srv").is_none());
        assert_eq!(after_delete["provider"]["token"], json!("keep-me"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn workspace_and_agents_sources_follow_priority_and_location_rules() {
        let home = temp_dir("workspace-home");
        let workspace = temp_dir("workspace-ws");

        // No configs yet.
        let empty = load_mcp_in(
            &home,
            &LoadMcpRequest {
                workspace_path: Some(workspace.to_string_lossy().into_owned()),
            },
        )
        .unwrap();
        assert_eq!(empty["servers"], json!([]));

        // Agents fallback for user scope.
        let agents_user = home.join(".agents").join("mcp.json");
        fs::create_dir_all(agents_user.parent().unwrap()).unwrap();
        fs::write(
            &agents_user,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {"agents-srv": {"command": "uvx"}, "skip": 1}
            }))
            .unwrap(),
        )
        .unwrap();

        let loaded = load_mcp_in(&home, &LoadMcpRequest::default()).unwrap();
        let servers = loaded["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], json!("agents-srv"));
        assert_eq!(servers[0]["location"]["source"], json!("agents"));
        assert_eq!(servers[0]["location"]["scope"], json!("user"));
        assert!(servers[0].get("projectPath").is_none());

        // Workspace witcode source takes priority; workspace records come first, then user.
        let parsed = parse_save_request(&[json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "ws-srv",
            "config": {"type": "http", "url": "https://example.com/mcp"},
            "projectPath": workspace.to_string_lossy()
        })])
        .unwrap();
        save_mcp_in(&home, &parsed).unwrap();
        let ws_config = workspace.join(".witcode").join("config.json");
        assert!(ws_config.is_file());
        assert!(ws_config.starts_with(&workspace));

        let loaded = load_mcp_in(
            &home,
            &LoadMcpRequest {
                workspace_path: Some(workspace.to_string_lossy().into_owned()),
            },
        )
        .unwrap();
        let servers = loaded["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["name"], json!("ws-srv"));
        assert_eq!(servers[0]["scope"], json!("workspace"));
        assert_eq!(
            servers[0]["projectPath"],
            json!(workspace.to_string_lossy())
        );
        assert_eq!(servers[0]["location"]["scope"], json!("project"));
        assert_eq!(servers[0]["location"]["source"], json!("witcode"));
        assert_eq!(
            servers[0]["location"]["projectPath"],
            json!(workspace.to_string_lossy())
        );
        assert_eq!(servers[1]["name"], json!("agents-srv"));
        assert_eq!(
            servers[1]["location"]["projectPath"],
            json!(workspace.to_string_lossy())
        );

        // Adding a witcode user server hides the agents user source entirely.
        let parsed = parse_save_request(&[json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "user-srv",
            "config": {"command": "node"}
        })])
        .unwrap();
        save_mcp_in(&home, &parsed).unwrap();
        let loaded = load_mcp_in(&home, &LoadMcpRequest::default()).unwrap();
        assert_eq!(loaded["servers"].as_array().unwrap().len(), 1);
        assert_eq!(loaded["servers"][0]["name"], json!("user-srv"));

        // set-enabled with an explicit agents location edits the agents file.
        let parsed = parse_save_request(&[json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "agents-srv", "enabled": false,
            "location": {
                "source": "agents", "scope": "user",
                "directoryPath": home.join(".agents").to_string_lossy()
            }
        })])
        .unwrap();
        save_mcp_in(&home, &parsed).unwrap();
        let agents_after = read_json(&agents_user);
        assert_eq!(
            agents_after["mcpServers"]["agents-srv"]["enabled"],
            json!(false)
        );
        assert_eq!(agents_after["mcpServers"]["skip"], json!(1));

        // Workspace set-enabled without projectPath fails and leaves config untouched.
        let parsed = parse_save_request(&[json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "ws-srv", "enabled": false,
            "location": {"source": "witcode", "scope": "project", "directoryPath": workspace.to_string_lossy()}
        })])
        .unwrap();
        assert!(save_mcp_in(&home, &parsed)
            .unwrap_err()
            .contains("Missing workspace path"));
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&workspace);
    }

    #[test]
    fn corrupt_existing_config_surfaces_error_without_overwriting() {
        let home = temp_dir("corrupt");
        let config_path = home.join(".witcode").join("cli").join("config.json");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(&config_path, "{ not json").unwrap();
        let parsed = parse_save_request(&[json!({
            "action": "upsert", "source": "witcodeagentmcp", "name": "srv",
            "config": {"command": "x"}
        })])
        .unwrap();
        let error = save_mcp_in(&home, &parsed).unwrap_err();
        assert!(error.contains("failed to parse JSON"));
        assert_eq!(fs::read_to_string(&config_path).unwrap(), "{ not json");
        let error = load_mcp_in(&home, &LoadMcpRequest::default()).unwrap_err();
        assert!(error.contains("failed to parse MCP config"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn set_enabled_cleans_legacy_override_entries() {
        let home = temp_dir("legacy-override");
        let config_path = home.join(".witcode").join("cli").join("config.json");
        let agents_dir = home.join(".agents");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::create_dir_all(&agents_dir).unwrap();
        fs::write(
            agents_dir.join("mcp.json"),
            serde_json::to_string_pretty(&json!({
                "mcpServers": {"legacy": {"command": "x", "enable": false}}
            }))
            .unwrap(),
        )
        .unwrap();
        let directory = agents_dir.to_string_lossy().into_owned();
        fs::write(
            &config_path,
            serde_json::to_string_pretty(&json!({
                "mcp": {
                    "servers": {},
                    directory.clone(): {"legacy": {"enabled": true}}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let parsed = parse_save_request(&[json!({
            "action": "set-enabled", "source": "witcodeagentmcp", "name": "legacy", "enabled": true,
            "location": {"source": "agents", "scope": "user", "directoryPath": directory}
        })])
        .unwrap();
        save_mcp_in(&home, &parsed).unwrap();
        let agents = read_json(&agents_dir.join("mcp.json"));
        assert!(agents["mcpServers"]["legacy"].get("enable").is_none());
        assert!(agents["mcpServers"]["legacy"].get("enabled").is_none());
        let cli = read_json(&config_path);
        assert!(cli["mcp"].get(directory).is_none());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn legacy_store_json_and_leveldb_extraction() {
        let dir = temp_dir("legacy");
        let app_data = dir.join("Roaming");
        let local = dir.join("Local");
        let store_dir = app_data.join("ai.z.witcode");
        fs::create_dir_all(&store_dir).unwrap();
        let store_path = store_dir.join("store.json");
        let inner = json!({
            "state": {
                "config": {
                    "mcp": {
                        "mcpServers": {
                            "store-srv": {"command": "store-cmd"},
                            "bad": "ignored"
                        }
                    }
                }
            }
        });
        fs::write(
            &store_path,
            serde_json::to_string(&json!({
                "mcp-storage": inner.to_string(),
                "other": true
            }))
            .unwrap(),
        )
        .unwrap();

        let candidates = build_legacy_storage_candidates(None, &app_data, &local);
        assert_eq!(candidates[0], store_path);
        assert_eq!(candidates.len(), 6);
        let result = migrate_legacy_common_mcp_from_candidates(&candidates);
        assert_eq!(
            result["servers"]["store-srv"]["command"],
            json!("store-cmd")
        );
        assert!(result["servers"].get("bad").is_none());
        assert_eq!(result["sourcePath"], json!(store_path.to_string_lossy()));
        assert_eq!(result["totalCount"], json!(1));
        assert_eq!(result["importedCount"], json!(0));
        assert_eq!(result["skippedCount"], json!(0));

        // LevelDB directory with latin1 binary prefix, natural sort descending.
        let level_dir = dir.join("leveldb");
        fs::create_dir_all(&level_dir).unwrap();
        let payload = "x\u{1}\u{0}\"mcp-config\":{\"mcp\":{\"mcpServers\":{\"ldb-srv\":{\"url\":\"http://h/{a}\"}}}}tail";
        fs::write(level_dir.join("000002.log"), "no config here").unwrap();
        fs::write(
            level_dir.join("000010.ldb"),
            latin1_decode(payload.as_bytes()),
        )
        .unwrap();
        fs::write(level_dir.join("notes.txt"), payload).unwrap();
        let result = migrate_legacy_common_mcp_from_candidates(std::slice::from_ref(&level_dir));
        assert_eq!(result["servers"]["ldb-srv"]["url"], json!("http://h/{a}"));
        assert_eq!(
            result["sourcePath"],
            json!(level_dir.join("000010.ldb").to_string_lossy())
        );

        // Custom legacyStorageDir wins and scans only the first candidate with data.
        let custom = dir.join("custom");
        fs::create_dir_all(&custom).unwrap();
        fs::write(
            custom.join("001.ldb"),
            "junk \"mcp-config\" {\"mcp\":{\"mcpServers\":{\"first\":{\"command\":\"1\"}}}}",
        )
        .unwrap();
        fs::write(
            custom.join("002.ldb"),
            "\"mcp-config\" {\"mcp\":{\"mcpServers\":{\"second\":{\"command\":\"2\"}}}}",
        )
        .unwrap();
        let custom_candidates = build_legacy_storage_candidates(
            Some(custom.to_string_lossy().as_ref()),
            &app_data,
            &local,
        );
        assert_eq!(custom_candidates[0], custom);
        let result = migrate_legacy_common_mcp_from_candidates(&custom_candidates);
        assert_eq!(result["servers"]["second"]["command"], json!("2"));
        assert_eq!(
            result["sourcePath"],
            json!(custom.join("002.ldb").to_string_lossy())
        );

        let first = migrate_legacy_common_mcp_from_candidates(std::slice::from_ref(&custom));
        assert_eq!(first["servers"]["second"]["command"], json!("2"));
        assert_eq!(
            first["sourcePath"],
            json!(custom.join("002.ldb").to_string_lossy())
        );

        // Nothing found.
        let empty = migrate_legacy_common_mcp_from_candidates(&[dir.join("missing")]);
        assert_eq!(empty["servers"], json!({}));
        assert_eq!(empty["totalCount"], json!(0));
        assert!(empty.get("sourcePath").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn natural_compare_orders_numeric_runs_descending() {
        let mut names = vec!["a10.ldb", "a2.ldb", "a1.log", "b1.ldb"];
        names.sort_by(|left, right| natural_compare(right, left));
        assert_eq!(names, vec!["b1.ldb", "a10.ldb", "a2.ldb", "a1.log"]);
        assert_eq!(
            extract_balanced_json(r#"x {"a":"}","b":{"c":1}} y"#, 2),
            Some(r#"{"a":"}","b":{"c":1}}"#)
        );
        assert_eq!(extract_balanced_json("x {\"a\": 1", 2), None);
    }
}
