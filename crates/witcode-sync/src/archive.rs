//! Tar + gzip archive handling compatible with upstream
//! `pluginSyncArchive.ts` / `skillSyncArchive.ts`.
//!
//! Output archives are standard gzip streams (stored DEFLATE blocks) wrapping
//! the ustar tar layout produced by upstream (512-byte headers, `ustar`
//! magic, `witcode` uname/gname, V7 checksum). Extraction accepts all standard
//! gzip/DEFLATE streams (stored, fixed and dynamic Huffman blocks) and
//! validates the gzip CRC32/ISIZE trailer.

use std::path::{Path, PathBuf};

use crate::util::{
    locale_compare, normalize_sync_relative_path, now_millis, resolve_path,
    resolve_sync_path_within,
};

const TAR_BLOCK_SIZE: usize = 512;
const TAR_END_BLOCK_BYTES: usize = TAR_BLOCK_SIZE * 2;

pub const PLUGIN_SYNC_METADATA_ARCHIVE_PATH: &str = ".witcode-plugin-sync.json";

// ── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractError {
    /// Structured skill sync size limit error (`SKILL_SYNC_SIZE_LIMIT_EXCEEDED`).
    SkillSizeLimit {
        actual_bytes: usize,
        max_bytes: usize,
        phase: &'static str,
    },
    /// Plain plugin archive size limit error.
    PluginLimit(String),
    /// Invalid/corrupt archive or unsafe path.
    Invalid(String),
}

impl std::fmt::Display for ExtractError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SkillSizeLimit {
                actual_bytes,
                max_bytes,
                phase,
            } => write!(
                formatter,
                "skill sync size limit exceeded: {actual_bytes}/{max_bytes} ({phase})"
            ),
            Self::PluginLimit(message) | Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Plugin,
    Skill,
}

impl ArchiveKind {
    fn unsafe_archive_label(self) -> &'static str {
        match self {
            Self::Plugin => "unsafe plugin archive path",
            Self::Skill => "unsafe skill archive path",
        }
    }

    fn path_too_long_message(self, path: &str) -> String {
        match self {
            Self::Plugin => format!("plugin archive path is too long: {path}"),
            Self::Skill => format!("skill archive path is too long: {path}"),
        }
    }

    fn unsupported_source_message(self, path: &Path) -> String {
        match self {
            Self::Plugin => format!("unsupported plugin archive source: {}", path.display()),
            Self::Skill => format!("unsupported skill archive source: {}", path.display()),
        }
    }

    fn header_too_long_message(self, value: &str) -> String {
        match self {
            Self::Plugin => format!("plugin archive header value is too long: {value}"),
            Self::Skill => format!("skill archive header value is too long: {value}"),
        }
    }
}

// ── Archive entries ──────────────────────────────────────────────────────────

pub enum ArchiveEntry {
    SourcePath {
        source_path: PathBuf,
        archive_path: String,
    },
    Content {
        archive_path: String,
        content: Vec<u8>,
        mode: Option<u32>,
        mtime_ms: Option<u64>,
    },
}

impl ArchiveEntry {
    pub fn source(source_path: impl Into<PathBuf>, archive_path: impl Into<String>) -> Self {
        Self::SourcePath {
            source_path: source_path.into(),
            archive_path: archive_path.into(),
        }
    }

    pub fn content(archive_path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        Self::Content {
            archive_path: archive_path.into(),
            content: content.into(),
            mode: None,
            mtime_ms: None,
        }
    }
}

fn normalize_archive_path(kind: ArchiveKind, path: &str) -> Result<String, String> {
    normalize_sync_relative_path(path, kind.unsafe_archive_label())
}

