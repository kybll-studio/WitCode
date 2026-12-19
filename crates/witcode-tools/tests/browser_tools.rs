//! G8 Q5-1a agent browser tool tests (no GUI/browser required).

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use witcode_tools::tool::cancel::CancelToken;
use witcode_tools::tool::context::{ToolRuntimeContext, ToolValidationContext};
use witcode_tools::tool::executor::ToolModelContentBlock;
use witcode_tools::tool::handlers::browser::{
    format_browser_model_content, format_browser_snapshot_model_content,
    format_browser_tabs_model_content, BROWSER_BACK_TOOL_NAME, BROWSER_CLOSE_TOOL_NAME,
    BROWSER_FORWARD_TOOL_NAME, BROWSER_NAVIGATE_TOOL_NAME, BROWSER_OPEN_TOOL_NAME,
    BROWSER_RELOAD_TOOL_NAME, BROWSER_SCREENSHOT_TOOL_NAME, BROWSER_SNAPSHOT_TOOL_NAME,
    BROWSER_TABS_TOOL_NAME, DEFAULT_SNAPSHOT_MAX_ELEMENTS, DEFAULT_SNAPSHOT_MAX_TEXT_CHARS,
    MAX_BROWSER_CLOSE_OUTPUT_BYTES, MAX_BROWSER_SMALL_OUTPUT_BYTES, MAX_BROWSER_URL_CHARS,
    MAX_SCREENSHOT_BYTES, MAX_SCREENSHOT_MODEL_BASE64_CHARS, MAX_SNAPSHOT_MAX_TEXT_CHARS,
    MAX_SNAPSHOT_OUTPUT_BYTES, MAX_TABS_OUTPUT_BYTES, MAX_TAB_TITLE_CHARS, MAX_TAB_URL_CHARS,
};
use witcode_tools::tool::schema::validate_json_schema_value;
use witcode_tools::*;

struct MockBrowserPort {
    requests: Mutex<Vec<BrowserToolRequest>>,
    response: Mutex<Option<Result<BrowserToolResponse, BrowserToolError>>>,
}

impl MockBrowserPort {
    fn ok(response: BrowserToolResponse) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            response: Mutex::new(Some(Ok(response))),
        })
    }

    fn err(error: BrowserToolError) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            response: Mutex::new(Some(Err(error))),
        })
    }

    fn requests(&self) -> Vec<BrowserToolRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[async_trait]
impl BrowserToolPort for MockBrowserPort {
    async fn execute(
        &self,
        request: BrowserToolRequest,
        _context: &ToolContext,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request);
        self.response
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| {
                Err(BrowserToolError::new(
                    "unsupported",
                    "mock response not set",
                ))
            })
    }
}

fn spec_for(name: &str) -> ToolSpec {
    match name {
        BROWSER_TABS_TOOL_NAME => create_browser_tabs_tool_spec(),
        BROWSER_OPEN_TOOL_NAME => create_browser_open_tool_spec(),
        BROWSER_NAVIGATE_TOOL_NAME => create_browser_navigate_tool_spec(),
        BROWSER_BACK_TOOL_NAME => create_browser_back_tool_spec(),
        BROWSER_FORWARD_TOOL_NAME => create_browser_forward_tool_spec(),
        BROWSER_RELOAD_TOOL_NAME => create_browser_reload_tool_spec(),
        BROWSER_SNAPSHOT_TOOL_NAME => create_browser_snapshot_tool_spec(),
        BROWSER_SCREENSHOT_TOOL_NAME => create_browser_screenshot_tool_spec(),
        BROWSER_CLOSE_TOOL_NAME => create_browser_close_tool_spec(),
        other => panic!("unknown browser tool {other}"),
    }
}

fn base_context() -> ToolContext {
    let dir = PathBuf::from("browser-workspace");
    let mut ctx = ToolContext::new(dir.clone(), dir, "session-browser")
        .with_browser_route("workspace-key-1", Some("remote-session-1".to_string()))
        .with_browser_trusted_window_label("main");
    ctx.tool_call_id = "call-browser-1".to_string();
    ctx.turn_id = Some("turn-1".to_string());
    ctx
}

fn with_port(ctx: ToolContext, port: Arc<dyn BrowserToolPort>) -> ToolContext {
    ctx.with_ports(ToolPorts {
        browser: Some(port),
        ..ToolPorts::default()
    })
}

fn page_state(url: &str) -> BrowserPageState {
    BrowserPageState {
        url: url.to_string(),
        title: "Example".to_string(),
        loading: false,
        residency: Some("liveVisible".to_string()),
        can_go_back: Some(true),
        can_go_forward: Some(false),
    }
}

fn nav_result(tab_id: &str, status: Option<BrowserNavigationStatus>) -> BrowserNavigationResult {
    BrowserNavigationResult {
        tab_id: tab_id.to_string(),
        state: page_state("https://example.com/"),
        navigation: status,
        visible: None,
    }
}

fn error_core(error: ToolError) -> CoreError {
    match error {
        ToolError::Core(core) => core,
        other => panic!("expected ToolError::Core, got {other:?}"),
    }
}

fn base_context_without_browser_route() -> ToolContext {
    let dir = PathBuf::from("browser-workspace");
    let mut ctx = ToolContext::new(dir.clone(), dir, "session-browser");
    ctx.tool_call_id = "call-browser-1".to_string();
    ctx.turn_id = Some("turn-1".to_string());
    ctx
}

