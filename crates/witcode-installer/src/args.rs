//! Command line parsing for both binaries and the worker result protocol.
//!
//! Parsing is pure and operates on already-split arguments (as provided by
//! `std::env::args` / `CommandLineToArgvW`). Matching surrounding double quotes
//! are stripped from option values so tests and hand-written wrappers can pass
//! `--dir "\"C:\\Program Files\\WitCode\""` as well as a normal argv entry.

use crate::guid::normalize_product_code;
use crate::Scope;
use std::path::PathBuf;

/// Usage text for `witcode-setup.exe --help`.
pub const SETUP_USAGE: &str = "\
WitCode 安装程序

用法：
  witcode-setup.exe
      启动图形安装向导。

  witcode-setup.exe --silent --scope current|all [--dir <路径>] [--log <日志>] [--result <结果文件>]
      静默安装。退出码：0 成功，1 安装失败，2 参数错误。

  witcode-setup.exe --elevated-install --scope all --dir <路径> --result <结果文件> --log <日志>
      内部提权工人模式（由安装程序通过 UAC 启动）。

  witcode-setup.exe --help
      显示此帮助。
";

/// Usage text for `witcode-uninstaller.exe --help`.
pub const UNINSTALL_USAGE: &str = "\
WitCode 卸载程序

用法：
  witcode-uninstaller.exe
      启动图形卸载向导。

  witcode-uninstaller.exe --silent
      静默卸载。退出码：0 成功，1 失败，2 参数错误。

  witcode-uninstaller.exe --from-temp --root <安装目录> --product-code <GUID> --machine 0|1 --log <日志> [--silent]
      内部模式：由安装目录中的卸载程序复制到 %TEMP% 后运行。

  witcode-uninstaller.exe --help
      显示此帮助。
";

/// Command selected for `witcode-setup.exe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupCommand {
    /// No arguments: show the GUI wizard.
    Gui,
    /// `--help` / `-h`.
    Help,
    /// `--silent ...`.
    SilentInstall(SilentInstallArgs),
    /// `--elevated-install ...` internal worker.
    ElevatedInstall(ElevatedInstallArgs),
}

/// Arguments of `--silent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SilentInstallArgs {
    pub scope: Scope,
    pub dir: Option<String>,
    pub log: Option<PathBuf>,
    pub result: Option<PathBuf>,
}

/// Arguments of the internal UAC worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElevatedInstallArgs {
    pub scope: Scope,
    pub dir: String,
    pub result: PathBuf,
    pub log: PathBuf,
}

/// Command selected for `witcode-uninstaller.exe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UninstallCommand {
    /// No arguments: launcher GUI.
    Gui,
    /// `--help` / `-h`.
    Help,
    /// `--silent`: launcher in silent mode.
    Silent,
    /// `--from-temp ...`: copied worker process.
    FromTemp(TempUninstallArgs),
}

/// Arguments of the `%TEMP%` uninstaller copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempUninstallArgs {
    pub root: PathBuf,
    pub product_code: String,
    pub machine: bool,
    pub log: PathBuf,
    pub silent: bool,
}

/// Argument/usage error. Carries a human readable reason (Chinese).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

fn strip_surrounding_quotes(value: &str) -> &str {
    let mut s = value.trim();
    loop {
        let bytes = s.as_bytes();
        if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
            s = s[1..s.len() - 1].trim();
        } else {
            break;
        }
    }
    s
}

/// Splits `--name=value` or returns the token unchanged.
fn split_option(token: &str) -> (&str, Option<&str>) {
    if token.starts_with("--") {
        if let Some((name, value)) = token.split_once('=') {
            return (name, Some(value));
        }
    }
    (token, None)
}

