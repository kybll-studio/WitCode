//! `clearAllData`: destructive reset with a native confirmation and a restart-pending marker.
//!
//! Deletion is intentionally deferred to the next process start: the running Host keeps SQLite
//! sessions open, so removing those files underneath it would corrupt live state. The marker is
//! consumed at the very start of `lib.rs` setup, before any Host/service initialization.
//!
//! Default scope (documented verbatim in the confirmation dialog):
//! - deletes the active v2 config directory and session DB/sidecars, `cli/db`, generated logs,
//!   cache, exports and backups;
//! - preserves hand-written `AGENTS.md`, workflows, commands, skills, plugins and runtimes;
//! - clears WebView browsing data on a best-effort basis and restarts the application.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde_json::json;
use tauri::{AppHandle, Manager};

use crate::platform::{dialogs, settings, system};

pub const CLEAR_MARKER_FILE: &str = "pending-clear-all-data.json";

/// Returns the data roots to clear, derived from the same home/base resolution as the storage
/// scanner. Order is deterministic and duplicates are removed.
pub fn reset_targets(home: &Path) -> Vec<PathBuf> {
    let home_root = home.join(".witcode");
    let data_base = std::env::var("WITCODE_DATA_BASE_DIR")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.to_path_buf());

    let mut roots = vec![home_root];
    if !paths_equal(&data_base, home) {
        let data_root = data_base.join(".witcode");
        if !data_root.as_os_str().is_empty()
            && !roots.iter().any(|root| paths_equal(root, &data_root))
        {
            roots.push(data_root);
        }
    }
    roots
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Pure safety gate. A target must be `<base>/.witcode` with a non-empty base that is neither a
/// filesystem root nor the user's home. Symlinked roots are rejected so a marker cannot redirect
/// deletion outside the data directory.
pub fn is_safe_reset_target(target: &Path, home: &Path) -> bool {
    let Some(base) = target.parent() else {
        return false;
    };
    if target.file_name().is_none_or(|name| name != ".witcode") {
        return false;
    }
    if base.as_os_str().is_empty() || is_root_path(base) || paths_equal(target, home) {
        return false;
    }
    if has_symlink_component(target, home) {
        return false;
    }
    true
}

fn is_root_path(path: &Path) -> bool {
    let components: Vec<Component<'_>> = path.components().collect();
    // Windows `C:\` / Unix `/` (prefix+root, or root alone).
    matches!(
        components.as_slice(),
        [Component::Prefix(_), Component::RootDir] | [Component::RootDir]
    )
}

fn has_symlink_component(target: &Path, home: &Path) -> bool {
    // Check every ancestor from the filesystem root down to target. Ancestors at or above the
    // resolved home are trusted; only the data-root suffix may not be redirected by a link.
    let mut prefix = PathBuf::new();
    for component in target.components() {
        prefix.push(component.as_os_str());
        if prefix == home {
            continue;
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&prefix) {
            if metadata.file_type().is_symlink() {
                return true;
            }
        }
    }
    false
}

/// Relative paths (inside `<base>/.witcode`) that are generated data and safe to delete.
/// Everything else — including user-authored `AGENTS.md`, workflows, commands, skills, plugins
/// and runtimes — is left untouched.
pub fn generated_relative_targets() -> Vec<&'static str> {
    vec![
        "v2",
        "cli/db",
        "cli/artifacts",
        "cli/agents",
        "cli/sessions",
        "cli/exec",
        "cli/image-cache",
        "cli/pdf-cache",
        "cli/log",
        "cli/debug",
        "cli/rollout",
        "clipboard",
        "git-checkpoint-index",
        "editor-icon",
        "tmp",
        "cache",
        "logs",
        "agent/logs",
        "export-log",
        "export-log-stage",
        "feedback/logs",
        "backup",
        "v2-legacy-backup",
    ]
}

