//! Data contracts for the four remote service channels.
//!
//! Shapes and validation rules mirror upstream Zod schemas in
//! `packages/shared/src/source-server/contracts.ts`,
//! `packages/services/src/remote-projects/validation.ts`,
//! `packages/shared/src/remoteTarget.ts` and the source-server workspace repo.

use std::collections::HashSet;

use serde::Serialize;
use serde_json::{json, Map, Value as Json};

use crate::error::{ServiceError, ServiceResult};
use crate::wire::json_integer;

pub const REMOTE_ASSET_INSTALL_MODES: [&str; 2] = ["local-download-upload", "remote-download"];
pub const REMOTE_RESOURCE_PACKAGE_IDS: [&str; 7] = [
    "server-bundle",
    "node-runtime",
    "node-pty",
    "glm",
    "bfs",
    "ripgrep",
    "ugrep",
];

pub const SOURCE_SERVER_UPDATE_RUNNING_TASKS: &str = "source-server-update-running-tasks";

pub const CONNECTION_STATES: [&str; 10] = [
    "absent",
    "bootstrapping",
    "needs-install",
    "needs-upgrade",
    "updating",
    "online",
    "retrying",
    "offline",
    "identity-change-pending",
    "failed",
];

// ── Generic JSON validation helpers ──────────────────────────────────────────

pub fn expect_object<'a>(value: &'a Json, context: &str) -> ServiceResult<&'a Map<String, Json>> {
    value
        .as_object()
        .ok_or_else(|| ServiceError::new(format!("{context} must be an object")))
}

pub fn reject_unknown_fields(
    obj: &Map<String, Json>,
    allowed: &[&str],
    context: &str,
) -> ServiceResult<()> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ServiceError::new(format!(
                "{context}: unrecognized key '{key}'"
            )));
        }
    }
    Ok(())
}

pub fn trimmed_nonempty(value: &str, context: &str) -> ServiceResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err(ServiceError::new(format!(
            "{context} must be a non-empty string"
        )))
    } else {
        Ok(trimmed.to_owned())
    }
}

pub fn text_field(obj: &Map<String, Json>, key: &str, context: &str) -> ServiceResult<String> {
    match obj.get(key) {
        Some(Json::String(value)) => trimmed_nonempty(value, &format!("{context}.{key}")),
        Some(_) => Err(ServiceError::new(format!(
            "{context}.{key} must be a string"
        ))),
        None => Err(ServiceError::new(format!(
            "Missing required field: {context}.{key}"
        ))),
    }
}

pub fn optional_text_field(
    obj: &Map<String, Json>,
    key: &str,
    context: &str,
) -> ServiceResult<Option<String>> {
    match obj.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(ServiceError::new(format!(
            "{context}.{key} must be a string"
        ))),
    }
}

pub fn optional_raw_string_field(
    obj: &Map<String, Json>,
    key: &str,
    context: &str,
) -> ServiceResult<Option<String>> {
    match obj.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ServiceError::new(format!(
            "{context}.{key} must be a string"
        ))),
    }
}

pub fn optional_bool_field(
    obj: &Map<String, Json>,
    key: &str,
    context: &str,
) -> ServiceResult<Option<bool>> {
    match obj.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ServiceError::new(format!(
            "{context}.{key} must be a boolean"
        ))),
    }
}

pub fn optional_timestamp_field(
    obj: &Map<String, Json>,
    key: &str,
    context: &str,
) -> ServiceResult<Option<i64>> {
    match obj.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => {
            let integer = json_integer(value)
                .ok_or_else(|| ServiceError::new(format!("{context}.{key} must be an integer")))?;
            if integer < 0 {
                return Err(ServiceError::new(format!(
                    "{context}.{key} must be a non-negative integer"
                )));
            }
            Ok(Some(integer))
        }
    }
}

pub fn timestamp_field(obj: &Map<String, Json>, key: &str, context: &str) -> ServiceResult<i64> {
    let value = obj
        .get(key)
        .ok_or_else(|| ServiceError::new(format!("Missing required field: {context}.{key}")))?;
    let integer = json_integer(value)
        .ok_or_else(|| ServiceError::new(format!("{context}.{key} must be an integer")))?;
    if integer < 0 {
        return Err(ServiceError::new(format!(
            "{context}.{key} must be a non-negative integer"
        )));
    }
    Ok(integer)
}

fn parse_port(value: &Json, context: &str) -> ServiceResult<u16> {
    let integer = json_integer(value)
        .ok_or_else(|| ServiceError::new(format!("{context} must be an integer")))?;
    if !(1..=65_535).contains(&integer) {
        return Err(ServiceError::new(format!(
            "{context} must be between 1 and 65535"
        )));
    }
    Ok(integer as u16)
}

fn validate_install_mode(value: &str, context: &str) -> ServiceResult<String> {
    if REMOTE_ASSET_INSTALL_MODES.contains(&value) {
        Ok(value.to_owned())
    } else {
        Err(ServiceError::new(format!(
            "{context} must be one of {}",
            REMOTE_ASSET_INSTALL_MODES.join(", ")
        )))
    }
}

pub fn is_valid_wsl_user(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= 64
        && !trimmed
            .chars()
            .any(|ch| (ch as u32) < 32 || ch == '\u{7f}' || ch == ':' || ch == '/' || ch == '\\')
}

fn parse_wsl_user_optional(value: Option<String>, context: &str) -> ServiceResult<Option<String>> {
    let Some(user) = value else { return Ok(None) };
    let trimmed = user.trim();
    if trimmed.chars().count() > 64 {
        return Err(ServiceError::new(format!("{context}: Invalid WSL user")));
    }
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !is_valid_wsl_user(trimmed) {
        return Err(ServiceError::new(format!("{context}: Invalid WSL user")));
    }
    Ok(Some(trimmed.to_owned()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePackages {
    pub selected_package_ids: Option<Vec<String>>,
}

pub fn parse_resource_packages(value: &Json, context: &str) -> ServiceResult<ResourcePackages> {
    let obj = expect_object(value, context)?;
    reject_unknown_fields(obj, &["selectedPackageIds"], context)?;
    let selected_package_ids = match obj.get("selectedPackageIds") {
        None | Some(Json::Null) => None,
        Some(Json::Array(items)) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                let Json::String(id) = item else {
                    return Err(ServiceError::new(format!(
                        "{context}.selectedPackageIds must be an array of strings"
                    )));
                };
                if !REMOTE_RESOURCE_PACKAGE_IDS.contains(&id.as_str()) {
                    return Err(ServiceError::new(format!(
                        "{context}.selectedPackageIds contains unknown package '{id}'"
                    )));
                }
                ids.push(id.clone());
            }
            Some(ids)
        }
        Some(_) => {
            return Err(ServiceError::new(format!(
                "{context}.selectedPackageIds must be an array"
            )))
        }
    };
    Ok(ResourcePackages {
        selected_package_ids,
    })
}

// ── Targets ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub port: Option<u16>,
    pub username: String,
    pub ssh_config_alias: Option<String>,
    pub private_key_path: Option<String>,
    pub asset_install_mode: Option<String>,
    pub resource_packages: Option<ResourcePackages>,
    pub password_credential_key: Option<String>,
    pub private_key_passphrase_credential_key: Option<String>,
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
pub enum ProfileTarget {
    Ssh(SshTarget),
    Wsl(WslTarget),
    Docker(DockerTarget),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransientSecrets {
    pub password: Option<String>,
    pub private_key_passphrase: Option<String>,
}

impl ProfileTarget {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Ssh(_) => "ssh",
            Self::Wsl(_) => "wsl",
            Self::Docker(_) => "docker",
        }
    }

    pub fn to_json(&self) -> Json {
        match self {
            Self::Ssh(ssh) => ssh_target_to_json(ssh),
            Self::Wsl(wsl) => wsl_target_to_json(wsl, false),
            Self::Docker(docker) => json!({ "kind": "docker", "container": docker.container }),
        }
    }
}

