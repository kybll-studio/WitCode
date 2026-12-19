//! Hooks category for `user-config-sync` (upstream `data-sync/hookDataSync.ts`).

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Map, Value as Json};
use witcode_rpc::Value;

use crate::contract::{import_results_value, DataSyncImportItem, DataSyncImportResultItem};
use crate::error::{plain_error, SyncResult};
use crate::layout::{required_string_field, user_witcode_cli_config_path};
use crate::util::{
    js_json_stringify, js_string, json_to_value, read_json_object_for_update, sha256_text,
    stable_stringify, to_wire, update_json_object_file_result,
};
use crate::write_access::check_remote_sync_directory_write_access;

pub const WORKSPACE_HOOK_EVENT_NAMES: [&str; 7] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
];

#[derive(Clone)]
struct HookEntry {
    key: String,
    event: &'static str,
    matcher: Option<String>,
    group_index: usize,
    definition_index: usize,
}

struct HookEntries {
    entries: Vec<HookEntry>,
    index: HashMap<String, usize>,
}

impl HookEntries {
    fn get(&self, key: &str) -> Option<&HookEntry> {
        self.index
            .get(key)
            .and_then(|position| self.entries.get(*position))
    }
}

fn event_name(value: &str) -> &'static str {
    WORKSPACE_HOOK_EVENT_NAMES
        .iter()
        .find(|name| **name == value)
        .copied()
        .unwrap_or("SessionStart")
}

fn is_positive_number(value: &Json) -> bool {
    match value {
        Json::Number(number) => number
            .as_f64()
            .is_some_and(|value| value.is_finite() && value > 0.0),
        _ => false,
    }
}

fn validate_definition(definition: &Json) -> Result<(), String> {
    let Json::Object(object) = definition else {
        return Err("Invalid input: expected object".to_owned());
    };
    let Some(Json::String(kind)) = object.get("type") else {
        return Err("Invalid input: type must be 'process' or 'command'".to_owned());
    };
    if kind != "process" && kind != "command" {
        return Err(format!("Invalid input: unknown hook type '{kind}'"));
    }
    match object.get("command") {
        Some(Json::String(command)) if !command.is_empty() => {}
        _ => return Err("Invalid input: command must be a non-empty string".to_owned()),
    }
    if let Some(enabled) = object.get("enabled") {
        if !enabled.is_boolean() {
            return Err("Invalid input: enabled must be a boolean".to_owned());
        }
    }
    if let Some(status_message) = object.get("statusMessage") {
        if !matches!(status_message, Json::String(text) if !text.is_empty()) {
            return Err("Invalid input: statusMessage must be a non-empty string".to_owned());
        }
    }
    if let Some(on_error) = object.get("onError") {
        if !matches!(on_error, Json::String(text) if text == "allow" || text == "deny") {
            return Err("Invalid input: onError must be 'allow' or 'deny'".to_owned());
        }
    }
    if kind == "process" {
        if let Some(args) = object.get("args") {
            let Json::Array(items) = args else {
                return Err("Invalid input: args must be an array of strings".to_owned());
            };
            if items.iter().any(|item| !item.is_string()) {
                return Err("Invalid input: args must be an array of strings".to_owned());
            }
        }
        if let Some(timeout_ms) = object.get("timeoutMs") {
            if !is_positive_number(timeout_ms) {
                return Err("Invalid input: timeoutMs must be a positive number".to_owned());
            }
        }
    } else {
        if let Some(async_flag) = object.get("async") {
            if !async_flag.is_boolean() {
                return Err("Invalid input: async must be a boolean".to_owned());
            }
        }
        if let Some(shell) = object.get("shell") {
            let valid = matches!(shell, Json::Bool(true))
                || matches!(shell, Json::String(text) if !text.is_empty());
            if !valid {
                return Err("Invalid input: shell must be true or a non-empty string".to_owned());
            }
        }
        if let Some(timeout) = object.get("timeout") {
            if !is_positive_number(timeout) {
                return Err("Invalid input: timeout must be a positive number".to_owned());
            }
        }
        if let Some(timeout_ms) = object.get("timeoutMs") {
            if !is_positive_number(timeout_ms) {
                return Err("Invalid input: timeoutMs must be a positive number".to_owned());
            }
        }
    }
    Ok(())
}