/// Creates a gzip-compressed tar archive (upstream `createPluginSyncArchive` /
/// `createSkillSyncArchive`).
pub fn create_archive(entries: &[ArchiveEntry], kind: ArchiveKind) -> Result<Vec<u8>, String> {
    let mut parts: Vec<u8> = Vec::new();
    for entry in entries {
        match entry {
            ArchiveEntry::SourcePath {
                source_path,
                archive_path,
            } => {
                let normalized = normalize_archive_path(kind, archive_path)?;
                append_tar_entry(&mut parts, source_path, &normalized, kind)?;
            }
            ArchiveEntry::Content {
                archive_path,
                content,
                mode,
                mtime_ms,
            } => {
                let normalized = normalize_archive_path(kind, archive_path)?;
                append_tar_file(
                    &mut parts,
                    &normalized,
                    content,
                    mode.unwrap_or(0o644),
                    mtime_ms.unwrap_or_else(now_millis),
                    kind,
                )?;
            }
        }
    }
    parts.extend(std::iter::repeat_n(0u8, TAR_END_BLOCK_BYTES));
    Ok(gzip_stored(&parts))
}

fn append_tar_entry(
    parts: &mut Vec<u8>,
    source_path: &Path,
    archive_path: &str,
    kind: ArchiveKind,
) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(source_path)
        .map_err(|error| format!("{}: {error}", source_path.display()))?;
    if metadata.is_dir() {
        let directory_entry_path = if archive_path.ends_with('/') {
            archive_path.to_owned()
        } else {
            format!("{archive_path}/")
        };
        let mode = file_mode(&metadata, true);
        let mtime_seconds = metadata_mtime_seconds(&metadata);
        parts.extend(create_tar_header(
            &directory_entry_path,
            mode,
            mtime_seconds,
            0,
            b"5",
            kind,
        )?);
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        let entries = std::fs::read_dir(source_path)
            .map_err(|error| format!("{}: {error}", source_path.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            children.push((name, entry.path()));
        }
        children.sort_by(|left, right| locale_compare(&left.0, &right.0));
        for (name, child_path) in children {
            let child_archive = normalize_archive_path(kind, &format!("{archive_path}/{name}"))?;
            append_tar_entry(parts, &child_path, &child_archive, kind)?;
        }
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(kind.unsupported_source_message(source_path));
    }
    let content = std::fs::read(source_path)
        .map_err(|error| format!("{}: {error}", source_path.display()))?;
    append_tar_file(
        parts,
        archive_path,
        &content,
        file_mode(&metadata, false),
        metadata_mtime_ms(&metadata),
        kind,
    )
}

fn file_mode(metadata: &std::fs::Metadata, is_dir: bool) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        metadata.mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        if is_dir {
            0o755
        } else {
            0o644
        }
    }
}

fn metadata_mtime_ms(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_else(now_millis)
}

fn metadata_mtime_seconds(metadata: &std::fs::Metadata) -> u64 {
    metadata_mtime_ms(metadata) / 1000
}

fn append_tar_file(
    parts: &mut Vec<u8>,
    archive_path: &str,
    content: &[u8],
    mode: u32,
    mtime_ms: u64,
    kind: ArchiveKind,
) -> Result<(), String> {
    let normalized = normalize_archive_path(kind, archive_path)?;
    let header = create_tar_header(
        &normalized,
        mode,
        mtime_ms / 1000,
        content.len() as u64,
        b"0",
        kind,
    )?;
    parts.extend(header);
    parts.extend_from_slice(content);
    let padding = (TAR_BLOCK_SIZE - (content.len() % TAR_BLOCK_SIZE)) % TAR_BLOCK_SIZE;
    parts.extend(std::iter::repeat_n(0u8, padding));
    Ok(())
}

fn split_tar_entry_path(entry_path: &str, kind: ArchiveKind) -> Result<(String, String), String> {
    if entry_path.len() <= 100 {
        return Ok((entry_path.to_owned(), String::new()));
    }
    let segments: Vec<&str> = entry_path.split('/').collect();
    for index in (1..segments.len()).rev() {
        let prefix = segments[..index].join("/");
        let name = segments[index..].join("/");
        if prefix.len() <= 155 && name.len() <= 100 {
            return Ok((name, prefix));
        }
    }
    Err(kind.path_too_long_message(entry_path))
}

