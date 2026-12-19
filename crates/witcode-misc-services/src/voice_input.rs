//! `voice-input` service channel (mirrors upstream `voiceInputService.ts`).
//!
//! The service owns the single active recognition session, event ordering,
//! pending-audio buffering and error classification. Ticket HTTP + WebSocket
//! transport is an injectable backend ([`VoiceInputBackend`]); when no backend
//! is wired the session fails explicitly with the `unavailable` error code and
//! never fabricates a `started`/`completed` result.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::sync::watch;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::VOICE_INPUT;

use crate::error::{ServiceError, ServiceResult};
use crate::util::{lock, StaticFuture};
use crate::wire::{
    args_from_value, event_not_found, json_integer, json_to_value, method_not_found, required_arg,
    value_to_json,
};

pub const VOICE_INPUT_ZH_CN: &str = "zh-CN";
pub const VOICE_INPUT_EN_US: &str = "en-US";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceInputErrorCode {
    Network,
    Proxy,
    Unauthorized,
    RateLimited,
    Unavailable,
    UpstreamTimeout,
    AudioLimitExceeded,
    AudioTooShort,
    Failed,
}

impl VoiceInputErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Proxy => "proxy",
            Self::Unauthorized => "unauthorized",
            Self::RateLimited => "rate_limited",
            Self::Unavailable => "unavailable",
            Self::UpstreamTimeout => "upstream_timeout",
            Self::AudioLimitExceeded => "audio_limit_exceeded",
            Self::AudioTooShort => "audio_too_short",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "network" => Some(Self::Network),
            "proxy" => Some(Self::Proxy),
            "unauthorized" => Some(Self::Unauthorized),
            "rate_limited" => Some(Self::RateLimited),
            "unavailable" => Some(Self::Unavailable),
            "upstream_timeout" => Some(Self::UpstreamTimeout),
            "audio_limit_exceeded" => Some(Self::AudioLimitExceeded),
            "audio_too_short" => Some(Self::AudioTooShort),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Maps raw WitCode server ASR error codes / HTTP statuses to the UI error code set.
