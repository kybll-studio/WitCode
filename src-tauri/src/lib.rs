//! WitCode desktop shell (Tauri 2).
//!
//! Bridges the upstream `@witcode/rpc` `ChannelClient` running in the webview to
//! the Rust `witcode-rpc` `ChannelServer`:
//!
//! - `witcode_rpc_open` allocates a connection id, creates a `ChannelServer` with
//!   a frame sink that emits base64 frames on the `witcode://rpc-frame` event, and
//!   sends the initial `Initialize` response frame once the connection is wired.
//! - `witcode_rpc_send` decodes one base64 request frame and feeds it to the
//!   connection's server; responses and events are emitted asynchronously on
//!   `witcode://rpc-frame` as `{ connectionId, frame }`.
//! - `witcode_rpc_close` drops the connection and disposes its server state.
//! - `witcode_platform_call` / `witcode_platform_subscribe` / `witcode_platform_unsubscribe`
//!   dispatch IPlatformService methods and events to the native platform bridge in
//!   `platform/`. Unsupported methods keep failing explicitly with
//!   `Platform method not implemented: <method>`.

mod host;
mod hub_peer;
pub mod platform;
mod sandbox_host;
#[cfg(target_os = "windows")]
mod tray;
mod update;

use std::collections::HashMap;
use std::future::Future;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;
use witcode_rpc::{ChannelServer, FrameSink};

use host::HostState;

// Lock the generated channel inventories against accidental drift.
const _: () = assert!(witcode_shared::SERVICE_CHANNELS.len() == 65);
const _: () = assert!(witcode_shared::PLATFORM_CHANNELS.len() == 177);

/// Event emitted by Rust with one base64 RPC frame, payload
/// `{ connectionId: string, frame: string }`.
pub const RPC_FRAME_EVENT: &str = "witcode://rpc-frame";

/// Event emitted by the platform bridge: payload
/// `{ subscriptionId: string, payload: unknown }`.
pub const PLATFORM_EVENT: &str = "witcode://platform-event";

/// Custom protocol serving plugin sandbox documents (relay shell + plugin HTML).
pub const PLUGIN_SANDBOX_SCHEME: &str = "witcode-sandbox";

const UNKNOWN_CHANNEL_TIMEOUT: Duration = Duration::from_millis(1000);

/// Per-connection context passed to RPC channel handlers.
#[derive(Debug, Clone, Default)]
pub struct RpcContext {
    pub client_mode: Option<String>,
}

struct RpcConnection {
    server: ChannelServer<RpcContext>,
}

/// Tauri managed state tracking open RPC connections by connection id.
#[derive(Default)]
pub struct RpcManager {
    connections: Mutex<HashMap<String, RpcConnection>>,
}

/// Response returned by `witcode_rpc_open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcOpenResponse {
    pub connection_id: String,
}

/// Response returned by `witcode_platform_subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformSubscribeResponse {
    pub subscription_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RpcFramePayload {
    connection_id: String,
    frame: String,
}

/// Payload contract for the reserved `witcode://platform-event` event.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformEventPayload {
    pub subscription_id: String,
    pub payload: serde_json::Value,
}

fn lock_connections(manager: &RpcManager) -> MutexGuard<'_, HashMap<String, RpcConnection>> {
    manager
        .connections
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn encode_rpc_frame(frame: &[u8]) -> String {
    STANDARD.encode(frame)
}

fn decode_rpc_frame(frame: &str) -> Result<Vec<u8>, String> {
    STANDARD
        .decode(frame.as_bytes())
        .map_err(|error| format!("invalid base64 RPC frame: {error}"))
}

/// Builds one RPC `ChannelServer` with every implemented host channel
/// registered. Initialization is deferred so the caller can store the
/// connection before `ready()` emits the `Initialize` frame.
fn registered_rpc_server(
    services: &witcode_host::HostServices,
    sink: FrameSink,
    context: RpcContext,
) -> ChannelServer<RpcContext> {
    let server =
        ChannelServer::<RpcContext>::with_options(sink, context, UNKNOWN_CHANNEL_TIMEOUT, true);
    witcode_host::register_all(&server, services);
    server
}

/// Startup inputs extracted from the process argv (deep link protocol URL,
/// explicit `--open-workspace` directory, file-association attachment paths).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StartupLaunch {
    deep_link_url: Option<String>,
    workspace_path: Option<String>,
    attachment_paths: Vec<String>,
}

fn parse_startup_launch(args: &[String]) -> StartupLaunch {
    StartupLaunch {
        deep_link_url: platform::deeplink::extract_deep_link_url_from_args(args),
        workspace_path: platform::deeplink::extract_open_workspace_path_from_args(args),
        attachment_paths: platform::deeplink::extract_open_attachment_paths_from_args(args),
    }
}

/// Emits a platform event and, when nobody is subscribed yet, queues it for replay while holding
/// the platform event ordering lock across both operations. A concurrent subscription therefore
/// either registers before the emit (and receives the live event) or after the enqueue (and
/// replays it) — it can never observe "zero subscribers + empty queue".
fn emit_or_queue_locked<E, F>(
    manager: &platform::PlatformManager,
    event: &str,
    payload: serde_json::Value,
    emit: E,
    enqueue: F,
) -> usize
where
    E: FnOnce(&platform::PlatformManager, &str, serde_json::Value) -> usize,
    F: FnOnce(&mut platform::deeplink::PendingDeepLinks),
{
    let _order = platform::lock_platform_event_order();
    let count = emit(manager, event, payload);
    if count == 0 {
        enqueue(&mut manager.lock().pending_deep_links);
    }
    count
}

