use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_remote::{ServiceError, TransportLogEvent};
use witcode_remote_host::*;

type Collected<T> = Arc<Mutex<Vec<T>>>;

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

fn subscribe_reconnected(
    manager: &RemoteSessionManager,
) -> Collected<RemoteSessionReconnectedEvent> {
    let events: Collected<RemoteSessionReconnectedEvent> = collect();
    let sink = Arc::clone(&events);
    manager.subscribe_session_reconnected(Arc::new(move |event| {
        sink.lock().unwrap().push(event.clone());
    }));
    events
}

fn manager_with(
    transport: MemoryRemoteSessionTransport,
    window_id: &str,
    recovery_limit: u32,
    log_capacity: usize,
) -> RemoteSessionManager {
    let clock: Clock = Arc::new(|| 1_700_000_000_000);
    RemoteSessionManager::new(
        RemoteSessionManagerOptions::new(Arc::new(transport))
            .with_window_id(window_id)
            .with_recovery_limit(recovery_limit)
            .with_log_capacity(log_capacity)
            .with_now_ms(clock),
    )
}

fn default_manager(transport: MemoryRemoteSessionTransport) -> RemoteSessionManager {
    manager_with(
        transport,
        "main",
        DEFAULT_RECOVERY_LIMIT,
        DEFAULT_LOG_CAPACITY,
    )
}

fn server_target() -> Json {
    json!({
        "kind": "server",
        "url": "https://device.example:8443",
        "name": "devbox",
        "token": "top-secret-token",
        "serverId": "srv-hint"
    })
}

fn ssh_target() -> Json {
    json!({
        "kind": "ssh",
        "host": "Example.COM",
        "port": 2222,
        "username": "alice",
        "password": "hunter2",
        "privateKeyPassphrase": "phrase-1",
        "privateKeyPath": "/secret/key"
    })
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
async fn connect_server_target_success_returns_session_and_strips_secrets() {
    let transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id("server-123")
        .with_profile_id("profile-abc");
    let manager = default_manager(transport.clone());
    let logs = subscribe_log(&manager);
    let closed = subscribe_closed(&manager);
    let reconnected = subscribe_reconnected(&manager);

    let result = manager
        .connect_remote_json(&server_target(), Some("req-1".to_owned()), None)
        .await;
    assert!(result.success);
    let session_id = result.session_id.clone().expect("session id");
    assert!(result.error.is_none());
    assert!(result.reason_code.is_none());
    assert_eq!(result.profile_id.as_deref(), Some("profile-abc"));
    assert!(result.reused_connection_target.is_none());
    let result_json = serde_json::to_value(&result).unwrap();
    assert_eq!(result_json["success"], true);
    assert_eq!(result_json["sessionId"], session_id);
    let result_text = result_json.to_string();
    assert!(!result_text.contains("top-secret-token"));
    assert!(result_json.get("token").is_none());

    let snapshot = manager.session_snapshot(&session_id).unwrap();
    assert_eq!(snapshot.state, "active");
    assert_eq!(snapshot.source_server_id.as_deref(), Some("server-123"));
    assert_eq!(snapshot.profile_id.as_deref(), Some("profile-abc"));
    let snapshot_text = serde_json::to_value(&snapshot).unwrap().to_string();
    assert!(!snapshot_text.contains("top-secret-token"));
    assert!(!snapshot_text.contains("token\":"));

    assert_eq!(
        transport.calls(),
        vec![MemoryTransportCall::Connect {
            kind: "server".to_owned(),
            has_password: false,
            has_passphrase: false,
            has_token: true,
        }]
    );
    assert!(manager.pending_request_ids().is_empty());
    assert!(closed.lock().unwrap().is_empty());
    assert!(reconnected.lock().unwrap().is_empty());

    let entries = logs.lock().unwrap().clone();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].request_id.as_deref(), Some("req-1"));
    assert_eq!(entries[0].message, "Checking the remote device");
    assert_eq!(entries[0].level, RemoteLogLevel::Info);
    assert_eq!(entries[1].session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(entries[1].message, "Remote connection ready");
    assert_eq!(entries[1].timestamp, "2023-11-14T22:13:20.000Z");
    let log_json = serde_json::to_value(&entries[1]).unwrap();
    assert_eq!(log_json["requestId"], "req-1");
    assert_eq!(log_json["sessionId"], session_id);
    assert_eq!(log_json["level"], "info");
}

#[tokio::test]
async fn connect_routes_secrets_only_to_transport_and_redacts_logs() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(transport.clone());
    let logs = subscribe_log(&manager);

    let result = manager
        .connect_remote_json(&ssh_target(), Some("req-ssh".to_owned()), None)
        .await;
    assert!(result.success);
    let session_id = result.session_id.clone().unwrap();
    let result_text = serde_json::to_value(&result).unwrap().to_string();
    assert!(!result_text.contains("hunter2"));
    assert!(!result_text.contains("phrase-1"));
    let snapshot_text = serde_json::to_value(manager.session_snapshot(&session_id).unwrap())
        .unwrap()
        .to_string();
    assert!(!snapshot_text.contains("hunter2"));
    assert!(!snapshot_text.contains("phrase-1"));
    assert!(!snapshot_text.contains("password"));
    assert!(!snapshot_text.contains("privateKeyPassphrase"));
    // privateKeyPath remains part of the stripped target contract.
    assert!(snapshot_text.contains("/secret/key"));
    assert_eq!(
        transport.calls(),
        vec![MemoryTransportCall::Connect {
            kind: "ssh".to_owned(),
            has_password: true,
            has_passphrase: true,
            has_token: false,
        }]
    );

    let entries = logs.lock().unwrap().clone();
    for entry in &entries {
        assert!(!entry.message.contains("hunter2"));
        assert!(!entry.message.contains("phrase-1"));
        assert!(!entry.message.contains("/secret/key"));
    }
}

#[tokio::test]
async fn connect_failure_is_normalized_sanitized_and_keeps_secret_out_of_result() {
    let error_message = "all configured authentication methods failed password=hunter2 token=tok-xyz for /secret/key at https://host.example/path";
    let transport =
        MemoryRemoteSessionTransport::new().with_connect_error(ServiceError::new(error_message));
    let manager = default_manager(transport);
    let logs = subscribe_log(&manager);

    let result = manager
        .connect_remote_json(&ssh_target(), Some("req-fail".to_owned()), None)
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-authentication-failed")
    );
    let error = result.error.clone().expect("error text");
    assert!(!error.contains("hunter2"));
    assert!(!error.contains("tok-xyz"));
    assert!(!error.contains("/secret/key"));
    assert!(!error.contains("host.example"));
    assert!(result.session_id.is_none());
    assert!(manager.session_snapshots().is_empty());
    assert!(manager.pending_request_ids().is_empty());

    let entries = logs.lock().unwrap().clone();
    assert!(entries
        .iter()
        .any(|entry| entry.level == RemoteLogLevel::Error && !entry.message.contains("hunter2")));
    assert!(entries
        .iter()
        .all(|entry| !entry.message.contains("hunter2") && !entry.message.contains("/secret/key")));
}

