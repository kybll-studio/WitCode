#![allow(clippy::result_large_err)]

use serde_json::json;

use witcode_agent::compact::{
    build_compact_prompt, build_compact_summary_message, build_default_microcompact_threshold,
    build_manual_compact_boundary, create_compact_boundary_id, estimate_message_tokens,
    format_compact_summary, get_auto_compact_output_reserve_tokens, get_auto_compact_threshold,
    get_effective_context_window_size, get_messages_to_summarize, get_usage_total_tokens,
    group_by_assistant_started_rounds, has_compact_summary_block, has_enough_messages_to_compact,
    is_context_prefix_message, maybe_local_microcompact_messages, select_compact_summary_text,
    should_auto_compact, AutoCompactInput, AutoCompactPolicyConfig, AutoCompactReason,
    AutoCompactTokenOverride, AutoCompactTokenSource, BuildCompactSummaryMessageOptions,
    BuildManualCompactBoundaryInput, CompactPhase, CompactReason, CompactSummarySource,
    CompactTrigger, LocalMicrocompactDecisionReason, LocalMicrocompactInput,
    LocalMicrocompactPolicyConfig, MicrocompactStrategy, MicrocompactTrigger,
    DEFAULT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS, DEFAULT_MICROCOMPACT_COMPACTABLE_TOOLS,
    MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES, MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE,
    MICROCOMPACT_CLEARED_TOOL_RESULT_PREFIX,
};
use witcode_agent::error::{CoreError, CoreErrorType};
use witcode_agent::permission::{
    permission_capability_from_tool, permission_denied_payload, wildcard_matches, ApprovalGate,
    DenyPermissionBroker, PermissionBehavior, PermissionBroker, PermissionBrokerRequest,
    PermissionBrokerResult, PermissionCapability, PermissionConfig, PermissionDecision,
    PermissionEngine, PermissionRequest, PermissionRuleBehavior, PermissionRuleValue,
    PermissionRuleset, PermissionService, PermissionUpdate,
};
use witcode_agent::types::{
    CollaborationMode, ContentBlock, MessageContent, ModelInputMessage, ModelToolCall,
    ModelToolContract, ModelUsage, RiskLevel, TextContentBlock, ToolPermissionSpec,
    ToolSideEffectScope,
};
use witcode_agent::BoxFuture;

// -----------------------------------------------
// Auto-compact policy
// -----------------------------------------------

#[test]
fn auto_compact_threshold_math_matches_upstream_constants() {
    assert_eq!(DEFAULT_AUTOCOMPACT_OUTPUT_RESERVE_TOKENS, 32_000);
    assert_eq!(MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES, 3);

    let default_config = AutoCompactPolicyConfig::default();
    assert_eq!(
        get_auto_compact_output_reserve_tokens(&default_config),
        21_000
    );
    assert_eq!(get_effective_context_window_size(&default_config), 179_000);
    assert_eq!(get_auto_compact_threshold(&default_config), 166_000);

    // 1M window: 8% ratio raises the reserve to the 32K cap.
    let million = AutoCompactPolicyConfig {
        context_window: Some(1_000_000),
        ..Default::default()
    };
    assert_eq!(get_auto_compact_output_reserve_tokens(&million), 32_000);
    assert_eq!(get_effective_context_window_size(&million), 968_000);
    assert_eq!(get_auto_compact_threshold(&million), 955_000);

    // <= 262.5K windows keep the 21K preflight reserve.
    let mid = AutoCompactPolicyConfig {
        context_window: Some(262_500),
        ..Default::default()
    };
    assert_eq!(get_auto_compact_output_reserve_tokens(&mid), 21_000);
    assert_eq!(get_effective_context_window_size(&mid), 241_500);
    assert_eq!(get_auto_compact_threshold(&mid), 228_500);

    // maxOutputTokens below the window reserve caps the reserve further.
    let small_output = AutoCompactPolicyConfig {
        context_window: Some(200_000),
        max_output_tokens: Some(8_000),
        ..Default::default()
    };
    assert_eq!(get_auto_compact_output_reserve_tokens(&small_output), 8_000);
    assert_eq!(get_effective_context_window_size(&small_output), 192_000);
    assert_eq!(get_auto_compact_threshold(&small_output), 179_000);

    // Very large output reserve is clamped by both window reserve and context window.
    let huge_output = AutoCompactPolicyConfig {
        context_window: Some(10_000),
        max_output_tokens: Some(100_000),
        ..Default::default()
    };
    assert_eq!(get_auto_compact_output_reserve_tokens(&huge_output), 21_000);
    assert_eq!(get_effective_context_window_size(&huge_output), 0);
    assert_eq!(get_auto_compact_threshold(&huge_output), 0);

    // Custom buffer.
    let custom_buffer = AutoCompactPolicyConfig {
        context_window: Some(200_000),
        buffer_tokens: Some(0),
        ..Default::default()
    };
    assert_eq!(get_auto_compact_threshold(&custom_buffer), 179_000);
    // Buffer larger than effective window clamps to 0.
    let huge_buffer = AutoCompactPolicyConfig {
        context_window: Some(200_000),
        buffer_tokens: Some(10_000_000),
        ..Default::default()
    };
    assert_eq!(get_auto_compact_threshold(&huge_buffer), 0);
}

#[test]
fn should_auto_compact_reason_precedence_and_token_overrides() {
    let enough = vec![
        ModelInputMessage::user("hello"),
        ModelInputMessage::assistant("hi"),
    ];
    let tiny = vec![ModelInputMessage::user("hello")];

    // disabled wins over everything
    let disabled = AutoCompactPolicyConfig {
        enabled: Some(false),
        ..Default::default()
    };
    let decision = should_auto_compact(AutoCompactInput::new(&enough, &disabled));
    assert!(!decision.should_compact);
    assert_eq!(decision.reason, AutoCompactReason::Disabled);

    // not enough messages before circuit breaker/threshold
    let decision = should_auto_compact(AutoCompactInput {
        messages: &tiny,
        config: &AutoCompactPolicyConfig::default(),
        consecutive_failures: 5,
        token_override: None,
        has_enough_history: None,
    });
    assert!(!decision.should_compact);
    assert_eq!(decision.reason, AutoCompactReason::NotEnoughMessages);

    // circuit breaker default 3
    let decision = should_auto_compact(AutoCompactInput {
        messages: &enough,
        config: &AutoCompactPolicyConfig::default(),
        consecutive_failures: 3,
        token_override: None,
        has_enough_history: None,
    });
    assert!(!decision.should_compact);
    assert_eq!(decision.reason, AutoCompactReason::CircuitBreaker);
    let decision = should_auto_compact(AutoCompactInput {
        messages: &enough,
        config: &AutoCompactPolicyConfig::default(),
        consecutive_failures: 2,
        token_override: None,
        has_enough_history: None,
    });
    assert_eq!(decision.reason, AutoCompactReason::BelowThreshold);

    // Custom max failures
    let config = AutoCompactPolicyConfig {
        max_consecutive_failures: Some(2),
        ..Default::default()
    };
    let decision = should_auto_compact(AutoCompactInput {
        messages: &enough,
        config: &config,
        consecutive_failures: 2,
        token_override: None,
        has_enough_history: None,
    });
    assert_eq!(decision.reason, AutoCompactReason::CircuitBreaker);

    let threshold = get_auto_compact_threshold(&config);

    // Below threshold: estimate fallback fields.
    let below = AutoCompactTokenOverride {
        base_token_count: Some(11),
        cache_read_tokens: Some(12),
        cache_write_tokens: Some(13),
        context_usage_token_count: Some(14),
        incremental_token_count: Some(15),
        output_tokens: Some(16),
        source: AutoCompactTokenSource::ProviderUsage,
        token_count: threshold - 1,
    };
    let decision = should_auto_compact(AutoCompactInput {
        messages: &enough,
        config: &config,
        consecutive_failures: 0,
        token_override: Some(&below),
        has_enough_history: None,
    });
    assert!(!decision.should_compact);
    assert_eq!(decision.reason, AutoCompactReason::BelowThreshold);
    assert_eq!(decision.token_source, AutoCompactTokenSource::ProviderUsage);
    assert_eq!(decision.token_count, threshold - 1);
    assert_eq!(
        decision.estimated_token_count,
        estimate_message_tokens(&enough)
    );
    assert_eq!(decision.provider_base_token_count, Some(11));
    assert_eq!(decision.provider_cache_read_tokens, Some(12));
    assert_eq!(decision.provider_cache_write_tokens, Some(13));
    assert_eq!(decision.provider_context_usage_token_count, Some(14));
    assert_eq!(decision.provider_incremental_token_count, Some(15));
    assert_eq!(decision.provider_output_tokens, Some(16));
    assert_eq!(decision.threshold, threshold);
    assert_eq!(decision.context_window, 200_000);
    assert_eq!(decision.effective_context_window, 179_000);
    assert_eq!(decision.output_reserve_tokens, 21_000);
    assert_eq!(decision.threshold_percent, 100);
    assert_eq!(
        decision.model_context_budget_strategy,
        witcode_agent::compact::ModelContextBudgetStrategy::PreflightV1
    );

    // Equal to threshold triggers compaction.
    let at_threshold = AutoCompactTokenOverride {
        token_count: threshold,
        source: AutoCompactTokenSource::ProviderUsage,
        ..below.clone()
    };
    let decision = should_auto_compact(AutoCompactInput {
        messages: &enough,
        config: &config,
        consecutive_failures: 0,
        token_override: Some(&at_threshold),
        has_enough_history: None,
    });
    assert!(decision.should_compact);
    assert_eq!(decision.reason, AutoCompactReason::AboveThreshold);

    // Estimate-based trigger when threshold is 0.
    let zero_threshold = AutoCompactPolicyConfig {
        context_window: Some(1_000),
        max_output_tokens: Some(200),
        ..Default::default()
    };
    assert_eq!(get_auto_compact_threshold(&zero_threshold), 0);
    let decision = should_auto_compact(AutoCompactInput {
        messages: &enough,
        config: &zero_threshold,
        consecutive_failures: 0,
        token_override: None,
        has_enough_history: None,
    });
    assert!(decision.should_compact);
    assert_eq!(decision.reason, AutoCompactReason::AboveThreshold);
    assert_eq!(decision.token_source, AutoCompactTokenSource::Estimate);
    assert_eq!(decision.token_count, estimate_message_tokens(&enough));

    // has_enough_history overrides message inspection.
    let decision = should_auto_compact(AutoCompactInput {
        messages: &tiny,
        config: &zero_threshold,
        consecutive_failures: 0,
        token_override: None,
        has_enough_history: Some(true),
    });
    assert!(decision.should_compact);
    let decision = should_auto_compact(AutoCompactInput {
        messages: &enough,
        config: &zero_threshold,
        consecutive_failures: 0,
        token_override: None,
        has_enough_history: Some(false),
    });
    assert!(!decision.should_compact);
    assert_eq!(decision.reason, AutoCompactReason::NotEnoughMessages);
}

