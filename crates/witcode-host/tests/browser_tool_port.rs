//! G8 Q5-1b host-side browser tool port wiring tests.
//!
//! Covers:
//! - `HostToolPortOverrides.browser` slot (`set_browser_port` / `with_browser_port`
//!   / `apply_to` / `merge_from`) and first-write-wins semantics;
//! - fail-closed `browser_not_available` when no `BrowserToolPort` is injected;
//! - trusted route injection (`workspace_key` / `remote_session_id` /
//!   `trusted_window_label`) into `ToolContext` and `BrowserToolRequest` from
//!   host bindings, rejection of model-supplied route fields;
//! - route isolation across sequential and concurrently running sessions.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, CapturedRequest,
    MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use witcode_agent::error::CoreError;
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_agent::BoxFuture;
use witcode_host::agent::HostBrowserRouteContext;
use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, AgentTurnRequest, HostToolPortOverrides,
    ProviderAdapter, ResolvedAgentProvider, StaticProviderResolver, WitcodePaths,
    WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
};
use witcode_provider::ApiType;
use witcode_tools::{
    BrowserNavigationResult, BrowserNavigationStatus, BrowserPageState, BrowserScreenshotResult,
    BrowserTabSummary, BrowserTabsAction, BrowserTabsResult, BrowserToolAction, BrowserToolError,
    BrowserToolPort, BrowserToolRequest, BrowserToolResponse, ToolContext, ToolPorts,
};
use witcode_v4::runtime::InMemoryRuntime;

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        initial_delay_ms: 0,
        max_delay_ms: 0,
        ..ModelRetryPolicy::default()
    }
}

fn build_agent_runtime(
    paths: WitcodePaths,
    resolver: Arc<dyn AgentProviderResolver>,
    broker: Arc<dyn witcode_tools::PermissionBroker>,
) -> Arc<WorkspaceAgentRuntime> {
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime: Arc::new(InMemoryRuntime::with_defaults()),
        provider_resolver: resolver,
        permission_broker: broker,
        permission_timeout_ms: Some(5_000),
        max_steps: 8,
        model_retry: fast_retry(),
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("agent runtime should open its SQLite store")
}

fn static_resolver(server: &MockServer, session_id: &str) -> Arc<dyn AgentProviderResolver> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}

/// Provider resolver routing each session id to its own mock server, used to
/// run two sessions concurrently without sharing a scripted response queue.
struct SessionRoutingResolver {
    by_session: HashMap<String, Arc<dyn AgentProviderResolver>>,
}

impl AgentProviderResolver for SessionRoutingResolver {
    fn resolve<'a>(
        &'a self,
        request: &'a AgentProviderRequest,
    ) -> BoxFuture<'a, Result<ResolvedAgentProvider, CoreError>> {
        Box::pin(async move {
            let resolver = self
                .by_session
                .get(&request.session_id)
                .cloned()
                .ok_or_else(|| {
                    CoreError::configuration(format!(
                        "no mock provider registered for session `{}`",
                        request.session_id
                    ))
                })?;
            resolver.resolve(request).await
        })
    }
}

/// Tool results keyed by `tool_use_id` for exact per-call assertions.
fn tool_result_texts_by_id(requests: &[CapturedRequest]) -> HashMap<String, String> {
    let mut results = HashMap::new();
    for request in requests {
        for message in request.body["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            for block in message["content"].as_array().cloned().unwrap_or_default() {
                if block["type"] != json!("tool_result") {
                    continue;
                }
                let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                    continue;
                };
                let text = match block.get("content") {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Array(parts)) => parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                results.insert(id.to_string(), text);
            }
        }
    }
    results
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedBrowserContext {
    session_id: String,
    workspace_root: String,
    browser_workspace_key: Option<String>,
    browser_remote_session_id: Option<String>,
    browser_trusted_window_label: Option<String>,
    turn_id: Option<String>,
    tool_call_id: String,
    trace_id: String,
}

