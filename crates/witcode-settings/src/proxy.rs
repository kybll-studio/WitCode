//! Proxy settings resolution and HTTP client construction shared by every
//! Rust outbound HTTP client.
//!
//! This file is intentionally self-contained: it only depends on `std`,
//! `reqwest`, `serde_json` and `url`. The other crates include the same source
//! file through `#[path = "…/witcode-settings/src/proxy.rs"] pub mod proxy;` so
//! that settings parsing, proxy URL validation, `no_proxy` matching and CA
//! certificate loading stay in one place without adding crate dependencies.
//!
//! Security notes:
//! - Proxy credentials (if present in `httpProxy`) are never echoed by `Debug`
//!   or error messages.
//! - Invalid proxy URLs or unavailable CA certificates fail client construction
//!   instead of silently falling back to a direct connection.
//! - When no proxy is configured the client explicitly ignores
//!   `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` environment variables,
//!   matching the settings UI description ("留空时这些流量直连，不读取系统环境变量").
//! - Custom CA certificates are added as additional root certificates; the
//!   built-in TLS roots and hostname verification stay enabled.

use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use url::{Host, Url};

/// WitCode data-root directory name. Kept inline because this module is also
/// compiled into crates that do not depend on `witcode-storage` (via `#[path]`).
const DATA_ROOT_DIR_NAME: &str = ".witcode";

pub const HTTP_PROXY_KEY: &str = "httpProxy";
pub const HTTP_PROXY_NO_PROXY_KEY: &str = "httpProxyNoProxy";
pub const HTTP_PROXY_CA_CERT_PATH_KEY: &str = "httpProxyCaCertPath";

/// Error categories produced while resolving or applying proxy settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyConfigErrorKind {
    /// A settings field has a value of the wrong JSON type.
    SettingType,
    /// The proxy URL is syntactically invalid or incomplete.
    InvalidProxyUrl,
    /// The proxy URL scheme is not supported by the client build.
    UnsupportedProxyScheme,
    /// A `httpProxyNoProxy` entry is invalid.
    InvalidNoProxy,
    /// The `httpProxyCaCertPath` file is missing or unreadable.
    CertificateFile,
    /// The `httpProxyCaCertPath` file does not contain a valid certificate.
    InvalidCertificate,
    /// A settings file could not be read or parsed.
    SettingsFile,
    /// The HTTP client builder rejected the configuration.
    ClientBuild,
}

/// Error returned when proxy settings cannot be validated or applied.
///
/// The message never contains proxy credentials from `httpProxy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfigError {
    kind: ProxyConfigErrorKind,
    message: String,
}

impl ProxyConfigError {
    fn new(kind: ProxyConfigErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> ProxyConfigErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ProxyConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProxyConfigError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NoProxyRule {
    MatchAll,
    Ip { address: IpAddr, port: Option<u16> },
    Cidr { network: IpAddr, prefix: u8 },
    Domain { suffix: String, port: Option<u16> },
}

/// Validated `httpProxy` / `httpProxyNoProxy` / `httpProxyCaCertPath` settings.
///
/// `httpProxy` is used for both HTTP and HTTPS destination traffic (matching
/// the Host network-settings mapping). `no_proxy` supports comma or whitespace
/// separated entries, `*`, domain suffixes (`.example.com`, `*.corp.com`,
/// `example.com`), IPv4/IPv6 addresses, CIDR ranges and `host:port` entries.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ProxySettings {
    proxy_url: Option<Url>,
    no_proxy_rules: Vec<NoProxyRule>,
    no_proxy_tokens: Vec<String>,
    ca_cert_path: Option<PathBuf>,
}

impl fmt::Debug for ProxySettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxySettings")
            .field("proxy_url", &self.redacted_proxy_url())
            .field("no_proxy", &self.no_proxy_tokens)
            .field("ca_cert_path", &self.ca_cert_path)
            .finish()
    }
}

impl ProxySettings {
    /// Settings with no proxy, no bypass list and no custom CA.
    pub fn none() -> Self {
        Self::default()
    }

