//! Permission-flow integration tests for the WitCode 4.2.0 extension tools:
//! write/execute tools must pass through the same executor permission pipeline
//! as Write/Bash (plan, alwaysAsk, broker, args_hash, hooks, fail-closed), and
//! read-only/preapproved tools must follow their declared policy.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use witcode_tools::permission::broker::PermissionBroker;
use witcode_tools::*;

struct RecordingBroker {
    requests: Mutex<Vec<PermissionBrokerRequest>>,
    allow: bool,
}

impl RecordingBroker {
    fn allow() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            allow: true,
        })
    }

    fn deny() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            allow: false,
        })
    }

    fn requests(&self) -> Vec<PermissionBrokerRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn request_count(&self) -> usize {
        self.requests().len()
    }
}

#[async_trait]
impl PermissionBroker for RecordingBroker {
    async fn request_permission(
        &self,
        request: PermissionBrokerRequest,
        _options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, CoreError> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request.clone());
        if self.allow {
            let mut response = PermissionBrokerResult::allow();
            response.args_hash = Some(request.args_hash);
            Ok(response)
        } else {
            Ok(PermissionBrokerResult::deny("denied by test broker"))
        }
    }
}

struct FixedPreToolHook {
    behavior: HookPermissionBehavior,
}

#[async_trait]
impl HookRunner for FixedPreToolHook {
    async fn run(&self, invocation: HookInvocation) -> Result<HookRunResult, CoreError> {
        if invocation.event == HookEventName::PreToolUse {
            Ok(HookRunResult {
                permission_behavior: Some(self.behavior),
                hook_permission_decision_reason: Some("test PreToolUse decision".to_string()),
                ..Default::default()
            })
        } else {
            Ok(HookRunResult::default())
        }
    }
}

fn build_executor(
    context: ToolContext,
    broker: Arc<dyn PermissionBroker>,
    hooks: Option<Arc<dyn HookRunner>>,
) -> ToolExecutor {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let mut options = ToolExecutorOptions::new(context)
        .with_permission_broker(broker)
        .with_permission_service(Arc::new(Mutex::new(
            PermissionService::with_default_config(),
        )));
    if let Some(hooks) = hooks {
        options = options.with_hook_runner(hooks);
    }
    options.permission_timeout_ms = Some(5_000);
    ToolExecutor::new(registry, options)
}

fn context_for(dir: &Path, mode: CollaborationMode) -> ToolContext {
    ToolContext::new(dir, dir, "session-extension-flow").with_mode(mode)
}

async fn run(executor: &ToolExecutor, name: &str, input: Value) -> ToolExecutionResult {
    executor
        .execute(ToolCall::new(format!("call-{name}"), name, input))
        .await
}

fn assert_permission_denied(result: &ToolExecutionResult, context: &str) {
    assert!(!result.success, "{context}: {result:?}");
    assert_eq!(
        result.error_type(),
        Some("permission_denied"),
        "{context}: {result:?}"
    );
}

// -----------------------------------------------
// ApplyPatch (ordinary ask, edit capability)
// -----------------------------------------------

