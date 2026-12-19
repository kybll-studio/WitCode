//! MCP server configuration loading for the runtime layer.
//!
//! Mirrors upstream `packages/services/src/mcp-sync/mcpSyncService.ts`:
//!
//! - user scope: `~/.witcode/cli/config.json` (`mcp.servers`), falling back to
//!   `~/.agents/mcp.json` (`mcpServers`) when the preferred file has no server entries;
//! - workspace scope: `<workspace>/.witcode/config.json` (`mcp.servers`), falling back to
//!   `<workspace>/.agents/mcp.json` (`mcpServers`) when the preferred file has no entries.
//!
//! File-level JSON/shape errors are returned explicitly. Invalid individual server entries
//! are skipped and reported as [`ConfigDiagnostic`]s so one malformed entry does not discard
//! the remaining servers. Server objects are validated/normalized by `witcode-mcp`'s strict
//! [`witcode_mcp::config`] parser (including legacy `environment` / `enable` / `http_headers`
//! aliases).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use witcode_mcp::config::{
    extract_mcp_servers_from_config, ConfigDiagnostic, ServerConfig, ServerSourceKind,
    CONFIG_MCP_SERVER_INVALID,
};
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::McpRuntimeError;

/// Scope a server declaration came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpConfigScope {
    User,
    Workspace,
}

impl McpConfigScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Workspace => "workspace",
        }
    }

    pub fn source_kind(self) -> ServerSourceKind {
        match self {
            Self::User => ServerSourceKind::User,
            Self::Workspace => ServerSourceKind::Workspace,
        }
    }
}

/// Provenance of one configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerOrigin {
    /// User or workspace scope.
    pub scope: McpConfigScope,
    /// Value written into `CommonServerConfig::source` (drives trust evaluation).
    pub source_kind: ServerSourceKind,
    /// Configuration file this entry was declared in, if any.
    pub config_path: Option<PathBuf>,
    /// Declaration paths used for workspace trust digests (upstream `sourcePaths`).
    pub source_paths: Vec<String>,
}

impl McpServerOrigin {
    /// Origin for a user-directory configuration file.
    pub fn user(config_path: Option<PathBuf>) -> Self {
        let source_paths = config_path
            .as_ref()
            .map(|path| vec![path.to_string_lossy().into_owned()])
            .unwrap_or_default();
        Self {
            scope: McpConfigScope::User,
            source_kind: ServerSourceKind::User,
            config_path,
            source_paths,
        }
    }

    /// Origin for a workspace-directory configuration file (trust-gated).
    pub fn workspace(config_path: Option<PathBuf>) -> Self {
        let source_paths = config_path
            .as_ref()
            .map(|path| vec![path.to_string_lossy().into_owned()])
            .unwrap_or_default();
        Self {
            scope: McpConfigScope::Workspace,
            source_kind: ServerSourceKind::Workspace,
            config_path,
            source_paths,
        }
    }

    /// Origin for an explicitly injected server (host-provided config).
    pub fn injected(source_kind: ServerSourceKind) -> Self {
        let scope = if source_kind == ServerSourceKind::Workspace {
            McpConfigScope::Workspace
        } else {
            McpConfigScope::User
        };
        Self {
            scope,
            source_kind,
            config_path: None,
            source_paths: Vec::new(),
        }
    }
}

/// One configured MCP server plus its provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerEntry {
    pub name: String,
    pub config: ServerConfig,
    pub origin: McpServerOrigin,
}

impl McpServerEntry {
    /// Build an entry, validating the name and stamping `source.kind` from the origin.
    pub fn new(
        name: impl Into<String>,
        mut config: ServerConfig,
        origin: McpServerOrigin,
    ) -> Result<Self, McpRuntimeError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(McpRuntimeError::Config(
                "MCP server name must not be empty".to_string(),
            ));
        }
        config.set_source(origin.source_kind);
        Ok(Self {
            name,
            config,
            origin,
        })
    }

    /// Convenience constructor for a user-scoped injected server.
    pub fn user(name: impl Into<String>, config: ServerConfig) -> Result<Self, McpRuntimeError> {
        Self::new(
            name,
            config,
            McpServerOrigin::injected(ServerSourceKind::User),
        )
    }

    /// Convenience constructor for a workspace-scoped injected server.
    pub fn workspace(
        name: impl Into<String>,
        config: ServerConfig,
        config_path: Option<PathBuf>,
    ) -> Result<Self, McpRuntimeError> {
        Self::new(name, config, McpServerOrigin::workspace(config_path))
    }

    /// Effective declaration paths used for workspace trust digests.
    pub fn effective_source_paths(&self) -> Vec<String> {
        if !self.origin.source_paths.is_empty() {
            return self.origin.source_paths.clone();
        }
        self.origin
            .config_path
            .as_ref()
            .map(|path| vec![path.to_string_lossy().into_owned()])
            .unwrap_or_default()
    }
}

