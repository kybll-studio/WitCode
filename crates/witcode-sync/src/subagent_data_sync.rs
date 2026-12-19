//! Subagents category for `user-config-sync` (upstream `data-sync/subagentDataSync.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Number, Value as Json};
use witcode_assets::{
    create_agent_state_id, normalize_model_selection, parse_subagent_markdown, ModelSelection,
    ParseSubagentMarkdownInput,
};
use witcode_rpc::Value;
use witcode_storage::paths::DATA_ROOT_DIR_NAME;

use crate::contract::{import_results_value, DataSyncImportItem, DataSyncImportResultItem};
use crate::error::{plain_error, SyncResult};
use crate::layout::{required_string_field, user_witcode_cli_config_path};
use crate::util::{
    file_mode_bits, is_absolute_any, js_string_cmp, json_to_bytes, json_to_value, locale_compare,
    lstat_exists, path_to_string, read_json_object_for_update, remove_file_if_exists, resolve_path,
    sha256_hex, sha256_text, stable_stringify, update_json_object_file_result, write_bytes_atomic,
};

const BUILT_IN_AGENT_NAMES: [&str; 2] = ["general-purpose", "Explore"];
const BUILT_IN_MODEL_DEFAULTS_REVISION: u32 = 1;

fn read_cli_config_lossy(home: &Path) -> Map<String, Json> {
    let Ok(raw) = std::fs::read_to_string(user_witcode_cli_config_path(home)) else {
        return Map::new();
    };
    match serde_json::from_str::<Json>(&raw) {
        Ok(Json::Object(map)) => map,
        _ => Map::new(),
    }
}

fn resolve_config_path(value: &str, home: &Path) -> PathBuf {
    let expanded = if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
    };
    let expanded_string = path_to_string(&expanded);
    if is_absolute_any(&expanded_string) {
        expanded
    } else {
        resolve_path(&expanded)
    }
}

