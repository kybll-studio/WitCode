//! Process-wide native host runtime shared by every RPC connection.
//!
//! Initialization is lazy and happens at most once: the resulting
//! `Result<Arc<HostRuntime>, String>` is cached, so repeated windows,
//! reconnects or concurrent `witcode_rpc_open` calls observe the same service
//! instances and the same startup error if initialization failed. Startup
//! failures are returned structurally (never panicked).
//!
//! `HostRuntime` owns the shared `HostServices` together with the two
//! external service-channel extensions (`witcode-agent` and `witcode-task`) that
//! depend on `witcode-host` and therefore cannot be registered from inside the
//! host crate itself. Registering all 66 contract channels goes through
//! `witcode_host::register_all` on every new connection.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use witcode_agent_service::{WitCodeAgentChannel, WitCodeAgentService, WitCodeAgentServiceOptions};
use witcode_host::services::{network_settings_from_paths, web_search_endpoint_from_paths};
use witcode_host::{
    ExtensionHostStartOptions, HostChannel, HostChannelEntry, HostChannelExtension, HostOptions,
    HostRuntime, HostServices, ManualPermissionBroker, NodeReplOptions, WitcodePaths,
};
use witcode_shared::channels::service_channels as sc;
use witcode_task_service::{WitCodeTaskChannel, WitCodeTaskService, WitCodeTaskServiceOptions};

/// Registers the `witcode-agent` channel on any RPC connection context.
struct AgentChannelExtension {
    service: Arc<WitCodeAgentService>,
}

impl HostChannelExtension for AgentChannelExtension {
    fn channel_names(&self) -> &'static [&'static str] {
        &[sc::WITCODE_AGENT]
    }

    fn channels(&self) -> Vec<HostChannelEntry> {
        let channel: HostChannel = Arc::new(WitCodeAgentChannel::new(Arc::clone(&self.service)));
        vec![(sc::WITCODE_AGENT, channel)]
    }
}

/// Registers the `witcode-task` channel on any RPC connection context.
struct TaskChannelExtension {
    service: WitCodeTaskService,
}

impl HostChannelExtension for TaskChannelExtension {
    fn channel_names(&self) -> &'static [&'static str] {
        &[sc::WITCODE_TASK]
    }

    fn channels(&self) -> Vec<HostChannelEntry> {
        let channel: HostChannel = Arc::new(WitCodeTaskChannel::new(self.service.clone()));
        vec![(sc::WITCODE_TASK, channel)]
    }
}

/// Builds the shared host runtime and installs the `witcode-agent` /
/// `witcode-task` channel extensions against the same shared sessions, V4
/// runtime, agent runtime, provider resolver and permission broker.
pub fn build_host_runtime(options: HostOptions) -> Result<Arc<HostRuntime>, String> {
    build_host_runtime_with_automation_poll_interval(
        options,
        witcode_agent_service::AUTOMATION_SCHEDULER_POLL_INTERVAL,
    )
    .map(|(runtime, _)| runtime)
}

