//! Wire-compatible types for the remote connection session contract.
//!
//! Shapes mirror `ui/vendor/witcode/shared/src/platform.ts`,
//! `remoteTarget.ts` and `validation.ts`. Secrets are held in transient input
//! types whose `Debug` output is redacted, and are stripped before any target
//! is stored, returned or logged.

use std::fmt;

use serde::{Serialize, Serializer};
use serde_json::{json, Map, Value as Json};
use witcode_remote::error::{ServiceError, ServiceResult};
use witcode_remote::identity::{
    build_remote_workspace_identity, build_server_remote_workspace_identity,
};
use witcode_remote::model::{
    expect_object, is_valid_wsl_user, optional_bool_field, optional_raw_string_field,
    optional_text_field, parse_remote_target_snapshot, reject_unknown_fields, text_field,
    DockerTarget as RemoteDocker, ProfileTarget, RemoteTargetSnapshot,
    SshTarget as RemoteSshTarget, WslTarget as RemoteWslTarget,
};

/// Re-exported resource package selection (mirrors `remoteResourcePackages.ts`).
pub type ResourcePackages = witcode_remote::ResourcePackages;

pub const CONNECT_TRIGGERS: [&str; 3] = ["new", "reconnect", "restore"];
pub const WORKSPACE_PURPOSES: [&str; 2] = ["project", "conversation"];
pub const DEFAULT_SSH_PORT: u16 = 22;

