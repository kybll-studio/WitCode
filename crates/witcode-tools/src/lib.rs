//! Native Rust port of the WitCode v4.2.0 permission/approval engine and built-in
//! tool framework (Phase 1 first batch).
//!
//! Security invariants preserved from upstream:
//! - `always_ask` is structural and cannot be waived by rules or PreToolUse hooks;
//! - deny rules and protected paths take precedence over allow paths;
//! - hook decisions can only tighten, never lift `alwaysAsk` or `user-once`;
//! - approvals are bound to canonical `args_hash`; `user-once` responses never
//!   persist project rules or grant session permissions;
//! - `Auto` mode is fail-closed (deny) until implemented;
//! - paths are resolved and containment-checked (symlinks/junctions rejected).

#![allow(clippy::result_large_err)]

pub mod error;
pub mod paths;
pub mod permission;
pub mod tool;
pub mod types;

pub use error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
pub use paths::{
    assert_no_symlink_between, is_link_like, is_protected_write_path,
    normalize_tool_path_for_comparison, resolve_tool_working_directory, resolve_workspace_path,
};
pub use permission::{
    apply_permission_updates, apply_pre_tool_permission_decision, validate_broker_result,
    DenyPermissionBroker, HookPermissionBehavior, HookRunResult, ManualPermissionBroker,
    ManualPermissionBrokerOptions, PermissionBroker, PermissionConfig, PermissionService,
    ToolPermissionRulePolicy,
};
pub use tool::background::{
    BackgroundCommandSpec, BackgroundTaskManager, BackgroundTaskSnapshot, StopTaskError,
};
pub use tool::cancel::{CancelToken, LinkedCancel};
pub use tool::context::{
    validate_topic_input_source, EnterPlanModeTransition, ExitPlanModeTransition,
    InMemorySessionState, RuntimeScope, SessionModePort, SessionStorePort, ShellDialect,
    ShellSelection, TodoItem, TodoPriority, TodoStatus, ToolContext, ToolRuntimeContext,
    ToolValidationContext, TopicContextMessage, TopicInputBotGroupSource, TopicInputIntent,
    TopicResourceMessageCount,
};
pub use tool::executor::{
    build_default_permission_updates, DefaultHookRunner, HookEventName, HookInvocation, HookRunner,
    InMemoryProjectPermissionStore, PermissionApprovalHandoff, ProjectPermissionStore, ToolCall,
    ToolExecutionError, ToolExecutionResult, ToolExecutor, ToolExecutorOptions,
};
pub use tool::handlers::{
    create_bash_tool_spec, create_browser_back_tool_spec, create_browser_close_tool_spec,
    create_browser_forward_tool_spec, create_browser_navigate_tool_spec,
    create_browser_open_tool_spec, create_browser_reload_tool_spec,
    create_browser_screenshot_tool_spec, create_browser_snapshot_tool_spec,
    create_browser_tabs_tool_spec, create_edit_tool_spec, create_enter_plan_mode_tool_spec,
    create_exit_plan_mode_tool_spec, create_glob_tool_spec, create_grep_tool_spec,
    create_read_tool_spec, create_search_engines_tool_spec, create_todo_read_tool_spec,
    create_todo_write_tool_spec, create_web_search_aggregate_tool_spec, create_write_tool_spec,
    format_search_engines_model_content, format_web_search_aggregate_model_content,
    normalize_result_url, parse_engine_body, scan_subagent_report, AggregateGroup, CmdReadonlyHost,
    Engine, ParsedResult, ScannedSubagentReport, SearchEnginesHandler, WebSearchAggregateHandler,
    SEARCH_ENGINES_ALIAS, SEARCH_ENGINES_TOOL_NAME, WEB_SEARCH_AGGREGATE_ALIAS,
    WEB_SEARCH_AGGREGATE_TOOL_NAME,
};
pub use tool::ports::{
    normalize_web_search_proxy_url, AskUserQuestionPort, AutomationPort, BrowserCloseResult,
    BrowserNavigationResult, BrowserNavigationStatus, BrowserPageState, BrowserRect,
    BrowserScreenshotClip, BrowserScreenshotResult, BrowserSnapshotElement, BrowserSnapshotResult,
    BrowserTabSummary, BrowserTabsAction, BrowserTabsResult, BrowserToolAction, BrowserToolError,
    BrowserToolPort, BrowserToolRequest, BrowserToolResponse, BrowserToolRoute, ChannelReplyPort,
    CoordinatorResponse, CoordinatorResponsePort, EscalateOutcome, McpServerWaitPort, ModelCatalog,
    ModelCatalogPort, ModelEntry, NodeReplPort, NodeReplRequest, OffPeakPort, PluginDiscoveryPort,
    ResolveQuestionOutcome, SubagentLaunchRequest, SubagentPort, SubmitOutcome, SubmitViolation,
    ToolPorts, ToolSearchPort, TopicResourceOutput, TopicResourcePort, TopicResourceRequest,
    WebSearchAggregateConfig, WebSearchBackend, WebSearchProxyMode, WebSearchRequest,
    WorkflowEscalatePort, WorkflowRuntimePort, WorkflowSubmitPort, DEFAULT_WEB_SEARCH_ENGINE_IDS,
    WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS, WEB_SEARCH_AGGREGATE_MAX_PROXY_URL_CHARS,
    WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS, WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS,
    WEB_SEARCH_ENGINE_IDS,
};
pub use tool::registry::{ToolRegistry, ToolRegistryContract};
pub use tool::spec::{ToolCancellationPolicy, ToolEntry, ToolHandler, ToolSpec, ToolTimeoutPolicy};
pub use tool::types::{ToolApprovalGate, ToolOutcome};
pub use types::*;

