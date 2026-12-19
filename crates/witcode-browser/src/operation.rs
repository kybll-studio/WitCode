//! Pure browser-operation indicator helpers ported from WitCode's
//! `browserOperationIndicator.ts` (`browserOperationResetsResizeBaseline` and
//! `resolveBrowserOperationTabId`).

/// Whether an agent browser command resets the renderer resize-observation baseline.
///
/// Only commands that explicitly open, show, activate or change the browser viewport reset the
/// baseline (`browserVisibilitySet && visible === true`, `activateTab`, `browserViewportReset`,
/// `browserViewportSet`, `newTab`). Ordinary `navigate` / `locator` / `screenshot` commands must
/// return `false` so a real user resize during the same operation cycle is not swallowed.
pub fn operation_resets_resize_baseline(method: &str, visible: Option<bool>) -> bool {
    if method == "browserVisibilitySet" {
        return visible == Some(true);
    }
    matches!(
        method,
        "activateTab" | "browserViewportReset" | "browserViewportSet" | "newTab"
    )
}

fn non_empty_tab_id(value: Option<&str>) -> Option<&str> {
    value.filter(|tab_id| !tab_id.is_empty())
}

/// Resolves the real tab identity of a browser operation (`resolveBrowserOperationTabId`,
/// `browserOperationIndicator.ts:30-38`).
///
/// Priority and gates match upstream exactly:
/// 1. An explicitly requested non-empty tab id (`command.tabId`) always wins, regardless of the
///    result (`result.ok` is not consulted).
/// 2. Without one, a result may only contribute a tab id when the operation succeeded, i.e.
///    `result.ok === true`. Failed, absent or non-boolean-`true` results return `None` even if
///    they carry residual `meta.tabId` / `tab.tabId` fields.
/// 3. On success, `result.meta.tabId` takes priority over `result.tab.tabId`.
///
/// Empty strings are treated as absent (`readTabId` requires `length > 0`); values are not
/// trimmed. Callers must extract the boolean and string fields faithfully, e.g. in S3:
///
/// ```text
/// let ok = result.get("ok").and_then(Value::as_bool) == Some(true);
/// let meta = result.get("meta").and_then(|m| m.get("tabId")).and_then(Value::as_str);
/// let tab = result.get("tab").and_then(|t| t.get("tabId")).and_then(Value::as_str);
/// resolve_operation_tab_id(requested_tab_id, ok, meta, tab)
/// ```
///
/// Missing `result`, `meta` or `tab` objects pass `(false, None, None)` / `None` respectively; a
/// non-string or empty `tabId` is passed as `None` (or `Some("")`, which is also treated as
/// absent).
pub fn resolve_operation_tab_id(
    requested: Option<&str>,
    result_ok: bool,
    meta_tab_id: Option<&str>,
    tab_tab_id: Option<&str>,
) -> Option<String> {
    if let Some(requested) = non_empty_tab_id(requested) {
        return Some(requested.to_owned());
    }
    if !result_ok {
        return None;
    }
    non_empty_tab_id(meta_tab_id)
        .or_else(|| non_empty_tab_id(tab_tab_id))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_baseline_reset_matrix() {
        assert!(operation_resets_resize_baseline(
            "browserVisibilitySet",
            Some(true)
        ));
        assert!(!operation_resets_resize_baseline(
            "browserVisibilitySet",
            Some(false)
        ));
        assert!(!operation_resets_resize_baseline(
            "browserVisibilitySet",
            None
        ));

        for method in [
            "activateTab",
            "browserViewportReset",
            "browserViewportSet",
            "newTab",
        ] {
            assert!(
                operation_resets_resize_baseline(method, None),
                "{method} with no visible flag"
            );
            assert!(
                operation_resets_resize_baseline(method, Some(false)),
                "{method} with visible=false"
            );
        }

        for method in [
            "",
            "navigate",
            "locator",
            "screenshot",
            "click",
            "browserVisibilityGet",
            "newTab ",
            "NewTab",
            "ACTIVATETAB",
            "activate_tab",
        ] {
            assert!(
                !operation_resets_resize_baseline(method, Some(true)),
                "unexpected reset for {method:?}"
            );
        }
    }

    #[test]
    fn operation_tab_id_prefers_requested_and_gates_fallback_on_ok() {
        // Explicit requested tab id wins regardless of the result contents or `ok`.
        assert_eq!(
            resolve_operation_tab_id(Some("requested"), true, Some("meta"), Some("tab")),
            Some("requested".to_owned())
        );
        assert_eq!(
            resolve_operation_tab_id(Some("requested"), false, Some("meta"), Some("tab")),
            Some("requested".to_owned())
        );
        assert_eq!(
            resolve_operation_tab_id(Some("requested"), false, None, None),
            Some("requested".to_owned())
        );

        // Failed results (`ok !== true`) never resolve a tab id, even with residual ids.
        assert_eq!(
            resolve_operation_tab_id(None, false, Some("meta"), Some("tab")),
            None
        );
        assert_eq!(
            resolve_operation_tab_id(Some(""), false, Some("meta"), Some("tab")),
            None
        );
        assert_eq!(resolve_operation_tab_id(None, false, None, None), None);

        // On success `meta.tabId` takes priority over `tab.tabId`.
        assert_eq!(
            resolve_operation_tab_id(None, true, Some("meta"), Some("tab")),
            Some("meta".to_owned())
        );
        // Empty / missing meta falls back to the result tab.
        assert_eq!(
            resolve_operation_tab_id(None, true, Some(""), Some("tab")),
            Some("tab".to_owned())
        );
        assert_eq!(
            resolve_operation_tab_id(None, true, None, Some("tab")),
            Some("tab".to_owned())
        );
        // Empty strings are absent, matching upstream `readTabId` (`length > 0`).
        assert_eq!(resolve_operation_tab_id(Some(""), true, None, None), None);
        assert_eq!(
            resolve_operation_tab_id(None, true, Some(""), Some("")),
            None
        );
        assert_eq!(resolve_operation_tab_id(None, true, None, None), None);
    }
}
