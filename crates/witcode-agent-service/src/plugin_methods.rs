//! Plugin / MCP / plugin-UI / skill catalog methods. Plugin management
//! methods are delegated to `witcode-extensions`' `PluginManagementService`;
//! plugin-UI methods are delegated to `witcode-plugin-ui` services (fail-closed
//! `unavailable` errors when no backend is wired); MCP status / trust and the
//! skill catalog use the native `witcode-mcp` / `witcode-assets` implementations.

use std::sync::Arc;

use serde_json::{json, Map, Value as Json};
use witcode_extensions::extension_host::{validate_mention_items, ExtensionHostError};
use witcode_extensions::MentionToolRequest;
use witcode_host::HostError;
use witcode_rpc::{Error, Value};
use witcode_storage::paths::WitcodePaths;

use crate::service::WitCodeAgentService;
use crate::wire::{
    invalid_params, ok, opt_str, plain, req_non_empty_str, void_result, WorkspaceTarget,
};

const PLUGIN_MANAGEMENT_METHODS: [&str; 18] = [
    "listPlugins",
    "getPluginsOverview",
    "getPluginReferenceCatalog",
    "resolveSuggestedPluginReference",
    "addPluginMarketplace",
    "removePluginMarketplace",
    "updatePluginMarketplace",
    "installPlugin",
    "cancelPluginOperation",
    "uninstallPlugin",
    "updatePlugin",
    "restoreBuiltinPlugin",
    "configurePlugin",
    "resetPluginConfig",
    "validatePlugin",
    "describePlugin",
    "setPluginEnabled",
    "setWorkspacePluginTrust",
];

pub(crate) async fn handle(
    service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    if PLUGIN_MANAGEMENT_METHODS.contains(&method) {
        let arg = Value::from(Json::Array(vec![params]));
        return service.plugin_management.dispatch(method, &arg).await;
    }
    match method {
        "getPluginMentionItems" => get_plugin_mention_items(&service, params).await,
        "listPluginUiSurfaces" => list_plugin_ui_surfaces(&service, &params),
        "validateMcpUiInstance" => validate_mcp_ui_instance(&service, params).await,
        "closeMcpUiInstance" => close_mcp_ui_instance(&service, params).await,
        "recycleMcpUiInstance" => recycle_mcp_ui_instance(&service, params).await,
        "openMcpUiInstance" => open_mcp_ui_instance(&service, params).await,
        "callMcpToolForUi" => call_mcp_tool_for_ui(&service, params).await,
        "cancelMcpToolCallForUi" => cancel_mcp_tool_call_for_ui(&service, params).await,
        "readMcpResourceForUi" => read_mcp_resource_for_ui(&service, params).await,
        "listMcpResourcesForUi" => list_mcp_resources_for_ui(&service, params).await,
        "listMcpResourceTemplatesForUi" => {
            list_mcp_resource_templates_for_ui(&service, params).await
        }
        "subscribeMcpResourceForUi" => subscribe_mcp_resource_for_ui(&service, params).await,
        "unsubscribeMcpResourceForUi" => unsubscribe_mcp_resource_for_ui(&service, params).await,
        "registerAppToolsForUi" => register_app_tools_for_ui(&service, params).await,
        "unregisterAppToolsForUi" => unregister_app_tools_for_ui(&service, params).await,
        "claimAppToolCallForUi" => claim_app_tool_call_for_ui(&service, params).await,
        "resolveAppToolCallForUi" => resolve_app_tool_call_for_ui(&service, params).await,
        "sampleMcpApp" => sample_mcp_app(&service, params).await,
        "cancelMcpAppSampling" => cancel_mcp_app_sampling(&service, params).await,
        "readMcpResource" => read_mcp_resource(&service, params).await,
        "listMcpServerStatuses" => list_mcp_server_statuses(&service, params).await,
        "setWorkspaceMcpTrust" => set_workspace_mcp_trust(&service, params).await,
        "grantWorkspaceHookTrust" => grant_workspace_hook_trust(&service, params).await,
        "getSkillReferenceCatalog" => get_skill_reference_catalog(&service, params).await,
        other => Err(crate::wire::method_not_found(other)),
    }
}

