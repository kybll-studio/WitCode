mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::*;
use witcode_host::StaticProviderResolver;
use witcode_task_service::{WitCodeTaskService, WitCodeTaskServiceOptions};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_topic_execution_queue_and_mailbox_delivery() {
    let temp = TempDir::new("bot-flow");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![
        MockStep::delayed_text("stopped bot", 800),
        MockStep::delayed_text("running bot", 500),
        MockStep::text("queued bot"),
    ]);
    let transport = RecordingTransport::new();
    let uploader = RecordingUploader::new();
    let mut options = WitCodeTaskServiceOptions::new(paths_for(&temp));
    options.provider_resolver = Some(Arc::new(StaticProviderResolver::new(
        provider.clone(),
        "mock",
        "mock-model",
    )));
    options.bot_message_transport = Some(transport.clone());
    options.bot_attachment_uploader = Some(uploader.clone());
    let service = WitCodeTaskService::with_options(options).expect("service");
    let harness = Harness::new(service.clone(), Duration::from_secs(15)).await;

    // ---- mailbox delivery with injected transport ----------------------
    let delivered = harness
        .call_ok(
            "deliverSessionMessage",
            json!({
                "requestId": "req-1",
                "messageId": "mail-1",
                "fromSessionId": "session-a",
                "toSessionId": "session-b",
                "content": "hello mailbox",
                "createdAt": "2026-01-01T00:00:00Z",
            }),
        )
        .await;
    assert_eq!(
        delivered["status"],
        json!("success"),
        "delivered: {delivered}"
    );
    assert_eq!(delivered["requestId"], json!("req-1"));
    assert_eq!(delivered["messageId"], json!("delivered-msg-1"));
    assert_eq!(delivered["sessionId"], json!("session-b"));
    assert_eq!(transport.call_count(), 1);
    let delivered_again = harness
        .call_ok(
            "deliverSessionMessage",
            json!({
                "requestId": "req-1",
                "messageId": "mail-1",
                "fromSessionId": "session-a",
                "toSessionId": "session-b",
                "content": "hello mailbox",
            }),
        )
        .await;
    assert_eq!(delivered_again["status"], json!("success"));
    assert_eq!(transport.call_count(), 1, "delivery must be idempotent");

    let delivery_ack = harness
        .call_ok(
            "sendSessionMessageDeliveryResult",
            json!({
                "requestId": "req-1",
                "status": "success",
                "messageId": "delivered-msg-1",
                "sessionId": "session-b",
            }),
        )
        .await;
    assert_eq!(delivery_ack, json!(null));
    let bad_status = harness
        .call_raw(
            "sendSessionMessageDeliveryResult",
            json!({ "requestId": "req-1", "status": "done" }),
        )
        .await
        .expect_err("invalid delivery status must fail");
    assert!(bad_status.message().contains("InvalidParams"));

    // ---- bot topic methods on an idle task -----------------------------
    let created = create_mock_task(&harness, &workspace).await;
    let task_id = json_string(&created, "taskId");
    let summaries = harness
        .call_ok(
            "readBotTopicSummaries",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(summaries, json!([]));
    let invalidated = harness
        .call_ok(
            "invalidateBotTopicInputs",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(invalidated, json!(null));
    let idle_execution = harness
        .call_ok(
            "readBotTopicExecution",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(idle_execution, json!(null));
    let idle_block = harness
        .call_ok(
            "getBotGroupTaskBlockReason",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(idle_block, json!(null));

    let source = json!({
        "provider": "feishu",
        "botId": "bot-1",
        "chatId": "chat-1",
        "threadId": "thread-1",
        "authorizationId": "auth-1",
        "senderId": "user-1",
        "senderName": "User One",
        "messageId": "msg-1",
    });

    // ---- submit + stopBotTopicExecution --------------------------------
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    let submitted = harness
        .call_ok(
            "submitBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": "bot-cmd-stop",
                "content": "bot first input",
                "attachments": [{ "type": "file", "path": "/tmp/attachment.txt" }],
                "source": source,
            }),
        )
        .await;
    assert_eq!(
        submitted["status"],
        json!("accepted"),
        "submitted: {submitted}"
    );
    assert_eq!(submitted["commandId"], json!("bot-cmd-stop"));
    assert_eq!(uploader.call_count(), 1);

    let mut execution = json!(null);
    for _ in 0..200 {
        execution = harness
            .call_ok(
                "readBotTopicExecution",
                json!({ "taskId": task_id, "workspacePath": workspace }),
            )
            .await;
        if execution.is_object() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        execution["executionId"],
        json!("bot-cmd-stop"),
        "execution: {execution}"
    );
    assert_eq!(execution["sourceCommandId"], json!("bot-cmd-stop"));

    let block_reason = harness
        .call_ok(
            "getBotGroupTaskBlockReason",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(
        block_reason,
        json!("running"),
        "block reason: {block_reason}"
    );

    let stopped = harness
        .call_ok(
            "stopBotTopicExecution",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "executionId": "bot-cmd-stop",
            }),
        )
        .await;
    assert_eq!(stopped, json!(null));
    let terminal_stop = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing stopped terminal outcome"));
    assert_eq!(terminal_stop["inputId"], json!("bot-cmd-stop"));
    assert_eq!(terminal_stop["outcome"], json!("stopped"));

    // ---- queued input cancellation authorization -----------------------
    let running_submit = harness
        .call_ok(
            "submitBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": "bot-cmd-run",
                "content": "bot running input",
                "source": source,
            }),
        )
        .await;
    assert_eq!(running_submit["status"], json!("accepted"));
    let mut active = false;
    for _ in 0..200 {
        let execution = harness
            .call_ok(
                "readBotTopicExecution",
                json!({ "taskId": task_id, "workspacePath": workspace }),
            )
            .await;
        if execution["executionId"] == json!("bot-cmd-run") {
            active = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(active, "bot-cmd-run should be active");

    let queued_submit = harness
        .call_ok(
            "submitBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": "bot-cmd-queued",
                "content": "bot queued input",
                "source": source,
            }),
        )
        .await;
    assert_eq!(queued_submit["status"], json!("accepted"));

    let unauthorized = harness
        .call_raw(
            "cancelBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": "cancel-x",
                "sourceCommandId": "bot-cmd-queued",
                "actorId": "stranger",
                "ownerId": "owner-1",
                "botId": "bot-1",
                "chatId": "chat-1",
            }),
        )
        .await
        .expect_err("unauthorized cancel must fail");
    assert_eq!(
        unauthorized.message(),
        "Queue cancellation is not authorized"
    );

    let canceled = harness
        .call_ok(
            "cancelBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": "cancel-x",
                "sourceCommandId": "bot-cmd-queued",
                "actorId": "user-1",
                "ownerId": "owner-1",
                "botId": "bot-1",
                "chatId": "chat-1",
            }),
        )
        .await;
    assert_eq!(
        canceled["status"],
        json!("accepted"),
        "canceled: {canceled}"
    );
    assert_eq!(canceled["commandId"], json!("cancel-x"));

    let cancel_again = harness
        .call_raw(
            "cancelBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": "cancel-y",
                "sourceCommandId": "bot-cmd-queued",
                "actorId": "user-1",
                "ownerId": "owner-1",
                "botId": "bot-1",
                "chatId": "chat-1",
            }),
        )
        .await
        .expect_err("already consumed input must fail");
    assert_eq!(cancel_again.message(), "Input is no longer queued");

    let terminal_run = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing bot-cmd-run terminal outcome"));
    assert_eq!(terminal_run["inputId"], json!("bot-cmd-run"));
    assert_eq!(terminal_run["outcome"], json!("succeeded"));
    let unexpected = recv_until(&mut terminal, |_| true, Duration::from_millis(300)).await;
    assert!(
        unexpected.is_none(),
        "cancelled queued bot input must not run"
    );

    let idle_block_after = harness
        .call_ok(
            "getBotGroupTaskBlockReason",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(idle_block_after, json!(null));

    drop(harness);
    drop(service);
    drop(provider);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bot_ports_fail_explicitly_when_not_configured() {
    let temp = TempDir::new("bot-unconfigured");
    let workspace = workspace_dir(&temp, "workspace");
    let service = WitCodeTaskService::new(paths_for(&temp)).expect("service");
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let delivery = harness
        .call_raw(
            "deliverSessionMessage",
            json!({
                "requestId": "req-x",
                "toSessionId": "session-x",
                "content": "hello",
            }),
        )
        .await
        .expect_err("missing transport must fail");
    assert_eq!(
        delivery.message(),
        "Session message transport is not configured"
    );

    let created = create_task_with_provider(&harness, &workspace, "mock", "mock-model").await;
    let task_id = json_string(&created, "taskId");

    // Invalid sources must be rejected at submit time with invalidParams
    // instead of being accepted and later making the host silently Stop.
    let invalid_sources = [
        (
            "unsupported provider",
            json!({
                "provider": "telegram",
                "botId": "bot-1",
                "chatId": "chat-1",
                "threadId": "thread-1",
                "authorizationId": "auth-1",
                "senderId": "user-1",
                "senderName": "User One",
                "messageId": "msg-1",
            }),
        ),
        (
            "whitespace chatId",
            json!({
                "provider": "feishu",
                "botId": "bot-1",
                "chatId": "   ",
                "threadId": "thread-1",
                "authorizationId": "auth-1",
                "senderId": "user-1",
                "senderName": "User One",
                "messageId": "msg-1",
            }),
        ),
        (
            "missing threadId",
            json!({
                "provider": "feishu",
                "botId": "bot-1",
                "chatId": "chat-1",
                "authorizationId": "auth-1",
                "senderId": "user-1",
                "senderName": "User One",
                "messageId": "msg-1",
            }),
        ),
        (
            "missing authorizationId",
            json!({
                "provider": "feishu",
                "botId": "bot-1",
                "chatId": "chat-1",
                "threadId": "thread-1",
                "senderId": "user-1",
                "senderName": "User One",
                "messageId": "msg-1",
            }),
        ),
        (
            "missing messageId",
            json!({
                "provider": "feishu",
                "botId": "bot-1",
                "chatId": "chat-1",
                "threadId": "thread-1",
                "authorizationId": "auth-1",
                "senderId": "user-1",
                "senderName": "User One",
            }),
        ),
    ];
    for (label, source) in invalid_sources {
        let error = harness
            .call_raw(
                "submitBotGroupInput",
                json!({
                    "taskId": task_id,
                    "workspacePath": workspace,
                    "commandId": "bot-cmd-invalid",
                    "content": "hello",
                    "source": source,
                }),
            )
            .await
            .expect_err("invalid bot group source must be rejected");
        let message = error.message().to_string();
        assert!(
            message.contains("InvalidParams") && message.contains("source"),
            "{label}: unexpected error: {message}"
        );
    }

    let submit = harness
        .call_raw(
            "submitBotGroupInput",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "commandId": "bot-cmd-1",
                "content": "hello",
                "attachments": [{ "type": "file", "path": "/tmp/a.txt" }],
                "source": {
                    "provider": "feishu",
                    "botId": "bot-1",
                    "chatId": "chat-1",
                    "threadId": "thread-1",
                    "authorizationId": "auth-1",
                    "senderId": "user-1",
                    "senderName": "User One",
                    "messageId": "msg-1",
                },
            }),
        )
        .await
        .expect_err("missing uploader must fail");
    assert_eq!(
        submit.message(),
        "Bot attachment uploader is not configured"
    );

    drop(harness);
    drop(service);
}
