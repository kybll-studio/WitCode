//! `provider-provisioning-status`: lane status and user-triggered retry for the
//! local provisioning coordinator.
//!
//! Upstream keeps lanes in memory on the Desktop `Main` coordinator. The native
//! Rust service persists the last lane result under `runtime_provider_dir` so
//! status survives restarts, keeps running state in memory, and never fabricates
//! a successful retry when no executor is attached (`capability-unavailable`).

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tokio::sync::Notify;
use witcode_storage::atomic_file::atomic_write_private_text_file;
use witcode_storage::paths::WitcodePaths;

use crate::runtime::ProviderRuntime;

const STATUS_SCHEMA_VERSION: u64 = 1;
const PROVISIONING_ERROR_CODES: [&str; 9] = [
    "source-read-failed",
    "target-call-failed",
    "target-write-failed",
    "target-refresh-failed",
    "target-commit-failed",
    "target-apply-failed",
    "capability-unavailable",
    "session-unavailable",
    "host-execution-failed",
];

/// Failure returned by an injected retry executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryExecutionError {
    /// Optional fixed stage error code; unknown codes are sanitized to
    /// `host-execution-failed`.
    pub error_code: Option<String>,
    pub message: String,
}

impl RetryExecutionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            error_code: None,
            message: message.into(),
        }
    }

    pub fn with_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_code: Some(code.into()),
            message: message.into(),
        }
    }
}

/// Future returned by a retry executor.
pub type RetryFuture = Pin<Box<dyn Future<Output = Result<(), RetryExecutionError>> + Send>>;
/// Retry executor for one lane (`sourceServerId`).
pub type RetryExecutor = Arc<dyn Fn(String) -> RetryFuture + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LaneLastResult {
    at: u64,
    outcome: String,
    error_code: Option<String>,
}

impl LaneLastResult {
    fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "at".into(),
            Value::Number(serde_json::Number::from(self.at)),
        );
        object.insert("outcome".into(), Value::String(self.outcome.clone()));
        if let Some(error_code) = &self.error_code {
            object.insert("errorCode".into(), Value::String(error_code.clone()));
        }
        Value::Object(object)
    }
}

#[derive(Debug, Clone, Default)]
struct LaneState {
    last_result: Option<LaneLastResult>,
}

struct StatusState {
    lanes: BTreeMap<String, LaneState>,
    running: HashSet<String>,
    executor: Option<RetryExecutor>,
}

/// `provider-provisioning-status` service.
pub struct ProviderProvisioningStatusService {
    state_file_path: PathBuf,
    state: Mutex<StatusState>,
    notify: Notify,
}

impl std::fmt::Debug for ProviderProvisioningStatusService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderProvisioningStatusService")
            .field("state_file_path", &self.state_file_path)
            .finish()
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn json_nonneg_int(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => {
            if let Some(integer) = number.as_u64() {
                Some(integer)
            } else if let Some(integer) = number.as_i64() {
                if integer >= 0 {
                    Some(integer as u64)
                } else {
                    None
                }
            } else {
                let float = number.as_f64()?;
                if float.is_finite() && float >= 0.0 && float.fract() == 0.0 {
                    Some(float as u64)
                } else {
                    None
                }
            }
        }
        _ => None,
    }
}

fn parse_last_result(value: &Value) -> Option<LaneLastResult> {
    let object = value.as_object()?;
    let at = json_nonneg_int(object.get("at")?)?;
    let outcome = object.get("outcome")?.as_str()?;
    if outcome != "success" && outcome != "failed" {
        return None;
    }
    let error_code = match object.get("errorCode") {
        None => None,
        Some(Value::String(code)) if PROVISIONING_ERROR_CODES.contains(&code.as_str()) => {
            Some(code.clone())
        }
        Some(_) => return None,
    };
    Some(LaneLastResult {
        at,
        outcome: outcome.to_string(),
        error_code,
    })
}

fn load_lanes(path: &PathBuf) -> BTreeMap<String, LaneState> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    let Some(object) = parsed.as_object() else {
        return BTreeMap::new();
    };
    if json_nonneg_int(object.get("schemaVersion").unwrap_or(&Value::Null))
        != Some(STATUS_SCHEMA_VERSION)
    {
        return BTreeMap::new();
    }
    let Some(Value::Object(lanes)) = object.get("lanes") else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (source_server_id, entry) in lanes {
        if source_server_id.trim().is_empty() {
            continue;
        }
        let last_result = entry
            .as_object()
            .and_then(|entry| entry.get("lastResult"))
            .and_then(parse_last_result);
        out.insert(source_server_id.clone(), LaneState { last_result });
    }
    out
}

