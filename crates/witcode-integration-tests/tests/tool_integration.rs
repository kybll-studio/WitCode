//! Tool adapter integration tests: real `witcode-tools` registry/executor
//! executes Read/Write/Edit/Bash in a tempdir; approval allow/deny paths go
//! through the real `PermissionService` and `ManualPermissionBroker`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use witcode_agent::cancel::CancelToken;
use witcode_agent::permission::{
    ApprovalGate, PermissionBehavior, PermissionCapability, PermissionDecision, PermissionRequest,
};
use witcode_agent::tool::{ToolCallContext, ToolExecutionOutput, ToolExecutor, ToolInvocation};
use witcode_agent::types::CollaborationMode as AgentCollaborationMode;
use witcode_integration_tests::test_support::{message_text, BrokerDecision, ManualBrokerHarness};
use witcode_integration_tests::tools_backend::ToolsBackend;
use witcode_tools::{
    canonical_args_hash, CollaborationMode as ToolsCollaborationMode, ManualPermissionBroker,
    PermissionBrokerResult,
};

fn call_context(session_id: &str, cancel: CancelToken) -> ToolCallContext {
    ToolCallContext {
        session_id: session_id.to_string(),
        turn_id: "turn-tools".to_string(),
        trace_id: "trace-tools".to_string(),
        cancel,
    }
}

fn invocation(id: &str, name: &str, input: Value) -> ToolInvocation {
    ToolInvocation {
        tool_call_id: id.to_string(),
        name: name.to_string(),
        input,
    }
}

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().to_string()
}

fn contract(backend: &ToolsBackend, name: &str) -> witcode_agent::types::ModelToolContract {
    backend
        .tool_contracts()
        .into_iter()
        .find(|contract| contract.name == name)
        .unwrap_or_else(|| panic!("missing tool contract {name}"))
}

fn gate_request(
    backend: &ToolsBackend,
    tool: &str,
    input: Value,
    mode: AgentCollaborationMode,
    working_dir: &std::path::Path,
) -> PermissionRequest {
    let contract = contract(backend, tool);
    let capability = PermissionCapability::from_tool_contract(&contract);
    let mut request = PermissionRequest::new(
        "ses-gate",
        "trace-gate",
        "call-gate",
        tool,
        input,
        mode,
        capability,
    );
    request.turn_id = Some("turn-gate".to_string());
    request.working_directory = Some(path_text(working_dir));
    request
}

#[tokio::test]
async fn tool_adapter_exposes_contracts_and_executes_file_and_bash_tools() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();
    let harness = ManualBrokerHarness::allow_all();
    let backend = Arc::new(ToolsBackend::with_broker(harness.broker_trait()));
    let adapter = backend.tool_adapter(
        workspace.clone(),
        workspace.clone(),
        "ses-tools",
        ToolsCollaborationMode::Build,
    );

    // 1. Registry contracts are projected into the agent's tool contract shape.
    let contracts = adapter.tools();
    let names: Vec<&str> = contracts
        .iter()
        .map(|contract| contract.name.as_str())
        .collect();
    for expected in ["Read", "Write", "Edit", "Bash"] {
        assert!(
            names.contains(&expected),
            "missing builtin contract {expected}"
        );
    }
    let write_contract = contracts
        .iter()
        .find(|contract| contract.name == "Write")
        .expect("Write contract");
    assert_eq!(write_contract.read_only, Some(false));
    assert_eq!(write_contract.needs_approval, Some(true));
    assert_eq!(
        write_contract.side_effect_scope,
        Some(witcode_agent::types::ToolSideEffectScope::Workspace)
    );
    let permission = write_contract
        .permission
        .as_ref()
        .expect("Write permission metadata projected");
    assert_eq!(permission.permission, "edit");
    assert_eq!(
        permission.risk_level,
        witcode_agent::types::RiskLevel::Medium
    );

    // 2. Write: Build mode asks the broker, the driver allows via
    //    ManualPermissionBroker, and the real file is written.
    let file_path = workspace.join("a.txt");
    let write_input = json!({
        "file_path": path_text(&file_path),
        "content": "hello\n"
    });
    let write_output: ToolExecutionOutput = adapter
        .execute(
            invocation("call-write", "Write", write_input.clone()),
            call_context("ses-tools", CancelToken::new()),
        )
        .await
        .expect("write invocation result");
    assert!(write_output.success, "write failed: {write_output:?}");
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("file written"),
        "hello\n"
    );
    let write_text = message_text(&write_output.content);
    assert!(
        write_text.contains("File created successfully"),
        "unexpected Write output: {write_text}"
    );
    let broker_requests = harness.requests();
    assert_eq!(
        broker_requests.len(),
        1,
        "Write in Build mode must ask broker"
    );
    assert_eq!(broker_requests[0].tool_name, "Write");
    assert_eq!(
        broker_requests[0].args_hash,
        canonical_args_hash(&write_input)
    );
    assert!(
        !broker_requests[0].request_id.is_empty(),
        "broker request must carry a request id"
    );
    assert_eq!(
        broker_requests[0].args_hash,
        canonical_args_hash(&broker_requests[0].input)
    );
    assert_eq!(broker_requests[0].session_id, "ses-tools");
    assert_eq!(broker_requests[0].turn_id.as_deref(), Some("turn-tools"));
    assert_eq!(broker_requests[0].trace_id, "trace-tools");
    assert_eq!(broker_requests[0].tool_call_id, "call-write");
    assert_eq!(
        broker_requests[0].approval_scope,
        Some(witcode_tools::ApprovalScope::Project)
    );
    assert!(!broker_requests[0].suggested_permission_updates.is_empty());

    // 3. Read: read-only in Build mode, allowed without a broker ask. The read
    //    state is shared with later Edit calls.
    let read_output = adapter
        .execute(
            invocation(
                "call-read",
                "Read",
                json!({"file_path": path_text(&file_path)}),
            ),
            call_context("ses-tools", CancelToken::new()),
        )
        .await
        .expect("read invocation result");
    assert!(read_output.success, "read failed: {read_output:?}");
    let read_text = message_text(&read_output.content);
    assert!(
        read_text.contains("hello"),
        "unexpected Read output: {read_text}"
    );
    assert_eq!(harness.requests().len(), 1, "Read must not ask the broker");

    // 4. Edit: requires a prior Read (shared `read_file_state`) and broker approval.
    let edit_output = adapter
        .execute(
            invocation(
                "call-edit",
                "Edit",
                json!({
                    "file_path": path_text(&file_path),
                    "old_string": "hello",
                    "new_string": "world"
                }),
            ),
            call_context("ses-tools", CancelToken::new()),
        )
        .await
        .expect("edit invocation result");
    assert!(edit_output.success, "edit failed: {edit_output:?}");
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("edited file"),
        "world\n"
    );
    assert_eq!(
        harness.requests().len(),
        2,
        "Edit in Build mode asks broker"
    );

    // 5. Bash: a read-only `echo` command runs without approval and returns output.
    let bash_output = adapter
        .execute(
            invocation("call-bash", "Bash", json!({"command": "echo hello-bash"})),
            call_context("ses-tools", CancelToken::new()),
        )
        .await
        .expect("bash invocation result");
    assert!(bash_output.success, "bash failed: {bash_output:?}");
    let bash_text = message_text(&bash_output.content);
    assert!(
        bash_text.contains("hello-bash"),
        "unexpected Bash output: {bash_text}"
    );
    assert_eq!(harness.requests().len(), 2, "read-only Bash must not ask");
}