/// Internal assembly variant exposing the automation poll interval (tests) and
/// the built `WitCodeAgentService` (startup diagnostics/tests).
fn build_host_runtime_with_automation_poll_interval(
    options: HostOptions,
    automation_poll_interval: Duration,
) -> Result<(Arc<HostRuntime>, Arc<WitCodeAgentService>), String> {
    // A real interactive broker: agent `Ask` permission requests suspend until
    // the renderer answers `witcode-agent.resolveInteraction`, which resolves the
    // pending request through this same broker. Never default-allow.
    let permission_broker = Arc::new(ManualPermissionBroker::new(Default::default()));
    let options = options.with_interactive_permission_broker(Arc::clone(&permission_broker));
    let services = Arc::new(
        HostServices::with_options(options)
            .map_err(|error| format!("witcode host initialization failed: {error}"))?,
    );
    let mut runtime = HostRuntime::new(services);
    let host = Arc::clone(runtime.services());

    // Share host state directly: sessions, V4 runtime, agent turn runtime,
    // provider resolver and the permission broker. Passing `host_services`
    // also lets the task service observe Host paths/storage.
    let mut task_options = WitCodeTaskServiceOptions::new(host.paths.clone());
    task_options.host_services = Some(Arc::clone(&host));
    task_options.agent_runtime = Some(Arc::clone(&host.agent));
    task_options.session_service = Some(Arc::clone(&host.session_service));
    task_options.v4_runtime = Some(Arc::clone(&host.v4_runtime));
    task_options.provider_resolver = Some(Arc::clone(&host.provider_resolver));
    task_options.permission_broker = Some(Arc::clone(&host.permission_broker));
    task_options.manual_permission_broker = Some(Arc::clone(&permission_broker));
    let task_service = WitCodeTaskService::with_options(task_options).map_err(|error| {
        format!(
            "witcode task service initialization failed: {}",
            error.message()
        )
    })?;
    runtime
        .install_extension(Arc::new(TaskChannelExtension {
            service: task_service.clone(),
        }))
        .map_err(|error| format!("witcode host initialization failed: {error}"))?;

    // Keep the task index (`tasks-index.sqlite`) in sync with native V4 agent
    // sessions so project trees / task lists observe created tasks.
    let task_index_service = task_service;
    let task_index_sync = Arc::new(move |params: &serde_json::Value| {
        task_index_service
            .sync_agent_session_task(params)
            .map_err(|error| error.message().to_string())
    });
    let agent_service = WitCodeAgentService::with_options(
        WitCodeAgentServiceOptions::new(Arc::clone(&host))
            .with_plugin_management(Arc::clone(&host.plugin_management_service))
            .with_plugin_ui_bridge(Arc::clone(&host.plugin_ui_bridge_service))
            .with_plugin_ui_sampling(Arc::clone(&host.plugin_ui_sampling_service))
            .with_plugin_ui_app_tools(Arc::clone(&host.plugin_ui_app_tools_service))
            .with_task_index_sync(task_index_sync),
    );
    // Tool-facing automation port for Cron* tools. `ToolContext` does not yet
    // carry `workspace_identity`, so the port resolves each turn's workspace
    // from the session id (recorded session→workspace target, then the
    // persisted session row's `directory` + `workspace_id`); unknown sessions
    // fail closed with `PermissionDenied` and never fall back to
    // `ToolContext::workspace_root`. First attach wins on the host slot.
    host.agent
        .attach_automation_port(witcode_agent_service::automation_port_for_sessions(
            &agent_service,
        ));
    // Install the agent channel extension and validate every channel BEFORE
    // starting the scheduler: a failed host assembly must not leave a scheduler
    // dispatching due automations (with the channel extension missing).
    runtime
        .install_extension(Arc::new(AgentChannelExtension {
            service: Arc::clone(&agent_service),
        }))
        .map_err(|error| format!("witcode host initialization failed: {error}"))?;

    let missing = runtime.missing_channel_names();
    if !missing.is_empty() {
        return Err(format!(
            "witcode host initialization failed: channels missing after wiring: {}",
            missing.join(", ")
        ));
    }
    // Start the background automation polling loop on Tauri's async runtime
    // using an explicit handle. `build_host_runtime` is first invoked from
    // Tauri's synchronous `.setup` chain on the main thread, which is NOT inside
    // a Tokio runtime context, so `Handle::try_current()` would fail and
    // silently skip the scheduler for the whole process lifetime. The loop keeps
    // only a Weak<WitCodeAgentService> and exits after the service is dropped.
    let runtime_handle = tauri::async_runtime::handle();
    let scheduler_handle = witcode_agent_service::spawn_automation_scheduler_with_handle(
        runtime_handle.inner(),
        &agent_service,
        automation_poll_interval,
    );
    eprintln!(
        "witcode: automation scheduler started (poll_interval_ms={})",
        automation_poll_interval.as_millis() as u64
    );
    // Dropping the JoinHandle detaches the loop; it stops on its own once the
    // service is dropped (Weak upgrade fails).
    drop(scheduler_handle);
    Ok((Arc::new(runtime), agent_service))
}

/// Builds the production desktop [`HostOptions`] for `paths`.
///
/// - Enables the out-of-process extension host supervisor. Constructing the
///   host never spawns Node: `src-tauri/src/lib.rs` awaits
///   `HostServices::start_extension_host()` from the Tauri setup task, and the
///   supervisor reads its proxy settings from `SettingService` at start time.
/// - Forwards persisted proxy settings (`httpProxy` / `httpProxyNoProxy` /
///   `httpProxyCaCertPath`) to Node REPL (`js` tool) workers. Invalid proxy
///   settings fail closed: `node_repl` is disabled so `js` stays unavailable
///   instead of running Node without the configured proxy, and the error is
///   logged plainly.
/// - Prefers a preinstalled Node executable from the release `bin` directory
///   (`<data_root>/preinstalled-tools/<release>/bin/node`) when one is present,
///   by passing it as the explicit `node_binary` override to both the extension
///   host and Node REPL. When absent both keep the `WITCODE_NODE_BINARY` / PATH
///   fallback.
/// - Injects a persisted `webSearchEndpoint` when valid. Invalid values are
///   ignored (WebSearch stays unconfigured / fail-closed) and logged; saving a
///   new value later hot-updates the backend through `SettingService`.
#[cfg(test)]
fn production_host_options(paths: WitcodePaths) -> HostOptions {
    production_host_options_with_preinstalled_bin_dir(paths, None)
}