fn create_tar_header(
    entry_path: &str,
    mode: u32,
    mtime_seconds: u64,
    size: u64,
    type_flag: &[u8; 1],
    kind: ArchiveKind,
) -> Result<[u8; TAR_BLOCK_SIZE], String> {
    let mut header = [0u8; TAR_BLOCK_SIZE];
    let (name, prefix) = split_tar_entry_path(entry_path, kind)?;
    write_tar_string(&mut header, 0, 100, &name, kind)?;
    write_tar_octal(&mut header, 100, 8, (mode & 0o777) as u64, kind)?;
    write_tar_octal(&mut header, 108, 8, 0, kind)?;
    write_tar_octal(&mut header, 116, 8, 0, kind)?;
    write_tar_octal(&mut header, 124, 12, size, kind)?;
    write_tar_octal(&mut header, 136, 12, mtime_seconds, kind)?;
    header[148..156].fill(0x20);
    header[156] = type_flag[0];
    write_tar_string(&mut header, 257, 6, "ustar", kind)?;
    write_tar_string(&mut header, 263, 2, "00", kind)?;
    write_tar_string(&mut header, 265, 32, "witcode", kind)?;
    write_tar_string(&mut header, 297, 32, "witcode", kind)?;
    write_tar_string(&mut header, 345, 155, &prefix, kind)?;
    let checksum: u32 = header.iter().map(|byte| *byte as u32).sum();
    let encoded = format!("{checksum:06o}");
    let encoded_bytes = encoded.as_bytes();
    if encoded_bytes.len() > 6 {
        return Err(kind.header_too_long_message(&encoded));
    }
    header[148..154].fill(b'0');
    header[148..148 + encoded_bytes.len()].copy_from_slice(encoded_bytes);
    header[154] = 0;
    header[155] = 0x20;
    Ok(header)
}

fn write_tar_string(
    buffer: &mut [u8; TAR_BLOCK_SIZE],
    offset: usize,
    length: usize,
    value: &str,
    kind: ArchiveKind,
) -> Result<(), String> {
    let bytes = value.as_bytes();
    if bytes.len() > length {
        return Err(kind.header_too_long_message(value));
    }
    buffer[offset..offset + bytes.len()].copy_from_slice(bytes);
    Ok(())
}

fn write_tar_octal(
    buffer: &mut [u8; TAR_BLOCK_SIZE],
    offset: usize,
    length: usize,
    value: u64,
    kind: ArchiveKind,
) -> Result<(), String> {
    let digits = length - 1;
    let encoded = format!("{value:o}");
    if encoded.len() > digits {
        return Err(kind.header_too_long_message(&encoded));
    }
    let padded = format!("{encoded:0>digits$}");
    buffer[offset..offset + digits].copy_from_slice(padded.as_bytes());
    buffer[offset + length - 1] = 0;
    Ok(())
}

// ── Extraction ───────────────────────────────────────────────────────────────

pub struct ExtractOptions {
    pub max_extracted_bytes: Option<usize>,
}

