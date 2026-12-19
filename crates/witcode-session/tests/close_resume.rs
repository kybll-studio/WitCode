mod support;

use std::sync::Arc;

use serde_json::{json, Value as Json};
use support::*;
use witcode_rpc::Value;

#[tokio::test]
async fn close_session_stops_runtime_and_resume_restores_state() {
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
    let created = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-close",
                "sessionId": "sess_close_1",
                "model": selection,
                "sessionTraceId": "trace-close"
            }),
        )
        .await
        .expect("createSession");
    let created_at = created["session"]["createdAt"].as_i64().unwrap();
    let updated_at = created["session"]["updatedAt"].as_i64().unwrap();
    assert_eq!(created["runtime"]["stateRevision"], json!(1));
    assert_eq!(created["runtime"]["eventSeq"], json!(1));

    let upgraded = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"));
    let mutated = env
        .call(
            "setModel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-close",
                "sessionId": "sess_close_1",
                "model": upgraded,
                "expectedRevision": 1
            }),
        )
        .await
        .expect("setModel");
    assert_eq!(mutated["session"]["model"], upgraded);
    assert_eq!(mutated["runtime"]["stateRevision"], json!(2));
    assert_eq!(mutated["runtime"]["eventSeq"], json!(2));
    assert_eq!(mutated["session"]["createdAt"], json!(created_at));
    assert_eq!(mutated["session"]["updatedAt"], json!(updated_at));

    // closeSession is void and removes the active session + V4 runtime session.
    let target = json!({
        "workspacePath": workspace_str,
        "workspaceIdentity": "ws-close",
        "sessionId": "sess_close_1"
    });
    let result = env
        .call_raw("closeSession", target.clone())
        .await
        .expect("closeSession");
    assert!(
        matches!(result, Value::Undefined),
        "void result expected, got {result:?}"
    );

    assert!(
        runtime.snapshot("sess_close_1").await.is_none(),
        "closeSession deletes the V4 runtime session"
    );
    for (method, params) in [
        ("readSession", target.clone()),
        ("readSessionMessages", target.clone()),
        ("readSessionEvents", target.clone()),
    ] {
        let error = env.call(method, params).await.unwrap_err();
        assert_code(&error, "-32004");
        assert_eq!(error.message(), "Session is not active: sess_close_1");
    }
    // Forward message read still works cold from persisted storage (empty here).
    let cold_forward = env
        .call(
            "readSessionMessages",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-close",
                "sessionId": "sess_close_1",
                "direction": "forward"
            }),
        )
        .await
        .expect("cold forward read after close");
    assert_eq!(cold_forward, json!([]));
    // Closing an already-closed / unknown session errors explicitly.
    let error = env.call("closeSession", target.clone()).await.unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not active: sess_close_1");
    let error = env
        .call("closeSession", task_target(&workspace_str, "sess_missing"))
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not active: sess_missing");

    // DB reflects closed runtime meta and the session.closed event.
    {
        let conn = open_session_db(&env.paths);
        let closed: i64 = conn
            .query_row(
                "select closed from witcode_session_runtime where session_id = ?1",
                ["sess_close_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(closed, 1);
        let (event_type, seq, payload): (String, i64, String) = conn
            .query_row(
                "select type, seq, payload from witcode_session_events where session_id = ?1 and seq = 3",
                ["sess_close_1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(event_type, "session.closed");
        assert_eq!(seq, 3);
        assert_eq!(serde_json::from_str::<Json>(&payload).unwrap(), json!({}));
    }
    // Persisted row is not soft-deleted, so listSessions still reports it (inactive).
    let listed = env
        .call(
            "listSessions",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-close" }),
        )
        .await
        .unwrap();
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["sessionId"], json!("sess_close_1"));
    assert_eq!(listed[0]["model"], upgraded);
    assert_eq!(listed[0]["status"], json!("idle"));

    // resumeSession reloads from persisted state and re-creates the V4 runtime session.
    let resumed = env
        .call("resumeSession", target.clone())
        .await
        .expect("resumeSession");
    assert_eq!(resumed["session"]["sessionId"], json!("sess_close_1"));
    assert_eq!(resumed["session"]["model"], upgraded);
    assert_eq!(resumed["session"]["traceId"], json!("trace-close"));
    assert_eq!(resumed["session"]["createdAt"], json!(created_at));
    assert_eq!(resumed["session"]["updatedAt"], json!(updated_at));
    assert_eq!(resumed["runtime"]["stateRevision"], json!(2));
    assert_eq!(resumed["runtime"]["eventSeq"], json!(4));
    let v4 = runtime_snapshot_json(&runtime, "sess_close_1")
        .await
        .expect("V4 runtime session re-created");
    assert_eq!(v4["config"]["modelSelection"], upgraded);
    assert_eq!(v4["config"]["thought"], json!("high"));

    let events = env
        .call("readSessionEvents", target.clone())
        .await
        .expect("readSessionEvents after resume");
    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["type"], json!("session.created"));
    assert_eq!(events[1]["type"], json!("session.updated"));
    assert_eq!(events[1]["payload"]["reason"], json!("model_changed"));
    assert_eq!(events[1]["payload"]["model"], upgraded);
    assert_eq!(events[2]["type"], json!("session.closed"));
    assert_eq!(events[3]["type"], json!("session.resumed"));
    assert_eq!(events[3]["seq"], json!(4));
    assert_eq!(events[3]["traceId"], json!("trace-close"));
    assert_eq!(
        events[3]["payload"],
        json!({
            "directory": workspace_str,
            "interruptedToolCount": 0,
            "messageCount": 0,
            "partCount": 0
        })
    );

    // Resume on an already-active session is idempotent (no new events).
    let active_again = env
        .call("resumeSession", target.clone())
        .await
        .expect("resume active");
    assert_eq!(active_again["runtime"]["eventSeq"], json!(4));
    assert_eq!(active_again["runtime"]["stateRevision"], json!(2));

    // resumeSession thoughtLevel override replays through setThoughtLevel when supported.
    let replayed = env
        .call(
            "resumeSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-close",
                "sessionId": "sess_close_1",
                "thoughtLevel": "low"
            }),
        )
        .await
        .expect("resume with thought level");
    assert_eq!(replayed["runtime"]["stateRevision"], json!(3));
    assert_eq!(replayed["runtime"]["eventSeq"], json!(5));
    assert_eq!(
        replayed["session"]["model"],
        model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("low"))
    );
    assert_eq!(
        replayed["settings"]["thoughtLevel"]["current"],
        json!("low")
    );
    assert_eq!(replayed["session"]["updatedAt"], json!(updated_at));
    let v4 = runtime_snapshot_json(&runtime, "sess_close_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["thought"], json!("low"));
    let events = env.call("readSessionEvents", target.clone()).await.unwrap();
    let last = events.as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["seq"], json!(5));
    assert_eq!(last["type"], json!("session.updated"));
    assert_eq!(last["payload"]["reason"], json!("thought_level_changed"));
    assert_eq!(last["payload"]["thoughtLevel"], json!("low"));
    assert_eq!(last["traceId"], json!("trace-close"));

    // Unsupported requested thought level is skipped without error or event.
    let skipped = env
        .call(
            "resumeSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-close",
                "sessionId": "sess_close_1",
                "thoughtLevel": "extreme"
            }),
        )
        .await
        .expect("resume with unsupported thought level skips replay");
    assert_eq!(skipped["runtime"]["stateRevision"], json!(3));
    assert_eq!(skipped["runtime"]["eventSeq"], json!(5));
    assert_eq!(
        skipped["session"]["model"],
        model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("low"))
    );

    // Requesting the already-current thought level is also a no-op.
    let same = env
        .call(
            "resumeSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-close",
                "sessionId": "sess_close_1",
                "thoughtLevel": "low"
            }),
        )
        .await
        .unwrap();
    assert_eq!(same["runtime"]["stateRevision"], json!(3));
    assert_eq!(same["runtime"]["eventSeq"], json!(5));

    // Invalid target params are rejected on close/resume.
    let error = env.call("closeSession", json!({})).await.unwrap_err();
    assert_code(&error, "-32602");
    let error = env
        .call("resumeSession", json!({ "workspacePath": workspace_str }))
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
}

