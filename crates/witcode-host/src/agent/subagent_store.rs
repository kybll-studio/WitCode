//! Durable task registry storage for host subagents (SPEC §8.2).
//!
//! Subagent reservations and terminal outcomes are persisted to one JSON
//! document at `{appConfigDir}/subagents/tasks.json` (schema version 1). The
//! file is a real on-disk record, not an in-memory table:
//!
//! - Every mutation is a read-modify-write under the upstream-compatible
//!   cross-process file lock (`<file>.lock/`) followed by an atomic
//!   temp-file + rename replace, so concurrent writers never observe torn
//!   JSON and a crash leaves either the previous or the next complete file.
//! - Only safe task metadata is stored (`agentId`, `taskId`, `executionId`,
//!   sessions, type/description, status, background/depth, timestamps,
//!   bounded summary and metrics). Prompts, tool arguments/outputs, provider
//!   payloads, environment variables and credentials are never written.
//! - Corrupt files, unknown schema versions, oversized files and duplicate
//!   execution ids are **fail-closed**: loading returns a structured error and
//!   the original file is left untouched (never silently overwritten or
//!   repaired). Callers surface that error instead of starting with an empty
//!   registry.
//! - On recovery, records left `running` by a previous process are explicitly
//!   settled as `interrupted` (never left `running`, never fabricated as
//!   `completed`, no automatic resume). Undelivered background notifications
//!   are intentionally not persisted, so a restarted process cannot replay
//!   stale notices into a new turn.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use witcode_storage::atomic_file::{atomic_write_text, with_file_lock, AtomicWriteOptions};
use witcode_storage::paths::WitcodePaths;

use crate::agent::subagent::{
    SubagentTaskInfo, SubagentTaskStatus, SUBAGENT_STOPPED_SUMMARY_MAX_CHARS,
};

/// Directory under `{appConfigDir}` holding subagent registry state.
pub const SUBAGENT_TASKS_DIR_NAME: &str = "subagents";
/// File name of the durable task registry document.
pub const SUBAGENT_TASKS_FILE_NAME: &str = "tasks.json";
/// Current on-disk schema version of the task registry document.
pub const SUBAGENT_TASK_STORE_SCHEMA_VERSION: u32 = 1;
/// Hard cap on the registry document size; larger files are treated as corrupt
/// so an unexpected/hostile file can never exhaust memory.
pub const MAX_SUBAGENT_TASK_STORE_BYTES: u64 = 16 * 1024 * 1024;
/// Summary recorded for tasks that were still `running` when the host stopped.
pub const SUBAGENT_INTERRUPTED_SUMMARY: &str =
    "Subagent was interrupted: the host restarted before this task settled.";

/// Path of the durable task registry for a host data root.
pub fn subagent_tasks_file(paths: &WitcodePaths) -> PathBuf {
    paths
        .app_config_dir()
        .join(SUBAGENT_TASKS_DIR_NAME)
        .join(SUBAGENT_TASKS_FILE_NAME)
}

/// Structured fail-closed error from the durable subagent task store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentStoreError {
    /// The store document exists but is not valid (bad JSON, schema mismatch,
    /// duplicate execution id, oversized file, ...). The file is left as-is.
    Corrupt { path: PathBuf, message: String },
    /// The store document declares a schema version this build cannot read.
    UnsupportedVersion { path: PathBuf, version: u32 },
    /// File-system / lock / write failure.
    Io { path: PathBuf, message: String },
    /// A mutation would violate consistency (duplicate reservation or settling
    /// an unknown / already-settled task).
    Conflict { path: PathBuf, message: String },
}

impl SubagentStoreError {
    /// Stable machine-readable code for diagnostics and tool errors.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Corrupt { .. } => "subagent_store_corrupt",
            Self::UnsupportedVersion { .. } => "subagent_store_unsupported_version",
            Self::Io { .. } => "subagent_store_io",
            Self::Conflict { .. } => "subagent_store_conflict",
        }
    }

    /// Path of the store document involved in the failure.
    pub fn path(&self) -> &Path {
        match self {
            Self::Corrupt { path, .. }
            | Self::UnsupportedVersion { path, .. }
            | Self::Io { path, .. }
            | Self::Conflict { path, .. } => path,
        }
    }
}

