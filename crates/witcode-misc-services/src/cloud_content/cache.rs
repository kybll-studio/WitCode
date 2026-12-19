//! Content bundle cache (mirrors upstream `contentBundleCache.ts`).
//!
//! Trusted sources and the cache root never come from cloud payloads. The
//! cache downloads a zip bundle with strict size/integrity checks, extracts it
//! inside a bounded staging directory, and serves leased files through the
//! local resource server.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;
use url::Url;
use uuid::Uuid;

use crate::error::{ServiceError, ServiceResult};
use crate::http::{slot_client, HttpClientSlot};
use crate::marketing_touch::assets::is_valid_http_url;
use crate::util::{is_sha256_hex, lock, sha256_hex};
use crate::wire::json_integer;

use super::zip;

pub const ZIP_LIMIT: usize = 8 * 1024 * 1024;
pub const EXPANDED_LIMIT: usize = 32 * 1024 * 1024;
pub const CACHE_LIMIT: u64 = 128 * 1024 * 1024;
const MANIFEST: &str = ".bundle.json";
const MAX_ENTRIES: usize = 128;
const MANIFEST_MAX_BYTES: u64 = 64 * 1024;
const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// `CloudContentBundle` wire type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentBundle {
    pub format: String,
    pub url: String,
    pub entry: String,
    pub sha256: String,
    pub size_bytes: Option<i64>,
}

impl ContentBundle {
    /// Parses `contentBundleSchema` from a JSON object. Schema violations are
    /// reported as `bundle_contract`; path rules run later in `acquire`.
    pub fn from_json(value: &Json) -> ServiceResult<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| ServiceError::new("bundle_contract"))?;
        let format = object
            .get("format")
            .and_then(Json::as_str)
            .ok_or_else(|| ServiceError::new("bundle_contract"))?;
        if format != "zip" {
            return Err(ServiceError::new("bundle_contract"));
        }
        let url = object
            .get("url")
            .and_then(Json::as_str)
            .filter(|url| is_valid_http_url(url))
            .ok_or_else(|| ServiceError::new("bundle_contract"))?;
        let entry = object
            .get("entry")
            .and_then(Json::as_str)
            .filter(|entry| {
                let len = entry.chars().count();
                (1..=240).contains(&len)
            })
            .ok_or_else(|| ServiceError::new("bundle_contract"))?;
        let sha256 = object
            .get("sha256")
            .and_then(Json::as_str)
            .filter(|sha| is_sha256_hex(sha))
            .ok_or_else(|| ServiceError::new("bundle_contract"))?;
        let size_bytes = match object.get("sizeBytes") {
            None | Some(Json::Null) => None,
            Some(value) => {
                let size =
                    json_integer(value).ok_or_else(|| ServiceError::new("bundle_contract"))?;
                if size <= 0 || size as usize > ZIP_LIMIT {
                    return Err(ServiceError::new("bundle_contract"));
                }
                Some(size)
            }
        };
        let bundle = Self {
            format: format.to_owned(),
            url: url.to_owned(),
            entry: entry.to_owned(),
            sha256: sha256.to_owned(),
            size_bytes,
        };
        bundle.validate_contract()?;
        Ok(bundle)
    }

    pub fn validate_contract(&self) -> ServiceResult<()> {
        if self.format != "zip"
            || !is_valid_http_url(&self.url)
            || self.entry.is_empty()
            || self.entry.chars().count() > 240
            || !is_sha256_hex(&self.sha256)
        {
            return Err(ServiceError::new("bundle_contract"));
        }
        if let Some(size) = self.size_bytes {
            if size <= 0 || size as usize > ZIP_LIMIT {
                return Err(ServiceError::new("bundle_contract"));
            }
        }
        Ok(())
    }
}