/// A validated, secret-free remote target safe to store or return to renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTarget {
    Ssh(SshTarget),
    Wsl(WslTarget),
    Docker(DockerTarget),
    Server(ServerTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub port: Option<u16>,
    pub username: String,
    pub ssh_config_alias: Option<String>,
    pub private_key_path: Option<String>,
    pub asset_install_mode: Option<String>,
    pub resource_packages: Option<ResourcePackages>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslTarget {
    pub distro: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerTarget {
    pub container: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerTarget {
    pub url: String,
    pub name: Option<String>,
    pub workspace_path: Option<String>,
    pub server_id: Option<String>,
}

/// Transient secrets accepted with a connect request. Never stored in a
/// session, never logged and never returned in any result.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TransientSecrets {
    pub password: Option<String>,
    pub private_key_passphrase: Option<String>,
    pub token: Option<String>,
}

impl fmt::Debug for TransientSecrets {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TransientSecrets")
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field(
                "private_key_passphrase",
                &self.private_key_passphrase.as_ref().map(|_| "[redacted]"),
            )
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

impl TransientSecrets {
    pub fn is_empty(&self) -> bool {
        self.password.as_deref().unwrap_or("").is_empty()
            && self
                .private_key_passphrase
                .as_deref()
                .unwrap_or("")
                .is_empty()
            && self.token.as_deref().unwrap_or("").is_empty()
    }

    /// Exact secret values that must be redacted from logs and error strings.
    /// Mirrors `witcode_remote::ResolvedTarget::secret_values` (including SSH key
    /// paths) and adds the server token.
    pub fn secret_values(&self, target: &RemoteTarget) -> Vec<String> {
        let mut values = Vec::new();
        for secret in [
            self.password.as_deref(),
            self.private_key_passphrase.as_deref(),
            self.token.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !secret.is_empty() {
                values.push(secret.to_owned());
            }
        }
        if let RemoteTarget::Ssh(ssh) = target {
            if let Some(path) = ssh.private_key_path.as_deref() {
                if !path.is_empty() {
                    values.push(path.to_owned());
                }
            }
        }
        values
    }
}

/// Raw connect options as received from the renderer. Holds transient secrets;
/// call [`RemoteTargetInput::strip_secrets`] before persisting or logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTargetInput {
    Ssh(SshInput),
    Wsl(WslTarget),
    Docker(DockerTarget),
    Server(ServerInput),
}

#[derive(Clone, PartialEq, Eq)]
pub struct SshInput {
    pub host: String,
    pub port: Option<u16>,
    pub username: String,
    pub ssh_config_alias: Option<String>,
    pub private_key_path: Option<String>,
    pub asset_install_mode: Option<String>,
    pub resource_packages: Option<ResourcePackages>,
    pub password: Option<String>,
    pub private_key_passphrase: Option<String>,
}

impl fmt::Debug for SshInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SshInput")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("ssh_config_alias", &self.ssh_config_alias)
            .field("private_key_path", &self.private_key_path)
            .field("asset_install_mode", &self.asset_install_mode)
            .field("resource_packages", &self.resource_packages)
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field(
                "private_key_passphrase",
                &self.private_key_passphrase.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ServerInput {
    pub url: String,
    pub name: Option<String>,
    pub token: Option<String>,
    pub workspace_path: Option<String>,
    pub server_id: Option<String>,
}

impl fmt::Debug for ServerInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerInput")
            .field("url", &self.url)
            .field("name", &self.name)
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .field("workspace_path", &self.workspace_path)
            .field("server_id", &self.server_id)
            .finish()
    }
}

impl RemoteTargetInput {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Ssh(_) => "ssh",
            Self::Wsl(_) => "wsl",
            Self::Docker(_) => "docker",
            Self::Server(_) => "server",
        }
    }

    /// Parses a `RemoteTarget` JSON payload (`remoteTargetSchema`), rejecting
    /// unknown fields and invalid targets.
    pub fn from_json(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "remoteTarget")?;
        let kind = match obj.get("kind") {
            Some(Json::String(kind)) => kind.as_str(),
            _ => return Err(ServiceError::new("remoteTarget.kind must be a string")),
        };
        let mut sanitized = obj.clone();
        let mut secrets = TransientSecrets::default();
        match kind {
            "ssh" => {
                reject_unknown_fields(
                    obj,
                    &[
                        "kind",
                        "host",
                        "port",
                        "username",
                        "sshConfigAlias",
                        "password",
                        "privateKeyPath",
                        "privateKeyPassphrase",
                        "assetInstallMode",
                        "resourcePackages",
                    ],
                    "remoteTarget",
                )?;
                secrets.password = optional_raw_string_field(obj, "password", "remoteTarget")?;
                secrets.private_key_passphrase =
                    optional_raw_string_field(obj, "privateKeyPassphrase", "remoteTarget")?;
                sanitized.remove("password");
                sanitized.remove("privateKeyPassphrase");
            }
            "wsl" => {
                reject_unknown_fields(obj, &["kind", "distro", "user"], "remoteTarget")?;
                if let Some(user) = optional_raw_string_field(obj, "user", "remoteTarget")? {
                    let trimmed = user.trim();
                    if !trimmed.is_empty() && !is_valid_wsl_user(trimmed) {
                        return Err(ServiceError::new("remoteTarget.user: Invalid WSL user"));
                    }
                }
            }
            "docker" => {
                reject_unknown_fields(obj, &["kind", "container"], "remoteTarget")?;
            }
            "server" => {
                reject_unknown_fields(
                    obj,
                    &["kind", "url", "name", "token", "workspacePath", "serverId"],
                    "remoteTarget",
                )?;
                secrets.token = optional_raw_string_field(obj, "token", "remoteTarget")?;
                sanitized.remove("token");
            }
            other => {
                return Err(ServiceError::new(format!(
                    "remoteTarget: unsupported target kind '{other}'"
                )))
            }
        }
        // Reuse witcode-remote's strict target parser for validation (ports,
        // install modes, resource packages, WSL users and URL syntax).
        let snapshot = parse_remote_target_snapshot(&Json::Object(sanitized), "remoteTarget")?;
        match snapshot {
            RemoteTargetSnapshot::Ssh(ssh) => Ok(Self::Ssh(SshInput {
                host: ssh.host,
                port: ssh.port,
                username: ssh.username,
                ssh_config_alias: ssh.ssh_config_alias,
                private_key_path: ssh.private_key_path,
                asset_install_mode: ssh.asset_install_mode,
                resource_packages: ssh.resource_packages,
                password: secrets.password,
                private_key_passphrase: secrets.private_key_passphrase,
            })),
            RemoteTargetSnapshot::Wsl(wsl) => Ok(Self::Wsl(WslTarget {
                distro: wsl.distro,
                user: wsl
                    .user
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned),
            })),
            RemoteTargetSnapshot::Docker(docker) => Ok(Self::Docker(DockerTarget {
                container: docker.container,
            })),
            RemoteTargetSnapshot::Server(server) => {
                validate_server_url(&server.url)?;
                Ok(Self::Server(ServerInput {
                    url: server.url,
                    name: server.name,
                    token: secrets.token,
                    workspace_path: server.workspace_path,
                    server_id: server.server_id,
                }))
            }
        }
    }

    /// Splits transient secrets from the persistent-value target
    /// (`stripRemoteTargetSecrets` semantics).
    pub fn strip_secrets(self) -> (RemoteTarget, TransientSecrets) {
        match self {
            Self::Ssh(input) => (
                RemoteTarget::Ssh(SshTarget {
                    host: input.host,
                    port: input.port,
                    username: input.username,
                    ssh_config_alias: input.ssh_config_alias,
                    private_key_path: input.private_key_path,
                    asset_install_mode: input.asset_install_mode,
                    resource_packages: input.resource_packages,
                }),
                TransientSecrets {
                    password: input.password,
                    private_key_passphrase: input.private_key_passphrase,
                    token: None,
                },
            ),
            Self::Wsl(target) => (RemoteTarget::Wsl(target), TransientSecrets::default()),
            Self::Docker(target) => (RemoteTarget::Docker(target), TransientSecrets::default()),
            Self::Server(input) => (
                RemoteTarget::Server(ServerTarget {
                    url: sanitize_server_url_for_storage(&input.url),
                    name: input.name,
                    workspace_path: input.workspace_path,
                    server_id: input.server_id,
                }),
                TransientSecrets {
                    password: None,
                    private_key_passphrase: None,
                    token: input.token,
                },
            ),
        }
    }
}

