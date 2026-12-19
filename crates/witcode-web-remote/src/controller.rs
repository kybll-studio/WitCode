//! `WebRemoteController`: orchestration of the pure state machine, pairing codes, session tokens,
//! transport selection and contract-shaped status/start payloads.
//!
//! `getWebRemoteControlStatus` currently returns `{"status":"idle"}` in `src-tauri`; the idle
//! [`WebRemoteController::status`] serializes to exactly the same JSON so R1 can replace the stub
//! with a single source of truth without changing renderer semantics.

use serde::Serialize;

use crate::pairing::{PairingCodeStore, PairingError};
use crate::relay::frame::WS_PATH;
use crate::relay::loopback::LoopbackTransport;
use crate::relay::{build_connect_url, RelayLink, RelayTransport, TransportError, TransportKind};
use crate::security::{
    validate_endpoint_url, LoopbackHost, OriginPolicy, RelayV2Endpoints, RemoteLimits,
    SecurityError,
};
use crate::state::{
    transition, ControllerEffects, ControllerEvent, RemoteState, Transition, TransitionError,
    WebRemoteFailureReason,
};
use crate::token::{
    generate_device_token, generate_session_id, IssuedToken, TokenAuthority, TokenError,
    VerifiedToken, WindowBinding,
};

/// Transport configuration chosen at start time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportSettings {
    /// Local direct connect (`http://127.0.0.1:<port>` or `http://[::1]:<port>`).
    Loopback { host: LoopbackHost, port: u16 },
    /// Self-hosted Relay V2 base URL (`https://…` or loopback). Real network transport is R1.
    RelayV2 { base_url: String },
}

/// Settings validated before every start and applied on change (rotating/revoking credentials).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteSettings {
    pub transport: TransportSettings,
    pub limits: RemoteLimits,
}

impl RemoteSettings {
    /// Loopback settings with default limits.
    pub fn loopback(host: LoopbackHost, port: u16) -> Self {
        Self {
            transport: TransportSettings::Loopback { host, port },
            limits: RemoteLimits::default(),
        }
    }

    /// Relay V2 settings with default limits.
    pub fn relay_v2(base_url: impl Into<String>) -> Self {
        Self {
            transport: TransportSettings::RelayV2 {
                base_url: base_url.into(),
            },
            limits: RemoteLimits::default(),
        }
    }

    /// Validates limits and transport endpoint (https or explicit loopback, no query ticket).
    pub fn validate(&self) -> Result<(), SecurityError> {
        self.limits.validate()?;
        match &self.transport {
            TransportSettings::Loopback { host, port } => {
                if *port == 0 {
                    return Err(SecurityError::InvalidPort);
                }
                let raw = format!("http://{}:{port}", host.url_host());
                let endpoint = validate_endpoint_url(&raw)?;
                if !endpoint.origin().is_loopback() {
                    return Err(SecurityError::InvalidLoopbackHost);
                }
            }
            TransportSettings::RelayV2 { base_url } => {
                let endpoints = RelayV2Endpoints::new(base_url)?;
                endpoints.validate_websocket_url()?;
            }
        }
        Ok(())
    }
}

/// Contract `WebRemoteControlContext` input for `startWebRemoteControl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartContext {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub remote_session_id: Option<String>,
    pub initial_task_id: Option<String>,
}

impl StartContext {
    pub fn new(workspace_path: impl Into<String>) -> Self {
        Self {
            workspace_path: workspace_path.into(),
            workspace_identity: None,
            remote_session_id: None,
            initial_task_id: None,
        }
    }

    fn validate(&self) -> Result<(), ControllerError> {
        if self.workspace_path.trim().is_empty() {
            return Err(ControllerError::InvalidContext(
                "workspacePath must not be empty".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Contract `WebRemoteControlFailure` payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebRemoteFailure {
    pub reason: WebRemoteFailureReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Contract `WebRemoteControlStatus` payload. Optional fields are omitted when absent so the idle
/// payload is exactly `{"status":"idle"}`.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebRemoteControlStatus {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_control_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mobile_connected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<WebRemoteFailure>,
}

impl std::fmt::Debug for WebRemoteControlStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebRemoteControlStatus")
            .field("status", &self.status)
            .field("session_id", &self.session_id)
            .field("window_control_session_id", &self.window_control_session_id)
            .field(
                "device_token",
                &self.device_token.as_ref().map(|_| "[redacted]"),
            )
            .field("token_kind", &self.token_kind)
            .field("expires_at", &self.expires_at)
            .field("mobile_connected", &self.mobile_connected)
            .field("qr_url", &self.qr_url.as_ref().map(|_| "[redacted]"))
            .field(
                "connect_url",
                &self.connect_url.as_ref().map(|_| "[redacted]"),
            )
            .field("workspace_path", &self.workspace_path)
            .field("workspace_identity", &self.workspace_identity)
            .field("remote_session_id", &self.remote_session_id)
            .field("initial_task_id", &self.initial_task_id)
            .field("error", &self.error)
            .field("failure", &self.failure)
            .finish()
    }
}

/// Contract `WebRemoteControlStartResult` payload (`status` is `running` or `connecting`).
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebRemoteStartResult {
    pub status: String,
    pub session_id: String,
    pub window_control_session_id: String,
    pub device_token: String,
    pub token_kind: String,
    pub expires_at: u64,
    pub qr_url: String,
    pub connect_url: String,
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_task_id: Option<String>,
}

impl std::fmt::Debug for WebRemoteStartResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebRemoteStartResult")
            .field("status", &self.status)
            .field("session_id", &self.session_id)
            .field("window_control_session_id", &self.window_control_session_id)
            .field("device_token", &"[redacted]")
            .field("token_kind", &self.token_kind)
            .field("expires_at", &self.expires_at)
            .field("qr_url", &"[redacted]")
            .field("connect_url", &"[redacted]")
            .field("workspace_path", &self.workspace_path)
            .field("workspace_identity", &self.workspace_identity)
            .field("remote_session_id", &self.remote_session_id)
            .field("initial_task_id", &self.initial_task_id)
            .finish()
    }
}

/// Token kind reported by the contract for window pairing.
pub const TOKEN_KIND_WINDOW_PAIRING: &str = "window-pairing";

/// Errors from controller operations.
///
/// `Display` text is sanitized through [`sanitize_failure_message`] because callers surface it in
/// status/failure payloads and error strings; wrapped transport/security/token errors may carry
/// dynamic provider text, so credentials/URLs must not leak through formatting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControllerError {
    Transition(TransitionError),
    Security(SecurityError),
    Transport(TransportError),
    Token(TokenError),
    Pairing(PairingError),
    InvalidContext(String),
    AuthRequired,
    NoActiveSession,
    SessionBindingMismatch,
    PairingUnavailable,
}

impl std::fmt::Display for ControllerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let raw = match self {
            ControllerError::Transition(error) => format!("invalid state transition: {error}"),
            ControllerError::Security(error) => format!("security validation failed: {error}"),
            ControllerError::Transport(error) => format!("transport error: {error}"),
            ControllerError::Token(error) => format!("token error: {error}"),
            ControllerError::Pairing(error) => format!("pairing error: {error}"),
            ControllerError::InvalidContext(message) => {
                format!("invalid start context: {message}")
            }
            ControllerError::AuthRequired => "remote auth is required".to_owned(),
            ControllerError::NoActiveSession => "no active remote session".to_owned(),
            ControllerError::SessionBindingMismatch => "session window binding mismatch".to_owned(),
            ControllerError::PairingUnavailable => {
                "pairing is not available in the current state".to_owned()
            }
        };
        f.write_str(&sanitize_failure_message(&raw))
    }
}

