//! `witcode-rpc` channel handlers for the five Host services implemented by this crate.
//!
//! Dispatch follows upstream `ProxyChannel.fromService`: the RPC argument is a
//! positional argument array, results are JSON values (`Value::Undefined` for
//! `void`), unknown methods return `Method not found: <command>` and unknown
//! events return `Event not found: <event>`.

use std::sync::Arc;

use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::SERVICE_CHANNELS;

use crate::error::ProjectResult;
use crate::project_repo::{ProjectDirectories, ProjectTaskRef, ProjectTree, VirtualProject};
use crate::project_service::{
    DeleteProjectDataResult, MeasureProjectDataResult, ProjectService, ReadDirectoryResult,
};
use crate::task_groups::TaskGroupService;
use crate::window_controller::WindowControllerService;
use crate::window_project::{WindowProjectChangesService, WindowProjectService};
use crate::wire::{
    args_from_value, event_not_found, invalid_input, json_to_value, method_not_found, optional_arg,
    required_arg, string_array, to_wire,
};

fn shared_channel_name(key: &str) -> &'static str {
    SERVICE_CHANNELS
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, name)| *name)
        .expect("witcode-shared SERVICE_CHANNELS must contain the WitCode v4.2 service key")
}

fn channel_name_project() -> &'static str {
    shared_channel_name("Project")
}

fn channel_name_task_groups() -> &'static str {
    shared_channel_name("TaskGroups")
}

fn channel_name_window_project() -> &'static str {
    shared_channel_name("WindowProject")
}

fn channel_name_window_controller() -> &'static str {
    shared_channel_name("WindowController")
}

fn channel_name_window_project_changes() -> &'static str {
    shared_channel_name("WindowProjectChanges")
}

// ── Arg helpers ──────────────────────────────────────────────────────────────

fn string_arg_json(value: &Json, name: &str) -> Result<String, Error> {
    match value {
        Json::String(text) => Ok(text.clone()),
        _ => Err(invalid_input(format!("{name} must be a string"))),
    }
}

fn json_string_arg(args: &[&Value], index: usize, name: &str) -> Result<String, Error> {
    let value = required_arg(args, index, name)?;
    string_arg_json(&value, name)
}

fn optional_string_json(
    args: &[&Value],
    index: usize,
    name: &str,
) -> Result<Option<String>, Error> {
    match optional_arg(args, index) {
        None => Ok(None),
        Some(value) => match value {
            Json::String(text) => Ok(Some(text)),
            _ => Err(invalid_input(format!("{name} must be a string"))),
        },
    }
}

fn required_json_args(args: &[&Value], index: usize, name: &str) -> Result<Json, Error> {
    required_arg(args, index, name)
}

fn optional_json_args(args: &[&Value], index: usize) -> Option<Json> {
    optional_arg(args, index)
}

fn string_array_arg(args: &[&Value], index: usize, name: &str) -> Result<Vec<String>, Error> {
    let value = required_arg(args, index, name)?;
    string_array(&value, name, "arguments")
}

// ── Project / WindowProject ──────────────────────────────────────────────────

trait ProjectLike {
    fn read_directory(&self, params: Option<&Json>) -> ProjectResult<ReadDirectoryResult>;
    fn read_projects(&self, params: Option<&Json>) -> ProjectResult<Vec<VirtualProject>>;
    fn read_tree(&self, params: Option<&Json>) -> ProjectResult<ProjectTree>;
    fn save_project(&self, input: &Json) -> ProjectResult<VirtualProject>;
    fn delete_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<()>;
    fn restore_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<VirtualProject>;
    fn move_task(&self, input: &Json) -> ProjectResult<()>;
    fn reorder_projects(&self, ids: &[String], host_id: Option<&str>) -> ProjectResult<()>;
    fn resolve_session_directories(
        &self,
        task: &ProjectTaskRef,
        host_id: Option<&str>,
    ) -> ProjectResult<ProjectDirectories>;
    fn prepare_session(&self, params: Option<&Json>) -> ProjectResult<ProjectDirectories>;
    fn measure_project_data(
        &self,
        ids: &[String],
        host_id: Option<&str>,
    ) -> ProjectResult<MeasureProjectDataResult>;
    fn delete_project_data(
        &self,
        id: &str,
        host_id: Option<&str>,
    ) -> ProjectResult<DeleteProjectDataResult>;
}