    /// Reads the three proxy fields from an `AppSettings` JSON object.
    ///
    /// Missing keys, `null`, empty strings and whitespace-only strings are
    /// treated as "not configured". Non-string values are rejected.
    pub fn from_settings(settings: &Map<String, Value>) -> Result<Self, ProxyConfigError> {
        let http_proxy = optional_string_setting(settings, HTTP_PROXY_KEY)?;
        let no_proxy = optional_string_setting(settings, HTTP_PROXY_NO_PROXY_KEY)?;
        let ca_cert_path = optional_string_setting(settings, HTTP_PROXY_CA_CERT_PATH_KEY)?;
        Self::from_values(
            http_proxy.as_deref(),
            no_proxy.as_deref(),
            ca_cert_path.as_deref(),
        )
    }

    /// Reads proxy fields from a raw settings JSON document.
    pub fn from_json_value(value: &Value) -> Result<Self, ProxyConfigError> {
        let object = value.as_object().ok_or_else(|| {
            ProxyConfigError::new(
                ProxyConfigErrorKind::SettingsFile,
                "设置文件内容必须是 JSON 对象",
            )
        })?;
        Self::from_settings(object)
    }

    /// Builds validated settings from raw string values.
    ///
    /// `http_proxy` without a scheme prefix is treated as `http://<value>`
    /// (matching reqwest's proxy URL parsing). `no_proxy` accepts comma and/or
    /// whitespace separated entries. `ca_cert_path` supports `~` expansion.
    pub fn from_values(
        http_proxy: Option<&str>,
        no_proxy: Option<&str>,
        ca_cert_path: Option<&str>,
    ) -> Result<Self, ProxyConfigError> {
        let proxy_url = match trimmed_value(http_proxy) {
            Some(raw) => Some(parse_proxy_url(raw)?),
            None => None,
        };
        let (no_proxy_rules, no_proxy_tokens) = parse_no_proxy(no_proxy)?;
        let ca_cert_path = match trimmed_value(ca_cert_path) {
            Some(raw) => Some(expand_user_path(raw)?),
            None => None,
        };
        Ok(Self {
            proxy_url,
            no_proxy_rules,
            no_proxy_tokens,
            ca_cert_path,
        })
    }

    pub fn has_proxy(&self) -> bool {
        self.proxy_url.is_some()
    }

    pub fn has_custom_ca(&self) -> bool {
        self.ca_cert_path.is_some()
    }

    /// The validated proxy URL. May contain credentials from user settings;
    /// do not log it verbatim (use [`Self::redacted_proxy_url`] instead).
    pub fn proxy_url(&self) -> Option<&Url> {
        self.proxy_url.as_ref()
    }

    /// Proxy URL with any userinfo replaced by `***`.
    pub fn redacted_proxy_url(&self) -> Option<String> {
        self.proxy_url.as_ref().map(redact_url)
    }

    /// Normalized `no_proxy` tokens in their original order.
    pub fn no_proxy(&self) -> &[String] {
        &self.no_proxy_tokens
    }

    pub fn ca_cert_path(&self) -> Option<&Path> {
        self.ca_cert_path.as_deref()
    }

    /// Whether an outbound URL must bypass the configured proxy.
    pub fn no_proxy_matches(&self, url: &Url) -> bool {
        self.no_proxy_rules.iter().any(|rule| rule.matches(url))
    }

    /// Whether outbound HTTP/HTTPS traffic to `url` is routed through `httpProxy`.
    pub fn uses_proxy_for(&self, url: &Url) -> bool {
        self.proxy_url.is_some()
            && matches!(url.scheme(), "http" | "https")
            && !self.no_proxy_matches(url)
    }

    /// Copy of these settings with the explicit proxy removed while keeping
    /// the custom CA certificate (used by probes that must stay direct).
    pub fn direct_only(&self) -> Self {
        Self {
            proxy_url: None,
            no_proxy_rules: self.no_proxy_rules.clone(),
            no_proxy_tokens: self.no_proxy_tokens.clone(),
            ca_cert_path: self.ca_cert_path.clone(),
        }
    }
}

