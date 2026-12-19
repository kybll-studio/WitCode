//! Production SettingsAttachmentTransport backed by an isolated, quota-bounded local store.
//!
//! Each opened attachment owns a private directory created directly under the configured
//! attachments root. Directories and files are created with private permissions where the
//! platform supports it, paths are derived only from generated attachment ids, every existing
//! path component is checked for symlinks before use, and writes are atomic (create-new temp
//! file + rename) with a cleanup guard so failed writes never leave temp files behind.
//! Releasing an attachment removes its directory; dropping the transport cleans up any
//! attachments that were not explicitly released.
//!
//! On Unix, an automatically created attachments root and each attachment directory use mode
//! 0700 and files use mode 0600. Platforms without a portable mode API rely on the host app data
//! directory ACLs; a pre-existing configured root is trusted as granted by the host. Cleanup
//! failures during setup rollback are logged and queued for retry on later opens / Drop.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::Value as Json;
use witcode_remote::codes::{REMOTE_PERMISSION_DENIED, REMOTE_SPACE_INSUFFICIENT};
use witcode_remote::{BoxFuture, ServiceError, ServiceResult};

use crate::manager::SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE;
use crate::transport::{
    SettingsAttachmentTransport, SourceSettingsAttachmentHandle, TransportBackend,
    TransportConnection,
};

/// File containing the attachment settings JSON document.
pub const SETTINGS_FILE_NAME: &str = "settings.json";
/// File containing the attachment metadata JSON document.
pub const METADATA_FILE_NAME: &str = "attachment.json";

const DEFAULT_MAX_ACTIVE_ATTACHMENTS: usize = 16;
const DEFAULT_MAX_ATTACHMENTS_PER_SOURCE: usize = 4;
const DEFAULT_MAX_SETTINGS_BYTES: usize = 256 * 1024;
const MAX_ATTACHMENT_ID_CHARS: usize = 128;
const MAX_SOURCE_ID_CHARS: usize = 256;
const MAX_TRANSPORT_HANDLE_CHARS: usize = 512;
const MAX_METADATA_BYTES: usize = 4096;
const MAX_CLEANUP_ENTRIES: usize = 64;

static NEXT_SETTINGS_TRANSPORT_ID: AtomicU64 = AtomicU64::new(1);

/// Quota limits enforced by ProductionSettingsAttachmentTransport.
#[derive(Debug, Clone, Copy)]
pub struct SettingsAttachmentLimits {
    pub max_active: usize,
    pub max_per_source: usize,
    pub max_settings_bytes: usize,
}

impl Default for SettingsAttachmentLimits {
    fn default() -> Self {
        Self {
            max_active: DEFAULT_MAX_ACTIVE_ATTACHMENTS,
            max_per_source: DEFAULT_MAX_ATTACHMENTS_PER_SOURCE,
            max_settings_bytes: DEFAULT_MAX_SETTINGS_BYTES,
        }
    }
}

struct AttachmentRecord {
    source_server_id: String,
    canonical_root: PathBuf,
    dir: PathBuf,
}

struct Inner {
    instance: u64,
    next_seq: u64,
    next_temp_seq: u64,
    active: HashMap<String, AttachmentRecord>,
    per_source: HashMap<String, usize>,
    /// Directories left behind when setup rollback cleanup failed; retried on open and Drop.
    pending_cleanup: Vec<(String, AttachmentRecord)>,
}

/// Production SettingsAttachmentTransport with strict lifecycle, quota and path checks.
pub struct ProductionSettingsAttachmentTransport {
    root: PathBuf,
    limits: SettingsAttachmentLimits,
    inner: Mutex<Inner>,
}

