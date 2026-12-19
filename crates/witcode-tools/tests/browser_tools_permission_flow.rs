//! Permission-flow integration tests for G8 Q5-1a browser tools through the
//! real executor approval pipeline (plan, ask, user-interaction, alwaysAsk,
//! fail-closed missing port).

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

use witcode_tools::permission::broker::PermissionBroker;
use witcode_tools::tool::executor::ToolModelContentBlock;
use witcode_tools::tool::handlers::browser::MAX_SCREENSHOT_MODEL_BASE64_CHARS;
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

/// Deterministic browser port double; counts requests and returns a valid
/// response shape for every operation.
#[derive(Default)]
struct StaticBrowserPort {
    requests: Mutex<Vec<BrowserToolRequest>>,
}

impl StaticBrowserPort {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    fn requests(&self) -> Vec<BrowserToolRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

fn flow_page_state() -> BrowserPageState {
    BrowserPageState {
        url: "https://example.com/".to_string(),
        title: "Example".to_string(),
        loading: false,
        residency: Some("liveVisible".to_string()),
        can_go_back: None,
        can_go_forward: None,
    }
}

#[async_trait]
impl BrowserToolPort for StaticBrowserPort {
    async fn execute(
        &self,
        request: BrowserToolRequest,
        _context: &ToolContext,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        let action = request.action.clone();
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        match action {
            BrowserToolAction::Tabs { .. } => Ok(BrowserToolResponse::Tabs(BrowserTabsResult {
                tabs: vec![BrowserTabSummary {
                    tab_id: "tab-1".to_string(),
                    title: "Example".to_string(),
                    url: "https://example.com/".to_string(),
                    loading: false,
                    residency: Some("liveVisible".to_string()),
                    selected: true,
                    active: true,
                }],
                active_tab_id: Some("tab-1".to_string()),
                tab_id: Some("tab-1".to_string()),
                state: Some(flow_page_state()),
            })),
            BrowserToolAction::Open { .. } => {
                Ok(BrowserToolResponse::Open(BrowserNavigationResult {
                    tab_id: "tab-new".to_string(),
                    state: flow_page_state(),
                    navigation: Some(BrowserNavigationStatus::Completed),
                    visible: Some(false),
                }))
            }
            BrowserToolAction::Navigate { tab_id, .. } => {
                Ok(BrowserToolResponse::Navigate(BrowserNavigationResult {
                    tab_id: tab_id.unwrap_or_else(|| "tab-1".to_string()),
                    state: flow_page_state(),
                    navigation: Some(BrowserNavigationStatus::Completed),
                    visible: None,
                }))
            }
            BrowserToolAction::Back { tab_id } => {
                Ok(BrowserToolResponse::Back(BrowserNavigationResult {
                    tab_id: tab_id.unwrap_or_else(|| "tab-1".to_string()),
                    state: flow_page_state(),
                    navigation: Some(BrowserNavigationStatus::Completed),
                    visible: None,
                }))
            }
            BrowserToolAction::Forward { tab_id } => {
                Ok(BrowserToolResponse::Forward(BrowserNavigationResult {
                    tab_id: tab_id.unwrap_or_else(|| "tab-1".to_string()),
                    state: flow_page_state(),
                    navigation: Some(BrowserNavigationStatus::Completed),
                    visible: None,
                }))
            }
            BrowserToolAction::Reload { tab_id } => {
                Ok(BrowserToolResponse::Reload(BrowserNavigationResult {
                    tab_id: tab_id.unwrap_or_else(|| "tab-1".to_string()),
                    state: flow_page_state(),
                    navigation: Some(BrowserNavigationStatus::Completed),
                    visible: None,
                }))
            }
            BrowserToolAction::Snapshot { tab_id, .. } => {
                Ok(BrowserToolResponse::Snapshot(BrowserSnapshotResult {
                    tab_id: tab_id.unwrap_or_else(|| "tab-1".to_string()),
                    snapshot_id: "snap-flow".to_string(),
                    url: "https://example.com/".to_string(),
                    title: "Example".to_string(),
                    text: "Example page text".to_string(),
                    elements: vec![BrowserSnapshotElement {
                        ref_id: "e1".to_string(),
                        role: "button".to_string(),
                        name: "Submit".to_string(),
                        value: None,
                        bounds: None,
                        enabled: Some(true),
                    }],
                    truncated: false,
                }))
            }
            BrowserToolAction::Screenshot { tab_id, .. } => {
                Ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
                    tab_id: tab_id.unwrap_or_else(|| "tab-1".to_string()),
                    mime_type: "image/png".to_string(),
                    width: 320,
                    height: 200,
                    size: 3,
                    data_base64: Some("QUJDRA==".to_string()),
                    image_ref: None,
                    truncated: None,
                }))
            }
            BrowserToolAction::Close { tab_id } => {
                Ok(BrowserToolResponse::Close(BrowserCloseResult {
                    tab_id,
                    closed: true,
                }))
            }
        }
    }
}

