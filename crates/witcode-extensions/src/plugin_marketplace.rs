//! Marketplace fetch/refresh, plugin installation, overview projections and validation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value as Json};
use witcode_storage::paths::WitcodePaths;

use crate::plugin_scan::{read_plugin_manifest, scan_plugin_components, ParsedPluginManifest};
use crate::plugin_store::{
    is_official_marketplace_id, InstalledRecord, PluginMetadata, PluginStore,
    OFFICIAL_MARKETPLACE_ID,
};
use crate::util::{
    copy_dir_recursive, is_absolute_user_path, is_dir, iso8601_now, normalize_lexical,
    path_is_inside, remove_dir_if_exists, resolve_inside,
};

// `witcode-extensions` does not depend on the `url` crate, so the shared
// `witcode-settings/src/proxy.rs` single-source module cannot be included here
// without changing `Cargo.toml`. This module mirrors the same API and
// semantics using `reqwest::Url` (which re-exports `url::Url`).
pub mod proxy {
    //! Proxy settings resolution and HTTP client construction for the
    //! marketplace fetcher (aligned with `crates/witcode-settings/src/proxy.rs`).
    //!
    //! Security notes mirror the shared module: credentials are redacted from
    //! `Debug` and errors, invalid settings fail client construction instead
    //! of silently connecting directly, and custom CA certificates are added
    //! as additional roots without disabling built-in verification.

    use std::fmt;
    use std::net::IpAddr;
    use std::path::{Path, PathBuf};

    use reqwest::Url;
    use serde_json::{Map, Value};
    use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

    pub const HTTP_PROXY_KEY: &str = "httpProxy";
    pub const HTTP_PROXY_NO_PROXY_KEY: &str = "httpProxyNoProxy";
    pub const HTTP_PROXY_CA_CERT_PATH_KEY: &str = "httpProxyCaCertPath";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ProxyConfigErrorKind {
        SettingType,
        InvalidProxyUrl,
        UnsupportedProxyScheme,
        InvalidNoProxy,
        CertificateFile,
        InvalidCertificate,
        SettingsFile,
        ClientBuild,
    }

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
        pub fn none() -> Self {
            Self::default()
        }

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

        pub fn from_json_value(value: &Value) -> Result<Self, ProxyConfigError> {
            let object = value.as_object().ok_or_else(|| {
                ProxyConfigError::new(
                    ProxyConfigErrorKind::SettingsFile,
                    "设置文件内容必须是 JSON 对象",
                )
            })?;
            Self::from_settings(object)
        }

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

        pub fn proxy_url(&self) -> Option<&Url> {
            self.proxy_url.as_ref()
        }

        pub fn redacted_proxy_url(&self) -> Option<String> {
            self.proxy_url.as_ref().map(redact_url)
        }

        pub fn no_proxy(&self) -> &[String] {
            &self.no_proxy_tokens
        }

        pub fn ca_cert_path(&self) -> Option<&Path> {
            self.ca_cert_path.as_deref()
        }

        pub fn no_proxy_matches(&self, url: &Url) -> bool {
            self.no_proxy_rules.iter().any(|rule| rule.matches(url))
        }

        pub fn uses_proxy_for(&self, url: &Url) -> bool {
            self.proxy_url.is_some()
                && matches!(url.scheme(), "http" | "https")
                && !self.no_proxy_matches(url)
        }
    }

    pub fn load_proxy_settings_from_env() -> Result<ProxySettings, ProxyConfigError> {
        match default_setting_files_from_env() {
            Some((setting_file, bootstrap_setting_file)) => {
                load_proxy_settings_from_files(&setting_file, &bootstrap_setting_file)
            }
            None => Ok(ProxySettings::none()),
        }
    }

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
        let paths = WitcodePaths::from_env().ok()?;
        Some((paths.setting_file(), paths.bootstrap_setting_file()))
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
        if url.host_str().map(str::is_empty).unwrap_or(true) {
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
        let host = url.host_str().unwrap_or("");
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

    fn parse_no_proxy(
        raw: Option<&str>,
    ) -> Result<(Vec<NoProxyRule>, Vec<String>), ProxyConfigError> {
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
            let port =
                parse_no_proxy_port(port_text).ok_or_else(|| invalid_no_proxy_token(token))?;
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
        let host = url.host_str()?;
        let trimmed = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        trimmed.parse::<IpAddr>().ok().map(canonical_ip)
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
                    if !port_matches(*port, url) || host_ip(url).is_some() {
                        return false;
                    }
                    let Some(host) = url.host_str() else {
                        return false;
                    };
                    if host.starts_with('[') {
                        return false;
                    }
                    let host = host.trim_end_matches('.').to_ascii_lowercase();
                    domain_matches_suffix(&host, suffix)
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
}

pub const COMPATIBILITY_RUNNABLE: [&str; 5] =
    ["skills", "commands", "hooks", "mcpServers", "userConfig"];
pub const COMPATIBILITY_DIAGNOSTIC_ONLY: [&str; 6] = [
    "agents",
    "lspServers",
    "outputStyles",
    "channels",
    "settings",
    "ui",
];
pub const COMPATIBILITY_UNSUPPORTED: [&str; 5] =
    ["mcpb", "dxt", "npm", "hostPattern", "pathPattern"];

pub fn compatibility_json() -> Json {
    json!({
        "runnable": COMPATIBILITY_RUNNABLE,
        "diagnosticOnly": COMPATIBILITY_DIAGNOSTIC_ONLY,
        "unsupported": COMPATIBILITY_UNSUPPORTED,
    })
}

pub fn diagnostic(
    code: &str,
    message: impl Into<String>,
    severity: &str,
    plugin_id: Option<&str>,
) -> Json {
    let mut map = Map::new();
    map.insert("code".to_owned(), Json::String(code.to_owned()));
    map.insert("message".to_owned(), Json::String(message.into()));
    map.insert("severity".to_owned(), Json::String(severity.to_owned()));
    if let Some(plugin_id) = plugin_id {
        map.insert("pluginId".to_owned(), Json::String(plugin_id.to_owned()));
    }
    Json::Object(map)
}

/// reqwest-backed marketplace fetcher with an optional injected base URL and
/// proxy-aware client construction.
#[derive(Debug, Clone)]
pub struct MarketplaceHttp {
    client: Result<reqwest::Client, proxy::ProxyConfigError>,
    base_url: Option<String>,
    timeout: Duration,
}

impl MarketplaceHttp {
    /// Builds the fetcher using persisted proxy settings resolved from the
    /// process environment (same rules as desktop `setting.json`).
    pub fn new(base_url: Option<String>, timeout_ms: u64) -> Self {
        let settings = proxy::load_proxy_settings_from_env();
        Self::from_settings(base_url, timeout_ms, settings)
    }

    /// Builds the fetcher using persisted proxy settings under `paths`.
    pub fn new_for_paths(base_url: Option<String>, timeout_ms: u64, paths: &WitcodePaths) -> Self {
        let settings = proxy::load_proxy_settings_from_files(
            &paths.setting_file(),
            &paths.bootstrap_setting_file(),
        );
        Self::from_settings(base_url, timeout_ms, settings)
    }

    /// Builds the fetcher with an explicitly injected client (host/tests).
    /// The caller is responsible for configuring proxy/CA settings on it.
    pub fn with_client(base_url: Option<String>, timeout_ms: u64, client: reqwest::Client) -> Self {
        let timeout = Duration::from_millis(timeout_ms.max(100));
        Self {
            client: Ok(client),
            base_url: normalize_base_url(base_url),
            timeout,
        }
    }

    fn from_settings(
        base_url: Option<String>,
        timeout_ms: u64,
        settings: Result<proxy::ProxySettings, proxy::ProxyConfigError>,
    ) -> Self {
        let timeout = Duration::from_millis(timeout_ms.max(100));
        let client = settings.and_then(|settings| {
            proxy::build_http_client(&settings, false, |builder| builder.timeout(timeout))
        });
        Self {
            client,
            base_url: normalize_base_url(base_url),
            timeout,
        }
    }

    /// Rewrites absolute URLs onto the injected base URL, preserving path and query.
    pub fn rewrite_url(&self, url: &str) -> String {
        let Some(base) = &self.base_url else {
            return url.to_owned();
        };
        let without_scheme = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"));
        match without_scheme {
            Some(rest) => {
                let path = match rest.find('/') {
                    Some(index) => &rest[index..],
                    None => "/",
                };
                format!("{base}{path}")
            }
            None => {
                if let Some(relative) = url.strip_prefix('/') {
                    format!("{base}/{relative}")
                } else {
                    format!("{base}/{url}")
                }
            }
        }
    }

    pub async fn fetch_json(&self, url: &str) -> Result<Json, String> {
        let target = self.rewrite_url(url);
        let client = self.client.as_ref().map_err(|error| {
            format!("Failed to fetch marketplace: invalid proxy configuration: {error}")
        })?;
        let response = client
            .get(&target)
            .timeout(self.timeout)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|error| format!("Failed to fetch marketplace: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            let reason = status.canonical_reason().unwrap_or("Unknown Status");
            return Err(format!(
                "Failed to fetch marketplace: {} {}",
                status.as_u16(),
                reason
            ));
        }
        let text = response
            .text()
            .await
            .map_err(|error| format!("Failed to fetch marketplace: {error}"))?;
        serde_json::from_str(&text)
            .map_err(|error| format!("Invalid marketplace manifest: {error}"))
    }
}

fn normalize_base_url(base_url: Option<String>) -> Option<String> {
    base_url
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
}

#[derive(Debug, Clone)]
pub struct MarketplaceEntry {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub source: Json,
    pub cache_path: Option<String>,
    pub dependencies: Vec<String>,
    pub strict: Option<bool>,
    pub raw: Json,
}

#[derive(Debug, Clone)]
pub struct MarketplaceManifest {
    pub name: String,
    pub description: Option<String>,
    pub plugins: Vec<MarketplaceEntry>,
    pub featured: Vec<String>,
    pub raw: Json,
}

fn valid_marketplace_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    if name.len() > 128 {
        return false;
    }
    name.chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
}

fn string_map(value: Option<&Json>) -> Option<Json> {
    let object = value?.as_object()?;
    let mut out = Map::new();
    for (key, entry) in object {
        if let Some(value) = entry.as_str() {
            out.insert(key.clone(), Json::String(value.to_owned()));
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Json::Object(out))
    }
}

