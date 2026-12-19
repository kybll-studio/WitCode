//! Project-repository port for managed worktrees plus the native `tasks-index`
//! implementation.
//!
//! The managed worktree services only need a slice of the upstream
//! `ProjectRepositoryContract` (`project-repository.ts`): active project list,
//! session directory resolution, worktree task reservation/release and the
//! tasks-by-worktree query. Everything runs on the migrated
//! `tasks-index.sqlite` database shared with `witcode-project` (no Node.js).

use std::path::{Component, Path};
use std::sync::{Arc, OnceLock};

use rusqlite::{params, Connection, OptionalExtension};
use witcode_project::db::{sql_error, write_transaction, SharedDb};
use witcode_project::project_repo::{
    assert_remote_task_directories, ProjectDirectories, ProjectRepository, ProjectTaskRef,
    VirtualProject, OWNERSHIP_DECIDED,
};
use witcode_rpc::Error;
use witcode_storage::paths::WitcodePaths;
use witcode_storage::sqlite::project_identity::resolve_workspace_key;

use crate::layout::relative_path;

/// Minimal project view used by the managed worktree services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeProjectRoot {
    pub root_path: String,
    pub position: i64,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeProject {
    pub id: String,
    pub name: String,
    pub roots: Vec<WorktreeProjectRoot>,
}

impl WorktreeProject {
    pub fn primary_root(&self) -> Option<&str> {
        self.roots
            .iter()
            .find(|root| root.is_primary)
            .map(|root| root.root_path.as_str())
    }
}

/// Workspace + task reference (`ProjectTaskRef`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeTaskRef {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub task_id: String,
}

/// `resolveSessionDirectories` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSessionDirectories {
    pub workspace_path: String,
    pub cwd: Option<String>,
    pub workspace_identity: Option<String>,
    pub additional_directories: Vec<String>,
    pub project_id: Option<String>,
}

/// Input to `reserveCreatedTask` for a managed-worktree task row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReserveCreatedTaskInput {
    pub task: WorktreeTaskRef,
    pub project_id: Option<String>,
    /// Task cwd inside the worktree.
    pub cwd: String,
    /// Worktree root directory.
    pub worktree_root: String,
    /// Explicit execution directories (`Some` always persisted once; `None`
    /// keeps the legacy "unset" behavior).
    pub additional_directories: Option<Vec<String>>,
}

/// Outcome of `releaseReservedTask`: only [`Self::Kept`] proves the session exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskReleaseOutcome {
    Released,
    Absent,
    Kept,
}

/// One task row attached to a worktree (`listTasksByWorktree`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeTaskRow {
    pub task_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub project_id: Option<String>,
    pub title: String,
    pub archived: bool,
    pub created_at: i64,
}

/// Injectable repository port.
pub trait WorktreeProjectRepository: Send + Sync {
    /// Active (non-deleted) projects owned by this host (`readTree({includeTasks:false})`).
    fn read_projects(&self) -> Result<Vec<WorktreeProject>, Error>;

    fn resolve_session_directories(
        &self,
        task: &WorktreeTaskRef,
    ) -> Result<WorktreeSessionDirectories, Error>;

    /// Inserts the pre-reserved task row (single transaction). An existing row is left untouched.
    fn reserve_created_task(&self, input: &ReserveCreatedTaskInput) -> Result<(), Error>;

    fn release_reserved_task(&self, task: &WorktreeTaskRef) -> Result<TaskReleaseOutcome, Error>;

    fn list_tasks_by_worktree(&self, worktree_root: &str) -> Result<Vec<WorktreeTaskRow>, Error>;
}

/// Native implementation backed by `tasks-index.sqlite` through `witcode-project`.
pub struct TasksIndexProjectRepository {
    paths: WitcodePaths,
    owner_host_id: String,
    db: OnceLock<Result<Arc<SharedDb>, Error>>,
}

