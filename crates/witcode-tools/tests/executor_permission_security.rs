//! Executor-level security tests: fail-closed permission flow, hook direction,
//! broker binding (`args_hash`), user-once approvals, protected paths and
//! symlink/junction escapes, persistence, validation, timeout and cancellation.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use witcode_tools::permission::broker::PermissionBroker;
use witcode_tools::permission::PermissionRequestHookDecision;
use witcode_tools::*;

// -----------------------------------------------
// Test doubles
// -----------------------------------------------

struct MockBroker {
    requests: Mutex<Vec<PermissionBrokerRequest>>,
    respond: Box<dyn Fn(&PermissionBrokerRequest) -> PermissionBrokerResult + Send + Sync>,
}

impl MockBroker {
    fn new(
        respond: impl Fn(&PermissionBrokerRequest) -> PermissionBrokerResult + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            respond: Box::new(respond),
        })
    }

    fn allow_all() -> Arc<Self> {
        Self::new(|_| PermissionBrokerResult::allow())
    }

    fn deny_all(reason: &'static str) -> Arc<Self> {
        Self::new(move |_| PermissionBrokerResult::deny(reason))
    }

    fn requests(&self) -> Vec<PermissionBrokerRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

#[async_trait]
impl PermissionBroker for MockBroker {
    async fn request_permission(
        &self,
        request: PermissionBrokerRequest,
        _options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, CoreError> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        Ok((self.respond)(&request))
    }
}

type HookCallback = Arc<dyn Fn(&HookInvocation) -> HookRunResult + Send + Sync>;

struct ScriptedHookRunner {
    pre: Option<HookCallback>,
    permission: Option<HookCallback>,
    events: Mutex<Vec<HookEventName>>,
}

impl ScriptedHookRunner {
    fn new() -> Self {
        Self {
            pre: None,
            permission: None,
            events: Mutex::new(Vec::new()),
        }
    }

    fn with_pre(
        mut self,
        callback: impl Fn(&HookInvocation) -> HookRunResult + Send + Sync + 'static,
    ) -> Self {
        self.pre = Some(Arc::new(callback));
        self
    }

    fn with_permission(
        mut self,
        callback: impl Fn(&HookInvocation) -> HookRunResult + Send + Sync + 'static,
    ) -> Self {
        self.permission = Some(Arc::new(callback));
        self
    }

    fn events(&self) -> Vec<HookEventName> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[async_trait]
impl HookRunner for ScriptedHookRunner {
    async fn run(&self, invocation: HookInvocation) -> Result<HookRunResult, CoreError> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(invocation.event);
        let callback = match invocation.event {
            HookEventName::PreToolUse => self.pre.as_ref(),
            HookEventName::PermissionRequest => self.permission.as_ref(),
            _ => None,
        };
        Ok(callback.map(|cb| cb(&invocation)).unwrap_or_default())
    }
}

fn hook_allow(reason: &str) -> HookRunResult {
    HookRunResult {
        permission_behavior: Some(HookPermissionBehavior::Allow),
        hook_permission_decision_reason: Some(reason.to_string()),
        ..Default::default()
    }
}

fn hook_ask(reason: &str) -> HookRunResult {
    HookRunResult {
        permission_behavior: Some(HookPermissionBehavior::Ask),
        hook_permission_decision_reason: Some(reason.to_string()),
        ..Default::default()
    }
}

fn hook_deny(reason: &str) -> HookRunResult {
    HookRunResult {
        permission_behavior: Some(HookPermissionBehavior::Deny),
        hook_permission_decision_reason: Some(reason.to_string()),
        ..Default::default()
    }
}