/// Routes startup argv inputs into the platform bridge without blocking the
/// setup hook or panicking on invalid input.
fn route_startup_launch(app: &AppHandle, launch: StartupLaunch) {
    let StartupLaunch {
        deep_link_url,
        workspace_path,
        attachment_paths,
    } = launch;

    // Explicit `--open-workspace` directory: validated local directory,
    // delivered via `onOpenWorkspacePath` (queued until a renderer
    // subscription exists). Mirrors upstream's open-workspace-arg handling.
    if let Some(path) = workspace_path {
        let trimmed = path.trim();
        if platform::deeplink::is_valid_local_workspace_directory(trimmed) {
            let manager = app.state::<platform::PlatformManager>();
            let path_for_queue = trimmed.to_owned();
            emit_or_queue_locked(
                &manager,
                "onOpenWorkspacePath",
                serde_json::Value::String(trimmed.to_owned()),
                |manager, event, payload| {
                    platform::emit_platform_event_locked(app, manager, event, payload)
                },
                |pending| pending.workspace_path = Some(path_for_queue),
            );
        } else {
            eprintln!("witcode: ignoring invalid --open-workspace path: {trimmed}");
        }
    }

    // Deep link (`witcode://...`): routed asynchronously once the app is ready.
    // `handle_deep_link_url` may run the external-workspace confirmation
    // dialog, so it must never block the setup thread or panic on failure.
    if let Some(raw) = deep_link_url {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) = platform::deeplink::handle_deep_link_url(&handle, &raw).await {
                eprintln!("witcode: failed to handle startup deep link: {error}");
            }
        });
    }

    // File-association launches: authorize preview paths and deliver via
    // `onOpenAttachmentPaths` (queued until a renderer subscription exists).
    if !attachment_paths.is_empty() {
        if let Err(error) =
            platform::deeplink::trigger_open_attachment_paths(app, &attachment_paths)
        {
            eprintln!("witcode: failed to route startup attachments: {error}");
        }
    }
}

/// Opens one RPC connection and returns its connection id.
#[tauri::command]
async fn witcode_rpc_open(
    state: State<'_, RpcManager>,
    host_state: State<'_, HostState>,
    app: AppHandle,
    client_mode: Option<String>,
) -> Result<RpcOpenResponse, String> {
    let services = host_state.services()?;
    let connection_id = Uuid::new_v4().to_string();
    let emit_connection_id = connection_id.clone();
    let emit_app = app.clone();
    let sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
        let payload = RpcFramePayload {
            connection_id: emit_connection_id.clone(),
            frame: encode_rpc_frame(&frame),
        };
        if let Err(error) = emit_app.emit(RPC_FRAME_EVENT, payload) {
            eprintln!("witcode: failed to emit RPC frame: {error}");
        }
    });

    let context = RpcContext { client_mode };
    let server = registered_rpc_server(&services, sink, context);
    {
        let mut connections = lock_connections(&state);
        connections.insert(
            connection_id.clone(),
            RpcConnection {
                server: server.clone(),
            },
        );
    }
    // The first frame returned to the UI is the ChannelServer Initialize frame.
    server.ready();
    Ok(RpcOpenResponse { connection_id })
}

/// Feeds one base64-encoded binary RPC request frame to an open connection.
#[tauri::command]
async fn witcode_rpc_send(
    state: State<'_, RpcManager>,
    connection_id: String,
    frame: String,
) -> Result<(), String> {
    let server = {
        let connections = lock_connections(&state);
        connections
            .get(&connection_id)
            .map(|connection| connection.server.clone())
    }
    .ok_or_else(|| format!("unknown RPC connection: {connection_id}"))?;

    let bytes = decode_rpc_frame(&frame)?;
    server
        .handle_message(&bytes)
        .map_err(|error| format!("invalid RPC frame: {error}"))
}

/// Closes an RPC connection and disposes its active calls/subscriptions.
#[tauri::command]
async fn witcode_rpc_close(
    state: State<'_, RpcManager>,
    connection_id: String,
) -> Result<(), String> {
    let connection = {
        let mut connections = lock_connections(&state);
        connections.remove(&connection_id)
    };
    if let Some(connection) = connection {
        connection.server.dispose();
    }
    Ok(())
}

/// Dispatches one IPlatformService method to the native platform bridge.
#[tauri::command]
async fn witcode_platform_call(
    app: AppHandle,
    method: String,
    args: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let action = platform::parse_action(&method, args)?;
    platform::execute_action(&app, action).await
}

/// Registers one platform event subscription and returns its subscription id.
#[tauri::command]
fn witcode_platform_subscribe(
    app: AppHandle,
    event: String,
    args: Option<serde_json::Value>,
) -> Result<PlatformSubscribeResponse, String> {
    let subscription_id = platform::subscribe_platform_event(&app, &event, args)?;
    Ok(PlatformSubscribeResponse { subscription_id })
}

/// Removes one platform event subscription. Unknown ids are ignored.
#[tauri::command]
fn witcode_platform_unsubscribe(app: AppHandle, subscription_id: String) -> Result<(), String> {
    platform::unsubscribe_platform_event(&app, &subscription_id);
    Ok(())
}

/// Delivers one renderer response for the Web remote control reconnect/renderer-action events.
#[tauri::command]
async fn witcode_platform_respond(
    app: AppHandle,
    event: String,
    request_id: String,
    response: serde_json::Value,
) -> Result<(), String> {
    platform::web_remote_control::complete_renderer_response(&app, &event, &request_id, response)
}