#[tokio::test]
async fn apply_patch_runs_through_broker_plan_and_protected_paths() {
    let patch = "*** Begin Patch\n*** Add File: created.txt\n+hello\n*** End Patch";

    // Build + allow: broker is prompted and the patch executes.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        None,
    );
    let input = json!({"patch_text": patch});
    let result = run(&executor, "ApplyPatch", input.clone()).await;
    assert!(result.success, "Build allow should apply patch: {result:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("created.txt")).unwrap(),
        "hello\n"
    );
    assert_eq!(broker.request_count(), 1);
    let requests = broker.requests();
    assert_eq!(requests[0].tool_name, "ApplyPatch");
    assert_eq!(requests[0].rule_id, "mode.build.sideEffect");
    assert_eq!(requests[0].args_hash, canonical_args_hash(&input));
    assert!(!result.model_content.unwrap_or_default().is_empty());

    // Build + deny: fail closed, nothing written.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        None,
    );
    let result = run(&executor, "ApplyPatch", input.clone()).await;
    assert_permission_denied(&result, "ApplyPatch Build deny");
    assert_eq!(broker.request_count(), 1);
    assert!(!dir.path().join("created.txt").exists());

    // Plan mode: denied before broker, nothing written.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Plan),
        broker.clone(),
        None,
    );
    let result = run(&executor, "ApplyPatch", input.clone()).await;
    assert_permission_denied(&result, "ApplyPatch Plan");
    assert_eq!(broker.request_count(), 0);
    assert!(!dir.path().join("created.txt").exists());

    // Protected path: handler-level denial still blocks in Yolo without broker.
    let dir = tempfile::tempdir().unwrap();
    let protected = dir.path().join("protected");
    std::fs::create_dir_all(&protected).unwrap();
    let context = context_for(dir.path(), CollaborationMode::Yolo)
        .with_protected_write_paths(vec![protected.clone()]);
    let broker = RecordingBroker::allow();
    let executor = build_executor(context, broker.clone(), None);
    let result = run(
        &executor,
        "ApplyPatch",
        json!({"patch_text": "*** Begin Patch\n*** Add File: protected/new.txt\n+no\n*** End Patch"}),
    )
    .await;
    assert_permission_denied(&result, "ApplyPatch protected path");
    assert_eq!(result.error_code(), Some("rule.protectedPath"));
    assert_eq!(broker.request_count(), 0);
    assert!(!protected.join("new.txt").exists());

    // Edit mode: edit capability is allowed without prompting.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Edit),
        broker.clone(),
        None,
    );
    let result = run(&executor, "ApplyPatch", input).await;
    assert!(
        result.success,
        "Edit mode should allow edit tool: {result:?}"
    );
    assert_eq!(broker.request_count(), 0);
    assert!(dir.path().join("created.txt").exists());
}

// -----------------------------------------------
// SaveWorkflow (alwaysAsk, persistent)
// -----------------------------------------------

fn save_workflow_input(name: &str) -> Value {
    json!({
        "name": name,
        "description": "Save workflow permission test",
        "scope": "project",
        "script": "log('saved');"
    })
}

#[tokio::test]
async fn save_workflow_always_ask_is_not_bypassed_in_yolo_and_plan_denies() {
    // Build allow: alwaysAsk reaches broker and writes the workflow file.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        None,
    );
    let input = save_workflow_input("saved-one");
    let result = run(&executor, "SaveWorkflow", input.clone()).await;
    assert!(result.success, "Build allow should save: {result:?}");
    let saved_path = dir.path().join(".witcode/workflows/saved-one.dwf.ts");
    assert!(saved_path.exists());
    assert_eq!(broker.request_count(), 1);
    let requests = broker.requests();
    assert_eq!(requests[0].tool_name, "SaveWorkflow");
    assert_eq!(requests[0].rule_id, "tool.alwaysAsk");
    assert_eq!(requests[0].args_hash, canonical_args_hash(&input));

    // Build deny: no file written.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        None,
    );
    let result = run(&executor, "SaveWorkflow", save_workflow_input("denied")).await;
    assert_permission_denied(&result, "SaveWorkflow Build deny");
    assert_eq!(broker.request_count(), 1);
    assert!(!dir.path().join(".witcode/workflows/denied.dwf.ts").exists());

    // Yolo + deny: alwaysAsk still asks and fails closed.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Yolo),
        broker.clone(),
        None,
    );
    let result = run(
        &executor,
        "SaveWorkflow",
        save_workflow_input("yolo-denied"),
    )
    .await;
    assert_permission_denied(&result, "SaveWorkflow Yolo deny");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.alwaysAsk");
    assert!(!dir
        .path()
        .join(".witcode/workflows/yolo-denied.dwf.ts")
        .exists());

    // Yolo + PreToolUse hook allow + broker deny: hook allow cannot lift alwaysAsk.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Yolo),
        broker.clone(),
        Some(Arc::new(FixedPreToolHook {
            behavior: HookPermissionBehavior::Allow,
        })),
    );
    let result = run(
        &executor,
        "SaveWorkflow",
        save_workflow_input("hook-cannot-lift"),
    )
    .await;
    assert_permission_denied(&result, "SaveWorkflow alwaysAsk + hook allow");
    assert_eq!(
        broker.request_count(),
        1,
        "alwaysAsk must still reach the broker"
    );
    assert!(!dir
        .path()
        .join(".witcode/workflows/hook-cannot-lift.dwf.ts")
        .exists());

    // Plan mode still requires the alwaysAsk approval gate; deny blocks the write.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Plan),
        broker.clone(),
        None,
    );
    let result = run(&executor, "SaveWorkflow", save_workflow_input("plan")).await;
    assert_permission_denied(&result, "SaveWorkflow Plan deny");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.alwaysAsk");
    assert!(!dir.path().join(".witcode/workflows/plan.dwf.ts").exists());

    // PreToolUse hook deny tightens an otherwise approvable call.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        Some(Arc::new(FixedPreToolHook {
            behavior: HookPermissionBehavior::Deny,
        })),
    );
    let result = run(
        &executor,
        "SaveWorkflow",
        save_workflow_input("hook-denied"),
    )
    .await;
    assert_permission_denied(&result, "SaveWorkflow hook deny");
    assert_eq!(broker.request_count(), 0);
    assert!(!dir
        .path()
        .join(".witcode/workflows/hook-denied.dwf.ts")
        .exists());
}

