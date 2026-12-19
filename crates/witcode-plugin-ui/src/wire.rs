//! Wire helpers shared by the four channel handlers.
//!
//! Mirrors upstream `ProxyChannel.fromService` conventions: the RPC `arg` value
//! is a positional argument array, results are plain JS values (JSON fallback
//! encoding) or `Value::Undefined` for `void`.

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Number, Value as Json};
use witcode_rpc::{Error, Value};

use crate::error::{invalid_params, plain};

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
        Some(Value::Null) => None,
        Some(value) => Some(value),
    }
}

/// Returns a required positional argument or a structured RPC error.
pub fn required_arg<'a>(args: &[&'a Value], index: usize, name: &str) -> Result<&'a Value, Error> {
    match args.get(index) {
        None | Some(Value::Undefined) | Some(Value::Null) => {
            Err(plain(format!("Missing argument: {name}")))
        }
        Some(value) => Ok(value),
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
                // JSON.stringify omits undefined object properties.
                if matches!(entry, Value::Undefined) {
                    continue;
                }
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

/// Serializes a typed result into a wire value.
pub fn to_wire<T: Serialize>(value: &T) -> Result<Value, Error> {
    let json = serde_json::to_value(value)
        .map_err(|error| plain(format!("Unable to serialize result: {error}")))?;
    Ok(json_to_value(json))
}

/// Parses a required object argument into a typed parameter struct.
pub fn parse_param<T: DeserializeOwned>(
    method: &str,
    args: &[&Value],
    index: usize,
    name: &str,
) -> Result<T, Error> {
    let value = required_arg(args, index, name)?;
    let json = value_to_json(value);
    serde_json::from_value(json).map_err(|error| invalid_params(method, error.to_string()))
}

/// Parses an already-converted JSON value into a typed struct.
pub fn parse_json<T: DeserializeOwned>(method: &str, value: Json) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|error| invalid_params(method, error.to_string()))
}