#[tokio::test]
async fn plan_mode_denies_write_and_broker_deny_blocks_execution() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();

    // Plan mode: Write is denied statically without contacting the broker.
    let plan_harness = ManualBrokerHarness::allow_all();
    let plan_backend = Arc::new(ToolsBackend::with_broker(plan_harness.broker_trait()));
    let plan_adapter = plan_backend.tool_adapter(
        workspace.clone(),
        workspace.clone(),
        "ses-plan",
        ToolsCollaborationMode::Plan,
    );
    let denied_plan_path = workspace.join("plan-denied.txt");
    let plan_output = plan_adapter
        .execute(
            invocation(
                "call-plan-write",
                "Write",
                json!({
                    "file_path": path_text(&denied_plan_path),
                    "content": "nope\n"
                }),
            ),
            call_context("ses-plan", CancelToken::new()),
        )
        .await
        .expect("plan write result");
    assert!(!plan_output.success);
    let plan_error = plan_output.error.expect("permission error payload");
    assert_eq!(plan_error.error_type, "permission_denied");
    assert!(!denied_plan_path.exists(), "Plan mode must not write files");
    assert!(
        plan_harness.requests().is_empty(),
        "static Plan-mode denial must not reach the broker"
    );

    // Build mode + broker deny: tool is not executed, failure is normalized.
    let deny_harness = ManualBrokerHarness::scripted(
        vec![BrokerDecision::Deny("user said no".to_string())],
        BrokerDecision::Allow,
    );
    let deny_backend = Arc::new(ToolsBackend::with_broker(deny_harness.broker_trait()));
    let deny_adapter = deny_backend.tool_adapter(
        workspace.clone(),
        workspace.clone(),
        "ses-deny",
        ToolsCollaborationMode::Build,
    );
    let denied_path = workspace.join("broker-denied.txt");
    let deny_output = deny_adapter
        .execute(
            invocation(
                "call-deny-write",
                "Write",
                json!({
                    "file_path": path_text(&denied_path),
                    "content": "should not exist\n"
                }),
            ),
            call_context("ses-deny", CancelToken::new()),
        )
        .await
        .expect("deny write result");
    assert!(!deny_output.success);
    let deny_error = deny_output.error.expect("denied error payload");
    assert_eq!(deny_error.error_type, "permission_denied");
    assert!(
        deny_error.message.contains("user said no"),
        "deny reason should propagate: {}",
        deny_error.message
    );
    assert!(
        !denied_path.exists(),
        "broker denial must not execute Write"
    );
    assert_eq!(deny_harness.requests().len(), 1);
}

