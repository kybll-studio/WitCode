//! Installation path normalization, validation and target-directory policy.
//!
//! The pure functions in this module are the single source of truth for path
//! rules and are exercised by unit tests. The small `*_runtime` helpers add
//! Windows `ExpandEnvironmentStringsW` / `GetFullPathNameW` resolution and
//! inspect the real target directory / registry.

use crate::Scope;
use crate::{MAX_INSTALL_PATH_CHARS, MIN_FREE_SPACE_BYTES};
use std::fmt;
use std::path::Path;

/// User-facing path validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    Empty,
    TooLong(usize),
    InvalidChar(char),
    MustBeAbsolute,
    UncNotAllowed,
    ParentTraversal,
    RootNotAllowed,
    SystemDir(&'static str),
    UnderSystemRoot,
    UserDirForAll,
    ProtectedDirForCurrent(&'static str),
    NotDirectory,
    NonEmptyDirectory,
    InsufficientSpace(u64),
    ResolveFailed(String),
    ProtectedCleanupRoot(String),
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "请输入安装位置。"),
            Self::TooLong(n) => write!(
                f,
                "安装位置过长（当前 {n} 个字符，最多 {MAX_INSTALL_PATH_CHARS} 个字符）。"
            ),
            Self::InvalidChar(c) => write!(f, "安装位置包含非法字符“{c}”，请检查后重试。"),
            Self::MustBeAbsolute => write!(
                f,
                "安装位置必须是带盘符的绝对路径，例如 C:\\Program Files\\WitCode。"
            ),
            Self::UncNotAllowed => write!(
                f,
                "安装位置不能是网络路径（UNC），请选择本地磁盘上的文件夹。"
            ),
            Self::ParentTraversal => write!(f, "安装位置不能包含“..”路径片段。"),
            Self::RootNotAllowed => write!(f, "安装位置不能是磁盘根目录，请选择其下的子文件夹。"),
            Self::SystemDir(label) => write!(
                f,
                "不能直接安装到系统目录 {label}，请选择其他文件夹。"
            ),
            Self::UnderSystemRoot => write!(
                f,
                "不能安装到 Windows 系统目录（%SystemRoot%）下，请选择其他文件夹。"
            ),
            Self::UserDirForAll => write!(
                f,
                "“为所有用户安装”不能选择当前用户目录（%USERPROFILE%、%APPDATA% 或 %LOCALAPPDATA% 下），请改用“仅为我安装”或选择其他目录。"
            ),
            Self::ProtectedDirForCurrent(label) => write!(
                f,
                "“仅为我安装”不能选择 {label} 目录或其子目录，请改用“为所有用户安装”或选择其他目录。"
            ),
            Self::NotDirectory => write!(f, "所选路径已存在但不是文件夹，请选择其他位置。"),
            Self::NonEmptyDirectory => write!(
                f,
                "所选文件夹非空，请选择空文件夹或不存在的文件夹。"
            ),
            Self::InsufficientSpace(mb) => write!(
                f,
                "目标磁盘剩余空间不足 {mb} MB，请选择其他位置。"
            ),
            Self::ResolveFailed(detail) => write!(f, "无法解析安装位置：{detail}"),
            Self::ProtectedCleanupRoot(dir) => {
                write!(f, "拒绝清理受保护的系统目录：{dir}")
            }
        }
    }
}

impl std::error::Error for PathError {}

/// Classification of the current target directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetDirState {
    #[default]
    Missing,
    Empty,
    /// Already looks like a WitCode installation (registered location or
    /// contains both `current\\sq.version` and `WitCode.exe`).
    ExistingWitCode,
    NonEmpty,
    NotDirectory,
}

/// Pure description of the environment used for path policy decisions.
#[derive(Debug, Clone, Default)]
pub struct PathContext {
    pub system_root: Option<String>,
    pub program_files: Option<String>,
    pub program_files_x86: Option<String>,
    pub program_data: Option<String>,
    pub local_app_data: Option<String>,
    pub app_data: Option<String>,
    pub user_profile: Option<String>,
    /// InstallLocation values found in the HKLM / HKCU ARP keys.
    pub existing_install_locations: Vec<String>,
    pub dir_state: TargetDirState,
    /// Free bytes on the target volume; `None` skips the disk-space check.
    pub free_space_bytes: Option<u64>,
    /// Minimum required free bytes (0 means the default 300 MB).
    pub min_free_space_bytes: u64,
}

