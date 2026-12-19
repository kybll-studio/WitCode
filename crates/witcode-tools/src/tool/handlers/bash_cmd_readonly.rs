//! Read-only policy for commands executed through Windows cmd.exe.
//! Ported from `core/src/tool/handlers/bash-cmd-readonly-policy.ts`.
//!
//! Fail-closed: only a single simple command made of whitelisted characters and
//! pointing at whitelisted programs is accepted, and only when the actual executor
//! is verified to be the system cmd.exe.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use regex::Regex;

use crate::tool::context::{ShellDialect, ShellSelection};

use super::bash_readonly::{has_dangerous_git_global_option, is_git_read_only_command};

pub type RealpathFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Host abstraction for cmd.exe verification and filesystem probes.
#[derive(Clone)]
pub struct CmdReadonlyHost {
    pub platform: String,
    pub env: HashMap<String, String>,
    pub realpath: Option<RealpathFn>,
}

impl std::fmt::Debug for CmdReadonlyHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmdReadonlyHost")
            .field("platform", &self.platform)
            .field("env_keys", &self.env.len())
            .finish()
    }
}

impl Default for CmdReadonlyHost {
    fn default() -> Self {
        Self::from_env()
    }
}

impl CmdReadonlyHost {
    pub fn from_env() -> Self {
        let env: HashMap<String, String> = std::env::vars().collect();
        Self {
            platform: if cfg!(windows) { "win32" } else { "linux" }.to_string(),
            env,
            realpath: None,
        }
    }

    pub fn with_realpath(mut self, realpath: RealpathFn) -> Self {
        self.realpath = Some(realpath);
        self
    }

    pub fn get_env(&self, key: &str) -> Option<&str> {
        let lower = key.to_ascii_lowercase();
        self.env
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }

    fn realpath_native(&self, path: &str) -> Option<String> {
        if let Some(func) = &self.realpath {
            return func(path);
        }
        let resolved = std::fs::canonicalize(path).ok()?;
        let text = resolved.to_string_lossy().to_string();
        Some(strip_verbatim_prefix(&text))
    }

    pub fn is_windows(&self) -> bool {
        self.platform == "win32"
    }
}

fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest.to_string();
        }
    }
    path.to_string()
}

static HOST_OVERRIDE_FOR_TEST: RwLock<Option<CmdReadonlyHost>> = RwLock::new(None);

/// Test-only hook: simulate a Windows cmd.exe host on any platform. Pass None to restore.
pub fn set_cmd_readonly_host_for_test(host: Option<CmdReadonlyHost>) {
    if let Ok(mut guard) = HOST_OVERRIDE_FOR_TEST.write() {
        *guard = host;
    }
}

fn active_host() -> CmdReadonlyHost {
    if let Ok(guard) = HOST_OVERRIDE_FOR_TEST.read() {
        if let Some(host) = guard.as_ref() {
            return host.clone();
        }
    }
    CmdReadonlyHost::from_env()
}

#[derive(Debug, Clone, Default)]
pub struct CmdReadonlyCommandContext<'a> {
    pub shell_selection: Option<&'a ShellSelection>,
    pub working_directory: Option<&'a str>,
    pub workspace_root: Option<&'a str>,
}

static NODE_CMD_SHELL_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:.*\\)?cmd(?:\.exe)?$").unwrap());
static WINDOWS_DRIVE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]").unwrap());
static EXTERNAL_COMMAND_CHARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9 \t._\-/\\:*?+~#\[\]]*$").unwrap());
static BUILTIN_COMMAND_CHARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9 \t._\-/\\:*?+~#\[\]\p{L}\p{M}]*$").unwrap());
static NETWORK_OR_NT_PATH_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\\/]{2}|[\\/]\?\?[\\/]").unwrap());
static GLOB_CHARS_PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[*?\[\]]").unwrap());

fn windows_device_names() -> Vec<String> {
    let mut names = vec![
        "CON".to_string(),
        "PRN".to_string(),
        "AUX".to_string(),
        "NUL".to_string(),
        "CONIN$".to_string(),
        "CONOUT$".to_string(),
        "CLOCK$".to_string(),
    ];
    for index in 0..10 {
        names.push(format!("COM{index}"));
        names.push(format!("LPT{index}"));
    }
    names
}

