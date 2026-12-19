//! Installed code editor detection and `openInEditor` command planning.
//!
//! Only known editor definitions are accepted (never arbitrary executables). VS Code-family
//! editors support `ssh-remote` / `wsl` folder URIs; the Windows file manager locator uses
//! `explorer.exe /select,` and macOS uses `open -R`. Real OS icon extraction is not available
//! without platform image tooling, so detected editors carry a neutral fallback icon.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use serde_json::{json, Value};

use crate::platform::open::current_platform_name;
use crate::platform::util;

/// Neutral 16x16 PNG used when real application icon extraction is unavailable.
pub const GENERIC_EDITOR_ICON_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAYAAAAf8/9hAAAAI0lEQVR42mNgGDTAuunbf1LwcDTg6fPX/0nBowYMTwMGDAAA04jlsKKeewMAAAAASUVORK5CYII=";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorInfo {
    pub id: String,
    pub name: String,
    pub icon_data_url: String,
}

#[derive(Debug, Clone, Copy)]
pub struct EditorDef {
    pub id: &'static str,
    pub name: &'static str,
    pub commands: &'static [&'static str],
    pub windows_templates: &'static [&'static str],
    pub macos_apps: &'static [&'static str],
}

pub const EDITOR_DEFS: &[EditorDef] = &[
    EditorDef {
        id: "vscode",
        name: "VS Code",
        commands: &["code"],
        windows_templates: &[
            r"%LOCALAPPDATA%\Programs\Microsoft VS Code\Code.exe",
            r"%ProgramFiles%\Microsoft VS Code\Code.exe",
            r"%ProgramFiles(x86)%\Microsoft VS Code\Code.exe",
        ],
        macos_apps: &["/Applications/Visual Studio Code.app"],
    },
    EditorDef {
        id: "vscode-insiders",
        name: "VS Code Insiders",
        commands: &["code-insiders"],
        windows_templates: &[
            r"%LOCALAPPDATA%\Programs\Microsoft VS Code Insiders\Code - Insiders.exe",
            r"%ProgramFiles%\Microsoft VS Code Insiders\Code - Insiders.exe",
        ],
        macos_apps: &["/Applications/Visual Studio Code - Insiders.app"],
    },
    EditorDef {
        id: "cursor",
        name: "Cursor",
        commands: &["cursor"],
        windows_templates: &[
            r"%LOCALAPPDATA%\Programs\Cursor\Cursor.exe",
            r"%ProgramFiles%\Cursor\Cursor.exe",
        ],
        macos_apps: &["/Applications/Cursor.app"],
    },
    EditorDef {
        id: "windsurf",
        name: "Windsurf",
        commands: &["windsurf"],
        windows_templates: &[
            r"%LOCALAPPDATA%\Programs\Windsurf\Windsurf.exe",
            r"%ProgramFiles%\Windsurf\Windsurf.exe",
        ],
        macos_apps: &["/Applications/Windsurf.app"],
    },
    EditorDef {
        id: "trae",
        name: "Trae",
        commands: &["trae"],
        windows_templates: &[
            r"%LOCALAPPDATA%\Programs\Trae\Trae.exe",
            r"%LOCALAPPDATA%\Programs\Trae CN\Trae.exe",
            r"%LOCALAPPDATA%\Programs\Trae CN\Trae CN.exe",
            r"%ProgramFiles%\Trae\Trae.exe",
            r"%ProgramFiles%\Trae CN\Trae.exe",
        ],
        macos_apps: &["/Applications/Trae.app"],
    },
    EditorDef {
        id: "zed",
        name: "Zed",
        commands: &["zed", "zeditor"],
        windows_templates: &[
            r"%LOCALAPPDATA%\Programs\Zed\Zed.exe",
            r"%ProgramFiles%\Zed\Zed.exe",
        ],
        macos_apps: &["/Applications/Zed.app"],
    },
    EditorDef {
        id: "sublime",
        name: "Sublime Text",
        commands: &["subl"],
        windows_templates: &[
            r"%ProgramFiles%\Sublime Text\sublime_text.exe",
            r"%ProgramFiles%\Sublime Text 3\sublime_text.exe",
        ],
        macos_apps: &["/Applications/Sublime Text.app"],
    },
    EditorDef {
        id: "codebuddy",
        name: "CodeBuddy",
        commands: &["codebuddy"],
        windows_templates: &[
            r"%LOCALAPPDATA%\Programs\CodeBuddy\CodeBuddy.exe",
            r"%ProgramFiles%\CodeBuddy\CodeBuddy.exe",
        ],
        macos_apps: &["/Applications/CodeBuddy.app"],
    },
];

pub fn editor_def(id: &str) -> Option<&'static EditorDef> {
    EDITOR_DEFS.iter().find(|def| def.id == id)
}

fn is_vscode_family(editor_id: &str) -> bool {
    matches!(editor_id, "vscode" | "vscode-insiders")
}

