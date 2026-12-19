use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use witcode_remote::{
    BoxFuture, CompatibilityManifest, MemorySourceServerTransport, ProbeResult, ProfileTarget,
    ReleaseAsset, ReleaseResolveOptions, ReleaseResolver, ServiceError, ServiceResult,
    SourceServerTransport, TransportCall, TransportContext, TransportLogEvent, DEFAULT_MEMORY_PORT,
    DEFAULT_MEMORY_SERVER_ID,
};
use witcode_remote_host::*;

type Collected<T> = Arc<Mutex<Vec<T>>>;
type ResolverCalls = Collected<(Option<String>, Option<String>)>;

fn collect<T>() -> Collected<T> {
    Arc::new(Mutex::new(Vec::new()))
}

fn subscribe_log(manager: &RemoteSessionManager) -> Collected<RemoteConnectionRuntimeLog> {
    let entries: Collected<RemoteConnectionRuntimeLog> = collect();
    let sink = Arc::clone(&entries);
    manager.subscribe_connection_log(Arc::new(move |entry| {
        sink.lock().unwrap().push(entry.clone());
    }));
    entries
}

fn subscribe_closed(manager: &RemoteSessionManager) -> Collected<RemoteSessionClosedEvent> {
    let events: Collected<RemoteSessionClosedEvent> = collect();
    let sink = Arc::clone(&events);
    manager.subscribe_session_closed(Arc::new(move |event| {
        sink.lock().unwrap().push(event.clone());
    }));
    events
}

fn probe(installed: bool, version: Option<&str>) -> ProbeResult {
    ProbeResult {
        platform: "linux".to_owned(),
        arch: "x64".to_owned(),
        installed,
        install_path: Some("~/.witcode/server".to_owned()),
        installed_version: version.map(ToOwned::to_owned),
        installed_archive_sha256: None,
        downgraded_from: None,
        daemon_status: None,
    }
}

fn release_resolver(version: &str) -> ReleaseResolver {
    let version = version.to_owned();
    Arc::new(
        move |_probe: ProbeResult,
              _target: ProfileTarget,
              _options: ReleaseResolveOptions|
              -> BoxFuture<'static, ServiceResult<Option<ReleaseAsset>>> {
            let version = version.clone();
            Box::pin(async move {
                Ok(Some(ReleaseAsset {
                    local_archive_path: Some("/tmp/source-server.tar.gz".to_owned()),
                    target: "linux-x64".to_owned(),
                    version,
                    sha256: "abc123".to_owned(),
                    size_bytes: 42,
                    urls: Vec::new(),
                }))
            })
        },
    )
}

fn profile_resolver(profile_id: &'static str) -> ProfileIdResolver {
    Arc::new(move |_target| Some(profile_id.to_owned()))
}

