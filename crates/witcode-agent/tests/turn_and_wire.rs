#![allow(clippy::result_large_err)]

use chrono::Utc;
use serde_json::json;

use witcode_agent::cancel::CancelToken;
use witcode_agent::error::{CoreError, CoreErrorType};
use witcode_agent::events::{
    SessionEvent, SessionEventType, TurnCompletePayload, TurnStartedPayload,
};
use witcode_agent::permission::PermissionDecision;
use witcode_agent::turn::{
    can_transition_to, create_turn_state, is_terminal_phase, is_waiting_phase, PendingTurnInput,
    PermissionRequestState, ToolCallStateStatus, ToolResultState, ToolScheduleItem,
    ToolScheduleState, TurnErrorState, TurnMachine, TurnPhase, TurnResultType,
};
use witcode_agent::types::{
    create_message_id, create_request_id, create_session_id, create_trace_id, create_turn_id,
    CollaborationMode, ContentBlock, MessageContent, ModelCacheControl, ModelInputMessage,
    ModelRole, ModelToolCall, ModelUsage, ModelUsageSummary, RiskLevel, ToolSideEffectScope,
};

#[test]
fn turn_phase_transition_table_matches_upstream() {
    use TurnPhase::*;
    let allowed = [
        (Idle, ProcessingInput),
        (ProcessingInput, AwaitingModelResponse),
        (ProcessingInput, Completing),
        (AwaitingModelResponse, Streaming),
        (AwaitingModelResponse, Completing),
        (AwaitingModelResponse, Error),
        (Streaming, SchedulingTools),
        (Streaming, AggregatingResults),
        (Streaming, Completing),
        (Streaming, Error),
        (SchedulingTools, ExecutingTools),
        (SchedulingTools, AwaitingPermission),
        (SchedulingTools, Error),
        (ExecutingTools, AggregatingResults),
        (ExecutingTools, AwaitingPermission),
        (ExecutingTools, Error),
        (AggregatingResults, AwaitingModelResponse),
        (AggregatingResults, SchedulingTools),
        (AggregatingResults, Completing),
        (AggregatingResults, Error),
        (AwaitingPermission, ExecutingTools),
        (AwaitingPermission, Error),
        (Completing, Idle),
        (Error, Idle),
    ];
    let all = [
        Idle,
        ProcessingInput,
        AwaitingModelResponse,
        Streaming,
        SchedulingTools,
        ExecutingTools,
        AggregatingResults,
        AwaitingPermission,
        Completing,
        Error,
    ];
    for current in all {
        for next in all {
            assert_eq!(
                can_transition_to(current, next),
                allowed.contains(&(current, next)),
                "transition {current:?} -> {next:?}"
            );
        }
    }
    assert!(!is_terminal_phase(Streaming));
    assert!(is_terminal_phase(Completing));
    assert!(is_terminal_phase(Error));
    assert!(is_waiting_phase(AwaitingModelResponse));
    assert!(is_waiting_phase(AwaitingPermission));
    assert!(is_waiting_phase(ExecutingTools));
    assert!(!is_waiting_phase(SchedulingTools));
}

#[test]
fn turn_phase_and_result_serialize_as_snake_case() {
    assert_eq!(
        serde_json::to_value(TurnPhase::AwaitingModelResponse).unwrap(),
        json!("awaiting_model_response")
    );
    assert_eq!(
        serde_json::to_value(TurnPhase::AwaitingPermission).unwrap(),
        json!("awaiting_permission")
    );
    assert_eq!(
        serde_json::to_value(TurnResultType::Success).unwrap(),
        json!("success")
    );
    assert_eq!(
        serde_json::to_value(TurnResultType::Cancelled).unwrap(),
        json!("cancelled")
    );
    assert_eq!(
        serde_json::to_value(TurnResultType::ErrorMaxTurns).unwrap(),
        json!("error_max_turns")
    );
    assert_eq!(
        serde_json::to_value(TurnResultType::ErrorMaxBudget).unwrap(),
        json!("error_max_budget")
    );
    assert_eq!(
        serde_json::to_value(TurnResultType::ErrorDuringExecution).unwrap(),
        json!("error_during_execution")
    );
    assert_eq!(
        serde_json::to_value(TurnResultType::ErrorMaxToolCalls).unwrap(),
        json!("error_max_tool_calls")
    );
    assert_eq!(
        TurnResultType::ErrorMaxToolCalls.as_str(),
        "error_max_tool_calls"
    );
    assert_eq!(
        TurnPhase::AwaitingPermission.as_str(),
        "awaiting_permission"
    );
}

