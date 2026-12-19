//! `hooks` service (`IHooksService`), native port of upstream
//! `packages/services/src/hooks/*` and `packages/shared/src/workspace-hook-*`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{plain_error, AssetResult};
use crate::util::{
    args_from_value, normalize_lexical, path_exists, path_to_string, read_json_object_lossy,
    resolve_path, sha256_hex, to_wire, update_json_object_file_with, write_json_atomic,
};

pub const WORKSPACE_HOOK_EVENT_NAMES: [&str; 7] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
];
pub const DEFAULT_WORKSPACE_HOOK_TIMEOUT_MS: f64 = 60_000.0;
pub const DEFAULT_WORKSPACE_HOOK_MAX_OUTPUT_BYTES: f64 = 32_768.0;
pub const WORKSPACE_HOOK_TRUST_STORE_SCHEMA_VERSION: u32 = 1;
pub const WORKSPACE_HOOK_DIGEST_SCHEMA_VERSION: u32 = 1;

// ── Wire types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HookLocation {
    pub source: String,
    pub scope: String,
    pub directory_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HookConfiguredState {
    pub source_root_enabled: bool,
    pub declaration_enabled: bool,
    pub runtime_hooks_enabled: bool,
    pub configured_enabled: bool,
    pub source_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookDiscoveryState {
    pub source_root_enabled: bool,
    pub declaration_enabled: bool,
    pub runtime_hooks_enabled: bool,
    pub configured_enabled: bool,
    pub source_path: String,
    pub review_item_id: String,
    pub workspace_identity: String,
    pub bundle_digest: String,
    pub hook_declaration_digest: String,
    pub source_file_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_unavailable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_unbound: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ShellValue {
    Bool(bool),
    String(String),
}

impl ShellValue {
    fn is_truthy(&self) -> bool {
        match self {
            Self::Bool(flag) => *flag,
            Self::String(text) => !text.is_empty(),
        }
    }
}

fn serialize_opt_js_number<S>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        None => serializer.serialize_none(),
        Some(number) => serializer.serialize_some(&js_number(*number)),
    }
}

fn deserialize_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Json>::deserialize(deserializer)?;
    Ok(value.and_then(|value| value.as_f64()))
}

/// Builds a `serde_json::Value` number using JS `JSON.stringify` semantics
/// (integral floats serialize without a fractional part).
pub fn js_number(value: f64) -> Json {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        if value >= 0.0 {
            Json::Number((value as u64).into())
        } else {
            Json::Number((value as i64).into())
        }
    } else {
        serde_json::Number::from_f64(value)
            .map(Json::Number)
            .unwrap_or(Json::Null)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hook {
    #[serde(default)]
    pub id: String,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(rename = "type")]
    pub hook_type: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, rename = "async", skip_serializing_if = "Option::is_none")]
    pub is_async: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<ShellValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_js_number",
        deserialize_with = "deserialize_opt_f64"
    )]
    pub timeout: Option<f64>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_state: Option<HookConfiguredState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_hook: Option<WorkspaceHookDiscoveryState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<Map<String, Json>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<HookLocation>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookSourceFileSnapshot {
    pub canonical_path: String,
    pub base_dir: String,
    pub discovery_order: usize,
    pub config_file_kind: String,
    pub explicit_project_config: bool,
    pub editable: bool,
    #[serde(rename = "hooksRoot")]
    pub hooks_root: WorkspaceHooksRootSnapshot,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHooksRootSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_js_number"
    )]
    pub timeout_ms: Option<f64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_js_number"
    )]
    pub max_output_bytes: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookScriptEntry {
    pub path: String,
    pub state: WorkspaceHookScriptStateWire,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookScriptStateWire {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalWorkspaceHookEntryData {
    pub review_item_id: String,
    pub event: String,
    pub matcher_index: usize,
    pub hook_index: usize,
    pub source_file_index: usize,
    pub source_relative_path: String,
    pub matcher: Option<String>,
    #[serde(rename = "type")]
    pub hook_type: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(rename = "async", skip_serializing_if = "Option::is_none")]
    pub is_async: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<ShellValue>,
    pub resolved_timeout_ms: f64,
    pub resolved_max_output_bytes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_entry: Option<WorkspaceHookScriptEntry>,
    pub source_root_enabled: bool,
    pub declaration_enabled: bool,
    pub runtime_hooks_enabled: bool,
    pub configured_enabled: bool,
    pub editable: bool,
    pub declaration_digest_algorithm: String,
    pub hook_declaration_digest: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookBundleSnapshotData {
    pub schema_version: u32,
    pub workspace_identity: String,
    pub discovered_at: String,
    pub source_files: Vec<WorkspaceHookSourceFileSnapshot>,
    pub hooks: Vec<CanonicalWorkspaceHookEntryData>,
    pub digest_algorithm: String,
    pub bundle_digest: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HooksLoadResult {
    pub hooks: Vec<Hook>,
    pub hooks_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_hook_snapshot: Option<WorkspaceHookBundleSnapshotData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_store_corrupt: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookTrustGrantResult {
    pub accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

// ── Config models ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct ValidatedMatcher {
    matcher: Option<String>,
    hooks: Vec<Map<String, Json>>,
}

#[derive(Debug, Clone, Default)]
struct ValidatedHooksConfig {
    enabled: Option<bool>,
    timeout_ms: Option<f64>,
    max_output_bytes: Option<f64>,
    events: Vec<(String, Vec<ValidatedMatcher>)>,
}

impl ValidatedHooksConfig {
    fn event_matchers(&self, event: &str) -> Option<&Vec<ValidatedMatcher>> {
        self.events
            .iter()
            .find(|(name, _)| name == event)
            .map(|(_, matchers)| matchers)
    }
}

#[derive(Debug, Clone)]
struct HookSourceInput {
    canonical_path: PathBuf,
    base_dir: PathBuf,
    discovery_order: usize,
    config_file_kind: String,
    explicit_project_config: bool,
    editable: bool,
    hooks: ValidatedHooksConfig,
}

#[derive(Debug, Clone)]
struct WorkspaceHookRuntimeRoot {
    enabled: bool,
    timeout_ms: f64,
    max_output_bytes: f64,
}

#[derive(Debug, Clone)]
enum HookScriptState {
    File { sha256: String },
    Missing,
    Unverifiable,
}

impl HookScriptState {
    fn kind(&self) -> &'static str {
        match self {
            Self::File { .. } => "file",
            Self::Missing => "missing",
            Self::Unverifiable => "unverifiable",
        }
    }

    fn to_wire(&self) -> WorkspaceHookScriptStateWire {
        WorkspaceHookScriptStateWire {
            kind: self.kind().to_owned(),
            sha256: match self {
                Self::File { sha256 } => Some(sha256.clone()),
                _ => None,
            },
        }
    }
}

// ── Service ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct HooksServiceOptions {
    pub paths: WitcodePaths,
}

impl HooksServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self { paths }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }
}

pub struct HooksService {
    paths: WitcodePaths,
}

impl HooksService {
    pub fn new(options: HooksServiceOptions) -> Self {
        Self {
            paths: options.paths,
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(HooksServiceOptions::with_base_dir(base_dir))
    }

    fn home_dir(&self) -> PathBuf {
        self.paths.agent_user_instructions_home_dir()
    }

    fn data_base_dir(&self) -> PathBuf {
        std::env::var("WITCODE_DATA_BASE_DIR")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home_dir())
    }

    fn witcode_config_path(&self, workspace_path: Option<&Path>) -> PathBuf {
        match workspace_path {
            Some(workspace) => workspace.join(".witcode").join("config.json"),
            None => self
                .home_dir()
                .join(DATA_ROOT_DIR_NAME)
                .join("cli")
                .join("config.json"),
        }
    }

    // ── RPC dispatch ────────────────────────────────────────────────────────

    pub async fn dispatch(
        &self,
        command: &str,
        arg: &witcode_rpc::Value,
    ) -> Result<witcode_rpc::Value, Error> {
        let args = args_from_value(arg);
        match command {
            "loadHooks" => {
                let params = parse_load_params(&args)?;
                to_wire(&self.load_hooks(params)?)
            }
            "saveHooks" => {
                let params = parse_save_params(&args)?;
                self.save_hooks(params)?;
                Ok(crate::util::void_result())
            }
            "grantWorkspaceHookTrust" => {
                let params = parse_grant_params(&args)?;
                to_wire(&self.grant_workspace_hook_trust(params)?)
            }
            other => Err(crate::util::method_not_found(other)),
        }
    }

    // ── loadHooks ───────────────────────────────────────────────────────────

    pub fn load_hooks(&self, params: LoadHooksParams) -> AssetResult<HooksLoadResult> {
        let workspace_path = resolve_path(&params.workspace_path);
        let workspace_path_text = path_to_string(&workspace_path);
        if params.scope.as_deref() == Some("user") {
            let user_source = read_user_witcode_source(&self.home_dir());
            let runtime_root = resolve_runtime_root(&[user_source.as_ref().map(|s| &s.hooks)]);
            let mut hooks = Vec::new();
            hooks.extend(from_user_witcode_source(
                user_source.as_ref(),
                &runtime_root,
                &workspace_path_text,
                legacy_location(&self.home_dir(), "witcode", None),
            ));
            hooks.extend(self.load_legacy_hooks("agents", None));
            hooks.extend(self.load_legacy_hooks("claude", None));
            let hooks_enabled = hooks.iter().any(|hook| hook.enabled);
            return Ok(HooksLoadResult {
                hooks,
                hooks_enabled,
                workspace_hook_snapshot: None,
                trust_store_corrupt: None,
            });
        }

        let workspace_identity = params
            .workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| workspace_path_text.clone());
        let trust_identity = resolve_workspace_hook_trust_identity(
            &workspace_path_text,
            params.workspace_identity.as_deref(),
            &self.data_base_dir(),
        );
        let (project_sources, _errors) = read_workspace_hook_project_sources(&workspace_path);
        let user_source = read_user_witcode_source(&self.home_dir());
        let mut roots: Vec<Option<&ValidatedHooksConfig>> =
            vec![user_source.as_ref().map(|source| &source.hooks)];
        roots.extend(project_sources.iter().map(|source| Some(&source.hooks)));
        let runtime_root = resolve_runtime_root(&roots);
        let script_states =
            read_workspace_hook_script_states(&workspace_path_text, &project_sources);
        let snapshot = build_workspace_hook_bundle_snapshot(
            &workspace_identity,
            &workspace_path_text,
            &project_sources,
            &runtime_root,
            Some(&script_states),
        );
        let (trusted_digests, corrupt) = self.read_persistent_trust(&trust_identity);

