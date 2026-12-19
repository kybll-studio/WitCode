//! Injectable transport abstraction for remote session establishment.
//!
//! Mirrors `witcode_remote::SourceServerTransport`: the manager never talks to a
//! remote host directly. `SourceServerTransportAdapter` implements this trait
//! on top of `witcode_remote::SourceServerTransport` (SSH/WSL/Docker) plus an
//! injectable server endpoint transport; tests use the in-memory doubles in
//! [`crate::memory`].

use std::fmt;
use std::sync::Arc;

use witcode_remote::normalize::sanitize_remote_connection_log;
use witcode_remote::{BoxFuture, ServiceError, ServiceResult, TransportContext};

use crate::cancellation::CancellationToken;
use crate::types::{
    ConnectRemoteContext, RemoteTarget, ResolvedWslTarget, ServerCapabilities, TransientSecrets,
};

/// Sanitizes transport/provider error text for logs and user-visible errors.
///
/// Known exact secrets are redacted first through
/// `sanitize_remote_connection_log`; any remaining long random-looking token
/// (at least 16 characters spanning more than one character class) is then
/// redacted conservatively. Cleanup paths that no longer have the original
/// request secrets (for example shutdown or discarded reconnect transports)
/// therefore cannot leak bare credentials verbatim.
pub(crate) fn sanitize_error_message(message: &str, secrets: &[String]) -> String {
    let sanitized = sanitize_remote_connection_log(message, secrets);
    redact_random_tokens(&sanitized)
}

fn is_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '/' | '=' | '~' | '.')
}

fn looks_like_random_token(token: &str) -> bool {
    if token.chars().count() < 16 {
        return false;
    }
    let has_lower = token.chars().any(|ch| ch.is_ascii_lowercase());
    let has_upper = token.chars().any(|ch| ch.is_ascii_uppercase());
    let has_digit = token.chars().any(|ch| ch.is_ascii_digit());
    let has_symbol = token.chars().any(|ch| !ch.is_ascii_alphanumeric());
    let classes = [has_lower, has_upper, has_digit, has_symbol]
        .into_iter()
        .filter(|present| *present)
        .count();
    classes >= 2
}

fn push_sanitized_token(result: &mut String, token: &mut String) {
    if token.is_empty() {
        return;
    }
    if looks_like_random_token(token) {
        result.push_str("[redacted]");
    } else {
        result.push_str(token);
    }
    token.clear();
}

fn redact_random_tokens(message: &str) -> String {
    let mut result = String::with_capacity(message.len());
    let mut token = String::new();
    for ch in message.chars() {
        if is_token_char(ch) {
            token.push(ch);
        } else {
            push_sanitized_token(&mut result, &mut token);
            result.push(ch);
        }
    }
    push_sanitized_token(&mut result, &mut token);
    result
}

/// Transport connection shape behind a logical session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportBackend {
    /// Connection established through `witcode_remote::SourceServerTransport`
    /// (SSH/WSL/Docker).
    SourceServer,
    /// Connection to an already-running Source Server endpoint.
    ServerEndpoint,
}

/// Established transport connection returned to the session manager.
#[derive(Debug, Clone, PartialEq)]
pub struct TransportConnection {
    pub transport_handle: String,
    pub backend: TransportBackend,
    pub source_server_id: Option<String>,
    pub profile_id: Option<String>,
    pub resolved_wsl_target: Option<ResolvedWslTarget>,
    pub server_version: Option<String>,
    pub capabilities: ServerCapabilities,
}

/// Request handed to [`RemoteSessionTransport::connect`].
#[derive(Debug, Clone)]
pub struct RemoteTransportConnectRequest {
    pub request_id: String,
    pub target: RemoteTarget,
    /// Transient secrets for this attempt only; never persisted or logged.
    pub secrets: TransientSecrets,
    pub context: ConnectRemoteContext,
    pub window_id: String,
    pub cancellation: CancellationToken,
}

/// Transport failure plus optional connection-line hints returned to the
/// renderer (`profileId`, `resolvedWslTarget`).
#[derive(Debug, Clone)]
pub struct RemoteTransportError {
    pub error: Box<ServiceError>,
    pub profile_id: Option<String>,
    pub resolved_wsl_target: Option<ResolvedWslTarget>,
}

impl RemoteTransportError {
    pub fn new(error: ServiceError) -> Self {
        Self {
            error: Box::new(error),
            profile_id: None,
            resolved_wsl_target: None,
        }
    }