fn ensure_source_server_id(input: &Value) -> Result<String, String> {
    let object = input
        .as_object()
        .ok_or_else(|| "params must be an object".to_string())?;
    match object.get("sourceServerId") {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err("sourceServerId must be a non-empty string".to_string())
            } else {
                Ok(trimmed.to_string())
            }
        }
        _ => Err("sourceServerId must be a non-empty string".to_string()),
    }
}

impl ProviderProvisioningStatusService {
    /// Creates a status service persisting lanes under `runtime_provider_dir`.
    pub fn new(paths: WitcodePaths) -> Self {
        let state_file_path = paths
            .runtime_provider_dir()
            .join("provisioning-status.json");
        Self::with_file_path(state_file_path)
    }

    /// Creates a status service from a shared provider runtime's paths.
    pub fn from_runtime(runtime: &ProviderRuntime) -> Self {
        Self::new(runtime.paths().clone())
    }

    /// Creates a status service backed by an explicit state file path.
    pub fn with_file_path(state_file_path: impl Into<PathBuf>) -> Self {
        let state_file_path = state_file_path.into();
        let lanes = load_lanes(&state_file_path);
        Self {
            state_file_path,
            state: Mutex::new(StatusState {
                lanes,
                running: HashSet::new(),
                executor: None,
            }),
            notify: Notify::new(),
        }
    }

    pub fn state_file_path(&self) -> &PathBuf {
        &self.state_file_path
    }

