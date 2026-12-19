//! Real-Node integration tests for the Stage A extension host bridge (`ExtensionHostBridge`):
//! supervisor lifecycle/status forwarding, hub command routing, Stage A capability host
//! (workbench/env/grants/notifications/views.open), logs forwarding, crash recovery with the
//! D2-1 gateway status refinement, reload after crash-budget exhaustion and disposal cleanup.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as Json};
use witcode_extensions::wire::value_to_json;
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionOptions,
    ExtensionRuntime, PluginStore,
};
use witcode_host::extensions::backend::{
    ExtensionHostBridge, ExtensionHostBridgeConfig, ExtensionSessionWorkspaceResolver,
    HostChannelHub, HostExtensionHostGateway,
};
use witcode_host::HostError;
use witcode_rpc::Value as RpcValue;
use witcode_storage::paths::WitcodePaths;

const PLUGIN_NAME: &str = "bridge-probe-plugin";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "witcode-host-bridge-{label}-{}-{nanos}-{counter}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct Fixture {
    temp: TempDir,
    paths: WitcodePaths,
    workspace: PathBuf,
    store: Arc<PluginStore>,
    plugin_id: String,
}

fn fixture_plugin_source() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for relative in [
        "../../test/fixtures/extension-supervisor",
        "../../../../../test/fixtures/extension-supervisor",
    ] {
        let candidate = manifest.join(relative).join(PLUGIN_NAME);
        if candidate.is_dir() {
            return candidate;
        }
    }
    panic!(
        "fixture plugin `{PLUGIN_NAME}` not found from {}",
        manifest.display()
    );
}

fn copy_dir_all(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).expect("create destination dir");
    for entry in std::fs::read_dir(source).expect("read fixture dir") {
        let entry = entry.expect("fixture entry");
        let file_type = entry.file_type().expect("fixture file type");
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy fixture file");
        }
    }
}

fn write_cli_plugin_dirs(paths: &WitcodePaths, dirs: &[PathBuf]) {
    let config_path = paths.cli_config_file();
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).expect("create config dir");
    }
    let mut config = if config_path.exists() {
        let text = std::fs::read_to_string(&config_path).expect("read config");
        serde_json::from_str(&text).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    let object = config.as_object_mut().expect("config object");
    let plugins = object
        .entry("plugins".to_owned())
        .or_insert_with(|| json!({}));
    plugins["dirs"] = json!(dirs
        .iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>());
    std::fs::write(
        &config_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&config).expect("serialize config")
        ),
    )
    .expect("write config");
}

fn setup_fixture(label: &str) -> Fixture {
    let temp = TempDir::new(label);
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let plugin_dir = temp.join("plugins").join(PLUGIN_NAME);
    copy_dir_all(&fixture_plugin_source(), &plugin_dir);
    write_cli_plugin_dirs(&paths, std::slice::from_ref(&plugin_dir));
    let store = Arc::new(PluginStore::new(paths.clone()));
    let outcome = store
        .list_plugins(&workspace.to_string_lossy(), Some("user"))
        .expect("list plugins");
    let plugin_id = outcome
        .plugins
        .iter()
        .find(|plugin| plugin.name == PLUGIN_NAME)
        .unwrap_or_else(|| {
            panic!(
                "fixture plugin not discovered; saw {:?}",
                outcome
                    .plugins
                    .iter()
                    .map(|plugin| (&plugin.id, &plugin.name, plugin.enabled))
                    .collect::<Vec<_>>()
            )
        })
        .id
        .clone();
    Fixture {
        temp,
        paths,
        workspace,
        store,
        plugin_id,
    }
}

fn make_hub() -> Arc<HostChannelHub> {
    Arc::new(HostChannelHub::new("extension-host").with_timeout(Duration::from_secs(5)))
}

fn make_runtime(
    fixture: &Fixture,
    gateway: &Arc<HostExtensionHostGateway>,
) -> Arc<ExtensionRuntime> {
    let backend: Arc<dyn ExtensionHostBackend> = gateway.clone();
    ExtensionRuntime::new(ExtensionOptions {
        paths: fixture.paths.clone(),
        backend: Some(backend),
        sandbox: None,
        mention_tools: None,
        inventory_workspace_path: Some(fixture.workspace.clone()),
        plugin_store: Some(Arc::clone(&fixture.store)),
    })
}

