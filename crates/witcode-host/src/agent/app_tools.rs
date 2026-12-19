//! Model-side App-Provided Tools (G3): dynamic `app__<server>__<tool>` specs
//! and execution through [`PluginUiAppToolsService::invoke_tool_call`].
//!
//! Permission metadata mirrors upstream `createMcpAppProvidedToolEntry`:
//! - `readOnlyHint == true` is auto-allowed (`needs_approval = false`);
//! - every other app tool has `needs_approval = true`, `permission = "mcp"`,
//!   `always_ask = None` (never waived) and `allowAlways = "session"`;
//! - risk: destructive ? high : readOnly ? low : medium;
//! - side effect scope: network; timeout: claim + call + 5 s = 40 s;
//! - `concurrent_safe = readOnly || idempotentHint == true`;
//! - `patternSources = ["toolName", "input"]`;
//! - description = title (when different from the tool name) + description +
//!   "(Tool provided by the <server> app page; available only while the app is open.)";
//! - cancellation: best-effort cleanup, `App tool <modelName> was cancelled`.
//!
//! Result handling mirrors upstream `resultBudget`:
//! - the handler returns the serialized MCP result object (bounded to
//!   `maxInlineBytes = 100_000` bytes inline);
//! - `outputSchema` is always the generic MCP tool-result schema;
//! - `format_model_content` produces the model text through
//!   [`format_app_tool_model_output`], truncating to `maxModelBytes = 50_000`
//!   UTF-8 bytes with the upstream truncation marker.
//!
//! Execution always goes through the normal `ToolExecutor` permission
//! pipeline (the dynamic registry supplies this spec); only the approved
//! handler calls the mailbox state machine.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use tokio::task::JoinHandle;

use witcode_mcp_runtime::{
    format_mcp_output_value, mcp_tool_output_schema, MCP_ERROR_PRESENTATION_MESSAGE_ONLY,
    MCP_ERROR_PRESENTATION_META_KEY,
};
use witcode_plugin_ui::{
    AppToolInvocation, McpAppProvidedToolDefinition, McpAppsAppToolCallResult,
    PluginUiAppToolsService, MCP_APPS_APP_TOOL_CALL_TIMEOUT_MS, MCP_APPS_APP_TOOL_CLAIM_TIMEOUT_MS,
};
use witcode_rpc::CancellationTokenSource;
use witcode_tools::{
    AskAllowAlways, CoreError, CoreErrorType, DenyPriority, RiskLevel, SideEffectScope,
    ToolCancellationPolicy, ToolError, ToolHandler, ToolHandlerFailure, ToolMetadata,
    ToolPermissionAskOptions, ToolPermissionPatternSource, ToolPermissionSpec, ToolSpec,
    ToolTimeoutPolicy,
};

use crate::extensions::backend::HostPluginUiAppToolsBackend;

/// Extra headroom on top of the claim + call timeouts (upstream `app-tools.ts`).
pub const APP_TOOL_EXTRA_TIMEOUT_MS: u64 = 5_000;
/// Upstream `resultBudget.maxInlineBytes`.
pub const APP_TOOL_MAX_INLINE_BYTES: usize = 100_000;
/// Upstream `resultBudget.maxModelBytes`.
pub const APP_TOOL_MAX_MODEL_BYTES: usize = 50_000;
/// Upstream result-budget truncation marker prefix (head truncation).
pub const APP_TOOL_TRUNCATION_MARKER_PREFIX: &str = "\n\n[Tool output truncated by resultBudget: ";

/// Synchronous session liveness registry for `apply_tools` (which is a sync
/// trait method).
///
/// Sessions are **alive by default** so prewarmed/deferred sessions and
/// sessions created through the UI path before any host turn are not falsely
/// rejected. Only explicitly closed/released sessions are marked closed.
#[derive(Debug, Default)]
pub struct SessionLivenessRegistry {
    closed: Mutex<HashSet<String>>,
}