impl std::fmt::Display for SubagentStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupt { path, message } => {
                write!(
                    formatter,
                    "subagent task store is corrupt at {}: {message}",
                    path.display()
                )
            }
            Self::UnsupportedVersion { path, version } => write!(
                formatter,
                "subagent task store at {} uses unsupported schema version {version}",
                path.display()
            ),
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "subagent task store I/O failed at {}: {message}",
                    path.display()
                )
            }
            Self::Conflict { path, message } => {
                write!(
                    formatter,
                    "subagent task store conflict at {}: {message}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for SubagentStoreError {}

/// Strict on-disk representation of one subagent task record.
///
/// Mirrors [`SubagentTaskInfo`] but rejects unknown fields (`deny_unknown_fields`)
/// so schema drift is detected instead of silently dropped.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredSubagentTask {
    agent_id: String,
    task_id: String,
    execution_id: String,
    parent_session_id: String,
    child_session_id: String,
    root_session_id: String,
    agent_type: String,
    description: String,
    status: SubagentTaskStatus,
    background: bool,
    depth: u32,
    started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total_tool_use_count: Option<u32>,
    /// Spawn generation (SPEC §8.3). Optional so legacy schema-v1 files
    /// written before this field existed still load (`None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
}

impl StoredSubagentTask {
    fn from_info(info: &SubagentTaskInfo) -> Self {
        Self {
            agent_id: info.agent_id.clone(),
            task_id: info.task_id.clone(),
            execution_id: info.execution_id.clone(),
            parent_session_id: info.parent_session_id.clone(),
            child_session_id: info.child_session_id.clone(),
            root_session_id: info.root_session_id.clone(),
            agent_type: info.agent_type.clone(),
            description: info.description.clone(),
            status: info.status,
            background: info.background,
            depth: info.depth,
            started_at_ms: info.started_at_ms,
            ended_at_ms: info.ended_at_ms,
            parent_tool_call_id: info.parent_tool_call_id.clone(),
            summary: info.summary.clone(),
            total_duration_ms: info.total_duration_ms,
            total_tokens: info.total_tokens,
            total_tool_use_count: info.total_tool_use_count,
            generation: info.generation,
        }
    }

    fn into_info(self) -> SubagentTaskInfo {
        SubagentTaskInfo {
            agent_id: self.agent_id,
            task_id: self.task_id,
            execution_id: self.execution_id,
            parent_session_id: self.parent_session_id,
            child_session_id: self.child_session_id,
            root_session_id: self.root_session_id,
            agent_type: self.agent_type,
            description: self.description,
            status: self.status,
            background: self.background,
            depth: self.depth,
            started_at_ms: self.started_at_ms,
            ended_at_ms: self.ended_at_ms,
            parent_tool_call_id: self.parent_tool_call_id,
            summary: self.summary,
            total_duration_ms: self.total_duration_ms,
            total_tokens: self.total_tokens,
            total_tool_use_count: self.total_tool_use_count,
            generation: self.generation,
        }
    }

    fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("agentId", &self.agent_id),
            ("taskId", &self.task_id),
            ("executionId", &self.execution_id),
            ("parentSessionId", &self.parent_session_id),
            ("childSessionId", &self.child_session_id),
            ("rootSessionId", &self.root_session_id),
        ] {
            if value.trim().is_empty() {
                return Err(format!(
                    "record `{}` has an empty {field}",
                    self.execution_id
                ));
            }
        }
        if let Some(summary) = &self.summary {
            if summary.chars().count() > SUBAGENT_STOPPED_SUMMARY_MAX_CHARS {
                return Err(format!(
                    "record `{}` summary exceeds {SUBAGENT_STOPPED_SUMMARY_MAX_CHARS} chars",
                    self.execution_id
                ));
            }
        }
        if self.status.is_running() {
            if self.ended_at_ms.is_some()
                || self.summary.is_some()
                || self.total_duration_ms.is_some()
                || self.total_tokens.is_some()
                || self.total_tool_use_count.is_some()
            {
                return Err(format!(
                    "running record `{}` must not carry terminal fields",
                    self.execution_id
                ));
            }
        } else if self.ended_at_ms.is_none() {
            return Err(format!(
                "terminal record `{}` is missing endedAtMs",
                self.execution_id
            ));
        }
        Ok(())
    }
}