fn resolve_witcode_storage_root(home: &Path) -> PathBuf {
    let config = read_cli_config_lossy(home);
    let storage = config.get("storage").and_then(Json::as_object);
    let default_storage_dir = format!("~/{DATA_ROOT_DIR_NAME}");
    let storage_dir = storage
        .and_then(|storage| storage.get("dir"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_storage_dir.as_str());
    resolve_config_path(storage_dir, home)
}

fn resolve_user_subagent_root(home: &Path) -> PathBuf {
    resolve_witcode_storage_root(home).join("agents")
}

fn resolve_subagent_state_file(home: &Path) -> PathBuf {
    resolve_witcode_storage_root(home)
        .join("v2")
        .join("agents-state.json")
}

fn to_subagent_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn to_user_agent_state_id(key: &str) -> String {
    create_agent_state_id(key, "user", "user")
}

fn to_built_in_override_key(name: &str) -> String {
    create_agent_state_id(name, "built-in", "built-in")
}

fn built_in_override_keys() -> HashSet<String> {
    BUILT_IN_AGENT_NAMES
        .iter()
        .map(|name| to_built_in_override_key(name))
        .collect()
}

fn parse_built_in_model_inherit_parent(value: Option<&Json>) -> Vec<String> {
    let Some(Json::Array(items)) = value else {
        return Vec::new();
    };
    let names: HashSet<&str> = items.iter().filter_map(Json::as_str).collect();
    BUILT_IN_AGENT_NAMES
        .iter()
        .filter(|name| names.contains(**name))
        .map(|name| (*name).to_owned())
        .collect()
}

fn normalize_selection_override(value: Option<&Json>) -> Option<ModelSelection> {
    normalize_model_selection(value).ok().flatten()
}

#[derive(Clone)]
struct ResolvedBuiltInOverride {
    key: String,
    name: String,
    model_selection: Option<ModelSelection>,
    hash: String,
}

fn resolve_built_in_overrides(
    structured: Option<&Json>,
    inherit_parent: &[String],
) -> Vec<ResolvedBuiltInOverride> {
    let structured_object = structured.and_then(Json::as_object);
    let mut resolved = Vec::new();
    for name in BUILT_IN_AGENT_NAMES {
        let selection =
            normalize_selection_override(structured_object.and_then(|object| object.get(name)));
        let key = to_built_in_override_key(name);
        if let Some(selection) = selection {
            let selection_json = serde_json::to_value(&selection).unwrap_or(Json::Null);
            resolved.push(ResolvedBuiltInOverride {
                key,
                name: name.to_owned(),
                model_selection: Some(selection),
                hash: sha256_text(&stable_stringify(&selection_json)),
            });
        } else if inherit_parent.iter().any(|entry| entry == name) {
            let hash = sha256_text(&stable_stringify(&serde_json::json!({
                "inheritParentModel": true
            })));
            resolved.push(ResolvedBuiltInOverride {
                key,
                name: name.to_owned(),
                model_selection: None,
                hash,
            });
        }
    }
    resolved
}

#[derive(Clone)]
struct ResolvedUserSubagent {
    key: String,
    name: String,
    description: String,
    file_path: String,
    dependencies: Option<Json>,
    content: Vec<u8>,
}

struct SubagentIndex {
    list: Vec<ResolvedUserSubagent>,
    index: HashMap<String, usize>,
}

impl SubagentIndex {
    fn get(&self, key: &str) -> Option<&ResolvedUserSubagent> {
        self.index
            .get(key)
            .and_then(|position| self.list.get(*position))
    }
}

fn resolve_dependencies(agent: &witcode_assets::AgentSummary) -> Option<Json> {
    let mcp_servers: Vec<String> = agent
        .mcp_servers
        .as_ref()
        .map(|servers| {
            servers
                .iter()
                .filter_map(|spec| spec.as_str())
                .map(str::trim)
                .filter(|spec| !spec.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let skills = agent.skills.clone().unwrap_or_default();
    if mcp_servers.is_empty() && skills.is_empty() {
        return None;
    }
    let mut map = Map::new();
    if !mcp_servers.is_empty() {
        map.insert(
            "mcpServers".to_owned(),
            Json::Array(mcp_servers.into_iter().map(Json::String).collect()),
        );
    }
    if !skills.is_empty() {
        map.insert(
            "skills".to_owned(),
            Json::Array(skills.into_iter().map(Json::String).collect()),
        );
    }
    Some(Json::Object(map))
}

fn collect_agent_markdown_paths(root_path: &Path) -> SyncResult<Vec<PathBuf>> {
    if !crate::util::exists_sync(root_path) {
        return Ok(Vec::new());
    }
    let Ok(root_stat) = std::fs::symlink_metadata(root_path) else {
        return Ok(Vec::new());
    };
    if !root_stat.is_dir() {
        return Ok(Vec::new());
    }
    let reader = std::fs::read_dir(root_path).map_err(|error| plain_error(error.to_string()))?;
    let mut result = Vec::new();
    for entry in reader {
        let entry = entry.map_err(|error| plain_error(error.to_string()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry
            .file_type()
            .map_err(|error| plain_error(error.to_string()))?;
        if file_type.is_dir() {
            continue;
        }
        let lower = name.to_lowercase();
        if file_type.is_file() && (lower.ends_with(".md") || lower.ends_with(".markdown")) {
            result.push(entry.path());
        }
    }
    result.sort_by(|left, right| locale_compare(&path_to_string(left), &path_to_string(right)));
    Ok(result)
}

fn resolve_user_subagents(home: &Path) -> SyncResult<(PathBuf, SubagentIndex)> {
    let root = resolve_user_subagent_root(home);
    let mut list: Vec<ResolvedUserSubagent> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for file_path in collect_agent_markdown_paths(&root)? {
        let content = std::fs::read(&file_path).map_err(|error| plain_error(error.to_string()))?;
        let content_text = String::from_utf8_lossy(&content).into_owned();
        let file_path_string = path_to_string(&file_path);
        let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
            content: &content_text,
            path: &file_path_string,
            scope: "user",
        });
        let Some(agent) = parsed.agent else {
            continue;
        };
        let key = to_subagent_key(&agent.name);
        if index.contains_key(&key) {
            continue;
        }
        let model = agent
            .model_selection
            .as_ref()
            .map(|selection| selection.model_id.clone());
        let description = match model {
            Some(model_id) if !model_id.is_empty() => {
                format!("{model_id} · {}", agent.description)
            }
            _ => agent.description.clone(),
        };
        let dependencies = resolve_dependencies(&agent);
        let position = list.len();
        index.insert(key.clone(), position);
        list.push(ResolvedUserSubagent {
            key,
            name: agent.name.clone(),
            description,
            file_path: file_path_string,
            dependencies,
            content,
        });
    }
    Ok((root, SubagentIndex { list, index }))
}

struct SubagentState {
    disabled: HashSet<String>,
    built_in_overrides: Vec<ResolvedBuiltInOverride>,
}

impl SubagentState {
    fn built_in_override(&self, key: &str) -> Option<&ResolvedBuiltInOverride> {
        self.built_in_overrides
            .iter()
            .find(|entry| entry.key == key)
    }
}

fn read_subagent_state(home: &Path) -> SubagentState {
    let empty = SubagentState {
        disabled: HashSet::new(),
        built_in_overrides: Vec::new(),
    };
    let state_file = resolve_subagent_state_file(home);
    let Ok(raw) = std::fs::read_to_string(state_file) else {
        return empty;
    };
    let Ok(Json::Object(parsed)) = serde_json::from_str::<Json>(&raw) else {
        return empty;
    };
    let disabled: HashSet<String> = parsed
        .get("disabledAgentIds")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    // Approximation of migrateSubagentStateFile: a state file missing the
    // revision marker has its built-in overrides reset once.
    let stored_revision = parsed
        .get("builtInModelDefaultsRevision")
        .and_then(Json::as_f64)
        .unwrap_or(0.0);
    let revision_applied = stored_revision >= BUILT_IN_MODEL_DEFAULTS_REVISION as f64;
    let selection_overrides = if revision_applied {
        parsed.get("builtInModelSelectionOverrides").cloned()
    } else {
        None
    };
    let inherit_parent =
        parse_built_in_model_inherit_parent(parsed.get("builtInModelInheritParent"));
    let built_in_overrides =
        resolve_built_in_overrides(selection_overrides.as_ref(), &inherit_parent);
    SubagentState {
        disabled,
        built_in_overrides,
    }
}

fn model_override_summary(override_entry: &ResolvedBuiltInOverride) -> Json {
    let mut summary = Map::new();
    match &override_entry.model_selection {
        None => {
            summary.insert("modelId".to_owned(), Json::String(String::new()));
            summary.insert("inheritParentModel".to_owned(), Json::Bool(true));
        }
        Some(selection) => {
            summary.insert(
                "modelId".to_owned(),
                Json::String(selection.model_id.clone()),
            );
            if let Some(level) = selection.reasoning_level() {
                if !level.is_empty() {
                    summary.insert("reasoningLevel".to_owned(), Json::String(level.to_owned()));
                }
            }
        }
    }
    Json::Object(summary)
}

pub(crate) fn list_sync_items(home: &Path) -> SyncResult<Value> {
    let (_root, agents) = resolve_user_subagents(home)?;
    let state = read_subagent_state(home);
    let mut items: Vec<Json> = Vec::new();
    for agent in &agents.list {
        let mut map = Map::new();
        map.insert("key".to_owned(), Json::String(agent.key.clone()));
        map.insert("name".to_owned(), Json::String(agent.name.clone()));
        map.insert(
            "description".to_owned(),
            Json::String(agent.description.clone()),
        );
        let mut signature = Map::new();
        signature.insert("fileCount".to_owned(), Json::Number(Number::from(1)));
        signature.insert(
            "totalBytes".to_owned(),
            Json::Number(Number::from(agent.content.len())),
        );
        map.insert("signature".to_owned(), Json::Object(signature));
        map.insert(
            "contentHash".to_owned(),
            Json::String(sha256_hex(&agent.content)),
        );
        map.insert(
            "enabled".to_owned(),
            Json::Bool(!state.disabled.contains(&to_user_agent_state_id(&agent.key))),
        );
        if let Some(dependencies) = &agent.dependencies {
            map.insert("dependencies".to_owned(), dependencies.clone());
        }
        items.push(Json::Object(map));
    }
    for override_entry in &state.built_in_overrides {
        let mut map = Map::new();
        map.insert("key".to_owned(), Json::String(override_entry.key.clone()));
        map.insert("name".to_owned(), Json::String(override_entry.name.clone()));
        map.insert(
            "contentHash".to_owned(),
            Json::String(override_entry.hash.clone()),
        );
        map.insert("enabled".to_owned(), Json::Bool(true));
        map.insert(
            "builtInModelOverride".to_owned(),
            model_override_summary(override_entry),
        );
        items.push(Json::Object(map));
    }
    let mut result = Map::new();
    result.insert("items".to_owned(), Json::Array(items));
    result.insert("homeDir".to_owned(), Json::String(path_to_string(home)));
    Ok(json_to_value(Json::Object(result)))
}

pub(crate) fn get_sync_content_hashes(home: &Path, keys: &[String]) -> SyncResult<Value> {
    let (_root, agents) = resolve_user_subagents(home)?;
    let state = read_subagent_state(home);
    let mut hashes = Map::new();
    for key in keys {
        let hash = agents
            .get(key)
            .map(|agent| sha256_hex(&agent.content))
            .or_else(|| state.built_in_override(key).map(|entry| entry.hash.clone()));
        if let Some(hash) = hash {
            hashes.insert(key.clone(), Json::String(hash));
        }
    }
    let mut result = Map::new();
    result.insert("hashes".to_owned(), Json::Object(hashes));
    Ok(json_to_value(Json::Object(result)))
}

pub(crate) fn check_sync_write_access(home: &Path) -> SyncResult<Value> {
    let root = resolve_user_subagent_root(home);
    let state_file = resolve_subagent_state_file(home);
    let state_dir = state_file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_file.clone());
    let result =
        crate::write_access::check_remote_sync_directories_write_access(&[root, state_dir]);
    crate::util::to_wire(&result)
}

pub(crate) fn export_sync_items(home: &Path, keys: &[String]) -> SyncResult<Value> {
    let (_root, agents) = resolve_user_subagents(home)?;
    let state = read_subagent_state(home);
    let built_in_keys = built_in_override_keys();
    let mut built_in_overrides: Vec<Value> = Vec::new();
    let mut items: Vec<Value> = Vec::new();
    for key in keys {
        if built_in_keys.contains(key) {
            let Some(override_entry) = state.built_in_override(key) else {
                return Err(plain_error(format!("subagent sync item not found: {key}")));
            };
            let mut entry = Map::new();
            entry.insert("key".to_owned(), Json::String(key.clone()));
            entry.insert("name".to_owned(), Json::String(override_entry.name.clone()));
            match &override_entry.model_selection {
                Some(selection) => {
                    entry.insert(
                        "modelSelection".to_owned(),
                        serde_json::to_value(selection)
                            .map_err(|error| plain_error(error.to_string()))?,
                    );
                }
                None => {
                    entry.insert("inheritParentModel".to_owned(), Json::Bool(true));
                }
            }
            built_in_overrides.push(json_to_value(Json::Object(entry)));
        } else {
            let Some(agent) = agents.get(key) else {
                return Err(plain_error(format!("subagent sync item not found: {key}")));
            };
            let file_name = Path::new(&agent.file_path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| agent.file_path.clone());
            items.push(Value::Object(vec![
                ("key".to_owned(), Value::String(agent.key.clone())),
                ("name".to_owned(), Value::String(agent.name.clone())),
                ("fileName".to_owned(), Value::String(file_name)),
                ("content".to_owned(), Value::Buffer(agent.content.clone())),
                (
                    "enabled".to_owned(),
                    Value::Bool(!state.disabled.contains(&to_user_agent_state_id(key))),
                ),
            ]));
        }
    }
    Ok(Value::Object(vec![
        (
            "sourceHomeDir".to_owned(),
            Value::String(path_to_string(home)),
        ),
        (
            "builtInModelOverrides".to_owned(),
            Value::Array(built_in_overrides),
        ),
        ("items".to_owned(), Value::Array(items)),
    ]))
}

#[derive(Clone)]
struct PayloadSubagentItem {
    key: String,
    file_name: String,
    content: Vec<u8>,
    enabled: bool,
}

#[derive(Clone)]
struct PayloadBuiltInOverride {
    key: String,
    name: Option<String>,
    model_selection: Option<Json>,
    inherit_parent_model: bool,
}

fn parse_payload(
    payload: &Map<String, Json>,
) -> SyncResult<(Vec<PayloadSubagentItem>, Vec<PayloadBuiltInOverride>)> {
    let Some(Json::Array(items)) = payload.get("items") else {
        return match payload.get("items") {
            Some(other) => Err(plain_error(format!(
                "payload.items must be an array (got {})",
                crate::util::json_type_name(other)
            ))),
            None => Err(plain_error("Missing payload.items")),
        };
    };
    let mut parsed_items = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(object) = item else {
            return Err(plain_error(format!(
                "payload.items must contain objects (got {})",
                crate::util::json_type_name(item)
            )));
        };
        let key = required_string_field(object, "key")?;
        let file_name = required_string_field(object, "fileName")?;
        let content = match object.get("content") {
            Some(value) => json_to_bytes(value)?,
            None => return Err(plain_error("Missing payload item content")),
        };
        let enabled = !matches!(object.get("enabled"), Some(Json::Bool(false)));
        parsed_items.push(PayloadSubagentItem {
            key,
            file_name,
            content,
            enabled,
        });
    }
    let mut parsed_overrides = Vec::new();
    match payload.get("builtInModelOverrides") {
        None | Some(Json::Null) => {}
        Some(Json::Array(overrides)) => {
            for item in overrides {
                let Json::Object(object) = item else {
                    continue;
                };
                let Some(Json::String(key)) = object.get("key") else {
                    continue;
                };
                let name = object
                    .get("name")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned);
                let model_selection = object.get("modelSelection").cloned();
                let inherit_parent_model =
                    matches!(object.get("inheritParentModel"), Some(Json::Bool(true)));
                parsed_overrides.push(PayloadBuiltInOverride {
                    key: key.clone(),
                    name,
                    model_selection,
                    inherit_parent_model,
                });
            }
        }
        Some(other) => {
            return Err(plain_error(format!(
                "payload.builtInModelOverrides must be an array (got {})",
                crate::util::json_type_name(other)
            )))
        }
    }
    Ok((parsed_items, parsed_overrides))
}

struct ImportResultWithPath {
    item: DataSyncImportResultItem,
    created_path: Option<String>,
}

fn is_valid_agent_file_name(file_name: &str) -> bool {
    let lower = file_name.to_lowercase();
    let extension_len = if lower.ends_with(".markdown") {
        9
    } else if lower.ends_with(".md") {
        3
    } else {
        return false;
    };
    let prefix = &file_name[..file_name.len() - extension_len];
    if prefix.is_empty() {
        return false;
    }
    !prefix.contains('/') && !prefix.contains('\\')
}

fn import_one(
    item: &DataSyncImportItem,
    payload_item: Option<&PayloadSubagentItem>,
    root: &Path,
    agents: &SubagentIndex,
) -> ImportResultWithPath {
    let failed = |error: String| ImportResultWithPath {
        item: DataSyncImportResultItem::failed(item.key.clone(), error),
        created_path: None,
    };
    let Some(payload_item) = payload_item else {
        return failed("subagent is missing from the sync payload".to_owned());
    };
    if !is_valid_agent_file_name(&payload_item.file_name) {
        return failed(format!(
            "invalid subagent file name: {}",
            payload_item.file_name
        ));
    }
    let content_text = String::from_utf8_lossy(&payload_item.content);
    let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
        content: &content_text,
        path: &payload_item.file_name,
        scope: "user",
    });
    let Some(agent) = parsed.agent else {
        return failed("subagent name does not match the sync key".to_owned());
    };
    if to_subagent_key(&agent.name) != item.key {
        return failed("subagent name does not match the sync key".to_owned());
    }
    let existing = agents.get(&item.key);
    if item.is_create_only() {
        if existing.is_some() {
            return ImportResultWithPath {
                item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
                created_path: None,
            };
        }
        let target_path = root.join(&payload_item.file_name);
        if lstat_exists(&target_path) {
            return failed(format!(
                "target path already exists: {}",
                target_path.display()
            ));
        }
        let attempt = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(root)?;
            write_bytes_atomic(&target_path, &payload_item.content, None)
        })();
        return match attempt {
            Ok(()) => ImportResultWithPath {
                item: DataSyncImportResultItem::simple(item.key.clone(), "created"),
                created_path: Some(path_to_string(&target_path)),
            },
            Err(error) => failed(error.to_string()),
        };
    }
    let Some(existing) = existing else {
        return ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
            created_path: None,
        };
    };
    let expected = item.expected_target_hash.as_deref().unwrap_or_default();
    if expected.is_empty() || sha256_hex(&existing.content) != expected {
        return ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
            created_path: None,
        };
    }
    let mode = std::fs::symlink_metadata(&existing.file_path)
        .ok()
        .and_then(|metadata| file_mode_bits(&metadata));
    match write_bytes_atomic(Path::new(&existing.file_path), &payload_item.content, mode) {
        Ok(()) => ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "updated"),
            created_path: None,
        },
        Err(error) => failed(error.to_string()),
    }
}