/// Default wait budget for the synchronous web-remote control shutdown stage.
const EXIT_WEB_REMOTE_TIMEOUT: Duration = Duration::from_secs(2);
/// Default wait budget for tearing down the remote session manager.
const EXIT_REMOTE_TIMEOUT: Duration = Duration::from_secs(2);
/// Default wait budget for disposing the extension host supervisor.
const EXIT_EXTENSION_HOST_TIMEOUT: Duration = Duration::from_secs(5);
/// Default wait budget for disposing Node REPL workers.
const EXIT_NODE_REPL_TIMEOUT: Duration = Duration::from_secs(2);
/// Default wait budget for disposing the preinstalled-tools installer runtime.
const EXIT_PREINSTALLED_TIMEOUT: Duration = Duration::from_secs(2);
/// Hard cap for the whole `RunEvent::Exit` cleanup sequence. Later stages only
/// receive whatever remains of this budget, so the worst-case exit stall is
/// bounded even if earlier stages consume their full per-stage budget.
const EXIT_CLEANUP_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-stage wait budgets for bounded exit cleanup. Tests can inject short
/// values through `run_exit_cleanup_with_budgets` / the stage helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExitCleanupBudgets {
    web_remote: Duration,
    remote: Duration,
    extension_host: Duration,
    node_repl: Duration,
    preinstalled_tools: Duration,
    total: Duration,
}

impl Default for ExitCleanupBudgets {
    fn default() -> Self {
        Self {
            web_remote: EXIT_WEB_REMOTE_TIMEOUT,
            remote: EXIT_REMOTE_TIMEOUT,
            extension_host: EXIT_EXTENSION_HOST_TIMEOUT,
            node_repl: EXIT_NODE_REPL_TIMEOUT,
            preinstalled_tools: EXIT_PREINSTALLED_TIMEOUT,
            total: EXIT_CLEANUP_TOTAL_TIMEOUT,
        }
    }
}

/// Outcome of one bounded exit-cleanup stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupStageOutcome {
    /// The stage finished within its budget.
    Completed,
    /// The stage panicked or its task ended without reporting a result.
    Failed,
    /// The stage did not finish within its budget; exit continues without it.
    TimedOut,
    /// The total exit budget was already exhausted; the stage was not started.
    Skipped,
}

/// Pure budget arithmetic: one stage gets at most its own budget and at most
/// what remains of the total exit budget.
fn capped_wait_budget(total: Duration, elapsed: Duration, stage: Duration) -> Duration {
    stage.min(total.saturating_sub(elapsed))
}

fn stage_wait_budget(started: Instant, total: Duration, stage: Duration) -> Duration {
    capped_wait_budget(total, started.elapsed(), stage)
}

/// Runs one asynchronous cleanup stage on Tauri's global runtime and waits at
/// most `budget` for it without new dependencies (channel + `recv_timeout`).
///
/// On timeout the spawned handles are dropped; the task keeps running in the
/// background on its own and the caller continues exiting. Never panics.
fn wait_for_async_stage<F>(label: &str, budget: Duration, stage: F) -> CleanupStageOutcome
where
    F: Future<Output = ()> + Send + 'static,
{
    if budget.is_zero() {
        eprintln!(
            "witcode: {label} shutdown skipped: exit cleanup budget exhausted; continuing exit"
        );
        return CleanupStageOutcome::Skipped;
    }
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let join = tauri::async_runtime::spawn(stage);
    tauri::async_runtime::spawn(async move {
        let result = join.await.map_err(|error| error.to_string());
        let _ = tx.send(result);
    });
    match rx.recv_timeout(budget) {
        Ok(Ok(())) => CleanupStageOutcome::Completed,
        Ok(Err(error)) => {
            eprintln!("witcode: {label} shutdown failed: {error}; continuing exit");
            CleanupStageOutcome::Failed
        }
        Err(RecvTimeoutError::Timeout) => {
            eprintln!(
                "witcode: {label} shutdown timed out after {}ms; continuing exit",
                budget.as_millis()
            );
            CleanupStageOutcome::TimedOut
        }
        Err(RecvTimeoutError::Disconnected) => {
            eprintln!("witcode: {label} shutdown task ended without a result; continuing exit");
            CleanupStageOutcome::Failed
        }
    }
}

/// Runs one synchronous cleanup stage on a dedicated worker thread and waits at
/// most `budget` for it. On timeout the worker thread is detached and keeps
/// running on its own; the main thread never blocks unboundedly and never
/// panics because of the stage.
fn wait_for_blocking_stage<F>(label: &str, budget: Duration, stage: F) -> CleanupStageOutcome
where
    F: FnOnce() + Send + 'static,
{
    if budget.is_zero() {
        eprintln!(
            "witcode: {label} shutdown skipped: exit cleanup budget exhausted; continuing exit"
        );
        return CleanupStageOutcome::Skipped;
    }
    let (tx, rx) = mpsc::channel::<bool>();
    let worker = match std::thread::Builder::new()
        .name(format!("witcode-{label}-shutdown"))
        .spawn(move || {
            let completed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(stage)).is_ok();
            let _ = tx.send(completed);
        }) {
        Ok(worker) => worker,
        Err(error) => {
            eprintln!("witcode: {label} shutdown worker could not start: {error}; continuing exit");
            return CleanupStageOutcome::Failed;
        }
    };
    let outcome = match rx.recv_timeout(budget) {
        Ok(true) => CleanupStageOutcome::Completed,
        Ok(false) => {
            eprintln!("witcode: {label} shutdown panicked; continuing exit");
            CleanupStageOutcome::Failed
        }
        Err(RecvTimeoutError::Timeout) => {
            eprintln!(
                "witcode: {label} shutdown timed out after {}ms; continuing exit",
                budget.as_millis()
            );
            CleanupStageOutcome::TimedOut
        }
        Err(RecvTimeoutError::Disconnected) => {
            eprintln!("witcode: {label} shutdown worker ended without a result; continuing exit");
            CleanupStageOutcome::Failed
        }
    };
    if outcome != CleanupStageOutcome::TimedOut {
        // The worker already sent its result, so this join is immediate.
        let _ = worker.join();
    }
    outcome
}