/// On-disk registry document (schema version 1).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredTaskFile {
    version: u32,
    tasks: Vec<StoredSubagentTask>,
}

impl StoredTaskFile {
    fn empty() -> Self {
        Self {
            version: SUBAGENT_TASK_STORE_SCHEMA_VERSION,
            tasks: Vec::new(),
        }
    }
}

/// Outcome of crash recovery over the durable registry.
#[derive(Debug, Clone, Default)]
pub(crate) struct RecoveredTasks {
    /// Every record currently in the store (interrupted + already terminal),
    /// in history order (oldest first).
    pub history: Vec<SubagentTaskInfo>,
    /// Records that were `running` and were explicitly settled as
    /// `interrupted` during recovery.
    pub interrupted: Vec<SubagentTaskInfo>,
    /// Oldest terminal records trimmed because history exceeded capacity.
    pub dropped_overflow: usize,
}

/// Durable task registry backed by one atomically replaced JSON document.
#[derive(Debug, Clone)]
pub struct SubagentTaskStore {
    path: PathBuf,
}

impl SubagentTaskStore {
    /// Store rooted at the host data directory (`{appConfigDir}/subagents`).
    pub fn for_paths(paths: &WitcodePaths) -> Self {
        Self {
            path: subagent_tasks_file(paths),
        }
    }

    /// Store at an explicit path (tests / embedders).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Path of the backing JSON document.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads and validates the current records without mutating the file.
    /// A missing file yields an empty list; corrupt files fail closed.
    pub fn load_tasks(&self) -> Result<Vec<SubagentTaskInfo>, SubagentStoreError> {
        if !self.path.exists() {
            missing_store_is_clean(&self.path)?;
            return Ok(Vec::new());
        }
        let path = self.path.clone();
        let locked = with_file_lock(&path, || Ok(read_file_locked(&path)));
        match locked {
            Ok(inner) => inner.map(|file| {
                file.tasks
                    .into_iter()
                    .map(StoredSubagentTask::into_info)
                    .collect()
            }),
            Err(error) => Err(SubagentStoreError::Io {
                path: self.path.clone(),
                message: error.to_string(),
            }),
        }
    }

    /// Persists a newly reserved `running` task. Fails closed on duplicate
    /// execution ids, corrupt files and write errors (the caller must reject
    /// the launch when this returns `Err`).
    pub(crate) fn insert_running(
        &self,
        info: &SubagentTaskInfo,
        history_capacity: usize,
    ) -> Result<(), SubagentStoreError> {
        let record = StoredSubagentTask::from_info(info);
        if !record.status.is_running() {
            return Err(SubagentStoreError::Conflict {
                path: self.path.clone(),
                message: "insert_running requires a running record".to_string(),
            });
        }
        let path = self.path.clone();
        self.update(|file| {
            if file
                .tasks
                .iter()
                .any(|task| task.execution_id == record.execution_id)
            {
                return Err(SubagentStoreError::Conflict {
                    path: path.clone(),
                    message: format!("execution `{}` is already recorded", record.execution_id),
                });
            }
            file.tasks.push(record);
            trim_terminal_tasks(&mut file.tasks, history_capacity);
            Ok(())
        })
    }

    /// Persists the terminal outcome of a running task, moving it to the
    /// newest terminal slot and trimming overflow beyond `history_capacity`.
    pub(crate) fn settle_task(
        &self,
        info: &SubagentTaskInfo,
        history_capacity: usize,
    ) -> Result<(), SubagentStoreError> {
        let record = StoredSubagentTask::from_info(info);
        if record.status.is_running() {
            return Err(SubagentStoreError::Conflict {
                path: self.path.clone(),
                message: "settle_task requires a terminal status".to_string(),
            });
        }
        let path = self.path.clone();
        self.update(|file| {
            let Some(index) = file
                .tasks
                .iter()
                .position(|task| task.execution_id == record.execution_id)
            else {
                return Err(SubagentStoreError::Conflict {
                    path: path.clone(),
                    message: format!(
                        "execution `{}` is not present in the task store",
                        record.execution_id
                    ),
                });
            };
            if !file.tasks[index].status.is_running() {
                return Err(SubagentStoreError::Conflict {
                    path: path.clone(),
                    message: format!("execution `{}` is already settled", record.execution_id),
                });
            }
            file.tasks.remove(index);
            file.tasks.push(record);
            trim_terminal_tasks(&mut file.tasks, history_capacity);
            Ok(())
        })
    }

