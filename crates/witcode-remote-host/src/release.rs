//! Production release resolver backed by a local Source Server release bundle.
//!
//! A release bundle directory contains source-server-release.json and the matching
//! witcode-server-<target>.tar.gz archive (the same descriptor shape the renderer validates).
//! Validation is integrity-only and fail-closed: descriptors are parsed against the strict
//! schema, archive paths must stay inside the canonical bundle root and must not be symlinks,
//! the archive size must match exactly and its SHA-256 digest must match the digest declared in
//! the descriptor before an install/update may upload it. No signature or public-key trust chain
//! is verified in this build; the descriptor and archive share the local release directory as
//! their trust boundary.
//!
//! Online descriptor/archive fetching requires a TLS-capable HTTP client, which this crate does
//! not depend on; when no local bundle/descriptor exists the resolver reports None and the
//! management/adapter layers surface the explicit "release is unavailable" error.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::Value as Json;
use witcode_remote::codes::{
    REMOTE_CONNECTION_CANCELED, REMOTE_DOWNLOAD_FAILED, REMOTE_INSTALL_FAILED,
    REMOTE_PERMISSION_DENIED, REMOTE_PLATFORM_UNSUPPORTED,
};
use witcode_remote::model::ProfileTarget;
use witcode_remote::{
    ProbeResult, ReleaseAsset, ReleaseResolveOptions, ReleaseResolver, ServiceError, ServiceResult,
    TransportLogEvent,
};

use crate::sha256::Sha256;

/// File name of the release descriptor inside the bundle directory.
pub const SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME: &str = "source-server-release.json";

const MAX_DESCRIPTOR_BYTES: usize = 64 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ARCHIVES: usize = 16;
const MAX_URLS: usize = 8;
const MAX_VERSION_CHARS: usize = 128;
const MAX_URL_CHARS: usize = 2048;
const HASH_CHUNK_BYTES: usize = 64 * 1024;
const RELEASE_TARGETS: [&str; 4] = ["linux-x64", "linux-arm64", "darwin-x64", "darwin-arm64"];

/// Limits enforced while resolving a local release bundle.
#[derive(Debug, Clone, Copy)]
pub struct ReleaseLimits {
    pub max_descriptor_bytes: usize,
    pub max_archive_bytes: u64,
}

impl Default for ReleaseLimits {
    fn default() -> Self {
        Self {
            max_descriptor_bytes: MAX_DESCRIPTOR_BYTES,
            max_archive_bytes: MAX_ARCHIVE_BYTES,
        }
    }
}

/// Resolves a Source Server ReleaseAsset from a local release bundle directory.
pub struct LocalReleaseResolver {
    release_dir: PathBuf,
    limits: ReleaseLimits,
}

impl LocalReleaseResolver {
    pub fn new(release_dir: impl Into<PathBuf>) -> Self {
        Self {
            release_dir: release_dir.into(),
            limits: ReleaseLimits::default(),
        }
    }

