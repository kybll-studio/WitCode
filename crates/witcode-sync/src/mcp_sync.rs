//! `mcp-sync` service (upstream `mcp-sync/mcpSyncService.ts`, `mcp-sync/mcpSync.ts`,
//! `data-sync/mcpDataSync.ts`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value as Json};
use witcode_rpc::{BoxFuture, Error, Value};
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::contract::{
    import_results_value, parse_import_items, parse_keys, parse_workspace, DataSyncImportItem,
    DataSyncImportResultItem,
};
use crate::error::{plain_error, SyncResult};
use crate::layout::{
    home_dir, optional_string_field, required_string_field, user_agents_mcp_config_path,
    user_witcode_cli_config_path,
};
use crate::util::{
    args_from_value, js_string, json_to_value, locale_compare, method_not_found, optional_object,
    path_to_string, posix_join, required_object, sha256_text, stable_stringify, to_wire,
    update_json_object_file_result, void_result, win32_join, write_bytes_atomic,
};
use crate::write_access::check_remote_sync_directory_write_access;

const ENABLED_KEY: &str = "enabled";
const LEGACY_ENABLE_KEY: &str = "enable";
const SECRET_CONFIG_FILE_MODE: u32 = 0o600;
const COMPAT_CONFIG_ERROR: &str =
    "target uses the ~/.agents/mcp.json compatibility config; pushing would disable it";

/// Callback type for host-injected MCP runtime operations.
pub type McpSyncHandler =
    Arc<dyn Fn(Json) -> BoxFuture<'static, Result<Json, Error>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct McpSyncDependencies {
    /// Execution-plane status listing (real connect/listTools happens in the agent process).
    pub list_mcp_server_statuses: Option<McpSyncHandler>,
    /// Workspace MCP trust persistence.
    pub set_workspace_mcp_trust: Option<McpSyncHandler>,
}

#[derive(Clone)]
pub struct McpSyncOptions {
    pub paths: WitcodePaths,
    pub dependencies: McpSyncDependencies,
}

impl McpSyncOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            dependencies: McpSyncDependencies::default(),
        }
    }
}

/// Service backing the `mcp-sync` channel.
#[derive(Clone)]
pub struct McpSyncService {
    paths: WitcodePaths,
    dependencies: McpSyncDependencies,
}

