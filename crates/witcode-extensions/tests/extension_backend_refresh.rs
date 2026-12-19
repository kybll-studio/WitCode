//! Tests for plugin-store revision tracking and fail-closed command / mention
//! filtering: enabling, disabling or trusting a plugin must be visible to the
//! static table on the very next query without an explicit reload.

mod common;

use std::sync::Arc;

use common::*;
use serde_json::{json, Map, Value as Json};
use witcode_extensions::{
    ExtensionHostBackend, ExtensionOptions, ExtensionRuntime, ExtensionServices,
    MentionToolBackend, MentionToolResponse, PluginStore,
};
use witcode_storage::paths::WitcodePaths;

fn runtime_options(
    paths: &WitcodePaths,
    workspace: &std::path::Path,
    backend: Arc<dyn ExtensionHostBackend>,
    mention_tools: Option<Arc<dyn MentionToolBackend>>,
    store: Arc<PluginStore>,
) -> ExtensionOptions {
    ExtensionOptions {
        paths: paths.clone(),
        backend: Some(backend),
        sandbox: None,
        mention_tools,
        inventory_workspace_path: Some(workspace.to_path_buf()),
        plugin_store: Some(store),
    }
}

fn object(value: Json) -> Map<String, Json> {
    value.as_object().cloned().expect("params object")
}

#[test]
fn enable_toggle_refreshes_static_table_and_declarations() {
    let temp = TempDir::new("ext-refresh");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);

    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend: Arc<dyn ExtensionHostBackend> = TestHostBackend::running(1);
    let runtime = ExtensionRuntime::new(runtime_options(
        &paths,
        &workspace,
        backend,
        None,
        Arc::clone(&store),
    ));

    assert!(runtime.command_declared("demo-ext@inline/hello"));
    assert!(runtime
        .static_slot_item("demo-ext@inline/mention-cmd")
        .is_some());
    assert!(runtime
        .static_slot_item("demo-ext@inline/mention-tool")
        .is_some());
    assert!(runtime.static_view("demo-ext@inline/panel").is_some());

    // No reload call: the store revision change alone must invalidate the table.
    store
        .set_plugin_enabled_in_config("", "user", "demo-ext@inline", false)
        .expect("disable plugin");
    assert!(!runtime.command_declared("demo-ext@inline/hello"));
    assert!(runtime
        .static_slot_item("demo-ext@inline/mention-cmd")
        .is_none());
    assert!(runtime
        .static_slot_item("demo-ext@inline/mention-tool")
        .is_none());
    assert!(runtime.static_view("demo-ext@inline/panel").is_none());

    store
        .set_plugin_enabled_in_config("", "user", "demo-ext@inline", true)
        .expect("enable plugin");
    assert!(runtime.command_declared("demo-ext@inline/hello"));
    assert!(runtime
        .static_slot_item("demo-ext@inline/mention-cmd")
        .is_some());
    assert!(runtime.static_view("demo-ext@inline/panel").is_some());
}

#[tokio::test]
async fn execute_command_rejects_undeclared_and_disabled_commands() {
    let temp = TempDir::new("ext-exec-guard");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);

    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend = TestHostBackend::running(1);
    let services = ExtensionServices::with_options(runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend) as Arc<dyn ExtensionHostBackend>,
        None,
        Arc::clone(&store),
    ));

    services
        .extensions
        .execute_command(&object(json!({
            "commandId": "demo-ext@inline/hello",
            "scope": { "kind": "app" },
        })))
        .expect("declared command executes");
    assert_eq!(backend.state.lock().unwrap().execute_commands.len(), 1);

    // Unknown commands never reach the extension host.
    let error = services
        .extensions
        .execute_command(&object(json!({
            "commandId": "demo-ext@inline/missing",
            "scope": { "kind": "app" },
        })))
        .expect_err("undeclared command must fail");
    assert_eq!(error_code(&error).as_deref(), Some("not-declared"));
    assert_eq!(backend.state.lock().unwrap().execute_commands.len(), 1);

    // A disabled plugin's commands are not declared either.
    store
        .set_plugin_enabled_in_config("", "user", "demo-ext@inline", false)
        .expect("disable plugin");
    let error = services
        .extensions
        .execute_command(&object(json!({
            "commandId": "demo-ext@inline/hello",
            "scope": { "kind": "app" },
        })))
        .expect_err("disabled plugin command must fail");
    assert_eq!(error_code(&error).as_deref(), Some("not-declared"));
    assert_eq!(backend.state.lock().unwrap().execute_commands.len(), 1);

    store
        .set_plugin_enabled_in_config("", "user", "demo-ext@inline", true)
        .expect("enable plugin");
    services
        .extensions
        .execute_command(&object(json!({
            "commandId": "demo-ext@inline/hello",
            "scope": { "kind": "app" },
        })))
        .expect("re-enabled command executes");
    assert_eq!(backend.state.lock().unwrap().execute_commands.len(), 2);
}