/// Extracts a gzip-compressed tar archive into `target_dir`.
pub fn extract_archive(
    archive: &[u8],
    target_dir: &Path,
    kind: ArchiveKind,
    options: &ExtractOptions,
) -> Result<(), ExtractError> {
    let target_root = resolve_path(target_dir);
    std::fs::create_dir_all(&target_root)
        .map_err(|error| ExtractError::Invalid(error.to_string()))?;

    let max_output = options.max_extracted_bytes.map(|max| match kind {
        ArchiveKind::Plugin => max
            .saturating_add(TAR_END_BLOCK_BYTES)
            .saturating_add(TAR_BLOCK_SIZE * 512),
        ArchiveKind::Skill => max.saturating_mul(8).saturating_add(8 * 1024 * 1024),
    });

    let buffer = match gunzip(archive, max_output) {
        Ok(buffer) => buffer,
        Err(GzipError::TooLarge) => {
            return Err(match (kind, options.max_extracted_bytes) {
                (ArchiveKind::Plugin, Some(max)) => ExtractError::PluginLimit(format!(
                    "plugin sync archive exceeds limit: output size limit exceeded (max {max})"
                )),
                (ArchiveKind::Plugin, None) => {
                    ExtractError::PluginLimit("plugin sync archive exceeds limit".to_owned())
                }
                (ArchiveKind::Skill, Some(max)) => ExtractError::SkillSizeLimit {
                    actual_bytes: max.saturating_mul(8).saturating_add(8 * 1024 * 1024),
                    max_bytes: max,
                    phase: "extracted-content",
                },
                (ArchiveKind::Skill, None) => ExtractError::Invalid(
                    "skill sync archive output size limit exceeded".to_owned(),
                ),
            });
        }
        Err(GzipError::Invalid(message)) => {
            return Err(match kind {
                ArchiveKind::Plugin => ExtractError::PluginLimit(format!(
                    "plugin sync archive exceeds limit: {message}"
                )),
                ArchiveKind::Skill => ExtractError::Invalid(message),
            })
        }
    };

    let mut offset = 0usize;
    let mut extracted_bytes: usize = 0;
    while offset + TAR_BLOCK_SIZE <= buffer.len() {
        let header = &buffer[offset..offset + TAR_BLOCK_SIZE];
        offset += TAR_BLOCK_SIZE;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let size = read_tar_octal(header, 124, 12);
        let size = match size {
            Some(size) => size,
            None => {
                return Err(match kind {
                    ArchiveKind::Skill => {
                        ExtractError::Invalid("invalid skill sync archive entry size".to_owned())
                    }
                    ArchiveKind::Plugin => {
                        ExtractError::Invalid("invalid plugin sync archive entry size".to_owned())
                    }
                })
            }
        };
        let size_usize = usize::try_from(size)
            .map_err(|_| ExtractError::Invalid("archive entry size out of range".to_owned()))?;
        let data_start = offset;
        let data_end = data_start.saturating_add(size_usize);
        if data_end > buffer.len() {
            return Err(match kind {
                ArchiveKind::Plugin => {
                    ExtractError::Invalid("truncated plugin sync archive entry".to_owned())
                }
                ArchiveKind::Skill => {
                    ExtractError::Invalid("truncated skill sync archive".to_owned())
                }
            });
        }
        let data = &buffer[data_start..data_end];
        let padded = size_usize
            .div_ceil(TAR_BLOCK_SIZE)
            .saturating_mul(TAR_BLOCK_SIZE);
        offset = data_start.saturating_add(padded);

        let type_flag = {
            let raw = read_tar_string(header, 156, 1);
            if raw.is_empty() {
                "0".to_owned()
            } else {
                raw
            }
        };
        let entry_path = read_tar_entry_path(header);
        let archive_path =
            normalize_archive_path(kind, &entry_path).map_err(|error| match kind {
                ArchiveKind::Plugin => ExtractError::PluginLimit(error),
                ArchiveKind::Skill => ExtractError::Invalid(error),
            })?;
        let target_path =
            resolve_sync_path_within(&target_root, &archive_path, kind.unsafe_archive_label())
                .map_err(|error| match kind {
                    ArchiveKind::Plugin => ExtractError::PluginLimit(error),
                    ArchiveKind::Skill => ExtractError::Invalid(error),
                })?;

        if type_flag == "5" {
            std::fs::create_dir_all(&target_path)
                .map_err(|error| ExtractError::Invalid(error.to_string()))?;
            continue;
        }
        if type_flag != "0" && type_flag != "\0" {
            return Err(match kind {
                ArchiveKind::Plugin => ExtractError::PluginLimit(format!(
                    "unsupported plugin archive entry type: {type_flag}"
                )),
                ArchiveKind::Skill => ExtractError::Invalid(format!(
                    "unsupported skill archive entry type: {type_flag}"
                )),
            });
        }
        let next_extracted = extracted_bytes.saturating_add(size_usize);
        if let Some(max) = options.max_extracted_bytes {
            if next_extracted > max {
                return Err(match kind {
                    ArchiveKind::Plugin => ExtractError::PluginLimit(format!(
                        "plugin sync archive exceeds limit: {next_extracted}/{max}"
                    )),
                    ArchiveKind::Skill => ExtractError::SkillSizeLimit {
                        actual_bytes: next_extracted,
                        max_bytes: max,
                        phase: "extracted-content",
                    },
                });
            }
        }
        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ExtractError::Invalid(error.to_string()))?;
        }
        std::fs::write(&target_path, data)
            .map_err(|error| ExtractError::Invalid(error.to_string()))?;
        let mode = read_tar_mode(header);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(mode));
        }
        #[cfg(not(unix))]
        let _ = mode;
        extracted_bytes = next_extracted;
    }
    Ok(())
}

