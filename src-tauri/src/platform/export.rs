//! Log export: collects recent text logs from the WitCode data directory, redacts credential-like
//! content and writes a stored (uncompressed) ZIP archive under `~/.witcode/export-log/`.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tauri::AppHandle;

use crate::platform::files::civil_from_days;
use crate::platform::system;

pub const LOG_EXPORT_LOOKBACK_DAYS: u64 = 3;
const MAX_LOG_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ARCHIVE_FILES: usize = 2000;

const EXCLUDED_DIR_NAMES: &[&str] = &[
    "sessions",
    "session-bindings",
    "checkpoints",
    "agent-config",
    "certs",
    "repo-snapshots",
    "repo-wiki",
    "debug",
    "telemetry-spool",
    "export-log",
    "export-log-stage",
    "tmp",
];
const EXCLUDED_FILE_NAMES: &[&str] = &[
    "credentials.json",
    ".credentials.json",
    "setting.json",
    "desktop-bridge-state.json",
    "telemetry-state.json",
];

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Redacts credential-looking log lines and inline secrets before archiving.
pub fn redact_sensitive_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_private_key = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.contains("-----BEGIN") && trimmed.contains("PRIVATE KEY") {
            in_private_key = true;
            output.push_str("[redacted private key]\n");
            continue;
        }
        if in_private_key {
            if trimmed.contains("-----END") && trimmed.contains("PRIVATE KEY") {
                in_private_key = false;
            }
            continue;
        }
        if is_sensitive_line(trimmed) {
            output.push_str("[redacted sensitive log line]\n");
            continue;
        }
        output.push_str(&redact_inline_secrets(line));
    }
    output
}

fn is_sensitive_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "authorization:",
        "authorization=",
        "bearer ",
        "set-cookie:",
        "cookie:",
        "\"api_key\"",
        "\"apikey\"",
        "\"api-key\"",
        "\"access_token\"",
        "\"refresh_token\"",
        "\"id_token\"",
        "\"client_secret\"",
        "\"password\"",
        "\"secret\"",
        "x-api-key",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn looks_like_secret_token(token: &str) -> bool {
    let trimmed = token.trim_matches(|ch: char| {
        matches!(
            ch,
            '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | ':' | '='
        )
    });
    if trimmed.len() < 16 {
        return false;
    }
    if trimmed.starts_with("sk-")
        || trimmed.starts_with("ghp_")
        || trimmed.starts_with("gho_")
        || trimmed.starts_with("github_pat_")
        || trimmed.starts_with("xoxb-")
        || trimmed.starts_with("xoxp-")
        || trimmed.starts_with("AIza")
    {
        return true;
    }
    // Long opaque mixed-case/digit tokens (e.g. JWT segments or bearer secrets).
    let allowed = trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    allowed
        && trimmed.len() >= 32
        && trimmed.chars().any(|ch| ch.is_ascii_digit())
        && trimmed.chars().any(|ch| ch.is_ascii_alphabetic())
}

fn redact_inline_secrets(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut token = String::new();
    let flush = |token: &mut String, result: &mut String| {
        if token.is_empty() {
            return;
        }
        if looks_like_secret_token(token) {
            result.push_str("[REDACTED]");
        } else {
            result.push_str(token);
        }
        token.clear();
    };
    for ch in line.chars() {
        if ch.is_whitespace() {
            flush(&mut token, &mut result);
            result.push(ch);
        } else {
            token.push(ch);
        }
    }
    flush(&mut token, &mut result);
    result
}

