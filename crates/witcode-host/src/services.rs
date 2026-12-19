//! Host service assembly.
//!
//! [`HostServices`] constructs every implemented native service exactly once,
//! sharing the dependencies that must be shared (credential cipher/store,
//! provider runtime, V4 runtime, SQLite paths). Construction returns a
//! structured [`HostError`] on failure and never panics.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak};
use std::time::Duration;

use serde_json::{Map, Value as Json};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_assets::commands::CommandsServiceOptions;
use witcode_assets::hooks::HooksServiceOptions;
use witcode_assets::memory::MemoryServiceOptions;
use witcode_assets::output_style::OutputStyleServiceOptions;
use witcode_assets::skills::SkillsServiceOptions;
use witcode_assets::subagents::SubagentsServiceOptions;
use witcode_assets::{
    CommandsService, HooksService, MemoryService, OutputStyleService, SkillsService,
    SubagentsService,
};
use witcode_client_services::client_config::ClientConfigServiceOptions;
use witcode_client_services::client_scenes::ClientScenesServiceOptions;
use witcode_client_services::feedback::FeedbackServiceOptions;
use witcode_client_services::usage_stats::UsageStatsServiceOptions;
use witcode_client_services::{
    ClientConfigService, ClientScenesService, CredentialAccess, FeedbackService,
    StoreCredentialAccess, UsageStatsService,
};
use witcode_extension_supervisor::{NetworkSettings, NodeReplConfig, NodeReplManager};
use witcode_extensions::{
    ExtensionHostBackend, ExtensionOptions, ExtensionRuntime, ExtensionServices, HostSubscription,
    MentionToolBackend, PluginManagementOptions, PluginManagementService, PluginsService,
};
use witcode_files::{
    FileService, FileServiceOptions, FileWatcherService, MediaPreviewService, TerminalService,
    TerminalServiceOptions,
};
use witcode_git::{GitCheckpointService, GitService};
use witcode_mcp_runtime::McpConfigPaths;
use witcode_misc_services::{
    CloudContentService, CloudContentServiceOptions, CuaPermissionService, CuaPipSessionService,
    HighspeedCardService, HighspeedCardServiceOptions, HttpHighspeedTransport,
    HttpHighspeedTransportOptions, MarketingAssetRegistry, MarketingTouchService,
    MarketingTouchServiceOptions, MiscServices, OffPeakServerClient, OffPeakTaskService,
    OffPeakTaskServiceOptions, PromptAttachmentTransferService,
    PromptAttachmentTransferServiceOptions, VoiceInputService,
};
use witcode_oauth::endpoints::resolve_witcode_endpoint_origin;
use witcode_oauth::{
    BotsService, BotsServiceOptions, CodingPlanSubscriptionService,
    CodingPlanSubscriptionServiceOptions, CredentialAccess as OAuthCredentialAccess, OAuthService,
    OAuthServiceOptions, StoreCredentialAccess as OAuthStoreCredentialAccess,
};
use witcode_plugin_ui::{
    GenUiService, PluginUiAppToolsBackend, PluginUiAppToolsService, PluginUiBridgeBackend,
    PluginUiBridgeService, PluginUiSamplingBackend, PluginUiSamplingOptions,
    PluginUiSamplingService,
};
use witcode_project::ProjectHost;
use witcode_provider_services::{
    LocalAccountEntitlementSource, ModelSelectionService, ProviderChannelServices,
    ProviderProvisioningStatusService, ProviderProvisioningTargetService, ProviderRuntime,
    ProviderRuntimeHeadersBroker, ProviderRuntimeHeadersEventSink,
    ProviderRuntimeHeadersInteraction, ProviderSettingsService,
};
use witcode_remote::{
    CliSourceServerTransport, ManagementOptions, RemoteProjectService, RemoteProjectServiceOptions,
    SourceServerManagementService, SourceServerWorkspaceService,
    StoreCredentialAccess as RemoteStoreCredentialAccess,
};
use witcode_session::{InMemoryV4Bridge, WitCodeSessionService, WitCodeSessionServiceOptions};
use witcode_settings::proxy::ProxySettings;
use witcode_settings::{
    channels::LocalServiceSet, BroadcastService, BroadcastServiceOptions, CredentialService,
    CredentialServiceOptions, OnboardingRecordService, OnboardingRecordServiceOptions,
    RegisterOptions, SettingService, SettingServiceOptions, SettingUpdatedEvent, SystemService,
    SystemServiceOptions,
};
use witcode_share::{ConversationShareService, ConversationShareServiceOptions};
use witcode_shared::PreinstalledEnvironment;
use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, CredentialStore, SystemCredentialCipher,
    SystemCredentialCipherOptions,
};
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{
    DeviceSyncStateService, McpSyncService, PluginSyncService, SettingsSyncOptions,
    SettingsSyncService, SkillSyncService, SyncServiceSet, UserConfigSyncService,
};
use witcode_tools::{
    DenyPermissionBroker, ManualPermissionBroker, PermissionBroker, SubagentPort, WebSearchBackend,
};
use witcode_v4::runtime::InMemoryRuntime;
use witcode_worktrees::{ManagedWorktreeOptions, ManagedWorktreeServices, WorktreeRemovalGate};

use crate::adapters::{
    high_speed_coding_plan_supported_resolver, high_speed_draw_headers_provider,
    high_speed_healthy_headers_provider, high_speed_healthy_identity_resolver,
    high_speed_inference_auth_resolver, high_speed_model_covered_resolver,
    marketing_device_mid_provider, marketing_token_provider, off_peak_coding_plan_support_resolver,
    off_peak_model_selection_resolver, share_token_provider, HostOffPeakServerClient,
    HostWorktreeAgentPort, HostWorktreeRuntimePort,
};
use crate::agent::app_tools::HostAppToolsRuntime;
use crate::agent::node_repl::HostNodeReplPort;
use crate::agent::ports::HostModelCatalogPort;
use crate::agent::provider::{AgentProviderResolver, RuntimeProviderResolver};
use crate::agent::runtime::{
    WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions, DEFAULT_MAIN_MAX_STEPS,
};
use crate::agent::subagent::HostSubagentPort;
use crate::channels::{EXTENSION_CHANNELS, IMPLEMENTED_CHANNELS};
use crate::error::{HostError, HostResult};
use crate::extensions::backend::{
    sanitize_error_text, supervisor_error_message, ExtensionHostBridge, ExtensionHostBridgeConfig,
    HostChannelHub, HostChannelMessage, HostExtensionBackends, HostExtensionHostGateway,
    HostPluginUiAppToolsBackend, HostPluginUiSamplingBackend, RedactedNetwork,
    SessionReservedToolNamesFn, V4AppToolCallPublisher,
};
use crate::extensions::HostChannelExtension;
use crate::mcp::{HostMcpPluginUiBackend, HostMcpRuntime};

/// Options for the `js` tool's Node REPL runtime (`node_repl`).
///
/// The supervisor-backed manager is created during [`HostServices`] assembly
/// only when `enabled` is true and Node can be resolved; otherwise no port is
/// attached and `js` keeps failing closed with the "no JS engine configured"
/// configuration error.
#[derive(Clone)]
pub struct NodeReplOptions {
    /// Enables the Node REPL runtime. Defaults to `true`; when Node cannot be
    /// resolved the port is still not attached (fail-closed).
    pub enabled: bool,
    /// Explicit Node executable; `None` falls back to `WITCODE_NODE_BINARY` / PATH.
    pub node_binary: Option<PathBuf>,
    /// Directory for materialized worker scripts; `None` uses
    /// `{app_config_dir}/extension-host`.
    pub runtime_dir: Option<PathBuf>,
    /// Proxy / CA settings forwarded to worker processes.
    pub network: NetworkSettings,
    /// Installer-backed environment snapshot injected into Node workers.
    pub preinstalled_environment: Option<Arc<PreinstalledEnvironment>>,
    /// Extra time the Rust watchdog allows beyond `timeout_ms` before killing
    /// the worker.
    pub eval_timeout_grace_ms: u64,
    /// How long to wait for a killed worker to exit and be reaped.
    pub kill_wait_ms: u64,
    /// Idle worker reaping; `None` disables automatic idle cleanup.
    pub idle_timeout: Option<Duration>,
    /// Maximum bytes of `logs` per call.
    pub logs_max_bytes: usize,
    /// Maximum bytes of `result` per call.
    pub result_max_bytes: usize,
    /// Maximum total base64 bytes of `images` per call.
    pub images_max_bytes: usize,
    /// Maximum number of `images` per call.
    pub max_images: usize,
    /// Maximum serialized bytes of `responseMeta` per call.
    pub response_meta_max_bytes: usize,
    /// Maximum concurrently live workers; `0` disables the limit.
    pub max_workers: usize,
    /// V8 old-space heap cap (MiB) passed to each worker; values below 64 are
    /// raised to 64.
    pub worker_max_old_space_mb: u64,
}

impl std::fmt::Debug for NodeReplOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NodeReplOptions")
            .field("enabled", &self.enabled)
            .field("node_binary", &self.node_binary)
            .field("runtime_dir", &self.runtime_dir)
            .field("network", &RedactedNetwork(&self.network))
            .field(
                "preinstalled_environment",
                &self
                    .preinstalled_environment
                    .as_ref()
                    .map(|env| env.available()),
            )
            .field("eval_timeout_grace_ms", &self.eval_timeout_grace_ms)
            .field("kill_wait_ms", &self.kill_wait_ms)
            .field("idle_timeout", &self.idle_timeout)
            .field("logs_max_bytes", &self.logs_max_bytes)
            .field("result_max_bytes", &self.result_max_bytes)
            .field("images_max_bytes", &self.images_max_bytes)
            .field("max_images", &self.max_images)
            .field("response_meta_max_bytes", &self.response_meta_max_bytes)
            .field("max_workers", &self.max_workers)
            .field("worker_max_old_space_mb", &self.worker_max_old_space_mb)
            .finish()
    }
}

impl Default for NodeReplOptions {
    fn default() -> Self {
        let base = NodeReplConfig::default();
        Self {
            enabled: true,
            node_binary: base.node_binary,
            runtime_dir: base.runtime_dir,
            network: base.network,
            preinstalled_environment: None,
            eval_timeout_grace_ms: base.eval_timeout_grace_ms,
            kill_wait_ms: base.kill_wait_ms,
            idle_timeout: base.idle_timeout,
            logs_max_bytes: base.logs_max_bytes,
            result_max_bytes: base.result_max_bytes,
            images_max_bytes: base.images_max_bytes,
            max_images: base.max_images,
            response_meta_max_bytes: base.response_meta_max_bytes,
            max_workers: base.max_workers,
            worker_max_old_space_mb: base.worker_max_old_space_mb,
        }
    }
}

impl NodeReplOptions {
    /// Builds the supervisor config, falling back to `default_runtime_dir`
    /// when `runtime_dir` is `None`.
    pub fn to_manager_config(&self, default_runtime_dir: Option<PathBuf>) -> NodeReplConfig {
        NodeReplConfig {
            node_binary: self.node_binary.clone(),
            runtime_dir: self.runtime_dir.clone().or(default_runtime_dir),
            network: self.network.clone(),
            preinstalled_environment: self
                .preinstalled_environment
                .clone()
                .unwrap_or_else(|| Arc::new(PreinstalledEnvironment::default())),
            eval_timeout_grace_ms: self.eval_timeout_grace_ms,
            kill_wait_ms: self.kill_wait_ms,
            idle_timeout: self.idle_timeout,
            logs_max_bytes: self.logs_max_bytes,
            result_max_bytes: self.result_max_bytes,
            images_max_bytes: self.images_max_bytes,
            max_images: self.max_images,
            response_meta_max_bytes: self.response_meta_max_bytes,
            max_workers: self.max_workers,
            worker_max_old_space_mb: self.worker_max_old_space_mb,
        }
    }
}

