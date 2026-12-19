//! Wire helpers shared by the four channel handlers.
//!
//! The upstream `ProxyChannel.fromService` forwards `channel.call(method, args)`
//! to `service[method](...args)`: the RPC argument value is normally an array of
//! positional arguments (`[]` for zero-argument methods). Results are plain JSON
//! values (`Value::Undefined` for `void`). Unknown methods return
//! `Method not found: <command>` and unknown events return `Event not found: <event>`,
//! matching upstream `ProxyChannel` (never a silent success).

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

/// Checks whether a positional argument is present and not `undefined`.
pub fn optional_arg<'a>(args: &[&'a Value], index: usize) -> Option<&'a Value> {
    match args.get(index) {
        None | Some(Value::Undefined) => None,
        Some(value) => Some(value),
    }
}

/// Returns a required positional argument or a structured RPC error.
pub fn required_arg<'a>(args: &[&'a Value], index: usize, name: &str) -> Result<&'a Value, Error> {
    optional_arg(args, index)
        .filter(|value| !matches!(value, Value::Null))
        .ok_or_else(|| Error::new(format!("Missing argument: {name}")))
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

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

/// Requires an argument to be a string.
pub fn string_arg(value: &Value, name: &str) -> Result<String, Error> {
    match value {
        Value::String(text) => Ok(text.clone()),
        _ => Err(Error::new(format!("{name} must be a string"))),
    }
}

/// Requires an argument to be a boolean.
pub fn bool_arg(value: &Value, name: &str) -> Result<bool, Error> {
    match value {
        Value::Bool(inner) => Ok(*inner),
        _ => Err(Error::new(format!("{name} must be a boolean"))),
    }
}

/// Requires an argument to be an array of strings.
pub fn string_array_arg(value: &Value, name: &str) -> Result<Vec<String>, Error> {
    let items = match value {
        Value::Array(items) => items,
        _ => return Err(Error::new(format!("{name} must be an array of strings"))),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::String(text) => out.push(text.clone()),
            _ => return Err(Error::new(format!("{name} must be an array of strings"))),
        }
    }
    Ok(out)
}

/// Optional JSON argument: absent, `undefined` and `null` all mean "not given".
pub fn optional_json_arg(args: &[&Value], index: usize) -> Option<Json> {
    match optional_arg(args, index) {
        None | Some(Value::Null) => None,
        Some(value) => Some(value_to_json(value)),
    }
}

/// Converts any serializable value into a wire `Value`.
pub fn to_wire<T: serde::Serialize>(value: &T) -> Result<Value, Error> {
    serde_json::to_value(value)
        .map(json_to_value)
        .map_err(|error| Error::new(format!("Unable to serialize result: {error}")))
}

/// Converts a JSON value into a wire `Value`.
pub fn json_result(value: Json) -> Value {
    json_to_value(value)
}

/// Converts a JSON object map into an owned object or errors.
pub fn expect_object(value: &Json, name: &str) -> Result<Map<String, Json>, Error> {
    match value {
        Json::Object(map) => Ok(map.clone()),
        _ => Err(Error::new(format!("{name} must be an object"))),
    }
}

/// Reads an optional boolean property from a JSON object.
pub fn optional_bool_field(object: &Map<String, Json>, key: &str) -> Result<Option<bool>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(Error::new(format!("{key} must be a boolean"))),
    }
}

/// Reads an optional string property from a JSON object.
pub fn optional_string_field(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(Error::new(format!("{key} must be a string"))),
    }
}

/// Reads a required string property from a JSON object.
pub fn required_string_field(object: &Map<String, Json>, key: &str) -> Result<String, Error> {
    match object.get(key) {
        Some(Json::String(value)) => Ok(value.clone()),
        Some(_) => Err(Error::new(format!("{key} must be a string"))),
        None => Err(Error::new(format!("Missing argument: {key}"))),
    }
}