fn string_array(value: Option<&Json>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(Json::as_str)
            .map(ToOwned::to_owned)
            .collect(),
    )
}

fn string_map_of_arrays(value: Option<&Json>) -> Option<Json> {
    let object = value?.as_object()?;
    let mut out = Map::new();
    for (key, entry) in object {
        if let Some(items) = string_array(Some(entry)) {
            out.insert(
                key.clone(),
                Json::Array(items.into_iter().map(Json::String).collect()),
            );
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Json::Object(out))
    }
}

/// Extracts the public store listing fields (`WitCodePluginStoreListing`) from a raw entry.
pub fn parse_entry_listing(
    raw: &Map<String, Json>,
    include_extension_summary: bool,
) -> Option<Json> {
    let mut listing = Map::new();
    if let Some(value) = raw.get("displayName").and_then(Json::as_str) {
        listing.insert("displayName".to_owned(), Json::String(value.to_owned()));
    }
    if let Some(value) = string_map(
        raw.get("displayNameI18n")
            .or_else(|| raw.get("displayName_i18n")),
    ) {
        listing.insert("displayNameI18n".to_owned(), value);
    }
    if let Some(value) = string_map(
        raw.get("descriptionI18n")
            .or_else(|| raw.get("description_i18n")),
    ) {
        listing.insert("descriptionI18n".to_owned(), value);
    }
    for key in [
        "icon",
        "category",
        "author",
        "authorUrl",
        "homepage",
        "privacyPolicy",
        "termsOfService",
        "heroImage",
    ] {
        if let Some(value) = raw.get(key).and_then(Json::as_str) {
            listing.insert(key.to_owned(), Json::String(value.to_owned()));
        }
    }
    if let Some(value) = raw.get("publisherType").and_then(Json::as_str) {
        if value == "official" || value == "community" {
            listing.insert("publisherType".to_owned(), Json::String(value.to_owned()));
        }
    }
    if let Some(items) = string_array(raw.get("examplePrompts")) {
        listing.insert(
            "examplePrompts".to_owned(),
            Json::Array(items.into_iter().map(Json::String).collect()),
        );
    }
    if let Some(value) = string_map_of_arrays(
        raw.get("examplePromptsI18n")
            .or_else(|| raw.get("examplePrompts_i18n")),
    ) {
        listing.insert("examplePromptsI18n".to_owned(), value);
    }
    if let Some(value) = raw.get("requiresPaidPlan").and_then(Json::as_bool) {
        listing.insert("requiresPaidPlan".to_owned(), Json::Bool(value));
    }
    if let Some(regions) = string_array(raw.get("regions")) {
        let filtered: Vec<Json> = regions
            .into_iter()
            .filter(|region| region == "cn" || region == "global")
            .map(Json::String)
            .collect();
        if !filtered.is_empty() {
            listing.insert("regions".to_owned(), Json::Array(filtered));
        }
    }
    if include_extension_summary {
        if let Some(summary) = raw
            .get("extensionSummary")
            .or_else(|| raw.get("extension_summary"))
            .and_then(Json::as_object)
        {
            let engines = summary.get("engines").and_then(Json::as_object);
            let witcode = engines
                .and_then(|engines| engines.get("witcode"))
                .and_then(Json::as_str)
                .filter(|value| !value.is_empty());
            if let Some(witcode) = witcode {
                let grants = summary
                    .get("grants")
                    .and_then(Json::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Json::as_str)
                            .map(|value| Json::String(value.to_owned()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                listing.insert(
                    "extensionSummary".to_owned(),
                    json!({
                        "engines": { "witcode": witcode },
                        "grants": grants,
                    }),
                );
            }
        }
    }
    if listing.is_empty() {
        None
    } else {
        Some(Json::Object(listing))
    }
}

fn parse_dependencies(value: Option<&Json>) -> Vec<String> {
    match value {
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(Json::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        Some(Json::Object(map)) => map
            .iter()
            .map(|(name, spec)| match spec {
                Json::String(spec) => format!("{name}@{spec}"),
                _ => name.clone(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Parses and validates a marketplace manifest (`marketplace.json`).
pub fn parse_marketplace_manifest(raw: &Json) -> Result<MarketplaceManifest, String> {
    let Some(object) = raw.as_object() else {
        return Err("Marketplace manifest must be a JSON object".to_owned());
    };
    let name = match object.get("name") {
        Some(Json::String(value)) if valid_marketplace_name(value) => value.clone(),
        Some(Json::String(value)) => {
            return Err(format!(
                "Invalid marketplace name \"{value}\": must match ^[a-z0-9][a-z0-9._-]{{0,127}}$"
            ))
        }
        _ => return Err("Marketplace manifest is missing a valid 'name'".to_owned()),
    };
    let description = object
        .get("description")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned);
    let mut raw_entries: Vec<(Option<String>, Json)> = Vec::new();
    match object.get("plugins") {
        Some(Json::Array(items)) => {
            for item in items {
                raw_entries.push((None, item.clone()));
            }
        }
        Some(Json::Object(map)) => {
            for (entry_name, item) in map {
                raw_entries.push((Some(entry_name.clone()), item.clone()));
            }
        }
        None => {}
        Some(_) => {
            return Err("Marketplace manifest 'plugins' must be an array or object".to_owned())
        }
    }
    let mut plugins = Vec::new();
    for (fallback_name, raw_entry) in raw_entries {
        let Some(entry_obj) = raw_entry.as_object() else {
            continue;
        };
        let entry_name = entry_obj
            .get("name")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
            .or(fallback_name);
        let Some(entry_name) = entry_name.filter(|name| !name.trim().is_empty()) else {
            continue;
        };
        let mut raw_with_name = entry_obj.clone();
        raw_with_name.insert("name".to_owned(), Json::String(entry_name.clone()));
        let source = raw_with_name.get("source").cloned().unwrap_or(Json::Null);
        plugins.push(MarketplaceEntry {
            name: entry_name,
            version: entry_obj
                .get("version")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
            description: entry_obj
                .get("description")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
            source,
            cache_path: entry_obj
                .get("cachePath")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
            dependencies: parse_dependencies(entry_obj.get("dependencies")),
            strict: entry_obj.get("strict").and_then(Json::as_bool),
            raw: Json::Object(raw_with_name),
        });
    }
    let featured = string_array(object.get("featured")).unwrap_or_default();
    Ok(MarketplaceManifest {
        name,
        description,
        plugins,
        featured,
        raw: raw.clone(),
    })
}

// ── source input parsing ─────────────────────────────────────────────────────

/// Parses a marketplace source string into a structured source object.
pub fn parse_marketplace_source_input(input: &str) -> Result<Json, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Unsupported marketplace source: (empty)".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let without_scheme = &trimmed[trimmed.find("://").map(|index| index + 3).unwrap_or(0)..];
        let (host, path) = match without_scheme.find('/') {
            Some(index) => (&without_scheme[..index], &without_scheme[index + 1..]),
            None => (without_scheme, ""),
        };
        let host_lower = host.to_ascii_lowercase();
        if host_lower == "github.com" || host_lower == "www.github.com" {
            let repo = path.trim_end_matches('/').trim_end_matches(".git");
            let parts: Vec<&str> = repo.split('/').filter(|part| !part.is_empty()).collect();
            if parts.len() >= 2 {
                let repo_slug = format!("{}/{}", parts[0], parts[1]);
                let mut source = Map::new();
                source.insert("source".to_owned(), Json::String("github".to_owned()));
                source.insert("repo".to_owned(), Json::String(repo_slug));
                return Ok(Json::Object(source));
            }
            return Err(format!("Unsupported marketplace source: {input}"));
        }
        if lower.ends_with(".git") {
            return Ok(json!({ "source": "git", "url": trimmed }));
        }
        return Ok(json!({ "source": "url", "url": trimmed }));
    }
    if trimmed.starts_with("git@") || lower.starts_with("ssh://") {
        return Ok(json!({ "source": "git", "url": trimmed }));
    }
    let looks_like_path = trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with(".\\")
        || trimmed.starts_with("..\\")
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with("~/")
        || is_absolute_user_path(trimmed);
    let as_path = if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    if looks_like_path || as_path.exists() {
        let path = normalize_lexical(&as_path);
        if path.is_dir() {
            return Ok(json!({
                "source": "directory",
                "path": path.to_string_lossy(),
            }));
        }
        if path.is_file() {
            let is_json = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("json"))
                .unwrap_or(false);
            if is_json {
                return Ok(json!({
                    "source": "file",
                    "path": path.to_string_lossy(),
                }));
            }
            return Err(format!("Unsupported marketplace source: {input}"));
        }
        return Err(format!("Marketplace source not found: {input}"));
    }
    if trimmed.contains('/') && !trimmed.contains(':') {
        let repo = trimmed.trim_start_matches('/').trim_end_matches(".git");
        return Ok(json!({ "source": "github", "repo": repo }));
    }
    Err(format!("Unsupported marketplace source: {input}"))
}

fn source_error_is_invalid_source(message: &str) -> bool {
    message.starts_with("Unsupported marketplace source")
        || message.starts_with("Marketplace source not found")
}

fn reserved_name_error(name: &str) -> String {
    format!(
        "Cannot add a marketplace named \"{name}\": that id is reserved for the official marketplace."
    )
}

async fn fetch_manifest_for_source(
    http: &MarketplaceHttp,
    source: &Json,
) -> Result<MarketplaceManifest, String> {
    let kind = source.get("source").and_then(Json::as_str).unwrap_or("");
    match kind {
        "url" => {
            let url = source
                .get("url")
                .and_then(Json::as_str)
                .ok_or_else(|| "Marketplace url source is missing 'url'".to_owned())?;
            let raw = http.fetch_json(url).await?;
            parse_marketplace_manifest(&raw)
        }
        "file" => {
            let path = source
                .get("path")
                .and_then(Json::as_str)
                .ok_or_else(|| "Marketplace file source is missing 'path'".to_owned())?;
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("Failed to read marketplace manifest {path}: {error}"))?;
            let raw: Json = serde_json::from_str(&text)
                .map_err(|error| format!("Invalid marketplace manifest {path}: {error}"))?;
            parse_marketplace_manifest(&raw)
        }
        "directory" => {
            let path = source
                .get("path")
                .and_then(Json::as_str)
                .ok_or_else(|| "Marketplace directory source is missing 'path'".to_owned())?;
            let manifest_path = Path::new(path).join("marketplace.json");
            let text = std::fs::read_to_string(&manifest_path).map_err(|error| {
                format!(
                    "Failed to read marketplace manifest {}: {error}",
                    manifest_path.display()
                )
            })?;
            let raw: Json = serde_json::from_str(&text).map_err(|error| {
                format!(
                    "Invalid marketplace manifest {}: {error}",
                    manifest_path.display()
                )
            })?;
            parse_marketplace_manifest(&raw)
        }
        "github" => {
            let repo = source
                .get("repo")
                .and_then(Json::as_str)
                .ok_or_else(|| "Marketplace github source is missing 'repo'".to_owned())?;
            let mut last_error = String::new();
            for candidate in [
                ".witcode-plugin/marketplace.json",
                ".claude-plugin/marketplace.json",
            ] {
                let url = format!("https://raw.githubusercontent.com/{repo}/HEAD/{candidate}");
                match http.fetch_json(&url).await {
                    Ok(raw) => return parse_marketplace_manifest(&raw),
                    Err(error) => last_error = error,
                }
            }
            Err(last_error)
        }
        "git" => Err(format!(
            "Git marketplace source is not supported by the native host: {}",
            source.get("url").and_then(Json::as_str).unwrap_or("")
        )),
        other => Err(format!("Unsupported marketplace source: {other}")),
    }
}

/// Materializes a marketplace source into the local cache and returns its parsed manifest.
pub async fn materialize_marketplace(
    store: &PluginStore,
    http: &MarketplaceHttp,
    source: &Json,
    trusted_id: Option<&str>,
    expected_id: Option<&str>,
) -> Result<MarketplaceManifest, String> {
    let manifest = fetch_manifest_for_source(http, source).await?;
    if is_official_marketplace_id(&manifest.name) && Some(manifest.name.as_str()) != trusted_id {
        return Err(reserved_name_error(&manifest.name));
    }
    if let Some(expected) = expected_id {
        if manifest.name != expected {
            return Err(format!(
                "Marketplace name \"{}\" does not match expected marketplace \"{expected}\"",
                manifest.name
            ));
        }
    }
    let id = manifest.name.clone();
    let target_dir = store.marketplace_dir(&id);
    if !path_is_inside(&store.storage_root(), &target_dir) {
        return Err(format!(
            "Marketplace cache path escapes plugin storage: {}",
            target_dir.display()
        ));
    }
    let kind = source.get("source").and_then(Json::as_str).unwrap_or("");
    if kind == "directory" {
        let path = source
            .get("path")
            .and_then(Json::as_str)
            .ok_or_else(|| "Marketplace directory source is missing 'path'".to_owned())?;
        let source_dir = normalize_lexical(Path::new(path));
        if source_dir == normalize_lexical(&target_dir) {
            return Ok(manifest);
        }
        remove_dir_if_exists(&target_dir)?;
        copy_dir_recursive(&source_dir, &target_dir)?;
    } else {
        store.save_marketplace_manifest(&id, &manifest.raw)?;
    }
    Ok(manifest)
}

fn manifest_plugin_count(manifest: &MarketplaceManifest) -> usize {
    manifest.plugins.len()
}

fn record_source_field(record: &Json) -> Json {
    record.get("source").cloned().unwrap_or(Json::Null)
}

fn record_string(record: &Json, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(Json::as_str)
        .map(ToOwned::to_owned)
}

fn source_root_for(store: &PluginStore, record: &Json) -> PathBuf {
    let id = record.get("id").and_then(Json::as_str).unwrap_or("");
    let source = record_source_field(record);
    match source.get("source").and_then(Json::as_str) {
        Some("file") => source
            .get("path")
            .and_then(Json::as_str)
            .and_then(|path| Path::new(path).parent().map(Path::to_path_buf))
            .unwrap_or_else(|| store.marketplace_dir(id)),
        _ => store.marketplace_dir(id),
    }
}

fn marketplace_summary(store: &PluginStore, record: &Json) -> Json {
    let id = record
        .get("id")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    let manifest = store
        .load_marketplace_manifest(&id)
        .ok()
        .flatten()
        .and_then(|raw| parse_marketplace_manifest(&raw).ok());
    let mut map = Map::new();
    map.insert("id".to_owned(), Json::String(id.clone()));
    map.insert(
        "name".to_owned(),
        Json::String(record_string(record, "name").unwrap_or_else(|| id.clone())),
    );
    map.insert("source".to_owned(), record_source_field(record));
    if let Some(description) = record_string(record, "description") {
        map.insert("description".to_owned(), Json::String(description));
    }
    if let Some(last_updated) = record_string(record, "lastUpdated") {
        map.insert("lastUpdated".to_owned(), Json::String(last_updated));
    }
    let plugin_count = manifest
        .as_ref()
        .map(manifest_plugin_count)
        .unwrap_or_else(|| {
            record
                .get("pluginCount")
                .and_then(Json::as_u64)
                .unwrap_or(0) as usize
        });
    map.insert("pluginCount".to_owned(), json!(plugin_count));
    map.insert(
        "isOfficial".to_owned(),
        Json::Bool(is_official_marketplace_id(&id)),
    );
    if let Some(manifest) = &manifest {
        if !manifest.featured.is_empty() {
            map.insert(
                "featured".to_owned(),
                Json::Array(
                    manifest
                        .featured
                        .iter()
                        .cloned()
                        .map(Json::String)
                        .collect(),
                ),
            );
        }
    }
    if let Some(failure) = record.get("lastRefreshFailure").and_then(Json::as_object) {
        let mut out = Map::new();
        if let Some(code) = failure.get("code").and_then(Json::as_str) {
            out.insert("code".to_owned(), Json::String(code.to_owned()));
        }
        if let Some(failed_at) = failure.get("failedAt").and_then(Json::as_str) {
            out.insert("failedAt".to_owned(), Json::String(failed_at.to_owned()));
        }
        if let Some(message) = failure.get("message").and_then(Json::as_str) {
            out.insert("message".to_owned(), Json::String(message.to_owned()));
        }
        map.insert("refreshFailure".to_owned(), Json::Object(out));
    }
    Json::Object(map)
}

/// Adds or updates a marketplace from a source string.
pub async fn add_marketplace(
    store: &PluginStore,
    http: &MarketplaceHttp,
    source_input: &str,
    dry_run: bool,
) -> Result<Json, String> {
    let source = parse_marketplace_source_input(source_input)?;
    if dry_run {
        return Ok(json!({
            "id": "dry-run",
            "name": "dry-run",
            "source": source,
            "pluginCount": 0,
            "isOfficial": false,
        }));
    }
    store.ensure_default_marketplaces()?;
    let manifest = materialize_marketplace(store, http, &source, None, None).await?;
    let now = iso8601_now();
    let record = json!({
        "id": manifest.name,
        "name": manifest.name,
        "source": source,
        "description": manifest.description,
        "addedAt": now,
        "lastUpdated": now,
        "pluginCount": manifest.plugins.len(),
    });
    store.upsert_known_marketplace(record)?;
    let records = store.known_marketplaces()?;
    let record = records
        .iter()
        .find(|candidate| {
            candidate.get("id").and_then(Json::as_str) == Some(manifest.name.as_str())
        })
        .cloned()
        .unwrap_or_else(|| json!({"id": manifest.name, "name": manifest.name, "source": source}));
    Ok(marketplace_summary(store, &record))
}

/// Current marketplace summaries from `known_marketplaces.json`.
pub fn marketplace_summaries(store: &PluginStore) -> Result<Vec<Json>, String> {
    let records = store.known_marketplaces()?;
    Ok(records
        .iter()
        .map(|record| marketplace_summary(store, record))
        .collect())
}

/// Refreshes one or all marketplaces. Returns `(summary list, diagnostics)`.
pub async fn update_marketplaces(
    store: &PluginStore,
    http: &MarketplaceHttp,
    marketplace_id: Option<&str>,
    progress: &(dyn Fn(&str) + Sync),
) -> Result<(Vec<Json>, Vec<Json>), String> {
    store.ensure_default_marketplaces()?;
    let records = store.known_marketplaces()?;
    if let Some(target) = marketplace_id {
        if !records
            .iter()
            .any(|record| record.get("id").and_then(Json::as_str) == Some(target))
        {
            return Err(format!("Marketplace not found: {target}"));
        }
    }
    let targets: Vec<(String, Json)> = records
        .iter()
        .filter(|record| match marketplace_id {
            Some(target) => record.get("id").and_then(Json::as_str) == Some(target),
            None => true,
        })
        .filter_map(|record| {
            Some((
                record.get("id").and_then(Json::as_str)?.to_owned(),
                record.get("source").cloned()?,
            ))
        })
        .collect();
    let mut summaries = Vec::new();
    let mut diagnostics = Vec::new();
    for (id, source) in targets {
        progress("refreshing");
        match materialize_marketplace(store, http, &source, Some(&id), Some(&id)).await {
            Ok(manifest) => {
                let now = iso8601_now();
                let record = json!({
                    "id": id,
                    "name": manifest.name,
                    "source": source,
                    "description": manifest.description,
                    "addedAt": now,
                    "lastUpdated": now,
                    "pluginCount": manifest.plugins.len(),
                });
                store.upsert_known_marketplace(record)?;
                let records = store.known_marketplaces()?;
                if let Some(record) = records.iter().find(|candidate| {
                    candidate.get("id").and_then(Json::as_str) == Some(id.as_str())
                }) {
                    summaries.push(marketplace_summary(store, record));
                }
            }
            Err(error) => {
                let code = if source_error_is_invalid_source(&error) {
                    "plugin_marketplace_invalid"
                } else {
                    "marketplace_refresh_failed"
                };
                store.record_marketplace_refresh_failure(&id, code, &error)?;
                diagnostics.push(diagnostic(code, error, "error", Some(&id)));
            }
        }
    }
    Ok((summaries, diagnostics))
}

pub fn remove_marketplace(store: &PluginStore, marketplace_id: &str) -> Result<(), String> {
    let _ = store.ensure_default_marketplaces()?;
    let mut records = store.known_marketplaces()?;
    records.retain(|record| record.get("id").and_then(Json::as_str) != Some(marketplace_id));
    store.save_known_marketplaces(&records)
}

// ── plugin entry resolution ──────────────────────────────────────────────────

#[derive(Debug)]
pub struct ResolvedEntryRoot {
    pub root: PathBuf,
    pub manifest_path: PathBuf,
    pub manifest: ParsedPluginManifest,
}

fn entry_source_error(message: String) -> String {
    message
}

/// Resolves the local plugin directory of a marketplace entry, rejecting escaping paths.
pub fn resolve_entry_root(
    store: &PluginStore,
    marketplace_id: &str,
    base: &Path,
    entry: &MarketplaceEntry,
    cache_path: Option<&Path>,
) -> Result<PathBuf, String> {
    match &entry.source {
        Json::String(source) => {
            let source = source.trim();
            if source.is_empty() {
                return Err("Unsupported plugin source: (missing)".to_owned());
            }
            if source == "filesystem" || source == "sea" {
                if let Some(cache_path) = cache_path {
                    return Ok(normalize_lexical(cache_path));
                }
                let version = entry.version.clone().unwrap_or_else(|| "0.0.0".to_owned());
                let target = store.plugin_cache_dir(marketplace_id, &entry.name, &version);
                if !path_is_inside(&store.storage_root(), &target) {
                    return Err("Plugin cache path escapes plugin storage".to_owned());
                }
                return Ok(target);
            }
            if is_absolute_user_path(source) {
                return Err(entry_source_error(format!(
                    "Plugin source escapes marketplace root: {source}"
                )));
            }
            let Some(root) = resolve_inside(base, source) else {
                return Err(entry_source_error(format!(
                    "Plugin source escapes marketplace root: {source}"
                )));
            };
            Ok(root)
        }
        Json::Object(object) => {
            let kind = object.get("source").and_then(Json::as_str).unwrap_or("");
            match kind {
                "directory" => {
                    let path = object
                        .get("path")
                        .and_then(Json::as_str)
                        .ok_or_else(|| "Plugin directory source is missing 'path'".to_owned())?;
                    if is_absolute_user_path(path) {
                        Ok(normalize_lexical(Path::new(path)))
                    } else {
                        resolve_inside(base, path).ok_or_else(|| {
                            entry_source_error(format!(
                                "Plugin source escapes marketplace root: {path}"
                            ))
                        })
                    }
                }
                other => Err(format!("Unsupported plugin source: {other}")),
            }
        }
        _ => Err("Unsupported plugin source: (missing)".to_owned()),
    }
}

fn local_entry_root_with_manifest(
    store: &PluginStore,
    marketplace_id: &str,
    base: &Path,
    entry: &MarketplaceEntry,
) -> Result<ResolvedEntryRoot, String> {
    let cache_path = entry.cache_path.as_deref().and_then(|raw| {
        resolve_inside(base, raw).or_else(|| {
            if is_absolute_user_path(raw) {
                Some(normalize_lexical(Path::new(raw)))
            } else {
                None
            }
        })
    });
    let root = resolve_entry_root(store, marketplace_id, base, entry, cache_path.as_deref())?;
    if !is_dir(&root) {
        return Err(format!("Plugin root does not exist: {}", root.display()));
    }
    let (manifest_path, manifest) = read_plugin_manifest(&root)?;
    Ok(ResolvedEntryRoot {
        root,
        manifest_path,
        manifest,
    })
}

fn validate_resolved_entry(
    entry: &MarketplaceEntry,
    resolved: &ResolvedEntryRoot,
    plugin_id: &str,
) -> Vec<Json> {
    let mut diagnostics = Vec::new();
    if resolved.manifest.name != entry.name {
        diagnostics.push(diagnostic(
            "plugin_manifest_invalid",
            format!(
                "Plugin manifest name \"{}\" does not match marketplace entry \"{}\"",
                resolved.manifest.name, entry.name
            ),
            "error",
            Some(plugin_id),
        ));
    }
    let mut scan_diagnostics = Vec::new();
    let _scan = scan_plugin_components(
        &resolved.root,
        &resolved.manifest.raw,
        &mut scan_diagnostics,
    );
    for mut diag in scan_diagnostics {
        if let Some(object) = diag.as_object_mut() {
            object.insert("pluginId".to_owned(), Json::String(plugin_id.to_owned()));
        }
        diagnostics.push(diag);
    }
    if let Some(Json::Object(user_config)) = resolved.manifest.raw.get("userConfig") {
        for (key, option) in user_config {
            let required = option.get("required").and_then(Json::as_bool) == Some(true);
            let has_default = option.get("default").is_some();
            if required && !has_default {
                diagnostics.push(diagnostic(
                    "plugin_variable_missing",
                    format!("Plugin variable is required but has no default: {key}"),
                    "warning",
                    Some(plugin_id),
                ));
            }
        }
    }
    diagnostics
}

fn resolve_dependency_closure<'a>(
    manifest: &'a MarketplaceManifest,
    root_entry: &'a MarketplaceEntry,
) -> Result<Vec<&'a MarketplaceEntry>, Vec<Json>> {
    struct Resolver<'a> {
        manifest_name: &'a str,
        by_name: BTreeMap<&'a str, &'a MarketplaceEntry>,
        visiting: Vec<String>,
        visited: BTreeSet<String>,
        closure: Vec<&'a MarketplaceEntry>,
        diagnostics: Vec<Json>,
    }

    impl<'a> Resolver<'a> {
        fn visit(&mut self, name: &str, entry: &'a MarketplaceEntry) {
            if self.visited.contains(name) {
                return;
            }
            if self.visiting.iter().any(|item| item == name) {
                self.diagnostics.push(diagnostic(
                    "plugin_dependency_cycle",
                    format!("Plugin dependency cycle detected: {name}"),
                    "error",
                    Some(&format!("{name}@{}", self.manifest_name)),
                ));
                return;
            }
            self.visiting.push(name.to_owned());
            for raw_dependency in &entry.dependencies {
                let trimmed = raw_dependency.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let (dep_name, dep_market) = match trimmed.split_once('@') {
                    Some((dep_name, dep_market)) if !dep_market.is_empty() => {
                        (dep_name, Some(dep_market))
                    }
                    _ => (trimmed, None),
                };
                let dep_name = dep_name.trim();
                if let Some(dep_market) = dep_market {
                    if dep_market != self.manifest_name {
                        self.diagnostics.push(diagnostic(
                            "plugin_dependency_cross_marketplace",
                            format!("Cross-marketplace dependency is not allowed: {trimmed}"),
                            "error",
                            Some(&format!("{name}@{}", self.manifest_name)),
                        ));
                        continue;
                    }
                }
                match self.by_name.get(dep_name).copied() {
                    Some(dep_entry) => self.visit(dep_name, dep_entry),
                    None => self.diagnostics.push(diagnostic(
                        "plugin_dependency_not_found",
                        format!("Plugin dependency not found: {trimmed}"),
                        "error",
                        Some(&format!("{name}@{}", self.manifest_name)),
                    )),
                }
            }
            self.visiting.pop();
            if self.visited.insert(name.to_owned()) {
                self.closure.push(entry);
            }
        }
    }

    let mut by_name: BTreeMap<&str, &MarketplaceEntry> = BTreeMap::new();
    for entry in &manifest.plugins {
        by_name.entry(entry.name.as_str()).or_insert(entry);
    }
    let mut resolver = Resolver {
        manifest_name: &manifest.name,
        by_name,
        visiting: Vec::new(),
        visited: BTreeSet::new(),
        closure: Vec::new(),
        diagnostics: Vec::new(),
    };
    resolver.visit(&root_entry.name, root_entry);
    if resolver
        .diagnostics
        .iter()
        .any(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"))
    {
        Err(resolver.diagnostics)
    } else {
        Ok(resolver.closure)
    }
}

fn infer_component_types_from_metadata(meta: &PluginMetadata) -> Vec<String> {
    let mut types = Vec::new();
    let has = |kind: &str| {
        meta.components.iter().any(|group| {
            group.get("kind").and_then(Json::as_str) == Some(kind)
                && group
                    .get("items")
                    .and_then(Json::as_array)
                    .map(|items| !items.is_empty())
                    .unwrap_or(false)
        })
    };
    if has("agent") {
        types.push("agent".to_owned());
    }
    if meta.command_root_count > 0 || has("command") {
        types.push("command".to_owned());
    }
    if meta.skill_root_count > 0 || meta.skill_count > 0 || has("skill") {
        types.push("skill".to_owned());
    }
    if !meta.hook_details.is_empty() || has("hook") {
        types.push("hook".to_owned());
    }
    if !meta.declared_mcp_server_names.is_empty() || !meta.mcp_server_names.is_empty() || has("mcp")
    {
        types.push("mcp".to_owned());
    }
    if meta
        .manifest
        .get("extension")
        .map(|value| value.is_object())
        .unwrap_or(false)
    {
        types.push("extension".to_owned());
    }
    types
}

fn installed_summary(
    store: &PluginStore,
    workspace: &str,
    record: &InstalledRecord,
    enabled: bool,
    listing: Option<&Json>,
) -> Json {
    let mut map = Map::new();
    map.insert("id".to_owned(), Json::String(record.id.clone()));
    map.insert("name".to_owned(), Json::String(record.name.clone()));
    map.insert(
        "marketplace".to_owned(),
        Json::String(record.marketplace.clone()),
    );
    let enabled = if enabled {
        Json::Bool(true)
    } else {
        Json::Bool(false)
    };
    map.insert("enabled".to_owned(), enabled);
    map.insert("scope".to_owned(), Json::String(record.scope.clone()));
    map.insert(
        "installPath".to_owned(),
        Json::String(record.install_path.clone()),
    );
    map.insert(
        "installedAt".to_owned(),
        Json::String(record.installed_at.clone()),
    );
    map.insert("version".to_owned(), Json::String(record.version.clone()));
    if let Ok(outcome) = store.list_plugins(workspace, None) {
        if let Some(meta) = outcome.plugins.iter().find(|plugin| plugin.id == record.id) {
            if let Some(description) = &meta.description {
                map.insert("description".to_owned(), Json::String(description.clone()));
            }
            if let Some(version) = &meta.version {
                map.insert("version".to_owned(), Json::String(version.clone()));
            }
            let component_types = infer_component_types_from_metadata(meta);
            if !component_types.is_empty() {
                map.insert(
                    "componentTypes".to_owned(),
                    Json::Array(component_types.into_iter().map(Json::String).collect()),
                );
            }
            if !meta.hook_details.is_empty() {
                map.insert(
                    "hookDetails".to_owned(),
                    Json::Array(meta.hook_details.clone()),
                );
            }
        }
    }
    if let Some(listing) = listing {
        map.insert("listing".to_owned(), listing.clone());
    }
    Json::Object(map)
}

fn available_summary(
    entry: &MarketplaceEntry,
    marketplace: &str,
    installed: bool,
    include_extension_summary: bool,
) -> Json {
    let id = format!("{}@{}", entry.name, marketplace);
    let mut map = Map::new();
    map.insert("id".to_owned(), Json::String(id));
    map.insert("name".to_owned(), Json::String(entry.name.clone()));
    map.insert(
        "marketplace".to_owned(),
        Json::String(marketplace.to_owned()),
    );
    if let Some(description) = &entry.description {
        map.insert("description".to_owned(), Json::String(description.clone()));
    }
    if let Some(version) = &entry.version {
        map.insert("version".to_owned(), Json::String(version.clone()));
    }
    map.insert("installed".to_owned(), Json::Bool(installed));
    let raw = entry.raw.as_object();
    let component_types = raw.map(infer_catalog_component_types).unwrap_or_default();
    if !component_types.is_empty() {
        map.insert(
            "componentTypes".to_owned(),
            Json::Array(component_types.into_iter().map(Json::String).collect()),
        );
    }
    if let Some(raw) = raw {
        if let Some(listing) = parse_entry_listing(raw, include_extension_summary) {
            map.insert("listing".to_owned(), listing);
        }
    }
    Json::Object(map)
}

fn infer_catalog_component_types(raw: &Map<String, Json>) -> Vec<String> {
    let mut types: Vec<String> = Vec::new();
    let mut push = |kind: &str| {
        if !types.iter().any(|existing| existing == kind) {
            types.push(kind.to_owned());
        }
    };
    // The marketplace directory publishes `componentTypes` (an open string array) per entry;
    // project those advertised catalog capabilities onto the uninstalled summary.
    if let Some(list) = raw.get("componentTypes").and_then(Json::as_array) {
        for item in list {
            if let Some(text) = item.as_str() {
                if !text.is_empty() {
                    push(text);
                }
            }
        }
    }
    for key in [
        "agents",
        "commands",
        "skills",
        "hooks",
        "mcpServers",
        "lspServers",
    ] {
        if raw.contains_key(key) {
            let kind = match key {
                "agents" => "agent",
                "commands" => "command",
                "skills" => "skill",
                "hooks" => "hook",
                "mcpServers" => "mcp",
                _ => "lsp",
            };
            push(kind);
        }
    }
    types
}

fn effective_marketplace_records(
    store: &PluginStore,
    workspace: &str,
) -> Result<Vec<(Json, bool)>, String> {
    let config = store.effective_config(workspace, None)?;
    let known = store.known_marketplaces()?;
    let known_ids: BTreeSet<String> = known
        .iter()
        .filter_map(|record| {
            record
                .get("id")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned)
        })
        .collect();
    let base_dir = store.cli_storage_root();
    let resolve_declared = |source: &Json| -> Json {
        let mut out = source.clone();
        if let Some(kind) = source.get("source").and_then(Json::as_str) {
            if kind == "file" || kind == "directory" {
                if let Some(path) = source.get("path").and_then(Json::as_str) {
                    if !is_absolute_user_path(path) {
                        let resolved = normalize_lexical(&base_dir.join(path));
                        if let Some(object) = out.as_object_mut() {
                            object.insert(
                                "path".to_owned(),
                                Json::String(resolved.to_string_lossy().into_owned()),
                            );
                        }
                    }
                }
            }
        }
        out
    };
    let declared: BTreeMap<String, Json> = config
        .extra_known_marketplaces
        .iter()
        .map(|(id, source)| (id.clone(), resolve_declared(source)))
        .collect();
    let mut records: Vec<(Json, bool)> = Vec::new();
    for record in &known {
        let id = record
            .get("id")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        match declared.get(&id) {
            Some(declared_source) => {
                if record.get("source") == Some(declared_source) || is_official_marketplace_id(&id)
                {
                    records.push((record.clone(), true));
                } else {
                    let placeholder = json!({
                        "id": id,
                        "name": id,
                        "source": declared_source,
                        "pluginCount": 0,
                    });
                    records.push((placeholder, false));
                }
            }
            None => records.push((record.clone(), true)),
        }
    }
    for (id, source) in &declared {
        if known_ids.contains(id) || is_official_marketplace_id(id) {
            continue;
        }
        records.push((
            json!({
                "id": id,
                "name": id,
                "source": source,
                "pluginCount": 0,
            }),
            false,
        ));
    }
    Ok(records)
}

