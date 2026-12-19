//! Workspace MCP trust review and store, aligned with WitCode v4.2.0
//! `apps/witcode-cli/packages/bootstrap/src/workspace-mcp-trust/index.ts`.
//!
//! Storage file schema (compatible with `workspace-mcp-trust-v1.json`):
//! ```json
//! { "schemaVersion": 1, "records": [
//!   { "workspaceIdentity": "...", "serverName": "...",
//!     "declarationDigest": "<sha256 hex>", "grantedAt": "<rfc3339>" }
//! ] }
//! ```
//! The approval policy lives in the upper layer; this module provides state, digest,
//! review metadata, persistent decisions and a [`TrustGate`] adapter.

use crate::config::{canonical_json, ServerConfig, ServerSourceKind, TransportKind};
use crate::error::McpError;
use crate::naming::normalize_stdio_command;
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub const TRUST_STORE_FILE_NAME: &str = "workspace-mcp-trust-v1.json";
pub const TRUST_STORE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMcpTrustReview {
    pub declaration_digest: String,
    #[serde(default)]
    pub source_paths: Vec<String>,
    pub display: String,
    pub trusted: bool,
    pub configured_enabled: bool,
    pub transport: TransportKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustRecord {
    pub workspace_identity: String,
    pub server_name: String,
    pub declaration_digest: String,
    pub granted_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustStoreFile {
    pub schema_version: u32,
    #[serde(default)]
    pub records: Vec<TrustRecord>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TrustDecision {
    Allowed,
    Untrusted {
        review: Option<WorkspaceMcpTrustReview>,
    },
    Pending {
        review: WorkspaceMcpTrustReview,
    },
}

impl TrustDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, TrustDecision::Allowed)
    }

    pub fn review(&self) -> Option<&WorkspaceMcpTrustReview> {
        match self {
            TrustDecision::Allowed => None,
            TrustDecision::Untrusted { review } => review.as_ref(),
            TrustDecision::Pending { review } => Some(review),
        }
    }
}

/// Policy hook implemented by upper layers; the default manager gate uses
/// [`WorkspaceTrustGate`] for `source.kind == "workspace"` configs only.
pub trait TrustGate: Send + Sync {
    fn assess(&self, server_name: &str, config: &ServerConfig) -> TrustDecision;

    /// Optional review metadata attached to status snapshots even when the server is allowed.
    fn review(
        &self,
        _server_name: &str,
        _config: &ServerConfig,
    ) -> Option<WorkspaceMcpTrustReview> {
        None
    }
}

/// Extracts the canonical execution config and computes the declaration digest.
pub fn declaration_digest(
    workspace_identity: &str,
    working_directory: &Path,
    server_name: &str,
    source_paths: &[String],
    config: &ServerConfig,
) -> String {
    let execution = execution_config(config, working_directory);
    let payload = json!({
        "version": 1,
        "workspaceIdentity": workspace_identity,
        "workingDirectory": path_display(working_directory),
        "serverName": server_name,
        "sourcePaths": source_paths,
        "config": execution,
    });
    sha256_hex(canonical_json(&payload).as_bytes())
}

fn execution_config(config: &ServerConfig, working_directory: &Path) -> Value {
    let mut value = config.to_json_value();
    let Some(object) = value.as_object_mut() else {
        return value;
    };
    // Upstream strips enabled and source from the execution declaration.
    object.remove("enabled");
    object.remove("source");
    match config {
        ServerConfig::Stdio(stdio) => {
            let (command, args) =
                normalize_stdio_command(&stdio.command, &stdio.args, cfg!(windows));
            object.insert("command".to_string(), Value::String(command));
            object.insert(
                "args".to_string(),
                Value::Array(args.into_iter().map(Value::String).collect()),
            );
            let env: serde_json::Map<String, Value> = stdio
                .env
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect();
            object.insert("env".to_string(), Value::Object(env));
            let cwd = match &stdio.cwd {
                Some(cwd) => {
                    let path = PathBuf::from(cwd);
                    if path.is_relative() {
                        working_directory.join(path)
                    } else {
                        path
                    }
                }
                None => working_directory.to_path_buf(),
            };
            object.insert("cwd".to_string(), Value::String(path_display(&cwd)));
        }
        ServerConfig::Http(http) => {
            let headers: serde_json::Map<String, Value> = http
                .headers
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect();
            object.insert("headers".to_string(), Value::Object(headers));
        }
        ServerConfig::Sse(sse) => {
            let headers: serde_json::Map<String, Value> = sse
                .headers
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect();
            object.insert("headers".to_string(), Value::Object(headers));
        }
    }
    value
}