/// Validates a bundle-internal path (upstream `validateContentBundlePath`).
pub fn validate_content_bundle_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty()
        || path.chars().count() > 240
        || path == MANIFEST
        || path.contains('\\')
        || path.contains(':')
        || path.chars().any(|character| (character as u32) < 32)
    {
        return Err("bundle_path");
    }
    for part in path.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with('.')
            || part.ends_with(' ')
        {
            return Err("bundle_path");
        }
        let lower = part.to_ascii_lowercase();
        let base = lower.split('.').next().unwrap_or_default();
        let reserved = matches!(base, "con" | "prn" | "aux" | "nul")
            || (base.len() == 4
                && (base.starts_with("com") || base.starts_with("lpt"))
                && base.as_bytes()[3].is_ascii_digit()
                && base.as_bytes()[3] != b'0');
        if reserved {
            return Err("bundle_path");
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestFile {
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    files: BTreeMap<String, ManifestFile>,
    size: u64,
}

#[derive(Debug, Clone)]
struct Lease {
    digest: String,
    manifest: Manifest,
}

/// Result of `ContentBundleCache::acquire`.
#[derive(Debug, Clone)]
pub struct AcquiredBundle {
    pub lease_id: String,
    pub sha256: String,
    pub entry: String,
    pub cache_hit: bool,
}

pub struct ContentBundleCache {
    cache_root: PathBuf,
    client: HttpClientSlot,
    is_trusted_url: Arc<dyn Fn(&Url) -> bool + Send + Sync>,
    download_timeout: Duration,
    operation: AsyncMutex<()>,
    leases: std::sync::Mutex<HashMap<String, Lease>>,
}

impl ContentBundleCache {
    pub fn new(
        cache_root: PathBuf,
        client: Client,
        is_trusted_url: Arc<dyn Fn(&Url) -> bool + Send + Sync>,
        download_timeout: Option<Duration>,
    ) -> Self {
        Self::new_with_slot(
            cache_root,
            HttpClientSlot::explicit(client),
            is_trusted_url,
            download_timeout,
        )
    }

    pub fn new_with_slot(
        cache_root: PathBuf,
        client: HttpClientSlot,
        is_trusted_url: Arc<dyn Fn(&Url) -> bool + Send + Sync>,
        download_timeout: Option<Duration>,
    ) -> Self {
        Self {
            cache_root,
            client,
            is_trusted_url,
            download_timeout: download_timeout.unwrap_or(DEFAULT_DOWNLOAD_TIMEOUT),
            operation: AsyncMutex::new(()),
            leases: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }

    fn trusted_url(&self, value: &str) -> ServiceResult<Url> {
        let url = Url::parse(value).map_err(|_| ServiceError::new("bundle_source"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || !(self.is_trusted_url)(&url)
        {
            return Err(ServiceError::new("bundle_source"));
        }
        Ok(url)
    }

    fn has_lease_for_digest(&self, digest: &str) -> bool {
        lock(&self.leases)
            .values()
            .any(|lease| lease.digest == digest)
    }

    async fn download(&self, bundle: &ContentBundle) -> ServiceResult<Vec<u8>> {
        let client = slot_client(&self.client)?;
        let mut url = self.trusted_url(&bundle.url)?;
        let deadline = Instant::now() + self.download_timeout;
        for _redirects in 0..=3 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ServiceError::new("bundle_download"));
            }
            let response = tokio::time::timeout(
                remaining,
                client.get(url.as_str()).timeout(remaining).send(),
            )
            .await
            .map_err(|_| ServiceError::new("bundle_download"))?
            .map_err(|error| ServiceError::new(error.to_string()))?;
            let status = response.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let Some(location) = location else {
                    return Err(ServiceError::new("bundle_redirect"));
                };
                let next = url
                    .join(&location)
                    .map_err(|_| ServiceError::new("bundle_source"))?;
                url = self.trusted_url(next.as_str())?;
                continue;
            }
            if !status.is_success() {
                return Err(ServiceError::new("bundle_download"));
            }
            let mut response = response;
            let mut bytes: Vec<u8> = Vec::new();
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(ServiceError::new("bundle_download"));
                }
                let chunk = match tokio::time::timeout(remaining, response.chunk()).await {
                    Err(_) => return Err(ServiceError::new("bundle_download")),
                    Ok(Err(error)) => return Err(ServiceError::new(error.to_string())),
                    Ok(Ok(None)) => break,
                    Ok(Ok(Some(chunk))) => chunk,
                };
                let next_size = bytes.len().saturating_add(chunk.len());
                if next_size > ZIP_LIMIT
                    || bundle
                        .size_bytes
                        .is_some_and(|size| next_size > size as usize)
                {
                    return Err(ServiceError::new("bundle_download_size"));
                }
                bytes.extend_from_slice(&chunk);
            }
            if let Some(size) = bundle.size_bytes {
                if bytes.len() as i64 != size {
                    return Err(ServiceError::new("bundle_download_size"));
                }
            }
            if sha256_hex(&bytes) != bundle.sha256 {
                return Err(ServiceError::new("bundle_integrity"));
            }
            return Ok(bytes);
        }
        Err(ServiceError::new("bundle_redirect_limit"))
    }

    fn checked_read(directory: &Path, name: &str, info: &ManifestFile) -> ServiceResult<Vec<u8>> {
        validate_content_bundle_path(name).map_err(ServiceError::new)?;
        let root_meta = std::fs::symlink_metadata(directory)
            .map_err(|_| ServiceError::new("bundle_cache_type"))?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(ServiceError::new("bundle_cache_type"));
        }
        let mut current = directory.to_path_buf();
        for part in name.split('/') {
            current.push(part);
            let metadata = std::fs::symlink_metadata(&current)
                .map_err(|_| ServiceError::new("bundle_cache_size"))?;
            if metadata.file_type().is_symlink() {
                return Err(ServiceError::new("bundle_cache_symlink"));
            }
        }
        let metadata = std::fs::symlink_metadata(&current)
            .map_err(|_| ServiceError::new("bundle_cache_size"))?;
        if !metadata.is_file() || metadata.len() != info.size || metadata.len() > ZIP_LIMIT as u64 {
            return Err(ServiceError::new("bundle_cache_size"));
        }
        let content =
            std::fs::read(&current).map_err(|_| ServiceError::new("bundle_cache_size"))?;
        if sha256_hex(&content) != info.sha256 {
            return Err(ServiceError::new("bundle_cache_integrity"));
        }
        Ok(content)
    }

    fn cached(&self, digest: &str) -> Option<Manifest> {
        let directory = self.cache_root.join(digest);
        let manifest_path = directory.join(MANIFEST);
        let metadata = std::fs::symlink_metadata(&manifest_path).ok()?;
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() > MANIFEST_MAX_BYTES
        {
            return None;
        }
        let manifest_bytes = std::fs::read(&manifest_path).ok()?;
        let manifest: Manifest = match serde_json::from_slice(&manifest_bytes) {
            Ok(manifest) => manifest,
            Err(_) => return None,
        };
        if manifest.size > EXPANDED_LIMIT as u64 || manifest.files.len() > MAX_ENTRIES {
            return None;
        }
        let mut total: u64 = 0;
        for (name, info) in &manifest.files {
            Self::checked_read(&directory, name, info).ok()?;
            total = total.checked_add(info.size)?;
            if total > EXPANDED_LIMIT as u64 {
                return None;
            }
        }
        (total == manifest.size).then_some(manifest)
    }

    fn evict(&self, clear: bool) {
        let Ok(entries) = std::fs::read_dir(&self.cache_root) else {
            return;
        };
        let mut candidates: Vec<(String, PathBuf, u128, u64)> = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.len() != 64
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                continue;
            }
            let directory = self.cache_root.join(&name);
            let Ok(metadata) = std::fs::symlink_metadata(&directory) else {
                continue;
            };
            let time = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis())
                .unwrap_or(0);
            let size = self
                .cached(&name)
                .map(|manifest| manifest.size)
                .unwrap_or(EXPANDED_LIMIT as u64);
            candidates.push((name, directory, time, size));
        }
        candidates.sort_by_key(|(_, _, time, _)| *time);
        let mut total: u64 = candidates.iter().map(|(_, _, _, size)| *size).sum();
        let leased: HashSet<String> = lock(&self.leases)
            .values()
            .map(|lease| lease.digest.clone())
            .collect();
        for (name, directory, _, size) in candidates {
            if !clear && total <= CACHE_LIMIT {
                break;
            }
            if leased.contains(&name) {
                continue;
            }
            let _ = std::fs::remove_dir_all(&directory);
            total = total.saturating_sub(size);
        }
    }

    /// Acquires a lease for the validated bundle, downloading/extracting it on
    /// cache miss.
    pub async fn acquire(&self, bundle: &ContentBundle) -> ServiceResult<AcquiredBundle> {
        let _guard = self.operation.lock().await;
        bundle.validate_contract()?;
        validate_content_bundle_path(&bundle.entry).map_err(ServiceError::new)?;
        if !bundle.entry.ends_with(".html") {
            return Err(ServiceError::new("bundle_entry"));
        }
        self.trusted_url(&bundle.url)?;

        let staging_root = self.cache_root.join("staging");
        std::fs::create_dir_all(&staging_root)?;
        let mut manifest = self.cached(&bundle.sha256);
        let cache_hit = manifest.is_some();
        if manifest.is_none() {
            if self.has_lease_for_digest(&bundle.sha256) {
                return Err(ServiceError::new("bundle_active_cache_corrupt"));
            }
            let bytes = self.download(bundle).await?;
            let staging = staging_root.join(format!("bundle-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&staging)?;
            let extracted = (|| -> ServiceResult<Manifest> {
                let manifest = extract(&bytes, &staging)?;
                if !manifest.files.contains_key(&bundle.entry) {
                    return Err(ServiceError::new("bundle_entry_missing"));
                }
                let manifest_bytes = serde_json::to_vec(&manifest)?;
                let manifest_path = staging.join(MANIFEST);
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&manifest_path)?;
                file.write_all(&manifest_bytes)?;
                file.flush()?;
                drop(file);
                let destination = self.cache_root.join(&bundle.sha256);
                if std::fs::symlink_metadata(&destination).is_ok() {
                    std::fs::remove_dir_all(&destination)?;
                }
                std::fs::rename(&staging, &destination)?;
                Ok(manifest)
            })();
            let _ = std::fs::remove_dir_all(&staging);
            manifest = Some(extracted?);
        }
        let manifest = manifest.expect("manifest is present after extraction");
        if !manifest.files.contains_key(&bundle.entry) {
            return Err(ServiceError::new("bundle_entry_missing"));
        }
        let destination = self.cache_root.join(&bundle.sha256);
        if let Ok(file) = std::fs::File::open(&destination) {
            let _ = file.set_modified(SystemTime::now());
        }
        let lease_id = Uuid::new_v4().to_string();
        lock(&self.leases).insert(
            lease_id.clone(),
            Lease {
                digest: bundle.sha256.clone(),
                manifest,
            },
        );
        let result = AcquiredBundle {
            lease_id,
            sha256: bundle.sha256.clone(),
            entry: bundle.entry.clone(),
            cache_hit,
        };
        self.evict(false);
        Ok(result)
    }

    /// Reads one resource from an active lease (re-verifying every file).
    pub async fn read(&self, lease_id: &str, path: &str) -> ServiceResult<Vec<u8>> {
        let _guard = self.operation.lock().await;
        let lease = lock(&self.leases)
            .get(lease_id)
            .cloned()
            .ok_or_else(|| ServiceError::new("bundle_lease"))?;
        validate_content_bundle_path(path).map_err(ServiceError::new)?;
        let info = lease
            .manifest
            .files
            .get(path)
            .ok_or_else(|| ServiceError::new("bundle_resource_missing"))?;
        let directory = self.cache_root.join(&lease.digest);
        Self::checked_read(&directory, path, info)
    }

    /// Releases a lease and runs cache eviction.
    pub async fn release(&self, lease_id: &str) -> ServiceResult<()> {
        let _guard = self.operation.lock().await;
        lock(&self.leases).remove(lease_id);
        self.evict(false);
        Ok(())
    }

    /// Clears every non-leased cache entry.
    pub async fn clear(&self) -> ServiceResult<()> {
        let _guard = self.operation.lock().await;
        self.evict(true);
        Ok(())
    }

    /// Removes all lease bookkeeping (used by service disposal).
    pub fn release_all_leases(&self) {
        lock(&self.leases).clear();
    }
}

