//! Shared plugin discovery helpers mirroring upstream `commandsService.ts`,
//! `skillsService.ts` and `subagentsService.ts` plugin scanning.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value as Json};

pub use crate::util::resolve_config_path;
use crate::util::{
    is_valid_plugin_name, locale_compare, normalize_lexical, path_exists, path_to_string,
    read_json_object_lossy,
};

pub const INSTALLED_PLUGINS_FILE: &str = "installed_plugins.json";

#[derive(Debug, Clone, Default)]
pub struct PluginConfigSummary {
    pub dirs: Vec<String>,
    pub enabled: bool,
    pub enabled_plugins: HashMap<String, bool>,
    pub storage_dir: String,
    pub suppressed_builtins: Vec<String>,
}

pub fn read_string_array(value: Option<&Json>) -> Vec<String> {
    match value {
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(ToOwned::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

pub fn read_boolean_record(value: Option<&Json>) -> HashMap<String, bool> {
    let mut result = HashMap::new();
    if let Some(Json::Object(map)) = value {
        for (key, entry) in map {
            if let Some(flag) = entry.as_bool() {
                result.insert(key.clone(), flag);
            }
        }
    }
    result
}

pub fn read_plugin_config(config: &Map<String, Json>) -> PluginConfigSummary {
    let empty = Map::new();
    let plugins = match config.get("plugins") {
        Some(Json::Object(map)) => map,
        _ => &empty,
    };
    let storage_dir = match config.get("storage").and_then(Json::as_object) {
        Some(storage) => match storage.get("dir").and_then(Json::as_str) {
            Some(dir) if !dir.trim().is_empty() => dir.to_owned(),
            _ => "~/.witcode".to_owned(),
        },
        None => "~/.witcode".to_owned(),
    };
    PluginConfigSummary {
        dirs: read_string_array(plugins.get("dirs")),
        enabled: plugins
            .get("enabled")
            .and_then(Json::as_bool)
            .unwrap_or(true),
        enabled_plugins: read_boolean_record(plugins.get("enabledPlugins")),
        storage_dir,
        suppressed_builtins: read_string_array(plugins.get("suppressedBuiltins")),
    }
}

/// Resolves `<storage.dir>` and appends `cli` unless already at a `cli` root.
pub fn resolve_cli_storage_root(home: &Path, storage_dir: &str) -> PathBuf {
    let storage_root = resolve_config_path(home, storage_dir);
    let is_cli = storage_root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "cli");
    if is_cli {
        storage_root
    } else {
        storage_root.join("cli")
    }
}

pub fn resolve_plugin_storage_root(home: &Path, storage_dir: &str) -> PathBuf {
    resolve_cli_storage_root(home, storage_dir).join("plugins")
}

pub fn parse_path_list(value: Option<&Json>) -> Vec<String> {
    match value {
        Some(Json::String(text)) => vec![text.clone()],
        Some(Json::Array(_)) => read_string_array(value),
        _ => Vec::new(),
    }
}

/// Mirrors upstream `resolveInside(rootPath, rawPath)`.
pub fn resolve_inside(root: &Path, raw: &str) -> Option<PathBuf> {
    if Path::new(raw).is_absolute() {
        return None;
    }
    let root = normalize_lexical(root);
    let resolved = normalize_lexical(&root.join(raw));
    let relative = resolved.strip_prefix(&root).ok()?;
    let relative_text = relative.to_string_lossy().replace('\\', "/");
    if relative_text.is_empty() {
        return Some(resolved);
    }
    if relative_text.starts_with("..") || relative_text.contains("/../") || relative_text == ".." {
        return None;
    }
    // Reject parent components explicitly as well.
    if relative
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(resolved)
}

#[derive(Debug, Clone)]
pub struct InstalledPluginRoot {
    pub default_enabled: bool,
    pub marketplace: String,
    pub root_path: PathBuf,
}

/// Upstream `readInstalledPluginRoots` (services plugin roots adapter): records
/// must carry `id`, `marketplace` and an absolute `installPath`.
pub fn read_installed_plugin_roots(plugin_storage_root: &Path) -> Vec<InstalledPluginRoot> {
    let Some(config) = read_json_object_lossy(&plugin_storage_root.join(INSTALLED_PLUGINS_FILE))
    else {
        return Vec::new();
    };
    let Some(Json::Array(plugins)) = config.get("plugins") else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for item in plugins {
        let Json::Object(record) = item else {
            continue;
        };
        let id = record
            .get("id")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("");
        let marketplace = record
            .get("marketplace")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("");
        let install_path = record
            .get("installPath")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || marketplace.is_empty() || install_path.is_empty() {
            continue;
        }
        let path = PathBuf::from(install_path);
        if !path.is_absolute() {
            continue;
        }
        roots.push(InstalledPluginRoot {
            default_enabled: false,
            marketplace: marketplace.to_owned(),
            root_path: normalize_lexical(&path),
        });
    }
    roots
}

#[derive(Debug, Clone)]
pub struct InstalledPluginRecord {
    pub id: String,
    pub install_path: String,
    pub name: String,
    pub scope: Option<String>,
    pub project_path: Option<String>,
}

/// Upstream subagents `readInstalledPluginRecords`.
pub fn read_installed_plugin_records(plugin_storage_root: &Path) -> Vec<InstalledPluginRecord> {
    let Some(config) = read_json_object_lossy(&plugin_storage_root.join(INSTALLED_PLUGINS_FILE))
    else {
        return Vec::new();
    };
    let Some(Json::Array(plugins)) = config.get("plugins") else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for item in plugins {
        let Json::Object(record) = item else {
            continue;
        };
        let (Some(id), Some(install_path), Some(name)) = (
            record.get("id").and_then(Json::as_str),
            record.get("installPath").and_then(Json::as_str),
            record.get("name").and_then(Json::as_str),
        ) else {
            continue;
        };
        records.push(InstalledPluginRecord {
            id: id.to_owned(),
            install_path: install_path.to_owned(),
            name: name.to_owned(),
            scope: record
                .get("scope")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
            project_path: record
                .get("projectPath")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
        });
    }
    records
}

/// Scans `<plugins>/cache/zcode-plugins-official/<plugin>/<version>/` sorted by
/// path (commands/skills variant).
pub fn scan_official_plugin_cache_root_paths(plugin_storage_root: &Path) -> Vec<PathBuf> {
    let cache_root = plugin_storage_root
        .join("cache")
        .join(crate::util::WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID);
    let Ok(plugin_entries) = std::fs::read_dir(&cache_root) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for plugin_entry in plugin_entries.flatten() {
        let plugin_name = plugin_entry.file_name().to_string_lossy().into_owned();
        let plugin_is_dir = plugin_entry
            .file_type()
            .map(|kind| kind.is_dir() && !kind.is_symlink())
            .unwrap_or(false);
        if !plugin_is_dir || is_transient_cache_entry_name(&plugin_name) {
            continue;
        }
        let plugin_dir = plugin_entry.path();
        let Ok(version_entries) = std::fs::read_dir(&plugin_dir) else {
            continue;
        };
        for version_entry in version_entries.flatten() {
            let version_name = version_entry.file_name().to_string_lossy().into_owned();
            if is_transient_cache_entry_name(&version_name) {
                continue;
            }
            let root_path = version_entry.path();
            let is_dir = std::fs::symlink_metadata(&root_path)
                .map(|meta| !meta.file_type().is_symlink() && meta.is_dir())
                .unwrap_or(false);
            if is_dir {
                roots.push(root_path);
            }
        }
    }
    roots.sort_by(|left, right| locale_compare(&path_to_string(left), &path_to_string(right)));
    roots
}

#[derive(Debug, Clone)]
pub struct OfficialPluginCacheRoot {
    pub name: String,
    pub version_roots: Vec<PathBuf>,
}

fn is_transient_cache_entry_name(name: &str) -> bool {
    name.starts_with('.')
        || name.contains(".backup")
        || name.contains(".seed-lock")
        || name.contains(".tmp-")
}

/// Subagents variant: groups version roots per plugin, numeric-aware descending.
pub fn scan_official_plugin_cache_roots(
    plugin_storage_root: &Path,
) -> Vec<OfficialPluginCacheRoot> {
    let cache_root = plugin_storage_root
        .join("cache")
        .join(crate::util::WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID);
    let Ok(plugin_entries) = std::fs::read_dir(&cache_root) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for plugin_entry in plugin_entries.flatten() {
        let plugin_dir = plugin_entry.path();
        let is_dir = plugin_entry
            .file_type()
            .map(|kind| kind.is_dir())
            .unwrap_or(false);
        if !is_dir {
            continue;
        }
        let Ok(version_entries) = std::fs::read_dir(&plugin_dir) else {
            continue;
        };
        let mut versions: Vec<String> = version_entries
            .flatten()
            .filter(|entry| {
                entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                    && !is_transient_cache_entry_name(&entry.file_name().to_string_lossy())
            })
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        versions.sort_by(|left, right| natural_cmp(left, right).reverse());
        if versions.is_empty() {
            continue;
        }
        let name = plugin_entry.file_name().to_string_lossy().into_owned();
        roots.push(OfficialPluginCacheRoot {
            name,
            version_roots: versions
                .into_iter()
                .map(|version| plugin_dir.join(version))
                .collect(),
        });
    }
    roots.sort_by(|left, right| locale_compare(&left.name, &right.name));
    roots
}

fn natural_cmp(left: &str, right: &str) -> Ordering {
    let left_parts = natural_parts(left);
    let right_parts = natural_parts(right);
    for (l, r) in left_parts.iter().zip(right_parts.iter()) {
        let ordering = match (l, r) {
            (NaturalPart::Num(a), NaturalPart::Num(b)) => a.cmp(b),
            (NaturalPart::Text(a), NaturalPart::Text(b)) => a.to_lowercase().cmp(&b.to_lowercase()),
            (NaturalPart::Num(_), NaturalPart::Text(_)) => Ordering::Greater,
            (NaturalPart::Text(_), NaturalPart::Num(_)) => Ordering::Less,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left_parts.len().cmp(&right_parts.len())
}

enum NaturalPart {
    Num(u128),
    Text(String),
}

fn natural_parts(value: &str) -> Vec<NaturalPart> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut is_digits = false;
    for ch in value.chars() {
        if ch.is_ascii_digit() {
            if !current.is_empty() && !is_digits {
                parts.push(NaturalPart::Text(std::mem::take(&mut current)));
            }
            is_digits = true;
            current.push(ch);
        } else {
            if !current.is_empty() && is_digits {
                parts.push(NaturalPart::Num(current.parse().unwrap_or(0)));
                current.clear();
            }
            is_digits = false;
            current.push(ch);
        }
    }
    if !current.is_empty() {
        if is_digits {
            parts.push(NaturalPart::Num(current.parse().unwrap_or(0)));
        } else {
            parts.push(NaturalPart::Text(current));
        }
    }
    parts
}

#[derive(Debug, Clone)]
pub struct PluginManifestSummary {
    pub name: String,
    pub commands: Option<Json>,
    pub skills: Option<Json>,
    pub agents: Option<Json>,
}

fn manifest_paths(root_path: &Path) -> [PathBuf; 4] {
    [
        root_path.join(".witcode-plugin").join("plugin.json"),
        root_path.join(".claude-plugin").join("plugin.json"),
        root_path.join(".codex-plugin").join("plugin.json"),
        root_path.join(".zcode-plugin").join("plugin.json"),
    ]
}

/// Commands/skills variant: first existing manifest path, validates `name` slug.
pub fn read_plugin_manifest_strict(root_path: &Path) -> Option<PluginManifestSummary> {
    let manifest_path = manifest_paths(root_path)
        .into_iter()
        .find(|path| path_exists(path))?;
    let raw = std::fs::read_to_string(&manifest_path).ok()?;
    let parsed: Json = serde_json::from_str(&raw).ok()?;
    let Json::Object(map) = parsed else {
        return None;
    };
    let name = map
        .get("name")
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !is_valid_plugin_name(name) {
        return None;
    }
    Some(PluginManifestSummary {
        name: name.to_owned(),
        commands: map.get("commands").cloned(),
        skills: map.get("skills").cloned(),
        agents: map.get("agents").cloned(),
    })
}

/// Subagents variant: returns the first manifest that parses as a JSON object.
pub fn read_plugin_manifest_any(root_path: &Path) -> Option<Map<String, Json>> {
    for path in manifest_paths(root_path) {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Json::Object(map)) = serde_json::from_str::<Json>(&raw) else {
            continue;
        };
        return Some(map);
    }
    None
}

pub fn manifest_agents(manifest: &Map<String, Json>) -> Option<&Json> {
    manifest.get("agents")
}
