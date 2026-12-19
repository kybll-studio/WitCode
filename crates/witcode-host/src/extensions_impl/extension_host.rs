//! Real [`ExtensionHostBackend`] for the native host.
//!
//! The Rust host never runs extension JavaScript in-process (`extension.main`
//! is a JS entry point that only a Node-compatible extension host can execute).
//! This gateway is therefore a strict connection facade: it reports `running`
//! only after an extension host supervisor explicitly attaches, forwards every
//! operation through a [`HostChannelHub`] and fails with `host-unavailable`
//! when no supervisor is attached or reachable. It never fabricates execution
//! results.
//!
//! Supervisors (or tests) drive the gateway:
//!
//! - [`HostExtensionHostGateway::attach`] / [`HostExtensionHostGateway::detach`]
//!   flip the running generation and emit status events,
//! - [`HostExtensionHostGateway::push_contributions`] /
//!   [`HostExtensionHostGateway::push_logs`] /
//!   [`HostExtensionHostGateway::push_view_notification`] feed host events,
//! - a hub listener receives `extension.*` requests and answers with
//!   [`HostChannelHub::respond_ok`] / [`HostChannelHub::respond_err`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value as Json};
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionHostStatus,
    HostSubscription,
};

use super::channel::{HostChannelError, HostChannelHub};
use crate::error::HostError;

/// Maximum number of buffered log entries kept for `getLogs`.
pub const MAX_LOG_ENTRIES: usize = 2000;

struct GatewayState {
    attached: bool,
    generation: u32,
    /// Last status reported while detached. [`HostExtensionHostGateway::status`] returns
    /// `running(generation)` while attached and this value otherwise, so bridge-forwarded
    /// `starting` / `restarting` / `stopped` states are observable by UI listeners (D2-1).
    last_status: ExtensionHostStatus,
    declarations: Option<Json>,
    /// Revision of `declarations`, bumped on every write. Senders re-check it after a
    /// notification so a concurrent attach replay / `set_declarations` push can never leave the
    /// supervisor with stale declarations applied last.
    declarations_revision: u64,
    contribution_snapshot: Option<Json>,
    logs: VecDeque<Json>,
    last_log_seq: u64,
}

type BusListener<T> = Arc<dyn Fn(T) + Send + Sync>;
type ListenerTable<T> = Arc<Mutex<Vec<(u64, BusListener<T>)>>>;

struct ListenerBus<T> {
    listeners: ListenerTable<T>,
    next_id: AtomicU64,
}

impl<T> ListenerBus<T> {
    fn new() -> Self {
        Self {
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_id: AtomicU64::new(0),
        }
    }
}

impl<T: Clone + Send + 'static> ListenerBus<T> {
    fn subscribe(&self, listener: Arc<dyn Fn(T) + Send + Sync>) -> HostSubscription {
        let listeners = Arc::clone(&self.listeners);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        listeners.lock().unwrap().push((id, listener));
        HostSubscription::new(move || {
            listeners
                .lock()
                .unwrap()
                .retain(|(existing, _)| *existing != id);
        })
    }

    fn emit(&self, value: T) {
        let listeners: Vec<Arc<dyn Fn(T) + Send + Sync>> = self
            .listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(value.clone());
        }
    }
}

#[derive(Default)]
struct BridgeSlotState {
    next_token: u64,
    starting: Option<u64>,
    active: Option<u64>,
}

/// Exclusive claim held by one in-flight or running [`super::ExtensionHostBridge`].
///
/// The gateway accepts only one bridge at a time: a failed or running duplicate
/// start is rejected with a structured error before it can attach, subscribe or
/// detach the active bridge's gateway state.
pub(crate) struct BridgeSlotClaim {
    gateway: Arc<HostExtensionHostGateway>,
    token: u64,
    active: bool,
}

impl BridgeSlotClaim {
    /// Promotes this claim from `starting` to `active` after startup succeeded.
    /// Dropping the claim releases the slot.
    pub(crate) fn activate(&mut self) {
        let mut slot = self.gateway.bridge_slot.lock().unwrap();
        if slot.starting == Some(self.token) {
            slot.starting = None;
            slot.active = Some(self.token);
            self.active = true;
        }
    }
}

impl Drop for BridgeSlotClaim {
    fn drop(&mut self) {
        let mut slot = self
            .gateway
            .bridge_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.active {
            if slot.active == Some(self.token) {
                slot.active = None;
            }
        } else if slot.starting == Some(self.token) {
            slot.starting = None;
        }
    }
}

