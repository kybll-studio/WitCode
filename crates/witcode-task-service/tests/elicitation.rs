//! `respondElicitation` task-protocol tests: AskUserQuestion answers are
//! resolved through the same host broker the tool reads, with fail-closed
//! behavior for unknown/foreign requests.

mod support;

use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;

const QUESTION: &str = "Which language should the example use?";

fn ask_user_question_input() -> Json {
    json!({
        "questions": [{
            "question": QUESTION,
            "header": "Language",
            "options": [
                {"label": "Rust", "description": "Rust implementation"},
                {"label": "Go", "description": "Go implementation"}
            ]
        }]
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respond_elicitation_accept_feeds_answers_to_ask_user_question() {
    let temp = TempDir::new("elicitation-accept");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![
        MockStep::tool_call("call-ask", "AskUserQuestion", ask_user_question_input()),
        MockStep::text("thanks for answering"),
    ]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(20)).await;

    let task_id = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let mut stream = harness.listen("onDynamicStreamEvent", json!(task_id)).await;
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "elicit-accept",
                "content": "Ask me which language to use",
            }),
        )
        .await;

    let permission = recv_until(
        &mut stream,
        |event| event["type"] == "permission_request",
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing permission_request for AskUserQuestion"));
    assert_eq!(permission["kind"], json!("AskUserQuestion"));
    let request_id = json_string(&permission, "requestId");
    assert!(!request_id.is_empty());

    // The task snapshot projects the registry pending entry with the
    // normalized questions (value = label) the façade needs.
    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    let pending = snapshot
        .pointer("/runtime/pendingElicitations")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(pending.len(), 1, "snapshot: {snapshot}");
    assert_eq!(pending[0]["requestId"], json!(request_id));
    assert_eq!(pending[0]["questions"][0]["question"], json!(QUESTION));
    assert_eq!(
        pending[0]["questions"][0]["options"][0]["value"],
        json!("Rust")
    );
    assert_eq!(
        pending[0]["questions"][0]["options"][0]["label"],
        json!("Rust")
    );

    let resolved = harness
        .call_ok(
            "respondElicitation",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "requestId": request_id,
                "action": "accept",
                "content": { "answers": { QUESTION: "Rust" } },
            }),
        )
        .await;
    assert_eq!(
        resolved,
        json!(true),
        "accept must resolve the pending elicitation"
    );

    let terminal_event = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|| panic!("missing terminal outcome after elicitation accept"));
    assert_eq!(terminal_event["outcome"], json!("succeeded"));
    assert_eq!(
        provider.call_count(),
        2,
        "tool call + follow-up model round"
    );
    let texts = provider.stream_texts();
    assert_eq!(texts.len(), 2);
    assert!(
        texts[1].contains("Rust"),
        "follow-up model round must receive the answers: {}",
        texts[1]
    );
    assert!(
        texts[1].contains("answered your questions"),
        "tool result must be the AskUserQuestion answers message: {}",
        texts[1]
    );

    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(
        snapshot.pointer("/runtime/pendingElicitations"),
        Some(&json!([])),
        "resolved elicitation must leave no pending state"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respond_elicitation_decline_fails_closed_and_unknown_requests_return_false() {
    let temp = TempDir::new("elicitation-decline");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![
        MockStep::tool_call("call-ask", "AskUserQuestion", ask_user_question_input()),
        MockStep::text("continuing without an answer"),
    ]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(20)).await;

    let task_id = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let mut stream = harness.listen("onDynamicStreamEvent", json!(task_id)).await;
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "elicit-decline",
                "content": "Ask me which language to use",
            }),
        )
        .await;
    let permission = recv_until(
        &mut stream,
        |event| event["type"] == "permission_request",
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing permission_request for AskUserQuestion"));
    let request_id = json_string(&permission, "requestId");

    // Foreign/unknown request ids never resolve anything.
    let unknown = harness
        .call_ok(
            "respondElicitation",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "requestId": "unknown-elicitation-id",
                "action": "accept",
                "content": { "answers": { QUESTION: "Rust" } },
            }),
        )
        .await;
    assert_eq!(unknown, json!(false));
    let foreign_task = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let foreign = harness
        .call_ok(
            "respondElicitation",
            json!({
                "taskId": foreign_task,
                "workspacePath": workspace,
                "requestId": request_id,
                "action": "accept",
                "content": { "answers": { QUESTION: "Rust" } },
            }),
        )
        .await;
    assert_eq!(foreign, json!(false), "answers must never cross tasks");

    let declined = harness
        .call_ok(
            "respondElicitation",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "requestId": request_id,
                "action": "decline",
            }),
        )
        .await;
    assert_eq!(declined, json!(true));

    let terminal_event = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|| panic!("missing terminal outcome after elicitation decline"));
    assert_eq!(
        terminal_event["outcome"],
        json!("succeeded"),
        "a declined elicitation must not fail the turn"
    );
    assert_eq!(provider.call_count(), 2);
    let texts = provider.stream_texts();
    let follow_up = texts.get(1).cloned().unwrap_or_default();
    assert!(
        follow_up.to_lowercase().contains("denied") || follow_up.contains("declined"),
        "follow-up round must report the denial: {follow_up}"
    );

    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(
        snapshot.pointer("/runtime/pendingElicitations"),
        Some(&json!([])),
        "declined elicitation must leave no pending state"
    );
}
