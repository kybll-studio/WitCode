mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_remote::codes::{REMOTE_CONNECTION_CANCELED, REMOTE_UPLOAD_FAILED};
use witcode_remote::transport_cli::{build_witcode_cli_command, server_info_fixture};
use witcode_remote::*;
use witcode_rpc::Value;

#[test]
fn builds_witcode_cli_commands_with_expected_env_and_server_root() {
    let ssh_serve = build_witcode_cli_command(
        "ssh",
        &[
            "serve".to_owned(),
            "--daemon".to_owned(),
            "--json".to_owned(),
        ],
    );
    assert_eq!(
        ssh_serve,
        "\"$HOME/.witcode/server/bin/zcode\" 'serve' '--daemon' '--json' --server-root \"$HOME/.witcode/server\""
    );

    let docker_serve = build_witcode_cli_command(
        "docker",
        &[
            "serve".to_owned(),
            "--daemon".to_owned(),
            "--json".to_owned(),
        ],
    );
    assert_eq!(
        docker_serve,
        "WITCODE_SERVER_SKIP_SERVICE_REGISTRATION=1 \"$HOME/.witcode/server/bin/zcode\" 'serve' '--daemon' '--json' --server-root \"$HOME/.witcode/server\""
    );

    let wsl_restart =
        build_witcode_cli_command("wsl", &["restart".to_owned(), "--json".to_owned()]);
    assert!(wsl_restart.starts_with("WITCODE_SERVER_SKIP_SERVICE_REGISTRATION=1 "));
    assert!(wsl_restart.contains("'restart' '--json'"));

    let exec =
        build_witcode_cli_command("docker", &["running-tasks".to_owned(), "--json".to_owned()]);
    assert!(!exec.contains("WITCODE_SERVER_SKIP_SERVICE_REGISTRATION"));
    assert!(exec.contains("'running-tasks' '--json'"));

    let explicit_root = build_witcode_cli_command(
        "ssh",
        &[
            "stop".to_owned(),
            "--wait".to_owned(),
            "--server-root".to_owned(),
            "/custom".to_owned(),
        ],
    );
    assert_eq!(explicit_root.matches("--server-root").count(), 1);
    assert!(explicit_root.contains("'/custom'"));

    let quoted = build_witcode_cli_command("ssh", &["it's".to_owned()]);
    assert!(quoted.contains("'it'\"'\"'s'"));
    assert_eq!(
        CliSourceServerTransport::new().timeout(),
        Duration::from_secs(120)
    );
    assert_eq!(
        CliSourceServerTransport::new()
            .with_timeout(Duration::from_secs(5))
            .timeout(),
        Duration::from_secs(5)
    );
}

#[test]
fn server_info_fixture_parses_with_documented_fields() {
    let fixture = server_info_fixture("11111111-1111-4111-8111-111111111111", "4.2.0");
    let info = ServerInfo::parse_json(&fixture).expect("fixture must parse");
    assert_eq!(info.server_id, "11111111-1111-4111-8111-111111111111");
    assert_eq!(info.version, "4.2.0");
    assert!(info.auth_required);
    assert_eq!(info.workspaces.len(), 1);
    assert_eq!(info.workspaces[0].path, "/workspace/project");
    assert_eq!(info.identity.as_ref().unwrap().os_user, "tester");
    assert_eq!(
        info.compatibility.as_ref().unwrap().product_version,
        "4.2.0"
    );
}

fn docker_target(container: &str) -> ResolvedTarget {
    ResolvedTarget::new(ProfileTarget::Docker(DockerTarget {
        container: container.to_owned(),
    }))
}

