//! DevTools Protocol allow-list, parameter guards and the typed [`CdpCall`] wrapper.
//!
//! The 22-method allow-list and every parameter guard mirror opencode's
//! `packages/desktop/crates/browser-policy/src/cdp.rs`:
//!
//! - `DOM.getDocument` / `DOM.describeNode` reject `pierce` (frames/shadow roots/extensions).
//! - `DOM.resolveNode`, `Runtime.evaluate` and `Runtime.callFunctionOn` reject explicit execution
//!   context selectors (`contextId`, `executionContextId`, `uniqueContextId`).
//! - `Runtime.evaluate` / `Runtime.callFunctionOn` reject `includeCommandLineAPI`, `userGesture`
//!   and `allowUnsafeEvalBlockedByCSP`.
//! - `Input.dispatchMouseEvent` rejects middle-click paste (`button: "middle"`, `buttons & 4`).
//! - `Input.dispatchKeyEvent` rejects editing commands (`commands`), clipboard/context-menu
//!   shortcuts (Ctrl/Cmd+C/V/X, Shift/Ctrl+Insert, Shift+Delete/F10, ContextMenu) and out-of-range
//!   modifier/key codes.
//! - As a defense-in-depth measure from the WitCode design report, any top-level `command` or `api`
//!   field is rejected for every allow-listed method as well (the protocol spellings `commands`
//!   and `includeCommandLineAPI` are already rejected by the guards above).

use std::str::FromStr;