impl std::error::Error for ControllerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ControllerError::Transition(error) => Some(error),
            ControllerError::Security(error) => Some(error),
            ControllerError::Transport(error) => Some(error),
            ControllerError::Token(error) => Some(error),
            ControllerError::Pairing(error) => Some(error),
            ControllerError::InvalidContext(_)
            | ControllerError::AuthRequired
            | ControllerError::NoActiveSession
            | ControllerError::SessionBindingMismatch
            | ControllerError::PairingUnavailable => None,
        }
    }
}

impl From<TransitionError> for ControllerError {
    fn from(error: TransitionError) -> Self {
        Self::Transition(error)
    }
}

impl From<SecurityError> for ControllerError {
    fn from(error: SecurityError) -> Self {
        Self::Security(error)
    }
}

impl From<TransportError> for ControllerError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<TokenError> for ControllerError {
    fn from(error: TokenError) -> Self {
        Self::Token(error)
    }
}

impl From<PairingError> for ControllerError {
    fn from(error: PairingError) -> Self {
        Self::Pairing(error)
    }
}

struct ActiveSession {
    context: StartContext,
    session_id: String,
    window_control_session_id: String,
    device_token: String,
    authority: TokenAuthority,
    token: IssuedToken,
    qr_url: String,
    connect_url: String,
    /// Set only after the one-time pairing code was consumed for this session. Until then the
    /// pre-issued token must not authorize a mobile connection.
    paired: bool,
}

struct PreparedSession {
    session: ActiveSession,
    pairing: PairingCodeStore,
    link: Option<Box<dyn RelayLink>>,
    next_state: RemoteState,
}

impl ActiveSession {
    fn binding(&self) -> WindowBinding {
        WindowBinding::new(
            self.window_control_session_id.clone(),
            self.device_token.clone(),
        )
    }
}

/// Web remote control controller. Pure logic: no network, no platform I/O.
pub struct WebRemoteController {
    settings: RemoteSettings,
    state: RemoteState,
    session: Option<ActiveSession>,
    pairing: PairingCodeStore,
    transport_kind: Option<TransportKind>,
    link: Option<Box<dyn RelayLink>>,
    last_context: Option<StartContext>,
    last_failure: Option<WebRemoteFailure>,
}

impl std::fmt::Debug for WebRemoteController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebRemoteController")
            .field("state", &self.state)
            .field("has_session", &self.session.is_some())
            .field("transport_kind", &self.transport_kind)
            .field("has_link", &self.link.is_some())
            .finish()
    }
}

impl WebRemoteController {
    /// Creates an idle controller with validated settings.
    pub fn new(settings: RemoteSettings) -> Result<Self, ControllerError> {
        settings.validate()?;
        let pairing = PairingCodeStore::from_limits(&settings.limits)?;
        Ok(Self {
            settings,
            state: RemoteState::Idle,
            session: None,
            pairing,
            transport_kind: None,
            link: None,
            last_context: None,
            last_failure: None,
        })
    }

    /// Current state.
    pub fn state(&self) -> RemoteState {
        self.state
    }

    /// Current settings.
    pub fn settings(&self) -> &RemoteSettings {
        &self.settings
    }

    /// Whether a mobile/window client is currently connected.
    pub fn mobile_connected(&self) -> bool {
        self.state == RemoteState::Active
    }