#[test]
fn turn_machine_full_tool_round_trip() {
    let state = create_turn_state(
        create_turn_id(),
        create_session_id(),
        1,
        create_trace_id(),
        "hello".to_string(),
        None,
    );
    assert_eq!(state.phase, TurnPhase::Idle);
    assert!(state.accepts_pending_input);

    let mut machine = TurnMachine::new(state);
    machine.start().expect("start");
    assert_eq!(machine.state.phase, TurnPhase::ProcessingInput);

    let error = machine.start().expect_err("cannot start twice");
    assert_eq!(error.error_type, CoreErrorType::InvalidTurnPhase);
    assert!(error.recoverable);
    assert_eq!(
        error.context.as_ref().unwrap()["current"],
        json!("processing_input")
    );
    assert_eq!(
        error.context.as_ref().unwrap()["target"],
        json!("processing_input")
    );

    // Queue/drain pending input.
    machine.queue_pending_input(PendingTurnInput {
        id: "pending-1".to_string(),
        input: "later".to_string(),
        queued_at: Utc::now(),
        trace_id: create_trace_id(),
        query_id: None,
        input_presentation: None,
        attachments: None,
        turn_id: create_turn_id(),
    });
    assert_eq!(machine.state.pending_inputs.len(), 1);
    let drained = machine.drain_pending_inputs();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].input, "later");
    assert!(machine.state.pending_inputs.is_empty());

    // Model request -> streaming response with tool calls.
    machine
        .start_model_request("witcode/default", vec![ModelInputMessage::user("hello")])
        .expect("start model request");
    assert_eq!(machine.state.phase, TurnPhase::AwaitingModelResponse);
    assert_eq!(
        machine.state.model_request.as_ref().unwrap().model,
        "witcode/default"
    );
    machine
        .receive_model_response("thinking")
        .expect("response");
    assert_eq!(machine.state.phase, TurnPhase::Streaming);
    assert_eq!(machine.state.streaming_content, "thinking");

    let calls = vec![
        ModelToolCall::new("call-1", "Read", json!({"file_path": "a.txt"})),
        ModelToolCall::new("call-2", "Write", json!({"file_path": "b.txt"})),
    ];
    let schedule = ToolScheduleState {
        items: vec![
            ToolScheduleItem {
                tool_call_id: "call-1".to_string(),
                dependencies: Vec::new(),
                can_run_parallel: true,
            },
            ToolScheduleItem {
                tool_call_id: "call-2".to_string(),
                dependencies: Vec::new(),
                can_run_parallel: false,
            },
        ],
        parallel_groups: vec![vec!["call-1".to_string()], vec!["call-2".to_string()]],
        execution_order: vec!["call-1".to_string(), "call-2".to_string()],
    };
    machine
        .schedule_tools(&calls, schedule.clone())
        .expect("schedule");
    assert_eq!(machine.state.phase, TurnPhase::SchedulingTools);
    assert_eq!(machine.state.tool_calls.len(), 2);
    assert_eq!(
        machine.state.tool_calls[0].status,
        ToolCallStateStatus::Scheduled
    );
    assert_eq!(machine.state.scheduled_tools, schedule);

    machine
        .start_tool_execution()
        .expect("start tool execution");
    assert_eq!(machine.state.phase, TurnPhase::ExecutingTools);
    assert!(machine
        .state
        .tool_calls
        .iter()
        .all(|call| call.status == ToolCallStateStatus::Running));
    assert!(machine.state.tool_calls[0].started_at.is_some());

    // Request permission for call-2.
    machine
        .request_permission(PermissionRequestState {
            tool_call_id: "call-2".to_string(),
            tool_name: "Write".to_string(),
            risk_level: "medium".to_string(),
            requested_at: Utc::now(),
        })
        .expect("request permission");
    assert_eq!(machine.state.phase, TurnPhase::AwaitingPermission);
    assert_eq!(
        machine.state.tool_calls[1].status,
        ToolCallStateStatus::WaitingPermission
    );
    assert_eq!(machine.state.pending_permissions.len(), 1);
    // Requesting another permission while already awaiting is allowed.
    machine
        .request_permission(PermissionRequestState {
            tool_call_id: "call-3".to_string(),
            tool_name: "Read".to_string(),
            risk_level: "low".to_string(),
            requested_at: Utc::now(),
        })
        .expect("second permission request");
    assert_eq!(machine.state.pending_permissions.len(), 2);
    machine
        .state
        .pending_permissions
        .retain(|permission| permission.tool_call_id != "call-3");

    // Allow with modified input.
    machine.resolve_permission_with_reason(
        "call-2",
        PermissionDecision::Modify,
        Some(json!({"file_path": "b2.txt"})),
        Some("adjusted".to_string()),
    );
    assert_eq!(
        machine.state.tool_calls[1].status,
        ToolCallStateStatus::Running
    );
    assert_eq!(
        machine.state.tool_calls[1].input,
        json!({"file_path": "b2.txt"})
    );
    assert!(machine.state.pending_permissions.is_empty());
    assert_eq!(machine.state.resolved_permissions.len(), 1);
    assert_eq!(
        machine.state.resolved_permissions[0].decision,
        PermissionDecision::Modify
    );
    assert_eq!(
        machine.state.resolved_permissions[0].modified_input,
        Some(json!({"file_path": "b2.txt"}))
    );
    assert_eq!(
        machine.state.resolved_permissions[0].reason.as_deref(),
        Some("adjusted")
    );

    // Resume execution.
    machine.start_tool_execution().expect("resume execution");
    assert_eq!(machine.state.phase, TurnPhase::ExecutingTools);

    // Complete first tool successfully, fail second tool.
    machine
        .complete_tool(
            "call-1",
            ToolResultState {
                success: true,
                content: MessageContent::Text("read result".to_string()),
                error: None,
            },
        )
        .expect("complete call-1");
    assert_eq!(
        machine.state.tool_calls[0].status,
        ToolCallStateStatus::Completed
    );
    assert!(machine.state.tool_calls[0].completed_at.is_some());
    assert_eq!(machine.state.tool_results.len(), 1);
    assert!(machine.state.tool_results[0].success);
    machine
        .complete_tool(
            "call-2",
            ToolResultState {
                success: false,
                content: MessageContent::Text("write failed".to_string()),
                error: None,
            },
        )
        .expect("complete call-2");
    assert_eq!(
        machine.state.tool_calls[1].status,
        ToolCallStateStatus::Failed
    );
    assert_eq!(machine.state.tool_results.len(), 2);
    assert!(!machine.state.tool_results[1].success);
    let error = machine.state.tool_results[1].error.as_ref().unwrap();
    assert_eq!(error.error_type, "tool_error");
    assert_eq!(error.message, "write failed");
    assert!(error.recoverable);

    machine.aggregate_results().expect("aggregate");
    assert_eq!(machine.state.phase, TurnPhase::AggregatingResults);
    // Failed tools make next phase Completing directly.
    assert_eq!(machine.get_next_phase(), TurnPhase::Completing);

    // A second model round is allowed from AggregatingResults.
    machine
        .start_model_request("witcode/default", vec![ModelInputMessage::user("again")])
        .expect("second model request");
    assert_eq!(machine.state.phase, TurnPhase::AwaitingModelResponse);
    machine
        .receive_model_response("final answer")
        .expect("response");
    assert_eq!(machine.state.streaming_content, "thinkingfinal answer");
    machine
        .complete("final answer", TurnResultType::Success)
        .expect("complete");
    assert_eq!(machine.state.phase, TurnPhase::Completing);
    assert_eq!(
        machine.state.final_response.as_deref(),
        Some("final answer")
    );
    assert_eq!(machine.state.result_type, TurnResultType::Success);
    assert!(machine.state.completed_at.is_some());
    assert!(machine.is_complete());
    assert_eq!(machine.get_next_phase(), TurnPhase::Completing);

    let second = machine
        .complete("again", TurnResultType::Success)
        .unwrap_err();
    assert_eq!(second.error_type, CoreErrorType::InvalidTurnPhase);
}