/// Extension host backend backed by an attachable supervisor connection.
pub struct HostExtensionHostGateway {
    hub: Arc<HostChannelHub>,
    state: Mutex<GatewayState>,
    bridge_slot: Mutex<BridgeSlotState>,
    status_bus: ListenerBus<ExtensionHostStatus>,
    contributions_bus: ListenerBus<Json>,
    logs_bus: ListenerBus<Vec<Json>>,
    view_bus: ListenerBus<Json>,
}

impl std::fmt::Debug for HostExtensionHostGateway {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap();
        formatter
            .debug_struct("HostExtensionHostGateway")
            .field("attached", &state.attached)
            .field("generation", &state.generation)
            .field("buffered_logs", &state.logs.len())
            .field("hub", &self.hub)
            .finish()
    }
}

impl HostExtensionHostGateway {
    pub fn new(hub: Arc<HostChannelHub>) -> Self {
        Self {
            hub,
            state: Mutex::new(GatewayState {
                attached: false,
                generation: 0,
                last_status: ExtensionHostStatus {
                    state: ExtensionHostState::Stopped,
                    gen: 0,
                    reason: None,
                },
                declarations: None,
                declarations_revision: 0,
                contribution_snapshot: None,
                logs: VecDeque::new(),
                last_log_seq: 0,
            }),
            bridge_slot: Mutex::new(BridgeSlotState::default()),
            status_bus: ListenerBus::new(),
            contributions_bus: ListenerBus::new(),
            logs_bus: ListenerBus::new(),
            view_bus: ListenerBus::new(),
        }
    }

    pub fn hub(&self) -> &Arc<HostChannelHub> {
        &self.hub
    }

    /// Reserves the gateway's single bridge slot for one bridge start attempt.
    /// Fails closed when another bridge is already starting/running or the
    /// gateway is attached.
    pub(crate) fn begin_bridge_start(self: &Arc<Self>) -> Result<BridgeSlotClaim, HostError> {
        let mut slot = self
            .bridge_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.starting.is_some() || slot.active.is_some() || self.is_attached() {
            return Err(HostError::Configuration(
                "an extension host bridge is already starting or running".to_owned(),
            ));
        }
        slot.next_token = slot.next_token.wrapping_add(1);
        if slot.next_token == 0 {
            slot.next_token = 1;
        }
        let token = slot.next_token;
        slot.starting = Some(token);
        drop(slot);
        Ok(BridgeSlotClaim {
            gateway: Arc::clone(self),
            token,
            active: false,
        })
    }

    pub fn is_attached(&self) -> bool {
        self.state.lock().unwrap().attached
    }

    /// Most recently attached generation (0 before the first attach; retained
    /// while detached so stopped statuses keep the generation they refer to).
    pub fn generation(&self) -> u32 {
        self.state.lock().unwrap().generation
    }

    /// Pushes the cached declarations to the attached supervisor.
    ///
    /// The notification carries the current snapshot; the revision is re-checked after sending
    /// so that a concurrent [`Self::attach`] replay or [`Self::set_declarations`] write landing
    /// while the message is in flight causes the newer snapshot to be re-sent. The supervisor
    /// therefore never applies stale declarations last.
    fn push_declarations(&self) -> Result<(), HostChannelError> {
        loop {
            let (attached, revision, declarations) = {
                let state = self.state.lock().unwrap();
                (
                    state.attached,
                    state.declarations_revision,
                    state.declarations.clone(),
                )
            };
            let Some(declarations) = declarations else {
                return Ok(());
            };
            if !attached {
                return Ok(());
            }
            self.hub.notify(
                "extension.setDeclarations",
                json!({ "declarations": declarations }),
            )?;
            let current = {
                let state = self.state.lock().unwrap();
                (state.attached, state.declarations_revision)
            };
            // 发送期间没有新声明（或已断开）：本次投递即为最新快照。
            if !current.0 || current.1 == revision {
                return Ok(());
            }
        }
    }

    /// Marks an extension host supervisor as connected and emits `running`.
    ///
    /// Cached declarations are replayed best-effort; a failed replay is not
    /// fatal because the next static-table rebuild pushes them again.
    pub fn attach(&self, generation: u32) -> Result<(), ExtensionHostError> {
        if generation == 0 {
            return Err(ExtensionHostError::with_code(
                "invalid-generation",
                "extension host generation must be a positive integer",
            ));
        }
        {
            let mut state = self.state.lock().unwrap();
            state.attached = true;
            state.generation = generation;
        }
        let _ = self.push_declarations();
        self.status_bus
            .emit(ExtensionHostStatus::running(generation));
        Ok(())
    }