fn references_windows_device(arg: &str) -> bool {
    let devices = windows_device_names();
    arg.split(['\\', '/', ':']).any(|component| {
        let stem = component.split('.').next().unwrap_or("");
        devices.iter().any(|d| d.eq_ignore_ascii_case(stem))
    })
}

/// Whether this Bash call may be executed through cmd.exe (or an unverifiable ComSpec).
pub fn may_execute_through_cmd(
    selection: Option<&ShellSelection>,
    host: Option<&CmdReadonlyHost>,
) -> bool {
    let owned;
    let host = match host {
        Some(h) => h,
        None => {
            owned = active_host();
            &owned
        }
    };
    let Some(selection) = selection else {
        return false;
    };
    match selection.dialect {
        ShellDialect::Cmd => true,
        ShellDialect::LegacyShell => host.is_windows(),
        ShellDialect::Posix | ShellDialect::GitBash | ShellDialect::PowerShell => false,
    }
}

/// Whether the actual executor is verified to be the system cmd.exe.
pub fn is_cmd_executed_shell_selection(
    selection: Option<&ShellSelection>,
    host: Option<&CmdReadonlyHost>,
) -> bool {
    let owned;
    let host = match host {
        Some(h) => h,
        None => {
            owned = active_host();
            &owned
        }
    };
    if !host.is_windows() {
        return false;
    }
    let Some(selection) = selection else {
        return false;
    };
    match selection.dialect {
        ShellDialect::Cmd => selection
            .path
            .as_deref()
            .is_some_and(|path| is_trusted_system_cmd(&path.to_string_lossy(), host)),
        ShellDialect::LegacyShell => {
            let shell = host.get_env("ComSpec").unwrap_or("cmd.exe");
            is_trusted_system_cmd(shell, host)
        }
        ShellDialect::Posix | ShellDialect::GitBash | ShellDialect::PowerShell => false,
    }
}

fn is_trusted_system_cmd(shell_path: &str, host: &CmdReadonlyHost) -> bool {
    if !NODE_CMD_SHELL_PATTERN.is_match(shell_path) || !WINDOWS_DRIVE_PATH.is_match(shell_path) {
        return false;
    }
    let Some(shell) = host.realpath_native(shell_path) else {
        return false;
    };
    let system_root_value = host
        .get_env("SystemRoot")
        .or_else(|| host.get_env("windir"));
    let Some(system_root_value) = system_root_value else {
        return false;
    };
    if !WINDOWS_DRIVE_PATH.is_match(system_root_value) {
        return false;
    }
    let Some(system_root) = host.realpath_native(system_root_value) else {
        return false;
    };
    let shell_norm = normalize_windows_compare(&shell);
    ["System32", "SysWOW64"].iter().any(|directory| {
        let candidate = win32_join(&win32_join(&system_root, directory), "cmd.exe");
        normalize_windows_compare(&candidate) == shell_norm
    })
}

fn win32_join(base: &str, child: &str) -> String {
    let trimmed = base.trim_end_matches(['\\', '/']);
    format!("{trimmed}\\{child}")
}

