//! Public supervisor handle, configuration and hub adapter.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value as Json;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::actor::SupervisorActor;
use crate::capability::CapabilityHost;
use crate::env::NetworkSettings;
use crate::errors::SupervisorError;
use crate::logs::{ExtensionLogEntry, ExtensionLogsSnapshot};
use crate::manifest::Declarations;
use crate::protocol::CapabilitySubscriptionMessage;
use crate::state::{ExtensionHostState, ExtensionHostStatus, Shared};
use witcode_shared::PreinstalledEnvironment;

/// Supervisor configuration. Defaults mirror the vendor supervisor:
/// 30s request timeout, 10s initialization timeout, 1.5s dispose grace period,
/// 5s liveness probe with 3 misses, 5 minute crash window and 1s/2s/4s backoff
/// budget (3 automatic restarts; the 4th crash stops).
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Explicit Node executable path. When `None`, `WITCODE_NODE_BINARY` and then
    /// `PATH` are consulted.
    pub node_binary: Option<PathBuf>,
    /// Directory where the embedded bootstrap script is materialized. Defaults
    /// to the system temporary directory.
    pub runtime_dir: Option<PathBuf>,
    /// Timeout for host -> extension requests (commands, views, declarations)
    /// and capability bridge calls.
    pub request_timeout: Duration,
    /// Timeout for the `extension-host/init` readiness handshake.
    pub init_timeout: Duration,
    /// Grace period between sending `extension-host/dispose` and force killing
    /// the child process.
    pub dispose_timeout: Duration,
    /// Interval between liveness probes.
    pub probe_interval: Duration,
    /// Consecutive missed probes that mark the child unresponsive.
    pub probe_max_misses: u32,
    /// Sliding window for counting crashes.
    pub crash_window: Duration,
    /// Backoff per automatic restart; its length is the maximum number of
    /// automatic restarts within `crash_window`.
    pub restart_backoff: Vec<Duration>,
    /// Proxy / custom CA settings from the host's settings page.
    pub network: NetworkSettings,
    /// Explicit preinstalled-tools environment snapshot injected into the child.
    pub preinstalled_environment: Arc<PreinstalledEnvironment>,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            node_binary: None,
            runtime_dir: None,
            request_timeout: Duration::from_secs(30),
            init_timeout: Duration::from_secs(10),
            dispose_timeout: Duration::from_millis(1_500),
            probe_interval: Duration::from_secs(5),
            probe_max_misses: 3,
            crash_window: Duration::from_secs(5 * 60),
            restart_backoff: vec![
                Duration::from_millis(1_000),
                Duration::from_millis(2_000),
                Duration::from_millis(4_000),
            ],
            network: NetworkSettings::default(),
            preinstalled_environment: Arc::new(PreinstalledEnvironment::default()),
        }
    }
}

