//! Windows integrated terminal shell discovery
//! (upstream `integratedTerminalShells.ts` + `windowsGitBashDiscovery/discovery.ts`).

use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use witcode_storage::paths::{system_home_dir, WitcodeEnv};

pub const FIXED_GIT_BASH_PATHS: [&str; 2] = [
    "C:\\Program Files\\Git\\bin\\bash.exe",
    "C:\\Program Files (x86)\\Git\\bin\\bash.exe",
];
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
const REGISTRY_TIMEOUT_MS: u64 = 3000;
const MAX_INSTALL_RECORD_BYTES: usize = 64 * 1024;
const REGISTRY_SCRIPT: &str = r#"
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
foreach ($hive in @([Microsoft.Win32.RegistryHive]::CurrentUser, [Microsoft.Win32.RegistryHive]::LocalMachine)) {
  foreach ($view in @([Microsoft.Win32.RegistryView]::Registry64, [Microsoft.Win32.RegistryView]::Registry32)) {
    $base = $null
    $key = $null
    try {
      $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($hive, $view)
      $key = $base.OpenSubKey('Software\\GitForWindows')
      if ($null -ne $key) {
        $path = $key.GetValue('InstallPath')
        if ($path -is [string] -and $path.Length -gt 0) { [Console]::WriteLine($path) }
      }
    } catch {} finally {
      if ($null -ne $key) { $key.Dispose() }
      if ($null -ne $base) { $base.Dispose() }
    }
  }
}"#;

/// `win32.isAbsolute` semantics (true for drive, UNC and root-relative paths).
fn win_is_absolute(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.starts_with('\\')
        || value.starts_with('/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'))
}

/// Lexical Windows path normalization matching `path.win32.normalize` closely.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let last_normal = out
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_)));
                if last_normal {
                    out.pop();
                } else if !has_root {
                    out.push("..");
                }
            }
            Component::Prefix(prefix) => {
                out.push(prefix.as_os_str());
            }
            Component::RootDir => {
                has_root = true;
                out.push(component.as_os_str());
            }
            Component::Normal(segment) => out.push(segment),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn join_segments(base: &Path, segments: &[&str]) -> PathBuf {
    let mut out = base.to_path_buf();
    for segment in segments {
        out.push(segment);
    }
    normalize_path(&out)
}

fn strip_quotes(value: &str) -> &str {
    let trimmed = value.trim();
    let trimmed = trimmed.strip_prefix('"').unwrap_or(trimmed);
    trimmed.strip_suffix('"').unwrap_or(trimmed)
}