    /// Current raw session token (for tests / bridge wiring).
    ///
    /// The pre-pairing token is not usable until [`Self::consume_pairing_code`] succeeds; pairing
    /// replaces it with a freshly issued token and marks the session paired.
    pub fn session_token(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.token.token.as_str())
    }

    /// Window binding of the active session.
    pub fn window_binding(&self) -> Option<WindowBinding> {
        self.session.as_ref().map(ActiveSession::binding)
    }

    /// Origin policy derived from the active transport endpoint (for loopback/relay WS handlers).
    pub fn origin_policy(&self) -> Result<OriginPolicy, ControllerError> {
        let endpoint = match &self.settings.transport {
            TransportSettings::Loopback { host, port } => {
                let raw = format!("http://{}:{port}", host.url_host());
                validate_endpoint_url(&raw)?
            }
            TransportSettings::RelayV2 { base_url } => {
                let endpoints = RelayV2Endpoints::new(base_url)?;
                endpoints.validate_websocket_url()?;
                endpoints.base().clone()
            }
        };
        match &self.settings.transport {
            TransportSettings::Loopback { host, port } => {
                Ok(OriginPolicy::for_loopback_host(*host, *port)?)
            }
            TransportSettings::RelayV2 { .. } => Ok(OriginPolicy::for_endpoint(&endpoint)),
        }
    }

    /// Contract status payload.
    pub fn status(&self) -> WebRemoteControlStatus {
        let mut status = WebRemoteControlStatus {
            status: self.state.status_kind().to_owned(),
            session_id: None,
            window_control_session_id: None,
            device_token: None,
            token_kind: None,
            expires_at: None,
            mobile_connected: None,
            qr_url: None,
            connect_url: None,
            workspace_path: None,
            workspace_identity: None,
            remote_session_id: None,
            initial_task_id: None,
            error: None,
            failure: None,
        };
        if let Some(session) = &self.session {
            status.session_id = Some(session.session_id.clone());
            status.window_control_session_id = Some(session.window_control_session_id.clone());
            status.device_token = Some(session.device_token.clone());
            status.token_kind = Some(TOKEN_KIND_WINDOW_PAIRING.to_owned());
            status.expires_at = Some(session.token.expires_at);
            status.mobile_connected = Some(self.state == RemoteState::Active);
            status.qr_url = Some(session.qr_url.clone());
            status.connect_url = Some(session.connect_url.clone());
            status.workspace_path = Some(session.context.workspace_path.clone());
            status.workspace_identity = session.context.workspace_identity.clone();
            status.remote_session_id = session.context.remote_session_id.clone();
            status.initial_task_id = session.context.initial_task_id.clone();
        } else if self.state == RemoteState::Error {
            if let Some(context) = &self.last_context {
                status.workspace_path = Some(context.workspace_path.clone());
                status.workspace_identity = context.workspace_identity.clone();
                status.remote_session_id = context.remote_session_id.clone();
                status.initial_task_id = context.initial_task_id.clone();
            }
        }
        if self.state == RemoteState::Error {
            if let Some(failure) = &self.last_failure {
                status.error = Some(
                    failure
                        .message
                        .clone()
                        .unwrap_or_else(|| failure.reason.as_str().to_owned()),
                );
                status.failure = Some(failure.clone());
            }
        }
        status
    }

    /// Starts a Web remote control session.
    ///
    /// Loopback mode connects the in-memory device link synchronously and lands in `running`.
    /// Relay V2 mode validates the endpoint and waits in `connecting` for the R1 WS client to call
    /// [`Self::on_transport_ready`] (no fake success without a real transport).
    pub fn start(
        &mut self,
        context: StartContext,
        now_secs: u64,
    ) -> Result<WebRemoteStartResult, ControllerError> {
        context.validate()?;
        self.settings.validate()?;
        if self.state == RemoteState::AuthRequired {
            return Err(ControllerError::AuthRequired);
        }
        let start_transition = transition(self.state, ControllerEvent::Start)?;
        self.state = start_transition.to;
        self.last_failure = None;
        self.revoke_credentials();

        match self.prepare_session(context.clone(), now_secs) {
            Ok(prepared) => {
                let PreparedSession {
                    session,
                    pairing,
                    link,
                    next_state,
                } = prepared;
                self.last_context = Some(context.clone());
                let result = WebRemoteStartResult {
                    status: next_state.status_kind().to_owned(),
                    session_id: session.session_id.clone(),
                    window_control_session_id: session.window_control_session_id.clone(),
                    device_token: session.device_token.clone(),
                    token_kind: TOKEN_KIND_WINDOW_PAIRING.to_owned(),
                    expires_at: session.token.expires_at,
                    qr_url: session.qr_url.clone(),
                    connect_url: session.connect_url.clone(),
                    workspace_path: context.workspace_path.clone(),
                    workspace_identity: context.workspace_identity.clone(),
                    remote_session_id: context.remote_session_id.clone(),
                    initial_task_id: context.initial_task_id.clone(),
                };
                self.session = Some(session);
                self.pairing = pairing;
                self.link = link;
                self.transport_kind = Some(match &self.settings.transport {
                    TransportSettings::Loopback { .. } => TransportKind::Loopback,
                    TransportSettings::RelayV2 { .. } => TransportKind::RelayV2,
                });
                let event = if next_state == RemoteState::Running {
                    ControllerEvent::TransportReady
                } else {
                    ControllerEvent::TransportConnecting
                };
                let ready = transition(self.state, event)?;
                self.state = ready.to;
                Ok(result)
            }
            Err(err) => self.record_start_failure(err),
        }
    }

    /// Records a failed start attempt: revokes partially prepared credentials, stores a sanitized
    /// failure message for status reporting and returns the original (sanitized `Display`) error.
    fn record_start_failure(
        &mut self,
        err: ControllerError,
    ) -> Result<WebRemoteStartResult, ControllerError> {
        self.revoke_credentials();
        let reason = match &err {
            ControllerError::Transport(_) => WebRemoteFailureReason::RelayUnavailable,
            ControllerError::Security(_) => WebRemoteFailureReason::RelayUnavailable,
            ControllerError::AuthRequired => WebRemoteFailureReason::AuthRequired,
            _ => WebRemoteFailureReason::UnexpectedError,
        };
        self.last_failure = Some(WebRemoteFailure {
            reason,
            message: Some(sanitize_failure_message(&err.to_string())),
        });
        self.state = RemoteState::Error;
        Err(err)
    }

    fn prepare_session(
        &self,
        context: StartContext,
        now_secs: u64,
    ) -> Result<PreparedSession, ControllerError> {
        let limits = &self.settings.limits;
        let authority = TokenAuthority::generate()?;
        let device_token = generate_device_token()?;
        let window_control_session_id = generate_session_id()?;
        let session_id = generate_session_id()?;
        let binding = WindowBinding::new(window_control_session_id.clone(), device_token.clone());
        let token = authority.issue(&binding, now_secs, limits.session_ttl_secs)?;

        let mut pairing = PairingCodeStore::from_limits(limits)?;
        let code = pairing.issue(now_secs)?;

        let (connect_url, qr_url, link, next_state) = match &self.settings.transport {
            TransportSettings::Loopback { host, port } => {
                let transport = LoopbackTransport::new_with_limits(*host, *port, limits)?;
                let connect_url = transport.connect_url(&code.code);
                let qr_url = connect_url.clone();
                let link = transport.connect_device(limits)?;
                (connect_url, qr_url, Some(link), RemoteState::Running)
            }
            TransportSettings::RelayV2 { base_url } => {
                let endpoints = RelayV2Endpoints::new(base_url)?;
                endpoints.validate_websocket_url()?;
                let connect_url = build_connect_url(endpoints.base(), &code.code);
                let qr_url = connect_url.clone();
                (connect_url, qr_url, None, RemoteState::Connecting)
            }
        };

        let session = ActiveSession {
            context,
            session_id,
            window_control_session_id,
            device_token,
            authority,
            token,
            qr_url,
            connect_url,
            paired: false,
        };
        Ok(PreparedSession {
            session,
            pairing,
            link,
            next_state,
        })
    }

    /// Consumes a one-time pairing code and issues a fresh session token bound to the active window.
    pub fn consume_pairing_code(
        &mut self,
        code: &str,
        binding: &WindowBinding,
        now_secs: u64,
    ) -> Result<IssuedToken, ControllerError> {
        if self.state != RemoteState::Running {
            return Err(ControllerError::PairingUnavailable);
        }
        let ttl_secs = self.settings.limits.session_ttl_secs;
        let Some(session) = self.session.as_mut() else {
            return Err(ControllerError::NoActiveSession);
        };
        if &session.binding() != binding {
            return Err(ControllerError::SessionBindingMismatch);
        }
        self.pairing.consume(code, now_secs)?;
        let issued = session.authority.issue(binding, now_secs, ttl_secs)?;
        session.token = issued.clone();
        session.paired = true;
        Ok(issued)
    }

    /// Verifies a session token against the active session and supplied window binding.
    ///
    /// Tokens are only accepted after the one-time pairing code was consumed for this session.
    pub fn authorize_session_token(
        &self,
        token: &str,
        binding: &WindowBinding,
        now_secs: u64,
    ) -> Result<VerifiedToken, ControllerError> {
        if !self.state.accepts_session_tokens() {
            return Err(ControllerError::NoActiveSession);
        }
        let Some(session) = self.session.as_ref() else {
            return Err(ControllerError::NoActiveSession);
        };
        if &session.binding() != binding {
            return Err(ControllerError::SessionBindingMismatch);
        }
        if !session.paired {
            return Err(ControllerError::PairingUnavailable);
        }
        session
            .authority
            .verify(token, binding, now_secs)
            .map_err(ControllerError::Token)
    }

    /// Marks the paired mobile/window client as connected (`running` → `active`).
    pub fn mark_mobile_connected(
        &mut self,
        window_control_session_id: &str,
        token: &str,
        now_secs: u64,
    ) -> Result<Transition, ControllerError> {
        let Some(session) = self.session.as_ref() else {
            return Err(ControllerError::NoActiveSession);
        };
        if session.window_control_session_id != window_control_session_id {
            return Err(ControllerError::SessionBindingMismatch);
        }
        let binding = session.binding();
        session.authority.verify(token, &binding, now_secs)?;
        let t = transition(self.state, ControllerEvent::MobileConnected)?;
        if !session.paired {
            return Err(ControllerError::PairingUnavailable);
        }
        self.state = t.to;
        Ok(t)
    }

    /// Marks the connected mobile/window client as disconnected (`active` → `running`).
    pub fn mark_mobile_disconnected(
        &mut self,
        window_control_session_id: &str,
    ) -> Result<Transition, ControllerError> {
        let Some(session) = self.session.as_ref() else {
            return Err(ControllerError::NoActiveSession);
        };
        if session.window_control_session_id != window_control_session_id {
            return Err(ControllerError::SessionBindingMismatch);
        }
        let t = transition(self.state, ControllerEvent::MobileDisconnected)?;
        self.state = t.to;
        Ok(t)
    }

    /// Transport reported ready (`connecting`/`starting` → `running`).
    pub fn on_transport_ready(&mut self) -> Result<Transition, ControllerError> {
        let t = transition(self.state, ControllerEvent::TransportReady)?;
        self.state = t.to;
        Ok(t)
    }

    /// Transport failed; credentials are revoked and the controller enters `error`.
    ///
    /// The message is sanitized before being stored/published: URLs, bearer/basic credentials,
    /// `token=`/`password=`/`pair=`-style values and token/pairing-code-shaped words are redacted
    /// and control characters/ANSI escapes stripped.
    pub fn on_transport_failed(
        &mut self,
        message: impl Into<String>,
    ) -> Result<Transition, ControllerError> {
        let t = transition(self.state, ControllerEvent::TransportFailed)?;
        let message = sanitize_failure_message(&message.into());
        self.revoke_credentials();
        self.last_failure = Some(WebRemoteFailure {
            reason: WebRemoteFailureReason::RelayUnavailable,
            message: Some(message),
        });
        self.state = t.to;
        Ok(t)
    }

    /// OAuth/desktop auth state notification (`notifyWebRemoteControlAuthStateChanged`).
    pub fn on_auth_state_changed(
        &mut self,
        signed_in: bool,
    ) -> Result<Transition, ControllerError> {
        if signed_in {
            let t = transition(self.state, ControllerEvent::AuthRestored)?;
            self.state = t.to;
            if t.to == RemoteState::Idle {
                self.last_failure = None;
            }
            return Ok(t);
        }
        let t = transition(self.state, ControllerEvent::AuthLost)?;
        self.revoke_credentials();
        self.last_failure = None;
        self.state = t.to;
        Ok(t)
    }

    /// Stops the session, revokes tokens/pairing codes, closes the transport link and returns to
    /// `idle`. When signed out (`auth-required`) session state is still cleared and credentials
    /// revoked, but the state stays `auth-required` until [`Self::on_auth_state_changed`] reports
    /// signed-in again; `start` remains refused in the meantime.
    pub fn stop(&mut self) -> Result<Transition, ControllerError> {
        let t = transition(self.state, ControllerEvent::Stop)?;
        self.revoke_credentials();
        self.state = t.to;
        self.last_context = None;
        self.last_failure = None;
        self.transport_kind = None;
        Ok(t)
    }

    /// Clears an `error` state back to `idle`.
    pub fn reset(&mut self) -> Result<Transition, ControllerError> {
        let t = transition(self.state, ControllerEvent::Reset)?;
        self.state = t.to;
        self.last_failure = None;
        self.last_context = None;
        Ok(t)
    }

    /// Applies new settings. Credentials are always revoked; active sessions return to `idle`
    /// (an `auth-required` controller stays `auth-required`). Invalid settings are rejected without
    /// mutating state.
    pub fn apply_settings(
        &mut self,
        settings: RemoteSettings,
    ) -> Result<Transition, ControllerError> {
        settings.validate()?;
        let t = transition(self.state, ControllerEvent::SettingsUpdated)?;
        self.revoke_credentials();
        self.pairing = PairingCodeStore::from_limits(&settings.limits)?;
        self.settings = settings;
        self.state = t.to;
        self.transport_kind = None;
        if t.to == RemoteState::Idle {
            self.last_failure = None;
            self.last_context = None;
        }
        Ok(t)
    }

    /// Revokes the session token authority, pairing codes and closes the transport link.
    fn revoke_credentials(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.authority.revoke();
        }
        self.pairing.revoke_all();
        if let Some(link) = self.link.as_mut() {
            link.close();
        }
        self.link = None;
        self.session = None;
    }
}