use serde::de::{Error as DeError, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// The 22 allow-listed DevTools methods.
pub const ALLOWED_CDP_METHODS: [&str; 22] = [
    "DOM.getDocument",
    "DOM.describeNode",
    "Accessibility.getFullAXTree",
    "DOM.enable",
    "DOM.getBoxModel",
    "DOM.getContentQuads",
    "DOM.scrollIntoViewIfNeeded",
    "DOM.focus",
    "DOM.getFrameOwner",
    "DOM.querySelector",
    "DOM.querySelectorAll",
    "Input.insertText",
    "Page.getFrameTree",
    "Page.getLayoutMetrics",
    "Page.captureScreenshot",
    "Page.handleJavaScriptDialog",
    "Runtime.releaseObject",
    "DOM.resolveNode",
    "Input.dispatchMouseEvent",
    "Runtime.evaluate",
    "Runtime.callFunctionOn",
    "Input.dispatchKeyEvent",
];

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CdpPolicyError {
    #[error("DevTools method '{0}' is not permitted in the built-in browser.")]
    MethodNotPermitted(String),
    #[error("DevTools method '{method}' failed parameter guard: {reason}")]
    InvalidParams { method: String, reason: String },
}

impl CdpPolicyError {
    pub fn message(&self) -> String {
        self.to_string()
    }
}

/// Validates a DevTools Protocol call against the 22-method allow-list.
///
/// `engine_has_policy` mirrors opencode: when false (legacy engine without URL policy), only
/// `Accessibility.getFullAXTree`, `Page.captureScreenshot` and guarded `Runtime.evaluate` are
/// admitted.
pub fn check_cdp(method: &str, params: &Value, engine_has_policy: bool) -> Result<(), String> {
    if !engine_has_policy {
        return match method {
            "Accessibility.getFullAXTree" | "Page.captureScreenshot" => Ok(()),
            "Runtime.evaluate" => check_runtime_params(method, params),
            _ => Err(format!(
                "DevTools method '{method}' requires an updated browser engine that enforces URL policy."
            )),
        };
    }
    check_common_params(method, params)?;
    match method {
        "DOM.getDocument" | "DOM.describeNode" => check_no_pierce(method, params),
        "Accessibility.getFullAXTree"
        | "DOM.enable"
        | "DOM.getBoxModel"
        | "DOM.getContentQuads"
        | "DOM.scrollIntoViewIfNeeded"
        | "DOM.focus"
        | "DOM.getFrameOwner"
        | "DOM.querySelector"
        | "DOM.querySelectorAll"
        | "Input.insertText"
        | "Page.getFrameTree"
        | "Page.getLayoutMetrics"
        | "Page.captureScreenshot"
        | "Page.handleJavaScriptDialog"
        | "Runtime.releaseObject" => Ok(()),
        "DOM.resolveNode" => check_no_context_params(method, params),
        "Input.dispatchMouseEvent" => check_mouse_params(params),
        "Runtime.evaluate" | "Runtime.callFunctionOn" => check_runtime_params(method, params),
        "Input.dispatchKeyEvent" => check_key_params(params),
        _ => Err(format!(
            "DevTools method '{method}' is not permitted in the built-in browser."
        )),
    }
}

fn is_non_null(params: &Value, field: &str) -> bool {
    matches!(params.get(field), Some(v) if !v.is_null())
}

fn check_common_params(method: &str, params: &Value) -> Result<(), String> {
    if let Some(obj) = params.as_object() {
        for field in ["command", "api"] {
            if let Some(value) = obj.get(field) {
                if !value.is_null() {
                    return Err(format!("DevTools method '{method}' cannot pass '{field}'."));
                }
            }
        }
    }
    Ok(())
}

fn check_mouse_params(params: &Value) -> Result<(), String> {
    if let Some(btn) = params.get("button").and_then(Value::as_str) {
        if btn.eq_ignore_ascii_case("middle") {
            return Err(
                "DevTools method 'Input.dispatchMouseEvent' does not permit middle-click paste."
                    .into(),
            );
        }
    }
    if let Some(btns) = params.get("buttons").and_then(Value::as_i64) {
        if (btns & 4) != 0 {
            return Err(
                "DevTools method 'Input.dispatchMouseEvent' does not permit middle-button paste."
                    .into(),
            );
        }
    }
    Ok(())
}

fn check_no_context_params(method: &str, params: &Value) -> Result<(), String> {
    for field in ["contextId", "executionContextId", "uniqueContextId"] {
        if is_non_null(params, field) {
            return Err(format!(
                "DevTools method '{method}' cannot target an explicit execution context ('{field}')."
            ));
        }
    }
    Ok(())
}

/// A pierced walk crosses into frames and shadow roots, extensions included.
fn check_no_pierce(method: &str, params: &Value) -> Result<(), String> {
    match params.get("pierce") {
        None | Some(Value::Null | Value::Bool(false)) => Ok(()),
        Some(_) => Err(format!(
            "DevTools method '{method}' cannot pierce frames or shadow roots."
        )),
    }
}

fn check_runtime_params(method: &str, params: &Value) -> Result<(), String> {
    for flag in [
        "includeCommandLineAPI",
        "userGesture",
        "allowUnsafeEvalBlockedByCSP",
    ] {
        if let Some(v) = params.get(flag) {
            if !v.is_null() && v != &Value::Bool(false) {
                return Err(format!("DevTools method '{method}' cannot enable {flag}."));
            }
        }
    }
    check_no_context_params(method, params)
}

fn check_bounded_key_int(params: &Value, field: &str, max: i64) -> Result<u64, String> {
    let Some(val) = params.get(field) else {
        return Ok(0);
    };
    if val.is_null() {
        return Ok(0);
    }
    let Some(n) = val.as_i64() else {
        return Err(format!(
            "DevTools method 'Input.dispatchKeyEvent' requires '{field}' to be an integer in 0..={max}."
        ));
    };
    if !(0..=max).contains(&n) {
        return Err(format!(
            "DevTools method 'Input.dispatchKeyEvent' requires '{field}' to be in 0..={max}."
        ));
    }
    Ok(n as u64)
}

fn check_key_params(params: &Value) -> Result<(), String> {
    if is_non_null(params, "commands") {
        return Err(
            "DevTools method 'Input.dispatchKeyEvent' does not permit editing commands.".into(),
        );
    }
    let modifiers = check_bounded_key_int(params, "modifiers", 15)?;
    let wvk = check_bounded_key_int(params, "windowsVirtualKeyCode", 255)?;
    let nvk = check_bounded_key_int(params, "nativeVirtualKeyCode", 255)?;
    let shortcuts = (modifiers & 6) != 0;
    let ctrl = (modifiers & 2) != 0;
    let shift = (modifiers & 8) != 0;
    let key = params.get("key").and_then(Value::as_str).unwrap_or("");
    let code = params.get("code").and_then(Value::as_str).unwrap_or("");
    let is_cvx = matches!(key, "c" | "C" | "v" | "V" | "x" | "X")
        || code.eq_ignore_ascii_case("KeyC")
        || code.eq_ignore_ascii_case("KeyV")
        || code.eq_ignore_ascii_case("KeyX")
        || matches!(wvk, 67 | 86 | 88)
        || matches!(nvk, 67 | 86 | 88);
    let is_insert = key.eq_ignore_ascii_case("Insert")
        || code.eq_ignore_ascii_case("Insert")
        || wvk == 45
        || nvk == 45;
    let is_del_or_f10 = key.eq_ignore_ascii_case("Delete")
        || code.eq_ignore_ascii_case("Delete")
        || key.eq_ignore_ascii_case("F10")
        || code.eq_ignore_ascii_case("F10")
        || matches!(wvk, 46 | 121)
        || matches!(nvk, 46 | 121);
    let is_menu = key.eq_ignore_ascii_case("ContextMenu")
        || code.eq_ignore_ascii_case("ContextMenu")
        || wvk == 93
        || nvk == 93;
    if (shortcuts && is_cvx)
        || (is_insert && (shift || ctrl))
        || (shift && is_del_or_f10)
        || is_menu
    {
        return Err(
            "DevTools method 'Input.dispatchKeyEvent' cannot send clipboard or context-menu shortcuts."
                .into(),
        );
    }
    Ok(())
}

/// One of the 22 allow-listed DevTools methods. No other method can be represented.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CdpMethod {
    DomGetDocument,
    DomDescribeNode,
    AccessibilityGetFullAXTree,
    DomEnable,
    DomGetBoxModel,
    DomGetContentQuads,
    DomScrollIntoViewIfNeeded,
    DomFocus,
    DomGetFrameOwner,
    DomQuerySelector,
    DomQuerySelectorAll,
    InputInsertText,
    PageGetFrameTree,
    PageGetLayoutMetrics,
    PageCaptureScreenshot,
    PageHandleJavaScriptDialog,
    RuntimeReleaseObject,
    DomResolveNode,
    InputDispatchMouseEvent,
    RuntimeEvaluate,
    RuntimeCallFunctionOn,
    InputDispatchKeyEvent,
}

