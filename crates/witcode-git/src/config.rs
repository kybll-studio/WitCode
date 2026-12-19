//! Git path normalization, repository-relative validation and command
//! environment helpers (mirrors upstream `packages/services/src/git/config.ts`).

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::error::path_outside_scope;

pub const DEFAULT_GIT_DISCOVERY_TIMEOUT_MS: u64 = 3_000;
pub const DEFAULT_GIT_COMMAND_TIMEOUT_MS: u64 = 15_000;
/// `git push` may be blocked by a long running pre-push hook.
pub const DEFAULT_GIT_PUSH_TIMEOUT_MS: u64 = 10 * 60_000;
pub const DEFAULT_GIT_DIFF_TIMEOUT_MS: u64 = 20_000;
pub const DEFAULT_GIT_OUTPUT_BYTES: usize = 512 * 1024;
pub const DEFAULT_GIT_PUSH_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_GIT_DIFF_BYTES: usize = 1024 * 1024;
pub const GIT_UNTRACKED_STAT_MAX_BYTES: u64 = 1024 * 1024;

/// Environment variables that would redirect git to a different repository,
/// index or configuration and must not leak from the host process.
const GIT_LOCAL_ENV_VARS: [&str; 16] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_INTERNAL_SUPER_PREFIX",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

const FIXED_GIT_COMMAND_ENV: [(&str, &str); 6] = [
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("TERM", "dumb"),
    ("LC_ALL", "C"),
    ("LANG", "C"),
];

/// Returns `git` binary candidates in upstream priority order.
pub fn default_git_binary_candidates() -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(value) = std::env::var_os("WITCODE_GIT_BINARY") {
        let trimmed = value.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            candidates.push(trimmed);
        }
    }
    candidates.push("git".to_owned());
    #[cfg(windows)]
    {
        let base = std::env::var("ProgramW6432")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var("ProgramFiles").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| r"C:\Program Files".to_owned());
        candidates.push(format!("{base}\\Git\\cmd\\git.exe"));
        candidates.push(format!("{base}\\Git\\bin\\git.exe"));
        let x86 = std::env::var("ProgramFiles(x86)")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| r"C:\Program Files (x86)".to_owned());
        candidates.push(format!("{x86}\\Git\\cmd\\git.exe"));
        candidates.push(format!("{x86}\\Git\\bin\\git.exe"));
    }
    candidates
}

fn is_indexed_git_config_env(upper_key: &str) -> bool {
    let Some(rest) = upper_key.strip_prefix("GIT_CONFIG_") else {
        return false;
    };
    let Some((kind, index)) = rest.split_once('_') else {
        return false;
    };
    (kind == "KEY" || kind == "VALUE")
        && !index.is_empty()
        && index.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_fixed_git_env_key(upper_key: &str) -> bool {
    FIXED_GIT_COMMAND_ENV
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case(upper_key))
}

/// Builds the child-process environment for git commands.
///
/// Mirrors upstream `getGitCommandEnv`: strips `GIT_DIR`/`GIT_WORK_TREE`/
/// `GIT_CONFIG_*` style variables (case-insensitively, for Windows), applies
/// the fixed non-interactive settings and then merges `overrides` on top
/// (again case-insensitively so Windows does not end up with duplicate keys).
pub fn get_git_command_env(overrides: &[(String, String)]) -> Vec<(OsString, OsString)> {
    let override_upper: Vec<String> = overrides
        .iter()
        .map(|(key, _)| key.to_ascii_uppercase())
        .collect();
    let mut env: Vec<(OsString, OsString)> = Vec::new();

    for (key, value) in std::env::vars_os() {
        let key_text = key.to_string_lossy();
        let upper = key_text.to_ascii_uppercase();
        if GIT_LOCAL_ENV_VARS.contains(&upper.as_str())
            || is_indexed_git_config_env(&upper)
            || is_fixed_git_env_key(&upper)
            || override_upper.iter().any(|candidate| candidate == &upper)
        {
            continue;
        }
        env.push((key, value));
    }

    for (key, value) in FIXED_GIT_COMMAND_ENV {
        env.push((OsString::from(key), OsString::from(value)));
    }
    for (key, value) in overrides {
        env.push((OsString::from(key), OsString::from(value)));
    }
    env
}

