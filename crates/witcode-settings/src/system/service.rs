//! Native port of upstream `systemService.ts`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use url::Url;
use witcode_rpc::Error;
use witcode_storage::paths::{
    current_platform_node_name, system_home_dir, WitcodeEnv, WitcodePaths,
};

use crate::error::{path_string, ServiceResult};
use crate::proxy::{
    build_http_client, is_loopback_url, load_proxy_settings_from_files, ProxyConfigError,
    ProxySettings,
};
use crate::system::shells::{
    list_integrated_terminal_shell_options, GitBashDiscoveryOverrides,
    IntegratedTerminalShellOption,
};
use crate::wire::{json_f64, json_integer};

const DEFAULT_PROBE_TIMEOUT_MS: u64 = 800;
const DEFAULT_PROBE_ATTEMPTS: u32 = 2;
const MAX_PROBE_ATTEMPTS: u32 = 3;
const DEFAULT_PROBE_PORT: u16 = 22;

/// `ISystemService.info` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SystemInfo {
    pub homedir: String,
    pub platform: String,
}

/// Parameters passed to an injectable TCP probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpProbeParams {
    pub host: String,
    pub port: u16,
    pub timeout_ms: u64,
}

/// Parameters passed to an injectable service probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceProbeParams {
    pub url: String,
    pub timeout_ms: u64,
    pub token: Option<String>,
}

/// Result of a successful service probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceProbeResult {
    pub latency_ms: i64,
    pub marker: Option<String>,
}

pub type TcpProbeFn = Arc<
    dyn Fn(TcpProbeParams) -> Pin<Box<dyn Future<Output = Result<i64, String>> + Send>>
        + Send
        + Sync,
>;

pub type ServiceProbeFn = Arc<
    dyn Fn(
            ServiceProbeParams,
        ) -> Pin<Box<dyn Future<Output = Result<ServiceProbeResult, String>> + Send>>
        + Send
        + Sync,
>;

pub type NowMsFn = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Options for [`SystemService`] (upstream `CreateSystemServiceOptions`).
#[derive(Clone)]
pub struct SystemServiceOptions {
    pub env: WitcodeEnv,
    pub platform: String,
    pub git_bash_discovery: GitBashDiscoveryOverrides,
    pub tcp_probe: Option<TcpProbeFn>,
    pub service_probe: Option<ServiceProbeFn>,
    pub now_ms: Option<NowMsFn>,
    /// Proxy settings for HTTP service probes. `None` probes directly;
    /// `Some(Err(..))` fails every HTTP service probe closed instead of
    /// silently connecting directly. `from_paths` loads the persisted
    /// `setting.json` proxy fields.
    pub proxy_settings: Option<Result<ProxySettings, ProxyConfigError>>,
}

impl SystemServiceOptions {
    pub fn new(env: WitcodeEnv, platform: impl Into<String>) -> Self {
        Self {
            env,
            platform: platform.into(),
            git_bash_discovery: GitBashDiscoveryOverrides::default(),
            tcp_probe: None,
            service_probe: None,
            now_ms: None,
            proxy_settings: None,
        }
    }

    pub fn from_paths(paths: &WitcodePaths) -> Self {
        let mut options = Self::new(paths.env().clone(), current_platform_node_name());
        options.proxy_settings = Some(load_proxy_settings_from_files(
            &paths.setting_file(),
            &paths.bootstrap_setting_file(),
        ));
        options
    }
}

impl Default for SystemServiceOptions {
    fn default() -> Self {
        Self::new(WitcodeEnv::from_process(), current_platform_node_name())
    }
}

/// `IntranetProbeTcpTargetResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntranetProbeTcpTargetResult {
    pub target_id: String,
    pub kind: &'static str,
    pub host: String,
    pub port: u16,
    pub reachable: bool,
    pub attempt_count: u32,
    pub latency_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `IntranetProbeServiceTargetResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntranetProbeServiceTargetResult {
    pub target_id: String,
    pub kind: &'static str,
    pub url: String,
    pub reachable: bool,
    pub attempt_count: u32,
    pub latency_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `IntranetProbeTargetResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum IntranetProbeTargetResult {
    Tcp(IntranetProbeTcpTargetResult),
    Service(IntranetProbeServiceTargetResult),
}

/// `IntranetProbeResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntranetProbeResult {
    pub is_intranet: bool,
    pub reached_target_count: u32,
    pub required_success_count: u32,
    pub total_targets: usize,
    pub checked_at: i64,
    pub strategy: String,
    pub results: Vec<IntranetProbeTargetResult>,
}