impl McpSyncService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(McpSyncOptions::new(paths))
    }

    pub fn with_options(options: McpSyncOptions) -> Self {
        Self {
            paths: options.paths,
            dependencies: options.dependencies,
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
            "checkSyncWriteAccess" => self.check_sync_write_access(),
            "exportSyncItems" => self.export_sync_items(&args),
            "getSyncContentHashes" => self.get_sync_content_hashes(&args),
            "importSyncItems" => self.import_sync_items(&args),
            "listSyncItems" => self.list_sync_items(),
            "listWorkspaceMcpServerStatuses" => {
                self.list_workspace_mcp_server_statuses(&args).await
            }
            "loadMcpFromUserDirectory" => self.load_mcp_from_user_directory(&args),
            "saveMcpToUserDirectory" => self.save_mcp_to_user_directory(&args),
            "setWorkspaceMcpTrust" => self.set_workspace_mcp_trust(&args).await,
            other => Err(method_not_found(other)),
        }
    }

    fn list_sync_items(&self) -> SyncResult<Value> {
        let home = self.home();
        let resolved = resolve_user_mcp(&home)?;
        let items: Vec<Json> = resolved
            .records
            .iter()
            .map(|(key, record)| {
                let mut map = Map::new();
                map.insert("key".to_owned(), Json::String(key.clone()));
                map.insert("name".to_owned(), Json::String(record.name.clone()));
                map.insert("enabled".to_owned(), Json::Bool(record.enabled));
                Json::Object(map)
            })
            .collect();
        let mut result = Map::new();
        result.insert("items".to_owned(), Json::Array(items));
        result.insert("homeDir".to_owned(), Json::String(path_to_string(&home)));
        if resolved.uses_compat_config {
            result.insert(
                "importBlockedReason".to_owned(),
                Json::String("target-compat-config".to_owned()),
            );
        }
        Ok(json_to_value(Json::Object(result)))
    }

    fn get_sync_content_hashes(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let keys = parse_keys(&params)?;
        let workspace = parse_workspace(&params)?;
        let home = self.home();
        let resolved = resolve_user_mcp(&home)?;
        let source_home_dir = path_to_string(&home);
        let mut hashes = Map::new();
        for key in keys {
            let Some(record) = resolved.get(&key) else {
                continue;
            };
            let target_home = params
                .get("targetHomeDir")
                .and_then(Json::as_str)
                .filter(|value| !value.is_empty());
            let config = if let Some(target_home_dir) = target_home {
                let paths = McpPathRewrite {
                    source_home_dir: source_home_dir.clone(),
                    source_workspace_path: workspace
                        .as_ref()
                        .and_then(|ws| ws.source_workspace_path.clone()),
                    target_home_dir: target_home_dir.to_owned(),
                    target_workspace_path: workspace
                        .as_ref()
                        .and_then(|ws| ws.target_workspace_path.clone()),
                };
                rewrite_filesystem_mcp_config(&record.name, record.config.clone(), &paths)
            } else {
                record.config.clone()
            };
            hashes.insert(key, Json::String(hash_mcp_config(&config)));
        }
        let mut result = Map::new();
        result.insert("hashes".to_owned(), Json::Object(hashes));
        Ok(json_to_value(Json::Object(result)))
    }

    fn check_sync_write_access(&self) -> SyncResult<Value> {
        let home = self.home();
        let config_path = user_witcode_cli_config_path(&home);
        let directory = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.clone());
        let result = check_remote_sync_directory_write_access(&directory);
        to_wire(&result)
    }

    fn export_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let keys = parse_keys(&params)?;
        let workspace = parse_workspace(&params)?;
        let home = self.home();
        let resolved = resolve_user_mcp(&home)?;
        let mut payload = Map::new();
        payload.insert(
            "sourceHomeDir".to_owned(),
            Json::String(path_to_string(&home)),
        );
        if let Some(workspace) = &workspace {
            if let Some(source) = &workspace.source_workspace_path {
                payload.insert(
                    "sourceWorkspacePath".to_owned(),
                    Json::String(source.clone()),
                );
            }
            if let Some(target) = &workspace.target_workspace_path {
                payload.insert(
                    "targetWorkspacePath".to_owned(),
                    Json::String(target.clone()),
                );
            }
        }
        let mut items = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(record) = resolved.get(&key) else {
                return Err(plain_error(format!("mcp sync item not found: {key}")));
            };
            let mut item = Map::new();
            item.insert("key".to_owned(), Json::String(key));
            item.insert("name".to_owned(), Json::String(record.name.clone()));
            item.insert("config".to_owned(), record.config.clone());
            item.insert("enabled".to_owned(), Json::Bool(record.enabled));
            items.push(Json::Object(item));
        }
        payload.insert("items".to_owned(), Json::Array(items));
        Ok(json_to_value(Json::Object(payload)))
    }

    fn import_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let items = parse_import_items(&params)?;
        let home = self.home();
        let payload = params.get("payload").cloned().unwrap_or(Json::Null);
        let fail_all = |error: &str| -> SyncResult<Value> {
            let results: Vec<DataSyncImportResultItem> = items
                .iter()
                .map(|item| DataSyncImportResultItem::failed(item.key.clone(), error))
                .collect();
            Ok(import_results_value(&results))
        };

        match &payload {
            Json::Object(_) => {}
            other => {
                return fail_all(&format!(
                    "payload must be an object (got {})",
                    crate::util::json_type_name(other)
                ));
            }
        }
        let payload = match payload {
            Json::Object(map) => map,
            _ => unreachable!(),
        };
        let resolved = match resolve_user_mcp(&home) {
            Ok(resolved) => resolved,
            Err(error) => return fail_all(&error.to_string()),
        };
        if resolved.uses_compat_config {
            return fail_all(COMPAT_CONFIG_ERROR);
        }
        let payload_items = match parse_payload_items(&payload) {
            Ok(items) => items,
            Err(error) => return fail_all(&error.to_string()),
        };
        let payload_by_key: HashMap<String, PayloadMcpItem> = payload_items
            .into_iter()
            .map(|item| (item.key.clone(), item))
            .collect();
        let paths = McpPathRewrite {
            source_home_dir: payload
                .get("sourceHomeDir")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            source_workspace_path: optional_string_field(&payload, "sourceWorkspacePath")
                .map(ToOwned::to_owned),
            target_home_dir: path_to_string(&home),
            target_workspace_path: optional_string_field(&payload, "targetWorkspacePath")
                .map(ToOwned::to_owned),
        };
        let config_path = user_witcode_cli_config_path(&home);
        let mut results: Vec<DataSyncImportResultItem> = Vec::with_capacity(items.len());
        let outcome = update_json_object_file_result(&config_path, |config| {
            let mut servers = read_witcode_server_map(&config);
            results = items
                .iter()
                .map(|item| {
                    apply_import_item(&mut servers, item, payload_by_key.get(&item.key), &paths)
                })
                .collect();
            let changed = results
                .iter()
                .any(|result| result.status == "created" || result.status == "updated");
            Ok::<Map<String, Json>, Error>(if changed {
                write_witcode_server_map(&config, servers)
            } else {
                config
            })
        });
        if let Err(error) = outcome {
            return fail_all(&error.to_string());
        }
        Ok(import_results_value(&results))
    }

    fn load_mcp_from_user_directory(&self, args: &[&Value]) -> SyncResult<Value> {
        let request = optional_object(args, 0, "request")?;
        let home = self.home();
        let workspace_path = request
            .as_ref()
            .and_then(|request| request.get("workspacePath"))
            .and_then(Json::as_str)
            .filter(|value| !value.is_empty());
        let mut servers: Vec<Value> = Vec::new();
        if let Some(workspace_path) = workspace_path {
            servers.extend(
                read_directory_servers_from_preferred_sources(
                    &home,
                    McpScope::Workspace,
                    Some(workspace_path),
                )?
                .into_iter()
                .map(json_to_value),
            );
        }
        servers.extend(
            read_directory_servers_from_preferred_sources(&home, McpScope::User, workspace_path)?
                .into_iter()
                .map(json_to_value),
        );
        Ok(Value::Object(vec![(
            "servers".to_owned(),
            Value::Array(servers),
        )]))
    }

    fn save_mcp_to_user_directory(&self, args: &[&Value]) -> SyncResult<Value> {
        let payload = required_object(args, 0, "payload")?;
        let action = payload
            .get("action")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned();
        let home = self.home();
        if action == "set-enabled" {
            let enabled = match payload.get("enabled") {
                Some(Json::Bool(flag)) => *flag,
                _ => {
                    return Err(plain_error(
                        "Missing enabled value for MCP set-enabled action",
                    ))
                }
            };
            let Some(name) = payload.get("name").and_then(Json::as_str) else {
                return Ok(void_result());
            };
            let project_path = payload
                .get("projectPath")
                .and_then(Json::as_str)
                .filter(|value| !value.is_empty());
            let scope = if project_path.is_some() {
                McpScope::Workspace
            } else {
                McpScope::User
            };
            let location = match payload.get("location") {
                Some(Json::Object(location)) => parse_location(location)?,
                Some(Json::Null) | None => {
                    build_directory_mcp_location(&home, McpSource::Witcode, scope, project_path)?
                }
                Some(other) => {
                    return Err(plain_error(format!(
                        "location must be an object (got {})",
                        crate::util::json_type_name(other)
                    )))
                }
            };
            let source = source_from_directory_source(&location.source)?;
            write_server_enabled_to_file(&home, source, &location, name, enabled)?;
            cleanup_legacy_mcp_enabled_override(&home, &location, name)?;
            return Ok(void_result());
        }

        let name = required_string_field(&payload, "name")?;
        let project_path = payload
            .get("projectPath")
            .and_then(Json::as_str)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let scope = if project_path.is_some() {
            McpScope::Workspace
        } else {
            McpScope::User
        };
        let entries = read_directory_servers_from_file(
            &home,
            McpSource::Witcode,
            scope,
            project_path.as_deref(),
        )?
        .unwrap_or_default();
        let mut next_servers = Map::new();
        for (server_name, config) in entries {
            next_servers.insert(server_name, config);
        }
        if action == "upsert" {
            let config = match payload.get("config") {
                None | Some(Json::Null) => None,
                Some(Json::Bool(false)) => None,
                Some(Json::String(text)) if text.is_empty() => None,
                Some(Json::Number(number)) if number.as_f64() == Some(0.0) => None,
                Some(config) => Some(config.clone()),
            };
            let Some(config) = config else {
                return Err(plain_error("Missing MCP config for upsert action"));
            };
            next_servers.insert(name, config);
        } else {
            next_servers.remove(&name);
        }
        write_witcode_servers_to_file(&home, scope, next_servers, project_path.as_deref())?;
        Ok(void_result())
    }

    async fn list_workspace_mcp_server_statuses(&self, args: &[&Value]) -> SyncResult<Value> {
        let Some(handler) = self.dependencies.list_mcp_server_statuses.clone() else {
            return Err(plain_error(
                "MCP server status listing is unavailable in this runtime",
            ));
        };
        let params = required_object(args, 0, "params")?;
        let result = handler(Json::Object(params)).await?;
        Ok(json_to_value(result))
    }

    async fn set_workspace_mcp_trust(&self, args: &[&Value]) -> SyncResult<Value> {
        let Some(handler) = self.dependencies.set_workspace_mcp_trust.clone() else {
            return Err(plain_error("workspace_mcp_trust_unavailable"));
        };
        let params = required_object(args, 0, "params")?;
        let result = handler(Json::Object(params)).await?;
        Ok(json_to_value(result))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpSource {
    Witcode,
    Agents,
}

impl McpSource {
    fn directory_source(self) -> &'static str {
        match self {
            Self::Witcode => "witcode",
            Self::Agents => "agents",
        }
    }

    fn user_config_dir_segments(self) -> &'static [&'static str] {
        match self {
            Self::Witcode => &[DATA_ROOT_DIR_NAME, "cli"],
            Self::Agents => &[".agents"],
        }
    }

    fn workspace_config_dir_segments(self) -> &'static [&'static str] {
        match self {
            Self::Witcode => &[".witcode"],
            Self::Agents => &[".agents"],
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            Self::Witcode => "config.json",
            Self::Agents => "mcp.json",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpScope {
    User,
    Workspace,
}

impl McpScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Workspace => "workspace",
        }
    }
}