/// Whether `url` targets a loopback host (`localhost`, `*.localhost`,
/// `127.0.0.0/8`, `::1`, IPv4-mapped IPv6 such as `::ffff:127.0.0.1`).
///
/// Loopback probes must never leave the machine through a configured proxy
/// (intranet probe consistency rule). IPv4-mapped IPv6 addresses are normalized
/// through `to_ipv4_mapped()` so this matches the `canonical_ip` handling used
/// by `no_proxy` matching. The proxy URL itself is never resolved here; this
/// only classifies destination hosts.
pub fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => {
            address.is_loopback()
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            normalized == "localhost" || normalized.ends_with(".localhost")
        }
        None => false,
    }
}

/// A default or injected HTTP client whose construction may have failed.
///
/// Service constructors are infallible for compatibility with existing host
/// call sites; they keep the construction error here and surface it with an
/// explicit error on every outbound request instead of silently connecting
/// directly.
#[derive(Clone)]
pub struct HttpClientSlot {
    client: Result<reqwest::Client, ProxyConfigError>,
}

impl HttpClientSlot {
    pub fn explicit(client: reqwest::Client) -> Self {
        Self { client: Ok(client) }
    }

    pub fn from_result(result: Result<reqwest::Client, ProxyConfigError>) -> Self {
        Self { client: result }
    }

    pub fn client(&self) -> Result<&reqwest::Client, &ProxyConfigError> {
        self.client.as_ref()
    }
}

/// Loads proxy settings from the persisted settings files used by the desktop
/// host (`WITCODE_DATA_BASE_DIR`/`HOME` based setting file first, then the
/// bootstrap pointer under `WITCODE_DESKTOP_HOME_DIR`/`HOME`/`USERPROFILE`).
///
/// A missing file means "no proxy configured". Unreadable files, invalid JSON
/// and invalid proxy field values are reported as errors (fail-closed).
pub fn load_proxy_settings_from_env() -> Result<ProxySettings, ProxyConfigError> {
    match default_setting_files_from_env() {
        Some((setting_file, bootstrap_setting_file)) => {
            load_proxy_settings_from_files(&setting_file, &bootstrap_setting_file)
        }
        None => Ok(ProxySettings::none()),
    }
}

/// Loads proxy settings from explicit `setting.json` locations, mirroring the
/// client-services settings snapshot loader (including the `dataBaseDir`
/// relocation pointer).
pub fn load_proxy_settings_from_files(
    setting_file: &Path,
    bootstrap_setting_file: &Path,
) -> Result<ProxySettings, ProxyConfigError> {
    let mut candidates: Vec<&Path> = Vec::with_capacity(2);
    candidates.push(setting_file);
    if bootstrap_setting_file != setting_file {
        candidates.push(bootstrap_setting_file);
    }
    for path in candidates {
        let Some(raw) = read_settings_json(path)? else {
            continue;
        };
        if let Some(relocated) = relocated_setting_file(&raw) {
            if let Some(relocated_raw) = read_settings_json(&relocated)? {
                return ProxySettings::from_json_value(&relocated_raw);
            }
        }
        return ProxySettings::from_json_value(&raw);
    }
    Ok(ProxySettings::none())
}

fn default_setting_files_from_env() -> Option<(PathBuf, PathBuf)> {
    let system_home = system_home_dir();
    let default_base = env_trimmed("HOME")
        .map(PathBuf::from)
        .or_else(|| system_home.clone())?;
    let data_base = env_trimmed("WITCODE_DATA_BASE_DIR")
        .map(PathBuf::from)
        .unwrap_or(default_base);
    let bootstrap_home = env_trimmed("WITCODE_DESKTOP_HOME_DIR")
        .or_else(|| env_trimmed("HOME"))
        .or_else(|| env_trimmed("USERPROFILE"))
        .map(PathBuf::from)
        .or(system_home)?;
    let setting_file = data_base
        .join(DATA_ROOT_DIR_NAME)
        .join("v2")
        .join("setting.json");
    let bootstrap_setting_file = bootstrap_home
        .join(DATA_ROOT_DIR_NAME)
        .join("v2")
        .join("setting.json");
    Some((setting_file, bootstrap_setting_file))
}

