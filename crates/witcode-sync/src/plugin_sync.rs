//! `plugin-sync` service (upstream `plugin-sync/*`, `data-sync/inlinePluginDataSync.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Number, Value as Json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use witcode_rpc::{Error, Value};
use witcode_storage::paths::WitcodePaths;

use crate::archive::{
    create_archive, extract_archive, ArchiveEntry, ArchiveKind, ExtractError, ExtractOptions,
    PLUGIN_SYNC_METADATA_ARCHIVE_PATH,
};
use crate::contract::{
    import_results_value, parse_import_items, parse_keys, DataSyncImportItem,
    DataSyncImportResultItem,
};
use crate::directory_content::{
    has_symlink_within, hash_directory_content, scan_directory_content,
};
use crate::error::{plain_error, SyncResult};
use crate::layout::{
    home_dir, required_string_field, user_witcode_cli_config_path, user_witcode_plugin_root,
};
use crate::util::{
    args_from_value, copy_dir_recursive_no_overwrite, exists_sync, is_absolute_any, is_path_within,
    js_json_stringify, json_to_bytes, json_to_value, locale_compare, lstat_exists,
    method_not_found, normalize_plugin_id_key, normalize_sync_relative_path, path_to_string,
    realpath_simplified, remove_dir_all_if_exists, required_object, resolve_path,
    resolve_sync_path_within, to_safe_directory_name, to_wire, update_json_object_file_result,
};

const INLINE_PLUGIN_MARKETPLACE: &str = "inline";
const PLUGIN_DATA_DIRECTORY: &str = "data";
const MARKETPLACE_SOURCE_ROOT_DIRECTORY: &str = "marketplace-sources";
const MIRRORED_MARKETPLACE_PLUGIN_ROOT: &str = "plugins";
pub const PLUGIN_DATA_SYNC_MAX_ITEM_BYTES: usize = 50 * 1024 * 1024;
const UNSAFE_PLUGIN_PATH_LABEL: &str = "unsafe plugin sync path";
const UNSAFE_ARCHIVE_PATH_LABEL: &str = "unsafe plugin archive path";
const UNSAFE_MARKETPLACE_SOURCE_PATH_LABEL: &str = "unsafe marketplace plugin source path";
const UNSAFE_MARKETPLACE_PLUGIN_ROOT_LABEL: &str = "unsafe marketplace pluginRoot";
const PLUGIN_MANIFEST_RELATIVE_PATHS: [&[&str]; 3] = [
    &[".witcode-plugin", "plugin.json"],
    &[".claude-plugin", "plugin.json"],
    &[".codex-plugin", "plugin.json"],
];

#[derive(Clone)]
pub struct PluginSyncOptions {
    pub paths: WitcodePaths,
    /// Defaults to [`PLUGIN_DATA_SYNC_MAX_ITEM_BYTES`] (50 MiB).
    pub max_item_bytes: Option<usize>,
}

impl PluginSyncOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            max_item_bytes: None,
        }
    }
}

/// Service backing the `plugin-sync` channel.
#[derive(Clone)]
pub struct PluginSyncService {
    paths: WitcodePaths,
    max_item_bytes: usize,
}