impl SessionLivenessRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_alive(&self, session_id: &str) {
        let mut guard = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(session_id);
    }

    pub fn mark_closed(&self, session_id: &str) {
        let mut guard = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(session_id.to_string());
    }

    pub fn is_alive(&self, session_id: &str) -> bool {
        let guard = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        !guard.contains(session_id)
    }

    pub fn as_checker(self: &Arc<Self>) -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
        let registry = Arc::clone(self);
        Arc::new(move |session_id: &str| registry.is_alive(session_id))
    }
}

/// Runtime handle shared by the dynamic tool specs: the backend holds the
/// per-session definitions while the service owns the mailbox state machine.
pub struct HostAppToolsRuntime {
    backend: Arc<HostPluginUiAppToolsBackend>,
    service: Arc<PluginUiAppToolsService>,
}

impl HostAppToolsRuntime {
    pub fn new(
        backend: Arc<HostPluginUiAppToolsBackend>,
        service: Arc<PluginUiAppToolsService>,
    ) -> Self {
        Self { backend, service }
    }

    pub fn backend(&self) -> &Arc<HostPluginUiAppToolsBackend> {
        &self.backend
    }

    pub fn service(&self) -> &Arc<PluginUiAppToolsService> {
        &self.service
    }
}

impl std::fmt::Debug for HostAppToolsRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostAppToolsRuntime")
            .field("backend", &self.backend)
            .finish()
    }
}

fn app_tool_description(definition: &McpAppProvidedToolDefinition) -> String {
    let source = format!("the {} app page", definition.server_name);
    let mut parts: Vec<&str> = Vec::new();
    if let Some(title) = definition.title.as_deref() {
        if !title.is_empty() && title != definition.tool_name {
            parts.push(title);
        }
    }
    if let Some(description) = definition.description.as_deref() {
        if !description.is_empty() {
            parts.push(description);
        }
    }
    let availability =
        format!("(Tool provided by {source}; available only while the app is open.)");
    parts.push(&availability);
    parts.join("\n\n")
}

fn app_tool_concurrent_safe(definition: &McpAppProvidedToolDefinition) -> bool {
    definition.read_only_hint.unwrap_or(false) || definition.idempotent_hint == Some(true)
}

/// Builds the dynamic [`ToolSpec`] for one exposed App-Provided Tool.
pub fn app_tool_spec(
    definition: &McpAppProvidedToolDefinition,
    runtime: Arc<HostAppToolsRuntime>,
) -> ToolSpec {
    let read_only = definition.read_only_hint.unwrap_or(false);
    let destructive = definition.destructive_hint.unwrap_or(false);
    let concurrent_safe = app_tool_concurrent_safe(definition);
    let risk = if destructive {
        RiskLevel::High
    } else if read_only {
        RiskLevel::Low
    } else {
        RiskLevel::Medium
    };
    let needs_approval = !read_only;
    let timeout_ms = MCP_APPS_APP_TOOL_CLAIM_TIMEOUT_MS
        + MCP_APPS_APP_TOOL_CALL_TIMEOUT_MS
        + APP_TOOL_EXTRA_TIMEOUT_MS;
    let source = format!("the {} app page", definition.server_name);
    let description = app_tool_description(definition);
    let metadata = ToolMetadata::new(
        definition.model_name.clone(),
        read_only,
        destructive,
        concurrent_safe,
        SideEffectScope::Network,
        risk,
        needs_approval,
    )
    .description(description.clone())
    .timeout_ms(timeout_ms)
    .max_output_bytes(APP_TOOL_MAX_MODEL_BYTES);
    let permission = ToolPermissionSpec {
        permission: "mcp".to_string(),
        reason: format!("App tool \"{}\" provided by {source}", definition.tool_name),
        risk_level: risk,
        side_effect_scope: SideEffectScope::Network,
        needs_approval,
        pattern_sources: vec![
            ToolPermissionPatternSource::ToolName,
            ToolPermissionPatternSource::Input,
        ],
        always_allow_pattern_sources: vec![ToolPermissionPatternSource::ToolName],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: needs_approval.then_some(ToolPermissionAskOptions {
            allow_always: AskAllowAlways::Session,
        }),
        confirmation_handled_by_tool: None,
    };
    let handler: Arc<dyn ToolHandler> = Arc::new(AppToolHandler {
        runtime,
        server_name: definition.server_name.clone(),
        scope_id: definition.scope_id.clone(),
        generation: definition.generation,
        tool_name: definition.tool_name.clone(),
    });
    let mut spec = ToolSpec::new(
        metadata,
        format!("App tool {} provided by {source}", definition.tool_name),
        permission,
        handler,
        Value::Object(definition.input_schema.clone()),
    );
    // Upstream always exposes the generic MCP tool-result schema; the plugin's
    // custom `outputSchema` describes its own UI payload, not the serialized
    // MCP result returned by the handler.
    spec.output_schema = Some(mcp_tool_output_schema());
    spec.timeout = ToolTimeoutPolicy::timed(timeout_ms);
    spec.cancellation = ToolCancellationPolicy {
        supported: true,
        cleanup: "bestEffort".to_string(),
        user_visible_message: format!("App tool {} was cancelled", definition.model_name),
    };
    spec.format_model_content = Some(Arc::new(format_app_tool_output_value));
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        if input.is_object() {
            Ok(())
        } else {
            Err(ToolHandlerFailure::new(
                1,
                "App tool arguments must be a JSON object",
            ))
        }
    }));
    spec
}