fn validate_group(group: &Json) -> Result<(), String> {
    let Json::Object(object) = group else {
        return Err("Invalid input: expected object".to_owned());
    };
    for key in object.keys() {
        if key != "matcher" && key != "hooks" {
            return Err(format!("Unrecognized key: \"{key}\""));
        }
    }
    if let Some(matcher) = object.get("matcher") {
        if !matcher.is_string() {
            return Err("Invalid input: matcher must be a string".to_owned());
        }
    }
    let Some(Json::Array(hooks)) = object.get("hooks") else {
        return Err("Invalid input: hooks must be an array".to_owned());
    };
    if hooks.is_empty() {
        return Err("Invalid input: hooks must contain at least one definition".to_owned());
    }
    for hook in hooks {
        validate_definition(hook)?;
    }
    Ok(())
}

fn validate_hooks_config(value: &Json) -> Result<(), String> {
    let Json::Object(object) = value else {
        return Err("Invalid input: expected object".to_owned());
    };
    for key in object.keys() {
        if !["enabled", "timeoutMs", "maxOutputBytes", "events"].contains(&key.as_str()) {
            return Err(format!("Unrecognized key: \"{key}\""));
        }
    }
    if let Some(enabled) = object.get("enabled") {
        if !enabled.is_boolean() {
            return Err("Invalid input: enabled must be a boolean".to_owned());
        }
    }
    if let Some(timeout_ms) = object.get("timeoutMs") {
        if !is_positive_number(timeout_ms) {
            return Err("Invalid input: timeoutMs must be a positive number".to_owned());
        }
    }
    if let Some(max_output_bytes) = object.get("maxOutputBytes") {
        if !is_positive_number(max_output_bytes) {
            return Err("Invalid input: maxOutputBytes must be a positive number".to_owned());
        }
    }
    if let Some(events) = object.get("events") {
        let Json::Object(events_object) = events else {
            return Err("Invalid input: events must be an object".to_owned());
        };
        for key in events_object.keys() {
            if !WORKSPACE_HOOK_EVENT_NAMES.contains(&key.as_str()) {
                return Err(format!("Unrecognized key: \"{key}\""));
            }
        }
        for (event, groups) in events_object {
            let Json::Array(groups_array) = groups else {
                return Err(format!("Invalid input: events.{event} must be an array"));
            };
            for group in groups_array {
                validate_group(group)?;
            }
        }
    }
    Ok(())
}

fn parse_raw_hooks(value: Option<&Json>, path: &Path) -> SyncResult<Map<String, Json>> {
    let Some(value) = value else {
        return Ok(Map::new());
    };
    validate_hooks_config(value).map_err(|message| {
        plain_error(format!(
            "hooks in {} are invalid: {message}",
            path.display()
        ))
    })?;
    Ok(value.as_object().cloned().unwrap_or_default())
}

fn user_config_path(home: &Path) -> std::path::PathBuf {
    user_witcode_cli_config_path(home)
}

fn read_user_hooks(home: &Path) -> SyncResult<Map<String, Json>> {
    let path = user_config_path(home);
    let config = read_json_object_for_update(&path)?;
    parse_raw_hooks(config.get("hooks"), &path)
}