/// WitCode extension tools registered after the WitCode 4.2.0 contract tools
/// (G8 Q5 agent browser tools, sorted alphabetically).
pub const EXTENSION_TOOL_NAMES: [&str; 11] = [
    "browser_back",
    "browser_close",
    "browser_forward",
    "browser_navigate",
    "browser_open",
    "browser_reload",
    "browser_screenshot",
    "browser_snapshot",
    "browser_tabs",
    "SearchEngines",
    "WebSearchAggregate",
];

/// Built-in tools declared by the WitCode 4.2.0 tool contract (in contract order)
/// followed by WitCode extension tools (`EXTENSION_TOOL_NAMES`).
pub const BUILTIN_TOOL_NAMES: [&str; 62] = [
    "Agent",
    "AmendWorkflow",
    "ApplyPatch",
    "AskUserQuestion",
    "Bash",
    "CreateWorkflow",
    "CronCreate",
    "CronDelete",
    "CronList",
    "CronPauseSelf",
    "CronUpdate",
    "DeferredToolCall",
    "Edit",
    "EnterPlanMode",
    "EvalWorkflowSnippet",
    "ExitPlanMode",
    "FillWorkflowHole",
    "GetWorkflowRun",
    "Glob",
    "GoalRead",
    "Grep",
    "ListModels",
    "ListSavedWorkflows",
    "ListWorkflowRuns",
    "OffPeakCreate",
    "OffPeakList",
    "Read",
    "ReadTopicResource",
    "ReplyToChannel",
    "ResolveWorkflowQuestion",
    "RespondToCoordinator",
    "ResumeWorkflowRun",
    "SaveWorkflow",
    "SearchPlugins",
    "SendMessage",
    "Skill",
    "SuggestPluginInstall",
    "Task",
    "TaskOutput",
    "TaskStop",
    "TodoRead",
    "TodoWrite",
    "ToolSearch",
    "WaitForMcpServers",
    "WebFetch",
    "WebSearch",
    "Workflow",
    "Write",
    "escalate",
    "js",
    "submit_result",
    "browser_back",
    "browser_close",
    "browser_forward",
    "browser_navigate",
    "browser_open",
    "browser_reload",
    "browser_screenshot",
    "browser_snapshot",
    "browser_tabs",
    "SearchEngines",
    "WebSearchAggregate",
];

/// Create fresh specs for all built-in tools.
pub fn builtin_tool_specs() -> Vec<ToolSpec> {
    use tool::handlers::*;
    vec![
        create_agent_tool_spec(),
        create_amend_workflow_tool_spec(),
        create_apply_patch_tool_spec(),
        create_ask_user_question_tool_spec(),
        create_bash_tool_spec(),
        create_create_workflow_tool_spec(),
        create_cron_create_tool_spec(),
        create_cron_delete_tool_spec(),
        create_cron_list_tool_spec(),
        create_cron_pause_self_tool_spec(),
        create_cron_update_tool_spec(),
        create_deferred_tool_call_tool_spec(),
        create_edit_tool_spec(),
        create_enter_plan_mode_tool_spec(),
        create_eval_workflow_snippet_tool_spec(),
        create_exit_plan_mode_tool_spec(),
        create_fill_workflow_hole_tool_spec(),
        create_get_workflow_run_tool_spec(),
        create_glob_tool_spec(),
        create_goal_read_tool_spec(),
        create_grep_tool_spec(),
        create_list_models_tool_spec(),
        create_list_saved_workflows_tool_spec(),
        create_list_workflow_runs_tool_spec(),
        create_off_peak_create_tool_spec(),
        create_off_peak_list_tool_spec(),
        create_read_tool_spec(),
        create_read_topic_resource_tool_spec(),
        create_reply_to_channel_tool_spec(),
        create_resolve_workflow_question_tool_spec(),
        create_respond_to_coordinator_tool_spec(),
        create_resume_workflow_run_tool_spec(),
        create_save_workflow_tool_spec(),
        create_search_plugins_tool_spec(),
        create_send_message_tool_spec(),
        create_skill_tool_spec(),
        create_suggest_plugin_install_tool_spec(),
        create_task_tool_spec(),
        create_task_output_tool_spec(),
        create_task_stop_tool_spec(),
        create_todo_read_tool_spec(),
        create_todo_write_tool_spec(),
        create_tool_search_tool_spec(),
        create_wait_for_mcp_servers_tool_spec(),
        create_webfetch_tool_spec(),
        create_websearch_tool_spec(),
        create_workflow_tool_spec(),
        create_write_tool_spec(),
        create_escalate_tool_spec(),
        create_js_tool_spec(),
        create_submit_result_tool_spec(),
        create_browser_back_tool_spec(),
        create_browser_close_tool_spec(),
        create_browser_forward_tool_spec(),
        create_browser_navigate_tool_spec(),
        create_browser_open_tool_spec(),
        create_browser_reload_tool_spec(),
        create_browser_screenshot_tool_spec(),
        create_browser_snapshot_tool_spec(),
        create_browser_tabs_tool_spec(),
        create_search_engines_tool_spec(),
        create_web_search_aggregate_tool_spec(),
    ]
}

