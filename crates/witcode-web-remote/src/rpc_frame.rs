//! Pure logic for the Web remote control raw RPC fragmentation bridge (`rpc-frame`,
//! `rpc-frame-ack`, `bridge-degraded`).
//!
//! This module is a faithful Rust port of the upstream shared TypeScript reference
//! `ui/vendor/witcode/shared/src/web-remote-control-rpc-transport.ts` (wire constants,
//! strict schemas, outbound fragmentation encoder and the single-assembly inbound state
//! machine) plus the `crc32` / canonical base64 primitives from
//! the shared protocol-v4 `wire-binary.ts` module.
//!
//! It contains **no** network, Tauri, clock or `ServerHandle` dependencies:
//!
//! - All time-dependent behaviour takes an explicit `now_ms: u64` parameter so tests are
//!   deterministic and the host wiring owns the clock.
//! - Outbound encoding returns `rpc-frame` payload values (plus the updated physical/message
//!   sequence counters) instead of sending frames.
//! - Inbound assembly consumes decoded `serde_json::Value` payloads and returns a classified
//!   [`RpcAssemblyEvent`]; it never delivers bytes for a malformed/incomplete message.
//! - `rpc-frame-ack` payloads are validated by [`RpcTransportAck`] and tracked by
//!   [`RpcAckTracker`]; `bridge-degraded` payloads are constructed by
//!   [`BridgeDegradedPayload`] with only the contract reason enum and optional
//!   `seq` / `expectedSeq` — never internal error strings.
//!
//! # Physical envelope budget
//!
//! [`measure_rpc_relay_envelope_bytes`] mirrors the upstream
//! `measureWebRemoteControlRpcRelayEnvelopeBytes` exactly: it measures the compact UTF-8
//! JSON of `{"type":"data","payload":<payload>,"client_ts":9007199254740991,
//! "server_ts":9007199254740991}` (worst-case `Number.MAX_SAFE_INTEGER` timestamps for
//! both directions). That is an upper bound for the R1 loopback server's
//! `ServerMessage::Data` envelope (`{"type":"data","payload":...,"server_ts":<unix secs>}`,
//! at most 12 digits) and for the inbound `ClientMessage::Data` envelope (`client_ts`),
//! so frames produced by [`encode_rpc_transport_message`] always satisfy
//! `encode_server_message(..., budget)` for the same budget. The effective host budget is
//! `min(RemoteLimits.max_frame_bytes, MAX_PHYSICAL_FRAME_BYTES)` — see
//! [`RpcFrameLimits::for_remote_limits`] (default `512 KiB` from [`RemoteLimits::default`]).
//!
//! # Debug redaction
//!
//! `Debug` implementations never print raw `dataBase64`, decoded message bytes or checksum
//! payloads from complete events; error/Display strings only carry fixed upstream reason codes.

use std::collections::{HashMap, VecDeque};
use std::fmt;

use base64::Engine as _;
use serde::ser::SerializeStruct;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::security::RemoteLimits;

/// Contract maximum physical envelope size (1 MiB, `PROTOCOL_V4_LIMITS.maxFrameBytes`).
pub const MAX_PHYSICAL_FRAME_BYTES: usize = 1024 * 1024;
/// Contract maximum logical message size (16 MiB).
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Contract maximum fragments per logical message.
pub const MAX_FRAGMENTS: usize = 64;
/// Default assembly timeout in milliseconds (30 s).
pub const ASSEMBLY_TIMEOUT_MS: u64 = 30_000;
/// Maximum transport identifier length (`PROTOCOL_V4_LIMITS.transportEnvelopeIdMaxChars`).
pub const TRANSPORT_ID_MAX_CHARS: usize = 256;
/// JavaScript `Number.MAX_SAFE_INTEGER` (2^53 - 1); upper bound for every JSON integer field.
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Raw `rpc-frame` `witcode_type` value.
pub const RPC_FRAME_TYPE: &str = "rpc-frame";
/// Raw `rpc-frame-ack` `witcode_type` value.
pub const RPC_FRAME_ACK_TYPE: &str = "rpc-frame-ack";
/// `bridge-degraded` `witcode_type` value.
pub const BRIDGE_DEGRADED_TYPE: &str = "bridge-degraded";
/// CRC32 checksum algorithm name used on the wire.
pub const CRC32_ALGORITHM: &str = "crc32";

/// Contract-wide transport limits (`WEB_REMOTE_CONTROL_RPC_TRANSPORT_LIMITS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcTransportLimits {
    pub max_physical_frame_bytes: usize,
    pub max_message_bytes: usize,
    pub max_fragments: usize,
    pub assembly_timeout_ms: u64,
    pub transport_id_max_chars: usize,
}

/// Frozen contract limits.
pub const RPC_TRANSPORT_LIMITS: RpcTransportLimits = RpcTransportLimits {
    max_physical_frame_bytes: MAX_PHYSICAL_FRAME_BYTES,
    max_message_bytes: MAX_MESSAGE_BYTES,
    max_fragments: MAX_FRAGMENTS,
    assembly_timeout_ms: ASSEMBLY_TIMEOUT_MS,
    transport_id_max_chars: TRANSPORT_ID_MAX_CHARS,
};

/// Bare CRC-32 (IEEE 802.3, reflected polynomial `0xEDB88320`).
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc = CRC32_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// Lowercase 8-hex-digit CRC-32 (IEEE) matching `crc32WireBytes` in the shared TS code.
pub fn crc32_hex(bytes: &[u8]) -> String {
    format!("{:08x}", crc32(bytes))
}

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = make_crc32_table();

fn is_valid_transport_id(value: &str) -> bool {
    let allowed =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-');
    !value.is_empty() && value.len() <= TRANSPORT_ID_MAX_CHARS && value.bytes().all(allowed)
}

fn is_crc32_hex(value: &str) -> bool {
    value.len() == 8
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Parses a JSON number as a safe integer (`0..=MAX_SAFE_INTEGER`, or `1..=MAX_SAFE_INTEGER`
/// when `allow_zero` is false). JSON floats, negatives and out-of-range values are rejected.
fn parse_safe_integer(value: &Value, allow_zero: bool) -> Option<u64> {
    let raw = value.as_u64()?;
    if raw > MAX_SAFE_INTEGER {
        return None;
    }
    if !allow_zero && raw == 0 {
        return None;
    }
    Some(raw)
}

/// Canonical standard base64 decode (mirrors `isCanonicalBase64` + `decodeWireBase64`):
/// non-empty, 4..=`MAX_PHYSICAL_FRAME_BYTES` chars, standard alphabet with canonical
/// padding, canonical trailing bits (re-encode round-trip) and non-empty decoded bytes.
fn canonical_base64_decode(value: &str) -> Option<Vec<u8>> {
    if value.len() < 4 || value.len() > MAX_PHYSICAL_FRAME_BYTES {
        return None;
    }
    let engine = base64::engine::general_purpose::STANDARD;
    let decoded = engine.decode(value).ok()?;
    if decoded.is_empty() || engine.encode(&decoded) != value {
        return None;
    }
    Some(decoded)
}

fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn base64_length(decoded_bytes: usize) -> usize {
    4 * decoded_bytes.div_ceil(3)
}

fn bounded_positive_usize(
    value: Option<usize>,
    maximum: usize,
    error: RpcTransportError,
) -> Result<usize, RpcTransportError> {
    match value {
        None => Ok(maximum),
        Some(0) => Err(error),
        Some(resolved) => {
            if resolved as u64 > MAX_SAFE_INTEGER {
                return Err(error);
            }
            Ok(resolved.min(maximum))
        }
    }
}

fn bounded_positive_u64(
    value: Option<u64>,
    maximum: u64,
    error: RpcTransportError,
) -> Result<u64, RpcTransportError> {
    match value {
        None => Ok(maximum),
        Some(0) => Err(error),
        Some(resolved) => {
            if resolved > MAX_SAFE_INTEGER {
                return Err(error);
            }
            Ok(resolved.min(maximum))
        }
    }
}

/// Encoding / configuration error with fixed upstream reason codes (never carries payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RpcTransportError {
    InvalidIdentity,
    InvalidPhysicalSeq,
    InvalidMessageSeq,
    InvalidPhysicalLimit,
    InvalidMessageLimit,
    InvalidFragmentLimit,
    InvalidTimeout,
    EmptyMessage,
    MessageTooLarge,
    SequenceOverflow,
    EnvelopeTooLarge,
    FragmentLimitExceeded,
    InternalEnvelopeError,
    InvalidMetadata,
    InvalidJson,
    InvalidEnvelope,
}

impl RpcTransportError {
    /// Upstream `reasonCode` string for this error.
    pub fn reason_code(self) -> &'static str {
        match self {
            Self::InvalidIdentity => "remote.rpcFrame.invalidIdentity",
            Self::InvalidPhysicalSeq => "remote.rpcFrame.invalidPhysicalSeq",
            Self::InvalidMessageSeq => "remote.rpcFrame.invalidMessageSeq",
            Self::InvalidPhysicalLimit => "remote.rpcFrame.invalidPhysicalLimit",
            Self::InvalidMessageLimit => "remote.rpcFrame.invalidMessageLimit",
            Self::InvalidFragmentLimit => "remote.rpcFrame.invalidFragmentLimit",
            Self::InvalidTimeout => "remote.rpcFrame.invalidTimeout",
            Self::EmptyMessage => "remote.rpcFrame.emptyMessage",
            Self::MessageTooLarge => "remote.rpcFrame.messageTooLarge",
            Self::SequenceOverflow => "remote.rpcFrame.sequenceOverflow",
            Self::EnvelopeTooLarge => "remote.rpcFrame.envelopeTooLarge",
            Self::FragmentLimitExceeded => "remote.rpcFrame.fragmentLimitExceeded",
            Self::InternalEnvelopeError => "remote.rpcFrame.internalEnvelopeError",
            Self::InvalidMetadata => "remote.rpcFrame.invalidMetadata",
            Self::InvalidJson => "remote.rpcFrame.invalidJson",
            Self::InvalidEnvelope => "remote.rpcFrame.invalidEnvelope",
        }
    }
}