fn manager_with_adapter(adapter: SourceServerTransportAdapter) -> RemoteSessionManager {
    RemoteSessionManager::new(RemoteSessionManagerOptions::new(Arc::new(adapter)))
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if condition() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition was not met before timeout"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn adapter_connect_ssh_via_memory_source_server_transport() {
    let source_transport = Arc::new(MemorySourceServerTransport::new());
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&source_transport) as Arc<dyn SourceServerTransport>
    )
    .with_profile_id_resolver(profile_resolver("profile-ssh"));
    let manager = manager_with_adapter(adapter);
    let logs = subscribe_log(&manager);

    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "example.com",
                "port": 2222,
                "username": "alice",
                "password": "pw-ssh-secret"
            }),
            Some("req-ssh".to_owned()),
            None,
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let session_id = result.session_id.clone().unwrap();
    assert_eq!(result.profile_id.as_deref(), Some("profile-ssh"));
    assert!(result.reused_connection_target.is_none());
    let result_text = serde_json::to_value(&result).unwrap().to_string();
    assert!(!result_text.contains("pw-ssh-secret"));

    assert_eq!(
        source_transport.calls(),
        vec![
            TransportCall::Probe {
                kind: "ssh".to_owned()
            },
            TransportCall::EnsureDaemon {
                kind: "ssh".to_owned()
            },
            TransportCall::Handshake {
                kind: "ssh".to_owned(),
                port: DEFAULT_MEMORY_PORT
            },
        ]
    );
    let snapshot = manager.session_snapshot(&session_id).unwrap();
    assert_eq!(
        snapshot.source_server_id.as_deref(),
        Some(DEFAULT_MEMORY_SERVER_ID)
    );
    assert_eq!(snapshot.profile_id.as_deref(), Some("profile-ssh"));
    let snapshot_text = serde_json::to_value(&snapshot).unwrap().to_string();
    assert!(!snapshot_text.contains("pw-ssh-secret"));
    assert!(!snapshot_text.contains("password"));

    let entries = logs.lock().unwrap().clone();
    assert!(entries
        .iter()
        .any(|entry| entry.message == "Remote connection ready"));
    assert!(entries
        .iter()
        .all(|entry| !entry.message.contains("pw-ssh-secret")));

    // Without a settings attachment provider the adapter reports None and the
    // manager surfaces an explicit error instead of fabricating an id.
    let error = manager
        .request_source_settings_attachment(DEFAULT_MEMORY_SERVER_ID)
        .await
        .unwrap_err();
    assert_eq!(
        error.code.as_deref(),
        Some("source-settings-attachment-unavailable")
    );
    assert!(manager.settings_attachments().is_empty());

    manager.dispose_remote_session(&session_id).await.unwrap();
}

#[tokio::test]
async fn adapter_install_required_and_confirmed_install() {
    // Not confirmed -> explicit install-required error with profile hint.
    let source_transport =
        Arc::new(MemorySourceServerTransport::new().with_probe(probe(false, None)));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&source_transport) as Arc<dyn SourceServerTransport>
    )
    .with_profile_id_resolver(profile_resolver("profile-install"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "example.com",
                "username": "alice"
            }),
            Some("req-no-install".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("source-server-install-required")
    );
    assert_eq!(result.retryable, Some(false));
    assert_eq!(result.profile_id.as_deref(), Some("profile-install"));
    assert!(result
        .error
        .as_deref()
        .unwrap_or("")
        .contains("not installed"));
    assert_eq!(
        source_transport.calls(),
        vec![TransportCall::Probe {
            kind: "ssh".to_owned()
        }]
    );

    // Confirmed without a release resolver -> explicit unavailable error.
    let no_resolver_transport =
        Arc::new(MemorySourceServerTransport::new().with_probe(probe(false, None)));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&no_resolver_transport) as Arc<dyn SourceServerTransport>
    )
    .with_profile_id_resolver(profile_resolver("profile-install"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "example.com",
                "username": "alice"
            }),
            Some("req-no-resolver".to_owned()),
            Some(&json!({ "confirmSourceServerInstall": true })),
        )
        .await;
    assert!(!result.success);
    assert!(result
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Source Server update release is unavailable"));
    assert_eq!(result.profile_id.as_deref(), Some("profile-install"));
    assert_eq!(
        no_resolver_transport.calls(),
        vec![TransportCall::Probe {
            kind: "ssh".to_owned()
        }]
    );

    // Confirmed with a release resolver -> install, re-probe, daemon, handshake.
    let install_transport =
        Arc::new(MemorySourceServerTransport::new().with_probe(probe(false, None)));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&install_transport) as Arc<dyn SourceServerTransport>
    )
    .with_profile_id_resolver(profile_resolver("profile-install"))
    .with_release_resolver(release_resolver("4.2.0"));
    let manager = manager_with_adapter(adapter);
    let logs = subscribe_log(&manager);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "example.com",
                "username": "alice"
            }),
            Some("req-install".to_owned()),
            Some(&json!({ "confirmSourceServerInstall": true })),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(result.profile_id.as_deref(), Some("profile-install"));
    let calls = install_transport.calls();
    assert_eq!(
        calls[0],
        TransportCall::Probe {
            kind: "ssh".to_owned()
        }
    );
    assert_eq!(
        calls[1],
        TransportCall::InstallOrUpdate {
            kind: "ssh".to_owned(),
            version: "4.2.0".to_owned(),
            force: false,
            allow_downgrade: false,
        }
    );
    assert_eq!(
        calls[2],
        TransportCall::Probe {
            kind: "ssh".to_owned()
        }
    );
    assert_eq!(
        calls[3],
        TransportCall::EnsureDaemon {
            kind: "ssh".to_owned()
        }
    );
    assert_eq!(
        calls[4],
        TransportCall::Handshake {
            kind: "ssh".to_owned(),
            port: DEFAULT_MEMORY_PORT
        }
    );
    assert_eq!(calls.len(), 5);
    let entries = logs.lock().unwrap().clone();
    assert!(entries.iter().any(|entry| {
        entry.source == "install" && entry.message.contains("Source Server 4.2.0 installed")
    }));
    assert!(entries
        .iter()
        .any(|entry| entry.message == "Remote connection ready"));
    let session_id = result.session_id.unwrap();
    manager.dispose_remote_session(&session_id).await.unwrap();
}

