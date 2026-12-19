//! msiexec argument construction, Windows quoting and exit-code mapping.
//!
//! msiexec has its own command-line conventions: path options (`/i`, `/l*v`)
//! take a quoted path, and property values are written as `NAME="value"` with
//! only the value quoted. Passing a whole `NAME=value` token with spaces as a
//! single quoted argv element (what `std::process::Command::args` produces)
//! makes msiexec reject the property and wait on a hidden `/qn` dialog.
//!
//! Verified argument shapes:
//! - per-user: `/i "<msi>" /qn /norestart /l*v "<log>" ALLUSERS="2"
//!   MSIINSTALLPERUSER="1" VELOPACK_INSTALLDIR="<dir>" REBOOT="ReallySuppress"`
//! - all-users: `/i "<msi>" /qn /norestart /l*v "<log>" ALLUSERS="1"
//!   VELOPACK_INSTALLDIR="<dir>" REBOOT="ReallySuppress"`
//! - uninstall: `/x {ProductCode} /qn /norestart /l*v "<log>"`

use crate::Scope;
use std::path::Path;

/// Program name used in rendered command lines.
pub const MSIEXEC_NAME: &str = "msiexec.exe";

/// Result of decoding an msiexec exit code.
pub const MSI_SUCCESS: u32 = 0;
/// Success, reboot required.
pub const MSI_SUCCESS_REBOOT: u32 = 3010;
/// Product is not installed.
pub const MSI_UNKNOWN_PRODUCT: u32 = 1605;

/// Quotes an argument unconditionally according to the Windows command-line
/// rules (used for msiexec paths where quoting is part of the MSI convention
/// even when the path itself has no spaces or special characters).
pub fn quote_always(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Quotes an msiexec path option such as the package or log path. Quotes are
/// always present, so spaces, `&`, parentheses and commas stay part of the
/// single path argument.
pub fn quote_msi_path(path: &str) -> String {
    quote_always(path)
}

/// Escapes double quotes inside an MSI property value. Windows Installer's
/// command-line parser uses a backslash to escape a literal quote.
/// Target paths are already rejected when they contain `"`.
pub fn escape_msi_property_value(value: &str) -> String {
    value.replace('"', "\\\"")
}

/// Formats one msiexec property as `NAME="value"` (only the value is quoted).
pub fn msi_property(name: &str, value: &str) -> String {
    format!("{name}=\"{}\"", escape_msi_property_value(value))
}

/// Builds the msiexec argument string for installing the embedded MSI.
///
/// The returned string is meant to be passed to msiexec as raw command-line
/// arguments (not through `Command::args`, which would quote whole tokens).
pub fn install_args_line(msi: &str, scope: Scope, install_dir: &str, log: &str) -> String {
    let mut parts = vec![
        "/i".to_string(),
        quote_msi_path(msi),
        "/qn".to_string(),
        "/norestart".to_string(),
        "/l*v".to_string(),
        quote_msi_path(log),
    ];
    match scope {
        Scope::Current => {
            parts.push(msi_property("ALLUSERS", "2"));
            parts.push(msi_property("MSIINSTALLPERUSER", "1"));
        }
        Scope::All => {
            parts.push(msi_property("ALLUSERS", "1"));
        }
    }
    parts.push(msi_property("VELOPACK_INSTALLDIR", install_dir));
    parts.push(msi_property("REBOOT", "ReallySuppress"));
    parts.join(" ")
}

/// Builds the complete msiexec command line for installing the embedded MSI.
pub fn install_command_line(
    program: &str,
    msi: &str,
    scope: Scope,
    install_dir: &str,
    log: &str,
) -> String {
    format!(
        "{} {}",
        quote_windows_arg(program),
        install_args_line(msi, scope, install_dir, log)
    )
}

/// Builds the msiexec argument string for uninstalling a product by
/// ProductCode. This is raw command-line text (see `install_args_line`).
pub fn uninstall_args_line(product_code: &str, log: &str) -> String {
    [
        "/x".to_string(),
        quote_windows_arg(product_code),
        "/qn".to_string(),
        "/norestart".to_string(),
        "/l*v".to_string(),
        quote_msi_path(log),
    ]
    .join(" ")
}

/// Builds the complete msiexec command line for uninstalling a product.
pub fn uninstall_command_line(program: &str, product_code: &str, log: &str) -> String {
    format!(
        "{} {}",
        quote_windows_arg(program),
        uninstall_args_line(product_code, log)
    )
}

/// True when the exit code means the install finished successfully.
pub fn is_install_success(code: u32) -> bool {
    code == MSI_SUCCESS || code == MSI_SUCCESS_REBOOT
}

/// True when the exit code means the uninstall finished successfully.
/// 1605 ("unknown product") is treated as success because the goal state
/// (product absent) is already reached; this also makes retries idempotent.
pub fn is_uninstall_success(code: u32) -> bool {
    code == MSI_SUCCESS || code == MSI_SUCCESS_REBOOT || code == MSI_UNKNOWN_PRODUCT
}

/// Quotes one argument according to the MSVC / CommandLineToArgvW rules.
///
/// Arguments without whitespace or quotes are returned unchanged. Otherwise
/// the argument is wrapped in double quotes, backslashes before a quote are
/// doubled and trailing backslashes are doubled so the closing quote is not
/// escaped.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'))
    {
        return arg.to_string();
    }
    quote_always(arg)
}