/// Bounded, ordered cleanup for `RunEvent::Exit`.
///
/// Stage order is unchanged from the previous unbounded implementation so no
/// new host RPC can arrive while later stages run; the preinstalled-tools
/// installer is disposed last within the same total budget:
/// 1. web-remote listener/terminal (`shutdown_on_exit`, synchronous),
/// 2. remote session manager (`shutdown_runtime_for`),
/// 3. extension host supervisor (`dispose_extension_host`),
/// 4. Node REPL workers (`dispose_node_repl`),
/// 5. preinstalled-tools installer (`dispose_runtime`, cancels/waits tasks).
///
/// `HostState::initialized_services()` is used so exit never triggers lazy
/// host initialization. Each stage is bounded; timeouts/failures log to stderr
/// and the remaining stages still run, all within the total exit budget.
fn run_exit_cleanup(app_handle: &AppHandle) {
    // Remove the tray icon first: the process exits with `std::process::exit` after this
    // cleanup, so managed state (and the icon's `NIM_DELETE` drop) never runs. Doing this
    // before the bounded stages keeps the notification area clean even if a later stage
    // times out.
    platform::window::cleanup_tray_icon_on_exit(app_handle);
    run_exit_cleanup_with_budgets(app_handle, ExitCleanupBudgets::default());
}

fn run_exit_cleanup_with_budgets(app_handle: &AppHandle, budgets: ExitCleanupBudgets) {
    let started = Instant::now();

    // Release the loopback listener and connected terminal before exit.
    // `shutdown_on_exit` waits on any in-flight stop and joins the server
    // thread, so it runs on a bounded worker thread instead of the main thread.
    let web_remote_app = app_handle.clone();
    wait_for_blocking_stage(
        "web remote control",
        stage_wait_budget(started, budgets.total, budgets.web_remote),
        move || platform::web_remote_control::shutdown_on_exit(&web_remote_app),
    );

    // R3: tear down the remote session manager if it was created.
    let remote_app = app_handle.clone();
    wait_for_async_stage(
        "remote",
        stage_wait_budget(started, budgets.total, budgets.remote),
        async move {
            platform::remote::shutdown_runtime_for(&remote_app).await;
        },
    );

    // G1 A6 + G7-2: dispose the extension host supervisor and any Node REPL
    // (`js` tool) workers owned by the already-initialized host runtime. Never
    // triggers lazy host initialization on exit.
    //
    // Ordering: the web-remote listener is already closed and the remote
    // session manager torn down above, so no new host RPC can arrive while
    // these run. `dispose_extension_host` cancels an in-flight startup and
    // disposes the supervisor; `dispose_node_repl` then kills all workers.
    if let Some(services) = app_handle.state::<host::HostState>().initialized_services() {
        let extension_host_services = Arc::clone(&services);
        wait_for_async_stage(
            "extension host",
            stage_wait_budget(started, budgets.total, budgets.extension_host),
            async move {
                extension_host_services.dispose_extension_host().await;
            },
        );
        wait_for_async_stage(
            "node repl",
            stage_wait_budget(started, budgets.total, budgets.node_repl),
            async move {
                services.dispose_node_repl().await;
            },
        );
    }

    // Dispose the preinstalled-tools installer runtime (cancels in-flight prepares
    // and waits for them) within the remaining total exit budget.
    let preinstalled_runtime = app_handle
        .state::<platform::PlatformManager>()
        .preinstalled_runtime();
    wait_for_async_stage(
        "preinstalled tools",
        stage_wait_budget(started, budgets.total, budgets.preinstalled_tools),
        async move {
            platform::preinstalled::dispose_runtime(preinstalled_runtime).await;
        },
    );
}