fn permission_hook_allow() -> HookRunResult {
    HookRunResult {
        permission_request_decision: Some(PermissionRequestHookDecision {
            behavior: Some(HookPermissionBehavior::Allow),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn permission_hook_deny(reason: &str) -> HookRunResult {
    HookRunResult {
        permission_request_decision: Some(PermissionRequestHookDecision {
            behavior: Some(HookPermissionBehavior::Deny),
            message: Some(reason.to_string()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn permission_hook_modify(input: Value) -> HookRunResult {
    HookRunResult {
        permission_request_decision: Some(PermissionRequestHookDecision {
            behavior: Some(HookPermissionBehavior::Allow),
            updated_input: Some(input),
            ..Default::default()
        }),
        ..Default::default()
    }
}

struct CountingHandler {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolHandler for CountingHandler {
    async fn handle(&self, input: Value, _context: &ToolContext) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "echo": input.get("text").cloned().unwrap_or(Value::Null),
        }))
    }
}

fn test_permission(always_ask: bool) -> ToolPermissionSpec {
    ToolPermissionSpec {
        permission: "count".to_string(),
        reason: "test tool".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::None,
        needs_approval: true,
        pattern_sources: Vec::new(),
        always_allow_pattern_sources: Vec::new(),
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: if always_ask { Some(true) } else { None },
        ask_options: None,
        confirmation_handled_by_tool: None,
    }
}

fn test_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"text": {"type": "string"}},
        "additionalProperties": false
    })
}

fn counting_tool(name: &str, always_ask: bool, calls: Arc<AtomicUsize>) -> ToolSpec {
    let metadata = ToolMetadata::new(
        name,
        false,
        false,
        false,
        SideEffectScope::None,
        RiskLevel::Low,
        true,
    )
    .description("Test counting tool");
    let mut spec = ToolSpec::new(
        metadata,
        "test",
        test_permission(always_ask),
        Arc::new(CountingHandler { calls }),
        test_input_schema(),
    );
    spec.format_model_content = Some(Arc::new(|output| {
        format!(
            "echo:{}",
            output.get("echo").and_then(Value::as_str).unwrap_or("")
        )
    }));
    spec
}

fn guarded_tool(name: &str, calls: Arc<AtomicUsize>) -> ToolSpec {
    let mut spec = counting_tool(name, false, calls);
    spec.resolve_permission_capability = Some(Arc::new(|_input, _runtime| {
        Some(ToolRuntimePermissionCapability {
            user_approval_rule: Some("safety.test.guarded-review".to_string()),
            ..Default::default()
        })
    }));
    spec
}

struct StaticInputTool {
    calls: Arc<AtomicUsize>,
    failure: Option<ToolHandlerFailure>,
    output: Value,
}

#[async_trait]
impl ToolHandler for StaticInputTool {
    async fn handle(&self, _input: Value, _context: &ToolContext) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(failure) = &self.failure {
            return Err(ToolError::HandlerFailure(failure.clone()));
        }
        Ok(self.output.clone())
    }
}

struct SlowHandler;

#[async_trait]
impl ToolHandler for SlowHandler {
    async fn handle(&self, _input: Value, _context: &ToolContext) -> Result<Value, ToolError> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(json!({"done": true}))
    }
}

fn read_only_tool(name: &str, handler: Arc<dyn ToolHandler>) -> ToolSpec {
    let metadata = ToolMetadata::new(
        name,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    );
    let permission = ToolPermissionSpec {
        permission: "read".to_string(),
        reason: "test".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::None,
        needs_approval: false,
        pattern_sources: Vec::new(),
        always_allow_pattern_sources: Vec::new(),
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    ToolSpec::new(metadata, "read", permission, handler, json!({}))
}

fn context_for(dir: &Path, mode: CollaborationMode) -> ToolContext {
    ToolContext::new(dir, dir, "session-security").with_mode(mode)
}

fn base_registry(extra: Vec<ToolSpec>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    for spec in extra {
        registry.register(Arc::new(spec));
    }
    registry
}

fn executor_with(
    registry: ToolRegistry,
    context: ToolContext,
    broker: Arc<dyn PermissionBroker>,
    hooks: Option<Arc<dyn HookRunner>>,
    service: Option<Arc<Mutex<PermissionService>>>,
    store: Option<Arc<dyn ProjectPermissionStore>>,
) -> ToolExecutor {
    let mut options = ToolExecutorOptions::new(context).with_permission_broker(broker);
    if let Some(hooks) = hooks {
        options = options.with_hook_runner(hooks);
    }
    if let Some(service) = service {
        options = options.with_permission_service(service);
    }
    if let Some(store) = store {
        options = options.with_project_permission_store(store);
    }
    ToolExecutor::new(registry, options)
}

// -----------------------------------------------
// alwaysAsk and hook direction
// -----------------------------------------------

#[tokio::test]
async fn always_ask_is_never_lifted_by_pre_tool_hook_allow() {
    for mode in [CollaborationMode::Build, CollaborationMode::Yolo] {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = base_registry(vec![counting_tool("AlwaysAskTool", true, calls.clone())]);
        let broker = MockBroker::deny_all("user denied");
        let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_allow("hook says yes")));
        let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
        let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
        let executor = executor_with(
            registry,
            context_for(dir.path(), mode),
            broker_dyn,
            Some(hooks_dyn),
            None,
            None,
        );
        let result = executor
            .execute(ToolCall::new(
                "call-always-ask",
                "AlwaysAskTool",
                json!({"text": "hi"}),
            ))
            .await;
        assert!(!result.success, "mode {mode}: {result:?}");
        assert_eq!(result.error_type(), Some("permission_denied"));
        assert_eq!(result.error.as_ref().unwrap().message, "user denied");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let requests = broker.requests();
        assert_eq!(
            requests.len(),
            1,
            "alwaysAsk must reach the broker in {mode}"
        );
        assert_eq!(requests[0].rule_id, "tool.alwaysAsk");
        assert_eq!(hooks.events().first(), Some(&HookEventName::PreToolUse));
    }
}

