//! Workbench / env change buses used by Stage A capabilities:
//! `workbench.onDidChange` and `env.onDidChange`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value as Json};
use witcode_extensions::wire::value_to_json;
use witcode_extensions::{ExtensionOptions, ExtensionRuntime, ExtensionsService};
use witcode_rpc::{EventListener, Subscription, Value as RpcValue};
use witcode_storage::paths::WitcodePaths;

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "witcode-extensions-events-{label}-{}-{nanos}-{counter}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn collect(
    runtime: &ExtensionRuntime,
    subscribe: fn(&ExtensionRuntime, EventListener) -> Subscription,
) -> (Arc<Mutex<Vec<Json>>>, Subscription) {
    let events = Arc::new(Mutex::new(Vec::<Json>::new()));
    let sink = Arc::clone(&events);
    let subscription = subscribe(
        runtime,
        Arc::new(move |value: RpcValue| {
            sink.lock().unwrap().push(value_to_json(&value));
        }),
    );
    (events, subscription)
}

#[test]
fn workbench_subscription_delivers_initial_report_and_changes_until_cancelled() {
    let temp = TempDir::new("workbench");
    let paths = WitcodePaths::with_base_dir(temp.path().join("base"));
    let runtime = ExtensionRuntime::new(ExtensionOptions::new(paths));
    let service = ExtensionsService::from_runtime(Arc::clone(&runtime));

    assert_eq!(runtime.workbench(), None);
    let (events, subscription) = collect(&runtime, ExtensionRuntime::subscribe_workbench);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[json!({ "sessions": [] })]
    );

    let report = Map::from_iter([(
        "sessions".to_owned(),
        json!([{
            "sessionId": "session-1",
            "workspace": { "workspacePath": "C:/ws", "workspaceIdentity": "ws-1" },
            "isDraft": false,
            "focused": true,
            "draftModel": "provider/model"
        }]),
    )]);
    service.report_workbench(&report).expect("report workbench");
    {
        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1]["sessions"][0]["sessionId"], "session-1");
        assert_eq!(recorded[1]["sessions"][0]["draftModel"], "provider/model");
    }
    // Existing `workbench()` shape is unchanged (raw last report).
    assert_eq!(
        runtime.workbench().expect("stored report"),
        json!({ "sessions": report["sessions"].clone() })
    );

    service
        .report_workbench(&Map::from_iter([("sessions".to_owned(), json!([]))]))
        .expect("second report");
    assert_eq!(events.lock().unwrap().len(), 3);

    // Dropping the subscription stops delivery.
    drop(subscription);
    service
        .report_workbench(&Map::from_iter([(
            "sessions".to_owned(),
            json!([{
                "sessionId": "session-2",
                "workspace": { "workspacePath": "C:/ws2" },
                "isDraft": true,
                "focused": true
            }]),
        )]))
        .expect("third report");
    assert_eq!(events.lock().unwrap().len(), 3);

    // A later subscriber sees the latest report as its initial frame.
    let (late_events, _late_subscription) =
        collect(&runtime, ExtensionRuntime::subscribe_workbench);
    assert_eq!(
        late_events.lock().unwrap().as_slice(),
        &[json!({
            "sessions": [{
                "sessionId": "session-2",
                "workspace": { "workspacePath": "C:/ws2" },
                "isDraft": true,
                "focused": true
            }]
        })]
    );
}

#[test]
fn env_subscription_only_emits_initial_when_reported_and_cancels_cleanly() {
    let temp = TempDir::new("env");
    let paths = WitcodePaths::with_base_dir(temp.path().join("base"));
    let runtime = ExtensionRuntime::new(ExtensionOptions::new(paths));
    let service = ExtensionsService::from_runtime(Arc::clone(&runtime));

    assert_eq!(runtime.env(), None);
    let (events, subscription) = collect(&runtime, ExtensionRuntime::subscribe_env);
    assert!(events.lock().unwrap().is_empty());

    service
        .report_env(&Map::from_iter([("locale".to_owned(), json!("zh-CN"))]))
        .expect("report env");
    assert_eq!(*events.lock().unwrap(), vec![json!({ "locale": "zh-CN" })]);
    assert_eq!(runtime.env(), Some(json!({ "locale": "zh-CN" })));

    // New subscribers receive the current value immediately.
    let (late_events, _late_subscription) = collect(&runtime, ExtensionRuntime::subscribe_env);
    assert_eq!(
        *late_events.lock().unwrap(),
        vec![json!({ "locale": "zh-CN" })]
    );

    runtime.set_env(json!({ "locale": "en-US" }));
    assert_eq!(
        *events.lock().unwrap(),
        vec![json!({ "locale": "zh-CN" }), json!({ "locale": "en-US" })]
    );
    assert_eq!(
        *late_events.lock().unwrap(),
        vec![json!({ "locale": "zh-CN" }), json!({ "locale": "en-US" })]
    );

    drop(subscription);
    runtime.set_env(json!({ "locale": "ja-JP" }));
    assert_eq!(events.lock().unwrap().len(), 2);
    assert_eq!(late_events.lock().unwrap().len(), 3);
}

