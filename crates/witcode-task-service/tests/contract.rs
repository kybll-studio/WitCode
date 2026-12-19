mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use witcode_rpc::{ServerChannel, Value};
use witcode_task_service::{
    validate_contract, WitCodeTaskChannel, WitCodeTaskService, IMPLEMENTED_EVENTS,
    IMPLEMENTED_METHODS,
};

fn contract_lists() -> (Vec<String>, Vec<String>) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/witcode-4.2/service-channels.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {} failed: {error}", path.display()));
    let value: Json = serde_json::from_str(&raw).expect("contract json");
    let channels = value
        .get("channels")
        .and_then(Json::as_array)
        .expect("channels array");
    let channel = channels
        .iter()
        .find(|channel| channel.get("channel").and_then(Json::as_str) == Some("witcode-task"))
        .expect("witcode-task channel in contract");
    let methods = channel
        .get("methods")
        .and_then(Json::as_array)
        .expect("methods array")
        .iter()
        .map(|item| item.as_str().expect("method string").to_string())
        .collect();
    let events = channel
        .get("events")
        .and_then(Json::as_array)
        .expect("events array")
        .iter()
        .map(|item| item.as_str().expect("event string").to_string())
        .collect();
    (methods, events)
}

#[test]
fn contract_lists_match_implementation() {
    let (methods, events) = contract_lists();
    assert_eq!(methods.len(), 66, "contract methods count");
    assert_eq!(events.len(), 6, "contract events count");
    assert_eq!(IMPLEMENTED_METHODS.len(), 66);
    assert_eq!(IMPLEMENTED_EVENTS.len(), 6);
    validate_contract(&methods, &events).unwrap_or_else(|error| panic!("{error}"));
    for method in IMPLEMENTED_METHODS {
        assert!(
            methods.iter().any(|item| item == method),
            "implemented method `{method}` missing from contract"
        );
    }
    for event in IMPLEMENTED_EVENTS {
        assert!(
            events.iter().any(|item| item == event),
            "implemented event `{event}` missing from contract"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_method_and_event_wire_messages() {
    let temp = TempDir::new("contract-unknown");
    let service = WitCodeTaskService::new(paths_for(&temp)).expect("service");
    let harness = Harness::new(service.clone(), Duration::from_secs(5)).await;

    let error = harness
        .call_raw("doesNotExist", json!({}))
        .await
        .expect_err("unknown method must fail");
    assert!(error.as_rpc().is_some(), "expected structured RPC error");
    assert_eq!(error.message(), "Method not found: doesNotExist");

    let channel = WitCodeTaskChannel::new(service.clone());
    let listener: witcode_rpc::EventListener = Arc::new(|_: Value| {});
    let error = channel
        .listen(
            Arc::new("test-ctx".to_string()),
            "onUnknownEvent",
            Value::Undefined,
            listener.clone(),
        )
        .err()
        .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: onUnknownEvent");

    // Known event with an invalid argument yields a structured InvalidParams
    // error rather than Event not found.
    let error = channel
        .listen(
            Arc::new("test-ctx".to_string()),
            "onDynamicStreamEvent",
            Value::Undefined,
            listener,
        )
        .err()
        .expect("invalid event arg must fail");
    assert!(
        error.message().starts_with("InvalidParams:"),
        "unexpected error: {}",
        error.message()
    );

    drop(harness);
    drop(service);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_implemented_method_dispatches_without_method_not_found() {
    let temp = TempDir::new("contract-dispatch");
    let service = WitCodeTaskService::new(paths_for(&temp)).expect("service");
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    for method in IMPLEMENTED_METHODS {
        let result = harness.call_raw(method, json!({})).await;
        match result {
            Ok(_) => {}
            Err(error) => {
                assert!(
                    error.as_rpc().is_some(),
                    "{method} returned non-RPC error: {}",
                    error.message()
                );
                let message = error.message();
                assert!(
                    !message.starts_with("Method not found:"),
                    "{method} is not dispatched: {message}"
                );
                assert!(!message.is_empty(), "{method} returned empty error");
            }
        }
    }

    drop(harness);
    drop(service);
}
