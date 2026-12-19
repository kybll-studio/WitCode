//! Shared, live handle for preinstalled tools environment overrides.
//!
//! The installer runtime publishes availability only after it actually starts
//! successfully. Spawn points capture this handle early; after publication they
//! observe the bin directory and marker immediately, without mutating the
//! desktop process environment with `std::env::set_var`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Marker set only when the preinstalled tools installer runtime is genuinely available.
pub const WITCODE_PREINSTALLED_TOOLS_AVAILABLE_ENV: &str = "WITCODE_PREINSTALLED_TOOLS_AVAILABLE";

/// Prepends `entry` to a PATH-style value, with no process-global mutation.
///
/// Mirrors `std::env::join_paths` semantics: entries containing a platform path
/// separator are quoted; a `"` in an entry is rejected rather than silently
/// producing an ambiguous PATH.
pub fn prepend_path_entry(entry: &Path, current: Option<&OsStr>) -> Result<OsString, String> {
    let mut entries = vec![entry.to_path_buf()];
    if let Some(current) = current.filter(|value| !value.is_empty()) {
        entries.extend(std::env::split_paths(current).filter(|existing| existing != entry));
    }
    std::env::join_paths(entries)
        .map_err(|_| "preinstalled tools bin dir cannot be joined into PATH".to_owned())
}

/// Extra candidate directories published to child processes, PATH-style.
pub const WITCODE_PREINSTALLED_TOOLS_CANDIDATE_DIRS_ENV: &str =
    "WITCODE_PREINSTALLED_TOOLS_CANDIDATE_DIRS";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PreinstalledEnvironmentState {
    release_bin_dir: Option<PathBuf>,
    available: bool,
}

/// Shared handle whose clones observe the same installer-backed state.
#[derive(Debug, Clone, Default)]
pub struct PreinstalledEnvironment {
    state: Arc<RwLock<PreinstalledEnvironmentState>>,
}

impl PartialEq for PreinstalledEnvironment {
    fn eq(&self, other: &Self) -> bool {
        self.snapshot() == other.snapshot()
    }
}

impl Eq for PreinstalledEnvironment {}

impl PreinstalledEnvironment {
    /// Creates a handle. `available` must only be true after the installer
    /// runtime has actually started; there is no constructor that sets the
    /// availability marker from a path alone.
    pub fn new(release_bin_dir: Option<PathBuf>, available: bool) -> Self {
        Self {
            state: Arc::new(RwLock::new(PreinstalledEnvironmentState {
                release_bin_dir,
                available,
            })),
        }
    }

    /// Snapshot for a failed or unavailable installer: never injects a marker or PATH.
    pub fn unavailable(release_bin_dir: Option<PathBuf>) -> Self {
        Self::new(release_bin_dir, false)
    }

    fn snapshot(&self) -> PreinstalledEnvironmentState {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Whether the installer runtime is currently available.
    pub fn available(&self) -> bool {
        self.snapshot().available
    }

    /// Candidate bin directory, present whether or not tools are installed.
    pub fn release_bin_dir(&self) -> Option<PathBuf> {
        self.snapshot().release_bin_dir
    }

    /// Publishes an available snapshot to every clone of this handle.
    /// Callers must only invoke this after the installer really started.
    pub fn publish_available(&self, release_bin_dir: PathBuf) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.release_bin_dir = Some(release_bin_dir);
        state.available = true;
    }

    /// Resolves a binary from the candidate bin directory first, then PATH.
    pub fn locate_in_candidates_or_path(
        &self,
        name: &str,
        path: Option<&OsStr>,
    ) -> Option<PathBuf> {
        if name.is_empty() {
            return None;
        }
        let snapshot = self.snapshot();
        if let Some(dir) = &snapshot.release_bin_dir {
            if let Some(found) = locate_in_directory(dir, name) {
                return Some(found);
            }
        }
        let path = path?;
        for dir in std::env::split_paths(path) {
            if let Some(found) = locate_in_directory(&dir, name) {
                return Some(found);
            }
        }
        None
    }

    /// Final environment entries to apply to a child process, highest priority.
    /// No entries are emitted while the installer runtime is unavailable.
    pub fn child_env_overrides(&self) -> Result<Vec<(String, OsString)>, String> {
        self.child_env_overrides_with_path(std::env::var_os("PATH").as_deref())
    }

    /// Overrides for a child whose environment is built from an explicit allowlist.
    /// If the child has no PATH entry, no PATH override is emitted: MCP/extension
    /// children keep their existing `env_clear()` semantics rather than inheriting
    /// the desktop process PATH. The marker is still only set when available.
    pub fn child_env_overrides_with_configured_path(
        &self,
        configured_path: Option<&str>,
    ) -> Result<Vec<(String, OsString)>, String> {
        let mut overrides = self.child_env_overrides_with_path(configured_path.map(OsStr::new))?;
        if configured_path.is_none() {
            overrides.retain(|(key, _)| key != "PATH");
        }
        Ok(overrides)
    }

    /// Explicit override entries using the supplied parent PATH snapshot.
    pub fn child_env_overrides_with_path(
        &self,
        parent_path: Option<&OsStr>,
    ) -> Result<Vec<(String, OsString)>, String> {
        let snapshot = self.snapshot();
        if !snapshot.available {
            return Ok(Vec::new());
        }
        let mut overrides = Vec::new();
        if let Some(dir) = &snapshot.release_bin_dir {
            if !dir.as_os_str().is_empty() {
                overrides.push(("PATH".to_owned(), prepend_path_entry(dir, parent_path)?));
                overrides.push((
                    WITCODE_PREINSTALLED_TOOLS_CANDIDATE_DIRS_ENV.to_owned(),
                    dir.as_os_str().to_os_string(),
                ));
            }
        }
        overrides.push((
            WITCODE_PREINSTALLED_TOOLS_AVAILABLE_ENV.to_owned(),
            "1".into(),
        ));
        Ok(overrides)
    }