fn apply_created_enabled_state(
    results: &mut [ImportResultWithPath],
    payload_by_key: &HashMap<String, PayloadSubagentItem>,
    home: &Path,
) {
    let current_disabled = read_subagent_state(home).disabled;
    let mut entries: Vec<(usize, String, bool)> = Vec::new();
    for (index, result) in results.iter().enumerate() {
        if result.item.status != "created" {
            continue;
        }
        let Some(created_path) = &result.created_path else {
            continue;
        };
        let _ = created_path;
        let id = to_user_agent_state_id(&result.item.key);
        let disabled = payload_by_key
            .get(&result.item.key)
            .map(|payload_item| !payload_item.enabled)
            .unwrap_or(false);
        if disabled == current_disabled.contains(&id) {
            continue;
        }
        entries.push((index, id, disabled));
    }
    if entries.is_empty() {
        return;
    }
    let state_file = resolve_subagent_state_file(home);
    let outcome = update_json_object_file_result(&state_file, |state| {
        let mut disabled: HashSet<String> = state
            .get("disabledAgentIds")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        for (_, id, should_disable) in &entries {
            if *should_disable {
                disabled.insert(id.clone());
            } else {
                disabled.remove(id);
            }
        }
        let mut sorted: Vec<String> = disabled.into_iter().collect();
        sorted.sort_by(|left, right| js_string_cmp(left, right));
        let mut next = state.clone();
        next.insert(
            "disabledAgentIds".to_owned(),
            Json::Array(sorted.into_iter().map(Json::String).collect()),
        );
        Ok(next)
    });
    if let Err(error) = outcome {
        let message = error.to_string();
        for (index, _, _) in &entries {
            if let Some(created_path) = &results[*index].created_path {
                let _ = remove_file_if_exists(Path::new(created_path));
            }
            results[*index].item.status = "failed";
            results[*index].item.error = Some(message.clone());
        }
    }
}

