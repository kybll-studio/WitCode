mod common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{
    register_device_sync_state_channel, DeviceSyncStateOptions, DeviceSyncStateService,
};

#[tokio::test]
async fn device_sync_state_records_persists_and_tolerates_corrupt_files() {
    let dir = TempDir::new("device-sync-state");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let clock_for_service = Arc::clone(&clock);
    let service = DeviceSyncStateService::with_options(DeviceSyncStateOptions {
        paths: paths.clone(),
        file_path: None,
        now: Some(Arc::new(move || clock_for_service.load(Ordering::SeqCst))),
    });
    let state_file = paths.app_config_dir().join("data-sync-state.json");
    assert_eq!(service.file_path(), state_file.as_path());

    let harness = Harness::new(Duration::from_millis(200)).await;
    register_device_sync_state_channel(&harness.server, Arc::new(service));
    let channel = harness.client.get_channel("device-sync-state");

    let initial = to_json(&call_no_args(&channel, "getDeviceSyncStates").await);
    assert_eq!(initial, json!({}));

    let recorded = call_json(
        &channel,
        "recordDeviceSyncResult",
        json!({ "sourceServerId": "server-a", "result": "success" }),
    )
    .await;
    assert_eq!(recorded["lastSyncAt"].as_f64(), Some(1_700_000_000_000.0));
    assert_eq!(recorded["lastResult"], "success");

    let persisted = read_json(&state_file);
    assert_eq!(persisted["version"], json!(1));
    assert_eq!(
        persisted["devices"]["server-a"]["lastSyncAt"],
        json!(1_700_000_000_000i64)
    );
    assert_eq!(persisted["devices"]["server-a"]["lastResult"], "success");

    clock.store(1_700_000_050_000, Ordering::SeqCst);
    let recorded = call_json(
        &channel,
        "recordDeviceSyncResult",
        json!({ "sourceServerId": "server-b", "result": "partial" }),
    )
    .await;
    assert_eq!(recorded["lastSyncAt"].as_f64(), Some(1_700_000_050_000.0));
    assert_eq!(recorded["lastResult"], "partial");

    // Overwriting the same source server updates its state.
    clock.store(1_700_000_100_000, Ordering::SeqCst);
    let recorded = call_json(
        &channel,
        "recordDeviceSyncResult",
        json!({ "sourceServerId": "server-a", "result": "failed" }),
    )
    .await;
    assert_eq!(recorded["lastResult"], "failed");

    let states = to_json(&call_no_args(&channel, "getDeviceSyncStates").await);
    assert_eq!(states["server-a"]["lastResult"], "failed");
    assert_eq!(
        states["server-a"]["lastSyncAt"].as_f64(),
        Some(1_700_000_100_000.0)
    );
    assert_eq!(states["server-b"]["lastResult"], "partial");
    assert_eq!(
        states["server-b"]["lastSyncAt"].as_f64(),
        Some(1_700_000_050_000.0)
    );

    let invalid = call_error(
        &channel,
        "recordDeviceSyncResult",
        json!({ "sourceServerId": "server-a", "result": "unknown" }),
    )
    .await;
    assert!(
        invalid.contains("invalid device sync result: unknown"),
        "unexpected error: {invalid}"
    );

    // Read-only listing degrades to an empty map on corrupt files, while writes
    // fail loudly instead of overwriting unreadable state (upstream contract).
    write_text(&state_file, "not valid json");
    let corrupt = to_json(&call_no_args(&channel, "getDeviceSyncStates").await);
    assert_eq!(corrupt, json!({}));
    let corrupt_write = call_error(
        &channel,
        "recordDeviceSyncResult",
        json!({ "sourceServerId": "server-c", "result": "success" }),
    )
    .await;
    assert!(
        corrupt_write.contains("not valid JSON"),
        "unexpected error: {corrupt_write}"
    );
    assert_eq!(
        std::fs::read_to_string(&state_file).unwrap(),
        "not valid json"
    );

    std::fs::remove_file(&state_file).unwrap();
    let recorded = call_json(
        &channel,
        "recordDeviceSyncResult",
        json!({ "sourceServerId": "server-c", "result": "success" }),
    )
    .await;
    assert_eq!(recorded["lastResult"], "success");
    let states = to_json(&call_no_args(&channel, "getDeviceSyncStates").await);
    assert_eq!(states["server-c"]["lastResult"], "success");
    assert!(states.get("server-a").is_none());
}
