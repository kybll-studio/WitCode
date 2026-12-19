//! `mediaPreviewService` channel handler (`media-preview`, mirrors upstream
//! `media-preview/mediaPreview.ts`).
//!
//! `prepare` validates the media kind, stats the file and returns either:
//! - `local-url` when a desktop/platform provider is attached (the provider
//!   authorizes the canonical path into a bounded registry and builds the
//!   `witcode-media://` URL the Tauri/Electron protocol layer serves), or
//! - `inline` (upstream's fallback when no local protocol is available) with
//!   base64 bytes bounded by `inlineMaxBytes` (8 MiB default).
//!
//! `refreshPlaybackUrl` / `release` are optional upstream endpoints implemented
//! only by the remote `host-range-url` proxy. They return a structured
//! `NotSupported` error here because no remote media proxy is attached yet.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use witcode_rpc::{
    BoxFuture, CancellationToken, Error, EventListener, ServerChannel, Subscription, Value,
};
use witcode_shared::channels::service_channels;

use crate::error::{invalid_params, not_supported, plain_error};
use crate::file_service::{get_media_preview_format, FileService};
use crate::util::{
    call_args, path_to_string, require_arg, require_object, require_string_field,
    simplify_canonical_path,
};

pub const LOCAL_MEDIA_PREVIEW_SCHEME: &str = "witcode-media";
const LOCAL_MEDIA_AUTHORIZATION_TTL: Duration = Duration::from_secs(30 * 60);
const LOCAL_MEDIA_AUTHORIZATION_MAX_ENTRIES: usize = 256;
const DEFAULT_INLINE_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Builds the upstream `witcode-media://local/preview?path=...` URL.
///
/// The query encoding matches `URLSearchParams` / `application/x-www-form-urlencoded`
/// (spaces become `+`, everything except alphanumerics and `*-._` is
/// percent-encoded as UTF-8).
pub fn build_local_media_preview_url(path: &str) -> String {
    let mut encoded = String::new();
    for byte in path.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                encoded.push(*byte as char);
            }
            b' ' => encoded.push('+'),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    format!("{LOCAL_MEDIA_PREVIEW_SCHEME}://local/preview?path={encoded}")
}

#[derive(Debug, Clone)]
struct RegistryEntry {
    canonical_path: String,
    expires_at: Instant,
    last_used_at: Instant,
}

struct RegistryState {
    entries: HashMap<String, RegistryEntry>,
}

/// Bounded path authorization registry mirroring upstream
/// `createLocalMediaPreviewPathRegistry` (30 minute TTL, 256 LRU entries).
///
/// Only authorized, canonicalized regular files may be served by the local
/// media protocol. A future Tauri resource/protocol handler should call
/// [`LocalMediaPreviewPathRegistry::is_authorized`] before serving a file.
pub struct LocalMediaPreviewPathRegistry {
    state: Mutex<RegistryState>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for LocalMediaPreviewPathRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalMediaPreviewPathRegistry {
    pub fn new() -> Self {
        Self::with_limits(
            LOCAL_MEDIA_AUTHORIZATION_TTL,
            LOCAL_MEDIA_AUTHORIZATION_MAX_ENTRIES,
        )
    }

    pub fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            state: Mutex::new(RegistryState {
                entries: HashMap::new(),
            }),
            ttl,
            max_entries,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn prune_expired(state: &mut RegistryState, now: Instant) {
        state.entries.retain(|_, entry| entry.expires_at > now);
    }

    fn evict_lru(state: &mut RegistryState, max_entries: usize) {
        while state.entries.len() > max_entries {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_at)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => {
                    state.entries.remove(&key);
                }
                None => break,
            }
        }
    }

    /// Authorizes an absolute path after resolving symlinks (`realpath`).
    pub fn authorize(&self, path: &str) -> Result<String, Error> {
        if !Path::new(path).is_absolute() {
            return Err(plain_error("Local media preview path must be absolute"));
        }
        let canonical = std::fs::canonicalize(path)
            .map(simplify_canonical_path)
            .map(|canonical| path_to_string(&canonical))
            .map_err(|error| {
                plain_error(format!("Failed to resolve media preview path: {error}"))
            })?;
        let now = Instant::now();
        let mut state = self.lock();
        Self::prune_expired(&mut state, now);
        state.entries.insert(
            canonical.clone(),
            RegistryEntry {
                canonical_path: canonical.clone(),
                expires_at: now + self.ttl,
                last_used_at: now,
            },
        );
        Self::evict_lru(&mut state, self.max_entries);
        Ok(canonical)
    }

    /// Verifies that `path` is still authorized and still a regular file whose
    /// canonical path matches what was authorized (guards symlink swaps).
    pub fn is_authorized(&self, path: &str) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        Self::prune_expired(&mut state, now);
        let Some(entry) = state.entries.get(path).cloned() else {
            return false;
        };
        let canonical = std::fs::canonicalize(path)
            .ok()
            .map(simplify_canonical_path);
        let valid = canonical
            .as_ref()
            .is_some_and(|canonical| path_to_string(canonical) == entry.canonical_path)
            && std::fs::metadata(path)
                .map(|metadata| metadata.is_file())
                .unwrap_or(false);
        if !valid {
            state.entries.remove(path);
            return false;
        }
        if let Some(current) = state.entries.get_mut(path) {
            current.last_used_at = now;
        }
        true
    }

    pub fn clear(&self) {
        self.lock().entries.clear();
    }
}