#[tokio::test]
async fn connect_reuses_live_connection_and_returns_stripped_target() {
    let transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id("server-shared")
        .with_profile_id("profile-shared");
    let manager = default_manager(transport.clone());

    let first = manager
        .connect_remote_json(&ssh_target(), Some("req-1".to_owned()), None)
        .await;
    assert!(first.success);
    assert!(first.reused_connection_target.is_none());
    let second = manager
        .connect_remote_json(&ssh_target(), Some("req-2".to_owned()), None)
        .await;
    assert!(second.success);
    let first_session = first.session_id.unwrap();
    let second_session = second.session_id.unwrap();
    assert_ne!(first_session, second_session);
    let reused = second.reused_connection_target.expect("reused target");
    let reused_json = reused.to_json();
    assert_eq!(reused_json["kind"], "ssh");
    assert!(reused_json.get("password").is_none());
    assert!(reused_json.get("privateKeyPassphrase").is_none());
    assert_eq!(reused_json["host"], "Example.COM");
    assert_eq!(reused_json["privateKeyPath"], "/secret/key");
    assert_eq!(second.profile_id.as_deref(), Some("profile-shared"));

    // Only one transport connect happened for the shared live connection.
    assert_eq!(
        transport
            .calls()
            .iter()
            .filter(|call| matches!(call, MemoryTransportCall::Connect { .. }))
            .count(),
        1
    );
    let first_snapshot = manager.session_snapshot(&first_session).unwrap();
    let second_snapshot = manager.session_snapshot(&second_session).unwrap();
    assert_eq!(first_snapshot.connection_id, second_snapshot.connection_id);

    manager
        .dispose_remote_session(&first_session)
        .await
        .unwrap();
    assert!(transport.closed_handles().is_empty());
    manager
        .dispose_remote_session(&second_session)
        .await
        .unwrap();
    assert_eq!(transport.closed_handles().len(), 1);
}

#[tokio::test]
async fn invalid_targets_and_contexts_are_rejected_without_touching_transport() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(transport.clone());

    let invalid_targets = [
        json!({ "kind": "ftp", "host": "x" }),
        json!({ "kind": "ssh", "host": "", "username": "alice" }),
        json!({ "kind": "ssh", "host": "h", "username": "alice", "port": 0 }),
        json!({ "kind": "ssh", "host": "h", "username": "alice", "extra": true }),
        json!({ "kind": "wsl", "user": "bad:user" }),
        json!({ "kind": "docker", "container": "" }),
        json!({ "kind": "server", "url": "not a url" }),
        json!({ "kind": "server", "url": "ftp://example.com" }),
        json!({ "kind": "server", "url": "https://user:pass@example.com" }),
        json!("not-an-object"),
    ];
    for target in invalid_targets {
        let result = manager
            .connect_remote_json(&target, Some("req-invalid".to_owned()), None)
            .await;
        assert!(!result.success, "{target}");
        assert_eq!(
            result.reason_code.as_deref(),
            Some("remote-connection-unknown")
        );
        assert_eq!(result.retryable, Some(false));
        assert!(result
            .error
            .as_deref()
            .unwrap_or("")
            .contains("Invalid remote target"));
    }

    let result = manager
        .connect_remote_json(
            &server_target(),
            Some("req-context".to_owned()),
            Some(&json!({ "confirmSourceServerInstall": "yes" })),
        )
        .await;
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-connection-unknown")
    );
    assert!(result
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Invalid connect context"));

    assert!(transport.calls().is_empty());
    assert!(manager.session_snapshots().is_empty());
    assert!(manager.pending_request_ids().is_empty());
}

#[tokio::test]
async fn cancel_pending_connection_by_request_id_and_all() {
    let transport = MemoryRemoteSessionTransport::new().with_connect_delay_ms(400);
    let manager = default_manager(transport.clone());
    let closed = subscribe_closed(&manager);
    let logs = subscribe_log(&manager);

    let task_manager = manager.clone();
    let target = server_target();
    let handle = tokio::spawn(async move {
        task_manager
            .connect_remote_json(&target, Some("req-cancel".to_owned()), None)
            .await
    });
    wait_until(|| !manager.pending_request_ids().is_empty()).await;
    assert_eq!(manager.pending_request_ids(), vec!["req-cancel".to_owned()]);
    manager.cancel_pending_remote_connection(Some("req-cancel"));
    let result = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("connect task finishes")
        .expect("task did not panic");
    assert!(!result.success);
    assert_eq!(
        result.reason_code.as_deref(),
        Some("remote-connection-canceled")
    );
    assert_eq!(result.retryable, Some(true));
    assert!(result.session_id.is_none());
    assert!(manager.session_snapshots().is_empty());
    assert!(closed.lock().unwrap().is_empty());
    assert!(transport.closed_handles().is_empty());
    wait_until(|| manager.pending_request_ids().is_empty()).await;
    assert!(logs
        .lock()
        .unwrap()
        .iter()
        .any(|entry| entry.message == "Remote connection canceled"));

    // Unknown request ids are a no-op.
    manager.cancel_pending_remote_connection(Some("missing-id"));

    // Cancel-all cancels every in-flight connect.
    let task_manager_a = manager.clone();
    let task_manager_b = manager.clone();
    let first = tokio::spawn(async move {
        task_manager_a
            .connect_remote_json(&server_target(), Some("req-a".to_owned()), None)
            .await
    });
    let second = tokio::spawn(async move {
        task_manager_b
            .connect_remote_json(&server_target(), Some("req-b".to_owned()), None)
            .await
    });
    wait_until(|| manager.pending_request_ids().len() == 2).await;
    manager.cancel_pending_remote_connection(None);
    let first_result = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("first finishes")
        .unwrap();
    let second_result = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("second finishes")
        .unwrap();
    for result in [first_result, second_result] {
        assert!(!result.success);
        assert_eq!(
            result.reason_code.as_deref(),
            Some("remote-connection-canceled")
        );
    }
    assert!(closed.lock().unwrap().is_empty());
    assert!(manager.session_snapshots().is_empty());
}

#[tokio::test]
async fn bind_session_context_identities_and_previous_identity() {
    let transport = MemoryRemoteSessionTransport::new().with_source_server_id("srv-bind");
    let manager = default_manager(transport);

    let connected = manager
        .connect_remote_json(&server_target(), Some("req-bind".to_owned()), None)
        .await;
    let session_id = connected.session_id.unwrap();

    let bound = manager.bind_remote_workspace_session_context_json(&json!({
        "remoteSessionId": session_id,
        "workspacePath": " /work/app/ ",
        "workspacePurpose": "project"
    }));
    let result = bound.clone().into_result().expect("bind should succeed");
    assert_eq!(result.source_server_id.as_deref(), Some("srv-bind"));
    assert_eq!(result.remote_session_id, session_id);
    assert_eq!(result.workspace_path, "/work/app/");
    assert_eq!(
        result.workspace_identity,
        "remote:server:srv-bind:/work/app"
    );
    assert_eq!(result.workspace_purpose, Some(WorkspacePurpose::Project));
    assert!(result.previous_workspace_identity.is_none());
    let bound_json = serde_json::to_value(&bound).unwrap();
    assert_eq!(bound_json["success"], true);
    assert_eq!(
        bound_json["result"]["workspaceIdentity"],
        "remote:server:srv-bind:/work/app"
    );

    let rebound = manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/other",
            "workspaceIdentity": "stale-renderer-identity",
            "workspacePurpose": "conversation"
        }))
        .into_result()
        .unwrap();
    assert_eq!(
        rebound.workspace_identity,
        "remote:server:srv-bind:/work/other"
    );
    assert_eq!(
        rebound.previous_workspace_identity.as_deref(),
        Some("remote:server:srv-bind:/work/app")
    );
    assert_eq!(
        rebound.workspace_purpose,
        Some(WorkspacePurpose::Conversation)
    );

    // Missing session is a structured failure with the UI's bind error code.
    let missing = manager.bind_remote_workspace_session_context_json(&json!({
        "remoteSessionId": "missing-session",
        "workspacePath": "/work/app"
    }));
    let missing_json = serde_json::to_value(&missing).unwrap();
    assert_eq!(missing_json["success"], false);
    assert_eq!(
        missing_json["reasonCode"],
        "remote-workspace-bind-session-missing"
    );
    assert_eq!(missing_json["retryable"], true);
    assert!(missing.clone().into_result().is_err());

    // Invalid request payloads.
    for invalid in [
        json!({ "remoteSessionId": session_id, "workspacePath": "" }),
        json!({ "remoteSessionId": session_id, "workspacePath": "/work", "workspacePurpose": "bogus" }),
        json!({ "remoteSessionId": session_id, "workspacePath": "/work", "extra": 1 }),
    ] {
        let outcome = manager.bind_remote_workspace_session_context_json(&invalid);
        assert!(outcome.clone().into_result().is_err(), "{invalid}");
    }
}

