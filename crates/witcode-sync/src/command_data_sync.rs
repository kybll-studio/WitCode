//! Commands category for `user-config-sync` (upstream `data-sync/commandDataSync.ts`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Number, Value as Json};
use witcode_assets::parse_command_file;
use witcode_rpc::Value;

use crate::contract::{import_results_value, DataSyncImportItem, DataSyncImportResultItem};
use crate::error::{plain_error, SyncResult};
use crate::layout::{
    required_string_field, user_agents_command_root, user_witcode_cli_config_path,
    user_witcode_command_root,
};
use crate::util::{
    file_mode_bits, js_string_cmp, json_to_bytes, json_to_value, lstat_exists, path_to_string,
    relative_path_string, remove_file_if_exists, sha256_hex, to_wire,
    update_json_object_file_result, write_bytes_atomic,
};
use crate::write_access::check_remote_sync_directories_write_access;

struct ResolvedUserCommand {
    key: String,
    name: String,
    description: Option<String>,
    relative_path: String,
    file_path: String,
    source: &'static str,
    is_symlink: bool,
    content: Vec<u8>,
}

struct CommandsIndex {
    list: Vec<ResolvedUserCommand>,
    index: HashMap<String, usize>,
}

impl CommandsIndex {
    fn get(&self, key: &str) -> Option<&ResolvedUserCommand> {
        self.index
            .get(key)
            .and_then(|position| self.list.get(*position))
    }
}

struct CommandFile {
    path: PathBuf,
    is_symlink: bool,
}

fn ends_with_md(name: &str) -> bool {
    name.len() >= 3 && name[name.len() - 3..].eq_ignore_ascii_case(".md")
}

fn strip_md_suffix(value: &str) -> &str {
    if ends_with_md(value) {
        &value[..value.len() - 3]
    } else {
        value
    }
}

fn to_command_key(relative_path: &str) -> String {
    format!("/{}", strip_md_suffix(relative_path)).to_lowercase()
}

fn collect_command_files(dir: &Path) -> Vec<CommandFile> {
    let Ok(reader) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    for entry in reader {
        let Ok(entry) = entry else {
            continue;
        };
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort_by(|left, right| js_string_cmp(left, right));
    let mut files = Vec::new();
    for name in names {
        if name.starts_with('.') {
            continue;
        }
        let path = dir.join(&name);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            files.extend(collect_command_files(&path));
        } else if ends_with_md(&name) {
            files.push(CommandFile {
                path,
                is_symlink: metadata.file_type().is_symlink(),
            });
        }
    }
    files
}

fn resolve_user_commands(home: &Path) -> CommandsIndex {
    let mut list: Vec<ResolvedUserCommand> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for source in ["witcode", "agents"] {
        let root = if source == "witcode" {
            user_witcode_command_root(home)
        } else {
            user_agents_command_root(home)
        };
        for file in collect_command_files(&root) {
            let relative = relative_path_string(&root, &file.path);
            let key = to_command_key(&relative);
            if index.contains_key(&key) {
                continue;
            }
            let Ok(content) = std::fs::read(&file.path) else {
                continue;
            };
            let content_text = String::from_utf8_lossy(&content);
            let file_path_string = path_to_string(&file.path);
            let Some(parsed) = parse_command_file(&content_text, &file_path_string) else {
                continue;
            };
            let name = format!("/{}", strip_md_suffix(&relative));
            let description = parsed.description.filter(|value| !value.is_empty());
            let position = list.len();
            index.insert(key.clone(), position);
            list.push(ResolvedUserCommand {
                key,
                name,
                description,
                relative_path: relative,
                file_path: file_path_string,
                source: if source == "witcode" {
                    "witcode"
                } else {
                    "agents"
                },
                is_symlink: file.is_symlink,
                content,
            });
        }
    }
    CommandsIndex { list, index }
}

fn read_command_enabled_overrides(home: &Path) -> HashMap<String, bool> {
    let mut overrides = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(user_witcode_cli_config_path(home)) else {
        return overrides;
    };
    let Ok(Json::Object(config)) = serde_json::from_str::<Json>(&raw) else {
        return overrides;
    };
    let Some(Json::Object(command_config)) = config.get("command") else {
        return overrides;
    };
    for (file_path, entry) in command_config {
        if let Json::Object(entry) = entry {
            if let Some(Json::Bool(flag)) = entry.get("enable") {
                overrides.insert(file_path.clone(), *flag);
            }
        }
    }
    overrides
}