/// Expands `%VAR%` placeholders in Windows install-path templates.
pub fn expand_env_template(
    template: &str,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('%') {
        output.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('%')?;
        let name = &after[..end];
        let value = get_env(name)?.trim().to_owned();
        if value.is_empty() {
            return None;
        }
        output.push_str(&value);
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    Some(PathBuf::from(output))
}

pub fn path_delimiter(platform: &str) -> char {
    if platform == "win32" {
        ';'
    } else {
        ':'
    }
}

fn command_candidates(platform: &str, command: &str) -> Vec<String> {
    if platform != "win32" {
        return vec![command.to_owned()];
    }
    let has_extension = Path::new(command).extension().is_some();
    if has_extension {
        vec![command.to_owned()]
    } else {
        vec![
            format!("{command}.exe"),
            format!("{command}.cmd"),
            format!("{command}.bat"),
            command.to_owned(),
        ]
    }
}

pub fn resolve_command_in_path(
    platform: &str,
    command: &str,
    path_var: &str,
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if command.trim().is_empty() || command.contains(['/', '\\', '\0']) {
        return None;
    }
    let names = command_candidates(platform, command);
    for directory in path_var.split(path_delimiter(platform)) {
        let trimmed = directory.trim().trim_matches('"');
        if trimmed.is_empty() {
            continue;
        }
        for name in &names {
            let candidate = Path::new(trimmed).join(name);
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Detects installed editors. Dependencies are injectable for unit tests.
pub fn detect_editors_with(
    platform: &str,
    get_env: &dyn Fn(&str) -> Option<String>,
    path_exists: &dyn Fn(&Path) -> bool,
    command_lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> Vec<EditorInfo> {
    let mut editors = Vec::new();
    for def in EDITOR_DEFS {
        let installed = match platform {
            "win32" => {
                def.windows_templates
                    .iter()
                    .filter_map(|template| expand_env_template(template, get_env))
                    .any(|path| path_exists(&path))
                    || def
                        .commands
                        .iter()
                        .any(|command| command_lookup(command).is_some())
            }
            "darwin" => {
                def.macos_apps.iter().any(|app| path_exists(Path::new(app)))
                    || def
                        .commands
                        .iter()
                        .any(|command| command_lookup(command).is_some())
            }
            _ => def
                .commands
                .iter()
                .any(|command| command_lookup(command).is_some()),
        };
        if installed {
            editors.push(EditorInfo {
                id: def.id.to_owned(),
                name: def.name.to_owned(),
                icon_data_url: GENERIC_EDITOR_ICON_DATA_URL.to_owned(),
            });
        }
    }
    editors
}

fn real_path_exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

fn real_path_is_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

fn real_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn real_command_lookup(command: &str) -> Option<PathBuf> {
    let platform = current_platform_name();
    let path_var = std::env::var("PATH").unwrap_or_default();
    resolve_command_in_path(platform, command, &path_var, &real_path_is_file)
}

pub fn detect_installed_editors() -> Vec<EditorInfo> {
    detect_editors_with(
        current_platform_name(),
        &real_env,
        &real_path_exists,
        &real_command_lookup,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedEditorLauncher {
    Program(PathBuf),
    MacApp(PathBuf),
}

pub fn resolve_editor_launcher_with(
    platform: &str,
    editor_id: &str,
    get_env: &dyn Fn(&str) -> Option<String>,
    path_exists: &dyn Fn(&Path) -> bool,
    command_lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<ResolvedEditorLauncher> {
    let def = editor_def(editor_id)?;
    match platform {
        "win32" => {
            for template in def.windows_templates {
                if let Some(path) = expand_env_template(template, get_env) {
                    if path_exists(&path) {
                        return Some(ResolvedEditorLauncher::Program(path));
                    }
                }
            }
            for command in def.commands {
                if let Some(path) = command_lookup(command) {
                    return Some(ResolvedEditorLauncher::Program(path));
                }
            }
            None
        }
        "darwin" => {
            for app in def.macos_apps {
                if path_exists(Path::new(app)) {
                    return Some(ResolvedEditorLauncher::MacApp(PathBuf::from(app)));
                }
            }
            for command in def.commands {
                if let Some(path) = command_lookup(command) {
                    return Some(ResolvedEditorLauncher::Program(path));
                }
            }
            None
        }
        _ => def
            .commands
            .iter()
            .find_map(|command| command_lookup(command))
            .map(ResolvedEditorLauncher::Program),
    }
}

fn resolve_editor_launcher(editor_id: &str) -> Option<ResolvedEditorLauncher> {
    resolve_editor_launcher_with(
        current_platform_name(),
        editor_id,
        &real_env,
        &real_path_exists,
        &real_command_lookup,
    )
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenInEditorRemoteTarget {
    Ssh {
        host: String,
        port: Option<u16>,
        username: Option<String>,
        ssh_config_alias: Option<String>,
    },
    Wsl {
        distro: String,
        user: Option<String>,
    },
    Docker {
        container: String,
    },
    Server,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenInEditorOptions {
    pub path_kind: Option<String>,
    pub remote_target: Option<OpenInEditorRemoteTarget>,
    pub workspace_identity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenInEditorRequest {
    pub editor_id: String,
    pub path: String,
    pub options: OpenInEditorOptions,
}

fn optional_string_field(
    map: &serde_json::Map<String, Value>,
    method: &str,
    key: &str,
) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {key} must be a string"
        )),
    }
}

pub fn parse_remote_target(
    value: &Value,
    method: &str,
) -> Result<OpenInEditorRemoteTarget, String> {
    let Value::Object(map) = value else {
        return Err(format!(
            "invalid arguments for {method}: remoteTarget must be an object"
        ));
    };
    let Some(kind) = map.get("kind").and_then(Value::as_str) else {
        return Err(format!(
            "invalid arguments for {method}: remoteTarget.kind must be a string"
        ));
    };
    match kind {
        "ssh" => {
            let host = optional_string_field(map, method, "host")?.unwrap_or_default();
            let ssh_config_alias = optional_string_field(map, method, "sshConfigAlias")?
                .map(|alias| alias.trim().to_owned());
            let ssh_config_alias = ssh_config_alias.filter(|alias| !alias.is_empty());
            let host = host.trim().to_owned();
            if host.is_empty() && ssh_config_alias.is_none() {
                return Err(format!(
                    "invalid arguments for {method}: remoteTarget.host must be a non-empty string"
                ));
            }
            let username =
                optional_string_field(map, method, "username")?.map(|user| user.trim().to_owned());
            let port = match map.get("port") {
                None | Some(Value::Null) => None,
                Some(Value::Number(number)) => match number.as_u64() {
                    Some(port) if (1..=65_535).contains(&port) => Some(port as u16),
                    _ => {
                        return Err(format!(
                            "invalid arguments for {method}: remoteTarget.port must be a valid port"
                        ));
                    }
                },
                Some(_) => {
                    return Err(format!(
                        "invalid arguments for {method}: remoteTarget.port must be a number"
                    ));
                }
            };
            Ok(OpenInEditorRemoteTarget::Ssh {
                host,
                port,
                username: username.filter(|user| !user.is_empty()),
                ssh_config_alias,
            })
        }
        "wsl" => {
            let distro = optional_string_field(map, method, "distro")?.unwrap_or_default();
            let user =
                optional_string_field(map, method, "user")?.map(|user| user.trim().to_owned());
            Ok(OpenInEditorRemoteTarget::Wsl {
                distro: distro.trim().to_owned(),
                user: user.filter(|user| !user.is_empty()),
            })
        }
        "docker" => {
            let container = optional_string_field(map, method, "container")?.unwrap_or_default();
            let container = container.trim().to_owned();
            if container.is_empty() {
                return Err(format!(
                    "invalid arguments for {method}: remoteTarget.container must be a non-empty string"
                ));
            }
            Ok(OpenInEditorRemoteTarget::Docker { container })
        }
        "server" => Ok(OpenInEditorRemoteTarget::Server),
        other => Err(format!(
            "invalid arguments for {method}: unsupported remoteTarget kind: {other}"
        )),
    }
}

pub fn parse_open_in_editor_request(args: &[Value]) -> Result<OpenInEditorRequest, String> {
    const METHOD: &str = "openInEditor";
    let editor_id = util::arg_string(args, METHOD, 0, "editorId")?;
    if editor_id.trim().is_empty() {
        return Err(format!(
            "invalid arguments for {METHOD}: editorId must not be empty"
        ));
    }
    let path = util::arg_string(args, METHOD, 1, "path")?;
    if path.trim().is_empty() || path.contains('\0') {
        return Err(format!("invalid arguments for {METHOD}: invalid path"));
    }
    let mut options = OpenInEditorOptions::default();
    match args.get(2) {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            options.path_kind = match map.get("pathKind") {
                None | Some(Value::Null) => None,
                Some(Value::String(kind)) if kind == "file" || kind == "directory" => {
                    Some(kind.clone())
                }
                Some(_) => {
                    return Err(format!(
                        "invalid arguments for {METHOD}: options.pathKind must be file or directory"
                    ));
                }
            };
            options.workspace_identity = optional_string_field(map, METHOD, "workspaceIdentity")?;
            if let Some(target) = map.get("remoteTarget").filter(|value| !value.is_null()) {
                options.remote_target = Some(parse_remote_target(target, METHOD)?);
            }
        }
        Some(_) => {
            return Err(format!(
                "invalid arguments for {METHOD}: options must be an object"
            ));
        }
    }
    Ok(OpenInEditorRequest {
        editor_id,
        path,
        options,
    })
}

// ---------------------------------------------------------------------------
// Plan building & execution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenPlan {
    Spawn {
        program: PathBuf,
        args: Vec<String>,
    },
    WindowsExplorerSelect {
        path: String,
    },
    MacOpenReveal {
        path: String,
    },
    MacOpenApp {
        app_path: PathBuf,
        args: Vec<String>,
    },
}

pub fn percent_encode_component(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~') {
            output.push(*byte as char);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

fn normalize_remote_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if normalized.starts_with('/') {
        normalized
    } else {
        format!("/{normalized}")
    }
}

fn encode_remote_path(path: &str) -> String {
    normalize_remote_path(path)
        .split('/')
        .map(percent_encode_component)
        .collect::<Vec<_>>()
        .join("/")
}

pub fn build_vscode_ssh_folder_uri(
    path: &str,
    target: &OpenInEditorRemoteTarget,
) -> Result<String, String> {
    let OpenInEditorRemoteTarget::Ssh {
        host,
        port,
        username,
        ssh_config_alias,
    } = target
    else {
        return Err("invalid SSH remote target".to_owned());
    };
    let authority = if let Some(alias) = ssh_config_alias
        .as_deref()
        .filter(|alias| !alias.is_empty())
    {
        alias.to_owned()
    } else {
        let user_host = match username.as_deref().filter(|user| !user.is_empty()) {
            Some(user) => format!("{user}@{host}"),
            None => host.clone(),
        };
        match port {
            Some(port) if *port != 22 => format!("{user_host}:{port}"),
            _ => user_host,
        }
    };
    Ok(format!(
        "vscode-remote://ssh-remote+{}{}",
        percent_encode_component(&authority),
        encode_remote_path(path)
    ))
}

pub fn build_vscode_wsl_folder_uri(
    path: &str,
    target: &OpenInEditorRemoteTarget,
) -> Result<String, String> {
    let OpenInEditorRemoteTarget::Wsl { distro, .. } = target else {
        return Err("invalid WSL remote target".to_owned());
    };
    let distro = distro.trim();
    if distro.is_empty() {
        return Err("missing WSL distro for VS Code Remote-WSL".to_owned());
    }
    Ok(format!(
        "vscode-remote://wsl+{}{}",
        percent_encode_component(distro),
        encode_remote_path(path)
    ))
}

pub fn build_wsl_unc_path(path: &str, distro: &str) -> Result<String, String> {
    let distro = distro.trim();
    if distro.is_empty() {
        return Err("missing WSL distro for Windows Explorer".to_owned());
    }
    let normalized = normalize_remote_path(path);
    let suffix = normalized
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("\\");
    if suffix.is_empty() {
        Ok(format!(r"\\wsl.localhost\{distro}"))
    } else {
        Ok(format!(r"\\wsl.localhost\{distro}\{suffix}"))
    }
}

/// Normalizes a target path to the native backslash form `explorer.exe /select,` requires.
///
/// Frontend paths can come from `file://` URLs (`C:/Users/.../page.html`) or path joins over
/// mixed separators; Explorer silently ignores `/select,` for forward-slash or drive-relative
/// inputs and opens a plain folder window instead. Blank, quote/control-bearing, relative,
/// device (`\\.\`) and drive-relative (`C:foo`) inputs are rejected so callers can fall back to
/// opening the containing directory instead of spawning an unhelpful window.
pub fn normalize_windows_explorer_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch == '"' || ch == '\0')
    {
        return Err("invalid path for Windows Explorer".to_owned());
    }
    let mut raw = trimmed.replace('/', "\\");
    if raw.len() >= 8 && raw[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
        raw = format!(r"\\{}", &raw[8..]);
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        raw = rest.to_owned();
    }
    if raw.starts_with(r"\\.\") || raw.starts_with(r"\\?\") {
        return Err("device paths are not supported by Windows Explorer".to_owned());
    }
    let (prefix, body) = if let Some(rest) = raw.strip_prefix(r"\\") {
        (r"\\", rest)
    } else if raw.starts_with('\\') {
        // 没有盘符的根相对路径（例如空工作区拼出的 `/pelican-bike.html`）在不同盘符下含义
        // 不明确；拒绝后由前端回退打开所在目录，避免误开当前盘符根目录。
        return Err("path must be absolute for Windows Explorer".to_owned());
    } else {
        ("", raw.as_str())
    };
    let segments: Vec<&str> = body
        .split('\\')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if segments.is_empty() {
        return Err("path must be absolute for Windows Explorer".to_owned());
    }
    if prefix.is_empty() {
        let first = segments[0].as_bytes();
        if first.len() < 2 || !first[0].is_ascii_alphabetic() || first[1] != b':' {
            return Err("path must be absolute for Windows Explorer".to_owned());
        }
        // `C:foo` 是盘符相对路径，不是绝对路径。
        if segments[0].len() > 2 {
            return Err("path must be absolute for Windows Explorer".to_owned());
        }
    }
    let joined = if prefix.is_empty() {
        segments.join("\\")
    } else {
        format!("{prefix}{}", segments.join("\\"))
    };
    // `C:` 必须补回根分隔符，否则 `Path::new("C:")` 会解析为当前目录而不是盘符根。
    if joined.len() == 2 && joined.as_bytes()[1] == b':' {
        Ok(format!("{joined}\\"))
    } else {
        Ok(joined)
    }
}

/// Exact raw command-line argument for `explorer.exe /select,` (path already normalized).
pub fn windows_explorer_select_arg(path: &str) -> String {
    format!("/select,\"{path}\"")
}

fn contains_cmd_metacharacters(value: &str) -> bool {
    value.chars().any(|ch| {
        matches!(
            ch,
            '&' | '|' | '<' | '>' | '^' | '%' | '"' | '!' | '\r' | '\n' | '\0'
        )
    })
}

fn program_plan(platform: &str, program: PathBuf, args: Vec<String>) -> Result<OpenPlan, String> {
    let extension = program
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if platform == "win32" && (extension == "cmd" || extension == "bat") {
        if contains_cmd_metacharacters(&program.to_string_lossy())
            || args.iter().any(|arg| contains_cmd_metacharacters(arg))
        {
            return Err(
                "editor CLI arguments contain characters unsupported by the Windows cmd shim"
                    .to_owned(),
            );
        }
        let mut command_args = vec!["/C".to_owned(), program.to_string_lossy().into_owned()];
        command_args.extend(args);
        return Ok(OpenPlan::Spawn {
            program: PathBuf::from("cmd.exe"),
            args: command_args,
        });
    }
    Ok(OpenPlan::Spawn { program, args })
}

fn launcher_plan(
    platform: &str,
    launcher: ResolvedEditorLauncher,
    args: Vec<String>,
) -> Result<OpenPlan, String> {
    match launcher {
        ResolvedEditorLauncher::Program(program) => program_plan(platform, program, args),
        ResolvedEditorLauncher::MacApp(app_path) => Ok(OpenPlan::MacOpenApp { app_path, args }),
    }
}

/// Builds the process launch plan for `openInEditor`. All OS interactions are deferred to
/// [`execute_open_plan`], keeping command/URI construction unit-testable.
pub fn build_open_editor_plan(
    platform: &str,
    editor_id: &str,
    path: &str,
    options: &OpenInEditorOptions,
    resolve_editor: &dyn Fn(&str) -> Option<ResolvedEditorLauncher>,
    path_kind_probe: &dyn Fn(&Path) -> Option<bool>,
) -> Result<OpenPlan, String> {
    let is_explorer = editor_id == "explorer";
    let is_finder = editor_id == "finder";
    if is_explorer || is_finder {
        if is_explorer && platform != "win32" {
            return Err("unknown editor: explorer".to_owned());
        }
        if is_finder && platform != "darwin" {
            return Err("unknown editor: finder".to_owned());
        }
        if let Some(remote) = &options.remote_target {
            if is_explorer {
                return match remote {
                    OpenInEditorRemoteTarget::Wsl { distro, .. } => {
                        let unc =
                            normalize_windows_explorer_path(&build_wsl_unc_path(path, distro)?)?;
                        if options.path_kind.as_deref() == Some("file") {
                            Ok(OpenPlan::WindowsExplorerSelect { path: unc })
                        } else {
                            Ok(OpenPlan::Spawn {
                                program: PathBuf::from("explorer.exe"),
                                args: vec![unc],
                            })
                        }
                    }
                    _ => Err("remote target is not supported for explorer".to_owned()),
                };
            }
            return Err(format!("remote target is not supported for {editor_id}"));
        }
        if is_explorer {
            let normalized = normalize_windows_explorer_path(path)?;
            return match path_kind_probe(Path::new(&normalized)) {
                None => Err("path does not exist".to_owned()),
                Some(true) => Ok(OpenPlan::Spawn {
                    program: PathBuf::from("explorer.exe"),
                    args: vec![normalized],
                }),
                Some(false) => Ok(OpenPlan::WindowsExplorerSelect { path: normalized }),
            };
        }
        return match path_kind_probe(Path::new(path)) {
            None => Err("path does not exist".to_owned()),
            Some(true) => Ok(OpenPlan::Spawn {
                program: PathBuf::from("open"),
                args: vec![path.to_owned()],
            }),
            Some(false) => Ok(OpenPlan::MacOpenReveal {
                path: path.to_owned(),
            }),
        };
    }
    if editor_def(editor_id).is_none() {
        return Err(format!("unknown editor: {editor_id}"));
    }
    if let Some(remote) = &options.remote_target {
        if !is_vscode_family(editor_id) {
            return Err(format!(
                "remote target is not supported for editor: {editor_id}"
            ));
        }
        let uri = match remote {
            OpenInEditorRemoteTarget::Ssh { .. } => build_vscode_ssh_folder_uri(path, remote)?,
            OpenInEditorRemoteTarget::Wsl { .. } => build_vscode_wsl_folder_uri(path, remote)?,
            OpenInEditorRemoteTarget::Docker { .. } | OpenInEditorRemoteTarget::Server => {
                return Err(format!(
                    "remote target is not supported for editor: {editor_id}"
                ));
            }
        };
        let flag = if options.path_kind.as_deref() == Some("file") {
            "--file-uri"
        } else {
            "--folder-uri"
        };
        let args = vec![flag.to_owned(), uri];
        let launcher = resolve_editor(editor_id)
            .ok_or_else(|| format!("editor is not installed: {editor_id}"))?;
        return launcher_plan(platform, launcher, args);
    }
    let launcher =
        resolve_editor(editor_id).ok_or_else(|| format!("editor is not installed: {editor_id}"))?;
    launcher_plan(platform, launcher, vec![path.to_owned()])
}

pub fn execute_open_plan(plan: OpenPlan) -> Result<(), String> {
    match plan {
        OpenPlan::Spawn { program, args } => {
            let mut command = Command::new(&program);
            command.args(&args);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                // CREATE_NO_WINDOW: `.cmd`/`.bat` editor shims launch through
                // cmd.exe; hide its console window when spawned from the GUI host.
                command.creation_flags(0x0800_0000);
            }
            command
                .spawn()
                .map(|_| ())
                .map_err(|error| format!("failed to launch {}: {error}", program.display()))
        }
        OpenPlan::WindowsExplorerSelect { path } => {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                Command::new("explorer.exe")
                    .raw_arg(windows_explorer_select_arg(&path))
                    .spawn()
                    .map(|_| ())
                    .map_err(|error| format!("failed to reveal path in Explorer: {error}"))
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = path;
                Err("explorer is only available on Windows".to_owned())
            }
        }
        OpenPlan::MacOpenReveal { path } => Command::new("open")
            .arg("-R")
            .arg(&path)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("failed to reveal path in Finder: {error}")),
        OpenPlan::MacOpenApp { app_path, args } => Command::new("open")
            .arg("-a")
            .arg(&app_path)
            .arg("--args")
            .args(&args)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("failed to open application: {error}")),
    }
}

