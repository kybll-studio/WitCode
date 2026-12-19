//! `cua-pip-session` service channel (mirrors upstream `CuaPipSessionService`).
//!
//! The PiP presentation transport is an injectable backend. Without one the
//! service rejects publishes with an explicit unavailable error instead of
//! pretending the event was delivered.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::CUA_PIP_SESSION;

use crate::error::{ServiceError, ServiceResult};
use crate::util::StaticFuture;
use crate::wire::{
    args_from_value, event_not_found, json_integer, method_not_found, object_arg, required_arg,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PipTurnOutcome {
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PipSessionEvent {
    TurnStarted {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "turnId")]
        turn_id: String,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
    },
    FocusChanged {
        #[serde(rename = "sessionId")]
        session_id: Option<String>,
        revision: i64,
        #[serde(rename = "sourceWindowId")]
        source_window_id: String,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
    },
    TurnEnded {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outcome: Option<PipTurnOutcome>,
        #[serde(rename = "toolCallId", skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    TurnCompleted {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outcome: Option<PipTurnOutcome>,
        #[serde(rename = "toolCallId", skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    TurnFailed {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outcome: Option<PipTurnOutcome>,
        #[serde(rename = "toolCallId", skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    ToolScheduled {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outcome: Option<PipTurnOutcome>,
        #[serde(rename = "toolCallId", skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    ToolStarted {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outcome: Option<PipTurnOutcome>,
        #[serde(rename = "toolCallId", skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    SessionClosed {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(rename = "sequenceNumber", skip_serializing_if = "Option::is_none")]
        sequence_number: Option<i64>,
        #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
    },
}

fn optional_string(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn optional_integer(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<Option<i64>, String> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => json_integer(value)
            .map(Some)
            .ok_or_else(|| format!("{key} must be an integer")),
    }
}

fn required_session_id(
    object: &serde_json::Map<String, Json>,
    key: &str,
) -> Result<String, String> {
    object
        .get(key)
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{key} must be a non-empty string"))
}

fn required_string(object: &serde_json::Map<String, Json>, key: &str) -> Result<String, String> {
    object
        .get(key)
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{key} must be a non-empty string"))
}

fn optional_outcome(
    object: &serde_json::Map<String, Json>,
) -> Result<Option<PipTurnOutcome>, String> {
    match object.get("outcome") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) if value == "completed" => Ok(Some(PipTurnOutcome::Completed)),
        Some(Json::String(value)) if value == "failed" => Ok(Some(PipTurnOutcome::Failed)),
        Some(_) => Err("outcome must be \"completed\" or \"failed\"".to_owned()),
    }
}

impl PipSessionEvent {
    /// Parses and validates one `PipSessionEvent` JSON object.
    pub fn from_json(value: &Json) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "event must be an object".to_owned())?;
        let kind = object
            .get("kind")
            .and_then(Json::as_str)
            .ok_or_else(|| "kind must be a string".to_owned())?;
        let sequence_number = optional_integer(object, "sequenceNumber")?;
        let event_id = optional_string(object, "eventId")?;
        match kind {
            "turn-started" => Ok(Self::TurnStarted {
                session_id: required_session_id(object, "sessionId")?,
                turn_id: required_string(object, "turnId")?,
                sequence_number,
                event_id,
            }),
            "focus-changed" => {
                let session_id = match object.get("sessionId") {
                    Some(Json::Null) => None,
                    Some(Json::String(session_id)) if !session_id.is_empty() => {
                        Some(session_id.clone())
                    }
                    Some(Json::String(_)) => {
                        return Err("sessionId must be null or a non-empty string".to_owned())
                    }
                    Some(_) => return Err("sessionId must be null or a string".to_owned()),
                    None => return Err("sessionId is required".to_owned()),
                };
                let revision = object
                    .get("revision")
                    .and_then(json_integer)
                    .ok_or_else(|| "revision must be an integer".to_owned())?;
                let source_window_id = required_string(object, "sourceWindowId")?;
                Ok(Self::FocusChanged {
                    session_id,
                    revision,
                    source_window_id,
                    sequence_number,
                    event_id,
                })
            }
            "turn-ended" | "turn-completed" | "turn-failed" | "tool-scheduled" | "tool-started" => {
                let session_id = required_session_id(object, "sessionId")?;
                let turn_id = optional_string(object, "turnId")?;
                let outcome = optional_outcome(object)?;
                let tool_call_id = optional_string(object, "toolCallId")?;
                Ok(match kind {
                    "turn-ended" => Self::TurnEnded {
                        session_id,
                        turn_id,
                        sequence_number,
                        event_id,
                        outcome,
                        tool_call_id,
                    },
                    "turn-completed" => Self::TurnCompleted {
                        session_id,
                        turn_id,
                        sequence_number,
                        event_id,
                        outcome,
                        tool_call_id,
                    },
                    "turn-failed" => Self::TurnFailed {
                        session_id,
                        turn_id,
                        sequence_number,
                        event_id,
                        outcome,
                        tool_call_id,
                    },
                    "tool-scheduled" => Self::ToolScheduled {
                        session_id,
                        turn_id,
                        sequence_number,
                        event_id,
                        outcome,
                        tool_call_id,
                    },
                    _ => Self::ToolStarted {
                        session_id,
                        turn_id,
                        sequence_number,
                        event_id,
                        outcome,
                        tool_call_id,
                    },
                })
            }
            "session-closed" => Ok(Self::SessionClosed {
                session_id: required_session_id(object, "sessionId")?,
                turn_id: optional_string(object, "turnId")?,
                sequence_number,
                event_id,
            }),
            other => Err(format!("unknown PipSessionEvent kind: {other}")),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::TurnStarted { .. } => "turn-started",
            Self::FocusChanged { .. } => "focus-changed",
            Self::TurnEnded { .. } => "turn-ended",
            Self::TurnCompleted { .. } => "turn-completed",
            Self::TurnFailed { .. } => "turn-failed",
            Self::ToolScheduled { .. } => "tool-scheduled",
            Self::ToolStarted { .. } => "tool-started",
            Self::SessionClosed { .. } => "session-closed",
        }
    }

    pub fn is_focus(&self) -> bool {
        matches!(self, Self::FocusChanged { .. })
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::FocusChanged { session_id, .. } => session_id.as_deref(),
            Self::TurnStarted { session_id, .. }
            | Self::TurnEnded { session_id, .. }
            | Self::TurnCompleted { session_id, .. }
            | Self::TurnFailed { session_id, .. }
            | Self::ToolScheduled { session_id, .. }
            | Self::ToolStarted { session_id, .. }
            | Self::SessionClosed { session_id, .. } => Some(session_id.as_str()),
        }
    }
}