/// Retrieves the value for a `--flag value` or `--flag=value` option.
fn take_value(
    args: &[String],
    index: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, UsageError> {
    if let Some(v) = inline {
        return Ok(strip_surrounding_quotes(v).to_string());
    }
    if *index + 1 >= args.len() {
        return Err(UsageError(format!("选项 {flag} 缺少参数值。")));
    }
    *index += 1;
    Ok(strip_surrounding_quotes(&args[*index]).to_string())
}

fn parse_scope(value: &str) -> Result<Scope, UsageError> {
    Scope::from_cli(value)
        .ok_or_else(|| UsageError(format!("无效的安装范围：{value}（应为 current 或 all）。")))
}

/// Parses `witcode-setup.exe` arguments (without argv[0]).
pub fn parse_setup_args(args: &[String]) -> Result<SetupCommand, UsageError> {
    if args.is_empty() {
        return Ok(SetupCommand::Gui);
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h" | "/?") {
        return Ok(SetupCommand::Help);
    }

    let mut silent = false;
    let mut elevated = false;
    let mut scope: Option<Scope> = None;
    let mut dir: Option<String> = None;
    let mut log: Option<PathBuf> = None;
    let mut result: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        let token = args[i].as_str();
        let (name, inline) = split_option(token);
        match name {
            "--silent" => {
                if inline.is_some() {
                    return Err(UsageError("选项 --silent 不接受参数值。".into()));
                }
                silent = true;
            }
            "--elevated-install" => {
                if inline.is_some() {
                    return Err(UsageError("选项 --elevated-install 不接受参数值。".into()));
                }
                elevated = true;
            }
            "--scope" => {
                let v = take_value(args, &mut i, inline, "--scope")?;
                scope = Some(parse_scope(&v)?);
            }
            "--dir" => {
                dir = Some(take_value(args, &mut i, inline, "--dir")?);
            }
            "--log" => {
                log = Some(PathBuf::from(take_value(args, &mut i, inline, "--log")?));
            }
            "--result" => {
                result = Some(PathBuf::from(take_value(args, &mut i, inline, "--result")?));
            }
            "--help" | "-h" => {
                if args.len() == 1 {
                    return Ok(SetupCommand::Help);
                }
                return Err(UsageError("--help 不能与其他参数同时使用。".into()));
            }
            other => {
                return Err(UsageError(format!("未知参数：{other}")));
            }
        }
        i += 1;
    }

    if silent && elevated {
        return Err(UsageError(
            "--silent 与 --elevated-install 不能同时使用。".into(),
        ));
    }

    if elevated {
        let scope =
            scope.ok_or_else(|| UsageError("--elevated-install 需要 --scope all。".into()))?;
        if scope != Scope::All {
            return Err(UsageError("--elevated-install 仅支持 --scope all。".into()));
        }
        let dir = dir.ok_or_else(|| UsageError("--elevated-install 需要 --dir。".into()))?;
        if dir.is_empty() {
            return Err(UsageError("--elevated-install 的 --dir 不能为空。".into()));
        }
        let result =
            result.ok_or_else(|| UsageError("--elevated-install 需要 --result。".into()))?;
        let log = log.ok_or_else(|| UsageError("--elevated-install 需要 --log。".into()))?;
        return Ok(SetupCommand::ElevatedInstall(ElevatedInstallArgs {
            scope,
            dir,
            result,
            log,
        }));
    }

    if silent {
        let scope =
            scope.ok_or_else(|| UsageError("--silent 模式需要 --scope current|all。".into()))?;
        if let Some(d) = &dir {
            if d.is_empty() {
                return Err(UsageError("--dir 不能为空。".into()));
            }
        }
        return Ok(SetupCommand::SilentInstall(SilentInstallArgs {
            scope,
            dir,
            log,
            result,
        }));
    }

    // Remaining combination (e.g. only --scope given) is not a valid mode.
    if scope.is_some() || dir.is_some() || log.is_some() || result.is_some() {
        return Err(UsageError(
            "缺少安装模式：请使用 --silent，或直接不带参数运行以打开图形界面。".into(),
        ));
    }
    Ok(SetupCommand::Gui)
}