#[derive(Clone)]
struct UserMcpRecord {
    name: String,
    config: Json,
    enabled: bool,
    source: McpSource,
}

struct ResolvedUserMcp {
    records: Vec<(String, UserMcpRecord)>,
    index: HashMap<String, usize>,
    uses_compat_config: bool,
}

impl ResolvedUserMcp {
    fn get(&self, key: &str) -> Option<&UserMcpRecord> {
        self.index
            .get(key)
            .and_then(|position| self.records.get(*position))
            .map(|(_, record)| record)
    }
}

#[derive(Clone)]
struct DirectoryMcpLocation {
    source: String,
    scope: String,
    directory_path: String,
    project_path: Option<String>,
}

impl DirectoryMcpLocation {
    fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("source".to_owned(), Json::String(self.source.clone()));
        map.insert("scope".to_owned(), Json::String(self.scope.clone()));
        map.insert(
            "directoryPath".to_owned(),
            Json::String(self.directory_path.clone()),
        );
        if let Some(project_path) = &self.project_path {
            map.insert("projectPath".to_owned(), Json::String(project_path.clone()));
        }
        Json::Object(map)
    }
}

struct McpPathRewrite {
    source_home_dir: String,
    source_workspace_path: Option<String>,
    target_home_dir: String,
    target_workspace_path: Option<String>,
}