    /// Removes running reservations that never settled into history (launch
    /// rollback, session close/release cleanup). Missing ids are ignored.
    pub(crate) fn remove_tasks(
        &self,
        execution_ids: &[String],
    ) -> Result<usize, SubagentStoreError> {
        let targets: HashSet<&str> = execution_ids
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect();
        if targets.is_empty() {
            return Ok(0);
        }
        let path = self.path.clone();
        let mut removed = 0usize;
        self.update_inner(&path, |file| {
            let before = file.tasks.len();
            file.tasks
                .retain(|task| !targets.contains(task.execution_id.as_str()));
            removed = before.saturating_sub(file.tasks.len());
            Ok(removed > 0)
        })?;
        Ok(removed)
    }

    /// Crash recovery: explicitly settles every leftover `running` record as
    /// `interrupted` (never `running`, never fabricated as `completed`), moves
    /// it to the newest terminal slot and trims overflow. The file is only
    /// rewritten when something actually changed; corrupt files fail closed
    /// and are left untouched.
    pub(crate) fn recover_interrupted(
        &self,
        now_ms: i64,
        history_capacity: usize,
    ) -> Result<RecoveredTasks, SubagentStoreError> {
        if !self.path.exists() {
            missing_store_is_clean(&self.path)?;
            return Ok(RecoveredTasks::default());
        }
        let path = self.path.clone();
        let mut recovered = RecoveredTasks::default();
        self.update_inner(&path, |file| {
            let mut interrupted_records = Vec::new();
            let mut kept = Vec::with_capacity(file.tasks.len());
            let mut changed = false;
            for mut task in file.tasks.drain(..) {
                if task.status.is_running() {
                    task.status = SubagentTaskStatus::Interrupted;
                    let ended_at_ms = now_ms.max(task.started_at_ms);
                    task.ended_at_ms = Some(ended_at_ms);
                    task.summary = Some(SUBAGENT_INTERRUPTED_SUMMARY.to_string());
                    // Actual execution time/token/tool counts are unknown after
                    // a crash: never fabricate metrics.
                    task.total_duration_ms = None;
                    task.total_tokens = None;
                    task.total_tool_use_count = None;
                    changed = true;
                    interrupted_records.push(task);
                } else {
                    kept.push(task);
                }
            }
            let interrupted: Vec<SubagentTaskInfo> = interrupted_records
                .iter()
                .cloned()
                .map(StoredSubagentTask::into_info)
                .collect();
            // Interrupted records settled last, so they are appended after
            // prior terminal history (matching in-memory push_back order).
            kept.extend(interrupted_records);
            let dropped = trim_terminal_tasks(&mut kept, history_capacity);
            if dropped > 0 {
                changed = true;
            }
            let history = kept
                .iter()
                .cloned()
                .map(StoredSubagentTask::into_info)
                .collect();
            recovered = RecoveredTasks {
                history,
                interrupted,
                dropped_overflow: dropped,
            };
            file.tasks = kept;
            Ok(changed)
        })?;
        Ok(recovered)
    }

    /// Applies one mutation: read (or empty) -> operation -> validate -> atomic
    /// write. A corrupt existing file fails closed before the operation runs
    /// so it is never silently overwritten.
    fn update<T>(
        &self,
        operation: impl FnOnce(&mut StoredTaskFile) -> Result<T, SubagentStoreError>,
    ) -> Result<T, SubagentStoreError> {
        let path = self.path.clone();
        let mut terminal_result: Option<T> = None;
        self.update_inner(&path, |file| {
            terminal_result = Some(operation(file)?);
            Ok(true)
        })?;
        Ok(terminal_result.expect("update operation always ran"))
    }

