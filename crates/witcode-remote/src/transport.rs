//! Injectable transport backend used for real Source Server connections.
//!
//! The management service never talks to a remote host directly: probing,
//! daemon startup, handshake, remote command execution and file transfer go
//! through [`SourceServerTransport`]. Production uses the system CLI transport
//! (see `transport_cli`); tests inject [`crate::transport_memory::MemorySourceServerTransport`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value as Json};

use crate::error::{ServiceError, ServiceResult};
use crate::model::{ProfileTarget, ServerInfo};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A connection profile target plus the transient secrets resolved for one
/// connection attempt. Secrets are never persisted or logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub target: ProfileTarget,
    pub password: Option<String>,
    pub private_key_passphrase: Option<String>,
}

impl ResolvedTarget {
    pub fn new(target: ProfileTarget) -> Self {
        Self {
            target,
            password: None,
            private_key_passphrase: None,
        }
    }

    pub fn kind(&self) -> &'static str {
        self.target.kind()
    }

    pub fn secret_values(&self) -> Vec<String> {
        let mut values = Vec::new();
        if let Some(password) = &self.password {
            if !password.is_empty() {
                values.push(password.clone());
            }
        }
        if let Some(passphrase) = &self.private_key_passphrase {
            if !passphrase.is_empty() {
                values.push(passphrase.clone());
            }
        }
        if let ProfileTarget::Ssh(ssh) = &self.target {
            if let Some(path) = &ssh.private_key_path {
                if !path.is_empty() {
                    values.push(path.clone());
                }
            }
        }
        values
    }
}

#[derive(Debug, Clone)]
pub struct TransportLogEvent {
    pub phase: String,
    pub message: String,
    pub progress: Option<f64>,
    pub level: Option<String>,
}

