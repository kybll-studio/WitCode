mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{
    build_archive_with_files, build_tool_archive, current_platform, identity_bytes,
    make_configuration, make_manifest, marker_output, sha256_hex, target_relative_path,
    FakeBehavior, FakeTransport, TestDir,
};
use tokio::sync::broadcast;
use witcode_preinstalled::{
    InstallProgress, Installer, InstallerEvent, InstallerOptions, ManifestInput,
    PreinstalledErrorKind, PreinstalledToolConfiguration, PreinstalledToolErrorCode,
    PreinstalledToolInstallation, PreinstalledToolManifest, PreinstalledToolPhase,
    PreinstalledToolPlatformTarget, PreinstalledToolResourceArchive, PreinstalledToolRewriteMode,
    PreinstalledToolRewriteRule, PreinstalledToolRuntimeCheck, PreinstalledToolState,
    PreinstalledToolStatus, PreinstalledToolsCommand, PreinstalledToolsPaths,
    PreinstalledToolsRelease, PreinstalledToolsState, ToolUsageGuard,
    PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE,
};

fn base_options(
    dir: &TestDir,
    configs: Option<Vec<PreinstalledToolConfiguration>>,
    transport: Arc<dyn witcode_preinstalled::DownloadTransport>,
) -> InstallerOptions {
    InstallerOptions::new(
        dir.path().to_path_buf(),
        PreinstalledToolsRelease::Production,
        ManifestInput::Configurations(configs),
        transport,
    )
    .with_progress_interval_bytes(0)
    .with_idle_timeout(Duration::from_secs(5))
}

fn fake_with_bytes(archive: &[u8]) -> FakeTransport {
    FakeTransport::new().with_default(FakeBehavior::Bytes {
        bytes: archive.to_vec(),
        chunk_size: None,
    })
}

fn fake_with_bytes_chunked(archive: &[u8], chunk_size: usize) -> FakeTransport {
    FakeTransport::new().with_default(FakeBehavior::Bytes {
        bytes: archive.to_vec(),
        chunk_size: Some(chunk_size),
    })
}

fn tool_state<'a>(state: &'a PreinstalledToolsState, tool_id: &str) -> &'a PreinstalledToolState {
    state
        .tools
        .iter()
        .find(|tool| tool.tool_id == tool_id)
        .expect("tool state present")
}

fn drain_events(receiver: &mut broadcast::Receiver<InstallerEvent>) -> Vec<InstallerEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

#[derive(Debug, PartialEq, Eq)]
enum ProgressStep {
    Phase(PreinstalledToolPhase, u64),
    Download(u64),
    Completed,
    Failed(PreinstalledToolErrorCode),
}

