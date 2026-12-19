#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use witcode_preinstalled::{
    CancellationToken, DownloadFuture, DownloadOptions, DownloadOutcome, DownloadTransport,
    IoStage, PreinstalledError, PreinstalledErrorKind, PreinstalledToolArch,
    PreinstalledToolArchiveIdentity, PreinstalledToolConfiguration, PreinstalledToolEntry,
    PreinstalledToolEnv, PreinstalledToolManifest, PreinstalledToolPlatform,
    PreinstalledToolPlatformTarget, PreinstalledToolResourceArchive, PreinstalledToolRuntimeCheck,
    PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "witcode-preinstalled-test-{label}-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn child(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let slice: &[u8] = digest.as_ref();
    slice.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn current_platform() -> (PreinstalledToolPlatform, PreinstalledToolArch) {
    (
        PreinstalledToolPlatform::current().expect("current platform"),
        PreinstalledToolArch::current().expect("current arch"),
    )
}

pub fn target_relative_path(name: &str) -> String {
    if cfg!(windows) {
        format!("bin/{name}.cmd")
    } else {
        format!("bin/{name}")
    }
}

pub fn marker_output(marker: &str) -> Vec<u8> {
    if cfg!(windows) {
        format!("@echo off\r\necho {marker}\r\n").into_bytes()
    } else {
        format!("#!/bin/sh\necho {marker}\n").into_bytes()
    }
}

pub fn identity_bytes(tool_id: &str, resource_id: &str, version: &str) -> Vec<u8> {
    let (platform, arch) = current_platform();
    let identity = PreinstalledToolArchiveIdentity {
        schema_version: 1,
        tool_id: tool_id.to_owned(),
        resource_id: resource_id.to_owned(),
        version: version.to_owned(),
        platforms: vec![PreinstalledToolPlatformTarget { platform, arch }],
        binary_arch: arch,
    };
    serde_json::to_vec_pretty(&identity).expect("serialize identity")
}

pub fn build_archive_with_files(files: &[(String, Vec<u8>, u32)]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (path, data, mode) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(*mode);
        header.set_mtime(0);
        builder
            .append_data(&mut header, path, data.as_slice())
            .expect("append tar entry");
    }
    let encoder = builder.into_inner().expect("finish tar");
    encoder.finish().expect("finish gzip")
}

pub struct BuiltArchive {
    pub bytes: Vec<u8>,
    pub target: String,
    pub installed_size_bytes: u64,
}

pub fn build_tool_archive(
    tool_id: &str,
    resource_id: &str,
    version: &str,
    marker: &str,
) -> BuiltArchive {
    let target = target_relative_path("tool");
    let identity = identity_bytes(tool_id, resource_id, version);
    let target_bytes = marker_output(marker);
    let installed_size_bytes = (identity.len() + target_bytes.len()) as u64;
    let bytes = build_archive_with_files(&[
        (
            PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE.to_owned(),
            identity,
            0o644,
        ),
        (target.clone(), target_bytes, 0o755),
    ]);
    BuiltArchive {
        bytes,
        target,
        installed_size_bytes,
    }
}

pub fn make_manifest(
    tool_id: &str,
    resource_id: &str,
    version: &str,
    marker: &str,
    download_urls: Option<Vec<String>>,
) -> (PreinstalledToolManifest, BuiltArchive) {
    let (platform, arch) = current_platform();
    let built = build_tool_archive(tool_id, resource_id, version, marker);
    let archive_path = format!("archives/{resource_id}.tar.gz");
    let download_urls = download_urls
        .unwrap_or_else(|| vec![format!("https://downloads.example.test/{archive_path}")]);
    let manifest = PreinstalledToolManifest {
        tool_id: tool_id.to_owned(),
        resource_id: resource_id.to_owned(),
        version: version.to_owned(),
        platforms: vec![PreinstalledToolPlatformTarget { platform, arch }],
        binary_arch: arch,
        installed_size_bytes: built.installed_size_bytes,
        required_files: vec![built.target.clone()],
        rewrite: None,
        entries: vec![PreinstalledToolEntry {
            name: "tool".to_owned(),
            target: built.target.clone(),
            args: Vec::new(),
            env: vec![PreinstalledToolEnv::Set {
                name: "WITCODE_TEST_ENV".to_owned(),
                value: "1".to_owned(),
            }],
        }],
        runtime_checks: vec![PreinstalledToolRuntimeCheck {
            entry: "tool".to_owned(),
            args: Vec::new(),
            expected_output: marker.to_owned(),
            timeout_ms: 15_000,
        }],
        archive: PreinstalledToolResourceArchive {
            format: "tar.gz".to_owned(),
            size_bytes: built.bytes.len() as u64,
            sha256: sha256_hex(&built.bytes),
            path: archive_path,
        },
        download_urls,
    };
    (manifest, built)
}