pub type TransportLogSink = Arc<dyn Fn(TransportLogEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub struct TransportContext {
    pub signal: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub on_log: Option<TransportLogSink>,
}

impl TransportContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_log_sink(sink: TransportLogSink) -> Self {
        Self {
            signal: None,
            on_log: Some(sink),
        }
    }

    pub fn log(
        &self,
        phase: &str,
        message: impl Into<String>,
        level: Option<&str>,
        progress: Option<f64>,
    ) {
        if let Some(sink) = &self.on_log {
            sink(TransportLogEvent {
                phase: phase.to_owned(),
                message: message.into(),
                progress,
                level: level.map(ToOwned::to_owned),
            });
        }
    }

    pub fn is_aborted(&self) -> bool {
        self.signal
            .as_ref()
            .is_some_and(|signal| signal.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub fn throw_if_aborted(&self) -> ServiceResult<()> {
        if self.is_aborted() {
            let mut error = ServiceError::new("Source Server transport operation was canceled")
                .with_code(crate::codes::REMOTE_CONNECTION_CANCELED)
                .with_retryable(true);
            error.name = "AbortError".to_owned();
            Err(error)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DaemonStatus {
    pub state: Option<String>,
    pub port: Option<i64>,
    pub extra: Map<String, Json>,
}

impl DaemonStatus {
    pub fn from_json(value: &Json) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            state: obj
                .get("state")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
            port: obj.get("port").and_then(crate::wire::json_integer),
            extra: obj.clone(),
        })
    }

    pub fn is_ready(&self) -> bool {
        self.state.as_deref() == Some("ready") && self.port.unwrap_or(0) > 0
    }

    pub fn to_json(&self) -> Json {
        Json::Object(self.extra.clone())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeResult {
    pub platform: String,
    pub arch: String,
    pub installed: bool,
    pub install_path: Option<String>,
    pub installed_version: Option<String>,
    pub installed_archive_sha256: Option<String>,
    pub downgraded_from: Option<String>,
    pub daemon_status: Option<DaemonStatus>,
}

impl ProbeResult {
    pub fn installed_compatible(version: &str, min_compatible_version: &str) -> bool {
        crate::compat::compare_compatibility_versions(version, min_compatible_version)
            .map(|ordering| ordering != std::cmp::Ordering::Less)
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressInfo {
    pub port: u16,
    pub ingress_token: String,
    pub reused_probe_status: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub local_archive_path: Option<String>,
    pub target: String,
    pub version: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstallOrUpdateOptions {
    pub force: bool,
    pub allow_downgrade: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ExecResult {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Trait implemented by the real system CLI transport and by test doubles.
pub trait SourceServerTransport: Send + Sync {
    fn probe<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ProbeResult>>;

    fn install_or_update<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        release: &'a ReleaseAsset,
        options: InstallOrUpdateOptions,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<()>>;

    fn ensure_daemon<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        observed_status: Option<DaemonStatus>,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<IngressInfo>>;

    fn handshake<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        ingress: &'a IngressInfo,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ServerInfo>>;

    fn exec<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        argv: Vec<String>,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ExecResult>>;

    fn read_file<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        path: &'a str,
    ) -> BoxFuture<'a, ServiceResult<Vec<u8>>>;

    fn upload<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        local_path: &'a str,
        remote_path: &'a str,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<()>>;

    /// Prepares the per-device conversation workspace on the remote host and
    /// returns its absolute path. Transports that cannot prepare a directory
    /// leave the default implementation, which fails explicitly.
    fn prepare_conversation_workspace<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<String>> {
        Box::pin(async move {
            let _ = (target, context);
            Err(ServiceError::new(
                "Source Server conversation workspace preparation is unavailable",
            ))
        })
    }
}

pub fn quote_shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn read_last_json_line(value: &str) -> ServiceResult<Map<String, Json>> {
    let lines: Vec<&str> = value.split(['\n', '\r']).collect();
    for line in lines.into_iter().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(Json::Object(map)) = serde_json::from_str::<Json>(trimmed) {
            return Ok(map);
        }
    }
    Err(ServiceError::new("Remote command returned no JSON result"))
}

pub fn read_structured_command_error(stdout: &str) -> Option<String> {
    let response = read_last_json_line(stdout).ok()?;
    response
        .get("error")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

pub fn read_structured_command_code(stdout: &str) -> Option<String> {
    let response = read_last_json_line(stdout).ok()?;
    let code = response.get("code").and_then(Json::as_str)?;
    if crate::codes::is_public_witcode_error_code(code) {
        Some(code.to_owned())
    } else {
        None
    }
}

pub fn structured_command_error(result: &ExecResult, fallback_message: &str) -> ServiceError {
    if let Ok(response) = read_last_json_line(&result.stdout) {
        if let Some(code) = response.get("code").and_then(Json::as_str) {
            if crate::codes::is_public_witcode_error_code(code) {
                let message = response
                    .get("error")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(fallback_message)
                    .to_owned();
                let mut error = ServiceError::new(message).with_code(code);
                if let Some(retryable) = response.get("retryable").and_then(Json::as_bool) {
                    error = error.with_retryable(retryable);
                }
                return error;
            }
        }
    }
    let message = read_structured_command_error(&result.stdout)
        .or_else(|| {
            let stderr = result.stderr.trim();
            if stderr.is_empty() {
                None
            } else {
                Some(stderr.to_owned())
            }
        })
        .unwrap_or_else(|| fallback_message.to_owned());
    ServiceError::new(message)
}

/// Reads the final JSON object of a `--json` command, mapping non-zero exits.
pub fn read_server_command_result(
    result: &ExecResult,
    fallback_message: &str,
) -> ServiceResult<Map<String, Json>> {
    if result.exit_code != 0 {
        return Err(structured_command_error(result, fallback_message));
    }
    read_last_json_line(&result.stdout)
}

/// Upstream `readUniqueVersion`.
pub fn read_unique_version(value: &str) -> Option<String> {
    use std::sync::OnceLock;
    static EXACT_RE: OnceLock<regex::Regex> = OnceLock::new();
    static LABELLED_RE: OnceLock<regex::Regex> = OnceLock::new();
    let exact_re = EXACT_RE.get_or_init(|| {
        regex::Regex::new(r"^v?(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)$").expect("version regex")
    });
    let labelled_re = LABELLED_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:zcode|source[ -]server)\b[^\n]*?\bversion\s*[:=]?\s*v?(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)\b",
        )
        .expect("labelled version regex")
    });
    let trimmed = value.trim();
    if let Some(captures) = exact_re.captures(trimmed) {
        return captures.get(1).map(|m| m.as_str().to_owned());
    }
    let mut versions = std::collections::BTreeSet::new();
    for line in value.split(['\n', '\r']) {
        if let Some(captures) = exact_re.captures(line.trim()) {
            if let Some(m) = captures.get(1) {
                versions.insert(m.as_str().to_owned());
            }
        }
    }
    for captures in labelled_re.captures_iter(value) {
        if let Some(m) = captures.get(1) {
            versions.insert(m.as_str().to_owned());
        }
    }
    if versions.len() == 1 {
        versions.into_iter().next()
    } else {
        None
    }
}

/// Maps SSH/WSL/Docker transport errors and remote command failures to errors
/// carrying clear messages (never silently succeeding).
pub fn transport_spawn_error(program: &str, error: &std::io::Error) -> ServiceError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ServiceError::new(format!(
            "Unable to start remote transport: executable '{program}' was not found on PATH"
        ))
        .with_code(crate::codes::REMOTE_CONNECTION_UNKNOWN)
    } else {
        ServiceError::new(format!(
            "Unable to start remote transport '{program}': {error}"
        ))
        .with_code(crate::codes::REMOTE_CONNECTION_UNKNOWN)
    }
}

pub fn normalize_profile_target_for_error(target: &ProfileTarget) -> String {
    target.kind().to_owned()
}

pub fn resolved_kind(target: &ResolvedTarget) -> &'static str {
    target.kind()
}