pub fn get_installed_editors() -> Value {
    match serde_json::to_value(detect_installed_editors()) {
        Ok(value) => value,
        Err(error) => json!({ "__error": error.to_string() }),
    }
}

pub fn open_in_editor(request: OpenInEditorRequest) -> Value {
    let platform = current_platform_name();
    let probe =
        |path: &Path| -> Option<bool> { fs::metadata(path).ok().map(|metadata| metadata.is_dir()) };
    match build_open_editor_plan(
        platform,
        &request.editor_id,
        &request.path,
        &request.options,
        &resolve_editor_launcher,
        &probe,
    ) {
        Ok(plan) => match execute_open_plan(plan) {
            Ok(()) => json!({ "success": true }),
            Err(error) => json!({ "success": false, "error": error }),
        },
        Err(error) => json!({ "success": false, "error": error }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn env_templates_expand_and_require_all_variables() {
        let env = env_from(&[("LOCALAPPDATA", r"C:\Users\me\AppData\Local")]);
        assert_eq!(
            expand_env_template(r"%LOCALAPPDATA%\Programs\Microsoft VS Code\Code.exe", &env),
            Some(PathBuf::from(
                r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.exe"
            ))
        );
        assert_eq!(
            expand_env_template(r"%ProgramFiles%\Vendor\App.exe", &env),
            None
        );
        assert_eq!(
            expand_env_template("plain/path", &env),
            Some(PathBuf::from("plain/path"))
        );
        assert_eq!(expand_env_template("%BROKEN", &env), None);
    }

    #[test]
    fn command_lookup_scans_path_and_prefers_windows_executables() {
        let dir =
            std::env::temp_dir().join(format!("witcode-editors-path-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("code.exe");
        fs::write(&exe, b"stub").unwrap();
        fs::write(dir.join("subl"), b"stub").unwrap();
        let is_file = |path: &Path| fs::metadata(path).map(|m| m.is_file()).unwrap_or(false);
        let path_var = format!("{};{}", dir.to_string_lossy(), r"C:\missing");
        assert_eq!(
            resolve_command_in_path("win32", "code", &path_var, &is_file),
            Some(exe)
        );
        let linux_dir = Path::new("/usr/local/bin").join("subl");
        let linux_is_file = |path: &Path| path == linux_dir;
        assert_eq!(
            resolve_command_in_path("linux", "subl", "/usr/local/bin:/usr/bin", &linux_is_file),
            Some(linux_dir.clone())
        );
        assert_eq!(
            resolve_command_in_path("win32", "missing", &path_var, &is_file),
            None
        );
        assert_eq!(
            resolve_command_in_path("linux", "../evil", &path_var, &is_file),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_detection_uses_platform_specific_sources() {
        let env = env_from(&[
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
            ("ProgramFiles", r"C:\Program Files"),
        ]);
        let exists = |path: &Path| {
            path == Path::new(r"C:\Users\me\AppData\Local\Programs\Cursor\Cursor.exe")
                || path == Path::new(r"C:\Program Files\Zed\Zed.exe")
        };
        let command = |name: &str| match name {
            "code" => Some(PathBuf::from(r"C:\shims\code.cmd")),
            _ => None,
        };
        let editors = detect_editors_with("win32", &env, &exists, &command);
        let ids: Vec<&str> = editors.iter().map(|editor| editor.id.as_str()).collect();
        assert_eq!(ids, vec!["vscode", "cursor", "zed"]);
        assert_eq!(editors[0].name, "VS Code");
        assert!(editors[0]
            .icon_data_url
            .starts_with("data:image/png;base64,"));

        let mac_exists = |path: &Path| path == Path::new("/Applications/Cursor.app");
        let no_command = |_: &str| None;
        let mac_editors = detect_editors_with("darwin", &env, &mac_exists, &no_command);
        assert_eq!(
            mac_editors
                .iter()
                .map(|editor| editor.id.as_str())
                .collect::<Vec<_>>(),
            vec!["cursor"]
        );

        let linux_command = |name: &str| match name {
            "code" => Some(PathBuf::from("/usr/bin/code")),
            "zed" => Some(PathBuf::from("/usr/bin/zed")),
            _ => None,
        };
        let linux_editors = detect_editors_with("linux", &env, &exists, &linux_command);
        assert_eq!(
            linux_editors
                .iter()
                .map(|editor| editor.id.as_str())
                .collect::<Vec<_>>(),
            vec!["vscode", "zed"]
        );
    }

    #[test]
    fn editor_launcher_resolution_prefers_installed_app_paths() {
        let env = env_from(&[("LOCALAPPDATA", r"C:\Local"), ("ProgramFiles", r"C:\PF")]);
        let exists = |path: &Path| path == Path::new(r"C:\Local\Programs\Cursor\Cursor.exe");
        let command = |name: &str| match name {
            "code" => Some(PathBuf::from(r"C:\shims\code.cmd")),
            "cursor" => Some(PathBuf::from(r"C:\shims\cursor.cmd")),
            _ => None,
        };
        assert_eq!(
            resolve_editor_launcher_with("win32", "cursor", &env, &exists, &command),
            Some(ResolvedEditorLauncher::Program(PathBuf::from(
                r"C:\Local\Programs\Cursor\Cursor.exe"
            )))
        );
        assert_eq!(
            resolve_editor_launcher_with("win32", "vscode", &env, &exists, &command),
            Some(ResolvedEditorLauncher::Program(PathBuf::from(
                r"C:\shims\code.cmd"
            )))
        );
        assert_eq!(
            resolve_editor_launcher_with("win32", "sublime", &env, &exists, &|_: &str| None),
            None
        );
        let mac_exists = |path: &Path| path == Path::new("/Applications/Visual Studio Code.app");
        assert_eq!(
            resolve_editor_launcher_with("darwin", "vscode", &env, &mac_exists, &|_| None),
            Some(ResolvedEditorLauncher::MacApp(PathBuf::from(
                "/Applications/Visual Studio Code.app"
            )))
        );
        assert_eq!(
            resolve_editor_launcher_with("linux", "unknown", &env, &exists, &command),
            None
        );
    }

    #[test]
    fn open_in_editor_request_parses_options_and_validates_shapes() {
        let request = parse_open_in_editor_request(&[
            json!("vscode"),
            json!("/home/me/proj"),
            json!({
                "pathKind": "file",
                "workspaceIdentity": "ws-1",
                "remoteTarget": {
                    "kind": "ssh", "host": "example.com", "port": 2222,
                    "username": "me", "sshConfigAlias": " box "
                }
            }),
        ])
        .unwrap();
        assert_eq!(request.editor_id, "vscode");
        assert_eq!(request.options.path_kind.as_deref(), Some("file"));
        assert_eq!(
            request.options.remote_target,
            Some(OpenInEditorRemoteTarget::Ssh {
                host: "example.com".to_owned(),
                port: Some(2222),
                username: Some("me".to_owned()),
                ssh_config_alias: Some("box".to_owned()),
            })
        );

        let minimal = parse_open_in_editor_request(&[json!("explorer"), json!("C:\\tmp")]).unwrap();
        assert_eq!(minimal.options, OpenInEditorOptions::default());

        let wsl = parse_open_in_editor_request(&[
            json!("explorer"),
            json!("/home/me"),
            json!({"remoteTarget": {"kind": "wsl", "distro": " Ubuntu ", "user": "me"}}),
        ])
        .unwrap();
        assert_eq!(
            wsl.options.remote_target,
            Some(OpenInEditorRemoteTarget::Wsl {
                distro: "Ubuntu".to_owned(),
                user: Some("me".to_owned()),
            })
        );

        for bad in [
            vec![json!(""), json!("a")],
            vec![json!("vscode"), json!("")],
            vec![json!("vscode"), json!("a"), json!("bad")],
            vec![json!("vscode"), json!("a"), json!({"pathKind": "link"})],
            vec![
                json!("vscode"),
                json!("a"),
                json!({"remoteTarget": {"kind": "ftp"}}),
            ],
            vec![
                json!("vscode"),
                json!("a"),
                json!({"remoteTarget": {"kind": "ssh"}}),
            ],
            vec![
                json!("vscode"),
                json!("a"),
                json!({"remoteTarget": {"kind": "ssh", "host": "h", "port": 70000}}),
            ],
            vec![
                json!("vscode"),
                json!("a"),
                json!({"remoteTarget": {"kind": "docker"}}),
            ],
        ] {
            assert!(
                parse_open_in_editor_request(&bad).is_err(),
                "expected invalid request: {bad:?}"
            );
        }
    }

    #[test]
    fn vscode_remote_uris_encode_authority_and_path() {
        let ssh = OpenInEditorRemoteTarget::Ssh {
            host: "example.com".to_owned(),
            port: Some(2222),
            username: Some("me".to_owned()),
            ssh_config_alias: None,
        };
        assert_eq!(
            build_vscode_ssh_folder_uri("/home/me/my project/测试", &ssh).unwrap(),
            "vscode-remote://ssh-remote+me%40example.com%3A2222/home/me/my%20project/%E6%B5%8B%E8%AF%95"
        );
        let alias = OpenInEditorRemoteTarget::Ssh {
            host: "ignored".to_owned(),
            port: None,
            username: None,
            ssh_config_alias: Some("my-box".to_owned()),
        };
        assert_eq!(
            build_vscode_ssh_folder_uri("/srv/app", &alias).unwrap(),
            "vscode-remote://ssh-remote+my-box/srv/app"
        );
        let wsl = OpenInEditorRemoteTarget::Wsl {
            distro: "Ubuntu 22".to_owned(),
            user: None,
        };
        assert_eq!(
            build_vscode_wsl_folder_uri("/home/me/proj", &wsl).unwrap(),
            "vscode-remote://wsl+Ubuntu%2022/home/me/proj"
        );
        let no_distro = OpenInEditorRemoteTarget::Wsl {
            distro: "  ".to_owned(),
            user: None,
        };
        assert_eq!(
            build_vscode_wsl_folder_uri("/home/me", &no_distro).unwrap_err(),
            "missing WSL distro for VS Code Remote-WSL"
        );
    }

    #[test]
    fn wsl_unc_paths_map_linux_paths_to_localhost_share() {
        assert_eq!(
            build_wsl_unc_path("/home/me/proj", "Ubuntu").unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\proj"
        );
        assert_eq!(
            build_wsl_unc_path("/", "Ubuntu").unwrap(),
            r"\\wsl.localhost\Ubuntu"
        );
        assert!(build_wsl_unc_path("/home", " ").is_err());
    }

    #[test]
    fn open_plans_cover_local_editors_vscode_remote_and_locators() {
        let resolved = |id: &str| -> Option<ResolvedEditorLauncher> {
            match id {
                "vscode" => Some(ResolvedEditorLauncher::Program(PathBuf::from(
                    r"C:\Apps\Code.exe",
                ))),
                "cursor" => Some(ResolvedEditorLauncher::MacApp(PathBuf::from(
                    "/Applications/Cursor.app",
                ))),
                _ => None,
            }
        };
        let probe = |path: &Path| -> Option<bool> {
            match path.to_string_lossy().as_ref() {
                r"C:\tmp\file.txt" => Some(false),
                "/tmp/file.txt" => Some(false),
                r"C:\tmp" | "/tmp" | r"\\wsl.localhost\Ubuntu\home" => Some(true),
                _ => None,
            }
        };

        let local = build_open_editor_plan(
            "win32",
            "vscode",
            r"C:\work\demo",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            local,
            OpenPlan::Spawn {
                program: PathBuf::from(r"C:\Apps\Code.exe"),
                args: vec![r"C:\work\demo".to_owned()],
            }
        );

        let mac = build_open_editor_plan(
            "darwin",
            "cursor",
            "/Users/me/proj",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            mac,
            OpenPlan::MacOpenApp {
                app_path: PathBuf::from("/Applications/Cursor.app"),
                args: vec!["/Users/me/proj".to_owned()],
            }
        );

        let ssh_options = OpenInEditorOptions {
            path_kind: Some("file".to_owned()),
            remote_target: Some(OpenInEditorRemoteTarget::Ssh {
                host: "example.com".to_owned(),
                port: None,
                username: Some("me".to_owned()),
                ssh_config_alias: None,
            }),
            workspace_identity: None,
        };
        let ssh_plan = build_open_editor_plan(
            "win32",
            "vscode",
            "/srv/app/main.rs",
            &ssh_options,
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            ssh_plan,
            OpenPlan::Spawn {
                program: PathBuf::from(r"C:\Apps\Code.exe"),
                args: vec![
                    "--file-uri".to_owned(),
                    "vscode-remote://ssh-remote+me%40example.com/srv/app/main.rs".to_owned(),
                ],
            }
        );

        let explorer_file = build_open_editor_plan(
            "win32",
            "explorer",
            r"C:\tmp\file.txt",
            &OpenInEditorOptions {
                path_kind: Some("file".to_owned()),
                ..Default::default()
            },
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            explorer_file,
            OpenPlan::WindowsExplorerSelect {
                path: r"C:\tmp\file.txt".to_owned(),
            }
        );

        let explorer_dir = build_open_editor_plan(
            "win32",
            "explorer",
            r"C:\tmp",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            explorer_dir,
            OpenPlan::Spawn {
                program: PathBuf::from("explorer.exe"),
                args: vec![r"C:\tmp".to_owned()],
            }
        );

        let explorer_wsl = build_open_editor_plan(
            "win32",
            "explorer",
            "/home/me/notes.md",
            &OpenInEditorOptions {
                path_kind: Some("file".to_owned()),
                remote_target: Some(OpenInEditorRemoteTarget::Wsl {
                    distro: "Ubuntu".to_owned(),
                    user: None,
                }),
                workspace_identity: None,
            },
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            explorer_wsl,
            OpenPlan::WindowsExplorerSelect {
                path: r"\\wsl.localhost\Ubuntu\home\me\notes.md".to_owned(),
            }
        );

        let finder = build_open_editor_plan(
            "darwin",
            "finder",
            "/tmp/file.txt",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            finder,
            OpenPlan::MacOpenReveal {
                path: "/tmp/file.txt".to_owned(),
            }
        );

        assert_eq!(
            build_open_editor_plan(
                "win32",
                "nope",
                "x",
                &OpenInEditorOptions::default(),
                &resolved,
                &probe
            )
            .unwrap_err(),
            "unknown editor: nope"
        );
        let missing = build_open_editor_plan(
            "win32",
            "sublime",
            "x",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe,
        )
        .unwrap_err();
        assert_eq!(missing, "editor is not installed: sublime");
        let unsupported_remote =
            build_open_editor_plan("win32", "cursor", "/srv", &ssh_options, &resolved, &probe)
                .unwrap_err();
        assert!(unsupported_remote.contains("remote target is not supported"));
        let missing_path = build_open_editor_plan(
            "win32",
            "explorer",
            r"C:\missing",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe,
        )
        .unwrap_err();
        assert_eq!(missing_path, "path does not exist");
        assert!(build_open_editor_plan(
            "linux",
            "explorer",
            "/tmp",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe
        )
        .is_err());
    }

    #[test]
    fn explorer_select_normalizes_windows_paths_for_spaces_unicode_and_drive_case() {
        // `file://` URL parsing and mixed path joins produce forward slashes; Explorer ignores
        // `/select,` for those and opens a plain folder window. Normalize to native backslashes
        // while preserving spaces, Chinese names and the original drive-letter casing.
        assert_eq!(
            normalize_windows_explorer_path("C:/Users/Admin/我的 项目/pelican bike.html").unwrap(),
            r"C:\Users\Admin\我的 项目\pelican bike.html"
        );
        assert_eq!(
            normalize_windows_explorer_path(r"c:\work\\sub//市 场\index.html").unwrap(),
            r"c:\work\sub\市 场\index.html"
        );
        assert_eq!(
            normalize_windows_explorer_path(r"  D:/dev/demo/a,b (1).html  ").unwrap(),
            r"D:\dev\demo\a,b (1).html"
        );
        assert_eq!(
            normalize_windows_explorer_path(r"\\?\C:\work\index.html").unwrap(),
            r"C:\work\index.html"
        );
        assert_eq!(
            normalize_windows_explorer_path(r"\\?\UNC\server\share\index.html").unwrap(),
            r"\\server\share\index.html"
        );
        assert_eq!(
            normalize_windows_explorer_path(r"\\wsl.localhost\Ubuntu\home\me\笔记 1.html").unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\笔记 1.html"
        );
        assert_eq!(normalize_windows_explorer_path(r"C:/").unwrap(), r"C:\");

        for invalid in [
            "",
            "   ",
            "relative/file.html",
            "C:relative.html",
            r"\pelican-bike.html",
            r"\\?\C:relative.html",
            r"\\.\C:\work\file.html",
            "C:/work/bad\"quote.html",
            "C:/work/line\nbreak.html",
        ] {
            assert!(
                normalize_windows_explorer_path(invalid).is_err(),
                "expected invalid Explorer path: {invalid:?}"
            );
        }

        // One raw command-line argument exactly as Explorer's `/select,` syntax expects.
        assert_eq!(
            windows_explorer_select_arg(r"C:\Users\Admin\我的 项目\pelican bike.html"),
            r#"/select,"C:\Users\Admin\我的 项目\pelican bike.html""#
        );
    }

    #[test]
    fn explorer_plan_uses_normalized_path_for_probe_and_select() {
        let probe = |path: &Path| -> Option<bool> {
            match path.to_string_lossy().as_ref() {
                r"C:\Users\Admin\我的 项目\pelican bike.html" => Some(false),
                r"C:\work\目录" => Some(true),
                _ => None,
            }
        };
        let resolved = |_: &str| -> Option<ResolvedEditorLauncher> { None };

        let file = build_open_editor_plan(
            "win32",
            "explorer",
            "C:/Users/Admin/我的 项目/pelican bike.html",
            &OpenInEditorOptions {
                path_kind: Some("file".to_owned()),
                ..Default::default()
            },
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            file,
            OpenPlan::WindowsExplorerSelect {
                path: r"C:\Users\Admin\我的 项目\pelican bike.html".to_owned(),
            }
        );

        let directory = build_open_editor_plan(
            "win32",
            "explorer",
            "C:/work/目录",
            &OpenInEditorOptions::default(),
            &resolved,
            &probe,
        )
        .unwrap();
        assert_eq!(
            directory,
            OpenPlan::Spawn {
                program: PathBuf::from("explorer.exe"),
                args: vec![r"C:\work\目录".to_owned()],
            }
        );

        // A malformed/root-relative path fails the plan so the frontend falls back to opening
        // the containing directory instead of spawning Explorer on an unrelated root.
        let malformed = build_open_editor_plan(
            "win32",
            "explorer",
            "/pelican-bike.html",
            &OpenInEditorOptions {
                path_kind: Some("file".to_owned()),
                ..Default::default()
            },
            &resolved,
            &probe,
        )
        .unwrap_err();
        assert!(malformed.contains("absolute"));
    }

    #[test]
    fn cmd_shims_are_invoked_through_cmd_exe_with_metacharacter_guard() {
        let plan = program_plan(
            "win32",
            PathBuf::from(r"C:\shims\code.cmd"),
            vec![r"C:\work\demo".to_owned()],
        )
        .unwrap();
        assert_eq!(
            plan,
            OpenPlan::Spawn {
                program: PathBuf::from("cmd.exe"),
                args: vec![
                    "/C".to_owned(),
                    r"C:\shims\code.cmd".to_owned(),
                    r"C:\work\demo".to_owned(),
                ],
            }
        );
        assert!(program_plan(
            "win32",
            PathBuf::from(r"C:\shims\code.cmd"),
            vec![r"C:\work\a&b".to_owned()],
        )
        .is_err());
        assert!(program_plan(
            "win32",
            PathBuf::from(r"C:\shims\code.cmd"),
            vec![r"C:\work\%PATH%".to_owned()],
        )
        .is_err());
        assert!(program_plan(
            "win32",
            PathBuf::from("code.cmd"),
            vec![r"C:\work".to_owned()]
        )
        .is_ok());
        let direct = program_plan(
            "win32",
            PathBuf::from(r"C:\Apps\Code.exe"),
            vec![r"C:\work\a&b".to_owned()],
        )
        .unwrap();
        assert_eq!(
            direct,
            OpenPlan::Spawn {
                program: PathBuf::from(r"C:\Apps\Code.exe"),
                args: vec![r"C:\work\a&b".to_owned()],
            }
        );
    }
}
