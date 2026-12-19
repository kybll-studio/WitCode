//! Shared filesystem layout helpers built on [`WitcodePaths`].

use std::path::{Path, PathBuf};

use serde_json::{Map, Value as Json};
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{plain_error, SyncResult};

/// User home directory used by the sync services (AGENTS/instructions home).
pub fn home_dir(paths: &WitcodePaths) -> PathBuf {
    paths.agent_user_instructions_home_dir()
}

/// `{home}/.witcode/cli/config.json`
pub fn user_witcode_cli_config_path(home: &Path) -> PathBuf {
    home.join(DATA_ROOT_DIR_NAME)
        .join("cli")
        .join("config.json")
}

/// `{home}/.witcode/skills`
pub fn user_witcode_skill_root(home: &Path) -> PathBuf {
    home.join(DATA_ROOT_DIR_NAME).join("skills")
}

/// `{home}/.agents/skills`
pub fn user_agents_skill_root(home: &Path) -> PathBuf {
    home.join(".agents").join("skills")
}

/// `{home}/.witcode/commands`
pub fn user_witcode_command_root(home: &Path) -> PathBuf {
    home.join(DATA_ROOT_DIR_NAME).join("commands")
}

/// `{home}/.agents/commands`
pub fn user_agents_command_root(home: &Path) -> PathBuf {
    home.join(".agents").join("commands")
}

/// `{home}/.witcode/plugins`
pub fn user_witcode_plugin_root(home: &Path) -> PathBuf {
    home.join(DATA_ROOT_DIR_NAME).join("plugins")
}

/// `{home}/.agents/mcp.json`
pub fn user_agents_mcp_config_path(home: &Path) -> PathBuf {
    home.join(".agents").join("mcp.json")
}

/// Reads an optional array-of-strings field from a JSON object.
pub fn json_string_array(object: &Map<String, Json>, key: &str) -> SyncResult<Option<Vec<String>>> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(text) => out.push(text.clone()),
                    other => {
                        return Err(plain_error(format!(
                            "{key} must be an array of strings (got {})",
                            crate::util::json_type_name(other)
                        )))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(other) => Err(plain_error(format!(
            "{key} must be an array of strings (got {})",
            crate::util::json_type_name(other)
        ))),
    }
}

/// Requires an array-of-strings field in a JSON object (missing -> error).
pub fn require_string_array(object: &Map<String, Json>, key: &str) -> SyncResult<Vec<String>> {
    match object.get(key) {
        Some(Json::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(text) => out.push(text.clone()),
                    other => {
                        return Err(plain_error(format!(
                            "{key} must be an array of strings (got {})",
                            crate::util::json_type_name(other)
                        )))
                    }
                }
            }
            Ok(out)
        }
        Some(other) => Err(plain_error(format!(
            "{key} must be an array of strings (got {})",
            crate::util::json_type_name(other)
        ))),
        None => Err(plain_error(format!("Missing {key}"))),
    }
}

/// Extracts an optional string field, treating `null` as absent.
pub fn optional_string_field<'a>(object: &'a Map<String, Json>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Json::as_str)
}

/// Extracts a required string field (missing -> `Missing <key>`).
pub fn required_string_field(object: &Map<String, Json>, key: &str) -> SyncResult<String> {
    match object.get(key) {
        Some(Json::String(text)) => Ok(text.clone()),
        Some(other) => Err(plain_error(format!(
            "{key} must be a string (got {})",
            crate::util::json_type_name(other)
        ))),
        None => Err(plain_error(format!("Missing {key}"))),
    }
}

/// Returns `true` when `path` is an absolute path to an existing directory
/// (lstat semantics, matching upstream `directoryExists`).
pub fn directory_exists_lstat(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

/// `readJsonFileOrEmpty` used by settings-sync (any read/parse error -> `{}`).
pub fn read_json_file_or_empty(file_path: &Path) -> Map<String, Json> {
    let raw = match std::fs::read_to_string(file_path) {
        Ok(raw) => raw,
        Err(_) => return Map::new(),
    };
    match serde_json::from_str::<Json>(&raw) {
        Ok(Json::Object(map)) => map,
        _ => Map::new(),
    }
}

/// `exists(path)` in settings-sync: `readdir` succeeds.
pub fn exists_readdir(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok()
}
