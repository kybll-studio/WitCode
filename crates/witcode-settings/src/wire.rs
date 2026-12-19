//! Wire helpers shared by the channel handlers.
//!
//! The upstream `ProxyChannel.fromService` forwards `channel.call(method, args)` to
//! `service[method](...args)`, so the RPC argument value is normally an array of
//! positional arguments. Results are plain JS values that the `@witcode/rpc` serializer
//! encodes as JSON fallback (objects/arrays/primitives) or `undefined` for `void`.

use serde_json::{Map, Number, Value as Json};
use witcode_rpc::{Error, Value};

/// Returns the positional arguments carried by an RPC `call` argument value.
///
/// `Array` maps directly to the positional argument list; `Undefined`/`Null` mean
/// "no arguments" (a zero-argument method); any other value is treated as a single
/// positional argument for tolerant direct channel calls.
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

/// Converts a `serde_json::Value` error into a structured RPC error.
pub fn json_error(message: impl Into<String>) -> Error {
    Error::new(format!("Invalid JSON payload: {}", message.into()))
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

/// Structured error for a contract method deliberately left unimplemented.
pub fn not_implemented(channel: &str, command: &str) -> Error {
    Error::named(
        "NotImplemented",
        format!("Method not implemented: {channel}.{command}"),
    )
    .with_kind("not_implemented")
}

/// Requires an argument to be a string (returning the raw, untrimmed value).
pub fn string_arg(value: &Value, name: &str) -> Result<String, Error> {
    match value {
        Value::String(text) => Ok(text.clone()),
        other => {
            let json = value_to_json(other);
            let type_name = match json {
                Json::Null => "null",
                Json::Bool(_) => "boolean",
                Json::Number(_) => "number",
                Json::String(_) => "string",
                Json::Array(_) => "array",
                Json::Object(_) => "object",
            };
            Err(Error::new(format!(
                "{name} must be a string (got {type_name})"
            )))
        }
    }
}

/// Converts a JSON number to a f64 using JS-like semantics.
pub fn json_f64(value: &Json) -> Option<f64> {
    value.as_f64().or_else(|| value.as_i64().map(|v| v as f64))
}

/// Converts a JSON number to an integer following JS `Number.isInteger` semantics.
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