    fn lock_state(&self) -> MutexGuard<'_, StatusState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn document_from_state(state: &StatusState) -> Value {
        let mut lanes = Map::new();
        for (source_server_id, lane) in &state.lanes {
            let mut entry = Map::new();
            if let Some(last_result) = &lane.last_result {
                entry.insert("lastResult".into(), last_result.to_json());
            }
            lanes.insert(source_server_id.clone(), Value::Object(entry));
        }
        json!({
            "schemaVersion": STATUS_SCHEMA_VERSION,
            "lanes": Value::Object(lanes),
        })
    }

    fn persist_state(&self, document: &Value) -> Result<(), String> {
        let pretty = serde_json::to_string_pretty(document)
            .map_err(|error| format!("无法编码 Provisioning 状态: {error}"))?;
        atomic_write_private_text_file(&self.state_file_path, &format!("{pretty}\n"))
            .map_err(|error| error.to_string())
    }

    fn status_from_state(state: &StatusState, source_server_id: &str) -> Value {
        let Some(lane) = state.lanes.get(source_server_id) else {
            return json!({ "lane": "none" });
        };
        let mut object = Map::new();
        object.insert("lane".into(), Value::String("present".into()));
        object.insert(
            "running".into(),
            Value::Bool(state.running.contains(source_server_id)),
        );
        if let Some(last_result) = &lane.last_result {
            object.insert("lastResult".into(), last_result.to_json());
        }
        Value::Object(object)
    }

    /// Registers an in-process lane for `source_server_id` (persisted so the
    /// lane presence survives restarts).
    pub fn register_lane(&self, source_server_id: &str) -> Result<(), String> {
        let source_server_id = source_server_id.trim();
        if source_server_id.is_empty() {
            return Err("sourceServerId 不能为空".to_string());
        }
        let document = {
            let mut state = self.lock_state();
            state.lanes.entry(source_server_id.to_string()).or_default();
            Self::document_from_state(&state)
        };
        self.persist_state(&document)
    }

    /// Removes a lane and its persisted last result.
    pub fn unregister_lane(&self, source_server_id: &str) -> Result<(), String> {
        let source_server_id = source_server_id.trim();
        let document = {
            let mut state = self.lock_state();
            state.lanes.remove(source_server_id);
            state.running.remove(source_server_id);
            Self::document_from_state(&state)
        };
        self.persist_state(&document)
    }

    /// Attaches (or clears) the retry executor used by [`retry`].
    ///
    /// [`retry`]: Self::retry
    pub fn set_retry_executor(&self, executor: Option<RetryExecutor>) {
        self.lock_state().executor = executor;
    }

    /// Builder-style variant of [`set_retry_executor`].
    ///
    /// [`set_retry_executor`]: Self::set_retry_executor
    pub fn with_retry_executor(self, executor: RetryExecutor) -> Self {
        self.set_retry_executor(Some(executor));
        self
    }

    fn complete_run(
        &self,
        source_server_id: &str,
        outcome: &str,
        error_code: Option<&str>,
    ) -> Result<(), String> {
        let document = {
            let mut state = self.lock_state();
            state.running.remove(source_server_id);
            let lane = state.lanes.entry(source_server_id.to_string()).or_default();
            lane.last_result = Some(LaneLastResult {
                at: now_millis(),
                outcome: outcome.to_string(),
                error_code: error_code.map(str::to_string),
            });
            Self::document_from_state(&state)
        };
        self.notify.notify_waiters();
        self.persist_state(&document)
    }

    /// Records a lane execution result (used by the coordinator adapter).
    pub fn record_result(
        &self,
        source_server_id: &str,
        outcome: &str,
        error_code: Option<&str>,
    ) -> Result<(), String> {
        let source_server_id = source_server_id.trim();
        if source_server_id.is_empty() {
            return Err("sourceServerId 不能为空".to_string());
        }
        if outcome != "success" && outcome != "failed" {
            return Err(format!("无效的 outcome: {outcome}"));
        }
        if let Some(code) = error_code {
            if !PROVISIONING_ERROR_CODES.contains(&code) {
                return Err(format!("无效的 errorCode: {code}"));
            }
        }
        self.complete_run(source_server_id, outcome, error_code)
    }

    fn status_now(&self, source_server_id: &str) -> Value {
        let state = self.lock_state();
        Self::status_from_state(&state, source_server_id)
    }

    async fn wait_for_idle(&self, source_server_id: &str) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let running = {
                let state = self.lock_state();
                state.lanes.contains_key(source_server_id)
                    && state.running.contains(source_server_id)
            };
            if !running {
                return;
            }
            notified.await;
        }
    }

    /// `getStatus({ sourceServerId, waitForIdle? })`.
    pub async fn get_status(&self, input: &Value) -> Result<Value, String> {
        let source_server_id = ensure_source_server_id(input)?;
        let object = input.as_object().expect("validated object");
        let wait_for_idle = match object.get("waitForIdle") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err("waitForIdle must be a boolean".to_string()),
        };
        let present = {
            let state = self.lock_state();
            state.lanes.contains_key(&source_server_id)
        };
        if !present {
            return Ok(json!({ "lane": "none" }));
        }
        if wait_for_idle {
            self.wait_for_idle(&source_server_id).await;
        }
        Ok(self.status_now(&source_server_id))
    }

    /// `retry({ sourceServerId })`.
    pub async fn retry(&self, input: &Value) -> Result<Value, String> {
        let source_server_id = ensure_source_server_id(input)?;
        let executor = {
            let mut state = self.lock_state();
            if !state.lanes.contains_key(&source_server_id) {
                return Ok(json!({ "lane": "none" }));
            }
            if state.running.contains(&source_server_id) {
                return Ok(Self::status_from_state(&state, &source_server_id));
            }
            let Some(executor) = state.executor.clone() else {
                // No executor: record an explicit capability failure, never a fake success.
                state.running.remove(&source_server_id);
                let lane = state.lanes.entry(source_server_id.clone()).or_default();
                lane.last_result = Some(LaneLastResult {
                    at: now_millis(),
                    outcome: "failed".to_string(),
                    error_code: Some("capability-unavailable".to_string()),
                });
                let document = Self::document_from_state(&state);
                let status = Self::status_from_state(&state, &source_server_id);
                drop(state);
                self.notify.notify_waiters();
                self.persist_state(&document)?;
                return Ok(status);
            };
            state.running.insert(source_server_id.clone());
            executor
        };

        let outcome = executor(source_server_id.clone()).await;
        let (outcome_name, error_code) = match outcome {
            Ok(()) => ("success".to_string(), None),
            Err(error) => {
                let sanitized = error
                    .error_code
                    .as_deref()
                    .filter(|code| PROVISIONING_ERROR_CODES.contains(code))
                    .unwrap_or("host-execution-failed")
                    .to_string();
                ("failed".to_string(), Some(sanitized))
            }
        };
        self.complete_run(&source_server_id, &outcome_name, error_code.as_deref())?;
        Ok(self.status_now(&source_server_id))
    }
}