/// Platform callback contract for local media previews (implemented by the
/// desktop/Tauri layer that serves the `witcode-media://` protocol).
pub trait MediaPreviewPlatform: Send + Sync + 'static {
    /// Authorizes `path` and returns its canonical path.
    fn authorize_local_media_preview_path(&self, path: &str) -> Result<String, Error>;
    /// Builds a playable URL for an authorized canonical path.
    fn create_local_media_preview_url(&self, canonical_path: &str) -> String;
}

/// Ready-made platform provider backed by [`LocalMediaPreviewPathRegistry`]
/// and [`build_local_media_preview_url`].
pub struct RegistryMediaPreviewPlatform {
    registry: Arc<LocalMediaPreviewPathRegistry>,
}

impl RegistryMediaPreviewPlatform {
    pub fn new(registry: Arc<LocalMediaPreviewPathRegistry>) -> Self {
        Self { registry }
    }
}

impl MediaPreviewPlatform for RegistryMediaPreviewPlatform {
    fn authorize_local_media_preview_path(&self, path: &str) -> Result<String, Error> {
        self.registry.authorize(path)
    }

    fn create_local_media_preview_url(&self, canonical_path: &str) -> String {
        build_local_media_preview_url(canonical_path)
    }
}

/// Options for [`MediaPreviewService`].
pub struct MediaPreviewServiceOptions {
    pub inline_max_bytes: u64,
    pub platform: Option<Arc<dyn MediaPreviewPlatform>>,
}

impl Default for MediaPreviewServiceOptions {
    fn default() -> Self {
        Self {
            inline_max_bytes: DEFAULT_INLINE_MAX_BYTES,
            platform: None,
        }
    }
}

/// Native Rust implementation of the `media-preview` service channel.
pub struct MediaPreviewService {
    file_service: FileService,
    inline_max_bytes: u64,
    platform: Option<Arc<dyn MediaPreviewPlatform>>,
}

impl MediaPreviewService {
    pub fn new(file_service: FileService) -> Self {
        Self::with_options(file_service, MediaPreviewServiceOptions::default())
    }

    pub fn with_options(file_service: FileService, options: MediaPreviewServiceOptions) -> Self {
        Self {
            file_service,
            inline_max_bytes: options.inline_max_bytes,
            platform: options.platform,
        }
    }

