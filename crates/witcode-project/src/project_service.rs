//! `project` (and shared `window-project`) service implementation.
//!
//! Mirrors `packages/services/src/project/index.ts` + `data/project-data.ts`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value as Json};
use witcode_storage::paths::{is_absolute_user_path, resolve_lexical_path, WitcodePaths};

use crate::db::SharedDb;
use crate::error::{plain, ProjectResult};
use crate::hub::ChangeHub;
use crate::paths::{normalize_absolute_path, path_to_string, read_directory, FileEntry};
use crate::project_data::{LocalProjectDataPort, ProjectDataPort, ProjectDataSession};
use crate::project_repo::{
    now_ms, ProjectRepository, ProjectTaskRef, ProjectTree, SaveProjectInput, VirtualProject,
};
use crate::wire::{
    invalid_input, optional_bool, optional_string, reject_unknown_fields, required_nonempty_string,
    string_array,
};

#[derive(Clone)]
pub struct ProjectServiceOptions {
    pub paths: WitcodePaths,
    pub owner_host_id: String,
    pub home_dir: Option<PathBuf>,
    pub workspace_directory: Option<PathBuf>,
    pub change_hub: Option<Arc<ChangeHub>>,
    pub data_port: Option<Arc<dyn ProjectDataPort>>,
    pub shared_db: Option<Arc<SharedDb>>,
}

impl ProjectServiceOptions {
    pub fn from_paths(paths: WitcodePaths) -> Self {
        Self {
            paths,
            owner_host_id: "local".to_owned(),
            home_dir: None,
            workspace_directory: None,
            change_hub: None,
            data_port: None,
            shared_db: None,
        }
    }
}