impl fmt::Display for RpcTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason_code())
    }
}

impl std::error::Error for RpcTransportError {}

/// Typed reason codes carried by [`RpcTransportFault`] (upstream `reasonCode` values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RpcTransportFaultReason {
    InvalidPayload,
    IdentityMismatch,
    InvalidBase64,
    InvalidMetadata,
    MessageTooLarge,
    FragmentLimitExceeded,
    EnvelopeTooLarge,
    ConflictingDuplicate,
    PhysicalSequenceExhausted,
    MessageSequenceExhausted,
    PhysicalGap,
    MessageGap,
    FragmentGap,
    MetadataMismatch,
    ChecksumMismatch,
    LengthMismatch,
    AssemblyTimeout,
    FutureAck,
    InvalidPhysicalLimit,
    InvalidJson,
    InvalidEnvelope,
}

impl RpcTransportFaultReason {
    /// Upstream `reasonCode` string.
    pub fn reason_code(self) -> &'static str {
        match self {
            Self::InvalidPayload => "remote.rpcFrame.invalidPayload",
            Self::IdentityMismatch => "remote.rpcFrame.identityMismatch",
            Self::InvalidBase64 => "remote.rpcFrame.invalidBase64",
            Self::InvalidMetadata => "remote.rpcFrame.invalidMetadata",
            Self::MessageTooLarge => "remote.rpcFrame.messageTooLarge",
            Self::FragmentLimitExceeded => "remote.rpcFrame.fragmentLimitExceeded",
            Self::EnvelopeTooLarge => "remote.rpcFrame.envelopeTooLarge",
            Self::ConflictingDuplicate => "remote.rpcFrame.conflictingDuplicate",
            Self::PhysicalSequenceExhausted => "remote.rpcFrame.physicalSequenceExhausted",
            Self::MessageSequenceExhausted => "remote.rpcFrame.messageSequenceExhausted",
            Self::PhysicalGap => "remote.rpcFrame.physicalGap",
            Self::MessageGap => "remote.rpcFrame.messageGap",
            Self::FragmentGap => "remote.rpcFrame.fragmentGap",
            Self::MetadataMismatch => "remote.rpcFrame.metadataMismatch",
            Self::ChecksumMismatch => "remote.rpcFrame.checksumMismatch",
            Self::LengthMismatch => "remote.rpcFrame.lengthMismatch",
            Self::AssemblyTimeout => "remote.rpcFrame.assemblyTimeout",
            Self::FutureAck => "remote.rpcFrame.futureAck",
            Self::InvalidPhysicalLimit => "remote.rpcFrame.invalidPhysicalLimit",
            Self::InvalidJson => "remote.rpcFrame.invalidJson",
            Self::InvalidEnvelope => "remote.rpcFrame.invalidEnvelope",
        }
    }

    /// Whether a fault with this reason is terminal (tears down the bridge). Only
    /// [`Self::IdentityMismatch`] is non-terminal: foreign-bridge frames are dropped without
    /// touching the owning assembly.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::IdentityMismatch)
    }
}

/// Fault classification returned by the assembler / envelope parser / ACK tracker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcTransportFault {
    pub reason_code: RpcTransportFaultReason,
    pub terminal: bool,
    pub seq: Option<u64>,
    pub message_seq: Option<u64>,
    pub expected_seq: Option<u64>,
    pub expected_message_seq: Option<u64>,
}

impl RpcTransportFault {
    /// Whether the caller must destroy the bridge (`bridge-degraded`).
    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// Whether this is a non-terminal foreign-identity drop.
    pub fn is_foreign_identity(&self) -> bool {
        self.reason_code == RpcTransportFaultReason::IdentityMismatch && !self.terminal
    }
}

/// Validated transport identity (`bridgeSessionId` + optional `bridgeGeneration` / `recoveryId`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RpcTransportIdentity {
    bridge_session_id: String,
    bridge_generation: Option<u64>,
    recovery_id: Option<String>,
}

impl RpcTransportIdentity {
    /// Builds a validated identity.
    pub fn new(
        bridge_session_id: &str,
        bridge_generation: Option<u64>,
        recovery_id: Option<&str>,
    ) -> Result<Self, RpcTransportError> {
        if !is_valid_transport_id(bridge_session_id) {
            return Err(RpcTransportError::InvalidIdentity);
        }
        if let Some(generation) = bridge_generation {
            if generation > MAX_SAFE_INTEGER {
                return Err(RpcTransportError::InvalidIdentity);
            }
        }
        if let Some(recovery_id) = recovery_id {
            if !is_valid_transport_id(recovery_id) {
                return Err(RpcTransportError::InvalidIdentity);
            }
        }
        Ok(Self {
            bridge_session_id: bridge_session_id.to_owned(),
            bridge_generation,
            recovery_id: recovery_id.map(str::to_owned),
        })
    }

    /// Strictly parses an identity-only object (unknown keys rejected).
    pub fn from_value(value: &Value) -> Result<Self, RpcTransportError> {
        let map = value
            .as_object()
            .ok_or(RpcTransportError::InvalidIdentity)?;
        if map.keys().any(|key| {
            !matches!(
                key.as_str(),
                "bridgeSessionId" | "bridgeGeneration" | "recoveryId"
            )
        }) {
            return Err(RpcTransportError::InvalidIdentity);
        }
        Self::parse_map(map)
    }

    fn parse_map(map: &Map<String, Value>) -> Result<Self, RpcTransportError> {
        let session_id = map
            .get("bridgeSessionId")
            .and_then(Value::as_str)
            .ok_or(RpcTransportError::InvalidIdentity)?;
        if !is_valid_transport_id(session_id) {
            return Err(RpcTransportError::InvalidIdentity);
        }
        let generation = match map.get("bridgeGeneration") {
            None => None,
            Some(value) => {
                Some(parse_safe_integer(value, true).ok_or(RpcTransportError::InvalidIdentity)?)
            }
        };
        let recovery_id = match map.get("recoveryId") {
            None => None,
            Some(value) => {
                let recovery = value.as_str().ok_or(RpcTransportError::InvalidIdentity)?;
                if !is_valid_transport_id(recovery) {
                    return Err(RpcTransportError::InvalidIdentity);
                }
                Some(recovery.to_owned())
            }
        };
        Ok(Self {
            bridge_session_id: session_id.to_owned(),
            bridge_generation: generation,
            recovery_id,
        })
    }

    pub fn bridge_session_id(&self) -> &str {
        &self.bridge_session_id
    }

    pub fn bridge_generation(&self) -> Option<u64> {
        self.bridge_generation
    }

    pub fn recovery_id(&self) -> Option<&str> {
        self.recovery_id.as_deref()
    }

    fn insert_fields(&self, map: &mut Map<String, Value>) {
        map.insert(
            "bridgeSessionId".to_owned(),
            Value::String(self.bridge_session_id.clone()),
        );
        if let Some(generation) = self.bridge_generation {
            map.insert("bridgeGeneration".to_owned(), Value::from(generation));
        }
        if let Some(recovery_id) = &self.recovery_id {
            map.insert("recoveryId".to_owned(), Value::String(recovery_id.clone()));
        }
    }

    /// JSON value with only the identity fields (`bridgeSessionId`, optional generation/recovery).
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        self.insert_fields(&mut map);
        Value::Object(map)
    }
}

/// Validated CRC32 checksum (`{"algorithm":"crc32","value":"<8 lowercase hex>"}`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RpcTransportChecksum {
    value: String,
}

impl RpcTransportChecksum {
    /// Computes the IEEE CRC-32 checksum of `bytes`.
    pub fn for_bytes(bytes: &[u8]) -> Self {
        Self {
            value: crc32_hex(bytes),
        }
    }

    /// Strictly parses `{"algorithm":"crc32","value":"<8 lowercase hex>"}`.
    pub fn parse(value: &Value) -> Result<Self, RpcTransportError> {
        let map = value
            .as_object()
            .ok_or(RpcTransportError::InvalidMetadata)?;
        if map.len() != 2
            || map
                .keys()
                .any(|key| !matches!(key.as_str(), "algorithm" | "value"))
        {
            return Err(RpcTransportError::InvalidMetadata);
        }
        if map.get("algorithm").and_then(Value::as_str) != Some(CRC32_ALGORITHM) {
            return Err(RpcTransportError::InvalidMetadata);
        }
        let checksum = map
            .get("value")
            .and_then(Value::as_str)
            .ok_or(RpcTransportError::InvalidMetadata)?;
        if !is_crc32_hex(checksum) {
            return Err(RpcTransportError::InvalidMetadata);
        }
        Ok(Self {
            value: checksum.to_owned(),
        })
    }