fn to_json_value<T: serde::Serialize>(value: &T) -> Result<Value, Error> {
    serde_json::to_value(value)
        .map(Value::from)
        .map_err(|error| plain(format!("failed to encode result: {error}")))
}

// ── plugin UI surfaces ─────────────────────────────────────────────────────

fn list_plugin_ui_surfaces(service: &WitCodeAgentService, params: &Json) -> Result<Value, Error> {
    let target = WorkspaceTarget::from_params(params)?;
    let store = service.plugin_store();
    let outcome = store
        .list_plugins(&target.workspace_path, None)
        .map_err(|error| plain(format!("listPluginUiSurfaces failed: {error}")))?;
    let mut surfaces = Vec::new();
    for plugin in &outcome.plugins {
        if !plugin.enabled || plugin.package_status.is_some() {
            continue;
        }
        let Some(items) = plugin
            .manifest
            .get("ui")
            .and_then(|ui| ui.get("surfaces"))
            .and_then(Json::as_array)
        else {
            continue;
        };
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(id) = obj
                .get("id")
                .and_then(Json::as_str)
                .filter(|id| !id.is_empty() && id.chars().count() <= 128)
            else {
                continue;
            };
            let Some(short_server) = obj
                .get("server")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|server| !server.is_empty())
            else {
                continue;
            };
            if !plugin
                .declared_mcp_server_names
                .iter()
                .any(|name| name == short_server)
            {
                continue;
            }
            let Some(resource_uri) = obj
                .get("resourceUri")
                .or_else(|| obj.get("resource_uri"))
                .and_then(Json::as_str)
                .filter(|uri| !uri.is_empty() && uri.chars().count() <= 2048)
            else {
                continue;
            };
            let title = obj.get("title").cloned().unwrap_or(Json::Null);
            let title_valid = match &title {
                Json::String(text) => !text.is_empty(),
                Json::Object(map) => {
                    !map.is_empty()
                        && map
                            .values()
                            .all(|value| value.as_str().is_some_and(|text| !text.is_empty()))
                }
                _ => false,
            };
            if !title_valid {
                continue;
            }
            let mut surface = Map::new();
            surface.insert("pluginId".to_string(), Json::String(plugin.id.clone()));
            surface.insert("pluginName".to_string(), Json::String(plugin.name.clone()));
            surface.insert("id".to_string(), Json::String(id.to_string()));
            surface.insert("title".to_string(), title);
            if let Some(icon) = obj.get("icon").and_then(Json::as_str) {
                surface.insert("icon".to_string(), Json::String(icon.to_string()));
            }
            surface.insert(
                "server".to_string(),
                Json::String(format!("plugin:{}:{short_server}", plugin.id)),
            );
            surface.insert(
                "resourceUri".to_string(),
                Json::String(resource_uri.to_string()),
            );
            surface.insert(
                "availability".to_string(),
                Json::String("session".to_string()),
            );
            surfaces.push(Json::Object(surface));
        }
    }
    ok(json!({"surfaces": surfaces}))
}

// ── plugin UI scope helpers ────────────────────────────────────────────────

const SCOPE_KEYS: [&str; 6] = [
    "workspacePath",
    "workspaceIdentity",
    "sessionId",
    "pluginId",
    "serverName",
    "instance",
];

fn copy_scope_fields(params: &Json, target: &mut Map<String, Json>) {
    for key in SCOPE_KEYS {
        if let Some(value) = params.get(key) {
            target.insert(key.to_string(), value.clone());
        }
    }
}

fn copy_optional_keys(params: &Json, target: &mut Map<String, Json>, keys: &[&str]) {
    for key in keys {
        if let Some(value) = params.get(*key) {
            if !value.is_null() {
                target.insert((*key).to_string(), value.clone());
            }
        }
    }
}

fn scope_map_from_params(params: &Json) -> Map<String, Json> {
    let mut map = Map::new();
    if let Ok(target) = WorkspaceTarget::from_params(params) {
        map.insert(
            "workspacePath".to_string(),
            Json::String(target.workspace_path),
        );
        if let Some(identity) = target.workspace_identity {
            map.insert("workspaceIdentity".to_string(), Json::String(identity));
        }
    } else {
        copy_scope_fields(params, &mut map);
    }
    for key in ["sessionId", "pluginId", "serverName", "instance"] {
        if let Some(value) = params.get(key) {
            map.insert(key.to_string(), value.clone());
        }
    }
    map
}