fn read_tar_string(header: &[u8], offset: usize, length: usize) -> String {
    let slice = &header[offset..(offset + length).min(header.len())];
    let end = slice
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

fn read_tar_octal(header: &[u8], offset: usize, length: usize) -> Option<u64> {
    let raw = read_tar_string(header, offset, length);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    // Some tar implementations encode leading NUL/base-256 values; standard
    // headers use ASCII octal, which is what upstream writes and reads.
    let digits: String = trimmed
        .chars()
        .take_while(|ch| ('0'..='7').contains(ch))
        .collect();
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(&digits, 8).ok()
}

fn read_tar_mode(header: &[u8]) -> u32 {
    match read_tar_octal(header, 100, 8) {
        Some(mode) if mode > 0 => (mode as u32) & 0o777,
        _ => 0o644,
    }
}

fn read_tar_entry_path(header: &[u8]) -> String {
    let name = read_tar_string(header, 0, 100);
    let prefix = read_tar_string(header, 345, 155);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

// ── Gzip / DEFLATE ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GzipError {
    TooLarge,
    Invalid(String),
}

fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (index, entry) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                if value & 1 != 0 {
                    value = 0xEDB8_8320 ^ (value >> 1);
                } else {
                    value >>= 1;
                }
            }
            *entry = value;
        }
        table
    });
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        let index = ((crc ^ (*byte as u32)) & 0xFF) as usize;
        crc = table[index] ^ (crc >> 8);
    }
    !crc
}

