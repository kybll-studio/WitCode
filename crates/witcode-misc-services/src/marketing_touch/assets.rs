//! Published marketing asset registry (mirrors upstream
//! `marketingAssetRegistry.ts`).
//!
//! Download authorization only comes from a touch snapshot that was verified
//! by the service; renderer input can never authorize an arbitrary URL.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use crate::error::{ServiceError, ServiceResult};
use crate::http::{no_redirect_http_client, slot_client, HttpClientSlot};
use crate::util::{is_sha256_hex, lock, sha256_hex};

const MAX_ALLOWED_SOURCES: usize = 512;
const MAX_HASHES_PER_SOURCE: usize = 8;
const MAX_CACHE_BYTES: usize = 48 * 1024 * 1024;
const IMAGE_LIMIT_BYTES: usize = 8 * 1024 * 1024;
const VIDEO_LIMIT_BYTES: usize = 16 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// `MarketingAsset` wire type (`{ src, sha256 }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketingAsset {
    pub src: String,
    pub sha256: String,
}

impl MarketingAsset {
    /// Parses and validates a `MarketingAsset` JSON value (upstream
    /// `marketingAssetSchema`).
    pub fn from_json(value: &Json) -> ServiceResult<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| ServiceError::new("marketing asset must be an object"))?;
        let src = object
            .get("src")
            .and_then(Json::as_str)
            .ok_or_else(|| ServiceError::new("marketing asset src must be a string"))?;
        let sha256 = object
            .get("sha256")
            .and_then(Json::as_str)
            .ok_or_else(|| ServiceError::new("marketing asset sha256 must be a string"))?;
        validate_asset_fields(src, sha256)
    }
}

pub fn validate_asset_fields(src: &str, sha256: &str) -> ServiceResult<MarketingAsset> {
    if src.chars().count() > 4096 || !is_valid_http_url(src) {
        return Err(ServiceError::new("marketing_asset_source"));
    }
    if !is_sha256_hex(sha256) {
        return Err(ServiceError::new("marketing_asset_source"));
    }
    Ok(MarketingAsset {
        src: src.to_owned(),
        sha256: sha256.to_owned(),
    })
}

/// Validates an upstream `url` schema: max 4096 chars, absolute http/https URL
/// without username or password.
pub fn is_valid_http_url(value: &str) -> bool {
    if value.chars().count() > 4096 {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some()
}

pub fn normalize_url_key(value: &str) -> String {
    Url::parse(value)
        .map(|url| url.to_string())
        .unwrap_or_else(|_| value.to_owned())
}

#[derive(Default)]
struct AllowedState {
    /// Insertion-ordered `(normalized src, hashes)` entries.
    entries: Vec<(String, Vec<String>)>,
}

impl AllowedState {
    fn allows(&self, src: &str, sha256: &str) -> bool {
        let key = normalize_url_key(src);
        self.entries
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .is_some_and(|(_, hashes)| hashes.iter().any(|hash| hash == sha256))
    }

    fn allows_url(&self, url: &Url) -> bool {
        let key = url.to_string();
        self.entries.iter().any(|(candidate, _)| *candidate == key)
    }

    fn allow(&mut self, asset: &MarketingAsset) {
        let key = normalize_url_key(&asset.src);
        if let Some((_, hashes)) = self
            .entries
            .iter_mut()
            .find(|(candidate, _)| *candidate == key)
        {
            hashes.retain(|hash| hash != &asset.sha256);
            if hashes.len() >= MAX_HASHES_PER_SOURCE {
                hashes.remove(0);
            }
            hashes.push(asset.sha256.clone());
            return;
        }
        if self.entries.len() >= MAX_ALLOWED_SOURCES {
            self.entries.remove(0);
        }
        self.entries.push((key, vec![asset.sha256.clone()]));
    }
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<String, (String, usize)>,
    order: VecDeque<String>,
    bytes: usize,
}

impl CacheState {
    fn get(&self, key: &str) -> Option<String> {
        self.entries.get(key).map(|(data, _)| data.clone())
    }

    fn insert(&mut self, key: String, data: String) {
        let size = data.len();
        if let Some((_, old_size)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old_size);
            if let Some(position) = self.order.iter().position(|item| item == &key) {
                self.order.remove(position);
            }
        }
        while self.bytes + size > MAX_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old_size)) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(old_size);
            }
        }
        self.entries.insert(key.clone(), (data, size));
        self.order.push_back(key);
        self.bytes += size;
    }
}