    /// Shared locked read-modify-write. `operation` returns whether the file
    /// changed; validation + atomic write only happen when it did.
    fn update_inner(
        &self,
        path: &Path,
        operation: impl FnOnce(&mut StoredTaskFile) -> Result<bool, SubagentStoreError>,
    ) -> Result<(), SubagentStoreError> {
        let locked = with_file_lock(path, || {
            let inner = (|| -> Result<(), SubagentStoreError> {
                let mut file = read_file_locked(path)?;
                let changed = operation(&mut file)?;
                if changed {
                    validate_tasks(path, &file.tasks)?;
                    write_file_locked(path, &file)?;
                }
                Ok(())
            })();
            Ok(inner)
        });
        match locked {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(SubagentStoreError::Io {
                path: self.path.clone(),
                message: error.to_string(),
            }),
        }
    }
}

/// A missing store file is valid only when its parent path is absent or a
/// directory. If the parent was replaced by a regular file the layout is
/// corrupt and startup must fail closed instead of treating it as empty.
fn missing_store_is_clean(path: &Path) -> Result<(), SubagentStoreError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    match fs::metadata(parent) {
        Ok(metadata) if !metadata.is_dir() => Err(SubagentStoreError::Corrupt {
            path: path.to_path_buf(),
            message: "store parent path is not a directory".to_string(),
        }),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SubagentStoreError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
    }
}

