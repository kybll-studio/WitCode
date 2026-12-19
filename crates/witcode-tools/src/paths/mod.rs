//! Tool path policy, normalization and symlink/junction guards.
//!
//! Ported from `core/src/tool/path-policy.ts`, `core/src/tool/path-normalization.ts`
//! and `adapters/src/fs/symlink-guard.ts` of WitCode v4.2.0, plus additive
//! protected-path containment used by the Rust permission engine.

use crate::error::{CoreError, CoreErrorType};
use std::fs;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathFlavor {
    Posix,
    Windows,
}

pub fn current_flavor() -> PathFlavor {
    if cfg!(windows) {
        PathFlavor::Windows
    } else {
        PathFlavor::Posix
    }
}

/// Normalize a tool path for comparison (`createReadFileStatePathKey`).
/// Windows: converts Git Bash `/c/...` drive aliases, strips extended path prefixes
/// (`\\?\C:\` and `\\?\UNC\`), canonicalizes drive-letter case and separators.
/// Both flavors apply Unicode NFC normalization.
pub fn normalize_tool_path_for_comparison(file_path: &str, flavor: PathFlavor) -> String {
    let normalized = match flavor {
        PathFlavor::Windows => normalize_windows_tool_path(file_path),
        PathFlavor::Posix => normalize_posix_tool_path(file_path),
    };
    normalized.nfc().collect()
}

fn normalize_windows_tool_path(file_path: &str) -> String {
    let drive_alias_normalized = normalize_windows_drive_alias(file_path);
    let normalized = win_normalize(&drive_alias_normalized);
    let prefix_stripped = strip_windows_extended_path_prefix(&normalized);
    canonicalize_windows_drive_letter(&prefix_stripped)
}

fn normalize_posix_tool_path(file_path: &str) -> String {
    posix_normalize(file_path)
}

fn normalize_windows_drive_alias(file_path: &str) -> String {
    let bytes = file_path.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b'/' {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let rest = &file_path[2..];
        return format!("{drive}:{rest}").replace('/', "\\");
    }
    file_path.to_string()
}

fn canonicalize_windows_drive_letter(file_path: &str) -> String {
    let bytes = file_path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        return format!("{drive}:{}", &file_path[2..]);
    }
    file_path.to_string()
}

fn strip_windows_extended_path_prefix(file_path: &str) -> String {
    if let Some(rest) = file_path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = file_path.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest.to_string();
        }
    }
    file_path.to_string()
}

