//! WitCode v4.2.0 native Rust Host services for projects, task groups and the
//! window controller.
//!
//! Implemented channels:
//!
//! - `project` / `window-project` (`IProjectService`, 12 methods each)
//! - `task-groups` (`ITaskGroupService`, 5 methods)
//! - `window-controller` (`IWindowControllerService`, 12 methods + 3 events)
//! - `window-project-changes` (`IWindowProjectChangesService`, capabilities + `onDidChange`)
//!
//! Persistence uses the migrated `tasks-index.sqlite` layout from `witcode-storage`
//! (project tables, task groups, admissions, purge receipts, tasks). CLI session
//! files and databases are read/removed under the `WitcodePaths` data roots for
//! project data measurement and archived-task permanent deletion.

pub mod channels;
pub mod db;
pub mod error;
pub mod hub;
pub mod paths;
pub mod project_data;
pub mod project_repo;
pub mod project_service;
pub mod task_groups;
pub mod window_controller;
pub mod window_project;
pub mod wire;

use std::sync::Arc;

use witcode_storage::paths::WitcodePaths;

use crate::db::SharedDb;
use crate::error::ProjectResult;
use crate::project_service::ProjectService;
use crate::task_groups::TaskGroupService;
use crate::window_controller::{DisplayOrderStore, WindowControllerService};
use crate::window_project::WindowProjectService;

pub use channels::{
    implemented_channel_names, register_all, register_project_channel,
    register_task_groups_channel, register_window_controller_channel,
    register_window_project_changes_channel, register_window_project_channel, ProjectChannel,
    TaskGroupsChannel, WindowControllerChannel, WindowProjectChangesChannel, WindowProjectChannel,
};
pub use db::SharedDb as ProjectSharedDb;
pub use error::{plain, Error as ProjectError, ProjectResult as ProjectServiceResult};
pub use hub::{ChangeHub, STATE_PROJECTS, STATE_TASK_GROUPS};
pub use paths::FileEntry;
pub use project_data::{
    validate_managed_child, LocalProjectDataPort, MeasureOutput, MeasuredDirectory,
    MeasuredSession, ProjectDataPort, ProjectDataSession, PurgeDirectoriesOutput,
    PurgeSessionsOutput, SessionDeletionPreview, SessionDeletionResult,
};
pub use project_repo::{
    ProjectDirectories, ProjectRoot, ProjectTaskRef, ProjectTree, SaveProjectInput, VirtualProject,
};
pub use project_service::{
    DeleteProjectDataResult, MeasureProjectDataResult, ProjectDataMeasure, ProjectServiceOptions,
    ReadDirectoryResult,
};
pub use task_groups::{
    GroupTaskFact, GroupTaskRef, TaskGroup, TaskGroupMember, TaskGroupOrderEntry,
    TaskGroupStructure,
};
pub use window_controller::{
    normalize_project_display_order, InMemoryWindowBackend, NoopWindowBackend,
    ProjectDisplayOrderKey, TaskAddress, TaskMembership, WindowBackend,
    WindowControllerServiceOptions, WindowHostControllerTaskRow, WorkspaceFact,
};
pub use window_project::WindowProjectChangesService;
pub use wire::{args_from_value, value_to_json};

/// Aggregate of the five Host services sharing one tasks-index database, change
/// hub, data directory and display-order store.
pub struct ProjectHost {
    pub paths: WitcodePaths,
    pub shared_db: Arc<SharedDb>,
    pub change_hub: Arc<ChangeHub>,
    pub display_order: Arc<DisplayOrderStore>,
    pub backend: Arc<dyn WindowBackend>,
    pub project: Arc<ProjectService>,
    pub window_project: Arc<WindowProjectService>,
    pub task_groups: Arc<TaskGroupService>,
    pub window_controller: Arc<WindowControllerService>,
    pub window_project_changes: Arc<WindowProjectChangesService>,
}

impl ProjectHost {
    /// Creates all five services rooted at `paths` (`WitcodePaths::with_base_dir`
    /// is suitable for tests).
    pub fn new(paths: WitcodePaths) -> ProjectResult<Self> {
        Self::with_backend(paths, None)
    }

    pub fn with_backend(
        paths: WitcodePaths,
        backend: Option<Arc<dyn WindowBackend>>,
    ) -> ProjectResult<Self> {
        let shared_db = Arc::new(SharedDb::open(&paths)?);
        let change_hub = ChangeHub::new();
        let display_order = DisplayOrderStore::new();
        let backend: Arc<dyn WindowBackend> =
            backend.unwrap_or_else(|| Arc::new(window_controller::InMemoryWindowBackend::new()));

        let mut project_options = ProjectServiceOptions::from_paths(paths.clone());
        project_options.shared_db = Some(Arc::clone(&shared_db));
        project_options.change_hub = Some(Arc::clone(&change_hub));
        let project = Arc::new(ProjectService::with_options(project_options)?);
        let window_project = Arc::new(WindowProjectService::with_display_order(
            Arc::clone(&project),
            Arc::clone(&display_order),
        ));
        let task_groups = Arc::new(TaskGroupService::new(
            Arc::clone(&shared_db),
            Arc::clone(project.repository()),
            Arc::clone(&change_hub),
        ));
        let mut controller_options = WindowControllerServiceOptions::from_paths(paths.clone());
        controller_options.shared_db = Some(Arc::clone(&shared_db));
        controller_options.repository = Some(Arc::clone(project.repository()));
        controller_options.change_hub = Some(Arc::clone(&change_hub));
        controller_options.data_port = Some(project.data_port());
        controller_options.backend = Some(Arc::clone(&backend));
        controller_options.display_order = Some(Arc::clone(&display_order));
        let window_controller =
            Arc::new(WindowControllerService::with_options(controller_options)?);
        let window_project_changes =
            Arc::new(WindowProjectChangesService::new(Arc::clone(&change_hub)));
        Ok(Self {
            paths,
            shared_db,
            change_hub,
            display_order,
            backend,
            project,
            window_project,
            task_groups,
            window_controller,
            window_project_changes,
        })
    }

    /// Registers all five channels on `server`.
    pub fn register<C: Send + Sync + 'static>(&self, server: &witcode_rpc::ChannelServer<C>) {
        crate::channels::register_all(server, self);
    }
}
