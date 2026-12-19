//! Real `HostMcpPluginUiBackend` authorization tests (F3) and
//! `openMcpUiInstance` session ownership rejection through the agent channel.
//!
//! Uses a real temporary plugin catalog (`.witcode-plugin/plugin.json` +
//! `config.json`), real SQLite session rows and the real
//! `HostMcpPluginUiBackend`; no mock bridge substitutes the backend logic.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{args, NativeHost};
use rusqlite::Connection;
use serde_json::{json, Value as Json};
use witcode_extensions::PluginStore;
use witcode_host::{HostMcpPluginUiBackend, HostMcpRuntime, HostOptions, WitcodePaths};
use witcode_plugin_ui::{PluginUiBridgeBackend, PluginUiPluginScope, PluginUiPrepareSandboxParams};
use witcode_rpc::Value;
use witcode_v4::runtime::InMemoryRuntime;

const PLUGIN_ID: &str = "demo-ext@inline";
const SERVER_NAME: &str = "plugin:demo-ext@inline:weather";
const FAKE_MCP_COMMAND: &str = "witcode-nonexistent-test-mcp-server";

fn write_json(path: &Path, value: &Json) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create config directory");
    }
    std::fs::write(
        path,
        serde_json::to_string_pretty(value).expect("serialize test config"),
    )
    .expect("write test config");
}

fn write_cli_config(paths: &WitcodePaths, plugin_root: &Path, enabled_plugins: Json) {
    write_json(
        &paths.cli_config_file(),
        &json!({
            "plugins": {
                "dirs": [plugin_root.to_string_lossy()],
                "enabledPlugins": enabled_plugins,
            },
            "mcp": {
                "servers": {
                    SERVER_NAME: { "command": FAKE_MCP_COMMAND }
                }
            }
        }),
    );
}

fn seed_plugin(paths: &WitcodePaths) -> std::path::PathBuf {
    let plugin_root = paths.data_base_dir().join("test-plugins").join("demo-ext");
    write_json(
        &plugin_root.join(".witcode-plugin").join("plugin.json"),
        &json!({
            "name": "demo-ext",
            "version": "1.0.0",
            "description": "Authorization test plugin",
            "mcpServers": {
                "weather": { "command": FAKE_MCP_COMMAND }
            }
        }),
    );
    plugin_root
}

fn seed_session(
    paths: &WitcodePaths,
    session_id: &str,
    workspace_id: Option<&str>,
    directory: &str,
    deleted: bool,
) {
    let db_path = paths.session_db_path();
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).expect("create session db directory");
    }
    let conn = Connection::open(&db_path).expect("open session db");
    conn.execute_batch(
        "create table if not exists session (
            id text primary key,
            project_id text not null default '',
            workspace_id text,
            parent_id text,
            slug text not null default '',
            directory text not null default '',
            path text,
            title text not null default '',
            version text not null default '',
            time_created integer not null default 0,
            time_updated integer not null default 0,
            time_deleted integer
        );",
    )
    .expect("create session table");
    let _ = conn.execute("alter table session add column time_deleted integer", []);
    let deleted_at: Option<i64> = deleted.then_some(123);
    conn.execute(
        "insert or replace into session
            (id, project_id, workspace_id, slug, directory, title, version, time_created, time_updated, time_deleted)
         values (?1, '', ?2, '', ?3, '', '', 0, 0, ?4)",
        rusqlite::params![session_id, workspace_id, directory, deleted_at],
    )
    .expect("insert session row");
}

