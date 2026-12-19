//! Plugin-UI bridge backend backed by the workspace MCP runtime.
//!
//! Implements the resource-read / resource-list operations that
//! `plugin-ui-bridge` proxies to the workspace agent (`readMcpResource`,
//! `readMcpResourceForUi`, `listMcpResourcesForUi`,
//! `listMcpResourceTemplatesForUi`) plus instance identity issuance and
//! validation. All UI-originated reads are fail-closed:
//!
//! - the server must belong to the calling plugin namespace
//!   (`plugin:<pluginId>:<server>`) and exist in the workspace runtime;
//! - the `instance` must have been registered by the agent side for the exact
//!   workspace/session/plugin/server tuple;
//! - UI-originated `resources/read` results must use an allowlisted MIME type
//!   (same semantics as the upstream `MCP_APPS_UI_READ_RESOURCE_MIME_ALLOWLIST`,
//!   including the 8 MiB cap enforced by `PluginUiBridgeService`).
//!
//! Sandbox registration (`register_sandbox`) and UI tool calls stay
//! unavailable here: sandboxes are a desktop capability, and UI tool calls
//! must not bypass the agent approval pipeline.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::OptionalExtension;
use witcode_extensions::{PluginMetadata, PluginStore};
use witcode_mcp_runtime::{McpRuntimeError, ReadResourceResult as RuntimeReadResourceResult};
use witcode_plugin_ui::{
    bridge_error, McpAppInstance, McpReadResourceResult, McpResourceContent, PluginUiBridgeBackend,
    PluginUiFuture, PluginUiListResourceTemplatesResult, PluginUiListResourcesParams,
    PluginUiListResourcesResult, PluginUiPluginScope, PluginUiPrepareSandboxParams,
    PluginUiReadMcpResourceParams, PluginUiReadResourceParams, PluginUiReadResourceResult,
    PluginUiResourceContent, PluginUiResourceDescriptor, PluginUiResourceTemplateDescriptor,
};
use witcode_storage::paths::WitcodePaths;
use witcode_v4::runtime::InMemoryRuntime;

use super::{HostMcpRuntime, HostMcpWorkspaceHandle};

/// Upstream `MCP_APPS_UI_READ_RESOURCE_MIME_ALLOWLIST`（`resourceMime.ts`）。
///
/// 与上游保持一致：以 `/` 结尾的条目按前缀匹配，其余按精确 MIME 匹配
/// （比较时忽略大小写与 `;` 参数）。
const UI_READ_RESOURCE_MIME_ALLOWLIST: &[&str] = &[
    "text/",
    "application/json",
    "application/xml",
    "application/yaml",
    "application/x-yaml",
    "application/pdf",
    "application/rtf",
    "application/msword",
    "application/vnd.ms-excel",
    "application/vnd.ms-powerpoint",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.oasis.opendocument.text",
    "application/vnd.oasis.opendocument.spreadsheet",
    "application/vnd.oasis.opendocument.presentation",
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/svg+xml",
    "image/gif",
    "image/avif",
    "image/bmp",
    "image/tiff",
    "image/x-icon",
    "image/vnd.microsoft.icon",
    "image/heic",
    "image/heif",
    "audio/mpeg",
    "audio/mp4",
    "audio/ogg",
    "audio/wav",
    "audio/x-wav",
    "audio/webm",
    "audio/aac",
    "audio/flac",
    "video/mp4",
    "video/webm",
    "video/ogg",
    "video/quicktime",
    "video/mpeg",
    "application/zip",
    "application/gzip",
    "application/x-gzip",
    "application/x-tar",
    "application/x-7z-compressed",
    "application/vnd.rar",
    "font/woff",
    "font/woff2",
    "font/ttf",
    "font/otf",
    "model/gltf+json",
    "model/gltf-binary",
    "application/octet-stream",
];

/// 插件命名空间归属校验：`server_name` 必须形如 `plugin:<pluginId>:<非空 server>`。
/// 返回 short server name。
fn plugin_server_short_name<'a>(plugin_id: &str, server_name: &'a str) -> Option<&'a str> {
    if plugin_id.is_empty() {
        return None;
    }
    let prefix = format!("plugin:{plugin_id}:");
    server_name
        .strip_prefix(&prefix)
        .filter(|server| !server.is_empty())
}