pub fn map_asr_error_code(code: Option<&str>, status: Option<i64>) -> VoiceInputErrorCode {
    match code {
        Some("unauthorized") => return VoiceInputErrorCode::Unauthorized,
        Some("rate_limited") => return VoiceInputErrorCode::RateLimited,
        Some("unavailable") | Some("upstream_unavailable") => {
            return VoiceInputErrorCode::Unavailable;
        }
        Some("upstream_timeout") => return VoiceInputErrorCode::UpstreamTimeout,
        Some("audio_limit_exceeded") => return VoiceInputErrorCode::AudioLimitExceeded,
        Some("empty_audio") | Some("audio_too_short") => {
            return VoiceInputErrorCode::AudioTooShort;
        }
        _ => {}
    }
    match status {
        Some(401) => VoiceInputErrorCode::Unauthorized,
        Some(429) => VoiceInputErrorCode::RateLimited,
        Some(503) => VoiceInputErrorCode::Unavailable,
        _ => VoiceInputErrorCode::Failed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceInputLanguage {
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en-US")]
    EnUs,
}

impl VoiceInputLanguage {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            VOICE_INPUT_ZH_CN => Some(Self::ZhCn),
            VOICE_INPUT_EN_US => Some(Self::EnUs),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ZhCn => VOICE_INPUT_ZH_CN,
            Self::EnUs => VOICE_INPUT_EN_US,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum VoiceInputEvent {
    Started {
        #[serde(rename = "attemptId")]
        attempt_id: String,
    },
    Result {
        #[serde(rename = "attemptId")]
        attempt_id: String,
        text: String,
    },
    Completed {
        #[serde(rename = "attemptId")]
        attempt_id: String,
        text: String,
    },
    Error {
        #[serde(rename = "attemptId")]
        attempt_id: String,
        code: VoiceInputErrorCode,
    },
}

impl VoiceInputEvent {
    pub fn attempt_id(&self) -> &str {
        match self {
            Self::Started { attempt_id }
            | Self::Result { attempt_id, .. }
            | Self::Completed { attempt_id, .. }
            | Self::Error { attempt_id, .. } => attempt_id,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed { .. } | Self::Error { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceInputOpenParams {
    pub attempt_id: String,
    pub language: VoiceInputLanguage,
}

/// Events yielded by a backend session after the transport connection exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceBackendEvent {
    /// Server acknowledged the realtime `start` message.
    Started {
        server_session_id: Option<String>,
        provider: Option<String>,
    },
    /// Partial recognition snapshot (replaces previous text).
    Result { text: String },
    /// Recognition completed with final text.
    Completed { text: String },
    /// Server sent an `error` message with its raw ASR error code.
    Error { code: String },
    /// Handshake failed before the socket opened (maps to `failed`).
    HandshakeFailed,
    /// Socket closed; `was_clean` mirrors WebSocket `CloseEvent.wasClean`.
    Closed {
        was_clean: bool,
        close_code: Option<u16>,
        reason: String,
    },
}

/// One opened backend session (ticket + WebSocket transport).
///
/// `open` returning `Ok` means the socket handshake completed; the backend is
/// responsible for sending the realtime `start` frame using the language from
/// [`VoiceInputOpenParams`] and then yielding `Started` once the server acks.
pub trait VoiceInputBackendSession: Send + Sync + 'static {
    fn send_audio(&self, chunk: Vec<u8>) -> StaticFuture<ServiceResult<()>>;
    fn finish(&self) -> StaticFuture<ServiceResult<()>>;
    fn cancel(&self) -> StaticFuture<ServiceResult<()>>;
    /// Next event; `None` ends the stream.
    fn next_event(&self) -> StaticFuture<Option<VoiceBackendEvent>>;
    fn close(&self) -> StaticFuture<ServiceResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

pub struct VoiceBackendConnection {
    pub session: Arc<dyn VoiceInputBackendSession>,
    pub via_proxy: bool,
}

/// Injectable voice recognition transport (ticket HTTP + realtime WebSocket).
///
/// `open` errors: an error named `"VoiceHandshakeFailed"` maps to `failed`, an
/// error with HTTP `status` maps via [`map_asr_error_code`] using `code` when it
/// is a string, and any other error maps to `network`.
pub trait VoiceInputBackend: Send + Sync + 'static {
    fn open(
        &self,
        params: VoiceInputOpenParams,
    ) -> StaticFuture<ServiceResult<VoiceBackendConnection>>;
}

fn map_open_error(error: &ServiceError) -> VoiceInputErrorCode {
    if error.name == "VoiceHandshakeFailed" {
        return VoiceInputErrorCode::Failed;
    }
    if error.name == "VoiceInputError" {
        if let Some(Value::String(code)) = error.code() {
            if let Some(code) = VoiceInputErrorCode::parse(code) {
                return code;
            }
        }
    }
    if let Some(status) = error.status() {
        let code = match error.code() {
            Some(Value::String(text)) => Some(text.as_str()),
            _ => None,
        };
        return map_asr_error_code(code, Some(status));
    }
    VoiceInputErrorCode::Network
}

struct SessionData {
    language: VoiceInputLanguage,
    opened: bool,
    via_proxy: bool,
    started: bool,
    finish_requested: bool,
    settled: bool,
    pending: Vec<Vec<u8>>,
    sent_bytes: u64,
    server_session_id: Option<String>,
    provider: Option<String>,
    backend: Option<Arc<dyn VoiceInputBackendSession>>,
}

struct Session {
    attempt_id: String,
    data: Mutex<SessionData>,
    stop_tx: watch::Sender<bool>,
}

struct ServiceState {
    current: Option<Arc<Session>>,
    disposed: bool,
}

struct Inner {
    backend: Option<Arc<dyn VoiceInputBackend>>,
    listeners: Mutex<Vec<(u64, EventListener)>>,
    next_listener_id: AtomicU64,
    state: Mutex<ServiceState>,
}

impl Inner {
    fn is_current(&self, session: &Arc<Session>) -> bool {
        let state = lock(&self.state);
        state
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, session))
    }

    fn is_settled(&self, session: &Arc<Session>) -> bool {
        lock(&session.data).settled
    }

    fn emit(&self, session: &Arc<Session>, event: VoiceInputEvent) -> bool {
        let terminal = event.is_terminal();
        {
            let state = lock(&self.state);
            let is_current = state
                .current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, session));
            if !is_current {
                return false;
            }
            let mut data = lock(&session.data);
            if data.settled {
                return false;
            }
            if terminal {
                data.settled = true;
            }
        }
        let listeners: Vec<EventListener> = {
            let listeners = lock(&self.listeners);
            listeners
                .iter()
                .map(|(_, listener)| Arc::clone(listener))
                .collect()
        };
        if !listeners.is_empty() {
            if let Ok(json) = serde_json::to_value(&event) {
                let value = json_to_value(json);
                for listener in listeners {
                    listener(value.clone());
                }
            }
        }
        true
    }

    async fn release(&self, session: &Arc<Session>) {
        let backend = {
            let mut state = lock(&self.state);
            if state
                .current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, session))
            {
                state.current = None;
            }
            lock(&session.data).backend.take()
        };
        let _ = session.stop_tx.send(true);
        if let Some(backend) = backend {
            if let Err(error) = backend.close().await {
                tracing::warn!(%error, "voice input backend close failed");
            }
        }
    }

    async fn fail(&self, session: &Arc<Session>, code: VoiceInputErrorCode) {
        let event = VoiceInputEvent::Error {
            attempt_id: session.attempt_id.clone(),
            code,
        };
        if !self.emit(session, event) {
            return;
        }
        self.release(session).await;
    }

    fn spawn_driver(self: &Arc<Self>, session: Arc<Session>, backend: Arc<dyn VoiceInputBackend>) {
        let inner = Arc::clone(self);
        let mut stop_rx = session.stop_tx.subscribe();
        tokio::spawn(async move {
            inner.drive_session(session, backend, &mut stop_rx).await;
        });
    }

    async fn drive_session(
        self: &Arc<Self>,
        session: Arc<Session>,
        backend: Arc<dyn VoiceInputBackend>,
        stop_rx: &mut watch::Receiver<bool>,
    ) {
        let attempt_id = session.attempt_id.clone();
        let language = lock(&session.data).language;
        let opened = backend
            .open(VoiceInputOpenParams {
                attempt_id: attempt_id.clone(),
                language,
            })
            .await;
        let connection = match opened {
            Ok(connection) => connection,
            Err(error) => {
                if self.is_current(&session) {
                    let code = map_open_error(&error);
                    self.fail(&session, code).await;
                }
                return;
            }
        };
        {
            let mut data = lock(&session.data);
            data.opened = true;
            data.via_proxy = connection.via_proxy;
            data.backend = Some(Arc::clone(&connection.session));
        }
        if !self.is_current(&session) {
            let _ = connection.session.close().await;
            return;
        }
        loop {
            if self.is_settled(&session) || !self.is_current(&session) {
                return;
            }
            let next = connection.session.next_event();
            tokio::pin!(next);
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    return;
                }
                event = &mut next => {
                    let Some(event) = event else {
                        if self.is_current(&session) && !self.is_settled(&session) {
                            self.fail(&session, VoiceInputErrorCode::Failed).await;
                        }
                        return;
                    };
                    match event {
                        VoiceBackendEvent::Started { server_session_id, provider } => {
                            let (pending, finish_requested) = {
                                let mut data = lock(&session.data);
                                data.started = true;
                                data.server_session_id = server_session_id;
                                data.provider = provider;
                                (std::mem::take(&mut data.pending), data.finish_requested)
                            };
                            if !self.emit(
                                &session,
                                VoiceInputEvent::Started {
                                    attempt_id: attempt_id.clone(),
                                },
                            ) {
                                return;
                            }
                            for chunk in pending {
                                if !self.is_current(&session) || self.is_settled(&session) {
                                    return;
                                }
                                {
                                    let mut data = lock(&session.data);
                                    data.sent_bytes += chunk.len() as u64;
                                }
                                if let Err(error) = connection.session.send_audio(chunk).await {
                                    tracing::warn!(%error, "voice input pending audio send failed");
                                }
                            }
                            if finish_requested
                                && self.is_current(&session)
                                && !self.is_settled(&session)
                            {
                                if let Err(error) = connection.session.finish().await {
                                    tracing::warn!(%error, "voice input finish request failed");
                                }
                            }
                        }
                        VoiceBackendEvent::Result { text } => {
                            if !self.emit(
                                &session,
                                VoiceInputEvent::Result {
                                    attempt_id: attempt_id.clone(),
                                    text,
                                },
                            ) {
                                return;
                            }
                        }
                        VoiceBackendEvent::Completed { text } => {
                            let _ = self.emit(
                                &session,
                                VoiceInputEvent::Completed {
                                    attempt_id: attempt_id.clone(),
                                    text,
                                },
                            );
                            self.release(&session).await;
                            return;
                        }
                        VoiceBackendEvent::Error { code } => {
                            let mapped = map_asr_error_code(Some(code.as_str()), None);
                            self.fail(&session, mapped).await;
                            return;
                        }
                        VoiceBackendEvent::HandshakeFailed => {
                            self.fail(&session, VoiceInputErrorCode::Failed).await;
                            return;
                        }
                        VoiceBackendEvent::Closed {
                            was_clean,
                            close_code: _,
                            reason: _,
                        } => {
                            let (via_proxy, was_opened, started) = {
                                let data = lock(&session.data);
                                (data.via_proxy, data.opened, data.started)
                            };
                            let code = if via_proxy && was_opened && !started && !was_clean {
                                VoiceInputErrorCode::Proxy
                            } else {
                                VoiceInputErrorCode::Failed
                            };
                            self.fail(&session, code).await;
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// `voice-input` service implementation.
pub struct VoiceInputService {
    inner: Arc<Inner>,
}

impl VoiceInputService {
    /// Creates a service without a recognition backend; sessions fail with
    /// the explicit `unavailable` error code.
    pub fn new() -> Self {
        Self::with_options(None)
    }

    pub fn with_backend(backend: Arc<dyn VoiceInputBackend>) -> Self {
        Self::with_options(Some(backend))
    }

    pub fn with_options(backend: Option<Arc<dyn VoiceInputBackend>>) -> Self {
        let inner = Arc::new(Inner {
            backend,
            listeners: Mutex::new(Vec::new()),
            next_listener_id: AtomicU64::new(0),
            state: Mutex::new(ServiceState {
                current: None,
                disposed: false,
            }),
        });
        Self { inner }
    }

    pub fn has_backend(&self) -> bool {
        self.inner.backend.is_some()
    }

    pub async fn start(
        &self,
        attempt_id: String,
        language: VoiceInputLanguage,
    ) -> ServiceResult<()> {
        let previous = {
            let mut state = lock(&self.inner.state);
            if state.disposed {
                return Err(ServiceError::named(
                    "VoiceInputDisposed",
                    "Voice input service is disposed",
                ));
            }
            state.current.take()
        };
        if let Some(previous) = previous {
            {
                let mut data = lock(&previous.data);
                data.settled = true;
            }
            let _ = previous.stop_tx.send(true);
            let previous_backend = lock(&previous.data).backend.take();
            if let Some(backend) = previous_backend {
                tokio::spawn(async move {
                    let _ = backend.cancel().await;
                    let _ = backend.close().await;
                });
            }
        }
        let (stop_tx, _) = watch::channel(false);
        let session = Arc::new(Session {
            attempt_id: attempt_id.clone(),
            data: Mutex::new(SessionData {
                language,
                opened: false,
                via_proxy: false,
                started: false,
                finish_requested: false,
                settled: false,
                pending: Vec::new(),
                sent_bytes: 0,
                server_session_id: None,
                provider: None,
                backend: None,
            }),
            stop_tx,
        });
        {
            let mut state = lock(&self.inner.state);
            state.current = Some(Arc::clone(&session));
        }
        match &self.inner.backend {
            Some(backend) => {
                self.inner
                    .spawn_driver(Arc::clone(&session), Arc::clone(backend));
                Ok(())
            }
            None => {
                let _ = self.inner.emit(
                    &session,
                    VoiceInputEvent::Error {
                        attempt_id,
                        code: VoiceInputErrorCode::Unavailable,
                    },
                );
                {
                    let mut state = lock(&self.inner.state);
                    if state
                        .current
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &session))
                    {
                        state.current = None;
                    }
                }
                let _ = session.stop_tx.send(true);
                Ok(())
            }
        }
    }

    pub async fn send_audio(&self, attempt_id: &str, chunk: Vec<u8>) -> ServiceResult<()> {
        let session = {
            let state = lock(&self.inner.state);
            state
                .current
                .as_ref()
                .filter(|session| session.attempt_id == attempt_id)
                .map(Arc::clone)
        };
        let Some(session) = session else {
            return Ok(());
        };
        let (started, finish_requested, backend) = {
            let mut data = lock(&session.data);
            if data.finish_requested {
                return Ok(());
            }
            if !data.started {
                data.pending.push(chunk);
                return Ok(());
            }
            data.sent_bytes += chunk.len() as u64;
            (data.started, data.finish_requested, data.backend.clone())
        };
        debug_assert!(started && !finish_requested);
        if let Some(backend) = backend {
            backend.send_audio(chunk).await?;
        }
        Ok(())
    }

    pub async fn finish(&self, attempt_id: &str) -> ServiceResult<()> {
        let session = {
            let state = lock(&self.inner.state);
            state
                .current
                .as_ref()
                .filter(|session| session.attempt_id == attempt_id)
                .map(Arc::clone)
        };
        let Some(session) = session else {
            return Ok(());
        };
        let (started, backend) = {
            let mut data = lock(&session.data);
            if data.finish_requested {
                return Ok(());
            }
            data.finish_requested = true;
            (data.started, data.backend.clone())
        };
        if started {
            if let Some(backend) = backend {
                backend.finish().await?;
            }
        }
        Ok(())
    }

    pub async fn cancel(&self, attempt_id: &str) -> ServiceResult<()> {
        let session = {
            let state = lock(&self.inner.state);
            state
                .current
                .as_ref()
                .filter(|session| session.attempt_id == attempt_id)
                .map(Arc::clone)
        };
        let Some(session) = session else {
            return Ok(());
        };
        {
            let mut state = lock(&self.inner.state);
            if !state
                .current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &session))
            {
                return Ok(());
            }
            state.current = None;
        }
        let backend = {
            let mut data = lock(&session.data);
            data.settled = true;
            data.backend.take()
        };
        let _ = session.stop_tx.send(true);
        if let Some(backend) = backend {
            let _ = backend.cancel().await;
            let _ = backend.close().await;
        }
        Ok(())
    }

    pub async fn dispose_all(&self) {
        let previous = {
            let mut state = lock(&self.inner.state);
            state.disposed = true;
            state.current.take()
        };
        if let Some(session) = previous {
            let backend = {
                let mut data = lock(&session.data);
                data.settled = true;
                data.backend.take()
            };
            let _ = session.stop_tx.send(true);
            if let Some(backend) = backend {
                let _ = backend.close().await;
            }
        }
        lock(&self.inner.listeners).clear();
    }

    pub fn on_event(self: &Arc<Self>, listener: EventListener) -> Subscription {
        let listener_id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst) + 1;
        lock(&self.inner.listeners).push((listener_id, listener));
        let inner = Arc::clone(&self.inner);
        Subscription::new(move || {
            let mut listeners = lock(&inner.listeners);
            listeners.retain(|(id, _)| *id != listener_id);
        })
    }
}