#[tokio::test]
async fn bind_identity_uses_connect_context_and_target_kind() {
    let transport =
        MemoryRemoteSessionTransport::new().with_resolved_wsl_target(ResolvedWslTarget {
            distro: "Ubuntu".to_owned(),
            user: "dev".to_owned(),
        });
    let manager = default_manager(transport);

    // Server target: context identity is provisional; bind computes the
    // authoritative identity and reports the replaced one.
    let connected = manager
        .connect_remote_json(
            &server_target(),
            Some("req-legacy".to_owned()),
            Some(&json!({
                "workspacePath": "/work/app",
                "workspaceIdentity": "remote:ssh:legacy:22:alice:/work/app"
            })),
        )
        .await;
    let session_id = connected.session_id.unwrap();
    let bound = manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .into_result()
        .unwrap();
    assert_eq!(
        bound.workspace_identity,
        format!(
            "remote:server:{}:/work/app",
            DEFAULT_MEMORY_SOURCE_SERVER_ID
        )
    );
    assert_eq!(
        bound.previous_workspace_identity.as_deref(),
        Some("remote:ssh:legacy:22:alice:/work/app")
    );

    // SSH target identity comes from witcode-remote's identity builder.
    let ssh = manager
        .connect_remote_json(&ssh_target(), Some("req-ssh-bind".to_owned()), None)
        .await;
    let ssh_session = ssh.session_id.unwrap();
    let ssh_bound = manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": ssh_session,
            "workspacePath": "/home/alice/app"
        }))
        .into_result()
        .unwrap();
    assert_eq!(
        ssh_bound.workspace_identity,
        "remote:ssh:example.com:2222:alice:/home/alice/app"
    );

    // WSL uses the transport-confirmed identity when distro/user were omitted.
    let wsl = manager
        .connect_remote_json(
            &json!({ "kind": "wsl" }),
            Some("req-wsl-bind".to_owned()),
            None,
        )
        .await;
    let wsl_session = wsl.session_id.unwrap();
    let wsl_bound = manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": wsl_session,
            "workspacePath": "/home/dev/project"
        }))
        .into_result()
        .unwrap();
    assert_eq!(
        wsl_bound.workspace_identity,
        "remote:wsl:Ubuntu:dev:/home/dev/project"
    );
    assert_eq!(wsl.resolved_wsl_target.unwrap().distro, "Ubuntu");
}

#[tokio::test]
async fn bind_and_tab_ownership_is_isolated_per_window_manager() {
    let manager_a = manager_with(
        MemoryRemoteSessionTransport::new(),
        "win-a",
        DEFAULT_RECOVERY_LIMIT,
        DEFAULT_LOG_CAPACITY,
    );
    let manager_b = manager_with(
        MemoryRemoteSessionTransport::new(),
        "win-b",
        DEFAULT_RECOVERY_LIMIT,
        DEFAULT_LOG_CAPACITY,
    );
    let connected = manager_a
        .connect_remote_json(&server_target(), Some("req-a".to_owned()), None)
        .await;
    let session_id = connected.session_id.unwrap();

    let foreign = manager_b.bind_remote_workspace_session_context_json(&json!({
        "remoteSessionId": session_id,
        "workspacePath": "/work/app"
    }));
    let foreign_json = serde_json::to_value(&foreign).unwrap();
    assert_eq!(foreign_json["success"], false);
    assert_eq!(
        foreign_json["reasonCode"],
        "remote-workspace-bind-session-missing"
    );
    assert!(manager_b.bind_tab_to_session(&session_id, "tab-x").is_err());
    assert!(manager_a.session_snapshot(&session_id).is_some());
    assert!(manager_b.session_snapshot(&session_id).is_none());
    // Dispose is scoped to its manager and idempotent.
    manager_b.dispose_remote_session(&session_id).await.unwrap();
    assert!(manager_a.session_snapshot(&session_id).is_some());
}

#[tokio::test]
async fn dispose_cleans_session_tab_bindings_attachments_and_is_idempotent() {
    let transport = MemoryRemoteSessionTransport::new().with_settings_attachments(true);
    let manager = default_manager(transport.clone());
    let closed = subscribe_closed(&manager);
    let logs = subscribe_log(&manager);

    let connected = manager
        .connect_remote_json(&server_target(), Some("req-dispose".to_owned()), None)
        .await;
    let session_id = connected.session_id.unwrap();
    manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .into_result()
        .unwrap();
    manager.bind_tab_to_session(&session_id, "tab-1").unwrap();
    manager.bind_tab_to_session(&session_id, "tab-2").unwrap();
    assert_eq!(
        manager.tab_bindings_for_session(&session_id),
        vec!["tab-1".to_owned(), "tab-2".to_owned()]
    );
    assert_eq!(
        manager.session_id_for_tab("tab-1").as_deref(),
        Some(session_id.as_str())
    );
    let attachment = manager
        .request_source_settings_attachment("11111111-1111-4111-8111-111111111111")
        .await
        .unwrap();
    assert_eq!(manager.settings_attachments().len(), 1);

    manager.dispose_remote_session(&session_id).await.unwrap();
    assert!(manager.session_snapshot(&session_id).is_none());
    assert!(manager.tab_bindings_for_session(&session_id).is_empty());
    assert!(manager.session_id_for_tab("tab-1").is_none());
    assert!(manager.settings_attachments().is_empty());
    assert_eq!(
        transport.released_attachments(),
        vec![attachment.attachment_id]
    );
    assert_eq!(transport.closed_handles().len(), 1);
    assert!(closed.lock().unwrap().is_empty());
    assert!(logs
        .lock()
        .unwrap()
        .iter()
        .any(|entry| entry.message == "Remote session disposed"
            && entry.session_id.as_deref() == Some(session_id.as_str())));

    // Repeated and unknown disposals are harmless no-ops.
    manager.dispose_remote_session(&session_id).await.unwrap();
    manager.dispose_remote_session("missing").await.unwrap();
    assert_eq!(transport.closed_handles().len(), 1);
    let failed_bind = manager.bind_remote_workspace_session_context_json(&json!({
        "remoteSessionId": session_id,
        "workspacePath": "/work/app"
    }));
    assert!(failed_bind.clone().into_result().is_err());
}

#[tokio::test]
async fn dispose_surfaces_close_error_after_local_cleanup() {
    let transport = MemoryRemoteSessionTransport::new()
        .with_close_error(ServiceError::new("close failed for /secret/path"));
    let manager = default_manager(transport.clone());
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-close-err".to_owned()), None)
        .await;
    let session_id = connected.session_id.unwrap();
    let error = manager
        .dispose_remote_session(&session_id)
        .await
        .unwrap_err();
    assert!(error.message.contains("close failed"));
    assert!(manager.session_snapshot(&session_id).is_none());
    assert_eq!(transport.closed_handles().len(), 1);
}

