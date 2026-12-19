mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use witcode_rpc::{BoxFuture, Error};
use witcode_session::{
    create_host_command_envelope, EnsureSessionRequest, HostCommandEnvelopeInput, InMemoryV4Bridge,
    V4HostBridge, WitCodeSessionService, WitCodeSessionServiceOptions,
};
use witcode_storage::paths::WitcodePaths;
use witcode_v4::command::{CommandAck, CommandAckStatus};
use witcode_v4::runtime::InMemoryRuntime;
use witcode_v4::snapshot::ConversationSnapshot;

/// Bridge wrapper that counts `createSession` submissions and can add latency
/// (to force interleaving in the concurrency test).
struct RecordingBridge {
    inner: Arc<InMemoryV4Bridge>,
    delay: Duration,
    create_submits: AtomicUsize,
    already_exists_rejections: AtomicUsize,
}

impl RecordingBridge {
    fn new(inner: Arc<InMemoryV4Bridge>, delay: Option<Duration>) -> Self {
        Self {
            inner,
            delay: delay.unwrap_or(Duration::ZERO),
            create_submits: AtomicUsize::new(0),
            already_exists_rejections: AtomicUsize::new(0),
        }
    }

    fn create_submits(&self) -> usize {
        self.create_submits.load(Ordering::SeqCst)
    }

    fn already_exists_rejections(&self) -> usize {
        self.already_exists_rejections.load(Ordering::SeqCst)
    }
}

impl V4HostBridge for RecordingBridge {
    fn ensure_workspace(&self, workspace_id: &str) {
        self.inner.ensure_workspace(workspace_id);
    }

    fn submit_command<'a>(&'a self, envelope: Json) -> BoxFuture<'a, Result<CommandAck, Error>> {
        Box::pin(async move {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let command_type = envelope.get("type").and_then(Json::as_str).unwrap_or("");
            if command_type == "createSession" {
                self.create_submits.fetch_add(1, Ordering::SeqCst);
            }
            let ack = self.inner.submit_command(envelope).await?;
            if ack.status == CommandAckStatus::Rejected
                && ack.reason_code.as_deref() == Some("proto.sessionAlreadyExists")
            {
                self.already_exists_rejections
                    .fetch_add(1, Ordering::SeqCst);
            }
            Ok(ack)
        })
    }

    fn conversation_snapshot<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<ConversationSnapshot>> {
        Box::pin(async move {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.inner.conversation_snapshot(session_id).await
        })
    }
}

struct TestService {
    service: Arc<WitCodeSessionService>,
    bridge: Arc<RecordingBridge>,
    runtime: Arc<InMemoryRuntime>,
    paths: WitcodePaths,
}

fn make_service(dir: &TestDir, delay: Option<Duration>) -> TestService {
    let (inner_bridge, runtime) = with_bridge();
    let bridge = Arc::new(RecordingBridge::new(inner_bridge, delay));
    let paths = WitcodePaths::with_base_dir(dir.path());
    let mut options = WitCodeSessionServiceOptions::new(paths.clone());
    options.v4_bridge = Some(Arc::clone(&bridge) as Arc<dyn V4HostBridge>);
    let service = Arc::new(WitCodeSessionService::new(options));
    TestService {
        service,
        bridge,
        runtime,
        paths,
    }
}

fn ensure_request(
    workspace: &str,
    identity: Option<&str>,
    session_id: &str,
) -> EnsureSessionRequest {
    EnsureSessionRequest {
        workspace_path: workspace.to_string(),
        workspace_identity: identity.map(str::to_string),
        session_id: session_id.to_string(),
        mode: "build".to_string(),
        model: None,
        parent_session_id: None,
        trace_id: None,
    }
}

async fn prewarm_v4(
    runtime: &Arc<InMemoryRuntime>,
    workspace_key: &str,
    workspace_path: &str,
    session_id: &str,
    mode: &str,
    model: Option<&Json>,
) -> CommandAck {
    let payload = WitCodeSessionService::build_create_session_payload(
        workspace_key,
        workspace_path,
        session_id,
        mode,
        model,
    );
    let envelope = create_host_command_envelope(HostCommandEnvelopeInput::new(
        "createSession",
        payload,
        None,
    ))
    .expect("createSession envelope");
    runtime.dispatch_command(envelope).await
}

#[derive(Debug)]
struct SessionRowView {
    project_id: String,
    workspace_id: Option<String>,
    parent_id: Option<String>,
    trace_id: Option<String>,
    task_type: String,
    directory: String,
    path: Option<String>,
    title: String,
    title_source: String,
    version: String,
    permission: Option<String>,
    time_created: i64,
    time_updated: i64,
    time_title_updated: Option<i64>,
    time_deleted: Option<i64>,
}