impl Default for VoiceInputService {
    fn default() -> Self {
        Self::new()
    }
}

// ── Channel ───────────────────────────────────────────────────────────────────

fn parse_object_arg(args: &[&Value], name: &str) -> Result<Json, Error> {
    let value = required_arg(args, 0, name)?;
    let json = value_to_json(value);
    if json.is_object() {
        Ok(json)
    } else {
        Err(Error::new(format!("{name} must be an object")))
    }
}

fn required_string(object: &Json, key: &str) -> Result<String, Error> {
    object
        .get(key)
        .and_then(Json::as_str)
        .map(str::to_owned)
        .ok_or_else(|| Error::new(format!("{key} must be a string")))
}

fn parse_chunk(object: &Json) -> Result<Vec<u8>, Error> {
    let Some(chunk) = object.get("chunk") else {
        return Err(Error::new("chunk is required"));
    };
    let Json::Array(items) = chunk else {
        return Err(Error::new("chunk must be a Uint8Array"));
    };
    let mut bytes = Vec::with_capacity(items.len());
    for item in items {
        let Some(value) = json_integer(item) else {
            return Err(Error::new("chunk must be a Uint8Array"));
        };
        if !(0..=255).contains(&value) {
            return Err(Error::new("chunk must be a Uint8Array"));
        }
        bytes.push(value as u8);
    }
    Ok(bytes)
}