        let mut hooks = Vec::new();
        if let Some(snapshot) = snapshot.as_ref() {
            hooks.extend(from_project_snapshot(
                &project_sources,
                snapshot,
                &workspace_identity,
                &workspace_path_text,
                &trusted_digests,
            ));
        }
        hooks.extend(self.load_legacy_hooks("agents", Some(&workspace_path_text)));
        hooks.extend(self.load_legacy_hooks("claude", Some(&workspace_path_text)));
        hooks.extend(from_user_witcode_source(
            user_source.as_ref(),
            &runtime_root,
            &workspace_path_text,
            legacy_location(&self.home_dir(), "witcode", None),
        ));
        hooks.extend(self.load_legacy_hooks("agents", None));
        hooks.extend(self.load_legacy_hooks("claude", None));
        let hooks_enabled = hooks.iter().any(|hook| hook.enabled);
        Ok(HooksLoadResult {
            hooks,
            hooks_enabled,
            workspace_hook_snapshot: snapshot,
            trust_store_corrupt: corrupt.then_some(true),
        })
    }

    fn load_legacy_hooks(&self, source: &str, workspace_path: Option<&str>) -> Vec<Hook> {
        let config_path = legacy_config_path(&self.home_dir(), source, workspace_path);
        let legacy_config = read_json_object_lossy(&config_path);
        let location = legacy_location(&self.home_dir(), source, workspace_path);
        from_legacy_hooks_config(legacy_config.as_ref(), location)
    }

    // ── saveHooks ───────────────────────────────────────────────────────────

    pub fn save_hooks(&self, params: SaveHooksParams) -> AssetResult<()> {
        let workspace_path = resolve_path(&params.workspace_path);
        let current_project_config_path =
            normalize_lexical(&workspace_path.join(".witcode").join("config.json"));
        let user_hooks: Vec<&Hook> = params
            .hooks
            .iter()
            .filter(|hook| {
                hook.editable != Some(false)
                    && hook.location.as_ref().is_none_or(|location| {
                        location.source == "witcode" && location.scope == "user"
                    })
            })
            .collect();
        let project_hooks: Vec<&Hook> = params
            .hooks
            .iter()
            .filter(|hook| {
                hook.editable != Some(false)
                    && hook.location.as_ref().is_some_and(|location| {
                        location.source == "witcode" && location.scope == "project"
                    })
                    && hook.configured_state.as_ref().is_none_or(|state| {
                        normalize_lexical(Path::new(&state.source_path))
                            == current_project_config_path
                    })
            })
            .collect();
        self.write_witcode_hooks_config(None, &user_hooks)?;
        if params.scope.as_deref() != Some("user") {
            self.write_witcode_hooks_config(Some(&workspace_path), &project_hooks)?;
        }
        Ok(())
    }

    fn write_witcode_hooks_config(
        &self,
        workspace_path: Option<&Path>,
        hooks: &[&Hook],
    ) -> AssetResult<()> {
        let config_path = self.witcode_config_path(workspace_path);
        let event_entries = to_witcode_hooks_events(hooks);
        update_json_object_file_with(&config_path, move |mut config| {
            let existing_hooks = match config.get("hooks") {
                Some(Json::Object(map)) => map.clone(),
                _ => Map::new(),
            };
            let existing_enabled = existing_hooks.get("enabled").and_then(Json::as_bool);
            let enabled = resolve_next_root_enabled(existing_enabled, hooks);
            let mut next_hooks = existing_hooks;
            if let Some(enabled) = enabled {
                next_hooks.insert("enabled".to_owned(), Json::Bool(enabled));
            }
            let events_json: Map<String, Json> = event_entries
                .into_iter()
                .map(|(event, matchers)| {
                    let matchers_json: Vec<Json> = matchers
                        .into_iter()
                        .map(|matcher| {
                            let mut entry = Map::new();
                            if let Some(matcher_value) = matcher.matcher {
                                entry.insert("matcher".to_owned(), Json::String(matcher_value));
                            }
                            entry.insert(
                                "hooks".to_owned(),
                                Json::Array(matcher.hooks.into_iter().map(Json::Object).collect()),
                            );
                            Json::Object(entry)
                        })
                        .collect();
                    (event, Json::Array(matchers_json))
                })
                .collect();
            next_hooks.insert("events".to_owned(), Json::Object(events_json));
            config.insert("hooks".to_owned(), Json::Object(next_hooks));
            config
        })
    }

    // ── grantWorkspaceHookTrust ─────────────────────────────────────────────

    pub fn grant_workspace_hook_trust(
        &self,
        params: GrantTrustParams,
    ) -> AssetResult<WorkspaceHookTrustGrantResult> {
        let workspace_path = resolve_path(&params.workspace_path);
        let workspace_path_text = path_to_string(&workspace_path);
        let workspace_identity = params
            .workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| workspace_path_text.clone());
        let trust_identity = resolve_workspace_hook_trust_identity(
            &workspace_path_text,
            params.workspace_identity.as_deref(),
            &self.data_base_dir(),
        );
        let (_, corrupt) = self.read_persistent_trust(&trust_identity);
        if corrupt {
            return Ok(WorkspaceHookTrustGrantResult {
                accepted: false,
                reason_code: Some("workspace_hooks_trust_store_corrupt".to_owned()),
            });
        }
        let (project_sources, read_errors) = read_workspace_hook_project_sources(&workspace_path);
        if !read_errors.is_empty() && project_sources.is_empty() {
            return Ok(WorkspaceHookTrustGrantResult {
                accepted: false,
                reason_code: Some("workspace_hooks_config_unreadable".to_owned()),
            });
        }
        let user_source = read_user_witcode_source(&self.home_dir());
        let mut roots: Vec<Option<&ValidatedHooksConfig>> =
            vec![user_source.as_ref().map(|s| &s.hooks)];
        roots.extend(project_sources.iter().map(|s| Some(&s.hooks)));
        let runtime_root = resolve_runtime_root(&roots);
        let script_states =
            read_workspace_hook_script_states(&workspace_path_text, &project_sources);
        let Some(snapshot) = build_workspace_hook_bundle_snapshot(
            &workspace_identity,
            &workspace_path_text,
            &project_sources,
            &runtime_root,
            Some(&script_states),
        ) else {
            return Ok(WorkspaceHookTrustGrantResult {
                accepted: false,
                reason_code: Some("workspace_hooks_bundle_changed".to_owned()),
            });
        };
        if snapshot.bundle_digest != params.bundle_digest {
            return Ok(WorkspaceHookTrustGrantResult {
                accepted: false,
                reason_code: Some("workspace_hooks_bundle_changed".to_owned()),
            });
        }
        let Some(entry) = snapshot
            .hooks
            .iter()
            .find(|entry| entry.hook_declaration_digest == params.hook_declaration_digest)
        else {
            return Ok(WorkspaceHookTrustGrantResult {
                accepted: false,
                reason_code: Some("workspace_hooks_snapshot_mismatch".to_owned()),
            });
        };
        if let Some(script_entry) = &entry.script_entry {
            if script_entry.state.kind != "file" {
                return Ok(WorkspaceHookTrustGrantResult {
                    accepted: false,
                    reason_code: Some("workspace_hook_script_unavailable".to_owned()),
                });
            }
        }
        self.write_trust_record(&trust_identity, &snapshot, entry)?;
        Ok(WorkspaceHookTrustGrantResult {
            accepted: true,
            reason_code: None,
        })
    }

    fn trust_store_path(&self) -> PathBuf {
        let config = read_json_object_lossy(&self.witcode_config_path(None)).unwrap_or_default();
        let configured = config
            .get("storage")
            .and_then(Json::as_object)
            .and_then(|storage| storage.get("dir"))
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("");
        let home = self.home_dir();
        let storage_root = if configured.is_empty() {
            home.join(DATA_ROOT_DIR_NAME)
        } else if let Some(rest) = configured.strip_prefix("~/") {
            home.join(rest)
        } else if Path::new(configured).is_absolute() {
            normalize_lexical(Path::new(configured))
        } else {
            home.join(configured)
        };
        storage_root
            .join("security")
            .join("workspace-hook-trust-v1.json")
    }

    fn read_trust_store_records(&self) -> TrustStoreRead {
        let path = self.trust_store_path();
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return TrustStoreRead::Missing
            }
            Err(_) => return TrustStoreRead::Corrupt,
        };
        let parsed: Json = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(_) => return TrustStoreRead::Corrupt,
        };
        match validate_trust_store_json(&parsed) {
            Ok(records) => TrustStoreRead::Ok(records),
            Err(()) => TrustStoreRead::Corrupt,
        }
    }

    fn read_persistent_trust(&self, trust_identity: &str) -> (HashSet<String>, bool) {
        match self.read_trust_store_records() {
            TrustStoreRead::Missing => (HashSet::new(), false),
            TrustStoreRead::Corrupt => (HashSet::new(), true),
            TrustStoreRead::Ok(records) => {
                let mut digests = HashSet::new();
                for record in records {
                    let identity = record.get("workspaceIdentity").and_then(Json::as_str);
                    let digest = record.get("hookDeclarationDigest").and_then(Json::as_str);
                    if identity == Some(trust_identity) {
                        if let Some(digest) = digest {
                            digests.insert(digest.to_owned());
                        }
                    }
                }
                (digests, false)
            }
        }
    }

    fn write_trust_record(
        &self,
        trust_identity: &str,
        snapshot: &WorkspaceHookBundleSnapshotData,
        entry: &CanonicalWorkspaceHookEntryData,
    ) -> AssetResult<()> {
        let path = self.trust_store_path();
        let mut records: Vec<Json> = match self.read_trust_store_records() {
            TrustStoreRead::Missing => Vec::new(),
            TrustStoreRead::Corrupt => {
                return Err(plain_error("Workspace Hook Trust store is corrupt"))
            }
            TrustStoreRead::Ok(records) => records.into_iter().map(Json::Object).collect(),
        };
        let source_discovery_order = snapshot
            .source_files
            .get(entry.source_file_index)
            .map(|source| source.discovery_order)
            .unwrap_or(0);
        let mut record = Map::new();
        record.insert(
            "workspaceIdentity".to_owned(),
            Json::String(trust_identity.to_owned()),
        );
        record.insert(
            "hookDeclarationDigest".to_owned(),
            Json::String(entry.hook_declaration_digest.clone()),
        );
        record.insert(
            "digestAlgorithm".to_owned(),
            Json::String("sha256".to_owned()),
        );
        record.insert("decision".to_owned(), Json::String("trusted".to_owned()));
        record.insert(
            "grantedAt".to_owned(),
            Json::String(crate::util::now_iso8601()),
        );
        record.insert(
            "bundleDigestAtGrant".to_owned(),
            Json::String(snapshot.bundle_digest.clone()),
        );
        record.insert("eventAtGrant".to_owned(), Json::String(entry.event.clone()));
        record.insert(
            "displayCommandAtGrant".to_owned(),
            Json::String(entry.command.clone()),
        );
        record.insert(
            "sourcePathAtGrant".to_owned(),
            Json::String(entry.source_relative_path.clone()),
        );
        record.insert(
            "sourceDiscoveryOrderAtGrant".to_owned(),
            Json::from(source_discovery_order),
        );
        record.insert(
            "matcherAtGrant".to_owned(),
            entry
                .matcher
                .as_ref()
                .map(|matcher| Json::String(matcher.clone()))
                .unwrap_or(Json::Null),
        );
        record.insert(
            "matcherIndexAtGrant".to_owned(),
            Json::from(entry.matcher_index),
        );
        record.insert("hookIndexAtGrant".to_owned(), Json::from(entry.hook_index));
        record.insert(
            "appVersionAtGrant".to_owned(),
            Json::String(env!("CARGO_PKG_VERSION").to_owned()),
        );
        let record_json = Json::Object(record);
        let existing_index = records.iter().position(|existing| {
            existing.get("workspaceIdentity").and_then(Json::as_str) == Some(trust_identity)
                && existing.get("hookDeclarationDigest").and_then(Json::as_str)
                    == Some(entry.hook_declaration_digest.as_str())
        });
        match existing_index {
            Some(index) => records[index] = record_json,
            None => records.push(record_json),
        }
        let store = json!({
            "schemaVersion": WORKSPACE_HOOK_TRUST_STORE_SCHEMA_VERSION,
            "records": records,
        });
        write_json_atomic(&path, &store)
    }
}