/// Options for starting the out-of-process extension host supervisor
/// (`witcode-extension-supervisor`) through [`HostServices::start_extension_host`].
///
/// The host never spawns Node during `HostServices::with_options`: the
/// supervisor is created only when the owner explicitly awaits
/// `start_extension_host` (desktop startup does this from an async task, tests
/// call it directly). The default is disabled so constructing host services in
/// tests/CLI never launches a child process implicitly.
#[derive(Clone, Default)]
pub struct ExtensionHostStartOptions {
    /// Enables the extension host. Defaults to `false`; `start_extension_host`
    /// fails with a structured `Configuration` error while disabled. The
    /// desktop host sets this to `true`.
    pub enabled: bool,
    /// Explicit Node executable; `None` falls back to `WITCODE_NODE_BINARY`, then
    /// `PATH` (Windows `.exe` suffixes are probed automatically).
    pub node_binary: Option<PathBuf>,
    /// Directory where the embedded bootstrap script is materialized. `None`
    /// uses `{app_config_dir}/extension-host`.
    pub runtime_dir: Option<PathBuf>,
    /// Installer-backed environment snapshot injected into the extension host child.
    pub preinstalled_environment: Option<Arc<PreinstalledEnvironment>>,
    /// Explicit proxy / CA settings forwarded to the extension host child.
    /// `None` reads `httpProxy` / `httpProxyNoProxy` / `httpProxyCaCertPath`
    /// from the host [`SettingService`] at start time; reading failures fail
    /// the start instead of silently dropping proxy configuration.
    pub network: Option<NetworkSettings>,
    /// Override for `SupervisorConfig::request_timeout` (default `30s`).
    pub request_timeout: Option<Duration>,
    /// Override for `SupervisorConfig::init_timeout` (default `10s`).
    pub init_timeout: Option<Duration>,
    /// Override for `SupervisorConfig::dispose_timeout` (default `1.5s`).
    pub dispose_timeout: Option<Duration>,
    /// Override for `SupervisorConfig::probe_interval` (default `5s`).
    pub probe_interval: Option<Duration>,
    /// Override for `SupervisorConfig::probe_max_misses` (default `3`).
    pub probe_max_misses: Option<u32>,
    /// Override for `SupervisorConfig::crash_window` (default `5min`).
    pub crash_window: Option<Duration>,
    /// Override for `SupervisorConfig::restart_backoff` (default `[1s, 2s, 4s]`).
    pub restart_backoff: Option<Vec<Duration>>,
}

impl std::fmt::Debug for ExtensionHostStartOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `network` can carry proxy credentials; reuse the redacted Debug
        // wrapper instead of the derived `NetworkSettings` Debug output.
        formatter
            .debug_struct("ExtensionHostStartOptions")
            .field("enabled", &self.enabled)
            .field("node_binary", &self.node_binary)
            .field("runtime_dir", &self.runtime_dir)
            .field(
                "preinstalled_environment",
                &self
                    .preinstalled_environment
                    .as_ref()
                    .map(|env| env.available()),
            )
            .field("network", &self.network.as_ref().map(RedactedNetwork))
            .field("request_timeout", &self.request_timeout)
            .field("init_timeout", &self.init_timeout)
            .field("dispose_timeout", &self.dispose_timeout)
            .field("probe_interval", &self.probe_interval)
            .field("probe_max_misses", &self.probe_max_misses)
            .field("crash_window", &self.crash_window)
            .field("restart_backoff", &self.restart_backoff)
            .finish()
    }
}

/// Options for [`HostServices`].
pub struct HostOptions {
    /// Path oracle for every on-disk service.
    pub paths: WitcodePaths,
    /// Enables the local-desktop-only `credential.inspectStore`/`recoverStore`
    /// RPC scope. Defaults to `true` because the Host is the local desktop
    /// runtime; `register_options` stays fail-closed when disabled.
    pub local_desktop_recovery: bool,
    /// Injectable permission broker. Defaults to `DenyPermissionBroker`, which
    /// fails closed for every approval request (no UI interaction => deny).
    pub approval_broker: Option<Arc<dyn PermissionBroker>>,
    /// Optional interactive permission broker bridged to UI interactions
    /// (`resolveInteraction`). When set, the desktop host shares this exact
    /// instance as `approval_broker` so pending `Ask` requests can be resolved
    /// by the renderer; timeouts/cancellation still fail closed.
    pub interactive_permission_broker: Option<Arc<ManualPermissionBroker>>,
    /// Injectable agent provider resolver. Defaults to
    /// `RuntimeProviderResolver` over the host's `ProviderRuntime`.
    pub provider_resolver: Option<Arc<dyn AgentProviderResolver>>,
    /// Optional timeout for broker approval requests during host turns.
    pub permission_timeout_ms: Option<u64>,
    /// Default maximum model<->tool steps per host turn.
    pub max_steps: u32,
    /// Optional `WitCode API` endpoint origin override for `client-config` /
    /// `client-scenes` (tests / staging). `None` uses the settings-resolved
    /// official endpoint.
    pub client_endpoint_origin: Option<String>,
    /// Optional request timeout override for `client-config` / `client-scenes`.
    pub client_request_timeout: Option<Duration>,
    /// Optional feedback API base URL override.
    pub feedback_base_url: Option<String>,
    /// Optional model retry policy override for host turns.
    pub model_retry: Option<ModelRetryPolicy>,
    /// Optional override for the MCP config file layout (tests / custom
    /// homes). `None` derives `~/.witcode/cli/config.json`,
    /// `~/.agents/mcp.json` and the workspace `.witcode/config.json` /
    /// `.agents/mcp.json` from [`WitcodePaths`].
    pub mcp_config_paths: Option<McpConfigPaths>,
    /// Optional credential cipher override shared by the host credential
    /// store and credential service (tests / hosted deployments). `None`
    /// uses the platform [`SystemCredentialCipher`].
    pub credential_cipher: Option<Arc<dyn CredentialCipher>>,
    /// Renderer sink receiving `providerRuntimeHeaders.request` events from
    /// the production provider runtime headers broker. `None` installs a
    /// no-op sink: request-verification events go unanswered and fail closed
    /// with the broker timeout instead of sending an unverified request.
    pub runtime_headers_event_sink: Option<ProviderRuntimeHeadersEventSink>,
    /// Response timeout for the provider runtime headers broker. `None`
    /// uses [`witcode_provider_services::DEFAULT_PROVIDER_RUNTIME_HEADERS_TIMEOUT`].
    pub runtime_headers_timeout: Option<Duration>,
    /// Enables the renderer request-verification event path for account
    /// providers (matches the upstream request-verification policy switch).
    pub request_verification_required: bool,
    /// Optional override for the `plugin-ui-sampling` request timeout.
    /// `None` uses the upstream 60 s default.
    pub sampling_timeout: Option<Duration>,
    /// Optional WebSearch endpoint (G12). When set, the host attaches real
    /// `HttpWebSearchBackend`; when `None`/blank `WebSearch` stays fail-closed.
    pub web_search_endpoint: Option<String>,
    /// Options for the `js` tool's Node REPL runtime (`node_repl`).
    pub node_repl: NodeReplOptions,
    /// Shared installer-backed environment snapshot for every child spawn point.
    pub preinstalled_environment: Option<Arc<PreinstalledEnvironment>>,
    /// Extension host supervisor options. `None` (the default) keeps the
    /// out-of-process extension host disabled; no Node process is spawned
    /// until [`HostServices::start_extension_host`] is called explicitly.
    pub extension_host: Option<ExtensionHostStartOptions>,
}

impl HostOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            local_desktop_recovery: true,
            approval_broker: None,
            interactive_permission_broker: None,
            provider_resolver: None,
            permission_timeout_ms: Some(30_000),
            max_steps: DEFAULT_MAIN_MAX_STEPS,
            client_endpoint_origin: None,
            client_request_timeout: None,
            feedback_base_url: None,
            model_retry: None,
            mcp_config_paths: None,
            credential_cipher: None,
            runtime_headers_event_sink: None,
            runtime_headers_timeout: None,
            request_verification_required: false,
            sampling_timeout: None,
            web_search_endpoint: None,
            node_repl: NodeReplOptions::default(),
            preinstalled_environment: None,
            extension_host: None,
        }
    }

    pub fn with_local_desktop_recovery(mut self, enabled: bool) -> Self {
        self.local_desktop_recovery = enabled;
        self
    }

    pub fn with_approval_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.approval_broker = Some(broker);
        self
    }

    /// Uses `broker` as both the agent approval broker and the interactive
    /// broker that `resolveInteraction` forwards answers to.
    pub fn with_interactive_permission_broker(
        mut self,
        broker: Arc<ManualPermissionBroker>,
    ) -> Self {
        let as_dyn: Arc<dyn PermissionBroker> = Arc::clone(&broker) as Arc<dyn PermissionBroker>;
        self.approval_broker = Some(as_dyn);
        self.interactive_permission_broker = Some(broker);
        self
    }

    pub fn with_provider_resolver(mut self, resolver: Arc<dyn AgentProviderResolver>) -> Self {
        self.provider_resolver = Some(resolver);
        self
    }

    pub fn with_permission_timeout_ms(mut self, timeout_ms: Option<u64>) -> Self {
        self.permission_timeout_ms = timeout_ms;
        self
    }

    pub fn with_max_steps(mut self, max_steps: u32) -> Self {
        self.max_steps = max_steps;
        self
    }

    pub fn with_client_endpoint_origin(mut self, origin: impl Into<String>) -> Self {
        self.client_endpoint_origin = Some(origin.into());
        self
    }

    pub fn with_client_request_timeout(mut self, timeout: Duration) -> Self {
        self.client_request_timeout = Some(timeout);
        self
    }

    pub fn with_feedback_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.feedback_base_url = Some(base_url.into());
        self
    }

    pub fn with_model_retry(mut self, retry: ModelRetryPolicy) -> Self {
        self.model_retry = Some(retry);
        self
    }

    /// Overrides the MCP config file layout used by the host MCP runtime.
    pub fn with_mcp_config_paths(mut self, config_paths: McpConfigPaths) -> Self {
        self.mcp_config_paths = Some(config_paths);
        self
    }

    /// Overrides the credential cipher shared by the credential store and the
    /// credential service (tests / hosted deployments with an external key).
    pub fn with_credential_cipher(mut self, cipher: Arc<dyn CredentialCipher>) -> Self {
        self.credential_cipher = Some(cipher);
        self
    }

    /// Installs the renderer sink that receives
    /// `providerRuntimeHeaders.request` events emitted by the host broker.
    pub fn with_runtime_headers_event_sink(
        mut self,
        sink: ProviderRuntimeHeadersEventSink,
    ) -> Self {
        self.runtime_headers_event_sink = Some(sink);
        self
    }

    /// Overrides the provider runtime headers broker response timeout.
    pub fn with_runtime_headers_timeout(mut self, timeout: Duration) -> Self {
        self.runtime_headers_timeout = Some(timeout);
        self
    }

    /// Enables the renderer request-verification requirement for account
    /// provider requests (the event path fails closed when unanswered).
    pub fn with_request_verification_required(mut self, required: bool) -> Self {
        self.request_verification_required = required;
        self
    }

    /// Overrides the `plugin-ui-sampling` request timeout.
    pub fn with_sampling_timeout(mut self, timeout: Duration) -> Self {
        self.sampling_timeout = Some(timeout);
        self
    }

    /// Configures the WebSearch HTTP endpoint (`WebSearch` stays fail-closed
    /// when unset).
    pub fn with_web_search_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.web_search_endpoint = Some(endpoint.into());
        self
    }

    /// Injects the installer-backed environment snapshot into child spawn points.
    pub fn with_preinstalled_environment(
        mut self,
        environment: Arc<PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = Some(environment);
        self
    }

    /// Configures the `js` tool's Node REPL runtime (`node_repl`).
    pub fn with_node_repl(mut self, options: NodeReplOptions) -> Self {
        self.node_repl = options;
        self
    }

    /// Configures the out-of-process extension host supervisor. The default
    /// (`enabled = false`) keeps the extension host disabled; construction
    /// never spawns Node even when enabled.
    pub fn with_extension_host(mut self, options: ExtensionHostStartOptions) -> Self {
        self.extension_host = Some(options);
        self
    }
}

/// All assembled native host services and shared runtimes.
pub struct HostServices {
    pub paths: WitcodePaths,
    pub register_options: RegisterOptions,

    // settings / credential / system / onboarding-record / broadcast
    pub local_services: LocalServiceSet,
    pub setting_service: Arc<SettingService>,
    pub credential_service: Arc<CredentialService>,
    pub credential_store: CredentialStore,
    pub system_service: Arc<SystemService>,
    pub onboarding_record_service: Arc<OnboardingRecordService>,
    pub broadcast_service: Arc<BroadcastService>,

    // files
    pub file_service: Arc<FileService>,
    pub file_watcher_service: Arc<FileWatcherService>,
    pub terminal_service: Arc<TerminalService>,
    pub media_preview_service: Arc<MediaPreviewService>,

    // git
    pub git_service: Arc<GitService>,
    pub git_checkpoint_service: Arc<GitCheckpointService>,

    // provider services
    pub provider_runtime: Arc<ProviderRuntime>,
    pub provider_channels: ProviderChannelServices,

    // project
    pub project: ProjectHost,

    // prompt assets
    pub commands_service: Arc<CommandsService>,
    pub skills_service: Arc<SkillsService>,
    pub subagents_service: Arc<SubagentsService>,
    pub hooks_service: Arc<HooksService>,
    pub memory_service: Arc<MemoryService>,
    pub output_style_service: Arc<OutputStyleService>,

    // witcode-session + shared V4 runtime
    pub v4_runtime: Arc<InMemoryRuntime>,
    pub session_service: Arc<WitCodeSessionService>,