// -----------------------------------------------
// Manual compaction helpers
// -----------------------------------------------

#[test]
fn message_selection_and_token_estimation() {
    let system = ModelInputMessage::system("system");
    let reminder = ModelInputMessage::user("  <system-reminder>\nmeta\n</system-reminder>");
    let user = ModelInputMessage::user("hello");
    let assistant = ModelInputMessage::assistant("hi");
    let tool = ModelInputMessage::tool("result", "call-1", "Read");
    let messages = vec![
        system.clone(),
        reminder.clone(),
        user.clone(),
        assistant.clone(),
        tool.clone(),
    ];
    assert!(is_context_prefix_message(&system));
    assert!(is_context_prefix_message(&reminder));
    assert!(!is_context_prefix_message(&user));
    assert!(!is_context_prefix_message(&assistant));
    assert!(!is_context_prefix_message(&tool));
    let summarized = get_messages_to_summarize(&messages);
    assert_eq!(summarized.len(), 3);
    assert_eq!(summarized[0].text(), "hello");

    assert!(!has_enough_messages_to_compact(&[]));
    assert!(!has_enough_messages_to_compact(&[ModelInputMessage::user(
        "hi"
    )]));
    assert!(!has_enough_messages_to_compact(&[
        ModelInputMessage::assistant("hi")
    ]));
    assert!(!has_enough_messages_to_compact(&[
        ModelInputMessage::user("a"),
        ModelInputMessage::user("b"),
    ]));
    assert!(has_enough_messages_to_compact(&[
        ModelInputMessage::user("a"),
        ModelInputMessage::assistant("b"),
    ]));
    assert!(has_enough_messages_to_compact(&[
        ModelInputMessage::user("a"),
        ModelInputMessage::system("ignored"),
        reminder.clone(),
        ModelInputMessage::assistant("b"),
    ]));

    assert_eq!(estimate_message_tokens(&[]), 0);
    assert_eq!(estimate_message_tokens(&[ModelInputMessage::user("")]), 0);
    assert_eq!(
        estimate_message_tokens(&[ModelInputMessage::user("abcd")]),
        2
    );
    assert_eq!(
        estimate_message_tokens(&[ModelInputMessage::user("你好")]),
        1
    );
    let input = json!({"file_path": "x"});
    let input_len = serde_json::to_string(&input).unwrap().chars().count();
    let with_call = vec![ModelInputMessage::assistant_with_tool_calls(
        "",
        vec![ModelToolCall::new("id", "Read", input)],
    )];
    assert_eq!(
        estimate_message_tokens(&with_call),
        ((4 + input_len) as u64).div_ceil(3)
    );
    // Null tool input stringifies as "{}".
    let null_call = vec![ModelInputMessage::assistant_with_tool_calls(
        "",
        vec![ModelToolCall::new("id", "Read", serde_json::Value::Null)],
    )];
    assert_eq!(
        estimate_message_tokens(&null_call),
        ((4 + 2) as u64).div_ceil(3)
    );

    let usage = ModelUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        total_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        server_tool_use: None,
    };
    assert_eq!(get_usage_total_tokens(Some(&usage)), 15);
    assert_eq!(get_usage_total_tokens(None), 0);
    let with_total = ModelUsage {
        total_tokens: Some(99),
        ..usage.clone()
    };
    assert_eq!(get_usage_total_tokens(Some(&with_total)), 99);
    let cache_only = ModelUsage {
        input_tokens: None,
        output_tokens: Some(2),
        total_tokens: None,
        cache_read_tokens: Some(7),
        cache_write_tokens: Some(3),
        reasoning_tokens: None,
        server_tool_use: None,
    };
    assert_eq!(get_usage_total_tokens(Some(&cache_only)), 12);
}

#[test]
fn manual_compact_boundary_and_ids() {
    let id1 = create_compact_boundary_id();
    let id2 = create_compact_boundary_id();
    assert!(id1.starts_with("compact_"));
    assert_eq!(id1.len(), "compact_".len() + 36);
    assert_ne!(id1, id2);

    let boundary = build_manual_compact_boundary(BuildManualCompactBoundaryInput {
        pre_compact_discovered_tools: Some(vec!["Read".to_string()]),
        auto_compact_threshold: Some(166_000),
        boundary_id: "compact_test".to_string(),
        compact_reason: Some(CompactReason::UserRequested),
        custom_instructions: Some("focus on tests".to_string()),
        kept_message_count: Some(2),
        last_summarized_message_id: Some("last-msg".to_string()),
        phase: Some(CompactPhase::StandaloneTurn),
        post_compact_token_count: Some(50),
        preserved_segment: None,
        pre_compact_token_count: 500,
        summarized_message_count: 9,
        summary_message_id: "summary-msg".to_string(),
        trace_id: "trace-1".to_string(),
        turn_id: Some("turn-1".to_string()),
        trigger: None,
        true_post_compact_token_count: Some(60),
        will_retrigger_next_turn: Some(false),
    });
    assert_eq!(boundary.boundary_id, "compact_test");
    assert_eq!(boundary.trigger, CompactTrigger::Manual);
    assert_eq!(boundary.phase, Some(CompactPhase::StandaloneTurn));
    assert_eq!(boundary.compact_reason, Some(CompactReason::UserRequested));
    assert_eq!(boundary.summary_source, Some(CompactSummarySource::Model));
    assert_eq!(boundary.pre_compact_token_count, 500);
    assert_eq!(boundary.post_compact_token_count, Some(50));
    assert_eq!(boundary.true_post_compact_token_count, Some(60));
    assert_eq!(boundary.auto_compact_threshold, Some(166_000));
    assert_eq!(boundary.will_retrigger_next_turn, Some(false));
    assert_eq!(boundary.summarized_message_count, 9);
    assert_eq!(boundary.kept_message_count, Some(2));
    assert_eq!(
        boundary.last_summarized_message_id.as_deref(),
        Some("last-msg")
    );
    assert_eq!(
        boundary.summary_message_ids,
        vec!["summary-msg".to_string()]
    );
    assert_eq!(boundary.custom_instructions, Some(true));
    assert_eq!(
        boundary.pre_compact_discovered_tools,
        Some(vec!["Read".to_string()])
    );
    assert_eq!(boundary.trace_id, "trace-1");
    assert_eq!(boundary.turn_id.as_deref(), Some("turn-1"));

    // No custom instructions and no trigger override.
    let plain = build_manual_compact_boundary(BuildManualCompactBoundaryInput {
        pre_compact_discovered_tools: None,
        auto_compact_threshold: None,
        boundary_id: "b2".to_string(),
        compact_reason: None,
        custom_instructions: Some("   ".to_string()),
        kept_message_count: None,
        last_summarized_message_id: None,
        phase: None,
        post_compact_token_count: None,
        preserved_segment: None,
        pre_compact_token_count: 0,
        summarized_message_count: 0,
        summary_message_id: "s".to_string(),
        trace_id: "t".to_string(),
        turn_id: None,
        trigger: Some(CompactTrigger::Auto),
        true_post_compact_token_count: None,
        will_retrigger_next_turn: None,
    });
    assert_eq!(plain.trigger, CompactTrigger::Auto);
    assert_eq!(plain.kept_message_count, Some(0));
    // `custom_instructions` is Some(_) for any provided value upstream.
    assert_eq!(plain.custom_instructions, Some(true));
}