    pub fn with_limits(mut self, limits: ReleaseLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn release_dir(&self) -> &Path {
        &self.release_dir
    }

    /// Builds a witcode_remote::ReleaseResolver suitable for ManagementOptions and
    /// SourceServerTransportAdapter.
    pub fn into_resolver(self) -> ReleaseResolver {
        let resolver = Arc::new(self);
        Arc::new(move |probe, target, options| {
            let resolver = Arc::clone(&resolver);
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    resolver.resolve_blocking(&probe, &target, &options)
                })
                .await
                .map_err(|_| {
                    ServiceError::new("Source Server release resolution task failed")
                        .with_code(REMOTE_DOWNLOAD_FAILED)
                        .with_retryable(true)
                })?
            })
        })
    }

    fn resolve_blocking(
        &self,
        probe: &ProbeResult,
        _target: &ProfileTarget,
        options: &ReleaseResolveOptions,
    ) -> ServiceResult<Option<ReleaseAsset>> {
        check_canceled(options.signal.as_deref())?;
        emit_log(options, "Checking Source Server release bundle");
        let target_key = release_target_for(probe)?;
        let (canonical_root, descriptor_path) = match self.locate_descriptor()? {
            Some(paths) => paths,
            None => return Ok(None),
        };
        check_canceled(options.signal.as_deref())?;

        let descriptor_bytes = read_bounded_file(
            &descriptor_path,
            &canonical_root,
            self.limits.max_descriptor_bytes as u64,
            "Source Server release descriptor is invalid",
            REMOTE_INSTALL_FAILED,
        )?;
        let descriptor: Json = serde_json::from_slice(&descriptor_bytes).map_err(|_| {
            ServiceError::new("Source Server release descriptor is not valid JSON")
                .with_code(REMOTE_INSTALL_FAILED)
                .with_retryable(false)
        })?;
        let descriptor = parse_descriptor(&descriptor)?;
        let archive = descriptor
            .archives
            .into_iter()
            .find(|archive| archive.target == target_key)
            .ok_or_else(|| {
                ServiceError::new(format!(
                    "Source Server release does not include target {target_key}"
                ))
                .with_code(REMOTE_PLATFORM_UNSUPPORTED)
                .with_retryable(false)
            })?;
        check_canceled(options.signal.as_deref())?;

        if archive.size_bytes > self.limits.max_archive_bytes {
            return Err(
                ServiceError::new("Source Server release archive exceeds the size limit")
                    .with_code(REMOTE_SPACE_LIMIT_CODE)
                    .with_retryable(false),
            );
        }
        if options.metadata_only {
            // Install-preview callers only need descriptor metadata; do not touch or hash the
            // archive (which may be absent or large) when metadata_only is requested.
            emit_log(
                options,
                &format!(
                    "Resolved Source Server release metadata {}",
                    descriptor.version
                ),
            );
            return Ok(Some(ReleaseAsset {
                local_archive_path: None,
                target: archive.target,
                version: descriptor.version,
                sha256: archive.sha256,
                size_bytes: archive.size_bytes,
                urls: archive.urls,
            }));
        }
        let (archive_path, actual_size) =
            self.locate_archive(&canonical_root, &archive.file_name)?;
        if actual_size != archive.size_bytes {
            return Err(ServiceError::new(
                "Source Server release archive size does not match the descriptor",
            )
            .with_code(REMOTE_DOWNLOAD_FAILED)
            .with_retryable(false));
        }
        emit_log(options, "Verifying Source Server release archive");
        let digest = hash_file(
            &archive_path,
            options.signal.as_deref(),
            self.limits.max_archive_bytes,
        )?;
        if !constant_time_eq(digest.as_bytes(), archive.sha256.as_bytes()) {
            return Err(ServiceError::new(
                "Source Server release archive checksum does not match the descriptor",
            )
            .with_code(REMOTE_DOWNLOAD_FAILED)
            .with_retryable(false));
        }
        check_canceled(options.signal.as_deref())?;
        emit_log(
            options,
            &format!("Resolved Source Server release {}", descriptor.version),
        );
        Ok(Some(ReleaseAsset {
            local_archive_path: Some(archive_path.to_string_lossy().into_owned()),
            target: archive.target,
            version: descriptor.version,
            sha256: archive.sha256,
            size_bytes: archive.size_bytes,
            urls: archive.urls,
        }))
    }

    fn locate_descriptor(&self) -> ServiceResult<Option<(PathBuf, PathBuf)>> {
        let metadata = match fs::symlink_metadata(&self.release_dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(ServiceError::new(
                    "Source Server release bundle directory is unavailable",
                )
                .with_code(REMOTE_PERMISSION_DENIED)
                .with_retryable(false))
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(ServiceError::new(
                "Source Server release bundle directory is not a regular directory",
            )
            .with_code(REMOTE_PERMISSION_DENIED)
            .with_retryable(false));
        }
        let canonical_root = fs::canonicalize(&self.release_dir).map_err(|_| {
            ServiceError::new("Source Server release bundle directory is unavailable")
                .with_code(REMOTE_PERMISSION_DENIED)
                .with_retryable(false)
        })?;
        let descriptor_path = canonical_root.join(SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME);
        match fs::symlink_metadata(&descriptor_path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(ServiceError::new(
                        "Source Server release descriptor is not a regular file",
                    )
                    .with_code(REMOTE_PERMISSION_DENIED)
                    .with_retryable(false));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(
                    ServiceError::new("Source Server release descriptor is unavailable")
                        .with_code(REMOTE_PERMISSION_DENIED)
                        .with_retryable(false),
                )
            }
        }
        Ok(Some((canonical_root, descriptor_path)))
    }

    fn locate_archive(
        &self,
        canonical_root: &Path,
        file_name: &str,
    ) -> ServiceResult<(PathBuf, u64)> {
        let archive_path = canonical_root.join(file_name);
        let metadata = fs::symlink_metadata(&archive_path).map_err(|_| {
            ServiceError::new("Source Server release archive is missing")
                .with_code(REMOTE_DOWNLOAD_FAILED)
                .with_retryable(true)
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(
                ServiceError::new("Source Server release archive is not a regular file")
                    .with_code(REMOTE_PERMISSION_DENIED)
                    .with_retryable(false),
            );
        }
        let canonical_archive = fs::canonicalize(&archive_path).map_err(|_| {
            ServiceError::new("Source Server release archive is unavailable")
                .with_code(REMOTE_DOWNLOAD_FAILED)
                .with_retryable(true)
        })?;
        if canonical_archive.parent() != Some(canonical_root) {
            return Err(ServiceError::new(
                "Source Server release archive escapes the bundle directory",
            )
            .with_code(REMOTE_PERMISSION_DENIED)
            .with_retryable(false));
        }
        Ok((canonical_archive, metadata.len()))
    }
}

