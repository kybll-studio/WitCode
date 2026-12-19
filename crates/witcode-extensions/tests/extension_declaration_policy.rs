//! Declaration policy wiring (G1 A2): declarations pushed to the extension host carry
//! `grants` / `grantedGrants` / `protocols`, `grantedGrants` is fail-closed, and
//! `grant` / `revoke` re-push declarations immediately without re-emitting the static table.

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{json, Value as Json};
use witcode_extensions::{ExtensionHostBackend, ExtensionOptions, ExtensionRuntime, PluginStore};
use witcode_rpc::Value as RpcValue;
use witcode_storage::paths::WitcodePaths;

fn runtime_options(
    paths: &WitcodePaths,
    workspace: &std::path::Path,
    backend: Arc<dyn ExtensionHostBackend>,
    store: Arc<PluginStore>,
) -> ExtensionOptions {
    ExtensionOptions {
        paths: paths.clone(),
        backend: Some(backend),
        sandbox: None,
        mention_tools: None,
        inventory_workspace_path: Some(workspace.to_path_buf()),
        plugin_store: Some(store),
    }
}

#[test]
fn declarations_carry_policy_and_repush_on_grant_and_revoke() {
    let temp = TempDir::new("decl-policy");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);

    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend = TestHostBackend::running(1);
    let runtime = ExtensionRuntime::new(runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend) as Arc<dyn ExtensionHostBackend>,
        Arc::clone(&store),
    ));

    // Initial `refresh_static_table` pushes one declaration with the manifest policy fields
    // and no effective grants yet (fail-closed).
    {
        let state = backend.state.lock().unwrap();
        assert_eq!(state.declarations.len(), 1);
        let plugins = state.declarations[0]["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), 1);
        let decl = &plugins[0];
        assert_eq!(decl["pluginId"], "demo-ext@inline");
        assert_eq!(decl["grants"], json!(["sessions.write", "notifications"]));
        assert_eq!(decl["grantedGrants"], json!([]));
        assert_eq!(decl["protocols"], json!({ "sessions": 1, "rows": 4 }));
        let object = decl.as_object().unwrap();
        // Wire name is camelCase `grantedGrants`, present even when empty.
        assert!(object.contains_key("grantedGrants"));
        assert!(!object.contains_key("granted_grants"));
    }

    // The declared policy fields are only for the host declarations; the static table
    // contributions shown to the UI must not gain `grantedGrants`.
    let events = Arc::new(Mutex::new(Vec::<Json>::new()));
    let sink = Arc::clone(&events);
    let _subscription = runtime.subscribe_contributions(Arc::new(move |value: RpcValue| {
        sink.lock().unwrap().push(to_json(&value));
    }));
    let static_event = {
        let captured = events.lock().unwrap();
        captured
            .iter()
            .find(|event| event["kind"] == "static")
            .cloned()
            .expect("initial static table event")
    };
    let table_text = static_event["table"].to_string();
    assert!(!table_text.contains("grantedGrants"));
    assert!(!table_text.contains("granted_grants"));
    let contribution_count = events.lock().unwrap().len();

    // Grant -> declarations are re-pushed with `grantedGrants` equal to the declared tiers,
    // without re-emitting static contributions.
    runtime
        .grant(
            "demo-ext@inline",
            &[
                "sessions.read".to_owned(),
                "sessions.write".to_owned(),
                "notifications".to_owned(),
            ],
        )
        .expect("grant declared tiers");
    assert_eq!(events.lock().unwrap().len(), contribution_count);
    {
        let state = backend.state.lock().unwrap();
        assert_eq!(state.declarations.len(), 2);
        let plugins = state.declarations.last().unwrap()["plugins"]
            .as_array()
            .unwrap();
        assert_eq!(plugins.len(), 1);
        let decl = &plugins[0];
        assert_eq!(decl["pluginId"], "demo-ext@inline");
        assert_eq!(decl["grants"], json!(["sessions.write", "notifications"]));
        assert_eq!(
            decl["grantedGrants"],
            json!(["sessions.write", "notifications"])
        );
        assert_eq!(decl["protocols"], json!({ "sessions": 1, "rows": 4 }));
    }

    // Revoke -> declarations are re-pushed immediately with `grantedGrants == []`.
    runtime.revoke("demo-ext@inline").expect("revoke");
    assert_eq!(events.lock().unwrap().len(), contribution_count);
    {
        let state = backend.state.lock().unwrap();
        assert_eq!(state.declarations.len(), 3);
        let plugins = state.declarations.last().unwrap()["plugins"]
            .as_array()
            .unwrap();
        assert_eq!(plugins.len(), 1);
        let decl = &plugins[0];
        assert_eq!(decl["pluginId"], "demo-ext@inline");
        assert_eq!(decl["grants"], json!(["sessions.write", "notifications"]));
        assert_eq!(decl["grantedGrants"], json!([]));
        assert!(decl.as_object().unwrap().contains_key("grantedGrants"));
    }
}

#[test]
fn partial_grant_record_is_fail_closed_and_disabled_plugin_is_not_declared() {
    let temp = TempDir::new("decl-policy-partial");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);

    // The persisted record only covers `sessions.read`, not the declared
    // `sessions.write` + `notifications`; any unmet declaration -> empty grantedGrants.
    write_json(
        &paths.extensions_grants_file(),
        &json!({
            "version": 1,
            "plugins": {
                "demo-ext@inline": {
                    "grants": ["sessions.read"],
                    "consentedVersion": "1.2.0",
                    "consentedAt": 1_700_000_000_000i64,
                    "consentRevision": 2
                }
            }
        }),
    );

    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend = TestHostBackend::running(1);
    let runtime = ExtensionRuntime::new(runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend) as Arc<dyn ExtensionHostBackend>,
        Arc::clone(&store),
    ));

    {
        let state = backend.state.lock().unwrap();
        let declarations = state.declarations.last().expect("initial declarations");
        let plugins = declarations["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0]["pluginId"], "demo-ext@inline");
        assert_eq!(
            plugins[0]["grants"],
            json!(["sessions.write", "notifications"])
        );
        assert_eq!(plugins[0]["grantedGrants"], json!([]));
        assert_eq!(plugins[0]["protocols"], json!({ "sessions": 1, "rows": 4 }));
    }

    // Disabling the plugin removes it from the declarations on the next refresh.
    store
        .set_plugin_enabled_in_config("", "user", "demo-ext@inline", false)
        .expect("disable plugin");
    runtime.refresh_for_plugins();
    {
        let state = backend.state.lock().unwrap();
        let declarations = state.declarations.last().expect("refreshed declarations");
        assert_eq!(declarations["plugins"], json!([]));
    }
}
