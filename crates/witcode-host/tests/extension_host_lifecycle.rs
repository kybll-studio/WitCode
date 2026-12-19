//! Lifecycle regression tests for `ExtensionHostBridge` (G1 A3–A4/A5 review fixes):
//! bridge Drop without `dispose()`, single-instance start claims and concurrent
//! `dispose()` callers waiting for the first cleanup to finish.
//!
//! These tests require a real Node.js runtime on `PATH` (or `WITCODE_NODE_BINARY`)
//! and hard-fail when it is missing, matching `extension_supervisor_wiring.rs`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as Json};
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionOptions,
    ExtensionRuntime, PluginStore,
};
use witcode_host::extensions::backend::{
    ExtensionHostBridge, ExtensionHostBridgeConfig, ExtensionSessionWorkspaceResolver,
    HostChannelHub, HostExtensionHostGateway,
};
use witcode_host::HostError;
use witcode_storage::paths::WitcodePaths;

const PLUGIN_NAME: &str = "bridge-probe-plugin";

const SLOW_DEACTIVATE_EXTENSION_JS: &str = r#"
export function activate(ctx) {
  ctx.commands.register("pid", () => ({ pid: process.pid }));
  ctx.log.info(`slow-deactivate plugin activated (pid=${process.pid})`);
}

export async function deactivate() {
  await new Promise((resolve) => setTimeout(resolve, 700));
}
"#;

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
            "witcode-host-lifecycle-{label}-{}-{nanos}-{counter}",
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

