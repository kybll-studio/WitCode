//! Remote workspace identity construction/parsing.
//!
//! Mirrors upstream `packages/shared/src/remote-workspace-identity.ts`:
//! `remote:ssh:<host>:<port>:<username>:<path>`, `remote:wsl:<distro>[:<user>]:<path>`,
//! `remote:docker:<container>:<path>` and `remote:server:<serverId>:<path>`.

use crate::model::{ProfileTarget, RemoteTargetSnapshot};

pub const REMOTE_IDENTITY_PREFIX: &str = "remote:";
pub const SERVER_IDENTITY_PREFIX: &str = "remote:server:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRemoteWorkspaceIdentity {
    pub kind: String,
    pub source_server_id: Option<String>,
    pub workspace_path: String,
}

fn is_remote_kind(value: &str) -> bool {
    matches!(value, "ssh" | "wsl" | "docker" | "server")
}

pub fn normalize_workspace_path_for_identity(workspace_path: &str) -> String {
    let normalized = workspace_path.replace('\\', "/");
    let mut collapsed = String::with_capacity(normalized.len() + 1);
    let mut previous_slash = false;
    for ch in normalized.chars() {
        if ch == '/' {
            if !previous_slash {
                collapsed.push(ch);
            }
            previous_slash = true;
        } else {
            collapsed.push(ch);
            previous_slash = false;
        }
    }
    let trimmed = collapsed.trim_matches('/');
    format!("/{trimmed}")
}

pub fn normalize_server_id_for_identity(server_id: &str) -> Result<String, String> {
    let lowered = server_id.trim().to_lowercase();
    let mut normalized = String::with_capacity(lowered.len());
    let mut last_dash = false;
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            normalized.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            normalized.push('-');
            last_dash = true;
        }
    }
    let trimmed = normalized.trim_matches('-');
    if trimmed.is_empty() {
        return Err("serverId must contain at least one identity-safe character".to_owned());
    }
    Ok(trimmed.to_owned())
}

pub fn build_server_remote_workspace_identity(
    server_id: &str,
    workspace_path: &str,
) -> Result<String, String> {
    let normalized_server = normalize_server_id_for_identity(server_id)?;
    let normalized_path = normalize_workspace_path_for_identity(workspace_path);
    Ok(format!(
        "{SERVER_IDENTITY_PREFIX}{normalized_server}:{normalized_path}"
    ))
}

fn resolve_server_identity_id_from_snapshot(target: &crate::model::ServerTarget) -> String {
    if let Some(server_id) = target
        .server_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return server_id.to_owned();
    }
    if let Some(name) = target
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return name.to_owned();
    }
    match url::Url::parse(target.url.trim()) {
        Ok(parsed) => parsed
            .host_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| target.url.trim().to_owned()),
        Err(_) => target.url.trim().to_owned(),
    }
}

pub fn build_remote_workspace_identity(workspace_path: &str, target: &ProfileTarget) -> String {
    let normalized_path = normalize_workspace_path_for_identity(workspace_path);
    match target {
        ProfileTarget::Ssh(ssh) => format!(
            "remote:ssh:{}:{}:{}:{}",
            ssh.host.trim().to_lowercase(),
            ssh.port.unwrap_or(22),
            ssh.username.trim(),
            normalized_path
        ),
        ProfileTarget::Wsl(wsl) => {
            let distro = wsl
                .distro
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("default");
            match wsl
                .user
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(user) => format!("remote:wsl:{distro}:{user}:{normalized_path}"),
                None => format!("remote:wsl:{distro}:{normalized_path}"),
            }
        }
        ProfileTarget::Docker(docker) => {
            format!("remote:docker:{}:{normalized_path}", docker.container)
        }
    }
}

pub fn build_remote_workspace_identity_from_snapshot(
    workspace_path: &str,
    target: &RemoteTargetSnapshot,
) -> Result<String, String> {
    let normalized_path = normalize_workspace_path_for_identity(workspace_path);
    match target {
        RemoteTargetSnapshot::Ssh(ssh) => Ok(format!(
            "remote:ssh:{}:{}:{}:{}",
            ssh.host.trim().to_lowercase(),
            ssh.port.unwrap_or(22),
            ssh.username.trim(),
            normalized_path
        )),
        RemoteTargetSnapshot::Wsl(wsl) => {
            let distro = wsl
                .distro
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("default");
            match wsl
                .user
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(user) => Ok(format!("remote:wsl:{distro}:{user}:{normalized_path}")),
                None => Ok(format!("remote:wsl:{distro}:{normalized_path}")),
            }
        }
        RemoteTargetSnapshot::Docker(docker) => Ok(format!(
            "remote:docker:{}:{normalized_path}",
            docker.container
        )),
        RemoteTargetSnapshot::Server(server) => build_server_remote_workspace_identity(
            &resolve_server_identity_id_from_snapshot(server),
            &normalized_path,
        ),
    }
}

