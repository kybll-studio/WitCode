//! Directory content scanning and hashing (upstream `data-sync/directoryContent.ts`).

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{plain_error, SyncResult};
use crate::util::{is_path_within, is_symlink_or_reparse, js_string_cmp};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DirectoryContentEntry {
    pub relative_path: String,
    pub kind: EntryKind,
    pub absolute_path: PathBuf,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryContentScan {
    pub file_count: usize,
    pub total_bytes: u64,
    pub contains_symlink: bool,
}

/// Recursively lists directory content using lstat semantics (does not follow
/// internal symlinks), sorted by relative path.
pub fn list_directory_content(
    root_path: &Path,
    exclude_top_level: &[&str],
) -> SyncResult<Vec<DirectoryContentEntry>> {
    let mut entries: Vec<DirectoryContentEntry> = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(root_path.to_path_buf(), String::new())];
    while let Some((current_absolute, current_relative)) = stack.pop() {
        let children = std::fs::read_dir(&current_absolute).map_err(|error| {
            plain_error(format!(
                "unable to read directory {}: {error}",
                current_absolute.display()
            ))
        })?;
        for child in children {
            let child = child.map_err(|error| plain_error(error.to_string()))?;
            let name = child.file_name().to_string_lossy().into_owned();
            if current_relative.is_empty() && exclude_top_level.contains(&name.as_str()) {
                continue;
            }
            let absolute_path = current_absolute.join(&name);
            let relative_path = if current_relative.is_empty() {
                name.clone()
            } else {
                format!("{current_relative}/{name}")
            };
            let metadata = match std::fs::symlink_metadata(&absolute_path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if is_symlink_or_reparse(&metadata) {
                entries.push(DirectoryContentEntry {
                    relative_path,
                    kind: EntryKind::Symlink,
                    absolute_path,
                    size: 0,
                });
            } else if metadata.is_dir() {
                entries.push(DirectoryContentEntry {
                    relative_path: relative_path.clone(),
                    kind: EntryKind::Directory,
                    absolute_path: absolute_path.clone(),
                    size: 0,
                });
                stack.push((absolute_path, relative_path));
            } else if metadata.is_file() {
                entries.push(DirectoryContentEntry {
                    relative_path,
                    kind: EntryKind::File,
                    absolute_path,
                    size: metadata.len(),
                });
            }
        }
    }
    entries.sort_by(|left, right| js_string_cmp(&left.relative_path, &right.relative_path));
    Ok(entries)
}

/// Lightweight signature: file count + total bytes + whether symlinks exist.
pub fn scan_directory_content(
    root_path: &Path,
    exclude_top_level: &[&str],
) -> SyncResult<DirectoryContentScan> {
    let entries = list_directory_content(root_path, exclude_top_level)?;
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut contains_symlink = false;
    for entry in &entries {
        match entry.kind {
            EntryKind::File => {
                file_count += 1;
                total_bytes = total_bytes.saturating_add(entry.size);
            }
            EntryKind::Symlink => contains_symlink = true,
            EntryKind::Directory => {}
        }
    }
    Ok(DirectoryContentScan {
        file_count,
        total_bytes,
        contains_symlink,
    })
}

/// Directory content hash: relative path + bytes, independent of mtime/mode.
pub fn hash_directory_content(root_path: &Path, exclude_top_level: &[&str]) -> SyncResult<String> {
    let entries = list_directory_content(root_path, exclude_top_level)?;
    let mut hash = Sha256::new();
    for entry in &entries {
        hash.update(entry.kind.as_str().as_bytes());
        hash.update([0u8]);
        hash.update(entry.relative_path.as_bytes());
        hash.update([0u8]);
        match entry.kind {
            EntryKind::File => {
                let content = std::fs::read(&entry.absolute_path).map_err(|error| {
                    plain_error(format!(
                        "unable to read {}: {error}",
                        entry.absolute_path.display()
                    ))
                })?;
                hash.update(content.len().to_string().as_bytes());
                hash.update([0u8]);
                hash.update(&content);
            }
            EntryKind::Symlink => {
                let target = std::fs::read_link(&entry.absolute_path).map_err(|error| {
                    plain_error(format!(
                        "unable to read link {}: {error}",
                        entry.absolute_path.display()
                    ))
                })?;
                hash.update(target.to_string_lossy().as_bytes());
            }
            EntryKind::Directory => {}
        }
        hash.update([0u8]);
    }
    let digest = hash.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// True when `path` itself or one of its ancestors inside `root` is a symlink.
pub fn has_symlink_within(root: &Path, path: &Path) -> SyncResult<bool> {
    let mut current = path.to_path_buf();
    while is_path_within(root, &current) {
        let metadata = std::fs::symlink_metadata(&current).map_err(|error| {
            plain_error(format!("unable to stat {}: {error}", current.display()))
        })?;
        if is_symlink_or_reparse(&metadata) {
            return Ok(true);
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => break,
        }
    }
    Ok(false)
}
