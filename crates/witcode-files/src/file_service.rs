//! `fileService` channel handler (mirrors upstream `file/fileService.ts`).
//!
//! All 20 methods of WitCode v4.2.0 `IFileService` are implemented against the
//! real filesystem. Upstream performs no workspace-root containment check on
//! arbitrary file reads/writes (the renderer legitimately reads attachments and
//! files outside a workspace); path safety therefore follows upstream:
//! `resolvePath` canonicalizes symlinks, workspace scans never traverse
//! symlink/junction directories, scratch workspace names cannot contain path
//! separators, design write-back is restricted to `.html`/`.htm` and compares
//! content before writing, and media/design limits are enforced.

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use tokio::sync::Mutex as AsyncMutex;
use witcode_rpc::{BoxFuture, CancellationToken, Error, ServerChannel, Value};
use witcode_shared::channels::service_channels;
use witcode_storage::paths::WitcodePaths;

use crate::error::{invalid_params, io_error, plain_error};
use crate::util::{
    call_args, clamped_length, locale_compare, optional_bool_field, optional_nonneg_u64,
    optional_string_field, path_to_string, require_arg, require_array_field, require_object,
    require_string_field, simplify_canonical_path, utf16_len, utf16_slice,
};
use crate::workspace_codec::{
    pack_workspace_file_entries, unpack_workspace_file_entries, WorkspaceFileEntry,
};
use crate::workspace_ignore::{
    load_workspace_file_search_ignore_rules, read_workspace_file_search_ignore,
    transform_workspace_file_search_ignore, write_workspace_file_search_ignore,
    WorkspaceFileSearchIgnoreTransform, WORKSPACE_FILE_SEARCH_IGNORE_FILE_NAME,
};
use crate::workspace_search::{
    filter_workspace_file_search_candidates, WorkspaceFileSearchCandidate,
    WORKSPACE_FILE_SEARCH_DISPLAY_CAP,
};

pub const DEFAULT_TEXT_READ_BYTES: u64 = 128 * 1024;
pub const MAX_TEXT_READ_BYTES: u64 = 512 * 1024;
pub const DEFAULT_MEDIA_PREVIEW_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_MEDIA_PREVIEW_BYTES: u64 = 8 * 1024 * 1024;
pub const DEFAULT_BINARY_READ_BYTES: u64 = 256 * 1024;
pub const MAX_BINARY_READ_BYTES: u64 = 1024 * 1024;
pub const DEFAULT_BINARY_PREVIEW_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_BINARY_PREVIEW_BYTES: u64 = 25 * 1024 * 1024;
pub const FILE_EXISTENCE_CACHE_TTL_MS: u64 = 60_000;
pub const FILE_EXISTENCE_CACHE_MAX_ENTRIES: usize = 100;
pub const FILE_EXISTENCE_BATCH_LIMIT: usize = 15;
pub const WORKSPACE_FILE_LIST_CACHE_TTL_MS: u64 = 60_000;
pub const WORKSPACE_FILE_LIST_CACHE_MAX_ENTRIES: usize = 4;
const SCRATCH_WORKSPACE_ROOT_NAME: &str = "WitCodeProject";
const DESIGN_SOURCE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Media formats accepted by the shared media preview helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaPreviewKind {
    Audio,
    Video,
}

impl MediaPreviewKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaPreviewFormat {
    pub extension: &'static str,
    pub kind: MediaPreviewKind,
    pub media_type: &'static str,
}

const MEDIA_PREVIEW_FORMATS: &[MediaPreviewFormat] = &[
    MediaPreviewFormat {
        extension: ".mp4",
        kind: MediaPreviewKind::Video,
        media_type: "video/mp4",
    },
    MediaPreviewFormat {
        extension: ".mov",
        kind: MediaPreviewKind::Video,
        media_type: "video/quicktime",
    },
    MediaPreviewFormat {
        extension: ".webm",
        kind: MediaPreviewKind::Video,
        media_type: "video/webm",
    },
    MediaPreviewFormat {
        extension: ".m4v",
        kind: MediaPreviewKind::Video,
        media_type: "video/x-m4v",
    },
    MediaPreviewFormat {
        extension: ".mp3",
        kind: MediaPreviewKind::Audio,
        media_type: "audio/mpeg",
    },
    MediaPreviewFormat {
        extension: ".wav",
        kind: MediaPreviewKind::Audio,
        media_type: "audio/wav",
    },
    MediaPreviewFormat {
        extension: ".m4a",
        kind: MediaPreviewKind::Audio,
        media_type: "audio/mp4",
    },
    MediaPreviewFormat {
        extension: ".ogg",
        kind: MediaPreviewKind::Audio,
        media_type: "audio/ogg",
    },
    MediaPreviewFormat {
        extension: ".opus",
        kind: MediaPreviewKind::Audio,
        media_type: "audio/opus",
    },
    MediaPreviewFormat {
        extension: ".flac",
        kind: MediaPreviewKind::Audio,
        media_type: "audio/flac",
    },
    MediaPreviewFormat {
        extension: ".weba",
        kind: MediaPreviewKind::Audio,
        media_type: "audio/webm",
    },
];

/// Mirrors `getMediaPreviewFormat` from `@witcode/shared/media-preview`.
pub fn get_media_preview_format(path: &str) -> Option<MediaPreviewFormat> {
    let normalized = path.replace('\\', "/").to_lowercase();
    MEDIA_PREVIEW_FORMATS
        .iter()
        .copied()
        .find(|format| normalized.ends_with(format.extension))
}