fn context_with_port(mode: CollaborationMode, port: Arc<dyn BrowserToolPort>) -> ToolContext {
    let dir = std::path::PathBuf::from("browser-flow-workspace");
    ToolContext::new(dir.clone(), dir, "session-browser-flow")
        .with_mode(mode)
        .with_browser_route("workspace-flow", None)
        .with_ports(ToolPorts {
            browser: Some(port),
            ..ToolPorts::default()
        })
}

fn build_executor_with_registry(
    registry: ToolRegistry,
    context: ToolContext,
    broker: Arc<dyn PermissionBroker>,
    hooks: Option<Arc<dyn HookRunner>>,
) -> ToolExecutor {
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

fn build_executor(
    context: ToolContext,
    broker: Arc<dyn PermissionBroker>,
    hooks: Option<Arc<dyn HookRunner>>,
) -> ToolExecutor {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    build_executor_with_registry(registry, context, broker, hooks)
}

fn build_single_spec_executor(
    spec: ToolSpec,
    context: ToolContext,
    broker: Arc<dyn PermissionBroker>,
    hooks: Option<Arc<dyn HookRunner>>,
) -> ToolExecutor {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(spec));
    build_executor_with_registry(registry, context, broker, hooks)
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
    assert!(
        result.model_content_blocks.is_empty(),
        "{context}: permission denial must not attach model blocks"
    );
}

fn assert_screenshot_model_blocks(result: &ToolExecutionResult, context: &str) {
    let model = result.model_content.clone().unwrap_or_default();
    let parsed: Value = serde_json::from_str(&model).expect("screenshot JSON");
    assert_eq!(parsed["ok"], true, "{context}");
    assert_eq!(parsed["mimeType"], "image/png", "{context}");
    assert_eq!(parsed["imageIncluded"], true, "{context}");
    assert!(
        !model.contains("QUJDRA=="),
        "{context}: metadata model content must not embed image bytes"
    );
    assert_eq!(result.model_content_blocks.len(), 2, "{context}");
    assert_eq!(
        result.model_content_blocks[0],
        ToolModelContentBlock::text(model),
        "{context}"
    );
    assert_eq!(
        result.model_content_blocks[1],
        ToolModelContentBlock::image("image/png", "QUJDRA==", None),
        "{context}"
    );
}

/// Browser port double that always returns an oversized screenshot payload.
struct OversizedScreenshotPort;

#[async_trait]
impl BrowserToolPort for OversizedScreenshotPort {
    async fn execute(
        &self,
        _request: BrowserToolRequest,
        _context: &ToolContext,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        Ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
            tab_id: "tab-1".to_string(),
            mime_type: "image/png".to_string(),
            width: 100,
            height: 50,
            size: 4,
            data_base64: Some("A".repeat(MAX_SCREENSHOT_MODEL_BASE64_CHARS + 4)),
            image_ref: None,
            truncated: None,
        }))
    }
}

#[tokio::test]
async fn read_only_browser_tools_need_no_approval_in_build_and_plan() {
    // Build: browser_tabs is read-only -> direct allow, no broker.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_with_port(CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_tabs", json!({})).await;
    assert!(result.success, "tabs failed: {result:?}");
    assert_eq!(broker.request_count(), 0);
    assert_eq!(port.request_count(), 1);
    let model = result.model_content.clone().unwrap_or_default();
    let parsed: Value = serde_json::from_str(&model).expect("tabs model content is JSON");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["activeTabId"], "tab-1");
    assert!(
        result.model_content_blocks.is_empty(),
        "text-only browser tool must not attach model blocks"
    );

    // Plan: browser_snapshot is read-only -> allowed, no broker.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_with_port(CollaborationMode::Plan, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_snapshot", json!({})).await;
    assert!(result.success, "snapshot in plan failed: {result:?}");
    assert_eq!(broker.request_count(), 0);
    assert_eq!(port.request_count(), 1);
    let model = result.model_content.clone().unwrap_or_default();
    let parsed: Value = serde_json::from_str(&model).expect("snapshot model content is JSON");
    assert_eq!(parsed["snapshotId"], "snap-flow");
    assert_eq!(parsed["elements"][0]["ref"], "e1");
    assert!(
        result.model_content_blocks.is_empty(),
        "snapshot must not attach model blocks"
    );

    // Plan: browser_tabs also allowed.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_with_port(CollaborationMode::Plan, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_tabs", json!({"action": "state"})).await;
    assert!(result.success, "tabs state in plan failed: {result:?}");
    assert_eq!(broker.request_count(), 0);
}

