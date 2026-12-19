//! Download bookkeeping and filesystem path helpers for the G8 B2 embedded-browser bridge.
//!
//! The pure-logic [`witcode_browser::downloads::DownloadManager`] owns the policy (limits,
//! dangerous files, save dialogs, forbidden roots). This module only holds the bridge-side pending
//! download table and builds collision-free agent download paths under
//! `{data_root}/downloads/{tab}/{sanitized_name}`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use witcode_browser::tabs::TabId;

/// Maximum `-N` suffix tried when de-duplicating an agent download filename.
const MAX_UNIQUE_SUFFIX: u32 = 10_000;

/// What a pending engine download is waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PendingDownloadKind {
    /// Main-managed agent download tracked by `DownloadManager` record `record_id`.
    Agent { record_id: u64 },
    /// Human save dialog `request_id` held in `DownloadManager::pending_saves`.
    HumanSave { request_id: u64 },
}

/// Engine download awaiting progress/terminal events or a human save decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingDownload {
    pub tab_id: TabId,
    /// Engine guest key (equals `tab_id.as_str()`).
    pub key: String,
    /// Engine-assigned download id (also the `pending_downloads` map key).
    pub download_id: u64,
    pub kind: PendingDownloadKind,
    /// Wall-clock deadline (ms) for human save dialogs; `None` for agent downloads.
    pub deadline_ms: Option<u64>,
    /// Main-managed target path reserved for an agent download (released on terminal).
    pub path: Option<PathBuf>,
}

/// Directory holding main-managed agent downloads for one tab (`{data_root}/downloads/{tab}`).
///
/// Untrusted tab ids are mapped to a safe single path component so a renderer-chosen tab id can
/// never escape the downloads root.
#[cfg(test)]
// Test-only path helper kept for the platform-gated browser download suites.
#[allow(dead_code)]
pub(super) fn agent_download_dir(data_root: &Path, tab_id: &TabId) -> PathBuf {
    data_root
        .join("downloads")
        .join(safe_tab_dir_component(tab_id.as_str()))
}

/// Creates the per-tab download directory and returns a unique path for `name`.
///
/// `name` is expected to be already sanitized by `DownloadManager`; it is re-validated here as a
/// single filename component (no separators, no `.`/`..`, no reserved device names). Directory
/// creation, directory type and reparse-point checks fail closed.
#[cfg(test)]
pub(super) fn prepare_agent_download_path(
    data_root: &Path,
    tab_id: &TabId,
    name: &str,
) -> Result<PathBuf, String> {
    prepare_agent_download_path_reserved(data_root, tab_id, name, &HashSet::new())
}

/// Reserved-path aware variant: picks the first free target that is neither present on disk nor
/// already reserved by a concurrently pending agent download in the same tab.
#[cfg(test)]
pub(super) fn prepare_agent_download_path_reserved(
    data_root: &Path,
    tab_id: &TabId,
    name: &str,
    reserved: &HashSet<String>,
) -> Result<PathBuf, String> {
    validate_download_file_name(name)?;
    let dir = ensure_agent_download_dirs(data_root, tab_id)?;
    Ok(unique_download_path_reserved(&dir, name, reserved))
}

/// Creates and validates `data_root`, `data_root/downloads` and the per-tab directory one
/// segment at a time: every existing component must be a real directory (never a symlink or
/// reparse point), missing components are created individually, and the canonical tab directory
/// must stay physically under the canonical downloads and data roots. Returns the tab directory.
pub(super) fn ensure_agent_download_dirs(
    data_root: &Path,
    tab_id: &TabId,
) -> Result<PathBuf, String> {
    if data_root.as_os_str().is_empty() {
        return Err("download directory unavailable".to_owned());
    }
    let downloads_root = data_root.join("downloads");
    let tab_dir = downloads_root.join(safe_tab_dir_component(tab_id.as_str()));
    ensure_real_directory_chain(&tab_dir)?;
    let canon_root = std::fs::canonicalize(data_root)
        .map_err(|_| "download directory unavailable".to_owned())?;
    let canon_downloads = std::fs::canonicalize(&downloads_root)
        .map_err(|_| "download directory unavailable".to_owned())?;
    let canon_tab =
        std::fs::canonicalize(&tab_dir).map_err(|_| "download directory unavailable".to_owned())?;
    if !witcode_browser::url_policy::path_within_os(&canon_downloads, &canon_root)
        || !witcode_browser::url_policy::path_within_os(&canon_tab, &canon_downloads)
        || canon_tab == canon_downloads
    {
        return Err("download directory escapes the data root".to_owned());
    }
    Ok(tab_dir)
}