fn to_hook_key(event: &str, matcher: Option<&str>, definition: &Json) -> String {
    let object = definition.as_object();
    let kind = object
        .and_then(|object| object.get("type"))
        .and_then(Json::as_str)
        .unwrap_or("");
    let command = object
        .and_then(|object| object.get("command"))
        .and_then(Json::as_str)
        .unwrap_or("");
    let variant = if kind == "process" {
        object.and_then(|object| object.get("args")).cloned()
    } else {
        object.and_then(|object| object.get("shell")).cloned()
    };
    let key_input = Json::Array(vec![
        Json::String(event.to_owned()),
        matcher
            .map(|value| Json::String(value.to_owned()))
            .unwrap_or(Json::Null),
        Json::String(kind.to_owned()),
        Json::String(command.to_owned()),
        variant.unwrap_or(Json::Null),
    ]);
    sha256_text(&js_json_stringify(&key_input))
}

fn hash_hook_definition(definition: &Json) -> String {
    let comparable = match definition {
        Json::Object(object) => {
            let mut filtered = object.clone();
            filtered.remove("enabled");
            Json::Object(filtered)
        }
        other => other.clone(),
    };
    sha256_text(&stable_stringify(&comparable))
}

fn describe_command(definition: &Json) -> String {
    let Some(Json::Object(object)) = Some(definition) else {
        return String::new();
    };
    let command = object
        .get("command")
        .and_then(Json::as_str)
        .unwrap_or_default();
    if object.get("type").and_then(Json::as_str) != Some("process") {
        return command.to_owned();
    }
    let Some(Json::Array(args)) = object.get("args") else {
        return command.to_owned();
    };
    if args.is_empty() {
        return command.to_owned();
    }
    let mut parts = vec![command.to_owned()];
    for arg in args {
        let Json::String(text) = arg else {
            continue;
        };
        if text.is_empty()
            || text
                .chars()
                .any(|character| character.is_whitespace() || character == '"' || character == '\'')
        {
            parts.push(serde_json::to_string(text).unwrap_or_default());
        } else {
            parts.push(text.clone());
        }
    }
    parts.join(" ")
}

fn collect_hook_entries(hooks: &Map<String, Json>) -> HookEntries {
    let mut entries: Vec<HookEntry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let Some(Json::Object(events)) = hooks.get("events") else {
        return HookEntries { entries, index };
    };
    for event in WORKSPACE_HOOK_EVENT_NAMES {
        let Some(Json::Array(groups)) = events.get(event) else {
            continue;
        };
        for (group_index, group) in groups.iter().enumerate() {
            let Some(Json::Object(group_object)) = Some(group) else {
                continue;
            };
            let matcher = group_object
                .get("matcher")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned);
            let Some(Json::Array(definitions)) = group_object.get("hooks") else {
                continue;
            };
            for (definition_index, definition) in definitions.iter().enumerate() {
                let key = to_hook_key(event, matcher.as_deref(), definition);
                if index.contains_key(&key) {
                    continue;
                }
                let position = entries.len();
                index.insert(key.clone(), position);
                entries.push(HookEntry {
                    key,
                    event,
                    matcher: matcher.clone(),
                    group_index,
                    definition_index,
                });
            }
        }
    }
    HookEntries { entries, index }
}

fn definition_at<'a>(hooks: &'a Map<String, Json>, entry: &HookEntry) -> Option<&'a Json> {
    hooks
        .get("events")?
        .as_object()?
        .get(entry.event)?
        .as_array()?
        .get(entry.group_index)?
        .as_object()?
        .get("hooks")?
        .as_array()?
        .get(entry.definition_index)
}

fn definition_at_mut<'a>(
    hooks: &'a mut Map<String, Json>,
    entry: &HookEntry,
) -> Option<&'a mut Json> {
    hooks
        .get_mut("events")?
        .as_object_mut()?
        .get_mut(entry.event)?
        .as_array_mut()?
        .get_mut(entry.group_index)?
        .as_object_mut()?
        .get_mut("hooks")?
        .as_array_mut()?
        .get_mut(entry.definition_index)
}