#[tokio::test]
async fn mention_items_follow_plugin_enable_state_and_scope() {
    let temp = TempDir::new("ext-mention-guard");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);

    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend = TestHostBackend::running(1);
    backend.state.lock().unwrap().execute_result = Some(Ok(json!([
        { "id": "m1", "label": "Hello", "insertText": "@hello" }
    ])));
    let mention_tools = TestMentionTools::new();
    *mention_tools.result.lock().unwrap() = Ok(MentionToolResponse {
        supported: true,
        items: json!([
            { "id": "t1", "label": "Lookup", "insertText": "@lookup" }
        ]),
    });
    let services = ExtensionServices::with_options(runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend) as Arc<dyn ExtensionHostBackend>,
        Some(Arc::clone(&mention_tools) as Arc<dyn MentionToolBackend>),
        Arc::clone(&store),
    ));

    let session_scope = json!({
        "kind": "session",
        "workspace": { "workspacePath": "/ws" },
        "sessionId": "s1",
    });

    let command = to_json(
        &services
            .extensions
            .provide_mention_items(&object(json!({
                "entry": "demo-ext@inline/mention-cmd",
                "query": "he",
                "scope": session_scope.clone(),
                "seq": 1,
            })))
            .expect("mention command"),
    );
    assert_eq!(command["status"], "ok");
    assert_eq!(command["items"][0]["id"], "m1");

    // Tool targets only resolve inside a session scope.
    let no_session = to_json(
        &services
            .extensions
            .provide_mention_items(&object(json!({
                "entry": "demo-ext@inline/mention-tool",
                "query": "lo",
                "scope": { "kind": "app" },
                "seq": 2,
            })))
            .expect("mention tool without session"),
    );
    assert_eq!(no_session["status"], "error");
    assert_eq!(no_session["code"], "no-session");
    assert!(mention_tools.requests.lock().unwrap().is_empty());

    let tool = to_json(
        &services
            .extensions
            .provide_mention_items(&object(json!({
                "entry": "demo-ext@inline/mention-tool",
                "query": "lo",
                "scope": json!({
                    "kind": "session",
                    "workspace": { "workspacePath": "/ws" },
                    "sessionId": "s1",
                }),
                "seq": 3,
            })))
            .expect("mention tool"),
    );
    assert_eq!(tool["status"], "ok");
    assert_eq!(tool["items"][0]["id"], "t1");
    {
        let requests = mention_tools.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].plugin_id, "demo-ext@inline");
        assert_eq!(requests[0].tool_id, "lookup");
        assert_eq!(requests[0].session_id, "s1");
    }

    // Disabling the plugin removes every mention entry, including tool targets.
    store
        .set_plugin_enabled_in_config("", "user", "demo-ext@inline", false)
        .expect("disable plugin");
    let disabled_command = to_json(
        &services
            .extensions
            .provide_mention_items(&object(json!({
                "entry": "demo-ext@inline/mention-cmd",
                "query": "he",
                "scope": session_scope,
                "seq": 4,
            })))
            .expect("disabled mention command"),
    );
    assert_eq!(disabled_command["status"], "error");
    assert_eq!(disabled_command["code"], "not-declared");

    let disabled_tool = to_json(
        &services
            .extensions
            .provide_mention_items(&object(json!({
                "entry": "demo-ext@inline/mention-tool",
                "query": "lo",
                "scope": {
                    "kind": "session",
                    "workspace": { "workspacePath": "/ws" },
                    "sessionId": "s1",
                },
                "seq": 5,
            })))
            .expect("disabled mention tool"),
    );
    assert_eq!(disabled_tool["status"], "error");
    assert_eq!(disabled_tool["code"], "not-declared");
    assert_eq!(mention_tools.requests.lock().unwrap().len(), 1);
}
