//! JSON number helpers matching JavaScript's `JSON.stringify` output (whole
//! numbers serialize without a fractional part) and loose numeric parsing.

use serde_json::{Number, Value as Json};

pub fn js_num(value: f64) -> Json {
    if !value.is_finite() {
        return Json::Null;
    }
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        Json::Number(Number::from(value as i64))
    } else {
        Number::from_f64(value)
            .map(Json::Number)
            .unwrap_or(Json::Null)
    }
}

#[allow(dead_code)]
pub fn js_num_opt(value: Option<f64>) -> Json {
    match value {
        Some(value) if value.is_finite() => js_num(value),
        _ => Json::Null,
    }
}

#[allow(dead_code)]
pub fn js_nullable_num(value: Option<f64>) -> Json {
    js_num_opt(value)
}

pub fn number_from_json(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Number(number) => number.as_f64().filter(|value| value.is_finite()),
        Json::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
        }
        _ => None,
    }
}

/// `toFiniteNumber` from the upstream monitor mapper: numbers or numeric
/// strings only; everything else becomes `None`.
pub fn to_finite_number(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Number(number) => number.as_f64().filter(|value| value.is_finite()),
        Json::String(text) if !text.trim().is_empty() => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite()),
        _ => None,
    }
}

pub fn truthy(value: Option<&Json>) -> bool {
    match value {
        None | Some(Json::Null) => false,
        Some(Json::Bool(flag)) => *flag,
        Some(Json::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Some(Json::String(text)) => !text.is_empty(),
        Some(Json::Array(items)) => !items.is_empty(),
        Some(Json::Object(_)) => true,
    }
}

#[allow(dead_code)]
pub fn json_string_array(value: Option<&Json>) -> Vec<String> {
    value
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Json::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn json_number_array_lenient(value: Option<&Json>) -> Vec<Json> {
    value
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| match item {
                    Json::Number(number) => Json::Number(number.clone()),
                    _ => Json::Number(Number::from(0)),
                })
                .collect()
        })
        .unwrap_or_default()
}