impl CapturedBrowserContext {
    fn from_context(context: &ToolContext) -> Self {
        Self {
            session_id: context.session_id.clone(),
            workspace_root: context.workspace_root.to_string_lossy().into_owned(),
            browser_workspace_key: context.browser_workspace_key.clone(),
            browser_remote_session_id: context.browser_remote_session_id.clone(),
            browser_trusted_window_label: context.browser_trusted_window_label.clone(),
            turn_id: context.turn_id.clone(),
            tool_call_id: context.tool_call_id.clone(),
            trace_id: context.trace_id.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct RecordedBrowserCall {
    request: BrowserToolRequest,
    context: CapturedBrowserContext,
}

type ResponseFactory =
    dyn Fn(&BrowserToolAction) -> Result<BrowserToolResponse, BrowserToolError> + Send + Sync;

struct MockBrowserPort {
    calls: std::sync::Mutex<Vec<RecordedBrowserCall>>,
    response: Box<ResponseFactory>,
    /// Optional barrier awaited before recording the call, to force concurrent
    /// port executions to overlap.
    barrier: Option<Arc<tokio::sync::Barrier>>,
}

impl MockBrowserPort {
    fn new() -> Arc<Self> {
        Self::with_barrier(None)
    }

    fn with_barrier(barrier: Option<Arc<tokio::sync::Barrier>>) -> Arc<Self> {
        Arc::new(Self {
            calls: std::sync::Mutex::new(Vec::new()),
            response: Box::new(|action| match action {
                BrowserToolAction::Tabs { .. } => {
                    Ok(BrowserToolResponse::Tabs(BrowserTabsResult {
                        tabs: vec![BrowserTabSummary {
                            tab_id: "tab-host-1".to_string(),
                            title: "Example".to_string(),
                            url: "https://example.com/".to_string(),
                            loading: false,
                            residency: Some("liveVisible".to_string()),
                            selected: true,
                            active: true,
                        }],
                        active_tab_id: Some("tab-host-1".to_string()),
                        tab_id: None,
                        state: None,
                    }))
                }
                BrowserToolAction::Open { url, .. } => {
                    Ok(BrowserToolResponse::Open(BrowserNavigationResult {
                        tab_id: "tab-host-2".to_string(),
                        state: BrowserPageState {
                            url: url.clone(),
                            title: "Opened".to_string(),
                            loading: false,
                            residency: Some("liveVisible".to_string()),
                            can_go_back: Some(false),
                            can_go_forward: Some(false),
                        },
                        navigation: Some(BrowserNavigationStatus::Completed),
                        visible: Some(true),
                    }))
                }
                BrowserToolAction::Screenshot { tab_id, .. } => {
                    Ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
                        tab_id: tab_id.clone().unwrap_or_else(|| "tab-host-1".to_string()),
                        mime_type: "image/png".to_string(),
                        width: 320,
                        height: 200,
                        size: 4,
                        data_base64: Some("QUJDRA==".to_string()),
                        image_ref: None,
                        truncated: None,
                    }))
                }
                _ => Err(BrowserToolError::new(
                    "unsupported",
                    "mock browser port does not script this action",
                )),
            }),
            barrier,
        })
    }