/// Convenience helper: extracts the pairing code from a `#pair=<code>` connect URL fragment.
///
/// The fragment is split on `&` and only an exact `pair=` parameter is matched, so parameters
/// such as `#xpair=abc` are not misread as the pairing code.
pub fn extract_pairing_code(connect_url: &str) -> Option<&str> {
    let (_, fragment) = connect_url.split_once('#')?;
    for parameter in fragment.split('&') {
        if let Some(code) = parameter.strip_prefix("pair=") {
            return (!code.is_empty()).then_some(code);
        }
    }
    None
}

const MAX_FAILURE_MESSAGE_CHARS: usize = 240;

/// Sanitizes transport failure text before it is stored in status/failure payloads.
fn sanitize_failure_message(raw: &str) -> String {
    let cleaned = strip_control_and_ansi(raw);
    let mut out_words: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in cleaned.split_whitespace() {
        let core = word
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase();
        if redact_next {
            if core == "bearer" || core == "basic" {
                // Keep the auth scheme word; the credential that follows stays redacted.
                out_words.push(word.to_owned());
            } else {
                out_words.push("[redacted]".to_owned());
                redact_next = false;
            }
            continue;
        }
        if core == "bearer" || core == "basic" {
            out_words.push(word.to_owned());
            redact_next = true;
            continue;
        }
        if trailing_sensitive_key(word) {
            // `token: value` / `Authorization: ...` — keep the key and redact the following
            // whitespace-separated value instead of letting it pass through.
            out_words.push(word.to_owned());
            redact_next = true;
            continue;
        }
        out_words.push(sanitize_failure_word(word));
    }
    let mut sanitized = out_words.join(" ");
    if sanitized.chars().count() > MAX_FAILURE_MESSAGE_CHARS {
        sanitized = sanitized.chars().take(MAX_FAILURE_MESSAGE_CHARS).collect();
        sanitized.push_str("...");
    }
    if sanitized.is_empty() {
        "transport failed".to_owned()
    } else {
        sanitized
    }
}

/// True when `word` ends with `:` and the key before it is sensitive (`token:`, `password:`,
/// `Authorization:`, …), so the next whitespace-separated word must be redacted.
fn trailing_sensitive_key(word: &str) -> bool {
    let Some(prefix) = word.strip_suffix(':') else {
        return false;
    };
    let key = prefix
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .to_ascii_lowercase();
    !key.is_empty() && is_sensitive_key(&key)
}

fn strip_control_and_ansi(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if ch.is_control() {
            output.push(' ');
        } else {
            output.push(ch);
        }
    }
    output
}

/// True when `word` contains a URL-shaped `scheme://` authority (any scheme, including
/// `ssh://`, `postgres://` or custom schemes), not just http/ws. URL-shaped words are redacted
/// wholesale so embedded userinfo (`scheme://user:pass@host`) and query tickets cannot leak.
fn contains_url_scheme(word: &str) -> bool {
    word.contains("://")
}

/// True when `word` looks like bare `user:pass@host` userinfo (scheme-less credentials).
fn looks_like_userinfo(word: &str) -> bool {
    match word.split_once('@') {
        Some((before, after)) => !after.is_empty() && before.contains(':'),
        None => false,
    }
}

fn is_sensitive_key(key: &str) -> bool {
    key.contains("token")
        || key.contains("secret")
        || key.contains("password")
        || key.contains("passphrase")
        || key.contains("pair")
        || key.contains("ticket")
        || key.contains("cookie")
        || key.contains("authorization")
        || key == "code"
        || key == "auth"
        || key == "key"
        || key.ends_with("_key")
        || key.ends_with("-key")
        || key == "apikey"
        || key == "api_key"
        || key == "api-key"
}