impl PathContext {
    pub fn new() -> Self {
        Self {
            min_free_space_bytes: MIN_FREE_SPACE_BYTES,
            ..Self::default()
        }
    }

    fn effective_min_free(&self) -> u64 {
        if self.min_free_space_bytes == 0 {
            MIN_FREE_SPACE_BYTES
        } else {
            self.min_free_space_bytes
        }
    }
}

/// Removes surrounding whitespace and matching double quotes from user input.
pub fn clean_input(raw: &str) -> Result<String, PathError> {
    let mut s = raw.trim();
    loop {
        let bytes = s.as_bytes();
        if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
            s = s[1..s.len() - 1].trim();
        } else {
            break;
        }
    }
    if s.is_empty() {
        return Err(PathError::Empty);
    }
    Ok(s.to_string())
}

/// Pure `%VAR%` expansion helper (used by tests and as a reference for the
/// Windows `ExpandEnvironmentStringsW` behavior: unknown variables stay as-is).
pub fn expand_percent_vars<F>(input: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('%') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty() {
                if let Some(value) = lookup(name) {
                    out.push_str(&value);
                } else {
                    out.push('%');
                    out.push_str(name);
                    out.push('%');
                }
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('%');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn contains_parent_component(normalized: &str) -> bool {
    normalized[3..].split('\\').any(|part| part == "..")
}

/// Checks drive-absolute syntax, illegal characters, UNC and `..` segments.
/// The input should already have environment variables expanded.
pub fn check_drive_syntax(input: &str) -> Result<(), PathError> {
    if input.trim().is_empty() {
        return Err(PathError::Empty);
    }
    // Reject illegal characters anywhere first (including quotes/colons in
    // wrong positions and control characters).
    for (idx, ch) in input.char_indices() {
        if (ch as u32) < 0x20 {
            return Err(PathError::InvalidChar(ch));
        }
        if matches!(ch, '<' | '>' | '"' | '|' | '?' | '*') {
            return Err(PathError::InvalidChar(ch));
        }
        if ch == ':' && idx != 1 {
            return Err(PathError::InvalidChar(ch));
        }
    }
    let normalized = input.replace('/', "\\");
    if normalized.starts_with("\\\\") {
        return Err(PathError::UncNotAllowed);
    }
    let bytes = normalized.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return Err(PathError::MustBeAbsolute);
    }
    if bytes.len() < 3 || bytes[2] != b'\\' {
        // "C:" or "C:relative" are drive-relative, not absolute.
        return Err(PathError::MustBeAbsolute);
    }
    if contains_parent_component(&normalized) {
        return Err(PathError::ParentTraversal);
    }
    Ok(())
}

/// Validates syntax and produces a canonical drive path: upper-case drive
/// letter, backslash separators, collapsed duplicate separators, `.` segments
/// removed, no trailing separator, and length checked.
pub fn canonicalize_drive_path(input: &str) -> Result<String, PathError> {
    check_drive_syntax(input)?;
    let normalized = input.replace('/', "\\");
    let drive = (normalized.as_bytes()[0] as char).to_ascii_uppercase();
    let mut parts: Vec<&str> = Vec::new();
    for component in normalized[3..].split('\\') {
        if component.is_empty() || component == "." {
            continue;
        }
        parts.push(component);
    }
    if parts.is_empty() {
        return Err(PathError::RootNotAllowed);
    }
    let canonical = format!("{drive}:\\{}", parts.join("\\"));
    let len = canonical.chars().count();
    if len > MAX_INSTALL_PATH_CHARS {
        return Err(PathError::TooLong(len));
    }
    Ok(canonical)
}

/// Case-insensitive comparison key that also ignores trailing separators,
/// surrounding quotes and slash direction.
pub fn path_key(path: &str) -> String {
    let mut s = path.trim();
    loop {
        let bytes = s.as_bytes();
        if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
            s = s[1..s.len() - 1].trim();
        } else {
            break;
        }
    }
    let mut key = s.replace('/', "\\").to_ascii_lowercase();
    while key.len() > 2 && key.ends_with('\\') {
        key.pop();
    }
    key
}

