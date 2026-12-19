//! Host-side V4 command envelope construction and the injectable `V4HostBridge`.
//!
//! Mirrors upstream `packages/services/src/agent/v4HostCommand.ts`:
//! uuid v7 command ids, the stable host `clientId`, `createSession` session-id
//! allocation (`sess_<uuid>`), CAS `baseRevision` rules and stale-revision retry
//! (`sendHostCasCommandV4`), plus `assertV4CommandAckOk` error formatting.

use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{BoxFuture, Error};
use witcode_v4::command::{CommandAck, CommandAckStatus, CommandResult, CommandType};
use witcode_v4::runtime::InMemoryRuntime;
use witcode_v4::snapshot::ConversationSnapshot;

use crate::now_ms;

/// Injectable bridge to the V4 conversation runtime.
///
/// The default implementation wraps `witcode_v4::runtime::InMemoryRuntime`; tests
/// or future file-backed runtimes can provide their own implementation.
pub trait V4HostBridge: Send + Sync {
    /// Ensures the workspace exists in the runtime (idempotent).
    fn ensure_workspace(&self, workspace_id: &str);

    /// Dispatches one raw V4 command envelope and returns the final ACK.
    fn submit_command<'a>(&'a self, envelope: Json) -> BoxFuture<'a, Result<CommandAck, Error>>;

    /// Returns the current conversation snapshot projection when the session exists.
    fn conversation_snapshot<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<ConversationSnapshot>>;
}

/// Default bridge backed by `witcode-v4`'s in-memory runtime.
#[derive(Clone)]
pub struct InMemoryV4Bridge {
    runtime: Arc<InMemoryRuntime>,
}

impl Default for InMemoryV4Bridge {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryV4Bridge {
    pub fn new() -> Self {
        Self {
            runtime: Arc::new(InMemoryRuntime::with_defaults()),
        }
    }

    pub fn with_runtime(runtime: Arc<InMemoryRuntime>) -> Self {
        Self { runtime }
    }

    pub fn runtime(&self) -> &Arc<InMemoryRuntime> {
        &self.runtime
    }
}

impl V4HostBridge for InMemoryV4Bridge {
    fn ensure_workspace(&self, workspace_id: &str) {
        self.runtime.ensure_workspace(workspace_id);
    }

    fn submit_command<'a>(&'a self, envelope: Json) -> BoxFuture<'a, Result<CommandAck, Error>> {
        Box::pin(async move { Ok(self.runtime.dispatch_command(envelope).await) })
    }

    fn conversation_snapshot<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<ConversationSnapshot>> {
        Box::pin(async move { self.runtime.snapshot(session_id).await })
    }
}

/// RFC 9562 uuid v7: 48-bit Unix ms timestamp + random bits (same as upstream).
pub fn uuidv7(now_millis: i64) -> String {
    let mut bytes = *uuid::Uuid::new_v4().as_bytes();
    let timestamp = now_millis.max(0) as u64;
    bytes[0] = ((timestamp >> 40) & 0xff) as u8;
    bytes[1] = ((timestamp >> 32) & 0xff) as u8;
    bytes[2] = ((timestamp >> 24) & 0xff) as u8;
    bytes[3] = ((timestamp >> 16) & 0xff) as u8;
    bytes[4] = ((timestamp >> 8) & 0xff) as u8;
    bytes[5] = (timestamp & 0xff) as u8;
    bytes[6] = 0x70 | (bytes[6] & 0x0f);
    bytes[8] = 0x80 | (bytes[8] & 0x3f);
    uuid::Uuid::from_bytes(bytes).hyphenated().to_string()
}

/// Stable host-services client id (`host-services-<uuidv7>`), generated once.
pub fn get_host_v4_client_id() -> &'static str {
    static CLIENT_ID: OnceLock<String> = OnceLock::new();
    CLIENT_ID.get_or_init(|| format!("host-services-{}", uuidv7(now_ms())))
}

