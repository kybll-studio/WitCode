//! G1 Stage A5 integration tests: `HostServices` extension host lifecycle
//! (`ExtensionHostStartOptions`, `start_extension_host`, `extension_host_bridge`,
//! `dispose_extension_host`, `extension_host_last_error`) and the lazy
//! `extension.reload` fallback listener.
//!
//! Tests that exercise real Node.js resolve the executable from
//! `WITCODE_NODE_BINARY` / `PATH` and fail hard when Node.js is unavailable (they
//! never silently pass without exercising the supervisor); failure-path tests
//! that use an explicit missing binary or an unwritable runtime directory stay
//! deterministic without Node in `PATH`.

#![allow(clippy::result_large_err)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as Json};
use witcode_extension_supervisor::resolve_node_binary;
use witcode_extensions::wire::value_to_json;
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionHostStatus, PluginStore,
};
use witcode_host::extensions::backend::HostExtensionHostGateway;
use witcode_host::{
    ExtensionHostBridge, ExtensionHostStartOptions, HostError, HostOptions, HostServices,
    NetworkSettings, WitcodePaths,
};
use witcode_rpc::Value as RpcValue;

const PLUGIN_NAME: &str = "bridge-probe-plugin";
const ENV_PLUGIN_NAME: &str = "env-probe-plugin";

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
            "witcode-host-services-{label}-{}-{nanos}-{counter}",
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
    _temp: TempDir,
    paths: WitcodePaths,
    plugin_id: String,
    runtime_dir: PathBuf,
}

