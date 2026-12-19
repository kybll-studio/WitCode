//! Path, directory-listing and hashing helpers mirroring the WitCode Host behavior.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};
use witcode_storage::paths::{is_absolute_user_path, resolve_lexical_path};

use crate::error::{plain, ProjectResult};

/// `FileEntry` returned by `project.readDirectory` (upstream `@witcode/shared`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    pub is_symbolic_link: bool,
}

/// Node `path.normalize`-style normalization for an absolute path string.
pub fn normalize_absolute_path(path: &str) -> ProjectResult<String> {
    if !is_absolute_user_path(path) {
        return Err(plain("project.absolute-path-required"));
    }
    let normalized = resolve_lexical_path(Path::new(path));
    Ok(path_to_string(&normalized))
}

/// Normalizes any path lexically (absolute or relative), used for stored values.
pub fn normalize_path(path: &Path) -> PathBuf {
    resolve_lexical_path(path)
}

pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Reads the home directory for a default `readDirectory` call (injected via options).
pub fn home_dir_or_temp() -> PathBuf {
    witcode_storage::paths::system_home_dir().unwrap_or_else(|_| std::env::temp_dir())
}

/// `readDirectory(path, includeHidden)` matching upstream file service semantics.
pub fn read_directory(path: &Path, include_hidden: bool) -> ProjectResult<Vec<FileEntry>> {
    let read_dir = fs::read_dir(path).map_err(|error| io_error(&error, "scandir", path))?;
    let mut entries = Vec::new();
    for entry_result in read_dir {
        let entry = entry_result.map_err(|error| io_error(&error, "scandir", path))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let entry_path = path.join(&name);
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_symlink = file_type.is_symlink();
        let is_directory =
            resolve_readdir_entry_is_directory(&entry_path, file_type.is_dir(), is_symlink);
        entries.push(FileEntry {
            name,
            path: path_to_string(&entry_path),
            entry_type: if is_directory { "directory" } else { "file" }.to_owned(),
            is_symbolic_link: is_symlink,
        });
    }
    entries.sort_by(|left, right| {
        let left_dir = left.entry_type == "directory";
        let right_dir = right.entry_type == "directory";
        if left_dir != right_dir {
            return if left_dir {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        locale_compare(&left.name, &right.name)
    });
    Ok(entries)
}

/// Symlinks are reported as directories only when their target exists and is a directory.
fn resolve_readdir_entry_is_directory(path: &Path, is_dir: bool, is_symlink: bool) -> bool {
    if is_symlink {
        return fs::metadata(path)
            .map(|meta| meta.is_dir())
            .unwrap_or(false);
    }
    is_dir
}

/// Case-insensitive comparison (mirrors JS `localeCompare` over ASCII names well enough),
/// falling back to the original comparison for ties.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

pub fn io_error(error: &io::Error, operation: &str, path: &Path) -> witcode_rpc::Error {
    let code = match error.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        _ => "EIO",
    };
    plain(format!(
        "{code}: {operation} '{}': {}",
        path_to_string(path),
        error
    ))
}

/// Returns true when `path` is absolute (Node-compatible).
pub fn is_absolute(value: &str) -> bool {
    is_absolute_user_path(value)
}

/// Returns the final path segment as a string (Node `path.basename`).
pub fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}

/// Lowers a workspace path for identity hashing; on Windows case-insensitive.
pub fn normalize_for_memory_key(workspace_path: &str) -> String {
    if cfg!(windows) {
        workspace_path.to_lowercase()
    } else {
        workspace_path.to_owned()
    }
}

/// Project memory folder `<slug>-<sha256(keySource)[..16]>`.
pub fn project_memory_folder(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    let identity = workspace_identity.map(str::trim).filter(|v| !v.is_empty());
    let key_source = match identity {
        Some(identity) => identity.to_owned(),
        None => normalize_for_memory_key(workspace_path),
    };
    let digest = Sha256::digest(key_source.as_bytes());
    let hex = hex_lower(&digest);
    let hash = &hex[..16];
    let slug = match identity {
        Some(_) => "project".to_owned(),
        None => {
            let lowered = basename(workspace_path).to_lowercase();
            let mut out = String::new();
            let mut last_dash = false;
            for ch in lowered.chars() {
                if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
                    out.push(ch);
                    last_dash = false;
                } else if !last_dash {
                    out.push('-');
                    last_dash = true;
                }
            }
            let trimmed = out.trim_matches('-');
            let slug: String = trimmed.chars().take(48).collect();
            if slug.is_empty() {
                "project".to_owned()
            } else {
                slug
            }
        }
    };
    format!("{slug}-{hash}")
}

/// Checkpoint directory name: sha256(workspacePath)[..12] (upstream gitCheckpointStore).
pub fn checkpoint_folder(workspace_path: &str) -> String {
    let digest = Sha256::digest(workspace_path.as_bytes());
    hex_lower(&digest)[..12].to_owned()
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