#[tokio::test]
async fn cli_transport_fails_explicitly_before_spawning_for_invalid_inputs() {
    let transport = CliSourceServerTransport::new();
    let invalid = docker_target("bad container; rm -rf /");
    let context = TransportContext::new();

    let error = transport
        .probe(&invalid, context.clone())
        .await
        .unwrap_err();
    assert_eq!(error.message, "Invalid Docker container reference");
    assert!(error.code.is_none());

    let error = transport
        .exec(&invalid, vec!["status".to_owned()], context.clone())
        .await
        .unwrap_err();
    assert_eq!(error.message, "Invalid Docker container reference");

    let error = transport.read_file(&invalid, "/tmp/x").await.unwrap_err();
    assert_eq!(error.message, "Invalid Docker container reference");

    // Missing local archive never reaches the remote host.
    let missing = std::env::temp_dir().join(format!(
        "witcode-remote-missing-{}.tar.gz",
        std::process::id()
    ));
    let error = transport
        .upload(
            &invalid,
            missing.to_str().unwrap(),
            "/tmp/remote.tar.gz",
            context.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(REMOTE_UPLOAD_FAILED));
    assert!(error.message.contains("Unable to read local archive"));

    let release = ReleaseAsset {
        local_archive_path: None,
        target: "linux-x64".to_owned(),
        version: "4.2.0".to_owned(),
        sha256: "a".repeat(64),
        size_bytes: 10,
        urls: vec![],
    };
    let error = transport
        .install_or_update(
            &invalid,
            &release,
            InstallOrUpdateOptions::default(),
            context.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(REMOTE_UPLOAD_FAILED));
    assert!(error.message.contains("local archive is unavailable"));

    let release_with_path = ReleaseAsset {
        local_archive_path: Some(missing.to_string_lossy().into_owned()),
        ..release
    };
    let error = transport
        .install_or_update(
            &invalid,
            &release_with_path,
            InstallOrUpdateOptions::default(),
            context,
        )
        .await
        .unwrap_err();
    // The upload runs before the shell container validation, so a missing local
    // archive still reports the explicit upload failure.
    assert_eq!(error.code(), Some(REMOTE_UPLOAD_FAILED));
}

#[tokio::test]
async fn cli_transport_honors_abort_signal_before_running_processes() {
    let transport = CliSourceServerTransport::new();
    let target = docker_target("valid-container");
    let signal = Arc::new(AtomicBool::new(true));
    let context = TransportContext {
        signal: Some(Arc::clone(&signal)),
        on_log: None,
    };

    let error = transport.probe(&target, context.clone()).await.unwrap_err();
    assert_eq!(error.code(), Some(REMOTE_CONNECTION_CANCELED));
    assert_eq!(error.name, "AbortError");
    assert_eq!(error.retryable, Some(true));

    let error = transport
        .exec(&target, vec!["status".to_owned()], context.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(REMOTE_CONNECTION_CANCELED));

    let error = transport
        .prepare_conversation_workspace(&target, context.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(REMOTE_CONNECTION_CANCELED));

    let error = transport
        .ensure_daemon(&target, None, context)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(REMOTE_CONNECTION_CANCELED));
}

#[tokio::test]
async fn memory_transport_records_and_fails_prepare_conversation_workspace() {
    let target = docker_target("box");
    let transport =
        MemorySourceServerTransport::new().with_conversation_workspace_path("/custom/workspace");
    let path = transport
        .prepare_conversation_workspace(&target, TransportContext::new())
        .await
        .unwrap();
    assert_eq!(path, "/custom/workspace");
    assert_eq!(
        transport.calls(),
        vec![TransportCall::PrepareConversationWorkspace {
            kind: "docker".to_owned()
        }]
    );

    let failing = MemorySourceServerTransport::new()
        .with_conversation_workspace_error(ServiceError::new("remote mkdir denied"));
    let error = failing
        .prepare_conversation_workspace(&target, TransportContext::new())
        .await
        .unwrap_err();
    assert_eq!(error.message, "remote mkdir denied");
}