/// Encodes `data` as a valid gzip stream using stored (uncompressed) DEFLATE blocks.
pub fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32 + data.len() / 65535 * 5);
    // Gzip header: ID1 ID2 CM FLG MTIME(4) XFL OS
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    let mut offset = 0usize;
    loop {
        let remaining = data.len().saturating_sub(offset);
        let chunk_len = remaining.min(65_535);
        let is_final = offset + chunk_len >= data.len();
        out.push(if is_final { 0x01 } else { 0x00 });
        let len = chunk_len as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(&data[offset..offset + chunk_len]);
        offset += chunk_len;
        if is_final {
            break;
        }
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// Decompresses a gzip stream (supports concatenated members).
pub fn gunzip(archive: &[u8], max_output: Option<usize>) -> Result<Vec<u8>, GzipError> {
    let mut output: Vec<u8> = Vec::new();
    let mut position = 0usize;
    let mut members = 0usize;
    while position < archive.len() {
        if archive[position..].iter().all(|byte| *byte == 0) {
            break;
        }
        let member = gunzip_member(
            &archive[position..],
            max_output.map(|max| max.saturating_sub(output.len())),
        )?;
        let (member_output, consumed) = member;
        if let Some(max) = max_output {
            if output.len().saturating_add(member_output.len()) > max {
                return Err(GzipError::TooLarge);
            }
        }
        output.extend_from_slice(&member_output);
        position = position
            .checked_add(consumed)
            .ok_or_else(|| GzipError::Invalid("invalid gzip stream length".to_owned()))?;
        members += 1;
    }
    if members == 0 {
        return Err(GzipError::Invalid("invalid gzip stream".to_owned()));
    }
    Ok(output)
}

fn gunzip_member(archive: &[u8], max_output: Option<usize>) -> Result<(Vec<u8>, usize), GzipError> {
    if archive.len() < 18 {
        return Err(GzipError::Invalid(
            "unexpected end of gzip stream".to_owned(),
        ));
    }
    if archive[0] != 0x1f || archive[1] != 0x8b {
        return Err(GzipError::Invalid("incorrect gzip header".to_owned()));
    }
    if archive[2] != 8 {
        return Err(GzipError::Invalid(
            "unknown gzip compression method".to_owned(),
        ));
    }
    let flags = archive[3];
    if flags & 0xE0 != 0 {
        return Err(GzipError::Invalid("invalid gzip header flags".to_owned()));
    }
    let mut pos = 10usize;
    if flags & 0x04 != 0 {
        if pos + 2 > archive.len() {
            return Err(GzipError::Invalid("truncated gzip extra field".to_owned()));
        }
        let xlen = u16::from_le_bytes([archive[pos], archive[pos + 1]]) as usize;
        pos += 2 + xlen;
        if pos > archive.len() {
            return Err(GzipError::Invalid("truncated gzip extra field".to_owned()));
        }
    }
    if flags & 0x08 != 0 {
        pos = skip_c_string(archive, pos)?;
    }
    if flags & 0x10 != 0 {
        pos = skip_c_string(archive, pos)?;
    }
    if flags & 0x02 != 0 {
        pos = pos
            .checked_add(2)
            .filter(|updated| *updated <= archive.len())
            .ok_or_else(|| GzipError::Invalid("truncated gzip header crc".to_owned()))?;
    }
    if pos > archive.len() {
        return Err(GzipError::Invalid("truncated gzip header".to_owned()));
    }
    let (decoded, consumed) = inflate(&archive[pos..], max_output)?;
    let trailer_start = pos
        .checked_add(consumed)
        .filter(|updated| *updated + 8 <= archive.len())
        .ok_or_else(|| GzipError::Invalid("truncated gzip trailer".to_owned()))?;
    let expected_crc = u32::from_le_bytes([
        archive[trailer_start],
        archive[trailer_start + 1],
        archive[trailer_start + 2],
        archive[trailer_start + 3],
    ]);
    let expected_size = u32::from_le_bytes([
        archive[trailer_start + 4],
        archive[trailer_start + 5],
        archive[trailer_start + 6],
        archive[trailer_start + 7],
    ]);
    if crc32(&decoded) != expected_crc {
        return Err(GzipError::Invalid("incorrect data check".to_owned()));
    }
    if decoded.len() as u32 != expected_size {
        return Err(GzipError::Invalid("incorrect length check".to_owned()));
    }
    Ok((decoded, trailer_start + 8))
}

fn skip_c_string(archive: &[u8], start: usize) -> Result<usize, GzipError> {
    let mut pos = start;
    while pos < archive.len() {
        if archive[pos] == 0 {
            return Ok(pos + 1);
        }
        pos += 1;
    }
    Err(GzipError::Invalid(
        "unterminated gzip header string".to_owned(),
    ))
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u32,
    bit_count: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn read_bits(&mut self, count: u32) -> Result<u32, GzipError> {
        if count == 0 {
            return Ok(0);
        }
        while self.bit_count < count {
            if self.byte_pos >= self.data.len() {
                return Err(GzipError::Invalid(
                    "unexpected end of deflate stream".to_owned(),
                ));
            }
            self.bit_buf |= (self.data[self.byte_pos] as u32) << self.bit_count;
            self.byte_pos += 1;
            self.bit_count += 8;
        }
        let mask = if count >= 32 {
            u32::MAX
        } else {
            (1u32 << count) - 1
        };
        let value = self.bit_buf & mask;
        self.bit_buf >>= count;
        self.bit_count -= count;
        Ok(value)
    }

    fn align_to_byte(&mut self) {
        let discard = self.bit_count % 8;
        if discard > 0 {
            self.bit_buf >>= discard;
            self.bit_count -= discard;
        }
    }

    fn read_aligned_bytes(&mut self, count: usize) -> Result<Vec<u8>, GzipError> {
        // Return bytes already buffered first, then direct reads.
        let mut out = Vec::with_capacity(count);
        let buffered_bytes = (self.bit_count / 8) as usize;
        let from_buffer = buffered_bytes.min(count);
        for _ in 0..from_buffer {
            out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
        let remaining = count - from_buffer;
        if self.byte_pos + remaining > self.data.len() {
            return Err(GzipError::Invalid(
                "unexpected end of deflate stream".to_owned(),
            ));
        }
        out.extend_from_slice(&self.data[self.byte_pos..self.byte_pos + remaining]);
        self.byte_pos += remaining;
        Ok(out)
    }

    fn consumed_bytes(&self) -> usize {
        self.byte_pos.saturating_sub((self.bit_count / 8) as usize)
    }
}

struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Result<Self, GzipError> {
        let mut counts = [0u16; 16];
        for &length in lengths {
            if length as usize > 15 {
                return Err(GzipError::Invalid("invalid huffman code length".to_owned()));
            }
            counts[length as usize] = counts[length as usize].saturating_add(1);
        }
        counts[0] = 0;
        // Check over-subscription.
        let mut left: i32 = 1;
        for &count in counts.iter().skip(1) {
            left <<= 1;
            left -= count as i32;
            if left < 0 {
                return Err(GzipError::Invalid("oversubscribed huffman tree".to_owned()));
            }
        }
        let mut offsets = [0u16; 16];
        let mut total: u16 = 0;
        for length in 1..=15 {
            offsets[length] = total;
            total = total.saturating_add(counts[length]);
        }
        let mut symbols = vec![0u16; total as usize];
        let mut next = offsets;
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                let slot = next[length as usize] as usize;
                if slot < symbols.len() {
                    symbols[slot] = symbol as u16;
                }
                next[length as usize] = next[length as usize].saturating_add(1);
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader) -> Result<u16, GzipError> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for length in 1..=15 {
            code |= reader.read_bits(1)? as i32;
            let count = self.counts[length] as i32;
            if code - count < first {
                let symbol_index = index + (code - first);
                return self
                    .symbols
                    .get(symbol_index as usize)
                    .copied()
                    .ok_or_else(|| GzipError::Invalid("invalid huffman code".to_owned()));
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(GzipError::Invalid("invalid huffman code".to_owned()))
    }
}

fn fixed_literal_tree() -> Result<Huffman, GzipError> {
    let mut lengths = vec![0u8; 288];
    for (symbol, length) in lengths.iter_mut().enumerate() {
        *length = if symbol <= 143 {
            8
        } else if symbol <= 255 {
            9
        } else if symbol <= 279 {
            7
        } else {
            8
        };
    }
    Huffman::build(&lengths)
}

fn fixed_distance_tree() -> Result<Huffman, GzipError> {
    Huffman::build(&[5u8; 32])
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate(data: &[u8], max_output: Option<usize>) -> Result<(Vec<u8>, usize), GzipError> {
    let mut reader = BitReader::new(data);
    let mut output: Vec<u8> = Vec::new();
    loop {
        let final_block = reader.read_bits(1)?;
        let block_type = reader.read_bits(2)?;
        match block_type {
            0 => {
                reader.align_to_byte();
                let header = reader.read_aligned_bytes(4)?;
                let len = u16::from_le_bytes([header[0], header[1]]);
                let nlen = u16::from_le_bytes([header[2], header[3]]);
                if len != !nlen {
                    return Err(GzipError::Invalid("invalid stored block length".to_owned()));
                }
                let bytes = reader.read_aligned_bytes(len as usize)?;
                if let Some(max) = max_output {
                    if output.len().saturating_add(bytes.len()) > max {
                        return Err(GzipError::TooLarge);
                    }
                }
                output.extend_from_slice(&bytes);
            }
            1 => {
                let literal = fixed_literal_tree()?;
                let distance = fixed_distance_tree()?;
                inflate_huffman(&mut reader, &literal, &distance, &mut output, max_output)?;
            }
            2 => {
                let hlit = reader.read_bits(5)? as usize + 257;
                let hdist = reader.read_bits(5)? as usize + 1;
                let hclen = reader.read_bits(4)? as usize + 4;
                const CODE_LENGTH_ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut code_length_lengths = [0u8; 19];
                for index in 0..hclen {
                    code_length_lengths[CODE_LENGTH_ORDER[index]] = reader.read_bits(3)? as u8;
                }
                let code_length_tree = Huffman::build(&code_length_lengths)?;
                let total = hlit + hdist;
                let mut lengths = Vec::with_capacity(total);
                while lengths.len() < total {
                    let symbol = code_length_tree.decode(&mut reader)?;
                    match symbol {
                        0..=15 => lengths.push(symbol as u8),
                        16 => {
                            let Some(&previous) = lengths.last() else {
                                return Err(GzipError::Invalid(
                                    "invalid code length repeat".to_owned(),
                                ));
                            };
                            let repeat = reader.read_bits(2)? as usize + 3;
                            for _ in 0..repeat {
                                lengths.push(previous);
                            }
                        }
                        17 => {
                            let repeat = reader.read_bits(3)? as usize + 3;
                            lengths.extend(std::iter::repeat_n(0u8, repeat));
                        }
                        18 => {
                            let repeat = reader.read_bits(7)? as usize + 11;
                            lengths.extend(std::iter::repeat_n(0u8, repeat));
                        }
                        _ => {
                            return Err(GzipError::Invalid("invalid code length symbol".to_owned()))
                        }
                    }
                }
                if lengths.len() > total {
                    return Err(GzipError::Invalid(
                        "too many code lengths in deflate header".to_owned(),
                    ));
                }
                let literal = Huffman::build(&lengths[..hlit])?;
                let distance = Huffman::build(&lengths[hlit..total])?;
                inflate_huffman(&mut reader, &literal, &distance, &mut output, max_output)?;
            }
            _ => return Err(GzipError::Invalid("invalid deflate block type".to_owned())),
        }
        if final_block != 0 {
            break;
        }
    }
    Ok((output, reader.consumed_bytes()))
}

fn inflate_huffman(
    reader: &mut BitReader,
    literal: &Huffman,
    distance: &Huffman,
    output: &mut Vec<u8>,
    max_output: Option<usize>,
) -> Result<(), GzipError> {
    loop {
        let symbol = literal.decode(reader)?;
        if symbol < 256 {
            if let Some(max) = max_output {
                if output.len() >= max {
                    return Err(GzipError::TooLarge);
                }
            }
            output.push(symbol as u8);
            continue;
        }
        if symbol == 256 {
            return Ok(());
        }
        let length_index = symbol as usize - 257;
        if length_index >= LENGTH_BASE.len() {
            return Err(GzipError::Invalid("invalid length symbol".to_owned()));
        }
        let extra = reader.read_bits(LENGTH_EXTRA[length_index] as u32)? as usize;
        let length = LENGTH_BASE[length_index] as usize + extra;
        let dist_symbol = distance.decode(reader)? as usize;
        if dist_symbol >= DISTANCE_BASE.len() {
            return Err(GzipError::Invalid("invalid distance symbol".to_owned()));
        }
        let dist_extra = reader.read_bits(DISTANCE_EXTRA[dist_symbol] as u32)? as usize;
        let distance_value = DISTANCE_BASE[dist_symbol] as usize + dist_extra;
        if distance_value == 0 || distance_value > output.len() {
            return Err(GzipError::Invalid("invalid distance".to_owned()));
        }
        if let Some(max) = max_output {
            if output.len().saturating_add(length) > max {
                return Err(GzipError::TooLarge);
            }
        }
        for _ in 0..length {
            let source_index = output.len() - distance_value;
            let byte = output[source_index];
            output.push(byte);
        }
    }
}