fn production_host_options_with_preinstalled_bin_dir(
    paths: WitcodePaths,
    preinstalled_bin_dir: Option<&std::path::Path>,
) -> HostOptions {
    let preinstalled_env = Arc::new(crate::platform::preinstalled_environment());
    let preinstalled_node = preinstalled_bin_dir
        .and_then(crate::platform::preinstalled::resolve_preinstalled_node_binary);
    let mut options = HostOptions::new(paths.clone())
        .with_preinstalled_environment(Arc::clone(&preinstalled_env))
        .with_extension_host(ExtensionHostStartOptions {
            enabled: true,
            node_binary: preinstalled_node.clone(),
            preinstalled_environment: Some(Arc::clone(&preinstalled_env)),
            ..Default::default()
        });
    match network_settings_from_paths(&paths) {
        Ok(network) => {
            options = options.with_node_repl(NodeReplOptions {
                node_binary: preinstalled_node,
                network,
                preinstalled_environment: Some(Arc::clone(&preinstalled_env)),
                ..Default::default()
            });
        }
        Err(error) => {
            eprintln!("witcode: node_repl disabled because proxy settings are invalid: {error}");
            options = options.with_node_repl(NodeReplOptions {
                enabled: false,
                ..Default::default()
            });
        }
    }
    match web_search_endpoint_from_paths(&paths) {
        Ok(Some(endpoint)) => {
            options = options.with_web_search_endpoint(endpoint);
        }
        Ok(None) => {}
        Err(error) => {
            eprintln!("witcode: webSearchEndpoint ignored (WebSearch stays fail-closed): {error}");
        }
    }
    options
}

/// Optional override pointing at the directory that contains WitCode's
/// first-party plugin sources (`plugins/<name>/.witcode-plugin/plugin.json`).
pub const BUILTIN_PLUGINS_DIR_ENV: &str = "WITCODE_BUILTIN_PLUGINS_DIR";

fn is_builtin_plugins_source_dir(dir: &std::path::Path) -> bool {
    witcode_extensions::BUILTIN_OFFICIAL_PLUGIN_NAMES
        .iter()
        .any(|name| {
            dir.join(name)
                .join(".witcode-plugin")
                .join("plugin.json")
                .is_file()
        })
}

/// Locates bundled/dev built-in plugin sources without depending on a fixed install path.
///
/// Order: `WITCODE_BUILTIN_PLUGINS_DIR`, `<resource_dir>/plugins`, sibling resources
/// directories, `<exe_dir>/plugins` and (debug builds only) the repository `plugins/`
/// directory next to `src-tauri`.
pub fn resolve_builtin_plugins_dir(
    resource_dir: Option<&std::path::Path>,
    executable_dir: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(raw) = std::env::var(BUILTIN_PLUGINS_DIR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            candidates.push(std::path::PathBuf::from(trimmed));
        }
    }
    if let Some(resource_dir) = resource_dir {
        candidates.push(resource_dir.join("plugins"));
        if let Some(parent) = resource_dir.parent() {
            candidates.push(parent.join("plugins"));
            candidates.push(parent.join("Resources").join("plugins"));
        }
    }
    if let Some(executable_dir) = executable_dir {
        candidates.push(executable_dir.join("plugins"));
        if let Some(parent) = executable_dir.parent() {
            candidates.push(parent.join("plugins"));
            candidates.push(parent.join("Resources").join("plugins"));
        }
    }
    #[cfg(debug_assertions)]
    {
        candidates.push(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("plugins"),
        );
    }
    candidates
        .into_iter()
        .find(|candidate| is_builtin_plugins_source_dir(candidate))
}

/// Tauri managed state holding the singleton [`HostRuntime`].
pub struct HostState {
    runtime: OnceLock<Result<Arc<HostRuntime>, String>>,
    browser_port: OnceLock<Arc<dyn witcode_host::BrowserToolPort>>,
    browser_trusted_window_label: OnceLock<String>,
    preinstalled_tools_bin_dir: OnceLock<std::path::PathBuf>,
    builtin_plugins_dir: OnceLock<std::path::PathBuf>,
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            runtime: OnceLock::new(),
            browser_port: OnceLock::new(),
            browser_trusted_window_label: OnceLock::new(),
            preinstalled_tools_bin_dir: OnceLock::new(),
            builtin_plugins_dir: OnceLock::new(),
        }
    }
}

impl HostState {
    /// Creates an uninitialized state that resolves `WitcodePaths::from_env()`
    /// on first use.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the preinstalled tools `bin` directory (resolved from the Tauri app
    /// data root at setup). First value wins; it only affects
    /// `production_host_options` when set before the lazy host runtime is first
    /// resolved.
    pub fn set_preinstalled_tools_bin_dir(&self, bin_dir: std::path::PathBuf) {
        if self.runtime.get().is_some() {
            eprintln!(
                "witcode: warning: preinstalled tools bin dir was set after the host runtime already resolved; it will be ignored ({})",
                bin_dir.display()
            );
            return;
        }
        let _ = self.preinstalled_tools_bin_dir.set(bin_dir);
    }

