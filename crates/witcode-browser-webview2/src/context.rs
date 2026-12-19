//! Per-ContextKind WebView2 data directory policy.
//!
//! `Default` tabs share one persistent profile directory; `Private` and `Preview` tabs get an
//! isolated directory per logical scope so storage/cookies never leak across contexts.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use crate::engine::ContextKind;
use crate::engine::DataClearKind;

/// Maximum length of the sanitized scope segment.
const MAX_SCOPE_SEGMENT: usize = 48;

/// Top-level managed context directory names under the browser data root.
pub const MANAGED_CONTEXT_SUBDIRS: [&str; 3] = ["default", "private", "preview"];

/// Known WebView2 cache directory names removed in [`DataClearKind::Cache`] mode. Cookies,
/// local storage, IndexedDB, permissions and service-worker scripts are preserved.
pub const CACHE_DIR_NAMES: [&str; 11] = [
    "Cache",
    "Code Cache",
    "GPUCache",
    "ShaderCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "DawnCache",
    "CacheStorage",
    "ScriptCache",
    "Media Cache",
    "Component Cache",
];

const MAX_CACHE_WALK_DEPTH: usize = 16;
const REMOVE_RETRY_ATTEMPTS: usize = 3;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Returns the WebView2 user data directory for `context`.
///
/// * `Default` → `<root>/default` (shared by all default-context tabs).
/// * `Private` → `<root>/private/<sanitized-scope>` (isolated per scope).
/// * `Preview` → `<root>/preview/<sanitized-scope>` (isolated per scope).
pub fn context_data_directory(root: &Path, context: ContextKind, scope: &str) -> PathBuf {
    match context {
        ContextKind::Default => root.join("default"),
        ContextKind::Private => root.join(context.as_str()).join(sanitize_scope(scope)),
        ContextKind::Preview => root.join(context.as_str()).join(sanitize_scope(scope)),
    }
}

/// Sanitizes an arbitrary scope (tab id) into a safe single path segment. Unknown characters are
/// replaced with `-`; a short FNV-1a suffix keeps distinct scopes from colliding after
/// sanitization.
pub fn sanitize_scope(scope: &str) -> String {
    let trimmed = scope.trim();
    if trimmed.is_empty() {
        return "default".to_owned();
    }
    let mut cleaned = String::new();
    for ch in trimmed.chars() {
        if cleaned.len() >= MAX_SCOPE_SEGMENT {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            cleaned.push(ch.to_ascii_lowercase());
        } else {
            cleaned.push('-');
        }
    }
    let cleaned = cleaned.trim_matches('-');
    let mut hash: u32 = 0x811c_9dc5;
    for byte in trimmed.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let base = if cleaned.is_empty() { "scope" } else { cleaned };
    format!("{base}-{hash:08x}")
}

/// Lists the existing, real managed top-level context directories under `root` (`default`,
/// `private`, `preview`). Top-level files (`tabs.sqlite3`, `site-permissions.json`,
/// `preview-signing.key`) and other directories (`downloads/`) are never returned. Symlink or
/// reparse-point entries are excluded; an empty or missing root yields an empty list.
pub fn managed_context_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for name in MANAGED_CONTEXT_SUBDIRS {
        let path = root.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_dir() && !is_reparse_point(&meta) {
                roots.push(path);
            }
        }
    }
    roots
}

/// Recovers the browser data root from a context data directory produced by
/// [`context_data_directory`] (`<root>/default` or `<root>/private/<scope>` /
/// `<root>/preview/<scope>`). Returns `None` for other shapes.
pub fn data_root_for_context_directory(data_directory: &Path) -> Option<PathBuf> {
    let name = data_directory.file_name()?;
    if name.eq_ignore_ascii_case("default") {
        return data_directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf);
    }
    let parent = data_directory.parent()?;
    let parent_name = parent.file_name()?;
    if parent_name.eq_ignore_ascii_case("private") || parent_name.eq_ignore_ascii_case("preview") {
        return parent
            .parent()
            .filter(|grand| !grand.as_os_str().is_empty())
            .map(Path::to_path_buf);
    }
    None
}

