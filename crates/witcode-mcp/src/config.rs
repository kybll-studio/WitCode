//! MCP server configuration model, JSON normalization and validation.
//!
//! Mirrors WitCode v4.2.0 `packages/shared/src/mcp.ts` (`McpServerConfig`),
//! `adapters/src/config/schema.ts` (`normalizeMcpServerConfigInput`, strict discriminated
//! union) and `adapters/src/mcp/config-loader.ts`.

use crate::error::McpError;
use crate::redaction::sanitize_mcp_stdio_stderr;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub use crate::transport::TransportKind;

pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 30_000;
pub const CONFIG_MCP_SERVER_INVALID: &str = "config_mcp_server_invalid";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Isolation {
    Session,
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProtocolVersionMode {
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "legacy")]
    Legacy,
    #[serde(rename = "2026-07-28")]
    Modern20260728,
}

impl ProtocolVersionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ProtocolVersionMode::Auto => "auto",
            ProtocolVersionMode::Legacy => "legacy",
            ProtocolVersionMode::Modern20260728 => "2026-07-28",
        }
    }

    fn parse(value: &Value) -> Result<Self, String> {
        match value.as_str() {
            Some("auto") => Ok(ProtocolVersionMode::Auto),
            Some("legacy") => Ok(ProtocolVersionMode::Legacy),
            Some("2026-07-28") => Ok(ProtocolVersionMode::Modern20260728),
            other => Err(format!(
                "protocolVersion must be one of auto, legacy, 2026-07-28; got {}",
                other.map_or_else(|| type_name(value).to_string(), |text| format!("`{text}`"))
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerSourceKind {
    Builtin,
    Plugin,
    Workspace,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSource {
    pub kind: ServerSourceKind,
}

impl ServerSource {
    pub fn new(kind: ServerSourceKind) -> Self {
        Self { kind }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommonServerConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub always_load: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<ProtocolVersionMode>,
    /// Host-generated runtime provenance; never parsed from user config files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ServerSource>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StdioServerConfig {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(flatten)]
    pub common: CommonServerConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpServerConfig {
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<Value>,
    #[serde(flatten)]
    pub common: CommonServerConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SseServerConfig {
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<Value>,
    #[serde(flatten)]
    pub common: CommonServerConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ServerConfig {
    Stdio(StdioServerConfig),
    Http(HttpServerConfig),
    Sse(SseServerConfig),
}

impl ServerConfig {
    pub fn transport_type(&self) -> TransportKind {
        match self {
            ServerConfig::Stdio(_) => TransportKind::Stdio,
            ServerConfig::Http(_) => TransportKind::Http,
            ServerConfig::Sse(_) => TransportKind::Sse,
        }
    }

    pub fn common(&self) -> &CommonServerConfig {
        match self {
            ServerConfig::Stdio(config) => &config.common,
            ServerConfig::Http(config) => &config.common,
            ServerConfig::Sse(config) => &config.common,
        }
    }

    pub fn common_mut(&mut self) -> &mut CommonServerConfig {
        match self {
            ServerConfig::Stdio(config) => &mut config.common,
            ServerConfig::Http(config) => &mut config.common,
            ServerConfig::Sse(config) => &mut config.common,
        }
    }

    pub fn enabled(&self) -> bool {
        self.common().enabled.unwrap_or(true)
    }

    pub fn timeout_ms(&self) -> u64 {
        self.common().timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS)
    }

    pub fn always_load(&self) -> bool {
        self.common().always_load.unwrap_or(false)
    }

    pub fn protocol_version(&self) -> Option<ProtocolVersionMode> {
        self.common().protocol_version
    }

    pub fn source_kind(&self) -> Option<ServerSourceKind> {
        self.common().source.as_ref().map(|source| source.kind)
    }

    pub fn set_source(&mut self, kind: ServerSourceKind) {
        self.common_mut().source = Some(ServerSource::new(kind));
    }

    pub fn to_json_value(&self) -> Value {
        let (mut object, type_name) = match self {
            ServerConfig::Stdio(config) => (to_object(config), "stdio"),
            ServerConfig::Http(config) => (to_object(config), "http"),
            ServerConfig::Sse(config) => (to_object(config), "sse"),
        };
        object.insert("type".to_string(), Value::String(type_name.to_string()));
        Value::Object(object)
    }

    /// Upstream `mcpConfigKey`: canonical JSON with sorted keys and omitted undefined fields.
    pub fn config_key(&self) -> String {
        canonical_json(&self.to_json_value())
    }

    /// Upstream workspace trust `displayConfig`: redacted, stable JSON summary. Never includes
    /// env values, header values or URL credentials/query.
    pub fn redacted_display(&self, working_directory: Option<&str>) -> String {
        let mut object = Map::new();
        match self {
            ServerConfig::Stdio(config) => {
                let mut command_line = vec![config.command.clone()];
                command_line.extend(config.args.iter().cloned());
                let sanitized = sanitize_mcp_stdio_stderr(&command_line.join(" "));
                let sanitized: String = sanitized.chars().take(1024).collect();
                object.insert("command".to_string(), Value::String(sanitized));
                let cwd = config
                    .cwd
                    .clone()
                    .or_else(|| working_directory.map(str::to_string))
                    .unwrap_or_default();
                object.insert("cwd".to_string(), Value::String(cwd));
                let env_keys: Vec<Value> = config.env.keys().cloned().map(Value::String).collect();
                object.insert("env".to_string(), Value::Array(env_keys));
            }
            ServerConfig::Http(config) => {
                object.insert("type".to_string(), Value::String("http".to_string()));
                object.insert("url".to_string(), Value::String(redact_url(&config.url)));
                object.insert(
                    "headers".to_string(),
                    Value::Array(header_keys(&config.headers)),
                );
                if let Some(oauth) = config
                    .oauth
                    .as_ref()
                    .and_then(|value| value.get("type"))
                    .and_then(Value::as_str)
                {
                    object.insert("oauth".to_string(), Value::String(oauth.to_string()));
                }
            }
            ServerConfig::Sse(config) => {
                object.insert("type".to_string(), Value::String("sse".to_string()));
                object.insert("url".to_string(), Value::String(redact_url(&config.url)));
                object.insert(
                    "headers".to_string(),
                    Value::Array(header_keys(&config.headers)),
                );
                if let Some(oauth) = config
                    .oauth
                    .as_ref()
                    .and_then(|value| value.get("type"))
                    .and_then(Value::as_str)
                {
                    object.insert("oauth".to_string(), Value::String(oauth.to_string()));
                }
            }
        }
        serde_json::to_string_pretty(&Value::Object(object)).unwrap_or_default()
    }
}

impl Serialize for ServerConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ServerConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        parse_server_config_value(&value).map_err(serde::de::Error::custom)
    }
}

fn to_object<T: Serialize>(value: &T) -> Map<String, Value> {
    match serde_json::to_value(value) {
        Ok(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

fn header_keys(headers: &BTreeMap<String, String>) -> Vec<Value> {
    headers.keys().cloned().map(Value::String).collect()
}

fn redact_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => raw
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .split('@')
            .next_back()
            .unwrap_or("")
            .to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDiagnostic {
    pub code: String,
    pub path: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Parse a single server entry with upstream normalization rules and strict field validation.
pub fn parse_server_config_value(value: &Value) -> Result<ServerConfig, String> {
    let Value::Object(original) = value else {
        return Err(format!(
            "server config must be an object, got {}",
            type_name(value)
        ));
    };
    let mut map = original.clone();

    // Legacy `environment` alias.
    if !map.contains_key("env") {
        if let Some(environment) = map.remove("environment") {
            map.insert("env".to_string(), environment);
        }
    } else {
        map.remove("environment");
    }

    // Legacy `enable` handling: explicit `enable: false` wins over `enabled: true`.
    let enable_value = map.remove("enable");
    if let Some(enable) = enable_value.as_ref().and_then(Value::as_bool) {
        if !enable {
            map.insert("enabled".to_string(), Value::Bool(false));
        } else if !map.contains_key("enabled") {
            map.insert("enabled".to_string(), Value::Bool(true));
        }
    }

    // External-agent launcher timeout fields are accepted and dropped (not migrated).
    map.remove("timeout");
    map.remove("startup_timeout_sec");

    // Transport type normalization and inference.
    let normalized_type = match map.get("type") {
        Some(Value::String(kind)) if kind == "remote" => Some("http".to_string()),
        Some(Value::String(kind)) => Some(kind.clone()),
        _ => {
            let has_command = map
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| !command.trim().is_empty());
            let has_url = map
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|url| !url.trim().is_empty());
            if has_command {
                Some("stdio".to_string())
            } else if has_url {
                Some("http".to_string())
            } else {
                None
            }
        }
    };
    let Some(transport) = normalized_type else {
        return Err("missing or invalid `type` (expected stdio, http or sse)".to_string());
    };
    if !matches!(transport.as_str(), "stdio" | "http" | "sse") {
        return Err(format!("unsupported MCP server type `{transport}`"));
    }
    map.insert("type".to_string(), Value::String(transport.clone()));

    // Legacy http_headers alias.
    if transport != "stdio" {
        if !map.contains_key("headers") {
            if let Some(headers) = map.remove("http_headers") {
                map.insert("headers".to_string(), headers);
            }
        } else {
            map.remove("http_headers");
        }
    }

    // Strict field allowlist (matches upstream Zod `.strict()` schemas).
    let allowed: &[&str] = match transport.as_str() {
        "stdio" => &[
            "type",
            "command",
            "args",
            "cwd",
            "env",
            "enabled",
            "timeoutMs",
            "alwaysLoad",
            "isolation",
            "protocolVersion",
        ],
        _ => &[
            "type",
            "url",
            "headers",
            "oauth",
            "enabled",
            "timeoutMs",
            "alwaysLoad",
            "isolation",
            "protocolVersion",
        ],
    };
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown field `{key}`"));
        }
    }

    let common = parse_common(&map)?;

    match transport.as_str() {
        "stdio" => {
            let command = required_non_empty_string(&map, "command")?;
            let args = match map.get("args") {
                None => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| "args must contain only strings".to_string())
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(other) => {
                    return Err(format!(
                        "args must be an array of strings, got {}",
                        type_name(other)
                    ))
                }
            };
            let cwd = match map.get("cwd") {
                None => None,
                Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
                Some(_) => return Err("cwd must be a non-empty string".to_string()),
            };
            let env = parse_string_record(map.get("env"), "env")?;
            Ok(ServerConfig::Stdio(StdioServerConfig {
                command,
                args,
                cwd,
                env,
                common,
            }))
        }
        _ => {
            let url = required_non_empty_string(&map, "url")?;
            let headers = parse_string_record(map.get("headers"), "headers")?;
            let oauth = match map.get("oauth") {
                None => None,
                Some(value) => {
                    validate_oauth(value)?;
                    Some(value.clone())
                }
            };
            if transport == "http" {
                Ok(ServerConfig::Http(HttpServerConfig {
                    url,
                    headers,
                    oauth,
                    common,
                }))
            } else {
                Ok(ServerConfig::Sse(SseServerConfig {
                    url,
                    headers,
                    oauth,
                    common,
                }))
            }
        }
    }
}

fn parse_common(map: &Map<String, Value>) -> Result<CommonServerConfig, String> {
    let enabled = match map.get("enabled") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err("enabled must be a boolean".to_string()),
    };
    let timeout_ms = match map.get("timeoutMs") {
        None => None,
        Some(value) => {
            let number = value
                .as_f64()
                .filter(|number| number.is_finite() && *number > 0.0)
                .ok_or_else(|| "timeoutMs must be a positive number".to_string())?;
            let rounded = number.round();
            if !rounded.is_finite() || rounded <= 0.0 || rounded > u64::MAX as f64 {
                return Err("timeoutMs is out of range".to_string());
            }
            Some(rounded as u64)
        }
    };
    let always_load = match map.get("alwaysLoad") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err("alwaysLoad must be a boolean".to_string()),
    };
    let isolation = match map.get("isolation") {
        None => None,
        Some(Value::String(text)) if text == "session" => Some(Isolation::Session),
        Some(Value::String(text)) if text == "workspace" => Some(Isolation::Workspace),
        Some(other) => {
            return Err(format!(
                "isolation must be session or workspace, got {}",
                type_name(other)
            ))
        }
    };
    let protocol_version = match map.get("protocolVersion") {
        None => None,
        Some(value) => Some(ProtocolVersionMode::parse(value)?),
    };
    Ok(CommonServerConfig {
        enabled,
        timeout_ms,
        always_load,
        isolation,
        protocol_version,
        source: None,
    })
}

fn required_non_empty_string(map: &Map<String, Value>, key: &str) -> Result<String, String> {
    match map.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(format!("{key} must not be empty")),
        Some(other) => Err(format!("{key} must be a string, got {}", type_name(other))),
        None => Err(format!("missing required field `{key}`")),
    }
}

fn parse_string_record(
    value: Option<&Value>,
    field: &str,
) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let Some(object) = value.as_object() else {
        return Err(format!("{field} must be a string record"));
    };
    let mut result = BTreeMap::new();
    for (key, item) in object {
        let Some(text) = item.as_str() else {
            return Err(format!("{field}.{key} must be a string"));
        };
        result.insert(key.clone(), text.to_string());
    }
    Ok(result)
}

fn validate_oauth(value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err("oauth must be an object".to_string());
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Err("oauth.type is required".to_string());
    };
    match kind {
        "client_credentials" => {
            for key in ["clientId", "clientSecret"] {
                match object.get(key) {
                    Some(Value::String(text)) if !text.is_empty() => {}
                    _ => return Err(format!("oauth.{key} must be a non-empty string")),
                }
            }
            for (key, item) in object {
                match key.as_str() {
                    "type" | "clientId" | "clientSecret" | "scope" => {
                        if item.as_str().is_none() {
                            return Err(format!("oauth.{key} must be a string"));
                        }
                    }
                    "clientName" => {
                        if item.as_str().is_some_and(str::is_empty) {
                            return Err("oauth.clientName must not be empty".to_string());
                        }
                    }
                    other => return Err(format!("unknown oauth field `{other}`")),
                }
            }
            Ok(())
        }
        "authorization_code" => {
            for (key, item) in object {
                match key.as_str() {
                    "type" | "scope" => {
                        if item.as_str().is_none() {
                            return Err(format!("oauth.{key} must be a string"));
                        }
                    }
                    "clientId" | "clientSecret" | "clientName" | "redirectPath" => {
                        if item.as_str().is_some_and(str::is_empty) {
                            return Err(format!("oauth.{key} must not be empty"));
                        }
                        if !item.is_null() && item.as_str().is_none() {
                            return Err(format!("oauth.{key} must be a string"));
                        }
                    }
                    other => return Err(format!("unknown oauth field `{other}`")),
                }
            }
            Ok(())
        }
        other => Err(format!("unsupported oauth.type `{other}`")),
    }
}