/// Full `pluginManagement.getPluginsOverview` result.
pub async fn get_plugins_overview(
    store: &PluginStore,
    http: &MarketplaceHttp,
    workspace: &str,
    config_scope: Option<&str>,
    include_extension_summary: bool,
) -> Result<Json, String> {
    let _ = http;
    store.ensure_default_marketplaces()?;
    let records = effective_marketplace_records(store, workspace)?;
    let installed = store.installed_records()?;
    let installed_ids: BTreeSet<String> =
        installed.iter().map(|record| record.id.clone()).collect();
    let outcome = store.list_plugins(workspace, config_scope)?;
    let known = store.known_marketplaces()?;

    let mut marketplaces = Vec::new();
    let mut available = Vec::new();
    let mut listings: BTreeMap<String, Json> = BTreeMap::new();
    for (record, use_cache) in &records {
        let id = record
            .get("id")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        let manifest_json = if *use_cache {
            store.load_marketplace_manifest(&id).ok().flatten()
        } else {
            None
        };
        let manifest = manifest_json
            .as_ref()
            .and_then(|raw| parse_marketplace_manifest(raw).ok());
        let mut summary_record = record.clone();
        if let Some(manifest) = &manifest {
            if let Some(object) = summary_record.as_object_mut() {
                object.insert("pluginCount".to_owned(), json!(manifest.plugins.len()));
                if let Some(desc) = &manifest.description {
                    object.insert("description".to_owned(), Json::String(desc.clone()));
                }
            }
        }
        marketplaces.push(marketplace_summary(store, &summary_record));
        if let Some(manifest) = manifest {
            for entry in &manifest.plugins {
                let id = format!("{}@{}", entry.name, id);
                let summary = available_summary(
                    entry,
                    &manifest.name,
                    installed_ids.contains(&id),
                    include_extension_summary,
                );
                if let Some(listing) = summary.get("listing") {
                    listings.insert(id, listing.clone());
                }
                available.push(summary);
            }
        }
    }

    let mut installed_plugins = Vec::new();
    for record in &installed {
        let enabled = outcome
            .config
            .enabled_plugins
            .get(&record.id)
            .copied()
            .unwrap_or(false);
        installed_plugins.push(installed_summary(
            store,
            workspace,
            record,
            enabled,
            listings.get(&record.id),
        ));
    }

    let mut diagnostics: Vec<Json> = outcome
        .diagnostics
        .iter()
        .map(|diag| {
            let mut out = diag.clone();
            if let Some(object) = out.as_object_mut() {
                object.remove("path");
            }
            out
        })
        .collect();
    for record in &known {
        if let Some(failure) = record.get("lastRefreshFailure") {
            if let (Some(code), Some(message)) = (
                failure.get("code").and_then(Json::as_str),
                failure.get("message").and_then(Json::as_str),
            ) {
                diagnostics.push(diagnostic(
                    code,
                    message,
                    "error",
                    record.get("id").and_then(Json::as_str),
                ));
            }
        }
    }

    Ok(json!({
        "marketplaces": marketplaces,
        "availablePlugins": available,
        "installedPlugins": installed_plugins,
        "restorableBuiltins": [],
        "diagnostics": diagnostics,
        "capability": { "supported": true },
    }))
}