    fn calls(&self) -> Vec<RecordedBrowserCall> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl BrowserToolPort for MockBrowserPort {
    async fn execute(
        &self,
        request: BrowserToolRequest,
        context: &ToolContext,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        if let Some(barrier) = &self.barrier {
            tokio::time::timeout(Duration::from_secs(5), barrier.wait())
                .await
                .map_err(|_| {
                    BrowserToolError::new(
                        "action_timeout",
                        "concurrent browser port calls did not overlap in time",
                    )
                })?;
        }
        let response = (self.response)(&request.action);
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(RecordedBrowserCall {
                request,
                context: CapturedBrowserContext::from_context(context),
            });
        response
    }
}

// ---------------------------------------------------------------------------
// HostToolPortOverrides browser slot semantics
// ---------------------------------------------------------------------------

#[test]
fn overrides_browser_slot_applies_merges_and_keeps_first_write() {
    let first: Arc<dyn BrowserToolPort> = MockBrowserPort::new();
    let second: Arc<dyn BrowserToolPort> = MockBrowserPort::new();
    let preset: Arc<dyn BrowserToolPort> = MockBrowserPort::new();

    // Default bundle: Debug reports the slot unset; apply_to never clears or
    // fabricates an existing port.
    let empty = HostToolPortOverrides::default();
    assert!(empty.browser_port().is_none());
    assert!(format!("{empty:?}").contains("browser: false"));
    let mut ports = ToolPorts {
        browser: Some(Arc::clone(&preset)),
        ..ToolPorts::default()
    };
    empty.apply_to(&mut ports);
    assert!(
        Arc::ptr_eq(
            ports.browser.as_ref().expect("preset browser port kept"),
            &preset
        ),
        "unset override slot must not clear or replace an existing port"
    );

    // set_browser_port: first set wins; the conflict returns the rejected port.
    let bundle = HostToolPortOverrides::new();
    assert!(bundle.set_browser_port(Arc::clone(&first)).is_ok());
    let rejected = bundle
        .set_browser_port(Arc::clone(&second))
        .expect_err("second set must be rejected");
    assert!(Arc::ptr_eq(&rejected, &second));
    assert!(Arc::ptr_eq(
        bundle.browser_port().expect("first kept"),
        &first
    ));
    assert!(format!("{bundle:?}").contains("browser: true"));

    // apply_to writes the browser slot (override wins) and keeps unset slots.
    let mut default_ports = ToolPorts::default();
    assert!(default_ports.browser.is_none());
    bundle.apply_to(&mut default_ports);
    assert!(Arc::ptr_eq(
        default_ports.browser.as_ref().expect("browser applied"),
        &first
    ));
    bundle.apply_to(&mut ports);
    assert!(Arc::ptr_eq(
        ports.browser.as_ref().expect("browser overridden"),
        &first
    ));
    assert!(
        ports.web_search.is_none(),
        "unrelated unset slots stay None"
    );

    // Builder form follows the same first-write-wins rule.
    let built = HostToolPortOverrides::default()
        .with_browser_port(Arc::clone(&first))
        .with_browser_port(Arc::clone(&second));
    assert!(Arc::ptr_eq(
        built.browser_port().expect("built browser port"),
        &first
    ));

    // merge_from adopts an unset slot and keeps an already-set slot.
    let empty_receiver = HostToolPortOverrides::default();
    let incoming = HostToolPortOverrides::default().with_browser_port(Arc::clone(&first));
    empty_receiver.merge_from(&incoming);
    assert!(Arc::ptr_eq(
        empty_receiver.browser_port().expect("merged browser port"),
        &first
    ));
    let conflict = HostToolPortOverrides::default().with_browser_port(Arc::clone(&second));
    empty_receiver.merge_from(&conflict);
    assert!(
        Arc::ptr_eq(
            empty_receiver
                .browser_port()
                .expect("first merged port kept"),
            &first
        ),
        "merge_from must not overwrite an existing browser port"
    );
}

#[test]
fn route_context_normalizes_host_values_fail_closed() {
    let route = HostBrowserRouteContext::new("  ws-key  ")
        .with_remote_session_id(Some("  remote-1  "))
        .with_trusted_window_label(Some("  main  "));
    assert_eq!(route.workspace_key.as_deref(), Some("ws-key"));
    assert_eq!(route.remote_session_id.as_deref(), Some("remote-1"));
    assert_eq!(route.trusted_window_label.as_deref(), Some("main"));
    assert!(!route.is_empty());

    let blank = HostBrowserRouteContext::new("   ")
        .with_remote_session_id(Some("  "))
        .with_trusted_window_label(Some("\u{7}bad"));
    assert_eq!(blank, HostBrowserRouteContext::default());
    assert!(blank.is_empty());
}

// ---------------------------------------------------------------------------
// Fail-closed when no port is injected
// ---------------------------------------------------------------------------

#[tokio::test]
async fn uninjected_browser_port_fails_closed_without_any_action() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let session_id = "ses-browser-uninjected";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[
                AnthropicToolUse::new("toolu_tabs", "browser_tabs", json!({})),
                AnthropicToolUse::new(
                    "toolu_open",
                    "browser_open",
                    json!({"url": "https://example.com/"}),
                ),
            ],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["No browser runtime."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    assert!(!agent.has_browser_port());
    assert!(agent.browser_port().is_none());

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Use the browser")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn completes with fail-closed browser errors");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    let requests = server.finish().await;
    let by_id = tool_result_texts_by_id(&requests);
    for call_id in ["toolu_tabs", "toolu_open"] {
        let text = by_id
            .get(call_id)
            .unwrap_or_else(|| panic!("missing tool result for {call_id}: {by_id:?}"));
        assert!(
            text.contains("browser_not_available"),
            "{call_id} must fail closed with browser_not_available: {text}"
        );
        assert!(
            !text.contains("\"ok\":true"),
            "{call_id} must not report a successful browser action: {text}"
        );
    }
}

