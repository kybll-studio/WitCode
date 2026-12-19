//! In-memory loopback transport implementing local direct-connect semantics for the Relay V2
//! contract without any network I/O.
//!
//! The broker mirrors the Relay V2 device/terminal flow:
//!
//! 1. A device link sends `auth_init { device_sid, … }` and receives
//!    `auth_ack { pair_status: waiting | matched }`.
//! 2. A terminal link sends `auth_init { device_sid, … }` and receives
//!    `auth_ack { terminal_sid, pair_status }`.
//! 3. `pair_status_query` returns `pair_status_ack`; `data` frames are routed device ⇄ terminals
//!    with `server_ts`, or answered with `error { code: DEVICE_OFFLINE }` when no matching device
//!    is online.
//!
//! Every link owns a bounded [`BackpressureQueue`] and frames are validated/encoded with the
//! contract codec before delivery, so frame size, connection count and backpressure limits are
//! exercised by real logic (and unit tests).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::relay::frame::{
    encode_client_message, ClientMessage, PairStatus, RelayErrorCode, ServerMessage, WS_PATH,
};
use crate::relay::{RelayLink, RelayTransport, TransportError, TransportKind};
use crate::security::{
    validate_endpoint_url, BackpressureQueue, ConnectionLimiter, ConnectionPermit, EndpointUrl,
    LoopbackHost, RemoteLimits,
};

#[derive(Debug)]
struct DeviceSlot {
    inbox: BackpressureQueue<ServerMessage>,
    device_sid: Option<String>,
    closed: bool,
}

#[derive(Debug)]
struct TerminalSlot {
    inbox: BackpressureQueue<ServerMessage>,
    terminal_sid: String,
    target_device_sid: Option<String>,
    closed: bool,
}

#[derive(Debug)]
struct BrokerState {
    limiter: ConnectionLimiter,
    device: Option<DeviceSlot>,
    terminals: BTreeMap<u64, TerminalSlot>,
    next_terminal_id: u64,
}

#[derive(Debug)]
struct LoopbackBroker {
    state: Mutex<BrokerState>,
}