#[test]
fn assistant_started_round_grouping() {
    #[derive(Clone, Debug, PartialEq)]
    struct Item {
        role: &'static str,
        assistant_id: Option<&'static str>,
    }
    let item = |role, assistant_id| Item { role, assistant_id };
    let items = vec![
        item("user", None),
        item("assistant", Some("a1")),
        item("tool", None),
        item("assistant", Some("a1")),
        item("assistant", Some("a2")),
        item("tool", None),
        item("user", None),
    ];
    let groups = group_by_assistant_started_rounds(
        &items,
        |item| Some(item.role),
        Some(|item: &Item| item.assistant_id.map(str::to_string)),
    );
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].len(), 1);
    assert_eq!(groups[1].len(), 3);
    assert_eq!(groups[2].len(), 3);
    assert_eq!(groups[1][1].role, "tool");
    assert_eq!(groups[2][0].assistant_id, Some("a2"));

    // Without assistant ids, every assistant following content starts a round.
    let simple = vec![
        ModelInputMessage::user("u1"),
        ModelInputMessage::assistant("a1"),
        ModelInputMessage::tool("t", "call", "Read"),
        ModelInputMessage::assistant("a2"),
        ModelInputMessage::user("u2"),
    ];
    let groups = group_by_assistant_started_rounds(
        &simple,
        |message| Some(message.role.as_str()),
        None::<fn(&ModelInputMessage) -> Option<String>>,
    );
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].len(), 1);
    assert_eq!(groups[1].len(), 2);
    assert_eq!(groups[2].len(), 2);
}

// -----------------------------------------------
// Compact prompt and summary formatting
// -----------------------------------------------

#[test]
fn compact_prompt_contains_preamble_body_and_custom_instructions() {
    let prompt = build_compact_prompt(None);
    assert!(prompt.starts_with("CRITICAL: Respond with TEXT ONLY. Do NOT call any tools."));
    assert!(prompt.contains("Your task is to create a detailed summary of the conversation so far"));
    assert!(prompt.contains("<analysis>"));
    assert!(prompt.contains("<summary>"));
    assert!(prompt.ends_with("REMINDER: Do NOT call any tools. Respond with plain text only — an <analysis> block followed by a <summary> block. Tool calls will be rejected and you will fail the task."));
    assert!(!prompt.contains("Additional Instructions:"));

    let with_custom = build_compact_prompt(Some("  Focus on test results.  "));
    assert!(with_custom.contains(
        "\n\nAdditional Instructions:\nFocus on test results.\n\nREMINDER: Do NOT call any tools."
    ));
    assert_eq!(build_compact_prompt(Some("   ")), prompt);
}

#[test]
fn summary_selection_formatting_and_message_building() {
    let block = |text: &str| TextContentBlock {
        text: text.to_string(),
        block_index: None,
        provider_replay: None,
    };
    assert_eq!(
        select_compact_summary_text("whole text", None),
        "whole text"
    );
    assert_eq!(
        select_compact_summary_text("whole text", Some(&[])),
        "whole text"
    );
    let blocks = vec![
        block("first"),
        block("<summary>chosen</summary>"),
        block("last"),
    ];
    assert_eq!(
        select_compact_summary_text("whole", Some(&blocks)),
        "<summary>chosen</summary>"
    );
    let two_summaries = vec![
        block("<summary>older</summary>"),
        block("plain"),
        block("<summary>newer</summary>"),
    ];
    assert_eq!(
        select_compact_summary_text("whole", Some(&two_summaries)),
        "<summary>newer</summary>"
    );
    let no_summary = vec![block("first"), block("second")];
    assert_eq!(
        select_compact_summary_text("whole", Some(&no_summary)),
        "second"
    );

    assert!(has_compact_summary_block(
        "<analysis>scratch</analysis><summary>real</summary>"
    ));
    assert!(has_compact_summary_block("  <summary>line-start"));
    assert!(has_compact_summary_block(
        "inline <summary>not at line start</summary> tail"
    ));
    assert!(!has_compact_summary_block(
        "inline <summary>not closed tail"
    ));
    assert!(!has_compact_summary_block(
        "<analysis><summary>scratch</summary></analysis>\nplain"
    ));
    assert!(!has_compact_summary_block("no tags"));

    assert_eq!(format_compact_summary(None), "");
    assert_eq!(format_compact_summary(Some("   ")), "");
    assert_eq!(
        format_compact_summary(Some(
            "  <analysis>scratch</analysis>\n<summary>\n Actual summary \n</summary>\n\n\nTail  "
        )),
        "Summary:\nActual summary\n\nTail"
    );
    assert_eq!(
        format_compact_summary(Some("<analysis>only analysis</analysis>\nBody\n\n\nEnd")),
        "Body\n\nEnd"
    );
    assert_eq!(
        format_compact_summary(Some("plain\n\n\n\ntext")),
        "plain\n\ntext"
    );

    let base = build_compact_summary_message(
        "Summary:\nThings happened",
        BuildCompactSummaryMessageOptions::default(),
    );
    assert_eq!(
        base,
        "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\nSummary:\nThings happened"
    );
    let full = build_compact_summary_message(
        "Summary:\nThings happened",
        BuildCompactSummaryMessageOptions {
            preserved_messages_kept: true,
            repl_state_cleared: true,
            suppress_followup: true,
            transcript_path: Some("/tmp/transcript.jsonl".to_string()),
        },
    );
    assert!(full.contains("read the full transcript at: /tmp/transcript.jsonl"));
    assert!(full.contains("Your REPL VM state has been cleared as part of this compaction."));
    assert!(full.contains("Continue the conversation from where it left off without asking the user any further questions."));
    assert!(full.ends_with("The messages after this summary are the most recent messages from before compaction, kept verbatim. The summary was written without seeing them, so something it says has not happened yet may already have happened in them."));
    let empty_path = build_compact_summary_message(
        "Summary",
        BuildCompactSummaryMessageOptions {
            transcript_path: Some(String::new()),
            ..Default::default()
        },
    );
    assert!(!empty_path.contains("transcript"));
}

// -----------------------------------------------
// Local microcompaction
// -----------------------------------------------

fn tool_cycle(
    id: &str,
    tool_name: &str,
    result: impl Into<MessageContent>,
) -> Vec<ModelInputMessage> {
    vec![
        ModelInputMessage::assistant_with_tool_calls(
            "",
            vec![ModelToolCall::new(id, tool_name, json!({"k": id}))],
        ),
        ModelInputMessage::tool(result, id, tool_name),
    ]
}

fn large_result(index: usize) -> String {
    format!("result-{index} ").repeat(40)
}

fn collect_messages(cycles: Vec<Vec<ModelInputMessage>>) -> Vec<ModelInputMessage> {
    cycles.into_iter().flatten().collect()
}

