#![allow(clippy::result_large_err)]

mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::json;

use common::{
    build_runtime, build_runtime_with, default_config, read_contract, test_usage, text_message,
    tool_call, FakeCompactor, FakeProvider, FakeStore, FakeTools, Script, ScriptedApproval,
};
use witcode_agent::cancel::CancelToken;
use witcode_agent::context::EnvInfo;
use witcode_agent::error::CoreErrorType;
use witcode_agent::events::SessionEventType;
use witcode_agent::permission::{PermissionDecision, PermissionResult};
use witcode_agent::provider::ModelStreamEvent;
use witcode_agent::runtime::{AgentConfig, TurnRequest};
use witcode_agent::tool::ToolExecutionOutput;
use witcode_agent::turn::{TurnAttachment, TurnAttachmentType, TurnResultType};
use witcode_agent::types::{ModelInputMessage, ModelRole, ModelToolContract};

#[tokio::test]
async fn single_turn_text_returns_final_message_and_events() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text(
        "Hello from the model",
    )]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let approval = ScriptedApproval::allow();
    let (runtime, sink, _) = build_runtime(provider.clone(), tools, approval, default_config());

    let outcome = runtime
        .run_turn(TurnRequest::new("Hi there"))
        .await
        .expect("turn should succeed");

    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "Hello from the model");
    assert_eq!(outcome.steps, 1);
    assert_eq!(outcome.tool_call_count, 0);
    assert_eq!(outcome.usage_total_tokens, 15);
    assert!(outcome.error.is_none());
    let usage = outcome.usage.expect("usage summary");
    assert_eq!(usage.model_request_count, 1);
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.output_tokens, 5);
    assert_eq!(usage.total_tokens, 15);

    assert_eq!(provider.call_count.load(Ordering::SeqCst), 1);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].provider_id, "witcode");
    assert_eq!(requests[0].model_id, "default");
    let last = requests[0].messages.last().expect("user message");
    assert_eq!(last.role, ModelRole::User);
    assert_eq!(text_message(last), "Hi there");

    let events = sink.events();
    let types: Vec<SessionEventType> = events.iter().map(|event| event.event_type).collect();
    assert_eq!(
        types,
        vec![
            SessionEventType::TurnStarted,
            SessionEventType::UserMessage,
            SessionEventType::ModelRequest,
            SessionEventType::ModelComplete,
            SessionEventType::AssistantMessage,
            SessionEventType::TurnComplete,
        ]
    );
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.sequence_number, index as u64);
        assert_eq!(event.session_id, runtime.config().session_id);
        assert_eq!(event.trace_id, outcome.trace_id);
        assert_eq!(event.turn_id.as_deref(), Some(outcome.turn_id.as_str()));
    }
    let started = &events[0].payload;
    assert_eq!(started["isFirstMessage"], json!(true));
    assert_eq!(started["turnNumber"], json!(1));
    assert_eq!(started["input"], json!("Hi there"));
    let complete = events.last().unwrap();
    assert_eq!(complete.payload["response"], json!("Hello from the model"));
    assert_eq!(complete.payload["resultType"], json!("success"));
    assert_eq!(complete.payload["tokenCount"], json!(15));
    assert_eq!(complete.payload["toolCallCount"], json!(0));
    assert_eq!(complete.payload["historyRoundCount"], json!(1));

    let history = runtime.history_snapshot();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, ModelRole::User);
    assert_eq!(history[1].role, ModelRole::Assistant);
    assert_eq!(text_message(&history[1]), "Hello from the model");
}

#[tokio::test]
async fn tool_call_with_approval_executes_and_continues_generation() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call("call-1", "Read", json!({"file_path": "a.txt"}))],
        ),
        Script::text("Done reading the file."),
    ]));
    let tools = Arc::new(FakeTools::new(vec![
        read_contract("Read", true, true),
        read_contract("Write", false, false),
    ]));
    let approval = ScriptedApproval::ask(vec![PermissionResult::allow()]);
    let config = AgentConfig {
        permission_mode: witcode_agent::types::CollaborationMode::Build,
        max_steps: 5,
        ..default_config()
    };
    let (runtime, sink, _) =
        build_runtime(provider.clone(), tools.clone(), approval.clone(), config);

    let outcome = runtime
        .run_turn(TurnRequest::new("read a.txt"))
        .await
        .expect("turn should succeed");

    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "Done reading the file.");
    assert_eq!(outcome.steps, 2);
    assert_eq!(outcome.tool_call_count, 1);
    assert_eq!(provider.call_count.load(Ordering::SeqCst), 2);
    assert_eq!(approval.check_count.load(Ordering::SeqCst), 1);
    assert_eq!(approval.request_count.load(Ordering::SeqCst), 1);

    let invocations = tools.invocations();
    assert_eq!(invocations.len(), 1);
    assert_eq!(invocations[0].tool_call_id, "call-1");
    assert_eq!(invocations[0].name, "Read");
    assert_eq!(invocations[0].input, json!({"file_path": "a.txt"}));

    // Second model request must contain the assistant tool call and tool result.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second_messages = &requests[1].messages;
    let assistant_idx = second_messages
        .iter()
        .position(|message| message.role == ModelRole::Assistant)
        .expect("assistant tool-call message");
    let assistant = &second_messages[assistant_idx];
    let calls = assistant.tool_calls.as_ref().expect("assistant tool calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call-1");
    let tool_message = &second_messages[assistant_idx + 1];
    assert_eq!(tool_message.role, ModelRole::Tool);
    assert_eq!(tool_message.tool_call_id.as_deref(), Some("call-1"));
    assert_eq!(tool_message.tool_name.as_deref(), Some("Read"));
    assert!(text_message(tool_message).starts_with("executed Read:"));
    assert_eq!(tool_message.is_error, None);

    let types: Vec<SessionEventType> = sink
        .events()
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    for expected in [
        SessionEventType::ToolCallScheduled,
        SessionEventType::PermissionRequested,
        SessionEventType::PermissionResolved,
        SessionEventType::ToolCallStarted,
        SessionEventType::ToolCallResult,
        SessionEventType::ToolBatchComplete,
        SessionEventType::ModelComplete,
    ] {
        assert!(types.contains(&expected), "missing event {expected:?}");
    }
    let requested = &sink.of_type(SessionEventType::PermissionRequested)[0].payload;
    assert_eq!(requested["toolCallId"], json!("call-1"));
    assert_eq!(requested["toolName"], json!("Read"));
    assert_eq!(requested["riskLevel"], json!("medium"));
    let resolved = &sink.of_type(SessionEventType::PermissionResolved)[0].payload;
    assert_eq!(resolved["decision"], json!("allow"));
    let started = &sink.of_type(SessionEventType::ToolCallStarted)[0].payload;
    assert_eq!(started["readOnly"], json!(true));
    assert_eq!(started["sideEffectScope"], json!("none"));
    let result = &sink.of_type(SessionEventType::ToolCallResult)[0].payload;
    assert_eq!(result["result"]["success"], json!(true));
    assert!(result["result"]["content"]
        .as_str()
        .unwrap()
        .starts_with("executed Read:"));
    let batch = &sink.of_type(SessionEventType::ToolBatchComplete)[0].payload;
    assert_eq!(batch["successCount"], json!(1));
    assert_eq!(batch["errorCount"], json!(0));
    assert_eq!(batch["toolCallIds"], json!(["call-1"]));
}

