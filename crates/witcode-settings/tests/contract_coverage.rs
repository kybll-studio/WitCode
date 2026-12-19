//! Compares the crate's implemented channel/method/event metadata against the
//! WitCode v4.2.0 contract JSON (`contracts/witcode-4.2/service-channels.json`) and
//! against the shared channel-name constants.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;
use witcode_settings::channels::implemented_channel_names;
use witcode_settings::contract::{channels as names, IMPLEMENTED_CHANNELS};
use witcode_settings::{
    events_implemented, implementation_for, methods_implemented, SERVICE_CHANNELS,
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
    let core_channels = [
        ("Setting", names::SETTING),
        ("Credential", names::CREDENTIAL),
        ("System", names::SYSTEM),
        ("OnboardingRecord", names::ONBOARDING_RECORD),
    ];
    let mut total_methods = 0usize;
    let mut total_events = 0usize;
    for (key, channel) in core_channels {
        assert_eq!(
            shared_channel(key),
            channel,
            "shared channel name for {key}"
        );
        let entry = contract_channel(&contract, channel);
        let contract_methods = string_set(entry, "methods");
        let contract_events = string_set(entry, "events");
        let implementation = implementation_for(channel)
            .unwrap_or_else(|| panic!("no implementation metadata for {channel}"));
        assert_eq!(
            implementation.channel, channel,
            "implementation channel constant"
        );
        let implemented_methods: BTreeSet<String> = methods_implemented(channel)
            .iter()
            .map(|method| method.to_string())
            .collect();
        assert_eq!(
            implemented_methods, contract_methods,
            "methods mismatch for {channel}"
        );
        let implemented_events: BTreeSet<String> = events_implemented(channel)
            .iter()
            .map(|event| event.to_string())
            .collect();
        assert_eq!(
            implemented_events, contract_events,
            "events mismatch for {channel}"
        );
        // The per-channel method arrays in the contract must match `members`.
        let member_methods: BTreeSet<String> = entry["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|member| member["kind"].as_str() == Some("method"))
            .map(|member| member["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            member_methods, contract_methods,
            "members methods for {channel}"
        );
        assert_eq!(
            entry["properties"].as_array().map(Vec::len),
            Some(0),
            "unexpected properties in {channel}"
        );
        total_methods += implemented_methods.len();
        total_events += implemented_events.len();
    }
    // 5 + 5 + 3 + 9 = 22 methods across the four core services; no events.
    assert_eq!(total_methods, 22);
    assert_eq!(total_events, 0);

    // Host-private onDidUpdate is not part of the RPC contract (setting.events is []).
    let setting = implementation_for(names::SETTING).unwrap();
    assert!(setting.events.is_empty());
    assert_eq!(setting.host_only_events, &["onDidUpdate"]);
}

#[test]
fn broadcast_channel_matches_contract() {
    let contract = contract_json();
    assert_eq!(shared_channel("Broadcast"), names::BROADCAST);
    let entry = contract_channel(&contract, names::BROADCAST);
    let contract_methods = string_set(entry, "methods");
    let contract_events = string_set(entry, "events");
    assert_eq!(
        methods_implemented(names::BROADCAST)
            .iter()
            .map(|method| method.to_string())
            .collect::<BTreeSet<_>>(),
        contract_methods
    );
    assert_eq!(
        events_implemented(names::BROADCAST)
            .iter()
            .map(|event| event.to_string())
            .collect::<BTreeSet<_>>(),
        contract_events
    );
    assert_eq!(contract_methods.len(), 5);
    assert_eq!(contract_events, BTreeSet::from(["onMessage".to_string()]));
}

#[test]
fn implemented_channel_names_are_resolved_from_shared_constants() {
    assert_eq!(
        implemented_channel_names(),
        [
            "setting",
            "credential",
            "system",
            "onboarding-record",
            "broadcast"
        ]
    );
    assert_eq!(IMPLEMENTED_CHANNELS.len(), 5);
    let contract = contract_json();
    for implementation in IMPLEMENTED_CHANNELS {
        let entry = contract_channel(&contract, implementation.channel);
        assert_eq!(
            implementation.methods.len(),
            entry["methods"].as_array().unwrap().len(),
            "method count for {}",
            implementation.channel
        );
        assert_eq!(
            implementation.events.len(),
            entry["events"].as_array().unwrap().len(),
            "event count for {}",
            implementation.channel
        );
    }
    // Aggregate counts: 27 contract methods, 1 contract event, 1 host-only event.
    let methods: usize = IMPLEMENTED_CHANNELS
        .iter()
        .map(|implementation| implementation.methods.len())
        .sum();
    let events: usize = IMPLEMENTED_CHANNELS
        .iter()
        .map(|implementation| implementation.events.len())
        .sum();
    let host_only: usize = IMPLEMENTED_CHANNELS
        .iter()
        .map(|implementation| implementation.host_only_events.len())
        .sum();
    assert_eq!((methods, events, host_only), (27, 1, 1));
}