fn session_row(paths: &WitcodePaths, session_id: &str) -> Option<SessionRowView> {
    let conn = open_session_db(paths);
    conn.query_row(
        "select project_id, workspace_id, parent_id, trace_id, task_type, directory, path, \
         title, title_source, version, permission, time_created, time_updated, \
         time_title_updated, time_deleted from session where id = ?1",
        [session_id],
        |row| {
            Ok(SessionRowView {
                project_id: row.get(0)?,
                workspace_id: row.get(1)?,
                parent_id: row.get(2)?,
                trace_id: row.get(3)?,
                task_type: row.get(4)?,
                directory: row.get(5)?,
                path: row.get(6)?,
                title: row.get(7)?,
                title_source: row.get(8)?,
                version: row.get(9)?,
                permission: row.get(10)?,
                time_created: row.get(11)?,
                time_updated: row.get(12)?,
                time_title_updated: row.get(13)?,
                time_deleted: row.get(14)?,
            })
        },
    )
    .ok()
}

fn entries(paths: &WitcodePaths, session_id: &str) -> Vec<(String, Json)> {
    let conn = open_session_db(paths);
    let mut statement = conn
        .prepare("select type, data from session_entry where session_id = ?1 order by type")
        .unwrap();
    statement
        .query_map([session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .map(|row| {
            let (type_name, data) = row.unwrap();
            (type_name, serde_json::from_str::<Json>(&data).unwrap())
        })
        .collect()
}

fn events(paths: &WitcodePaths, session_id: &str) -> Vec<(i64, String, Json)> {
    let conn = open_session_db(paths);
    let mut statement = conn
        .prepare(
            "select seq, type, payload from witcode_session_events where session_id = ?1 order by seq",
        )
        .unwrap();
    statement
        .query_map([session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap()
        .map(|row| {
            let (seq, type_name, payload) = row.unwrap();
            let payload = payload
                .map(|text| serde_json::from_str::<Json>(&text).unwrap())
                .unwrap_or(Json::Null);
            (seq, type_name, payload)
        })
        .collect()
}

#[derive(Debug)]
struct RuntimeMetaView {
    state_revision: i64,
    event_seq: i64,
    closed: i64,
    v4_snapshot: Option<Json>,
}

fn runtime_meta(paths: &WitcodePaths, session_id: &str) -> Option<RuntimeMetaView> {
    let conn = open_session_db(paths);
    conn.query_row(
        "select state_revision, event_seq, closed, v4_snapshot from witcode_session_runtime \
         where session_id = ?1",
        [session_id],
        |row| {
            let snapshot: Option<String> = row.get(3)?;
            Ok(RuntimeMetaView {
                state_revision: row.get(0)?,
                event_seq: row.get(1)?,
                closed: row.get(2)?,
                v4_snapshot: snapshot.map(|text| serde_json::from_str::<Json>(&text).unwrap()),
            })
        },
    )
    .ok()
}

/// Mirrors `witcode_session::store::project_id_from_directory` for assertions.
fn expected_project_id(directory: &str) -> String {
    let lowered = directory.to_ascii_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in lowered.chars() {
        let allowed =
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '.' || ch == '_' || ch == '-';
        if allowed {
            slug.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let capped: String = trimmed.chars().take(80).collect();
    let capped = capped.trim_end_matches('-');
    let suffix = if capped.is_empty() { "default" } else { capped };
    format!("proj_{suffix}")
}

#[tokio::test]
async fn ensure_creates_full_row_entries_event_meta_and_v4_session() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = make_service(&dir, None);
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"));

    let result = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-ensure".to_string()),
            session_id: "sess_ensure_1".to_string(),
            mode: "plan".to_string(),
            model: Some(selection.clone()),
            parent_session_id: Some("sess_parent".to_string()),
            trace_id: Some("trace-ensure".to_string()),
        })
        .await
        .expect("ensure_session_for_turn");

    assert_eq!(result.session_id, "sess_ensure_1");
    assert_eq!(result.workspace_key, "ws-ensure");
    assert!(result.created);
    assert!(!result.promoted);
    assert!(!result.resumed);
    assert_eq!(env.bridge.create_submits(), 1);
    assert_eq!(env.bridge.already_exists_rejections(), 0);

    let v4 = runtime_snapshot_json(&env.runtime, "sess_ensure_1")
        .await
        .expect("V4 session exists");
    assert_eq!(
        result.snapshot_revision,
        v4["revision"].as_i64().expect("snapshot revision")
    );
    assert_eq!(v4["config"]["mode"], json!("plan"));
    assert_eq!(v4["config"]["planEnabled"], json!(true));
    assert_eq!(v4["config"]["modelSelection"], selection);

    let row = session_row(&env.paths, "sess_ensure_1").expect("persisted row");
    assert_eq!(row.project_id, expected_project_id(&workspace_str));
    assert_eq!(row.workspace_id.as_deref(), Some("ws-ensure"));
    assert_eq!(row.parent_id.as_deref(), Some("sess_parent"));
    assert_eq!(row.trace_id.as_deref(), Some("trace-ensure"));
    assert_eq!(row.task_type, "interactive");
    assert_eq!(row.directory, workspace_str);
    assert_eq!(row.path.as_deref(), Some(workspace_str.as_str()));
    assert_eq!(row.title, "New session");
    assert_eq!(row.title_source, "default");
    assert_eq!(row.version, "4.2.0");
    let permission = json!({ "mode": "plan" }).to_string();
    assert_eq!(row.permission.as_deref(), Some(permission.as_str()));
    assert!(row.time_title_updated.is_some());
    assert_eq!(row.time_deleted, None);

    let entries = entries(&env.paths, "sess_ensure_1");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "runtime/execution_state");
    assert_eq!(
        entries[0].1,
        json!({ "mode": "build", "planEnabled": true })
    );
    assert_eq!(entries[1].0, "runtime/model_selection");
    assert_eq!(entries[1].1, json!({ "modelSelection": selection }));

    let events = events(&env.paths, "sess_ensure_1");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 1);
    assert_eq!(events[0].1, "session.created");
    assert_eq!(events[0].2, json!({ "mode": "plan", "contextWindow": 0 }));

    let meta = runtime_meta(&env.paths, "sess_ensure_1").expect("runtime meta");
    assert_eq!(meta.state_revision, 1);
    assert_eq!(meta.event_seq, 1);
    assert_eq!(meta.closed, 0);
    assert!(meta.v4_snapshot.is_some());

    let listed = env
        .service
        .list_sessions(&json!({
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-ensure"
        }))
        .await
        .expect("listSessions");
    let ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["sess_ensure_1"]);
}

