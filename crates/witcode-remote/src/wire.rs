//! Wire helpers: positional RPC argument parsing and JSON conversion.
//!
//! Mirrors upstream `ProxyChannel.fromService`: `call` receives a positional
//! argument array, results are JSON values (`Value::Undefined` for `void`),
//! unknown methods return `Method not found: <command>` and unknown events
//! return `Event not found: <event>`.

use serde_json::{Map, Number, Value as Json};
use witcode_rpc::{Error, Value};

pub fn args_from_value(arg: &Value) -> Vec<&Value> {
    match arg {
        Value::Array(items) => items.iter().collect(),
        Value::Undefined | Value::Null => Vec::new(),
        other => vec![other],
    }
}

pub fn optional_arg<'a>(args: &[&'a Value], index: usize) -> Option<&'a Value> {
    match args.get(index) {
        None | Some(Value::Undefined) => None,
        Some(value) => Some(value),
    }
}

pub fn required_arg<'a>(args: &[&'a Value], index: usize, name: &str) -> Result<&'a Value, Error> {
    optional_arg(args, index).ok_or_else(|| Error::new(format!("Missing argument: {name}")))
}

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

pub fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

pub fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

pub fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

pub fn string_arg(value: &Value, name: &str) -> Result<String, Error> {
    match value {
        Value::String(text) => Ok(text.clone()),
        other => Err(Error::new(format!(
            "{name} must be a string (got {})",
            json_type_name(&value_to_json(other))
        ))),
    }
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

pub fn optional_json_arg(args: &[&Value], index: usize) -> Result<Option<Json>, Error> {
    match optional_arg(args, index) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(value_to_json(value))),
    }
}