/// Optional filter applied while registering built-in tools.
#[derive(Debug, Clone, Default)]
pub struct BuiltinToolRegistrationOptions {
    /// When set, only these canonical tool names are registered.
    pub allowed_tools: Option<Vec<String>>,
    /// Canonical tool names never registered.
    pub disallowed_tools: Vec<String>,
}

/// Register the Phase 1 built-in tools (all of them).
pub fn register_builtin_tools(registry: &mut ToolRegistry) {
    register_builtin_tools_with_options(registry, &BuiltinToolRegistrationOptions::default());
}

/// Register Phase 1 built-in tools subject to an optional allow/deny name filter.
pub fn register_builtin_tools_with_options(
    registry: &mut ToolRegistry,
    options: &BuiltinToolRegistrationOptions,
) {
    for spec in builtin_tool_specs() {
        let name = spec.metadata.name.clone();
        if let Some(allowed) = &options.allowed_tools {
            if !allowed.iter().any(|candidate| candidate == &name) {
                continue;
            }
        }
        if options
            .disallowed_tools
            .iter()
            .any(|candidate| candidate == &name)
        {
            continue;
        }
        registry.register(std::sync::Arc::new(spec));
    }
}

/// Convenience constructor: build a registry with all built-in tools and an executor
/// using the given options.
pub fn create_builtin_executor(options: ToolExecutorOptions) -> ToolExecutor {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    ToolExecutor::new(registry, options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::context::ToolContext;
    use serde_json::json;

    fn temp_context() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_path_buf();
        let context = ToolContext::new(path.clone(), path, "session-test");
        (dir, context)
    }

    #[test]
    fn builtin_registry_contains_first_batch() {
        let mut registry = ToolRegistry::new();
        register_builtin_tools(&mut registry);
        let mut names = registry.list();
        names.sort();
        let mut expected: Vec<String> = BUILTIN_TOOL_NAMES
            .iter()
            .map(|name| name.to_string())
            .collect();
        expected.sort();
        assert_eq!(names, expected);
        // Names are unique (the sorted list has no duplicates).
        let unique: std::collections::BTreeSet<&str> = BUILTIN_TOOL_NAMES.iter().copied().collect();
        assert_eq!(unique.len(), BUILTIN_TOOL_NAMES.len());
        for contract in registry.to_contracts() {
            assert!(!contract.name.is_empty());
            assert!(
                contract.input_schema.get("anyOf").is_some()
                    || contract.input_schema.get("type").is_some()
            );
        }
    }

    #[test]
    fn builtin_registration_respects_filters() {
        let mut registry = ToolRegistry::new();
        register_builtin_tools_with_options(
            &mut registry,
            &BuiltinToolRegistrationOptions {
                allowed_tools: Some(vec!["Read".into(), "Bash".into()]),
                disallowed_tools: vec!["Bash".into()],
            },
        );
        assert!(registry.has("Read"));
        assert!(!registry.has("Bash"));
        assert!(!registry.has("Write"));
    }

    #[test]
    fn permission_surface_is_reexported() {
        let service = PermissionService::with_default_config();
        assert!(!service.config().auto_approve_high_risk);
        let _ = PermissionConfig::default();
        let _ = canonicalize_approval_args(&json!({"b": 1, "a": 2}));
    }

    #[tokio::test]
    async fn executor_runs_builtin_read_real_file() {
        let (dir, context) = temp_context();
        let file = dir.path().join("hello.txt");
        std::fs::write(&file, "alpha\nbeta\n").unwrap();
        let mut options = ToolExecutorOptions::new(context);
        options.permission_service = Some(std::sync::Arc::new(std::sync::Mutex::new(
            PermissionService::with_default_config(),
        )));
        let executor = create_builtin_executor(options);
        let result = executor
            .execute(ToolCall::new(
                "call-1",
                "Read",
                json!({"file_path": file.to_string_lossy()}),
            ))
            .await;
        assert!(result.success, "unexpected result: {result:?}");
        let output = result.output.unwrap();
        assert_eq!(output["type"], "text");
        assert!(output["content"].as_str().unwrap().contains("alpha"));
    }
}
