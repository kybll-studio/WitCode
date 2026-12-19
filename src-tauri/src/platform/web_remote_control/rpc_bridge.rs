//! P2b raw RPC bridge: per-terminal ChannelServer + fragment reassembly/ACK over
//! rpc-frame / rpc-frame-ack payloads.
//!
//! The R1 handler thread only performs bounded, non-blocking work (routing by transport
//! identity, feeding the assembler and enqueueing complete messages). Each bridge owns a
//! dedicated worker thread fed by a bounded std mpsc channel; the worker enters Tauri's
//! ambient async runtime handle so ChannelServer can spawn its internal tasks and timers
//! without the desktop crate taking a direct tokio dependency.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tauri::Manager;
use witcode_rpc::{ChannelServer, FrameSink};
use witcode_web_remote::rpc_frame::{
    bridge_degraded_reason_for_fault, measure_rpc_relay_envelope_bytes, BridgeDegradedPayload,
    BridgeDegradedReason, RpcAckOutcome, RpcAckTracker, RpcAssembler, RpcAssemblerOptions,
    RpcAssemblyEvent, RpcOutboundEncoder, RpcTransportAck, RpcTransportIdentity,
    ASSEMBLY_TIMEOUT_MS,
};
use witcode_web_remote::{ConnectionId, ServerError};

use super::{lock, WebRemoteShared};
use crate::RpcContext;

/// Per-terminal factory building a ChannelServer with the host channels registered.
///
/// Production resolves HostState::services() through the process bridge; tests inject a real
/// ChannelServer with a deterministic test channel.
pub type RpcChannelFactory =
    Arc<dyn Fn(FrameSink) -> Result<ChannelServer<RpcContext>, String> + Send + Sync>;

const UNKNOWN_CHANNEL_TIMEOUT: Duration = Duration::from_millis(1000);
const MAX_QUEUED_RPC_MESSAGES: usize = 16;
const MAX_QUEUED_RPC_BYTES: usize = 32 * 1024 * 1024;
const MAX_PENDING_OUTBOUND_BATCHES: usize = 64;
const MAX_PENDING_OUTBOUND_BYTES: usize = 64 * 1024 * 1024;
/// Retired identities are never evicted while the connection lives: once the cap is reached,
/// further unknown identities are rejected with a degraded reply instead of resurrecting an
/// older identity (or growing memory without bound). Cleared when the connection is removed.
const MAX_RETIRED_IDENTITIES: usize = 64;
const MIN_WORKER_TICK_MS: u64 = 10;
const MAX_WORKER_TICK_MS: u64 = 200;

static NEXT_BRIDGE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(super) struct RpcBridgeRegistry {
    connections: HashMap<ConnectionId, ConnectionRpcState>,
}

#[derive(Default)]
struct ConnectionRpcState {
    bridge: Option<Arc<TerminalBridge>>,
    retired: VecDeque<RpcTransportIdentity>,
}

struct PendingOutboundBatch {
    message_seq: u64,
    bytes: usize,
}

struct OutboundState {
    encoder: RpcOutboundEncoder,
    ack: RpcAckTracker,
    pending: VecDeque<PendingOutboundBatch>,
    pending_bytes: usize,
}

struct QueuedMessage {
    message_seq: u64,
    bytes: Vec<u8>,
}

struct TerminalBridge {
    id: u64,
    shared: Weak<WebRemoteShared>,
    identity: RpcTransportIdentity,
    generation: u64,
    connection_id: ConnectionId,
    inbound: Mutex<RpcAssembler>,
    outbound: Mutex<OutboundState>,
    channel: ChannelServer<RpcContext>,
    /// Serializes `ChannelServer::handle_message` against `ChannelServer::dispose`: dispose waits
    /// for an in-progress handle_message to finish so nothing can be inserted after the drain.
    channel_lifecycle: Mutex<()>,
    handling_message: AtomicBool,
    worker_thread: OnceLock<std::thread::ThreadId>,
    /// Highest inbound message_seq whose `handle_message` completed successfully (0 = none yet).
    /// Duplicates are re-ACKed only when covered by this value; ACKs are otherwise sent by the
    /// worker after processing, never on enqueue.
    acked_message_seq: AtomicU64,
    worker_tx: Mutex<Option<std::sync::mpsc::SyncSender<QueuedMessage>>>,
    queued_bytes: AtomicUsize,
    degraded: AtomicBool,
}