pub(crate) fn list_sync_items(home: &Path) -> SyncResult<Value> {
    let commands = resolve_user_commands(home);
    let overrides = read_command_enabled_overrides(home);
    let mut items = Vec::with_capacity(commands.list.len());
    for command in &commands.list {
        let mut map = Map::new();
        map.insert("key".to_owned(), Json::String(command.key.clone()));
        map.insert("name".to_owned(), Json::String(command.name.clone()));
        if let Some(description) = &command.description {
            map.insert("description".to_owned(), Json::String(description.clone()));
        }
        let mut signature = Map::new();
        signature.insert("fileCount".to_owned(), Json::Number(Number::from(1)));
        signature.insert(
            "totalBytes".to_owned(),
            Json::Number(Number::from(command.content.len())),
        );
        map.insert("signature".to_owned(), Json::Object(signature));
        map.insert(
            "contentHash".to_owned(),
            Json::String(sha256_hex(&command.content)),
        );
        map.insert(
            "enabled".to_owned(),
            Json::Bool(overrides.get(&command.file_path).copied().unwrap_or(true)),
        );
        if command.source == "agents" {
            map.insert(
                "overwriteBlockedReason".to_owned(),
                Json::String("compat-directory".to_owned()),
            );
        } else if command.is_symlink {
            map.insert(
                "overwriteBlockedReason".to_owned(),
                Json::String("target-symlink".to_owned()),
            );
        }
        items.push(Json::Object(map));
    }
    let mut result = Map::new();
    result.insert("items".to_owned(), Json::Array(items));
    result.insert("homeDir".to_owned(), Json::String(path_to_string(home)));
    Ok(json_to_value(Json::Object(result)))
}

pub(crate) fn get_sync_content_hashes(home: &Path, keys: &[String]) -> SyncResult<Value> {
    let commands = resolve_user_commands(home);
    let mut hashes = Map::new();
    for key in keys {
        if let Some(command) = commands.get(key) {
            hashes.insert(key.clone(), Json::String(sha256_hex(&command.content)));
        }
    }
    let mut result = Map::new();
    result.insert("hashes".to_owned(), Json::Object(hashes));
    Ok(json_to_value(Json::Object(result)))
}

pub(crate) fn check_sync_write_access(home: &Path) -> SyncResult<Value> {
    let config_dir = user_witcode_cli_config_path(home)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| user_witcode_cli_config_path(home));
    let result =
        check_remote_sync_directories_write_access(&[user_witcode_command_root(home), config_dir]);
    to_wire(&result)
}

pub(crate) fn export_sync_items(home: &Path, keys: &[String]) -> SyncResult<Value> {
    let commands = resolve_user_commands(home);
    let overrides = read_command_enabled_overrides(home);
    let mut items: Vec<Value> = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(command) = commands.get(key) else {
            return Err(plain_error(format!("command sync item not found: {key}")));
        };
        items.push(Value::Object(vec![
            ("key".to_owned(), Value::String(command.key.clone())),
            ("name".to_owned(), Value::String(command.name.clone())),
            (
                "relativePath".to_owned(),
                Value::String(command.relative_path.clone()),
            ),
            ("content".to_owned(), Value::Buffer(command.content.clone())),
            (
                "enabled".to_owned(),
                Value::Bool(overrides.get(&command.file_path).copied().unwrap_or(true)),
            ),
        ]));
    }
    Ok(Value::Object(vec![
        (
            "sourceHomeDir".to_owned(),
            Value::String(path_to_string(home)),
        ),
        ("items".to_owned(), Value::Array(items)),
    ]))
}

struct PayloadCommand {
    key: String,
    relative_path: String,
    content: Vec<u8>,
    enabled: bool,
}

fn parse_payload_items(payload: &Map<String, Json>) -> SyncResult<Vec<PayloadCommand>> {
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
        let relative_path = required_string_field(object, "relativePath")?;
        let content = match object.get("content") {
            Some(value) => json_to_bytes(value)?,
            None => return Err(plain_error("Missing payload item content")),
        };
        let enabled = !matches!(object.get("enabled"), Some(Json::Bool(false)));
        parsed.push(PayloadCommand {
            key,
            relative_path,
            content,
            enabled,
        });
    }
    Ok(parsed)
}

struct ImportResultWithPath {
    item: DataSyncImportResultItem,
    created_path: Option<String>,
}

fn resolve_payload_segments(relative_path: &str, key: &str) -> Option<Vec<String>> {
    let segments: Vec<String> = relative_path.split('/').map(ToOwned::to_owned).collect();
    if segments.iter().any(|segment| {
        segment.is_empty()
            || segment.starts_with('.')
            || segment.contains('\\')
            || segment.contains(':')
    }) {
        return None;
    }
    if !ends_with_md(relative_path) || to_command_key(relative_path) != key {
        return None;
    }
    Some(segments)
}