// -----------------------------------------------
// CreateWorkflow (alwaysAsk + runtime port)
// -----------------------------------------------

struct FakeRuntimePort {
    creates: AtomicUsize,
}

impl FakeRuntimePort {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            creates: AtomicUsize::new(0),
        })
    }

    fn count(&self) -> usize {
        self.creates.load(Ordering::SeqCst)
    }
}

fn unused_port(name: &str) -> CoreError {
    CoreError::new(
        CoreErrorType::ConfigurationError,
        format!("{name} is not used in this permission test"),
    )
}

#[async_trait]
impl WorkflowRuntimePort for FakeRuntimePort {
    async fn create_workflow(
        &self,
        _input: &Value,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "ok": true,
            "diagnostics": [],
            "response": "The workflow run started in the background with ID: wf_test.",
            "status": "backgrounded",
            "backgroundTaskId": "wf_test"
        }))
    }

    async fn amend_workflow(
        &self,
        _input: &Value,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        Err(unused_port("amend_workflow"))
    }

    async fn fill_workflow_hole(
        &self,
        _input: &Value,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        Err(unused_port("fill_workflow_hole"))
    }

    async fn eval_snippet(
        &self,
        _input: &Value,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        Err(unused_port("eval_snippet"))
    }

    async fn resume_workflow(
        &self,
        _run_id: &str,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        Err(unused_port("resume_workflow"))
    }

    async fn list_runs(
        &self,
        _limit: u32,
        _statuses: Option<&[String]>,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        Err(unused_port("list_runs"))
    }

    async fn get_run(
        &self,
        _run_id: &str,
        _context: &ToolContext,
    ) -> Result<Option<Value>, CoreError> {
        Err(unused_port("get_run"))
    }

    async fn start_workflow(
        &self,
        _input: &Value,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        Err(unused_port("start_workflow"))
    }

    async fn resolve_question(
        &self,
        _question_id: &str,
        _answer: &str,
        _context: &ToolContext,
    ) -> Result<ResolveQuestionOutcome, CoreError> {
        Err(unused_port("resolve_question"))
    }
}

fn runtime_context(dir: &Path, mode: CollaborationMode, port: Arc<FakeRuntimePort>) -> ToolContext {
    context_for(dir, mode).with_ports(ToolPorts {
        workflow_runtime: Some(port),
        ..ToolPorts::default()
    })
}