#[tokio::test]
async fn broker_response_with_mismatched_args_hash_is_rejected_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();
    let broker = Arc::new(ManualPermissionBroker::new(Default::default()));
    let backend = Arc::new(ToolsBackend::with_broker(broker.clone()));
    let adapter = backend.tool_adapter(
        workspace.clone(),
        workspace.clone(),
        "ses-hash",
        ToolsCollaborationMode::Build,
    );
    let target = workspace.join("hash-mismatch.txt");
    let execute = tokio::spawn(async move {
        adapter
            .execute(
                invocation(
                    "call-hash",
                    "Write",
                    json!({
                        "file_path": path_text(&target),
                        "content": "must not be written\n"
                    }),
                ),
                call_context("ses-hash", CancelToken::new()),
            )
            .await
    });

    // Wait for the real broker to register the pending approval request.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let pending = loop {
        let requests = broker.list_pending_requests().await;
        if let Some(request) = requests.into_iter().next() {
            break request;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pending permission request"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let mut tampered = PermissionBrokerResult::allow();
    tampered.args_hash = Some("tampered-args-hash".to_string());
    assert!(
        broker
            .resolve_permission(&pending.request_id, tampered)
            .await
    );

    let output = execute
        .await
        .expect("execute task join")
        .expect("execute result");
    assert!(!output.success, "mismatched args_hash must deny");
    assert_eq!(
        output.error.expect("permission error").error_type,
        "permission_denied"
    );
    assert!(!workspace.join("hash-mismatch.txt").exists());
}

#[tokio::test]
async fn approval_gate_uses_tools_permission_service_and_broker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();

    // Allow path: Build-mode Write -> Ask -> broker allow -> agent Allow.
    let allow_harness = ManualBrokerHarness::allow_all();
    let allow_backend = Arc::new(ToolsBackend::with_broker(allow_harness.broker_trait()));
    let allow_gate = allow_backend.approval_gate(
        workspace.clone(),
        workspace.clone(),
        ToolsCollaborationMode::Build,
    );
    let write_input = json!({
        "file_path": path_text(&workspace.join("gate.txt")),
        "content": "x"
    });
    let request = gate_request(
        &allow_backend,
        "Write",
        write_input.clone(),
        AgentCollaborationMode::Build,
        &workspace,
    );
    let request_id = request.request_id.clone();
    let check = allow_gate.check_permission(&request);
    assert_eq!(check.decision, PermissionBehavior::Ask);
    assert_eq!(check.risk_level, witcode_agent::types::RiskLevel::Medium);
    let result = allow_gate
        .request_permission(request)
        .await
        .expect("approval gate allow");
    assert_eq!(result.decision, PermissionDecision::Allow);
    let requests = allow_harness.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "Write");
    assert_eq!(requests[0].request_id, request_id);
    assert_eq!(requests[0].args_hash, canonical_args_hash(&write_input));
    assert_eq!(
        requests[0].approval_scope,
        Some(witcode_tools::ApprovalScope::Project)
    );

    // Deny path: broker deny -> agent Deny with the broker reason.
    let deny_harness = ManualBrokerHarness::scripted(
        vec![BrokerDecision::Deny("denied by gate test".to_string())],
        BrokerDecision::Allow,
    );
    let deny_backend = Arc::new(ToolsBackend::with_broker(deny_harness.broker_trait()));
    let deny_gate = deny_backend.approval_gate(
        workspace.clone(),
        workspace.clone(),
        ToolsCollaborationMode::Build,
    );
    let deny_request = gate_request(
        &deny_backend,
        "Write",
        write_input,
        AgentCollaborationMode::Build,
        &workspace,
    );
    let denied = deny_gate
        .request_permission(deny_request)
        .await
        .expect("approval gate deny result");
    assert_eq!(denied.decision, PermissionDecision::Deny);
    assert_eq!(denied.reason.as_deref(), Some("denied by gate test"));
    assert_eq!(deny_harness.requests().len(), 1);

    // Dynamic Bash capability from the real registry entry: read-only command
    // is allowed without broker; redirection asks.
    let bash_gate = allow_backend.approval_gate(
        workspace.clone(),
        workspace.clone(),
        ToolsCollaborationMode::Build,
    );
    let readonly_request = gate_request(
        &allow_backend,
        "Bash",
        json!({"command": "echo hi"}),
        AgentCollaborationMode::Build,
        &workspace,
    );
    let readonly_check = bash_gate.check_permission(&readonly_request);
    assert_eq!(
        readonly_check.decision,
        PermissionBehavior::Allow,
        "read-only Bash must be allowed via dynamic capability"
    );
    let write_request = gate_request(
        &allow_backend,
        "Bash",
        json!({"command": "echo hi > out.txt"}),
        AgentCollaborationMode::Build,
        &workspace,
    );
    let write_check = bash_gate.check_permission(&write_request);
    assert_eq!(
        write_check.decision,
        PermissionBehavior::Ask,
        "mutating Bash must ask for approval"
    );
}
