//! `user-config-sync` service (upstream `data-sync/userConfigSyncService.ts`).

use std::path::PathBuf;

use serde_json::{Map, Value as Json};
use witcode_rpc::{Error, Value};
use witcode_storage::paths::WitcodePaths;

use crate::contract::{parse_import_items, parse_keys};
use crate::error::{plain_error, SyncResult};
use crate::layout::home_dir;
use crate::util::{args_from_value, js_string, method_not_found, required_object};

#[derive(Clone, Copy, PartialEq, Eq)]
enum UserConfigSyncCategory {
    Subagents,
    Commands,
    Hooks,
}

#[derive(Clone)]
pub struct UserConfigSyncOptions {
    pub paths: WitcodePaths,
}

impl UserConfigSyncOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self { paths }
    }
}

/// Service backing the `user-config-sync` channel.
#[derive(Clone)]
pub struct UserConfigSyncService {
    paths: WitcodePaths,
}

impl UserConfigSyncService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(UserConfigSyncOptions::new(paths))
    }

    pub fn with_options(options: UserConfigSyncOptions) -> Self {
        Self {
            paths: options.paths,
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
            "listSyncItems" => self.list_sync_items(&args),
            "getSyncContentHashes" => self.get_sync_content_hashes(&args),
            "checkSyncWriteAccess" => self.check_sync_write_access(&args),
            "exportSyncItems" => self.export_sync_items(&args),
            "importSyncItems" => self.import_sync_items(&args),
            other => Err(method_not_found(other)),
        }
    }

    fn list_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let category = resolve_category(&params)?;
        let home = self.home();
        match category {
            UserConfigSyncCategory::Subagents => crate::subagent_data_sync::list_sync_items(&home),
            UserConfigSyncCategory::Commands => crate::command_data_sync::list_sync_items(&home),
            UserConfigSyncCategory::Hooks => crate::hook_data_sync::list_sync_items(&home),
        }
    }

    fn get_sync_content_hashes(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let category = resolve_category(&params)?;
        let keys = parse_keys(&params)?;
        let home = self.home();
        match category {
            UserConfigSyncCategory::Subagents => {
                crate::subagent_data_sync::get_sync_content_hashes(&home, &keys)
            }
            UserConfigSyncCategory::Commands => {
                crate::command_data_sync::get_sync_content_hashes(&home, &keys)
            }
            UserConfigSyncCategory::Hooks => {
                crate::hook_data_sync::get_sync_content_hashes(&home, &keys)
            }
        }
    }

    fn check_sync_write_access(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let category = resolve_category(&params)?;
        let home = self.home();
        match category {
            UserConfigSyncCategory::Subagents => {
                crate::subagent_data_sync::check_sync_write_access(&home)
            }
            UserConfigSyncCategory::Commands => {
                crate::command_data_sync::check_sync_write_access(&home)
            }
            UserConfigSyncCategory::Hooks => crate::hook_data_sync::check_sync_write_access(&home),
        }
    }

    fn export_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let category = resolve_category(&params)?;
        let keys = parse_keys(&params)?;
        let home = self.home();
        match category {
            UserConfigSyncCategory::Subagents => {
                crate::subagent_data_sync::export_sync_items(&home, &keys)
            }
            UserConfigSyncCategory::Commands => {
                crate::command_data_sync::export_sync_items(&home, &keys)
            }
            UserConfigSyncCategory::Hooks => crate::hook_data_sync::export_sync_items(&home, &keys),
        }
    }

    fn import_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let category = resolve_category(&params)?;
        let items = parse_import_items(&params)?;
        let payload = match params.get("payload") {
            Some(Json::Object(map)) => map.clone(),
            Some(other) => {
                return Err(plain_error(format!(
                    "payload must be an object (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing payload")),
        };
        let home = self.home();
        match category {
            UserConfigSyncCategory::Subagents => {
                crate::subagent_data_sync::import_sync_items(&home, &payload, &items)
            }
            UserConfigSyncCategory::Commands => {
                crate::command_data_sync::import_sync_items(&home, &payload, &items)
            }
            UserConfigSyncCategory::Hooks => {
                crate::hook_data_sync::import_sync_items(&home, &payload, &items)
            }
        }
    }
}

fn resolve_category(params: &Map<String, Json>) -> SyncResult<UserConfigSyncCategory> {
    let display = match params.get("category") {
        None => "undefined".to_owned(),
        Some(Json::String(text)) => text.clone(),
        Some(other) => js_string(other),
    };
    match params.get("category") {
        Some(Json::String(text)) if text == "subagents" => Ok(UserConfigSyncCategory::Subagents),
        Some(Json::String(text)) if text == "commands" => Ok(UserConfigSyncCategory::Commands),
        Some(Json::String(text)) if text == "hooks" => Ok(UserConfigSyncCategory::Hooks),
        _ => Err(plain_error(format!(
            "unknown user config sync category: {display}"
        ))),
    }
}