#[test]
fn permission_denied_tool_preserves_denied_status() {
    let mut machine = TurnMachine::create(
        "session-1".to_string(),
        1,
        "input".to_string(),
        Some("trace-1".to_string()),
        Some("turn-1".to_string()),
    );
    machine.start().unwrap();
    machine.start_model_request("model", Vec::new()).unwrap();
    machine.receive_model_response("").unwrap();
    let call = ModelToolCall::new("call-deny", "Bash", json!({"command": "rm -rf /"}));
    machine
        .schedule_tools(
            std::slice::from_ref(&call),
            ToolScheduleState {
                items: vec![ToolScheduleItem {
                    tool_call_id: call.id.clone(),
                    dependencies: Vec::new(),
                    can_run_parallel: false,
                }],
                parallel_groups: vec![vec![call.id.clone()]],
                execution_order: vec![call.id.clone()],
            },
        )
        .unwrap();
    machine.start_tool_execution().unwrap();
    machine
        .request_permission(PermissionRequestState {
            tool_call_id: "call-deny".to_string(),
            tool_name: "Bash".to_string(),
            risk_level: "high".to_string(),
            requested_at: Utc::now(),
        })
        .unwrap();
    assert_eq!(machine.state.phase, TurnPhase::AwaitingPermission);
    machine.resolve_permission_with_reason(
        "call-deny",
        PermissionDecision::Deny,
        None,
        Some("no".to_string()),
    );
    assert_eq!(
        machine.state.tool_calls[0].status,
        ToolCallStateStatus::PermissionDenied
    );
    machine
        .complete_tool(
            "call-deny",
            ToolResultState {
                success: false,
                content: MessageContent::Text("no".to_string()),
                error: None,
            },
        )
        .unwrap();
    assert_eq!(
        machine.state.tool_calls[0].status,
        ToolCallStateStatus::PermissionDenied
    );
    assert!(!machine.state.tool_calls[0].result.as_ref().unwrap().success);
    assert_eq!(machine.state.tool_results.len(), 1);

    // Recovering from deny goes back to ExecutingTools, then can aggregate.
    machine.start_tool_execution().unwrap();
    assert_eq!(machine.state.phase, TurnPhase::ExecutingTools);
    assert_eq!(
        machine.state.tool_calls[0].status,
        ToolCallStateStatus::PermissionDenied
    );
    machine.aggregate_results().unwrap();
    assert_eq!(machine.get_next_phase(), TurnPhase::Completing);

    // Failure path.
    machine.fail(TurnErrorState {
        error_type: "model_error".to_string(),
        message: "boom".to_string(),
        recoverable: true,
    });
    assert_eq!(machine.state.phase, TurnPhase::Error);
    assert_eq!(machine.state.error.as_ref().unwrap().message, "boom");
    assert!(machine.state.completed_at.is_some());
    assert!(machine.is_complete());
}