fn normalize_windows_compare(path: &str) -> String {
    let lower = path.replace('/', "\\").to_ascii_lowercase();
    let mut prefix = String::new();
    let mut rest = lower.as_str();
    if let Some(stripped) = rest.strip_prefix(r"\\?\") {
        rest = stripped;
    }
    if rest.starts_with(r"\\") {
        prefix.push_str(r"\\");
        rest = &rest[2..];
    }
    let parts: Vec<&str> = rest
        .split('\\')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    // Lexically resolve `..` only where possible.
    let mut resolved: Vec<&str> = Vec::new();
    for part in parts {
        if part == ".." {
            if resolved.len() > 1 {
                resolved.pop();
            }
        } else {
            resolved.push(part);
        }
    }
    let mut result = prefix;
    result.push_str(&resolved.join("\\"));
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdCommandKind {
    Builtin,
    External,
}

struct CmdPolicy {
    kind: CmdCommandKind,
    lookup_name: Option<&'static str>,
    git_args: bool,
}

fn lookup_cmd_policy(name: &str) -> Option<CmdPolicy> {
    match name.to_ascii_lowercase().as_str() {
        "dir" | "type" => Some(CmdPolicy {
            kind: CmdCommandKind::Builtin,
            lookup_name: None,
            git_args: false,
        }),
        "findstr" | "findstr.exe" => Some(CmdPolicy {
            kind: CmdCommandKind::External,
            lookup_name: Some("findstr"),
            git_args: false,
        }),
        "where" | "where.exe" => Some(CmdPolicy {
            kind: CmdCommandKind::External,
            lookup_name: Some("where"),
            git_args: false,
        }),
        "git" | "git.exe" => Some(CmdPolicy {
            kind: CmdCommandKind::External,
            lookup_name: Some("git"),
            git_args: true,
        }),
        _ => None,
    }
}

/// Whether a command executed via cmd.exe is provably read-only.
pub fn is_cmd_shell_read_only_command(
    command: &str,
    context: Option<&CmdReadonlyCommandContext<'_>>,
    host: Option<&CmdReadonlyHost>,
) -> bool {
    let owned;
    let host = match host {
        Some(h) => h,
        None => {
            owned = active_host();
            &owned
        }
    };
    let context = context.cloned().unwrap_or_default();
    if !is_cmd_executed_shell_selection(context.shell_selection, Some(host)) {
        return false;
    }

    let words: Vec<&str> = command
        .split([' ', '\t'])
        .filter(|word| !word.is_empty())
        .collect();
    let Some(name) = words.first().copied() else {
        return false;
    };
    let Some(policy) = lookup_cmd_policy(name) else {
        return false;
    };

    let allowed_chars = match policy.kind {
        CmdCommandKind::Builtin => &*BUILTIN_COMMAND_CHARS,
        CmdCommandKind::External => &*EXTERNAL_COMMAND_CHARS,
    };
    if !allowed_chars.is_match(command) {
        return false;
    }
    if NETWORK_OR_NT_PATH_PATTERN.is_match(command) {
        return false;
    }
    let args = &words[1..];
    if args.iter().any(|arg| references_windows_device(arg)) {
        return false;
    }

    if policy.kind == CmdCommandKind::External {
        let Some(lookup_name) = policy.lookup_name else {
            return false;
        };
        if !is_external_lookup_safe(name, lookup_name, &context, host) {
            return false;
        }
    }
    if policy.git_args {
        return is_cmd_git_read_only(args, &context);
    }
    true
}

fn is_cmd_git_read_only(args: &[&str], context: &CmdReadonlyCommandContext<'_>) -> bool {
    if args.iter().any(|arg| GLOB_CHARS_PATTERN.is_match(arg)) {
        return false;
    }
    let mut argv: Vec<String> = Vec::with_capacity(args.len() + 1);
    argv.push("git".to_string());
    argv.extend(args.iter().map(|s| s.to_string()));
    if has_dangerous_git_global_option(&argv) {
        return false;
    }
    if !is_git_read_only_command(&argv) {
        return false;
    }
    !super::bash_git_runtime_safety::is_git_runtime_context_unsafe(context.working_directory)
}

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";

/// Whether a Windows PATH entry is accepted: only drive-qualified full paths.
pub fn is_drive_qualified_windows_path_entry(entry: &str) -> bool {
    WINDOWS_DRIVE_PATH.is_match(entry)
}

fn is_drive_qualified_path_entry(entry: &str) -> bool {
    if is_drive_qualified_windows_path_entry(entry) {
        return true;
    }
    !cfg!(windows) && entry.starts_with('/') && !entry.starts_with("//")
}

fn split_path_entries(path_value: Option<&str>) -> Vec<String> {
    match path_value {
        None => Vec::new(),
        Some(value) => value
            .split(';')
            .map(|entry| entry.trim().replace('"', ""))
            .filter(|entry| !entry.is_empty())
            .collect(),
    }
}

fn canonical_directory(host: &CmdReadonlyHost, path: &str) -> Option<String> {
    // Node's `resolve(path)` makes relative paths absolute; PATH entries here are
    // already drive-qualified or POSIX absolute, so canonicalize directly.
    host.realpath_native(path)
}

fn is_within(host: &CmdReadonlyHost, path: &str, root: &str) -> bool {
    let fold = |value: &str| {
        if host.is_windows() {
            value.to_lowercase()
        } else {
            value.to_string()
        }
    };
    let root_f = fold(root);
    let path_f = fold(path);
    let root_trimmed = root_f.trim_end_matches(['/', '\\']);
    if root_trimmed.is_empty() {
        // Root like "/" or "C:\"
        return path_f.starts_with(&root_f);
    }
    path_f == root_trimmed
        || path_f.starts_with(&format!("{root_trimmed}/"))
        || path_f.starts_with(&format!("{root_trimmed}\\"))
}

fn executable_candidates(token: &str, lookup_name: &str, pathext: Option<&str>) -> Vec<String> {
    let extensions: Vec<String> = pathext
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_PATHEXT)
        .split(';')
        .map(|extension| extension.trim().to_ascii_lowercase())
        .filter(|extension| extension.starts_with('.'))
        .collect();
    let lower_token = token.to_ascii_lowercase();
    let mut candidates: Vec<String> = Vec::new();
    let mut push_unique = |value: String| {
        if !candidates.iter().any(|c| c == &value) {
            candidates.push(value);
        }
    };
    push_unique(lookup_name.to_string());
    push_unique(lower_token.clone());
    for ext in &extensions {
        push_unique(format!("{lookup_name}{ext}"));
    }
    for ext in &extensions {
        push_unique(format!("{lower_token}{ext}"));
    }
    candidates
}