enum FrameRoute {
    Use(Arc<TerminalBridge>),
    Create(Option<Arc<TerminalBridge>>),
    /// Identity was not retired yet but the retired table is full; reject without replacing
    /// the current bridge or growing the table.
    CapacityExceeded,
    Retired,
}

/// Entry point called by the app payload dispatcher for rpc-frame / rpc-frame-ack payloads.
///
/// Returns Some(payload) only when an immediate data reply is required (ACK or
/// bridge-degraded); all other paths return None.
pub(super) fn handle_rpc_payload(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    payload: &Value,
) -> Option<Value> {
    if shared.generation.load(Ordering::SeqCst) != generation {
        return None;
    }
    let witcode_type = payload.get("witcode_type").and_then(Value::as_str)?;
    let identity = identity_from_payload(payload)?;
    match witcode_type {
        "rpc-frame" => handle_rpc_frame(shared, generation, connection_id, identity, payload),
        "rpc-frame-ack" => handle_rpc_ack(shared, connection_id, identity, payload),
        _ => None,
    }
}

/// Extracts the transport identity keys strictly from a full payload without rejecting the
/// payload's other fields (RpcTransportIdentity::from_value only accepts the identity keys).
fn identity_from_payload(payload: &Value) -> Option<RpcTransportIdentity> {
    let object = payload.as_object()?;
    let mut identity = serde_json::Map::new();
    identity.insert(
        "bridgeSessionId".to_owned(),
        object.get("bridgeSessionId")?.clone(),
    );
    if let Some(generation) = object.get("bridgeGeneration") {
        identity.insert("bridgeGeneration".to_owned(), generation.clone());
    }
    if let Some(recovery_id) = object.get("recoveryId") {
        identity.insert("recoveryId".to_owned(), recovery_id.clone());
    }
    RpcTransportIdentity::from_value(&Value::Object(identity)).ok()
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn send_error_label(error: &ServerError) -> &'static str {
    match error {
        ServerError::UnknownTerminal => "unknown-terminal",
        ServerError::Closed => "closed",
        ServerError::Backpressure => "backpressure",
        ServerError::Stopped => "stopped",
        _ => "other",
    }
}

fn retire_identity(state: &mut ConnectionRpcState, identity: &RpcTransportIdentity) {
    if state.retired.iter().any(|existing| existing == identity) {
        return;
    }
    // Never evict an older retired identity: eviction would let it resurrect through a new
    // bridge. When the per-connection table is full the identity is simply not inserted; the
    // routing check below rejects further unknown identities until the connection is cleared.
    if state.retired.len() < MAX_RETIRED_IDENTITIES {
        state.retired.push_back(identity.clone());
    }
}

/// Decides how an inbound identity routes for one existing connection under the registry lock.
fn route_existing_identity(
    state: &mut ConnectionRpcState,
    identity: &RpcTransportIdentity,
) -> FrameRoute {
    if state.retired.iter().any(|retired| retired == identity) {
        return FrameRoute::Retired;
    }
    let matches_current = state
        .bridge
        .as_ref()
        .map(|bridge| &bridge.identity == identity);
    match matches_current {
        Some(true) => {
            let bridge = state
                .bridge
                .as_ref()
                .map(Arc::clone)
                .expect("bridge checked above");
            FrameRoute::Use(bridge)
        }
        _ if state.retired.len() >= MAX_RETIRED_IDENTITIES => FrameRoute::CapacityExceeded,
        Some(false) => match state.bridge.take() {
            Some(old) => {
                retire_identity(state, &old.identity);
                FrameRoute::Create(Some(old))
            }
            None => FrameRoute::Create(None),
        },
        None => FrameRoute::Create(None),
    }
}