fn error_code(error: &witcode_rpc::Error) -> String {
    error
        .as_rpc()
        .and_then(|rpc| rpc.data.as_ref())
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            error
                .as_rpc()
                .and_then(|rpc| rpc.code.as_ref())
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn prepare(
    workspace: &str,
    workspace_identity: Option<&str>,
    session_id: &str,
    plugin_id: &str,
    server_name: &str,
) -> PluginUiPrepareSandboxParams {
    PluginUiPrepareSandboxParams {
        workspace_path: workspace.to_owned(),
        workspace_identity: workspace_identity.map(str::to_owned),
        session_id: session_id.to_owned(),
        plugin_id: plugin_id.to_owned(),
        server_name: server_name.to_owned(),
        scope_id: "scope-auth".to_owned(),
        resource_uri: "ui://weather/app.html".to_owned(),
        owner_web_contents_id: 1,
        csp: None,
        prefers_border: None,
    }
}

fn scope_for(
    prepare: &PluginUiPrepareSandboxParams,
    instance: &witcode_plugin_ui::McpAppInstance,
) -> PluginUiPluginScope {
    PluginUiPluginScope {
        workspace_path: prepare.workspace_path.clone(),
        workspace_identity: prepare.workspace_identity.clone(),
        instance: instance.clone(),
        session_id: prepare.session_id.clone(),
        plugin_id: prepare.plugin_id.clone(),
        server_name: prepare.server_name.clone(),
    }
}

#[tokio::test]
async fn real_backend_enforces_plugin_status_and_session_ownership() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = dir.path();
    let workspace = base.join("workspace");
    let other_workspace = base.join("other-workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&other_workspace).expect("other workspace dir");
    let workspace_string = workspace.to_string_lossy().into_owned();
    let other_workspace_string = other_workspace.to_string_lossy().into_owned();

    let paths = WitcodePaths::with_base_dir(base);
    let plugin_root = seed_plugin(&paths);
    write_cli_config(&paths, &plugin_root, json!({}));
    seed_session(&paths, "sess-valid", None, &workspace_string, false);
    seed_session(
        &paths,
        "sess-other-workspace",
        None,
        &other_workspace_string,
        false,
    );
    seed_session(&paths, "sess-deleted", None, &workspace_string, true);
    seed_session(
        &paths,
        "sess-identity",
        Some("ws-identity"),
        &workspace_string,
        false,
    );

    let mcp = Arc::new(HostMcpRuntime::new(paths.clone()));
    let store = Arc::new(PluginStore::new(paths.clone()));
    let v4_runtime = Arc::new(InMemoryRuntime::with_defaults());
    let backend = HostMcpPluginUiBackend::new(Arc::clone(&mcp))
        .with_plugin_store(Arc::clone(&store))
        .with_session_authority(Arc::clone(&v4_runtime), paths.clone());

    // Valid plugin + declared server + same-workspace session succeeds and
    // validates against the registered instance.
    let valid = prepare(
        &workspace_string,
        None,
        "sess-valid",
        PLUGIN_ID,
        SERVER_NAME,
    );
    let instance = backend
        .open_instance(&valid)
        .await
        .expect("valid open_instance succeeds");
    let scope = scope_for(&valid, &instance);
    backend
        .validate_instance(&scope)
        .await
        .expect("valid validate_instance succeeds");

    // Nonexistent/deleted session rejected.
    let missing = prepare(
        &workspace_string,
        None,
        "sess-missing",
        PLUGIN_ID,
        SERVER_NAME,
    );
    let error = backend
        .open_instance(&missing)
        .await
        .expect_err("missing session must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_session_not_found");
    let deleted = prepare(
        &workspace_string,
        None,
        "sess-deleted",
        PLUGIN_ID,
        SERVER_NAME,
    );
    let error = backend
        .open_instance(&deleted)
        .await
        .expect_err("deleted session must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_session_not_found");

    // Cross-workspace session rejected.
    let cross = prepare(
        &workspace_string,
        None,
        "sess-other-workspace",
        PLUGIN_ID,
        SERVER_NAME,
    );
    let error = backend
        .open_instance(&cross)
        .await
        .expect_err("cross-workspace session must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_session_forbidden");

    // Workspace identity must match the persisted workspace_id.
    let wrong_identity = prepare(
        &workspace_string,
        Some("ws-wrong"),
        "sess-identity",
        PLUGIN_ID,
        SERVER_NAME,
    );
    let error = backend
        .open_instance(&wrong_identity)
        .await
        .expect_err("identity mismatch must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_session_forbidden");
    let matching_identity = prepare(
        &workspace_string,
        Some("ws-identity"),
        "sess-identity",
        PLUGIN_ID,
        SERVER_NAME,
    );
    backend
        .open_instance(&matching_identity)
        .await
        .expect("matching workspace identity opens");

    // Unregistered / mismatched instance validation rejected.
    let mut forged_scope = scope.clone();
    forged_scope.instance.token = "forged-token".to_owned();
    let error = backend
        .validate_instance(&forged_scope)
        .await
        .expect_err("unregistered instance must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_instance_not_registered");
    let mut cross_session_scope = scope.clone();
    cross_session_scope.session_id = "sess-identity".to_owned();
    let error = backend
        .validate_instance(&cross_session_scope)
        .await
        .expect_err("scope mutation must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_instance_not_registered");

    // Undeclared server rejected.
    let undeclared = prepare(
        &workspace_string,
        None,
        "sess-valid",
        PLUGIN_ID,
        "plugin:demo-ext@inline:other",
    );
    let error = backend
        .open_instance(&undeclared)
        .await
        .expect_err("undeclared server must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_server_forbidden");
    assert!(
        error.message().contains("not declared"),
        "unexpected error: {}",
        error.message()
    );

    // Disabled plugin rejected by open_instance and by validate_instance of an
    // already-registered instance.
    write_cli_config(&paths, &plugin_root, json!({ PLUGIN_ID: false }));
    let error = backend
        .open_instance(&valid)
        .await
        .expect_err("disabled plugin open must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_server_forbidden");
    assert!(error.message().contains("disabled"));
    let error = backend
        .validate_instance(&scope)
        .await
        .expect_err("disabled plugin validation must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_server_forbidden");
    assert!(error.message().contains("disabled"));

    // package_status non-empty (configured plugin without an installed root).
    write_cli_config(&paths, &plugin_root, json!({ "ghost@inline": true }));
    let ghost = prepare(
        &workspace_string,
        None,
        "sess-valid",
        "ghost@inline",
        "plugin:ghost@inline:weather",
    );
    let error = backend
        .open_instance(&ghost)
        .await
        .expect_err("package_status plugin must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_server_forbidden");
    assert!(
        error.message().contains("not ready (status: missing)"),
        "unexpected error: {}",
        error.message()
    );

    // Missing plugin rejected.
    write_cli_config(&paths, &plugin_root, json!({}));
    let missing_plugin = prepare(
        &workspace_string,
        None,
        "sess-valid",
        "missing-plugin@inline",
        "plugin:missing-plugin@inline:weather",
    );
    let error = backend
        .open_instance(&missing_plugin)
        .await
        .expect_err("missing plugin must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_server_forbidden");

    // Without an injected plugin store or session authority the backend fails
    // closed instead of skipping validation.
    let bare = HostMcpPluginUiBackend::new(Arc::clone(&mcp));
    let error = bare
        .open_instance(&valid)
        .await
        .expect_err("bare backend must fail closed");
    assert_eq!(error_code(&error), "unavailable");

    mcp.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_open_mcp_ui_instance_rejects_foreign_or_missing_sessions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = dir.path();
    let workspace = base.join("workspace");
    let other_workspace = base.join("other-workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&other_workspace).expect("other workspace dir");
    let workspace_string = workspace.to_string_lossy().into_owned();
    let other_workspace_string = other_workspace.to_string_lossy().into_owned();

    let paths = WitcodePaths::with_base_dir(base);
    let plugin_root = seed_plugin(&paths);
    write_cli_config(&paths, &plugin_root, json!({}));

    let host = NativeHost::new(
        HostOptions::new(paths.clone()).with_client_endpoint_origin("http://127.0.0.1:9"),
    );
    // Seed persisted sessions through the real session service after host
    // migrations have run.
    host.services()
        .session_service
        .create_session(&json!({
            "workspacePath": workspace_string,
            "sessionId": "sess-valid",
            "persistence": "immediate",
        }))
        .await
        .expect("seed same-workspace session");
    host.services()
        .session_service
        .create_session(&json!({
            "workspacePath": other_workspace_string,
            "sessionId": "sess-other-workspace",
            "persistence": "immediate",
        }))
        .await
        .expect("seed other-workspace session");
    let harness = common::Harness::with_services(host.services(), Duration::from_secs(5)).await;
    let channel = harness.client.get_channel("witcode-agent");
    let open_params = |session_id: &str| {
        json!({
            "workspacePath": workspace_string,
            "sessionId": session_id,
            "pluginId": PLUGIN_ID,
            "serverName": SERVER_NAME,
            "scopeId": "scope-open",
            "resourceUri": "ui://weather/app.html",
            "ownerWebContentsId": 7,
        })
    };

    let error = channel
        .call("openMcpUiInstance", args(vec![open_params("sess-missing")]))
        .await
        .expect_err("missing session must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_session_not_found");

    let error = channel
        .call(
            "openMcpUiInstance",
            args(vec![open_params("sess-other-workspace")]),
        )
        .await
        .expect_err("cross-workspace session must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_session_forbidden");

    // A same-workspace session passes the authorization gate: the call fails
    // later on the unavailable/nonexistent MCP server instead of a session
    // ownership error.
    let error = channel
        .call("openMcpUiInstance", args(vec![open_params("sess-valid")]))
        .await
        .expect_err("no real MCP server is running in this test");
    let code = error_code(&error);
    assert!(
        code != "mcp_ui_session_not_found" && code != "mcp_ui_session_forbidden",
        "authorization must pass for a same-workspace session (got {code}: {})",
        error.message()
    );

    host.services().mcp.shutdown().await;
}
