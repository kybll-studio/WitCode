//! CUA permission onboarding bridge (`openCuaPermissionOnboarding`,
//! `cancelCuaPermissionOnboarding`, `prepareCuaHelperPermissionDrag`,
//! `startCuaHelperPermissionDrag`).
//!
//! Upstream WitCode's CUA accessibility / screen-recording onboarding and Helper.app drag flow are
//! macOS-only. This Tauri desktop build implements no macOS TCC/Helper permission surface on any
//! platform (including macOS builds), so every call honestly reports that the capability is not
//! implemented in this desktop build and never pretends a settings page was opened or a Helper
//! app was staged. Error text must not claim a platform restriction that does not apply here.

use serde_json::{json, Value};

/// Maximum length of an opaque renderer operation id (aligned with the shared 128-char id cap).
const MAX_OPERATION_ID_CHARS: usize = 128;
/// The contract only defines two permission kinds; reject oversized/duplicate lists early.
const MAX_REQUIRED_PERMISSIONS: usize = 2;
/// Bound untrusted values echoed into error strings (logs/diagnostics/UI toasts).
const MAX_ERROR_ECHO_CHARS: usize = 64;

const ONBOARDING_UNAVAILABLE: &str =
    "CUA permission onboarding is not implemented in this desktop build";
const HELPER_DRAG_UNAVAILABLE: &str =
    "CUA helper permission drag is not implemented in this desktop build";

fn bounded_echo(raw: &str) -> String {
    let mut echoed: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_ERROR_ECHO_CHARS)
        .collect();
    if raw.chars().count() > MAX_ERROR_ECHO_CHARS {
        echoed.push_str("...");
    }
    echoed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CuaPermissionKind {
    Accessibility,
    ScreenRecording,
}

impl CuaPermissionKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "accessibility" => Some(Self::Accessibility),
            "screen_recording" => Some(Self::ScreenRecording),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accessibility => "accessibility",
            Self::ScreenRecording => "screen_recording",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CuaPermissionOnboardingOptions {
    pub operation_id: Option<String>,
    pub initial_permission: Option<CuaPermissionKind>,
    pub required_permissions: Option<Vec<CuaPermissionKind>>,
}

fn invalid(detail: &str) -> String {
    format!("invalid arguments for openCuaPermissionOnboarding: {detail}")
}

/// Parses `openCuaPermissionOnboarding(options?)` arguments strictly.
pub fn parse_onboarding_args(
    args: &[Value],
) -> Result<Option<CuaPermissionOnboardingOptions>, String> {
    if args.len() > 1 {
        return Err(invalid("expected at most one options argument"));
    }
    let value = match args.first() {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let Some(object) = value.as_object() else {
        return Err(invalid("options must be an object"));
    };
    const ALLOWED: [&str; 3] = ["operationId", "initialPermission", "requiredPermissions"];
    if let Some(unknown) = object.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
        return Err(invalid(&format!(
            "unknown field '{}'",
            bounded_echo(unknown)
        )));
    }
    let operation_id = match object.get("operationId") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => {
            return Err(invalid("operationId must not be empty"))
        }
        Some(Value::String(value)) if value.chars().count() > MAX_OPERATION_ID_CHARS => {
            return Err(invalid("operationId must not exceed 128 characters"))
        }
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(invalid("operationId must be a string")),
    };
    let initial_permission = match object.get("initialPermission") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => Some(CuaPermissionKind::parse(raw).ok_or_else(|| {
            invalid("initialPermission must be accessibility or screen_recording")
        })?),
        Some(_) => {
            return Err(invalid(
                "initialPermission must be accessibility or screen_recording",
            ))
        }
    };
    let required_permissions = match object.get("requiredPermissions") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            if items.len() > MAX_REQUIRED_PERMISSIONS {
                return Err(invalid(
                    "requiredPermissions must not contain more than 2 entries",
                ));
            }
            let mut kinds = Vec::with_capacity(items.len());
            for item in items {
                let raw = item.as_str().ok_or_else(|| {
                    invalid("requiredPermissions must be an array of permission kinds")
                })?;
                let kind = CuaPermissionKind::parse(raw).ok_or_else(|| {
                    invalid("requiredPermissions contains an unsupported permission")
                })?;
                if kinds.contains(&kind) {
                    return Err(invalid("requiredPermissions must not contain duplicates"));
                }
                kinds.push(kind);
            }
            Some(kinds)
        }
        Some(_) => {
            return Err(invalid(
                "requiredPermissions must be an array of permission kinds",
            ))
        }
    };
    Ok(Some(CuaPermissionOnboardingOptions {
        operation_id,
        initial_permission,
        required_permissions,
    }))
}

/// Honest unavailable result for `openCuaPermissionOnboarding` (contract shape).
pub fn unsupported_onboarding_result() -> Value {
    json!({
        "success": false,
        "error": ONBOARDING_UNAVAILABLE,
    })
}

