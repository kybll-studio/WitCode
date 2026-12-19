//! Local plugin storage: CLI config (`config.json`), plugin secrets (`plugin-secrets.json`),
//! installed plugin records, known marketplaces, workspace plugin trust and plugin discovery.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::{json, Map, Value as Json};
use witcode_storage::paths::WitcodePaths;

use crate::plugin_scan::{read_plugin_manifest, read_text_if_exists, scan_plugin_components};
use crate::util::{
    is_absolute_user_path, is_dir, iso8601_now, normalize_lexical, read_json_file,
    read_json_file_backup_corrupt, remove_dir_if_exists, remove_file_if_exists, resolve_inside,
    sanitize_plugin_id, sha256_hex, write_json_atomic, write_private_json_atomic,
};

pub const OFFICIAL_MARKETPLACE_ID: &str = "zcode-plugins-official";
pub const CLAUDE_OFFICIAL_MARKETPLACE_ID: &str = "claude-plugins-official";
pub const INLINE_MARKETPLACE: &str = "inline";
pub const INSTALLED_PLUGINS_FILE: &str = "installed_plugins.json";
pub const KNOWN_MARKETPLACES_FILE: &str = "known_marketplaces.json";
pub const MARKETPLACE_FILE: &str = "marketplace.json";
pub const LEGACY_CUA_PLUGIN_ID: &str = "zcode-cua@zcode-plugins-official";
pub const CANONICAL_CUA_PLUGIN_ID: &str = "computer-use@zcode-plugins-official";
pub const VISUALIZE_PLUGIN_ID: &str = "visualize@zcode-plugins-official";
pub const VISUALIZE_MIGRATION_KEY: &str = "visualizeDefaultOffMigrated";

/// Built-in official plugins that are enabled unless the user disables them.
/// Kept in sync with `witcode_assets::util::DEFAULT_ENABLED_OFFICIAL_PLUGIN_IDS`
/// (the host asset services use the same default policy for skills/commands/agents).
pub const DEFAULT_ENABLED_OFFICIAL_PLUGIN_IDS: &[&str] = &[
    "browser-use@zcode-plugins-official",
    "image-search@zcode-plugins-official",
    "documents@zcode-plugins-official",
    "pdf@zcode-plugins-official",
    "presentations@zcode-plugins-official",
    "spreadsheets@zcode-plugins-official",
    "node-repl-host@zcode-plugins-official",
    "skill-creator@zcode-plugins-official",
    "plugin-creator@zcode-plugins-official",
    "zcode-guide@zcode-plugins-official",
    "zcode-site@zcode-plugins-official",
];

pub fn is_default_enabled_official_plugin(id: &str) -> bool {
    DEFAULT_ENABLED_OFFICIAL_PLUGIN_IDS.contains(&id)
}

fn is_transient_official_cache_entry(name: &str) -> bool {
    name.starts_with('.')
        || name.contains(".backup")
        || name.contains(".seed-lock")
        || name.contains(".tmp-")
}

fn official_natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    fn parts(value: &str) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        let mut current = String::new();
        let mut digits = false;
        for ch in value.chars() {
            let is_digit = ch.is_ascii_digit();
            if !current.is_empty() && is_digit != digits {
                out.push((digits, std::mem::take(&mut current)));
            }
            digits = is_digit;
            current.push(ch);
        }
        if !current.is_empty() {
            out.push((digits, current));
        }
        out
    }
    let left_parts = parts(left);
    let right_parts = parts(right);
    for ((left_digits, left_part), (right_digits, right_part)) in
        left_parts.iter().zip(right_parts.iter())
    {
        let ordering = match (*left_digits, *right_digits) {
            (true, true) => left_part
                .parse::<u128>()
                .unwrap_or(0)
                .cmp(&right_part.parse::<u128>().unwrap_or(0)),
            (false, false) => left_part
                .to_ascii_lowercase()
                .cmp(&right_part.to_ascii_lowercase()),
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
        };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    left_parts.len().cmp(&right_parts.len())
}

/// Scans `<plugins>/cache/zcode-plugins-official/<name>/<version>/` and returns
/// the newest valid version root per official plugin (numeric-aware ordering,
/// transient entries ignored, symlinks refused via `DirEntry::file_type`).
/// The returned list is sorted by plugin name for deterministic discovery.
pub fn scan_official_plugin_cache_roots(cache_root: &Path) -> Vec<PathBuf> {
    let official_root = cache_root.join(OFFICIAL_MARKETPLACE_ID);
    let Ok(plugin_entries) = fs::read_dir(&official_root) else {
        return Vec::new();
    };
    let mut plugin_names: Vec<String> = plugin_entries
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            if !kind.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_transient_official_cache_entry(&name) {
                return None;
            }
            Some(name)
        })
        .collect();
    plugin_names.sort();

    let mut roots = Vec::new();
    for name in plugin_names {
        let plugin_dir = official_root.join(&name);
        let Ok(version_entries) = fs::read_dir(&plugin_dir) else {
            continue;
        };
        let mut versions: Vec<String> = version_entries
            .flatten()
            .filter_map(|entry| {
                let kind = entry.file_type().ok()?;
                if !kind.is_dir() {
                    return None;
                }
                let version = entry.file_name().to_string_lossy().into_owned();
                if is_transient_official_cache_entry(&version) {
                    return None;
                }
                Some(version)
            })
            .collect();
        versions.sort_by(|left, right| official_natural_cmp(left, right).reverse());
        for version in versions {
            let candidate = normalize_lexical(&plugin_dir.join(&version));
            if !crate::util::path_is_inside(&official_root, &candidate) {
                continue;
            }
            match read_plugin_manifest(&candidate) {
                Ok((_, parsed)) if parsed.name == name => {
                    roots.push(candidate);
                    break;
                }
                _ => continue,
            }
        }
    }
    roots
}

pub fn is_official_marketplace_id(id: &str) -> bool {
    id == OFFICIAL_MARKETPLACE_ID || id == CLAUDE_OFFICIAL_MARKETPLACE_ID
}

/// Canonicalizes legacy plugin ids.
pub fn canonical_plugin_id(id: &str) -> String {
    if id == LEGACY_CUA_PLUGIN_ID {
        CANONICAL_CUA_PLUGIN_ID.to_owned()
    } else {
        id.to_owned()
    }
}

/// Normalizes a workspace root for persistence keys (Windows paths are case-insensitive).
pub fn normalize_workspace_key(path: &str) -> String {
    let normalized = normalize_lexical(Path::new(path));
    let text = normalized.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_end_matches('/');
    let trimmed = if trimmed.is_empty() { "/" } else { trimmed };
    if cfg!(windows) {
        trimmed.to_lowercase()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Debug, Clone)]
pub struct DirCandidate {
    pub path: PathBuf,
    pub source_scope: String,
}

#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    pub enabled: bool,
    pub dirs: Vec<DirCandidate>,
    pub workspace_dirs: Vec<String>,
    pub enabled_plugins: BTreeMap<String, bool>,
    pub enabled_sources: BTreeMap<String, String>,
    pub options: BTreeMap<String, BTreeMap<String, Json>>,
    pub option_sources: BTreeMap<String, BTreeMap<String, String>>,
    pub suppressed_builtins: Vec<String>,
    pub extra_known_marketplaces: BTreeMap<String, Json>,
}

#[derive(Debug, Clone, Default)]
pub struct SecretsFile {
    pub user: BTreeMap<String, BTreeMap<String, Json>>,
    pub workspaces: BTreeMap<String, BTreeMap<String, BTreeMap<String, Json>>>,
}

#[derive(Debug, Clone)]
pub struct InstalledRecord {
    pub id: String,
    pub name: String,
    pub marketplace: String,
    pub version: String,
    pub install_path: String,
    pub installed_at: String,
    pub scope: String,
    pub source: Option<Json>,
}