impl CdpMethod {
    pub const ALL: [CdpMethod; 22] = [
        Self::DomGetDocument,
        Self::DomDescribeNode,
        Self::AccessibilityGetFullAXTree,
        Self::DomEnable,
        Self::DomGetBoxModel,
        Self::DomGetContentQuads,
        Self::DomScrollIntoViewIfNeeded,
        Self::DomFocus,
        Self::DomGetFrameOwner,
        Self::DomQuerySelector,
        Self::DomQuerySelectorAll,
        Self::InputInsertText,
        Self::PageGetFrameTree,
        Self::PageGetLayoutMetrics,
        Self::PageCaptureScreenshot,
        Self::PageHandleJavaScriptDialog,
        Self::RuntimeReleaseObject,
        Self::DomResolveNode,
        Self::InputDispatchMouseEvent,
        Self::RuntimeEvaluate,
        Self::RuntimeCallFunctionOn,
        Self::InputDispatchKeyEvent,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DomGetDocument => "DOM.getDocument",
            Self::DomDescribeNode => "DOM.describeNode",
            Self::AccessibilityGetFullAXTree => "Accessibility.getFullAXTree",
            Self::DomEnable => "DOM.enable",
            Self::DomGetBoxModel => "DOM.getBoxModel",
            Self::DomGetContentQuads => "DOM.getContentQuads",
            Self::DomScrollIntoViewIfNeeded => "DOM.scrollIntoViewIfNeeded",
            Self::DomFocus => "DOM.focus",
            Self::DomGetFrameOwner => "DOM.getFrameOwner",
            Self::DomQuerySelector => "DOM.querySelector",
            Self::DomQuerySelectorAll => "DOM.querySelectorAll",
            Self::InputInsertText => "Input.insertText",
            Self::PageGetFrameTree => "Page.getFrameTree",
            Self::PageGetLayoutMetrics => "Page.getLayoutMetrics",
            Self::PageCaptureScreenshot => "Page.captureScreenshot",
            Self::PageHandleJavaScriptDialog => "Page.handleJavaScriptDialog",
            Self::RuntimeReleaseObject => "Runtime.releaseObject",
            Self::DomResolveNode => "DOM.resolveNode",
            Self::InputDispatchMouseEvent => "Input.dispatchMouseEvent",
            Self::RuntimeEvaluate => "Runtime.evaluate",
            Self::RuntimeCallFunctionOn => "Runtime.callFunctionOn",
            Self::InputDispatchKeyEvent => "Input.dispatchKeyEvent",
        }
    }

    pub fn parse(method: &str) -> Result<Self, CdpPolicyError> {
        match method {
            "DOM.getDocument" => Ok(Self::DomGetDocument),
            "DOM.describeNode" => Ok(Self::DomDescribeNode),
            "Accessibility.getFullAXTree" => Ok(Self::AccessibilityGetFullAXTree),
            "DOM.enable" => Ok(Self::DomEnable),
            "DOM.getBoxModel" => Ok(Self::DomGetBoxModel),
            "DOM.getContentQuads" => Ok(Self::DomGetContentQuads),
            "DOM.scrollIntoViewIfNeeded" => Ok(Self::DomScrollIntoViewIfNeeded),
            "DOM.focus" => Ok(Self::DomFocus),
            "DOM.getFrameOwner" => Ok(Self::DomGetFrameOwner),
            "DOM.querySelector" => Ok(Self::DomQuerySelector),
            "DOM.querySelectorAll" => Ok(Self::DomQuerySelectorAll),
            "Input.insertText" => Ok(Self::InputInsertText),
            "Page.getFrameTree" => Ok(Self::PageGetFrameTree),
            "Page.getLayoutMetrics" => Ok(Self::PageGetLayoutMetrics),
            "Page.captureScreenshot" => Ok(Self::PageCaptureScreenshot),
            "Page.handleJavaScriptDialog" => Ok(Self::PageHandleJavaScriptDialog),
            "Runtime.releaseObject" => Ok(Self::RuntimeReleaseObject),
            "DOM.resolveNode" => Ok(Self::DomResolveNode),
            "Input.dispatchMouseEvent" => Ok(Self::InputDispatchMouseEvent),
            "Runtime.evaluate" => Ok(Self::RuntimeEvaluate),
            "Runtime.callFunctionOn" => Ok(Self::RuntimeCallFunctionOn),
            "Input.dispatchKeyEvent" => Ok(Self::InputDispatchKeyEvent),
            _ => Err(CdpPolicyError::MethodNotPermitted(method.to_owned())),
        }
    }
}