struct BuiltInOverrideCandidate {
    item: DataSyncImportItem,
    name: String,
    selection: Option<ModelSelection>,
}

struct OverridePlanResult {
    results: Vec<DataSyncImportResultItem>,
    next: Map<String, Json>,
    changed: bool,
}

fn plan_built_in_override_import(
    state: &Map<String, Json>,
    candidates: &[BuiltInOverrideCandidate],
) -> SyncResult<OverridePlanResult> {
    let inherit_parent =
        parse_built_in_model_inherit_parent(state.get("builtInModelInheritParent"));
    let current_overrides =
        resolve_built_in_overrides(state.get("builtInModelSelectionOverrides"), &inherit_parent);
    let mut current_map: HashMap<String, ResolvedBuiltInOverride> = HashMap::new();
    for entry in current_overrides {
        current_map.insert(entry.key.clone(), entry);
    }
    let mut overrides: Map<String, Json> = state
        .get("builtInModelSelectionOverrides")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    let mut inherit: HashSet<String> = inherit_parent.into_iter().collect();
    let mut results = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let existing = current_map.get(&candidate.item.key);
        let conflict = if candidate.item.is_create_only() {
            existing.is_some()
        } else {
            let expected = candidate
                .item
                .expected_target_hash
                .as_deref()
                .unwrap_or_default();
            match existing {
                None => true,
                Some(_) if expected.is_empty() => true,
                Some(existing) => existing.hash != expected,
            }
        };
        if conflict {
            results.push(DataSyncImportResultItem::simple(
                candidate.item.key.clone(),
                "conflict",
            ));
            continue;
        }
        match &candidate.selection {
            Some(selection) => {
                let selection_json = serde_json::to_value(selection)
                    .map_err(|error| plain_error(error.to_string()))?;
                overrides.insert(candidate.name.clone(), selection_json);
                inherit.remove(&candidate.name);
            }
            None => {
                overrides.remove(&candidate.name);
                inherit.insert(candidate.name.clone());
            }
        }
        let status = if candidate.item.is_create_only() {
            "created"
        } else {
            "updated"
        };
        results.push(DataSyncImportResultItem::simple(
            candidate.item.key.clone(),
            status,
        ));
    }
    let ordered_inherit: Vec<Json> = BUILT_IN_AGENT_NAMES
        .iter()
        .filter(|name| inherit.contains(**name))
        .map(|name| Json::String((*name).to_owned()))
        .collect();
    let mut next = state.clone();
    next.insert(
        "builtInModelDefaultsRevision".to_owned(),
        Json::Number(Number::from(BUILT_IN_MODEL_DEFAULTS_REVISION)),
    );
    next.insert(
        "builtInModelSelectionOverrides".to_owned(),
        Json::Object(overrides),
    );
    next.insert(
        "builtInModelInheritParent".to_owned(),
        Json::Array(ordered_inherit),
    );
    let changed = results.iter().any(|result| result.status != "conflict");
    Ok(OverridePlanResult {
        results,
        next,
        changed,
    })
}