#[tokio::test]
async fn create_workflow_always_ask_gates_runtime_start() {
    let input = json!({"script": "body();", "name": "permission-test"});

    // Build allow: broker approves, runtime port is called.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeRuntimePort::new();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        runtime_context(dir.path(), CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "CreateWorkflow", input.clone()).await;
    assert!(
        result.success,
        "Build allow should start workflow: {result:?}"
    );
    assert_eq!(port.count(), 1);
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.alwaysAsk");
    assert_eq!(broker.requests()[0].args_hash, canonical_args_hash(&input));
    assert!(result.model_content.unwrap_or_default().contains("wf_test"));

    // Build deny: runtime port is never called.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeRuntimePort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        runtime_context(dir.path(), CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "CreateWorkflow", input.clone()).await;
    assert_permission_denied(&result, "CreateWorkflow Build deny");
    assert_eq!(port.count(), 0);
    assert_eq!(broker.request_count(), 1);

    // Yolo + deny: alwaysAsk is structural even in Yolo.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeRuntimePort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        runtime_context(dir.path(), CollaborationMode::Yolo, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "CreateWorkflow", input.clone()).await;
    assert_permission_denied(&result, "CreateWorkflow Yolo deny");
    assert_eq!(port.count(), 0);
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.alwaysAsk");

    // Plan mode still requires the alwaysAsk approval gate; broker deny blocks
    // the run and the runtime port is never called.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeRuntimePort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        runtime_context(dir.path(), CollaborationMode::Plan, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "CreateWorkflow", input).await;
    assert_permission_denied(&result, "CreateWorkflow Plan deny");
    assert_eq!(port.count(), 0);
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.alwaysAsk");
}

// -----------------------------------------------
// js (Node REPL execution)
// -----------------------------------------------

struct FakeNodeReplPort {
    calls: AtomicUsize,
}

impl FakeNodeReplPort {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl NodeReplPort for FakeNodeReplPort {
    async fn execute(
        &self,
        request: NodeReplRequest,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "result": format!("ran:{}", request.timeout_ms),
            "logs": "hello from node"
        }))
    }
}

fn js_context(dir: &Path, mode: CollaborationMode, port: Arc<FakeNodeReplPort>) -> ToolContext {
    context_for(dir, mode).with_ports(ToolPorts {
        node_repl: Some(port),
        ..ToolPorts::default()
    })
}

#[tokio::test]
async fn js_execution_requires_approval_plan_and_hook_checks() {
    let input = json!({"code": "1 + 1", "title": "calc"});

    // Build allow: broker approves and the Node REPL port runs.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeNodeReplPort::new();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        js_context(dir.path(), CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "js", input.clone()).await;
    assert!(result.success, "Build allow should run js: {result:?}");
    assert_eq!(port.count(), 1);
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].tool_name, "js");
    assert_eq!(broker.requests()[0].rule_id, "mode.build.highRisk");
    assert_eq!(broker.requests()[0].args_hash, canonical_args_hash(&input));
    let model = result.model_content.unwrap_or_default();
    assert!(model.contains("hello from node"), "model: {model}");
    assert!(model.contains("=> ran:30000"), "model: {model}");

    // Build deny: port is not called.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeNodeReplPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        js_context(dir.path(), CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "js", input.clone()).await;
    assert_permission_denied(&result, "js Build deny");
    assert_eq!(port.count(), 0);
    assert_eq!(broker.request_count(), 1);

    // Plan mode: denied before broker.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeNodeReplPort::new();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        js_context(dir.path(), CollaborationMode::Plan, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "js", input.clone()).await;
    assert_permission_denied(&result, "js Plan");
    assert_eq!(port.count(), 0);
    assert_eq!(broker.request_count(), 0);

    // PreToolUse hook deny blocks without reaching broker or port.
    let dir = tempfile::tempdir().unwrap();
    let port = FakeNodeReplPort::new();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        js_context(dir.path(), CollaborationMode::Build, port.clone()),
        broker.clone(),
        Some(Arc::new(FixedPreToolHook {
            behavior: HookPermissionBehavior::Deny,
        })),
    );
    let result = run(&executor, "js", input).await;
    assert_permission_denied(&result, "js hook deny");
    assert_eq!(port.count(), 0);
    assert_eq!(broker.request_count(), 0);
}

// -----------------------------------------------
// Read-only, preapproved and plan-enabled extension tools
// -----------------------------------------------