struct PayloadMcpItem {
    key: String,
    name: String,
    config: Json,
    enabled: bool,
}

fn parse_payload_items(payload: &Map<String, Json>) -> SyncResult<Vec<PayloadMcpItem>> {
    let Some(Json::Array(items)) = payload.get("items") else {
        return match payload.get("items") {
            Some(other) => Err(plain_error(format!(
                "payload.items must be an array (got {})",
                crate::util::json_type_name(other)
            ))),
            None => Err(plain_error("Missing payload.items")),
        };
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(object) = item else {
            return Err(plain_error(format!(
                "payload.items must contain objects (got {})",
                crate::util::json_type_name(item)
            )));
        };
        let key = required_string_field(object, "key")?;
        let name = required_string_field(object, "name")?;
        let config = object.get("config").cloned().unwrap_or(Json::Null);
        let enabled = object
            .get("enabled")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        parsed.push(PayloadMcpItem {
            key,
            name,
            config,
            enabled,
        });
    }
    Ok(parsed)
}

fn resolve_user_mcp(home: &Path) -> SyncResult<ResolvedUserMcp> {
    let records = collect_effective_user_mcp_records(home)?;
    let mut by_key: Vec<(String, UserMcpRecord)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let uses_compat_config = records
        .first()
        .map(|r| r.source == McpSource::Agents)
        .unwrap_or(false);
    for record in records {
        let key = normalize_mcp_name_key(&record.name);
        if index.contains_key(&key) {
            continue;
        }
        index.insert(key.clone(), by_key.len());
        by_key.push((key, record));
    }
    Ok(ResolvedUserMcp {
        records: by_key,
        index,
        uses_compat_config,
    })
}

fn collect_effective_user_mcp_records(home: &Path) -> SyncResult<Vec<UserMcpRecord>> {
    let witcode_records = read_user_mcp_records_from_file(home, McpSource::Witcode)?;
    if !witcode_records.is_empty() {
        let mut records = witcode_records;
        records.sort_by(|left, right| locale_compare(&left.name, &right.name));
        return Ok(records);
    }
    let mut records = read_user_mcp_records_from_file(home, McpSource::Agents)?;
    records.sort_by(|left, right| locale_compare(&left.name, &right.name));
    Ok(records)
}

fn user_config_path(home: &Path, source: McpSource) -> PathBuf {
    match source {
        McpSource::Witcode => user_witcode_cli_config_path(home),
        McpSource::Agents => user_agents_mcp_config_path(home),
    }
}

fn read_user_mcp_records_from_file(
    home: &Path,
    source: McpSource,
) -> SyncResult<Vec<UserMcpRecord>> {
    let file_path = user_config_path(home, source);
    let Some(parsed) = read_json_object(&file_path)? else {
        return Ok(Vec::new());
    };
    let server_map = read_server_map_with_legacy_migration(&file_path, &parsed, source)?;
    let mut records = Vec::with_capacity(server_map.len());
    for (name, config) in server_map {
        let enabled = read_server_enabled(&config);
        records.push(UserMcpRecord {
            name,
            config,
            enabled,
            source,
        });
    }
    Ok(records)
}