/// True when both strings refer to the same directory (case-insensitive,
/// trailing-slash tolerant).
pub fn dirs_equal(a: &str, b: &str) -> bool {
    !a.trim().is_empty() && !b.trim().is_empty() && path_key(a) == path_key(b)
}

/// True when `child` is `base` itself or located below it.
pub fn is_same_or_within(child: &str, base: &str) -> bool {
    let ck = path_key(child);
    let bk = path_key(base);
    if ck.is_empty() || bk.is_empty() {
        return false;
    }
    ck == bk || ck.starts_with(&format!("{bk}\\"))
}

fn under(base: &Option<String>, path_key_candidate: &str) -> bool {
    match base {
        Some(b) => {
            let bk = path_key(b);
            !bk.is_empty() && path_key_candidate.starts_with(&format!("{bk}\\"))
        }
        None => false,
    }
}

fn same(base: &Option<String>, path_key_candidate: &str) -> bool {
    match base {
        Some(b) => !b.trim().is_empty() && path_key(b) == path_key_candidate,
        None => false,
    }
}

fn check_exact_system_dirs(candidate_key: &str, ctx: &PathContext) -> Result<(), PathError> {
    let entries: [(&Option<String>, &'static str); 7] = [
        (&ctx.system_root, "%SystemRoot%"),
        (&ctx.program_files, "%ProgramFiles%"),
        (&ctx.program_files_x86, "%ProgramFiles(x86)%"),
        (&ctx.program_data, "%ProgramData%"),
        (&ctx.local_app_data, "%LOCALAPPDATA%"),
        (&ctx.app_data, "%APPDATA%"),
        (&ctx.user_profile, "%USERPROFILE%"),
    ];
    for (base, label) in entries {
        if same(base, candidate_key) {
            return Err(PathError::SystemDir(label));
        }
    }
    Ok(())
}

/// Applies system-directory, scope and target-directory/disk policy to an
/// already canonical drive path.
pub fn validate_path_policy(
    canonical: &str,
    scope: Scope,
    ctx: &PathContext,
) -> Result<(), PathError> {
    let len = canonical.chars().count();
    if len > MAX_INSTALL_PATH_CHARS {
        return Err(PathError::TooLong(len));
    }
    let candidate_key = path_key(canonical);

    check_exact_system_dirs(&candidate_key, ctx)?;

    match scope {
        Scope::All => {
            if under(&ctx.user_profile, &candidate_key)
                || under(&ctx.local_app_data, &candidate_key)
                || under(&ctx.app_data, &candidate_key)
            {
                return Err(PathError::UserDirForAll);
            }
            if under(&ctx.system_root, &candidate_key) {
                return Err(PathError::UnderSystemRoot);
            }
        }
        Scope::Current => {
            let restricted: [(&Option<String>, &'static str); 4] = [
                (&ctx.program_files, "%ProgramFiles%"),
                (&ctx.program_files_x86, "%ProgramFiles(x86)%"),
                (&ctx.system_root, "%SystemRoot%"),
                (&ctx.program_data, "%ProgramData%"),
            ];
            for (base, label) in restricted {
                if under(base, &candidate_key) {
                    return Err(PathError::ProtectedDirForCurrent(label));
                }
            }
        }
    }

    // Target directory state / existing-install detection.
    match ctx.dir_state {
        TargetDirState::NotDirectory => return Err(PathError::NotDirectory),
        TargetDirState::NonEmpty => {
            let registered = ctx
                .existing_install_locations
                .iter()
                .any(|loc| dirs_equal(loc, canonical));
            if !registered {
                return Err(PathError::NonEmptyDirectory);
            }
        }
        TargetDirState::Missing | TargetDirState::Empty | TargetDirState::ExistingWitCode => {}
    }

    if let Some(free) = ctx.free_space_bytes {
        let min = ctx.effective_min_free();
        if free < min {
            let min_mb = min / (1024 * 1024);
            return Err(PathError::InsufficientSpace(min_mb));
        }
    }
    Ok(())
}

/// Pure end-to-end validation: clean input, expand variables, canonicalize and
/// apply policy.
pub fn validate_target_pure<F>(
    raw: &str,
    scope: Scope,
    ctx: &PathContext,
    env_lookup: F,
) -> Result<String, PathError>
where
    F: Fn(&str) -> Option<String>,
{
    let cleaned = clean_input(raw)?;
    let expanded = expand_percent_vars(&cleaned, env_lookup);
    let canonical = canonicalize_drive_path(&expanded)?;
    validate_path_policy(&canonical, scope, ctx)?;
    Ok(canonical)
}

/// Runtime helper for anything that deletes a directory tree: rejects drive
/// roots, critical system folders, and ancestors of critical folders.
pub fn validate_cleanup_root_policy(canonical: &str, ctx: &PathContext) -> Result<(), PathError> {
    check_drive_syntax(canonical)?;
    let candidate_key = path_key(canonical);
    if candidate_key.len() <= 2 {
        return Err(PathError::ProtectedCleanupRoot(canonical.to_string()));
    }
    check_exact_system_dirs(&candidate_key, ctx)
        .map_err(|_| PathError::ProtectedCleanupRoot(canonical.to_string()))?;
    // Never delete anything inside the Windows directory itself.
    if under(&ctx.system_root, &candidate_key) {
        return Err(PathError::ProtectedCleanupRoot(canonical.to_string()));
    }
    let critical: [&Option<String>; 7] = [
        &ctx.system_root,
        &ctx.program_files,
        &ctx.program_files_x86,
        &ctx.program_data,
        &ctx.local_app_data,
        &ctx.app_data,
        &ctx.user_profile,
    ];
    for b in critical.into_iter().flatten() {
        let bk = path_key(b);
        if bk.is_empty() {
            continue;
        }
        // Candidate equals or is an ancestor of a critical directory.
        if candidate_key == bk || bk.starts_with(&format!("{candidate_key}\\")) {
            return Err(PathError::ProtectedCleanupRoot(canonical.to_string()));
        }
    }
    Ok(())
}

/// Pure directory-state classification.
///
/// `looks_like_install` must already combine the two content indicators
/// (`current\\sq.version` exists AND `WitCode.exe` exists).
pub fn classify_target_dir(
    exists: bool,
    is_dir: bool,
    is_empty: bool,
    looks_like_install: bool,
    is_registered_location: bool,
) -> TargetDirState {
    if !exists {
        TargetDirState::Missing
    } else if !is_dir {
        TargetDirState::NotDirectory
    } else if is_registered_location || looks_like_install {
        TargetDirState::ExistingWitCode
    } else if is_empty {
        TargetDirState::Empty
    } else {
        TargetDirState::NonEmpty
    }
}

/// Resolves a raw path with the real Windows environment and `GetFullPathNameW`.
pub fn resolve_target_path_runtime(raw: &str) -> Result<String, PathError> {
    let cleaned = clean_input(raw)?;
    let expanded = crate::sys::expand_environment_strings(&cleaned);
    // Validate syntax before GetFullPathNameW; otherwise relative/`..` input
    // would be silently resolved against the current directory.
    check_drive_syntax(&expanded)?;
    let full = crate::sys::get_full_path_name(&expanded).map_err(PathError::ResolveFailed)?;
    canonicalize_drive_path(&full)
}

fn inspect_dir_state(canonical: &Path, registered_locations: &[String]) -> TargetDirState {
    let registered = registered_locations
        .iter()
        .any(|loc| dirs_equal(loc, canonical.to_string_lossy().as_ref()));
    let meta = match std::fs::metadata(canonical) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return classify_target_dir(false, false, false, false, false);
        }
        Err(_) => return TargetDirState::NonEmpty,
    };
    if !meta.is_dir() {
        return classify_target_dir(true, false, false, false, registered);
    }
    let is_empty = std::fs::read_dir(canonical)
        .map(|mut it| it.next().is_none())
        .unwrap_or(false);
    let has_sq_version = canonical.join("current").join("sq.version").is_file();
    let has_stub = canonical.join(crate::APP_STUB_EXE_NAME).is_file();
    classify_target_dir(true, true, is_empty, has_sq_version && has_stub, registered)
}

