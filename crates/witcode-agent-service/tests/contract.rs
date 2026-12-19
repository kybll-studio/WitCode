mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use common::{args, call_raw, recv_json, ServiceHarness, TestDir};
use serde_json::{json, Value as Json};
use witcode_agent_service::{
    contract_self_check, event_status_counts, events_with_status, implemented_event_names,
    implemented_method_names, method_status_counts, methods_with_status, self_check, EventSpec,
    ImplementationStatus, MethodSpec, WitCodeAgentChannel, EVENT_SPECS, IMPLEMENTED_EVENTS,
    IMPLEMENTED_METHODS, METHOD_SPECS, WITCODE_AGENT_EVENTS, WITCODE_AGENT_METHODS,
};
use witcode_rpc::{EventListener, ServerChannel};

#[test]
fn contract_inventory_and_self_check_are_complete() {
    assert_eq!(WITCODE_AGENT_METHODS.len(), 144);
    assert_eq!(WITCODE_AGENT_EVENTS.len(), 27);
    assert_eq!(IMPLEMENTED_METHODS.len(), 144);
    assert_eq!(IMPLEMENTED_EVENTS.len(), 27);
    assert_eq!(METHOD_SPECS.len(), 144);
    assert_eq!(EVENT_SPECS.len(), 27);

    assert_eq!(contract_self_check(), Ok(()));
    assert_eq!(self_check(), Ok(()));

    let contract_methods: BTreeSet<&str> = WITCODE_AGENT_METHODS.into_iter().collect();
    let contract_events: BTreeSet<&str> = WITCODE_AGENT_EVENTS.into_iter().collect();
    assert_eq!(contract_methods.len(), 144);
    assert_eq!(contract_events.len(), 27);
    assert_eq!(
        implemented_method_names()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        contract_methods
    );
    assert_eq!(
        implemented_event_names()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        contract_events
    );
    assert_eq!(
        IMPLEMENTED_METHODS.into_iter().collect::<BTreeSet<_>>(),
        contract_methods
    );
    assert_eq!(
        IMPLEMENTED_EVENTS.into_iter().collect::<BTreeSet<_>>(),
        contract_events
    );

    let (full, approximate, unsupported) = method_status_counts();
    assert_eq!(full + approximate + unsupported, 144);
    assert_eq!((full, approximate, unsupported), (117, 22, 5));

    let (event_full, event_approximate, event_unsupported) = event_status_counts();
    assert_eq!(event_full + event_approximate + event_unsupported, 27);
    assert_eq!(event_unsupported, 0);

    // Every spec carries a non-empty group and matches the contract name;
    // approximate/unsupported specs must document their limitation.
    for spec in &METHOD_SPECS {
        assert!(contract_methods.contains(spec.name), "{}", spec.name);
        assert!(!spec.group.is_empty(), "{}", spec.name);
        if spec.status != ImplementationStatus::Full {
            assert!(!spec.note.is_empty(), "{}", spec.name);
        }
    }
    for spec in &EVENT_SPECS {
        assert!(contract_events.contains(spec.name), "{}", spec.name);
        assert!(!spec.note.is_empty(), "{}", spec.name);
    }
    for spec in methods_with_status(ImplementationStatus::Unsupported) {
        assert!(
            !spec.note.trim().is_empty(),
            "unsupported method {} must explain why",
            spec.name
        );
    }
    for spec in events_with_status(ImplementationStatus::Approximate) {
        assert!(!spec.note.is_empty(), "{}", spec.name);
    }

    // Type-level sanity: specs are plain structs (Serializable) with the expected shape.
    let method: &MethodSpec = &METHOD_SPECS[0];
    assert!(!method.name.is_empty());
    let event: &EventSpec = &EVENT_SPECS[0];
    assert!(!event.name.is_empty());
}