    /// Records a forwarded supervisor status (`starting` / `restarting` / `stopped`) and
    /// emits it on the status bus without changing the attached generation.
    ///
    /// While attached, [`Self::status`] keeps reporting `running(generation)`; detached
    /// callers observe the most recently reported status. [`Self::attach`] /
    /// [`Self::detach`] remain the only transitions that change the attachment state.
    pub fn report_status(&self, mut status: ExtensionHostStatus) {
        status.reason = status
            .reason
            .map(|reason| super::extension_host_bridge::sanitize_error_text(&reason));
        {
            let mut state = self.state.lock().unwrap();
            state.last_status = status.clone();
        }
        self.status_bus.emit(status);
    }

    /// Marks the supervisor as disconnected and emits `stopped`.
    ///
    /// Repeated detaches that would not change any observable state (already
    /// detached, no contribution snapshot, identical generation and reason) are
    /// idempotent and do not emit a duplicate `stopped` event.
    pub fn detach(&self, reason: impl Into<String>) {
        let reason = super::extension_host_bridge::sanitize_error_text(&reason.into());
        let (status, changed) = {
            let mut state = self.state.lock().unwrap();
            let status = ExtensionHostStatus::stopped(state.generation, reason);
            if !state.attached
                && state.contribution_snapshot.is_none()
                && state.last_status == status
            {
                (status, false)
            } else {
                state.attached = false;
                state.contribution_snapshot = None;
                state.last_status = status.clone();
                (status, true)
            }
        };
        if changed {
            self.status_bus.emit(status);
        }
    }

    /// Feeds a contribution message (`snapshot` / `delta`) from the supervisor.
    pub fn push_contributions(&self, message: Json) -> Result<(), ExtensionHostError> {
        if !message.is_object() {
            return Err(ExtensionHostError::with_code(
                "protocol",
                "extension contribution message must be an object",
            ));
        }
        if message.get("kind").and_then(Json::as_str) == Some("snapshot") {
            self.state.lock().unwrap().contribution_snapshot = Some(message.clone());
        }
        self.contributions_bus.emit(message);
        Ok(())
    }

    /// Feeds a batch of log entries (`[{seq, ts, level, gen, pluginId?, message}]`).
    pub fn push_logs(&self, entries: Vec<Json>) {
        let entries: Vec<Json> = entries
            .into_iter()
            .filter(|entry| entry.is_object())
            .collect();
        if entries.is_empty() {
            return;
        }
        {
            let mut state = self.state.lock().unwrap();
            for entry in &entries {
                if let Some(seq) = entry.get("seq").and_then(Json::as_u64) {
                    if seq > state.last_log_seq {
                        state.last_log_seq = seq;
                    }
                }
                state.logs.push_back(entry.clone());
            }
            while state.logs.len() > MAX_LOG_ENTRIES {
                state.logs.pop_front();
            }
        }
        self.logs_bus.emit(entries);
    }

    /// Feeds a view notification (`{instanceId, method, params?}`).
    pub fn push_view_notification(&self, payload: Json) {
        let valid = payload.get("instanceId").and_then(Json::as_str).is_some()
            && payload.get("method").and_then(Json::as_str).is_some();
        if valid {
            self.view_bus.emit(payload);
        }
    }

    fn require_attached(&self) -> Result<(), ExtensionHostError> {
        if self.state.lock().unwrap().attached {
            Ok(())
        } else {
            Err(ExtensionHostError::with_code(
                "host-unavailable",
                "extension host is not connected",
            ))
        }
    }

    fn request(&self, method: &str, params: Json) -> Result<Json, ExtensionHostError> {
        self.require_attached()?;
        self.hub
            .request_sync(method, params)
            .map_err(map_host_error)
    }
}

fn map_host_error(error: HostChannelError) -> ExtensionHostError {
    let code = match error.code.as_str() {
        "unavailable" => "host-unavailable",
        other => other,
    };
    ExtensionHostError::with_code(code, error.message)
}

impl ExtensionHostBackend for HostExtensionHostGateway {
    fn status(&self) -> ExtensionHostStatus {
        let state = self.state.lock().unwrap();
        if state.attached {
            ExtensionHostStatus::running(state.generation)
        } else {
            state.last_status.clone()
        }
    }