impl std::fmt::Display for CdpMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CdpMethod {
    type Err = CdpPolicyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Validated DevTools call: the only way to build one is through the allow-list + parameter guards.
///
/// `CdpCall` deliberately has no public constructor fields, rejects arbitrary method strings in
/// both [`CdpCall::new`] and serde `Deserialize`, and always enforces the policy-enabled guard set.
#[derive(Clone, Debug, PartialEq)]
pub struct CdpCall {
    method: CdpMethod,
    params: Value,
}

impl CdpCall {
    /// Builds a validated call from a typed method and JSON params.
    pub fn new(method: CdpMethod, params: Value) -> Result<Self, CdpPolicyError> {
        let method_str = method.as_str();
        if !params.is_object() && !params.is_null() {
            return Err(CdpPolicyError::InvalidParams {
                method: method_str.to_owned(),
                reason: "params must be a JSON object".to_owned(),
            });
        }
        let normalized = if params.is_null() {
            Value::Object(serde_json::Map::new())
        } else {
            params
        };
        check_cdp(method_str, &normalized, true).map_err(|reason| {
            CdpPolicyError::InvalidParams {
                method: method_str.to_owned(),
                reason,
            }
        })?;
        Ok(Self {
            method,
            params: normalized,
        })
    }

    /// Builds a validated call from a raw method string; non-allow-listed strings are rejected.
    pub fn from_method(method: &str, params: Value) -> Result<Self, CdpPolicyError> {
        let parsed = CdpMethod::parse(method)?;
        Self::new(parsed, params)
    }

    pub fn method(&self) -> CdpMethod {
        self.method
    }

    pub fn method_str(&self) -> &'static str {
        self.method.as_str()
    }

    pub fn params(&self) -> &Value {
        &self.params
    }

    pub fn into_parts(self) -> (CdpMethod, Value) {
        (self.method, self.params)
    }
}

impl Serialize for CdpCall {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Raw<'a> {
            method: &'static str,
            params: &'a Value,
        }
        Raw {
            method: self.method.as_str(),
            params: &self.params,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CdpCall {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            method: String,
            #[serde(default)]
            params: Value,
        }
        let raw = Raw::deserialize(deserializer)?;
        CdpCall::from_method(&raw.method, raw.params).map_err(D::Error::custom)
    }
}

impl<'de> Deserialize<'de> for CdpMethod {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MethodVisitor;
        impl Visitor<'_> for MethodVisitor {
            type Value = CdpMethod;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an allow-listed DevTools method name")
            }
            fn visit_str<E: DeError>(self, v: &str) -> Result<Self::Value, E> {
                CdpMethod::parse(v).map_err(E::custom)
            }
        }
        deserializer.deserialize_str(MethodVisitor)
    }
}