/// Honest unavailable result for `prepareCuaHelperPermissionDrag` (contract shape).
pub fn unsupported_prepare_drag_result() -> Value {
    json!({
        "success": false,
        "error": HELPER_DRAG_UNAVAILABLE,
    })
}

/// Explicit error for the fire-and-forget `cancelCuaPermissionOnboarding` call.
pub fn cancel_unavailable_error(operation_id: &str) -> String {
    format!(
        "CUA permission onboarding cancel is unavailable: {ONBOARDING_UNAVAILABLE} (operationId: {})",
        bounded_echo(operation_id)
    )
}

/// Explicit error for the fire-and-forget `startCuaHelperPermissionDrag` call.
pub fn start_drag_unavailable_error() -> String {
    format!("CUA helper permission drag is unavailable: {HELPER_DRAG_UNAVAILABLE}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onboarding_options_parse_strictly() {
        assert_eq!(parse_onboarding_args(&[]).unwrap(), None);
        assert_eq!(parse_onboarding_args(&[Value::Null]).unwrap(), None);
        assert_eq!(
            parse_onboarding_args(&[json!({
                "operationId": null,
                "initialPermission": null,
                "requiredPermissions": null
            })])
            .unwrap(),
            Some(CuaPermissionOnboardingOptions::default())
        );
        assert_eq!(
            parse_onboarding_args(&[json!({
                "operationId": "op-1",
                "initialPermission": "screen_recording",
                "requiredPermissions": ["accessibility", "screen_recording"]
            })])
            .unwrap(),
            Some(CuaPermissionOnboardingOptions {
                operation_id: Some("op-1".to_owned()),
                initial_permission: Some(CuaPermissionKind::ScreenRecording),
                required_permissions: Some(vec![
                    CuaPermissionKind::Accessibility,
                    CuaPermissionKind::ScreenRecording,
                ]),
            })
        );
        let max_operation_id = "a".repeat(MAX_OPERATION_ID_CHARS);
        assert_eq!(
            parse_onboarding_args(&[json!({ "operationId": max_operation_id })])
                .unwrap()
                .unwrap()
                .operation_id,
            Some(max_operation_id)
        );
        for bad in [
            json!("accessibility"),
            json!({ "extra": true }),
            json!({ "operationId": "" }),
            json!({ "operationId": 1 }),
            json!({ "operationId": "a".repeat(MAX_OPERATION_ID_CHARS + 1) }),
            json!({ "initialPermission": "camera" }),
            json!({ "requiredPermissions": "accessibility" }),
            json!({ "requiredPermissions": ["accessibility", "camera"] }),
            json!({ "requiredPermissions": [1] }),
            json!({ "requiredPermissions": ["accessibility", "accessibility"] }),
            json!({ "requiredPermissions": ["accessibility", "screen_recording", "accessibility"] }),
        ] {
            assert!(
                parse_onboarding_args(std::slice::from_ref(&bad)).is_err(),
                "expected rejection for {bad}"
            );
        }
        // Extra positional arguments are rejected instead of silently ignored.
        assert!(
            parse_onboarding_args(&[json!({ "operationId": "op-1" }), json!("extra")]).is_err()
        );
        assert!(parse_onboarding_args(&[Value::Null, Value::Null]).is_err());
    }

    #[test]
    fn unsupported_results_are_honest_contract_shapes() {
        let onboarding = unsupported_onboarding_result();
        assert_eq!(onboarding["success"], json!(false));
        let onboarding_error = onboarding["error"].as_str().unwrap();
        assert!(onboarding_error.contains("not implemented in this desktop build"));
        assert!(!onboarding_error.contains("only supported on macOS"));

        let drag = unsupported_prepare_drag_result();
        assert_eq!(drag["success"], json!(false));
        let drag_result_error = drag["error"].as_str().unwrap();
        assert!(drag_result_error.contains("not implemented in this desktop build"));
        assert!(!drag_result_error.contains("only supported on macOS"));

        let cancel = cancel_unavailable_error("op-1");
        assert!(cancel.contains("op-1"));
        assert!(cancel.contains("not implemented in this desktop build"));
        assert!(!cancel.contains("only supported on macOS"));

        let drag_error = start_drag_unavailable_error();
        assert!(drag_error.contains("not implemented in this desktop build"));
        assert!(!drag_error.contains("only supported on macOS"));
    }

    #[test]
    fn error_echoes_are_bounded_and_sanitized() {
        let long = format!("op\n\t{}", "x".repeat(500));
        let cancel = cancel_unavailable_error(&long);
        assert!(cancel.contains("op  "));
        assert!(
            cancel.len() < 300,
            "error was not bounded: {}",
            cancel.len()
        );
        assert!(!cancel.chars().any(char::is_control));

        let mut object = serde_json::Map::new();
        object.insert(format!("unknown-{}", "z".repeat(500)), json!(true));
        let error = parse_onboarding_args(&[Value::Object(object)]).unwrap_err();
        assert!(error.len() < 300, "error was not bounded: {}", error.len());
        assert!(!error.chars().any(char::is_control));
    }
}