impl ProductionSettingsAttachmentTransport {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            limits: SettingsAttachmentLimits::default(),
            inner: Mutex::new(Inner {
                instance: NEXT_SETTINGS_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed),
                next_seq: 0,
                next_temp_seq: 0,
                active: HashMap::new(),
                per_source: HashMap::new(),
                pending_cleanup: Vec::new(),
            }),
        }
    }

    pub fn with_limits(mut self, limits: SettingsAttachmentLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn active_count(&self) -> usize {
        self.lock_inner().active.len()
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn validate_attachment_id(attachment_id: &str) -> ServiceResult<()> {
        if attachment_id.is_empty()
            || attachment_id.len() > MAX_ATTACHMENT_ID_CHARS
            || !attachment_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(attachment_error(
                "Invalid source settings attachment id",
                REMOTE_PERMISSION_DENIED,
                false,
            ));
        }
        Ok(())
    }

    /// Reads the attachment settings document. Returns Ok(None) when the attachment exists but
    /// has no settings file yet.
    pub fn read_settings(&self, attachment_id: &str) -> ServiceResult<Option<Vec<u8>>> {
        Self::validate_attachment_id(attachment_id)?;
        let inner = self.lock_inner();
        let record = inner
            .active
            .get(attachment_id)
            .ok_or_else(missing_attachment_error)?;
        let canonical_dir = verify_attachment_dir(&record.canonical_root, &record.dir)?;
        let target = canonical_dir.join(SETTINGS_FILE_NAME);
        match fs::symlink_metadata(&target) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(attachment_error(
                        "Settings attachment file is not a regular file",
                        REMOTE_PERMISSION_DENIED,
                        false,
                    ));
                }
                if metadata.len() > self.limits.max_settings_bytes as u64 {
                    return Err(attachment_error(
                        "Settings attachment content exceeds the size limit",
                        REMOTE_SPACE_INSUFFICIENT,
                        false,
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(attachment_io_error(
                    "Unable to inspect settings attachment",
                    &error,
                ))
            }
        }
        let file = File::open(&target)
            .map_err(|error| attachment_io_error("Unable to open settings attachment", &error))?;
        let mut bytes = Vec::new();
        let limit = self.limits.max_settings_bytes as u64 + 1;
        file.take(limit)
            .read_to_end(&mut bytes)
            .map_err(|error| attachment_io_error("Unable to read settings attachment", &error))?;
        if bytes.len() > self.limits.max_settings_bytes {
            return Err(attachment_error(
                "Settings attachment content exceeds the size limit",
                REMOTE_SPACE_INSUFFICIENT,
                false,
            ));
        }
        Ok(Some(bytes))
    }

    /// Atomically replaces the attachment settings document with a bounded JSON object.
    pub fn write_settings(&self, attachment_id: &str, content: &[u8]) -> ServiceResult<()> {
        Self::validate_attachment_id(attachment_id)?;
        if content.len() > self.limits.max_settings_bytes {
            return Err(attachment_error(
                "Settings attachment content exceeds the size limit",
                REMOTE_SPACE_INSUFFICIENT,
                false,
            ));
        }
        let parsed: Json = serde_json::from_slice(content).map_err(|_| {
            attachment_error(
                "Settings attachment content must be valid JSON",
                SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                false,
            )
        })?;
        if !parsed.is_object() {
            return Err(attachment_error(
                "Settings attachment content must be a JSON object",
                SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                false,
            ));
        }
        let mut inner = self.lock_inner();
        let record = inner
            .active
            .get(attachment_id)
            .ok_or_else(missing_attachment_error)?;
        let canonical_root = record.canonical_root.clone();
        let dir = record.dir.clone();
        let temp_seq = inner.next_temp_seq;
        inner.next_temp_seq = inner.next_temp_seq.wrapping_add(1);
        write_settings_atomically(&canonical_root, &dir, content, temp_seq)
    }

    fn open_sync(
        &self,
        source_server_id: &str,
        connection: &TransportConnection,
    ) -> ServiceResult<Option<SourceSettingsAttachmentHandle>> {
        let source = source_server_id.trim();
        if source.is_empty()
            || source.chars().count() > MAX_SOURCE_ID_CHARS
            || source.chars().any(char::is_control)
        {
            return Err(attachment_error(
                "Invalid sourceServerId for settings attachment",
                SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                false,
            ));
        }
        if connection.transport_handle.trim().is_empty()
            || connection.transport_handle.chars().count() > MAX_TRANSPORT_HANDLE_CHARS
            || connection.transport_handle.chars().any(char::is_control)
        {
            return Err(attachment_error(
                "Invalid transport connection for settings attachment",
                SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                false,
            ));
        }

        let mut inner = self.lock_inner();
        retry_pending_cleanup(&mut inner);
        if inner.active.len() >= self.limits.max_active {
            return Err(attachment_error(
                "Too many active source settings attachments",
                SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                true,
            ));
        }
        let source_count = inner.per_source.get(source).copied().unwrap_or(0);
        if source_count >= self.limits.max_per_source {
            return Err(attachment_error(
                "Too many active source settings attachments for this Source Server",
                SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                true,
            ));
        }
        let canonical_root = ensure_private_root(&self.root)?;
        inner.next_seq = inner.next_seq.wrapping_add(1);
        let attachment_id = format!(
            "settings-{}-{}-{}",
            std::process::id(),
            inner.instance,
            inner.next_seq
        );
        Self::validate_attachment_id(&attachment_id)?;
        if inner.active.contains_key(&attachment_id) {
            return Err(attachment_error(
                "Failed to allocate a unique settings attachment id",
                SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                true,
            ));
        }
        let dir = canonical_root.join(&attachment_id);
        if dir.parent() != Some(canonical_root.as_path()) {
            return Err(attachment_error(
                "Settings attachment directory escapes the configured root",
                REMOTE_PERMISSION_DENIED,
                false,
            ));
        }
        match fs::symlink_metadata(&dir) {
            Ok(_) => {
                return Err(attachment_error(
                    "Settings attachment directory already exists",
                    REMOTE_PERMISSION_DENIED,
                    false,
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(attachment_io_error(
                    "Unable to inspect settings attachment directory",
                    &error,
                ))
            }
        }
        create_private_dir(&dir).map_err(|error| {
            attachment_io_error("Unable to create settings attachment directory", &error)
        })?;
        let setup = (|| {
            let metadata = serde_json::json!({
                "schemaVersion": 1,
                "attachmentId": attachment_id,
                "sourceServerId": source,
                "scope": "source-settings",
                "hasWorkspace": false,
                "backend": match connection.backend {
                    TransportBackend::SourceServer => "source-server",
                    TransportBackend::ServerEndpoint => "server-endpoint",
                },
                "createdAt": crate::time::system_now_ms(),
            });
            let metadata_bytes = serde_json::to_vec(&metadata).map_err(|_| {
                attachment_error(
                    "Unable to serialize settings attachment metadata",
                    SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                    false,
                )
            })?;
            if metadata_bytes.len() > MAX_METADATA_BYTES {
                return Err(attachment_error(
                    "Settings attachment metadata exceeds the size limit",
                    REMOTE_SPACE_INSUFFICIENT,
                    false,
                ));
            }
            write_new_private_file(&dir.join(METADATA_FILE_NAME), &metadata_bytes).map_err(
                |error| attachment_io_error("Unable to write settings attachment metadata", &error),
            )?;
            write_settings_atomically(&canonical_root, &dir, b"{}", 0)
        })();
        if let Err(error) = setup {
            rollback_failed_attachment(&mut inner, &attachment_id, source, &canonical_root, &dir);
            return Err(error);
        }
        inner.active.insert(
            attachment_id.clone(),
            AttachmentRecord {
                source_server_id: source.to_owned(),
                canonical_root,
                dir,
            },
        );
        *inner.per_source.entry(source.to_owned()).or_insert(0) += 1;
        Ok(Some(SourceSettingsAttachmentHandle { attachment_id }))
    }

    fn release_sync(&self, handle: &SourceSettingsAttachmentHandle) -> ServiceResult<()> {
        let attachment_id = handle.attachment_id.as_str();
        if Self::validate_attachment_id(attachment_id).is_err() {
            return Ok(());
        }
        let mut inner = self.lock_inner();
        let Some(record) = inner.active.remove(attachment_id) else {
            return Ok(());
        };
        if let Some(count) = inner.per_source.get_mut(&record.source_server_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                inner.per_source.remove(&record.source_server_id);
            }
        }
        if let Err(error) = remove_attachment_dir(&record.canonical_root, &record.dir) {
            *inner
                .per_source
                .entry(record.source_server_id.clone())
                .or_insert(0) += 1;
            inner.active.insert(attachment_id.to_owned(), record);
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for ProductionSettingsAttachmentTransport {
    fn drop(&mut self) {
        let inner = self
            .inner
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (attachment_id, record) in inner.active.drain() {
            if let Err(error) = remove_attachment_dir(&record.canonical_root, &record.dir) {
                tracing::warn!(
                    "Failed to clean up source settings attachment directory for {attachment_id} ({})",
                    error.code.as_deref().unwrap_or("unknown")
                );
            }
        }
        let pending = std::mem::take(&mut inner.pending_cleanup);
        for (attachment_id, record) in pending {
            if let Err(error) = remove_attachment_dir(&record.canonical_root, &record.dir) {
                tracing::warn!(
                    "Failed to clean up pending source settings attachment directory for {attachment_id} ({})",
                    error.code.as_deref().unwrap_or("unknown")
                );
            }
        }
        inner.per_source.clear();
    }
}

impl SettingsAttachmentTransport for ProductionSettingsAttachmentTransport {
    fn open<'a>(
        &'a self,
        source_server_id: &'a str,
        connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<Option<SourceSettingsAttachmentHandle>>> {
        Box::pin(async move { self.open_sync(source_server_id, connection) })
    }

    fn release<'a>(
        &'a self,
        handle: &'a SourceSettingsAttachmentHandle,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move { self.release_sync(handle) })
    }
}

fn attachment_error(message: &str, code: &str, retryable: bool) -> ServiceError {
    ServiceError::new(message.to_owned())
        .with_code(code)
        .with_retryable(retryable)
}

fn missing_attachment_error() -> ServiceError {
    attachment_error(
        "Source settings attachment is not active",
        SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
        false,
    )
}

fn io_kind_label(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "not found",
        std::io::ErrorKind::PermissionDenied => "permission denied",
        std::io::ErrorKind::AlreadyExists => "already exists",
        std::io::ErrorKind::InvalidInput => "invalid path",
        std::io::ErrorKind::StorageFull => "storage full",
        _ => "io error",
    }
}

fn attachment_io_error(context: &str, error: &std::io::Error) -> ServiceError {
    attachment_error(
        &format!("{context} ({})", io_kind_label(error)),
        SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
        false,
    )
}

/// Creates the configured attachments root (and missing parents) when absent. On Unix every
/// created directory gets mode 0700; on other platforms no portable private-mode API exists, so
/// the root relies on the host-selected app data directory ACLs. A pre-existing configured root
/// is trusted as granted by the host and is never chmod-ed here.
fn create_private_root(root: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(root)
}

fn rollback_failed_attachment(
    inner: &mut Inner,
    attachment_id: &str,
    source_server_id: &str,
    canonical_root: &Path,
    dir: &Path,
) {
    match remove_attachment_dir(canonical_root, dir) {
        Ok(()) => {}
        Err(error) => {
            tracing::warn!(
                "Failed to clean up unwritten source settings attachment {attachment_id} after setup failure ({}); scheduling retry",
                error.code.as_deref().unwrap_or("unknown")
            );
            inner.pending_cleanup.push((
                attachment_id.to_owned(),
                AttachmentRecord {
                    source_server_id: source_server_id.to_owned(),
                    canonical_root: canonical_root.to_path_buf(),
                    dir: dir.to_path_buf(),
                },
            ));
        }
    }
}

fn retry_pending_cleanup(inner: &mut Inner) {
    let pending = std::mem::take(&mut inner.pending_cleanup);
    for (attachment_id, record) in pending {
        if let Err(error) = remove_attachment_dir(&record.canonical_root, &record.dir) {
            tracing::warn!(
                "Failed to clean up pending source settings attachment {attachment_id} ({}); will retry",
                error.code.as_deref().unwrap_or("unknown")
            );
            inner.pending_cleanup.push((attachment_id, record));
        }
    }
}

fn ensure_private_root(root: &Path) -> ServiceResult<PathBuf> {
    if root.as_os_str().is_empty()
        || !root.is_absolute()
        || root
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(attachment_error(
            "Settings attachment root must be an absolute normalized path",
            REMOTE_PERMISSION_DENIED,
            false,
        ));
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(attachment_error(
                    "Settings attachment root must not be a symlink",
                    REMOTE_PERMISSION_DENIED,
                    false,
                ));
            }
            if !metadata.is_dir() {
                return Err(attachment_error(
                    "Settings attachment root is not a directory",
                    SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
                    false,
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_root(root).map_err(|error| {
                attachment_io_error("Unable to create settings attachment root", &error)
            })?;
            let metadata = fs::symlink_metadata(root).map_err(|error| {
                attachment_io_error("Unable to inspect settings attachment root", &error)
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(attachment_error(
                    "Settings attachment root is not a regular directory",
                    REMOTE_PERMISSION_DENIED,
                    false,
                ));
            }
        }
        Err(error) => {
            return Err(attachment_io_error(
                "Unable to inspect settings attachment root",
                &error,
            ))
        }
    }
    let canonical = fs::canonicalize(root).map_err(|error| {
        attachment_io_error("Unable to resolve settings attachment root", &error)
    })?;
    Ok(canonical)
}

fn verify_attachment_dir(canonical_root: &Path, dir: &Path) -> ServiceResult<PathBuf> {
    let root_metadata = fs::symlink_metadata(canonical_root)
        .map_err(|error| attachment_io_error("Settings attachment root is unavailable", &error))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(attachment_error(
            "Settings attachment root is not a regular directory",
            REMOTE_PERMISSION_DENIED,
            false,
        ));
    }
    let current_root = fs::canonicalize(canonical_root)
        .map_err(|error| attachment_io_error("Settings attachment root is unavailable", &error))?;
    if current_root != canonical_root {
        return Err(attachment_error(
            "Settings attachment root changed unexpectedly",
            REMOTE_PERMISSION_DENIED,
            false,
        ));
    }
    let dir_metadata = fs::symlink_metadata(dir).map_err(|error| {
        attachment_io_error("Settings attachment directory is unavailable", &error)
    })?;
    if dir_metadata.file_type().is_symlink() || !dir_metadata.is_dir() {
        return Err(attachment_error(
            "Settings attachment directory is not a regular directory",
            REMOTE_PERMISSION_DENIED,
            false,
        ));
    }
    let canonical_dir = fs::canonicalize(dir).map_err(|error| {
        attachment_io_error("Settings attachment directory is unavailable", &error)
    })?;
    if canonical_dir.parent() != Some(canonical_root) {
        return Err(attachment_error(
            "Settings attachment directory escapes the configured root",
            REMOTE_PERMISSION_DENIED,
            false,
        ));
    }
    Ok(canonical_dir)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn open_private_new_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_new_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = open_private_new_file(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

struct PendingTempFile {
    path: PathBuf,
    armed: bool,
}

impl PendingTempFile {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingTempFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn write_settings_atomically(
    canonical_root: &Path,
    dir: &Path,
    content: &[u8],
    temp_seq: u64,
) -> ServiceResult<()> {
    let canonical_dir = verify_attachment_dir(canonical_root, dir)?;
    let target = canonical_dir.join(SETTINGS_FILE_NAME);
    match fs::symlink_metadata(&target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(attachment_error(
                    "Settings attachment file is not a regular file",
                    REMOTE_PERMISSION_DENIED,
                    false,
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(attachment_io_error(
                "Unable to inspect settings attachment file",
                &error,
            ))
        }
    }
    let temp_path = canonical_dir.join(format!(".settings-{temp_seq}.tmp"));
    let mut guard = PendingTempFile::new(temp_path.clone());
    {
        let mut file = open_private_new_file(&temp_path).map_err(|error| {
            attachment_io_error("Unable to create settings attachment temp file", &error)
        })?;
        file.write_all(content).map_err(|error| {
            attachment_io_error("Unable to write settings attachment temp file", &error)
        })?;
        file.sync_all().map_err(|error| {
            attachment_io_error("Unable to flush settings attachment temp file", &error)
        })?;
    }
    match fs::symlink_metadata(&target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(attachment_error(
                    "Settings attachment file is not a regular file",
                    REMOTE_PERMISSION_DENIED,
                    false,
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(attachment_io_error(
                "Unable to inspect settings attachment file",
                &error,
            ))
        }
    }
    fs::rename(&temp_path, &target).map_err(|error| {
        attachment_io_error("Unable to replace settings attachment file", &error)
    })?;
    guard.disarm();
    Ok(())
}

fn remove_attachment_dir(canonical_root: &Path, dir: &Path) -> ServiceResult<()> {
    let root_metadata = match fs::symlink_metadata(canonical_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(attachment_io_error(
                "Settings attachment root is unavailable",
                &error,
            ))
        }
    };
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(attachment_error(
            "Settings attachment root is not a regular directory",
            REMOTE_PERMISSION_DENIED,
            false,
        ));
    }
    match fs::canonicalize(canonical_root) {
        Ok(current) if current == canonical_root => {}
        _ => {
            return Err(attachment_error(
                "Settings attachment root changed unexpectedly",
                REMOTE_PERMISSION_DENIED,
                false,
            ))
        }
    }
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(attachment_io_error(
                "Unable to inspect settings attachment directory",
                &error,
            ))
        }
    };
    if metadata.file_type().is_symlink() {
        remove_symlink(dir)
            .map_err(|error| attachment_io_error("Unable to remove attachment link", &error))?;
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(attachment_error(
            "Settings attachment directory is not a regular directory",
            REMOTE_PERMISSION_DENIED,
            false,
        ));
    }
    let entries = fs::read_dir(dir).map_err(|error| {
        attachment_io_error("Unable to list settings attachment directory", &error)
    })?;
    let mut count = 0usize;
    for entry in entries {
        count += 1;
        if count > MAX_CLEANUP_ENTRIES {
            return Err(attachment_error(
                "Settings attachment directory contains too many entries",
                REMOTE_PERMISSION_DENIED,
                false,
            ));
        }
        let entry = entry.map_err(|error| {
            attachment_io_error(
                "Unable to inspect settings attachment directory entry",
                &error,
            )
        })?;
        let path = entry.path();
        let entry_metadata = fs::symlink_metadata(&path).map_err(|error| {
            attachment_io_error(
                "Unable to inspect settings attachment directory entry",
                &error,
            )
        })?;
        if entry_metadata.file_type().is_symlink() {
            remove_symlink(&path).map_err(|error| {
                attachment_io_error("Unable to remove settings attachment link", &error)
            })?;
        } else if entry_metadata.is_file() {
            fs::remove_file(&path).map_err(|error| {
                attachment_io_error("Unable to remove settings attachment file", &error)
            })?;
        } else {
            return Err(attachment_error(
                "Settings attachment directory contains an unexpected entry",
                REMOTE_PERMISSION_DENIED,
                false,
            ));
        }
    }
    fs::remove_dir(dir).map_err(|error| {
        attachment_io_error("Unable to remove settings attachment directory", &error)
    })?;
    Ok(())
}

fn remove_symlink(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) => match fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(_) => Err(error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ServerCapabilities;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    static NEXT_TEST_ROOT: AtomicU64 = AtomicU64::new(1);

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new() -> Self {
            let id = NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "witcode-remote-host-settings-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp root");
            Self { path }
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn connection() -> TransportConnection {
        TransportConnection {
            transport_handle: "source-server:ssh:source-1".to_owned(),
            backend: TransportBackend::SourceServer,
            source_server_id: Some("source-1".to_owned()),
            profile_id: None,
            resolved_wsl_target: None,
            server_version: Some("4.2.0".to_owned()),
            capabilities: ServerCapabilities::default(),
        }
    }

    fn open(
        transport: &ProductionSettingsAttachmentTransport,
        source: &str,
    ) -> ServiceResult<SourceSettingsAttachmentHandle> {
        let conn = connection();
        let future = transport.open(source, &conn);
        futures_lite_block_on(future)
            .and_then(|handle| handle.ok_or_else(|| ServiceError::new("expected attachment")))
    }

    // Minimal block_on without adding a dependency: all provider futures are immediately ready.
    fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        fn noop(_: *const ()) {}
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut context = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[test]
    fn opens_reads_writes_and_releases_attachment() {
        let temp = TempRoot::new();
        let root = temp.path.join("attachments");
        let transport = ProductionSettingsAttachmentTransport::new(&root);
        let handle = open(&transport, "source-1").unwrap();
        let dir = root.join(&handle.attachment_id);
        assert!(dir.is_dir());
        assert!(dir.join(METADATA_FILE_NAME).is_file());
        assert_eq!(transport.active_count(), 1);

        let initial = transport
            .read_settings(&handle.attachment_id)
            .unwrap()
            .unwrap();
        assert_eq!(initial, b"{}");

        transport
            .write_settings(&handle.attachment_id, br#"{"theme":"dark"}"#)
            .unwrap();
        let updated = transport
            .read_settings(&handle.attachment_id)
            .unwrap()
            .unwrap();
        assert_eq!(updated, br#"{"theme":"dark"}"#);
        // No temp files are left behind after a successful write.
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );

        let release = transport.release(&handle);
        futures_lite_block_on(release).unwrap();
        assert_eq!(transport.active_count(), 0);
        assert!(!dir.exists());
        // Release is idempotent.
        futures_lite_block_on(transport.release(&handle)).unwrap();
        assert_eq!(transport.active_count(), 0);
    }

    #[test]
    fn enforces_quota_and_rejects_invalid_payloads_without_temp_leaks() {
        let temp = TempRoot::new();
        let root = temp.path.join("attachments");
        let transport = ProductionSettingsAttachmentTransport::new(&root).with_limits(
            SettingsAttachmentLimits {
                max_active: 2,
                max_per_source: 1,
                max_settings_bytes: 32,
            },
        );
        let first = open(&transport, "source-1").unwrap();
        let second = open(&transport, "source-2").unwrap();
        let error = match open(&transport, "source-3") {
            Ok(_) => panic!("quota must reject"),
            Err(error) => error,
        };
        assert_eq!(
            error.code.as_deref(),
            Some(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
        );
        assert_eq!(error.retryable, Some(true));

        let dir = root.join(&first.attachment_id);
        let error = transport
            .write_settings(
                &first.attachment_id,
                br#"{"a":"012345678901234567890123456789012345"}"#,
            )
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_SPACE_INSUFFICIENT));
        let error = transport
            .write_settings(&first.attachment_id, b"not-json")
            .unwrap_err();
        assert_eq!(
            error.code.as_deref(),
            Some(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
        );
        // Original content is preserved and no temp file leaked.
        assert_eq!(
            transport
                .read_settings(&first.attachment_id)
                .unwrap()
                .unwrap(),
            b"{}"
        );
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );

        futures_lite_block_on(transport.release(&first)).unwrap();
        futures_lite_block_on(transport.release(&second)).unwrap();
    }

    #[test]
    fn rejects_traversal_ids_and_symlink_tampering_fail_closed() {
        let temp = TempRoot::new();
        let root = temp.path.join("attachments");
        let transport = ProductionSettingsAttachmentTransport::new(&root);
        let handle = open(&transport, "source-1").unwrap();
        for invalid in ["../evil", "a/b", "a\\b", "", "settings-1/../x"] {
            let error = transport.read_settings(invalid).unwrap_err();
            assert_eq!(error.code.as_deref(), Some(REMOTE_PERMISSION_DENIED));
            assert!(transport.write_settings(invalid, b"{}").is_err());
        }

        let dir = root.join(&handle.attachment_id);
        let outside = temp.path.join("outside.txt");
        fs::write(&outside, b"outside-secret").unwrap();
        let settings_path = dir.join(SETTINGS_FILE_NAME);
        let _ = fs::remove_file(&settings_path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside, &settings_path).unwrap();
            let error = transport.read_settings(&handle.attachment_id).unwrap_err();
            assert_eq!(error.code.as_deref(), Some(REMOTE_PERMISSION_DENIED));
            let error = transport
                .write_settings(&handle.attachment_id, br#"{"x":1}"#)
                .unwrap_err();
            assert_eq!(error.code.as_deref(), Some(REMOTE_PERMISSION_DENIED));
            // Releasing removes the symlink itself, never the outside target.
            futures_lite_block_on(transport.release(&handle)).unwrap();
            assert_eq!(fs::read(&outside).unwrap(), b"outside-secret");
            assert!(!dir.exists());
            assert!(!outside.symlink_metadata().unwrap().file_type().is_symlink());
        }
        #[cfg(not(unix))]
        {
            // On platforms without easy unprivileged symlink creation, verify missing-file read
            // behavior and cleanup instead.
            assert!(transport
                .read_settings(&handle.attachment_id)
                .unwrap()
                .is_none());
            futures_lite_block_on(transport.release(&handle)).unwrap();
            assert!(!dir.exists());
        }
        assert!(transport.read_settings(&handle.attachment_id).is_err());
    }

    #[test]
    fn rejects_invalid_source_and_connection_and_non_directory_root() {
        let temp = TempRoot::new();
        let file_root = temp.path.join("file-root");
        fs::write(&file_root, b"not a directory").unwrap();
        let transport = ProductionSettingsAttachmentTransport::new(&file_root);
        let error = open(&transport, "source-1").unwrap_err();
        assert_eq!(
            error.code.as_deref(),
            Some(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
        );

        let root = temp.path.join("attachments");
        let transport = ProductionSettingsAttachmentTransport::new(&root);
        for invalid in ["", "  ", "bad\nsource"] {
            let error = open(&transport, invalid).unwrap_err();
            assert_eq!(
                error.code.as_deref(),
                Some(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
            );
        }
        let mut conn = connection();
        conn.transport_handle = "bad\nhandle".to_owned();
        let error = futures_lite_block_on(transport.open("source-1", &conn)).unwrap_err();
        assert_eq!(
            error.code.as_deref(),
            Some(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
        );
        assert_eq!(transport.active_count(), 0);
        assert!(!root.exists());
    }

    #[test]
    fn drop_cleans_up_unreleased_attachments() {
        let temp = TempRoot::new();
        let root = temp.path.join("attachments");
        let transport = Arc::new(ProductionSettingsAttachmentTransport::new(&root));
        let handle = {
            let conn = connection();
            futures_lite_block_on(transport.open("source-1", &conn))
                .unwrap()
                .expect("handle")
        };
        let dir = root.join(&handle.attachment_id);
        assert!(dir.is_dir());
        transport
            .write_settings(&handle.attachment_id, br#"{"persisted":true}"#)
            .unwrap();
        drop(transport);
        assert!(!dir.exists());
        assert!(root.is_dir());
        let entries = fs::read_dir(&root).unwrap().count();
        assert_eq!(entries, 0);
    }

    #[test]
    fn per_source_quota_is_independent() {
        let temp = TempRoot::new();
        let root = temp.path.join("attachments");
        let transport = ProductionSettingsAttachmentTransport::new(&root).with_limits(
            SettingsAttachmentLimits {
                max_active: 4,
                max_per_source: 1,
                max_settings_bytes: 64,
            },
        );
        let first = open(&transport, "source-1").unwrap();
        let error = open(&transport, "source-1").unwrap_err();
        assert_eq!(
            error.code.as_deref(),
            Some(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
        );
        let second = open(&transport, "source-2").unwrap();
        futures_lite_block_on(transport.release(&first)).unwrap();
        let third = open(&transport, "source-1").unwrap();
        futures_lite_block_on(transport.release(&second)).unwrap();
        futures_lite_block_on(transport.release(&third)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn creates_private_root_and_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempRoot::new();
        let root = temp.path.join("nested").join("attachments");
        let transport = ProductionSettingsAttachmentTransport::new(&root);
        let handle = open(&transport, "source-1").unwrap();

        let root_mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700, "root mode {root_mode:o}");
        let parent_mode = fs::metadata(temp.path.join("nested"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700, "parent mode {parent_mode:o}");
        let dir = root.join(&handle.attachment_id);
        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "attachment dir mode {dir_mode:o}");
        let metadata_mode = fs::metadata(dir.join(METADATA_FILE_NAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(metadata_mode, 0o600, "metadata file mode {metadata_mode:o}");
        let settings_mode = fs::metadata(dir.join(SETTINGS_FILE_NAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(settings_mode, 0o600, "settings file mode {settings_mode:o}");
        futures_lite_block_on(transport.release(&handle)).unwrap();
    }

    #[test]
    fn setup_rollback_cleanup_failure_is_retried_on_next_open() {
        let temp = TempRoot::new();
        let root = temp.path.join("attachments");
        let transport = ProductionSettingsAttachmentTransport::new(&root);
        let canonical_root = ensure_private_root(&root).unwrap();
        let failed_dir = canonical_root.join("settings-failed-1");
        fs::create_dir(&failed_dir).unwrap();
        // An unexpected nested directory makes remove_attachment_dir fail closed.
        fs::create_dir(failed_dir.join("blocker")).unwrap();

        {
            let mut inner = transport.lock_inner();
            rollback_failed_attachment(
                &mut inner,
                "settings-failed-1",
                "source-2",
                &canonical_root,
                &failed_dir,
            );
            assert_eq!(inner.pending_cleanup.len(), 1);
            assert!(failed_dir.is_dir());
        }

        // While still blocked, another open keeps the queued cleanup and succeeds.
        let first = open(&transport, "source-2").unwrap();
        assert!(failed_dir.is_dir());
        assert_eq!(transport.lock_inner().pending_cleanup.len(), 1);

        // Once the blocker is gone, the next open retries and removes the directory.
        fs::remove_dir(failed_dir.join("blocker")).unwrap();
        let second = open(&transport, "source-1").unwrap();
        assert!(!failed_dir.exists());
        assert!(transport.lock_inner().pending_cleanup.is_empty());

        futures_lite_block_on(transport.release(&first)).unwrap();
        futures_lite_block_on(transport.release(&second)).unwrap();
    }

    #[test]
    fn drop_retries_pending_cleanup() {
        let temp = TempRoot::new();
        let root = temp.path.join("attachments");
        let canonical_root = ensure_private_root(&root).unwrap();
        let failed_dir = canonical_root.join("settings-failed-drop");
        fs::create_dir(&failed_dir).unwrap();
        fs::create_dir(failed_dir.join("blocker")).unwrap();
        {
            let transport = ProductionSettingsAttachmentTransport::new(&root);
            {
                let mut inner = transport.lock_inner();
                rollback_failed_attachment(
                    &mut inner,
                    "settings-failed-drop",
                    "source-1",
                    &canonical_root,
                    &failed_dir,
                );
                assert_eq!(inner.pending_cleanup.len(), 1);
            }
            fs::remove_dir(failed_dir.join("blocker")).unwrap();
        }
        assert!(!failed_dir.exists());
    }
}