fn handle_rpc_frame(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    identity: RpcTransportIdentity,
    payload: &Value,
) -> Option<Value> {
    let now = unix_now_ms();
    let bridge = 'route: {
        let route = {
            let mut registry = lock(&shared.rpc_bridges);
            let state = registry.connections.entry(connection_id).or_default();
            route_existing_identity(state, &identity)
        };
        match route {
            FrameRoute::Retired => return None,
            FrameRoute::CapacityExceeded => {
                return Some(
                    BridgeDegradedPayload::new(
                        identity,
                        BridgeDegradedReason::RpcTransportFault,
                        None,
                        None,
                    )
                    .to_value(),
                );
            }
            FrameRoute::Use(bridge) => break 'route bridge,
            FrameRoute::Create(replaced) => {
                if let Some(old) = replaced {
                    let old_identity = old.identity.clone();
                    old.shutdown_silent();
                    notify_replaced(shared, generation, connection_id, &old_identity);
                }
                match TerminalBridge::create(shared, identity.clone(), generation, connection_id) {
                    Ok(created) => {
                        let inserted = {
                            let mut registry = lock(&shared.rpc_bridges);
                            let state = registry.connections.entry(connection_id).or_default();
                            if state.retired.iter().any(|retired| retired == &identity)
                                || state.bridge.is_some()
                            {
                                false
                            } else {
                                state.bridge = Some(Arc::clone(&created));
                                true
                            }
                        };
                        if !inserted {
                            created.shutdown_silent();
                            return None;
                        }
                        created.activate();
                        break 'route created;
                    }
                    Err(_) => {
                        {
                            let mut registry = lock(&shared.rpc_bridges);
                            let state = registry.connections.entry(connection_id).or_default();
                            retire_identity(state, &identity);
                        }
                        return Some(
                            BridgeDegradedPayload::new(
                                identity,
                                BridgeDegradedReason::RpcTransportFault,
                                None,
                                None,
                            )
                            .to_value(),
                        );
                    }
                }
            }
        }
    };
    if bridge.generation != generation || bridge.is_degraded() {
        return None;
    }
    bridge.accept_frame(payload, now)
}

fn handle_rpc_ack(
    shared: &Arc<WebRemoteShared>,
    connection_id: ConnectionId,
    identity: RpcTransportIdentity,
    payload: &Value,
) -> Option<Value> {
    let bridge = {
        let registry = lock(&shared.rpc_bridges);
        let state = registry.connections.get(&connection_id)?;
        match state.bridge.as_ref() {
            Some(bridge) if bridge.identity == identity => Arc::clone(bridge),
            _ => return None,
        }
    };
    if bridge.is_degraded() {
        return None;
    }
    let outcome = {
        let mut outbound = lock(&bridge.outbound);
        let outcome = outbound.ack.accept_ack_value(payload);
        if let RpcAckOutcome::Accepted {
            ack_message_seq, ..
        } = &outcome
        {
            while let Some(front) = outbound.pending.front() {
                if front.message_seq <= *ack_message_seq {
                    let batch = outbound.pending.pop_front().expect("front checked above");
                    outbound.pending_bytes = outbound.pending_bytes.saturating_sub(batch.bytes);
                } else {
                    break;
                }
            }
        }
        outcome
    };
    match outcome {
        RpcAckOutcome::Accepted { .. }
        | RpcAckOutcome::Duplicate { .. }
        | RpcAckOutcome::IgnoredForeignIdentity => None,
        RpcAckOutcome::Fault(fault) => {
            if !fault.terminal {
                return None;
            }
            let reason = bridge_degraded_reason_for_fault(&fault)
                .unwrap_or(BridgeDegradedReason::RpcTransportFault);
            bridge.degrade(reason, fault.seq, fault.expected_seq)
        }
    }
}