#[tokio::test]
async fn approval_modify_rewrites_tool_input() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call(
                "call-mod",
                "Write",
                json!({"file_path": "original.txt", "content": "x"}),
            )],
        ),
        Script::text("written"),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Write", false, false)]));
    let mut modified = PermissionResult::allow();
    modified.decision = PermissionDecision::Modify;
    modified.modified_input = Some(json!({"file_path": "modified.txt", "content": "x"}));
    let approval = ScriptedApproval::ask(vec![modified]);
    let (runtime, sink, _) = build_runtime(provider, tools.clone(), approval, default_config());

    let outcome = runtime
        .run_turn(TurnRequest::new("write file"))
        .await
        .expect("turn should succeed");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    let invocations = tools.invocations();
    assert_eq!(invocations.len(), 1);
    assert_eq!(
        invocations[0].input,
        json!({"file_path": "modified.txt", "content": "x"})
    );
    let resolved = &sink.of_type(SessionEventType::PermissionResolved)[0].payload;
    assert_eq!(resolved["decision"], json!("modify"));
    assert_eq!(
        resolved["modifiedInput"],
        json!({"file_path": "modified.txt", "content": "x"})
    );
}

#[tokio::test]
async fn approval_static_deny_skips_tool_execution_and_feeds_error_back_to_model() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "need tool",
            vec![tool_call("call-deny", "Write", json!({}))],
        ),
        Script::text("Understood, I won't write."),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Write", false, false)]));
    let approval = ScriptedApproval::deny("denied by policy");
    let (runtime, sink, _) = build_runtime(
        provider.clone(),
        tools.clone(),
        approval.clone(),
        default_config(),
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("write"))
        .await
        .expect("denied tool call still completes the turn");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "Understood, I won't write.");
    assert_eq!(outcome.tool_call_count, 1);
    assert!(tools.invocations().is_empty());
    assert_eq!(approval.request_count.load(Ordering::SeqCst), 0);

    let denied = sink.of_type(SessionEventType::PermissionDenied);
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].payload["toolCallId"], json!("call-deny"));
    assert_eq!(denied[0].payload["reason"], json!("denied by policy"));

    let result = &sink.of_type(SessionEventType::ToolCallResult)[0].payload;
    assert_eq!(result["result"]["success"], json!(false));
    assert_eq!(
        result["result"]["error"]["type"],
        json!("permission_denied")
    );
    assert_eq!(
        result["result"]["error"]["code"],
        json!("PERMISSION_DENIED")
    );
    assert_eq!(result["result"]["content"], json!("denied by policy"));
    let batch = &sink.of_type(SessionEventType::ToolBatchComplete)[0].payload;
    assert_eq!(batch["errorCount"], json!(1));

    let requests = provider.requests();
    let second_messages = &requests[1].messages;
    let tool_message = second_messages
        .iter()
        .find(|message| message.role == ModelRole::Tool)
        .expect("tool result message");
    assert_eq!(tool_message.is_error, Some(true));
    assert_eq!(text_message(tool_message), "denied by policy");
    assert_eq!(tool_message.tool_call_id.as_deref(), Some("call-deny"));
}

#[tokio::test]
async fn approval_ask_deny_resolves_and_skips_tool_execution() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call(
                "call-ask-deny",
                "Bash",
                json!({"command": "rm -rf x"}),
            )],
        ),
        Script::text("ok"),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Bash", false, false)]));
    let approval = ScriptedApproval::ask(vec![PermissionResult::deny("user said no")]);
    let (runtime, sink, _) =
        build_runtime(provider, tools.clone(), approval.clone(), default_config());

    let outcome = runtime
        .run_turn(TurnRequest::new("run command"))
        .await
        .expect("turn should complete");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert!(tools.invocations().is_empty());
    assert_eq!(approval.request_count.load(Ordering::SeqCst), 1);
    let resolved = &sink.of_type(SessionEventType::PermissionResolved)[0].payload;
    assert_eq!(resolved["decision"], json!("deny"));
    assert_eq!(resolved["reason"], json!("user said no"));
    let result = &sink.of_type(SessionEventType::ToolCallResult)[0].payload;
    assert_eq!(result["result"]["content"], json!("user said no"));
    assert_eq!(result["result"]["success"], json!(false));
}