async fn assert_invalid_response(name: &str, input: Value, response: BrowserToolResponse) {
    let port = MockBrowserPort::ok(response);
    let ctx = with_port(base_context(), port.clone());
    let error = spec_for(name)
        .handler
        .handle(input, &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    assert_eq!(
        core.code.as_deref(),
        Some("browser_invalid_response"),
        "{name}: {core:?}"
    );
    assert_eq!(port.requests().len(), 1, "{name}");
}

fn assert_valid(spec: &ToolSpec, input: Value) {
    let schema = validate_json_schema_value(&input, Some(&spec.input_schema));
    assert!(
        schema.valid,
        "{} schema rejected {input}: {:?}",
        spec.metadata.name, schema.errors
    );
    if let Err(failure) = spec.validate_input(&input, &ToolValidationContext::default()) {
        panic!(
            "{} validate_input rejected {input}: {}",
            spec.metadata.name, failure.message
        );
    }
}

fn assert_invalid(spec: &ToolSpec, input: Value) {
    let failure = spec
        .validate_input(&input, &ToolValidationContext::default())
        .expect_err(&format!(
            "{} validate_input must reject {input}",
            spec.metadata.name
        ));
    assert!(!failure.message.is_empty());
}

#[test]
fn browser_tool_specs_expose_expected_metadata_and_permissions() {
    let names = [
        BROWSER_TABS_TOOL_NAME,
        BROWSER_SNAPSHOT_TOOL_NAME,
        BROWSER_OPEN_TOOL_NAME,
        BROWSER_NAVIGATE_TOOL_NAME,
        BROWSER_BACK_TOOL_NAME,
        BROWSER_FORWARD_TOOL_NAME,
        BROWSER_RELOAD_TOOL_NAME,
        BROWSER_SCREENSHOT_TOOL_NAME,
        BROWSER_CLOSE_TOOL_NAME,
    ];
    let mut unique: Vec<&str> = names.to_vec();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "browser tool names are unique");

    let tabs = spec_for(BROWSER_TABS_TOOL_NAME);
    assert_eq!(tabs.metadata.name, BROWSER_TABS_TOOL_NAME);
    assert!(tabs.metadata.read_only);
    assert!(!tabs.metadata.destructive);
    assert!(tabs.metadata.concurrent_safe);
    assert_eq!(tabs.metadata.side_effect_scope, SideEffectScope::None);
    assert_eq!(tabs.metadata.risk_level, RiskLevel::Low);
    assert!(!tabs.metadata.needs_approval);
    assert_eq!(tabs.metadata.allowed_in_plan_mode, Some(true));
    assert_eq!(tabs.metadata.requires_user_interaction, Some(false));
    assert_eq!(tabs.metadata.timeout_ms, Some(10_000));
    assert_eq!(tabs.metadata.max_output_bytes, Some(MAX_TABS_OUTPUT_BYTES));
    let permission = tabs.permission.as_ref().expect("tabs permission");
    assert_eq!(permission.permission, "browser.tabs");
    assert_eq!(permission.risk_level, RiskLevel::Low);
    assert_eq!(permission.side_effect_scope, SideEffectScope::None);
    assert!(!permission.needs_approval);
    assert_eq!(permission.always_ask, None);

    let snapshot = spec_for(BROWSER_SNAPSHOT_TOOL_NAME);
    assert!(snapshot.metadata.read_only);
    assert!(!snapshot.metadata.destructive);
    assert!(snapshot.metadata.concurrent_safe);
    assert_eq!(snapshot.metadata.side_effect_scope, SideEffectScope::None);
    assert_eq!(snapshot.metadata.risk_level, RiskLevel::Low);
    assert!(!snapshot.metadata.needs_approval);
    assert_eq!(snapshot.metadata.allowed_in_plan_mode, Some(true));
    assert_eq!(snapshot.metadata.timeout_ms, Some(10_000));
    assert_eq!(
        snapshot.metadata.max_output_bytes,
        Some(MAX_SNAPSHOT_OUTPUT_BYTES)
    );
    let permission = snapshot.permission.as_ref().expect("snapshot permission");
    assert_eq!(permission.permission, "browser.snapshot");
    assert_eq!(permission.always_ask, None);

    let screenshot = spec_for(BROWSER_SCREENSHOT_TOOL_NAME);
    assert!(screenshot.metadata.read_only);
    assert!(!screenshot.metadata.destructive);
    assert!(!screenshot.metadata.concurrent_safe);
    assert_eq!(
        screenshot.metadata.side_effect_scope,
        SideEffectScope::UserInteraction
    );
    assert_eq!(screenshot.metadata.risk_level, RiskLevel::Medium);
    assert!(screenshot.metadata.needs_approval);
    assert_eq!(screenshot.metadata.allowed_in_plan_mode, Some(false));
    assert_eq!(screenshot.metadata.requires_user_interaction, Some(true));
    assert_eq!(screenshot.metadata.timeout_ms, Some(20_000));
    let permission = screenshot
        .permission
        .as_ref()
        .expect("screenshot permission");
    assert_eq!(permission.permission, "browser.screenshot");
    assert_eq!(
        permission.side_effect_scope,
        SideEffectScope::UserInteraction
    );
    assert_eq!(permission.risk_level, RiskLevel::Medium);
    assert!(permission.needs_approval);
    assert_eq!(permission.always_ask, Some(true));

    for (name, permission_name) in [
        (BROWSER_OPEN_TOOL_NAME, "browser.open"),
        (BROWSER_NAVIGATE_TOOL_NAME, "browser.navigate"),
        (BROWSER_BACK_TOOL_NAME, "browser.back"),
        (BROWSER_FORWARD_TOOL_NAME, "browser.forward"),
        (BROWSER_RELOAD_TOOL_NAME, "browser.reload"),
    ] {
        let spec = spec_for(name);
        assert!(!spec.metadata.read_only, "{name}");
        assert!(spec.metadata.destructive, "{name}");
        assert!(!spec.metadata.concurrent_safe, "{name}");
        assert_eq!(
            spec.metadata.side_effect_scope,
            SideEffectScope::Network,
            "{name}"
        );
        assert_eq!(spec.metadata.risk_level, RiskLevel::Medium, "{name}");
        assert!(spec.metadata.needs_approval, "{name}");
        assert_eq!(spec.metadata.allowed_in_plan_mode, Some(false), "{name}");
        assert_eq!(spec.metadata.timeout_ms, Some(20_000), "{name}");
        assert_eq!(
            spec.metadata.max_output_bytes,
            Some(MAX_BROWSER_SMALL_OUTPUT_BYTES),
            "{name}"
        );
        let permission = spec.permission.as_ref().expect("navigation permission");
        assert_eq!(permission.permission, permission_name, "{name}");
        assert_eq!(permission.risk_level, RiskLevel::Medium, "{name}");
        assert_eq!(
            permission.side_effect_scope,
            SideEffectScope::Network,
            "{name}"
        );
        assert!(permission.needs_approval, "{name}");
        assert_eq!(permission.always_ask, None, "{name}");
    }

    let close = spec_for(BROWSER_CLOSE_TOOL_NAME);
    assert!(!close.metadata.read_only);
    assert!(close.metadata.destructive);
    assert!(!close.metadata.concurrent_safe);
    assert_eq!(close.metadata.side_effect_scope, SideEffectScope::Session);
    assert_eq!(close.metadata.risk_level, RiskLevel::Medium);
    assert!(close.metadata.needs_approval);
    assert_eq!(close.metadata.allowed_in_plan_mode, Some(false));
    assert_eq!(close.metadata.timeout_ms, Some(10_000));
    assert_eq!(
        close.metadata.max_output_bytes,
        Some(MAX_BROWSER_CLOSE_OUTPUT_BYTES)
    );
    let permission = close.permission.as_ref().expect("close permission");
    assert_eq!(permission.permission, "browser.close");
    assert_eq!(permission.side_effect_scope, SideEffectScope::Session);
    assert!(permission.needs_approval);
    assert_eq!(permission.always_ask, None);

    for name in names {
        let spec = spec_for(name);
        assert_ne!(spec.metadata.provider_visible, Some(false), "{name}");
        assert_eq!(spec.input_schema["type"], "object", "{name}");
        assert_eq!(spec.input_schema["additionalProperties"], false, "{name}");
        assert!(spec.validate_input.is_some(), "{name}");
        assert!(spec.format_model_content.is_some(), "{name}");
        let capability = spec.permission_capability(&json!({}), &ToolRuntimeContext::default());
        assert_eq!(
            capability.read_only,
            Some(spec.metadata.read_only),
            "{name}"
        );
        assert_eq!(
            capability.destructive,
            Some(spec.metadata.destructive),
            "{name}"
        );
        assert_eq!(
            capability.side_effect_scope,
            Some(spec.metadata.side_effect_scope),
            "{name}"
        );
        assert_eq!(
            capability.needs_approval,
            Some(spec.metadata.needs_approval),
            "{name}"
        );
    }
}

#[test]
fn browser_input_validation_accepts_and_rejects_by_tool() {
    let tabs = spec_for(BROWSER_TABS_TOOL_NAME);
    for valid in [
        json!({}),
        json!({"action": "list"}),
        json!({"action": "state"}),
        json!({"action": "state", "tabId": "tab-1"}),
    ] {
        assert_valid(&tabs, valid);
    }
    let long_tab_id = "t".repeat(257);
    for invalid in [
        json!({"action": "bogus"}),
        json!({"action": 1}),
        json!({"action": "list", "tabId": "tab-1"}),
        json!({"action": "state", "tabId": ""}),
        json!({"action": "state", "tabId": "   "}),
        json!({"action": "state", "tabId": "tab\n1"}),
        json!({"action": "state", "tabId": long_tab_id}),
        json!({"action": "state", "workspaceKey": "w"}),
        json!({"sessionId": "other"}),
    ] {
        assert_invalid(&tabs, invalid);
    }

    let open = spec_for(BROWSER_OPEN_TOOL_NAME);
    for valid in [
        json!({"url": "https://example.com/path"}),
        json!({"url": "http://example.com:8080/a?b=c", "activate": true}),
        json!({"url": "about:blank"}),
        json!({"url": "  https://example.com/x  "}),
    ] {
        assert_valid(&open, valid);
    }
    let long_url = format!("https://example.com/{}", "a".repeat(MAX_BROWSER_URL_CHARS));
    for invalid in [
        json!({}),
        json!({"url": ""}),
        json!({"url": "   "}),
        json!({"url": 42}),
        json!({"url": "not a url"}),
        json!({"url": "file:///etc/passwd"}),
        json!({"url": "javascript:alert(1)"}),
        json!({"url": "data:text/html,hi"}),
        json!({"url": "ftp://example.com/x"}),
        json!({"url": "witcode-html://preview/index.html"}),
        json!({"url": "https://user:secret@example.com/"}),
        json!({"url": "https://user@example.com/"}),
        json!({"url": "https://example.com/\u{0007}"}),
        json!({"url": format!("https://example.com/{}", "😀".repeat(1500))}),
        json!({"url": "https://example.com", "activate": "yes"}),
        json!({"url": "https://example.com", "workspaceKey": "w"}),
        json!({"url": "https://example.com", "browserId": "b"}),
        json!({"url": long_url}),
    ] {
        let failure = open
            .validate_input(&invalid, &ToolValidationContext::default())
            .expect_err("open must reject blocked input");
        if invalid["url"] == "https://user:secret@example.com/" {
            assert!(!failure.message.contains("secret"));
        }
    }

    let navigate = spec_for(BROWSER_NAVIGATE_TOOL_NAME);
    assert_valid(
        &navigate,
        json!({"url": "https://example.com", "tabId": "tab-1", "activate": true}),
    );
    assert_valid(&navigate, json!({"url": "https://example.com"}));
    for invalid in [
        json!({"tabId": "tab-1"}),
        json!({"url": "https://example.com", "tabId": ""}),
        json!({"url": "file:///c:/secret"}),
        json!({"url": "https://example.com", "scale": 2}),
    ] {
        assert_invalid(&navigate, invalid);
    }

    for name in [
        BROWSER_BACK_TOOL_NAME,
        BROWSER_FORWARD_TOOL_NAME,
        BROWSER_RELOAD_TOOL_NAME,
    ] {
        let spec = spec_for(name);
        assert_valid(&spec, json!({}));
        assert_valid(&spec, json!({"tabId": "tab-1"}));
        assert_invalid(&spec, json!({"tabId": ""}));
        assert_invalid(&spec, json!({"url": "https://example.com"}));
        assert_invalid(&spec, json!({"activate": true}));
    }

    let snapshot = spec_for(BROWSER_SNAPSHOT_TOOL_NAME);
    for valid in [
        json!({}),
        json!({"tabId": "tab-1"}),
        json!({"maxElements": 1}),
        json!({"maxElements": 500}),
        json!({"includeText": false}),
        json!({"maxTextChars": 16384}),
        json!({"tabId": "tab-1", "maxElements": 50, "includeText": true, "maxTextChars": 100}),
    ] {
        assert_valid(&snapshot, valid);
    }
    for invalid in [
        json!({"maxElements": 0}),
        json!({"maxElements": 501}),
        json!({"maxElements": 1.5}),
        json!({"maxElements": "10"}),
        json!({"maxTextChars": 0}),
        json!({"maxTextChars": 16385}),
        json!({"includeText": "yes"}),
        json!({"tabId": ""}),
        json!({"extra": false}),
    ] {
        assert_invalid(&snapshot, invalid);
    }

    let screenshot = spec_for(BROWSER_SCREENSHOT_TOOL_NAME);
    for valid in [
        json!({}),
        json!({"tabId": "tab-1"}),
        json!({"clip": {"x": 0, "y": 0, "width": 100, "height": 50}}),
        json!({"clip": {"x": 1.5, "y": 2.5, "width": 10.5, "height": 20}, "fullPage": false}),
        json!({"fullPage": true}),
    ] {
        assert_valid(&screenshot, valid);
    }
    for invalid in [
        json!({"clip": {"x": 0, "y": 0, "width": 100, "height": 50}, "fullPage": true}),
        json!({"clip": {"x": 0, "y": 0, "width": 100}}),
        json!({"clip": {"x": -1, "y": 0, "width": 100, "height": 50}}),
        json!({"clip": {"x": 0, "y": 0, "width": 0, "height": 50}}),
        json!({"clip": {"x": 0, "y": 0, "width": 100, "height": -5}}),
        json!({"clip": {"x": 0, "y": 0, "width": 100, "height": 50, "scale": 2}}),
        json!({"clip": {"x": 0, "y": 0, "width": 8000, "height": 50}}),
        json!({"clip": {"x": 1e308, "y": 0, "width": 10, "height": 10}}),
        json!({"clip": {"x": 0, "y": 1e308, "width": 10, "height": 10}}),
        json!({"clip": {"x": 7681, "y": 0, "width": 10, "height": 10}}),
        json!({"clip": "rect"}),
        json!({"tabId": ""}),
        json!({"activate": true}),
    ] {
        assert_invalid(&screenshot, invalid);
    }

    let close = spec_for(BROWSER_CLOSE_TOOL_NAME);
    assert_valid(&close, json!({"tabId": "tab-1"}));
    for invalid in [
        json!({}),
        json!({"tabId": ""}),
        json!({"tabId": 7}),
        json!({"tabId": "tab-1", "force": true}),
    ] {
        assert_invalid(&close, invalid);
    }
}

