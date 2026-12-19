//! V4 physical wire frames: schemas, binary helpers, codec and fragment assembler
//! (`wire.ts`, `wire-binary.ts`, `wire-codec.ts`).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants::{limits, V4_WIRE_PROTOCOL_VERSION};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TopicWireChecksum {
    pub algorithm: ChecksumAlgorithm,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChecksumAlgorithm {
    Crc32,
}

impl TopicWireChecksum {
    pub fn crc32(bytes: &[u8]) -> Self {
        Self {
            algorithm: ChecksumAlgorithm::Crc32,
            value: crc32_wire_bytes(bytes),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TopicFrameDeliveryKind {
    Initial,
    Online,
    Recovery,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum TopicWireFrame<F> {
    Complete {
        wire_version: u32,
        delivery_kind: TopicFrameDeliveryKind,
        logical_frame_id: String,
        logical_frame_ordinal: i64,
        topic: String,
        subscription_id: String,
        frame: F,
    },
    Fragment {
        wire_version: u32,
        delivery_kind: TopicFrameDeliveryKind,
        logical_frame_id: String,
        logical_frame_ordinal: i64,
        topic: String,
        subscription_id: String,
        fragment_index: i64,
        fragment_count: i64,
        logical_bytes: i64,
        checksum: TopicWireChecksum,
        data_base64: String,
    },
}

/// `crc32WireBytes`: lowercase 8-hex CRC32 (IEEE).
pub fn crc32_wire_bytes(bytes: &[u8]) -> String {
    let mut crc: u32 = 0xffff_ffff;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xedb8_8320 } else { 0 };
        }
    }
    format!("{:08x}", crc ^ 0xffff_ffff)
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode_wire_bytes_base64(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut offset = 0;
    while offset < bytes.len() {
        let a = bytes[offset];
        let has_b = offset + 1 < bytes.len();
        let has_c = offset + 2 < bytes.len();
        let b = if has_b { bytes[offset + 1] } else { 0 };
        let c = if has_c { bytes[offset + 2] } else { 0 };
        result.push(BASE64_ALPHABET[(a >> 2) as usize] as char);
        result.push(BASE64_ALPHABET[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if has_b {
            result.push(BASE64_ALPHABET[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char);
        } else {
            result.push('=');
        }
        if has_c {
            result.push(BASE64_ALPHABET[(c & 0x3f) as usize] as char);
        } else {
            result.push('=');
        }
        offset += 3;
    }
    result
}

/// `topicWireBase64Schema`: min 4 chars, canonical base64 alphabet/padding groups.
pub fn is_valid_wire_base64(value: &str) -> bool {
    if value.len() < 4 || !value.len().is_multiple_of(4) {
        return false;
    }
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let chunk = &bytes[index..index + 4];
        let is_last = index + 4 == bytes.len();
        for (position, byte) in chunk.iter().enumerate() {
            let is_pad = *byte == b'=';
            let pad_allowed = is_last && position >= 2;
            if is_pad {
                if !pad_allowed {
                    return false;
                }
            } else if !BASE64_ALPHABET.contains(byte) {
                return false;
            }
        }
        if chunk[2] == b'=' && chunk[3] != b'=' {
            return false;
        }
        index += 4;
    }
    true
}

/// `decodeWireBase64`; returns `None` for invalid base64.
pub fn decode_wire_base64(value: &str) -> Option<Vec<u8>> {
    if !is_valid_wire_base64(value) {
        return None;
    }
    let bytes = value.as_bytes();
    let padding = if value.ends_with("==") {
        2
    } else if value.ends_with('=') {
        1
    } else {
        0
    };
    let output_len = (value.len() / 4) * 3 - padding;
    let mut output = Vec::with_capacity(output_len);
    let decode_char = |byte: u8| -> Option<u8> {
        BASE64_ALPHABET
            .iter()
            .position(|candidate| *candidate == byte)
            .map(|index| index as u8)
    };
    let mut offset = 0;
    while offset < bytes.len() {
        let a = decode_char(bytes[offset])?;
        let b = decode_char(bytes[offset + 1])?;
        let c = if bytes[offset + 2] == b'=' {
            0
        } else {
            decode_char(bytes[offset + 2])?
        };
        let d = if bytes[offset + 3] == b'=' {
            0
        } else {
            decode_char(bytes[offset + 3])?
        };
        let combined = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        if output.len() < output_len {
            output.push((combined >> 16) as u8);
        }
        if output.len() < output_len {
            output.push(((combined >> 8) & 0xff) as u8);
        }
        if output.len() < output_len {
            output.push((combined & 0xff) as u8);
        }
        offset += 4;
    }
    Some(output)
}

fn invalid_checksum(value: &str) -> bool {
    value.len() != 8
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn exact_keys(object: &serde_json::Map<String, Value>, allowed: &[&str]) -> bool {
    object.keys().all(|key| allowed.contains(&key.as_str()))
}

/// Validates the physical `TopicWireFrame<Value>` schema (`createTopicWireFrameSchema`).
pub fn validate_topic_wire_frame(value: &Value) -> Result<(), String> {
    let object = value.as_object().ok_or("wire frame must be an object")?;
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("wire frame requires kind")?;
    if object.get("wireVersion").and_then(Value::as_u64) != Some(V4_WIRE_PROTOCOL_VERSION as u64) {
        return Err("wireVersion must be 3".to_string());
    }
    let delivery = object.get("deliveryKind").and_then(Value::as_str);
    if !matches!(delivery, Some("initial" | "online" | "recovery")) {
        return Err("invalid deliveryKind".to_string());
    }
    for key in ["logicalFrameId", "topic", "subscriptionId"] {
        if object
            .get(key)
            .and_then(Value::as_str)
            .map(|value| value.is_empty())
            .unwrap_or(true)
        {
            return Err(format!("{key} must be a non-empty string"));
        }
    }
    match object.get("logicalFrameOrdinal").and_then(Value::as_i64) {
        Some(ordinal) if ordinal > 0 => {}
        _ => return Err("logicalFrameOrdinal must be a positive integer".to_string()),
    }
    match kind {
        "complete" => {
            if !exact_keys(
                object,
                &[
                    "wireVersion",
                    "kind",
                    "deliveryKind",
                    "logicalFrameId",
                    "logicalFrameOrdinal",
                    "topic",
                    "subscriptionId",
                    "frame",
                ],
            ) {
                return Err("complete wire frame has unexpected keys".to_string());
            }
            let frame = object
                .get("frame")
                .and_then(Value::as_object)
                .ok_or("complete frame requires frame object")?;
            if frame.get("topic").and_then(Value::as_str)
                != object.get("topic").and_then(Value::as_str)
            {
                return Err("complete wire topic must match logical frame topic".to_string());
            }
            if frame.get("subscriptionId").and_then(Value::as_str)
                != object.get("subscriptionId").and_then(Value::as_str)
            {
                return Err(
                    "complete wire subscriptionId must match logical frame subscriptionId"
                        .to_string(),
                );
            }
            Ok(())
        }
        "fragment" => {
            if !exact_keys(
                object,
                &[
                    "wireVersion",
                    "kind",
                    "deliveryKind",
                    "logicalFrameId",
                    "logicalFrameOrdinal",
                    "topic",
                    "subscriptionId",
                    "fragmentIndex",
                    "fragmentCount",
                    "logicalBytes",
                    "checksum",
                    "dataBase64",
                ],
            ) {
                return Err("fragment wire frame has unexpected keys".to_string());
            }
            let fragment_index = object
                .get("fragmentIndex")
                .and_then(Value::as_i64)
                .filter(|value| *value >= 0)
                .ok_or("fragmentIndex must be a non-negative integer")?;
            let fragment_count = object
                .get("fragmentCount")
                .and_then(Value::as_i64)
                .filter(|value| {
                    *value > 0 && *value <= limits::LOGICAL_FRAME_ASSEMBLY_MAX_FRAGMENTS as i64
                })
                .ok_or("fragmentCount out of range")?;
            let logical_bytes = object
                .get("logicalBytes")
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
                .ok_or("logicalBytes must be a positive integer")?;
            if fragment_index >= fragment_count {
                return Err("fragmentIndex must be smaller than fragmentCount".to_string());
            }
            if fragment_count > logical_bytes {
                return Err("fragmentCount cannot exceed logicalBytes".to_string());
            }
            let checksum = object
                .get("checksum")
                .and_then(Value::as_object)
                .ok_or("fragment requires checksum")?;
            if checksum.len() != 2
                || checksum.get("algorithm").and_then(Value::as_str) != Some("crc32")
                || checksum
                    .get("value")
                    .and_then(Value::as_str)
                    .map(invalid_checksum)
                    .unwrap_or(true)
            {
                return Err("invalid checksum".to_string());
            }
            let data = object
                .get("dataBase64")
                .and_then(Value::as_str)
                .ok_or("fragment requires dataBase64")?;
            if !is_valid_wire_base64(data) {
                return Err("invalid dataBase64".to_string());
            }
            Ok(())
        }
        _ => Err("wire frame kind must be complete or fragment".to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireEncodeError(pub String);

impl std::fmt::Display for WireEncodeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl std::error::Error for WireEncodeError {}

#[allow(clippy::type_complexity)]
pub struct EncodeTopicWireFramesOptions<F> {
    pub delivery_kind: TopicFrameDeliveryKind,
    pub topic: String,
    pub subscription_id: String,
    pub logical_frame_id: String,
    pub logical_frame_ordinal: i64,
    pub max_physical_frame_bytes: Option<usize>,
    pub max_assembly_bytes: Option<usize>,
    pub measure_physical_frame_bytes: Box<dyn Fn(&TopicWireFrame<F>) -> usize>,
}

fn hard_bound(value: Option<usize>, maximum: usize, name: &str) -> Result<usize, WireEncodeError> {
    match value {
        None => Ok(maximum),
        Some(0) => Err(WireEncodeError(format!("proto.invalidLimit.{name}"))),
        Some(resolved) => Ok(resolved.min(maximum)),
    }
}

/// `encodeTopicWireFrames`.
pub fn encode_topic_wire_frames<F: Serialize + Clone>(
    frame: &F,
    options: &EncodeTopicWireFramesOptions<F>,
) -> Result<Vec<TopicWireFrame<F>>, WireEncodeError> {
    let max_physical = hard_bound(
        options.max_physical_frame_bytes,
        limits::MAX_FRAME_BYTES,
        "maxPhysicalFrameBytes",
    )?;
    let max_assembly = hard_bound(
        options.max_assembly_bytes,
        limits::LOGICAL_FRAME_ASSEMBLY_MAX_BYTES,
        "maxAssemblyBytes",
    )?;
    let logical = serde_json::to_vec(frame)
        .map_err(|error| WireEncodeError(format!("proto.frameEncodeFailed.{error}")))?;
    if logical.len() > max_assembly {
        return Err(WireEncodeError("proto.frameAssemblyTooLarge".to_string()));
    }
    let complete = TopicWireFrame::Complete {
        wire_version: V4_WIRE_PROTOCOL_VERSION,
        delivery_kind: options.delivery_kind,
        logical_frame_id: options.logical_frame_id.clone(),
        logical_frame_ordinal: options.logical_frame_ordinal,
        topic: options.topic.clone(),
        subscription_id: options.subscription_id.clone(),
        frame: frame.clone(),
    };
    if (options.measure_physical_frame_bytes)(&complete) <= max_physical {
        return Ok(vec![complete]);
    }
    let checksum = TopicWireChecksum::crc32(&logical);
    let make_fragment =
        |fragment_index: i64,
         fragment_count: i64,
         data_base64: String,
         checksum: &TopicWireChecksum| TopicWireFrame::Fragment {
            wire_version: V4_WIRE_PROTOCOL_VERSION,
            delivery_kind: options.delivery_kind,
            logical_frame_id: options.logical_frame_id.clone(),
            logical_frame_ordinal: options.logical_frame_ordinal,
            topic: options.topic.clone(),
            subscription_id: options.subscription_id.clone(),
            fragment_index,
            fragment_count,
            logical_bytes: logical.len() as i64,
            checksum: checksum.clone(),
            data_base64,
        };
    let logical_bytes = logical.len() as i64;
    let mut low: i64 = 1;
    let mut high: i64 = logical_bytes.min(max_physical as i64);
    let mut best: i64 = 0;
    let worst_count = logical_bytes;
    while low <= high {
        let candidate = (low + high) / 2;
        let data_base64 = "A".repeat(4 * ((candidate + 2) / 3) as usize);
        let wire = make_fragment(worst_count - 1, worst_count, data_base64, &checksum);
        if (options.measure_physical_frame_bytes)(&wire) <= max_physical {
            best = candidate;
            low = candidate + 1;
        } else {
            high = candidate - 1;
        }
    }
    if best < 1 {
        return Err(WireEncodeError("proto.frameEnvelopeTooLarge".to_string()));
    }
    let chunk_bytes = best as usize;
    let fragment_count = logical.len().div_ceil(chunk_bytes);
    if fragment_count > limits::LOGICAL_FRAME_ASSEMBLY_MAX_FRAGMENTS {
        return Err(WireEncodeError(
            "proto.frameFragmentCountExceeded".to_string(),
        ));
    }
    let mut frames = Vec::with_capacity(fragment_count);
    for fragment_index in 0..fragment_count {
        let start = fragment_index * chunk_bytes;
        let end = (start + chunk_bytes).min(logical.len());
        let data_base64 = encode_wire_bytes_base64(&logical[start..end]);
        let wire = make_fragment(
            fragment_index as i64,
            fragment_count as i64,
            data_base64,
            &checksum,
        );
        if (options.measure_physical_frame_bytes)(&wire) > max_physical {
            return Err(WireEncodeError("proto.frameEnvelopeTooLarge".to_string()));
        }
        frames.push(wire);
    }
    Ok(frames)
}

/// Convenience: default measure (`serde_json` UTF-8 JSON length of the wire frame).
pub fn default_wire_measure<F: Serialize>(wire: &TopicWireFrame<F>) -> usize {
    serde_json::to_vec(wire)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

/// Minimal fragment assembler for the physical layer.
#[derive(Debug, Default)]
pub struct TopicWireFragmentAssembler {
    entries: HashMap<String, AssemblyEntry>,
}

#[derive(Debug)]
struct AssemblyEntry {
    delivery_kind: TopicFrameDeliveryKind,
    topic: String,
    subscription_id: String,
    logical_frame_ordinal: i64,
    fragment_count: i64,
    logical_bytes: i64,
    checksum: String,
    fragments: Vec<Option<Vec<u8>>>,
}

impl TopicWireFragmentAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, value: &Value) -> Result<Option<Value>, String> {
        let object = value.as_object().ok_or("wire frame must be an object")?;
        if object.get("kind").and_then(Value::as_str) == Some("complete") {
            return Ok(Some(value.clone()));
        }
        validate_topic_wire_frame(value)?;
        let logical_frame_id = object["logicalFrameId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let fragment_index = object["fragmentIndex"].as_i64().unwrap_or(0) as usize;
        let fragment_count = object["fragmentCount"].as_i64().unwrap_or(0);
        let logical_bytes = object["logicalBytes"].as_i64().unwrap_or(0);
        let checksum = object["checksum"]["value"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let data = decode_wire_base64(object["dataBase64"].as_str().unwrap_or_default())
            .ok_or("invalid dataBase64")?;
        let entry = self
            .entries
            .entry(logical_frame_id.clone())
            .or_insert_with(|| AssemblyEntry {
                delivery_kind: serde_json::from_value(object["deliveryKind"].clone())
                    .unwrap_or(TopicFrameDeliveryKind::Online),
                topic: object["topic"].as_str().unwrap_or_default().to_string(),
                subscription_id: object["subscriptionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                logical_frame_ordinal: object["logicalFrameOrdinal"].as_i64().unwrap_or(0),
                fragment_count,
                logical_bytes,
                checksum: checksum.clone(),
                fragments: vec![None; fragment_count as usize],
            });
        if entry.fragment_count != fragment_count
            || entry.logical_bytes != logical_bytes
            || entry.checksum != checksum
            || entry.fragments.len() != fragment_count as usize
        {
            self.entries.remove(&logical_frame_id);
            return Err("inconsistent fragment metadata".to_string());
        }
        if let Some(existing) = &entry.fragments[fragment_index] {
            if *existing == data {
                // Idempotent retransmission of an identical fragment.
                return Ok(None);
            }
            self.entries.remove(&logical_frame_id);
            return Err("conflicting duplicate fragmentIndex".to_string());
        }
        entry.fragments[fragment_index] = Some(data);
        if entry.fragments.iter().any(Option::is_none) {
            return Ok(None);
        }
        let entry = self
            .entries
            .remove(&logical_frame_id)
            .expect("entry exists");
        let mut bytes = Vec::with_capacity(entry.logical_bytes as usize);
        for fragment in entry.fragments {
            bytes.extend(fragment.unwrap_or_default());
        }
        if bytes.len() as i64 != entry.logical_bytes {
            return Err("logicalBytes mismatch".to_string());
        }
        if crc32_wire_bytes(&bytes) != entry.checksum {
            return Err("checksum mismatch".to_string());
        }
        let frame: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid logical frame: {error}"))?;
        Ok(Some(serde_json::json!({
            "wireVersion": V4_WIRE_PROTOCOL_VERSION,
            "kind": "complete",
            "deliveryKind": entry.delivery_kind,
            "logicalFrameId": logical_frame_id,
            "logicalFrameOrdinal": entry.logical_frame_ordinal,
            "topic": entry.topic,
            "subscriptionId": entry.subscription_id,
            "frame": frame,
        })))
    }

    pub fn pending_count(&self) -> usize {
        self.entries.len()
    }
}