    /// Lowercase 8-hex-digit value.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Wire JSON shape.
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "algorithm".to_owned(),
            Value::String(CRC32_ALGORITHM.to_owned()),
        );
        map.insert("value".to_owned(), Value::String(self.value.clone()));
        Value::Object(map)
    }
}

/// Parsed / constructed `rpc-frame` payload.
#[derive(Clone, PartialEq, Eq)]
pub struct RpcTransportFrame {
    identity: RpcTransportIdentity,
    seq: u64,
    message_seq: u64,
    fragment_index: u64,
    fragment_count: u64,
    message_bytes: u64,
    checksum: RpcTransportChecksum,
    data_base64: String,
}

impl fmt::Debug for RpcTransportFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcTransportFrame")
            .field("identity", &self.identity)
            .field("seq", &self.seq)
            .field("message_seq", &self.message_seq)
            .field("fragment_index", &self.fragment_index)
            .field("fragment_count", &self.fragment_count)
            .field("message_bytes", &self.message_bytes)
            .field("checksum", &self.checksum)
            .field(
                "data_base64",
                &format!("<redacted {} chars>", self.data_base64.len()),
            )
            .finish()
    }
}

impl RpcTransportFrame {
    const ALLOWED_KEYS: &'static [&'static str] = &[
        "witcode_type",
        "bridgeSessionId",
        "bridgeGeneration",
        "recoveryId",
        "seq",
        "messageSeq",
        "fragmentIndex",
        "fragmentCount",
        "messageBytes",
        "checksum",
        "dataBase64",
    ];

    /// Strict schema parse (`webRemoteControlRpcTransportFrameSchema`): unknown keys,
    /// wrong types, out-of-range / fractional numbers, non-canonical base64 and
    /// `fragmentIndex >= fragmentCount` / `fragmentCount > messageBytes` are rejected.
    pub fn parse(value: &Value) -> Result<Self, RpcTransportError> {
        let map = value
            .as_object()
            .ok_or(RpcTransportError::InvalidMetadata)?;
        if map
            .keys()
            .any(|key| !Self::ALLOWED_KEYS.contains(&key.as_str()))
        {
            return Err(RpcTransportError::InvalidMetadata);
        }
        if map.get("witcode_type").and_then(Value::as_str) != Some(RPC_FRAME_TYPE) {
            return Err(RpcTransportError::InvalidMetadata);
        }
        let identity =
            RpcTransportIdentity::parse_map(map).map_err(|_| RpcTransportError::InvalidMetadata)?;
        let seq = parse_safe_integer(
            map.get("seq").ok_or(RpcTransportError::InvalidMetadata)?,
            false,
        )
        .ok_or(RpcTransportError::InvalidMetadata)?;
        let message_seq = parse_safe_integer(
            map.get("messageSeq")
                .ok_or(RpcTransportError::InvalidMetadata)?,
            false,
        )
        .ok_or(RpcTransportError::InvalidMetadata)?;
        let fragment_index = parse_safe_integer(
            map.get("fragmentIndex")
                .ok_or(RpcTransportError::InvalidMetadata)?,
            true,
        )
        .filter(|index| *index < MAX_FRAGMENTS as u64)
        .ok_or(RpcTransportError::InvalidMetadata)?;
        let fragment_count = parse_safe_integer(
            map.get("fragmentCount")
                .ok_or(RpcTransportError::InvalidMetadata)?,
            false,
        )
        .filter(|count| *count <= MAX_FRAGMENTS as u64)
        .ok_or(RpcTransportError::InvalidMetadata)?;
        let message_bytes = parse_safe_integer(
            map.get("messageBytes")
                .ok_or(RpcTransportError::InvalidMetadata)?,
            false,
        )
        .filter(|bytes| *bytes <= MAX_MESSAGE_BYTES as u64)
        .ok_or(RpcTransportError::InvalidMetadata)?;
        if fragment_index >= fragment_count || fragment_count > message_bytes {
            return Err(RpcTransportError::InvalidMetadata);
        }
        let checksum = RpcTransportChecksum::parse(
            map.get("checksum")
                .ok_or(RpcTransportError::InvalidMetadata)?,
        )?;
        let data_base64 = map
            .get("dataBase64")
            .and_then(Value::as_str)
            .ok_or(RpcTransportError::InvalidMetadata)?;
        if canonical_base64_decode(data_base64).is_none() {
            return Err(RpcTransportError::InvalidMetadata);
        }
        Ok(Self {
            identity,
            seq,
            message_seq,
            fragment_index,
            fragment_count,
            message_bytes,
            checksum,
            data_base64: data_base64.to_owned(),
        })
    }

    pub fn identity(&self) -> &RpcTransportIdentity {
        &self.identity
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn message_seq(&self) -> u64 {
        self.message_seq
    }

    pub fn fragment_index(&self) -> u64 {
        self.fragment_index
    }

    pub fn fragment_count(&self) -> u64 {
        self.fragment_count
    }

    pub fn message_bytes(&self) -> u64 {
        self.message_bytes
    }

    pub fn checksum(&self) -> &RpcTransportChecksum {
        &self.checksum
    }

    pub fn data_base64(&self) -> &str {
        &self.data_base64
    }

    /// Wire JSON shape of the `rpc-frame` payload.
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "witcode_type".to_owned(),
            Value::String(RPC_FRAME_TYPE.to_owned()),
        );
        self.identity.insert_fields(&mut map);
        map.insert("seq".to_owned(), Value::from(self.seq));
        map.insert("messageSeq".to_owned(), Value::from(self.message_seq));
        map.insert("fragmentIndex".to_owned(), Value::from(self.fragment_index));
        map.insert("fragmentCount".to_owned(), Value::from(self.fragment_count));
        map.insert("messageBytes".to_owned(), Value::from(self.message_bytes));
        map.insert("checksum".to_owned(), self.checksum.to_value());
        map.insert(
            "dataBase64".to_owned(),
            Value::String(self.data_base64.clone()),
        );
        Value::Object(map)
    }
}

/// Parsed / constructed `rpc-frame-ack` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcTransportAck {
    identity: RpcTransportIdentity,
    ack_message_seq: u64,
}

impl RpcTransportAck {
    const ALLOWED_KEYS: &'static [&'static str] = &[
        "witcode_type",
        "bridgeSessionId",
        "bridgeGeneration",
        "recoveryId",
        "ackMessageSeq",
    ];

    /// Builds an ACK payload for a validated identity.
    pub fn new(
        identity: RpcTransportIdentity,
        ack_message_seq: u64,
    ) -> Result<Self, RpcTransportError> {
        if !(1..=MAX_SAFE_INTEGER).contains(&ack_message_seq) {
            return Err(RpcTransportError::InvalidMessageSeq);
        }
        Ok(Self {
            identity,
            ack_message_seq,
        })
    }

    /// Strict schema parse (`webRemoteControlRpcTransportAckSchema`).
    pub fn parse(value: &Value) -> Result<Self, RpcTransportError> {
        let map = value
            .as_object()
            .ok_or(RpcTransportError::InvalidMetadata)?;
        if map
            .keys()
            .any(|key| !Self::ALLOWED_KEYS.contains(&key.as_str()))
        {
            return Err(RpcTransportError::InvalidMetadata);
        }
        if map.get("witcode_type").and_then(Value::as_str) != Some(RPC_FRAME_ACK_TYPE) {
            return Err(RpcTransportError::InvalidMetadata);
        }
        let identity =
            RpcTransportIdentity::parse_map(map).map_err(|_| RpcTransportError::InvalidMetadata)?;
        let ack_message_seq = parse_safe_integer(
            map.get("ackMessageSeq")
                .ok_or(RpcTransportError::InvalidMetadata)?,
            false,
        )
        .ok_or(RpcTransportError::InvalidMetadata)?;
        Ok(Self {
            identity,
            ack_message_seq,
        })
    }

    pub fn identity(&self) -> &RpcTransportIdentity {
        &self.identity
    }

    pub fn ack_message_seq(&self) -> u64 {
        self.ack_message_seq
    }

    /// Wire JSON shape of the `rpc-frame-ack` payload.
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "witcode_type".to_owned(),
            Value::String(RPC_FRAME_ACK_TYPE.to_owned()),
        );
        self.identity.insert_fields(&mut map);
        map.insert(
            "ackMessageSeq".to_owned(),
            Value::from(self.ack_message_seq),
        );
        Value::Object(map)
    }
}

/// Union of raw RPC transport payloads (`rpc-frame` | `rpc-frame-ack`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcTransportPayload {
    Frame(RpcTransportFrame),
    Ack(RpcTransportAck),
}

impl RpcTransportPayload {
    /// Strictly parses a payload union (`parseWebRemoteControlRpcTransportPayload`).
    pub fn parse(value: &Value) -> Result<Self, RpcTransportError> {
        match value
            .as_object()
            .and_then(|map| map.get("witcode_type"))
            .and_then(Value::as_str)
        {
            Some(RPC_FRAME_TYPE) => RpcTransportFrame::parse(value).map(Self::Frame),
            Some(RPC_FRAME_ACK_TYPE) => RpcTransportAck::parse(value).map(Self::Ack),
            _ => Err(RpcTransportError::InvalidMetadata),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Frame(frame) => frame.to_value(),
            Self::Ack(ack) => ack.to_value(),
        }
    }
}