fn plugin_owns_server(plugin_id: &str, server_name: &str) -> bool {
    plugin_server_short_name(plugin_id, server_name).is_some()
}

/// 与上游 `isMcpAppsUiReadResourceMimeAllowed` 相同的判定语义；空 MIME 拒绝。
fn ui_read_resource_mime_allowed(mime_type: &str) -> bool {
    let essence = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if essence.is_empty() {
        return false;
    }
    UI_READ_RESOURCE_MIME_ALLOWLIST.iter().any(|entry| {
        if entry.ends_with('/') {
            essence.starts_with(*entry)
        } else {
            essence == *entry
        }
    })
}

/// 已登记的 Plugin-UI MCP App 实例（agent 侧归属校验的最高优先级依据）。
#[derive(Clone)]
struct RegisteredPluginUiInstance {
    workspace_path: String,
    workspace_identity: Option<String>,
    session_id: String,
    plugin_id: String,
    server_name: String,
    instance: McpAppInstance,
}

impl RegisteredPluginUiInstance {
    fn matches_scope(&self, scope: &PluginUiPluginScope) -> bool {
        self.workspace_path == scope.workspace_path
            && self.workspace_identity == scope.workspace_identity
            && self.session_id == scope.session_id
            && self.plugin_id == scope.plugin_id
            && self.server_name == scope.server_name
            && self.instance == scope.instance
    }
}

/// Host 进程内的 Plugin-UI 实例登记表（按 instance token 索引）。
///
/// 保存在 [`HostMcpRuntime`] 上而不是单个 backend 实例里：桌面主进程可能为沙箱
/// 另建 backend，但实例身份归属必须由同一个 agent 侧登记表校验。
#[derive(Default)]
pub(crate) struct PluginUiInstanceRegistry {
    instances: Mutex<HashMap<String, RegisteredPluginUiInstance>>,
}

impl PluginUiInstanceRegistry {
    fn register(&self, record: RegisteredPluginUiInstance) {
        self.instances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(record.instance.token.clone(), record);
    }

    fn get(&self, instance: &McpAppInstance) -> Option<RegisteredPluginUiInstance> {
        self.instances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&instance.token)
            .filter(|record| record.instance == *instance)
            .cloned()
    }

    fn take(&self, scope: &PluginUiPluginScope) -> bool {
        let mut instances = self
            .instances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = instances.get(&scope.instance.token) else {
            return false;
        };
        if record.instance != scope.instance || !record.matches_scope(scope) {
            return false;
        }
        instances.remove(&scope.instance.token);
        true
    }
}

/// 受信任的 session 归属查询：校验 session 存在且绑定到调用方 workspace。
///
/// 持久化 `session` 行是权威来源（存在且未删除时按 `workspace_id`/`directory`
/// 校验归属，与 `witcode-session` 的 `ensure_row_workspace_matches` 语义一致）；
/// 无持久化行时回退到 V4 runtime 的 session → workspace 绑定。
struct PluginUiSessionAuthority {
    paths: WitcodePaths,
    v4_runtime: Arc<InMemoryRuntime>,
}

struct SessionBindingRow {
    workspace_id: Option<String>,
    directory: String,
}