#[tokio::test]
async fn adapter_upgrade_required_and_confirmed_upgrade() {
    let old_transport =
        Arc::new(MemorySourceServerTransport::new().with_probe(probe(true, Some("0.9.0"))));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&old_transport) as Arc<dyn SourceServerTransport>
    )
    .with_profile_id_resolver(profile_resolver("profile-upgrade"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "example.com",
                "username": "alice"
            }),
            Some("req-upgrade".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("source-server-upgrade-required")
    );
    assert_eq!(result.retryable, Some(false));
    assert_eq!(result.profile_id.as_deref(), Some("profile-upgrade"));
    let error = result.error.unwrap();
    assert!(error.contains("0.9.0"));
    assert!(error.contains(env!("CARGO_PKG_VERSION")));
    assert_eq!(
        old_transport.calls(),
        vec![TransportCall::Probe {
            kind: "ssh".to_owned()
        }]
    );

    let upgrade_transport =
        Arc::new(MemorySourceServerTransport::new().with_probe(probe(true, Some("0.9.0"))));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&upgrade_transport) as Arc<dyn SourceServerTransport>
    )
    .with_profile_id_resolver(profile_resolver("profile-upgrade"))
    .with_release_resolver(release_resolver("4.2.0"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "example.com",
                "username": "alice"
            }),
            Some("req-upgrade-confirmed".to_owned()),
            Some(&json!({ "confirmSourceServerInstall": true })),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let calls = upgrade_transport.calls();
    assert!(calls.iter().any(|call| matches!(
        call,
        TransportCall::InstallOrUpdate {
            version,
            force: true,
            allow_downgrade: false,
            ..
        } if version == "4.2.0"
    )));
    assert_eq!(
        calls
            .iter()
            .filter(|call| matches!(call, TransportCall::Probe { .. }))
            .count(),
        2
    );
    let session_id = result.session_id.unwrap();
    manager.dispose_remote_session(&session_id).await.unwrap();
}

#[tokio::test]
async fn adapter_handshake_incompatibility_reports_upgrade_required() {
    // Probe version matches the adapter manifest, but the handshake declares
    // an older server compatibility manifest -> upgrade required.
    let source_transport =
        Arc::new(MemorySourceServerTransport::new().with_probe(probe(true, Some("5.0.0"))));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&source_transport) as Arc<dyn SourceServerTransport>
    )
    .with_compatibility_manifest(CompatibilityManifest::new("5.0.0", "5.0.0"))
    .with_profile_id_resolver(profile_resolver("profile-handshake"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "example.com",
                "username": "alice"
            }),
            Some("req-handshake".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("source-server-upgrade-required")
    );
    assert_eq!(result.retryable, Some(false));
    assert_eq!(result.profile_id.as_deref(), Some("profile-handshake"));
    assert_eq!(
        source_transport.calls(),
        vec![
            TransportCall::Probe {
                kind: "ssh".to_owned()
            },
            TransportCall::EnsureDaemon {
                kind: "ssh".to_owned()
            },
            TransportCall::Handshake {
                kind: "ssh".to_owned(),
                port: DEFAULT_MEMORY_PORT
            },
        ]
    );
}

