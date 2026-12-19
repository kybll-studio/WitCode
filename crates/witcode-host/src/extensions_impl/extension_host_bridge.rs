//! Bridge between the standalone `witcode-extension-supervisor` and the native
//! host's [`HostExtensionHostGateway`] / [`HostChannelHub`].
//!
//! [`ExtensionHostBridge`] owns one supervisor instance and is the only place
//! that:
//!
//! - forwards supervisor status (`starting` / `running` / `restarting` /
//!   `stopped`), logs, contributions and view notifications to the gateway,
//! - registers the `extension-host` hub listener that routes `extension.*`
//!   requests and notifications to [`ExtensionSupervisor::handle_hub_request`] /
//!   [`ExtensionSupervisor::handle_hub_notification`] (the listener callback
//!   only spawns; it never blocks on the runtime),
//! - attaches/detaches the gateway generation and performs fail-closed rollback
//!   when the supervisor cannot start,
//! - disposes the supervisor gracefully (idempotent).
//!
//! Declaration replay and authorization stay in their existing owners: the
//! gateway caches declarations and replays them on `attach`, the supervisor
//! authorizes capabilities against the declared policy and delegates to
//! [`super::capability_host::HostCapabilityHost`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value as Json};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;
use tracing::warn;
use witcode_extension_supervisor::{
    resolve_node_binary, ExtensionHostState as SupervisorState,
    ExtensionHostStatus as SupervisorStatus, ExtensionLogEntry, ExtensionSupervisor,
    NetworkSettings, SupervisorConfig, SupervisorError,
};
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionHostStatus,
    ExtensionRuntime, HostSubscription,
};
use witcode_settings::proxy::ProxySettings;
use witcode_shared::PreinstalledEnvironment;

use super::capability_host::{ExtensionSessionWorkspaceResolver, HostCapabilityHost};
use super::channel::{HostChannelHub, HostChannelMessage};
use super::extension_host::HostExtensionHostGateway;
use crate::error::HostError;

/// Maximum number of log entries coalesced into one `push_logs` call.
pub const LOG_FORWARD_BATCH_MAX: usize = 20;
/// Maximum time a single log entry waits before being flushed to the gateway.
pub const LOG_FORWARD_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

const DEFAULT_ATTACH_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const TASK_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// Maximum characters kept in error/status text exposed to the gateway, hub
/// error responses and `extension_host_last_error`.
pub(crate) const MAX_ERROR_TEXT_CHARS: usize = 1024;

static WRITE_PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

/// Masks credentials embedded in a proxy URL, keeping scheme/host/port/path
/// intact for debugging (for example `http://user:secret@host:8080` becomes
/// `http://***@host:8080`).
pub(crate) fn mask_proxy_url(value: &str) -> String {
    if let Some(scheme_end) = value.find("://") {
        let authority_start = scheme_end + 3;
        let rest = &value[authority_start..];
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        if let Some(at) = rest[..authority_end].rfind('@') {
            return format!("{}://***@{}", &value[..scheme_end], &rest[at + 1..]);
        }
        return value.to_owned();
    }
    let end = value.find(['/', '?', '#']).unwrap_or(value.len());
    if let Some(at) = value[..end].rfind('@') {
        format!("***@{}", &value[at + 1..])
    } else {
        value.to_owned()
    }
}

/// Replaces `scheme://userinfo@host` credentials embedded in free-form text
/// (for example extension log lines) with `scheme://***@host`.
pub(crate) fn redact_proxy_credentials_in_text(text: &str) -> String {
    if !text.contains("://") {
        return text.to_owned();
    }
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(relative) = text[cursor..].find("://") {
        let separator = cursor + relative;
        let authority_start = separator + 3;
        let rest = &text[authority_start..];
        let authority_len = rest
            .find(|character: char| {
                matches!(
                    character,
                    '/' | '?'
                        | '#'
                        | ' '
                        | '\t'
                        | '\r'
                        | '\n'
                        | '"'
                        | '\''
                        | ')'
                        | ']'
                        | '>'
                        | ','
                        | ';'
                )
            })
            .unwrap_or(rest.len());
        let authority_end = authority_start + authority_len;
        let authority = &text[authority_start..authority_end];
        if let Some(at) = authority.rfind('@') {
            result.push_str(&text[cursor..authority_start]);
            result.push_str("***@");
            result.push_str(&text[authority_start + at + 1..authority_end]);
        } else {
            result.push_str(&text[cursor..authority_end]);
        }
        cursor = authority_end;
        if cursor >= text.len() {
            break;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

/// Replaces the current user's home directory prefix in `text` with `~` so
/// status reasons and errors do not leak full user profile paths.
fn redact_home_dir_prefix(text: &str) -> String {
    let mut result = text.to_owned();
    for var in ["USERPROFILE", "HOME"] {
        let Some(home) = std::env::var_os(var) else {
            continue;
        };
        let home = home.to_string_lossy();
        let trimmed = home.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() || trimmed.len() < 3 {
            continue;
        }
        let forward = trimmed.replace('\\', "/");
        for candidate in [trimmed.to_owned(), forward] {
            if candidate.len() >= 3 {
                result = result.replace(&candidate, "~");
            }
        }
    }
    result
}

/// Sanitizes free-form error/status text before it is exposed to the gateway
/// status reason, hub error responses or `extension_host_last_error`:
///
/// * masks `scheme://user:pass@host` proxy credentials,
/// * replaces the user home directory prefix with `~`,
/// * truncates to [`MAX_ERROR_TEXT_CHARS`] characters.
///
/// Sanitizing is idempotent so it can be applied both where the text is
/// created and again at the gateway boundary.
pub(crate) fn sanitize_error_text(text: &str) -> String {
    let redacted = redact_proxy_credentials_in_text(&redact_home_dir_prefix(text));
    if redacted.chars().count() <= MAX_ERROR_TEXT_CHARS {
        return redacted;
    }
    let mut truncated: String = redacted.chars().take(MAX_ERROR_TEXT_CHARS - 1).collect();
    truncated.push('\u{2026}');
    truncated
}

fn trimmed_setting_value(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Validates proxy / no-proxy / CA settings with the canonical
/// [`ProxySettings::from_settings`] parser (shared with every other outbound
/// HTTP client) and expands `~` in `node_extra_ca_certs`. The proxy URL strings
/// keep their trimmed raw form so the supervisor's vendor-compatible
/// normalization (`host:port` -> `http://host:port`) is preserved.
fn normalize_network_settings(network: &NetworkSettings) -> Result<NetworkSettings, HostError> {
    let http_proxy = trimmed_setting_value(network.http_proxy.as_deref());
    let https_proxy = trimmed_setting_value(network.https_proxy.as_deref());
    let no_proxy = trimmed_setting_value(network.no_proxy.as_deref());
    let ca_input = network
        .node_extra_ca_certs
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .and_then(|value| trimmed_setting_value(Some(&value)));

    let mut settings = Map::new();
    if let Some(value) = &http_proxy {
        settings.insert("httpProxy".to_owned(), Json::String(value.clone()));
    }
    if let Some(value) = &no_proxy {
        settings.insert("httpProxyNoProxy".to_owned(), Json::String(value.clone()));
    }
    if let Some(value) = &ca_input {
        settings.insert(
            "httpProxyCaCertPath".to_owned(),
            Json::String(value.clone()),
        );
    }
    let map_error = |error: witcode_settings::proxy::ProxyConfigError| {
        HostError::Configuration(sanitize_error_text(&format!(
            "invalid extension host network settings: {error}"
        )))
    };
    let parsed = ProxySettings::from_settings(&settings).map_err(map_error)?;
    if https_proxy != http_proxy {
        if let Some(value) = &https_proxy {
            let mut https_settings = Map::new();
            https_settings.insert("httpProxy".to_owned(), Json::String(value.clone()));
            ProxySettings::from_settings(&https_settings).map_err(map_error)?;
        }
    }
    Ok(NetworkSettings {
        http_proxy,
        https_proxy,
        no_proxy,
        node_extra_ca_certs: parsed.ca_cert_path().map(Path::to_path_buf),
    })
}

/// Debug wrapper for [`NetworkSettings`] that never prints proxy credentials.
pub(crate) struct RedactedNetwork<'a>(pub &'a NetworkSettings);

impl std::fmt::Debug for RedactedNetwork<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NetworkSettings")
            .field(
                "http_proxy",
                &self.0.http_proxy.as_deref().map(mask_proxy_url),
            )
            .field(
                "https_proxy",
                &self.0.https_proxy.as_deref().map(mask_proxy_url),
            )
            .field("no_proxy", &self.0.no_proxy)
            .field("node_extra_ca_certs", &self.0.node_extra_ca_certs)
            .finish()
    }
}

/// Configuration for starting one [`ExtensionHostBridge`].
///
/// This is deliberately independent from `HostOptions` so the bridge can be
/// exercised in isolation; the host maps its own options onto these fields.
#[derive(Clone)]
pub struct ExtensionHostBridgeConfig {
    /// When `false`, [`ExtensionHostBridge::start`] fails with a structured
    /// configuration error without spawning Node. Defaults to `true` for direct
    /// bridge use; the host option keeps its own default-off flag.
    pub enabled: bool,
    /// Explicit Node executable. `None` consults `WITCODE_NODE_BINARY`, then `PATH`.
    pub node_binary: Option<PathBuf>,
    /// Explicit preinstalled-tools environment snapshot injected into the child.
    /// Writable directory for the embedded bootstrap script. `None` falls back
    /// to the supervisor default (system temp dir).
    pub runtime_dir: Option<PathBuf>,
    /// Proxy / custom CA environment translated for the child process.
    pub network: NetworkSettings,
    /// Override for [`SupervisorConfig::request_timeout`].
    pub request_timeout: Option<Duration>,
    /// Override for [`SupervisorConfig::init_timeout`].
    pub init_timeout: Option<Duration>,
    /// Override for [`SupervisorConfig::dispose_timeout`].
    pub dispose_timeout: Option<Duration>,
    /// Override for [`SupervisorConfig::probe_interval`].
    pub probe_interval: Option<Duration>,
    /// Override for [`SupervisorConfig::probe_max_misses`].
    pub probe_max_misses: Option<u32>,
    /// Override for [`SupervisorConfig::crash_window`].
    pub crash_window: Option<Duration>,
    /// Override for [`SupervisorConfig::restart_backoff`] (default `[1s, 2s, 4s]`).
    pub restart_backoff: Option<Vec<Duration>>,
    /// Resolves a session id to a workspace reference for `views.open`'s
    /// `{sessionId}` scope. Without a resolver that scope fails closed with
    /// `host-unavailable`.
    pub session_workspace_resolver: Option<Arc<dyn ExtensionSessionWorkspaceResolver>>,
    /// Installer-backed environment snapshot injected into the child.
    pub preinstalled_environment: Option<Arc<PreinstalledEnvironment>>,
}

impl Default for ExtensionHostBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            node_binary: None,
            preinstalled_environment: None,
            runtime_dir: None,
            network: NetworkSettings::default(),
            request_timeout: None,
            init_timeout: None,
            dispose_timeout: None,
            probe_interval: None,
            probe_max_misses: None,
            crash_window: None,
            restart_backoff: None,
            session_workspace_resolver: None,
        }
    }
}