impl TasksIndexProjectRepository {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_owner_host_id(paths, "local")
    }

    pub fn with_owner_host_id(paths: WitcodePaths, owner_host_id: impl Into<String>) -> Self {
        let owner_host_id = owner_host_id.into();
        Self {
            paths,
            owner_host_id: if owner_host_id.is_empty() {
                "local".to_owned()
            } else {
                owner_host_id
            },
            db: OnceLock::new(),
        }
    }

    fn owner_host(&self) -> &str {
        &self.owner_host_id
    }

    fn shared_db(&self) -> Result<Arc<SharedDb>, Error> {
        let entry = self
            .db
            .get_or_init(|| SharedDb::open(&self.paths).map(Arc::new));
        entry.clone()
    }

    fn project_repository(&self) -> Result<ProjectRepository, Error> {
        Ok(ProjectRepository::new(
            self.shared_db()?,
            self.owner_host_id.clone(),
        ))
    }
}

fn to_project_task_ref(task: &WorktreeTaskRef) -> ProjectTaskRef {
    ProjectTaskRef {
        workspace_path: task.workspace_path.clone(),
        workspace_identity: task.workspace_identity.clone(),
        task_id: task.task_id.clone(),
    }
}

fn map_project(project: VirtualProject) -> WorktreeProject {
    WorktreeProject {
        id: project.id,
        name: project.name,
        roots: project
            .roots
            .into_iter()
            .map(|root| WorktreeProjectRoot {
                root_path: root.root_path,
                position: root.position,
                is_primary: root.is_primary,
            })
            .collect(),
    }
}

fn map_directories(directories: ProjectDirectories) -> WorktreeSessionDirectories {
    WorktreeSessionDirectories {
        workspace_path: directories.workspace_path,
        cwd: directories.cwd,
        workspace_identity: directories.workspace_identity,
        additional_directories: directories.additional_directories,
        project_id: directories.project_id,
    }
}

fn read_projects_on(
    conn: &Connection,
    include_deleted: bool,
) -> Result<Vec<VirtualProject>, Error> {
    let mut stmt = conn
        .prepare("SELECT project_id,host_id,name,name_overridden,position,pinned,deleted,created_at,updated_at FROM projects ORDER BY position,project_id")
        .map_err(sql_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(VirtualProject {
                primary_root_status: None,
                id: row.get(0)?,
                host_id: row.get(1)?,
                name: row.get(2)?,
                name_overridden: row.get::<_, i64>(3)? == 1,
                roots: Vec::new(),
                position: row.get(4)?,
                pinned: row.get::<_, i64>(5)? == 1,
                deleted: row.get::<_, i64>(6)? == 1,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .map_err(sql_error)?;
    let mut by_id: std::collections::HashMap<String, VirtualProject> =
        std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for row in rows {
        let project = row.map_err(sql_error)?;
        if include_deleted || !project.deleted {
            order.push(project.id.clone());
            by_id.insert(project.id.clone(), project);
        }
    }
    // Only load roots for projects we will return.
    if !order.is_empty() {
        let mut roots_stmt = conn
            .prepare("SELECT project_id,root_path,position,is_primary FROM project_roots ORDER BY position,root_path")
            .map_err(sql_error)?;
        let root_rows = roots_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    witcode_project::project_repo::ProjectRoot {
                        root_path: row.get(1)?,
                        position: row.get(2)?,
                        is_primary: row.get::<_, i64>(3)? == 1,
                    },
                ))
            })
            .map_err(sql_error)?;
        for row in root_rows {
            let (project_id, root) = row.map_err(sql_error)?;
            if let Some(project) = by_id.get_mut(&project_id) {
                project.roots.push(root);
            }
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect())
}

fn require_project_on(conn: &Connection, id: &str) -> Result<VirtualProject, Error> {
    read_projects_on(conn, true)?
        .into_iter()
        .find(|project| project.id == id)
        .ok_or_else(|| Error::new("project.not-found"))
}

fn validate_additional_directories(directories: &[String]) -> Result<(), Error> {
    if directories.len() > 256 || directories.iter().any(|path| path.is_empty()) {
        return Err(Error::new(
            "additionalDirectories must be <= 256 non-empty strings",
        ));
    }
    Ok(())
}

impl WorktreeProjectRepository for TasksIndexProjectRepository {
    fn read_projects(&self) -> Result<Vec<WorktreeProject>, Error> {
        self.project_repository()?
            .read_projects(false)
            .map(|projects| projects.into_iter().map(map_project).collect())
    }