#[tokio::test]
async fn navigation_and_close_require_approval_and_fail_closed() {
    let cases: [(&str, Value); 6] = [
        ("browser_open", json!({"url": "https://example.com/page"})),
        (
            "browser_navigate",
            json!({"url": "https://example.com/page", "tabId": "tab-1"}),
        ),
        ("browser_back", json!({"tabId": "tab-1"})),
        ("browser_forward", json!({"tabId": "tab-1"})),
        ("browser_reload", json!({"tabId": "tab-1"})),
        ("browser_close", json!({"tabId": "tab-1"})),
    ];
    for (name, input) in cases {
        // Build + deny: fail closed before the handler/port runs.
        let port = StaticBrowserPort::new();
        let broker = RecordingBroker::deny();
        let executor = build_executor(
            context_with_port(CollaborationMode::Build, port.clone()),
            broker.clone(),
            None,
        );
        let result = run(&executor, name, input.clone()).await;
        assert_permission_denied(&result, &format!("{name} build deny"));
        assert_eq!(broker.request_count(), 1, "{name}");
        assert_eq!(
            broker.requests()[0].rule_id,
            "mode.build.sideEffect",
            "{name}"
        );
        assert_eq!(
            broker.requests()[0].args_hash,
            canonical_args_hash(&input),
            "{name}"
        );
        assert_eq!(
            port.request_count(),
            0,
            "{name}: port must not run when denied"
        );

        // Build + allow: broker called with canonical args hash, then port runs.
        let port = StaticBrowserPort::new();
        let broker = RecordingBroker::allow();
        let executor = build_executor(
            context_with_port(CollaborationMode::Build, port.clone()),
            broker.clone(),
            None,
        );
        let result = run(&executor, name, input.clone()).await;
        assert!(result.success, "{name} build allow failed: {result:?}");
        assert_eq!(broker.request_count(), 1, "{name}");
        assert_eq!(broker.requests()[0].tool_name, name);
        assert_eq!(broker.requests()[0].args_hash, canonical_args_hash(&input));
        assert_eq!(port.request_count(), 1, "{name}");
        assert_eq!(port.requests()[0].route.session_id, "session-browser-flow");
        let model = result.model_content.clone().unwrap_or_default();
        let parsed: Value = serde_json::from_str(&model).expect("model content is JSON");
        assert_eq!(parsed["ok"], true, "{name}");
        let expected_tab = if name == "browser_open" {
            "tab-new"
        } else {
            "tab-1"
        };
        assert_eq!(parsed["tabId"], expected_tab, "{name}");

        // Plan mode: denied before broker and port (plan mode only allows read-only).
        let port = StaticBrowserPort::new();
        let broker = RecordingBroker::allow();
        let executor = build_executor(
            context_with_port(CollaborationMode::Plan, port.clone()),
            broker.clone(),
            None,
        );
        let result = run(&executor, name, input.clone()).await;
        assert_permission_denied(&result, &format!("{name} plan"));
        assert_eq!(broker.request_count(), 0, "{name}");
        assert_eq!(port.request_count(), 0, "{name}");

        // Yolo bypasses the ordinary ask (these tools are not always_ask).
        let port = StaticBrowserPort::new();
        let broker = RecordingBroker::deny();
        let executor = build_executor(
            context_with_port(CollaborationMode::Yolo, port.clone()),
            broker.clone(),
            None,
        );
        let result = run(&executor, name, input.clone()).await;
        assert!(result.success, "{name} yolo failed: {result:?}");
        assert_eq!(broker.request_count(), 0, "{name}");
        assert_eq!(port.request_count(), 1, "{name}");
    }
}