#[tokio::test]
async fn browser_tools_fail_closed_without_port() {
    let cases: [(&str, Value); 9] = [
        (BROWSER_TABS_TOOL_NAME, json!({})),
        (
            BROWSER_OPEN_TOOL_NAME,
            json!({"url": "https://example.com"}),
        ),
        (
            BROWSER_NAVIGATE_TOOL_NAME,
            json!({"url": "https://example.com", "tabId": "tab-1"}),
        ),
        (BROWSER_BACK_TOOL_NAME, json!({"tabId": "tab-1"})),
        (BROWSER_FORWARD_TOOL_NAME, json!({})),
        (BROWSER_RELOAD_TOOL_NAME, json!({})),
        (BROWSER_SNAPSHOT_TOOL_NAME, json!({})),
        (BROWSER_SCREENSHOT_TOOL_NAME, json!({})),
        (BROWSER_CLOSE_TOOL_NAME, json!({"tabId": "tab-1"})),
    ];
    let ctx = base_context();
    assert!(ctx.ports.browser.is_none());
    for (name, input) in cases {
        let spec = spec_for(name);
        let error = spec
            .handler
            .handle(input, &ctx)
            .await
            .expect_err("missing browser port must fail closed");
        let core = error_core(error);
        assert_eq!(core.error_type, CoreErrorType::ConfigurationError, "{name}");
        assert_eq!(
            core.code.as_deref(),
            Some("browser_not_available"),
            "{name}"
        );
        assert!(!core.recoverable, "{name}");
        assert!(core.message.contains("browser_not_available"), "{name}");
        let code = core
            .context
            .as_ref()
            .and_then(|c| c.pointer("/browserToolError/code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("browser_not_available"), "{name}");
    }
}

#[tokio::test]
async fn browser_requests_pass_through_with_host_route_context() {
    // browser_tabs list
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult {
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
        tab_id: None,
        state: None,
    }));
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["ok"], true);
    assert_eq!(output["activeTabId"], "tab-1");
    assert_eq!(output["tabs"][0]["tabId"], "tab-1");
    assert_eq!(output["tabs"][0]["residency"], "liveVisible");
    assert!(output.get("state").is_none());
    let requests = port.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].action,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::List,
            tab_id: None
        }
    );
    let route = &requests[0].route;
    assert_eq!(route.session_id, "session-browser");
    assert_eq!(route.workspace_root, "browser-workspace");
    assert_eq!(route.workspace_key.as_deref(), Some("workspace-key-1"));
    assert_eq!(route.remote_session_id.as_deref(), Some("remote-session-1"));
    assert_eq!(route.trusted_window_label.as_deref(), Some("main"));
    assert_eq!(route.tool_call_id, "call-browser-1");
    assert_eq!(route.trace_id, "trace_test");
    assert_eq!(route.turn_id.as_deref(), Some("turn-1"));

    // browser_tabs state
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult {
        tabs: vec![],
        active_tab_id: Some("tab-1".to_string()),
        tab_id: Some("tab-1".to_string()),
        state: Some(page_state("https://example.com/state")),
    }));
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({"action": "state", "tabId": "tab-1"}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["tabId"], "tab-1");
    assert_eq!(output["state"]["url"], "https://example.com/state");
    assert_eq!(output["state"]["loading"], false);
    assert_eq!(output["state"]["canGoBack"], true);
    assert_eq!(
        port.requests()[0].action,
        BrowserToolAction::Tabs {
            action: BrowserTabsAction::State,
            tab_id: Some("tab-1".to_string())
        }
    );

    // browser_open
    let port = MockBrowserPort::ok(BrowserToolResponse::Open(BrowserNavigationResult {
        tab_id: "tab-new".to_string(),
        state: page_state("https://example.com/"),
        navigation: Some(BrowserNavigationStatus::Completed),
        visible: Some(true),
    }));
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_OPEN_TOOL_NAME)
        .handler
        .handle(
            json!({"url": "  https://example.com/  ", "activate": true}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(output["ok"], true);
    assert_eq!(output["tabId"], "tab-new");
    assert_eq!(output["state"]["residency"], "liveVisible");
    assert_eq!(output["visible"], true);
    assert_eq!(output["navigation"]["status"], "completed");
    assert_eq!(
        port.requests()[0].action,
        BrowserToolAction::Open {
            url: "https://example.com/".to_string(),
            activate: true
        }
    );

    // browser_navigate
    let port = MockBrowserPort::ok(BrowserToolResponse::Navigate(nav_result(
        "tab-2",
        Some(BrowserNavigationStatus::Completed),
    )));
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_NAVIGATE_TOOL_NAME)
        .handler
        .handle(
            json!({"url": "about:blank", "tabId": "tab-2", "activate": false}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(output["navigation"]["status"], "completed");
    assert_eq!(
        port.requests()[0].action,
        BrowserToolAction::Navigate {
            tab_id: Some("tab-2".to_string()),
            url: "about:blank".to_string(),
            activate: false
        }
    );

    // browser_back / forward / reload
    for (name, expected, response) in [
        (
            BROWSER_BACK_TOOL_NAME,
            BrowserToolAction::Back {
                tab_id: Some("tab-3".to_string()),
            },
            BrowserToolResponse::Back(nav_result(
                "tab-3",
                Some(BrowserNavigationStatus::Completed),
            )),
        ),
        (
            BROWSER_FORWARD_TOOL_NAME,
            BrowserToolAction::Forward {
                tab_id: Some("tab-3".to_string()),
            },
            BrowserToolResponse::Forward(nav_result(
                "tab-3",
                Some(BrowserNavigationStatus::Started),
            )),
        ),
        (
            BROWSER_RELOAD_TOOL_NAME,
            BrowserToolAction::Reload {
                tab_id: Some("tab-3".to_string()),
            },
            BrowserToolResponse::Reload(nav_result(
                "tab-3",
                Some(BrowserNavigationStatus::Timeout),
            )),
        ),
    ] {
        let port = MockBrowserPort::ok(response);
        let ctx = with_port(base_context(), port.clone());
        let output = spec_for(name)
            .handler
            .handle(json!({"tabId": "tab-3"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["tabId"], "tab-3", "{name}");
        assert!(output["navigation"]["status"].is_string(), "{name}");
        assert_eq!(port.requests()[0].action, expected, "{name}");
    }

    // browser_snapshot defaults and overrides
    let snapshot_response = || {
        BrowserToolResponse::Snapshot(BrowserSnapshotResult {
            tab_id: "tab-4".to_string(),
            snapshot_id: "snap-1".to_string(),
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
            text: "Hello page".to_string(),
            elements: vec![BrowserSnapshotElement {
                ref_id: "e1".to_string(),
                role: "button".to_string(),
                name: "Submit".to_string(),
                value: None,
                bounds: Some(BrowserRect {
                    x: 1.0,
                    y: 2.0,
                    width: 30.0,
                    height: 10.0,
                }),
                enabled: Some(true),
            }],
            truncated: false,
        })
    };
    let port = MockBrowserPort::ok(snapshot_response());
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["tabId"], "tab-4");
    assert_eq!(output["snapshotId"], "snap-1");
    assert_eq!(output["text"], "Hello page");
    assert_eq!(output["truncated"], false);
    assert_eq!(output["elements"][0]["ref"], "e1");
    assert_eq!(output["elements"][0]["bounds"]["x"], 1.0);
    assert_eq!(output["elements"][0]["enabled"], true);
    assert_eq!(
        port.requests()[0].action,
        BrowserToolAction::Snapshot {
            tab_id: None,
            max_elements: DEFAULT_SNAPSHOT_MAX_ELEMENTS,
            include_text: true,
            max_text_chars: DEFAULT_SNAPSHOT_MAX_TEXT_CHARS
        }
    );

    let port = MockBrowserPort::ok(snapshot_response());
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(
            json!({"tabId": "tab-4", "maxElements": 10, "includeText": false, "maxTextChars": 100}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(output.get("text").is_none());
    assert_eq!(
        port.requests()[0].action,
        BrowserToolAction::Snapshot {
            tab_id: Some("tab-4".to_string()),
            max_elements: 10,
            include_text: false,
            max_text_chars: 100
        }
    );

    // browser_screenshot
    let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
        tab_id: "tab-5".to_string(),
        mime_type: "image/png".to_string(),
        width: 800,
        height: 600,
        size: 1234,
        data_base64: Some("QUJDRA==".to_string()),
        image_ref: Some("shot-1".to_string()),
        truncated: None,
    }));
    let ctx = with_port(base_context(), port.clone());
    let host_output = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
        .handler
        .handle_with_content(
            json!({"tabId": "tab-5", "clip": {"x": 10, "y": 20, "width": 100, "height": 50}}),
            &ctx,
        )
        .await
        .unwrap();
    let output = &host_output.output;
    assert_eq!(output["ok"], true);
    assert_eq!(output["tabId"], "tab-5");
    assert_eq!(output["mimeType"], "image/png");
    assert_eq!(output["width"], 800);
    assert_eq!(output["height"], 600);
    assert_eq!(output["size"], 1234);
    assert_eq!(output["imageRef"], "shot-1");
    assert_eq!(output["clip"]["x"], 10.0);
    assert_eq!(output["imageIncluded"], true);
    assert!(output.get("dataBase64").is_none());
    assert!(output["note"]
        .as_str()
        .unwrap()
        .contains("image content block"));
    let formatted = format_browser_model_content(output);
    assert!(!formatted.contains("QUJDRA=="));
    assert_eq!(
        host_output.model_content_blocks,
        vec![
            ToolModelContentBlock::text(formatted),
            ToolModelContentBlock::image("image/png", "QUJDRA==", None),
        ]
    );
    assert_eq!(
        serde_json::to_value(&host_output.model_content_blocks[1]).unwrap(),
        json!({
            "type": "image",
            "mediaType": "image/png",
            "dataBase64": "QUJDRA=="
        })
    );
    assert_eq!(
        port.requests()[0].action,
        BrowserToolAction::Screenshot {
            tab_id: Some("tab-5".to_string()),
            clip: Some(BrowserScreenshotClip {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 50.0
            }),
            full_page: false
        }
    );

    // browser_close
    let port = MockBrowserPort::ok(BrowserToolResponse::Close(BrowserCloseResult {
        tab_id: "tab-6".to_string(),
        closed: true,
    }));
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_CLOSE_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-6"}), &ctx)
        .await
        .unwrap();
    assert_eq!(
        output,
        json!({"ok": true, "tabId": "tab-6", "closed": true})
    );
    assert_eq!(
        port.requests()[0].action,
        BrowserToolAction::Close {
            tab_id: "tab-6".to_string()
        }
    );
}

#[tokio::test]
async fn browser_snapshot_and_tabs_outputs_are_bounded_and_sanitized() {
    // Snapshot: oversized text, too many elements, control chars, password masking.
    let mut elements = vec![BrowserSnapshotElement {
        ref_id: "e0".to_string(),
        role: "password".to_string(),
        name: "Password".to_string(),
        value: Some("super-secret-password".to_string()),
        bounds: None,
        enabled: Some(true),
    }];
    for index in 1..300u32 {
        elements.push(BrowserSnapshotElement {
            ref_id: format!("e{index}"),
            role: "button".to_string(),
            name: "N".repeat(500),
            value: Some("V".repeat(500)),
            bounds: Some(BrowserRect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 20.0,
            }),
            enabled: Some(true),
        });
    }
    let port = MockBrowserPort::ok(BrowserToolResponse::Snapshot(BrowserSnapshotResult {
        tab_id: "tab-1".to_string(),
        snapshot_id: "snap-big".to_string(),
        url: "https://example.com/".to_string(),
        title: "Ti\ntle\u{0007}".to_string(),
        text: "a".repeat(50_000),
        elements,
        truncated: false,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["ok"], true);
    assert_eq!(output["truncated"], true);
    assert_eq!(output["title"], "Ti tle");
    let text = output["text"].as_str().expect("text");
    assert!(text.chars().count() <= MAX_SNAPSHOT_MAX_TEXT_CHARS as usize);
    let elements = output["elements"].as_array().expect("elements");
    assert!(elements.len() <= DEFAULT_SNAPSHOT_MAX_ELEMENTS as usize);
    assert_eq!(elements[0]["ref"], "e0");
    assert_eq!(elements[0]["role"], "password");
    assert!(
        elements[0].get("value").is_none(),
        "password value must be masked"
    );
    let formatted = format_browser_snapshot_model_content(&output);
    assert!(formatted.len() <= MAX_SNAPSHOT_OUTPUT_BYTES);
    assert!(!formatted.contains("super-secret-password"));
    let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON");
    assert_eq!(parsed["truncated"], true);
    assert!(!formatted.contains('\u{0007}'));

    // Snapshot custom bounds and includeText=false.
    let mut elements = Vec::new();
    for index in 0..10u32 {
        elements.push(BrowserSnapshotElement {
            ref_id: format!("e{index}"),
            role: "link".to_string(),
            name: format!("link-{index}"),
            value: None,
            bounds: None,
            enabled: None,
        });
    }
    let port = MockBrowserPort::ok(BrowserToolResponse::Snapshot(BrowserSnapshotResult {
        tab_id: "tab-1".to_string(),
        snapshot_id: "snap-small".to_string(),
        url: "https://example.com/".to_string(),
        title: "Example".to_string(),
        text: "x".repeat(100),
        elements,
        truncated: false,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(
            json!({"maxElements": 5, "includeText": false, "maxTextChars": 10}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(output.get("text").is_none());
    assert_eq!(output["truncated"], true);
    assert_eq!(output["elements"].as_array().unwrap().len(), 5);

    // Tabs: many rows with long titles/urls are capped to <= 8 KiB.
    let mut tabs = Vec::new();
    for index in 0..80u32 {
        tabs.push(BrowserTabSummary {
            tab_id: format!("tab-{index}"),
            title: "T".repeat(500),
            url: format!("https://example.com/{}", "u".repeat(1500)),
            loading: false,
            residency: Some("liveBackground".to_string()),
            selected: false,
            active: false,
        });
    }
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult {
        tabs,
        active_tab_id: Some("tab-0".to_string()),
        tab_id: None,
        state: None,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["truncated"], true);
    let formatted = format_browser_tabs_model_content(&output);
    assert!(formatted.len() <= MAX_TABS_OUTPUT_BYTES);
    let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON");
    let tabs = parsed["tabs"].as_array().expect("tabs");
    assert!(!tabs.is_empty());
    for tab in tabs {
        assert!(tab["title"].as_str().unwrap().chars().count() <= MAX_TAB_TITLE_CHARS);
        assert!(tab["url"].as_str().unwrap().chars().count() <= MAX_TAB_URL_CHARS);
    }

    // Generic fallback for an oversized non-snapshot payload.
    let oversized = json!({"ok": true, "blob": "x".repeat(20_000)});
    let formatted = format_browser_model_content(&oversized);
    assert!(formatted.len() <= MAX_BROWSER_SMALL_OUTPUT_BYTES);
    let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON fallback");
    assert_eq!(parsed["truncated"], true);
    assert_eq!(parsed["ok"], true);
}

#[tokio::test]
async fn browser_error_mapping_is_structured_and_safe() {
    let port = MockBrowserPort::err(
        BrowserToolError::new(
            "url_blocked",
            "navigation blocked for C:\\Users\\Alice\\secret\\page.html and /home/alice/.ssh/id_rsa",
        )
        .with_details(json!({
            "reason": "C:\\Users\\Alice\\secret\\page.html",
            "code": 7,
            "nested": {"a": 1},
            "bad key!": "drop me"
        }))
        .retryable(true),
    );
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_OPEN_TOOL_NAME)
        .handler
        .handle(json!({"url": "https://example.com"}), &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    assert_eq!(core.code.as_deref(), Some("url_blocked"));
    assert_eq!(core.error_type, CoreErrorType::ToolExecutionFailed);
    assert!(core.recoverable);
    assert!(core.retryable);
    assert!(core.message.starts_with("url_blocked:"));
    assert!(!core.message.contains("Alice"));
    assert!(!core.message.contains("secret"));
    assert!(!core.message.contains("id_rsa"));
    assert!(core.message.contains("<path>"));
    let details = core
        .context
        .as_ref()
        .and_then(|c| c.pointer("/browserToolError/details"))
        .expect("sanitized details");
    assert_eq!(details["reason"], "<path>");
    assert_eq!(details["code"], 7);
    assert!(details.get("nested").is_none());
    assert!(details.get("bad key!").is_none());

    // Invalid error code and empty message normalize safely.
    let port = MockBrowserPort::err(BrowserToolError::new("Bad Code/../x", ""));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_CLOSE_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-1"}), &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    assert_eq!(core.code.as_deref(), Some("browser_error"));
    assert!(core.message.starts_with("browser_error: "));
    assert!(core.message.contains("browser tool execution failed"));

    // Mismatched response variant fails closed.
    let port = MockBrowserPort::ok(BrowserToolResponse::Close(BrowserCloseResult {
        tab_id: "tab-1".to_string(),
        closed: true,
    }));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap_err();
    assert_eq!(
        error_core(error).code.as_deref(),
        Some("browser_invalid_response")
    );

    // Snapshot without snapshotId or navigation without status is invalid.
    let port = MockBrowserPort::ok(BrowserToolResponse::Snapshot(BrowserSnapshotResult {
        tab_id: "tab-1".to_string(),
        snapshot_id: "   ".to_string(),
        url: "https://example.com/".to_string(),
        title: "Example".to_string(),
        text: String::new(),
        elements: vec![],
        truncated: false,
    }));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap_err();
    assert_eq!(
        error_core(error).code.as_deref(),
        Some("browser_invalid_response")
    );

    let port = MockBrowserPort::ok(BrowserToolResponse::Navigate(nav_result("tab-1", None)));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_NAVIGATE_TOOL_NAME)
        .handler
        .handle(json!({"url": "https://example.com"}), &ctx)
        .await
        .unwrap_err();
    assert_eq!(
        error_core(error).code.as_deref(),
        Some("browser_invalid_response")
    );

    // Screenshot limits and validation.
    for (result, expected_code) in [
        (
            BrowserScreenshotResult {
                tab_id: "tab-1".to_string(),
                mime_type: "image/png".to_string(),
                width: 2000,
                height: 600,
                size: 100,
                data_base64: Some("QUJDRA==".to_string()),
                image_ref: None,
                truncated: None,
            },
            "screenshot_too_large",
        ),
        (
            BrowserScreenshotResult {
                tab_id: "tab-1".to_string(),
                mime_type: "image/png".to_string(),
                width: 800,
                height: 600,
                size: MAX_SCREENSHOT_BYTES + 1,
                data_base64: Some("QUJDRA==".to_string()),
                image_ref: None,
                truncated: None,
            },
            "screenshot_too_large",
        ),
        (
            BrowserScreenshotResult {
                tab_id: "tab-1".to_string(),
                mime_type: "image/jpeg".to_string(),
                width: 800,
                height: 600,
                size: 100,
                data_base64: Some("QUJDRA==".to_string()),
                image_ref: None,
                truncated: None,
            },
            "browser_invalid_response",
        ),
        (
            BrowserScreenshotResult {
                tab_id: "tab-1".to_string(),
                mime_type: "image/png".to_string(),
                width: 0,
                height: 600,
                size: 100,
                data_base64: Some("QUJDRA==".to_string()),
                image_ref: None,
                truncated: None,
            },
            "browser_invalid_response",
        ),
        (
            BrowserScreenshotResult {
                tab_id: "tab-1".to_string(),
                mime_type: "image/png".to_string(),
                width: 800,
                height: 600,
                size: 100,
                data_base64: None,
                image_ref: None,
                truncated: None,
            },
            "browser_invalid_response",
        ),
        (
            BrowserScreenshotResult {
                tab_id: "tab-1".to_string(),
                mime_type: "image/png".to_string(),
                width: 800,
                height: 600,
                size: 100,
                data_base64: Some("not base64!!".to_string()),
                image_ref: None,
                truncated: None,
            },
            "browser_invalid_response",
        ),
    ] {
        let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(result));
        let ctx = with_port(base_context(), port);
        let error = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
            .handler
            .handle(json!({}), &ctx)
            .await
            .unwrap_err();
        let core = error_core(error);
        assert_eq!(
            core.code.as_deref(),
            Some(expected_code),
            "unexpected screenshot error code"
        );
        assert!(
            !core.message.contains("QUJDRA=="),
            "error must not echo screenshot bytes: {}",
            core.message
        );
    }

    // Oversize base64 is rejected fail-closed before scanning or attaching it.
    let oversized = "A".repeat(MAX_SCREENSHOT_MODEL_BASE64_CHARS + 4);
    let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
        tab_id: "tab-1".to_string(),
        mime_type: "image/png".to_string(),
        width: 100,
        height: 50,
        size: 4,
        data_base64: Some(oversized.clone()),
        image_ref: None,
        truncated: None,
    }));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
        .handler
        .handle_with_content(json!({}), &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    assert_eq!(core.code.as_deref(), Some("screenshot_too_large"));
    assert!(core.message.contains(&oversized.len().to_string()));
    assert!(
        !core.message.contains(&oversized[..32]),
        "oversize error must not echo base64 payload"
    );

    // Screenshot local-path imageRef is never exposed; data-only result stays valid.
    let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
        tab_id: "tab-1".to_string(),
        mime_type: "image/png".to_string(),
        width: 100,
        height: 50,
        size: 0,
        data_base64: Some("QUJDRA==".to_string()),
        image_ref: Some("/tmp/secret-shot.png".to_string()),
        truncated: None,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap();
    assert!(output.get("imageRef").is_none());
    assert_eq!(output["size"], 4);
    assert_eq!(output["imageIncluded"], true);

    // Reference-only result (no bytes): honest metadata, no image block.
    let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
        tab_id: "tab-1".to_string(),
        mime_type: "image/png".to_string(),
        width: 100,
        height: 50,
        size: 0,
        data_base64: None,
        image_ref: Some("shot-ref-1".to_string()),
        truncated: None,
    }));
    let ctx = with_port(base_context(), port);
    let host_output = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
        .handler
        .handle_with_content(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(host_output.output["imageIncluded"], false);
    assert_eq!(host_output.output["imageRef"], "shot-ref-1");
    assert!(host_output.output["note"]
        .as_str()
        .unwrap()
        .contains("no image bytes"));
    assert!(host_output.model_content_blocks.is_empty());

    // Close with closed=false fails honestly.
    let port = MockBrowserPort::ok(BrowserToolResponse::Close(BrowserCloseResult {
        tab_id: "tab-1".to_string(),
        closed: false,
    }));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_CLOSE_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-1"}), &ctx)
        .await
        .unwrap_err();
    assert_eq!(
        error_core(error).code.as_deref(),
        Some("browser_close_failed")
    );
}

#[tokio::test]
async fn browser_cancellation_prevents_port_execution() {
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult::default()));
    let cancel = CancelToken::new();
    cancel.cancel();
    let ctx = with_port(base_context(), port.clone()).with_cancel(cancel);
    let error = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    assert_eq!(core.code.as_deref(), Some("cancelled"));
    assert_eq!(core.error_type, CoreErrorType::ToolCancelled);
    assert!(port.requests().is_empty());
}