fn scope_from_params(params: &Json) -> Result<witcode_plugin_ui::PluginUiPluginScope, Error> {
    serde_json::from_value::<witcode_plugin_ui::PluginUiPluginScope>(Json::Object(
        scope_map_from_params(params),
    ))
    .map_err(|error| plain(format!("invalid plugin UI scope: {error}")))
}

async fn open_mcp_ui_instance(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let mut map = scope_map_from_params(&params);
    for key in [
        "scopeId",
        "resourceUri",
        "ownerWebContentsId",
        "csp",
        "prefersBorder",
    ] {
        if let Some(value) = params.get(key) {
            if !value.is_null() {
                map.insert(key.to_string(), value.clone());
            }
        }
    }
    let typed: witcode_plugin_ui::PluginUiPrepareSandboxParams =
        serde_json::from_value(Json::Object(map)).map_err(|error| {
            invalid_params(format!("invalid openMcpUiInstance params: {error}"))
        })?;
    typed.validate().map_err(|error| {
        invalid_params(format!(
            "invalid openMcpUiInstance params: {}",
            error.message()
        ))
    })?;
    let handle = service.plugin_ui_bridge.prepare_sandbox(typed).await?;
    to_json_value(&handle.instance)
}

async fn read_mcp_resource(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiReadMcpResourceParams =
        parse_typed(&params, &["uri"], "readMcpResource")?;
    let result = service
        .plugin_ui_bridge
        .read_resource(&witcode_plugin_ui::PluginUiReadResourceParams {
            scope: typed.scope,
            uri: typed.uri,
        })
        .await?;
    to_json_value(&result)
}

async fn validate_mcp_ui_instance(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let scope = scope_from_params(&params)?;
    service.plugin_ui_bridge.validate_instance(&scope).await?;
    void_result()
}

async fn close_mcp_ui_instance(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let scope = scope_from_params(&params)?;
    service.plugin_ui_bridge.close_instance(&scope).await?;
    // A closed instance can no longer host sampling: abort in-flight calls and
    // retire its ledger so capacity is released immediately (mirrors upstream
    // `McpUiSamplingCalls` close abort). Only invalidate after the bridge has
    // actually closed the instance.
    service
        .plugin_ui_sampling
        .invalidate_instance(&scope.instance.token);
    void_result()
}

async fn recycle_mcp_ui_instance(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let scope = scope_from_params(&params)?;
    let closed = service.plugin_ui_bridge.recycle_instance(&scope).await?;
    // `recycle_instance` returns `false` when there was nothing to recycle;
    // keep the sampling ledger intact in that case.
    if closed {
        service
            .plugin_ui_sampling
            .invalidate_instance(&scope.instance.token);
    }
    ok(json!(closed))
}

fn parse_typed<T: serde::de::DeserializeOwned>(
    params: &Json,
    extra_keys: &[&str],
    label: &str,
) -> Result<T, Error> {
    let mut map = scope_map_from_params(params);
    copy_optional_keys(params, &mut map, extra_keys);
    serde_json::from_value::<T>(Json::Object(map))
        .map_err(|error| invalid_params(format!("invalid {label} params: {error}")))
}

async fn call_mcp_tool_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiCallToolParams = parse_typed(
        &params,
        &["toolName", "arguments", "callId"],
        "callMcpToolForUi",
    )?;
    let result = service.plugin_ui_bridge.call_tool(typed).await?;
    to_json_value(&result)
}

async fn cancel_mcp_tool_call_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiCancelToolCallParams =
        parse_typed(&params, &["callId"], "cancelMcpToolCallForUi")?;
    let result = service.plugin_ui_bridge.cancel_tool_call(&typed).await?;
    to_json_value(&result)
}

async fn read_mcp_resource_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiReadMcpResourceParams =
        parse_typed(&params, &["uri"], "readMcpResourceForUi")?;
    let result = service
        .plugin_ui_bridge
        .read_resource(&witcode_plugin_ui::PluginUiReadResourceParams {
            scope: typed.scope,
            uri: typed.uri,
        })
        .await?;
    to_json_value(&result)
}