/// Bounded physical/logical limits for encoding and assembly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcFrameLimits {
    pub max_physical_frame_bytes: usize,
    pub max_message_bytes: usize,
    pub max_fragments: usize,
}

impl RpcFrameLimits {
    /// Contract maxima (1 MiB / 16 MiB / 64).
    pub const CONTRACT_MAX: Self = Self {
        max_physical_frame_bytes: MAX_PHYSICAL_FRAME_BYTES,
        max_message_bytes: MAX_MESSAGE_BYTES,
        max_fragments: MAX_FRAGMENTS,
    };

    /// Mirrors upstream `boundedPositive`: `None` means the contract maximum, `Some(0)` is
    /// rejected and larger values are clamped to the contract maximum.
    pub fn bounded(
        max_physical_frame_bytes: Option<usize>,
        max_message_bytes: Option<usize>,
        max_fragments: Option<usize>,
    ) -> Result<Self, RpcTransportError> {
        Ok(Self {
            max_physical_frame_bytes: bounded_positive_usize(
                max_physical_frame_bytes,
                MAX_PHYSICAL_FRAME_BYTES,
                RpcTransportError::InvalidPhysicalLimit,
            )?,
            max_message_bytes: bounded_positive_usize(
                max_message_bytes,
                MAX_MESSAGE_BYTES,
                RpcTransportError::InvalidMessageLimit,
            )?,
            max_fragments: bounded_positive_usize(
                max_fragments,
                MAX_FRAGMENTS,
                RpcTransportError::InvalidFragmentLimit,
            )?,
        })
    }

    /// Host budget derived from the R1 `RemoteLimits`: physical frame budget is
    /// `min(limits.max_frame_bytes, 1 MiB)`, logical limits stay at contract maxima.
    pub fn for_remote_limits(limits: &RemoteLimits) -> Result<Self, RpcTransportError> {
        let physical = limits.max_frame_bytes.min(MAX_PHYSICAL_FRAME_BYTES);
        Self::bounded(Some(physical), None, None)
    }
}

impl Default for RpcFrameLimits {
    fn default() -> Self {
        Self::CONTRACT_MAX
    }
}

/// Measures the worst-case contract envelope UTF-8 byte length of `payload`, matching
/// `measureWebRemoteControlRpcRelayEnvelopeBytes(payload)` with default timestamps:
/// `{"type":"data","payload":<payload>,"client_ts":MAX_SAFE_INTEGER,"server_ts":MAX_SAFE_INTEGER}`.
pub fn measure_rpc_relay_envelope_bytes(payload: &Value) -> usize {
    struct EnvelopeRef<'a> {
        payload: &'a Value,
    }

    impl Serialize for EnvelopeRef<'_> {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut state = serializer.serialize_struct("RelayEnvelope", 4)?;
            state.serialize_field("type", "data")?;
            state.serialize_field("payload", self.payload)?;
            state.serialize_field("client_ts", &MAX_SAFE_INTEGER)?;
            state.serialize_field("server_ts", &MAX_SAFE_INTEGER)?;
            state.end()
        }
    }

    serde_json::to_vec(&EnvelopeRef { payload }).map_or(usize::MAX, |bytes| bytes.len())
}

/// Options for [`encode_rpc_transport_message`] (upstream
/// `EncodeWebRemoteControlRpcTransportMessageOptions`).
#[derive(Clone, Debug)]
pub struct RpcEncodeOptions {
    pub identity: RpcTransportIdentity,
    pub first_physical_seq: u64,
    pub message_seq: u64,
    pub max_physical_frame_bytes: Option<usize>,
    pub max_message_bytes: Option<usize>,
    pub max_fragments: Option<usize>,
}

impl RpcEncodeOptions {
    pub fn new(identity: RpcTransportIdentity, first_physical_seq: u64, message_seq: u64) -> Self {
        Self {
            identity,
            first_physical_seq,
            message_seq,
            max_physical_frame_bytes: None,
            max_message_bytes: None,
            max_fragments: None,
        }
    }

    pub fn with_limits(mut self, limits: RpcFrameLimits) -> Self {
        self.max_physical_frame_bytes = Some(limits.max_physical_frame_bytes);
        self.max_message_bytes = Some(limits.max_message_bytes);
        self.max_fragments = Some(limits.max_fragments);
        self
    }
}

/// Immutable encoded batch for one logical message (1..=N `rpc-frame` payloads).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcEncodedMessage {
    frames: Vec<RpcTransportFrame>,
    message_seq: u64,
    next_physical_seq: u64,
    next_message_seq: u64,
}

impl RpcEncodedMessage {
    /// Fragments in send order (fragment index `0..fragment_count`).
    pub fn frames(&self) -> &[RpcTransportFrame] {
        &self.frames
    }

    /// Number of fragments (`1..=max_fragments`).
    pub fn fragment_count(&self) -> usize {
        self.frames.len()
    }

    /// Logical message sequence number carried by every fragment.
    pub fn message_seq(&self) -> u64 {
        self.message_seq
    }

    /// Next physical `seq` for a following message (last `seq + 1`; may exceed
    /// `MAX_SAFE_INTEGER` after a message ending at the maximum, which the next encode rejects).
    pub fn next_physical_seq(&self) -> u64 {
        self.next_physical_seq
    }

    /// Next logical `messageSeq` for a following message.
    pub fn next_message_seq(&self) -> u64 {
        self.next_message_seq
    }

    /// Last physical `seq` used by this batch.
    pub fn last_physical_seq(&self) -> Option<u64> {
        self.frames.last().map(RpcTransportFrame::seq)
    }

    /// JSON payload values ready for `ServerHandle::send_data`.
    pub fn payloads(&self) -> Vec<Value> {
        self.frames
            .iter()
            .map(RpcTransportFrame::to_value)
            .collect()
    }

    /// Consumes the batch and returns JSON payload values ready for `ServerHandle::send_data`.
    pub fn into_payloads(self) -> Vec<Value> {
        self.frames
            .iter()
            .map(RpcTransportFrame::to_value)
            .collect()
    }
}

