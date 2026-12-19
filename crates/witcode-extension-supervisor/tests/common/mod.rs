#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value as Json};
use witcode_extension_supervisor::{
    load_plugin_declaration, CapabilityFuture, CapabilityHost, Declarations, ExtensionDeclaration,
    ExtensionError, ExtensionHostState, ExtensionHostStatus, ExtensionSupervisor, SupervisorConfig,
    SupervisorError,
};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "witcode-ext-supervisor-test-{}-{label}-{counter}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

pub fn fixture_root(name: &str) -> PathBuf {
    let raw = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/fixtures/extension-supervisor")
        .join(name);
    let canonical = fs::canonicalize(&raw)
        .unwrap_or_else(|error| panic!("fixture missing at {}: {error}", raw.display()));
    strip_verbatim(canonical)
}

pub fn demo_declaration(data_root: &Path) -> ExtensionDeclaration {
    load_plugin_declaration(
        &fixture_root("demo-plugin"),
        None,
        Some(&data_root.join("demo-data")),
    )
    .expect("demo fixture manifest")
}

pub fn broken_declaration(data_root: &Path) -> ExtensionDeclaration {
    load_plugin_declaration(
        &fixture_root("broken-plugin"),
        None,
        Some(&data_root.join("broken-data")),
    )
    .expect("broken fixture manifest")
}

pub fn demo_declarations(data_root: &Path) -> Declarations {
    Declarations::new(vec![demo_declaration(data_root)])
}

/// Supervisor defaults tuned for tests: fast restart backoff, no periodic
/// liveness probes unless a test overrides `probe_interval`.
pub fn test_config(temp: &TempDir) -> SupervisorConfig {
    SupervisorConfig {
        runtime_dir: Some(temp.join("runtime")),
        request_timeout: Duration::from_secs(5),
        init_timeout: Duration::from_secs(5),
        dispose_timeout: Duration::from_millis(500),
        probe_interval: Duration::from_secs(30),
        probe_max_misses: 3,
        crash_window: Duration::from_secs(60),
        restart_backoff: vec![
            Duration::from_millis(50),
            Duration::from_millis(80),
            Duration::from_millis(120),
        ],
        ..SupervisorConfig::default()
    }
}

#[derive(Debug, Clone)]
pub struct CallRecord {
    pub plugin_id: String,
    pub capability_id: String,
    pub input: Json,
}

#[derive(Debug, Clone)]
pub struct SubscribeRecord {
    pub plugin_id: String,
    pub capability_id: String,
    pub subscription_id: String,
    pub input: Json,
}

#[derive(Debug)]
pub struct MockHost {
    calls: Mutex<Vec<CallRecord>>,
    subscriptions: Mutex<Vec<SubscribeRecord>>,
    unsubscribes: Mutex<Vec<String>>,
    available: AtomicBool,
}

impl MockHost {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            subscriptions: Mutex::new(Vec::new()),
            unsubscribes: Mutex::new(Vec::new()),
            available: AtomicBool::new(true),
        })
    }

    pub fn as_host(self: &Arc<Self>) -> Arc<dyn CapabilityHost> {
        self.clone()
    }

    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::SeqCst);
    }

    pub fn calls(&self) -> Vec<CallRecord> {
        self.calls.lock().expect("calls lock").clone()
    }

    pub fn calls_for(&self, capability_id: &str) -> Vec<CallRecord> {
        self.calls()
            .into_iter()
            .filter(|record| record.capability_id == capability_id)
            .collect()
    }

    pub fn subscribe_records(&self) -> Vec<SubscribeRecord> {
        self.subscriptions
            .lock()
            .expect("subscriptions lock")
            .clone()
    }

    pub fn unsubscribes(&self) -> Vec<String> {
        self.unsubscribes.lock().expect("unsubscribes lock").clone()
    }
}

impl CapabilityHost for MockHost {
    fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    fn call<'a>(
        &'a self,
        plugin_id: &'a str,
        capability_id: &'a str,
        input: &'a Json,
    ) -> CapabilityFuture<'a, Result<Json, ExtensionError>> {
        Box::pin(async move {
            self.calls.lock().expect("calls lock").push(CallRecord {
                plugin_id: plugin_id.to_owned(),
                capability_id: capability_id.to_owned(),
                input: input.clone(),
            });
            if input.get("fail").and_then(Json::as_bool) == Some(true) {
                return Err(ExtensionError::new(
                    "internal",
                    format!("mock host failure for {capability_id}"),
                ));
            }
            let value = match capability_id {
                "context.get" => json!({ "pluginId": plugin_id, "context": input }),
                "notifications.show" => json!({
                    "shown": true,
                    "title": input.get("title"),
                    "body": input.get("body"),
                }),
                "sessions.listSessions" => json!({ "sessions": [{ "id": "session-1" }] }),
                "sessions.readRows" => json!({ "rows": [] }),
                "views.open" => json!({ "opened": true }),
                _ => json!({
                    "capability": capability_id,
                    "pluginId": plugin_id,
                    "input": input,
                }),
            };
            Ok(value)
        })
    }

    fn subscribe<'a>(
        &'a self,
        plugin_id: &'a str,
        capability_id: &'a str,
        subscription_id: &'a str,
        input: &'a Json,
    ) -> CapabilityFuture<'a, Result<(), ExtensionError>> {
        Box::pin(async move {
            self.subscriptions
                .lock()
                .expect("subscriptions lock")
                .push(SubscribeRecord {
                    plugin_id: plugin_id.to_owned(),
                    capability_id: capability_id.to_owned(),
                    subscription_id: subscription_id.to_owned(),
                    input: input.clone(),
                });
            Ok(())
        })
    }

    fn unsubscribe<'a>(
        &'a self,
        subscription_id: &'a str,
    ) -> CapabilityFuture<'a, Result<(), ExtensionError>> {
        Box::pin(async move {
            self.unsubscribes
                .lock()
                .expect("unsubscribes lock")
                .push(subscription_id.to_owned());
            Ok(())
        })
    }
}