#[tokio::test]
async fn request_source_settings_attachment_capability_and_errors() {
    let source_id = DEFAULT_MEMORY_SOURCE_SERVER_ID;

    // Capabilities present but transport cannot open attachments -> explicit error.
    let unsupported_transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(unsupported_transport.clone());
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-att-1".to_owned()), None)
        .await;
    assert!(connected.success);
    let error = manager
        .request_source_settings_attachment(source_id)
        .await
        .unwrap_err();
    assert_eq!(
        error.code.as_deref(),
        Some("source-settings-attachment-unavailable")
    );
    assert!(!error.message.is_empty());
    assert!(manager.settings_attachments().is_empty());
    assert!(unsupported_transport
        .calls()
        .iter()
        .any(|call| matches!(call, MemoryTransportCall::RequestSettingsAttachment { .. })));

    // Missing capabilities short-circuit before touching the transport.
    let no_rpc = MemoryRemoteSessionTransport::new()
        .with_capabilities(ServerCapabilities::from_json(&json!({
            "desktopContinuous": true,
            "websocketRpc": false
        })))
        .with_settings_attachments(true);
    let manager = default_manager(no_rpc.clone());
    manager
        .connect_remote_json(&server_target(), Some("req-att-2".to_owned()), None)
        .await;
    let error = manager
        .request_source_settings_attachment(source_id)
        .await
        .unwrap_err();
    assert_eq!(
        error.code.as_deref(),
        Some("source-settings-attachment-unsupported")
    );
    assert_eq!(error.retryable, Some(false));
    assert!(!no_rpc
        .calls()
        .iter()
        .any(|call| matches!(call, MemoryTransportCall::RequestSettingsAttachment { .. })));

    // Enabled transport returns configuration-only attachments with no workspace.
    let enabled = MemoryRemoteSessionTransport::new().with_settings_attachments(true);
    let manager = default_manager(enabled.clone());
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-att-3".to_owned()), None)
        .await;
    let session_id = connected.session_id.clone().unwrap();
    let first = manager
        .request_source_settings_attachment(source_id)
        .await
        .unwrap();
    let first_json = serde_json::to_value(&first).unwrap();
    assert_eq!(
        first_json.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["attachmentId"]
    );
    assert!(first
        .attachment_id
        .starts_with("memory-settings-attachment-"));
    let second = manager
        .request_source_settings_attachment(source_id)
        .await
        .unwrap();
    assert_ne!(first.attachment_id, second.attachment_id);
    let attachments = manager.settings_attachments();
    assert_eq!(attachments.len(), 2);
    assert!(attachments.iter().all(|attachment| {
        attachment.scope == "source-settings"
            && !attachment.has_workspace
            && attachment.source_server_id == source_id
    }));

    // Unknown Source, empty id, and degraded connection are explicit errors.
    let unknown = manager
        .request_source_settings_attachment("99999999-9999-4999-8999-999999999999")
        .await
        .unwrap_err();
    assert_eq!(
        unknown.code.as_deref(),
        Some("source-settings-attachment-unavailable")
    );
    let empty = manager
        .request_source_settings_attachment("  ")
        .await
        .unwrap_err();
    assert_eq!(empty.retryable, Some(false));

    manager
        .handle_host_exit(
            &session_id,
            HostExitDetail {
                recoverable: Some(true),
                ..HostExitDetail::default()
            },
        )
        .await;
    let degraded = manager
        .request_source_settings_attachment(source_id)
        .await
        .unwrap_err();
    assert_eq!(
        degraded.code.as_deref(),
        Some("source-settings-attachment-unavailable")
    );

    // Terminal cleanup releases attachments when no session remains.
    manager.dispose_remote_session(&session_id).await.unwrap();
    assert!(manager.settings_attachments().is_empty());
    assert_eq!(enabled.released_attachments().len(), 2);
}

#[tokio::test]
async fn host_exit_recovery_cycle_and_reconnect_rotation() {
    let transport = MemoryRemoteSessionTransport::new().with_source_server_id("srv-recover");
    let manager = manager_with(transport.clone(), "main", 3, DEFAULT_LOG_CAPACITY);
    let closed = subscribe_closed(&manager);
    let reconnected = subscribe_reconnected(&manager);

    let connected = manager
        .connect_remote_json(&server_target(), Some("req-recover".to_owned()), None)
        .await;
    let session_id = connected.session_id.unwrap();
    manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app",
            "workspacePurpose": "project"
        }))
        .into_result()
        .unwrap();
    manager.bind_tab_to_session(&session_id, "tab-1").unwrap();

    let event = manager
        .handle_host_exit(
            &session_id,
            HostExitDetail {
                exit_code: Some(1),
                signal: None,
                error: Some("host exited password=abc https://host.example/path".to_owned()),
                recoverable: None,
                reason_code: None,
                retryable: None,
            },
        )
        .await
        .expect("close event");
    assert_eq!(event.reason, RemoteSessionClosedReason::HostExit);
    assert_eq!(event.exit_code, Some(1));
    assert!(event.signal.is_none());
    let event_json = serde_json::to_value(&event).unwrap();
    assert_eq!(event_json["reason"], "host-exit");
    assert_eq!(event_json["exitCode"], 1);
    assert!(event_json["signal"].is_null());
    assert_eq!(event_json["recoverable"], true);
    assert_eq!(event_json["recoveryAttempt"], 1);
    assert_eq!(event_json["recoveryLimit"], 3);
    assert!(event_json.get("recoveryBudgetExhausted").is_none());
    let error = event.error.as_deref().unwrap();
    assert!(!error.contains("password=abc"));
    assert!(!error.contains("host.example"));
    assert_eq!(closed.lock().unwrap().len(), 1);

    let snapshot = manager.session_snapshot(&session_id).unwrap();
    assert_eq!(snapshot.state, "recovering");
    assert_eq!(snapshot.recovery_attempt, Some(1));
    assert_eq!(snapshot.tab_ids, vec!["tab-1".to_owned()]);

    // Degraded connection is not reused by new connect attempts.
    let fresh = manager
        .connect_remote_json(&server_target(), Some("req-fresh".to_owned()), None)
        .await;
    assert!(fresh.success);
    assert!(fresh.reused_connection_target.is_none());
    let fresh_session = fresh.session_id.unwrap();
    assert_ne!(fresh_session, session_id);
    assert_eq!(
        transport
            .calls()
            .iter()
            .filter(|call| matches!(call, MemoryTransportCall::Connect { .. }))
            .count(),
        2
    );

    let reconnected_event = manager
        .handle_session_reconnected(&session_id, None)
        .unwrap()
        .expect("reconnected event");
    assert_eq!(reconnected_event.previous_session_id, session_id);
    let new_session = reconnected_event.session_id.clone();
    assert_ne!(new_session, session_id);
    assert_eq!(reconnected_event.workspace_path, "/work/app");
    assert_eq!(
        reconnected_event.workspace_identity,
        "remote:server:srv-recover:/work/app"
    );
    assert_eq!(reconnected.lock().unwrap().len(), 1);
    let reconnected_json = serde_json::to_value(&reconnected_event).unwrap();
    assert_eq!(reconnected_json["previousSessionId"], session_id);
    assert_eq!(reconnected_json["sessionId"], new_session);

    assert!(manager.session_snapshot(&session_id).is_none());
    let new_snapshot = manager.session_snapshot(&new_session).unwrap();
    assert_eq!(new_snapshot.state, "active");
    assert!(new_snapshot.recovery_attempt.is_none());
    assert_eq!(new_snapshot.tab_ids, vec!["tab-1".to_owned()]);
    assert_eq!(
        manager.session_id_for_tab("tab-1").as_deref(),
        Some(new_session.as_str())
    );
    assert!(manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .clone()
        .into_result()
        .is_err());

    // A fresh exit after reconnect starts the recovery budget at attempt 1.
    let second_exit = manager
        .handle_host_exit(&new_session, HostExitDetail::default())
        .await
        .unwrap();
    assert_eq!(second_exit.recoverable, Some(true));
    assert_eq!(second_exit.recovery_attempt, Some(1));
    assert_eq!(
        manager.session_snapshot(&new_session).unwrap().state,
        "recovering"
    );
    manager.dispose_remote_session(&new_session).await.unwrap();
    manager
        .dispose_remote_session(&fresh_session)
        .await
        .unwrap();
}