    // client services
    pub client_config_service: Arc<ClientConfigService>,
    pub client_scenes_service: Arc<ClientScenesService>,
    pub usage_stats_service: Arc<UsageStatsService>,
    pub feedback_service: Arc<FeedbackService>,

    // productized agent turn pipeline
    pub agent: Arc<WorkspaceAgentRuntime>,
    /// Node REPL runtime (`js` tool) manager, present when `NodeReplOptions`
    /// is enabled and Node can be resolved. Workers spawn lazily per session.
    node_repl_manager: Option<Arc<NodeReplManager>>,
    /// Node REPL port attached to [`Self::agent`] (same manager instance).
    node_repl_port: Option<Arc<HostNodeReplPort>>,
    /// Update-listener id registered on [`Self::setting_service`] to apply
    /// `webSearchEndpoint` changes to [`Self::agent`] without a restart.
    web_search_settings_subscription: u64,
    /// Host-level MCP runtime: per-workspace server lifecycle, tools, status
    /// and workspace trust. Shared by the agent tool pipeline, the plugin-UI
    /// resource proxy and the `witcode-agent` channel.
    pub mcp: Arc<HostMcpRuntime>,
    /// Effective provider resolver used by [`Self::agent`]. Exposed so the
    /// `witcode-task` extension resolves models through the same shared resolver
    /// (including any `HostOptions::provider_resolver` override).
    pub provider_resolver: Arc<dyn AgentProviderResolver>,
    /// Effective approval broker used by [`Self::agent`]. Defaults to the
    /// fail-closed `DenyPermissionBroker`; exposed so `witcode-task` shares the
    /// exact injected broker instead of silently substituting another one.
    pub permission_broker: Arc<dyn PermissionBroker>,
    /// Production provider runtime headers broker shared with the default
    /// [`RuntimeProviderResolver`]. The renderer bridge answers pending
    /// request-verification events through [`ProviderRuntimeHeadersBroker::respond`]
    /// and cancels them through `cancel` / `cancel_session`.
    pub runtime_headers_broker: Arc<ProviderRuntimeHeadersBroker>,
    /// Interactive broker shared with the renderer bridge when configured.
    /// `None` in contexts that keep the fail-closed `DenyPermissionBroker`.
    pub interactive_permission_broker: Option<Arc<ManualPermissionBroker>>,
    /// Shared `AskUserQuestion` elicitation registry used by the agent
    /// runtime's tool port and by the `resolveInteraction` /
    /// `respondElicitation` bridges.
    pub elicitation_broker: Arc<crate::agent::elicitation::ElicitationBroker>,

    /// Late-bound channel extensions (`witcode-task`, `witcode-agent`). Stored as
    /// weak handles; [`crate::HostRuntime`] owns strong references so no Arc
    /// cycle forms with `WitCodeAgentService` (which holds `Arc<HostServices>`).
    extensions: RwLock<Vec<Weak<dyn HostChannelExtension>>>,

    // sync: mcp-sync, plugin-sync, skill-sync, settings-sync, user-config-sync, device-sync-state
    pub sync_services: SyncServiceSet,

    // remote: source-server-management, source-server-workspace, remote-projects, window-remote-projects
    pub remote_management_service: Arc<SourceServerManagementService>,
    pub remote_workspace_service: Arc<SourceServerWorkspaceService>,
    pub remote_projects_service: Arc<RemoteProjectService>,
    pub window_remote_projects_service: Arc<RemoteProjectService>,

    // extensions: plugins, plugin-management, extensions, extension-views, extension-grants
    pub plugins_service: Arc<PluginsService>,
    pub plugin_management_service: Arc<PluginManagementService>,
    pub extension_services: ExtensionServices,
    /// Hubs / gateways bridging out-of-process peers: the extension host
    /// supervisor, the desktop UI main process (sandbox host) and the session
    /// agent (tool-backed mentions). Owned for the host lifetime; the
    /// `src-tauri` layer attaches peers to these hubs.
    ///
    /// No explicit shutdown hook is needed: dropping `HostServices` drops the
    /// hubs, and a peer that drops its subscription fails every in-flight
    /// request (`unavailable`) instead of hanging.
    pub extension_backends: HostExtensionBackends,
    /// Lifecycle controller for the out-of-process extension host supervisor:
    /// owns the start/dispose serialization, bridge handle, last start error
    /// and the `extension.reload` fallback listener (only while no bridge is
    /// attached).
    extension_host_controller: Arc<ExtensionHostController>,

    // plugin UI + gen-ui: plugin-ui-bridge, plugin-ui-sampling, plugin-ui-app-tools, gen-ui
    pub plugin_ui_bridge_service: Arc<PluginUiBridgeService>,
    pub plugin_ui_sampling_service: Arc<PluginUiSamplingService>,
    pub plugin_ui_app_tools_service: Arc<PluginUiAppToolsService>,
    /// Host `plugin-ui-app-tools` backend: per-session exposed definitions and
    /// live-only call delivery to the renderer.
    pub plugin_ui_app_tools_backend: Arc<HostPluginUiAppToolsBackend>,
    pub gen_ui_service: Arc<GenUiService>,

    // worktrees: managed-worktrees, managed-worktree-inventory
    pub worktree_services: ManagedWorktreeServices,
    pub worktree_removal_gate: Arc<WorktreeRemovalGate>,

    // misc: cloud-content, highspeed-card, marketing-touch, off-peak-task,
    // prompt-attachment-transfer, voice-input, cua-permission, cua-pip-session
    pub misc_services: MiscServices,

    // oauth: oauth, coding-plan-subscription, bots
    pub oauth_service: Arc<OAuthService>,
    pub coding_plan_subscription_service: Arc<CodingPlanSubscriptionService>,
    pub bots_service: Arc<BotsService>,

    // conversation-share
    pub conversation_share_service: Arc<ConversationShareService>,
}

impl HostServices {
    /// Builds the host from `WitcodePaths` with default options.
    pub fn new(paths: WitcodePaths) -> HostResult<Self> {
        Self::with_options(HostOptions::new(paths))
    }

    /// Builds the host from the current process environment.
    pub fn from_env() -> HostResult<Self> {
        let paths = WitcodePaths::from_env()?;
        Self::with_options(HostOptions::new(paths))
    }