enum TrustStoreRead {
    Missing,
    Ok(Vec<Map<String, Json>>),
    Corrupt,
}

// ── Workspace hooks config validation ───────────────────────────────────────

fn is_positive_number(value: &Json) -> Option<f64> {
    let number = value.as_f64()?;
    if number.is_finite() && number > 0.0 {
        Some(number)
    } else {
        None
    }
}

fn validate_hook_definition(hook: &Json, kind: &str) -> Result<Map<String, Json>, String> {
    let Json::Object(map) = hook else {
        return Err("hook must be an object".to_owned());
    };
    let hook_type = map.get("type").and_then(Json::as_str).unwrap_or("");
    if hook_type != kind {
        return Err("hook type mismatch".to_owned());
    }
    match map.get("command") {
        Some(Json::String(text)) if !text.is_empty() => {}
        _ => return Err("hook command must be a non-empty string".to_owned()),
    }
    if let Some(enabled) = map.get("enabled") {
        if !enabled.is_boolean() && !enabled.is_null() {
            return Err("hook enabled must be a boolean".to_owned());
        }
        if enabled.is_null() {
            return Err("hook enabled must be a boolean".to_owned());
        }
    }
    if let Some(status) = map.get("statusMessage") {
        match status {
            Json::String(text) if !text.is_empty() => {}
            _ => return Err("hook statusMessage must be a non-empty string".to_owned()),
        }
    }
    if let Some(on_error) = map.get("onError") {
        match on_error.as_str() {
            Some("allow") | Some("deny") => {}
            _ => return Err("hook onError must be allow or deny".to_owned()),
        }
    }
    if let Some(timeout_ms) = map.get("timeoutMs") {
        if is_positive_number(timeout_ms).is_none() {
            return Err("hook timeoutMs must be a positive number".to_owned());
        }
    }
    if kind == "process" {
        if let Some(args) = map.get("args") {
            let Json::Array(items) = args else {
                return Err("process hook args must be an array".to_owned());
            };
            if items.iter().any(|item| !item.is_string()) {
                return Err("process hook args must be strings".to_owned());
            }
        }
    } else {
        if let Some(async_value) = map.get("async") {
            if !async_value.is_boolean() {
                return Err("command hook async must be a boolean".to_owned());
            }
        }
        if let Some(shell) = map.get("shell") {
            let valid = match shell {
                Json::Bool(true) => true,
                Json::String(text) => !text.is_empty(),
                _ => false,
            };
            if !valid {
                return Err("command hook shell must be true or a non-empty string".to_owned());
            }
        }
        if let Some(timeout) = map.get("timeout") {
            if is_positive_number(timeout).is_none() {
                return Err("command hook timeout must be a positive number".to_owned());
            }
        }
    }
    Ok(map.clone())
}

fn validate_hooks_config(value: &Json) -> Result<ValidatedHooksConfig, String> {
    let Json::Object(object) = value else {
        return Err("hooks config must be an object".to_owned());
    };
    let allowed = ["enabled", "timeoutMs", "maxOutputBytes", "events"];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("hooks config has unknown keys".to_owned());
    }
    let enabled = match object.get("enabled") {
        None => None,
        Some(Json::Bool(flag)) => Some(*flag),
        Some(_) => return Err("hooks.enabled must be a boolean".to_owned()),
    };
    let timeout_ms = match object.get("timeoutMs") {
        None => None,
        Some(value) => {
            Some(is_positive_number(value).ok_or_else(|| "invalid timeoutMs".to_owned())?)
        }
    };
    let max_output_bytes = match object.get("maxOutputBytes") {
        None => None,
        Some(value) => {
            Some(is_positive_number(value).ok_or_else(|| "invalid maxOutputBytes".to_owned())?)
        }
    };
    let mut events: Vec<(String, Vec<ValidatedMatcher>)> = Vec::new();
    if let Some(events_value) = object.get("events") {
        let Json::Object(events_object) = events_value else {
            return Err("hooks.events must be an object".to_owned());
        };
        if events_object
            .keys()
            .any(|key| !WORKSPACE_HOOK_EVENT_NAMES.contains(&key.as_str()))
        {
            return Err("hooks.events has unknown event".to_owned());
        }
        for event in WORKSPACE_HOOK_EVENT_NAMES {
            let Some(value) = events_object.get(event) else {
                continue;
            };
            let Json::Array(matcher_items) = value else {
                return Err("hook event must be an array".to_owned());
            };
            let mut matchers = Vec::new();
            for matcher_value in matcher_items {
                let Json::Object(matcher) = matcher_value else {
                    return Err("hook matcher must be an object".to_owned());
                };
                if matcher.keys().any(|key| key != "matcher" && key != "hooks") {
                    return Err("hook matcher has unknown keys".to_owned());
                }
                let matcher_text = match matcher.get("matcher") {
                    None => None,
                    Some(Json::String(text)) => {
                        if text.is_empty() {
                            None
                        } else {
                            Some(text.clone())
                        }
                    }
                    Some(_) => return Err("hook matcher must be a string".to_owned()),
                };
                let Some(Json::Array(hook_items)) = matcher.get("hooks") else {
                    return Err("hook matcher hooks must be an array".to_owned());
                };
                if hook_items.is_empty() {
                    return Err("hook matcher hooks must not be empty".to_owned());
                }
                let mut hooks = Vec::new();
                for hook in hook_items {
                    let kind = hook
                        .get("type")
                        .and_then(Json::as_str)
                        .ok_or_else(|| "hook type is required".to_owned())?;
                    if kind != "command" && kind != "process" {
                        return Err("hook type must be command or process".to_owned());
                    }
                    hooks.push(validate_hook_definition(hook, kind)?);
                }
                matchers.push(ValidatedMatcher {
                    matcher: matcher_text,
                    hooks,
                });
            }
            events.push((event.to_owned(), matchers));
        }
    }
    Ok(ValidatedHooksConfig {
        enabled,
        timeout_ms,
        max_output_bytes,
        events,
    })
}

fn create_workspace_hook_source_input(
    path: &Path,
    working_directory: &Path,
    hooks: ValidatedHooksConfig,
    discovery_order: usize,
    explicit_project_config: bool,
) -> HookSourceInput {
    let canonical_path = resolve_path(path);
    let config_directory = canonical_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let base_dir =
        if config_directory.file_name().and_then(|name| name.to_str()) == Some(".witcode") {
            config_directory
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        } else {
            config_directory
        };
    let config_file_kind = if explicit_project_config {
        "explicit".to_owned()
    } else if canonical_path.file_name().and_then(|name| name.to_str()) == Some("witcode.json") {
        "witcode.json".to_owned()
    } else {
        ".witcode/config.json".to_owned()
    };
    let expected_editable = normalize_lexical(
        &resolve_path(working_directory)
            .join(".witcode")
            .join("config.json"),
    );
    let editable = !explicit_project_config && canonical_path == expected_editable;
    HookSourceInput {
        canonical_path,
        base_dir,
        discovery_order,
        config_file_kind,
        explicit_project_config,
        editable,
        hooks,
    }
}

fn has_worktree_marker(directory: &Path) -> bool {
    let marker = directory.join(".git");
    match std::fs::metadata(&marker) {
        Ok(metadata) => metadata.is_dir() || metadata.is_file(),
        Err(_) => false,
    }
}

fn get_project_config_directories(start: &Path) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    let mut current = start.to_path_buf();
    loop {
        directories.push(current.clone());
        if has_worktree_marker(&current) {
            directories.reverse();
            return directories;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => break,
        }
    }
    vec![start.to_path_buf()]
}

fn discover_workspace_hook_config_paths(working_directory: &Path) -> Vec<PathBuf> {
    let start = resolve_path(working_directory);
    let directories = get_project_config_directories(&start);
    let mut refs: Vec<PathBuf> = Vec::new();
    for directory in directories {
        for candidate in [
            directory.join("witcode.json"),
            directory.join(".witcode").join("config.json"),
        ] {
            if path_exists(&candidate) {
                refs.push(resolve_path(&candidate));
            }
        }
    }
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut deduped = Vec::new();
    for reference in refs {
        if seen.insert(reference.clone()) {
            deduped.push(reference);
        }
    }
    deduped
}