fn read_json_object(file_path: &Path) -> SyncResult<Option<Map<String, Json>>> {
    let raw = match std::fs::read_to_string(file_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(plain_error(format!(
                "无法读取 MCP 配置文件 {}: {error}",
                file_path.display()
            )))
        }
    };
    let parsed: Json = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Err(plain_error(format!(
                "无法解析 MCP 配置文件 {}: {error}",
                file_path.display()
            )))
        }
    };
    match parsed {
        Json::Object(map) => Ok(Some(map)),
        _ => Err(plain_error(format!(
            "MCP 配置文件 {} 必须是 JSON 对象",
            file_path.display()
        ))),
    }
}

fn write_config_atomic(file_path: &Path, config: &Map<String, Json>) -> SyncResult<()> {
    let mut content = serde_json::to_string_pretty(&Json::Object(config.clone()))
        .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
    content.push('\n');
    write_bytes_atomic(file_path, content.as_bytes(), Some(SECRET_CONFIG_FILE_MODE))
        .map_err(|error| plain_error(error.to_string()))
}

fn read_server_map_from_json(parsed: &Map<String, Json>, source: McpSource) -> Map<String, Json> {
    match source {
        McpSource::Witcode => parsed
            .get("mcp")
            .and_then(Json::as_object)
            .and_then(|mcp| mcp.get("servers"))
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default(),
        McpSource::Agents => parsed
            .get("mcpServers")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default(),
    }
}

fn write_server_map_to_json(
    current: &Map<String, Json>,
    source: McpSource,
    servers: Map<String, Json>,
) -> Map<String, Json> {
    match source {
        McpSource::Agents => {
            let mut next = current.clone();
            next.insert("mcpServers".to_owned(), Json::Object(servers));
            next
        }
        McpSource::Witcode => {
            let mut mcp = current
                .get("mcp")
                .and_then(Json::as_object)
                .cloned()
                .unwrap_or_default();
            mcp.insert("servers".to_owned(), Json::Object(servers));
            let mut next = current.clone();
            next.insert("mcp".to_owned(), Json::Object(mcp));
            next
        }
    }
}

fn read_server_enabled(config: &Json) -> bool {
    match config {
        Json::Object(map) => !matches!(map.get(ENABLED_KEY), Some(Json::Bool(false))),
        _ => true,
    }
}

fn set_server_enabled(config: Json, enabled: bool) -> Json {
    let Json::Object(mut map) = config else {
        return config;
    };
    map.remove(LEGACY_ENABLE_KEY);
    map.remove(ENABLED_KEY);
    if !enabled {
        map.insert(ENABLED_KEY.to_owned(), Json::Bool(false));
    }
    Json::Object(map)
}

fn migrate_legacy_enable_flag(server_map: Map<String, Json>) -> (Map<String, Json>, bool) {
    let mut changed = false;
    let mut migrated = Map::new();
    for (name, config) in server_map {
        let Json::Object(object) = &config else {
            migrated.insert(name, config);
            continue;
        };
        if !object.contains_key(LEGACY_ENABLE_KEY) {
            migrated.insert(name, config);
            continue;
        }
        changed = true;
        let disabled = matches!(object.get(LEGACY_ENABLE_KEY), Some(Json::Bool(false)))
            || matches!(object.get(ENABLED_KEY), Some(Json::Bool(false)));
        migrated.insert(name, set_server_enabled(config, !disabled));
    }
    (migrated, changed)
}

fn read_server_map_with_legacy_migration(
    file_path: &Path,
    parsed: &Map<String, Json>,
    source: McpSource,
) -> SyncResult<Map<String, Json>> {
    let migration = migrate_legacy_enable_flag(read_server_map_from_json(parsed, source));
    if !migration.1 {
        return Ok(migration.0);
    }
    let next = write_server_map_to_json(parsed, source, migration.0.clone());
    if let Err(error) = write_config_atomic(file_path, &next) {
        tracing::warn!("历史 enable 迁移写回失败，继续使用内存结果: {error}");
    }
    Ok(migration.0)
}

fn read_witcode_server_map(config: &Map<String, Json>) -> Map<String, Json> {
    migrate_legacy_enable_flag(read_server_map_from_json(config, McpSource::Witcode)).0
}

fn write_witcode_server_map(
    config: &Map<String, Json>,
    servers: Map<String, Json>,
) -> Map<String, Json> {
    write_server_map_to_json(config, McpSource::Witcode, servers)
}

fn normalize_mcp_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn hash_mcp_config(config: &Json) -> String {
    let comparable = match config {
        Json::Object(map) => {
            let mut filtered = map.clone();
            filtered.remove(ENABLED_KEY);
            filtered.remove(LEGACY_ENABLE_KEY);
            Json::Object(filtered)
        }
        other => other.clone(),
    };
    sha256_text(&stable_stringify(&comparable))
}