fn validate_payload_item(key: &str, payload_item: Option<&Json>) -> Option<String> {
    let Some(payload_item) = payload_item else {
        return Some("hook is missing from the sync payload".to_owned());
    };
    let Some(Json::Object(object)) = Some(payload_item) else {
        return Some(format!("invalid hook event: {}", js_string(payload_item)));
    };
    let event_value = object.get("event");
    let Some(Json::String(event)) = event_value else {
        return Some(format!(
            "invalid hook event: {}",
            event_value
                .map(js_string)
                .unwrap_or_else(|| "undefined".to_owned())
        ));
    };
    if !WORKSPACE_HOOK_EVENT_NAMES.contains(&event.as_str()) {
        return Some(format!("invalid hook event: {event}"));
    }
    let definition = object.get("definition").cloned().unwrap_or(Json::Null);
    let mut group = Map::new();
    if let Some(matcher) = object.get("matcher") {
        group.insert("matcher".to_owned(), matcher.clone());
    }
    group.insert("hooks".to_owned(), Json::Array(vec![definition.clone()]));
    if validate_group(&Json::Object(group)).is_err() {
        return Some("invalid hook definition".to_owned());
    }
    let matcher = object.get("matcher").and_then(Json::as_str);
    if to_hook_key(event, matcher, &definition) != key {
        return Some("hook definition does not match the sync key".to_owned());
    }
    None
}

fn apply_import_item(
    hooks: &mut Map<String, Json>,
    entries: &mut HookEntries,
    item: &DataSyncImportItem,
    payload_item: Option<&Json>,
) -> DataSyncImportResultItem {
    if let Some(invalid) = validate_payload_item(&item.key, payload_item) {
        return DataSyncImportResultItem::failed(item.key.clone(), invalid);
    }
    let Some(Json::Object(object)) = payload_item else {
        unreachable!("validated payload item must be an object");
    };
    let event = object
        .get("event")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned();
    let matcher = object
        .get("matcher")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned);
    let definition = object.get("definition").cloned().unwrap_or(Json::Null);
    let existing = entries.get(&item.key).cloned();

    if item.is_create_only() {
        if existing.is_some() {
            return DataSyncImportResultItem::simple(item.key.clone(), "conflict");
        }
        if !hooks
            .get("events")
            .map(|value| value.is_object())
            .unwrap_or(false)
        {
            hooks.insert("events".to_owned(), Json::Object(Map::new()));
        }
        let events_map = hooks
            .get_mut("events")
            .and_then(Json::as_object_mut)
            .expect("events object ensured");
        if !events_map
            .get(&event)
            .map(|value| value.is_array())
            .unwrap_or(false)
        {
            events_map.insert(event.clone(), Json::Array(Vec::new()));
        }
        let groups = events_map
            .get_mut(&event)
            .and_then(Json::as_array_mut)
            .expect("event array ensured");
        let mut found_group: Option<usize> = None;
        for (group_index, group) in groups.iter().enumerate() {
            if let Json::Object(group_object) = group {
                let group_matcher = group_object
                    .get("matcher")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned);
                if group_matcher == matcher {
                    found_group = Some(group_index);
                    break;
                }
            }
        }
        let (group_index, definition_index) = match found_group {
            Some(group_index) => {
                let group = groups[group_index]
                    .as_object_mut()
                    .expect("validated group object");
                let group_hooks = group
                    .get_mut("hooks")
                    .and_then(Json::as_array_mut)
                    .expect("validated group hooks");
                group_hooks.push(definition);
                (group_index, group_hooks.len() - 1)
            }
            None => {
                let mut group = Map::new();
                if let Some(matcher) = &matcher {
                    group.insert("matcher".to_owned(), Json::String(matcher.clone()));
                }
                group.insert("hooks".to_owned(), Json::Array(vec![definition]));
                groups.push(Json::Object(group));
                (groups.len() - 1, 0)
            }
        };
        let entry = HookEntry {
            key: item.key.clone(),
            event: event_name(&event),
            matcher,
            group_index,
            definition_index,
        };
        let position = entries.entries.len();
        entries.entries.push(entry);
        entries.index.insert(item.key.clone(), position);
        return DataSyncImportResultItem::simple(item.key.clone(), "created");
    }

    let Some(existing) = existing else {
        return DataSyncImportResultItem::simple(item.key.clone(), "conflict");
    };
    let Some(current_definition) = definition_at(hooks, &existing).cloned() else {
        return DataSyncImportResultItem::simple(item.key.clone(), "conflict");
    };
    let expected = item.expected_target_hash.as_deref().unwrap_or_default();
    if expected.is_empty() || hash_hook_definition(&current_definition) != expected {
        return DataSyncImportResultItem::simple(item.key.clone(), "conflict");
    }
    let mut replacement = definition;
    if let Json::Object(replacement_object) = &mut replacement {
        replacement_object.remove("enabled");
        if let Json::Object(current_object) = &current_definition {
            if let Some(enabled) = current_object.get("enabled") {
                replacement_object.insert("enabled".to_owned(), enabled.clone());
            }
        }
    }
    if let Some(target) = definition_at_mut(hooks, &existing) {
        *target = replacement;
    }
    DataSyncImportResultItem::simple(item.key.clone(), "updated")
}