    /// Builds the host from explicit options, sharing credential/provider/V4
    /// runtimes across every service.
    pub fn with_options(options: HostOptions) -> HostResult<Self> {
        let HostOptions {
            paths,
            local_desktop_recovery,
            approval_broker,
            interactive_permission_broker,
            provider_resolver,
            permission_timeout_ms,
            max_steps,
            client_endpoint_origin,
            client_request_timeout,
            feedback_base_url,
            model_retry,
            mcp_config_paths,
            credential_cipher,
            runtime_headers_event_sink,
            runtime_headers_timeout,
            request_verification_required,
            sampling_timeout,
            web_search_endpoint,
            node_repl,
            preinstalled_environment,
            extension_host,
        } = options;
        let preinstalled_environment = preinstalled_environment
            .unwrap_or_else(|| Arc::new(PreinstalledEnvironment::default()));

        // ---- shared credential cipher / store ----
        let credentials_file = paths.credentials_file()?;
        let credential_env = CredentialEnv::from_witcode_env(paths.env());
        let cipher: Arc<dyn CredentialCipher> = match credential_cipher {
            Some(cipher) => cipher,
            None => Arc::new(SystemCredentialCipher::new(
                SystemCredentialCipherOptions::new(
                    credentials_file.clone(),
                    credential_env.clone(),
                ),
            )),
        };
        let credential_store = CredentialStore::new(credentials_file.clone(), Arc::clone(&cipher));
        let oauth_credentials: Arc<dyn OAuthCredentialAccess> =
            Arc::new(OAuthStoreCredentialAccess::new(credential_store.clone()));

        // ---- provider runtime headers broker (UI request-verification path) ----
        let runtime_headers_sink: ProviderRuntimeHeadersEventSink = runtime_headers_event_sink
            .unwrap_or_else(|| {
                Arc::new(|event| {
                    tracing::debug!(
                        request_id = %event.request_id,
                        provider_id = %event.provider_id,
                        "provider runtime headers request emitted without renderer sink"
                    );
                })
            });
        let mut runtime_headers_broker_builder =
            ProviderRuntimeHeadersBroker::new(runtime_headers_sink);
        if let Some(timeout) = runtime_headers_timeout {
            runtime_headers_broker_builder = runtime_headers_broker_builder.with_timeout(timeout);
        }
        let runtime_headers_broker = Arc::new(runtime_headers_broker_builder);

        // ---- settings, credential, system, onboarding-record, broadcast ----
        let setting_service = Arc::new(SettingService::new(SettingServiceOptions::new(
            paths.clone(),
        )));
        let credential_service = Arc::new(CredentialService::new(
            CredentialServiceOptions::new(credentials_file)
                .with_env(credential_env)
                .with_cipher(Arc::clone(&cipher))
                .with_local_desktop_recovery(local_desktop_recovery),
        ));
        let system_service = Arc::new(SystemService::new(SystemServiceOptions::from_paths(&paths)));
        let onboarding_record_service = Arc::new(OnboardingRecordService::new(
            OnboardingRecordServiceOptions::new(
                paths.onboarding_record_file(),
                witcode_settings::onboarding::static_user_id(None),
                witcode_settings::onboarding::no_existing_local_task(),
            ),
        ));
        let broadcast_service = Arc::new(BroadcastService::new(BroadcastServiceOptions::default()));
        let local_services = LocalServiceSet::new(
            Arc::clone(&setting_service),
            Arc::clone(&credential_service),
            Arc::clone(&system_service),
            Arc::clone(&onboarding_record_service),
            Arc::clone(&broadcast_service),
        );
        let register_options = if local_desktop_recovery {
            RegisterOptions::local_desktop()
        } else {
            RegisterOptions::default()
        };

        // ---- files / terminal / media preview ----
        let file_service = Arc::new(FileService::with_options(FileServiceOptions {
            paths: Some(paths.clone()),
            home_dir: Some(paths.os_home_dir()),
            ..FileServiceOptions::default()
        }));
        let file_watcher_service = Arc::new(FileWatcherService::new());
        let worktree_removal_gate = WorktreeRemovalGate::shared();
        let gate_for_terminal = Arc::clone(&worktree_removal_gate);
        let terminal_service = Arc::new(TerminalService::with_options(TerminalServiceOptions {
            preinstalled_environment: Arc::clone(&preinstalled_environment),
            is_cwd_blocked: Some(Arc::new(move |cwd: &str| {
                gate_for_terminal.is_removing(cwd)
            })),
            ..TerminalServiceOptions::default()
        }));
        let media_preview_service = Arc::new(MediaPreviewService::new((*file_service).clone()));

        // ---- git ----
        let git_service = Arc::new(GitService::new(paths.clone()));
        let git_checkpoint_service = Arc::new(GitCheckpointService::new(paths.clone()));

        // ---- provider services (one shared runtime) ----
        // Built-in `zhipu-account` providers receive their `entitled` /
        // `current` state from the shared credential store + account
        // connection settings (local source). Unknown / missing evidence
        // stays fail-closed (unentitled, not executable).
        let entitlement_source = Arc::new(LocalAccountEntitlementSource::new(
            paths.clone(),
            credential_store.clone(),
        ));
        let provider_runtime =
            ProviderRuntime::with_entitlement_source(paths.clone(), entitlement_source)
                .map_err(HostError::ProviderRuntime)?;
        let provider_settings =
            Arc::new(ProviderSettingsService::new(Arc::clone(&provider_runtime)));
        let model_selection = Arc::new(ModelSelectionService::new(Arc::clone(&provider_runtime)));
        let provisioning_target = Arc::new(ProviderProvisioningTargetService::new(
            Arc::clone(&provider_runtime),
            Arc::clone(&setting_service),
            credential_store.clone(),
        ));
        let provisioning_status = Arc::new(ProviderProvisioningStatusService::from_runtime(
            &provider_runtime,
        ));
        let provider_channels = ProviderChannelServices::new(
            provider_settings,
            model_selection,
            provisioning_target,
            provisioning_status,
        );

        // ---- project services (shared tasks-index DB + change hub) ----
        let project =
            ProjectHost::new(paths.clone()).map_err(|error| HostError::Project(error.message()))?;

        // ---- prompt assets ----
        let commands_service = Arc::new(CommandsService::new(CommandsServiceOptions::new(
            paths.clone(),
        )));
        let skills_service = Arc::new(SkillsService::new(SkillsServiceOptions::new(paths.clone())));
        let subagents_service = Arc::new(SubagentsService::new(SubagentsServiceOptions::new(
            paths.clone(),
        )));
        let hooks_service = Arc::new(HooksService::new(HooksServiceOptions::new(paths.clone())));
        let memory_service = Arc::new(MemoryService::new(MemoryServiceOptions::new(paths.clone())));
        let output_style_service = Arc::new(OutputStyleService::new(
            OutputStyleServiceOptions::new(paths.clone()),
        ));

        // ---- shared V4 runtime + session service ----
        let v4_runtime = Arc::new(InMemoryRuntime::with_defaults());
        let v4_bridge = Arc::new(InMemoryV4Bridge::with_runtime(Arc::clone(&v4_runtime)));
        let session_service = Arc::new(WitCodeSessionService::new(WitCodeSessionServiceOptions {
            v4_bridge: Some(v4_bridge),
            ..WitCodeSessionServiceOptions::new(paths.clone())
        }));

        // ---- client services ----
        let credential_access: Arc<dyn CredentialAccess> =
            Arc::new(StoreCredentialAccess::new(credential_store.clone()));

        let mut client_config_options = ClientConfigServiceOptions::new(paths.clone())
            .with_credentials(Arc::clone(&credential_access));
        if let Some(origin) = &client_endpoint_origin {
            client_config_options = client_config_options.with_endpoint_origin(origin.clone());
        }
        if let Some(timeout) = client_request_timeout {
            client_config_options = client_config_options.with_request_timeout(timeout);
        }
        let client_config_service = Arc::new(ClientConfigService::new(client_config_options));

        let mut client_scenes_options = ClientScenesServiceOptions::new(paths.clone());
        if let Some(origin) = &client_endpoint_origin {
            client_scenes_options = client_scenes_options.with_endpoint_origin(origin.clone());
        }
        if let Some(timeout) = client_request_timeout {
            client_scenes_options = client_scenes_options.with_request_timeout(timeout);
        }
        let client_scenes_service = Arc::new(ClientScenesService::new(client_scenes_options));

        let usage_stats_service = Arc::new(UsageStatsService::new(
            UsageStatsServiceOptions::new(paths.clone())
                .with_credentials(Arc::clone(&credential_access)),
        ));

        let mut feedback_options = FeedbackServiceOptions::new(paths.clone())
            .with_credentials(Arc::clone(&credential_access));
        if let Some(base_url) = &feedback_base_url {
            feedback_options = feedback_options.with_base_url(base_url.clone());
        }
        let feedback_service = Arc::new(FeedbackService::new(feedback_options));

        // ---- agent runtime (fail-closed default broker; runtime provider resolution) ----
        let broker: Arc<dyn PermissionBroker> = match approval_broker {
            Some(broker) => broker,
            None => match interactive_permission_broker.clone() {
                Some(broker) => broker as Arc<dyn PermissionBroker>,
                None => Arc::new(DenyPermissionBroker),
            },
        };
        let resolver: Arc<dyn AgentProviderResolver> = provider_resolver.unwrap_or_else(|| {
            let headers_interaction: Arc<dyn ProviderRuntimeHeadersInteraction> =
                Arc::clone(&runtime_headers_broker) as Arc<dyn ProviderRuntimeHeadersInteraction>;
            Arc::new(
                RuntimeProviderResolver::new(Arc::clone(&provider_runtime))
                    .with_credentials(credential_store.clone())
                    .with_runtime_headers_interaction(headers_interaction)
                    .with_request_verification_required(request_verification_required),
            )
        });
        let mut runtime_options = WorkspaceAgentRuntimeOptions::new(
            paths.clone(),
            Arc::clone(&v4_runtime),
            Arc::clone(&resolver),
            Arc::clone(&broker),
        );
        runtime_options.permission_timeout_ms = permission_timeout_ms;
        runtime_options.max_steps = max_steps;
        // G13: 会话创建唯一权威接入 host runtime（完整行 / entries / V4 会话）。
        runtime_options.session_service = Some(Arc::clone(&session_service));
        // Session runtime preferences (toolSearchMode /
        // nativeSearchEnhancementsEnabled / totalTokensReminderEnabled /
        // agentAlwaysBackgroundEnabled) are snapshotted on a session's first
        // activation. Read errors only warn and never block a turn.
        runtime_options.settings = Some(Arc::clone(&setting_service));
        if let Some(retry) = model_retry {
            runtime_options.model_retry = retry;
        }
        let runtime_options =
            runtime_options.with_preinstalled_environment(Arc::clone(&preinstalled_environment));
        let agent = WorkspaceAgentRuntime::new(runtime_options)?;
        // 模型目录与 provider resolver 共享同一个 ProviderRuntime，ListModels
        // 和模型选择看到的始终是同一份已发布快照。
        agent.attach_model_catalog(Arc::new(HostModelCatalogPort::new(Arc::clone(
            &provider_runtime,
        ))));
        // W4-A: production SubagentPort (`Agent` / `Task` tools). The port
        // holds a Weak runtime handle (no Arc cycle), the shared
        // SubagentsService for definition resolution, and the runtime's
        // SubagentRegistry for depth/concurrency/cancellation state.
        let subagent_port: Arc<dyn SubagentPort> = Arc::new(HostSubagentPort::new(
            Arc::downgrade(&agent),
            Arc::clone(&subagents_service),
            Arc::clone(agent.subagent_registry()),
        ));
        agent.attach_subagent_port(subagent_port);
        // G3: plugin-ui-app-tools backend (session definitions + live call events).
        // G12: WebSearch HTTP backend only when an endpoint is configured.
        // P0-8: `webSearchEndpoint` changes saved through `SettingService` are
        // applied without a host restart by the update listener registered
        // below (the backend lives in a swappable slot on the agent runtime).
        let initial_web_search = web_search_backend_from_endpoint(web_search_endpoint.as_deref())
            .map_err(HostError::Configuration)?;
        agent.set_web_search_backend(initial_web_search);
        let web_search_settings_subscription =
            register_web_search_settings_listener(&setting_service, &agent);

        // G7-2: `js` tool Node REPL runtime. The manager is created only when
        // enabled and Node can be resolved; otherwise no port is attached and
        // `js` keeps failing closed with the "no JS engine configured" error.
        let node_repl_manager = if node_repl.enabled {
            let runtime_dir = node_repl
                .runtime_dir
                .clone()
                .or_else(|| Some(paths.app_config_dir().join("extension-host")));
            let manager = NodeReplManager::new(node_repl.to_manager_config(runtime_dir));
            if manager.node_available() {
                Some(manager)
            } else {
                tracing::warn!(
                    "Node.js runtime not found; the `js` tool stays unavailable (no JS engine configured)"
                );
                None
            }
        } else {
            None
        };
        let node_repl_port = node_repl_manager.as_ref().map(|manager| {
            let port = Arc::new(HostNodeReplPort::new(Arc::clone(manager)));
            agent.attach_node_repl_port(Arc::clone(&port));
            port
        });

        // ---- MCP runtime: lazy per-workspace servers, tools, status and trust ----
        let mut mcp_runtime = HostMcpRuntime::new(paths.clone())
            .with_preinstalled_environment(Arc::clone(&preinstalled_environment));
        if let Some(config_paths) = mcp_config_paths {
            mcp_runtime = mcp_runtime.with_config_paths(config_paths);
        }
        let mcp = Arc::new(mcp_runtime);
        agent.attach_mcp_runtime(Arc::clone(&mcp));

        // G3: plugin-ui-app-tools backend (session definitions + live call events).
        // Reserved names = built-in tools + live MCP tool names, so `applied`
        // never includes a tool shadowed by the static registry or MCP bridge.
        let app_tools_publisher = Arc::new(V4AppToolCallPublisher::new(Arc::clone(&v4_runtime)));
        let mcp_for_reserved = Arc::clone(&mcp);
        let app_tools_reserved: SessionReservedToolNamesFn = Arc::new(move |_session_id: &str| {
            let mut names: std::collections::HashSet<String> = witcode_tools::BUILTIN_TOOL_NAMES
                .iter()
                .map(|name| (*name).to_string())
                .collect();
            names.extend(mcp_for_reserved.live_tool_names());
            names
        });
        let plugin_ui_app_tools_backend = HostPluginUiAppToolsBackend::new_with_session_reserved(
            agent.session_liveness_registry().as_checker(),
            app_tools_publisher,
            app_tools_reserved,
        );

        // ---- shared WitCode API origin for cloud-backed services ----
        // Honors the explicit HostOptions override (tests / staging) and falls
        // back to the environment-resolved official endpoint origin.
        let endpoint_origin = client_endpoint_origin
            .as_deref()
            .map(str::trim)
            .filter(|origin| !origin.is_empty())
            .map(|origin| origin.trim_end_matches('/').to_owned())
            .unwrap_or_else(|| resolve_witcode_endpoint_origin(paths.env()));

        // ---- sync: mcp-sync, plugin-sync, skill-sync, settings-sync,
        // user-config-sync, device-sync-state (settings-sync shares SettingService)
        let sync_services = SyncServiceSet::new(
            Arc::new(McpSyncService::new(paths.clone())),
            Arc::new(PluginSyncService::new(paths.clone())),
            Arc::new(SkillSyncService::new(paths.clone())),
            Arc::new(SettingsSyncService::with_options(SettingsSyncOptions {
                paths: paths.clone(),
                setting_service: Some(Arc::clone(&setting_service)),
            })),
            Arc::new(UserConfigSyncService::new(paths.clone())),
            Arc::new(DeviceSyncStateService::new(paths.clone())),
        );

        // ---- remote: shared credential store, workspace service, CLI transport ----
        let remote_workspace_service = Arc::new(SourceServerWorkspaceService::new(paths.clone()));
        let remote_credentials: Arc<dyn witcode_remote::CredentialAccess> =
            Arc::new(RemoteStoreCredentialAccess::new(credential_store.clone()));
        let remote_management_service = Arc::new(SourceServerManagementService::with_options(
            ManagementOptions::new(&paths, Arc::new(CliSourceServerTransport::new()))
                .with_credentials(remote_credentials)
                .with_workspace_service(Arc::clone(&remote_workspace_service)),
        ));
        let remote_projects_service = Arc::new(RemoteProjectService::with_options(
            RemoteProjectServiceOptions::from_paths(&paths),
        ));
        let window_remote_projects_service = Arc::new(RemoteProjectService::with_options(
            RemoteProjectServiceOptions::from_paths(&paths).with_controller(false),
        ));

        // ---- extension host backends: one bundle of hubs/gateways shared by the
        // extension host supervisor, the desktop UI main process and the session
        // agent. Created before the extension services so `extensions`,
        // `extension-views`, `composer.mention`, `gen-ui` and `plugin-ui-bridge`
        // all talk to the same peer connections instead of the fail-closed
        // `unavailable` defaults. ----
        let plugin_ui_sampling_backend: Arc<dyn PluginUiSamplingBackend> =
            Arc::new(HostPluginUiSamplingBackend::new(Arc::clone(&resolver)));
        let extension_backends = HostExtensionBackends::new()
            .with_plugin_ui_sampling_backend(plugin_ui_sampling_backend)
            .with_plugin_ui_app_tools_backend(Arc::clone(&plugin_ui_app_tools_backend));
        let extension_host_backend: Arc<dyn ExtensionHostBackend> =
            extension_backends.extension_host.clone();
        let mention_tool_backend: Arc<dyn MentionToolBackend> =
            extension_backends.mention_tools.clone();

        // ---- extensions: shared plugin store, real extension host backend ----
        // PluginManagementService owns its store; share that exact instance with
        // the plugins and extensions services so all three observe one store.
        let plugin_management_service = Arc::new(PluginManagementService::with_options(
            PluginManagementOptions::new(paths.clone()),
        ));
        let plugin_store = plugin_management_service.store();
        let plugins_service = Arc::new(PluginsService::from_store(Arc::clone(&plugin_store), None));
        let extension_services = ExtensionServices::with_options(ExtensionOptions {
            paths: paths.clone(),
            backend: Some(extension_host_backend),
            sandbox: Some(extension_backends.extension_sandbox_registrar()),
            mention_tools: Some(mention_tool_backend),
            inventory_workspace_path: Some(paths.data_base_dir().to_path_buf()),
            plugin_store: Some(Arc::clone(&plugin_store)),
        });
        // A5: out-of-process extension host lifecycle. Constructing the
        // controller only captures shared handles and (when enabled) registers
        // the `extension.reload` fallback listener; it never probes Node,
        // reads settings, creates runtime_dir or spawns a child process.
        let extension_host_controller = ExtensionHostController::new(
            extension_host,
            paths.clone(),
            Arc::clone(&setting_service),
            Arc::clone(&extension_services.runtime),
            Arc::clone(&extension_backends.extension_host),
            Arc::clone(&extension_backends.extension_host_hub),
        );

        // ---- plugin UI + gen-ui: MCP resource reads through the host MCP
        // runtime, sandbox registration / UI tool calls through the `plugin-ui`
        // hub, gen-ui sandbox through the same hub ----
        let mcp_plugin_ui_backend: Arc<dyn PluginUiBridgeBackend> = Arc::new(
            HostMcpPluginUiBackend::new(Arc::clone(&mcp))
                .with_plugin_store(Arc::clone(&plugin_store))
                .with_session_authority(Arc::clone(&v4_runtime), paths.clone()),
        );
        let plugin_ui_bridge_service = Arc::new(PluginUiBridgeService::with_backend(
            extension_backends.compose_plugin_ui_bridge_backend(mcp_plugin_ui_backend),
        ));
        let default_sampling_timeout = PluginUiSamplingOptions::default().timeout;
        // Every sampling entry validates the scope through the real
        // `plugin-ui-bridge` backend (instance registry + plugin catalog +
        // session ownership).
        let sampling_validator: Arc<dyn witcode_plugin_ui::PluginUiSamplingInstanceValidator> =
            plugin_ui_bridge_service.clone();
        let sampling_options = PluginUiSamplingOptions {
            backend: extension_backends.plugin_ui_sampling_backend(),
            timeout: sampling_timeout.unwrap_or(default_sampling_timeout),
            validator: Some(sampling_validator),
        };
        let plugin_ui_sampling_service =
            Arc::new(PluginUiSamplingService::with_options(sampling_options));
        // Direct `plugin-ui-bridge` close/recycle calls (desktop UI channel)
        // must abort in-flight sampling and retire its ledger just like the
        // agent-service close/recycle methods. Weak reference avoids an Arc
        // cycle between the two services.
        let weak_sampling = Arc::downgrade(&plugin_ui_sampling_service);
        plugin_ui_bridge_service.set_instance_invalidator(Arc::new(move |token: &str| {
            if let Some(sampling) = weak_sampling.upgrade() {
                sampling.invalidate_instance(token);
            }
        }));
        let plugin_ui_app_tools_service = Arc::new(PluginUiAppToolsService::with_backend(
            Arc::clone(&plugin_ui_app_tools_backend) as Arc<dyn PluginUiAppToolsBackend>,
        ));
        agent.attach_app_tools(Arc::new(HostAppToolsRuntime::new(
            Arc::clone(&plugin_ui_app_tools_backend),
            Arc::clone(&plugin_ui_app_tools_service),
        )));
        let gen_ui_service = Arc::new(GenUiService::with_registrar(
            paths.clone(),
            extension_backends.gen_ui_registrar(),
        ));

        // ---- oauth / coding-plan / bots: shared Host credential store ----
        let oauth_service = Arc::new(OAuthService::with_options(
            OAuthServiceOptions::new()
                .paths(paths.clone())
                .credentials(Arc::clone(&oauth_credentials)),
        ));
        let coding_plan_subscription_service =
            Arc::new(CodingPlanSubscriptionService::with_options(
                CodingPlanSubscriptionServiceOptions::new()
                    .paths(paths.clone())
                    .credentials(Arc::clone(&oauth_credentials)),
            ));
        let bots_service = Arc::new(BotsService::with_options(
            BotsServiceOptions::new(paths.clone()).credentials(Arc::clone(&oauth_credentials)),
        ));
        // G6: topic resource authorization/download via the shared BotsService.
        agent.attach_bots_service(Arc::clone(&bots_service));

        // ---- conversation-share: shared credential token + origin ----
        let conversation_share_service = Arc::new(ConversationShareService::with_options(
            ConversationShareServiceOptions::new(paths.clone())
                .with_origin(endpoint_origin.clone())
                .with_token_provider(share_token_provider(credential_store.clone())),
        ));

        // ---- misc: shared asset registry / paths / credential material ----
        let marketing_assets = Arc::new(MarketingAssetRegistry::new());
        let marketing_assets_for_hook = Arc::clone(&marketing_assets);
        let cloud_content = Arc::new(CloudContentService::with_options(
            CloudContentServiceOptions::for_paths(&paths, Some(Arc::clone(&marketing_assets))),
        ));
        let draw_headers = high_speed_draw_headers_provider(
            &paths,
            Arc::clone(&oauth_credentials),
            Arc::clone(&setting_service),
        );
        let healthy_headers = high_speed_healthy_headers_provider(Arc::clone(&oauth_credentials));
        let highspeed_transport = Arc::new(HttpHighspeedTransport::with_options(
            HttpHighspeedTransportOptions::new(
                format!("{endpoint_origin}/api/v1/highspeed/draw"),
                format!("{endpoint_origin}/api/v1/highspeed/"),
                draw_headers,
                healthy_headers,
            ),
        ));
        let highspeed_card = Arc::new(HighspeedCardService::new(
            HighspeedCardServiceOptions::new(highspeed_transport)
                .with_resolve_healthy_identity(high_speed_healthy_identity_resolver(Arc::clone(
                    &oauth_credentials,
                )))
                .with_resolve_inference_auth(high_speed_inference_auth_resolver(
                    &paths,
                    Arc::clone(&oauth_credentials),
                    Arc::clone(&setting_service),
                ))
                .with_resolve_coding_plan_supported(high_speed_coding_plan_supported_resolver(
                    &paths,
                    Arc::clone(&oauth_credentials),
                    Arc::clone(&setting_service),
                ))
                .with_resolve_model_covered(high_speed_model_covered_resolver(Arc::clone(
                    &provider_runtime,
                ))),
        ));
        let marketing_touch = Arc::new(MarketingTouchService::new(
            MarketingTouchServiceOptions::new(
                format!("{endpoint_origin}/"),
                env!("CARGO_PKG_VERSION"),
                marketing_token_provider(credential_store.clone()),
                marketing_device_mid_provider(paths.clone()),
            )
            .with_on_snapshot(Arc::new(
                move |snapshot: &witcode_misc_services::MarketingTouchSnapshot| {
                    marketing_assets_for_hook.accept_assets(&snapshot.assets);
                },
            )),
        ));
        let off_peak_client: Arc<dyn OffPeakServerClient> = Arc::new(HostOffPeakServerClient::new(
            endpoint_origin.clone(),
            paths.clone(),
            Arc::clone(&oauth_credentials),
            Arc::clone(&setting_service),
        ));
        let off_peak_task = Arc::new(OffPeakTaskService::with_options(
            OffPeakTaskServiceOptions::for_paths(&paths, off_peak_client)
                .with_resolve_coding_plan_support(off_peak_coding_plan_support_resolver(
                    &paths,
                    Arc::clone(&oauth_credentials),
                    Arc::clone(&setting_service),
                ))
                .with_resolve_model_selection(off_peak_model_selection_resolver(
                    &paths,
                    Arc::clone(&oauth_credentials),
                    Arc::clone(&setting_service),
                )),
        ));
        if tokio::runtime::Handle::try_current().is_ok() {
            off_peak_task.start_sync();
        }
        agent.attach_off_peak_service(Arc::clone(&off_peak_task));
        let prompt_attachment_transfer = Arc::new(PromptAttachmentTransferService::with_options(
            PromptAttachmentTransferServiceOptions::for_paths(&paths),
        ));
        let voice_input = Arc::new(VoiceInputService::new());
        let cua_permission = Arc::new(CuaPermissionService::unavailable());
        let cua_pip_session = Arc::new(CuaPipSessionService::unavailable());
        let misc_services = MiscServices::new(
            cloud_content,
            highspeed_card,
            marketing_touch,
            off_peak_task,
            prompt_attachment_transfer,
            voice_input,
            cua_permission,
            cua_pip_session,
        );

        // ---- managed worktrees: shared terminal service, V4 runtime, agent
        // runtime and removal gate ----
        let worktree_services = ManagedWorktreeServices::with_options(
            ManagedWorktreeOptions::new(paths.clone())
                .with_runtime(Arc::new(HostWorktreeRuntimePort::new(
                    Arc::clone(&terminal_service),
                    Arc::clone(&agent),
                )))
                .with_agent(Arc::new(HostWorktreeAgentPort::new(Arc::clone(
                    &v4_runtime,
                ))))
                .with_removal_gate(Arc::clone(&worktree_removal_gate)),
        );

        Ok(Self {
            paths,
            register_options,
            local_services,
            setting_service,
            credential_service,
            credential_store,
            system_service,
            onboarding_record_service,
            broadcast_service,
            file_service,
            file_watcher_service,
            terminal_service,
            media_preview_service,
            git_service,
            git_checkpoint_service,
            provider_runtime,
            provider_channels,
            project,
            commands_service,
            skills_service,
            subagents_service,
            hooks_service,
            memory_service,
            output_style_service,
            v4_runtime,
            session_service,
            client_config_service,
            client_scenes_service,
            usage_stats_service,
            feedback_service,
            elicitation_broker: agent.elicitation_broker().clone(),
            agent,
            node_repl_manager,
            node_repl_port,
            web_search_settings_subscription,
            mcp,
            provider_resolver: resolver,
            permission_broker: broker,
            interactive_permission_broker,
            runtime_headers_broker,
            extensions: RwLock::new(Vec::new()),
            sync_services,
            remote_management_service,
            remote_workspace_service,
            remote_projects_service,
            window_remote_projects_service,
            plugins_service,
            plugin_management_service,
            extension_services,
            extension_backends,
            extension_host_controller,
            plugin_ui_bridge_service,
            plugin_ui_sampling_service,
            plugin_ui_app_tools_service,
            plugin_ui_app_tools_backend,
            gen_ui_service,
            worktree_services,
            worktree_removal_gate,
            misc_services,
            oauth_service,
            coding_plan_subscription_service,
            bots_service,
            conversation_share_service,
        })
    }
}

