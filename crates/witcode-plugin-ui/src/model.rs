//! Wire types and validation mirroring the WitCode v4.2.0 plugin UI contracts
//! (`packages/services/src/plugin-ui-bridge/*.ts`, `gen-ui/contract.ts`,
//! `packages/shared/src/mcp-apps/*.ts`, `packages/shared/src/gen-ui/contract.ts`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

use crate::error::plain;
use crate::util::{
    is_lower_hex_64, is_valid_base64, json_compact_bytes, sha256_hex, utf16_len, utf8_len,
};
use witcode_rpc::Error;

// ── Shared MCP Apps constants ────────────────────────────────────────────────

pub const MCP_APPS_EXTENSION_ID: &str = "io.modelcontextprotocol/ui";
pub const MCP_APPS_RESOURCE_MIME_TYPE: &str = "text/html;profile=mcp-app";
pub const MCP_APPS_HTML_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const MCP_APPS_HTML_MIME_TYPES: [&str; 2] = [MCP_APPS_RESOURCE_MIME_TYPE, "text/html"];
pub const MCP_APPS_UI_READ_RESOURCE_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MCP_APPS_IMAGE_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const MCP_APPS_IMAGE_MIME_TYPES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];
pub const MCP_APPS_SAMPLING_TIMEOUT_MS: u64 = 60_000;
pub const MCP_APPS_SAMPLING_TRANSPORT_TIMEOUT_MS: u64 = 65_000;
pub const MCP_APPS_SAMPLING_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MCP_APPS_SAMPLING_MAX_BLOCKS: usize = 64;
pub const MCP_APPS_SAMPLING_MAX_PER_SESSION: usize = 4;
pub const MCP_APPS_SAMPLING_MAX_PER_AGENT: usize = 8;
pub const MCP_APPS_SAMPLING_MAX_OPERATIONS: usize = 4096;
pub const MCP_APPS_APP_TOOLS_MAX_PER_INSTANCE: usize = 50;
pub const MCP_APPS_APP_TOOL_NAME_MAX_CHARS: usize = 128;
pub const MCP_APPS_APP_TOOL_TITLE_MAX_CHARS: usize = 256;
pub const MCP_APPS_APP_TOOL_DESCRIPTION_MAX_CHARS: usize = 4096;
pub const MCP_APPS_APP_TOOL_SCHEMA_MAX_BYTES: usize = 64 * 1024;
pub const MCP_APPS_APP_TOOL_CLAIM_TIMEOUT_MS: u64 = 5_000;
pub const MCP_APPS_APP_TOOL_CALL_TIMEOUT_MS: u64 = 30_000;
pub const MCP_APPS_APP_TOOL_RESULT_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const MCP_APPS_APP_TOOL_ARGUMENTS_MAX_BYTES: usize = 1024 * 1024;
pub const MCP_APPS_APP_TOOLS_REFRESH_INTERVAL_MS: u64 = 1_000;
pub const MCP_APPS_APP_TOOL_ERROR_MESSAGE_MAX_CHARS: usize = 4096;
pub const MCP_APPS_APP_TOOL_CALL_ID_MAX_CHARS: usize = 128;
pub const MCP_APPS_APP_TOOL_MODEL_NAME_PREFIX: &str = "app__";

// ── Shared Gen UI constants ──────────────────────────────────────────────────

pub const GEN_UI_HTML_MAX_BYTES: usize = 5_000_000;
pub const GEN_UI_STATE_MAX_BYTES: usize = 16 * 1024;
pub const GEN_UI_STATE_MAX_ENTRIES: usize = 100;
pub const GEN_UI_CONTEXT_MAX_BYTES: usize = 64 * 1024;
pub const GEN_UI_OUTPUT_DIRECTORY: &str = "visualizations";
pub const GEN_UI_STATIC_DOMAINS: [&str; 8] = [
    "cdnjs.cloudflare.com",
    "esm.sh",
    "cdn.jsdelivr.net",
    "unpkg.com",
    "fonts.googleapis.com",
    "fonts.gstatic.com",
    "fonts.bunny.net",
    "zcode.z.ai",
];

// ── MCP App instance / sandbox types ─────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppInstance {
    pub runtime_id: String,
    pub generation: i64,
    pub app_identity: String,
    pub token: String,
}