impl LoopbackBroker {
    fn new(max_connections: usize) -> Result<Self, TransportError> {
        let limiter = ConnectionLimiter::new(max_connections)?;
        Ok(Self {
            state: Mutex::new(BrokerState {
                limiter,
                device: None,
                terminals: BTreeMap::new(),
                next_terminal_id: 0,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BrokerState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Device-side link into a [`LoopbackTransport`] broker.
pub struct LoopbackDeviceLink {
    broker: Arc<LoopbackBroker>,
    limits: RemoteLimits,
    permit: Option<ConnectionPermit>,
    closed: bool,
}

impl LoopbackDeviceLink {
    fn detach(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        {
            let mut state = self.broker.lock();
            state.device = None;
        }
        self.permit.take();
    }
}

impl RelayLink for LoopbackDeviceLink {
    fn send(&mut self, message: &ClientMessage, now_secs: u64) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        let encoded = encode_client_message(message, self.limits.max_frame_bytes)?;
        let size = encoded.len();
        let mut guard = self.broker.lock();
        let state: &mut BrokerState = &mut guard;
        let authed_sid = match state.device.as_ref() {
            Some(device) if !device.closed => device.device_sid.clone(),
            _ => return Err(TransportError::Closed),
        };

        match (authed_sid, message) {
            (None, ClientMessage::AuthInit { device_sid, .. }) => {
                let matched = state.terminals.values().any(|terminal| {
                    !terminal.closed
                        && terminal.target_device_sid.as_deref() == Some(device_sid.as_str())
                });
                let pair_status = if matched {
                    PairStatus::Matched
                } else {
                    PairStatus::Waiting
                };
                let ack = ServerMessage::AuthAck {
                    device_sid: device_sid.clone(),
                    terminal_sid: None,
                    pair_status,
                    server_ts: Some(now_secs),
                };
                let device = state.device.as_mut().ok_or(TransportError::Closed)?;
                device
                    .inbox
                    .push(ack, size)
                    .map_err(|_| TransportError::Backpressure)?;
                device.device_sid = Some(device_sid.clone());
                if matched {
                    // Tell already-connected terminals that the device came online.
                    for terminal in state.terminals.values_mut() {
                        if !terminal.closed
                            && terminal.target_device_sid.as_deref() == Some(device_sid.as_str())
                        {
                            let notice = ServerMessage::PairStatusAck {
                                terminal_sid: Some(terminal.terminal_sid.clone()),
                                pair_status: PairStatus::Matched,
                                server_ts: Some(now_secs),
                            };
                            terminal
                                .inbox
                                .push(notice, 128)
                                .map_err(|_| TransportError::Backpressure)?;
                        }
                    }
                }
                Ok(())
            }
            (None, _) => Err(TransportError::NotAuthenticated),
            (Some(_), ClientMessage::AuthInit { .. }) => Err(TransportError::ProtocolViolation(
                "duplicate auth_init".to_owned(),
            )),
            (Some(device_sid), ClientMessage::PairStatusQuery { .. }) => {
                let matched_terminal = state.terminals.values().find(|terminal| {
                    !terminal.closed
                        && terminal.target_device_sid.as_deref() == Some(device_sid.as_str())
                });
                let (pair_status, terminal_sid) = match matched_terminal {
                    Some(terminal) => (PairStatus::Matched, Some(terminal.terminal_sid.clone())),
                    None => (PairStatus::Waiting, None),
                };
                let ack = ServerMessage::PairStatusAck {
                    terminal_sid,
                    pair_status,
                    server_ts: Some(now_secs),
                };
                let device = state.device.as_mut().ok_or(TransportError::Closed)?;
                device
                    .inbox
                    .push(ack, size)
                    .map_err(|_| TransportError::Backpressure)?;
                Ok(())
            }
            (Some(device_sid), ClientMessage::Data { payload, .. }) => {
                let outbound = ServerMessage::Data {
                    payload: payload.clone(),
                    server_ts: Some(now_secs),
                };
                // Outbound envelope mirrors the validated client frame plus a `server_ts` field.
                let outbound_size = size.saturating_add(32);
                for terminal in state.terminals.values_mut() {
                    if !terminal.closed
                        && terminal.target_device_sid.as_deref() == Some(device_sid.as_str())
                    {
                        terminal
                            .inbox
                            .push(outbound.clone(), outbound_size)
                            .map_err(|_| TransportError::Backpressure)?;
                    }
                }
                Ok(())
            }
        }
    }

    fn recv(&mut self) -> Result<Option<ServerMessage>, TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        let mut state = self.broker.lock();
        let Some(device) = state.device.as_mut() else {
            return Err(TransportError::Closed);
        };
        Ok(device.inbox.pop())
    }

    fn close(&mut self) {
        self.detach();
    }

    fn is_open(&self) -> bool {
        !self.closed
    }
}

impl Drop for LoopbackDeviceLink {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Terminal-side link into a [`LoopbackTransport`] broker (simulated local mobile client).
pub struct LoopbackTerminalLink {
    broker: Arc<LoopbackBroker>,
    limits: RemoteLimits,
    terminal_id: u64,
    terminal_sid: String,
    permit: Option<ConnectionPermit>,
    closed: bool,
}

impl LoopbackTerminalLink {
    fn detach(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        {
            let mut state = self.broker.lock();
            state.terminals.remove(&self.terminal_id);
        }
        self.permit.take();
    }
}

impl RelayLink for LoopbackTerminalLink {
    fn send(&mut self, message: &ClientMessage, now_secs: u64) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        let encoded = encode_client_message(message, self.limits.max_frame_bytes)?;
        let size = encoded.len();
        let mut state = self.broker.lock();
        let Some(terminal) = state.terminals.get(&self.terminal_id) else {
            return Err(TransportError::Closed);
        };
        if terminal.closed {
            return Err(TransportError::Closed);
        }
        let authed_target = terminal.target_device_sid.clone();

        match (authed_target, message) {
            (None, ClientMessage::AuthInit { device_sid, .. }) => {
                let device_online = state.device.as_ref().is_some_and(|device| {
                    !device.closed && device.device_sid.as_deref() == Some(device_sid.as_str())
                });
                let pair_status = if device_online {
                    PairStatus::Matched
                } else {
                    PairStatus::Waiting
                };
                let ack = ServerMessage::AuthAck {
                    device_sid: device_sid.clone(),
                    terminal_sid: Some(self.terminal_sid.clone()),
                    pair_status,
                    server_ts: Some(now_secs),
                };
                let terminal = state
                    .terminals
                    .get_mut(&self.terminal_id)
                    .ok_or(TransportError::Closed)?;
                terminal
                    .inbox
                    .push(ack, size)
                    .map_err(|_| TransportError::Backpressure)?;
                terminal.target_device_sid = Some(device_sid.clone());
                Ok(())
            }
            (None, _) => Err(TransportError::NotAuthenticated),
            (Some(_), ClientMessage::AuthInit { .. }) => Err(TransportError::ProtocolViolation(
                "duplicate auth_init".to_owned(),
            )),
            (Some(target), ClientMessage::PairStatusQuery { .. }) => {
                let device_online = state.device.as_ref().is_some_and(|device| {
                    !device.closed && device.device_sid.as_deref() == Some(target.as_str())
                });
                let ack = ServerMessage::PairStatusAck {
                    terminal_sid: Some(self.terminal_sid.clone()),
                    pair_status: if device_online {
                        PairStatus::Matched
                    } else {
                        PairStatus::Waiting
                    },
                    server_ts: Some(now_secs),
                };
                let terminal = state
                    .terminals
                    .get_mut(&self.terminal_id)
                    .ok_or(TransportError::Closed)?;
                terminal
                    .inbox
                    .push(ack, size)
                    .map_err(|_| TransportError::Backpressure)?;
                Ok(())
            }
            (Some(target), ClientMessage::Data { payload, .. }) => {
                let device_matches = state.device.as_ref().is_some_and(|device| {
                    !device.closed && device.device_sid.as_deref() == Some(target.as_str())
                });
                if device_matches {
                    let outbound = ServerMessage::Data {
                        payload: payload.clone(),
                        server_ts: Some(now_secs),
                    };
                    let outbound_size = size.saturating_add(32);
                    let device = state.device.as_mut().ok_or(TransportError::Closed)?;
                    device
                        .inbox
                        .push(outbound, outbound_size)
                        .map_err(|_| TransportError::Backpressure)?;
                    Ok(())
                } else {
                    let error = ServerMessage::Error {
                        code: RelayErrorCode::DeviceOffline,
                        message: Some("device offline".to_owned()),
                        server_ts: Some(now_secs),
                    };
                    let terminal = state
                        .terminals
                        .get_mut(&self.terminal_id)
                        .ok_or(TransportError::Closed)?;
                    terminal
                        .inbox
                        .push(error, 128)
                        .map_err(|_| TransportError::Backpressure)?;
                    Ok(())
                }
            }
        }
    }

    fn recv(&mut self) -> Result<Option<ServerMessage>, TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        let mut state = self.broker.lock();
        let Some(terminal) = state.terminals.get_mut(&self.terminal_id) else {
            return Err(TransportError::Closed);
        };
        Ok(terminal.inbox.pop())
    }

    fn close(&mut self) {
        self.detach();
    }

    fn is_open(&self) -> bool {
        !self.closed
    }
}

impl Drop for LoopbackTerminalLink {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Loopback transport: local direct-connect semantics without public network.
pub struct LoopbackTransport {
    endpoint: EndpointUrl,
    broker: Arc<LoopbackBroker>,
}

impl LoopbackTransport {
    /// Creates a loopback transport bound to `http://127.0.0.1:<port>` or `http://[::1]:<port>`.
    pub fn new(host: LoopbackHost, port: u16) -> Result<Self, TransportError> {
        let limits = RemoteLimits::default();
        Self::new_with_limits(host, port, &limits)
    }

    /// Creates a loopback transport whose connection limiter is sized from `limits`.
    pub fn new_with_limits(
        host: LoopbackHost,
        port: u16,
        limits: &RemoteLimits,
    ) -> Result<Self, TransportError> {
        if port == 0 {
            return Err(TransportError::Security(
                crate::security::SecurityError::InvalidPort,
            ));
        }
        let raw = format!("http://{}:{port}", host.url_host());
        let endpoint = validate_endpoint_url(&raw)?;
        Self::from_endpoint_with_limits(endpoint, limits)
    }

    /// Creates a loopback transport from an already validated endpoint; rejects non-loopback URLs.
    pub fn from_endpoint(endpoint: EndpointUrl) -> Result<Self, TransportError> {
        let limits = RemoteLimits::default();
        Self::from_endpoint_with_limits(endpoint, &limits)
    }

    /// Creates a loopback transport from an endpoint with an explicit connection limit.
    pub fn from_endpoint_with_limits(
        endpoint: EndpointUrl,
        limits: &RemoteLimits,
    ) -> Result<Self, TransportError> {
        limits.validate()?;
        if !endpoint.origin().is_loopback() {
            return Err(TransportError::Security(
                crate::security::SecurityError::InvalidLoopbackHost,
            ));
        }
        if endpoint.origin().scheme() != "http" {
            return Err(TransportError::Security(
                crate::security::SecurityError::UnsupportedScheme,
            ));
        }
        let broker = Arc::new(LoopbackBroker::new(limits.max_connections)?);
        Ok(Self { endpoint, broker })
    }

    /// Opens a simulated terminal (mobile) link against the same in-memory broker.
    pub fn connect_terminal(
        &self,
        limits: &RemoteLimits,
    ) -> Result<Box<dyn RelayLink>, TransportError> {
        limits.validate()?;
        let permit = {
            let mut state = self.broker.lock();
            let permit = state
                .limiter
                .try_acquire()
                .map_err(|_| TransportError::ConnectionLimit)?;
            state.next_terminal_id += 1;
            let id = state.next_terminal_id;
            let terminal_sid = format!("terminal-{id}");
            let inbox =
                BackpressureQueue::new(limits.max_outbound_frames, limits.max_outbound_bytes)
                    .map_err(|_| TransportError::Backpressure)?;
            state.terminals.insert(
                id,
                TerminalSlot {
                    inbox,
                    terminal_sid: terminal_sid.clone(),
                    target_device_sid: None,
                    closed: false,
                },
            );
            (permit, id, terminal_sid)
        };
        let (permit, terminal_id, terminal_sid) = permit;
        Ok(Box::new(LoopbackTerminalLink {
            broker: Arc::clone(&self.broker),
            limits: limits.clone(),
            terminal_id,
            terminal_sid,
            permit: Some(permit),
            closed: false,
        }))
    }

    /// Number of connection slots currently held by live device/terminal links.
    pub fn active_connections(&self) -> usize {
        self.broker.lock().limiter.active()
    }
}

impl RelayTransport for LoopbackTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Loopback
    }

    fn endpoint(&self) -> &EndpointUrl {
        &self.endpoint
    }

    fn device_ws_url(&self) -> String {
        format!("{}{WS_PATH}", self.endpoint.websocket_url())
    }

    fn connect_device(&self, limits: &RemoteLimits) -> Result<Box<dyn RelayLink>, TransportError> {
        limits.validate()?;
        let permit = {
            let mut state = self.broker.lock();
            if state.device.is_some() {
                return Err(TransportError::DeviceConflict);
            }
            let permit = state.limiter.try_acquire().map_err(|err| match err {
                crate::security::SecurityError::ConnectionLimit => TransportError::ConnectionLimit,
                other => TransportError::Security(other),
            })?;
            let inbox =
                BackpressureQueue::new(limits.max_outbound_frames, limits.max_outbound_bytes)
                    .map_err(|_| TransportError::Backpressure)?;
            state.device = Some(DeviceSlot {
                inbox,
                device_sid: None,
                closed: false,
            });
            permit
        };
        Ok(Box::new(LoopbackDeviceLink {
            broker: Arc::clone(&self.broker),
            limits: limits.clone(),
            permit: Some(permit),
            closed: false,
        }))
    }
}

impl std::fmt::Debug for LoopbackTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopbackTransport")
            .field("endpoint", &self.endpoint.as_string())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::frame::{FrameError, RelayMeta, ServerMessage};
    use serde_json::json;

    fn limits() -> RemoteLimits {
        RemoteLimits::default()
    }

    fn transport() -> LoopbackTransport {
        LoopbackTransport::new(LoopbackHost::V4, 4311).unwrap()
    }

    fn auth(device_sid: &str) -> ClientMessage {
        ClientMessage::AuthInit {
            device_sid: device_sid.to_owned(),
            meta: Some(RelayMeta {
                name: Some("Desktop".to_owned()),
                platform: Some("windows".to_owned()),
                version: Some("4.2.0".to_owned()),
            }),
            client_ts: Some(1_700_000_000),
        }
    }

    fn transport_with_limits(lim: &RemoteLimits) -> LoopbackTransport {
        LoopbackTransport::new_with_limits(LoopbackHost::V4, 4311, lim).unwrap()
    }

    #[test]
    fn loopback_transport_endpoint_and_urls() {
        let t = transport();
        assert_eq!(t.kind(), TransportKind::Loopback);
        assert_eq!(t.endpoint().as_string(), "http://127.0.0.1:4311");
        assert_eq!(t.device_ws_url(), "ws://127.0.0.1:4311/api/v1/remote/ws2");
        assert_eq!(
            t.connect_url("AAAAAAAAAAAAAAAAAAAAAA"),
            "http://127.0.0.1:4311/remote#pair=AAAAAAAAAAAAAAAAAAAAAA"
        );
        assert!(t.connect_url("x").contains("#pair=x"));
        let v6 = LoopbackTransport::new(LoopbackHost::V6, 4312).unwrap();
        assert_eq!(v6.endpoint().as_string(), "http://[::1]:4312");
        assert_eq!(v6.device_ws_url(), "ws://[::1]:4312/api/v1/remote/ws2");
        assert!(LoopbackTransport::new(LoopbackHost::V4, 0).is_err());
        let remote = validate_endpoint_url("https://relay.example.com").unwrap();
        assert!(LoopbackTransport::from_endpoint(remote).is_err());
        assert!(LoopbackTransport::from_endpoint(
            validate_endpoint_url("http://127.0.0.1:4311").unwrap()
        )
        .is_ok());
    }

    #[test]
    fn auth_init_and_terminal_data_roundtrip() {
        let t = transport();
        let lim = limits();
        let mut device = t.connect_device(&lim).unwrap();
        let mut terminal = t.connect_terminal(&lim).unwrap();

        device.send(&auth("dev-1"), 100).unwrap();
        assert_eq!(
            device.recv().unwrap(),
            Some(ServerMessage::AuthAck {
                device_sid: "dev-1".to_owned(),
                terminal_sid: None,
                pair_status: PairStatus::Waiting,
                server_ts: Some(100),
            })
        );
        assert_eq!(device.recv().unwrap(), None);

        terminal.send(&auth("dev-1"), 101).unwrap();
        assert_eq!(
            terminal.recv().unwrap(),
            Some(ServerMessage::AuthAck {
                device_sid: "dev-1".to_owned(),
                terminal_sid: Some("terminal-1".to_owned()),
                pair_status: PairStatus::Matched,
                server_ts: Some(101),
            })
        );

        terminal
            .send(
                &ClientMessage::Data {
                    payload: json!({"witcode_type": "mobile-view-state-update"}),
                    client_ts: Some(102),
                },
                102,
            )
            .unwrap();
        assert_eq!(
            device.recv().unwrap(),
            Some(ServerMessage::Data {
                payload: json!({"witcode_type": "mobile-view-state-update"}),
                server_ts: Some(102),
            })
        );

        device
            .send(&ClientMessage::PairStatusQuery { client_ts: None }, 103)
            .unwrap();
        assert_eq!(
            device.recv().unwrap(),
            Some(ServerMessage::PairStatusAck {
                terminal_sid: Some("terminal-1".to_owned()),
                pair_status: PairStatus::Matched,
                server_ts: Some(103),
            })
        );

        device
            .send(
                &ClientMessage::Data {
                    payload: json!({"witcode_type": "bootstrap-response", "requestId": "r1"}),
                    client_ts: None,
                },
                104,
            )
            .unwrap();
        assert_eq!(
            terminal.recv().unwrap(),
            Some(ServerMessage::Data {
                payload: json!({"witcode_type": "bootstrap-response", "requestId": "r1"}),
                server_ts: Some(104),
            })
        );
    }

    #[test]
    fn terminal_connected_before_device_is_notified_when_device_arrives() {
        let t = transport();
        let lim = limits();
        let mut terminal = t.connect_terminal(&lim).unwrap();
        terminal.send(&auth("dev-9"), 10).unwrap();
        assert_eq!(
            terminal.recv().unwrap(),
            Some(ServerMessage::AuthAck {
                device_sid: "dev-9".to_owned(),
                terminal_sid: Some("terminal-1".to_owned()),
                pair_status: PairStatus::Waiting,
                server_ts: Some(10),
            })
        );

        // Data before the device is online yields DEVICE_OFFLINE.
        terminal
            .send(
                &ClientMessage::Data {
                    payload: json!({}),
                    client_ts: None,
                },
                11,
            )
            .unwrap();
        assert_eq!(
            terminal.recv().unwrap(),
            Some(ServerMessage::Error {
                code: RelayErrorCode::DeviceOffline,
                message: Some("device offline".to_owned()),
                server_ts: Some(11),
            })
        );

        let mut device = t.connect_device(&lim).unwrap();
        device.send(&auth("dev-9"), 12).unwrap();
        assert_eq!(
            device.recv().unwrap(),
            Some(ServerMessage::AuthAck {
                device_sid: "dev-9".to_owned(),
                terminal_sid: None,
                pair_status: PairStatus::Matched,
                server_ts: Some(12),
            })
        );
        // Terminal receives the matched notification.
        assert_eq!(
            terminal.recv().unwrap(),
            Some(ServerMessage::PairStatusAck {
                terminal_sid: Some("terminal-1".to_owned()),
                pair_status: PairStatus::Matched,
                server_ts: Some(12),
            })
        );
    }

    #[test]
    fn frames_require_auth_init_first_and_reject_duplicates() {
        let t = transport();
        let lim = limits();
        let mut device = t.connect_device(&lim).unwrap();
        assert_eq!(
            device
                .send(
                    &ClientMessage::Data {
                        payload: json!(1),
                        client_ts: None
                    },
                    1
                )
                .unwrap_err(),
            TransportError::NotAuthenticated
        );
        assert_eq!(
            device
                .send(&ClientMessage::PairStatusQuery { client_ts: None }, 1)
                .unwrap_err(),
            TransportError::NotAuthenticated
        );
        device.send(&auth("dev-1"), 2).unwrap();
        assert!(matches!(
            device.send(&auth("dev-1"), 3),
            Err(TransportError::ProtocolViolation(_))
        ));

        let mut terminal = t.connect_terminal(&lim).unwrap();
        assert_eq!(
            terminal
                .send(
                    &ClientMessage::Data {
                        payload: json!(1),
                        client_ts: None
                    },
                    1
                )
                .unwrap_err(),
            TransportError::NotAuthenticated
        );
        terminal.send(&auth("dev-1"), 4).unwrap();
        assert!(matches!(
            terminal.send(&auth("dev-1"), 5),
            Err(TransportError::ProtocolViolation(_))
        ));
    }

    #[test]
    fn frame_size_limit_is_enforced_on_send() {
        let t = transport();
        let mut lim = limits();
        lim.max_frame_bytes = 64;
        let mut device = t.connect_device(&lim).unwrap();
        // auth_init ~ 160 bytes exceeds the 64-byte limit.
        let err = device.send(&auth("dev-1"), 1).unwrap_err();
        assert!(matches!(
            err,
            TransportError::Frame(FrameError::FrameTooLarge { .. })
        ));
        drop(device);
        let small = RemoteLimits {
            max_frame_bytes: 512,
            ..RemoteLimits::default()
        };
        let mut device = t.connect_device(&small).unwrap();
        device.send(&auth("dev-1"), 1).unwrap();
        let err = device
            .send(
                &ClientMessage::Data {
                    payload: json!("x".repeat(2000)),
                    client_ts: None,
                },
                2,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            TransportError::Frame(FrameError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn connection_limit_and_device_conflict_are_enforced() {
        let lim = RemoteLimits {
            max_connections: 2,
            ..RemoteLimits::default()
        };
        let t = transport_with_limits(&lim);
        let device = t.connect_device(&lim).unwrap();
        assert_eq!(t.active_connections(), 1);
        // Second device link conflicts even with spare capacity.
        assert!(matches!(
            t.connect_device(&lim),
            Err(TransportError::DeviceConflict)
        ));
        let terminal = t.connect_terminal(&lim).unwrap();
        assert_eq!(t.active_connections(), 2);
        assert!(matches!(
            t.connect_terminal(&lim),
            Err(TransportError::ConnectionLimit)
        ));
        drop(terminal);
        assert_eq!(t.active_connections(), 1);
        drop(device);
        assert_eq!(t.active_connections(), 0);
        // After the device closes, a new device link can connect.
        let _device2 = t.connect_device(&lim).unwrap();
    }

    #[test]
    fn backpressure_limits_queued_outbound_frames() {
        let t = transport();
        let lim = RemoteLimits {
            max_outbound_frames: 2,
            ..RemoteLimits::default()
        };
        let mut device = t.connect_device(&lim).unwrap();
        let mut terminal = t.connect_terminal(&lim).unwrap();
        device.send(&auth("dev-1"), 1).unwrap();
        // device inbox now holds 1 auth_ack; drain it.
        assert!(device.recv().unwrap().is_some());
        terminal.send(&auth("dev-1"), 2).unwrap();
        // terminal inbox holds 1 auth_ack; drain it.
        assert!(terminal.recv().unwrap().is_some());

        // Device data fills the terminal inbox (max 2 frames).
        for i in 0..2 {
            device
                .send(
                    &ClientMessage::Data {
                        payload: json!({"i": i}),
                        client_ts: None,
                    },
                    3 + i,
                )
                .unwrap();
        }
        let err = device
            .send(
                &ClientMessage::Data {
                    payload: json!({}),
                    client_ts: None,
                },
                10,
            )
            .unwrap_err();
        assert_eq!(err, TransportError::Backpressure);
        // Draining frees capacity again.
        assert!(terminal.recv().unwrap().is_some());
        device
            .send(
                &ClientMessage::Data {
                    payload: json!({}),
                    client_ts: None,
                },
                11,
            )
            .unwrap();
    }

    #[test]
    fn close_and_drop_release_slots_and_make_recv_fail() {
        let t = transport();
        let lim = limits();
        let mut device = t.connect_device(&lim).unwrap();
        device.send(&auth("dev-1"), 1).unwrap();
        device.close();
        assert!(!device.is_open());
        assert_eq!(device.recv().unwrap_err(), TransportError::Closed);
        assert_eq!(
            device.send(&auth("dev-1"), 2).unwrap_err(),
            TransportError::Closed
        );
        assert_eq!(t.active_connections(), 0);

        let mut terminal = t.connect_terminal(&lim).unwrap();
        terminal.send(&auth("dev-1"), 3).unwrap();
        terminal.close();
        assert_eq!(terminal.recv().unwrap_err(), TransportError::Closed);
        assert_eq!(
            terminal.send(&auth("dev-1"), 4).unwrap_err(),
            TransportError::Closed
        );
        assert_eq!(t.active_connections(), 0);
        // Closed links stay closed even if dropped again.
        drop(device);
        drop(terminal);
    }

    #[test]
    fn safe_pairing_code_helper() {
        assert!(crate::relay::is_safe_pairing_code("AAAAAAAAAAAAAAAAAAAAAA"));
        assert!(!crate::relay::is_safe_pairing_code(""));
        assert!(!crate::relay::is_safe_pairing_code("abc#def"));
        assert!(!crate::relay::is_safe_pairing_code("abc?x=1"));
        assert!(!crate::relay::is_safe_pairing_code(&"a".repeat(65)));
    }
}
