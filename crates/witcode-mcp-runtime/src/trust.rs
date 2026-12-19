//! Workspace MCP trust policy built on `witcode-mcp::trust`.
//!
//! Upstream semantics preserved:
//! - workspace-scoped declarations require an explicit trust record matching the exact
//!   declaration digest (workspace identity + working directory + server name + source paths +
//!   canonical execution config);
//! - `trusted` is only ever true when the persistent store can be read and contains a matching
//!   record — corrupt stores fail closed;
//! - user / plugin / builtin sources are outside workspace trust review.
//!
//! The policy tracks per-server declaration source paths dynamically so servers registered
//! after runtime construction share the same trust store and rules as file-loaded servers.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use witcode_mcp::config::ServerSourceKind;
use witcode_mcp::trust::{
    TrustDecision, TrustGate, WorkspaceMcpTrustReview, WorkspaceMcpTrustStore,
    TRUST_STORE_FILE_NAME,
};
use witcode_mcp::ServerConfig;
use witcode_storage::paths::WitcodePaths;

use crate::error::McpRuntimeError;

const TRUST_STORE_DIR: &str = "security";

/// Default trust store path: `{storageRoot}/security/workspace-mcp-trust-v1.json`.
///
/// `storageRoot` mirrors upstream `resolveWorkspaceHookTrustStorePath`: the user config's
/// `storage.dir` when configured (absolute, or relative to the user home, with a leading
/// `~/` expanded), otherwise `{dataRoot}` (normally `~/.witcode`).
pub fn default_trust_store_path(paths: &WitcodePaths) -> PathBuf {
    let home = paths.agent_user_instructions_home_dir();
    let configured = read_storage_dir(&paths.cli_config_file());
    let storage_root = match configured {
        Some(dir) => {
            let expanded =
                if let Some(rest) = dir.strip_prefix("~/").or_else(|| dir.strip_prefix("~\\")) {
                    home.join(rest)
                } else {
                    let candidate = PathBuf::from(&dir);
                    if candidate.is_absolute() {
                        candidate
                    } else {
                        home.join(candidate)
                    }
                };
            expanded
        }
        None => paths.data_root_dir(),
    };
    storage_root
        .join(TRUST_STORE_DIR)
        .join(TRUST_STORE_FILE_NAME)
}

fn read_storage_dir(user_config_path: &Path) -> Option<String> {
    let text = fs::read_to_string(user_config_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let configured = value
        .get("storage")
        .and_then(|storage| storage.get("dir"))
        .and_then(serde_json::Value::as_str)?
        .trim();
    if configured.is_empty() {
        None
    } else {
        Some(configured.to_string())
    }
}

#[derive(Debug, Clone, Default)]
struct TrustSourcePaths {
    by_server: BTreeMap<String, Vec<String>>,
    default_paths: Vec<String>,
}

#[derive(Debug)]
struct TrustPolicyInner {
    store_path: PathBuf,
    workspace_identity: String,
    working_directory: PathBuf,
    source_paths: Mutex<TrustSourcePaths>,
}

/// Shared workspace MCP trust policy. Clones share state so the trust gate held by the
/// underlying manager and the runtime's trust-mutation API stay in sync.
#[derive(Debug, Clone)]
pub struct WorkspaceMcpTrustPolicy {
    inner: Arc<TrustPolicyInner>,
}

impl WorkspaceMcpTrustPolicy {
    pub fn new(
        store_path: impl Into<PathBuf>,
        workspace_identity: impl Into<String>,
        working_directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            inner: Arc::new(TrustPolicyInner {
                store_path: store_path.into(),
                workspace_identity: workspace_identity.into(),
                working_directory: working_directory.into(),
                source_paths: Mutex::new(TrustSourcePaths::default()),
            }),
        }
    }

    /// Policy using defaults derived from [`WitcodePaths`] and the workspace directory.
    pub fn from_witcode_paths(
        paths: &WitcodePaths,
        workspace_dir: impl Into<PathBuf>,
        workspace_identity: Option<String>,
    ) -> Self {
        let working_directory = workspace_dir.into();
        let identity = workspace_identity
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| working_directory.to_string_lossy().into_owned());
        Self::new(default_trust_store_path(paths), identity, working_directory)
    }

    pub fn store_path(&self) -> &Path {
        &self.inner.store_path
    }

    pub fn workspace_identity(&self) -> &str {
        &self.inner.workspace_identity
    }

    pub fn working_directory(&self) -> &Path {
        &self.inner.working_directory
    }

    pub fn store(&self) -> WorkspaceMcpTrustStore {
        WorkspaceMcpTrustStore::new(
            &self.inner.store_path,
            &self.inner.workspace_identity,
            &self.inner.working_directory,
        )
    }

    /// Record declaration source paths for one server and add them to the default path set.
    pub fn set_server_source_paths(
        &self,
        server_name: impl Into<String>,
        source_paths: Vec<String>,
    ) {
        let mut state = self
            .inner
            .source_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in &source_paths {
            if !state.default_paths.contains(path) {
                state.default_paths.push(path.clone());
            }
        }
        state.by_server.insert(server_name.into(), source_paths);
    }

    /// Remove per-server declaration paths (used when a server is replaced/removed).
    pub fn remove_server_source_paths(&self, server_name: &str) {
        let mut state = self
            .inner
            .source_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.by_server.remove(server_name);
    }

    pub fn set_default_source_paths(&self, source_paths: Vec<String>) {
        let mut state = self
            .inner
            .source_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.default_paths = source_paths;
    }

    /// Source paths used in the declaration digest for `server_name`.
    pub fn source_paths_for(&self, server_name: &str) -> Vec<String> {
        let state = self
            .inner
            .source_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .by_server
            .get(server_name)
            .cloned()
            .unwrap_or_else(|| state.default_paths.clone())
    }

    /// Review the current trust state for a server declaration. Corrupt stores fail closed.
    pub fn review(&self, server_name: &str, config: &ServerConfig) -> WorkspaceMcpTrustReview {
        let store = self.store();
        let source_paths = self.source_paths_for(server_name);
        store.review(server_name, config, &source_paths)
    }

    /// Persist or revoke a trust decision for an exact declaration digest.
    pub fn decide(
        &self,
        server_name: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> Result<(), McpRuntimeError> {
        self.store()
            .decide(server_name, declaration_digest, trusted)
            .map_err(McpRuntimeError::from)
    }

    /// Build a [`TrustGate`] backed by this policy.
    pub fn gate(&self) -> RuntimeTrustGate {
        RuntimeTrustGate {
            policy: self.clone(),
        }
    }
}