#[test]
fn turn_machine_start_model_request_phase_guard_and_permission_ordering() {
    let mut machine =
        TurnMachine::create("session-1".to_string(), 1, "input".to_string(), None, None);
    let error = machine
        .start_model_request("model", Vec::new())
        .expect_err("must be processing input first");
    assert_eq!(error.error_type, CoreErrorType::InvalidTurnPhase);
    machine.start().unwrap();
    machine.start_model_request("model", Vec::new()).unwrap();
    let error = machine
        .start_model_request("model", Vec::new())
        .expect_err("cannot start model request while awaiting response");
    assert_eq!(error.error_type, CoreErrorType::InvalidTurnPhase);
    assert_eq!(machine.get_next_phase(), TurnPhase::AwaitingModelResponse);
    machine.receive_model_response("text only").unwrap();
    assert_eq!(machine.get_next_phase(), TurnPhase::Completing);

    let mut executing = TurnMachine::create("s".to_string(), 1, "i".to_string(), None, None);
    executing.start().unwrap();
    executing.start_model_request("m", Vec::new()).unwrap();
    executing.receive_model_response("").unwrap();
    let call = ModelToolCall::new("c1", "Read", json!({}));
    executing
        .schedule_tools(std::slice::from_ref(&call), ToolScheduleState::default())
        .unwrap();
    executing.start_tool_execution().unwrap();
    assert_eq!(executing.get_next_phase(), TurnPhase::ExecutingTools);
    executing
        .complete_tool(
            "c1",
            ToolResultState {
                success: true,
                content: MessageContent::Text("ok".to_string()),
                error: None,
            },
        )
        .unwrap();
    assert_eq!(executing.get_next_phase(), TurnPhase::AggregatingResults);
    executing.aggregate_results().unwrap();
    assert_eq!(executing.get_next_phase(), TurnPhase::AwaitingModelResponse);
}