#[tokio::test]
async fn ensure_is_idempotent_for_resident_immediate_session() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = make_service(&dir, None);
    let first_selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);
    let second_selection = model_selection(MODEL_SECONDARY.0, MODEL_SECONDARY.1, Some("low"));

    let first = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-idem".to_string()),
            session_id: "sess_idem".to_string(),
            mode: "plan".to_string(),
            model: Some(first_selection.clone()),
            parent_session_id: Some("sess_parent_1".to_string()),
            trace_id: Some("trace-first".to_string()),
        })
        .await
        .expect("first ensure");
    assert!(first.created);

    let row_before = session_row(&env.paths, "sess_idem").unwrap();
    let entries_before = entries(&env.paths, "sess_idem");
    let events_before = events(&env.paths, "sess_idem");
    let meta_before = runtime_meta(&env.paths, "sess_idem").unwrap();

    let second = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-idem".to_string()),
            session_id: "sess_idem".to_string(),
            mode: "build".to_string(),
            model: Some(second_selection),
            parent_session_id: Some("sess_parent_2".to_string()),
            trace_id: Some("trace-second".to_string()),
        })
        .await
        .expect("second ensure");

    assert_eq!(second.workspace_key, "ws-idem");
    assert!(!second.created);
    assert!(!second.promoted);
    assert!(!second.resumed);
    assert_eq!(second.snapshot_revision, first.snapshot_revision);
    assert_eq!(env.bridge.create_submits(), 1);
    assert_eq!(env.bridge.already_exists_rejections(), 0);

    let row_after = session_row(&env.paths, "sess_idem").unwrap();
    assert_eq!(row_after.project_id, row_before.project_id);
    assert_eq!(row_after.title, "New session");
    assert_eq!(row_after.trace_id.as_deref(), Some("trace-first"));
    assert_eq!(row_after.parent_id.as_deref(), Some("sess_parent_1"));
    let permission = json!({ "mode": "plan" }).to_string();
    assert_eq!(row_after.permission.as_deref(), Some(permission.as_str()));
    assert_eq!(row_after.time_updated, row_before.time_updated);
    assert_eq!(entries(&env.paths, "sess_idem"), entries_before);
    assert_eq!(events(&env.paths, "sess_idem"), events_before);
    let meta_after = runtime_meta(&env.paths, "sess_idem").unwrap();
    assert_eq!(meta_after.state_revision, meta_before.state_revision);
    assert_eq!(meta_after.event_seq, meta_before.event_seq);

    let v4 = runtime_snapshot_json(&env.runtime, "sess_idem")
        .await
        .expect("V4 session");
    assert_eq!(v4["config"]["mode"], json!("plan"));
    assert_eq!(v4["config"]["modelSelection"], first_selection);
}

