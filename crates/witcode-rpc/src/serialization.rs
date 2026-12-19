//! Binary serialization compatible with `@witcode/rpc` (`serialization.ts` / `buffer.ts`).
//!
//! Wire format of every value: `[1 byte data type tag][VQL length when needed][data]`.
//! Integers use variable-length quantity (7 bits per byte, high bit = continuation).
//! Objects fall back to JSON text, with nested `Uint8Array` values encoded as
//! `{"__witcode_rpc_nested_uint8array_v1":true,"base64":"..."}` and restored on decode.

use std::fmt;

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

pub const RPC_NESTED_UINT8_ARRAY_MARKER: &str = "__witcode_rpc_nested_uint8array_v1";
pub const RPC_NESTED_UINT8_ARRAY_BASE64_KEY: &str = "base64";

/// Data type tags from `serialization.ts` (`enum DataType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DataType {
    Undefined = 0,
    String = 1,
    Buffer = 2,
    VSBuffer = 3,
    Array = 4,
    Object = 5,
    Int = 6,
}

impl DataType {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Undefined),
            1 => Some(Self::String),
            2 => Some(Self::Buffer),
            3 => Some(Self::VSBuffer),
            4 => Some(Self::Array),
            5 => Some(Self::Object),
            6 => Some(Self::Int),
            _ => None,
        }
    }
}

/// Errors that can occur while decoding a frame.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("unexpected end of frame")]
    UnexpectedEof,
    #[error("invalid data type tag: {0}")]
    InvalidType(u8),
    #[error("invalid UTF-8 string")]
    InvalidUtf8,
    #[error("invalid VQL integer encoding")]
    InvalidVql,
    #[error("invalid frame length")]
    InvalidLength,
    #[error("invalid JSON payload: {0}")]
    InvalidJson(String),
    #[error("invalid base64 payload: {0}")]
    InvalidBase64(String),
    #[error("invalid RPC header: {0}")]
    InvalidHeader(String),
}

/// Dynamically typed RPC value mirroring the TypeScript serializer's cases.
///
/// - `Undefined` -> tag 0
/// - `String` -> tag 1 (UTF-8, VQL byte length)
/// - `Buffer` -> tag 2 (Uint8Array / Node Buffer), VQL byte length
/// - `VSBuffer` -> tag 3 (VSBuffer), VQL byte length
/// - `Array` -> tag 4, VQL element count, elements serialized recursively
/// - `Int` -> tag 6, VQL encoded signed 32-bit integer
/// - `Null`, `Bool`, `Float`, `Object` -> tag 5, JSON fallback text
///
/// Inside an `Object` (JSON fallback), `Buffer` values are emitted with the
/// nested Uint8Array marker and `Undefined` object entries are omitted, matching
/// JavaScript `JSON.stringify` behavior.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Undefined,
    Null,
    Bool(bool),
    Int(i32),
    Float(f64),
    String(String),
    Buffer(Vec<u8>),
    VSBuffer(Vec<u8>),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    /// Builds an object from insertion-ordered key/value entries.
    pub fn object<I, K>(entries: I) -> Self
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<String>,
    {
        Self::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    pub fn array<I: IntoIterator<Item = Value>>(items: I) -> Self {
        Self::Array(items.into_iter().collect())
    }

    pub fn string(value: impl Into<String>) -> Self {
        Self::String(value.into())
    }

    pub fn int(value: i32) -> Self {
        Self::Int(value)
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value.as_str()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(values) => Some(values.as_slice()),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, Value)]> {
        match self {
            Self::Object(entries) => Some(entries.as_slice()),
            _ => None,
        }
    }

    /// Looks up a property on an `Object` value.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_object()?
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, value)| value)
    }
}

impl From<serde_json::Value> for Value {
    fn from(value: serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(value) => Self::Bool(value),
            serde_json::Value::Number(value) => {
                if let Some(integer) = value.as_i64() {
                    if let Ok(integer) = i32::try_from(integer) {
                        Self::Int(integer)
                    } else {
                        Self::Float(integer as f64)
                    }
                } else if let Some(integer) = value.as_u64() {
                    if let Ok(integer) = i32::try_from(integer) {
                        Self::Int(integer)
                    } else {
                        Self::Float(integer as f64)
                    }
                } else {
                    number_from_f64(value.as_f64().unwrap_or(f64::NAN))
                }
            }
            serde_json::Value::String(value) => Self::String(value),
            serde_json::Value::Array(values) => {
                Self::Array(values.into_iter().map(Value::from).collect())
            }
            serde_json::Value::Object(entries) => Self::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, Value::from(value)))
                    .collect(),
            ),
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Int(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        if let Ok(integer) = i32::try_from(value) {
            Self::Int(integer)
        } else {
            Self::Float(value as f64)
        }
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        number_from_f64(value)
    }
}

impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Self::Array(value)
    }
}

/// Sequential reader over a frame buffer (mirrors `BufferReader`).
#[derive(Debug, Clone)]
pub struct BufferReader<'a> {
    buffer: &'a [u8],
    pos: usize,
}

impl<'a> BufferReader<'a> {
    pub fn new(buffer: &'a [u8]) -> Self {
        Self { buffer, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn remaining(&self) -> usize {
        self.buffer.len().saturating_sub(self.pos)
    }

    pub fn read_u8(&mut self) -> Result<u8, DecodeError> {
        let byte = *self
            .buffer
            .get(self.pos)
            .ok_or(DecodeError::UnexpectedEof)?;
        self.pos += 1;
        Ok(byte)
    }

    pub fn read(&mut self, bytes: usize) -> Result<&'a [u8], DecodeError> {
        let end = self
            .pos
            .checked_add(bytes)
            .ok_or(DecodeError::InvalidLength)?;
        let slice = self
            .buffer
            .get(self.pos..end)
            .ok_or(DecodeError::UnexpectedEof)?;
        self.pos = end;
        Ok(slice)
    }
}

/// Append-only writer collecting serialized bytes (mirrors `BufferWriter`).
#[derive(Debug, Clone, Default)]
pub struct BufferWriter {
    buffer: Vec<u8>,
}

impl BufferWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    pub fn write_u8(&mut self, byte: u8) {
        self.buffer.push(byte);
    }

    pub fn as_slice(&self) -> &[u8] {
        self.buffer.as_slice()
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buffer
    }
}

/// Writes a VQL-encoded unsigned 32-bit integer.
///
/// Mirrors `writeInt32VQL` in `serialization.ts`: negative `i32` values are
/// first interpreted as their two's-complement 32-bit bit pattern
/// (e.g. `-1` -> `[0xff, 0xff, 0xff, 0xff, 0x0f]`).
fn write_vql(writer: &mut BufferWriter, value: u32) {
    if value == 0 {
        writer.write_u8(0);
        return;
    }
    let mut remaining = value;
    loop {
        let mut byte = (remaining & 0x7f) as u8;
        remaining >>= 7;
        if remaining != 0 {
            byte |= 0x80;
        }
        writer.write_u8(byte);
        if remaining == 0 {
            break;
        }
    }
}

/// Reads a VQL-encoded unsigned 32-bit integer.
fn read_vql(reader: &mut BufferReader<'_>) -> Result<u32, DecodeError> {
    let mut value: u32 = 0;
    for index in 0..5 {
        let byte = reader.read_u8()?;
        let chunk = (byte & 0x7f) as u32;
        value |= chunk << (index * 7);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(DecodeError::InvalidVql)
}

fn read_length(reader: &mut BufferReader<'_>) -> Result<usize, DecodeError> {
    let length = read_vql(reader)?;
    if length > i32::MAX as u32 {
        return Err(DecodeError::InvalidLength);
    }
    Ok(length as usize)
}

fn is_js_int32(value: f64) -> bool {
    value.is_finite()
        && value.fract() == 0.0
        && value >= i32::MIN as f64
        && value <= i32::MAX as f64
}

/// Normalizes a JavaScript number to `Int` when it is a signed 32-bit integer
/// (the branch selected by `typeof data === "number" && (data | 0) === data`).
fn number_from_f64(value: f64) -> Value {
    if is_js_int32(value) {
        Value::Int(value as i32)
    } else {
        Value::Float(value)
    }
}

/// Serializes `value` into `writer`.
pub fn serialize(writer: &mut BufferWriter, value: &Value) {
    match value {
        Value::Undefined => writer.write_u8(DataType::Undefined as u8),
        Value::String(text) => {
            writer.write_u8(DataType::String as u8);
            write_vql(writer, text.len() as u32);
            writer.write(text.as_bytes());
        }
        Value::Buffer(bytes) => {
            writer.write_u8(DataType::Buffer as u8);
            write_vql(writer, bytes.len() as u32);
            writer.write(bytes);
        }
        Value::VSBuffer(bytes) => {
            writer.write_u8(DataType::VSBuffer as u8);
            write_vql(writer, bytes.len() as u32);
            writer.write(bytes);
        }
        Value::Array(items) => {
            writer.write_u8(DataType::Array as u8);
            write_vql(writer, items.len() as u32);
            for item in items {
                serialize(writer, item);
            }
        }
        Value::Int(integer) => {
            writer.write_u8(DataType::Int as u8);
            write_vql(writer, *integer as u32);
        }
        Value::Float(number) if is_js_int32(*number) => {
            writer.write_u8(DataType::Int as u8);
            write_vql(writer, (*number as i32) as u32);
        }
        Value::Null | Value::Bool(_) | Value::Float(_) | Value::Object(_) => {
            write_json_fallback(writer, value);
        }
    }
}

fn write_json_fallback(writer: &mut BufferWriter, value: &Value) {
    let mut text = String::new();
    encode_json(value, &mut text);
    writer.write_u8(DataType::Object as u8);
    write_vql(writer, text.len() as u32);
    writer.write(text.as_bytes());
}

fn encode_json(value: &Value, out: &mut String) {
    match value {
        // Matches `JSON.stringify([undefined]) === "[null]"` for nested arrays.
        Value::Undefined | Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(integer) => out.push_str(&integer.to_string()),
        Value::Float(number) => out.push_str(&format_json_number(*number)),
        Value::String(text) => out.push_str(&json_string(text)),
        Value::Buffer(bytes) => encode_nested_uint8_array(bytes, out),
        Value::VSBuffer(bytes) => {
            // JSON.stringify(new VSBuffer(...)) enumerates `buffer` then `byteLength`;
            // the replacer turns the nested Uint8Array into the marker object.
            out.push_str("{\"buffer\":");
            encode_nested_uint8_array(bytes, out);
            out.push_str(",\"byteLength\":");
            out.push_str(&bytes.len().to_string());
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                encode_json(item, out);
            }
            out.push(']');
        }
        Value::Object(entries) => {
            out.push('{');
            let mut first = true;
            for (key, entry_value) in entries {
                // JSON.stringify omits undefined-valued object properties.
                if matches!(entry_value, Value::Undefined) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&json_string(key));
                out.push(':');
                encode_json(entry_value, out);
            }
            out.push('}');
        }
    }
}