#[test]
fn browser_port_types_serialize_camel_case() {
    let request = BrowserToolRequest {
        route: BrowserToolRoute {
            session_id: "session-1".to_string(),
            workspace_root: "C:\\workspace".to_string(),
            workspace_key: Some("wk".to_string()),
            remote_session_id: Some("remote".to_string()),
            trusted_window_label: Some("main".to_string()),
            turn_id: Some("turn-1".to_string()),
            tool_call_id: "call-1".to_string(),
            trace_id: "trace-1".to_string(),
        },
        action: BrowserToolAction::Snapshot {
            tab_id: Some("tab-1".to_string()),
            max_elements: 10,
            include_text: true,
            max_text_chars: 100,
        },
    };
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["route"]["sessionId"], "session-1");
    assert_eq!(value["route"]["workspaceRoot"], "C:\\workspace");
    assert_eq!(value["route"]["workspaceKey"], "wk");
    assert_eq!(value["route"]["remoteSessionId"], "remote");
    assert_eq!(value["route"]["trustedWindowLabel"], "main");
    assert_eq!(value["route"]["toolCallId"], "call-1");
    assert_eq!(value["route"]["traceId"], "trace-1");
    assert_eq!(value["action"]["type"], "snapshot");
    assert_eq!(value["action"]["tabId"], "tab-1");
    assert_eq!(value["action"]["maxElements"], 10);
    assert_eq!(value["action"]["includeText"], true);
    assert_eq!(value["action"]["maxTextChars"], 100);

    let response = BrowserToolResponse::Tabs(BrowserTabsResult {
        tabs: vec![BrowserTabSummary {
            tab_id: "tab-1".to_string(),
            title: "Example".to_string(),
            url: "https://example.com/".to_string(),
            loading: false,
            residency: None,
            selected: false,
            active: true,
        }],
        active_tab_id: Some("tab-1".to_string()),
        tab_id: None,
        state: None,
    });
    let value = serde_json::to_value(&response).unwrap();
    assert_eq!(value["operation"], "tabs");
    assert_eq!(value["result"]["activeTabId"], "tab-1");
    assert_eq!(value["result"]["tabs"][0]["tabId"], "tab-1");

    let error = BrowserToolError::new("url_blocked", "blocked").retryable(true);
    let value = serde_json::to_value(&error).unwrap();
    assert_eq!(value["code"], "url_blocked");
    assert_eq!(value["retryable"], true);

    for code in [
        BrowserToolError::BROWSER_NOT_AVAILABLE,
        BrowserToolError::TAB_NOT_FOUND,
        BrowserToolError::TAB_NOT_OWNED,
        BrowserToolError::TAB_SUSPENDED,
        BrowserToolError::GUEST_NOT_ATTACHED,
        BrowserToolError::ATTACH_TIMEOUT,
        BrowserToolError::URL_BLOCKED,
        BrowserToolError::NAVIGATION_FAILED,
        BrowserToolError::ACTION_TIMEOUT,
        BrowserToolError::CANCELLED,
        BrowserToolError::SCREENSHOT_TOO_LARGE,
        BrowserToolError::DOWNLOAD_BLOCKED,
        BrowserToolError::PERMISSION_DENIED,
        BrowserToolError::UNSUPPORTED,
    ] {
        assert!(!code.is_empty());
    }
    let not_available = BrowserToolError::browser_not_available();
    assert_eq!(not_available.code, "browser_not_available");
    assert!(!not_available.message.is_empty());
}

