mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use common::data_paths;
use serde_json::Value;
use witcode_rpc::{EventListener, Value as WireValue};
use witcode_shared::SERVICE_CHANNELS;
use witcode_worktrees::{
    implemented_channel_names, ManagedWorktreeInventoryChannel, ManagedWorktreeOptions,
    ManagedWorktreeServices, ManagedWorktreesChannel, MANAGED_WORKTREES_EVENTS,
    MANAGED_WORKTREES_METHODS, MANAGED_WORKTREE_INVENTORY_EVENTS,
    MANAGED_WORKTREE_INVENTORY_METHODS,
};

fn contract_json() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("contracts")
        .join("witcode-4.2")
        .join("service-channels.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("unable to read contract {}: {error}", path.display()));
    serde_json::from_str(&text).expect("contract json parses")
}

fn contract_channel<'a>(contract: &'a Value, channel: &str) -> &'a Value {
    contract["channels"]
        .as_array()
        .expect("channels array")
        .iter()
        .find(|entry| entry["channel"].as_str() == Some(channel))
        .unwrap_or_else(|| panic!("contract is missing channel {channel}"))
}

fn string_set(value: &Value, key: &str) -> BTreeSet<String> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} must be an array"))
        .iter()
        .map(|item| item.as_str().expect("string item").to_string())
        .collect()
}

fn member_set(value: &Value, kind: &str) -> BTreeSet<String> {
    value["members"]
        .as_array()
        .expect("members array")
        .iter()
        .filter(|member| member["kind"].as_str() == Some(kind))
        .map(|member| member["name"].as_str().expect("member name").to_string())
        .collect()
}

fn shared_channel(key: &str) -> &'static str {
    SERVICE_CHANNELS
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, name)| *name)
        .unwrap_or_else(|| panic!("SERVICE_CHANNELS missing {key}"))
}

#[test]
fn contract_channels_methods_and_events_are_fully_implemented() {
    let contract = contract_json();
    assert_eq!(
        implemented_channel_names(),
        ["managed-worktrees", "managed-worktree-inventory"]
    );
    assert_eq!(shared_channel("ManagedWorktrees"), "managed-worktrees");
    assert_eq!(
        shared_channel("ManagedWorktreeInventory"),
        "managed-worktree-inventory"
    );

    let worktrees = contract_channel(&contract, "managed-worktrees");
    assert_eq!(worktrees["serviceChannelsKey"], "ManagedWorktrees");
    let contract_methods = string_set(worktrees, "methods");
    let contract_events = string_set(worktrees, "events");
    assert_eq!(contract_methods.len(), 9);
    assert_eq!(contract_events.len(), 2);
    assert_eq!(member_set(worktrees, "method"), contract_methods);
    assert_eq!(member_set(worktrees, "event"), contract_events);
    assert_eq!(
        MANAGED_WORKTREES_METHODS
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<_>>(),
        contract_methods
    );
    assert_eq!(
        MANAGED_WORKTREES_EVENTS
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<_>>(),
        contract_events
    );
    assert_eq!(
        contract_events,
        BTreeSet::from([
            "onDidChangeCreations".to_string(),
            "onDidSettleCreation".to_string()
        ])
    );

    let inventory = contract_channel(&contract, "managed-worktree-inventory");
    assert_eq!(inventory["serviceChannelsKey"], "ManagedWorktreeInventory");
    let contract_methods = string_set(inventory, "methods");
    let contract_events = string_set(inventory, "events");
    assert_eq!(contract_methods.len(), 4);
    assert_eq!(contract_events.len(), 1);
    assert_eq!(member_set(inventory, "method"), contract_methods);
    assert_eq!(member_set(inventory, "event"), contract_events);
    assert_eq!(
        MANAGED_WORKTREE_INVENTORY_METHODS
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<_>>(),
        contract_methods
    );
    assert_eq!(
        MANAGED_WORKTREE_INVENTORY_EVENTS
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<_>>(),
        contract_events
    );
    assert_eq!(
        contract_events,
        BTreeSet::from(["onDidChangeWorktrees".to_string()])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_recognizes_every_contract_method_and_rejects_unknown_names() {
    let temp = common::TempDir::new("contract-dispatch");
    let paths = data_paths(temp.path());
    let options = ManagedWorktreeOptions::new(paths).with_repository(Arc::new(
        witcode_worktrees::InMemoryWorktreeProjectRepository::new(),
    ));
    let services = ManagedWorktreeServices::with_options(options);
    let wt_channel = ManagedWorktreesChannel::new(Arc::clone(&services.worktrees));
    let inv_channel = ManagedWorktreeInventoryChannel::new(Arc::clone(&services.inventory));

    for method in MANAGED_WORKTREES_METHODS {
        let result = wt_channel
            .dispatch(method, &WireValue::Array(Vec::new()))
            .await;
        if method == "listCreations" {
            assert_eq!(
                witcode_worktrees::wire::value_to_json(&result.unwrap()),
                serde_json::json!([])
            );
            continue;
        }
        let error = result.expect_err("missing params must fail");
        assert_ne!(error.message(), format!("Method not found: {method}"));
        assert!(
            error.message().starts_with("Missing argument"),
            "unexpected error for {method}: {}",
            error.message()
        );
    }
    for method in MANAGED_WORKTREE_INVENTORY_METHODS {
        let result = inv_channel
            .dispatch(method, &WireValue::Array(Vec::new()))
            .await;
        if method == "listWorktrees" {
            assert_eq!(
                witcode_worktrees::wire::value_to_json(&result.unwrap()),
                serde_json::json!([])
            );
            continue;
        }
        let error = result.expect_err("missing params must fail");
        assert_ne!(error.message(), format!("Method not found: {method}"));
        assert!(
            error.message().starts_with("Missing argument"),
            "unexpected error for {method}: {}",
            error.message()
        );
    }

    let error = wt_channel
        .dispatch("notAMethod", &WireValue::Array(Vec::new()))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Method not found: notAMethod");
    let error = inv_channel
        .dispatch("notAMethod", &WireValue::Array(Vec::new()))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Method not found: notAMethod");

    let noop: EventListener = Arc::new(|_| {});
    let error = wt_channel
        .listen_event("notAnEvent", Arc::clone(&noop))
        .err()
        .unwrap();
    assert_eq!(error.message(), "Event not found: notAnEvent");
    let error = inv_channel.listen_event("notAnEvent", noop).err().unwrap();
    assert_eq!(error.message(), "Event not found: notAnEvent");
}