#[tokio::test]
async fn screenshot_requires_user_interaction_approval_in_every_mode() {
    // Build + deny: asks via tool.userInteraction and fails closed.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_with_port(CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_screenshot", json!({})).await;
    assert_permission_denied(&result, "screenshot build deny");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.userInteraction");
    assert_eq!(port.request_count(), 0);

    // Yolo + deny: still asks (privacy) and fails closed.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_with_port(CollaborationMode::Yolo, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_screenshot", json!({})).await;
    assert_permission_denied(&result, "screenshot yolo deny");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.userInteraction");
    assert_eq!(port.request_count(), 0);

    // Plan + deny: asks (approval may allow, never silently skipped) and fails closed.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_executor(
        context_with_port(CollaborationMode::Plan, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_screenshot", json!({})).await;
    assert_permission_denied(&result, "screenshot plan deny");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(port.request_count(), 0);

    // Build + allow: capture runs and returns honest metadata-only model content.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        context_with_port(CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_screenshot", json!({"tabId": "tab-1"})).await;
    assert!(result.success, "screenshot allow failed: {result:?}");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(port.request_count(), 1);
    assert_screenshot_model_blocks(&result, "screenshot build allow");
}

#[tokio::test]
async fn oversize_screenshot_failure_never_attaches_model_blocks() {
    let port: Arc<dyn BrowserToolPort> = Arc::new(OversizedScreenshotPort);
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        context_with_port(CollaborationMode::Build, port),
        broker.clone(),
        None,
    );
    let result = run(&executor, "browser_screenshot", json!({"tabId": "tab-1"})).await;
    assert!(!result.success, "oversize screenshot must fail: {result:?}");
    assert_eq!(result.error_type(), Some("tool_execution_failed"));
    assert_eq!(result.error_code(), Some("screenshot_too_large"));
    assert!(
        result.model_content_blocks.is_empty(),
        "failed screenshot must not attach model blocks: {result:?}"
    );
    let message = result
        .error
        .as_ref()
        .map(|error| error.message.clone())
        .unwrap_or_default();
    assert!(message.contains("base64 characters"), "{message}");
    assert!(!message.contains(&"A".repeat(32)), "{message}");
}

#[tokio::test]
async fn browser_always_ask_cannot_be_waived_by_yolo_or_pre_tool_hook() {
    // Elevate browser_open to always_ask in this test to verify the existing
    // structural alwaysAsk guarantee applies to browser tool specs.
    let mut spec = create_browser_open_tool_spec();
    spec.permission
        .as_mut()
        .expect("browser_open permission")
        .always_ask = Some(true);
    let hook = Arc::new(FixedPreToolHook {
        behavior: HookPermissionBehavior::Allow,
    });

    // Yolo + PreToolUse allow + broker deny: still reaches broker and fails closed.
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::deny();
    let executor = build_single_spec_executor(
        spec,
        context_with_port(CollaborationMode::Yolo, port.clone()),
        broker.clone(),
        Some(hook),
    );
    let result = run(
        &executor,
        "browser_open",
        json!({"url": "https://example.com/"}),
    )
    .await;
    assert_permission_denied(&result, "always_ask yolo hook allow");
    assert_eq!(broker.request_count(), 1);
    assert_eq!(broker.requests()[0].rule_id, "tool.alwaysAsk");
    assert_eq!(port.request_count(), 0);
}