// ── install / uninstall / update ─────────────────────────────────────────────

fn fetch_manifest_sync(source: &Json) -> Result<MarketplaceManifest, String> {
    let kind = source.get("source").and_then(Json::as_str).unwrap_or("");
    match kind {
        "file" => {
            let path = source
                .get("path")
                .and_then(Json::as_str)
                .ok_or_else(|| "Marketplace file source is missing 'path'".to_owned())?;
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("Failed to read marketplace manifest {path}: {error}"))?;
            let raw: Json = serde_json::from_str(&text)
                .map_err(|error| format!("Invalid marketplace manifest {path}: {error}"))?;
            parse_marketplace_manifest(&raw)
        }
        "directory" => {
            let path = source
                .get("path")
                .and_then(Json::as_str)
                .ok_or_else(|| "Marketplace directory source is missing 'path'".to_owned())?;
            let manifest_path = Path::new(path).join("marketplace.json");
            let text = std::fs::read_to_string(&manifest_path).map_err(|error| {
                format!(
                    "Failed to read marketplace manifest {}: {error}",
                    manifest_path.display()
                )
            })?;
            let raw: Json = serde_json::from_str(&text).map_err(|error| {
                format!(
                    "Invalid marketplace manifest {}: {error}",
                    manifest_path.display()
                )
            })?;
            parse_marketplace_manifest(&raw)
        }
        other => Err(format!("Unsupported marketplace source: {other}")),
    }
}

