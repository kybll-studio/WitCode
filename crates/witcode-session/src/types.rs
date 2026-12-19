//! In-memory session state and protocol snapshot/info builders.

use serde_json::{json, Map, Value as Json};

use crate::message::CoreMessageWithParts;
use crate::model::{model_ref_matches, selection_reasoning_level};

pub(crate) const DEFAULT_SESSION_TITLE: &str = "New session";
pub(crate) const PROTOCOL_NAME: &str = "WitCode Protocol";
pub(crate) const PROTOCOL_VERSION: i64 = 1;
pub(crate) const APP_VERSION: &str = "4.2.0";

/// Workspace target/ref data (`workspacePath`, optional identity/remote id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceTargetData {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
}

impl WorkspaceTargetData {
    /// Upstream `resolveWorkspaceKey`: `workspaceIdentity?.trim() || workspacePath`.
    pub(crate) fn workspace_key(&self) -> String {
        self.workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|identity| !identity.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.workspace_path.clone())
    }

    pub(crate) fn to_ref_json(&self) -> Json {
        let mut object = Map::new();
        object.insert(
            "workspacePath".to_string(),
            Json::String(self.workspace_path.clone()),
        );
        if let Some(identity) = self
            .workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            object.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.to_string()),
            );
        }
        if let Some(remote) = self
            .remote_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            object.insert(
                "remoteSessionId".to_string(),
                Json::String(remote.to_string()),
            );
        }
        object.insert(
            "workspaceKey".to_string(),
            Json::String(self.workspace_key()),
        );
        Json::Object(object)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionPersistence {
    Immediate,
    Deferred,
}

/// Active (resident) session state. Deferred drafts only live here in memory.
#[derive(Debug, Clone)]
pub(crate) struct ActiveSession {
    pub session_id: String,
    pub workspace: WorkspaceTargetData,
    pub kind: String,
    pub parent_session_id: Option<String>,
    pub trace_id: String,
    pub title: String,
    pub title_source: String,
    pub mode: String,
    /// Full current `ModelSelection` (camelCase, includes options.reasoningLevel).
    pub model: Option<Json>,
    pub state_revision: i64,
    pub event_seq: i64,
    pub delivery_kind: Option<String>,
    pub persistence: SessionPersistence,
    pub created_at: i64,
    pub updated_at: i64,
    pub closed: bool,
    pub v4_snapshot: Option<Json>,
    /// Deferred drafts keep imported messages in memory until promotion.
    pub pending_messages: Vec<CoreMessageWithParts>,
    /// Deferred drafts keep events in memory until promotion.
    pub pending_events: Vec<Json>,
    /// Deferred shared-context provenance entry flushed on promotion.
    pub pending_shared_context_entry: Option<(String, Json)>,
}

impl ActiveSession {
    pub(crate) fn workspace_key(&self) -> String {
        self.workspace.workspace_key()
    }

    pub(crate) fn current_thought_level(&self) -> Option<String> {
        self.model
            .as_ref()
            .and_then(selection_reasoning_level)
            .map(str::to_string)
    }
}

/// Process-local workspace runtime identity (mirrors the CLI agent runtime).
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceRuntimeState {
    pub generation: u64,
    pub identity: String,
    pub process_id: u32,
}

/// Optional provider model catalog injected for `settings.model.available` and
/// supported reasoning levels. Without it the service reports no catalog options
/// and accepts the current/native V4 thought level (the V4 runtime does not
/// validate reasoning levels against a provider registry).
pub trait ModelCatalog: Send + Sync {
    /// Available model options matching the upstream model-option schema.
    fn model_options(&self) -> Vec<Json>;

    /// Supported thought levels (ordered low -> high) for the selection.
    fn thought_levels(&self, selection: &Json) -> Vec<String>;