    fn resolve_session_directories(
        &self,
        task: &WorktreeTaskRef,
    ) -> Result<WorktreeSessionDirectories, Error> {
        let repository = self.project_repository()?;
        repository
            .resolve_session_directories(&to_project_task_ref(task))
            .map(map_directories)
    }

    fn reserve_created_task(&self, input: &ReserveCreatedTaskInput) -> Result<(), Error> {
        let db = self.shared_db()?;
        let owner_host = self.owner_host().to_owned();
        db.with(|conn| {
            write_transaction(conn, |conn| {
                let key = resolve_workspace_key(
                    &input.task.workspace_path,
                    input.task.workspace_identity.as_deref(),
                );
                // ensureHost(ownerHostId): registration is implicit for the owning host.
                let kind = if owner_host == "local" { "local" } else { "server" };
                conn.execute(
                    "INSERT OR IGNORE INTO hosts(host_id,kind,position) VALUES(?,?,(SELECT count(*) FROM hosts))",
                    params![owner_host, kind],
                )
                .map_err(sql_error)?;
                if owner_host != self.owner_host_id {
                    return Err(Error::new("project.cross-host-move"));
                }

                // resolveWorktreePlacement
                if input.cwd.is_empty() || input.worktree_root.is_empty() {
                    return Err(Error::new("project.worktree-placement-incomplete"));
                }
                let Some(project_id) = input.project_id.as_deref() else {
                    return Err(Error::new("project.worktree-requires-project"));
                };
                if project_id.is_empty() {
                    return Err(Error::new("project.worktree-requires-project"));
                }
                let relative = relative_path(Path::new(&input.worktree_root), Path::new(&input.cwd));
                let escapes = relative.is_absolute()
                    || matches!(relative.components().next(), Some(Component::ParentDir));
                if escapes {
                    return Err(Error::new("project.worktree-cwd-outside-root"));
                }
                if let Some(additional) = &input.additional_directories {
                    validate_additional_directories(additional)?;
                }

                let existing: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![key, input.task.task_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sql_error)?;
                if existing.is_none() {
                    let project = require_project_on(conn, project_id)?;
                    assert_remote_task_directories(
                        &owner_host,
                        Some(&project),
                        &input.cwd,
                        input
                            .additional_directories
                            .as_deref()
                            .unwrap_or(&[]),
                        Some(&input.worktree_root),
                    )?;
                    if project.deleted && input.additional_directories.is_none() {
                        return Err(Error::new("project.deleted"));
                    }
                    if project.host_id != owner_host {
                        return Err(Error::new("project.cross-host-move"));
                    }
                    if input.additional_directories.is_none()
                        && !project
                            .roots
                            .iter()
                            .any(|root| root.root_path == input.task.workspace_path)
                    {
                        return Err(Error::new("project.cwd-not-in-roots"));
                    }
                    let execution_directories = match &input.additional_directories {
                        Some(directories) => Some(
                            serde_json::to_string(directories).map_err(|error| {
                                Error::new(format!(
                                    "Unable to serialize execution directories: {error}"
                                ))
                            })?,
                        ),
                        None => None,
                    };
                    conn.execute(
                        "INSERT INTO tasks(workspace_key,workspace_path,workspace_identity,task_id,created_at,updated_at,host_id,root_path,project_id,handoff_pending,execution_directories,worktree_root) VALUES(?,?,?,?,0,0,?,?,?,?,?,?)",
                        params![
                            key,
                            input.task.workspace_path,
                            input.task.workspace_identity,
                            input.task.task_id,
                            owner_host,
                            input.cwd,
                            project_id,
                            OWNERSHIP_DECIDED,
                            execution_directories,
                            input.worktree_root,
                        ],
                    )
                    .map_err(sql_error)?;
                }
                Ok(())
            })
        })
    }