// ---------------------------------------------------------------------------
// Injected port receives host route; model-supplied route fields are rejected
// ---------------------------------------------------------------------------

#[tokio::test]
async fn injected_browser_port_receives_host_route_and_rejects_model_route_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let session_id = "ses-browser-route";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[
                AnthropicToolUse::new("toolu_tabs", "browser_tabs", json!({})),
                AnthropicToolUse::new(
                    "toolu_forged",
                    "browser_tabs",
                    json!({
                        "workspaceKey": "evil-workspace",
                        "remoteSessionId": "evil-remote",
                        "browserId": "evil-browser",
                        "browserGeneration": 99,
                        "sessionId": "evil-session"
                    }),
                ),
                AnthropicToolUse::new(
                    "toolu_open",
                    "browser_open",
                    json!({"url": "https://example.com/"}),
                ),
            ],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["Browser opened."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let port = MockBrowserPort::new();
    // Runtime-level default must be overridden by the per-turn label below.
    agent.set_browser_trusted_window_label("runtime-default-window");
    agent.attach_browser_port(port.clone());
    assert!(agent.has_browser_port());
    assert_eq!(
        agent.browser_trusted_window_label(),
        Some("runtime-default-window")
    );

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Use the browser")
                .with_workspace_identity("  ws-host-identity  ")
                .with_browser_remote_session_id("  remote-session-7  ")
                .with_browser_trusted_window_label("  main-win  ")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn succeeds with injected browser port");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.workspace_key, "ws-host-identity");

    let requests = server.finish().await;
    let by_id = tool_result_texts_by_id(&requests);
    let tabs_text = by_id.get("toolu_tabs").expect("tabs result");
    assert!(tabs_text.contains("tab-host-1"), "{tabs_text}");
    assert!(tabs_text.contains("\"ok\":true"), "{tabs_text}");
    let forged_text = by_id.get("toolu_forged").expect("forged result");
    assert!(
        forged_text.contains("workspaceKey") && forged_text.contains("is not allowed"),
        "model-supplied route fields must be rejected by validation: {forged_text}"
    );
    assert!(!forged_text.contains("tab-host-1"), "{forged_text}");
    let open_text = by_id.get("toolu_open").expect("open result");
    assert!(open_text.contains("tab-host-2"), "{open_text}");

    let calls = port.calls();
    assert_eq!(
        calls.len(),
        2,
        "forged model input must never reach the browser port"
    );
    assert_eq!(
        calls[0].request.action,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::List,
            tab_id: None,
        }
    );
    assert_eq!(
        calls[1].request.action,
        BrowserToolAction::Open {
            url: "https://example.com/".to_string(),
            activate: false,
        }
    );

    let normalized_workspace = workspace.to_string_lossy().into_owned();
    for call in &calls {
        let route = &call.request.route;
        assert_eq!(route.session_id, session_id);
        assert_eq!(route.workspace_root, normalized_workspace);
        assert_eq!(route.workspace_key.as_deref(), Some("ws-host-identity"));
        assert_eq!(route.remote_session_id.as_deref(), Some("remote-session-7"));
        assert_eq!(route.trusted_window_label.as_deref(), Some("main-win"));
        assert!(
            route.turn_id.as_deref().is_some_and(|id| !id.is_empty()),
            "turn id must be populated"
        );
        assert!(!route.tool_call_id.is_empty());
        assert!(!route.trace_id.is_empty());
        let serialized = serde_json::to_string(&call.request).expect("serialize request");
        assert!(!serialized.contains("evil"), "{serialized}");
        assert!(!serialized.contains("forged"), "{serialized}");
    }
    assert_eq!(calls[0].request.route.tool_call_id, "toolu_tabs");
    assert_eq!(calls[1].request.route.tool_call_id, "toolu_open");

    // The per-call ToolContext handed to the port carries the same trusted
    // route (clone_for_call preserves the browser fields).
    for call in &calls {
        let context = &call.context;
        assert_eq!(context.session_id, session_id);
        assert_eq!(context.workspace_root, normalized_workspace);
        assert_eq!(
            context.browser_workspace_key.as_deref(),
            Some("ws-host-identity")
        );
        assert_eq!(
            context.browser_remote_session_id.as_deref(),
            Some("remote-session-7")
        );
        assert_eq!(
            context.browser_trusted_window_label.as_deref(),
            Some("main-win")
        );
        assert_eq!(context.turn_id, call.request.route.turn_id);
        assert_eq!(context.tool_call_id, call.request.route.tool_call_id);
        assert_eq!(context.trace_id, call.request.route.trace_id);
    }
}