impl RemoteTarget {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Ssh(_) => "ssh",
            Self::Wsl(_) => "wsl",
            Self::Docker(_) => "docker",
            Self::Server(_) => "server",
        }
    }

    /// Human-readable label that never contains credentials, URLs or paths.
    pub fn log_label(&self) -> String {
        match self {
            Self::Ssh(ssh) => {
                format!("ssh {}@{}", ssh.username, ssh.host)
            }
            Self::Wsl(wsl) => {
                format!("wsl {}", wsl.distro.as_deref().unwrap_or("default"))
            }
            Self::Docker(docker) => format!("docker {}", docker.container),
            Self::Server(server) => {
                let name = server
                    .name
                    .as_deref()
                    .or(server.server_id.as_deref())
                    .unwrap_or("endpoint");
                format!("server {name}")
            }
        }
    }

    /// Stable key used to reuse an established live connection. Never includes
    /// credentials.
    pub fn connection_key(&self) -> String {
        match self {
            Self::Ssh(ssh) => format!(
                "ssh:{}:{}:{}",
                ssh.host.trim().to_lowercase(),
                ssh.port.unwrap_or(DEFAULT_SSH_PORT),
                ssh.username.trim()
            ),
            Self::Wsl(wsl) => format!(
                "wsl:{}:{}",
                wsl.distro
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("default"),
                wsl.user
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("default")
            ),
            Self::Docker(docker) => format!("docker:{}", docker.container.trim()),
            Self::Server(server) => {
                format!("server:{}", server.url.trim().trim_end_matches('/'))
            }
        }
    }

    /// Serializes the secret-free target in `RemoteTarget` contract shape.
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        match self {
            Self::Ssh(ssh) => {
                map.insert("kind".to_owned(), Json::String("ssh".to_owned()));
                map.insert("host".to_owned(), Json::String(ssh.host.clone()));
                if let Some(port) = ssh.port {
                    map.insert("port".to_owned(), Json::from(port));
                }
                map.insert("username".to_owned(), Json::String(ssh.username.clone()));
                if let Some(alias) = &ssh.ssh_config_alias {
                    map.insert("sshConfigAlias".to_owned(), Json::String(alias.clone()));
                }
                if let Some(path) = &ssh.private_key_path {
                    map.insert("privateKeyPath".to_owned(), Json::String(path.clone()));
                }
                if let Some(mode) = &ssh.asset_install_mode {
                    map.insert("assetInstallMode".to_owned(), Json::String(mode.clone()));
                }
                if let Some(packages) = &ssh.resource_packages {
                    let mut package_map = Map::new();
                    if let Some(ids) = &packages.selected_package_ids {
                        package_map.insert(
                            "selectedPackageIds".to_owned(),
                            Json::Array(ids.iter().cloned().map(Json::String).collect()),
                        );
                    }
                    map.insert("resourcePackages".to_owned(), Json::Object(package_map));
                }
            }
            Self::Wsl(wsl) => {
                map.insert("kind".to_owned(), Json::String("wsl".to_owned()));
                if let Some(distro) = &wsl.distro {
                    map.insert("distro".to_owned(), Json::String(distro.clone()));
                }
                if let Some(user) = &wsl.user {
                    map.insert("user".to_owned(), Json::String(user.clone()));
                }
            }
            Self::Docker(docker) => {
                map.insert("kind".to_owned(), Json::String("docker".to_owned()));
                map.insert(
                    "container".to_owned(),
                    Json::String(docker.container.clone()),
                );
            }
            Self::Server(server) => {
                map.insert("kind".to_owned(), Json::String("server".to_owned()));
                map.insert("url".to_owned(), Json::String(server.url.clone()));
                if let Some(name) = &server.name {
                    map.insert("name".to_owned(), Json::String(name.clone()));
                }
                if let Some(path) = &server.workspace_path {
                    map.insert("workspacePath".to_owned(), Json::String(path.clone()));
                }
                if let Some(id) = &server.server_id {
                    map.insert("serverId".to_owned(), Json::String(id.clone()));
                }
            }
        }
        Json::Object(map)
    }
}

impl Serialize for RemoteTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

fn invalid_server_url() -> ServiceError {
    ServiceError::new("remoteTarget.url must be a valid URL")
}

/// Components of a validated server endpoint URL (`scheme://host[:port][/path]`).
///
/// The host never includes brackets for IPv6 literals; `authority` preserves the exact
/// `host[:port]` representation for the HTTP `Host` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedServerUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub authority: String,
    pub path: String,
}

fn default_server_port(scheme: &str) -> u16 {
    match scheme {
        "https" | "wss" => 443,
        _ => 80,
    }
}