fn infer_media_type_from_path(path: &str) -> String {
    let extension = extension_lower(path);
    let image_media_type = match extension.as_str() {
        ".apng" => Some("image/apng"),
        ".avif" => Some("image/avif"),
        ".bmp" => Some("image/bmp"),
        ".gif" => Some("image/gif"),
        ".ico" => Some("image/x-icon"),
        ".jpeg" | ".jpg" => Some("image/jpeg"),
        ".png" => Some("image/png"),
        ".svg" => Some("image/svg+xml"),
        ".webp" => Some("image/webp"),
        _ => None,
    };
    if let Some(media_type) = image_media_type {
        return media_type.to_owned();
    }
    get_media_preview_format(path)
        .map(|format| format.media_type.to_owned())
        .unwrap_or_else(|| "application/octet-stream".to_owned())
}

/// JavaScript `path.extname`-like lowercased extension including the dot.
fn extension_lower(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match base.rfind('.') {
        Some(index) if index > 0 && index + 1 < base.len() => base[index..].to_lowercase(),
        Some(index) if index > 0 => base[index..].to_lowercase(),
        _ => String::new(),
    }
}

/// Mirrors upstream `isProbablyBinary`.
pub fn is_probably_binary(buffer: &[u8]) -> bool {
    if buffer.is_empty() {
        return false;
    }
    let mut suspicious_bytes: usize = 0;
    for &value in buffer {
        if value == 0 {
            return true;
        }
        let is_common_whitespace = matches!(value, 9 | 10 | 12 | 13);
        let is_control_char =
            (1..=8).contains(&value) || (14..=31).contains(&value) || value == 127;
        if !is_common_whitespace && is_control_char {
            suspicious_bytes += 1;
        }
    }
    (suspicious_bytes as f64) / (buffer.len() as f64) > 0.3
}

fn value_from_u64(value: u64) -> Value {
    if value <= i32::MAX as u64 {
        Value::Int(value as i32)
    } else {
        Value::Float(value as f64)
    }
}

fn value_from_usize(value: usize) -> Value {
    value_from_u64(value as u64)
}

fn mtime_ms(metadata: &fs::Metadata) -> f64 {
    match metadata.modified() {
        Ok(time) => match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_secs_f64() * 1000.0,
            Err(error) => -(error.duration().as_secs_f64() * 1000.0),
        },
        Err(_) => 0.0,
    }
}

#[derive(Debug, Clone)]
struct ExistenceCacheEntry {
    exists: bool,
    expires_at: Instant,
}

struct ExistenceCache {
    entries: HashMap<String, ExistenceCacheEntry>,
    order: VecDeque<String>,
    ttl: Duration,
    max_entries: usize,
}