#[test]
fn concurrent_subscriptions_never_see_stale_or_out_of_order_snapshots() {
    use std::sync::Barrier;
    use std::thread;

    let temp = TempDir::new("concurrent");
    let paths = WitcodePaths::with_base_dir(temp.path().join("base"));
    let runtime = ExtensionRuntime::new(ExtensionOptions::new(paths));
    // Each bus has its own write-order mutex so the sequence number assigned to
    // a report matches the order in which the runtime observes the update (two
    // writers fetching from a shared counter before calling `set_*` could
    // otherwise legitimately emit a higher sequence first).
    let workbench_write_lock = Arc::new(Mutex::new(()));
    let env_write_lock = Arc::new(Mutex::new(()));
    let next_workbench = Arc::new(AtomicU64::new(1));
    let next_env = Arc::new(AtomicU64::new(1));
    let barrier = Arc::new(Barrier::new(4));

    let mut writers = Vec::new();
    for _ in 0..2 {
        let runtime = ExtensionRuntime::clone(&runtime);
        let workbench_write_lock = Arc::clone(&workbench_write_lock);
        let env_write_lock = Arc::clone(&env_write_lock);
        let next_workbench = Arc::clone(&next_workbench);
        let next_env = Arc::clone(&next_env);
        let barrier = Arc::clone(&barrier);
        writers.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..300 {
                {
                    let _guard = workbench_write_lock.lock().unwrap();
                    let seq = next_workbench.fetch_add(1, Ordering::SeqCst);
                    runtime.set_workbench(json!({
                        "sessions": [{
                            "sessionId": format!("s-{seq}"),
                            "workspace": { "workspacePath": "C:/ws" },
                            "isDraft": false,
                            "focused": true
                        }]
                    }));
                }
                {
                    let _guard = env_write_lock.lock().unwrap();
                    let seq = next_env.fetch_add(1, Ordering::SeqCst);
                    runtime.set_env(json!({ "seq": seq }));
                }
            }
        }));
    }

    let mut readers = Vec::new();
    for _ in 0..2 {
        let runtime = ExtensionRuntime::clone(&runtime);
        let barrier = Arc::clone(&barrier);
        readers.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..30 {
                let env_events = Arc::new(Mutex::new(Vec::<u64>::new()));
                let env_sink = Arc::clone(&env_events);
                let env_sub = runtime.subscribe_env(Arc::new(move |value: RpcValue| {
                    let value = value_to_json(&value);
                    if let Some(seq) = value.get("seq").and_then(Json::as_u64) {
                        env_sink.lock().unwrap().push(seq);
                    }
                }));
                let workbench_events = Arc::new(Mutex::new(Vec::<u64>::new()));
                let workbench_sink = Arc::clone(&workbench_events);
                let workbench_sub =
                    runtime.subscribe_workbench(Arc::new(move |value: RpcValue| {
                        let value = value_to_json(&value);
                        if let Some(seq) = value
                            .get("sessions")
                            .and_then(Json::as_array)
                            .and_then(|sessions| sessions.first())
                            .and_then(|session| session.get("sessionId"))
                            .and_then(Json::as_str)
                            .and_then(|id| id.strip_prefix("s-"))
                            .and_then(|digits| digits.parse::<u64>().ok())
                        {
                            workbench_sink.lock().unwrap().push(seq);
                        }
                    }));
                thread::yield_now();
                drop(workbench_sub);
                drop(env_sub);

                let env_seen = env_events.lock().unwrap().clone();
                assert!(
                    env_seen.windows(2).all(|pair| pair[0] < pair[1]),
                    "env snapshots/events must be strictly increasing: {env_seen:?}"
                );
                let workbench_seen = workbench_events.lock().unwrap().clone();
                assert!(
                    workbench_seen.windows(2).all(|pair| pair[0] < pair[1]),
                    "workbench snapshots/events must be strictly increasing: {workbench_seen:?}"
                );
            }
        }));
    }

    for writer in writers {
        writer.join().expect("writer thread");
    }
    for reader in readers {
        reader.join().expect("reader thread");
    }
}
