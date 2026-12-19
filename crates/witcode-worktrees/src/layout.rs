//! Managed worktree directory layout and path-safety helpers.
//!
//! Mirrors `packages/shared/src/managed-worktree/layout.ts` (pure path math) plus
//! the path containment guards used by the native git backend. Callers that
//! accept paths from RPC (`measureWorktree`, `removeWorktree`,
//! `isWorktreeAvailable`) must resolve both the managed root and the candidate
//! through [`real_path_or`] before parsing the layout so symlinks cannot escape.

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use witcode_storage::paths::DATA_ROOT_DIR_NAME;

/// `<dataBaseDir>/.witcode/worktrees`.
pub const MANAGED_WORKTREE_HOME_SEGMENTS: [&str; 2] = [DATA_ROOT_DIR_NAME, "worktrees"];

/// Buckets are 4 lowercase hex characters (also keeps Windows path lengths short).
pub const MANAGED_WORKTREE_BUCKET_LENGTH: usize = 4;

/// macOS marker file that keeps Spotlight from indexing the managed root.
pub const MANAGED_WORKTREE_SPOTLIGHT_MARKER: &str = ".metadata_never_index";

/// Resolves `<dataBaseDir>/.witcode/worktrees`.
pub fn resolve_managed_worktree_root(data_base_dir: &Path) -> PathBuf {
    data_base_dir
        .join(MANAGED_WORKTREE_HOME_SEGMENTS[0])
        .join(MANAGED_WORKTREE_HOME_SEGMENTS[1])
}

/// Whether `value` is a valid managed bucket (`[0-9a-f]{4}`).
pub fn is_managed_worktree_bucket(value: &str) -> bool {
    value.len() == MANAGED_WORKTREE_BUCKET_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Lexically normalizes `.` / `..` without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal =
                    matches!(out.components().next_back(), Some(Component::Normal(_)));
                if last_is_normal {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(segment) => out.push(segment),
        }
    }
    out
}

/// Lexically absolute form (resolves relative paths against the current directory).
pub fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&base.join(path))
    }
}

#[cfg(windows)]
fn comparable_string(path: &Path) -> String {
    let absolute = absolute_lexical(path);
    let mut text = absolute.to_string_lossy().replace('/', "\\");
    while text.len() > 1 && text.ends_with('\\') {
        text.pop();
    }
    text.to_lowercase()
}

#[cfg(not(windows))]
fn comparable_string(path: &Path) -> String {
    let absolute = absolute_lexical(path);
    let mut text = absolute.to_string_lossy().into_owned();
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    text
}

/// Whether two normalized absolute paths point at the same location.
///
/// Mirrors `path.relative(left, right) === ""`: on Windows the comparison is
/// case-insensitive and treats `/` and `\` as equivalent.
pub fn is_same_path(left: &Path, right: &Path) -> bool {
    comparable_string(left) == comparable_string(right)
}

/// Whether `candidate` is inside (or equal to) `parent`.
pub fn is_path_inside(parent: &Path, candidate: &Path) -> bool {
    let parent = comparable_string(parent);
    let candidate = comparable_string(candidate);
    if candidate == parent {
        return true;
    }
    #[cfg(windows)]
    {
        candidate.starts_with(&format!("{parent}\\"))
    }
    #[cfg(not(windows))]
    {
        if parent == "/" {
            candidate.starts_with('/')
        } else {
            candidate.starts_with(&format!("{parent}/"))
        }
    }
}

fn root_and_normals(path: &Path) -> (OsString, Vec<OsString>) {
    let absolute = absolute_lexical(path);
    let mut root = PathBuf::new();
    let mut normals = Vec::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => root.push(prefix.as_os_str()),
            Component::RootDir => root.push(component.as_os_str()),
            Component::Normal(segment) => normals.push(segment.to_os_string()),
            Component::CurDir | Component::ParentDir => {}
        }
    }
    (root.into_os_string(), normals)
}

fn os_eq(left: &OsString, right: &OsString) -> bool {
    #[cfg(windows)]
    {
        left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Node `path.relative(from, to)` equivalent (lexical). Returns `to` when roots differ.
pub fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let (from_root, from_normals) = root_and_normals(from);
    let (to_root, to_normals) = root_and_normals(to);
    if !os_eq(&from_root, &to_root) {
        return absolute_lexical(to);
    }
    let mut common = 0;
    while common < from_normals.len()
        && common < to_normals.len()
        && os_eq(&from_normals[common], &to_normals[common])
    {
        common += 1;
    }
    let mut result = PathBuf::new();
    for _ in common..from_normals.len() {
        result.push("..");
    }
    for segment in &to_normals[common..] {
        result.push(segment);
    }
    result
}

/// Parsed `<managedRoot>/<bucket>/<name>[/<relativePath>]` layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedWorktreePathParts {
    pub managed_root: PathBuf,
    pub bucket: String,
    /// Worktree directory name (= source repo basename).
    pub name: String,
    /// `<managedRoot>/<bucket>/<name>`.
    pub worktree_root: PathBuf,
    /// Path relative to `worktree_root`; empty when the input is the root itself.
    pub relative_path: String,
}