#[tokio::test]
async fn host_exit_recovery_budget_exhausted_terminates_and_cleans_up() {
    let transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id("srv-budget")
        .with_settings_attachments(true);
    let manager = manager_with(transport.clone(), "main", 2, DEFAULT_LOG_CAPACITY);
    let closed = subscribe_closed(&manager);
    let reconnected = subscribe_reconnected(&manager);

    let connected = manager
        .connect_remote_json(&server_target(), Some("req-budget".to_owned()), None)
        .await;
    let session_id = connected.session_id.unwrap();
    manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .into_result()
        .unwrap();
    manager
        .bind_tab_to_session(&session_id, "tab-budget")
        .unwrap();
    let attachment = manager
        .request_source_settings_attachment("srv-budget")
        .await
        .unwrap();

    let first = manager
        .handle_host_exit(&session_id, HostExitDetail::default())
        .await
        .unwrap();
    assert_eq!(first.recoverable, Some(true));
    assert_eq!(first.recovery_attempt, Some(1));
    let second = manager
        .handle_host_exit(&session_id, HostExitDetail::default())
        .await
        .unwrap();
    assert_eq!(second.recoverable, Some(true));
    assert_eq!(second.recovery_attempt, Some(2));
    assert_eq!(second.recovery_limit, Some(2));

    let exhausted = manager
        .handle_host_exit(
            &session_id,
            HostExitDetail {
                exit_code: Some(137),
                signal: Some("SIGKILL".to_owned()),
                error: Some("killed".to_owned()),
                recoverable: None,
                reason_code: None,
                retryable: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(exhausted.recoverable, Some(false));
    assert_eq!(exhausted.recovery_attempt, Some(2));
    assert_eq!(exhausted.recovery_limit, Some(2));
    assert_eq!(exhausted.recovery_budget_exhausted, Some(true));
    assert_eq!(
        exhausted.reason_code.as_deref(),
        Some("remote-recovery-budget-exhausted")
    );
    assert_eq!(exhausted.retryable, Some(true));
    assert_eq!(exhausted.exit_code, Some(137));
    assert_eq!(exhausted.signal.as_deref(), Some("SIGKILL"));
    assert_eq!(closed.lock().unwrap().len(), 3);

    assert!(manager.session_snapshot(&session_id).is_none());
    assert!(manager.tab_bindings_for_session(&session_id).is_empty());
    assert!(manager.session_id_for_tab("tab-budget").is_none());
    assert!(manager.settings_attachments().is_empty());
    assert_eq!(
        transport.released_attachments(),
        vec![attachment.attachment_id]
    );
    assert_eq!(transport.closed_handles().len(), 1);
    assert!(manager
        .handle_session_reconnected(&session_id, None)
        .is_err());
    assert!(reconnected.lock().unwrap().is_empty());
    assert!(manager
        .handle_host_exit("unknown-session", HostExitDetail::default())
        .await
        .is_none());
    assert_eq!(closed.lock().unwrap().len(), 3);

    // Explicit non-recoverable exit terminates immediately without budget flag.
    let fresh = manager
        .connect_remote_json(&server_target(), Some("req-terminal".to_owned()), None)
        .await;
    let fresh_id = fresh.session_id.unwrap();
    let terminal = manager
        .handle_host_exit(
            &fresh_id,
            HostExitDetail {
                exit_code: Some(0),
                signal: None,
                error: Some("fatal error".to_owned()),
                recoverable: Some(false),
                reason_code: Some("remote-host-unreachable".to_owned()),
                retryable: Some(false),
            },
        )
        .await
        .unwrap();
    assert_eq!(terminal.recoverable, Some(false));
    assert!(terminal.recovery_budget_exhausted.is_none());
    assert_eq!(
        terminal.reason_code.as_deref(),
        Some("remote-host-unreachable")
    );
    assert_eq!(terminal.retryable, Some(false));
    assert_eq!(terminal.error.as_deref(), Some("fatal error"));
    assert!(manager.session_snapshot(&fresh_id).is_none());
}

#[tokio::test]
async fn log_ring_buffer_replays_recent_entries_and_unsubscribe_stops_delivery() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = manager_with(transport, "main", DEFAULT_RECOVERY_LIMIT, 4);
    let live = subscribe_log(&manager);

    let first = manager
        .connect_remote_json(&server_target(), Some("req-old".to_owned()), None)
        .await;
    let first_session = first.session_id.unwrap();
    manager
        .dispose_remote_session(&first_session)
        .await
        .unwrap();
    let second = manager
        .connect_remote_json(&server_target(), Some("req-new".to_owned()), None)
        .await;
    let second_session = second.session_id.unwrap();

    // Live subscriber saw all five entries; the ring buffer keeps the last 4.
    let live_entries = live.lock().unwrap().clone();
    assert_eq!(live_entries.len(), 5);
    let buffered = manager.connection_logs();
    assert_eq!(buffered.len(), 4);
    let messages: Vec<&str> = buffered
        .iter()
        .map(|entry| entry.message.as_str())
        .collect();
    assert_eq!(
        messages,
        vec![
            "Remote connection ready",
            "Remote session disposed",
            "Checking the remote device",
            "Remote connection ready"
        ]
    );
    assert_eq!(buffered[0].request_id.as_deref(), Some("req-old"));
    assert_eq!(
        buffered[0].session_id.as_deref(),
        Some(first_session.as_str())
    );
    assert_eq!(buffered[3].request_id.as_deref(), Some("req-new"));
    assert_eq!(
        buffered[3].session_id.as_deref(),
        Some(second_session.as_str())
    );
    assert!(buffered
        .iter()
        .all(|entry| entry.timestamp == "2023-11-14T22:13:20.000Z"));

    // New subscribers receive the replay synchronously in oldest → newest order.
    let replayed = collect();
    let sink = Arc::clone(&replayed);
    let subscription = manager.subscribe_connection_log(Arc::new(move |entry| {
        sink.lock().unwrap().push(entry.clone());
    }));
    assert_eq!(*replayed.lock().unwrap(), buffered);
    manager.unsubscribe_connection_log(subscription);

    // Unsubscribed handler no longer receives live entries.
    let after_unsubscribe = collect();
    let sink = Arc::clone(&after_unsubscribe);
    let revoked = manager.subscribe_connection_log(Arc::new(move |entry| {
        sink.lock().unwrap().push(entry.clone());
    }));
    after_unsubscribe.lock().unwrap().clear();
    manager.unsubscribe_connection_log(revoked);
    manager
        .dispose_remote_session(&second_session)
        .await
        .unwrap();
    assert!(after_unsubscribe.lock().unwrap().is_empty());
    assert_eq!(
        manager.connection_logs().last().unwrap().message,
        "Remote session disposed"
    );
}

#[tokio::test]
async fn transport_log_events_are_forwarded_and_sanitized() {
    // Use a tiny custom transport that emits a transport log containing secrets.
    struct LoggingTransport {
        inner: MemoryRemoteSessionTransport,
    }
    impl RemoteSessionTransport for LoggingTransport {
        fn connect<'a>(
            &'a self,
            request: &'a RemoteTransportConnectRequest,
            context: witcode_remote::TransportContext,
        ) -> witcode_remote::BoxFuture<'a, Result<TransportConnection, RemoteTransportError>>
        {
            Box::pin(async move {
                context.log(
                    "probe",
                    "connecting with password=super-secret to https://host.example/x /private/key",
                    None,
                    Some(0.5),
                );
                context.log(
                    "handshake",
                    "warn: slow handshake super-secret",
                    Some("warn"),
                    None,
                );
                context.log("empty", "   ", None, None);
                let event: TransportLogEvent = TransportLogEvent {
                    phase: "user".to_owned(),
                    message: "user error".to_owned(),
                    progress: None,
                    level: Some("error".to_owned()),
                };
                let _ = event;
                self.inner.connect(request, context).await
            })
        }

        fn close<'a>(
            &'a self,
            connection: &'a TransportConnection,
        ) -> witcode_remote::BoxFuture<'a, witcode_remote::ServiceResult<()>> {
            self.inner.close(connection)
        }
    }

    let inner = MemoryRemoteSessionTransport::new();
    let manager = RemoteSessionManager::new(RemoteSessionManagerOptions::new(Arc::new(
        LoggingTransport { inner },
    )));
    let logs = subscribe_log(&manager);
    let result = manager
        .connect_remote_json(
            &json!({
                "kind": "ssh",
                "host": "h.example",
                "username": "alice",
                "password": "super-secret"
            }),
            Some("req-log".to_owned()),
            None,
        )
        .await;
    assert!(result.success);
    let entries = logs.lock().unwrap().clone();
    let probe = entries
        .iter()
        .find(|entry| entry.source == "probe")
        .expect("transport log forwarded");
    assert!(!probe.message.contains("super-secret"));
    assert!(!probe.message.contains("host.example"));
    assert!(!probe.message.contains("/private/key"));
    let handshake = entries
        .iter()
        .find(|entry| entry.source == "handshake")
        .expect("warn log forwarded");
    assert_eq!(handshake.level, RemoteLogLevel::Warn);
    assert!(!handshake.message.contains("super-secret"));
    assert!(entries.iter().all(|entry| !entry.message.trim().is_empty()));
}

