//! `device-sync-state` service (upstream `data-sync/deviceSyncStateService.ts`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Number, Value as Json};
use tokio::sync::Mutex;
use witcode_rpc::{Error, Value};
use witcode_storage::paths::WitcodePaths;

use crate::error::{plain_error, SyncResult};
use crate::util::{args_from_value, json_to_value, method_not_found, now_millis, required_object};

const STATE_FILE_VERSION: i64 = 1;
const RESULTS: [&str; 3] = ["success", "partial", "failed"];

/// Injectable clock returning epoch milliseconds.
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Clone)]
pub struct DeviceSyncStateOptions {
    pub paths: WitcodePaths,
    /// Explicit override for the state file path; defaults to
    /// `{appConfigDir}/data-sync-state.json`.
    pub file_path: Option<PathBuf>,
    pub now: Option<NowFn>,
}

impl DeviceSyncStateOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            file_path: None,
            now: None,
        }
    }
}

/// Service backing the `device-sync-state` channel.
#[derive(Clone)]
pub struct DeviceSyncStateService {
    file_path: PathBuf,
    now: NowFn,
    write_queue: Arc<Mutex<()>>,
}

impl DeviceSyncStateService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(DeviceSyncStateOptions::new(paths))
    }

    pub fn with_options(options: DeviceSyncStateOptions) -> Self {
        let file_path = options
            .file_path
            .unwrap_or_else(|| options.paths.app_config_dir().join("data-sync-state.json"));
        let now: NowFn = options
            .now
            .unwrap_or_else(|| Arc::new(|| i64::try_from(now_millis()).unwrap_or(i64::MAX)));
        Self {
            file_path,
            now,
            write_queue: Arc::new(Mutex::new(())),
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "getDeviceSyncStates" => self.get_device_sync_states().await,
            "recordDeviceSyncResult" => self.record_device_sync_result(&args).await,
            other => Err(method_not_found(other)),
        }
    }

    async fn get_device_sync_states(&self) -> SyncResult<Value> {
        let states = read_states(&self.file_path);
        Ok(device_states_to_value(&states))
    }

    async fn record_device_sync_result(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let source_server_id = match params.get("sourceServerId") {
            Some(Json::String(text)) => text.clone(),
            Some(other) => {
                return Err(plain_error(format!(
                    "sourceServerId must be a string (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing sourceServerId")),
        };
        let result = match params.get("result") {
            Some(Json::String(text)) if RESULTS.contains(&text.as_str()) => text.clone(),
            Some(Json::String(text)) => {
                return Err(plain_error(format!("invalid device sync result: {text}")))
            }
            Some(other) => {
                return Err(plain_error(format!(
                    "result must be a string (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing result")),
        };
        let last_sync_at = (self.now)();
        let state_json = state_to_json(last_sync_at, &result);

        let _guard = self.write_queue.lock().await;
        let file_path = self.file_path.clone();
        let source_key = source_server_id.clone();
        let state_for_write = state_json.clone();
        update_state_file(&file_path, move |current| {
            let mut states = parse_states(&prior_value(&current));
            states.insert(source_key, state_for_write);
            let mut devices_json = Map::new();
            for (key, value) in states {
                devices_json.insert(key, value);
            }
            let mut next = Map::new();
            next.insert(
                "version".to_owned(),
                Json::Number(Number::from(STATE_FILE_VERSION)),
            );
            next.insert("devices".to_owned(), Json::Object(devices_json));
            next
        })?;

        Ok(Value::Object(vec![
            (
                "lastSyncAt".to_owned(),
                json_to_value(Json::Number(Number::from(last_sync_at))),
            ),
            ("lastResult".to_owned(), Value::String(result)),
        ]))
    }
}

fn state_to_json(last_sync_at: i64, result: &str) -> Json {
    let mut map = Map::new();
    map.insert(
        "lastSyncAt".to_owned(),
        Json::Number(Number::from(last_sync_at)),
    );
    map.insert("lastResult".to_owned(), Json::String(result.to_owned()));
    Json::Object(map)
}

fn prior_value(current: &Map<String, Json>) -> Json {
    Json::Object(current.clone())
}

/// Parses device states from a file payload (`{ devices: { id: {...} } }`).
pub fn parse_states(value: &Json) -> std::collections::BTreeMap<String, Json> {
    let mut states = std::collections::BTreeMap::new();
    let Json::Object(root) = value else {
        return states;
    };
    let Some(Json::Object(devices)) = root.get("devices") else {
        return states;
    };
    for (source_server_id, raw) in devices {
        let Json::Object(state) = raw else {
            continue;
        };
        let Some(last_sync_at) = state.get("lastSyncAt").filter(|value| value.is_number()) else {
            continue;
        };
        let Some(Json::String(last_result)) = state.get("lastResult") else {
            continue;
        };
        if !RESULTS.contains(&last_result.as_str()) {
            continue;
        }
        states.insert(
            source_server_id.clone(),
            state_to_json_from_value(last_sync_at.clone(), last_result.clone()),
        );
    }
    states
}

fn state_to_json_from_value(last_sync_at: Json, last_result: String) -> Json {
    let mut map = Map::new();
    map.insert("lastSyncAt".to_owned(), last_sync_at);
    map.insert("lastResult".to_owned(), Json::String(last_result));
    Json::Object(map)
}

fn read_states(file_path: &Path) -> std::collections::BTreeMap<String, Json> {
    let raw = match std::fs::read_to_string(file_path) {
        Ok(raw) => raw,
        Err(_) => return std::collections::BTreeMap::new(),
    };
    match serde_json::from_str::<Json>(&raw) {
        Ok(value) => parse_states(&value),
        Err(_) => std::collections::BTreeMap::new(),
    }
}

fn device_states_to_value(states: &std::collections::BTreeMap<String, Json>) -> Value {
    let mut entries = Vec::with_capacity(states.len());
    for (key, state) in states {
        entries.push((key.clone(), json_to_value(state.clone())));
    }
    Value::Object(entries)
}

fn update_state_file<F>(file_path: &Path, update: F) -> SyncResult<()>
where
    F: FnOnce(Map<String, Json>) -> Map<String, Json>,
{
    let current = crate::util::read_json_object_for_update(file_path)?;
    let next = update(current);
    let mut content = serde_json::to_string_pretty(&Json::Object(next))
        .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
    content.push('\n');
    witcode_storage::atomic_file::atomic_write_private_text_file(file_path, &content)
        .map_err(|error| plain_error(error.to_string()))
}
