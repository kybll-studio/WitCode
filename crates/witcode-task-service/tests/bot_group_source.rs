mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use witcode_host::StaticProviderResolver;
use witcode_task_service::{WitCodeTaskService, WitCodeTaskServiceOptions};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_group_input_propagates_source_command_and_bot_group_source_to_turn_intent() {
    let temp = TempDir::new("bot-group-source");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![MockStep::text("bot reply")]);
    let mut options = WitCodeTaskServiceOptions::new(paths_for(&temp));
    options.provider_resolver = Some(Arc::new(StaticProviderResolver::new(
        provider.clone(),
        "mock",
        "mock-model",
    )));
    let service = WitCodeTaskService::with_options(options).expect("service");
    let harness = Harness::new(service.clone(), Duration::from_secs(15)).await;

    let created = create_mock_task(&harness, &workspace).await;
    let task_id = json_string(&created, "taskId");
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;

    let source = json!({
        "provider": "feishu",
        "botId": "bot-1",
        "chatId": "chat-1",
        "threadId": "thread-1",
        "authorizationId": "auth-1",
        "senderId": "user-1",
        "senderName": "Alice",
        "messageId": "msg-1",
        "mentionedBot": true
    });
    let command_id = "bot-cmd-source";
    let submitted = harness
        .call_ok(
            "submitBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": command_id,
                "content": "bot source input",
                "source": source,
            }),
        )
        .await;
    assert_eq!(
        submitted["status"],
        json!("accepted"),
        "submitted: {submitted}"
    );
    assert_eq!(submitted["commandId"], json!(command_id));

    let terminal_event = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|| panic!("missing terminal outcome for {command_id}"));
    assert_eq!(terminal_event["inputId"], json!(command_id));
    assert_eq!(terminal_event["outcome"], json!("succeeded"));

    // The host turn's `turn_started.intent` is projected into the shared V4
    // runtime snapshot. Both intent fields only appear when the task-service
    // passed `PendingInput.bot_group_source` + `source_command_id` into
    // `AgentTurnRequest`.
    let snapshot = service
        .v4_runtime()
        .snapshot(&task_id)
        .await
        .expect("v4 snapshot");
    let snapshot_value: Json = serde_json::to_value(&snapshot).expect("snapshot json");
    let rows = snapshot_value
        .pointer("/rows/window")
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("missing rows window: {snapshot_value}"));
    let user_row = rows
        .iter()
        .find(|row| {
            row["kind"] == json!("userInput") && row["sourceCommandId"] == json!(command_id)
        })
        .unwrap_or_else(|| panic!("missing user input row for {command_id}: {snapshot_value}"));
    assert_eq!(user_row["text"], json!("bot source input"));
    assert_eq!(user_row["botGroupSource"]["botId"], json!("bot-1"));
    assert_eq!(user_row["botGroupSource"]["provider"], json!("feishu"));
    assert_eq!(user_row["botGroupSource"]["chatId"], json!("chat-1"));
    assert_eq!(user_row["botGroupSource"]["threadId"], json!("thread-1"));
    assert_eq!(
        user_row["botGroupSource"]["authorizationId"],
        json!("auth-1")
    );
    assert_eq!(user_row["botGroupSource"]["messageId"], json!("msg-1"));
    assert_eq!(user_row["botGroupSource"]["senderId"], json!("user-1"));

    drop(harness);
    drop(service);
    drop(provider);
}