impl Serialize for CdpMethod {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(method: &str, params: Value) {
        assert!(
            check_cdp(method, &params, true).is_ok(),
            "expected {method} {params} to be allowed"
        );
    }

    fn err(method: &str, params: Value) -> String {
        check_cdp(method, &params, true).expect_err("expected method to be rejected")
    }

    #[test]
    fn allowlist_contains_exactly_22_methods() {
        assert_eq!(ALLOWED_CDP_METHODS.len(), 22);
        for method in ALLOWED_CDP_METHODS {
            let parsed = CdpMethod::parse(method).unwrap();
            assert_eq!(parsed.as_str(), method);
            ok(method, json!({}));
        }
        assert_eq!(CdpMethod::ALL.len(), 22);
    }

    #[test]
    fn non_allowlisted_methods_are_rejected() {
        for method in [
            "Runtime.enable",
            "Network.enable",
            "Page.navigate",
            "Page.enable",
            "Browser.close",
            "DOM.setFileInputFiles",
            "Runtime.runIfWaitingForDebugger",
            "Target.createTarget",
            "Extensions.loadUnpacked",
            "Input.dispatchDragEvent",
            "Tracing.start",
            "HeapProfiler.takeHeapSnapshot",
            "",
        ] {
            let reason = err(method, json!({}));
            assert!(
                reason.contains("not permitted") || reason.is_empty(),
                "unexpected reason: {reason}"
            );
            assert!(CdpMethod::parse(method).is_err());
            assert!(CdpCall::from_method(method, json!({})).is_err());
        }
    }

    #[test]
    fn legacy_engine_without_policy_only_allows_three_methods() {
        assert!(check_cdp("Accessibility.getFullAXTree", &json!({}), false).is_ok());
        assert!(check_cdp("Page.captureScreenshot", &json!({}), false).is_ok());
        assert!(check_cdp("Runtime.evaluate", &json!({"expression": "1+1"}), false).is_ok());
        assert!(check_cdp(
            "Runtime.evaluate",
            &json!({"expression": "1+1", "userGesture": true}),
            false
        )
        .is_err());
        assert!(check_cdp("DOM.getDocument", &json!({}), false).is_err());
        assert!(check_cdp("DOM.enable", &json!({}), false).is_err());
    }

    #[test]
    fn pierce_guard() {
        err("DOM.getDocument", json!({"pierce": true}));
        err("DOM.getDocument", json!({"pierce": 1}));
        err("DOM.describeNode", json!({"pierce": "yes"}));
        ok("DOM.getDocument", json!({"pierce": false}));
        ok("DOM.getDocument", json!({"pierce": null}));
        ok("DOM.describeNode", json!({"depth": 1}));
    }

    #[test]
    fn explicit_context_guards() {
        for field in ["contextId", "executionContextId", "uniqueContextId"] {
            err("DOM.resolveNode", json!({ field: 1 }));
            err("Runtime.evaluate", json!({"expression": "1", field: 2}));
            err(
                "Runtime.callFunctionOn",
                json!({"functionDeclaration": "function(){}", field: "x"}),
            );
            ok("DOM.resolveNode", json!({ field: null }));
        }
        ok("DOM.resolveNode", json!({"nodeId": 3}));
    }

    #[test]
    fn runtime_flag_guards() {
        for flag in [
            "includeCommandLineAPI",
            "userGesture",
            "allowUnsafeEvalBlockedByCSP",
        ] {
            err("Runtime.evaluate", json!({"expression": "1", flag: true}));
            err("Runtime.evaluate", json!({"expression": "1", flag: 1}));
            err(
                "Runtime.callFunctionOn",
                json!({"functionDeclaration": "f", flag: "yes"}),
            );
            ok("Runtime.evaluate", json!({"expression": "1", flag: false}));
            ok("Runtime.evaluate", json!({"expression": "1", flag: null}));
        }
        ok(
            "Runtime.evaluate",
            json!({"expression": "document.title", "returnByValue": true}),
        );
    }

    #[test]
    fn top_level_command_and_api_fields_rejected() {
        let r = err(
            "Runtime.evaluate",
            json!({"expression": "1", "command": "x"}),
        );
        assert!(r.contains("command"));
        let r = err("Page.captureScreenshot", json!({"api": {}}));
        assert!(r.contains("api"));
        ok(
            "Runtime.evaluate",
            json!({"expression": "1", "command": null, "api": null}),
        );
    }