struct AppToolHandler {
    runtime: Arc<HostAppToolsRuntime>,
    server_name: String,
    scope_id: String,
    generation: i64,
    tool_name: String,
}

#[async_trait]
impl ToolHandler for AppToolHandler {
    async fn handle(
        &self,
        input: Value,
        context: &witcode_tools::ToolContext,
    ) -> Result<Value, ToolError> {
        if context.cancel.is_cancelled() {
            return Err(ToolError::Core(CoreError::new(
                CoreErrorType::TurnCancelled,
                "Turn was cancelled",
            )));
        }
        let Some(arguments) = input.as_object().cloned() else {
            return Err(ToolError::handler_failure(
                1,
                "App tool arguments must be a JSON object",
            ));
        };
        let invocation = AppToolInvocation {
            session_id: context.session_id.clone(),
            server_name: self.server_name.clone(),
            scope_id: self.scope_id.clone(),
            generation: self.generation,
            tool_name: self.tool_name.clone(),
            arguments,
        };
        let source = CancellationTokenSource::new();
        let token = source.token();
        let _bridge = RpcCancelBridge::link(context.cancel.clone(), source);
        let result = self
            .runtime
            .service
            .invoke_tool_call(invocation, token)
            .await
            .map_err(|error| {
                ToolError::Core(CoreError::new(
                    CoreErrorType::ToolExecutionFailed,
                    error.message(),
                ))
            })?;
        // `isError: true` is a normal MCP tool-result payload (formatted with
        // the upstream error prefix), not a transport failure.
        bound_app_tool_result_value(&result)
    }
}

/// Serializes one app tool result into the MCP result object shape, enforcing
/// the upstream `maxInlineBytes` budget on the value stored in events and tool
/// execution metadata. Oversized values are replaced with a synthetic MCP
/// result carrying the already budgeted model text (and preserving the error
/// presentation policy).
pub fn bound_app_tool_result_value(result: &McpAppsAppToolCallResult) -> Result<Value, ToolError> {
    let value = serde_json::to_value(result).map_err(|error| {
        ToolError::handler_failure(1, format!("failed to serialize app tool result: {error}"))
    })?;
    let inline_bytes = serde_json::to_vec(&value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX);
    if inline_bytes <= APP_TOOL_MAX_INLINE_BYTES {
        return Ok(value);
    }
    let bounded_text = format_app_tool_model_output(result);
    let is_error = result.is_error == Some(true);
    let mut object = Map::new();
    object.insert(
        "content".to_string(),
        json!([{ "type": "text", "text": bounded_text }]),
    );
    if let Some(is_error) = result.is_error {
        object.insert("isError".to_string(), Value::Bool(is_error));
    }
    if is_error {
        // The text above already includes the upstream error prefix (when
        // applicable); mark it message-only so formatting the bounded value
        // does not prepend the prefix a second time.
        let mut meta = Map::new();
        meta.insert(
            MCP_ERROR_PRESENTATION_META_KEY.to_string(),
            Value::String(MCP_ERROR_PRESENTATION_MESSAGE_ONLY.to_string()),
        );
        object.insert("_meta".to_string(), Value::Object(meta));
    }
    Ok(Value::Object(object))
}