#[tokio::test]
async fn pre_cancelled_turn_completes_as_cancelled_without_calling_provider() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text("should not be used")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let (runtime, sink, _) = build_runtime(
        provider.clone(),
        tools,
        ScriptedApproval::allow(),
        default_config(),
    );

    let cancel = CancelToken::new();
    cancel.cancel();
    let outcome = runtime
        .run_turn(TurnRequest::new("hello").with_cancel(cancel))
        .await
        .expect("cancellation is a normal turn outcome");
    assert_eq!(outcome.result_type, TurnResultType::Cancelled);
    assert_eq!(outcome.response, "");
    assert_eq!(outcome.steps, 0);
    assert_eq!(provider.call_count.load(Ordering::SeqCst), 0);
    let types: Vec<SessionEventType> = sink
        .events()
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    assert!(types.contains(&SessionEventType::TurnComplete));
    assert!(!types.contains(&SessionEventType::TurnError));
    assert!(!types.contains(&SessionEventType::ModelRequest));
    let complete = &sink.of_type(SessionEventType::TurnComplete)[0].payload;
    assert_eq!(complete["resultType"], json!("cancelled"));
}

#[tokio::test]
async fn cancel_during_model_stream_emits_turn_complete_cancelled() {
    let provider = Arc::new(FakeProvider::new(vec![Script::CancelDuringStream {
        chunk: "partial chunk".to_string(),
    }]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let (runtime, sink, _) =
        build_runtime(provider, tools, ScriptedApproval::allow(), default_config());

    let outcome = runtime
        .run_turn(TurnRequest::new("cancel me"))
        .await
        .expect("cancelled turn returns Ok(outcome)");
    assert_eq!(outcome.result_type, TurnResultType::Cancelled);
    let streaming = sink.of_type(SessionEventType::ModelStreaming);
    assert_eq!(streaming.len(), 1);
    assert_eq!(streaming[0].payload["kind"], json!("text_delta"));
    assert_eq!(streaming[0].payload["delta"], json!("partial chunk"));
    let types: Vec<SessionEventType> = sink
        .events()
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    assert!(!types.contains(&SessionEventType::ModelComplete));
    assert!(!types.contains(&SessionEventType::TurnError));
    let complete = &sink.of_type(SessionEventType::TurnComplete)[0].payload;
    assert_eq!(complete["resultType"], json!("cancelled"));
}

#[tokio::test]
async fn cancel_during_permission_request_skips_tool_and_returns_cancelled() {
    let provider = Arc::new(FakeProvider::new(vec![Script::tools(
        "",
        vec![tool_call("call-cancel", "Write", json!({"file_path": "x"}))],
    )]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Write", false, false)]));
    let cancel = CancelToken::new();
    let approval = ScriptedApproval::ask(vec![PermissionResult::allow()]);
    *approval.cancel_on_request.lock().unwrap() = Some(cancel.clone());
    let (runtime, sink, _) = build_runtime(provider, tools.clone(), approval, default_config());

    let outcome = runtime
        .run_turn(TurnRequest::new("write").with_cancel(cancel))
        .await
        .expect("cancelled turn returns outcome");
    assert_eq!(outcome.result_type, TurnResultType::Cancelled);
    assert!(tools.invocations().is_empty());
    assert!(sink.of_type(SessionEventType::PermissionRequested).len() == 1);
    let types: Vec<SessionEventType> = sink
        .events()
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    assert!(!types.contains(&SessionEventType::ToolCallStarted));
    assert!(!types.contains(&SessionEventType::TurnError));
}

#[tokio::test]
async fn cancel_during_tool_execution_returns_cancelled() {
    let provider = Arc::new(FakeProvider::new(vec![Script::tools(
        "",
        vec![tool_call(
            "call-slow",
            "Bash",
            json!({"command": "sleep 10"}),
        )],
    )]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Bash", false, false)]));
    let cancel = CancelToken::new();
    *tools.cancel_on_execute.lock().unwrap() = Some(cancel.clone());
    let (runtime, sink, _) =
        build_runtime(provider, tools, ScriptedApproval::allow(), default_config());

    let outcome = runtime
        .run_turn(TurnRequest::new("run").with_cancel(cancel))
        .await
        .expect("cancelled turn returns outcome");
    assert_eq!(outcome.result_type, TurnResultType::Cancelled);
    let types: Vec<SessionEventType> = sink
        .events()
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    assert!(!types.contains(&SessionEventType::ToolCallResult));
    assert!(!types.contains(&SessionEventType::TurnError));
    assert!(types.contains(&SessionEventType::TurnComplete));
}

#[tokio::test]
async fn max_steps_terminates_with_error_max_turns() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call("call-1", "Read", json!({"file_path": "a"}))],
        ),
        Script::tools(
            "",
            vec![tool_call("call-2", "Read", json!({"file_path": "b"}))],
        ),
        Script::text("should never be requested"),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Read", true, true)]));
    let config = AgentConfig {
        max_steps: 2,
        ..default_config()
    };
    let (runtime, sink, _) = build_runtime(
        provider.clone(),
        tools.clone(),
        ScriptedApproval::allow(),
        config,
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("loop forever"))
        .await
        .expect("max steps is a normal turn completion");
    assert_eq!(outcome.result_type, TurnResultType::ErrorMaxTurns);
    assert_eq!(outcome.steps, 2);
    assert_eq!(outcome.tool_call_count, 2);
    assert_eq!(provider.call_count.load(Ordering::SeqCst), 2);
    assert_eq!(tools.invocations().len(), 2);
    let complete = &sink.of_type(SessionEventType::TurnComplete)[0].payload;
    assert_eq!(complete["resultType"], json!("error_max_turns"));
    assert!(sink.of_type(SessionEventType::TurnError).is_empty());
}

#[tokio::test]
async fn streaming_deltas_are_forwarded_with_part_ids() {
    let finish_usage = test_usage(12, 8);
    let provider = Arc::new(FakeProvider::new(vec![Script::text("Hello world")
        .streaming(vec![
            ModelStreamEvent::Start,
            ModelStreamEvent::TextStart {
                id: "part-1".to_string(),
                provider_replay: None,
            },
            ModelStreamEvent::TextDelta {
                id: Some("part-1".to_string()),
                text: "Hello".to_string(),
                provider_replay: None,
            },
            ModelStreamEvent::TextDelta {
                id: Some("part-1".to_string()),
                text: " world".to_string(),
                provider_replay: None,
            },
            ModelStreamEvent::TextEnd {
                id: "part-1".to_string(),
                provider_replay: None,
            },
            ModelStreamEvent::Finish {
                finish_reason: "stop".to_string(),
                provider_metadata: None,
                usage: finish_usage,
                signed_reasoning_reset: None,
            },
        ])]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let (runtime, sink, _) =
        build_runtime(provider, tools, ScriptedApproval::allow(), default_config());

    let outcome = runtime
        .run_turn(TurnRequest::new("stream"))
        .await
        .expect("turn succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    let streaming = sink.of_type(SessionEventType::ModelStreaming);
    let kinds: Vec<&str> = streaming
        .iter()
        .map(|event| event.payload["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "start",
            "text_start",
            "text_delta",
            "text_delta",
            "text_end",
            "finish"
        ]
    );
    let deltas: String = streaming
        .iter()
        .filter(|event| event.payload["kind"] == json!("text_delta"))
        .map(|event| event.payload["delta"].as_str().unwrap())
        .collect();
    assert_eq!(deltas, "Hello world");
    let assistant_id = streaming[0].payload["assistantMessageId"]
        .as_str()
        .expect("assistant message id");
    assert!(streaming
        .iter()
        .all(|event| event.payload["assistantMessageId"] == json!(assistant_id)));
    assert_eq!(streaming[1].payload["partId"], json!("part-1"));
    assert_eq!(streaming[2].payload["partId"], json!("part-1"));
    assert_eq!(streaming[5].payload["done"], json!(true));
    assert_eq!(streaming[0].payload["done"], json!(false));
}

#[tokio::test]
async fn provider_retryable_error_retries_within_policy_and_succeeds() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::retryable_error("rate limited"),
        Script::retryable_error("temporary 503"),
        Script::text("recovered"),
    ]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let mut config = default_config();
    config.model_retry.max_attempts = 3;
    let (runtime, sink, _) =
        build_runtime(provider.clone(), tools, ScriptedApproval::allow(), config);

    let outcome = runtime
        .run_turn(TurnRequest::new("retry please"))
        .await
        .expect("third attempt succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "recovered");
    assert_eq!(provider.call_count.load(Ordering::SeqCst), 3);
    let errors = sink.of_type(SessionEventType::ModelError);
    assert_eq!(errors.len(), 2);
    assert_eq!(errors[0].payload["retryable"], json!(true));
    assert_eq!(errors[0].payload["error"]["type"], json!("model_error"));
    assert_eq!(errors[0].payload["error"]["message"], json!("rate limited"));
    assert_eq!(sink.of_type(SessionEventType::ModelComplete).len(), 1);
    assert!(sink.of_type(SessionEventType::TurnError).is_empty());
}

#[tokio::test]
async fn provider_non_retryable_error_fails_turn() {
    let provider = Arc::new(FakeProvider::new(vec![Script::fatal_error("bad request")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let (runtime, sink, _) = build_runtime(
        provider.clone(),
        tools,
        ScriptedApproval::allow(),
        default_config(),
    );

    let error = runtime
        .run_turn(TurnRequest::new("hello"))
        .await
        .expect_err("fatal provider error should fail");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(error.message.contains("bad request"));
    assert_eq!(provider.call_count.load(Ordering::SeqCst), 1);
    let model_errors = sink.of_type(SessionEventType::ModelError);
    assert_eq!(model_errors.len(), 1);
    assert_eq!(model_errors[0].payload["retryable"], json!(false));
    let turn_errors = sink.of_type(SessionEventType::TurnError);
    assert_eq!(turn_errors.len(), 1);
    assert_eq!(
        turn_errors[0].payload["turnPhase"],
        json!("awaiting_model_response")
    );
    assert_eq!(
        turn_errors[0].payload["error"]["type"],
        json!("model_error")
    );
    assert!(sink.of_type(SessionEventType::TurnComplete).is_empty());
}

#[tokio::test]
async fn provider_retry_exhaustion_fails_after_max_attempts() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::retryable_error("fail 1"),
        Script::retryable_error("fail 2"),
        Script::retryable_error("fail 3"),
    ]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let mut config = default_config();
    config.model_retry.max_attempts = 2;
    let (runtime, sink, _) =
        build_runtime(provider.clone(), tools, ScriptedApproval::allow(), config);

    let error = runtime
        .run_turn(TurnRequest::new("hello"))
        .await
        .expect_err("exhausted retries should fail the turn");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert_eq!(provider.call_count.load(Ordering::SeqCst), 2);
    let model_errors = sink.of_type(SessionEventType::ModelError);
    assert_eq!(model_errors.len(), 2);
    assert_eq!(sink.of_type(SessionEventType::TurnError).len(), 1);
    assert!(sink.of_type(SessionEventType::TurnComplete).is_empty());
}

#[tokio::test]
async fn token_budget_exceeding_terminates_with_error_max_budget() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text_with_usage(
        "expensive answer",
        test_usage(8, 5),
    )]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let config = AgentConfig {
        max_total_tokens: Some(10),
        ..default_config()
    };
    let (runtime, sink, _) = build_runtime(provider, tools, ScriptedApproval::allow(), config);

    let outcome = runtime
        .run_turn(TurnRequest::new("budget"))
        .await
        .expect("budget exhaustion returns an outcome");
    assert_eq!(outcome.result_type, TurnResultType::ErrorMaxBudget);
    assert_eq!(outcome.response, "expensive answer");
    assert_eq!(outcome.usage_total_tokens, 13);
    let complete = &sink.of_type(SessionEventType::TurnComplete)[0].payload;
    assert_eq!(complete["resultType"], json!("error_max_budget"));
}

#[tokio::test]
async fn tool_call_budget_terminates_with_error_max_tool_calls() {
    let provider = Arc::new(FakeProvider::new(vec![Script::tools(
        "",
        vec![
            tool_call("call-1", "Read", json!({"file_path": "a"})),
            tool_call("call-2", "Read", json!({"file_path": "b"})),
        ],
    )]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Read", true, true)]));
    let config = AgentConfig {
        max_tool_calls: Some(1),
        ..default_config()
    };
    let (runtime, sink, _) =
        build_runtime(provider, tools.clone(), ScriptedApproval::allow(), config);

    let outcome = runtime
        .run_turn(TurnRequest::new("read both"))
        .await
        .expect("tool call budget returns an outcome");
    assert_eq!(outcome.result_type, TurnResultType::ErrorMaxToolCalls);
    assert_eq!(outcome.tool_call_count, 0);
    assert!(tools.invocations().is_empty());
    assert!(sink.of_type(SessionEventType::ToolCallScheduled).is_empty());
    let complete = &sink.of_type(SessionEventType::TurnComplete)[0].payload;
    assert_eq!(complete["resultType"], json!("error_max_tool_calls"));
}

#[tokio::test]
async fn tool_business_failure_is_reported_as_error_tool_message() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call("call-fail", "Bash", json!({"command": "false"}))],
        ),
        Script::text("The command failed."),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Bash", false, false)]));
    tools.with_outcome("Bash", Ok(ToolExecutionOutput::failure("exit code 1")));
    let (runtime, sink, _) = build_runtime(
        provider.clone(),
        tools,
        ScriptedApproval::allow(),
        default_config(),
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("run false"))
        .await
        .expect("turn succeeds despite tool failure");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    let result = &sink.of_type(SessionEventType::ToolCallResult)[0].payload;
    assert_eq!(result["result"]["success"], json!(false));
    assert_eq!(result["result"]["content"], json!("exit code 1"));
    let batch = &sink.of_type(SessionEventType::ToolBatchComplete)[0].payload;
    assert_eq!(batch["errorCount"], json!(1));
    assert_eq!(batch["successCount"], json!(0));
    let second_messages = &provider.requests()[1].messages;
    let tool_message = second_messages
        .iter()
        .find(|message| message.role == ModelRole::Tool)
        .unwrap();
    assert_eq!(tool_message.is_error, Some(true));
    assert_eq!(text_message(tool_message), "exit code 1");
}

#[tokio::test]
async fn tool_executor_error_emits_tool_call_error_and_continues() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call(
                "call-err",
                "Read",
                json!({"file_path": "missing"}),
            )],
        ),
        Script::text("Sorry, file missing."),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Read", true, true)]));
    tools.with_outcome(
        "Read",
        Err(witcode_agent::error::CoreError::tool_execution_failed(
            "Read",
            Some("ENOENT"),
        )),
    );
    let (runtime, sink, _) = build_runtime(
        provider.clone(),
        tools,
        ScriptedApproval::allow(),
        default_config(),
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("read missing"))
        .await
        .expect("turn continues after tool executor error");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    let errors = sink.of_type(SessionEventType::ToolCallError);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].payload["toolCallId"], json!("call-err"));
    let second_messages = &provider.requests()[1].messages;
    let tool_message = second_messages
        .iter()
        .find(|message| message.role == ModelRole::Tool)
        .unwrap();
    assert_eq!(tool_message.is_error, Some(true));
    assert!(text_message(tool_message).starts_with("Tool execution failed: Read:"));
}