pub fn make_configuration(
    tool_id: &str,
    resource_id: &str,
    version: &str,
    marker: &str,
) -> (PreinstalledToolConfiguration, BuiltArchive) {
    let (manifest, built) = make_manifest(tool_id, resource_id, version, marker, None);
    let display_name = tool_id.to_owned();
    (
        PreinstalledToolConfiguration {
            tool_id: tool_id.to_owned(),
            display_name,
            manifest: Some(manifest),
        },
        built,
    )
}

#[derive(Clone)]
pub enum FakeBehavior {
    Bytes {
        bytes: Vec<u8>,
        chunk_size: Option<usize>,
    },
    Fail(PreinstalledErrorKind),
    Hang,
}

pub fn fake_error(kind: PreinstalledErrorKind) -> PreinstalledError {
    match kind {
        PreinstalledErrorKind::Network => PreinstalledError::network("fake"),
        PreinstalledErrorKind::Interrupted => PreinstalledError::interrupted(),
        PreinstalledErrorKind::DiskSpace => PreinstalledError::disk_space("fake"),
        PreinstalledErrorKind::Checksum => PreinstalledError::checksum("fake"),
        PreinstalledErrorKind::Extract => PreinstalledError::extract("fake"),
        PreinstalledErrorKind::Runtime => PreinstalledError::runtime("fake"),
        PreinstalledErrorKind::Unsupported => PreinstalledError::unsupported("fake"),
        other => PreinstalledError::storage(format!("fake-{}", other.debug_name())),
    }
}

#[derive(Clone)]
pub struct FakeTransport {
    behaviors: Arc<Mutex<HashMap<String, FakeBehavior>>>,
    default_behavior: Arc<Mutex<Option<FakeBehavior>>>,
    calls: Arc<Mutex<Vec<String>>>,
    started_tx: Arc<watch::Sender<usize>>,
}

impl FakeTransport {
    pub fn new() -> Self {
        let (started_tx, _) = watch::channel(0usize);
        Self {
            behaviors: Arc::new(Mutex::new(HashMap::new())),
            default_behavior: Arc::new(Mutex::new(None)),
            calls: Arc::new(Mutex::new(Vec::new())),
            started_tx: Arc::new(started_tx),
        }
    }

    pub fn with_behavior(&self, url: &str, behavior: FakeBehavior) -> Self {
        self.behaviors
            .lock()
            .expect("lock behaviors")
            .insert(url.to_owned(), behavior);
        self.clone()
    }

    pub fn with_default(&self, behavior: FakeBehavior) -> Self {
        *self.default_behavior.lock().expect("lock default") = Some(behavior);
        self.clone()
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("lock calls").clone()
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().expect("lock calls").len()
    }

    pub async fn wait_for_calls(&self, count: usize) {
        let mut receiver = self.started_tx.subscribe();
        while *receiver.borrow() < count {
            if receiver.changed().await.is_err() {
                break;
            }
        }
    }
}