impl HostServices {
    /// Whether the `js` tool's Node REPL runtime is attached.
    pub fn node_repl_available(&self) -> bool {
        self.node_repl_port.is_some()
    }

    /// Supervisor-backed Node REPL manager when enabled and Node is available.
    pub fn node_repl_manager(&self) -> Option<&Arc<NodeReplManager>> {
        self.node_repl_manager.as_ref()
    }

    /// Node REPL port attached to the agent runtime (`js` tool).
    pub fn node_repl_port(&self) -> Option<&Arc<HostNodeReplPort>> {
        self.node_repl_port.as_ref()
    }

    /// Disposes every Node REPL worker process. Idempotent.
    pub async fn dispose_node_repl(&self) {
        if let Some(manager) = &self.node_repl_manager {
            manager.dispose_all().await;
        }
    }

    /// Disposes one session's Node REPL worker. Idempotent.
    pub async fn dispose_node_repl_session(&self, session_id: &str) {
        if let Some(manager) = &self.node_repl_manager {
            manager.dispose_session(session_id).await;
        }
    }

    /// Re-reads `webSearchEndpoint` from the host settings and updates the
    /// WebSearch backend immediately.
    ///
    /// Settings updates applied through [`Self::setting_service`] are also
    /// picked up automatically by the registered update listener; this method
    /// is the explicit refresh path. A blank/unset endpoint removes the backend
    /// (`WebSearch` fails closed with "not configured"), and an invalid endpoint
    /// removes the backend and returns a structured configuration error.
    pub async fn refresh_web_search_endpoint(&self) -> Result<(), HostError> {
        let settings = self.setting_service.get().await.map_err(|error| {
            HostError::Configuration(sanitize_error_text(&format!(
                "failed to read webSearchEndpoint setting: {error}"
            )))
        })?;
        let endpoint = settings.get("webSearchEndpoint").and_then(Json::as_str);
        match web_search_backend_from_endpoint(endpoint) {
            Ok(backend) => {
                self.agent.set_web_search_backend(backend);
                Ok(())
            }
            Err(message) => {
                self.agent.set_web_search_backend(None);
                Err(HostError::Configuration(message))
            }
        }
    }

    /// Hub for the desktop UI / main-process peer (sandbox host and plugin-UI
    /// tool calls).
    pub fn plugin_ui_hub(&self) -> &Arc<HostChannelHub> {
        &self.extension_backends.plugin_ui_hub
    }

    /// Hub for the extension host supervisor peer (`extension.*` requests).
    pub fn extension_host_hub(&self) -> &Arc<HostChannelHub> {
        &self.extension_backends.extension_host_hub
    }

    /// Hub for the session agent peer (tool-backed `composer.mention`).
    pub fn session_hub(&self) -> &Arc<HostChannelHub> {
        &self.extension_backends.session_hub
    }

    /// Extension host gateway shared with the `witcode-extensions` runtime.
    pub fn extension_host(&self) -> &Arc<HostExtensionHostGateway> {
        &self.extension_backends.extension_host
    }

    /// Starts the out-of-process extension host supervisor.
    ///
    /// Idempotent and serialized: concurrent or repeated calls return the same
    /// bridge handle once started (even outside a Tokio runtime). An actual
    /// start attempt requires a Tokio runtime context. The supervisor is only
    /// created here (never during [`Self::with_options`]).
    ///
    /// After [`Self::dispose_extension_host`] every call fails with a
    /// structured configuration error (`disposed`) without overwriting
    /// [`Self::extension_host_last_error`].
    ///
    /// When the extension host is disabled/unconfigured this returns a
    /// structured [`HostError::Configuration`] without spawning anything.
    /// Start failures (Node missing, runtime directory not writable, proxy
    /// settings unreadable, supervisor start/init failure) are recorded in
    /// [`Self::extension_host_last_error`], keep the gateway detached with a
    /// visible stop reason, and leave no half-started supervisor behind so a
    /// later call retries with a fresh one.
    pub async fn start_extension_host(&self) -> Result<Arc<ExtensionHostBridge>, HostError> {
        self.extension_host_controller.start().await
    }