pub async fn start_supervisor(
    _temp: &TempDir,
    config: SupervisorConfig,
    host: Arc<dyn CapabilityHost>,
    declarations: Declarations,
) -> ExtensionSupervisor {
    let supervisor = ExtensionSupervisor::new(config, host).expect("create supervisor");
    supervisor
        .set_declarations(&declarations)
        .await
        .expect("set declarations");
    supervisor.start().await.expect("start supervisor");
    supervisor
}

pub async fn start_demo(
    temp: &TempDir,
    config: SupervisorConfig,
    mock: &Arc<MockHost>,
) -> ExtensionSupervisor {
    let declarations = demo_declarations(temp.path());
    let supervisor = start_supervisor(temp, config, mock.as_host(), declarations).await;
    wait_plugin_active(&supervisor, "demo-plugin").await;
    supervisor
}

pub async fn wait_for<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check().await {
            return value;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_until<F>(what: &str, timeout: Duration, mut predicate: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_status<F>(
    supervisor: &ExtensionSupervisor,
    what: &str,
    timeout: Duration,
    mut predicate: F,
) -> ExtensionHostStatus
where
    F: FnMut(&ExtensionHostStatus) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let status = supervisor.status();
        if predicate(&status) {
            return status;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}; last status = {status:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_running_generation(
    supervisor: &ExtensionSupervisor,
    generation: u64,
    timeout: Duration,
) -> ExtensionHostStatus {
    wait_status(
        supervisor,
        &format!("running generation {generation}"),
        timeout,
        |status| status.state == ExtensionHostState::Running && status.gen == generation,
    )
    .await
}

fn extension_entry(supervisor: &ExtensionSupervisor, plugin_id: &str) -> Option<Json> {
    supervisor
        .contribution_snapshot()?
        .get("extensions")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("pluginId").and_then(Json::as_str) == Some(plugin_id))
        .cloned()
}

pub async fn wait_plugin_active(supervisor: &ExtensionSupervisor, plugin_id: &str) {
    wait_for(
        &format!("plugin {plugin_id} active"),
        Duration::from_secs(15),
        || async {
            match extension_entry(supervisor, plugin_id) {
                Some(entry) if entry.get("state").and_then(Json::as_str) == Some("active") => {
                    Some(())
                }
                _ => None,
            }
        },
    )
    .await;
}

pub async fn wait_plugin_state(
    supervisor: &ExtensionSupervisor,
    plugin_id: &str,
    state: &str,
) -> Json {
    wait_for(
        &format!("plugin {plugin_id} state {state}"),
        Duration::from_secs(15),
        || async {
            match extension_entry(supervisor, plugin_id) {
                Some(entry) if entry.get("state").and_then(Json::as_str) == Some(state) => {
                    Some(entry)
                }
                _ => None,
            }
        },
    )
    .await
}

pub async fn run_local(
    supervisor: &ExtensionSupervisor,
    plugin_id: &str,
    local_id: &str,
    args: Option<Json>,
) -> Result<Json, SupervisorError> {
    let mut input = json!({
        "commandId": format!("{plugin_id}/{local_id}"),
        "scope": { "kind": "app" },
    });
    if let Some(args) = args {
        input["args"] = args;
    }
    supervisor.execute_command(input).await
}

pub async fn run_demo(
    supervisor: &ExtensionSupervisor,
    local_id: &str,
    args: Option<Json>,
) -> Result<Json, SupervisorError> {
    run_local(supervisor, "demo-plugin", local_id, args).await
}

pub fn rpc_code(error: &SupervisorError) -> Option<&str> {
    match error {
        SupervisorError::Rpc { code, .. } => Some(code.as_str()),
        _ => None,
    }
}

pub fn log_messages(supervisor: &ExtensionSupervisor) -> String {
    supervisor
        .get_logs(None)
        .entries
        .iter()
        .map(|entry| {
            format!(
                "{:?} {} {}",
                entry.level,
                entry.plugin_id.as_deref().unwrap_or("-"),
                entry.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