fn bridge_config(
    temp: &TempDir,
    resolver: Option<Arc<dyn ExtensionSessionWorkspaceResolver>>,
) -> ExtensionHostBridgeConfig {
    ExtensionHostBridgeConfig {
        enabled: true,
        node_binary: None,
        runtime_dir: Some(temp.join("extension-host-runtime")),
        network: Default::default(),
        request_timeout: Some(Duration::from_secs(5)),
        init_timeout: Some(Duration::from_secs(10)),
        dispose_timeout: Some(Duration::from_millis(800)),
        probe_interval: Some(Duration::from_secs(30)),
        probe_max_misses: Some(3),
        crash_window: Some(Duration::from_secs(60)),
        restart_backoff: Some(vec![
            Duration::from_millis(40),
            Duration::from_millis(60),
            Duration::from_millis(80),
        ]),
        session_workspace_resolver: resolver,
        preinstalled_environment: None,
    }
}

async fn execute_command(
    gateway: &Arc<HostExtensionHostGateway>,
    command_id: &str,
    args: Option<Json>,
) -> Result<Json, ExtensionHostError> {
    let gateway = Arc::clone(gateway);
    let command_id = command_id.to_owned();
    let mut input = json!({
        "commandId": command_id,
        "scope": { "kind": "app" },
    });
    if let Some(args) = args {
        input["args"] = args;
    }
    tokio::task::spawn_blocking(move || gateway.execute_command(&input))
        .await
        .expect("join execute_command")
}

async fn probe_call(
    gateway: &Arc<HostExtensionHostGateway>,
    plugin_id: &str,
    capability: &str,
    input: Option<Json>,
) -> Json {
    let mut args = serde_json::Map::new();
    args.insert("capability".to_owned(), Json::String(capability.to_owned()));
    if let Some(input) = input {
        args.insert("input".to_owned(), input);
    }
    execute_command(
        gateway,
        &format!("{plugin_id}/call"),
        Some(Json::Object(args)),
    )
    .await
    .unwrap_or_else(|error| panic!("call command for {capability} failed: {error:?}"))
}

async fn probe_last_events(gateway: &Arc<HostExtensionHostGateway>, plugin_id: &str) -> Json {
    execute_command(gateway, &format!("{plugin_id}/last-events"), None)
        .await
        .expect("last-events command")
}