fn sanitize_failure_word(word: &str) -> String {
    if contains_url_scheme(word) || looks_like_userinfo(word) {
        return "[redacted-url]".to_owned();
    }
    if let Some(index) = word.find(['=', ':']) {
        let key = word[..index]
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .to_ascii_lowercase();
        if is_sensitive_key(&key) {
            return format!("{}[redacted]", &word[..=index]);
        }
    }
    let trimmed = word
        .trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'));
    let is_base64url_len = |len: usize| {
        trimmed.len() == len
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if is_base64url_len(22) || is_base64url_len(43) || looks_like_signed_token(trimmed) {
        return "[redacted]".to_owned();
    }
    word.to_owned()
}

fn looks_like_signed_token(word: &str) -> bool {
    let Some((expiry, signature)) = word.split_once('.') else {
        return false;
    };
    !expiry.is_empty()
        && expiry.len() <= 12
        && expiry.bytes().all(|b| b.is_ascii_digit())
        && !signature.is_empty()
        && signature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Convenience helper: validates a loopback/relay endpoint and returns its WS URL, rejecting query
/// tickets. Used by R1 before accepting a connection.
pub fn validate_transport_websocket(raw_ws_url: &str) -> Result<(), SecurityError> {
    crate::security::validate_ws_upgrade_url(raw_ws_url).map(|_| ())
}

/// Exposes the Relay V2 WS path constant for transport wiring.
pub fn relay_ws_path() -> &'static str {
    WS_PATH
}

impl ControllerEffects {
    /// True when nothing observable happened (used by callers to skip status broadcasts).
    pub fn is_noop(&self) -> bool {
        !self.revoke_credentials && !self.status_changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::frame::{ClientMessage, PairStatus, RelayMeta, ServerMessage};
    use crate::security::RemoteLimits;
    use serde_json::json;

    fn loopback_controller() -> WebRemoteController {
        WebRemoteController::new(RemoteSettings::loopback(LoopbackHost::V4, 4311)).unwrap()
    }

    fn start_loopback(
        controller: &mut WebRemoteController,
        now: u64,
    ) -> (WebRemoteStartResult, String) {
        let mut context = StartContext::new("C:/work/project");
        context.workspace_identity = Some("local:C:/work/project".to_owned());
        context.initial_task_id = Some("task-1".to_owned());
        let result = controller.start(context, now).unwrap();
        let code = extract_pairing_code(&result.connect_url)
            .expect("connect url must embed #pair=code")
            .to_owned();
        (result, code)
    }

    #[test]
    fn idle_status_matches_existing_get_web_remote_control_status_shape() {
        let controller = loopback_controller();
        assert_eq!(controller.state(), RemoteState::Idle);
        assert_eq!(
            serde_json::to_value(controller.status()).unwrap(),
            json!({"status": "idle"})
        );
        let serialized = serde_json::to_string(&controller.status()).unwrap();
        assert_eq!(serialized, r#"{"status":"idle"}"#);
    }

    #[test]
    fn start_loopback_runs_pair_connect_disconnect_stop_flow() {
        let mut controller = loopback_controller();
        let (result, code) = start_loopback(&mut controller, 1_000);
        assert_eq!(result.status, "running");
        assert_eq!(controller.state(), RemoteState::Running);
        assert!(!result.session_id.is_empty());
        assert_eq!(result.window_control_session_id.len(), 22);
        assert_eq!(result.device_token.len(), 43);
        assert_eq!(result.token_kind, "window-pairing");
        assert_eq!(
            result.expires_at,
            1_000 + RemoteLimits::default().session_ttl_secs
        );
        assert_eq!(result.qr_url, result.connect_url);
        assert_eq!(
            result.connect_url,
            format!("http://127.0.0.1:4311/remote#pair={code}")
        );
        assert!(!result.connect_url.contains('?'));
        assert_eq!(result.workspace_path, "C:/work/project");
        assert_eq!(
            result.workspace_identity.as_deref(),
            Some("local:C:/work/project")
        );
        assert_eq!(result.initial_task_id.as_deref(), Some("task-1"));

        let status = controller.status();
        assert_eq!(status.status, "running");
        assert_eq!(
            status.session_id.as_deref(),
            Some(result.session_id.as_str())
        );
        assert_eq!(
            status.window_control_session_id.as_deref(),
            Some(result.window_control_session_id.as_str())
        );
        assert_eq!(
            status.device_token.as_deref(),
            Some(result.device_token.as_str())
        );
        assert_eq!(status.token_kind.as_deref(), Some("window-pairing"));
        assert_eq!(status.mobile_connected, Some(false));
        assert_eq!(status.qr_url.as_deref(), Some(result.qr_url.as_str()));

        let binding = controller.window_binding().unwrap();
        assert_eq!(binding.device_token, result.device_token);
        assert_eq!(
            binding.window_control_session_id,
            result.window_control_session_id
        );

        // Consume the one-time pairing code → fresh session token bound to this window.
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_001)
            .unwrap();
        assert_eq!(
            issued.expires_at,
            1_001 + RemoteLimits::default().session_ttl_secs
        );
        assert_eq!(controller.session_token(), Some(issued.token.as_str()));
        assert!(controller
            .authorize_session_token(&issued.token, &binding, 1_001)
            .is_ok());

        // Replaying the code fails.
        assert_eq!(
            controller
                .consume_pairing_code(&code, &binding, 1_002)
                .unwrap_err(),
            ControllerError::Pairing(PairingError::InvalidCode)
        );

        let t = controller
            .mark_mobile_connected(&result.window_control_session_id, &issued.token, 1_003)
            .unwrap();
        assert_eq!(t.to, RemoteState::Active);
        assert!(controller.mobile_connected());
        assert_eq!(controller.status().mobile_connected, Some(true));

        let t = controller
            .mark_mobile_disconnected(&result.window_control_session_id)
            .unwrap();
        assert_eq!(t.to, RemoteState::Running);
        assert_eq!(controller.status().mobile_connected, Some(false));

        let t = controller.stop().unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        assert!(t.effects.revoke_credentials);
        assert_eq!(
            serde_json::to_value(controller.status()).unwrap(),
            json!({"status": "idle"})
        );
        // Revoked session no longer authorizes anything.
        assert_eq!(
            controller
                .authorize_session_token(&issued.token, &binding, 1_004)
                .unwrap_err(),
            ControllerError::NoActiveSession
        );
        assert_eq!(
            controller
                .mark_mobile_disconnected(&result.window_control_session_id)
                .unwrap_err(),
            ControllerError::NoActiveSession
        );
    }

    #[test]
    fn started_session_id_can_authenticate_on_a_loopback_device_link() {
        let mut controller = loopback_controller();
        let (result, _code) = start_loopback(&mut controller, 500);
        let transport = LoopbackTransport::new(LoopbackHost::V4, 4311).unwrap();
        let mut device = transport.connect_device(&RemoteLimits::default()).unwrap();
        device
            .send(
                &ClientMessage::AuthInit {
                    device_sid: result.session_id.clone(),
                    meta: Some(RelayMeta {
                        name: Some("Desktop".to_owned()),
                        platform: Some("windows".to_owned()),
                        version: Some("4.2.0".to_owned()),
                    }),
                    client_ts: Some(500),
                },
                500,
            )
            .unwrap();
        assert!(matches!(
            device.recv().unwrap(),
            Some(ServerMessage::AuthAck {
                pair_status: PairStatus::Waiting,
                ..
            })
        ));
    }

    #[test]
    fn pairing_and_connection_require_matching_binding_and_valid_token() {
        let mut controller = loopback_controller();
        let (result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();

        let wrong_window = WindowBinding::new("other-window", result.device_token.clone());
        let wrong_device =
            WindowBinding::new(result.window_control_session_id.clone(), "other-token");
        assert_eq!(
            controller
                .consume_pairing_code(&code, &wrong_window, 1_001)
                .unwrap_err(),
            ControllerError::SessionBindingMismatch
        );
        assert_eq!(
            controller
                .consume_pairing_code(&code, &wrong_device, 1_001)
                .unwrap_err(),
            ControllerError::SessionBindingMismatch
        );
        // The code was not consumed by mismatched attempts.
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_001)
            .unwrap();

        // Wrong token / wrong window cannot mark connected.
        assert_eq!(
            controller
                .mark_mobile_connected(&result.window_control_session_id, "bad", 1_002)
                .unwrap_err(),
            ControllerError::Token(TokenError::Malformed)
        );
        let mut tampered = issued.token.clone();
        tampered.replace_range(0..1, if tampered.starts_with('2') { "9" } else { "2" });
        assert_eq!(
            controller
                .mark_mobile_connected(&result.window_control_session_id, &tampered, 1_002)
                .unwrap_err(),
            ControllerError::Token(TokenError::BadSignature)
        );
        assert_eq!(
            controller
                .mark_mobile_connected("other-window", &issued.token, 1_002)
                .unwrap_err(),
            ControllerError::SessionBindingMismatch
        );
        assert_eq!(controller.state(), RemoteState::Running);

        // Binding mismatch for authorize.
        assert_eq!(
            controller
                .authorize_session_token(&issued.token, &wrong_window, 1_002)
                .unwrap_err(),
            ControllerError::SessionBindingMismatch
        );
    }

    #[test]
    fn session_token_expires_and_tampering_is_rejected() {
        let mut settings = RemoteSettings::loopback(LoopbackHost::V4, 4311);
        settings.limits.session_ttl_secs = 60;
        let mut controller = WebRemoteController::new(settings).unwrap();
        let (result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_000)
            .unwrap();
        assert_eq!(issued.expires_at, 1_060);
        assert!(controller
            .authorize_session_token(&issued.token, &binding, 1_059)
            .is_ok());
        assert_eq!(
            controller
                .authorize_session_token(&issued.token, &binding, 1_060)
                .unwrap_err(),
            ControllerError::Token(TokenError::Expired)
        );
        assert_eq!(
            controller
                .mark_mobile_connected(&result.window_control_session_id, &issued.token, 1_060)
                .unwrap_err(),
            ControllerError::Token(TokenError::Expired)
        );

        // Tampered expiry (same signature) is rejected as bad signature.
        let (_, sig) = issued.token.split_once('.').unwrap();
        let extended = format!("9999999999.{sig}");
        assert_eq!(
            controller
                .authorize_session_token(&extended, &binding, 1_001)
                .unwrap_err(),
            ControllerError::Token(TokenError::BadSignature)
        );
    }

    #[test]
    fn pairing_code_expires_and_stop_revokes_pending_codes() {
        let mut controller = loopback_controller();
        let (_result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();
        // 5 minute TTL: valid until 1_300 exclusive.
        assert_eq!(
            controller
                .consume_pairing_code(&code, &binding, 1_300)
                .unwrap_err(),
            ControllerError::Pairing(PairingError::Expired)
        );

        controller.stop().unwrap();
        let (_result2, code2) = start_loopback(&mut controller, 2_000);
        let binding2 = controller.window_binding().unwrap();
        controller.stop().unwrap();
        assert_eq!(
            controller
                .consume_pairing_code(&code2, &binding2, 2_001)
                .unwrap_err(),
            ControllerError::PairingUnavailable
        );
        // Restart after stop: old binding/code cannot be used against the new session.
        let (result3, code3) = start_loopback(&mut controller, 3_000);
        let binding3 = controller.window_binding().unwrap();
        assert_ne!(binding3, binding2);
        assert_eq!(
            controller
                .consume_pairing_code(&code2, &binding3, 3_001)
                .unwrap_err(),
            ControllerError::Pairing(PairingError::InvalidCode)
        );
        assert!(!code3.is_empty());
        assert_ne!(
            result3.window_control_session_id,
            binding2.window_control_session_id
        );
    }

    #[test]
    fn restart_after_stop_issues_fresh_secret_and_ids() {
        let mut controller = loopback_controller();
        let (first, code) = start_loopback(&mut controller, 1_000);
        let first_binding = controller.window_binding().unwrap();
        let old_token = controller
            .consume_pairing_code(&code, &first_binding, 1_001)
            .unwrap()
            .token;
        controller.stop().unwrap();
        let (second, _) = start_loopback(&mut controller, 2_000);
        let new_binding = controller.window_binding().unwrap();
        assert_ne!(first.session_id, second.session_id);
        assert_ne!(first.device_token, second.device_token);
        assert_ne!(
            first.window_control_session_id,
            second.window_control_session_id
        );
        // Old token with old binding: new authority has a different secret and binding.
        assert!(controller
            .authorize_session_token(&old_token, &first_binding, 2_001)
            .is_err());
        assert!(controller
            .authorize_session_token(&old_token, &new_binding, 2_001)
            .is_err());
    }

    #[test]
    fn transport_failure_enters_error_and_revokes_credentials() {
        let mut controller = loopback_controller();
        let (result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_001)
            .unwrap();
        controller
            .mark_mobile_connected(&result.window_control_session_id, &issued.token, 1_002)
            .unwrap();
        assert_eq!(controller.state(), RemoteState::Active);

        let t = controller.on_transport_failed("relay closed").unwrap();
        assert_eq!(t.to, RemoteState::Error);
        assert!(t.effects.revoke_credentials);
        assert_eq!(controller.state(), RemoteState::Error);
        assert!(!controller.mobile_connected());
        let status = controller.status();
        assert_eq!(status.status, "error");
        assert_eq!(status.error.as_deref(), Some("relay closed"));
        assert_eq!(
            status.failure,
            Some(WebRemoteFailure {
                reason: WebRemoteFailureReason::RelayUnavailable,
                message: Some("relay closed".to_owned())
            })
        );
        assert_eq!(status.workspace_path.as_deref(), Some("C:/work/project"));
        assert!(status.session_id.is_none());
        assert!(status.device_token.is_none());
        assert_eq!(
            controller
                .authorize_session_token(&issued.token, &binding, 1_003)
                .unwrap_err(),
            ControllerError::NoActiveSession
        );

        // Reset → idle, then retry start from idle works.
        let t = controller.reset().unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        assert_eq!(
            serde_json::to_value(controller.status()).unwrap(),
            json!({"status": "idle"})
        );

        // Failure then direct retry from error is also allowed.
        let (_r1, _c1) = start_loopback(&mut controller, 2_000);
        controller.on_transport_failed("boom").unwrap();
        assert_eq!(controller.state(), RemoteState::Error);
        let (r2, _c2) = start_loopback(&mut controller, 3_000);
        assert_eq!(r2.status, "running");
        assert_eq!(controller.state(), RemoteState::Running);
    }

    #[test]
    fn relay_v2_start_waits_in_connecting_without_faking_success() {
        let mut controller =
            WebRemoteController::new(RemoteSettings::relay_v2("https://relay.example.com"))
                .unwrap();
        let result = controller
            .start(StartContext::new("C:/work/project"), 1_000)
            .unwrap();
        assert_eq!(result.status, "connecting");
        assert_eq!(controller.state(), RemoteState::Connecting);
        assert_eq!(controller.status().status, "connecting");
        assert!(result
            .connect_url
            .starts_with("https://relay.example.com/remote#pair="));
        assert!(!result.connect_url.contains('?'));
        let token = controller.session_token().unwrap().to_owned();
        assert_eq!(
            controller
                .mark_mobile_connected(&result.window_control_session_id, &token, 1_001)
                .unwrap_err(),
            ControllerError::Transition(TransitionError::InvalidTransition {
                from: RemoteState::Connecting,
                event: ControllerEvent::MobileConnected
            })
        );
        let t = controller.on_transport_ready().unwrap();
        assert_eq!(t.to, RemoteState::Running);

        let policy = controller.origin_policy().unwrap();
        assert!(policy.validate(Some("https://relay.example.com")).is_ok());
        assert!(policy.validate(Some("https://evil.example")).is_err());
        let ws_url = format!("wss://relay.example.com{}", relay_ws_path());
        assert_eq!(ws_url, "wss://relay.example.com/api/v1/remote/ws2");
        validate_transport_websocket(&ws_url).unwrap();
        assert!(
            validate_transport_websocket("wss://relay.example.com/api/v1/remote/ws2?ticket=x")
                .is_err()
        );
    }

    #[test]
    fn loopback_ipv6_start_and_origin_policy() {
        let mut controller =
            WebRemoteController::new(RemoteSettings::loopback(LoopbackHost::V6, 4322)).unwrap();
        let (result, _code) = start_loopback(&mut controller, 100);
        assert!(result
            .connect_url
            .starts_with("http://[::1]:4322/remote#pair="));
        let policy = controller.origin_policy().unwrap();
        assert!(policy.validate(Some("http://[::1]:4322")).is_ok());
        // The loopback policy is narrowed to the bound address family.
        assert!(policy.validate(Some("http://127.0.0.1:4322")).is_err());
        assert!(policy.validate(Some("http://[::1]:9999")).is_err());
        assert!(policy.validate(None).is_err());

        let mut v4_controller = loopback_controller();
        start_loopback(&mut v4_controller, 100);
        let v4_policy = v4_controller.origin_policy().unwrap();
        assert!(v4_policy.validate(Some("http://127.0.0.1:4311")).is_ok());
        assert!(v4_policy.validate(Some("http://[::1]:4311")).is_err());
    }

    #[test]
    fn auth_state_changes_drive_auth_required_and_revocation() {
        let mut controller = loopback_controller();
        let (_result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_001)
            .unwrap();

        let t = controller.on_auth_state_changed(false).unwrap();
        assert_eq!(t.to, RemoteState::AuthRequired);
        assert!(t.effects.revoke_credentials);
        assert_eq!(controller.state(), RemoteState::AuthRequired);
        assert_eq!(
            serde_json::to_value(controller.status()).unwrap(),
            json!({"status": "auth-required"})
        );
        assert_eq!(
            controller
                .authorize_session_token(&issued.token, &binding, 1_002)
                .unwrap_err(),
            ControllerError::NoActiveSession
        );
        // Starting while signed out is refused without touching state.
        assert_eq!(
            controller
                .start(StartContext::new("C:/work"), 1_003)
                .unwrap_err(),
            ControllerError::AuthRequired
        );
        assert_eq!(controller.state(), RemoteState::AuthRequired);

        // Signed-in notification restores idle; a fresh start works.
        let t = controller.on_auth_state_changed(true).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        let t = controller.on_auth_state_changed(true).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        assert!(!t.effects.status_changed);
        let (r2, _) = start_loopback(&mut controller, 2_000);
        assert_eq!(r2.status, "running");
        assert!(controller.on_auth_state_changed(true).unwrap().to == RemoteState::Running);
    }

    #[test]
    fn apply_settings_revokes_active_session_and_rejects_invalid_settings() {
        let mut controller = loopback_controller();
        let (result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_001)
            .unwrap();
        controller
            .mark_mobile_connected(&result.window_control_session_id, &issued.token, 1_002)
            .unwrap();

        // Invalid settings leave state/session untouched.
        let mut bad = RemoteSettings::loopback(LoopbackHost::V4, 4311);
        bad.limits.max_connections = 0;
        assert_eq!(
            controller.apply_settings(bad).unwrap_err(),
            ControllerError::Security(SecurityError::InvalidLimits)
        );
        assert_eq!(controller.state(), RemoteState::Active);
        assert!(controller
            .authorize_session_token(&issued.token, &binding, 1_003)
            .is_ok());

        // Valid settings change revokes and returns to idle.
        let mut updated = RemoteSettings::loopback(LoopbackHost::V4, 4400);
        updated.limits.max_pairing_codes = 5;
        let t = controller.apply_settings(updated).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        assert!(t.effects.revoke_credentials);
        assert_eq!(controller.state(), RemoteState::Idle);
        assert_eq!(controller.settings().limits.max_pairing_codes, 5);
        assert_eq!(
            controller
                .authorize_session_token(&issued.token, &binding, 1_003)
                .unwrap_err(),
            ControllerError::NoActiveSession
        );
        let (r2, _) = start_loopback(&mut controller, 2_000);
        assert!(r2
            .connect_url
            .starts_with("http://127.0.0.1:4400/remote#pair="));

        // Auth-required survives settings updates.
        controller.on_auth_state_changed(false).unwrap();
        let t = controller
            .apply_settings(RemoteSettings::loopback(LoopbackHost::V4, 4500))
            .unwrap();
        assert_eq!(t.to, RemoteState::AuthRequired);
        assert_eq!(controller.state(), RemoteState::AuthRequired);
    }

    #[test]
    fn invalid_settings_and_contexts_are_rejected_at_construction_and_start() {
        assert!(matches!(
            WebRemoteController::new(RemoteSettings::loopback(LoopbackHost::V4, 0)),
            Err(ControllerError::Security(SecurityError::InvalidPort))
        ));
        assert!(matches!(
            WebRemoteController::new(RemoteSettings::relay_v2("http://relay.example.com")),
            Err(ControllerError::Security(SecurityError::InsecureScheme))
        ));
        assert!(matches!(
            WebRemoteController::new(RemoteSettings::relay_v2(
                "https://relay.example.com?ticket=abc"
            )),
            Err(ControllerError::Security(
                SecurityError::QueryOrFragmentNotAllowed
            ))
        ));
        let limits = RemoteLimits {
            max_frame_bytes: 0,
            ..RemoteLimits::default()
        };
        let bad_settings = RemoteSettings {
            transport: TransportSettings::Loopback {
                host: LoopbackHost::V4,
                port: 4311,
            },
            limits,
        };
        assert!(matches!(
            WebRemoteController::new(bad_settings),
            Err(ControllerError::Security(SecurityError::InvalidLimits))
        ));

        let mut controller = loopback_controller();
        assert_eq!(
            controller.start(StartContext::new("   "), 1).unwrap_err(),
            ControllerError::InvalidContext("workspacePath must not be empty".to_owned())
        );
        assert_eq!(controller.state(), RemoteState::Idle);
    }

    #[test]
    fn cannot_start_twice_while_running() {
        let mut controller = loopback_controller();
        let _ = start_loopback(&mut controller, 1_000);
        assert!(matches!(
            controller.start(StartContext::new("C:/other"), 1_001),
            Err(ControllerError::Transition(
                TransitionError::InvalidTransition {
                    from: RemoteState::Running,
                    event: ControllerEvent::Start
                }
            ))
        ));
        assert_eq!(controller.state(), RemoteState::Running);
    }

    #[test]
    fn pairing_code_extraction_and_fragment_only_contract() {
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote#pair=ABC_-1"),
            Some("ABC_-1")
        );
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote#x=1&pair=ABC"),
            Some("ABC")
        );
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote#pair=ABC&x=1"),
            Some("ABC")
        );
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote#xpair=ABC"),
            None
        );
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote#xpair=ABC&pair=XYZ"),
            Some("XYZ")
        );
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote#pair=ABC&pair=XYZ"),
            Some("ABC")
        );
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote?pair=ABC"),
            None
        );
        assert_eq!(
            extract_pairing_code("http://127.0.0.1:1/remote#pair="),
            None
        );
        assert_eq!(extract_pairing_code("http://127.0.0.1:1/remote"), None);
    }

    #[test]
    fn stop_while_auth_required_keeps_start_refused() {
        let mut controller = loopback_controller();
        let (_result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_001)
            .unwrap();

        controller.on_auth_state_changed(false).unwrap();
        assert_eq!(controller.state(), RemoteState::AuthRequired);

        let t = controller.stop().unwrap();
        assert_eq!(t.to, RemoteState::AuthRequired);
        assert!(t.effects.revoke_credentials);
        assert_eq!(controller.state(), RemoteState::AuthRequired);
        assert_eq!(
            serde_json::to_value(controller.status()).unwrap(),
            json!({"status": "auth-required"})
        );
        // Revocation side effects still ran.
        assert!(controller.session_token().is_none());
        assert_eq!(
            controller
                .authorize_session_token(&issued.token, &binding, 1_002)
                .unwrap_err(),
            ControllerError::NoActiveSession
        );
        // Start stays refused after stop while signed out.
        assert_eq!(
            controller
                .start(StartContext::new("C:/work"), 1_003)
                .unwrap_err(),
            ControllerError::AuthRequired
        );
        assert_eq!(controller.state(), RemoteState::AuthRequired);
        // Another stop is idempotent and still keeps auth-required.
        assert_eq!(controller.stop().unwrap().to, RemoteState::AuthRequired);

        // Only an auth-restored notification returns to idle and allows start.
        let t = controller.on_auth_state_changed(true).unwrap();
        assert_eq!(t.to, RemoteState::Idle);
        let (result, _) = start_loopback(&mut controller, 2_000);
        assert_eq!(result.status, "running");
        assert_eq!(controller.state(), RemoteState::Running);
    }

    #[test]
    fn unpaired_session_rejects_token_authorization_and_connection() {
        let mut controller = loopback_controller();
        let (result, code) = start_loopback(&mut controller, 1_000);
        let binding = controller.window_binding().unwrap();
        let pre_pairing_token = controller.session_token().unwrap().to_owned();
        assert!(!pre_pairing_token.is_empty());

        // Before consuming the pairing code, the pre-issued token authorizes nothing.
        assert_eq!(
            controller
                .authorize_session_token(&pre_pairing_token, &binding, 1_001)
                .unwrap_err(),
            ControllerError::PairingUnavailable
        );
        assert_eq!(
            controller
                .mark_mobile_connected(&result.window_control_session_id, &pre_pairing_token, 1_001)
                .unwrap_err(),
            ControllerError::PairingUnavailable
        );
        assert_eq!(controller.state(), RemoteState::Running);
        assert!(!controller.mobile_connected());

        // After pairing, the fresh token works for authorize and connect.
        let issued = controller
            .consume_pairing_code(&code, &binding, 1_002)
            .unwrap();
        assert_ne!(issued.token, pre_pairing_token);
        assert!(controller
            .authorize_session_token(&issued.token, &binding, 1_003)
            .is_ok());
        let t = controller
            .mark_mobile_connected(&result.window_control_session_id, &issued.token, 1_004)
            .unwrap();
        assert_eq!(t.to, RemoteState::Active);
    }

    #[test]
    fn transport_failure_message_is_sanitized() {
        let mut controller = loopback_controller();
        let _ = start_loopback(&mut controller, 1_000);
        controller
            .on_transport_failed("Bearer abc https://host?ticket=x")
            .unwrap();
        let status = controller.status();
        let error = status.error.as_deref().unwrap();
        for secret in ["abc", "host", "ticket", "x"] {
            assert!(!error.contains(secret), "error leaked {secret}: {error}");
        }
        assert!(error.contains("[redacted]"));
        assert!(error.contains("[redacted-url]"));
        assert_eq!(
            status.failure.as_ref().unwrap().message.as_deref(),
            Some(error)
        );

        // Key/value secrets and token/pairing-code shapes are redacted too.
        let mut controller = loopback_controller();
        let (result, code) = start_loopback(&mut controller, 1_000);
        let paired = format!(
            "token={} password=secret123 pair={} {}{} {}",
            result.device_token,
            code,
            "A".repeat(10),
            "B".repeat(12),
            "relay closed\n\u{1b}[31mred"
        );
        controller.on_transport_failed(paired).unwrap();
        let error = controller.status().error.unwrap();
        assert!(!error.contains(&result.device_token));
        assert!(!error.contains(&code));
        assert!(!error.contains("secret123"));
        assert!(!error.contains(&format!("{}{}", "A".repeat(10), "B".repeat(12))));
        assert!(!error.contains('\u{1b}'));
        assert!(!error.contains('\n'));
        assert!(error.contains("relay closed"));
        assert!(error.contains("token=[redacted]"));
        assert!(error.contains("password=[redacted]"));
    }

    #[test]
    fn debug_outputs_redact_tokens_and_pairing_codes() {
        let mut controller = loopback_controller();
        let (result, code) = start_loopback(&mut controller, 1_000);
        let start_debug = format!("{result:?}");
        assert!(start_debug.contains("running"));
        assert!(start_debug.contains(&result.session_id));
        assert!(!start_debug.contains(&result.device_token));
        assert!(!start_debug.contains(&code));
        assert!(!start_debug.contains(&result.connect_url));
        assert!(start_debug.contains("[redacted]"));

        let binding = controller.window_binding().unwrap();
        let binding_debug = format!("{binding:?}");
        assert!(!binding_debug.contains(&result.device_token));
        assert!(binding_debug.contains("[redacted]"));

        let status_debug = format!("{:?}", controller.status());
        assert!(!status_debug.contains(&result.device_token));
        assert!(!status_debug.contains(&code));

        let issued = controller
            .consume_pairing_code(&code, &binding, 1_001)
            .unwrap();
        let issued_debug = format!("{issued:?}");
        assert!(!issued_debug.contains(&issued.token));
        assert!(issued_debug.contains("[redacted]"));
    }

    #[test]
    fn start_payload_serializes_with_camel_case_contract_fields() {
        let mut controller = loopback_controller();
        let (result, _) = start_loopback(&mut controller, 1_000);
        let value = serde_json::to_value(&result).unwrap();
        for key in [
            "status",
            "sessionId",
            "windowControlSessionId",
            "deviceToken",
            "tokenKind",
            "expiresAt",
            "qrUrl",
            "connectUrl",
            "workspacePath",
            "workspaceIdentity",
            "initialTaskId",
        ] {
            assert!(value.get(key).is_some(), "missing {key} in {value}");
        }
        assert!(value.get("remoteSessionId").is_none());
        assert_eq!(value["tokenKind"], "window-pairing");
        let status_value = serde_json::to_value(controller.status()).unwrap();
        assert_eq!(status_value["status"], "running");
        assert_eq!(status_value["mobileConnected"], false);
    }

    #[test]
    fn failure_message_sanitizes_space_separated_keys_and_generic_urls() {
        let cases = [
            ("token: abc123", "abc123"),
            ("password: hunter2", "hunter2"),
            ("Authorization: Bearer xyz", "xyz"),
            ("ssh://user:pass@host", "pass"),
            ("postgres://user:pass@db", "pass"),
            ("user:pass@host", "pass"),
            ("connect failed token=abc", "abc"),
        ];
        for (raw, secret) in cases {
            let sanitized = sanitize_failure_message(raw);
            assert!(
                !sanitized.contains(secret),
                "{raw:?} leaked {secret}: {sanitized}"
            );
            assert!(
                sanitized.contains("[redacted"),
                "{raw:?} was not redacted: {sanitized}"
            );
        }
        assert_eq!(
            sanitize_failure_message("token: abc123"),
            "token: [redacted]"
        );
        assert_eq!(
            sanitize_failure_message("password: hunter2"),
            "password: [redacted]"
        );
        assert_eq!(
            sanitize_failure_message("Authorization: Bearer xyz"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(
            sanitize_failure_message("ssh://user:pass@host"),
            "[redacted-url]"
        );
        assert_eq!(
            sanitize_failure_message("postgres://user:pass@db"),
            "[redacted-url]"
        );
        assert_eq!(
            sanitize_failure_message("connect failed token=abc"),
            "connect failed token=[redacted]"
        );
        // Ordinary failure text is preserved.
        assert_eq!(sanitize_failure_message("relay closed"), "relay closed");
    }

    #[test]
    fn start_failure_records_sanitized_message_and_error_display() {
        let mut controller = loopback_controller();
        let err = ControllerError::Transport(TransportError::ProtocolViolation(
            "connect failed token: secret-value ssh://user:pass@host".to_owned(),
        ));
        let display = err.to_string();
        assert!(
            !display.contains("secret-value"),
            "display leaked: {display}"
        );
        assert!(!display.contains("pass@host"), "display leaked: {display}");
        assert!(display.contains("[redacted]"));
        assert!(display.contains("[redacted-url]"));

        let returned = controller.record_start_failure(err.clone()).unwrap_err();
        assert_eq!(returned, err);
        assert_eq!(controller.state(), RemoteState::Error);
        let status = controller.status();
        let error = status.error.as_deref().expect("status error");
        assert!(!error.contains("secret-value"));
        assert!(!error.contains("pass@host"));
        assert!(error.contains("[redacted]"));
        assert_eq!(
            status.failure.as_ref().unwrap().reason,
            WebRemoteFailureReason::RelayUnavailable
        );
        assert_eq!(
            status.failure.as_ref().unwrap().message.as_deref(),
            Some(error)
        );
        assert!(controller.session_token().is_none());

        // Display of every variant is sanitized (including arbitrary context messages).
        let context_err = ControllerError::InvalidContext("token: leaked-value".to_owned());
        let context_display = context_err.to_string();
        assert!(!context_display.contains("leaked-value"));
        assert!(context_display.contains("[redacted]"));
        assert_eq!(
            ControllerError::AuthRequired.to_string(),
            "remote auth is required"
        );
    }
}