#[tokio::test]
async fn cold_restart_resume_restores_mode_model_and_replays_thought_level() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);
    let target = json!({
        "workspacePath": workspace_str,
        "workspaceIdentity": "ws-restart",
        "sessionId": "sess_restart_1"
    });

    let (created_updated_at, created_at) = {
        let (bridge1, _runtime1) = with_bridge();
        let env1 = TestEnv::new(dir.path(), |options| {
            options.v4_bridge = bridge_option(&bridge1);
            options.model_catalog = Some(Arc::new(TestCatalog));
        })
        .await;
        let created = env1
            .call(
                "createSession",
                json!({
                    "workspacePath": workspace_str,
                    "workspaceIdentity": "ws-restart",
                    "sessionId": "sess_restart_1",
                    "model": selection,
                    "sessionTraceId": "trace-restart"
                }),
            )
            .await
            .expect("createSession");
        let created_at = created["session"]["createdAt"].as_i64().unwrap();
        let updated_at = created["session"]["updatedAt"].as_i64().unwrap();
        assert_eq!(created["runtime"]["stateRevision"], json!(1));
        let planned = env1
            .call(
                "setMode",
                json!({
                    "workspacePath": workspace_str,
                    "workspaceIdentity": "ws-restart",
                    "sessionId": "sess_restart_1",
                    "mode": "plan",
                    "expectedRevision": 1
                }),
            )
            .await
            .expect("setMode plan");
        assert_eq!(planned["session"]["mode"], json!("plan"));
        assert_eq!(planned["runtime"]["stateRevision"], json!(2));
        assert_eq!(planned["runtime"]["eventSeq"], json!(2));
        assert_eq!(planned["session"]["updatedAt"], json!(updated_at));
        (updated_at, created_at)
    };

    // Fresh service + fresh in-memory V4 runtime over the same sqlite database.
    let (bridge2, runtime2) = with_bridge();
    let env2 = TestEnv::new(dir.path(), |options| {
        options.v4_bridge = bridge_option(&bridge2);
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;

    // Before resume the new host has no active session.
    let error = env2.call("readSession", target.clone()).await.unwrap_err();
    assert_eq!(error.message(), "Session is not active: sess_restart_1");

    let resumed = env2
        .call(
            "resumeSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-restart",
                "sessionId": "sess_restart_1",
                "thoughtLevel": "high"
            }),
        )
        .await
        .expect("cold resumeSession");
    assert_eq!(resumed["session"]["sessionId"], json!("sess_restart_1"));
    assert_eq!(resumed["session"]["mode"], json!("plan"));
    assert_eq!(resumed["session"]["traceId"], json!("trace-restart"));
    assert_eq!(resumed["session"]["createdAt"], json!(created_at));
    assert_eq!(resumed["session"]["updatedAt"], json!(created_updated_at));
    assert_eq!(
        resumed["session"]["model"],
        model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"))
    );
    // 1 (model) + 1 (mode) + 1 replayed thought level.
    assert_eq!(resumed["runtime"]["stateRevision"], json!(3));
    // created(1), mode_changed(2), resumed(3), thought_level_changed(4).
    assert_eq!(resumed["runtime"]["eventSeq"], json!(4));
    assert_eq!(
        resumed["session"]["workspace"],
        json!({
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-restart",
            "workspaceKey": "ws-restart"
        })
    );

    // V4 runtime session was recreated with the current config, then patched.
    let v4 = runtime_snapshot_json(&runtime2, "sess_restart_1")
        .await
        .expect("V4 runtime session recreated");
    assert_eq!(v4["config"]["mode"], json!("plan"));
    assert_eq!(v4["config"]["planEnabled"], json!(true));
    assert_eq!(v4["config"]["thought"], json!("high"));
    assert_eq!(
        v4["config"]["modelSelection"],
        model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"))
    );

    // Events were resumed and appended with consecutive sequence numbers.
    let events = env2
        .call("readSessionEvents", target.clone())
        .await
        .expect("events after cold resume");
    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["type"], json!("session.created"));
    assert_eq!(events[1]["type"], json!("session.updated"));
    assert_eq!(events[1]["payload"]["reason"], json!("mode_changed"));
    assert_eq!(events[1]["payload"]["mode"], json!("plan"));
    assert_eq!(events[2]["type"], json!("session.resumed"));
    assert_eq!(events[3]["type"], json!("session.updated"));
    assert_eq!(
        events[3]["payload"]["reason"],
        json!("thought_level_changed")
    );
    assert_eq!(events[3]["payload"]["thoughtLevel"], json!("high"));
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], json!((index + 1) as i64));
        assert_eq!(event["traceId"], json!("trace-restart"));
    }

    // Runtime meta persisted closed=false, restored revisions and closed reset.
    {
        let conn = open_session_db(&env2.paths);
        let (state_revision, event_seq, closed): (i64, i64, i64) = conn
            .query_row(
                "select state_revision, event_seq, closed from witcode_session_runtime where session_id = ?1",
                ["sess_restart_1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state_revision, 3);
        assert_eq!(event_seq, 4);
        assert_eq!(closed, 0);

        let execution: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/execution_state'",
                ["sess_restart_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&execution).unwrap(),
            json!({ "mode": "build", "planEnabled": true })
        );
        let model: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/model_selection'",
                ["sess_restart_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&model).unwrap(),
            json!({
                "modelSelection": model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"))
            })
        );
    }

    // Snapshot now reads through the active path and reports plan mode.
    let read = env2
        .call(
            "readSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-restart",
                "sessionId": "sess_restart_1"
            }),
        )
        .await
        .expect("readSession after cold resume");
    assert_eq!(read["session"]["mode"], json!("plan"));
    assert_eq!(read["settings"]["mode"]["current"], json!("plan"));
    assert_eq!(read["settings"]["permission"]["mode"], json!("plan"));
    assert_eq!(read["settings"]["thoughtLevel"]["current"], json!("high"));
    assert_eq!(read["settings"]["thoughtLevel"]["enabled"], json!(true));
    // `current` model availability filters the catalog to the active model.
    assert_eq!(
        read["settings"]["model"]["available"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let listed = env2
        .call(
            "listSessions",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-restart" }),
        )
        .await
        .unwrap();
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["mode"], json!("plan"));
    assert_eq!(
        listed[0]["model"],
        model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"))
    );
}