fn import_built_in_model_overrides(
    items: &[DataSyncImportItem],
    payload_overrides: &HashMap<String, PayloadBuiltInOverride>,
    home: &Path,
) -> SyncResult<Vec<DataSyncImportResultItem>> {
    let built_in_keys = built_in_override_keys();
    let builtin_items: Vec<&DataSyncImportItem> = items
        .iter()
        .filter(|item| built_in_keys.contains(&item.key))
        .collect();
    if builtin_items.is_empty() {
        return Ok(Vec::new());
    }
    let mut results: HashMap<String, DataSyncImportResultItem> = HashMap::new();
    let invalid_message =
        "built-in subagent model override is missing or invalid in the sync payload";
    let mut candidates: Vec<BuiltInOverrideCandidate> = Vec::new();
    for item in &builtin_items {
        let Some(payload_item) = payload_overrides.get(&item.key) else {
            results.insert(
                item.key.clone(),
                DataSyncImportResultItem::failed(item.key.clone(), invalid_message),
            );
            continue;
        };
        let selection = normalize_selection_override(payload_item.model_selection.as_ref());
        let name = payload_item.name.clone();
        let valid_name = name
            .as_deref()
            .is_some_and(|name| BUILT_IN_AGENT_NAMES.contains(&name));
        let key_matches = name
            .as_deref()
            .is_some_and(|name| to_built_in_override_key(name) == item.key);
        if (selection.is_none() && !payload_item.inherit_parent_model)
            || !valid_name
            || !key_matches
        {
            results.insert(
                item.key.clone(),
                DataSyncImportResultItem::failed(item.key.clone(), invalid_message),
            );
            continue;
        }
        candidates.push(BuiltInOverrideCandidate {
            item: (*item).clone(),
            name: name.unwrap_or_default(),
            selection,
        });
    }
    if !candidates.is_empty() {
        let state_file = resolve_subagent_state_file(home);
        let outcome = (|| -> SyncResult<Vec<DataSyncImportResultItem>> {
            let current = read_json_object_for_update(&state_file)?;
            let preview = plan_built_in_override_import(&current, &candidates)?;
            if !preview.changed {
                return Ok(preview.results);
            }
            let mut planned_results = preview.results;
            update_json_object_file_result(&state_file, |state| {
                let planned = plan_built_in_override_import(&state, &candidates)?;
                planned_results = planned.results;
                Ok(planned.next)
            })?;
            Ok(planned_results)
        })();
        match outcome {
            Ok(planned_results) => {
                for result in planned_results {
                    results.insert(result.key.clone(), result);
                }
            }
            Err(error) => {
                let message = error.to_string();
                for candidate in &candidates {
                    results.insert(
                        candidate.item.key.clone(),
                        DataSyncImportResultItem::failed(
                            candidate.item.key.clone(),
                            message.clone(),
                        ),
                    );
                }
            }
        }
    }
    Ok(builtin_items
        .iter()
        .map(|item| {
            results.get(&item.key).cloned().unwrap_or_else(|| {
                DataSyncImportResultItem::failed(item.key.clone(), invalid_message)
            })
        })
        .collect())
}