/// Input for [`create_host_command_envelope`].
#[derive(Debug, Clone)]
pub struct HostCommandEnvelopeInput {
    pub command_type: String,
    pub payload: Json,
    /// `None` serializes as JSON `null` (required by `createSession`).
    pub session_id: Option<String>,
    pub command_id: Option<String>,
    pub client_id: Option<String>,
    pub base_revision: Option<i64>,
    pub base_log_epoch: Option<String>,
}

impl HostCommandEnvelopeInput {
    pub fn new(command_type: impl Into<String>, payload: Json, session_id: Option<String>) -> Self {
        Self {
            command_type: command_type.into(),
            payload,
            session_id,
            command_id: None,
            client_id: None,
            base_revision: None,
            base_log_epoch: None,
        }
    }

    pub fn with_command_id(mut self, command_id: impl Into<String>) -> Self {
        self.command_id = Some(command_id.into());
        self
    }

    pub fn with_client_id(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = Some(client_id.into());
        self
    }

    pub fn with_base_revision(mut self, base_revision: i64) -> Self {
        self.base_revision = Some(base_revision);
        self
    }

    pub fn with_base_log_epoch(mut self, base_log_epoch: impl Into<String>) -> Self {
        self.base_log_epoch = Some(base_log_epoch.into());
        self
    }
}

fn parse_command_type(name: &str) -> Option<CommandType> {
    serde_json::from_value::<CommandType>(Json::String(name.to_string())).ok()
}

/// Constructs a host-side V4 command envelope (upstream `createHostCommandEnvelope`).
pub fn create_host_command_envelope(input: HostCommandEnvelopeInput) -> Result<Json, Error> {
    let command_type = parse_command_type(&input.command_type)
        .ok_or_else(|| Error::new(format!("Unknown V4 command type: {}", input.command_type)))?;
    if command_type.requires_base_revision() && input.base_revision.is_none() {
        return Err(Error::new(format!(
            "command {} 是 CAS 命令，必须携带 baseRevision（10-protocol-spec §6.4）",
            input.command_type
        )));
    }
    if command_type.targets_row()
        && input
            .base_log_epoch
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        return Err(Error::new(format!(
            "command {} 是 row target 命令，必须携带 baseLogEpoch",
            input.command_type
        )));
    }
    // createSession assigns `sess_<uuid>` at first envelope construction so retries reuse it.
    let payload = if command_type == CommandType::CreateSession {
        let mut object = input.payload.as_object().cloned().unwrap_or_default();
        let session_id = object
            .get("sessionId")
            .and_then(Json::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("sess_{}", uuid::Uuid::new_v4()));
        object.insert("sessionId".to_string(), Json::String(session_id));
        Json::Object(object)
    } else {
        input.payload
    };
    let mut envelope = Map::new();
    envelope.insert(
        "commandId".to_string(),
        Json::String(input.command_id.unwrap_or_else(|| uuidv7(now_ms()))),
    );
    envelope.insert(
        "clientId".to_string(),
        Json::String(
            input
                .client_id
                .unwrap_or_else(|| get_host_v4_client_id().to_string()),
        ),
    );
    envelope.insert(
        "sessionId".to_string(),
        match input.session_id {
            Some(id) => Json::String(id),
            None => Json::Null,
        },
    );
    if let Some(base_revision) = input.base_revision {
        envelope.insert("baseRevision".to_string(), json!(base_revision));
    }
    if let Some(base_log_epoch) = input
        .base_log_epoch
        .filter(|epoch| !epoch.trim().is_empty())
    {
        envelope.insert("baseLogEpoch".to_string(), Json::String(base_log_epoch));
    }
    envelope.insert(
        "type".to_string(),
        Json::String(command_type.as_str().to_string()),
    );
    envelope.insert("payload".to_string(), payload);
    envelope.insert("issuedAt".to_string(), json!(now_ms()));
    Ok(Json::Object(envelope))
}