#[tokio::test]
async fn pre_tool_hook_can_tighten_allow_to_ask_or_deny() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.txt");
    std::fs::write(&file, "payload\n").unwrap();

    // Hook ask on an otherwise allowed Read forces broker approval.
    let broker = MockBroker::deny_all("broker denied");
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_ask("needs review")));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-read-ask",
            "Read",
            json!({"file_path": file.to_string_lossy()}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 1);
    let requests = broker.requests();
    assert_eq!(requests[0].rule_id, "hook.PreToolUse.ask");
    assert_eq!(requests[0].tool_name, "Read");

    // Hook deny short-circuits before the broker.
    let broker = MockBroker::allow_all();
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_deny("hook blocks")));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-read-deny",
            "Read",
            json!({"file_path": file.to_string_lossy()}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert!(result.error.unwrap().message.contains("hook blocks"));
    assert_eq!(broker.request_count(), 0);
}

#[tokio::test]
async fn pre_tool_hook_allow_lifts_ordinary_ask_but_not_disallowed_deny() {
    let dir = tempfile::tempdir().unwrap();

    // Ordinary Write ask is lifted by PreToolUse hook allow without broker involvement.
    let broker = MockBroker::deny_all("should not be called");
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_allow("hook allows")));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let target = dir.path().join("allowed.txt");
    let result = executor
        .execute(ToolCall::new(
            "call-write-hook-allow",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "ok\n"}),
        ))
        .await;
    assert!(result.success, "unexpected result: {result:?}");
    assert_eq!(broker.request_count(), 0);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "ok\n");

    // Disallowed tool deny is immutable under hook allow.
    let file = dir.path().join("blocked.txt");
    std::fs::write(&file, "secret\n").unwrap();
    let mut config = PermissionConfig::default();
    config.disallowed_tools.insert("Read".to_string());
    let service = Arc::new(Mutex::new(PermissionService::new(config)));
    let broker = MockBroker::allow_all();
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_allow("hook allows")));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        Some(service),
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-read-disallowed",
            "Read",
            json!({"file_path": file.to_string_lossy()}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 0);
    assert!(result.output.is_none());
}

#[tokio::test]
async fn pre_tool_hook_updated_input_is_validated_and_rechecked() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.txt");
    let second = dir.path().join("second.txt");
    std::fs::write(&first, "FIRST\n").unwrap();
    std::fs::write(&second, "SECOND\n").unwrap();

    // Valid rewrite: handler receives the rewritten input.
    let second_for_hook = second.to_string_lossy().to_string();
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(move |_| HookRunResult {
        updated_input: Some(json!({"file_path": second_for_hook})),
        additional_contexts: vec!["rewritten by hook".to_string()],
        ..Default::default()
    }));
    let broker_dyn: Arc<dyn PermissionBroker> = MockBroker::allow_all();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-read-rewrite",
            "Read",
            json!({"file_path": first.to_string_lossy()}),
        ))
        .await;
    assert!(result.success, "unexpected: {result:?}");
    let output = result.output.unwrap();
    assert_eq!(output["filePath"], second.to_string_lossy().as_ref());
    assert!(output["content"].as_str().unwrap().contains("SECOND"));
    assert!(result
        .hook_additional_contexts
        .iter()
        .any(|ctx| ctx.contains("PreToolUse:Read hook additional context: rewritten by hook")));

    // Invalid rewrite fails schema validation before permission/handler.
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| HookRunResult {
        updated_input: Some(json!({})),
        ..Default::default()
    }));
    let broker = MockBroker::allow_all();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-read-bad-rewrite",
            "Read",
            json!({"file_path": first.to_string_lossy()}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_execution_failed"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("returned updatedInput that failed schema validation"));
    assert_eq!(broker.request_count(), 0);
}