#[tokio::test]
async fn screenshot_tool_result_attaches_validated_image_block_to_anthropic_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let session_id = "ses-browser-screenshot";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_shot",
                "browser_screenshot",
                json!({"tabId": "tab-host-1"}),
            )],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["Captured."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let port = MockBrowserPort::new();
    agent.attach_browser_port(port.clone());

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Take a screenshot")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn succeeds with screenshot image block");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    let requests = server.finish().await;
    let mut found = None;
    for request in &requests {
        let Some(messages) = request.body["messages"].as_array() else {
            continue;
        };
        for message in messages {
            let Some(blocks) = message["content"].as_array() else {
                continue;
            };
            for block in blocks {
                if block["type"] == json!("tool_result")
                    && block["tool_use_id"] == json!("toolu_shot")
                {
                    found = Some(block.clone());
                }
            }
        }
    }
    let block = found.expect("follow-up Anthropic request must include the screenshot tool_result");
    let content = block["content"]
        .as_array()
        .unwrap_or_else(|| panic!("screenshot tool_result content must be an array: {block}"));
    assert_eq!(content.len(), 2, "text summary + image block: {content:?}");
    assert_eq!(content[0]["type"], "text", "{content:?}");
    let summary = content[0]["text"].as_str().expect("text summary");
    assert!(summary.contains("\"imageIncluded\":true"), "{summary}");
    assert!(
        !summary.contains("QUJDRA=="),
        "metadata text must not embed image bytes: {summary}"
    );
    assert_eq!(content[1]["type"], "image", "{content:?}");
    assert_eq!(content[1]["source"]["type"], "base64", "{content:?}");
    assert_eq!(
        content[1]["source"]["media_type"], "image/png",
        "{content:?}"
    );
    assert_eq!(content[1]["source"]["data"], "QUJDRA==", "{content:?}");

    let calls = port.calls();
    assert_eq!(calls.len(), 1, "screenshot must run exactly once");
    assert!(
        matches!(
            calls[0].request.action,
            BrowserToolAction::Screenshot {
                tab_id: Some(ref tab_id),
                clip: None,
                full_page: false,
            } if tab_id == "tab-host-1"
        ),
        "unexpected screenshot action: {:?}",
        calls[0].request.action
    );
    assert_eq!(calls[0].request.route.tool_call_id, "toolu_shot");
}