pub fn format_timestamp_utc(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

fn dos_time_date(time: SystemTime) -> (u16, u16) {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let year = year.clamp(1980, 2107) as u16;
    let hour = (seconds_of_day / 3600) as u16;
    let minute = ((seconds_of_day % 3600) / 60) as u16;
    let second = ((seconds_of_day % 60) / 2) as u16;
    let dos_time = (hour << 11) | (minute << 5) | second;
    let dos_date = ((year - 1980) << 9) | ((month as u16) << 5) | (day as u16);
    (dos_time, dos_date)
}

fn collect_files(
    root: &Path,
    current: &Path,
    depth: usize,
    now: SystemTime,
    entries: &mut Vec<(String, Vec<u8>)>,
    total_bytes: &mut u64,
) {
    if depth > 8 || entries.len() >= MAX_ARCHIVE_FILES || *total_bytes >= MAX_TOTAL_ARCHIVE_BYTES {
        return;
    }
    let Ok(read_dir) = fs::read_dir(current) else {
        return;
    };
    let lookback = Duration::from_secs(LOG_EXPORT_LOOKBACK_DAYS * 24 * 60 * 60);
    let mut paths: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if entries.len() >= MAX_ARCHIVE_FILES || *total_bytes >= MAX_TOTAL_ARCHIVE_BYTES {
            return;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Some(file_name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if EXCLUDED_DIR_NAMES.contains(&file_name.as_str()) {
                continue;
            }
            collect_files(root, &path, depth + 1, now, entries, total_bytes);
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let lower_name = file_name.to_ascii_lowercase();
        if EXCLUDED_FILE_NAMES.contains(&file_name.as_str())
            || EXCLUDED_FILE_NAMES.contains(&lower_name.as_str())
            || lower_name.ends_with(".key")
            || lower_name.ends_with(".pem")
            || lower_name.starts_with(".env")
            || lower_name.ends_with(".corrupt")
        {
            continue;
        }
        if metadata.len() > MAX_LOG_FILE_BYTES {
            continue;
        }
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        if now
            .duration_since(modified)
            .map(|age| age > lookback)
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
            // Skip binary logs; the archive only carries UTF-8 text.
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let redacted = redact_sensitive_text(text);
        let archive_name = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let archive_name = archive_name.trim_start_matches('/').to_owned();
        if archive_name.is_empty() {
            continue;
        }
        *total_bytes = total_bytes.saturating_add(redacted.len() as u64);
        entries.push((archive_name, redacted.into_bytes()));
    }
}

fn write_archive_zip(
    path: &Path,
    entries: &[(String, Vec<u8>)],
    now: SystemTime,
) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    let (dos_time, dos_date) = dos_time_date(now);
    let mut central = Vec::new();
    let mut offset: u32 = 0;
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = u32::try_from(data.len()).map_err(std::io::Error::other)?;
        let name_len = u16::try_from(name_bytes.len()).map_err(std::io::Error::other)?;
        let mut local = Vec::with_capacity(30 + name_bytes.len() + data.len());
        local.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        local.extend_from_slice(&20_u16.to_le_bytes());
        local.extend_from_slice(&0x0800_u16.to_le_bytes()); // UTF-8 names
        local.extend_from_slice(&0_u16.to_le_bytes()); // stored
        local.extend_from_slice(&dos_time.to_le_bytes());
        local.extend_from_slice(&dos_date.to_le_bytes());
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&name_len.to_le_bytes());
        local.extend_from_slice(&0_u16.to_le_bytes());
        local.extend_from_slice(name_bytes);
        writer.write_all(&local)?;
        writer.write_all(data)?;

        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0x0800_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&dos_time.to_le_bytes());
        central.extend_from_slice(&dos_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes()); // extra
        central.extend_from_slice(&0_u16.to_le_bytes()); // comment
        central.extend_from_slice(&0_u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0_u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0_u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
        offset = offset
            .checked_add(
                u32::try_from(30 + name_bytes.len() + data.len()).map_err(std::io::Error::other)?,
            )
            .ok_or_else(|| std::io::Error::other("zip offset overflow"))?;
    }
    let central_offset = offset;
    let central_size = u32::try_from(central.len()).map_err(std::io::Error::other)?;
    writer.write_all(&central)?;
    let count = u16::try_from(entries.len()).map_err(std::io::Error::other)?;
    let mut eocd = Vec::with_capacity(22);
    eocd.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    eocd.extend_from_slice(&count.to_le_bytes());
    eocd.extend_from_slice(&count.to_le_bytes());
    eocd.extend_from_slice(&central_size.to_le_bytes());
    eocd.extend_from_slice(&central_offset.to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    writer.write_all(&eocd)?;
    writer.flush()
}