#[tokio::test]
async fn deny_rules_beat_allow_rules_and_pre_tool_hook_allow() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("doc.txt");
    std::fs::write(&file, "content\n").unwrap();
    let store = Arc::new(InMemoryProjectPermissionStore::new());
    store
        .save_project_permission(&PermissionRuleset {
            version: Some(1),
            allow: Some(vec![PermissionRuleValue::tool("Read")]),
            deny: Some(vec![PermissionRuleValue::tool("Read")]),
            ..Default::default()
        })
        .unwrap();
    let broker = MockBroker::allow_all();
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_allow("hook allows")));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let store_dyn: Arc<dyn ProjectPermissionStore> = store.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        Some(store_dyn),
    );
    let result = executor
        .execute(ToolCall::new(
            "call-deny-wins",
            "Read",
            json!({"file_path": file.to_string_lossy()}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 0);
    assert!(result.output.is_none());
}

// -----------------------------------------------
// Broker binding, manual approvals, user-once
// -----------------------------------------------

#[tokio::test]
async fn manual_broker_approval_binds_args_hash_and_executes_write() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("manual.txt");
    let broker = Arc::new(ManualPermissionBroker::new(Default::default()));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        None,
        None,
        None,
    );
    let executor = Arc::new(executor);
    let target_for_task = target.to_string_lossy().to_string();
    let run = {
        let executor = executor.clone();
        tokio::spawn(async move {
            executor
                .execute(ToolCall::new(
                    "call-manual",
                    "Write",
                    json!({"file_path": target_for_task, "content": "approved\n"}),
                ))
                .await
        })
    };
    let pending = loop {
        if let Some(request) = broker.list_pending_requests().await.into_iter().next() {
            break request;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(pending.tool_name, "Write");
    assert_eq!(pending.args_hash, canonical_args_hash(&pending.input));
    assert_ne!(
        pending.args_hash,
        canonical_args_hash(&json!({"file_path": "other"}))
    );
    assert!(!pending.suggested_permission_updates.is_empty());
    assert!(
        broker
            .resolve_permission(&pending.request_id, PermissionBrokerResult::allow())
            .await
    );
    let result = run.await.unwrap();
    assert!(result.success, "unexpected: {result:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved\n");
    assert!(broker.list_pending_requests().await.is_empty());
}

#[tokio::test]
async fn args_hash_mismatch_in_broker_response_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mismatch.txt");
    let broker = MockBroker::new(|request| {
        let mut response = PermissionBrokerResult::allow();
        response.args_hash = Some(format!("{}tampered", &request.args_hash[..8]));
        response
    });
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        None,
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-mismatch",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "no\n"}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("args_hash mismatch"));
    assert!(!target.exists());
}

#[tokio::test]
async fn user_once_never_persists_grants_or_runs_permission_request_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = base_registry(vec![guarded_tool("GuardedTool", calls.clone())]);
    let service = Arc::new(Mutex::new(PermissionService::with_default_config()));
    let store = Arc::new(InMemoryProjectPermissionStore::new());
    let broker = MockBroker::new(|request| {
        assert_eq!(request.approval_mode, Some(ApprovalMode::UserOnce));
        assert_eq!(request.approval_scope, Some(ApprovalScope::Once));
        assert!(request.suggested_permission_updates.is_empty());
        let mut response = PermissionBrokerResult::allow();
        response.args_hash = Some(request.args_hash.clone());
        response.permission_updates = vec![PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue::tool("GuardedTool")],
        }];
        response.session_permission_updates = vec![PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue::tool("GuardedTool")],
        }];
        response.input_adjustments = Some(std::collections::BTreeMap::from([(
            "text".to_string(),
            json!("adjusted"),
        )]));
        response
    });
    let hooks = Arc::new(ScriptedHookRunner::new().with_permission(|_| permission_hook_allow()));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let store_dyn: Arc<dyn ProjectPermissionStore> = store.clone();
    let executor = executor_with(
        registry,
        context_for(dir.path(), CollaborationMode::Guarded),
        broker_dyn,
        Some(hooks_dyn),
        Some(service.clone()),
        Some(store_dyn),
    );

    for index in 0..2 {
        let result = executor
            .execute(ToolCall::new(
                format!("call-once-{index}"),
                "GuardedTool",
                json!({"text": "hi"}),
            ))
            .await;
        assert!(result.success, "iteration {index}: {result:?}");
    }
    // Both calls asked the broker because nothing was persisted or granted.
    assert_eq!(broker.request_count(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(store.snapshot().is_none());
    {
        let service = service.lock().unwrap();
        assert!(service
            .session_rules()
            .rules(PermissionRuleBehavior::Allow)
            .is_empty());
    }
    let events = hooks.events();
    assert!(events.contains(&HookEventName::PreToolUse));
    assert!(
        !events.contains(&HookEventName::PermissionRequest),
        "user-once must not run PermissionRequest hooks"
    );
}

#[tokio::test]
async fn user_once_with_mismatched_hash_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = base_registry(vec![guarded_tool("GuardedTool", calls.clone())]);
    let broker = MockBroker::new(|_| {
        let mut response = PermissionBrokerResult::allow();
        response.args_hash = Some("wrong-hash".to_string());
        response
    });
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        registry,
        context_for(dir.path(), CollaborationMode::Guarded),
        broker_dyn,
        None,
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-once-mismatch",
            "GuardedTool",
            json!({"text": "hi"}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(broker.request_count(), 1);
}

// -----------------------------------------------
// Persistence and session grants
// -----------------------------------------------

#[tokio::test]
async fn broker_project_updates_persist_and_allow_follow_up_calls() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("persist.txt");
    let store = Arc::new(InMemoryProjectPermissionStore::new());
    let broker = MockBroker::new(|request| {
        let path = request
            .input
            .get("file_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut response = PermissionBrokerResult::allow();
        response.args_hash = Some(request.args_hash.clone());
        response.permission_updates = vec![PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue::content("Write", path)],
        }];
        response
    });
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let store_dyn: Arc<dyn ProjectPermissionStore> = store.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        None,
        None,
        Some(store_dyn),
    );
    let result = executor
        .execute(ToolCall::new(
            "call-project-1",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "one\n"}),
        ))
        .await;
    assert!(result.success, "unexpected: {result:?}");
    assert_eq!(broker.request_count(), 1);
    let snapshot = store.snapshot().expect("project rules must be persisted");
    assert_eq!(snapshot.rules(PermissionRuleBehavior::Allow).len(), 1);

    let result = executor
        .execute(ToolCall::new(
            "call-project-2",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "two\n"}),
        ))
        .await;
    assert!(result.success, "unexpected: {result:?}");
    assert_eq!(
        broker.request_count(),
        1,
        "project allow rule must skip broker"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "two\n");
}