/// Result of loading all configured servers from files and/or injection.
#[derive(Debug, Clone, Default)]
pub struct LoadedMcpConfig {
    pub servers: BTreeMap<String, McpServerEntry>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

impl LoadedMcpConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Insert an entry, replacing an existing server with the same name.
    pub fn insert(&mut self, entry: McpServerEntry) {
        self.servers.insert(entry.name.clone(), entry);
    }

    /// Merge another loaded config into this one. Existing servers are replaced by name
    /// (used so workspace declarations override same-named user declarations).
    pub fn merge(&mut self, other: LoadedMcpConfig) {
        for (name, entry) in other.servers {
            self.servers.insert(name, entry);
        }
        self.diagnostics.extend(other.diagnostics);
    }

    /// Build a loaded config from injected `ServerConfig` values (user scope).
    pub fn from_server_configs(
        servers: BTreeMap<String, ServerConfig>,
    ) -> Result<Self, McpRuntimeError> {
        let mut loaded = Self::default();
        for (name, config) in servers {
            loaded.insert(McpServerEntry::user(name, config)?);
        }
        Ok(loaded)
    }
}

/// Directory/file layout for WitCode + `.agents` MCP configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfigPaths {
    /// `~/.witcode/cli/config.json` (`mcp.servers`).
    pub user_config: PathBuf,
    /// `~/.agents/mcp.json` (`mcpServers` fallback).
    pub user_agents_config: PathBuf,
    /// `<workspace>/.witcode/config.json` (`mcp.servers`).
    pub workspace_config: Option<PathBuf>,
    /// `<workspace>/.agents/mcp.json` (`mcpServers` fallback).
    pub workspace_agents_config: Option<PathBuf>,
}

impl McpConfigPaths {
    /// Derive paths from [`WitcodePaths`] and optional workspace directory.
    pub fn from_witcode_paths(paths: &WitcodePaths, workspace_dir: Option<&Path>) -> Self {
        let home = paths.agent_user_instructions_home_dir();
        Self {
            user_config: paths.cli_config_file(),
            user_agents_config: home.join(".agents").join("mcp.json"),
            workspace_config: workspace_dir.map(|dir| dir.join(".witcode").join("config.json")),
            workspace_agents_config: workspace_dir.map(|dir| dir.join(".agents").join("mcp.json")),
        }
    }

    /// Derive paths from an explicit home directory.
    pub fn from_home(home: &Path, workspace_dir: Option<&Path>) -> Self {
        Self {
            user_config: home
                .join(DATA_ROOT_DIR_NAME)
                .join("cli")
                .join("config.json"),
            user_agents_config: home.join(".agents").join("mcp.json"),
            workspace_config: workspace_dir.map(|dir| dir.join(".witcode").join("config.json")),
            workspace_agents_config: workspace_dir.map(|dir| dir.join(".agents").join("mcp.json")),
        }
    }

    /// Attach/replace the workspace directory.
    pub fn with_workspace_dir(mut self, workspace_dir: &Path) -> Self {
        self.workspace_config = Some(workspace_dir.join(".witcode").join("config.json"));
        self.workspace_agents_config = Some(workspace_dir.join(".agents").join("mcp.json"));
        self
    }

    /// Existing workspace config paths in preference order.
    pub fn workspace_config_paths(&self) -> Vec<PathBuf> {
        [&self.workspace_config, &self.workspace_agents_config]
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }
}