/// Injectable PiP session transport.
pub trait CuaPipSessionBackend: Send + Sync + 'static {
    fn publish(&self, event: PipSessionEvent) -> StaticFuture<ServiceResult<()>>;
    fn close(&self) -> StaticFuture<ServiceResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

pub struct CuaPipSessionServiceOptions {
    pub enabled: bool,
    pub backend: Option<Arc<dyn CuaPipSessionBackend>>,
}

impl CuaPipSessionServiceOptions {
    pub fn new() -> Self {
        Self {
            enabled: true,
            backend: None,
        }
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_backend(mut self, backend: Arc<dyn CuaPipSessionBackend>) -> Self {
        self.backend = Some(backend);
        self
    }
}

impl Default for CuaPipSessionServiceOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// `cua-pip-session` service implementation.
pub struct CuaPipSessionService {
    enabled: bool,
    backend: Option<Arc<dyn CuaPipSessionBackend>>,
    disposed: AtomicBool,
    publish_lock: tokio::sync::Mutex<()>,
}

impl CuaPipSessionService {
    pub fn new(options: CuaPipSessionServiceOptions) -> Self {
        Self::with_options(options)
    }

    pub fn with_options(options: CuaPipSessionServiceOptions) -> Self {
        Self {
            enabled: options.enabled,
            backend: options.backend,
            disposed: AtomicBool::new(false),
            publish_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Creates a fail-closed service with no transport backend attached.
    pub fn unavailable() -> Self {
        Self::new(CuaPipSessionServiceOptions::new())
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    async fn publish(&self, event: PipSessionEvent) -> ServiceResult<()> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(ServiceError::named(
                "CuaPipSessionDisposed",
                "Computer Use PiP session service is disposed.",
            ));
        }
        if !self.enabled {
            return Err(ServiceError::named(
                "CuaUnavailable",
                "Computer Use PiP session transport is disabled.",
            ));
        }
        let Some(backend) = &self.backend else {
            return Err(ServiceError::named(
                "CuaUnavailable",
                "Computer Use PiP session transport is not available in this build.",
            ));
        };
        let _guard = self.publish_lock.lock().await;
        if self.disposed.load(Ordering::SeqCst) {
            return Err(ServiceError::named(
                "CuaPipSessionDisposed",
                "Computer Use PiP session service is disposed.",
            ));
        }
        backend.publish(event).await
    }

    pub async fn publish_focus(&self, event: PipSessionEvent) -> ServiceResult<()> {
        if !event.is_focus() {
            return Err(ServiceError::named(
                "InvalidPipSessionEvent",
                format!(
                    "publishFocus requires a focus-changed event (got {})",
                    event.kind()
                ),
            ));
        }
        self.publish(event).await
    }

    pub async fn publish_lifecycle(&self, event: PipSessionEvent) -> ServiceResult<()> {
        if event.is_focus() {
            return Err(ServiceError::named(
                "InvalidPipSessionEvent",
                "publishLifecycle requires a non-focus lifecycle event (got focus-changed)",
            ));
        }
        self.publish(event).await
    }

    /// Idempotently stops the PiP session service and closes the transport.
    pub async fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _guard = self.publish_lock.lock().await;
        if let Some(backend) = &self.backend {
            if let Err(error) = backend.close().await {
                tracing::warn!(%error, "cua pip session backend close failed");
            }
        }
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

pub struct CuaPipSessionChannel {
    service: Arc<CuaPipSessionService>,
}

impl CuaPipSessionChannel {
    pub fn new(service: Arc<CuaPipSessionService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        CUA_PIP_SESSION
    }
}

fn parse_event_arg(args: &[&Value]) -> Result<PipSessionEvent, Error> {
    let value = required_arg(args, 0, "event")?;
    let json = object_arg(value, "event")?;
    PipSessionEvent::from_json(&json).map_err(Error::new)
}

impl<C: Send + Sync + 'static> ServerChannel<C> for CuaPipSessionChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move {
            let args = args_from_value(&arg);
            match command {
                "dispose" => {
                    self.service.dispose().await;
                    Ok(Value::Undefined)
                }
                "publishFocus" => {
                    let event = parse_event_arg(&args)?;
                    self.service.publish_focus(event).await?;
                    Ok(Value::Undefined)
                }
                "publishLifecycle" => {
                    let event = parse_event_arg(&args)?;
                    self.service.publish_lifecycle(event).await?;
                    Ok(Value::Undefined)
                }
                other => Err(method_not_found(other)),
            }
        })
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

pub fn register_cua_pip_session_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<CuaPipSessionService>,
) {
    server.register_channel(
        CUA_PIP_SESSION,
        Arc::new(CuaPipSessionChannel::new(service)),
    );
}