struct FailingPermissionStore;

impl ProjectPermissionStore for FailingPermissionStore {
    fn load_project_permission(&self) -> Result<Option<PermissionRuleset>, CoreError> {
        Ok(None)
    }
    fn save_project_permission(&self, _permission: &PermissionRuleset) -> Result<(), CoreError> {
        Err(CoreError::new(
            CoreErrorType::StorageError,
            "disk is read-only",
        ))
    }
}

#[tokio::test]
async fn project_update_persist_failure_fails_closed_without_session_grant() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("fail.txt");
    let service = Arc::new(Mutex::new(PermissionService::with_default_config()));
    let broker = MockBroker::new(|request| {
        let mut response = PermissionBrokerResult::allow();
        response.args_hash = Some(request.args_hash.clone());
        response.permission_updates = vec![PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue::tool("Write")],
        }];
        response.session_permission_updates = vec![PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue::tool("Write")],
        }];
        response
    });
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let store_dyn: Arc<dyn ProjectPermissionStore> = Arc::new(FailingPermissionStore);
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        None,
        Some(service.clone()),
        Some(store_dyn),
    );
    let result = executor
        .execute(ToolCall::new(
            "call-persist-fail",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "never\n"}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("storage_error"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("Failed to persist project permission update"));
    assert!(!target.exists());
    assert!(service
        .lock()
        .unwrap()
        .session_rules()
        .rules(PermissionRuleBehavior::Allow)
        .is_empty());
}

#[tokio::test]
async fn session_updates_allow_follow_up_calls_for_always_ask_tool() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = base_registry(vec![counting_tool("AlwaysAskTool", true, calls.clone())]);
    let service = Arc::new(Mutex::new(PermissionService::with_default_config()));
    let broker = MockBroker::new(|request| {
        let mut response = PermissionBrokerResult::allow();
        response.args_hash = Some(request.args_hash.clone());
        response.session_permission_updates = vec![PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue::tool("AlwaysAskTool")],
        }];
        response
    });
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        registry,
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        None,
        Some(service.clone()),
        None,
    );
    for index in 0..2 {
        let result = executor
            .execute(ToolCall::new(
                format!("call-session-{index}"),
                "AlwaysAskTool",
                json!({"text": "x"}),
            ))
            .await;
        assert!(result.success, "unexpected: {result:?}");
    }
    assert_eq!(broker.request_count(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!service
        .lock()
        .unwrap()
        .session_rules()
        .rules(PermissionRuleBehavior::Allow)
        .is_empty());
}

// -----------------------------------------------
// PermissionRequest hooks: race, rewrite, disable
// -----------------------------------------------