#[tokio::test]
async fn adapter_wsl_resolved_target_and_failure_hints() {
    let resolver_calls: ResolverCalls = collect();
    let recorded = Arc::clone(&resolver_calls);
    let wsl_resolver: WslTargetResolver = Arc::new(move |distro, user| {
        recorded
            .lock()
            .unwrap()
            .push((distro.map(ToOwned::to_owned), user.map(ToOwned::to_owned)));
        Ok(ResolvedWslTarget {
            distro: "Ubuntu-24.04".to_owned(),
            user: "dev".to_owned(),
        })
    });

    let source_transport = Arc::new(MemorySourceServerTransport::new());
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&source_transport) as Arc<dyn SourceServerTransport>
    )
    .with_wsl_target_resolver(Arc::clone(&wsl_resolver))
    .with_profile_id_resolver(profile_resolver("profile-wsl"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(&json!({ "kind": "wsl" }), Some("req-wsl".to_owned()), None)
        .await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(result.profile_id.as_deref(), Some("profile-wsl"));
    let resolved = result.resolved_wsl_target.clone().expect("resolved WSL");
    assert_eq!(
        serde_json::to_value(&resolved).unwrap(),
        json!({ "kind": "wsl", "distro": "Ubuntu-24.04", "user": "dev" })
    );
    assert_eq!(*resolver_calls.lock().unwrap(), vec![(None, None)]);
    assert_eq!(
        source_transport.calls()[0],
        TransportCall::Probe {
            kind: "wsl".to_owned()
        }
    );
    assert_eq!(
        source_transport.calls()[1],
        TransportCall::EnsureDaemon {
            kind: "wsl".to_owned()
        }
    );
    let session_id = result.session_id.unwrap();
    let snapshot = manager.session_snapshot(&session_id).unwrap();
    assert_eq!(
        snapshot.source_server_id.as_deref(),
        Some(DEFAULT_MEMORY_SERVER_ID)
    );
    manager.dispose_remote_session(&session_id).await.unwrap();

    // Failure result still carries the host-confirmed line hints.
    let failing_transport =
        Arc::new(MemorySourceServerTransport::new().with_probe(probe(false, None)));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&failing_transport) as Arc<dyn SourceServerTransport>
    )
    .with_wsl_target_resolver(Arc::clone(&wsl_resolver))
    .with_profile_id_resolver(profile_resolver("profile-wsl"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({ "kind": "wsl" }),
            Some("req-wsl-fail".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("source-server-install-required")
    );
    assert_eq!(result.profile_id.as_deref(), Some("profile-wsl"));
    assert_eq!(
        serde_json::to_value(result.resolved_wsl_target.as_ref().unwrap()).unwrap(),
        json!({ "kind": "wsl", "distro": "Ubuntu-24.04", "user": "dev" })
    );

    // Resolver errors surface explicitly with the profile hint and no line.
    let error_transport = Arc::new(MemorySourceServerTransport::new());
    let failing_resolver: WslTargetResolver =
        Arc::new(|_, _| Err(ServiceError::new("no WSL distro available")));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&error_transport) as Arc<dyn SourceServerTransport>
    )
    .with_wsl_target_resolver(failing_resolver)
    .with_profile_id_resolver(profile_resolver("profile-wsl"));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({ "kind": "wsl" }),
            Some("req-wsl-error".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert!(result
        .error
        .as_deref()
        .unwrap_or("")
        .contains("no WSL distro available"));
    assert_eq!(result.profile_id.as_deref(), Some("profile-wsl"));
    assert!(result.resolved_wsl_target.is_none());
    assert!(error_transport.calls().is_empty());

    // Explicit WSL identity is returned without needing a resolver.
    let explicit_transport = Arc::new(MemorySourceServerTransport::new());
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&explicit_transport) as Arc<dyn SourceServerTransport>
    );
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({ "kind": "wsl", "distro": "Debian", "user": "bob" }),
            Some("req-wsl-explicit".to_owned()),
            None,
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(
        serde_json::to_value(result.resolved_wsl_target.as_ref().unwrap()).unwrap(),
        json!({ "kind": "wsl", "distro": "Debian", "user": "bob" })
    );
}