/// Deletes generated targets under one validated root. Returns the number of removed entries;
/// missing paths are not errors. Each entry is re-checked against the root before removal, and
/// symlinks are never followed.
pub fn delete_generated_in_root(root: &Path, relative_targets: &[&str]) -> Result<usize, String> {
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|error| format!("failed to resolve clear target: {error}"))?;
    let mut deleted = 0usize;
    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    for relative in relative_targets {
        let candidate = canonical_root.join(relative);
        let Ok(metadata) = std::fs::symlink_metadata(&candidate) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            let _ = std::fs::remove_file(&candidate);
            deleted += 1;
            continue;
        }
        let Ok(resolved) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !resolved.starts_with(&canonical_root) || !visited.insert(resolved.clone()) {
            continue;
        }
        let result = if metadata.is_dir() {
            std::fs::remove_dir_all(&resolved)
        } else {
            std::fs::remove_file(&resolved)
        };
        if let Err(error) = result {
            eprintln!(
                "witcode: clearAllData skipped {}: {error}",
                resolved.display()
            );
        } else {
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Writes the restart marker atomically inside the active v2 config directory.
pub fn write_pending_marker(config_dir: &Path, at_ms: u64) -> Result<PathBuf, String> {
    let path = config_dir.join(CLEAR_MARKER_FILE);
    settings::write_json_atomic(&path, &json!({ "version": 1, "createdAt": at_ms }))?;
    Ok(path)
}

/// Reads a valid pending marker. Corrupt or old-version markers are ignored (and consumed) so a
/// bad file can never block startup.
pub fn read_pending_marker(config_dir: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(config_dir.join(CLEAR_MARKER_FILE)) else {
        return false;
    };
    matches!(
        serde_json::from_str::<serde_json::Value>(&raw),
        Ok(value) if value.get("version").and_then(serde_json::Value::as_u64) == Some(1)
    )
}

/// Startup hook: performs the pending clear with best-effort deletion and removes the marker.
/// Called before PlatformManager::initialize and before any Host/service initialization.
pub fn run_pending_clear(app: &AppHandle) {
    let Some(config_dir) = system::resolve_config_dir(app) else {
        return;
    };
    if !read_pending_marker(&config_dir) {
        return;
    }
    let Some(home) = system::resolve_home_dir(app) else {
        return;
    };
    let relative = generated_relative_targets();
    for root in reset_targets(&home) {
        if !is_safe_reset_target(&root, &home) {
            eprintln!(
                "witcode: clearAllData refused unsafe target {}",
                root.display()
            );
            continue;
        }
        match delete_generated_in_root(&root, &relative) {
            Ok(deleted) => eprintln!(
                "witcode: clearAllData removed {deleted} generated entries in {}",
                root.display()
            ),
            Err(error) => eprintln!("witcode: clearAllData failed: {error}"),
        }
    }
    if let Err(error) = std::fs::remove_file(config_dir.join(CLEAR_MARKER_FILE)) {
        eprintln!("witcode: clearAllData could not remove marker: {error}");
    }
}

/// Confirmation copy: explicit, in both supported locales, that the action is irreversible and
/// that data is cleared on restart.
fn confirm_copy(locale: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    if locale == "zh-CN" {
        (
            "清除所有数据？",
            "此操作不可撤销。应用将重启并删除会话、配置、缓存、日志、导出与备份；\
             保留手写的 AGENTS.md、workflows、commands、skills、plugins 和 runtimes。",
            "清除并重启",
            "取消",
        )
    } else {
        (
            "Clear all data?",
            "This cannot be undone. WitCode will restart and delete sessions, settings, cache, \
             logs, exports and backups. Hand-written AGENTS.md, workflows, commands, skills, \
             plugins and runtimes are preserved.",
            "Clear and restart",
            "Cancel",
        )
    }
}

/// Native confirmation with Cancel as the default. On Windows the shared Win32 helper sets
/// `MB_DEFBUTTON2`; on other platforms the platform dialog only confirms an explicit Ok/Custom
/// result, and dismissal/error defaults to `false` (fail-closed).
pub async fn confirm_clear_all_data(app: &AppHandle) -> bool {
    let locale = app
        .state::<crate::platform::PlatformManager>()
        .current_locale();
    let (title, message, confirm_label, cancel_label) = confirm_copy(&locale);
    dialogs::confirm_destructive_action(app, title, message, confirm_label, cancel_label)
        .await
        .unwrap_or(false)
}

/// Command entry: resolve roots, confirm, best-effort browser-data clear, atomically write the
/// restart marker, then restart. Cancellation and every error path leave data untouched.
pub async fn clear_all_data(app: &AppHandle) -> Result<serde_json::Value, String> {
    let home = system::resolve_home_dir(app)
        .ok_or_else(|| "clearAllData: home directory is unavailable".to_owned())?;
    let config_dir = system::resolve_config_dir(app)
        .ok_or_else(|| "clearAllData: config directory is unavailable".to_owned())?;

    let roots = reset_targets(&home);
    if roots.is_empty() || !roots.iter().all(|root| is_safe_reset_target(root, &home)) {
        return Err("clearAllData: no safe data directory to clear".to_owned());
    }

    if !confirm_clear_all_data(app).await {
        return Ok(json!({ "cancelled": true }));
    }

    // Best effort: a browser clear failure must not prevent the data reset itself.
    if let Some(window) = app.get_webview_window("main") {
        if let Err(error) = window.clear_all_browsing_data() {
            eprintln!("witcode: clearAllData browsing data clear failed: {error}");
        }
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default();
    write_pending_marker(&config_dir, now)?;
    crate::platform::emit_platform_event(
        app,
        &app.state::<crate::platform::PlatformManager>(),
        "onSettingsChanged",
        serde_json::Value::Null,
    );
    // `restart()` never returns: the process is replaced. Keep the return type for the
    // command bridge but make the success path explicit only for cancellation.
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_targets_are_deduplicated_and_scoped_to_witcode_roots() {
        let home = Path::new("/home/test-user");
        let targets = reset_targets(home);
        assert_eq!(targets, vec![home.join(".witcode")]);
        assert!(targets
            .iter()
            .all(|target| is_safe_reset_target(target, home)));
    }

    #[test]
    fn safe_targets_reject_home_root_and_symlinks() {
        let home = Path::new("/home/test-user");
        assert!(!is_safe_reset_target(home, home));
        assert!(!is_safe_reset_target(Path::new("/"), home));
        assert!(!is_safe_reset_target(
            Path::new("/home/test-user/.witcode/v2"),
            home
        ));
        assert!(is_safe_reset_target(
            Path::new("/home/test-user/.witcode"),
            home
        ));
    }

    #[test]
    fn generated_targets_preserve_user_authored_paths() {
        let targets = generated_relative_targets();
        assert!(targets.contains(&"v2"));
        assert!(targets.contains(&"cli/db"));
        for preserved in ["AGENTS.md", "commands", "skills", "plugins", "runtimes"] {
            assert!(!targets.contains(&preserved), "must preserve {preserved}");
        }
    }

    #[test]
    fn marker_round_trips_and_rejects_unknown_versions() {
        let base = std::env::temp_dir().join(format!(
            "witcode-reset-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let config = base.join(".witcode").join("v2");
        std::fs::create_dir_all(&config).unwrap();
        assert!(!read_pending_marker(&config));
        let path = write_pending_marker(&config, 1234).unwrap();
        assert_eq!(path, config.join(CLEAR_MARKER_FILE));
        assert!(read_pending_marker(&config));
        std::fs::write(&path, r#"{"version":99}"#).unwrap();
        assert!(!read_pending_marker(&config));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn delete_generated_only_touches_contained_entries() {
        let base = std::env::temp_dir().join(format!(
            "witcode-reset-delete-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let root = base.join(".witcode");
        std::fs::create_dir_all(root.join("v2/logs")).unwrap();
        std::fs::write(root.join("v2/logs/app.log"), "log").unwrap();
        std::fs::create_dir_all(root.join("commands")).unwrap();
        std::fs::write(root.join("commands/my.md"), "keep").unwrap();
        std::fs::create_dir_all(root.join("cli/db")).unwrap();
        std::fs::write(root.join("cli/db/db.sqlite"), "db").unwrap();

        let deleted = delete_generated_in_root(&root, &generated_relative_targets()).unwrap();
        assert!(deleted >= 2);
        assert!(!root.join("v2/logs").exists());
        assert!(!root.join("cli/db").exists());
        assert!(root.join("commands/my.md").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