async fn list_mcp_resources_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiListResourcesParams =
        parse_typed(&params, &["cursor"], "listMcpResourcesForUi")?;
    let result = service.plugin_ui_bridge.list_resources(&typed).await?;
    to_json_value(&result)
}

async fn list_mcp_resource_templates_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiListResourcesParams =
        parse_typed(&params, &["cursor"], "listMcpResourceTemplatesForUi")?;
    let result = service
        .plugin_ui_bridge
        .list_resource_templates(&typed)
        .await?;
    to_json_value(&result)
}

async fn subscribe_mcp_resource_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiResourceSubscriptionParams = parse_typed(
        &params,
        &["scopeId", "generation", "uri"],
        "subscribeMcpResourceForUi",
    )?;
    service.plugin_ui_bridge.subscribe_resource(&typed).await?;
    void_result()
}

async fn unsubscribe_mcp_resource_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiResourceSubscriptionParams = parse_typed(
        &params,
        &["scopeId", "generation", "uri"],
        "unsubscribeMcpResourceForUi",
    )?;
    service
        .plugin_ui_bridge
        .unsubscribe_resource(&typed)
        .await?;
    void_result()
}

async fn register_app_tools_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiRegisterAppToolsParams = parse_typed(
        &params,
        &["scopeId", "generation", "tools"],
        "registerAppToolsForUi",
    )?;
    let result = service.plugin_ui_app_tools.register_app_tools(typed)?;
    to_json_value(&result)
}

async fn unregister_app_tools_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiAppToolInstanceParams = parse_typed(
        &params,
        &["scopeId", "generation"],
        "unregisterAppToolsForUi",
    )?;
    let result = service.plugin_ui_app_tools.unregister_app_tools(typed)?;
    to_json_value(&result)
}

async fn claim_app_tool_call_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiAppToolCallParams = parse_typed(
        &params,
        &["scopeId", "generation", "callId"],
        "claimAppToolCallForUi",
    )?;
    let result = service.plugin_ui_app_tools.claim_app_tool_call(typed)?;
    to_json_value(&result)
}

async fn resolve_app_tool_call_for_ui(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiResolveAppToolCallParams = parse_typed(
        &params,
        &["scopeId", "generation", "callId", "result", "error"],
        "resolveAppToolCallForUi",
    )?;
    let result = service.plugin_ui_app_tools.resolve_app_tool_call(typed)?;
    to_json_value(&result)
}

async fn sample_mcp_app(service: &Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiSamplingParams =
        parse_typed(&params, &["operationId", "request"], "sampleMcpApp")?;
    // Re-validate the caller-supplied scope against the host instance registry
    // (plugin enabled / declared server / registered instance + session scope)
    // before scheduling a sampling call — the RPC layer must not rely on the
    // renderer having done so.
    service
        .plugin_ui_bridge
        .validate_instance(&typed.scope)
        .await?;
    let result = service.plugin_ui_sampling.sample(typed).await?;
    to_json_value(&result)
}

async fn cancel_mcp_app_sampling(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let typed: witcode_plugin_ui::PluginUiCancelSamplingParams =
        parse_typed(&params, &["operationId"], "cancelMcpAppSampling")?;
    service
        .plugin_ui_bridge
        .validate_instance(&typed.scope)
        .await?;
    let result = service.plugin_ui_sampling.cancel_sampling(&typed).await?;
    to_json_value(&result)
}

// ── composer.mention（插件工具候选项）──────────────────────────────────────

/// 插件提及项参数 schema 的字符上限（`plugin-host-queries/contract.ts`）。
const MENTION_QUERY_MAX_CHARS: usize = 1000;
const MENTION_TOOL_MAX_CHARS: usize = 200;

/// 插件 mention 查询的稳定错误码，同时写入 `error.code` 与 `error.data.code`，
/// 与 `witcode_extensions::wire::ext_error` 的形状保持一致（UI 只读 code）。
fn mention_error(code: &str, message: impl Into<String>) -> Error {
    Error::named("ExtensionError", message.into())
        .with_code(code)
        .with_data(json!({ "code": code }))
}