fn fixture_plugin_source(plugin_name: &str) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for relative in [
        "../../test/fixtures/extension-supervisor",
        "../../../../../test/fixtures/extension-supervisor",
    ] {
        let candidate = manifest.join(relative).join(plugin_name);
        if candidate.is_dir() {
            return candidate;
        }
    }
    panic!(
        "fixture plugin `{plugin_name}` not found from {}",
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

fn setup_fixture(label: &str, plugin_name: &str) -> Fixture {
    let temp = TempDir::new(label);
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let plugin_dir = temp.join("plugins").join(plugin_name);
    copy_dir_all(&fixture_plugin_source(plugin_name), &plugin_dir);
    write_cli_plugin_dirs(&paths, std::slice::from_ref(&plugin_dir));
    let store = Arc::new(PluginStore::new(paths.clone()));
    let outcome = store
        .list_plugins(&workspace.to_string_lossy(), Some("user"))
        .expect("list plugins");
    let plugin_id = outcome
        .plugins
        .iter()
        .find(|plugin| plugin.name == plugin_name)
        .unwrap_or_else(|| {
            panic!(
                "fixture plugin `{plugin_name}` not discovered; saw {:?}",
                outcome
                    .plugins
                    .iter()
                    .map(|plugin| (&plugin.id, &plugin.name, plugin.enabled))
                    .collect::<Vec<_>>()
            )
        })
        .id
        .clone();
    let runtime_dir = temp.join("extension-host-runtime");
    Fixture {
        _temp: temp,
        paths,
        plugin_id,
        runtime_dir,
    }
}

/// Resolves Node or fails the calling test: real supervisor tests must never
/// silently pass (virtual green) when Node.js is missing.
fn require_node() {
    resolve_node_binary(None).expect(
        "Node.js is required for extension host integration tests; add Node.js to PATH or set WITCODE_NODE_BINARY",
    );
}

fn enabled_options(runtime_dir: &Path) -> ExtensionHostStartOptions {
    ExtensionHostStartOptions {
        enabled: true,
        network: Some(NetworkSettings::default()),
        runtime_dir: Some(runtime_dir.to_path_buf()),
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
        ..ExtensionHostStartOptions::default()
    }
}

fn build_services(fixture: &Fixture, options: ExtensionHostStartOptions) -> HostServices {
    HostServices::with_options(
        HostOptions::new(fixture.paths.clone())
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_extension_host(options),
    )
    .expect("host services")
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

async fn wait_for_log(bridge: &Arc<ExtensionHostBridge>, message: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let page = bridge.logs(None).expect("bridge logs");
        let found = page
            .get("entries")
            .and_then(Json::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.get("message").and_then(Json::as_str) == Some(message))
            })
            .unwrap_or(false);
        if found {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for log `{message}`; page = {page}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn process_alive(pid: u32) -> bool {
    let node = resolve_node_binary(None).expect("resolve node binary");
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

fn leftover_bootstrap_scripts(runtime_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(runtime_dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.extension().map(|ext| ext == "mjs").unwrap_or(false))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn poll_once<F: std::future::Future>(future: F) -> Option<F::Output> {
    use std::task::{Context, Poll};
    let mut context = Context::from_waker(std::task::Waker::noop());
    let mut future = Box::pin(future);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

#[tokio::test]
async fn default_and_disabled_options_never_start_or_spawn_extension_host() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Default HostOptions: extension host unconfigured/disabled.
    let paths = WitcodePaths::with_base_dir(dir.path().join("default"));
    let services = HostServices::with_options(
        HostOptions::new(paths).with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services");
    assert!(services.extension_host_bridge().is_none());
    assert!(services.extension_host_last_error().is_none());
    assert!(!services.extension_host().is_attached());
    assert_eq!(
        services.extension_host().status().state,
        ExtensionHostState::Stopped
    );
    assert_eq!(services.extension_host_hub().listener_count(), 0);
    let error = services
        .start_extension_host()
        .await
        .expect_err("disabled default must fail");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(error.to_string().contains("disabled"), "{error}");
    assert!(services.extension_host_bridge().is_none());
    assert_eq!(services.extension_host_hub().listener_count(), 0);

    // Explicit default ExtensionHostStartOptions keeps `enabled = false`.
    let paths = WitcodePaths::with_base_dir(dir.path().join("explicit-disabled"));
    let services = HostServices::with_options(
        HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_extension_host(ExtensionHostStartOptions::default()),
    )
    .expect("host services");
    assert_eq!(services.extension_host_hub().listener_count(), 0);
    let error = services
        .start_extension_host()
        .await
        .expect_err("explicit disabled must fail");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(error.to_string().contains("disabled"), "{error}");
    assert!(services.extension_host_bridge().is_none());
    assert!(services.extension_host_last_error().is_none());

    // Enabled options are inert at construction time: no Node probe, no
    // runtime directory creation, no recorded error; only the lazy reload
    // fallback listener is installed.
    let paths = WitcodePaths::with_base_dir(dir.path().join("enabled-inert"));
    let runtime_dir = dir.path().join("not-created-yet");
    let mut options = enabled_options(&runtime_dir);
    options.node_binary = Some(dir.path().join("no-such-node-binary"));
    let services = HostServices::with_options(
        HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_extension_host(options),
    )
    .expect("host services");
    assert!(services.extension_host_bridge().is_none());
    assert!(services.extension_host_last_error().is_none());
    assert!(!services.extension_host().is_attached());
    assert_eq!(
        services.extension_host().status().state,
        ExtensionHostState::Stopped
    );
    assert!(
        !runtime_dir.exists(),
        "with_options must not create the runtime directory"
    );
    assert_eq!(
        services.extension_host_hub().listener_count(),
        1,
        "only the lazy reload fallback listener may be installed before start"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_extension_host_wires_real_node_stage_a_and_disposes_cleanly() {
    require_node();
    let fixture = setup_fixture("services-main", PLUGIN_NAME);
    let plugin_id = fixture.plugin_id.clone();
    let mut options = enabled_options(&fixture.runtime_dir);
    // Exercise the SettingService network read path (empty settings -> defaults).
    options.network = None;
    let services = build_services(&fixture, options);
    let gateway = Arc::clone(services.extension_host());
    let hub = Arc::clone(services.extension_host_hub());

    assert!(services.extension_host_bridge().is_none());
    assert!(services.extension_host_last_error().is_none());
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(
        hub.listener_count(),
        1,
        "only the lazy reload fallback listener before start"
    );
    assert!(!fixture.runtime_dir.exists());

    let runtime = Arc::clone(&services.extension_services.runtime);

    // UI-side relay listeners (same simulation as the A3/A4 bridge tests).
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

    // Concurrent start calls are serialized and return the same handle.
    let (first, second) = tokio::join!(
        services.start_extension_host(),
        services.start_extension_host()
    );
    let first = first.expect("first start");
    let second = second.expect("second start");
    assert!(Arc::ptr_eq(&first, &second));
    let bridge = services.extension_host_bridge().expect("bridge handle");
    assert!(Arc::ptr_eq(&bridge, &first));
    assert!(!bridge.is_disposed());
    assert!(services.extension_host_last_error().is_none());
    assert_eq!(gateway.status().state, ExtensionHostState::Running);
    assert_eq!(gateway.status().gen, 1);
    assert!(gateway.is_attached());
    assert_eq!(bridge.status(), gateway.status());
    assert_eq!(
        hub.listener_count(),
        1,
        "the bridge listener replaces the fallback listener while running"
    );
    assert!(fixture.runtime_dir.is_dir());

    wait_plugin_active(&gateway, &plugin_id).await;
    let pid = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value") as u32;
    assert!(pid > 0);

    // ── Stage A capabilities through the HostServices-owned bridge ──────────
    runtime.set_workbench(json!({
        "sessions": [{
            "sessionId": "s1",
            "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" },
            "isDraft": false,
            "focused": true,
            "draftModel": "provider/model"
        }]
    }));
    let reply = probe_call(&gateway, &plugin_id, "workbench.visibleSessions", None).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["result"],
        json!([{
            "sessionId": "s1",
            "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" },
            "isDraft": false,
            "focused": true
        }])
    );
    assert!(reply["result"][0].get("draftModel").is_none());

    runtime.set_env(json!({ "locale": "zh-CN" }));
    let reply = probe_call(&gateway, &plugin_id, "env.get", None).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"], json!({ "locale": "zh-CN" }));

    // views.open app scope works; `{sessionId}` fails closed because A5 does
    // not inject a session workspace resolver.
    let reply = execute_command(&gateway, &format!("{plugin_id}/open-view"), Some(json!({})))
        .await
        .expect("open-view app");
    assert_eq!(reply["ok"], true, "{reply}");
    {
        let events = view_open_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["scope"], json!({ "kind": "app" }));
    }
    let reply = execute_command(
        &gateway,
        &format!("{plugin_id}/open-view"),
        Some(json!({
            "viewId": "panel",
            "scope": { "sessionId": "session-1" }
        })),
    )
    .await
    .expect("open-view session");
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "host-unavailable");

    // ── authorization chain with declaration re-push on the real Node ───────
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
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"], json!({ "granted": ["notifications"] }));
    assert_eq!(grant_events.lock().unwrap().len(), 1);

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
    assert_eq!(notification_events.lock().unwrap().len(), 1);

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

    // Logs are forwarded through the bridge owned by HostServices.
    let reply = execute_command(
        &gateway,
        &format!("{plugin_id}/log"),
        Some(json!({ "message": "host-services-log" })),
    )
    .await
    .expect("log command");
    assert_eq!(reply["ok"], true);
    wait_for_log(&bridge, "host-services-log", Duration::from_secs(5)).await;

    // ── dispose: idempotent, observable cleanup, no lingering Node child ────
    services.dispose_extension_host().await;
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
    let retained = services
        .extension_host_bridge()
        .expect("disposed handle stays observable");
    assert!(Arc::ptr_eq(&retained, &bridge));
    assert!(retained.is_disposed());
    wait_process_exits(pid).await;
    assert!(
        leftover_bootstrap_scripts(&fixture.runtime_dir).is_empty(),
        "bootstrap script must be removed: {:?}",
        leftover_bootstrap_scripts(&fixture.runtime_dir)
    );

    services.dispose_extension_host().await;
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(hub.listener_count(), 0);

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

    let error = services
        .start_extension_host()
        .await
        .expect_err("a disposed host cannot be restarted");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(error.to_string().contains("disposed"), "{error}");
    assert_eq!(hub.listener_count(), 0);
}

#[tokio::test]
async fn missing_node_start_fails_closed_records_last_error_and_dispose_is_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path().join("base"));
    let runtime_dir = dir.path().join("extension-host-runtime");
    let mut options = enabled_options(&runtime_dir);
    options.node_binary = Some(dir.path().join("definitely-missing-node-binary"));
    let services = HostServices::with_options(
        HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_extension_host(options),
    )
    .expect("host services");
    let gateway = Arc::clone(services.extension_host());

    assert_eq!(services.extension_host_hub().listener_count(), 1);
    let error = services
        .start_extension_host()
        .await
        .expect_err("missing node must fail");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.to_lowercase().contains("node"), "{message}");
    assert!(
        message.contains("WITCODE_NODE_BINARY") || message.contains("PATH"),
        "error must carry a actionable hint: {message}"
    );
    assert!(services.extension_host_bridge().is_none());
    let last_error = services
        .extension_host_last_error()
        .expect("last error must be recorded");
    assert_eq!(last_error, message);
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert!(gateway
        .status()
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("extension host start failed"));
    assert_eq!(
        services.extension_host_hub().listener_count(),
        1,
        "fallback reload listener must be restored after a failed start"
    );
    assert!(
        !runtime_dir.exists(),
        "node preflight failure must not create the runtime directory"
    );

    // dispose without a bridge is idempotent, drops the fallback listener and
    // prevents later starts.
    services.dispose_extension_host().await;
    assert_eq!(services.extension_host_hub().listener_count(), 0);
    services.dispose_extension_host().await;
    let error = services
        .start_extension_host()
        .await
        .expect_err("disposed host must refuse start");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(error.to_string().contains("disposed"), "{error}");
    assert!(services.extension_host_bridge().is_none());
    assert_eq!(services.extension_host_hub().listener_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_dir_failure_is_structured_and_retry_starts_fresh_supervisor() {
    require_node();
    let fixture = setup_fixture("services-retry", PLUGIN_NAME);
    let plugin_id = fixture.plugin_id.clone();
    std::fs::write(&fixture.runtime_dir, "not a directory").expect("write blocking file");
    let services = build_services(&fixture, enabled_options(&fixture.runtime_dir));
    let gateway = Arc::clone(services.extension_host());
    let hub = Arc::clone(services.extension_host_hub());

    let error = services
        .start_extension_host()
        .await
        .expect_err("blocked runtime dir must fail");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(error.to_string().contains("runtime directory"), "{error}");
    assert!(services.extension_host_bridge().is_none());
    let last_error = services.extension_host_last_error().expect("last error");
    assert!(last_error.contains("runtime directory"), "{last_error}");
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert!(gateway
        .status()
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("extension host start failed"));
    assert_eq!(hub.listener_count(), 1, "fallback restored for retry");

    // Fix the external condition and retry on the same HostServices instance:
    // the failed attempt must not leave a half-started supervisor behind.
    std::fs::remove_file(&fixture.runtime_dir).expect("remove blocking file");
    let bridge = services
        .start_extension_host()
        .await
        .expect("retry must start a fresh supervisor");
    assert!(services.extension_host_bridge().is_some());
    assert!(!bridge.is_disposed());
    assert!(
        services.extension_host_last_error().is_none(),
        "successful start clears last_error"
    );
    assert_eq!(gateway.status().state, ExtensionHostState::Running);
    assert_eq!(gateway.status().gen, 1);
    assert!(gateway.is_attached());
    assert_eq!(
        hub.listener_count(),
        1,
        "bridge listener only after successful retry"
    );

    wait_plugin_active(&gateway, &plugin_id).await;
    let pid = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value") as u32;

    services.dispose_extension_host().await;
    assert!(bridge.is_disposed());
    assert_eq!(hub.listener_count(), 0);
    wait_process_exits(pid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_request_when_not_started_starts_host_and_retries_after_failure() {
    require_node();
    let fixture = setup_fixture("services-reload", PLUGIN_NAME);
    let plugin_id = fixture.plugin_id.clone();
    std::fs::write(&fixture.runtime_dir, "not a directory").expect("write blocking file");
    let services = build_services(&fixture, enabled_options(&fixture.runtime_dir));
    let gateway = Arc::clone(services.extension_host());
    let hub = Arc::clone(services.extension_host_hub());

    assert!(services.extension_host_bridge().is_none());
    assert_eq!(hub.listener_count(), 1, "fallback listener before start");

    // UI reload while the host is not started: the fallback listener attempts
    // start (here failing on the blocked runtime dir) and answers fail-closed.
    let gateway_for_reload = Arc::clone(&gateway);
    let first_reload = tokio::task::spawn_blocking(move || gateway_for_reload.reload())
        .await
        .expect("join reload");
    let error = first_reload.expect_err("reload must fail while runtime_dir is blocked");
    assert_eq!(error.code.as_deref(), Some("host-unavailable"));
    assert!(
        error.message.contains("extension host"),
        "unexpected error: {error:?}"
    );
    assert!(services.extension_host_bridge().is_none());
    assert!(services
        .extension_host_last_error()
        .is_some_and(|message| message.contains("runtime directory")));
    assert!(!gateway.is_attached());
    assert_eq!(hub.listener_count(), 1, "fallback restored after failure");

    // Fix the condition; reload retries start and then reloads the fresh host.
    std::fs::remove_file(&fixture.runtime_dir).expect("remove blocking file");
    let gateway_for_reload = Arc::clone(&gateway);
    let second_reload = tokio::task::spawn_blocking(move || gateway_for_reload.reload())
        .await
        .expect("join reload");
    second_reload.expect("reload after fix must start and reload the extension host");

    wait_for_condition(
        "host running generation >= 2 after reload-triggered start",
        Duration::from_secs(15),
        || {
            gateway.is_attached()
                && gateway.status().state == ExtensionHostState::Running
                && gateway.status().gen >= 2
        },
    )
    .await;
    let bridge = services
        .extension_host_bridge()
        .expect("bridge handle after reload-triggered start");
    assert!(!bridge.is_disposed());
    assert!(services.extension_host_last_error().is_none());
    assert_eq!(
        hub.listener_count(),
        1,
        "bridge listener only while running (no duplicate fallback responder)"
    );

    wait_plugin_active(&gateway, &plugin_id).await;
    let pid = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value") as u32;

    services.dispose_extension_host().await;
    assert!(bridge.is_disposed());
    wait_process_exits(pid).await;
    assert_eq!(hub.listener_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_settings_from_setting_service_reach_extension_host_node_env() {
    require_node();
    let fixture = setup_fixture("services-proxy", ENV_PLUGIN_NAME);
    let plugin_id = fixture.plugin_id.clone();
    let mut options = enabled_options(&fixture.runtime_dir);
    // `network: None` reads httpProxy/httpProxyNoProxy/httpProxyCaCertPath from SettingService.
    options.network = None;
    let services = build_services(&fixture, options);
    services
        .setting_service
        .update(
            &json!({
                "httpProxy": "127.0.0.1:7890",
                "httpProxyNoProxy": "localhost,127.0.0.1",
                "httpProxyCaCertPath": "C:/certs/extension-host-ca.pem"
            }),
            None,
        )
        .await
        .expect("update proxy settings");

    let bridge = services
        .start_extension_host()
        .await
        .expect("start extension host with proxy settings");
    let gateway = Arc::clone(services.extension_host());
    let hub = Arc::clone(services.extension_host_hub());
    assert_eq!(gateway.status().state, ExtensionHostState::Running);

    wait_plugin_active(&gateway, &plugin_id).await;
    let env = execute_command(&gateway, &format!("{plugin_id}/proxy-env"), None)
        .await
        .expect("proxy-env command");
    assert_eq!(env["httpProxy"], "http://127.0.0.1:7890", "{env}");
    assert_eq!(env["httpsProxy"], "http://127.0.0.1:7890", "{env}");
    assert_eq!(env["noProxy"], "localhost,127.0.0.1", "{env}");
    assert_eq!(env["caCert"], "C:/certs/extension-host-ca.pem", "{env}");
    let pid = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value") as u32;

    services.dispose_extension_host().await;
    assert!(bridge.is_disposed());
    assert_eq!(hub.listener_count(), 0);
    wait_process_exits(pid).await;
}

#[test]
fn start_extension_host_requires_tokio_runtime_without_panicking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path().join("base"));
    let services = HostServices::with_options(
        HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_extension_host(enabled_options(&dir.path().join("runtime"))),
    )
    .expect("host services");

    let outcome = poll_once(services.start_extension_host())
        .expect("start outside a runtime must resolve with an error, not hang");
    let error = outcome.expect_err("start outside a Tokio runtime must fail");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(
        error.to_string().contains("Tokio runtime"),
        "error must explain the missing runtime: {error}"
    );
    assert!(services.extension_host_bridge().is_none());
    assert!(services
        .extension_host_last_error()
        .is_some_and(|message| message.contains("Tokio runtime")));

    let disposed = poll_once(services.dispose_extension_host());
    assert!(
        disposed.is_some(),
        "dispose without a started bridge must resolve immediately outside a runtime"
    );
    assert_eq!(services.extension_host_hub().listener_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_during_start_cancels_before_bridge_is_stored() {
    require_node();
    let fixture = setup_fixture("services-dispose-during-start", PLUGIN_NAME);
    // `network: None` forces the settings read inside `build_bridge_config`, so
    // dispose lands while the start future is still awaiting it.
    let mut options = enabled_options(&fixture.runtime_dir);
    options.network = None;
    let services = build_services(&fixture, options);
    let gateway = Arc::clone(services.extension_host());
    let hub = Arc::clone(services.extension_host_hub());

    let (start_result, ()) = tokio::join!(services.start_extension_host(), async {
        tokio::task::yield_now().await;
        services.dispose_extension_host().await;
    });
    let error = start_result.expect_err("dispose must cancel the in-flight start");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(error.to_string().contains("disposed"), "{error}");
    assert!(services.extension_host_bridge().is_none());
    assert_eq!(hub.listener_count(), 0);
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(
        gateway.status().reason.as_deref(),
        Some("extension host disposed")
    );
    assert!(services
        .extension_host_last_error()
        .is_some_and(|message| message.contains("disposed")));

    // A disposed controller refuses to restart with the same consistent error
    // and does not overwrite last_error.
    let last_error = services.extension_host_last_error();
    let error = services
        .start_extension_host()
        .await
        .expect_err("disposed host must refuse start");
    assert!(error.to_string().contains("disposed"), "{error}");
    assert_eq!(services.extension_host_last_error(), last_error);

    // Idempotent second dispose keeps the terminal status.
    services.dispose_extension_host().await;
    assert_eq!(hub.listener_count(), 0);
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(
        gateway.status().reason.as_deref(),
        Some("extension host disposed")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_cancels_in_flight_bridge_start_and_kills_child() {
    require_node();
    let fixture = setup_fixture("services-cancel-bridge-start", PLUGIN_NAME);
    // `network: Some(...)` makes `build_bridge_config` synchronous, so `start`
    // reaches `ExtensionHostBridge::start_internal` (spawns Node, registers the
    // hub listener, awaits init) on its first poll; dispose then cancels the
    // in-flight startup through the controller's watch channel.
    let services = build_services(&fixture, enabled_options(&fixture.runtime_dir));
    let gateway = Arc::clone(services.extension_host());
    let hub = Arc::clone(services.extension_host_hub());

    let (start_result, ()) = tokio::join!(services.start_extension_host(), async {
        services.dispose_extension_host().await;
    });
    let error = start_result.expect_err("dispose must cancel the in-flight bridge start");
    assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
    assert!(error.to_string().contains("disposed"), "{error}");
    assert!(services.extension_host_bridge().is_none());
    assert_eq!(hub.listener_count(), 0);
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(
        gateway.status().reason.as_deref(),
        Some("extension host disposed")
    );
    // The child process is killed and its materialized bootstrap script removed.
    wait_for_condition(
        "cancelled bridge start removes its bootstrap script",
        Duration::from_secs(10),
        || leftover_bootstrap_scripts(&fixture.runtime_dir).is_empty(),
    )
    .await;
}

#[tokio::test]
async fn failed_start_emits_single_stopped_and_no_bridge_dispose_publishes_disposed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path().join("base"));
    let runtime_dir = dir.path().join("extension-host-runtime");
    let mut options = enabled_options(&runtime_dir);
    options.node_binary = Some(dir.path().join("definitely-missing-node-binary"));
    let services = HostServices::with_options(
        HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_extension_host(options),
    )
    .expect("host services");
    let gateway = Arc::clone(services.extension_host());
    let statuses = Arc::new(Mutex::new(Vec::<ExtensionHostStatus>::new()));
    let sink = Arc::clone(&statuses);
    let _subscription = gateway.subscribe_status(Arc::new(move |status| {
        sink.lock().unwrap().push(status);
    }));

    let error = services
        .start_extension_host()
        .await
        .expect_err("missing node must fail");
    let last_error = services.extension_host_last_error();
    assert!(last_error.is_some(), "{error:?}");
    {
        let stopped: Vec<ExtensionHostStatus> = statuses
            .lock()
            .unwrap()
            .iter()
            .filter(|status| status.state == ExtensionHostState::Stopped)
            .cloned()
            .collect();
        assert_eq!(
            stopped.len(),
            1,
            "preflight failure must emit exactly one stopped event: {stopped:?}"
        );
        assert!(stopped[0]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("extension host start failed"));
    }

    // Disposing without a bridge publishes the terminal `disposed` reason and
    // emits one stopped event; repeated dispose is idempotent and emits nothing.
    services.dispose_extension_host().await;
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert_eq!(
        gateway.status().reason.as_deref(),
        Some("extension host disposed")
    );
    let stopped_count = statuses
        .lock()
        .unwrap()
        .iter()
        .filter(|status| status.state == ExtensionHostState::Stopped)
        .count();
    assert_eq!(stopped_count, 2, "dispose without bridge must emit stopped");

    services.dispose_extension_host().await;
    let stopped_count_after = statuses
        .lock()
        .unwrap()
        .iter()
        .filter(|status| status.state == ExtensionHostState::Stopped)
        .count();
    assert_eq!(
        stopped_count_after, stopped_count,
        "second dispose must not emit a duplicate stopped event"
    );
    // Disposed early-return keeps the recorded start failure without writing a
    // new error.
    let error = services
        .start_extension_host()
        .await
        .expect_err("disposed host must refuse start");
    assert!(error.to_string().contains("disposed"), "{error}");
    assert_eq!(services.extension_host_last_error(), last_error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_during_start_is_answered_without_hub_timeout() {
    require_node();
    let fixture = setup_fixture("services-reload-during-start", PLUGIN_NAME);
    let plugin_id = fixture.plugin_id.clone();
    let services = Arc::new(build_services(
        &fixture,
        enabled_options(&fixture.runtime_dir),
    ));
    // Short hub timeout so a silently dropped request fails fast instead of
    // hanging for the production 30 s.
    services
        .extension_host_hub()
        .set_timeout(Duration::from_secs(4));
    let gateway = Arc::clone(services.extension_host());

    let start_services = Arc::clone(&services);
    let start_task = tokio::spawn(async move { start_services.start_extension_host().await });
    tokio::task::yield_now().await;
    let gateway_for_reload = Arc::clone(&gateway);
    let reload_result = tokio::task::spawn_blocking(move || gateway_for_reload.reload())
        .await
        .expect("join reload");
    if let Err(error) = &reload_result {
        assert_ne!(
            error.code.as_deref(),
            Some("timeout"),
            "reload during startup must not time out: {error:?}"
        );
    }

    let bridge = start_task
        .await
        .expect("join start")
        .expect("explicit start succeeds");
    assert!(!bridge.is_disposed());
    wait_for_condition(
        "extension host running after start/reload race",
        Duration::from_secs(15),
        || gateway.is_attached() && gateway.status().state == ExtensionHostState::Running,
    )
    .await;
    wait_plugin_active(&gateway, &plugin_id).await;
    let pid = execute_command(&gateway, &format!("{plugin_id}/pid"), None)
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value") as u32;

    services.dispose_extension_host().await;
    assert!(bridge.is_disposed());
    assert_eq!(services.extension_host_hub().listener_count(), 0);
    wait_process_exits(pid).await;
}