impl ProjectLike for ProjectService {
    fn read_directory(&self, params: Option<&Json>) -> ProjectResult<ReadDirectoryResult> {
        ProjectService::read_directory(self, params)
    }
    fn read_projects(&self, params: Option<&Json>) -> ProjectResult<Vec<VirtualProject>> {
        ProjectService::read_projects(self, params)
    }
    fn read_tree(&self, params: Option<&Json>) -> ProjectResult<ProjectTree> {
        ProjectService::read_tree(self, params)
    }
    fn save_project(&self, input: &Json) -> ProjectResult<VirtualProject> {
        ProjectService::save_project(self, input)
    }
    fn delete_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<()> {
        ProjectService::delete_project(self, id, host_id)
    }
    fn restore_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<VirtualProject> {
        ProjectService::restore_project(self, id, host_id)
    }
    fn move_task(&self, input: &Json) -> ProjectResult<()> {
        ProjectService::move_task(self, input)
    }
    fn reorder_projects(&self, ids: &[String], host_id: Option<&str>) -> ProjectResult<()> {
        ProjectService::reorder_projects(self, ids, host_id)
    }
    fn resolve_session_directories(
        &self,
        task: &ProjectTaskRef,
        host_id: Option<&str>,
    ) -> ProjectResult<ProjectDirectories> {
        ProjectService::resolve_session_directories(self, task, host_id)
    }
    fn prepare_session(&self, params: Option<&Json>) -> ProjectResult<ProjectDirectories> {
        ProjectService::prepare_session(self, params)
    }
    fn measure_project_data(
        &self,
        ids: &[String],
        host_id: Option<&str>,
    ) -> ProjectResult<MeasureProjectDataResult> {
        ProjectService::measure_project_data(self, ids, host_id)
    }
    fn delete_project_data(
        &self,
        id: &str,
        host_id: Option<&str>,
    ) -> ProjectResult<DeleteProjectDataResult> {
        ProjectService::delete_project_data(self, id, host_id)
    }
}

impl ProjectLike for WindowProjectService {
    fn read_directory(&self, params: Option<&Json>) -> ProjectResult<ReadDirectoryResult> {
        WindowProjectService::read_directory(self, params)
    }
    fn read_projects(&self, params: Option<&Json>) -> ProjectResult<Vec<VirtualProject>> {
        WindowProjectService::read_projects(self, params)
    }
    fn read_tree(&self, params: Option<&Json>) -> ProjectResult<ProjectTree> {
        WindowProjectService::read_tree(self, params)
    }
    fn save_project(&self, input: &Json) -> ProjectResult<VirtualProject> {
        WindowProjectService::save_project(self, input)
    }
    fn delete_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<()> {
        WindowProjectService::delete_project(self, id, host_id)
    }
    fn restore_project(&self, id: &str, host_id: Option<&str>) -> ProjectResult<VirtualProject> {
        WindowProjectService::restore_project(self, id, host_id)
    }
    fn move_task(&self, input: &Json) -> ProjectResult<()> {
        WindowProjectService::move_task(self, input)
    }
    fn reorder_projects(&self, ids: &[String], host_id: Option<&str>) -> ProjectResult<()> {
        WindowProjectService::reorder_projects(self, ids, host_id)
    }
    fn resolve_session_directories(
        &self,
        task: &ProjectTaskRef,
        host_id: Option<&str>,
    ) -> ProjectResult<ProjectDirectories> {
        WindowProjectService::resolve_session_directories(self, task, host_id)
    }
    fn prepare_session(&self, params: Option<&Json>) -> ProjectResult<ProjectDirectories> {
        WindowProjectService::prepare_session(self, params)
    }
    fn measure_project_data(
        &self,
        ids: &[String],
        host_id: Option<&str>,
    ) -> ProjectResult<MeasureProjectDataResult> {
        WindowProjectService::measure_project_data(self, ids, host_id)
    }
    fn delete_project_data(
        &self,
        id: &str,
        host_id: Option<&str>,
    ) -> ProjectResult<DeleteProjectDataResult> {
        WindowProjectService::delete_project_data(self, id, host_id)
    }
}