impl PluginSyncService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(PluginSyncOptions::new(paths))
    }

    pub fn with_options(options: PluginSyncOptions) -> Self {
        Self {
            paths: options.paths,
            max_item_bytes: options
                .max_item_bytes
                .unwrap_or(PLUGIN_DATA_SYNC_MAX_ITEM_BYTES),
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    fn home(&self) -> PathBuf {
        home_dir(&self.paths)
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "checkSyncWriteAccess" => self.check_sync_write_access(),
            "exportMarketplaceSourceArchive" => self.export_marketplace_source_archive(&args),
            "exportSyncItems" => self.export_sync_items(&args),
            "getSyncContentHashes" => self.get_sync_content_hashes(&args),
            "importMarketplaceSourceArchive" => self.import_marketplace_source_archive(&args),
            "importSyncItems" => self.import_sync_items(&args),
            "inspectMarketplaceSourceMirror" => self.inspect_marketplace_source_mirror(&args),
            "listSyncItems" => self.list_sync_items(),
            other => Err(method_not_found(other)),
        }
    }

    fn list_sync_items(&self) -> SyncResult<Value> {
        let home = self.home();
        let plugins = resolve_inline_plugins(&home)?;
        let mut items = Vec::with_capacity(plugins.list.len());
        for plugin in &plugins.list {
            items.push(list_item(plugin, self.max_item_bytes)?);
        }
        let mut result = Map::new();
        result.insert("items".to_owned(), Json::Array(items));
        result.insert("homeDir".to_owned(), Json::String(path_to_string(&home)));
        Ok(json_to_value(Json::Object(result)))
    }

    fn get_sync_content_hashes(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let keys = parse_keys(&params)?;
        let home = self.home();
        let plugins = resolve_inline_plugins(&home)?;
        let mut hashes = Map::new();
        for key in keys {
            let Some(plugin) = plugins.get(&key) else {
                continue;
            };
            if let Some(hash) = hash_plugin(plugin, self.max_item_bytes)? {
                hashes.insert(key, Json::String(hash));
            }
        }
        let mut result = Map::new();
        result.insert("hashes".to_owned(), Json::Object(hashes));
        Ok(json_to_value(Json::Object(result)))
    }

    fn check_sync_write_access(&self) -> SyncResult<Value> {
        let home = self.home();
        let config_path = user_witcode_cli_config_path(&home);
        let config_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.clone());
        let result = crate::write_access::check_remote_sync_directories_write_access(&[
            user_witcode_plugin_root(&home),
            config_dir,
        ]);
        to_wire(&result)
    }

    fn export_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let keys = parse_keys(&params)?;
        let home = self.home();
        let plugins = resolve_inline_plugins(&home)?;
        let mut selected: Vec<&ResolvedInlinePlugin> = Vec::with_capacity(keys.len());
        for key in &keys {
            let Some(plugin) = plugins.get(key) else {
                return Err(plain_error(format!("plugin sync item not found: {key}")));
            };
            let scan = scan_directory_content(&plugin.content_root, &[PLUGIN_DATA_DIRECTORY])?;
            if scan.total_bytes > self.max_item_bytes as u64 {
                return Err(plain_error(format!(
                    "plugin exceeds the size limit: {}/{}",
                    scan.total_bytes, self.max_item_bytes
                )));
            }
            if scan.contains_symlink {
                return Err(plain_error(format!(
                    "plugin contains a symbolic link: {key}"
                )));
            }
            selected.push(plugin);
        }
        let mut used_directory_names: HashSet<String> = HashSet::new();
        let mut items_info: Vec<(&ResolvedInlinePlugin, String)> =
            Vec::with_capacity(selected.len());
        for plugin in &selected {
            let base_name = plugin
                .content_root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| plugin.manifest.name.clone());
            let mut directory_name = to_safe_directory_name(&base_name);
            if used_directory_names.contains(&directory_name) {
                let hash = crate::util::sha256_text(&path_to_string(&plugin.content_root));
                directory_name =
                    to_safe_directory_name(&format!("{directory_name}-{}", &hash[..8]));
            }
            used_directory_names.insert(directory_name.clone());
            items_info.push((plugin, directory_name));
        }
        let mut entries: Vec<ArchiveEntry> = Vec::new();
        for (plugin, directory_name) in &items_info {
            let reader = std::fs::read_dir(&plugin.content_root)
                .map_err(|error| plain_error(error.to_string()))?;
            for entry in reader {
                let entry = entry.map_err(|error| plain_error(error.to_string()))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == PLUGIN_DATA_DIRECTORY {
                    continue;
                }
                entries.push(ArchiveEntry::source(
                    entry.path(),
                    format!("{directory_name}/{name}"),
                ));
            }
        }
        let mut metadata_plugins: Vec<Json> = Vec::with_capacity(items_info.len());
        for (plugin, directory_name) in &items_info {
            let mut item = Map::new();
            item.insert(
                "name".to_owned(),
                Json::String(plugin.manifest.name.clone()),
            );
            item.insert(
                "pluginId".to_owned(),
                Json::String(plugin.manifest.plugin_id.clone()),
            );
            item.insert(
                "directoryName".to_owned(),
                Json::String(directory_name.clone()),
            );
            metadata_plugins.push(Json::Object(item));
        }
        let mut metadata = Map::new();
        metadata.insert("plugins".to_owned(), Json::Array(metadata_plugins));
        let mut metadata_content = serde_json::to_string_pretty(&Json::Object(metadata))
            .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
        metadata_content.push('\n');
        entries.push(ArchiveEntry::content(
            PLUGIN_SYNC_METADATA_ARCHIVE_PATH,
            metadata_content.into_bytes(),
        ));
        let archive = create_archive(&entries, ArchiveKind::Plugin).map_err(plain_error)?;
        if archive.len() > self.max_item_bytes {
            return Err(plain_error(format!(
                "plugin sync archive exceeds limit: {}/{}",
                archive.len(),
                self.max_item_bytes
            )));
        }
        let mut item_values: Vec<Value> = Vec::with_capacity(items_info.len());
        for (plugin, directory_name) in &items_info {
            let mut item = Map::new();
            item.insert("key".to_owned(), Json::String(plugin.key.clone()));
            item.insert(
                "pluginId".to_owned(),
                Json::String(plugin.manifest.plugin_id.clone()),
            );
            item.insert(
                "directoryName".to_owned(),
                Json::String(directory_name.clone()),
            );
            item.insert("enabled".to_owned(), Json::Bool(plugin.enabled));
            item.insert(
                "options".to_owned(),
                Json::Object(pick_portable_plugin_options(
                    &plugin.options,
                    &plugin.manifest.user_config,
                )),
            );
            item_values.push(json_to_value(Json::Object(item)));
        }
        Ok(Value::Object(vec![
            ("archive".to_owned(), Value::Buffer(archive)),
            (
                "sourceHomeDir".to_owned(),
                Value::String(path_to_string(&home)),
            ),
            ("items".to_owned(), Value::Array(item_values)),
        ]))
    }

    fn import_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let items = parse_import_items(&params)?;
        let payload = match params.get("payload") {
            Some(Json::Object(map)) => map.clone(),
            Some(other) => {
                return Err(plain_error(format!(
                    "payload must be an object (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing payload")),
        };
        let archive = match payload.get("archive") {
            None | Some(Json::Null) => return Err(plain_error("Missing payload.archive")),
            Some(value) => json_to_bytes(value)?,
        };
        if archive.len() > self.max_item_bytes {
            return Err(plain_error(format!(
                "plugin sync archive exceeds limit: {}/{}",
                archive.len(),
                self.max_item_bytes
            )));
        }
        let payload_items = parse_payload_items(&payload)?;
        let payload_by_key: HashMap<String, PayloadPluginItem> = payload_items
            .into_iter()
            .map(|item| (item.key.clone(), item))
            .collect();
        let home = self.home();
        let target_root = user_witcode_plugin_root(&home);
        std::fs::create_dir_all(&target_root).map_err(|error| plain_error(error.to_string()))?;
        let temp_root = target_root.join(format!(".sync-tmp-{}", Uuid::new_v4()));
        let incoming_root = temp_root.join("incoming");
        let mut keep_temp_root = false;
        let outcome = (|| -> SyncResult<Value> {
            extract_archive(
                &archive,
                &incoming_root,
                ArchiveKind::Plugin,
                &ExtractOptions {
                    max_extracted_bytes: Some(self.max_item_bytes),
                },
            )
            .map_err(|error| match error {
                ExtractError::PluginLimit(message) | ExtractError::Invalid(message) => {
                    plain_error(message)
                }
                other => plain_error(other.to_string()),
            })?;
            let current = resolve_inline_plugins(&home)?;
            let mut results: Vec<Option<ImportResultWithCreated>> = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let payload_item = payload_by_key.get(&item.key);
                results.push(Some(import_one(
                    item,
                    payload_item,
                    &incoming_root,
                    &temp_root,
                    &target_root,
                    &current,
                    index,
                    &mut keep_temp_root,
                )?));
            }
            register_created_plugins(&mut results, &home)?;
            let final_results: Vec<DataSyncImportResultItem> = results
                .into_iter()
                .flatten()
                .map(|result| result.item)
                .collect();
            Ok(import_results_value(&final_results))
        })();
        if !keep_temp_root {
            let _ = std::fs::remove_dir_all(&temp_root);
        }
        outcome
    }

    fn export_marketplace_source_archive(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let marketplace_id =
            normalize_marketplace_id(&required_string_field(&params, "marketplaceId")?)?;
        let raw_plugin_names = require_string_array_field(&params, "pluginNames")?;
        let mut plugin_names: Vec<String> = Vec::new();
        for name in raw_plugin_names {
            let normalized = read_required_string(Some(&Json::String(name)), "plugin name")?;
            if !plugin_names.contains(&normalized) {
                plugin_names.push(normalized);
            }
        }
        if plugin_names.is_empty() {
            return Err(plain_error("missing marketplace plugin names"));
        }
        let source = match params.get("source") {
            Some(Json::Object(map)) => map,
            Some(other) => {
                return Err(plain_error(format!(
                    "source must be an object (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing source")),
        };
        let loaded = load_marketplace_source(source)?;
        if loaded.manifest.name != marketplace_id {
            return Err(plain_error(format!(
                "marketplace id mismatch: {} !== {}",
                loaded.manifest.name, marketplace_id
            )));
        }
        let closure =
            resolve_marketplace_plugin_closure(&loaded.manifest, &marketplace_id, &plugin_names)
                .map_err(closure_error_to_error)?;
        let mut mirror_entries: Vec<MarketplaceSourceMirrorEntry> =
            Vec::with_capacity(closure.len());
        for entry in &closure {
            mirror_entries.push(build_marketplace_source_mirror_entry(&loaded, entry)?);
        }
        let manifest_json = build_mirrored_marketplace_manifest(&loaded.manifest, &mirror_entries);
        let mut manifest_content = serde_json::to_string_pretty(&manifest_json)
            .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
        manifest_content.push('\n');
        let mut selected_bytes = manifest_content.len() as u64;
        for entry in &mirror_entries {
            if let Some(path) = &entry.mirrored_source_path {
                selected_bytes = selected_bytes.saturating_add(compute_recursive_size(path)?);
            }
        }
        if selected_bytes > self.max_item_bytes as u64 {
            return Err(plain_error(format!(
                "plugin marketplace source archive exceeds limit: {}/{}",
                selected_bytes, self.max_item_bytes
            )));
        }
        let mut fingerprints: Vec<Option<String>> = Vec::with_capacity(mirror_entries.len());
        for entry in &mirror_entries {
            match &entry.mirrored_source_path {
                Some(path) => fingerprints.push(Some(compute_recursive_content_fingerprint(path)?)),
                None => fingerprints.push(None),
            }
        }
        let directory_name = create_marketplace_source_directory_name(
            &marketplace_id,
            &manifest_content,
            &fingerprints,
        );
        let mut entries: Vec<ArchiveEntry> = Vec::new();
        entries.push(ArchiveEntry::content(
            format!("{directory_name}/marketplace.json"),
            manifest_content.into_bytes(),
        ));
        for entry in &mirror_entries {
            if let (Some(source_path), Some(relative)) = (
                &entry.mirrored_source_path,
                &entry.mirrored_source_relative_path,
            ) {
                entries.push(ArchiveEntry::source(
                    source_path.clone(),
                    format!("{directory_name}/{relative}"),
                ));
            }
        }
        let mut metadata_marketplaces = Map::new();
        metadata_marketplaces.insert(
            "marketplaceId".to_owned(),
            Json::String(marketplace_id.clone()),
        );
        metadata_marketplaces.insert(
            "directoryName".to_owned(),
            Json::String(directory_name.clone()),
        );
        let mut metadata = Map::new();
        metadata.insert("plugins".to_owned(), Json::Array(Vec::new()));
        metadata.insert(
            "marketplaceSources".to_owned(),
            Json::Array(vec![Json::Object(metadata_marketplaces)]),
        );
        let mut metadata_content = serde_json::to_string_pretty(&Json::Object(metadata))
            .map_err(|error| plain_error(format!("Unable to serialize JSON: {error}")))?;
        metadata_content.push('\n');
        entries.push(ArchiveEntry::content(
            PLUGIN_SYNC_METADATA_ARCHIVE_PATH,
            metadata_content.into_bytes(),
        ));
        let archive = create_archive(&entries, ArchiveKind::Plugin).map_err(plain_error)?;
        if archive.len() > self.max_item_bytes {
            return Err(plain_error(format!(
                "plugin marketplace source archive exceeds limit: {}/{}",
                archive.len(),
                self.max_item_bytes
            )));
        }
        let archive_bytes = archive.len();
        let plugin_names_json: Vec<Value> = closure
            .iter()
            .map(|entry| Value::String(entry.name.clone()))
            .collect();
        Ok(Value::Object(vec![
            ("archive".to_owned(), Value::Buffer(archive)),
            (
                "archiveBytes".to_owned(),
                json_to_value(Json::Number(Number::from(archive_bytes))),
            ),
            ("marketplaceId".to_owned(), Value::String(marketplace_id)),
            ("pluginNames".to_owned(), Value::Array(plugin_names_json)),
        ]))
    }

    fn inspect_marketplace_source_mirror(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let marketplace_id =
            normalize_marketplace_id(&required_string_field(&params, "marketplaceId")?)?;
        let plugin_names = require_string_array_field(&params, "pluginNames")?;
        let source = match params.get("source") {
            Some(Json::Object(map)) => map,
            Some(other) => {
                return Err(plain_error(format!(
                    "source must be an object (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing source")),
        };
        let loaded = load_marketplace_source(source)?;
        let mut blocked = Map::new();
        for plugin_name in plugin_names {
            let result = resolve_marketplace_plugin_closure(
                &loaded.manifest,
                &marketplace_id,
                std::slice::from_ref(&plugin_name),
            );
            if matches!(result, Err(ClosureError::Cross(_))) {
                blocked.insert(
                    plugin_name,
                    Json::String("cross-marketplace-dependency".to_owned()),
                );
            }
        }
        let mut result = Map::new();
        result.insert("blocked".to_owned(), Json::Object(blocked));
        Ok(json_to_value(Json::Object(result)))
    }

    fn import_marketplace_source_archive(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let overwrite = params.get("overwrite").map(js_truthy).unwrap_or(false);
        if overwrite {
            return Err(plain_error(
                "plugin marketplace source overwrite is not supported",
            ));
        }
        let archive = match params.get("archive") {
            None | Some(Json::Null) => return Err(plain_error("Missing archive")),
            Some(value) => json_to_bytes(value)?,
        };
        if archive.len() > self.max_item_bytes {
            return Err(plain_error(format!(
                "plugin marketplace source archive exceeds limit: {}/{}",
                archive.len(),
                self.max_item_bytes
            )));
        }
        let home = self.home();
        let temp_root = std::env::temp_dir().join(format!(
            "witcode-plugin-marketplace-source-{}",
            Uuid::new_v4()
        ));
        let outcome = (|| -> SyncResult<Value> {
            extract_archive(
                &archive,
                &temp_root,
                ArchiveKind::Plugin,
                &ExtractOptions {
                    max_extracted_bytes: Some(self.max_item_bytes),
                },
            )
            .map_err(|error| match error {
                ExtractError::PluginLimit(message) | ExtractError::Invalid(message) => {
                    plain_error(message)
                }
                other => plain_error(other.to_string()),
            })?;
            let metadata = read_marketplace_source_archive_metadata(&temp_root)?;
            let extracted_path = resolve_sync_path_within(
                &temp_root,
                &metadata.directory_name,
                UNSAFE_PLUGIN_PATH_LABEL,
            )
            .map_err(plain_error)?;
            let manifest = read_marketplace_manifest(&extracted_path.join("marketplace.json"))?;
            if manifest.name != metadata.marketplace_id {
                return Err(plain_error(format!(
                    "marketplace source archive id mismatch: {} !== {}",
                    manifest.name, metadata.marketplace_id
                )));
            }
            let target_root =
                user_witcode_plugin_root(&home).join(MARKETPLACE_SOURCE_ROOT_DIRECTORY);
            let target_path = resolve_sync_path_within(
                &target_root,
                &metadata.directory_name,
                UNSAFE_PLUGIN_PATH_LABEL,
            )
            .map_err(plain_error)?;
            if exists_sync(&target_path) {
                let mut result = Map::new();
                result.insert(
                    "marketplaceId".to_owned(),
                    Json::String(metadata.marketplace_id),
                );
                result.insert(
                    "path".to_owned(),
                    Json::String(path_to_string(&target_path)),
                );
                result.insert("status".to_owned(), Json::String("skipped".to_owned()));
                return Ok(json_to_value(Json::Object(result)));
            }
            if let Some(parent) = target_path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| plain_error(error.to_string()))?;
            }
            copy_dir_recursive_no_overwrite(&extracted_path, &target_path)
                .map_err(|error| plain_error(error.to_string()))?;
            let mut result = Map::new();
            result.insert(
                "marketplaceId".to_owned(),
                Json::String(metadata.marketplace_id),
            );
            result.insert(
                "path".to_owned(),
                Json::String(path_to_string(&target_path)),
            );
            result.insert("status".to_owned(), Json::String("synced".to_owned()));
            Ok(json_to_value(Json::Object(result)))
        })();
        let _ = std::fs::remove_dir_all(&temp_root);
        outcome
    }
}

// ── Inline plugin data-sync ──────────────────────────────────────────────────

pub struct PluginManifestInfo {
    pub name: String,
    pub plugin_id: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub user_config: Map<String, Json>,
}

#[derive(Default)]
struct UserPluginConfigState {
    dirs: Vec<String>,
    enabled_overrides: HashMap<String, bool>,
    options: Map<String, Json>,
}

#[derive(Clone)]
struct ResolvedInlinePlugin {
    key: String,
    manifest: PluginManifestInfo,
    configured_path: PathBuf,
    content_root: PathBuf,
    enabled: bool,
    options: Map<String, Json>,
    overwrite_blocked_reason: Option<&'static str>,
}

impl Clone for PluginManifestInfo {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            plugin_id: self.plugin_id.clone(),
            description: self.description.clone(),
            version: self.version.clone(),
            user_config: self.user_config.clone(),
        }
    }
}