    fn release_reserved_task(&self, task: &WorktreeTaskRef) -> Result<TaskReleaseOutcome, Error> {
        let db = self.shared_db()?;
        let owner_host = self.owner_host().to_owned();
        db.with(|conn| {
            write_transaction(conn, |conn| {
                let key = resolve_workspace_key(&task.workspace_path, task.workspace_identity.as_deref());
                let row: Option<(Option<String>, Option<i64>)> = conn
                    .query_row(
                        "SELECT host_id,cli_created_at FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![key, task.task_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(sql_error)?;
                if let Some((row_host, cli_created_at)) = &row {
                    if row_host.as_deref() != Some(owner_host.as_str()) || cli_created_at.is_some() {
                        return Ok(TaskReleaseOutcome::Kept);
                    }
                    conn.execute(
                        "DELETE FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![key, task.task_id],
                    )
                    .map_err(sql_error)?;
                }
                // The creation receipt is revoked with the reservation.
                conn.execute(
                    "DELETE FROM session_creation_commands WHERE workspace_key=? AND session_id=?",
                    params![key, task.task_id],
                )
                .map_err(sql_error)?;
                Ok(if row.is_some() {
                    TaskReleaseOutcome::Released
                } else {
                    TaskReleaseOutcome::Absent
                })
            })
        })
    }

    fn list_tasks_by_worktree(&self, worktree_root: &str) -> Result<Vec<WorktreeTaskRow>, Error> {
        let db = self.shared_db()?;
        let owner_host = self.owner_host().to_owned();
        db.with(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT task_id,workspace_path,workspace_identity,project_id,cli_title,title,archived,created_at FROM tasks WHERE host_id=? AND worktree_root=? AND deleted=0 AND coalesce(cli_deleted,0)=0 ORDER BY created_at,task_id",
                )
                .map_err(sql_error)?;
            let rows = stmt
                .query_map(params![owner_host, worktree_root], |row| {
                    let cli_title: Option<String> = row.get(4)?;
                    let fallback_title: Option<String> = row.get(5)?;
                    let title = cli_title
                        .filter(|value| !value.is_empty())
                        .or_else(|| fallback_title.filter(|value| !value.is_empty()))
                        .unwrap_or_default();
                    Ok(WorktreeTaskRow {
                        task_id: row.get(0)?,
                        workspace_path: row.get(1)?,
                        workspace_identity: row.get(2)?,
                        project_id: row.get(3)?,
                        title,
                        archived: row.get::<_, i64>(6)? == 1,
                        created_at: row.get(7)?,
                    })
                })
                .map_err(sql_error)?;
            let mut tasks = Vec::new();
            for row in rows {
                tasks.push(row.map_err(sql_error)?);
            }
            Ok(tasks)
        })
    }
}

/// Small in-memory repository for tests that only exercise orchestration.
#[derive(Default)]
pub struct InMemoryWorktreeProjectRepository {
    inner: std::sync::Mutex<InMemoryRepositoryState>,
}

#[derive(Default)]
struct InMemoryRepositoryState {
    projects: Vec<WorktreeProject>,
    tasks: Vec<InMemoryTaskRow>,
}

#[derive(Clone)]
struct InMemoryTaskRow {
    workspace_path: String,
    workspace_identity: Option<String>,
    task_id: String,
    project_id: Option<String>,
    root_path: String,
    worktree_root: Option<String>,
    cli_title: Option<String>,
    title: String,
    archived: bool,
    created_at: i64,
    deleted: bool,
    has_cli_facts: bool,
}

impl InMemoryWorktreeProjectRepository {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_project(&self, project: WorktreeProject) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.projects.push(project);
    }

    /// Seeds a task row with optional CLI facts (simulates an existing session).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_task(
        &self,
        task: &WorktreeTaskRef,
        project_id: Option<&str>,
        root_path: &str,
        worktree_root: Option<&str>,
        cli_title: Option<&str>,
        archived: bool,
        created_at: i64,
        cli_created_at: Option<i64>,
    ) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.tasks.push(InMemoryTaskRow {
            workspace_path: task.workspace_path.clone(),
            workspace_identity: task.workspace_identity.clone(),
            task_id: task.task_id.clone(),
            project_id: project_id.map(str::to_owned),
            root_path: root_path.to_owned(),
            worktree_root: worktree_root.map(str::to_owned),
            cli_title: cli_title.map(str::to_owned),
            title: String::new(),
            archived,
            created_at,
            deleted: false,
            has_cli_facts: cli_created_at.is_some(),
        });
    }

    fn same_key(row: &InMemoryTaskRow, task: &WorktreeTaskRef) -> bool {
        row.workspace_path == task.workspace_path
            && row.workspace_identity == task.workspace_identity
            && row.task_id == task.task_id
    }
}

