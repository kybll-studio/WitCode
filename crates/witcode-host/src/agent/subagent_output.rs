//! Subagent output artifacts (`output.txt` + `metadata.json`) under
//! `{cli}/agents/{parent_session_id}/{agent_id}/`.
//!
//! - Path components are strictly validated (single path component, bounded
//!   length, no separators/NUL/colon, host-generated `agent_<hex>` ids only)
//!   and existing directories are refused if they are symlinks or reparse
//!   points, so a subagent output can never escape the data root.
//! - `output.txt` carries the raw subagent report text (never the scanned
//!   model-context copy) capped at [`SUBAGENT_OUTPUT_FILE_MAX_BYTES`] on a
//!   UTF-8 character boundary with a `\n[truncated]` marker.
//! - `metadata.json` is written atomically and contains only run metadata:
//!   never the prompt, tool arguments/outputs, environment or credentials.
//! - Artifacts are intentionally retained when a turn/session ends (parent
//!   transcripts and future resume flows reference the path); cleanup on
//!   session deletion or TTL expiry is deferred follow-up work.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use witcode_storage::atomic_file::{atomic_write_text, AtomicWriteOptions};
use witcode_storage::paths::WitcodePaths;

/// Maximum byte length of a subagent `output.txt` file (1 MiB).
pub const SUBAGENT_OUTPUT_FILE_MAX_BYTES: usize = 1_048_576;
/// Schema version written to `metadata.json`.
pub const SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION: u32 = 1;
/// `output.txt` content for a completed subagent with no report text.
pub const SUBAGENT_COMPLETED_EMPTY_OUTPUT: &str = "Subagent completed but returned no output.";
/// `output.txt` content for a cancelled subagent.
pub const SUBAGENT_CANCELLED_OUTPUT: &str = "Subagent was cancelled.";

const OUTPUT_FILE_NAME: &str = "output.txt";
const METADATA_FILE_NAME: &str = "metadata.json";
const OUTPUT_TRUNCATED_SUFFIX: &str = "\n[truncated]";

/// Metadata persisted beside `output.txt`. Deliberately excludes prompt text,
/// tool arguments/results, environment variables and credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentRunMetadata {
    pub schema_version: u32,
    pub agent_id: String,
    pub task_id: String,
    pub execution_id: String,
    pub child_session_id: String,
    pub parent_session_id: String,
    pub parent_tool_call_id: String,
    pub agent_type: String,
    pub description: String,
    pub status: String,
    pub output_file: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub total_duration_ms: u64,
    pub total_tokens: u64,
    pub total_tool_use_count: u32,
}

/// Computes (and validates) the output directory
/// `{cli}/agents/{parent_session_id}/{agent_id}` without creating it.
///
/// Returns `None` for unsafe path components or when any existing path level
/// is a symlink/reparse point or not a plain directory.
pub fn subagent_output_dir(
    paths: &WitcodePaths,
    parent_session_id: &str,
    agent_id: &str,
) -> Option<PathBuf> {
    if !is_safe_parent_component(parent_session_id) || !is_safe_agent_component(agent_id) {
        return None;
    }
    let root = paths.cli_agents_dir();
    validate_existing_plain_dir(&root)?;
    let parent_dir = root.join(parent_session_id);
    validate_existing_plain_dir(&parent_dir)?;
    let target_dir = parent_dir.join(agent_id);
    validate_existing_plain_dir(&target_dir)?;
    Some(target_dir)
}

/// Text written to `output.txt` for a terminal outcome.
///
/// - `completed`: raw report text, or the no-output sentinel.
/// - `cancelled`: fixed cancellation text.
/// - `failed`: partial report when one was recovered, otherwise the summary.
pub fn subagent_output_file_text(
    status: &str,
    report: Option<&str>,
    partial: bool,
    summary: &str,
) -> String {
    match status {
        "completed" => report
            .filter(|report| !report.trim().is_empty())
            .unwrap_or(SUBAGENT_COMPLETED_EMPTY_OUTPUT)
            .to_string(),
        "cancelled" => SUBAGENT_CANCELLED_OUTPUT.to_string(),
        _ => {
            if partial {
                if let Some(report) = report.filter(|report| !report.trim().is_empty()) {
                    return report.to_string();
                }
            }
            summary.to_string()
        }
    }
}

