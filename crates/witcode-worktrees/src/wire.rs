//! Wire helpers shared by the managed-worktree channel handlers.
//!
//! Upstream `ProxyChannel.fromService` forwards `channel.call(method, args)` to
//! `service[method](...args)`, so the RPC argument value is a positional argument
//! array. Results are plain JS values encoded as JSON fallback (`undefined` for
//! `void`).

use serde::de::DeserializeOwned;
use serde::Serialize;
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

/// Returns an optional positional argument that is present and not `undefined`.
pub fn optional_arg<'a>(args: &[&'a Value], index: usize) -> Option<&'a Value> {
    match args.get(index) {
        None | Some(Value::Undefined) => None,
        Some(value) => Some(value),
    }
}

/// Returns a required positional argument or a structured RPC error.
pub fn required_arg<'a>(args: &[&'a Value], index: usize, name: &str) -> Result<&'a Value, Error> {
    optional_arg(args, index).ok_or_else(|| plain_error(format!("Missing argument: {name}")))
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
pub fn to_wire<T: Serialize>(value: &T) -> Result<Value, Error> {
    let json = serde_json::to_value(value)
        .map_err(|error| Error::new(format!("Unable to serialize result: {error}")))?;
    Ok(json_to_value(json))
}

/// Plain `Error` (`name = "Error"`) matching `new Error(message)` upstream.
pub fn plain_error(message: impl Into<String>) -> Error {
    Error::new(message)
}

/// Error for malformed RPC input.
pub fn invalid_input(detail: impl Into<String>) -> Error {
    plain_error(format!("Invalid input: {}", detail.into()))
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    plain_error(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    plain_error(format!("Event not found: {event}"))
}

/// Parses the single object parameter at positional index `index`.
pub fn required_params<T: DeserializeOwned>(
    args: &[&Value],
    index: usize,
    name: &str,
) -> Result<T, Error> {
    let value = required_arg(args, index, name)?;
    let json = value_to_json(value);
    serde_json::from_value(json).map_err(|error| invalid_input(format!("{name}: {error}")))
}

/// Returns a required JSON object argument at positional index `index`.
pub fn required_object(args: &[&Value], index: usize, name: &str) -> Result<Json, Error> {
    let value = required_arg(args, index, name)?;
    let json = value_to_json(value);
    if !json.is_object() {
        return Err(invalid_input(format!("{name} must be an object")));
    }
    Ok(json)
}