#[tokio::test]
async fn screenshot_always_ask_cannot_be_waived_by_pre_tool_hook_allow() {
    let hook = Arc::new(FixedPreToolHook {
        behavior: HookPermissionBehavior::Allow,
    });
    let input = json!({"tabId": "tab-1"});
    let args_hash = canonical_args_hash(&input);
    for mode in [
        CollaborationMode::Build,
        CollaborationMode::Plan,
        CollaborationMode::Yolo,
        CollaborationMode::Guarded,
        CollaborationMode::Auto,
    ] {
        // Deny: hook Allow must not lift the screenshot Ask or skip the broker.
        let port = StaticBrowserPort::new();
        let broker = RecordingBroker::deny();
        let executor = build_single_spec_executor(
            create_browser_screenshot_tool_spec(),
            context_with_port(mode, port.clone()),
            broker.clone(),
            Some(hook.clone()),
        );
        let result = run(&executor, "browser_screenshot", input.clone()).await;
        assert_permission_denied(&result, &format!("screenshot {mode:?} hook allow deny"));
        assert_eq!(broker.request_count(), 1, "{mode:?}");
        assert_eq!(
            broker.requests()[0].rule_id,
            "tool.userInteraction",
            "{mode:?}"
        );
        assert_eq!(broker.requests()[0].args_hash, args_hash, "{mode:?}");
        assert_eq!(port.request_count(), 0, "{mode:?}");
        assert!(!result.success, "{mode:?}");

        // Allow: the broker is still consulted, then the port runs.
        let port = StaticBrowserPort::new();
        let broker = RecordingBroker::allow();
        let executor = build_single_spec_executor(
            create_browser_screenshot_tool_spec(),
            context_with_port(mode, port.clone()),
            broker.clone(),
            Some(hook.clone()),
        );
        let result = run(&executor, "browser_screenshot", input.clone()).await;
        assert!(
            result.success,
            "screenshot {mode:?} hook allow + broker allow failed: {result:?}"
        );
        assert_eq!(broker.request_count(), 1, "{mode:?}");
        assert_eq!(
            broker.requests()[0].rule_id,
            "tool.userInteraction",
            "{mode:?}"
        );
        assert_eq!(broker.requests()[0].args_hash, args_hash, "{mode:?}");
        assert_eq!(port.request_count(), 1, "{mode:?}");
        assert_screenshot_model_blocks(&result, &format!("screenshot {mode:?} hook allow"));
    }
}

#[tokio::test]
async fn missing_browser_port_fails_closed_with_browser_not_available() {
    let dir = std::path::PathBuf::from("browser-flow-workspace");
    let context = ToolContext::new(dir.clone(), dir, "session-browser-flow")
        .with_mode(CollaborationMode::Build);
    assert!(context.ports.browser.is_none());
    let broker = RecordingBroker::allow();
    let executor = build_executor(context, broker.clone(), None);
    let result = run(&executor, "browser_tabs", json!({})).await;
    assert!(!result.success, "missing port must fail: {result:?}");
    assert_eq!(result.error_type(), Some("configuration_error"));
    assert_eq!(result.error_code(), Some("browser_not_available"));
    assert_eq!(broker.request_count(), 0, "read-only tool never asks");
    let message = result
        .error
        .as_ref()
        .map(|error| error.message.clone())
        .unwrap_or_default();
    assert!(message.contains("browser_not_available"), "{message}");

    // Approval happens before handler for write tools; handler still fails closed.
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        ToolContext::new(
            std::path::PathBuf::from("browser-flow-workspace"),
            std::path::PathBuf::from("browser-flow-workspace"),
            "session-browser-flow",
        )
        .with_mode(CollaborationMode::Build),
        broker.clone(),
        None,
    );
    let result = run(
        &executor,
        "browser_open",
        json!({"url": "https://example.com/"}),
    )
    .await;
    assert!(!result.success);
    assert_eq!(result.error_code(), Some("browser_not_available"));
    assert_eq!(broker.request_count(), 1);
}

#[tokio::test]
async fn invalid_browser_input_is_rejected_before_permission() {
    let port = StaticBrowserPort::new();
    let broker = RecordingBroker::allow();
    let executor = build_executor(
        context_with_port(CollaborationMode::Build, port.clone()),
        broker.clone(),
        None,
    );
    let blocked = run(
        &executor,
        "browser_open",
        json!({"url": "file:///etc/passwd"}),
    )
    .await;
    assert!(!blocked.success, "file URL must be rejected");
    assert_eq!(broker.request_count(), 0, "validation precedes approval");
    assert_eq!(port.request_count(), 0, "port must not run");
    let model = blocked.model_content.clone().unwrap_or_default();
    assert!(model.contains("<tool_use_error>"), "{model}");
    assert!(model.contains("file:"), "{model}");

    // Host routing fields are rejected as unknown model input.
    let injected = run(
        &executor,
        "browser_open",
        json!({
            "url": "https://example.com/",
            "workspaceKey": "attacker-workspace",
            "remoteSessionId": "attacker-remote",
            "browserId": "forged",
            "browserGeneration": 99
        }),
    )
    .await;
    assert!(!injected.success, "unknown routing fields must be rejected");
    assert_eq!(broker.request_count(), 0);
    assert_eq!(port.request_count(), 0);
    let model = injected.model_content.clone().unwrap_or_default();
    assert!(model.contains("not allowed"), "{model}");
}