impl ExtensionHostBridgeConfig {
    /// Injects the installer-backed environment snapshot into the extension host child.
    pub fn with_preinstalled_environment(
        mut self,
        environment: Arc<PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = Some(environment);
        self
    }

    /// Builds the supervisor configuration after validating that the bridge is
    /// enabled, the Node binary resolves, and the runtime directory is writable.
    pub fn build_supervisor_config(&self) -> Result<SupervisorConfig, HostError> {
        if !self.enabled {
            return Err(HostError::Configuration(
                "extension host is disabled".to_owned(),
            ));
        }
        resolve_node_binary(self.node_binary.as_deref()).map_err(|error| {
            let message = error.to_string();
            let hint = if message.to_ascii_lowercase().contains("empty") {
                "; set WITCODE_NODE_BINARY to a non-empty Node executable path or add Node.js to PATH"
            } else {
                ""
            };
            HostError::Configuration(sanitize_error_text(&format!(
                "Node.js runtime is not available: {message}{hint}"
            )))
        })?;
        if let Some(runtime_dir) = &self.runtime_dir {
            prepare_runtime_dir(runtime_dir)?;
        }
        let network = normalize_network_settings(&self.network)?;
        let mut config = SupervisorConfig {
            node_binary: self.node_binary.clone(),
            runtime_dir: self.runtime_dir.clone(),
            network,
            preinstalled_environment: self
                .preinstalled_environment
                .clone()
                .unwrap_or_else(|| Arc::new(PreinstalledEnvironment::default())),
            ..SupervisorConfig::default()
        };
        if let Some(value) = self.request_timeout {
            config.request_timeout = value;
        }
        if let Some(value) = self.init_timeout {
            config.init_timeout = value;
        }
        if let Some(value) = self.dispose_timeout {
            config.dispose_timeout = value;
        }
        if let Some(value) = self.probe_interval {
            config.probe_interval = value;
        }
        if let Some(value) = self.probe_max_misses {
            config.probe_max_misses = value;
        }
        if let Some(value) = self.crash_window {
            config.crash_window = value;
        }
        if let Some(value) = &self.restart_backoff {
            config.restart_backoff = value.clone();
        }
        config.validate().map_err(|error| {
            HostError::Configuration(sanitize_error_text(&format!(
                "invalid extension host configuration: {error}"
            )))
        })?;
        Ok(config)
    }
}

impl std::fmt::Debug for ExtensionHostBridgeConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionHostBridgeConfig")
            .field("enabled", &self.enabled)
            .field("node_binary", &self.node_binary)
            .field(
                "preinstalled_environment",
                &self
                    .preinstalled_environment
                    .as_ref()
                    .map(|env| env.available()),
            )
            .field("runtime_dir", &self.runtime_dir)
            .field("network", &RedactedNetwork(&self.network))
            .field("request_timeout", &self.request_timeout)
            .field("init_timeout", &self.init_timeout)
            .field("dispose_timeout", &self.dispose_timeout)
            .field("probe_interval", &self.probe_interval)
            .field("probe_max_misses", &self.probe_max_misses)
            .field("crash_window", &self.crash_window)
            .field("restart_backoff", &self.restart_backoff)
            .field(
                "session_workspace_resolver",
                &self
                    .session_workspace_resolver
                    .as_ref()
                    .map(|_| "<resolver>"),
            )
            .finish()
    }
}