#[tokio::test]
async fn reconnect_then_dispose_releases_connection_and_attachments() {
    let transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id("srv-reconnect-dispose")
        .with_settings_attachments(true);
    let manager = manager_with(transport.clone(), "main", 3, DEFAULT_LOG_CAPACITY);
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-reconnect-1".to_owned()), None)
        .await;
    assert!(connected.success);
    let session_id = connected.session_id.unwrap();
    manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .into_result()
        .unwrap();
    let attachment = manager
        .request_source_settings_attachment("srv-reconnect-dispose")
        .await
        .unwrap();
    assert_eq!(manager.settings_attachments().len(), 1);

    let exit = manager
        .handle_host_exit(&session_id, HostExitDetail::default())
        .await
        .unwrap();
    assert_eq!(exit.recoverable, Some(true));

    let reconnected = manager
        .handle_session_reconnected(&session_id, None)
        .unwrap()
        .expect("reconnected event");
    let new_session = reconnected.session_id;
    assert_ne!(new_session, session_id);
    assert!(manager.session_snapshot(&session_id).is_none());
    assert!(manager.session_snapshot(&new_session).is_some());
    assert!(transport.closed_handles().is_empty());
    assert!(transport.released_attachments().is_empty());

    manager.dispose_remote_session(&new_session).await.unwrap();
    assert!(manager.session_snapshot(&new_session).is_none());
    assert!(manager.settings_attachments().is_empty());
    assert_eq!(
        transport.released_attachments(),
        vec![attachment.attachment_id]
    );
    assert_eq!(
        transport.closed_handles(),
        vec!["memory-connection-1".to_owned()]
    );
}

#[tokio::test]
async fn reconnect_then_budget_exhausted_releases_connection_and_attachments() {
    let transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id("srv-reconnect-budget")
        .with_settings_attachments(true);
    let manager = manager_with(transport.clone(), "main", 1, DEFAULT_LOG_CAPACITY);
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-reconnect-2".to_owned()), None)
        .await;
    assert!(connected.success);
    let session_id = connected.session_id.unwrap();
    manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .into_result()
        .unwrap();
    manager
        .bind_tab_to_session(&session_id, "tab-reconnect")
        .unwrap();
    let attachment = manager
        .request_source_settings_attachment("srv-reconnect-budget")
        .await
        .unwrap();

    let first_exit = manager
        .handle_host_exit(&session_id, HostExitDetail::default())
        .await
        .unwrap();
    assert_eq!(first_exit.recoverable, Some(true));
    let reconnected = manager
        .handle_session_reconnected(&session_id, None)
        .unwrap()
        .expect("reconnected event");
    let new_session = reconnected.session_id;

    let second_exit = manager
        .handle_host_exit(&new_session, HostExitDetail::default())
        .await
        .unwrap();
    assert_eq!(second_exit.recoverable, Some(true));
    assert_eq!(second_exit.recovery_attempt, Some(1));
    let exhausted = manager
        .handle_host_exit(&new_session, HostExitDetail::default())
        .await
        .unwrap();
    assert_eq!(exhausted.recoverable, Some(false));
    assert_eq!(exhausted.recovery_budget_exhausted, Some(true));
    assert_eq!(
        exhausted.reason_code.as_deref(),
        Some("remote-recovery-budget-exhausted")
    );

    assert!(manager.session_snapshot(&new_session).is_none());
    assert!(manager.tab_bindings_for_session(&new_session).is_empty());
    assert!(manager.session_id_for_tab("tab-reconnect").is_none());
    assert!(manager.settings_attachments().is_empty());
    assert_eq!(
        transport.released_attachments(),
        vec![attachment.attachment_id]
    );
    assert_eq!(
        transport.closed_handles(),
        vec!["memory-connection-1".to_owned()]
    );
}

#[tokio::test]
async fn shared_connection_reconnect_migrates_session_ids_per_session() {
    let transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id("srv-shared-reconnect")
        .with_settings_attachments(true);
    let manager = manager_with(transport.clone(), "main", 2, DEFAULT_LOG_CAPACITY);
    let first = manager
        .connect_remote_json(&server_target(), Some("req-shared-1".to_owned()), None)
        .await;
    let second = manager
        .connect_remote_json(&server_target(), Some("req-shared-2".to_owned()), None)
        .await;
    assert!(first.success);
    assert!(second.success);
    assert!(second.reused_connection_target.is_some());
    let first_id = first.session_id.unwrap();
    let second_id = second.session_id.unwrap();
    assert_eq!(
        manager.session_snapshot(&first_id).unwrap().connection_id,
        manager.session_snapshot(&second_id).unwrap().connection_id
    );
    for session_id in [&first_id, &second_id] {
        manager
            .bind_remote_workspace_session_context_json(&json!({
                "remoteSessionId": session_id,
                "workspacePath": "/work/shared"
            }))
            .into_result()
            .unwrap();
    }
    let attachment = manager
        .request_source_settings_attachment("srv-shared-reconnect")
        .await
        .unwrap();

    manager
        .handle_host_exit(&first_id, HostExitDetail::default())
        .await
        .unwrap();
    let first_reconnected = manager
        .handle_session_reconnected(&first_id, None)
        .unwrap()
        .expect("first reconnected event");
    let first_new = first_reconnected.session_id;

    manager
        .handle_host_exit(&second_id, HostExitDetail::default())
        .await
        .unwrap();
    let updated = TransportConnection {
        transport_handle: "memory-connection-1-updated".to_owned(),
        backend: TransportBackend::ServerEndpoint,
        source_server_id: Some("srv-shared-reconnect".to_owned()),
        profile_id: None,
        resolved_wsl_target: None,
        server_version: None,
        capabilities: ServerCapabilities::from_json(&json!({
            "desktopContinuous": true,
            "websocketRpc": true
        })),
    };
    let second_reconnected = manager
        .handle_session_reconnected(&second_id, Some(updated))
        .unwrap()
        .expect("second reconnected event");
    let second_new = second_reconnected.session_id;
    assert_ne!(first_new, second_new);

    // Replacing the existing connection's transport closes the previous
    // handle outside the lock while the rotated session stays alive.
    wait_until(|| {
        transport
            .closed_handles()
            .iter()
            .any(|handle| handle == "memory-connection-1")
    })
    .await;
    assert_eq!(
        transport.closed_handles(),
        vec!["memory-connection-1".to_owned()]
    );

    // Disposing the first rotated session keeps the shared connection alive.
    manager.dispose_remote_session(&first_new).await.unwrap();
    assert_eq!(manager.session_snapshots().len(), 1);
    assert_eq!(transport.closed_handles().len(), 1);
    assert!(transport.released_attachments().is_empty());
    assert_eq!(manager.settings_attachments().len(), 1);

    // Disposing the last rotated session closes the updated handle and
    // releases the settings attachment.
    manager.dispose_remote_session(&second_new).await.unwrap();
    assert!(manager.session_snapshots().is_empty());
    assert!(manager.settings_attachments().is_empty());
    assert_eq!(
        transport.released_attachments(),
        vec![attachment.attachment_id]
    );
    let mut closed = transport.closed_handles();
    closed.sort();
    assert_eq!(
        closed,
        vec![
            "memory-connection-1".to_owned(),
            "memory-connection-1-updated".to_owned()
        ]
    );
}