fn apply_import_item(
    servers: &mut Map<String, Json>,
    item: &DataSyncImportItem,
    payload_item: Option<&PayloadMcpItem>,
    paths: &McpPathRewrite,
) -> DataSyncImportResultItem {
    let failed = |error: &str| DataSyncImportResultItem::failed(item.key.clone(), error);
    let Some(payload_item) = payload_item else {
        return failed("mcp server is missing from the sync payload");
    };
    if normalize_mcp_name_key(&payload_item.name) != item.key {
        return failed("mcp server name does not match the sync key");
    }
    let existing_name = servers
        .keys()
        .find(|name| normalize_mcp_name_key(name) == item.key)
        .cloned();
    let config =
        rewrite_filesystem_mcp_config(&payload_item.name, payload_item.config.clone(), paths);
    if item.is_create_only() {
        if existing_name.is_some() {
            return DataSyncImportResultItem::simple(item.key.clone(), "conflict");
        }
        servers.insert(
            payload_item.name.clone(),
            set_server_enabled(config, payload_item.enabled),
        );
        return DataSyncImportResultItem::simple(item.key.clone(), "created");
    }
    let Some(existing_name) = existing_name else {
        return DataSyncImportResultItem::simple(item.key.clone(), "conflict");
    };
    let existing = servers.get(&existing_name).cloned().unwrap_or(Json::Null);
    let expected = item.expected_target_hash.as_deref().unwrap_or_default();
    if expected.is_empty() || hash_mcp_config(&existing) != expected {
        return DataSyncImportResultItem::simple(item.key.clone(), "conflict");
    }
    servers.insert(
        existing_name,
        set_server_enabled(config, read_server_enabled(&existing)),
    );
    DataSyncImportResultItem::simple(item.key.clone(), "updated")
}

fn build_directory_config_path(
    home: &Path,
    source: McpSource,
    scope: McpScope,
    workspace_path: Option<&str>,
) -> SyncResult<PathBuf> {
    let base: PathBuf = match scope {
        McpScope::User => home.to_path_buf(),
        McpScope::Workspace => match workspace_path.filter(|value| !value.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => {
                return Err(plain_error(format!(
                    "Missing workspace path for {} workspace MCP config",
                    source.directory_source()
                )))
            }
        },
    };
    let segments = match scope {
        McpScope::User => source.user_config_dir_segments(),
        McpScope::Workspace => source.workspace_config_dir_segments(),
    };
    let mut path = base;
    for segment in segments {
        path.push(segment);
    }
    path.push(source.file_name());
    Ok(path)
}

fn build_directory_mcp_location(
    home: &Path,
    source: McpSource,
    scope: McpScope,
    workspace_path: Option<&str>,
) -> SyncResult<DirectoryMcpLocation> {
    let file_path = build_directory_config_path(home, source, scope, workspace_path)?;
    let directory_path = file_path.parent().map(path_to_string).unwrap_or_default();
    Ok(DirectoryMcpLocation {
        source: source.directory_source().to_owned(),
        scope: if scope == McpScope::Workspace {
            "project".to_owned()
        } else {
            "user".to_owned()
        },
        directory_path,
        project_path: workspace_path
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
    })
}

fn source_from_directory_source(source: &str) -> SyncResult<McpSource> {
    match source {
        "witcode" => Ok(McpSource::Witcode),
        "agents" => Ok(McpSource::Agents),
        other => Err(plain_error(format!(
            "Unsupported MCP settings directory source: {other}"
        ))),
    }
}

fn parse_location(object: &Map<String, Json>) -> SyncResult<DirectoryMcpLocation> {
    let source = match object.get("source") {
        Some(Json::String(text)) => text.clone(),
        Some(other) => {
            return Err(plain_error(format!(
                "Unsupported MCP settings directory source: {}",
                js_string(other)
            )))
        }
        None => {
            return Err(plain_error(
                "Unsupported MCP settings directory source: undefined",
            ))
        }
    };
    let scope = object
        .get("scope")
        .and_then(Json::as_str)
        .unwrap_or("user")
        .to_owned();
    let directory_path = object
        .get("directoryPath")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned();
    let project_path = object
        .get("projectPath")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned);
    Ok(DirectoryMcpLocation {
        source,
        scope,
        directory_path,
        project_path,
    })
}

fn read_directory_servers_from_file(
    home: &Path,
    source: McpSource,
    scope: McpScope,
    workspace_path: Option<&str>,
) -> SyncResult<Option<Vec<(String, Json)>>> {
    let file_path = build_directory_config_path(home, source, scope, workspace_path)?;
    let Some(parsed) = read_json_object(&file_path)? else {
        return Ok(None);
    };
    let server_map = read_server_map_with_legacy_migration(&file_path, &parsed, source)?;
    Ok(Some(server_map.into_iter().collect()))
}