fn source_base_for_record(store: &PluginStore, record: &Json) -> PathBuf {
    source_root_for(store, record)
}

async fn ensure_marketplace_manifest_available_async(
    store: &PluginStore,
    http: &MarketplaceHttp,
    marketplace_id: &str,
    progress: &(dyn Fn(&str) + Sync),
) -> Result<(Json, MarketplaceManifest), String> {
    let _ = progress;
    let known = store.known_marketplaces()?;
    let record = known
        .iter()
        .find(|record| record.get("id").and_then(Json::as_str) == Some(marketplace_id))
        .cloned()
        .ok_or_else(|| format!("Marketplace not found: {marketplace_id}"))?;
    if let Some(raw) = store.load_marketplace_manifest(marketplace_id)? {
        if let Ok(manifest) = parse_marketplace_manifest(&raw) {
            return Ok((record, manifest));
        }
    }
    let source = record_source_field(&record);
    let manifest = materialize_marketplace(
        store,
        http,
        &source,
        Some(marketplace_id),
        Some(marketplace_id),
    )
    .await?;
    let now = iso8601_now();
    let updated = json!({
        "id": marketplace_id,
        "name": manifest.name,
        "source": source,
        "description": manifest.description,
        "addedAt": now,
        "lastUpdated": now,
        "pluginCount": manifest.plugins.len(),
    });
    store.upsert_known_marketplace(updated)?;
    let records = store.known_marketplaces()?;
    let record = records
        .iter()
        .find(|candidate| candidate.get("id").and_then(Json::as_str) == Some(marketplace_id))
        .cloned()
        .unwrap_or(record);
    Ok((record, manifest))
}