#[test]
fn microcompact_thresholds_and_trigger_reasons() {
    assert_eq!(
        MICROCOMPACT_CLEARED_TOOL_RESULT_PREFIX,
        "[Old tool result content cleared]"
    );
    assert_eq!(
        MICROCOMPACT_CLEARED_TOOL_RESULT_PREFIX,
        MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE
    );
    assert_eq!(DEFAULT_MICROCOMPACT_COMPACTABLE_TOOLS.len(), 9);
    assert!(DEFAULT_MICROCOMPACT_COMPACTABLE_TOOLS.contains(&"Read"));
    assert!(DEFAULT_MICROCOMPACT_COMPACTABLE_TOOLS.contains(&"ApplyPatch"));

    assert_eq!(build_default_microcompact_threshold(166_000), 149_400);
    assert_eq!(build_default_microcompact_threshold(3_000), 1_000);
    assert_eq!(build_default_microcompact_threshold(2_000), 0);
    assert_eq!(build_default_microcompact_threshold(1_000), 0);
    assert_eq!(build_default_microcompact_threshold(0), 0);

    let messages = collect_messages(vec![
        tool_cycle("c0", "Read", large_result(0)),
        tool_cycle("c1", "Read", large_result(1)),
        tool_cycle("c2", "Read", large_result(2)),
    ]);

    // Disabled short-circuits.
    let disabled_config = LocalMicrocompactPolicyConfig {
        enabled: Some(false),
        threshold_tokens: Some(1),
        ..Default::default()
    };
    let result =
        maybe_local_microcompact_messages(LocalMicrocompactInput::new(&disabled_config, &messages));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::Disabled
    );
    assert!(result.payload.is_none());
    assert_eq!(result.messages, messages);

    // No trigger when neither time nor token condition is met.
    let idle_config = LocalMicrocompactPolicyConfig {
        threshold_tokens: Some(1_000_000),
        ..Default::default()
    };
    let result = maybe_local_microcompact_messages(LocalMicrocompactInput {
        config: &idle_config,
        last_assistant_completed_at_ms: Some(0),
        messages: &messages,
        resolve_tool_result_name: None,
        now_ms: Some(3_600_000),
    });
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::NotTriggered
    );
    assert!(result.payload.is_none());

    // No candidates.
    let trigger_config = LocalMicrocompactPolicyConfig {
        threshold_tokens: Some(1),
        keep_recent_tool_results: Some(1),
        min_token_savings: Some(1),
        ..Default::default()
    };
    let no_candidates_messages = vec![ModelInputMessage::user("hello")];
    let result = maybe_local_microcompact_messages(LocalMicrocompactInput::new(
        &trigger_config,
        &no_candidates_messages,
    ));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::NoCandidates
    );
    assert_eq!(
        result.decision.trigger,
        Some(MicrocompactTrigger::TokenPressure)
    );

    // Nothing to clear when candidate groups <= keep count.
    let one_group = collect_messages(vec![tool_cycle("c0", "Read", large_result(0))]);
    let result =
        maybe_local_microcompact_messages(LocalMicrocompactInput::new(&trigger_config, &one_group));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::NothingToClear
    );
    assert!(result.payload.is_none());

    // Below min savings returns original messages unchanged.
    let stingy_config = LocalMicrocompactPolicyConfig {
        threshold_tokens: Some(1),
        keep_recent_tool_results: Some(1),
        min_token_savings: Some(1_000_000),
        ..Default::default()
    };
    let result =
        maybe_local_microcompact_messages(LocalMicrocompactInput::new(&stingy_config, &messages));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::BelowMinSavings
    );
    assert!(result.payload.is_none());
    assert_eq!(result.messages, messages);

    // Applied clears the oldest groups and keeps recent ones.
    let result =
        maybe_local_microcompact_messages(LocalMicrocompactInput::new(&trigger_config, &messages));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::Applied
    );
    let payload = result.payload.expect("payload");
    assert_eq!(payload.trigger, MicrocompactTrigger::TokenPressure);
    assert_eq!(payload.strategy, MicrocompactStrategy::LocalToolResultClear);
    assert_eq!(
        payload.cleared_tool_call_ids,
        vec!["c0".to_string(), "c1".to_string()]
    );
    assert_eq!(payload.kept_tool_call_ids, vec!["c2".to_string()]);
    assert_eq!(payload.cleared_message_count, 2);
    assert!(payload.tokens_saved > 0);
    assert_eq!(
        payload.pre_microcompact_token_count,
        result.decision.estimated_token_count
    );
    assert!(payload.post_microcompact_token_count < payload.pre_microcompact_token_count);
    let tool_messages: Vec<&ModelInputMessage> = result
        .messages
        .iter()
        .filter(|message| message.role == witcode_agent::types::ModelRole::Tool)
        .collect();
    assert_eq!(
        tool_messages[0].text(),
        MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE
    );
    assert_eq!(
        tool_messages[1].text(),
        MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE
    );
    assert!(tool_messages[2].text().starts_with("result-2 "));

    // Time trigger (strictly greater than threshold).
    let time_config = LocalMicrocompactPolicyConfig {
        threshold_tokens: None,
        idle_threshold_minutes: Some(60),
        keep_recent_tool_results: Some(1),
        min_token_savings: Some(1),
        ..Default::default()
    };
    let result = maybe_local_microcompact_messages(LocalMicrocompactInput {
        config: &time_config,
        last_assistant_completed_at_ms: Some(0),
        messages: &messages,
        resolve_tool_result_name: None,
        now_ms: Some(3_600_001),
    });
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::Applied
    );
    assert_eq!(
        result.payload.unwrap().trigger,
        MicrocompactTrigger::TimeBased
    );
    let at_boundary = maybe_local_microcompact_messages(LocalMicrocompactInput {
        config: &time_config,
        last_assistant_completed_at_ms: Some(0),
        messages: &messages,
        resolve_tool_result_name: None,
        now_ms: Some(3_600_000),
    });
    assert_eq!(
        at_boundary.decision.reason,
        LocalMicrocompactDecisionReason::NotTriggered
    );
}

#[test]
fn microcompact_protections_custom_tools_and_resolver() {
    // Error results, media results, already-cleared results and non-compactable
    // tools are protected by default.
    let mut messages = Vec::new();
    messages.extend(tool_cycle(
        "media",
        "Read",
        MessageContent::Blocks(vec![ContentBlock::Image {
            media_type: "image/png".to_string(),
            data_url: "data:image/png;base64,AAAA".to_string(),
            detail: None,
            source: None,
        }]),
    ));
    messages.extend(tool_cycle(
        "cleared",
        "Read",
        MICROCOMPACT_CLEARED_TOOL_RESULT_MESSAGE,
    ));
    let mut error_cycle = tool_cycle("err", "Read", large_result(99));
    error_cycle[1] = error_cycle[1].clone().with_is_error(true);
    messages.extend(error_cycle);
    messages.extend(tool_cycle("custom", "CustomTool", large_result(9)));
    messages.extend(tool_cycle("keep", "Read", large_result(10)));
    // With keep_recent=1 only the single real candidate group exists -> nothing to clear.
    let config = LocalMicrocompactPolicyConfig {
        threshold_tokens: Some(1),
        keep_recent_tool_results: Some(1),
        min_token_savings: Some(1),
        ..Default::default()
    };
    let result = maybe_local_microcompact_messages(LocalMicrocompactInput::new(&config, &messages));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::NothingToClear
    );

    // Clearing error results turns the error group into a candidate group.
    let clear_errors = LocalMicrocompactPolicyConfig {
        clear_error_results: Some(true),
        ..config.clone()
    };
    let result =
        maybe_local_microcompact_messages(LocalMicrocompactInput::new(&clear_errors, &messages));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::Applied
    );
    assert_eq!(
        result.payload.as_ref().unwrap().cleared_tool_call_ids,
        vec!["err".to_string()]
    );
    assert_eq!(
        result.payload.as_ref().unwrap().kept_tool_call_ids,
        vec!["keep".to_string()]
    );

    // Custom compactable tool names.
    let custom_config = LocalMicrocompactPolicyConfig {
        threshold_tokens: Some(1),
        keep_recent_tool_results: Some(1),
        min_token_savings: Some(1),
        compactable_tool_names: Some(vec!["CustomTool".to_string()]),
        ..Default::default()
    };
    let custom_messages = collect_messages(vec![
        tool_cycle("c0", "CustomTool", large_result(0)),
        tool_cycle("c1", "CustomTool", large_result(1)),
    ]);
    let result = maybe_local_microcompact_messages(LocalMicrocompactInput::new(
        &custom_config,
        &custom_messages,
    ));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::Applied
    );
    assert_eq!(
        result.payload.unwrap().cleared_tool_call_ids,
        vec!["c0".to_string()]
    );
    // A Read cycle is not compactable under this custom list.
    let read_messages = collect_messages(vec![
        tool_cycle("r0", "Read", large_result(0)),
        tool_cycle("r1", "Read", large_result(1)),
    ]);
    let result = maybe_local_microcompact_messages(LocalMicrocompactInput::new(
        &custom_config,
        &read_messages,
    ));
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::NoCandidates
    );

    // Resolver supplies missing tool names.
    let mut nameless = collect_messages(vec![
        tool_cycle("n0", "Read", large_result(0)),
        tool_cycle("n1", "Read", large_result(1)),
    ]);
    for message in &mut nameless {
        if message.role == witcode_agent::types::ModelRole::Tool {
            message.tool_name = None;
        }
    }
    let resolver = |message: &ModelInputMessage, _index: usize| {
        message.tool_call_id.as_ref().map(|_| "Read".to_string())
    };
    let resolver_config = trigger_from_config();
    let mut input = LocalMicrocompactInput::new(&resolver_config, &nameless);
    input.resolve_tool_result_name = Some(&resolver);
    let result = maybe_local_microcompact_messages(input);
    assert_eq!(
        result.decision.reason,
        LocalMicrocompactDecisionReason::Applied
    );
    assert_eq!(
        result.payload.unwrap().cleared_tool_call_ids,
        vec!["n0".to_string()]
    );
}

fn trigger_from_config() -> LocalMicrocompactPolicyConfig {
    LocalMicrocompactPolicyConfig {
        threshold_tokens: Some(1),
        keep_recent_tool_results: Some(1),
        min_token_savings: Some(1),
        ..Default::default()
    }
}

// -----------------------------------------------
// Permission engine
// -----------------------------------------------

fn request(
    tool: &str,
    mode: CollaborationMode,
    input: serde_json::Value,
    capability: PermissionCapability,
) -> PermissionRequest {
    PermissionRequest::new(
        "session-1",
        "trace-1",
        "call-1",
        tool,
        input,
        mode,
        capability,
    )
}

fn plain_request(tool: &str, mode: CollaborationMode) -> PermissionRequest {
    request(tool, mode, json!({}), PermissionCapability::default())
}

fn always_ask_contract() -> ModelToolContract {
    let mut spec = ToolPermissionSpec::simple(
        "read",
        "requires explicit approval",
        RiskLevel::Low,
        ToolSideEffectScope::None,
        false,
    );
    spec.always_ask = Some(true);
    let mut contract = ModelToolContract::simple("AlwaysAskTool", "always ask", json!({}));
    contract.read_only = Some(true);
    contract.permission = Some(spec);
    contract
}

