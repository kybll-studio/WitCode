//! Native in-process port of upstream `broadcastService.ts` (the no-`parentPort`
//! local mode used by non-Electron / single-host deployments).
//!
//! - `send(message)`: validates `broadcastMessageSchema`, then emits `onMessage`
//!   to local subscribers (the RPC `listen("onMessage")` bridge).
//! - `acquireClaim` / `commitClaim` / `releaseClaim` / `tryClaim`: local opaque
//!   claims with the upstream reservation TTL (5000ms), retry hint (250ms),
//!   committed-claim semantics and `MAX_LOCAL_CLAIMS` pruning.
//!
//! Cross-window forwarding through Electron's `parentPort` is intentionally not
//! part of this native Host crate (no Electron main-process hub).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;
use witcode_rpc::Error;

use crate::error::ServiceResult;
use crate::wire::{json_integer, json_to_value};

const BROADCAST_CLAIM_RESERVATION_TTL_MS: i64 = 5_000;
const BROADCAST_CLAIM_RETRY_MS: i64 = 250;
const MAX_LOCAL_CLAIMS: usize = 1_024;

/// `BroadcastMessage` validated by `broadcastMessageSchema`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BroadcastMessage {
    pub channel: String,
    pub payload: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_window_id: Option<i64>,
}

/// `BroadcastClaimLease`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BroadcastClaimLease {
    pub key: String,
    pub token: String,
}

/// `BroadcastClaimAcquireResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum BroadcastClaimAcquireResult {
    Acquired {
        lease: BroadcastClaimLease,
    },
    Busy {
        #[serde(rename = "retryAfterMs")]
        retry_after_ms: i64,
    },
    Committed,
    Unavailable,
}

pub type BroadcastMessageListener = Arc<dyn Fn(BroadcastMessage) + Send + Sync>;
pub type BroadcastNowMsFn = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Options for [`BroadcastService`].
#[derive(Clone, Default)]
pub struct BroadcastServiceOptions {
    /// Injectable clock (defaults to `Date.now()` equivalent).
    pub now_ms: Option<BroadcastNowMsFn>,
}

impl BroadcastServiceOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_now_ms(mut self, now_ms: BroadcastNowMsFn) -> Self {
        self.now_ms = Some(now_ms);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalClaimStatus {
    Reserved,
    Committed,
}

#[derive(Debug, Clone)]
struct LocalClaimRecord {
    token: String,
    status: LocalClaimStatus,
    expires_at: Option<i64>,
}

#[derive(Default)]
struct LocalClaimTable {
    claims: HashMap<String, LocalClaimRecord>,
    order: VecDeque<String>,
}

impl LocalClaimTable {
    fn prune(&mut self, now: i64) {
        self.claims.retain(|_, claim| {
            !(claim.status == LocalClaimStatus::Reserved
                && claim.expires_at.is_some_and(|expires_at| expires_at <= now))
        });
        while self.claims.len() > MAX_LOCAL_CLAIMS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            // Only remove entries still present (released entries are already gone;
            // committed entries keep their original insertion-order slot).
            self.claims.remove(&oldest);
        }
        while self
            .order
            .front()
            .is_some_and(|key| !self.claims.contains_key(key))
        {
            self.order.pop_front();
        }
    }

    fn insert_new(&mut self, key: String, record: LocalClaimRecord) {
        if !self.claims.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        self.claims.insert(key, record);
    }

    fn remove(&mut self, key: &str) {
        self.claims.remove(key);
    }
}

/// Native (local, no parentPort) implementation of upstream `IBroadcastService`.
pub struct BroadcastService {
    listeners: Mutex<HashMap<u64, BroadcastMessageListener>>,
    next_listener_id: AtomicU64,
    claims: Mutex<LocalClaimTable>,
    now_ms: BroadcastNowMsFn,
}

impl BroadcastService {
    pub fn new(options: BroadcastServiceOptions) -> Self {
        Self {
            listeners: Mutex::new(HashMap::new()),
            next_listener_id: AtomicU64::new(1),
            claims: Mutex::new(LocalClaimTable::default()),
            now_ms: options
                .now_ms
                .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
        }
    }

    fn now(&self) -> i64 {
        (self.now_ms)()
    }