struct PlanResult {
    next: Map<String, Json>,
    results: Vec<DataSyncImportResultItem>,
    changed: bool,
}

fn parse_payload_items(payload: &Map<String, Json>) -> SyncResult<HashMap<String, Json>> {
    let Some(Json::Array(items)) = payload.get("items") else {
        return match payload.get("items") {
            Some(other) => Err(plain_error(format!(
                "payload.items must be an array (got {})",
                crate::util::json_type_name(other)
            ))),
            None => Err(plain_error("Missing payload.items")),
        };
    };
    let mut by_key = HashMap::new();
    for item in items {
        let Json::Object(object) = item else {
            return Err(plain_error(format!(
                "payload.items must contain objects (got {})",
                crate::util::json_type_name(item)
            )));
        };
        let key = required_string_field(object, "key")?;
        by_key.insert(key, Json::Object(object.clone()));
    }
    Ok(by_key)
}

fn plan_import(
    config: &Map<String, Json>,
    path: &Path,
    payload: &Map<String, Json>,
    items: &[DataSyncImportItem],
) -> SyncResult<PlanResult> {
    let mut hooks = parse_raw_hooks(config.get("hooks"), path)?;
    let mut entries = collect_hook_entries(&hooks);
    let payload_by_key = parse_payload_items(payload)?;
    let results: Vec<DataSyncImportResultItem> = items
        .iter()
        .map(|item| {
            apply_import_item(
                &mut hooks,
                &mut entries,
                item,
                payload_by_key.get(&item.key),
            )
        })
        .collect();
    let changed = results
        .iter()
        .any(|result| result.status == "created" || result.status == "updated");
    if !changed {
        return Ok(PlanResult {
            next: config.clone(),
            results,
            changed: false,
        });
    }
    if matches!(payload.get("rootEnabled"), Some(Json::Bool(true))) {
        hooks.insert("enabled".to_owned(), Json::Bool(true));
    }
    let mut next = config.clone();
    next.insert("hooks".to_owned(), Json::Object(hooks));
    Ok(PlanResult {
        next,
        results,
        changed: true,
    })
}

pub(crate) fn list_sync_items(home: &Path) -> SyncResult<Value> {
    let hooks = read_user_hooks(home)?;
    let entries = collect_hook_entries(&hooks);
    let mut items = Vec::with_capacity(entries.entries.len());
    for entry in &entries.entries {
        let Some(definition) = definition_at(&hooks, entry) else {
            continue;
        };
        let mut map = Map::new();
        map.insert("key".to_owned(), Json::String(entry.key.clone()));
        let name = match &entry.matcher {
            Some(matcher) => format!("{} · {matcher}", entry.event),
            None => entry.event.to_owned(),
        };
        map.insert("name".to_owned(), Json::String(name));
        map.insert(
            "description".to_owned(),
            Json::String(describe_command(definition)),
        );
        map.insert(
            "contentHash".to_owned(),
            Json::String(hash_hook_definition(definition)),
        );
        let enabled = !matches!(
            definition
                .as_object()
                .and_then(|object| object.get("enabled")),
            Some(Json::Bool(false))
        );
        map.insert("enabled".to_owned(), Json::Bool(enabled));
        items.push(Json::Object(map));
    }
    let mut result = Map::new();
    result.insert("items".to_owned(), Json::Array(items));
    result.insert(
        "homeDir".to_owned(),
        Json::String(crate::util::path_to_string(home)),
    );
    Ok(json_to_value(Json::Object(result)))
}