fn read_session_binding(
    paths: &WitcodePaths,
    session_id: &str,
) -> Result<Option<SessionBindingRow>, String> {
    let path = paths.session_db_path();
    if !path.is_file() {
        return Ok(None);
    }
    let connection = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let _ = connection.busy_timeout(std::time::Duration::from_secs(5));
    connection
        .query_row(
            "SELECT workspace_id, directory, time_deleted FROM session WHERE id = ?1",
            [session_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| error.to_string())
        .map(|row| {
            row.and_then(|(workspace_id, directory, time_deleted)| {
                if time_deleted.is_some() {
                    return None;
                }
                Some(SessionBindingRow {
                    workspace_id,
                    directory: directory.unwrap_or_default(),
                })
            })
        })
}

fn scope_workspace_key(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    workspace_identity
        .map(str::trim)
        .filter(|identity| !identity.is_empty())
        .unwrap_or(workspace_path)
        .to_owned()
}

impl PluginUiSessionAuthority {
    async fn authorize(
        &self,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        session_id: &str,
    ) -> Result<(), witcode_rpc::Error> {
        let v4_workspace = self.v4_runtime.session_workspace_id(session_id);
        let paths = self.paths.clone();
        let session_for_lookup = session_id.to_owned();
        let binding =
            tokio::task::spawn_blocking(move || read_session_binding(&paths, &session_for_lookup))
                .await
                .map_err(|error| {
                    bridge_error(
                        "mcp_runtime_unavailable",
                        format!("Session lookup task failed: {error}"),
                    )
                })?
                .map_err(|error| {
                    bridge_error(
                        "mcp_runtime_unavailable",
                        format!("Session store is unavailable: {error}"),
                    )
                })?;

        match binding {
            Some(row) => {
                let row_identity = row
                    .workspace_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|identity| !identity.is_empty());
                let matches = match row_identity {
                    Some(identity) => workspace_identity.map(str::trim) == Some(identity),
                    None => row.directory.trim() == workspace_path.trim(),
                };
                if matches {
                    Ok(())
                } else {
                    Err(bridge_error(
                        "mcp_ui_session_forbidden",
                        format!("Session `{session_id}` is bound to a different workspace"),
                    ))
                }
            }
            None => {
                if let Some(workspace_id) = v4_workspace {
                    if workspace_id.trim()
                        == scope_workspace_key(workspace_path, workspace_identity)
                    {
                        return Ok(());
                    }
                    return Err(bridge_error(
                        "mcp_ui_session_forbidden",
                        format!("Session `{session_id}` is bound to a different workspace"),
                    ));
                }
                Err(bridge_error(
                    "mcp_ui_session_not_found",
                    format!("Session `{session_id}` was not found"),
                ))
            }
        }
    }
}

/// 对照 `hub_peer::authorize_plugin_namespace` 的插件目录校验语义：
/// 插件存在、`enabled`、`package_status` 为空，且 `declared_mcp_server_names`
/// 包含 server 的 short name。
fn authorize_plugin_metadata(
    plugins: &[PluginMetadata],
    workspace_path: &str,
    plugin_id: &str,
    server_name: &str,
    short_name: &str,
) -> Result<(), witcode_rpc::Error> {
    let Some(plugin) = plugins.iter().find(|plugin| plugin.id == plugin_id) else {
        return Err(bridge_error(
            "mcp_ui_server_forbidden",
            format!("Plugin `{plugin_id}` is not installed for workspace `{workspace_path}`"),
        ));
    };
    if !plugin.enabled {
        return Err(bridge_error(
            "mcp_ui_server_forbidden",
            format!("Plugin `{plugin_id}` is disabled"),
        ));
    }
    if let Some(status) = &plugin.package_status {
        return Err(bridge_error(
            "mcp_ui_server_forbidden",
            format!("Plugin `{plugin_id}` is not ready (status: {status})"),
        ));
    }
    if !plugin
        .declared_mcp_server_names
        .iter()
        .any(|name| name == short_name)
    {
        return Err(bridge_error(
            "mcp_ui_server_forbidden",
            format!("MCP server `{server_name}` is not declared by plugin `{plugin_id}`"),
        ));
    }
    Ok(())
}

/// `PluginUiBridgeBackend` that reads MCP resources from the workspace runtime.
pub struct HostMcpPluginUiBackend {
    mcp: Arc<HostMcpRuntime>,
    plugin_store: Option<Arc<PluginStore>>,
    session_authority: Option<PluginUiSessionAuthority>,
}

impl HostMcpPluginUiBackend {
    pub fn new(mcp: Arc<HostMcpRuntime>) -> Self {
        Self {
            mcp,
            plugin_store: None,
            session_authority: None,
        }
    }

    /// Injects the shared plugin catalog used for enabled/package/declaration
    /// checks. Without a catalog every plugin-scoped operation fails closed.
    pub fn with_plugin_store(mut self, store: Arc<PluginStore>) -> Self {
        self.plugin_store = Some(store);
        self
    }

    /// Injects the trusted session ownership authority (V4 runtime + persisted
    /// session store). Without it `open_instance` / `validate_instance` fail
    /// closed.
    pub fn with_session_authority(
        mut self,
        v4_runtime: Arc<InMemoryRuntime>,
        paths: WitcodePaths,
    ) -> Self {
        self.session_authority = Some(PluginUiSessionAuthority { paths, v4_runtime });
        self
    }

