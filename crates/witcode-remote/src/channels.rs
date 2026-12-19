//! `witcode-rpc` ServiceChannel adapters for the four remote services.
//!
//! Each adapter owns an `Arc` to its service, accepts positional arguments as a
//! `Value::Array`, maps unknown methods/events to the upstream
//! `Method not found: <command>` / `Event not found: <event>` errors, and
//! converts structured [`ServiceError`]s into RPC error payloads.

use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels;

use crate::error::ServiceError;
use crate::management::SourceServerManagementService;
use crate::model::{
    MigrationPathAction, RemoteProjectCache, ResolveWorkspaceRequest, SourceServerUpdateRequest,
    UpdateConnectionProfileInput,
};
use crate::projects::RemoteProjectService;
use crate::wire::json_type_name;
use crate::wire::{
    event_not_found, json_to_value, method_not_found, optional_arg, required_arg, string_arg,
    value_to_json,
};
use crate::workspace::SourceServerWorkspaceService;

/// Methods implemented by the `source-server-management` channel.
pub const SOURCE_SERVER_MANAGEMENT_METHODS: [&str; 21] = [
    "abandonWorkspaceMigration",
    "cancelSourceUpdate",
    "confirmIdentityChange",
    "connectProfile",
    "disconnectSource",
    "ensureConversationWorkspace",
    "exportMigrationReport",
    "getMigrationReport",
    "getRecentOperationLogs",
    "getSnapshot",
    "getSourceRunningTasks",
    "removeProfile",
    "removeSourceServer",
    "renameProfile",
    "renameSource",
    "restartSource",
    "retryWorkspaceMigration",
    "setPreferredProfile",
    "stopSource",
    "updateProfile",
    "updateSource",
];

/// Events emitted by the `source-server-management` channel.
pub const SOURCE_SERVER_MANAGEMENT_EVENTS: [&str; 3] = [
    "onDidAppendOperationLog",
    "onDidChangeDirectory",
    "onDidChangeState",
];

/// Methods implemented by the `source-server-workspace` channel.
pub const SOURCE_SERVER_WORKSPACE_METHODS: [&str; 6] = [
    "abandonFailedWorkspace",
    "getAbandonedPathCount",
    "getFailedPathCount",
    "listMigrationReports",
    "resolveWorkspace",
    "retryWorkspaceMigration",
];

/// Methods implemented by the `remote-projects` / `window-remote-projects` channels.
pub const REMOTE_PROJECT_METHODS: [&str; 9] = [
    "addEntry",
    "bindHost",
    "connectHost",
    "readDirectory",
    "refreshEntry",
    "removeEntry",
    "removeHost",
    "saveHost",
    "updateHost",
];

/// Returns the four channel names implemented by this crate.
pub fn implemented_channel_names() -> [&'static str; 4] {
    [
        service_channels::SOURCE_SERVER_MANAGEMENT,
        service_channels::SOURCE_SERVER_WORKSPACE,
        service_channels::REMOTE_PROJECTS,
        service_channels::WINDOW_REMOTE_PROJECTS,
    ]
}

fn rpc_error(error: ServiceError) -> Error {
    error.into_rpc()
}

fn call_args<'a>(arg: &'a Value, command: &str) -> Result<Vec<&'a Value>, Error> {
    match arg {
        Value::Array(items) => Ok(items.iter().collect()),
        Value::Undefined | Value::Null => Ok(Vec::new()),
        other => Err(Error::new(format!(
            "{command} expects positional arguments in an array (got {})",
            json_type_name(&value_to_json(other))
        ))),
    }
}

fn arg_string(args: &[&Value], index: usize, name: &str) -> Result<String, Error> {
    let value = required_arg(args, index, name)?;
    string_arg(value, name)
}

fn arg_object(args: &[&Value], index: usize, name: &str) -> Result<serde_json::Value, Error> {
    let value = required_arg(args, index, name)?;
    let json = value_to_json(value);
    if !json.is_object() {
        return Err(Error::new(format!(
            "{name} must be an object (got {})",
            json_type_name(&json)
        )));
    }
    Ok(json)
}

fn optional_object_arg(
    args: &[&Value],
    index: usize,
    name: &str,
) -> Result<Option<serde_json::Value>, Error> {
    match optional_arg(args, index) {
        None | Some(Value::Undefined) | Some(Value::Null) => Ok(None),
        Some(value) => {
            let json = value_to_json(value);
            if !json.is_object() {
                return Err(Error::new(format!(
                    "{name} must be an object (got {})",
                    json_type_name(&json)
                )));
            }
            Ok(Some(json))
        }
    }
}