fn system_home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        if let Some(profile) = env_trimmed("USERPROFILE") {
            return Some(PathBuf::from(profile));
        }
        let drive = env_trimmed("HOMEDRIVE");
        let path = env_trimmed("HOMEPATH");
        if let (Some(drive), Some(path)) = (drive, path) {
            return Some(PathBuf::from(drive).join(path));
        }
        None
    } else {
        env_trimmed("HOME").map(PathBuf::from)
    }
}

fn read_settings_json(path: &Path) -> Result<Option<Value>, ProxyConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let value: Value = serde_json::from_str(&text).map_err(|error| {
                ProxyConfigError::new(
                    ProxyConfigErrorKind::SettingsFile,
                    format!("无法解析设置文件 {}：{error}", path.display()),
                )
            })?;
            Ok(Some(value))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ProxyConfigError::new(
            ProxyConfigErrorKind::SettingsFile,
            format!("无法读取设置文件 {}：{error}", path.display()),
        )),
    }
}

fn relocated_setting_file(raw: &Value) -> Option<PathBuf> {
    let object = raw.as_object()?;
    let has_settings_fields = [
        "providerFamilyDomain",
        "providerFamilyConnectionSelections",
        "witcodeEndpointOrigin",
        "model",
        HTTP_PROXY_KEY,
        HTTP_PROXY_NO_PROXY_KEY,
        HTTP_PROXY_CA_CERT_PATH_KEY,
    ]
    .iter()
    .any(|key| object.contains_key(*key));
    if has_settings_fields {
        return None;
    }
    let base = object.get("dataBaseDir")?.as_str()?.trim();
    if base.is_empty() {
        return None;
    }
    Some(
        Path::new(base)
            .join(DATA_ROOT_DIR_NAME)
            .join("v2")
            .join("setting.json"),
    )
}

fn env_trimmed(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn trimmed_value(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn optional_string_setting(
    settings: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ProxyConfigError> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(ProxyConfigError::new(
            ProxyConfigErrorKind::SettingType,
            format!("设置项 {key} 必须是字符串"),
        )),
    }
}

fn parse_proxy_url(raw: &str) -> Result<Url, ProxyConfigError> {
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("http://{raw}")
    };
    let url = Url::parse(&candidate).map_err(|error| {
        ProxyConfigError::new(
            ProxyConfigErrorKind::InvalidProxyUrl,
            format!("{HTTP_PROXY_KEY} 不是有效的代理 URL：{error}"),
        )
    })?;
    match url.scheme() {
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h" => {}
        _ => {
            return Err(ProxyConfigError::new(
                ProxyConfigErrorKind::UnsupportedProxyScheme,
                format!(
                    "{HTTP_PROXY_KEY} 使用了不受支持的代理协议（仅支持 http、https、socks4、socks4a、socks5、socks5h）"
                ),
            ));
        }
    }
    if url.host().is_none() || url.host_str().map(str::is_empty).unwrap_or(true) {
        return Err(ProxyConfigError::new(
            ProxyConfigErrorKind::InvalidProxyUrl,
            format!("{HTTP_PROXY_KEY} 缺少主机名"),
        ));
    }
    if !url.path().is_empty() && url.path() != "/" {
        return Err(ProxyConfigError::new(
            ProxyConfigErrorKind::InvalidProxyUrl,
            format!("{HTTP_PROXY_KEY} 只能包含协议、凭据、主机和端口，不能包含路径"),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ProxyConfigError::new(
            ProxyConfigErrorKind::InvalidProxyUrl,
            format!("{HTTP_PROXY_KEY} 不能包含查询参数或片段"),
        ));
    }
    Ok(url)
}

fn expand_user_path(raw: &str) -> Result<PathBuf, ProxyConfigError> {
    if raw == "~" {
        let home = home_dir_for_path().ok_or_else(|| {
            ProxyConfigError::new(
                ProxyConfigErrorKind::CertificateFile,
                format!("{HTTP_PROXY_CA_CERT_PATH_KEY} 使用了 ~ 但无法确定用户主目录"),
            )
        })?;
        return Ok(home);
    }
    for prefix in ["~/", "~\\"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            let home = home_dir_for_path().ok_or_else(|| {
                ProxyConfigError::new(
                    ProxyConfigErrorKind::CertificateFile,
                    format!("{HTTP_PROXY_CA_CERT_PATH_KEY} 使用了 ~ 但无法确定用户主目录"),
                )
            })?;
            return Ok(home.join(rest));
        }
    }
    Ok(PathBuf::from(raw))
}