#[tokio::test]
async fn permission_request_hook_allow_wins_race_and_cancels_pending_broker() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("hook-allow.txt");
    let broker = Arc::new(ManualPermissionBroker::new(Default::default()));
    let hooks = Arc::new(ScriptedHookRunner::new().with_permission(|_| permission_hook_allow()));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        executor.execute(ToolCall::new(
            "call-hook-allow",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "hook\n"}),
        )),
    )
    .await
    .expect("hook allow should not wait for the broker");
    assert!(result.success, "unexpected: {result:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "hook\n");
    for _ in 0..100 {
        if broker.list_pending_requests().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(broker.list_pending_requests().await.is_empty());
    assert!(hooks.events().contains(&HookEventName::PermissionRequest));
}

#[tokio::test]
async fn permission_request_hook_deny_blocks_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("hook-deny.txt");
    let broker = Arc::new(ManualPermissionBroker::new(Default::default()));
    let hooks = Arc::new(
        ScriptedHookRunner::new().with_permission(|_| permission_hook_deny("hook denied it")),
    );
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        executor.execute(ToolCall::new(
            "call-hook-deny",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "nope\n"}),
        )),
    )
    .await
    .expect("hook deny should settle immediately");
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(result.error.as_ref().unwrap().message, "hook denied it");
    assert!(!target.exists());
    for _ in 0..100 {
        if broker.list_pending_requests().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(broker.list_pending_requests().await.is_empty());
}

#[tokio::test]
async fn permission_request_hook_modified_input_reenters_permission_flow() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.txt");
    let modified = dir.path().join("modified.txt");
    let broker = Arc::new(ManualPermissionBroker::new(Default::default()));
    let modified_for_hook = modified.to_string_lossy().to_string();
    let hooks = Arc::new(ScriptedHookRunner::new().with_permission(move |_| {
        permission_hook_modify(json!({
            "file_path": modified_for_hook,
            "content": "rewritten\n"
        }))
    }));
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let executor = Arc::new(executor);
    let run = {
        let executor = executor.clone();
        let original = original.clone();
        tokio::spawn(async move {
            executor
                .execute(ToolCall::new(
                    "call-hook-modify",
                    "Write",
                    json!({"file_path": original.to_string_lossy(), "content": "original\n"}),
                ))
                .await
        })
    };
    // The hook rewrite re-enters static permission evaluation and issues a brand
    // new broker request for the modified input (hooks do not run a second time).
    let pending = loop {
        if let Some(request) = broker.list_pending_requests().await.into_iter().next() {
            break request;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(
        pending.input["file_path"],
        Value::String(modified.to_string_lossy().to_string())
    );
    assert!(
        broker
            .resolve_permission(&pending.request_id, PermissionBrokerResult::allow())
            .await
    );
    let result = run.await.unwrap();
    assert!(result.success, "unexpected: {result:?}");
    assert!(!original.exists());
    assert_eq!(std::fs::read_to_string(&modified).unwrap(), "rewritten\n");
}

// -----------------------------------------------
// Protected paths and symlink / junction escapes
// -----------------------------------------------

#[tokio::test]
async fn protected_write_path_is_denied_even_in_yolo_mode() {
    let dir = tempfile::tempdir().unwrap();
    let protected_dir = dir.path().join("protected");
    std::fs::create_dir_all(&protected_dir).unwrap();
    let target = protected_dir.join("secret.txt");
    let config = PermissionConfig {
        protected_write_paths: vec![protected_dir.clone()],
        ..Default::default()
    };
    let service = Arc::new(Mutex::new(PermissionService::new(config)));
    let broker = MockBroker::allow_all();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Yolo),
        broker_dyn,
        None,
        Some(service),
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-protected",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "pwned\n"}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("protected path"));
    assert_eq!(broker.request_count(), 0);
    assert!(!target.exists());
}

#[cfg(windows)]
fn create_directory_link(link: &Path, target: &Path) -> bool {
    std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn create_directory_link(link: &Path, target: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn protected_path_through_symlink_or_junction_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let link = workspace.join("link");
    assert!(
        create_directory_link(&link, &outside),
        "failed to create directory link/junction"
    );
    let target = link.join("escape.txt");
    let config = PermissionConfig {
        protected_write_paths: vec![outside.clone()],
        ..Default::default()
    };
    let service = Arc::new(Mutex::new(PermissionService::new(config)));
    let broker = MockBroker::allow_all();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let context =
        ToolContext::new(&workspace, &workspace, "session-link").with_mode(CollaborationMode::Yolo);
    let executor = executor_with(
        base_registry(vec![]),
        context,
        broker_dyn,
        None,
        Some(service),
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-link-escape",
            "Write",
            json!({"file_path": target.to_string_lossy(), "content": "escaped\n"}),
        ))
        .await;
    assert!(!result.success, "junction/symlink escape must be denied");
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert!(!outside.join("escape.txt").exists());
    assert_eq!(broker.request_count(), 0);
}