/// Parses `<managedRoot>/<bucket>/<name>[/<relativePath>]`; returns `None` when
/// the candidate does not follow the two-level managed layout.
///
/// Callers should pass real paths for both inputs to avoid symlink escapes.
pub fn parse_managed_worktree_path(
    managed_root: &Path,
    candidate_path: &Path,
) -> Option<ManagedWorktreePathParts> {
    if !is_path_inside(managed_root, candidate_path) {
        return None;
    }
    let relative = relative_path(managed_root, candidate_path);
    if relative.as_os_str().is_empty() {
        return None;
    }
    let mut components = relative.components();
    let bucket = match components.next()? {
        Component::Normal(value) => value.to_str()?.to_owned(),
        _ => return None,
    };
    let name = match components.next()? {
        Component::Normal(value) => value.to_string_lossy().into_owned(),
        _ => return None,
    };
    if !is_managed_worktree_bucket(&bucket) || name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mut rest: Vec<String> = Vec::new();
    for component in components {
        match component {
            Component::Normal(value) => rest.push(value.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    let relative_path = rest.join(std::path::MAIN_SEPARATOR.to_string().as_str());
    let worktree_root = managed_root.join(&bucket).join(&name);
    Some(ManagedWorktreePathParts {
        managed_root: managed_root.to_path_buf(),
        bucket,
        name,
        worktree_root,
        relative_path,
    })
}

/// Directory name of a managed worktree: the basename of the source repo toplevel.
pub fn managed_worktree_directory_name(source_root: &Path) -> String {
    source_root
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty() && value != "." && value != "..")
        .unwrap_or_else(|| "worktree".to_owned())
}

/// Maps project roots into a new worktree: roots inside `source_root` are
/// mapped to the corresponding path under `worktree_root`; other roots keep
/// their original path; `cwd` itself is removed.
pub fn map_project_roots_into_worktree(
    roots: &[String],
    source_root: &str,
    worktree_root: &str,
    cwd: &str,
) -> Vec<String> {
    let source = Path::new(source_root);
    let worktree = Path::new(worktree_root);
    let cwd_path = Path::new(cwd);
    let mut mapped: Vec<String> = Vec::new();
    for root in roots {
        let root_path = Path::new(root);
        let mapped_path = if is_path_inside(source, root_path) {
            worktree.join(relative_path(source, root_path))
        } else {
            root_path.to_path_buf()
        };
        let text = mapped_path.to_string_lossy().into_owned();
        if !mapped
            .iter()
            .any(|existing| is_same_path(Path::new(existing), &mapped_path))
        {
            mapped.push(text);
        }
    }
    mapped.retain(|path| !is_same_path(Path::new(path), cwd_path));
    mapped
}

/// Joins a repository-relative path under `root`, rejecting absolute paths and
/// any parent-directory traversal. Used for `.worktreeinclude` copies and fork
/// untracked files so git output can never write outside the target directory.
pub fn safe_join_relative(root: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative.is_empty() {
        return Err("empty relative path".to_owned());
    }
    let rel = Path::new(relative);
    if rel.is_absolute() {
        return Err(format!("path escapes root: {relative}"));
    }
    let mut out = root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(segment) => out.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path escapes root: {relative}"));
            }
        }
    }
    if is_same_path(root, &out) || !is_path_inside(root, &out) {
        return Err(format!("path escapes root: {relative}"));
    }
    Ok(out)
}

/// Strips the Windows verbatim prefix (`\\?\`) so canonicalized paths match the
/// ordinary `C:\...` form returned by Node's `realpath` and git.
pub fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// `fs::realpath` equivalent; falls back to the input path on error.
pub fn real_path_or(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(real) => strip_windows_verbatim(real),
        Err(_) => path.to_path_buf(),
    }
}

/// `stat`-based existence check (follows symlinks).
pub fn path_exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// Distinguishes "missing" from "cannot tell" (permissions etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existence {
    Exists,
    Missing,
    Unknown,
}

pub fn existence(path: &Path) -> Existence {
    match std::fs::metadata(path) {
        Ok(_) => Existence::Exists,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Existence::Missing,
        Err(_) => Existence::Unknown,
    }
}

/// Milliseconds since the Unix epoch for a file metadata timestamp.
pub fn system_time_millis(time: Result<std::time::SystemTime, io::Error>) -> Option<i64> {
    let time = time.ok()?;
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => Some(duration.as_millis() as i64),
        Err(_) => None,
    }
}

/// mtime of a path in milliseconds (`lstat` / symlink metadata).
pub fn lstat_mtime_millis(path: &Path) -> Option<i64> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    system_time_millis(metadata.modified())
}

/// Returns the `gitdir:` pointer from a `.git` file (first matching line).
pub fn parse_gitdir_pointer(content: &str) -> Option<String> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("gitdir:") {
            let value = rest.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
            return None;
        }
    }
    None
}