/// Replaces backslashes with forward slashes (git wire path form).
pub fn normalize_git_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Strips at most one leading `./` or `/` (mirrors `/^\.?\//`).
fn strip_leading_dot_slash(value: &str) -> &str {
    if let Some(rest) = value.strip_prefix("./") {
        rest
    } else if let Some(rest) = value.strip_prefix('/') {
        rest
    } else {
        value
    }
}

pub fn normalize_workspace_in_repo_path(path: &str) -> String {
    let normalized = normalize_git_path(path);
    let normalized = strip_leading_dot_slash(&normalized);
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        ".".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub fn is_path_in_workspace_scope(repo_relative_path: &str, workspace_in_repo_path: &str) -> bool {
    let normalized = normalize_git_path(repo_relative_path);
    let normalized_path = strip_leading_dot_slash(&normalized).to_owned();
    let normalized_workspace = normalize_workspace_in_repo_path(workspace_in_repo_path);
    if normalized_workspace == "." {
        return true;
    }
    normalized_path == normalized_workspace
        || normalized_path.starts_with(&format!("{normalized_workspace}/"))
}

pub fn to_workspace_relative_git_path(
    repo_relative_path: &str,
    workspace_in_repo_path: &str,
) -> String {
    let normalized = normalize_git_path(repo_relative_path);
    let normalized_path = strip_leading_dot_slash(&normalized).to_owned();
    let normalized_workspace = normalize_workspace_in_repo_path(workspace_in_repo_path);
    if normalized_workspace == "." {
        return normalized_path;
    }
    if normalized_path == normalized_workspace {
        return ".".to_owned();
    }
    let prefix = format!("{normalized_workspace}/");
    match normalized_path.strip_prefix(&prefix) {
        Some(rest) => rest.to_owned(),
        None => normalized_path,
    }
}

/// Node-like `path.isAbsolute` (on Windows `/foo`, `\foo`, `C:\foo` and
/// `C:/foo` are absolute).
pub fn is_absolute_path_str(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        if bytes[0] == b'/' || bytes[0] == b'\\' {
            return true;
        }
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\')
        {
            return true;
        }
        false
    }
    #[cfg(not(windows))]
    {
        bytes[0] == b'/'
    }
}

fn split_segments(path: &str) -> Vec<&str> {
    #[cfg(windows)]
    {
        path.split(['/', '\\']).collect()
    }
    #[cfg(not(windows))]
    {
        path.split('/').collect()
    }
}

/// Lexically normalizes `.` / `..` components without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() && !result.has_root() {
                    result.push("..");
                }
            }
            Component::Normal(segment) => result.push(segment),
        }
    }
    if result.as_os_str().is_empty() {
        return PathBuf::from(".");
    }
    result
}

/// Strips the Windows verbatim prefix (`\\?\C:\...` → `C:\...`).
pub fn simplify_canonical_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
                return PathBuf::from(rest);
            }
        }
        path
    }
    #[cfg(not(windows))]
    {
        path
    }
}

#[derive(Debug, Clone)]
struct SimplePath {
    prefix: Option<String>,
    rooted: bool,
    parts: Vec<String>,
}

fn simplify_path(path: &Path) -> SimplePath {
    let lexical = normalize_lexical(path);
    let mut prefix = None;
    let mut rooted = false;
    let mut parts = Vec::new();
    for component in lexical.components() {
        match component {
            Component::Prefix(value) => {
                prefix = Some(value.as_os_str().to_string_lossy().into_owned());
            }
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_owned()),
            Component::Normal(value) => parts.push(value.to_string_lossy().into_owned()),
        }
    }
    SimplePath {
        prefix,
        rooted,
        parts,
    }
}