fn decoded_budget(
    identity: &RpcTransportIdentity,
    end_seq: u64,
    message_seq: u64,
    fragment_count: u64,
    message_bytes: u64,
    checksum: &RpcTransportChecksum,
    max_physical_frame_bytes: usize,
) -> usize {
    // Measurement shell with an empty `dataBase64`; exact outer size adds base64Length(n).
    let shell = RpcTransportFrame {
        identity: identity.clone(),
        seq: end_seq,
        message_seq,
        fragment_index: fragment_count - 1,
        fragment_count,
        message_bytes,
        checksum: checksum.clone(),
        data_base64: String::new(),
    };
    let fixed_bytes = measure_rpc_relay_envelope_bytes(&shell.to_value());
    let mut low = 0usize;
    let mut high = message_bytes as usize;
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fixed_bytes.saturating_add(base64_length(middle)) <= max_physical_frame_bytes {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    low
}

/// Fragments raw Channel bytes into 1..=N `rpc-frame` payloads
/// (`encodeWebRemoteControlRpcTransportMessage`). Every fragment's worst-case physical
/// envelope is `<= min(max_physical_frame_bytes, 1 MiB)`.
pub fn encode_rpc_transport_message(
    bytes: &[u8],
    options: &RpcEncodeOptions,
) -> Result<RpcEncodedMessage, RpcTransportError> {
    if !(1..=MAX_SAFE_INTEGER).contains(&options.first_physical_seq) {
        return Err(RpcTransportError::InvalidPhysicalSeq);
    }
    if !(1..=MAX_SAFE_INTEGER).contains(&options.message_seq) {
        return Err(RpcTransportError::InvalidMessageSeq);
    }
    let limits = RpcFrameLimits::bounded(
        options.max_physical_frame_bytes,
        options.max_message_bytes,
        options.max_fragments,
    )?;
    if bytes.is_empty() {
        return Err(RpcTransportError::EmptyMessage);
    }
    if bytes.len() > limits.max_message_bytes {
        return Err(RpcTransportError::MessageTooLarge);
    }
    let message_bytes =
        u64::try_from(bytes.len()).map_err(|_| RpcTransportError::MessageTooLarge)?;
    let checksum = RpcTransportChecksum::for_bytes(bytes);
    let max_fragments = limits.max_fragments as u64;

    let mut fragment_count = 1u64;
    let mut budget;
    loop {
        let end_seq = options
            .first_physical_seq
            .checked_add(fragment_count - 1)
            .filter(|seq| *seq <= MAX_SAFE_INTEGER)
            .ok_or(RpcTransportError::SequenceOverflow)?;
        budget = decoded_budget(
            &options.identity,
            end_seq,
            options.message_seq,
            fragment_count,
            message_bytes,
            &checksum,
            limits.max_physical_frame_bytes,
        );
        if budget < 1 {
            return Err(RpcTransportError::EnvelopeTooLarge);
        }
        let required = message_bytes.div_ceil(budget as u64);
        if required > max_fragments {
            return Err(RpcTransportError::FragmentLimitExceeded);
        }
        if required <= fragment_count {
            break;
        }
        fragment_count = required;
    }

    let mut frames = Vec::with_capacity(fragment_count as usize);
    for index in 0..fragment_count {
        let start = index as usize * budget;
        let end = (start + budget).min(bytes.len());
        let frame = RpcTransportFrame {
            identity: options.identity.clone(),
            seq: options.first_physical_seq + index,
            message_seq: options.message_seq,
            fragment_index: index,
            fragment_count,
            message_bytes,
            checksum: checksum.clone(),
            data_base64: encode_base64(&bytes[start..end]),
        };
        let value = frame.to_value();
        if measure_rpc_relay_envelope_bytes(&value) > limits.max_physical_frame_bytes
            || RpcTransportFrame::parse(&value).is_err()
        {
            return Err(RpcTransportError::InternalEnvelopeError);
        }
        frames.push(frame);
    }
    let last_seq = frames
        .last()
        .map(RpcTransportFrame::seq)
        .ok_or(RpcTransportError::InternalEnvelopeError)?;
    Ok(RpcEncodedMessage {
        frames,
        message_seq: options.message_seq,
        next_physical_seq: last_seq + 1,
        next_message_seq: options.message_seq + 1,
    })
}

/// Stateful outbound encoder that assigns sequential physical `seq` / logical `messageSeq`
/// values starting from `1` (or custom initial counters) across successive messages.
#[derive(Clone, Debug)]
pub struct RpcOutboundEncoder {
    identity: RpcTransportIdentity,
    limits: RpcFrameLimits,
    next_physical_seq: u64,
    next_message_seq: u64,
}

impl RpcOutboundEncoder {
    /// Creates an encoder starting at `seq = 1`, `messageSeq = 1`.
    pub fn new(
        identity: RpcTransportIdentity,
        limits: RpcFrameLimits,
    ) -> Result<Self, RpcTransportError> {
        Self::with_initial_sequences(identity, limits, 1, 1)
    }

    /// Creates an encoder with explicit positive safe initial counters.
    pub fn with_initial_sequences(
        identity: RpcTransportIdentity,
        limits: RpcFrameLimits,
        next_physical_seq: u64,
        next_message_seq: u64,
    ) -> Result<Self, RpcTransportError> {
        if !(1..=MAX_SAFE_INTEGER).contains(&next_physical_seq) {
            return Err(RpcTransportError::InvalidPhysicalSeq);
        }
        if !(1..=MAX_SAFE_INTEGER).contains(&next_message_seq) {
            return Err(RpcTransportError::InvalidMessageSeq);
        }
        let limits = RpcFrameLimits::bounded(
            Some(limits.max_physical_frame_bytes),
            Some(limits.max_message_bytes),
            Some(limits.max_fragments),
        )?;
        Ok(Self {
            identity,
            limits,
            next_physical_seq,
            next_message_seq,
        })
    }

    pub fn identity(&self) -> &RpcTransportIdentity {
        &self.identity
    }

    pub fn limits(&self) -> RpcFrameLimits {
        self.limits
    }

    pub fn next_physical_seq(&self) -> u64 {
        self.next_physical_seq
    }

    pub fn next_message_seq(&self) -> u64 {
        self.next_message_seq
    }

    /// Encodes one raw RPC message and advances the counters on success (state is left
    /// untouched on error).
    pub fn encode(&mut self, bytes: &[u8]) -> Result<RpcEncodedMessage, RpcTransportError> {
        let options = RpcEncodeOptions {
            identity: self.identity.clone(),
            first_physical_seq: self.next_physical_seq,
            message_seq: self.next_message_seq,
            max_physical_frame_bytes: Some(self.limits.max_physical_frame_bytes),
            max_message_bytes: Some(self.limits.max_message_bytes),
            max_fragments: Some(self.limits.max_fragments),
        };
        let encoded = encode_rpc_transport_message(bytes, &options)?;
        self.next_physical_seq = encoded.next_physical_seq();
        self.next_message_seq = encoded.next_message_seq();
        Ok(encoded)
    }
}

/// Options for [`RpcAssembler`] (upstream `WebRemoteControlRpcTransportAssemblerOptions`).
#[derive(Clone, Debug)]
pub struct RpcAssemblerOptions {
    pub identity: RpcTransportIdentity,
    pub initial_physical_seq: Option<u64>,
    pub initial_message_seq: Option<u64>,
    pub max_physical_frame_bytes: Option<usize>,
    pub max_message_bytes: Option<usize>,
    pub max_fragments: Option<usize>,
    pub timeout_ms: Option<u64>,
}

impl RpcAssemblerOptions {
    pub fn new(identity: RpcTransportIdentity) -> Self {
        Self {
            identity,
            initial_physical_seq: None,
            initial_message_seq: None,
            max_physical_frame_bytes: None,
            max_message_bytes: None,
            max_fragments: None,
            timeout_ms: None,
        }
    }

    pub fn with_limits(mut self, limits: RpcFrameLimits) -> Self {
        self.max_physical_frame_bytes = Some(limits.max_physical_frame_bytes);
        self.max_message_bytes = Some(limits.max_message_bytes);
        self.max_fragments = Some(limits.max_fragments);
        self
    }
}

/// Result of feeding one payload value into [`RpcAssembler::accept`].
#[derive(Clone, PartialEq, Eq)]
pub enum RpcAssemblyEvent {
    /// Fragment accepted; the message is still assembling (upstream `kind: "incomplete"`).
    Accepted {
        message_seq: u64,
        received_fragments: u64,
    },
    /// Exact duplicate of a staged or just-completed frame; re-ack `ack_message_seq` if present.
    Duplicate { ack_message_seq: Option<u64> },
    /// Foreign bridge identity / cross-bridge frame: dropped without touching the assembly.
    /// Carries the non-terminal upstream fault metadata (`reasonCode: identityMismatch`).
    IgnoredForeignIdentity(RpcTransportFault),
    /// Message fully received and CRC-32 verified; `bytes` is delivered exactly once.
    Complete { message_seq: u64, bytes: Vec<u8> },
    /// Terminal fault: discard the assembly/bridge and emit `bridge-degraded`.
    Fault(RpcTransportFault),
}

impl RpcAssemblyEvent {
    /// Borrows the fault metadata for [`Self::IgnoredForeignIdentity`] / [`Self::Fault`].
    pub fn fault(&self) -> Option<&RpcTransportFault> {
        match self {
            Self::IgnoredForeignIdentity(fault) | Self::Fault(fault) => Some(fault),
            _ => None,
        }
    }

    /// Whether this event is a terminal fault.
    pub fn is_terminal_fault(&self) -> bool {
        matches!(self, Self::Fault(fault) if fault.terminal)
    }
}

impl fmt::Debug for RpcAssemblyEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accepted {
                message_seq,
                received_fragments,
            } => f
                .debug_struct("Accepted")
                .field("message_seq", message_seq)
                .field("received_fragments", received_fragments)
                .finish(),
            Self::Duplicate { ack_message_seq } => f
                .debug_struct("Duplicate")
                .field("ack_message_seq", ack_message_seq)
                .finish(),
            Self::IgnoredForeignIdentity(fault) => f
                .debug_tuple("IgnoredForeignIdentity")
                .field(fault)
                .finish(),
            Self::Complete { message_seq, bytes } => f
                .debug_struct("Complete")
                .field("message_seq", message_seq)
                .field("bytes", &format!("<redacted {} bytes>", bytes.len()))
                .finish(),
            Self::Fault(fault) => f.debug_tuple("Fault").field(fault).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FrameFingerprint {
    bridge_session_id: String,
    bridge_generation: Option<u64>,
    recovery_id: Option<String>,
    seq: u64,
    message_seq: u64,
    fragment_index: u64,
    fragment_count: u64,
    message_bytes: u64,
    checksum_value: String,
    decoded_len: usize,
    decoded_crc32: u32,
}

impl FrameFingerprint {
    fn new(frame: &RpcTransportFrame, decoded: &[u8]) -> Self {
        Self {
            bridge_session_id: frame.identity.bridge_session_id.clone(),
            bridge_generation: frame.identity.bridge_generation,
            recovery_id: frame.identity.recovery_id.clone(),
            seq: frame.seq,
            message_seq: frame.message_seq,
            fragment_index: frame.fragment_index,
            fragment_count: frame.fragment_count,
            message_bytes: frame.message_bytes,
            checksum_value: frame.checksum.value.clone(),
            decoded_len: decoded.len(),
            decoded_crc32: crc32(decoded),
        }
    }
}

struct ActiveAssembly {
    message_seq: u64,
    fragment_count: u64,
    message_bytes: u64,
    checksum: RpcTransportChecksum,
    first_seen_at: u64,
    staged_bytes: usize,
    fragments: Vec<Vec<u8>>,
    frame_fingerprints_by_seq: HashMap<u64, FrameFingerprint>,
}

/// Single-assembly inbound state machine mirroring `WebRemoteControlRpcTransportAssembler`.
///
/// The accumulator stages at most one logical message; identities are compared before any
/// other inspection so foreign frames never disturb the owning assembly. A terminal fault
/// is sticky and drops the active assembly; `accept` will keep returning the same terminal
/// fault until the caller discards the bridge/assembler.
pub struct RpcAssembler {
    identity: RpcTransportIdentity,
    max_physical_frame_bytes: usize,
    max_message_bytes: usize,
    max_fragments: usize,
    timeout_ms: u64,
    expected_physical_seq: u64,
    expected_message_seq: u64,
    last_completed_message_seq: u64,
    physical_sequence_exhausted: bool,
    message_sequence_exhausted: bool,
    settled_frame_fingerprints_by_seq: HashMap<u64, FrameFingerprint>,
    active: Option<ActiveAssembly>,
    terminal_reason: Option<RpcTransportFaultReason>,
}

impl fmt::Debug for RpcAssembler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcAssembler")
            .field("identity", &self.identity)
            .field("expected_physical_seq", &self.expected_physical_seq)
            .field("expected_message_seq", &self.expected_message_seq)
            .field(
                "active_message_seq",
                &self.active.as_ref().map(|active| active.message_seq),
            )
            .field(
                "active_fragments",
                &self.active.as_ref().map(|active| active.fragments.len()),
            )
            .field("terminal_reason", &self.terminal_reason)
            .finish()
    }
}