enum NormalizedTarget {
    Tcp {
        target_id: String,
        host: String,
        port: u16,
        timeout_ms: u64,
    },
    Service {
        target_id: String,
        url: String,
        expected_marker: Option<String>,
        token: Option<String>,
        timeout_ms: u64,
    },
}

fn normalize_probe_attempts(value: Option<&Value>) -> u32 {
    match value.and_then(json_f64) {
        Some(number) if number.is_finite() => {
            let floored = number.floor();
            if floored < 1.0 {
                1
            } else if floored > MAX_PROBE_ATTEMPTS as f64 {
                MAX_PROBE_ATTEMPTS
            } else {
                floored as u32
            }
        }
        _ => DEFAULT_PROBE_ATTEMPTS,
    }
}

fn normalize_required_success_count(value: Option<&Value>, total_targets: usize) -> u32 {
    if total_targets == 0 {
        return 1;
    }
    match value.and_then(json_f64) {
        Some(number) if number.is_finite() => {
            let floored = number.floor();
            if floored < 1.0 {
                1
            } else if floored > total_targets as f64 {
                total_targets as u32
            } else {
                floored as u32
            }
        }
        _ => 1,
    }
}

fn normalize_probe_timeout(value: Option<&Value>) -> u64 {
    match value.and_then(json_f64) {
        Some(number) if number.is_finite() => {
            let floored = number.floor();
            if floored < 100.0 {
                100
            } else if floored > 10_000.0 {
                10_000
            } else {
                floored as u64
            }
        }
        _ => DEFAULT_PROBE_TIMEOUT_MS,
    }
}