fn notify_replaced(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    old_identity: &RpcTransportIdentity,
) {
    let payload = BridgeDegradedPayload::new(
        old_identity.clone(),
        BridgeDegradedReason::SourceSessionReplaced,
        None,
        None,
    )
    .to_value();
    if let Err(error) = shared.send_data_checked(generation, connection_id, payload) {
        if !matches!(error, ServerError::Stopped) {
            eprintln!(
                "witcode: web remote control rpc bridge replacement notice failed: {}",
                send_error_label(&error)
            );
        }
    }
}

fn production_channel_server(sink: FrameSink) -> Result<ChannelServer<RpcContext>, String> {
    let app = super::production_app()
        .ok_or_else(|| "web remote control host is unavailable".to_owned())?;
    let host_state = app
        .try_state::<crate::host::HostState>()
        .ok_or_else(|| "web remote control host state is unavailable".to_owned())?;
    let services = host_state.services()?;
    let server = ChannelServer::<RpcContext>::with_options(
        sink,
        RpcContext {
            client_mode: Some("web-remote-replayable".to_owned()),
        },
        UNKNOWN_CHANNEL_TIMEOUT,
        true,
    );
    witcode_host::register_all(&server, services.as_ref());
    Ok(server)
}

impl TerminalBridge {
    fn create(
        shared: &Arc<WebRemoteShared>,
        identity: RpcTransportIdentity,
        generation: u64,
        connection_id: ConnectionId,
    ) -> Result<Arc<Self>, String> {
        let limits = shared.rpc_limits;
        let timeout_ms = shared
            .rpc_assembly_timeout_ms
            .unwrap_or(ASSEMBLY_TIMEOUT_MS)
            .clamp(1, ASSEMBLY_TIMEOUT_MS);
        let mut options = RpcAssemblerOptions::new(identity.clone()).with_limits(limits);
        options.timeout_ms = Some(timeout_ms);
        let assembler = RpcAssembler::new(options).map_err(|error| error.to_string())?;
        let encoder =
            RpcOutboundEncoder::new(identity.clone(), limits).map_err(|error| error.to_string())?;
        let ack = RpcAckTracker::new(identity.clone());

        let sink_slot: Arc<OnceLock<Weak<TerminalBridge>>> = Arc::new(OnceLock::new());
        let sink = {
            let slot = Arc::clone(&sink_slot);
            Arc::new(move |frame: Vec<u8>| {
                if let Some(bridge) = slot.get().and_then(Weak::upgrade) {
                    bridge.handle_outbound(frame);
                }
            }) as FrameSink
        };
        let factory: RpcChannelFactory = match &shared.rpc_channel_factory {
            Some(factory) => Arc::clone(factory),
            None => Arc::new(production_channel_server),
        };
        let channel = factory(sink)?;

        let (worker_tx, worker_rx) =
            std::sync::mpsc::sync_channel::<QueuedMessage>(MAX_QUEUED_RPC_MESSAGES);
        let bridge = Arc::new(Self {
            id: NEXT_BRIDGE_ID.fetch_add(1, Ordering::SeqCst),
            shared: Arc::downgrade(shared),
            identity,
            generation,
            connection_id,
            inbound: Mutex::new(assembler),
            outbound: Mutex::new(OutboundState {
                encoder,
                ack,
                pending: VecDeque::new(),
                pending_bytes: 0,
            }),
            channel,
            channel_lifecycle: Mutex::new(()),
            handling_message: AtomicBool::new(false),
            worker_thread: OnceLock::new(),
            acked_message_seq: AtomicU64::new(0),
            worker_tx: Mutex::new(Some(worker_tx)),
            queued_bytes: AtomicUsize::new(0),
            degraded: AtomicBool::new(false),
        });
        if sink_slot.set(Arc::downgrade(&bridge)).is_err() {
            bridge.shutdown_silent();
            return Err("failed to initialize rpc bridge sink".to_owned());
        }
        let tick_ms = (timeout_ms / 4).clamp(MIN_WORKER_TICK_MS, MAX_WORKER_TICK_MS);
        let weak = Arc::downgrade(&bridge);
        let thread_name = format!("web-remote-rpc-{}", connection_id.0);
        let spawned = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || run_worker(weak, worker_rx, tick_ms));
        if spawned.is_err() {
            bridge.shutdown_silent();
            return Err("failed to start rpc bridge worker".to_owned());
        }
        Ok(bridge)
    }

    fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
    }

    fn activate(&self) {
        if self.is_degraded() {
            return;
        }
        self.channel.ready();
    }

    fn accept_frame(&self, payload: &Value, now_ms: u64) -> Option<Value> {
        if self.is_degraded() {
            return None;
        }
        let event = {
            let mut inbound = lock(&self.inbound);
            if inbound.is_terminal() {
                return None;
            }
            inbound.accept(payload, now_ms)
        };
        match event {
            RpcAssemblyEvent::Accepted { .. } => None,
            RpcAssemblyEvent::Duplicate { ack_message_seq } => {
                // Only re-ACK what the worker has already processed: the assembler records
                // completion at enqueue time, before `handle_message` actually ran.
                let acked = self.acked_message_seq.load(Ordering::SeqCst);
                ack_message_seq
                    .filter(|seq| *seq <= acked)
                    .and_then(|seq| self.ack_value(seq))
            }
            RpcAssemblyEvent::IgnoredForeignIdentity(_) => None,
            RpcAssemblyEvent::Complete {
                message_seq, bytes, ..
            } => match self.enqueue_message(message_seq, bytes) {
                // The ACK is sent by the worker only after `ChannelServer::handle_message`
                // succeeds; a decode failure degrades the bridge without ever acknowledging.
                Ok(()) => None,
                Err(reason) => self.degrade(reason, None, None),
            },
            RpcAssemblyEvent::Fault(fault) => {
                if !fault.terminal {
                    return None;
                }
                let reason = bridge_degraded_reason_for_fault(&fault)
                    .unwrap_or(BridgeDegradedReason::RpcTransportFault);
                self.degrade(reason, fault.seq, fault.expected_seq)
            }
        }
    }

    fn ack_value(&self, message_seq: u64) -> Option<Value> {
        RpcTransportAck::new(self.identity.clone(), message_seq)
            .ok()
            .map(|ack| ack.to_value())
    }

    fn enqueue_message(
        &self,
        message_seq: u64,
        bytes: Vec<u8>,
    ) -> Result<(), BridgeDegradedReason> {
        let len = bytes.len();
        let previous = self.queued_bytes.fetch_add(len, Ordering::SeqCst);
        if previous.saturating_add(len) > MAX_QUEUED_RPC_BYTES {
            self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
            return Err(BridgeDegradedReason::BufferOverflow);
        }
        let sender = match lock(&self.worker_tx).clone() {
            Some(sender) => sender,
            None => {
                self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
                return Err(BridgeDegradedReason::RpcTransportFault);
            }
        };
        match sender.try_send(QueuedMessage { message_seq, bytes }) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
                Err(BridgeDegradedReason::BufferOverflow)
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
                Err(BridgeDegradedReason::RpcTransportFault)
            }
        }
    }

    fn handle_outbound(&self, frame: Vec<u8>) {
        if self.is_degraded() {
            return;
        }
        let payloads = {
            let mut outbound = lock(&self.outbound);
            if self.is_degraded() {
                return;
            }
            if outbound.pending.len() >= MAX_PENDING_OUTBOUND_BATCHES {
                drop(outbound);
                self.degrade_and_notify(BridgeDegradedReason::BufferOverflow, None, None);
                return;
            }
            let encoded = match outbound.encoder.encode(&frame) {
                Ok(encoded) => encoded,
                Err(_) => {
                    drop(outbound);
                    self.degrade_and_notify(BridgeDegradedReason::RpcTransportFault, None, None);
                    return;
                }
            };
            let message_seq = encoded.message_seq();
            let payloads = encoded.into_payloads();
            let batch_bytes: usize = payloads.iter().map(measure_rpc_relay_envelope_bytes).sum();
            if outbound.pending_bytes.saturating_add(batch_bytes) > MAX_PENDING_OUTBOUND_BYTES {
                drop(outbound);
                self.degrade_and_notify(BridgeDegradedReason::BufferOverflow, None, None);
                return;
            }
            if outbound.ack.record_sent(message_seq).is_err() {
                drop(outbound);
                self.degrade_and_notify(BridgeDegradedReason::RpcTransportFault, None, None);
                return;
            }
            outbound.pending.push_back(PendingOutboundBatch {
                message_seq,
                bytes: batch_bytes,
            });
            outbound.pending_bytes += batch_bytes;
            payloads
        };
        let Some(shared) = self.shared.upgrade() else {
            self.shutdown_silent();
            return;
        };
        for payload in payloads {
            if self.is_degraded() {
                return;
            }
            if let Err(error) =
                shared.send_data_checked(self.generation, self.connection_id, payload)
            {
                let stopped = matches!(error, ServerError::Stopped);
                self.degrade_and_notify(BridgeDegradedReason::RpcTransportFault, None, None);
                if !stopped {
                    eprintln!(
                        "witcode: web remote control rpc bridge send failed: {}",
                        send_error_label(&error)
                    );
                }
                return;
            }
        }
    }

    /// Idempotently degrades the bridge: removes it from the registry, retires its identity,
    /// disposes the ChannelServer and closes the worker queue. Returns the bridge-degraded
    /// payload for the first caller only; callers that can return an immediate reply use it,
    /// others call degrade_and_notify.
    fn degrade(
        &self,
        reason: BridgeDegradedReason,
        seq: Option<u64>,
        expected_seq: Option<u64>,
    ) -> Option<Value> {
        if self.degraded.swap(true, Ordering::SeqCst) {
            return None;
        }
        if let Some(shared) = self.shared.upgrade() {
            let mut registry = lock(&shared.rpc_bridges);
            if let Some(state) = registry.connections.get_mut(&self.connection_id) {
                if state
                    .bridge
                    .as_ref()
                    .is_some_and(|bridge| bridge.id == self.id)
                {
                    state.bridge = None;
                }
                retire_identity(state, &self.identity);
            }
        }
        self.dispose_channel();
        *lock(&self.worker_tx) = None;
        Some(
            BridgeDegradedPayload::new(self.identity.clone(), reason, seq, expected_seq).to_value(),
        )
    }

    /// Serializes `ChannelServer::dispose` against an in-progress `handle_message`: dispose waits
    /// for the worker to finish parsing/inserting so its drain also covers the newly inserted
    /// request/subscription. A sink callback running on the worker thread itself cannot wait on
    /// the lock it holds; the worker disposes immediately after `handle_message` returns.
    fn dispose_channel(&self) {
        if self.handling_message.load(Ordering::SeqCst)
            && self.worker_thread.get() == Some(&std::thread::current().id())
        {
            return;
        }
        let _lifecycle = lock(&self.channel_lifecycle);
        self.channel.dispose();
    }

    /// Records that the worker successfully processed `message_seq` and sends the cumulative
    /// ACK. ACKs are never sent before `handle_message` succeeds.
    fn ack_processed_message(&self, message_seq: u64) {
        self.acked_message_seq
            .fetch_max(message_seq, Ordering::SeqCst);
        let Some(payload) = self.ack_value(message_seq) else {
            return;
        };
        let Some(shared) = self.shared.upgrade() else {
            self.shutdown_silent();
            return;
        };
        if let Err(error) = shared.send_data_checked(self.generation, self.connection_id, payload) {
            let stopped = matches!(error, ServerError::Stopped);
            if !stopped {
                eprintln!(
                    "witcode: web remote control rpc bridge ack failed: {}",
                    send_error_label(&error)
                );
            }
            self.degrade_and_notify(BridgeDegradedReason::RpcTransportFault, None, None);
        }
    }

    fn degrade_and_notify(
        &self,
        reason: BridgeDegradedReason,
        seq: Option<u64>,
        expected_seq: Option<u64>,
    ) {
        let Some(payload) = self.degrade(reason, seq, expected_seq) else {
            return;
        };
        if let Some(shared) = self.shared.upgrade() {
            if let Err(error) =
                shared.send_data_checked(self.generation, self.connection_id, payload)
            {
                if !matches!(error, ServerError::Stopped) {
                    eprintln!(
                        "witcode: web remote control rpc bridge notification failed: {}",
                        send_error_label(&error)
                    );
                }
            }
        }
    }

    /// Tears the bridge down without emitting bridge-degraded (disconnect/teardown/replace).
    fn shutdown_silent(&self) {
        if self.degraded.swap(true, Ordering::SeqCst) {
            return;
        }
        self.dispose_channel();
        *lock(&self.worker_tx) = None;
    }
}

