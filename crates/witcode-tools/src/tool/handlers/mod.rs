//! Built-in tool handlers and their `ToolSpec` definitions.

pub mod agent_bridge;
pub mod apply_patch;
pub mod ask_user;
pub mod automation;
pub mod background;
pub mod bash;
pub mod bash_cmd_readonly;
pub mod bash_git_runtime_safety;
pub mod bash_parser;
pub mod bash_readonly;
pub mod browser;
pub mod edit;
pub mod file_common;
pub mod glob;
pub mod grep;
pub mod plan_mode;
pub mod read;
pub mod saved_workflow;
pub mod session_tools;
pub mod skill;
pub mod support;
pub mod todo;
pub mod web;
pub mod web_search;
pub mod workflow;
pub mod workflow_actor;
pub mod write;

pub use bash::{
    create_bash_tool_spec, format_bash_timeout_duration, parse_bash_input,
    resolve_bash_permission_capability, resolve_bash_permission_rule_policy,
    resolve_bash_timeout_ms, BashHandler, BashInput, BashOutput, DEFAULT_BASH_TIMEOUT_MS,
    MAX_BASH_TIMEOUT_MS,
};
pub use bash_cmd_readonly::{
    is_cmd_executed_shell_selection, is_cmd_shell_read_only_command, may_execute_through_cmd,
    set_cmd_readonly_host_for_test, CmdReadonlyCommandContext, CmdReadonlyHost,
};
pub use bash_parser::{
    analyze_bash_command, is_bash_command_permission_safe, split_top_level_bash_commands,
    BashCommandAnalysis, BashCommandEnvAssignment, BashCommandInvocation, BashCommandOperator,
    BashCommandRedirect, CommandWord,
};
pub use bash_readonly::{
    evaluate_bash_readonly_policy, has_dangerous_git_global_option, has_known_bash_write_option,
    is_bash_read_only_command, is_find_write_option, is_git_read_only_command,
    is_runtime_read_only_bash_command, is_sed_in_place_option, is_simple_read_only_bash_command,
    BashReadonlyRuntimeContext,
};
pub use edit::{create_edit_tool_spec, format_edit_model_content, EditHandler};
pub use glob::{create_glob_tool_spec, format_glob_model_content, GlobHandler};
pub use grep::{create_grep_tool_spec, format_grep_model_content, GrepHandler};
pub use plan_mode::{
    create_enter_plan_mode_tool_spec, create_exit_plan_mode_tool_spec, EnterPlanModeHandler,
    ExitPlanModeHandler,
};
pub use read::{create_read_tool_spec, format_read_model_content, ReadHandler};
pub use todo::{
    create_todo_read_tool_spec, create_todo_write_tool_spec, TodoReadHandler, TodoWriteHandler,
};
pub use write::{create_write_tool_spec, format_write_model_content, WriteHandler};