/// Installs a marketplace plugin (plus dependency closure). Failures are returned as
/// `diagnostics` matching the upstream protocol.
pub async fn install_plugin(
    store: &PluginStore,
    http: &MarketplaceHttp,
    workspace: &str,
    marketplace_id: &str,
    plugin_name: &str,
    dry_run: bool,
    progress: &(dyn Fn(&str) + Sync),
) -> Json {
    let plugin_id = format!("{plugin_name}@{marketplace_id}");
    if let Err(error) = store.ensure_default_marketplaces() {
        return json!({
            "installedPlugins": [],
            "dependencyClosure": [],
            "diagnostics": [diagnostic("plugin_install_failed", error, "error", Some(&plugin_id))],
        });
    }
    let (record, manifest) =
        match ensure_marketplace_manifest_available_async(store, http, marketplace_id, progress)
            .await
        {
            Ok(found) => found,
            Err(error) => {
                let code = if error.starts_with("Marketplace not found") {
                    "plugin_not_found"
                } else if source_error_is_invalid_source(&error) {
                    "plugin_marketplace_invalid"
                } else {
                    "marketplace_refresh_failed"
                };
                return json!({
                    "installedPlugins": [],
                    "dependencyClosure": [],
                    "diagnostics": [diagnostic(code, error, "error", Some(&plugin_id))],
                });
            }
        };
    let _ = &record;
    let Some(root_entry) = manifest
        .plugins
        .iter()
        .find(|entry| entry.name == plugin_name)
    else {
        return json!({
            "installedPlugins": [],
            "dependencyClosure": [],
            "diagnostics": [diagnostic(
                "plugin_not_found",
                format!("Plugin not found in marketplace: {plugin_name}@{marketplace_id}"),
                "error",
                Some(&plugin_id),
            )],
        });
    };
    let closure = match resolve_dependency_closure(&manifest, root_entry) {
        Ok(closure) => closure,
        Err(diagnostics) => {
            return json!({
                "installedPlugins": [],
                "dependencyClosure": [],
                "diagnostics": diagnostics,
            });
        }
    };
    let base = source_base_for_record(store, &record);

    let mut resolved_entries: Vec<(usize, ResolvedEntryRoot)> = Vec::new();
    let mut diagnostics = Vec::new();
    for (index, entry) in closure.iter().enumerate() {
        let entry_id = format!("{}@{marketplace_id}", entry.name);
        match local_entry_root_with_manifest(store, marketplace_id, &base, entry) {
            Ok(resolved) => {
                let mut entry_diags = validate_resolved_entry(entry, &resolved, &entry_id);
                diagnostics.append(&mut entry_diags);
                resolved_entries.push((index, resolved));
            }
            Err(error) => {
                let code = if error.contains("escapes")
                    || error.starts_with("Unsupported plugin source")
                {
                    "plugin_root_not_found"
                } else if error.starts_with("Plugin manifest not found") {
                    "plugin_manifest_not_found"
                } else if error.starts_with("Invalid plugin manifest")
                    || error.starts_with("Plugin manifest")
                {
                    "plugin_manifest_invalid"
                } else {
                    "plugin_root_not_found"
                };
                diagnostics.push(diagnostic(code, error, "error", Some(&entry_id)));
            }
        }
    }
    if diagnostics
        .iter()
        .any(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"))
    {
        return json!({
            "installedPlugins": [],
            "dependencyClosure": [],
            "diagnostics": diagnostics,
        });
    }
    let closure_ids: Vec<String> = closure
        .iter()
        .map(|entry| format!("{}@{marketplace_id}", entry.name))
        .collect();
    if dry_run {
        return json!({
            "installedPlugins": [],
            "dependencyClosure": [],
            "diagnostics": diagnostics,
        });
    }

    // Copy each entry into the cache directory (deps first, then the root entry).
    let mut prepared: Vec<(InstalledRecord, ResolvedEntryRoot)> = Vec::new();
    for (index, resolved) in resolved_entries {
        let entry = closure[index];
        let entry_id = format!("{}@{marketplace_id}", entry.name);
        let version = resolved
            .manifest
            .version
            .clone()
            .or_else(|| entry.version.clone())
            .unwrap_or_else(|| "0.0.0".to_owned());
        let target = store.plugin_cache_dir(marketplace_id, &entry.name, &version);
        if !path_is_inside(&store.cache_root(), &target) {
            return json!({
                "installedPlugins": [],
                "dependencyClosure": [],
                "diagnostics": [diagnostic(
                    "plugin_root_not_found",
                    format!("Plugin cache path escapes plugin storage: {}", target.display()),
                    "error",
                    Some(&entry_id),
                )],
            });
        }
        let source_root = normalize_lexical(&resolved.root);
        if source_root != normalize_lexical(&target) {
            if let Err(error) = remove_dir_if_exists(&target)
                .and_then(|_| copy_dir_recursive(&source_root, &target))
            {
                return json!({
                    "installedPlugins": [],
                    "dependencyClosure": [],
                    "diagnostics": [diagnostic(
                        "plugin_install_failed",
                        format!("Failed to install {entry_id}: {error}"),
                        "error",
                        Some(&entry_id),
                    )],
                });
            }
        }
        let record = InstalledRecord {
            id: entry_id,
            name: entry.name.clone(),
            marketplace: marketplace_id.to_owned(),
            version,
            install_path: target.to_string_lossy().into_owned(),
            installed_at: iso8601_now(),
            scope: "user".to_owned(),
            source: Some(entry.source.clone()),
        };
        prepared.push((record, resolved));
    }

    let mut installed = match store.installed_records() {
        Ok(records) => records,
        Err(error) => {
            return json!({
                "installedPlugins": [],
                "dependencyClosure": [],
                "diagnostics": [diagnostic("plugin_install_failed", error, "error", Some(&plugin_id))],
            });
        }
    };
    for (record, _) in &prepared {
        if let Some(existing) = installed
            .iter_mut()
            .find(|existing| existing.id == record.id)
        {
            let installed_at = existing.installed_at.clone();
            *existing = record.clone();
            existing.installed_at = installed_at;
        } else {
            installed.push(record.clone());
        }
    }
    if let Err(error) = store.save_installed_records(&installed) {
        return json!({
            "installedPlugins": [],
            "dependencyClosure": [],
            "diagnostics": [diagnostic("plugin_install_failed", error, "error", Some(&plugin_id))],
        });
    }
    if marketplace_id == OFFICIAL_MARKETPLACE_ID {
        for (record, _) in &prepared {
            let _ = store.remove_suppressed_builtin(&record.id);
        }
    }
    if let Err(error) = store.enable_plugins_by_default_in_config(workspace, "user", &closure_ids) {
        return json!({
            "installedPlugins": [],
            "dependencyClosure": [],
            "diagnostics": [diagnostic("plugin_install_failed", error, "error", Some(&plugin_id))],
        });
    }

    let config = store.effective_config(workspace, None).unwrap_or_else(|_| {
        store
            .effective_config(workspace, Some("user"))
            .unwrap_or_else(|_| crate::plugin_store::EffectiveConfig {
                enabled: false,
                dirs: Vec::new(),
                workspace_dirs: Vec::new(),
                enabled_plugins: BTreeMap::new(),
                enabled_sources: BTreeMap::new(),
                options: BTreeMap::new(),
                option_sources: BTreeMap::new(),
                suppressed_builtins: Vec::new(),
                extra_known_marketplaces: BTreeMap::new(),
            })
    });
    let mut installed_plugins = Vec::new();
    for id in &closure_ids {
        if let Some(record) = installed.iter().find(|record| &record.id == id) {
            let enabled = config.enabled_plugins.get(id).copied().unwrap_or(true);
            installed_plugins.push(installed_summary(store, workspace, record, enabled, None));
        }
    }
    json!({
        "installedPlugins": installed_plugins,
        "dependencyClosure": closure_ids,
        "diagnostics": diagnostics,
    })
}

/// Uninstalls a plugin (or suppresses a built-in official plugin). Returns the removed summary.
pub fn uninstall_plugin(
    store: &PluginStore,
    workspace: &str,
    plugin_id: &str,
    remove_cache: bool,
    keep_data: bool,
) -> Result<Option<Json>, String> {
    let plugin_id = crate::plugin_store::canonical_plugin_id(plugin_id);
    let mut installed = store.installed_records()?;
    if let Some(position) = installed.iter().position(|record| record.id == plugin_id) {
        let record = installed.remove(position);
        store.save_installed_records(&installed)?;
        let config = store.effective_config(workspace, None).ok();
        let summary = installed_summary(
            store,
            workspace,
            &record,
            config
                .as_ref()
                .and_then(|config| config.enabled_plugins.get(&plugin_id).copied())
                .unwrap_or(false),
            None,
        );
        store.clear_plugin_config_state(workspace, &plugin_id)?;
        let _ = store.remove_suppressed_builtin(&plugin_id);
        if remove_cache {
            if !record.install_path.is_empty() {
                let install_path = normalize_lexical(Path::new(&record.install_path));
                if path_is_inside(&store.cache_root(), &install_path) {
                    remove_dir_if_exists(&install_path)?;
                }
            }
            if !keep_data {
                store.remove_plugin_data_dir(&plugin_id)?;
            }
        } else if !keep_data {
            // Cache is explicitly retained; data directory retention follows keepData.
        }
        return Ok(Some(summary));
    }
    // Built-in official plugins are suppressed rather than uninstalled.
    let outcome = store.list_plugins(workspace, None)?;
    let builtin = outcome
        .plugins
        .iter()
        .find(|plugin| plugin.id == plugin_id && plugin.source == "official");
    if let Some(builtin) = builtin {
        store.add_suppressed_builtin(&plugin_id)?;
        store.clear_plugin_config_state(workspace, &plugin_id)?;
        if !keep_data {
            store.remove_plugin_data_dir(&plugin_id)?;
        }
        let record = InstalledRecord {
            id: builtin.id.clone(),
            name: builtin.name.clone(),
            marketplace: builtin.marketplace.clone(),
            version: builtin.version.clone().unwrap_or_default(),
            install_path: builtin.root_path.clone(),
            installed_at: iso8601_now(),
            scope: "user".to_owned(),
            source: None,
        };
        return Ok(Some(installed_summary(
            store, workspace, &record, false, None,
        )));
    }
    Ok(None)
}

/// Updates an installed plugin by refreshing its marketplace and reinstalling it.
pub async fn update_plugin(
    store: &PluginStore,
    http: &MarketplaceHttp,
    workspace: &str,
    plugin_id: Option<&str>,
    marketplace_id: Option<&str>,
    progress: &(dyn Fn(&str) + Sync),
) -> Result<Json, String> {
    if let Some(plugin_id) = plugin_id {
        let installed = store.installed_records()?;
        let record = installed
            .iter()
            .find(|record| record.id == plugin_id)
            .cloned()
            .ok_or_else(|| format!("Plugin not installed: {plugin_id}"))?;
        let (_, refresh_diagnostics) =
            update_marketplaces(store, http, Some(&record.marketplace), progress).await?;
        let refresh_errors: Vec<Json> = refresh_diagnostics
            .into_iter()
            .filter(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"))
            .collect();
        if !refresh_errors.is_empty() {
            return Ok(json!({
                "installedPlugins": [],
                "dependencyClosure": [],
                "diagnostics": refresh_errors,
                "previousVersion": record.version,
            }));
        }
        let mut result = install_plugin(
            store,
            http,
            workspace,
            &record.marketplace,
            &record.name,
            false,
            progress,
        )
        .await;
        if let Some(object) = result.as_object_mut() {
            object.insert(
                "previousVersion".to_owned(),
                Json::String(record.version.clone()),
            );
        }
        return Ok(result);
    }
    if let Some(marketplace_id) = marketplace_id {
        let (_, diagnostics) =
            update_marketplaces(store, http, Some(marketplace_id), progress).await?;
        let installed = store.installed_records()?;
        let config = store.effective_config(workspace, None)?;
        let mut installed_plugins = Vec::new();
        let mut closure = Vec::new();
        for record in &installed {
            if record.marketplace == marketplace_id {
                let enabled = config
                    .enabled_plugins
                    .get(&record.id)
                    .copied()
                    .unwrap_or(false);
                installed_plugins.push(installed_summary(store, workspace, record, enabled, None));
                closure.push(record.id.clone());
            }
        }
        return Ok(json!({
            "installedPlugins": installed_plugins,
            "dependencyClosure": closure,
            "diagnostics": diagnostics,
        }));
    }
    Err("Either pluginId or marketplace must be provided".to_owned())
}

/// `validatePlugin`: source / marketplace+pluginName / empty.
pub async fn validate_plugin(
    store: &PluginStore,
    http: &MarketplaceHttp,
    workspace: &str,
    source: Option<&str>,
    marketplace_id: Option<&str>,
    plugin_name: Option<&str>,
) -> Json {
    let _ = workspace;
    let _ = store.ensure_default_marketplaces();
    let mut diagnostics: Vec<Json> = Vec::new();
    if let Some(source_input) = source {
        match parse_marketplace_source_input(source_input) {
            Err(error) => {
                diagnostics.push(diagnostic(
                    "plugin_marketplace_invalid",
                    error,
                    "error",
                    None,
                ));
            }
            Ok(source) => {
                let kind = source.get("source").and_then(Json::as_str).unwrap_or("");
                if kind == "file" || kind == "directory" {
                    match fetch_manifest_sync(&source) {
                        Ok(manifest) => {
                            let base = if kind == "file" {
                                source
                                    .get("path")
                                    .and_then(Json::as_str)
                                    .and_then(|path| {
                                        Path::new(path).parent().map(Path::to_path_buf)
                                    })
                                    .unwrap_or_else(|| PathBuf::from("."))
                            } else {
                                source
                                    .get("path")
                                    .and_then(Json::as_str)
                                    .map(PathBuf::from)
                                    .unwrap_or_else(|| PathBuf::from("."))
                            };
                            for entry in &manifest.plugins {
                                let entry_id = format!("{}@{}", entry.name, manifest.name);
                                match local_entry_root_with_manifest(
                                    store,
                                    &manifest.name,
                                    &base,
                                    entry,
                                ) {
                                    Ok(resolved) => {
                                        diagnostics.extend(validate_resolved_entry(
                                            entry, &resolved, &entry_id,
                                        ));
                                    }
                                    Err(error) => {
                                        let code = if error.contains("escapes") {
                                            "plugin_root_not_found"
                                        } else if error.starts_with("Plugin manifest not found") {
                                            "plugin_manifest_not_found"
                                        } else if error.starts_with("Invalid plugin manifest")
                                            || error.starts_with("Plugin manifest")
                                        {
                                            "plugin_manifest_invalid"
                                        } else {
                                            "plugin_root_not_found"
                                        };
                                        diagnostics.push(diagnostic(
                                            code,
                                            error,
                                            "error",
                                            Some(&entry_id),
                                        ));
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            diagnostics.push(diagnostic(
                                "plugin_marketplace_invalid",
                                error,
                                "error",
                                None,
                            ));
                        }
                    }
                } else {
                    match fetch_manifest_for_source(http, &source).await {
                        Ok(manifest) => {
                            for entry in &manifest.plugins {
                                let entry_id = format!("{}@{}", entry.name, manifest.name);
                                diagnostics.push(diagnostic(
                                    "plugin_validation_deferred",
                                    format!("Remote plugin validation is deferred until installation: {entry_id}"),
                                    "warning",
                                    Some(&entry_id),
                                ));
                            }
                        }
                        Err(error) => {
                            diagnostics.push(diagnostic(
                                "plugin_marketplace_invalid",
                                error,
                                "error",
                                None,
                            ));
                        }
                    }
                }
            }
        }
    } else if let (Some(marketplace_id), Some(plugin_name)) = (marketplace_id, plugin_name) {
        let plugin_id = format!("{plugin_name}@{marketplace_id}");
        match ensure_marketplace_manifest_available_async(store, http, marketplace_id, &|_| {})
            .await
        {
            Err(error) => {
                diagnostics.push(diagnostic(
                    "plugin_marketplace_invalid",
                    error,
                    "error",
                    Some(&plugin_id),
                ));
            }
            Ok((record, manifest)) => match manifest
                .plugins
                .iter()
                .find(|entry| entry.name == plugin_name)
            {
                None => diagnostics.push(diagnostic(
                    "plugin_not_found",
                    format!("Plugin not found in marketplace: {plugin_name}@{marketplace_id}"),
                    "error",
                    Some(&plugin_id),
                )),
                Some(entry) => {
                    let base = source_base_for_record(store, &record);
                    match local_entry_root_with_manifest(store, marketplace_id, &base, entry) {
                        Ok(resolved) => {
                            diagnostics
                                .extend(validate_resolved_entry(entry, &resolved, &plugin_id));
                        }
                        Err(error) => {
                            let code = if error.contains("escapes") {
                                "plugin_root_not_found"
                            } else if error.starts_with("Plugin manifest not found") {
                                "plugin_manifest_not_found"
                            } else if error.starts_with("Invalid plugin manifest")
                                || error.starts_with("Plugin manifest")
                            {
                                "plugin_manifest_invalid"
                            } else {
                                "plugin_root_not_found"
                            };
                            diagnostics.push(diagnostic(code, error, "error", Some(&plugin_id)));
                        }
                    }
                }
            },
        }
    }
    let ok = !diagnostics
        .iter()
        .any(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"));
    json!({
        "ok": ok,
        "diagnostics": diagnostics,
        "compatibility": compatibility_json(),
    })
}

/// `describePlugin`: returns component groups and manifest metadata.
pub async fn describe_plugin(
    store: &PluginStore,
    http: &MarketplaceHttp,
    workspace: &str,
    marketplace_id: &str,
    plugin_name: &str,
) -> Json {
    let plugin_id = format!("{plugin_name}@{marketplace_id}");
    let mut diagnostics: Vec<Json> = Vec::new();
    let mut root: Option<PathBuf> = None;
    if let Ok((record, manifest)) =
        ensure_marketplace_manifest_available_async(store, http, marketplace_id, &|_| {}).await
    {
        if let Some(entry) = manifest
            .plugins
            .iter()
            .find(|entry| entry.name == plugin_name)
        {
            let base = source_base_for_record(store, &record);
            if let Ok(resolved) =
                local_entry_root_with_manifest(store, marketplace_id, &base, entry)
            {
                root = Some(resolved.root);
            }
        }
    }
    if root.is_none() {
        if let Ok(installed) = store.installed_records() {
            if let Some(record) = installed.iter().find(|record| record.id == plugin_id) {
                if !record.install_path.is_empty() && is_dir(Path::new(&record.install_path)) {
                    root = Some(PathBuf::from(&record.install_path));
                }
            }
        }
    }
    let Some(root) = root else {
        let marketplace_exists = store
            .known_marketplaces()
            .map(|records| {
                records
                    .iter()
                    .any(|record| record.get("id").and_then(Json::as_str) == Some(marketplace_id))
            })
            .unwrap_or(false);
        let (code, message) = if marketplace_exists {
            (
                "plugin_not_found",
                format!("Plugin not found in marketplace: {plugin_name}@{marketplace_id}"),
            )
        } else {
            (
                "plugin_marketplace_invalid",
                format!("Marketplace not found: {marketplace_id}"),
            )
        };
        diagnostics.push(diagnostic(code, message, "error", Some(&plugin_id)));
        return json!({ "components": [], "diagnostics": diagnostics });
    };
    let mut components = Vec::new();
    let mut metadata: Option<Json> = None;
    match read_plugin_manifest(&root) {
        Ok((manifest_path, parsed)) => {
            let mut scan_diagnostics = Vec::new();
            let scan = scan_plugin_components(&root, &parsed.raw, &mut scan_diagnostics);
            for mut diag in scan_diagnostics {
                if let Some(object) = diag.as_object_mut() {
                    object.insert("pluginId".to_owned(), Json::String(plugin_id.clone()));
                }
                diagnostics.push(diag);
            }
            components = scan.components;
            let mut meta = Map::new();
            if let Some(author) = &parsed.author {
                meta.insert("author".to_owned(), Json::String(author.clone()));
            }
            if let Some(author_url) = &parsed.author_url {
                meta.insert("authorUrl".to_owned(), Json::String(author_url.clone()));
            }
            if let Some(homepage) = &parsed.homepage {
                meta.insert("homepage".to_owned(), Json::String(homepage.clone()));
            }
            if let Some(version) = &parsed.version {
                meta.insert("version".to_owned(), Json::String(version.clone()));
            }
            let _ = manifest_path;
            if !meta.is_empty() {
                metadata = Some(Json::Object(meta));
            }
        }
        Err(error) => {
            diagnostics.push(diagnostic(
                "plugin_manifest_invalid",
                error,
                "error",
                Some(&plugin_id),
            ));
        }
    }
    let _ = workspace;
    let mut result = Map::new();
    result.insert("components".to_owned(), Json::Array(components));
    if !diagnostics.is_empty() {
        result.insert("diagnostics".to_owned(), Json::Array(diagnostics));
    }
    if let Some(metadata) = metadata {
        result.insert("metadata".to_owned(), metadata);
    }
    Json::Object(result)
}

// ── reference catalog / suggested reference ──────────────────────────────────

/// Builds the workspace plugin reference catalog (`getPluginReferenceCatalog`).
pub fn build_reference_catalog(
    store: &PluginStore,
    workspace: &str,
    config_scope: Option<&str>,
) -> Result<Json, String> {
    let outcome = store.list_plugins(workspace, config_scope)?;
    let enabled_plugins: Vec<&PluginMetadata> = outcome
        .plugins
        .iter()
        .filter(|plugin| plugin.enabled && plugin.package_status.is_none())
        .collect();
    // Only enabled plugins that share a manifest name conflict with each other.
    let mut name_counts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for plugin in &enabled_plugins {
        name_counts
            .entry(plugin.name.clone())
            .or_default()
            .push(plugin.id.clone());
    }
    // Listings by plugin id from cached marketplaces.
    let mut listings: BTreeMap<String, Json> = BTreeMap::new();
    if let Ok(records) = store.known_marketplaces() {
        for record in &records {
            let marketplace = record.get("id").and_then(Json::as_str).unwrap_or("");
            if let Ok(Some(raw)) = store.load_marketplace_manifest(marketplace) {
                if let Ok(manifest) = parse_marketplace_manifest(&raw) {
                    for entry in &manifest.plugins {
                        let id = format!("{}@{}", entry.name, manifest.name);
                        if let Some(raw_entry) = entry.raw.as_object() {
                            if let Some(listing) = parse_entry_listing(raw_entry, false) {
                                listings.insert(id, listing);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut entries = Vec::new();
    for plugin in enabled_plugins {
        let conflicting: Vec<String> = name_counts
            .get(&plugin.name)
            .map(|ids| ids.iter().filter(|id| **id != plugin.id).cloned().collect())
            .unwrap_or_default();
        let mut entry = Map::new();
        entry.insert("pluginId".to_owned(), Json::String(plugin.id.clone()));
        entry.insert("name".to_owned(), Json::String(plugin.name.clone()));
        entry.insert(
            "marketplace".to_owned(),
            Json::String(plugin.marketplace.clone()),
        );
        let listing = listings.get(&plugin.id).and_then(Json::as_object);
        if let Some(listing) = listing {
            for key in ["icon", "displayName", "displayNameI18n", "descriptionI18n"] {
                if let Some(value) = listing.get(key) {
                    entry.insert(key.to_owned(), value.clone());
                }
            }
        }
        if let Some(description) = &plugin.description {
            entry.insert("description".to_owned(), Json::String(description.clone()));
        }
        entry.insert("enabled".to_owned(), Json::Bool(true));
        entry.insert(
            "conflictingPluginIds".to_owned(),
            Json::Array(conflicting.into_iter().map(Json::String).collect()),
        );
        let mut skills = Vec::new();
        let mut subagents = Vec::new();
        for group in &plugin.components {
            let kind = group.get("kind").and_then(Json::as_str).unwrap_or("");
            let items = group
                .get("items")
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default();
            for item in items {
                if let Some(name) = item.get("name").and_then(Json::as_str) {
                    match kind {
                        "skill" => skills.push(Json::String(format!("{}:{name}", plugin.name))),
                        "agent" => subagents.push(Json::String(name.to_owned())),
                        _ => {}
                    }
                }
            }
        }
        entry.insert("skillQualifiedNames".to_owned(), Json::Array(skills));
        entry.insert(
            "mcpServerNames".to_owned(),
            Json::Array(
                plugin
                    .mcp_server_names
                    .iter()
                    .cloned()
                    .map(Json::String)
                    .collect(),
            ),
        );
        entry.insert("subagentNames".to_owned(), Json::Array(subagents));
        entries.push(Json::Object(entry));
    }
    Ok(json!({
        "authority": "workspace",
        "plugins": entries,
    }))
}

fn suggested_unavailable(stable_id: &str, code: &str, message: &str) -> Json {
    json!({
        "stableId": stable_id,
        "status": "unavailable",
        "diagnostics": [diagnostic(code, message, "error", Some(stable_id))],
    })
}

/// `resolveSuggestedPluginReference`: trusted official-only resolution with refresh fallback.
pub async fn resolve_suggested_reference(
    store: &PluginStore,
    http: &MarketplaceHttp,
    workspace: &str,
    stable_id_input: &str,
    progress: &(dyn Fn(&str) + Sync),
) -> Json {
    let stable_id = stable_id_input.trim();
    let (plugin_name, marketplace) = match stable_id.rsplit_once('@') {
        Some((name, market)) => (name.to_owned(), market.to_owned()),
        None => (String::new(), String::new()),
    };
    let valid_chars = |value: &str| {
        let mut chars = value.chars();
        match chars.next() {
            Some(first) if first.is_ascii_alphanumeric() => {}
            _ => return false,
        }
        chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    };
    if plugin_name.is_empty()
        || marketplace != OFFICIAL_MARKETPLACE_ID
        || !valid_chars(&plugin_name)
    {
        return suggested_unavailable(
            stable_id,
            "plugin_suggested_reference_untrusted_source",
            "Suggested plugin is not from the trusted official zcode-plugins-official marketplace",
        );
    }
    let listing_for = |store: &PluginStore| -> Option<Json> {
        let raw = store
            .load_marketplace_manifest(OFFICIAL_MARKETPLACE_ID)
            .ok()
            .flatten()?;
        let manifest = parse_marketplace_manifest(&raw).ok()?;
        let entry = manifest
            .plugins
            .iter()
            .find(|entry| entry.name == plugin_name)?;
        let raw_entry = entry.raw.as_object()?;
        parse_entry_listing(raw_entry, true)
    };
    let make_actionable = |status: &str, diagnostics: Vec<Json>, listing: Option<Json>| -> Json {
        let mut map = Map::new();
        map.insert("stableId".to_owned(), Json::String(stable_id.to_owned()));
        map.insert("status".to_owned(), Json::String(status.to_owned()));
        map.insert("marketplace".to_owned(), Json::String(marketplace.clone()));
        map.insert("pluginName".to_owned(), Json::String(plugin_name.clone()));
        map.insert(
            "sourceTrust".to_owned(),
            Json::String("official".to_owned()),
        );
        if let Some(listing) = &listing {
            if let Some(icon) = listing.get("icon").and_then(Json::as_str) {
                map.insert("icon".to_owned(), Json::String(icon.to_owned()));
            }
            map.insert("listing".to_owned(), listing.clone());
        }
        map.insert("diagnostics".to_owned(), Json::Array(diagnostics));
        Json::Object(map)
    };

    let catalog = match build_reference_catalog(store, workspace, None) {
        Ok(catalog) => catalog,
        Err(error) => {
            return suggested_unavailable(stable_id, "marketplace_refresh_failed", &error);
        }
    };
    let entry = catalog
        .get("plugins")
        .and_then(Json::as_array)
        .and_then(|plugins| {
            plugins
                .iter()
                .find(|entry| entry.get("pluginId").and_then(Json::as_str) == Some(stable_id))
        })
        .cloned();
    if let Some(entry) = entry {
        let conflicting: Vec<String> = entry
            .get("conflictingPluginIds")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Json::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let listing = listing_for(store);
        if !conflicting.is_empty() {
            let diag = diagnostic(
                "plugin_suggested_reference_conflict",
                format!(
                    "Suggested plugin conflicts with enabled plugins: {}",
                    conflicting.join(", ")
                ),
                "error",
                Some(stable_id),
            );
            return make_actionable("conflict", vec![diag], listing);
        }
        let enabled = entry
            .get("enabled")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let status = if enabled { "ready" } else { "disabled" };
        return make_actionable(status, Vec::new(), listing);
    }

    // Not installed/enabled: refresh the official marketplace and re-check its listing.
    progress("refreshing");
    match update_marketplaces(store, http, Some(OFFICIAL_MARKETPLACE_ID), &|_| {}).await {
        Err(error) => {
            return suggested_unavailable(stable_id, "marketplace_refresh_failed", &error);
        }
        Ok((_, diagnostics)) => {
            if let Some(diag) = diagnostics
                .iter()
                .find(|diag| diag.get("severity").and_then(Json::as_str) == Some("error"))
            {
                let message = diag
                    .get("message")
                    .and_then(Json::as_str)
                    .unwrap_or("Failed to refresh the official marketplace");
                return suggested_unavailable(stable_id, "marketplace_refresh_failed", message);
            }
        }
    }
    match listing_for(store) {
        Some(listing) => make_actionable("missing", Vec::new(), Some(listing)),
        None => suggested_unavailable(
            stable_id,
            "plugin_suggested_reference_not_listed",
            "Suggested plugin is no longer listed in the official marketplace",
        ),
    }
}