    /// Optional default thought level for the selection.
    fn default_thought_level(&self, _selection: &Json) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelAvailability {
    All,
    Current,
}

pub(crate) fn is_valid_mode(value: &str) -> bool {
    matches!(
        value,
        "plan" | "build" | "edit" | "yolo" | "guarded" | "auto"
    )
}

pub(crate) fn is_valid_session_kind(value: &str) -> bool {
    matches!(
        value,
        "interactive"
            | "fork"
            | "selection_side_chat"
            | "workflow_parent"
            | "workflow_child"
            | "subagent_child"
            | "nested_workflow_child"
    )
}

pub(crate) fn is_valid_title_source(value: &str) -> bool {
    matches!(value, "default" | "first_input" | "generated" | "custom")
}

pub(crate) fn is_valid_delivery_kind(value: &str) -> bool {
    matches!(value, "desktop-continuous" | "web-remote-replayable")
}

pub(crate) fn is_task_list_session_kind(value: &str) -> bool {
    matches!(value, "interactive" | "fork" | "workflow_parent")
}

/// Builtin protocol slash commands (`APP_PROTOCOL_VISIBLE_BUILTIN_SLASH_COMMAND_NAMES`).
pub(crate) fn builtin_slash_commands(dynamic_workflow_enabled: Option<bool>) -> Vec<Json> {
    let mut commands = Vec::new();
    if dynamic_workflow_enabled != Some(false) {
        commands.push(json!({
            "name": "goal",
            "description": "Show or set the current session goal.",
            "inputHint": "/goal [pause|resume|clear|replace <objective>|<objective>]",
            "source": "builtin"
        }));
        commands.push(json!({
            "name": "workflow",
            "description": "Design and launch a dynamic workflow for a task.",
            "inputHint": "/workflow [what the workflow should accomplish]",
            "source": "builtin"
        }));
    } else {
        commands.push(json!({
            "name": "goal",
            "description": "Show or set the current session goal.",
            "inputHint": "/goal [pause|resume|clear|replace <objective>|<objective>]",
            "source": "builtin"
        }));
    }
    commands.push(json!({
        "name": "compact",
        "description": "Compact the current conversation with optional instructions.",
        "inputHint": "/compact [instructions]",
        "source": "builtin"
    }));
    commands.push(json!({
        "name": "init",
        "description": "Create or update workspace AGENTS.md instructions.",
        "inputHint": "/init [notes]",
        "source": "builtin"
    }));
    commands
}

fn insert_opt(object: &mut Map<String, Json>, key: &str, value: Option<Json>) {
    if let Some(value) = value {
        if !value.is_null() {
            object.insert(key.to_string(), value);
        }
    }
}

/// `buildSessionInfo`-compatible session info builder.
pub(crate) struct SessionInfoInput<'a> {
    pub session_id: &'a str,
    pub workspace: &'a WorkspaceTargetData,
    pub parent_session_id: Option<&'a str>,
    pub trace_id: Option<&'a str>,
    pub session_kind: &'a str,
    pub title: &'a str,
    pub title_source: Option<&'a str>,
    pub mode: &'a str,
    pub status: &'a str,
    pub model: Option<&'a Json>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub(crate) fn build_session_info(input: &SessionInfoInput<'_>) -> Json {
    let mut object = Map::new();
    object.insert(
        "sessionId".to_string(),
        Json::String(input.session_id.to_string()),
    );
    object.insert("workspace".to_string(), input.workspace.to_ref_json());
    if let Some(parent) = input
        .parent_session_id
        .filter(|value| !value.trim().is_empty())
    {
        object.insert(
            "parentSessionId".to_string(),
            Json::String(parent.to_string()),
        );
    }
    if let Some(trace_id) = input.trace_id.filter(|value| !value.trim().is_empty()) {
        object.insert("traceId".to_string(), Json::String(trace_id.to_string()));
    }
    let kind = if is_valid_session_kind(input.session_kind) {
        input.session_kind
    } else {
        "interactive"
    };
    object.insert("sessionKind".to_string(), Json::String(kind.to_string()));
    object.insert("title".to_string(), Json::String(input.title.to_string()));
    if let Some(title_source) = input
        .title_source
        .filter(|value| is_valid_title_source(value))
    {
        object.insert(
            "titleSource".to_string(),
            Json::String(title_source.to_string()),
        );
    }
    let mode = if is_valid_mode(input.mode) {
        input.mode
    } else {
        "build"
    };
    object.insert("mode".to_string(), Json::String(mode.to_string()));
    object.insert("status".to_string(), Json::String(input.status.to_string()));
    if let Some(model) = input.model {
        object.insert("model".to_string(), model.clone());
    }
    object.insert("createdAt".to_string(), json!(input.created_at.max(0)));
    object.insert("updatedAt".to_string(), json!(input.updated_at.max(0)));
    Json::Object(object)
}

pub(crate) fn projection_status(active: &ActiveSession) -> &'static str {
    let phase = active
        .v4_snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.get("control"))
        .and_then(|control| control.get("phase"))
        .and_then(Json::as_str);
    match phase {
        Some("running") => "running",
        Some("completedSuccess") => "completed",
        Some("completedInterrupted") => "paused",
        Some("error") => "error",
        _ => "idle",
    }
}

fn selection_identity_only(selection: &Json) -> Json {
    let mut object = Map::new();
    if let Some(provider) = selection.get("providerId").and_then(Json::as_str) {
        object.insert("providerId".to_string(), Json::String(provider.to_string()));
    }
    if let Some(model) = selection.get("modelId").and_then(Json::as_str) {
        object.insert("modelId".to_string(), Json::String(model.to_string()));
    }
    Json::Object(object)
}