    #[test]
    fn mouse_middle_click_guard() {
        err(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "button": "middle"}),
        );
        err(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "button": "MIDDLE"}),
        );
        err(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "buttons": 4}),
        );
        err(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "buttons": 5}),
        );
        ok(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "button": "left", "buttons": 1}),
        );
        ok(
            "Input.dispatchMouseEvent",
            json!({"type": "mouseMoved", "buttons": 3}),
        );
    }

    #[test]
    fn key_commands_and_clipboard_shortcuts_rejected() {
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "commands": ["copy"]}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 2, "key": "c"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 2, "key": "V"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 4, "code": "KeyX"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 2, "windowsVirtualKeyCode": 67}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 2, "nativeVirtualKeyCode": 88}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 8, "key": "Insert"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 2, "code": "Insert"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 8, "key": "Delete"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 8, "key": "F10"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "key": "ContextMenu"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "windowsVirtualKeyCode": 93}),
        );
        // Bounds and types.
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": 16}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "modifiers": "2"}),
        );
        err(
            "Input.dispatchKeyEvent",
            json!({"type": "rawKeyDown", "windowsVirtualKeyCode": 300}),
        );
        // Plain typing is allowed.
        ok(
            "Input.dispatchKeyEvent",
            json!({"type": "keyDown", "key": "a", "code": "KeyA", "modifiers": 0}),
        );
        ok(
            "Input.dispatchKeyEvent",
            json!({"type": "keyDown", "key": "c", "modifiers": 0}),
        );
        ok(
            "Input.dispatchKeyEvent",
            json!({"type": "keyDown", "key": "Enter", "windowsVirtualKeyCode": 13}),
        );
    }

    #[test]
    fn cdp_call_wrapper_enforces_allowlist_and_params() {
        let call = CdpCall::new(CdpMethod::RuntimeEvaluate, json!({"expression": "1+1"})).unwrap();
        assert_eq!(call.method_str(), "Runtime.evaluate");
        assert_eq!(call.params(), &json!({"expression": "1+1"}));

        let call = CdpCall::from_method("Page.captureScreenshot", json!({})).unwrap();
        assert_eq!(call.method(), CdpMethod::PageCaptureScreenshot);

        assert!(CdpCall::from_method("Runtime.enable", json!({})).is_err());
        assert!(CdpCall::from_method(
            "Runtime.evaluate",
            json!({"expression": "1", "userGesture": true})
        )
        .is_err());
        assert!(CdpCall::new(CdpMethod::DomGetDocument, json!({"pierce": true})).is_err());
        assert!(CdpCall::new(CdpMethod::PageCaptureScreenshot, json!([1, 2])).is_err());
        let empty = CdpCall::new(CdpMethod::PageCaptureScreenshot, Value::Null).unwrap();
        assert_eq!(empty.params(), &json!({}));
    }

    #[test]
    fn cdp_call_serde_roundtrip_and_rejects_arbitrary_method() {
        let call = CdpCall::from_method("Runtime.evaluate", json!({"expression": "2+2"})).unwrap();
        let text = serde_json::to_string(&call).unwrap();
        let decoded: CdpCall = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded, call);

        let bad_method = r#"{"method":"Runtime.enable","params":{}}"#;
        assert!(serde_json::from_str::<CdpCall>(bad_method).is_err());
        let bad_params =
            r#"{"method":"Runtime.evaluate","params":{"expression":"1","userGesture":true}}"#;
        assert!(serde_json::from_str::<CdpCall>(bad_params).is_err());
        let method: CdpMethod = serde_json::from_str("\"DOM.getDocument\"").unwrap();
        assert_eq!(method, CdpMethod::DomGetDocument);
        assert!(serde_json::from_str::<CdpMethod>("\"Network.enable\"").is_err());
        assert_eq!(
            serde_json::to_string(&CdpMethod::DomFocus).unwrap(),
            "\"DOM.focus\""
        );
    }

    #[test]
    fn error_message_format_matches_opencode() {
        let e = CdpCall::from_method("Browser.close", json!({})).unwrap_err();
        assert!(e
            .message()
            .contains("is not permitted in the built-in browser"));
        let e = CdpCall::from_method("DOM.getDocument", json!({"pierce": true})).unwrap_err();
        assert!(e.message().contains("cannot pierce frames or shadow roots"));
    }
}