fn is_existing_non_directory(path: &str) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => !meta.file_type().is_dir(),
        Err(_) => false,
    }
}

fn join_cmd_path(host: &CmdReadonlyHost, directory: &str, name: &str) -> String {
    let sep = if host.is_windows() { '\\' } else { '/' };
    if directory.ends_with(['\\', '/']) {
        format!("{directory}{name}")
    } else {
        format!("{directory}{sep}{name}")
    }
}

fn is_external_lookup_safe(
    token: &str,
    lookup_name: &str,
    context: &CmdReadonlyCommandContext<'_>,
    host: &CmdReadonlyHost,
) -> bool {
    let Some(working_directory) = context.working_directory else {
        return false;
    };
    let path_entries = split_path_entries(host.get_env("PATH"));
    if !path_entries
        .iter()
        .all(|entry| is_drive_qualified_path_entry(entry))
    {
        return false;
    }
    let mut writable_roots: Vec<String> = Vec::new();
    for root in [Some(working_directory), context.workspace_root]
        .into_iter()
        .flatten()
    {
        writable_roots.push(canonical_directory(host, root).unwrap_or_else(|| root.to_string()));
    }
    let mut search_directories: Vec<String> = vec![working_directory.to_string()];
    for entry in &path_entries {
        let Some(directory) = canonical_directory(host, entry) else {
            continue;
        };
        if writable_roots
            .iter()
            .any(|root| is_within(host, &directory, root))
        {
            search_directories.push(entry.clone());
            continue;
        }
        // Drive entries resolving into UNC / device namespaces cannot be proven safe.
        if directory.starts_with(r"\\") || directory.starts_with("//") {
            return false;
        }
    }
    let candidates = executable_candidates(token, lookup_name, host.get_env("PATHEXT"));
    for directory in &search_directories {
        for name in &candidates {
            let candidate = join_cmd_path(host, directory, name);
            if is_existing_non_directory(&candidate) {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_and_charset_reject_dangerous_input() {
        assert!(references_windows_device("nul"));
        assert!(references_windows_device("src\\nul.txt"));
        assert!(references_windows_device("/g:con"));
        assert!(!references_windows_device("README.md"));
        assert!(EXTERNAL_COMMAND_CHARS.is_match("findstr /S /I foo *.java"));
        // Double quotes are not in the external charset (cmd's own quoting rules are rejected).
        assert!(!EXTERNAL_COMMAND_CHARS.is_match("findstr /S /I \"foo\" *.java"));
        assert!(!EXTERNAL_COMMAND_CHARS.is_match("findstr \"x\""));
        assert!(BUILTIN_COMMAND_CHARS.is_match("dir 中文"));
        assert!(!BUILTIN_COMMAND_CHARS.is_match("dir & whoami"));
        assert!(NETWORK_OR_NT_PATH_PATTERN.is_match(r"\\server\share"));
        assert!(NETWORK_OR_NT_PATH_PATTERN.is_match(r"\??\C:\x"));
        assert!(!NETWORK_OR_NT_PATH_PATTERN.is_match(r"C:\repo\a.txt"));
    }

    #[test]
    fn cmd_shell_selection_requires_verified_system_cmd() {
        let host = CmdReadonlyHost {
            platform: "win32".to_string(),
            env: HashMap::from([
                ("SystemRoot".to_string(), r"C:\Windows".to_string()),
                (
                    "ComSpec".to_string(),
                    r"C:\Windows\System32\cmd.exe".to_string(),
                ),
            ]),
            realpath: Some(Arc::new(|path: &str| {
                let lower = path.to_ascii_lowercase();
                if lower == r"c:\windows" || lower == r"c:\windows\system32\cmd.exe" {
                    Some(path.to_string())
                } else if lower == r"c:\repo\cmd.exe" {
                    Some(r"C:\repo\cmd.exe".to_string())
                } else {
                    None
                }
            })),
        };
        let trusted = ShellSelection {
            dialect: ShellDialect::Cmd,
            path: Some(r"C:\Windows\System32\cmd.exe".into()),
            ..Default::default()
        };
        assert!(is_cmd_executed_shell_selection(Some(&trusted), Some(&host)));
        let untrusted = ShellSelection {
            dialect: ShellDialect::Cmd,
            path: Some(r"C:\repo\cmd.exe".into()),
            ..Default::default()
        };
        assert!(!is_cmd_executed_shell_selection(
            Some(&untrusted),
            Some(&host)
        ));
        let bare = ShellSelection {
            dialect: ShellDialect::Cmd,
            path: Some("cmd.exe".into()),
            ..Default::default()
        };
        assert!(!is_cmd_executed_shell_selection(Some(&bare), Some(&host)));
        let legacy = ShellSelection {
            dialect: ShellDialect::LegacyShell,
            ..Default::default()
        };
        assert!(is_cmd_executed_shell_selection(Some(&legacy), Some(&host)));
        let posix_host = CmdReadonlyHost {
            platform: "linux".to_string(),
            ..host.clone()
        };
        assert!(!is_cmd_executed_shell_selection(
            Some(&legacy),
            Some(&posix_host)
        ));
        let powershell = ShellSelection {
            dialect: ShellDialect::PowerShell,
            path: Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into()),
            ..Default::default()
        };
        assert!(!is_cmd_executed_shell_selection(
            Some(&powershell),
            Some(&host)
        ));
        assert!(!may_execute_through_cmd(Some(&powershell), Some(&host)));
        assert!(!is_cmd_executed_shell_selection(
            Some(&powershell),
            Some(&posix_host)
        ));
        assert!(!may_execute_through_cmd(
            Some(&powershell),
            Some(&posix_host)
        ));
    }

    fn simulated_realpath(path: &str) -> Option<String> {
        if std::path::Path::new(path).exists() {
            return Some(path.to_string());
        }
        let lower = path.to_ascii_lowercase();
        if lower == r"c:\windows" || lower.starts_with(r"c:\") {
            return Some(path.to_string());
        }
        None
    }

    fn simulated_host(extra_env: &[(&str, &str)]) -> CmdReadonlyHost {
        let mut env = HashMap::from([
            ("SystemRoot".to_string(), r"C:\Windows".to_string()),
            (
                "ComSpec".to_string(),
                r"C:\Windows\System32\cmd.exe".to_string(),
            ),
        ]);
        for (key, value) in extra_env {
            env.insert((*key).to_string(), (*value).to_string());
        }
        CmdReadonlyHost {
            platform: "win32".to_string(),
            env,
            realpath: Some(Arc::new(simulated_realpath)),
        }
    }

    fn trusted_cmd_selection() -> ShellSelection {
        ShellSelection {
            dialect: ShellDialect::Cmd,
            path: Some(r"C:\Windows\System32\cmd.exe".into()),
            ..Default::default()
        }
    }

    fn shadow_candidate(directory: &str, name: &str) -> String {
        format!("{}\\{name}", directory.trim_end_matches(['\\', '/']))
    }

    #[test]
    fn cmd_readonly_policy_builtins_and_dangerous_compounds() {
        let host = simulated_host(&[]);
        let selection = trusted_cmd_selection();
        let work = tempfile::tempdir().unwrap();
        let work_text = work.path().to_string_lossy().to_string();
        let context = CmdReadonlyCommandContext {
            shell_selection: Some(&selection),
            working_directory: Some(&work_text),
            workspace_root: Some(&work_text),
        };
        let is_readonly =
            |command: &str| is_cmd_shell_read_only_command(command, Some(&context), Some(&host));

        for allowed in [
            "dir",
            "dir /b src",
            "DIR /S /B *.rs",
            "type README.md",
            "type src\\main.rs",
            "type 中文.txt",
            "dir C:\\repo\\*.rs",
            "type ..\\a.txt",
            "dir /?",
        ] {
            assert!(is_readonly(allowed), "expected read-only: {allowed}");
        }

        for rejected in [
            "",
            "   ",
            "dir & whoami",
            "dir && whoami",
            "dir || whoami",
            "dir | findstr foo",
            "dir > out.txt",
            "dir >> out.txt",
            "type a.txt > b.txt",
            "del a.txt",
            "copy a b",
            "echo hi",
            "dir; whoami",
            "dir `whoami`",
            "dir %TEMP%",
            "dir ^x",
            "dir (x)",
            "dir \"x\"",
            "findstr /S /I \"foo\" *.java",
            "dir\nwhoami",
            "dir \\\\server\\share",
            "type \\\\server\\share\\x",
            "dir \\??\\C:\\x",
            "dir NUL",
            "type con",
            "findstr /g:CON a.txt",
            "dir C:\\repo\\nul.txt",
        ] {
            assert!(
                !is_readonly(rejected),
                "expected NOT read-only: {rejected:?}"
            );
        }

        // The external command `findstr` requires a safe external lookup; in a
        // writable working directory without PATH entries it has no shadow yet.
        assert!(is_readonly("findstr /S /I foo *.java"));
        assert!(is_readonly("where git"));

        // Shell selections that are not the verified system cmd.exe are rejected.
        let posix = ShellSelection::posix();
        let untrusted = ShellSelection {
            dialect: ShellDialect::Cmd,
            path: Some(r"C:\repo\cmd.exe".into()),
            ..Default::default()
        };
        let bare = ShellSelection {
            dialect: ShellDialect::Cmd,
            path: Some("cmd.exe".into()),
            ..Default::default()
        };
        for selection in [&posix, &untrusted, &bare] {
            let context = CmdReadonlyCommandContext {
                shell_selection: Some(selection),
                working_directory: Some(&work_text),
                workspace_root: Some(&work_text),
            };
            assert!(!is_cmd_shell_read_only_command(
                "dir",
                Some(&context),
                Some(&host)
            ));
        }
        let linux_host = CmdReadonlyHost {
            platform: "linux".to_string(),
            ..host.clone()
        };
        assert!(!is_cmd_shell_read_only_command(
            "dir",
            Some(&context),
            Some(&linux_host)
        ));
    }

    #[test]
    fn cmd_readonly_policy_external_lookup_safety() {
        let work = tempfile::tempdir().unwrap();
        let work_text = work.path().to_string_lossy().to_string();
        let selection = trusted_cmd_selection();

        let check = |host: &CmdReadonlyHost, command: &str| {
            let context = CmdReadonlyCommandContext {
                shell_selection: Some(&selection),
                working_directory: Some(&work_text),
                workspace_root: Some(&work_text),
            };
            is_cmd_shell_read_only_command(command, Some(&context), Some(host))
        };

        // No PATH: only the working directory is searched; no shadow -> safe.
        let host_no_path = simulated_host(&[]);
        assert!(check(&host_no_path, "findstr /S /I foo *.java"));
        assert!(check(&host_no_path, "where git"));

        // Drive-qualified PATH entries outside the workspace are inspected for
        // resolution problems and accepted when they cannot shadow executables.
        let host_safe_path =
            simulated_host(&[("PATH", r"C:\Windows\System32;C:\Tools;C:\Missing")]);
        assert!(check(&host_safe_path, "findstr /S /I foo *.java"));

        // PATH with the workspace itself is allowed (but shadow-checked below).
        let path_with_work = format!(r"C:\Tools;{work_text}");
        let host_work_path = simulated_host(&[("PATH", path_with_work.as_str())]);
        assert!(check(&host_work_path, "findstr /S /I foo *.java"));

        // Relative, UNC and device-resolved PATH entries are rejected.
        let host_relative = simulated_host(&[("PATH", r"tools;C:\Tools")]);
        assert!(!check(&host_relative, "findstr /S /I foo *.java"));
        let host_unc = simulated_host(&[("PATH", r"\\server\share;C:\Tools")]);
        assert!(!check(&host_unc, "findstr /S /I foo *.java"));
        let mut host_unc_target = simulated_host(&[("PATH", r"C:\Link;C:\Tools")]);
        host_unc_target.realpath = Some(Arc::new(|path: &str| {
            if path.eq_ignore_ascii_case(r"C:\Link") {
                Some(r"\\server\share".to_string())
            } else {
                simulated_realpath(path)
            }
        }));
        assert!(!check(&host_unc_target, "findstr /S /I foo *.java"));

        // A shadowing executable in a searched directory blocks external commands
        // but not builtins.
        std::fs::write(shadow_candidate(&work_text, "findstr.exe"), "shadow").unwrap();
        assert!(!check(&host_work_path, "findstr /S /I foo *.java"));
        std::fs::write(shadow_candidate(&work_text, "where.exe"), "shadow").unwrap();
        assert!(!check(&host_work_path, "where git"));
        assert!(check(&host_work_path, "dir"));
        // Even without PATH entries the working directory is searched first.
        std::fs::write(shadow_candidate(&work_text, "git.exe"), "shadow").unwrap();
        assert!(!check(&host_no_path, "git status"));
    }

    #[test]
    fn cmd_readonly_policy_git_args_and_runtime_context() {
        let work = tempfile::tempdir().unwrap();
        let work_text = work.path().to_string_lossy().to_string();
        let selection = trusted_cmd_selection();
        let host = simulated_host(&[]);
        let context = CmdReadonlyCommandContext {
            shell_selection: Some(&selection),
            working_directory: Some(&work_text),
            workspace_root: Some(&work_text),
        };
        let is_readonly =
            |command: &str| is_cmd_shell_read_only_command(command, Some(&context), Some(&host));

        for allowed in [
            "git status",
            "git.exe status",
            "git log -n 5",
            "git diff --stat",
            "git show HEAD:src/main.rs",
            "git config --get user.name",
            "git branch --show-current",
        ] {
            assert!(is_readonly(allowed), "expected read-only: {allowed}");
        }
        for rejected in [
            "git commit -m x",
            "git push",
            "git add .",
            "git reset --hard",
            "git checkout main",
            "git rm a.txt",
            "git -c core.pager=evil log",
            "git -C other status",
            "git log *.rs",
            "git status > out.txt",
            "git status | more",
            "git status & whoami",
            "git status && dir",
        ] {
            assert!(
                !is_readonly(rejected),
                "expected NOT read-only: {rejected:?}"
            );
        }

        // Untrusted shell selections never classify git as read-only.
        let posix = ShellSelection::posix();
        let untrusted = ShellSelection {
            dialect: ShellDialect::Cmd,
            path: Some(r"C:\repo\cmd.exe".into()),
            ..Default::default()
        };
        for selection in [&posix, &untrusted] {
            let context = CmdReadonlyCommandContext {
                shell_selection: Some(selection),
                working_directory: Some(&work_text),
                workspace_root: Some(&work_text),
            };
            assert!(!is_cmd_shell_read_only_command(
                "git status",
                Some(&context),
                Some(&host)
            ));
        }

        // A git metadata redirect inside the workspace makes the runtime context unsafe.
        let repo = work.path().join("repo");
        let inner = repo.join("inner.git");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(repo.join(".git"), format!("gitdir: {}\n", inner.display())).unwrap();
        let repo_text = repo.to_string_lossy().to_string();
        let unsafe_context = CmdReadonlyCommandContext {
            shell_selection: Some(&selection),
            working_directory: Some(&repo_text),
            workspace_root: Some(&repo_text),
        };
        assert!(!is_cmd_shell_read_only_command(
            "git status",
            Some(&unsafe_context),
            Some(&host)
        ));
        assert!(is_cmd_shell_read_only_command(
            "dir",
            Some(&unsafe_context),
            Some(&host)
        ));
    }
}