fn ssh_target_to_json(ssh: &SshTarget) -> Json {
    let mut map = Map::new();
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
    if let Some(key) = &ssh.password_credential_key {
        map.insert(
            "passwordCredentialKey".to_owned(),
            Json::String(key.clone()),
        );
    }
    if let Some(key) = &ssh.private_key_passphrase_credential_key {
        map.insert(
            "privateKeyPassphraseCredentialKey".to_owned(),
            Json::String(key.clone()),
        );
    }
    Json::Object(map)
}

fn wsl_target_to_json(wsl: &WslTarget, trim_text: bool) -> Json {
    let mut map = Map::new();
    map.insert("kind".to_owned(), Json::String("wsl".to_owned()));
    if let Some(distro) = &wsl.distro {
        map.insert("distro".to_owned(), Json::String(distro.clone()));
    }
    if let Some(user) = &wsl.user {
        map.insert("user".to_owned(), Json::String(user.clone()));
    }
    let _ = trim_text;
    Json::Object(map)
}

fn parse_profile_target_with_options(
    value: &Json,
    context: &str,
    allow_transient_secrets: bool,
    lowercase_ssh_host: bool,
) -> ServiceResult<(ProfileTarget, TransientSecrets)> {
    let obj = expect_object(value, context)?;
    let kind = match obj.get("kind") {
        Some(Json::String(kind)) => kind.as_str(),
        _ => {
            return Err(ServiceError::new(format!(
                "{context}.kind must be a string"
            )))
        }
    };
    let mut secrets = TransientSecrets::default();
    match kind {
        "ssh" => {
            let allowed_owned: Vec<&str> = if allow_transient_secrets {
                vec![
                    "kind",
                    "host",
                    "port",
                    "username",
                    "sshConfigAlias",
                    "privateKeyPath",
                    "assetInstallMode",
                    "resourcePackages",
                    "passwordCredentialKey",
                    "privateKeyPassphraseCredentialKey",
                    "password",
                    "privateKeyPassphrase",
                ]
            } else {
                vec![
                    "kind",
                    "host",
                    "port",
                    "username",
                    "sshConfigAlias",
                    "privateKeyPath",
                    "assetInstallMode",
                    "resourcePackages",
                    "passwordCredentialKey",
                    "privateKeyPassphraseCredentialKey",
                ]
            };
            reject_unknown_fields(obj, &allowed_owned, context)?;
            let host = text_field(obj, "host", context)?;
            let host = if lowercase_ssh_host {
                host.to_lowercase()
            } else {
                host
            };
            let username = text_field(obj, "username", context)?;
            let port = match obj.get("port") {
                None | Some(Json::Null) => None,
                Some(value) => Some(parse_port(value, &format!("{context}.port"))?),
            };
            let ssh_config_alias = optional_text_field(obj, "sshConfigAlias", context)?;
            let private_key_path = optional_raw_string_field(obj, "privateKeyPath", context)?
                .filter(|path| !path.is_empty());
            let asset_install_mode = match optional_text_field(obj, "assetInstallMode", context)? {
                Some(mode) => Some(validate_install_mode(
                    &mode,
                    &format!("{context}.assetInstallMode"),
                )?),
                None => None,
            };
            let resource_packages = match obj.get("resourcePackages") {
                None | Some(Json::Null) => None,
                Some(value) => Some(parse_resource_packages(
                    value,
                    &format!("{context}.resourcePackages"),
                )?),
            };
            let password_credential_key =
                optional_text_field(obj, "passwordCredentialKey", context)?;
            let private_key_passphrase_credential_key =
                optional_text_field(obj, "privateKeyPassphraseCredentialKey", context)?;
            if allow_transient_secrets {
                secrets.password = optional_raw_string_field(obj, "password", context)?;
                secrets.private_key_passphrase =
                    optional_raw_string_field(obj, "privateKeyPassphrase", context)?;
            }
            Ok((
                ProfileTarget::Ssh(SshTarget {
                    host,
                    port,
                    username,
                    ssh_config_alias,
                    private_key_path,
                    asset_install_mode,
                    resource_packages,
                    password_credential_key,
                    private_key_passphrase_credential_key,
                }),
                secrets,
            ))
        }
        "wsl" => {
            reject_unknown_fields(obj, &["kind", "distro", "user"], context)?;
            let distro = optional_text_field(obj, "distro", context)?;
            let user =
                parse_wsl_user_optional(optional_raw_string_field(obj, "user", context)?, context)?;
            Ok((ProfileTarget::Wsl(WslTarget { distro, user }), secrets))
        }
        "docker" => {
            reject_unknown_fields(obj, &["kind", "container"], context)?;
            let container = text_field(obj, "container", context)?;
            Ok((ProfileTarget::Docker(DockerTarget { container }), secrets))
        }
        other => Err(ServiceError::new(format!(
            "{context}: unsupported target kind '{other}'"
        ))),
    }
}

/// Parses a stored connection-profile target strictly (no transient secrets).
pub fn parse_profile_target_json(value: &Json, context: &str) -> ServiceResult<ProfileTarget> {
    let (mut target, _) = parse_profile_target_with_options(value, context, false, true)?;
    if let ProfileTarget::Ssh(ssh) = &mut target {
        ssh.port = Some(ssh.port.unwrap_or(22));
    }
    Ok(target)
}

/// Parses the `target` of `updateConnectionProfile` input (allows transient secrets).
pub fn parse_profile_target_input_json(
    value: &Json,
    context: &str,
) -> ServiceResult<(ProfileTarget, TransientSecrets)> {
    let (mut target, secrets) = parse_profile_target_with_options(value, context, true, true)?;
    if let ProfileTarget::Ssh(ssh) = &mut target {
        ssh.port = Some(ssh.port.unwrap_or(22));
    }
    Ok((target, secrets))
}

// ── Remote target snapshot (remote-projects hosts.target_json) ───────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerTarget {
    pub url: String,
    pub name: Option<String>,
    pub workspace_path: Option<String>,
    pub server_id: Option<String>,
    pub token_credential_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTargetSnapshot {
    Ssh(SshTarget),
    Wsl(WslTarget),
    Docker(DockerTarget),
    Server(ServerTarget),
}

impl RemoteTargetSnapshot {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Ssh(_) => "ssh",
            Self::Wsl(_) => "wsl",
            Self::Docker(_) => "docker",
            Self::Server(_) => "server",
        }
    }

    pub fn to_json(&self) -> Json {
        match self {
            Self::Ssh(ssh) => ssh_target_to_json(ssh),
            Self::Wsl(wsl) => wsl_target_to_json(wsl, true),
            Self::Docker(docker) => json!({ "kind": "docker", "container": docker.container }),
            Self::Server(server) => {
                let mut map = Map::new();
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
                if let Some(key) = &server.token_credential_key {
                    map.insert("tokenCredentialKey".to_owned(), Json::String(key.clone()));
                }
                Json::Object(map)
            }
        }
    }
}