/// Parses `witcode-uninstaller.exe` arguments (without argv[0]).
pub fn parse_uninstall_args(args: &[String]) -> Result<UninstallCommand, UsageError> {
    if args.is_empty() {
        return Ok(UninstallCommand::Gui);
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h" | "/?") {
        return Ok(UninstallCommand::Help);
    }

    let mut from_temp = false;
    let mut silent = false;
    let mut root: Option<PathBuf> = None;
    let mut product_code: Option<String> = None;
    let mut machine: Option<bool> = None;
    let mut log: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        let token = args[i].as_str();
        let (name, inline) = split_option(token);
        match name {
            "--silent" => {
                if inline.is_some() {
                    return Err(UsageError("选项 --silent 不接受参数值。".into()));
                }
                silent = true;
            }
            "--from-temp" => {
                if inline.is_some() {
                    return Err(UsageError("选项 --from-temp 不接受参数值。".into()));
                }
                from_temp = true;
            }
            "--root" => {
                root = Some(PathBuf::from(take_value(args, &mut i, inline, "--root")?));
            }
            "--product-code" => {
                let v = take_value(args, &mut i, inline, "--product-code")?;
                product_code = Some(v);
            }
            "--machine" => {
                let v = take_value(args, &mut i, inline, "--machine")?;
                machine = match v.trim() {
                    "0" => Some(false),
                    "1" => Some(true),
                    _ => {
                        return Err(UsageError(format!(
                            "无效的 --machine 值：{v}（应为 0 或 1）。"
                        )))
                    }
                };
            }
            "--log" => {
                log = Some(PathBuf::from(take_value(args, &mut i, inline, "--log")?));
            }
            "--help" | "-h" => {
                return Err(UsageError("--help 不能与其他参数同时使用。".into()));
            }
            other => {
                return Err(UsageError(format!("未知参数：{other}")));
            }
        }
        i += 1;
    }

    if from_temp {
        let root = root.ok_or_else(|| UsageError("--from-temp 需要 --root。".into()))?;
        if root.as_os_str().is_empty() {
            return Err(UsageError("--root 不能为空。".into()));
        }
        let code =
            product_code.ok_or_else(|| UsageError("--from-temp 需要 --product-code。".into()))?;
        let code = normalize_product_code(&code)
            .ok_or_else(|| UsageError(format!("无效的产品代码：{code}。")))?;
        let machine =
            machine.ok_or_else(|| UsageError("--from-temp 需要 --machine 0|1。".into()))?;
        let log = log.ok_or_else(|| UsageError("--from-temp 需要 --log。".into()))?;
        return Ok(UninstallCommand::FromTemp(TempUninstallArgs {
            root,
            product_code: code,
            machine,
            log,
            silent,
        }));
    }

    if silent {
        for (present, flag) in [
            (root.is_some(), "--root"),
            (product_code.is_some(), "--product-code"),
            (machine.is_some(), "--machine"),
            (log.is_some(), "--log"),
        ] {
            if present {
                return Err(UsageError(format!("{flag} 只能与 --from-temp 一起使用。")));
            }
        }
        return Ok(UninstallCommand::Silent);
    }

    if root.is_some() || product_code.is_some() || machine.is_some() || log.is_some() {
        return Err(UsageError(
            "缺少运行模式：请使用 --from-temp（内部模式），或不带参数启动界面。".into(),
        ));
    }
    Ok(UninstallCommand::Gui)
}

/// Builds the command line arguments passed to the elevated install worker.
pub fn elevated_worker_args(scope: Scope, dir: &str, result: &str, log: &str) -> Vec<String> {
    vec![
        "--elevated-install".into(),
        "--scope".into(),
        scope.as_cli().into(),
        "--dir".into(),
        dir.into(),
        "--result".into(),
        result.into(),
        "--log".into(),
        log.into(),
    ]
}

/// Builds the argument vector for the `%TEMP%` uninstaller copy.
pub fn temp_uninstall_args(
    root: &str,
    product_code: &str,
    machine: bool,
    log: &str,
    silent: bool,
) -> Vec<String> {
    let mut args = vec![
        "--from-temp".into(),
        "--root".into(),
        root.into(),
        "--product-code".into(),
        product_code.into(),
        "--machine".into(),
        if machine { "1".into() } else { "0".into() },
        "--log".into(),
        log.into(),
    ];
    if silent {
        args.push("--silent".into());
    }
    args
}

/// Result written to `--result` by a worker process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerResult {
    Ok,
    Err(String),
}

impl WorkerResult {
    /// Serializes to the result file format (`OK` or `ERR:<reason>`).
    pub fn to_file_text(&self) -> String {
        match self {
            Self::Ok => "OK".to_string(),
            Self::Err(reason) => format!("ERR:{}", reason.replace(['\r', '\n'], " ")),
        }
    }

    /// Parses result file content. Tolerates a UTF-8 BOM and surrounding
    /// whitespace/newlines. Unknown content yields `None`.
    pub fn parse_file_text(text: &str) -> Option<Self> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let trimmed = text.trim();
        if trimmed == "OK" {
            return Some(Self::Ok);
        }
        if let Some(reason) = trimmed.strip_prefix("ERR:") {
            let reason = reason.trim();
            if !reason.is_empty() {
                return Some(Self::Err(reason.to_string()));
            }
        }
        None
    }
}