/// Clears managed WebView2 context directories under `root`.
///
/// * [`DataClearKind::All`] removes each real managed context directory (`default`, each
///   `private/*` scope, each `preview/*` scope) except those overlapping `active_dirs` (active
///   guests are cleared through their WebView2 profile API instead).
/// * [`DataClearKind::Cache`] removes only known WebView2 cache subdirectories (see
///   [`CACHE_DIR_NAMES`]); cookies, DOM storage and top-level files are untouched.
///
/// Every deletion target is canonicalized and must stay inside the canonical `root` and inside
/// one of [`MANAGED_CONTEXT_SUBDIRS`]; symlink/reparse points are refused instead of followed.
/// Top-level files and `downloads/` are never touched. Any failure is returned as an error and
/// never reported as success.
pub fn clear_context_data(
    root: &Path,
    kind: DataClearKind,
    active_dirs: &[PathBuf],
) -> Result<(), String> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) => {
            if is_reparse_point(&meta) {
                return Err(format!(
                    "refusing to clean managed data root symlink/reparse point: {}",
                    root.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "managed data root is not a directory: {}",
                    root.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "read managed data root {} failed: {error}",
                root.display()
            ))
        }
    }
    let root_canon = std::fs::canonicalize(root)
        .map_err(|error| format!("canonicalize data root {} failed: {error}", root.display()))?;
    let active: Vec<PathBuf> = active_dirs
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .collect();
    let mut errors = Vec::new();
    for name in MANAGED_CONTEXT_SUBDIRS {
        let top = root.join(name);
        let meta = match std::fs::symlink_metadata(&top) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                errors.push(format!("metadata {} failed: {error}", top.display()));
                continue;
            }
        };
        if is_reparse_point(&meta) {
            errors.push(format!(
                "refusing to clean symlink/reparse context root: {}",
                top.display()
            ));
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        let top_canon = match canonical_managed_dir(&root_canon, &top) {
            Ok(path) => path,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        match kind {
            DataClearKind::All => {
                clear_all_managed_root(&root_canon, &top_canon, &top, &active, &mut errors)
            }
            DataClearKind::Cache => {
                if active.iter().any(|dir| dir == &top_canon) {
                    continue;
                }
                prune_cache_tree(&root_canon, &top_canon, &top_canon, &active, 0, &mut errors);
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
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

fn overlaps(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn canonical_managed_dir(root_canon: &Path, path: &Path) -> Result<PathBuf, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("metadata {} failed: {error}", path.display()))?;
    if is_reparse_point(&meta) {
        return Err(format!(
            "refusing to clean symlink/reparse point: {}",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "managed context path is not a directory: {}",
            path.display()
        ));
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|error| format!("canonicalize {} failed: {error}", path.display()))?;
    if !canon.starts_with(root_canon) || canon == root_canon {
        return Err(format!(
            "refusing to clean path outside managed data root: {}",
            path.display()
        ));
    }
    let relative = canon.strip_prefix(root_canon).unwrap_or(&canon);
    let first = relative
        .components()
        .next()
        .and_then(|component| component.as_os_str().to_str())
        .unwrap_or_default();
    if !MANAGED_CONTEXT_SUBDIRS
        .iter()
        .any(|name| first.eq_ignore_ascii_case(name))
    {
        return Err(format!(
            "refusing to clean non-context path: {}",
            path.display()
        ));
    }
    Ok(canon)
}

fn ensure_no_reparse_descendants(dir: &Path, depth: usize) -> Result<(), String> {
    if depth > MAX_CACHE_WALK_DEPTH {
        return Err(format!(
            "managed context directory is nested too deeply: {}",
            dir.display()
        ));
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("read_dir {} failed: {error}", dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("read_dir {} failed: {error}", dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("metadata {} failed: {error}", path.display()))?;
        if is_reparse_point(&meta) {
            return Err(format!(
                "refusing to delete symlink/reparse point inside managed context: {}",
                path.display()
            ));
        }
        if meta.is_dir() {
            ensure_no_reparse_descendants(&path, depth + 1)?;
        }
    }
    Ok(())
}

fn remove_dir_all_checked(path: &Path, root_canon: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("metadata {} failed: {error}", path.display())),
    };
    if is_reparse_point(&meta) {
        return Err(format!(
            "refusing to delete symlink/reparse point: {}",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "refusing to delete non-directory managed path: {}",
            path.display()
        ));
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|error| format!("canonicalize {} failed: {error}", path.display()))?;
    if !canon.starts_with(root_canon) || canon == root_canon {
        return Err(format!(
            "refusing to delete path outside managed data root: {}",
            path.display()
        ));
    }
    ensure_no_reparse_descendants(&canon, 0)?;
    let mut last_error = None;
    for attempt in 0..REMOVE_RETRY_ATTEMPTS {
        match std::fs::remove_dir_all(&canon) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < REMOVE_RETRY_ATTEMPTS {
                    std::thread::sleep(REMOVE_RETRY_DELAY);
                }
            }
        }
    }
    Err(format!(
        "remove {} failed after {REMOVE_RETRY_ATTEMPTS} attempts: {}",
        path.display(),
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "unknown error".to_owned())
    ))
}