fn home_dir_for_path() -> Option<PathBuf> {
    env_trimmed("HOME")
        .or_else(|| env_trimmed("USERPROFILE"))
        .map(PathBuf::from)
}

fn redact_url(url: &Url) -> String {
    let host = match url.host() {
        Some(Host::Domain(domain)) => domain.to_owned(),
        Some(Host::Ipv4(address)) => address.to_string(),
        Some(Host::Ipv6(address)) => format!("[{address}]"),
        None => String::new(),
    };
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let credentials = if !url.username().is_empty() || url.password().is_some() {
        "***@"
    } else {
        ""
    };
    format!("{}://{credentials}{host}{port}", url.scheme())
}

fn parse_no_proxy(raw: Option<&str>) -> Result<(Vec<NoProxyRule>, Vec<String>), ProxyConfigError> {
    let mut rules = Vec::new();
    let mut tokens = Vec::new();
    let text = raw.unwrap_or("");
    for token in text.split(|character: char| character == ',' || character.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        rules.push(parse_no_proxy_token(token)?);
        tokens.push(token.to_owned());
    }
    Ok((rules, tokens))
}

fn invalid_no_proxy_token(token: &str) -> ProxyConfigError {
    ProxyConfigError::new(
        ProxyConfigErrorKind::InvalidNoProxy,
        format!("{HTTP_PROXY_NO_PROXY_KEY} 包含无效条目：{token}"),
    )
}

fn parse_no_proxy_token(token: &str) -> Result<NoProxyRule, ProxyConfigError> {
    if token == "*" {
        return Ok(NoProxyRule::MatchAll);
    }
    let (host_part, port) = split_no_proxy_host_port(token)?;
    if host_part.is_empty() {
        return Err(invalid_no_proxy_token(token));
    }
    if let Some((address_part, prefix_part)) = host_part.split_once('/') {
        if port.is_some()
            || address_part.is_empty()
            || prefix_part.is_empty()
            || prefix_part.contains('/')
        {
            return Err(invalid_no_proxy_token(token));
        }
        let network = address_part
            .parse::<IpAddr>()
            .map_err(|_| invalid_no_proxy_token(token))?;
        let prefix = prefix_part
            .parse::<u8>()
            .map_err(|_| invalid_no_proxy_token(token))?;
        match network {
            IpAddr::V4(_) if prefix > 32 => return Err(invalid_no_proxy_token(token)),
            IpAddr::V6(_) if prefix > 128 => return Err(invalid_no_proxy_token(token)),
            _ => {}
        }
        return Ok(NoProxyRule::Cidr {
            network: canonical_ip(network),
            prefix,
        });
    }
    if let Ok(address) = host_part.parse::<IpAddr>() {
        return Ok(NoProxyRule::Ip {
            address: canonical_ip(address),
            port,
        });
    }
    let lower = host_part.to_ascii_lowercase();
    let suffix = if let Some(rest) = lower.strip_prefix("*.") {
        rest
    } else if let Some(rest) = lower.strip_prefix('.') {
        rest
    } else {
        lower.as_str()
    };
    if suffix.is_empty()
        || suffix.starts_with('.')
        || suffix.ends_with('.')
        || suffix.contains("..")
        || suffix.contains('*')
        || suffix.contains('/')
        || suffix.contains(':')
        || suffix.contains('[')
        || suffix.contains(']')
        || suffix.contains('@')
    {
        return Err(invalid_no_proxy_token(token));
    }
    Ok(NoProxyRule::Domain {
        suffix: suffix.to_owned(),
        port,
    })
}