pub use agent_bridge::{
    create_agent_tool_spec, create_respond_to_coordinator_tool_spec, create_send_message_tool_spec,
    create_task_tool_spec, format_agent_model_content, scan_subagent_report, AgentHandler,
    RespondToCoordinatorHandler, ScannedSubagentReport, SendMessageHandler, TaskHandler,
    AGENT_TOOL_NAME, RESPOND_TO_COORDINATOR_TOOL_NAME, SEND_MESSAGE_TOOL_NAME, TASK_TOOL_NAME,
};
pub use apply_patch::{
    create_apply_patch_tool_spec, format_apply_patch_model_content, ApplyPatchHandler,
};
pub use ask_user::{
    create_ask_user_question_tool_spec, AskUserQuestionHandler, ASK_USER_QUESTION_TOOL_NAME,
};
pub use automation::{
    create_cron_create_tool_spec, create_cron_delete_tool_spec, create_cron_list_tool_spec,
    create_cron_pause_self_tool_spec, create_cron_update_tool_spec,
    create_off_peak_create_tool_spec, create_off_peak_list_tool_spec, CronCreateHandler,
    CronDeleteHandler, CronListHandler, CronPauseSelfHandler, CronUpdateHandler,
    OffPeakCreateHandler, OffPeakListHandler, CRON_CREATE_TOOL_NAME, CRON_DELETE_TOOL_NAME,
    CRON_LIST_TOOL_NAME, CRON_PAUSE_SELF_TOOL_NAME, CRON_UPDATE_TOOL_NAME,
    OFF_PEAK_CREATE_TOOL_NAME, OFF_PEAK_LIST_TOOL_NAME,
};
pub use background::{
    create_task_output_tool_spec, create_task_stop_tool_spec, format_task_output_model_content,
    TaskOutputHandler, TaskStopHandler, TASK_OUTPUT_ALIASES, TASK_OUTPUT_TOOL_NAME,
    TASK_STOP_ALIASES, TASK_STOP_TOOL_NAME,
};
pub use browser::{
    create_browser_back_tool_spec, create_browser_close_tool_spec,
    create_browser_forward_tool_spec, create_browser_navigate_tool_spec,
    create_browser_open_tool_spec, create_browser_reload_tool_spec,
    create_browser_screenshot_tool_spec, create_browser_snapshot_tool_spec,
    create_browser_tabs_tool_spec, format_browser_model_content,
    format_browser_snapshot_model_content, format_browser_tabs_model_content,
    BROWSER_BACK_TOOL_NAME, BROWSER_CLOSE_TOOL_NAME, BROWSER_FORWARD_TOOL_NAME,
    BROWSER_NAVIGATE_TOOL_NAME, BROWSER_OPEN_TOOL_NAME, BROWSER_RELOAD_TOOL_NAME,
    BROWSER_SCREENSHOT_TOOL_NAME, BROWSER_SNAPSHOT_TOOL_NAME, BROWSER_TABS_TOOL_NAME,
};
pub use saved_workflow::{
    create_list_saved_workflows_tool_spec, create_save_workflow_tool_spec,
    format_list_saved_workflows_model_content, format_save_workflow_model_content,
    ListSavedWorkflowsHandler, SaveWorkflowHandler, LIST_SAVED_WORKFLOWS_TOOL_NAME,
    SAVED_WORKFLOW_SENTINEL, SAVE_WORKFLOW_SENTINEL_IN_SCRIPT_ERROR, SAVE_WORKFLOW_SOURCE_ERROR,
    SAVE_WORKFLOW_TOOL_NAME,
};
pub use session_tools::{
    create_goal_read_tool_spec, create_list_models_tool_spec, create_read_topic_resource_tool_spec,
    create_reply_to_channel_tool_spec, create_search_plugins_tool_spec,
    create_suggest_plugin_install_tool_spec, create_tool_search_tool_spec,
    create_wait_for_mcp_servers_tool_spec, format_list_models_model_content,
    format_tool_search_model_content, format_wait_for_mcp_model_content, GoalReadHandler,
    ListModelsHandler, ReadTopicResourceHandler, ReplyToChannelHandler, SearchPluginsHandler,
    SuggestPluginInstallHandler, ToolSearchHandler, WaitForMcpServersHandler, GOAL_READ_TOOL_NAME,
    LIST_MODELS_TOOL_NAME, READ_TOPIC_RESOURCE_TOOL_NAME, REPLY_TO_CHANNEL_TOOL_NAME,
    SEARCH_PLUGINS_TOOL_NAME, SUGGEST_PLUGIN_INSTALL_TOOL_NAME, TOOL_SEARCH_ALIAS,
    TOOL_SEARCH_TOOL_NAME, WAIT_FOR_MCP_SERVERS_TOOL_NAME,
};
pub use skill::{
    create_skill_tool_spec, format_skill_model_content, SkillHandler, MAX_SKILL_BYTES,
    SKILL_TOOL_NAME, WORKFLOW_SKILL_MAX_BYTES,
};
pub use web::{
    create_webfetch_tool_spec, create_websearch_tool_spec, format_webfetch_model_content,
    format_websearch_model_content, HttpWebSearchBackend, WebFetchHandler, WebSearchHandler,
    WEBFETCH_TOOL_NAME, WEBSEARCH_TOOL_NAME,
};
pub use web_search::{
    create_search_engines_tool_spec, create_web_search_aggregate_tool_spec,
    format_search_engines_model_content, format_web_search_aggregate_model_content,
    normalize_result_url, parse_engine_body, AggregateGroup, Engine, ParsedResult,
    SearchEnginesHandler, WebSearchAggregateHandler, SEARCH_ENGINES_ALIAS,
    SEARCH_ENGINES_TOOL_NAME, WEB_SEARCH_AGGREGATE_ALIAS, WEB_SEARCH_AGGREGATE_TOOL_NAME,
};
pub use workflow::{
    create_amend_workflow_tool_spec, create_create_workflow_tool_spec,
    create_eval_workflow_snippet_tool_spec, create_fill_workflow_hole_tool_spec,
    create_get_workflow_run_tool_spec, create_list_workflow_runs_tool_spec,
    create_resolve_workflow_question_tool_spec, create_resume_workflow_run_tool_spec,
    create_workflow_tool_spec, format_eval_workflow_snippet_model_content,
    format_get_workflow_run_model_content, format_list_workflow_runs_model_content,
    format_resolve_workflow_question_model_content, format_resume_workflow_run_model_content,
    format_workflow_launch_model_content, AmendWorkflowHandler, CreateWorkflowHandler,
    EvalWorkflowSnippetHandler, FillWorkflowHoleHandler, GetWorkflowRunHandler,
    ListWorkflowRunsHandler, ResolveWorkflowQuestionHandler, ResumeWorkflowRunHandler,
    WorkflowHandler, AMEND_WORKFLOW_TOOL_NAME, CREATE_WORKFLOW_TOOL_NAME,
    EVAL_WORKFLOW_SNIPPET_TOOL_NAME, FILL_WORKFLOW_HOLE_TOOL_NAME, GET_WORKFLOW_RUN_TOOL_NAME,
    LIST_WORKFLOW_RUNS_TOOL_NAME, RESOLVE_WORKFLOW_QUESTION_TOOL_NAME,
    RESUME_WORKFLOW_RUN_TOOL_NAME, WORKFLOW_TOOL_NAME,
};
pub use workflow_actor::{
    create_deferred_tool_call_tool_spec, create_escalate_tool_spec, create_js_tool_spec,
    create_submit_result_tool_spec, format_escalate_model_content, format_js_model_content,
    format_submit_result_model_content, DeferredToolCallHandler, EscalateHandler, JsHandler,
    SubmitResultHandler, DEFERRED_TOOL_CALL_NAME, ESCALATE_TOOL_NAME, JS_TOOL_NAME,
    SUBMIT_RESULT_TOOL_NAME,
};