pub struct VoiceInputChannel {
    service: Arc<VoiceInputService>,
}

impl VoiceInputChannel {
    pub fn new(service: Arc<VoiceInputService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        VOICE_INPUT
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for VoiceInputChannel {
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
                "start" => {
                    let params = parse_object_arg(&args, "params")?;
                    let attempt_id = required_string(&params, "attemptId")?;
                    let language_raw = required_string(&params, "language")?;
                    let Some(language) = VoiceInputLanguage::parse(&language_raw) else {
                        return Err(Error::new("language must be \"zh-CN\" or \"en-US\""));
                    };
                    self.service.start(attempt_id, language).await?;
                    Ok(Value::Undefined)
                }
                "sendAudio" => {
                    let params = parse_object_arg(&args, "params")?;
                    let attempt_id = required_string(&params, "attemptId")?;
                    let chunk = parse_chunk(&params)?;
                    self.service.send_audio(&attempt_id, chunk).await?;
                    Ok(Value::Undefined)
                }
                "finish" => {
                    let params = parse_object_arg(&args, "params")?;
                    let attempt_id = required_string(&params, "attemptId")?;
                    self.service.finish(&attempt_id).await?;
                    Ok(Value::Undefined)
                }
                "cancel" => {
                    let params = parse_object_arg(&args, "params")?;
                    let attempt_id = required_string(&params, "attemptId")?;
                    self.service.cancel(&attempt_id).await?;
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
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            "onEvent" => Ok(self.service.on_event(listener)),
            other => Err(event_not_found(other)),
        }
    }
}

pub fn register_voice_input_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<VoiceInputService>,
) {
    server.register_channel(VOICE_INPUT, Arc::new(VoiceInputChannel::new(service)));
}