#[tokio::test]
async fn parallel_safe_tools_share_schedule_group() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![
                tool_call("call-a", "Read", json!({"file_path": "a"})),
                tool_call("call-b", "Read", json!({"file_path": "b"})),
                tool_call("call-c", "Write", json!({"file_path": "c"})),
            ],
        ),
        Script::text("all done"),
    ]));
    let tools = Arc::new(FakeTools::new(vec![
        read_contract("Read", true, true),
        read_contract("Write", false, false),
    ]));
    let (runtime, sink, _) = build_runtime(
        provider,
        tools.clone(),
        ScriptedApproval::allow(),
        default_config(),
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("batch"))
        .await
        .expect("turn succeeds");
    assert_eq!(outcome.tool_call_count, 3);
    assert_eq!(tools.invocations().len(), 3);

    let scheduled = sink.of_type(SessionEventType::ToolCallScheduled);
    assert_eq!(scheduled.len(), 3);
    let schedule = &scheduled[0].payload["schedule"];
    assert_eq!(
        schedule["parallelGroups"],
        json!([["call-a", "call-b"], ["call-c"]])
    );
    assert_eq!(
        schedule["executionOrder"],
        json!(["call-a", "call-b", "call-c"])
    );
    assert_eq!(scheduled[0].payload["canRunParallel"], json!(true));
    assert_eq!(scheduled[0].payload["parallelGroupIndex"], json!(0));
    assert_eq!(scheduled[1].payload["parallelGroupIndex"], json!(0));
    assert_eq!(scheduled[2].payload["canRunParallel"], json!(false));
    assert_eq!(scheduled[2].payload["parallelGroupIndex"], json!(1));

    let batch = &sink.of_type(SessionEventType::ToolBatchComplete)[0].payload;
    assert_eq!(batch["successCount"], json!(3));
    assert_eq!(batch["errorCount"], json!(0));
}