/// [`TrustGate`] adapter enforcing workspace-scope trust while leaving user/plugin/builtin
/// servers allowed (they are outside workspace trust review, matching upstream).
#[derive(Debug, Clone)]
pub struct RuntimeTrustGate {
    policy: WorkspaceMcpTrustPolicy,
}

impl RuntimeTrustGate {
    pub fn new(policy: WorkspaceMcpTrustPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &WorkspaceMcpTrustPolicy {
        &self.policy
    }
}

impl TrustGate for RuntimeTrustGate {
    fn review(&self, server_name: &str, config: &ServerConfig) -> Option<WorkspaceMcpTrustReview> {
        if config.source_kind() != Some(ServerSourceKind::Workspace) {
            return None;
        }
        Some(self.policy.review(server_name, config))
    }

    fn assess(&self, server_name: &str, config: &ServerConfig) -> TrustDecision {
        if config.source_kind() != Some(ServerSourceKind::Workspace) {
            return TrustDecision::Allowed;
        }
        let review = self.policy.review(server_name, config);
        if !config.enabled() {
            return TrustDecision::Untrusted {
                review: Some(review),
            };
        }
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
    use serde_json::json;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witcode-mcp-runtime-trust-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn workspace_servers_fail_closed_until_exact_digest_recorded() {
        let dir = temp_dir("workspace");
        let store_path = dir.join("workspace-mcp-trust-v1.json");
        let policy = WorkspaceMcpTrustPolicy::new(&store_path, "ws-id", &dir);
        policy.set_server_source_paths("docs", vec!["/repo/.witcode/config.json".to_string()]);
        let mut config =
            witcode_mcp::parse_server_config_value(&json!({"type": "stdio", "command": "node"}))
                .unwrap();
        config.set_source(ServerSourceKind::Workspace);
        let gate = policy.gate();
        assert!(matches!(
            gate.assess("docs", &config),
            TrustDecision::Pending { .. }
        ));
        let review = policy.review("docs", &config);
        assert!(!review.trusted);
        policy
            .decide("docs", &review.declaration_digest, true)
            .unwrap();
        assert!(matches!(
            gate.assess("docs", &config),
            TrustDecision::Allowed
        ));
        // A changed declaration invalidates the stored record.
        let mut changed = config.clone();
        if let ServerConfig::Stdio(stdio) = &mut changed {
            stdio.env.insert("X".to_string(), "1".to_string());
        }
        assert!(!policy.review("docs", &changed).trusted);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_store_fails_closed_and_user_sources_are_allowed() {
        let dir = temp_dir("corrupt");
        let store_path = dir.join("workspace-mcp-trust-v1.json");
        fs::write(&store_path, b"{ not json").unwrap();
        let policy = WorkspaceMcpTrustPolicy::new(&store_path, "ws-id", &dir);
        let gate = policy.gate();
        let mut workspace =
            witcode_mcp::parse_server_config_value(&json!({"type": "stdio", "command": "node"}))
                .unwrap();
        workspace.set_source(ServerSourceKind::Workspace);
        assert!(!policy.review("docs", &workspace).trusted);
        assert!(!gate.assess("docs", &workspace).is_allowed());
        let mut user = workspace.clone();
        user.set_source(ServerSourceKind::User);
        assert!(gate.assess("docs", &user).is_allowed());
        let _ = fs::remove_dir_all(&dir);
    }
}
