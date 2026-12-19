mod common;

use std::fs;

use common::{
    build_archive_with_files, build_raw_tar_gz, current_platform, identity_bytes, TestDir,
};
use witcode_preinstalled::{
    extract_tar_gz, verify_archive_file, verify_required_files, ArchiveIdentityExpectation,
    ArchiveLimits, CancellationToken, ExtractOptions, PreinstalledToolErrorCode,
    PreinstalledToolPlatformTarget, PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE,
};

fn identity_for(tool_id: &str, resource_id: &str, version: &str) -> ArchiveIdentityExpectation {
    let (platform, arch) = current_platform();
    ArchiveIdentityExpectation {
        tool_id: tool_id.to_owned(),
        resource_id: resource_id.to_owned(),
        version: version.to_owned(),
        platforms: vec![PreinstalledToolPlatformTarget { platform, arch }],
        binary_arch: arch,
    }
}

fn extract_with_identity(
    archive_bytes: &[u8],
    dir: &TestDir,
    limit: u64,
) -> Result<witcode_preinstalled::ExtractedArchive, witcode_preinstalled::PreinstalledError> {
    let archive_path = dir.child("archive.tar.gz");
    fs::write(&archive_path, archive_bytes).expect("write archive");
    let dest = dir.child("dest");
    let cancel = CancellationToken::new();
    let identity = identity_for("tool-a", "tool-a-1.0.0", "1.0.0");
    let options = ExtractOptions {
        limits: ArchiveLimits::new(limit),
        cancel: &cancel,
        identity: Some(&identity),
    };
    extract_tar_gz(&archive_path, &dest, &options)
}

fn extract_raw(
    entries: &[common::RawTarEntry],
    dir: &TestDir,
    limit: u64,
) -> Result<witcode_preinstalled::ExtractedArchive, witcode_preinstalled::PreinstalledError> {
    let bytes = build_raw_tar_gz(entries);
    extract_with_identity(&bytes, dir, limit)
}

#[test]
fn valid_archive_extracts_and_verifies_identity_and_required_files() {
    let dir = TestDir::new("archive-valid");
    let identity = identity_bytes("tool-a", "tool-a-1.0.0", "1.0.0");
    let payload = b"tool-binary-content".to_vec();
    let archive = build_archive_with_files(&[
        (
            PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE.to_owned(),
            identity.clone(),
            0o644,
        ),
        ("bin/tool".to_owned(), payload.clone(), 0o755),
    ]);
    let extracted = extract_with_identity(&archive, &dir, 10_000).expect("extract");
    assert_eq!(extracted.file_count, 2);
    assert_eq!(
        extracted.total_bytes,
        (identity.len() + payload.len()) as u64
    );
    let dest = dir.child("dest");
    assert_eq!(fs::read(dest.join("bin/tool")).expect("read tool"), payload);
    verify_required_files(&dest, &["bin/tool".to_owned()]).expect("required file present");
    let missing = verify_required_files(&dest, &["bin/missing".to_owned()]).unwrap_err();
    assert_eq!(missing.code(), PreinstalledToolErrorCode::Extract);
}

#[test]
fn extracts_directory_entries_with_trailing_slash() {
    let dir = TestDir::new("archive-dir");
    let identity = identity_bytes("tool-a", "tool-a-1.0.0", "1.0.0");
    let entries = vec![
        common::RawTarEntry {
            name: "bin/".to_owned(),
            typeflag: b'5',
            data: Vec::new(),
            linkname: String::new(),
            mode: 0o755,
        },
        common::RawTarEntry::file(PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE, &identity),
        common::RawTarEntry::file("bin/tool", b"body"),
    ];
    let extracted = extract_raw(&entries, &dir, 10_000).expect("extract dir entries");
    assert_eq!(extracted.file_count, 2);
    assert_eq!(extracted.directory_count, 1);
    assert_eq!(
        fs::read(dir.child("dest").join("bin/tool")).expect("read"),
        b"body"
    );
}

#[test]
fn rejects_parent_traversal_and_unsafe_paths() {
    for name in [
        "../evil.txt",
        "/abs.txt",
        "a/../../evil.txt",
        "a//b.txt",
        "a\\b.txt",
        "C:/evil.txt",
        "a/./b.txt",
        "./dot.txt",
        "trailing/",
    ] {
        let dir = TestDir::new("archive-unsafe-path");
        let result = extract_raw(&[common::RawTarEntry::file(name, b"evil")], &dir, 10_000);
        let error = result.expect_err("unsafe path must be rejected");
        assert_eq!(
            error.code(),
            PreinstalledToolErrorCode::Extract,
            "path {name}"
        );
        assert!(!dir.child("evil.txt").exists());
        assert!(!dir.path().join("evil.txt").exists());
    }
}