#[tokio::test]
async fn provider_executed_tool_calls_do_not_enter_local_tool_pipeline() {
    let mut native_call = tool_call("native-1", "WebSearch", json!({"query": "witcode"}));
    native_call.provider_executed = Some(true);
    let provider = Arc::new(FakeProvider::new(vec![Script::tools(
        "searching",
        vec![native_call],
    )]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("WebSearch", true, true)]));
    let (runtime, sink, _) = build_runtime(
        provider.clone(),
        tools.clone(),
        ScriptedApproval::allow(),
        default_config(),
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("search"))
        .await
        .expect("turn succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "searching");
    assert_eq!(outcome.tool_call_count, 0);
    assert!(tools.invocations().is_empty());
    assert!(sink.of_type(SessionEventType::ToolCallScheduled).is_empty());
    assert_eq!(provider.call_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn context_reminders_are_announced_once_and_attachments_are_wrapped() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::text("first answer"),
        Script::text("second answer"),
    ]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let mut config = default_config();
    config.provider_id = "anthropic".to_string();
    config.model_id = "claude-test".to_string();
    config.context.env_info = EnvInfo::basic("/work/project");
    config.context.current_date = Some("2026-12-16".to_string());
    config.announce_context = true;

    let sink = Arc::new(common::FakeSink::default());
    let deps = witcode_agent::runtime::AgentRuntimeDeps {
        provider: provider.clone(),
        tools,
        approval: ScriptedApproval::allow(),
        event_sink: sink.clone(),
        store: None,
        compactor: None,
    };
    let runtime = witcode_agent::runtime::AgentRuntime::new(deps, config);

    let attachment = TurnAttachment {
        attachment_type: TurnAttachmentType::File,
        path: Some("/work/project/notes.txt".to_string()),
        content: Some("line one\nline two".to_string()),
        source_kind: None,
        message_count: None,
        filename: Some("notes.txt".to_string()),
        mime_type: None,
        size_bytes: None,
    };
    let outcome = runtime
        .run_turn(TurnRequest::new("explain").with_attachments(vec![attachment]))
        .await
        .expect("first turn succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);

    let first_messages = &provider.requests()[0].messages;
    // Three system messages: CLI prefix (no cache), stable (ephemeral), dynamic (ephemeral, "\n\n" prefix).
    assert_eq!(first_messages[0].role, ModelRole::System);
    assert!(first_messages[0].cache_control.is_none());
    assert!(text_message(&first_messages[0]).contains("You are WitCode"));
    assert_eq!(first_messages[1].role, ModelRole::System);
    assert_eq!(
        first_messages[1].cache_control.as_ref().unwrap().cache_type,
        "ephemeral"
    );
    assert_eq!(first_messages[2].role, ModelRole::System);
    assert_eq!(
        first_messages[2].cache_control.as_ref().unwrap().cache_type,
        "ephemeral"
    );
    assert!(text_message(&first_messages[2]).starts_with("\n\n"));

    // Then reminders: environment, model, date, user input, prompt attachment.
    let env_message = &first_messages[3];
    assert_eq!(env_message.role, ModelRole::User);
    let env_text = text_message(env_message);
    assert!(env_text.starts_with("<system-reminder>\n"));
    assert!(env_text.ends_with("\n</system-reminder>"));
    assert!(env_text.contains("# Environment"));
    assert!(env_text.contains("Primary working directory: /work/project"));

    let model_text = text_message(&first_messages[4]);
    assert_eq!(
        model_text,
        "<system-reminder>\nYou are powered by the model named anthropic/claude-test.\n</system-reminder>"
    );
    let date_text = text_message(&first_messages[5]);
    assert_eq!(
        date_text,
        "<system-reminder>\nToday's date is 2026-12-16.\n</system-reminder>"
    );
    let user_text = text_message(&first_messages[6]);
    assert_eq!(user_text, "explain");
    let attachment_call = text_message(&first_messages[7]);
    assert!(attachment_call.starts_with("<system-reminder>\nCalled the Read tool"));
    assert!(attachment_call.contains("{\"file_path\":\"notes.txt\"}"));
    assert!(attachment_call.ends_with("</system-reminder>"));
    let attachment_result = text_message(&first_messages[8]);
    assert!(attachment_result.starts_with("<system-reminder>\nResult of calling the Read tool:"));
    assert!(
        attachment_result.contains("1\tline one\n2\tline two"),
        "attachment result was: {attachment_result:?}"
    );
    assert!(attachment_result.ends_with("</system-reminder>"));

    // Second turn should not repeat the announcements.
    let outcome2 = runtime
        .run_turn(TurnRequest::new("follow up"))
        .await
        .expect("second turn succeeds");
    assert_eq!(outcome2.result_type, TurnResultType::Success);
    let second_request = &provider.requests()[1].messages;
    let reminder_count = second_request
        .iter()
        .filter(|message| {
            message.role == ModelRole::User
                && text_message(message).starts_with("<system-reminder>")
        })
        .count();
    // Only the first turn's reminder messages (env, model, date, 2 attachment bodies) remain in history.
    assert_eq!(reminder_count, 5);
    assert_eq!(text_message(second_request.last().unwrap()), "follow up");
}

#[tokio::test]
async fn history_is_persisted_through_context_store() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call("call-1", "Read", json!({"file_path": "a"}))],
        ),
        Script::text("done"),
        Script::text("later"),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Read", true, true)]));
    let store = Arc::new(FakeStore::default());
    let (runtime, _sink, store) = build_runtime_with(
        provider.clone(),
        tools,
        ScriptedApproval::allow(),
        default_config(),
        Some(store),
        None,
    );
    let store = store.unwrap();

    let outcome = runtime
        .run_turn(TurnRequest::new("read"))
        .await
        .expect("turn succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(store.loaded_calls.load(Ordering::SeqCst), 1);
    // user, assistant tool call, tool result, final assistant.
    assert_eq!(store.messages().len(), 4);
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 4);
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 0);
    let roles: Vec<ModelRole> = store
        .messages()
        .iter()
        .map(|message| message.role)
        .collect();
    assert_eq!(
        roles,
        vec![
            ModelRole::User,
            ModelRole::Assistant,
            ModelRole::Tool,
            ModelRole::Assistant,
        ]
    );

    // A new runtime sharing the same store loads history from the store.
    let provider2 = Arc::new(FakeProvider::new(vec![Script::text("loaded")]));
    let tools2 = Arc::new(FakeTools::new(Vec::new()));
    let (runtime2, _, _) = build_runtime_with(
        provider2.clone(),
        tools2,
        ScriptedApproval::allow(),
        default_config(),
        Some(store.clone()),
        None,
    );
    let outcome2 = runtime2
        .run_turn(TurnRequest::new("second"))
        .await
        .expect("second turn succeeds");
    assert_eq!(outcome2.result_type, TurnResultType::Success);
    let request_messages = &provider2.requests()[0].messages;
    let user_texts: Vec<String> = request_messages
        .iter()
        .filter(|message| message.role == ModelRole::User)
        .map(text_message)
        .collect();
    assert_eq!(user_texts, vec!["read".to_string(), "second".to_string()]);
    assert_eq!(store.messages().len(), 6);
}