#[tokio::test]
async fn unknown_method_and_unknown_event_have_exact_messages() {
    let dir = TestDir::new("unknown");
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let message = call_raw(&channel, "__witcode_agent_unknown_method__", json!({}))
        .await
        .expect_err("unknown method must fail");
    assert_eq!(
        message,
        "Method not found: __witcode_agent_unknown_method__"
    );

    // Direct ServerChannel::listen error text for unknown events.
    let channel_impl = WitCodeAgentChannel::new(Arc::clone(&harness.service));
    let ctx = Arc::new("test-ctx".to_string());
    let listener: EventListener = Arc::new(|_| {});
    let error = ServerChannel::<String>::listen(
        &channel_impl,
        Arc::clone(&ctx),
        "__witcode_agent_unknown_event__",
        args(vec![json!({})]),
        Arc::clone(&listener),
    )
    .map(|_| ())
    .expect_err("unknown event must fail");
    assert_eq!(
        error.message(),
        "Event not found: __witcode_agent_unknown_event__"
    );

    // Over the RPC client the failed subscription terminates without delivering events.
    let mut subscription = channel
        .listen("__witcode_agent_unknown_event__", args(vec![json!({})]))
        .await
        .expect("listen request itself resolves");
    let received = tokio::time::timeout(Duration::from_secs(1), subscription.recv())
        .await
        .expect("event error must terminate the subscription promptly");
    assert!(received.is_none());
}

#[tokio::test]
async fn every_contract_method_dispatches_to_a_result_or_structured_error() {
    let dir = TestDir::new("probe-methods");
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let mut successes = 0usize;
    let mut structured_errors = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for method in WITCODE_AGENT_METHODS {
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            call_raw(&channel, method, json!({})),
        )
        .await;
        match outcome {
            Err(_) => failures.push(format!("{method}: timed out")),
            Ok(Ok(_)) => successes += 1,
            Ok(Err(message)) => {
                if message.is_empty() || message.starts_with("Method not found") {
                    failures.push(format!("{method}: unexpected error `{message}`"));
                } else {
                    structured_errors += 1;
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "methods failed to dispatch cleanly: {failures:#?}"
    );
    assert_eq!(successes + structured_errors, 144);
    assert!(
        successes >= 5,
        "expected several parameter-free calls to succeed, got {successes}"
    );
    assert!(
        structured_errors >= 50,
        "expected validation errors for empty params, got {structured_errors}"
    );
}

#[tokio::test]
async fn every_contract_event_is_accepted_by_listen() {
    let dir = TestDir::new("probe-events");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_path = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel_impl = WitCodeAgentChannel::new(Arc::clone(&harness.service));
    let ctx = Arc::new("test-ctx".to_string());
    let listener: EventListener = Arc::new(|_| {});

    let params: Json = json!({
        "workspacePath": workspace_path,
        "sessionId": "ses-probe",
        "includeSnapshot": false,
        "afterSeq": 0,
    });
    let mut rejected: Vec<String> = Vec::new();
    for event in WITCODE_AGENT_EVENTS {
        // `onDynamicPluginOperationProgress` takes the operationId string as
        // its positional argument (delegated to plugin-management).
        let listen_args = if event == "onDynamicPluginOperationProgress" {
            args(vec![json!("probe-op")])
        } else {
            args(vec![params.clone()])
        };
        let result = ServerChannel::<String>::listen(
            &channel_impl,
            Arc::clone(&ctx),
            event,
            listen_args,
            Arc::clone(&listener),
        );
        if let Err(error) = result {
            rejected.push(format!("{event}: {}", error.message()));
        }
    }
    assert!(
        rejected.is_empty(),
        "contract events rejected by listen: {rejected:#?}"
    );
}

#[tokio::test]
async fn rpc_client_can_listen_to_snapshot_replayed_event_and_dispose() {
    let dir = TestDir::new("listen-rpc");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_path = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    // prepareStorage publishes a storage startup state for the workspace.
    let _ = common::call_json(
        &channel,
        "prepareStorage",
        json!({"workspacePath": workspace_path}),
    )
    .await;
    let snapshot = common::call_json(
        &channel,
        "getStorageStartupState",
        json!({"workspacePath": workspace_path}),
    )
    .await;
    assert_eq!(snapshot["state"]["phase"], json!("ready"));

    // A new subscriber immediately receives the replayed latest state.
    let mut subscription = channel
        .listen(
            "onDynamicStorageStartupState",
            args(vec![json!({"workspacePath": workspace_path})]),
        )
        .await
        .expect("listen storage state");
    let replayed = recv_json(&mut subscription, Duration::from_secs(3))
        .await
        .expect("replayed storage startup state");
    assert_eq!(replayed["state"]["phase"], json!("ready"));
    assert_eq!(replayed["generation"], snapshot["generation"]);
    assert!(
        replayed.get("workspaceKey").is_none(),
        "replayed snapshot mirrors upstream {{generation, state}}: {replayed}"
    );
    subscription.dispose();
}
