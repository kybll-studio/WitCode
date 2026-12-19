//! Compares the crate's implemented channel/method/event metadata against the
//! WitCode v4.2.0 contract JSON (`contracts/witcode-4.2/service-channels.json`)
//! and the shared channel-name constants.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;
use witcode_plugin_ui::{
    events_implemented, implementation_for, implemented_channel_names, methods_implemented,
    IMPLEMENTED_CHANNELS, SERVICE_CHANNELS,
};
use witcode_shared::channels::service_channels;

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
    let channels = [
        ("PluginUiBridge", service_channels::PLUGIN_UI_BRIDGE),
        ("PluginUiSampling", service_channels::PLUGIN_UI_SAMPLING),
        ("PluginUiAppTools", service_channels::PLUGIN_UI_APP_TOOLS),
    ];
    for (key, channel) in channels {
        assert_eq!(
            shared_channel(key),
            channel,
            "shared channel name for {key}"
        );
    }
    assert_eq!(
        implemented_channel_names(),
        [
            "plugin-ui-bridge",
            "plugin-ui-sampling",
            "plugin-ui-app-tools",
            "gen-ui"
        ]
    );
    assert_eq!(IMPLEMENTED_CHANNELS.len(), 4);

    let mut total_methods = 0usize;
    let mut total_events = 0usize;
    for implementation in IMPLEMENTED_CHANNELS {
        let entry = contract_channel(&contract, implementation.channel);
        let contract_methods = string_set(entry, "methods");
        let contract_events = string_set(entry, "events");
        let implemented_methods: BTreeSet<String> = methods_implemented(implementation.channel)
            .iter()
            .map(|method| method.to_string())
            .collect();
        assert_eq!(
            implemented_methods, contract_methods,
            "methods mismatch for {}",
            implementation.channel
        );
        let implemented_events: BTreeSet<String> = events_implemented(implementation.channel)
            .iter()
            .map(|event| event.to_string())
            .collect();
        assert_eq!(
            implemented_events, contract_events,
            "events mismatch for {}",
            implementation.channel
        );
        let member_methods: BTreeSet<String> = entry["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|member| member["kind"].as_str() == Some("method"))
            .map(|member| member["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            member_methods, contract_methods,
            "members methods for {}",
            implementation.channel
        );
        assert_eq!(
            entry["properties"].as_array().map(Vec::len),
            Some(0),
            "unexpected properties in {}",
            implementation.channel
        );
        assert!(implementation_for(implementation.channel).is_some());
        total_methods += implemented_methods.len();
        total_events += implemented_events.len();
    }
    // 12 + 2 + 4 + 5 = 23 methods, 1 event (gen-ui onStateChanged).
    assert_eq!(total_methods, 23);
    assert_eq!(total_events, 1);
    assert_eq!(methods_implemented("gen-ui").len(), 5);
    assert_eq!(events_implemented("gen-ui"), &["onStateChanged"]);
    assert_eq!(methods_implemented("unknown"), &[] as &[&str]);
    assert_eq!(events_implemented("unknown"), &[] as &[&str]);
    assert!(implementation_for("unknown").is_none());
}