#[tokio::test]
async fn readonly_preapproved_and_plan_enabled_tools_follow_declared_policy() {
    // Read-only tools in Build mode never prompt the broker.
    let dir = tempfile::tempdir().unwrap();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        None,
    );
    for (name, input) in [
        ("ListModels", json!({})),
        ("GoalRead", json!({})),
        ("Skill", json!({"skill": "definitely-missing-skill"})),
        ("TaskOutput", json!({"task_id": "missing"})),
        ("WebSearch", json!({"query": "rust"})),
    ] {
        let result = run(&executor, name, input).await;
        assert!(
            !result.success,
            "{name} should fail on missing host port/state, not fake success: {result:?}"
        );
        assert_ne!(
            result.error_type(),
            Some("permission_denied"),
            "{name} is read-only and must not be permission-blocked: {result:?}"
        );
    }
    assert_eq!(broker.request_count(), 0, "read-only tools must not prompt");

    // WebFetch is read-only but needs approval in Build mode: broker deny blocks it.
    let result = run(
        &executor,
        "WebFetch",
        json!({"url": "https://example.com/page", "prompt": "summarize"}),
    )
    .await;
    assert_permission_denied(&result, "WebFetch Build deny");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].tool_name, "WebFetch");

    // Preapproved ReplyToChannel and CronPauseSelf skip the broker route.
    let reply_executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        None,
    );
    let reply = run(
        &reply_executor,
        "ReplyToChannel",
        json!({"parts": [{"type": "text", "text": "hi"}]}),
    )
    .await;
    assert_ne!(
        reply.error_type(),
        Some("permission_denied"),
        "ReplyToChannel preapproved route: {reply:?}"
    );
    assert_eq!(reply.error_type(), Some("configuration_error"));

    let pause_executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build).with_automation_id("auto-1"),
        broker.clone(),
        None,
    );
    let pause = run(&pause_executor, "CronPauseSelf", json!({})).await;
    assert_ne!(
        pause.error_type(),
        Some("permission_denied"),
        "CronPauseSelf preapproved route: {pause:?}"
    );
    assert_eq!(pause.error_type(), Some("configuration_error"));
    assert_eq!(
        broker.request_count(),
        1,
        "only WebFetch should have reached the broker"
    );

    // TaskStop (low-risk session state) is allowed in Build without prompting,
    // but denied in Plan mode (not read-only, not plan-enabled).
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_for(dir.path(), CollaborationMode::Build),
        broker.clone(),
        None,
    );
    let result = run(&executor, "TaskStop", json!({"task_id": "missing"})).await;
    assert_eq!(result.error_type(), Some("configuration_error"));
    assert_eq!(broker.request_count(), 0);

    let broker = RecordingBroker::allow();
    let plan_executor = build_executor(
        context_for(dir.path(), CollaborationMode::Plan),
        broker.clone(),
        None,
    );
    let result = run(&plan_executor, "TaskStop", json!({"task_id": "missing"})).await;
    assert_permission_denied(&result, "TaskStop Plan");
    assert_eq!(broker.request_count(), 0);

    // RespondToCoordinator is explicitly plan-enabled session control.
    let broker = RecordingBroker::deny();
    let plan_executor = build_executor(
        context_for(dir.path(), CollaborationMode::Plan),
        broker.clone(),
        None,
    );
    let result = run(
        &plan_executor,
        "RespondToCoordinator",
        json!({"summary": "progress", "message": "working"}),
    )
    .await;
    assert_eq!(
        result.error_type(),
        Some("configuration_error"),
        "respond should reach handler via explicit plan capability: {result:?}"
    );
    assert_eq!(broker.request_count(), 0);

    // WebSearch read-only is allowed in Plan mode without prompting.
    let broker = RecordingBroker::deny();
    let plan_executor = build_executor(
        context_for(dir.path(), CollaborationMode::Plan),
        broker.clone(),
        None,
    );
    let result = run(&plan_executor, "WebSearch", json!({"query": "rust"})).await;
    assert_eq!(result.error_type(), Some("configuration_error"));
    assert_eq!(broker.request_count(), 0);
}