    async fn workspace(
        &self,
        scope: &PluginUiPluginScope,
    ) -> Result<HostMcpWorkspaceHandle, witcode_rpc::Error> {
        self.mcp
            .ensure_workspace_with_identity(
                Path::new(&scope.workspace_path),
                scope.workspace_identity.as_deref(),
            )
            .await
            .map_err(runtime_unavailable)
    }

    async fn authorize_plugin(
        &self,
        workspace_path: &str,
        plugin_id: &str,
        server_name: &str,
    ) -> Result<(), witcode_rpc::Error> {
        let Some(short_name) = plugin_server_short_name(plugin_id, server_name) else {
            return Err(bridge_error(
                "mcp_ui_server_forbidden",
                format!("MCP server `{server_name}` does not belong to plugin `{plugin_id}`"),
            ));
        };
        let Some(store) = self.plugin_store.clone() else {
            return Err(bridge_error(
                "unavailable",
                "Plugin catalog is unavailable in this runtime",
            ));
        };
        let workspace = workspace_path.to_owned();
        // `list_plugins` performs synchronous catalog/disk IO; keep it off the
        // async runtime worker threads.
        let outcome = tokio::task::spawn_blocking(move || store.list_plugins(&workspace, None))
            .await
            .map_err(|error| {
                bridge_error(
                    "mcp_runtime_unavailable",
                    format!("Plugin catalog task failed: {error}"),
                )
            })?
            .map_err(|error| {
                bridge_error(
                    "mcp_runtime_unavailable",
                    format!("Plugin catalog is unavailable: {error}"),
                )
            })?;
        authorize_plugin_metadata(
            &outcome.plugins,
            workspace_path,
            plugin_id,
            server_name,
            short_name,
        )
    }

    async fn authorize_session(
        &self,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        session_id: &str,
    ) -> Result<(), witcode_rpc::Error> {
        let Some(authority) = &self.session_authority else {
            return Err(bridge_error(
                "unavailable",
                "Plugin UI session validation is unavailable in this runtime",
            ));
        };
        authority
            .authorize(workspace_path, workspace_identity, session_id)
            .await
    }

    /// fail-closed 归属校验：插件命名空间 + 已登记实例 + 插件目录状态 +
    /// runtime 中存在的 server。
    async fn authorize_scope(&self, scope: &PluginUiPluginScope) -> Result<(), witcode_rpc::Error> {
        if !plugin_owns_server(&scope.plugin_id, &scope.server_name) {
            return Err(bridge_error(
                "mcp_ui_server_forbidden",
                format!(
                    "MCP server `{}` does not belong to plugin `{}`",
                    scope.server_name, scope.plugin_id
                ),
            ));
        }
        let Some(record) = self.mcp.plugin_ui_instances.get(&scope.instance) else {
            return Err(bridge_error(
                "mcp_ui_instance_not_registered",
                "MCP App instance is not registered for this workspace",
            ));
        };
        if !record.matches_scope(scope) {
            return Err(bridge_error(
                "mcp_ui_instance_not_registered",
                "MCP App instance does not match the plugin/session/server scope",
            ));
        }
        self.authorize_plugin(&scope.workspace_path, &scope.plugin_id, &scope.server_name)
            .await?;
        Ok(())
    }

    fn authorize_runtime_server(
        &self,
        handle: &HostMcpWorkspaceHandle,
        scope: &PluginUiPluginScope,
    ) -> Result<(), witcode_rpc::Error> {
        if !handle.runtime.has_server(&scope.server_name) {
            return Err(bridge_error(
                "mcp_ui_server_unknown",
                format!("MCP server `{}` is not configured", scope.server_name),
            ));
        }
        Ok(())
    }

    async fn read(
        &self,
        scope: &PluginUiPluginScope,
        uri: &str,
    ) -> Result<RuntimeReadResourceResult, witcode_rpc::Error> {
        self.authorize_scope(scope).await?;
        let handle = self.workspace(scope).await?;
        self.authorize_runtime_server(&handle, scope)?;
        handle
            .runtime
            .read_resource(&scope.server_name, uri)
            .await
            .map_err(mcp_error)
    }