/// Parse an `mcp.servers` / `mcpServers` record. Invalid servers are skipped and reported as
/// per-server diagnostics so one bad entry does not discard the rest.
pub fn parse_mcp_servers_map(
    value: &Value,
    path_prefix: &str,
) -> Result<(BTreeMap<String, ServerConfig>, Vec<ConfigDiagnostic>), String> {
    let Some(object) = value.as_object() else {
        return Err(format!("{path_prefix} must be an object"));
    };
    let mut servers = BTreeMap::new();
    let mut diagnostics = Vec::new();
    for (name, item) in object {
        match parse_server_config_value(item) {
            Ok(config) => {
                servers.insert(name.clone(), config);
            }
            Err(message) => diagnostics.push(ConfigDiagnostic {
                code: CONFIG_MCP_SERVER_INVALID.to_string(),
                path: format!("{path_prefix}.{name}"),
                severity: DiagnosticSeverity::Warning,
                message,
            }),
        }
    }
    Ok((servers, diagnostics))
}

/// Extract server configs from a WitCode config (`mcp.servers`) or Claude-style `.mcp.json`
/// (`mcpServers`). Returns an error only when the container itself has the wrong shape.
pub fn extract_mcp_servers_from_config(
    root: &Value,
) -> Result<(BTreeMap<String, ServerConfig>, Vec<ConfigDiagnostic>), String> {
    let Some(object) = root.as_object() else {
        return Err("MCP configuration must be a JSON object".to_string());
    };
    if let Some(mcp) = object.get("mcp") {
        let Some(mcp_object) = mcp.as_object() else {
            return Err("mcp must be an object".to_string());
        };
        if let Some(servers) = mcp_object.get("servers") {
            return parse_mcp_servers_map(servers, "mcp.servers");
        }
    }
    if let Some(servers) = object.get("mcpServers") {
        return parse_mcp_servers_map(servers, "mcpServers");
    }
    Ok((BTreeMap::new(), Vec::new()))
}