/// Builds the runtime path context (environment folders, ARP InstallLocation
/// values, target directory state and free space).
pub fn runtime_path_context(canonical: &str) -> PathContext {
    let existing = crate::registry::all_install_locations();
    let dir_state = inspect_dir_state(Path::new(canonical), &existing);
    let free_space_bytes = crate::sys::free_space_for_nearest_existing(canonical);
    let mut ctx = PathContext::new();
    ctx.system_root = crate::sys::system_root_dir();
    ctx.program_files = crate::sys::env_var_os("ProgramFiles");
    ctx.program_files_x86 = crate::sys::env_var_os("ProgramFiles(x86)");
    ctx.program_data =
        crate::sys::env_var_os("ProgramData").or_else(|| crate::sys::env_var_os("ALLUSERSPROFILE"));
    ctx.local_app_data = crate::sys::env_var_os("LOCALAPPDATA");
    ctx.app_data = crate::sys::env_var_os("APPDATA");
    ctx.user_profile = crate::sys::env_var_os("USERPROFILE");
    ctx.existing_install_locations = existing;
    ctx.dir_state = dir_state;
    ctx.free_space_bytes = free_space_bytes;
    ctx
}

/// Runtime validation used by the wizard, silent mode and the elevated worker.
pub fn validate_target_for_install(raw: &str, scope: Scope) -> Result<String, String> {
    let canonical = resolve_target_path_runtime(raw).map_err(|e| e.to_string())?;
    let ctx = runtime_path_context(&canonical);
    validate_path_policy(&canonical, scope, &ctx).map_err(|e| e.to_string())?;
    Ok(canonical)
}