    fn contribution_snapshot(&self) -> Option<Json> {
        self.state.lock().unwrap().contribution_snapshot.clone()
    }

    fn execute_command(&self, invocation: &Json) -> Result<Json, ExtensionHostError> {
        self.request("extension.executeCommand", invocation.clone())
    }

    fn open_view(&self, input: &Json) -> Result<Json, ExtensionHostError> {
        self.request("extension.openView", input.clone())
    }

    fn view_request(&self, input: &Json) -> Result<Json, ExtensionHostError> {
        self.request("extension.viewRequest", input.clone())
    }

    fn close_view(&self, instance_id: &str) -> Result<(), ExtensionHostError> {
        self.request("extension.closeView", json!({ "instanceId": instance_id }))
            .map(|_| ())
    }

    fn get_logs(&self, since_seq: Option<u64>) -> Result<Json, ExtensionHostError> {
        let state = self.state.lock().unwrap();
        let entries: Vec<Json> = state
            .logs
            .iter()
            .filter(|entry| match since_seq {
                Some(since) => entry
                    .get("seq")
                    .and_then(Json::as_u64)
                    .map(|seq| seq > since)
                    .unwrap_or(true),
                None => true,
            })
            .cloned()
            .collect();
        Ok(json!({ "entries": entries, "lastSeq": state.last_log_seq }))
    }

    fn reload(&self) -> Result<(), ExtensionHostError> {
        // `reload` deliberately does not require an attached generation: after the crash
        // budget is exhausted the gateway is detached (`stopped`), and the UI "reload"
        // action must still reach the bridge listener to reset the budget and restart.
        // Without a listener the hub fails closed with `unavailable` → `host-unavailable`.
        self.hub
            .request_sync("extension.reload", json!({}))
            .map(|_| ())
            .map_err(map_host_error)
    }

    fn set_declarations(&self, declarations: &Json) -> Result<(), ExtensionHostError> {
        {
            let mut state = self.state.lock().unwrap();
            state.declarations = Some(declarations.clone());
            state.declarations_revision += 1;
        }
        self.push_declarations().map_err(map_host_error)
    }

    fn subscribe_status(
        &self,
        listener: Arc<dyn Fn(ExtensionHostStatus) + Send + Sync>,
    ) -> HostSubscription {
        self.status_bus.subscribe(listener)
    }

    fn subscribe_contributions(
        &self,
        listener: Arc<dyn Fn(Json) + Send + Sync>,
    ) -> HostSubscription {
        self.contributions_bus.subscribe(listener)
    }

    fn subscribe_logs(&self, listener: Arc<dyn Fn(Vec<Json>) + Send + Sync>) -> HostSubscription {
        self.logs_bus.subscribe(listener)
    }

    fn subscribe_view_notifications(
        &self,
        listener: Arc<dyn Fn(Json) + Send + Sync>,
    ) -> HostSubscription {
        self.view_bus.subscribe(listener)
    }
}

