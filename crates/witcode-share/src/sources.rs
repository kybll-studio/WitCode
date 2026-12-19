//! Injectable data source for conversation rows, artifacts, attachments and
//! imported sessions. The default local source reads the session snapshot
//! database and workspace files through `WitcodePaths`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value as Json};
use tokio::io::AsyncReadExt;
use witcode_session::WitCodeSessionService;
use witcode_storage::paths::WitcodePaths;

use crate::error::{ShareError, ShareResult};
use crate::preview_refs::PreviewFileChange;
use crate::rows::ConversationRowsRead;

pub type ShareBoxFuture<'a, T> = Pin<Box<dyn Future<Output = ShareResult<T>> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactStat {
    pub canonical_path: String,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedArtifact {
    pub canonical_path: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRead {
    pub bytes: Vec<u8>,
    pub media_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct AttachmentTarget<'a> {
    pub workspace_path: &'a str,
    pub session_id: &'a str,
    pub row_id: i64,
    pub entity_id: &'a str,
    pub attachment_index: usize,
    pub reference: &'a str,
}

#[derive(Debug, Clone)]
pub struct CreateImportedSessionParams {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub session_id: String,
    pub title: String,
    pub markdown: String,
    pub provenance: Json,
}

pub trait ConversationShareSource: Send + Sync {
    fn load_rows<'a>(
        &'a self,
        workspace_path: &'a str,
        session_id: &'a str,
    ) -> ShareBoxFuture<'a, ConversationRowsRead>;

    fn stat_artifact<'a>(
        &'a self,
        workspace_path: &'a str,
        reference: &'a str,
    ) -> ShareBoxFuture<'a, ArtifactStat>;

    fn read_artifact<'a>(
        &'a self,
        workspace_path: &'a str,
        reference: &'a str,
        max_bytes: i64,
    ) -> ShareBoxFuture<'a, MaterializedArtifact>;

    /// Returns the V4 file change items for a turn header. The default local
    /// source has no session RPC bridge and reports no active changes.
    fn file_changes<'a>(
        &'a self,
        workspace_path: &'a str,
        session_id: &'a str,
        row_id: i64,
        entity_id: &'a str,
    ) -> ShareBoxFuture<'a, Vec<PreviewFileChange>>;

    fn stat_attachment<'a>(&'a self, target: AttachmentTarget<'a>) -> ShareBoxFuture<'a, i64>;

    fn read_attachment<'a>(
        &'a self,
        target: AttachmentTarget<'a>,
        max_bytes: i64,
    ) -> ShareBoxFuture<'a, AttachmentRead>;

    fn create_imported_session(
        &self,
        params: CreateImportedSessionParams,
    ) -> ShareBoxFuture<'_, SessionSummary>;

    fn list_sessions<'a>(
        &'a self,
        workspace_path: &'a str,
        limit: usize,
    ) -> ShareBoxFuture<'a, Vec<SessionSummary>>;
}

fn io_errno(error: &std::io::Error) -> &'static str {
    if let Some(code) = error.raw_os_error() {
        match code {
            2 => return "ENOENT",
            13 => return "EACCES",
            20 => return "ENOTDIR",
            21 => return "EISDIR",
            28 => return "ENOSPC",
            _ => {}
        }
    }
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::InvalidInput => "ENOTDIR",
        _ => "EIO",
    }
}

fn is_skippable_errno(errno: &str) -> bool {
    matches!(errno, "ENOENT" | "ENOTDIR" | "EISDIR")
}

fn unreadable_artifact_error(message: &str, errno: &str) -> ShareError {
    ShareError::new("invalid_conversation", message)
        .with_reason_code("artifact_read_failed")
        .with_errno(errno)
}

fn has_url_scheme(reference: &str) -> bool {
    let Some(index) = reference.find("://") else {
        return false;
    };
    let scheme = &reference[..index];
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
}

fn is_inside_workspace(workspace: &Path, target: &Path) -> bool {
    target == workspace || target.starts_with(workspace)
}

async fn resolve_artifact_path(
    workspace_path: &str,
    reference: &str,
) -> ShareResult<(PathBuf, PathBuf)> {
    if has_url_scheme(reference) {
        return Err(ShareError::new(
            "unsafe_structure",
            "Conversation artifact source must be a local workspace path",
        ));
    }
    let workspace_real = tokio::fs::canonicalize(workspace_path)
        .await
        .map_err(|error| {
            ShareError::new(
                "invalid_conversation",
                format!(
                    "Conversation workspace cannot be read: {}",
                    io_errno(&error)
                ),
            )
        })?;
    let requested = {
        let path = Path::new(reference);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            Path::new(workspace_path).join(path)
        }
    };
    let artifact_real = tokio::fs::canonicalize(&requested).await.map_err(|error| {
        let errno = io_errno(&error);
        if is_skippable_errno(errno) {
            unreadable_artifact_error("Conversation artifact cannot be read", errno)
        } else {
            ShareError::new(
                "invalid_conversation",
                "Conversation artifact cannot be read",
            )
            .with_errno(errno)
        }
    })?;
    if !is_inside_workspace(&workspace_real, &artifact_real) {
        return Err(ShareError::new(
            "unsafe_structure",
            "Conversation artifact is outside the workspace",
        ));
    }
    Ok((workspace_real, artifact_real))
}