#[tokio::test]
async fn settings_attachment_transport_error_is_sanitized() {
    let source_id = "srv-att-error";
    let transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id(source_id)
        .with_settings_attachment_error(
            ServiceError::new(
                "open failed at https://device.example/api?token=tok-secret password=hunter2",
            )
            .with_code("remote-connection-timeout")
            .with_retryable(true),
        );
    let manager = default_manager(transport);
    let logs = subscribe_log(&manager);
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-att-error".to_owned()), None)
        .await;
    assert!(connected.success);
    let error = manager
        .request_source_settings_attachment(source_id)
        .await
        .unwrap_err();
    assert!(!error.message.is_empty());
    assert!(!error.message.contains("tok-secret"));
    assert!(!error.message.contains("hunter2"));
    assert!(!error.message.contains("device.example"));
    assert_eq!(error.code.as_deref(), Some("remote-connection-timeout"));
    assert_eq!(error.retryable, Some(true));
    let entries = logs.lock().unwrap().clone();
    let failure = entries
        .iter()
        .find(|entry| entry.source == "attachment" && entry.level == RemoteLogLevel::Error)
        .expect("attachment error logged");
    assert!(!failure.message.contains("tok-secret"));
    assert!(!failure.message.contains("hunter2"));
    assert!(!failure.message.contains("device.example"));
    assert!(manager.settings_attachments().is_empty());

    // Empty transport error text falls back to a fixed, non-empty message.
    let empty_error_transport = MemoryRemoteSessionTransport::new()
        .with_source_server_id(source_id)
        .with_settings_attachment_error(ServiceError::new("   "));
    let manager = default_manager(empty_error_transport);
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-att-empty".to_owned()), None)
        .await;
    assert!(connected.success);
    let error = manager
        .request_source_settings_attachment(source_id)
        .await
        .unwrap_err();
    assert_eq!(error.message, "Failed to open source settings attachment");
}

#[tokio::test]
async fn server_urls_with_embedded_secrets_or_malformed_parts_are_rejected() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(transport.clone());
    for target in [
        json!({ "kind": "server", "url": "https://device.example/api?token=secret-token" }),
        json!({ "kind": "server", "url": "https://device.example#fragment" }),
        json!({ "kind": "server", "url": "https://user:pass@device.example" }),
        json!({ "kind": "server", "url": "https://device.example\\evil.example" }),
        json!({ "kind": "server", "url": "https://device.example:" }),
    ] {
        let result = manager
            .connect_remote_json(&target, Some("req-bad-url".to_owned()), None)
            .await;
        assert!(!result.success, "{target}");
        assert_eq!(
            result.reason_code.as_deref(),
            Some("remote-connection-unknown")
        );
        assert_eq!(result.retryable, Some(false));
        let error = result.error.as_deref().unwrap_or("");
        assert!(error.contains("Invalid remote target"));
        assert!(!error.contains("secret-token"));
        assert!(!error.contains("pass"));
        assert!(!serde_json::to_value(&result)
            .unwrap()
            .to_string()
            .contains("secret-token"));
    }
    assert!(transport.calls().is_empty());
    assert!(manager.session_snapshots().is_empty());
}

#[tokio::test]
async fn log_subscription_replay_precedes_logs_pushed_during_replay() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(transport);
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-replay".to_owned()), None)
        .await;
    let session_id = connected.session_id.unwrap();
    assert_eq!(manager.connection_logs().len(), 2);

    let collected: Collected<String> = collect();
    let started = Arc::new(std::sync::Barrier::new(2));
    let proceed = Arc::new(std::sync::Barrier::new(2));
    let gated = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sink = Arc::clone(&collected);
    let handler_manager = manager.clone();
    let handler_started = Arc::clone(&started);
    let handler_proceed = Arc::clone(&proceed);
    let handler_gated = Arc::clone(&gated);
    let callback_manager = handler_manager.clone();
    let subscribe_thread = std::thread::spawn(move || {
        handler_manager.subscribe_connection_log(Arc::new(
            move |entry: &RemoteConnectionRuntimeLog| {
                // Re-entrant manager introspection during replay must not deadlock.
                let _ = callback_manager.connection_logs();
                sink.lock().unwrap().push(entry.message.clone());
                if !handler_gated.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    handler_started.wait();
                    handler_proceed.wait();
                }
            },
        ))
    });
    started.wait();
    // A new log pushed while the snapshot replay is paused must be delivered
    // only after every replayed snapshot entry.
    assert!(manager
        .handle_session_reconnected(&session_id, None)
        .unwrap()
        .is_none());
    proceed.wait();
    let subscription = subscribe_thread.join().expect("subscribe thread");
    let messages = collected.lock().unwrap().clone();
    assert_eq!(
        messages,
        vec![
            "Checking the remote device".to_owned(),
            "Remote connection ready".to_owned(),
            "Remote session reconnected".to_owned(),
        ]
    );
    assert_eq!(
        manager.connection_logs().last().unwrap().message,
        "Remote session reconnected"
    );
    manager.unsubscribe_connection_log(subscription);
}

#[tokio::test]
async fn shutdown_releases_all_sessions_attachments_and_connections() {
    let transport = MemoryRemoteSessionTransport::new().with_settings_attachments(true);
    let manager = default_manager(transport.clone());
    let server_connected = manager
        .connect_remote_json(&server_target(), Some("req-shutdown-1".to_owned()), None)
        .await;
    let ssh_connected = manager
        .connect_remote_json(&ssh_target(), Some("req-shutdown-2".to_owned()), None)
        .await;
    assert!(server_connected.success);
    assert!(ssh_connected.success);
    let server_session = server_connected.session_id.unwrap();
    let ssh_session = ssh_connected.session_id.unwrap();
    manager
        .bind_tab_to_session(&server_session, "tab-server")
        .unwrap();
    manager
        .bind_tab_to_session(&ssh_session, "tab-ssh")
        .unwrap();
    let attachment = manager
        .request_source_settings_attachment(DEFAULT_MEMORY_SOURCE_SERVER_ID)
        .await
        .unwrap();
    assert_eq!(manager.session_snapshots().len(), 2);
    assert_eq!(manager.settings_attachments().len(), 1);

    manager.shutdown().await;

    assert!(manager.session_snapshots().is_empty());
    assert!(manager.settings_attachments().is_empty());
    assert!(manager.tab_bindings_for_session(&server_session).is_empty());
    assert!(manager.tab_bindings_for_session(&ssh_session).is_empty());
    assert!(manager.session_id_for_tab("tab-server").is_none());
    assert!(manager.session_id_for_tab("tab-ssh").is_none());
    assert_eq!(
        transport.released_attachments(),
        vec![attachment.attachment_id]
    );
    let mut closed = transport.closed_handles();
    closed.sort();
    assert_eq!(
        closed,
        vec![
            "memory-connection-1".to_owned(),
            "memory-connection-2".to_owned()
        ]
    );

    // Idempotent after everything has been released.
    manager.shutdown().await;
    assert_eq!(transport.released_attachments().len(), 1);
    assert_eq!(transport.closed_handles().len(), 2);
}

fn updated_connection(handle: &str) -> TransportConnection {
    TransportConnection {
        transport_handle: handle.to_owned(),
        backend: TransportBackend::ServerEndpoint,
        source_server_id: Some("srv-updated".to_owned()),
        profile_id: None,
        resolved_wsl_target: None,
        server_version: None,
        capabilities: ServerCapabilities::default(),
    }
}