    /// Records the source directory for WitCode's first-party built-in plugins.
    /// Resolved at Tauri setup before the lazy host runtime is first used; the
    /// host seeds the official plugin cache from it during initialization.
    /// First value wins.
    pub fn set_builtin_plugins_dir(&self, plugins_dir: std::path::PathBuf) {
        if self.runtime.get().is_some() {
            eprintln!(
                "witcode: warning: built-in plugins dir was set after the host runtime already resolved; official plugins will not be seeded from {}",
                plugins_dir.display()
            );
            return;
        }
        let _ = self.builtin_plugins_dir.set(plugins_dir);
    }

    /// Creates a state pre-bound to explicit paths (tests / embedded hosts).
    #[cfg(test)]
    pub fn for_paths(paths: WitcodePaths) -> Self {
        Self::from_result(build_host_runtime(HostOptions::new(paths)))
    }

    /// Creates a state with a precomputed initialization result.
    #[cfg(test)]
    pub fn from_result(result: Result<Arc<HostRuntime>, String>) -> Self {
        let runtime = OnceLock::new();
        let _ = runtime.set(result);
        Self {
            runtime,
            browser_port: OnceLock::new(),
            browser_trusted_window_label: OnceLock::new(),
            preinstalled_tools_bin_dir: OnceLock::new(),
            builtin_plugins_dir: OnceLock::new(),
        }
    }

    /// Returns the process-wide host services, initializing them on first use.
    pub fn services(&self) -> Result<Arc<HostServices>, String> {
        self.resolved()
            .map(|runtime| Arc::clone(runtime.services()))
    }

    /// Returns the already-initialized host services without triggering
    /// initialization. `None` while the host is idle or when startup failed.
    ///
    /// Used by the desktop app after it rewrites MCP config files directly:
    /// an idle/failed host has no runtime to rebuild, and the host re-checks
    /// the config fingerprints on the next query/agent turn anyway.
    pub fn initialized_services(&self) -> Option<Arc<HostServices>> {
        let runtime = self.runtime.get()?.as_ref().ok()?;
        Some(Arc::clone(runtime.services()))
    }

    /// Installs the desktop browser tool port used by `browser_*` agent tools.
    ///
    /// Called from the Tauri setup hook after `BrowserManager` is managed.
    /// Whether the host runtime was already initialized or is built lazily
    /// later, the port and trusted window label are attached to
    /// `WorkspaceAgentRuntime` before the first turn uses them. Must not
    /// trigger host initialization: an already initialized runtime is updated
    /// immediately, an idle or failed one picks the port up only when it is
    /// first resolved. Idempotent; the first injected port and label win.
    pub fn set_browser_tool_port(
        &self,
        port: Arc<dyn witcode_host::BrowserToolPort>,
        trusted_window_label: String,
    ) {
        if self.browser_port.set(port).is_err() {
            return;
        }
        let _ = self.browser_trusted_window_label.set(trusted_window_label);
        if let Some(services) = self.initialized_services() {
            Self::attach_browser_port_to_services(
                &services,
                &self.browser_port,
                &self.browser_trusted_window_label,
            );
        }
    }

    /// Attaches the configured browser port/label to `services.agent`.
    ///
    /// Skips slots that are already set so repeated calls stay silent and the
    /// first injected port/label keeps winning.
    fn attach_browser_port_to_services(
        services: &HostServices,
        port: &OnceLock<Arc<dyn witcode_host::BrowserToolPort>>,
        label: &OnceLock<String>,
    ) {
        if let Some(label) = label.get() {
            if services.agent.browser_trusted_window_label().is_none() {
                services
                    .agent
                    .set_browser_trusted_window_label(label.clone());
            }
        }
        let Some(port) = port.get() else {
            return;
        };
        if !services.agent.has_browser_port() {
            services.agent.attach_browser_port(Arc::clone(port));
        }
    }

    /// Returns the process-wide host runtime (including installed extensions),
    /// initializing it on first use.
    #[cfg(test)]
    pub fn host_runtime(&self) -> Result<Arc<HostRuntime>, String> {
        self.resolved()
    }

    fn resolved(&self) -> Result<Arc<HostRuntime>, String> {
        self.resolve_with_paths(|| {
            WitcodePaths::from_env()
                .map_err(|error| format!("witcode host initialization failed: {error}"))
        })
    }

