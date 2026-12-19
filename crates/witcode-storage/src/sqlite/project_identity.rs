use serde_json::Value;

use crate::error::{Result, StorageError};
use crate::paths::normalize_workspace_path_for_identity;

const REMOTE_IDENTITY_PREFIX: &str = "remote:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRemoteWorkspaceIdentity {
    pub kind: String,
    pub source_server_id: Option<String>,
    pub workspace_path: String,
}

fn authority_segments(kind: &str) -> Option<usize> {
    match kind {
        "ssh" => Some(3),
        "wsl" | "docker" | "server" => Some(1),
        _ => None,
    }
}

fn normalize_server_id_for_identity(server_id: &str) -> Result<String> {
    let trimmed = server_id.trim().to_ascii_lowercase();
    let mut out = String::new();
    let mut in_invalid = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            in_invalid = false;
        } else if !in_invalid {
            out.push('-');
            in_invalid = true;
        }
    }
    let normalized = out.trim_matches('-').to_string();
    if normalized.is_empty() {
        return Err(StorageError::InvalidMigration {
            message: "serverId must contain at least one identity-safe character".to_string(),
        });
    }
    Ok(normalized)
}

fn node_url_host(url: &str) -> String {
    let without_scheme = match url.find("://") {
        Some(index) => &url[index + 3..],
        None => url,
    };
    let authority_end = without_scheme
        .find(['/', '?', '#'])
        .unwrap_or(without_scheme.len());
    let authority = &without_scheme[..authority_end];
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    host_port.to_string()
}

fn resolve_server_identity_id(target: &Value) -> String {
    let explicit = target
        .get("serverId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            target
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(ToOwned::to_owned)
        });
    if let Some(explicit) = explicit {
        return explicit;
    }
    let url = target
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let host = node_url_host(url);
    if host.is_empty() {
        url.to_string()
    } else {
        host
    }
}

pub fn build_server_remote_workspace_identity(
    server_id: &str,
    workspace_path: &str,
) -> Result<String> {
    let server_id = normalize_server_id_for_identity(server_id)?;
    let workspace_path = normalize_workspace_path_for_identity(workspace_path);
    Ok(format!(
        "{REMOTE_IDENTITY_PREFIX}server:{server_id}:{workspace_path}"
    ))
}

pub fn build_remote_workspace_identity(workspace_path: &str, target: &Value) -> Result<String> {
    let normalized_path = normalize_workspace_path_for_identity(workspace_path);
    let kind = target.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "ssh" => {
            let host = target
                .get("host")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let port = target.get("port").and_then(Value::as_i64).unwrap_or(22);
            let username = target
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            Ok(format!(
                "remote:ssh:{host}:{port}:{username}:{normalized_path}"
            ))
        }
        "wsl" => {
            let distro = target
                .get("distro")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or("default");
            let user = target
                .get("user")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty());
            Ok(match user {
                Some(user) => format!("remote:wsl:{distro}:{user}:{normalized_path}"),
                None => format!("remote:wsl:{distro}:{normalized_path}"),
            })
        }
        "docker" => {
            let container = target
                .get("container")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(format!("remote:docker:{container}:{normalized_path}"))
        }
        "server" => {
            let server_id = resolve_server_identity_id(target);
            build_server_remote_workspace_identity(&server_id, &normalized_path)
        }
        other => Err(StorageError::InvalidMigration {
            message: format!("Unsupported remote target kind: {other}"),
        }),
    }
}

pub fn parse_remote_workspace_identity(identity: &str) -> Option<ParsedRemoteWorkspaceIdentity> {
    let rest = identity.strip_prefix(REMOTE_IDENTITY_PREFIX)?;
    let kind_end = rest.find(':')?;
    if kind_end == 0 {
        return None;
    }
    let kind = &rest[..kind_end];
    let segments = authority_segments(kind)?;
    let mut cursor = kind_end + 1;
    let mut source_server_id: Option<String> = None;
    for index in 0..segments {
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
            source_server_id = Some(rest[cursor..next].to_string());
        }
        cursor = next + 1;
    }
    if kind == "wsl" && rest.as_bytes().get(cursor) != Some(&b'/') {
        let user_end = rest[cursor..].find(':').map(|offset| cursor + offset)?;
        if user_end <= cursor {
            return None;
        }
        cursor = user_end + 1;
    }
    let workspace_path = rest.get(cursor..)?;
    if !workspace_path.starts_with('/') {
        return None;
    }
    Some(ParsedRemoteWorkspaceIdentity {
        kind: kind.to_string(),
        source_server_id,
        workspace_path: workspace_path.to_string(),
    })
}

pub fn remote_host_id_from_workspace_identity(identity: &str) -> Option<String> {
    let parsed = parse_remote_workspace_identity(identity)?;
    let prefix_len = identity
        .len()
        .checked_sub(parsed.workspace_path.len() + 1)?;
    identity.get(..prefix_len).map(ToOwned::to_owned)
}

pub fn host_for_workspace(workspace_key: &str) -> (String, String) {
    match parse_remote_workspace_identity(workspace_key) {
        Some(parsed) => (
            remote_host_id_from_workspace_identity(workspace_key)
                .unwrap_or_else(|| "local".to_string()),
            parsed.kind,
        ),
        None => ("local".to_string(), "local".to_string()),
    }
}

pub fn resolve_workspace_key(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    workspace_identity
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(workspace_path)
        .to_string()
}
