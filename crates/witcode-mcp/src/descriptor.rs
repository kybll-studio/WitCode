//! MCP tool descriptor projection and MCP Apps (UI) metadata normalization.
//!
//! Ports `apps/witcode-cli/packages/adapters/src/mcp/descriptor.ts` and
//! `packages/shared/src/mcp-apps/toolMeta.ts`, including `openai/*` compatibility aliases.

use crate::naming::{normalize_search_hint, to_mcp_tool_name};
use crate::protocol::{
    normalize_input_schema, Tool, ToolAnnotations, MCP_APPS_LEGACY_RESOURCE_URI_META_KEY,
    MCP_APPS_UI_RESOURCE_SCHEME,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const MCP_TOOL_META_TIMEOUT_MIN_MS: u64 = 1_000;
pub const MCP_TOOL_META_TIMEOUT_MAX_MS: u64 = 30 * 60 * 1_000;
const MCP_APPS_RESOURCE_URI_MAX_CHARS: usize = 2048;
const MCP_APPS_SURFACE_ID_MAX_CHARS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAppsToolVisibility {
    Model,
    App,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAppsDisplayMode {
    Inline,
    Fullscreen,
    Pip,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolUiCsp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_domains: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_domains: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_domains: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_uri_domains: Option<Vec<String>>,
}

impl McpToolUiCsp {
    fn is_empty(&self) -> bool {
        self.connect_domains.is_none()
            && self.resource_domains.is_none()
            && self.frame_domains.is_none()
            && self.base_uri_domains.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolUiDescriptor {
    pub resource_uri: String,
    pub visibility: Vec<McpAppsToolVisibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_display_mode: Option<McpAppsDisplayMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp: Option<McpToolUiCsp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefers_border: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_inline: Option<bool>,
}

/// Model-visible MCP tool descriptor (contracts `McpToolDescriptor`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDescriptor {
    pub server_name: String,
    pub tool_name: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    pub always_load: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_hint: Option<String>,
    pub visibility: Vec<McpAppsToolVisibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<McpToolUiDescriptor>,
    /// Raw `_meta` from `tools/list`, preserved for upstream consumers (skipped in JSON).
    #[serde(skip)]
    pub raw_meta: Option<Map<String, Value>>,
}

pub fn default_tool_visibility() -> Vec<McpAppsToolVisibility> {
    vec![McpAppsToolVisibility::Model, McpAppsToolVisibility::App]
}

fn as_object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn read_bool(value: Option<&Value>) -> Option<bool> {
    value.and_then(Value::as_bool)
}

fn read_visibility_from_value(value: Option<&Value>) -> Vec<McpAppsToolVisibility> {
    let Some(Value::Array(items)) = value else {
        return default_tool_visibility();
    };
    let mut result = Vec::new();
    for item in items {
        let parsed = match item.as_str() {
            Some("model") => Some(McpAppsToolVisibility::Model),
            Some("app") => Some(McpAppsToolVisibility::App),
            _ => None,
        };
        if let Some(parsed) = parsed {
            if !result.contains(&parsed) {
                result.push(parsed);
            }
        }
    }
    if result.is_empty() {
        default_tool_visibility()
    } else {
        result
    }
}

/// Upstream `readMcpToolVisibility`: only `_meta.ui.visibility`, default `["model", "app"]`.
pub fn read_mcp_tool_visibility(meta: Option<&Map<String, Value>>) -> Vec<McpAppsToolVisibility> {
    let ui = meta.and_then(|root| root.get("ui")).and_then(as_object);
    read_visibility_from_value(ui.and_then(|ui| ui.get("visibility")))
}

fn read_resource_uri(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if !text.starts_with(MCP_APPS_UI_RESOURCE_SCHEME)
        || text.chars().count() > MCP_APPS_RESOURCE_URI_MAX_CHARS
    {
        return None;
    }
    Some(text.to_string())
}

fn normalize_csp_origin(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    let parsed = url::Url::parse(text).ok()?;
    let loopback = parsed.host_str() == Some("127.0.0.1")
        && (parsed.scheme() == "http" || parsed.scheme() == "ws");
    if !matches!(parsed.scheme(), "https" | "wss") && !loopback {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

fn read_origin_list(value: Option<&Value>) -> Option<Vec<String>> {
    let Value::Array(items) = value? else {
        return None;
    };
    let mut origins = Vec::new();
    for item in items {
        if let Some(origin) = normalize_csp_origin(item) {
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
    }
    Some(origins)
}

fn read_csp(
    modern: Option<&Map<String, Value>>,
    legacy: Option<&Map<String, Value>>,
) -> Option<McpToolUiCsp> {
    fn pick(
        modern: Option<&Map<String, Value>>,
        legacy: Option<&Map<String, Value>>,
        camel: &str,
        snake: &str,
    ) -> Option<Vec<String>> {
        read_origin_list(modern.and_then(|map| map.get(camel)))
            .or_else(|| read_origin_list(legacy.and_then(|map| map.get(camel))))
            .or_else(|| read_origin_list(legacy.and_then(|map| map.get(snake))))
    }
    let csp = McpToolUiCsp {
        connect_domains: pick(modern, legacy, "connectDomains", "connect_domains"),
        resource_domains: pick(modern, legacy, "resourceDomains", "resource_domains"),
        frame_domains: pick(modern, legacy, "frameDomains", "frame_domains"),
        base_uri_domains: pick(modern, legacy, "baseUriDomains", "base_uri_domains"),
    };
    if csp.is_empty() {
        None
    } else {
        Some(csp)
    }
}

fn read_surface_id(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.is_empty() || text.chars().count() > MCP_APPS_SURFACE_ID_MAX_CHARS {
        return None;
    }
    let mut chars = text.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')) {
        return None;
    }
    Some(text.to_string())
}

/// Upstream `normalizeMcpToolUiMeta`: returns `None` when no valid `ui://` resourceUri is
/// present or when the resourceUri is invalid.
pub fn normalize_mcp_tool_ui_meta(
    meta: Option<&Map<String, Value>>,
) -> Option<McpToolUiDescriptor> {
    let root = meta?;
    let ui = root.get("ui").and_then(as_object);
    let resource_uri = ui
        .and_then(|ui| ui.get("resourceUri"))
        .and_then(read_resource_uri)
        .or_else(|| {
            root.get(MCP_APPS_LEGACY_RESOURCE_URI_META_KEY)
                .and_then(read_resource_uri)
        })
        .or_else(|| {
            root.get("openai/outputTemplate")
                .and_then(read_resource_uri)
        })?;

    let mut descriptor = McpToolUiDescriptor {
        resource_uri,
        visibility: read_visibility_from_value(ui.and_then(|ui| ui.get("visibility"))),
        preferred_display_mode: None,
        csp: None,
        prefers_border: None,
        surface: None,
        show_inline: None,
    };

    let legacy_ui = root.get("openai/ui").and_then(as_object);
    if let Some(mode) = legacy_ui
        .and_then(|map| map.get("preferredModelDisplayMode"))
        .and_then(Value::as_str)
    {
        descriptor.preferred_display_mode = match mode {
            "inline" => Some(McpAppsDisplayMode::Inline),
            "fullscreen" => Some(McpAppsDisplayMode::Fullscreen),
            "pip" => Some(McpAppsDisplayMode::Pip),
            _ => None,
        };
    }

    descriptor.csp = read_csp(
        ui.and_then(|ui| ui.get("csp")).and_then(as_object),
        root.get("openai/widgetCSP").and_then(as_object),
    );
    descriptor.prefers_border = read_bool(ui.and_then(|ui| ui.get("prefersBorder")))
        .or_else(|| read_bool(root.get("openai/widgetPrefersBorder")));
    descriptor.surface = read_surface_id(ui.and_then(|ui| ui.get("surface")));
    descriptor.show_inline = read_bool(ui.and_then(|ui| ui.get("showInline")))
        .or_else(|| read_bool(root.get("openai/widgetShowCodexWidgetInline")));

    Some(descriptor)
}

fn tool_meta_timeout_ms(meta: Option<&Map<String, Value>>) -> Option<u64> {
    let value = meta?.get("timeoutMs")?.as_f64()?;
    if !value.is_finite() || value < MCP_TOOL_META_TIMEOUT_MIN_MS as f64 {
        return None;
    }
    let capped = value.min(MCP_TOOL_META_TIMEOUT_MAX_MS as f64).floor();
    Some(capped as u64)
}

fn normalize_annotations(value: Option<&ToolAnnotations>) -> Option<ToolAnnotations> {
    let annotations = value?;
    Some(ToolAnnotations {
        read_only_hint: annotations.read_only_hint,
        destructive_hint: annotations.destructive_hint,
        idempotent_hint: annotations.idempotent_hint,
        open_world_hint: annotations.open_world_hint,
        extra: Map::new(),
    })
}

/// Project a server `Tool` into the WitCode `McpToolDescriptor` contract.
pub fn normalize_tool_descriptor(
    server_name: &str,
    tool: &Tool,
    server_timeout_ms: Option<u64>,
    config_always_load: bool,
) -> McpToolDescriptor {
    let meta = tool.meta.as_ref();
    let always_load = config_always_load
        || meta
            .and_then(|root| root.get("anthropic/alwaysLoad"))
            .and_then(Value::as_bool)
            == Some(true);
    let search_hint = meta
        .and_then(|root| root.get("anthropic/searchHint"))
        .and_then(Value::as_str)
        .map(normalize_search_hint);
    let timeout_ms = tool_meta_timeout_ms(meta).or(server_timeout_ms);
    let output_schema = match &tool.output_schema {
        Some(value) if value.is_object() => Some(value.clone()),
        _ => None,
    };
    McpToolDescriptor {
        server_name: server_name.to_string(),
        tool_name: tool.name.clone(),
        name: to_mcp_tool_name(server_name, &tool.name),
        description: tool.description.clone(),
        input_schema: normalize_input_schema(&tool.input_schema),
        output_schema,
        annotations: normalize_annotations(tool.annotations.as_ref()),
        timeout_ms,
        always_load,
        search_hint,
        visibility: read_mcp_tool_visibility(meta),
        ui: normalize_mcp_tool_ui_meta(meta),
        raw_meta: tool.meta.clone(),
    }
}

/// Convenience for grouping descriptors by server while keeping deterministic order.
pub fn group_visible_tools(
    descriptors: &[McpToolDescriptor],
) -> BTreeMap<String, Vec<McpToolDescriptor>> {
    let mut grouped: BTreeMap<String, Vec<McpToolDescriptor>> = BTreeMap::new();
    for descriptor in descriptors {
        if descriptor
            .visibility
            .contains(&McpAppsToolVisibility::Model)
        {
            grouped
                .entry(descriptor.server_name.clone())
                .or_default()
                .push(descriptor.clone());
        }
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(meta: Value) -> Tool {
        Tool {
            name: "render".to_string(),
            title: None,
            description: Some("Render UI".to_string()),
            input_schema: json!({"properties": {"x": {"type": "string"}}}),
            output_schema: Some(json!({"type": "object"})),
            annotations: Some(ToolAnnotations {
                read_only_hint: Some(true),
                destructive_hint: None,
                idempotent_hint: Some(true),
                open_world_hint: None,
                extra: Map::new(),
            }),
            meta: meta.as_object().cloned(),
            extra: Map::new(),
        }
    }

    #[test]
    fn normalizes_descriptor_fields_and_timeout() {
        let descriptor = normalize_tool_descriptor(
            "my server",
            &tool(json!({
                "anthropic/alwaysLoad": true,
                "anthropic/searchHint": "  render   the\ncard ",
                "timeoutMs": 999_999_999,
                "ui": {"visibility": ["app", "model", "bogus"]}
            })),
            Some(5000),
            false,
        );
        assert_eq!(descriptor.name, "mcp__my_server__render");
        assert!(descriptor.always_load);
        assert_eq!(descriptor.search_hint.as_deref(), Some("render the card"));
        assert_eq!(descriptor.timeout_ms, Some(MCP_TOOL_META_TIMEOUT_MAX_MS));
        assert_eq!(descriptor.input_schema["type"], "object");
        assert!(descriptor.input_schema["properties"].is_object());
        assert_eq!(
            descriptor.visibility,
            vec![McpAppsToolVisibility::App, McpAppsToolVisibility::Model]
        );
        assert_eq!(
            descriptor.annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
    }

    #[test]
    fn normalizes_mcp_ui_metadata_with_openai_aliases() {
        let meta = json!({
            "ui/resourceUri": "ui://panel/widget.html",
            "openai/ui": {"preferredModelDisplayMode": "fullscreen"},
            "openai/widgetPrefersBorder": true,
            "openai/widgetShowCodexWidgetInline": true,
            "ui": {
                "surface": "panel-1",
                "csp": {
                    "connectDomains": ["https://api.example.test", "http://127.0.0.1:3000", "http://localhost:1"],
                    "resourceDomains": ["wss://ws.example.test"]
                }
            }
        });
        let ui = normalize_mcp_tool_ui_meta(meta.as_object()).unwrap();
        assert_eq!(ui.resource_uri, "ui://panel/widget.html");
        assert_eq!(
            ui.preferred_display_mode,
            Some(McpAppsDisplayMode::Fullscreen)
        );
        assert_eq!(ui.prefers_border, Some(true));
        assert_eq!(ui.show_inline, Some(true));
        assert_eq!(ui.surface.as_deref(), Some("panel-1"));
        let csp = ui.csp.unwrap();
        assert_eq!(
            csp.connect_domains.unwrap(),
            vec!["https://api.example.test", "http://127.0.0.1:3000"]
        );
        assert_eq!(csp.resource_domains.unwrap(), vec!["wss://ws.example.test"]);
    }

    #[test]
    fn rejects_invalid_ui_resource_uri_and_surface() {
        let meta = json!({"ui": {"resourceUri": "https://not-ui", "surface": "bad surface!"}});
        assert!(normalize_mcp_tool_ui_meta(meta.as_object()).is_none());
        let meta = json!({"openai/outputTemplate": "ui://ok/widget.html", "ui": {"surface": "bad surface!"}});
        let ui = normalize_mcp_tool_ui_meta(meta.as_object()).unwrap();
        assert_eq!(ui.resource_uri, "ui://ok/widget.html");
        assert!(ui.surface.is_none());
    }

    #[test]
    fn low_timeout_meta_falls_back_to_server_timeout() {
        let descriptor =
            normalize_tool_descriptor("s", &tool(json!({"timeoutMs": 500})), Some(30_000), false);
        assert_eq!(descriptor.timeout_ms, Some(30_000));
    }
}