#[tokio::test]
async fn adapter_cancel_during_probe_delay() {
    let source_transport = Arc::new(MemorySourceServerTransport::new().with_probe_delay_ms(300));
    let adapter = SourceServerTransportAdapter::new(
        Arc::clone(&source_transport) as Arc<dyn SourceServerTransport>
    );
    let manager = manager_with_adapter(adapter);
    let closed = subscribe_closed(&manager);

    let task_manager = manager.clone();
    let handle = tokio::spawn(async move {
        task_manager
            .connect_remote_json(
                &json!({
                    "kind": "ssh",
                    "host": "example.com",
                    "username": "alice"
                }),
                Some("req-slow".to_owned()),
                None,
            )
            .await
    });
    wait_until(|| {
        source_transport
            .calls()
            .iter()
            .any(|call| matches!(call, TransportCall::Probe { .. }))
    })
    .await;
    assert_eq!(manager.pending_request_ids(), vec!["req-slow".to_owned()]);
    manager.cancel_pending_remote_connection(Some("req-slow"));
    let result = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("connect task finishes")
        .unwrap();
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-connection-canceled")
    );
    assert_eq!(result.retryable, Some(true));
    assert!(manager.session_snapshots().is_empty());
    assert!(closed.lock().unwrap().is_empty());
    assert!(manager.pending_request_ids().is_empty());
    assert_eq!(
        source_transport.calls(),
        vec![TransportCall::Probe {
            kind: "ssh".to_owned()
        }]
    );
}

#[tokio::test]
async fn adapter_server_endpoint_settings_attachment_and_capabilities() {
    let endpoint = Arc::new(MemoryServerEndpointTransport::new().with_server_id("srv-endpoint"));
    let settings_transport = Arc::new(MemorySettingsAttachmentTransport::new());
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
        .with_server_endpoint_transport(Arc::clone(&endpoint) as Arc<dyn ServerEndpointTransport>)
        .with_settings_attachment_transport(
            Arc::clone(&settings_transport) as Arc<dyn SettingsAttachmentTransport>
        )
        .with_profile_id_resolver(profile_resolver("profile-srv"));
    let manager = manager_with_adapter(adapter);
    let logs = subscribe_log(&manager);

    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "server",
                "url": "https://device.example",
                "name": "Dev Box",
                "token": "tok-secret",
                "serverId": "client-hint",
                "workspacePath": "/default"
            }),
            Some("req-server".to_owned()),
            None,
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let session_id = result.session_id.clone().unwrap();
    assert_eq!(result.profile_id.as_deref(), Some("profile-srv"));
    let requests = endpoint.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://device.example");
    assert_eq!(requests[0].name.as_deref(), Some("Dev Box"));
    assert_eq!(requests[0].server_id.as_deref(), Some("client-hint"));
    assert_eq!(requests[0].workspace_path.as_deref(), Some("/default"));
    assert_eq!(endpoint.last_token().as_deref(), Some("tok-secret"));

    let snapshot = manager.session_snapshot(&session_id).unwrap();
    assert_eq!(snapshot.source_server_id.as_deref(), Some("srv-endpoint"));
    assert_eq!(snapshot.profile_id.as_deref(), Some("profile-srv"));
    let serialized = serde_json::to_value(&result).unwrap().to_string()
        + &serde_json::to_value(&snapshot).unwrap().to_string();
    assert!(!serialized.contains("tok-secret"));
    assert!(!serialized.contains("\"token\""));
    for entry in logs.lock().unwrap().iter() {
        assert!(!entry.message.contains("tok-secret"));
        assert!(!entry.message.contains("device.example"));
    }

    let attachment = manager
        .request_source_settings_attachment("srv-endpoint")
        .await
        .unwrap();
    assert!(attachment
        .attachment_id
        .starts_with("memory-settings-attachment-"));
    assert_eq!(
        settings_transport.open_calls(),
        vec!["srv-endpoint".to_owned()]
    );
    let attachments = manager.settings_attachments();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].scope, "source-settings");
    assert!(!attachments[0].has_workspace);

    manager.dispose_remote_session(&session_id).await.unwrap();
    assert_eq!(endpoint.closed_handles().len(), 1);
    assert_eq!(
        settings_transport.released(),
        vec![attachment.attachment_id]
    );
    assert!(manager.settings_attachments().is_empty());

    // Missing websocketRpc capability short-circuits before opening.
    let endpoint_no_rpc = Arc::new(
        MemoryServerEndpointTransport::new()
            .with_server_id("srv-no-rpc")
            .with_capabilities(ServerCapabilities::from_json(&json!({
                "desktopContinuous": true,
                "websocketRpc": false
            }))),
    );
    let settings_no_rpc = Arc::new(MemorySettingsAttachmentTransport::new());
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
        .with_server_endpoint_transport(
            Arc::clone(&endpoint_no_rpc) as Arc<dyn ServerEndpointTransport>
        )
        .with_settings_attachment_transport(
            Arc::clone(&settings_no_rpc) as Arc<dyn SettingsAttachmentTransport>
        );
    let manager = manager_with_adapter(adapter);
    let connected = manager
        .connect_remote_json(
            &json!({ "kind": "server", "url": "https://device.example" }),
            Some("req-no-rpc".to_owned()),
            None,
        )
        .await;
    assert!(connected.success, "{:?}", connected.error);
    let error = manager
        .request_source_settings_attachment("srv-no-rpc")
        .await
        .unwrap_err();
    assert_eq!(
        error.code.as_deref(),
        Some("source-settings-attachment-unsupported")
    );
    assert!(settings_no_rpc.open_calls().is_empty());
}

