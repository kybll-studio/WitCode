use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::Path;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::contract::{
    is_valid_relative_path, PreinstalledToolArch, PreinstalledToolArchiveIdentity,
    PreinstalledToolManifest, PreinstalledToolPlatformTarget, PreinstalledToolRewriteRule,
    PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE,
};
use crate::download::CancellationToken;
use crate::error::{IoStage, PreinstalledError};
use crate::rewrite::rewrite_preinstalled_tool_bytes;

pub const DEFAULT_MAX_ARCHIVE_ENTRIES: usize = 100_000;
const HASH_BUFFER_BYTES: usize = 64 * 1024;
const EXTRACT_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    pub max_total_bytes: u64,
    pub max_entries: usize,
}

impl ArchiveLimits {
    pub fn new(max_total_bytes: u64) -> Self {
        Self {
            max_total_bytes,
            max_entries: DEFAULT_MAX_ARCHIVE_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedArchive {
    pub total_bytes: u64,
    pub file_count: u64,
    pub directory_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveIdentityExpectation {
    pub tool_id: String,
    pub resource_id: String,
    pub version: String,
    pub platforms: Vec<PreinstalledToolPlatformTarget>,
    pub binary_arch: PreinstalledToolArch,
}

impl ArchiveIdentityExpectation {
    pub fn from_manifest(manifest: &PreinstalledToolManifest) -> Self {
        Self {
            tool_id: manifest.tool_id.clone(),
            resource_id: manifest.resource_id.clone(),
            version: manifest.version.clone(),
            platforms: manifest.platforms.clone(),
            binary_arch: manifest.binary_arch,
        }
    }
}

pub struct ExtractOptions<'a> {
    pub limits: ArchiveLimits,
    pub cancel: &'a CancellationToken,
    pub identity: Option<&'a ArchiveIdentityExpectation>,
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

fn map_extract_io(error: &std::io::Error) -> PreinstalledError {
    PreinstalledError::from_io(IoStage::Extract, error)
}

/// Streams the file through SHA-256 and checks exact size and digest.
pub fn verify_archive_file(
    path: &Path,
    expected_size_bytes: u64,
    expected_sha256: &str,
    cancel: &CancellationToken,
) -> Result<(), PreinstalledError> {
    let mut file = File::open(path).map_err(|error| map_extract_io(&error))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; HASH_BUFFER_BYTES];
    let mut total: u64 = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(PreinstalledError::interrupted());
        }
        let read = file
            .read(&mut buffer)
            .map_err(|error| map_extract_io(&error))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > expected_size_bytes {
            return Err(PreinstalledError::checksum("archive size mismatch"));
        }
        hasher.update(&buffer[..read]);
    }
    if cancel.is_cancelled() {
        return Err(PreinstalledError::interrupted());
    }
    if total != expected_size_bytes {
        return Err(PreinstalledError::checksum("archive size mismatch"));
    }
    let digest = hasher.finalize();
    let digest_bytes: &[u8] = digest.as_ref();
    let actual = hex_encode(digest_bytes);
    if !constant_time_eq(actual.as_bytes(), expected_sha256.as_bytes()) {
        return Err(PreinstalledError::checksum("sha256 mismatch"));
    }
    Ok(())
}

fn create_directory_chain(root: &Path, relative: &str) -> Result<(), PreinstalledError> {
    let mut current = root.to_path_buf();
    for part in relative.split('/') {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(PreinstalledError::extract("unsafe archive path"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|error| map_extract_io(&error))?;
            }
            Err(error) => return Err(map_extract_io(&error)),
        }
    }
    Ok(())
}

fn ensure_parent_directories(root: &Path, relative: &str) -> Result<(), PreinstalledError> {
    let Some((parent, _)) = relative.rsplit_once('/') else {
        return Ok(());
    };
    create_directory_chain(root, parent)
}