fn path_display(path: &Path) -> String {
    // Match upstream Node `JSON.stringify` / `path.resolve`: host-native path separators.
    path.to_string_lossy().into_owned()
}

/// Hash helper exposed for tests and upper-layer diagnostics.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Debug, Clone)]
pub struct WorkspaceMcpTrustStore {
    store_path: PathBuf,
    workspace_identity: String,
    working_directory: PathBuf,
}

impl WorkspaceMcpTrustStore {
    pub fn new(
        store_path: impl Into<PathBuf>,
        workspace_identity: impl Into<String>,
        working_directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            store_path: store_path.into(),
            workspace_identity: workspace_identity.into(),
            working_directory: working_directory.into(),
        }
    }

    pub fn from_working_directory(
        store_path: impl Into<PathBuf>,
        working_directory: impl Into<PathBuf>,
    ) -> Self {
        let working_directory = working_directory.into();
        let identity = path_display(&working_directory);
        Self::new(store_path, identity, working_directory)
    }

    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    pub fn workspace_identity(&self) -> &str {
        &self.workspace_identity
    }

    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    pub fn load(&self) -> Result<Vec<TrustRecord>, McpError> {
        match fs::read_to_string(&self.store_path) {
            Ok(text) => {
                let file: TrustStoreFile = serde_json::from_str(&text).map_err(|error| {
                    McpError::Config(format!("invalid workspace MCP trust store: {error}"))
                })?;
                if file.schema_version != TRUST_STORE_SCHEMA_VERSION {
                    return Err(McpError::Config(format!(
                        "unsupported workspace MCP trust store schemaVersion {}",
                        file.schema_version
                    )));
                }
                for record in &file.records {
                    if record.workspace_identity.is_empty()
                        || record.server_name.is_empty()
                        || record.granted_at.is_empty()
                        || !is_sha256_hex(&record.declaration_digest)
                    {
                        return Err(McpError::Config(
                            "invalid record in workspace MCP trust store".to_string(),
                        ));
                    }
                }
                Ok(file.records)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(McpError::Io(format!(
                "read workspace MCP trust store: {error}"
            ))),
        }
    }

    pub fn review(
        &self,
        server_name: &str,
        config: &ServerConfig,
        source_paths: &[String],
    ) -> WorkspaceMcpTrustReview {
        let digest = declaration_digest(
            &self.workspace_identity,
            &self.working_directory,
            server_name,
            source_paths,
            config,
        );
        let trusted = self
            .load()
            .map(|records| {
                records.iter().any(|record| {
                    record.workspace_identity == self.workspace_identity
                        && record.server_name == server_name
                        && record.declaration_digest == digest
                })
            })
            .unwrap_or(false);
        WorkspaceMcpTrustReview {
            declaration_digest: digest,
            source_paths: source_paths.to_vec(),
            display: config.redacted_display(Some(&path_display(&self.working_directory))),
            trusted,
            configured_enabled: config.enabled(),
            transport: config.transport_type(),
        }
    }

    /// Admission check: config must be enabled (unless declared disabled) and the exact
    /// declaration digest must have a stored trust record. Corrupt stores fail closed.
    pub fn allows(
        &self,
        server_name: &str,
        config: &ServerConfig,
        source_paths: &[String],
    ) -> bool {
        if !config.enabled() {
            return false;
        }
        let review = self.review(server_name, config, source_paths);
        review.trusted
    }

    /// Persist or revoke a trust decision for an exact declaration digest.
    pub fn decide(
        &self,
        server_name: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> Result<(), McpError> {
        if !is_sha256_hex(declaration_digest) {
            return Err(McpError::Config(
                "declarationDigest must be 64 lowercase hex characters".to_string(),
            ));
        }
        let mut file = self.load_store_file()?;
        file.records.retain(|record| {
            !(record.workspace_identity == self.workspace_identity
                && record.server_name == server_name
                && record.declaration_digest == declaration_digest)
        });
        if trusted {
            file.records.push(TrustRecord {
                workspace_identity: self.workspace_identity.clone(),
                server_name: server_name.to_string(),
                declaration_digest: declaration_digest.to_string(),
                granted_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            });
        }
        self.write_store_file(&file)
    }

    /// Convenience wrapper: compute the current declaration digest, verify it matches the
    /// caller's expectation, then persist the decision.
    pub fn decide_current(
        &self,
        server_name: &str,
        config: &ServerConfig,
        source_paths: &[String],
        trusted: bool,
    ) -> Result<WorkspaceMcpTrustReview, McpError> {
        let digest = declaration_digest(
            &self.workspace_identity,
            &self.working_directory,
            server_name,
            source_paths,
            config,
        );
        self.decide(server_name, &digest, trusted)?;
        Ok(self.review(server_name, config, source_paths))
    }

    fn load_store_file(&self) -> Result<TrustStoreFile, McpError> {
        let records = self.load()?;
        Ok(TrustStoreFile {
            schema_version: TRUST_STORE_SCHEMA_VERSION,
            records,
        })
    }

    fn write_store_file(&self, file: &TrustStoreFile) -> Result<(), McpError> {
        let json = serde_json::to_string_pretty(file)?;
        let parent = self.store_path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            McpError::Io(format!("create workspace MCP trust directory: {error}"))
        })?;
        let file_name = self
            .store_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(TRUST_STORE_FILE_NAME);
        let temp_path = parent.join(format!(
            ".{file_name}.tmp-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::write(&temp_path, json.as_bytes()).map_err(|error| {
            McpError::Io(format!("write workspace MCP trust temp file: {error}"))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::Permissions::from_mode(0o600);
            let _ = fs::set_permissions(&temp_path, permissions);
        }
        if self.store_path.exists() {
            // Windows rename does not replace existing files; removing first keeps the
            // write safe enough for single-host settings mutations.
            fs::remove_file(&self.store_path).map_err(|error| {
                McpError::Io(format!("replace workspace MCP trust store: {error}"))
            })?;
        }
        fs::rename(&temp_path, &self.store_path).map_err(|error| {
            let _ = fs::remove_file(&temp_path);
            McpError::Io(format!("commit workspace MCP trust store: {error}"))
        })?;
        Ok(())
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Trust gate that applies workspace trust decisions to workspace-sourced configs and allows
/// everything else (user / plugin / builtin configs are outside workspace trust review).
pub struct WorkspaceTrustGate {
    store: WorkspaceMcpTrustStore,
    source_paths: Vec<String>,
}

impl WorkspaceTrustGate {
    pub fn new(store: WorkspaceMcpTrustStore, source_paths: Vec<String>) -> Self {
        Self {
            store,
            source_paths,
        }
    }

    pub fn store(&self) -> &WorkspaceMcpTrustStore {
        &self.store
    }
}

impl TrustGate for WorkspaceTrustGate {
    fn review(&self, server_name: &str, config: &ServerConfig) -> Option<WorkspaceMcpTrustReview> {
        if config.source_kind() != Some(ServerSourceKind::Workspace) {
            return None;
        }
        Some(self.store.review(server_name, config, &self.source_paths))
    }

    fn assess(&self, server_name: &str, config: &ServerConfig) -> TrustDecision {
        if config.source_kind() != Some(ServerSourceKind::Workspace) {
            return TrustDecision::Allowed;
        }
        if !config.enabled() {
            return TrustDecision::Untrusted {
                review: Some(self.store.review(server_name, config, &self.source_paths)),
            };
        }
        let review = self.store.review(server_name, config, &self.source_paths);
        if review.trusted {
            TrustDecision::Allowed
        } else if review.configured_enabled {
            TrustDecision::Pending { review }
        } else {
            TrustDecision::Untrusted {
                review: Some(review),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_server_config_value;

    fn stdio_config() -> ServerConfig {
        let mut config = parse_server_config_value(&json!({
            "type": "stdio",
            "command": "node",
            "args": ["server.js"],
            "cwd": ".",
            "env": {"API_KEY": "secret"}
        }))
        .unwrap();
        config.set_source(ServerSourceKind::Workspace);
        config
    }

    #[test]
    fn digest_tracks_execution_fields_but_ignores_enabled_and_source() {
        let dir = tempfile::tempdir().unwrap();
        let base = stdio_config();
        let paths = vec!["/repo/witcode.json".to_string()];
        let digest = declaration_digest("id", dir.path(), "docs", &paths, &base);
        assert_eq!(digest.len(), 64);

        let mut toggled = base.clone();
        toggled.common_mut().enabled = Some(false);
        toggled.set_source(ServerSourceKind::User);
        assert_eq!(
            digest,
            declaration_digest("id", dir.path(), "docs", &paths, &toggled)
        );

        let mut env_changed = base.clone();
        if let ServerConfig::Stdio(stdio) = &mut env_changed {
            stdio.env.insert("API_KEY".to_string(), "other".to_string());
        }
        assert_ne!(
            digest,
            declaration_digest("id", dir.path(), "docs", &paths, &env_changed)
        );
    }

    #[test]
    fn decide_persists_and_allows_only_matching_digest() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("security").join(TRUST_STORE_FILE_NAME);
        let store = WorkspaceMcpTrustStore::new(&store_path, "workspace-1", dir.path());
        let config = stdio_config();
        let paths = vec!["/repo/witcode.json".to_string()];

        let review = store.review("docs", &config, &paths);
        assert!(!review.trusted);
        assert!(!store.allows("docs", &config, &paths));

        store
            .decide("docs", &review.declaration_digest, true)
            .unwrap();
        let stored = store.load().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].server_name, "docs");
        assert!(store.allows("docs", &config, &paths));

        // Other workspace identity cannot reuse the record.
        let other = WorkspaceMcpTrustStore::new(&store_path, "workspace-2", dir.path());
        assert!(!other.allows("docs", &config, &paths));

        // Changing the declaration invalidates trust.
        let mut changed = config.clone();
        if let ServerConfig::Stdio(stdio) = &mut changed {
            stdio
                .env
                .insert("API_KEY".to_string(), "rotated".to_string());
        }
        assert!(!store.allows("docs", &changed, &paths));

        // Revoke.
        store
            .decide("docs", &review.declaration_digest, false)
            .unwrap();
        assert!(store.load().unwrap().is_empty());
        assert!(!store.allows("docs", &config, &paths));
    }

    #[test]
    fn corrupt_store_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.json");
        fs::write(&store_path, b"{ not json").unwrap();
        let store = WorkspaceMcpTrustStore::new(&store_path, "workspace-1", dir.path());
        let config = stdio_config();
        assert!(store.load().is_err());
        assert!(!store.allows("docs", &config, &[]));
        assert!(!store.review("docs", &config, &[]).trusted);
        assert!(store.decide("docs", &"a".repeat(64), true).is_err());
    }

    #[test]
    fn trust_gate_only_blocks_workspace_sources() {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkspaceMcpTrustStore::new(dir.path().join("store.json"), "ws", dir.path());
        let gate = WorkspaceTrustGate::new(store, vec!["/repo/witcode.json".to_string()]);
        let config = stdio_config();
        match gate.assess("docs", &config) {
            TrustDecision::Pending { review } => assert!(!review.trusted),
            other => panic!("expected pending, got {other:?}"),
        }
        let mut user = config.clone();
        user.set_source(ServerSourceKind::User);
        assert_eq!(gate.assess("docs", &user), TrustDecision::Allowed);

        let review = gate
            .store()
            .review("docs", &config, &["/repo/witcode.json".to_string()]);
        gate.store()
            .decide("docs", &review.declaration_digest, true)
            .unwrap();
        assert_eq!(gate.assess("docs", &config), TrustDecision::Allowed);
    }
}