pub(crate) fn parse_validated_server_url(url: &str) -> ServiceResult<ParsedServerUrl> {
    validate_server_url(url)?;
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(invalid_server_url)?;
    let scheme = scheme.to_ascii_lowercase();
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']').ok_or_else(invalid_server_url)?;
        let host = &rest[..close];
        let after = &rest[close + 1..];
        let port = if let Some(port_raw) = after.strip_prefix(':') {
            parse_server_port(port_raw)?
        } else {
            default_server_port(&scheme)
        };
        (host.to_owned(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port_raw)) => (host.to_owned(), parse_server_port(port_raw)?),
            None => (authority.to_owned(), default_server_port(&scheme)),
        }
    };
    Ok(ParsedServerUrl {
        scheme,
        host,
        port,
        authority: authority.to_owned(),
        path: path.to_owned(),
    })
}

/// Strict server endpoint URL validation (`scheme://host[:port][/path]`).
///
/// Only `http`, `https`, `ws` and `wss` are accepted. Userinfo, query
/// strings, fragments, backslashes, whitespace/control characters, empty or
/// invalid ports and malformed hosts are rejected so no embedded credentials
/// or query secrets can be stored or echoed back to the renderer.
fn validate_server_url(url: &str) -> ServiceResult<()> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid_server_url());
    }
    if trimmed.contains('\\') {
        return Err(invalid_server_url());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(invalid_server_url());
    };
    let mut scheme_chars = scheme.chars();
    let valid_scheme = matches!(scheme_chars.next(), Some(ch) if ch.is_ascii_alphabetic())
        && scheme_chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'));
    if !valid_scheme {
        return Err(invalid_server_url());
    }
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return Err(ServiceError::new(
            "remoteTarget.url must use http, https, ws or wss",
        ));
    }
    if rest.contains('?') || rest.contains('#') {
        return Err(ServiceError::new(
            "remoteTarget.url must not include a query string or fragment",
        ));
    }
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(invalid_server_url());
    }
    if authority.contains('@') {
        return Err(ServiceError::new(
            "remoteTarget.url must be a valid URL without embedded credentials",
        ));
    }
    validate_server_authority(authority)?;
    validate_server_path(path)
}

fn validate_server_authority(authority: &str) -> ServiceResult<()> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err(invalid_server_url());
        };
        let literal = &rest[..close];
        let after = &rest[close + 1..];
        literal
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| invalid_server_url())?;
        if !after.is_empty() {
            let port_raw = after.strip_prefix(':').ok_or_else(invalid_server_url)?;
            parse_server_port(port_raw)?;
        }
        return Ok(());
    }
    let (host, port_raw) = match authority.rsplit_once(':') {
        Some((host, port_raw)) => {
            if host.contains(':') {
                return Err(invalid_server_url());
            }
            (host, Some(port_raw))
        }
        None => (authority, None),
    };
    if let Some(port_raw) = port_raw {
        parse_server_port(port_raw)?;
    }
    validate_server_hostname(host)
}

fn parse_server_port(raw: &str) -> ServiceResult<u16> {
    if raw.is_empty() || raw.len() > 5 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_server_url());
    }
    let port = raw.parse::<u16>().map_err(|_| invalid_server_url())?;
    if port == 0 {
        return Err(invalid_server_url());
    }
    Ok(port)
}

fn validate_server_hostname(host: &str) -> ServiceResult<()> {
    if host.is_empty() || host.len() > 253 {
        return Err(invalid_server_url());
    }
    let labels: Vec<&str> = host.split('.').collect();
    let looks_ipv4 = labels
        .iter()
        .all(|label| !label.is_empty() && label.bytes().all(|byte| byte.is_ascii_digit()));
    if looks_ipv4 {
        if labels.len() != 4 {
            return Err(invalid_server_url());
        }
        for label in labels {
            if label.len() > 3 || label.parse::<u8>().is_err() {
                return Err(invalid_server_url());
            }
        }
        return Ok(());
    }
    for label in labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(invalid_server_url());
        }
    }
    Ok(())
}

fn validate_server_path(path: &str) -> ServiceResult<()> {
    if path.is_empty() || path == "/" {
        return Ok(());
    }
    if path.contains("//") || path.contains("..") {
        return Err(invalid_server_url());
    }
    if has_encoded_path_special(path) {
        return Err(invalid_server_url());
    }
    let mut decoded = path.to_owned();
    for _ in 0..2 {
        if has_encoded_path_special(&decoded) {
            return Err(invalid_server_url());
        }
        let next = percent_decode_path(&decoded);
        let introduced_slash = next.matches('/').count() != decoded.matches('/').count();
        if introduced_slash
            || next.contains("..")
            || next.contains("//")
            || next.contains('\\')
            || next.contains('?')
            || next.contains('#')
            || next.chars().any(char::is_control)
        {
            return Err(invalid_server_url());
        }
        decoded = next;
    }
    Ok(())
}