fn progress_steps(events: &[InstallerEvent], tool_id: &str) -> Vec<ProgressStep> {
    events
        .iter()
        .filter_map(|event| match event {
            InstallerEvent::Progress(progress) => match progress {
                InstallProgress::Phase {
                    tool_id: id,
                    phase,
                    downloaded_bytes,
                    ..
                } if id == tool_id => Some(ProgressStep::Phase(*phase, *downloaded_bytes)),
                InstallProgress::Download {
                    tool_id: id,
                    downloaded_bytes,
                    ..
                } if id == tool_id => Some(ProgressStep::Download(*downloaded_bytes)),
                InstallProgress::Completed { tool_id: id, .. } if id == tool_id => {
                    Some(ProgressStep::Completed)
                }
                InstallProgress::Failed {
                    tool_id: id, error, ..
                } if id == tool_id => Some(ProgressStep::Failed(*error)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn last_state(events: &[InstallerEvent]) -> Option<PreinstalledToolsState> {
    events.iter().rev().find_map(|event| match event {
        InstallerEvent::State(state) => Some(state.clone()),
        _ => None,
    })
}

struct TestUsageGuard {
    in_use: AtomicBool,
}

impl TestUsageGuard {
    fn new(in_use: bool) -> Self {
        Self {
            in_use: AtomicBool::new(in_use),
        }
    }

    fn set(&self, in_use: bool) {
        self.in_use.store(in_use, Ordering::SeqCst);
    }
}

impl ToolUsageGuard for TestUsageGuard {
    fn is_in_use(&self, _tool_id: &str) -> bool {
        self.in_use.load(Ordering::SeqCst)
    }
}

fn production_paths(dir: &TestDir) -> PreinstalledToolsPaths {
    PreinstalledToolsPaths::resolve(dir.path(), PreinstalledToolsRelease::Production)
        .expect("paths")
}

fn entry_file_name(bin_dir: &std::path::Path, entry_name: &str) -> PathBuf {
    if cfg!(windows) {
        bin_dir.join(format!("{entry_name}.cmd"))
    } else {
        bin_dir.join(entry_name)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_reports_progress_in_order_and_writes_atomic_layout() {
    let dir = TestDir::new("flow-install");
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let archive_len = built.bytes.len();
    let transport = Arc::new(fake_with_bytes_chunked(&built.bytes, 64));
    let runtime = Installer::start(base_options(&dir, Some(vec![config]), transport.clone()))
        .await
        .expect("start");
    let mut events_rx = runtime.subscribe();

    let ack = runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare accepted");
    let ack_tool = tool_state(&ack, "tool-a");
    assert_eq!(ack_tool.status, PreinstalledToolStatus::Preparing);
    assert_eq!(ack_tool.phase, Some(PreinstalledToolPhase::Queued));
    assert_eq!(ack_tool.installed, None);
    assert_eq!(
        ack_tool
            .target
            .as_ref()
            .map(|target| target.resource_id.as_str()),
        Some("tool-a-1.0.0")
    );

    runtime.wait_for_tool("tool-a").await;
    let events = drain_events(&mut events_rx);
    let steps = progress_steps(&events, "tool-a");
    assert_eq!(
        steps.first(),
        Some(&ProgressStep::Phase(PreinstalledToolPhase::Queued, 0))
    );
    assert_eq!(
        steps.get(1),
        Some(&ProgressStep::Phase(PreinstalledToolPhase::Downloading, 0))
    );
    let download_count = steps
        .iter()
        .filter(|step| matches!(step, ProgressStep::Download(_)))
        .count();
    assert!(
        download_count > 1,
        "expected multiple download progress events: {steps:?}"
    );
    let last_download = steps
        .iter()
        .rev()
        .find_map(|step| match step {
            ProgressStep::Download(bytes) => Some(*bytes),
            _ => None,
        })
        .expect("download progress");
    assert_eq!(last_download, archive_len as u64);
    let tail = &steps[steps.len() - 4..];
    assert_eq!(
        tail,
        &[
            ProgressStep::Phase(PreinstalledToolPhase::Verifying, 0),
            ProgressStep::Phase(PreinstalledToolPhase::Extracting, 0),
            ProgressStep::Phase(PreinstalledToolPhase::Checking, 0),
            ProgressStep::Completed,
        ]
    );

    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Ready);
    assert_eq!(tool.phase, None);
    assert_eq!(tool.error, None);
    assert!(!tool.entry_out_of_sync);
    assert!(tool.agent_enabled);
    assert_eq!(
        tool.installed.as_ref().map(|i| i.version.as_str()),
        Some("1.0.0")
    );
    assert_eq!(
        tool.installed.as_ref().map(|i| i.resource_id.as_str()),
        Some("tool-a-1.0.0")
    );
    let final_event_state = last_state(&events).expect("state event");
    assert_eq!(final_event_state.tools.len(), 1);
    assert_eq!(
        last_state(&events).unwrap().tools[0].status,
        PreinstalledToolStatus::Ready
    );

    let state_json = serde_json::to_value(&state).expect("serialize state");
    let tool_json = &state_json["tools"][0];
    assert_eq!(tool_json["status"], "ready");
    assert!(tool_json.get("phase").is_none());
    assert!(tool_json.get("downloadedBytes").is_none());
    assert!(tool_json.get("error").is_none());
    assert!(tool_json.get("deletionBlocked").is_none());
    assert!(tool_json["target"]["archiveSizeBytes"].as_u64().is_some());
    assert_eq!(tool_json["installed"]["version"], "1.0.0");

    let paths = production_paths(&dir);
    let tool_root = paths.tools_dir.join("tool-a");
    let record_path = tool_root.join("installation.json");
    let record: PreinstalledToolInstallation =
        serde_json::from_slice(&fs::read(&record_path).expect("read record"))
            .expect("parse record");
    assert_eq!(record.schema_version, 1);
    assert_eq!(record.tool_id, "tool-a");
    assert_eq!(record.resource_id, "tool-a-1.0.0");
    assert_eq!(record.version, "1.0.0");
    assert!(record.installed_at.contains('T'), "{}", record.installed_at);
    assert!(
        record.installed_at.ends_with('Z'),
        "{}",
        record.installed_at
    );
    let version_dir = tool_root.join("versions").join("tool-a-1.0.0");
    assert_eq!(PathBuf::from(&record.installation_dir), version_dir);
    assert!(version_dir.join(&built.target).exists());
    assert!(!version_dir.join("archive.tar.gz").exists());
    let staging = tool_root.join("staging");
    if staging.exists() {
        assert_eq!(fs::read_dir(&staging).expect("read staging").count(), 0);
    }
    let entry_path = entry_file_name(&paths.bin_dir, "tool");
    assert!(
        entry_path.exists(),
        "entry missing at {}",
        entry_path.display()
    );
    let entry_manifest = paths.bin_dir.join(".witcode-entries.json");
    assert!(entry_manifest.exists());
    assert!(fs::read_to_string(&entry_path)
        .expect("read entry")
        .contains("tool-a-1.0.0"));

    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checksum_mismatch_falls_back_to_next_url_and_failure_marks_failed() {
    let dir = TestDir::new("flow-checksum");
    let (manifest, built) = make_manifest(
        "tool-a",
        "tool-a-1.0.0",
        "1.0.0",
        "tool-ready-v1",
        Some(vec![
            "https://downloads.example.test/bad".to_owned(),
            "https://downloads.example.test/good".to_owned(),
        ]),
    );
    let mut corrupted = built.bytes.clone();
    let index = corrupted.len() / 2;
    corrupted[index] ^= 0xff;
    let transport = Arc::new(
        FakeTransport::new()
            .with_behavior(
                "https://downloads.example.test/bad",
                FakeBehavior::Bytes {
                    bytes: corrupted,
                    chunk_size: None,
                },
            )
            .with_behavior(
                "https://downloads.example.test/good",
                FakeBehavior::Bytes {
                    bytes: built.bytes.clone(),
                    chunk_size: None,
                },
            ),
    );
    let config = PreinstalledToolConfiguration {
        tool_id: "tool-a".to_owned(),
        display_name: "tool-a".to_owned(),
        manifest: Some(manifest.clone()),
    };
    let runtime = Installer::start(base_options(&dir, Some(vec![config]), transport.clone()))
        .await
        .expect("start");
    let mut events_rx = runtime.subscribe();
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    assert_eq!(
        tool_state(&state, "tool-a").status,
        PreinstalledToolStatus::Ready
    );
    assert_eq!(
        transport.calls(),
        vec![
            "https://downloads.example.test/bad".to_owned(),
            "https://downloads.example.test/good".to_owned()
        ]
    );
    let events = drain_events(&mut events_rx);
    let steps = progress_steps(&events, "tool-a");
    assert!(steps.contains(&ProgressStep::Phase(PreinstalledToolPhase::Verifying, 0)));
    assert_eq!(steps.last(), Some(&ProgressStep::Completed));
    runtime.dispose().await.expect("dispose");

    // Single bad URL fails with checksum and leaves no partial installation.
    let dir = TestDir::new("flow-checksum-fail");
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let mut shorter = built.bytes.clone();
    shorter.truncate(shorter.len() - 5);
    let transport = Arc::new(fake_with_bytes(&shorter));
    let runtime = Installer::start(base_options(&dir, Some(vec![config]), transport))
        .await
        .expect("start");
    let mut events_rx = runtime.subscribe();
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Failed);
    assert_eq!(tool.error, Some(PreinstalledToolErrorCode::Checksum));
    assert_eq!(tool.installed, None);
    assert_eq!(tool.phase, None);
    let events = drain_events(&mut events_rx);
    let steps = progress_steps(&events, "tool-a");
    assert_eq!(
        steps.last(),
        Some(&ProgressStep::Failed(PreinstalledToolErrorCode::Checksum))
    );
    let paths = production_paths(&dir);
    let tool_root = paths.tools_dir.join("tool-a");
    assert!(!tool_root.join("installation.json").exists());
    let versions = tool_root.join("versions");
    if versions.exists() {
        assert_eq!(fs::read_dir(&versions).expect("read versions").count(), 0);
    }
    let serialized = serde_json::to_string(&state).expect("serialize");
    assert!(!serialized.contains(&dir.path().to_string_lossy().to_string()));
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_download_and_transport_failures_map_to_contract_codes() {
    let dir = TestDir::new("flow-oversize");
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let mut oversized = built.bytes.clone();
    oversized.extend_from_slice(b"trailing-bytes-beyond-declared-size");
    let transport = Arc::new(fake_with_bytes(&oversized));
    let runtime = Installer::start(base_options(&dir, Some(vec![config]), transport))
        .await
        .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    assert_eq!(
        tool_state(&state, "tool-a").status,
        PreinstalledToolStatus::Failed
    );
    assert_eq!(
        tool_state(&state, "tool-a").error,
        Some(PreinstalledToolErrorCode::Checksum)
    );
    runtime.dispose().await.expect("dispose");

    let dir = TestDir::new("flow-network");
    let (config, _built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let transport = Arc::new(
        FakeTransport::new().with_default(FakeBehavior::Fail(PreinstalledErrorKind::Network)),
    );
    let runtime = Installer::start(base_options(&dir, Some(vec![config]), transport))
        .await
        .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Failed);
    assert_eq!(tool.error, Some(PreinstalledToolErrorCode::Network));
    let serialized = serde_json::to_value(tool).expect("serialize");
    assert_eq!(serialized["error"], "network");
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_while_queued_and_downloading_and_single_flight_per_tool() {
    let dir = TestDir::new("flow-cancel");
    let (config_a, _) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "ready-a");
    let (mut config_b, _) = make_configuration("tool-b", "tool-b-1.0.0", "1.0.0", "ready-b");
    // Entry names must be unique across tools; give tool-b its own entry name.
    if let Some(manifest) = config_b.manifest.as_mut() {
        manifest.entries[0].name = "tool-b".to_owned();
        for check in &mut manifest.runtime_checks {
            check.entry = "tool-b".to_owned();
        }
    }
    let transport = Arc::new(FakeTransport::new().with_default(FakeBehavior::Hang));
    let runtime = Installer::start(
        base_options(&dir, Some(vec![config_a, config_b]), transport.clone())
            .with_max_concurrent_prepares(1),
    )
    .await
    .expect("start");

    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare a");
    transport.wait_for_calls(1).await;

    let duplicate = runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect_err("duplicate prepare rejected");
    assert_eq!(duplicate.kind(), PreinstalledErrorKind::Busy);
    assert_eq!(transport.call_count(), 1);

    let ack_b = runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-b".to_owned(),
        })
        .await
        .expect("prepare b queued");
    let queued = tool_state(&ack_b, "tool-b");
    assert_eq!(queued.status, PreinstalledToolStatus::Preparing);
    assert_eq!(queued.phase, Some(PreinstalledToolPhase::Queued));
    assert_eq!(queued.downloaded_bytes, None);

    runtime.cancel_and_wait("tool-b").await.expect("cancel b");
    let state = runtime.state();
    let tool_b = tool_state(&state, "tool-b");
    assert_eq!(tool_b.status, PreinstalledToolStatus::Failed);
    assert_eq!(tool_b.error, Some(PreinstalledToolErrorCode::Interrupted));
    assert_eq!(
        transport.call_count(),
        1,
        "queued cancelled tool must not download"
    );

    runtime
        .execute_command(PreinstalledToolsCommand::Cancel {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("cancel a");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    let tool_a = tool_state(&state, "tool-a");
    assert_eq!(tool_a.status, PreinstalledToolStatus::Failed);
    assert_eq!(tool_a.error, Some(PreinstalledToolErrorCode::Interrupted));
    assert_eq!(tool_a.installed, None);
    let paths = production_paths(&dir);
    let staging = paths.tools_dir.join("tool-a").join("staging");
    if staging.exists() {
        for entry in fs::read_dir(&staging).expect("read staging") {
            let entry = entry.expect("entry");
            let _ = entry.path();
        }
    }
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_replaces_version_and_failed_upgrade_keeps_old_version() {
    let dir = TestDir::new("flow-upgrade");
    let paths = production_paths(&dir);

    // Session 1: install v1.
    let (config_v1, _) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let transport_v1 = Arc::new(fake_with_bytes(
        &build_tool_archive("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1").bytes,
    ));
    let runtime = Installer::start(base_options(&dir, Some(vec![config_v1]), transport_v1))
        .await
        .expect("start v1");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare v1");
    runtime.wait_for_tool("tool-a").await;
    assert_eq!(
        tool_state(&runtime.state(), "tool-a").status,
        PreinstalledToolStatus::Ready
    );
    runtime.dispose().await.expect("dispose v1");

    // Session 2: v2 is offered as an update; installing it replaces v1 atomically.
    let (config_v2, built_v2) =
        make_configuration("tool-a", "tool-a-2.0.0", "2.0.0", "tool-ready-v2");
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config_v2]),
        Arc::new(fake_with_bytes(&built_v2.bytes)),
    ))
    .await
    .expect("start v2");
    let before = runtime.state();
    let tool = tool_state(&before, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::NotInstalled);
    assert_eq!(
        tool.target.as_ref().map(|t| t.version.as_str()),
        Some("2.0.0")
    );
    assert_eq!(
        tool.installed.as_ref().map(|i| i.version.as_str()),
        Some("1.0.0")
    );

    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare v2");
    runtime.wait_for_tool("tool-a").await;
    let after = runtime.state();
    let tool = tool_state(&after, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Ready);
    assert_eq!(
        tool.installed.as_ref().map(|i| i.version.as_str()),
        Some("2.0.0")
    );
    let tool_root = paths.tools_dir.join("tool-a");
    let versions: Vec<String> = fs::read_dir(tool_root.join("versions"))
        .expect("read versions")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(versions, vec!["tool-a-2.0.0".to_owned()]);
    let record: PreinstalledToolInstallation = serde_json::from_slice(
        &fs::read(tool_root.join("installation.json")).expect("read record"),
    )
    .expect("parse record");
    assert_eq!(record.resource_id, "tool-a-2.0.0");
    let entry_path = entry_file_name(&paths.bin_dir, "tool");
    assert!(fs::read_to_string(&entry_path)
        .expect("read entry")
        .contains("tool-a-2.0.0"));
    runtime.dispose().await.expect("dispose v2");

    // Session 3: failed upgrade to v3 keeps v2 active and removes the failed version dir.
    let (mut config_v3, built_v3) =
        make_configuration("tool-a", "tool-a-3.0.0", "3.0.0", "tool-ready-v3");
    config_v3
        .manifest
        .as_mut()
        .expect("manifest")
        .runtime_checks[0]
        .expected_output = "definitely-missing-output".to_owned();
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config_v3]),
        Arc::new(fake_with_bytes(&built_v3.bytes)),
    ))
    .await
    .expect("start v3");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare v3");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Failed);
    assert_eq!(tool.error, Some(PreinstalledToolErrorCode::Runtime));
    assert_eq!(
        tool.installed.as_ref().map(|i| i.version.as_str()),
        Some("2.0.0")
    );
    let versions: Vec<String> = fs::read_dir(tool_root.join("versions"))
        .expect("read versions")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(versions, vec!["tool-a-2.0.0".to_owned()]);
    let record: PreinstalledToolInstallation = serde_json::from_slice(
        &fs::read(tool_root.join("installation.json")).expect("read record"),
    )
    .expect("parse record");
    assert_eq!(record.resource_id, "tool-a-2.0.0");
    assert!(fs::read_to_string(&entry_path)
        .expect("read entry")
        .contains("tool-a-2.0.0"));
    runtime.dispose().await.expect("dispose v3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_uninstalls_and_respects_usage_guard() {
    let dir = TestDir::new("flow-delete");
    let paths = production_paths(&dir);
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let guard = Arc::new(TestUsageGuard::new(false));
    let runtime = Installer::start(
        base_options(
            &dir,
            Some(vec![config]),
            Arc::new(fake_with_bytes(&built.bytes)),
        )
        .with_usage_guard(guard.clone()),
    )
    .await
    .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    assert_eq!(
        tool_state(&runtime.state(), "tool-a").deletion_blocked,
        None
    );

    guard.set(true);
    let blocked_state = runtime.state();
    assert_eq!(
        tool_state(&blocked_state, "tool-a").deletion_blocked,
        Some(true)
    );
    let blocked = runtime
        .execute_command(PreinstalledToolsCommand::Delete {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect_err("delete blocked");
    assert_eq!(blocked.kind(), PreinstalledErrorKind::Busy);
    assert!(paths
        .tools_dir
        .join("tool-a")
        .join("installation.json")
        .exists());

    guard.set(false);
    let deleted = runtime
        .execute_command(PreinstalledToolsCommand::Delete {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("delete");
    let tool = tool_state(&deleted, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::NotInstalled);
    assert_eq!(tool.installed, None);
    assert!(tool.target.is_some());
    assert_eq!(tool.deletion_blocked, None);
    assert!(!paths.tools_dir.join("tool-a").exists());
    assert!(!entry_file_name(&paths.bin_dir, "tool").exists());

    let again = runtime
        .execute_command(PreinstalledToolsCommand::Delete {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("idempotent delete");
    assert_eq!(tool_state(&again, "tool-a").installed, None);

    let unknown = runtime
        .execute_command(PreinstalledToolsCommand::Delete {
            tool_id: "missing-tool".to_owned(),
        })
        .await
        .expect_err("unknown tool");
    assert_eq!(unknown.kind(), PreinstalledErrorKind::InvalidInput);
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_residue_and_corrupt_state_recover_on_start() {
    let dir = TestDir::new("flow-recovery");
    let paths = production_paths(&dir);
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        Arc::new(fake_with_bytes(&built.bytes)),
    ))
    .await
    .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    runtime.dispose().await.expect("dispose");

    let tool_root = paths.tools_dir.join("tool-a");
    let stale_staging = tool_root.join("staging").join("stale-run");
    fs::create_dir_all(&stale_staging).expect("stale staging");
    fs::write(stale_staging.join("archive.tar.gz"), b"partial").expect("stale archive");
    let orphan_version = tool_root.join("versions").join("orphan-9.9.9");
    fs::create_dir_all(&orphan_version).expect("orphan version");
    fs::write(orphan_version.join("file"), b"orphan").expect("orphan file");
    let stale_temp = tool_root.join(".installation.json.tmp-1-1");
    fs::write(&stale_temp, b"{}").expect("stale temp");
    let stale_root_temp = paths.root_dir.join(".settings.json.tmp-1-1");
    fs::write(&stale_root_temp, b"{}").expect("stale root temp");

    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        Arc::new(FakeTransport::new()),
    ))
    .await
    .expect("restart");
    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Ready);
    assert_eq!(
        tool.installed.as_ref().map(|i| i.resource_id.as_str()),
        Some("tool-a-1.0.0")
    );
    assert!(!stale_staging.exists());
    assert!(!orphan_version.exists());
    assert!(!stale_temp.exists());
    assert!(!stale_root_temp.exists());
    assert!(tool_root.join("installation.json").exists());
    assert!(tool_root.join("versions").join("tool-a-1.0.0").exists());
    runtime.dispose().await.expect("dispose");

    // Corrupt installation.json and settings.json.
    fs::write(tool_root.join("installation.json"), b"{ not json").expect("corrupt record");
    fs::write(paths.root_dir.join("settings.json"), b"not json either").expect("corrupt settings");
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        Arc::new(FakeTransport::new()),
    ))
    .await
    .expect("restart with corrupt state");
    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::NotInstalled);
    assert_eq!(tool.installed, None);
    assert!(!tool_root.join("installation.json").exists());
    assert!(!tool_root.join("versions").join("tool-a-1.0.0").exists());
    assert!(!state.auto_install_enabled);

    // Saving settings afterwards rewrites a valid JSON document.
    runtime
        .execute_command(PreinstalledToolsCommand::SetAutoInstall { enabled: false })
        .await
        .expect("set auto install");
    let settings_text =
        fs::read_to_string(paths.root_dir.join("settings.json")).expect("read settings");
    let settings_json: serde_json::Value =
        serde_json::from_str(&settings_text).expect("valid settings json");
    assert_eq!(settings_json["preinstalledToolsAutoInstall"], false);
    let leftover_temps: Vec<_> = fs::read_dir(&paths.root_dir)
        .expect("read root")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(
        leftover_temps.is_empty(),
        "temp files left: {leftover_temps:?}"
    );
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_install_and_agent_disabled_settings_semantics() {
    // Auto prepare on startup when settings are absent and autoPrepare is true.
    let dir = TestDir::new("flow-auto");
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let transport = Arc::new(fake_with_bytes(&built.bytes));
    let runtime = Installer::start(
        base_options(&dir, Some(vec![config.clone()]), transport).with_auto_prepare(true),
    )
    .await
    .expect("start auto");
    runtime.wait_for_all_idle().await;
    let state = runtime.state();
    assert!(state.auto_install_enabled);
    assert_eq!(
        tool_state(&state, "tool-a").status,
        PreinstalledToolStatus::Ready
    );
    runtime.dispose().await.expect("dispose");

    // Enabling auto install toggles preference, persists it and starts preparing.
    let dir = TestDir::new("flow-auto-toggle");
    let paths = production_paths(&dir);
    let transport = Arc::new(fake_with_bytes(&built.bytes));
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        transport.clone(),
    ))
    .await
    .expect("start");
    assert!(!runtime.state().auto_install_enabled);
    assert_eq!(
        tool_state(&runtime.state(), "tool-a").status,
        PreinstalledToolStatus::NotInstalled
    );
    assert_eq!(transport.call_count(), 0);
    let enabled_state = runtime
        .execute_command(PreinstalledToolsCommand::SetAutoInstall { enabled: true })
        .await
        .expect("enable auto install");
    assert!(enabled_state.auto_install_enabled);
    runtime.wait_for_tool("tool-a").await;
    assert_eq!(
        tool_state(&runtime.state(), "tool-a").status,
        PreinstalledToolStatus::Ready
    );
    let settings_text =
        fs::read_to_string(paths.root_dir.join("settings.json")).expect("read settings");
    let settings_json: serde_json::Value =
        serde_json::from_str(&settings_text).expect("parse settings");
    assert_eq!(settings_json["preinstalledToolsAutoInstall"], true);

    // Agent-disabled removes the entry and persists preinstalledToolsAgentDisabled.
    let disabled_state = runtime
        .execute_command(PreinstalledToolsCommand::SetAgentEnabled {
            tool_id: "tool-a".to_owned(),
            enabled: false,
        })
        .await
        .expect("disable agent");
    let tool = tool_state(&disabled_state, "tool-a");
    assert!(!tool.agent_enabled);
    assert!(!tool.entry_out_of_sync);
    assert!(!entry_file_name(&paths.bin_dir, "tool").exists());
    let settings_text =
        fs::read_to_string(paths.root_dir.join("settings.json")).expect("read settings");
    let settings_json: serde_json::Value =
        serde_json::from_str(&settings_text).expect("parse settings");
    assert_eq!(settings_json["preinstalledToolsAgentDisabled"][0], "tool-a");
    runtime.dispose().await.expect("dispose");

    // Restart restores auto install + agent disabled settings and keeps entry removed.
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        Arc::new(FakeTransport::new()),
    ))
    .await
    .expect("restart");
    let state = runtime.state();
    assert!(state.auto_install_enabled);
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Ready);
    assert!(!tool.agent_enabled);
    assert!(!entry_file_name(&paths.bin_dir, "tool").exists());
    let enabled_state = runtime
        .execute_command(PreinstalledToolsCommand::SetAgentEnabled {
            tool_id: "tool-a".to_owned(),
            enabled: true,
        })
        .await
        .expect("re-enable agent");
    assert!(tool_state(&enabled_state, "tool-a").agent_enabled);
    assert!(entry_file_name(&paths.bin_dir, "tool").exists());
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entry_sync_failure_marks_out_of_sync_and_sync_entries_recovers() {
    let dir = TestDir::new("flow-entry-sync");
    let paths = production_paths(&dir);
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        Arc::new(fake_with_bytes(&built.bytes)),
    ))
    .await
    .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let entry_path = entry_file_name(&paths.bin_dir, "tool");
    assert!(entry_path.exists());

    // Break the bin directory so entry sync fails.
    fs::remove_dir_all(&paths.bin_dir).expect("remove bin dir");
    fs::write(&paths.bin_dir, b"block").expect("block bin dir");
    let snapshot = runtime
        .execute_command(PreinstalledToolsCommand::SetAgentEnabled {
            tool_id: "tool-a".to_owned(),
            enabled: false,
        })
        .await
        .expect("switch saved even when entry sync fails");
    let tool = tool_state(&snapshot, "tool-a");
    assert!(!tool.agent_enabled);
    assert!(tool.entry_out_of_sync);
    let settings_text =
        fs::read_to_string(paths.root_dir.join("settings.json")).expect("read settings");
    let settings_json: serde_json::Value =
        serde_json::from_str(&settings_text).expect("parse settings");
    assert_eq!(settings_json["preinstalledToolsAgentDisabled"][0], "tool-a");

    let sync_error = runtime
        .execute_command(PreinstalledToolsCommand::SyncEntries {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect_err("sync still fails while bin dir is blocked");
    assert_eq!(sync_error.kind(), PreinstalledErrorKind::Storage);
    assert!(tool_state(&runtime.state(), "tool-a").entry_out_of_sync);

    // Repair bin dir and retry sync-entries.
    fs::remove_file(&paths.bin_dir).expect("remove block");
    fs::create_dir_all(&paths.bin_dir).expect("recreate bin dir");
    let fixed = runtime
        .execute_command(PreinstalledToolsCommand::SyncEntries {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("sync entries");
    assert!(!tool_state(&fixed, "tool-a").entry_out_of_sync);
    assert!(!entry_file_name(&paths.bin_dir, "tool").exists());
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_do_not_leak_local_absolute_paths() {
    let dir = TestDir::new("flow-redaction");
    let paths = production_paths(&dir);
    fs::create_dir_all(paths.bin_dir.parent().expect("root")).expect("root");
    fs::write(&paths.bin_dir, b"blocking file").expect("block bin dir");
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let start_error = match Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        Arc::new(fake_with_bytes(&built.bytes)),
    ))
    .await
    {
        Ok(_) => panic!("start must fail when bin dir is a file"),
        Err(error) => error,
    };
    let dir_text = dir.path().to_string_lossy().to_string();
    let display = start_error.to_string();
    let serialized = serde_json::to_string(&start_error).expect("serialize error");
    for text in [&display, &serialized] {
        assert!(!text.contains(&dir_text), "leaked path: {text}");
        assert!(
            !text.contains("preinstalled-tools"),
            "leaked relative path: {text}"
        );
    }
    assert_eq!(start_error.kind(), PreinstalledErrorKind::Storage);
    assert!(start_error.message().contains("预装工具状态保存失败"));
    assert!(!start_error.to_string().contains('/'));
    assert!(!start_error.to_string().contains('\\'));

    // Settings save failure is likewise path-free.
    fs::remove_file(&paths.bin_dir).expect("unblock bin dir");
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config]),
        Arc::new(fake_with_bytes(&built.bytes)),
    ))
    .await
    .expect("start");
    let settings_path = paths.root_dir.join("settings.json");
    fs::create_dir_all(&settings_path).expect("settings path as dir");
    let save_error = runtime
        .execute_command(PreinstalledToolsCommand::SetAutoInstall { enabled: true })
        .await
        .expect_err("settings save fails");
    assert_eq!(save_error.kind(), PreinstalledErrorKind::Storage);
    let serialized = serde_json::to_string(&save_error).expect("serialize");
    for text in [save_error.to_string(), serialized] {
        assert!(!text.contains(&dir_text), "leaked path: {text}");
    }
    assert!(!runtime.state().auto_install_enabled);
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_catalog_keeps_installations_and_empty_catalog_reclaims() {
    let dir = TestDir::new("flow-catalog");
    let paths = production_paths(&dir);
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config.clone()]),
        Arc::new(fake_with_bytes(&built.bytes)),
    ))
    .await
    .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    runtime.dispose().await.expect("dispose");

    // Catalog unavailable (None): keep installed dirs and entries, state lists no tools.
    let runtime = Installer::start(base_options(&dir, None, Arc::new(FakeTransport::new())))
        .await
        .expect("start with null catalog");
    assert!(runtime.state().tools.is_empty());
    assert!(paths
        .tools_dir
        .join("tool-a")
        .join("installation.json")
        .exists());
    assert!(entry_file_name(&paths.bin_dir, "tool").exists());
    runtime.dispose().await.expect("dispose");

    // Catalog returns: installation is visible again.
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config]),
        Arc::new(FakeTransport::new()),
    ))
    .await
    .expect("start with catalog");
    assert_eq!(
        tool_state(&runtime.state(), "tool-a").status,
        PreinstalledToolStatus::Ready
    );
    runtime.dispose().await.expect("dispose");

    // Valid empty catalog reclaims tool directories that are no longer in the catalog.
    let runtime = Installer::start(base_options(
        &dir,
        Some(Vec::new()),
        Arc::new(FakeTransport::new()),
    ))
    .await
    .expect("start with empty catalog");
    assert!(runtime.state().tools.is_empty());
    assert!(!paths.tools_dir.join("tool-a").exists());
    runtime.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewrite_rules_apply_before_runtime_checks_and_overlong_binary_is_unsupported() {
    let dir = TestDir::new("flow-rewrite");
    let paths = production_paths(&dir);
    let target = target_relative_path("tool");
    let placeholder = "WITCODE_RELOCATION_PLACEHOLDER_0123456789_0123456789_0123456789_0123456789_0123456789_0123456789_0123456789_0123456789_0123456789_0123456789";
    let expected_installation_dir = paths
        .tools_dir
        .join("tool-a")
        .join("versions")
        .join("tool-a-1.0.0")
        .to_string_lossy()
        .into_owned();
    let identity = identity_bytes("tool-a", "tool-a-1.0.0", "1.0.0");
    let script = if cfg!(windows) {
        format!("@echo off\r\necho {placeholder}\r\n").into_bytes()
    } else {
        format!("#!/bin/sh\necho '{placeholder}'\n").into_bytes()
    };
    let installed_size = (identity.len() + script.len()) as u64;
    let archive_bytes = build_archive_with_files(&[
        (
            PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE.to_owned(),
            identity,
            0o644,
        ),
        (target.clone(), script, 0o755),
    ]);
    let (platform, arch) = current_platform();
    let manifest = PreinstalledToolManifest {
        tool_id: "tool-a".to_owned(),
        resource_id: "tool-a-1.0.0".to_owned(),
        version: "1.0.0".to_owned(),
        platforms: vec![PreinstalledToolPlatformTarget { platform, arch }],
        binary_arch: arch,
        installed_size_bytes: installed_size,
        required_files: vec![target.clone()],
        rewrite: Some(vec![PreinstalledToolRewriteRule {
            path: target.clone(),
            placeholder: placeholder.to_owned(),
            mode: PreinstalledToolRewriteMode::Text,
        }]),
        entries: vec![witcode_preinstalled::PreinstalledToolEntry {
            name: "tool".to_owned(),
            target: target.clone(),
            args: Vec::new(),
            env: Vec::new(),
        }],
        runtime_checks: vec![PreinstalledToolRuntimeCheck {
            entry: "tool".to_owned(),
            args: Vec::new(),
            expected_output: expected_installation_dir.clone(),
            timeout_ms: 15_000,
        }],
        archive: PreinstalledToolResourceArchive {
            format: "tar.gz".to_owned(),
            size_bytes: archive_bytes.len() as u64,
            sha256: sha256_hex(&archive_bytes),
            path: "archives/tool-a-1.0.0.tar.gz".to_owned(),
        },
        download_urls: vec!["https://downloads.example.test/tool-a.tar.gz".to_owned()],
    };
    let config = PreinstalledToolConfiguration {
        tool_id: "tool-a".to_owned(),
        display_name: "tool-a".to_owned(),
        manifest: Some(manifest),
    };
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config]),
        Arc::new(fake_with_bytes(&archive_bytes)),
    ))
    .await
    .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    assert_eq!(
        tool_state(&state, "tool-a").status,
        PreinstalledToolStatus::Ready,
        "{:?}",
        tool_state(&state, "tool-a")
    );
    runtime.dispose().await.expect("dispose rewrite ok");

    // Binary rewrite with an installation dir longer than the placeholder is unsupported.
    let dir = TestDir::new("flow-rewrite-overlong");
    let (mut config, built) =
        make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let manifest = config.manifest.as_mut().expect("manifest");
    manifest.rewrite = Some(vec![PreinstalledToolRewriteRule {
        path: target,
        placeholder: "SHORT".to_owned(),
        mode: PreinstalledToolRewriteMode::Binary,
    }]);
    let runtime = Installer::start(base_options(
        &dir,
        Some(vec![config]),
        Arc::new(fake_with_bytes(&built.bytes)),
    ))
    .await
    .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Failed);
    assert_eq!(tool.error, Some(PreinstalledToolErrorCode::Unsupported));
    runtime.dispose().await.expect("dispose overlong");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_cancels_running_tasks_and_rejects_later_commands() {
    let dir = TestDir::new("flow-dispose");
    let (config, _) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let transport = Arc::new(FakeTransport::new().with_default(FakeBehavior::Hang));
    let runtime = Installer::start(base_options(&dir, Some(vec![config]), transport.clone()))
        .await
        .expect("start");
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    transport.wait_for_calls(1).await;
    runtime.dispose().await.expect("dispose");
    assert!(runtime.is_disposed());
    let state = runtime.state();
    let tool = tool_state(&state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Failed);
    assert_eq!(tool.error, Some(PreinstalledToolErrorCode::Interrupted));
    let error = runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect_err("disposed runtime rejects commands");
    assert_eq!(error.kind(), PreinstalledErrorKind::InvalidInput);
    runtime.dispose().await.expect("dispose idempotent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_manifest_and_relative_data_root_fail_closed() {
    let dir = TestDir::new("flow-validation");
    let (mut config, built) =
        make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    config
        .manifest
        .as_mut()
        .expect("manifest")
        .download_urls
        .clear();
    let error = match Installer::start(base_options(
        &dir,
        Some(vec![config]),
        Arc::new(fake_with_bytes(&built.bytes)),
    ))
    .await
    {
        Ok(_) => panic!("invalid manifest must fail"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), PreinstalledErrorKind::InvalidManifest);
    assert_eq!(error.message(), "预装工具清单无效。");

    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let relative_options = InstallerOptions::new(
        PathBuf::from("relative-data-root"),
        PreinstalledToolsRelease::Production,
        ManifestInput::Configurations(Some(vec![config])),
        Arc::new(fake_with_bytes(&built.bytes)),
    );
    let error = match Installer::start(relative_options).await {
        Ok(_) => panic!("relative data root must fail"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), PreinstalledErrorKind::InvalidInput);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_interval_throttles_download_events() {
    let dir = TestDir::new("flow-throttle");
    let (config, built) = make_configuration("tool-a", "tool-a-1.0.0", "1.0.0", "tool-ready-v1");
    let transport = Arc::new(fake_with_bytes_chunked(&built.bytes, 10));
    let runtime = Installer::start(
        base_options(&dir, Some(vec![config.clone()]), transport)
            .with_progress_interval_bytes(1_000_000),
    )
    .await
    .expect("start");
    let mut events_rx = runtime.subscribe();
    runtime
        .execute_command(PreinstalledToolsCommand::Prepare {
            tool_id: "tool-a".to_owned(),
        })
        .await
        .expect("prepare");
    runtime.wait_for_tool("tool-a").await;
    let events = drain_events(&mut events_rx);
    let steps = progress_steps(&events, "tool-a");
    let download_steps: Vec<&ProgressStep> = steps
        .iter()
        .filter(|step| matches!(step, ProgressStep::Download(_)))
        .collect();
    assert_eq!(
        download_steps.len(),
        1,
        "only final progress should emit: {steps:?}"
    );
    assert_eq!(
        download_steps[0],
        &ProgressStep::Download(built.bytes.len() as u64)
    );
    let final_state = runtime.state();
    let tool = tool_state(&final_state, "tool-a");
    assert_eq!(tool.status, PreinstalledToolStatus::Ready);
    assert_eq!(tool.downloaded_bytes, None);
    runtime.dispose().await.expect("dispose");
}

#[test]
fn helper_sanity_check_for_target_paths() {
    let dir = TestDir::new("flow-helper");
    let archive = build_tool_archive("tool-a", "tool-a-1.0.0", "1.0.0", "marker");
    let marker = marker_output("marker");
    assert!(!archive.bytes.is_empty());
    assert!(!marker.is_empty());
    assert!(dir.path().is_absolute());
}
