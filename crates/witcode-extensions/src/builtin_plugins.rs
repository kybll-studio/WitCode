//! Materializes WitCode's built-in official plugins into the CLI plugin cache.
//!
//! Built-in plugins ship with the desktop application under `plugins/<name>/`
//! (`.witcode-plugin/plugin.json` + skills/docs/runtime assets). At startup the
//! host copies the whitelisted built-ins into
//! `<cli>/plugins/cache/zcode-plugins-official/<name>/<version>/`, the same cache
//! layout the official marketplace uses for filesystem plugins. Official plugins
//! deliberately have no `installed_plugins.json` record: `PluginStore` discovers
//! them from the cache with `source = "official"`, and the desktop host seeds
//! them automatically before the first plugin query.
//!
//! Seeding is idempotent: a content digest stored in `.witcode-builtin-seed.json`
//! identifies already materialized copies, while transient directories
//! (`.tmp-builtin-*`) never become visible as plugins. Symbolic links are
//! rejected so a tampered source tree cannot escape the cache root.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use sha2::{Digest, Sha256};
use witcode_storage::paths::WitcodePaths;

use crate::plugin_scan::read_plugin_manifest;
use crate::plugin_store::{PluginStore, OFFICIAL_MARKETPLACE_ID};
use crate::util::{
    copy_dir_recursive, normalize_lexical, path_is_inside, remove_dir_if_exists,
    sanitize_plugin_id, write_json_atomic,
};

/// Whitelisted first-party plugins that are seeded as built-in official plugins.
/// Order is stable so the resulting reports and directory layouts are deterministic.
pub const BUILTIN_OFFICIAL_PLUGIN_NAMES: &[&str] =
    &["browser-use", "computer-use", "node-repl-host"];

/// Marker file written inside each materialized built-in cache directory.
pub const BUILTIN_SEED_MARKER_FILE: &str = ".witcode-builtin-seed.json";

/// Marker `source` value identifying directories owned by WitCode's built-in seeder.
pub const BUILTIN_SEED_SOURCE: &str = "witcode-builtin";

const BUILTIN_SEED_SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeededBuiltinPlugin {
    pub name: String,
    pub version: String,
    pub cache_path: PathBuf,
    /// True when the cache directory was created or replaced by this call.
    pub changed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltinPluginSeedReport {
    pub plugins: Vec<SeededBuiltinPlugin>,
    /// Older built-in versions removed for a whitelisted plugin after a version bump.
    pub removed_stale_versions: Vec<PathBuf>,
}

/// Seeds all built-in official plugins from `source_dir` into `paths`' plugin cache.
///
/// `source_dir` is the `plugins/` directory (repo root in development, bundled
/// resources in packaged builds). Only [`BUILTIN_OFFICIAL_PLUGIN_NAMES`] are
/// considered; other directories (`hello`, `web-endpoint`, ...) are ignored.
pub fn seed_builtin_official_plugins(
    paths: &WitcodePaths,
    source_dir: &Path,
) -> Result<BuiltinPluginSeedReport, String> {
    let metadata = fs::symlink_metadata(source_dir).map_err(|error| {
        format!(
            "Built-in plugin source directory is unavailable ({}): {error}",
            source_dir.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "Built-in plugin source is not a directory: {}",
            source_dir.display()
        ));
    }

    let store = PluginStore::new(paths.clone());
    // Materialize default marketplace records alongside the cache on first run.
    store.ensure_default_marketplaces()?;

    let mut report = BuiltinPluginSeedReport::default();
    for name in BUILTIN_OFFICIAL_PLUGIN_NAMES {
        let source = source_dir.join(name);
        if !source_exists_as_directory(&source)? {
            // A build that does not ship a particular built-in only skips that plugin.
            continue;
        }
        let seeded = seed_single_plugin(&store, name, &source)?;
        report.plugins.push(seeded.plugin);
        report
            .removed_stale_versions
            .extend(seeded.removed_stale_versions);
    }
    Ok(report)
}

struct SeededSinglePlugin {
    plugin: SeededBuiltinPlugin,
    removed_stale_versions: Vec<PathBuf>,
}

fn source_exists_as_directory(source: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "Refusing to seed symbolic link built-in plugin directory: {}",
            source.display()
        )),
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "Failed to inspect built-in plugin source {}: {error}",
            source.display()
        )),
    }
}