fn split_no_proxy_host_port(token: &str) -> Result<(&str, Option<u16>), ProxyConfigError> {
    if let Some(rest) = token.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(invalid_no_proxy_token(token));
        };
        let host = &rest[..end];
        let remainder = &rest[end + 1..];
        if remainder.is_empty() {
            return Ok((host, None));
        }
        let Some(port_text) = remainder.strip_prefix(':') else {
            return Err(invalid_no_proxy_token(token));
        };
        let port = parse_no_proxy_port(port_text).ok_or_else(|| invalid_no_proxy_token(token))?;
        return Ok((host, Some(port)));
    }
    let colon_count = token.bytes().filter(|byte| *byte == b':').count();
    if colon_count == 0 {
        return Ok((token, None));
    }
    if colon_count > 1 {
        return Ok((token, None));
    }
    let Some((host, port_text)) = token.split_once(':') else {
        return Ok((token, None));
    };
    let port = parse_no_proxy_port(port_text).ok_or_else(|| invalid_no_proxy_token(token))?;
    Ok((host, Some(port)))
}

fn parse_no_proxy_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = text.parse::<u16>().ok()?;
    if port == 0 {
        None
    } else {
        Some(port)
    }
}

fn canonical_ip(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(address) => match address.to_ipv4_mapped() {
            Some(mapped) => IpAddr::V4(mapped),
            None => IpAddr::V6(address),
        },
        other => other,
    }
}

fn host_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        Host::Ipv4(address) => Some(IpAddr::V4(address)),
        Host::Ipv6(address) => Some(canonical_ip(IpAddr::V6(address))),
        Host::Domain(_) => None,
    }
}

fn port_matches(required: Option<u16>, url: &Url) -> bool {
    match required {
        None => true,
        Some(port) => url.port_or_known_default() == Some(port),
    }
}

fn domain_matches_suffix(host: &str, suffix: &str) -> bool {
    if host == suffix {
        return true;
    }
    host.len() > suffix.len()
        && host.ends_with(suffix)
        && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
}

fn ipv4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn ipv6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

impl NoProxyRule {
    fn matches(&self, url: &Url) -> bool {
        match self {
            Self::MatchAll => true,
            Self::Ip { address, port } => {
                if !port_matches(*port, url) {
                    return false;
                }
                host_ip(url) == Some(*address)
            }
            Self::Cidr { network, prefix } => match (host_ip(url), *network) {
                (Some(IpAddr::V4(address)), IpAddr::V4(network)) => {
                    let mask = ipv4_mask(*prefix);
                    (u32::from(address) & mask) == (u32::from(network) & mask)
                }
                (Some(IpAddr::V6(address)), IpAddr::V6(network)) => {
                    let mask = ipv6_mask(*prefix);
                    (u128::from(address) & mask) == (u128::from(network) & mask)
                }
                _ => false,
            },
            Self::Domain { suffix, port } => {
                if !port_matches(*port, url) {
                    return false;
                }
                match url.host() {
                    Some(Host::Domain(host)) => {
                        let host = host.trim_end_matches('.').to_ascii_lowercase();
                        domain_matches_suffix(&host, suffix)
                    }
                    _ => false,
                }
            }
        }
    }
}