pub fn run() {
    // Mount the authorized local media preview scheme (`witcode-media://`) and
    // the plugin sandbox scheme (`witcode-sandbox`) before the builder runs.
    let sandbox_store = Arc::new(sandbox_host::SandboxDocumentStore::new());
    // Single instance must be the first registered plugin (official requirement). The process
    // stays alive in the tray after close, so a second launch from the Start menu would
    // otherwise create a second window + tray icon sharing the same `~/.witcode` SQLite and
    // WebView2 user-data directory. Instead, the running instance shows/focuses its window.
    let builder =
        tauri::Builder::default().plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            eprintln!(
                "witcode: second instance launched ({} argument(s)); focusing the running instance",
                argv.len()
            );
            platform::window::show_main_window(app);
        }));
    let builder = platform::files::attach_local_media_protocol(builder);
    let builder = sandbox_host::attach_sandbox_protocol(builder, Arc::clone(&sandbox_store));
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(RpcManager::default())
        .manage(host::HostState::new())
        .manage(platform::PlatformManager::new())
        .manage(sandbox_store)
        .setup(|app| {
            let handle = app.handle();
            // Pending clearAllData must run before any Host/service initialization: the delete
            // targets include the session SQLite files that would otherwise be locked open.
            platform::reset::run_pending_clear(handle);
            // 必须在任何可能首次解析 HostState 的调用（例如 PlatformManager::initialize
            // 内的 session activity 监听订阅会调用 HostState::services()）之前设置这两个
            // 目录。HostState::resolved() 只在首次构建 runtime 时读取它们（OnceLock 首值
            // 胜），若在其后设置，官方插件 seeding 不会执行且后续 set 永久失效。
            // Share the preinstalled tools bin directory with the lazy host so
            // Node REPL / extension host prefer a preinstalled Node when present.
            // Must run before the host runtime is first resolved.
            if let Some(bin_dir) = platform::preinstalled::production_bin_dir(handle) {
                app.state::<host::HostState>()
                    .set_preinstalled_tools_bin_dir(bin_dir);
            }
            // Locate the bundled (or dev-tree) first-party plugin sources and
            // hand them to the lazy host so built-in official plugins seed into
            // the plugin cache before plugin/skill services are first queried.
            let resource_dir = handle.path().resource_dir().ok();
            let executable_dir = std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(std::path::Path::to_path_buf));
            match host::resolve_builtin_plugins_dir(
                resource_dir.as_deref(),
                executable_dir.as_deref(),
            ) {
                Some(plugins_dir) => app
                    .state::<host::HostState>()
                    .set_builtin_plugins_dir(plugins_dir),
                None => eprintln!(
                    "witcode: built-in plugin source directory not found; Browser Use / Computer Use may be unavailable"
                ),
            }
            app.state::<platform::PlatformManager>().initialize(handle);
            // Replace the initializing closure (which captured an `AppHandle`) with the ordered
            // production emitter that does not retain application state from the runtime.
            platform::web_remote_control::install_production_emitter(handle);
            platform::window::initialize_window_state(handle);
            // The shell behaves like a native app, not a browser: WebView2 default context menus
            // stay enabled only for editable fields and text selections (browser-level items such
            // as Back / Refresh / Save as / Print / More tools / Share are removed); page
            // background and other non-editing contexts are suppressed, falling back to disabling
            // default menus if the filter cannot be installed. Accelerator keys, dialogs, status
            // bar, built-in zoom, host objects and autofill are disabled. Non-fatal: log and keep
            // starting up.
            if let Err(error) = platform::window::apply_shell_webview_settings(handle) {
                eprintln!("witcode: {error}");
            }
            // Close-to-tray: create the Windows tray icon on the main thread. Failures only log
            // to stderr and leave `getCloseToTrayCapability` reporting `supported: false`.
            #[cfg(target_os = "windows")]
            tray::initialize_tray(handle);
            // The hub peer manager needs an AppHandle for targeted event
            // delivery, so it is created here (before the webview can invoke).
            let peer_manager = Arc::new(hub_peer::HubPeerManager::new(Arc::new(
                hub_peer::TauriHubPeerSink::new(handle.clone()),
            )));
            app.manage(peer_manager);
            // G8 B1 embedded browser bridge: logical host + WebView2 engine + event pump.
            let browser_config = platform::browser::BrowserConfig::production(handle);
            app.manage(platform::browser::BrowserManager::new(
                handle.clone(),
                browser_config,
            ));
            // G8 Q5-B: inject the production browser tool port so Agent
            // `browser_*` tools run against the managed `BrowserManager`.
            // `HostState` stays lazy (setup must not initialize the host):
            // an already initialized runtime is updated here, otherwise the
            // port/label attach when the runtime is first resolved.
            let browser_manager = app.state::<platform::browser::BrowserManager>();
            app.state::<host::HostState>().set_browser_tool_port(
                platform::browser::browser_tool_port(handle),
                browser_manager.trusted_window().to_owned(),
            );
            platform::browser::start_event_pump(handle);
            // T2 preinstalled-tools installer runtime: resolve catalog/settings and
            // start asynchronously so setup never blocks or panics on init failure.
            let preinstalled_runtime = app
                .state::<platform::PlatformManager>()
                .preinstalled_runtime();
            platform::preinstalled::initialize_in_background(handle, preinstalled_runtime);
            // Cold-start deep link / `--open-workspace` / file-association
            // attachments from the process argv.
            let args: Vec<String> = std::env::args().collect();
            route_startup_launch(handle, parse_startup_launch(&args));
            // G1 A6: start the out-of-process extension host supervisor off
            // the setup thread. `HostState::services()` lazily initializes the
            // host runtime on first use (it never spawns Node during
            // `build_host_runtime`); awaiting `start_extension_host()` here
            // keeps Node startup off the synchronous setup path. Failures are
            // reported structurally and leave the gateway detached/stopped so
            // the UI can show the reason and retry via `extension.reload`.
            let extension_host_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                let services = match extension_host_handle.state::<host::HostState>().services() {
                    Ok(services) => services,
                    Err(error) => {
                        eprintln!(
                            "witcode: extension host not started: host initialization failed: {error}"
                        );
                        return;
                    }
                };
                match services.start_extension_host().await {
                    Ok(bridge) => {
                        eprintln!(
                            "witcode: extension host started (generation={})",
                            bridge.generation()
                        );
                    }
                    Err(error) => {
                        eprintln!("witcode: extension host start failed: {error}");
                    }
                }
            });
            // Velopack 自动更新：在独立后台线程检查并静默下载（不打断用户，下次启动
            // 由 VelopackApp 的 auto_apply 自动应用）。仅 release 构建实际执行。
            update::spawn_background_update_check();
            Ok(())
        })
        .on_window_event(|window, event| {
            platform::window::handle_window_event(window, event);
            hub_peer::handle_window_event(window, event);
            sandbox_host::handle_window_event(window, event);
            platform::web_remote_control::handle_window_event(window, event);
            platform::remote::handle_window_event(window, event);
        })
        .invoke_handler(tauri::generate_handler![
            witcode_rpc_open,
            witcode_rpc_send,
            witcode_rpc_close,
            witcode_platform_call,
            witcode_platform_subscribe,
            witcode_platform_unsubscribe,
            witcode_platform_respond,
            hub_peer::witcode_hub_peer_connect,
            hub_peer::witcode_hub_peer_disconnect,
            hub_peer::witcode_hub_peer_respond,
            hub_peer::witcode_hub_peer_status,
            sandbox_host::witcode_sandbox_owner,
            sandbox_host::witcode_sandbox_register_content,
            sandbox_host::witcode_sandbox_release_content,
        ])
        .build(tauri::generate_context!())
        .expect("error while running WitCode")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                // L5: bounded, ordered exit cleanup (web-remote -> remote ->
                // extension host -> Node REPL). Every stage has an explicit
                // timeout and the sequence is capped by the total exit budget;
                // timeouts log to stderr and exit continues. Host state is
                // never lazily initialized here.
                run_exit_cleanup(app_handle);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn response_and_event_payloads_use_camel_case_contract() {
        let open = serde_json::to_value(RpcOpenResponse {
            connection_id: "conn-1".to_owned(),
        })
        .unwrap();
        assert_eq!(open, json!({ "connectionId": "conn-1" }));

        let subscribe = serde_json::to_value(PlatformSubscribeResponse {
            subscription_id: "sub-1".to_owned(),
        })
        .unwrap();
        assert_eq!(subscribe, json!({ "subscriptionId": "sub-1" }));

        let frame = serde_json::to_value(RpcFramePayload {
            connection_id: "conn-1".to_owned(),
            frame: "AQID".to_owned(),
        })
        .unwrap();
        assert_eq!(frame, json!({ "connectionId": "conn-1", "frame": "AQID" }));

        let event = serde_json::to_value(PlatformEventPayload {
            subscription_id: "sub-1".to_owned(),
            payload: json!({ "ok": true }),
        })
        .unwrap();
        assert_eq!(
            event,
            json!({ "subscriptionId": "sub-1", "payload": { "ok": true } })
        );

        assert_eq!(RPC_FRAME_EVENT, "witcode://rpc-frame");
        assert_eq!(PLATFORM_EVENT, "witcode://platform-event");
    }

    #[test]
    fn rpc_frame_base64_uses_standard_padding() {
        assert_eq!(encode_rpc_frame(&[1, 2, 3]), "AQID");
        assert_eq!(encode_rpc_frame(&[0, 1, 2]), "AAEC");
        assert_eq!(encode_rpc_frame(&[0xff]), "/w==");
        assert_eq!(decode_rpc_frame("AQID").unwrap(), vec![1, 2, 3]);
        assert_eq!(decode_rpc_frame("/w==").unwrap(), vec![0xff]);

        let error = decode_rpc_frame("not base64!").unwrap_err();
        assert!(error.starts_with("invalid base64 RPC frame:"));
    }

    #[test]
    fn startup_launch_parses_deep_link_workspace_and_attachment_argv() {
        let args = vec![
            "WitCode.exe".to_owned(),
            "--open-workspace=C:\\work\\demo".to_owned(),
            "C:\\tmp\\report.pdf".to_owned(),
        ];
        let launch = parse_startup_launch(&args);
        assert_eq!(launch.deep_link_url, None);
        assert_eq!(launch.workspace_path.as_deref(), Some("C:\\work\\demo"));
        assert_eq!(
            launch.attachment_paths,
            vec!["C:\\tmp\\report.pdf".to_owned()]
        );

        let args = vec![
            "WitCode.exe".to_owned(),
            "--".to_owned(),
            "\"witcode://oauth/callback?state=s1&code=c1\"".to_owned(),
        ];
        let launch = parse_startup_launch(&args);
        assert_eq!(
            launch.deep_link_url.as_deref(),
            Some("witcode://oauth/callback?state=s1&code=c1")
        );
        assert_eq!(launch.workspace_path, None);
        assert!(launch.attachment_paths.is_empty());

        let launch = parse_startup_launch(&["WitCode.exe".to_owned()]);
        assert_eq!(launch, StartupLaunch::default());
    }

    #[tokio::test]
    async fn registered_rpc_server_serves_host_channels_and_host_state_is_singleton() {
        let base =
            std::env::temp_dir().join(format!("witcode-desktop-host-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let host_state = HostState::for_paths(witcode_host::WitcodePaths::with_base_dir(&base));
        let services = host_state
            .services()
            .expect("host services should initialize");
        let services_again = host_state.services().expect("host services cached");
        assert!(Arc::ptr_eq(&services, &services_again));

        // The desktop host wires all 66 channels: 64 built-in + the
        // `witcode-agent` and `witcode-task` extensions.
        assert!(witcode_host::missing_channel_names().is_empty());
        assert_eq!(witcode_host::IMPLEMENTED_CHANNELS.len(), 66);
        let host_runtime = host_state
            .host_runtime()
            .expect("host runtime should initialize");
        assert!(host_runtime.missing_channel_names().is_empty());
        assert!(services.uncovered_channel_names().is_empty());

        let failed = HostState::from_result(Err("structured startup failure".to_owned()));
        let error = failed
            .services()
            .err()
            .expect("injected initialization failure must be preserved");
        assert_eq!(error, "structured startup failure");

        let (client_to_server_tx, mut client_to_server_rx) =
            tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) =
            tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = client_to_server_tx.send(frame);
        });
        let client = witcode_rpc::ChannelClient::new(client_sink);
        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = server_to_client_tx.send(frame);
        });
        let server = registered_rpc_server(
            &services,
            server_sink,
            RpcContext {
                client_mode: Some("desktop-continuous".to_owned()),
            },
        );
        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                let _ = server_for_pump.handle_message(&frame);
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                let _ = client_for_pump.handle_message(&frame);
            }
        });
        server.ready();
        client
            .wait_initialized()
            .await
            .expect("client should receive the Initialize frame");

        let setting = client
            .get_channel("setting")
            .call("get", witcode_rpc::Value::from(json!([])))
            .await
            .expect("setting.get over the registered host server");
        assert!(matches!(setting, witcode_rpc::Value::Object(_)));

        let error = client
            .get_channel("setting")
            .call("missingMethod", witcode_rpc::Value::from(json!([])))
            .await
            .expect_err("unknown method must error");
        assert_eq!(error.message(), "Method not found: missingMethod");

        // `witcode-agent` and `witcode-task` are registered channels now: an
        // unknown method returns `Method not found` instead of timing out.
        for name in ["witcode-agent", "witcode-task"] {
            let error = client
                .get_channel(name)
                .call(
                    "__witcode_host_probe__",
                    witcode_rpc::Value::from(json!([])),
                )
                .await
                .expect_err("unknown method on a registered channel must error");
            assert_eq!(
                error.message(),
                "Method not found: __witcode_host_probe__",
                "channel `{name}` was not registered on the desktop host server"
            );
        }

        // Channels outside the contract keep the original timeout behavior.
        let error = client
            .get_channel("completely-unknown-channel")
            .call("anything", witcode_rpc::Value::Undefined)
            .await
            .expect_err("unregistered channel must not be answered");
        assert!(
            error
                .message()
                .contains("Channel name 'completely-unknown-channel' timed out after 1000ms"),
            "unexpected unknown-channel error: {}",
            error.message()
        );

        server.dispose();
        server_pump.abort();
        client_pump.abort();
        drop(services);
        drop(services_again);
        drop(host_runtime);
        drop(host_state);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn platform_bridge_dispatch_errors_are_explicit() {
        let error = platform::parse_action("notImplementedMethod", Some(json!([]))).unwrap_err();
        assert_eq!(
            error,
            "Platform method not implemented: notImplementedMethod"
        );

        let error =
            platform::parse_action("selectDirectory", Some(json!({ "bad": true }))).unwrap_err();
        assert_eq!(error, "invalid platform method arguments: expected array");

        let error = platform::action::parse_subscription_args(Some(json!("bad"))).unwrap_err();
        assert_eq!(
            error,
            "invalid platform subscription arguments: expected array"
        );
    }

    #[test]
    fn locked_emit_or_queue_keeps_emit_and_enqueue_atomic_against_subscription() {
        use std::sync::{mpsc, Arc};

        let manager = Arc::new(platform::PlatformManager::new());
        let (emit_entered_tx, emit_entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let producer_manager = Arc::clone(&manager);
        let producer = std::thread::spawn(move || {
            emit_or_queue_locked(
                &producer_manager,
                "onOAuthCallback",
                serde_json::json!("witcode://oauth/callback?state=s&code=c"),
                |manager, event, _payload| {
                    emit_entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    manager.lock().subscriptions.subscriber_ids(event).len()
                },
                |pending| {
                    pending.oauth_callback_url =
                        Some("witcode://oauth/callback?state=s&code=c".to_owned());
                },
            )
        });
        emit_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("producer must enter the emit callback under the ordering lock");

        let (subscribed_tx, subscribed_rx) = mpsc::channel();
        let subscriber_manager = Arc::clone(&manager);
        let subscriber = std::thread::spawn(move || {
            let _order = platform::lock_platform_event_order();
            let id = subscriber_manager
                .lock()
                .subscriptions
                .insert("onOAuthCallback")
                .unwrap();
            let pending = subscriber_manager.lock().pending_deep_links.take_oauth();
            subscriber_manager.lock().subscriptions.remove(&id);
            subscribed_tx.send(()).unwrap();
            pending
        });
        assert!(
            subscribed_rx
                .recv_timeout(Duration::from_millis(80))
                .is_err(),
            "subscription must wait until the queued handoff is complete"
        );
        release_tx.send(()).unwrap();
        assert_eq!(producer.join().unwrap(), 0);
        subscribed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("subscriber completes after the ordered emit+enqueue");
        assert_eq!(
            subscriber.join().unwrap(),
            Some("witcode://oauth/callback?state=s&code=c".to_owned()),
            "the queued callback must be visible to the concurrent subscriber replay"
        );
    }

    #[test]
    fn locked_emit_or_queue_delivers_live_without_queueing_when_subscribed() {
        let manager = platform::PlatformManager::new();
        let subscription_id = manager
            .lock()
            .subscriptions
            .insert("onOAuthCallback")
            .unwrap();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let delivered_sink = Arc::clone(&delivered);
        let count = emit_or_queue_locked(
            &manager,
            "onOAuthCallback",
            serde_json::json!("witcode://oauth/callback?state=s&code=c"),
            |manager, event, payload| {
                let ids = manager.lock().subscriptions.subscriber_ids(event);
                for _ in &ids {
                    delivered_sink
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((event.to_owned(), payload.clone()));
                }
                ids.len()
            },
            |pending| {
                pending.oauth_callback_url =
                    Some("witcode://oauth/callback?state=s&code=c".to_owned());
            },
        );
        assert_eq!(count, 1);
        assert_eq!(delivered.lock().unwrap().len(), 1);
        assert!(manager
            .lock()
            .pending_deep_links
            .oauth_callback_url
            .is_none());
        manager.lock().subscriptions.remove(&subscription_id);
    }

    #[test]
    fn exit_cleanup_async_stage_times_out_pending_future_within_budget() {
        let started = Instant::now();
        let outcome = wait_for_async_stage(
            "test-pending",
            Duration::from_millis(60),
            std::future::pending::<()>(),
        );
        let elapsed = started.elapsed();
        assert_eq!(outcome, CleanupStageOutcome::TimedOut);
        assert!(
            elapsed >= Duration::from_millis(60),
            "must wait the configured budget before timing out: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout must stay bounded and never hang: {elapsed:?}"
        );
    }

    #[test]
    fn exit_cleanup_async_stage_completes_ready_future() {
        let started = Instant::now();
        let outcome = wait_for_async_stage("test-ready", Duration::from_secs(2), async {});
        assert_eq!(outcome, CleanupStageOutcome::Completed);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn exit_cleanup_async_stage_reports_panicking_future_as_failed() {
        let outcome = wait_for_async_stage("test-panicking", Duration::from_secs(2), async {
            panic!("intentional async cleanup stage panic");
        });
        assert_eq!(outcome, CleanupStageOutcome::Failed);
    }

    #[test]
    fn exit_cleanup_blocking_stage_completes_quick_closure() {
        let outcome = wait_for_blocking_stage("test-quick", Duration::from_secs(2), || {});
        assert_eq!(outcome, CleanupStageOutcome::Completed);
    }

    #[test]
    fn exit_cleanup_blocking_stage_times_out_stuck_worker_within_budget() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let started = Instant::now();
        let outcome = wait_for_blocking_stage("test-stuck", Duration::from_millis(60), move || {
            let _ = release_rx.recv();
        });
        let elapsed = started.elapsed();
        assert_eq!(outcome, CleanupStageOutcome::TimedOut);
        assert!(
            elapsed >= Duration::from_millis(60),
            "must wait the configured budget before timing out: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "blocking stage timeout must stay bounded and never hang: {elapsed:?}"
        );
        // Let the detached worker finish; exit would not wait for it.
        let _ = release_tx.send(());
    }

    #[test]
    fn exit_cleanup_blocking_stage_reports_panic_as_failed() {
        let outcome =
            wait_for_blocking_stage("test-blocking-panic", Duration::from_secs(2), || {
                panic!("intentional blocking cleanup stage panic")
            });
        assert_eq!(outcome, CleanupStageOutcome::Failed);
    }

    #[test]
    fn exit_cleanup_zero_budget_skips_stage_without_running_it() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let ran = Arc::new(AtomicBool::new(false));
        let ran_async = Arc::clone(&ran);
        let outcome = wait_for_async_stage("test-skip-async", Duration::ZERO, async move {
            ran_async.store(true, Ordering::SeqCst);
        });
        assert_eq!(outcome, CleanupStageOutcome::Skipped);
        assert!(!ran.load(Ordering::SeqCst));

        let ran_blocking = Arc::clone(&ran);
        let outcome = wait_for_blocking_stage("test-skip-blocking", Duration::ZERO, move || {
            ran_blocking.store(true, Ordering::SeqCst);
        });
        assert_eq!(outcome, CleanupStageOutcome::Skipped);
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn exit_cleanup_budgets_match_contract_and_cap_total_wait() {
        let budgets = ExitCleanupBudgets::default();
        assert_eq!(budgets.web_remote, Duration::from_secs(2));
        assert_eq!(budgets.remote, Duration::from_secs(2));
        assert_eq!(budgets.extension_host, Duration::from_secs(5));
        assert_eq!(budgets.node_repl, Duration::from_secs(2));
        assert_eq!(budgets.preinstalled_tools, Duration::from_secs(2));
        assert_eq!(budgets.total, Duration::from_secs(10));

        // Worst case with the default sequence is capped by the total budget:
        // 2s + 2s + 5s = 9s leaves 1s for the Node REPL stage and whatever remains
        // (zero in this worst case) for the final preinstalled-tools stage.
        assert_eq!(
            capped_wait_budget(budgets.total, Duration::from_secs(9), budgets.node_repl),
            Duration::from_secs(1)
        );
        assert_eq!(
            capped_wait_budget(
                budgets.total,
                Duration::from_secs(2),
                budgets.extension_host
            ),
            Duration::from_secs(5)
        );
        assert_eq!(
            capped_wait_budget(budgets.total, Duration::from_secs(10), budgets.node_repl),
            Duration::ZERO
        );
        assert_eq!(
            capped_wait_budget(
                Duration::from_secs(10),
                Duration::from_secs(11),
                budgets.web_remote
            ),
            Duration::ZERO
        );

        let started = Instant::now();
        assert_eq!(
            stage_wait_budget(started, budgets.total, budgets.web_remote),
            budgets.web_remote
        );
    }
}