struct InlinePlugins {
    list: Vec<ResolvedInlinePlugin>,
    index: HashMap<String, usize>,
}

impl InlinePlugins {
    fn get(&self, key: &str) -> Option<&ResolvedInlinePlugin> {
        self.index
            .get(key)
            .and_then(|position| self.list.get(*position))
    }
}

fn read_json_file_or_empty_strict(file_path: &Path) -> SyncResult<Map<String, Json>> {
    let raw = match std::fs::read_to_string(file_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(plain_error(error.to_string())),
    };
    let parsed: Json =
        serde_json::from_str(&raw).map_err(|error| plain_error(error.to_string()))?;
    match parsed {
        Json::Object(map) => Ok(map),
        _ => Err(plain_error(format!(
            "invalid json object: {}",
            file_path.display()
        ))),
    }
}

fn read_user_plugin_config_state(home: &Path) -> SyncResult<UserPluginConfigState> {
    let parsed = read_json_file_or_empty_strict(&user_witcode_cli_config_path(home))?;
    let plugins = parsed
        .get("plugins")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    let enabled_plugins = plugins
        .get("enabledPlugins")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    let mut enabled_overrides = HashMap::new();
    for (plugin_id, enabled) in &enabled_plugins {
        if let Json::Bool(flag) = enabled {
            let key = normalize_plugin_id_key(plugin_id).map_err(plain_error)?;
            enabled_overrides.insert(key, *flag);
        }
    }
    let dirs = plugins
        .get("dirs")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .filter(|item| !item.trim().is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let options = plugins
        .get("options")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(UserPluginConfigState {
        dirs,
        enabled_overrides,
        options,
    })
}

pub fn read_plugin_manifest_info(plugin_root: &Path) -> SyncResult<Option<PluginManifestInfo>> {
    for segments in PLUGIN_MANIFEST_RELATIVE_PATHS {
        let mut manifest_path = plugin_root.to_path_buf();
        for segment in segments {
            manifest_path.push(segment);
        }
        let raw = match std::fs::read_to_string(&manifest_path) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let parsed: Json = match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(None),
        };
        let Json::Object(object) = parsed else {
            return Ok(None);
        };
        let name = object
            .get("name")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        if name.is_empty() {
            return Ok(None);
        }
        let description = object
            .get("description")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let version = object
            .get("version")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let user_config = object
            .get("userConfig")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        return Ok(Some(PluginManifestInfo {
            plugin_id: format!("{name}@{INLINE_PLUGIN_MARKETPLACE}"),
            name,
            description,
            version,
            user_config,
        }));
    }
    Ok(None)
}