fn read_workspace_hook_project_sources(
    working_directory: &Path,
) -> (Vec<HookSourceInput>, Vec<String>) {
    let refs = discover_workspace_hook_config_paths(working_directory);
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    for (discovery_order, path) in refs.iter().enumerate() {
        let path_text = path_to_string(path);
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) => {
                errors.push(format!("{path_text}: {error}"));
                continue;
            }
        };
        let parsed: Json = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => {
                errors.push(format!("{path_text}: {error}"));
                continue;
            }
        };
        let Json::Object(map) = &parsed else {
            continue;
        };
        let Some(hooks_value) = map.get("hooks") else {
            continue;
        };
        match validate_hooks_config(hooks_value) {
            Ok(hooks) => sources.push(create_workspace_hook_source_input(
                path,
                working_directory,
                hooks,
                discovery_order,
                false,
            )),
            Err(error) => errors.push(format!("{path_text}: {error}")),
        }
    }
    (sources, errors)
}

fn read_user_witcode_source(home: &Path) -> Option<HookSourceInput> {
    let config_path = home
        .join(DATA_ROOT_DIR_NAME)
        .join("cli")
        .join("config.json");
    let config = read_json_object_lossy(&config_path)?;
    let hooks_value = config.get("hooks")?;
    let hooks = validate_hooks_config(hooks_value).ok()?;
    let mut source = create_workspace_hook_source_input(
        &config_path,
        home,
        hooks,
        source_discovery_order_zero(),
        true,
    );
    source.editable = true;
    Some(source)
}

fn source_discovery_order_zero() -> usize {
    0
}

fn resolve_runtime_root(roots: &[Option<&ValidatedHooksConfig>]) -> WorkspaceHookRuntimeRoot {
    let mut enabled = false;
    let mut timeout_ms = DEFAULT_WORKSPACE_HOOK_TIMEOUT_MS;
    let mut max_output_bytes = DEFAULT_WORKSPACE_HOOK_MAX_OUTPUT_BYTES;
    for root in roots.iter().flatten() {
        if root.enabled == Some(true) {
            enabled = true;
        }
        if let Some(value) = root.timeout_ms {
            timeout_ms = value;
        }
        if let Some(value) = root.max_output_bytes {
            max_output_bytes = value;
        }
    }
    WorkspaceHookRuntimeRoot {
        enabled,
        timeout_ms: timeout_ms.round().max(1.0),
        max_output_bytes: max_output_bytes.round().max(1.0),
    }
}

// ── Legacy hooks ────────────────────────────────────────────────────────────

fn legacy_root_dir(home: &Path, source: &str, workspace_path: Option<&str>) -> PathBuf {
    let base = workspace_path
        .map(PathBuf::from)
        .unwrap_or_else(|| home.to_path_buf());
    if source == "witcode" {
        if workspace_path.is_some() {
            base.join(".witcode")
        } else {
            base.join(DATA_ROOT_DIR_NAME).join("cli")
        }
    } else {
        base.join(if source == "agents" {
            ".agents"
        } else {
            ".claude"
        })
    }
}

fn legacy_config_path(home: &Path, source: &str, workspace_path: Option<&str>) -> PathBuf {
    legacy_root_dir(home, source, workspace_path).join(if source == "witcode" {
        "config.json"
    } else {
        "settings.json"
    })
}

fn legacy_location(home: &Path, source: &str, workspace_path: Option<&str>) -> HookLocation {
    HookLocation {
        source: source.to_owned(),
        scope: if workspace_path.is_some() {
            "project".to_owned()
        } else {
            "user".to_owned()
        },
        directory_path: path_to_string(&legacy_root_dir(home, source, workspace_path)),
        project_path: workspace_path.map(ToOwned::to_owned),
    }
}

fn parse_shell_value(value: &Json) -> Option<ShellValue> {
    match value {
        Json::Bool(true) => Some(ShellValue::Bool(true)),
        Json::String(text) if !text.is_empty() => Some(ShellValue::String(text.clone())),
        _ => None,
    }
}

fn from_legacy_hooks_config(
    legacy_config: Option<&Map<String, Json>>,
    location: HookLocation,
) -> Vec<Hook> {
    let Some(config) = legacy_config else {
        return Vec::new();
    };
    let Some(Json::Object(hooks_map)) = config.get("hooks") else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut id_counter = 0usize;
    for event in WORKSPACE_HOOK_EVENT_NAMES {
        let Some(Json::Array(matchers)) = hooks_map.get(event) else {
            continue;
        };
        for matcher_value in matchers {
            let Json::Object(matcher) = matcher_value else {
                continue;
            };
            let matcher_text = matcher
                .get("matcher")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned);
            let Some(Json::Array(hook_items)) = matcher.get("hooks") else {
                continue;
            };
            for hook_value in hook_items {
                let Json::Object(hook) = hook_value else {
                    continue;
                };
                let hook_type = hook.get("type").and_then(Json::as_str);
                if !matches!(hook_type, Some("command") | Some("process")) {
                    continue;
                }
                let hook_type = hook_type.unwrap_or_default();
                let command = match hook.get("command") {
                    Some(Json::String(text)) if !text.is_empty() => text.clone(),
                    _ => continue,
                };
                let is_process = hook_type == "process";
                let args = if is_process {
                    Some(
                        hook.get("args")
                            .and_then(Json::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                                    .collect::<Vec<String>>()
                            })
                            .unwrap_or_default(),
                    )
                } else {
                    None
                };
                let is_async = hook.get("async").and_then(Json::as_bool);
                let shell = hook.get("shell").and_then(parse_shell_value);
                let status_message = hook
                    .get("statusMessage")
                    .and_then(Json::as_str)
                    .filter(|text| !text.is_empty())
                    .map(ToOwned::to_owned);
                let timeout = hook.get("timeout").and_then(Json::as_f64).or_else(|| {
                    hook.get("timeoutMs")
                        .and_then(Json::as_f64)
                        .map(|ms| (ms / 1000.0).round())
                });
                let id = format!("hook-{}-{}-{}", location.source, location.scope, id_counter);
                id_counter += 1;
                result.push(Hook {
                    id,
                    event: event.to_owned(),
                    matcher: matcher_text.clone(),
                    hook_type: hook_type.to_owned(),
                    command,
                    args,
                    is_async,
                    shell,
                    status_message,
                    timeout,
                    enabled: false,
                    editable: Some(false),
                    configured_state: None,
                    workspace_hook: None,
                    custom: None,
                    location: Some(location.clone()),
                });
            }
        }
    }
    result
}

// ── Trust store validation ──────────────────────────────────────────────────

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_datetime_string(value: &str) -> bool {
    // Mirrors zod's default `z.string().datetime()`: UTC ISO-8601 with a `Z`
    // suffix (no numeric offsets) and a calendar-valid timestamp.
    let bytes = value.as_bytes();
    if bytes.len() < 20 || *bytes.last().unwrap_or(&0) != b'Z' {
        return false;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    value.parse::<chrono::DateTime<chrono::Utc>>().is_ok()
}

fn is_nonnegative_integer(value: &Json) -> bool {
    match value {
        Json::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer >= 0
            } else if let Some(integer) = number.as_u64() {
                let _ = integer;
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_integer_number(value: &Json) -> bool {
    match value {
        Json::Number(number) => {
            if number.is_i64() || number.is_u64() {
                true
            } else {
                number
                    .as_f64()
                    .is_some_and(|float| float.is_finite() && float.fract() == 0.0)
            }
        }
        _ => false,
    }
}

fn validate_trust_record(record: &Map<String, Json>) -> Result<(), ()> {
    let allowed = [
        "workspaceIdentity",
        "hookDeclarationDigest",
        "digestAlgorithm",
        "decision",
        "grantedAt",
        "lastUsedAt",
        "bundleDigestAtGrant",
        "eventAtGrant",
        "displayCommandAtGrant",
        "sourcePathAtGrant",
        "sourceDiscoveryOrderAtGrant",
        "matcherAtGrant",
        "matcherIndexAtGrant",
        "hookIndexAtGrant",
        "appVersionAtGrant",
    ];
    if record.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(());
    }
    let non_empty = |key: &str| -> Result<&str, ()> {
        match record.get(key) {
            Some(Json::String(text)) if !text.trim().is_empty() => Ok(text.as_str()),
            _ => Err(()),
        }
    };
    non_empty("workspaceIdentity")?;
    let digest = non_empty("hookDeclarationDigest")?;
    if !is_sha256_hex(digest) {
        return Err(());
    }
    match record.get("digestAlgorithm") {
        Some(Json::String(text)) if text == "sha256" => {}
        _ => return Err(()),
    }
    match record.get("decision") {
        Some(Json::String(text)) if text == "trusted" => {}
        _ => return Err(()),
    }
    let granted_at = match record.get("grantedAt") {
        Some(Json::String(text)) => text,
        _ => return Err(()),
    };
    if !is_datetime_string(granted_at) {
        return Err(());
    }
    if let Some(value) = record.get("lastUsedAt") {
        match value {
            Json::String(text) if is_datetime_string(text) => {}
            _ => return Err(()),
        }
    }
    if let Some(value) = record.get("bundleDigestAtGrant") {
        match value {
            Json::String(text) if is_sha256_hex(text) => {}
            _ => return Err(()),
        }
    }
    match record.get("eventAtGrant") {
        Some(Json::String(text)) if WORKSPACE_HOOK_EVENT_NAMES.contains(&text.as_str()) => {}
        _ => return Err(()),
    }
    non_empty("displayCommandAtGrant")?;
    non_empty("sourcePathAtGrant")?;
    if let Some(value) = record.get("sourceDiscoveryOrderAtGrant") {
        if !is_nonnegative_integer(value) || !is_integer_number(value) {
            return Err(());
        }
    }
    if let Some(value) = record.get("matcherAtGrant") {
        match value {
            Json::Null | Json::String(_) => {}
            _ => return Err(()),
        }
    }
    if let Some(value) = record.get("matcherIndexAtGrant") {
        if !is_nonnegative_integer(value) || !is_integer_number(value) {
            return Err(());
        }
    }
    if let Some(value) = record.get("hookIndexAtGrant") {
        if !is_nonnegative_integer(value) || !is_integer_number(value) {
            return Err(());
        }
    }
    if let Some(value) = record.get("appVersionAtGrant") {
        match value {
            Json::String(text) if !text.trim().is_empty() => {}
            _ => return Err(()),
        }
    }
    Ok(())
}

fn validate_trust_store_json(value: &Json) -> Result<Vec<Map<String, Json>>, ()> {
    let Json::Object(store) = value else {
        return Err(());
    };
    if store.len() != 2 || !store.contains_key("schemaVersion") || !store.contains_key("records") {
        return Err(());
    }
    match store.get("schemaVersion") {
        Some(Json::Number(number)) if number.as_f64() == Some(1.0) => {}
        _ => return Err(()),
    }
    let Some(Json::Array(records)) = store.get("records") else {
        return Err(());
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for item in records {
        let Json::Object(record) = item else {
            return Err(());
        };
        validate_trust_record(record)?;
        let identity = record
            .get("workspaceIdentity")
            .and_then(Json::as_str)
            .unwrap_or("");
        let digest = record
            .get("hookDeclarationDigest")
            .and_then(Json::as_str)
            .unwrap_or("");
        if !seen.insert(format!("{identity}\u{0}{digest}")) {
            return Err(());
        }
        result.push(record.clone());
    }
    Ok(result)
}

// ── Script binding / canonical entries / snapshot ───────────────────────────

const MAX_SCRIPT_BYTES: u64 = 16 * 1024 * 1024;
const SCRIPT_INTERPRETERS: [&str; 8] = [
    "sh", "bash", "zsh", "node", "python", "python3", "ruby", "perl",
];
const PROCESS_PROJECT_DIR_PREFIXES: [&str; 2] =
    ["${WITCODE_PROJECT_DIR}/", "${CLAUDE_PROJECT_DIR}/"];
const COMMAND_PROJECT_DIR_PREFIXES: [&str; 2] =
    ["\"$WITCODE_PROJECT_DIR\"/", "\"$CLAUDE_PROJECT_DIR\"/"];

fn is_script_interpreter(command: &str) -> bool {
    SCRIPT_INTERPRETERS.contains(&command)
}

fn is_safe_command_token(token: &str) -> bool {
    token.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'_' | b'.' | b'/' | b'@' | b'+' | b'=' | b':' | b',' | b'-'
            )
    })
}