    /// Shared body of [`Self::resolved`] with an injectable path source so tests can seed into
    /// an isolated temp data directory without mutating process environment variables.
    fn resolve_with_paths<F>(&self, paths: F) -> Result<Arc<HostRuntime>, String>
    where
        F: FnOnce() -> Result<WitcodePaths, String>,
    {
        // Snapshot the setup-provided directories at resolution time; both are only effective
        // when set before the runtime is first resolved.
        let preinstalled_bin_dir = self.preinstalled_tools_bin_dir.get().cloned();
        let builtin_plugins_dir = self.builtin_plugins_dir.get().cloned();
        self.resolve_with(|| match paths() {
            Ok(paths) => {
                if let Some(plugins_dir) = builtin_plugins_dir.as_deref() {
                    match witcode_extensions::seed_builtin_official_plugins(&paths, plugins_dir) {
                        Ok(report) => {
                            let changed = report.plugins.iter().any(|plugin| plugin.changed)
                                || !report.removed_stale_versions.is_empty();
                            if changed {
                                eprintln!(
                                    "witcode: built-in plugins seeded from {} ({} plugins)",
                                    plugins_dir.display(),
                                    report.plugins.len()
                                );
                            }
                        }
                        Err(error) => {
                            eprintln!("witcode: built-in plugin seed failed: {error}");
                        }
                    }
                }
                build_host_runtime(production_host_options_with_preinstalled_bin_dir(
                    paths,
                    preinstalled_bin_dir.as_deref(),
                ))
            }
            Err(error) => Err(error),
        })
    }

