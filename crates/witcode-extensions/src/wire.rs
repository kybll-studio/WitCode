//! Wire-value conversion, positional argument parsing and error helpers shared by the five
//! extension-family service channels.

use serde::Serialize;
use serde_json::{Map, Value as Json};
use witcode_rpc::{Error, Value};

/// Converts the `arg` of an RPC `call` into positional arguments.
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
        Value::Int(inner) => Json::Number((*inner).into()),
        Value::Float(inner) => serde_json::Number::from_f64(*inner)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number((*byte).into()))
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

/// Converts JSON into a wire value.
pub fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

/// Serializes a typed result into a wire value.
pub fn to_wire<T: Serialize>(value: &T) -> Result<Value, Error> {
    let json = serde_json::to_value(value).map_err(|error| Error::new(error.to_string()))?;
    Ok(json_to_value(json))
}

/// Serializes a JSON result into a wire value.
pub fn json_result(value: Json) -> Value {
    json_to_value(value)
}

/// Void result (wire `undefined`).
pub fn void_result() -> Value {
    Value::Undefined
}

/// Upstream `ProxyChannel` error for an unknown method.
pub fn method_not_found(command: &str) -> Error {
    Error::new(format!("Method not found: {command}"))
}

/// Upstream `ProxyChannel` error for an unknown event.
pub fn event_not_found(event: &str) -> Error {
    Error::new(format!("Event not found: {event}"))
}

/// Extension host error carrying the upstream `ExtensionError` name and structured code.
pub fn ext_error(code: &str, message: impl Into<String>) -> Error {
    Error::named("ExtensionError", message.into())
        .with_code(code)
        .with_data(Json::Object({
            let mut map = Map::new();
            map.insert("code".to_owned(), Json::String(code.to_owned()));
            map
        }))
}

/// Plain error with a message.
pub fn plain_error(message: impl Into<String>) -> Error {
    Error::new(message)
}

fn type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// Returns the first positional argument as a JSON object (or an empty object when the argument
/// is missing/undefined/null).
pub fn input_object(arg: &Value, method: &str) -> Result<Map<String, Json>, Error> {
    let args = args_from_value(arg);
    let Some(first) = args.first() else {
        return Ok(Map::new());
    };
    let json = value_to_json(first);
    match json {
        Json::Null => Ok(Map::new()),
        Json::Object(map) => Ok(map),
        other => Err(Error::new(format!(
            "{method}: expected an object argument, got {}",
            type_name(&other)
        ))),
    }
}

/// Returns the first positional argument as a JSON value (null when missing).
pub fn first_arg_json(arg: &Value, _method: &str) -> Json {
    let args = args_from_value(arg);
    args.first()
        .map(|value| value_to_json(value))
        .unwrap_or(Json::Null)
}

/// Requires a non-empty string field.
pub fn req_str(map: &Map<String, Json>, key: &str, method: &str) -> Result<String, Error> {
    match map.get(key) {
        Some(Json::String(value)) if !value.is_empty() => Ok(value.clone()),
        Some(Json::String(_)) => Err(Error::new(format!(
            "{method}: field '{key}' must not be empty"
        ))),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be a string, got {}",
            type_name(other)
        ))),
        None => Err(Error::new(format!(
            "{method}: missing required field '{key}'"
        ))),
    }
}

/// Requires a string field (empty allowed).
pub fn req_any_str(map: &Map<String, Json>, key: &str, method: &str) -> Result<String, Error> {
    match map.get(key) {
        Some(Json::String(value)) => Ok(value.clone()),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be a string, got {}",
            type_name(other)
        ))),
        None => Err(Error::new(format!(
            "{method}: missing required field '{key}'"
        ))),
    }
}

/// Optional string field; wrong types are rejected.
pub fn opt_str(map: &Map<String, Json>, key: &str, method: &str) -> Result<Option<String>, Error> {
    match map.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) => Ok(Some(value.clone())),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be a string, got {}",
            type_name(other)
        ))),
    }
}

/// Requires a boolean field.
pub fn req_bool(map: &Map<String, Json>, key: &str, method: &str) -> Result<bool, Error> {
    match map.get(key) {
        Some(Json::Bool(value)) => Ok(*value),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be a boolean, got {}",
            type_name(other)
        ))),
        None => Err(Error::new(format!(
            "{method}: missing required field '{key}'"
        ))),
    }
}

/// Optional boolean field.
pub fn opt_bool(map: &Map<String, Json>, key: &str, method: &str) -> Result<Option<bool>, Error> {
    match map.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be a boolean, got {}",
            type_name(other)
        ))),
    }
}

/// Requires an object field.
pub fn req_object<'a>(
    map: &'a Map<String, Json>,
    key: &str,
    method: &str,
) -> Result<&'a Map<String, Json>, Error> {
    match map.get(key) {
        Some(Json::Object(value)) => Ok(value),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be an object, got {}",
            type_name(other)
        ))),
        None => Err(Error::new(format!(
            "{method}: missing required field '{key}'"
        ))),
    }
}

/// Requires a non-negative integer field that fits in `u64`.
pub fn req_u64(map: &Map<String, Json>, key: &str, method: &str) -> Result<u64, Error> {
    match map.get(key) {
        Some(Json::Number(number)) => number.as_u64().ok_or_else(|| {
            Error::new(format!(
                "{method}: field '{key}' must be a non-negative integer"
            ))
        }),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be a non-negative integer, got {}",
            type_name(other)
        ))),
        None => Err(Error::new(format!(
            "{method}: missing required field '{key}'"
        ))),
    }
}

/// Optional non-negative integer field.
pub fn opt_u64(map: &Map<String, Json>, key: &str, method: &str) -> Result<Option<u64>, Error> {
    match map.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => number.as_u64().map(Some).ok_or_else(|| {
            Error::new(format!(
                "{method}: field '{key}' must be a non-negative integer"
            ))
        }),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be a non-negative integer, got {}",
            type_name(other)
        ))),
    }
}

/// Validates a `configScope`-like scope value (`user` or `workspace`).
pub fn parse_scope_field(
    map: &Map<String, Json>,
    key: &str,
    method: &str,
) -> Result<Option<String>, Error> {
    match opt_str(map, key, method)? {
        None => Ok(None),
        Some(value) if value == "user" || value == "workspace" => Ok(Some(value)),
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be 'user' or 'workspace', got '{other}'"
        ))),
    }
}

/// Validates a non-empty string array field when present.
pub fn opt_str_array(
    map: &Map<String, Json>,
    key: &str,
    method: &str,
) -> Result<Option<Vec<String>>, Error> {
    match map.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(text) if !text.is_empty() => out.push(text.clone()),
                    _ => {
                        return Err(Error::new(format!(
                            "{method}: field '{key}' must be an array of non-empty strings"
                        )))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(other) => Err(Error::new(format!(
            "{method}: field '{key}' must be an array, got {}",
            type_name(other)
        ))),
    }
}
