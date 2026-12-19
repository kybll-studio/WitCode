//! Project data measurement and deletion port.
//!
//! Implements the local side of `ProjectDataPort` (upstream
//! `packages/services/src/project/data/project-data-port.ts` + CLI session data
//! storage): session files under the CLI storage root, project memory folders,
//! git checkpoint directories and CLI session database rows.
//!
//! Safety: every removed path is derived from a deterministic hashed name under a
//! managed data root and is re-validated before deletion. Workspace source
//! directories are never deletion targets, symlinks are never followed, and any
//! attempt to escape the managed root is rejected with
//! `session-data.memory-outside-storage` / `session-data.symlink-root`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};
use witcode_storage::paths::WitcodePaths;

use crate::error::{plain, ProjectResult};
use crate::paths::{
    checkpoint_folder, hex_lower, normalize_absolute_path, path_to_string, project_memory_folder,
};

const SESSION_DIRECTORY_ROOTS: [&str; 4] = ["artifacts", "exec", "agents", "sessions"];
const MODEL_IO_DIRECTORIES: [&str; 2] = ["debug", "rollout"];
const OWNED_CHILD_TASK_TYPES: [&str; 4] = [
    "selection_side_chat",
    "workflow_child",
    "subagent_child",
    "nested_workflow_child",
];

#[derive(Debug, Clone)]
pub struct ProjectDataSession {
    pub session_id: String,
    pub workspace_path: String,
}

#[derive(Debug, Clone)]
pub struct MeasuredSession {
    pub session_id: String,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct KeptSession {
    pub session_id: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct MeasuredDirectory {
    pub path: String,
    pub memory_bytes: u64,
    pub checkpoint_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct MeasureOutput {
    pub sessions: Vec<MeasuredSession>,
    pub directories: Vec<MeasuredDirectory>,
}

#[derive(Debug, Clone, Default)]
pub struct PurgeSessionsOutput {
    pub deleted: Vec<MeasuredSession>,
    pub kept: Vec<KeptSession>,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PurgeDirectoriesOutput {
    pub bytes: u64,
    pub failed: Vec<String>,
}

/// Side-effect port for project data measurement/purge (injectable for tests).
pub trait ProjectDataPort: Send + Sync {
    fn measure(
        &self,
        sessions: &[ProjectDataSession],
        directories: &[String],
    ) -> ProjectResult<MeasureOutput>;
    fn purge_sessions(&self, sessions: &[ProjectDataSession])
        -> ProjectResult<PurgeSessionsOutput>;
    fn purge_directories(&self, directories: &[String]) -> ProjectResult<PurgeDirectoriesOutput>;
    /// Builds an archived-session deletion preview.
    fn preview_session_deletion(
        &self,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
    ) -> ProjectResult<SessionDeletionPreview>;
    /// Executes an archived-session deletion against the CLI session database/files.
    fn execute_session_deletion(
        &self,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        expected_revision: &str,
        operation_id: &str,
    ) -> ProjectResult<SessionDeletionResult>;
}

// ── Path safety ───────────────────────────────────────────────────────────────

/// Validates that `target` is a direct child of `root` (lexically normalized,
/// absolute, non-empty file name). Used before any recursive deletion so a
/// crafted path can never escape the managed data root.
pub fn validate_managed_child(root: &Path, target: &Path) -> ProjectResult<()> {
    let root = witcode_storage::paths::resolve_lexical_path(root);
    let target = witcode_storage::paths::resolve_lexical_path(target);
    if target == root || target.parent() != Some(root.as_path()) {
        return Err(plain("session-data.memory-outside-storage"));
    }
    if target.file_name().and_then(|name| name.to_str()).is_none() {
        return Err(plain("session-data.memory-outside-storage"));
    }
    Ok(())
}

/// Rejects a symlink at `path` (missing paths are fine).
pub fn reject_symlink(path: &Path) -> ProjectResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(plain("session-data.symlink-root")),
        _ => Ok(()),
    }
}

/// Measures a path without following symlinks (upstream `measurePath`).
fn measure_path(path: &Path) -> ProjectResult<u64> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(plain(format!(
                "Failed to stat {}: {error}",
                path_to_string(path)
            )))
        }
    };
    if meta.file_type().is_symlink() {
        return Ok(0);
    }
    if meta.is_file() {
        return Ok(meta.len());
    }
    if !meta.is_dir() {
        return Ok(0);
    }
    let mut total = 0u64;
    let entries = fs::read_dir(path)
        .map_err(|error| plain(format!("Failed to read {}: {error}", path_to_string(path))))?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            plain(format!(
                "Failed to enumerate {}: {error}",
                path_to_string(path)
            ))
        })?;
        total += measure_path(&entry.path())?;
    }
    Ok(total)
}

/// Removes a path without following symlinks; returns measured bytes removed.
fn remove_path_safe(path: &Path) -> ProjectResult<u64> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(plain(format!(
                "Failed to stat {}: {error}",
                path_to_string(path)
            )))
        }
    };
    if meta.file_type().is_symlink() {
        // Remove the link itself only.
        remove_link(path)?;
        return Ok(0);
    }
    if meta.is_file() {
        let bytes = meta.len();
        fs::remove_file(path).map_err(|error| {
            plain(format!(
                "Failed to remove {}: {error}",
                path_to_string(path)
            ))
        })?;
        return Ok(bytes);
    }
    if !meta.is_dir() {
        return Ok(0);
    }
    let mut bytes = 0u64;
    let entries = fs::read_dir(path)
        .map_err(|error| plain(format!("Failed to read {}: {error}", path_to_string(path))))?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            plain(format!(
                "Failed to enumerate {}: {error}",
                path_to_string(path)
            ))
        })?;
        bytes += remove_path_safe(&entry.path())?;
    }
    fs::remove_dir(path).map_err(|error| {
        plain(format!(
            "Failed to remove {}: {error}",
            path_to_string(path)
        ))
    })?;
    Ok(bytes)
}

fn remove_link(path: &Path) -> ProjectResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(file_error) => match fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(_) => Err(plain(format!(
                "Failed to remove link {}: {file_error}",
                path_to_string(path)
            ))),
        },
    }
}

// ── Local port ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SessionDataFile {
    pub name: String,
    pub relative_path: String,
    pub kind: String,
    pub bytes: u64,
}