fn load_ca_certificates(path: &Path) -> Result<Vec<reqwest::Certificate>, ProxyConfigError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        ProxyConfigError::new(
            ProxyConfigErrorKind::CertificateFile,
            format!(
                "无法读取 {HTTP_PROXY_CA_CERT_PATH_KEY} 指定的 CA 证书文件 {}：{error}",
                path.display()
            ),
        )
    })?;
    if !metadata.is_file() {
        return Err(ProxyConfigError::new(
            ProxyConfigErrorKind::CertificateFile,
            format!(
                "{HTTP_PROXY_CA_CERT_PATH_KEY} 指定的路径不是文件：{}",
                path.display()
            ),
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| {
        ProxyConfigError::new(
            ProxyConfigErrorKind::CertificateFile,
            format!(
                "无法读取 {HTTP_PROXY_CA_CERT_PATH_KEY} 指定的 CA 证书文件 {}：{error}",
                path.display()
            ),
        )
    })?;
    if bytes.is_empty() {
        return Err(ProxyConfigError::new(
            ProxyConfigErrorKind::InvalidCertificate,
            format!(
                "{HTTP_PROXY_CA_CERT_PATH_KEY} 指定的 CA 证书文件为空：{}",
                path.display()
            ),
        ));
    }
    let certificates = reqwest::Certificate::from_pem_bundle(&bytes).map_err(|error| {
        ProxyConfigError::new(
            ProxyConfigErrorKind::InvalidCertificate,
            format!(
                "{HTTP_PROXY_CA_CERT_PATH_KEY} 不是有效的 PEM 证书（{}）：{error}",
                path.display()
            ),
        )
    })?;
    if certificates.is_empty() {
        return Err(ProxyConfigError::new(
            ProxyConfigErrorKind::InvalidCertificate,
            format!(
                "{HTTP_PROXY_CA_CERT_PATH_KEY} 未包含任何 CERTIFICATE PEM 证书块：{}",
                path.display()
            ),
        ));
    }
    Ok(certificates)
}

/// Applies proxy, `no_proxy` bypass rules and the optional custom CA root to a
/// reqwest client builder.
///
/// `allow_socks` must be `true` only when the including crate's reqwest build
/// enables the `socks` feature; otherwise SOCKS proxy URLs are rejected with an
/// explicit error instead of being mis-handled as HTTP proxies.
pub fn apply_proxy(
    mut builder: reqwest::ClientBuilder,
    settings: &ProxySettings,
    allow_socks: bool,
) -> Result<reqwest::ClientBuilder, ProxyConfigError> {
    match &settings.proxy_url {
        Some(proxy_url) => {
            if is_socks_proxy_scheme(proxy_url.scheme()) && !allow_socks {
                return Err(ProxyConfigError::new(
                    ProxyConfigErrorKind::UnsupportedProxyScheme,
                    format!(
                        "{HTTP_PROXY_KEY} 使用了 {} 代理，但当前客户端构建未启用 SOCKS 支持（仅支持 http/https 代理）",
                        proxy_url.scheme()
                    ),
                ));
            }
            let proxy_url = proxy_url.clone();
            let rules = settings.no_proxy_rules.clone();
            let proxy = reqwest::Proxy::custom(move |destination: &Url| -> Option<Url> {
                if rules.iter().any(|rule| rule.matches(destination)) {
                    None
                } else {
                    Some(proxy_url.clone())
                }
            });
            builder = builder.proxy(proxy);
        }
        None => {
            // Explicit empty proxy setting: connect directly and do not pick
            // up process environment proxy variables.
            builder = builder.no_proxy();
        }
    }
    if let Some(path) = &settings.ca_cert_path {
        for certificate in load_ca_certificates(path)? {
            builder = builder.add_root_certificate(certificate);
        }
    }
    Ok(builder)
}

pub fn is_socks_proxy_scheme(scheme: &str) -> bool {
    matches!(scheme, "socks4" | "socks4a" | "socks5" | "socks5h")
}

/// Builds a reqwest client with the shared proxy/CA configuration applied
/// after `configure` has set user agent, timeouts, redirect policy, etc.
pub fn build_http_client<F>(
    settings: &ProxySettings,
    allow_socks: bool,
    configure: F,
) -> Result<reqwest::Client, ProxyConfigError>
where
    F: FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
{
    let builder = configure(reqwest::Client::builder());
    let builder = apply_proxy(builder, settings, allow_socks)?;
    builder.build().map_err(|error| {
        let hint = if settings.ca_cert_path.is_some() {
            "（请检查 httpProxyCaCertPath 证书内容是否有效）"
        } else {
            ""
        };
        ProxyConfigError::new(
            ProxyConfigErrorKind::ClientBuild,
            format!("构建 HTTP 客户端失败{hint}：{error}"),
        )
    })
}