fn prepare_runtime_dir(runtime_dir: &Path) -> Result<(), HostError> {
    std::fs::create_dir_all(runtime_dir).map_err(|error| {
        HostError::Configuration(sanitize_error_text(&format!(
            "failed to create extension host runtime directory {}: {error}",
            runtime_dir.display()
        )))
    })?;
    let probe = runtime_dir.join(format!(
        "witcode-extension-host-write-probe-{}-{}-{}.tmp",
        std::process::id(),
        now_nanos(),
        WRITE_PROBE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(error) => Err(HostError::Configuration(sanitize_error_text(&format!(
            "extension host runtime directory is not writable: {}: {error}",
            runtime_dir.display()
        )))),
    }
}

fn map_startup_error(error: SupervisorError) -> HostError {
    match error {
        SupervisorError::Config(message) => HostError::Configuration(sanitize_error_text(
            &format!("extension host configuration error: {message}"),
        )),
        SupervisorError::Spawn(message) => HostError::Configuration(sanitize_error_text(&format!(
            "failed to start extension host: {message}"
        ))),
        other => HostError::Extension(sanitize_error_text(&format!(
            "failed to start extension host: {other}"
        ))),
    }
}

pub(crate) fn supervisor_error_message(error: &SupervisorError) -> String {
    let message = match error {
        SupervisorError::Rpc { message, .. } => message.clone(),
        other => other.to_string(),
    };
    sanitize_error_text(&message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StatusAction {
    Attach(u32),
    Report(ExtensionHostStatus),
    Detach { reason: String },
    GenerationOverflow,
}

/// Maps one supervisor status event to the gateway operation (D2-1): `running`
/// attaches the generation; `starting` / `restarting` are reported; `stopped`
/// detaches when attached and is reported otherwise. `u64` generation overflow
/// is never truncated silently.
fn map_status_action(status: &SupervisorStatus, attached: bool) -> StatusAction {
    match status.state {
        SupervisorState::Running => match u32::try_from(status.gen) {
            Ok(generation) => StatusAction::Attach(generation),
            Err(_) => StatusAction::GenerationOverflow,
        },
        SupervisorState::Starting => match u32::try_from(status.gen) {
            Ok(generation) => StatusAction::Report(ExtensionHostStatus {
                state: ExtensionHostState::Starting,
                gen: generation,
                reason: status.reason.clone(),
            }),
            Err(_) => StatusAction::GenerationOverflow,
        },
        SupervisorState::Restarting => match u32::try_from(status.gen) {
            Ok(generation) => StatusAction::Report(ExtensionHostStatus {
                state: ExtensionHostState::Restarting,
                gen: generation,
                reason: status.reason.clone(),
            }),
            Err(_) => StatusAction::GenerationOverflow,
        },
        SupervisorState::Stopped => match u32::try_from(status.gen) {
            Ok(generation) => {
                if attached {
                    StatusAction::Detach {
                        reason: status.reason.clone().unwrap_or_default(),
                    }
                } else {
                    StatusAction::Report(ExtensionHostStatus {
                        state: ExtensionHostState::Stopped,
                        gen: generation,
                        reason: status.reason.clone(),
                    })
                }
            }
            Err(_) => StatusAction::GenerationOverflow,
        },
    }
}

/// Applies one mapped supervisor status to the gateway. Returns the attached
/// generation when the gateway is running that generation (used to confirm
/// startup).
fn apply_supervisor_status(
    gateway: &HostExtensionHostGateway,
    status: &SupervisorStatus,
) -> Option<u32> {
    match map_status_action(status, gateway.is_attached()) {
        StatusAction::Attach(generation) => {
            if gateway.is_attached() && gateway.generation() == generation {
                return Some(generation);
            }
            match gateway.attach(generation) {
                Ok(()) => Some(generation),
                Err(error) => {
                    warn!(
                        generation,
                        "failed to attach extension host gateway: {error}"
                    );
                    None
                }
            }
        }
        StatusAction::Report(host_status) => {
            gateway.report_status(host_status);
            None
        }
        StatusAction::Detach { reason } => {
            gateway.detach(reason);
            None
        }
        StatusAction::GenerationOverflow => {
            warn!("extension host generation exceeds u32; detaching gateway");
            gateway.detach("extension host generation overflow");
            None
        }
    }
}

/// Coalesces supervisor log entries into batches and deduplicates by input
/// `seq`. When a bridge replaces an earlier bridge on the same gateway, the
/// caller supplies a monotonic `seq_offset` (the gateway's previous `lastSeq`)
/// so `logs(sinceSeq)` never misses logs emitted by the new supervisor.
struct LogBatcher {
    max_batch: usize,
    last_input_seq: u64,
    seq_offset: u64,
    batch: Vec<Json>,
}

impl LogBatcher {
    fn new(max_batch: usize) -> Self {
        Self::with_seq_offset(max_batch, 0)
    }

    fn with_seq_offset(max_batch: usize, seq_offset: u64) -> Self {
        Self {
            max_batch: max_batch.max(1),
            last_input_seq: 0,
            seq_offset,
            batch: Vec::new(),
        }
    }

    fn last_input_seq(&self) -> u64 {
        self.last_input_seq
    }

    /// Adds one entry. Returns a full batch when `max_batch` entries accumulated.
    fn push(&mut self, entry: ExtensionLogEntry) -> Option<Vec<Json>> {
        if entry.seq <= self.last_input_seq {
            return None;
        }
        let input_seq = entry.seq;
        match serde_json::to_value(&entry) {
            Ok(mut value) => {
                self.last_input_seq = input_seq;
                if let Some(object) = value.as_object_mut() {
                    if let Some(Json::String(message)) = object.get_mut("message") {
                        if message.contains("://") {
                            let redacted = redact_proxy_credentials_in_text(message);
                            if redacted != *message {
                                *message = redacted;
                            }
                        }
                    }
                    if self.seq_offset > 0 {
                        object.insert(
                            "seq".to_owned(),
                            json!(input_seq.saturating_add(self.seq_offset)),
                        );
                    }
                }
                self.batch.push(value);
            }
            Err(error) => {
                warn!("failed to serialize extension host log entry: {error}");
                return None;
            }
        }
        if self.batch.len() >= self.max_batch {
            Some(std::mem::take(&mut self.batch))
        } else {
            None
        }
    }

    fn flush(&mut self) -> Option<Vec<Json>> {
        if self.batch.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.batch))
        }
    }
}

fn register_hub_bridge(
    hub: &Arc<HostChannelHub>,
    supervisor: &ExtensionSupervisor,
    runtime_handle: &tokio::runtime::Handle,
    disposed: &Arc<AtomicBool>,
    requests_ready: &Arc<AtomicBool>,
) -> HostSubscription {
    let subscription_hub = Arc::clone(hub);
    let hub = Arc::clone(hub);
    let supervisor = supervisor.clone();
    let runtime_handle = runtime_handle.clone();
    let disposed = Arc::clone(disposed);
    let requests_ready = Arc::clone(requests_ready);
    subscription_hub.subscribe(Arc::new(move |message: HostChannelMessage| {
        if disposed.load(Ordering::SeqCst) {
            if let HostChannelMessage::Request { request_id, .. } = message {
                hub.respond_err(request_id, "disposed", "extension host bridge is disposed");
            }
            return;
        }
        // The listener callback is synchronous: never block on the runtime. Every
        // request/notification is forwarded by spawning onto the captured handle.
        let hub_for_task = Arc::clone(&hub);
        match message {
            HostChannelMessage::Request {
                request_id,
                method,
                params,
            } => {
                if !requests_ready.load(Ordering::SeqCst) {
                    // Answer startup-time requests immediately with a structured
                    // error instead of letting them hang until the hub timeout or
                    // reach the supervisor while it is still initializing.
                    hub.respond_err(request_id, "host-unavailable", "extension host is starting");
                    return;
                }
                let supervisor = supervisor.clone();
                runtime_handle.spawn(async move {
                    match supervisor.handle_hub_request(&method, params).await {
                        Ok(value) => {
                            hub_for_task.respond_ok(request_id, value);
                        }
                        Err(error) => {
                            hub_for_task.respond_err(
                                request_id,
                                error.code(),
                                supervisor_error_message(&error),
                            );
                        }
                    }
                });
            }
            HostChannelMessage::Notification { method, params } => {
                let supervisor = supervisor.clone();
                runtime_handle.spawn(async move {
                    if let Err(error) = supervisor.handle_hub_notification(&method, params).await {
                        warn!(%method, "extension host notification failed: {error}");
                    }
                });
            }
        }
    }))
}

fn apply_forwarded_status(
    gateway: &HostExtensionHostGateway,
    status: &SupervisorStatus,
    ready: &watch::Sender<Option<u32>>,
    last_applied: &mut Option<SupervisorStatus>,
    suppress: &AtomicBool,
) {
    if suppress.load(Ordering::SeqCst) {
        return;
    }
    if last_applied.as_ref() == Some(status) {
        return;
    }
    if let Some(generation) = apply_supervisor_status(gateway, status) {
        let _ = ready.send(Some(generation));
    }
    *last_applied = Some(status.clone());
}