pub(super) fn ensure_real_directory_chain(path: &Path) -> Result<(), String> {
    use std::path::Component;
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err("download directory path must not contain '..'".to_owned())
            }
            Component::Normal(segment) => {
                current.push(segment);
                match std::fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        if !meta.is_dir() || is_reparse_point(&meta) {
                            return Err("download directory is not a real directory".to_owned());
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        match std::fs::create_dir(&current) {
                            Ok(()) => {}
                            Err(create_error)
                                if create_error.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(_) => return Err("failed to create download directory".to_owned()),
                        }
                        let meta = std::fs::symlink_metadata(&current)
                            .map_err(|_| "failed to inspect download directory".to_owned())?;
                        if !meta.is_dir() || is_reparse_point(&meta) {
                            return Err("download directory is not a real directory".to_owned());
                        }
                    }
                    Err(_) => {
                        return Err("failed to inspect download directory".to_owned());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Stable key used to reserve an agent download target path (case-folded on Windows).
pub(super) fn reserved_download_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        raw.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}

/// Picks the first free `{dir}/{name}` or `{dir}/{stem}-{n}.{ext}` path.
#[cfg(test)]
pub(super) fn unique_download_path(dir: &Path, name: &str) -> PathBuf {
    unique_download_path_reserved(dir, name, &HashSet::new())
}

pub(super) fn unique_download_path_reserved(
    dir: &Path,
    name: &str,
    reserved: &HashSet<String>,
) -> PathBuf {
    let candidate = dir.join(name);
    if !path_taken(&candidate, reserved) {
        return candidate;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    };
    for index in 1..=MAX_UNIQUE_SUFFIX {
        let file_name = match extension {
            Some(ext) => format!("{stem}-{index}.{ext}"),
            None => format!("{stem}-{index}"),
        };
        let candidate = dir.join(file_name);
        if !path_taken(&candidate, reserved) {
            return candidate;
        }
    }
    // Exhausting 10k suffixes is practically impossible; fall back to a UUID-tagged name.
    let fallback = match extension {
        Some(ext) => format!("{stem}-{}.{ext}", uuid::Uuid::new_v4()),
        None => format!("{stem}-{}", uuid::Uuid::new_v4()),
    };
    dir.join(fallback)
}

/// Maps a renderer-chosen tab id to a single safe path component.
///
/// Only lower-case ASCII alphanumerics plus `-` and `_` are kept verbatim (so no trailing
/// dots/spaces or case-folding collisions are possible). Every other id maps to `~{fnv16}`,
/// a shape no accepted literal id can produce, keeping per-tab directories collision-free.
fn safe_tab_dir_component(tab_id: &str) -> String {
    let safe = !tab_id.is_empty()
        && tab_id.len() <= 128
        && tab_id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        });
    if safe {
        tab_id.to_owned()
    } else {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in tab_id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("~{hash:016x}")
    }
}

#[cfg(test)]
fn validate_download_file_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.ends_with('.')
        || name != name.trim()
        || name.contains(['/', '\\', '\0', ':'])
        || name.chars().any(char::is_control)
    {
        return Err("invalid download file name".to_owned());
    }
    let stem = name.split('.').next().unwrap_or("").trim_end();
    if stem.is_empty() || witcode_browser::url_policy::is_windows_device_name(stem) {
        return Err("reserved download file name".to_owned());
    }
    Ok(())
}

fn path_taken(path: &Path, reserved: &HashSet<String>) -> bool {
    reserved.contains(&reserved_download_path_key(path)) || std::fs::symlink_metadata(path).is_ok()
}

fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: &str) -> TabId {
        TabId::new(id).unwrap()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witcode-browser-downloads-unit-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unique_download_path_appends_suffix_without_overwriting() {
        let dir = temp_dir("unique");
        let first = unique_download_path(&dir, "report.pdf");
        assert_eq!(first, dir.join("report.pdf"));
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(
            unique_download_path(&dir, "report.pdf"),
            dir.join("report-1.pdf")
        );
        std::fs::write(dir.join("report-1.pdf"), b"x").unwrap();
        assert_eq!(
            unique_download_path(&dir, "report.pdf"),
            dir.join("report-2.pdf")
        );
        assert_eq!(unique_download_path(&dir, "README"), dir.join("README"));
        std::fs::write(dir.join("README"), b"x").unwrap();
        assert_eq!(unique_download_path(&dir, "README"), dir.join("README-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_agent_download_path_stays_under_data_root_downloads() {
        let root = temp_dir("agent");
        let path = prepare_agent_download_path(&root, &tab("tab-1"), "a.txt").unwrap();
        assert_eq!(path, root.join("downloads").join("tab-1").join("a.txt"));
        assert!(path.parent().unwrap().is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hostile_tab_ids_and_names_cannot_escape_the_downloads_root() {
        let root = temp_dir("hostile");
        let path = prepare_agent_download_path(&root, &tab("..\\..\\evil"), "safe.txt").unwrap();
        let downloads_root = root.join("downloads");
        assert!(
            path.starts_with(&downloads_root),
            "path escaped downloads root: {}",
            path.display()
        );
        assert_eq!(path.parent().unwrap().parent().unwrap(), downloads_root);
        let dotdot = prepare_agent_download_path(&root, &tab(".."), "x").unwrap();
        assert_eq!(dotdot.parent().unwrap().parent().unwrap(), downloads_root);
        assert!(prepare_agent_download_path(&root, &tab("tab-1"), "../evil.txt").is_err());
        assert!(prepare_agent_download_path(&root, &tab("tab-1"), "CON.txt").is_err());
        assert!(prepare_agent_download_path(&root, &tab("tab-1"), "").is_err());
        assert_eq!(safe_tab_dir_component("tab-1"), "tab-1");
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in b"CON" {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        assert_eq!(safe_tab_dir_component("CON"), format!("~{hash:016x}"));
        // Trailing dots and upper-case ids are hashed and must never collide with a literal
        // lower-case id.
        assert!(safe_tab_dir_component("tab-1.").starts_with('~'));
        assert!(safe_tab_dir_component("TAB-1").starts_with('~'));
        assert_ne!(safe_tab_dir_component("tab-1."), "tab-1");
        assert_ne!(safe_tab_dir_component("TAB-1"), "tab-1");
        assert_eq!(
            validate_download_file_name("file."),
            Err("invalid download file name".to_owned())
        );
        assert_eq!(
            validate_download_file_name("file "),
            Err("invalid download file name".to_owned())
        );
        assert_eq!(
            validate_download_file_name(" file"),
            Err("invalid download file name".to_owned())
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
