//! Wire-level helpers shared by the channel handlers.
//!
//! The upstream `ProxyChannel.fromService` forwards `channel.call(method, args)`
//! to `service[method](...args)`, so the RPC argument value is a positional
//! argument array. Results are plain JS values that the `@witcode/rpc` serializer
//! encodes as JSON fallback (`undefined` for `void`).

use serde_json::{Map, Number, Value as Json};
use witcode_rpc::{Error, Value};

/// Returns the positional arguments carried by an RPC `call` argument value.
pub fn args_from_value(arg: &Value) -> Vec<&Value> {
    match arg {
        Value::Array(items) => items.iter().collect(),
        Value::Undefined | Value::Null => Vec::new(),
        other => vec![other],
    }
}

/// Converts a wire `Value` into a `serde_json::Value`.
pub fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => Number::from_f64(*inner)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Object(entries) => {
            let mut map = Map::new();
            for (key, entry) in entries {
                map.insert(key.clone(), value_to_json(entry));
            }
            Json::Object(map)
        }
    }
}

/// Converts a `serde_json::Value` into a wire `Value`.
pub fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

/// Serializes a serializable service result into a wire `Value`.
pub fn to_wire<T: serde::Serialize>(value: &T) -> Result<Value, Error> {
    let json = serde_json::to_value(value)
        .map_err(|error| Error::new(format!("Unable to serialize result: {error}")))?;
    Ok(json_to_value(json))
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

/// Plain `Error` (`name = "Error"`) matching `new Error(message)` upstream.
pub fn plain_error(message: impl Into<String>) -> Error {
    Error::named("Error", message)
}

/// Error for malformed RPC input.
pub fn invalid_input(detail: impl Into<String>) -> Error {
    plain_error(format!("Invalid input: {}", detail.into()))
}

/// Returns a required positional argument as JSON.
pub fn required_arg(args: &[&Value], index: usize, name: &str) -> Result<Json, Error> {
    match args.get(index) {
        Some(Value::Undefined) | Some(Value::Null) | None => {
            Err(plain_error(format!("Missing argument: {name}")))
        }
        Some(value) => Ok(value_to_json(value)),
    }
}

/// Returns an optional positional argument as JSON (`undefined` / `null` -> `None`).
pub fn optional_arg(args: &[&Value], index: usize) -> Option<Json> {
    match args.get(index) {
        None | Some(Value::Undefined) | Some(Value::Null) => None,
        Some(value) => Some(value_to_json(value)),
    }
}

/// Requires a JSON object.
pub fn expect_object<'a>(value: &'a Json, name: &str) -> Result<&'a Map<String, Json>, Error> {
    value
        .as_object()
        .ok_or_else(|| invalid_input(format!("{name} must be an object")))
}

/// Rejects object fields outside `allowed` (upstream zod `.strict()`).
pub fn reject_unknown_fields(
    object: &Map<String, Json>,
    allowed: &[&str],
    context: &str,
) -> Result<(), Error> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid_input(format!(
                "Unrecognized key(s) in object: {key} ({context})"
            )));
        }
    }
    Ok(())
}

/// Reads an optional non-empty (trimmed) string field.
pub fn optional_nonempty_string(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(invalid_input(format!("{key} must be a non-empty string")));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(invalid_input(format!("{key} must be a string"))),
    }
}

/// Reads an optional string field without requiring non-empty content.
pub fn optional_string(object: &Map<String, Json>, key: &str) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_input(format!("{key} must be a string"))),
    }
}

/// Reads an optional boolean field.
pub fn optional_bool(object: &Map<String, Json>, key: &str) -> Result<Option<bool>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_input(format!("{key} must be a boolean"))),
    }
}

/// Reads a required non-empty trimmed string field.
pub fn required_nonempty_string(
    object: &Map<String, Json>,
    key: &str,
    context: &str,
) -> Result<String, Error> {
    match object.get(key) {
        Some(Json::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
        Some(Json::String(_)) => Err(invalid_input(format!(
            "{key} must be a non-empty string ({context})"
        ))),
        Some(_) => Err(invalid_input(format!("{key} must be a string ({context})"))),
        None => Err(invalid_input(format!("{key} is required ({context})"))),
    }
}

/// Reads a required string field (may be empty).
pub fn required_string(
    object: &Map<String, Json>,
    key: &str,
    context: &str,
) -> Result<String, Error> {
    match object.get(key) {
        Some(Json::String(text)) => Ok(text.clone()),
        Some(_) => Err(invalid_input(format!("{key} must be a string ({context})"))),
        None => Err(invalid_input(format!("{key} is required ({context})"))),
    }
}

/// Reads a required non-empty string array field.
pub fn required_nonempty_string_array(
    object: &Map<String, Json>,
    key: &str,
    context: &str,
) -> Result<Vec<String>, Error> {
    let value = object
        .get(key)
        .ok_or_else(|| invalid_input(format!("{key} is required ({context})")))?;
    string_array(value, key, context)
}

/// Parses a JSON array of non-empty strings.
pub fn string_array(value: &Json, name: &str, context: &str) -> Result<Vec<String>, Error> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid_input(format!("{name} must be an array ({context})")))?;
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Json::String(text) if !text.trim().is_empty() => result.push(text.clone()),
            _ => {
                return Err(invalid_input(format!(
                    "{name} must contain non-empty strings ({context})"
                )))
            }
        }
    }
    Ok(result)
}

/// Parses a UUID string (upstream `z.string().uuid()`).
pub fn parse_uuid_string(value: &Json, name: &str) -> Result<String, Error> {
    match value {
        Json::String(text) => {
            uuid::Uuid::parse_str(text)
                .map_err(|_| invalid_input(format!("{name} must be a UUID")))?;
            Ok(text.clone())
        }
        _ => Err(invalid_input(format!("{name} must be a UUID string"))),
    }
}

/// Generates a random UUID v4 string.
pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}