#[test]
fn capability_from_contract_maps_permission_metadata() {
    let mut spec = ToolPermissionSpec::simple(
        "write",
        "writes files",
        RiskLevel::Medium,
        ToolSideEffectScope::Workspace,
        true,
    );
    spec.confirmation_handled_by_tool = Some(false);
    let mut contract = ModelToolContract::simple("WriteThing", "desc", json!({}));
    contract.read_only = Some(false);
    contract.destructive = Some(false);
    contract.requires_user_interaction = Some(false);
    contract.side_effect_scope = Some(ToolSideEffectScope::Workspace);
    contract.permission = Some(spec);
    let capability = permission_capability_from_tool(&contract);
    assert_eq!(capability.permission_name.as_deref(), Some("write"));
    assert_eq!(capability.reason.as_deref(), Some("writes files"));
    assert_eq!(capability.risk_level, Some(RiskLevel::Medium));
    assert_eq!(
        capability.side_effect_scope,
        Some(ToolSideEffectScope::Workspace)
    );
    assert_eq!(capability.read_only, Some(false));
    assert_eq!(capability.needs_approval, Some(true));
    assert_eq!(capability.confirmation_handled_by_tool, Some(false));
    assert_eq!(capability.always_ask, None);
    assert_eq!(capability.allowed_in_plan_mode, None);

    let mut session_contract = ModelToolContract::simple("SessionTool", "desc", json!({}));
    session_contract.capability = Some("session".to_string());
    let capability = PermissionCapability::from_tool_contract(&session_contract);
    assert_eq!(capability.allowed_in_plan_mode, Some(true));
}

#[test]
fn engine_build_yolo_guarded_and_auto_modes() {
    let engine = PermissionEngine::new(PermissionConfig::default());

    let read = engine.check_permission(&plain_request("Read", CollaborationMode::Build), None);
    assert_eq!(read.decision, PermissionBehavior::Allow);
    assert_eq!(read.rule_id, "mode.build.readOnly");
    assert!(read.allowed);

    let write = engine.check_permission(&plain_request("Write", CollaborationMode::Build), None);
    assert_eq!(write.decision, PermissionBehavior::Ask);
    assert_eq!(write.rule_id, "mode.build.sideEffect");
    assert_eq!(write.risk_level, RiskLevel::Medium);
    assert_eq!(
        write.side_effect_scope,
        Some(ToolSideEffectScope::Workspace)
    );

    // Bash is classified as a write tool (medium risk) before the destructive
    // check upstream, so build mode reaches the side-effect ask branch.
    let bash = engine.check_permission(&plain_request("Bash", CollaborationMode::Build), None);
    assert_eq!(bash.decision, PermissionBehavior::Ask);
    assert_eq!(bash.rule_id, "mode.build.sideEffect");
    assert_eq!(bash.risk_level, RiskLevel::Medium);

    // Explicit high-risk capability reaches the high-risk ask branch.
    let high_risk_capability = PermissionCapability {
        risk_level: Some(RiskLevel::High),
        read_only: Some(false),
        destructive: Some(false),
        side_effect_scope: Some(ToolSideEffectScope::Workspace),
        needs_approval: Some(true),
        ..Default::default()
    };
    let high_risk = engine.check_permission(
        &request(
            "CustomRisk",
            CollaborationMode::Build,
            json!({}),
            high_risk_capability.clone(),
        ),
        None,
    );
    assert_eq!(high_risk.decision, PermissionBehavior::Ask);
    assert_eq!(high_risk.rule_id, "mode.build.highRisk");
    let auto_high = PermissionEngine::new(PermissionConfig {
        auto_approve_high_risk: true,
        ..Default::default()
    });
    let high_risk_auto = auto_high.check_permission(
        &request(
            "CustomRisk",
            CollaborationMode::Build,
            json!({}),
            high_risk_capability,
        ),
        None,
    );
    assert_eq!(high_risk_auto.decision, PermissionBehavior::Ask);
    assert_eq!(high_risk_auto.rule_id, "mode.build.sideEffect");

    let yolo_write =
        engine.check_permission(&plain_request("Write", CollaborationMode::Yolo), None);
    assert_eq!(yolo_write.decision, PermissionBehavior::Allow);
    assert_eq!(yolo_write.rule_id, "mode.yolo");
    let guarded_write =
        engine.check_permission(&plain_request("Write", CollaborationMode::Guarded), None);
    assert_eq!(guarded_write.decision, PermissionBehavior::Allow);
    assert_eq!(guarded_write.rule_id, "mode.yolo");

    let auto_write =
        engine.check_permission(&plain_request("Write", CollaborationMode::Auto), None);
    assert_eq!(auto_write.decision, PermissionBehavior::Deny);
    assert_eq!(auto_write.rule_id, "mode.auto.unimplemented");

    // Low-risk session-local state updates are allowed in build mode.
    let session_capability = PermissionCapability {
        side_effect_scope: Some(ToolSideEffectScope::Session),
        risk_level: Some(RiskLevel::Low),
        destructive: Some(false),
        needs_approval: Some(false),
        read_only: Some(false),
        ..Default::default()
    };
    let session_request = request(
        "TodoWrite",
        CollaborationMode::Build,
        json!({}),
        session_capability,
    );
    let session_check = engine.check_permission(&session_request, None);
    assert_eq!(session_check.decision, PermissionBehavior::Allow);
    assert_eq!(session_check.rule_id, "mode.build.sessionState");

    // Critical risk asks even when the tool would otherwise look low risk.
    let critical_capability = PermissionCapability {
        risk_level: Some(RiskLevel::Critical),
        read_only: Some(false),
        side_effect_scope: Some(ToolSideEffectScope::Workspace),
        needs_approval: Some(true),
        destructive: Some(false),
        ..Default::default()
    };
    let critical = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Build,
            json!({}),
            critical_capability,
        ),
        None,
    );
    assert_eq!(critical.decision, PermissionBehavior::Ask);
    assert_eq!(critical.rule_id, "mode.build.criticalRisk");

    // Edit mode allows workspace "edit" tools, otherwise falls back to build.
    let edit_spec = ToolPermissionSpec::simple(
        "edit",
        "edits files",
        RiskLevel::Medium,
        ToolSideEffectScope::Workspace,
        true,
    );
    let edit_capability = PermissionCapability {
        permission_name: Some("edit".to_string()),
        side_effect_scope: Some(ToolSideEffectScope::Workspace),
        risk_level: Some(RiskLevel::Medium),
        ..Default::default()
    };
    let edit_check = engine.check_permission(
        &request(
            "Edit",
            CollaborationMode::Edit,
            json!({}),
            edit_capability.clone(),
        ),
        None,
    );
    assert_eq!(edit_check.decision, PermissionBehavior::Allow);
    assert_eq!(edit_check.rule_id, "mode.edit.fileEdit");
    // Edit mode with non-workspace or non-edit permission falls back to build.
    let mut other_scope = edit_capability.clone();
    other_scope.side_effect_scope = Some(ToolSideEffectScope::Network);
    let other_check = engine.check_permission(
        &request("Edit", CollaborationMode::Edit, json!({}), other_scope),
        None,
    );
    assert_eq!(other_check.decision, PermissionBehavior::Ask);
    assert_eq!(other_check.rule_id, "mode.build.sideEffect");
    let _ = edit_spec;

    // confirmationHandledByTool allows bypassing build approval.
    let mut confirmed = PermissionCapability {
        confirmation_handled_by_tool: Some(true),
        side_effect_scope: Some(ToolSideEffectScope::Workspace),
        needs_approval: Some(true),
        ..Default::default()
    };
    let confirmed_check = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Build,
            json!({}),
            confirmed.clone(),
        ),
        None,
    );
    assert_eq!(confirmed_check.decision, PermissionBehavior::Allow);
    assert_eq!(confirmed_check.rule_id, "tool.explicitConfirmation");
    // Yolo still short-circuits before explicit confirmation.
    let yolo_confirmed = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Yolo,
            json!({}),
            confirmed.clone(),
        ),
        None,
    );
    assert_eq!(yolo_confirmed.rule_id, "mode.yolo");
    let _ = &mut confirmed;
}