fn build_settings(
    active: &ActiveSession,
    catalog: Option<&dyn ModelCatalog>,
    availability: ModelAvailability,
) -> Json {
    let available_models: Vec<Json> = match (catalog, availability, &active.model) {
        (Some(catalog), ModelAvailability::All, _) => catalog.model_options(),
        (Some(catalog), ModelAvailability::Current, Some(current)) => catalog
            .model_options()
            .into_iter()
            .filter(|option| {
                option
                    .get("ref")
                    .map(|candidate| model_ref_matches(candidate, current))
                    .unwrap_or(false)
            })
            .collect(),
        _ => Vec::new(),
    };
    let levels: Vec<String> = match (catalog, &active.model) {
        (Some(catalog), Some(selection)) => catalog.thought_levels(selection),
        (None, Some(selection)) => selection_reasoning_level(selection)
            .map(|level| vec![level.to_string()])
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let enabled = !levels.is_empty();
    let current_level = active
        .current_thought_level()
        .filter(|level| levels.iter().any(|candidate| candidate == level));
    let default_level = match (catalog, &active.model) {
        (Some(catalog), Some(selection)) => catalog
            .default_thought_level(selection)
            .map(|level| level.trim().to_string())
            .filter(|level| !level.is_empty() && levels.contains(level)),
        _ => None,
    };

    let mut model = Map::new();
    model.insert("available".to_string(), Json::Array(available_models));
    if let Some(current) = &active.model {
        model.insert("current".to_string(), current.clone());
        model.insert("lastUsed".to_string(), selection_identity_only(current));
    }
    let mut thought_level = Map::new();
    thought_level.insert("enabled".to_string(), Json::Bool(enabled));
    insert_opt(
        &mut thought_level,
        "current",
        current_level.map(Json::String),
    );
    insert_opt(
        &mut thought_level,
        "defaultLevel",
        default_level.map(Json::String),
    );
    thought_level.insert(
        "available".to_string(),
        Json::Array(
            levels
                .iter()
                .map(|level| json!({ "value": level, "label": level }))
                .collect(),
        ),
    );
    let mode = if is_valid_mode(&active.mode) {
        active.mode.as_str()
    } else {
        "build"
    };
    json!({
        "model": Json::Object(model),
        "thoughtLevel": Json::Object(thought_level),
        "mode": { "current": mode },
        "permission": { "mode": mode }
    })
}

/// Builds the full `WitCodeSessionStateSnapshot` JSON value.
pub(crate) fn build_snapshot(
    active: &ActiveSession,
    protocol_messages: Vec<Json>,
    catalog: Option<&dyn ModelCatalog>,
    availability: ModelAvailability,
    slash_commands: Vec<Json>,
) -> Json {
    let status = projection_status(active);
    let mode = if is_valid_mode(&active.mode) {
        active.mode.as_str()
    } else {
        "build"
    };
    let session = build_session_info(&SessionInfoInput {
        session_id: &active.session_id,
        workspace: &active.workspace,
        parent_session_id: active.parent_session_id.as_deref(),
        trace_id: Some(active.trace_id.as_str()),
        session_kind: &active.kind,
        title: &active.title,
        title_source: Some(active.title_source.as_str()),
        mode,
        status,
        model: active.model.as_ref(),
        created_at: active.created_at,
        updated_at: active.updated_at,
    });
    let settings = build_settings(active, catalog, availability);
    let projection = json!({
        "sessionId": active.session_id,
        "status": status,
        "mode": mode,
        "turnCount": 0,
        "totalTokenCount": 0,
        "contextUsed": 0,
        "contextWindow": 0,
        "pendingPermissions": [],
        "activeToolCalls": [],
        "backgroundJobs": []
    });
    let mut runtime = Map::new();
    runtime.insert("eventSeq".to_string(), json!(active.event_seq));
    runtime.insert("stateRevision".to_string(), json!(active.state_revision));
    if let Some(delivery_kind) = &active.delivery_kind {
        runtime.insert(
            "deliveryKind".to_string(),
            Json::String(delivery_kind.clone()),
        );
    }
    runtime.insert("pendingRequestIds".to_string(), json!([]));
    json!({
        "protocol": { "name": PROTOCOL_NAME, "version": PROTOCOL_VERSION },
        "session": session,
        "settings": settings,
        "projection": projection,
        "runtime": Json::Object(runtime),
        "messages": protocol_messages,
        "slashCommands": slash_commands,
        "todos": [],
        "todoGroups": []
    })
}