/// Host-side registry of published marketing assets.
pub struct MarketingAssetRegistry {
    client: HttpClientSlot,
    allow_loopback: bool,
    allowed: std::sync::Mutex<AllowedState>,
    cache: std::sync::Mutex<CacheState>,
    pending: std::sync::Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl MarketingAssetRegistry {
    pub fn new() -> Self {
        Self::with_client_slot(false, no_redirect_http_client())
    }

    pub fn with_client(client: Client) -> Self {
        Self::with_options(false, client)
    }

    pub fn with_options(allow_loopback: bool, client: Client) -> Self {
        Self::with_client_slot(allow_loopback, HttpClientSlot::explicit(client))
    }

    fn with_client_slot(allow_loopback: bool, client: HttpClientSlot) -> Self {
        Self {
            client,
            allow_loopback,
            allowed: std::sync::Mutex::new(AllowedState::default()),
            cache: std::sync::Mutex::new(CacheState::default()),
            pending: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Registers an asset as trusted. Only https URLs (or loopback http URLs
    /// when `allow_loopback` is enabled) are accepted, mirroring upstream.
    pub fn allow(&self, asset: &MarketingAsset) {
        let Ok(url) = Url::parse(&asset.src) else {
            return;
        };
        let loopback = self.allow_loopback
            && matches!(
                url.host_str(),
                Some("127.0.0.1") | Some("localhost") | Some("[::1]") | Some("::1")
            );
        if url.scheme() != "https" && !loopback {
            return;
        }
        if !is_sha256_hex(&asset.sha256) {
            return;
        }
        if let Ok(mut allowed) = self.allowed.lock() {
            allowed.allow(asset);
        }
    }

    pub fn allows(&self, asset: &MarketingAsset) -> bool {
        lock(&self.allowed).allows(&asset.src, &asset.sha256)
    }

    pub fn allows_url(&self, url: &Url) -> bool {
        lock(&self.allowed).allows_url(url)
    }

    /// Accepts the assets referenced by a verified touch snapshot.
    pub fn accept_assets(&self, assets: &[MarketingAsset]) {
        for asset in assets {
            self.allow(asset);
        }
    }

    /// Downloads and verifies a published media asset, returning a data URL
    /// (`data:<mime>;base64,...`). Results are cached (max 48 MiB).
    pub async fn read_media(&self, asset: &MarketingAsset, kind: &str) -> ServiceResult<String> {
        if kind != "image" && kind != "video" {
            return Err(ServiceError::new("marketing_asset_type"));
        }
        let validated = validate_asset_fields(&asset.src, &asset.sha256)
            .map_err(|_| ServiceError::new("marketing_asset_source"))?;
        if !self.allows(&validated) {
            return Err(ServiceError::new("marketing_asset_source"));
        }
        let cache_key = format!("{kind}:{}", validated.sha256);
        if let Some(cached) = lock(&self.cache).get(&cache_key) {
            return Ok(cached);
        }

        let guard = {
            let mut pending = lock(&self.pending);
            Arc::clone(
                pending
                    .entry(cache_key.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        let _lease = guard.lock().await;
        if let Some(cached) = lock(&self.cache).get(&cache_key) {
            self.finish_pending(&cache_key, &guard);
            return Ok(cached);
        }

        let result = self.download(&validated, kind).await;
        if let Ok(data) = &result {
            lock(&self.cache).insert(cache_key.clone(), data.clone());
        }
        self.finish_pending(&cache_key, &guard);
        result
    }

    fn finish_pending(&self, key: &str, guard: &Arc<AsyncMutex<()>>) {
        let mut pending = lock(&self.pending);
        if pending
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, guard))
        {
            pending.remove(key);
        }
    }

    async fn download(&self, asset: &MarketingAsset, kind: &str) -> ServiceResult<String> {
        let limit = if kind == "image" {
            IMAGE_LIMIT_BYTES
        } else {
            VIDEO_LIMIT_BYTES
        };
        let client = slot_client(&self.client)?;
        let response = client
            .get(&asset.src)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| ServiceError::new(error.to_string()))?;
        if !response.status().is_success() {
            return Err(ServiceError::new("marketing_asset_download"));
        }
        let mut bytes: Vec<u8> = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| ServiceError::new(error.to_string()))?
        {
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err(ServiceError::new("marketing_asset_size"));
            }
            bytes.extend_from_slice(&chunk);
        }
        if sha256_hex(&bytes) != asset.sha256 {
            return Err(ServiceError::new("marketing_asset_integrity"));
        }
        let mime = sniff_media_mime(&bytes, kind)
            .ok_or_else(|| ServiceError::new("marketing_asset_type"))?;
        Ok(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ))
    }
}

impl Default for MarketingAssetRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn sniff_media_mime(bytes: &[u8], kind: &str) -> Option<&'static str> {
    if kind == "video" {
        return (bytes.len() >= 8 && &bytes[4..8] == b"ftyp").then_some("video/mp4");
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_validation_rejects_credentials_and_bad_hash() {
        assert!(validate_asset_fields("https://cdn.example.com/a.png", &"a".repeat(64)).is_ok());
        assert!(
            validate_asset_fields("https://user:pass@cdn.example.com/a.png", &"a".repeat(64))
                .is_err()
        );
        assert!(validate_asset_fields("ftp://cdn.example.com/a.png", &"a".repeat(64)).is_err());
        assert!(validate_asset_fields("https://cdn.example.com/a.png", "ABCD").is_err());
    }

    #[test]
    fn allowlist_requires_matching_hash_and_respects_protocol() {
        let registry = MarketingAssetRegistry::new();
        let asset = MarketingAsset {
            src: "https://cdn.example.com/a.png".to_owned(),
            sha256: "a".repeat(64),
        };
        assert!(!registry.allows(&asset));
        registry.allow(&asset);
        assert!(registry.allows(&asset));
        let other_hash = MarketingAsset {
            sha256: "b".repeat(64),
            ..asset.clone()
        };
        assert!(!registry.allows(&other_hash));
        let insecure = MarketingAsset {
            src: "http://cdn.example.com/a.png".to_owned(),
            sha256: "a".repeat(64),
        };
        registry.allow(&insecure);
        assert!(!registry.allows(&insecure));
    }
}