fn remove_file_checked(path: &Path, root_canon: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("metadata {} failed: {error}", path.display())),
    };
    if is_reparse_point(&meta) {
        return Err(format!(
            "refusing to delete symlink/reparse point: {}",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "refusing to delete unexpected managed entry: {}",
            path.display()
        ));
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|error| format!("canonicalize {} failed: {error}", path.display()))?;
    if !canon.starts_with(root_canon) || canon == root_canon {
        return Err(format!(
            "refusing to delete path outside managed data root: {}",
            path.display()
        ));
    }
    match std::fs::remove_file(&canon) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {} failed: {error}", path.display())),
    }
}

fn clear_all_managed_root(
    root_canon: &Path,
    top_canon: &Path,
    top: &Path,
    active: &[PathBuf],
    errors: &mut Vec<String>,
) {
    let is_namespace = top.file_name().is_some_and(|name| {
        name.eq_ignore_ascii_case("private") || name.eq_ignore_ascii_case("preview")
    });
    if !is_namespace {
        if active.iter().any(|dir| overlaps(dir, top_canon)) {
            return;
        }
        if let Err(error) = remove_dir_all_checked(top, root_canon) {
            errors.push(error);
        }
        return;
    }
    let entries = match std::fs::read_dir(top_canon) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            errors.push(format!("read_dir {} failed: {error}", top.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!("read_dir {} failed: {error}", top.display()));
                continue;
            }
        };
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                errors.push(format!("metadata {} failed: {error}", path.display()));
                continue;
            }
        };
        if is_reparse_point(&meta) {
            errors.push(format!(
                "refusing to delete symlink/reparse point inside managed context: {}",
                path.display()
            ));
            continue;
        }
        let canon = match std::fs::canonicalize(&path) {
            Ok(canon) => canon,
            Err(error) => {
                errors.push(format!("canonicalize {} failed: {error}", path.display()));
                continue;
            }
        };
        if !canon.starts_with(top_canon) || !canon.starts_with(root_canon) || canon == top_canon {
            errors.push(format!(
                "refusing to delete path outside managed context root: {}",
                path.display()
            ));
            continue;
        }
        if active.iter().any(|dir| overlaps(dir, &canon)) {
            continue;
        }
        if meta.is_dir() {
            if let Err(error) = remove_dir_all_checked(&path, root_canon) {
                errors.push(error);
            }
        } else if let Err(error) = remove_file_checked(&path, root_canon) {
            errors.push(error);
        }
    }
    let has_active_descendant = active.iter().any(|dir| dir.starts_with(top_canon));
    if !has_active_descendant {
        match std::fs::remove_dir(top_canon) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => errors.push(format!("remove {} failed: {error}", top.display())),
        }
    }
}