impl ExistenceCache {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            ttl,
            max_entries,
        }
    }

    fn touch(&mut self, path: &str) {
        self.order.retain(|candidate| candidate != path);
        self.order.push_back(path.to_owned());
    }

    fn get(&mut self, path: &str) -> Option<bool> {
        let now = Instant::now();
        match self.entries.get(path) {
            None => None,
            Some(entry) if entry.expires_at <= now => {
                self.entries.remove(path);
                self.order.retain(|candidate| candidate != path);
                None
            }
            Some(entry) => {
                let exists = entry.exists;
                self.touch(path);
                Some(exists)
            }
        }
    }

    fn set(&mut self, path: &str, exists: bool) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.entries.remove(&key);
            self.order.retain(|candidate| candidate != &key);
        }
        self.entries.insert(
            path.to_owned(),
            ExistenceCacheEntry {
                exists,
                expires_at: now + self.ttl,
            },
        );
        self.touch(path);
        while self.entries.len() > self.max_entries {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

#[derive(Debug, Clone)]
struct WorkspaceCacheEntry {
    at: Instant,
    signature: String,
    packed: String,
}

struct WorkspaceListCache {
    entries: HashMap<String, WorkspaceCacheEntry>,
    order: VecDeque<String>,
    ttl: Duration,
    max_entries: usize,
}

impl WorkspaceListCache {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            ttl,
            max_entries,
        }
    }

    fn prune_expired(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| now.duration_since(entry.at) >= self.ttl)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.entries.remove(&key);
            self.order.retain(|candidate| candidate != &key);
        }
    }

    fn touch(&mut self, key: &str) {
        self.order.retain(|candidate| candidate != key);
        self.order.push_back(key.to_owned());
    }

    fn get_matching(&mut self, key: &str, signature: &str) -> Option<String> {
        self.prune_expired();
        let matches = self
            .entries
            .get(key)
            .is_some_and(|entry| entry.signature == signature);
        if !matches {
            if let Some(entry) = self.entries.remove(key) {
                let _ = entry;
                self.order.retain(|candidate| candidate != key);
            }
            return None;
        }
        self.touch(key);
        self.entries.get(key).map(|entry| entry.packed.clone())
    }

    fn put(&mut self, key: String, signature: String, packed: String) {
        self.prune_expired();
        self.entries.insert(
            key.clone(),
            WorkspaceCacheEntry {
                at: Instant::now(),
                signature,
                packed,
            },
        );
        self.touch(&key);
        while self.entries.len() > self.max_entries {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

/// Injectable options for [`FileService`]. Defaults mirror upstream constants.
#[derive(Debug, Clone)]
pub struct FileServiceOptions {
    pub paths: Option<WitcodePaths>,
    pub home_dir: Option<PathBuf>,
    pub existence_cache_ttl: Duration,
    pub existence_cache_max_entries: usize,
    pub workspace_list_cache_ttl: Duration,
    pub workspace_list_cache_max_entries: usize,
}

impl Default for FileServiceOptions {
    fn default() -> Self {
        Self {
            paths: None,
            home_dir: None,
            existence_cache_ttl: Duration::from_millis(FILE_EXISTENCE_CACHE_TTL_MS),
            existence_cache_max_entries: FILE_EXISTENCE_CACHE_MAX_ENTRIES,
            workspace_list_cache_ttl: Duration::from_millis(WORKSPACE_FILE_LIST_CACHE_TTL_MS),
            workspace_list_cache_max_entries: WORKSPACE_FILE_LIST_CACHE_MAX_ENTRIES,
        }
    }
}

struct FileServiceInner {
    paths: WitcodePaths,
    home_dir: PathBuf,
    existence_cache: Mutex<ExistenceCache>,
    workspace_cache: Mutex<WorkspaceListCache>,
}

/// Native Rust implementation of the WitCode `file` service channel.
#[derive(Clone)]
pub struct FileService {
    inner: Arc<FileServiceInner>,
}

impl Default for FileService {
    fn default() -> Self {
        Self::new()
    }
}

/// Stat result shared with the media preview service.
#[derive(Debug, Clone)]
pub struct FileStatData {
    pub path: String,
    pub is_directory: bool,
    pub size: u64,
    pub mtime_ms: f64,
}

/// Media preview payload returned by the file service helper.
#[derive(Debug, Clone)]
pub struct MediaPreviewData {
    pub path: String,
    pub media_type: String,
    pub data_base64: String,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
struct FileEntryData {
    name: String,
    path: String,
    is_directory: bool,
    is_symbolic_link: bool,
}

struct WorkspaceScanEntry {
    name: String,
    path: String,
    relative_path: String,
    is_directory: bool,
}

struct FilterDecision {
    include: bool,
    traverse: bool,
}

fn should_skip_directory(name: &str) -> bool {
    const SKIPPED_DIRECTORY_NAMES: &[&str] = &[
        ".git",
        ".hg",
        ".svn",
        "node_modules",
        "bower_components",
        "jspm_packages",
        "__pycache__",
        "site-packages",
        "venv",
        "coverage",
        "htmlcov",
        "lcov-report",
        "cmakefiles",
        "pods",
        "deriveddata",
        "storybook-static",
        "playwright-report",
        "test-results",
        "allure-results",
        "allure-report",
        "cdk.out",
        "eggs",
        "pip-wheel-metadata",
        "wheels",
    ];
    const SKIPPED_DIRECTORY_PREFIXES: &[&str] = &["cmake-build-", "bazel-"];
    const SKIPPED_DIRECTORY_SUFFIXES: &[&str] = &[".egg-info", ".dist-info"];
    let normalized = name.to_lowercase();
    SKIPPED_DIRECTORY_NAMES.contains(&normalized.as_str())
        || SKIPPED_DIRECTORY_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
        || SKIPPED_DIRECTORY_SUFFIXES
            .iter()
            .any(|suffix| normalized.ends_with(suffix))
}

fn should_skip_file(name: &str) -> bool {
    const SKIPPED_FILE_NAMES: &[&str] = &["coverage.out", "lcov.info"];
    const SKIPPED_FILE_EXTENSIONS: &[&str] = &[
        ".a",
        ".aar",
        ".beam",
        ".class",
        ".dll",
        ".dylib",
        ".ear",
        ".exe",
        ".gcda",
        ".gcno",
        ".gem",
        ".hi",
        ".idb",
        ".ilk",
        ".jar",
        ".lib",
        ".node",
        ".nupkg",
        ".o",
        ".obj",
        ".pdb",
        ".profdata",
        ".profraw",
        ".pyc",
        ".pyo",
        ".rlib",
        ".so",
        ".tsbuildinfo",
        ".war",
    ];
    let normalized = name.to_lowercase();
    normalized == ".env"
        || normalized.starts_with(".env.")
        || SKIPPED_FILE_NAMES.contains(&normalized.as_str())
        || SKIPPED_FILE_EXTENSIONS.contains(&extension_lower(name).as_str())
}

fn is_inside_hidden_directory(relative_path: &str) -> bool {
    let segments: Vec<&str> = relative_path.split('/').collect();
    let directory_segments = &segments[..segments.len().saturating_sub(1)];
    directory_segments
        .iter()
        .any(|segment| segment.starts_with('.'))
}

/// Port of upstream `defaultWorkspaceFileSearchFilter.evaluate`.
fn evaluate_default_search_filter(
    name: &str,
    relative_path: &str,
    is_directory: bool,
    ignore_rules_active: bool,
) -> FilterDecision {
    if is_directory {
        if !ignore_rules_active && should_skip_directory(name) {
            return FilterDecision {
                include: false,
                traverse: false,
            };
        }
        let hidden_directory = name.starts_with('.') || is_inside_hidden_directory(relative_path);
        return FilterDecision {
            include: !hidden_directory,
            traverse: true,
        };
    }
    FilterDecision {
        include: !should_skip_file(name),
        traverse: false,
    }
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

/// True for symbolic links and Windows reparse points (junctions, mount points).
/// Upstream treats junction/symlink entries as links for directory traversal.
fn is_link_entry(entry_path: &Path, file_type: &fs::FileType) -> bool {
    if file_type.is_symlink() {
        return true;
    }
    match fs::symlink_metadata(entry_path) {
        Ok(metadata) => is_reparse_point(&metadata),
        Err(_) => false,
    }
}

fn resolve_entry_type(entry_path: &Path, is_directory: bool, is_link: bool) -> bool {
    if is_directory {
        return true;
    }
    if !is_link {
        return false;
    }
    fs::metadata(entry_path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

fn is_skippable_scan_error(error: &std::io::Error) -> bool {
    // Upstream skips only EACCES / EPERM / ENOENT; ENOTDIR and other errors
    // propagate (e.g. a file passed as rootPath must fail, not return empty).
    if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    ) {
        return true;
    }
    matches!(error.raw_os_error(), Some(1) | Some(2) | Some(13))
}

fn relative_posix_path(root: &Path, target: &Path) -> String {
    if let Ok(relative) = target.strip_prefix(root) {
        return relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
    }
    // Fallback: strip common prefix components.
    let root_components: Vec<_> = root.components().collect();
    let target_components: Vec<_> = target.components().collect();
    let common = root_components
        .iter()
        .zip(target_components.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut up = root_components.len().saturating_sub(common);
    let mut segments: Vec<String> = Vec::new();
    while up > 0 {
        segments.push("..".to_owned());
        up -= 1;
    }
    for component in &target_components[common..] {
        segments.push(component.as_os_str().to_string_lossy().into_owned());
    }
    segments.join("/")
}

fn scan_workspace_entries(root_path: &str) -> Result<Vec<WorkspaceScanEntry>, Error> {
    let rules = load_workspace_file_search_ignore_rules(root_path);
    let root = Path::new(root_path);
    let mut entries: Vec<WorkspaceScanEntry> = Vec::new();
    let mut pending_directories: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];

    while let Some((current_path, relative_dir)) = pending_directories.pop() {
        let read_dir = match fs::read_dir(&current_path) {
            Ok(read_dir) => read_dir,
            Err(error) if is_skippable_scan_error(&error) => continue,
            Err(error) => {
                let display = path_to_string(&current_path);
                return Err(io_error(&error, "scandir", &display));
            }
        };
        for entry_result in read_dir {
            let Ok(entry) = entry_result else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative_path = if relative_dir.is_empty() {
                name.clone()
            } else {
                format!("{relative_dir}/{name}")
            };
            if relative_path == WORKSPACE_FILE_SEARCH_IGNORE_FILE_NAME {
                continue;
            }
            let entry_path = current_path.join(&name);
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_link = is_link_entry(&entry_path, &file_type);
            let is_directory = resolve_entry_type(&entry_path, file_type.is_dir(), is_link);

            if rules.is_ignored(&relative_path, is_directory) {
                continue;
            }
            let decision =
                evaluate_default_search_filter(&name, &relative_path, is_directory, true);
            if decision.include {
                let relative_check = relative_posix_path(root, &entry_path);
                let final_relative = if relative_check.is_empty() {
                    relative_path.clone()
                } else {
                    relative_check
                };
                entries.push(WorkspaceScanEntry {
                    name,
                    path: path_to_string(&entry_path),
                    relative_path: final_relative,
                    is_directory,
                });
            }
            if is_directory && !is_link && decision.traverse {
                pending_directories.push((entry_path, relative_path));
            }
        }
    }

    entries.sort_by(|left, right| {
        if left.is_directory != right.is_directory {
            return if left.is_directory {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        locale_compare(&left.relative_path, &right.relative_path)
    });
    Ok(entries)
}

fn package_workspace_entries(entries: &[WorkspaceScanEntry]) -> String {
    let codec_entries: Vec<WorkspaceFileEntry> = entries
        .iter()
        .map(|entry| WorkspaceFileEntry {
            name: entry.name.clone(),
            path: entry.path.clone(),
            relative_path: entry.relative_path.clone(),
            is_directory: entry.is_directory,
        })
        .collect();
    pack_workspace_file_entries(&codec_entries)
}

fn stat_workspace_ignore_fingerprint(root_path: &str) -> String {
    let ignore_path = Path::new(root_path).join(WORKSPACE_FILE_SEARCH_IGNORE_FILE_NAME);
    match fs::metadata(ignore_path) {
        Ok(metadata) => {
            let mtime = mtime_ms(&metadata);
            format!("{mtime}:{}", metadata.len())
        }
        Err(_) => "none".to_owned(),
    }
}

fn read_file_slice(path: &str, offset: u64, length: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let start = offset.min(file_len);
    if start >= file_len {
        return Ok((Vec::new(), file_len));
    }
    let to_read = length.min(file_len - start);
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = Vec::with_capacity(to_read.min(8 * 1024 * 1024) as usize);
    file.take(to_read).read_to_end(&mut buffer)?;
    Ok((buffer, file_len))
}

fn read_design_source(path: &str) -> Result<String, Error> {
    let extension = extension_lower(path);
    if extension != ".html" && extension != ".htm" {
        return Err(plain_error(format!(
            "Design source must be an HTML file: {path}"
        )));
    }
    let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
    if !metadata.is_file() || metadata.len() > DESIGN_SOURCE_MAX_BYTES {
        return Err(plain_error(format!(
            "Design source is not a readable HTML file: {path}"
        )));
    }
    let bytes = fs::read(path).map_err(|error| io_error(&error, "open", path))?;
    String::from_utf8(bytes)
        .map_err(|_| plain_error(format!("Design source is not valid UTF-8: {path}")))
}

fn design_source_locks() -> &'static Mutex<HashMap<String, Arc<AsyncMutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn design_source_lock_key(path: &str) -> String {
    let resolved = fs::canonicalize(path)
        .map(simplify_canonical_path)
        .unwrap_or_else(|_| PathBuf::from(path));
    path_to_string(&resolved).replace('\\', "/").to_lowercase()
}

fn design_source_lock(path: &str) -> (String, Arc<AsyncMutex<()>>) {
    let key = design_source_lock_key(path);
    let mut locks = design_source_locks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let lock = locks
        .entry(key.clone())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone();
    (key, lock)
}

fn release_design_source_lock(key: &str, lock: &Arc<AsyncMutex<()>>) {
    let mut locks = design_source_locks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = locks.get(key) {
        if Arc::ptr_eq(existing, lock) && Arc::strong_count(existing) == 1 {
            locks.remove(key);
        }
    }
}

fn type_value(is_directory: bool) -> Value {
    Value::String(if is_directory { "directory" } else { "file" }.to_owned())
}

fn file_entry_to_value(entry: &FileEntryData) -> Value {
    Value::Object(vec![
        ("name".to_owned(), Value::String(entry.name.clone())),
        ("path".to_owned(), Value::String(entry.path.clone())),
        ("type".to_owned(), type_value(entry.is_directory)),
        (
            "isSymbolicLink".to_owned(),
            Value::Bool(entry.is_symbolic_link),
        ),
    ])
}

impl FileService {
    /// Creates a service using the current process environment.
    pub fn new() -> Self {
        Self::with_options(FileServiceOptions::default())
    }

    pub fn with_options(options: FileServiceOptions) -> Self {
        let home_dir = options.home_dir.unwrap_or_else(|| {
            witcode_storage::paths::system_home_dir().unwrap_or_else(|_| std::env::temp_dir())
        });
        let paths = options
            .paths
            .unwrap_or_else(|| match WitcodePaths::from_env() {
                Ok(paths) => paths,
                Err(_) => WitcodePaths::with_base_dir(home_dir.clone()),
            });
        Self {
            inner: Arc::new(FileServiceInner {
                paths,
                home_dir,
                existence_cache: Mutex::new(ExistenceCache::new(
                    options.existence_cache_ttl,
                    options.existence_cache_max_entries,
                )),
                workspace_cache: Mutex::new(WorkspaceListCache::new(
                    options.workspace_list_cache_ttl,
                    options.workspace_list_cache_max_entries,
                )),
            }),
        }
    }

    /// The conversation workspace directory resolved from `WitcodePaths`.
    pub fn conversation_workspace_dir(&self) -> PathBuf {
        self.inner.paths.conversation_workspace_dir()
    }

    fn read_existence_cache(&self, path: &str) -> Option<bool> {
        self.inner
            .existence_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
    }

    fn write_existence_cache(&self, path: &str, exists: bool) {
        self.inner
            .existence_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set(path, exists);
    }

    fn check_file_exists(&self, path: &str) -> bool {
        if let Some(cached) = self.read_existence_cache(path) {
            return cached;
        }
        let exists = fs::metadata(path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false);
        self.write_existence_cache(path, exists);
        exists
    }

    fn ensure_workspace_file_index(
        &self,
        root_path: &str,
        workspace_identity: Option<&str>,
        refresh: bool,
    ) -> Result<String, Error> {
        let fingerprint = stat_workspace_ignore_fingerprint(root_path);
        let signature = format!("{root_path}\n{fingerprint}");
        let key = workspace_identity
            .map(str::trim)
            .filter(|identity| !identity.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| root_path.to_owned());

        if !refresh {
            let cached = self
                .inner
                .workspace_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get_matching(&key, &signature);
            if let Some(packed) = cached {
                return Ok(packed);
            }
        }

        let entries = scan_workspace_entries(root_path)?;
        let packed = package_workspace_entries(&entries);
        self.inner
            .workspace_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .put(key, signature, packed.clone());
        Ok(packed)
    }

    // ── Internal helpers shared with media preview ──

    pub(crate) fn stat_data(&self, path: &str) -> Result<FileStatData, Error> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
        let is_directory = metadata.is_dir();
        Ok(FileStatData {
            path: path.to_owned(),
            is_directory,
            size: if is_directory { 0 } else { metadata.len() },
            mtime_ms: if is_directory {
                0.0
            } else {
                mtime_ms(&metadata)
            },
        })
    }

    pub(crate) fn read_media_preview_data(
        &self,
        path: &str,
        max_bytes: Option<u64>,
    ) -> Result<MediaPreviewData, Error> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
        if !metadata.is_file() {
            return Err(plain_error(format!("Path is not a file: {path}")));
        }
        let limit = max_bytes
            .unwrap_or(DEFAULT_MEDIA_PREVIEW_BYTES)
            .clamp(1, MAX_MEDIA_PREVIEW_BYTES);
        if metadata.len() > limit {
            return Err(plain_error(format!("File is too large to preview: {path}")));
        }
        let content = fs::read(path).map_err(|error| io_error(&error, "open", path))?;
        Ok(MediaPreviewData {
            path: path.to_owned(),
            media_type: infer_media_type_from_path(path),
            data_base64: BASE64_STANDARD.encode(content),
            total_bytes: metadata.len(),
        })
    }

    // ── Service methods ──

    fn readdir_sync(&self, path: &str, include_hidden: bool) -> Result<Value, Error> {
        let read_dir = fs::read_dir(path).map_err(|error| io_error(&error, "scandir", path))?;
        let mut entries: Vec<FileEntryData> = Vec::new();
        for entry_result in read_dir {
            let entry = entry_result.map_err(|error| io_error(&error, "scandir", path))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let entry_path = Path::new(path).join(&name);
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_link = is_link_entry(&entry_path, &file_type);
            let is_directory = resolve_entry_type(&entry_path, file_type.is_dir(), is_link);
            entries.push(FileEntryData {
                name,
                path: path_to_string(&entry_path),
                is_directory,
                is_symbolic_link: is_link,
            });
        }
        entries.sort_by(|left, right| {
            if left.is_directory != right.is_directory {
                return if left.is_directory {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            locale_compare(&left.name, &right.name)
        });
        Ok(Value::Array(
            entries.iter().map(file_entry_to_value).collect(),
        ))
    }

    fn stat_sync(&self, path: &str) -> Result<Value, Error> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
        let is_directory = metadata.is_dir();
        let mut fields = vec![
            ("path".to_owned(), Value::String(path.to_owned())),
            ("type".to_owned(), type_value(is_directory)),
        ];
        if !is_directory {
            fields.push(("size".to_owned(), value_from_u64(metadata.len())));
            fields.push(("mtimeMs".to_owned(), Value::from(mtime_ms(&metadata))));
        }
        Ok(Value::Object(fields))
    }

    fn check_files_exist_sync(&self, paths: &[String]) -> Result<Value, Error> {
        if paths.len() > FILE_EXISTENCE_BATCH_LIMIT {
            return Err(plain_error(format!(
                "File existence check supports at most {FILE_EXISTENCE_BATCH_LIMIT} paths."
            )));
        }
        let results: Vec<Value> = paths
            .iter()
            .map(|path| {
                Value::Object(vec![
                    ("path".to_owned(), Value::String(path.clone())),
                    (
                        "exists".to_owned(),
                        Value::Bool(self.check_file_exists(path)),
                    ),
                ])
            })
            .collect();
        Ok(Value::Array(results))
    }

    fn resolve_path_sync(&self, path: &str) -> Result<Value, Error> {
        let canonical =
            fs::canonicalize(path).map_err(|error| io_error(&error, "realpath", path))?;
        Ok(Value::String(path_to_string(&simplify_canonical_path(
            canonical,
        ))))
    }

    fn create_default_workspace_sync(&self) -> Result<Value, Error> {
        let workspace_path = self.inner.home_dir.join(SCRATCH_WORKSPACE_ROOT_NAME);
        let display = path_to_string(&workspace_path);
        fs::create_dir_all(&workspace_path).map_err(|error| io_error(&error, "mkdir", &display))?;
        let metadata =
            fs::metadata(&workspace_path).map_err(|error| io_error(&error, "stat", &display))?;
        if !metadata.is_dir() {
            return Err(plain_error(format!(
                "Workspace path is not a directory: {display}"
            )));
        }
        Ok(Value::Object(vec![(
            "path".to_owned(),
            Value::String(display),
        )]))
    }

    fn ensure_conversation_workspace_sync(&self) -> Result<Value, Error> {
        let workspace_path = self.inner.paths.conversation_workspace_dir();
        let display = path_to_string(&workspace_path);
        let created;
        match fs::metadata(&workspace_path) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(plain_error(format!(
                        "Workspace path is not a directory: {display}"
                    )));
                }
                created = false;
            }
            Err(_) => match fs::create_dir_all(&workspace_path) {
                Ok(()) => created = true,
                Err(error) => match fs::metadata(&workspace_path) {
                    Err(_) => return Err(io_error(&error, "mkdir", &display)),
                    Ok(metadata) if metadata.is_dir() => created = false,
                    Ok(_) => {
                        return Err(plain_error(format!(
                            "Workspace path is not a directory: {display}"
                        )));
                    }
                },
            },
        }
        let metadata =
            fs::metadata(&workspace_path).map_err(|error| io_error(&error, "stat", &display))?;
        if !metadata.is_dir() {
            return Err(plain_error(format!(
                "Workspace path is not a directory: {display}"
            )));
        }
        Ok(Value::Object(vec![
            ("path".to_owned(), Value::String(display)),
            ("created".to_owned(), Value::Bool(created)),
            (
                "workspacePurpose".to_owned(),
                Value::String("conversation".to_owned()),
            ),
        ]))
    }

    fn create_scratch_workspace_sync(&self, name: &str) -> Result<Value, Error> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(plain_error("Workspace name is required."));
        }
        if trimmed.contains('/') || trimmed.contains('\\') {
            return Err(plain_error(
                "Workspace name cannot contain path separators.",
            ));
        }
        if trimmed == "." || trimmed == ".." || trimmed.contains('\0') {
            return Err(plain_error(
                "Workspace name cannot be a relative directory reference.",
            ));
        }
        let workspace_path = self
            .inner
            .home_dir
            .join(SCRATCH_WORKSPACE_ROOT_NAME)
            .join(trimmed);
        let display = path_to_string(&workspace_path);
        fs::create_dir_all(&workspace_path).map_err(|error| io_error(&error, "mkdir", &display))?;
        let metadata =
            fs::metadata(&workspace_path).map_err(|error| io_error(&error, "stat", &display))?;
        if !metadata.is_dir() {
            return Err(plain_error(format!(
                "Workspace path is not a directory: {display}"
            )));
        }
        Ok(Value::Object(vec![(
            "path".to_owned(),
            Value::String(display),
        )]))
    }

    fn read_text_file_sync(
        &self,
        path: &str,
        offset_value: Option<&Value>,
        length_value: Option<&Value>,
    ) -> Result<Value, Error> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
        if !metadata.is_file() {
            return Err(plain_error(format!("Path is not a file: {path}")));
        }
        let total_bytes = metadata.len();
        let offset = optional_nonneg_u64(offset_value);
        if offset >= total_bytes {
            return Ok(Value::Object(vec![
                ("path".to_owned(), Value::String(path.to_owned())),
                ("content".to_owned(), Value::String(String::new())),
                ("offset".to_owned(), value_from_u64(offset)),
                ("bytesRead".to_owned(), Value::Int(0)),
                ("totalBytes".to_owned(), value_from_u64(total_bytes)),
                ("truncated".to_owned(), Value::Bool(false)),
                ("isBinary".to_owned(), Value::Bool(false)),
            ]));
        }
        let target_length =
            clamped_length(length_value, DEFAULT_TEXT_READ_BYTES, MAX_TEXT_READ_BYTES);
        let remaining = total_bytes - offset;
        let read_length = target_length.min(remaining);
        let (chunk, _) = read_file_slice(path, offset, read_length)
            .map_err(|error| io_error(&error, "read", path))?;
        let bytes_read = chunk.len() as u64;
        let is_binary = is_probably_binary(&chunk);
        let content = if is_binary {
            String::new()
        } else {
            String::from_utf8_lossy(&chunk).into_owned()
        };
        Ok(Value::Object(vec![
            ("path".to_owned(), Value::String(path.to_owned())),
            ("content".to_owned(), Value::String(content)),
            ("offset".to_owned(), value_from_u64(offset)),
            ("bytesRead".to_owned(), value_from_u64(bytes_read)),
            ("totalBytes".to_owned(), value_from_u64(total_bytes)),
            (
                "truncated".to_owned(),
                Value::Bool(offset.saturating_add(bytes_read) < total_bytes),
            ),
            ("isBinary".to_owned(), Value::Bool(is_binary)),
        ]))
    }

    fn read_file_range_sync(
        &self,
        path: &str,
        offset_value: Option<&Value>,
        length_value: Option<&Value>,
    ) -> Result<Value, Error> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
        if !metadata.is_file() {
            return Err(plain_error(format!("Path is not a file: {path}")));
        }
        let total_bytes = metadata.len();
        let offset = optional_nonneg_u64(offset_value);
        if offset >= total_bytes {
            return Ok(Value::Buffer(Vec::new()));
        }
        let target_length = clamped_length(
            length_value,
            DEFAULT_BINARY_READ_BYTES,
            MAX_BINARY_READ_BYTES,
        );
        let read_length = target_length.min(total_bytes - offset);
        let (bytes, _) = read_file_slice(path, offset, read_length)
            .map_err(|error| io_error(&error, "read", path))?;
        // Top-level Uint8Array must remain a raw Buffer value on the wire; wrapping
        // it in an object would degrade to JSON + base64.
        Ok(Value::Buffer(bytes))
    }

    fn read_media_preview_sync(
        &self,
        path: &str,
        max_bytes: Option<&Value>,
    ) -> Result<Value, Error> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
        if !metadata.is_file() {
            return Err(plain_error(format!("Path is not a file: {path}")));
        }
        let max_bytes = clamped_length(
            max_bytes,
            DEFAULT_MEDIA_PREVIEW_BYTES,
            MAX_MEDIA_PREVIEW_BYTES,
        );
        if metadata.len() > max_bytes {
            return Err(plain_error(format!("File is too large to preview: {path}")));
        }
        let content = fs::read(path).map_err(|error| io_error(&error, "open", path))?;
        Ok(Value::Object(vec![
            ("path".to_owned(), Value::String(path.to_owned())),
            (
                "mediaType".to_owned(),
                Value::String(infer_media_type_from_path(path)),
            ),
            (
                "dataBase64".to_owned(),
                Value::String(BASE64_STANDARD.encode(content)),
            ),
            ("totalBytes".to_owned(), value_from_u64(metadata.len())),
        ]))
    }

    fn read_binary_preview_sync(
        &self,
        path: &str,
        max_bytes: Option<&Value>,
    ) -> Result<Value, Error> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, "stat", path))?;
        if !metadata.is_file() {
            return Err(plain_error(format!("Path is not a file: {path}")));
        }
        let max_bytes = clamped_length(
            max_bytes,
            DEFAULT_BINARY_PREVIEW_BYTES,
            MAX_BINARY_PREVIEW_BYTES,
        );
        if metadata.len() > max_bytes {
            return Err(plain_error(format!("File is too large to preview: {path}")));
        }
        let content = fs::read(path).map_err(|error| io_error(&error, "open", path))?;
        Ok(Value::Object(vec![
            ("path".to_owned(), Value::String(path.to_owned())),
            (
                "dataBase64".to_owned(),
                Value::String(BASE64_STANDARD.encode(content)),
            ),
            ("totalBytes".to_owned(), value_from_u64(metadata.len())),
        ]))
    }

    fn search_workspace_files_sync(
        &self,
        root_path: &str,
        workspace_identity: Option<&str>,
        query: &str,
        requested_limit: Option<&Value>,
        refresh: bool,
    ) -> Result<Value, Error> {
        let limit_f64 = match requested_limit {
            None | Some(Value::Undefined) | Some(Value::Null) => {
                WORKSPACE_FILE_SEARCH_DISPLAY_CAP as f64
            }
            Some(value) => match crate::util::value_as_finite_f64(value) {
                Some(number) => number,
                None => return Err(plain_error("Invalid workspace file search query or limit")),
            },
        };
        let limit = (limit_f64.trunc().max(0.0) as usize).min(WORKSPACE_FILE_SEARCH_DISPLAY_CAP);
        if limit == 0 {
            return Ok(Value::Array(Vec::new()));
        }
        let packed = self.ensure_workspace_file_index(root_path, workspace_identity, refresh)?;
        let entries = unpack_workspace_file_entries(&packed, root_path);
        let candidates: Vec<WorkspaceFileSearchCandidate> = entries
            .into_iter()
            .map(|entry| {
                WorkspaceFileSearchCandidate::new(
                    entry.name,
                    entry.path,
                    entry.relative_path,
                    entry.is_directory,
                )
            })
            .collect();
        let matches = filter_workspace_file_search_candidates(&candidates, query, limit);
        Ok(Value::Array(
            matches
                .into_iter()
                .map(|candidate| {
                    Value::Object(vec![
                        ("name".to_owned(), Value::String(candidate.name)),
                        ("path".to_owned(), Value::String(candidate.path)),
                        (
                            "relativePath".to_owned(),
                            Value::String(candidate.relative_path),
                        ),
                        (
                            "type".to_owned(),
                            Value::String(if candidate.is_directory {
                                "directory".to_owned()
                            } else {
                                "file".to_owned()
                            }),
                        ),
                    ])
                })
                .collect(),
        ))
    }

    fn list_workspace_files_length_sync(&self, root_path: &str) -> Result<Value, Error> {
        let packed = self.ensure_workspace_file_index(root_path, None, false)?;
        Ok(value_from_usize(utf16_len(&packed)))
    }

    fn list_workspace_files_range_sync(
        &self,
        root_path: &str,
        offset_value: Option<&Value>,
        length_value: Option<&Value>,
    ) -> Result<Value, Error> {
        let packed = self.ensure_workspace_file_index(root_path, None, false)?;
        let offset = optional_nonneg_u64(offset_value);
        let total = utf16_len(&packed) as u64;
        if offset >= total {
            return Ok(Value::String(String::new()));
        }
        let length = optional_nonneg_u64(length_value);
        Ok(Value::String(utf16_slice(
            &packed,
            offset as usize,
            length.min(usize::MAX as u64) as usize,
        )))
    }

    fn read_design_source_sync(&self, path: &str) -> Result<Value, Error> {
        let content = read_design_source(path)?;
        Ok(Value::Object(vec![(
            "content".to_owned(),
            Value::String(content),
        )]))
    }

    async fn write_design_source(
        &self,
        path: &str,
        expected_content: &str,
        content: &str,
    ) -> Result<Value, Error> {
        let (key, lock) = design_source_lock(path);
        let guard = lock.lock().await;
        let result = (|| -> Result<Value, Error> {
            if read_design_source(path)? != expected_content {
                return Ok(Value::Object(vec![(
                    "written".to_owned(),
                    Value::Bool(false),
                )]));
            }
            fs::write(path, content.as_bytes()).map_err(|error| io_error(&error, "open", path))?;
            Ok(Value::Object(vec![(
                "written".to_owned(),
                Value::Bool(true),
            )]))
        })();
        drop(guard);
        release_design_source_lock(&key, &lock);
        result
    }

    /// Dispatches one RPC method call.
    pub async fn dispatch(&self, command: &str, arg: Value) -> Result<Value, Error> {
        let args = call_args(&arg)?;
        match command {
            "readdir" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                let include_hidden =
                    optional_bool_field(params, "includeHidden", command)?.unwrap_or(false);
                self.readdir_sync(&path, include_hidden)
            }
            "stat" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                self.stat_sync(&path)
            }
            "checkFilesExist" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let raw_paths = require_array_field(params, "paths", command)?;
                let mut paths = Vec::with_capacity(raw_paths.len());
                for item in raw_paths {
                    match item {
                        Value::String(text) => paths.push(text.clone()),
                        _ => {
                            return Err(invalid_params(
                                command,
                                "field 'paths' must contain only strings",
                            ));
                        }
                    }
                }
                self.check_files_exist_sync(&paths)
            }
            "resolvePath" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                self.resolve_path_sync(&path)
            }
            "createDefaultWorkspace" => self.create_default_workspace_sync(),
            "ensureConversationWorkspace" => self.ensure_conversation_workspace_sync(),
            "createScratchWorkspace" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let name = require_string_field(params, "name", command)?;
                self.create_scratch_workspace_sync(&name)
            }
            "readTextFile" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                self.read_text_file_sync(&path, params.get("offset"), params.get("length"))
            }
            "readFileRange" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                if !matches!(params.get("offset"), Some(Value::Int(_) | Value::Float(_))) {
                    return Err(invalid_params(
                        command,
                        "field 'offset' must be a finite number",
                    ));
                }
                if !matches!(params.get("length"), Some(Value::Int(_) | Value::Float(_))) {
                    return Err(invalid_params(
                        command,
                        "field 'length' must be a finite number",
                    ));
                }
                self.read_file_range_sync(&path, params.get("offset"), params.get("length"))
            }
            "readMediaPreview" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                self.read_media_preview_sync(&path, params.get("maxBytes"))
            }
            "readBinaryPreview" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                self.read_binary_preview_sync(&path, params.get("maxBytes"))
            }
            "searchWorkspaceFiles" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let root_path = require_string_field(params, "rootPath", command)?;
                let workspace_identity =
                    optional_string_field(params, "workspaceIdentity", command)?;
                let query = require_string_field(params, "query", command)?;
                let refresh = optional_bool_field(params, "refresh", command)?.unwrap_or(false);
                self.search_workspace_files_sync(
                    &root_path,
                    workspace_identity.as_deref(),
                    &query,
                    params.get("limit"),
                    refresh,
                )
            }
            "listWorkspaceFilesLength" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let root_path = require_string_field(params, "rootPath", command)?;
                self.list_workspace_files_length_sync(&root_path)
            }
            "listWorkspaceFilesRange" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let root_path = require_string_field(params, "rootPath", command)?;
                self.list_workspace_files_range_sync(
                    &root_path,
                    params.get("offset"),
                    params.get("length"),
                )
            }
            "readWorkspaceFileSearchIgnore" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let root_path = require_string_field(params, "rootPath", command)?;
                let result = read_workspace_file_search_ignore(&root_path)?;
                Ok(Value::Object(vec![
                    ("content".to_owned(), Value::String(result.content)),
                    (
                        "source".to_owned(),
                        Value::String(result.source.as_str().to_owned()),
                    ),
                ]))
            }
            "applyWorkspaceFileSearchIgnoreTransform" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let root_path = require_string_field(params, "rootPath", command)?;
                let transform_raw = require_string_field(params, "transform", command)?;
                let transform = WorkspaceFileSearchIgnoreTransform::parse(&transform_raw)?;
                let content = transform_workspace_file_search_ignore(&root_path, transform)?;
                Ok(Value::Object(vec![(
                    "content".to_owned(),
                    Value::String(content),
                )]))
            }
            "writeWorkspaceFileSearchIgnore" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let root_path = require_string_field(params, "rootPath", command)?;
                let content = require_string_field(params, "content", command)?;
                write_workspace_file_search_ignore(&root_path, &content)?;
                Ok(Value::Undefined)
            }
            "readDesignSourceFile" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                self.read_design_source_sync(&path)
            }
            "writeDesignSourceFile" => {
                let params = require_object(require_arg(args, command)?, command)?;
                let path = require_string_field(params, "path", command)?;
                let expected_content = require_string_field(params, "expectedContent", command)?;
                let content = require_string_field(params, "content", command)?;
                self.write_design_source(&path, &expected_content, &content)
                    .await
            }
            other => Err(plain_error(format!("Method not found: {other}"))),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for FileService {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move { self.dispatch(&command, arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: witcode_rpc::EventListener,
    ) -> Result<witcode_rpc::Subscription, Error> {
        Err(plain_error(format!("Event not found: {event}")))
    }
}

/// Registers the `file` channel on a [`witcode_rpc::ChannelServer`].
pub fn register_file_service<C: Send + Sync + 'static>(
    server: &witcode_rpc::ChannelServer<C>,
    service: Arc<FileService>,
) {
    server.register_channel(service_channels::FILE, service);
}