fn resolve_inline_plugins(home: &Path) -> SyncResult<InlinePlugins> {
    let config = read_user_plugin_config_state(home)?;
    let plugin_root = user_witcode_plugin_root(home);
    let mut list: Vec<ResolvedInlinePlugin> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for raw_dir in &config.dirs {
        let configured_path = resolve_path(raw_dir);
        let Ok(content_root) = realpath_simplified(&configured_path) else {
            continue;
        };
        let Some(manifest) = read_plugin_manifest_info(&content_root)? else {
            continue;
        };
        let key = normalize_plugin_id_key(&manifest.plugin_id).map_err(plain_error)?;
        if index.contains_key(&key) {
            continue;
        }
        let overwrite_blocked_reason = if !is_path_within(&plugin_root, &configured_path) {
            Some("external-directory")
        } else if has_symlink_within(&plugin_root, &configured_path)? {
            Some("target-symlink")
        } else {
            None
        };
        let options = config
            .options
            .get(&manifest.plugin_id)
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let enabled = config.enabled_overrides.get(&key).copied().unwrap_or(true);
        let position = list.len();
        index.insert(key.clone(), position);
        list.push(ResolvedInlinePlugin {
            key,
            manifest,
            configured_path,
            content_root,
            enabled,
            options,
            overwrite_blocked_reason,
        });
    }
    Ok(InlinePlugins { list, index })
}

pub fn pick_portable_plugin_options(
    options: &Map<String, Json>,
    user_config: &Map<String, Json>,
) -> Map<String, Json> {
    let mut portable = Map::new();
    for (key, value) in options {
        let Some(Json::Object(option)) = user_config.get(key) else {
            continue;
        };
        if matches!(option.get("sensitive"), Some(Json::Bool(true))) {
            continue;
        }
        let option_type = option.get("type").and_then(Json::as_str);
        if matches!(option_type, Some("file") | Some("directory")) {
            continue;
        }
        let value_type = match value {
            Json::String(_) => "string",
            Json::Number(_) => "number",
            Json::Bool(_) => "boolean",
            _ => continue,
        };
        if let Some(expected) = option_type {
            if expected != value_type {
                continue;
            }
        }
        portable.insert(key.clone(), value.clone());
    }
    portable
}

fn list_item(plugin: &ResolvedInlinePlugin, max_item_bytes: usize) -> SyncResult<Json> {
    let scan = scan_directory_content(&plugin.content_root, &[PLUGIN_DATA_DIRECTORY])?;
    let mut map = Map::new();
    map.insert("key".to_owned(), Json::String(plugin.key.clone()));
    map.insert(
        "name".to_owned(),
        Json::String(plugin.manifest.name.clone()),
    );
    map.insert(
        "pluginId".to_owned(),
        Json::String(plugin.manifest.plugin_id.clone()),
    );
    if let Some(description) = &plugin.manifest.description {
        map.insert("description".to_owned(), Json::String(description.clone()));
    }
    if let Some(version) = &plugin.manifest.version {
        map.insert("version".to_owned(), Json::String(version.clone()));
    }
    let mut signature = Map::new();
    signature.insert(
        "fileCount".to_owned(),
        Json::Number(Number::from(scan.file_count)),
    );
    signature.insert(
        "totalBytes".to_owned(),
        Json::Number(Number::from(scan.total_bytes)),
    );
    map.insert("signature".to_owned(), Json::Object(signature));
    map.insert("enabled".to_owned(), Json::Bool(plugin.enabled));
    if scan.total_bytes > max_item_bytes as u64 {
        map.insert(
            "exportBlockedReason".to_owned(),
            Json::String("size-limit".to_owned()),
        );
    } else if scan.contains_symlink {
        map.insert(
            "exportBlockedReason".to_owned(),
            Json::String("contains-symlink".to_owned()),
        );
    }
    if let Some(reason) = plugin.overwrite_blocked_reason {
        map.insert(
            "overwriteBlockedReason".to_owned(),
            Json::String(reason.to_owned()),
        );
    }
    Ok(Json::Object(map))
}

fn hash_plugin(plugin: &ResolvedInlinePlugin, max_item_bytes: usize) -> SyncResult<Option<String>> {
    let scan = scan_directory_content(&plugin.content_root, &[PLUGIN_DATA_DIRECTORY])?;
    if scan.total_bytes > max_item_bytes as u64 {
        return Ok(None);
    }
    Ok(Some(hash_directory_content(
        &plugin.content_root,
        &[PLUGIN_DATA_DIRECTORY],
    )?))
}

#[derive(Clone)]
struct PayloadPluginItem {
    key: String,
    directory_name: String,
    enabled: bool,
    options: Map<String, Json>,
}

fn parse_payload_items(payload: &Map<String, Json>) -> SyncResult<Vec<PayloadPluginItem>> {
    let Some(Json::Array(items)) = payload.get("items") else {
        return match payload.get("items") {
            Some(other) => Err(plain_error(format!(
                "payload.items must be an array (got {})",
                crate::util::json_type_name(other)
            ))),
            None => Err(plain_error("Missing payload.items")),
        };
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(object) = item else {
            return Err(plain_error(format!(
                "payload.items must contain objects (got {})",
                crate::util::json_type_name(item)
            )));
        };
        let key = required_string_field(object, "key")?;
        let directory_name = required_string_field(object, "directoryName")?;
        let enabled = matches!(object.get("enabled"), Some(Json::Bool(true)));
        let options = object
            .get("options")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        parsed.push(PayloadPluginItem {
            key,
            directory_name,
            enabled,
            options,
        });
    }
    Ok(parsed)
}