impl InstalledRecord {
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("id".to_owned(), Json::String(self.id.clone()));
        map.insert("name".to_owned(), Json::String(self.name.clone()));
        map.insert(
            "marketplace".to_owned(),
            Json::String(self.marketplace.clone()),
        );
        map.insert("version".to_owned(), Json::String(self.version.clone()));
        map.insert(
            "installPath".to_owned(),
            Json::String(self.install_path.clone()),
        );
        map.insert(
            "installedAt".to_owned(),
            Json::String(self.installed_at.clone()),
        );
        map.insert("scope".to_owned(), Json::String(self.scope.clone()));
        if let Some(source) = &self.source {
            map.insert("source".to_owned(), source.clone());
        }
        Json::Object(map)
    }

    pub fn from_json(value: &Json, fallback_id: Option<&str>) -> Option<Self> {
        let object = value.as_object()?;
        let id = object
            .get("id")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| fallback_id.map(ToOwned::to_owned))?;
        let name = object
            .get("name")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| id.split('@').next().unwrap_or(&id).to_owned());
        let marketplace = object
            .get("marketplace")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| id.split('@').nth(1).unwrap_or("").to_owned());
        Some(Self {
            id,
            name,
            marketplace,
            version: object
                .get("version")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned(),
            install_path: object
                .get("installPath")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned(),
            installed_at: object
                .get("installedAt")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned(),
            scope: object
                .get("scope")
                .and_then(Json::as_str)
                .unwrap_or("user")
                .to_owned(),
            source: object.get("source").cloned(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct PluginMetadata {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub enabled: bool,
    pub source: String,
    pub marketplace: String,
    pub author: Option<String>,
    pub author_url: Option<String>,
    pub homepage: Option<String>,
    pub skill_count: usize,
    pub skill_root_count: usize,
    pub command_root_count: usize,
    pub components: Vec<Json>,
    pub declared_mcp_server_names: Vec<String>,
    pub mcp_server_names: Vec<String>,
    pub hook_details: Vec<Json>,
    pub root_path: String,
    pub manifest_path: String,
    pub manifest: Json,
    pub data_path: String,
    pub user_config: Option<Json>,
    pub configured_options: BTreeMap<String, Json>,
    pub package_status: Option<String>,
    pub root_source: Option<String>,
    pub enabled_source: Option<String>,
    pub option_sources: BTreeMap<String, String>,
    pub workspace_trust: Option<Json>,
}

impl PluginMetadata {
    /// Projection matching upstream `WitCodePluginInfo`.
    pub fn to_info_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("id".to_owned(), Json::String(self.id.clone()));
        map.insert("name".to_owned(), Json::String(self.name.clone()));
        if let Some(description) = &self.description {
            map.insert("description".to_owned(), Json::String(description.clone()));
        }
        if let Some(version) = &self.version {
            map.insert("version".to_owned(), Json::String(version.clone()));
        }
        map.insert("enabled".to_owned(), Json::Bool(self.enabled));
        map.insert("source".to_owned(), Json::String(self.source.clone()));
        map.insert(
            "marketplace".to_owned(),
            Json::String(self.marketplace.clone()),
        );
        if let Some(author) = &self.author {
            map.insert("author".to_owned(), Json::String(author.clone()));
        }
        if let Some(author_url) = &self.author_url {
            map.insert("authorUrl".to_owned(), Json::String(author_url.clone()));
        }
        if let Some(homepage) = &self.homepage {
            map.insert("homepage".to_owned(), Json::String(homepage.clone()));
        }
        map.insert("skillCount".to_owned(), json!(self.skill_count));
        map.insert("skillRootCount".to_owned(), json!(self.skill_root_count));
        map.insert(
            "commandRootCount".to_owned(),
            json!(self.command_root_count),
        );
        map.insert(
            "components".to_owned(),
            Json::Array(self.components.clone()),
        );
        map.insert(
            "declaredMcpServerNames".to_owned(),
            Json::Array(
                self.declared_mcp_server_names
                    .iter()
                    .map(|name| Json::String(name.clone()))
                    .collect(),
            ),
        );
        map.insert(
            "mcpServerNames".to_owned(),
            Json::Array(
                self.mcp_server_names
                    .iter()
                    .map(|name| Json::String(name.clone()))
                    .collect(),
            ),
        );
        map.insert(
            "hookDetails".to_owned(),
            Json::Array(self.hook_details.clone()),
        );
        map.insert("rootPath".to_owned(), Json::String(self.root_path.clone()));
        if self.package_status.is_none() {
            map.insert("dataPath".to_owned(), Json::String(self.data_path.clone()));
        }
        if let Some(user_config) = &self.user_config {
            map.insert("userConfig".to_owned(), user_config.clone());
        }
        let sensitive_keys: BTreeSet<String> = self
            .user_config
            .as_ref()
            .and_then(Json::as_object)
            .map(|config| {
                config
                    .iter()
                    .filter(|(_, value)| {
                        value.get("sensitive").and_then(Json::as_bool) == Some(true)
                    })
                    .map(|(key, _)| key.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut configured = Map::new();
        for (key, value) in &self.configured_options {
            if !sensitive_keys.contains(key) {
                configured.insert(key.clone(), value.clone());
            }
        }
        if !configured.is_empty() {
            map.insert("configuredOptions".to_owned(), Json::Object(configured));
        }
        if let Some(package_status) = &self.package_status {
            map.insert(
                "packageStatus".to_owned(),
                Json::String(package_status.clone()),
            );
        }
        if let Some(root_source) = &self.root_source {
            map.insert("rootSource".to_owned(), Json::String(root_source.clone()));
        }
        if let Some(enabled_source) = &self.enabled_source {
            map.insert(
                "enabledSource".to_owned(),
                Json::String(enabled_source.clone()),
            );
        }
        if !self.option_sources.is_empty() {
            let mut sources = Map::new();
            for (key, value) in &self.option_sources {
                sources.insert(key.clone(), Json::String(value.clone()));
            }
            map.insert("optionSources".to_owned(), Json::Object(sources));
        }
        if let Some(trust) = &self.workspace_trust {
            map.insert("workspaceTrust".to_owned(), trust.clone());
        }
        Json::Object(map)
    }
}

#[derive(Debug, Clone)]
pub struct ListPluginsOutcome {
    pub plugins: Vec<PluginMetadata>,
    pub diagnostics: Vec<Json>,
    pub config: EffectiveConfig,
}

#[derive(Debug)]
pub struct PluginStore {
    paths: WitcodePaths,
    lock: Mutex<()>,
    /// Monotonic revision of everything that can change plugin discovery, enablement or trust.
    /// Consumers (extension runtime) poll this to rebuild derived snapshots without polling files.
    revision: AtomicU64,
}

fn ensure_plugins_object(config: &mut Map<String, Json>) -> Map<String, Json> {
    let plugins = config
        .entry("plugins".to_owned())
        .or_insert_with(|| Json::Object(Map::new()));
    if !plugins.is_object() {
        *plugins = Json::Object(Map::new());
    }
    match plugins {
        Json::Object(map) => map.clone(),
        _ => Map::new(),
    }
}

fn set_plugins_object(config: &mut Map<String, Json>, plugins: Map<String, Json>) {
    config.insert("plugins".to_owned(), Json::Object(plugins));
}

fn as_object_map(value: Option<&Json>) -> Map<String, Json> {
    value.and_then(Json::as_object).cloned().unwrap_or_default()
}

fn path_string(path: &Path) -> String {
    normalize_lexical(path).to_string_lossy().into_owned()
}

impl PluginStore {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            lock: Mutex::new(()),
            revision: AtomicU64::new(0),
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    /// Current revision of plugin discovery / enablement / trust state.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    pub fn cli_storage_root(&self) -> PathBuf {
        self.paths.cli_storage_root()
    }

    pub fn storage_root(&self) -> PathBuf {
        self.paths.cli_plugins_dir()
    }

    pub fn config_path(&self) -> PathBuf {
        self.paths.cli_config_file()
    }

    pub fn secrets_path(&self) -> PathBuf {
        self.cli_storage_root().join("plugin-secrets.json")
    }

    pub fn workspace_config_path(&self, workspace: &str) -> PathBuf {
        Path::new(workspace).join(".witcode").join("config.json")
    }

    fn config_path_for_scope(&self, workspace: &str, scope: &str) -> PathBuf {
        if scope == "workspace" {
            self.workspace_config_path(workspace)
        } else {
            self.config_path()
        }
    }

    pub fn trust_store_path(&self) -> PathBuf {
        // Storage root for security records follows `storage.dir` when configured, defaulting
        // to the WitCode data root (`.witcode`).
        let storage_root = self
            .read_config_json(&self.config_path())
            .ok()
            .and_then(|config| {
                config
                    .get("storage")
                    .and_then(|storage| storage.get("dir"))
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|value| self.resolve_user_path(value))
            })
            .unwrap_or_else(|| self.paths.data_root_dir());
        storage_root
            .join("security")
            .join("workspace-plugin-trust-v1.json")
    }

    fn resolve_user_path(&self, value: &str) -> PathBuf {
        if let Some(rest) = value
            .strip_prefix("~/")
            .or_else(|| value.strip_prefix("~\\"))
        {
            return self.paths.os_home_dir().join(rest);
        }
        if value == "~" {
            return self.paths.os_home_dir();
        }
        if is_absolute_user_path(value) {
            normalize_lexical(Path::new(value))
        } else {
            normalize_lexical(&self.cli_storage_root().join(value))
        }
    }

    pub fn marketplace_dir(&self, id: &str) -> PathBuf {
        self.storage_root()
            .join("marketplaces")
            .join(sanitize_plugin_id(id))
    }

    pub fn marketplace_manifest_path(&self, id: &str) -> PathBuf {
        self.marketplace_dir(id).join(MARKETPLACE_FILE)
    }

    pub fn data_root(&self) -> PathBuf {
        self.storage_root().join("data")
    }

    pub fn plugin_data_dir(&self, id: &str) -> PathBuf {
        self.data_root().join(sanitize_plugin_id(id))
    }

    pub fn cache_root(&self) -> PathBuf {
        self.storage_root().join("cache")
    }

    pub fn plugin_cache_dir(&self, marketplace: &str, name: &str, version: &str) -> PathBuf {
        self.cache_root()
            .join(sanitize_plugin_id(marketplace))
            .join(sanitize_plugin_id(name))
            .join(sanitize_plugin_id(version))
    }

    pub fn known_marketplaces_path(&self) -> PathBuf {
        self.storage_root().join(KNOWN_MARKETPLACES_FILE)
    }

    pub fn installed_plugins_path(&self) -> PathBuf {
        self.storage_root().join(INSTALLED_PLUGINS_FILE)
    }

    // ── config.json ──────────────────────────────────────────────────────────

    pub fn read_config_json(&self, path: &Path) -> Result<Map<String, Json>, String> {
        match read_json_file(path) {
            Ok(Some(Json::Object(map))) => Ok(map),
            Ok(Some(_)) => Err(format!("Expected a JSON object in {}", path.display())),
            Ok(None) => Ok(Map::new()),
            Err(error) => Err(error),
        }
    }

    fn write_config_json(&self, path: &Path, config: &Map<String, Json>) -> Result<(), String> {
        write_json_atomic(path, &Json::Object(config.clone()))
    }

    fn read_raw_layer(&self, path: &Path) -> Result<Map<String, Json>, String> {
        let config = self.read_config_json(path)?;
        let plugins = as_object_map(config.get("plugins"));
        Ok(plugins)
    }

    fn layer_enabled(&self, plugins: &Map<String, Json>) -> bool {
        match plugins.get("enabled") {
            Some(Json::Bool(value)) => *value,
            _ => true,
        }
    }

    fn layer_dirs(&self, plugins: &Map<String, Json>, base_dir: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let Some(items) = plugins.get("dirs").and_then(Json::as_array) else {
            return dirs;
        };
        for item in items {
            let Some(raw) = item.as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            let expanded =
                if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
                    self.paths.os_home_dir().join(rest)
                } else if is_absolute_user_path(raw) {
                    PathBuf::from(raw)
                } else {
                    base_dir.join(raw)
                };
            dirs.push(normalize_lexical(&expanded));
        }
        dirs
    }

    fn layer_enabled_plugins(&self, plugins: &Map<String, Json>) -> BTreeMap<String, bool> {
        let mut out = BTreeMap::new();
        if let Some(Json::Object(map)) = plugins.get("enabledPlugins") {
            for (id, value) in map {
                if let Some(flag) = value.as_bool() {
                    out.insert(canonical_plugin_id(id), flag);
                }
            }
        }
        out
    }

    fn layer_options(
        &self,
        plugins: &Map<String, Json>,
    ) -> BTreeMap<String, BTreeMap<String, Json>> {
        let mut out = BTreeMap::new();
        if let Some(Json::Object(map)) = plugins.get("options") {
            for (id, value) in map {
                let mut options = BTreeMap::new();
                if let Json::Object(option_map) = value {
                    for (key, option_value) in option_map {
                        if matches!(
                            option_value,
                            Json::String(_) | Json::Number(_) | Json::Bool(_)
                        ) {
                            options.insert(key.clone(), option_value.clone());
                        }
                    }
                }
                if !options.is_empty() {
                    out.insert(canonical_plugin_id(id), options);
                }
            }
        }
        out
    }

    fn layer_suppressed(&self, plugins: &Map<String, Json>) -> Vec<String> {
        plugins
            .get("suppressedBuiltins")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Json::as_str)
                    .map(canonical_plugin_id)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn layer_extra_marketplaces(&self, plugins: &Map<String, Json>) -> BTreeMap<String, Json> {
        let mut out = BTreeMap::new();
        if let Some(Json::Object(map)) = plugins.get("extraKnownMarketplaces") {
            for (id, value) in map {
                let Some(object) = value.as_object() else {
                    continue;
                };
                if let Some(source) = object.get("source") {
                    out.insert(id.clone(), source.clone());
                }
            }
        }
        out
    }

    // ── plugin-secrets.json ──────────────────────────────────────────────────

    pub fn read_secrets(&self) -> SecretsFile {
        let path = self.secrets_path();
        let Some(raw) = read_json_file_backup_corrupt(&path) else {
            return SecretsFile::default();
        };
        let mut secrets = SecretsFile::default();
        if let Some(user) = raw.get("user").and_then(Json::as_object) {
            for (plugin_id, values) in user {
                let mut options = BTreeMap::new();
                if let Json::Object(map) = values {
                    for (key, value) in map {
                        if matches!(value, Json::String(_) | Json::Number(_) | Json::Bool(_)) {
                            options.insert(key.clone(), value.clone());
                        }
                    }
                }
                if !options.is_empty() {
                    secrets.user.insert(canonical_plugin_id(plugin_id), options);
                }
            }
        }
        if let Some(workspaces) = raw.get("workspaces").and_then(Json::as_object) {
            for (workspace_key, plugins) in workspaces {
                let Some(plugin_map) = plugins.as_object() else {
                    continue;
                };
                let mut per_workspace = BTreeMap::new();
                for (plugin_id, values) in plugin_map {
                    let mut options = BTreeMap::new();
                    if let Json::Object(map) = values {
                        for (key, value) in map {
                            if matches!(value, Json::String(_) | Json::Number(_) | Json::Bool(_)) {
                                options.insert(key.clone(), value.clone());
                            }
                        }
                    }
                    if !options.is_empty() {
                        per_workspace.insert(canonical_plugin_id(plugin_id), options);
                    }
                }
                if !per_workspace.is_empty() {
                    secrets
                        .workspaces
                        .insert(normalize_workspace_key(workspace_key), per_workspace);
                }
            }
        }
        secrets
    }

    pub fn write_secrets(&self, secrets: &SecretsFile) -> Result<(), String> {
        let mut user = Map::new();
        for (plugin_id, values) in &secrets.user {
            if values.is_empty() {
                continue;
            }
            let mut map = Map::new();
            for (key, value) in values {
                map.insert(key.clone(), value.clone());
            }
            user.insert(plugin_id.clone(), Json::Object(map));
        }
        let mut workspaces = Map::new();
        for (workspace_key, plugins) in &secrets.workspaces {
            let mut plugin_map = Map::new();
            for (plugin_id, values) in plugins {
                if values.is_empty() {
                    continue;
                }
                let mut map = Map::new();
                for (key, value) in values {
                    map.insert(key.clone(), value.clone());
                }
                plugin_map.insert(plugin_id.clone(), Json::Object(map));
            }
            if !plugin_map.is_empty() {
                workspaces.insert(workspace_key.clone(), Json::Object(plugin_map));
            }
        }
        if user.is_empty() && workspaces.is_empty() {
            let result = remove_file_if_exists(&self.secrets_path());
            if result.is_ok() {
                self.bump_revision();
            }
            return result;
        }
        let payload = json!({
            "version": 1,
            "user": Json::Object(user),
            "workspaces": Json::Object(workspaces),
        });
        let result = write_private_json_atomic(&self.secrets_path(), &payload);
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    // ── effective config ─────────────────────────────────────────────────────

    pub fn effective_config(
        &self,
        workspace: &str,
        config_scope: Option<&str>,
    ) -> Result<EffectiveConfig, String> {
        let user_path = self.config_path();
        let user_plugins = self.read_raw_layer(&user_path)?;
        let user_base = user_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.cli_storage_root());
        let mut config = EffectiveConfig {
            enabled: self.layer_enabled(&user_plugins),
            dirs: self
                .layer_dirs(&user_plugins, &user_base)
                .into_iter()
                .map(|path| DirCandidate {
                    path,
                    source_scope: "user".to_owned(),
                })
                .collect(),
            workspace_dirs: Vec::new(),
            enabled_plugins: BTreeMap::new(),
            enabled_sources: BTreeMap::new(),
            options: BTreeMap::new(),
            option_sources: BTreeMap::new(),
            suppressed_builtins: self.layer_suppressed(&user_plugins),
            extra_known_marketplaces: self.layer_extra_marketplaces(&user_plugins),
        };
        for (id, value) in self.layer_enabled_plugins(&user_plugins) {
            config.enabled_plugins.insert(id.clone(), value);
            config.enabled_sources.insert(id, "user".to_owned());
        }
        for (id, options) in self.layer_options(&user_plugins) {
            let entry = config.options.entry(id.clone()).or_default();
            let sources = config.option_sources.entry(id).or_default();
            for (key, value) in options {
                entry.insert(key.clone(), value);
                sources.insert(key, "user".to_owned());
            }
        }

        let include_workspace = config_scope != Some("user") && !workspace.trim().is_empty();
        if include_workspace {
            let workspace_path = self.workspace_config_path(workspace);
            if workspace_path.exists() {
                let workspace_plugins = self.read_raw_layer(&workspace_path)?;
                let base = Path::new(workspace);
                for path in self.layer_dirs(&workspace_plugins, base) {
                    config.workspace_dirs.push(path_string(&path));
                    config.dirs.push(DirCandidate {
                        path,
                        source_scope: "workspace".to_owned(),
                    });
                }
                // A project config may only disable plugin discovery, never silently force it on
                // when the user disabled plugins globally.
                if let Some(Json::Bool(false)) = workspace_plugins.get("enabled") {
                    config.enabled = false;
                }
                for (id, value) in self.layer_enabled_plugins(&workspace_plugins) {
                    config.enabled_plugins.insert(id.clone(), value);
                    config.enabled_sources.insert(id, "workspace".to_owned());
                }
                for (id, options) in self.layer_options(&workspace_plugins) {
                    let entry = config.options.entry(id.clone()).or_default();
                    let sources = config.option_sources.entry(id).or_default();
                    for (key, value) in options {
                        entry.insert(key.clone(), value);
                        sources.insert(key, "workspace".to_owned());
                    }
                }
                for id in self.layer_suppressed(&workspace_plugins) {
                    if !config.suppressed_builtins.contains(&id) {
                        config.suppressed_builtins.push(id);
                    }
                }
                for (id, source) in self.layer_extra_marketplaces(&workspace_plugins) {
                    config.extra_known_marketplaces.insert(id, source);
                }
            }
        }

        // Apply secrets: user-scope secrets always; workspace secrets for the current workspace.
        let secrets = self.read_secrets();
        for (plugin_id, values) in &secrets.user {
            let entry = config.options.entry(plugin_id.clone()).or_default();
            let sources = config.option_sources.entry(plugin_id.clone()).or_default();
            for (key, value) in values {
                entry.insert(key.clone(), value.clone());
                sources.insert(key.clone(), "user".to_owned());
            }
        }
        if include_workspace {
            let key = normalize_workspace_key(workspace);
            if let Some(per_plugin) = secrets.workspaces.get(&key) {
                for (plugin_id, values) in per_plugin {
                    let entry = config.options.entry(plugin_id.clone()).or_default();
                    let sources = config.option_sources.entry(plugin_id.clone()).or_default();
                    for (key, value) in values {
                        entry.insert(key.clone(), value.clone());
                        sources.insert(key.clone(), "workspace".to_owned());
                    }
                }
            }
        }
        Ok(config)
    }

    // ── generic config mutations ─────────────────────────────────────────────

    fn mutate_config_file(
        &self,
        path: &Path,
        update: impl FnOnce(&mut Map<String, Json>) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut config = self.read_config_json(path)?;
        let mut plugins = ensure_plugins_object(&mut config);
        update(&mut plugins)?;
        set_plugins_object(&mut config, plugins);
        self.write_config_json(path, &config)
    }

    fn enabled_map_mut(plugins: &mut Map<String, Json>) -> &mut Map<String, Json> {
        let value = plugins
            .entry("enabledPlugins".to_owned())
            .or_insert_with(|| Json::Object(Map::new()));
        if !value.is_object() {
            *value = Json::Object(Map::new());
        }
        match value {
            Json::Object(map) => map,
            _ => unreachable!(),
        }
    }

    fn options_map_mut(plugins: &mut Map<String, Json>) -> &mut Map<String, Json> {
        let value = plugins
            .entry("options".to_owned())
            .or_insert_with(|| Json::Object(Map::new()));
        if !value.is_object() {
            *value = Json::Object(Map::new());
        }
        match value {
            Json::Object(map) => map,
            _ => unreachable!(),
        }
    }

    fn remove_plugin_keys(plugins: &mut Map<String, Json>, id: &str, remove_options: bool) {
        let aliases = [canonical_plugin_id(id)];
        if let Json::Object(map) = plugins
            .entry("enabledPlugins".to_owned())
            .or_insert(Json::Object(Map::new()))
        {
            for alias in &aliases {
                map.remove(alias);
            }
            if map.is_empty() {
                plugins.remove("enabledPlugins");
            }
        }
        if remove_options {
            if let Json::Object(map) = plugins
                .entry("options".to_owned())
                .or_insert(Json::Object(Map::new()))
            {
                for alias in &aliases {
                    map.remove(alias);
                }
                if map.is_empty() {
                    plugins.remove("options");
                }
            }
        }
    }

    pub fn set_plugin_enabled_in_config(
        &self,
        workspace: &str,
        scope: &str,
        id: &str,
        enabled: bool,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let path = self.config_path_for_scope(workspace, scope);
        let canonical = canonical_plugin_id(id);
        let result = self.mutate_config_file(&path, |plugins| {
            let map = Self::enabled_map_mut(plugins);
            map.insert(canonical.clone(), Json::Bool(enabled));
            map.remove(LEGACY_CUA_PLUGIN_ID);
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn remove_plugin_enabled_in_config(
        &self,
        workspace: &str,
        scope: &str,
        id: &str,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let path = self.config_path_for_scope(workspace, scope);
        let canonical = canonical_plugin_id(id);
        let result = self.mutate_config_file(&path, |plugins| {
            Self::remove_plugin_keys(plugins, &canonical, false);
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn remove_plugin_from_config(
        &self,
        workspace: &str,
        scope: &str,
        id: &str,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let path = self.config_path_for_scope(workspace, scope);
        let canonical = canonical_plugin_id(id);
        let result = self.mutate_config_file(&path, |plugins| {
            Self::remove_plugin_keys(plugins, &canonical, true);
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn enable_plugins_by_default_in_config(
        &self,
        workspace: &str,
        scope: &str,
        ids: &[String],
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let path = self.config_path_for_scope(workspace, scope);
        let result = self.mutate_config_file(&path, |plugins| {
            let map = Self::enabled_map_mut(plugins);
            for id in ids {
                let canonical = canonical_plugin_id(id);
                map.entry(canonical).or_insert(Json::Bool(true));
            }
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn update_plugin_options_in_config(
        &self,
        workspace: &str,
        scope: &str,
        id: &str,
        values: &BTreeMap<String, Json>,
        clear_keys: &[String],
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        self.update_plugin_options_in_config_unlocked(workspace, scope, id, values, clear_keys)
    }

    /// Same as [`Self::update_plugin_options_in_config`] but expects the caller to already hold
    /// the store lock.
    fn update_plugin_options_in_config_unlocked(
        &self,
        workspace: &str,
        scope: &str,
        id: &str,
        values: &BTreeMap<String, Json>,
        clear_keys: &[String],
    ) -> Result<(), String> {
        let path = self.config_path_for_scope(workspace, scope);
        let canonical = canonical_plugin_id(id);
        let result = self.mutate_config_file(&path, |plugins| {
            let map = Self::options_map_mut(plugins);
            let key = canonical.clone();
            let entry = map.entry(key).or_insert_with(|| Json::Object(Map::new()));
            if !entry.is_object() {
                *entry = Json::Object(Map::new());
            }
            if let Json::Object(option_map) = entry {
                for clear in clear_keys {
                    option_map.remove(clear);
                }
                for (option_key, value) in values {
                    option_map.insert(option_key.clone(), value.clone());
                }
                if option_map.is_empty() {
                    map.remove(&canonical);
                }
            }
            if let Some(Json::Object(map_ref)) = plugins.get("options") {
                if map_ref.is_empty() {
                    plugins.remove("options");
                }
            }
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn remove_plugin_option_key_in_config(
        &self,
        workspace: &str,
        scope: &str,
        id: &str,
        key: &str,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let path = self.config_path_for_scope(workspace, scope);
        let canonical = canonical_plugin_id(id);
        let result = self.mutate_config_file(&path, |plugins| {
            let Some(Json::Object(map)) = plugins.get_mut("options") else {
                return Ok(());
            };
            let mut remove_plugin = false;
            if let Some(Json::Object(option_map)) = map.get_mut(&canonical) {
                option_map.remove(key);
                remove_plugin = option_map.is_empty();
            }
            if remove_plugin {
                map.remove(&canonical);
            }
            if map.is_empty() {
                plugins.remove("options");
            }
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn add_suppressed_builtin(&self, id: &str) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let canonical = canonical_plugin_id(id);
        let result = self.mutate_config_file(&self.config_path(), |plugins| {
            let entry = plugins
                .entry("suppressedBuiltins".to_owned())
                .or_insert_with(|| Json::Array(Vec::new()));
            if !entry.is_array() {
                *entry = Json::Array(Vec::new());
            }
            if let Json::Array(items) = entry {
                items.retain(|item| {
                    item.as_str().map(canonical_plugin_id).as_deref() != Some(canonical.as_str())
                });
                items.push(Json::String(canonical.clone()));
            }
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn remove_suppressed_builtin(&self, id: &str) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let canonical = canonical_plugin_id(id);
        let result = self.mutate_config_file(&self.config_path(), |plugins| {
            let Some(Json::Array(items)) = plugins.get_mut("suppressedBuiltins") else {
                return Ok(());
            };
            items.retain(|item| {
                item.as_str().map(canonical_plugin_id).as_deref() != Some(canonical.as_str())
            });
            if items.is_empty() {
                plugins.remove("suppressedBuiltins");
            }
            Ok(())
        });
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn suppressed_builtins(&self) -> Vec<String> {
        let user_plugins = self.read_raw_layer(&self.config_path()).unwrap_or_default();
        self.layer_suppressed(&user_plugins)
    }

    // ── installed_plugins.json / known_marketplaces.json ─────────────────────

    pub fn installed_records(&self) -> Result<Vec<InstalledRecord>, String> {
        let path = self.installed_plugins_path();
        let Some(raw) = read_json_file(&path)? else {
            return Ok(Vec::new());
        };
        let plugins_value = raw.get("plugins").cloned().unwrap_or(Json::Null);
        let mut records = Vec::new();
        match plugins_value {
            Json::Array(items) => {
                for item in items {
                    if let Some(record) = InstalledRecord::from_json(&item, None) {
                        records.push(record);
                    }
                }
            }
            Json::Object(map) => {
                for (id, value) in map {
                    let mut value = value;
                    if let Some(object) = value.as_object_mut() {
                        object
                            .entry("id".to_owned())
                            .or_insert_with(|| Json::String(id.clone()));
                    }
                    if let Some(record) = InstalledRecord::from_json(&value, Some(&id)) {
                        records.push(record);
                    }
                }
            }
            _ => {}
        }
        Ok(records)
    }

    pub fn save_installed_records(&self, records: &[InstalledRecord]) -> Result<(), String> {
        let payload = json!({
            "version": 1,
            "plugins": records.iter().map(InstalledRecord::to_json).collect::<Vec<_>>(),
        });
        let result = write_json_atomic(&self.installed_plugins_path(), &payload);
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    pub fn known_marketplaces(&self) -> Result<Vec<Json>, String> {
        let path = self.known_marketplaces_path();
        let Some(raw) = read_json_file(&path)? else {
            return Ok(Vec::new());
        };
        Ok(raw
            .get("marketplaces")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub fn save_known_marketplaces(&self, records: &[Json]) -> Result<(), String> {
        let payload = json!({ "version": 1, "marketplaces": records });
        write_json_atomic(&self.known_marketplaces_path(), &payload)
    }

    /// Seeds the built-in default marketplaces when missing. Returns the current records.
    pub fn ensure_default_marketplaces(&self) -> Result<Vec<Json>, String> {
        let _guard = self.lock.lock().unwrap();
        let mut records = self.known_marketplaces()?;
        let ids: BTreeSet<String> = records
            .iter()
            .filter_map(|record| record.get("id").and_then(Json::as_str))
            .map(ToOwned::to_owned)
            .collect();
        let now = iso8601_now();
        let mut changed = false;
        if !ids.contains(OFFICIAL_MARKETPLACE_ID) {
            records.insert(
                0,
                json!({
                    "id": OFFICIAL_MARKETPLACE_ID,
                    "name": OFFICIAL_MARKETPLACE_ID,
                    "source": {
                        "source": "url",
                        "url": "https://cdn-zcode.z.ai/zcode/official-plugin/marketplace.json",
                    },
                    "description": "Official WitCode plugins marketplace: built-in and community plugins for WitCode.",
                    "addedAt": now,
                    "lastUpdated": now,
                    "pluginCount": 0,
                }),
            );
            changed = true;
        }
        if !ids.contains(CLAUDE_OFFICIAL_MARKETPLACE_ID) {
            records.push(json!({
                "id": CLAUDE_OFFICIAL_MARKETPLACE_ID,
                "name": CLAUDE_OFFICIAL_MARKETPLACE_ID,
                "source": {
                    "source": "github",
                    "repo": "anthropics/claude-plugins-official",
                },
                "description": "Directory of popular Claude Code extensions including development tools, productivity plugins, and MCP integrations",
                "addedAt": now,
                "lastUpdated": now,
                "pluginCount": 0,
            }));
            changed = true;
        }
        if changed {
            self.save_known_marketplaces(&records)?;
        }
        Ok(records)
    }

    pub fn upsert_known_marketplace(&self, record: Json) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let id = record
            .get("id")
            .and_then(Json::as_str)
            .ok_or_else(|| "Marketplace record is missing id".to_owned())?
            .to_owned();
        let mut records = self.known_marketplaces()?;
        let existing_added_at = records
            .iter()
            .find(|candidate| candidate.get("id").and_then(Json::as_str) == Some(id.as_str()))
            .and_then(|candidate| candidate.get("addedAt").cloned());
        let mut record = record;
        if let (Some(added_at), Some(object)) = (existing_added_at, record.as_object_mut()) {
            object.insert("addedAt".to_owned(), added_at);
        }
        records.retain(|candidate| candidate.get("id").and_then(Json::as_str) != Some(id.as_str()));
        records.push(record);
        self.save_known_marketplaces(&records)
    }

    pub fn record_marketplace_refresh_failure(
        &self,
        id: &str,
        code: &str,
        message: &str,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let mut records = self.known_marketplaces()?;
        let mut found = false;
        for record in &mut records {
            if record.get("id").and_then(Json::as_str) == Some(id) {
                if let Some(object) = record.as_object_mut() {
                    object.insert(
                        "lastRefreshFailure".to_owned(),
                        json!({
                            "code": code,
                            "failedAt": iso8601_now(),
                            "message": message,
                        }),
                    );
                }
                found = true;
            }
        }
        if found {
            self.save_known_marketplaces(&records)?;
        }
        Ok(())
    }

    pub fn save_marketplace_manifest(&self, id: &str, manifest: &Json) -> Result<(), String> {
        let path = self.marketplace_manifest_path(id);
        write_json_atomic(&path, manifest)
    }

    pub fn load_marketplace_manifest(&self, id: &str) -> Result<Option<Json>, String> {
        read_json_file(&self.marketplace_manifest_path(id))
    }

    // ── workspace plugin trust ───────────────────────────────────────────────

    fn read_trust_records(&self) -> Vec<Json> {
        let path = self.trust_store_path();
        let Some(raw) = read_json_file_backup_corrupt(&path) else {
            return Vec::new();
        };
        raw.get("records")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default()
    }

    fn write_trust_records(&self, records: &[Json]) -> Result<(), String> {
        let payload = json!({
            "schemaVersion": 1,
            "records": records,
        });
        let result = write_private_json_atomic(&self.trust_store_path(), &payload);
        if result.is_ok() {
            self.bump_revision();
        }
        result
    }

    fn trust_identity(workspace: &str, workspace_identity: Option<&str>) -> String {
        match workspace_identity
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(identity) => identity.to_owned(),
            None => normalize_workspace_key(workspace),
        }
    }

    fn declaration_paths(
        root: &Path,
        manifest_path: &Path,
        manifest: &Json,
    ) -> Vec<(String, PathBuf)> {
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        let mut push = |relative: &str, path: PathBuf| {
            if !entries.iter().any(|(existing, _)| existing == relative) {
                entries.push((relative.to_owned(), path));
            }
        };
        let relative_manifest = manifest_path
            .strip_prefix(root)
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| manifest_path.to_string_lossy().into_owned());
        push(&relative_manifest, manifest_path.to_path_buf());
        push("hooks/hooks.json", root.join("hooks").join("hooks.json"));
        push(".mcp.json", root.join(".mcp.json"));
        fn collect_referenced(root: &Path, value: &Json, entries: &mut Vec<(String, PathBuf)>) {
            match value {
                Json::String(path_text) => {
                    if let Some(resolved) = resolve_inside(root, path_text) {
                        let relative = resolved
                            .strip_prefix(normalize_lexical(root))
                            .map(|path| path.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_else(|_| path_text.clone());
                        if !entries.iter().any(|(existing, _)| existing == &relative) {
                            entries.push((relative, resolved));
                        }
                    }
                }
                Json::Array(items) => {
                    for item in items {
                        collect_referenced(root, item, entries);
                    }
                }
                _ => {}
            }
        }
        for key in ["hooks", "mcpServers"] {
            if let Some(value) = manifest.get(key) {
                collect_referenced(root, value, &mut entries);
            }
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    fn compute_declaration_digest(
        root: &Path,
        plugin_root_key: &str,
        manifest_path: &Path,
        manifest: &Json,
    ) -> String {
        let files: Vec<Json> = Self::declaration_paths(root, manifest_path, manifest)
            .into_iter()
            .map(|(relative, path)| {
                let text = read_text_if_exists(&path).map(|text| text.replace("\r\n", "\n"));
                json!({
                    "path": relative,
                    "text": text,
                })
            })
            .collect();
        // Byte-compatible with upstream `JSON.stringify({ version, pluginRoot, files })`: serde_json
        // sorts object keys, so the top-level envelope is serialized in the upstream key order.
        let files_json = serde_json::to_string(&files).unwrap_or_else(|_| "[]".to_owned());
        let payload = format!(
            "{{\"version\":1,\"pluginRoot\":{},\"files\":{}}}",
            serde_json::to_string(plugin_root_key).unwrap_or_else(|_| "\"\"".to_owned()),
            files_json,
        );
        sha256_hex(payload.as_bytes())
    }

    fn workspace_root_path(workspace: &str) -> PathBuf {
        normalize_lexical(Path::new(workspace))
    }

    fn plugin_root_key(workspace_root: &Path, root: &Path) -> String {
        let normalized_root = normalize_lexical(root);
        let normalized_workspace = normalize_lexical(workspace_root);
        match normalized_root.strip_prefix(&normalized_workspace) {
            Ok(relative) => {
                let text = relative.to_string_lossy().replace('\\', "/");
                if text.is_empty() {
                    ".".to_owned()
                } else {
                    text
                }
            }
            Err(_) => normalized_root.to_string_lossy().replace('\\', "/"),
        }
    }

    fn inspect_workspace_plugin_root(
        workspace_root: &Path,
        root: &Path,
    ) -> Option<(String, String)> {
        let (manifest_path, parsed) = read_plugin_manifest(root).ok()?;
        let plugin_root_key = Self::plugin_root_key(workspace_root, root);
        let digest =
            Self::compute_declaration_digest(root, &plugin_root_key, &manifest_path, &parsed.raw);
        Some((plugin_root_key, digest))
    }

    fn workspace_trust_for(
        &self,
        workspace_root: &Path,
        root: &Path,
        identity: &str,
    ) -> Option<Json> {
        let (plugin_root_key, digest) = Self::inspect_workspace_plugin_root(workspace_root, root)?;
        let trusted = self.read_trust_records().iter().any(|record| {
            record.get("workspaceIdentity").and_then(Json::as_str) == Some(identity)
                && record.get("pluginRoot").and_then(Json::as_str) == Some(plugin_root_key.as_str())
                && record.get("declarationDigest").and_then(Json::as_str) == Some(digest.as_str())
        });
        Some(json!({
            "state": if trusted { "trusted" } else { "pending" },
            "pluginRoot": plugin_root_key,
            "declarationDigest": digest,
        }))
    }

    /// Implements `setWorkspacePluginTrust`.
    pub fn set_workspace_plugin_trust(
        &self,
        workspace: &str,
        workspace_identity: Option<&str>,
        plugin_root: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> Result<Json, String> {
        let _guard = self.lock.lock().unwrap();
        let workspace_root = Self::workspace_root_path(workspace);
        let identity = Self::trust_identity(workspace, workspace_identity);
        if trusted {
            // The plugin root must be a workspace-relative directory and its current declaration
            // digest must match what the caller reviewed.
            let Some(resolved_root) = resolve_inside(&workspace_root, plugin_root) else {
                return Ok(json!({
                    "accepted": false,
                    "reasonCode": "workspace_plugin_declaration_changed",
                }));
            };
            if !resolved_root.is_dir() {
                return Ok(json!({
                    "accepted": false,
                    "reasonCode": "workspace_plugin_declaration_changed",
                }));
            }
            let Some((computed_key, digest)) =
                Self::inspect_workspace_plugin_root(&workspace_root, &resolved_root)
            else {
                return Ok(json!({
                    "accepted": false,
                    "reasonCode": "workspace_plugin_trust_unavailable",
                }));
            };
            if computed_key != plugin_root || digest != declaration_digest {
                return Ok(json!({
                    "accepted": false,
                    "reasonCode": "workspace_plugin_declaration_changed",
                }));
            }
            let mut records = self.read_trust_records();
            records.retain(|record| {
                !(record.get("workspaceIdentity").and_then(Json::as_str) == Some(identity.as_str())
                    && record.get("pluginRoot").and_then(Json::as_str) == Some(plugin_root))
            });
            records.push(json!({
                "workspaceIdentity": identity,
                "pluginRoot": plugin_root,
                "declarationDigest": declaration_digest,
                "grantedAt": iso8601_now(),
            }));
            self.write_trust_records(&records)?;
        } else {
            let mut records = self.read_trust_records();
            let before = records.len();
            records.retain(|record| {
                !(record.get("workspaceIdentity").and_then(Json::as_str) == Some(identity.as_str())
                    && record.get("pluginRoot").and_then(Json::as_str) == Some(plugin_root))
            });
            if records.len() != before {
                self.write_trust_records(&records)?;
            }
        }
        Ok(json!({ "accepted": true }))
    }

    // ── plugin discovery ─────────────────────────────────────────────────────

    pub fn list_plugins(
        &self,
        workspace: &str,
        config_scope: Option<&str>,
    ) -> Result<ListPluginsOutcome, String> {
        let config = self.effective_config(workspace, config_scope)?;
        let mut diagnostics: Vec<Json> = Vec::new();
        let mut plugins: Vec<PluginMetadata> = Vec::new();
        if !config.enabled {
            return Ok(ListPluginsOutcome {
                plugins,
                diagnostics,
                config,
            });
        }
        let workspace_root = Self::workspace_root_path(workspace);
        let trust_identity = Self::trust_identity(workspace, None);

        enum Candidate {
            Inline {
                root: PathBuf,
                root_source: String,
                workspace_trust: Option<(Json, bool)>,
            },
            Cache {
                root: PathBuf,
                marketplace: String,
            },
            /// Built-in/official plugin materialized in the official cache directory.
            /// Source is reported as `"official"` (not installed from a marketplace
            /// record), and the default-enabled policy follows
            /// [`DEFAULT_ENABLED_OFFICIAL_PLUGIN_IDS`].
            Official {
                root: PathBuf,
            },
        }

        let mut candidates: Vec<Candidate> = Vec::new();
        let mut seen_roots: BTreeSet<String> = BTreeSet::new();
        for dir in &config.dirs {
            let root = normalize_lexical(&dir.path);
            let key = root.to_string_lossy().to_string();
            if !seen_roots.insert(key) {
                continue;
            }
            let workspace_trust = if dir.source_scope == "workspace" {
                let trust = self.workspace_trust_for(&workspace_root, &root, &trust_identity);
                match trust {
                    Some(info) => {
                        let trusted = info.get("state").and_then(Json::as_str) == Some("trusted");
                        Some((info, trusted))
                    }
                    None => {
                        diagnostics.push(json!({
                            "code": "plugin_manifest_not_found",
                            "message": format!("Plugin manifest not found: {}", root.display()),
                            "path": root.to_string_lossy(),
                            "severity": "error",
                        }));
                        continue;
                    }
                }
            } else {
                None
            };
            candidates.push(Candidate::Inline {
                root,
                root_source: dir.source_scope.clone(),
                workspace_trust,
            });
        }
        for record in self.installed_records()? {
            if record.install_path.is_empty() {
                continue;
            }
            let root = normalize_lexical(Path::new(&record.install_path));
            // Installed plugin roots must live inside the plugin cache directory.
            if !crate::util::path_is_inside(&self.cache_root(), &root) {
                diagnostics.push(json!({
                    "code": "plugin_root_not_found",
                    "message": format!("Installed plugin root is outside the plugin cache: {}", record.install_path),
                    "pluginId": record.id,
                    "severity": "warning",
                }));
                continue;
            }
            candidates.push(Candidate::Cache {
                root,
                marketplace: record.marketplace.clone(),
            });
        }
        for root in scan_official_plugin_cache_roots(&self.cache_root()) {
            candidates.push(Candidate::Official { root });
        }

        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        let mut all_diagnostics: Vec<Json> = diagnostics.clone();
        for candidate in candidates {
            let (root, marketplace, source, default_enabled, root_source, workspace_trust_json) =
                match candidate {
                    Candidate::Inline {
                        root,
                        root_source,
                        workspace_trust,
                    } => {
                        let trusted = workspace_trust
                            .as_ref()
                            .map(|(_, trusted)| *trusted)
                            .unwrap_or(true);
                        let trust_json = workspace_trust.as_ref().map(|(info, _)| info.clone());
                        (
                            root,
                            INLINE_MARKETPLACE.to_owned(),
                            "inline".to_owned(),
                            trusted,
                            Some(root_source),
                            trust_json,
                        )
                    }
                    Candidate::Cache { root, marketplace } => {
                        (root, marketplace, "cache".to_owned(), false, None, None)
                    }
                    Candidate::Official { root } => (
                        root,
                        OFFICIAL_MARKETPLACE_ID.to_owned(),
                        "official".to_owned(),
                        false,
                        None,
                        None,
                    ),
                };
            if !is_dir(&root) {
                // Pending workspace plugins whose directory is gone still surface diagnostics.
                all_diagnostics.push(json!({
                    "code": "plugin_root_not_found",
                    "message": format!("Plugin root does not exist: {}", root.display()),
                    "path": root.to_string_lossy(),
                    "severity": "warning",
                }));
                continue;
            }
            let (manifest_path, parsed) = match read_plugin_manifest(&root) {
                Ok(found) => found,
                Err(error) => {
                    let code = if error.starts_with("Plugin manifest not found") {
                        "plugin_manifest_not_found"
                    } else {
                        "plugin_manifest_invalid"
                    };
                    all_diagnostics.push(json!({
                        "code": code,
                        "message": error,
                        "path": root.to_string_lossy(),
                        "severity": "error",
                    }));
                    continue;
                }
            };
            let id = format!("{}@{}", parsed.name, marketplace);
            if !seen_ids.insert(id.clone()) {
                // Official cache copies are fallback sources: when an installed
                // plugin record already owns the same id the official copy is
                // silently skipped instead of producing a duplicate warning.
                if source != "official" {
                    all_diagnostics.push(json!({
                        "code": "plugin_duplicate_id",
                        "message": format!("Duplicate plugin ignored: {id}"),
                        "path": root.to_string_lossy(),
                        "pluginId": id,
                        "severity": "warning",
                    }));
                }
                continue;
            }
            if source == "official" && config.suppressed_builtins.contains(&id) {
                continue;
            }
            let default_enabled = if source == "official" {
                is_default_enabled_official_plugin(&id)
            } else {
                default_enabled
            };
            let pending = workspace_trust_json
                .as_ref()
                .map(|info| info.get("state").and_then(Json::as_str) == Some("pending"))
                .unwrap_or(false);
            let enabled = if pending {
                false
            } else {
                config
                    .enabled_plugins
                    .get(&id)
                    .copied()
                    .unwrap_or(default_enabled)
            };
            let enabled_source = if pending {
                None
            } else {
                config.enabled_sources.get(&id).cloned()
            };
            let configured_options = config.options.get(&id).cloned().unwrap_or_default();
            let option_sources = config.option_sources.get(&id).cloned().unwrap_or_default();
            let data_path = self.plugin_data_dir(&id);

            let (
                components,
                hook_details,
                declared_mcp,
                mcp_names,
                skill_count,
                skill_roots,
                command_roots,
            ) = if pending {
                (Vec::new(), Vec::new(), Vec::new(), Vec::new(), 0, 0, 0)
            } else {
                let mut scan_diagnostics = Vec::new();
                let scan = scan_plugin_components(&root, &parsed.raw, &mut scan_diagnostics);
                for diagnostic in &mut scan_diagnostics {
                    if let Some(object) = diagnostic.as_object_mut() {
                        object.entry("path".to_owned()).or_insert_with(|| {
                            Json::String(manifest_path.to_string_lossy().into_owned())
                        });
                        object
                            .entry("pluginId".to_owned())
                            .or_insert_with(|| Json::String(id.clone()));
                    }
                }
                all_diagnostics.extend(scan_diagnostics);
                let mcp_names = if enabled {
                    scan.declared_mcp_server_names
                        .iter()
                        .map(|server| format!("plugin:{}:{server}", parsed.name))
                        .collect()
                } else {
                    Vec::new()
                };
                let (skill_count, skill_roots, command_roots) = if enabled {
                    (
                        scan.skill_count,
                        scan.skill_root_count,
                        scan.command_root_count,
                    )
                } else {
                    (0, 0, 0)
                };
                (
                    scan.components,
                    scan.hook_details,
                    scan.declared_mcp_server_names,
                    mcp_names,
                    skill_count,
                    skill_roots,
                    command_roots,
                )
            };
            let user_config = parsed
                .raw
                .get("userConfig")
                .filter(|value| value.is_object())
                .cloned();
            plugins.push(PluginMetadata {
                id,
                name: parsed.name.clone(),
                description: parsed.description.clone(),
                version: parsed.version.clone(),
                enabled,
                source,
                marketplace,
                author: parsed.author.clone(),
                author_url: parsed.author_url.clone(),
                homepage: parsed.homepage.clone(),
                skill_count,
                skill_root_count: skill_roots,
                command_root_count: command_roots,
                components,
                declared_mcp_server_names: declared_mcp,
                mcp_server_names: mcp_names,
                hook_details,
                root_path: root.to_string_lossy().into_owned(),
                manifest_path: manifest_path.to_string_lossy().into_owned(),
                manifest: parsed.raw.clone(),
                data_path: data_path.to_string_lossy().into_owned(),
                user_config,
                configured_options,
                package_status: None,
                root_source,
                enabled_source,
                option_sources,
                workspace_trust: workspace_trust_json,
            });
        }

        // Missing configured plugins keep their configuration rows visible.
        let discovered: BTreeSet<String> = plugins.iter().map(|plugin| plugin.id.clone()).collect();
        let mut configured_ids: BTreeSet<String> = BTreeSet::new();
        configured_ids.extend(config.enabled_plugins.keys().cloned());
        configured_ids.extend(config.options.keys().cloned());
        for plugin_id in configured_ids {
            if discovered.contains(&plugin_id) {
                continue;
            }
            let Some(at) = plugin_id.rfind('@') else {
                continue;
            };
            if at == 0 || at + 1 >= plugin_id.len() {
                continue;
            }
            let name = plugin_id[..at].to_owned();
            let marketplace = plugin_id[at + 1..].to_owned();
            let enabled = config
                .enabled_plugins
                .get(&plugin_id)
                .copied()
                .unwrap_or(false);
            plugins.push(PluginMetadata {
                id: plugin_id.clone(),
                name,
                description: None,
                version: None,
                enabled,
                source: "missing".to_owned(),
                marketplace,
                author: None,
                author_url: None,
                homepage: None,
                skill_count: 0,
                skill_root_count: 0,
                command_root_count: 0,
                components: Vec::new(),
                declared_mcp_server_names: Vec::new(),
                mcp_server_names: Vec::new(),
                hook_details: Vec::new(),
                root_path: String::new(),
                manifest_path: String::new(),
                manifest: Json::Null,
                data_path: String::new(),
                user_config: None,
                configured_options: config.options.get(&plugin_id).cloned().unwrap_or_default(),
                package_status: Some("missing".to_owned()),
                root_source: None,
                enabled_source: config.enabled_sources.get(&plugin_id).cloned(),
                option_sources: config
                    .option_sources
                    .get(&plugin_id)
                    .cloned()
                    .unwrap_or_default(),
                workspace_trust: None,
            });
        }

        Ok(ListPluginsOutcome {
            plugins,
            diagnostics: all_diagnostics,
            config,
        })
    }

    /// Resolves a full plugin id or a unique bare plugin name.
    pub fn resolve_plugin_selector<'a>(
        plugins: &'a [PluginMetadata],
        selector: &str,
    ) -> Result<&'a PluginMetadata, String> {
        let canonical = canonical_plugin_id(selector);
        if let Some(found) = plugins.iter().find(|plugin| plugin.id == canonical) {
            return Ok(found);
        }
        let by_name: Vec<&PluginMetadata> = plugins
            .iter()
            .filter(|plugin| plugin.name == canonical)
            .collect();
        match by_name.len() {
            1 => Ok(by_name[0]),
            0 => Err(format!("Plugin not found: {selector}")),
            _ => Err(format!(
                "Plugin name is ambiguous, use full plugin id: {selector}"
            )),
        }
    }

    // ── configure / reset ────────────────────────────────────────────────────

    fn sensitive_keys(plugin: &PluginMetadata) -> BTreeSet<String> {
        plugin
            .user_config
            .as_ref()
            .and_then(Json::as_object)
            .map(|config| {
                config
                    .iter()
                    .filter(|(_, value)| {
                        value.get("sensitive").and_then(Json::as_bool) == Some(true)
                    })
                    .map(|(key, _)| key.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Applies `configurePlugin` rules (plain user keys go to config.json, sensitive keys and all
    /// workspace-scoped options go to the private secrets file).
    pub fn configure_plugin(
        &self,
        workspace: &str,
        plugin_selector: &str,
        scope: &str,
        options: &Map<String, Json>,
        clear_keys: &[String],
        dry_run: bool,
    ) -> Result<String, String> {
        let outcome = self.list_plugins(workspace, None)?;
        let plugin = Self::resolve_plugin_selector(&outcome.plugins, plugin_selector)?;
        let plugin_id = plugin.id.clone();
        let sensitive = Self::sensitive_keys(plugin);

        let mut scalars: BTreeMap<String, Json> = BTreeMap::new();
        let mut clears: BTreeSet<String> = clear_keys.iter().cloned().collect();
        for (key, value) in options {
            match value {
                Json::String(_) | Json::Number(_) | Json::Bool(_) => {
                    scalars.insert(key.clone(), value.clone());
                    clears.remove(key);
                }
                Json::Null => {
                    clears.insert(key.clone());
                }
                _ => {
                    // Non-scalar option values are ignored (upstream only persists scalars).
                }
            }
        }
        if dry_run {
            return Ok(plugin_id);
        }
        let _guard = self.lock.lock().unwrap();
        let workspace_key = normalize_workspace_key(workspace);
        if scope == "workspace" {
            let mut secrets = self.read_secrets();
            let mut changed = false;
            if !scalars.is_empty() || !clears.is_empty() {
                let per_plugin = secrets
                    .workspaces
                    .entry(workspace_key.clone())
                    .or_default()
                    .entry(plugin_id.clone())
                    .or_default();
                for key in &clears {
                    if per_plugin.remove(key).is_some() {
                        changed = true;
                    }
                }
                for (key, value) in &scalars {
                    if per_plugin.get(key) != Some(value) {
                        per_plugin.insert(key.clone(), value.clone());
                        changed = true;
                    }
                }
            }
            if changed {
                // Drop empty maps so the secrets file stays clean.
                if let Some(per_plugin) = secrets.workspaces.get_mut(&workspace_key) {
                    per_plugin.retain(|_, values| !values.is_empty());
                    if per_plugin.is_empty() {
                        secrets.workspaces.remove(&workspace_key);
                    }
                }
                self.write_secrets(&secrets)?;
            }
            return Ok(plugin_id);
        }

        let mut user_plain: BTreeMap<String, Json> = BTreeMap::new();
        let mut user_clears: Vec<String> = Vec::new();
        let mut secret_sets: BTreeMap<String, Json> = BTreeMap::new();
        let mut secret_clears: Vec<String> = Vec::new();
        for (key, value) in &scalars {
            if sensitive.contains(key) {
                secret_sets.insert(key.clone(), value.clone());
                user_clears.push(key.clone());
            } else {
                user_plain.insert(key.clone(), value.clone());
                secret_clears.push(key.clone());
            }
        }
        for key in &clears {
            if sensitive.contains(key) {
                secret_clears.push(key.clone());
            } else {
                user_clears.push(key.clone());
                secret_clears.push(key.clone());
            }
        }
        // Persist secrets first; a failure here leaves config.json untouched.
        let mut secrets = self.read_secrets();
        let mut secrets_changed = false;
        {
            let per_plugin = secrets.user.entry(plugin_id.clone()).or_default();
            for key in &secret_clears {
                if per_plugin.remove(key).is_some() {
                    secrets_changed = true;
                }
            }
            for (key, value) in &secret_sets {
                if per_plugin.get(key) != Some(value) {
                    per_plugin.insert(key.clone(), value.clone());
                    secrets_changed = true;
                }
            }
            if per_plugin.is_empty() {
                secrets.user.remove(&plugin_id);
            }
        }
        if secrets_changed {
            self.write_secrets(&secrets)?;
        }
        if !user_plain.is_empty() || !user_clears.is_empty() {
            self.update_plugin_options_in_config_unlocked(
                workspace,
                "user",
                &plugin_id,
                &user_plain,
                &user_clears,
            )?;
        }
        Ok(plugin_id)
    }

    /// Applies `resetPluginConfig`: workspace scope clears only the enabled override; user scope
    /// removes persisted enable/options/secrets for the plugin.
    pub fn reset_plugin_config(
        &self,
        workspace: &str,
        plugin_selector: &str,
        scope: &str,
    ) -> Result<String, String> {
        let outcome = self.list_plugins(workspace, None)?;
        let plugin = Self::resolve_plugin_selector(&outcome.plugins, plugin_selector)?;
        let plugin_id = plugin.id.clone();
        if scope == "workspace" {
            // Workspace reset only removes the enable override; options are a separate
            // configuration dimension and stay in the private workspace secrets file.
            self.remove_plugin_enabled_in_config(workspace, "workspace", &plugin_id)?;
            return Ok(plugin_id);
        }
        self.remove_plugin_from_config(workspace, "user", &plugin_id)?;
        let _guard = self.lock.lock().unwrap();
        let mut secrets = self.read_secrets();
        if secrets.user.remove(&plugin_id).is_some() {
            self.write_secrets(&secrets)?;
        }
        Ok(plugin_id)
    }

    /// Removes every persisted trace of an installed plugin from user config and secrets.
    pub fn clear_plugin_config_state(&self, workspace: &str, id: &str) -> Result<(), String> {
        self.remove_plugin_from_config(workspace, "user", id)?;
        let _guard = self.lock.lock().unwrap();
        let mut secrets = self.read_secrets();
        let mut changed = false;
        if secrets.user.remove(id).is_some() {
            changed = true;
        }
        for per_plugin in secrets.workspaces.values_mut() {
            if per_plugin.remove(id).is_some() {
                changed = true;
            }
        }
        secrets
            .workspaces
            .retain(|_, per_plugin| !per_plugin.is_empty());
        if changed {
            self.write_secrets(&secrets)?;
        }
        Ok(())
    }

    /// Removes a plugin data directory (used when uninstalling with cache removal).
    pub fn remove_plugin_data_dir(&self, id: &str) -> Result<(), String> {
        let dir = self.plugin_data_dir(id);
        if !crate::util::path_is_inside(&self.storage_root(), &dir) {
            return Err(format!(
                "Refusing to remove plugin data outside storage: {}",
                dir.display()
            ));
        }
        remove_dir_if_exists(&dir)
    }

    pub fn ensure_plugin_data_dir(&self, id: &str) -> Result<PathBuf, String> {
        let dir = self.plugin_data_dir(id);
        if !crate::util::path_is_inside(&self.storage_root(), &dir) {
            return Err(format!(
                "Refusing to create plugin data outside storage: {}",
                dir.display()
            ));
        }
        fs::create_dir_all(&dir)
            .map_err(|error| format!("Failed to create {}: {error}", dir.display()))?;
        Ok(dir)
    }
}