async fn assert_single_close(transport: &MemoryRemoteSessionTransport, expected_handle: &str) {
    wait_until(|| {
        transport
            .closed_handles()
            .iter()
            .any(|handle| handle == expected_handle)
    })
    .await;
    // Give any erroneous duplicate close task a chance to run before
    // asserting the handle was closed exactly once.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(transport.closed_handles(), vec![expected_handle.to_owned()]);
}

#[tokio::test]
async fn reconnect_with_empty_previous_session_closes_updated_connection() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(transport.clone());
    let error = manager
        .handle_session_reconnected("", Some(updated_connection("reconnect-empty-handle")))
        .unwrap_err();
    assert!(error.message.contains("previousSessionId"));
    assert_eq!(error.retryable, Some(false));
    assert_single_close(&transport, "reconnect-empty-handle").await;
}

#[tokio::test]
async fn reconnect_with_unknown_previous_session_closes_updated_connection() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(transport.clone());
    let error = manager
        .handle_session_reconnected(
            "missing-session",
            Some(updated_connection("reconnect-unknown-handle")),
        )
        .unwrap_err();
    assert!(error.message.contains("not found"));
    assert_eq!(
        error.code.as_deref(),
        Some("remote-workspace-bind-session-missing")
    );
    assert_eq!(error.retryable, Some(true));
    assert_single_close(&transport, "reconnect-unknown-handle").await;
}

#[tokio::test]
async fn reconnect_replaces_transport_and_closes_previous_connection() {
    let transport = MemoryRemoteSessionTransport::new();
    let manager = default_manager(transport.clone());
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-replace".to_owned()), None)
        .await;
    assert!(connected.success);
    let session_id = connected.session_id.unwrap();
    manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .into_result()
        .unwrap();
    let event = manager
        .handle_session_reconnected(
            &session_id,
            Some(updated_connection("reconnect-replacement-handle")),
        )
        .unwrap()
        .expect("reconnected event");
    assert_eq!(event.previous_session_id, session_id);
    let new_session = event.session_id;
    assert_single_close(&transport, "memory-connection-1").await;
    assert!(manager.session_snapshot(&session_id).is_none());
    let snapshot = manager.session_snapshot(&new_session).unwrap();
    assert_eq!(snapshot.state, "active");
    assert_eq!(snapshot.source_server_id.as_deref(), Some("srv-updated"));

    // Disposing the rotated session closes the replacement transport.
    manager.dispose_remote_session(&new_session).await.unwrap();
    let mut closed = transport.closed_handles();
    closed.sort();
    assert_eq!(
        closed,
        vec![
            "memory-connection-1".to_owned(),
            "reconnect-replacement-handle".to_owned()
        ]
    );
}

#[tokio::test]
async fn reconnect_close_failure_is_sanitized_and_keeps_reconnect_success() {
    let secret = "raw-secret-9f8e7d6c5b4a";
    let transport = MemoryRemoteSessionTransport::new()
        .with_close_error(ServiceError::new(format!("close failed for {secret}")));
    let manager = default_manager(transport.clone());
    let connected = manager
        .connect_remote_json(&server_target(), Some("req-close-fail".to_owned()), None)
        .await;
    assert!(connected.success);
    let session_id = connected.session_id.unwrap();
    manager
        .bind_remote_workspace_session_context_json(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }))
        .into_result()
        .unwrap();
    let event = manager
        .handle_session_reconnected(
            &session_id,
            Some(updated_connection("reconnect-close-fail-handle")),
        )
        .unwrap()
        .expect("reconnect still succeeds");
    assert_ne!(event.session_id, session_id);
    wait_until(|| {
        manager.connection_logs().iter().any(|entry| {
            entry
                .message
                .contains("Failed to close unused remote connection")
        })
    })
    .await;
    assert!(transport
        .closed_handles()
        .iter()
        .any(|handle| handle == "memory-connection-1"));
    let logs = manager.connection_logs();
    assert!(logs.iter().any(|entry| entry
        .message
        .contains("Failed to close unused remote connection")));
    assert!(logs.iter().all(|entry| !entry.message.contains(secret)));
}

#[tokio::test]
async fn shutdown_close_error_is_sanitized_without_known_secrets() {
    let secret = "raw-secret-9f8e7d6c5b4a";
    let transport = MemoryRemoteSessionTransport::new()
        .with_close_error(ServiceError::new(format!("close failed for {secret}")));
    let manager = default_manager(transport);
    let connected = manager
        .connect_remote_json(
            &server_target(),
            Some("req-shutdown-secret".to_owned()),
            None,
        )
        .await;
    assert!(connected.success);
    let logs = subscribe_log(&manager);
    manager.shutdown().await;
    let entries = logs.lock().unwrap().clone();
    assert!(entries.iter().any(|entry| {
        entry.source == "shutdown"
            && entry
                .message
                .contains("Failed to close remote connection during shutdown")
    }));
    assert!(entries.iter().all(|entry| !entry.message.contains(secret)));
    assert!(manager
        .connection_logs()
        .iter()
        .all(|entry| !entry.message.contains(secret)));
}

struct ReleaseFailingTransport {
    inner: MemoryRemoteSessionTransport,
    release_error: ServiceError,
}

impl RemoteSessionTransport for ReleaseFailingTransport {
    fn connect<'a>(
        &'a self,
        request: &'a RemoteTransportConnectRequest,
        context: witcode_remote::TransportContext,
    ) -> witcode_remote::BoxFuture<'a, Result<TransportConnection, RemoteTransportError>> {
        self.inner.connect(request, context)
    }

    fn close<'a>(
        &'a self,
        connection: &'a TransportConnection,
    ) -> witcode_remote::BoxFuture<'a, witcode_remote::ServiceResult<()>> {
        self.inner.close(connection)
    }

    fn request_settings_attachment<'a>(
        &'a self,
        connection: &'a TransportConnection,
    ) -> witcode_remote::BoxFuture<
        'a,
        witcode_remote::ServiceResult<Option<SourceSettingsAttachmentHandle>>,
    > {
        self.inner.request_settings_attachment(connection)
    }

    fn release_settings_attachment<'a>(
        &'a self,
        _handle: &'a SourceSettingsAttachmentHandle,
    ) -> witcode_remote::BoxFuture<'a, witcode_remote::ServiceResult<()>> {
        let error = self.release_error.clone();
        Box::pin(async move { Err(error) })
    }
}

#[tokio::test]
async fn shutdown_release_error_is_sanitized_without_known_secrets() {
    let secret = "raw-secret-9f8e7d6c5b4a";
    let transport: Arc<dyn RemoteSessionTransport> = Arc::new(ReleaseFailingTransport {
        inner: MemoryRemoteSessionTransport::new().with_settings_attachments(true),
        release_error: ServiceError::new(format!("release failed for {secret}")),
    });
    let clock: Clock = Arc::new(|| 1_700_000_000_000);
    let manager =
        RemoteSessionManager::new(RemoteSessionManagerOptions::new(transport).with_now_ms(clock));
    let connected = manager
        .connect_remote_json(
            &server_target(),
            Some("req-shutdown-release-secret".to_owned()),
            None,
        )
        .await;
    assert!(connected.success);
    manager
        .request_source_settings_attachment(DEFAULT_MEMORY_SOURCE_SERVER_ID)
        .await
        .unwrap();
    let logs = subscribe_log(&manager);
    manager.shutdown().await;
    let entries = logs.lock().unwrap().clone();
    assert!(entries.iter().any(|entry| {
        entry.source == "shutdown"
            && entry
                .message
                .contains("Failed to release source settings attachment during shutdown")
    }));
    assert!(entries.iter().all(|entry| !entry.message.contains(secret)));
    assert!(manager
        .connection_logs()
        .iter()
        .all(|entry| !entry.message.contains(secret)));
}