    pub fn with_hints(
        error: ServiceError,
        profile_id: Option<String>,
        resolved_wsl_target: Option<ResolvedWslTarget>,
    ) -> Self {
        Self {
            error: Box::new(error),
            profile_id,
            resolved_wsl_target,
        }
    }
}

impl From<ServiceError> for RemoteTransportError {
    fn from(error: ServiceError) -> Self {
        Self::new(error)
    }
}

/// Handle returned by a transport when a source-settings-only attachment is
/// opened. The attachment is scoped to configuration services only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSettingsAttachmentHandle {
    pub attachment_id: String,
}

/// Injectable transport backing `RemoteSessionManager`.
pub trait RemoteSessionTransport: Send + Sync {
    fn connect<'a>(
        &'a self,
        request: &'a RemoteTransportConnectRequest,
        context: TransportContext,
    ) -> BoxFuture<'a, Result<TransportConnection, RemoteTransportError>>;

    fn close<'a>(&'a self, connection: &'a TransportConnection)
        -> BoxFuture<'a, ServiceResult<()>>;

    /// Opens a workspace-less settings attachment on a connected Source Server.
    /// Returning `None` means the transport cannot provide one; the manager
    /// surfaces an explicit error and never fabricates an attachment id.
    fn request_settings_attachment<'a>(
        &'a self,
        connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<Option<SourceSettingsAttachmentHandle>>> {
        let _ = connection;
        Box::pin(async { Ok(None) })
    }

    fn release_settings_attachment<'a>(
        &'a self,
        handle: &'a SourceSettingsAttachmentHandle,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        let _ = handle;
        Box::pin(async { Ok(()) })
    }
}

/// Request to connect to an already-running WitCode server endpoint.
#[derive(Clone)]
pub struct ServerEndpointConnectRequest {
    pub url: String,
    pub token: Option<String>,
    pub name: Option<String>,
    pub server_id: Option<String>,
    pub workspace_path: Option<String>,
}

impl fmt::Debug for ServerEndpointConnectRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerEndpointConnectRequest")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .field("name", &self.name)
            .field("server_id", &self.server_id)
            .field("workspace_path", &self.workspace_path)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerEndpointConnection {
    pub handle: String,
    pub server_id: String,
    pub version: Option<String>,
    pub capabilities: ServerCapabilities,
}

/// Transport for `RemoteTarget::Server` (HTTP(S)/WS(S) endpoint).
pub trait ServerEndpointTransport: Send + Sync {
    fn connect<'a>(
        &'a self,
        request: &'a ServerEndpointConnectRequest,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ServerEndpointConnection>>;

    fn close<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, ServiceResult<()>>;
}

/// Host-level provider for workspace-less source-settings attachments.
pub trait SettingsAttachmentTransport: Send + Sync {
    fn open<'a>(
        &'a self,
        source_server_id: &'a str,
        connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<Option<SourceSettingsAttachmentHandle>>>;

    fn release<'a>(
        &'a self,
        handle: &'a SourceSettingsAttachmentHandle,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        let _ = handle;
        Box::pin(async { Ok(()) })
    }
}

pub type TransportFactory = Arc<dyn RemoteSessionTransport>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_endpoint_connect_request_debug_redacts_token() {
        let request = ServerEndpointConnectRequest {
            url: "https://device.example".to_owned(),
            token: Some("endpoint-secret-token".to_owned()),
            name: Some("devbox".to_owned()),
            server_id: Some("srv-1".to_owned()),
            workspace_path: Some("/work".to_owned()),
        };
        let debug = format!("{request:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("endpoint-secret-token"));
        assert!(debug.contains("https://device.example"));

        let without_token = ServerEndpointConnectRequest {
            token: None,
            ..request
        };
        let debug_without = format!("{without_token:?}");
        assert!(!debug_without.contains("redacted"));
    }

    #[test]
    fn sanitize_error_message_redacts_known_and_random_tokens() {
        let sanitized = sanitize_error_message(
            "close failed token=short-secret raw-secret-9f8e7d6c5b4a",
            &["short-secret".to_owned()],
        );
        assert!(!sanitized.contains("short-secret"));
        assert!(!sanitized.contains("raw-secret-9f8e7d6c5b4a"));
        assert!(sanitized.contains("close failed"));
        assert!(sanitized.contains("[redacted]"));
    }
}