    fn prepare_sync(&self, path: &str, expected_kind: Option<&str>) -> Result<Value, Error> {
        let Some(format) = get_media_preview_format(path) else {
            return Err(plain_error(format!(
                "Unsupported media preview format: {path}"
            )));
        };
        if expected_kind != Some(format.kind.as_str()) {
            return Err(plain_error(format!(
                "Unsupported media preview format: {path}"
            )));
        }
        let file_stat = self.file_service.stat_data(path)?;
        if file_stat.is_directory {
            return Err(plain_error(format!("Path is not a media file: {path}")));
        }

        if let Some(platform) = &self.platform {
            let canonical_path = platform.authorize_local_media_preview_path(path)?;
            let url = platform.create_local_media_preview_url(&canonical_path);
            return Ok(Value::Object(vec![
                ("kind".to_owned(), Value::String("local-url".to_owned())),
                (
                    "mediaType".to_owned(),
                    Value::String(format.media_type.to_owned()),
                ),
                ("path".to_owned(), Value::String(canonical_path)),
                ("size".to_owned(), Value::from(file_stat.size as i64)),
                ("url".to_owned(), Value::String(url)),
            ]));
        }

        if file_stat.size > self.inline_max_bytes {
            return Err(plain_error(format!(
                "Media file is too large for inline preview: {path}"
            )));
        }
        let preview = self
            .file_service
            .read_media_preview_data(path, Some(self.inline_max_bytes))?;
        Ok(Value::Object(vec![
            ("kind".to_owned(), Value::String("inline".to_owned())),
            ("dataBase64".to_owned(), Value::String(preview.data_base64)),
            ("mediaType".to_owned(), Value::String(preview.media_type)),
            ("path".to_owned(), Value::String(preview.path)),
            ("size".to_owned(), Value::from(preview.total_bytes as i64)),
        ]))
    }

    fn refresh_playback_url(&self, _preview_id: &str) -> Result<Value, Error> {
        Err(not_supported(
            "refreshPlaybackUrl",
            "only host-range-url previews issued by the remote media preview proxy can refresh playback URLs; the desktop/Tauri local protocol platform layer is not attached",
        ))
    }

    fn release_preview(&self, _preview_id: &str) -> Result<Value, Error> {
        Err(not_supported(
            "release",
            "preview leases are only created by the remote media preview proxy; the desktop/Tauri local protocol platform layer is not attached",
        ))
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for MediaPreviewService {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move {
            let args = call_args(&arg)?;
            match command.as_str() {
                "prepare" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let path = require_string_field(params, "path", &command)?;
                    let expected_kind = match params.get("expectedKind") {
                        Some(Value::String(kind)) => Some(kind.as_str()),
                        Some(_) => {
                            return Err(invalid_params(
                                &command,
                                "field 'expectedKind' must be a string",
                            ));
                        }
                        None => None,
                    };
                    self.prepare_sync(&path, expected_kind)
                }
                "refreshPlaybackUrl" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let preview_id = require_string_field(params, "previewId", &command)?;
                    self.refresh_playback_url(&preview_id)
                }
                "release" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let preview_id = require_string_field(params, "previewId", &command)?;
                    self.release_preview(&preview_id)
                }
                other => Err(plain_error(format!("Method not found: {other}"))),
            }
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(plain_error(format!("Event not found: {event}")))
    }
}

/// Registers the `media-preview` channel on a [`witcode_rpc::ChannelServer`].
pub fn register_media_preview_service<C: Send + Sync + 'static>(
    server: &witcode_rpc::ChannelServer<C>,
    service: Arc<MediaPreviewService>,
) {
    server.register_channel(service_channels::MEDIA_PREVIEW, service);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_media_url_matches_url_search_params_encoding() {
        assert_eq!(
            build_local_media_preview_url(r"C:\media\my clip.mp4"),
            "witcode-media://local/preview?path=C%3A%5Cmedia%5Cmy+clip.mp4"
        );
        assert_eq!(
            build_local_media_preview_url("/tmp/a_b-c*.mp3"),
            "witcode-media://local/preview?path=%2Ftmp%2Fa_b-c*.mp3"
        );
    }

    #[test]
    fn registry_rejects_relative_and_unauthorized_paths() {
        let registry = LocalMediaPreviewPathRegistry::new();
        assert!(registry.authorize("relative.mp3").is_err());
        assert!(!registry.is_authorized("/definitely/not/authorized.mp3"));
    }
}