#[test]
fn rejects_symlink_hardlink_and_special_files() {
    for (typeflag, label) in [
        (b'2', "symlink"),
        (b'1', "hardlink"),
        (b'6', "fifo"),
        (b'3', "char-device"),
        (b'4', "block-device"),
    ] {
        let dir = TestDir::new("archive-special");
        let entry = common::RawTarEntry::typed("link", typeflag, "target");
        let result = extract_raw(&[entry], &dir, 10_000);
        let error = result.expect_err(label);
        assert_eq!(error.code(), PreinstalledToolErrorCode::Extract, "{label}");
        let link_path = dir.child("dest").join("link");
        assert!(
            fs::symlink_metadata(&link_path).is_err(),
            "{label} created a file"
        );
    }
}

#[test]
fn rejects_duplicate_paths() {
    let dir = TestDir::new("archive-duplicate");
    let entries = vec![
        common::RawTarEntry::file("bin/tool", b"one"),
        common::RawTarEntry::file("bin/tool", b"two"),
    ];
    let error = extract_raw(&entries, &dir, 10_000).expect_err("duplicate");
    assert_eq!(error.code(), PreinstalledToolErrorCode::Extract);
}

#[test]
fn rejects_extracted_size_over_limit() {
    let dir = TestDir::new("archive-size");
    let entries = vec![
        common::RawTarEntry::file("bin/a", &[b'a'; 100]),
        common::RawTarEntry::file("bin/b", &[b'b'; 100]),
    ];
    let error = extract_raw(&entries, &dir, 150).expect_err("size limit");
    assert_eq!(error.code(), PreinstalledToolErrorCode::Extract);
}

#[test]
fn rejects_missing_or_mismatched_identity() {
    let dir = TestDir::new("archive-identity-missing");
    let archive = build_archive_with_files(&[("bin/tool".to_owned(), b"x".to_vec(), 0o755)]);
    let error = extract_with_identity(&archive, &dir, 10_000).expect_err("missing identity");
    assert_eq!(error.code(), PreinstalledToolErrorCode::Extract);

    let dir = TestDir::new("archive-identity-mismatch");
    let wrong_identity = identity_bytes("tool-a", "tool-a-9.9.9", "9.9.9");
    let archive = build_archive_with_files(&[
        (
            PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE.to_owned(),
            wrong_identity,
            0o644,
        ),
        ("bin/tool".to_owned(), b"x".to_vec(), 0o755),
    ]);
    let error = extract_with_identity(&archive, &dir, 10_000).expect_err("identity mismatch");
    assert_eq!(error.code(), PreinstalledToolErrorCode::Extract);
}

#[test]
fn rejects_garbage_archives_with_extract_code() {
    let dir = TestDir::new("archive-garbage");
    let error = extract_with_identity(b"not a gzip stream", &dir, 10_000).expect_err("garbage");
    assert_eq!(error.code(), PreinstalledToolErrorCode::Extract);
}

#[test]
fn verify_archive_file_checks_sha_size_and_cancel() {
    let dir = TestDir::new("verify");
    let path = dir.child("archive.tar.gz");
    let bytes = b"expected archive bytes";
    fs::write(&path, bytes).expect("write");
    let cancel = CancellationToken::new();
    let good_sha = common::sha256_hex(bytes);
    verify_archive_file(&path, bytes.len() as u64, &good_sha, &cancel).expect("valid");

    let wrong_sha = common::sha256_hex(b"other");
    let error = verify_archive_file(&path, bytes.len() as u64, &wrong_sha, &cancel).unwrap_err();
    assert_eq!(error.code(), PreinstalledToolErrorCode::Checksum);

    let error = verify_archive_file(&path, bytes.len() as u64 + 1, &good_sha, &cancel).unwrap_err();
    assert_eq!(error.code(), PreinstalledToolErrorCode::Checksum);

    let error = verify_archive_file(&path, bytes.len() as u64 - 1, &good_sha, &cancel).unwrap_err();
    assert_eq!(error.code(), PreinstalledToolErrorCode::Checksum);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = verify_archive_file(&path, bytes.len() as u64, &good_sha, &cancelled).unwrap_err();
    assert_eq!(error.code(), PreinstalledToolErrorCode::Interrupted);
}

#[test]
fn extract_observes_pre_cancelled_token() {
    let dir = TestDir::new("extract-cancel");
    let identity = identity_bytes("tool-a", "tool-a-1.0.0", "1.0.0");
    let archive = build_archive_with_files(&[
        (
            PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE.to_owned(),
            identity,
            0o644,
        ),
        ("bin/tool".to_owned(), vec![0u8; 1024], 0o755),
    ]);
    let archive_path = dir.child("archive.tar.gz");
    fs::write(&archive_path, archive).expect("write");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let identity_expectation = identity_for("tool-a", "tool-a-1.0.0", "1.0.0");
    let options = ExtractOptions {
        limits: ArchiveLimits::new(10_000),
        cancel: &cancel,
        identity: Some(&identity_expectation),
    };
    let error = extract_tar_gz(&archive_path, &dir.child("dest"), &options).expect_err("cancelled");
    assert_eq!(error.code(), PreinstalledToolErrorCode::Interrupted);
}