pub struct ProjectService {
    paths: WitcodePaths,
    owner_host_id: String,
    home_dir: PathBuf,
    workspace_directory: PathBuf,
    db: Arc<SharedDb>,
    repo: Arc<ProjectRepository>,
    data_port: Arc<dyn ProjectDataPort>,
    changes: Arc<ChangeHub>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadDirectoryResult {
    pub path: String,
    pub entries: Vec<FileEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDataMeasure {
    pub id: String,
    pub sessions: usize,
    pub session_bytes: u64,
    pub checkpoint_bytes: u64,
    pub memory_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasureProjectDataResult {
    pub projects: Vec<ProjectDataMeasure>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteProjectDataResult {
    pub freed_bytes: u64,
    pub deleted_sessions: usize,
    pub running_sessions: usize,
    pub referenced_sessions: usize,
    pub failed: usize,
}

impl ProjectService {
    /// Creates a service rooted at `paths` (injectable data directory).
    pub fn new(paths: WitcodePaths) -> ProjectResult<Self> {
        Self::with_options(ProjectServiceOptions::from_paths(paths))
    }

    pub fn with_options(options: ProjectServiceOptions) -> ProjectResult<Self> {
        let paths = options.paths.clone();
        let db = match options.shared_db {
            Some(db) => db,
            None => Arc::new(SharedDb::open(&paths)?),
        };
        let repo = Arc::new(ProjectRepository::new(
            Arc::clone(&db),
            options.owner_host_id.clone(),
        ));
        let home_dir = options.home_dir.unwrap_or_else(|| paths.os_home_dir());
        let workspace_directory = options
            .workspace_directory
            .unwrap_or_else(|| paths.data_root_dir().join("workspace"));
        let data_port = options
            .data_port
            .unwrap_or_else(|| Arc::new(LocalProjectDataPort::new(paths.clone())));
        let changes = options.change_hub.unwrap_or_default();
        Ok(Self {
            paths,
            owner_host_id: options.owner_host_id,
            home_dir,
            workspace_directory,
            db,
            repo,
            data_port,
            changes,
        })
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    pub fn owner_host_id(&self) -> &str {
        &self.owner_host_id
    }

    pub fn repository(&self) -> &Arc<ProjectRepository> {
        &self.repo
    }

    pub fn shared_db(&self) -> &Arc<SharedDb> {
        &self.db
    }

    pub fn data_port(&self) -> Arc<dyn ProjectDataPort> {
        Arc::clone(&self.data_port)
    }

    pub fn change_hub(&self) -> &Arc<ChangeHub> {
        &self.changes
    }

    fn route_local(&self, host_id: Option<&str>) -> ProjectResult<()> {
        match host_id {
            None => Ok(()),
            Some(host) if host == self.owner_host_id => Ok(()),
            Some(_) => Err(plain("project.host-offline")),
        }
    }

    fn notify_changed(&self) {
        self.changes.notify_projects();
    }

    // ── Method implementations ─────────────────────────────────────────────

    pub fn read_directory(&self, params: Option<&Json>) -> ProjectResult<ReadDirectoryResult> {
        let object = match params {
            None | Some(Json::Null) => Map::new(),
            Some(Json::Object(object)) => object.clone(),
            Some(_) => return Err(invalid_input("params must be an object")),
        };
        reject_unknown_fields(
            &object,
            &["hostId", "path", "includeHidden"],
            "readDirectory",
        )?;
        let host_id = optional_nonempty_field(&object, "hostId")?;
        self.route_local(host_id.as_deref())?;
        let requested = optional_nonempty_field(&object, "path")?;
        let include_hidden = optional_bool(&object, "includeHidden")?.unwrap_or(false);
        let requested_path = requested.unwrap_or_else(|| path_to_string(&self.home_dir));
        if !is_absolute_user_path(&requested_path) {
            return Err(plain("project.absolute-path-required"));
        }
        let normalized = normalize_absolute_path(&requested_path)?;
        let entries = read_directory(Path::new(&normalized), include_hidden)?;
        Ok(ReadDirectoryResult {
            path: normalized,
            entries,
        })
    }

    fn with_primary_status(&self, mut project: VirtualProject) -> VirtualProject {
        if project.deleted {
            return project;
        }
        if let Some(primary) = project.roots.iter().find(|root| root.is_primary) {
            project.primary_root_status = Some(primary_root_status(&primary.root_path));
        }
        project
    }

    pub fn read_projects(&self, params: Option<&Json>) -> ProjectResult<Vec<VirtualProject>> {
        let object = optional_object(params)?;
        let host_id = optional_nonempty_field(&object, "hostId")?;
        self.route_local(host_id.as_deref())?;
        let include_deleted = optional_bool(&object, "includeDeleted")?.unwrap_or(false);
        let projects = self.repo.read_projects(include_deleted)?;
        Ok(projects
            .into_iter()
            .map(|project| self.with_primary_status(project))
            .collect())
    }

    pub fn read_tree(&self, params: Option<&Json>) -> ProjectResult<ProjectTree> {
        let object = optional_object(params)?;
        let host_id = optional_nonempty_field(&object, "hostId")?;
        self.route_local(host_id.as_deref())?;
        let include_deleted = optional_bool(&object, "includeDeleted")?.unwrap_or(false);
        let include_deleted_tasks = optional_bool(&object, "includeDeletedTasks")?.unwrap_or(false);
        let mut tree = self
            .repo
            .read_tree(include_deleted, include_deleted_tasks, true)?;
        tree.projects = tree
            .projects
            .into_iter()
            .map(|project| self.with_primary_status(project))
            .collect();
        Ok(tree)
    }

    pub fn save_project(&self, input: &Json) -> ProjectResult<VirtualProject> {
        let object = input
            .as_object()
            .ok_or_else(|| invalid_input("saveProject input must be an object"))?;
        reject_unknown_fields(
            object,
            &[
                "reuseExistingRoot",
                "id",
                "hostId",
                "restoreProjectId",
                "name",
                "defaultName",
                "roots",
                "primaryRoot",
                "pinned",
            ],
            "saveProject",
        )?;
        let reuse_existing_root = optional_bool(object, "reuseExistingRoot")?;
        let id = optional_nonempty_field(object, "id")?;
        let host_id = optional_nonempty_field(object, "hostId")?;
        let restore_project_id = optional_nonempty_field(object, "restoreProjectId")?;
        let name = optional_string(object, "name")?;
        let default_name = optional_string(object, "defaultName")?;
        let roots_input = match object.get("roots") {
            None | Some(Json::Null) => None,
            Some(value) => Some(string_array(value, "roots", "saveProject")?),
        };
        let primary_root = optional_nonempty_field(object, "primaryRoot")?;
        let pinned = optional_bool(object, "pinned")?;

        // Refinements mirror upstream zod schema.
        if reuse_existing_root == Some(true) {
            let only_allowed_keys = object
                .keys()
                .all(|key| matches!(key.as_str(), "roots" | "hostId" | "reuseExistingRoot"));
            let valid = roots_input.as_ref().is_some_and(|items| items.len() == 1)
                && host_id.as_deref().is_none_or(|host| host == "local")
                && only_allowed_keys;
            if !valid {
                return Err(plain("project.invalid-directory-open"));
            }
        }
        if id.is_some() && restore_project_id.is_some() {
            return Err(plain("project.ambiguous-save"));
        }
        if restore_project_id.is_some() && roots_input.is_none() {
            return Err(plain("project.restore-roots-required"));
        }
        if reuse_existing_root == Some(true) && self.owner_host_id != "local" {
            return Err(plain("project.invalid-directory-open"));
        }
        self.route_local(host_id.as_deref())?;

        let roots = match roots_input {
            Some(paths) => {
                let mut seen = HashSet::new();
                let mut normalized = Vec::new();
                for path in paths {
                    let normalized_path = normalize_absolute_path(&path)?;
                    if seen.insert(normalized_path.clone()) {
                        normalized.push(normalized_path);
                    }
                }
                Some(normalized)
            }
            None => None,
        };
        if let Some(paths) = &roots {
            for path in paths {
                match fs::metadata(path) {
                    Ok(meta) => {
                        if !meta.is_dir() {
                            return Err(plain("project.directory-required"));
                        }
                    }
                    Err(error) => {
                        return Err(plain(format!(
                            "ENOENT: no such file or directory, stat '{path}': {error}"
                        )));
                    }
                }
            }
        }
        let normalized_primary = match primary_root {
            Some(path) => Some(normalize_absolute_path(&path)?),
            None => None,
        };
        let repo_input = SaveProjectInput {
            reuse_existing_root,
            id,
            host_id,
            name,
            default_name,
            roots,
            primary_root: normalized_primary,
            pinned,
            restore_project_id,
        };
        let result = self.repo.save_project(&repo_input)?;
        self.notify_changed();
        Ok(result)
    }

    pub fn delete_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<()> {
        if id.trim().is_empty() {
            return Err(invalid_input("id must be a non-empty string"));
        }
        self.route_local(host_id)?;
        self.repo.delete_project(id)?;
        self.notify_changed();
        Ok(())
    }

    pub fn restore_project(
        &self,
        id: &str,
        host_id: Option<&str>,
    ) -> ProjectResult<VirtualProject> {
        if id.trim().is_empty() {
            return Err(invalid_input("id must be a non-empty string"));
        }
        self.route_local(host_id)?;
        let project = self
            .repo
            .find_project(id)?
            .ok_or_else(|| plain("project.not-found"))?;
        if !project.deleted {
            return Ok(project);
        }
        let repo_input = SaveProjectInput {
            restore_project_id: Some(id.to_owned()),
            roots: Some(
                project
                    .roots
                    .iter()
                    .map(|root| root.root_path.clone())
                    .collect(),
            ),
            ..SaveProjectInput::default()
        };
        let result = self.repo.save_project(&repo_input)?;
        self.notify_changed();
        Ok(result)
    }

    pub fn move_task(&self, input: &Json) -> ProjectResult<()> {
        let object = input
            .as_object()
            .ok_or_else(|| invalid_input("moveTask input must be an object"))?;
        reject_unknown_fields(
            object,
            &["task", "projectId", "hostId", "addMissingRoot"],
            "moveTask",
        )?;
        let task = parse_task_ref(
            object
                .get("task")
                .ok_or_else(|| invalid_input("task is required"))?,
            "task",
        )?;
        let project_id = required_nonempty_string(object, "projectId", "moveTask")?;
        let host_id = optional_nonempty_field(object, "hostId")?;
        let add_missing_root = optional_bool(object, "addMissingRoot")?.unwrap_or(false);
        self.route_local(host_id.as_deref())?;
        if add_missing_root {
            let is_dir = fs::metadata(&task.workspace_path)
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
            if !is_dir {
                return Err(plain("project.directory-required"));
            }
        }
        self.repo.move_task(&task, &project_id, add_missing_root)?;
        self.notify_changed();
        Ok(())
    }

    pub fn reorder_projects(&self, ids: &[String], host_id: Option<&str>) -> ProjectResult<()> {
        self.route_local(host_id)?;
        self.repo.reorder_projects(ids)?;
        self.notify_changed();
        Ok(())
    }

    pub fn resolve_session_directories(
        &self,
        task: &ProjectTaskRef,
        host_id: Option<&str>,
    ) -> ProjectResult<crate::project_repo::ProjectDirectories> {
        self.route_local(host_id)?;
        self.repo.resolve_session_directories(task)
    }

    pub fn prepare_session(
        &self,
        params: Option<&Json>,
    ) -> ProjectResult<crate::project_repo::ProjectDirectories> {
        let object = optional_object(params)?;
        reject_unknown_fields(
            &object,
            &["projectId", "hostId", "draftId", "reuseDraft"],
            "prepareSession",
        )?;
        let draft_id = match object.get("draftId") {
            None | Some(Json::Null) => None,
            Some(value) => Some(crate::wire::parse_uuid_string(value, "draftId")?),
        };
        let project_id = optional_nonempty_field(&object, "projectId")?;
        let host_id = optional_nonempty_field(&object, "hostId")?;
        let reuse_draft = optional_bool(&object, "reuseDraft")?.unwrap_or(false);
        if (draft_id.is_some() && project_id.is_some()) || (reuse_draft && draft_id.is_none()) {
            return Err(plain("project.invalid-draft-target"));
        }
        self.route_local(host_id.as_deref())?;
        let remote_owner = self.owner_host_id != "local";
        if remote_owner && project_id.is_none() {
            return Err(plain("project.remote-project-required"));
        }
        let Some(project_id) = project_id else {
            let suffix = match &draft_id {
                Some(id) => format!("draft-{id}"),
                None => format!("{}-{}", now_ms(), crate::wire::new_uuid()),
            };
            let path = self.workspace_directory.join(suffix);
            if reuse_draft {
                let is_dir = fs::metadata(&path)
                    .map(|meta| meta.is_dir())
                    .unwrap_or(false);
                if !is_dir {
                    return Err(plain("project.directory-required"));
                }
            } else {
                fs::create_dir_all(&path).map_err(|error| {
                    plain(format!(
                        "Failed to create workspace directory {}: {error}",
                        path_to_string(&path)
                    ))
                })?;
            }
            return Ok(crate::project_repo::ProjectDirectories {
                workspace_path: path_to_string(&path),
                cwd: None,
                workspace_identity: None,
                additional_directories: Vec::new(),
                project_id: None,
            });
        };

        let mut project = self
            .repo
            .read_projects(false)?
            .into_iter()
            .find(|project| project.id == project_id)
            .ok_or_else(|| plain("project.not-found"))?;
        if remote_owner && project.roots.len() != 1 {
            return Err(plain("project.remote-single-root-required"));
        }
        if project.roots.is_empty() {
            let path = self.workspace_directory.join(&project_id);
            fs::create_dir_all(&path).map_err(|error| {
                plain(format!(
                    "Failed to create project directory {}: {error}",
                    path_to_string(&path)
                ))
            })?;
            project = self
                .repo
                .initialize_project_root(&project_id, &path_to_string(&path))?;
            self.notify_changed();
        }
        let workspace_path = project
            .roots
            .iter()
            .find(|root| root.is_primary)
            .map(|root| root.root_path.clone())
            .ok_or_else(|| plain("project.primary-root-missing"))?;
        let status = primary_root_status(&workspace_path);
        if status != "available" {
            return Err(plain(if status == "missing" {
                "project.primaryRootMissing"
            } else {
                "project.primaryRootUnavailable"
            }));
        }
        let still_exists = self
            .repo
            .read_projects(false)?
            .iter()
            .any(|project| project.id == project_id);
        if !still_exists {
            return Err(plain("project.not-found"));
        }
        Ok(crate::project_repo::ProjectDirectories {
            workspace_path: workspace_path.clone(),
            cwd: None,
            workspace_identity: None,
            additional_directories: project
                .roots
                .iter()
                .map(|root| root.root_path.clone())
                .filter(|root| root != &workspace_path)
                .collect(),
            project_id: Some(project_id),
        })
    }

    // ── Project data commands ──────────────────────────────────────────────

    fn require_local_data(&self, host_id: Option<&str>) -> ProjectResult<()> {
        if self.owner_host_id != "local" || host_id.is_some_and(|host| host != self.owner_host_id) {
            return Err(plain("project.data-local-only"));
        }
        Ok(())
    }

    fn deletable_directories(
        &self,
        scope: &[String],
        extra_in_use: &[String],
    ) -> ProjectResult<HashMap<String, Vec<String>>> {
        let in_scope: HashSet<&str> = scope.iter().map(String::as_str).collect();
        let projects = self.repo.read_projects(true)?;
        let mut in_use: HashSet<String> = projects
            .iter()
            .filter(|project| !in_scope.contains(project.id.as_str()))
            .flat_map(|project| {
                project
                    .roots
                    .iter()
                    .map(|root| root.root_path.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        for (project_id, cwd) in self.repo.read_task_directories()? {
            let outside = match project_id.as_deref() {
                None => true,
                Some(project_id) => !in_scope.contains(project_id),
            };
            if outside {
                in_use.insert(cwd);
            }
        }
        for path in extra_in_use {
            in_use.insert(path.clone());
        }
        let mut assigned: HashSet<String> = HashSet::new();
        let mut result = HashMap::new();
        for id in scope {
            let project = projects.iter().find(|project| &project.id == id);
            let mut candidates: Vec<String> = Vec::new();
            if let Some(project) = project {
                candidates.extend(project.roots.iter().map(|root| root.root_path.clone()));
            }
            for (task, cwd) in self.repo.read_project_task_refs(id)? {
                let _ = task;
                candidates.push(cwd);
            }
            let mut seen = HashSet::new();
            let mut directories = Vec::new();
            for path in candidates {
                if seen.insert(path.clone()) && !in_use.contains(&path) && !assigned.contains(&path)
                {
                    assigned.insert(path.clone());
                    directories.push(path);
                }
            }
            result.insert(id.clone(), directories);
        }
        Ok(result)
    }

    pub fn measure_project_data(
        &self,
        ids: &[String],
        host_id: Option<&str>,
    ) -> ProjectResult<MeasureProjectDataResult> {
        if ids.is_empty() || ids.iter().any(|id| id.is_empty()) {
            return Err(invalid_input(
                "ids must be a non-empty array of non-empty strings",
            ));
        }
        self.require_local_data(host_id)?;
        let directories = self.deletable_directories(ids, &[])?;
        let mut sessions_by_project: HashMap<String, Vec<ProjectDataSession>> = HashMap::new();
        let mut all_sessions: Vec<ProjectDataSession> = Vec::new();
        let mut seen_sessions: HashSet<(String, String)> = HashSet::new();
        for id in ids {
            let mut list = Vec::new();
            for (task, _cwd) in self.repo.read_project_task_refs(id)? {
                let session = ProjectDataSession {
                    session_id: task.task_id.clone(),
                    workspace_path: task.workspace_path.clone(),
                };
                if seen_sessions
                    .insert((session.session_id.clone(), session.workspace_path.clone()))
                {
                    all_sessions.push(session.clone());
                }
                list.push(session);
            }
            sessions_by_project.insert(id.clone(), list);
        }
        let all_directories: Vec<String> = directories.values().flatten().cloned().collect();
        let measured = self.data_port.measure(&all_sessions, &all_directories)?;
        let session_bytes: HashMap<String, u64> = measured
            .sessions
            .iter()
            .map(|entry| (entry.session_id.clone(), entry.bytes))
            .collect();
        let directory_bytes: HashMap<String, (u64, u64)> = measured
            .directories
            .iter()
            .map(|entry| {
                (
                    entry.path.clone(),
                    (entry.memory_bytes, entry.checkpoint_bytes),
                )
            })
            .collect();
        let projects = ids
            .iter()
            .map(|id| {
                let sessions = sessions_by_project.get(id).cloned().unwrap_or_default();
                let session_bytes_total: u64 = sessions
                    .iter()
                    .map(|session| session_bytes.get(&session.session_id).copied().unwrap_or(0))
                    .sum();
                let own_directories = directories.get(id).cloned().unwrap_or_default();
                let memory_bytes: u64 = own_directories
                    .iter()
                    .map(|path| directory_bytes.get(path).map(|entry| entry.0).unwrap_or(0))
                    .sum();
                let checkpoint_bytes: u64 = own_directories
                    .iter()
                    .map(|path| directory_bytes.get(path).map(|entry| entry.1).unwrap_or(0))
                    .sum();
                ProjectDataMeasure {
                    id: id.clone(),
                    sessions: sessions.len(),
                    session_bytes: session_bytes_total,
                    checkpoint_bytes,
                    memory_bytes,
                }
            })
            .collect();
        Ok(MeasureProjectDataResult { projects })
    }

    pub fn delete_project_data(
        &self,
        id: &str,
        host_id: Option<&str>,
    ) -> ProjectResult<DeleteProjectDataResult> {
        if id.trim().is_empty() {
            return Err(invalid_input("id must be a non-empty string"));
        }
        self.require_local_data(host_id)?;
        let project = self
            .repo
            .find_project(id)?
            .ok_or_else(|| plain("project.not-found"))?;
        if !project.deleted {
            return Err(plain("project.data-requires-removed"));
        }
        let tasks = self.repo.read_project_task_refs(id)?;
        let sessions: Vec<ProjectDataSession> = tasks
            .iter()
            .map(|(task, _cwd)| ProjectDataSession {
                session_id: task.task_id.clone(),
                workspace_path: task.workspace_path.clone(),
            })
            .collect();
        let purged = self.data_port.purge_sessions(&sessions)?;
        let deleted_ids: HashSet<String> = purged
            .deleted
            .iter()
            .map(|entry| entry.session_id.clone())
            .collect();
        let mut deleted_tasks: Vec<ProjectTaskRef> = Vec::new();
        let mut survivors: Vec<String> = Vec::new();
        for (task, cwd) in &tasks {
            if deleted_ids.contains(&task.task_id) {
                deleted_tasks.push(task.clone());
            } else {
                survivors.push(cwd.clone());
            }
        }
        let directories = self
            .deletable_directories(&[id.to_owned()], &survivors)?
            .remove(id)
            .unwrap_or_default();
        let folders = if directories.is_empty() {
            crate::project_data::PurgeDirectoriesOutput::default()
        } else {
            self.data_port.purge_directories(&directories)?
        };
        if !folders.failed.is_empty() {
            self.repo.mark_tasks_deleted(&deleted_tasks)?;
        } else {
            self.repo.purge_tasks(&deleted_tasks)?;
            self.repo.purge_project_if_unreferenced(id)?;
        }
        self.notify_changed();
        Ok(DeleteProjectDataResult {
            freed_bytes: purged.deleted.iter().map(|entry| entry.bytes).sum::<u64>()
                + folders.bytes,
            deleted_sessions: purged.deleted.len(),
            running_sessions: purged
                .kept
                .iter()
                .filter(|entry| entry.reason == "running")
                .count(),
            referenced_sessions: purged
                .kept
                .iter()
                .filter(|entry| entry.reason == "referenced")
                .count(),
            failed: purged.failed.len() + folders.failed.len(),
        })
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn primary_root_status(path: &str) -> String {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => "available".to_owned(),
        Ok(_) => "missing".to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing".to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => "missing".to_owned(),
        Err(_) => "unavailable".to_owned(),
    }
}

pub fn optional_object(params: Option<&Json>) -> ProjectResult<Map<String, Json>> {
    match params {
        None | Some(Json::Null) => Ok(Map::new()),
        Some(Json::Object(object)) => Ok(object.clone()),
        Some(_) => Err(invalid_input("params must be an object")),
    }
}

pub fn optional_nonempty_field(
    object: &Map<String, Json>,
    key: &str,
) -> ProjectResult<Option<String>> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) if !text.trim().is_empty() => Ok(Some(text.trim().to_owned())),
        Some(Json::String(_)) => Err(invalid_input(format!("{key} must be a non-empty string"))),
        Some(_) => Err(invalid_input(format!("{key} must be a string"))),
    }
}

pub fn parse_task_ref(value: &Json, context: &str) -> ProjectResult<ProjectTaskRef> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_input(format!("{context} must be an object")))?;
    reject_unknown_fields(
        object,
        &["workspacePath", "workspaceIdentity", "taskId"],
        context,
    )?;
    let workspace_path = required_nonempty_string(object, "workspacePath", context)?;
    let workspace_identity = optional_nonempty_field(object, "workspaceIdentity")?;
    let task_id = required_nonempty_string(object, "taskId", context)?;
    Ok(ProjectTaskRef {
        workspace_path,
        workspace_identity,
        task_id,
    })
}

pub fn parse_optional_host_id(object: &Map<String, Json>) -> ProjectResult<Option<String>> {
    optional_nonempty_field(object, "hostId")
}

pub fn ensure_absolute_path(path: &str) -> ProjectResult<String> {
    if !is_absolute_user_path(path) {
        return Err(plain("project.absolute-path-required"));
    }
    Ok(path_to_string(&resolve_lexical_path(Path::new(path))))
}