fn encode_nested_uint8_array(bytes: &[u8], out: &mut String) {
    out.push('{');
    out.push_str(&json_string(RPC_NESTED_UINT8_ARRAY_MARKER));
    out.push_str(":true,");
    out.push_str(&json_string(RPC_NESTED_UINT8_ARRAY_BASE64_KEY));
    out.push_str(":\"");
    out.push_str(&STANDARD.encode(bytes));
    out.push_str("\"}");
}

fn json_string(text: &str) -> String {
    serde_json::to_string(text).expect("serializing a Rust string to JSON cannot fail")
}

fn format_json_number(value: f64) -> String {
    if value.is_finite() {
        format_js_number(value)
    } else {
        "null".to_owned()
    }
}

/// Formats a finite `f64` using ECMAScript `Number::toString` rules.
///
/// Rust's `Display` for `f64` already yields the shortest round-tripping digit
/// sequence in fixed notation; this only re-applies the ECMAScript thresholds
/// for fixed vs exponential notation and exponent formatting (`e+21`, `e-7`).
pub(crate) fn format_js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }

    let negative = value.is_sign_negative();
    let fixed = format!("{}", value.abs());
    let (int_part, frac_part) = match fixed.split_once('.') {
        Some((int_part, frac_part)) => (int_part, frac_part),
        None => (fixed.as_str(), ""),
    };
    let int_trimmed = int_part.trim_start_matches('0');

    let (digits, n) = if !int_trimmed.is_empty() {
        let mut digits = String::with_capacity(int_trimmed.len() + frac_part.len());
        digits.push_str(int_trimmed);
        digits.push_str(frac_part);
        while digits.ends_with('0') {
            digits.pop();
        }
        (digits, int_trimmed.len() as i32)
    } else {
        let first = frac_part
            .find(|character| character != '0')
            .expect("non-zero finite float must contain a non-zero digit");
        let mut digits = frac_part[first..].to_owned();
        while digits.ends_with('0') {
            digits.pop();
        }
        (digits, -(first as i32))
    };

    let k = digits.len() as i32;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let exponent = n - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        if exponent >= 0 {
            out.push('+');
        } else {
            out.push('-');
        }
        out.push_str(&exponent.abs().to_string());
    }
    out
}

/// Deserializes one value from `reader`.
pub fn deserialize(reader: &mut BufferReader<'_>) -> Result<Value, DecodeError> {
    let tag = reader.read_u8()?;
    let data_type = DataType::from_u8(tag).ok_or(DecodeError::InvalidType(tag))?;
    match data_type {
        DataType::Undefined => Ok(Value::Undefined),
        DataType::String => {
            let length = read_length(reader)?;
            let bytes = reader.read(length)?;
            let text = String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::InvalidUtf8)?;
            Ok(Value::String(text))
        }
        DataType::Buffer => {
            let length = read_length(reader)?;
            Ok(Value::Buffer(reader.read(length)?.to_vec()))
        }
        DataType::VSBuffer => {
            let length = read_length(reader)?;
            Ok(Value::VSBuffer(reader.read(length)?.to_vec()))
        }
        DataType::Array => {
            let length = read_length(reader)?;
            if length > reader.remaining() {
                return Err(DecodeError::UnexpectedEof);
            }
            let mut items = Vec::with_capacity(length);
            for _ in 0..length {
                items.push(deserialize(reader)?);
            }
            Ok(Value::Array(items))
        }
        DataType::Object => {
            let length = read_length(reader)?;
            let bytes = reader.read(length)?;
            let text = std::str::from_utf8(bytes).map_err(|_| DecodeError::InvalidUtf8)?;
            parse_json_value(text)
        }
        DataType::Int => Ok(Value::Int(read_vql(reader)? as i32)),
    }
}