#[tokio::test]
async fn runtime_trusted_window_label_is_default_and_blank_values_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let session_id = "ses-browser-label-default";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_tabs_1",
                "browser_tabs",
                json!({}),
            )],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["ok"], 10, 4)),
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_tabs_2",
                "browser_tabs",
                json!({}),
            )],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["ok"], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    // Invalid labels are ignored; the first valid label wins.
    agent.set_browser_trusted_window_label("   ");
    agent.set_browser_trusted_window_label("\u{7}");
    assert_eq!(agent.browser_trusted_window_label(), None);
    agent.set_browser_trusted_window_label("  main  ");
    agent.set_browser_trusted_window_label("other-window");
    assert_eq!(agent.browser_trusted_window_label(), Some("main"));

    let port = MockBrowserPort::new();
    agent.attach_browser_port(port.clone());
    // Duplicate attach keeps the first port (second mock never receives calls).
    let second_port = MockBrowserPort::new();
    agent.attach_browser_port(second_port.clone());
    assert!(Arc::ptr_eq(
        agent.browser_port().expect("browser port attached"),
        &(port.clone() as Arc<dyn BrowserToolPort>)
    ));

    // Turn 1: no per-turn label/remote -> runtime window default, local remote.
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "list tabs")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("first turn");
    // Turn 2: blank per-turn values normalize to None; label falls back to the
    // runtime default and a blank remote session stays local (`None`).
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "list tabs again")
                .with_browser_remote_session_id("   ")
                .with_browser_trusted_window_label("   ")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("second turn");
    let _requests = server.finish().await;

    let calls = port.calls();
    assert_eq!(calls.len(), 2);
    assert!(second_port.calls().is_empty());
    let workspace_text = workspace.to_string_lossy().into_owned();
    for call in &calls {
        let route = &call.request.route;
        assert_eq!(route.session_id, session_id);
        assert_eq!(
            route.workspace_key.as_deref(),
            Some(workspace_text.as_str())
        );
        assert_eq!(route.remote_session_id, None);
        assert_eq!(route.trusted_window_label.as_deref(), Some("main"));
        assert_eq!(call.context.browser_remote_session_id, None);
        assert_eq!(
            call.context.browser_trusted_window_label.as_deref(),
            Some("main")
        );
    }
}