    /// Applies the snapshot over an existing named-overrides map. Used by the
    /// terminal service, whose environment is carried as `Vec<(String, String)>`.
    pub fn apply_to_string_env(&self, entries: &mut Vec<(String, String)>) -> Result<(), String> {
        for (key, value) in self.child_env_overrides()? {
            let value = value.to_string_lossy().into_owned();
            if let Some(existing) = entries
                .iter_mut()
                .find(|(candidate, _)| env_key_eq(candidate, &key))
            {
                existing.1 = value;
            } else {
                entries.push((key, value));
            }
        }
        Ok(())
    }

    /// Shared snapshot handle installed on host/child config structs.
    pub fn shared(self) -> Arc<Self> {
        Arc::new(self)
    }
}

fn env_key_eq(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// Searches a single directory for `name`, honoring Windows executable suffixes.
fn locate_in_directory(directory: &Path, name: &str) -> Option<PathBuf> {
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat", ".com"]
    } else {
        &[""]
    };
    for extension in extensions {
        let candidate = directory.join(format!("{name}{extension}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_snapshot_emits_no_marker_or_path() {
        let snapshot = PreinstalledEnvironment::new(Some(PathBuf::from("/tmp/bin")), false);
        assert!(snapshot
            .child_env_overrides()
            .expect("overrides")
            .is_empty());
        let mut env = vec![("PATH".to_owned(), "original".to_owned())];
        snapshot.apply_to_string_env(&mut env).expect("apply env");
        assert_eq!(env, vec![("PATH".to_owned(), "original".to_owned())]);
    }

    #[test]
    fn available_snapshot_prepends_bin_and_sets_marker() {
        let snapshot = PreinstalledEnvironment::new(Some(PathBuf::from("preinstalled-bin")), true);
        let overrides: std::collections::HashMap<_, _> = snapshot
            .child_env_overrides_with_path(Some(OsStr::new("original")))
            .expect("child overrides")
            .into_iter()
            .collect();
        let path = overrides.get("PATH").expect("PATH override");
        let entries: Vec<_> = std::env::split_paths(path).collect();
        assert_eq!(
            entries.first().map(PathBuf::as_path),
            Some(Path::new("preinstalled-bin"))
        );
        assert_eq!(
            overrides
                .get(WITCODE_PREINSTALLED_TOOLS_AVAILABLE_ENV)
                .unwrap(),
            "1"
        );
        assert_eq!(
            overrides
                .get(WITCODE_PREINSTALLED_TOOLS_CANDIDATE_DIRS_ENV)
                .unwrap(),
            "preinstalled-bin"
        );
    }

    #[test]
    fn early_capture_observes_later_successful_publication() {
        let handle = PreinstalledEnvironment::default();
        let early_clone = handle.clone();
        assert!(early_clone
            .child_env_overrides()
            .expect("overrides")
            .is_empty());
        handle.publish_available(PathBuf::from("published-bin"));
        let overrides: std::collections::HashMap<_, _> = early_clone
            .child_env_overrides_with_path(Some(OsStr::new("original")))
            .expect("overrides")
            .into_iter()
            .collect();
        let entries: Vec<_> = std::env::split_paths(overrides.get("PATH").expect("PATH")).collect();
        assert_eq!(
            entries.first().map(PathBuf::as_path),
            Some(Path::new("published-bin"))
        );
        assert_eq!(
            overrides
                .get(WITCODE_PREINSTALLED_TOOLS_AVAILABLE_ENV)
                .unwrap(),
            "1"
        );
    }

    #[test]
    fn configured_path_overrides_prepend_without_inheriting_host_path() {
        let handle = PreinstalledEnvironment::new(Some(PathBuf::from("candidate-bin")), true);
        let with_configured = handle
            .child_env_overrides_with_configured_path(Some("original"))
            .expect("overrides");
        let path = with_configured
            .iter()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value)
            .expect("PATH override");
        let entries: Vec<_> = std::env::split_paths(path).collect();
        assert_eq!(
            entries.first().map(PathBuf::as_path),
            Some(Path::new("candidate-bin"))
        );
        assert!(
            entries.iter().any(|entry| entry == Path::new("original")),
            "configured PATH must be preserved after the preinstalled bin directory"
        );

        let without_configured = handle
            .child_env_overrides_with_configured_path(None)
            .expect("overrides");
        assert!(
            without_configured.iter().all(|(key, _)| key != "PATH"),
            "absent configured PATH must not inherit the host PATH"
        );
        assert!(without_configured.iter().any(|(key, value)| {
            key == WITCODE_PREINSTALLED_TOOLS_AVAILABLE_ENV && value == "1"
        }));
        assert!(without_configured.iter().any(|(key, value)| {
            key == WITCODE_PREINSTALLED_TOOLS_CANDIDATE_DIRS_ENV && value == "candidate-bin"
        }));
    }

    #[test]
    fn candidate_lookup_prefers_bin_directory() {
        let root = std::env::temp_dir().join(format!(
            "witcode-preinstalled-env-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let candidate = root.join("bin");
        std::fs::create_dir_all(&candidate).expect("create bin");
        let tool = candidate.join(if cfg!(windows) { "tool.cmd" } else { "tool" });
        std::fs::write(&tool, b"test").expect("write tool");
        let snapshot = PreinstalledEnvironment::new(Some(candidate.clone()), false);
        assert_eq!(
            snapshot.locate_in_candidates_or_path("tool", None),
            Some(tool)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