fn seed_single_plugin(
    store: &PluginStore,
    expected_name: &str,
    source: &Path,
) -> Result<SeededSinglePlugin, String> {
    let (_, parsed) = read_plugin_manifest(source).map_err(|error| {
        format!(
            "Invalid built-in plugin {expected_name} at {}: {error}",
            source.display()
        )
    })?;
    if parsed.name != expected_name {
        return Err(format!(
            "Built-in plugin manifest name mismatch: directory {expected_name:?}, manifest {:?}",
            parsed.name
        ));
    }
    if sanitize_plugin_id(&parsed.name) != parsed.name || parsed.name.is_empty() {
        return Err(format!(
            "Built-in plugin has an unsafe manifest name: {:?}",
            parsed.name
        ));
    }
    let version = parsed
        .version
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("0.0.0")
        .to_owned();
    let version_dir = sanitize_plugin_id(&version);
    if version_dir.is_empty() || version_dir == "." || version_dir == ".." {
        return Err(format!(
            "Built-in plugin {expected_name} has an unsafe version: {version:?}"
        ));
    }

    let digest = directory_digest(source)?;
    let target = store.plugin_cache_dir(OFFICIAL_MARKETPLACE_ID, &parsed.name, &version_dir);
    if !path_is_inside(&store.cache_root(), &target) {
        return Err(format!(
            "Built-in plugin cache path escapes plugin storage: {}",
            target.display()
        ));
    }

    let marker = json!({
        "schemaVersion": BUILTIN_SEED_SCHEMA_VERSION,
        "source": BUILTIN_SEED_SOURCE,
        "marketplace": OFFICIAL_MARKETPLACE_ID,
        "plugin": parsed.name,
        "pluginVersion": version,
        "digest": digest,
    });

    let up_to_date = is_seeded_copy_current(&target, expected_name, &digest);
    if up_to_date {
        let removed = cleanup_stale_seeded_versions(store, expected_name, &version_dir)?;
        return Ok(SeededSinglePlugin {
            plugin: SeededBuiltinPlugin {
                name: parsed.name,
                version,
                cache_path: target,
                changed: false,
            },
            removed_stale_versions: removed,
        });
    }

    let parent = target
        .parent()
        .ok_or_else(|| {
            format!(
                "Built-in plugin cache path has no parent: {}",
                target.display()
            )
        })?
        .to_path_buf();
    fs::create_dir_all(&parent)
        .map_err(|error| format!("Failed to create {}: {error}", parent.display()))?;

    let temp = parent.join(format!(
        ".tmp-builtin-{}-{}-{}",
        sanitize_plugin_id(&parsed.name),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    // Clean up a previously interrupted attempt (same pid is not expected to collide).
    remove_dir_if_exists(&temp)?;

    let copy_result = (|| -> Result<(), String> {
        copy_dir_recursive(source, &temp)?;
        write_json_atomic(&temp.join(BUILTIN_SEED_MARKER_FILE), &marker)?;
        remove_dir_if_exists(&target)?;
        fs::rename(&temp, &target).map_err(|error| {
            format!(
                "Failed to materialize built-in plugin {expected_name} at {}: {error}",
                target.display()
            )
        })
    })();
    if let Err(error) = copy_result {
        let _ = remove_dir_if_exists(&temp);
        return Err(error);
    }

    let removed = cleanup_stale_seeded_versions(store, expected_name, &version_dir)?;
    Ok(SeededSinglePlugin {
        plugin: SeededBuiltinPlugin {
            name: parsed.name,
            version,
            cache_path: target,
            changed: true,
        },
        removed_stale_versions: removed,
    })
}

fn is_seeded_copy_current(target: &Path, expected_name: &str, digest: &str) -> bool {
    let marker_path = target.join(BUILTIN_SEED_MARKER_FILE);
    let Ok(text) = fs::read_to_string(&marker_path) else {
        return false;
    };
    let Ok(marker) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    marker.get("source").and_then(serde_json::Value::as_str) == Some(BUILTIN_SEED_SOURCE)
        && marker.get("plugin").and_then(serde_json::Value::as_str) == Some(expected_name)
        && marker.get("digest").and_then(serde_json::Value::as_str) == Some(digest)
        && target.is_dir()
}

/// Removes old built-in-seeded version directories of `name` other than `current_version`.
fn cleanup_stale_seeded_versions(
    store: &PluginStore,
    name: &str,
    current_version: &str,
) -> Result<Vec<PathBuf>, String> {
    let parent = store
        .cache_root()
        .join(OFFICIAL_MARKETPLACE_ID)
        .join(sanitize_plugin_id(name));
    let Ok(entries) = fs::read_dir(&parent) else {
        return Ok(Vec::new());
    };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name == current_version || entry_name.starts_with(".tmp-") {
            continue;
        }
        let path = normalize_lexical(&entry.path());
        if !path_is_inside(&store.cache_root(), &path) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let marker_path = path.join(BUILTIN_SEED_MARKER_FILE);
        let is_ours = fs::read_to_string(&marker_path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .map(|marker| {
                marker.get("source").and_then(serde_json::Value::as_str)
                    == Some(BUILTIN_SEED_SOURCE)
                    && marker.get("plugin").and_then(serde_json::Value::as_str) == Some(name)
            })
            .unwrap_or(false);
        if is_ours {
            remove_dir_if_exists(&path)?;
            removed.push(path);
        }
    }
    removed.sort();
    Ok(removed)
}

/// Computes a deterministic SHA-256 digest over all regular files in `root`
/// (relative paths + lengths + contents), rejecting symlinks.
fn directory_digest(root: &Path) -> Result<String, String> {
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    collect_regular_files(root, root, &mut files)?;
    let mut hasher = Sha256::new();
    for (relative, path) in files {
        let bytes = fs::read(&path)
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn collect_regular_files(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("Failed to read {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("Failed to read {}: {error}", dir.display()))?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| format!("Failed to inspect {}: {error}", path.display()))?;
        if kind.is_symlink() {
            return Err(format!(
                "Refusing to seed symbolic link in built-in plugin: {}",
                path.display()
            ));
        }
        if kind.is_dir() {
            collect_regular_files(root, &path, out)?;
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|error| format!("Failed to relativize {}: {error}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(relative, path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "witcode-builtin-plugins-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn directory_digest_changes_with_content_and_is_stable() {
        let root = temp_dir("digest");
        write_file(
            &root.join(".witcode-plugin/plugin.json"),
            r#"{"name":"demo"}"#,
        );
        write_file(&root.join("skills/demo/SKILL.md"), "hello");
        let first = directory_digest(&root).unwrap();
        let second = directory_digest(&root).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        write_file(&root.join("skills/demo/SKILL.md"), "hello world");
        let third = directory_digest(&root).unwrap();
        assert_ne!(first, third);
        let _ = fs::remove_dir_all(&root);
    }
}