fn setup_fixture(label: &str, extension_js: Option<&str>) -> Fixture {
    let temp = TempDir::new(label);
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let plugin_dir = temp.join("plugins").join(PLUGIN_NAME);
    copy_dir_all(&fixture_plugin_source(), &plugin_dir);
    if let Some(source) = extension_js {
        std::fs::write(plugin_dir.join("extension.js"), source).expect("write extension.js");
    }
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

fn bridge_config(temp: &TempDir, dispose_timeout: Duration) -> ExtensionHostBridgeConfig {
    ExtensionHostBridgeConfig {
        enabled: true,
        node_binary: None,
        runtime_dir: Some(temp.join("extension-host-runtime")),
        network: Default::default(),
        request_timeout: Some(Duration::from_secs(5)),
        init_timeout: Some(Duration::from_secs(10)),
        dispose_timeout: Some(dispose_timeout),
        probe_interval: Some(Duration::from_secs(30)),
        probe_max_misses: Some(3),
        crash_window: Some(Duration::from_secs(60)),
        restart_backoff: Some(vec![
            Duration::from_millis(40),
            Duration::from_millis(60),
            Duration::from_millis(80),
        ]),
        session_workspace_resolver: None::<Arc<dyn ExtensionSessionWorkspaceResolver>>,
        preinstalled_environment: None,
    }
}

async fn execute_command_with_args(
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

async fn execute_command(
    gateway: &Arc<HostExtensionHostGateway>,
    command_id: &str,
) -> Result<Json, ExtensionHostError> {
    execute_command_with_args(gateway, command_id, None).await
}

async fn read_pid(gateway: &Arc<HostExtensionHostGateway>, plugin_id: &str) -> u32 {
    execute_command(gateway, &format!("{plugin_id}/pid"))
        .await
        .expect("pid command")["pid"]
        .as_u64()
        .expect("pid value") as u32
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
    let deadline = Instant::now() + Duration::from_secs(8);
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
async fn dropping_bridge_without_dispose_stops_node_and_releases_runtime() {
    let fixture = setup_fixture("drop", None);
    let hub = make_hub();
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
    let runtime = make_runtime(&fixture, &gateway);
    let weak_runtime = Arc::downgrade(&runtime);
    let plugin_id = fixture.plugin_id.clone();

    let bridge = ExtensionHostBridge::start(
        bridge_config(&fixture.temp, Duration::from_millis(800)),
        runtime,
        Arc::clone(&gateway),
    )
    .await
    .expect("start bridge");
    wait_plugin_active(&gateway, &plugin_id).await;
    let pid = read_pid(&gateway, &plugin_id).await;

    // Drop without calling dispose(): the capability host must clear its
    // supervisor handle so the last handle drop sends Shutdown to the actor.
    drop(bridge);

    wait_process_exits(pid).await;
    wait_for_condition(
        "gateway detached and stopped after bridge drop",
        Duration::from_secs(5),
        || {
            !gateway.is_attached()
                && gateway.status().state == ExtensionHostState::Stopped
                && gateway
                    .status()
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("dropped")
        },
    )
    .await;
    assert_eq!(hub.listener_count(), 0);
    wait_for_condition(
        "runtime released after actor exit",
        Duration::from_secs(5),
        || weak_runtime.upgrade().is_none(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_bridge_starts_are_rejected_without_duplicate_supervisors() {
    let fixture = setup_fixture("claim", None);
    let hub = make_hub();
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
    let runtime = make_runtime(&fixture, &gateway);
    let plugin_id = fixture.plugin_id.clone();
    let config = bridge_config(&fixture.temp, Duration::from_millis(800));

    let (first, second) = tokio::join!(
        ExtensionHostBridge::start(config.clone(), Arc::clone(&runtime), Arc::clone(&gateway)),
        ExtensionHostBridge::start(config.clone(), Arc::clone(&runtime), Arc::clone(&gateway)),
    );
    let (bridge, rejected) = match (first, second) {
        (Ok(bridge), Err(error)) | (Err(error), Ok(bridge)) => (bridge, error),
        (Ok(_), Ok(_)) => panic!("two concurrent starts must not both succeed"),
        (Err(first), Err(second)) => {
            panic!("concurrent starts failed unexpectedly: {first:?} / {second:?}")
        }
    };
    assert!(
        matches!(rejected, HostError::Configuration(_)),
        "{rejected:?}"
    );
    assert!(
        rejected.to_string().contains("already starting or running"),
        "{rejected}"
    );
    assert_eq!(hub.listener_count(), 1);
    wait_plugin_active(&gateway, &plugin_id).await;
    let pid = read_pid(&gateway, &plugin_id).await;

    let repeated = ExtensionHostBridge::start(config, Arc::clone(&runtime), Arc::clone(&gateway))
        .await
        .expect_err("repeated start while running must be rejected");
    assert!(repeated.to_string().contains("already starting or running"));
    assert_eq!(hub.listener_count(), 1);
    assert_eq!(read_pid(&gateway, &plugin_id).await, pid);

    bridge.dispose().await;
    wait_process_exits(pid).await;
    assert_eq!(hub.listener_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_dispose_callers_wait_for_cleanup_completion() {
    let fixture = setup_fixture("concurrent-dispose", Some(SLOW_DEACTIVATE_EXTENSION_JS));
    let hub = make_hub();
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
    let runtime = make_runtime(&fixture, &gateway);
    let weak_runtime = Arc::downgrade(&runtime);
    let plugin_id = fixture.plugin_id.clone();

    let bridge = ExtensionHostBridge::start(
        bridge_config(&fixture.temp, Duration::from_secs(2)),
        runtime,
        Arc::clone(&gateway),
    )
    .await
    .expect("start bridge");
    wait_plugin_active(&gateway, &plugin_id).await;
    let pid = read_pid(&gateway, &plugin_id).await;

    let first_bridge = Arc::clone(&bridge);
    let first = tokio::spawn(async move {
        first_bridge.dispose().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    bridge.dispose().await;
    let waited = started.elapsed();

    // The first dispose is still inside the 700ms deactivate window; a second
    // caller must wait for it instead of returning while Node is still alive.
    assert!(
        waited >= Duration::from_millis(250),
        "second dispose returned before cleanup completed: {waited:?}"
    );
    assert_eq!(hub.listener_count(), 0);
    assert!(!gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert!(gateway
        .status()
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("disposed"));
    first.await.expect("join first dispose");
    wait_process_exits(pid).await;
    drop(bridge);
    wait_for_condition(
        "runtime and actor released after explicit dispose and drop",
        Duration::from_secs(5),
        || weak_runtime.upgrade().is_none(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuilt_bridge_continues_log_sequence_on_same_gateway() {
    let fixture = setup_fixture("rebuild-logs", None);
    let hub = make_hub();
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
    let runtime = make_runtime(&fixture, &gateway);
    let plugin_id = fixture.plugin_id.clone();

    let first = ExtensionHostBridge::start(
        bridge_config(&fixture.temp, Duration::from_millis(800)),
        Arc::clone(&runtime),
        Arc::clone(&gateway),
    )
    .await
    .expect("first bridge");
    wait_plugin_active(&gateway, &plugin_id).await;
    execute_command_with_args(
        &gateway,
        &format!("{plugin_id}/log"),
        Some(json!({ "message": "first-bridge-log" })),
    )
    .await
    .expect("first bridge log command");
    wait_for_condition("first bridge log forwarded", Duration::from_secs(5), || {
        first.logs(None).is_ok_and(|page| {
            page["entries"].as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry["message"].as_str() == Some("first-bridge-log"))
            })
        })
    })
    .await;
    let baseline = first.logs(None).expect("first bridge logs")["lastSeq"]
        .as_u64()
        .expect("baseline lastSeq");
    assert!(baseline >= 1, "baseline must cover first bridge logs");

    first.dispose().await;
    drop(first);
    assert_eq!(hub.listener_count(), 0);

    let second = ExtensionHostBridge::start(
        bridge_config(&fixture.temp, Duration::from_millis(800)),
        runtime,
        Arc::clone(&gateway),
    )
    .await
    .expect("second bridge");
    wait_plugin_active(&gateway, &plugin_id).await;
    execute_command_with_args(
        &gateway,
        &format!("{plugin_id}/log"),
        Some(json!({ "message": "second-bridge-log" })),
    )
    .await
    .expect("second bridge log command");

    wait_for_condition(
        "second bridge log visible through sinceSeq",
        Duration::from_secs(5),
        || {
            second.logs(Some(baseline)).is_ok_and(|page| {
                page["entries"].as_array().is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry["message"].as_str() == Some("second-bridge-log"))
                })
            })
        },
    )
    .await;
    let page = second
        .logs(Some(baseline))
        .expect("incremental logs after rebuild");
    let entries = page["entries"].as_array().expect("log entries");
    assert!(entries.iter().any(|entry| {
        entry["message"].as_str() == Some("second-bridge-log")
            && entry["seq"].as_u64().is_some_and(|seq| seq > baseline)
    }));
    assert!(page["lastSeq"].as_u64().unwrap_or(0) > baseline);

    second.dispose().await;
    drop(second);
    wait_for_condition(
        "listener removed after second bridge dispose",
        Duration::from_secs(5),
        || hub.listener_count() == 0,
    )
    .await;
}