/// Formats a serialized app-tool result value (as returned by the handler /
/// stored in `ToolExecutionResult.output`) into model text with the upstream
/// result budget.
pub fn format_app_tool_output_value(output: &Value) -> String {
    if let Ok(result) = serde_json::from_value::<McpAppsAppToolCallResult>(output.clone()) {
        return format_app_tool_model_output(&result);
    }
    match output {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Formats an App-Provided Tools result following upstream
/// `formatMcpToolResult` and the app-tool `resultBudget`
/// (`maxModelBytes = min(maxModelBytes, maxInlineBytes) = 50_000`,
/// `strategy = truncate`, head preview).
pub fn format_app_tool_model_output(result: &McpAppsAppToolCallResult) -> String {
    let value = serde_json::to_value(result).unwrap_or(Value::Null);
    let formatted = format_mcp_output_value(&value);
    let original_bytes = formatted.len();
    let max_model_bytes = APP_TOOL_MAX_MODEL_BYTES.min(APP_TOOL_MAX_INLINE_BYTES);
    if original_bytes <= max_model_bytes {
        return formatted;
    }
    let suffix = format!(
        "{APP_TOOL_TRUNCATION_MARKER_PREFIX}originalBytes={original_bytes}, maxModelBytes={max_model_bytes}, strategy=truncate]"
    );
    fit_content_with_suffix(&formatted, max_model_bytes, &suffix)
}

/// Upstream `fitContentWithSuffix` for the `head` preview direction. Both the
/// content and the suffix are fitted on UTF-8 character boundaries so the
/// returned string never exceeds `max_bytes`.
fn fit_content_with_suffix(content: &str, max_bytes: usize, suffix: &str) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let suffix_content = fit_str_to_utf8_bytes(suffix, max_bytes);
    let remaining_bytes = max_bytes.saturating_sub(suffix_content.len());
    if remaining_bytes == 0 {
        return suffix_content.to_string();
    }
    let head = fit_str_to_utf8_bytes(content, remaining_bytes);
    format!("{head}{suffix_content}")
}

fn fit_str_to_utf8_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    if max_bytes == 0 {
        return "";
    }
    let mut end = 0;
    for (index, character) in value.char_indices() {
        let next = index + character.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &value[..end]
}

/// Bridges `witcode_tools::CancelToken` into a `witcode_rpc` cancellation source
/// for one app tool invocation. Dropping aborts the watcher task.
struct RpcCancelBridge {
    handle: Option<JoinHandle<()>>,
}

impl RpcCancelBridge {
    fn link(from: witcode_tools::CancelToken, source: CancellationTokenSource) -> Self {
        if from.is_cancelled() {
            source.cancel();
            return Self { handle: None };
        }
        let handle = tokio::spawn(async move {
            from.cancelled().await;
            source.cancel();
        });
        Self {
            handle: Some(handle),
        }
    }
}

impl Drop for RpcCancelBridge {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Helper used by `tools.rs` to build a single-tool contract without
/// duplicating registry conversion logic.
pub fn app_tool_contract(
    definition: &McpAppProvidedToolDefinition,
    runtime: Arc<HostAppToolsRuntime>,
) -> witcode_tools::ToolRegistryContract {
    let mut registry = witcode_tools::ToolRegistry::new();
    registry.register(Arc::new(app_tool_spec(definition, runtime)));
    registry
        .to_contracts()
        .into_iter()
        .next()
        .unwrap_or_else(|| witcode_tools::ToolRegistryContract {
            name: definition.model_name.clone(),
            description: Some(app_tool_description(definition)),
            capability: Some(format!(
                "App tool {} provided by the {} app page",
                definition.tool_name, definition.server_name
            )),
            input_schema: Value::Object(definition.input_schema.clone()),
            output_schema: Some(mcp_tool_output_schema()),
            read_only: definition.read_only_hint.unwrap_or(false),
            destructive: definition.destructive_hint.unwrap_or(false),
            concurrent_safe: app_tool_concurrent_safe(definition),
            requires_user_interaction: None,
            max_output_bytes: Some(APP_TOOL_MAX_MODEL_BYTES),
            timeout_ms: Some(
                MCP_APPS_APP_TOOL_CLAIM_TIMEOUT_MS
                    + MCP_APPS_APP_TOOL_CALL_TIMEOUT_MS
                    + APP_TOOL_EXTRA_TIMEOUT_MS,
            ),
            needs_approval: !definition.read_only_hint.unwrap_or(false),
            side_effect_scope: SideEffectScope::Network,
            permission: None,
        })
}

/// Expose map type alias for tests/builders.
pub type AppToolArguments = Map<String, Value>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result_with(content: Vec<Value>, structured: Option<Value>) -> McpAppsAppToolCallResult {
        McpAppsAppToolCallResult {
            content: content
                .into_iter()
                .map(|value| value.as_object().unwrap().clone())
                .collect(),
            structured_content: structured,
            is_error: None,
            meta: None,
        }
    }

    fn test_definition() -> McpAppProvidedToolDefinition {
        let mut schema = Map::new();
        schema.insert("type".to_string(), Value::String("object".to_string()));
        McpAppProvidedToolDefinition {
            model_name: "app__srv__read".into(),
            server_name: "srv".into(),
            plugin_id: "p".into(),
            scope_id: "s".into(),
            generation: 1,
            tool_name: "read".into(),
            title: Some("Read".into()),
            description: None,
            input_schema: schema,
            output_schema: Some(
                json!({"type": "object", "properties": {"value": {"type": "string"}}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            read_only_hint: Some(true),
            destructive_hint: None,
            idempotent_hint: None,
        }
    }

    fn test_runtime() -> Arc<HostAppToolsRuntime> {
        let backend = HostPluginUiAppToolsBackend::new(
            Arc::new(|_| true),
            Arc::new(NoopPublisher),
            Arc::new(HashSet::new),
        );
        let service = Arc::new(PluginUiAppToolsService::new());
        Arc::new(HostAppToolsRuntime::new(backend, service))
    }

    #[test]
    fn liveness_registry_defaults_alive_and_tracks_closed() {
        let registry = Arc::new(SessionLivenessRegistry::new());
        let checker = registry.as_checker();
        assert!(checker("s-1"));
        registry.mark_closed("s-1");
        assert!(!checker("s-1"));
        registry.mark_alive("s-1");
        assert!(checker("s-1"));
    }

    #[test]
    fn format_output_prefers_text_then_structured() {
        let text_result = result_with(
            vec![
                json!({"type": "text", "text": "hello"}),
                json!({"type": "text", "text": "world"}),
            ],
            Some(json!({"ignored": true})),
        );
        assert_eq!(format_app_tool_model_output(&text_result), "hello\n\nworld");
        let mut structured_result = result_with(vec![], Some(json!({"ok": true})));
        structured_result.is_error = Some(true);
        let formatted = format_app_tool_model_output(&structured_result);
        assert!(
            formatted.starts_with("MCP tool returned an error:\nStructured content:\n"),
            "{formatted}"
        );
        assert!(formatted.contains("\"ok\": true"), "{formatted}");

        // `_meta` message-only suppresses the error prefix.
        let mut meta = Map::new();
        meta.insert(
            MCP_ERROR_PRESENTATION_META_KEY.to_string(),
            Value::String(MCP_ERROR_PRESENTATION_MESSAGE_ONLY.to_string()),
        );
        structured_result.meta = Some(meta);
        let message_only = format_app_tool_model_output(&structured_result);
        assert!(
            message_only.starts_with("Structured content:\n"),
            "{message_only}"
        );
    }

    #[test]
    fn result_budget_truncates_large_text_and_multiple_blocks() {
        let large = "a".repeat(60_000);
        let result = result_with(vec![json!({"type": "text", "text": large})], None);
        let formatted = format_app_tool_model_output(&result);
        assert!(
            formatted.len() <= APP_TOOL_MAX_MODEL_BYTES,
            "{}",
            formatted.len()
        );
        assert!(formatted.ends_with("strategy=truncate]"));
        assert!(formatted.contains("originalBytes=60000"));
        assert!(formatted.contains("maxModelBytes=50000"));
        assert!(formatted.starts_with("aaaa"));

        // UTF-8 multibyte characters are never split mid-character.
        let multibyte = "中".repeat(30_000);
        let result = result_with(vec![json!({"type": "text", "text": multibyte})], None);
        let formatted = format_app_tool_model_output(&result);
        assert!(formatted.len() <= APP_TOOL_MAX_MODEL_BYTES);
        assert!(std::str::from_utf8(formatted.as_bytes()).is_ok());
        assert!(formatted.ends_with("strategy=truncate]"));

        // Multiple text blocks are joined and then budgeted as one model text.
        let block = "b".repeat(30_000);
        let result = result_with(
            vec![
                json!({"type": "text", "text": block}),
                json!({"type": "text", "text": "b".repeat(30_000)}),
            ],
            None,
        );
        let formatted = format_app_tool_model_output(&result);
        assert!(formatted.len() <= APP_TOOL_MAX_MODEL_BYTES);
        assert!(formatted.contains("originalBytes=60002"));
        assert!(formatted.starts_with("bbbb"));
    }

    #[test]
    fn result_budget_truncates_oversized_structured_content() {
        let result = result_with(vec![], Some(json!({"payload": "x".repeat(200_000)})));
        let formatted = format_app_tool_model_output(&result);
        assert!(formatted.len() <= APP_TOOL_MAX_MODEL_BYTES);
        assert!(formatted.starts_with("Structured content:\n"));
        assert!(formatted.ends_with("strategy=truncate]"));
    }

    #[test]
    fn inline_result_value_is_bounded_and_keeps_model_output() {
        let small = result_with(vec![json!({"type": "text", "text": "ok"})], None);
        let value = bound_app_tool_result_value(&small).unwrap();
        assert!(value.is_object());
        assert_eq!(format_app_tool_output_value(&value), "ok");

        let huge = result_with(
            vec![json!({"type": "text", "text": "y".repeat(200_000)})],
            None,
        );
        let value = bound_app_tool_result_value(&huge).unwrap();
        let inline_len = serde_json::to_vec(&value).unwrap().len();
        assert!(
            inline_len <= APP_TOOL_MAX_INLINE_BYTES,
            "inline result must stay bounded: {inline_len}"
        );
        let model_text = format_app_tool_output_value(&value);
        assert!(model_text.len() <= APP_TOOL_MAX_MODEL_BYTES);
        assert!(model_text.ends_with("strategy=truncate]"));
        assert!(model_text.contains("originalBytes=200000"));

        // Error results preserve the upstream prefix without doubling it.
        let mut huge_error = huge.clone();
        huge_error.is_error = Some(true);
        let value = bound_app_tool_result_value(&huge_error).unwrap();
        let model_text = format_app_tool_output_value(&value);
        assert!(model_text.starts_with("MCP tool returned an error:\n"));
        assert_eq!(model_text.matches("MCP tool returned an error:").count(), 1);
        assert!(model_text.len() <= APP_TOOL_MAX_MODEL_BYTES);
    }

    #[test]
    fn handler_result_shape_validates_against_exposed_output_schema() {
        let schema = mcp_tool_output_schema();
        let cases = [
            result_with(vec![json!({"type": "text", "text": "ok"})], None),
            result_with(
                vec![json!({"type": "text", "text": "z".repeat(150_000)})],
                None,
            ),
            result_with(vec![], Some(json!({"payload": "z".repeat(150_000)}))),
            {
                let mut error = result_with(vec![json!({"type": "text", "text": "bad"})], None);
                error.is_error = Some(true);
                error
            },
            {
                let mut error = result_with(
                    vec![json!({"type": "text", "text": "z".repeat(150_000)})],
                    None,
                );
                error.is_error = Some(true);
                error
            },
        ];
        for result in cases {
            let value = bound_app_tool_result_value(&result).unwrap();
            let validation =
                witcode_tools::tool::schema::validate_json_schema_value(&value, Some(&schema));
            assert!(validation.valid, "errors: {:?}", validation.errors);
            // Re-formatting the bounded value round-trips the same model text.
            let direct = format_app_tool_model_output(&result);
            assert_eq!(format_app_tool_output_value(&value), direct);
        }
    }

    #[test]
    fn spec_permissions_and_metadata_follow_upstream() {
        let runtime = test_runtime();
        let read_only_def = test_definition();
        let spec = app_tool_spec(&read_only_def, Arc::clone(&runtime));
        assert!(!spec.metadata.needs_approval);
        assert!(spec.metadata.read_only);
        assert!(spec.metadata.concurrent_safe);
        assert_eq!(spec.metadata.risk_level, RiskLevel::Low);
        assert_eq!(spec.metadata.timeout_ms, Some(40_000));
        assert_eq!(
            spec.metadata.max_output_bytes,
            Some(APP_TOOL_MAX_MODEL_BYTES)
        );
        assert_eq!(spec.metadata.side_effect_scope, SideEffectScope::Network);
        assert_eq!(
            spec.metadata.description.as_deref(),
            Some("Read\n\n(Tool provided by the srv app page; available only while the app is open.)")
        );
        let permission = spec.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "mcp");
        assert_eq!(
            permission.reason,
            "App tool \"read\" provided by the srv app page"
        );
        assert!(!permission.needs_approval);
        assert!(permission.ask_options.is_none());
        assert!(permission.always_ask.is_none());
        assert_eq!(
            permission.pattern_sources,
            vec![
                ToolPermissionPatternSource::ToolName,
                ToolPermissionPatternSource::Input
            ]
        );
        assert_eq!(spec.cancellation.cleanup, "bestEffort");
        assert_eq!(
            spec.cancellation.user_visible_message,
            "App tool app__srv__read was cancelled"
        );
        assert_eq!(spec.output_schema, Some(mcp_tool_output_schema()));
        assert!(spec.format_model_content.is_some());

        let mut write_def = read_only_def.clone();
        write_def.model_name = "app__srv__write".into();
        write_def.tool_name = "write".into();
        write_def.read_only_hint = None;
        write_def.destructive_hint = Some(true);
        let spec = app_tool_spec(&write_def, Arc::clone(&runtime));
        assert!(spec.metadata.needs_approval);
        assert!(!spec.metadata.concurrent_safe);
        assert_eq!(spec.metadata.risk_level, RiskLevel::High);
        let permission = spec.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "mcp");
        assert!(permission.needs_approval);
        assert!(permission.always_ask.is_none());
        assert_eq!(
            permission.ask_options.as_ref().unwrap().allow_always,
            AskAllowAlways::Session
        );

        // Idempotent non-read-only tools are concurrent-safe.
        let mut idempotent_def = write_def.clone();
        idempotent_def.idempotent_hint = Some(true);
        let spec = app_tool_spec(&idempotent_def, Arc::clone(&runtime));
        assert!(spec.metadata.concurrent_safe);
        // Description keeps description and always appends the trust suffix.
        let mut described = write_def.clone();
        described.title = Some("write".into());
        described.description = Some("Writes a file".into());
        let spec = app_tool_spec(&described, Arc::clone(&runtime));
        assert_eq!(
            spec.metadata.description.as_deref(),
            Some("Writes a file\n\n(Tool provided by the srv app page; available only while the app is open.)")
        );
        // Fallback contract matches the spec metadata.
        let contract = app_tool_contract(&described, runtime);
        assert_eq!(contract.output_schema, Some(mcp_tool_output_schema()));
        assert_eq!(contract.max_output_bytes, Some(APP_TOOL_MAX_MODEL_BYTES));
        assert!(!contract.concurrent_safe);
        assert_eq!(contract.timeout_ms, Some(40_000));
    }

    struct NoopPublisher;
    impl crate::extensions::backend::AppToolCallPublisher for NoopPublisher {
        fn publish(
            &self,
            _session_id: &str,
            _target: &witcode_plugin_ui::PluginUiAppToolCallTarget,
            _call: &witcode_plugin_ui::McpAppsAppToolCallRequest,
        ) {
        }
    }
}