fn read_directory_servers_from_preferred_sources(
    home: &Path,
    scope: McpScope,
    workspace_path: Option<&str>,
) -> SyncResult<Vec<Json>> {
    let witcode =
        read_directory_servers_from_file(home, McpSource::Witcode, scope, workspace_path)?;
    let (source, entries) = match witcode {
        Some(entries) if !entries.is_empty() => (McpSource::Witcode, entries),
        _ => (
            McpSource::Agents,
            read_directory_servers_from_file(home, McpSource::Agents, scope, workspace_path)?
                .unwrap_or_default(),
        ),
    };
    if entries.is_empty() {
        // Upstream still needs the descriptor's config path to build the file
        // location fields, which `read_directory_servers_from_file` already
        // validated.
        return Ok(Vec::new());
    }
    let file_path = build_directory_config_path(home, source, scope, workspace_path)?;
    let location = build_directory_mcp_location(home, source, scope, workspace_path)?;
    let location_json = location.to_json();
    let mut records = Vec::with_capacity(entries.len());
    for (name, config) in entries {
        let enabled = read_server_enabled(&config);
        let mut record = Map::new();
        record.insert(
            "source".to_owned(),
            Json::String("witcodeagentmcp".to_owned()),
        );
        record.insert("scope".to_owned(), Json::String(scope.as_str().to_owned()));
        record.insert("name".to_owned(), Json::String(name));
        record.insert("config".to_owned(), config);
        record.insert("enabled".to_owned(), Json::Bool(enabled));
        if scope == McpScope::Workspace {
            if let Some(workspace_path) = workspace_path {
                record.insert(
                    "projectPath".to_owned(),
                    Json::String(workspace_path.to_owned()),
                );
            }
        }
        record.insert("location".to_owned(), location_json.clone());
        let mut file = Map::new();
        file.insert("format".to_owned(), Json::String("json".to_owned()));
        file.insert(
            "filePath".to_owned(),
            Json::String(path_to_string(&file_path)),
        );
        record.insert("file".to_owned(), Json::Object(file));
        records.push(Json::Object(record));
    }
    Ok(records)
}

fn remove_legacy_mcp_enabled_override(
    config: &Map<String, Json>,
    location: &DirectoryMcpLocation,
    name: &str,
) -> (Map<String, Json>, bool) {
    let Some(Json::Object(mcp)) = config.get("mcp") else {
        return (config.clone(), false);
    };
    let Some(Json::Object(path_config)) = mcp.get(&location.directory_path) else {
        return (config.clone(), false);
    };
    if !path_config.contains_key(name) {
        return (config.clone(), false);
    }
    let mut next_path_config = path_config.clone();
    next_path_config.remove(name);
    let mut next_mcp = mcp.clone();
    if next_path_config.is_empty() {
        next_mcp.remove(&location.directory_path);
    } else {
        next_mcp.insert(
            location.directory_path.clone(),
            Json::Object(next_path_config),
        );
    }
    let mut next = config.clone();
    next.insert("mcp".to_owned(), Json::Object(next_mcp));
    (next, true)
}

fn cleanup_legacy_mcp_enabled_override(
    home: &Path,
    location: &DirectoryMcpLocation,
    name: &str,
) -> SyncResult<()> {
    let config_path = user_witcode_cli_config_path(home);
    let user_config = read_json_object(&config_path)?.unwrap_or_default();
    let (next, changed) = remove_legacy_mcp_enabled_override(&user_config, location, name);
    if changed {
        write_config_atomic(&config_path, &next)?;
    }
    Ok(())
}

fn write_server_enabled_to_file(
    home: &Path,
    source: McpSource,
    location: &DirectoryMcpLocation,
    name: &str,
    enabled: bool,
) -> SyncResult<()> {
    let scope = if location.scope == "project" {
        McpScope::Workspace
    } else {
        McpScope::User
    };
    let workspace_path = if scope == McpScope::Workspace {
        location.project_path.as_deref()
    } else {
        None
    };
    let file_path = build_directory_config_path(home, source, scope, workspace_path)?;
    let current = read_json_object(&file_path)?.unwrap_or_default();
    let mut server_map = read_server_map_from_json(&current, source);
    let Some(current_server) = server_map.get(name).cloned() else {
        return Ok(());
    };
    if !current_server.is_object() {
        return Ok(());
    }
    server_map.insert(name.to_owned(), set_server_enabled(current_server, enabled));
    let mut next = write_server_map_to_json(&current, source, server_map);
    let (cleaned, changed) = remove_legacy_mcp_enabled_override(&next, location, name);
    if changed {
        next = cleaned;
    }
    write_config_atomic(&file_path, &next)
}

fn write_witcode_servers_to_file(
    home: &Path,
    scope: McpScope,
    servers: Map<String, Json>,
    workspace_path: Option<&str>,
) -> SyncResult<()> {
    let file_path = build_directory_config_path(home, McpSource::Witcode, scope, workspace_path)?;
    let current = read_json_object(&file_path)?.unwrap_or_default();
    let next = write_server_map_to_json(&current, McpSource::Witcode, servers);
    write_config_atomic(&file_path, &next)
}

