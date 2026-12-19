//! Wire helpers shared by the channel handlers.
//!
//! Upstream `ProxyChannel.fromService` forwards `channel.call(method, args)` to
//! `service[method](...args)`, so the RPC argument value is normally an array of
//! positional arguments. Results are plain JSON values (`Value::Undefined` for
//! `void`), unknown methods return `Method not found: <command>` and unknown
//! events return `Event not found: <event>`.

use serde_json::{Map, Number, Value as Json};
use witcode_rpc::{Error, Value};

use crate::error::ServiceError;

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
    optional_arg(args, index).ok_or_else(|| Error::new(format!("Missing argument: {name}")))
}

/// Converts a wire `Value` into a `serde_json::Value`.
pub fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => {
            // The wire value only has 32-bit integers, so larger JS-safe integer
            // timestamps travel as floats. Normalize integral values back to JSON
            // integers so numeric results keep their integer representation.
            if inner.is_finite() && inner.fract() == 0.0 && inner.abs() <= 9_007_199_254_740_991.0 {
                Json::Number(Number::from(*inner as i64))
            } else {
                Number::from_f64(*inner)
                    .map(Json::Number)
                    .unwrap_or(Json::Null)
            }
        }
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

/// Converts a JSON object into an ordered wire object (preserving key order
/// only where callers care; serde_json maps are sorted by default).
pub fn json_object(pairs: Vec<(&str, Json)>) -> Json {
    let mut map = Map::new();
    for (key, value) in pairs {
        map.insert(key.to_owned(), value);
    }
    Json::Object(map)
}

pub fn service_error_to_rpc(error: ServiceError) -> Error {
    error.into()
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

pub fn json_type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// Requires an argument to be a string (returning the raw, untrimmed value).
pub fn string_arg(value: &Value, name: &str) -> Result<String, Error> {
    match value {
        Value::String(text) => Ok(text.clone()),
        other => Err(Error::new(format!(
            "{name} must be a string (got {})",
            json_type_name(&value_to_json(other))
        ))),
    }
}

/// Requires a positional argument to be a string.
pub fn required_string_arg(args: &[&Value], index: usize, name: &str) -> Result<String, Error> {
    let value = required_arg(args, index, name)?;
    string_arg(value, name)
}

/// Optional string argument: `undefined`/`null`/missing becomes `None`.
pub fn optional_string_arg(
    args: &[&Value],
    index: usize,
    name: &str,
) -> Result<Option<String>, Error> {
    match optional_arg(args, index) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => string_arg(value, name).map(Some),
    }
}

/// Requires a positional argument to be a JSON object; returns the converted
/// `serde_json::Value` so callers can validate fields.
pub fn object_arg(value: &Value, name: &str) -> Result<Json, Error> {
    let json = value_to_json(value);
    if json.is_object() {
        Ok(json)
    } else {
        Err(Error::new(format!(
            "{name} must be an object (got {})",
            json_type_name(&json)
        )))
    }
}

pub fn json_f64(value: &Json) -> Option<f64> {
    value.as_f64().or_else(|| value.as_i64().map(|v| v as f64))
}

pub fn json_integer(value: &Json) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return Some(integer);
    }
    if let Some(integer) = value.as_u64() {
        return i64::try_from(integer).ok();
    }
    let float = value.as_f64()?;
    if float.is_finite() && float.fract() == 0.0 && float.abs() <= 9_007_199_254_740_991.0 {
        Some(float as i64)
    } else {
        None
    }
}