/// Rejects percent-encodings of dot, slash, backslash and `%` itself (`%2e`,
/// `%2f`, `%5c`, `%25`, any case) in a server URL path so encoded
/// traversal/separator variants cannot sneak through a decoder or reverse
/// proxy. Mirrors `witcode-web-remote`'s `has_encoded_path_special` baseline.
fn has_encoded_path_special(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == b'%' {
            let hi = (bytes[index + 1] as char).to_ascii_lowercase();
            let lo = (bytes[index + 2] as char).to_ascii_lowercase();
            if matches!((hi, lo), ('2', 'e') | ('2', 'f') | ('5', 'c') | ('2', '5')) {
                return true;
            }
            index += 3;
            continue;
        }
        index += 1;
    }
    false
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hi = (bytes[index + 1] as char).to_digit(16);
            let lo = (bytes[index + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Defense-in-depth scrub for targets constructed without `from_json`: never
/// persist or return embedded userinfo, query strings or fragments in a
/// server URL.
fn sanitize_server_url_for_storage(url: &str) -> String {
    let trimmed = url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_owned();
    };
    let without_query_or_fragment = match rest.find(['?', '#']) {
        Some(index) => &rest[..index],
        None => rest,
    };
    let (authority, path) = match without_query_or_fragment.find('/') {
        Some(index) => (
            &without_query_or_fragment[..index],
            &without_query_or_fragment[index..],
        ),
        None => (without_query_or_fragment, ""),
    };
    let host = match authority.rsplit_once('@') {
        Some((_, host)) => host,
        None => authority,
    };
    format!("{scheme}://{host}{path}")
}

fn server_identity_id(target: &ServerTarget, source_server_id: Option<&str>) -> String {
    if let Some(id) = source_server_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return id.to_owned();
    }
    if let Some(id) = target
        .server_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return id.to_owned();
    }
    if let Some(name) = target
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return name.to_owned();
    }
    if let Some((_, rest)) = target.url.trim().split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = if let Some(stripped) = authority.strip_prefix('[') {
            stripped.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        if !host.is_empty() {
            return host.to_owned();
        }
    }
    target.url.trim().to_owned()
}

/// Computes the authoritative remote workspace identity for a target.
pub fn compute_workspace_identity(
    target: &RemoteTarget,
    source_server_id: Option<&str>,
    workspace_path: &str,
    resolved_wsl: Option<&ResolvedWslTarget>,
) -> ServiceResult<String> {
    match target {
        RemoteTarget::Server(server) => build_server_remote_workspace_identity(
            &server_identity_id(server, source_server_id),
            workspace_path,
        )
        .map_err(ServiceError::new),
        RemoteTarget::Ssh(ssh) => {
            let profile = ProfileTarget::Ssh(RemoteSshTarget {
                host: ssh.host.clone(),
                port: ssh.port,
                username: ssh.username.clone(),
                ssh_config_alias: ssh.ssh_config_alias.clone(),
                private_key_path: ssh.private_key_path.clone(),
                asset_install_mode: ssh.asset_install_mode.clone(),
                resource_packages: ssh.resource_packages.clone(),
                password_credential_key: None,
                private_key_passphrase_credential_key: None,
            });
            Ok(build_remote_workspace_identity(workspace_path, &profile))
        }
        RemoteTarget::Wsl(wsl) => {
            let distro = resolved_wsl
                .map(|resolved| resolved.distro.clone())
                .or_else(|| wsl.distro.clone())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let user = resolved_wsl
                .map(|resolved| resolved.user.clone())
                .or_else(|| wsl.user.clone())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let profile = ProfileTarget::Wsl(RemoteWslTarget { distro, user });
            Ok(build_remote_workspace_identity(workspace_path, &profile))
        }
        RemoteTarget::Docker(docker) => {
            let profile = ProfileTarget::Docker(RemoteDocker {
                container: docker.container.clone(),
            });
            Ok(build_remote_workspace_identity(workspace_path, &profile))
        }
    }
}

/// WSL identity confirmed by the host. Serializes as `{kind:"wsl",distro,user}`
/// (`Required<WSLConnectOptions>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWslTarget {
    pub distro: String,
    pub user: String,
}

impl Serialize for ResolvedWslTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = Map::new();
        map.insert("kind".to_owned(), Json::String("wsl".to_owned()));
        map.insert("distro".to_owned(), Json::String(self.distro.clone()));
        map.insert("user".to_owned(), Json::String(self.user.clone()));
        Json::Object(map).serialize(serializer)
    }
}

/// Optional connect context (`connectRemote(options, requestId?, context?)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectRemoteContext {
    pub workspace_path: Option<String>,
    pub workspace_identity: Option<String>,
    pub connect_trigger: Option<String>,
    pub confirm_source_server_install: bool,
}