fn dispatch_project_like<S: ProjectLike>(
    service: &S,
    command: &str,
    arg: &Value,
) -> Result<Value, Error> {
    let args = args_from_value(arg);
    match command {
        "readDirectory" => {
            let params = optional_json_args(&args, 0);
            to_wire(&service.read_directory(params.as_ref())?)
        }
        "readProjects" => {
            let params = optional_json_args(&args, 0);
            to_wire(&service.read_projects(params.as_ref())?)
        }
        "readTree" => {
            let params = optional_json_args(&args, 0);
            to_wire(&service.read_tree(params.as_ref())?)
        }
        "saveProject" => {
            let input = required_json_args(&args, 0, "input")?;
            to_wire(&service.save_project(&input)?)
        }
        "deleteProject" => {
            let id = json_string_arg(&args, 0, "id")?;
            let host_id = optional_string_json(&args, 1, "hostId")?;
            service.delete_project(&id, host_id.as_deref())?;
            Ok(Value::Undefined)
        }
        "restoreProject" => {
            let id = json_string_arg(&args, 0, "id")?;
            let host_id = optional_string_json(&args, 1, "hostId")?;
            to_wire(&service.restore_project(&id, host_id.as_deref())?)
        }
        "moveTask" => {
            let input = required_json_args(&args, 0, "input")?;
            service.move_task(&input)?;
            Ok(Value::Undefined)
        }
        "reorderProjects" => {
            let ids = string_array_arg(&args, 0, "ids")?;
            let host_id = optional_string_json(&args, 1, "hostId")?;
            service.reorder_projects(&ids, host_id.as_deref())?;
            Ok(Value::Undefined)
        }
        "resolveSessionDirectories" => {
            let task_json = required_json_args(&args, 0, "task")?;
            let task = crate::project_service::parse_task_ref(&task_json, "task")?;
            let host_id = optional_string_json(&args, 1, "hostId")?;
            to_wire(&service.resolve_session_directories(&task, host_id.as_deref())?)
        }
        "prepareSession" => {
            let params = optional_json_args(&args, 0);
            to_wire(&service.prepare_session(params.as_ref())?)
        }
        "measureProjectData" => {
            let ids = string_array_arg(&args, 0, "ids")?;
            let host_id = optional_string_json(&args, 1, "hostId")?;
            to_wire(&service.measure_project_data(&ids, host_id.as_deref())?)
        }
        "deleteProjectData" => {
            let id = json_string_arg(&args, 0, "id")?;
            let host_id = optional_string_json(&args, 1, "hostId")?;
            to_wire(&service.delete_project_data(&id, host_id.as_deref())?)
        }
        other => Err(method_not_found(other)),
    }
}

pub struct ProjectChannel {
    service: Arc<ProjectService>,
}

impl ProjectChannel {
    pub fn new(service: Arc<ProjectService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_project()
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ProjectChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { dispatch_project_like(self.service.as_ref(), command, &arg) })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

pub struct WindowProjectChannel {
    service: Arc<WindowProjectService>,
}

impl WindowProjectChannel {
    pub fn new(service: Arc<WindowProjectService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_window_project()
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for WindowProjectChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { dispatch_project_like(self.service.as_ref(), command, &arg) })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

// ── TaskGroups ───────────────────────────────────────────────────────────────

pub struct TaskGroupsChannel {
    service: Arc<TaskGroupService>,
}

impl TaskGroupsChannel {
    pub fn new(service: Arc<TaskGroupService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_task_groups()
    }

    fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "read" => to_wire(&self.service.read()?),
            "save" => {
                let input = required_json_args(&args, 0, "input")?;
                to_wire(&self.service.save(&input)?)
            }
            "ungroup" => {
                let id_arg = required_json_args(&args, 0, "id")?;
                self.service.ungroup(&id_arg)?;
                Ok(Value::Undefined)
            }
            "move" => {
                let input = required_json_args(&args, 0, "input")?;
                self.service.move_node(&input)?;
                Ok(Value::Undefined)
            }
            "admit" => {
                let input = required_json_args(&args, 0, "input")?;
                self.service.admit(&input)?;
                Ok(Value::Undefined)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for TaskGroupsChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg) })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

// ── WindowController ─────────────────────────────────────────────────────────

pub struct WindowControllerChannel {
    service: Arc<WindowControllerService>,
}

impl WindowControllerChannel {
    pub fn new(service: Arc<WindowControllerService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_window_controller()
    }

    fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "deleteArchivedTask" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(Value::Bool(self.service.delete_archived_task(&params)?))
            }
            "deleteArchivedTasks" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(self.service.delete_archived_tasks(&params)?))
            }
            "getTaskMeta" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(self.service.get_task_meta(&params)?))
            }
            "listTaskList" => {
                let query = required_json_args(&args, 0, "query")?;
                Ok(json_to_value(self.service.list_task_list(&query)?))
            }
            "mutateTask" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(self.service.mutate_task(&params)?))
            }
            "permanentlyDeleteArchivedTask" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(
                    self.service.permanently_delete_archived_task(&params)?,
                ))
            }
            "previewArchivedTaskDeletion" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(
                    self.service.preview_archived_task_deletion(&params)?,
                ))
            }
            "previewArchivedTaskDeletions" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(
                    self.service.preview_archived_task_deletions(&params)?,
                ))
            }
            "resyncControllerV4" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(self.service.resync_controller_v4(&params)?))
            }
            "setProjectDisplayOrder" => {
                let params = required_json_args(&args, 0, "params")?;
                self.service.set_project_display_order(&params)?;
                Ok(Value::Undefined)
            }
            "subscribeControllerV4" => {
                let params = required_json_args(&args, 0, "params")?;
                Ok(json_to_value(
                    self.service.subscribe_controller_v4(&params)?,
                ))
            }
            "unsubscribeControllerV4" => {
                let params = required_json_args(&args, 0, "params")?;
                self.service.unsubscribe_controller_v4(&params)?;
                Ok(Value::Undefined)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for WindowControllerChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg) })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.service.subscribe_event(event, listener)
    }
}

// ── WindowProjectChanges ─────────────────────────────────────────────────────

pub struct WindowProjectChangesChannel {
    service: Arc<WindowProjectChangesService>,
}

impl WindowProjectChangesChannel {
    pub fn new(service: Arc<WindowProjectChangesService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        channel_name_window_project_changes()
    }

    fn dispatch(&self, command: &str, _arg: &Value) -> Result<Value, Error> {
        match command {
            "getCapabilities" => Ok(json_to_value(self.service.get_capabilities())),
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for WindowProjectChangesChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg) })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.service.subscribe(event, listener)
    }
}

// ── Registration ─────────────────────────────────────────────────────────────

pub fn register_project_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<ProjectService>,
) {
    server.register_channel(
        channel_name_project(),
        Arc::new(ProjectChannel::new(service)),
    );
}

pub fn register_window_project_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<WindowProjectService>,
) {
    server.register_channel(
        channel_name_window_project(),
        Arc::new(WindowProjectChannel::new(service)),
    );
}

pub fn register_task_groups_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<TaskGroupService>,
) {
    server.register_channel(
        channel_name_task_groups(),
        Arc::new(TaskGroupsChannel::new(service)),
    );
}

pub fn register_window_controller_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<WindowControllerService>,
) {
    server.register_channel(
        channel_name_window_controller(),
        Arc::new(WindowControllerChannel::new(service)),
    );
}

pub fn register_window_project_changes_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<WindowProjectChangesService>,
) {
    server.register_channel(
        channel_name_window_project_changes(),
        Arc::new(WindowProjectChangesChannel::new(service)),
    );
}

/// Registers all five channels from a [`crate::ProjectHost`] service set.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    host: &crate::ProjectHost,
) {
    register_project_channel(server, Arc::clone(&host.project));
    register_window_project_channel(server, Arc::clone(&host.window_project));
    register_task_groups_channel(server, Arc::clone(&host.task_groups));
    register_window_controller_channel(server, Arc::clone(&host.window_controller));
    register_window_project_changes_channel(server, Arc::clone(&host.window_project_changes));
}

pub fn implemented_channel_names() -> [&'static str; 5] {
    [
        channel_name_project(),
        channel_name_task_groups(),
        channel_name_window_project(),
        channel_name_window_controller(),
        channel_name_window_project_changes(),
    ]
}