#[tokio::test]
async fn ensure_promotes_deferred_draft() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = make_service(&dir, None);
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);

    env.service
        .create_session(&json!({
            "workspacePath": workspace_str,
            "sessionId": "sess_deferred_ensure",
            "persistence": "deferred",
            "mode": "build",
            "model": selection,
            "sessionTraceId": "trace-draft"
        }))
        .await
        .expect("create deferred draft");
    assert!(env.runtime.snapshot("sess_deferred_ensure").await.is_none());
    assert_eq!(env.bridge.create_submits(), 0);

    let result = env
        .service
        .ensure_session_for_turn(ensure_request(&workspace_str, None, "sess_deferred_ensure"))
        .await
        .expect("ensure promotes draft");
    assert_eq!(result.workspace_key, workspace_str);
    assert!(result.created);
    assert!(result.promoted);
    assert!(!result.resumed);
    assert_eq!(env.bridge.create_submits(), 1);

    let v4 = runtime_snapshot_json(&env.runtime, "sess_deferred_ensure")
        .await
        .expect("V4 session promoted");
    assert_eq!(result.snapshot_revision, v4["revision"].as_i64().unwrap());
    assert_eq!(v4["config"]["modelSelection"], selection);

    let row = session_row(&env.paths, "sess_deferred_ensure").expect("promoted row");
    assert_eq!(row.task_type, "interactive");
    assert_eq!(row.trace_id.as_deref(), Some("trace-draft"));
    let permission = json!({ "mode": "build" }).to_string();
    assert_eq!(row.permission.as_deref(), Some(permission.as_str()));

    let draft_events = events(&env.paths, "sess_deferred_ensure");
    assert_eq!(draft_events.len(), 1);
    assert_eq!(draft_events[0].1, "session.created");
    assert_eq!(
        draft_events[0].2,
        json!({ "mode": "build", "contextWindow": 0 })
    );
    assert_eq!(entries(&env.paths, "sess_deferred_ensure").len(), 2);
    assert!(runtime_meta(&env.paths, "sess_deferred_ensure").is_some());

    let active = env
        .service
        .read_session(&task_target(&workspace_str, "sess_deferred_ensure"))
        .await
        .expect("readSession after promote");
    assert_eq!(active["runtime"]["eventSeq"], json!(1));

    let second = env
        .service
        .ensure_session_for_turn(ensure_request(&workspace_str, None, "sess_deferred_ensure"))
        .await
        .expect("second ensure after promote");
    assert!(!second.created);
    assert!(!second.promoted);
    assert!(!second.resumed);
    assert_eq!(env.bridge.create_submits(), 1);
    assert_eq!(events(&env.paths, "sess_deferred_ensure").len(), 1);
}

#[tokio::test]
async fn ensure_promotes_deferred_draft_with_prewarmed_v4_snapshot() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = make_service(&dir, None);
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);

    env.service
        .create_session(&json!({
            "workspacePath": workspace_str,
            "sessionId": "sess_prewarm",
            "persistence": "deferred",
            "mode": "build",
            "model": selection
        }))
        .await
        .expect("create deferred draft");

    let ack = prewarm_v4(
        &env.runtime,
        &workspace_str,
        &workspace_str,
        "sess_prewarm",
        "build",
        Some(&selection),
    )
    .await;
    assert_eq!(ack.status, CommandAckStatus::Accepted);
    assert!(env.runtime.snapshot("sess_prewarm").await.is_some());
    assert_eq!(env.bridge.create_submits(), 0);

    let result = env
        .service
        .ensure_session_for_turn(ensure_request(&workspace_str, None, "sess_prewarm"))
        .await
        .expect("ensure promotes prewarmed draft");
    assert!(result.created);
    assert!(result.promoted);
    assert_eq!(env.bridge.create_submits(), 0);
    assert_eq!(env.bridge.already_exists_rejections(), 0);

    let v4 = runtime_snapshot_json(&env.runtime, "sess_prewarm")
        .await
        .expect("prewarmed V4 session");
    assert_eq!(result.snapshot_revision, v4["revision"].as_i64().unwrap());
    assert_eq!(v4["config"]["modelSelection"], selection);

    let row = session_row(&env.paths, "sess_prewarm").expect("promoted row");
    assert_eq!(row.task_type, "interactive");
    assert_eq!(row.title, "New session");
    let draft_events = events(&env.paths, "sess_prewarm");
    assert_eq!(draft_events.len(), 1);
    assert_eq!(draft_events[0].1, "session.created");
    assert_eq!(entries(&env.paths, "sess_prewarm").len(), 2);
    assert!(runtime_meta(&env.paths, "sess_prewarm").is_some());
}