    /// Bridge handle after a successful start.
    ///
    /// `None` before the first successful start. After
    /// [`Self::dispose_extension_host`] the handle is retained (it reports
    /// [`ExtensionHostBridge::is_disposed`] and the gateway reports `stopped`)
    /// because the supervisor cannot be restarted once disposed.
    pub fn extension_host_bridge(&self) -> Option<Arc<ExtensionHostBridge>> {
        self.extension_host_controller.bridge()
    }

    /// Disposes the extension host supervisor, its hub listener and forwarding
    /// tasks, and marks the gateway stopped (`"extension host disposed"`).
    ///
    /// Idempotent; never panics. Intended for the application exit path.
    pub async fn dispose_extension_host(&self) {
        self.extension_host_controller.dispose().await;
    }

    /// Most recent structured start failure message for the extension host,
    /// cleared by a successful [`Self::start_extension_host`].
    pub fn extension_host_last_error(&self) -> Option<String> {
        self.extension_host_controller.last_error()
    }

    /// Registers a weak handle to an extension owned by [`crate::HostRuntime`].
    pub(crate) fn register_extension_weak(&self, extension: Weak<dyn HostChannelExtension>) {
        self.extensions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(extension);
    }

    /// Currently live extensions (used by [`crate::register_all`]).
    pub(crate) fn extension_channels(&self) -> Vec<Arc<dyn HostChannelExtension>> {
        self.extensions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    /// Channel names provided by live installed extensions.
    pub fn extension_channel_names(&self) -> Vec<&'static str> {
        self.extension_channels()
            .iter()
            .flat_map(|extension| extension.channel_names().iter().copied())
            .collect()
    }

    /// Extension channel names required by the 66-channel contract that are
    /// not currently installed (empty for a fully wired [`crate::HostRuntime`]).
    pub fn missing_extension_channel_names(&self) -> Vec<&'static str> {
        let installed = self.extension_channel_names();
        EXTENSION_CHANNELS
            .iter()
            .copied()
            .filter(|name| !installed.contains(name))
            .collect()
    }

    /// Contract channels that would not be registered by [`crate::register_all`]
    /// on this host instance. Built-in channels are always registered; only
    /// uninstalled extension channels can be missing.
    pub fn uncovered_channel_names(&self) -> Vec<&'static str> {
        let installed = self.extension_channel_names();
        IMPLEMENTED_CHANNELS
            .iter()
            .copied()
            .filter(|name| EXTENSION_CHANNELS.contains(name) && !installed.contains(name))
            .collect()
    }
}

impl Drop for HostServices {
    fn drop(&mut self) {
        self.setting_service
            .unsubscribe_updates(self.web_search_settings_subscription);
        self.misc_services.off_peak_task.stop_sync();
        self.mcp.schedule_shutdown();
    }
}

// ── WebSearch endpoint / child-process proxy settings helpers ──────────────

/// Builds the WebSearch backend for an optional configured endpoint. Blank or
/// missing endpoints keep `WebSearch` fail-closed (`Ok(None)`); invalid URLs
/// fail with a sanitized configuration message.
fn web_search_backend_from_endpoint(
    endpoint: Option<&str>,
) -> Result<Option<Arc<dyn WebSearchBackend>>, String> {
    match endpoint.map(str::trim).filter(|value| !value.is_empty()) {
        Some(endpoint) => witcode_tools::tool::handlers::web::HttpWebSearchBackend::new(endpoint)
            .map(|backend| Some(Arc::new(backend) as Arc<dyn WebSearchBackend>))
            .map_err(|error| sanitize_error_text(&error.message)),
        None => Ok(None),
    }
}

/// Applies `webSearchEndpoint` updates saved through `SettingService` to the
/// agent runtime without a host restart.
fn register_web_search_settings_listener(
    setting_service: &Arc<SettingService>,
    agent: &Arc<WorkspaceAgentRuntime>,
) -> u64 {
    let weak_agent = Arc::downgrade(agent);
    let weak_settings = Arc::downgrade(setting_service);
    setting_service.subscribe_updates(Arc::new(move |event: SettingUpdatedEvent| {
        if !event.keys.iter().any(|key| key == "webSearchEndpoint") {
            return;
        }
        let (Some(agent), Some(setting_service)) = (weak_agent.upgrade(), weak_settings.upgrade())
        else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "webSearchEndpoint was updated outside a Tokio runtime; restart the host to apply it"
            );
            return;
        };
        handle.spawn(async move {
            let settings = match setting_service.get().await {
                Ok(settings) => settings,
                Err(error) => {
                    agent.set_web_search_backend(None);
                    tracing::warn!(
                        "failed to re-read settings after a webSearchEndpoint update; WebSearch stays fail-closed: {}",
                        sanitize_error_text(&error.to_string())
                    );
                    return;
                }
            };
            let endpoint = settings.get("webSearchEndpoint").and_then(Json::as_str);
            match web_search_backend_from_endpoint(endpoint) {
                Ok(backend) => {
                    tracing::info!(
                        configured = backend.is_some(),
                        "webSearchEndpoint applied to the WebSearch backend"
                    );
                    agent.set_web_search_backend(backend);
                }
                Err(message) => {
                    agent.set_web_search_backend(None);
                    tracing::warn!(
                        "webSearchEndpoint is invalid; WebSearch stays fail-closed: {message}"
                    );
                }
            }
        });
    }))
}

/// Reads the persisted proxy settings (`httpProxy` / `httpProxyNoProxy` /
/// `httpProxyCaCertPath`) for `paths` from the host settings files, validates
/// them with the canonical [`ProxySettings`] parser and maps them onto the
/// child-process [`NetworkSettings`] used by Node workers (`node_repl`).
///
/// Missing settings files mean "no proxy configured". Unreadable/invalid files
/// or invalid proxy fields fail closed with [`HostError::Configuration`].
pub fn network_settings_from_paths(paths: &WitcodePaths) -> Result<NetworkSettings, HostError> {
    let proxy = witcode_settings::proxy::load_proxy_settings_from_files(
        &paths.setting_file(),
        &paths.bootstrap_setting_file(),
    )
    .map_err(|error| {
        HostError::Configuration(sanitize_error_text(&format!(
            "invalid proxy settings: {error}"
        )))
    })?;
    Ok(network_settings_from_proxy_settings(&proxy))
}

fn network_settings_from_proxy_settings(proxy: &ProxySettings) -> NetworkSettings {
    let proxy_url = proxy.proxy_url().map(|url| url.as_str().to_owned());
    let no_proxy = proxy.no_proxy();
    NetworkSettings {
        http_proxy: proxy_url.clone(),
        https_proxy: proxy_url,
        no_proxy: if no_proxy.is_empty() {
            None
        } else {
            Some(no_proxy.join(","))
        },
        node_extra_ca_certs: proxy.ca_cert_path().map(Path::to_path_buf),
    }
}

/// Reads the persisted `webSearchEndpoint` setting for `paths` and validates it
/// with the shared settings schema. Returns `Ok(None)` when absent, `null` or
/// blank; invalid values fail closed with [`HostError::Configuration`].
pub fn web_search_endpoint_from_paths(paths: &WitcodePaths) -> Result<Option<String>, HostError> {
    let Some(settings) = read_raw_host_settings(paths)? else {
        return Ok(None);
    };
    let value = settings
        .get("webSearchEndpoint")
        .cloned()
        .unwrap_or(Json::Null);
    if value.is_null() {
        return Ok(None);
    }
    let patch = serde_json::json!({ "webSearchEndpoint": value });
    let fields = witcode_settings::setting::normalize_settings_patch(&patch).map_err(|error| {
        HostError::Configuration(sanitize_error_text(&format!(
            "invalid `webSearchEndpoint` setting: {error}"
        )))
    })?;
    match fields.get("webSearchEndpoint") {
        None | Some(None) | Some(Some(Json::Null)) => Ok(None),
        Some(Some(Json::String(endpoint))) => Ok(Some(endpoint.clone())),
        Some(Some(_)) => Err(HostError::Configuration(
            "invalid `webSearchEndpoint` setting: expected a URL string".to_owned(),
        )),
    }
}

/// Raw settings JSON object from the host settings files, mirroring the proxy
/// loader precedence (`setting.json`, then the bootstrap pointer, following a
/// `dataBaseDir` relocation pointer).
fn read_raw_host_settings(paths: &WitcodePaths) -> Result<Option<Map<String, Json>>, HostError> {
    let candidates = [paths.setting_file(), paths.bootstrap_setting_file()];
    for candidate in candidates {
        let text = match std::fs::read_to_string(&candidate) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(HostError::Configuration(sanitize_error_text(&format!(
                    "failed to read settings file {}: {error}",
                    candidate.display()
                ))))
            }
        };
        let value: Json = serde_json::from_str(&text).map_err(|error| {
            HostError::Configuration(sanitize_error_text(&format!(
                "failed to parse settings file {}: {error}",
                candidate.display()
            )))
        })?;
        let Some(object) = value.as_object() else {
            return Err(HostError::Configuration(sanitize_error_text(&format!(
                "settings file {} must contain a JSON object",
                candidate.display()
            ))));
        };
        if let Some(relocated) = relocated_settings_path(object) {
            match std::fs::read_to_string(&relocated) {
                Ok(relocated_text) => {
                    let relocated_value: Json =
                        serde_json::from_str(&relocated_text).map_err(|error| {
                            HostError::Configuration(sanitize_error_text(&format!(
                                "failed to parse settings file {}: {error}",
                                relocated.display()
                            )))
                        })?;
                    return relocated_value
                        .as_object()
                        .cloned()
                        .map(Some)
                        .ok_or_else(|| {
                            HostError::Configuration(sanitize_error_text(&format!(
                                "settings file {} must contain a JSON object",
                                relocated.display()
                            )))
                        });
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Some(object.clone()));
                }
                Err(error) => {
                    return Err(HostError::Configuration(sanitize_error_text(&format!(
                        "failed to read settings file {}: {error}",
                        relocated.display()
                    ))))
                }
            }
        }
        return Ok(Some(object.clone()));
    }
    Ok(None)
}

fn relocated_settings_path(object: &Map<String, Json>) -> Option<PathBuf> {
    const SETTINGS_FIELDS: [&str; 7] = [
        "providerFamilyDomain",
        "providerFamilyConnectionSelections",
        "witcodeEndpointOrigin",
        "model",
        "httpProxy",
        "httpProxyNoProxy",
        "httpProxyCaCertPath",
    ];
    if SETTINGS_FIELDS.iter().any(|key| object.contains_key(*key)) {
        return None;
    }
    let base = object.get("dataBaseDir")?.as_str()?.trim();
    if base.is_empty() {
        return None;
    }
    Some(
        Path::new(base)
            .join(".witcode")
            .join("v2")
            .join("setting.json"),
    )
}

// ── extension host lifecycle controller (A5) ────────────────────────────────

const EXTENSION_HOST_DISABLED_ERROR: &str = "extension host is disabled";
const EXTENSION_HOST_DISPOSED_ERROR: &str =
    "extension host has been disposed and cannot be restarted";

/// Upper bound for waiting on an in-flight start to observe the dispose
/// cancellation before exit proceeds anyway.
const DISPOSE_START_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

fn disposed_error() -> HostError {
    HostError::Configuration(EXTENSION_HOST_DISPOSED_ERROR.to_owned())
}

fn disposed_during_start_error() -> HostError {
    HostError::Configuration("extension host was disposed during startup".to_owned())
}