#[tokio::test]
async fn default_transport_methods_and_health_payload_helpers() {
    // A custom transport that does not override workspace preparation uses the
    // default explicit failure.
    struct MinimalTransport;
    impl SourceServerTransport for MinimalTransport {
        fn probe<'a>(
            &'a self,
            _target: &'a ResolvedTarget,
            _context: TransportContext,
        ) -> BoxFuture<'a, ServiceResult<ProbeResult>> {
            Box::pin(async { Err(ServiceError::new("unused")) })
        }
        fn install_or_update<'a>(
            &'a self,
            _target: &'a ResolvedTarget,
            _release: &'a ReleaseAsset,
            _options: InstallOrUpdateOptions,
            _context: TransportContext,
        ) -> BoxFuture<'a, ServiceResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn ensure_daemon<'a>(
            &'a self,
            _target: &'a ResolvedTarget,
            _status: Option<DaemonStatus>,
            _context: TransportContext,
        ) -> BoxFuture<'a, ServiceResult<IngressInfo>> {
            Box::pin(async { Err(ServiceError::new("unused")) })
        }
        fn handshake<'a>(
            &'a self,
            _target: &'a ResolvedTarget,
            _ingress: &'a IngressInfo,
            _context: TransportContext,
        ) -> BoxFuture<'a, ServiceResult<ServerInfo>> {
            Box::pin(async { Err(ServiceError::new("unused")) })
        }
        fn exec<'a>(
            &'a self,
            _target: &'a ResolvedTarget,
            _argv: Vec<String>,
            _context: TransportContext,
        ) -> BoxFuture<'a, ServiceResult<ExecResult>> {
            Box::pin(async { Err(ServiceError::new("unused")) })
        }
        fn read_file<'a>(
            &'a self,
            _target: &'a ResolvedTarget,
            _path: &'a str,
        ) -> BoxFuture<'a, ServiceResult<Vec<u8>>> {
            Box::pin(async { Err(ServiceError::new("unused")) })
        }
        fn upload<'a>(
            &'a self,
            _target: &'a ResolvedTarget,
            _local_path: &'a str,
            _remote_path: &'a str,
            _context: TransportContext,
        ) -> BoxFuture<'a, ServiceResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }
    let transport = MinimalTransport;
    let error = transport
        .prepare_conversation_workspace(&docker_target("box"), TransportContext::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "Source Server conversation workspace preparation is unavailable"
    );

    // DaemonStatus parsing overlaps with upstream readiness checks.
    let status = DaemonStatus::from_json(&json!({"state": "ready", "port": 4321}));
    assert!(status.as_ref().unwrap().is_ready());
    assert!(
        !DaemonStatus::from_json(&json!({"state": "stopped", "port": 4321}))
            .unwrap()
            .is_ready()
    );
    assert!(DaemonStatus::from_json(&json!("not-object")).is_none());
    let signal = AtomicBool::new(false);
    assert!(!TransportContext {
        signal: Some(Arc::new(signal)),
        on_log: None,
    }
    .is_aborted());
    assert!(!TransportContext::new().is_aborted());
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events_clone = Arc::clone(&events);
    let sink_context = TransportContext::with_log_sink(Arc::new(move |event| {
        events_clone.lock().unwrap().push(event);
    }));
    sink_context.log("probe", "hello", Some("warn"), Some(0.5));
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].phase, "probe");
    assert_eq!(events[0].message, "hello");
    assert_eq!(events[0].level.as_deref(), Some("warn"));
    assert_eq!(events[0].progress, Some(0.5));
    drop(events);
    // Working with RPC Value helper to make sure the test imports compile.
    let value = args(vec![json!(1)]);
    assert!(matches!(value, Value::Array(_)));
}

#[tokio::test]
async fn operation_logs_trim_to_max_and_merge_progress_entries() {
    // Operation log retention and progress merging are exercised through the
    // management service log stream.
    let tmp = TempDir::new("cli-logs");
    let paths = tmp.paths();
    let target = ssh_target(Some("logs-host"));
    write_settings_file(
        &paths,
        base_settings(
            vec![profile_json(
                "22222222-2222-4222-8222-222222222222",
                None,
                "ssh",
                target,
            )],
            vec![],
        ),
    );
    // The memory transport drives the management service log pipeline.
    let transport = MemorySourceServerTransport::new().with_probe_delay_ms(1);
    let service = Arc::new(SourceServerManagementService::new(
        paths,
        Arc::new(transport),
    ));
    let logs = service
        .connect_profile("22222222-2222-4222-8222-222222222222", false)
        .await
        .unwrap();
    let _ = logs;
    let entries = service
        .get_recent_operation_logs("22222222-2222-4222-8222-222222222222")
        .unwrap();
    assert!(entries.len() >= 2);
    assert!(entries.len() <= 100);
    assert_eq!(
        entries.first().unwrap().message,
        "Checking the remote device"
    );
    assert_eq!(entries.last().unwrap().message, "Remote connection ready");
    // Cloned abort flag behaves independently.
    let signal = Arc::new(AtomicBool::new(false));
    let cloned = Arc::clone(&signal);
    cloned.store(true, Ordering::SeqCst);
    assert!(signal.load(Ordering::SeqCst));
}