pub(crate) fn import_sync_items(
    home: &Path,
    payload: &Map<String, Json>,
    items: &[DataSyncImportItem],
) -> SyncResult<Value> {
    let (root, agents) = resolve_user_subagents(home)?;
    let (payload_items, payload_overrides) = parse_payload(payload)?;
    let payload_by_key: HashMap<String, PayloadSubagentItem> = payload_items
        .into_iter()
        .map(|item| (item.key.clone(), item))
        .collect();
    let payload_overrides_by_key: HashMap<String, PayloadBuiltInOverride> = payload_overrides
        .into_iter()
        .map(|item| (item.key.clone(), item))
        .collect();
    let built_in_keys = built_in_override_keys();
    let mut non_builtin_results: Vec<ImportResultWithPath> = Vec::new();
    for item in items {
        if built_in_keys.contains(&item.key) {
            continue;
        }
        non_builtin_results.push(import_one(
            item,
            payload_by_key.get(&item.key),
            &root,
            &agents,
        ));
    }
    apply_created_enabled_state(&mut non_builtin_results, &payload_by_key, home);
    let override_results = import_built_in_model_overrides(items, &payload_overrides_by_key, home)?;
    let final_results: Vec<DataSyncImportResultItem> = non_builtin_results
        .into_iter()
        .map(|result| result.item)
        .chain(override_results)
        .collect();
    Ok(import_results_value(&final_results))
}