/// 清单里是否存在指向 `tool` 的 `composer.mention` 条目。
///
/// 清单格式：`slots["composer.mention"] = [{ id, target: { tool: "<原始工具名>" } }]`。
fn manifest_declares_mention_tool(manifest: &Json, tool: &str) -> bool {
    manifest
        .get("slots")
        .and_then(|slots| slots.get("composer.mention"))
        .and_then(Json::as_array)
        .map(|items| {
            items.iter().any(|item| {
                item.get("target")
                    .and_then(|target| target.get("tool"))
                    .and_then(Json::as_str)
                    == Some(tool)
            })
        })
        .unwrap_or(false)
}

/// 会话 mention 后端的错误码映射：保留插件 mention 稳定码与会话不可用，
/// 协议错误视为插件返回结果非法，其余执行失败统一为 `plugin_mention_tool_failed`。
fn mention_backend_error(error: &ExtensionHostError) -> Error {
    let code = match error.code.as_deref() {
        Some(
            "session-unavailable" | "runtime-unavailable" | "witcode_agent_runtime_unavailable",
        ) => "session-unavailable",
        Some(code) if code.starts_with("plugin_mention_") => code,
        Some("protocol") => "plugin_mention_result_invalid",
        _ => "plugin_mention_tool_failed",
    };
    mention_error(code, error.message.clone())
}

/// `getPluginMentionItems`：解析 `composer.mention` 的 tool 目标候选项。
///
/// 插件可用性与扩展静态表保持同一视图（user 层、已启用、已安装），
/// 再校验清单声明了该工具，最后把调用转交给 Host 的会话 mention 后端，
/// 由持有会话的 agent 在会话 MCP 授权链上执行。没有会话 peer 时
/// 明确返回 `session-unavailable`，不伪造 `supported: false`。
async fn get_plugin_mention_items(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = WorkspaceTarget::from_params(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?;
    let plugin_id = req_non_empty_str(&params, "pluginId")?;
    let tool = req_non_empty_str(&params, "tool")?;
    if tool.chars().count() > MENTION_TOOL_MAX_CHARS {
        return Err(invalid_params(format!(
            "tool must be at most {MENTION_TOOL_MAX_CHARS} characters"
        )));
    }
    let query = match params.get("query") {
        Some(Json::String(query)) if query.chars().count() <= MENTION_QUERY_MAX_CHARS => {
            query.clone()
        }
        Some(Json::String(_)) => {
            return Err(invalid_params(format!(
                "query must be at most {MENTION_QUERY_MAX_CHARS} characters"
            )))
        }
        Some(_) | None => return Err(invalid_params("query must be a string")),
    };

    // user 视图与扩展静态表一致：只有静态表能展示的插件才允许查询，
    // 避免工作区层启用/未信任的插件绕过 UI 侧的可见性规则。使用宿主共享的
    // PluginManagementService store，与扩展静态表观察同一份插件目录与 revision。
    let store = service.plugin_management.store();
    let outcome = store
        .list_plugins(&target.workspace_path, Some("user"))
        .map_err(|error| plain(format!("getPluginMentionItems failed: {error}")))?;
    let Some(plugin) = outcome.plugins.iter().find(|plugin| plugin.id == plugin_id) else {
        return Err(mention_error(
            "plugin_mention_plugin_unavailable",
            format!("plugin is not available: {plugin_id}"),
        ));
    };
    if !plugin.enabled
        || plugin.enabled_source.as_deref() == Some("workspace")
        || plugin.package_status.is_some()
    {
        return Err(mention_error(
            "plugin_mention_plugin_unavailable",
            format!("plugin is not enabled: {plugin_id}"),
        ));
    }
    if !manifest_declares_mention_tool(&plugin.manifest, tool) {
        return Err(mention_error(
            "plugin_mention_tool_not_found",
            format!("plugin {plugin_id} does not declare composer.mention tool {tool}"),
        ));
    }

    let Some(backend) = service.host.extension_services.runtime.mention_tools() else {
        return Err(mention_error(
            "session-unavailable",
            "session mention backend is not available",
        ));
    };
    let request = MentionToolRequest {
        plugin_id: plugin_id.to_string(),
        tool_id: tool.to_string(),
        query,
        session_id: session_id.to_string(),
        workspace_path: target.workspace_path,
        workspace_identity: target.workspace_identity,
    };
    // 后端同步等待会话 agent 应答（最长 HostChannelHub 超时），放到阻塞线程池，
    // 避免占住 tokio worker。
    let response = tokio::task::spawn_blocking(move || backend.call_mention_tool(&request))
        .await
        .map_err(|error| {
            mention_error(
                "plugin_mention_tool_failed",
                format!("mention backend task failed: {error}"),
            )
        })?
        .map_err(|error| mention_backend_error(&error))?;
    if !response.supported {
        return ok(json!({ "supported": false }));
    }
    let items = validate_mention_items(&response.items).map_err(|error| {
        mention_error(
            "plugin_mention_result_invalid",
            format!("mention items are invalid: {error}"),
        )
    })?;
    ok(json!({ "supported": true, "items": items }))
}

// ── MCP status / trust / hook trust / skill catalog ────────────────────────

/// `mcp/list` 的 mode 语义（上游 MCP list 参数 schema）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpListMode {
    /// 默认：收敛并连接已配置的服务器（会有进程/网络副作用）。
    Connect,
    /// 只读运行态：不创建/启动 runtime，也不触发 `start_all`。
    Status,
}