fn request_is_pending(hub: &Weak<HostChannelHub>, request_id: u64) -> bool {
    hub.upgrade().is_some_and(|hub| hub.is_pending(request_id))
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn extension_host_setting_string(
    settings: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, HostError> {
    match settings.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(HostError::Configuration(format!(
            "invalid extension host proxy setting `{key}`: expected a string"
        ))),
    }
}

/// Maps host settings (`httpProxy` / `httpProxyNoProxy` / `httpProxyCaCertPath`)
/// onto the supervisor's child environment settings. A single configured proxy
/// applies to both HTTP and HTTPS, matching the MCP network precedent.
fn network_settings_from_app_settings(
    settings: &Map<String, Json>,
) -> Result<NetworkSettings, HostError> {
    let proxy = extension_host_setting_string(settings, "httpProxy")?;
    let no_proxy = extension_host_setting_string(settings, "httpProxyNoProxy")?;
    let ca_cert = extension_host_setting_string(settings, "httpProxyCaCertPath")?;
    Ok(NetworkSettings {
        http_proxy: proxy.clone(),
        https_proxy: proxy,
        no_proxy,
        node_extra_ca_certs: ca_cert.map(PathBuf::from),
    })
}

/// Owns the extension host supervisor lifecycle for one [`HostServices`].
///
/// The fallback hub listener is registered only while no bridge is running
/// (when enabled): it handles `extension.reload` by starting the host and then
/// reloading it, and fails every other request closed with `unavailable`. It is
/// removed before [`ExtensionHostBridge::start`] so the bridge's own listener
/// is the single responder while running, and restored after a failed start so
/// the UI can retry.
struct ExtensionHostController {
    options: Option<ExtensionHostStartOptions>,
    paths: WitcodePaths,
    setting_service: Arc<SettingService>,
    runtime: Arc<ExtensionRuntime>,
    gateway: Arc<HostExtensionHostGateway>,
    hub: Arc<HostChannelHub>,
    bridge: OnceLock<Arc<ExtensionHostBridge>>,
    start_lock: tokio::sync::Mutex<()>,
    reload_lock: tokio::sync::Mutex<()>,
    last_error: Mutex<Option<String>>,
    runtime_handle: Mutex<Option<tokio::runtime::Handle>>,
    self_weak: OnceLock<Weak<ExtensionHostController>>,
    fallback_subscription: Mutex<Option<HostSubscription>>,
    disposed: AtomicBool,
    starting: AtomicBool,
    fallback_reload_epoch: AtomicU64,
    /// Latched to `true` by [`ExtensionHostController::dispose`] so an
    /// in-flight [`ExtensionHostBridge::start`] is cancelled promptly instead
    /// of running until Node init/attach confirmation times out.
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

/// Clears the `starting` flag on every exit path of [`ExtensionHostController::start`].
struct StartingFlag<'a>(&'a AtomicBool);

impl Drop for StartingFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl ExtensionHostController {
    fn new(
        options: Option<ExtensionHostStartOptions>,
        paths: WitcodePaths,
        setting_service: Arc<SettingService>,
        runtime: Arc<ExtensionRuntime>,
        gateway: Arc<HostExtensionHostGateway>,
        hub: Arc<HostChannelHub>,
    ) -> Arc<Self> {
        let (cancel_tx, _) = tokio::sync::watch::channel(false);
        let controller = Arc::new(Self {
            options,
            paths,
            setting_service,
            runtime,
            gateway,
            hub,
            bridge: OnceLock::new(),
            start_lock: tokio::sync::Mutex::new(()),
            reload_lock: tokio::sync::Mutex::new(()),
            last_error: Mutex::new(None),
            runtime_handle: Mutex::new(tokio::runtime::Handle::try_current().ok()),
            self_weak: OnceLock::new(),
            fallback_subscription: Mutex::new(None),
            disposed: AtomicBool::new(false),
            starting: AtomicBool::new(false),
            fallback_reload_epoch: AtomicU64::new(0),
            cancel_tx,
        });
        let _ = controller.self_weak.set(Arc::downgrade(&controller));
        controller.ensure_reload_fallback();
        controller
    }

    fn is_enabled(&self) -> bool {
        self.options
            .as_ref()
            .map(|options| options.enabled)
            .unwrap_or(false)
    }

    fn bridge(&self) -> Option<Arc<ExtensionHostBridge>> {
        self.bridge.get().cloned()
    }

    fn last_error(&self) -> Option<String> {
        lock_unpoisoned(&self.last_error).clone()
    }

    fn record_error(&self, error: &HostError) {
        // Defense in depth: errors are already sanitized where they are
        // created; sanitizing is idempotent.
        *lock_unpoisoned(&self.last_error) = Some(sanitize_error_text(&error.to_string()));
    }

    fn clear_error(&self) {
        *lock_unpoisoned(&self.last_error) = None;
    }

    fn cache_runtime_handle(&self, handle: tokio::runtime::Handle) {
        *lock_unpoisoned(&self.runtime_handle) = Some(handle);
    }

    fn current_or_cached_runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| lock_unpoisoned(&self.runtime_handle).clone())
    }

    /// Returns the already-stored bridge result, if any: live bridges are
    /// reused; disposed bridges/controllers cannot be restarted.
    fn existing_bridge(&self) -> Option<Result<Arc<ExtensionHostBridge>, HostError>> {
        self.bridge.get().map(|bridge| {
            if self.disposed.load(Ordering::SeqCst) || bridge.is_disposed() {
                Err(disposed_error())
            } else {
                Ok(Arc::clone(bridge))
            }
        })
    }

    async fn start(&self) -> Result<Arc<ExtensionHostBridge>, HostError> {
        if let Some(result) = self.existing_bridge() {
            return result;
        }
        if self.disposed.load(Ordering::SeqCst) {
            // Consistent priority across the live-bridge, failed-then-disposed
            // and never-started paths: a disposed controller fails fast with
            // the same error, without requiring a Tokio runtime and without
            // overwriting `last_error`.
            return Err(disposed_error());
        }
        let Some(options) = self.options.clone() else {
            return Err(HostError::Configuration(
                EXTENSION_HOST_DISABLED_ERROR.to_owned(),
            ));
        };
        if !options.enabled {
            return Err(HostError::Configuration(
                EXTENSION_HOST_DISABLED_ERROR.to_owned(),
            ));
        }
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle,
            Err(_) => {
                let error = HostError::Configuration(
                    "start_extension_host must be called from within a Tokio runtime".to_owned(),
                );
                self.record_error(&error);
                tracing::warn!("extension host start failed: {error}");
                return Err(error);
            }
        };
        self.cache_runtime_handle(handle);
        let _start_guard = self.start_lock.lock().await;
        if let Some(result) = self.existing_bridge() {
            return result;
        }
        if self.disposed.load(Ordering::SeqCst) {
            return Err(disposed_error());
        }
        // While starting, the fallback listener stays subscribed (so in-flight
        // reload requests are not failed by losing the last hub listener) and
        // answers requests itself: non-reload requests get an immediate
        // structured error and `extension.reload` requests are queued and
        // epoch-merged. The bridge's own listener answers
        // `host-unavailable: extension host is starting` once registered.
        self.starting.store(true, Ordering::SeqCst);
        let _starting = StartingFlag(&self.starting);
        match self.start_locked(&options).await {
            Ok(bridge) => {
                if self.disposed.load(Ordering::SeqCst) {
                    bridge.dispose().await;
                    let error = disposed_during_start_error();
                    self.record_error(&error);
                    tracing::warn!("extension host start failed: {error}");
                    return Err(error);
                }
                match self.bridge.set(Arc::clone(&bridge)) {
                    Ok(()) => {
                        if self.disposed.load(Ordering::SeqCst) {
                            // `dispose_extension_host` raced with startup on a
                            // thread without runtime context: never leave a
                            // running supervisor after disposal.
                            bridge.dispose().await;
                            drop(self.take_reload_fallback());
                            let error = disposed_during_start_error();
                            self.record_error(&error);
                            tracing::warn!("extension host start failed: {error}");
                            return Err(error);
                        }
                        self.clear_error();
                        // The bridge listener is registered and holds the hub
                        // connection; retire the fallback listener now.
                        drop(self.take_reload_fallback());
                        Ok(bridge)
                    }
                    Err(_) => {
                        // Unreachable while holding `start_lock`; dispose the
                        // duplicate rather than leaking a second supervisor.
                        bridge.dispose().await;
                        self.existing_bridge().unwrap_or_else(|| {
                            Err(HostError::Extension(
                                "extension host bridge was initialized concurrently".to_owned(),
                            ))
                        })
                    }
                }
            }
            Err(error) => {
                let disposed = self.disposed.load(Ordering::SeqCst);
                let error = if disposed {
                    disposed_during_start_error()
                } else {
                    error
                };
                self.record_error(&error);
                tracing::warn!("extension host start failed: {error}");
                if !disposed {
                    // Fail closed: a failed start never leaves the gateway attached.
                    self.gateway
                        .detach(format!("extension host start failed: {error}"));
                    // The existing fallback subscription (if any) is kept so a
                    // pending reload request is answered with the error below.
                    self.ensure_reload_fallback();
                }
                // When disposal won the race, `dispose()` publishes the final
                // `extension host disposed` status once it acquires the lock.
                Err(error)
            }
        }
    }

    async fn start_locked(
        &self,
        options: &ExtensionHostStartOptions,
    ) -> Result<Arc<ExtensionHostBridge>, HostError> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(disposed_during_start_error());
        }
        let cancel = self.cancel_tx.subscribe();
        let config = self.build_bridge_config(options).await?;
        if self.disposed.load(Ordering::SeqCst) || *cancel.borrow() {
            return Err(disposed_during_start_error());
        }
        ExtensionHostBridge::start_internal(
            config,
            Arc::clone(&self.runtime),
            Arc::clone(&self.gateway),
            Some(cancel),
        )
        .await
    }

    async fn build_bridge_config(
        &self,
        options: &ExtensionHostStartOptions,
    ) -> Result<ExtensionHostBridgeConfig, HostError> {
        let network = match &options.network {
            Some(network) => network.clone(),
            None => {
                let settings = self.setting_service.get().await.map_err(|error| {
                    HostError::Configuration(sanitize_error_text(&format!(
                        "failed to read extension host proxy settings: {error}"
                    )))
                })?;
                network_settings_from_app_settings(&settings)?
            }
        };
        let runtime_dir = options
            .runtime_dir
            .clone()
            .or_else(|| Some(self.paths.app_config_dir().join("extension-host")));
        Ok(ExtensionHostBridgeConfig {
            enabled: options.enabled,
            node_binary: options.node_binary.clone(),
            runtime_dir,
            network,
            request_timeout: options.request_timeout,
            init_timeout: options.init_timeout,
            dispose_timeout: options.dispose_timeout,
            probe_interval: options.probe_interval,
            probe_max_misses: options.probe_max_misses,
            crash_window: options.crash_window,
            restart_backoff: options.restart_backoff.clone(),
            session_workspace_resolver: None,
            preinstalled_environment: None,
        }
        .with_preinstalled_environment(
            options
                .preinstalled_environment
                .clone()
                .unwrap_or_else(|| Arc::new(PreinstalledEnvironment::default())),
        ))
    }

    async fn dispose(&self) {
        let fallback = {
            let mut guard = lock_unpoisoned(&self.fallback_subscription);
            self.disposed.store(true, Ordering::SeqCst);
            guard.take()
        };
        drop(fallback);
        // Cancel an in-flight start (bridge startup and the pre-start settings
        // read) so disposal never waits for the full Node init/attach timeout.
        self.cancel_tx.send_replace(true);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.cache_runtime_handle(handle);
            self.dispose_with_runtime().await;
            return;
        }
        if let Some(handle) = self.current_or_cached_runtime_handle() {
            handle.block_on(async move {
                self.dispose_with_runtime().await;
            });
            return;
        }
        // No runtime was ever observed: no start can be in flight (starting
        // requires a Tokio runtime), so publish the terminal state directly.
        self.finalize_dispose_state();
    }

    /// Serializes with an in-flight start, disposes any stored bridge and
    /// publishes the terminal `"extension host disposed"` status exactly once
    /// (the gateway deduplicates identical detached reasons).
    async fn dispose_with_runtime(&self) {
        let start_guard =
            tokio::time::timeout(DISPOSE_START_WAIT_TIMEOUT, self.start_lock.lock()).await;
        if start_guard.is_err() {
            tracing::error!(
                "timed out waiting for the in-flight extension host start to cancel during dispose"
            );
        }
        if let Some(bridge) = self.bridge.get().cloned() {
            bridge.dispose().await;
        } else {
            // No bridge was ever stored (never started, preflight failed, or
            // the in-flight start was cancelled): publish the disposed reason
            // so status subscribers/UI observe the terminal state.
            self.gateway.detach("extension host disposed");
        }
        drop(start_guard);
    }

    /// Dispose path when no Tokio runtime handle is available. A stored bridge
    /// implies a cached runtime handle, so this only publishes the terminal
    /// state for a never-started/failed controller.
    fn finalize_dispose_state(&self) {
        if self.bridge.get().is_some() {
            tracing::error!(
                "extension host dispose without a runtime handle with a stored bridge; relying on bridge drop cleanup"
            );
            return;
        }
        self.gateway.detach("extension host disposed");
    }

    fn take_reload_fallback(&self) -> Option<HostSubscription> {
        lock_unpoisoned(&self.fallback_subscription).take()
    }

    fn ensure_reload_fallback(&self) {
        if !self.is_enabled() || self.disposed.load(Ordering::SeqCst) {
            return;
        }
        if lock_unpoisoned(&self.fallback_subscription).is_some() {
            return;
        }
        let Some(weak_controller) = self.self_weak.get().cloned() else {
            return;
        };
        let weak_hub = Arc::downgrade(&self.hub);
        let subscription = self
            .hub
            .subscribe(Arc::new(move |message: HostChannelMessage| {
                let HostChannelMessage::Request {
                    request_id,
                    method,
                    params,
                } = message
                else {
                    return;
                };
                let Some(controller) = weak_controller.upgrade() else {
                    if let Some(hub) = weak_hub.upgrade() {
                        hub.respond_err(
                            request_id,
                            "unavailable",
                            "extension host controller is no longer available",
                        );
                    }
                    return;
                };
                if controller.disposed.load(Ordering::SeqCst) {
                    if let Some(hub) = weak_hub.upgrade() {
                        hub.respond_err(
                            request_id,
                            "unavailable",
                            "extension host has been disposed",
                        );
                    }
                    return;
                }
                // A stored bridge's own hub listener is the single responder;
                // the fallback stays subscribed only until the bridge is stored
                // and never competes with it.
                if controller.bridge.get().is_some() {
                    return;
                }
                let starting = controller.starting.load(Ordering::SeqCst);
                if method != "extension.reload" {
                    if let Some(hub) = weak_hub.upgrade() {
                        // Never drop a request silently: while a start is in
                        // flight it is answered immediately with a structured
                        // error instead of hanging until the hub timeout.
                        let message = if starting {
                            format!("extension host is starting: cannot deliver `{method}`")
                        } else {
                            format!("extension host is not running: cannot deliver `{method}`")
                        };
                        hub.respond_err(request_id, "unavailable", message);
                    }
                    return;
                }
                let Some(handle) = controller.current_or_cached_runtime_handle() else {
                    if let Some(hub) = weak_hub.upgrade() {
                        hub.respond_err(
                            request_id,
                            "unavailable",
                            "no Tokio runtime is available to start the extension host",
                        );
                    }
                    return;
                };
                controller.cache_runtime_handle(handle.clone());
                let weak_hub_for_task = weak_hub.clone();
                let epoch_at_spawn = controller.fallback_reload_epoch.load(Ordering::SeqCst);
                handle.spawn(async move {
                    let _reload_guard = controller.reload_lock.lock().await;
                    // Requests answered elsewhere (the bridge listener answers
                    // `host-unavailable` while starting) or that timed out while
                    // queued must not trigger reload side effects.
                    if !request_is_pending(&weak_hub_for_task, request_id) {
                        return;
                    }
                    // A concurrent fallback reload already started and reloaded the
                    // host while this request was queued: answer success instead of
                    // restarting the supervisor a second time.
                    if controller.fallback_reload_epoch.load(Ordering::SeqCst) != epoch_at_spawn {
                        if let Some(hub) = weak_hub_for_task.upgrade() {
                            hub.respond_ok(request_id, Json::Null);
                        }
                        return;
                    }
                    match controller.start().await {
                        Ok(bridge) => {
                            // An explicit `start_extension_host` may have been
                            // running when this reload arrived (or the bridge
                            // listener answered meanwhile): re-check before
                            // reloading.
                            if !request_is_pending(&weak_hub_for_task, request_id) {
                                return;
                            }
                            match bridge.handle_hub_request("extension.reload", params).await {
                                Ok(value) => {
                                    controller
                                        .fallback_reload_epoch
                                        .fetch_add(1, Ordering::SeqCst);
                                    if let Some(hub) = weak_hub_for_task.upgrade() {
                                        hub.respond_ok(request_id, value);
                                    }
                                }
                                Err(error) => {
                                    if let Some(hub) = weak_hub_for_task.upgrade() {
                                        hub.respond_err(
                                            request_id,
                                            error.code(),
                                            supervisor_error_message(&error),
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            if let Some(hub) = weak_hub_for_task.upgrade() {
                                hub.respond_err(
                                    request_id,
                                    "host-unavailable",
                                    sanitize_error_text(&format!(
                                        "failed to start extension host: {error}"
                                    )),
                                );
                            }
                        }
                    }
                });
            }));
        let mut guard = lock_unpoisoned(&self.fallback_subscription);
        if self.disposed.load(Ordering::SeqCst) || guard.is_some() {
            // Dropping `subscription` unregisters this listener.
            return;
        }
        *guard = Some(subscription);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_options_default_main_max_steps_is_100() {
        let paths = WitcodePaths::with_base_dir(std::env::temp_dir().join("witcode-max-steps"));
        let options = HostOptions::new(paths);
        assert_eq!(DEFAULT_MAIN_MAX_STEPS, 100);
        assert_eq!(options.max_steps, DEFAULT_MAIN_MAX_STEPS);
    }

    #[test]
    fn network_settings_mapping_reads_proxy_settings() {
        let settings = json!({
            "httpProxy": "  127.0.0.1:7890  ",
            "httpProxyNoProxy": " localhost,127.0.0.1 ",
            "httpProxyCaCertPath": " C:/certs/ca.pem ",
            "timeout": 10
        })
        .as_object()
        .unwrap()
        .clone();
        let network = network_settings_from_app_settings(&settings).expect("mapped settings");
        assert_eq!(
            network,
            NetworkSettings {
                http_proxy: Some("127.0.0.1:7890".to_owned()),
                https_proxy: Some("127.0.0.1:7890".to_owned()),
                no_proxy: Some("localhost,127.0.0.1".to_owned()),
                node_extra_ca_certs: Some(PathBuf::from("C:/certs/ca.pem")),
            }
        );

        for settings in [
            Map::new(),
            json!({ "httpProxy": "   ", "httpProxyNoProxy": null })
                .as_object()
                .unwrap()
                .clone(),
        ] {
            assert_eq!(
                network_settings_from_app_settings(&settings).expect("empty settings"),
                NetworkSettings::default()
            );
        }
    }

    #[test]
    fn network_settings_mapping_rejects_invalid_setting_types() {
        let settings = json!({ "httpProxy": 7890 }).as_object().unwrap().clone();
        let error = network_settings_from_app_settings(&settings).expect_err("invalid proxy type");
        assert!(matches!(error, HostError::Configuration(_)));
        assert!(error.to_string().contains("httpProxy"));
    }

    #[test]
    fn extension_host_start_options_default_is_disabled() {
        let options = ExtensionHostStartOptions::default();
        assert!(!options.enabled);
        assert!(options.node_binary.is_none());
        assert!(options.runtime_dir.is_none());
        assert!(options.network.is_none());
        assert!(options.request_timeout.is_none());
        assert!(options.init_timeout.is_none());
        assert!(options.restart_backoff.is_none());
    }

    #[test]
    fn extension_host_and_node_repl_options_debug_redact_proxy_credentials() {
        let network = NetworkSettings {
            http_proxy: Some("http://user:supersecret@proxy.local:8080".to_owned()),
            https_proxy: Some("http://other:topsecret@proxy.local:8443".to_owned()),
            no_proxy: Some("localhost".to_owned()),
            node_extra_ca_certs: None,
        };
        let options = ExtensionHostStartOptions {
            enabled: true,
            network: Some(network.clone()),
            ..ExtensionHostStartOptions::default()
        };
        let debug = format!("{options:?}");
        assert!(!debug.contains("supersecret"), "{debug}");
        assert!(!debug.contains("topsecret"), "{debug}");
        assert!(debug.contains("http://***@proxy.local:8080"), "{debug}");
        assert!(debug.contains("enabled: true"), "{debug}");

        let node_options = NodeReplOptions {
            network,
            ..NodeReplOptions::default()
        };
        let debug = format!("{node_options:?}");
        assert!(!debug.contains("supersecret"), "{debug}");
        assert!(!debug.contains("topsecret"), "{debug}");
        assert!(debug.contains("http://***@proxy.local:8080"), "{debug}");
    }

    #[test]
    fn sanitize_error_text_redacts_credentials_and_truncates() {
        let input = format!(
            "http://user:secret@proxy.local:8080 failed: {}",
            "x".repeat(3000)
        );
        let sanitized = sanitize_error_text(&input);
        assert!(
            sanitized.contains("http://***@proxy.local:8080"),
            "{sanitized}"
        );
        assert!(!sanitized.contains("secret@"), "{sanitized}");
        assert_eq!(sanitized.chars().count(), 1024);
        assert!(sanitized.ends_with('\u{2026}'), "{sanitized}");
        // Idempotent.
        assert_eq!(sanitize_error_text(&sanitized), sanitized);
    }

    #[test]
    fn network_settings_from_paths_validates_and_maps_proxy_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = WitcodePaths::with_base_dir(dir.path());
        assert_eq!(
            network_settings_from_paths(&paths).expect("missing settings file means no proxy"),
            NetworkSettings::default()
        );
        let settings_path = paths.setting_file();
        std::fs::create_dir_all(settings_path.parent().expect("parent")).expect("settings dir");
        std::fs::write(
            &settings_path,
            json!({
                "httpProxy": "http://user:pass@127.0.0.1:7890",
                "httpProxyNoProxy": "localhost, 127.0.0.1",
                "httpProxyCaCertPath": "~/certs/ca.pem"
            })
            .to_string(),
        )
        .expect("write settings");
        let network = network_settings_from_paths(&paths).expect("valid proxy settings");
        assert_eq!(
            network.http_proxy.as_deref(),
            Some("http://user:pass@127.0.0.1:7890/")
        );
        assert_eq!(network.https_proxy, network.http_proxy);
        assert_eq!(network.no_proxy.as_deref(), Some("localhost,127.0.0.1"));
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .expect("home directory");
        assert_eq!(
            network.node_extra_ca_certs.as_deref(),
            Some(PathBuf::from(home).join("certs/ca.pem").as_path())
        );

        std::fs::write(
            &settings_path,
            json!({ "httpProxy": "ftp://user:supersecret@127.0.0.1:21" }).to_string(),
        )
        .expect("write invalid proxy");
        let error = network_settings_from_paths(&paths).expect_err("invalid proxy must fail");
        let message = error.to_string();
        assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
        assert!(message.contains("invalid proxy settings"), "{message}");
        assert!(!message.contains("supersecret"), "{message}");

        std::fs::write(&settings_path, "{ not json").expect("write corrupt settings");
        let error = network_settings_from_paths(&paths).expect_err("corrupt settings must fail");
        assert!(
            error.to_string().contains("invalid proxy settings"),
            "{error}"
        );
    }

    #[test]
    fn web_search_endpoint_from_paths_validates_trims_and_follows_relocation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = WitcodePaths::with_base_dir(dir.path());
        assert_eq!(
            web_search_endpoint_from_paths(&paths).expect("missing file"),
            None
        );
        let settings_path = paths.setting_file();
        std::fs::create_dir_all(settings_path.parent().expect("parent")).expect("settings dir");
        std::fs::write(&settings_path, "{}").expect("write settings");
        assert_eq!(web_search_endpoint_from_paths(&paths).expect("empty"), None);
        std::fs::write(
            &settings_path,
            json!({ "webSearchEndpoint": "  https://search.example.com/v1/search?engine=witcode  " })
                .to_string(),
        )
        .expect("write endpoint");
        assert_eq!(
            web_search_endpoint_from_paths(&paths)
                .expect("valid endpoint")
                .as_deref(),
            Some("https://search.example.com/v1/search?engine=witcode")
        );
        for blank in [json!(""), json!("   "), json!(null)] {
            std::fs::write(
                &settings_path,
                json!({ "webSearchEndpoint": blank }).to_string(),
            )
            .expect("write blank");
            assert_eq!(web_search_endpoint_from_paths(&paths).expect("blank"), None);
        }
        for invalid in [
            json!("ftp://search.example.com/search"),
            json!("not a url"),
            json!("https://user:pass@search.example.com/search"),
            json!(42),
        ] {
            std::fs::write(
                &settings_path,
                json!({ "webSearchEndpoint": invalid }).to_string(),
            )
            .expect("write invalid endpoint");
            let error =
                web_search_endpoint_from_paths(&paths).expect_err("invalid endpoint must fail");
            assert!(matches!(error, HostError::Configuration(_)), "{error:?}");
            assert!(error.to_string().contains("webSearchEndpoint"), "{error}");
        }

        // dataBaseDir relocation pointer (bootstrap-style settings file).
        let relocated_base = dir.path().join("relocated");
        let relocated_settings = relocated_base
            .join(".witcode")
            .join("v2")
            .join("setting.json");
        std::fs::create_dir_all(relocated_settings.parent().expect("parent"))
            .expect("relocated dir");
        std::fs::write(
            &relocated_settings,
            json!({ "webSearchEndpoint": "http://127.0.0.1:8080/search" }).to_string(),
        )
        .expect("write relocated settings");
        std::fs::write(
            &settings_path,
            json!({ "dataBaseDir": relocated_base.to_string_lossy() }).to_string(),
        )
        .expect("write relocation pointer");
        assert_eq!(
            web_search_endpoint_from_paths(&paths)
                .expect("relocated endpoint")
                .as_deref(),
            Some("http://127.0.0.1:8080/search")
        );
    }
}