    fn register_instance(&self, params: &PluginUiPrepareSandboxParams) -> McpAppInstance {
        let runtime_id = format!("mcp-ui-{}", uuid::Uuid::new_v4().simple());
        let token = format!("mcp-ui-token-{}", uuid::Uuid::new_v4().simple());
        // appIdentity 是 64 位小写 hex；把实例身份绑定到 workspace/session/plugin/server。
        let app_identity = witcode_mcp::sha256_hex(
            format!(
                "{runtime_id}:{token}:{}:{}:{}",
                params.session_id, params.plugin_id, params.server_name
            )
            .as_bytes(),
        );
        let instance = McpAppInstance {
            runtime_id,
            generation: 1,
            app_identity,
            token,
        };
        self.mcp
            .plugin_ui_instances
            .register(RegisteredPluginUiInstance {
                workspace_path: params.workspace_path.clone(),
                workspace_identity: params.workspace_identity.clone(),
                session_id: params.session_id.clone(),
                plugin_id: params.plugin_id.clone(),
                server_name: params.server_name.clone(),
                instance: instance.clone(),
            });
        instance
    }
}

impl PluginUiBridgeBackend for HostMcpPluginUiBackend {
    fn open_instance(
        &self,
        params: &PluginUiPrepareSandboxParams,
    ) -> PluginUiFuture<'_, McpAppInstance> {
        let params = params.clone();
        Box::pin(async move {
            params.validate()?;
            self.authorize_plugin(
                &params.workspace_path,
                &params.plugin_id,
                &params.server_name,
            )
            .await?;
            self.authorize_session(
                &params.workspace_path,
                params.workspace_identity.as_deref(),
                &params.session_id,
            )
            .await?;
            let handle = self
                .mcp
                .ensure_workspace_with_identity(
                    Path::new(&params.workspace_path),
                    params.workspace_identity.as_deref(),
                )
                .await
                .map_err(runtime_unavailable)?;
            if !handle.runtime.has_server(&params.server_name) {
                return Err(bridge_error(
                    "mcp_ui_server_unknown",
                    format!("MCP server `{}` is not configured", params.server_name),
                ));
            }
            Ok(self.register_instance(&params))
        })
    }

    fn validate_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let params = params.clone();
        Box::pin(async move {
            params.validate()?;
            self.authorize_scope(&params).await?;
            self.authorize_session(
                &params.workspace_path,
                params.workspace_identity.as_deref(),
                &params.session_id,
            )
            .await?;
            let handle = self.workspace(&params).await?;
            self.authorize_runtime_server(&handle, &params)
        })
    }

    fn close_instance(&self, params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let params = params.clone();
        Box::pin(async move {
            params.validate()?;
            if !plugin_owns_server(&params.plugin_id, &params.server_name) {
                return Err(bridge_error(
                    "mcp_ui_server_forbidden",
                    format!(
                        "MCP server `{}` does not belong to plugin `{}`",
                        params.server_name, params.plugin_id
                    ),
                ));
            }
            if !self.mcp.plugin_ui_instances.take(&params) {
                return Err(bridge_error(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance is not registered for this workspace",
                ));
            }
            Ok(())
        })
    }

    fn read_mcp_resource(
        &self,
        params: PluginUiReadMcpResourceParams,
    ) -> PluginUiFuture<'_, McpReadResourceResult> {
        Box::pin(async move {
            let result = self.read(&params.scope, &params.uri).await?;
            Ok(McpReadResourceResult {
                contents: result
                    .contents
                    .into_iter()
                    .map(|content| McpResourceContent {
                        uri: content.uri,
                        mime_type: content.mime_type,
                        text: content.text,
                        blob: content.blob,
                        meta: content.meta,
                    })
                    .collect(),
            })
        })
    }

    fn read_mcp_resource_for_ui(
        &self,
        params: &PluginUiReadResourceParams,
    ) -> PluginUiFuture<'_, PluginUiReadResourceResult> {
        let params = params.clone();
        Box::pin(async move {
            let result = self.read(&params.scope, &params.uri).await?;
            ensure_ui_read_mime(&result)?;
            Ok(PluginUiReadResourceResult {
                contents: result
                    .contents
                    .into_iter()
                    .map(|content| PluginUiResourceContent {
                        uri: content.uri,
                        mime_type: content.mime_type,
                        text: content.text,
                        blob: content.blob,
                    })
                    .collect(),
            })
        })
    }

    fn list_mcp_resources_for_ui(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourcesResult> {
        let params = params.clone();
        Box::pin(async move {
            let scope = params.scope.clone();
            self.authorize_scope(&scope).await?;
            let handle = self.workspace(&scope).await?;
            self.authorize_runtime_server(&handle, &scope)?;
            let page = handle
                .runtime
                .list_resources_page(&scope.server_name, params.cursor.as_deref())
                .await
                .map_err(mcp_error)?;
            Ok(PluginUiListResourcesResult {
                resources: page
                    .resources
                    .into_iter()
                    .map(|resource| PluginUiResourceDescriptor {
                        uri: resource.uri,
                        name: resource.name,
                        title: resource.title,
                        description: resource.description,
                        mime_type: resource.mime_type,
                        meta: resource.meta,
                    })
                    .collect(),
                next_cursor: page.next_cursor,
            })
        })
    }

    fn list_mcp_resource_templates_for_ui(
        &self,
        params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourceTemplatesResult> {
        let params = params.clone();
        Box::pin(async move {
            let scope = params.scope.clone();
            self.authorize_scope(&scope).await?;
            let handle = self.workspace(&scope).await?;
            self.authorize_runtime_server(&handle, &scope)?;
            let page = handle
                .runtime
                .list_resource_templates_page(&scope.server_name, params.cursor.as_deref())
                .await
                .map_err(mcp_error)?;
            Ok(PluginUiListResourceTemplatesResult {
                resource_templates: page
                    .resource_templates
                    .into_iter()
                    .map(|template| PluginUiResourceTemplateDescriptor {
                        uri_template: template.uri_template,
                        name: template.name,
                        title: template.title,
                        description: template.description,
                        mime_type: template.mime_type,
                    })
                    .collect(),
                next_cursor: page.next_cursor,
            })
        })
    }
}

/// UI 发起的 `resources/read` 结果中每一项都必须命中 MIME 白名单（缺失 MIME 也拒绝）。
fn ensure_ui_read_mime(result: &RuntimeReadResourceResult) -> Result<(), witcode_rpc::Error> {
    for content in &result.contents {
        let mime_type = content.mime_type.as_deref().unwrap_or_default();
        if !ui_read_resource_mime_allowed(mime_type) {
            return Err(bridge_error(
                "mcp_ui_resource_mime_forbidden",
                format!("MCP resource MIME type `{mime_type}` is not allowed for plugin UI"),
            ));
        }
    }
    Ok(())
}

fn runtime_unavailable(error: crate::error::HostError) -> witcode_rpc::Error {
    bridge_error(
        "mcp_runtime_unavailable",
        format!("MCP runtime unavailable: {error}"),
    )
}

fn mcp_error(error: McpRuntimeError) -> witcode_rpc::Error {
    bridge_error("mcp_error", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_ownership_requires_exact_namespace_prefix() {
        assert!(plugin_owns_server(
            "mock-plugin@inline",
            "plugin:mock-plugin@inline:mock"
        ));
        assert!(plugin_owns_server("p", "plugin:p:server"));
        // 缺少 server 段、插件不匹配或未命名空间化都拒绝。
        assert!(!plugin_owns_server(
            "mock-plugin@inline",
            "plugin:mock-plugin@inline:"
        ));
        assert!(!plugin_owns_server(
            "mock-plugin@inline",
            "plugin:other:mock"
        ));
        assert!(!plugin_owns_server("mock-plugin@inline", "mock"));
        assert!(!plugin_owns_server(
            "mock-plugin@inline",
            "plugin:mock-plugin@inline"
        ));
        assert!(!plugin_owns_server("", "plugin::mock"));
    }

    #[test]
    fn mime_allowlist_matches_upstream_semantics() {
        assert!(ui_read_resource_mime_allowed("text/plain"));
        assert!(ui_read_resource_mime_allowed("text/html; charset=utf-8"));
        assert!(ui_read_resource_mime_allowed("Application/JSON"));
        assert!(ui_read_resource_mime_allowed("application/octet-stream"));
        assert!(ui_read_resource_mime_allowed("image/svg+xml"));
        // 白名单外与空 MIME 一律拒绝（fail closed）。
        assert!(!ui_read_resource_mime_allowed("application/x-msdownload"));
        assert!(!ui_read_resource_mime_allowed("application/javascript"));
        assert!(!ui_read_resource_mime_allowed(""));
        assert!(!ui_read_resource_mime_allowed("   ; charset=utf-8"));
    }
}