/// Node `path.win32.normalize` equivalent on strings.
pub fn win_normalize(path: &str) -> String {
    let replaced = path.replace('/', "\\");
    let (prefix, rest) = split_windows_prefix(&replaced);
    let is_abs = rest.starts_with('\\');
    let mut parts: Vec<&str> = Vec::new();
    for segment in rest.split('\\') {
        match segment {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !is_abs && prefix.is_empty_or_drive_relative() {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = String::new();
    out.push_str(&prefix.text);
    if is_abs {
        out.push('\\');
    } else if prefix.is_drive_only() && !parts.is_empty() {
        // `C:foo` stays drive-relative.
    }
    out.push_str(&parts.join("\\"));
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

struct WinPrefix {
    text: String,
    kind: WinPrefixKind,
}

impl WinPrefix {
    fn is_empty_or_drive_relative(&self) -> bool {
        !matches!(self.kind, WinPrefixKind::Unc)
    }
    fn is_drive_only(&self) -> bool {
        self.kind == WinPrefixKind::Drive
    }
}

#[derive(PartialEq, Eq)]
enum WinPrefixKind {
    None,
    Drive,
    Unc,
}

fn split_windows_prefix(path: &str) -> (WinPrefix, &str) {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return (
            WinPrefix {
                text: path[..2].to_string(),
                kind: WinPrefixKind::Drive,
            },
            &path[2..],
        );
    }
    if let Some(rest) = path.strip_prefix(r"\\") {
        // UNC prefix `\\server\share` or `\\?\...` is kept verbatim as far as possible.
        let mut split = rest.splitn(3, '\\');
        let server = split.next().unwrap_or("");
        let share = split.next().unwrap_or("");
        if !server.is_empty() && !share.is_empty() {
            let consumed = 2 + server.len() + 1 + share.len();
            return (
                WinPrefix {
                    text: path[..consumed].to_string(),
                    kind: WinPrefixKind::Unc,
                },
                &path[consumed..],
            );
        }
        return (
            WinPrefix {
                text: "\\\\".to_string(),
                kind: WinPrefixKind::Unc,
            },
            &path[2..],
        );
    }
    (
        WinPrefix {
            text: String::new(),
            kind: WinPrefixKind::None,
        },
        path,
    )
}

/// Node `path.posix.normalize` equivalent on strings.
pub fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let is_abs = path.starts_with('/');
    let trailing_slash = path.ends_with('/') && path.len() > 1 && path != "/";
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = String::new();
    if is_abs {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        out.push('.');
    }
    if trailing_slash && out != "/" && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Lexically normalize an OS path (resolves `.` and `..` without touching the filesystem).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn is_absolute_for_tool(path: &str) -> bool {
    let p = Path::new(path);
    if p.is_absolute() {
        return true;
    }
    // Node treats root-relative paths (`/foo`, `\foo`) and drive-relative prefixes as absolute
    // on win32. Be conservative: anything starting with a separator counts as absolute.
    let bytes = path.as_bytes();
    if bytes.first().is_some_and(|b| *b == b'/' || *b == b'\\') {
        return true;
    }
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn normalize_absolute_directory(value: &str, label: &str) -> Result<PathBuf, CoreError> {
    let normalized = normalize_lexical(Path::new(value));
    if !normalized.is_absolute() && !is_absolute_for_tool(&normalized.to_string_lossy()) {
        return Err(CoreError::new(
            CoreErrorType::ConfigurationError,
            format!("{label} must be an absolute path for tool execution"),
        )
        .context(serde_json::json!({ label: value })));
    }
    Ok(normalized)
}

/// Resolve a tool input path against the working directory.
///
/// Matches upstream `resolveWorkspacePath`: deliberately does not hard-block paths
/// outside `workspace_root` (the permission layer decides those). Always validates
/// that the working directory and workspace root are absolute.
pub fn resolve_workspace_path(
    input_path: &str,
    working_directory: &str,
    workspace_root: &str,
    operation: &str,
) -> Result<PathBuf, CoreError> {
    let working_directory = normalize_absolute_directory(working_directory, "workingDirectory")?;
    normalize_absolute_directory(workspace_root, "workspaceRoot")?;

    if input_path.is_empty() {
        return Err(CoreError::new(
            CoreErrorType::ToolExecutionFailed,
            "Tool path must not be empty",
        )
        .recoverable(true)
        .context(serde_json::json!({ "operation": operation })));
    }

    if is_absolute_for_tool(input_path) {
        Ok(normalize_lexical(Path::new(input_path)))
    } else {
        Ok(normalize_lexical(&working_directory.join(input_path)))
    }
}

/// Resolve an optional cwd argument; `None` returns the working directory.
pub fn resolve_tool_working_directory(
    input_cwd: Option<&str>,
    working_directory: &str,
    workspace_root: &str,
    operation: &str,
) -> Result<PathBuf, CoreError> {
    match input_cwd {
        None => normalize_absolute_directory(working_directory, "workingDirectory"),
        Some(cwd) => resolve_workspace_path(cwd, working_directory, workspace_root, operation),
    }
}

// -----------------------------------------------
// Symlink / junction write guard
// -----------------------------------------------

/// True for symbolic links, Windows junctions / mount points and any other
/// reparse point that could redirect a write. Fail-closed: unknown reparse
/// points are treated as links.
pub fn is_link_like(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn relative_components(base: &Path, target: &Path) -> Vec<std::ffi::OsString> {
    let normalized_base = normalize_lexical(base);
    let normalized_target = normalize_lexical(target);
    let base_components: Vec<Component<'_>> = normalized_base.components().collect();
    let target_components: Vec<Component<'_>> = normalized_target.components().collect();
    let compare = |a: &Component<'_>, b: &Component<'_>| -> bool {
        #[cfg(windows)]
        {
            let a = a.as_os_str().to_string_lossy().to_lowercase();
            let b = b.as_os_str().to_string_lossy().to_lowercase();
            a == b
        }
        #[cfg(not(windows))]
        {
            a == b
        }
    };
    if target_components.len() < base_components.len() {
        return Vec::new();
    }
    for (a, b) in base_components.iter().zip(target_components.iter()) {
        if !compare(a, b) {
            return Vec::new();
        }
    }
    target_components[base_components.len()..]
        .iter()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect()
}

fn path_has_strict_prefix(base: &Path, target: &Path) -> bool {
    let normalized_base = normalize_lexical(base);
    let normalized_target = normalize_lexical(target);
    let base_components: Vec<Component<'_>> = normalized_base.components().collect();
    let target_components: Vec<Component<'_>> = normalized_target.components().collect();
    if target_components.len() <= base_components.len() {
        return false;
    }
    base_components
        .iter()
        .zip(target_components.iter())
        .all(|(a, b)| {
            #[cfg(windows)]
            {
                a.as_os_str()
                    .to_string_lossy()
                    .to_lowercase()
                    .eq(&b.as_os_str().to_string_lossy().to_lowercase())
            }
            #[cfg(not(windows))]
            {
                a == b
            }
        })
}

/// Walk from `base` (exclusive) to `target` and refuse if any component is a
/// symlink/junction or the target is not strictly inside `base`.
/// Nonexistent descendants are allowed (later mkdir creates real directories).
pub fn assert_no_symlink_between(base: &Path, target: &Path) -> Result<(), CoreError> {
    if !path_has_strict_prefix(base, target) {
        return Err(CoreError::new(
            CoreErrorType::ToolExecutionFailed,
            format!(
                "Refusing to write outside symlink-free base: {}",
                target.display()
            ),
        )
        .recoverable(true)
        .code("symlink_write_refused"));
    }

    let parts = relative_components(base, target);
    if parts.is_empty() {
        return Err(CoreError::new(
            CoreErrorType::ToolExecutionFailed,
            format!(
                "Refusing to write outside symlink-free base: {}",
                target.display()
            ),
        )
        .recoverable(true)
        .code("symlink_write_refused"));
    }

    let mut current = normalize_lexical(base);
    for part in parts {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if is_link_like(&metadata) {
                    return Err(CoreError::new(
                        CoreErrorType::ToolExecutionFailed,
                        format!(
                            "Refusing to write through symlink: {} (under {})",
                            current.display(),
                            base.display()
                        ),
                    )
                    .recoverable(true)
                    .code("symlink_write_refused"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotADirectory
                    || error.raw_os_error() == Some(20) =>
            {
                return Ok(());
            }
            Err(error) => {
                return Err(CoreError::new(
                    CoreErrorType::ToolExecutionFailed,
                    format!("Failed to inspect path {}: {error}", current.display()),
                )
                .recoverable(true));
            }
        }
    }
    Ok(())
}

// -----------------------------------------------
// Protected paths
// -----------------------------------------------

fn strip_extended_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{stripped}"));
    }
    if let Some(stripped) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(stripped);
    }
    path.to_path_buf()
}

fn same_component(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str()
            .to_string_lossy()
            .to_lowercase()
            .eq(&b.as_os_str().to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// True when `path` equals or is inside `root` (lexical comparison).
pub fn path_is_within(path: &Path, root: &Path) -> bool {
    let path = normalize_lexical(path);
    let root = normalize_lexical(root);
    let path_components: Vec<Component<'_>> = path.components().collect();
    let root_components: Vec<Component<'_>> = root.components().collect();
    if root_components.is_empty() || path_components.len() < root_components.len() {
        return false;
    }
    root_components
        .iter()
        .zip(path_components.iter())
        .all(|(a, b)| same_component(*a, *b))
}

/// Resolve symlinks/junctions on the nearest existing ancestor so a protected
/// path check sees the real write destination even when parent dirs are links.
pub fn canonicalize_lenient(path: &Path) -> PathBuf {
    let normalized = normalize_lexical(path);
    let mut existing = normalized.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(existing) {
            let mut result = strip_extended_prefix(&canonical);
            for part in tail.iter().rev() {
                result.push(part);
            }
            return normalize_lexical(&result);
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                existing = parent;
            }
            _ => return normalized,
        }
    }
}

/// True when the resolved write destination (lexical or through symlinks/junctions)
/// equals or falls inside one of the protected paths.
pub fn is_protected_write_path(
    input_path: &str,
    working_directory: Option<&Path>,
    protected_paths: &[PathBuf],
) -> bool {
    if protected_paths.is_empty() || input_path.is_empty() {
        return false;
    }
    let raw = Path::new(input_path);
    let lexical_target = if raw.is_absolute() || is_absolute_for_tool(input_path) {
        normalize_lexical(raw)
    } else if let Some(cwd) = working_directory {
        normalize_lexical(&cwd.join(raw))
    } else {
        // Relative path without a working directory: fail closed.
        return true;
    };
    let canonical_target = canonicalize_lenient(&lexical_target);
    for protected in protected_paths {
        let lexical_protected = normalize_lexical(protected);
        let canonical_protected = canonicalize_lenient(protected);
        if path_is_within(&lexical_target, &lexical_protected)
            || path_is_within(&lexical_target, &canonical_protected)
            || path_is_within(&canonical_target, &lexical_protected)
            || path_is_within(&canonical_target, &canonical_protected)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn windows_path_normalization_matches_upstream_cases() {
        assert_eq!(
            normalize_tool_path_for_comparison("/c/Users/Test/File.ts", PathFlavor::Windows),
            r"C:\Users\Test\File.ts"
        );
        assert_eq!(
            normalize_tool_path_for_comparison(r"\\?\C:\a\..\b\c.ts", PathFlavor::Windows),
            r"C:\b\c.ts"
        );
        assert_eq!(
            normalize_tool_path_for_comparison(r"\\?\UNC\server\share\a.ts", PathFlavor::Windows),
            r"\\server\share\a.ts"
        );
        assert_eq!(
            normalize_tool_path_for_comparison("c:/a//b/./c", PathFlavor::Windows),
            r"C:\a\b\c"
        );
    }

    #[test]
    fn posix_path_normalization() {
        assert_eq!(
            normalize_tool_path_for_comparison("/a//b/./c/", PathFlavor::Posix),
            "/a/b/c/"
        );
        assert_eq!(
            normalize_tool_path_for_comparison("a/../../b", PathFlavor::Posix),
            "../b"
        );
    }

    #[test]
    fn resolve_workspace_path_errors_on_empty_and_relative_base() {
        let root = if cfg!(windows) { r"C:\ws" } else { "/ws" };
        let err = resolve_workspace_path("", root, root, "read").unwrap_err();
        assert_eq!(err.error_type, CoreErrorType::ToolExecutionFailed);
        assert_eq!(err.message, "Tool path must not be empty");

        let err = resolve_workspace_path("a.txt", "relative", root, "read").unwrap_err();
        assert_eq!(err.error_type, CoreErrorType::ConfigurationError);
        assert!(err
            .message
            .contains("workingDirectory must be an absolute path"));
    }

    #[test]
    fn resolve_workspace_path_handles_relative_and_absolute() {
        let root = if cfg!(windows) {
            r"C:\ws\proj"
        } else {
            "/ws/proj"
        };
        assert_eq!(
            resolve_workspace_path("src/a.ts", root, root, "read").unwrap(),
            normalize_lexical(&Path::new(root).join("src/a.ts"))
        );
        let abs = if cfg!(windows) {
            r"D:\other\x.ts"
        } else {
            "/other/x.ts"
        };
        assert_eq!(
            resolve_workspace_path(abs, root, root, "read").unwrap(),
            PathBuf::from(abs)
        );
    }

    #[test]
    fn symlink_guard_rejects_outside_and_nonexistent_children_allowed() {
        let dir = tempdir().unwrap();
        let base = dir.path();
        let outside = base.join("..").join("outside.txt");
        let err = assert_no_symlink_between(base, &outside).unwrap_err();
        assert!(err.message.contains("outside symlink-free base"));
        // Base itself is not strictly inside base.
        let err = assert_no_symlink_between(base, base).unwrap_err();
        assert!(err.message.contains("outside symlink-free base"));
        // Missing child is allowed (mkdir creates real dirs later).
        assert!(assert_no_symlink_between(base, &base.join("newdir/a/b.txt")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_guard_rejects_symlink_component() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("project");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();
        let err = assert_no_symlink_between(&base, &base.join("link/evil.txt")).unwrap_err();
        assert!(err.message.contains("Refusing to write through symlink"));
        assert!(err.message.contains("link"));
    }

    #[cfg(windows)]
    #[test]
    fn symlink_guard_rejects_junction_component() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("project");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let link = base.join("junction");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        let err = assert_no_symlink_between(&base, &link.join("evil.txt")).unwrap_err();
        assert!(
            err.message.contains("Refusing to write through symlink"),
            "{}",
            err.message
        );
        assert!(is_protected_write_path(
            link.join("evil.txt").to_string_lossy().as_ref(),
            None,
            std::slice::from_ref(&outside)
        ));
    }

    #[test]
    fn protected_path_checks_lexical_traversal_and_relative() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(&root).unwrap();
        let protected = root.join("secret");
        fs::create_dir_all(&protected).unwrap();
        let inside = protected.join("a.txt");
        assert!(is_protected_write_path(
            inside.to_string_lossy().as_ref(),
            None,
            std::slice::from_ref(&protected)
        ));
        // Traversal from workspace into protected path is normalized first.
        assert!(is_protected_write_path(
            "secret/../secret/x.txt",
            Some(&root),
            std::slice::from_ref(&protected)
        ));
        assert!(is_protected_write_path(
            "../outside.txt",
            None,
            std::slice::from_ref(&protected)
        ));
        assert!(!is_protected_write_path(
            "src/main.rs",
            Some(&root),
            std::slice::from_ref(&protected)
        ));
    }
}