fn parse_snapshot_request(args: &[&Value]) -> Result<Option<bool>, Error> {
    let Some(json) = optional_object_arg(args, 0, "options")? else {
        return Ok(None);
    };
    validated_object(&json, &["refreshMigrationCounts"], "snapshotRequest").map_err(rpc_error)?;
    let refresh = optional_bool_field(&json, "refreshMigrationCounts", "snapshotRequest")
        .map_err(rpc_error)?;
    Ok(Some(refresh.unwrap_or(false)))
}

fn parse_connect_options(args: &[&Value]) -> Result<Option<bool>, Error> {
    let Some(json) = optional_object_arg(args, 1, "options")? else {
        return Ok(None);
    };
    validated_object(&json, &["retainedOnly"], "connectProfileOptions").map_err(rpc_error)?;
    optional_bool_field(&json, "retainedOnly", "connectProfileOptions").map_err(rpc_error)
}

fn validated_object<'a>(
    value: &'a serde_json::Value,
    allowed: &[&str],
    context: &str,
) -> Result<&'a serde_json::Map<String, serde_json::Value>, ServiceError> {
    let object = crate::model::expect_object(value, context)?;
    crate::model::reject_unknown_fields(object, allowed, context)?;
    Ok(object)
}

fn optional_bool_field(
    value: &serde_json::Value,
    key: &str,
    context: &str,
) -> Result<Option<bool>, ServiceError> {
    let object = crate::model::expect_object(value, context)?;
    crate::model::optional_bool_field(object, key, context)
}

fn required_text_field(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    context: &str,
) -> Result<String, ServiceError> {
    crate::model::text_field(object, key, context)
}

fn optional_text_field(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    context: &str,
) -> Result<Option<String>, ServiceError> {
    crate::model::optional_text_field(object, key, context)
}

// ── source-server-management ─────────────────────────────────────────────────

/// Channel adapter for `source-server-management`.
pub struct SourceServerManagementChannel {
    service: Arc<SourceServerManagementService>,
}

impl SourceServerManagementChannel {
    pub fn new(service: Arc<SourceServerManagementService>) -> Self {
        Self { service }
    }