pub fn parse_remote_target_snapshot(
    value: &Json,
    context: &str,
) -> ServiceResult<RemoteTargetSnapshot> {
    let obj = expect_object(value, context)?;
    let kind = match obj.get("kind") {
        Some(Json::String(kind)) => kind.as_str(),
        _ => {
            return Err(ServiceError::new(format!(
                "{context}.kind must be a string"
            )))
        }
    };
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
                    "privateKeyPath",
                    "passwordCredentialKey",
                    "privateKeyPassphraseCredentialKey",
                    "assetInstallMode",
                    "resourcePackages",
                ],
                context,
            )?;
            let host = text_field(obj, "host", context)?;
            let username = text_field(obj, "username", context)?;
            let port = match obj.get("port") {
                None | Some(Json::Null) => None,
                Some(value) => Some(parse_port(value, &format!("{context}.port"))?),
            };
            let ssh_config_alias = optional_raw_string_field(obj, "sshConfigAlias", context)?;
            let private_key_path = optional_raw_string_field(obj, "privateKeyPath", context)?;
            let password_credential_key =
                optional_text_field(obj, "passwordCredentialKey", context)?;
            let private_key_passphrase_credential_key =
                optional_text_field(obj, "privateKeyPassphraseCredentialKey", context)?;
            let asset_install_mode = match optional_text_field(obj, "assetInstallMode", context)? {
                Some(mode) => Some(validate_install_mode(
                    &mode,
                    &format!("{context}.assetInstallMode"),
                )?),
                None => None,
            };
            let resource_packages = match obj.get("resourcePackages") {
                None | Some(Json::Null) => None,
                Some(value) => Some(parse_resource_packages(
                    value,
                    &format!("{context}.resourcePackages"),
                )?),
            };
            Ok(RemoteTargetSnapshot::Ssh(SshTarget {
                host,
                port,
                username,
                ssh_config_alias,
                private_key_path,
                asset_install_mode,
                resource_packages,
                password_credential_key,
                private_key_passphrase_credential_key,
            }))
        }
        "wsl" => {
            reject_unknown_fields(obj, &["kind", "distro", "user"], context)?;
            let distro = optional_text_field(obj, "distro", context)?;
            let user = optional_raw_string_field(obj, "user", context)?;
            Ok(RemoteTargetSnapshot::Wsl(WslTarget { distro, user }))
        }
        "docker" => {
            reject_unknown_fields(obj, &["kind", "container"], context)?;
            let container = text_field(obj, "container", context)?;
            Ok(RemoteTargetSnapshot::Docker(DockerTarget { container }))
        }
        "server" => {
            reject_unknown_fields(
                obj,
                &[
                    "kind",
                    "url",
                    "name",
                    "workspacePath",
                    "serverId",
                    "tokenCredentialKey",
                ],
                context,
            )?;
            let url = text_field(obj, "url", context)?;
            url::Url::parse(&url)
                .map_err(|_| ServiceError::new(format!("{context}.url must be a valid URL")))?;
            Ok(RemoteTargetSnapshot::Server(ServerTarget {
                url,
                name: optional_text_field(obj, "name", context)?,
                workspace_path: optional_text_field(obj, "workspacePath", context)?,
                server_id: optional_text_field(obj, "serverId", context)?,
                token_credential_key: optional_text_field(obj, "tokenCredentialKey", context)?,
            }))
        }
        other => Err(ServiceError::new(format!(
            "{context}: unsupported target kind '{other}'"
        ))),
    }
}

// ── SourceServerUpdateTarget ─────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceServerUpdateTarget {
    Ssh {
        host: String,
        port: u16,
        username: String,
        ssh_config_alias: Option<String>,
    },
    Wsl {
        distro: String,
        user: String,
    },
    Docker {
        container: String,
    },
}

impl SourceServerUpdateTarget {
    pub fn to_json(&self) -> Json {
        match self {
            Self::Ssh {
                host,
                port,
                username,
                ssh_config_alias,
            } => {
                let mut map = Map::new();
                map.insert("kind".to_owned(), Json::String("ssh".to_owned()));
                map.insert("host".to_owned(), Json::String(host.clone()));
                map.insert("port".to_owned(), Json::from(*port));
                map.insert("username".to_owned(), Json::String(username.clone()));
                if let Some(alias) = ssh_config_alias {
                    map.insert("sshConfigAlias".to_owned(), Json::String(alias.clone()));
                }
                Json::Object(map)
            }
            Self::Wsl { distro, user } => {
                json!({ "kind": "wsl", "distro": distro, "user": user })
            }
            Self::Docker { container } => {
                json!({ "kind": "docker", "container": container })
            }
        }
    }

    pub fn parse(value: &Json, context: &str) -> ServiceResult<Self> {
        let obj = expect_object(value, context)?;
        let kind = match obj.get("kind") {
            Some(Json::String(kind)) => kind.as_str(),
            _ => {
                return Err(ServiceError::new(format!(
                    "{context}.kind must be a string"
                )))
            }
        };
        match kind {
            "ssh" => {
                reject_unknown_fields(
                    obj,
                    &["kind", "host", "port", "username", "sshConfigAlias"],
                    context,
                )?;
                let host = text_field(obj, "host", context)?.to_lowercase();
                let port = match obj.get("port") {
                    None | Some(Json::Null) => 22,
                    Some(value) => parse_port(value, &format!("{context}.port"))?,
                };
                let username = text_field(obj, "username", context)?;
                let ssh_config_alias = match obj.get("sshConfigAlias") {
                    None | Some(Json::Null) => None,
                    Some(Json::String(value)) => {
                        let trimmed = value.trim();
                        if trimmed.is_empty() {
                            return Err(ServiceError::new(format!(
                                "{context}.sshConfigAlias must be a non-empty string"
                            )));
                        }
                        Some(trimmed.to_owned())
                    }
                    Some(_) => {
                        return Err(ServiceError::new(format!(
                            "{context}.sshConfigAlias must be a string"
                        )))
                    }
                };
                Ok(Self::Ssh {
                    host,
                    port,
                    username,
                    ssh_config_alias,
                })
            }
            "wsl" => {
                reject_unknown_fields(obj, &["kind", "distro", "user"], context)?;
                let distro = text_field(obj, "distro", context)?;
                let user = text_field(obj, "user", context)?;
                if !is_valid_wsl_user(&user) {
                    return Err(ServiceError::new(format!("{context}: Invalid WSL user")));
                }
                Ok(Self::Wsl { distro, user })
            }
            "docker" => {
                reject_unknown_fields(obj, &["kind", "container"], context)?;
                let container = text_field(obj, "container", context)?;
                Ok(Self::Docker { container })
            }
            other => Err(ServiceError::new(format!(
                "{context}: unsupported update target kind '{other}'"
            ))),
        }
    }
}

pub fn get_source_server_update_target(
    target: &ProfileTarget,
) -> ServiceResult<SourceServerUpdateTarget> {
    match target {
        ProfileTarget::Ssh(ssh) => Ok(SourceServerUpdateTarget::Ssh {
            host: ssh.host.trim().to_lowercase(),
            port: ssh.port.unwrap_or(22),
            username: ssh.username.trim().to_owned(),
            ssh_config_alias: ssh
                .ssh_config_alias
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
        }),
        ProfileTarget::Wsl(wsl) => {
            let distro = wsl
                .distro
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ServiceError::new("WSL distro is required"))?;
            let user = wsl
                .user
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ServiceError::new("WSL user is required"))?;
            if !is_valid_wsl_user(user) {
                return Err(ServiceError::new("Invalid WSL user"));
            }
            Ok(SourceServerUpdateTarget::Wsl {
                distro: distro.to_owned(),
                user: user.to_owned(),
            })
        }
        ProfileTarget::Docker(docker) => Ok(SourceServerUpdateTarget::Docker {
            container: docker.container.trim().to_owned(),
        }),
    }
}