fn optional_trimmed_string(object: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match object.get(key) {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn normalize_probe_target(target: &Value) -> Result<Option<NormalizedTarget>, Error> {
    let object = target
        .as_object()
        .ok_or_else(|| Error::new("Invalid probe target: expected object"))?;
    let is_service = matches!(object.get("kind"), Some(Value::String(kind)) if kind == "service");
    if is_service {
        let url_text = match object.get("url") {
            Some(Value::String(text)) => text.trim().to_string(),
            _ => return Err(Error::new("Invalid probe target: url must be a string")),
        };
        if url_text.is_empty() {
            return Ok(None);
        }
        let Ok(parsed_url) = Url::parse(&url_text) else {
            return Ok(None);
        };
        if parsed_url.scheme() != "http" && parsed_url.scheme() != "https" {
            return Ok(None);
        }
        let url = parsed_url.to_string();
        let target_id = optional_trimmed_string(object, "id").unwrap_or_else(|| url.clone());
        let expected_marker = optional_trimmed_string(object, "expectedMarker");
        let token = optional_trimmed_string(object, "token");
        let timeout_ms = normalize_probe_timeout(object.get("timeoutMs"));
        return Ok(Some(NormalizedTarget::Service {
            target_id,
            url,
            expected_marker,
            token,
            timeout_ms,
        }));
    }

    let host = match object.get("host") {
        Some(Value::String(text)) => text.trim().to_string(),
        _ => return Err(Error::new("Invalid probe target: host must be a string")),
    };
    if host.is_empty() {
        return Ok(None);
    }
    let port = match object.get("port").and_then(json_integer) {
        Some(port) if (1..=65535).contains(&port) => port as u16,
        _ => DEFAULT_PROBE_PORT,
    };
    let target_id =
        optional_trimmed_string(object, "id").unwrap_or_else(|| format!("{host}:{port}"));
    let timeout_ms = normalize_probe_timeout(object.get("timeoutMs"));
    Ok(Some(NormalizedTarget::Tcp {
        target_id,
        host,
        port,
        timeout_ms,
    }))
}

struct ProbeServiceResponse {
    ok: bool,
    marker: Option<String>,
}

fn parse_probe_service_response(payload: &Value) -> Result<ProbeServiceResponse, String> {
    match payload {
        Value::Object(object) => {
            let ok = match object.get("ok") {
                Some(Value::Bool(inner)) => *inner,
                _ => return Err("invalid service response: missing ok".to_string()),
            };
            let marker = match object.get("marker") {
                None => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => {
                    return Err("invalid service response: marker must be string".to_string())
                }
            };
            Ok(ProbeServiceResponse { ok, marker })
        }
        // JS arrays pass `typeof === "object"` but have no `ok` property.
        Value::Array(_) => Err("invalid service response: missing ok".to_string()),
        _ => Err("invalid service response".to_string()),
    }
}

async fn default_tcp_probe(params: TcpProbeParams) -> Result<i64, String> {
    let started = Instant::now();
    let timeout = Duration::from_millis(params.timeout_ms);
    match tokio::time::timeout(
        timeout,
        tokio::net::TcpStream::connect((params.host.as_str(), params.port)),
    )
    .await
    {
        Err(_) => Err(format!("timeout({}ms)", params.timeout_ms)),
        Ok(Err(error)) => Err(error.to_string()),
        Ok(Ok(stream)) => {
            drop(stream);
            let elapsed = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
            Ok(elapsed.max(0))
        }
    }
}

async fn default_service_probe(
    params: ServiceProbeParams,
    proxy_settings: Option<Result<ProxySettings, ProxyConfigError>>,
) -> Result<ServiceProbeResult, String> {
    let started = Instant::now();
    let target_url =
        Url::parse(&params.url).map_err(|error| format!("invalid probe URL: {error}"))?;
    let settings = match proxy_settings {
        Some(Ok(settings)) => settings,
        Some(Err(error)) => return Err(format!("proxy configuration error: {error}")),
        None => ProxySettings::none(),
    };
    // Consistency with other outbound clients: respect `httpProxy`,
    // `httpProxyNoProxy` and the custom CA, fail closed on invalid settings,
    // and never route loopback probes through the proxy.
    let effective = if is_loopback_url(&target_url) {
        settings.direct_only()
    } else {
        settings
    };
    let client = build_http_client(&effective, true, |builder| {
        builder.timeout(Duration::from_millis(params.timeout_ms))
    })
    .map_err(|error| format!("proxy configuration error: {error}"))?;
    let mut request = client.get(&params.url);
    if let Some(token) = &params.token {
        request = request.header("x-witcode-intranet-token", token.as_str());
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            return Err(format!("timeout({}ms)", params.timeout_ms));
        }
        Err(error) => return Err(error.to_string()),
    };
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let payload = match response.json::<Value>().await {
        Ok(payload) => payload,
        Err(error) if error.is_timeout() => {
            return Err(format!("timeout({}ms)", params.timeout_ms));
        }
        Err(error) => return Err(error.to_string()),
    };
    let body = parse_probe_service_response(&payload)?;
    if !body.ok {
        return Err("service returned ok=false".to_string());
    }
    let elapsed = (started.elapsed().as_millis().min(i64::MAX as u128) as i64).max(0);
    Ok(ServiceProbeResult {
        latency_ms: elapsed,
        marker: body.marker,
    })
}

/// Native implementation of upstream `ISystemService`.
pub struct SystemService {
    env: WitcodeEnv,
    platform: String,
    git_bash_discovery: GitBashDiscoveryOverrides,
    tcp_probe: TcpProbeFn,
    service_probe: ServiceProbeFn,
    now_ms: NowMsFn,
}

impl SystemService {
    pub fn new(options: SystemServiceOptions) -> Self {
        let tcp_probe = options
            .tcp_probe
            .unwrap_or_else(|| Arc::new(|params| Box::pin(default_tcp_probe(params))));
        let proxy_settings = options.proxy_settings;
        let service_probe = options.service_probe.unwrap_or_else(|| {
            let proxy_settings = proxy_settings.clone();
            Arc::new(move |params| {
                let proxy_settings = proxy_settings.clone();
                Box::pin(default_service_probe(params, proxy_settings))
            })
        });
        let now_ms = options
            .now_ms
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
        Self {
            env: options.env,
            platform: options.platform,
            git_bash_discovery: options.git_bash_discovery,
            tcp_probe,
            service_probe,
            now_ms,
        }
    }

    pub fn platform(&self) -> &str {
        &self.platform
    }

    pub async fn info(&self) -> ServiceResult<SystemInfo> {
        // Upstream info() intentionally ignores injected env/platform and reports
        // the real os.homedir() / process.platform.
        let homedir = system_home_dir()
            .map(|path| path_string(&path))
            .unwrap_or_default();
        Ok(SystemInfo {
            homedir,
            platform: current_platform_node_name().to_string(),
        })
    }

    pub async fn list_integrated_terminal_shells(
        &self,
    ) -> ServiceResult<Vec<IntegratedTerminalShellOption>> {
        Ok(list_integrated_terminal_shell_options(
            &self.env,
            &self.platform,
            &self.git_bash_discovery,
        )
        .await)
    }

    pub async fn probe_intranet(&self, request: &Value) -> ServiceResult<IntranetProbeResult> {
        let request_object = request
            .as_object()
            .ok_or_else(|| Error::new("Invalid intranet probe request: expected object"))?;
        let targets_value = request_object
            .get("targets")
            .ok_or_else(|| Error::new("Invalid intranet probe request: targets is required"))?;
        let targets_array = targets_value.as_array().ok_or_else(|| {
            Error::new("Invalid intranet probe request: targets must be an array")
        })?;
        let mut normalized_targets: Vec<NormalizedTarget> = Vec::new();
        for target in targets_array {
            if let Some(normalized) = normalize_probe_target(target)? {
                normalized_targets.push(normalized);
            }
        }
        let attempts = normalize_probe_attempts(request_object.get("attempts"));
        let total_targets = normalized_targets.len();
        let required_success_count = normalize_required_success_count(
            request_object.get("requiredSuccessCount"),
            total_targets,
        );

        let futures = normalized_targets.iter().map(|target| async move {
            match target {
                NormalizedTarget::Tcp {
                    target_id,
                    host,
                    port,
                    timeout_ms,
                } => {
                    self.run_tcp_probe(target_id, host, *port, *timeout_ms, attempts)
                        .await
                }
                NormalizedTarget::Service {
                    target_id,
                    url,
                    expected_marker,
                    token,
                    timeout_ms,
                } => {
                    self.run_service_probe(
                        target_id,
                        url,
                        expected_marker.as_deref(),
                        token.clone(),
                        *timeout_ms,
                        attempts,
                    )
                    .await
                }
            }
        });
        let results: Vec<IntranetProbeTargetResult> = futures_util::future::join_all(futures).await;
        let reached_target_count = results
            .iter()
            .filter(|result| match result {
                IntranetProbeTargetResult::Tcp(tcp) => tcp.reachable,
                IntranetProbeTargetResult::Service(service) => service.reachable,
            })
            .count() as u32;
        let strategy = if normalized_targets
            .iter()
            .all(|target| matches!(target, NormalizedTarget::Tcp { .. }))
        {
            "tcp-connect"
        } else if normalized_targets
            .iter()
            .all(|target| matches!(target, NormalizedTarget::Service { .. }))
        {
            "service-http"
        } else {
            "mixed"
        };
        Ok(IntranetProbeResult {
            is_intranet: total_targets > 0 && reached_target_count >= required_success_count,
            reached_target_count,
            required_success_count,
            total_targets,
            checked_at: (self.now_ms)(),
            strategy: strategy.to_string(),
            results,
        })
    }

    async fn run_tcp_probe(
        &self,
        target_id: &str,
        host: &str,
        port: u16,
        timeout_ms: u64,
        attempts: u32,
    ) -> IntranetProbeTargetResult {
        let mut last_error = String::new();
        for attempt in 1..=attempts {
            let params = TcpProbeParams {
                host: host.to_string(),
                port,
                timeout_ms,
            };
            match (self.tcp_probe)(params).await {
                Ok(latency_ms) => {
                    return IntranetProbeTargetResult::Tcp(IntranetProbeTcpTargetResult {
                        target_id: target_id.to_string(),
                        kind: "tcp",
                        host: host.to_string(),
                        port,
                        reachable: true,
                        attempt_count: attempt,
                        latency_ms: Some(latency_ms),
                        error: None,
                    });
                }
                Err(error) => last_error = error,
            }
        }
        IntranetProbeTargetResult::Tcp(IntranetProbeTcpTargetResult {
            target_id: target_id.to_string(),
            kind: "tcp",
            host: host.to_string(),
            port,
            reachable: false,
            attempt_count: attempts,
            latency_ms: None,
            error: Some(if last_error.is_empty() {
                "probe failed".to_string()
            } else {
                last_error
            }),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_service_probe(
        &self,
        target_id: &str,
        url: &str,
        expected_marker: Option<&str>,
        token: Option<String>,
        timeout_ms: u64,
        attempts: u32,
    ) -> IntranetProbeTargetResult {
        let mut last_error = String::new();
        for attempt in 1..=attempts {
            let params = ServiceProbeParams {
                url: url.to_string(),
                timeout_ms,
                token: token.clone(),
            };
            match (self.service_probe)(params).await {
                Ok(result) => {
                    if let Some(expected) = expected_marker {
                        if result.marker.as_deref() != Some(expected) {
                            last_error = format!(
                                "marker mismatch(expected={expected}, actual={})",
                                result.marker.as_deref().unwrap_or("<empty>")
                            );
                            continue;
                        }
                    }
                    return IntranetProbeTargetResult::Service(IntranetProbeServiceTargetResult {
                        target_id: target_id.to_string(),
                        kind: "service",
                        url: url.to_string(),
                        reachable: true,
                        attempt_count: attempt,
                        latency_ms: Some(result.latency_ms),
                        marker: result.marker,
                        error: None,
                    });
                }
                Err(error) => last_error = error,
            }
        }
        IntranetProbeTargetResult::Service(IntranetProbeServiceTargetResult {
            target_id: target_id.to_string(),
            kind: "service",
            url: url.to_string(),
            reachable: false,
            attempt_count: attempts,
            latency_ms: None,
            marker: None,
            error: Some(if last_error.is_empty() {
                "probe failed".to_string()
            } else {
                last_error
            }),
        })
    }
}