#[tokio::test]
async fn adapter_server_without_endpoint_transport_fails_explicitly() {
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()));
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({ "kind": "server", "url": "https://device.example" }),
            Some("req-no-endpoint".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-connection-unknown")
    );
    assert_eq!(result.retryable, Some(false));
    assert!(result
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Server target transport is unavailable"));
    assert!(manager.session_snapshots().is_empty());
}

#[tokio::test]
async fn adapter_server_endpoint_error_is_sanitized() {
    let endpoint = Arc::new(
        MemoryServerEndpointTransport::new().with_error(ServiceError::new(
            "endpoint rejected token=tok-secret at https://device.example/path",
        )),
    );
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
        .with_server_endpoint_transport(endpoint);
    let manager = manager_with_adapter(adapter);
    let logs = subscribe_log(&manager);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "server",
                "url": "https://device.example",
                "token": "tok-secret"
            }),
            Some("req-endpoint-error".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-connection-unknown")
    );
    let error = result.error.unwrap();
    assert!(!error.contains("tok-secret"));
    assert!(!error.contains("device.example"));
    assert!(logs
        .lock()
        .unwrap()
        .iter()
        .all(|entry| !entry.message.contains("tok-secret")
            && !entry.message.contains("device.example")));
}

struct CancelOnConnectEndpoint {
    close_error: Option<ServiceError>,
    closed: Arc<Mutex<Vec<String>>>,
}

impl ServerEndpointTransport for CancelOnConnectEndpoint {
    fn connect<'a>(
        &'a self,
        _request: &'a ServerEndpointConnectRequest,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ServerEndpointConnection>> {
        Box::pin(async move {
            // Simulate a user cancel racing with the endpoint handshake
            // completing: the abort signal flips before connect returns Ok.
            if let Some(signal) = &context.signal {
                signal.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(ServerEndpointConnection {
                handle: "cancel-race-handle".to_owned(),
                server_id: "srv-cancel-race".to_owned(),
                version: None,
                capabilities: ServerCapabilities::default(),
            })
        })
    }

