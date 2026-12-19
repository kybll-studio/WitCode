mod support;

use std::fs;
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use witcode_rpc::Value;

fn call_result(
    harness: &Harness,
    channel: &str,
    method: &str,
    call_args: Vec<Json>,
) -> Result<Value, String> {
    let ch = harness.client.get_channel(channel.to_owned());
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            ch.call(method, args(call_args))
                .await
                .map_err(|error| error.message())
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_project_changes_capabilities_and_did_change_event() {
    let (temp, host, harness) = setup("project-changes").await;
    let ws = temp.join("ws");
    fs::create_dir_all(&ws).unwrap();

    let ch = harness.client.get_channel("window-project-changes");
    let capabilities = ch
        .call("getCapabilities", args(vec![]))
        .await
        .expect("getCapabilities");
    let capabilities = to_json(&capabilities);
    assert_eq!(capabilities, json!({ "version": 1 }));

    let mut sub = ch
        .listen("onDidChange", args(vec![]))
        .await
        .expect("listen onDidChange");

    // saveProject notifies state:projects -> onDidChange fires.
    let project_channel = harness.client.get_channel("project");
    let saved = project_channel
        .call(
            "saveProject",
            args(vec![
                json!({ "roots": [ws.to_string_lossy()], "name": "Changes" }),
            ]),
        )
        .await
        .expect("saveProject");
    let saved = to_json(&saved);
    let project_id = str_field(&saved, "id").to_owned();

    let event = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("event timeout")
        .expect("event subscription closed");
    assert_eq!(to_json(&event), Json::Null);

    // deleteProject also notifies.
    project_channel
        .call("deleteProject", args(vec![json!(project_id)]))
        .await
        .expect("deleteProject");
    let event = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("event timeout")
        .expect("event subscription closed");
    assert_eq!(to_json(&event), Json::Null);

    // setProjectDisplayOrder notifies only when normalized order changes.
    let controller_channel = harness.client.get_channel("window-controller");
    controller_channel
        .call(
            "setProjectDisplayOrder",
            args(vec![
                json!({ "order": [{ "hostId": "local", "projectId": "p1" }] }),
            ]),
        )
        .await
        .expect("setProjectDisplayOrder");
    let event = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("event timeout")
        .expect("event subscription closed");
    assert_eq!(to_json(&event), Json::Null);

    // Repeating the same order is a no-op and does not broadcast.
    controller_channel
        .call(
            "setProjectDisplayOrder",
            args(vec![
                json!({ "order": [{ "hostId": "local", "projectId": "p1" }] }),
            ]),
        )
        .await
        .expect("setProjectDisplayOrder noop");
    let no_event = tokio::time::timeout(Duration::from_millis(250), sub.recv()).await;
    assert!(no_event.is_err(), "unchanged order must not notify");

    // Unknown event / method error text.
    let changes_channel =
        witcode_project::WindowProjectChangesChannel::new(host.window_project_changes.clone());
    let listen_err = direct_listen(
        &changes_channel,
        std::sync::Arc::new("ctx".to_owned()),
        "onSomethingElse",
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(listen_err.message(), "Event not found: onSomethingElse");
    assert_eq!(
        call_result(&harness, "window-project-changes", "nope", vec![]).unwrap_err(),
        "Method not found: nope"
    );
}