#[tokio::test]
async fn ensure_resumes_persisted_row_when_v4_missing() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let first = make_service(&dir, None);
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"));

    let created = first
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-recover".to_string()),
            session_id: "sess_recover".to_string(),
            mode: "build".to_string(),
            model: Some(selection.clone()),
            parent_session_id: Some("sess_parent_keep".to_string()),
            trace_id: Some("trace-keep".to_string()),
        })
        .await
        .expect("create session");
    assert!(created.created);
    assert_eq!(events(&first.paths, "sess_recover").len(), 1);

    // User-renamed title must survive recovery untouched.
    {
        let conn = open_session_db(&first.paths);
        conn.execute(
            "update session set title = ?1, title_source = 'custom' where id = ?2",
            rusqlite::params!["Renamed title", "sess_recover"],
        )
        .unwrap();
    }
    let row_before = session_row(&first.paths, "sess_recover").unwrap();
    let entries_before = entries(&first.paths, "sess_recover");

    // Simulate a fresh process: same SQLite paths, empty V4 runtime.
    let (inner_bridge, runtime2) = with_bridge();
    let bridge2 = Arc::new(RecordingBridge::new(inner_bridge, None));
    let mut options = WitCodeSessionServiceOptions::new(first.paths.clone());
    options.v4_bridge = Some(Arc::clone(&bridge2) as Arc<dyn V4HostBridge>);
    let service2 = Arc::new(WitCodeSessionService::new(options));

    let other_selection = model_selection(MODEL_SECONDARY.0, MODEL_SECONDARY.1, None);
    let resumed = service2
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-recover".to_string()),
            session_id: "sess_recover".to_string(),
            mode: "plan".to_string(),
            model: Some(other_selection),
            parent_session_id: Some("sess_parent_new".to_string()),
            trace_id: Some("trace-new".to_string()),
        })
        .await
        .expect("resume persisted row");
    assert_eq!(resumed.workspace_key, "ws-recover");
    assert!(!resumed.created);
    assert!(!resumed.promoted);
    assert!(resumed.resumed);
    assert_eq!(bridge2.create_submits(), 1);

    let v4 = runtime_snapshot_json(&runtime2, "sess_recover")
        .await
        .expect("V4 session re-created");
    assert_eq!(resumed.snapshot_revision, v4["revision"].as_i64().unwrap());
    // Persisted mode/model win over the request (existing state is not overwritten).
    assert_eq!(v4["config"]["mode"], json!("build"));
    assert_eq!(v4["config"]["modelSelection"], selection);

    let row_after = session_row(&first.paths, "sess_recover").unwrap();
    assert_eq!(row_after.title, "Renamed title");
    assert_eq!(row_after.title_source, "custom");
    assert_eq!(row_after.trace_id.as_deref(), Some("trace-keep"));
    assert_eq!(row_after.parent_id.as_deref(), Some("sess_parent_keep"));
    assert_eq!(row_after.permission, row_before.permission);
    assert_eq!(row_after.time_created, row_before.time_created);
    assert_eq!(row_after.time_deleted, None);

    // No duplicate session.created / no session.resumed event on ensure.
    let events = events(&first.paths, "sess_recover");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1, "session.created");
    assert_eq!(entries(&first.paths, "sess_recover"), entries_before);
    let meta = runtime_meta(&first.paths, "sess_recover").expect("runtime meta");
    assert_eq!(meta.event_seq, 1);
    assert!(meta.v4_snapshot.is_some());
}

#[tokio::test]
async fn ensure_recovery_backfills_missing_entries_and_runtime_meta() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let first = make_service(&dir, None);
    let first_selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);

    first
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: None,
            session_id: "sess_missing_meta".to_string(),
            mode: "build".to_string(),
            model: Some(first_selection.clone()),
            parent_session_id: None,
            trace_id: Some("trace-keep".to_string()),
        })
        .await
        .expect("create session");

    // Damage the persisted state like a legacy host-created row: delete model
    // entry + runtime meta, rename title, keep execution entry.
    {
        let conn = open_session_db(&first.paths);
        conn.execute(
            "delete from session_entry where session_id = ?1 and type = 'runtime/model_selection'",
            ["sess_missing_meta"],
        )
        .unwrap();
        conn.execute(
            "delete from witcode_session_runtime where session_id = ?1",
            ["sess_missing_meta"],
        )
        .unwrap();
        conn.execute(
            "update session set title = 'Keep me', title_source = 'custom' where id = ?1",
            ["sess_missing_meta"],
        )
        .unwrap();
    }

    let (inner_bridge, runtime2) = with_bridge();
    let bridge2 = Arc::new(RecordingBridge::new(inner_bridge, None));
    let mut options = WitCodeSessionServiceOptions::new(first.paths.clone());
    options.v4_bridge = Some(Arc::clone(&bridge2) as Arc<dyn V4HostBridge>);
    let service2 = Arc::new(WitCodeSessionService::new(options));
    let request_selection = model_selection(MODEL_SECONDARY.0, MODEL_SECONDARY.1, None);

    let resumed = service2
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: None,
            session_id: "sess_missing_meta".to_string(),
            mode: "plan".to_string(),
            model: Some(request_selection.clone()),
            parent_session_id: None,
            trace_id: Some("trace-ignored".to_string()),
        })
        .await
        .expect("ensure backfills");
    assert!(resumed.resumed);
    assert!(!resumed.created);
    assert_eq!(bridge2.create_submits(), 1);

    // Execution entry was present and is not overwritten (mode stays build);
    // missing model entry is filled from the request; runtime meta is recreated.
    let entries = entries(&first.paths, "sess_missing_meta");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "runtime/execution_state");
    assert_eq!(
        entries[0].1,
        json!({ "mode": "build", "planEnabled": false })
    );
    assert_eq!(entries[1].0, "runtime/model_selection");
    assert_eq!(entries[1].1, json!({ "modelSelection": request_selection }));

    let v4 = runtime_snapshot_json(&runtime2, "sess_missing_meta")
        .await
        .expect("V4 session re-created");
    assert_eq!(v4["config"]["mode"], json!("build"));
    assert_eq!(v4["config"]["modelSelection"], request_selection);

    let row = session_row(&first.paths, "sess_missing_meta").unwrap();
    assert_eq!(row.title, "Keep me");
    assert_eq!(row.title_source, "custom");
    assert_eq!(row.trace_id.as_deref(), Some("trace-keep"));

    let events = events(&first.paths, "sess_missing_meta");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1, "session.created");

    let meta = runtime_meta(&first.paths, "sess_missing_meta").expect("runtime meta");
    assert_eq!(meta.event_seq, 1);
    assert!(meta.v4_snapshot.is_some());
}