#[tokio::test]
async fn auto_compact_trigger_replaces_history_and_emits_lifecycle_events() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text(
        "answer after compact",
    )]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let store = Arc::new(FakeStore::with_messages(vec![
        ModelInputMessage::user("old user message with lots of content to estimate"),
        ModelInputMessage::assistant("old assistant message with lots of content"),
    ]));
    let compactor = Arc::new(FakeCompactor::static_replacement("summary body"));
    let mut config = default_config();
    config.compact.enabled = Some(true);
    config.compact.context_window = Some(1_000);
    config.compact.max_output_tokens = Some(200);
    config.microcompact.enabled = Some(false);
    // threshold = effective (1000 - max(200,21000)? reserve=min(200,max(21000,80))=200 => 800) - 13000 => 0
    let (runtime, sink, _store) = build_runtime_with(
        provider.clone(),
        tools,
        ScriptedApproval::allow(),
        config,
        Some(store.clone()),
        Some(compactor.clone()),
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("continue"))
        .await
        .expect("turn succeeds after compacting");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    let calls = compactor.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].session_id, runtime.config().session_id);
    assert_eq!(
        calls[0].trigger,
        witcode_agent::compact::CompactTrigger::Auto
    );
    assert!(calls[0].pre_compact_token_count > 0);
    drop(calls);

    let types: Vec<SessionEventType> = sink
        .events()
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    let started_pos = types
        .iter()
        .position(|event| *event == SessionEventType::CompactStarted)
        .expect("compact started");
    let boundary_pos = types
        .iter()
        .position(|event| *event == SessionEventType::CompactBoundary)
        .expect("compact boundary");
    let completed_pos = types
        .iter()
        .position(|event| *event == SessionEventType::CompactCompleted)
        .expect("compact completed");
    assert!(started_pos < boundary_pos && boundary_pos < completed_pos);
    let boundary = &sink.of_type(SessionEventType::CompactBoundary)[0].payload;
    assert_eq!(boundary["trigger"], json!("auto"));
    assert_eq!(boundary["phase"], json!("pre_request"));
    assert_eq!(boundary["compactReason"], json!("context_limit"));
    let completed = &sink.of_type(SessionEventType::CompactCompleted)[0].payload;
    assert_eq!(completed["status"], json!("completed"));
    assert_eq!(completed["trigger"], json!("auto"));
    assert!(completed["postCompactTokenCount"].is_number());

    // Store replaced with compacted history plus appended user input.
    assert!(store.replace_calls.load(Ordering::SeqCst) >= 1);
    let final_messages = &provider.requests()[0].messages;
    let history_texts: Vec<String> = final_messages
        .iter()
        .skip(3) // skip 3 system messages
        .map(text_message)
        .collect();
    assert!(history_texts[0].starts_with("[compacted summary] summary body"));
    assert!(history_texts.iter().any(|text| text == "continue"));
}