/// Upstream `getEnv`: case-insensitive lookup, trim, strip surrounding quotes.
fn get_env(env: &WitcodeEnv, key: &str) -> Option<String> {
    let raw = env.get(key)?;
    let cleaned = strip_quotes(raw);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn split_path(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(strip_quotes)
        .filter(|entry| !entry.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Parses a Windows path into `(drive_prefix, rest_segments)` with `/` or `\`
/// accepted as separators, mirroring `path.win32` handling of mixed separators
/// regardless of the host OS.
fn parse_windows_path(value: &str) -> Option<(String, Vec<String>)> {
    let replaced = value.trim().replace('/', "\\");
    let (prefix, rest) = if replaced.len() >= 2 && replaced.as_bytes()[1] == b':' {
        let drive = replaced[..2].to_ascii_uppercase();
        (
            format!("{drive}\\"),
            replaced[2..].trim_start_matches('\\').to_string(),
        )
    } else if let Some(unc) = replaced.strip_prefix("\\\\") {
        let mut parts = unc.split('\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        if server.is_empty() || share.is_empty() {
            return None;
        }
        let rest: Vec<&str> = parts.collect();
        return Some((
            format!("\\\\{server}\\{share}\\"),
            rest.into_iter().map(str::to_string).collect(),
        ));
    } else if replaced.starts_with('\\') {
        (
            "\\".to_string(),
            replaced.trim_start_matches('\\').to_string(),
        )
    } else {
        return None;
    };
    let segments = rest
        .split('\\')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .map(str::to_string)
        .collect();
    Some((prefix, segments))
}

fn win_join(base: &str, segments: &[&str]) -> String {
    match parse_windows_path(base) {
        Some((prefix, mut parts)) => {
            for segment in segments {
                match *segment {
                    ".." => {
                        parts.pop();
                    }
                    "." | "" => {}
                    other => parts.push(other.to_string()),
                }
            }
            format!("{prefix}{}", parts.join("\\"))
        }
        None => {
            let mut out = base.trim().trim_end_matches(['\\', '/']).to_string();
            for segment in segments {
                out.push('\\');
                out.push_str(segment);
            }
            out
        }
    }
}

fn win_parent(path: &str, levels: usize) -> String {
    match parse_windows_path(path) {
        Some((prefix, mut parts)) => {
            for _ in 0..levels {
                parts.pop();
            }
            format!("{prefix}{}", parts.join("\\"))
        }
        None => path.to_string(),
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

async fn read_small_text_file(path: &Path) -> io::Result<String> {
    let metadata = tokio::fs::metadata(path).await?;
    if metadata.len() > MAX_INSTALL_RECORD_BYTES as u64 {
        return Err(io::Error::other("Installation record too large"));
    }
    let bytes = tokio::fs::read(path).await?;
    if bytes.len() > MAX_INSTALL_RECORD_BYTES {
        return Err(io::Error::other("Installation record too large"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Windows `CREATE_NO_WINDOW` process creation flag.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns the process creation flags for the PowerShell registry probe.
///
/// The desktop host is a GUI-subsystem executable, so spawning the
/// console-subsystem `powershell.exe` without `CREATE_NO_WINDOW` would open a
/// visible console window while discovering shell installations.
fn powershell_probe_creation_flags() -> u32 {
    #[cfg(windows)]
    {
        CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Applies the registry-probe creation flags to a pending spawn command.
fn apply_powershell_probe_creation_flags(command: &mut std::process::Command) {
    let flags = powershell_probe_creation_flags();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: hide the PowerShell probe console window.
        command.creation_flags(flags);
    }
    #[cfg(not(windows))]
    {
        let _ = (command, flags);
    }
}

fn powershell_script_output(env: &WitcodeEnv) -> Result<Vec<String>, String> {
    let system_root = get_env(env, "SystemRoot").unwrap_or_else(|| "C:\\Windows".to_string());
    let powershell = join_segments(
        Path::new(&system_root),
        &["System32", "WindowsPowerShell", "v1.0", "powershell.exe"],
    );
    let mut command = std::process::Command::new(&powershell);
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        REGISTRY_SCRIPT,
    ]);
    apply_powershell_probe_creation_flags(&mut command);
    let output = command.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("powershell exited with {}", output.status));
    }
    if output.stdout.len() > MAX_INSTALL_RECORD_BYTES {
        return Err("Installation record too large".to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

async fn read_registry_install_roots(env: &WitcodeEnv) -> Vec<String> {
    let env = env.clone();
    let task = tokio::task::spawn_blocking(move || powershell_script_output(&env));
    match tokio::time::timeout(Duration::from_millis(REGISTRY_TIMEOUT_MS), task).await {
        Ok(Ok(Ok(roots))) => roots,
        _ => Vec::new(),
    }
}

fn system_drive(env: &WitcodeEnv) -> String {
    if let Some(drive) = get_env(env, "SystemDrive") {
        if drive.ends_with('\\') {
            return drive;
        }
        return format!("{drive}\\");
    }
    let system_root = get_env(env, "SystemRoot").unwrap_or_else(|| "C:\\Windows".to_string());
    let bytes = system_root.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return format!("{}\\", &system_root[..2]);
    }
    "C:\\".to_string()
}

// ── Callback types ────────────────────────────────────────────────────────────

pub type IsExecutableFn = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

pub type ReadRegistryInstallRootsFn = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>> + Send + Sync,
>;

pub type ReadTextFileFn =
    Arc<dyn Fn(&Path) -> Pin<Box<dyn Future<Output = io::Result<String>> + Send>> + Send + Sync>;

/// Discovery overrides (upstream `WindowsGitBashDiscoveryOptions` minus
/// `env`/`platform`, which come from [`crate::system::SystemServiceOptions`]).
#[derive(Clone, Default)]
pub struct GitBashDiscoveryOverrides {
    pub is_executable: Option<IsExecutableFn>,
    pub read_registry_install_roots: Option<ReadRegistryInstallRootsFn>,
    pub read_text_file: Option<ReadTextFileFn>,
    /// Overrides the `os.homedir()` fallback when `USERPROFILE` is absent.
    pub home_dir: Option<PathBuf>,
}

/// Result of Windows Git Bash discovery (upstream `WindowsGitBashInstallation`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitBashInstallation {
    pub path: String,
    pub source: String,
}

/// Windows integrated terminal shell option (upstream `IntegratedTerminalShellOption`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IntegratedTerminalShellOption {
    pub dialect: String,
    pub id: String,
    pub label: String,
    pub path: String,
    pub source: String,
}

/// `listIntegratedTerminalShellOptions`.
pub async fn list_integrated_terminal_shell_options(
    env: &WitcodeEnv,
    platform: &str,
    discovery: &GitBashDiscoveryOverrides,
) -> Vec<IntegratedTerminalShellOption> {
    if platform != "win32" {
        return Vec::new();
    }
    let cmd_path = get_env(env, "ComSpec").unwrap_or_else(|| "cmd.exe".to_string());
    let mut options = vec![IntegratedTerminalShellOption {
        dialect: "cmd".to_string(),
        id: format!("cmd:{cmd_path}"),
        label: "CMD".to_string(),
        path: cmd_path,
        source: "system".to_string(),
    }];
    if let Some(git_bash) = discover_windows_git_bash(env, platform, discovery).await {
        options.push(IntegratedTerminalShellOption {
            dialect: "git-bash".to_string(),
            id: format!("git-bash:{}", git_bash.path),
            label: "Git Bash".to_string(),
            path: git_bash.path.clone(),
            source: git_bash.source,
        });
    }
    options
}

/// `discoverWindowsGitBash`.
pub async fn discover_windows_git_bash(
    env: &WitcodeEnv,
    platform: &str,
    overrides: &GitBashDiscoveryOverrides,
) -> Option<GitBashInstallation> {
    if platform != "win32" {
        return None;
    }
    let probe: IsExecutableFn = overrides
        .is_executable
        .clone()
        .unwrap_or_else(|| Arc::new(is_executable_file));
    let exists = |path: &str| -> bool { probe(Path::new(path)) };
    let from_root = |root: &str, source: &str| -> Option<GitBashInstallation> {
        let root = strip_quotes(root);
        if !win_is_absolute(root) {
            return None;
        }
        let bash = win_join(root, &["bin", "bash.exe"]);
        let cmd_git = win_join(root, &["cmd", "git.exe"]);
        let launcher = win_join(root, &["git-bash.exe"]);
        if exists(&bash) && exists(&cmd_git) && exists(&launcher) {
            Some(GitBashInstallation {
                path: bash,
                source: source.to_string(),
            })
        } else {
            None
        }
    };

    for fixed in FIXED_GIT_BASH_PATHS {
        if exists(fixed) {
            return Some(GitBashInstallation {
                path: fixed.to_string(),
                source: "system".to_string(),
            });
        }
    }

    let path_dirs: Vec<String> = split_path(&get_env(env, "PATH").unwrap_or_default());
    let mut extensions: Vec<String> =
        split_path(&get_env(env, "PATHEXT").unwrap_or_else(|| DEFAULT_PATHEXT.to_string()))
            .into_iter()
            .map(|extension| extension.to_ascii_lowercase())
            .collect();
    if !extensions.iter().any(|extension| extension == ".exe") {
        extensions.insert(0, ".exe".to_string());
    }

    for dir in &path_dirs {
        let mut files: Vec<String> = vec!["git".to_string()];
        files.extend(extensions.iter().map(|extension| format!("git{extension}")));
        for file in files {
            let candidate = win_join(dir, &[&file]);
            if !exists(&candidate) {
                continue;
            }
            for levels in [1usize, 2usize] {
                let root = win_parent(dir, levels);
                let bash = win_join(&root, &["bin", "bash.exe"]);
                if exists(&bash) {
                    return Some(GitBashInstallation {
                        path: bash,
                        source: "path".to_string(),
                    });
                }
            }
        }
    }
    for dir in &path_dirs {
        let launcher = win_join(dir, &["git-bash.exe"]);
        if exists(&launcher) {
            if let Some(installation) = from_root(dir, "path") {
                return Some(installation);
            }
        }
    }

    let mut root_candidates: Vec<String> = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(base) = get_env(env, key) {
            root_candidates.push(win_join(&base, &["Git"]));
        }
    }
    if let Some(root) = get_env(env, "GIT_INSTALL_ROOT") {
        root_candidates.push(root);
    }
    for root in &root_candidates {
        if let Some(installation) = from_root(root, "system") {
            return Some(installation);
        }
    }

    let registry_roots: Vec<String> = match &overrides.read_registry_install_roots {
        Some(read) => read().await.unwrap_or_default(),
        None => read_registry_install_roots(env).await,
    };
    for root in &registry_roots {
        if let Some(installation) = from_root(root, "system") {
            return Some(installation);
        }
    }

    let user_root = get_env(env, "USERPROFILE")
        .or_else(|| overrides.home_dir.as_ref().map(|path| path_string(path)))
        .or_else(|| system_home_dir().ok().map(|path| path_string(&path)))
        .unwrap_or_default();
    let mut scoop_roots: Vec<(String, &'static str)> = Vec::new();
    for key in ["SCOOP", "SCOOP_GLOBAL"] {
        if let Some(root) = get_env(env, key) {
            scoop_roots.push((root, "system"));
        }
    }
    let config_home =
        get_env(env, "XDG_CONFIG_HOME").unwrap_or_else(|| win_join(&user_root, &[".config"]));
    let scoop_config = win_join(&config_home, &["scoop", "config.json"]);
    let read_text: ReadTextFileFn = overrides.read_text_file.clone().unwrap_or_else(|| {
        Arc::new(|path: &Path| {
            let path = path.to_path_buf();
            Box::pin(async move { read_small_text_file(&path).await })
        })
    });
    if let Ok(text) = read_text(Path::new(&scoop_config)).await {
        if text.len() <= MAX_INSTALL_RECORD_BYTES {
            let trimmed = text.strip_prefix('\u{feff}').unwrap_or(&text);
            if let Ok(Value::Object(config)) = serde_json::from_str::<Value>(trimmed) {
                for key in ["ROOT_PATH", "GLOBAL_PATH"] {
                    if let Some((_, Value::String(value))) = config
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case(key))
                    {
                        scoop_roots.push((value.clone(), "system"));
                    }
                }
            }
        }
    }
    for dir in &path_dirs {
        let trimmed = dir.trim_end_matches(['\\', '/']);
        let basename = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
        if basename.eq_ignore_ascii_case("shims") {
            scoop_roots.push((win_parent(trimmed, 1), "path"));
        }
    }
    scoop_roots.push((win_join(&user_root, &["scoop"]), "system"));
    for (root, source) in &scoop_roots {
        let root = strip_quotes(root);
        if !win_is_absolute(root) {
            continue;
        }
        let current = win_join(root, &["apps", "git", "current"]);
        if let Some(installation) = from_root(&current, source) {
            return Some(installation);
        }
    }

    for key in [
        "ChocolateyToolsLocation",
        "ChocolateyBinRoot",
        "chocolatey_bin_root",
    ] {
        let Some(root) = get_env(env, key) else {
            continue;
        };
        let tools_root = if win_is_absolute(&root) {
            root
        } else {
            win_join(&system_drive(env), &[&root])
        };
        let git_root = win_join(&tools_root, &["git"]);
        if let Some(installation) = from_root(&git_root, "system") {
            return Some(installation);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_probe_creation_flags_hide_console_window_on_windows() {
        #[cfg(windows)]
        assert_eq!(powershell_probe_creation_flags(), 0x0800_0000);
        #[cfg(not(windows))]
        assert_eq!(powershell_probe_creation_flags(), 0);
    }
}