#[test]
fn engine_requires_user_interaction_and_disallowed_tools() {
    let disallowed_config =
        PermissionConfig::default().with_disallowed_tools(["Write", "Read", "AskUserQuestion"]);
    let engine = PermissionEngine::new(disallowed_config);

    let write = engine.check_permission(&plain_request("Write", CollaborationMode::Build), None);
    assert_eq!(write.decision, PermissionBehavior::Deny);
    assert_eq!(write.rule_id, "rule.disallowedTools");
    assert_eq!(
        write.reason.as_deref(),
        Some("Permission to use Write has been denied.")
    );
    let read = engine.check_permission(&plain_request("Read", CollaborationMode::Build), None);
    assert_eq!(read.decision, PermissionBehavior::Deny);
    assert_eq!(read.rule_id, "rule.disallowedTools");
    // Yolo bypasses disallowedTools for non-always-ask tools upstream.
    let yolo_write =
        engine.check_permission(&plain_request("Write", CollaborationMode::Yolo), None);
    assert_eq!(yolo_write.decision, PermissionBehavior::Allow);
    // Auto mode denies before disallowedTools.
    let auto_write =
        engine.check_permission(&plain_request("Write", CollaborationMode::Auto), None);
    assert_eq!(auto_write.rule_id, "mode.auto.unimplemented");

    let interaction = PermissionCapability {
        requires_user_interaction: Some(true),
        ..Default::default()
    };
    let ask_check = engine.check_permission(
        &request(
            "AskUserQuestion",
            CollaborationMode::Build,
            json!({}),
            interaction.clone(),
        ),
        None,
    );
    assert_eq!(ask_check.decision, PermissionBehavior::Deny);
    assert_eq!(ask_check.rule_id, "rule.disallowedTools");

    let plain_engine = PermissionEngine::new(PermissionConfig::default());
    let ask_check = plain_engine.check_permission(
        &request(
            "AskUserQuestion",
            CollaborationMode::Build,
            json!({}),
            interaction.clone(),
        ),
        None,
    );
    assert_eq!(ask_check.decision, PermissionBehavior::Ask);
    assert_eq!(ask_check.rule_id, "tool.userInteraction");
    // Requires-user-interaction cannot be bypassed by yolo either.
    let yolo_ask = plain_engine.check_permission(
        &request(
            "AskUserQuestion",
            CollaborationMode::Yolo,
            json!({}),
            interaction.clone(),
        ),
        None,
    );
    assert_eq!(yolo_ask.decision, PermissionBehavior::Ask);
    assert_eq!(yolo_ask.rule_id, "tool.userInteraction");
    // UserInteraction side-effect scope implies requires_user_interaction.
    let scoped = PermissionCapability {
        side_effect_scope: Some(ToolSideEffectScope::UserInteraction),
        ..Default::default()
    };
    let scoped_check = plain_engine.check_permission(
        &request("CustomUI", CollaborationMode::Build, json!({}), scoped),
        None,
    );
    assert_eq!(scoped_check.decision, PermissionBehavior::Ask);
    assert_eq!(scoped_check.rule_id, "tool.userInteraction");

    let allowed_config = PermissionConfig::default().with_allowed_tools(["Write"]);
    let allowed_engine = PermissionEngine::new(allowed_config);
    let write_allowed =
        allowed_engine.check_permission(&plain_request("Write", CollaborationMode::Build), None);
    assert_eq!(write_allowed.decision, PermissionBehavior::Allow);
    assert_eq!(write_allowed.rule_id, "rule.allowedTools");

    // Allowed tools still cannot bypass disallowed when both include the same tool.
    let conflict_config = PermissionConfig::default()
        .with_allowed_tools(["Write"])
        .with_disallowed_tools(["Write"]);
    let conflict_engine = PermissionEngine::new(conflict_config);
    let conflict =
        conflict_engine.check_permission(&plain_request("Write", CollaborationMode::Build), None);
    assert_eq!(conflict.decision, PermissionBehavior::Deny);
    assert_eq!(conflict.rule_id, "rule.disallowedTools");
}

#[test]
fn engine_always_ask_is_never_waived_except_by_session_or_mode_rules() {
    let engine = PermissionEngine::new(PermissionConfig::default());
    let contract = always_ask_contract();
    let capability = PermissionCapability::from_tool_contract(&contract);
    assert_eq!(capability.always_ask, Some(true));
    let build_request = request(
        "AlwaysAskTool",
        CollaborationMode::Build,
        json!({}),
        capability.clone(),
    );
    let check = engine.check_permission(&build_request, None);
    assert_eq!(check.decision, PermissionBehavior::Ask);
    assert_eq!(check.rule_id, "tool.alwaysAsk");
    assert_eq!(check.always_ask, Some(true));

    for mode in [
        CollaborationMode::Build,
        CollaborationMode::Yolo,
        CollaborationMode::Guarded,
        CollaborationMode::Edit,
    ] {
        let check = engine.check_permission(
            &request("AlwaysAskTool", mode, json!({}), capability.clone()),
            None,
        );
        assert_eq!(check.decision, PermissionBehavior::Ask, "mode {mode:?}");
        assert_eq!(check.rule_id, "tool.alwaysAsk", "mode {mode:?}");
    }

    let auto = engine.check_permission(
        &request(
            "AlwaysAskTool",
            CollaborationMode::Auto,
            json!({}),
            capability.clone(),
        ),
        None,
    );
    assert_eq!(auto.decision, PermissionBehavior::Deny);
    assert_eq!(auto.rule_id, "mode.auto.unimplemented");

    // Disallowed tools deny always-ask tools.
    let disallowed_engine =
        PermissionEngine::new(PermissionConfig::default().with_disallowed_tools(["AlwaysAskTool"]));
    let check = disallowed_engine.check_permission(
        &request(
            "AlwaysAskTool",
            CollaborationMode::Yolo,
            json!({}),
            capability.clone(),
        ),
        None,
    );
    assert_eq!(check.decision, PermissionBehavior::Deny);
    assert_eq!(check.rule_id, "rule.disallowedTools");

    // Project deny rules win over always-ask.
    let deny_rules = PermissionRuleset {
        deny: Some(vec![PermissionRuleValue::tool("AlwaysAskTool")]),
        ..Default::default()
    };
    let check = engine.check_permission(
        &request(
            "AlwaysAskTool",
            CollaborationMode::Build,
            json!({}),
            capability.clone(),
        ),
        Some(&deny_rules),
    );
    assert_eq!(check.decision, PermissionBehavior::Deny);
    assert_eq!(check.rule_id, "rule.project.deny");

    // Session-scoped allow grants resolve always-ask tools.
    engine.grant_session_permission(&[PermissionUpdate::AddRules {
        behavior: PermissionRuleBehavior::Allow,
        rules: vec![PermissionRuleValue::tool("AlwaysAskTool")],
    }]);
    let check = engine.check_permission(
        &request(
            "AlwaysAskTool",
            CollaborationMode::Build,
            json!({}),
            capability.clone(),
        ),
        None,
    );
    assert_eq!(check.decision, PermissionBehavior::Allow);
    assert_eq!(check.rule_id, "rule.session.allow");
    assert!(!engine.session_rules().allow.unwrap_or_default().is_empty());
}

#[test]
fn engine_guarded_single_use_approval_rule() {
    let engine = PermissionEngine::new(PermissionConfig::default());
    let capability = PermissionCapability {
        user_approval_rule: Some("Bash(git push:*)".to_string()),
        ..Default::default()
    };
    let check = engine.check_permission(
        &request(
            "Bash",
            CollaborationMode::Guarded,
            json!({"command": "git push"}),
            capability.clone(),
        ),
        None,
    );
    assert_eq!(check.decision, PermissionBehavior::Ask);
    assert_eq!(check.rule_id, "Bash(git push:*)");
    assert_eq!(
        check.reason.as_deref(),
        Some("Dangerous command requires your approval for this execution")
    );
    assert_eq!(
        check.approval_mode,
        Some(witcode_agent::permission::PermissionApprovalMode::UserOnce)
    );
    // Not applied in build mode (normal build rules apply).
    let build = engine.check_permission(
        &request(
            "Bash",
            CollaborationMode::Build,
            json!({"command": "git push"}),
            capability,
        ),
        None,
    );
    assert_eq!(build.decision, PermissionBehavior::Ask);
    assert_eq!(build.rule_id, "mode.build.sideEffect");
}