#[tokio::test]
async fn auto_compact_failure_emits_failed_event_and_turn_continues() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text("still works")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let store = Arc::new(FakeStore::with_messages(vec![
        ModelInputMessage::user("old user"),
        ModelInputMessage::assistant("old assistant"),
    ]));
    let compactor = Arc::new(FakeCompactor::new(|_| {
        Err(witcode_agent::error::CoreError::storage(
            "compaction model down",
        ))
    }));
    let mut config = default_config();
    config.compact.enabled = Some(true);
    config.compact.context_window = Some(1_000);
    config.compact.max_output_tokens = Some(200);
    config.microcompact.enabled = Some(false);
    let (runtime, sink, _) = build_runtime_with(
        provider,
        tools,
        ScriptedApproval::allow(),
        config,
        Some(store),
        Some(compactor),
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("hello"))
        .await
        .expect("compaction failure does not abort the turn");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    let failed = sink.of_type(SessionEventType::CompactFailed);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].payload["reason"], json!("compaction model down"));
    assert_eq!(failed[0].payload["status"], json!("failed"));
    assert!(sink.of_type(SessionEventType::CompactBoundary).is_empty());
}

#[tokio::test]
async fn microcompaction_clears_old_tool_results_before_request() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text("ok")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let mut config = default_config();
    config.microcompact.enabled = Some(true);
    config.microcompact.threshold_tokens = Some(1);
    config.microcompact.keep_recent_tool_results = Some(1);
    config.microcompact.min_token_savings = Some(1);
    config.microcompact.compactable_tool_names = Some(vec!["Read".to_string()]);
    let mut initial = Vec::new();
    for index in 0..3 {
        initial.push(ModelInputMessage::assistant_with_tool_calls(
            "",
            vec![tool_call(
                &format!("call-{index}"),
                "Read",
                json!({"file_path": format!("{index}.txt")}),
            )],
        ));
        initial.push(ModelInputMessage::tool(
            format!("large tool result number {index} ").repeat(30),
            format!("call-{index}"),
            "Read",
        ));
    }
    let store = Arc::new(FakeStore::with_messages(initial));
    let (runtime, sink, _) = build_runtime_with(
        provider,
        tools,
        ScriptedApproval::allow(),
        config,
        Some(store.clone()),
        None,
    );

    let outcome = runtime
        .run_turn(TurnRequest::new("hi"))
        .await
        .expect("turn succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    let boundaries = sink.of_type(SessionEventType::MicrocompactBoundary);
    assert_eq!(boundaries.len(), 1);
    assert_eq!(boundaries[0].payload["trigger"], json!("token_pressure"));
    assert_eq!(
        boundaries[0].payload["strategy"],
        json!("local_tool_result_clear")
    );
    assert_eq!(
        boundaries[0].payload["clearedToolCallIds"],
        json!(["call-0", "call-1"])
    );
    assert_eq!(boundaries[0].payload["keptToolCallIds"], json!(["call-2"]));
    assert_eq!(boundaries[0].payload["clearedMessageCount"], json!(2));
    let stored = store.messages();
    let cleared = stored
        .iter()
        .filter(|message| text_message(message) == "[Old tool result content cleared]")
        .count();
    assert_eq!(cleared, 2);
    assert!(stored
        .iter()
        .any(|message| text_message(message).contains("large tool result number 2")));
}