#[tokio::test]
async fn ensure_tolerates_v4_already_exists_when_row_missing() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = make_service(&dir, None);
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);

    // Another path created the in-memory V4 session before any SQLite row.
    let ack = prewarm_v4(
        &env.runtime,
        "ws-v4",
        &workspace_str,
        "sess_v4_only",
        "build",
        Some(&selection),
    )
    .await;
    assert_eq!(ack.status, CommandAckStatus::Accepted);
    assert_eq!(env.bridge.create_submits(), 0);

    let result = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-v4".to_string()),
            session_id: "sess_v4_only".to_string(),
            mode: "build".to_string(),
            model: Some(selection.clone()),
            parent_session_id: None,
            trace_id: None,
        })
        .await
        .expect("ensure tolerates existing V4 session");
    assert_eq!(result.workspace_key, "ws-v4");
    assert!(result.created);
    assert!(!result.promoted);
    assert!(!result.resumed);
    assert_eq!(env.bridge.create_submits(), 0);
    assert_eq!(env.bridge.already_exists_rejections(), 0);

    let v4 = runtime_snapshot_json(&env.runtime, "sess_v4_only")
        .await
        .expect("V4 session preserved");
    assert_eq!(result.snapshot_revision, v4["revision"].as_i64().unwrap());
    assert_eq!(v4["config"]["modelSelection"], selection);

    let row = session_row(&env.paths, "sess_v4_only").expect("row backfilled");
    assert_eq!(row.project_id, expected_project_id(&workspace_str));
    assert_eq!(row.workspace_id.as_deref(), Some("ws-v4"));
    assert_eq!(row.task_type, "interactive");
    assert_eq!(row.title, "New session");
    assert_eq!(row.directory, workspace_str);

    let created_events = events(&env.paths, "sess_v4_only");
    assert_eq!(created_events.len(), 1);
    assert_eq!(created_events[0].1, "session.created");
    assert_eq!(entries(&env.paths, "sess_v4_only").len(), 2);
    assert!(runtime_meta(&env.paths, "sess_v4_only").is_some());

    let again = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-v4".to_string()),
            session_id: "sess_v4_only".to_string(),
            mode: "build".to_string(),
            model: None,
            parent_session_id: None,
            trace_id: None,
        })
        .await
        .expect("second ensure");
    assert!(!again.created);
    assert_eq!(env.bridge.create_submits(), 0);
    assert_eq!(events(&env.paths, "sess_v4_only").len(), 1);
}