/// `true` when the gateway currently reports a running extension host.
pub fn extension_host_running(gateway: &HostExtensionHostGateway) -> bool {
    gateway.status().state == ExtensionHostState::Running
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn gateway_reports_forwarded_status_and_tracks_attachment() {
        let hub = Arc::new(
            HostChannelHub::new("extension-host").with_timeout(Duration::from_millis(100)),
        );
        let gateway = HostExtensionHostGateway::new(hub);

        let recorded = Arc::new(Mutex::new(Vec::<ExtensionHostStatus>::new()));
        let sink = Arc::clone(&recorded);
        let _subscription = gateway.subscribe_status(Arc::new(move |status| {
            sink.lock().unwrap().push(status);
        }));

        // Default state is stopped gen 0 with no reason; nothing attached yet.
        assert_eq!(
            gateway.status(),
            ExtensionHostStatus {
                state: ExtensionHostState::Stopped,
                gen: 0,
                reason: None,
            }
        );
        assert!(!gateway.is_attached());

        // Forwarded starting/restarting statuses are stored and observable while detached.
        gateway.report_status(ExtensionHostStatus {
            state: ExtensionHostState::Starting,
            gen: 1,
            reason: None,
        });
        assert_eq!(gateway.status().state, ExtensionHostState::Starting);
        assert_eq!(gateway.status().gen, 1);
        assert!(!gateway.is_attached());

        gateway.report_status(ExtensionHostStatus {
            state: ExtensionHostState::Restarting,
            gen: 1,
            reason: Some("crashed (code=3)".to_owned()),
        });
        assert_eq!(gateway.status().state, ExtensionHostState::Restarting);
        assert_eq!(gateway.status().reason.as_deref(), Some("crashed (code=3)"));

        // attach switches status() to running(generation) and replays cached declarations.
        gateway.attach(2).expect("attach");
        assert!(gateway.is_attached());
        assert_eq!(gateway.status(), ExtensionHostStatus::running(2));

        // report_status while attached emits but does not change attachment or status().
        gateway.report_status(ExtensionHostStatus {
            state: ExtensionHostState::Restarting,
            gen: 2,
            reason: Some("unresponsive".to_owned()),
        });
        assert!(gateway.is_attached());
        assert_eq!(gateway.status(), ExtensionHostStatus::running(2));

        // detach clears contributions and records the stopped reason as last_status.
        gateway
            .push_contributions(json!({
                "kind": "snapshot",
                "gen": 2,
                "rev": 1,
                "extensions": [],
                "values": {},
            }))
            .expect("push contributions");
        assert!(gateway.contribution_snapshot().is_some());
        gateway.detach("supervisor stopped");
        assert!(!gateway.is_attached());
        assert_eq!(
            gateway.status(),
            ExtensionHostStatus::stopped(2, "supervisor stopped")
        );
        assert!(gateway.contribution_snapshot().is_none());

        // While detached, later reported statuses replace last_status.
        gateway.report_status(ExtensionHostStatus {
            state: ExtensionHostState::Stopped,
            gen: 3,
            reason: None,
        });
        assert_eq!(gateway.status().gen, 3);
        assert_eq!(gateway.status().reason, None);

        let states: Vec<(ExtensionHostState, u32)> = recorded
            .lock()
            .unwrap()
            .iter()
            .map(|status| (status.state, status.gen))
            .collect();
        assert_eq!(
            states,
            vec![
                (ExtensionHostState::Starting, 1),
                (ExtensionHostState::Restarting, 1),
                (ExtensionHostState::Running, 2),
                (ExtensionHostState::Restarting, 2),
                (ExtensionHostState::Stopped, 2),
                (ExtensionHostState::Stopped, 3),
            ]
        );
    }

    #[test]
    fn repeated_identical_detach_is_idempotent() {
        let hub = Arc::new(
            HostChannelHub::new("extension-host").with_timeout(Duration::from_millis(100)),
        );
        let gateway = HostExtensionHostGateway::new(hub);
        let recorded = Arc::new(Mutex::new(Vec::<ExtensionHostStatus>::new()));
        let sink = Arc::clone(&recorded);
        let _subscription = gateway.subscribe_status(Arc::new(move |status| {
            sink.lock().unwrap().push(status);
        }));

        gateway.attach(2).expect("attach");
        gateway.detach("extension host start failed: boom");
        gateway.detach("extension host start failed: boom");
        assert_eq!(recorded.lock().unwrap().len(), 2);
        assert_eq!(
            gateway.status(),
            ExtensionHostStatus::stopped(2, "extension host start failed: boom")
        );

        // A different reason is still observable.
        gateway.detach("extension host disposed");
        assert_eq!(recorded.lock().unwrap().len(), 3);
        assert_eq!(
            gateway.status(),
            ExtensionHostStatus::stopped(2, "extension host disposed")
        );
    }

    #[test]
    fn gateway_attach_rejects_zero_generation_and_detached_execution_fails_closed() {
        let hub = Arc::new(
            HostChannelHub::new("extension-host").with_timeout(Duration::from_millis(100)),
        );
        let gateway = HostExtensionHostGateway::new(hub);
        let error = gateway.attach(0).expect_err("zero generation must fail");
        assert_eq!(error.code.as_deref(), Some("invalid-generation"));
        assert!(!gateway.is_attached());

        let error = gateway
            .execute_command(&json!({ "commandId": "x/y", "scope": { "kind": "app" } }))
            .expect_err("detached command must fail closed");
        assert_eq!(error.code.as_deref(), Some("host-unavailable"));

        // Reload without any connected peer fails closed with host-unavailable.
        let error = gateway
            .reload()
            .expect_err("reload without a bridge listener must fail");
        assert_eq!(error.code.as_deref(), Some("host-unavailable"));
    }
}
