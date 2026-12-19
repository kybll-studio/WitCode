//! `window-project` and `window-project-changes` services.

use std::sync::Arc;

use serde_json::Value as Json;
use witcode_rpc::{EventListener, Subscription, Value};

use crate::error::ProjectResult;
use crate::hub::{ChangeHub, STATE_PROJECTS};
use crate::project_repo::{ProjectDirectories, ProjectTaskRef, ProjectTree, VirtualProject};
use crate::project_service::{
    DeleteProjectDataResult, MeasureProjectDataResult, ProjectService, ReadDirectoryResult,
};
use crate::window_controller::DisplayOrderStore;

/// Window-facing project service. Upstream desktop windows use the same
/// authoritative `IProjectService` implementation as the `project` channel.
pub struct WindowProjectService {
    project: Arc<ProjectService>,
    display_order: Option<Arc<DisplayOrderStore>>,
}

impl WindowProjectService {
    pub fn new(project: Arc<ProjectService>) -> Self {
        Self {
            project,
            display_order: None,
        }
    }

    pub fn with_display_order(
        project: Arc<ProjectService>,
        display_order: Arc<DisplayOrderStore>,
    ) -> Self {
        Self {
            project,
            display_order: Some(display_order),
        }
    }

    pub fn project(&self) -> &Arc<ProjectService> {
        &self.project
    }

    pub fn read_directory(&self, params: Option<&Json>) -> ProjectResult<ReadDirectoryResult> {
        self.project.read_directory(params)
    }

    pub fn read_projects(&self, params: Option<&Json>) -> ProjectResult<Vec<VirtualProject>> {
        self.project.read_projects(params)
    }

    pub fn read_tree(&self, params: Option<&Json>) -> ProjectResult<ProjectTree> {
        let mut tree = self.project.read_tree(params)?;
        if let Some(store) = &self.display_order {
            if let Some(order) = store.get() {
                tree.project_order = serde_json::to_value(order).ok();
            }
        }
        Ok(tree)
    }

    pub fn save_project(&self, input: &Json) -> ProjectResult<VirtualProject> {
        self.project.save_project(input)
    }

    pub fn delete_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<()> {
        self.project.delete_project(id, host_id)
    }

    pub fn restore_project(
        &self,
        id: &str,
        host_id: Option<&str>,
    ) -> ProjectResult<VirtualProject> {
        self.project.restore_project(id, host_id)
    }

    pub fn move_task(&self, input: &Json) -> ProjectResult<()> {
        self.project.move_task(input)
    }

    pub fn reorder_projects(&self, ids: &[String], host_id: Option<&str>) -> ProjectResult<()> {
        self.project.reorder_projects(ids, host_id)
    }

    pub fn resolve_session_directories(
        &self,
        task: &ProjectTaskRef,
        host_id: Option<&str>,
    ) -> ProjectResult<ProjectDirectories> {
        self.project.resolve_session_directories(task, host_id)
    }

    pub fn prepare_session(&self, params: Option<&Json>) -> ProjectResult<ProjectDirectories> {
        self.project.prepare_session(params)
    }

    pub fn measure_project_data(
        &self,
        ids: &[String],
        host_id: Option<&str>,
    ) -> ProjectResult<MeasureProjectDataResult> {
        self.project.measure_project_data(ids, host_id)
    }

    pub fn delete_project_data(
        &self,
        id: &str,
        host_id: Option<&str>,
    ) -> ProjectResult<DeleteProjectDataResult> {
        self.project.delete_project_data(id, host_id)
    }
}

/// `window-project-changes` service: capabilities probe + `onDidChange` forwarding
/// of the Host `state:projects` broadcast.
pub struct WindowProjectChangesService {
    changes: Arc<ChangeHub>,
}

impl WindowProjectChangesService {
    pub fn new(changes: Arc<ChangeHub>) -> Self {
        Self { changes }
    }

    pub fn get_capabilities(&self) -> Json {
        serde_json::json!({ "version": 1 })
    }

    pub fn subscribe(
        &self,
        event: &str,
        listener: EventListener,
    ) -> Result<Subscription, witcode_rpc::Error> {
        if event != "onDidChange" {
            return Err(crate::wire::event_not_found(event));
        }
        Ok(self.changes.subscribe(STATE_PROJECTS, listener))
    }
}

/// Convenience helper mirroring upstream `createWindowProjectChangesService`:
/// invokes the listener with `undefined` (`Event<void>`) whenever `state:projects`
/// is broadcast.
pub fn on_did_change_payload() -> Value {
    Value::Undefined
}