#[test]
fn engine_plan_mode_policy() {
    let engine = PermissionEngine::new(PermissionConfig::default());
    let read_capability = PermissionCapability::from_tool_contract(&{
        let mut contract = ModelToolContract::simple("Read", "read", json!({}));
        contract.read_only = Some(true);
        contract.destructive = Some(false);
        contract.needs_approval = Some(false);
        contract
    });
    let plan_read = engine.check_permission(
        &request(
            "Read",
            CollaborationMode::Plan,
            json!({}),
            read_capability.clone(),
        ),
        None,
    );
    assert_eq!(plan_read.decision, PermissionBehavior::Allow);
    assert_eq!(plan_read.rule_id, "mode.plan.readOnly");

    let mut write_contract = ModelToolContract::simple("Write", "write", json!({}));
    write_contract.read_only = Some(false);
    write_contract.destructive = Some(false);
    write_contract.needs_approval = Some(true);
    let write_capability = PermissionCapability::from_tool_contract(&write_contract);
    let plan_write = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Plan,
            json!({}),
            write_capability.clone(),
        ),
        None,
    );
    assert_eq!(plan_write.decision, PermissionBehavior::Deny);
    assert_eq!(plan_write.rule_id, "mode.plan.nonReadOnly");

    // planEnabled on a build-mode request still enables plan checks.
    let mut forced_plan = request(
        "Read",
        CollaborationMode::Build,
        json!({}),
        read_capability.clone(),
    );
    forced_plan.plan_enabled = Some(true);
    let check = engine.check_permission(&forced_plan, None);
    assert_eq!(check.decision, PermissionBehavior::Allow);
    assert_eq!(check.rule_id, "mode.plan.readOnly");
    let mut forced_plan_write = request(
        "Write",
        CollaborationMode::Build,
        json!({}),
        write_capability.clone(),
    );
    forced_plan_write.plan_enabled = Some(true);
    let check = engine.check_permission(&forced_plan_write, None);
    assert_eq!(check.decision, PermissionBehavior::Deny);
    assert_eq!(check.rule_id, "mode.plan.nonReadOnly");

    // EnterPlanMode is always allowed; ExitPlanMode is denied outside plan mode.
    let enter = engine.check_permission(
        &plain_request("EnterPlanMode", CollaborationMode::Build),
        None,
    );
    assert_eq!(enter.decision, PermissionBehavior::Allow);
    assert_eq!(enter.rule_id, "tool.plan.enter");
    let exit = engine.check_permission(
        &plain_request("ExitPlanMode", CollaborationMode::Build),
        None,
    );
    assert_eq!(exit.decision, PermissionBehavior::Deny);
    assert_eq!(exit.rule_id, "mode.plan.exitOnly");
    // ExitPlanMode inside plan mode is evaluated as a regular non-read-only tool.
    let exit_in_plan = engine.check_permission(
        &plain_request("ExitPlanMode", CollaborationMode::Plan),
        None,
    );
    assert_eq!(exit_in_plan.decision, PermissionBehavior::Deny);
    assert_eq!(exit_in_plan.rule_id, "mode.plan.nonReadOnly");

    // Yolo + active plan does not bypass read-only checks.
    let mut yolo_plan = request(
        "Write",
        CollaborationMode::Yolo,
        json!({}),
        write_capability.clone(),
    );
    yolo_plan.plan_enabled = Some(true);
    let check = engine.check_permission(&yolo_plan, None);
    assert_eq!(check.decision, PermissionBehavior::Deny);
    assert_eq!(check.rule_id, "mode.plan.nonReadOnly");

    // Read-only with needsApproval is not auto-allowed in plan mode; it passes
    // the plan gate and falls back to the underlying build-mode policy (ask).
    let mut gated_read = read_capability.clone();
    gated_read.needs_approval = Some(true);
    let check = engine.check_permission(
        &request("Read", CollaborationMode::Plan, json!({}), gated_read),
        None,
    );
    assert_eq!(check.decision, PermissionBehavior::Ask);
    assert_eq!(check.rule_id, "mode.build.sideEffect");

    // MCP tools ask in plan mode with no always-allow option.
    let mcp_capability = PermissionCapability {
        permission_name: Some("mcp".to_string()),
        read_only: Some(false),
        destructive: Some(false),
        needs_approval: Some(true),
        risk_level: Some(RiskLevel::Medium),
        side_effect_scope: Some(ToolSideEffectScope::Workspace),
        ..Default::default()
    };
    let mcp = engine.check_permission(
        &request(
            "mcp__srv__tool",
            CollaborationMode::Plan,
            json!({}),
            mcp_capability.clone(),
        ),
        None,
    );
    assert_eq!(mcp.decision, PermissionBehavior::Ask);
    assert_eq!(mcp.rule_id, "mode.plan.mcp");
    assert_eq!(
        mcp.options_policy,
        Some(witcode_agent::permission::PermissionOptionsPolicy::NoAlwaysAllow)
    );
    // Yolo + planEnabled skips the MCP plan ask and then allows via yolo.
    let mut yolo_mcp = request(
        "mcp__srv__tool",
        CollaborationMode::Yolo,
        json!({}),
        mcp_capability,
    );
    yolo_mcp.plan_enabled = Some(true);
    let check = engine.check_permission(&yolo_mcp, None);
    assert_eq!(check.decision, PermissionBehavior::Allow);
    assert_eq!(check.rule_id, "mode.yolo");

    // Explicit non-destructive session capability is allowed in plan mode.
    let session_capability = PermissionCapability {
        allowed_in_plan_mode: Some(true),
        side_effect_scope: Some(ToolSideEffectScope::Session),
        destructive: Some(false),
        needs_approval: Some(false),
        read_only: Some(false),
        ..Default::default()
    };
    let session = engine.check_permission(
        &request(
            "SessionAction",
            CollaborationMode::Plan,
            json!({}),
            session_capability,
        ),
        None,
    );
    assert_eq!(session.decision, PermissionBehavior::Allow);
    assert_eq!(session.rule_id, "mode.plan.explicitSessionCapability");
}

#[test]
fn engine_project_rules_and_content_matching() {
    let engine = PermissionEngine::new(PermissionConfig::default());

    let allow_rules = PermissionRuleset {
        allow: Some(vec![
            PermissionRuleValue::tool("Write"),
            PermissionRuleValue::with_content("Bash", "git status:*"),
            PermissionRuleValue::with_content("Write", "src/**"),
        ]),
        ..Default::default()
    };
    let write = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Build,
            json!({"file_path": "src/main.rs"}),
            PermissionCapability::default(),
        ),
        Some(&allow_rules),
    );
    assert_eq!(write.decision, PermissionBehavior::Allow);
    assert_eq!(write.rule_id, "rule.project.allow");

    let bash_ok = engine.check_permission(
        &request(
            "Bash",
            CollaborationMode::Build,
            json!({"command": "git status -s"}),
            PermissionCapability::default(),
        ),
        Some(&allow_rules),
    );
    assert_eq!(bash_ok.decision, PermissionBehavior::Allow);
    assert_eq!(bash_ok.rule_id, "rule.project.allow");
    let bash_bad = engine.check_permission(
        &request(
            "Bash",
            CollaborationMode::Build,
            json!({"command": "git statusx"}),
            PermissionCapability::default(),
        ),
        Some(&allow_rules),
    );
    assert_eq!(bash_bad.decision, PermissionBehavior::Ask);
    assert_eq!(bash_bad.rule_id, "mode.build.sideEffect");

    // Ask rules.
    let ask_rules = PermissionRuleset {
        ask: Some(vec![PermissionRuleValue::tool("Write")]),
        ..Default::default()
    };
    let ask = engine.check_permission(
        &plain_request("Write", CollaborationMode::Build),
        Some(&ask_rules),
    );
    assert_eq!(ask.decision, PermissionBehavior::Ask);
    assert_eq!(ask.rule_id, "rule.project.ask");

    // Deny rules win over allow rules and plan read-only.
    let deny_rules = PermissionRuleset {
        deny: Some(vec![PermissionRuleValue::tool("Read")]),
        allow: Some(vec![PermissionRuleValue::tool("Read")]),
        ..Default::default()
    };
    let deny = engine.check_permission(
        &plain_request("Read", CollaborationMode::Plan),
        Some(&deny_rules),
    );
    assert_eq!(deny.decision, PermissionBehavior::Deny);
    assert_eq!(deny.rule_id, "rule.project.deny");

    // Write can be matched by an Edit rule.
    let edit_deny = PermissionRuleset {
        deny: Some(vec![PermissionRuleValue::with_content(
            "Edit",
            "src/secret.rs",
        )]),
        ..Default::default()
    };
    let denied_write = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Build,
            json!({"file_path": "src/secret.rs"}),
            PermissionCapability::default(),
        ),
        Some(&edit_deny),
    );
    assert_eq!(denied_write.decision, PermissionBehavior::Deny);
    assert_eq!(denied_write.rule_id, "rule.project.deny");
    let other_write = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Build,
            json!({"file_path": "src/other.rs"}),
            PermissionCapability::default(),
        ),
        Some(&edit_deny),
    );
    assert_eq!(other_write.decision, PermissionBehavior::Ask);
    assert_eq!(other_write.rule_id, "mode.build.sideEffect");

    // WebFetch rules match domain:<host> derived from the URL.
    let domain_deny = PermissionRuleset {
        deny: Some(vec![PermissionRuleValue::with_content(
            "WebFetch",
            "domain:example.com",
        )]),
        ..Default::default()
    };
    let denied_fetch = engine.check_permission(
        &request(
            "WebFetch",
            CollaborationMode::Build,
            json!({"url": "https://user@EXAMPLE.com:443/path?q=1"}),
            PermissionCapability::default(),
        ),
        Some(&domain_deny),
    );
    assert_eq!(denied_fetch.decision, PermissionBehavior::Deny);
    assert_eq!(denied_fetch.rule_id, "rule.project.deny");
    let allowed_fetch = engine.check_permission(
        &request(
            "WebFetch",
            CollaborationMode::Build,
            json!({"url": "https://other.org/page"}),
            PermissionCapability::default(),
        ),
        Some(&domain_deny),
    );
    assert_eq!(allowed_fetch.decision, PermissionBehavior::Allow);
    assert_eq!(allowed_fetch.rule_id, "mode.build.readOnly");

    // Rule without content on a tool whose input has no subject still matches.
    let bare_rule = PermissionRuleset {
        deny: Some(vec![PermissionRuleValue::tool("Write")]),
        ..Default::default()
    };
    let bare = engine.check_permission(
        &plain_request("Write", CollaborationMode::Build),
        Some(&bare_rule),
    );
    assert_eq!(bare.decision, PermissionBehavior::Deny);
    // Content rule on a tool with no subject subject does not match.
    let content_rule = PermissionRuleset {
        deny: Some(vec![PermissionRuleValue::with_content("Write", "secret")]),
        ..Default::default()
    };
    let no_subject = engine.check_permission(
        &request(
            "Write",
            CollaborationMode::Build,
            json!({}),
            PermissionCapability::default(),
        ),
        Some(&content_rule),
    );
    assert_eq!(no_subject.decision, PermissionBehavior::Ask);
    assert_eq!(no_subject.rule_id, "mode.build.sideEffect");
    let _ = PermissionRuleBehavior::Deny;
}

