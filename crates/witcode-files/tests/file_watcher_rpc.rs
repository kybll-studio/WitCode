mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{call_args, get_str, obj, recv_within, rpc_error, s, Harness};
use witcode_files::file_watcher::register_file_watcher_service;
use witcode_files::{FileWatcherService, FileWatcherServiceOptions};
use witcode_rpc::Value;

fn test_service() -> Arc<FileWatcherService> {
    Arc::new(FileWatcherService::with_options(
        FileWatcherServiceOptions {
            debounce_ms: 40,
            max_wait_ms: 250,
        },
    ))
}

fn normalize(path: &std::path::Path) -> PathBuf {
    witcode_files::util::resolve_lexical_path(&path.to_string_lossy())
}

async fn wait_for_subscription() {
    // `ChannelClient::listen` resolves as soon as the request is sent; give the
    // server pump a moment to register the listener before mutating the folder.
    tokio::time::sleep(Duration::from_millis(120)).await;
}

#[tokio::test]
async fn watch_emits_debounced_change_and_unwatch_stops_events() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let service = test_service();
    let harness = Harness::new().await;
    register_file_watcher_service(&harness.server, Arc::clone(&service));
    let channel = harness.channel("file-watcher");
    let root_text = root.to_string_lossy().into_owned();

    let watched = channel
        .call("watch", call_args(obj(vec![("path", s(&root_text))])))
        .await
        .unwrap();
    let id = get_str(&watched, "id").to_owned();
    assert_eq!(id, "0");

    let mut subscription = channel
        .listen("onDynamicChange", Value::String(id.clone()))
        .await
        .unwrap();
    wait_for_subscription().await;

    let file_path = root.join("a.txt");
    fs::write(&file_path, "hello").unwrap();
    let event = recv_within(Duration::from_secs(5), subscription.recv())
        .await
        .expect("change event");
    assert_eq!(get_str(&event, "dirPath"), root_text);
    let changed = get_str(&event, "changedPath");
    assert_eq!(
        normalize(std::path::Path::new(changed)),
        normalize(&file_path)
    );

    // Unwatch removes the watcher and further changes produce no events.
    let unwatch = channel
        .call("unwatch", call_args(obj(vec![("id", s(&id))])))
        .await
        .unwrap();
    assert_eq!(unwatch, Value::Undefined);
    assert_eq!(service.active_watcher_count(), 0);

    tokio::time::sleep(Duration::from_millis(80)).await;
    fs::write(root.join("b.txt"), "after unwatch").unwrap();
    let quiet = tokio::time::timeout(Duration::from_millis(500), subscription.recv()).await;
    assert!(quiet.is_err(), "unwatched path must not emit events");
}

#[tokio::test]
async fn recursive_watch_reports_nested_file_changes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("sub")).unwrap();
    let service = test_service();
    let harness = Harness::new().await;
    register_file_watcher_service(&harness.server, Arc::clone(&service));
    let channel = harness.channel("file-watcher");

    let watched = channel
        .call(
            "watch",
            call_args(obj(vec![
                ("path", s(&root.to_string_lossy())),
                ("recursive", Value::Bool(true)),
            ])),
        )
        .await
        .unwrap();
    let id = get_str(&watched, "id").to_owned();
    let mut subscription = channel
        .listen("onDynamicChange", Value::String(id.clone()))
        .await
        .unwrap();
    wait_for_subscription().await;

    let nested = root.join("sub").join("nested.txt");
    fs::write(&nested, "nested").unwrap();
    let event = recv_within(Duration::from_secs(5), subscription.recv())
        .await
        .expect("recursive change event");
    assert_eq!(get_str(&event, "dirPath"), root.to_string_lossy().as_ref());
    let changed = get_str(&event, "changedPath");
    assert_eq!(normalize(std::path::Path::new(changed)), normalize(&nested));

    // Non-recursive watcher id list is independent and cleanup releases it.
    channel
        .call("unwatch", call_args(obj(vec![("id", s(&id))])))
        .await
        .unwrap();
    assert_eq!(service.active_watcher_count(), 0);
}

#[tokio::test]
async fn dispose_all_and_errors_for_bad_watch_targets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let service = test_service();
    let harness = Harness::new().await;
    register_file_watcher_service(&harness.server, Arc::clone(&service));
    let channel = harness.channel("file-watcher");

    // Missing directory is wrapped with the upstream Chinese error prefix.
    let missing = root.join("missing");
    let error = channel
        .call(
            "watch",
            call_args(obj(vec![("path", s(&missing.to_string_lossy()))])),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .starts_with(&format!("无法监视目录 '{}':", missing.to_string_lossy())));
    assert_eq!(service.active_watcher_count(), 0);

    let first = channel
        .call(
            "watch",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap();
    let second = channel
        .call(
            "watch",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&first, "id"), "1");
    assert_eq!(get_str(&second, "id"), "2");
    assert_eq!(service.active_watcher_count(), 2);

    let disposed = channel
        .call("disposeAll", common::args(vec![]))
        .await
        .unwrap();
    assert_eq!(disposed, Value::Undefined);
    assert_eq!(service.active_watcher_count(), 0);

    // Unwatching an unknown id is a no-op; stale event subscriptions return an
    // empty subscription (upstream Event.None) rather than failing.
    let unwatch = channel
        .call("unwatch", call_args(obj(vec![("id", s("999"))])))
        .await
        .unwrap();
    assert_eq!(unwatch, Value::Undefined);
    let stale = witcode_rpc::ServerChannel::<String>::listen(
        &*service,
        Arc::new("ctx".to_owned()),
        "onDynamicChange",
        Value::String("999".to_owned()),
        Arc::new(|_| panic!("stale subscription must never fire")),
    );
    assert!(stale.is_ok());

    let unknown = channel
        .call("nope", common::args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&unknown).message, "Method not found: nope");
}