#[derive(Clone)]
struct CreatedPlugin {
    path: PathBuf,
    manifest: PluginManifestInfo,
    payload_item: PayloadPluginItem,
}

struct ImportResultWithCreated {
    item: DataSyncImportResultItem,
    created: Option<CreatedPlugin>,
}

fn move_to_create_target(
    extracted_path: &Path,
    target_root: &Path,
    directory_name: &str,
) -> SyncResult<PathBuf> {
    let preferred = resolve_sync_path_within(target_root, directory_name, UNSAFE_PLUGIN_PATH_LABEL)
        .map_err(plain_error)?;
    if let Some(parent) = preferred.parent() {
        std::fs::create_dir_all(parent).map_err(|error| plain_error(error.to_string()))?;
    }
    match std::fs::rename(extracted_path, &preferred) {
        Ok(()) => return Ok(preferred),
        Err(error) => {
            if !lstat_exists(&preferred) {
                return Err(plain_error(error.to_string()));
            }
        }
    }
    let uuid_text = Uuid::new_v4().to_string();
    let suffix = &crate::util::sha256_text(&uuid_text)[..8];
    let fallback_name = to_safe_directory_name(&format!("{directory_name}-{suffix}"));
    let fallback = resolve_sync_path_within(target_root, &fallback_name, UNSAFE_PLUGIN_PATH_LABEL)
        .map_err(plain_error)?;
    std::fs::rename(extracted_path, &fallback).map_err(|error| plain_error(error.to_string()))?;
    Ok(fallback)
}

#[allow(clippy::too_many_arguments)]
fn import_one(
    item: &DataSyncImportItem,
    payload_item: Option<&PayloadPluginItem>,
    incoming_root: &Path,
    temp_root: &Path,
    target_root: &Path,
    current: &InlinePlugins,
    index: usize,
    keep_temp_root: &mut bool,
) -> SyncResult<ImportResultWithCreated> {
    let failed = |error: String| ImportResultWithCreated {
        item: DataSyncImportResultItem::failed(item.key.clone(), error),
        created: None,
    };
    let Some(payload_item) = payload_item else {
        return Ok(failed("plugin is missing from the sync payload".to_owned()));
    };
    let extracted_path = resolve_sync_path_within(
        incoming_root,
        &payload_item.directory_name,
        UNSAFE_ARCHIVE_PATH_LABEL,
    )
    .map_err(plain_error)?;
    let Some(manifest) = read_plugin_manifest_info(&extracted_path)? else {
        return Ok(failed("plugin manifest is missing".to_owned()));
    };
    let manifest_key = normalize_plugin_id_key(&manifest.plugin_id).map_err(plain_error)?;
    if manifest_key != item.key {
        return Ok(failed("plugin id does not match the sync key".to_owned()));
    }
    remove_dir_all_if_exists(&extracted_path.join(PLUGIN_DATA_DIRECTORY))?;
    let existing = current.get(&item.key).cloned();

    if item.is_create_only() {
        if existing.is_some() {
            return Ok(ImportResultWithCreated {
                item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
                created: None,
            });
        }
        return match move_to_create_target(
            &extracted_path,
            target_root,
            &payload_item.directory_name,
        ) {
            Ok(target_path) => Ok(ImportResultWithCreated {
                item: DataSyncImportResultItem::simple(item.key.clone(), "created"),
                created: Some(CreatedPlugin {
                    path: target_path,
                    manifest,
                    payload_item: payload_item.clone(),
                }),
            }),
            Err(error) => Ok(failed(error.to_string())),
        };
    }

    let Some(existing) = existing else {
        return Ok(ImportResultWithCreated {
            item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
            created: None,
        });
    };
    if existing.overwrite_blocked_reason.is_some() {
        return Ok(failed(format!(
            "target cannot be overwritten: {}",
            existing.configured_path.display()
        )));
    }
    let nested = current.list.iter().find(|other| {
        other.key != existing.key
            && is_path_within(&existing.configured_path, &other.configured_path)
    });
    if let Some(nested) = nested {
        return Ok(failed(format!(
            "target directory contains another plugin: {}",
            nested.configured_path.display()
        )));
    }
    let current_hash = hash_directory_content(&existing.configured_path, &[PLUGIN_DATA_DIRECTORY])?;
    let expected = item.expected_target_hash.as_deref().unwrap_or_default();
    if expected.is_empty() || current_hash != expected {
        return Ok(ImportResultWithCreated {
            item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
            created: None,
        });
    }
    let backup_path = temp_root.join(format!("backup-{index}"));
    let backup_data = backup_path.join(PLUGIN_DATA_DIRECTORY);
    let incoming_data = extracted_path.join(PLUGIN_DATA_DIRECTORY);
    if let Err(error) = std::fs::rename(&existing.configured_path, &backup_path) {
        return Ok(failed(error.to_string()));
    }
    let mut data_moved = false;
    let swap = (|| -> std::io::Result<()> {
        match std::fs::rename(&backup_data, &incoming_data) {
            Ok(()) => data_moved = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        std::fs::rename(&extracted_path, &existing.configured_path)
    })();
    match swap {
        Ok(()) => Ok(ImportResultWithCreated {
            item: DataSyncImportResultItem::simple(item.key.clone(), "updated"),
            created: None,
        }),
        Err(error) => {
            let message = error.to_string();
            let mut kept: Vec<String> = Vec::new();
            if data_moved && std::fs::rename(&incoming_data, &backup_data).is_err() {
                kept.push(format!("plugin data kept at {}", incoming_data.display()));
            }
            if std::fs::rename(&backup_path, &existing.configured_path).is_err() {
                kept.push(format!(
                    "original content kept at {}",
                    backup_path.display()
                ));
            }
            if kept.is_empty() {
                return Ok(failed(message));
            }
            *keep_temp_root = true;
            tracing::error!(
                "插件覆盖失败且还原失败，已保留临时目录: target={}, kept={:?}, error={}",
                existing.configured_path.display(),
                kept,
                message
            );
            Ok(failed(format!(
                "{message}; restoring the original failed, {}",
                kept.join(", ")
            )))
        }
    }
}

fn register_created_plugins(
    results: &mut [Option<ImportResultWithCreated>],
    home: &Path,
) -> SyncResult<()> {
    let created_indices: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, slot)| {
            slot.as_ref()
                .is_some_and(|result| result.item.status == "created" && result.created.is_some())
        })
        .map(|(index, _)| index)
        .collect();
    if created_indices.is_empty() {
        return Ok(());
    }
    let config_path = user_witcode_cli_config_path(home);
    let outcome = update_json_object_file_result(&config_path, |config| {
        let mut plugins = config
            .get("plugins")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let mut dirs: Vec<Json> = plugins
            .get("dirs")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| item.is_string())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let mut enabled_plugins = plugins
            .get("enabledPlugins")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let mut plugin_options = plugins
            .get("options")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        for index in &created_indices {
            let Some(created) = results[*index]
                .as_ref()
                .and_then(|result| result.created.as_ref())
            else {
                continue;
            };
            let resolved_path = resolve_path(&created.path);
            let already_listed = dirs.iter().any(|entry| {
                entry
                    .as_str()
                    .map(|dir| resolve_path(dir) == resolved_path)
                    .unwrap_or(false)
            });
            if !already_listed {
                dirs.push(Json::String(path_to_string(&created.path)));
            }
            let id = &created.manifest.plugin_id;
            let id_key = normalize_plugin_id_key(id).map_err(plain_error)?;
            let existing_ids: Vec<String> = enabled_plugins.keys().cloned().collect();
            for existing_id in existing_ids {
                if normalize_plugin_id_key(&existing_id).map_err(plain_error)? == id_key {
                    enabled_plugins.remove(&existing_id);
                }
            }
            if !created.payload_item.enabled {
                enabled_plugins.insert(id.clone(), Json::Bool(false));
            }
            let portable = pick_portable_plugin_options(
                &created.payload_item.options,
                &created.manifest.user_config,
            );
            if !portable.is_empty() {
                let mut merged = plugin_options
                    .get(id)
                    .and_then(Json::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (key, value) in portable {
                    merged.insert(key, value);
                }
                plugin_options.insert(id.clone(), Json::Object(merged));
            }
        }
        plugins.insert("dirs".to_owned(), Json::Array(dirs));
        if !enabled_plugins.is_empty() {
            plugins.insert("enabledPlugins".to_owned(), Json::Object(enabled_plugins));
        } else {
            plugins.remove("enabledPlugins");
        }
        if !plugin_options.is_empty() {
            plugins.insert("options".to_owned(), Json::Object(plugin_options));
        }
        let mut next = config.clone();
        next.insert("plugins".to_owned(), Json::Object(plugins));
        Ok(next)
    });
    if let Err(error) = outcome {
        let message = error.to_string();
        for index in created_indices {
            let Some(slot) = results[index].as_mut() else {
                continue;
            };
            let path = slot.created.as_ref().map(|created| created.path.clone());
            if let Some(path) = path {
                let _ = remove_dir_all_if_exists(&path);
            }
            slot.item.status = "failed";
            slot.item.error = Some(message.clone());
            slot.created = None;
        }
    }
    Ok(())
}