fn is_script_path_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-'))
}

fn extname(path: &str) -> String {
    let base = path
        .rsplit(|ch| ch == '/' || (cfg!(windows) && ch == '\\'))
        .next()
        .unwrap_or(path);
    if base == ".." || base == "." {
        return String::new();
    }
    match base.rfind('.') {
        Some(index) if index > 0 => base[index..].to_owned(),
        _ => String::new(),
    }
}

fn strip_token_prefix<'a>(value: &'a str, prefixes: &[&str]) -> (&'a str, bool) {
    match prefixes.iter().find(|prefix| value.starts_with(**prefix)) {
        Some(prefix) => (&value[prefix.len()..], true),
        None => (value, false),
    }
}

fn posix_normalize(value: &str) -> String {
    let trailing_slash = value.ends_with('/');
    let parts: Vec<&str> = value
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if parts.is_empty() {
        return ".".to_owned();
    }
    let mut normalized = parts.join("/");
    if trailing_slash {
        normalized.push('/');
    }
    normalized
}

fn normalize_script_path(value: &str, prefixes: &[&str], allow_bare_name: bool) -> Option<String> {
    let (rest, matched) = strip_token_prefix(value, prefixes);
    if !matched && !rest.contains('/') {
        if !allow_bare_name {
            return None;
        }
        if extname(rest).is_empty() {
            return None;
        }
    }
    if !is_script_path_token(rest) || rest.starts_with('/') {
        return None;
    }
    if rest.split('/').any(|segment| segment == "..") {
        return None;
    }
    let normalized = posix_normalize(rest);
    if normalized == "." {
        None
    } else {
        Some(normalized)
    }
}

fn identify_workspace_hook_script_path(hook: &Map<String, Json>) -> Option<String> {
    let hook_type = hook.get("type").and_then(Json::as_str).unwrap_or("");
    let command = hook.get("command").and_then(Json::as_str).unwrap_or("");
    if hook_type == "process" {
        if is_script_interpreter(command) {
            let script = hook
                .get("args")
                .and_then(Json::as_array)
                .and_then(|items| items.first())
                .and_then(Json::as_str)?;
            if script.starts_with('-') {
                return None;
            }
            return normalize_script_path(script, &PROCESS_PROJECT_DIR_PREFIXES, true);
        }
        if cfg!(windows) && extname(command).is_empty() {
            return None;
        }
        return normalize_script_path(command, &PROCESS_PROJECT_DIR_PREFIXES, false);
    }
    if hook_type != "command" {
        return None;
    }
    if cfg!(windows) || hook.get("shell").and_then(Json::as_str).is_some() {
        return None;
    }
    let trimmed = command.trim_matches([' ', '\t']);
    let tokens: Vec<&str> = trimmed
        .split([' ', '\t'])
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    for token in &tokens {
        let (rest, _) = strip_token_prefix(token, &COMMAND_PROJECT_DIR_PREFIXES);
        if !is_safe_command_token(rest) {
            return None;
        }
    }
    let first = tokens[0];
    if is_script_interpreter(first) {
        let second = *tokens.get(1)?;
        if second.starts_with('-') {
            return None;
        }
        return normalize_script_path(second, &COMMAND_PROJECT_DIR_PREFIXES, true);
    }
    normalize_script_path(first, &COMMAND_PROJECT_DIR_PREFIXES, false)
}

fn map_script_io_error(error: &std::io::Error) -> HookScriptState {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            HookScriptState::Missing
        }
        _ => HookScriptState::Unverifiable,
    }
}

fn read_workspace_hook_script_state(cwd: &str, relative_path: &str) -> HookScriptState {
    use std::io::Read;
    let absolute_path = Path::new(cwd).join(relative_path);
    let metadata = match std::fs::metadata(&absolute_path) {
        Ok(metadata) => metadata,
        Err(error) => return map_script_io_error(&error),
    };
    if !metadata.is_file() || metadata.len() > MAX_SCRIPT_BYTES {
        return HookScriptState::Unverifiable;
    }
    let file = match std::fs::File::open(&absolute_path) {
        Ok(file) => file,
        Err(error) => return map_script_io_error(&error),
    };
    match file.metadata() {
        Ok(opened) if opened.is_file() => {}
        Ok(_) => return HookScriptState::Unverifiable,
        Err(error) => return map_script_io_error(&error),
    }
    let mut buffer = Vec::new();
    if let Err(error) = file.take(MAX_SCRIPT_BYTES + 1).read_to_end(&mut buffer) {
        return map_script_io_error(&error);
    }
    if buffer.len() as u64 > MAX_SCRIPT_BYTES {
        return HookScriptState::Unverifiable;
    }
    HookScriptState::File {
        sha256: sha256_hex(&buffer),
    }
}

fn workspace_hook_review_item_id(
    source_file_index: usize,
    event: &str,
    matcher_index: usize,
    hook_index: usize,
) -> String {
    format!("workspace-hook-{source_file_index}-{event}-{matcher_index}-{hook_index}")
}

fn read_workspace_hook_script_states(
    workspace_path: &str,
    sources: &[HookSourceInput],
) -> HashMap<String, HookScriptState> {
    let mut path_by_id: Vec<(String, String)> = Vec::new();
    for (source_file_index, source) in sources.iter().enumerate() {
        for event in WORKSPACE_HOOK_EVENT_NAMES {
            let Some(matchers) = source.hooks.event_matchers(event) else {
                continue;
            };
            for (matcher_index, matcher) in matchers.iter().enumerate() {
                for (hook_index, hook) in matcher.hooks.iter().enumerate() {
                    let Some(path) = identify_workspace_hook_script_path(hook) else {
                        continue;
                    };
                    path_by_id.push((
                        workspace_hook_review_item_id(
                            source_file_index,
                            event,
                            matcher_index,
                            hook_index,
                        ),
                        path,
                    ));
                }
            }
        }
    }
    let mut state_by_path: HashMap<String, HookScriptState> = HashMap::new();
    let mut states: HashMap<String, HookScriptState> = HashMap::new();
    for (id, path) in path_by_id {
        let state = state_by_path
            .entry(path.clone())
            .or_insert_with(|| read_workspace_hook_script_state(workspace_path, &path))
            .clone();
        states.insert(id, state);
    }
    states
}