    /// Lazily builds the host runtime at most once and, when construction
    /// succeeds, attaches a browser tool port configured beforehand (see
    /// [`Self::set_browser_tool_port`]).
    fn resolve_with<F>(&self, init: F) -> Result<Arc<HostRuntime>, String>
    where
        F: FnOnce() -> Result<Arc<HostRuntime>, String>,
    {
        let result = self.runtime.get_or_init(|| {
            let built = init();
            if let Ok(runtime) = &built {
                Self::attach_browser_port_to_services(
                    runtime.services(),
                    &self.browser_port,
                    &self.browser_trusted_window_label,
                );
            }
            built
        });
        result.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn unique_temp_base(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "witcode-host-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[tokio::test]
    async fn build_host_runtime_attaches_automation_port() {
        let base = unique_temp_base("automation-port");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let paths = WitcodePaths::with_base_dir(base.clone());
        let runtime = build_host_runtime(HostOptions::new(paths)).expect("host runtime builds");
        {
            let services = runtime.services();
            let overrides = services
                .agent
                .tool_port_overrides()
                .expect("tool port overrides initialized by attach");
            assert!(
                overrides.automation.get().is_some(),
                "automation port must be attached during host assembly"
            );
        }
        drop(runtime);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Regression (W3-H1): `build_host_runtime` runs from Tauri's synchronous
    /// `.setup` chain on a thread that is NOT inside a Tokio runtime context.
    /// The scheduler must still start there via Tauri's explicit async runtime
    /// handle (and only after host validation completed).
    #[test]
    fn build_host_runtime_starts_automation_scheduler_outside_tokio_context() {
        let base = unique_temp_base("scheduler-outside-tokio");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let thread_base = base.clone();
        let result = std::thread::spawn(move || {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "test thread must not be inside a Tokio runtime context"
            );
            let paths = WitcodePaths::with_base_dir(thread_base);
            let (runtime, agent_service) = build_host_runtime_with_automation_poll_interval(
                HostOptions::new(paths),
                Duration::from_millis(25),
            )
            .expect("host runtime builds outside Tokio context");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !agent_service.automation_scheduler_started() {
                assert!(
                    Instant::now() < deadline,
                    "automation scheduler task did not start when host was built outside a Tokio runtime context"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(runtime);
            // Give the detached scheduler loop a chance to observe the dropped
            // service weak reference.
            std::thread::sleep(Duration::from_millis(60));
        })
        .join();
        let _ = std::fs::remove_dir_all(&base);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    fn write_settings(paths: &WitcodePaths, value: serde_json::Value) {
        let settings_path = paths.setting_file();
        std::fs::create_dir_all(settings_path.parent().expect("settings parent"))
            .expect("settings dir");
        std::fs::write(&settings_path, value.to_string()).expect("write settings");
    }

    #[test]
    fn production_host_options_enable_extension_host_and_inject_valid_network_and_endpoint() {
        let base = unique_temp_base("production-options-valid");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let paths = WitcodePaths::with_base_dir(base.clone());
        write_settings(
            &paths,
            serde_json::json!({
                "httpProxy": "http://user:pass@127.0.0.1:7890",
                "httpProxyNoProxy": "localhost, 127.0.0.1",
                "httpProxyCaCertPath": "~/certs/ca.pem",
                "webSearchEndpoint": "  https://search.example.com/v1/search?engine=witcode  "
            }),
        );
        let options = production_host_options(paths);

        let extension_host = options
            .extension_host
            .as_ref()
            .expect("production host must enable the extension host");
        assert!(extension_host.enabled);
        assert!(
            extension_host.network.is_none(),
            "extension host proxy settings are read from SettingService at start time"
        );
        assert!(options.node_repl.enabled);
        assert_eq!(
            options.node_repl.network.http_proxy.as_deref(),
            Some("http://user:pass@127.0.0.1:7890/")
        );
        assert_eq!(
            options.node_repl.network.https_proxy,
            options.node_repl.network.http_proxy
        );
        assert_eq!(
            options.node_repl.network.no_proxy.as_deref(),
            Some("localhost,127.0.0.1")
        );
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .expect("home directory");
        assert_eq!(
            options.node_repl.network.node_extra_ca_certs.as_deref(),
            Some(
                std::path::PathBuf::from(home)
                    .join("certs/ca.pem")
                    .as_path()
            )
        );
        assert_eq!(
            options.web_search_endpoint.as_deref(),
            Some("https://search.example.com/v1/search?engine=witcode")
        );
        // The hand-written Debug impl must not leak proxy credentials.
        assert!(!format!("{:?}", options.node_repl).contains("pass"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn production_host_options_fail_closed_on_invalid_proxy_and_endpoint() {
        let base = unique_temp_base("production-options-invalid");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let paths = WitcodePaths::with_base_dir(base.clone());
        write_settings(
            &paths,
            serde_json::json!({
                "httpProxy": "ftp://user:supersecret@127.0.0.1:21",
                "webSearchEndpoint": "not a url"
            }),
        );
        let options = production_host_options(paths);
        assert!(
            options
                .extension_host
                .as_ref()
                .expect("production host must enable the extension host")
                .enabled
        );
        assert!(
            !options.node_repl.enabled,
            "invalid proxy settings must disable node_repl (fail-closed)"
        );
        assert_eq!(
            options.web_search_endpoint, None,
            "invalid webSearchEndpoint must not be injected (WebSearch stays fail-closed)"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn production_host_options_keep_defaults_with_empty_settings() {
        let base = unique_temp_base("production-options-empty");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let paths = WitcodePaths::with_base_dir(base.clone());
        write_settings(&paths, serde_json::json!({}));
        let options = production_host_options(paths);
        assert!(
            options
                .extension_host
                .as_ref()
                .expect("production host must enable the extension host")
                .enabled
        );
        assert!(options.node_repl.enabled);
        assert_eq!(
            options.node_repl.network,
            witcode_host::NetworkSettings::default()
        );
        assert_eq!(options.web_search_endpoint, None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn production_host_options_wire_preinstalled_node_binary_when_present() {
        let base = unique_temp_base("production-options-preinstalled-node");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let paths = WitcodePaths::with_base_dir(base.clone());
        write_settings(&paths, serde_json::json!({}));
        let bin_dir = base
            .join("appdata")
            .join("preinstalled-tools")
            .join("production")
            .join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create preinstalled bin dir");
        let node_name = if cfg!(windows) { "node.exe" } else { "node" };
        let node_path = bin_dir.join(node_name);
        std::fs::write(&node_path, b"stub").expect("write node stub");

        let options = production_host_options_with_preinstalled_bin_dir(paths, Some(&bin_dir));
        assert!(options.node_repl.enabled);
        assert_eq!(
            options.node_repl.node_binary.as_deref(),
            Some(node_path.as_path())
        );
        let extension_host = options.extension_host.as_ref().expect("extension host");
        assert!(extension_host.enabled);
        assert_eq!(
            extension_host.node_binary.as_deref(),
            Some(node_path.as_path())
        );

        // Missing node in the preinstalled dir keeps the fallback (no override injected).
        let empty_dir = base.join("empty-bin");
        std::fs::create_dir_all(&empty_dir).expect("create empty bin dir");
        let options = production_host_options_with_preinstalled_bin_dir(
            WitcodePaths::with_base_dir(base.clone()),
            Some(&empty_dir),
        );
        assert!(options.node_repl.node_binary.is_none());
        assert!(options
            .extension_host
            .as_ref()
            .expect("extension host")
            .node_binary
            .is_none());

        // Invalid proxy settings still disable node_repl (fail-closed) while the extension
        // host keeps the explicit preinstalled node binary.
        let paths = WitcodePaths::with_base_dir(base.clone());
        write_settings(
            &paths,
            serde_json::json!({ "httpProxy": "ftp://user:supersecret@127.0.0.1:21" }),
        );
        let options = production_host_options_with_preinstalled_bin_dir(paths, Some(&bin_dir));
        assert!(!options.node_repl.enabled);
        assert_eq!(
            options
                .extension_host
                .as_ref()
                .expect("extension host")
                .node_binary
                .as_deref(),
            Some(node_path.as_path())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn set_preinstalled_tools_bin_dir_keeps_first_value() {
        let state = HostState::new();
        state.set_preinstalled_tools_bin_dir(std::path::PathBuf::from("first-bin"));
        state.set_preinstalled_tools_bin_dir(std::path::PathBuf::from("second-bin"));
        assert_eq!(
            state
                .preinstalled_tools_bin_dir
                .get()
                .map(|path| path.as_path()),
            Some(std::path::Path::new("first-bin"))
        );
        assert!(state.initialized_services().is_none());
    }

    /// Minimal browser port for wiring tests: executing a browser action is
    /// never expected here, so it simply reports a stable error.
    struct FakeBrowserToolPort;

    impl witcode_host::BrowserToolPort for FakeBrowserToolPort {
        fn execute<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _request: witcode_host::BrowserToolRequest,
            _context: &'life1 witcode_host::ToolContext,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            witcode_host::BrowserToolResponse,
                            witcode_host::BrowserToolError,
                        >,
                    > + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async {
                Err(witcode_host::BrowserToolError::new(
                    "test_port",
                    "fake browser port",
                ))
            })
        }
    }

    #[tokio::test]
    async fn set_browser_tool_port_attaches_to_initialized_host() {
        let base = unique_temp_base("browser-port-initialized");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let state = HostState::for_paths(WitcodePaths::with_base_dir(base.clone()));
        let services = state.services().expect("host runtime builds");
        assert!(
            !services.agent.has_browser_port(),
            "browser tools stay fail-closed until a port is injected"
        );
        assert!(services.agent.browser_port().is_none());
        assert_eq!(services.agent.browser_trusted_window_label(), None);

        let first_port: Arc<dyn witcode_host::BrowserToolPort> = Arc::new(FakeBrowserToolPort);
        state.set_browser_tool_port(Arc::clone(&first_port), "main-window".to_owned());

        assert!(services.agent.has_browser_port());
        assert!(Arc::ptr_eq(
            &first_port,
            services
                .agent
                .browser_port()
                .expect("browser port attached")
        ));
        assert_eq!(
            services.agent.browser_trusted_window_label(),
            Some("main-window")
        );

        // Repeat injection is idempotent: first port and label keep winning
        // and the attached slot is untouched.
        state.set_browser_tool_port(Arc::new(FakeBrowserToolPort), "other-window".to_owned());
        assert!(Arc::ptr_eq(
            &first_port,
            services
                .agent
                .browser_port()
                .expect("browser port attached")
        ));
        assert_eq!(
            services.agent.browser_trusted_window_label(),
            Some("main-window")
        );

        drop(services);
        drop(state);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn set_browser_tool_port_attaches_when_host_resolves_lazily() {
        let base = unique_temp_base("browser-port-lazy");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let state = HostState::new();
        let port: Arc<dyn witcode_host::BrowserToolPort> = Arc::new(FakeBrowserToolPort);
        state.set_browser_tool_port(Arc::clone(&port), "lazy-window".to_owned());
        assert!(
            state.initialized_services().is_none(),
            "set_browser_tool_port must not eagerly initialize the lazy host"
        );

        let paths = WitcodePaths::with_base_dir(base.clone());
        let runtime = state
            .resolve_with(|| build_host_runtime(HostOptions::new(paths)))
            .expect("host runtime builds lazily");
        assert!(runtime.services().agent.has_browser_port());
        assert!(Arc::ptr_eq(
            &port,
            runtime
                .services()
                .agent
                .browser_port()
                .expect("browser port attached")
        ));
        assert_eq!(
            runtime.services().agent.browser_trusted_window_label(),
            Some("lazy-window")
        );
        // Subsequent lookups observe the same wired runtime.
        let services = state.services().expect("cached host runtime");
        assert!(services.agent.has_browser_port());
        assert_eq!(
            services.agent.browser_trusted_window_label(),
            Some("lazy-window")
        );

        drop(services);
        drop(runtime);
        drop(state);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn set_browser_tool_port_on_uninitialized_and_failed_host_does_not_panic() {
        let uninitialized = HostState::new();
        uninitialized.set_browser_tool_port(Arc::new(FakeBrowserToolPort), "main".to_owned());
        assert!(uninitialized.initialized_services().is_none());

        let failed = HostState::from_result(Err("simulated init failure".to_owned()));
        assert!(failed.initialized_services().is_none());
        failed.set_browser_tool_port(Arc::new(FakeBrowserToolPort), "main".to_owned());
        assert!(failed.services().is_err());
        assert!(failed.initialized_services().is_none());
        failed.set_browser_tool_port(Arc::new(FakeBrowserToolPort), "other".to_owned());
        assert!(failed.initialized_services().is_none());
    }

    #[test]
    fn resolve_builtin_plugins_dir_finds_resource_and_executable_plugins() {
        let base = unique_temp_base("builtin-plugins-dir");
        let resource_dir = base.join("app");
        let resource_plugins = resource_dir.join("plugins");
        let manifest = resource_plugins
            .join("browser-use")
            .join(".witcode-plugin")
            .join("plugin.json");
        std::fs::create_dir_all(manifest.parent().unwrap()).expect("create resource plugin dir");
        std::fs::write(&manifest, r#"{"name":"browser-use","version":"0.5.3"}"#)
            .expect("write manifest");

        let exe_dir = base.join("bin");
        let exe_plugins = exe_dir.join("plugins");
        let exe_manifest = exe_plugins
            .join("computer-use")
            .join(".witcode-plugin")
            .join("plugin.json");
        std::fs::create_dir_all(exe_manifest.parent().unwrap()).expect("create exe plugin dir");
        std::fs::write(
            &exe_manifest,
            r#"{"name":"computer-use","version":"0.6.6"}"#,
        )
        .expect("write exe manifest");

        assert_eq!(
            resolve_builtin_plugins_dir(Some(&resource_dir), Some(&exe_dir)),
            Some(resource_plugins)
        );
        assert_eq!(
            resolve_builtin_plugins_dir(Some(&base.join("missing-resources")), Some(&exe_dir)),
            Some(exe_plugins)
        );
        // A directory without a whitelisted plugin manifest is ignored; the
        // debug build falls back to the repository `plugins/` directory.
        let empty_dir = base.join("empty");
        std::fs::create_dir_all(empty_dir.join("plugins/other")).unwrap();
        let resolved = resolve_builtin_plugins_dir(Some(&empty_dir), None);
        let expected_repo_plugins = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("plugins");
        assert_eq!(resolved, Some(expected_repo_plugins));
        let _ = std::fs::remove_dir_all(&base);
    }

    fn repo_builtin_plugins_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("plugins")
    }

    fn builtin_plugin_cache_root(base: &std::path::Path) -> std::path::PathBuf {
        base.join(".witcode")
            .join("cli")
            .join("plugins")
            .join("cache")
            .join("zcode-plugins-official")
    }

    /// Regression: setup must call `set_builtin_plugins_dir` before anything resolves the host
    /// runtime (e.g. `PlatformManager::initialize` subscribes to host session activity). When
    /// the directory is set first, the first resolution seeds the official plugin cache from the
    /// real repository `plugins/` sources into the isolated data directory.
    #[tokio::test]
    async fn resolved_after_set_builtin_plugins_dir_seeds_official_plugin_cache() {
        let base = unique_temp_base("builtin-seed-order");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let state = HostState::new();
        state.set_builtin_plugins_dir(repo_builtin_plugins_dir());
        assert!(
            state.initialized_services().is_none(),
            "setting the plugin source must not eagerly resolve the host"
        );
        let cache_root = builtin_plugin_cache_root(&base);
        assert!(
            !cache_root.exists(),
            "cache must not exist before the first resolution"
        );

        let services = state
            .resolve_with_paths(|| Ok(WitcodePaths::with_base_dir(base.clone())))
            .expect("host runtime should initialize");
        assert!(state.initialized_services().is_some());

        for (name, version) in [
            ("browser-use", "0.5.3"),
            ("computer-use", "0.6.6"),
            ("node-repl-host", "0.7.2"),
        ] {
            let plugin_dir = cache_root.join(name).join(version);
            assert!(
                plugin_dir.join(".witcode-builtin-seed.json").is_file(),
                "expected seeded official plugin at {}",
                plugin_dir.display()
            );
        }

        drop(services);
        drop(state);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Regression: if the runtime is resolved before the built-in plugin source directory is
    /// set, the late setter must be rejected (with a warning) instead of silently pretending
    /// the seeding happened — and the cache must stay unseeded.
    #[tokio::test]
    async fn set_builtin_plugins_dir_after_resolve_is_rejected_and_does_not_seed() {
        let base = unique_temp_base("builtin-seed-late");
        std::fs::create_dir_all(&base).expect("temp base dir");
        let state = HostState::new();
        let services = state
            .resolve_with_paths(|| Ok(WitcodePaths::with_base_dir(base.clone())))
            .expect("host runtime should initialize");
        let cache_root = builtin_plugin_cache_root(&base);
        assert!(!cache_root.exists());

        state.set_builtin_plugins_dir(repo_builtin_plugins_dir());
        state.set_preinstalled_tools_bin_dir(base.join("late-bin"));

        assert!(
            state.builtin_plugins_dir.get().is_none(),
            "late built-in plugin source must not be stored after resolution"
        );
        assert!(
            state.preinstalled_tools_bin_dir.get().is_none(),
            "late preinstalled bin dir must not be stored after resolution"
        );
        assert!(
            !cache_root.exists(),
            "late setter must not seed the plugin cache"
        );

        drop(services);
        drop(state);
        let _ = std::fs::remove_dir_all(&base);
    }
}