#[tokio::test]
async fn browser_invalid_tab_ids_and_page_states_fail_closed() {
    // browser_open: empty response tab id.
    assert_invalid_response(
        BROWSER_OPEN_TOOL_NAME,
        json!({"url": "https://example.com"}),
        BrowserToolResponse::Open(BrowserNavigationResult {
            tab_id: "".to_string(),
            state: page_state("https://example.com/"),
            navigation: Some(BrowserNavigationStatus::Completed),
            visible: None,
        }),
    )
    .await;

    // browser_navigate: empty and mismatched response tab id.
    assert_invalid_response(
        BROWSER_NAVIGATE_TOOL_NAME,
        json!({"url": "https://example.com", "tabId": "tab-1"}),
        BrowserToolResponse::Navigate(nav_result("", Some(BrowserNavigationStatus::Completed))),
    )
    .await;
    assert_invalid_response(
        BROWSER_NAVIGATE_TOOL_NAME,
        json!({"url": "https://example.com", "tabId": "tab-1"}),
        BrowserToolResponse::Navigate(nav_result(
            "tab-2",
            Some(BrowserNavigationStatus::Completed),
        )),
    )
    .await;

    // browser_navigate: default/empty/invalid state values are rejected.
    let empty_state = BrowserPageState {
        residency: Some("liveVisible".to_string()),
        ..Default::default()
    };
    assert_invalid_response(
        BROWSER_NAVIGATE_TOOL_NAME,
        json!({"url": "https://example.com", "tabId": "tab-1"}),
        BrowserToolResponse::Navigate(BrowserNavigationResult {
            tab_id: "tab-1".to_string(),
            state: empty_state,
            navigation: Some(BrowserNavigationStatus::Completed),
            visible: None,
        }),
    )
    .await;
    for state in [
        BrowserPageState {
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
            loading: false,
            residency: None,
            can_go_back: None,
            can_go_forward: None,
        },
        BrowserPageState {
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
            loading: false,
            residency: Some("liveWeird".to_string()),
            can_go_back: None,
            can_go_forward: None,
        },
        BrowserPageState {
            url: "file:///etc/passwd".to_string(),
            title: "Example".to_string(),
            loading: false,
            residency: Some("liveVisible".to_string()),
            can_go_back: None,
            can_go_forward: None,
        },
    ] {
        assert_invalid_response(
            BROWSER_NAVIGATE_TOOL_NAME,
            json!({"url": "https://example.com", "tabId": "tab-1"}),
            BrowserToolResponse::Navigate(BrowserNavigationResult {
                tab_id: "tab-1".to_string(),
                state,
                navigation: Some(BrowserNavigationStatus::Completed),
                visible: None,
            }),
        )
        .await;
    }

    // browser_snapshot / browser_screenshot: empty response tab id.
    assert_invalid_response(
        BROWSER_SNAPSHOT_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Snapshot(BrowserSnapshotResult {
            tab_id: "".to_string(),
            snapshot_id: "snap-1".to_string(),
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
            text: String::new(),
            elements: vec![],
            truncated: false,
        }),
    )
    .await;
    assert_invalid_response(
        BROWSER_SCREENSHOT_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Screenshot(BrowserScreenshotResult {
            tab_id: "".to_string(),
            mime_type: "image/png".to_string(),
            width: 10,
            height: 10,
            size: 4,
            data_base64: Some("QUJDRA==".to_string()),
            image_ref: None,
            truncated: None,
        }),
    )
    .await;

    // browser_close: empty and mismatched response tab id.
    assert_invalid_response(
        BROWSER_CLOSE_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Close(BrowserCloseResult {
            tab_id: "".to_string(),
            closed: true,
        }),
    )
    .await;
    assert_invalid_response(
        BROWSER_CLOSE_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Close(BrowserCloseResult {
            tab_id: "tab-2".to_string(),
            closed: true,
        }),
    )
    .await;

    // browser_tabs action=state: response tab id is required and must match.
    for tab_id in [None, Some("".to_string()), Some("   ".to_string())] {
        assert_invalid_response(
            BROWSER_TABS_TOOL_NAME,
            json!({"action": "state", "tabId": "tab-1"}),
            BrowserToolResponse::Tabs(BrowserTabsResult {
                tabs: vec![],
                active_tab_id: Some("tab-1".to_string()),
                tab_id,
                state: Some(page_state("https://example.com/")),
            }),
        )
        .await;
    }
    assert_invalid_response(
        BROWSER_TABS_TOOL_NAME,
        json!({"action": "state", "tabId": "tab-1"}),
        BrowserToolResponse::Tabs(BrowserTabsResult {
            tabs: vec![],
            active_tab_id: Some("tab-1".to_string()),
            tab_id: Some("tab-2".to_string()),
            state: Some(page_state("https://example.com/")),
        }),
    )
    .await;
    assert_invalid_response(
        BROWSER_TABS_TOOL_NAME,
        json!({"action": "state", "tabId": "tab-1"}),
        BrowserToolResponse::Tabs(BrowserTabsResult {
            tabs: vec![],
            active_tab_id: Some("tab-1".to_string()),
            tab_id: Some("tab-1".to_string()),
            state: Some(BrowserPageState {
                url: "https://example.com/".to_string(),
                title: "Example".to_string(),
                loading: false,
                residency: Some("not-a-state".to_string()),
                can_go_back: None,
                can_go_forward: None,
            }),
        }),
    )
    .await;

    // Overlong activeTabId is rejected rather than silently truncated.
    assert_invalid_response(
        BROWSER_TABS_TOOL_NAME,
        json!({}),
        BrowserToolResponse::Tabs(BrowserTabsResult {
            tabs: vec![],
            active_tab_id: Some("t".repeat(257)),
            tab_id: None,
            state: None,
        }),
    )
    .await;

    // Whitelisted kebab-case residency values remain accepted.
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult {
        tabs: vec![],
        active_tab_id: Some("tab-1".to_string()),
        tab_id: Some("tab-1".to_string()),
        state: Some(BrowserPageState {
            url: "about:blank".to_string(),
            title: String::new(),
            loading: false,
            residency: Some("live-visible".to_string()),
            can_go_back: Some(false),
            can_go_forward: Some(false),
        }),
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({"action": "state", "tabId": "tab-1"}), &ctx)
        .await
        .expect("valid state response");
    assert_eq!(output["state"]["residency"], "live-visible");
    assert_eq!(output["state"]["url"], "about:blank");
}