fn same_component(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.eq_ignore_ascii_case(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn absolutize_for_compare(path: &str) -> String {
    if is_absolute_path_str(path) {
        path.to_owned()
    } else {
        let current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        resolve_native(&current.to_string_lossy(), path)
    }
}

/// Lexically resolves `relative` against `base` and renders a native path
/// string (Node `path.resolve(base, ...relative.split("/"))` equivalent).
pub fn resolve_native(base: &str, relative: &str) -> String {
    if is_absolute_path_str(relative) {
        return normalize_lexical(Path::new(relative))
            .to_string_lossy()
            .into_owned();
    }
    let mut result = normalize_lexical(Path::new(base));
    for segment in split_segments(relative) {
        match segment {
            "" | "." => {}
            ".." => {
                result.pop();
            }
            other => result.push(other),
        }
    }
    result.to_string_lossy().into_owned()
}

/// Converts an absolute path string into a native path string.
pub fn native_path_from_str(path: &str) -> String {
    normalize_lexical(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

/// Repo-relative POSIX path for `target` when it is strictly inside `root`.
fn relative_to_root(root: &SimplePath, target: &SimplePath) -> Option<String> {
    if !same_component(
        root.prefix.as_deref().unwrap_or(""),
        target.prefix.as_deref().unwrap_or(""),
    ) || root.rooted != target.rooted
    {
        return None;
    }
    if target.parts.len() <= root.parts.len() {
        return None;
    }
    for (index, part) in root.parts.iter().enumerate() {
        if !same_component(part, &target.parts[index]) {
            return None;
        }
    }
    Some(target.parts[root.parts.len()..].join("/"))
}

/// Canonicalizes the longest existing prefix of `lexical`, appending the
/// remaining components unchanged.
fn canonicalize_lenient(lexical: &Path) -> PathBuf {
    let mut suffix: Vec<OsString> = Vec::new();
    let mut current = lexical.to_path_buf();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(canonical) => {
                let mut base = simplify_canonical_path(canonical);
                for part in suffix.iter().rev() {
                    base.push(part);
                }
                return base;
            }
            Err(_) => {
                let Some(name) = current.file_name().map(|name| name.to_os_string()) else {
                    return lexical.to_path_buf();
                };
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return lexical.to_path_buf();
                };
                suffix.push(name);
                current = parent;
            }
        }
    }
}

/// Validates an input path and converts it into a repo-root relative POSIX
/// path. Absolute paths are accepted only when they lie inside the repository
/// root; relative paths are resolved against the workspace directory. Any
/// `..` component is rejected outright so a path can never escape the repo.
pub fn normalize_input_path(
    repo_root: &str,
    workspace_path: &str,
    input: &str,
) -> Result<String, witcode_rpc::Error> {
    if input.is_empty() || input.contains('\0') {
        return Err(path_outside_scope(input));
    }
    if split_segments(input).contains(&"..") {
        return Err(path_outside_scope(input));
    }

    let raw_absolute = if is_absolute_path_str(input) {
        PathBuf::from(input)
    } else {
        PathBuf::from(resolve_native(workspace_path, input))
    };
    let lexical_absolute = normalize_lexical(&raw_absolute);
    let resolved_absolute = canonicalize_lenient(&lexical_absolute);
    let lexical_root = normalize_lexical(Path::new(repo_root));
    let resolved_root = canonicalize_lenient(&lexical_root);

    let root_simple = simplify_path(&resolved_root);
    let target_simple = simplify_path(&resolved_absolute);
    let relative =
        relative_to_root(&root_simple, &target_simple).ok_or_else(|| path_outside_scope(input))?;
    if relative.is_empty() || relative == "." || relative == ".." || relative.starts_with("../") {
        return Err(path_outside_scope(input));
    }
    Ok(relative)
}

/// Converts an absolute path (as produced by `to_absolute_path`) back to a
/// repo-relative POSIX path, when it lies inside the repo.
pub fn repo_relative_from_absolute(repo_root: &str, absolute_path: &str) -> Option<String> {
    let root = simplify_path(Path::new(repo_root));
    let target = simplify_path(Path::new(absolute_path));
    let relative = relative_to_root(&root, &target)?;
    if relative.is_empty() || relative == ".." || relative.starts_with("../") {
        None
    } else {
        Some(relative)
    }
}

/// Builds a native absolute path string from the repo root and a repo-relative
/// POSIX path (mirrors upstream `toAbsolutePath` / `path.resolve`).
pub fn to_absolute_path(repo_root: &str, repo_relative_path: &str) -> String {
    resolve_native(repo_root, &normalize_git_path(repo_relative_path))
}

/// Node `path.relative(from, to)` lexical result, normalized to POSIX
/// separators. Returns an absolute path when the two paths have different
/// roots (matching Node's win32 behavior).
pub fn relative_path_posix(from: &str, to: &str) -> String {
    let from_abs = absolutize_for_compare(from);
    let to_abs = absolutize_for_compare(to);
    let from_simple = simplify_path(Path::new(&from_abs));
    let to_simple = simplify_path(Path::new(&to_abs));
    if !same_component(
        from_simple.prefix.as_deref().unwrap_or(""),
        to_simple.prefix.as_deref().unwrap_or(""),
    ) || from_simple.rooted != to_simple.rooted
    {
        return normalize_git_path(&to_abs);
    }
    let mut common = 0;
    while common < from_simple.parts.len()
        && common < to_simple.parts.len()
        && same_component(&from_simple.parts[common], &to_simple.parts[common])
    {
        common += 1;
    }
    let mut segments: Vec<String> = Vec::new();
    for _ in common..from_simple.parts.len() {
        segments.push("..".to_owned());
    }
    for part in &to_simple.parts[common..] {
        segments.push(part.clone());
    }
    if segments.is_empty() {
        ".".to_owned()
    } else {
        segments.join("/")
    }
}

/// Mirrors upstream `normalizeAffectedRepoPath`.
pub fn normalize_affected_repo_path(repo_root: &str, path: &str) -> String {
    if is_absolute_path_str(path) {
        if let Some(relative) = repo_relative_from_absolute(repo_root, path) {
            return relative;
        }
    }
    normalize_git_path(path)
}

/// `:(top,literal)<path>` pathspec so Git never treats repo paths as globs.
pub fn to_literal_pathspec(repo_relative_path: &str) -> String {
    format!(":(top,literal){repo_relative_path}")
}

/// Branch comparison pathspec restricted to the workspace scope.
pub fn to_workspace_pathspec(workspace_in_repo_path: &str) -> Vec<String> {
    if workspace_in_repo_path == "." {
        Vec::new()
    } else {
        vec![to_literal_pathspec(workspace_in_repo_path)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_workspace_scope_paths() {
        assert_eq!(normalize_workspace_in_repo_path("./sub/dir/"), "sub/dir");
        assert_eq!(normalize_workspace_in_repo_path("/"), ".");
        assert_eq!(normalize_workspace_in_repo_path(""), ".");
        assert!(is_path_in_workspace_scope("sub/dir/a.rs", "sub/dir/"));
        assert!(!is_path_in_workspace_scope("sub/dir2/a.rs", "sub/dir"));
        assert!(is_path_in_workspace_scope("anything", "."));
        assert_eq!(
            to_workspace_relative_git_path("sub/dir/a.rs", "sub/dir"),
            "a.rs"
        );
        assert_eq!(to_workspace_relative_git_path("sub/dir", "sub/dir"), ".");
        assert_eq!(to_workspace_relative_git_path("other/a", "sub"), "other/a");
    }

    #[test]
    fn computes_relative_paths() {
        #[cfg(not(windows))]
        {
            assert_eq!(relative_path_posix("/a/b", "/a/b/c/d"), "c/d");
            assert_eq!(relative_path_posix("/a/b/c", "/a/b"), "..");
            assert_eq!(relative_path_posix("/a/b", "/a/b"), ".");
        }
        #[cfg(windows)]
        {
            let result = relative_path_posix(r"C:\repo", r"C:\repo\src\main.rs");
            assert_eq!(result, "src/main.rs");
        }
    }
}