impl DownloadTransport for FakeTransport {
    fn download<'a>(
        &'a self,
        url: &'a str,
        destination: &'a Path,
        options: &'a DownloadOptions,
        cancel: &'a CancellationToken,
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> DownloadFuture<'a> {
        let behavior = {
            let mut calls = self.calls.lock().expect("lock calls");
            calls.push(url.to_owned());
            let count = calls.len();
            let _ = self.started_tx.send_replace(count);
            let behaviors = self.behaviors.lock().expect("lock behaviors");
            let default = self.default_behavior.lock().expect("lock default").clone();
            behaviors.get(url).cloned().or(default)
        };
        Box::pin(async move {
            match behavior {
                Some(FakeBehavior::Fail(kind)) => Err(fake_error(kind)),
                Some(FakeBehavior::Hang) => {
                    cancel.cancelled().await;
                    Err(PreinstalledError::interrupted())
                }
                Some(FakeBehavior::Bytes { bytes, chunk_size }) => {
                    if cancel.is_cancelled() {
                        return Err(PreinstalledError::interrupted());
                    }
                    if bytes.len() as u64 > options.max_bytes {
                        return Err(PreinstalledError::checksum(
                            "response exceeds expected archive size",
                        ));
                    }
                    let mut file = tokio::fs::File::create(destination)
                        .await
                        .map_err(|error| PreinstalledError::from_io(IoStage::Download, &error))?;
                    progress(0);
                    let chunk_size = chunk_size.unwrap_or(64 * 1024).max(1);
                    let mut written = 0u64;
                    for chunk in bytes.chunks(chunk_size) {
                        if cancel.is_cancelled() {
                            drop(file);
                            let _ = tokio::fs::remove_file(destination).await;
                            return Err(PreinstalledError::interrupted());
                        }
                        if let Err(error) = file.write_all(chunk).await {
                            drop(file);
                            let _ = tokio::fs::remove_file(destination).await;
                            return Err(PreinstalledError::from_io(IoStage::Download, &error));
                        }
                        written += chunk.len() as u64;
                        progress(written);
                    }
                    if let Err(error) = file.flush().await {
                        drop(file);
                        let _ = tokio::fs::remove_file(destination).await;
                        return Err(PreinstalledError::from_io(IoStage::Download, &error));
                    }
                    if let Err(error) = file.sync_all().await {
                        drop(file);
                        let _ = tokio::fs::remove_file(destination).await;
                        return Err(PreinstalledError::from_io(IoStage::Download, &error));
                    }
                    Ok(DownloadOutcome {
                        bytes_written: written,
                    })
                }
                None => Err(PreinstalledError::network("no fake behavior configured")),
            }
        })
    }
}

pub struct RawTarEntry {
    pub name: String,
    pub typeflag: u8,
    pub data: Vec<u8>,
    pub linkname: String,
    pub mode: u32,
}

impl RawTarEntry {
    pub fn file(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_owned(),
            typeflag: b'0',
            data: data.to_vec(),
            linkname: String::new(),
            mode: 0o644,
        }
    }

    pub fn typed(name: &str, typeflag: u8, linkname: &str) -> Self {
        Self {
            name: name.to_owned(),
            typeflag,
            data: Vec::new(),
            linkname: linkname.to_owned(),
            mode: 0o777,
        }
    }
}

fn write_octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let mut remaining = value;
    for index in (0..digits).rev() {
        field[index] = b'0' + (remaining & 7) as u8;
        remaining >>= 3;
    }
    field[digits] = 0;
}

pub fn build_raw_tar_gz(entries: &[RawTarEntry]) -> Vec<u8> {
    let mut tar_bytes: Vec<u8> = Vec::new();
    for entry in entries {
        let mut header = [0u8; 512];
        let name = entry.name.as_bytes();
        assert!(name.len() < 100, "test tar name too long");
        header[..name.len()].copy_from_slice(name);
        write_octal(&mut header[100..108], u64::from(entry.mode));
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], entry.data.len() as u64);
        write_octal(&mut header[136..148], 0);
        header[156] = entry.typeflag;
        let link = entry.linkname.as_bytes();
        assert!(link.len() < 100, "test tar link too long");
        if !link.is_empty() {
            header[157..157 + link.len()].copy_from_slice(link);
        }
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        for byte in &mut header[148..156] {
            *byte = b' ';
        }
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum_field = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_field.as_bytes());
        tar_bytes.extend_from_slice(&header);
        if !entry.data.is_empty() {
            tar_bytes.extend_from_slice(&entry.data);
            let remainder = entry.data.len() % 512;
            if remainder != 0 {
                tar_bytes.extend(std::iter::repeat_n(0u8, 512 - remainder));
            }
        }
    }
    tar_bytes.extend_from_slice(&[0u8; 1024]);
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&tar_bytes).expect("gzip tar");
    encoder.finish().expect("finish gzip")
}