async fn forward_status(
    gateway: Arc<HostExtensionHostGateway>,
    supervisor: ExtensionSupervisor,
    mut rx: broadcast::Receiver<SupervisorStatus>,
    mut shutdown: watch::Receiver<bool>,
    ready: watch::Sender<Option<u32>>,
    mut attach_gate: watch::Receiver<bool>,
    suppress: Arc<AtomicBool>,
) {
    let mut last_applied: Option<SupervisorStatus> = None;
    let mut deferred_running: Option<SupervisorStatus> = None;
    let mut gate_open = *attach_gate.borrow();
    loop {
        tokio::select! {
            gate_changed = attach_gate.changed(), if !gate_open => {
                if gate_changed.is_err() || *attach_gate.borrow() {
                    gate_open = true;
                    if let Some(status) = deferred_running.take() {
                        apply_forwarded_status(
                            &gateway,
                            &status,
                            &ready,
                            &mut last_applied,
                            &suppress,
                        );
                    }
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            received = rx.recv() => {
                match received {
                    Ok(status) => {
                        if status.state == SupervisorState::Running && !gate_open {
                            deferred_running = Some(status);
                            continue;
                        }
                        if status.state != SupervisorState::Running {
                            deferred_running = None;
                        }
                        apply_forwarded_status(
                            &gateway,
                            &status,
                            &ready,
                            &mut last_applied,
                            &suppress,
                        );
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("missed {skipped} extension host status updates");
                        let status = supervisor.status();
                        if status.state == SupervisorState::Running && !gate_open {
                            deferred_running = Some(status);
                        } else {
                            if status.state != SupervisorState::Running {
                                deferred_running = None;
                            }
                            apply_forwarded_status(
                                &gateway,
                                &status,
                                &ready,
                                &mut last_applied,
                                &suppress,
                            );
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn forward_logs(
    gateway: Arc<HostExtensionHostGateway>,
    supervisor: ExtensionSupervisor,
    mut rx: broadcast::Receiver<ExtensionLogEntry>,
    mut shutdown: watch::Receiver<bool>,
    seq_offset: u64,
) {
    let mut interval = tokio::time::interval(LOG_FORWARD_FLUSH_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;
    let mut batcher = if seq_offset == 0 {
        LogBatcher::new(LOG_FORWARD_BATCH_MAX)
    } else {
        LogBatcher::with_seq_offset(LOG_FORWARD_BATCH_MAX, seq_offset)
    };
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    // Flush logs emitted while disposing (for example deactivate output).
                    while let Ok(entry) = rx.try_recv() {
                        if let Some(batch) = batcher.push(entry) {
                            gateway.push_logs(batch);
                        }
                    }
                    if let Some(batch) = batcher.flush() {
                        gateway.push_logs(batch);
                    }
                    break;
                }
            }
            received = rx.recv() => {
                match received {
                    Ok(entry) => {
                        if let Some(batch) = batcher.push(entry) {
                            gateway.push_logs(batch);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("missed {skipped} extension host log entries");
                        let snapshot = supervisor.get_logs(Some(batcher.last_input_seq()));
                        for entry in snapshot.entries {
                            if let Some(batch) = batcher.push(entry) {
                                gateway.push_logs(batch);
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        if let Some(batch) = batcher.flush() {
                            gateway.push_logs(batch);
                        }
                        break;
                    }
                }
            }
            _ = interval.tick() => {
                if let Some(batch) = batcher.flush() {
                    gateway.push_logs(batch);
                }
            }
        }
    }
}

async fn forward_contributions(
    gateway: Arc<HostExtensionHostGateway>,
    supervisor: ExtensionSupervisor,
    mut rx: broadcast::Receiver<Json>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            received = rx.recv() => {
                match received {
                    Ok(message) => {
                        if let Err(error) = gateway.push_contributions(message) {
                            warn!("failed to forward extension contributions: {error}");
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("missed {skipped} extension contribution messages");
                        if let Some(snapshot) = supervisor.contribution_snapshot() {
                            if let Err(error) = gateway.push_contributions(snapshot) {
                                warn!("failed to recover extension contributions: {error}");
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn cancellation_requested(cancel: &mut Option<watch::Receiver<bool>>) {
    match cancel {
        Some(receiver) => loop {
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        },
        None => std::future::pending::<()>().await,
    }
}

async fn forward_view_notifications(
    gateway: Arc<HostExtensionHostGateway>,
    mut rx: broadcast::Receiver<Json>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            received = rx.recv() => {
                match received {
                    Ok(payload) => gateway.push_view_notification(payload),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("missed {skipped} extension view notifications");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Running bridge between one `ExtensionSupervisor` and the host gateway/hub.
impl std::fmt::Debug for ExtensionHostBridge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionHostBridge")
            .field("generation", &self.generation())
            .field("disposed", &self.is_disposed())
            .field("hub", &self.hub)
            .finish()
    }
}

/// Running bridge between one `ExtensionSupervisor` and the host gateway/hub.
pub struct ExtensionHostBridge {
    /// `None` once disposal/drop has cleared the handle (breaking the
    /// `HostCapabilityHost -> ExtensionSupervisor -> Actor -> HostCapabilityHost`
    /// cycle so the actor receives `Shutdown` and exits).
    supervisor: Mutex<Option<ExtensionSupervisor>>,
    capability_host: Arc<HostCapabilityHost>,
    gateway: Arc<HostExtensionHostGateway>,
    hub: Arc<HostChannelHub>,
    tasks: Mutex<JoinSet<()>>,
    hub_subscription: Mutex<Option<HostSubscription>>,
    shutdown_tx: watch::Sender<bool>,
    disposed: Arc<AtomicBool>,
    suppress_status: Arc<AtomicBool>,
    dispose_lock: tokio::sync::Mutex<()>,
    dispose_completed: AtomicBool,
    terminal_status_emitted: AtomicBool,
    _claim: super::extension_host::BridgeSlotClaim,
}

fn start_cancelled_error() -> HostError {
    HostError::Configuration("extension host start was cancelled".to_owned())
}

#[allow(clippy::too_many_arguments)]
async fn rollback_start(
    gateway: &Arc<HostExtensionHostGateway>,
    supervisor: &ExtensionSupervisor,
    capability_host: &HostCapabilityHost,
    hub_subscription: Option<HostSubscription>,
    shutdown_tx: &watch::Sender<bool>,
    tasks: &mut JoinSet<()>,
    suppress_status: &AtomicBool,
    detach_reason: Option<String>,
) {
    suppress_status.store(true, Ordering::SeqCst);
    drop(hub_subscription);
    let _ = supervisor.dispose().await;
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(TASK_SHUTDOWN_GRACE, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    tasks.abort_all();
    capability_host.dispose();
    if let Some(reason) = detach_reason {
        gateway.detach(reason);
    }
}

/// Synchronous best-effort cleanup when `start_internal` is dropped or
/// cancelled before it hands ownership to an [`ExtensionHostBridge`].
///
/// Without this guard an externally aborted/timed-out start would leave the
/// `HostCapabilityHost -> ExtensionSupervisor -> Actor -> HostCapabilityHost`
/// cycle intact (the actor would never receive `Shutdown` and the Node child
/// could stay alive).
struct StartGuard {
    gateway: Arc<HostExtensionHostGateway>,
    capability_host: Arc<HostCapabilityHost>,
    disposed: Arc<AtomicBool>,
    suppress_status: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    tasks: JoinSet<()>,
    hub_subscription: Option<HostSubscription>,
    armed: bool,
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.disposed.store(true, Ordering::SeqCst);
        self.suppress_status.store(true, Ordering::SeqCst);
        drop(self.hub_subscription.take());
        let _ = self.shutdown_tx.send(true);
        self.tasks.abort_all();
        // Clearing the stored supervisor sends `Shutdown` once the remaining
        // handles (aborted tasks and the caller's local) drop, so the actor
        // exits and kills the child process.
        self.capability_host.dispose();
        // Always publish the cancellation reason so a start dropped before the
        // gateway observed any status does not leave a stale/default `stopped`
        // reason (matching the explicit cancellation rollback path). `detach`
        // is idempotent for an identical detached status.
        self.gateway.detach("extension host start cancelled");
    }
}

impl ExtensionHostBridge {
    /// Starts the supervisor and attaches the gateway generation.
    ///
    /// Must be called from within a Tokio runtime. Only one bridge can start or
    /// run per gateway at a time (a concurrent/repeated start fails with a
    /// structured configuration error). Broadcast subscriptions, forwarding
    /// tasks and the hub listener are installed before `start()`; hub requests
    /// arriving while the bridge is still starting are answered immediately
    /// with `host-unavailable` (`extension host is starting`) instead of hanging
    /// until the hub timeout. Dropping the returned future during startup rolls
    /// back synchronously and kills the child process.
    pub async fn start(
        config: ExtensionHostBridgeConfig,
        runtime: Arc<ExtensionRuntime>,
        gateway: Arc<HostExtensionHostGateway>,
    ) -> Result<Arc<Self>, HostError> {
        Self::start_internal(config, runtime, gateway, None).await
    }

    pub(crate) async fn start_internal(
        config: ExtensionHostBridgeConfig,
        runtime: Arc<ExtensionRuntime>,
        gateway: Arc<HostExtensionHostGateway>,
        mut cancel: Option<watch::Receiver<bool>>,
    ) -> Result<Arc<Self>, HostError> {
        let runtime_handle = tokio::runtime::Handle::try_current().map_err(|_| {
            HostError::Configuration(
                "ExtensionHostBridge::start must be called from within a Tokio runtime".to_owned(),
            )
        })?;
        let mut claim = gateway.begin_bridge_start()?;
        if cancel.as_ref().is_some_and(|receiver| *receiver.borrow()) {
            return Err(start_cancelled_error());
        }
        let supervisor_config = match config.build_supervisor_config() {
            Ok(config) => config,
            Err(error) => {
                if !gateway.is_attached() {
                    gateway.detach(format!("extension host start failed: {error}"));
                }
                return Err(error);
            }
        };
        let hub = gateway.hub().clone();
        let capability_host = Arc::new({
            let host = HostCapabilityHost::new(runtime);
            match config.session_workspace_resolver.clone() {
                Some(resolver) => host.with_session_resolver(resolver),
                None => host,
            }
        });
        let supervisor = match ExtensionSupervisor::new(supervisor_config, capability_host.clone())
        {
            Ok(supervisor) => supervisor,
            Err(error) => {
                capability_host.dispose();
                let mapped = map_startup_error(error);
                gateway.detach(format!("extension host start failed: {mapped}"));
                return Err(mapped);
            }
        };
        capability_host.set_supervisor(supervisor.clone());

        // Subscribe to all supervisor broadcasts before start so starting/running
        // transitions and early logs are buffered even before the forwarding tasks run.
        let status_rx = supervisor.subscribe_status();
        let logs_rx = supervisor.subscribe_logs();
        let contributions_rx = supervisor.subscribe_contributions();
        let view_rx = supervisor.subscribe_view_notifications();

        let disposed = Arc::new(AtomicBool::new(false));
        let suppress_status = Arc::new(AtomicBool::new(false));
        let requests_ready = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, mut ready_rx) = watch::channel::<Option<u32>>(None);
        let (attach_gate_tx, attach_gate_rx) = watch::channel(false);
        let log_seq_offset = gateway
            .get_logs(None)
            .ok()
            .and_then(|page| page.get("lastSeq").and_then(Json::as_u64))
            .unwrap_or(0);

        let mut guard = StartGuard {
            gateway: Arc::clone(&gateway),
            capability_host: Arc::clone(&capability_host),
            disposed: Arc::clone(&disposed),
            suppress_status: Arc::clone(&suppress_status),
            shutdown_tx: shutdown_tx.clone(),
            tasks: JoinSet::new(),
            hub_subscription: None,
            armed: true,
        };
        guard.tasks.spawn(forward_status(
            Arc::clone(&gateway),
            supervisor.clone(),
            status_rx,
            shutdown_rx.clone(),
            ready_tx,
            attach_gate_rx,
            Arc::clone(&suppress_status),
        ));
        guard.tasks.spawn(forward_logs(
            Arc::clone(&gateway),
            supervisor.clone(),
            logs_rx,
            shutdown_rx.clone(),
            log_seq_offset,
        ));
        guard.tasks.spawn(forward_contributions(
            Arc::clone(&gateway),
            supervisor.clone(),
            contributions_rx,
            shutdown_rx.clone(),
        ));
        guard.tasks.spawn(forward_view_notifications(
            Arc::clone(&gateway),
            view_rx,
            shutdown_rx,
        ));

        // Install the hub listener before `start()` so a request arriving
        // during startup is answered immediately with a structured error rather
        // than hanging until the hub timeout or reaching an initializing
        // supervisor (for example an early `extension.reload`).
        guard.hub_subscription = Some(register_hub_bridge(
            &hub,
            &supervisor,
            &runtime_handle,
            &disposed,
            &requests_ready,
        ));

        let mut cancelled = false;
        let start_result = tokio::select! {
            result = supervisor.start() => result,
            _ = cancellation_requested(&mut cancel) => {
                cancelled = true;
                Err(SupervisorError::Config("start cancelled".to_owned()))
            }
        };
        if cancelled {
            let hub_subscription = guard.hub_subscription.take();
            rollback_start(
                &gateway,
                &supervisor,
                &capability_host,
                hub_subscription,
                &shutdown_tx,
                &mut guard.tasks,
                &suppress_status,
                Some("extension host start cancelled".to_owned()),
            )
            .await;
            guard.armed = false;
            return Err(start_cancelled_error());
        }
        if let Err(error) = start_result {
            let mapped = map_startup_error(error);
            let hub_subscription = guard.hub_subscription.take();
            rollback_start(
                &gateway,
                &supervisor,
                &capability_host,
                hub_subscription,
                &shutdown_tx,
                &mut guard.tasks,
                &suppress_status,
                Some(format!("extension host start failed: {mapped}")),
            )
            .await;
            guard.armed = false;
            return Err(mapped);
        }

        let generation = match u32::try_from(supervisor.generation()) {
            Ok(generation) if generation > 0 => generation,
            _ => {
                let error =
                    HostError::Extension("extension host generation is out of range".to_owned());
                let hub_subscription = guard.hub_subscription.take();
                rollback_start(
                    &gateway,
                    &supervisor,
                    &capability_host,
                    hub_subscription,
                    &shutdown_tx,
                    &mut guard.tasks,
                    &suppress_status,
                    Some(format!("extension host start failed: {error}")),
                )
                .await;
                guard.armed = false;
                return Err(error);
            }
        };

        // Open the status gate only now that the hub listener exists: attach
        // replays cached declarations through that listener to the initialized
        // supervisor.
        let _ = attach_gate_tx.send(true);

        enum ReadyOutcome {
            Ready(bool),
            Cancelled,
        }
        let outcome = tokio::select! {
            ready = tokio::time::timeout(DEFAULT_ATTACH_CONFIRM_TIMEOUT, async {
                loop {
                    let current = *ready_rx.borrow();
                    if current == Some(generation) {
                        return true;
                    }
                    if ready_rx.changed().await.is_err() {
                        return false;
                    }
                }
            }) => match ready {
                Ok(true) => ReadyOutcome::Ready(true),
                _ => ReadyOutcome::Ready(false),
            },
            _ = cancellation_requested(&mut cancel) => ReadyOutcome::Cancelled,
        };
        let (attached, cancelled) = match outcome {
            ReadyOutcome::Ready(ready) => (
                ready && gateway.is_attached() && gateway.generation() == generation,
                false,
            ),
            ReadyOutcome::Cancelled => (false, true),
        };
        if !attached {
            let error =
                HostError::Extension("extension host did not reach the running state".to_owned());
            let reason = if cancelled {
                "extension host start cancelled".to_owned()
            } else {
                format!("extension host start failed: {error}")
            };
            let hub_subscription = guard.hub_subscription.take();
            rollback_start(
                &gateway,
                &supervisor,
                &capability_host,
                hub_subscription,
                &shutdown_tx,
                &mut guard.tasks,
                &suppress_status,
                Some(reason),
            )
            .await;
            guard.armed = false;
            if cancelled {
                return Err(start_cancelled_error());
            }
            return Err(error);
        }

        let hub_subscription = guard
            .hub_subscription
            .take()
            .expect("hub listener is registered before the bridge is handed out");
        let tasks = std::mem::replace(&mut guard.tasks, JoinSet::new());
        guard.armed = false;
        requests_ready.store(true, Ordering::SeqCst);
        claim.activate();
        Ok(Arc::new(Self {
            supervisor: Mutex::new(Some(supervisor)),
            capability_host,
            gateway,
            hub,
            tasks: Mutex::new(tasks),
            hub_subscription: Mutex::new(Some(hub_subscription)),
            shutdown_tx,
            disposed,
            suppress_status,
            dispose_lock: tokio::sync::Mutex::new(()),
            dispose_completed: AtomicBool::new(false),
            terminal_status_emitted: AtomicBool::new(false),
            _claim: claim,
        }))
    }

    fn supervisor_handle(&self) -> Result<ExtensionSupervisor, SupervisorError> {
        lock(&self.supervisor).clone().ok_or_else(|| {
            SupervisorError::Unavailable("extension host bridge is disposed".to_owned())
        })
    }

    /// Gateway-visible status (`running(generation)` while attached, otherwise
    /// the most recently forwarded supervisor status).
    pub fn status(&self) -> ExtensionHostStatus {
        self.gateway.status()
    }

    /// Most recently attached gateway generation (0 before the first attach;
    /// the last generation is retained while detached).
    pub fn generation(&self) -> u32 {
        self.gateway.generation()
    }

    /// Buffered gateway logs (`{entries: [...], lastSeq: n}`).
    pub fn logs(&self, since_seq: Option<u64>) -> Result<Json, ExtensionHostError> {
        self.gateway.get_logs(since_seq)
    }

    /// Routes one `extension-host` hub request directly to the supervisor.
    pub async fn handle_hub_request(
        &self,
        method: &str,
        params: Json,
    ) -> Result<Json, SupervisorError> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(SupervisorError::Unavailable(
                "extension host bridge is disposed".to_owned(),
            ));
        }
        self.supervisor_handle()?
            .handle_hub_request(method, params)
            .await
    }

    /// Routes one `extension-host` hub notification directly to the supervisor.
    pub async fn handle_hub_notification(
        &self,
        method: &str,
        params: Json,
    ) -> Result<(), SupervisorError> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(SupervisorError::Unavailable(
                "extension host bridge is disposed".to_owned(),
            ));
        }
        self.supervisor_handle()?
            .handle_hub_notification(method, params)
            .await
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    pub fn gateway(&self) -> &Arc<HostExtensionHostGateway> {
        &self.gateway
    }

    pub fn hub(&self) -> &Arc<HostChannelHub> {
        &self.hub
    }

    /// Gracefully disposes the supervisor and tears down all listeners/tasks.
    /// Idempotent; concurrent callers wait for the first cleanup to finish, and
    /// afterwards the gateway reports stopped with `"extension host disposed"`
    /// exactly once.
    pub async fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        let _dispose_guard = self.dispose_lock.lock().await;
        if self.dispose_completed.load(Ordering::SeqCst) {
            return;
        }
        self.suppress_status.store(true, Ordering::SeqCst);
        // 1. Stop accepting new hub requests before signaling the supervisor.
        let subscription = {
            let mut guard = lock(&self.hub_subscription);
            guard.take()
        };
        drop(subscription);
        // 2. Graceful deactivate + bounded force kill inside the supervisor.
        if let Ok(supervisor) = self.supervisor_handle() {
            let _ = supervisor.dispose().await;
        }
        // 3. Let forwarding tasks drain (logs flush their final batch) and exit.
        let _ = self.shutdown_tx.send(true);
        let mut tasks = {
            let mut guard = lock(&self.tasks);
            std::mem::replace(&mut *guard, JoinSet::new())
        };
        let drained = tokio::time::timeout(TASK_SHUTDOWN_GRACE, async {
            while tasks.join_next().await.is_some() {}
        })
        .await
        .is_ok();
        if !drained {
            tasks.abort_all();
        }
        // 4. Drop remaining capability subscriptions and release the supervisor handle.
        self.capability_host.dispose();
        let stored_supervisor = lock(&self.supervisor).take();
        drop(stored_supervisor);
        // 5. Publish the final status once.
        if !self.terminal_status_emitted.swap(true, Ordering::SeqCst) {
            self.gateway.detach("extension host disposed");
        }
        self.dispose_completed.store(true, Ordering::SeqCst);
    }
}

impl Drop for ExtensionHostBridge {
    fn drop(&mut self) {
        if self.dispose_completed.load(Ordering::SeqCst) {
            return;
        }
        self.disposed.store(true, Ordering::SeqCst);
        self.suppress_status.store(true, Ordering::SeqCst);
        // Best-effort synchronous fallback when `dispose()` was not awaited (or
        // was cancelled): clearing the capability host and dropping the stored
        // supervisor handle sends `Shutdown` to the actor, which kills the child
        // process. Explicit `dispose().await` is still required for a graceful
        // deactivate within the exit path.
        let subscription = {
            let mut guard = lock(&self.hub_subscription);
            guard.take()
        };
        drop(subscription);
        let _ = self.shutdown_tx.send(true);
        {
            let mut guard = lock(&self.tasks);
            guard.abort_all();
        }
        self.capability_host.dispose();
        let stored_supervisor = lock(&self.supervisor).take();
        drop(stored_supervisor);
        if !self.terminal_status_emitted.swap(true, Ordering::SeqCst) {
            self.gateway.detach("extension host bridge dropped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use witcode_extensions::ExtensionOptions;
    use witcode_storage::paths::WitcodePaths;

    fn supervisor_status(
        state: SupervisorState,
        gen: u64,
        reason: Option<&str>,
    ) -> SupervisorStatus {
        SupervisorStatus {
            state,
            gen,
            reason: reason.map(ToOwned::to_owned),
        }
    }

    fn test_runtime(dir: &tempfile::TempDir) -> Arc<ExtensionRuntime> {
        ExtensionRuntime::new(ExtensionOptions::new(WitcodePaths::with_base_dir(
            dir.path().join("base"),
        )))
    }

    #[test]
    fn status_mapping_matches_d2_1_and_rejects_overflow() {
        assert_eq!(
            map_status_action(&supervisor_status(SupervisorState::Running, 2, None), false),
            StatusAction::Attach(2)
        );
        assert_eq!(
            map_status_action(
                &supervisor_status(SupervisorState::Starting, 1, None),
                false
            ),
            StatusAction::Report(ExtensionHostStatus {
                state: ExtensionHostState::Starting,
                gen: 1,
                reason: None,
            })
        );
        assert_eq!(
            map_status_action(
                &supervisor_status(SupervisorState::Restarting, 1, Some("crashed (code=3)")),
                true
            ),
            StatusAction::Report(ExtensionHostStatus {
                state: ExtensionHostState::Restarting,
                gen: 1,
                reason: Some("crashed (code=3)".to_owned()),
            })
        );
        assert_eq!(
            map_status_action(
                &supervisor_status(
                    SupervisorState::Stopped,
                    2,
                    Some("crashed (code=3); crash budget exhausted; not restarting")
                ),
                true
            ),
            StatusAction::Detach {
                reason: "crashed (code=3); crash budget exhausted; not restarting".to_owned(),
            }
        );
        assert_eq!(
            map_status_action(&supervisor_status(SupervisorState::Stopped, 2, None), true),
            StatusAction::Detach {
                reason: String::new(),
            }
        );
        assert_eq!(
            map_status_action(
                &supervisor_status(SupervisorState::Stopped, 2, Some("budget")),
                false
            ),
            StatusAction::Report(ExtensionHostStatus {
                state: ExtensionHostState::Stopped,
                gen: 2,
                reason: Some("budget".to_owned()),
            })
        );

        let overflow = u64::from(u32::MAX) + 1;
        assert_eq!(
            map_status_action(
                &supervisor_status(SupervisorState::Running, overflow, None),
                false
            ),
            StatusAction::GenerationOverflow
        );
        assert_eq!(
            map_status_action(
                &supervisor_status(SupervisorState::Stopped, overflow, Some("x")),
                true
            ),
            StatusAction::GenerationOverflow
        );
    }

    #[test]
    fn applying_forwarded_status_sequence_updates_gateway_and_emits_events() {
        let hub = Arc::new(
            HostChannelHub::new("extension-host").with_timeout(Duration::from_millis(100)),
        );
        let gateway = HostExtensionHostGateway::new(hub);
        let recorded = Arc::new(Mutex::new(Vec::<ExtensionHostStatus>::new()));
        let sink = Arc::clone(&recorded);
        let _subscription = gateway.subscribe_status(Arc::new(move |status| {
            sink.lock().unwrap().push(status);
        }));

        assert_eq!(
            apply_supervisor_status(
                &gateway,
                &supervisor_status(SupervisorState::Starting, 1, None)
            ),
            None
        );
        assert_eq!(gateway.status().state, ExtensionHostState::Starting);
        assert_eq!(
            apply_supervisor_status(
                &gateway,
                &supervisor_status(SupervisorState::Running, 1, None)
            ),
            Some(1)
        );
        assert!(gateway.is_attached());
        // A duplicate Running(1) is ignored without emitting another status event.
        let events_before = recorded.lock().unwrap().len();
        assert_eq!(
            apply_supervisor_status(
                &gateway,
                &supervisor_status(SupervisorState::Running, 1, None)
            ),
            Some(1)
        );
        assert_eq!(recorded.lock().unwrap().len(), events_before);

        assert_eq!(
            apply_supervisor_status(
                &gateway,
                &supervisor_status(SupervisorState::Restarting, 1, Some("crashed (code=9)"))
            ),
            None
        );
        assert!(gateway.is_attached());
        assert_eq!(gateway.status(), ExtensionHostStatus::running(1));

        assert_eq!(
            apply_supervisor_status(
                &gateway,
                &supervisor_status(SupervisorState::Starting, 2, None)
            ),
            None
        );
        assert_eq!(
            apply_supervisor_status(
                &gateway,
                &supervisor_status(SupervisorState::Running, 2, None)
            ),
            Some(2)
        );
        assert_eq!(gateway.status(), ExtensionHostStatus::running(2));

        // Stopped while attached detaches with the supervisor reason.
        assert_eq!(
            apply_supervisor_status(
                &gateway,
                &supervisor_status(
                    SupervisorState::Stopped,
                    2,
                    Some("crashed (code=9); crash budget exhausted; not restarting")
                )
            ),
            None
        );
        assert!(!gateway.is_attached());
        assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
        assert!(gateway
            .status()
            .reason
            .unwrap()
            .contains("crash budget exhausted"));

        // Stopped while detached is reported via last_status.
        apply_supervisor_status(
            &gateway,
            &supervisor_status(SupervisorState::Stopped, 3, Some("manual stop")),
        );
        assert_eq!(gateway.status().gen, 3);
        assert_eq!(gateway.status().reason.as_deref(), Some("manual stop"));

        let states: Vec<(ExtensionHostState, u32)> = recorded
            .lock()
            .unwrap()
            .iter()
            .map(|status| (status.state, status.gen))
            .collect();
        assert_eq!(
            states,
            vec![
                (ExtensionHostState::Starting, 1),
                (ExtensionHostState::Running, 1),
                (ExtensionHostState::Restarting, 1),
                (ExtensionHostState::Starting, 2),
                (ExtensionHostState::Running, 2),
                (ExtensionHostState::Stopped, 2),
                (ExtensionHostState::Stopped, 3),
            ]
        );
    }

    #[test]
    fn log_batcher_dedupes_sequences_and_flushes_batches() {
        let mut batcher = LogBatcher::new(2);
        let entry = |seq: u64, message: &str| ExtensionLogEntry {
            seq,
            ts: 1_700_000_000_000 + seq,
            level: witcode_extension_supervisor::ExtensionLogLevel::Info,
            gen: 1,
            plugin_id: Some("demo".to_owned()),
            message: message.to_owned(),
        };

        assert!(batcher.push(entry(1, "one")).is_none());
        // Duplicate and out-of-order sequences are dropped.
        assert!(batcher.push(entry(1, "one-again")).is_none());
        let batch = batcher.push(entry(2, "two")).expect("full batch");
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0]["seq"], 1);
        assert_eq!(batch[0]["message"], "one");
        assert_eq!(batch[0]["pluginId"], "demo");
        assert_eq!(batch[1]["seq"], 2);
        assert!(batcher.push(entry(2, "two-again")).is_none());
        assert!(batcher.flush().is_none());

        assert!(batcher.push(entry(4, "four")).is_none());
        let tail = batcher.flush().expect("flush remaining");
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0]["seq"], 4);
    }

    #[test]
    fn config_preflight_validates_enabled_node_and_runtime_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut disabled = ExtensionHostBridgeConfig {
            enabled: false,
            ..ExtensionHostBridgeConfig::default()
        };
        let error = disabled.build_supervisor_config().expect_err("disabled");
        assert!(matches!(error, HostError::Configuration(_)));
        assert!(error.to_string().contains("disabled"));
        disabled.enabled = true;

        let missing_node = ExtensionHostBridgeConfig {
            node_binary: Some(dir.path().join("no-such-node-binary")),
            runtime_dir: Some(dir.path().join("runtime")),
            ..ExtensionHostBridgeConfig::default()
        };
        let error = missing_node
            .build_supervisor_config()
            .expect_err("missing node");
        assert!(matches!(error, HostError::Configuration(_)));
        assert!(error.to_string().to_lowercase().contains("node"));

        let not_a_dir = dir.path().join("runtime-file");
        std::fs::write(&not_a_dir, "x").expect("write probe file");
        let bad_runtime = ExtensionHostBridgeConfig {
            runtime_dir: Some(not_a_dir),
            ..ExtensionHostBridgeConfig::default()
        };
        let error = bad_runtime
            .build_supervisor_config()
            .expect_err("unwritable runtime dir");
        assert!(matches!(error, HostError::Configuration(_)));
        assert!(error.to_string().contains("runtime directory"));

        let ok_config = ExtensionHostBridgeConfig {
            runtime_dir: Some(dir.path().join("ok-runtime")),
            request_timeout: Some(Duration::from_secs(3)),
            init_timeout: Some(Duration::from_secs(4)),
            dispose_timeout: Some(Duration::from_millis(250)),
            probe_interval: Some(Duration::from_secs(7)),
            probe_max_misses: Some(2),
            crash_window: Some(Duration::from_secs(30)),
            restart_backoff: Some(vec![Duration::from_millis(10), Duration::from_millis(20)]),
            ..ExtensionHostBridgeConfig::default()
        };
        let config = ok_config
            .build_supervisor_config()
            .expect("valid config resolves node from PATH");
        assert_eq!(config.request_timeout, Duration::from_secs(3));
        assert_eq!(config.init_timeout, Duration::from_secs(4));
        assert_eq!(config.dispose_timeout, Duration::from_millis(250));
        assert_eq!(config.probe_interval, Duration::from_secs(7));
        assert_eq!(config.probe_max_misses, 2);
        assert_eq!(config.crash_window, Duration::from_secs(30));
        assert_eq!(config.restart_backoff.len(), 2);
        assert!(ok_config.runtime_dir.as_ref().unwrap().is_dir());
    }

    #[tokio::test]
    async fn start_failures_leave_gateway_detached_and_no_hub_listener() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = test_runtime(&dir);
        let hub = Arc::new(
            HostChannelHub::new("extension-host").with_timeout(Duration::from_millis(100)),
        );
        let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));

        let cases = [
            ExtensionHostBridgeConfig {
                enabled: false,
                ..ExtensionHostBridgeConfig::default()
            },
            ExtensionHostBridgeConfig {
                node_binary: Some(dir.path().join("no-such-node-binary")),
                runtime_dir: Some(dir.path().join("runtime-node")),
                ..ExtensionHostBridgeConfig::default()
            },
            ExtensionHostBridgeConfig {
                runtime_dir: Some({
                    let file = dir.path().join("runtime-not-dir");
                    std::fs::write(&file, "x").expect("write file");
                    file
                }),
                ..ExtensionHostBridgeConfig::default()
            },
        ];
        for config in cases {
            let error = ExtensionHostBridge::start(
                config.clone(),
                Arc::clone(&runtime),
                Arc::clone(&gateway),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("start must fail for {config:?}"));
            assert!(
                matches!(error, HostError::Configuration(_)),
                "unexpected: {error:?}"
            );
            assert!(!gateway.is_attached());
            assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
            assert!(gateway
                .status()
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("extension host start failed"));
            assert_eq!(
                hub.listener_count(),
                0,
                "failed start must drop hub listener"
            );
        }
    }

    #[test]
    fn mask_proxy_url_and_debug_redaction_hide_credentials() {
        assert_eq!(
            mask_proxy_url("http://user:secret@proxy.local:8080/path?x=1"),
            "http://***@proxy.local:8080/path?x=1"
        );
        assert_eq!(
            mask_proxy_url("http://user:secret@host:8080"),
            "http://***@host:8080"
        );
        assert_eq!(mask_proxy_url("http://host:8080"), "http://host:8080");
        assert_eq!(mask_proxy_url("user:secret@host:8080"), "***@host:8080");

        let config = ExtensionHostBridgeConfig {
            network: NetworkSettings {
                http_proxy: Some("http://user:supersecret@proxy.local:8080".to_owned()),
                https_proxy: Some("http://other:topsecret@proxy.local:8443".to_owned()),
                no_proxy: Some("localhost".to_owned()),
                node_extra_ca_certs: None,
            },
            ..ExtensionHostBridgeConfig::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("supersecret"), "{debug}");
        assert!(!debug.contains("topsecret"), "{debug}");
        assert!(debug.contains("http://***@proxy.local:8080"), "{debug}");
        assert!(debug.contains("http://***@proxy.local:8443"), "{debug}");
    }

    #[test]
    fn redact_proxy_credentials_in_text_masks_only_userinfo() {
        assert_eq!(
            redact_proxy_credentials_in_text("plain log line"),
            "plain log line"
        );
        assert_eq!(
            redact_proxy_credentials_in_text(
                "http://user:secret@proxy.local:8080/path https://other:pw@proxy.local:8443 tail"
            ),
            "http://***@proxy.local:8080/path https://***@proxy.local:8443 tail"
        );
        assert_eq!(
            redact_proxy_credentials_in_text("http://proxy.local:8080 no credentials"),
            "http://proxy.local:8080 no credentials"
        );
    }

    #[test]
    fn build_supervisor_config_validates_network_with_canonical_parser() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = || ExtensionHostBridgeConfig {
            runtime_dir: Some(dir.path().join("runtime")),
            ..ExtensionHostBridgeConfig::default()
        };

        for invalid in [
            "ftp://127.0.0.1:21",
            "http://proxy.local:8080/path",
            "http://proxy.local:8080?x=1",
            "::::",
            "http://user:supersecret@proxy.local:not-a-port",
        ] {
            let config = ExtensionHostBridgeConfig {
                network: NetworkSettings {
                    http_proxy: Some(invalid.to_owned()),
                    https_proxy: Some(invalid.to_owned()),
                    ..NetworkSettings::default()
                },
                ..base()
            };
            let error = config
                .build_supervisor_config()
                .expect_err("invalid proxy URL must fail closed");
            assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
            assert!(error.to_string().contains("network settings"), "{error}");
            assert!(!error.to_string().contains("supersecret"), "{error}");
        }

        let invalid_https = ExtensionHostBridgeConfig {
            network: NetworkSettings {
                http_proxy: Some("127.0.0.1:7890".to_owned()),
                https_proxy: Some("ftp://127.0.0.1:21".to_owned()),
                ..NetworkSettings::default()
            },
            ..base()
        };
        let error = invalid_https
            .build_supervisor_config()
            .expect_err("invalid https proxy must fail closed");
        assert!(error.to_string().contains("network settings"), "{error}");

        let invalid_no_proxy = ExtensionHostBridgeConfig {
            network: NetworkSettings {
                no_proxy: Some("bad@@token".to_owned()),
                ..NetworkSettings::default()
            },
            ..base()
        };
        let error = invalid_no_proxy
            .build_supervisor_config()
            .expect_err("invalid no_proxy must fail closed");
        assert!(error.to_string().contains("httpProxyNoProxy"), "{error}");

        let config = ExtensionHostBridgeConfig {
            network: NetworkSettings {
                http_proxy: Some(" 127.0.0.1:7890 ".to_owned()),
                https_proxy: Some("127.0.0.1:7890".to_owned()),
                no_proxy: Some(" localhost,127.0.0.1 ".to_owned()),
                node_extra_ca_certs: Some(PathBuf::from("~/certs/ca.pem")),
            },
            ..base()
        };
        let supervisor_config = config
            .build_supervisor_config()
            .expect("valid network settings");
        assert_eq!(
            supervisor_config.network.http_proxy.as_deref(),
            Some("127.0.0.1:7890")
        );
        assert_eq!(
            supervisor_config.network.https_proxy.as_deref(),
            Some("127.0.0.1:7890")
        );
        assert_eq!(
            supervisor_config.network.no_proxy.as_deref(),
            Some("localhost,127.0.0.1")
        );
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .expect("home directory for ~ expansion");
        assert_eq!(
            supervisor_config.network.node_extra_ca_certs.as_deref(),
            Some(PathBuf::from(home).join("certs/ca.pem").as_path())
        );
    }

    #[test]
    fn empty_node_binary_error_includes_configuration_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_dir = dir.path().join("runtime");
        let config = ExtensionHostBridgeConfig {
            node_binary: Some(PathBuf::from("   ")),
            runtime_dir: Some(runtime_dir.clone()),
            ..ExtensionHostBridgeConfig::default()
        };
        let error = config
            .build_supervisor_config()
            .expect_err("blank node path must fail");
        let text = error.to_string();
        assert!(text.contains("Node.js runtime is not available"), "{text}");
        assert!(text.to_ascii_lowercase().contains("empty"), "{text}");
        assert!(text.contains("WITCODE_NODE_BINARY"), "{text}");
        assert!(
            !runtime_dir.exists(),
            "preflight must not create runtime dir"
        );
    }

    #[test]
    fn log_batcher_offsets_sequences_and_redacts_proxy_credentials() {
        let entry = |seq: u64, message: &str| ExtensionLogEntry {
            seq,
            ts: 1_700_000_000_000 + seq,
            level: witcode_extension_supervisor::ExtensionLogLevel::Info,
            gen: 1,
            plugin_id: Some("demo".to_owned()),
            message: message.to_owned(),
        };
        let mut batcher = LogBatcher::with_seq_offset(10, 100);
        assert!(batcher
            .push(entry(
                1,
                "request via http://user:supersecret@proxy.local:8080/path ok"
            ))
            .is_none());
        assert_eq!(batcher.last_input_seq(), 1);
        let batch = batcher.flush().expect("flushed entry");
        assert_eq!(batch[0]["seq"], 101);
        let message = batch[0]["message"].as_str().expect("message");
        assert_eq!(message, "request via http://***@proxy.local:8080/path ok");
        assert!(!message.contains("supersecret"));
    }

    #[tokio::test]
    async fn hub_requests_are_rejected_until_requests_are_ready() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = test_runtime(&dir);
        let hub = Arc::new(
            HostChannelHub::new("extension-host").with_timeout(Duration::from_millis(100)),
        );
        let supervisor_config = ExtensionHostBridgeConfig {
            runtime_dir: Some(dir.path().join("runtime")),
            ..ExtensionHostBridgeConfig::default()
        }
        .build_supervisor_config()
        .expect("supervisor config");
        let capability_host = Arc::new(HostCapabilityHost::new(runtime));
        let supervisor =
            ExtensionSupervisor::new(supervisor_config, capability_host).expect("supervisor");
        let disposed = Arc::new(AtomicBool::new(false));
        let requests_ready = Arc::new(AtomicBool::new(false));
        let subscription = register_hub_bridge(
            &hub,
            &supervisor,
            &tokio::runtime::Handle::current(),
            &disposed,
            &requests_ready,
        );

        let error = hub
            .request_sync("extension.reload", json!({}))
            .expect_err("request before ready must fail fast");
        assert_eq!(error.code, "host-unavailable");
        assert!(
            error.message.contains("extension host is starting"),
            "{error}"
        );

        requests_ready.store(true, Ordering::SeqCst);
        disposed.store(true, Ordering::SeqCst);
        let error = hub
            .request_sync("extension.reload", json!({}))
            .expect_err("disposed bridge rejects requests");
        assert_eq!(error.code, "disposed");
        drop(subscription);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_start_rolls_back_kills_child_and_releases_runtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hub =
            Arc::new(HostChannelHub::new("extension-host").with_timeout(Duration::from_secs(2)));
        let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
        let runtime = test_runtime(&dir);
        let weak_runtime = Arc::downgrade(&runtime);
        let config = ExtensionHostBridgeConfig {
            runtime_dir: Some(dir.path().join("runtime")),
            request_timeout: Some(Duration::from_secs(3)),
            init_timeout: Some(Duration::from_secs(10)),
            dispose_timeout: Some(Duration::from_millis(600)),
            ..ExtensionHostBridgeConfig::default()
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let gateway_for_start = Arc::clone(&gateway);
        let task = tokio::spawn(async move {
            ExtensionHostBridge::start_internal(config, runtime, gateway_for_start, Some(cancel_rx))
                .await
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while hub.listener_count() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "hub listener was never registered"
            );
            tokio::task::yield_now().await;
        }
        cancel_tx.send(true).expect("send cancellation");
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("cancelled start timed out")
            .expect("join start task");
        let error = result.expect_err("cancelled start must fail");
        assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
        assert!(error.to_string().contains("cancelled"), "{error}");

        assert_eq!(hub.listener_count(), 0);
        assert!(!gateway.is_attached());
        assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
        assert!(
            gateway
                .status()
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("cancelled"),
            "{:?}",
            gateway.status()
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while weak_runtime.upgrade().is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "capability host / runtime was not released after cancelled start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborted_start_future_cleans_up_through_start_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hub =
            Arc::new(HostChannelHub::new("extension-host").with_timeout(Duration::from_secs(2)));
        let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
        let runtime = test_runtime(&dir);
        let weak_runtime = Arc::downgrade(&runtime);
        let config = ExtensionHostBridgeConfig {
            runtime_dir: Some(dir.path().join("runtime")),
            request_timeout: Some(Duration::from_secs(3)),
            init_timeout: Some(Duration::from_secs(10)),
            dispose_timeout: Some(Duration::from_millis(600)),
            ..ExtensionHostBridgeConfig::default()
        };
        let gateway_for_start = Arc::clone(&gateway);
        let task = tokio::spawn(async move {
            ExtensionHostBridge::start_internal(config, runtime, gateway_for_start, None).await
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while hub.listener_count() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "hub listener was never registered"
            );
            tokio::task::yield_now().await;
        }
        task.abort();
        let join = task.await;
        assert!(join.is_err(), "aborted start task must report cancellation");
        assert!(join.unwrap_err().is_cancelled());

        assert_eq!(hub.listener_count(), 0);
        assert!(!gateway.is_attached());
        assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
        assert!(
            gateway
                .status()
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("cancelled"),
            "{:?}",
            gateway.status()
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while weak_runtime.upgrade().is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "capability host / runtime was not released after aborting the start future"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