impl ConnectRemoteContext {
    pub fn from_json(value: Option<&Json>) -> ServiceResult<Self> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        if value.is_null() {
            return Ok(Self::default());
        }
        let obj = expect_object(value, "connectRemoteContext")?;
        reject_unknown_fields(
            obj,
            &[
                "workspacePath",
                "workspaceIdentity",
                "connectTrigger",
                "confirmSourceServerInstall",
            ],
            "connectRemoteContext",
        )?;
        let connect_trigger = optional_text_field(obj, "connectTrigger", "connectRemoteContext")?;
        if let Some(trigger) = &connect_trigger {
            if !CONNECT_TRIGGERS.contains(&trigger.as_str()) {
                return Err(ServiceError::new(format!(
                    "connectRemoteContext.connectTrigger must be one of {}",
                    CONNECT_TRIGGERS.join(", ")
                )));
            }
        }
        Ok(Self {
            workspace_path: optional_text_field(obj, "workspacePath", "connectRemoteContext")?,
            workspace_identity: optional_text_field(
                obj,
                "workspaceIdentity",
                "connectRemoteContext",
            )?,
            connect_trigger,
            confirm_source_server_install: optional_bool_field(
                obj,
                "confirmSourceServerInstall",
                "connectRemoteContext",
            )?
            .unwrap_or(false),
        })
    }
}

/// `connectRemote` result (`Promise<{ success; error?; ... }>`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectRemoteResult {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reused_connection_target: Option<RemoteTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_wsl_target: Option<ResolvedWslTarget>,
}

impl ConnectRemoteResult {
    pub fn failure(
        message: impl Into<String>,
        reason_code: Option<String>,
        retryable: Option<bool>,
    ) -> Self {
        Self {
            success: false,
            error: Some(message.into()),
            reason_code,
            retryable,
            session_id: None,
            reused_connection_target: None,
            profile_id: None,
            resolved_wsl_target: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspacePurpose {
    Project,
    Conversation,
}

impl WorkspacePurpose {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "project" => Some(Self::Project),
            "conversation" => Some(Self::Conversation),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindRemoteWorkspaceSessionContextRequest {
    pub remote_session_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub workspace_purpose: Option<WorkspacePurpose>,
}

impl BindRemoteWorkspaceSessionContextRequest {
    pub fn from_json(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "bindRemoteWorkspaceSessionContext")?;
        reject_unknown_fields(
            obj,
            &[
                "remoteSessionId",
                "workspacePath",
                "workspaceIdentity",
                "workspacePurpose",
            ],
            "bindRemoteWorkspaceSessionContext",
        )?;
        let remote_session_id =
            text_field(obj, "remoteSessionId", "bindRemoteWorkspaceSessionContext")?;
        let workspace_path = text_field(obj, "workspacePath", "bindRemoteWorkspaceSessionContext")?;
        let workspace_identity = optional_text_field(
            obj,
            "workspaceIdentity",
            "bindRemoteWorkspaceSessionContext",
        )?;
        let workspace_purpose = match optional_text_field(
            obj,
            "workspacePurpose",
            "bindRemoteWorkspaceSessionContext",
        )? {
            None => None,
            Some(purpose) => Some(WorkspacePurpose::parse(&purpose).ok_or_else(|| {
                ServiceError::new(format!(
                    "bindRemoteWorkspaceSessionContext.workspacePurpose must be one of {}",
                    WORKSPACE_PURPOSES.join(", ")
                ))
            })?),
        };
        Ok(Self {
            remote_session_id,
            workspace_path,
            workspace_identity,
            workspace_purpose,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindRemoteWorkspaceSessionContextResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_server_id: Option<String>,
    pub remote_session_id: String,
    pub workspace_path: String,
    pub workspace_identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_purpose: Option<WorkspacePurpose>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_workspace_identity: Option<String>,
}

/// Structured bind IPC result (`BindRemoteWorkspaceSessionContextIpcResult`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum BindRemoteWorkspaceSessionContextIpcResult {
    Success(BindRemoteWorkspaceSessionContextSuccess),
    Failure(BindRemoteWorkspaceSessionContextFailure),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BindRemoteWorkspaceSessionContextSuccess {
    pub success: bool,
    pub result: BindRemoteWorkspaceSessionContextResult,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindRemoteWorkspaceSessionContextFailure {
    pub success: bool,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

impl BindRemoteWorkspaceSessionContextIpcResult {
    pub fn success(result: BindRemoteWorkspaceSessionContextResult) -> Self {
        Self::Success(BindRemoteWorkspaceSessionContextSuccess {
            success: true,
            result,
        })
    }

    pub fn failure(error: &RemoteSessionError) -> Self {
        Self::Failure(BindRemoteWorkspaceSessionContextFailure {
            success: false,
            error: error.message.clone(),
            reason_code: error.code.clone(),
            retryable: error.retryable,
        })
    }

    pub fn into_result(
        self,
    ) -> Result<BindRemoteWorkspaceSessionContextResult, RemoteSessionError> {
        match self {
            Self::Success(success) => Ok(success.result),
            Self::Failure(failure) => Err(RemoteSessionError {
                message: failure.error,
                code: failure.reason_code,
                retryable: failure.retryable,
            }),
        }
    }
}

/// Error returned by host-side session operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSessionError {
    pub message: String,
    pub code: Option<String>,
    pub retryable: Option<bool>,
}

impl RemoteSessionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            retryable: None,
        }
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }

    pub fn from_service(error: ServiceError) -> Self {
        Self {
            message: error.message,
            code: error.code,
            retryable: error.retryable,
        }
    }
}

impl fmt::Display for RemoteSessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RemoteSessionError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteLogLevel {
    Info,
    Warn,
    Error,
}

/// `RemoteConnectionRuntimeLog` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConnectionRuntimeLog {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub level: RemoteLogLevel,
    pub source: String,
    pub message: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RemoteSessionClosedReason {
    #[serde(rename = "host-exit")]
    HostExit,
}

/// `RemoteSessionClosedEvent` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionClosedEvent {
    pub session_id: String,
    pub reason: RemoteSessionClosedReason,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recoverable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_budget_exhausted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

/// `RemoteSessionReconnectedEvent` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionReconnectedEvent {
    pub previous_session_id: String,
    pub session_id: String,
    pub workspace_path: String,
    pub workspace_identity: String,
}

/// Result of `requestSourceSettingsAttachment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSettingsAttachmentResult {
    pub attachment_id: String,
}

/// `ServerInfo.capabilities` projection used for capability gating.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerCapabilities {
    pub desktop_continuous: bool,
    pub websocket_rpc: bool,
    pub managed_worktrees: bool,
    pub raw: Json,
}

impl Default for ServerCapabilities {
    fn default() -> Self {
        Self {
            desktop_continuous: false,
            websocket_rpc: false,
            managed_worktrees: false,
            raw: json!({}),
        }
    }
}

impl ServerCapabilities {
    pub fn from_json(value: &Json) -> Self {
        let flag = |key: &str| value.get(key).and_then(Json::as_bool).unwrap_or(false);
        Self {
            desktop_continuous: flag("desktopContinuous"),
            websocket_rpc: flag("websocketRpc"),
            managed_worktrees: flag("managedWorktrees"),
            raw: value.clone(),
        }
    }