    async fn dispatch_call(&self, command: &str, arg: Value) -> Result<Value, Error> {
        let args = call_args(&arg, command)?;
        match command {
            "abandonWorkspaceMigration" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let workspace_path = arg_string(&args, 1, "workspacePath")?;
                let migration_id = arg_string(&args, 2, "migrationId")?;
                let report = self
                    .service
                    .abandon_workspace_migration(&source_server_id, &workspace_path, &migration_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(report.to_json()))
            }
            "cancelSourceUpdate" => {
                let profile_id = arg_string(&args, 0, "profileId")?;
                let result = self
                    .service
                    .cancel_source_update(&profile_id)
                    .map_err(rpc_error)?;
                Ok(json_to_value(result))
            }
            "confirmIdentityChange" => {
                let profile_id = arg_string(&args, 0, "profileId")?;
                let snapshot = self
                    .service
                    .confirm_identity_change(&profile_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "connectProfile" => {
                let profile_id = arg_string(&args, 0, "profileId")?;
                let retained_only = parse_connect_options(&args)?.unwrap_or(false);
                let snapshot = self
                    .service
                    .connect_profile(&profile_id, retained_only)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "disconnectSource" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let snapshot = self
                    .service
                    .disconnect_source(&source_server_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "ensureConversationWorkspace" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let result = self
                    .service
                    .ensure_conversation_workspace(&source_server_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(result))
            }
            "exportMigrationReport" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let text = self
                    .service
                    .export_migration_report(&source_server_id)
                    .map_err(rpc_error)?;
                Ok(Value::String(text))
            }
            "getMigrationReport" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let report = self
                    .service
                    .get_migration_report(&source_server_id)
                    .map_err(rpc_error)?;
                Ok(json_to_value(report.to_json()))
            }
            "getRecentOperationLogs" => {
                let profile_id = arg_string(&args, 0, "profileId")?;
                let logs = self
                    .service
                    .get_recent_operation_logs(&profile_id)
                    .map_err(rpc_error)?;
                Ok(Value::Array(
                    logs.iter()
                        .map(|entry| json_to_value(entry.to_json()))
                        .collect(),
                ))
            }
            "getSnapshot" => {
                let refresh = parse_snapshot_request(&args)?;
                let snapshot = self.service.get_snapshot(refresh).map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "getSourceRunningTasks" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let result = self
                    .service
                    .get_source_running_tasks(&source_server_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(result))
            }
            "removeProfile" => {
                let profile_id = arg_string(&args, 0, "profileId")?;
                let snapshot = self
                    .service
                    .remove_profile(&profile_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "removeSourceServer" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let snapshot = self
                    .service
                    .remove_source_server(&source_server_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "renameProfile" => {
                let profile_id = arg_string(&args, 0, "profileId")?;
                let display_name = arg_string(&args, 1, "displayName")?;
                let snapshot = self
                    .service
                    .rename_profile(&profile_id, &display_name)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "renameSource" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let display_name = arg_string(&args, 1, "displayName")?;
                let snapshot = self
                    .service
                    .rename_source(&source_server_id, &display_name)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "restartSource" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let snapshot = self
                    .service
                    .restart_source(&source_server_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "retryWorkspaceMigration" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let workspace_path = arg_string(&args, 1, "workspacePath")?;
                let migration_id = arg_string(&args, 2, "migrationId")?;
                let report = self
                    .service
                    .retry_workspace_migration(&source_server_id, &workspace_path, &migration_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(report.to_json()))
            }
            "setPreferredProfile" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let profile_id = arg_string(&args, 1, "profileId")?;
                let snapshot = self
                    .service
                    .set_preferred_profile(&source_server_id, &profile_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "stopSource" => {
                let source_server_id = arg_string(&args, 0, "sourceServerId")?;
                let snapshot = self
                    .service
                    .stop_source(&source_server_id)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "updateProfile" => {
                let json = arg_object(&args, 0, "input")?;
                let input = UpdateConnectionProfileInput::parse(&json).map_err(rpc_error)?;
                let snapshot = self
                    .service
                    .update_profile(input)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            "updateSource" => {
                let json = arg_object(&args, 0, "input")?;
                let request = SourceServerUpdateRequest::parse(&json).map_err(rpc_error)?;
                let snapshot = self
                    .service
                    .update_source(request)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(snapshot.to_json()))
            }
            _ => Err(method_not_found(command)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for SourceServerManagementChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move { self.dispatch_call(&command, arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            "onDidChangeState" => {
                let service = Arc::clone(&self.service);
                let subscription = service.subscribe_state_delta(Arc::new(move |json| {
                    listener(json_to_value(json));
                }));
                let dispose_service = Arc::clone(&self.service);
                Ok(Subscription::new(move || {
                    dispose_service.unsubscribe_state_delta(subscription);
                }))
            }
            "onDidChangeDirectory" => {
                let service = Arc::clone(&self.service);
                let subscription = service.subscribe_directory_delta(Arc::new(move |json| {
                    listener(json_to_value(json));
                }));
                let dispose_service = Arc::clone(&self.service);
                Ok(Subscription::new(move || {
                    dispose_service.unsubscribe_directory_delta(subscription);
                }))
            }
            "onDidAppendOperationLog" => {
                let service = Arc::clone(&self.service);
                let subscription = service.subscribe_operation_log(Arc::new(move |json| {
                    listener(json_to_value(json));
                }));
                let dispose_service = Arc::clone(&self.service);
                Ok(Subscription::new(move || {
                    dispose_service.unsubscribe_operation_log(subscription);
                }))
            }
            _ => Err(event_not_found(event)),
        }
    }
}

// ── source-server-workspace ──────────────────────────────────────────────────

/// Channel adapter for `source-server-workspace`.
pub struct SourceServerWorkspaceChannel {
    service: Arc<SourceServerWorkspaceService>,
}

impl SourceServerWorkspaceChannel {
    pub fn new(service: Arc<SourceServerWorkspaceService>) -> Self {
        Self { service }
    }

    fn dispatch_call(&self, command: &str, arg: Value) -> Result<Value, Error> {
        let args = call_args(&arg, command)?;
        match command {
            "abandonFailedWorkspace" => {
                let json = arg_object(&args, 0, "request")?;
                let request = MigrationPathAction::parse(&json).map_err(rpc_error)?;
                let report = self
                    .service
                    .abandon_failed_workspace(&request)
                    .map_err(rpc_error)?;
                Ok(json_to_value(report.to_json()))
            }
            "getAbandonedPathCount" => {
                let count = self.service.get_abandoned_path_count().map_err(rpc_error)?;
                Ok(json_to_value(serde_json::json!(count)))
            }
            "getFailedPathCount" => {
                let count = self.service.get_failed_path_count().map_err(rpc_error)?;
                Ok(json_to_value(serde_json::json!(count)))
            }
            "listMigrationReports" => {
                let report = self.service.list_migration_reports().map_err(rpc_error)?;
                Ok(json_to_value(report.to_json()))
            }
            "resolveWorkspace" => {
                let json = arg_object(&args, 0, "request")?;
                let request = ResolveWorkspaceRequest::parse(&json).map_err(rpc_error)?;
                let result = self
                    .service
                    .resolve_workspace(&request)
                    .map_err(rpc_error)?;
                Ok(json_to_value(result.to_json()))
            }
            "retryWorkspaceMigration" => {
                let json = arg_object(&args, 0, "request")?;
                let request = MigrationPathAction::parse(&json).map_err(rpc_error)?;
                let report = self
                    .service
                    .retry_workspace_migration(&request)
                    .map_err(rpc_error)?;
                Ok(json_to_value(report.to_json()))
            }
            _ => Err(method_not_found(command)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for SourceServerWorkspaceChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move { self.dispatch_call(&command, arg) })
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

// ── remote-projects / window-remote-projects ─────────────────────────────────

/// Channel adapter shared by `remote-projects` and `window-remote-projects`.
pub struct RemoteProjectsChannel {
    service: Arc<RemoteProjectService>,
}

impl RemoteProjectsChannel {
    pub fn new(service: Arc<RemoteProjectService>) -> Self {
        Self { service }
    }

    async fn dispatch_call(&self, command: &str, arg: Value) -> Result<Value, Error> {
        let args = call_args(&arg, command)?;
        match command {
            "addEntry" => {
                let json = arg_object(&args, 0, "input")?;
                let object = validated_object(
                    &json,
                    &["hostId", "expectedMembershipId", "project"],
                    "addEntryInput",
                )
                .map_err(rpc_error)?;
                let host_id =
                    required_text_field(object, "hostId", "addEntryInput").map_err(rpc_error)?;
                let expected_membership_id =
                    optional_text_field(object, "expectedMembershipId", "addEntryInput")
                        .map_err(rpc_error)?;
                let project_value = object
                    .get("project")
                    .ok_or_else(|| Error::new("Missing required field: addEntryInput.project"))?;
                let project = RemoteProjectCache::parse(project_value, "addEntryInput.project")
                    .map_err(rpc_error)?;
                let entry = self
                    .service
                    .add_entry(&host_id, expected_membership_id.as_deref(), project)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(entry.to_json()))
            }
            "bindHost" => {
                let json = arg_object(&args, 0, "input")?;
                let object = validated_object(
                    &json,
                    &["id", "membershipId", "resolvedId", "createDistinctHost"],
                    "bindHostInput",
                )
                .map_err(rpc_error)?;
                let id = required_text_field(object, "id", "bindHostInput").map_err(rpc_error)?;
                let membership_id = required_text_field(object, "membershipId", "bindHostInput")
                    .map_err(rpc_error)?;
                let resolved_id = required_text_field(object, "resolvedId", "bindHostInput")
                    .map_err(rpc_error)?;
                let create_distinct_host =
                    optional_bool_field(&json, "createDistinctHost", "bindHostInput")
                        .map_err(rpc_error)?;
                let host = self
                    .service
                    .bind_host(&id, &membership_id, &resolved_id, create_distinct_host)
                    .await
                    .map_err(rpc_error)?;
                Ok(match host {
                    Some(host) => json_to_value(host.to_json()),
                    None => Value::Null,
                })
            }
            "connectHost" => {
                let id = arg_string(&args, 0, "id")?;
                let host = self.service.connect_host(&id).await.map_err(rpc_error)?;
                Ok(json_to_value(host.to_json()))
            }
            "readDirectory" => {
                let directory = self.service.read_directory().await.map_err(rpc_error)?;
                Ok(json_to_value(directory.to_json()))
            }
            "refreshEntry" => {
                let json = arg_object(&args, 0, "input")?;
                let object = validated_object(
                    &json,
                    &["entryId", "expectedLastSyncedAt", "project"],
                    "refreshEntryInput",
                )
                .map_err(rpc_error)?;
                let entry_id = required_text_field(object, "entryId", "refreshEntryInput")
                    .map_err(rpc_error)?;
                let expected_last_synced_at = match object.get("expectedLastSyncedAt") {
                    Some(serde_json::Value::Null) => None,
                    Some(value) => {
                        let integer = crate::wire::json_integer(value).ok_or_else(|| {
                            Error::new(
                                "refreshEntryInput.expectedLastSyncedAt must be a non-negative integer or null",
                            )
                        })?;
                        if integer < 0 {
                            return Err(Error::new(
                                "refreshEntryInput.expectedLastSyncedAt must be a non-negative integer or null",
                            ));
                        }
                        Some(integer)
                    }
                    None => {
                        return Err(Error::new(
                            "Missing required field: refreshEntryInput.expectedLastSyncedAt",
                        ))
                    }
                };
                let project_value = object.get("project").ok_or_else(|| {
                    Error::new("Missing required field: refreshEntryInput.project")
                })?;
                let project = RemoteProjectCache::parse(project_value, "refreshEntryInput.project")
                    .map_err(rpc_error)?;
                let applied = self
                    .service
                    .refresh_entry(&entry_id, expected_last_synced_at, project)
                    .await
                    .map_err(rpc_error)?;
                Ok(Value::Bool(applied))
            }
            "removeEntry" => {
                let id = arg_string(&args, 0, "id")?;
                self.service.remove_entry(&id).await.map_err(rpc_error)?;
                Ok(Value::Undefined)
            }
            "removeHost" => {
                let id = arg_string(&args, 0, "id")?;
                self.service.remove_host(&id).await.map_err(rpc_error)?;
                Ok(Value::Undefined)
            }
            "saveHost" => {
                let json = arg_object(&args, 0, "input")?;
                let object = validated_object(&json, &["id", "target"], "saveHostInput")
                    .map_err(rpc_error)?;
                let id = required_text_field(object, "id", "saveHostInput").map_err(rpc_error)?;
                let target_value = object
                    .get("target")
                    .ok_or_else(|| Error::new("Missing required field: saveHostInput.target"))?;
                let target = crate::model::parse_remote_target_snapshot(
                    target_value,
                    "saveHostInput.target",
                )
                .map_err(rpc_error)?;
                let host = self
                    .service
                    .save_host(&id, target)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(host.to_json()))
            }
            "updateHost" => {
                let json = arg_object(&args, 0, "input")?;
                let object =
                    validated_object(&json, &["id", "force", "expectedTarget"], "updateHostInput")
                        .map_err(rpc_error)?;
                let id = required_text_field(object, "id", "updateHostInput").map_err(rpc_error)?;
                let force =
                    optional_bool_field(&json, "force", "updateHostInput").map_err(rpc_error)?;
                let expected_target = match object.get("expectedTarget") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(value) => Some(
                        crate::model::SourceServerUpdateTarget::parse(
                            value,
                            "updateHostInput.expectedTarget",
                        )
                        .map_err(rpc_error)?,
                    ),
                };
                let result = self
                    .service
                    .update_host(&id, force, expected_target)
                    .await
                    .map_err(rpc_error)?;
                Ok(json_to_value(result))
            }
            _ => Err(method_not_found(command)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for RemoteProjectsChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move { self.dispatch_call(&command, arg).await })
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

// ── Registration helpers ─────────────────────────────────────────────────────

/// Registers the `source-server-management` channel on `server`.
pub fn register_source_server_management_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<SourceServerManagementService>,
) {
    server.register_channel(
        service_channels::SOURCE_SERVER_MANAGEMENT,
        Arc::new(SourceServerManagementChannel::new(service)),
    );
}

/// Registers the `source-server-workspace` channel on `server`.
pub fn register_source_server_workspace_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<SourceServerWorkspaceService>,
) {
    server.register_channel(
        service_channels::SOURCE_SERVER_WORKSPACE,
        Arc::new(SourceServerWorkspaceChannel::new(service)),
    );
}

/// Registers the `remote-projects` channel on `server`.
pub fn register_remote_projects_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<RemoteProjectService>,
) {
    server.register_channel(
        service_channels::REMOTE_PROJECTS,
        Arc::new(RemoteProjectsChannel::new(service)),
    );
}

/// Registers the `window-remote-projects` channel on `server`.
pub fn register_window_remote_projects_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<RemoteProjectService>,
) {
    server.register_channel(
        service_channels::WINDOW_REMOTE_PROJECTS,
        Arc::new(RemoteProjectsChannel::new(service)),
    );
}

/// Registers all four remote channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    management_service: Arc<SourceServerManagementService>,
    workspace_service: Arc<SourceServerWorkspaceService>,
    remote_projects_service: Arc<RemoteProjectService>,
    window_remote_projects_service: Arc<RemoteProjectService>,
) {
    register_source_server_management_channel(server, management_service);
    register_source_server_workspace_channel(server, workspace_service);
    register_remote_projects_channel(server, remote_projects_service);
    register_window_remote_projects_channel(server, window_remote_projects_service);
}