    /// Subscribes to `onMessage`; returns a subscription id.
    pub fn subscribe_messages(&self, listener: BroadcastMessageListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, listener);
        id
    }

    pub fn unsubscribe_messages(&self, id: u64) {
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id);
    }

    fn emit(&self, message: BroadcastMessage) {
        let listeners: Vec<BroadcastMessageListener> = self
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for listener in listeners {
            listener(message.clone());
        }
    }

    /// Validates `broadcastMessageSchema` and emits locally.
    pub fn send(&self, message: &Value) -> ServiceResult<()> {
        let validated = validate_broadcast_message(message)?;
        self.emit(validated);
        Ok(())
    }

    pub fn acquire_claim(&self, key: &str) -> BroadcastClaimAcquireResult {
        let normalized_key = key.trim();
        if normalized_key.is_empty() {
            return BroadcastClaimAcquireResult::Unavailable;
        }
        let now = self.now();
        let mut table = self
            .claims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.prune(now);
        if let Some(existing) = table.claims.get(normalized_key) {
            if existing.status == LocalClaimStatus::Committed {
                return BroadcastClaimAcquireResult::Committed;
            }
            let expires_at = existing.expires_at.unwrap_or(now);
            let retry_after_ms = (expires_at - now).clamp(0, BROADCAST_CLAIM_RETRY_MS);
            return BroadcastClaimAcquireResult::Busy { retry_after_ms };
        }
        let lease = BroadcastClaimLease {
            key: normalized_key.to_string(),
            token: format!("local-{}", Uuid::new_v4()),
        };
        table.insert_new(
            normalized_key.to_string(),
            LocalClaimRecord {
                token: lease.token.clone(),
                status: LocalClaimStatus::Reserved,
                expires_at: Some(now + BROADCAST_CLAIM_RESERVATION_TTL_MS),
            },
        );
        table.prune(now);
        BroadcastClaimAcquireResult::Acquired { lease }
    }

    pub fn commit_claim(&self, lease: &BroadcastClaimLease) {
        let now = self.now();
        let mut table = self
            .claims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.prune(now);
        if let Some(current) = table.claims.get_mut(&lease.key) {
            if current.status == LocalClaimStatus::Reserved && current.token == lease.token {
                current.status = LocalClaimStatus::Committed;
                current.expires_at = None;
            }
        }
    }

    pub fn release_claim(&self, lease: &BroadcastClaimLease) {
        let now = self.now();
        let mut table = self
            .claims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.prune(now);
        let matches = table.claims.get(&lease.key).is_some_and(|current| {
            current.status == LocalClaimStatus::Reserved && current.token == lease.token
        });
        if matches {
            table.remove(&lease.key);
        }
    }

    pub fn try_claim(&self, key: &str) -> bool {
        match self.acquire_claim(key) {
            BroadcastClaimAcquireResult::Acquired { lease } => {
                self.commit_claim(&lease);
                true
            }
            _ => false,
        }
    }
}

/// Validates a wire message object with the upstream `broadcastMessageSchema`
/// rules: trimmed non-empty `channel`, arbitrary `payload` (missing -> null),
/// optional integer `sourceWindowId`; unknown fields are stripped.
pub fn validate_broadcast_message(message: &Value) -> Result<BroadcastMessage, Error> {
    let object = message
        .as_object()
        .ok_or_else(|| Error::new("Invalid broadcast message: expected object"))?;
    let channel = match object.get("channel") {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(Error::new(
                    "Invalid broadcast message: channel must be non-empty",
                ));
            }
            trimmed.to_string()
        }
        _ => {
            return Err(Error::new(
                "Invalid broadcast message: channel must be a string",
            ))
        }
    };
    let payload = object.get("payload").cloned().unwrap_or(Value::Null);
    let source_window_id = match object.get("sourceWindowId") {
        None => None,
        Some(Value::Number(_)) => {
            match json_integer(object.get("sourceWindowId").unwrap_or(&Value::Null)) {
                Some(value) => Some(value),
                None => {
                    return Err(Error::new(
                        "Invalid broadcast message: sourceWindowId must be an integer",
                    ));
                }
            }
        }
        Some(_) => {
            return Err(Error::new(
                "Invalid broadcast message: sourceWindowId must be an integer",
            ));
        }
    };
    Ok(BroadcastMessage {
        channel,
        payload,
        source_window_id,
    })
}

/// Serializes a validated broadcast message into a wire `serde_json::Value`.
pub fn broadcast_message_to_json(message: &BroadcastMessage) -> Value {
    let mut object = Map::new();
    object.insert(
        "channel".to_string(),
        Value::String(message.channel.clone()),
    );
    object.insert("payload".to_string(), message.payload.clone());
    if let Some(source_window_id) = message.source_window_id {
        object.insert("sourceWindowId".to_string(), Value::from(source_window_id));
    }
    Value::Object(object)
}

/// Serializes a broadcast message into a wire `witcode_rpc::Value`.
pub fn broadcast_message_to_wire(message: &BroadcastMessage) -> witcode_rpc::Value {
    json_to_value(broadcast_message_to_json(message))
}