/// Runtime validation for the uninstaller's `--root` argument before any
/// recursive deletion is allowed.
pub fn validate_uninstall_root_runtime(raw: &str) -> Result<String, String> {
    let canonical = resolve_target_path_runtime(raw).map_err(|e| e.to_string())?;
    let mut ctx = PathContext::new();
    ctx.system_root = crate::sys::system_root_dir();
    ctx.program_files = crate::sys::env_var_os("ProgramFiles");
    ctx.program_files_x86 = crate::sys::env_var_os("ProgramFiles(x86)");
    ctx.program_data =
        crate::sys::env_var_os("ProgramData").or_else(|| crate::sys::env_var_os("ALLUSERSPROFILE"));
    ctx.local_app_data = crate::sys::env_var_os("LOCALAPPDATA");
    ctx.app_data = crate::sys::env_var_os("APPDATA");
    ctx.user_profile = crate::sys::env_var_os("USERPROFILE");
    validate_cleanup_root_policy(&canonical, &ctx).map_err(|e| e.to_string())?;
    Ok(canonical)
}

/// Canonicalizes an arbitrary existing/registered path for comparisons.
pub fn normalize_registered_path(raw: &str) -> Option<String> {
    let cleaned = clean_input(raw).ok()?;
    let expanded = crate::sys::expand_environment_strings(&cleaned);
    canonicalize_drive_path(&expanded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> PathContext {
        let mut c = PathContext::new();
        c.system_root = Some(r"C:\Windows".into());
        c.program_files = Some(r"C:\Program Files".into());
        c.program_files_x86 = Some(r"C:\Program Files (x86)".into());
        c.program_data = Some(r"C:\ProgramData".into());
        c.local_app_data = Some(r"C:\Users\Alice\AppData\Local".into());
        c.app_data = Some(r"C:\Users\Alice\AppData\Roaming".into());
        c.user_profile = Some(r"C:\Users\Alice".into());
        c.free_space_bytes = Some(2 * 1024 * 1024 * 1024);
        c
    }

    fn env(name: &str) -> Option<String> {
        match name.to_ascii_uppercase().as_str() {
            "PROGRAMFILES" => Some(r"C:\Program Files".into()),
            "PROGRAMFILES(X86)" => Some(r"C:\Program Files (x86)".into()),
            "LOCALAPPDATA" => Some(r"C:\Users\Alice\AppData\Local".into()),
            "USERPROFILE" => Some(r"C:\Users\Alice".into()),
            "SYSTEMROOT" => Some(r"C:\Windows".into()),
            _ => None,
        }
    }

    fn check(raw: &str, scope: Scope) -> Result<String, PathError> {
        validate_target_pure(raw, scope, &ctx(), env)
    }

    #[test]
    fn clean_input_strips_whitespace_and_outer_quotes() {
        assert_eq!(
            clean_input("  C:\\Apps\\WitCode  ").unwrap(),
            r"C:\Apps\WitCode"
        );
        assert_eq!(
            clean_input("\"  C:\\Program Files\\WitCode  \"").unwrap(),
            r"C:\Program Files\WitCode"
        );
        assert_eq!(clean_input("   "), Err(PathError::Empty));
        assert_eq!(clean_input("\"\""), Err(PathError::Empty));
        // Mismatched quote is not stripped and is caught as an illegal character.
        assert_eq!(
            check("\"C:\\Apps\\WitCode", Scope::All),
            Err(PathError::InvalidChar('"'))
        );
    }

    #[test]
    fn empty_relative_and_invalid_inputs_are_rejected() {
        assert_eq!(clean_input(""), Err(PathError::Empty));
        assert_eq!(check("", Scope::All), Err(PathError::Empty));
        assert_eq!(check("WitCode", Scope::All), Err(PathError::MustBeAbsolute));
        assert_eq!(
            check(".\\WitCode", Scope::All),
            Err(PathError::MustBeAbsolute)
        );
        assert_eq!(
            check("..\\WitCode", Scope::All),
            Err(PathError::MustBeAbsolute)
        );
        assert_eq!(
            check("C:WitCode", Scope::All),
            Err(PathError::MustBeAbsolute)
        );
        assert_eq!(check("C:", Scope::All), Err(PathError::MustBeAbsolute));
        assert_eq!(
            check("\\WitCode", Scope::All),
            Err(PathError::MustBeAbsolute)
        );
    }

    #[test]
    fn unc_and_parent_traversal_are_rejected() {
        assert_eq!(
            check(r"\\server\share\WitCode", Scope::All),
            Err(PathError::UncNotAllowed)
        );
        assert_eq!(
            check("//server/share/WitCode", Scope::All),
            Err(PathError::UncNotAllowed)
        );
        assert_eq!(
            check(r"C:\Apps\..\Windows\WitCode", Scope::All),
            Err(PathError::ParentTraversal)
        );
        assert_eq!(
            check(r"C:\..\WitCode", Scope::All),
            Err(PathError::ParentTraversal)
        );
    }

    #[test]
    fn illegal_characters_and_root_are_rejected() {
        assert_eq!(
            check(r"C:\Apps\Wit<Code>", Scope::All),
            Err(PathError::InvalidChar('<'))
        );
        assert_eq!(
            check(r"C:\Apps\Wit|Code", Scope::All),
            Err(PathError::InvalidChar('|'))
        );
        assert_eq!(
            check(r"C:\Apps\Wit?Code", Scope::All),
            Err(PathError::InvalidChar('?'))
        );
        assert_eq!(
            check(r"C:\Apps\Wit*Code", Scope::All),
            Err(PathError::InvalidChar('*'))
        );
        assert_eq!(
            check(r"C:\Apps\Wit:Code", Scope::All),
            Err(PathError::InvalidChar(':'))
        );
        assert_eq!(
            check("C:\\Apps\\Bad\nName", Scope::All),
            Err(PathError::InvalidChar('\n'))
        );
        assert_eq!(check(r"C:\", Scope::All), Err(PathError::RootNotAllowed));
        assert_eq!(check("C:/", Scope::All), Err(PathError::RootNotAllowed));
        assert_eq!(check(r"C:\.", Scope::All), Err(PathError::RootNotAllowed));
        // A trailing dot segment collapses to a normal directory, not the root.
        assert_eq!(check(r"C:\Apps\.", Scope::All).unwrap(), r"C:\Apps");
    }

    #[test]
    fn canonicalization_normalizes_slashes_dots_case_and_trailing_separator() {
        assert_eq!(
            check("c:/apps//Wit Code/./", Scope::All).unwrap(),
            r"C:\apps\Wit Code"
        );
        assert_eq!(
            check(r"  C:\Program Files\WitCode\\  ", Scope::All).unwrap(),
            r"C:\Program Files\WitCode"
        );
    }

    #[test]
    fn environment_variables_are_expanded() {
        let lookup = |name: &str| match name {
            "ProgramFiles" => Some(r"C:\Program Files".into()),
            "LOCALAPPDATA" => Some(r"C:\Users\Alice\AppData\Local".into()),
            _ => None,
        };
        assert_eq!(
            expand_percent_vars(r"%ProgramFiles%\WitCode", lookup),
            r"C:\Program Files\WitCode"
        );
        assert_eq!(
            expand_percent_vars(r"%LOCALAPPDATA%\WitCode", lookup),
            r"C:\Users\Alice\AppData\Local\WitCode"
        );
        assert_eq!(
            expand_percent_vars(r"%UNKNOWN%\WitCode", lookup),
            r"%UNKNOWN%\WitCode"
        );
        assert_eq!(expand_percent_vars("100% done", lookup), "100% done");
        assert_eq!(
            check(r"%ProgramFiles%\WitCode", Scope::All).unwrap(),
            r"C:\Program Files\WitCode"
        );
        assert_eq!(
            check(r"%LOCALAPPDATA%\WitCode", Scope::Current).unwrap(),
            r"C:\Users\Alice\AppData\Local\WitCode"
        );
    }

    #[test]
    fn system_directories_themselves_are_rejected() {
        for dir in [
            r"C:\Windows",
            r"C:\Program Files",
            r"C:\Program Files (x86)",
            r"C:\ProgramData",
            r"C:\Users\Alice\AppData\Local",
            r"C:\Users\Alice\AppData\Roaming",
            r"C:\Users\Alice",
        ] {
            let res = check(dir, Scope::All);
            assert!(
                matches!(res, Err(PathError::SystemDir(_))),
                "expected system dir rejection for {dir}, got {res:?}"
            );
            let res = check(dir, Scope::Current);
            assert!(
                matches!(res, Err(PathError::SystemDir(_))),
                "expected system dir rejection for {dir}, got {res:?}"
            );
        }
        // Case/trailing slash variants are also the same directory.
        assert!(matches!(
            check(r"c:\windows\", Scope::All),
            Err(PathError::SystemDir(_))
        ));
    }

    #[test]
    fn all_users_scope_rejects_current_user_directories() {
        assert_eq!(
            check(r"C:\Users\Alice\WitCode", Scope::All),
            Err(PathError::UserDirForAll)
        );
        assert_eq!(
            check(r"C:\Users\Alice\AppData\Local\WitCode", Scope::All),
            Err(PathError::UserDirForAll)
        );
        assert_eq!(
            check(r"C:\Users\Alice\AppData\Roaming\WitCode", Scope::All),
            Err(PathError::UserDirForAll)
        );
        assert_eq!(
            check(r"C:\Users\Alice\WitCode", Scope::Current).unwrap(),
            r"C:\Users\Alice\WitCode"
        );
        assert_eq!(
            check(r"C:\Users\Alice\AppData\Local\WitCode", Scope::Current).unwrap(),
            r"C:\Users\Alice\AppData\Local\WitCode"
        );
    }

    #[test]
    fn all_users_scope_allows_program_files_but_not_windows_subdirs() {
        assert_eq!(
            check(r"C:\Program Files\WitCode", Scope::All).unwrap(),
            r"C:\Program Files\WitCode"
        );
        assert_eq!(
            check(r"D:\Apps\WitCode", Scope::All).unwrap(),
            r"D:\Apps\WitCode"
        );
        assert_eq!(
            check(r"C:\Windows\WitCode", Scope::All),
            Err(PathError::UnderSystemRoot)
        );
        assert_eq!(
            check(r"C:\Windows\Temp\WitCode", Scope::All),
            Err(PathError::UnderSystemRoot)
        );
    }

    #[test]
    fn current_user_scope_rejects_machine_and_windows_locations() {
        assert_eq!(
            check(r"C:\Program Files\WitCode", Scope::Current),
            Err(PathError::ProtectedDirForCurrent("%ProgramFiles%"))
        );
        assert_eq!(
            check(r"C:\Program Files (x86)\WitCode", Scope::Current),
            Err(PathError::ProtectedDirForCurrent("%ProgramFiles(x86)%"))
        );
        assert_eq!(
            check(r"C:\Windows\WitCode", Scope::Current),
            Err(PathError::ProtectedDirForCurrent("%SystemRoot%"))
        );
        assert_eq!(
            check(r"C:\ProgramData\WitCode", Scope::Current),
            Err(PathError::ProtectedDirForCurrent("%ProgramData%"))
        );
        // Similar prefix is not "under" the restricted directory.
        assert_eq!(
            check(r"C:\Program Files Extra\WitCode", Scope::Current).unwrap(),
            r"C:\Program Files Extra\WitCode"
        );
        assert_eq!(
            check(r"D:\Apps\WitCode", Scope::Current).unwrap(),
            r"D:\Apps\WitCode"
        );
    }

    #[test]
    fn length_limit_is_200_characters() {
        let prefix = "D:\\";
        let base = format!(
            "{prefix}{}",
            "a".repeat(MAX_INSTALL_PATH_CHARS - prefix.len())
        );
        assert_eq!(base.chars().count(), 200);
        assert_eq!(check(&base, Scope::All).unwrap(), base);
        let too_long = format!("{base}b");
        assert_eq!(too_long.chars().count(), 201);
        assert_eq!(check(&too_long, Scope::All), Err(PathError::TooLong(201)));
    }

    #[test]
    fn target_directory_state_policy() {
        let mut c = ctx();
        c.dir_state = TargetDirState::Missing;
        assert!(validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env).is_ok());
        c.dir_state = TargetDirState::Empty;
        assert!(validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env).is_ok());
        c.dir_state = TargetDirState::NonEmpty;
        assert_eq!(
            validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env),
            Err(PathError::NonEmptyDirectory)
        );
        c.existing_install_locations = vec![r"d:\apps\witcode\".into()];
        assert_eq!(
            validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env).unwrap(),
            r"D:\Apps\WitCode"
        );
        c.dir_state = TargetDirState::ExistingWitCode;
        c.existing_install_locations.clear();
        assert!(validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env).is_ok());
        c.dir_state = TargetDirState::NotDirectory;
        assert_eq!(
            validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env),
            Err(PathError::NotDirectory)
        );
    }

    #[test]
    fn classify_target_dir_matrix() {
        assert_eq!(
            classify_target_dir(false, false, false, false, false),
            TargetDirState::Missing
        );
        assert_eq!(
            classify_target_dir(true, false, false, false, false),
            TargetDirState::NotDirectory
        );
        assert_eq!(
            classify_target_dir(true, true, true, false, false),
            TargetDirState::Empty
        );
        assert_eq!(
            classify_target_dir(true, true, false, false, false),
            TargetDirState::NonEmpty
        );
        assert_eq!(
            classify_target_dir(true, true, false, true, false),
            TargetDirState::ExistingWitCode
        );
        assert_eq!(
            classify_target_dir(true, true, true, false, true),
            TargetDirState::ExistingWitCode
        );
        assert_eq!(
            classify_target_dir(true, true, false, false, true),
            TargetDirState::ExistingWitCode
        );
    }

    #[test]
    fn minimum_free_space_is_300mb() {
        let mut c = ctx();
        c.free_space_bytes = Some(MIN_FREE_SPACE_BYTES - 1);
        assert_eq!(
            validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env),
            Err(PathError::InsufficientSpace(300))
        );
        c.free_space_bytes = Some(MIN_FREE_SPACE_BYTES);
        assert!(validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env).is_ok());
        c.free_space_bytes = None;
        assert!(validate_target_pure(r"D:\Apps\WitCode", Scope::All, &c, env).is_ok());
    }

    #[test]
    fn cleanup_root_policy_blocks_system_roots_and_ancestors() {
        let c = ctx();
        for dangerous in [
            r"C:\",
            r"C:\Windows",
            r"C:\Windows\System32",
            r"C:\Program Files",
            r"C:\Program Files (x86)",
            r"C:\ProgramData",
            r"C:\Users",
            r"C:\Users\Alice",
            r"C:\Users\Alice\AppData",
            r"C:\Users\Alice\AppData\Local",
        ] {
            assert!(
                validate_cleanup_root_policy(dangerous, &c).is_err(),
                "{dangerous} should not be accepted as a cleanup root"
            );
        }
        for safe in [
            r"C:\Program Files\WitCode",
            r"C:\Users\Alice\AppData\Local\WitCode",
            r"D:\Apps\WitCode",
        ] {
            assert!(
                validate_cleanup_root_policy(safe, &c).is_ok(),
                "{safe} should be accepted as a cleanup root"
            );
        }
    }
}