fn attachment_unavailable_error() -> ShareError {
    ShareError::new(
        "invalid_conversation",
        "Conversation input attachment cannot be read",
    )
    .with_reason_code("artifact_read_failed")
    .with_errno("ENOENT")
}

/// Default source backed by the local `WitcodePaths` session database and
/// workspace files.
pub struct LocalConversationShareSource {
    paths: WitcodePaths,
    session_service: Mutex<Option<Arc<WitCodeSessionService>>>,
}

impl LocalConversationShareSource {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            session_service: Mutex::new(None),
        }
    }

    fn session_service(&self) -> Arc<WitCodeSessionService> {
        let mut guard = self
            .session_service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(service) = guard.as_ref() {
            return Arc::clone(service);
        }
        let service = Arc::new(WitCodeSessionService::with_paths(self.paths.clone()));
        *guard = Some(Arc::clone(&service));
        service
    }
}

fn parse_snapshot(snapshot: &Json) -> ShareResult<ConversationRowsRead> {
    let rows = snapshot
        .get("rows")
        .and_then(|rows| rows.get("window"))
        .and_then(Json::as_array)
        .cloned()
        .ok_or_else(|| {
            ShareError::new(
                "invalid_contract",
                "Conversation snapshot is missing its row window",
            )
        })?;
    let revision = snapshot
        .get("revision")
        .and_then(Json::as_i64)
        .ok_or_else(|| {
            ShareError::new(
                "invalid_contract",
                "Conversation snapshot is missing a revision",
            )
        })?;
    let log_epoch = snapshot
        .get("logEpoch")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            ShareError::new(
                "invalid_contract",
                "Conversation snapshot is missing a log epoch",
            )
        })?;
    Ok(ConversationRowsRead {
        rows,
        revision,
        log_epoch,
    })
}