impl McpAppInstance {
    pub fn validate(&self) -> Result<(), Error> {
        if self.runtime_id.is_empty() {
            return Err(plain(
                "Invalid MCP App instance: runtimeId must not be empty",
            ));
        }
        if self.generation <= 0 {
            return Err(plain(
                "Invalid MCP App instance: generation must be a positive integer",
            ));
        }
        if !is_lower_hex_64(&self.app_identity) {
            return Err(plain(
                "Invalid MCP App instance: appIdentity must be a 64-character lowercase hex digest",
            ));
        }
        if self.token.is_empty() {
            return Err(plain("Invalid MCP App instance: token must not be empty"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginUiWorkspaceTarget {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
}

impl PluginUiWorkspaceTarget {
    pub fn validate(&self) -> Result<(), Error> {
        validate_workspace_fields(&self.workspace_path, self.workspace_identity.as_deref())
    }
}

pub(crate) fn validate_workspace_fields(
    workspace_path: &str,
    workspace_identity: Option<&str>,
) -> Result<(), Error> {
    if workspace_path.is_empty() || utf16_len(workspace_path) > 4096 {
        return Err(plain("workspacePath must be between 1 and 4096 characters"));
    }
    if let Some(identity) = workspace_identity {
        if utf16_len(identity) > 4096 {
            return Err(plain("workspaceIdentity must be at most 4096 characters"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginUiPluginScope {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub instance: McpAppInstance,
    pub session_id: String,
    pub plugin_id: String,
    pub server_name: String,
}

impl PluginUiPluginScope {
    pub fn validate(&self) -> Result<(), Error> {
        validate_workspace_fields(&self.workspace_path, self.workspace_identity.as_deref())?;
        self.instance.validate()?;
        validate_session_id(&self.session_id)?;
        validate_non_empty(&self.plugin_id, "pluginId")?;
        validate_non_empty(&self.server_name, "serverName")?;
        Ok(())
    }

    pub fn workspace_key(&self) -> String {
        workspace_key(&self.workspace_path, self.workspace_identity.as_deref())
    }
}

pub(crate) fn workspace_key(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    workspace_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(workspace_path)
        .to_owned()
}

pub(crate) fn validate_session_id(session_id: &str) -> Result<(), Error> {
    if session_id.is_empty() || utf16_len(session_id) > 512 {
        return Err(plain("sessionId must be between 1 and 512 characters"));
    }
    Ok(())
}

pub(crate) fn validate_non_empty(value: &str, field: &str) -> Result<(), Error> {
    if value.is_empty() {
        return Err(plain(format!("{field} must not be empty")));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppCspRelaxations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsafe_eval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm_unsafe_eval: Option<bool>,
}

/// Normalized resource-level `_meta` (upstream `McpAppResourceMeta`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpAppResourceMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp: Option<McpToolUiCsp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp_relaxations: Option<McpAppCspRelaxations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefers_border: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_hint: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_frame_height: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_inline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_retention: Option<bool>,
}

impl McpAppResourceMeta {
    pub fn is_empty(&self) -> bool {
        self.csp.is_none()
            && self.csp_relaxations.is_none()
            && self.permissions.is_none()
            && self.prefers_border.is_none()
            && self.height_hint.is_none()
            && self.min_frame_height.is_none()
            && self.show_inline.is_none()
            && self.background_retention.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginUiPrepareSandboxParams {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub session_id: String,
    pub plugin_id: String,
    pub server_name: String,
    pub scope_id: String,
    pub resource_uri: String,
    pub owner_web_contents_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp: Option<McpToolUiCsp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefers_border: Option<bool>,
}

impl PluginUiPrepareSandboxParams {
    pub fn validate(&self) -> Result<(), Error> {
        validate_workspace_fields(&self.workspace_path, self.workspace_identity.as_deref())?;
        validate_session_id(&self.session_id)?;
        validate_non_empty(&self.plugin_id, "pluginId")?;
        validate_non_empty(&self.server_name, "serverName")?;
        if self.scope_id.is_empty() || utf16_len(&self.scope_id) > 4096 {
            return Err(plain("scopeId must be between 1 and 4096 characters"));
        }
        if self.resource_uri.is_empty() || utf16_len(&self.resource_uri) > 2048 {
            return Err(plain("resourceUri must be between 1 and 2048 characters"));
        }
        if self.owner_web_contents_id <= 0 {
            return Err(plain("ownerWebContentsId must be a positive integer"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiCallToolParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Json>>,
    pub call_id: String,
}

impl PluginUiCallToolParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        validate_non_empty(&self.tool_name, "toolName")?;
        validate_call_id(&self.call_id)?;
        Ok(())
    }
}

pub(crate) fn validate_call_id(call_id: &str) -> Result<(), Error> {
    if call_id.is_empty() || utf16_len(call_id) > 128 {
        return Err(plain("callId must be between 1 and 128 characters"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiCancelToolCallParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub call_id: String,
}

impl PluginUiCancelToolCallParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        validate_call_id(&self.call_id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiCallToolResult {
    pub content: Vec<Map<String, Json>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Json>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiCancelCallResult {
    pub cancelled: bool,
}

// ── Resource proxy types ─────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResourceContent {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Json>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpReadResourceResult {
    pub contents: Vec<McpResourceContent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiResourceContent {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiReadResourceResult {
    pub contents: Vec<PluginUiResourceContent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiReadResourceParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub uri: String,
}

impl PluginUiReadResourceParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        validate_uri(&self.uri)
    }
}

pub(crate) fn validate_uri(uri: &str) -> Result<(), Error> {
    if uri.is_empty() || utf16_len(uri) > 2048 {
        return Err(plain("uri must be between 1 and 2048 characters"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiReadMcpResourceParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiListResourcesParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl PluginUiListResourcesParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        if let Some(cursor) = &self.cursor {
            if cursor.is_empty() || utf16_len(cursor) > 2048 {
                return Err(plain("cursor must be between 1 and 2048 characters"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiResourceDescriptor {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Json>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiListResourcesResult {
    pub resources: Vec<PluginUiResourceDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiResourceTemplateDescriptor {
    pub uri_template: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiListResourceTemplatesResult {
    pub resource_templates: Vec<PluginUiResourceTemplateDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiResourceSubscriptionParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub scope_id: String,
    pub generation: i64,
    pub uri: String,
}

impl PluginUiResourceSubscriptionParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        if self.scope_id.is_empty() || utf16_len(&self.scope_id) > 256 {
            return Err(plain("scopeId must be between 1 and 256 characters"));
        }
        if self.generation < 0 {
            return Err(plain("generation must be a non-negative integer"));
        }
        validate_uri(&self.uri)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SurfaceTitle {
    Text(String),
    I18n(BTreeMap<String, String>),
}

/// `WitCodePluginUiSurface` (shared protocol module).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiSurfaceEntry {
    pub plugin_id: String,
    pub plugin_name: String,
    pub id: String,
    pub title: SurfaceTitle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub server: String,
    pub resource_uri: String,
    pub availability: String,
}

impl PluginUiSurfaceEntry {
    pub fn validate(&self) -> Result<(), Error> {
        validate_non_empty(&self.plugin_id, "pluginId")?;
        validate_non_empty(&self.plugin_name, "pluginName")?;
        validate_non_empty(&self.id, "id")?;
        if utf16_len(&self.id) > 128 {
            return Err(plain("id must be at most 128 characters"));
        }
        match &self.title {
            SurfaceTitle::Text(text) => validate_non_empty(text, "title")?,
            SurfaceTitle::I18n(map) => {
                if map.is_empty() {
                    return Err(plain("title must not be empty"));
                }
            }
        }
        validate_non_empty(&self.server, "server")?;
        validate_uri(&self.resource_uri)?;
        if self.availability != "session" {
            return Err(plain("availability must be \"session\""));
        }
        Ok(())
    }
}

// ── Sandbox handle / register input ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSandboxHandle {
    pub instance: McpAppInstance,
    pub sandbox_id: String,
    pub init_id: i64,
    pub shell_url: String,
    pub partition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_meta: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSandboxRegisterInput {
    pub instance: McpAppInstance,
    pub owner_web_contents_id: i64,
    pub scope_id: String,
    pub html: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp: Option<McpToolUiCsp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp_relaxations: Option<McpAppCspRelaxations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefers_border: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_hint: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_frame_height: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_inline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_retention: Option<bool>,
}

/// Host-side sandbox registration callback (desktop main process boundary).
pub trait SandboxRegistrar: Send + Sync {
    fn register_sandbox(
        &self,
        input: PluginSandboxRegisterInput,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<PluginSandboxHandle, Error>> + Send + '_>,
    >;
}

impl<F> SandboxRegistrar for F
where
    F: Fn(
            PluginSandboxRegisterInput,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<PluginSandboxHandle, Error>>
                    + Send
                    + 'static,
            >,
        > + Send
        + Sync,
{
    fn register_sandbox(
        &self,
        input: PluginSandboxRegisterInput,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<PluginSandboxHandle, Error>> + Send + '_>,
    > {
        self(input)
    }
}

// ── Sampling types ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SamplingAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum SamplingContentBlock {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<SamplingAnnotations>,
        #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Map<String, Json>>,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<SamplingAnnotations>,
        #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Map<String, Json>>,
    },
}

impl SamplingContentBlock {
    fn meta(&self) -> Option<&Map<String, Json>> {
        match self {
            Self::Text { meta, .. } | Self::Image { meta, .. } => meta.as_ref(),
        }
    }

    fn annotations(&self) -> Option<&SamplingAnnotations> {
        match self {
            Self::Text { annotations, .. } | Self::Image { annotations, .. } => {
                annotations.as_ref()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SamplingContent {
    Single(SamplingContentBlock),
    Multiple(Vec<SamplingContentBlock>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SamplingMessage {
    pub role: String,
    pub content: SamplingContent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SamplingModelHint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SamplingModelPreferences {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hints: Option<Vec<SamplingModelHint>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_priority: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_priority: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intelligence_priority: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppsSamplingParams {
    pub messages: Vec<SamplingMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub max_tokens: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_preferences: Option<SamplingModelPreferences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Json>>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Json>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppsSamplingContent {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppsSamplingResult {
    pub role: String,
    pub model: String,
    pub content: McpAppsSamplingContent,
    pub stop_reason: String,
}

impl McpAppsSamplingResult {
    pub fn validate(&self) -> Result<(), Error> {
        validate_sampling_result(self).map_err(plain)
    }
}

pub fn validate_sampling_result(result: &McpAppsSamplingResult) -> Result<(), String> {
    if result.role != "assistant" {
        return Err("Sampling result role must be assistant".to_owned());
    }
    if result.model.is_empty() {
        return Err("Sampling result model must not be empty".to_owned());
    }
    if result.content.kind != "text" {
        return Err("Sampling result content type must be text".to_owned());
    }
    if utf8_len(&result.content.text) > MCP_APPS_SAMPLING_MAX_BYTES {
        return Err("Sampling result content exceeds host limits".to_owned());
    }
    if result.stop_reason.is_empty() {
        return Err("Sampling result stopReason must not be empty".to_owned());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiSamplingParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub operation_id: String,
    pub request: McpAppsSamplingParams,
}

impl PluginUiSamplingParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        if self.operation_id.is_empty() || utf16_len(&self.operation_id) > 128 {
            return Err(plain("operationId must be between 1 and 128 characters"));
        }
        validate_mcp_apps_sampling_params(&self.request).map_err(plain)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiCancelSamplingParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub operation_id: String,
}

impl PluginUiCancelSamplingParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        if self.operation_id.is_empty() || utf16_len(&self.operation_id) > 128 {
            return Err(plain("operationId must be between 1 and 128 characters"));
        }
        Ok(())
    }
}

fn validate_annotations(annotations: &SamplingAnnotations) -> Result<(), String> {
    if let Some(audience) = &annotations.audience {
        for role in audience {
            if role != "user" && role != "assistant" {
                return Err("Sampling annotation audience must be user or assistant".to_owned());
            }
        }
    }
    if let Some(priority) = annotations.priority {
        if !priority.is_finite() || !(0.0..=1.0).contains(&priority) {
            return Err("Sampling annotation priority must be between 0 and 1".to_owned());
        }
    }
    Ok(())
}

/// Validates upstream `mcpAppsSamplingParamsSchema`.
pub fn validate_mcp_apps_sampling_params(params: &McpAppsSamplingParams) -> Result<(), String> {
    if params.messages.is_empty() || params.messages.len() > MCP_APPS_SAMPLING_MAX_BLOCKS {
        return Err("Sampling messages must contain between 1 and 64 entries".to_owned());
    }
    if params.max_tokens <= 0 || params.max_tokens > 9_007_199_254_740_991 {
        return Err("Sampling maxTokens must be a positive safe integer".to_owned());
    }
    if let Some(include_context) = &params.include_context {
        if include_context != "none" {
            return Err("Sampling includeContext must be \"none\"".to_owned());
        }
    }
    if let Some(system_prompt) = &params.system_prompt {
        if utf8_len(system_prompt) > MCP_APPS_SAMPLING_MAX_BYTES {
            return Err("Sampling systemPrompt is too large".to_owned());
        }
    }
    if let Some(preferences) = &params.model_preferences {
        if let Some(hints) = &preferences.hints {
            if hints.len() > 16 {
                return Err("Sampling modelPreferences.hints allows at most 16 entries".to_owned());
            }
            for hint in hints {
                if let Some(name) = &hint.name {
                    if utf16_len(name) > 256 {
                        return Err(
                            "Sampling modelPreferences hint name must be at most 256 characters"
                                .to_owned(),
                        );
                    }
                }
            }
        }
        for (label, value) in [
            ("costPriority", preferences.cost_priority),
            ("speedPriority", preferences.speed_priority),
            ("intelligencePriority", preferences.intelligence_priority),
        ] {
            if let Some(priority) = value {
                if !priority.is_finite() || !(0.0..=1.0).contains(&priority) {
                    return Err(format!(
                        "Sampling modelPreferences.{label} must be between 0 and 1"
                    ));
                }
            }
        }
    }

    let mut blocks: Vec<&SamplingContentBlock> = Vec::new();
    for message in &params.messages {
        if message.role != "user" && message.role != "assistant" {
            return Err("Sampling message role must be user or assistant".to_owned());
        }
        match &message.content {
            SamplingContent::Single(block) => blocks.push(block),
            SamplingContent::Multiple(list) => {
                if list.is_empty() || list.len() > MCP_APPS_SAMPLING_MAX_BLOCKS {
                    return Err(
                        "Sampling message content must contain between 1 and 64 blocks".to_owned(),
                    );
                }
                blocks.extend(list.iter());
            }
        }
    }
    if blocks.len() > MCP_APPS_SAMPLING_MAX_BLOCKS {
        return Err("Sampling content exceeds host limits".to_owned());
    }

    let mut content_bytes = utf8_len(params.system_prompt.as_deref().unwrap_or(""));
    for block in &blocks {
        match block {
            SamplingContentBlock::Text {
                text, annotations, ..
            } => {
                if utf8_len(text) > MCP_APPS_SAMPLING_MAX_BYTES {
                    return Err("Sampling text block is too large".to_owned());
                }
                if let Some(annotations) = annotations {
                    validate_annotations(annotations)?;
                }
                content_bytes += utf8_len(text);
            }
            SamplingContentBlock::Image {
                mime_type,
                data,
                annotations,
                ..
            } => {
                if !MCP_APPS_IMAGE_MIME_TYPES.contains(&mime_type.as_str()) {
                    return Err(format!(
                        "Sampling image mimeType is not allowed: {mime_type}"
                    ));
                }
                let max_base64 = (MCP_APPS_IMAGE_MAX_BYTES.div_ceil(3)) * 4;
                if data.is_empty()
                    || data.len() > max_base64
                    || !is_valid_base64(data)
                    || crate::util::decoded_base64_length(data) > MCP_APPS_IMAGE_MAX_BYTES
                {
                    return Err("Sampling image data is invalid or too large".to_owned());
                }
                if let Some(annotations) = annotations {
                    validate_annotations(annotations)?;
                }
                content_bytes += crate::util::decoded_base64_length(data);
            }
        }
    }

    // metadata + _meta + per-block { _meta, annotations } count toward the budget.
    let mut metadata_root = Map::new();
    if let Some(metadata) = &params.metadata {
        metadata_root.insert("metadata".to_owned(), Json::Object(metadata.clone()));
    }
    if let Some(meta) = &params.meta {
        metadata_root.insert("_meta".to_owned(), Json::Object(meta.clone()));
    }
    let mut block_metadata: Vec<Json> = Vec::with_capacity(blocks.len());
    for block in &blocks {
        let mut entry = Map::new();
        if let Some(meta) = block.meta() {
            entry.insert("_meta".to_owned(), Json::Object(meta.clone()));
        }
        if let Some(annotations) = block.annotations() {
            entry.insert(
                "annotations".to_owned(),
                serde_json::to_value(annotations).map_err(|error| error.to_string())?,
            );
        }
        block_metadata.push(Json::Object(entry));
    }
    metadata_root.insert("blockMetadata".to_owned(), Json::Array(block_metadata));
    let metadata_bytes =
        json_compact_bytes(&Json::Object(metadata_root)).map_err(|error| error.to_string())?;
    if content_bytes + metadata_bytes > MCP_APPS_SAMPLING_MAX_BYTES {
        return Err("Sampling content exceeds host limits".to_owned());
    }
    Ok(())
}

// ── App-Provided Tools types ─────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppsAppToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppsAppToolDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Map<String, Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Map<String, Json>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpAppsAppToolAnnotations>,
}

fn validate_object_schema(schema: &Map<String, Json>, field: &str) -> Result<(), String> {
    if schema.get("type").and_then(Json::as_str) != Some("object") {
        return Err("schema type must be object".to_owned());
    }
    let bytes =
        json_compact_bytes(&Json::Object(schema.clone())).map_err(|error| error.to_string())?;
    if bytes > MCP_APPS_APP_TOOL_SCHEMA_MAX_BYTES {
        return Err("schema is too large".to_owned());
    }
    let _ = field;
    Ok(())
}

impl McpAppsAppToolDescriptor {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() || utf16_len(&self.name) > MCP_APPS_APP_TOOL_NAME_MAX_CHARS {
            return Err("Invalid tool name".to_owned());
        }
        if let Some(title) = &self.title {
            if utf16_len(title) > MCP_APPS_APP_TOOL_TITLE_MAX_CHARS {
                return Err("Tool title is too long".to_owned());
            }
        }
        if let Some(description) = &self.description {
            if utf16_len(description) > MCP_APPS_APP_TOOL_DESCRIPTION_MAX_CHARS {
                return Err("Tool description is too long".to_owned());
            }
        }
        validate_object_schema(&self.input_schema, "inputSchema")?;
        if let Some(output_schema) = &self.output_schema {
            validate_object_schema(output_schema, "outputSchema")?;
        }
        if let Some(annotations) = &self.annotations {
            if let Some(title) = &annotations.title {
                if utf16_len(title) > MCP_APPS_APP_TOOL_TITLE_MAX_CHARS {
                    return Err("Tool annotation title is too long".to_owned());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiAppToolInstanceParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub scope_id: String,
    pub generation: i64,
}

impl PluginUiAppToolInstanceParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        validate_app_tool_scope_id(&self.scope_id)?;
        if self.generation < 0 {
            return Err(plain("generation must be a non-negative integer"));
        }
        Ok(())
    }
}

fn validate_app_tool_scope_id(scope_id: &str) -> Result<(), Error> {
    if scope_id.is_empty() || utf16_len(scope_id) > 256 {
        return Err(plain("scopeId must be between 1 and 256 characters"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiRegisterAppToolsParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub scope_id: String,
    pub generation: i64,
    pub tools: Vec<McpAppsAppToolDescriptor>,
}

impl PluginUiRegisterAppToolsParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        validate_app_tool_scope_id(&self.scope_id)?;
        if self.generation < 0 {
            return Err(plain("generation must be a non-negative integer"));
        }
        if self.tools.len() > MCP_APPS_APP_TOOLS_MAX_PER_INSTANCE {
            return Err(plain(format!(
                "App tools may register at most {MCP_APPS_APP_TOOLS_MAX_PER_INSTANCE} tools per instance"
            )));
        }
        for tool in &self.tools {
            tool.validate().map_err(plain)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredAppTool {
    pub name: String,
    pub model_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiRegisterAppToolsResult {
    pub tools: Vec<RegisteredAppTool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiUnregisterAppToolsResult {
    pub removed: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpAppsAppToolCallResult {
    pub content: Vec<Map<String, Json>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Json>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiAppToolCallParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub scope_id: String,
    pub generation: i64,
    pub call_id: String,
}

impl PluginUiAppToolCallParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        validate_app_tool_scope_id(&self.scope_id)?;
        if self.generation < 0 {
            return Err(plain("generation must be a non-negative integer"));
        }
        if self.call_id.is_empty() || utf16_len(&self.call_id) > MCP_APPS_APP_TOOL_CALL_ID_MAX_CHARS
        {
            return Err(plain("callId must be between 1 and 128 characters"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginUiAppToolError {
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiResolveAppToolCallParams {
    #[serde(flatten)]
    pub scope: PluginUiPluginScope,
    pub scope_id: String,
    pub generation: i64,
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<McpAppsAppToolCallResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PluginUiAppToolError>,
}

impl PluginUiResolveAppToolCallParams {
    pub fn validate(&self) -> Result<(), Error> {
        self.scope.validate()?;
        validate_app_tool_scope_id(&self.scope_id)?;
        if self.generation < 0 {
            return Err(plain("generation must be a non-negative integer"));
        }
        if self.call_id.is_empty() || utf16_len(&self.call_id) > MCP_APPS_APP_TOOL_CALL_ID_MAX_CHARS
        {
            return Err(plain("callId must be between 1 and 128 characters"));
        }
        match (&self.result, &self.error) {
            (Some(_), None) | (None, Some(_)) => {}
            _ => return Err(plain("exactly one of result or error is required")),
        }
        if let Some(error) = &self.error {
            if utf16_len(&error.message) > MCP_APPS_APP_TOOL_ERROR_MESSAGE_MAX_CHARS {
                return Err(plain("App tool error message is too long"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiAppToolAcceptedResult {
    pub accepted: bool,
}

/// Mailbox call request delivered to the renderer (upstream `McpAppsAppToolCallRequest`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpAppsAppToolCallRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Map<String, Json>,
}

// ── Gen UI types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenUiScope {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub session_id: String,
}

impl GenUiScope {
    pub fn validate(&self) -> Result<(), Error> {
        validate_workspace_fields(&self.workspace_path, self.workspace_identity.as_deref())?;
        validate_session_id(&self.session_id)
    }

    /// `buildGenUiScopeKey(scope)` = `JSON.stringify([workspaceIdentity?.trim() || workspacePath, sessionId])`.
    pub fn scope_key(&self) -> String {
        let workspace =
            crate::model::workspace_key(&self.workspace_path, self.workspace_identity.as_deref());
        serde_json::to_string(&Json::Array(vec![
            Json::String(workspace),
            Json::String(self.session_id.clone()),
        ]))
        .unwrap_or_else(|_| "[]".to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenUiStateTarget {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub session_id: String,
    pub path: String,
}

impl GenUiStateTarget {
    pub fn validate(&self) -> Result<(), Error> {
        validate_workspace_fields(&self.workspace_path, self.workspace_identity.as_deref())?;
        validate_session_id(&self.session_id)?;
        validate_gen_ui_path(&self.path)
    }

    pub fn scope(&self) -> GenUiScope {
        GenUiScope {
            workspace_path: self.workspace_path.clone(),
            workspace_identity: self.workspace_identity.clone(),
            session_id: self.session_id.clone(),
        }
    }

    pub fn scope_key(&self) -> String {
        self.scope().scope_key()
    }
}

/// Validates upstream `genUiPathSchema`: absolute executor path to a
/// lowercase-hyphenated `.html` file, no `..`, no NUL/CR/LF, <= 4096 chars.
pub fn validate_gen_ui_path(path: &str) -> Result<(), Error> {
    let invalid =
        || plain("Expected an absolute executor path to a lowercase-hyphenated HTML file");
    if path.is_empty() || utf16_len(path) > 4096 {
        return Err(invalid());
    }
    if path.contains('\0') || path.contains('\r') || path.contains('\n') {
        return Err(invalid());
    }
    let segments: Vec<&str> = path.split(['/', '\\']).collect();
    if segments.contains(&"..") {
        return Err(invalid());
    }
    let absolute = path.starts_with('/') || path.starts_with('\\') || {
        let bytes = path.as_bytes();
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\')
    };
    if !absolute {
        return Err(invalid());
    }
    let filename = segments.last().copied().unwrap_or("");
    if !is_gen_ui_html_filename(filename) {
        return Err(invalid());
    }
    Ok(())
}

fn is_gen_ui_html_filename(filename: &str) -> bool {
    let Some(stem) = filename.strip_suffix(".html") else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    stem.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawGenUiWidgetState {
    #[serde(default)]
    model_content: Json,
    #[serde(default)]
    private_content: Json,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RawGenUiWidgetState")]
pub struct GenUiWidgetState {
    pub model_content: Json,
    pub private_content: Json,
}

impl TryFrom<RawGenUiWidgetState> for GenUiWidgetState {
    type Error = String;

    fn try_from(raw: RawGenUiWidgetState) -> Result<Self, Self::Error> {
        let state = Self {
            model_content: raw.model_content,
            private_content: raw.private_content,
        };
        let bytes = json_compact_bytes(&state).map_err(|error| error.to_string())?;
        if bytes > GEN_UI_STATE_MAX_BYTES {
            return Err("Widget state exceeds 16 KiB".to_owned());
        }
        Ok(state)
    }
}

impl GenUiWidgetState {
    pub fn new(model_content: Json, private_content: Json) -> Result<Self, Error> {
        let state = Self {
            model_content,
            private_content,
        };
        let bytes = json_compact_bytes(&state).map_err(|error| plain(error.to_string()))?;
        if bytes > GEN_UI_STATE_MAX_BYTES {
            return Err(plain("Widget state exceeds 16 KiB"));
        }
        Ok(state)
    }

    /// Compact `JSON.stringify(state)` form used for durable notifications.
    pub fn serialized(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "null".to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenUiStateEntry {
    pub path: String,
    pub state: GenUiWidgetState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenUiStateChange {
    pub target: GenUiStateTarget,
    pub state: Option<GenUiWidgetState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenUiDocument {
    pub path: String,
    pub html: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenUiSetStateParams {
    pub target: GenUiStateTarget,
    pub state: GenUiWidgetState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenUiPrepareParams {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub session_id: String,
    pub path: String,
    pub html: String,
    pub owner_web_contents_id: i64,
    pub instance_key: String,
}

impl GenUiPrepareParams {
    pub fn validate(&self) -> Result<(), Error> {
        let target = self.target();
        target.validate()?;
        if self.owner_web_contents_id <= 0 {
            return Err(plain("ownerWebContentsId must be a positive integer"));
        }
        if self.instance_key.is_empty() || utf16_len(&self.instance_key) > 1024 {
            return Err(plain("instanceKey must be between 1 and 1024 characters"));
        }
        Ok(())
    }

    pub fn target(&self) -> GenUiStateTarget {
        GenUiStateTarget {
            workspace_path: self.workspace_path.clone(),
            workspace_identity: self.workspace_identity.clone(),
            session_id: self.session_id.clone(),
            path: self.path.clone(),
        }
    }
}

/// Validates an upstream `gen-ui` state record file and returns its pieces.
pub fn validate_gen_ui_state_record(
    value: &Json,
) -> Result<(GenUiStateTarget, GenUiWidgetState, f64), String> {
    let object = value
        .as_object()
        .ok_or_else(|| "Invalid Gen UI state record".to_owned())?;
    if object.len() != 3
        || !object.contains_key("target")
        || !object.contains_key("state")
        || !object.contains_key("updatedAt")
    {
        return Err("Invalid Gen UI state record".to_owned());
    }
    let target: GenUiStateTarget = serde_json::from_value(object["target"].clone())
        .map_err(|error| format!("Invalid Gen UI state record: {error}"))?;
    target
        .validate()
        .map_err(|error| format!("Invalid Gen UI state record: {}", error.message()))?;
    let state: GenUiWidgetState =
        serde_json::from_value(object["state"].clone()).map_err(|error| error.to_string())?;
    let updated_at = object["updatedAt"]
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(|| "Invalid Gen UI state record".to_owned())?;
    Ok((target, state, updated_at))
}

/// Computes `appIdentity` for Gen UI sandbox registration.
pub fn gen_ui_app_identity(target: &GenUiStateTarget) -> String {
    let scope_key = target.scope_key();
    let input = Json::Array(vec![
        Json::String("gen-ui".to_owned()),
        Json::String(scope_key),
        Json::String(target.path.clone()),
    ]);
    let serialized = serde_json::to_string(&input).unwrap_or_default();
    sha256_hex(&serialized)
}