pub(crate) fn ack_status_str(status: CommandAckStatus) -> &'static str {
    match status {
        CommandAckStatus::Accepted => "accepted",
        CommandAckStatus::Rejected => "rejected",
        CommandAckStatus::Stale => "stale",
        CommandAckStatus::Duplicate => "duplicate",
        CommandAckStatus::Noop => "noop",
        CommandAckStatus::Failed => "failed",
    }
}

fn v4_command_rejected_error(command_type: &str, ack: &CommandAck, context: &str) -> Error {
    let mut message = format!("v4 command {command_type} {}", ack_status_str(ack.status));
    if let Some(reason) = &ack.reason_code {
        message.push_str(&format!(" ({reason})"));
    }
    if let Some(detail) = &ack.message {
        message.push_str(&format!(": {detail}"));
    }
    message.push_str(&format!(" — {context}"));
    Error::named("WitCodeV4CommandRejectedError", message)
        .with_code("WITCODE_V4_COMMAND_REJECTED")
        .with_kind("v4_command_rejected")
}

/// Upstream `assertV4CommandAckOk`: accepted/duplicate/noop are idempotent successes.
pub fn assert_v4_command_ack_ok(
    command_type: &str,
    ack: &CommandAck,
    context: &str,
) -> Result<CommandAck, Error> {
    if matches!(
        ack.status,
        CommandAckStatus::Accepted | CommandAckStatus::Duplicate | CommandAckStatus::Noop
    ) {
        return Ok(ack.clone());
    }
    Err(v4_command_rejected_error(command_type, ack, context))
}

/// Upstream `sendHostCasCommandV4`: submit a CAS command, retrying stale ACKs with
/// the server-reported `revisionAtDecision` (max `maxAttempts`, default 4).
#[allow(clippy::too_many_arguments)]
pub async fn send_host_cas_command_v4(
    bridge: &dyn V4HostBridge,
    command_type: &str,
    payload: Json,
    session_id: &str,
    context_message: &str,
    max_attempts: usize,
    client_id: Option<&str>,
) -> Result<CommandAck, Error> {
    let max_attempts = max_attempts.max(1);
    let mut base_revision: i64 = 0;
    let mut last_ack: Option<CommandAck> = None;
    for _ in 0..max_attempts {
        let envelope = create_host_command_envelope(HostCommandEnvelopeInput {
            command_type: command_type.to_string(),
            payload: payload.clone(),
            session_id: Some(session_id.to_string()),
            command_id: Some(uuidv7(now_ms())),
            client_id: client_id.map(str::to_string),
            base_revision: Some(base_revision),
            base_log_epoch: None,
        })?;
        let ack = bridge.submit_command(envelope).await?;
        if ack.status == CommandAckStatus::Stale {
            base_revision = ack.revision_at_decision;
            last_ack = Some(ack);
            continue;
        }
        return assert_v4_command_ack_ok(command_type, &ack, context_message);
    }
    let ack = last_ack.unwrap_or(CommandAck {
        memory_enabled: None,
        ttft_excluded: None,
        command_id: String::new(),
        status: CommandAckStatus::Stale,
        reason_code: None,
        message: None,
        revision_at_decision: base_revision,
        result: None,
    });
    Err(v4_command_rejected_error(
        command_type,
        &ack,
        &format!("{context_message}（连续 stale，放弃重试）"),
    ))
}

/// Extracts the session id returned by a successful `createSession` ACK.
pub(crate) fn created_session_id_from_ack(ack: &CommandAck, fallback: &str) -> String {
    match &ack.result {
        Some(CommandResult::CreateSession { session_id, .. }) => session_id.clone(),
        _ => fallback.to_string(),
    }
}