fn rewrite_filesystem_mcp_config(name: &str, config: Json, paths: &McpPathRewrite) -> Json {
    if !is_stdio_mcp_config(&config) || !is_filesystem_mcp_server(name, &config) {
        return config;
    }
    let Json::Object(mut object) = config else {
        return config;
    };
    let Some(Json::Array(args)) = object.get("args").cloned() else {
        return Json::Object(object);
    };
    let rewritten = args
        .into_iter()
        .map(|arg| match arg {
            Json::String(text) => Json::String(rewrite_path_arg_for_remote(&text, paths)),
            other => other,
        })
        .collect();
    object.insert("args".to_owned(), Json::Array(rewritten));
    Json::Object(object)
}

fn is_stdio_mcp_config(config: &Json) -> bool {
    let Json::Object(object) = config else {
        return false;
    };
    let config_type = object
        .get("type")
        .and_then(Json::as_str)
        .map(|value| value.trim().to_lowercase())
        .unwrap_or_default();
    if config_type.is_empty() {
        if let Some(command) = object.get("command").and_then(Json::as_str) {
            if !command.trim().is_empty() {
                return true;
            }
        }
    }
    config_type == "stdio"
}

fn is_filesystem_mcp_server(name: &str, config: &Json) -> bool {
    let normalized_name = name.trim().to_lowercase();
    if ["filesystem", "file-system", "fs"].contains(&normalized_name.as_str()) {
        return true;
    }
    let mut parts: Vec<String> = Vec::new();
    if let Json::Object(object) = config {
        if let Some(command) = object.get("command").and_then(Json::as_str) {
            parts.push(command.to_owned());
        }
        if let Some(Json::Array(args)) = object.get("args") {
            for arg in args {
                if let Json::String(text) = arg {
                    parts.push(text.clone());
                }
            }
        }
    }
    let haystack = parts.join(" ").to_lowercase();
    haystack.contains("@modelcontextprotocol/server-filesystem")
        || haystack.contains("mcp-server-filesystem")
}

fn rewrite_path_arg_for_remote(arg: &str, paths: &McpPathRewrite) -> String {
    if let Some(relative) = get_relative_path_if_within(paths.source_workspace_path.as_deref(), arg)
    {
        if paths
            .target_workspace_path
            .as_deref()
            .is_some_and(|target| !target.trim().is_empty())
        {
            return join_remote_path(
                paths.target_workspace_path.as_deref().unwrap_or_default(),
                &relative,
            );
        }
    }
    if let Some(relative) = get_relative_path_if_within(Some(paths.source_home_dir.as_str()), arg) {
        return join_remote_path(&paths.target_home_dir, &relative);
    }
    arg.to_owned()
}

fn normalize_comparable_path(raw_path: &str) -> Option<(String, bool)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let is_windows_path = (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || trimmed.starts_with("\\\\");
    let is_posix_path = trimmed.starts_with('/');
    if !is_windows_path && !is_posix_path {
        return None;
    }
    let mut value = trimmed.replace('\\', "/");
    while value.ends_with('/') {
        value.pop();
    }
    if value.is_empty() {
        value = "/".to_owned();
    }
    Some((value, is_windows_path))
}

fn get_relative_path_if_within(base_path: Option<&str>, candidate_path: &str) -> Option<String> {
    let base_path = base_path.filter(|value| !value.trim().is_empty())?;
    let (base_value, case_insensitive) = normalize_comparable_path(base_path)?;
    let (candidate_value, _) = normalize_comparable_path(candidate_path)?;
    let base_cmp = if case_insensitive {
        base_value.to_lowercase()
    } else {
        base_value
    };
    let candidate_cmp = if case_insensitive {
        candidate_value.to_lowercase()
    } else {
        candidate_value.clone()
    };
    if candidate_cmp == base_cmp {
        return Some(String::new());
    }
    let prefix = if base_cmp.ends_with('/') {
        base_cmp
    } else {
        format!("{base_cmp}/")
    };
    if candidate_cmp.starts_with(&prefix) {
        return Some(candidate_value[prefix.len()..].to_owned());
    }
    None
}

fn join_remote_path(remote_base_path: &str, relative_path: &str) -> String {
    if relative_path.is_empty() {
        return remote_base_path.to_owned();
    }
    let segments: Vec<String> = relative_path
        .split(['\\', '/'])
        .filter(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let normalized_base = remote_base_path.trim();
    let bytes = normalized_base.as_bytes();
    let is_windows = (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || normalized_base.starts_with("\\\\");
    if normalized_base.starts_with('/') {
        return posix_join(&normalized_base.replace('\\', "/"), &segments);
    }
    if is_windows {
        return win32_join(normalized_base, &segments);
    }
    posix_join(&normalized_base.replace('\\', "/"), &segments)
}