#[tokio::test]
async fn ensure_rejects_workspace_mismatch_invalid_inputs_and_soft_deleted_rows() {
    let dir = TestDir::new();
    let workspace_a = dir.join("project-a");
    let workspace_b = dir.join("project-b");
    let path_a = workspace_a.to_string_lossy().to_string();
    let path_b = workspace_b.to_string_lossy().to_string();
    let env = make_service(&dir, None);

    env.service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: path_a.clone(),
            workspace_identity: Some("ws-a".to_string()),
            session_id: "sess_bound".to_string(),
            mode: "build".to_string(),
            model: None,
            parent_session_id: None,
            trace_id: None,
        })
        .await
        .expect("create bound session");

    // Resident workspace mismatch.
    let error = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: path_a.clone(),
            workspace_identity: Some("ws-b".to_string()),
            session_id: "sess_bound".to_string(),
            mode: "build".to_string(),
            model: None,
            parent_session_id: None,
            trace_id: None,
        })
        .await
        .expect_err("identity mismatch rejected");
    assert_code(&error, "-32602");

    let error = env
        .service
        .ensure_session_for_turn(ensure_request(&path_b, None, "sess_bound"))
        .await
        .expect_err("path mismatch rejected");
    assert_code(&error, "-32602");

    // Cold persisted row workspace mismatch (fresh service + empty V4).
    let (inner_bridge, runtime2) = with_bridge();
    let mut options = WitCodeSessionServiceOptions::new(env.paths.clone());
    options.v4_bridge = Some(Arc::clone(&inner_bridge) as Arc<dyn V4HostBridge>);
    let cold_service = Arc::new(WitCodeSessionService::new(options));
    let error = cold_service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: path_a.clone(),
            workspace_identity: Some("ws-other".to_string()),
            session_id: "sess_bound".to_string(),
            mode: "build".to_string(),
            model: None,
            parent_session_id: None,
            trace_id: None,
        })
        .await
        .expect_err("cold workspace mismatch rejected");
    assert_code(&error, "-32602");
    assert!(runtime2.snapshot("sess_bound").await.is_none());

    // Invalid inputs.
    let mut invalid_mode = ensure_request(&path_a, None, "sess_invalid_mode");
    invalid_mode.mode = "bogus".to_string();
    let error = env
        .service
        .ensure_session_for_turn(invalid_mode)
        .await
        .expect_err("invalid mode");
    assert_code(&error, "-32602");
    assert!(error.message().contains("mode must be one of"));

    let error = env
        .service
        .ensure_session_for_turn(ensure_request(&path_a, None, "   "))
        .await
        .expect_err("empty session id");
    assert_code(&error, "-32602");

    let error = env
        .service
        .ensure_session_for_turn(ensure_request("  ", None, "sess_empty_ws"))
        .await
        .expect_err("empty workspace path");
    assert_code(&error, "-32602");

    let mut invalid_model = ensure_request(&path_a, None, "sess_invalid_model");
    invalid_model.model = Some(json!({ "providerId": "witcode" }));
    let error = env
        .service
        .ensure_session_for_turn(invalid_model)
        .await
        .expect_err("invalid model");
    assert_code(&error, "-32602");
    assert!(error.message().contains("model:"));

    // Soft-deleted persisted rows are rejected and never resurrected.
    env.service
        .create_session(&json!({
            "workspacePath": path_a,
            "sessionId": "sess_soft",
            "mode": "build"
        }))
        .await
        .expect("create soft session");
    {
        let conn = open_session_db(&env.paths);
        conn.execute(
            "update session set time_deleted = 12345 where id = 'sess_soft'",
            [],
        )
        .unwrap();
    }
    let error = cold_service
        .ensure_session_for_turn(ensure_request(&path_a, None, "sess_soft"))
        .await
        .expect_err("soft-deleted row rejected");
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session not found: sess_soft");
    let row = session_row(&env.paths, "sess_soft").expect("soft row still present");
    assert_eq!(row.time_deleted, Some(12345));
    assert_eq!(row.title, "New session");
    let still_deleted: i64 = {
        let conn = open_session_db(&env.paths);
        conn.query_row(
            "select time_deleted from session where id = 'sess_soft'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(still_deleted, 12345);
    assert!(runtime2.snapshot("sess_soft").await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_concurrent_same_session_creates_once() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = make_service(&dir, Some(Duration::from_millis(10)));
    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);

    let make_request = || EnsureSessionRequest {
        workspace_path: workspace_str.clone(),
        workspace_identity: Some("ws-concurrent".to_string()),
        session_id: "sess_concurrent".to_string(),
        mode: "build".to_string(),
        model: Some(selection.clone()),
        parent_session_id: None,
        trace_id: Some("trace-concurrent".to_string()),
    };

    let service_a = Arc::clone(&env.service);
    let service_b = Arc::clone(&env.service);
    let request_a = make_request();
    let request_b = make_request();
    let task_a = tokio::spawn(async move { service_a.ensure_session_for_turn(request_a).await });
    let task_b = tokio::spawn(async move { service_b.ensure_session_for_turn(request_b).await });
    let result_a = task_a.await.expect("join a").expect("ensure a");
    let result_b = task_b.await.expect("join b").expect("ensure b");

    assert_eq!(
        usize::from(result_a.created) + usize::from(result_b.created),
        1,
        "exactly one caller creates the session"
    );
    assert!(!result_a.promoted && !result_b.promoted);
    assert_eq!(result_a.session_id, "sess_concurrent");
    assert_eq!(result_b.session_id, "sess_concurrent");
    assert_eq!(result_a.workspace_key, "ws-concurrent");
    assert_eq!(result_b.workspace_key, "ws-concurrent");
    assert_eq!(env.bridge.create_submits(), 1);
    assert_eq!(env.bridge.already_exists_rejections(), 0);

    assert!(env.runtime.snapshot("sess_concurrent").await.is_some());
    assert!(session_row(&env.paths, "sess_concurrent").is_some());
    let row_count: i64 = {
        let conn = open_session_db(&env.paths);
        conn.query_row(
            "select count(*) from session where id = 'sess_concurrent'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(row_count, 1);
    let created_events = events(&env.paths, "sess_concurrent");
    assert_eq!(created_events.len(), 1);
    assert_eq!(created_events[0].1, "session.created");
    assert_eq!(entries(&env.paths, "sess_concurrent").len(), 2);
    assert!(runtime_meta(&env.paths, "sess_concurrent").is_some());

    let after = env
        .service
        .ensure_session_for_turn(make_request())
        .await
        .expect("post-concurrency ensure");
    assert!(!after.created);
    assert_eq!(events(&env.paths, "sess_concurrent").len(), 1);
    assert_eq!(env.bridge.create_submits(), 1);
}

#[test]
fn build_create_session_payload_matches_legacy_shape() {
    let model = json!({
        "providerId": "witcode",
        "modelId": "glm-4.6",
        "options": { "reasoningLevel": "high" }
    });
    let plan = WitCodeSessionService::build_create_session_payload(
        "ws-key",
        "/tmp/project",
        "sess_1",
        "plan",
        Some(&model),
    );
    assert_eq!(
        plan,
        json!({
            "workspaceId": "ws-key",
            "cwd": "/tmp/project",
            "sessionId": "sess_1",
            "config": {
                "mode": "plan",
                "planEnabled": true,
                "modelSelection": model.clone()
            }
        })
    );
    assert_eq!(plan.as_object().unwrap().len(), 4);
    assert_eq!(plan["config"].as_object().unwrap().len(), 3);

    let build = WitCodeSessionService::build_create_session_payload(
        "ws-key",
        "/tmp/project",
        "sess_2",
        "build",
        None,
    );
    assert_eq!(
        build,
        json!({
            "workspaceId": "ws-key",
            "cwd": "/tmp/project",
            "sessionId": "sess_2",
            "config": { "mode": "build" }
        })
    );
    assert_eq!(build["config"].as_object().unwrap().len(), 1);
}

#[tokio::test]
async fn ensure_recovery_backfills_legacy_incomplete_row() {
    let dir = TestDir::new();
    let workspace = dir.join("legacy-project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = make_service(&dir, None);

    // Ensure the SQLite schema exists, then insert a legacy host fallback row:
    // `project_id='witcode-host'`, no workspace_id/path/trace/parent/permission,
    // title_source default. Timestamps are deliberately old.
    env.service
        .list_sessions(&json!({}))
        .await
        .expect("init store");
    {
        let conn = open_session_db(&env.paths);
        conn.execute(
            "insert into session (id, project_id, slug, directory, title, version, time_created, time_updated) \
             values (?1, 'witcode-host', ?1, ?2, 'New session', '0.1.0', 1000, 2000)",
            rusqlite::params!["sess_legacy", workspace_str],
        )
        .unwrap();
    }

    let selection = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);
    let resumed = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-legacy".to_string()),
            session_id: "sess_legacy".to_string(),
            mode: "plan".to_string(),
            model: Some(selection.clone()),
            parent_session_id: Some("sess_parent_legacy".to_string()),
            trace_id: Some("trace-legacy".to_string()),
        })
        .await
        .expect("ensure legacy row");
    assert_eq!(resumed.workspace_key, "ws-legacy");
    assert!(resumed.resumed);
    assert!(!resumed.created);
    assert!(!resumed.promoted);
    assert_eq!(env.bridge.create_submits(), 1);
    assert_eq!(env.bridge.already_exists_rejections(), 0);

    let v4 = runtime_snapshot_json(&env.runtime, "sess_legacy")
        .await
        .expect("V4 session created");
    assert_eq!(resumed.snapshot_revision, v4["revision"].as_i64().unwrap());
    assert_eq!(v4["config"]["mode"], json!("build"));
    assert_eq!(v4["config"]["modelSelection"], selection);

    let row = session_row(&env.paths, "sess_legacy").expect("backfilled row");
    assert_eq!(row.project_id, expected_project_id(&workspace_str));
    assert_eq!(row.workspace_id.as_deref(), Some("ws-legacy"));
    assert_eq!(row.parent_id.as_deref(), Some("sess_parent_legacy"));
    assert_eq!(row.trace_id.as_deref(), Some("trace-legacy"));
    assert_eq!(row.task_type, "interactive");
    assert_eq!(row.path.as_deref(), Some(workspace_str.as_str()));
    assert_eq!(row.title, "New session");
    assert_eq!(row.version, "0.1.0", "existing non-empty version preserved");
    let permission = json!({ "mode": "build" }).to_string();
    assert_eq!(row.permission.as_deref(), Some(permission.as_str()));
    assert_eq!(row.time_created, 1000);
    assert_eq!(row.time_updated, 2000);
    assert_eq!(row.time_deleted, None);

    let entries = entries(&env.paths, "sess_legacy");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "runtime/execution_state");
    assert_eq!(
        entries[0].1,
        json!({ "mode": "build", "planEnabled": false })
    );
    assert_eq!(entries[1].0, "runtime/model_selection");
    assert_eq!(entries[1].1, json!({ "modelSelection": selection }));

    // Recovery writes no session.created / session.resumed event.
    assert!(events(&env.paths, "sess_legacy").is_empty());
    let meta = runtime_meta(&env.paths, "sess_legacy").expect("runtime meta backfilled");
    assert_eq!(meta.state_revision, 0);
    assert_eq!(meta.event_seq, 0);
    assert_eq!(meta.closed, 0);
    assert!(meta.v4_snapshot.is_some());

    // The repaired row is now visible to listSessions.
    let listed = env
        .service
        .list_sessions(&json!({ "workspacePath": workspace_str }))
        .await
        .expect("listSessions");
    let ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["sess_legacy"]);

    // Idempotent: a second ensure changes nothing.
    let again = env
        .service
        .ensure_session_for_turn(EnsureSessionRequest {
            workspace_path: workspace_str.clone(),
            workspace_identity: Some("ws-legacy".to_string()),
            session_id: "sess_legacy".to_string(),
            mode: "build".to_string(),
            model: None,
            parent_session_id: None,
            trace_id: None,
        })
        .await
        .expect("second ensure");
    assert!(!again.created);
    assert!(!again.resumed);
    assert_eq!(env.bridge.create_submits(), 1);
    assert!(events(&env.paths, "sess_legacy").is_empty());
}