pub fn is_same_source_server_update_target(
    left: &ProfileTarget,
    right: &SourceServerUpdateTarget,
) -> bool {
    if let ProfileTarget::Wsl(wsl) = left {
        let missing_distro = wsl
            .distro
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty);
        let missing_user = wsl.user.as_deref().map(str::trim).is_none_or(str::is_empty);
        if missing_distro || missing_user {
            return false;
        }
    }
    match get_source_server_update_target(left) {
        Ok(normalized) => &normalized == right,
        Err(_) => false,
    }
}

// ── Connection profiles / source servers / history ───────────────────────────

pub const PROFILE_ACTIVE: &str = "active";
pub const PROFILE_RETIRED: &str = "retired";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionProfile {
    pub profile_id: String,
    pub source_server_id: Option<String>,
    pub display_name: Option<String>,
    pub last_connected_at: Option<i64>,
    pub last_connect_error: Option<String>,
    pub created_at: i64,
    pub lifecycle_state: String,
    pub retired_reason: Option<String>,
    pub retired_at: Option<i64>,
    pub transport: String,
    pub target: ProfileTarget,
}

impl ConnectionProfile {
    pub fn is_active(&self) -> bool {
        self.lifecycle_state != PROFILE_RETIRED
    }

    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert(
            "profileId".to_owned(),
            Json::String(self.profile_id.clone()),
        );
        if let Some(id) = &self.source_server_id {
            map.insert("sourceServerId".to_owned(), Json::String(id.clone()));
        }
        if let Some(name) = &self.display_name {
            map.insert("displayName".to_owned(), Json::String(name.clone()));
        }
        if let Some(value) = self.last_connected_at {
            map.insert("lastConnectedAt".to_owned(), Json::from(value));
        }
        if let Some(error) = &self.last_connect_error {
            map.insert("lastConnectError".to_owned(), Json::String(error.clone()));
        }
        map.insert("createdAt".to_owned(), Json::from(self.created_at));
        map.insert(
            "lifecycleState".to_owned(),
            Json::String(self.lifecycle_state.clone()),
        );
        if let Some(reason) = &self.retired_reason {
            map.insert("retiredReason".to_owned(), Json::String(reason.clone()));
        }
        if let Some(at) = self.retired_at {
            map.insert("retiredAt".to_owned(), Json::from(at));
        }
        map.insert("transport".to_owned(), Json::String(self.transport.clone()));
        map.insert("target".to_owned(), self.target.to_json());
        Json::Object(map)
    }

    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "connectionProfile")?;
        reject_unknown_fields(
            obj,
            &[
                "profileId",
                "sourceServerId",
                "displayName",
                "lastConnectedAt",
                "lastConnectError",
                "createdAt",
                "lifecycleState",
                "retiredReason",
                "retiredAt",
                "transport",
                "target",
            ],
            "connectionProfile",
        )?;
        let profile_id = text_field(obj, "profileId", "connectionProfile")?;
        let source_server_id = optional_text_field(obj, "sourceServerId", "connectionProfile")?;
        let display_name = optional_text_field(obj, "displayName", "connectionProfile")?;
        let last_connected_at =
            optional_timestamp_field(obj, "lastConnectedAt", "connectionProfile")?;
        let last_connect_error =
            optional_raw_string_field(obj, "lastConnectError", "connectionProfile")?;
        let created_at = timestamp_field(obj, "createdAt", "connectionProfile")?;
        let lifecycle_state = match obj.get("lifecycleState") {
            None | Some(Json::Null) => PROFILE_ACTIVE.to_owned(),
            Some(Json::String(state)) if state == PROFILE_ACTIVE || state == PROFILE_RETIRED => {
                state.clone()
            }
            Some(_) => {
                return Err(ServiceError::new(
                    "connectionProfile.lifecycleState must be active or retired",
                ))
            }
        };
        let retired_reason = optional_raw_string_field(obj, "retiredReason", "connectionProfile")?
            .filter(|value| !value.is_empty());
        let retired_at = optional_timestamp_field(obj, "retiredAt", "connectionProfile")?;
        let transport = text_field(obj, "transport", "connectionProfile")?;
        let target_value = obj
            .get("target")
            .ok_or_else(|| ServiceError::new("Missing required field: connectionProfile.target"))?;
        let target = parse_profile_target_json(target_value, "connectionProfile.target")?;
        if transport != target.kind() {
            return Err(ServiceError::new(format!(
                "Connection Profile transport '{transport}' does not match target '{}'",
                target.kind()
            )));
        }
        Ok(Self {
            profile_id,
            source_server_id,
            display_name,
            last_connected_at,
            last_connect_error,
            created_at,
            lifecycle_state,
            retired_reason,
            retired_at,
            transport,
            target,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredWorkspace {
    pub workspace_path: String,
    pub workspace_identity: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceServerRecord {
    pub source_server_id: String,
    pub display_name: String,
    pub os_user: Option<String>,
    pub hostname: Option<String>,
    pub last_seen_version: Option<String>,
    pub last_online_at: Option<i64>,
    pub preferred_profile_id: Option<String>,
    pub install_state: String,
    pub declared_workspaces: Vec<DeclaredWorkspace>,
}

impl SourceServerRecord {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert(
            "sourceServerId".to_owned(),
            Json::String(self.source_server_id.clone()),
        );
        map.insert(
            "displayName".to_owned(),
            Json::String(self.display_name.clone()),
        );
        if let Some(value) = &self.os_user {
            map.insert("osUser".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.hostname {
            map.insert("hostname".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.last_seen_version {
            map.insert("lastSeenVersion".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = self.last_online_at {
            map.insert("lastOnlineAt".to_owned(), Json::from(value));
        }
        if let Some(value) = &self.preferred_profile_id {
            map.insert("preferredProfileId".to_owned(), Json::String(value.clone()));
        }
        map.insert(
            "installState".to_owned(),
            Json::String(self.install_state.clone()),
        );
        let workspaces: Vec<Json> = self
            .declared_workspaces
            .iter()
            .map(|workspace| {
                let mut entry = Map::new();
                entry.insert(
                    "workspacePath".to_owned(),
                    Json::String(workspace.workspace_path.clone()),
                );
                entry.insert(
                    "workspaceIdentity".to_owned(),
                    Json::String(workspace.workspace_identity.clone()),
                );
                if let Some(label) = &workspace.label {
                    entry.insert("label".to_owned(), Json::String(label.clone()));
                }
                Json::Object(entry)
            })
            .collect();
        map.insert("declaredWorkspaces".to_owned(), Json::Array(workspaces));
        Json::Object(map)
    }

    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "sourceServerRecord")?;
        reject_unknown_fields(
            obj,
            &[
                "sourceServerId",
                "displayName",
                "osUser",
                "hostname",
                "lastSeenVersion",
                "lastOnlineAt",
                "preferredProfileId",
                "installState",
                "declaredWorkspaces",
            ],
            "sourceServerRecord",
        )?;
        let source_server_id = text_field(obj, "sourceServerId", "sourceServerRecord")?;
        let display_name = text_field(obj, "displayName", "sourceServerRecord")?;
        let os_user = optional_text_field(obj, "osUser", "sourceServerRecord")?;
        let hostname = optional_text_field(obj, "hostname", "sourceServerRecord")?;
        let last_seen_version = optional_text_field(obj, "lastSeenVersion", "sourceServerRecord")?;
        let last_online_at = optional_timestamp_field(obj, "lastOnlineAt", "sourceServerRecord")?;
        let preferred_profile_id =
            optional_text_field(obj, "preferredProfileId", "sourceServerRecord")?;
        let install_state = match obj.get("installState") {
            None | Some(Json::Null) => "installed".to_owned(),
            Some(Json::String(state)) if state == "installed" || state == "uninstalled" => {
                state.clone()
            }
            Some(_) => {
                return Err(ServiceError::new(
                    "sourceServerRecord.installState must be installed or uninstalled",
                ))
            }
        };
        let declared_workspaces = match obj.get("declaredWorkspaces") {
            None | Some(Json::Null) => Vec::new(),
            Some(Json::Array(items)) => {
                let mut result = Vec::with_capacity(items.len());
                for item in items {
                    let entry = expect_object(item, "declaredWorkspace")?;
                    reject_unknown_fields(
                        entry,
                        &["workspacePath", "workspaceIdentity", "label"],
                        "declaredWorkspace",
                    )?;
                    result.push(DeclaredWorkspace {
                        workspace_path: text_field(entry, "workspacePath", "declaredWorkspace")?,
                        workspace_identity: text_field(
                            entry,
                            "workspaceIdentity",
                            "declaredWorkspace",
                        )?,
                        label: optional_text_field(entry, "label", "declaredWorkspace")?,
                    });
                }
                result
            }
            Some(_) => {
                return Err(ServiceError::new(
                    "sourceServerRecord.declaredWorkspaces must be an array",
                ))
            }
        };
        Ok(Self {
            source_server_id,
            display_name,
            os_user,
            hostname,
            last_seen_version,
            last_online_at,
            preferred_profile_id,
            install_state,
            declared_workspaces,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceHistoryEntry {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub legacy_workspace_identity: Option<String>,
    pub profile_id: String,
    pub source_server_id: Option<String>,
    pub last_opened_at: i64,
}

impl WorkspaceHistoryEntry {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert(
            "workspacePath".to_owned(),
            Json::String(self.workspace_path.clone()),
        );
        if let Some(value) = &self.workspace_identity {
            map.insert("workspaceIdentity".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.legacy_workspace_identity {
            map.insert(
                "legacyWorkspaceIdentity".to_owned(),
                Json::String(value.clone()),
            );
        }
        map.insert(
            "profileId".to_owned(),
            Json::String(self.profile_id.clone()),
        );
        if let Some(value) = &self.source_server_id {
            map.insert("sourceServerId".to_owned(), Json::String(value.clone()));
        }
        map.insert("lastOpenedAt".to_owned(), Json::from(self.last_opened_at));
        Json::Object(map)
    }

    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "sourceServerWorkspaceHistoryEntry")?;
        reject_unknown_fields(
            obj,
            &[
                "workspacePath",
                "workspaceIdentity",
                "legacyWorkspaceIdentity",
                "profileId",
                "sourceServerId",
                "lastOpenedAt",
            ],
            "sourceServerWorkspaceHistoryEntry",
        )?;
        Ok(Self {
            workspace_path: text_field(obj, "workspacePath", "workspaceHistory")?,
            workspace_identity: optional_text_field(obj, "workspaceIdentity", "workspaceHistory")?,
            legacy_workspace_identity: optional_text_field(
                obj,
                "legacyWorkspaceIdentity",
                "workspaceHistory",
            )?,
            profile_id: text_field(obj, "profileId", "workspaceHistory")?,
            source_server_id: optional_text_field(obj, "sourceServerId", "workspaceHistory")?,
            last_opened_at: timestamp_field(obj, "lastOpenedAt", "workspaceHistory")?,
        })
    }
}

// ── Connection states / snapshot / operation logs ────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstallPreview {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_path: Option<String>,
    pub size_bytes: u64,
}

fn is_not_true(value: &Option<bool>) -> bool {
    *value != Some(true)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionStateSnapshot {
    pub profile_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_server_id: Option<String>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_availability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downgraded_from: Option<String>,
    #[serde(skip_serializing_if = "is_not_true")]
    pub update_cancelable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_preview: Option<InstallPreview>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_tasks: Option<Vec<Json>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_source_server_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_budget_exhausted: Option<bool>,
    pub updated_at: i64,
}

impl ConnectionStateSnapshot {
    pub fn to_json(&self) -> Json {
        serde_json::to_value(self).unwrap_or(Json::Null)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MigrationCount {
    Available {
        source_server_id: String,
        failed_path_count: u64,
        abandoned_path_count: u64,
    },
    RequiresConnection {
        source_server_id: String,
    },
    Loading {
        source_server_id: String,
    },
    Unavailable {
        source_server_id: String,
    },
}

impl MigrationCount {
    pub fn to_json(&self) -> Json {
        match self {
            Self::Available {
                source_server_id,
                failed_path_count,
                abandoned_path_count,
            } => json!({
                "sourceServerId": source_server_id,
                "status": "available",
                "failedPathCount": failed_path_count,
                "abandonedPathCount": abandoned_path_count,
            }),
            Self::RequiresConnection { source_server_id } => json!({
                "sourceServerId": source_server_id,
                "status": "requires-connection",
            }),
            Self::Loading { source_server_id } => json!({
                "sourceServerId": source_server_id,
                "status": "loading",
            }),
            Self::Unavailable { source_server_id } => json!({
                "sourceServerId": source_server_id,
                "status": "unavailable",
            }),
        }
    }

    fn failed_count(&self) -> u64 {
        match self {
            Self::Available {
                failed_path_count, ..
            } => *failed_path_count,
            _ => 0,
        }
    }

    fn abandoned_count(&self) -> u64 {
        match self {
            Self::Available {
                abandoned_path_count,
                ..
            } => *abandoned_path_count,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ManagementSnapshot {
    pub generation: u64,
    pub profiles: Vec<ConnectionProfile>,
    pub servers: Vec<SourceServerRecord>,
    pub workspace_history: Vec<WorkspaceHistoryEntry>,
    pub states: Vec<ConnectionStateSnapshot>,
    pub failed_path_count: u64,
    pub abandoned_path_count: u64,
    pub migration_counts: Vec<MigrationCount>,
}

impl ManagementSnapshot {
    pub fn to_json(&self) -> Json {
        let failed_path_count: u64 = self
            .migration_counts
            .iter()
            .map(MigrationCount::failed_count)
            .sum();
        let abandoned_path_count: u64 = self
            .migration_counts
            .iter()
            .map(MigrationCount::abandoned_count)
            .sum();
        let _ = (self.failed_path_count, self.abandoned_path_count);
        json!({
            "generation": self.generation,
            "profiles": self.profiles.iter().map(ConnectionProfile::to_json).collect::<Vec<_>>(),
            "servers": self.servers.iter().map(SourceServerRecord::to_json).collect::<Vec<_>>(),
            "workspaceHistory": self.workspace_history.iter().map(WorkspaceHistoryEntry::to_json).collect::<Vec<_>>(),
            "states": self.states.iter().map(ConnectionStateSnapshot::to_json).collect::<Vec<_>>(),
            "failedPathCount": failed_path_count,
            "abandonedPathCount": abandoned_path_count,
            "migrationCounts": self.migration_counts.iter().map(MigrationCount::to_json).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OperationLog {
    pub profile_id: String,
    pub operation: String,
    pub phase: String,
    pub level: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    pub timestamp: i64,
}

impl OperationLog {
    pub fn to_json(&self) -> Json {
        serde_json::to_value(self).unwrap_or(Json::Null)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HandshakeRecord {
    pub source_server_id: String,
    pub os_user: Option<String>,
    pub hostname: Option<String>,
    pub version: String,
    pub connected_at: Option<i64>,
    pub workspaces: Vec<DeclaredWorkspaceInput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredWorkspaceInput {
    pub path: String,
    pub label: Option<String>,
    pub workspace_identity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdentity {
    pub os_user: String,
    pub hostname: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub server_id: String,
    pub name: Option<String>,
    pub version: String,
    pub protocol_version: u32,
    pub auth_required: bool,
    pub workspaces: Vec<DeclaredWorkspaceInput>,
    pub compatibility: Option<crate::compat::CompatibilityManifest>,
    pub migration_failed_path_count: Option<u64>,
    pub identity: Option<ServerIdentity>,
    pub capabilities: Json,
}

impl ServerInfo {
    /// Validates the remote `/api/server-info` payload (`serverRemoteInfoSchema`).
    pub fn parse_json(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "serverInfo")?;
        let server_id = text_field(obj, "serverId", "serverInfo")?;
        let name = optional_text_field(obj, "name", "serverInfo")?;
        let version = match obj.get("version") {
            Some(Json::String(version)) => version.clone(),
            _ => return Err(ServiceError::new("serverInfo.version must be a string")),
        };
        let protocol_version = match obj.get("protocolVersion") {
            Some(value) => json_integer(value).ok_or_else(|| {
                ServiceError::new("serverInfo.protocolVersion must be an integer")
            })?,
            None => return Err(ServiceError::new("serverInfo.protocolVersion is required")),
        };
        if protocol_version != 1 {
            return Err(ServiceError::new(format!(
                "serverInfo.protocolVersion {protocol_version} is not supported"
            )));
        }
        let auth_required = match obj.get("authRequired") {
            Some(Json::Bool(value)) => *value,
            _ => {
                return Err(ServiceError::new(
                    "serverInfo.authRequired must be a boolean",
                ))
            }
        };
        let workspaces = match obj.get("workspaces") {
            Some(Json::Array(items)) => {
                let mut result = Vec::with_capacity(items.len());
                for item in items {
                    let entry = expect_object(item, "serverInfo.workspaces[]")?;
                    let path = text_field(entry, "path", "serverInfo.workspace")?;
                    let label = optional_text_field(entry, "label", "serverInfo.workspace")?;
                    let workspace_identity =
                        optional_text_field(entry, "workspaceIdentity", "serverInfo.workspace")?;
                    result.push(DeclaredWorkspaceInput {
                        path,
                        label,
                        workspace_identity,
                    });
                }
                result
            }
            Some(_) => return Err(ServiceError::new("serverInfo.workspaces must be an array")),
            None => return Err(ServiceError::new("serverInfo.workspaces is required")),
        };
        let compatibility = match obj.get("compatibility") {
            None | Some(Json::Null) => None,
            Some(value) => Some(crate::compat::CompatibilityManifest::parse(value)?),
        };
        let migration_failed_path_count = match obj.get("migration") {
            None | Some(Json::Null) => None,
            Some(value) => {
                let migration = expect_object(value, "serverInfo.migration")?;
                let count = migration
                    .get("failedPathCount")
                    .and_then(json_integer)
                    .ok_or_else(|| {
                        ServiceError::new("serverInfo.migration.failedPathCount must be an integer")
                    })?;
                if count < 0 {
                    return Err(ServiceError::new(
                        "serverInfo.migration.failedPathCount must be non-negative",
                    ));
                }
                Some(count as u64)
            }
        };
        let identity = match obj.get("identity") {
            None | Some(Json::Null) => None,
            Some(value) => {
                let identity = expect_object(value, "serverInfo.identity")?;
                Some(ServerIdentity {
                    os_user: text_field(identity, "osUser", "serverInfo.identity")?,
                    hostname: text_field(identity, "hostname", "serverInfo.identity")?,
                })
            }
        };
        let capabilities = obj
            .get("capabilities")
            .cloned()
            .ok_or_else(|| ServiceError::new("serverInfo.capabilities is required"))?;
        expect_object(&capabilities, "serverInfo.capabilities")?;
        Ok(Self {
            server_id,
            name,
            version,
            protocol_version: protocol_version as u32,
            auth_required,
            workspaces,
            compatibility,
            migration_failed_path_count,
            identity,
            capabilities,
        })
    }
}

// ── Source server update request / running tasks ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceServerUpdateRequest {
    pub profile_id: String,
    pub force: Option<bool>,
    pub allow_downgrade: Option<bool>,
    pub expected_target: Option<SourceServerUpdateTarget>,
}

impl SourceServerUpdateRequest {
    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "sourceServerUpdateRequest")?;
        reject_unknown_fields(
            obj,
            &["profileId", "force", "allowDowngrade", "expectedTarget"],
            "sourceServerUpdateRequest",
        )?;
        let profile_id = text_field(obj, "profileId", "sourceServerUpdateRequest")?;
        let force = optional_bool_field(obj, "force", "sourceServerUpdateRequest")?;
        let allow_downgrade =
            optional_bool_field(obj, "allowDowngrade", "sourceServerUpdateRequest")?;
        let expected_target = match obj.get("expectedTarget") {
            None | Some(Json::Null) => None,
            Some(value) => Some(SourceServerUpdateTarget::parse(
                value,
                "sourceServerUpdateRequest.expectedTarget",
            )?),
        };
        Ok(Self {
            profile_id,
            force,
            allow_downgrade,
            expected_target,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateConnectionProfileInput {
    pub profile_id: String,
    pub profile_display_name: String,
    pub source_display_name: Option<String>,
    pub target: ProfileTarget,
    pub transient_secrets: TransientSecrets,
    pub ssh_auth_method: Option<String>,
}

impl UpdateConnectionProfileInput {
    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "updateConnectionProfileInput")?;
        let profile_id = text_field(obj, "profileId", "updateConnectionProfileInput")?;
        let profile_display_name = match obj.get("profileDisplayName") {
            Some(Json::String(name)) => name.clone(),
            Some(_) => {
                return Err(ServiceError::new(
                    "updateConnectionProfileInput.profileDisplayName must be a string",
                ))
            }
            None => {
                return Err(ServiceError::new(
                    "Missing required field: updateConnectionProfileInput.profileDisplayName",
                ))
            }
        };
        let source_display_name = match obj.get("sourceDisplayName") {
            None | Some(Json::Null) => None,
            Some(Json::String(name)) => Some(name.clone()),
            Some(_) => {
                return Err(ServiceError::new(
                    "updateConnectionProfileInput.sourceDisplayName must be a string",
                ))
            }
        };
        let target_value = obj.get("target").ok_or_else(|| {
            ServiceError::new("Missing required field: updateConnectionProfileInput.target")
        })?;
        let (target, transient_secrets) =
            parse_profile_target_input_json(target_value, "updateConnectionProfileInput.target")?;
        let ssh_auth_method =
            match obj.get("sshAuthMethod") {
                None | Some(Json::Null) => None,
                Some(Json::String(value)) if value == "password" || value == "privateKey" => {
                    Some(value.clone())
                }
                Some(_) => return Err(ServiceError::new(
                    "updateConnectionProfileInput.sshAuthMethod must be 'password' or 'privateKey'",
                )),
            };
        Ok(Self {
            profile_id,
            profile_display_name,
            source_display_name,
            target,
            transient_secrets,
            ssh_auth_method,
        })
    }
}

pub fn parse_running_tasks_result(stdout: &str) -> Option<Vec<Json>> {
    let parsed: Json = serde_json::from_str(stdout.trim()).ok()?;
    let Json::Array(items) = parsed else {
        return None;
    };
    for item in &items {
        let obj = item.as_object()?;
        let valid_session = obj
            .get("sessionId")
            .and_then(Json::as_str)
            .is_some_and(|v| !v.trim().is_empty())
            && obj
                .get("workspacePath")
                .and_then(Json::as_str)
                .is_some_and(|v| !v.trim().is_empty())
            && obj
                .get("workspaceIdentity")
                .is_none_or(|value| value.as_str().is_some_and(|v| !v.trim().is_empty()));
        let kind = obj.get("kind").and_then(Json::as_str);
        let valid_worktree = (kind == Some("worktree-creating")
            || kind == Some("worktree-removing"))
            && obj
                .get("path")
                .and_then(Json::as_str)
                .is_some_and(|v| !v.trim().is_empty());
        if !valid_session && !valid_worktree {
            return None;
        }
        // The schema unions strict branches; reject mixed/invalid shapes.
        if valid_worktree && (valid_session || obj.len() != 2) {
            return None;
        }
    }
    Some(items)
}

// ── Remote projects ──────────────────────────────────────────────────────────

pub const LEGACY_SINGLE_ROOT_PROJECT_PREFIX: &str = "legacy-single-root:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRoot {
    pub root_path: String,
    pub position: i64,
    pub is_primary: bool,
}

impl ProjectRoot {
    pub fn to_json(&self) -> Json {
        json!({
            "rootPath": self.root_path,
            "position": self.position,
            "isPrimary": self.is_primary,
        })
    }

    pub fn parse(value: &Json, context: &str) -> ServiceResult<Self> {
        let obj = expect_object(value, context)?;
        reject_unknown_fields(obj, &["rootPath", "position", "isPrimary"], context)?;
        let root_path = text_field(obj, "rootPath", context)?;
        let position = match obj.get("position") {
            Some(value) => {
                let integer = json_integer(value).ok_or_else(|| {
                    ServiceError::new(format!("{context}.position must be an integer"))
                })?;
                if integer < 0 {
                    return Err(ServiceError::new(format!(
                        "{context}.position must be a non-negative integer"
                    )));
                }
                integer
            }
            None => {
                return Err(ServiceError::new(format!(
                    "Missing required field: {context}.position"
                )))
            }
        };
        let is_primary = match obj.get("isPrimary") {
            Some(Json::Bool(value)) => *value,
            _ => {
                return Err(ServiceError::new(format!(
                    "{context}.isPrimary must be a boolean"
                )))
            }
        };
        Ok(Self {
            root_path,
            position,
            is_primary,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProjectCache {
    pub project_id: String,
    pub name: String,
    pub roots: Vec<ProjectRoot>,
    pub deleted: Option<bool>,
}

impl RemoteProjectCache {
    pub fn parse(value: &Json, context: &str) -> ServiceResult<Self> {
        let obj = expect_object(value, context)?;
        reject_unknown_fields(obj, &["projectId", "name", "roots", "deleted"], context)?;
        let project_id = text_field(obj, "projectId", context)?;
        let name = text_field(obj, "name", context)?;
        let roots = match obj.get("roots") {
            Some(Json::Array(items)) => {
                let mut roots = Vec::with_capacity(items.len());
                for item in items {
                    roots.push(ProjectRoot::parse(item, &format!("{context}.roots[]"))?);
                }
                roots
            }
            Some(_) => {
                return Err(ServiceError::new(format!(
                    "{context}.roots must be an array"
                )))
            }
            None => {
                return Err(ServiceError::new(format!(
                    "Missing required field: {context}.roots"
                )))
            }
        };
        let unique_paths: HashSet<&str> =
            roots.iter().map(|root| root.root_path.as_str()).collect();
        let primary_count = roots.iter().filter(|root| root.is_primary).count();
        if unique_paths.len() != roots.len() || (!roots.is_empty() && primary_count != 1) {
            return Err(ServiceError::new("remote-project.invalid-roots"));
        }
        let deleted = optional_bool_field(obj, "deleted", context)?;
        Ok(Self {
            project_id,
            name,
            roots,
            deleted,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteProjectHost {
    pub id: String,
    pub membership_id: String,
    pub kind: String,
    pub target: Option<RemoteTargetSnapshot>,
    pub position: i64,
    pub connection_status: Option<String>,
    pub last_connection_status: Option<String>,
    pub upgrade_target: Option<String>,
    pub error_code: Option<String>,
    pub can_update_server: Option<bool>,
    pub last_connection_error: Option<String>,
    pub last_opened_at: Option<i64>,
}

impl RemoteProjectHost {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("id".to_owned(), Json::String(self.id.clone()));
        map.insert(
            "membershipId".to_owned(),
            Json::String(self.membership_id.clone()),
        );
        map.insert("kind".to_owned(), Json::String(self.kind.clone()));
        map.insert(
            "target".to_owned(),
            self.target
                .as_ref()
                .map(RemoteTargetSnapshot::to_json)
                .unwrap_or(Json::Null),
        );
        map.insert("position".to_owned(), Json::from(self.position));
        if let Some(value) = &self.connection_status {
            map.insert("connectionStatus".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.last_connection_status {
            map.insert(
                "lastConnectionStatus".to_owned(),
                Json::String(value.clone()),
            );
        }
        if let Some(value) = &self.upgrade_target {
            map.insert("upgradeTarget".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.error_code {
            map.insert("errorCode".to_owned(), Json::String(value.clone()));
        }
        if self.can_update_server == Some(true) {
            map.insert("canUpdateServer".to_owned(), Json::Bool(true));
        }
        if let Some(value) = &self.last_connection_error {
            map.insert(
                "lastConnectionError".to_owned(),
                Json::String(value.clone()),
            );
        }
        if let Some(value) = self.last_opened_at {
            map.insert("lastOpenedAt".to_owned(), Json::from(value));
        }
        Json::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteProjectEntry {
    pub id: String,
    pub host_id: String,
    pub project_id: Option<String>,
    pub name: String,
    pub roots: Vec<ProjectRoot>,
    pub legacy_workspace: Option<Json>,
    pub last_synced_at: Option<i64>,
    pub initial_position: Option<i64>,
    pub deleted: Option<bool>,
}

impl RemoteProjectEntry {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("id".to_owned(), Json::String(self.id.clone()));
        map.insert("hostId".to_owned(), Json::String(self.host_id.clone()));
        map.insert(
            "projectId".to_owned(),
            self.project_id
                .as_ref()
                .map(|value| Json::String(value.clone()))
                .unwrap_or(Json::Null),
        );
        map.insert("name".to_owned(), Json::String(self.name.clone()));
        map.insert(
            "roots".to_owned(),
            Json::Array(self.roots.iter().map(ProjectRoot::to_json).collect()),
        );
        map.insert(
            "legacyWorkspace".to_owned(),
            self.legacy_workspace.clone().unwrap_or(Json::Null),
        );
        map.insert(
            "lastSyncedAt".to_owned(),
            self.last_synced_at.map(Json::from).unwrap_or(Json::Null),
        );
        if let Some(value) = self.initial_position {
            map.insert("initialPosition".to_owned(), Json::from(value));
        }
        if self.deleted == Some(true) {
            map.insert("deleted".to_owned(), Json::Bool(true));
        }
        Json::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteProjectDirectory {
    pub hosts: Vec<RemoteProjectHost>,
    pub entries: Vec<RemoteProjectEntry>,
}

impl RemoteProjectDirectory {
    pub fn to_json(&self) -> Json {
        json!({
            "hosts": self.hosts.iter().map(RemoteProjectHost::to_json).collect::<Vec<_>>(),
            "entries": self.entries.iter().map(RemoteProjectEntry::to_json).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectionStateProjection {
    pub connection_status: Option<String>,
    pub last_connection_error: Option<String>,
    pub last_connection_status: Option<String>,
    pub upgrade_target: Option<String>,
    pub error_code: Option<String>,
    pub can_update_server: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteProjectHostUpdateInput {
    pub force: bool,
    pub expected_target: Option<SourceServerUpdateTarget>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteProjectHostUpdateOutcome {
    Updated {
        host_id: String,
    },
    RunningTasks {
        expected_target: Json,
        running_tasks: Option<Vec<Json>>,
    },
}

impl RemoteProjectHostUpdateOutcome {
    pub fn to_json(&self, host: Option<&RemoteProjectHost>) -> ServiceResult<Json> {
        match self {
            Self::Updated { host_id: _ } => {
                let host =
                    host.ok_or_else(|| ServiceError::coded("remote-project.host-removed"))?;
                Ok(json!({ "status": "updated", "host": host.to_json() }))
            }
            Self::RunningTasks {
                expected_target,
                running_tasks,
            } => {
                let mut map = Map::new();
                map.insert(
                    "status".to_owned(),
                    Json::String("running-tasks".to_owned()),
                );
                map.insert("expectedTarget".to_owned(), expected_target.clone());
                if let Some(tasks) = running_tasks {
                    map.insert("runningTasks".to_owned(), Json::Array(tasks.clone()));
                }
                let _ = map;
                Ok(json!({
                    "status": "running-tasks",
                    "expectedTarget": expected_target,
                    "runningTasks": running_tasks,
                }))
            }
        }
    }
}

// ── Source server workspace models ───────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveWorkspaceRequest {
    pub workspace_path: String,
    pub legacy_route_hint: Option<String>,
}

impl ResolveWorkspaceRequest {
    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "sourceServerResolveWorkspaceRequest")?;
        reject_unknown_fields(
            obj,
            &["workspacePath", "legacyRouteHint"],
            "sourceServerResolveWorkspaceRequest",
        )?;
        Ok(Self {
            workspace_path: text_field(
                obj,
                "workspacePath",
                "sourceServerResolveWorkspaceRequest",
            )?,
            legacy_route_hint: optional_text_field(
                obj,
                "legacyRouteHint",
                "sourceServerResolveWorkspaceRequest",
            )?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveWorkspaceResult {
    pub canonical_workspace_key: String,
    pub merged_keys: Vec<String>,
    pub migration_id: Option<String>,
}

impl ResolveWorkspaceResult {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert(
            "canonicalWorkspaceKey".to_owned(),
            Json::String(self.canonical_workspace_key.clone()),
        );
        map.insert(
            "mergedKeys".to_owned(),
            Json::Array(self.merged_keys.iter().cloned().map(Json::String).collect()),
        );
        if let Some(id) = &self.migration_id {
            map.insert("migrationId".to_owned(), Json::String(id.clone()));
        }
        Json::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPathAction {
    pub workspace_path: String,
    pub migration_id: Option<String>,
}

impl MigrationPathAction {
    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "sourceServerMigrationPathAction")?;
        reject_unknown_fields(
            obj,
            &["workspacePath", "migrationId"],
            "sourceServerMigrationPathAction",
        )?;
        let workspace_path = text_field(obj, "workspacePath", "sourceServerMigrationPathAction")?;
        let migration_id =
            optional_text_field(obj, "migrationId", "sourceServerMigrationPathAction")?;
        Ok(Self {
            workspace_path,
            migration_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationConflict {
    pub kind: String,
    pub key: String,
    pub task_id: Option<String>,
    pub relative_path: Option<String>,
    pub source_key: String,
    pub canonical_key: String,
    pub reason: String,
}

impl MigrationConflict {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("kind".to_owned(), Json::String(self.kind.clone()));
        map.insert("key".to_owned(), Json::String(self.key.clone()));
        if let Some(value) = &self.task_id {
            map.insert("taskId".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.relative_path {
            map.insert("relativePath".to_owned(), Json::String(value.clone()));
        }
        map.insert(
            "sourceKey".to_owned(),
            Json::String(self.source_key.clone()),
        );
        map.insert(
            "canonicalKey".to_owned(),
            Json::String(self.canonical_key.clone()),
        );
        map.insert("reason".to_owned(), Json::String(self.reason.clone()));
        Json::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReportRow {
    pub migration_id: String,
    pub workspace_path: String,
    pub canonical_key: String,
    pub variant_keys: Vec<String>,
    pub status: String,
    pub phase: Option<String>,
    pub error_code: Option<String>,
    pub task_backup_path: Option<String>,
    pub session_backup_path: Option<String>,
    pub updated_at: i64,
    pub abandoned_at: Option<i64>,
    pub abandoned_trigger: Option<String>,
    pub conflicts: Vec<MigrationConflict>,
}

impl MigrationReportRow {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert(
            "migrationId".to_owned(),
            Json::String(self.migration_id.clone()),
        );
        map.insert(
            "workspacePath".to_owned(),
            Json::String(self.workspace_path.clone()),
        );
        map.insert(
            "canonicalKey".to_owned(),
            Json::String(self.canonical_key.clone()),
        );
        map.insert(
            "variantKeys".to_owned(),
            Json::Array(
                self.variant_keys
                    .iter()
                    .cloned()
                    .map(Json::String)
                    .collect(),
            ),
        );
        map.insert("status".to_owned(), Json::String(self.status.clone()));
        if let Some(value) = &self.phase {
            map.insert("phase".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.error_code {
            map.insert("errorCode".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.task_backup_path {
            map.insert("taskBackupPath".to_owned(), Json::String(value.clone()));
        }
        if let Some(value) = &self.session_backup_path {
            map.insert("sessionBackupPath".to_owned(), Json::String(value.clone()));
        }
        map.insert("updatedAt".to_owned(), Json::from(self.updated_at));
        if let Some(value) = self.abandoned_at {
            map.insert("abandonedAt".to_owned(), Json::from(value));
        }
        if let Some(value) = &self.abandoned_trigger {
            map.insert("abandonedTrigger".to_owned(), Json::String(value.clone()));
        }
        map.insert(
            "conflicts".to_owned(),
            Json::Array(
                self.conflicts
                    .iter()
                    .map(MigrationConflict::to_json)
                    .collect(),
            ),
        );
        Json::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationReport {
    pub rows: Vec<MigrationReportRow>,
}

impl MigrationReport {
    pub fn to_json(&self) -> Json {
        json!({
            "rows": self.rows.iter().map(MigrationReportRow::to_json).collect::<Vec<_>>(),
        })
    }
}