impl RpcAssembler {
    /// Creates a fresh assembler for one bridge identity/direction.
    pub fn new(options: RpcAssemblerOptions) -> Result<Self, RpcTransportError> {
        let initial_physical_seq = options.initial_physical_seq.unwrap_or(1);
        if !(1..=MAX_SAFE_INTEGER).contains(&initial_physical_seq) {
            return Err(RpcTransportError::InvalidPhysicalSeq);
        }
        let initial_message_seq = options.initial_message_seq.unwrap_or(1);
        if !(1..=MAX_SAFE_INTEGER).contains(&initial_message_seq) {
            return Err(RpcTransportError::InvalidMessageSeq);
        }
        let limits = RpcFrameLimits::bounded(
            options.max_physical_frame_bytes,
            options.max_message_bytes,
            options.max_fragments,
        )?;
        let timeout_ms = bounded_positive_u64(
            options.timeout_ms,
            ASSEMBLY_TIMEOUT_MS,
            RpcTransportError::InvalidTimeout,
        )?;
        Ok(Self {
            identity: options.identity,
            max_physical_frame_bytes: limits.max_physical_frame_bytes,
            max_message_bytes: limits.max_message_bytes,
            max_fragments: limits.max_fragments,
            timeout_ms,
            expected_physical_seq: initial_physical_seq,
            expected_message_seq: initial_message_seq,
            last_completed_message_seq: initial_message_seq - 1,
            physical_sequence_exhausted: false,
            message_sequence_exhausted: false,
            settled_frame_fingerprints_by_seq: HashMap::new(),
            active: None,
            terminal_reason: None,
        })
    }

    pub fn identity(&self) -> &RpcTransportIdentity {
        &self.identity
    }

    pub fn expected_physical_seq(&self) -> u64 {
        self.expected_physical_seq
    }

    pub fn expected_message_seq(&self) -> u64 {
        self.expected_message_seq
    }

    pub fn last_completed_message_seq(&self) -> u64 {
        self.last_completed_message_seq
    }

    pub fn active_message_seq(&self) -> Option<u64> {
        self.active.as_ref().map(|active| active.message_seq)
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal_reason.is_some()
    }

    /// Absolute expiry timestamp (`first_seen_at + timeout_ms`) of the active assembly.
    pub fn next_expiry_at(&self) -> Option<u64> {
        self.active
            .as_ref()
            .map(|active| active.first_seen_at.saturating_add(self.timeout_ms))
    }

    fn last_ack(&self) -> Option<u64> {
        (self.last_completed_message_seq > 0).then_some(self.last_completed_message_seq)
    }

    fn fault_with(
        &mut self,
        reason: RpcTransportFaultReason,
        terminal: bool,
        seq: Option<u64>,
        message_seq: Option<u64>,
    ) -> RpcTransportFault {
        if terminal {
            self.terminal_reason = Some(reason);
            self.active = None;
        }
        RpcTransportFault {
            reason_code: reason,
            terminal,
            seq,
            message_seq,
            expected_seq: Some(self.expected_physical_seq),
            expected_message_seq: Some(self.expected_message_seq),
        }
    }

    fn fault_for_frame(
        &mut self,
        reason: RpcTransportFaultReason,
        terminal: bool,
        frame: &RpcTransportFrame,
    ) -> RpcTransportFault {
        self.fault_with(reason, terminal, Some(frame.seq), Some(frame.message_seq))
    }

    /// Expires the active assembly if `now_ms - first_seen_at >= timeout_ms`.
    pub fn expire(&mut self, now_ms: u64) -> Option<RpcAssemblyEvent> {
        let message_seq = {
            let active = self.active.as_ref()?;
            if now_ms.saturating_sub(active.first_seen_at) < self.timeout_ms {
                return None;
            }
            active.message_seq
        };
        let fault = self.fault_with(
            RpcTransportFaultReason::AssemblyTimeout,
            true,
            None,
            Some(message_seq),
        );
        Some(RpcAssemblyEvent::Fault(fault))
    }