fn extract(bytes: &[u8], directory: &Path) -> ServiceResult<Manifest> {
    let entries = zip::list_entries(bytes).map_err(ServiceError::new)?;
    let mut manifest = Manifest {
        files: BTreeMap::new(),
        size: 0,
    };
    let mut names: HashSet<String> = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        if index + 1 > MAX_ENTRIES || entry.encrypted {
            return Err(ServiceError::new("bundle_entry_limit"));
        }
        let name = if entry.is_dir {
            entry
                .name
                .strip_suffix('/')
                .ok_or_else(|| ServiceError::new("bundle_path"))?
        } else {
            entry.name.as_str()
        };
        validate_content_bundle_path(name).map_err(ServiceError::new)?;
        let canonical = name.to_ascii_lowercase();
        if names.contains(&canonical) || canonical == MANIFEST {
            return Err(ServiceError::new("bundle_duplicate_path"));
        }
        names.insert(canonical);
        let expected_type = if entry.is_dir { 0o040000 } else { 0o100000 };
        if entry.external_type != 0 && entry.external_type != expected_type {
            return Err(ServiceError::new("bundle_file_type"));
        }
        if entry.uncompressed_size > ZIP_LIMIT
            || manifest.size as usize + entry.uncompressed_size > EXPANDED_LIMIT
        {
            return Err(ServiceError::new("bundle_expanded_size"));
        }
        if entry.is_dir {
            std::fs::create_dir_all(directory.join(name))?;
            continue;
        }
        let max_output = ZIP_LIMIT.min(EXPANDED_LIMIT - manifest.size as usize);
        let data = entry.decompress(max_output).map_err(ServiceError::new)?;
        let size = data.len();
        if size > ZIP_LIMIT || manifest.size as usize + size > EXPANDED_LIMIT {
            return Err(ServiceError::new("bundle_expanded_size"));
        }
        let target = directory.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&target)?;
        file.write_all(&data)?;
        file.flush()?;
        manifest.files.insert(
            name.to_owned(),
            ManifestFile {
                sha256: sha256_hex(&data),
                size: size as u64,
            },
        );
        manifest.size += size as u64;
    }
    Ok(manifest)
}

/// Encodes a path segment like JavaScript `encodeURIComponent`.
pub fn encode_uri_component(segment: &str) -> String {
    let mut out = String::new();
    for &byte in segment.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Grants the cache's URL trust check from a published asset registry.
pub fn trusted_from_assets(
    assets: Arc<crate::marketing_touch::MarketingAssetRegistry>,
) -> Arc<dyn Fn(&Url) -> bool + Send + Sync> {
    Arc::new(move |url: &Url| assets.allows_url(url))
}