// ── Marketplace source mirror ────────────────────────────────────────────────

#[derive(Clone)]
struct MarketplacePluginEntryInfo {
    name: String,
    dependencies: Vec<String>,
    raw: Map<String, Json>,
    source: Option<Json>,
}

struct MarketplaceManifestInfo {
    name: String,
    description: Option<String>,
    plugin_root: Option<String>,
    plugins: Vec<MarketplacePluginEntryInfo>,
    raw: Map<String, Json>,
}

struct MarketplaceSourceLoadResult {
    manifest: MarketplaceManifestInfo,
    source_root: Option<String>,
}

struct MarketplaceSourceMirrorEntry {
    entry: MarketplacePluginEntryInfo,
    mirrored_source_path: Option<PathBuf>,
    mirrored_source_relative_path: Option<String>,
}

enum ClosureError {
    Cross(String),
    Other(String),
}

fn closure_error_to_error(error: ClosureError) -> Error {
    match error {
        ClosureError::Cross(message) | ClosureError::Other(message) => plain_error(message),
    }
}

fn js_truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number.as_f64().map(|value| value != 0.0).unwrap_or(false),
        Json::String(text) => !text.is_empty(),
        Json::Array(_) | Json::Object(_) => true,
    }
}

fn read_required_string(value: Option<&Json>, label: &str) -> SyncResult<String> {
    match value {
        Some(Json::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
        _ => Err(plain_error(format!("missing {label}"))),
    }
}

fn require_string_array_field(object: &Map<String, Json>, key: &str) -> SyncResult<Vec<String>> {
    match object.get(key) {
        Some(Json::Array(items)) => {
            let mut result = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(text) => result.push(text.clone()),
                    other => {
                        return Err(plain_error(format!(
                            "{key} must be an array of strings (got {})",
                            crate::util::json_type_name(other)
                        )))
                    }
                }
            }
            Ok(result)
        }
        Some(other) => Err(plain_error(format!(
            "{key} must be an array of strings (got {})",
            crate::util::json_type_name(other)
        ))),
        None => Err(plain_error(format!("Missing {key}"))),
    }
}

fn normalize_marketplace_id(marketplace_id: &str) -> SyncResult<String> {
    normalize_plugin_id_key_raw(marketplace_id)
}

fn normalize_plugin_id_key_raw(plugin_id: &str) -> SyncResult<String> {
    let normalized = plugin_id.trim();
    if normalized.is_empty() || normalized.contains('/') || normalized.contains('\\') {
        return Err(plain_error(format!("invalid plugin id: {plugin_id}")));
    }
    Ok(normalized.to_owned())
}