/// Convenience helper: serializes one value to bytes.
pub fn serialize_to_vec(value: &Value) -> Vec<u8> {
    let mut writer = BufferWriter::new();
    serialize(&mut writer, value);
    writer.into_vec()
}

/// Convenience helper: deserializes one value from a slice.
pub fn deserialize_from_slice(bytes: &[u8]) -> Result<Value, DecodeError> {
    let mut reader = BufferReader::new(bytes);
    deserialize(&mut reader)
}

/// Serializes an RPC header array followed by its body (both defaulting to the
/// same `serialize(header)` + `serialize(body)` framing as `ChannelServer.send`).
pub fn serialize_frame(header: &[Value], body: &Value) -> Vec<u8> {
    let mut writer = BufferWriter::new();
    serialize(&mut writer, &Value::Array(header.to_vec()));
    serialize(&mut writer, body);
    writer.into_vec()
}

fn parse_json_value(text: &str) -> Result<Value, DecodeError> {
    serde_json::from_str::<ParsedJson>(text)
        .map(|parsed| parsed.0)
        .map_err(|error| DecodeError::InvalidJson(error.to_string()))
}

fn decode_base64(text: &str) -> Result<Vec<u8>, DecodeError> {
    STANDARD
        .decode(text.as_bytes())
        .or_else(|_| STANDARD_NO_PAD.decode(text.as_bytes()))
        .map_err(|error| DecodeError::InvalidBase64(error.to_string()))
}

/// JSON parser wrapper that preserves object key order and revives the nested
/// Uint8Array marker objects exactly like `JSON.parse(..., decodeRpcJsonValue)`.
struct ParsedJson(Value);

impl<'de> Deserialize<'de> for ParsedJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonVisitor)
    }
}

struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = ParsedJson;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(ParsedJson(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(ParsedJson(if let Ok(integer) = i32::try_from(value) {
            Value::Int(integer)
        } else {
            Value::Float(value as f64)
        }))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(ParsedJson(if let Ok(integer) = i32::try_from(value) {
            Value::Int(integer)
        } else {
            Value::Float(value as f64)
        }))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(ParsedJson(number_from_f64(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(ParsedJson(Value::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(ParsedJson(Value::String(value)))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(ParsedJson(Value::Null))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(ParsedJson(Value::Null))
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(1024));
        while let Some(ParsedJson(item)) = sequence.next_element::<ParsedJson>()? {
            items.push(item);
        }
        Ok(ParsedJson(Value::Array(items)))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries: Vec<(String, Value)> =
            Vec::with_capacity(map.size_hint().unwrap_or(0).min(1024));
        while let Some(key) = map.next_key::<String>()? {
            let ParsedJson(entry_value) = map.next_value::<ParsedJson>()?;
            if let Some((_, existing)) = entries
                .iter_mut()
                .find(|(existing_key, _)| *existing_key == key)
            {
                // JSON.parse keeps the first insertion position and the last value.
                *existing = entry_value;
            } else {
                entries.push((key, entry_value));
            }
        }

        if entries.len() == 2 {
            let mut is_marker = false;
            let mut base64_value: Option<&str> = None;
            let mut keys_match = true;
            for (key, entry_value) in &entries {
                if key == RPC_NESTED_UINT8_ARRAY_MARKER {
                    if matches!(entry_value, Value::Bool(true)) {
                        is_marker = true;
                    } else {
                        keys_match = false;
                    }
                } else if key == RPC_NESTED_UINT8_ARRAY_BASE64_KEY {
                    if let Value::String(text) = entry_value {
                        base64_value = Some(text.as_str());
                    } else {
                        keys_match = false;
                    }
                } else {
                    keys_match = false;
                }
            }
            if is_marker && keys_match {
                if let Some(text) = base64_value {
                    let bytes = decode_base64(text).map_err(de::Error::custom)?;
                    return Ok(ParsedJson(Value::Buffer(bytes)));
                }
            }
        }

        Ok(ParsedJson(Value::Object(entries)))
    }
}