pub struct LocalProjectDataPort {
    paths: WitcodePaths,
    owner_id: String,
}

impl LocalProjectDataPort {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            owner_id: "witcode-project-host".to_owned(),
        }
    }

    pub fn with_owner_id(mut self, owner_id: impl Into<String>) -> Self {
        self.owner_id = owner_id.into();
        self
    }

    pub fn cli_storage_root(&self) -> PathBuf {
        self.paths.cli_storage_root()
    }

    pub fn checkpoint_root(&self) -> PathBuf {
        self.paths.app_config_dir().join("checkpoints")
    }

    pub fn memory_projects_root(&self) -> PathBuf {
        self.paths
            .cli_storage_root()
            .join("memories")
            .join("projects")
    }

    fn session_db_path(&self) -> PathBuf {
        self.paths.cli_db_file()
    }

    fn session_paths(&self, session_id: &str) -> ProjectResult<Vec<PathBuf>> {
        if !is_safe_session_id(session_id) {
            return Err(plain("session-data.invalid-session-id"));
        }
        let root = self.paths.cli_storage_root();
        let mut paths = Vec::new();
        for category in SESSION_DIRECTORY_ROOTS {
            paths.push(root.join(category).join(session_id));
        }
        for category in MODEL_IO_DIRECTORIES {
            paths.push(
                root.join(category)
                    .join(format!("model-io-{session_id}.jsonl")),
            );
        }
        Ok(paths)
    }

    fn validate_session_path_ancestors(&self, session_id: &str) -> ProjectResult<()> {
        let root = self.paths.cli_storage_root();
        reject_symlink(&root)?;
        for category in SESSION_DIRECTORY_ROOTS
            .iter()
            .chain(MODEL_IO_DIRECTORIES.iter())
        {
            reject_symlink(&root.join(category))?;
        }
        let _ = session_id;
        Ok(())
    }

    /// Lists files belonging to a session (artifact + record kinds).
    pub fn list_session_files(&self, session_id: &str) -> ProjectResult<Vec<SessionDataFile>> {
        self.validate_session_path_ancestors(session_id)?;
        let root = self.paths.cli_storage_root();
        let paths = self.session_paths(session_id)?;
        let artifact_path = root.join("artifacts").join(session_id);
        let mut result = Vec::new();
        for path in paths {
            let kind = if path == artifact_path {
                "artifact"
            } else {
                "record"
            };
            // Category directory symlink guard (also covers missing parents).
            if let Some(parent) = path.parent() {
                reject_symlink(parent)?;
            }
            self.walk_session_path(&root, &path, kind, &mut result)?;
        }
        result.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        Ok(result)
    }

    fn walk_session_path(
        &self,
        root: &Path,
        current: &Path,
        kind: &str,
        out: &mut Vec<SessionDataFile>,
    ) -> ProjectResult<()> {
        let meta = match fs::symlink_metadata(current) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(plain(format!(
                    "Failed to stat {}: {error}",
                    path_to_string(current)
                )))
            }
        };
        let relative_path = current
            .strip_prefix(root)
            .map(path_to_string)
            .unwrap_or_else(|_| path_to_string(current));
        let name = current
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if meta.file_type().is_symlink() {
            out.push(SessionDataFile {
                name,
                relative_path,
                kind: kind.to_owned(),
                bytes: 0,
            });
            return Ok(());
        }
        if meta.is_dir() {
            let entries = fs::read_dir(current).map_err(|error| {
                plain(format!(
                    "Failed to read {}: {error}",
                    path_to_string(current)
                ))
            })?;
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|error| {
                    plain(format!(
                        "Failed to enumerate {}: {error}",
                        path_to_string(current)
                    ))
                })?;
                names.push(entry.file_name());
            }
            names.sort();
            for child in names {
                self.walk_session_path(root, &current.join(child), kind, out)?;
            }
            return Ok(());
        }
        out.push(SessionDataFile {
            name,
            relative_path,
            kind: kind.to_owned(),
            bytes: meta.len(),
        });
        Ok(())
    }

    pub fn measure_session(&self, session_id: &str) -> ProjectResult<u64> {
        self.validate_session_path_ancestors(session_id)?;
        let mut total = 0u64;
        for path in self.session_paths(session_id)? {
            total += measure_path(&path)?;
        }
        Ok(total)
    }

    /// Removes a session's files. With retained artifact ids, matching artifact
    /// files are kept while every other file/directory is removed.
    pub fn remove_session(&self, session_id: &str, retained: &[String]) -> ProjectResult<u64> {
        self.validate_session_path_ancestors(session_id)?;
        let paths = self.session_paths(session_id)?;
        let manifest = self.list_session_files(session_id)?;
        if retained.is_empty() {
            let mut bytes = 0u64;
            for path in &paths {
                bytes += remove_path_safe(path)?;
            }
            return Ok(bytes);
        }
        let root = self.paths.cli_storage_root();
        let mut bytes = 0u64;
        for file in &manifest {
            let keep = file.kind == "artifact"
                && retained
                    .iter()
                    .any(|id| !id.is_empty() && file.name.contains(id));
            if keep {
                continue;
            }
            let target = root.join(&file.relative_path);
            // The manifest path came from walking the managed roots; validate it
            // stays under the CLI storage root before deleting.
            validate_inside_root(&root, &target)?;
            bytes += remove_path_safe(&target)?;
        }
        for path in paths.iter().skip(1) {
            bytes += remove_path_safe(path)?;
        }
        Ok(bytes)
    }

    fn memory_folder(&self, workspace_path: &str) -> ProjectResult<PathBuf> {
        let normalized = normalize_absolute_path(workspace_path)?;
        let folder = project_memory_folder(&normalized, None);
        let root = self.memory_projects_root();
        self.validate_memory_ancestors(&root)?;
        let target = root.join(&folder);
        validate_managed_child(&root, &target)?;
        Ok(target)
    }

    fn validate_memory_ancestors(&self, projects_root: &Path) -> ProjectResult<()> {
        let cli_root = self.paths.cli_storage_root();
        let memories = cli_root.join("memories");
        reject_symlink(&cli_root)?;
        reject_symlink(&memories)?;
        reject_symlink(projects_root)?;
        Ok(())
    }

    pub fn measure_memory(&self, workspace_path: &str) -> ProjectResult<u64> {
        let folder = self.memory_folder(workspace_path)?;
        measure_path(&folder.join("memory"))
    }

    pub fn remove_memory(&self, workspace_path: &str) -> ProjectResult<u64> {
        let folder = self.memory_folder(workspace_path)?;
        remove_path_safe(&folder)
    }

    fn checkpoint_target(&self, workspace_path: &str) -> ProjectResult<PathBuf> {
        let normalized = normalize_absolute_path(workspace_path)?;
        let root = self.checkpoint_root();
        reject_symlink(&self.paths.app_config_dir())?;
        reject_symlink(&root)?;
        let target = root.join(checkpoint_folder(&normalized));
        validate_managed_child(&root, &target)?;
        Ok(target)
    }

    pub fn measure_checkpoint(&self, workspace_path: &str) -> ProjectResult<u64> {
        measure_path(&self.checkpoint_target(workspace_path)?)
    }

    pub fn remove_checkpoint(&self, workspace_path: &str) -> ProjectResult<u64> {
        remove_path_safe(&self.checkpoint_target(workspace_path)?)
    }

    // ── Session database helpers ──────────────────────────────────────────

    fn open_session_db(&self, write: bool) -> ProjectResult<Option<Connection>> {
        let path = self.session_db_path();
        if !path.exists() {
            return Ok(None);
        }
        let flags = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
        };
        let conn = Connection::open_with_flags(&path, flags)
            .map_err(|error| plain(format!("Unable to open session database: {error}")))?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(5_000));
        if write {
            let _ = conn.execute_batch("PRAGMA foreign_keys = ON");
        }
        Ok(Some(conn))
    }

    fn owned_session_tree(conn: &Connection, root: &str) -> Vec<String> {
        let exists: Option<i64> = conn
            .query_row("SELECT 1 FROM session WHERE id=?", params![root], |row| {
                row.get(0)
            })
            .optional()
            .unwrap_or(None);
        if exists.is_none() {
            return Vec::new();
        }
        let placeholders = OWNED_CHILD_TASK_TYPES
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id FROM session WHERE parent_id=? AND task_type IN ({placeholders}) UNION SELECT child_session_id AS id FROM session_task_link WHERE parent_session_id=?"
        );
        let mut seen: HashSet<String> = HashSet::new();
        let mut order: Vec<String> = Vec::new();
        let mut queue: Vec<String> = vec![root.to_owned()];
        seen.insert(root.to_owned());
        order.push(root.to_owned());
        while !queue.is_empty() {
            let current = queue.remove(0);
            let mut stmt = match conn.prepare(&sql) {
                Ok(stmt) => stmt,
                Err(_) => continue,
            };
            let mut values: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(current.clone())];
            for kind in OWNED_CHILD_TASK_TYPES {
                values.push(rusqlite::types::Value::Text(kind.to_owned()));
            }
            values.push(rusqlite::types::Value::Text(current.clone()));
            let rows = stmt.query_map(rusqlite::params_from_iter(values.iter()), |row| {
                row.get::<_, String>(0)
            });
            let Ok(rows) = rows else {
                continue;
            };
            for row in rows.flatten() {
                if seen.insert(row.clone()) {
                    order.push(row.clone());
                    queue.push(row);
                }
            }
        }
        order
    }

    fn session_trees_for_roots(
        conn: &Connection,
        roots: &[ProjectDataSession],
    ) -> Vec<(String, Vec<String>)> {
        roots
            .iter()
            .map(|root| {
                let ids = Self::owned_session_tree(conn, &root.session_id);
                (root.session_id.clone(), ids)
            })
            .collect()
    }

    fn artifact_referrers(
        conn: &Connection,
        targets: &HashSet<String>,
    ) -> HashMap<String, HashSet<String>> {
        let mut result: HashMap<String, HashSet<String>> = HashMap::new();
        if targets.is_empty() {
            return result;
        }
        let queries = artifact_reference_queries();
        for sql in queries {
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            }) else {
                continue;
            };
            for row in rows.flatten() {
                let (referrer, body) = row;
                let Some(body) = body else {
                    continue;
                };
                for (target_session, _artifact) in parse_artifact_uris(&body) {
                    if target_session == referrer || !targets.contains(&target_session) {
                        continue;
                    }
                    result
                        .entry(target_session)
                        .or_default()
                        .insert(referrer.clone());
                }
            }
        }
        result
    }

    fn inspect_deletion(
        &self,
        conn: &Connection,
        session_id: &str,
        scan_artifact_references: bool,
    ) -> ProjectResult<SessionDeletionSnapshot> {
        if !is_safe_session_id(session_id) {
            return Err(plain("session-data.invalid-session-id"));
        }
        let mut stmt = conn
            .prepare("SELECT session_id,retained_artifacts,state FROM session_purge WHERE root_id=? ORDER BY session_id")
            .map_err(|error| plain(format!("Unable to inspect session deletion: {error}")))?;
        let receipt_rows: Vec<ReceiptRow> = stmt
            .query_map(params![session_id], |row| {
                Ok(ReceiptRow {
                    session_id: row.get(0)?,
                    retained_artifacts: row.get(1)?,
                    state: row.get(2)?,
                })
            })
            .map_err(|error| plain(format!("Unable to inspect session deletion: {error}")))?
            .filter_map(Result::ok)
            .collect();
        let has_receipt = !receipt_rows.is_empty();
        let ids: Vec<String> = if has_receipt {
            receipt_rows
                .iter()
                .map(|row| row.session_id.clone())
                .collect()
        } else {
            Self::owned_session_tree(conn, session_id)
        };
        let inside: HashSet<String> = ids.iter().cloned().collect();
        let retained_in_receipt = receipt_rows.iter().any(|row| {
            parsed_retained(&row.retained_artifacts)
                .map(|items| !items.is_empty())
                .unwrap_or(false)
        });
        let scan = scan_artifact_references || retained_in_receipt;

        // Forks: visible sessions whose parent is in this owned tree but which are not owned.
        let mut forks: Vec<ForkRef> = Vec::new();
        if let Ok(mut fork_stmt) = conn.prepare(
            "SELECT id,title,parent_id FROM session WHERE time_deleted IS NULL ORDER BY id",
        ) {
            if let Ok(rows) = fork_stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            }) {
                for (id, title, parent_id) in rows.flatten() {
                    let Some(parent_id) = parent_id else {
                        continue;
                    };
                    if inside.contains(&parent_id) && !inside.contains(&id) {
                        forks.push(ForkRef {
                            session_id: id,
                            title,
                        });
                    }
                }
            }
        }
        forks.sort_by(|left, right| left.session_id.cmp(&right.session_id));

        let mut references: Vec<ReferenceRef> = Vec::new();
        if scan && !inside.is_empty() {
            let mut reference_sets: HashMap<(String, String), HashSet<String>> = HashMap::new();
            let titles: HashMap<String, String> = load_session_titles(conn);
            for (referrer_session, body) in iter_artifact_reference_bodies(conn) {
                for (target_session, artifact_id) in parse_artifact_uris(&body) {
                    if !inside.contains(&target_session) || inside.contains(&referrer_session) {
                        continue;
                    }
                    reference_sets
                        .entry((target_session, artifact_id))
                        .or_default()
                        .insert(referrer_session.clone());
                }
            }
            for ((target_session, artifact_id), referrers) in reference_sets {
                let mut referrers: Vec<ReferrerRef> = referrers
                    .into_iter()
                    .map(|session_id| ReferrerRef {
                        title: titles.get(&session_id).cloned().unwrap_or_default(),
                        session_id,
                    })
                    .collect();
                referrers.sort_by(|left, right| left.session_id.cmp(&right.session_id));
                references.push(ReferenceRef {
                    session_id: target_session,
                    artifact_id,
                    referrers,
                });
            }
        }
        for row in &receipt_rows {
            if let Ok(retained) = parsed_retained(&row.retained_artifacts) {
                for artifact_id in retained {
                    if references.iter().any(|entry| {
                        entry.session_id == row.session_id && entry.artifact_id == artifact_id
                    }) {
                        continue;
                    }
                    references.push(ReferenceRef {
                        session_id: row.session_id.clone(),
                        artifact_id,
                        referrers: Vec::new(),
                    });
                }
            }
        }
        references.sort_by(|left, right| {
            format!("{}/{}", left.session_id, left.artifact_id)
                .cmp(&format!("{}/{}", right.session_id, right.artifact_id))
        });

        let mut local_runtime_ids = Vec::new();
        let mut foreign_runtime = false;
        if !inside.is_empty() {
            if let Ok(mut presence_stmt) =
                conn.prepare("SELECT session_id,owner_id,process_id FROM session_runtime_presence")
            {
                if let Ok(rows) = presence_stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                }) {
                    for (session_id, owner_id, _process_id) in rows.flatten() {
                        if !inside.contains(&session_id) {
                            continue;
                        }
                        if owner_id == self.owner_id {
                            local_runtime_ids.push(session_id);
                        } else {
                            // A foreign owner process cannot be probed without a platform
                            // dependency; fail closed and treat it as alive.
                            foreign_runtime = true;
                        }
                    }
                }
            }
        }
        local_runtime_ids.sort();

        let mut pending_work = false;
        if !has_receipt && !ids.is_empty() {
            for id in &ids {
                let admitted: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM session_input WHERE session_id=? AND status='admitted' LIMIT 1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()
                    .unwrap_or(None);
                let active: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM session_target WHERE session_id=? AND status='active' LIMIT 1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()
                    .unwrap_or(None);
                if admitted.is_some() || active.is_some() {
                    pending_work = true;
                    break;
                }
            }
        }

        let mut facts: Vec<Json> = Vec::new();
        for id in &ids {
            let fact: Option<(String, Option<i64>, Option<i64>)> = conn
                .query_row(
                    "SELECT id,time_updated,time_deleted FROM session WHERE id=?",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .unwrap_or(None);
            match fact {
                Some((id, time_updated, time_deleted)) => {
                    facts.push(json!({
                        "id": id,
                        "time_updated": time_updated,
                        "time_deleted": time_deleted,
                    }));
                }
                None => facts.push(Json::Null),
            }
        }

        let purge_workspace = conn
            .query_row(
                "SELECT workspace_path,workspace_identity,owner_project_path FROM session_purge WHERE session_id=?",
                params![session_id],
                |row| {
                    Ok(WorkspaceFact {
                        path: row.get(0)?,
                        identity: row.get(1)?,
                        owner: row.get(2)?,
                    })
                },
            )
            .optional()
            .unwrap_or(None);
        let session_workspace = conn
            .query_row(
                "SELECT directory,workspace_id,owner_project_path FROM session WHERE id=?",
                params![session_id],
                |row| {
                    Ok(WorkspaceFact {
                        path: row.get(0)?,
                        identity: row.get(1)?,
                        owner: row.get(2)?,
                    })
                },
            )
            .optional()
            .unwrap_or(None);
        let workspace = purge_workspace.or(session_workspace);

        let revision_payload = json!({
            "ids": ids,
            "facts": facts,
            "forks": forks,
            "references": references,
            "pendingWork": pending_work,
            "workspace": workspace,
        });
        let revision = sha256_hex(&serde_json::to_string(&revision_payload).unwrap_or_default());

        Ok(SessionDeletionSnapshot {
            owner_project_path: workspace.as_ref().and_then(|fact| fact.owner.clone()),
            workspace_path: workspace.as_ref().and_then(|fact| fact.path.clone()),
            workspace_identity: workspace.as_ref().and_then(|fact| fact.identity.clone()),
            revision,
            session_ids: ids,
            forks,
            references,
            foreign_runtime,
            local_runtime_ids,
            pending_work,
            deleting: receipt_rows.iter().any(|row| row.state == "deleting"),
            completed: has_receipt && receipt_rows.iter().all(|row| row.state == "deleted"),
        })
    }

    fn build_preview(
        &self,
        session_id: &str,
        snapshot: &SessionDeletionSnapshot,
        files: &[(String, SessionDataFile)],
    ) -> ProjectResult<SessionDeletionPreview> {
        let mut retained_artifacts = Vec::new();
        for reference in &snapshot.references {
            let matched: Vec<&SessionDataFile> = files
                .iter()
                .filter(|(owner, file)| {
                    owner == &reference.session_id
                        && file.kind == "artifact"
                        && !reference.artifact_id.is_empty()
                        && file.name.contains(&reference.artifact_id)
                })
                .map(|(_, file)| file)
                .collect();
            if matched.is_empty() {
                retained_artifacts.push(RetainedArtifact {
                    session_id: reference.session_id.clone(),
                    artifact_id: reference.artifact_id.clone(),
                    file_name: reference.artifact_id.clone(),
                    referrers: reference.referrers.clone(),
                });
            } else {
                for file in matched {
                    retained_artifacts.push(RetainedArtifact {
                        session_id: reference.session_id.clone(),
                        artifact_id: reference.artifact_id.clone(),
                        file_name: file.name.clone(),
                        referrers: reference.referrers.clone(),
                    });
                }
            }
        }
        let blocked_reason = if snapshot.foreign_runtime {
            Some("in-use".to_owned())
        } else if snapshot.pending_work {
            Some("running".to_owned())
        } else if snapshot.session_ids.is_empty() {
            Some("not-found".to_owned())
        } else {
            None
        };
        let file_keys: Vec<Json> = files
            .iter()
            .map(|(_, file)| json!([file.relative_path, file.bytes]))
            .collect();
        let outer_payload = json!([snapshot.revision, file_keys, blocked_reason]);
        let revision = sha256_hex(&serde_json::to_string(&outer_payload).unwrap_or_default());
        let deleted_files = files
            .iter()
            .filter(|(owner, file)| {
                !(file.kind == "artifact"
                    && retained_artifacts.iter().any(|ref_artifact| {
                        &ref_artifact.session_id == owner && ref_artifact.file_name == file.name
                    }))
            })
            .count();
        Ok(SessionDeletionPreview {
            session_id: session_id.to_owned(),
            revision,
            session_ids: snapshot.session_ids.clone(),
            forks: snapshot.forks.clone(),
            retained_artifacts,
            deleted_files,
            blocked_reason,
            incomplete: snapshot.deleting,
            completed: snapshot.completed,
        })
    }

    fn list_files_for_tree(
        &self,
        snapshot: &SessionDeletionSnapshot,
    ) -> ProjectResult<Vec<(String, SessionDataFile)>> {
        let mut files = Vec::new();
        for id in &snapshot.session_ids {
            for file in self.list_session_files(id)? {
                files.push((id.clone(), file));
            }
        }
        Ok(files)
    }

    fn verify_deletion_owner(
        &self,
        snapshot: &SessionDeletionSnapshot,
        workspace_path: &str,
        workspace_identity: Option<&str>,
    ) -> ProjectResult<()> {
        let mismatch = || plain("session-data.identity-mismatch");
        let stored = snapshot
            .workspace_path
            .as_deref()
            .or(snapshot.owner_project_path.as_deref());
        let identity_match = snapshot.workspace_identity.as_deref().unwrap_or("")
            == workspace_identity.map(str::trim).unwrap_or("");
        if !identity_match {
            return Err(mismatch());
        }
        if snapshot.session_ids.is_empty() && !snapshot.deleting && !snapshot.completed {
            return Ok(());
        }
        let Some(stored) = stored else {
            return Err(mismatch());
        };
        let normalized_stored = normalize_absolute_path(stored).map_err(|_| mismatch())?;
        let normalized_request = normalize_absolute_path(workspace_path).map_err(|_| mismatch())?;
        if normalized_stored == normalized_request {
            return Ok(());
        }
        if snapshot.owner_project_path.is_some() {
            return Err(mismatch());
        }
        // Stored session directory (e.g. a managed worktree cwd) may differ from
        // the project workspace; allow only when the stored path stays inside the
        // requested workspace tree or is the session's own workspace.
        if normalized_stored.starts_with(&format!("{normalized_request}/"))
            || normalized_request.starts_with(&format!("{normalized_stored}/"))
        {
            return Ok(());
        }
        Err(mismatch())
    }

    /// Upstream `previewSessionDeletion`.
    pub fn preview_session_deletion(
        &self,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
    ) -> ProjectResult<SessionDeletionPreview> {
        let conn = self
            .open_session_db(false)?
            .ok_or_else(|| plain("session-data.unavailable"))?;
        let snapshot = self.inspect_deletion(&conn, session_id, true)?;
        self.verify_deletion_owner(&snapshot, workspace_path, workspace_identity)?;
        let files = self.list_files_for_tree(&snapshot)?;
        self.build_preview(session_id, &snapshot, &files)
    }

    /// Upstream `executeSessionDeletion`.
    pub fn execute_session_deletion(
        &self,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        expected_revision: &str,
        operation_id: &str,
    ) -> ProjectResult<SessionDeletionResult> {
        let conn = self
            .open_session_db(true)?
            .ok_or_else(|| plain("session-data.unavailable"))?;
        let outcome = self.prepare_execution(
            &conn,
            session_id,
            workspace_path,
            workspace_identity,
            expected_revision,
            operation_id,
        );
        match outcome {
            Ok(result) => Ok(result),
            Err(error) => {
                let message = error.message();
                if message == "session-data.identity-mismatch-no-receipt" {
                    return Ok(SessionDeletionResult {
                        session_id: session_id.to_owned(),
                        status: "blocked".to_owned(),
                        session_ids: Vec::new(),
                        retained_artifacts: 0,
                        reason: Some("identity-mismatch".to_owned()),
                    });
                }
                Err(error)
            }
        }
    }

    fn prepare_execution(
        &self,
        conn: &Connection,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        expected_revision: &str,
        operation_id: &str,
    ) -> ProjectResult<SessionDeletionResult> {
        let snapshot = self.inspect_deletion(conn, session_id, true)?;
        if let Err(error) =
            self.verify_deletion_owner(&snapshot, workspace_path, workspace_identity)
        {
            if snapshot.deleting || snapshot.completed {
                return Err(error);
            }
            return Err(plain("session-data.identity-mismatch-no-receipt"));
        }
        let files = self.list_files_for_tree(&snapshot)?;
        let preview = self.build_preview(session_id, &snapshot, &files)?;
        let base_result = SessionDeletionResult {
            session_id: session_id.to_owned(),
            status: "blocked".to_owned(),
            session_ids: preview.session_ids.clone(),
            retained_artifacts: preview.retained_artifacts.len() as i64,
            reason: None,
        };
        if snapshot.completed {
            return Ok(SessionDeletionResult {
                status: "deleted".to_owned(),
                ..base_result
            });
        }
        let not_ready = if snapshot.deleting {
            "incomplete"
        } else {
            "blocked"
        };
        if let Some(reason) = &preview.blocked_reason {
            return Ok(SessionDeletionResult {
                status: not_ready.to_owned(),
                reason: Some(reason.clone()),
                ..base_result
            });
        }
        if !snapshot.deleting && preview.revision != expected_revision {
            return Ok(SessionDeletionResult {
                status: "blocked".to_owned(),
                reason: Some("changed".to_owned()),
                ..base_result
            });
        }
        let mut admitted = snapshot.deleting;
        let execution = (|| -> ProjectResult<()> {
            self.begin_session_deletion(
                conn,
                session_id,
                workspace_path,
                workspace_identity,
                &snapshot.revision,
                operation_id,
                &preview.retained_artifacts,
                true,
            )?;
            admitted = true;
            for id in &snapshot.session_ids {
                let retained: Vec<String> = preview
                    .retained_artifacts
                    .iter()
                    .filter(|reference| &reference.session_id == id)
                    .map(|reference| reference.artifact_id.clone())
                    .collect();
                self.remove_session(id, &retained)?;
            }
            self.complete_session_deletion(conn, session_id)?;
            Ok(())
        })();
        match execution {
            Ok(()) => Ok(SessionDeletionResult {
                status: "deleted".to_owned(),
                reason: None,
                ..base_result
            }),
            Err(error) => {
                let message = error.message();
                let reason = if message == "session-data.running" {
                    "running".to_owned()
                } else if message == "session-data.changed" {
                    "changed".to_owned()
                } else if message.starts_with("session-data.") {
                    message.clone()
                } else {
                    "unavailable".to_owned()
                };
                Ok(SessionDeletionResult {
                    status: if admitted { "incomplete" } else { "blocked" }.to_owned(),
                    reason: Some(reason),
                    ..base_result
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_session_deletion(
        &self,
        conn: &Connection,
        session_id: &str,
        workspace_path: &str,
        _workspace_identity: Option<&str>,
        expected_revision: &str,
        operation_id: &str,
        retained: &[RetainedArtifact],
        scan: bool,
    ) -> ProjectResult<()> {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| plain(format!("Unable to begin deletion transaction: {error}")))?;
        let result = (|| -> ProjectResult<()> {
            let snapshot = self.inspect_deletion(conn, session_id, scan)?;
            if snapshot.foreign_runtime || snapshot.pending_work {
                return Err(plain("session-data.running"));
            }
            if !snapshot.deleting && !snapshot.completed {
                if snapshot.revision != expected_revision || snapshot.session_ids.is_empty() {
                    return Err(plain("session-data.changed"));
                }
                let verified_project_path = normalize_absolute_path(workspace_path).ok();
                for id in &snapshot.session_ids {
                    let retained_for_id: Vec<&str> = retained
                        .iter()
                        .filter(|reference| &reference.session_id == id)
                        .map(|reference| reference.artifact_id.as_str())
                        .collect();
                    let retained_json = serde_json::to_string(&retained_for_id).unwrap_or_default();
                    conn.execute(
                        "INSERT INTO session_purge(session_id,root_id,operation_id,retained_artifacts,workspace_path,workspace_identity,owner_project_path,state) VALUES(?,?,?,?,?,?,?,'deleting')",
                        params![
                            id,
                            session_id,
                            operation_id,
                            retained_json,
                            snapshot.workspace_path.clone().unwrap_or_default(),
                            snapshot.workspace_identity.clone(),
                            snapshot
                                .owner_project_path
                                .clone()
                                .or(verified_project_path.clone()),
                        ],
                    )
                    .map_err(|error| plain(format!("Unable to record deletion barrier: {error}")))?;
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT")
                    .map_err(|error| plain(format!("Unable to commit deletion: {error}")))?;
                Ok(())
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn complete_session_deletion(&self, conn: &Connection, session_id: &str) -> ProjectResult<()> {
        let mut ids = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT session_id FROM session_purge WHERE root_id=?")
                .map_err(|error| plain(format!("Unable to read deletion barrier: {error}")))?;
            let rows = stmt
                .query_map(params![session_id], |row| row.get::<_, String>(0))
                .map_err(|error| plain(format!("Unable to read deletion barrier: {error}")))?;
            for row in rows {
                ids.push(
                    row.map_err(|error| {
                        plain(format!("Unable to read deletion barrier: {error}"))
                    })?,
                );
            }
        }
        purge_sessions_rows(conn, &ids)?;
        conn.execute(
            "UPDATE session_purge SET state='deleted' WHERE root_id=?",
            params![session_id],
        )
        .map_err(|error| plain(format!("Unable to complete deletion: {error}")))?;
        Ok(())
    }
}

impl ProjectDataPort for LocalProjectDataPort {
    fn measure(
        &self,
        sessions: &[ProjectDataSession],
        directories: &[String],
    ) -> ProjectResult<MeasureOutput> {
        let conn = self.open_session_db(false)?;
        let mut session_results = Vec::new();
        if let Some(conn) = &conn {
            for root in sessions {
                let tree = Self::owned_session_tree(conn, &root.session_id);
                let ids: Vec<String> = if tree.is_empty() {
                    vec![root.session_id.clone()]
                } else {
                    tree
                };
                let mut bytes = 0u64;
                for id in ids {
                    bytes += self.measure_session(&id).unwrap_or(0);
                }
                session_results.push(MeasuredSession {
                    session_id: root.session_id.clone(),
                    bytes,
                });
            }
        } else {
            for root in sessions {
                let bytes = self.measure_session(&root.session_id).unwrap_or(0);
                session_results.push(MeasuredSession {
                    session_id: root.session_id.clone(),
                    bytes,
                });
            }
        }
        let mut directory_results = Vec::new();
        for path in directories {
            let memory_bytes = self.measure_memory(path).unwrap_or(0);
            let checkpoint_bytes = self.measure_checkpoint(path).unwrap_or(0);
            directory_results.push(MeasuredDirectory {
                path: path.clone(),
                memory_bytes,
                checkpoint_bytes,
            });
        }
        Ok(MeasureOutput {
            sessions: session_results,
            directories: directory_results,
        })
    }

    fn purge_sessions(
        &self,
        sessions: &[ProjectDataSession],
    ) -> ProjectResult<PurgeSessionsOutput> {
        let Some(conn) = self.open_session_db(true)? else {
            let mut output = PurgeSessionsOutput::default();
            for session in sessions {
                match self.remove_session(&session.session_id, &[]) {
                    Ok(bytes) => output.deleted.push(MeasuredSession {
                        session_id: session.session_id.clone(),
                        bytes,
                    }),
                    Err(_) => output.failed.push(session.session_id.clone()),
                }
            }
            return Ok(output);
        };
        let trees = Self::session_trees_for_roots(&conn, sessions);
        let all: Vec<(String, Vec<String>)> = trees
            .into_iter()
            .map(|(root, ids)| {
                if ids.is_empty() {
                    (root.clone(), vec![root])
                } else {
                    (root, ids)
                }
            })
            .collect();

        let mut running: HashSet<String> = HashSet::new();
        if !all.is_empty() {
            if let Ok(mut stmt) =
                conn.prepare("SELECT session_id,owner_id FROM session_runtime_presence")
            {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                }) {
                    let presence: Vec<(String, String)> = rows.flatten().collect();
                    for (root, ids) in &all {
                        if ids
                            .iter()
                            .any(|id| presence.iter().any(|(sid, _owner)| sid == id))
                        {
                            running.insert(root.clone());
                        }
                    }
                }
            }
        }
        let mut removable: HashSet<String> = all
            .iter()
            .filter(|(root, _)| !running.contains(root))
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect();
        let all_targets: HashSet<String> = all
            .iter()
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect();
        let referrers = LocalProjectDataPort::artifact_referrers(&conn, &all_targets);
        let mut referenced: HashSet<String> = HashSet::new();
        loop {
            let mut changed = false;
            for (root, ids) in &all {
                if running.contains(root) || referenced.contains(root) {
                    continue;
                }
                let outside = ids.iter().any(|id| {
                    referrers
                        .get(id)
                        .is_some_and(|set| set.iter().any(|referrer| !removable.contains(referrer)))
                });
                if outside {
                    referenced.insert(root.clone());
                    for id in ids {
                        removable.remove(id);
                    }
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let mut output = PurgeSessionsOutput::default();
        for (root, ids) in &all {
            if running.contains(root) {
                output.kept.push(KeptSession {
                    session_id: root.clone(),
                    reason: "running".to_owned(),
                });
                continue;
            }
            if referenced.contains(root) {
                output.kept.push(KeptSession {
                    session_id: root.clone(),
                    reason: "referenced".to_owned(),
                });
                continue;
            }
            let mut bytes = 0u64;
            let mut failed = false;
            for id in ids {
                match self.remove_session(id, &[]) {
                    Ok(removed) => bytes += removed,
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if !failed {
                if let Err(_error) = purge_sessions_rows(&conn, ids) {
                    failed = true;
                }
            }
            if failed {
                output.failed.push(root.clone());
            } else {
                output.deleted.push(MeasuredSession {
                    session_id: root.clone(),
                    bytes,
                });
            }
        }
        Ok(output)
    }

    fn purge_directories(&self, directories: &[String]) -> ProjectResult<PurgeDirectoriesOutput> {
        let mut output = PurgeDirectoriesOutput::default();
        for path in directories {
            let mut failed = false;
            match self.remove_memory(path) {
                Ok(bytes) => output.bytes += bytes,
                Err(_) => failed = true,
            }
            match self.remove_checkpoint(path) {
                Ok(bytes) => output.bytes += bytes,
                Err(_) => failed = true,
            }
            if failed {
                output.failed.push(path.clone());
            }
        }
        Ok(output)
    }

    fn preview_session_deletion(
        &self,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
    ) -> ProjectResult<SessionDeletionPreview> {
        LocalProjectDataPort::preview_session_deletion(
            self,
            session_id,
            workspace_path,
            workspace_identity,
        )
    }

    fn execute_session_deletion(
        &self,
        session_id: &str,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        expected_revision: &str,
        operation_id: &str,
    ) -> ProjectResult<SessionDeletionResult> {
        LocalProjectDataPort::execute_session_deletion(
            self,
            session_id,
            workspace_path,
            workspace_identity,
            expected_revision,
            operation_id,
        )
    }
}

// ── Deletion DTOs (shared with window-controller) ───────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkRef {
    pub session_id: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferrerRef {
    pub session_id: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceRef {
    pub session_id: String,
    pub artifact_id: String,
    pub referrers: Vec<ReferrerRef>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetainedArtifact {
    pub session_id: String,
    pub artifact_id: String,
    pub file_name: String,
    pub referrers: Vec<ReferrerRef>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeletionPreview {
    pub session_id: String,
    pub revision: String,
    pub session_ids: Vec<String>,
    pub forks: Vec<ForkRef>,
    pub retained_artifacts: Vec<RetainedArtifact>,
    pub deleted_files: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    pub incomplete: bool,
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeletionResult {
    pub session_id: String,
    pub status: String,
    pub session_ids: Vec<String>,
    pub retained_artifacts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
struct WorkspaceFact {
    path: Option<String>,
    identity: Option<String>,
    owner: Option<String>,
}

impl Serialize for WorkspaceFact {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        // Upstream selects columns aliased as path/identity/owner.
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("path", &self.path)?;
        map.serialize_entry("identity", &self.identity)?;
        map.serialize_entry("owner", &self.owner)?;
        map.end()
    }
}

#[derive(Debug, Clone)]
struct ReceiptRow {
    session_id: String,
    retained_artifacts: String,
    state: String,
}

#[derive(Debug, Clone)]
pub struct SessionDeletionSnapshot {
    pub owner_project_path: Option<String>,
    pub workspace_path: Option<String>,
    pub workspace_identity: Option<String>,
    pub revision: String,
    pub session_ids: Vec<String>,
    pub forks: Vec<ForkRef>,
    pub references: Vec<ReferenceRef>,
    pub foreign_runtime: bool,
    pub local_runtime_ids: Vec<String>,
    pub pending_work: bool,
    pub deleting: bool,
    pub completed: bool,
}

fn parsed_retained(raw: &str) -> Result<Vec<String>, serde_json::Error> {
    serde_json::from_str::<Vec<String>>(raw)
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex_lower(&digest)
}

fn is_safe_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn validate_inside_root(root: &Path, target: &Path) -> ProjectResult<()> {
    let root = witcode_storage::paths::resolve_lexical_path(root);
    let target = witcode_storage::paths::resolve_lexical_path(target);
    if !target.starts_with(&root) || target == root {
        return Err(plain("session-data.memory-outside-storage"));
    }
    Ok(())
}

fn load_session_titles(conn: &Connection) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id,title FROM session") {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (id, title) in rows.flatten() {
                titles.insert(id, title);
            }
        }
    }
    titles
}

/// Concatenated body texts that may carry `witcode-artifact://` references.
fn iter_artifact_reference_bodies(conn: &Connection) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for sql in artifact_reference_queries() {
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        });
        if let Ok(rows) = rows {
            for (session_id, body) in rows.flatten() {
                if let Some(body) = body {
                    out.push((session_id, body));
                }
            }
        }
    }
    out
}

fn artifact_reference_queries() -> Vec<String> {
    let mut queries = Vec::new();
    let sources = [
        ("part", "session_id", "data"),
        ("message", "session_id", "data"),
        ("session_input", "session_id", "payload"),
        ("session_entry", "session_id", "data"),
        ("session", "id", "revert"),
        ("input_history", "session_id", "attachments"),
    ];
    for (table, id, data) in sources {
        queries.push(format!(
            "SELECT t.{id} AS session_id, t.{data} AS body FROM {table} t JOIN session s ON s.id=t.{id} WHERE s.time_deleted IS NULL AND instr(t.{data}, 'witcode-artifact://')>0"
        ));
    }
    let workflows: [(&str, Option<&str>, &[&str]); 7] = [
        (
            "dwf_run",
            None,
            &["args_json", "result_json", "failure_json"],
        ),
        (
            "workflow_run",
            None,
            &["args_json", "stats_json", "failure_json"],
        ),
        (
            "dwf_node",
            Some("dwf_run"),
            &["input_json", "result_json", "error_json"],
        ),
        ("dwf_event", Some("dwf_run"), &["payload_json"]),
        ("dwf_actor", Some("dwf_run"), &["persona_json"]),
        (
            "workflow_activity",
            Some("workflow_run"),
            &["prompt", "opts_json", "result_json", "error_json"],
        ),
        ("workflow_event", Some("workflow_run"), &["payload_json"]),
    ];
    for (table, owner, columns) in workflows {
        let body = columns
            .iter()
            .map(|column| format!("coalesce(t.{column},'')"))
            .collect::<Vec<_>>()
            .join(" || ' ' || ");
        let (from, session_ref) = match owner {
            Some(owner) => (
                format!("{table} t join {owner} r on r.id=t.run_id"),
                "r.parent_session_id",
            ),
            None => (format!("{table} t"), "t.parent_session_id"),
        };
        queries.push(format!(
            "SELECT s.id AS session_id, {body} AS body FROM {from} JOIN session s ON s.id={session_ref} WHERE s.time_deleted IS NULL AND instr({body}, 'witcode-artifact://')>0"
        ));
    }
    queries
}

/// Extracts `(target_session_id, artifact_id)` pairs from `witcode-artifact://` URIs.
fn parse_artifact_uris(body: &str) -> Vec<(String, String)> {
    const PREFIX: &str = "witcode-artifact://";
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(found) = body[cursor..].find(PREFIX) {
        let start = cursor + found + PREFIX.len();
        let Some(slash_rel) = body[start..].find('/') else {
            break;
        };
        let slash = start + slash_rel;
        let session_raw = &body[start..slash];
        if session_raw.is_empty()
            || session_raw
                .bytes()
                .any(|b| matches!(b, b'"' | b'\\' | b' ' | b'\n' | b'\r' | b'\t'))
        {
            cursor = start;
            continue;
        }
        let artifact_start = slash + 1;
        let mut artifact_end = bytes.len();
        for (offset, byte) in bytes[artifact_start..].iter().enumerate() {
            if matches!(
                byte,
                b'"' | b'\\' | b' ' | b'/' | b'?' | b'#' | b'\n' | b'\r' | b'\t'
            ) {
                artifact_end = artifact_start + offset;
                break;
            }
        }
        if artifact_end > artifact_start {
            out.push((
                percent_decode(session_raw),
                percent_decode(&body[artifact_start..artifact_end]),
            ));
        }
        cursor = artifact_end.max(start);
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hi = hex_value(bytes[index + 1]);
            let lo = hex_value(bytes[index + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi << 4) | lo);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Deletes owned session trees and their non-cascading child rows.
fn purge_sessions_rows(conn: &Connection, roots: &[String]) -> ProjectResult<()> {
    if roots.is_empty() {
        return Ok(());
    }
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for root in roots {
        for id in LocalProjectDataPort::owned_session_tree(conn, root) {
            if seen.insert(id.clone()) {
                ids.push(id);
            }
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    conn.execute_batch("PRAGMA foreign_keys = ON")
        .map_err(|error| plain(format!("Unable to enable foreign keys: {error}")))?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|error| plain(format!("Unable to begin purge transaction: {error}")))?;
    let result = (|| -> ProjectResult<()> {
        for chunk in ids.chunks(400) {
            let marks = vec!["?"; chunk.len()].join(",");
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
            conn.execute(
                &format!("DELETE FROM input_history WHERE session_id IN ({marks})"),
                params_vec.as_slice(),
            )
            .map_err(|error| plain(format!("Unable to purge input_history: {error}")))?;
            conn.execute(
                &format!("DELETE FROM dwf_run WHERE parent_session_id IN ({marks})"),
                params_vec.as_slice(),
            )
            .map_err(|error| plain(format!("Unable to purge dwf_run: {error}")))?;
            conn.execute(
                &format!("DELETE FROM workflow_run WHERE parent_session_id IN ({marks})"),
                params_vec.as_slice(),
            )
            .map_err(|error| plain(format!("Unable to purge workflow_run: {error}")))?;
            conn.execute(
                &format!("DELETE FROM session WHERE id IN ({marks})"),
                params_vec.as_slice(),
            )
            .map_err(|error| plain(format!("Unable to purge session rows: {error}")))?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|error| plain(format!("Unable to commit purge: {error}")))?;
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}