fn parse_marketplace_manifest(value: &Json) -> SyncResult<MarketplaceManifestInfo> {
    let Json::Object(object) = value else {
        return Err(plain_error("marketplace manifest is invalid"));
    };
    let name = read_required_string(object.get("name"), "marketplace name")?;
    let plugin_values: Vec<Json> = match object.get("plugins") {
        Some(Json::Array(items)) => items.clone(),
        Some(Json::Object(map)) => map
            .iter()
            .map(|(plugin_name, plugin)| match plugin {
                Json::Object(plugin_object) => {
                    let mut merged = plugin_object.clone();
                    merged
                        .entry("name".to_owned())
                        .or_insert_with(|| Json::String(plugin_name.clone()));
                    Json::Object(merged)
                }
                _ => {
                    let mut map = Map::new();
                    map.insert("name".to_owned(), Json::String(plugin_name.clone()));
                    Json::Object(map)
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut plugins = Vec::new();
    for plugin in plugin_values {
        let Json::Object(plugin_object) = plugin else {
            continue;
        };
        let plugin_name =
            read_required_string(plugin_object.get("name"), "marketplace plugin name")?;
        let dependencies: Vec<String> = plugin_object
            .get("dependencies")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .filter(|item| !item.trim().is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let source = plugin_object.get("source").cloned();
        plugins.push(MarketplacePluginEntryInfo {
            name: plugin_name,
            dependencies,
            raw: plugin_object.clone(),
            source,
        });
    }
    let description = object
        .get("description")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned);
    let plugin_root = object
        .get("pluginRoot")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            object
                .get("metadata")
                .and_then(Json::as_object)
                .and_then(|metadata| metadata.get("pluginRoot"))
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
        });
    Ok(MarketplaceManifestInfo {
        name,
        description,
        plugin_root,
        plugins,
        raw: object.clone(),
    })
}

fn read_marketplace_manifest(file_path: &Path) -> SyncResult<MarketplaceManifestInfo> {
    let raw = std::fs::read_to_string(file_path).map_err(|error| plain_error(error.to_string()))?;
    let parsed: Json =
        serde_json::from_str(&raw).map_err(|error| plain_error(error.to_string()))?;
    parse_marketplace_manifest(&parsed)
}

fn load_marketplace_source(source: &Map<String, Json>) -> SyncResult<MarketplaceSourceLoadResult> {
    let source_kind = source.get("source").and_then(Json::as_str).unwrap_or("");
    match source_kind {
        "file" => {
            let file_path =
                read_required_string(source.get("path"), "marketplace source file path")?;
            let manifest = read_marketplace_manifest(Path::new(&file_path))?;
            let source_root = Path::new(&file_path)
                .parent()
                .map(path_to_string)
                .filter(|parent| !parent.is_empty())
                .unwrap_or_else(|| ".".to_owned());
            Ok(MarketplaceSourceLoadResult {
                manifest,
                source_root: Some(source_root),
            })
        }
        "directory" => {
            let source_root =
                read_required_string(source.get("path"), "marketplace source directory path")?;
            let Some(manifest_path) = find_marketplace_manifest_path(Path::new(&source_root))
            else {
                return Err(plain_error(format!(
                    "marketplace manifest not found in directory: {source_root}"
                )));
            };
            let manifest = read_marketplace_manifest(&manifest_path)?;
            Ok(MarketplaceSourceLoadResult {
                manifest,
                source_root: Some(source_root),
            })
        }
        "settings" => {
            let Some(Json::Object(marketplace)) = source.get("marketplace") else {
                return Err(plain_error(
                    "settings marketplace source is missing marketplace manifest",
                ));
            };
            let manifest = parse_marketplace_manifest(&Json::Object(marketplace.clone()))?;
            Ok(MarketplaceSourceLoadResult {
                manifest,
                source_root: None,
            })
        }
        other => Err(plain_error(format!(
            "unsupported marketplace source for SSH sync: {}",
            if other.is_empty() { "unknown" } else { other }
        ))),
    }
}

fn find_marketplace_manifest_path(source_root: &Path) -> Option<PathBuf> {
    let candidates = [
        source_root.join("marketplace.json"),
        source_root.join(".claude-plugin").join("marketplace.json"),
    ];
    candidates
        .into_iter()
        .find(|candidate| exists_sync(candidate))
}

fn resolve_marketplace_plugin_closure(
    manifest: &MarketplaceManifestInfo,
    marketplace_id: &str,
    plugin_names: &[String],
) -> Result<Vec<MarketplacePluginEntryInfo>, ClosureError> {
    let mut by_name: HashMap<&str, &MarketplacePluginEntryInfo> = HashMap::new();
    for entry in &manifest.plugins {
        by_name.insert(entry.name.as_str(), entry);
    }
    let mut visited: HashSet<String> = HashSet::new();
    let mut result: Vec<MarketplacePluginEntryInfo> = Vec::new();

    fn visit(
        plugin_name: &str,
        marketplace_id: &str,
        by_name: &HashMap<&str, &MarketplacePluginEntryInfo>,
        visited: &mut HashSet<String>,
        result: &mut Vec<MarketplacePluginEntryInfo>,
    ) -> Result<(), ClosureError> {
        let normalized_name = {
            let trimmed = plugin_name.trim();
            if trimmed.is_empty() {
                return Err(ClosureError::Other(
                    "missing marketplace plugin name".to_owned(),
                ));
            }
            trimmed.to_owned()
        };
        if visited.contains(&normalized_name) {
            return Ok(());
        }
        let Some(entry) = by_name.get(normalized_name.as_str()).copied() else {
            return Err(ClosureError::Other(format!(
                "marketplace plugin not found: {normalized_name}"
            )));
        };
        visited.insert(normalized_name);
        result.push(entry.clone());
        for dependency in &entry.dependencies {
            let normalized_dependency =
                normalize_marketplace_dependency(dependency, marketplace_id, &entry.name)?;
            visit(
                &normalized_dependency,
                marketplace_id,
                by_name,
                visited,
                result,
            )?;
        }
        Ok(())
    }

    for plugin_name in plugin_names {
        visit(
            plugin_name,
            marketplace_id,
            &by_name,
            &mut visited,
            &mut result,
        )?;
    }
    Ok(result)
}

fn normalize_marketplace_dependency(
    dependency: &str,
    marketplace_id: &str,
    required_by: &str,
) -> Result<String, ClosureError> {
    let trimmed = dependency.trim();
    let Some(separator_index) = trimmed.rfind('@') else {
        return Ok(trimmed.to_owned());
    };
    let name = &trimmed[..separator_index];
    let marketplace = &trimmed[separator_index + 1..];
    if marketplace == marketplace_id {
        return Ok(name.to_owned());
    }
    Err(ClosureError::Cross(format!(
        "cross-marketplace dependency is not supported for SSH source mirror: {dependency} required by {required_by}"
    )))
}

fn is_remote_marketplace_plugin_source(source: Option<&Json>) -> bool {
    let Some(Json::Object(map)) = source else {
        return false;
    };
    let source_kind = map.get("source").and_then(Json::as_str).unwrap_or("");
    ["github", "git", "url", "git-subdir", "npm", "pip"].contains(&source_kind)
}

fn build_marketplace_source_mirror_entry(
    loaded: &MarketplaceSourceLoadResult,
    entry: &MarketplacePluginEntryInfo,
) -> SyncResult<MarketplaceSourceMirrorEntry> {
    if is_remote_marketplace_plugin_source(entry.source.as_ref()) {
        return Ok(MarketplaceSourceMirrorEntry {
            entry: entry.clone(),
            mirrored_source_path: None,
            mirrored_source_relative_path: None,
        });
    }
    let source_path = resolve_local_marketplace_plugin_source(loaded, entry)?;
    let source_directory_name = to_safe_directory_name(&entry.name);
    Ok(MarketplaceSourceMirrorEntry {
        entry: entry.clone(),
        mirrored_source_path: Some(source_path),
        mirrored_source_relative_path: Some(format!(
            "{MIRRORED_MARKETPLACE_PLUGIN_ROOT}/{source_directory_name}"
        )),
    })
}

fn resolve_local_marketplace_plugin_source(
    loaded: &MarketplaceSourceLoadResult,
    entry: &MarketplacePluginEntryInfo,
) -> SyncResult<PathBuf> {
    match &entry.source {
        Some(Json::String(source_path)) => resolve_local_marketplace_plugin_source_path(
            loaded,
            source_path,
            &format!("{} source", entry.name),
            false,
        ),
        Some(Json::Object(map)) => {
            let source_kind = map.get("source").and_then(Json::as_str).unwrap_or("");
            if source_kind == "directory" {
                if let Some(Json::String(path)) = map.get("path") {
                    return resolve_local_marketplace_plugin_source_path(
                        loaded,
                        path,
                        &format!("{} directory source", entry.name),
                        loaded.source_root.is_none(),
                    );
                }
            }
            resolve_local_marketplace_plugin_fallback(loaded, entry)
        }
        _ => resolve_local_marketplace_plugin_fallback(loaded, entry),
    }
}

fn resolve_local_marketplace_plugin_fallback(
    loaded: &MarketplaceSourceLoadResult,
    entry: &MarketplacePluginEntryInfo,
) -> SyncResult<PathBuf> {
    if loaded.source_root.is_none() {
        return Err(plain_error(format!(
            "cannot mirror local marketplace plugin source without source root: {}",
            entry.name
        )));
    }
    let plugin_base_dir = resolve_marketplace_plugin_base_dir(loaded)?;
    let fallback_path = resolve_sync_path_within(
        &plugin_base_dir,
        &entry.name,
        UNSAFE_MARKETPLACE_SOURCE_PATH_LABEL,
    )
    .map_err(plain_error)?;
    if crate::layout::directory_exists_lstat(&fallback_path) {
        return assert_local_marketplace_plugin_source_root(&fallback_path);
    }
    Err(plain_error(format!(
        "local marketplace plugin source does not exist: {}",
        fallback_path.display()
    )))
}

fn resolve_local_marketplace_plugin_source_path(
    loaded: &MarketplaceSourceLoadResult,
    source_path: &str,
    label: &str,
    allow_settings_absolute_directory_source: bool,
) -> SyncResult<PathBuf> {
    let requested_path = read_required_string(Some(&Json::String(source_path.to_owned())), label)?;
    let relative_source_path = requested_path
        .strip_prefix("./")
        .unwrap_or(&requested_path)
        .to_owned();
    if loaded.source_root.is_none() && allow_settings_absolute_directory_source {
        if !is_absolute_any(&requested_path) {
            return Err(plain_error(format!(
                "cannot mirror local marketplace plugin source without source root: {source_path}"
            )));
        }
        let absolute_path = resolve_path(&requested_path);
        if crate::layout::directory_exists_lstat(&absolute_path) {
            return assert_local_marketplace_plugin_source_root(&absolute_path);
        }
        return Err(plain_error(format!(
            "local marketplace plugin source does not exist: {source_path}"
        )));
    }
    if loaded.source_root.is_none() {
        return Err(plain_error(format!(
            "cannot mirror local marketplace plugin source without source root: {source_path}"
        )));
    }
    let plugin_base_dir = resolve_marketplace_plugin_base_dir(loaded)?;
    let relative_path = resolve_sync_path_within(
        &plugin_base_dir,
        &relative_source_path,
        UNSAFE_MARKETPLACE_SOURCE_PATH_LABEL,
    )
    .map_err(plain_error)?;
    if crate::layout::directory_exists_lstat(&relative_path) {
        return assert_local_marketplace_plugin_source_root(&relative_path);
    }
    Err(plain_error(format!(
        "local marketplace plugin source does not exist: {source_path}"
    )))
}

fn assert_local_marketplace_plugin_source_root(plugin_root: &Path) -> SyncResult<PathBuf> {
    let manifest = read_plugin_manifest_info(plugin_root)?;
    if manifest.is_none() {
        return Err(plain_error(format!(
            "local marketplace plugin source is missing plugin manifest: {}",
            plugin_root.display()
        )));
    }
    Ok(plugin_root.to_path_buf())
}

fn resolve_marketplace_plugin_base_dir(
    loaded: &MarketplaceSourceLoadResult,
) -> SyncResult<PathBuf> {
    let Some(source_root) = &loaded.source_root else {
        return Err(plain_error("cannot resolve marketplace plugin source root"));
    };
    let source_root_path = PathBuf::from(source_root);
    let Some(plugin_root) = &loaded.manifest.plugin_root else {
        return Ok(source_root_path);
    };
    let plugin_root_path = resolve_sync_path_within(
        &source_root_path,
        plugin_root,
        UNSAFE_MARKETPLACE_PLUGIN_ROOT_LABEL,
    )
    .map_err(plain_error)?;
    if exists_sync(&plugin_root_path) {
        Ok(plugin_root_path)
    } else {
        Ok(source_root_path)
    }
}

fn build_mirrored_marketplace_manifest(
    manifest: &MarketplaceManifestInfo,
    entries: &[MarketplaceSourceMirrorEntry],
) -> Json {
    let has_mirrored_local_source = entries
        .iter()
        .any(|entry| entry.mirrored_source_relative_path.is_some());
    let raw_metadata = manifest
        .raw
        .get("metadata")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    let mut raw_manifest = manifest.raw.clone();
    raw_manifest.remove("pluginRoot");
    let mut result = raw_manifest;
    result.insert("name".to_owned(), Json::String(manifest.name.clone()));
    if let Some(description) = &manifest.description {
        result.insert("description".to_owned(), Json::String(description.clone()));
    }
    if has_mirrored_local_source {
        let mut metadata = raw_metadata;
        metadata.insert(
            "pluginRoot".to_owned(),
            Json::String(MIRRORED_MARKETPLACE_PLUGIN_ROOT.to_owned()),
        );
        result.insert("metadata".to_owned(), Json::Object(metadata));
    }
    let plugins: Vec<Json> = entries
        .iter()
        .map(|entry| {
            let mut raw = entry.entry.raw.clone();
            raw.insert("name".to_owned(), Json::String(entry.entry.name.clone()));
            if let Some(relative) = &entry.mirrored_source_relative_path {
                let tail = relative.split('/').skip(1).collect::<Vec<_>>().join("/");
                raw.insert("source".to_owned(), Json::String(format!("./{tail}")));
            }
            Json::Object(raw)
        })
        .collect();
    result.insert("plugins".to_owned(), Json::Array(plugins));
    Json::Object(result)
}

fn compute_recursive_size(path: &Path) -> SyncResult<u64> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| plain_error(error.to_string()))?;
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    if !metadata.is_dir() {
        return Ok(0);
    }
    let mut total = 0u64;
    let entries = std::fs::read_dir(path).map_err(|error| plain_error(error.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|error| plain_error(error.to_string()))?;
        total = total.saturating_add(compute_recursive_size(&entry.path())?);
    }
    Ok(total)
}