#[tokio::test]
async fn browser_response_ids_are_not_silently_truncated() {
    let snapshot_base = |snapshot_id: String, ref_id: String| BrowserSnapshotResult {
        tab_id: "tab-1".to_string(),
        snapshot_id,
        url: "https://example.com/".to_string(),
        title: "Example".to_string(),
        text: String::new(),
        elements: vec![BrowserSnapshotElement {
            ref_id,
            role: "button".to_string(),
            name: "Submit".to_string(),
            value: None,
            bounds: None,
            enabled: Some(true),
        }],
        truncated: false,
    };

    // Overlong snapshotId is rejected instead of clamped.
    assert_invalid_response(
        BROWSER_SNAPSHOT_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Snapshot(snapshot_base("s".repeat(129), "e1".to_string())),
    )
    .await;
    // Overlong element ref is rejected instead of clamped.
    assert_invalid_response(
        BROWSER_SNAPSHOT_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Snapshot(snapshot_base("snap-1".to_string(), "r".repeat(65))),
    )
    .await;
    // Control characters in response ids are rejected.
    assert_invalid_response(
        BROWSER_SNAPSHOT_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Snapshot(snapshot_base("snap\n1".to_string(), "e1".to_string())),
    )
    .await;
    assert_invalid_response(
        BROWSER_SNAPSHOT_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Snapshot(snapshot_base("snap-1".to_string(), "e\n1".to_string())),
    )
    .await;
    // Overlong response tab id is rejected instead of clamped.
    assert_invalid_response(
        BROWSER_NAVIGATE_TOOL_NAME,
        json!({"url": "https://example.com"}),
        BrowserToolResponse::Navigate(nav_result(
            &"t".repeat(257),
            Some(BrowserNavigationStatus::Completed),
        )),
    )
    .await;

    // Boundary-length ids still work.
    let port = MockBrowserPort::ok(BrowserToolResponse::Snapshot(snapshot_base(
        "s".repeat(128),
        "r".repeat(64),
    )));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-1"}), &ctx)
        .await
        .expect("boundary ids accepted");
    assert_eq!(output["snapshotId"].as_str().unwrap().chars().count(), 128);
    assert_eq!(
        output["elements"][0]["ref"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        64
    );
}

#[tokio::test]
async fn browser_snapshot_masks_password_like_fields() {
    let elements = vec![
        BrowserSnapshotElement {
            ref_id: "e1".to_string(),
            role: " password ".to_string(),
            name: "Password".to_string(),
            value: Some("secret-one".to_string()),
            bounds: None,
            enabled: None,
        },
        BrowserSnapshotElement {
            ref_id: "e2".to_string(),
            role: "password-input".to_string(),
            name: "Password".to_string(),
            value: Some("secret-two".to_string()),
            bounds: None,
            enabled: None,
        },
        BrowserSnapshotElement {
            ref_id: "e3".to_string(),
            role: "textbox".to_string(),
            name: "Password".to_string(),
            value: Some("secret-three".to_string()),
            bounds: None,
            enabled: None,
        },
        BrowserSnapshotElement {
            ref_id: "e4".to_string(),
            role: "textbox".to_string(),
            name: "Confirm password".to_string(),
            value: Some("secret-four".to_string()),
            bounds: None,
            enabled: None,
        },
        BrowserSnapshotElement {
            ref_id: "e5".to_string(),
            role: "textbox".to_string(),
            name: "密码".to_string(),
            value: Some("secret-five".to_string()),
            bounds: None,
            enabled: None,
        },
        BrowserSnapshotElement {
            ref_id: "e6".to_string(),
            role: "button".to_string(),
            name: "Submit".to_string(),
            value: Some("visible-label".to_string()),
            bounds: None,
            enabled: Some(true),
        },
    ];
    let port = MockBrowserPort::ok(BrowserToolResponse::Snapshot(BrowserSnapshotResult {
        tab_id: "tab-1".to_string(),
        snapshot_id: "snap-1".to_string(),
        url: "https://example.com/".to_string(),
        title: "Example".to_string(),
        text: String::new(),
        elements,
        truncated: false,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-1"}), &ctx)
        .await
        .unwrap();
    let elements = output["elements"].as_array().expect("elements");
    for (index, element) in elements.iter().enumerate().take(5) {
        assert!(
            element.get("value").is_none(),
            "element {index} must be masked: {element}"
        );
    }
    assert_eq!(elements[5]["value"], "visible-label");
    let formatted = format_browser_snapshot_model_content(&output);
    for secret in [
        "secret-one",
        "secret-two",
        "secret-three",
        "secret-four",
        "secret-five",
    ] {
        assert!(!formatted.contains(secret), "leaked {secret}");
    }
}

#[tokio::test]
async fn browser_error_redaction_covers_slash_drive_and_spaced_paths() {
    let port = MockBrowserPort::err(BrowserToolError::new(
        "url_blocked",
        "blocked C:/Users/Alice/secret/a.html and /opt/app/key.pem; retry later\nsee C:\\Users\\Bob\\My Documents\\secret.txt /home/alice/my file.txt\u{0007}",
    ));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_OPEN_TOOL_NAME)
        .handler
        .handle(json!({"url": "https://example.com"}), &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    for leaked in [
        "Alice",
        "Bob",
        "secret",
        "a.html",
        "key.pem",
        "My Documents",
        "secret.txt",
        "file.txt",
        "opt",
        "home",
        "\n",
        "\u{0007}",
    ] {
        assert!(
            !core.message.contains(leaked),
            "leaked {leaked:?}: {}",
            core.message
        );
    }
    assert!(core.message.contains("<path>"));
    assert!(core.message.contains("blocked"));
    assert!(core.message.contains("and"));
    assert!(core.message.contains("retry later"));
    assert!(core.message.contains("see"));

    // Spaced paths alone are fully redacted.
    for raw in [
        "C:\\Users\\Alice\\My Documents\\secret.txt",
        "/home/alice/my file.txt",
    ] {
        let port = MockBrowserPort::err(BrowserToolError::new("url_blocked", raw));
        let ctx = with_port(base_context(), port);
        let error = spec_for(BROWSER_OPEN_TOOL_NAME)
            .handler
            .handle(json!({"url": "https://example.com"}), &ctx)
            .await
            .unwrap_err();
        let core = error_core(error);
        assert_eq!(core.message, "url_blocked: <path>", "raw={raw}");
    }

    // Ordinary prose is untouched.
    let port = MockBrowserPort::err(BrowserToolError::new(
        "navigation_failed",
        "request to example.com failed for user",
    ));
    let ctx = with_port(base_context(), port);
    let error = spec_for(BROWSER_OPEN_TOOL_NAME)
        .handler
        .handle(json!({"url": "https://example.com"}), &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    assert_eq!(
        core.message,
        "navigation_failed: request to example.com failed for user"
    );
}

#[tokio::test]
async fn browser_screenshot_image_ref_rejects_local_path_forms() {
    for bad_ref in [
        "file:///C:/Users/Alice/shot.png",
        "file://server/share/shot.png",
        "C:secret.png",
        "C:\\Users\\Alice\\shot.png",
        "~/shot.png",
        "%USERPROFILE%\\shot.png",
        "/tmp/secret-shot.png",
        "\\\\server\\share\\shot.png",
        "//server/share/shot.png",
        "shot with spaces",
        "..",
    ] {
        let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
            tab_id: "tab-1".to_string(),
            mime_type: "image/png".to_string(),
            width: 100,
            height: 50,
            size: 4,
            data_base64: Some("QUJDRA==".to_string()),
            image_ref: Some(bad_ref.to_string()),
            truncated: None,
        }));
        let ctx = with_port(base_context(), port);
        let output = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
            .handler
            .handle(json!({"tabId": "tab-1"}), &ctx)
            .await
            .unwrap_or_else(|error| panic!("{bad_ref} should be filtered, got {error:?}"));
        assert!(
            output.get("imageRef").is_none(),
            "unsafe imageRef {bad_ref:?} leaked: {output}"
        );
    }

    // A filtered local-path ref with no image data is not a successful result.
    assert_invalid_response(
        BROWSER_SCREENSHOT_TOOL_NAME,
        json!({"tabId": "tab-1"}),
        BrowserToolResponse::Screenshot(BrowserScreenshotResult {
            tab_id: "tab-1".to_string(),
            mime_type: "image/png".to_string(),
            width: 100,
            height: 50,
            size: 0,
            data_base64: None,
            image_ref: Some("file:///C:/Users/Alice/shot.png".to_string()),
            truncated: None,
        }),
    )
    .await;

    let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
        tab_id: "tab-1".to_string(),
        mime_type: "image/png".to_string(),
        width: 100,
        height: 50,
        size: 4,
        data_base64: Some("QUJDRA==".to_string()),
        image_ref: Some("shot-abc_1.png".to_string()),
        truncated: None,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-1"}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["imageRef"], "shot-abc_1.png");
}

#[tokio::test]
async fn browser_state_outputs_fit_budget_and_preserve_state() {
    let huge_url = format!("https://example.com/{}", "😀".repeat(2030));
    let huge_title = "😀".repeat(512);

    // browser_tabs action=state keeps its state object after budget shaping.
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult {
        tabs: vec![],
        active_tab_id: Some("tab-1".to_string()),
        tab_id: Some("tab-1".to_string()),
        state: Some(BrowserPageState {
            url: huge_url.clone(),
            title: huge_title.clone(),
            loading: false,
            residency: Some("live-visible".to_string()),
            can_go_back: Some(true),
            can_go_forward: Some(false),
        }),
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({"action": "state", "tabId": "tab-1"}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["ok"], true);
    assert_eq!(output["truncated"], true);
    assert!(output["state"]["url"].is_string());
    assert!(output["state"]["title"].is_string());
    assert!(
        serde_json::to_string(&output).unwrap().len() <= MAX_TABS_OUTPUT_BYTES,
        "handler output must fit tabs budget"
    );
    let formatted = format_browser_tabs_model_content(&output);
    assert!(formatted.len() <= MAX_TABS_OUTPUT_BYTES);
    let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON");
    assert_eq!(parsed["truncated"], true);
    assert!(
        parsed.get("state").is_some(),
        "state must survive budget shaping: {parsed}"
    );

    // Navigation output shrinks oversized unicode state instead of failing.
    let port = MockBrowserPort::ok(BrowserToolResponse::Navigate(BrowserNavigationResult {
        tab_id: "tab-1".to_string(),
        state: BrowserPageState {
            url: huge_url,
            title: huge_title,
            loading: false,
            residency: Some("liveVisible".to_string()),
            can_go_back: None,
            can_go_forward: None,
        },
        navigation: Some(BrowserNavigationStatus::Completed),
        visible: None,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_NAVIGATE_TOOL_NAME)
        .handler
        .handle(
            json!({"url": "https://example.com", "tabId": "tab-1"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(output["ok"], true);
    assert_eq!(output["truncated"], true);
    assert!(output["state"]["url"].is_string());
    assert!(serde_json::to_string(&output).unwrap().len() <= MAX_BROWSER_SMALL_OUTPUT_BYTES);
    let formatted = format_browser_model_content(&output);
    assert!(formatted.len() <= MAX_BROWSER_SMALL_OUTPUT_BYTES);
    let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON");
    assert!(parsed.get("state").is_some());
    assert_eq!(parsed["navigation"]["status"], "completed");
}

#[tokio::test]
async fn browser_large_tab_and_snapshot_budgets_are_deterministic() {
    let tabs: Vec<BrowserTabSummary> = (0..600u32)
        .map(|index| BrowserTabSummary {
            tab_id: format!("tab-{index}"),
            title: "T".repeat(200),
            url: format!("https://example.com/{}", "u".repeat(1024)),
            loading: false,
            residency: Some("liveBackground".to_string()),
            selected: false,
            active: false,
        })
        .collect();
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult {
        tabs,
        active_tab_id: Some("tab-0".to_string()),
        tab_id: None,
        state: None,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["truncated"], true);
    assert!(serde_json::to_string(&output).unwrap().len() <= MAX_TABS_OUTPUT_BYTES);
    let formatted = format_browser_tabs_model_content(&output);
    assert!(formatted.len() <= MAX_TABS_OUTPUT_BYTES);
    let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON");
    let kept = parsed["tabs"].as_array().expect("tabs");
    assert!(!kept.is_empty());
    assert!(kept.len() < 600);
    assert_eq!(kept[0]["tabId"], "tab-0");
    for tab in kept {
        assert!(tab["title"].as_str().unwrap().chars().count() <= MAX_TAB_TITLE_CHARS);
        assert!(tab["url"].as_str().unwrap().chars().count() <= MAX_TAB_URL_CHARS);
    }

    let elements: Vec<BrowserSnapshotElement> = (0..500u32)
        .map(|index| BrowserSnapshotElement {
            ref_id: format!("e{index}"),
            role: "button".to_string(),
            name: "N".repeat(256),
            value: Some("V".repeat(256)),
            bounds: Some(BrowserRect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 20.0,
            }),
            enabled: Some(true),
        })
        .collect();
    let port = MockBrowserPort::ok(BrowserToolResponse::Snapshot(BrowserSnapshotResult {
        tab_id: "tab-1".to_string(),
        snapshot_id: "snap-500".to_string(),
        url: "https://example.com/".to_string(),
        title: "Example".to_string(),
        text: "a".repeat(16_384),
        elements,
        truncated: false,
    }));
    let ctx = with_port(base_context(), port);
    let output = spec_for(BROWSER_SNAPSHOT_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-1"}), &ctx)
        .await
        .unwrap();
    assert_eq!(output["truncated"], true);
    assert_eq!(output["snapshotId"], "snap-500");
    assert!(serde_json::to_string(&output).unwrap().len() <= MAX_SNAPSHOT_OUTPUT_BYTES);
    let formatted = format_browser_snapshot_model_content(&output);
    assert!(formatted.len() <= MAX_SNAPSHOT_OUTPUT_BYTES);
    let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON");
    assert_eq!(parsed["snapshotId"], "snap-500");
    assert_eq!(parsed["truncated"], true);
}

struct PendingBrowserPort {
    started: Arc<tokio::sync::Notify>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

struct DropSignal(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl BrowserToolPort for PendingBrowserPort {
    async fn execute(
        &self,
        _request: BrowserToolRequest,
        _context: &ToolContext,
    ) -> Result<BrowserToolResponse, BrowserToolError> {
        let _guard = DropSignal(Arc::clone(&self.dropped));
        self.started.notify_one();
        std::future::pending::<Result<BrowserToolResponse, BrowserToolError>>().await
    }
}

#[tokio::test]
async fn browser_in_flight_cancellation_drops_pending_port() {
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let port = Arc::new(PendingBrowserPort {
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
    });
    let cancel = CancelToken::new();
    let ctx = Arc::new(with_port(base_context(), port).with_cancel(cancel.clone()));
    let task = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move {
            spec_for(BROWSER_TABS_TOOL_NAME)
                .handler
                .handle(json!({}), &ctx)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("port execution started");
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("handler finished after cancel")
        .expect("handler task join");
    let core = error_core(result.expect_err("cancelled call must fail"));
    assert_eq!(core.code.as_deref(), Some("cancelled"));
    assert_eq!(core.error_type, CoreErrorType::ToolCancelled);
    assert!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        "pending port future must be dropped on cancellation"
    );
}

#[tokio::test]
async fn browser_tools_require_valid_route_context() {
    // Missing workspace key fails closed before calling the port.
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult::default()));
    let ctx = with_port(base_context_without_browser_route(), port.clone());
    let error = spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap_err();
    let core = error_core(error);
    assert_eq!(core.code.as_deref(), Some("browser_invalid_route"));
    assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
    assert!(!core.recoverable);
    assert!(port.requests().is_empty());

    // Invalid workspace keys (control chars, blank, overlong) are rejected.
    for bad_key in ["bad\u{0007}ws", "bad\nws", "   ", &"w".repeat(257)] {
        let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult::default()));
        let dir = PathBuf::from("browser-workspace");
        let ctx = ToolContext::new(dir.clone(), dir, "session-browser")
            .with_browser_route(bad_key, None)
            .with_ports(ToolPorts {
                browser: Some(port.clone()),
                ..ToolPorts::default()
            });
        let error = spec_for(BROWSER_TABS_TOOL_NAME)
            .handler
            .handle(json!({}), &ctx)
            .await
            .unwrap_err();
        let core = error_core(error);
        assert_eq!(
            core.code.as_deref(),
            Some("browser_invalid_route"),
            "key={bad_key:?}"
        );
        assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
        assert!(port.requests().is_empty());
    }

    // Invalid remote session id and trusted window label are rejected.
    for ctx in [
        base_context().with_browser_route("wk", Some("bad\u{0007}remote".to_string())),
        base_context().with_browser_trusted_window_label("bad\nwindow"),
        base_context().with_browser_trusted_window_label("w".repeat(257)),
    ] {
        let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult::default()));
        let ctx = with_port(ctx, port.clone());
        let error = spec_for(BROWSER_TABS_TOOL_NAME)
            .handler
            .handle(json!({}), &ctx)
            .await
            .unwrap_err();
        let core = error_core(error);
        assert_eq!(core.code.as_deref(), Some("browser_invalid_route"));
        assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
        assert!(port.requests().is_empty());
    }

    // Valid route values are trimmed before reaching the port.
    let port = MockBrowserPort::ok(BrowserToolResponse::Tabs(BrowserTabsResult::default()));
    let dir = PathBuf::from("browser-workspace");
    let ctx = ToolContext::new(dir.clone(), dir, "session-browser")
        .with_browser_route("  ws-trim  ", None)
        .with_ports(ToolPorts {
            browser: Some(port.clone()),
            ..ToolPorts::default()
        });
    spec_for(BROWSER_TABS_TOOL_NAME)
        .handler
        .handle(json!({}), &ctx)
        .await
        .unwrap();
    let requests = port.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].route.workspace_key.as_deref(), Some("ws-trim"));
}

#[tokio::test]
async fn browser_screenshot_full_page_reports_downscale_truthfully() {
    let port = MockBrowserPort::ok(BrowserToolResponse::Screenshot(BrowserScreenshotResult {
        tab_id: "tab-1".to_string(),
        mime_type: "image/png".to_string(),
        width: 960,
        height: 540,
        size: 4,
        data_base64: Some("QUJDRA==".to_string()),
        image_ref: Some("downscaled_3840x2160_p250".to_string()),
        truncated: Some(true),
    }));
    let ctx = with_port(base_context(), port.clone());
    let output = spec_for(BROWSER_SCREENSHOT_TOOL_NAME)
        .handler
        .handle(json!({"tabId": "tab-1", "fullPage": true}), &ctx)
        .await
        .expect("fullPage screenshot should be accepted");
    let requests = port.requests();
    assert_eq!(requests.len(), 1);
    assert!(matches!(
        &requests[0].action,
        BrowserToolAction::Screenshot {
            full_page: true,
            ..
        }
    ));
    assert_eq!(output.get("width"), Some(&json!(960)));
    assert_eq!(output.get("height"), Some(&json!(540)));
    let note = output.get("note").and_then(Value::as_str).expect("note");
    assert!(note.contains("3840x2160"), "note: {note}");
    assert!(note.contains("0.250"), "note: {note}");
    assert!(output.get("truncated") == Some(&json!(true)));
}