/// Pure log export implementation with injectable data/config directories and clock.
pub fn export_logs_in(
    data_root: &Path,
    config_dir: &Path,
    now: SystemTime,
    app_version: &str,
) -> Result<PathBuf, String> {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let about = format!(
        "WitCode Desktop {app_version}\nplatform: {}\narch: {}\nexportedAt: {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        format_timestamp_utc(now)
    );
    entries.push(("about.txt".to_owned(), about.into_bytes()));
    let mut total_bytes = 0_u64;
    collect_files(
        config_dir,
        config_dir,
        0,
        now,
        &mut entries,
        &mut total_bytes,
    );
    let cli_log_dir = data_root.join("cli").join("log");
    if cli_log_dir.is_dir() {
        collect_files(
            &cli_log_dir,
            &cli_log_dir,
            0,
            now,
            &mut entries,
            &mut total_bytes,
        );
    }

    let timestamp = format_timestamp_utc(now);
    let export_root = data_root.join("export-log");
    let short_id = uuid::Uuid::new_v4().simple().to_string();
    let output_dir = export_root.join(format!("witcode-logs-{timestamp}-{}", &short_id[..8]));
    fs::create_dir_all(&output_dir)
        .map_err(|error| format!("failed to create export directory: {error}"))?;
    let zip_path = output_dir.join(format!("witcode-logs-{timestamp}.zip"));
    write_archive_zip(&zip_path, &entries, now)
        .map_err(|error| format!("failed to write log archive: {error}"))?;
    Ok(zip_path)
}

/// Best-effort "show in file manager" for the exported archive.
fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.to_string_lossy()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = path.parent().unwrap_or(path);
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