    fn close<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            self.closed.lock().unwrap().push(handle.to_owned());
            if let Some(error) = &self.close_error {
                return Err(error.clone());
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn adapter_server_endpoint_cancel_race_closes_late_handle() {
    for close_error in [
        None,
        Some(ServiceError::new(
            "close failed https://device.example/api?token=close-secret password=hunter2",
        )),
    ] {
        let expect_close_log = close_error.is_some();
        let endpoint = Arc::new(CancelOnConnectEndpoint {
            close_error,
            closed: Arc::new(Mutex::new(Vec::new())),
        });
        let adapter =
            SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
                .with_server_endpoint_transport(
                    Arc::clone(&endpoint) as Arc<dyn ServerEndpointTransport>
                );
        let manager = manager_with_adapter(adapter);
        let logs = subscribe_log(&manager);
        let result = manager
            .connect_remote_json(
                &json!({
                    "kind": "server",
                    "url": "https://device.example",
                    "token": "tok-secret"
                }),
                Some("req-cancel-race".to_owned()),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(
            result.reason_code.as_deref(),
            Some("remote-connection-canceled")
        );
        assert_eq!(result.retryable, Some(true));
        assert!(manager.session_snapshots().is_empty());
        assert_eq!(
            endpoint.closed.lock().unwrap().clone(),
            vec!["cancel-race-handle".to_owned()]
        );
        let entries = logs.lock().unwrap().clone();
        for entry in &entries {
            assert!(!entry.message.contains("close-secret"));
            assert!(!entry.message.contains("hunter2"));
            assert!(!entry.message.contains("device.example"));
        }
        if expect_close_log {
            assert!(entries.iter().any(|entry| {
                entry.source == "endpoint"
                    && entry.level == RemoteLogLevel::Warn
                    && entry
                        .message
                        .contains("Failed to close unused server endpoint connection")
            }));
        }
    }
}

#[tokio::test]
async fn adapter_server_endpoint_empty_server_id_closes_handle() {
    let endpoint = Arc::new(MemoryServerEndpointTransport::new().with_server_id(""));
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
        .with_server_endpoint_transport(Arc::clone(&endpoint) as Arc<dyn ServerEndpointTransport>);
    let manager = manager_with_adapter(adapter);
    let result = manager
        .connect_remote_json(
            &json!({ "kind": "server", "url": "https://device.example" }),
            Some("req-empty-server-id".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-connection-unknown")
    );
    assert_eq!(result.retryable, Some(false));
    assert!(result.error.as_deref().unwrap_or("").contains("serverId"));
    assert_eq!(
        endpoint.closed_handles(),
        vec!["memory-endpoint-1".to_owned()]
    );
    assert!(manager.session_snapshots().is_empty());
}

#[tokio::test]
async fn adapter_settings_attachment_error_is_sanitized() {
    let endpoint =
        Arc::new(MemoryServerEndpointTransport::new().with_server_id("srv-att-settings"));
    let settings_transport = Arc::new(MemorySettingsAttachmentTransport::with_error(
        ServiceError::new(
            "open failed https://device.example/api?token=secret-token password=hunter2",
        )
        .with_code("remote-permission-denied")
        .with_retryable(false),
    ));
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
        .with_server_endpoint_transport(Arc::clone(&endpoint) as Arc<dyn ServerEndpointTransport>)
        .with_settings_attachment_transport(
            Arc::clone(&settings_transport) as Arc<dyn SettingsAttachmentTransport>
        );
    let manager = manager_with_adapter(adapter);
    let logs = subscribe_log(&manager);
    let result = manager
        .connect_remote_json(
            &json!({ "kind": "server", "url": "https://device.example" }),
            Some("req-att-settings".to_owned()),
            None,
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let error = manager
        .request_source_settings_attachment("srv-att-settings")
        .await
        .unwrap_err();
    assert!(!error.message.is_empty());
    assert!(!error.message.contains("secret-token"));
    assert!(!error.message.contains("hunter2"));
    assert!(!error.message.contains("device.example"));
    assert_eq!(error.code.as_deref(), Some("remote-permission-denied"));
    assert_eq!(error.retryable, Some(false));
    assert!(manager.settings_attachments().is_empty());
    assert_eq!(
        settings_transport.open_calls(),
        vec!["srv-att-settings".to_owned()]
    );
    let entries = logs.lock().unwrap().clone();
    assert!(entries
        .iter()
        .any(|entry| entry.source == "attachment" && entry.level == RemoteLogLevel::Error));
    assert!(entries.iter().all(|entry| {
        !entry.message.contains("secret-token")
            && !entry.message.contains("hunter2")
            && !entry.message.contains("device.example")
    }));
}

#[tokio::test]
async fn adapter_close_error_redacts_short_bare_request_secret_for_context_log() {
    // Short bare secret: neither key=value heuristics nor long-random-token
    // redaction would catch it, so the adapter must pass the request's secret
    // values into close_server_endpoint_connection.
    let secret = "bare-secret-42";
    let endpoint = Arc::new(CancelOnConnectEndpoint {
        close_error: Some(ServiceError::new(format!("close failed for {secret}"))),
        closed: Arc::new(Mutex::new(Vec::new())),
    });
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
        .with_server_endpoint_transport(Arc::clone(&endpoint) as Arc<dyn ServerEndpointTransport>);
    let logs: Collected<String> = collect();
    let sink = Arc::clone(&logs);
    let context = TransportContext {
        signal: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
        on_log: Some(Arc::new(move |event: TransportLogEvent| {
            sink.lock().unwrap().push(event.message);
        })),
    };
    let request = RemoteTransportConnectRequest {
        request_id: "req-adapter-close-secret".to_owned(),
        target: RemoteTarget::Server(ServerTarget {
            url: "https://device.example".to_owned(),
            name: None,
            workspace_path: None,
            server_id: None,
        }),
        secrets: TransientSecrets {
            password: None,
            private_key_passphrase: None,
            token: Some(secret.to_owned()),
        },
        context: ConnectRemoteContext::default(),
        window_id: "main".to_owned(),
        cancellation: CancellationToken::new(1),
    };
    let error = adapter.connect(&request, context).await.unwrap_err();
    assert_eq!(
        error.error.code.as_deref(),
        Some("remote-connection-canceled")
    );
    assert_eq!(
        endpoint.closed.lock().unwrap().clone(),
        vec!["cancel-race-handle".to_owned()]
    );
    let captured = logs.lock().unwrap().clone();
    assert!(captured
        .iter()
        .any(|message| { message.contains("Failed to close unused server endpoint connection") }));
    assert!(captured.iter().all(|message| !message.contains(secret)));
}

#[tokio::test]
async fn adapter_close_error_bare_secret_stays_out_of_connection_log() {
    let secret = "bare-secret-42";
    let endpoint = Arc::new(CancelOnConnectEndpoint {
        close_error: Some(ServiceError::new(format!("close failed for {secret}"))),
        closed: Arc::new(Mutex::new(Vec::new())),
    });
    let adapter = SourceServerTransportAdapter::new(Arc::new(MemorySourceServerTransport::new()))
        .with_server_endpoint_transport(Arc::clone(&endpoint) as Arc<dyn ServerEndpointTransport>);
    let manager = manager_with_adapter(adapter);
    let logs = subscribe_log(&manager);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "server",
                "url": "https://device.example",
                "token": secret
            }),
            Some("req-close-bare-secret".to_owned()),
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-connection-canceled")
    );
    assert_eq!(
        endpoint.closed.lock().unwrap().clone(),
        vec!["cancel-race-handle".to_owned()]
    );
    let entries = logs.lock().unwrap().clone();
    assert!(entries.iter().any(|entry| {
        entry.source == "endpoint"
            && entry
                .message
                .contains("Failed to close unused server endpoint connection")
    }));
    assert!(entries.iter().all(|entry| !entry.message.contains(secret)));
    assert!(manager
        .connection_logs()
        .iter()
        .all(|entry| !entry.message.contains(secret)));
}