/// Writes `OK` / `ERR:<reason>` as UTF-8 to the specified result file.
pub fn write_result_file(path: &std::path::Path, result: &WorkerResult) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, result.to_file_text())
}

/// Reads and parses a worker result file.
pub fn read_result_file(path: &std::path::Path) -> Result<WorkerResult, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("无法读取安装结果文件 {}：{e}", path.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("安装结果文件 {} 不是有效的 UTF-8 文本。", path.display()))?;
    WorkerResult::parse_file_text(&text)
        .ok_or_else(|| format!("安装结果文件 {} 的内容格式无效。", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn setup_no_args_is_gui_and_help() {
        assert_eq!(parse_setup_args(&[]), Ok(SetupCommand::Gui));
        assert_eq!(parse_setup_args(&v(&["--help"])), Ok(SetupCommand::Help));
        assert_eq!(parse_setup_args(&v(&["-h"])), Ok(SetupCommand::Help));
    }

    #[test]
    fn silent_requires_scope() {
        let err = parse_setup_args(&v(&["--silent"])).unwrap_err();
        assert!(err.0.contains("--scope"));
        let err = parse_setup_args(&v(&["--silent", "--scope", "machine"])).unwrap_err();
        assert!(err.0.contains("安装范围"));
        let err = parse_setup_args(&v(&["--silent", "--scope"])).unwrap_err();
        assert!(err.0.contains("缺少参数值"));
    }

    #[test]
    fn silent_parses_quoted_path_with_spaces() {
        let args = v(&[
            "--silent",
            "--scope",
            "all",
            "--dir",
            "\"C:\\Program Files\\WitCode Custom\"",
            "--log",
            "\"C:\\Users\\Alice\\My Logs\\setup.log\"",
            "--result",
            "C:\\Temp\\result with space.txt",
        ]);
        let parsed = parse_setup_args(&args).unwrap();
        assert_eq!(
            parsed,
            SetupCommand::SilentInstall(SilentInstallArgs {
                scope: Scope::All,
                dir: Some("C:\\Program Files\\WitCode Custom".into()),
                log: Some(PathBuf::from("C:\\Users\\Alice\\My Logs\\setup.log")),
                result: Some(PathBuf::from("C:\\Temp\\result with space.txt")),
            })
        );
    }

    #[test]
    fn silent_supports_equals_form_and_defaults() {
        let args = v(&["--silent", "--scope=current", "--dir=C:\\Apps\\Wit Code"]);
        assert_eq!(
            parse_setup_args(&args).unwrap(),
            SetupCommand::SilentInstall(SilentInstallArgs {
                scope: Scope::Current,
                dir: Some("C:\\Apps\\Wit Code".into()),
                log: None,
                result: None,
            })
        );
    }

    #[test]
    fn elevated_worker_parsing_and_round_trip() {
        let args = elevated_worker_args(
            Scope::All,
            "C:\\Program Files\\WitCode",
            "C:\\Temp\\result.txt",
            "C:\\Temp\\setup.log",
        );
        let parsed = parse_setup_args(&args).unwrap();
        assert_eq!(
            parsed,
            SetupCommand::ElevatedInstall(ElevatedInstallArgs {
                scope: Scope::All,
                dir: "C:\\Program Files\\WitCode".into(),
                result: PathBuf::from("C:\\Temp\\result.txt"),
                log: PathBuf::from("C:\\Temp\\setup.log"),
            })
        );
        assert!(parse_setup_args(&v(&[
            "--elevated-install",
            "--scope",
            "current",
            "--dir",
            "C:\\x",
            "--result",
            "r",
            "--log",
            "l"
        ]))
        .is_err());
        assert!(parse_setup_args(&v(&[
            "--elevated-install",
            "--scope",
            "all",
            "--dir",
            "C:\\x"
        ]))
        .is_err());
    }

    #[test]
    fn setup_rejects_unknown_and_incomplete_modes() {
        assert!(parse_setup_args(&v(&["--silent", "--scope", "all", "--bogus"])).is_err());
        assert!(parse_setup_args(&v(&["--scope", "all"])).is_err());
        assert!(parse_setup_args(&v(&[
            "--silent",
            "--elevated-install",
            "--scope",
            "all",
            "--dir",
            "x",
            "--result",
            "r",
            "--log",
            "l"
        ]))
        .is_err());
    }

    #[test]
    fn uninstaller_parsing_modes() {
        assert_eq!(parse_uninstall_args(&[]), Ok(UninstallCommand::Gui));
        assert_eq!(
            parse_uninstall_args(&v(&["--help"])),
            Ok(UninstallCommand::Help)
        );
        assert_eq!(
            parse_uninstall_args(&v(&["--silent"])),
            Ok(UninstallCommand::Silent)
        );
        assert!(parse_uninstall_args(&v(&["--silent", "--root", "C:\\x"])).is_err());
        assert!(parse_uninstall_args(&v(&["--machine", "1"])).is_err());
    }

    #[test]
    fn temp_uninstaller_round_trip_with_quoted_paths() {
        let args = temp_uninstall_args(
            "C:\\Program Files\\WitCode",
            "{176da09d-79f0-4241-bd7a-ddeec69e59e9}",
            true,
            "C:\\Users\\A B\\AppData\\Local\\Temp\\uninstall.log",
            true,
        );
        let quoted: Vec<String> = args
            .iter()
            .map(|a| {
                if a.contains(' ') {
                    format!("\"{a}\"")
                } else {
                    a.clone()
                }
            })
            .collect();
        let parsed = parse_uninstall_args(&quoted).unwrap();
        assert_eq!(
            parsed,
            UninstallCommand::FromTemp(TempUninstallArgs {
                root: PathBuf::from("C:\\Program Files\\WitCode"),
                product_code: "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}".into(),
                machine: true,
                log: PathBuf::from("C:\\Users\\A B\\AppData\\Local\\Temp\\uninstall.log"),
                silent: true,
            })
        );
    }

    #[test]
    fn temp_uninstaller_validates_arguments() {
        assert!(parse_uninstall_args(&v(&[
            "--from-temp",
            "--root",
            "C:\\x",
            "--product-code",
            "{bad}",
            "--machine",
            "0",
            "--log",
            "l"
        ]))
        .is_err());
        assert!(parse_uninstall_args(&v(&[
            "--from-temp",
            "--root",
            "C:\\x",
            "--product-code",
            "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}",
            "--machine",
            "yes",
            "--log",
            "l"
        ]))
        .is_err());
        assert!(parse_uninstall_args(&v(&[
            "--from-temp",
            "--root",
            "C:\\x",
            "--product-code",
            "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}",
            "--machine",
            "0"
        ]))
        .is_err());
    }

    #[test]
    fn worker_result_file_format_parsing() {
        assert_eq!(WorkerResult::parse_file_text("OK"), Some(WorkerResult::Ok));
        assert_eq!(
            WorkerResult::parse_file_text("  OK\r\n"),
            Some(WorkerResult::Ok)
        );
        assert_eq!(
            WorkerResult::parse_file_text("\u{feff}OK"),
            Some(WorkerResult::Ok)
        );
        assert_eq!(
            WorkerResult::parse_file_text("ERR:已取消管理员授权\n"),
            Some(WorkerResult::Err("已取消管理员授权".into()))
        );
        assert_eq!(
            WorkerResult::parse_file_text("\u{feff}  ERR:失败原因  \r\n"),
            Some(WorkerResult::Err("失败原因".into()))
        );
        assert_eq!(WorkerResult::parse_file_text("ERR:"), None);
        assert_eq!(WorkerResult::parse_file_text("ok"), None);
        assert_eq!(WorkerResult::parse_file_text("something else"), None);
        assert_eq!(WorkerResult::parse_file_text(""), None);
    }

    #[test]
    fn worker_result_serialization_and_file_round_trip() {
        assert_eq!(WorkerResult::Ok.to_file_text(), "OK");
        assert_eq!(
            WorkerResult::Err("第一行\n第二行".into()).to_file_text(),
            "ERR:第一行 第二行"
        );

        let dir = std::env::temp_dir().join(format!(
            "witcode-installer-test-{}-result",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("nested").join("result.txt");
        write_result_file(&file, &WorkerResult::Err("测试错误".into())).unwrap();
        assert_eq!(
            read_result_file(&file).unwrap(),
            WorkerResult::Err("测试错误".into())
        );
        write_result_file(&file, &WorkerResult::Ok).unwrap();
        assert_eq!(read_result_file(&file).unwrap(), WorkerResult::Ok);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