async fn wait_for_condition(what: &str, timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_plugin_active(gateway: &Arc<HostExtensionHostGateway>, plugin_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let active = gateway
            .contribution_snapshot()
            .and_then(|snapshot| snapshot.get("extensions").cloned())
            .and_then(|value| value.as_array().cloned())
            .map(|entries| {
                entries.iter().any(|entry| {
                    entry.get("pluginId").and_then(Json::as_str) == Some(plugin_id)
                        && entry.get("state").and_then(Json::as_str) == Some("active")
                })
            })
            .unwrap_or(false);
        if active {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for plugin {plugin_id} active; last snapshot = {:?}",
                gateway.contribution_snapshot()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_probe_event(
    gateway: &Arc<HostExtensionHostGateway>,
    plugin_id: &str,
    what: &str,
    timeout: Duration,
    mut predicate: impl FnMut(&Json) -> bool,
) -> Json {
    let deadline = Instant::now() + timeout;
    loop {
        let state = probe_last_events(gateway, plugin_id).await;
        if let Some(entries) = state.get("events").and_then(Json::as_array) {
            if let Some(entry) = entries.iter().find(|entry| predicate(entry)) {
                return entry.clone();
            }
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for probe event {what}; last = {state}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_probe_error(
    gateway: &Arc<HostExtensionHostGateway>,
    plugin_id: &str,
    what: &str,
    timeout: Duration,
    mut predicate: impl FnMut(&Json) -> bool,
) -> Json {
    let deadline = Instant::now() + timeout;
    loop {
        let state = probe_last_events(gateway, plugin_id).await;
        if let Some(entries) = state.get("errors").and_then(Json::as_array) {
            if let Some(entry) = entries.iter().find(|entry| predicate(entry)) {
                return entry.clone();
            }
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for probe error {what}; last = {state}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn process_alive(pid: u32) -> bool {
    let node =
        witcode_extension_supervisor::resolve_node_binary(None).expect("resolve node binary");
    let script = "const pid=Number(process.argv[process.argv.length-1]); try { process.kill(pid,0); process.stdout.write('alive'); } catch { process.stdout.write('dead'); }";
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(node)
            .args(["-e", script])
            .arg(pid.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
    })
    .await
    .expect("join process probe")
    .expect("spawn process probe");
    String::from_utf8_lossy(&output.stdout) == "alive"
}

async fn wait_process_exits(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !process_alive(pid).await {
            return;
        }
        if Instant::now() >= deadline {
            panic!("node process {pid} is still alive");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_routes_commands_stage_a_capabilities_and_disposes_cleanly() {
    let fixture = setup_fixture("main");
    let hub = make_hub();
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
    let runtime = make_runtime(&fixture, &gateway);
    let plugin_id = fixture.plugin_id.clone();

    // ── UI-side relay listeners (simulate the renderer) ─────────────────────
    let grant_events = Arc::new(Mutex::new(Vec::<Json>::new()));
    let grant_sink = Arc::clone(&grant_events);
    let runtime_for_grant = Arc::clone(&runtime);
    let plugin_for_grant = plugin_id.clone();
    let _grant_sub = runtime.subscribe_grant_requests(Arc::new(move |value: RpcValue| {
        let event = value_to_json(&value);
        let request_id = event
            .get("requestId")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        let target = event
            .get("pluginId")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        grant_sink.lock().unwrap().push(event);
        if let (Some(request_id), Some(target)) = (request_id, target) {
            if target == plugin_for_grant {
                runtime_for_grant
                    .grant(&target, &["notifications".to_owned()])
                    .expect("grant declared tier");
                runtime_for_grant.ack_grant_request(&request_id, true, None);
            }
        }
    }));

    let draft_events = Arc::new(Mutex::new(Vec::<Json>::new()));
    let draft_sink = Arc::clone(&draft_events);
    let runtime_for_draft = Arc::clone(&runtime);
    let _draft_sub = runtime.subscribe_draft_requests(Arc::new(move |value: RpcValue| {
        let event = value_to_json(&value);
        let request_id = event
            .get("requestId")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        draft_sink.lock().unwrap().push(event);
        if let Some(request_id) = request_id {
            runtime_for_draft.ack_draft_request(&request_id, true, None);
        }
    }));

    let notification_events = Arc::new(Mutex::new(Vec::<Json>::new()));
    let notification_sink = Arc::clone(&notification_events);
    let runtime_for_notification = Arc::clone(&runtime);
    let _notification_sub =
        runtime.subscribe_notification_requests(Arc::new(move |value: RpcValue| {
            let event = value_to_json(&value);
            let request_id = event
                .get("requestId")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned);
            notification_sink.lock().unwrap().push(event);
            if let Some(request_id) = request_id {
                runtime_for_notification
                    .ack_notification_request(&request_id, json!({ "shown": true }));
            }
        }));

    let view_open_events = Arc::new(Mutex::new(Vec::<Json>::new()));
    let view_open_sink = Arc::clone(&view_open_events);
    let runtime_for_view = Arc::clone(&runtime);
    let _view_open_sub = runtime.subscribe_view_open_requests(Arc::new(move |value: RpcValue| {
        let event = value_to_json(&value);
        let request_id = event
            .get("requestId")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        view_open_sink.lock().unwrap().push(event);
        if let Some(request_id) = request_id {
            runtime_for_view.ack_view_open(&request_id, true, None);
        }
    }));

    let resolver: Arc<dyn ExtensionSessionWorkspaceResolver> =
        Arc::new(|session_id: &str| -> Result<Option<Json>, String> {
            match session_id {
                "session-1" => Ok(Some(json!({
                    "workspacePath": "C:/ws/session",
                    "workspaceIdentity": "ws-session"
                }))),
                _ => Ok(None),
            }
        });

    let bridge = ExtensionHostBridge::start(
        bridge_config(&fixture.temp, Some(resolver)),
        Arc::clone(&runtime),
        Arc::clone(&gateway),
    )
    .await
    .expect("start bridge");

    assert_eq!(gateway.status().state, ExtensionHostState::Running);
    assert_eq!(gateway.status().gen, 1);
    assert_eq!(bridge.status(), gateway.status());
    assert_eq!(bridge.generation(), 1);
    assert!(gateway.is_attached());
    assert_eq!(hub.listener_count(), 1);
    assert!(!bridge.is_disposed());

    wait_plugin_active(&gateway, &plugin_id).await;

    // ── command routing ─────────────────────────────────────────────────────
    let pid_reply = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command");
    let pid = pid_reply["pid"].as_u64().expect("pid number") as u32;
    assert!(pid > 0);

    // ── env.get before any report fails closed ──────────────────────────────
    let reply = probe_call(&gateway, &plugin_id, "env.get", None).await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "host-unavailable");

    // ── subscriptions: initial frames + change pushes ───────────────────────
    let reply = execute_command(
        &gateway,
        &format!("{plugin_id}/subscribe"),
        Some(json!({ "capability": "workbench.onDidChange" })),
    )
    .await
    .expect("subscribe workbench command");
    assert_eq!(reply["ok"], true);
    let entry = wait_probe_event(
        &gateway,
        &plugin_id,
        "workbench onDidChange initial frame",
        Duration::from_secs(10),
        |entry| {
            entry["capability"] == "workbench.onDidChange"
                && entry["event"] == json!({ "sessions": [] })
        },
    )
    .await;
    assert_eq!(entry["event"], json!({ "sessions": [] }));

    let reply = execute_command(
        &gateway,
        &format!("{plugin_id}/subscribe"),
        Some(json!({ "capability": "env.onDidChange" })),
    )
    .await
    .expect("subscribe env command");
    assert_eq!(reply["ok"], true);

    // Report workbench with draftModel; capability output and events drop it.
    let expected_sessions = json!([{
        "sessionId": "s1",
        "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" },
        "isDraft": false,
        "focused": true
    }]);
    runtime.set_workbench(json!({
        "sessions": [{
            "sessionId": "s1",
            "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" },
            "isDraft": false,
            "focused": true,
            "draftModel": "provider/model"
        }]
    }));
    let entry = wait_probe_event(
        &gateway,
        &plugin_id,
        "workbench onDidChange update",
        Duration::from_secs(10),
        |entry| {
            entry["capability"] == "workbench.onDidChange"
                && entry["event"]["sessions"][0]["sessionId"] == "s1"
        },
    )
    .await;
    assert_eq!(entry["event"], json!({ "sessions": expected_sessions }));
    assert!(entry["event"]["sessions"][0].get("draftModel").is_none());

    let reply = probe_call(&gateway, &plugin_id, "workbench.visibleSessions", None).await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"], expected_sessions);
    assert!(reply["result"][0].get("draftModel").is_none());

    assert_eq!(
        probe_call(&gateway, &plugin_id, "env.get", None).await["error"]["code"],
        "host-unavailable"
    );
    runtime.set_env(json!({ "locale": "zh-CN" }));
    let entry = wait_probe_event(
        &gateway,
        &plugin_id,
        "env onDidChange update",
        Duration::from_secs(10),
        |entry| entry["capability"] == "env.onDidChange" && entry["event"]["locale"] == "zh-CN",
    )
    .await;
    assert_eq!(entry["event"], json!({ "locale": "zh-CN" }));
    let reply = probe_call(&gateway, &plugin_id, "env.get", None).await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"], json!({ "locale": "zh-CN" }));
    runtime.set_env(json!({ "locale": "en-US" }));
    wait_probe_event(
        &gateway,
        &plugin_id,
        "env onDidChange second update",
        Duration::from_secs(10),
        |entry| entry["capability"] == "env.onDidChange" && entry["event"]["locale"] == "en-US",
    )
    .await;

    // ── workbench.startDraft relay + strict validation ──────────────────────
    let reply = probe_call(
        &gateway,
        &plugin_id,
        "workbench.startDraft",
        Some(json!({
            "text": "Write the tests",
            "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" }
        })),
    )
    .await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"], Json::Null);
    {
        let events = draft_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["pluginId"], plugin_id);
        assert_eq!(events[0]["text"], "Write the tests");
        assert_eq!(
            events[0]["workspace"],
            json!({ "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" })
        );
    }
    let reply = probe_call(
        &gateway,
        &plugin_id,
        "workbench.startDraft",
        Some(json!({ "text": "   " })),
    )
    .await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "invalid-input");
    let reply = probe_call(
        &gateway,
        &plugin_id,
        "workbench.startDraft",
        Some(json!({ "text": "ok", "extra": 1 })),
    )
    .await;
    assert_eq!(reply["error"]["code"], "invalid-input");

    // ── views.open scope resolution (app / workspace / session) ─────────────
    let open_view = |args: Json| {
        let gateway = Arc::clone(&gateway);
        let plugin_id = plugin_id.clone();
        async move {
            execute_command(&gateway, &format!("{plugin_id}/open-view"), Some(args))
                .await
                .expect("open-view command")
        }
    };
    let reply = open_view(json!({})).await;
    assert_eq!(reply["ok"], true);
    let last_event = {
        let events = view_open_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        events[0].clone()
    };
    assert_eq!(last_event["viewId"], format!("{plugin_id}/panel"));
    assert_eq!(last_event["scope"], json!({ "kind": "app" }));

    let workspace_ref = json!({ "workspacePath": "C:/proj", "workspaceIdentity": "proj-id" });
    let reply = open_view(json!({
        "viewId": "panel",
        "scope": { "workspace": workspace_ref }
    }))
    .await;
    assert_eq!(reply["ok"], true);
    {
        let events = view_open_events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1]["scope"],
            json!({ "kind": "workspace", "workspace": workspace_ref })
        );
    }

    let reply = open_view(json!({
        "viewId": "panel",
        "scope": { "sessionId": "session-1" }
    }))
    .await;
    assert_eq!(reply["ok"], true);
    {
        let events = view_open_events.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(
            events[2]["scope"],
            json!({
                "kind": "session",
                "workspace": { "workspacePath": "C:/ws/session", "workspaceIdentity": "ws-session" },
                "sessionId": "session-1"
            })
        );
    }
    let reply = open_view(json!({
        "viewId": "panel",
        "scope": { "sessionId": "missing-session" }
    }))
    .await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "invalid-input");

    // ── notifications + grants.request + revocation (declaration re-push) ───
    let reply = probe_call(
        &gateway,
        &plugin_id,
        "notifications.show",
        Some(json!({ "title": "Hello", "body": "World" })),
    )
    .await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "not-granted");

    let reply = probe_call(&gateway, &plugin_id, "grants.request", None).await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"], json!({ "granted": ["notifications"] }));
    {
        let events = grant_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["pluginId"], plugin_id);
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let reply = loop {
        let reply = probe_call(
            &gateway,
            &plugin_id,
            "notifications.show",
            Some(json!({ "title": "Hello", "body": "World" })),
        )
        .await;
        if reply["ok"] == true {
            break reply;
        }
        assert_eq!(
            reply["error"]["code"], "not-granted",
            "unexpected notifications.show failure while waiting for grant: {reply}"
        );
        if Instant::now() >= deadline {
            panic!("timed out waiting for granted declarations to reach the supervisor: {reply}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(reply["result"], json!({ "shown": true }));
    {
        let events = notification_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["pluginId"], plugin_id);
        assert_eq!(events[0]["title"], "Hello");
        assert_eq!(events[0]["body"], "World");
    }

    let reply = probe_call(
        &gateway,
        &plugin_id,
        "notifications.show",
        Some(json!({ "title": "", "body": "x" })),
    )
    .await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "invalid-input");
    let reply = probe_call(
        &gateway,
        &plugin_id,
        "notifications.show",
        Some(json!({ "title": "ok", "body": "ok", "extra": 1 })),
    )
    .await;
    assert_eq!(reply["error"]["code"], "invalid-input");

    runtime.revoke(&plugin_id).expect("revoke");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = probe_call(
            &gateway,
            &plugin_id,
            "notifications.show",
            Some(json!({ "title": "After revoke", "body": "Should fail" })),
        )
        .await;
        if reply["ok"] == false {
            assert_eq!(reply["error"]["code"], "not-granted");
            break;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for revoked declarations to reach the supervisor");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // ── unsupported capabilities fail closed ────────────────────────────────
    let reply = probe_call(&gateway, &plugin_id, "models.list", None).await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "host-unavailable");

    let reply = execute_command(
        &gateway,
        &format!("{plugin_id}/subscribe"),
        Some(json!({ "capability": "context.onDidChange" })),
    )
    .await
    .expect("subscribe context command");
    assert_eq!(reply["ok"], true);
    wait_probe_error(
        &gateway,
        &plugin_id,
        "context.onDidChange host-unavailable",
        Duration::from_secs(10),
        |entry| entry["capability"] == "context.onDidChange" && entry["code"] == "host-unavailable",
    )
    .await;

    // ── logs forwarding: buffer + broadcast batch ───────────────────────────
    let forwarded_logs = Arc::new(Mutex::new(Vec::<Json>::new()));
    let forwarded_sink = Arc::clone(&forwarded_logs);
    let _logs_sub = gateway.subscribe_logs(Arc::new(move |entries: Vec<Json>| {
        forwarded_sink.lock().unwrap().extend(entries);
    }));
    let reply = execute_command(
        &gateway,
        &format!("{plugin_id}/log"),
        Some(json!({ "message": "probe-generated-log" })),
    )
    .await
    .expect("log command");
    assert_eq!(reply["ok"], true);
    wait_for_condition("log broadcast", Duration::from_secs(5), || {
        forwarded_logs
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry["message"] == "probe-generated-log")
    })
    .await;
    let page = bridge.logs(None).expect("bridge logs");
    let entries = page["entries"].as_array().expect("log entries array");
    assert!(entries
        .iter()
        .any(|entry| entry["message"] == "probe-generated-log"));
    let last_seq = entries
        .iter()
        .filter_map(|entry| entry["seq"].as_u64())
        .max()
        .expect("log sequence numbers");
    assert!(page["lastSeq"].as_u64().unwrap_or(0) >= last_seq);
    let after = bridge.logs(Some(last_seq)).expect("logs since");
    assert!(after["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["seq"].as_u64().unwrap_or(0) > last_seq));

    // ── dispose: idempotent, gateway stopped, no node child left behind ─────
    bridge.dispose().await;
    assert!(bridge.is_disposed());
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert!(gateway
        .status()
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("disposed"));
    assert_eq!(hub.listener_count(), 0);
    wait_process_exits(pid).await;
    let runtime_dir = fixture.temp.join("extension-host-runtime");
    let leftover_scripts = std::fs::read_dir(&runtime_dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .map(|ext| ext == "mjs")
                        .unwrap_or(false)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert!(
        leftover_scripts.is_empty(),
        "bootstrap script must be removed: {leftover_scripts:?}"
    );
    bridge.dispose().await;
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);

    let gateway_for_call = Arc::clone(&gateway);
    let plugin_for_call = plugin_id.clone();
    let error = tokio::task::spawn_blocking(move || {
        gateway_for_call.execute_command(&json!({
            "commandId": format!("{plugin_for_call}/pid"),
            "scope": { "kind": "app" },
        }))
    })
    .await
    .expect("join disposed execute")
    .expect_err("disposed gateway must fail closed");
    assert_eq!(error.code.as_deref(), Some("host-unavailable"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_crash_status_restart_budget_and_reload() {
    let fixture = setup_fixture("crash");
    let hub = make_hub();
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
    let runtime = make_runtime(&fixture, &gateway);
    let plugin_id = fixture.plugin_id.clone();

    let bridge = ExtensionHostBridge::start(
        bridge_config(&fixture.temp, None),
        Arc::clone(&runtime),
        Arc::clone(&gateway),
    )
    .await
    .expect("start bridge");
    wait_plugin_active(&gateway, &plugin_id).await;

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&recorded);
    let _status_subscription = gateway.subscribe_status(Arc::new(move |status| {
        sink.lock().unwrap().push(status);
    }));

    let mut last_pid = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value");

    for crash_number in 1..=4u32 {
        let _ = execute_command(&gateway, &format!("{plugin_id}/crash"), None).await;
        if crash_number < 4 {
            let expected_gen = 1 + crash_number;
            wait_for_condition(
                &format!("gateway running generation {expected_gen}"),
                Duration::from_secs(15),
                || {
                    gateway.is_attached()
                        && gateway.status().state == ExtensionHostState::Running
                        && gateway.status().gen == expected_gen
                },
            )
            .await;
            wait_plugin_active(&gateway, &plugin_id).await;
            let pid = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
                .await
                .expect("pid command")["pid"]
                .as_u64()
                .expect("pid value");
            assert_ne!(pid, last_pid, "restart must spawn a new Node process");
            last_pid = pid;
        }
    }
    wait_for_condition(
        "gateway stopped after crash budget exhaustion",
        Duration::from_secs(15),
        || {
            !gateway.is_attached()
                && gateway.status().state == ExtensionHostState::Stopped
                && gateway
                    .status()
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("crash budget exhausted; not restarting")
        },
    )
    .await;

    {
        let statuses = recorded.lock().unwrap();
        assert!(statuses.iter().any(|status| {
            status.state == ExtensionHostState::Restarting
                && status
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("crashed (code=")
        }));
        assert!(statuses
            .iter()
            .any(|status| status.state == ExtensionHostState::Starting && status.gen >= 2));
        assert!(statuses.iter().any(|status| {
            status.state == ExtensionHostState::Stopped
                && status
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("crash budget exhausted; not restarting")
        }));
    }

    // Reload must work while stopped after budget exhaustion (gateway reload bypasses attach check).
    let gateway_for_reload = Arc::clone(&gateway);
    let reload_result = tokio::task::spawn_blocking(move || gateway_for_reload.reload())
        .await
        .expect("join reload");
    assert!(reload_result.is_ok(), "reload failed: {reload_result:?}");
    wait_for_condition(
        "gateway running generation 5 after reload",
        Duration::from_secs(15),
        || {
            gateway.is_attached()
                && gateway.status().state == ExtensionHostState::Running
                && gateway.status().gen == 5
        },
    )
    .await;
    wait_plugin_active(&gateway, &plugin_id).await;
    let pid_after_reload = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value");
    assert_ne!(pid_after_reload, last_pid);

    bridge.dispose().await;
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(hub.listener_count(), 0);
    wait_process_exits(pid_after_reload as u32).await;
}

#[tokio::test]
async fn bridge_start_failures_return_structured_errors_without_attaching() {
    let temp = TempDir::new("start-failures");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let runtime = ExtensionRuntime::new(ExtensionOptions::new(paths));
    let hub = make_hub();
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));

    let mut disabled = bridge_config(&temp, None);
    disabled.enabled = false;
    let error = ExtensionHostBridge::start(disabled, Arc::clone(&runtime), Arc::clone(&gateway))
        .await
        .expect_err("disabled start must fail");
    assert!(matches!(error, HostError::Configuration(_)));
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(hub.listener_count(), 0);

    let mut missing_node = bridge_config(&temp, None);
    missing_node.node_binary = Some(temp.join("missing-node-binary"));
    let error =
        ExtensionHostBridge::start(missing_node, Arc::clone(&runtime), Arc::clone(&gateway))
            .await
            .expect_err("missing node start must fail");
    assert!(matches!(error, HostError::Configuration(_)));
    assert!(error.to_string().to_lowercase().contains("node"));
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(hub.listener_count(), 0);

    let not_a_directory = temp.join("runtime-file");
    std::fs::write(&not_a_directory, "not a directory").expect("write file");
    let mut unwritable = bridge_config(&temp, None);
    unwritable.runtime_dir = Some(not_a_directory);
    let error = ExtensionHostBridge::start(unwritable, Arc::clone(&runtime), Arc::clone(&gateway))
        .await
        .expect_err("unwritable runtime dir start must fail");
    assert!(matches!(error, HostError::Configuration(_)));
    assert!(error.to_string().contains("runtime directory"));
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(hub.listener_count(), 0);
}