// -----------------------------------------------
// Input validation, error normalization, timeout, cancellation
// -----------------------------------------------

#[tokio::test]
async fn schema_and_semantic_validation_fail_before_hooks_and_handler() {
    let dir = tempfile::tempdir().unwrap();

    // Invalid schema: no PreToolUse hook, broker, or handler runs.
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = base_registry(vec![counting_tool("Count", false, calls.clone())]);
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_allow("never")));
    let broker = MockBroker::allow_all();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        registry,
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-bad-schema",
            "Count",
            json!({"wrong": 1}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_execution_failed"));
    assert!(result
        .model_content
        .as_deref()
        .unwrap_or("")
        .starts_with("<tool_use_error>InputValidationError:"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(broker.request_count(), 0);
    assert!(hooks.events().is_empty());

    // Semantic validateInput failure is returned with handler-failure envelope.
    let calls = Arc::new(AtomicUsize::new(0));
    let mut spec = counting_tool("Count", false, calls.clone());
    spec.validate_input = Some(Arc::new(|_input, _ctx| {
        Err(ToolHandlerFailure::new(7, "semantic rejection"))
    }));
    let registry = base_registry(vec![spec]);
    let hooks = Arc::new(ScriptedHookRunner::new().with_pre(|_| hook_allow("never")));
    let broker = MockBroker::allow_all();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        registry,
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-bad-semantic",
            "Count",
            json!({"text": "x"}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_execution_failed"));
    assert_eq!(result.error_code(), Some("7"));
    assert_eq!(
        result.model_content.as_deref(),
        Some("<tool_use_error>semantic rejection</tool_use_error>")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(hooks.events().is_empty());
    assert_eq!(broker.request_count(), 0);
}

#[tokio::test]
async fn handler_failures_are_wrapped_and_output_schema_is_enforced() {
    let dir = tempfile::tempdir().unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let failing = read_only_tool(
        "FailingTool",
        Arc::new(StaticInputTool {
            calls: calls.clone(),
            failure: Some(ToolHandlerFailure::new(42, "handler failed badly")),
            output: Value::Null,
        }),
    );
    let executor = executor_with(
        base_registry(vec![failing]),
        context_for(dir.path(), CollaborationMode::Build),
        Arc::new(DenyPermissionBroker),
        None,
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new(
            "call-handler-failure",
            "FailingTool",
            json!({}),
        ))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_execution_failed"));
    assert_eq!(result.error_code(), Some("42"));
    assert_eq!(
        result.model_content.as_deref(),
        Some("<tool_use_error>handler failed badly</tool_use_error>")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let calls = Arc::new(AtomicUsize::new(0));
    let mut bad_output = read_only_tool(
        "BadOutput",
        Arc::new(StaticInputTool {
            calls: calls.clone(),
            failure: None,
            output: json!({"wrong": true}),
        }),
    );
    bad_output.output_schema = Some(json!({
        "type": "object",
        "required": ["ok"],
        "properties": {"ok": {"type": "boolean"}}
    }));
    let executor = executor_with(
        base_registry(vec![bad_output]),
        context_for(dir.path(), CollaborationMode::Build),
        Arc::new(DenyPermissionBroker),
        None,
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new("call-bad-output", "BadOutput", json!({})))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_execution_failed"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("outputSchema"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn handler_timeout_is_normalized_to_tool_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let mut slow = read_only_tool("SlowTool", Arc::new(SlowHandler));
    slow.timeout = ToolTimeoutPolicy::Timed {
        default_ms: 40,
        max_ms: None,
        allow_call_override: false,
        cleanup_grace_ms: None,
    };
    let executor = executor_with(
        base_registry(vec![slow]),
        context_for(dir.path(), CollaborationMode::Build),
        Arc::new(DenyPermissionBroker),
        None,
        None,
        None,
    );
    let started = Instant::now();
    let result = executor
        .execute(ToolCall::new("call-slow", "SlowTool", json!({})))
        .await;
    let elapsed = started.elapsed();
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_timeout"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("timed out after 40ms"));
    assert!(elapsed < Duration::from_secs(2), "timeout took {elapsed:?}");
}

#[tokio::test]
async fn handler_cancellation_is_normalized_to_tool_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let mut slow = read_only_tool("SlowTool", Arc::new(SlowHandler));
    slow.timeout = ToolTimeoutPolicy::None;
    let cancel = CancelToken::new();
    let context = ToolContext::new(dir.path(), dir.path(), "session-cancel")
        .with_mode(CollaborationMode::Build)
        .with_cancel(cancel.clone());
    let executor = Arc::new(executor_with(
        base_registry(vec![slow]),
        context,
        Arc::new(DenyPermissionBroker),
        None,
        None,
        None,
    ));
    let run = {
        let executor = executor.clone();
        tokio::spawn(async move {
            executor
                .execute(ToolCall::new("call-cancel", "SlowTool", json!({})))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("cancellation should settle promptly")
        .unwrap();
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_cancelled"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .to_lowercase()
        .contains("cancelled"));
}

#[tokio::test]
async fn unknown_tool_is_reported_with_tool_use_error_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        Arc::new(DenyPermissionBroker),
        None,
        None,
        None,
    );
    let result = executor
        .execute(ToolCall::new("call-missing", "NoSuchTool", json!({})))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("tool_not_found"));
    let model = result.model_content.unwrap_or_default();
    assert!(model.contains("<tool_use_error>"));
    assert!(model.contains("No such tool available: NoSuchTool"));
}

fn allow_handoff(
    request_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    input: &Value,
) -> PermissionApprovalHandoff {
    PermissionApprovalHandoff {
        request_id: request_id.to_string(),
        tool_call_id: tool_call_id.to_string(),
        tool_name: tool_name.to_string(),
        input: input.clone(),
        result: PermissionBrokerResult {
            decision: PermissionDecision::Allow,
            args_hash: Some(canonical_args_hash(input)),
            ..PermissionBrokerResult::allow()
        },
    }
}

#[tokio::test]
async fn permission_handoff_reuses_matching_approval_without_second_broker_request() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("handoff.txt");
    let input = json!({
        "file_path": target.to_string_lossy(),
        "content": "from handoff\n"
    });
    let broker = MockBroker::deny_all("broker must not be called");
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        None,
        None,
        None,
    );
    let handoff = allow_handoff("perm_handoff", "call-handoff", "Write", &input);

    let result = executor
        .execute_with_permission(ToolCall::new("call-handoff", "Write", input), Some(handoff))
        .await;
    assert!(result.success, "handoff execution failed: {result:?}");
    assert_eq!(broker.request_count(), 0);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "from handoff\n");
}