impl ConversationShareSource for LocalConversationShareSource {
    fn load_rows<'a>(
        &'a self,
        _workspace_path: &'a str,
        session_id: &'a str,
    ) -> ShareBoxFuture<'a, ConversationRowsRead> {
        let db_path = self.paths.session_db_path();
        Box::pin(async move {
            let session_id = session_id.to_owned();
            let loaded = tokio::task::spawn_blocking(move || -> ShareResult<Option<String>> {
                if !db_path.exists() {
                    return Ok(None);
                }
                let connection = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .map_err(|error| {
                    ShareError::new(
                        "invalid_conversation",
                        format!("Conversation session store cannot be opened: {error}"),
                    )
                })?;
                let result = connection.query_row(
                    "select v4_snapshot from witcode_session_runtime where session_id = ?1",
                    [session_id.as_str()],
                    |row| row.get::<_, Option<String>>(0),
                );
                match result {
                    Ok(value) => Ok(value),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(ShareError::new(
                        "invalid_conversation",
                        format!("Conversation session snapshot cannot be read: {error}"),
                    )),
                }
            })
            .await
            .map_err(|error| {
                ShareError::new(
                    "invalid_conversation",
                    format!("Conversation session snapshot task failed: {error}"),
                )
            })??;
            let Some(text) = loaded else {
                return Err(ShareError::new(
                    "invalid_conversation",
                    "Conversation session was not found",
                ));
            };
            let snapshot: Json = serde_json::from_str(&text).map_err(|error| {
                ShareError::new(
                    "invalid_contract",
                    format!("Conversation snapshot is not valid JSON: {error}"),
                )
            })?;
            parse_snapshot(&snapshot)
        })
    }

    fn stat_artifact<'a>(
        &'a self,
        workspace_path: &'a str,
        reference: &'a str,
    ) -> ShareBoxFuture<'a, ArtifactStat> {
        Box::pin(async move {
            let (_, artifact_real) = resolve_artifact_path(workspace_path, reference).await?;
            let file = tokio::fs::File::open(&artifact_real)
                .await
                .map_err(|error| {
                    let errno = io_errno(&error);
                    if is_skippable_errno(errno) {
                        unreadable_artifact_error("Conversation artifact cannot be read", errno)
                    } else {
                        ShareError::new(
                            "invalid_conversation",
                            "Conversation artifact cannot be read",
                        )
                        .with_errno(errno)
                    }
                })?;
            let metadata = file.metadata().await.map_err(|error| {
                unreadable_artifact_error("Conversation artifact cannot be read", io_errno(&error))
            })?;
            if !metadata.is_file() {
                return Err(unreadable_artifact_error(
                    "Conversation artifact source is not a file",
                    "ENOTDIR",
                ));
            }
            Ok(ArtifactStat {
                canonical_path: artifact_real.to_string_lossy().into_owned(),
                size: metadata.len() as i64,
            })
        })
    }

    fn read_artifact<'a>(
        &'a self,
        workspace_path: &'a str,
        reference: &'a str,
        max_bytes: i64,
    ) -> ShareBoxFuture<'a, MaterializedArtifact> {
        Box::pin(async move {
            if max_bytes <= 0 {
                return Err(ShareError::new(
                    "invalid_contract",
                    "Conversation artifact byte limit is invalid",
                ));
            }
            let (_, artifact_real) = resolve_artifact_path(workspace_path, reference).await?;
            let file = tokio::fs::File::open(&artifact_real)
                .await
                .map_err(|error| {
                    let errno = io_errno(&error);
                    if is_skippable_errno(errno) {
                        unreadable_artifact_error("Conversation artifact cannot be read", errno)
                    } else {
                        ShareError::new(
                            "invalid_conversation",
                            "Conversation artifact cannot be read",
                        )
                        .with_errno(errno)
                    }
                })?;
            let metadata = file.metadata().await.map_err(|error| {
                unreadable_artifact_error("Conversation artifact cannot be read", io_errno(&error))
            })?;
            if !metadata.is_file() {
                return Err(ShareError::new(
                    "invalid_conversation",
                    "Conversation artifact source is not a file",
                ));
            }
            let size = metadata.len();
            if size > max_bytes as u64 {
                let mut diagnostics = std::collections::BTreeMap::new();
                diagnostics.insert("actualBytes".to_owned(), Json::from(size as i64));
                return Err(ShareError::new(
                    "limit_exceeded",
                    "Conversation artifact exceeds the byte limit",
                )
                .with_reason_code("artifact_size_limit")
                .with_diagnostics(diagnostics));
            }
            let mut bytes = Vec::with_capacity(size as usize + 1);
            file.take(size + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|error| {
                    unreadable_artifact_error(
                        "Conversation artifact cannot be read",
                        io_errno(&error),
                    )
                })?;
            if bytes.len() as i64 > max_bytes {
                return Err(ShareError::new(
                    "limit_exceeded",
                    "Conversation artifact exceeds the byte limit",
                )
                .with_reason_code("artifact_size_limit"));
            }
            Ok(MaterializedArtifact {
                canonical_path: artifact_real.to_string_lossy().into_owned(),
                bytes,
            })
        })
    }

    fn file_changes<'a>(
        &'a self,
        _workspace_path: &'a str,
        _session_id: &'a str,
        _row_id: i64,
        _entity_id: &'a str,
    ) -> ShareBoxFuture<'a, Vec<PreviewFileChange>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn stat_attachment<'a>(&'a self, _target: AttachmentTarget<'a>) -> ShareBoxFuture<'a, i64> {
        Box::pin(async { Err(attachment_unavailable_error()) })
    }

    fn read_attachment<'a>(
        &'a self,
        _target: AttachmentTarget<'a>,
        _max_bytes: i64,
    ) -> ShareBoxFuture<'a, AttachmentRead> {
        Box::pin(async { Err(attachment_unavailable_error()) })
    }

    fn create_imported_session(
        &self,
        params: CreateImportedSessionParams,
    ) -> ShareBoxFuture<'_, SessionSummary> {
        let service = self.session_service();
        Box::pin(async move {
            let mut request = json!({
                "workspacePath": params.workspace_path,
                "sessionId": params.session_id,
                "persistence": "immediate",
                "importedHistory": {
                    "source": "sharedContext",
                    "title": params.title,
                    "markdown": params.markdown,
                    "provenance": params.provenance,
                },
            });
            if let Some(identity) = &params.workspace_identity {
                request["workspaceIdentity"] = Json::String(identity.clone());
            }
            let snapshot = service.create_session(&request).await.map_err(|error| {
                ShareError::new(
                    "invalid_conversation",
                    format!("Unable to create imported session: {error}"),
                )
            })?;
            let session = snapshot.get("session");
            let session_id = session
                .and_then(|value| value.get("sessionId"))
                .and_then(Json::as_str)
                .unwrap_or(&params.session_id)
                .to_owned();
            let title = session
                .and_then(|value| value.get("title"))
                .and_then(Json::as_str)
                .unwrap_or(&params.title)
                .to_owned();
            Ok(SessionSummary { session_id, title })
        })
    }

    fn list_sessions<'a>(
        &'a self,
        workspace_path: &'a str,
        limit: usize,
    ) -> ShareBoxFuture<'a, Vec<SessionSummary>> {
        let service = self.session_service();
        Box::pin(async move {
            let request = json!({
                "workspacePath": workspace_path,
                "limit": limit as i64,
            });
            let items = service.list_sessions(&request).await.map_err(|error| {
                ShareError::new(
                    "invalid_conversation",
                    format!("Unable to list sessions: {error}"),
                )
            })?;
            Ok(items
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| {
                            let session_id = entry.get("sessionId")?.as_str()?.to_owned();
                            let title = entry
                                .get("title")
                                .and_then(Json::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            Some(SessionSummary { session_id, title })
                        })
                        .collect()
                })
                .unwrap_or_default())
        })
    }
}