fn import_one(
    item: &DataSyncImportItem,
    payload_item: Option<&PayloadCommand>,
    current: &CommandsIndex,
    home: &Path,
) -> ImportResultWithPath {
    let failed = |error: String| ImportResultWithPath {
        item: DataSyncImportResultItem::failed(item.key.clone(), error),
        created_path: None,
    };
    let Some(payload_item) = payload_item else {
        return failed("command is missing from the sync payload".to_owned());
    };
    let Some(segments) = resolve_payload_segments(&payload_item.relative_path, &item.key) else {
        return failed(format!(
            "invalid command path: {}",
            payload_item.relative_path
        ));
    };
    let existing = current.get(&item.key);
    if item.is_create_only() {
        if existing.is_some() {
            return ImportResultWithPath {
                item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
                created_path: None,
            };
        }
        let mut target_path = user_witcode_command_root(home);
        for segment in &segments {
            target_path.push(segment);
        }
        if lstat_exists(&target_path) {
            return failed(format!(
                "target path already exists: {}",
                target_path.display()
            ));
        }
        let attempt = (|| -> std::io::Result<()> {
            if let Some(parent) = target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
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
    if expected.is_empty() {
        return ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
            created_path: None,
        };
    }
    if existing.source == "agents" {
        return failed(format!(
            "target command is in ~/.agents/commands: {}",
            existing.file_path
        ));
    }
    if existing.is_symlink {
        return failed(format!(
            "target command is a symlink: {}",
            existing.file_path
        ));
    }
    if sha256_hex(&existing.content) != expected {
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
    results: &mut [Option<ImportResultWithPath>],
    payload_by_key: &HashMap<String, PayloadCommand>,
    home: &Path,
) {
    let overrides = read_command_enabled_overrides(home);
    let mut entries: Vec<(usize, String, bool)> = Vec::new();
    for (index, slot) in results.iter().enumerate() {
        let Some(result) = slot else { continue };
        if result.item.status != "created" {
            continue;
        }
        let Some(created_path) = &result.created_path else {
            continue;
        };
        let enabled = payload_by_key
            .get(&result.item.key)
            .map(|item| item.enabled)
            .unwrap_or(true);
        let current = overrides.get(created_path).copied().unwrap_or(true);
        if enabled == current {
            continue;
        }
        entries.push((index, created_path.clone(), enabled));
    }
    if entries.is_empty() {
        return;
    }
    let config_path = user_witcode_cli_config_path(home);
    let outcome = update_json_object_file_result(&config_path, |config| {
        let mut next = config.clone();
        let mut command_config = config
            .get("command")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        for (_, file_path, enabled) in &entries {
            if *enabled {
                command_config.remove(file_path);
            } else {
                let mut entry = Map::new();
                entry.insert("enable".to_owned(), Json::Bool(false));
                command_config.insert(file_path.clone(), Json::Object(entry));
            }
        }
        if !command_config.is_empty() {
            next.insert("command".to_owned(), Json::Object(command_config));
        } else {
            next.remove("command");
        }
        Ok(next)
    });
    if let Err(error) = outcome {
        let message = error.to_string();
        for (index, file_path, _) in &entries {
            let _ = remove_file_if_exists(Path::new(file_path));
            if let Some(slot) = results[*index].as_mut() {
                slot.item.status = "failed";
                slot.item.error = Some(message.clone());
            }
        }
    }
}

pub(crate) fn import_sync_items(
    home: &Path,
    payload: &Map<String, Json>,
    items: &[DataSyncImportItem],
) -> SyncResult<Value> {
    let payload_items = parse_payload_items(payload)?;
    let payload_by_key: HashMap<String, PayloadCommand> = payload_items
        .into_iter()
        .map(|item| (item.key.clone(), item))
        .collect();
    let current = resolve_user_commands(home);
    let mut results: Vec<Option<ImportResultWithPath>> = Vec::with_capacity(items.len());
    for item in items {
        results.push(Some(import_one(
            item,
            payload_by_key.get(&item.key),
            &current,
            home,
        )));
    }
    apply_created_enabled_state(&mut results, &payload_by_key, home);
    let final_results: Vec<DataSyncImportResultItem> = results
        .into_iter()
        .flatten()
        .map(|result| result.item)
        .collect();
    Ok(import_results_value(&final_results))
}