/// Canonical JSON serialization with recursively sorted object keys.
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[*key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Convert a server config into a `McpError::Config` if it cannot be executed by this crate.
pub fn validate_runtime_support(config: &ServerConfig) -> Result<(), McpError> {
    match config {
        ServerConfig::Stdio(_) => Ok(()),
        ServerConfig::Http(_) => {
            if config.protocol_version() == Some(ProtocolVersionMode::Modern20260728) {
                return Err(McpError::UnsupportedProtocolVersion(
                    "protocolVersion 2026-07-28 (modern server/discover era) is not implemented; use legacy or auto".to_string(),
                ));
            }
            Ok(())
        }
        ServerConfig::Sse(_) => Err(McpError::UnsupportedTransport(
            "legacy HTTP+SSE transport is not implemented in this phase; use type: \"http\""
                .to_string(),
        )),
    }
}

/// Redacted error display helper used by trust/config UI (never leaks header/env values).
pub fn redacted_config_summary(config: &ServerConfig, working_directory: Option<&str>) -> String {
    sanitize_mcp_stdio_stderr(&config.redacted_display(working_directory))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_stdio_http_and_legacy_aliases() {
        let stdio = parse_server_config_value(&json!({
            "command": "node",
            "args": ["server.js"],
            "environment": {"A": "1"},
            "enable": false,
            "timeoutMs": 1500,
            "protocolVersion": "legacy"
        }))
        .unwrap();
        match &stdio {
            ServerConfig::Stdio(config) => {
                assert_eq!(config.command, "node");
                assert_eq!(config.args, vec!["server.js"]);
                assert_eq!(config.env.get("A").map(String::as_str), Some("1"));
                assert_eq!(config.common.enabled, Some(false));
                assert!(!stdio.enabled());
                assert_eq!(config.common.timeout_ms, Some(1500));
                assert_eq!(
                    config.common.protocol_version,
                    Some(ProtocolVersionMode::Legacy)
                );
            }
            _ => panic!("expected stdio"),
        }

        let http = parse_server_config_value(&json!({
            "type": "remote",
            "url": "https://example.test/mcp",
            "http_headers": {"Authorization": "Bearer x"}
        }))
        .unwrap();
        match &http {
            ServerConfig::Http(config) => {
                assert_eq!(config.url, "https://example.test/mcp");
                assert_eq!(
                    config.headers.get("Authorization").map(String::as_str),
                    Some("Bearer x")
                );
                // http_headers alias must not remain as an unknown field.
                assert!(parse_server_config_value(&json!({
                    "type": "http",
                    "url": "https://example.test/mcp",
                    "headers": {},
                    "http_headers": {}
                }))
                .is_ok());
            }
            _ => panic!("expected http"),
        }
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_values_per_server() {
        let config = json!({
            "mcp": {
                "servers": {
                    "good": {"type": "stdio", "command": "node"},
                    "bad-protocol": {"type": "stdio", "command": "node", "protocolVersion": "v2"},
                    "bad-field": {"type": "http", "url": "https://x", "unknownOption": true},
                    "bad-timeout": {"type": "stdio", "command": "node", "timeoutMs": -1},
                    "bad-type": {"type": "websocket", "url": "ws://x"}
                }
            }
        });
        let (servers, diagnostics) = extract_mcp_servers_from_config(&config).unwrap();
        assert!(servers.contains_key("good"));
        assert_eq!(servers.len(), 1);
        assert_eq!(diagnostics.len(), 4);
        for diagnostic in &diagnostics {
            assert_eq!(diagnostic.code, CONFIG_MCP_SERVER_INVALID);
            assert_eq!(diagnostic.severity, DiagnosticSeverity::Warning);
        }
    }

    #[test]
    fn extracts_claude_style_mcp_json() {
        let (servers, diagnostics) = extract_mcp_servers_from_config(&json!({
            "mcpServers": {
                "fs": {"command": "npx", "args": ["-y", "pkg"]}
            }
        }))
        .unwrap();
        assert!(diagnostics.is_empty());
        let fs = servers.get("fs").unwrap();
        assert_eq!(fs.transport_type(), TransportKind::Stdio);
    }

    #[test]
    fn config_key_is_stable_for_field_order() {
        let a = parse_server_config_value(&json!({
            "type": "http", "url": "https://x/mcp", "headers": {"B": "2", "A": "1"}
        }))
        .unwrap();
        let b = parse_server_config_value(&json!({
            "headers": {"A": "1", "B": "2"}, "url": "https://x/mcp", "type": "http"
        }))
        .unwrap();
        assert_eq!(a.config_key(), b.config_key());
    }

    #[test]
    fn redacted_display_hides_values_and_credentials() {
        let http = parse_server_config_value(&json!({
            "type": "http",
            "url": "https://user:secret@example.test/mcp?token=abc",
            "headers": {"Authorization": "Bearer top-secret"}
        }))
        .unwrap();
        let display = http.redacted_display(None);
        assert!(display.contains("https://example.test/mcp"));
        assert!(display.contains("Authorization"));
        assert!(!display.contains("top-secret"));
        assert!(!display.contains("secret@"));
        assert!(!display.contains("token=abc"));

        let stdio = parse_server_config_value(&json!({
            "type": "stdio", "command": "node", "args": ["s.js"], "env": {"API_KEY": "secret-value"}
        }))
        .unwrap();
        let display = stdio.redacted_display(Some("/repo"));
        assert!(display.contains("API_KEY"));
        assert!(!display.contains("secret-value"));
        assert!(display.contains("/repo"));
    }

    #[test]
    fn runtime_support_fails_closed_for_sse_and_modern_pin() {
        let sse =
            parse_server_config_value(&json!({"type": "sse", "url": "http://127.0.0.1:1/sse"}))
                .unwrap();
        assert!(matches!(
            validate_runtime_support(&sse),
            Err(McpError::UnsupportedTransport(_))
        ));
        let modern = parse_server_config_value(&json!({
            "type": "http", "url": "http://127.0.0.1:1/mcp", "protocolVersion": "2026-07-28"
        }))
        .unwrap();
        assert!(matches!(
            validate_runtime_support(&modern),
            Err(McpError::UnsupportedProtocolVersion(_))
        ));
    }
}