impl SupervisorConfig {
    pub fn validate(&self) -> Result<(), SupervisorError> {
        if self.request_timeout.is_zero() {
            return Err(SupervisorError::Config(
                "request_timeout must be greater than zero".into(),
            ));
        }
        if self.init_timeout.is_zero() {
            return Err(SupervisorError::Config(
                "init_timeout must be greater than zero".into(),
            ));
        }
        if self.dispose_timeout.is_zero() {
            return Err(SupervisorError::Config(
                "dispose_timeout must be greater than zero".into(),
            ));
        }
        if self.probe_interval.is_zero() {
            return Err(SupervisorError::Config(
                "probe_interval must be greater than zero".into(),
            ));
        }
        if self.probe_max_misses == 0 {
            return Err(SupervisorError::Config(
                "probe_max_misses must be at least 1".into(),
            ));
        }
        if self.crash_window.is_zero() {
            return Err(SupervisorError::Config(
                "crash_window must be greater than zero".into(),
            ));
        }
        if self.restart_backoff.is_empty() {
            return Err(SupervisorError::Config(
                "restart_backoff must contain at least one delay".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) enum Command {
    Start {
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    },
    SetDeclarations {
        declarations: Declarations,
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    },
    Execute {
        input: Json,
        reply: oneshot::Sender<Result<Json, SupervisorError>>,
    },
    OpenView {
        input: Json,
        reply: oneshot::Sender<Result<Json, SupervisorError>>,
    },
    ViewRequest {
        input: Json,
        reply: oneshot::Sender<Result<Json, SupervisorError>>,
    },
    CloseView {
        input: Json,
        reply: oneshot::Sender<Result<Json, SupervisorError>>,
    },
    Reload {
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    },
    Dispose {
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    },
    PushSubscriptionMessage {
        subscription_id: String,
        message: CapabilitySubscriptionMessage,
        reply: oneshot::Sender<Result<(), SupervisorError>>,
    },
    Shutdown,
}

struct SupervisorHandleInner {
    command_tx: mpsc::UnboundedSender<Command>,
    shared: Arc<Shared>,
}

impl Drop for SupervisorHandleInner {
    fn drop(&mut self) {
        // Best-effort cleanup when the last handle is dropped: the actor kills
        // the child process and shuts down.
        let _ = self.command_tx.send(Command::Shutdown);
    }
}

/// Cloneable handle to the extension host supervisor.
#[derive(Clone)]
pub struct ExtensionSupervisor {
    inner: Arc<SupervisorHandleInner>,
}

impl ExtensionSupervisor {
    /// Creates the supervisor and its background actor task. The Node child is
    /// not spawned until [`Self::start`] is called. Must be called within a
    /// Tokio runtime context.
    pub fn new(
        config: SupervisorConfig,
        capability_host: Arc<dyn CapabilityHost>,
    ) -> Result<Self, SupervisorError> {
        config.validate()?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
            SupervisorError::Config(
                "ExtensionSupervisor::new must be called from within a Tokio runtime".into(),
            )
        })?;
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::new());
        let actor = SupervisorActor::new(config, capability_host, Arc::clone(&shared), event_tx);
        runtime.spawn(actor.run(command_rx, event_rx));
        Ok(Self {
            inner: Arc::new(SupervisorHandleInner { command_tx, shared }),
        })
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, SupervisorError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner
            .command_tx
            .send(build(reply_tx))
            .map_err(|_| SupervisorError::Unavailable("supervisor actor is not running".into()))?;
        reply_rx.await.map_err(|_| {
            SupervisorError::Unavailable("supervisor actor stopped before replying".into())
        })
    }

    /// Starts the Node child and waits for the `init`/ready handshake.
    pub async fn start(&self) -> Result<(), SupervisorError> {
        self.request(|reply| Command::Start { reply }).await?
    }

    /// Replaces the declaration set and pushes it to the extension host. When
    /// the child is not yet ready the declarations are cached and pushed after
    /// the next successful initialization.
    pub async fn set_declarations(
        &self,
        declarations: &Declarations,
    ) -> Result<(), SupervisorError> {
        let declarations = declarations.clone();
        self.request(|reply| Command::SetDeclarations {
            declarations,
            reply,
        })
        .await?
    }

    /// Sends the vendor `executeCommand` invocation
    /// (`{commandId, scope, args?}`) to the extension host.
    pub async fn execute_command(&self, input: Json) -> Result<Json, SupervisorError> {
        self.request(|reply| Command::Execute { input, reply })
            .await?
    }

    /// Sends the vendor `openView` request (`{instanceId, viewId, scope, input?}`).
    pub async fn open_view(&self, input: Json) -> Result<Json, SupervisorError> {
        self.request(|reply| Command::OpenView { input, reply })
            .await?
    }

    /// Sends the vendor `viewRequest` request (`{instanceId, method, params?}`).
    pub async fn view_request(&self, input: Json) -> Result<Json, SupervisorError> {
        self.request(|reply| Command::ViewRequest { input, reply })
            .await?
    }

    /// Sends the vendor `closeView` request (`{instanceId}`).
    pub async fn close_view(&self, input: Json) -> Result<Json, SupervisorError> {
        self.request(|reply| Command::CloseView { input, reply })
            .await?
    }

    /// Resets the crash budget and restarts the extension host; resolves once
    /// the new generation is ready. Also works while the host is stopped or
    /// unresponsive.
    pub async fn reload(&self) -> Result<(), SupervisorError> {
        self.request(|reply| Command::Reload { reply }).await?
    }

    /// Gracefully disposes the extension host (`deactivate` within 1s, force
    /// kill after the dispose timeout). The supervisor cannot be restarted
    /// afterwards.
    pub async fn dispose(&self) -> Result<(), SupervisorError> {
        self.request(|reply| Command::Dispose { reply }).await?
    }

    /// Delivers a subscription envelope to the extension host for an active
    /// `extension-window/onDynamicSubscribe` subscription.
    pub async fn push_subscription_message(
        &self,
        subscription_id: impl Into<String>,
        message: CapabilitySubscriptionMessage,
    ) -> Result<(), SupervisorError> {
        let subscription_id = subscription_id.into();
        self.request(|reply| Command::PushSubscriptionMessage {
            subscription_id,
            message,
            reply,
        })
        .await?
    }

    pub fn status(&self) -> ExtensionHostStatus {
        self.inner.shared.current_status()
    }

    pub fn generation(&self) -> u64 {
        self.inner.shared.current_status().gen
    }

    pub fn get_logs(&self, since_seq: Option<u64>) -> ExtensionLogsSnapshot {
        self.inner.shared.logs_snapshot(since_seq)
    }

    pub fn contribution_snapshot(&self) -> Option<Json> {
        self.inner.shared.contribution_snapshot()
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<ExtensionHostStatus> {
        self.inner.shared.subscribe_status()
    }

    pub fn subscribe_logs(&self) -> broadcast::Receiver<ExtensionLogEntry> {
        self.inner.shared.subscribe_logs()
    }

    pub fn subscribe_contributions(&self) -> broadcast::Receiver<Json> {
        self.inner.shared.subscribe_contributions()
    }

    pub fn subscribe_view_notifications(&self) -> broadcast::Receiver<Json> {
        self.inner.shared.subscribe_view_notifications()
    }

    /// Adapter for the host `extension-host` hub request methods emitted by
    /// `HostExtensionHostGateway` (`extension.executeCommand`,
    /// `extension.openView`, `extension.viewRequest`, `extension.closeView`,
    /// `extension.reload`). Other methods fail explicitly.
    pub async fn handle_hub_request(
        &self,
        method: &str,
        params: Json,
    ) -> Result<Json, SupervisorError> {
        match method {
            "extension.executeCommand" => self.execute_command(params).await,
            "extension.openView" => self.open_view(params).await,
            "extension.viewRequest" => self.view_request(params).await,
            "extension.closeView" => {
                self.close_view(params).await?;
                Ok(Json::Null)
            }
            "extension.reload" => {
                self.reload().await?;
                Ok(Json::Null)
            }
            other => Err(SupervisorError::rpc(
                "unavailable",
                format!("unsupported extension hub request: {other}"),
            )),
        }
    }

    /// Adapter for hub notifications. Currently `extension.setDeclarations`
    /// with params `{"declarations": {"plugins": [...]}}`.
    pub async fn handle_hub_notification(
        &self,
        method: &str,
        params: Json,
    ) -> Result<(), SupervisorError> {
        match method {
            "extension.setDeclarations" => {
                let declarations = params.get("declarations").ok_or_else(|| {
                    SupervisorError::invalid_input(
                        "extension.setDeclarations requires a declarations field",
                    )
                })?;
                let declarations = Declarations::decode(declarations)?;
                self.set_declarations(&declarations).await
            }
            other => Err(SupervisorError::rpc(
                "not-declared",
                format!("unsupported extension hub notification: {other}"),
            )),
        }
    }
}

/// Convenience: status state helper for host adapters.
pub fn is_running(status: &ExtensionHostStatus) -> bool {
    status.state == ExtensionHostState::Running
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let config = SupervisorConfig::default();
        config.validate().expect("default config");
        assert_eq!(config.restart_backoff.len(), 3);
        assert_eq!(config.probe_max_misses, 3);
        assert_eq!(config.dispose_timeout, Duration::from_millis(1500));
    }

    #[test]
    fn invalid_config_is_rejected() {
        let config = SupervisorConfig {
            request_timeout: Duration::ZERO,
            ..SupervisorConfig::default()
        };
        assert!(matches!(config.validate(), Err(SupervisorError::Config(_))));
        let config = SupervisorConfig {
            restart_backoff: Vec::new(),
            ..SupervisorConfig::default()
        };
        assert!(matches!(config.validate(), Err(SupervisorError::Config(_))));
        let config = SupervisorConfig {
            probe_max_misses: 0,
            ..SupervisorConfig::default()
        };
        assert!(matches!(config.validate(), Err(SupervisorError::Config(_))));
    }
}