#[tokio::test]
async fn cancel_token_is_sticky_and_wakes_waiters() {
    let token = CancelToken::new();
    assert!(!token.is_cancelled());
    let clone = token.clone();
    let waiter = tokio::spawn(async move {
        clone.cancelled().await;
        clone.is_cancelled()
    });
    token.cancel();
    token.cancel();
    assert!(token.is_cancelled());
    assert!(waiter.await.unwrap());
}

#[test]
fn wire_serialization_of_events_errors_messages_and_blocks() {
    let payload = TurnCompletePayload {
        response: "done".to_string(),
        token_count: 42,
        usage: Some(ModelUsageSummary::empty()),
        tool_call_count: 2,
        history_round_count: Some(1),
        duration: 123,
        input_id: None,
        result_type: TurnResultType::ErrorMaxTurns,
        background_subagent_result_consumed: None,
        workflow_result_consumed: None,
        preserve_queue_auto_drain_on_cancel: None,
    };
    let event = SessionEvent::from_payload(
        "session-1",
        Some("turn-1".to_string()),
        SessionEventType::TurnComplete,
        "trace-1",
        7,
        Utc::now(),
        &payload,
    );
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(value["sessionId"], json!("session-1"));
    assert_eq!(value["turnId"], json!("turn-1"));
    assert_eq!(value["type"], json!("turn_complete"));
    assert_eq!(value["traceId"], json!("trace-1"));
    assert_eq!(value["sequenceNumber"], json!(7));
    assert!(value["id"].as_str().unwrap().starts_with("evt_"));
    assert!(value["timestamp"].is_string());
    let payload_value = &value["payload"];
    assert_eq!(payload_value["response"], json!("done"));
    assert_eq!(payload_value["tokenCount"], json!(42));
    assert_eq!(payload_value["toolCallCount"], json!(2));
    assert_eq!(payload_value["historyRoundCount"], json!(1));
    assert_eq!(payload_value["duration"], json!(123));
    assert_eq!(payload_value["resultType"], json!("error_max_turns"));
    let usage = &payload_value["usage"];
    assert_eq!(usage["source"], json!("provider"));
    assert_eq!(usage["modelRequestCount"], json!(0));
    assert_eq!(usage["totalTokens"], json!(0));
    let roundtrip: TurnCompletePayload = event.typed_payload().expect("typed payload");
    assert_eq!(roundtrip, payload);

    // Option fields are omitted when None.
    let started = TurnStartedPayload {
        is_first_message: None,
        input_origin: None,
        execution_started_at: None,
        turn_number: 2,
        input: "hello".to_string(),
        message_id: None,
        input_id: None,
        foreground_execution_id: None,
        query_id: None,
        input_source: None,
        input_visibility: None,
        execution_kind: None,
        attachments: None,
    };
    let started_event = SessionEvent::from_payload(
        "s",
        None,
        SessionEventType::TurnStarted,
        "t",
        0,
        Utc::now(),
        &started,
    );
    let started_value = serde_json::to_value(&started_event).unwrap();
    assert!(started_value.get("turnId").is_none());
    assert_eq!(started_value["type"], json!("turn_started"));
    assert_eq!(started_value["payload"]["turnNumber"], json!(2));
    assert!(started_value["payload"].get("isFirstMessage").is_none());
    let error_event = SessionEvent::from_value(
        "s",
        None,
        SessionEventType::TurnError,
        "t",
        1,
        Utc::now(),
        json!({"custom": true}),
    );
    let error_value =
        serde_json::from_value::<SessionEvent>(serde_json::to_value(&error_event).unwrap())
            .unwrap();
    assert_eq!(error_value.payload, json!({"custom": true}));
    assert_eq!(SessionEventType::ModelStreaming.as_str(), "model_streaming");

    // CoreError wire shape.
    let error = CoreError::new(CoreErrorType::PermissionDenied, "nope")
        .with_retryable(true)
        .with_context(json!({"tool": "Write"}))
        .with_recoverable(true);
    let error_json = serde_json::to_value(&error).unwrap();
    assert_eq!(error_json["type"], json!("permission_denied"));
    assert_eq!(error_json["code"], json!("PERMISSION_DENIED"));
    assert_eq!(error_json["message"], json!("nope"));
    assert_eq!(error_json["retryable"], json!(true));
    assert_eq!(error_json["recoverable"], json!(true));
    assert_eq!(error_json["context"], json!({"tool": "Write"}));
    assert!(error_json.get("attribution").is_none());
    assert!(error_json.get("cause").is_none());
    let payload = error.to_payload();
    let payload_json = serde_json::to_value(&payload).unwrap();
    assert_eq!(payload_json["type"], json!("permission_denied"));
    assert_eq!(payload_json["code"], json!("PERMISSION_DENIED"));
    assert_eq!(payload_json["retryable"], json!(true));
    assert_eq!(payload_json["data"], json!({"tool": "Write"}));
    assert!(payload_json.get("errorType").is_none());

    // Error factories.
    let session_error = CoreError::session_not_found("s1");
    assert_eq!(session_error.error_type, CoreErrorType::SessionNotFound);
    assert!(session_error.recoverable);
    assert_eq!(session_error.context, Some(json!({"sessionId": "s1"})));
    let phase_error = CoreError::invalid_turn_phase("idle", &["processing_input"]);
    assert_eq!(
        phase_error.context,
        Some(json!({"current": "idle", "expected": ["processing_input"]}))
    );
    let tool_missing = CoreError::tool_not_found("Nope");
    assert_eq!(tool_missing.error_type, CoreErrorType::ToolNotFound);
    assert!(!tool_missing.recoverable);
    let tool_failed = CoreError::tool_execution_failed("Bash", Some("exit 1"));
    assert_eq!(tool_failed.error_type, CoreErrorType::ToolExecutionFailed);
    assert!(tool_failed.retryable && tool_failed.recoverable);
    assert_eq!(tool_failed.cause.as_deref(), Some("exit 1"));
    let denied = CoreError::permission_denied("Write", Some("policy"));
    assert_eq!(denied.error_type, CoreErrorType::PermissionDenied);
    assert!(denied.context.unwrap()["reason"] == json!("policy"));
    assert!(CoreError::turn_cancelled().is_cancellation());
    assert!(CoreError::cancelled().is_cancellation());
    assert!(!CoreError::storage("x").is_cancellation());
    assert_eq!(CoreErrorType::Cancelled.as_str(), "cancelled");
    assert_eq!(CoreErrorType::UnknownError.code(), "UNKNOWN_ERROR");
    let model_error = CoreError::model_error("rate limit", true);
    assert!(model_error.retryable && model_error.recoverable);
    assert!(CoreError::invalid_input("bad").message.contains("bad"));
    assert!(CoreError::configuration("cfg").message.contains("cfg"));
    assert!(!CoreError::unknown("?").recoverable);
    assert_eq!(
        format!("{}", CoreError::new(CoreErrorType::InvalidInput, "oops")),
        "invalid_input: oops"
    );

    // Message / content block wire shapes.
    let text_message = ModelInputMessage::user("hello");
    assert_eq!(
        serde_json::to_value(&text_message).unwrap(),
        json!({"role": "user", "content": "hello"})
    );
    let cached =
        ModelInputMessage::system("sys").with_cache_control(ModelCacheControl::ephemeral());
    let cached_json = serde_json::to_value(&cached).unwrap();
    assert_eq!(cached_json["cacheControl"], json!({"type": "ephemeral"}));
    assert_eq!(cached_json["role"], json!("system"));

    let blocks = ModelInputMessage::user(MessageContent::Blocks(vec![
        ContentBlock::text("hi"),
        ContentBlock::Image {
            media_type: "image/png".to_string(),
            data_url: "data:image/png;base64,AAAA".to_string(),
            detail: Some("high".to_string()),
            source: None,
        },
        ContentBlock::ToolReference {
            tool_name: "Read".to_string(),
        },
    ]));
    let blocks_json = serde_json::to_value(&blocks).unwrap();
    assert_eq!(
        blocks_json["content"],
        json!([
            {"type": "text", "text": "hi"},
            {"type": "image", "mediaType": "image/png", "dataUrl": "data:image/png;base64,AAAA", "detail": "high"},
            {"type": "tool_reference", "toolName": "Read"}
        ])
    );
    assert_eq!(
        witcode_agent::types::model_message_content_to_token_estimate_text(&blocks.content),
        "hi\n\n[Attached image/png]\n\nRead"
    );
    let call = ModelToolCall::new("call-1", "Read", json!({"file_path": "a"}));
    let tool_message = ModelInputMessage::tool("result", "call-1", "Read").with_is_error(true);
    let tool_json = serde_json::to_value(&tool_message).unwrap();
    assert_eq!(tool_json["role"], json!("tool"));
    assert_eq!(tool_json["toolCallId"], json!("call-1"));
    assert_eq!(tool_json["toolName"], json!("Read"));
    assert_eq!(tool_json["isError"], json!(true));
    let assistant_tool = ModelInputMessage::assistant_with_tool_calls("", vec![call.clone()]);
    let assistant_json = serde_json::to_value(&assistant_tool).unwrap();
    assert_eq!(assistant_json["role"], json!("assistant"));
    assert_eq!(assistant_json["toolCalls"][0]["id"], json!("call-1"));
    assert_eq!(assistant_json["toolCalls"][0]["name"], json!("Read"));
    assert_eq!(
        assistant_json["toolCalls"][0]["input"],
        json!({"file_path": "a"})
    );

    let serialized_enum = serde_json::to_value(ModelRole::Assistant).unwrap();
    assert_eq!(serialized_enum, json!("assistant"));
    assert_eq!(
        serde_json::to_value(witcode_agent::provider::ModelStreamEvent::Start).unwrap(),
        json!({"type": "start"})
    );
    assert_eq!(
        serde_json::to_value(ToolSideEffectScope::UserInteraction).unwrap(),
        json!("userInteraction")
    );
    assert_eq!(
        serde_json::to_value(RiskLevel::Critical).unwrap(),
        json!("critical")
    );
    assert_eq!(
        serde_json::to_value(CollaborationMode::Plan).unwrap(),
        json!("plan")
    );

    // Generated identifiers carry expected prefixes.
    assert!(create_message_id().starts_with("msg_"));
    assert!(create_request_id().starts_with("perm_"));
    assert!(create_turn_id().starts_with("turn_"));
}