pub fn export_logs(app: &AppHandle) -> Result<Value, String> {
    let Some(config_dir) = system::resolve_config_dir(app) else {
        return Ok(
            json!({ "success": false, "error": "failed to resolve WitCode data directory" }),
        );
    };
    let Some(data_root) = config_dir.parent() else {
        return Ok(
            json!({ "success": false, "error": "failed to resolve WitCode data directory" }),
        );
    };
    let version = app.package_info().version.to_string();
    match export_logs_in(data_root, &config_dir, SystemTime::now(), &version) {
        Ok(path) => {
            reveal_in_file_manager(&path);
            Ok(json!({
                "success": true,
                "path": path.to_string_lossy(),
            }))
        }
        Err(error) => Ok(json!({ "success": false, "error": error })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witcode-platform-export-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_stored_zip(path: &Path) -> Vec<(String, Vec<u8>)> {
        let bytes = fs::read(path).unwrap();
        assert!(bytes.len() >= 22);
        let eocd_sig = u32::from_le_bytes(
            bytes[bytes.len() - 22..bytes.len() - 18]
                .try_into()
                .unwrap(),
        );
        assert_eq!(eocd_sig, 0x0605_4b50);
        let mut entries = Vec::new();
        let mut position = 0;
        while position + 30 <= bytes.len() {
            let sig = u32::from_le_bytes(bytes[position..position + 4].try_into().unwrap());
            if sig != 0x0403_4b50 {
                break;
            }
            let method = u16::from_le_bytes(bytes[position + 8..position + 10].try_into().unwrap());
            assert_eq!(method, 0, "stored zip entries only");
            let crc = u32::from_le_bytes(bytes[position + 14..position + 18].try_into().unwrap());
            let size = u32::from_le_bytes(bytes[position + 18..position + 22].try_into().unwrap())
                as usize;
            let name_len =
                u16::from_le_bytes(bytes[position + 26..position + 28].try_into().unwrap())
                    as usize;
            let extra_len =
                u16::from_le_bytes(bytes[position + 28..position + 30].try_into().unwrap())
                    as usize;
            let name_start = position + 30;
            let name =
                String::from_utf8(bytes[name_start..name_start + name_len].to_vec()).unwrap();
            let data_start = name_start + name_len + extra_len;
            let data = bytes[data_start..data_start + size].to_vec();
            assert_eq!(crc32(&data), crc);
            entries.push((name, data));
            position = data_start + size;
        }
        entries
    }

    #[test]
    fn crc32_matches_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"abc"), 0x3524_41C2);
    }

    #[test]
    fn timestamps_are_formatted_in_utc() {
        let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(format_timestamp_utc(time), "20231114-221320");
        let (dos_time, dos_date) = dos_time_date(time);
        assert_eq!(dos_date, ((2023 - 1980) << 9) | (11 << 5) | 14);
        assert_eq!(dos_time, (22 << 11) | (13 << 5) | 10);
    }

    #[test]
    fn sensitive_lines_and_inline_tokens_are_redacted() {
        let input = concat!(
            "normal line keep me\n",
            "Authorization: Bearer abcdefghijklmnop\n",
            "{\"api_key\":\"secret\"}\n",
            "token sk-1234567890abcdef and text\n",
            "-----BEGIN PRIVATE KEY-----\n",
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n",
            "-----END PRIVATE KEY-----\n",
            "after key\n"
        );
        let redacted = redact_sensitive_text(input);
        assert!(redacted.contains("normal line keep me"));
        assert!(redacted.contains("[redacted sensitive log line]"));
        assert!(redacted.contains("token [REDACTED] and text"));
        assert!(!redacted.contains("abcdefghijklmnop"));
        assert!(!redacted.contains("sk-1234567890abcdef"));
        assert!(!redacted.contains("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"));
        assert_eq!(redacted.matches("[redacted private key]").count(), 1);
        assert!(redacted.contains("after key"));
    }

    #[test]
    fn export_collects_recent_text_logs_redacts_and_excludes_state_and_secrets() {
        let root = temp_dir("root");
        let data_root = root.join(".witcode");
        let config_dir = data_root.join("v2");
        fs::create_dir_all(config_dir.join("logs")).unwrap();
        fs::create_dir_all(config_dir.join("sessions")).unwrap();
        fs::create_dir_all(data_root.join("cli").join("log")).unwrap();

        fs::write(
            config_dir.join("logs").join("main.log"),
            "started\nAuthorization: Bearer supersecrettokenvalue123\n",
        )
        .unwrap();
        fs::write(config_dir.join("sessions").join("s1.json"), "session data").unwrap();
        fs::write(config_dir.join("credentials.json"), "{\"key\":\"secret\"}").unwrap();
        fs::write(config_dir.join("setting.json"), "{\"apiKey\":\"secret\"}").unwrap();
        fs::write(config_dir.join("logs").join("binary.log"), [0u8, 1, 2, 3]).unwrap();
        fs::write(
            data_root.join("cli").join("log").join("cli.log"),
            "cli output",
        )
        .unwrap();

        let now = SystemTime::now();
        let zip_path = export_logs_in(&data_root, &config_dir, now, "4.2.0").unwrap();
        assert!(zip_path.exists());
        assert!(zip_path.to_string_lossy().contains("export-log"));
        let entries = read_stored_zip(&zip_path);
        let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
        assert!(names.contains(&"about.txt"));
        assert!(names.contains(&"logs/main.log"));
        assert!(names.contains(&"cli.log"));
        assert!(!names.iter().any(|name| name.contains("credentials.json")));
        assert!(!names.iter().any(|name| name.contains("setting.json")));
        assert!(!names.iter().any(|name| name.contains("sessions/")));
        assert!(!names.iter().any(|name| name.contains("binary.log")));
        let main_log = entries
            .iter()
            .find(|(name, _)| name == "logs/main.log")
            .unwrap();
        let text = String::from_utf8(main_log.1.clone()).unwrap();
        assert!(text.contains("started"));
        assert!(text.contains("[redacted sensitive log line]"));
        assert!(!text.contains("supersecrettokenvalue123"));
        let about = entries
            .iter()
            .find(|(name, _)| name == "about.txt")
            .unwrap();
        assert!(String::from_utf8_lossy(&about.1).contains("4.2.0"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn export_skips_logs_older_than_lookback_window() {
        let root = temp_dir("lookback");
        let data_root = root.join(".witcode");
        let config_dir = data_root.join("v2");
        fs::create_dir_all(config_dir.join("logs")).unwrap();
        fs::write(config_dir.join("logs").join("main.log"), "recent").unwrap();

        let far_future =
            SystemTime::now() + Duration::from_secs((LOG_EXPORT_LOOKBACK_DAYS + 1) * 24 * 3600);
        let zip_path = export_logs_in(&data_root, &config_dir, far_future, "4.2.0").unwrap();
        let entries = read_stored_zip(&zip_path);
        assert!(!entries.iter().any(|(name, _)| name == "logs/main.log"));
        assert!(entries.iter().any(|(name, _)| name == "about.txt"));
        let _ = fs::remove_dir_all(&root);
    }
}