// ---------------------------------------------------------------------------
// Route isolation across sequential and concurrent sessions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sequential_sessions_keep_browser_routes_isolated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace_a = dir.path().join("workspace-a");
    let workspace_b = dir.path().join("workspace-b");
    std::fs::create_dir_all(&workspace_a).expect("workspace a");
    std::fs::create_dir_all(&workspace_b).expect("workspace b");
    let session_a = "ses-browser-seq-a";
    let session_b = "ses-browser-seq-b";
    let server_a = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new("toolu_a", "browser_tabs", json!({}))],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["a"], 10, 4)),
    ])
    .await;
    let server_b = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new("toolu_b", "browser_tabs", json!({}))],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["b"], 10, 4)),
    ])
    .await;
    let resolver = Arc::new(SessionRoutingResolver {
        by_session: HashMap::from([
            (session_a.to_string(), static_resolver(&server_a, session_a)),
            (session_b.to_string(), static_resolver(&server_b, session_b)),
        ]),
    });
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        resolver,
        broker.broker_trait(),
    );
    let port = MockBrowserPort::new();
    agent.attach_browser_port(port.clone());

    agent
        .run_turn(
            AgentTurnRequest::new(workspace_a.clone(), session_a, "list a")
                .with_workspace_identity("ws-a")
                .with_browser_remote_session_id("remote-a")
                .with_browser_trusted_window_label("win-a")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn a");
    agent
        .run_turn(
            AgentTurnRequest::new(workspace_b.clone(), session_b, "list b")
                .with_workspace_identity("ws-b")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn b");
    let _ = server_a.finish().await;
    let _ = server_b.finish().await;

    let calls = port.calls();
    assert_eq!(calls.len(), 2);
    let route_a = &calls[0].request.route;
    assert_eq!(route_a.session_id, session_a);
    assert_eq!(route_a.workspace_key.as_deref(), Some("ws-a"));
    assert_eq!(route_a.remote_session_id.as_deref(), Some("remote-a"));
    assert_eq!(route_a.trusted_window_label.as_deref(), Some("win-a"));
    assert_eq!(
        calls[0].context.browser_workspace_key.as_deref(),
        Some("ws-a")
    );

    let route_b = &calls[1].request.route;
    assert_eq!(route_b.session_id, session_b);
    assert_eq!(route_b.workspace_key.as_deref(), Some("ws-b"));
    assert_eq!(route_b.remote_session_id, None);
    assert_eq!(route_b.trusted_window_label, None);
    assert_eq!(
        calls[1].context.browser_workspace_key.as_deref(),
        Some("ws-b")
    );
    assert_eq!(calls[1].context.browser_remote_session_id, None);
    assert_eq!(calls[1].context.browser_trusted_window_label, None);
}

#[tokio::test]
async fn concurrent_sessions_keep_browser_routes_isolated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace_a = dir.path().join("workspace-a");
    let workspace_b = dir.path().join("workspace-b");
    std::fs::create_dir_all(&workspace_a).expect("workspace a");
    std::fs::create_dir_all(&workspace_b).expect("workspace b");
    let session_a = "ses-browser-conc-a";
    let session_b = "ses-browser-conc-b";

    let server_a = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_conc_a",
                "browser_tabs",
                json!({}),
            )],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["a"], 10, 4)),
    ])
    .await;
    let server_b = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_conc_b",
                "browser_tabs",
                json!({}),
            )],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["b"], 10, 4)),
    ])
    .await;
    let resolver = Arc::new(SessionRoutingResolver {
        by_session: HashMap::from([
            (session_a.to_string(), static_resolver(&server_a, session_a)),
            (session_b.to_string(), static_resolver(&server_b, session_b)),
        ]),
    });
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        resolver,
        broker.broker_trait(),
    );
    // Barrier forces both port executions to be in flight at the same time.
    let port = MockBrowserPort::with_barrier(Some(Arc::new(tokio::sync::Barrier::new(2))));
    agent.attach_browser_port(port.clone());

    let req_a = AgentTurnRequest::new(workspace_a.clone(), session_a, "list a")
        .with_workspace_identity("ws-conc-a")
        .with_browser_remote_session_id("remote-conc-a")
        .with_browser_trusted_window_label("win-conc-a")
        .with_model(TEST_PROVIDER, TEST_MODEL);
    let req_b = AgentTurnRequest::new(workspace_b.clone(), session_b, "list b")
        .with_workspace_identity("ws-conc-b")
        .with_browser_trusted_window_label("win-conc-b")
        .with_model(TEST_PROVIDER, TEST_MODEL);
    let (result_a, result_b) = tokio::join!(agent.run_turn(req_a), agent.run_turn(req_b));
    let result_a = result_a.expect("concurrent turn a");
    let result_b = result_b.expect("concurrent turn b");
    assert_eq!(result_a.outcome.result_type, TurnResultType::Success);
    assert_eq!(result_b.outcome.result_type, TurnResultType::Success);
    let _ = server_a.finish().await;
    let _ = server_b.finish().await;

    let calls = port.calls();
    assert_eq!(calls.len(), 2);
    let mut by_session = HashMap::new();
    for call in calls {
        by_session.insert(call.request.route.session_id.clone(), call);
    }
    let call_a = by_session.get(session_a).expect("call for session a");
    assert_eq!(
        call_a.request.route.workspace_key.as_deref(),
        Some("ws-conc-a")
    );
    assert_eq!(
        call_a.request.route.remote_session_id.as_deref(),
        Some("remote-conc-a")
    );
    assert_eq!(
        call_a.request.route.trusted_window_label.as_deref(),
        Some("win-conc-a")
    );
    assert_eq!(call_a.request.route.tool_call_id, "toolu_conc_a");
    assert_eq!(call_a.context.session_id, session_a);
    assert_eq!(
        call_a.context.browser_workspace_key.as_deref(),
        Some("ws-conc-a")
    );
    assert_eq!(
        call_a.context.browser_remote_session_id.as_deref(),
        Some("remote-conc-a")
    );
    assert_eq!(
        call_a.context.browser_trusted_window_label.as_deref(),
        Some("win-conc-a")
    );

    let call_b = by_session.get(session_b).expect("call for session b");
    assert_eq!(
        call_b.request.route.workspace_key.as_deref(),
        Some("ws-conc-b")
    );
    assert_eq!(call_b.request.route.remote_session_id, None);
    assert_eq!(
        call_b.request.route.trusted_window_label.as_deref(),
        Some("win-conc-b")
    );
    assert_eq!(call_b.request.route.tool_call_id, "toolu_conc_b");
    assert_eq!(call_b.context.session_id, session_b);
    assert_eq!(
        call_b.context.browser_workspace_key.as_deref(),
        Some("ws-conc-b")
    );
    assert_eq!(call_b.context.browser_remote_session_id, None);
    assert_eq!(
        call_b.context.browser_trusted_window_label.as_deref(),
        Some("win-conc-b")
    );
}