impl WorktreeProjectRepository for InMemoryWorktreeProjectRepository {
    fn read_projects(&self) -> Result<Vec<WorktreeProject>, Error> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(state.projects.clone())
    }

    fn resolve_session_directories(
        &self,
        task: &WorktreeTaskRef,
    ) -> Result<WorktreeSessionDirectories, Error> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let row = state
            .tasks
            .iter()
            .find(|row| !row.deleted && Self::same_key(row, task));
        let cwd = row
            .map(|row| row.root_path.clone())
            .unwrap_or_else(|| task.workspace_path.clone());
        let workspace_path = match row {
            Some(row) if row.worktree_root.is_some() => row.workspace_path.clone(),
            _ => cwd.clone(),
        };
        let project_id = row.and_then(|row| row.project_id.clone());
        Ok(WorktreeSessionDirectories {
            workspace_path: workspace_path.clone(),
            cwd: if workspace_path != cwd {
                Some(cwd)
            } else {
                None
            },
            workspace_identity: row
                .and_then(|row| row.workspace_identity.clone())
                .or_else(|| task.workspace_identity.clone()),
            additional_directories: Vec::new(),
            project_id,
        })
    }

    fn reserve_created_task(&self, input: &ReserveCreatedTaskInput) -> Result<(), Error> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if input.task.workspace_path.is_empty() && input.task.task_id.is_empty() {
            return Err(Error::new("project.worktree-placement-incomplete"));
        }
        if state
            .tasks
            .iter()
            .any(|row| Self::same_key(row, &input.task))
        {
            return Ok(());
        }
        state.tasks.push(InMemoryTaskRow {
            workspace_path: input.task.workspace_path.clone(),
            workspace_identity: input.task.workspace_identity.clone(),
            task_id: input.task.task_id.clone(),
            project_id: input.project_id.clone(),
            root_path: input.cwd.clone(),
            worktree_root: Some(input.worktree_root.clone()),
            cli_title: None,
            title: String::new(),
            archived: false,
            created_at: 0,
            deleted: false,
            has_cli_facts: false,
        });
        Ok(())
    }

    fn release_reserved_task(&self, task: &WorktreeTaskRef) -> Result<TaskReleaseOutcome, Error> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(index) = state.tasks.iter().position(|row| Self::same_key(row, task)) else {
            return Ok(TaskReleaseOutcome::Absent);
        };
        if state.tasks[index].has_cli_facts {
            return Ok(TaskReleaseOutcome::Kept);
        }
        state.tasks.remove(index);
        Ok(TaskReleaseOutcome::Released)
    }

    fn list_tasks_by_worktree(&self, worktree_root: &str) -> Result<Vec<WorktreeTaskRow>, Error> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut tasks: Vec<WorktreeTaskRow> = state
            .tasks
            .iter()
            .filter(|row| !row.deleted && row.worktree_root.as_deref() == Some(worktree_root))
            .map(|row| WorktreeTaskRow {
                task_id: row.task_id.clone(),
                workspace_path: row.workspace_path.clone(),
                workspace_identity: row.workspace_identity.clone(),
                project_id: row.project_id.clone(),
                title: row
                    .cli_title
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .or(if row.title.is_empty() {
                        None
                    } else {
                        Some(row.title.as_str())
                    })
                    .unwrap_or_default()
                    .to_owned(),
                archived: row.archived,
                created_at: row.created_at,
            })
            .collect();
        tasks.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.task_id.cmp(&right.task_id))
        });
        Ok(tasks)
    }
}

/// Helper used by tests to create a worktree task ref.
pub fn worktree_task_ref(
    workspace_path: impl Into<String>,
    workspace_identity: Option<String>,
    task_id: impl Into<String>,
) -> WorktreeTaskRef {
    WorktreeTaskRef {
        workspace_path: workspace_path.into(),
        workspace_identity: workspace_identity
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        task_id: task_id.into(),
    }
}