    /// Feeds one decoded inbound payload value. See the upstream assembler state machine
    /// for ordering: raw identity mismatch (non-terminal), sticky terminal reason, timeout,
    /// raw base64 gate, strict schema, identity/limit/envelope checks, duplicate caches,
    /// sequence/fragment ordering, final length and CRC-32 verification.
    pub fn accept(&mut self, candidate: &Value, now_ms: u64) -> RpcAssemblyEvent {
        // Foreign identity must be rejected before timeout/schema/base64 work so a bad
        // foreign frame can never clear or expire the owning assembly.
        if has_raw_identity_mismatch(&self.identity, candidate) {
            let fault =
                self.fault_with(RpcTransportFaultReason::IdentityMismatch, false, None, None);
            return RpcAssemblyEvent::IgnoredForeignIdentity(fault);
        }
        if let Some(reason) = self.terminal_reason {
            let fault = self.fault_with(reason, true, None, None);
            return RpcAssemblyEvent::Fault(fault);
        }
        if let Some(expired) = self.expire(now_ms) {
            return expired;
        }

        if let Some(Value::String(raw_base64)) =
            candidate.as_object().and_then(|map| map.get("dataBase64"))
        {
            if raw_base64.len() > self.max_physical_frame_bytes
                || canonical_base64_decode(raw_base64).is_none()
            {
                let fault =
                    self.fault_with(RpcTransportFaultReason::InvalidBase64, true, None, None);
                return RpcAssemblyEvent::Fault(fault);
            }
        }
        let frame = match RpcTransportFrame::parse(candidate) {
            Ok(frame) => frame,
            Err(_) => {
                let fault =
                    self.fault_with(RpcTransportFaultReason::InvalidMetadata, true, None, None);
                return RpcAssemblyEvent::Fault(fault);
            }
        };
        if frame.identity != self.identity {
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::IdentityMismatch, false, &frame);
            return RpcAssemblyEvent::IgnoredForeignIdentity(fault);
        }
        if frame.message_bytes > self.max_message_bytes as u64 {
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::MessageTooLarge, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        if frame.fragment_count > self.max_fragments as u64 {
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::FragmentLimitExceeded, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        if measure_rpc_relay_envelope_bytes(&frame.to_value()) > self.max_physical_frame_bytes {
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::EnvelopeTooLarge, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }

        let decoded = match canonical_base64_decode(&frame.data_base64) {
            Some(decoded) if !decoded.is_empty() => decoded,
            _ => {
                let fault =
                    self.fault_for_frame(RpcTransportFaultReason::InvalidBase64, true, &frame);
                return RpcAssemblyEvent::Fault(fault);
            }
        };
        let fingerprint = FrameFingerprint::new(&frame, &decoded);

        if let Some(existing) = self
            .active
            .as_ref()
            .and_then(|active| active.frame_fingerprints_by_seq.get(&frame.seq))
        {
            if existing != &fingerprint {
                let fault = self.fault_for_frame(
                    RpcTransportFaultReason::ConflictingDuplicate,
                    true,
                    &frame,
                );
                return RpcAssemblyEvent::Fault(fault);
            }
            return RpcAssemblyEvent::Duplicate {
                ack_message_seq: self.last_ack(),
            };
        }
        if let Some(existing) = self
            .settled_frame_fingerprints_by_seq
            .get(&frame.seq)
            .cloned()
        {
            if existing == fingerprint {
                return RpcAssemblyEvent::Duplicate {
                    ack_message_seq: self.last_ack(),
                };
            }
            if self.physical_sequence_exhausted && frame.message_seq != existing.message_seq {
                let fault = self.fault_for_frame(
                    RpcTransportFaultReason::PhysicalSequenceExhausted,
                    true,
                    &frame,
                );
                return RpcAssemblyEvent::Fault(fault);
            }
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::ConflictingDuplicate, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }

        if frame.seq < self.expected_physical_seq {
            return RpcAssemblyEvent::Duplicate {
                ack_message_seq: self.last_ack(),
            };
        }
        if self.physical_sequence_exhausted {
            let fault = self.fault_for_frame(
                RpcTransportFaultReason::PhysicalSequenceExhausted,
                true,
                &frame,
            );
            return RpcAssemblyEvent::Fault(fault);
        }
        if self.message_sequence_exhausted && self.active.is_none() {
            let fault = self.fault_for_frame(
                RpcTransportFaultReason::MessageSequenceExhausted,
                true,
                &frame,
            );
            return RpcAssemblyEvent::Fault(fault);
        }
        if frame.seq > self.expected_physical_seq {
            let fault = self.fault_for_frame(RpcTransportFaultReason::PhysicalGap, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        if frame.message_seq != self.expected_message_seq {
            let fault = self.fault_for_frame(RpcTransportFaultReason::MessageGap, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        if frame.seq == MAX_SAFE_INTEGER && frame.fragment_index + 1 < frame.fragment_count {
            let fault = self.fault_for_frame(
                RpcTransportFaultReason::PhysicalSequenceExhausted,
                true,
                &frame,
            );
            return RpcAssemblyEvent::Fault(fault);
        }

        let expected_fragment_index = self
            .active
            .as_ref()
            .map_or(0, |active| active.fragments.len() as u64);
        if frame.fragment_index != expected_fragment_index {
            let fault = self.fault_for_frame(RpcTransportFaultReason::FragmentGap, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        let metadata_mismatch = self.active.as_ref().is_some_and(|active| {
            frame.fragment_count != active.fragment_count
                || frame.message_bytes != active.message_bytes
        });
        if metadata_mismatch {
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::MetadataMismatch, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        let checksum_mismatch = self
            .active
            .as_ref()
            .is_some_and(|active| frame.checksum.value != active.checksum.value);
        if checksum_mismatch {
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::ChecksumMismatch, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        if self.active.is_none() {
            self.active = Some(ActiveAssembly {
                message_seq: frame.message_seq,
                fragment_count: frame.fragment_count,
                message_bytes: frame.message_bytes,
                checksum: frame.checksum.clone(),
                first_seen_at: now_ms,
                staged_bytes: 0,
                fragments: Vec::new(),
                frame_fingerprints_by_seq: HashMap::new(),
            });
        }
        let staged_overflow = self.active.as_ref().is_some_and(|active| {
            active.staged_bytes as u64 + decoded.len() as u64 > active.message_bytes
        });
        if staged_overflow {
            let fault = self.fault_for_frame(RpcTransportFaultReason::LengthMismatch, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        let decoded_len = decoded.len();
        if let Some(active) = self.active.as_mut() {
            active.fragments.push(decoded);
            active
                .frame_fingerprints_by_seq
                .insert(frame.seq, fingerprint);
            active.staged_bytes += decoded_len;
        }
        if frame.seq == MAX_SAFE_INTEGER {
            self.physical_sequence_exhausted = true;
        } else {
            self.expected_physical_seq += 1;
        }

        let (received_fragments, fragment_count) = match self.active.as_ref() {
            Some(active) => (active.fragments.len() as u64, active.fragment_count),
            None => (0, 0),
        };
        if received_fragments < fragment_count {
            return RpcAssemblyEvent::Accepted {
                message_seq: frame.message_seq,
                received_fragments,
            };
        }
        let final_length_mismatch = self
            .active
            .as_ref()
            .is_some_and(|active| active.staged_bytes as u64 != active.message_bytes);
        if final_length_mismatch {
            let fault = self.fault_for_frame(RpcTransportFaultReason::LengthMismatch, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        let Some(active) = self.active.take() else {
            let fault = self.fault_for_frame(RpcTransportFaultReason::LengthMismatch, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        };
        let mut completed = Vec::with_capacity(active.staged_bytes);
        for fragment in &active.fragments {
            completed.extend_from_slice(fragment);
        }
        if crc32_hex(&completed) != active.checksum.value {
            let fault =
                self.fault_for_frame(RpcTransportFaultReason::ChecksumMismatch, true, &frame);
            return RpcAssemblyEvent::Fault(fault);
        }
        let message_seq = active.message_seq;
        self.settled_frame_fingerprints_by_seq = active.frame_fingerprints_by_seq;
        self.last_completed_message_seq = message_seq;
        if message_seq == MAX_SAFE_INTEGER {
            self.message_sequence_exhausted = true;
        } else {
            self.expected_message_seq += 1;
        }
        RpcAssemblyEvent::Complete {
            message_seq,
            bytes: completed,
        }
    }
}

fn has_raw_identity_mismatch(expected: &RpcTransportIdentity, candidate: &Value) -> bool {
    let Some(map) = candidate.as_object() else {
        return false;
    };
    let has_any_identity_key = map.contains_key("bridgeSessionId")
        || map.contains_key("bridgeGeneration")
        || map.contains_key("recoveryId");
    if !has_any_identity_key {
        return false;
    }
    let session_matches = map
        .get("bridgeSessionId")
        .is_some_and(|value| value.as_str() == Some(expected.bridge_session_id()));
    let generation_matches = match expected.bridge_generation() {
        None => !map.contains_key("bridgeGeneration"),
        Some(generation) => map
            .get("bridgeGeneration")
            .is_some_and(|value| value.as_u64() == Some(generation)),
    };
    let recovery_matches = match expected.recovery_id() {
        None => !map.contains_key("recoveryId"),
        Some(recovery) => map
            .get("recoveryId")
            .is_some_and(|value| value.as_str() == Some(recovery)),
    };
    !(session_matches && generation_matches && recovery_matches)
}

/// Outcome of feeding a `rpc-frame-ack` payload into [`RpcAckTracker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcAckOutcome {
    /// New cumulative acknowledgement recorded (releases `released_message_seqs`).
    Accepted {
        ack_message_seq: u64,
        released_message_seqs: Vec<u64>,
    },
    /// `ackMessageSeq <= last_acked_message_seq`: idempotent duplicate ignored.
    Duplicate { last_acked_message_seq: u64 },
    /// Foreign bridge identity: ignored without touching tracker state.
    IgnoredForeignIdentity,
    /// Malformed ACK (`invalidPayload`) or `ackMessageSeq > highest_sent_message_seq`
    /// (`futureAck`): terminal fault for the bridge.
    Fault(RpcTransportFault),
}

/// Minimal cumulative ACK tracker for one outbound direction (one bridge).
///
/// Unacknowledged messages stay in the pending list until a cumulative ACK covers them, so
/// callers never treat an un-ACKed message as delivered. P2b keeps only the current socket
/// batch (no cross-socket replay).
#[derive(Clone, Debug)]
pub struct RpcAckTracker {
    identity: RpcTransportIdentity,
    last_acked_message_seq: u64,
    highest_sent_message_seq: u64,
    pending_message_seqs: VecDeque<u64>,
}

impl RpcAckTracker {
    pub fn new(identity: RpcTransportIdentity) -> Self {
        Self {
            identity,
            last_acked_message_seq: 0,
            highest_sent_message_seq: 0,
            pending_message_seqs: VecDeque::new(),
        }
    }

    pub fn identity(&self) -> &RpcTransportIdentity {
        &self.identity
    }

    /// Highest `messageSeq` covered by a received ACK (`0` before any ACK).
    pub fn last_acked_message_seq(&self) -> u64 {
        self.last_acked_message_seq
    }

    /// Highest `messageSeq` recorded as sent (`0` before any send).
    pub fn highest_sent_message_seq(&self) -> u64 {
        self.highest_sent_message_seq
    }

    /// Whether `message_seq` has been acknowledged by a cumulative ACK.
    pub fn is_acked(&self, message_seq: u64) -> bool {
        message_seq >= 1 && message_seq <= self.last_acked_message_seq
    }

    /// Message sequence numbers sent but not yet acknowledged, in send order.
    pub fn pending_message_seqs(&self) -> Vec<u64> {
        self.pending_message_seqs.iter().copied().collect()
    }

    /// Number of messages sent but not yet acknowledged.
    pub fn pending_count(&self) -> usize {
        self.pending_message_seqs.len()
    }

    /// Records that `message_seq` was handed to the transport. Requires strictly increasing
    /// positive safe integers.
    pub fn record_sent(&mut self, message_seq: u64) -> Result<(), RpcTransportError> {
        if !(1..=MAX_SAFE_INTEGER).contains(&message_seq)
            || message_seq <= self.highest_sent_message_seq
        {
            return Err(RpcTransportError::InvalidMessageSeq);
        }
        self.highest_sent_message_seq = message_seq;
        self.pending_message_seqs.push_back(message_seq);
        Ok(())
    }

    /// Validates and applies a parsed ACK payload.
    pub fn accept_ack(&mut self, ack: &RpcTransportAck) -> RpcAckOutcome {
        if ack.identity != self.identity {
            return RpcAckOutcome::IgnoredForeignIdentity;
        }
        let ack_message_seq = ack.ack_message_seq;
        if ack_message_seq <= self.last_acked_message_seq {
            return RpcAckOutcome::Duplicate {
                last_acked_message_seq: self.last_acked_message_seq,
            };
        }
        if ack_message_seq > self.highest_sent_message_seq {
            return RpcAckOutcome::Fault(RpcTransportFault {
                reason_code: RpcTransportFaultReason::FutureAck,
                terminal: true,
                seq: None,
                message_seq: Some(ack_message_seq),
                expected_seq: None,
                expected_message_seq: None,
            });
        }
        self.last_acked_message_seq = ack_message_seq;
        let mut released_message_seqs = Vec::new();
        while let Some(front) = self.pending_message_seqs.front().copied() {
            if front <= ack_message_seq {
                self.pending_message_seqs.pop_front();
                released_message_seqs.push(front);
            } else {
                break;
            }
        }
        RpcAckOutcome::Accepted {
            ack_message_seq,
            released_message_seqs,
        }
    }

    /// Raw-value entry point: rejects foreign-identity payloads first (ignored without side
    /// effects), then strictly parses `rpc-frame-ack` and applies it. Malformed ACK payloads
    /// produce a terminal `invalidPayload` fault.
    pub fn accept_ack_value(&mut self, value: &Value) -> RpcAckOutcome {
        if has_raw_identity_mismatch(&self.identity, value) {
            return RpcAckOutcome::IgnoredForeignIdentity;
        }
        match RpcTransportAck::parse(value) {
            Ok(ack) => self.accept_ack(&ack),
            Err(_) => RpcAckOutcome::Fault(RpcTransportFault {
                reason_code: RpcTransportFaultReason::InvalidPayload,
                terminal: true,
                seq: None,
                message_seq: None,
                expected_seq: None,
                expected_message_seq: None,
            }),
        }
    }
}

/// `bridge-degraded` reason enum (all upstream contract values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BridgeDegradedReason {
    RpcTransportFault,
    RpcFrameGap,
    BufferOverflow,
    BufferTimeout,
    SourceSessionReplaced,
    TerminalOwnerEnded,
}

impl BridgeDegradedReason {
    /// Wire string (`reason` field).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RpcTransportFault => "rpc-transport-fault",
            Self::RpcFrameGap => "rpc-frame-gap",
            Self::BufferOverflow => "buffer-overflow",
            Self::BufferTimeout => "buffer-timeout",
            Self::SourceSessionReplaced => "source-session-replaced",
            Self::TerminalOwnerEnded => "terminal-owner-ended",
        }
    }

    /// Maps a terminal fault reason to the generic `bridge-degraded` reason. Non-terminal
    /// (`identityMismatch`) faults return `None`. Gaps map to `rpc-frame-gap`, assembly
    /// timeouts to `buffer-timeout`, and all other terminal faults to `rpc-transport-fault`.
    pub fn from_fault_reason(reason: RpcTransportFaultReason) -> Option<Self> {
        match reason {
            RpcTransportFaultReason::IdentityMismatch => None,
            RpcTransportFaultReason::PhysicalGap
            | RpcTransportFaultReason::MessageGap
            | RpcTransportFaultReason::FragmentGap => Some(Self::RpcFrameGap),
            RpcTransportFaultReason::AssemblyTimeout => Some(Self::BufferTimeout),
            _ => Some(Self::RpcTransportFault),
        }
    }

    /// Maps a terminal [`RpcTransportFault`] to a generic `bridge-degraded` reason.
    pub fn for_fault(fault: &RpcTransportFault) -> Option<Self> {
        if !fault.terminal {
            return None;
        }
        Self::from_fault_reason(fault.reason_code)
    }
}

/// Convenience wrapper for [`BridgeDegradedReason::for_fault`].
pub fn bridge_degraded_reason_for_fault(fault: &RpcTransportFault) -> Option<BridgeDegradedReason> {
    BridgeDegradedReason::for_fault(fault)
}

/// Outbound `bridge-degraded` payload: validated identity + generic reason + optional
/// `seq` / `expectedSeq`. Never carries internal error strings or raw payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeDegradedPayload {
    identity: RpcTransportIdentity,
    reason: BridgeDegradedReason,
    seq: Option<u64>,
    expected_seq: Option<u64>,
}

impl BridgeDegradedPayload {
    /// Builds a payload directly from a bridge identity and generic reason.
    pub fn new(
        identity: RpcTransportIdentity,
        reason: BridgeDegradedReason,
        seq: Option<u64>,
        expected_seq: Option<u64>,
    ) -> Self {
        Self {
            identity,
            reason,
            seq,
            expected_seq,
        }
    }

    /// Builds a payload for a terminal fault; returns `None` for non-terminal faults
    /// (e.g. `identityMismatch`), which must only drop the frame.
    pub fn from_fault(identity: &RpcTransportIdentity, fault: &RpcTransportFault) -> Option<Self> {
        if !fault.terminal {
            return None;
        }
        let reason = BridgeDegradedReason::from_fault_reason(fault.reason_code)?;
        Some(Self {
            identity: identity.clone(),
            reason,
            seq: fault.seq,
            expected_seq: fault.expected_seq,
        })
    }

    pub fn identity(&self) -> &RpcTransportIdentity {
        &self.identity
    }

    pub fn reason(&self) -> BridgeDegradedReason {
        self.reason
    }

    pub fn seq(&self) -> Option<u64> {
        self.seq
    }

    pub fn expected_seq(&self) -> Option<u64> {
        self.expected_seq
    }

    /// Wire JSON shape (`witcode_type`, identity fields, `reason`, optional safe `seq` /
    /// `expectedSeq`; values above `MAX_SAFE_INTEGER` are omitted).
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "witcode_type".to_owned(),
            Value::String(BRIDGE_DEGRADED_TYPE.to_owned()),
        );
        self.identity.insert_fields(&mut map);
        map.insert(
            "reason".to_owned(),
            Value::String(self.reason.as_str().to_owned()),
        );
        if let Some(seq) = self.seq.filter(|seq| *seq <= MAX_SAFE_INTEGER) {
            map.insert("seq".to_owned(), Value::from(seq));
        }
        if let Some(expected_seq) = self.expected_seq.filter(|seq| *seq <= MAX_SAFE_INTEGER) {
            map.insert("expectedSeq".to_owned(), Value::from(expected_seq));
        }
        Value::Object(map)
    }
}

/// Strictly parsed Relay V2 `data` envelope carrying a raw RPC transport payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcRelayEnvelope {
    payload: RpcTransportPayload,
    client_ts: Option<u64>,
    server_ts: Option<u64>,
}

impl RpcRelayEnvelope {
    pub fn payload(&self) -> &RpcTransportPayload {
        &self.payload
    }

    pub fn client_ts(&self) -> Option<u64> {
        self.client_ts
    }

    pub fn server_ts(&self) -> Option<u64> {
        self.server_ts
    }
}

/// Result of [`parse_rpc_relay_envelope_json`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcRelayEnvelopeParse {
    Accepted {
        bytes: usize,
        envelope: RpcRelayEnvelope,
    },
    Fault(RpcTransportFault),
}

fn envelope_fault(reason: RpcTransportFaultReason) -> RpcRelayEnvelopeParse {
    RpcRelayEnvelopeParse::Fault(RpcTransportFault {
        reason_code: reason,
        terminal: true,
        seq: None,
        message_seq: None,
        expected_seq: None,
        expected_message_seq: None,
    })
}

/// Pre-parse bounded envelope parser mirroring `parseWebRemoteControlRpcRelayEnvelopeJson`:
/// checks the raw UTF-8 byte length **before** JSON parsing, then strictly validates
/// `{"type":"data","payload":<rpc-frame|rpc-frame-ack>,"client_ts"?,"server_ts"?}`.
/// `max_physical_frame_bytes` defaults to 1 MiB and is clamped to 1 MiB; `Some(0)` faults
/// with `invalidPhysicalLimit`.
pub fn parse_rpc_relay_envelope_json(
    raw_json: &str,
    max_physical_frame_bytes: Option<usize>,
) -> RpcRelayEnvelopeParse {
    let max_bytes = match bounded_positive_usize(
        max_physical_frame_bytes,
        MAX_PHYSICAL_FRAME_BYTES,
        RpcTransportError::InvalidPhysicalLimit,
    ) {
        Ok(max_bytes) => max_bytes,
        Err(_) => return envelope_fault(RpcTransportFaultReason::InvalidPhysicalLimit),
    };
    let bytes = raw_json.len();
    if bytes > max_bytes {
        return envelope_fault(RpcTransportFaultReason::EnvelopeTooLarge);
    }
    let parsed: Value = match serde_json::from_str(raw_json) {
        Ok(parsed) => parsed,
        Err(_) => return envelope_fault(RpcTransportFaultReason::InvalidJson),
    };
    let Some(map) = parsed.as_object() else {
        return envelope_fault(RpcTransportFaultReason::InvalidEnvelope);
    };
    if map
        .keys()
        .any(|key| !matches!(key.as_str(), "type" | "payload" | "client_ts" | "server_ts"))
    {
        return envelope_fault(RpcTransportFaultReason::InvalidEnvelope);
    }
    if map.get("type").and_then(Value::as_str) != Some("data") {
        return envelope_fault(RpcTransportFaultReason::InvalidEnvelope);
    }
    let Some(payload_value) = map.get("payload") else {
        return envelope_fault(RpcTransportFaultReason::InvalidEnvelope);
    };
    let Ok(payload) = RpcTransportPayload::parse(payload_value) else {
        return envelope_fault(RpcTransportFaultReason::InvalidEnvelope);
    };
    let client_ts = match map.get("client_ts") {
        None => None,
        Some(value) => match parse_safe_integer(value, true) {
            Some(ts) => Some(ts),
            None => return envelope_fault(RpcTransportFaultReason::InvalidEnvelope),
        },
    };
    let server_ts = match map.get("server_ts") {
        None => None,
        Some(value) => match parse_safe_integer(value, true) {
            Some(ts) => Some(ts),
            None => return envelope_fault(RpcTransportFaultReason::InvalidEnvelope),
        },
    };
    RpcRelayEnvelopeParse::Accepted {
        bytes,
        envelope: RpcRelayEnvelope {
            payload,
            client_ts,
            server_ts,
        },
    }
}