pub(crate) fn get_sync_content_hashes(home: &Path, keys: &[String]) -> SyncResult<Value> {
    let hooks = read_user_hooks(home)?;
    let entries = collect_hook_entries(&hooks);
    let mut hashes = Map::new();
    for key in keys {
        if let Some(entry) = entries.get(key) {
            if let Some(definition) = definition_at(&hooks, entry) {
                hashes.insert(key.clone(), Json::String(hash_hook_definition(definition)));
            }
        }
    }
    let mut result = Map::new();
    result.insert("hashes".to_owned(), Json::Object(hashes));
    Ok(json_to_value(Json::Object(result)))
}

pub(crate) fn check_sync_write_access(home: &Path) -> SyncResult<Value> {
    let path = user_config_path(home);
    let directory = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path.clone());
    let result = check_remote_sync_directory_write_access(&directory);
    to_wire(&result)
}

pub(crate) fn export_sync_items(home: &Path, keys: &[String]) -> SyncResult<Value> {
    let hooks = read_user_hooks(home)?;
    let entries = collect_hook_entries(&hooks);
    let root_enabled = matches!(hooks.get("enabled"), Some(Json::Bool(true)));
    let mut items: Vec<Value> = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(entry) = entries.get(key) else {
            return Err(plain_error(format!("hook sync item not found: {key}")));
        };
        let Some(definition) = definition_at(&hooks, entry) else {
            return Err(plain_error(format!("hook sync item not found: {key}")));
        };
        let mut item = Map::new();
        item.insert("key".to_owned(), Json::String(key.clone()));
        item.insert("event".to_owned(), Json::String(entry.event.to_owned()));
        if let Some(matcher) = &entry.matcher {
            item.insert("matcher".to_owned(), Json::String(matcher.clone()));
        }
        item.insert("definition".to_owned(), definition.clone());
        items.push(json_to_value(Json::Object(item)));
    }
    Ok(Value::Object(vec![
        (
            "sourceHomeDir".to_owned(),
            Value::String(crate::util::path_to_string(home)),
        ),
        ("rootEnabled".to_owned(), Value::Bool(root_enabled)),
        ("items".to_owned(), Value::Array(items)),
    ]))
}

pub(crate) fn import_sync_items(
    home: &Path,
    payload: &Map<String, Json>,
    items: &[DataSyncImportItem],
) -> SyncResult<Value> {
    let path = user_config_path(home);
    let outcome = (|| -> SyncResult<Vec<DataSyncImportResultItem>> {
        let current = read_json_object_for_update(&path)?;
        let preview = plan_import(&current, &path, payload, items)?;
        if !preview.changed {
            return Ok(preview.results);
        }
        let mut results = preview.results;
        update_json_object_file_result(&path, |current| {
            let planned = plan_import(&current, &path, payload, items)?;
            results = planned.results;
            Ok(planned.next)
        })?;
        Ok(results)
    })();
    match outcome {
        Ok(results) => Ok(import_results_value(&results)),
        Err(error) => {
            let message = error.to_string();
            let failures: Vec<DataSyncImportResultItem> = items
                .iter()
                .map(|item| DataSyncImportResultItem::failed(item.key.clone(), message.clone()))
                .collect();
            Ok(import_results_value(&failures))
        }
    }
}