/// Writes `output.txt` and `metadata.json` for one terminal subagent run.
///
/// Refuses unsafe paths/symlinks and propagates IO errors; callers treat
/// failures as warnings that never block settlement.
pub fn write_subagent_output_artifacts(
    paths: &WitcodePaths,
    parent_session_id: &str,
    agent_id: &str,
    metadata: &SubagentRunMetadata,
    output_text: &str,
) -> std::io::Result<PathBuf> {
    let dir = subagent_output_dir(paths, parent_session_id, agent_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsafe subagent output path",
        )
    })?;
    ensure_plain_output_dir(&paths.cli_agents_dir(), &dir)?;
    let output_file = dir.join(OUTPUT_FILE_NAME);
    let metadata_file = dir.join(METADATA_FILE_NAME);
    reject_symlink_target(&output_file)?;
    reject_symlink_target(&metadata_file)?;

    let truncated = truncate_output_bytes(output_text, SUBAGENT_OUTPUT_FILE_MAX_BYTES);
    write_private_file(&output_file, truncated.as_bytes())?;
    let metadata_json = serde_json::to_string_pretty(metadata).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("failed to serialize subagent metadata: {error}"),
        )
    })?;
    atomic_write_text(
        &metadata_file,
        &metadata_json,
        &AtomicWriteOptions {
            use_file_lock: false,
            ..AtomicWriteOptions::default()
        },
    )
    .map_err(|error| std::io::Error::other(error.to_string()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&output_file, fs::Permissions::from_mode(0o600));
        let _ = fs::set_permissions(&metadata_file, fs::Permissions::from_mode(0o600));
    }
    Ok(output_file)
}

fn truncate_output_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = OUTPUT_TRUNCATED_SUFFIX;
    let content_limit = max_bytes.saturating_sub(marker.len());
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > content_limit {
            break;
        }
        end = next;
    }
    let mut truncated = String::with_capacity(end + marker.len());
    truncated.push_str(&text[..end]);
    truncated.push_str(marker);
    truncated
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.flush()
}

fn reject_symlink_target(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse_point_or_symlink(&metadata) || !metadata.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "subagent output target is not a plain file",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn ensure_plain_output_dir(root: &Path, target: &Path) -> std::io::Result<()> {
    let parent_dir = target
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    if let Some(root_parent) = root.parent() {
        fs::create_dir_all(root_parent)?;
    }
    ensure_plain_dir(root)?;
    ensure_plain_dir(parent_dir)?;
    ensure_plain_dir(target)?;
    Ok(())
}

fn ensure_plain_dir(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse_point_or_symlink(&metadata) || !metadata.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "subagent output path is not a plain directory",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(create_error) if create_error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(create_error) => return Err(create_error),
            }
            let metadata = fs::symlink_metadata(path)?;
            if is_reparse_point_or_symlink(&metadata) || !metadata.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "subagent output path is not a plain directory",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn validate_existing_plain_dir(path: &Path) -> Option<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse_point_or_symlink(&metadata) || !metadata.file_type().is_dir() {
                None
            } else {
                Some(())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(()),
        Err(_) => None,
    }
}

fn is_reparse_point_or_symlink(metadata: &fs::Metadata) -> bool {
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

/// Conservative single-component check for `parent_session_id`: bounded,
/// no separators/NUL/colon/control characters, not `.`/`..`, no trailing
/// dot/space and no Windows reserved device names.
fn is_safe_parent_component(value: &str) -> bool {
    if value.is_empty() || value.len() > 255 || value == "." || value == ".." {
        return false;
    }
    if value.ends_with('.') || value.ends_with(' ') {
        return false;
    }
    if value.contains('/') || value.contains('\\') || value.contains('\0') || value.contains(':') {
        return false;
    }
    if value.chars().any(char::is_control) {
        return false;
    }
    if !value.chars().all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '@' | '+')
    }) {
        return false;
    }
    let stem = value.split('.').next().unwrap_or(value);
    !is_windows_reserved_stem(stem)
}

/// `agent_id` is host-generated (`agent_<hex>`): only ASCII alphanumerics,
/// `_` and `-` are accepted.
fn is_safe_agent_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
}

fn is_windows_reserved_stem(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}