fn split_absolute_parts(path: &Path) -> Option<(String, Vec<String>)> {
    use std::path::Component;
    let resolved = resolve_path(path);
    let mut prefix = String::new();
    let mut parts: Vec<String> = Vec::new();
    let mut saw_root = false;
    for component in resolved.components() {
        match component {
            Component::Prefix(value) => {
                prefix.push_str(&value.as_os_str().to_string_lossy());
            }
            Component::RootDir => {
                prefix.push('/');
                saw_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
        }
    }
    if !saw_root && prefix.is_empty() {
        return None;
    }
    let key = if cfg!(windows) {
        prefix.replace('\\', "/").to_ascii_lowercase()
    } else {
        prefix.replace('\\', "/")
    };
    Some((key, parts))
}

fn path_part_eq(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn relative_components_between(from_dir: &Path, to_path: &Path) -> Option<Vec<String>> {
    let (from_key, from_parts) = split_absolute_parts(from_dir)?;
    let (to_key, to_parts) = split_absolute_parts(to_path)?;
    if from_key != to_key {
        return None;
    }
    let mut common = 0usize;
    while common < from_parts.len()
        && common < to_parts.len()
        && path_part_eq(&from_parts[common], &to_parts[common])
    {
        common += 1;
    }
    let mut result = Vec::new();
    for _ in common..from_parts.len() {
        result.push("..".to_owned());
    }
    result.extend(to_parts[common..].iter().cloned());
    Some(result)
}

fn normalize_relative_source_path(workspace_path: &str, source_path: &Path) -> String {
    let workspace = resolve_path(workspace_path);
    let source = resolve_path(source_path);
    let relative = match relative_components_between(&workspace, &source) {
        Some(parts) => parts.join("/"),
        None => path_to_string(&source).replace('\\', "/"),
    };
    if relative.is_empty() {
        source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        relative
    }
}

fn resolve_workspace_hook_timeout_ms(hook: &Map<String, Json>, default_timeout_ms: f64) -> f64 {
    let hook_type = hook.get("type").and_then(Json::as_str).unwrap_or("");
    let timeout_ms = hook
        .get("timeoutMs")
        .and_then(Json::as_f64)
        .or_else(|| {
            (hook_type == "command")
                .then(|| {
                    hook.get("timeout")
                        .and_then(Json::as_f64)
                        .map(|seconds| seconds * 1000.0)
                })
                .flatten()
        })
        .unwrap_or(default_timeout_ms);
    timeout_ms.round().max(1.0)
}

fn canonical_optional(value: Option<Json>) -> Json {
    match value {
        None => Json::Array(vec![Json::String("unset".to_owned())]),
        Some(value) => Json::Array(vec![Json::String("set".to_owned()), value]),
    }
}

fn canonical_script_state_json(state: &WorkspaceHookScriptStateWire) -> Json {
    if state.kind == "file" {
        Json::Array(vec![
            Json::String("file".to_owned()),
            Json::String(state.sha256.clone().unwrap_or_default()),
        ])
    } else {
        Json::Array(vec![Json::String(state.kind.clone())])
    }
}

#[allow(clippy::too_many_arguments)]
fn create_workspace_hook_declaration_digest(
    source_relative_path: &str,
    source_discovery_order: usize,
    event: &str,
    matcher: Option<&str>,
    matcher_index: usize,
    hook_index: usize,
    hook: &Map<String, Json>,
    default_timeout_ms: f64,
    resolved_max_output_bytes: f64,
    script_entry: Option<&WorkspaceHookScriptEntry>,
) -> String {
    let hook_type = hook.get("type").and_then(Json::as_str).unwrap_or("");
    let command = hook.get("command").and_then(Json::as_str).unwrap_or("");
    let resolved_timeout_ms = resolve_workspace_hook_timeout_ms(hook, default_timeout_ms);
    let execution = if hook_type == "process" {
        let args: Vec<Json> = hook
            .get("args")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Json::as_str)
                    .map(|value| Json::String(value.to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        Json::Array(vec![
            Json::String("process".to_owned()),
            Json::String(command.to_owned()),
            Json::Array(args),
        ])
    } else {
        let is_async = hook.get("async") == Some(&Json::Bool(true));
        let shell = match hook.get("shell") {
            Some(Json::Bool(true)) => Json::Array(vec![Json::String("true".to_owned())]),
            Some(Json::String(text)) if !text.is_empty() => Json::Array(vec![
                Json::String("string".to_owned()),
                Json::String(text.clone()),
            ]),
            _ => Json::Array(vec![Json::String("unset".to_owned())]),
        };
        Json::Array(vec![
            Json::String("command".to_owned()),
            Json::String(command.to_owned()),
            Json::Bool(is_async),
            shell,
        ])
    };
    let mut payload = vec![
        Json::String("workspace-hook-declaration".to_owned()),
        Json::from(WORKSPACE_HOOK_DIGEST_SCHEMA_VERSION),
        Json::String(source_relative_path.to_owned()),
        Json::from(source_discovery_order),
        Json::String(event.to_owned()),
        matcher
            .map(|value| Json::String(value.to_owned()))
            .unwrap_or(Json::Null),
        Json::from(matcher_index),
        Json::from(hook_index),
        execution,
        js_number(resolved_timeout_ms),
        js_number(resolved_max_output_bytes),
    ];
    if hook.get("onError").and_then(Json::as_str) == Some("deny") {
        payload.push(Json::Array(vec![
            Json::String("onError".to_owned()),
            Json::String("deny".to_owned()),
        ]));
    }
    if let Some(script_entry) = script_entry {
        payload.push(Json::Array(vec![
            Json::String("scriptEntry".to_owned()),
            Json::String(script_entry.path.clone()),
            canonical_script_state_json(&script_entry.state),
        ]));
    }
    let serialized = serde_json::to_string(&Json::Array(payload)).unwrap_or_default();
    sha256_hex(serialized.as_bytes())
}

fn resolve_workspace_hook_entries(
    workspace_path: &str,
    sources: &[HookSourceInput],
    runtime_root: &WorkspaceHookRuntimeRoot,
    script_states: Option<&HashMap<String, HookScriptState>>,
) -> Vec<CanonicalWorkspaceHookEntryData> {
    let mut entries = Vec::new();
    let resolved_max_output_bytes = runtime_root.max_output_bytes.round().max(1.0);
    for (source_file_index, source) in sources.iter().enumerate() {
        let source_relative_path =
            normalize_relative_source_path(workspace_path, &source.canonical_path);
        for event in WORKSPACE_HOOK_EVENT_NAMES {
            let Some(matchers) = source.hooks.event_matchers(event) else {
                continue;
            };
            for (matcher_index, matcher) in matchers.iter().enumerate() {
                for (hook_index, hook) in matcher.hooks.iter().enumerate() {
                    let hook_type = hook
                        .get("type")
                        .and_then(Json::as_str)
                        .unwrap_or("command")
                        .to_owned();
                    let command = hook
                        .get("command")
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let args = if hook_type == "process" {
                        let values: Vec<String> = hook
                            .get("args")
                            .and_then(Json::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(Json::as_str)
                                    .map(ToOwned::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if values.is_empty() {
                            None
                        } else {
                            Some(values)
                        }
                    } else {
                        None
                    };
                    let is_async =
                        if hook_type == "command" && hook.get("async") == Some(&Json::Bool(true)) {
                            Some(true)
                        } else {
                            None
                        };
                    let shell = if hook_type == "command" {
                        hook.get("shell").and_then(parse_shell_value)
                    } else {
                        None
                    };
                    let status_message = hook
                        .get("statusMessage")
                        .and_then(Json::as_str)
                        .filter(|text| !text.is_empty())
                        .map(ToOwned::to_owned);
                    let on_error = (hook.get("onError").and_then(Json::as_str) == Some("deny"))
                        .then(|| "deny".to_owned());
                    let source_root_enabled = source.hooks.enabled != Some(false);
                    let declaration_enabled =
                        hook.get("enabled").and_then(Json::as_bool) != Some(false);
                    let runtime_hooks_enabled = runtime_root.enabled;
                    let configured_enabled =
                        source_root_enabled && declaration_enabled && runtime_hooks_enabled;
                    let resolved_timeout_ms =
                        resolve_workspace_hook_timeout_ms(hook, runtime_root.timeout_ms);
                    let review_item_id = workspace_hook_review_item_id(
                        source_file_index,
                        event,
                        matcher_index,
                        hook_index,
                    );
                    let script_entry = identify_workspace_hook_script_path(hook).map(|path| {
                        let state = script_states
                            .and_then(|states| states.get(&review_item_id))
                            .cloned()
                            .unwrap_or(HookScriptState::Unverifiable);
                        WorkspaceHookScriptEntry {
                            path,
                            state: state.to_wire(),
                        }
                    });
                    let hook_declaration_digest = create_workspace_hook_declaration_digest(
                        &source_relative_path,
                        source.discovery_order,
                        event,
                        matcher.matcher.as_deref(),
                        matcher_index,
                        hook_index,
                        hook,
                        runtime_root.timeout_ms,
                        resolved_max_output_bytes,
                        script_entry.as_ref(),
                    );
                    entries.push(CanonicalWorkspaceHookEntryData {
                        review_item_id,
                        event: event.to_owned(),
                        matcher_index,
                        hook_index,
                        source_file_index,
                        source_relative_path: source_relative_path.clone(),
                        matcher: matcher.matcher.clone(),
                        hook_type,
                        command,
                        args,
                        is_async,
                        shell,
                        resolved_timeout_ms,
                        resolved_max_output_bytes,
                        status_message,
                        on_error,
                        script_entry,
                        source_root_enabled,
                        declaration_enabled,
                        runtime_hooks_enabled,
                        configured_enabled,
                        editable: source.editable,
                        declaration_digest_algorithm: "sha256".to_owned(),
                        hook_declaration_digest,
                    });
                }
            }
        }
    }
    entries
}

fn build_workspace_hook_bundle_snapshot(
    workspace_identity: &str,
    workspace_path: &str,
    sources: &[HookSourceInput],
    runtime_root: &WorkspaceHookRuntimeRoot,
    script_states: Option<&HashMap<String, HookScriptState>>,
) -> Option<WorkspaceHookBundleSnapshotData> {
    let hooks =
        resolve_workspace_hook_entries(workspace_path, sources, runtime_root, script_states);
    if hooks.is_empty() {
        return None;
    }
    let source_files: Vec<WorkspaceHookSourceFileSnapshot> = sources
        .iter()
        .map(|source| WorkspaceHookSourceFileSnapshot {
            canonical_path: path_to_string(&source.canonical_path),
            base_dir: path_to_string(&source.base_dir),
            discovery_order: source.discovery_order,
            config_file_kind: source.config_file_kind.clone(),
            explicit_project_config: source.explicit_project_config,
            editable: source.editable,
            hooks_root: WorkspaceHooksRootSnapshot {
                enabled: source.hooks.enabled,
                timeout_ms: source.hooks.timeout_ms,
                max_output_bytes: source.hooks.max_output_bytes,
            },
        })
        .collect();
    let bundle_payload = Json::Array(vec![
        Json::String("workspace-hook-bundle".to_owned()),
        Json::from(WORKSPACE_HOOK_DIGEST_SCHEMA_VERSION),
        Json::Array(
            sources
                .iter()
                .map(|source| {
                    Json::Array(vec![
                        Json::String(normalize_relative_source_path(
                            workspace_path,
                            &source.canonical_path,
                        )),
                        Json::from(source.discovery_order),
                        Json::String(source.config_file_kind.clone()),
                        Json::Bool(source.explicit_project_config),
                        canonical_optional(source.hooks.enabled.map(Json::Bool)),
                        canonical_optional(source.hooks.timeout_ms.map(js_number)),
                        canonical_optional(source.hooks.max_output_bytes.map(js_number)),
                    ])
                })
                .collect(),
        ),
        Json::Array(
            hooks
                .iter()
                .map(|hook| {
                    Json::Array(vec![
                        Json::String(hook.hook_declaration_digest.clone()),
                        Json::Bool(hook.source_root_enabled),
                        Json::Bool(hook.declaration_enabled),
                        Json::Bool(hook.runtime_hooks_enabled),
                        Json::Bool(hook.configured_enabled),
                    ])
                })
                .collect(),
        ),
    ]);
    let serialized = serde_json::to_string(&bundle_payload).unwrap_or_default();
    let bundle_digest = sha256_hex(serialized.as_bytes());
    Some(WorkspaceHookBundleSnapshotData {
        schema_version: WORKSPACE_HOOK_DIGEST_SCHEMA_VERSION,
        workspace_identity: workspace_identity.to_owned(),
        discovered_at: crate::util::now_iso8601(),
        source_files,
        hooks,
        digest_algorithm: "sha256".to_owned(),
        bundle_digest,
    })
}

// ── Hook views & persistence helpers ────────────────────────────────────────

fn get_raw_hook<'a>(
    source: &'a HookSourceInput,
    entry: &CanonicalWorkspaceHookEntryData,
) -> Option<&'a Map<String, Json>> {
    source
        .hooks
        .event_matchers(&entry.event)?
        .get(entry.matcher_index)?
        .hooks
        .get(entry.hook_index)
}

fn get_custom_hook_fields(hook: &Map<String, Json>) -> Option<Map<String, Json>> {
    const KNOWN: [&str; 9] = [
        "type",
        "command",
        "args",
        "async",
        "enabled",
        "shell",
        "statusMessage",
        "timeout",
        "timeoutMs",
    ];
    let mut custom = Map::new();
    for (key, value) in hook {
        if !KNOWN.contains(&key.as_str()) {
            custom.insert(key.clone(), value.clone());
        }
    }
    if custom.is_empty() {
        None
    } else {
        Some(custom)
    }
}

fn configured_state_for(
    entry: &CanonicalWorkspaceHookEntryData,
    source: &HookSourceInput,
) -> HookConfiguredState {
    HookConfiguredState {
        source_root_enabled: entry.source_root_enabled,
        declaration_enabled: entry.declaration_enabled,
        runtime_hooks_enabled: entry.runtime_hooks_enabled,
        configured_enabled: entry.configured_enabled,
        source_path: path_to_string(&source.canonical_path),
    }
}

fn canonical_entry_to_hook(
    entry: &CanonicalWorkspaceHookEntryData,
    source: &HookSourceInput,
    id: String,
    location: HookLocation,
    workspace_hook: Option<WorkspaceHookDiscoveryState>,
) -> Hook {
    let raw = get_raw_hook(source, entry);
    let configured_state = configured_state_for(entry, source);
    let raw_type = raw.and_then(|hook| hook.get("type")).and_then(Json::as_str);
    let raw_timeout = if raw_type == Some("command") {
        raw.and_then(|hook| hook.get("timeout"))
            .and_then(Json::as_f64)
    } else {
        None
    };
    let timeout = raw_timeout.or_else(|| {
        raw.and_then(|hook| hook.get("timeoutMs"))
            .and_then(Json::as_f64)
            .map(|ms| ms.round() / 1000.0)
    });
    let (args, is_async, shell) = if entry.hook_type == "process" {
        (Some(entry.args.clone().unwrap_or_default()), None, None)
    } else {
        (None, entry.is_async, entry.shell.clone())
    };
    Hook {
        id,
        event: entry.event.clone(),
        matcher: entry.matcher.clone(),
        hook_type: entry.hook_type.clone(),
        command: entry.command.clone(),
        args,
        is_async,
        shell,
        status_message: entry.status_message.clone(),
        timeout,
        enabled: entry.configured_enabled,
        editable: Some(entry.editable),
        configured_state: Some(configured_state.clone()),
        workspace_hook,
        custom: raw.and_then(get_custom_hook_fields),
        location: Some(location),
    }
}

fn from_project_snapshot(
    sources: &[HookSourceInput],
    snapshot: &WorkspaceHookBundleSnapshotData,
    workspace_identity: &str,
    workspace_path: &str,
    persistent_trusted_digests: &HashSet<String>,
) -> Vec<Hook> {
    let mut hooks = Vec::new();
    for entry in &snapshot.hooks {
        let Some(source) = sources.get(entry.source_file_index) else {
            continue;
        };
        let configured = configured_state_for(entry, source);
        let (trust_state, script_unavailable) = match entry.script_entry.as_ref() {
            Some(script) if script.state.kind != "file" => {
                (Some("blocked_untrusted".to_owned()), Some(true))
            }
            _ => (
                Some(
                    if persistent_trusted_digests.contains(&entry.hook_declaration_digest) {
                        "trusted_persistent"
                    } else {
                        "pending_trust"
                    }
                    .to_owned(),
                ),
                None,
            ),
        };
        let script_unbound = (entry.script_entry.is_none()).then_some(true);
        let workspace_hook = WorkspaceHookDiscoveryState {
            source_root_enabled: configured.source_root_enabled,
            declaration_enabled: configured.declaration_enabled,
            runtime_hooks_enabled: configured.runtime_hooks_enabled,
            configured_enabled: configured.configured_enabled,
            source_path: configured.source_path.clone(),
            review_item_id: entry.review_item_id.clone(),
            workspace_identity: workspace_identity.to_owned(),
            bundle_digest: snapshot.bundle_digest.clone(),
            hook_declaration_digest: entry.hook_declaration_digest.clone(),
            source_file_index: entry.source_file_index,
            trust_state,
            script_unavailable,
            script_unbound,
        };
        let location = HookLocation {
            source: "witcode".to_owned(),
            scope: "project".to_owned(),
            directory_path: source
                .canonical_path
                .parent()
                .map(path_to_string)
                .unwrap_or_default(),
            project_path: Some(workspace_path.to_owned()),
        };
        hooks.push(canonical_entry_to_hook(
            entry,
            source,
            entry.review_item_id.clone(),
            location,
            Some(workspace_hook),
        ));
    }
    hooks
}

fn from_user_witcode_source(
    source: Option<&HookSourceInput>,
    runtime_root: &WorkspaceHookRuntimeRoot,
    workspace_path: &str,
    location: HookLocation,
) -> Vec<Hook> {
    let Some(source) = source else {
        return Vec::new();
    };
    let entries = resolve_workspace_hook_entries(
        workspace_path,
        std::slice::from_ref(source),
        runtime_root,
        None,
    );
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            canonical_entry_to_hook(
                entry,
                source,
                format!("hook-witcode-user-{index}"),
                location.clone(),
                None,
            )
        })
        .collect()
}

struct WritableHookMatcher {
    matcher: Option<String>,
    hooks: Vec<Map<String, Json>>,
}

fn resolve_writable_declaration_enabled(hook: &Hook) -> bool {
    let Some(configured) = hook.configured_state.as_ref() else {
        return hook.enabled;
    };
    if hook.enabled == configured.configured_enabled {
        configured.declaration_enabled
    } else {
        hook.enabled
    }
}

fn get_writable_hook(hook: &Hook) -> Map<String, Json> {
    let mut map = Map::new();
    if let Some(custom) = &hook.custom {
        for (key, value) in custom {
            map.insert(key.clone(), value.clone());
        }
    }
    map.insert("type".to_owned(), Json::String(hook.hook_type.clone()));
    map.insert("command".to_owned(), Json::String(hook.command.clone()));
    map.insert(
        "enabled".to_owned(),
        Json::Bool(resolve_writable_declaration_enabled(hook)),
    );
    if let Some(status_message) = hook.status_message.as_ref() {
        if !status_message.is_empty() {
            map.insert(
                "statusMessage".to_owned(),
                Json::String(status_message.clone()),
            );
        }
    }
    if hook.hook_type == "command" {
        if hook.is_async == Some(true) {
            map.insert("async".to_owned(), Json::Bool(true));
        }
        if let Some(shell) = hook.shell.as_ref() {
            if shell.is_truthy() {
                map.insert(
                    "shell".to_owned(),
                    match shell {
                        ShellValue::Bool(flag) => Json::Bool(*flag),
                        ShellValue::String(text) => Json::String(text.clone()),
                    },
                );
            }
        }
        if let Some(timeout) = hook.timeout {
            if timeout != 0.0 {
                map.insert("timeout".to_owned(), js_number(timeout));
            }
        }
    } else {
        if let Some(args) = hook.args.as_ref() {
            if !args.is_empty() {
                map.insert(
                    "args".to_owned(),
                    Json::Array(
                        args.iter()
                            .map(|value| Json::String(value.clone()))
                            .collect(),
                    ),
                );
            }
        }
        if let Some(timeout) = hook.timeout {
            if timeout != 0.0 {
                map.insert("timeoutMs".to_owned(), js_number(timeout * 1000.0));
            }
        }
    }
    map
}

fn to_witcode_hooks_events(hooks: &[&Hook]) -> Vec<(String, Vec<WritableHookMatcher>)> {
    let mut events: Vec<(String, Vec<WritableHookMatcher>)> = Vec::new();
    for hook in hooks {
        let matcher = hook.matcher.clone().filter(|value| !value.is_empty());
        let event_index = match events.iter().position(|(event, _)| event == &hook.event) {
            Some(index) => index,
            None => {
                events.push((hook.event.clone(), Vec::new()));
                events.len() - 1
            }
        };
        let matchers = &mut events[event_index].1;
        let matcher_index = match matchers.iter().position(|entry| entry.matcher == matcher) {
            Some(index) => index,
            None => {
                matchers.push(WritableHookMatcher {
                    matcher: matcher.clone(),
                    hooks: Vec::new(),
                });
                matchers.len() - 1
            }
        };
        matchers[matcher_index].hooks.push(get_writable_hook(hook));
    }
    events
}

fn resolve_next_root_enabled(existing_enabled: Option<bool>, hooks: &[&Hook]) -> Option<bool> {
    let toggled = hooks.iter().any(|hook| {
        hook.enabled
            && hook
                .configured_state
                .as_ref()
                .is_none_or(|configured| hook.enabled != configured.configured_enabled)
    });
    if toggled {
        Some(true)
    } else {
        existing_enabled
    }
}

// ── Workspace hook trust identity ───────────────────────────────────────────

struct ParsedRemoteIdentity {
    workspace_path: String,
}

fn find_from(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    if from > haystack.len() {
        return None;
    }
    haystack[from..].find(needle).map(|offset| from + offset)
}

fn parse_remote_workspace_identity(identity: &str) -> Option<ParsedRemoteIdentity> {
    let rest = identity.strip_prefix("remote:")?;
    let kind_end = rest.find(':')?;
    if kind_end == 0 {
        return None;
    }
    let kind = &rest[..kind_end];
    let authority_segments = match kind {
        "ssh" => 3usize,
        "wsl" | "docker" | "server" => 1usize,
        _ => return None,
    };
    let mut cursor = kind_end + 1;
    for index in 0..authority_segments {
        let separator = if kind == "ssh" && index == 2 {
            ":/"
        } else {
            ":"
        };
        let next = find_from(rest, separator, cursor)?;
        if next <= cursor {
            return None;
        }
        cursor = next + 1;
    }
    if kind == "wsl" && rest.as_bytes().get(cursor) != Some(&b'/') {
        let user_end = find_from(rest, ":", cursor)?;
        if user_end <= cursor {
            return None;
        }
        cursor = user_end + 1;
    }
    let workspace_path = rest.get(cursor..)?;
    if !workspace_path.starts_with('/') {
        return None;
    }
    Some(ParsedRemoteIdentity {
        workspace_path: workspace_path.to_owned(),
    })
}

fn remote_host_id_from_workspace_identity(identity: &str) -> Option<String> {
    let parsed = parse_remote_workspace_identity(identity)?;
    let cut = identity
        .len()
        .checked_sub(parsed.workspace_path.len() + 1)?;
    identity.get(..cut).map(ToOwned::to_owned)
}

fn normalize_workspace_path_for_identity(workspace_path: &str) -> String {
    let replaced = workspace_path.replace('\\', "/");
    let mut collapsed = String::with_capacity(replaced.len());
    for ch in replaced.chars() {
        if ch == '/' && collapsed.ends_with('/') {
            continue;
        }
        collapsed.push(ch);
    }
    let trimmed = collapsed.trim_matches('/');
    format!("/{trimmed}")
}

fn build_remote_host_workspace_identity(host_id: &str, workspace_path: &str) -> Option<String> {
    let identity = format!(
        "{host_id}:{}",
        normalize_workspace_path_for_identity(workspace_path)
    );
    if remote_host_id_from_workspace_identity(&identity).as_deref() == Some(host_id) {
        Some(identity)
    } else {
        None
    }
}

fn remote_workspace_trust_identity(identity: &str, workspace_path: &str) -> Option<String> {
    if !identity.starts_with("remote:") {
        return None;
    }
    Some(match remote_host_id_from_workspace_identity(identity) {
        None => identity.to_owned(),
        Some(host_id) => build_remote_host_workspace_identity(&host_id, workspace_path)
            .unwrap_or_else(|| identity.to_owned()),
    })
}

fn canonicalize_clean(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy();
        if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
            return Ok(PathBuf::from(format!("\\\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix("\\\\?\\") {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(canonical)
}

fn same_path(left: &Path, right: &Path) -> bool {
    let left_text = normalize_lexical(left).to_string_lossy().replace('\\', "/");
    let right_text = normalize_lexical(right)
        .to_string_lossy()
        .replace('\\', "/");
    let left_text = left_text.trim_end_matches('/');
    let right_text = right_text.trim_end_matches('/');
    if cfg!(windows) {
        left_text.eq_ignore_ascii_case(right_text)
    } else {
        left_text == right_text
    }
}

fn resolve_git_pointer(base_dir: &Path, content: &str, prefix: &str) -> Option<PathBuf> {
    let line = content.split('\n').next().unwrap_or("").trim();
    let value = if prefix.is_empty() {
        line.to_owned()
    } else {
        line.strip_prefix(prefix)?.trim().to_owned()
    };
    if value.is_empty() {
        return None;
    }
    let path = Path::new(&value);
    if path.is_absolute() {
        Some(normalize_lexical(path))
    } else {
        Some(normalize_lexical(&base_dir.join(path)))
    }
}

fn resolve_managed_worktree_source_path(
    workspace_path: &str,
    data_base_dir: &Path,
) -> Option<String> {
    let managed_root =
        canonicalize_clean(&data_base_dir.join(DATA_ROOT_DIR_NAME).join("worktrees")).ok()?;
    let real_workspace = canonicalize_clean(Path::new(workspace_path)).ok()?;
    let segments = relative_components_between(&managed_root, &real_workspace)?;
    if segments.len() < 2 {
        return None;
    }
    let bucket = &segments[0];
    let name = &segments[1];
    if bucket.len() != 4
        || !bucket
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || name.is_empty()
    {
        return None;
    }
    let rest = &segments[2..];
    let worktree_root = managed_root.join(bucket).join(name);

    let dot_git = worktree_root.join(".git");
    let dot_git_stat = std::fs::metadata(&dot_git).ok()?;
    if !dot_git_stat.is_file() {
        return None;
    }
    let dot_git_content = std::fs::read_to_string(&dot_git).ok()?;
    let admin_dir = canonicalize_clean(&resolve_git_pointer(
        &worktree_root,
        &dot_git_content,
        "gitdir:",
    )?)
    .ok()?;
    let worktrees_dir = admin_dir.parent()?.to_path_buf();
    let common_candidate = worktrees_dir
        .parent()
        .map(|parent| parent.join("worktrees"));
    if common_candidate
        .as_ref()
        .is_none_or(|candidate| !same_path(candidate, &worktrees_dir))
    {
        return None;
    }
    let common = worktrees_dir.parent()?.to_path_buf();

    let backlink_content = std::fs::read_to_string(admin_dir.join("gitdir")).ok()?;
    let backlink =
        canonicalize_clean(&resolve_git_pointer(&admin_dir, &backlink_content, "")?).ok()?;
    let canonical_dot_git = canonicalize_clean(&dot_git).ok()?;
    if !same_path(&backlink, &canonical_dot_git) {
        return None;
    }

    let commondir_content = std::fs::read_to_string(admin_dir.join("commondir")).ok()?;
    let commondir =
        canonicalize_clean(&resolve_git_pointer(&admin_dir, &commondir_content, "")?).ok()?;
    if !same_path(&commondir, &common) {
        return None;
    }

    let source_root = common.parent()?.to_path_buf();
    let source_dot_git = source_root.join(".git");
    if !std::fs::metadata(&source_dot_git)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
    {
        return None;
    }
    let canonical_source_dot_git = canonicalize_clean(&source_dot_git).ok()?;
    if !same_path(&canonical_source_dot_git, &common) {
        return None;
    }

    let mut mapped = source_root;
    for segment in rest {
        mapped.push(segment);
    }
    Some(path_to_string(&mapped))
}

fn resolve_workspace_hook_trust_identity(
    workspace_path: &str,
    workspace_identity: Option<&str>,
    data_base_dir: &Path,
) -> String {
    let identity = workspace_identity.map(str::trim);
    if let Some(identity) = identity {
        if !identity.is_empty() {
            if let Some(remote) = remote_workspace_trust_identity(identity, workspace_path) {
                return remote;
            }
        }
    }
    match resolve_managed_worktree_source_path(workspace_path, data_base_dir) {
        Some(mapped) => mapped,
        None => workspace_path.to_owned(),
    }
}

// ── RPC parameter models ────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct LoadHooksParams {
    pub workspace_identity: Option<String>,
    pub workspace_path: String,
    pub scope: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SaveHooksParams {
    pub workspace_identity: Option<String>,
    pub workspace_path: String,
    pub scope: Option<String>,
    pub hooks: Vec<Hook>,
}

#[derive(Debug, Clone)]
pub struct GrantTrustParams {
    pub workspace_identity: Option<String>,
    pub workspace_path: String,
    pub bundle_digest: String,
    pub hook_declaration_digest: String,
}

fn parse_params_object(args: &[&witcode_rpc::Value], method: &str) -> AssetResult<Json> {
    let raw = crate::util::required_arg(args, 0, "params")?;
    let json = crate::util::value_to_json(raw);
    if !json.is_object() {
        return Err(crate::error::invalid_params(
            method,
            "params must be an object",
        ));
    }
    Ok(json)
}

fn parse_scope(object: &Json, method: &str) -> AssetResult<Option<String>> {
    let scope = crate::util::optional_string_field(object, "scope", method)?;
    if let Some(value) = scope.as_deref() {
        if value != "all" && value != "user" {
            return Err(crate::error::invalid_params(
                method,
                "field 'scope' must be 'all' or 'user'",
            ));
        }
    }
    Ok(scope)
}

fn parse_load_params(args: &[&witcode_rpc::Value]) -> AssetResult<LoadHooksParams> {
    const METHOD: &str = "loadHooks";
    let object = parse_params_object(args, METHOD)?;
    Ok(LoadHooksParams {
        workspace_path: crate::util::require_string_field(&object, "workspacePath", METHOD)?,
        workspace_identity: crate::util::optional_string_field(
            &object,
            "workspaceIdentity",
            METHOD,
        )?,
        scope: parse_scope(&object, METHOD)?,
    })
}

fn parse_save_params(args: &[&witcode_rpc::Value]) -> AssetResult<SaveHooksParams> {
    const METHOD: &str = "saveHooks";
    let object = parse_params_object(args, METHOD)?;
    let workspace_path = crate::util::require_string_field(&object, "workspacePath", METHOD)?;
    let workspace_identity =
        crate::util::optional_string_field(&object, "workspaceIdentity", METHOD)?;
    let scope = parse_scope(&object, METHOD)?;
    let hooks_value = match object.get("hooks") {
        Some(Json::Array(items)) => Json::Array(items.clone()),
        _ => {
            return Err(crate::error::invalid_params(
                METHOD,
                "field 'hooks' must be an array",
            ))
        }
    };
    let hooks: Vec<Hook> = serde_json::from_value(hooks_value)
        .map_err(|error| crate::error::invalid_params(METHOD, format!("invalid hooks: {error}")))?;
    Ok(SaveHooksParams {
        workspace_identity,
        workspace_path,
        scope,
        hooks,
    })
}

fn parse_grant_params(args: &[&witcode_rpc::Value]) -> AssetResult<GrantTrustParams> {
    const METHOD: &str = "grantWorkspaceHookTrust";
    let object = parse_params_object(args, METHOD)?;
    Ok(GrantTrustParams {
        workspace_path: crate::util::require_string_field(&object, "workspacePath", METHOD)?,
        workspace_identity: crate::util::optional_string_field(
            &object,
            "workspaceIdentity",
            METHOD,
        )?,
        bundle_digest: crate::util::require_string_field(&object, "bundleDigest", METHOD)?,
        hook_declaration_digest: crate::util::require_string_field(
            &object,
            "hookDeclarationDigest",
            METHOD,
        )?,
    })
}