fn prune_cache_tree(
    root_canon: &Path,
    top_canon: &Path,
    dir: &Path,
    active: &[PathBuf],
    depth: usize,
    errors: &mut Vec<String>,
) {
    if depth > MAX_CACHE_WALK_DEPTH {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            errors.push(format!("read_dir {} failed: {error}", dir.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!("read_dir {} failed: {error}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                errors.push(format!("metadata {} failed: {error}", path.display()));
                continue;
            }
        };
        if is_reparse_point(&meta) {
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        let canon = match std::fs::canonicalize(&path) {
            Ok(canon) => canon,
            Err(error) => {
                errors.push(format!("canonicalize {} failed: {error}", path.display()));
                continue;
            }
        };
        if !canon.starts_with(top_canon) || !canon.starts_with(root_canon) {
            errors.push(format!(
                "refusing to clean path outside managed context root: {}",
                path.display()
            ));
            continue;
        }
        if active.iter().any(|active_dir| overlaps(active_dir, &canon)) {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if CACHE_DIR_NAMES
            .iter()
            .any(|cache| cache.eq_ignore_ascii_case(name))
        {
            if let Err(error) = remove_dir_all_checked(&path, root_canon) {
                errors.push(error);
            }
            continue;
        }
        prune_cache_tree(root_canon, top_canon, &canon, active, depth + 1, errors);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_context_shares_one_directory() {
        let root = Path::new("C:/data/browser");
        let a = context_data_directory(root, ContextKind::Default, "tab-a");
        let b = context_data_directory(root, ContextKind::Default, "tab-b");
        assert_eq!(a, b);
        assert_eq!(a, root.join("default"));
    }

    #[test]
    fn private_and_preview_contexts_are_isolated_per_scope() {
        let root = Path::new("C:/data/browser");
        let private_a = context_data_directory(root, ContextKind::Private, "tab-a");
        let private_b = context_data_directory(root, ContextKind::Private, "tab-b");
        let preview_a = context_data_directory(root, ContextKind::Preview, "tab-a");
        assert_ne!(private_a, private_b);
        assert_ne!(private_a, preview_a);
        assert!(private_a.starts_with(root.join("private")));
        assert!(preview_a.starts_with(root.join("preview")));
    }

    #[test]
    fn sanitize_scope_blocks_traversal_and_separates_collisions() {
        let escaped = sanitize_scope("../../etc/passwd");
        assert!(!escaped.contains('/'));
        assert!(!escaped.contains('\\'));
        assert!(!escaped.contains(".."));
        assert_eq!(sanitize_scope(""), "default");
        let a = sanitize_scope("tab/1");
        let b = sanitize_scope("tab:1");
        assert_ne!(a, b);
        assert_eq!(sanitize_scope("tab/1"), a);
        assert!(sanitize_scope(&"a".repeat(200)).len() <= MAX_SCOPE_SEGMENT + 9);
    }

    #[test]
    fn context_from_partition_and_url() {
        assert_eq!(ContextKind::from_partition(None), ContextKind::Default);
        assert_eq!(
            ContextKind::from_partition(Some("persist:witcode-embedded-browser")),
            ContextKind::Default
        );
        assert_eq!(
            ContextKind::from_partition(Some("private:session-1")),
            ContextKind::Private
        );
        assert_eq!(
            ContextKind::from_url("witcode-html://1.aa.bb/x"),
            ContextKind::Preview
        );
        assert_eq!(ContextKind::from_url("about:blank"), ContextKind::Default);
    }

    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let seq = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir()
                .join(format!("witcode-wv2-{tag}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn managed_context_roots_lists_only_existing_managed_dirs() {
        let temp = TempRoot::new("roots");
        let root = temp.path();
        assert!(managed_context_roots(root).is_empty());
        write_file(&root.join("tabs.sqlite3"), "db");
        write_file(&root.join("site-permissions.json"), "{}");
        write_file(&root.join("preview-signing.key"), "key");
        std::fs::create_dir_all(root.join("downloads")).unwrap();
        assert!(managed_context_roots(root).is_empty());

        std::fs::create_dir_all(root.join("default")).unwrap();
        std::fs::create_dir_all(root.join("preview")).unwrap();
        std::fs::create_dir_all(root.join("private")).unwrap();
        assert_eq!(
            managed_context_roots(root),
            vec![
                root.join("default"),
                root.join("private"),
                root.join("preview")
            ]
        );
        let empty = TempRoot::new("roots-empty");
        assert!(managed_context_roots(empty.path()).is_empty());
    }

    #[test]
    fn data_root_is_recovered_from_context_directories() {
        let root = Path::new("C:/data/browser");
        assert_eq!(
            data_root_for_context_directory(&root.join("default")),
            Some(root.to_path_buf())
        );
        assert_eq!(
            data_root_for_context_directory(&root.join("private").join("tab-abc")),
            Some(root.to_path_buf())
        );
        assert_eq!(
            data_root_for_context_directory(&root.join("preview").join("tab-abc")),
            Some(root.to_path_buf())
        );
        assert_eq!(
            data_root_for_context_directory(Path::new("C:/data/other/tab")),
            None
        );
    }

    #[test]
    fn clear_all_removes_only_inactive_managed_contexts_and_keeps_top_level_files() {
        let temp = TempRoot::new("clear-all");
        let root = temp.path();
        write_file(&root.join("tabs.sqlite3"), "db");
        write_file(&root.join("site-permissions.json"), "{}");
        write_file(&root.join("preview-signing.key"), "key");
        write_file(&root.join("downloads").join("keep.bin"), "download");
        write_file(&root.join("other").join("keep.txt"), "other");
        write_file(
            &root.join("default").join("EBWebView").join("data.bin"),
            "d",
        );
        write_file(
            &root
                .join("private")
                .join("scope-a")
                .join("EBWebView")
                .join("data.bin"),
            "a",
        );
        write_file(
            &root
                .join("private")
                .join("scope-b")
                .join("EBWebView")
                .join("data.bin"),
            "b",
        );
        write_file(
            &root
                .join("preview")
                .join("scope-p")
                .join("EBWebView")
                .join("data.bin"),
            "p",
        );

        let active = vec![root.join("default")];
        clear_context_data(root, DataClearKind::All, &active).unwrap();
        assert!(root.join("default").join("EBWebView").exists());
        assert!(!root.join("private").exists());
        assert!(!root.join("preview").exists());
        assert!(root.join("tabs.sqlite3").exists());
        assert!(root.join("site-permissions.json").exists());
        assert!(root.join("preview-signing.key").exists());
        assert!(root.join("downloads").join("keep.bin").exists());
        assert!(root.join("other").join("keep.txt").exists());

        // Active private scope is kept while the inactive sibling scope is removed.
        write_file(
            &root
                .join("private")
                .join("active")
                .join("EBWebView")
                .join("data.bin"),
            "a",
        );
        write_file(
            &root
                .join("private")
                .join("idle")
                .join("EBWebView")
                .join("data.bin"),
            "i",
        );
        let active_private = vec![root.join("private").join("active")];
        clear_context_data(root, DataClearKind::All, &active_private).unwrap();
        assert!(root.join("private").join("active").exists());
        assert!(!root.join("private").join("idle").exists());

        // With no active guests the remaining managed contexts are removed; top-level survives.
        clear_context_data(root, DataClearKind::All, &[]).unwrap();
        assert!(!root.join("default").exists());
        assert!(!root.join("private").exists());
        assert!(root.join("tabs.sqlite3").exists());
        assert!(root.join("downloads").join("keep.bin").exists());
    }

    #[test]
    fn clear_cache_removes_only_known_cache_dirs_and_skips_active_profiles() {
        let temp = TempRoot::new("clear-cache");
        let root = temp.path();
        write_file(&root.join("tabs.sqlite3"), "db");
        write_file(&root.join("downloads").join("keep.bin"), "download");
        let default_root = root.join("default").join("EBWebView");
        write_file(
            &default_root.join("Default").join("Cache").join("c.bin"),
            "cache",
        );
        write_file(
            &default_root
                .join("Default")
                .join("Code Cache")
                .join("c.bin"),
            "code",
        );
        write_file(&default_root.join("GPUCache").join("g.bin"), "gpu");
        write_file(
            &default_root
                .join("Default")
                .join("Local Storage")
                .join("leveldb")
                .join("data"),
            "storage",
        );
        write_file(&default_root.join("Default").join("Cookies"), "cookies");
        let active_scope = root.join("private").join("active");
        write_file(
            &active_scope
                .join("EBWebView")
                .join("Default")
                .join("Cache")
                .join("c.bin"),
            "active-cache",
        );
        let idle_scope = root.join("preview").join("idle");
        let idle_webview = idle_scope.join("EBWebView");
        write_file(
            &idle_webview.join("Default").join("Cache").join("c.bin"),
            "idle-cache",
        );
        write_file(
            &idle_webview
                .join("Default")
                .join("Service Worker")
                .join("CacheStorage")
                .join("c.bin"),
            "sw-cache",
        );
        write_file(
            &idle_webview
                .join("Default")
                .join("Service Worker")
                .join("script.js"),
            "sw-script",
        );

        let active = vec![active_scope.clone()];
        clear_context_data(root, DataClearKind::Cache, &active).unwrap();
        assert!(!default_root.join("Default").join("Cache").exists());
        assert!(!default_root.join("Default").join("Code Cache").exists());
        assert!(!default_root.join("GPUCache").exists());
        assert!(default_root
            .join("Default")
            .join("Local Storage")
            .join("leveldb")
            .join("data")
            .exists());
        assert!(default_root.join("Default").join("Cookies").exists());
        assert!(active_scope
            .join("EBWebView")
            .join("Default")
            .join("Cache")
            .join("c.bin")
            .exists());
        assert!(!idle_webview.join("Default").join("Cache").exists());
        assert!(!idle_webview
            .join("Default")
            .join("Service Worker")
            .join("CacheStorage")
            .exists());
        assert!(idle_webview
            .join("Default")
            .join("Service Worker")
            .join("script.js")
            .exists());
        assert!(root.join("tabs.sqlite3").exists());
        assert!(root.join("downloads").join("keep.bin").exists());
    }

    #[test]
    fn clear_rejects_non_directory_root_and_paths_outside_managed_roots() {
        let temp = TempRoot::new("clear-safety");
        let file_root = temp.path().join("file-root");
        write_file(&file_root, "not a dir");
        assert!(clear_context_data(&file_root, DataClearKind::All, &[]).is_err());
        let missing = temp.path().join("missing-root");
        assert!(clear_context_data(&missing, DataClearKind::All, &[]).is_ok());

        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write_file(&outside.join("victim.txt"), "keep");
        let root_canon = std::fs::canonicalize(&root).unwrap();
        assert!(canonical_managed_dir(&root_canon, &outside).is_err());
        assert!(canonical_managed_dir(&root_canon, &root.join("other")).is_err());
        assert!(root.join("other").exists());
        assert!(outside.join("victim.txt").exists());

        #[cfg(windows)]
        {
            let symlink_root = temp.path().join("symlink-root");
            std::fs::create_dir_all(&symlink_root).unwrap();
            let link = symlink_root.join("default");
            if std::os::windows::fs::symlink_dir(&outside, &link).is_ok() {
                let error = clear_context_data(&symlink_root, DataClearKind::All, &[]).unwrap_err();
                assert!(error.contains("symlink") || error.contains("reparse"));
                assert!(outside.join("victim.txt").exists());
            }
        }
    }
}
