mod support;

use std::sync::Arc;

use serde_json::{json, Value as Json};
use support::*;

fn minimal_create_params(workspace: &str, session_id: &str) -> Json {
    json!({
        "workspacePath": workspace,
        "sessionId": session_id
    })
}

type PersistedSessionColumns = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

#[tokio::test]
async fn create_session_immediate_snapshot_runtime_and_persistence() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let (bridge, runtime) = with_bridge();
    let env = TestEnv::new(dir.path(), |options| {
        options.v4_bridge = bridge_option(&bridge);
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;

    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);
    let expected_selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"));
    let snapshot = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-identity-1",
                "sessionId": "sess_custom_1",
                "mode": "build",
                "model": selection,
                "thoughtLevel": "high",
                "sessionTraceId": "trace-1"
            }),
        )
        .await
        .expect("createSession");

    // Protocol envelope.
    assert_eq!(
        snapshot["protocol"],
        json!({ "name": "WitCode Protocol", "version": 1 })
    );
    // Session info.
    let session = &snapshot["session"];
    assert_eq!(session["sessionId"], json!("sess_custom_1"));
    assert_eq!(
        session["workspace"],
        json!({
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-identity-1",
            "workspaceKey": "ws-identity-1"
        })
    );
    assert_eq!(session["sessionKind"], json!("interactive"));
    assert_eq!(session["title"], json!("New session"));
    assert_eq!(session["titleSource"], json!("default"));
    assert_eq!(session["mode"], json!("build"));
    assert_eq!(session["status"], json!("idle"));
    assert_eq!(session["model"], expected_selection);
    assert_eq!(session["traceId"], json!("trace-1"));
    assert!(session.get("parentSessionId").is_none());
    let created_at = session["createdAt"].as_i64().expect("createdAt");
    let updated_at = session["updatedAt"].as_i64().expect("updatedAt");
    assert!(created_at > 0);
    assert_eq!(created_at, updated_at);

    // Settings: catalog-backed model availability + thought levels.
    let settings = &snapshot["settings"];
    let available = settings["model"]["available"].as_array().unwrap();
    assert_eq!(available.len(), 2);
    assert_eq!(
        available[0]["ref"],
        json!({ "providerId": "witcode", "modelId": "glm-4.6" })
    );
    assert_eq!(settings["model"]["current"], expected_selection);
    assert_eq!(
        settings["model"]["lastUsed"],
        json!({ "providerId": "witcode", "modelId": "glm-4.6" })
    );
    assert_eq!(settings["thoughtLevel"]["enabled"], json!(true));
    assert_eq!(settings["thoughtLevel"]["current"], json!("high"));
    assert_eq!(settings["thoughtLevel"]["defaultLevel"], json!("medium"));
    assert_eq!(
        settings["thoughtLevel"]["available"],
        json!([
            { "value": "low", "label": "low" },
            { "value": "medium", "label": "medium" },
            { "value": "high", "label": "high" }
        ])
    );
    assert_eq!(settings["mode"], json!({ "current": "build" }));
    assert_eq!(settings["permission"], json!({ "mode": "build" }));

    // Projection + runtime.
    assert_eq!(
        snapshot["projection"],
        json!({
            "sessionId": "sess_custom_1",
            "status": "idle",
            "mode": "build",
            "turnCount": 0,
            "totalTokenCount": 0,
            "contextUsed": 0,
            "contextWindow": 0,
            "pendingPermissions": [],
            "activeToolCalls": [],
            "backgroundJobs": []
        })
    );
    assert_eq!(
        snapshot["runtime"],
        json!({
            "eventSeq": 1,
            "stateRevision": 2,
            "pendingRequestIds": []
        })
    );
    assert_eq!(snapshot["messages"], json!([]));
    assert_eq!(snapshot["todos"], json!([]));
    assert_eq!(snapshot["todoGroups"], json!([]));
    assert_eq!(snapshot["slashCommands"].as_array().unwrap().len(), 4);

    // Workspace + conversation directories exist (createSession creates them).
    assert!(workspace.is_dir());
    assert!(env.paths.conversation_workspace_dir().is_dir());

    // Workspace runtime was implicitly initialized for the identity workspace key.
    let identity = env
        .call(
            "getWorkspaceRuntimeIdentity",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-identity-1" }),
        )
        .await
        .expect("runtime identity");
    assert_eq!(identity["workspaceKey"], json!("ws-identity-1"));
    assert_eq!(identity["generation"], json!(1));
    assert_eq!(
        identity["identity"],
        json!(format!("ws-identity-1:1:{}", std::process::id()))
    );

    // V4 runtime received the createSession host command with the full config.
    let v4 = runtime_snapshot_json(&runtime, "sess_custom_1")
        .await
        .expect("V4 session created");
    assert_eq!(v4["sessionId"], json!("sess_custom_1"));
    assert_eq!(v4["config"]["mode"], json!("build"));
    assert_eq!(v4["config"]["provider"], json!("witcode"));
    assert_eq!(v4["config"]["model"], json!("glm-4.6"));
    assert_eq!(v4["config"]["thought"], json!("high"));
    assert_eq!(v4["config"]["modelSelection"], expected_selection);

    // SQLite rows follow the upstream session schema and entries.
    {
        let conn = open_session_db(&env.paths);
        let (
            title,
            title_source,
            task_type,
            directory,
            workspace_id,
            trace_id,
            parent_id,
            time_deleted,
        ): PersistedSessionColumns = conn
            .query_row(
                "select title, title_source, task_type, directory, workspace_id, trace_id, parent_id, time_deleted \
                 from session where id = ?1",
                ["sess_custom_1"],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .expect("session row");
        assert_eq!(title, "New session");
        assert_eq!(title_source, "default");
        assert_eq!(task_type, "interactive");
        assert_eq!(directory, workspace_str);
        assert_eq!(workspace_id.as_deref(), Some("ws-identity-1"));
        assert_eq!(trace_id.as_deref(), Some("trace-1"));
        assert_eq!(parent_id, None);
        assert_eq!(time_deleted, None);

        let permission: String = conn
            .query_row(
                "select permission from session where id = ?1",
                ["sess_custom_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&permission).unwrap(),
            json!({ "mode": "build" })
        );

        let model_data: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/model_selection'",
                ["sess_custom_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&model_data).unwrap(),
            json!({ "modelSelection": expected_selection })
        );
        let entry_id: String = conn
            .query_row(
                "select id from session_entry where session_id = ?1 and type = 'runtime/model_selection'",
                ["sess_custom_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(entry_id, "sess_custom_1:runtime-model-selection");

        let execution_data: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/execution_state'",
                ["sess_custom_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&execution_data).unwrap(),
            json!({ "mode": "build", "planEnabled": false })
        );

        let (event_type, seq, payload): (String, i64, String) = conn
            .query_row(
                "select type, seq, payload from witcode_session_events where session_id = ?1",
                ["sess_custom_1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(event_type, "session.created");
        assert_eq!(seq, 1);
        assert_eq!(
            serde_json::from_str::<Json>(&payload).unwrap(),
            json!({ "mode": "build", "contextWindow": 0 })
        );
    }

    // readSession returns the snapshot; modelAvailability "current" filters the catalog.
    let read = env
        .call(
            "readSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-identity-1",
                "sessionId": "sess_custom_1"
            }),
        )
        .await
        .expect("readSession");
    assert_eq!(read["session"]["sessionId"], json!("sess_custom_1"));
    let current_models = read["settings"]["model"]["available"].as_array().unwrap();
    assert_eq!(current_models.len(), 1);
    assert_eq!(
        current_models[0]["ref"],
        json!({ "providerId": "witcode", "modelId": "glm-4.6" })
    );
    assert_eq!(read["settings"]["model"]["current"], expected_selection);
    assert_eq!(read["runtime"]["eventSeq"], json!(1));
    assert_eq!(read["runtime"]["stateRevision"], json!(2));

    // Delivery kind is validated, persisted in runtime meta, and reflected in snapshots.
    let error = env
        .call(
            "readSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-identity-1",
                "sessionId": "sess_custom_1",
                "deliveryKind": "carrier-pigeon"
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    let with_delivery = env
        .call(
            "readSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-identity-1",
                "sessionId": "sess_custom_1",
                "deliveryKind": "desktop-continuous",
                "messageLimit": 10
            }),
        )
        .await
        .expect("readSession with deliveryKind");
    assert_eq!(
        with_delivery["runtime"]["deliveryKind"],
        json!("desktop-continuous")
    );
    {
        let conn = open_session_db(&env.paths);
        let delivery_kind: Option<String> = conn
            .query_row(
                "select delivery_kind from witcode_session_runtime where session_id = ?1",
                ["sess_custom_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delivery_kind.as_deref(), Some("desktop-continuous"));
    }

    // readSessionMessages and readSessionEvents on the fresh session.
    let target = identity_target(&workspace_str, "ws-identity-1", "sess_custom_1");
    let messages = env
        .call("readSessionMessages", target.clone())
        .await
        .expect("readSessionMessages");
    assert_eq!(messages, json!([]));
    let events = env
        .call("readSessionEvents", target.clone())
        .await
        .expect("readSessionEvents");
    let events = events.as_array().expect("events array");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["sessionId"], json!("sess_custom_1"));
    assert_eq!(events[0]["seq"], json!(1));
    assert_eq!(events[0]["type"], json!("session.created"));
    assert_eq!(events[0]["traceId"], json!("trace-1"));
    assert_eq!(
        events[0]["payload"],
        json!({ "mode": "build", "contextWindow": 0 })
    );
    assert!(events[0]["eventId"].as_str().unwrap().starts_with("evt_"));
    assert!(events[0]["timestamp"].as_i64().unwrap() > 0);
    assert!(events[0].get("deliveryKind").is_none());

    // Cursor filtering over the event log.
    let after = env
        .call(
            "readSessionEvents",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-identity-1", "sessionId": "sess_custom_1", "afterSeq": 1 }),
        )
        .await
        .unwrap();
    assert_eq!(after, json!([]));
    let limited = env
        .call(
            "readSessionEvents",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-identity-1", "sessionId": "sess_custom_1", "limit": 1 }),
        )
        .await
        .unwrap();
    assert_eq!(limited.as_array().unwrap().len(), 1);
    let error = env
        .call(
            "readSessionEvents",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-identity-1", "sessionId": "sess_custom_1", "afterSeq": -1 }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");

    // listSessions returns the session info with persisted projection status.
    let list = env
        .call(
            "listSessions",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-identity-1", "limit": 50 }),
        )
        .await
        .expect("listSessions");
    let list = list.as_array().expect("list array");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["sessionId"], json!("sess_custom_1"));
    assert_eq!(
        list[0]["workspace"],
        json!({
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-identity-1",
            "workspaceKey": "ws-identity-1"
        })
    );
    assert_eq!(list[0]["sessionKind"], json!("interactive"));
    assert_eq!(list[0]["title"], json!("New session"));
    assert_eq!(list[0]["titleSource"], json!("default"));
    assert_eq!(list[0]["mode"], json!("build"));
    assert_eq!(list[0]["status"], json!("idle"));
    assert_eq!(list[0]["model"], expected_selection);
    assert_eq!(list[0]["createdAt"], json!(created_at));
    assert_eq!(list[0]["updatedAt"], json!(updated_at));
    assert_eq!(list[0]["traceId"], json!("trace-1"));

    // list filters: different workspace directory is empty; sessionIds narrows.
    let other_workspace = dir.join("unrelated").to_string_lossy().to_string();
    let other = env
        .call("listSessions", json!({ "workspacePath": other_workspace }))
        .await
        .unwrap();
    assert_eq!(other, json!([]));
    let by_id = env
        .call(
            "listSessions",
            json!({ "sessionIds": ["sess_custom_1", "missing"] }),
        )
        .await
        .unwrap();
    assert_eq!(by_id.as_array().unwrap().len(), 1);
    let by_missing_id = env
        .call("listSessions", json!({ "sessionIds": ["missing"] }))
        .await
        .unwrap();
    assert_eq!(by_missing_id, json!([]));
    let error = env
        .call("listSessions", json!({ "limit": 0 }))
        .await
        .unwrap_err();
    assert_code(&error, "-32602");

    // Duplicate sessionId is rejected; persisted rows (even after close) still collide.
    let error = env
        .call(
            "createSession",
            minimal_create_params(&workspace_str, "sess_custom_1"),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert_eq!(error.message(), "sessionId already exists");

    // Default session id allocation uses `sess_<uuid>`.
    let generated = env
        .call("createSession", minimal_create_params(&workspace_str, ""))
        .await;
    // Empty sessionId string is rejected as invalid params (non-empty schema).
    let generated_error = generated.unwrap_err();
    assert_code(&generated_error, "-32602");
    let generated = env
        .call("createSession", json!({ "workspacePath": workspace_str }))
        .await
        .expect("createSession with generated id");
    let generated_id = generated["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(generated_id.starts_with("sess_"), "got {generated_id}");
    assert!(generated_id.len() > 10);
    assert_eq!(generated["session"]["title"], json!("New session"));

    // Validation errors for create params.
    let error = env
        .call(
            "createSession",
            json!({ "workspacePath": workspace_str, "mode": "warp" }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert!(error.message().contains("mode must be one of"));
    let error = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "model": { "providerId": "witcode", "modelId": "glm-4.6", "extra": true }
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert!(error.message().contains("model"));
    let error = env
        .call(
            "createSession",
            json!({ "workspacePath": workspace_str, "persistence": "lazy" }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    let error = env
        .call(
            "createSession",
            json!({ "workspacePath": workspace_str, "sessionId": "sess_bad_import", "importedHistory": { "source": "mystery" } }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert!(error
        .message()
        .contains("Unsupported importedHistory.source"));

    // Calls on an unknown session surface explicit session errors.
    let error = env
        .call("readSession", task_target(&workspace_str, "sess_missing"))
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not active: sess_missing");
    let error = env
        .call(
            "readSessionMessages",
            task_target(&workspace_str, "sess_missing"),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not active: sess_missing");
    let error = env
        .call(
            "readSessionEvents",
            task_target(&workspace_str, "sess_missing"),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    let error = env
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_missing",
                "direction": "forward"
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not available: sess_missing");
}

#[tokio::test]
async fn imported_history_messages_cursors_and_cold_reads() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let (bridge1, runtime1) = with_bridge();
    let env1 = TestEnv::new(dir.path(), |options| {
        options.v4_bridge = bridge_option(&bridge1);
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;

    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);
    let imported = json!({
        "source": "claudeCode",
        "title": "  Imported chat  ",
        "createdAt": 1_700_000_000_000i64,
        "updatedAt": 1_700_000_100_000i64,
        "messages": [
            { "role": "user", "content": "Hello there", "timestamp": 1_700_000_000_100i64 },
            { "role": "assistant", "content": "Hi! How can I help?", "timestamp": 1_700_000_001_000i64 },
            { "role": "user", "content": "Second question", "timestamp": 1_700_000_002_000i64 }
        ]
    });
    let snapshot = env1
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "model": selection,
                "importedHistory": imported
            }),
        )
        .await
        .expect("createSession with imported history");

    assert_eq!(snapshot["session"]["title"], json!("Imported chat"));
    assert_eq!(snapshot["session"]["titleSource"], json!("custom"));
    assert_eq!(
        snapshot["session"]["createdAt"],
        json!(1_700_000_000_000i64)
    );
    assert_eq!(
        snapshot["session"]["updatedAt"],
        json!(1_700_000_100_000i64)
    );
    // model (+1) and imported history (+1)
    assert_eq!(snapshot["runtime"]["stateRevision"], json!(2));
    assert_eq!(snapshot["runtime"]["eventSeq"], json!(1));
    let messages = snapshot["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["info"]["role"], json!("user"));
    assert_eq!(messages[0]["info"]["sessionId"], json!("sess_import_1"));
    assert_eq!(
        messages[0]["info"]["time"],
        json!({ "created": 1_700_000_000_100i64 })
    );
    assert_eq!(messages[0]["info"]["agent"], json!("witcode-agent"));
    assert_eq!(messages[0]["info"]["model"], selection);
    assert_eq!(
        messages[0]["info"]["metadata"],
        json!({ "migrationSource": "claudeCode" })
    );
    assert_eq!(messages[0]["parts"][0]["type"], json!("text"));
    assert_eq!(messages[0]["parts"][0]["text"], json!("Hello there"));
    assert_eq!(messages[0]["parts"][0]["sessionId"], json!("sess_import_1"));
    let first_message_id = messages[0]["info"]["messageId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        messages[0]["parts"][0]["messageId"],
        json!(first_message_id)
    );
    assert!(first_message_id.starts_with("msg_"));

    assert_eq!(messages[1]["info"]["role"], json!("assistant"));
    assert_eq!(
        messages[1]["info"]["parentMessageId"],
        json!(first_message_id)
    );
    assert_eq!(messages[1]["info"]["model"], selection);
    assert_eq!(messages[1]["info"]["finish"], json!("stop"));
    assert_eq!(messages[1]["info"]["cost"], json!(0));
    assert_eq!(
        messages[1]["info"]["path"],
        json!({ "cwd": workspace_str, "root": workspace_str })
    );
    assert_eq!(
        messages[1]["parts"][0]["text"],
        json!("Hi! How can I help?")
    );
    assert_eq!(messages[2]["info"]["role"], json!("user"));
    assert_eq!(messages[2]["parts"][0]["text"], json!("Second question"));

    // SQLite: one row per message and part, custom title in session row.
    {
        let conn = open_session_db(&env1.paths);
        let message_count: i64 = conn
            .query_row(
                "select count(*) from message where session_id = ?1",
                ["sess_import_1"],
                |row| row.get(0),
            )
            .unwrap();
        let part_count: i64 = conn
            .query_row(
                "select count(*) from part where session_id = ?1",
                ["sess_import_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(message_count, 3);
        assert_eq!(part_count, 3);
        let (title, title_source): (String, String) = conn
            .query_row(
                "select title, title_source from session where id = ?1",
                ["sess_import_1"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "Imported chat");
        assert_eq!(title_source, "custom");
        // Stored message data strips id/sessionID; read rehydrates them.
        let data: String = conn
            .query_row(
                "select data from message where session_id = ?1 order by sequence asc, rowid asc limit 1",
                ["sess_import_1"],
                |row| row.get(0),
            )
            .unwrap();
        let data: Json = serde_json::from_str(&data).unwrap();
        assert!(data.get("id").is_none());
        assert!(data.get("sessionID").is_none());
        assert_eq!(data["role"], json!("user"));
    }

    // V4 runtime session exists and carries the selection.
    let v4 = runtime_snapshot_json(&runtime1, "sess_import_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["modelSelection"], selection);

    // readSessionMessages: backward default (tail), limits, forward cursor slicing.
    let target = task_target(&workspace_str, "sess_import_1");
    let all_backward = env1
        .call("readSessionMessages", target.clone())
        .await
        .unwrap();
    assert_eq!(all_backward.as_array().unwrap().len(), 3);
    let backward_limited = env1
        .call(
            "readSessionMessages",
            json!({ "workspacePath": workspace_str, "sessionId": "sess_import_1", "limit": 2 }),
        )
        .await
        .unwrap();
    let backward_limited = backward_limited.as_array().unwrap();
    assert_eq!(backward_limited.len(), 2);
    assert_eq!(
        backward_limited[0]["parts"][0]["text"],
        json!("Hi! How can I help?")
    );
    assert_eq!(
        backward_limited[1]["parts"][0]["text"],
        json!("Second question")
    );

    let forward_limited = env1
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "direction": "forward",
                "limit": 2
            }),
        )
        .await
        .unwrap();
    let forward_limited = forward_limited.as_array().unwrap();
    assert_eq!(forward_limited.len(), 2);
    assert_eq!(forward_limited[0]["parts"][0]["text"], json!("Hello there"));
    assert_eq!(
        forward_limited[1]["parts"][0]["text"],
        json!("Hi! How can I help?")
    );

    let after_first = env1
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "direction": "forward",
                "afterMessageId": first_message_id
            }),
        )
        .await
        .unwrap();
    let after_first = after_first.as_array().unwrap();
    assert_eq!(after_first.len(), 2);
    assert_eq!(after_first[0]["info"]["role"], json!("assistant"));
    assert_eq!(after_first[1]["parts"][0]["text"], json!("Second question"));

    let after_first_limited = env1
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "direction": "forward",
                "afterMessageId": first_message_id,
                "limit": 1
            }),
        )
        .await
        .unwrap();
    assert_eq!(after_first_limited.as_array().unwrap().len(), 1);
    assert_eq!(
        after_first_limited[0]["parts"][0]["text"],
        json!("Hi! How can I help?")
    );

    let error = env1
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "direction": "forward",
                "afterMessageId": "msg_does_not_exist"
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert_eq!(error.message(), "Message cursor is no longer available");
    let error = env1
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "direction": "sideways"
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    let error = env1
        .call(
            "readSessionMessages",
            json!({ "workspacePath": workspace_str, "sessionId": "sess_import_1", "limit": 0 }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");

    // A second service instance over the same DB simulates a cold host:
    // forward reads use persisted data, backward reads require an active session.
    let (bridge2, runtime2) = with_bridge();
    let env2 = TestEnv::new(dir.path(), |options| {
        options.v4_bridge = bridge_option(&bridge2);
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;
    let cold_forward = env2
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "direction": "forward"
            }),
        )
        .await
        .expect("cold forward read");
    assert_eq!(cold_forward.as_array().unwrap().len(), 3);
    assert_eq!(cold_forward[0]["parts"][0]["text"], json!("Hello there"));
    let error = env2
        .call("readSessionMessages", target.clone())
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not active: sess_import_1");
    let error = env2.call("readSession", target.clone()).await.unwrap_err();
    assert_eq!(error.message(), "Session is not active: sess_import_1");
    let error = env2
        .call("readSessionEvents", target.clone())
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Session is not active: sess_import_1");
    let error = env2
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_import_1",
                "direction": "forward",
                "afterMessageId": "msg_missing"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Message cursor is no longer available");

    // Cold resume restores persisted state and re-creates the V4 runtime session.
    assert!(runtime2.snapshot("sess_import_1").await.is_none());
    let resumed = env2
        .call("resumeSession", target.clone())
        .await
        .expect("cold resumeSession");
    assert_eq!(resumed["session"]["sessionId"], json!("sess_import_1"));
    assert_eq!(resumed["session"]["title"], json!("Imported chat"));
    assert_eq!(resumed["session"]["titleSource"], json!("custom"));
    assert_eq!(resumed["session"]["model"], selection);
    assert_eq!(resumed["session"]["createdAt"], json!(1_700_000_000_000i64));
    assert_eq!(resumed["session"]["updatedAt"], json!(1_700_000_100_000i64));
    assert_eq!(resumed["runtime"]["stateRevision"], json!(2));
    assert_eq!(resumed["runtime"]["eventSeq"], json!(2));
    assert_eq!(resumed["messages"].as_array().unwrap().len(), 3);
    let v4_after_resume = runtime_snapshot_json(&runtime2, "sess_import_1")
        .await
        .expect("V4 session re-created on resume");
    assert_eq!(v4_after_resume["config"]["modelSelection"], selection);
    let events = env2
        .call("readSessionEvents", target.clone())
        .await
        .expect("events after resume");
    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], json!("session.created"));
    assert_eq!(events[1]["type"], json!("session.resumed"));
    assert_eq!(events[1]["seq"], json!(2));
    assert_eq!(
        events[1]["payload"],
        json!({
            "directory": workspace_str,
            "interruptedToolCount": 0,
            "messageCount": 3,
            "partCount": 3
        })
    );
    // Resume on an already-active session returns the snapshot without new events.
    let active_again = env2.call("resumeSession", target).await.unwrap();
    assert_eq!(active_again["runtime"]["eventSeq"], json!(2));

    // Unknown persisted session -> explicit not found.
    let error = env2
        .call("resumeSession", task_target(&workspace_str, "sess_nope"))
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session not found: sess_nope");
}

#[tokio::test]
async fn shared_context_import_persists_hidden_model_only_message() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = TestEnv::new(dir.path(), |options| {
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("medium"));
    let snapshot = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_shared_1",
                "model": selection,
                "importedHistory": {
                    "source": "sharedContext",
                    "title": "Shared context session",
                    "markdown": "Shared conversation summary",
                    "provenance": {
                        "shareId": "share-1",
                        "contextId": "ctx-1",
                        "status": "pending"
                    }
                }
            }),
        )
        .await
        .expect("createSession sharedContext");
    assert_eq!(
        snapshot["session"]["title"],
        json!("Shared context session")
    );
    assert_eq!(snapshot["session"]["titleSource"], json!("custom"));
    let messages = snapshot["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["info"]["role"], json!("user"));
    assert_eq!(messages[0]["info"]["synthetic"], json!(true));
    assert_eq!(messages[0]["info"]["source"], json!("shared_context"));
    assert_eq!(messages[0]["info"]["visibility"], json!("model-only"));
    assert_eq!(
        messages[0]["info"]["semantics"]["kind"],
        json!("shared_context")
    );
    assert_eq!(
        messages[0]["info"]["semantics"]["uiVisibility"],
        json!("hidden")
    );
    assert_eq!(
        messages[0]["info"]["semantics"]["providerVisibility"],
        json!("visible")
    );
    assert_eq!(
        messages[0]["info"]["metadata"],
        json!({ "shareId": "share-1", "contextId": "ctx-1", "sharedContextStatus": "pending" })
    );
    assert_eq!(
        messages[0]["parts"][0]["text"],
        json!("Shared conversation summary")
    );

    // The provenance session_entry is persisted with the imported context state.
    {
        let conn = open_session_db(&env.paths);
        let (entry_id, entry_data): (String, String) = conn
            .query_row(
                "select id, data from session_entry where session_id = ?1 and type = 'v4/shared_context_import'",
                ["sess_shared_1"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(entry_id, "v4_shared_context_import:sess_shared_1:share-1");
        let entry_data: Json = serde_json::from_str(&entry_data).unwrap();
        assert_eq!(
            entry_data,
            json!({ "shareId": "share-1", "contextId": "ctx-1", "status": "pending" })
        );
    }

    // Transcript-visible forward reads hide the model-only shared context message.
    let forward = env
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_shared_1",
                "direction": "forward"
            }),
        )
        .await
        .unwrap();
    assert_eq!(forward, json!([]));
    // Backward/readSession snapshots include the protocol message (like upstream snapshot).
    let backward = env
        .call(
            "readSessionMessages",
            task_target(&workspace_str, "sess_shared_1"),
        )
        .await
        .unwrap();
    assert_eq!(backward.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn deferred_draft_sessions_live_in_memory_until_promoted_or_closed() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let (bridge, runtime) = with_bridge();
    let env = TestEnv::new(dir.path(), |options| {
        options.v4_bridge = bridge_option(&bridge);
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;

    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);
    let snapshot = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_draft_1",
                "persistence": "deferred",
                "model": selection,
                "mode": "build"
            }),
        )
        .await
        .expect("createSession deferred");
    assert_eq!(snapshot["session"]["sessionId"], json!("sess_draft_1"));
    assert_eq!(snapshot["session"]["model"], selection);
    assert_eq!(snapshot["runtime"]["stateRevision"], json!(1));
    assert_eq!(snapshot["runtime"]["eventSeq"], json!(1));
    assert_eq!(snapshot["projection"]["status"], json!("idle"));

    // No DB rows and no V4 runtime session exist for a deferred draft.
    {
        let conn = open_session_db(&env.paths);
        let count: i64 = conn
            .query_row(
                "select count(*) from session where id = ?1",
                ["sess_draft_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
    assert!(runtime.snapshot("sess_draft_1").await.is_none());
    assert!(workspace.is_dir(), "workspace dir still created for drafts");

    // Deferred drafts are excluded from listSessions.
    let list = env
        .call("listSessions", json!({ "workspacePath": workspace_str }))
        .await
        .unwrap();
    assert_eq!(list, json!([]));

    // Draft events live in the pending buffer and are readable.
    let pending_events = env
        .call(
            "readSessionEvents",
            task_target(&workspace_str, "sess_draft_1"),
        )
        .await
        .unwrap();
    let pending_events = pending_events.as_array().unwrap();
    assert_eq!(pending_events.len(), 1);
    assert_eq!(pending_events[0]["type"], json!("session.created"));
    assert_eq!(pending_events[0]["payload"]["mode"], json!("build"));

    // setModel works in memory on a deferred draft and queues an update event.
    let after_model = env
        .call(
            "setModel",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_draft_1",
                "model": model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("low")),
                "expectedRevision": 1
            }),
        )
        .await
        .expect("setModel deferred");
    assert_eq!(
        after_model["session"]["model"],
        model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("low"))
    );
    assert_eq!(after_model["runtime"]["stateRevision"], json!(2));
    assert_eq!(after_model["runtime"]["eventSeq"], json!(2));
    assert!(runtime.snapshot("sess_draft_1").await.is_none());
    {
        let conn = open_session_db(&env.paths);
        let count: i64 = conn
            .query_row(
                "select count(*) from session where id = ?1",
                ["sess_draft_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "deferred draft mutations stay in memory");
    }
    let pending_events = env
        .call(
            "readSessionEvents",
            task_target(&workspace_str, "sess_draft_1"),
        )
        .await
        .unwrap();
    assert_eq!(pending_events.as_array().unwrap().len(), 2);
    assert_eq!(pending_events[1]["type"], json!("session.updated"));

    // closeDeferredDraftSession returns false for non-drafts and other workspaces.
    let other_workspace = dir.join("other").to_string_lossy().to_string();
    let closed_other = env
        .call(
            "closeDeferredDraftSession",
            task_target(&other_workspace, "sess_draft_1"),
        )
        .await
        .unwrap();
    assert_eq!(closed_other, json!(false));
    let closed_unknown = env
        .call(
            "closeDeferredDraftSession",
            task_target(&workspace_str, "sess_unknown"),
        )
        .await
        .unwrap();
    assert_eq!(closed_unknown, json!(false));

    // Closing the draft removes it; no DB/V4 artifacts are created.
    let closed = env
        .call(
            "closeDeferredDraftSession",
            task_target(&workspace_str, "sess_draft_1"),
        )
        .await
        .unwrap();
    assert_eq!(closed, json!(true));
    let closed_again = env
        .call(
            "closeDeferredDraftSession",
            task_target(&workspace_str, "sess_draft_1"),
        )
        .await
        .unwrap();
    assert_eq!(closed_again, json!(false));
    let error = env
        .call("readSession", task_target(&workspace_str, "sess_draft_1"))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Session is not active: sess_draft_1");
    // The sessionId is free again after the draft is discarded.
    let recreated = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_draft_1",
                "persistence": "deferred"
            }),
        )
        .await
        .expect("recreate closed draft id");
    assert_eq!(recreated["session"]["sessionId"], json!("sess_draft_1"));

    // closeSession on a deferred draft also discards it without V4 commands.
    env.call("closeSession", task_target(&workspace_str, "sess_draft_1"))
        .await
        .expect("closeSession deferred");
    let error = env
        .call("readSession", task_target(&workspace_str, "sess_draft_1"))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Session is not active: sess_draft_1");

    // Promote a new deferred draft with imported history: persisted + V4 session.
    let imported = json!({
        "source": "claudeCode",
        "title": "Draft import",
        "createdAt": 1_700_000_200_000i64,
        "updatedAt": 1_700_000_200_500i64,
        "messages": [
            { "role": "user", "content": "Draft hello", "timestamp": 1_700_000_200_100i64 },
            { "role": "assistant", "content": "Draft reply", "timestamp": 1_700_000_200_200i64 }
        ]
    });
    let draft = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_draft_2",
                "persistence": "deferred",
                "model": selection,
                "importedHistory": imported
            }),
        )
        .await
        .expect("create deferred draft with history");
    assert_eq!(draft["messages"].as_array().unwrap().len(), 2);
    assert_eq!(draft["runtime"]["stateRevision"], json!(2));
    assert_eq!(draft["runtime"]["eventSeq"], json!(1));
    // Promote is void and the session is now active, persisted, listed and in V4.
    let promoted = env
        .call(
            "promoteDeferredDraftSession",
            task_target(&workspace_str, "sess_draft_2"),
        )
        .await
        .expect("promoteDeferredDraftSession");
    assert_eq!(promoted, json!(null));
    assert!(
        runtime.snapshot("sess_draft_2").await.is_some(),
        "promotion creates the V4 runtime session"
    );
    let activated = env
        .call("readSession", task_target(&workspace_str, "sess_draft_2"))
        .await
        .expect("readSession after promote");
    assert_eq!(activated["session"]["title"], json!("Draft import"));
    assert_eq!(activated["messages"].as_array().unwrap().len(), 2);
    assert_eq!(activated["runtime"]["stateRevision"], json!(2));
    // readSession appended no event (promotion itself emits no protocol event).
    assert_eq!(activated["runtime"]["eventSeq"], json!(1));
    let listed = env
        .call("listSessions", json!({ "workspacePath": workspace_str }))
        .await
        .unwrap();
    let ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["sess_draft_2"]);
    let events = env
        .call(
            "readSessionEvents",
            task_target(&workspace_str, "sess_draft_2"),
        )
        .await
        .unwrap();
    assert_eq!(events.as_array().unwrap().len(), 1);
    assert_eq!(events[0]["type"], json!("session.created"));
    {
        let conn = open_session_db(&env.paths);
        let count: i64 = conn
            .query_row(
                "select count(*) from session where id = ?1",
                ["sess_draft_2"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        let message_count: i64 = conn
            .query_row(
                "select count(*) from message where session_id = ?1",
                ["sess_draft_2"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(message_count, 2);
    }
    // Promoting again is a no-op (not a draft anymore), as is promoting unknown ids.
    env.call(
        "promoteDeferredDraftSession",
        task_target(&workspace_str, "sess_draft_2"),
    )
    .await
    .expect("promote no-op");
    env.call(
        "promoteDeferredDraftSession",
        task_target(&workspace_str, "sess_unknown"),
    )
    .await
    .expect("promote unknown no-op");

    // closeDeferredDraftSession is false for immediate sessions.
    let closed_immediate = env
        .call(
            "closeDeferredDraftSession",
            task_target(&workspace_str, "sess_draft_2"),
        )
        .await
        .unwrap();
    assert_eq!(closed_immediate, json!(false));

    // Mutations on an active promoted session update the V4 runtime too.
    let updated = env
        .call(
            "setMode",
            json!({ "workspacePath": workspace_str, "sessionId": "sess_draft_2", "mode": "plan" }),
        )
        .await
        .expect("setMode after promote");
    assert_eq!(updated["session"]["mode"], json!("plan"));
    assert_eq!(updated["runtime"]["stateRevision"], json!(3));
    let v4 = runtime_snapshot_json(&runtime, "sess_draft_2")
        .await
        .unwrap();
    assert_eq!(v4["config"]["mode"], json!("plan"));
}

#[tokio::test]
async fn create_session_thought_level_without_model_is_skipped_and_state_tracks_it() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = TestEnv::new(dir.path(), |options| {
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;

    // No model: thoughtLevel cannot be applied; snapshot has no model/current levels.
    let snapshot = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_no_model",
                "thoughtLevel": "high"
            }),
        )
        .await
        .unwrap();
    assert_eq!(snapshot["runtime"]["stateRevision"], json!(0));
    assert!(snapshot["session"].get("model").is_none());
    assert_eq!(
        snapshot["settings"]["thoughtLevel"]["enabled"],
        json!(false)
    );
    assert!(snapshot["settings"]["thoughtLevel"]
        .get("current")
        .is_none());
    assert_eq!(
        snapshot["settings"]["model"]["available"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // With a model but an unsupported thought level, only the model applies.
    let snapshot = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_bad_thought",
                "model": selection_unnamed(),
                "thoughtLevel": "extreme"
            }),
        )
        .await
        .unwrap();
    assert_eq!(snapshot["runtime"]["stateRevision"], json!(1));
    assert_eq!(snapshot["session"]["model"], selection_unnamed());
    assert!(snapshot["settings"]["thoughtLevel"]
        .get("current")
        .is_none());

    // With a valid thought level but no model, only nothing applies.
    let draft = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_deferred_thought",
                "persistence": "deferred",
                "thoughtLevel": "high"
            }),
        )
        .await
        .unwrap();
    assert_eq!(draft["runtime"]["stateRevision"], json!(0));
}

fn selection_unnamed() -> Json {
    model_selection(MODEL_SECONDARY.0, MODEL_SECONDARY.1, None)
}

// Ensure minimal helper stays used even when tests are filtered.
#[test]
fn minimal_create_params_shape() {
    let value = minimal_create_params("/tmp/ws", "sess_x");
    assert_eq!(value["workspacePath"], json!("/tmp/ws"));
    assert_eq!(value["sessionId"], json!("sess_x"));
}