fn run_worker(
    bridge: Weak<TerminalBridge>,
    rx: std::sync::mpsc::Receiver<QueuedMessage>,
    tick_ms: u64,
) {
    // `ChannelServer` spawns tasks and timers on the ambient Tokio runtime. The desktop crate
    // has no direct tokio dependency; enter Tauri's re-exported runtime handle on this worker
    // thread so `handle_message` can spawn while all queue/tick timing stays plain std mpsc.
    let handle = tauri::async_runtime::handle();
    let _runtime_context = handle.inner().enter();
    let tick = Duration::from_millis(tick_ms);
    if let Some(current) = bridge.upgrade() {
        let _ = current.worker_thread.set(std::thread::current().id());
    }
    loop {
        match rx.recv_timeout(tick) {
            Ok(queued) => {
                let Some(bridge) = bridge.upgrade() else {
                    break;
                };
                let len = queued.bytes.len();
                let mut current = bridge.queued_bytes.load(Ordering::SeqCst);
                loop {
                    let next = current.saturating_sub(len);
                    match bridge.queued_bytes.compare_exchange_weak(
                        current,
                        next,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) {
                        Ok(_) => break,
                        Err(updated) => current = updated,
                    }
                }
                let outcome = {
                    // `dispose` takes this lock too: teardown waits for an in-progress
                    // handle_message to finish, so its drain also covers requests/subscriptions
                    // inserted by this message instead of leaking them past teardown.
                    let _lifecycle = lock(&bridge.channel_lifecycle);
                    if bridge.is_degraded() {
                        break;
                    }
                    bridge.handling_message.store(true, Ordering::SeqCst);
                    let result = bridge.channel.handle_message(&queued.bytes);
                    bridge.handling_message.store(false, Ordering::SeqCst);
                    if bridge.is_degraded() {
                        bridge.channel.dispose();
                    }
                    result
                };
                match outcome {
                    Ok(()) => {
                        if bridge.is_degraded() {
                            break;
                        }
                        // ACK only after handle_message succeeded (DecodeError degrades without
                        // ever acknowledging the message).
                        bridge.ack_processed_message(queued.message_seq);
                        if bridge.is_degraded() {
                            break;
                        }
                    }
                    Err(_) => {
                        bridge.degrade_and_notify(
                            BridgeDegradedReason::RpcTransportFault,
                            None,
                            None,
                        );
                        break;
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let Some(bridge) = bridge.upgrade() else {
                    break;
                };
                if bridge.is_degraded() {
                    break;
                }
                let now = unix_now_ms();
                let event = {
                    let mut inbound = lock(&bridge.inbound);
                    inbound.expire(now)
                };
                match event {
                    Some(RpcAssemblyEvent::Fault(fault)) if fault.terminal => {
                        let reason = bridge_degraded_reason_for_fault(&fault)
                            .unwrap_or(BridgeDegradedReason::BufferTimeout);
                        bridge.degrade_and_notify(reason, fault.seq, fault.expected_seq);
                        break;
                    }
                    Some(_) => {}
                    None => {}
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Drops the bridge for one disconnected connection (silent, no bridge-degraded).
pub(super) fn clear_connection_bridges(shared: &WebRemoteShared, connection_id: ConnectionId) {
    let removed = {
        let mut registry = lock(&shared.rpc_bridges);
        registry.connections.remove(&connection_id)
    };
    if let Some(state) = removed {
        if let Some(bridge) = state.bridge {
            bridge.shutdown_silent();
        }
    }
}

/// Drops bridges belonging to any connection other than keep (new terminal connected).
pub(super) fn clear_stale_bridges(shared: &WebRemoteShared, keep: ConnectionId) {
    let bridges: Vec<Arc<TerminalBridge>> = {
        let mut registry = lock(&shared.rpc_bridges);
        let stale: Vec<ConnectionId> = registry
            .connections
            .keys()
            .copied()
            .filter(|connection_id| *connection_id != keep)
            .collect();
        let mut bridges = Vec::new();
        for connection_id in stale {
            if let Some(state) = registry.connections.remove(&connection_id) {
                if let Some(bridge) = state.bridge {
                    bridges.push(bridge);
                }
            }
        }
        bridges
    };
    for bridge in bridges {
        bridge.shutdown_silent();
    }
}

/// Drops every bridge silently (teardown / stop / auth loss).
pub(super) fn clear_all_bridges(shared: &WebRemoteShared) {
    let bridges: Vec<Arc<TerminalBridge>> = {
        let mut registry = lock(&shared.rpc_bridges);
        registry
            .connections
            .drain()
            .filter_map(|(_, state)| state.bridge)
            .collect()
    };
    for bridge in bridges {
        bridge.shutdown_silent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_identity(index: usize) -> RpcTransportIdentity {
        RpcTransportIdentity::new(
            &format!("bridge-retired-{index}"),
            Some(1),
            Some("recovery-test"),
        )
        .expect("valid identity")
    }

    #[test]
    fn retired_identities_never_evict_and_capacity_rejects_new_identities() {
        let identities: Vec<RpcTransportIdentity> =
            (0..MAX_RETIRED_IDENTITIES + 4).map(test_identity).collect();
        let mut state = ConnectionRpcState::default();
        for identity in &identities {
            retire_identity(&mut state, identity);
        }
        assert_eq!(state.retired.len(), MAX_RETIRED_IDENTITIES);
        assert!(
            state
                .retired
                .front()
                .is_some_and(|oldest| oldest == &identities[0]),
            "the oldest retired identity must never be evicted"
        );
        assert!(!state
            .retired
            .iter()
            .any(|existing| existing == &identities[MAX_RETIRED_IDENTITIES]));
        // Retiring an existing identity is idempotent and leaves the table unchanged.
        retire_identity(&mut state, &identities[0]);
        assert_eq!(state.retired.len(), MAX_RETIRED_IDENTITIES);
        assert!(state
            .retired
            .back()
            .is_some_and(|newest| newest == &identities[MAX_RETIRED_IDENTITIES - 1]));

        // With the table full, a retired identity stays ignored and any non-retired identity
        // is rejected without evicting an older entry or replacing a bridge.
        assert!(state.bridge.is_none());
        assert!(matches!(
            route_existing_identity(&mut state, &identities[0]),
            FrameRoute::Retired
        ));
        assert!(matches!(
            route_existing_identity(&mut state, &test_identity(MAX_RETIRED_IDENTITIES + 10)),
            FrameRoute::CapacityExceeded
        ));
        assert_eq!(state.retired.len(), MAX_RETIRED_IDENTITIES);
        assert!(state
            .retired
            .front()
            .is_some_and(|oldest| oldest == &identities[0]));
        assert!(state.bridge.is_none());
    }
}