/// Renders a program and its arguments as a Windows command line string.
pub fn render_command_line(program: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_windows_arg(program));
    for arg in args {
        parts.push(quote_windows_arg(arg));
    }
    parts.join(" ")
}

/// Renders only the argument portion (for ShellExecuteExW `lpParameters`).
pub fn render_parameters(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Maps an unsuccessful msiexec install exit code to a Chinese reason.
/// The returned text always contains the MSI log path.
pub fn describe_install_failure(code: u32, log_path: &Path) -> String {
    let reason = match code {
        1601 => "Windows 安装服务不可用（错误代码 1601）。请确认 Windows Installer 服务已启动。",
        1602 => "用户取消了安装（错误代码 1602）。",
        1603 => "安装失败（错误代码 1603）。可能是权限不足、文件被占用或磁盘空间不足。",
        1605 => "系统中未安装该产品（错误代码 1605）。",
        1618 => "另一个安装正在进行，请稍候重试（错误代码 1618）。",
        1619 => "无法打开安装包（错误代码 1619）。",
        1620 => "无法打开安装包（错误代码 1620）。",
        1625 => "安装被系统策略阻止（错误代码 1625）。",
        1638 => "系统中已存在其他版本，无法继续安装（错误代码 1638）。",
        _ => {
            return format!(
                "安装失败（msiexec 退出代码 {code}）。\n日志：{}",
                log_path.display()
            )
        }
    };
    format!("{reason}\n日志：{}", log_path.display())
}

/// Maps an unsuccessful msiexec uninstall exit code to a Chinese reason.
/// The returned text always contains the MSI log path.
pub fn describe_uninstall_failure(code: u32, log_path: &Path) -> String {
    let reason = match code {
        1601 => "Windows 安装服务不可用（错误代码 1601）。",
        1602 => "用户取消了卸载（错误代码 1602）。",
        1603 => "卸载失败（错误代码 1603）。可能是文件被占用或权限不足。",
        1618 => "另一个安装正在进行，请稍候重试（错误代码 1618）。",
        1619 => "无法打开安装信息（错误代码 1619）。",
        1620 => "无法打开安装信息（错误代码 1620）。",
        1625 => "卸载被系统策略阻止（错误代码 1625）。",
        _ => {
            return format!(
                "卸载失败（msiexec 退出代码 {code}）。\n日志：{}",
                log_path.display()
            )
        }
    };
    format!("{reason}\n日志：{}", log_path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_user_install_command_line() {
        assert_eq!(
            install_command_line(
                MSIEXEC_NAME,
                r"C:\Users\a\AppData\Local\Temp\WitCode.msi",
                Scope::Current,
                r"C:\Users\a\AppData\Local\WitCode",
                r"C:\Users\a\AppData\Local\Temp\setup.log",
            ),
            r#"msiexec.exe /i "C:\Users\a\AppData\Local\Temp\WitCode.msi" /qn /norestart /l*v "C:\Users\a\AppData\Local\Temp\setup.log" ALLUSERS="2" MSIINSTALLPERUSER="1" VELOPACK_INSTALLDIR="C:\Users\a\AppData\Local\WitCode" REBOOT="ReallySuppress""#
        );
    }

    #[test]
    fn all_users_install_command_line() {
        let line = install_command_line(
            MSIEXEC_NAME,
            r"C:\Temp\WitCode.msi",
            Scope::All,
            r"C:\Program Files\WitCode",
            r"C:\Temp\setup.log",
        );
        assert_eq!(
            line,
            r#"msiexec.exe /i "C:\Temp\WitCode.msi" /qn /norestart /l*v "C:\Temp\setup.log" ALLUSERS="1" VELOPACK_INSTALLDIR="C:\Program Files\WitCode" REBOOT="ReallySuppress""#
        );
        assert!(!line.contains("MSIINSTALLPERUSER"));
        assert!(!line.contains("\"VELOPACK_INSTALLDIR="));
    }

    #[test]
    fn uninstall_command_line_shape() {
        assert_eq!(
            uninstall_command_line(
                MSIEXEC_NAME,
                "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}",
                r"C:\Temp\uninstall.log",
            ),
            r#"msiexec.exe /x {176DA09D-79F0-4241-BD7A-DDEEC69E59E9} /qn /norestart /l*v "C:\Temp\uninstall.log""#
        );
        assert_eq!(
            uninstall_command_line(
                MSIEXEC_NAME,
                "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}",
                r"C:\Users\A B\Temp\uninstall.log",
            ),
            r#"msiexec.exe /x {176DA09D-79F0-4241-BD7A-DDEEC69E59E9} /qn /norestart /l*v "C:\Users\A B\Temp\uninstall.log""#
        );
    }

    #[test]
    fn quoting_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg("/qn"), "/qn");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(
            quote_windows_arg(r"VELOPACK_INSTALLDIR=C:\Program Files\WitCode"),
            "\"VELOPACK_INSTALLDIR=C:\\Program Files\\WitCode\""
        );
        assert_eq!(
            quote_windows_arg(r"C:\dir with space\"),
            "\"C:\\dir with space\\\\\""
        );
        assert_eq!(quote_windows_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_windows_arg("a\\\"b"), "\"a\\\\\\\"b\"");
        assert_eq!(quote_windows_arg("tab\there"), "\"tab\there\"");

        assert_eq!(
            quote_msi_path(r"C:\Temp\WitCode.msi"),
            r#""C:\Temp\WitCode.msi""#
        );
        assert_eq!(
            quote_msi_path(r"C:\Temp\dir with space & (x), 中文"),
            r#""C:\Temp\dir with space & (x), 中文""#
        );
        assert_eq!(quote_msi_path(r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(quote_msi_path(r#"C:\a"b"#), r#""C:\a\"b""#);
    }

    #[test]
    fn properties_quote_only_values_and_survive_special_characters() {
        assert_eq!(msi_property("ALLUSERS", "2"), r#"ALLUSERS="2""#);
        assert_eq!(
            msi_property("VELOPACK_INSTALLDIR", r"D:\A & B (x86), 中文 目录"),
            r#"VELOPACK_INSTALLDIR="D:\A & B (x86), 中文 目录""#
        );
        assert_eq!(msi_property("P", "a\"b"), r#"P="a\"b""#);

        let dir = r"D:\dev\WitCode\tmp\安装 目录 & (x86), 中文 测试\WitCode";
        let msi = r"C:\Temp\WitCode Setup & (x86), 中文.msi";
        let log = r"C:\Temp\WitCode-Setup & (x86), 中文.log";
        let line = install_command_line(MSIEXEC_NAME, msi, Scope::Current, dir, log);
        assert!(line.contains(&format!(r#"/i "{msi}""#)));
        assert!(line.contains(&format!(r#"/l*v "{log}""#)));
        assert!(line.contains(&format!(r#"VELOPACK_INSTALLDIR="{dir}""#)));
        assert!(line.contains(r#"ALLUSERS="2""#));
        assert!(line.contains(r#"MSIINSTALLPERUSER="1""#));
        assert!(line.contains(r#"REBOOT="ReallySuppress""#));
        assert!(!line.contains("\"VELOPACK_INSTALLDIR="));

        let long_dir = format!(
            r"D:\dev\WitCode\tmp\长路径 & (x), 中文\{}\目标 {}",
            "很长目录名".repeat(20),
            "中文 目录 ".repeat(15)
        );
        assert!(long_dir.chars().count() > 200);
        let long_line = install_command_line(MSIEXEC_NAME, msi, Scope::All, &long_dir, log);
        assert!(long_line.contains(&format!(r#"VELOPACK_INSTALLDIR="{long_dir}""#)));
    }

    #[test]
    fn render_parameters_for_elevated_worker_is_untouched() {
        let args = vec![
            "--elevated-install".to_string(),
            "--scope".into(),
            "all".into(),
            "--dir".into(),
            r"D:\A B 中文".into(),
        ];
        assert_eq!(
            render_parameters(&args),
            r#"--elevated-install --scope all --dir "D:\A B 中文""#
        );
    }

    #[test]
    fn success_codes() {
        assert!(is_install_success(0));
        assert!(is_install_success(3010));
        assert!(!is_install_success(1603));
        assert!(is_uninstall_success(0));
        assert!(is_uninstall_success(3010));
        assert!(is_uninstall_success(1605));
        assert!(!is_uninstall_success(1603));
    }

    #[test]
    fn exit_code_mapping_mentions_reason_and_log() {
        let log = Path::new(r"C:\Temp\WitCode-Setup-1.0.0.log");
        assert!(describe_install_failure(1602, log).contains("用户取消"));
        assert!(describe_install_failure(1603, log).contains("安装失败"));
        assert!(describe_install_failure(1618, log).contains("另一个安装"));
        assert!(describe_install_failure(1605, log).contains("未安装"));
        for code in [1602, 1603, 1618, 1605, 9999] {
            let msg = describe_install_failure(code, log);
            assert!(msg.contains(r"C:\Temp\WitCode-Setup-1.0.0.log"));
        }
        let msg = describe_install_failure(9999, log);
        assert!(msg.contains("9999"));

        let ulog = Path::new(r"C:\Temp\uninstall.log");
        assert!(describe_uninstall_failure(1603, ulog).contains("卸载失败"));
        assert!(describe_uninstall_failure(1618, ulog).contains("另一个安装"));
        assert!(describe_uninstall_failure(4321, ulog).contains("4321"));
        assert!(describe_uninstall_failure(1602, ulog).contains("C:\\Temp\\uninstall.log"));
    }
}