const REMOTE_SPACE_LIMIT_CODE: &str = witcode_remote::codes::REMOTE_SPACE_INSUFFICIENT;

struct DescriptorArchive {
    target: String,
    file_name: String,
    sha256: String,
    size_bytes: u64,
    urls: Vec<String>,
}

struct Descriptor {
    version: String,
    archives: Vec<DescriptorArchive>,
}

fn parse_descriptor(value: &Json) -> ServiceResult<Descriptor> {
    let obj = value.as_object().ok_or_else(invalid_descriptor)?;
    if obj.len() != 3
        || !obj.contains_key("schemaVersion")
        || !obj.contains_key("version")
        || !obj.contains_key("archives")
    {
        return Err(invalid_descriptor());
    }
    if obj.get("schemaVersion").and_then(Json::as_u64) != Some(1) {
        return Err(invalid_descriptor());
    }
    let version = obj
        .get("version")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|version| valid_version(version))
        .ok_or_else(invalid_descriptor)?
        .to_owned();
    let archives_value = obj
        .get("archives")
        .and_then(Json::as_array)
        .ok_or_else(invalid_descriptor)?;
    if archives_value.is_empty() || archives_value.len() > MAX_ARCHIVES {
        return Err(invalid_descriptor());
    }
    let mut archives = Vec::with_capacity(archives_value.len());
    let mut seen_targets = std::collections::HashSet::new();
    for archive_value in archives_value {
        let archive_obj = archive_value.as_object().ok_or_else(invalid_descriptor)?;
        if archive_obj.len() != 6
            || !archive_obj.contains_key("target")
            || !archive_obj.contains_key("version")
            || !archive_obj.contains_key("fileName")
            || !archive_obj.contains_key("sha256")
            || !archive_obj.contains_key("sizeBytes")
            || !archive_obj.contains_key("urls")
        {
            return Err(invalid_descriptor());
        }
        let target = archive_obj
            .get("target")
            .and_then(Json::as_str)
            .filter(|target| RELEASE_TARGETS.contains(target))
            .ok_or_else(invalid_descriptor)?
            .to_owned();
        if !seen_targets.insert(target.clone()) {
            return Err(invalid_descriptor());
        }
        let archive_version = archive_obj
            .get("version")
            .and_then(Json::as_str)
            .map(str::trim)
            .ok_or_else(invalid_descriptor)?;
        if archive_version != version {
            return Err(invalid_descriptor());
        }
        let expected_file_name = format!("witcode-server-{target}.tar.gz");
        let file_name = archive_obj
            .get("fileName")
            .and_then(Json::as_str)
            .filter(|file_name| *file_name == expected_file_name)
            .ok_or_else(invalid_descriptor)?
            .to_owned();
        let sha256 = archive_obj
            .get("sha256")
            .and_then(Json::as_str)
            .filter(|sha| {
                sha.len() == 64
                    && sha
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or_else(invalid_descriptor)?
            .to_owned();
        let size_bytes = archive_obj
            .get("sizeBytes")
            .and_then(Json::as_u64)
            .filter(|size| *size > 0)
            .ok_or_else(invalid_descriptor)?;
        let urls_array = archive_obj
            .get("urls")
            .and_then(Json::as_array)
            .filter(|urls| !urls.is_empty() && urls.len() <= MAX_URLS)
            .ok_or_else(invalid_descriptor)?;
        let mut urls = Vec::with_capacity(urls_array.len());
        for url_value in urls_array {
            let url = url_value
                .as_str()
                .map(str::trim)
                .filter(|url| valid_release_url(url))
                .ok_or_else(invalid_descriptor)?;
            urls.push(url.to_owned());
        }
        archives.push(DescriptorArchive {
            target,
            file_name,
            sha256,
            size_bytes,
            urls,
        });
    }
    Ok(Descriptor { version, archives })
}

fn invalid_descriptor() -> ServiceError {
    ServiceError::new("Source Server release descriptor is invalid")
        .with_code(REMOTE_INSTALL_FAILED)
        .with_retryable(false)
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.chars().count() <= MAX_VERSION_CHARS
        && !version
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

/// Release URLs must be a safe relative path or an absolute lowercase http(s) URL.
///
/// Absolute URLs reuse the strict server URL validator, which rejects credentials, query strings,
/// fragments, backslashes, malformed hosts/ports and traversal-like paths. The scheme match is
/// case-sensitive (`http://`/`https://`, matching the upstream renderer schema); uppercase
/// variants fall through to relative-path validation and are rejected because `://` creates an
/// empty segment.
fn valid_release_url(value: &str) -> bool {
    if value.is_empty()
        || value.chars().count() > MAX_URL_CHARS
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || value.contains('\\')
        || value.contains('?')
        || value.contains('#')
    {
        return false;
    }
    if value.starts_with("http://") || value.starts_with("https://") {
        return crate::types::parse_validated_server_url(value).is_ok();
    }
    if value.starts_with('/') {
        return false;
    }
    value
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn release_target_for(probe: &ProbeResult) -> ServiceResult<String> {
    let platform = probe.platform.trim().to_ascii_lowercase();
    let arch = probe.arch.trim().to_ascii_lowercase();
    let arch = match arch.as_str() {
        "x64" | "x86_64" | "amd64" => "x64",
        "arm64" | "aarch64" => "arm64",
        _ => {
            return Err(ServiceError::new(format!(
                "Unsupported Source Server release architecture: {arch}"
            ))
            .with_code(REMOTE_PLATFORM_UNSUPPORTED)
            .with_retryable(false))
        }
    };
    let target = match platform.as_str() {
        "linux" => format!("linux-{arch}"),
        "darwin" | "macos" => format!("darwin-{arch}"),
        _ => {
            return Err(ServiceError::new(format!(
                "Unsupported Source Server release platform: {platform}"
            ))
            .with_code(REMOTE_PLATFORM_UNSUPPORTED)
            .with_retryable(false))
        }
    };
    Ok(target)
}

fn check_canceled(signal: Option<&AtomicBool>) -> ServiceResult<()> {
    if signal.is_some_and(|signal| signal.load(Ordering::SeqCst)) {
        let mut error = ServiceError::new("Source Server release resolution was canceled")
            .with_code(REMOTE_CONNECTION_CANCELED)
            .with_retryable(true);
        error.name = "AbortError".to_owned();
        Err(error)
    } else {
        Ok(())
    }
}

fn emit_log(options: &ReleaseResolveOptions, message: &str) {
    if let Some(sink) = &options.on_log {
        sink(TransportLogEvent {
            phase: "release".to_owned(),
            message: message.to_owned(),
            progress: None,
            level: None,
        });
    }
}

fn read_bounded_file(
    path: &Path,
    canonical_root: &Path,
    max_bytes: u64,
    context: &str,
    code: &str,
) -> ServiceResult<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).map_err(|_| {
        ServiceError::new(format!("{context}: file is unavailable"))
            .with_code(code)
            .with_retryable(false)
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ServiceError::new(format!("{context}: not a regular file"))
            .with_code(REMOTE_PERMISSION_DENIED)
            .with_retryable(false));
    }
    if metadata.len() > max_bytes {
        return Err(
            ServiceError::new(format!("{context}: file exceeds the size limit"))
                .with_code(code)
                .with_retryable(false),
        );
    }
    let canonical = fs::canonicalize(path).map_err(|_| {
        ServiceError::new(format!("{context}: file is unavailable"))
            .with_code(code)
            .with_retryable(false)
    })?;
    if canonical.parent() != Some(canonical_root) {
        return Err(
            ServiceError::new(format!("{context}: file escapes the bundle directory"))
                .with_code(REMOTE_PERMISSION_DENIED)
                .with_retryable(false),
        );
    }
    let mut file = File::open(&canonical).map_err(|_| {
        ServiceError::new(format!("{context}: file is unreadable"))
            .with_code(REMOTE_PERMISSION_DENIED)
            .with_retryable(false)
    })?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let mut chunk = [0u8; 8192];
    loop {
        let read = file.read(&mut chunk).map_err(|_| {
            ServiceError::new(format!("{context}: file read failed"))
                .with_code(code)
                .with_retryable(true)
        })?;
        if read == 0 {
            break;
        }
        if bytes.len() + read > max_bytes as usize {
            return Err(
                ServiceError::new(format!("{context}: file exceeds the size limit"))
                    .with_code(code)
                    .with_retryable(false),
            );
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(bytes)
}

fn hash_file(
    path: &Path,
    signal: Option<&AtomicBool>,
    max_archive_bytes: u64,
) -> ServiceResult<String> {
    let metadata = fs::symlink_metadata(path).map_err(|_| {
        ServiceError::new("Source Server release archive is unavailable")
            .with_code(REMOTE_DOWNLOAD_FAILED)
            .with_retryable(true)
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(
            ServiceError::new("Source Server release archive is not a regular file")
                .with_code(REMOTE_PERMISSION_DENIED)
                .with_retryable(false),
        );
    }
    if metadata.len() > max_archive_bytes {
        return Err(
            ServiceError::new("Source Server release archive exceeds the size limit")
                .with_code(REMOTE_SPACE_LIMIT_CODE)
                .with_retryable(false),
        );
    }
    let mut file = File::open(path).map_err(|_| {
        ServiceError::new("Source Server release archive is unreadable")
            .with_code(REMOTE_PERMISSION_DENIED)
            .with_retryable(false)
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        check_canceled(signal)?;
        let read = file.read(&mut buffer).map_err(|_| {
            ServiceError::new("Source Server release archive read failed")
                .with_code(REMOTE_DOWNLOAD_FAILED)
                .with_retryable(true)
        })?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > max_archive_bytes {
            return Err(
                ServiceError::new("Source Server release archive exceeds the size limit")
                    .with_code(REMOTE_SPACE_LIMIT_CODE)
                    .with_retryable(false),
            );
        }
        hasher.update(&buffer[..read]);
    }
    Ok(crate::sha256::encode_hex(&hasher.finalize()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicU64;
    use witcode_remote::model::{DockerTarget, ProfileTarget};

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "witcode-remote-host-release-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn probe(platform: &str, arch: &str) -> ProbeResult {
        ProbeResult {
            platform: platform.to_owned(),
            arch: arch.to_owned(),
            installed: true,
            install_path: Some("~/.witcode/server".to_owned()),
            installed_version: Some("4.1.0".to_owned()),
            installed_archive_sha256: None,
            downgraded_from: None,
            daemon_status: None,
        }
    }

    fn target() -> ProfileTarget {
        ProfileTarget::Docker(DockerTarget {
            container: "dev".to_owned(),
        })
    }

    struct Fixture {
        dir: TempDir,
        archive_bytes: Vec<u8>,
        archive_name: String,
        sha256: String,
    }

    impl Fixture {
        fn new(platform: &str, arch: &str) -> Self {
            let dir = TempDir::new();
            let target_key = release_target_for(&probe(platform, arch)).unwrap();
            let archive_name = format!("witcode-server-{target_key}.tar.gz");
            let archive_bytes = b"fake-source-server-archive-bytes".to_vec();
            let sha256 = crate::sha256::sha256_hex(&archive_bytes);
            fs::write(dir.path.join(&archive_name), &archive_bytes).unwrap();
            let descriptor = json!({
                "schemaVersion": 1,
                "version": "4.2.0",
                "archives": [{
                    "target": target_key,
                    "version": "4.2.0",
                    "fileName": archive_name,
                    "sha256": sha256,
                    "sizeBytes": archive_bytes.len(),
                    "urls": ["witcode-server-4.2.0.tar.gz"]
                }]
            });
            fs::write(
                dir.path.join(SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME),
                serde_json::to_vec_pretty(&descriptor).unwrap(),
            )
            .unwrap();
            Self {
                dir,
                archive_bytes,
                archive_name,
                sha256,
            }
        }
    }

    async fn resolve(
        resolver: &LocalReleaseResolver,
        probe: ProbeResult,
    ) -> ServiceResult<Option<ReleaseAsset>> {
        let resolve = LocalReleaseResolver::new(resolver.release_dir()).into_resolver();
        resolve(probe, target(), ReleaseResolveOptions::default()).await
    }

    #[tokio::test]
    async fn resolves_local_bundle_and_verifies_checksum() {
        let fixture = Fixture::new("linux", "x64");
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);
        let asset = resolve(&resolver, probe("linux", "x64"))
            .await
            .unwrap()
            .expect("release resolved");
        assert_eq!(asset.target, "linux-x64");
        assert_eq!(asset.version, "4.2.0");
        assert_eq!(asset.sha256, fixture.sha256);
        assert_eq!(asset.size_bytes, fixture.archive_bytes.len() as u64);
        assert_eq!(asset.urls, vec!["witcode-server-4.2.0.tar.gz".to_owned()]);
        let path = asset.local_archive_path.expect("local path");
        assert!(Path::new(&path).ends_with(&fixture.archive_name));
    }

    #[tokio::test]
    async fn missing_bundle_or_descriptor_reports_none() {
        let temp = TempDir::new();
        let missing = temp.path.join("missing");
        let resolver = LocalReleaseResolver::new(&missing);
        assert!(resolve(&resolver, probe("linux", "x64"))
            .await
            .unwrap()
            .is_none());

        let empty = TempDir::new();
        let resolver = LocalReleaseResolver::new(&empty.path);
        assert!(resolve(&resolver, probe("linux", "x64"))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn rejects_checksum_and_size_mismatches() {
        // Different length -> archive size mismatch.
        let fixture = Fixture::new("linux", "x64");
        fs::write(
            fixture.dir.path.join(&fixture.archive_name),
            b"tampered-bytes",
        )
        .unwrap();
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);
        let error = resolve(&resolver, probe("linux", "x64")).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_DOWNLOAD_FAILED));
        assert!(error.message.contains("size"), "{}", error.message);
        assert!(!error
            .message
            .contains(&fixture.dir.path.to_string_lossy().to_string()));

        // Same length, different contents -> SHA-256 checksum mismatch.
        let fixture = Fixture::new("linux", "x64");
        let tampered = vec![b'z'; fixture.archive_bytes.len()];
        assert_ne!(tampered, fixture.archive_bytes);
        fs::write(fixture.dir.path.join(&fixture.archive_name), tampered).unwrap();
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);
        let error = resolve(&resolver, probe("linux", "x64")).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_DOWNLOAD_FAILED));
        assert!(error.message.contains("checksum"), "{}", error.message);
        assert!(!error
            .message
            .contains(&fixture.dir.path.to_string_lossy().to_string()));
    }

    #[tokio::test]
    async fn metadata_only_preview_skips_missing_archive_and_install_requires_it() {
        let fixture = Fixture::new("linux", "x64");
        fs::remove_file(fixture.dir.path.join(&fixture.archive_name)).unwrap();
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);

        let release = LocalReleaseResolver::new(&fixture.dir.path).into_resolver();
        let asset = release(
            probe("linux", "x64"),
            target(),
            ReleaseResolveOptions {
                signal: None,
                on_log: None,
                metadata_only: true,
            },
        )
        .await
        .unwrap()
        .expect("metadata-only preview must not require the archive");
        assert!(asset.local_archive_path.is_none());
        assert_eq!(asset.target, "linux-x64");
        assert_eq!(asset.version, "4.2.0");
        assert_eq!(asset.sha256, fixture.sha256);
        assert_eq!(asset.size_bytes, fixture.archive_bytes.len() as u64);
        assert_eq!(asset.urls, vec!["witcode-server-4.2.0.tar.gz".to_owned()]);

        // A full install resolution on the same fixture still fails closed.
        let error = resolve(&resolver, probe("linux", "x64")).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_DOWNLOAD_FAILED));
        assert!(error.message.contains("missing"), "{}", error.message);
    }

    #[tokio::test]
    async fn metadata_only_still_enforces_descriptor_fields_and_archive_limit() {
        let temp = TempDir::new();
        fs::write(
            temp.path.join(SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME),
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "version": "4.2.0",
                "archives": [{
                    "target": "linux-x64",
                    "version": "4.2.0",
                    "fileName": "witcode-server-linux-x64.tar.gz",
                    "sha256": "a".repeat(64),
                    "sizeBytes": 8,
                    "urls": ["https://example.com/a.tar.gz?x=1"]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let release = LocalReleaseResolver::new(&temp.path).into_resolver();
        let error = release(
            probe("linux", "x64"),
            target(),
            ReleaseResolveOptions {
                signal: None,
                on_log: None,
                metadata_only: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_INSTALL_FAILED));

        let fixture = Fixture::new("linux", "x64");
        let release = LocalReleaseResolver::new(&fixture.dir.path)
            .with_limits(ReleaseLimits {
                max_descriptor_bytes: ReleaseLimits::default().max_descriptor_bytes,
                max_archive_bytes: 4,
            })
            .into_resolver();
        let error = release(
            probe("linux", "x64"),
            target(),
            ReleaseResolveOptions {
                signal: None,
                on_log: None,
                metadata_only: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_SPACE_LIMIT_CODE));
    }

    #[test]
    fn accepts_safe_release_urls_and_rejects_unsafe_forms() {
        for valid in [
            "https://releases.example.com/witcode-server-4.2.0.tar.gz",
            "http://127.0.0.1:8080/download/witcode-server-linux-x64.tar.gz",
            "witcode-server-4.2.0.tar.gz",
            "releases/4.2.0/witcode-server-linux-x64.tar.gz",
            "https://example.com/a.tar.gz",
            "x",
        ] {
            assert!(valid_release_url(valid), "expected valid: {valid}");
        }
        for invalid in [
            "https://user@example.com/a.tar.gz",
            "https://example.com/a.tar.gz?x=1",
            "https://example.com/a.tar.gz#frag",
            "https://example.com\\a.tar.gz",
            "HTTPS://example.com/a.tar.gz",
            "https://",
            "/abs/path",
            "../escape",
            "a//b",
            "a/./b",
            "a/b\\c",
            "ftp://example.com/a",
            "https://example.com:99999/a",
            "https://example.com/a b.tar.gz",
            "",
        ] {
            assert!(!valid_release_url(invalid), "expected invalid: {invalid}");
        }
    }

    #[tokio::test]
    async fn rejects_descriptor_with_unsafe_release_url() {
        let fixture = Fixture::new("linux", "x64");
        let descriptor = json!({
            "schemaVersion": 1,
            "version": "4.2.0",
            "archives": [{
                "target": "linux-x64",
                "version": "4.2.0",
                "fileName": fixture.archive_name.clone(),
                "sha256": fixture.sha256.clone(),
                "sizeBytes": fixture.archive_bytes.len(),
                "urls": ["https://user@example.com/witcode-server-4.2.0.tar.gz"]
            }]
        });
        fs::write(
            fixture
                .dir
                .path
                .join(SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME),
            serde_json::to_vec(&descriptor).unwrap(),
        )
        .unwrap();
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);
        let error = resolve(&resolver, probe("linux", "x64")).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_INSTALL_FAILED));
    }

    #[tokio::test]
    async fn cancellation_during_archive_hash_is_reported() {
        let fixture = Fixture::new("linux", "x64");
        let signal = Arc::new(AtomicBool::new(false));
        let log_signal = Arc::clone(&signal);
        let release = LocalReleaseResolver::new(&fixture.dir.path).into_resolver();
        let error = release(
            probe("linux", "x64"),
            target(),
            ReleaseResolveOptions {
                signal: Some(Arc::clone(&signal)),
                on_log: Some(Arc::new(move |event| {
                    if event.message.contains("Verifying") {
                        log_signal.store(true, Ordering::SeqCst);
                    }
                })),
                metadata_only: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_CANCELED));
    }

    #[tokio::test]
    async fn rejects_unsafe_or_malformed_descriptors() {
        let cases: Vec<(Json, &str)> = vec![
            (
                json!({
                    "schemaVersion": 2,
                    "version": "4.2.0",
                    "archives": []
                }),
                "schema",
            ),
            (
                json!({
                    "schemaVersion": 1,
                    "version": "4.2.0",
                    "archives": [{
                        "target": "linux-x64",
                        "version": "4.1.0",
                        "fileName": "witcode-server-linux-x64.tar.gz",
                        "sha256": "a".repeat(64),
                        "sizeBytes": 1,
                        "urls": ["x"]
                    }]
                }),
                "archive version",
            ),
            (
                json!({
                    "schemaVersion": 1,
                    "version": "4.2.0",
                    "archives": [{
                        "target": "linux-x64",
                        "version": "4.2.0",
                        "fileName": "../witcode-server-linux-x64.tar.gz",
                        "sha256": "a".repeat(64),
                        "sizeBytes": 1,
                        "urls": ["x"]
                    }]
                }),
                "traversal fileName",
            ),
            (
                json!({
                    "schemaVersion": 1,
                    "version": "4.2.0",
                    "archives": [{
                        "target": "linux-x64",
                        "version": "4.2.0",
                        "fileName": "witcode-server-linux-x64.tar.gz",
                        "sha256": "A".repeat(64),
                        "sizeBytes": 1,
                        "urls": ["x"]
                    }]
                }),
                "uppercase sha",
            ),
            (
                json!({
                    "schemaVersion": 1,
                    "version": "4.2.0",
                    "extra": true,
                    "archives": [{
                        "target": "linux-x64",
                        "version": "4.2.0",
                        "fileName": "witcode-server-linux-x64.tar.gz",
                        "sha256": "a".repeat(64),
                        "sizeBytes": 1,
                        "urls": ["x"]
                    }]
                }),
                "unknown field",
            ),
        ];
        for (descriptor, label) in cases {
            let temp = TempDir::new();
            fs::write(
                temp.path.join(SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME),
                serde_json::to_vec(&descriptor).unwrap(),
            )
            .unwrap();
            let resolver = LocalReleaseResolver::new(&temp.path);
            let error = resolve(&resolver, probe("linux", "x64")).await.unwrap_err();
            assert_eq!(
                error.code.as_deref(),
                Some(REMOTE_INSTALL_FAILED),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_unsupported_target_and_cancellation() {
        let fixture = Fixture::new("linux", "x64");
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);
        let error = resolve(&resolver, probe("windows", "x64"))
            .await
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_PLATFORM_UNSUPPORTED));

        let release = LocalReleaseResolver::new(&fixture.dir.path).into_resolver();
        let signal = Arc::new(AtomicBool::new(true));
        let error = release(
            probe("linux", "x64"),
            target(),
            ReleaseResolveOptions {
                signal: Some(signal),
                on_log: None,
                metadata_only: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_CONNECTION_CANCELED));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlink_archive_and_descriptor() {
        use std::os::unix::fs::symlink;
        // Archive symlink pointing outside the bundle directory.
        let fixture = Fixture::new("linux", "x64");
        let outside = TempDir::new();
        let real = outside.path.join("real.tar.gz");
        fs::write(&real, &fixture.archive_bytes).unwrap();
        let link = fixture.dir.path.join(&fixture.archive_name);
        fs::remove_file(&link).unwrap();
        symlink(&real, &link).unwrap();
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);
        let error = resolve(&resolver, probe("linux", "x64")).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_PERMISSION_DENIED));

        // Descriptor symlink pointing at a real descriptor outside the bundle directory.
        let fixture = Fixture::new("linux", "x64");
        let outside = TempDir::new();
        let real_descriptor = outside.path.join("real-release.json");
        let descriptor_path = fixture
            .dir
            .path
            .join(SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME);
        fs::rename(&descriptor_path, &real_descriptor).unwrap();
        symlink(&real_descriptor, &descriptor_path).unwrap();
        let resolver = LocalReleaseResolver::new(&fixture.dir.path);
        let error = resolve(&resolver, probe("linux", "x64")).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some(REMOTE_PERMISSION_DENIED));
    }
}
