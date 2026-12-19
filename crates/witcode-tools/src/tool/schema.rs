//! Minimal JSON Schema validator for tool input boundaries.
//! Ported in spirit from `core/src/tool/json-schema.ts`: enough for the schemas
//! declared by built-in tools (type, properties, required, additionalProperties,
//! enum, const, items, min/max, minLength/maxLength, pattern, anyOf/oneOf).

use serde_json::Value;

pub struct SchemaValidationResult {
    pub valid: bool,
    pub errors: Vec<String>,
}

impl SchemaValidationResult {
    pub fn ok() -> Self {
        Self {
            valid: true,
            errors: Vec::new(),
        }
    }
}

pub fn validate_json_schema_value(value: &Value, schema: Option<&Value>) -> SchemaValidationResult {
    let Some(schema) = schema else {
        return SchemaValidationResult::ok();
    };
    let Some(schema_obj) = schema.as_object() else {
        return SchemaValidationResult::ok();
    };
    if schema_obj.is_empty() {
        return SchemaValidationResult::ok();
    }
    let mut errors = Vec::new();
    validate_node(value, schema_obj, "$", &mut errors);
    SchemaValidationResult {
        valid: errors.is_empty(),
        errors,
    }
}

fn validate_node(
    value: &Value,
    schema: &serde_json::Map<String, Value>,
    path: &str,
    errors: &mut Vec<String>,
) {
    // Union checks (anyOf / oneOf), matching upstream behavior of running both when present.
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = schema.get(key) {
            let matches = branches
                .iter()
                .filter(|branch| {
                    if let Some(obj) = branch.as_object() {
                        let mut branch_errors = Vec::new();
                        validate_node(value, obj, path, &mut branch_errors);
                        branch_errors.is_empty()
                    } else {
                        true
                    }
                })
                .count();
            let ok = if key == "anyOf" {
                matches >= 1
            } else {
                matches == 1
            };
            if !ok {
                errors.push(format!("{path} does not match {key} schema"));
            }
        }
    }

    let mut value_constraint_failed = false;
    if let Some(expected) = schema.get("const") {
        if !json_equal(value, expected) {
            errors.push(format!(
                "{path} must be {}",
                serde_json::to_string(expected).unwrap_or_default()
            ));
            value_constraint_failed = true;
        }
    }
    if let Some(Value::Array(enum_values)) = schema.get("enum") {
        if !enum_values
            .iter()
            .any(|candidate| json_equal(value, candidate))
        {
            errors.push(format!("{path} must be one of enum values"));
            value_constraint_failed = true;
        }
    }

    if let Some(schema_type) = schema.get("type") {
        let matches = match schema_type {
            Value::String(single) => matches_type(value, single),
            Value::Array(list) => list
                .iter()
                .filter_map(Value::as_str)
                .any(|single| matches_type(value, single)),
            _ => true,
        };
        if !matches {
            if !value_constraint_failed {
                if let Some(list) = schema_type.as_array() {
                    let allowed: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
                    errors.push(format!(
                        "{path} must be one of types {}",
                        allowed.join(", ")
                    ));
                } else {
                    errors.push(format!(
                        "{path} must be {}",
                        schema_type.as_str().unwrap_or("valid type")
                    ));
                }
            }
            return;
        }
    }

    match value {
        Value::String(text) => {
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64) {
                if (text.chars().count() as u64) < min {
                    errors.push(format!("{path} must contain at least {min} character(s)"));
                }
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_u64) {
                if (text.chars().count() as u64) > max {
                    errors.push(format!("{path} must contain at most {max} character(s)"));
                }
            }
            if let Some(Value::String(pattern)) = schema.get("pattern") {
                if let Ok(regex) = regex::Regex::new(pattern) {
                    if !regex.is_match(text) {
                        errors.push(format!("{path} must match pattern {pattern}"));
                    }
                }
            }
        }
        Value::Number(number) => {
            let numeric = number.as_f64().unwrap_or(0.0);
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
                if numeric < min {
                    errors.push(format!("{path} must be >= {min}"));
                }
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
                if numeric > max {
                    errors.push(format!("{path} must be <= {max}"));
                }
            }
            if let Some(min) = schema.get("exclusiveMinimum").and_then(Value::as_f64) {
                if numeric <= min {
                    errors.push(format!("{path} must be > {min}"));
                }
            }
            if schema.get("integer").and_then(Value::as_bool) == Some(true)
                && number.as_i64().is_none()
                && number.as_u64().is_none()
            {
                errors.push(format!("{path} must be an integer"));
            }
        }
        Value::Array(items) => {
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64) {
                if (items.len() as u64) < min {
                    errors.push(format!("{path} must contain at least {min} item(s)"));
                }
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64) {
                if (items.len() as u64) > max {
                    errors.push(format!("{path} must contain at most {max} item(s)"));
                }
            }
            if let Some(item_schema) = schema.get("items").and_then(Value::as_object) {
                for (index, item) in items.iter().enumerate() {
                    validate_node(item, item_schema, &format!("{path}[{index}]"), errors);
                }
            }
        }
        Value::Object(map) => {
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(key) {
                        errors.push(format!("{path}.{key} is required"));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            let additional = schema.get("additionalProperties");
            for (key, entry) in map {
                if let Some(prop_schema) = properties.and_then(|props| props.get(key)) {
                    if let Some(prop_obj) = prop_schema.as_object() {
                        validate_node(entry, prop_obj, &format!("{path}.{key}"), errors);
                    }
                } else if additional == Some(&Value::Bool(false)) {
                    errors.push(format!("{path}.{key} is not allowed"));
                }
            }
        }
        _ => {}
    }
}

fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

fn matches_type(value: &Value, schema_type: &str) -> bool {
    match schema_type {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "string" => value.is_string(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_required_types_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "minLength": 1},
                "limit": {"type": "integer", "minimum": 1}
            },
            "required": ["file_path"],
            "additionalProperties": false
        });
        assert!(validate_json_schema_value(&json!({"file_path": "/a"}), Some(&schema)).valid);
        let missing = validate_json_schema_value(&json!({}), Some(&schema));
        assert!(!missing.valid);
        assert!(missing
            .errors
            .iter()
            .any(|e| e.contains("file_path is required")));
        let extra = validate_json_schema_value(&json!({"file_path": "/a", "x": 1}), Some(&schema));
        assert!(!extra.valid);
        assert!(extra.errors.iter().any(|e| e.contains("x is not allowed")));
        let bad_type = validate_json_schema_value(&json!({"file_path": 1}), Some(&schema));
        assert!(!bad_type.valid);
    }

    #[test]
    fn validates_enums_and_arrays() {
        let schema = json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string"},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                        },
                        "required": ["content", "status"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["todos"],
            "additionalProperties": false
        });
        let ok = validate_json_schema_value(
            &json!({"todos": [{"content": "x", "status": "in_progress"}]}),
            Some(&schema),
        );
        assert!(ok.valid, "{:?}", ok.errors);
        let bad = validate_json_schema_value(
            &json!({"todos": [{"content": "x", "status": "bogus"}]}),
            Some(&schema),
        );
        assert!(!bad.valid);
    }
}
