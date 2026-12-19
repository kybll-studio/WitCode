mod common;

use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use common::{
    call_json, call_raw, model_config_for, text_provider_resolver, ServiceHarness, TestDir,
    TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Value as Json};
use witcode_provider::ApiType;
use witcode_provider_services::CreatePersonalProviderInput;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generate_workspace_text_calls_configured_provider_and_validates_params() {
    let dir = TestDir::new("gen-text");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();

    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(
        &["Hello ", "workspace!"],
        12,
        7,
    ))])
    .await;

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let settings = &harness.host.provider_channels.provider_settings;

    let created = settings
        .create_personal_provider(CreatePersonalProviderInput {
            template_id: None,
            provider_name: Some("Local Mock".to_string()),
            locale: None,
            initial_config: None,
        })
        .await
        .expect("create personal provider");
    let provider_id = created["providerId"]
        .as_str()
        .expect("providerId")
        .to_string();
    let overlay = json!({
        "api": {
            "type": "anthropic-messages",
            "baseUrl": format!("{}/v1", server.base_url),
        },
        "access": {
            "type": "api-key",
            "apiKey": "test-key-not-real",
        },
    });
    settings
        .save_personal_provider_overlay(
            &provider_id,
            overlay.as_object().cloned().expect("overlay object"),
            None,
        )
        .await
        .expect("save provider overlay");
    let model_config = serde_json::to_value(model_config_for(ApiType::AnthropicMessages))
        .expect("model config json");
    settings
        .add_personal_model(
            &provider_id,
            "claude-test",
            model_config
                .as_object()
                .cloned()
                .expect("model config object"),
            Some(true),
        )
        .await
        .expect("add personal model");

    // Parameter validation happens before any provider request.
    let missing_selection = call_raw(
        &channel,
        "generateWorkspaceText",
        json!({
            "workspacePath": ws,
            "querySource": "git_commit_message",
            "prompt": "Write a commit",
        }),
    )
    .await
    .expect_err("selection must be required");
    assert_eq!(missing_selection, "invalidParams: selection is required");

    let missing_prompt = call_raw(
        &channel,
        "generateWorkspaceText",
        json!({
            "workspacePath": ws,
            "selection": {"providerId": provider_id, "modelId": "claude-test"},
            "querySource": "git_commit_message",
        }),
    )
    .await
    .expect_err("prompt or messages must be required");
    assert_eq!(
        missing_prompt,
        "invalidParams: prompt or messages is required for generateWorkspaceText"
    );

    let too_large = call_raw(
        &channel,
        "generateWorkspaceText",
        json!({
            "workspacePath": ws,
            "selection": {"providerId": provider_id, "modelId": "claude-test"},
            "querySource": "workspace_prompt",
            "prompt": "Write",
            "maxOutputTokens": 999_999,
        }),
    )
    .await
    .expect_err("maxOutputTokens must respect model limit");
    assert_eq!(
        too_large,
        "invalidParams: maxOutputTokens must not exceed 4096"
    );

    let bad_reasoning = call_raw(
        &channel,
        "generateWorkspaceText",
        json!({
            "workspacePath": ws,
            "selection": {
                "providerId": provider_id,
                "modelId": "claude-test",
                "options": {"reasoningLevel": "ultra"}
            },
            "querySource": "workspace_prompt",
            "prompt": "Write",
        }),
    )
    .await
    .expect_err("reasoning level must be validated");
    assert_eq!(
        bad_reasoning,
        "invalidParams: reasoningLevel `ultra` is not supported by the model"
    );

    let result = call_json(
        &channel,
        "generateWorkspaceText",
        json!({
            "workspacePath": ws,
            "selection": {
                "providerId": provider_id,
                "modelId": "claude-test",
                "options": {"reasoningLevel": "low"}
            },
            "querySource": "git_commit_message",
            "prompt": "  Write a commit  ",
            "maxOutputTokens": 128,
        }),
    )
    .await;
    assert_eq!(result["text"], json!("Hello workspace!"));
    assert_eq!(
        result["selection"],
        json!({
            "providerId": provider_id,
            "modelId": "claude-test",
            "options": {"reasoningLevel": "low"}
        })
    );
    assert_eq!(result["finishReason"], json!("stop"));
    assert_eq!(result["usage"]["inputTokens"], json!(12));
    assert_eq!(result["usage"]["outputTokens"], json!(7));
    assert_eq!(result["usage"]["totalTokens"], json!(19));

    let captured = server.finish().await;
    assert_eq!(captured.len(), 1, "exactly one provider request expected");
    let request = &captured[0];
    assert_eq!(request.body["model"], json!("claude-test"));
    assert_eq!(request.body["messages"][0]["role"], json!("user"));
    assert_eq!(
        request.body["messages"][0]["content"][0]["text"],
        json!("Write a commit")
    );
    // git_commit_message always uses the model's maxOutputTokens limit.
    assert_eq!(request.body["max_tokens"], json!(4096));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_event_sequences_stay_monotonic_across_session_updates() {
    let dir = TestDir::new("seq-monotonic");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-seq-monotonic";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_text_sse(&["first reply"], 10, 2)),
        sse_response(anthropic_text_sse(&["second reply"], 12, 3)),
    ])
    .await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();

    let created = call_json(
        &channel,
        "createSession",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(session_id)
    );

    call_json(
        &channel,
        "sendPrompt",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "content": "first prompt"
        }),
    )
    .await;

    call_json(
        &channel,
        "setModel",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    call_json(
        &channel,
        "setMode",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "mode": "plan"
        }),
    )
    .await;
    call_json(
        &channel,
        "setMode",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "mode": "build"
        }),
    )
    .await;

    call_json(
        &channel,
        "sendPrompt",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "content": "second prompt"
        }),
    )
    .await;

    let events = call_json(
        &channel,
        "readSessionEvents",
        json!({
            "workspacePath": ws,
            "sessionId": session_id
        }),
    )
    .await;
    let events = events.as_array().expect("readSessionEvents array");

    let mut last_seq = 0;
    let mut types = Vec::new();
    for event in events {
        let seq = event["seq"].as_i64().expect("event seq");
        assert!(
            seq > last_seq,
            "session event seq must strictly increase: {last_seq} -> {seq} in {events:#?}"
        );
        last_seq = seq;
        types.push(event["type"].as_str().unwrap_or_default().to_string());
    }
    assert!(types.iter().any(|kind| kind == "session.created"));
    assert!(
        types
            .iter()
            .filter(|kind| *kind == "session.updated")
            .count()
            >= 3,
        "setModel/setMode should append session.updated events: {types:?}"
    );
    assert_eq!(
        types
            .iter()
            .filter(|kind| *kind == "turn.completed")
            .count(),
        2,
        "two completed turns expected: {types:?}"
    );

    // afterSeq / limit pagination over the merged event stream.
    let page = call_json(
        &channel,
        "readSessionEvents",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "afterSeq": 1,
            "limit": 2
        }),
    )
    .await;
    let page = page.as_array().expect("paged events");
    assert_eq!(page.len(), 2);
    assert!(page[0]["seq"].as_i64().unwrap_or(0) > 1);

    // goalSession returns the new response shape with startedTurn=false.
    let goal = call_json(
        &channel,
        "goalSession",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "action": "set",
            "objective": "Finish the task"
        }),
    )
    .await;
    assert!(goal["response"].as_str().unwrap_or("").contains("Goal set"));
    assert_eq!(goal["startedTurn"], json!(false));
    assert!(goal["snapshot"].is_object());

    // queryCommandResult accepts the upstream `{key: {commandId, sessionId?}}` shape.
    let ack = call_json(
        &channel,
        "queryCommandResult",
        json!({
            "workspacePath": ws,
            "key": {"sessionId": session_id, "commandId": "missing-command"}
        }),
    )
    .await;
    assert_eq!(ack, json!("unknown"));

    let captured = server.finish().await;
    assert_eq!(captured.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_upload_read_stat_and_abort_roundtrip() {
    let dir = TestDir::new("attachments");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    // "hello" as base64, with its SHA-256 checksum.
    let data_base64 = "aGVsbG8=";
    let checksum = "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let upload_id = "upload-1";
    let session_id = "ses-attach";

    let begun = call_json(
        &channel,
        "attachmentBeginV4",
        json!({
            "workspacePath": ws,
            "uploadId": upload_id,
            "sessionId": session_id,
            "fileName": "note.txt",
            "mime": "image/png",
            "totalBytes": 5,
            "totalChunks": 1,
            "checksum": checksum
        }),
    )
    .await;
    assert_eq!(begun["state"], json!("staging"));
    assert_eq!(begun["nextChunkIndex"], json!(0));

    let chunked = call_json(
        &channel,
        "attachmentChunkV4",
        json!({
            "workspacePath": ws,
            "uploadId": upload_id,
            "sessionId": session_id,
            "chunkIndex": 0,
            "dataBase64": data_base64
        }),
    )
    .await;
    assert_eq!(chunked["nextChunkIndex"], json!(1));

    let committed = call_json(
        &channel,
        "attachmentCommitV4",
        json!({
            "workspacePath": ws,
            "uploadId": upload_id,
            "sessionId": session_id
        }),
    )
    .await;
    let ref_id = committed["ref"]
        .as_str()
        .expect("attachment ref")
        .to_string();

    let read = call_json(
        &channel,
        "attachmentReadV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "ref": ref_id,
            "offset": 0,
            "limit": 32
        }),
    )
    .await;
    assert_eq!(read["dataBase64"], json!(data_base64));
    assert_eq!(read["mediaType"], json!("image/png"));
    assert_eq!(read["totalBytes"], json!(5));
    assert_eq!(read["nextOffset"], json!(null));

    let preview = call_json(
        &channel,
        "attachmentPreviewSourceV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "ref": ref_id
        }),
    )
    .await;
    assert_eq!(preview["kind"], json!("chunked"));

    let stat = call_json(
        &channel,
        "conversationAttachmentStatV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "ref": ref_id,
            "target": {"messageId": "m1"},
            "attachmentIndex": 0
        }),
    )
    .await;
    assert_eq!(stat["mediaType"], json!("image/png"));
    assert_eq!(stat["totalBytes"], json!(5));

    let conversation_read = call_json(
        &channel,
        "conversationAttachmentReadV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "ref": ref_id,
            "target": {"messageId": "m1"},
            "attachmentIndex": 0,
            "offset": 0,
            "limit": 32
        }),
    )
    .await;
    assert_eq!(conversation_read["dataBase64"], json!(data_base64));

    let aborted = call_raw(
        &channel,
        "attachmentAbortV4",
        json!({
            "workspacePath": ws,
            "uploadId": "never-started",
            "sessionId": session_id
        }),
    )
    .await
    .expect("abort unknown upload is idempotent void");
    assert_eq!(aborted, json!(null));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automation_crud_and_void_toggles_return_expected_shapes() {
    let dir = TestDir::new("automation");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let created = call_json(
        &channel,
        "createAutomation",
        json!({
            "workspacePath": ws,
            "title": "Morning check",
            "prompt": "Check the build",
            "cronExpr": "0 9 * * *",
            "modelSelection": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    let automation_id = created["automationId"]
        .as_str()
        .expect("automationId")
        .to_string();
    assert_eq!(created["title"], json!("Morning check"));
    assert_eq!(created["enabled"], json!(true));

    let listed = call_json(&channel, "listAutomations", json!({"workspacePath": ws})).await;
    let listed = listed.as_array().expect("listAutomations array");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["automationId"], json!(automation_id));

    let all = call_json(&channel, "listAllAutomations", json!({})).await;
    assert_eq!(all.as_array().map(Vec::len), Some(1));

    let updated = call_json(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": automation_id,
            "title": "Evening check",
            "cronExpr": "0 18 * * *"
        }),
    )
    .await;
    assert_eq!(updated["title"], json!("Evening check"));
    assert_eq!(updated["cronExpr"], json!("0 18 * * *"));

    // setAutomationEnabled / restartAutomation are void methods upstream.
    let disabled = call_raw(
        &channel,
        "setAutomationEnabled",
        json!({
            "workspacePath": ws,
            "automationId": automation_id,
            "enabled": false
        }),
    )
    .await
    .expect("setAutomationEnabled should succeed");
    assert_eq!(disabled, json!(null));

    let after_disable = call_json(&channel, "listAutomations", json!({"workspacePath": ws})).await;
    assert_eq!(after_disable[0]["enabled"], json!(false));
    assert_eq!(after_disable[0]["lifecycleStatus"], json!("paused"));

    let restarted = call_raw(
        &channel,
        "restartAutomation",
        json!({
            "workspacePath": ws,
            "automationId": automation_id
        }),
    )
    .await
    .expect("restartAutomation should succeed");
    assert_eq!(restarted, json!(null));
    let after_restart = call_json(&channel, "listAutomations", json!({"workspacePath": ws})).await;
    assert_eq!(after_restart[0]["enabled"], json!(true));
    assert_eq!(after_restart[0]["lifecycleStatus"], json!("active"));

    let runs = call_json(
        &channel,
        "listAutomationRuns",
        json!({"workspacePath": ws, "automationId": automation_id}),
    )
    .await;
    assert_eq!(runs, json!([]));

    let deleted = call_raw(
        &channel,
        "deleteAutomation",
        json!({"workspacePath": ws, "automationId": automation_id}),
    )
    .await
    .expect("deleteAutomation should succeed");
    assert_eq!(deleted, json!(null));

    let after_delete = call_json(&channel, "listAutomations", json!({"workspacePath": ws})).await;
    assert_eq!(after_delete, json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_strict_validation_errors_use_upstream_codes() {
    let dir = TestDir::new("v4-strict");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let resolver = text_provider_resolver("http://127.0.0.1:9", "ses-v4-strict");
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();

    // conversationRowsRangeV4 with residency=resident-only on an unknown session.
    let not_resident = call_raw(
        &channel,
        "conversationRowsRangeV4",
        json!({
            "workspacePath": ws,
            "sessionId": "ses-missing",
            "residency": "resident-only",
            "after": null,
            "limit": 10
        }),
    )
    .await
    .expect_err("non-resident session must fail with proto.sessionNotResident");
    assert_eq!(
        not_resident,
        "session is not resident: ses-missing (proto.sessionNotResident)"
    );

    // Invalid residency value is rejected.
    let bad_residency = call_raw(
        &channel,
        "conversationRowsRangeV4",
        json!({
            "workspacePath": ws,
            "sessionId": "ses-missing",
            "residency": "bogus",
            "after": null,
            "limit": 10
        }),
    )
    .await
    .expect_err("invalid residency must fail");
    assert!(
        bad_residency.contains("residency"),
        "unexpected error: {bad_residency}"
    );

    // conversationFileChangesV4 validates baseLogEpoch first, then baseRevision, then target.
    let created = call_json(
        &channel,
        "createSession",
        json!({
            "workspacePath": ws,
            "sessionId": "ses-v4-strict",
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some("ses-v4-strict")
    );
    let stale_epoch = call_raw(
        &channel,
        "conversationFileChangesV4",
        json!({
            "workspacePath": ws,
            "sessionId": "ses-v4-strict",
            "target": {"rowId": 1, "entityId": "entity-1"},
            "baseRevision": 99,
            "baseLogEpoch": "epoch-1"
        }),
    )
    .await
    .expect_err("epoch mismatch must fail");
    assert!(
        stale_epoch.contains("proto.staleLogEpoch"),
        "unexpected error: {stale_epoch}"
    );

    // goalSession validates objective for set/replace.
    let missing_objective = call_raw(
        &channel,
        "goalSession",
        json!({
            "workspacePath": ws,
            "sessionId": "ses-missing",
            "action": "set"
        }),
    )
    .await
    .expect_err("set without objective must fail");
    assert!(
        missing_objective.contains("objective"),
        "unexpected error: {missing_objective}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_workflow_crud_and_attachment_limit_validation() {
    let dir = TestDir::new("workflows");
    let workspace = dir.path().join("workspace");
    let workflows_dir = workspace.join(".witcode").join("workflows");
    std::fs::create_dir_all(&workflows_dir).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let workflow_source = "/* witcode-workflow\ndescription: \"Demo workflow\"\nwhenToUse: \"Testing saved workflows\"\nargs:\n  target:\n    type: string\n    description: \"Target name\"\n    required: true\n*/\nexport default async function run() { return 1; }\n";
    std::fs::write(workflows_dir.join("demo.dwf.ts"), workflow_source).unwrap();

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let listed = call_json(
        &channel,
        "listSavedWorkflows",
        json!({"workspacePath": ws, "scope": "project"}),
    )
    .await;
    let workflows = listed["workflows"].as_array().expect("workflows array");
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0]["name"], json!("demo"));
    assert_eq!(workflows[0]["description"], json!("Demo workflow"));
    assert_eq!(workflows[0]["args"]["target"]["type"], json!("string"));
    assert_eq!(listed["invalid"], json!([]));

    let fetched = call_json(
        &channel,
        "getSavedWorkflow",
        json!({"workspacePath": ws, "name": "demo", "scope": "project"}),
    )
    .await;
    assert_eq!(fetched["ok"], json!(true));
    assert_eq!(fetched["meta"]["description"], json!("Demo workflow"));
    assert!(fetched["script"]
        .as_str()
        .unwrap_or("")
        .contains("export default"));

    let updated = call_json(
        &channel,
        "updateSavedWorkflowMeta",
        json!({
            "workspacePath": ws,
            "name": "demo",
            "scope": "project",
            "meta": {
                "description": "Updated workflow",
                "args": {
                    "target": {"type": "string", "required": true}
                }
            }
        }),
    )
    .await;
    assert_eq!(updated["ok"], json!(true));
    let after_update = call_json(
        &channel,
        "getSavedWorkflow",
        json!({"workspacePath": ws, "name": "demo", "scope": "project"}),
    )
    .await;
    assert_eq!(
        after_update["meta"]["description"],
        json!("Updated workflow")
    );

    let runs = call_json(
        &channel,
        "listSavedWorkflowRuns",
        json!({"workspacePath": ws, "name": "demo"}),
    )
    .await;
    assert_eq!(runs, json!({"runs": []}));

    let deleted = call_json(
        &channel,
        "deleteSavedWorkflow",
        json!({"workspacePath": ws, "name": "demo", "scope": "project"}),
    )
    .await;
    assert_eq!(deleted["ok"], json!(true));
    assert!(!workflows_dir.join("demo.dwf.ts").exists());
    let after_delete = call_json(
        &channel,
        "getSavedWorkflow",
        json!({"workspacePath": ws, "name": "demo", "scope": "project"}),
    )
    .await;
    assert_eq!(after_delete["ok"], json!(false));

    let bad = call_raw(
        &channel,
        "attachmentBeginV4",
        json!({
            "workspacePath": ws,
            "uploadId": "u1",
            "sessionId": "s1",
            "fileName": "x.bin",
            "mime": "application/octet-stream",
            "totalBytes": 30_000_000,
            "totalChunks": 1,
            "checksum": "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        }),
    )
    .await
    .expect_err("oversized upload must be rejected");
    assert!(bad.contains("20 MiB"), "unexpected error: {bad}");
}