#[tokio::test]
async fn permission_handoff_with_mismatched_args_falls_back_to_broker_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mismatch.txt");
    let call_input = json!({
        "file_path": target.to_string_lossy(),
        "content": "must not be written\n"
    });
    let other_input = json!({
        "file_path": dir.path().join("other.txt").to_string_lossy(),
        "content": "different\n"
    });
    let broker = MockBroker::deny_all("broker denied the real call");
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        None,
        None,
        None,
    );
    let handoff = allow_handoff("perm_mismatch", "call-mismatch", "Write", &other_input);

    let result = executor
        .execute_with_permission(
            ToolCall::new("call-mismatch", "Write", call_input),
            Some(handoff),
        )
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 1);
    assert!(!target.exists());
}

#[tokio::test]
async fn permission_handoff_cannot_bypass_plan_mode_deny() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("plan.txt");
    let input = json!({
        "file_path": target.to_string_lossy(),
        "content": "plan mode must not write\n"
    });
    let broker = MockBroker::allow_all();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Plan),
        broker_dyn,
        None,
        None,
        None,
    );
    let handoff = allow_handoff("perm_plan", "call-plan", "Write", &input);

    let result = executor
        .execute_with_permission(ToolCall::new("call-plan", "Write", input), Some(handoff))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert_eq!(broker.request_count(), 0);
    assert!(!target.exists());
}

#[tokio::test]
async fn permission_handoff_is_still_tightened_by_permission_request_hook_deny() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("hook-denied.txt");
    let input = json!({
        "file_path": target.to_string_lossy(),
        "content": "hook must deny\n"
    });
    let broker = MockBroker::allow_all();
    let broker_dyn: Arc<dyn PermissionBroker> = broker.clone();
    let hooks = Arc::new(
        ScriptedHookRunner::new().with_permission(|_| permission_hook_deny("hook blocks handoff")),
    );
    let hooks_dyn: Arc<dyn HookRunner> = hooks.clone();
    let executor = executor_with(
        base_registry(vec![]),
        context_for(dir.path(), CollaborationMode::Build),
        broker_dyn,
        Some(hooks_dyn),
        None,
        None,
    );
    let handoff = allow_handoff("perm_hook", "call-hook", "Write", &input);

    let result = executor
        .execute_with_permission(ToolCall::new("call-hook", "Write", input), Some(handoff))
        .await;
    assert!(!result.success);
    assert_eq!(result.error_type(), Some("permission_denied"));
    assert!(result
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("hook blocks handoff"));
    assert_eq!(broker.request_count(), 0);
    assert!(!target.exists());
}