pub fn parse_remote_workspace_identity(identity: &str) -> Option<ParsedRemoteWorkspaceIdentity> {
    let rest = identity.strip_prefix(REMOTE_IDENTITY_PREFIX)?;
    let kind_end = rest.find(':')?;
    if kind_end == 0 {
        return None;
    }
    let kind = &rest[..kind_end];
    if !is_remote_kind(kind) {
        return None;
    }
    let authority_segments = match kind {
        "ssh" => 3,
        _ => 1,
    };
    let mut cursor = kind_end + 1;
    let mut source_server_id = None;
    for index in 0..authority_segments {
        let separator = if kind == "ssh" && index == 2 {
            ":/"
        } else {
            ":"
        };
        let next = rest[cursor..]
            .find(separator)
            .map(|offset| cursor + offset)?;
        if next <= cursor {
            return None;
        }
        if kind == "server" && index == 0 {
            source_server_id = Some(rest[cursor..next].to_owned());
        }
        cursor = next + 1;
    }
    if kind == "wsl" && !rest[cursor..].starts_with('/') {
        let user_end = rest[cursor..].find(':').map(|offset| cursor + offset)?;
        if user_end <= cursor {
            return None;
        }
        cursor = user_end + 1;
    }
    let workspace_path = &rest[cursor..];
    if !workspace_path.starts_with('/') {
        return None;
    }
    Some(ParsedRemoteWorkspaceIdentity {
        kind: kind.to_owned(),
        source_server_id,
        workspace_path: workspace_path.to_owned(),
    })
}

pub fn is_remote_workspace_identity(identity: &str) -> bool {
    parse_remote_workspace_identity(identity).is_some()
}

pub fn is_legacy_remote_key(value: &str) -> bool {
    is_remote_workspace_identity(value)
        && (value.starts_with("remote:ssh:")
            || value.starts_with("remote:wsl:")
            || value.starts_with("remote:docker:"))
}

pub fn remote_host_id_from_workspace_identity(identity: &str) -> Option<String> {
    let parsed = parse_remote_workspace_identity(identity)?;
    let cut = identity
        .len()
        .checked_sub(parsed.workspace_path.len() + 1)?;
    Some(identity[..cut].to_owned())
}

pub fn build_remote_host_workspace_identity(
    host_id: &str,
    workspace_path: &str,
) -> Result<String, String> {
    let identity = format!(
        "{host_id}:{}",
        normalize_workspace_path_for_identity(workspace_path)
    );
    if remote_host_id_from_workspace_identity(&identity).as_deref() != Some(host_id) {
        return Err("Invalid remote host identity".to_owned());
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_identities() {
        let ssh = ProfileTarget::Ssh(crate::model::SshTarget {
            host: "Example.COM".to_owned(),
            port: Some(2222),
            username: "alice".to_owned(),
            ssh_config_alias: None,
            private_key_path: None,
            asset_install_mode: None,
            resource_packages: None,
            password_credential_key: None,
            private_key_passphrase_credential_key: None,
        });
        let identity = build_remote_workspace_identity("/home/alice/./app/", &ssh);
        assert_eq!(
            identity,
            "remote:ssh:example.com:2222:alice:/home/alice/./app"
        );
        let parsed = parse_remote_workspace_identity(&identity).unwrap();
        assert_eq!(parsed.kind, "ssh");
        assert_eq!(parsed.workspace_path, "/home/alice/./app");
        assert_eq!(
            remote_host_id_from_workspace_identity(&identity).as_deref(),
            Some("remote:ssh:example.com:2222:alice")
        );
    }

    #[test]
    fn parses_server_host_identity() {
        let host = build_remote_host_workspace_identity("remote:server:abc-123", "/").unwrap();
        assert_eq!(host, "remote:server:abc-123:/");
        let parsed = parse_remote_workspace_identity(&host).unwrap();
        assert_eq!(parsed.kind, "server");
        assert_eq!(parsed.source_server_id.as_deref(), Some("abc-123"));
    }
}