fn read_file_locked(path: &Path) -> Result<StoredTaskFile, SubagentStoreError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            missing_store_is_clean(path)?;
            return Ok(StoredTaskFile::empty());
        }
        Err(error) => {
            return Err(SubagentStoreError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    };
    if !metadata.is_file() {
        return Err(SubagentStoreError::Corrupt {
            path: path.to_path_buf(),
            message: "store path is not a regular file".to_string(),
        });
    }
    if metadata.len() > MAX_SUBAGENT_TASK_STORE_BYTES {
        return Err(SubagentStoreError::Corrupt {
            path: path.to_path_buf(),
            message: format!(
                "store file is {} bytes, exceeding the {MAX_SUBAGENT_TASK_STORE_BYTES} byte limit",
                metadata.len()
            ),
        });
    }
    let bytes = fs::read(path).map_err(|error| SubagentStoreError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let file: StoredTaskFile =
        serde_json::from_slice(&bytes).map_err(|error| SubagentStoreError::Corrupt {
            path: path.to_path_buf(),
            message: format!("invalid task store document: {error}"),
        })?;
    if file.version != SUBAGENT_TASK_STORE_SCHEMA_VERSION {
        return Err(SubagentStoreError::UnsupportedVersion {
            path: path.to_path_buf(),
            version: file.version,
        });
    }
    validate_tasks(path, &file.tasks)?;
    Ok(file)
}

fn validate_tasks(path: &Path, tasks: &[StoredSubagentTask]) -> Result<(), SubagentStoreError> {
    let mut seen = HashSet::with_capacity(tasks.len());
    for task in tasks {
        task.validate()
            .map_err(|message| SubagentStoreError::Corrupt {
                path: path.to_path_buf(),
                message,
            })?;
        if !seen.insert(task.execution_id.as_str()) {
            return Err(SubagentStoreError::Corrupt {
                path: path.to_path_buf(),
                message: format!("duplicate execution id `{}`", task.execution_id),
            });
        }
    }
    Ok(())
}

fn write_file_locked(path: &Path, file: &StoredTaskFile) -> Result<(), SubagentStoreError> {
    let mut content =
        serde_json::to_string_pretty(file).map_err(|error| SubagentStoreError::Corrupt {
            path: path.to_path_buf(),
            message: format!("failed to serialize task store: {error}"),
        })?;
    content.push('\n');
    // The caller already holds the cross-process file lock via
    // `with_file_lock`; nested locking on the same path would self-deadlock
    // the process-local lock.
    let options = AtomicWriteOptions {
        use_file_lock: false,
        ..AtomicWriteOptions::default()
    };
    atomic_write_text(path, &content, &options).map_err(|error| SubagentStoreError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

/// Removes the oldest terminal records beyond `capacity`, preserving the
/// relative order of the remaining records. Running records are never trimmed.
fn trim_terminal_tasks(tasks: &mut Vec<StoredSubagentTask>, capacity: usize) -> usize {
    let terminal = tasks
        .iter()
        .filter(|task| !task.status.is_running())
        .count();
    if terminal <= capacity {
        return 0;
    }
    let mut to_remove = terminal - capacity;
    let mut removed = 0usize;
    tasks.retain(|task| {
        if to_remove > 0 && !task.status.is_running() {
            to_remove -= 1;
            removed += 1;
            false
        } else {
            true
        }
    });
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::subagent::DEFAULT_SUBAGENT_HISTORY_CAPACITY;

    fn running_info(execution_id: &str, started_at_ms: i64, background: bool) -> SubagentTaskInfo {
        SubagentTaskInfo {
            agent_id: format!("agent_{execution_id}"),
            task_id: format!("task_{execution_id}"),
            execution_id: execution_id.to_string(),
            parent_session_id: "ses-parent".to_string(),
            child_session_id: format!("subagent_{execution_id}"),
            root_session_id: "ses-parent".to_string(),
            agent_type: "general-purpose".to_string(),
            description: format!("task {execution_id}"),
            status: SubagentTaskStatus::Running,
            background,
            depth: 1,
            started_at_ms,
            ended_at_ms: None,
            parent_tool_call_id: Some(format!("tc_{execution_id}")),
            summary: None,
            total_duration_ms: None,
            total_tokens: None,
            total_tool_use_count: None,
            generation: None,
        }
    }

    fn terminal_info(
        execution_id: &str,
        started_at_ms: i64,
        status: SubagentTaskStatus,
    ) -> SubagentTaskInfo {
        SubagentTaskInfo {
            status,
            ended_at_ms: Some(started_at_ms + 10),
            summary: Some("done".to_string()),
            total_duration_ms: Some(10),
            total_tokens: Some(5),
            total_tool_use_count: Some(1),
            ..running_info(execution_id, started_at_ms, true)
        }
    }

    fn temp_store() -> (tempfile::TempDir, SubagentTaskStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SubagentTaskStore::at(dir.path().join("subagents").join("tasks.json"));
        (dir, store)
    }

    #[test]
    fn persists_running_then_settles_and_reloads() {
        let (_dir, store) = temp_store();
        let running = running_info("exec-1", 100, true);
        store.insert_running(&running, 200).expect("insert");
        let loaded = store.load_tasks().expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].status, SubagentTaskStatus::Running);

        let settled = terminal_info("exec-1", 100, SubagentTaskStatus::Completed);
        store.settle_task(&settled, 200).expect("settle");
        let loaded = store.load_tasks().expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].status, SubagentTaskStatus::Completed);
        assert_eq!(loaded[0].ended_at_ms, Some(110));
        assert_eq!(loaded[0].summary.as_deref(), Some("done"));
    }

    #[test]
    fn duplicate_insert_and_double_settle_fail_closed_without_overwrite() {
        let (_dir, store) = temp_store();
        store
            .insert_running(&running_info("exec-1", 100, false), 200)
            .expect("insert");
        let duplicate = store
            .insert_running(&running_info("exec-1", 200, false), 200)
            .expect_err("duplicate must fail");
        assert_eq!(duplicate.code(), "subagent_store_conflict");
        let loaded = store.load_tasks().expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].started_at_ms, 100, "existing record must be kept");

        store
            .settle_task(
                &terminal_info("exec-1", 100, SubagentTaskStatus::Failed),
                200,
            )
            .expect("settle");
        let again = store
            .settle_task(
                &terminal_info("exec-1", 100, SubagentTaskStatus::Completed),
                200,
            )
            .expect_err("second settle must fail");
        assert_eq!(again.code(), "subagent_store_conflict");
        assert_eq!(
            store.load_tasks().expect("load")[0].status,
            SubagentTaskStatus::Failed
        );
    }

    #[test]
    fn recovery_settles_running_as_interrupted_and_never_fabricates_metrics() {
        let (_dir, store) = temp_store();
        store
            .insert_running(&running_info("exec-run", 1_000, true), 200)
            .expect("insert running");
        store
            .settle_task(
                &terminal_info("exec-done", 900, SubagentTaskStatus::Completed),
                200,
            )
            .expect_err("no record yet");
        store
            .insert_running(&running_info("exec-done", 900, false), 200)
            .expect("insert done");
        store
            .settle_task(
                &terminal_info("exec-done", 900, SubagentTaskStatus::Completed),
                200,
            )
            .expect("settle done");

        let recovered = store.recover_interrupted(5_000, 200).expect("recover");
        assert_eq!(recovered.interrupted.len(), 1);
        let interrupted = &recovered.interrupted[0];
        assert_eq!(interrupted.execution_id, "exec-run");
        assert_eq!(interrupted.status, SubagentTaskStatus::Interrupted);
        assert!(interrupted.status != SubagentTaskStatus::Running);
        assert_eq!(interrupted.ended_at_ms, Some(5_000));
        assert_eq!(
            interrupted.summary.as_deref(),
            Some(SUBAGENT_INTERRUPTED_SUMMARY)
        );
        assert_eq!(interrupted.total_duration_ms, None);
        assert_eq!(interrupted.total_tokens, None);
        assert_eq!(interrupted.total_tool_use_count, None);
        assert_eq!(recovered.history.len(), 2);

        let loaded = store.load_tasks().expect("load");
        assert!(loaded
            .iter()
            .all(|task| task.status != SubagentTaskStatus::Running));
        let interrupted_loaded = loaded
            .iter()
            .find(|task| task.execution_id == "exec-run")
            .expect("interrupted record");
        assert_eq!(interrupted_loaded.status, SubagentTaskStatus::Interrupted);

        // A second recovery is idempotent and reports no new interruptions.
        let second = store
            .recover_interrupted(6_000, 200)
            .expect("recover again");
        assert!(second.interrupted.is_empty());
        assert_eq!(second.history.len(), 2);
        assert_eq!(
            second
                .history
                .iter()
                .find(|task| task.execution_id == "exec-run")
                .map(|task| task.ended_at_ms),
            Some(Some(5_000))
        );
    }

    #[test]
    fn legacy_v1_record_without_generation_still_loads() {
        let (_dir, store) = temp_store();
        let path = store.path().to_path_buf();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Exact pre-generation schema-v1 shape: no `generation` key.
        let legacy = br#"{"version":1,"tasks":[
            {"agentId":"agent_legacy","taskId":"task_legacy","executionId":"exec_legacy","parentSessionId":"p","childSessionId":"c","rootSessionId":"p","agentType":"g","description":"d","status":"running","background":false,"depth":1,"startedAtMs":1}
        ]}"#;
        std::fs::write(&path, legacy).unwrap();

        let loaded = store.load_tasks().expect("legacy file must still parse");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].execution_id, "exec_legacy");
        assert_eq!(loaded[0].generation, None);
        assert_eq!(std::fs::read(&path).unwrap(), legacy);
    }

    #[test]
    fn generation_roundtrips_through_running_and_terminal_records() {
        let (_dir, store) = temp_store();
        let running = SubagentTaskInfo {
            generation: Some(7),
            ..running_info("exec-gen", 100, true)
        };
        store.insert_running(&running, 200).expect("insert");
        let raw = std::fs::read_to_string(store.path()).expect("store file");
        assert!(raw.contains("\"generation\": 7"), "stored json: {raw}");
        assert_eq!(
            store.load_tasks().expect("load")[0].generation,
            Some(7),
            "running generation must roundtrip"
        );

        let settled = SubagentTaskInfo {
            generation: Some(7),
            ..terminal_info("exec-gen", 100, SubagentTaskStatus::Completed)
        };
        store.settle_task(&settled, 200).expect("settle");
        let loaded = store.load_tasks().expect("load");
        assert_eq!(loaded[0].status, SubagentTaskStatus::Completed);
        assert_eq!(loaded[0].generation, Some(7));

        // Records without a generation still serialize without the key.
        let without_generation = SubagentTaskInfo {
            generation: None,
            ..terminal_info("exec-none", 200, SubagentTaskStatus::Completed)
        };
        store
            .insert_running(&running_info("exec-none", 200, true), 200)
            .expect("insert none");
        store
            .settle_task(&without_generation, 200)
            .expect("settle none");
        let raw = std::fs::read_to_string(store.path()).expect("store file");
        assert!(
            !raw.contains("\"generation\": null"),
            "absent generation must be omitted: {raw}"
        );
    }

    #[test]
    fn corrupt_store_fails_closed_and_is_left_untouched() {
        let (dir, store) = temp_store();
        let path = store.path().to_path_buf();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let corrupt = b"{ not valid json";
        std::fs::write(&path, corrupt).unwrap();

        let error = store.load_tasks().expect_err("corrupt load must fail");
        assert_eq!(error.code(), "subagent_store_corrupt");
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);

        let insert_error = store
            .insert_running(&running_info("exec-1", 100, false), 200)
            .expect_err("insert on corrupt store must fail closed");
        assert_eq!(insert_error.code(), "subagent_store_corrupt");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            corrupt,
            "corrupt file must not be overwritten"
        );

        let recover_error = store
            .recover_interrupted(5_000, 200)
            .expect_err("recover must fail");
        assert_eq!(recover_error.code(), "subagent_store_corrupt");
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);

        let _ = dir;
    }

    #[test]
    fn unsupported_version_and_duplicate_ids_are_corrupt_or_version_errors() {
        let (_dir, store) = temp_store();
        let path = store.path().to_path_buf();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, br#"{"version":2,"tasks":[]}"#).unwrap();
        let error = store.load_tasks().expect_err("unsupported version");
        assert_eq!(error.code(), "subagent_store_unsupported_version");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            br#"{"version":2,"tasks":[]}"#
        );

        let duplicate = br#"{"version":1,"tasks":[
            {"agentId":"a","taskId":"t","executionId":"e","parentSessionId":"p","childSessionId":"c","rootSessionId":"p","agentType":"g","description":"d","status":"running","background":false,"depth":1,"startedAtMs":1},
            {"agentId":"a2","taskId":"t2","executionId":"e","parentSessionId":"p","childSessionId":"c2","rootSessionId":"p","agentType":"g","description":"d","status":"running","background":false,"depth":1,"startedAtMs":2}
        ]}"#;
        std::fs::write(&path, duplicate).unwrap();
        let error = store.load_tasks().expect_err("duplicate ids");
        assert_eq!(error.code(), "subagent_store_corrupt");
    }

    #[test]
    fn history_capacity_trims_oldest_terminal_records_only() {
        let (_dir, store) = temp_store();
        store
            .insert_running(&running_info("exec-run", 10, false), 2)
            .expect("running");
        for (index, started) in [(0usize, 1i64), (1, 2), (2, 3)] {
            let id = format!("exec-{index}");
            store
                .insert_running(&running_info(&id, started, true), 2)
                .expect("insert");
            store
                .settle_task(
                    &terminal_info(&id, started, SubagentTaskStatus::Completed),
                    2,
                )
                .expect("settle");
        }
        let loaded = store.load_tasks().expect("load");
        let ids: Vec<&str> = loaded
            .iter()
            .map(|task| task.execution_id.as_str())
            .collect();
        assert!(
            ids.contains(&"exec-run"),
            "running record must not be trimmed"
        );
        assert_eq!(
            ids.iter().filter(|id| **id != "exec-run").count(),
            2,
            "terminal history is capped at capacity"
        );
        assert!(!ids.contains(&"exec-0"), "oldest terminal trimmed");
        assert!(ids.contains(&"exec-1"));
        assert!(ids.contains(&"exec-2"));
        assert_eq!(DEFAULT_SUBAGENT_HISTORY_CAPACITY, 200);
    }

    #[test]
    fn parent_path_replaced_by_file_fails_closed_on_load_and_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let parent = dir.path().join("subagents");
        std::fs::write(&parent, b"not a directory").unwrap();
        let store = SubagentTaskStore::at(parent.join("tasks.json"));

        let load_error = store.load_tasks().expect_err("load must fail closed");
        assert_eq!(load_error.code(), "subagent_store_corrupt");
        let recover_error = store
            .recover_interrupted(5_000, 200)
            .expect_err("recovery must fail closed");
        assert_eq!(recover_error.code(), "subagent_store_corrupt");
        assert_eq!(std::fs::read(&parent).unwrap(), b"not a directory".to_vec());
    }
}