fn compute_recursive_content_fingerprint(path: &Path) -> SyncResult<String> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| plain_error(error.to_string()))?;
    let mut hash = Sha256::new();
    if metadata.is_file() {
        hash.update(b"file\0");
        let content = std::fs::read(path).map_err(|error| plain_error(error.to_string()))?;
        hash.update(&content);
        return Ok(hex_digest(hash.finalize()));
    }
    if !metadata.is_dir() {
        return Err(plain_error(format!(
            "unsupported plugin archive source: {}",
            path.display()
        )));
    }
    hash.update(b"dir\0");
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(path).map_err(|error| plain_error(error.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|error| plain_error(error.to_string()))?;
        children.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ));
    }
    children.sort_by(|left, right| locale_compare(&left.0, &right.0));
    for (name, child_path) in children {
        hash.update(name.as_bytes());
        hash.update([0u8]);
        let fingerprint = compute_recursive_content_fingerprint(&child_path)?;
        hash.update(fingerprint.as_bytes());
        hash.update([0u8]);
    }
    Ok(hex_digest(hash.finalize()))
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn create_marketplace_source_directory_name(
    marketplace_id: &str,
    manifest_content: &str,
    source_fingerprints: &[Option<String>],
) -> String {
    let fingerprints_json = Json::Array(
        source_fingerprints
            .iter()
            .map(|fingerprint| match fingerprint {
                Some(value) => Json::String(value.clone()),
                None => Json::Null,
            })
            .collect(),
    );
    let hash_input = format!(
        "{{\"manifestContent\":{},\"sourceFingerprints\":{}}}",
        js_json_stringify(&Json::String(manifest_content.to_owned())),
        js_json_stringify(&fingerprints_json)
    );
    let short_hash = &crate::util::sha256_text(&hash_input)[..12];
    format!("{}-{short_hash}", to_safe_directory_name(marketplace_id))
}

struct MarketplaceSourceArchiveMetadata {
    marketplace_id: String,
    directory_name: String,
}

fn read_marketplace_source_archive_metadata(
    temp_root: &Path,
) -> SyncResult<MarketplaceSourceArchiveMetadata> {
    let raw = std::fs::read_to_string(temp_root.join(PLUGIN_SYNC_METADATA_ARCHIVE_PATH))
        .map_err(|error| plain_error(error.to_string()))?;
    let parsed: Json =
        serde_json::from_str(&raw).map_err(|error| plain_error(error.to_string()))?;
    let Json::Object(object) = parsed else {
        return Err(plain_error(
            "invalid plugin marketplace source archive metadata",
        ));
    };
    let Some(Json::Array(sources)) = object.get("marketplaceSources") else {
        return Err(plain_error(
            "invalid plugin marketplace source archive metadata",
        ));
    };
    if sources.len() != 1 {
        return Err(plain_error(
            "plugin marketplace source archive must contain one marketplace",
        ));
    }
    let Json::Object(item) = &sources[0] else {
        return Err(plain_error("invalid plugin marketplace source metadata"));
    };
    let marketplace_id = normalize_marketplace_id(&read_required_string(
        item.get("marketplaceId"),
        "marketplace source id",
    )?)?;
    let directory_name = normalize_sync_relative_path(
        &read_required_string(item.get("directoryName"), "marketplace source directory")?,
        UNSAFE_PLUGIN_PATH_LABEL,
    )
    .map_err(plain_error)?;
    Ok(MarketplaceSourceArchiveMetadata {
        marketplace_id,
        directory_name,
    })
}