    /// Source settings attachments ride on the continuous desktop RPC
    /// connection and therefore require both capabilities.
    pub fn supports_source_settings_attachment(&self) -> bool {
        self.desktop_continuous && self.websocket_rpc
    }

    pub fn flag(&self, key: &str) -> bool {
        self.raw.get(key).and_then(Json::as_bool).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_strips_ssh_secrets() {
        let input = json!({
            "kind": "ssh",
            "host": "Example.COM",
            "port": 2222,
            "username": "alice",
            "password": "s3cr3t",
            "privateKeyPassphrase": "phrase",
            "privateKeyPath": "/home/alice/.ssh/id_ed25519"
        });
        let parsed = RemoteTargetInput::from_json(&input).expect("valid target");
        assert!(format!("{parsed:?}").contains("[redacted]"));
        assert!(!format!("{parsed:?}").contains("s3cr3t"));
        let (target, secrets) = parsed.strip_secrets();
        let json = target.to_json();
        assert_eq!(json["kind"], "ssh");
        assert!(json.get("password").is_none());
        assert!(json.get("privateKeyPassphrase").is_none());
        assert!(secrets.password.as_deref() == Some("s3cr3t"));
        assert!(secrets.private_key_passphrase.as_deref() == Some("phrase"));
        assert_eq!(secrets.secret_values(&target).len(), 3);
    }

    #[test]
    fn rejects_invalid_targets() {
        for invalid in [
            json!({ "kind": "ftp", "host": "x" }),
            json!({ "kind": "ssh", "host": "", "username": "alice" }),
            json!({ "kind": "ssh", "host": "h", "username": "alice", "port": 0 }),
            json!({ "kind": "ssh", "host": "h", "username": "alice", "extra": true }),
            json!({ "kind": "wsl", "user": "bad:user" }),
            json!({ "kind": "docker", "container": "" }),
            json!({ "kind": "server", "url": "not a url" }),
            json!({ "kind": "server", "url": "ftp://example.com" }),
            json!({ "kind": "server", "url": "https://user:pass@example.com" }),
        ] {
            assert!(RemoteTargetInput::from_json(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn server_url_validation_rejects_embedded_secrets_and_malformed_parts() {
        for invalid in [
            "https://device.example?token=secret",
            "https://device.example/api?token=secret",
            "https://device.example#frag",
            "https://device.example/api#frag",
            "https://user:pass@device.example",
            "https://user@device.example",
            "https://device.example\\evil.example",
            "https://device.example:",
            "https://device.example:0",
            "https://device.example:65536",
            "https://device.example:abc",
            "https://",
            "https:///path",
            "wss://device.example/ws?ticket=abc",
            "https://[::1",
            "https://[gg::1]",
            "https://[::1]extra",
            "https://device.example/a//b",
            "https://device.example/a/../b",
            "https://device.example/a%2e%2e/b",
            "https://device.example/a%2E%2E/b",
            "https://device.example/a%2fb",
            "https://device.example/a%2Fb",
            "https://device.example/a%5cb",
            "https://device.example/a%5Cb",
            "https://device.example/%252e%252e/b",
            "https://device.example/a%252fb",
            "https://device.example/a%3fb",
            "https://device.example/a%23b",
            "https://device.example/a%00b",
            "https://-bad.example",
            "https://bad host.example",
            "https://999.1.1.1",
        ] {
            let target = json!({ "kind": "server", "url": invalid });
            assert!(
                RemoteTargetInput::from_json(&target).is_err(),
                "expected rejection for {invalid}"
            );
        }
        for valid in [
            "https://device.example",
            "https://device.example:8443",
            "https://device.example/api/v1",
            "https://device.example/api/v1/",
            "http://127.0.0.1:8080",
            "ws://127.0.0.1:9000",
            "ws://device.example:8443",
            "wss://device.example/ws",
            "https://[2001:db8::1]:8443",
            "https://[::1]",
        ] {
            let target = json!({ "kind": "server", "url": valid });
            assert!(
                RemoteTargetInput::from_json(&target).is_ok(),
                "expected acceptance for {valid}"
            );
        }
    }

    #[test]
    fn server_path_rejects_encoded_traversal_and_special_characters() {
        for invalid in [
            "/a%2e%2e/b",
            "/a%2E%2E/b",
            "/a%2e%2e%2fb",
            "/a%2fb",
            "/a%2Fb",
            "/a%5cb",
            "/a%5Cb",
            "/%2e%2e",
            "/a/%252e%252e/b",
            "/a%252fb",
            "/a%2525b",
            "/a%00b",
            "/a%3fb",
            "/a%23b",
            "/a%2%66b",
        ] {
            assert!(
                validate_server_path(invalid).is_err(),
                "expected rejection for {invalid}"
            );
        }
        for valid in ["", "/", "/api/v1", "/api/v1/", "/ws", "/api/v1/session-1"] {
            assert!(
                validate_server_path(valid).is_ok(),
                "expected acceptance for {valid}"
            );
        }
    }

    #[test]
    fn strip_secrets_scrubs_server_url_credentials_query_and_fragment() {
        let input = RemoteTargetInput::Server(ServerInput {
            url: "https://user:pass@device.example/api?token=secret-token#frag".to_owned(),
            name: Some("devbox".to_owned()),
            token: Some("field-token".to_owned()),
            workspace_path: None,
            server_id: None,
        });
        let (target, secrets) = input.strip_secrets();
        let json = target.to_json();
        assert_eq!(json["url"], "https://device.example/api");
        let text = json.to_string();
        assert!(!text.contains("secret-token"));
        assert!(!text.contains("pass"));
        assert!(!text.contains("field-token"));
        assert!(!text.contains('?'));
        assert!(!text.contains('#'));
        assert_eq!(secrets.token.as_deref(), Some("field-token"));
        assert!(!target.connection_key().contains("secret-token"));
    }

    #[test]
    fn computes_identities_for_each_target_kind() {
        let ssh = RemoteTarget::Ssh(SshTarget {
            host: "Example.COM".to_owned(),
            port: Some(2222),
            username: "alice".to_owned(),
            ssh_config_alias: None,
            private_key_path: None,
            asset_install_mode: None,
            resource_packages: None,
        });
        assert_eq!(
            compute_workspace_identity(&ssh, None, "/home/alice/app", None).unwrap(),
            "remote:ssh:example.com:2222:alice:/home/alice/app"
        );

        let server = RemoteTarget::Server(ServerTarget {
            url: "https://device.example".to_owned(),
            name: Some("devbox".to_owned()),
            workspace_path: None,
            server_id: None,
        });
        assert_eq!(
            compute_workspace_identity(&server, Some("srv-1"), "/work/app", None).unwrap(),
            "remote:server:srv-1:/work/app"
        );

        let wsl = RemoteTarget::Wsl(WslTarget {
            distro: None,
            user: None,
        });
        let resolved = ResolvedWslTarget {
            distro: "Ubuntu".to_owned(),
            user: "dev".to_owned(),
        };
        assert_eq!(
            compute_workspace_identity(&wsl, None, "/work", Some(&resolved)).unwrap(),
            "remote:wsl:Ubuntu:dev:/work"
        );
    }

    #[test]
    fn serializes_resolved_wsl_target_with_kind() {
        let resolved = ResolvedWslTarget {
            distro: "Ubuntu".to_owned(),
            user: "dev".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(&resolved).unwrap(),
            json!({ "kind": "wsl", "distro": "Ubuntu", "user": "dev" })
        );
    }
}