#[test]
fn model_usage_merging_and_context_tokens() {
    let mut usage = ModelUsage {
        input_tokens: Some(100),
        output_tokens: Some(20),
        total_tokens: None,
        cache_read_tokens: Some(10),
        cache_write_tokens: Some(5),
        reasoning_tokens: Some(4),
        server_tool_use: Some(witcode_agent::types::ModelServerToolUsage {
            web_search_requests: Some(1),
            web_fetch_requests: Some(2),
        }),
    };
    assert_eq!(usage.total_tokens_value(), 120);
    assert_eq!(usage.input_window_tokens(), Some(100));
    assert_eq!(usage.context_tokens(), Some(120));
    let update = ModelUsage {
        input_tokens: Some(50),
        output_tokens: Some(10),
        total_tokens: Some(60),
        cache_read_tokens: Some(3),
        cache_write_tokens: Some(4),
        reasoning_tokens: Some(2),
        server_tool_use: Some(witcode_agent::types::ModelServerToolUsage {
            web_search_requests: Some(2),
            web_fetch_requests: None,
        }),
    };
    usage.merge_from(&update);
    // Later `Some` fields replace earlier values; absent fields keep old values.
    assert_eq!(usage.input_tokens, Some(50));
    assert_eq!(usage.output_tokens, Some(10));
    assert_eq!(usage.total_tokens, Some(60));
    assert_eq!(usage.cache_read_tokens, Some(3));
    assert_eq!(usage.cache_write_tokens, Some(4));
    assert_eq!(usage.reasoning_tokens, Some(2));
    let server = usage.server_tool_use.as_ref().unwrap();
    assert_eq!(server.web_search_requests, Some(2));
    assert_eq!(server.web_fetch_requests, Some(2));
    assert!(ModelUsage::has_usage(Some(&usage)));
    assert!(!ModelUsage::has_usage(None));
    let mut unchanged = usage.clone();
    unchanged.merge_from(&ModelUsage::default());
    assert_eq!(unchanged, usage);

    let summary = witcode_agent::types::create_model_usage_summary(&[usage.clone(), usage]);
    let summary = summary.expect("summary");
    assert_eq!(summary.model_request_count, 2);
    assert_eq!(summary.input_tokens, 100);
    assert_eq!(summary.output_tokens, 20);
    assert_eq!(summary.total_tokens, 120);
    assert_eq!(summary.cache_read_tokens, 6);
    assert_eq!(summary.cache_write_tokens, 8);
    assert_eq!(summary.reasoning_tokens, 4);
    assert_eq!(summary.web_search_requests, 4);
    assert_eq!(summary.web_fetch_requests, 4);
    assert_eq!(summary.source, "provider");
    assert!(witcode_agent::types::create_model_usage_summary(&[]).is_none());

    let request = witcode_agent::provider::ModelRequest::new("p", "m", Vec::new());
    assert_eq!(request.model_ref(), "p/m");
    let session = create_session_id();
    assert_eq!(session.len(), 36);
}