#[test]
fn wildcard_and_rule_matching_helpers() {
    assert!(wildcard_matches("abc", "abc"));
    assert!(!wildcard_matches("abc", "abcd"));
    assert!(wildcard_matches("read*", "read file"));
    assert!(wildcard_matches("read*", "read"));
    assert!(!wildcard_matches("read*", "unread"));
    assert!(wildcard_matches("*file*", "read file now"));
    assert!(!wildcard_matches("*file*", "reading"));
    assert!(wildcard_matches("*", "anything"));
    assert!(wildcard_matches("a*b*c", "a11b22c"));
    assert!(!wildcard_matches("a*b*c", "a11b22"));
    assert!(wildcard_matches("src/*/test.rs", "src/foo/test.rs"));
    assert!(wildcard_matches("src/*/test.rs", "src/foo/bar/test.rs"));
    assert!(!wildcard_matches("src/*/test.rs", "src/foo/test.ts"));
    assert!(wildcard_matches(
        "domain:*.example.com",
        "domain:api.example.com"
    ));

    let request = plain_request("Write", CollaborationMode::Build);
    let payload = permission_denied_payload(&request, "no");
    assert_eq!(payload["toolCallId"], json!("call-1"));
    assert_eq!(payload["toolName"], json!("Write"));
    assert_eq!(payload["reason"], json!("no"));
    assert_eq!(payload["inputSummary"], json!({}));
}

// -----------------------------------------------
// Permission service with brokers
// -----------------------------------------------

struct RecordingBroker {
    requests: std::sync::Mutex<Vec<PermissionBrokerRequest>>,
    session_updates: Vec<PermissionUpdate>,
}

impl RecordingBroker {
    fn with_session_updates(session_updates: Vec<PermissionUpdate>) -> Self {
        Self {
            requests: std::sync::Mutex::new(Vec::new()),
            session_updates,
        }
    }
}

impl PermissionBroker for RecordingBroker {
    fn request_permission<'a>(
        &'a self,
        request: PermissionBrokerRequest,
    ) -> BoxFuture<'a, Result<PermissionBrokerResult, CoreError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request);
            Ok(PermissionBrokerResult {
                decision: PermissionDecision::Allow,
                reason: Some("approved by user".to_string()),
                modified_input: None,
                permission_updates: Vec::new(),
                session_permission_updates: self.session_updates.clone(),
                approval_mode: Some(witcode_agent::permission::PermissionApprovalMode::UserOnce),
                resolved_at: None,
            })
        })
    }
}

struct PendingBroker;

impl PermissionBroker for PendingBroker {
    fn request_permission<'a>(
        &'a self,
        _request: PermissionBrokerRequest,
    ) -> BoxFuture<'a, Result<PermissionBrokerResult, CoreError>> {
        Box::pin(async move {
            std::future::pending::<()>().await;
            Err(CoreError::unknown("unreachable"))
        })
    }
}

#[tokio::test]
async fn permission_service_denies_asks_without_client_and_allows_policy_allows() {
    let service = PermissionService::deny_all();
    let write_request = request(
        "Write",
        CollaborationMode::Build,
        json!({"file_path": "/tmp/x"}),
        PermissionCapability::default(),
    );
    assert_eq!(
        service.check_permission(&write_request).decision,
        PermissionBehavior::Ask
    );
    let result = service
        .request_permission(write_request)
        .await
        .expect("broker denial is a normal result");
    assert_eq!(result.decision, PermissionDecision::Deny);
    assert_eq!(
        result.reason.as_deref(),
        Some("WitCode requested permissions to write to /tmp/x, but you haven't granted it yet.")
    );

    // Policy-allowed calls never hit the broker.
    let read_result = service
        .request_permission(plain_request("Read", CollaborationMode::Build))
        .await
        .expect("allow");
    assert_eq!(read_result.decision, PermissionDecision::Allow);

    // Guarded mode ask without a permission client is a configuration error.
    let interaction = PermissionCapability {
        requires_user_interaction: Some(true),
        ..Default::default()
    };
    let guarded_request = request(
        "AskUserQuestion",
        CollaborationMode::Guarded,
        json!({}),
        interaction,
    );
    let error = service
        .request_permission(guarded_request)
        .await
        .expect_err("guarded mode without client errors");
    assert_eq!(error.error_type, CoreErrorType::ConfigurationError);
    assert!(error
        .message
        .contains("No permission client configured for AskUserQuestion"));

    // Direct DenyPermissionBroker behaves the same for non-guarded modes.
    let broker = DenyPermissionBroker;
    let broker_request = PermissionBrokerRequest {
        approval_mode: None,
        request_id: "req".to_string(),
        session_id: "s".to_string(),
        turn_id: None,
        trace_id: "t".to_string(),
        tool_call_id: "c".to_string(),
        tool_name: "Read".to_string(),
        input: json!({}),
        mode: CollaborationMode::Build,
        rule_id: "mode.build.readOnly".to_string(),
        reason: "r".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: Some(ToolSideEffectScope::None),
        suggested_permission_updates: None,
        options_policy: None,
        requested_at: chrono::Utc::now(),
    };
    let denied = broker
        .request_permission(broker_request.clone())
        .await
        .unwrap();
    assert_eq!(denied.decision, PermissionDecision::Deny);
    assert_eq!(
        denied.reason.as_deref(),
        Some("WitCode requested permissions to use Read, but you haven't granted it yet.")
    );
    let mut guarded = broker_request;
    guarded.mode = CollaborationMode::Guarded;
    let error = broker.request_permission(guarded).await.unwrap_err();
    assert_eq!(error.error_type, CoreErrorType::ConfigurationError);
}

#[tokio::test]
async fn permission_service_forwards_requests_and_grant_session_updates() {
    let broker = std::sync::Arc::new(RecordingBroker::with_session_updates(vec![
        PermissionUpdate::AddRules {
            behavior: PermissionRuleBehavior::Allow,
            rules: vec![PermissionRuleValue::tool("AlwaysAskTool")],
        },
    ]));
    let service = PermissionService::new(PermissionConfig::default(), broker.clone());
    let write_request = request(
        "Write",
        CollaborationMode::Build,
        json!({"file_path": "a.txt"}),
        PermissionCapability::default(),
    )
    .with_turn_id("turn-9");
    let result = service.request_permission(write_request).await.unwrap();
    assert_eq!(result.decision, PermissionDecision::Allow);
    assert_eq!(result.reason.as_deref(), Some("approved by user"));
    assert_eq!(result.session_permission_updates.len(), 1);
    let requests = {
        let guard = broker.requests.lock().unwrap();
        guard.clone()
    };
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    assert_eq!(sent.tool_name, "Write");
    assert_eq!(sent.turn_id.as_deref(), Some("turn-9"));
    assert_eq!(sent.rule_id, "mode.build.sideEffect");
    assert_eq!(sent.risk_level, RiskLevel::Medium);
    assert_eq!(sent.side_effect_scope, Some(ToolSideEffectScope::Workspace));
    assert_eq!(sent.reason, "Tool has side effects and requires approval");

    // Session update granted by the broker now allows the always-ask tool.
    let contract = always_ask_contract();
    let capability = PermissionCapability::from_tool_contract(&contract);
    let always_ask_request = request(
        "AlwaysAskTool",
        CollaborationMode::Build,
        json!({}),
        capability,
    );
    let check = service.check_permission(&always_ask_request);
    assert_eq!(check.decision, PermissionBehavior::Allow);
    assert_eq!(check.rule_id, "rule.session.allow");

    // Project rules provided to the service are applied by check_permission.
    let project_rules = PermissionRuleset {
        deny: Some(vec![PermissionRuleValue::tool("Write")]),
        ..Default::default()
    };
    let service_with_rules = PermissionService::deny_all().with_project_rules(Some(project_rules));
    let denied = service_with_rules
        .request_permission(plain_request("Write", CollaborationMode::Build))
        .await
        .unwrap();
    assert_eq!(denied.decision, PermissionDecision::Deny);
    assert_eq!(
        denied.reason.as_deref(),
        Some("Tool Write is denied by project permission rules")
    );
    assert!(service_with_rules.engine().session_rules().version == Some(1));
}

#[tokio::test]
async fn permission_service_times_out_pending_broker() {
    let service = PermissionService::new(
        PermissionConfig::default(),
        std::sync::Arc::new(PendingBroker),
    )
    .with_timeout_ms(Some(10));
    let write_request = plain_request("Write", CollaborationMode::Build);
    let error = service
        .request_permission(write_request)
        .await
        .expect_err("pending broker should time out");
    assert_eq!(error.error_type, CoreErrorType::PermissionTimeout);
    assert!(error.recoverable);
    assert!(error.message.contains("Permission request timed out"));
}