fn parse_mcp_list_mode(params: &Json) -> Result<McpListMode, Error> {
    match params.get("mode") {
        None | Some(Json::Null) => Ok(McpListMode::Connect),
        Some(Json::String(mode)) if mode == "connect" => Ok(McpListMode::Connect),
        Some(Json::String(mode)) if mode == "status" => Ok(McpListMode::Status),
        Some(_) => Err(invalid_params("mode must be \"connect\" or \"status\"")),
    }
}

async fn list_mcp_server_statuses(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let mode = parse_mcp_list_mode(&params)?;
    if mode == McpListMode::Status {
        // status-only：只读快照。mcpServers 是 UI 的探测子集提示，不能触发
        // runtime 创建或连接；host 仅读取现存 runtime 或已保存配置。
        let statuses = service
            .host
            .mcp
            .statuses_only_json(
                std::path::Path::new(&target.workspace_path),
                target.workspace_identity.as_deref(),
            )
            .map_err(|error| plain(format!("listMcpServerStatuses failed: {error}")))?;
        return ok(statuses);
    }
    if let Some(servers) = params.get("mcpServers").and_then(Json::as_array) {
        if !servers.is_empty() {
            return Err(plain(
                "listMcpServerStatuses is unavailable for custom mcpServers: configure MCP servers in the user or workspace MCP config files",
            ));
        }
    }
    let statuses = service
        .host
        .mcp
        .statuses_json(
            std::path::Path::new(&target.workspace_path),
            target.workspace_identity.as_deref(),
        )
        .await
        .map_err(|error| plain(format!("listMcpServerStatuses failed: {error}")))?;
    ok(statuses)
}

/// `setWorkspaceMcpTrust` 失败原因码：声明摘要变化必须与信任存储不可用区分。
fn workspace_mcp_trust_failure_reason(error: &HostError) -> &'static str {
    match error {
        HostError::McpTrustDeclarationChanged { .. } => "workspace_mcp_declaration_changed",
        _ => "workspace_mcp_trust_unavailable",
    }
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

async fn set_workspace_mcp_trust(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let server_name = req_non_empty_str(&params, "serverName")?.to_string();
    let digest = req_non_empty_str(&params, "declarationDigest")?.to_string();
    if !is_lower_hex_64(&digest) {
        return Err(invalid_params(
            "declarationDigest must be 64 lowercase hex characters",
        ));
    }
    let trusted = params
        .get("trusted")
        .and_then(Json::as_bool)
        .ok_or_else(|| invalid_params("trusted must be a boolean"))?;
    match service
        .host
        .mcp
        .set_workspace_trust(
            std::path::Path::new(&target.workspace_path),
            target.workspace_identity.as_deref(),
            &server_name,
            &digest,
            trusted,
        )
        .await
    {
        Ok(_review) => ok(json!({"accepted": true})),
        Err(error) => {
            let reason_code = workspace_mcp_trust_failure_reason(&error);
            tracing::warn!(
                server = %server_name,
                reason_code,
                %error,
                "setWorkspaceMcpTrust failed to persist decision"
            );
            ok(json!({
                "accepted": false,
                "reasonCode": reason_code,
            }))
        }
    }
}