#[tokio::test]
async fn max_steps_defaults_to_fifty_and_handles_multiple_tool_rounds() {
    let mut contracts: Vec<ModelToolContract> = vec![read_contract("Read", true, true)];
    assert_eq!(contracts.len(), 1);
    contracts.push(read_contract("Edit", false, false));
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools("", vec![tool_call("c1", "Read", json!({"file_path": "a"}))]),
        Script::tools("", vec![tool_call("c2", "Edit", json!({"file_path": "a"}))]),
        Script::text("final"),
    ]));
    let tools = Arc::new(FakeTools::new(contracts));
    let mut config = default_config();
    config.max_steps = 50;
    let (runtime, _sink, _) = build_runtime(provider, tools, ScriptedApproval::allow(), config);

    let outcome = runtime
        .run_turn(TurnRequest::new("do work"))
        .await
        .expect("multi-round turn succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.steps, 3);
    assert_eq!(outcome.tool_call_count, 2);
    assert_eq!(outcome.response, "final");

    // Usage is accumulated across all model requests.
    let usage = outcome.usage.expect("usage");
    assert_eq!(usage.model_request_count, 3);
    assert_eq!(usage.total_tokens, 75);
}

#[tokio::test]
async fn total_tokens_reminder_is_injected_per_turn_when_enabled() {
    let enabled_provider = Arc::new(FakeProvider::new(vec![Script::text("enabled")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let mut enabled = default_config();
    enabled.total_tokens_reminder = true;
    enabled.total_tokens_used = Some(12_345);
    let (runtime, _sink, _) = build_runtime(
        enabled_provider.clone(),
        tools.clone(),
        ScriptedApproval::allow(),
        enabled,
    );
    runtime
        .run_turn(TurnRequest::new("remind me"))
        .await
        .expect("turn succeeds");

    let reminder = enabled_provider.requests()[0]
        .messages
        .iter()
        .map(text_message)
        .find(|text| text.contains("<total_tokens>"))
        .expect("reminder message present");
    assert!(reminder.starts_with("<system-reminder>\n"));
    assert!(reminder.contains("<total_tokens>14987655 tokens left</total_tokens>"));
    assert!(reminder.ends_with("</system-reminder>"));

    let disabled_provider = Arc::new(FakeProvider::new(vec![Script::text("disabled")]));
    let (runtime, _sink, _) = build_runtime(
        disabled_provider.clone(),
        tools,
        ScriptedApproval::allow(),
        default_config(),
    );
    runtime
        .run_turn(TurnRequest::new("no reminder"))
        .await
        .expect("turn succeeds");
    assert!(disabled_provider.requests()[0]
        .messages
        .iter()
        .all(|message| !text_message(message).contains("<total_tokens>")));
}

#[tokio::test]
async fn total_tokens_reminder_decrements_within_a_turn() {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools("", vec![tool_call("c1", "Read", json!({"file_path": "a"}))]),
        Script::text_with_usage("done", test_usage(0, 0)),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract("Read", true, true)]));
    let config = AgentConfig {
        total_tokens_reminder: true,
        total_tokens_used: Some(1_000_000),
        ..default_config()
    };
    let (runtime, _sink, _) =
        build_runtime(provider.clone(), tools, ScriptedApproval::allow(), config);

    runtime
        .run_turn(TurnRequest::new("read a"))
        .await
        .expect("turn succeeds");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    // First request sees only the host-supplied session usage.
    let first = requests[0]
        .messages
        .iter()
        .map(text_message)
        .find(|text| text.contains("<total_tokens>"))
        .expect("first reminder");
    assert!(first.contains("<total_tokens>14000000 tokens left</total_tokens>"));
    // Second request additionally subtracts the first request's 30 tokens.
    let second = requests[1]
        .messages
        .iter()
        .map(text_message)
        .find(|text| text.contains("<total_tokens>"))
        .expect("second reminder");
    assert!(second.contains("<total_tokens>13999970 tokens left</total_tokens>"));
}

#[tokio::test]
async fn reply_language_is_injected_in_system_prompt_and_per_request_reminder() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text("好的。")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let approval = ScriptedApproval::allow();
    let mut config = default_config();
    config.context.reply_language = Some("zh-CN".to_string());
    let (runtime, _sink, _) = build_runtime(provider.clone(), tools, approval, config);

    let outcome = runtime
        .run_turn(TurnRequest::new("hello"))
        .await
        .expect("turn should succeed");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "好的。");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let messages = &requests[0].messages;
    let system_text = messages
        .iter()
        .filter(|message| message.role == ModelRole::System)
        .map(text_message)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(system_text.contains("# Reply Language"));
    assert!(system_text.contains("preferred reply language is: 简体中文"));
    assert!(system_text.contains("Never switch to another language mid-response"));
    assert!(system_text.contains("must NOT change the language of your reply"));

    // The per-request reminder trails the request (after history) so the last
    // word before generation anchors the preferred language.
    let last = messages.last().expect("last request message");
    assert_eq!(last.role, ModelRole::User);
    let last_text = text_message(last);
    assert!(last_text.starts_with("<system-reminder>\n# Reply Language"));
    assert!(last_text.contains("Always write all user-facing prose in 简体中文"));
    assert!(last_text.contains("before, between, and after tool calls"));

    // Request-scoped: the reminder is never persisted in conversation history.
    let history = runtime.history_snapshot();
    assert_eq!(history.len(), 2);
    assert!(history
        .iter()
        .all(|message| !text_message(message).contains("# Reply Language")));
}