/// Parsed contents of a single MCP config file.
#[derive(Debug, Clone)]
pub struct ParsedMcpConfigFile {
    pub path: PathBuf,
    pub scope: McpConfigScope,
    /// Number of raw server entries found before validation (used for upstream
    /// `.witcode` -> `.agents` fallback selection).
    pub raw_server_count: usize,
    pub servers: BTreeMap<String, McpServerEntry>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Parse an MCP config document (`mcp.servers` or `mcpServers`) into valid servers and
/// per-server diagnostics. Returns `Err` only when the container shape itself is invalid.
pub fn parse_mcp_config_value(
    value: &Value,
) -> Result<(BTreeMap<String, ServerConfig>, Vec<ConfigDiagnostic>), String> {
    extract_mcp_servers_from_config(value)
}

fn raw_server_count(root: &Map<String, Value>) -> Result<usize, String> {
    if let Some(mcp) = root.get("mcp") {
        let Some(mcp_object) = mcp.as_object() else {
            return Err("mcp must be an object".to_string());
        };
        if let Some(servers) = mcp_object.get("servers") {
            let Some(map) = servers.as_object() else {
                return Err("mcp.servers must be an object".to_string());
            };
            return Ok(map.len());
        }
    }
    if let Some(servers) = root.get("mcpServers") {
        let Some(map) = servers.as_object() else {
            return Err("mcpServers must be an object".to_string());
        };
        return Ok(map.len());
    }
    Ok(0)
}

fn insert_diagnostic(
    diagnostics: &mut Vec<ConfigDiagnostic>,
    path_prefix: &str,
    name: &str,
    message: impl Into<String>,
) {
    diagnostics.push(ConfigDiagnostic {
        code: CONFIG_MCP_SERVER_INVALID.to_string(),
        path: format!("{path_prefix}.{name}"),
        severity: witcode_mcp::DiagnosticSeverity::Warning,
        message: message.into(),
    });
}

/// Parse an in-memory JSON MCP configuration document for a scope. Server entries with an
/// empty name are skipped with a diagnostic.
pub fn parse_mcp_config_document(
    value: &Value,
    scope: McpConfigScope,
) -> Result<LoadedMcpConfig, McpRuntimeError> {
    let Some(root) = value.as_object() else {
        return Err(McpRuntimeError::Config(
            "MCP configuration must be a JSON object".to_string(),
        ));
    };
    let _ = raw_server_count(root).map_err(McpRuntimeError::Config)?;
    let (servers, mut diagnostics) =
        extract_mcp_servers_from_config(value).map_err(McpRuntimeError::Config)?;
    let kind = scope.source_kind();
    let mut loaded = LoadedMcpConfig::default();
    for (name, mut config) in servers {
        if name.trim().is_empty() {
            insert_diagnostic(
                &mut diagnostics,
                "mcp.servers",
                &name,
                "server name must not be empty",
            );
            continue;
        }
        config.set_source(kind);
        let origin = McpServerOrigin {
            scope,
            source_kind: kind,
            config_path: None,
            source_paths: Vec::new(),
        };
        loaded.insert(McpServerEntry {
            name,
            config,
            origin,
        });
    }
    loaded.diagnostics = diagnostics;
    Ok(loaded)
}

/// Load one optional MCP configuration file. Missing files return `Ok(None)`; JSON syntax and
/// container-shape errors return [`McpRuntimeError::ConfigFileParse`].
pub fn load_mcp_config_file(
    path: &Path,
    scope: McpConfigScope,
) -> Result<Option<ParsedMcpConfigFile>, McpRuntimeError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(McpRuntimeError::ConfigFileRead {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|error| McpRuntimeError::ConfigFileParse {
            path: path.to_path_buf(),
            message: format!("invalid JSON: {error}"),
        })?;
    let Some(root) = value.as_object() else {
        return Err(McpRuntimeError::ConfigFileParse {
            path: path.to_path_buf(),
            message: "MCP configuration file must contain a JSON object".to_string(),
        });
    };
    let count = raw_server_count(root).map_err(|message| McpRuntimeError::ConfigFileParse {
        path: path.to_path_buf(),
        message,
    })?;
    let (servers, mut diagnostics) =
        extract_mcp_servers_from_config(&value).map_err(|message| {
            McpRuntimeError::ConfigFileParse {
                path: path.to_path_buf(),
                message,
            }
        })?;
    let kind = scope.source_kind();
    let path_string = path.to_string_lossy().into_owned();
    let mut entries = BTreeMap::new();
    for (name, mut config) in servers {
        if name.trim().is_empty() {
            // The map key must be usable; report as a diagnostic instead of registering.
            insert_diagnostic(
                &mut diagnostics,
                "mcp.servers",
                &name,
                "server name must not be empty",
            );
            continue;
        }
        config.set_source(kind);
        let origin = McpServerOrigin {
            scope,
            source_kind: kind,
            config_path: Some(path.to_path_buf()),
            source_paths: vec![path_string.clone()],
        };
        entries.insert(
            name.clone(),
            McpServerEntry {
                name,
                config,
                origin,
            },
        );
    }
    Ok(Some(ParsedMcpConfigFile {
        path: path.to_path_buf(),
        scope,
        raw_server_count: count,
        servers: entries,
        diagnostics,
    }))
}

/// Load one scope (`primary` preferred, `fallback` used only when the preferred file has zero
/// raw server entries, matching upstream `readDirectoryServersFromPreferredSources`).
fn load_scope_servers(
    primary: &Path,
    fallback: Option<&Path>,
    scope: McpConfigScope,
) -> Result<LoadedMcpConfig, McpRuntimeError> {
    let mut loaded = LoadedMcpConfig::default();
    if let Some(file) = load_mcp_config_file(primary, scope)? {
        if file.raw_server_count > 0 {
            loaded.servers.extend(file.servers);
            loaded.diagnostics.extend(file.diagnostics);
            return Ok(loaded);
        }
        loaded.diagnostics.extend(file.diagnostics);
    }
    if let Some(fallback) = fallback {
        if let Some(file) = load_mcp_config_file(fallback, scope)? {
            loaded.servers.extend(file.servers);
            loaded.diagnostics.extend(file.diagnostics);
        }
    }
    Ok(loaded)
}

/// Load user + workspace MCP configurations. Workspace declarations override same-named user
/// declarations (project specificity wins, matching upstream config layering).
pub fn load_mcp_config_from_paths(
    paths: &McpConfigPaths,
) -> Result<LoadedMcpConfig, McpRuntimeError> {
    let user = load_scope_servers(
        &paths.user_config,
        Some(&paths.user_agents_config),
        McpConfigScope::User,
    )?;
    let workspace = match (&paths.workspace_config, &paths.workspace_agents_config) {
        (Some(primary), fallback) => {
            load_scope_servers(primary, fallback.as_deref(), McpConfigScope::Workspace)?
        }
        (None, Some(fallback)) => load_scope_servers(fallback, None, McpConfigScope::Workspace)?,
        (None, None) => LoadedMcpConfig::default(),
    };
    let mut merged = user;
    merged.merge(workspace);
    Ok(merged)
}

/// Load MCP configuration from [`WitcodePaths`] (user directory) and an optional workspace.
pub fn load_mcp_config_from_witcode_paths(
    paths: &WitcodePaths,
    workspace_dir: Option<&Path>,
) -> Result<LoadedMcpConfig, McpRuntimeError> {
    let config_paths = McpConfigPaths::from_witcode_paths(paths, workspace_dir);
    load_mcp_config_from_paths(&config_paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_document_with_legacy_aliases_and_reports_bad_entries() {
        let value = json!({
            "mcp": {
                "servers": {
                    "fs": {
                        "command": "node",
                        "args": ["server.js"],
                        "environment": {"SECRET": "1"},
                        "enable": false
                    },
                    "remote": {
                        "type": "remote",
                        "url": "https://example.test/mcp",
                        "http_headers": {"Authorization": "Bearer x"}
                    },
                    "broken": {"type": "http", "url": "https://x", "unknownField": true}
                }
            }
        });
        let loaded = parse_mcp_config_document(&value, McpConfigScope::Workspace).unwrap();
        assert_eq!(loaded.servers.len(), 2);
        assert_eq!(loaded.diagnostics.len(), 1);
        assert_eq!(loaded.diagnostics[0].code, CONFIG_MCP_SERVER_INVALID);
        assert!(loaded.diagnostics[0].path.contains("broken"));

        let fs = loaded.servers.get("fs").unwrap();
        assert_eq!(fs.origin.scope, McpConfigScope::Workspace);
        assert_eq!(fs.config.source_kind(), Some(ServerSourceKind::Workspace));
        assert!(!fs.config.enabled());
        assert_eq!(
            fs.config.transport_type(),
            witcode_mcp::TransportKind::Stdio
        );
        match &fs.config {
            ServerConfig::Stdio(stdio) => {
                assert_eq!(stdio.env.get("SECRET").map(String::as_str), Some("1"));
            }
            other => panic!("expected stdio, got {other:?}"),
        }

        let remote = loaded.servers.get("remote").unwrap();
        assert_eq!(remote.origin.scope, McpConfigScope::Workspace);
        assert_eq!(
            remote.config.transport_type(),
            witcode_mcp::TransportKind::Http
        );
        match &remote.config {
            ServerConfig::Http(http) => {
                assert_eq!(
                    http.headers.get("Authorization").map(String::as_str),
                    Some("Bearer x")
                );
            }
            other => panic!("expected http, got {other:?}"),
        }
    }

    #[test]
    fn rejects_wrong_container_shapes() {
        assert!(parse_mcp_config_document(&json!([]), McpConfigScope::User).is_err());
        assert!(parse_mcp_config_document(&json!({"mcp": []}), McpConfigScope::User).is_err());
        assert!(
            parse_mcp_config_document(&json!({"mcp": {"servers": []}}), McpConfigScope::User)
                .is_err()
        );
        assert!(
            parse_mcp_config_document(&json!({"mcpServers": "nope"}), McpConfigScope::User)
                .is_err()
        );
        let empty = parse_mcp_config_document(&json!({}), McpConfigScope::User).unwrap();
        assert!(empty.is_empty());
        assert!(empty.diagnostics.is_empty());
    }

    #[test]
    fn empty_document_with_mcp_object_is_valid() {
        let loaded = parse_mcp_config_document(&json!({"mcp": {}}), McpConfigScope::User).unwrap();
        assert!(loaded.is_empty());
    }
}