fn require_digest(params: &Json, key: &str) -> Result<String, Error> {
    let value = params
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or_else(|| {
            invalid_params(format!(
                "{key} must be a 64-character lowercase hexadecimal digest"
            ))
        })?;
    Ok(value.to_string())
}

async fn grant_workspace_hook_trust(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let bundle_digest = require_digest(&params, "bundleDigest")?;
    let hook_declaration_digest = require_digest(&params, "hookDeclarationDigest")?;
    let result = service
        .host
        .hooks_service
        .grant_workspace_hook_trust(witcode_assets::hooks::GrantTrustParams {
            workspace_identity: target.workspace_identity.clone(),
            workspace_path: target.workspace_path.clone(),
            bundle_digest,
            hook_declaration_digest,
        })
        .map_err(|error| plain(format!("grantWorkspaceHookTrust failed: {error}")))?;
    let mut map = Map::new();
    map.insert("accepted".to_string(), Json::Bool(result.accepted));
    if let Some(reason_code) = result.reason_code {
        map.insert("reasonCode".to_string(), Json::String(reason_code));
    }
    ok(Json::Object(map))
}

async fn get_skill_reference_catalog(
    service: &Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = opt_str(&params, "sessionId");
    if let Some(session_id) = &session_id {
        let path = service.paths.session_db_path();
        let exists = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT 1 FROM session WHERE id = ?1 AND time_deleted IS NULL",
                rusqlite::params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .ok()
        })
        .is_some();
        if !exists {
            return Err(plain(format!("Session not found: {session_id}")));
        }
    }
    let result = service
        .host
        .skills_service
        .list(
            target.workspace_path.clone(),
            target.workspace_identity.clone(),
            None,
        )
        .map_err(|error| plain(format!("getSkillReferenceCatalog failed: {error}")))?;
    let mut skills = Vec::with_capacity(result.skills.len());
    for skill in &result.skills {
        let scope = match skill.scope.as_str() {
            "workspace" | "user" | "plugin" => skill.scope.clone(),
            _ => "workspace".to_string(),
        };
        let mut entry = Map::new();
        entry.insert("id".to_string(), Json::String(skill.id.clone()));
        entry.insert("name".to_string(), Json::String(skill.name.clone()));
        entry.insert(
            "description".to_string(),
            Json::String(skill.description.clone()),
        );
        entry.insert("path".to_string(), Json::String(skill.path.clone()));
        entry.insert("scope".to_string(), Json::String(scope));
        entry.insert("enabled".to_string(), Json::Bool(skill.enabled));
        if let Some(plugin_name) = &skill.plugin_name {
            entry.insert("pluginName".to_string(), Json::String(plugin_name.clone()));
        }
        skills.push(Json::Object(entry));
    }
    let authority = if session_id.is_some() {
        "session"
    } else {
        "workspace"
    };
    ok(json!({
        "authority": authority,
        "skills": skills,
    }))
}

#[allow(dead_code)]
pub(crate) fn paths_for(service: &WitCodeAgentService) -> WitcodePaths {
    service.paths.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_failures_map_declaration_changes_to_protocol_reason_code() {
        let changed = HostError::McpTrustDeclarationChanged {
            server: "mock".to_string(),
        };
        assert_eq!(
            workspace_mcp_trust_failure_reason(&changed),
            "workspace_mcp_declaration_changed"
        );
        let unavailable = HostError::Mcp("store unavailable".to_string());
        assert_eq!(
            workspace_mcp_trust_failure_reason(&unavailable),
            "workspace_mcp_trust_unavailable"
        );
    }

    #[test]
    fn mcp_list_mode_defaults_to_connect_and_accepts_status_only() {
        assert_eq!(
            parse_mcp_list_mode(&json!({})).expect("default mode"),
            McpListMode::Connect
        );
        assert_eq!(
            parse_mcp_list_mode(&json!({"mode": "connect"})).expect("connect mode"),
            McpListMode::Connect
        );
        assert_eq!(
            parse_mcp_list_mode(&json!({"mode": "status"})).expect("status mode"),
            McpListMode::Status
        );
        // 未知 mode/类型必须 fail closed，不能静默退回 connect（会产生连接副作用）。
        assert!(parse_mcp_list_mode(&json!({"mode": "replace"})).is_err());
        assert!(parse_mcp_list_mode(&json!({"mode": true})).is_err());
    }
}