/// Extracts a tar.gz archive with strict path/type/size bounds.
///
/// Rejects absolute paths, '..', '.', empty segments, backslashes, drive prefixes, symlinks,
/// hardlinks, device/fifo entries, duplicate paths and any total extracted bytes above the limit.
pub fn extract_tar_gz(
    archive_path: &Path,
    dest_dir: &Path,
    options: &ExtractOptions<'_>,
) -> Result<ExtractedArchive, PreinstalledError> {
    let file = File::open(archive_path).map_err(|error| map_extract_io(&error))?;
    let decoder = GzDecoder::new(BufReader::new(file));
    let mut archive = tar::Archive::new(decoder);
    fs::create_dir_all(dest_dir).map_err(|error| map_extract_io(&error))?;

    let mut seen: HashMap<String, bool> = HashMap::new();
    let mut total_bytes: u64 = 0;
    let mut file_count: u64 = 0;
    let mut directory_count: u64 = 0;
    let mut entry_count: usize = 0;

    let entries = archive.entries().map_err(|error| map_extract_io(&error))?;
    for entry_result in entries {
        if options.cancel.is_cancelled() {
            return Err(PreinstalledError::interrupted());
        }
        entry_count += 1;
        if entry_count > options.limits.max_entries {
            return Err(PreinstalledError::extract(
                "archive entry count exceeds limit",
            ));
        }
        let mut entry = entry_result.map_err(|error| map_extract_io(&error))?;
        let entry_type = entry.header().entry_type();
        let is_dir = entry_type.is_dir();
        if !is_dir && !entry_type.is_file() {
            return Err(PreinstalledError::extract(
                "archive contains unsupported entry type",
            ));
        }
        let raw_path = entry.path_bytes();
        let mut path_text = std::str::from_utf8(&raw_path)
            .map_err(|_| PreinstalledError::extract("archive entry path is not utf-8"))?
            .to_owned();
        if is_dir {
            if let Some(stripped) = path_text.strip_suffix('/') {
                path_text = stripped.to_owned();
            }
        }
        if !is_valid_relative_path(&path_text) {
            return Err(PreinstalledError::extract("archive entry path is not safe"));
        }
        match seen.get(&path_text) {
            Some(previous_is_dir) if *previous_is_dir && is_dir => continue,
            Some(_) => {
                return Err(PreinstalledError::extract(
                    "archive contains duplicate entry path",
                ));
            }
            None => {
                seen.insert(path_text.clone(), is_dir);
            }
        }
        let out_path = dest_dir.join(&path_text);
        if is_dir {
            create_directory_chain(dest_dir, &path_text)?;
            directory_count += 1;
            continue;
        }
        ensure_parent_directories(dest_dir, &path_text)?;
        let declared_size = entry
            .header()
            .size()
            .map_err(|error| map_extract_io(&error))?;
        let remaining = options.limits.max_total_bytes.saturating_sub(total_bytes);
        if declared_size > remaining {
            return Err(PreinstalledError::extract("extracted size exceeds limit"));
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out_path)
            .map_err(|error| map_extract_io(&error))?;
        let mut written: u64 = 0;
        let mut buffer = [0u8; EXTRACT_BUFFER_BYTES];
        loop {
            if options.cancel.is_cancelled() {
                return Err(PreinstalledError::interrupted());
            }
            let read = entry
                .read(&mut buffer)
                .map_err(|error| map_extract_io(&error))?;
            if read == 0 {
                break;
            }
            written = written.saturating_add(read as u64);
            if total_bytes.saturating_add(written) > options.limits.max_total_bytes {
                return Err(PreinstalledError::extract("extracted size exceeds limit"));
            }
            output
                .write_all(&buffer[..read])
                .map_err(|error| map_extract_io(&error))?;
        }
        output.flush().map_err(|error| map_extract_io(&error))?;
        drop(output);
        if written != declared_size {
            return Err(PreinstalledError::extract("truncated archive entry"));
        }
        total_bytes += written;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let raw_mode = entry.header().mode().unwrap_or(0o644);
            let mode = if raw_mode == 0 {
                0o644
            } else {
                raw_mode & 0o777
            };
            if mode != 0 {
                fs::set_permissions(&out_path, fs::Permissions::from_mode(mode))
                    .map_err(|error| map_extract_io(&error))?;
            }
        }
        file_count += 1;
    }

    if let Some(identity) = options.identity {
        verify_archive_identity(dest_dir, identity)?;
    }
    Ok(ExtractedArchive {
        total_bytes,
        file_count,
        directory_count,
    })
}

fn verify_archive_identity(
    dest_dir: &Path,
    identity: &ArchiveIdentityExpectation,
) -> Result<(), PreinstalledError> {
    let identity_path = dest_dir.join(PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE);
    let metadata = fs::symlink_metadata(&identity_path)
        .map_err(|_| PreinstalledError::extract("archive identity file missing"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(PreinstalledError::extract(
            "archive identity file is not a regular file",
        ));
    }
    let bytes = fs::read(&identity_path).map_err(|error| map_extract_io(&error))?;
    let parsed: PreinstalledToolArchiveIdentity = serde_json::from_slice(&bytes)
        .map_err(|_| PreinstalledError::extract("archive identity file is invalid"))?;
    if parsed.schema_version != 1
        || parsed.tool_id != identity.tool_id
        || parsed.resource_id != identity.resource_id
        || parsed.version != identity.version
        || parsed.binary_arch != identity.binary_arch
    {
        return Err(PreinstalledError::extract("archive identity mismatch"));
    }
    if parsed.platforms.len() != identity.platforms.len()
        || !identity
            .platforms
            .iter()
            .all(|expected| parsed.platforms.contains(expected))
    {
        return Err(PreinstalledError::extract(
            "archive platform identity mismatch",
        ));
    }
    Ok(())
}

pub fn verify_required_files(
    root: &Path,
    required_files: &[String],
) -> Result<(), PreinstalledError> {
    for relative in required_files {
        if !is_valid_relative_path(relative) {
            return Err(PreinstalledError::extract("invalid required file path"));
        }
        let path = root.join(relative);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|_| PreinstalledError::extract("required file missing"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(PreinstalledError::extract(
                "required file is not a regular file",
            ));
        }
    }
    Ok(())
}

/// Applies rewrite rules in place inside the staging directory before runtime checks run.
pub fn apply_rewrites(
    root: &Path,
    rules: &[PreinstalledToolRewriteRule],
    installation_dir: &str,
    max_file_bytes: u64,
    cancel: &CancellationToken,
) -> Result<(), PreinstalledError> {
    for rule in rules {
        if cancel.is_cancelled() {
            return Err(PreinstalledError::interrupted());
        }
        if !is_valid_relative_path(&rule.path) {
            return Err(PreinstalledError::extract("invalid rewrite path"));
        }
        let path = root.join(&rule.path);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|_| PreinstalledError::extract("rewrite target missing"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(PreinstalledError::extract(
                "rewrite target is not a regular file",
            ));
        }
        if metadata.len() > max_file_bytes {
            return Err(PreinstalledError::extract(
                "rewrite target exceeds size limit",
            ));
        }
        let input = fs::read(&path).map_err(|error| map_extract_io(&error))?;
        let output = rewrite_preinstalled_tool_bytes(&input, rule, installation_dir)?;
        if output.len() as u64 > max_file_bytes {
            return Err(PreinstalledError::extract(
                "rewritten file exceeds size limit",
            ));
        }
        if output != input {
            fs::write(&path, &output).map_err(|error| map_extract_io(&error))?;
        }
    }
    Ok(())
}