/// Builds the V4 `createSession` payload shared by create/resume/promote flows.
pub(crate) fn create_session_payload(
    workspace_id: &str,
    workspace_path: &str,
    session_id: &str,
    mode: &str,
    model_selection: Option<&Json>,
) -> Json {
    let mut config = Map::new();
    config.insert("mode".to_string(), Json::String(mode.to_string()));
    if mode == "plan" {
        config.insert("planEnabled".to_string(), Json::Bool(true));
    }
    if let Some(selection) = model_selection {
        config.insert("modelSelection".to_string(), selection.clone());
    }
    let mut payload = Map::new();
    payload.insert(
        "workspaceId".to_string(),
        Json::String(workspace_id.to_string()),
    );
    payload.insert("cwd".to_string(), Json::String(workspace_path.to_string()));
    payload.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    payload.insert("config".to_string(), Json::Object(config));
    Json::Object(payload)
}

/// Submits a `createSession` host command and asserts a successful ACK.
pub(crate) async fn submit_create_session_command(
    bridge: &dyn V4HostBridge,
    payload: Json,
    context: &str,
) -> Result<CommandAck, Error> {
    let envelope = create_host_command_envelope(HostCommandEnvelopeInput {
        command_type: "createSession".to_string(),
        payload,
        session_id: None,
        command_id: Some(uuidv7(now_ms())),
        client_id: None,
        base_revision: None,
        base_log_epoch: None,
    })?;
    let ack = bridge.submit_command(envelope).await?;
    assert_v4_command_ack_ok("createSession", &ack, context)
}

/// Submits a `createSession` host command, treating V4's
/// `proto.sessionAlreadyExists` rejection as an idempotent success.
///
/// Only that specific rejection is tolerated; any other rejection/failure is
/// still surfaced by [`assert_v4_command_ack_ok`].
pub(crate) async fn submit_create_session_command_tolerant(
    bridge: &dyn V4HostBridge,
    payload: Json,
    context: &str,
) -> Result<CommandAck, Error> {
    let envelope = create_host_command_envelope(HostCommandEnvelopeInput {
        command_type: "createSession".to_string(),
        payload,
        session_id: None,
        command_id: Some(uuidv7(now_ms())),
        client_id: None,
        base_revision: None,
        base_log_epoch: None,
    })?;
    let ack = bridge.submit_command(envelope).await?;
    if ack.status == CommandAckStatus::Rejected
        && ack.reason_code.as_deref() == Some("proto.sessionAlreadyExists")
    {
        return Ok(ack);
    }
    assert_v4_command_ack_ok("createSession", &ack, context)
}

/// Submits a `deleteSession` host command (used by closeSession).
pub(crate) async fn submit_delete_session_command(
    bridge: &dyn V4HostBridge,
    session_id: &str,
    context: &str,
) -> Result<CommandAck, Error> {
    let envelope = create_host_command_envelope(HostCommandEnvelopeInput {
        command_type: "deleteSession".to_string(),
        payload: json!({}),
        session_id: Some(session_id.to_string()),
        command_id: Some(uuidv7(now_ms())),
        client_id: None,
        base_revision: None,
        base_log_epoch: None,
    })?;
    let ack = bridge.submit_command(envelope).await?;
    assert_v4_command_ack_ok("deleteSession", &ack, context)
}

/// Submits `switchModelConfig` via the host CAS helper.
pub(crate) async fn submit_switch_model_config_command(
    bridge: &dyn V4HostBridge,
    session_id: &str,
    provider: &str,
    model: &str,
    thought: &str,
    context: &str,
) -> Result<CommandAck, Error> {
    let payload = json!({
        "provider": provider,
        "model": model,
        "thought": thought,
    });
    send_host_cas_command_v4(
        bridge,
        "switchModelConfig",
        payload,
        session_id,
        context,
        4,
        None,
    )
    .await
}

/// Submits `switchCollaborationMode` via the host CAS helper.
pub(crate) async fn submit_switch_collaboration_mode_command(
    bridge: &dyn V4HostBridge,
    session_id: &str,
    mode: &str,
    context: &str,
) -> Result<CommandAck, Error> {
    let payload = json!({ "mode": mode });
    send_host_cas_command_v4(
        bridge,
        "switchCollaborationMode",
        payload,
        session_id,
        context,
        4,
        None,
    )
    .await
}
