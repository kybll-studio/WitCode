mod common;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{call_args, get_bool, get_i64, get_str, obj, rpc_error, s, Harness, TempDir};
use serde_json::json;
use witcode_plugin_ui::{
    assert_gen_ui_fragment, gen_ui_app_identity, util::sha256_hex, GenUiOptions,
    GenUiPrepareParams, GenUiScope, GenUiService, GenUiStateTarget, GenUiWidgetState,
    PluginSandboxHandle, PluginSandboxRegisterInput, SandboxRegistrar, GEN_UI_STATIC_DOMAINS,
};
use witcode_rpc::{Error, ServerChannel, Value};
use witcode_storage::paths::WitcodePaths;

fn path_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn target_json(workspace_path: &str, session_id: &str, path: &str) -> Value {
    obj(vec![
        ("workspacePath", s(workspace_path)),
        ("sessionId", s(session_id)),
        ("path", s(path)),
    ])
}

fn state_json(model: serde_json::Value, private: serde_json::Value) -> Value {
    Value::from(json!({
        "modelContent": model,
        "privateContent": private
    }))
}

fn set_state_params(target: Value, state: Value) -> Value {
    obj(vec![("target", target), ("state", state)])
}

fn setup_paths(temp: &TempDir) -> WitcodePaths {
    WitcodePaths::with_base_dir(temp.path().join("data"))
}

#[tokio::test]
async fn gen_ui_state_persistence_scope_keys_and_validation() {
    let temp = TempDir::new("genui-state");
    let paths = setup_paths(&temp);
    let workspace = path_string(temp.path());
    let output_root = paths.app_config_dir().join("visualizations");
    let path_a = path_string(&output_root.join("chart.html"));
    let path_b = path_string(&output_root.join("table.html"));

    let harness = Harness::new().await;
    let service = Arc::new(GenUiService::with_paths(paths.clone()));
    witcode_plugin_ui::register_gen_ui_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("gen-ui");

    // Initial state is JSON null.
    let initial = channel
        .call(
            "getState",
            call_args(target_json(&workspace, "sess-1", &path_a)),
        )
        .await
        .unwrap();
    assert_eq!(initial, Value::Null);

    let state_a = state_json(
        json!({"selected": "sales", "count": 3}),
        json!({"secret": true}),
    );
    let written = channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path_a),
                state_a.clone(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(written, Value::Undefined);

    // File layout: {stateRoot}/{sha256(scopeKey)}/{sha256(path)}.json.
    let scope_key = serde_json::to_string(&json!([workspace, "sess-1"])).unwrap();
    let file_a = service
        .state_root()
        .join(sha256_hex(&scope_key))
        .join(format!("{}.json", sha256_hex(&path_a)));
    assert!(
        file_a.is_file(),
        "state record must exist at {}",
        file_a.display()
    );
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file_a).unwrap()).unwrap();
    assert_eq!(record["target"]["path"], path_a);
    assert_eq!(record["state"]["modelContent"]["selected"], "sales");
    assert_eq!(record["state"]["privateContent"]["secret"], true);
    assert!(record["updatedAt"].is_i64() || record["updatedAt"].is_u64());
    assert_eq!(record.as_object().unwrap().len(), 3);

    let loaded = channel
        .call(
            "getState",
            call_args(target_json(&workspace, "sess-1", &path_a)),
        )
        .await
        .unwrap();
    let model = loaded.get("modelContent").unwrap();
    assert_eq!(get_str(model, "selected"), "sales");
    assert_eq!(get_i64(model, "count"), 3);
    assert!(get_bool(loaded.get("privateContent").unwrap(), "secret"));

    // Second document receives a strictly newer updatedAt and sorts first.
    let state_b = state_json(json!({"rows": 10}), json!(null));
    channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path_b),
                state_b,
            )),
        )
        .await
        .unwrap();
    let scope_json_value = obj(vec![
        ("workspacePath", s(&workspace)),
        ("sessionId", s("sess-1")),
    ]);
    let listed = channel
        .call("listState", call_args(scope_json_value.clone()))
        .await
        .unwrap();
    let entries = listed.as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(get_str(&entries[0], "path"), path_b);
    assert_eq!(get_str(&entries[1], "path"), path_a);
    assert_eq!(
        get_i64(
            entries[0]
                .get("state")
                .unwrap()
                .get("modelContent")
                .unwrap(),
            "rows"
        ),
        10
    );
    assert_eq!(
        entries[0]
            .get("state")
            .unwrap()
            .get("privateContent")
            .unwrap(),
        &Value::Null
    );
    assert!(get_bool(
        entries[1]
            .get("state")
            .unwrap()
            .get("privateContent")
            .unwrap(),
        "secret"
    ));

    // Persistence round trip across a fresh service instance.
    let reopened = GenUiService::with_paths(paths.clone());
    let target_a_typed: GenUiStateTarget = serde_json::from_value(json!({
        "workspacePath": workspace,
        "sessionId": "sess-1",
        "path": path_a
    }))
    .unwrap();
    let reopened_state = reopened.get_state(&target_a_typed).unwrap().unwrap();
    assert_eq!(reopened_state.model_content["selected"], "sales");
    let reopened_scope: GenUiScope = serde_json::from_value(json!({
        "workspacePath": workspace,
        "sessionId": "sess-1"
    }))
    .unwrap();
    assert_eq!(reopened.list_state(&reopened_scope).unwrap().len(), 2);

    // workspaceIdentity (trimmed) takes precedence over workspacePath for scope key.
    let mut with_identity = target_json(&workspace, "sess-2", &path_a);
    if let Value::Object(entries) = &mut with_identity {
        entries.push(("workspaceIdentity".to_owned(), s("  shared-identity  ")));
    }
    channel
        .call(
            "setState",
            call_args(set_state_params(
                with_identity,
                state_json(json!({"via": "identity"}), json!(null)),
            )),
        )
        .await
        .unwrap();
    let lookup_scope = obj(vec![
        ("workspacePath", s("/completely/different")),
        ("workspaceIdentity", s("shared-identity")),
        ("sessionId", s("sess-2")),
    ]);
    let mut lookup = lookup_scope.clone();
    if let Value::Object(entries) = &mut lookup {
        entries.push(("path".to_owned(), s(&path_a)));
    }
    let state = channel.call("getState", call_args(lookup)).await.unwrap();
    assert_eq!(
        get_str(state.get("modelContent").unwrap(), "via"),
        "identity"
    );
    let listed = channel
        .call("listState", call_args(lookup_scope))
        .await
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);

    // Missing state fields default to null.
    channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-3", &path_a),
                Value::from(json!({})),
            )),
        )
        .await
        .unwrap();
    let empty_state = channel
        .call(
            "getState",
            call_args(target_json(&workspace, "sess-3", &path_a)),
        )
        .await
        .unwrap();
    assert_eq!(empty_state.get("modelContent").unwrap(), &Value::Null);
    assert_eq!(empty_state.get("privateContent").unwrap(), &Value::Null);

    // Validation failures.
    let unknown_field_state = Value::from(json!({"modelContent": 1, "extra": true}));
    let error = channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path_a),
                unknown_field_state,
            )),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Invalid params for setState"));

    let oversized_state = Value::from(json!({
        "modelContent": "x".repeat(witcode_plugin_ui::GEN_UI_STATE_MAX_BYTES),
        "privateContent": null
    }));
    let error = channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path_a),
                oversized_state,
            )),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Widget state exceeds 16 KiB"));

    let error = channel
        .call(
            "getState",
            call_args(target_json(&workspace, "sess-1", "chart.html")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Expected an absolute executor path to a lowercase-hyphenated HTML file"
    );

    let bad_relative = path_string(&PathBuf::from("relative").join("chart.html"));
    let error = channel
        .call(
            "getState",
            call_args(target_json(&workspace, "sess-1", &bad_relative)),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Expected an absolute executor path to a lowercase-hyphenated HTML file"
    );

    let uppercase = path_string(&output_root.join("Chart.html"));
    let error = channel
        .call(
            "getState",
            call_args(target_json(&workspace, "sess-1", &uppercase)),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Expected an absolute executor path to a lowercase-hyphenated HTML file"
    );

    let with_parent = format!("{}\\..\\escape.html", path_string(&output_root));
    let error = channel
        .call(
            "getState",
            call_args(target_json(&workspace, "sess-1", &with_parent)),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Expected an absolute executor path to a lowercase-hyphenated HTML file"
    );

    let mut bad_target = target_json(&workspace, "sess-1", &path_a);
    if let Value::Object(entries) = &mut bad_target {
        entries.push(("unexpected".to_owned(), Value::Bool(true)));
    }
    let error = channel
        .call("getState", call_args(bad_target))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Invalid params for getState"));
}

#[tokio::test]
async fn gen_ui_state_capacity_evicts_oldest_entries() {
    let temp = TempDir::new("genui-capacity");
    let paths = setup_paths(&temp);
    let workspace = path_string(temp.path());
    let output_root = paths.app_config_dir().join("visualizations");

    let service = GenUiService::with_paths(paths.clone());
    let scope_key = serde_json::to_string(&json!([workspace, "sess-cap"])).unwrap();
    let directory = service.state_root().join(sha256_hex(&scope_key));
    std::fs::create_dir_all(&directory).unwrap();

    // Pre-seed 100 state records with ascending updatedAt.
    for index in 0..100u64 {
        let path = path_string(&output_root.join(format!("entry-{index}.html")));
        let record = json!({
            "target": {
                "workspacePath": workspace,
                "sessionId": "sess-cap",
                "path": path,
            },
            "state": {"modelContent": {"index": index}, "privateContent": null},
            "updatedAt": 1_000 + index
        });
        std::fs::write(
            directory.join(format!("{}.json", sha256_hex(&path))),
            serde_json::to_string(&record).unwrap(),
        )
        .unwrap();
    }

    let new_path = path_string(&output_root.join("entry-new.html"));
    let target: GenUiStateTarget = serde_json::from_value(json!({
        "workspacePath": workspace,
        "sessionId": "sess-cap",
        "path": new_path
    }))
    .unwrap();
    let state = GenUiWidgetState::new(json!({"fresh": true}), json!(null)).unwrap();
    service.set_state(&target, &state).unwrap();

    let scope: GenUiScope = serde_json::from_value(json!({
        "workspacePath": workspace,
        "sessionId": "sess-cap"
    }))
    .unwrap();
    let entries = service.list_state(&scope).unwrap();
    assert_eq!(entries.len(), 100);
    assert_eq!(entries[0].path, new_path);
    assert!(!entries
        .iter()
        .any(|entry| entry.path.ends_with("entry-0.html")));
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 100);
}

#[tokio::test]
async fn gen_ui_state_events_broadcast_dedup_and_unknown_methods() {
    let temp = TempDir::new("genui-events");
    let paths = setup_paths(&temp);
    let workspace = path_string(temp.path());
    let path = path_string(
        &paths
            .app_config_dir()
            .join("visualizations")
            .join("chart.html"),
    );

    let harness = Harness::new().await;
    let service = Arc::new(GenUiService::with_paths(paths.clone()));
    witcode_plugin_ui::register_gen_ui_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("gen-ui");

    let mut sub_a = channel
        .listen("onStateChanged", Value::Undefined)
        .await
        .unwrap();
    let mut sub_b = channel
        .listen("onStateChanged", Value::Undefined)
        .await
        .unwrap();

    let state_one = state_json(json!({"step": 1}), json!(null));
    channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path),
                state_one.clone(),
            )),
        )
        .await
        .unwrap();
    let event_a = common::recv_within(Duration::from_secs(2), sub_a.recv())
        .await
        .unwrap();
    let event_b = common::recv_within(Duration::from_secs(2), sub_b.recv())
        .await
        .unwrap();
    assert_eq!(get_str(event_a.get("target").unwrap(), "path"), path);
    assert_eq!(
        get_i64(
            event_a.get("state").unwrap().get("modelContent").unwrap(),
            "step"
        ),
        1
    );
    assert_eq!(event_a, event_b);

    // Publishing the same snapshot again is deduplicated (no event).
    channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path),
                state_one,
            )),
        )
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(120), sub_a.recv())
            .await
            .is_err(),
        "deduplicated state must not emit an event"
    );

    // A changed snapshot emits; disposing one subscription removes only it.
    sub_a.dispose();
    let state_two = state_json(json!({"step": 2}), json!({"hidden": "yes"}));
    channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path),
                state_two,
            )),
        )
        .await
        .unwrap();
    let event_b = common::recv_within(Duration::from_secs(2), sub_b.recv())
        .await
        .unwrap();
    assert_eq!(
        get_i64(
            event_b.get("state").unwrap().get("modelContent").unwrap(),
            "step"
        ),
        2
    );
    assert_eq!(
        get_str(
            event_b.get("state").unwrap().get("privateContent").unwrap(),
            "hidden"
        ),
        "yes"
    );
    sub_b.dispose();

    let error = channel
        .call("unknownMethod", call_args(obj(vec![])))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Method not found: unknownMethod");

    let listen_error = witcode_plugin_ui::GenUiChannel::new(Arc::clone(&service))
        .listen(
            Arc::new("ctx".to_owned()),
            "onOtherEvent",
            Value::Undefined,
            Arc::new(|_| {}),
        )
        .err()
        .expect("unknown event rejects");
    assert_eq!(
        rpc_error(&listen_error).message,
        "Event not found: onOtherEvent"
    );
}

#[test]
fn gen_ui_fragment_rules() {
    assert!(assert_gen_ui_fragment("<div>fragment</div><script>1</script>").is_ok());
    assert!(assert_gen_ui_fragment("<htmlx>not a document tag</htmlx>").is_ok());
    assert!(assert_gen_ui_fragment("< !doctype html>").is_ok());
    for forbidden in [
        "<!doctype html><div>x</div>",
        "<!DOCTYPE html>",
        "<html>",
        "<HTML lang=\"en\">",
        "</html>",
        "<head>",
        "</HEAD >",
        "<body class=\"x\">",
        "</body>",
    ] {
        let error = assert_gen_ui_fragment(forbidden).unwrap_err();
        assert_eq!(
            rpc_error(&error).message,
            "Gen UI requires an HTML fragment",
            "input: {forbidden}"
        );
    }
    let too_large = "a".repeat(witcode_plugin_ui::GEN_UI_HTML_MAX_BYTES + 1);
    let error = assert_gen_ui_fragment(&too_large).unwrap_err();
    assert_eq!(rpc_error(&error).message, "Gen UI file exceeds 5 MB");
}

#[tokio::test]
async fn gen_ui_read_document_bounds_fragments_and_rejections() {
    let temp = TempDir::new("genui-read");
    let paths = setup_paths(&temp);
    let workspace = path_string(temp.path());
    let harness = Harness::new().await;
    let service = Arc::new(GenUiService::with_paths(paths.clone()));
    witcode_plugin_ui::register_gen_ui_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("gen-ui");

    let output_root = service.output_root().to_path_buf();
    let nested = output_root.join("widgets");
    std::fs::create_dir_all(&nested).unwrap();
    let chart = nested.join("chart.html");
    std::fs::write(&chart, "<div id=\"chart\">ok</div>").unwrap();

    let document = channel
        .call(
            "readDocument",
            call_args(target_json(&workspace, "sess-1", &path_string(&chart))),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&document, "html"), "<div id=\"chart\">ok</div>");
    let returned_path = get_str(&document, "path");
    assert!(
        returned_path.ends_with("chart.html"),
        "unexpected path {returned_path}"
    );

    // Files outside the fixed output root are rejected.
    let outside = temp.path().join("outside.html");
    std::fs::write(&outside, "<div>outside</div>").unwrap();
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(&workspace, "sess-1", &path_string(&outside))),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Gen UI file is outside the host output directory"
    );

    // The output root itself is not a file.
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(
                &workspace,
                "sess-1",
                &path_string(&output_root),
            )),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Expected an absolute executor path to a lowercase-hyphenated HTML file"
    );

    // Fragment violations.
    let document_file = nested.join("document.html");
    std::fs::write(&document_file, "<!doctype html><html><body>x</body></html>").unwrap();
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(
                &workspace,
                "sess-1",
                &path_string(&document_file),
            )),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Gen UI requires an HTML fragment"
    );

    // Non-UTF8 file.
    let binary = nested.join("binary.html");
    std::fs::write(&binary, [0xffu8, 0xfe, 0x00]).unwrap();
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(&workspace, "sess-1", &path_string(&binary))),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Gen UI file is not valid UTF-8");

    // Oversized file is rejected before reading.
    let big = nested.join("big.html");
    std::fs::write(
        &big,
        vec![b'a'; witcode_plugin_ui::GEN_UI_HTML_MAX_BYTES + 1],
    )
    .unwrap();
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(&workspace, "sess-1", &path_string(&big))),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Gen UI requires a regular file under 5 MB"
    );

    // Directory is not a regular file.
    let directory_file = nested.join("dir.html");
    std::fs::create_dir_all(&directory_file).unwrap();
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(
                &workspace,
                "sess-1",
                &path_string(&directory_file),
            )),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Gen UI requires a regular file under 5 MB"
    );

    // Missing file surfaces the OS error.
    let missing = nested.join("missing.html");
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(&workspace, "sess-1", &path_string(&missing))),
        )
        .await
        .unwrap_err();
    assert!(!rpc_error(&error).message.is_empty());

    // Relative workspace path is rejected as an invalid executor path.
    let error = channel
        .call(
            "readDocument",
            call_args(target_json(
                "relative/workspace",
                "sess-1",
                &path_string(&chart),
            )),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Invalid executor path");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link = nested.join("link.html");
        symlink(&outside, &link).unwrap();
        let error = channel
            .call(
                "readDocument",
                call_args(target_json(&workspace, "sess-1", &path_string(&link))),
            )
            .await
            .unwrap_err();
        assert_eq!(
            rpc_error(&error).message,
            "Gen UI does not read symbolic links"
        );
    }
}

fn typed_target(workspace: &str, session_id: &str, path: &str) -> GenUiStateTarget {
    serde_json::from_value(json!({
        "workspacePath": workspace,
        "sessionId": session_id,
        "path": path
    }))
    .unwrap()
}

fn prepare_params_json(
    workspace: &str,
    session_id: &str,
    path: &str,
    html: &str,
    owner: i32,
    instance_key: &str,
) -> Value {
    obj(vec![
        ("workspacePath", s(workspace)),
        ("sessionId", s(session_id)),
        ("path", s(path)),
        ("html", s(html)),
        ("ownerWebContentsId", Value::Int(owner)),
        ("instanceKey", s(instance_key)),
    ])
}

#[tokio::test]
async fn gen_ui_prepare_sandbox_wrapper_state_registrar_and_errors() {
    let temp = TempDir::new("genui-prepare");
    let paths = setup_paths(&temp);
    let workspace = path_string(temp.path());
    let path = path_string(
        &paths
            .app_config_dir()
            .join("visualizations")
            .join("chart.html"),
    );

    let no_registrar = GenUiService::with_paths(paths.clone());
    let params: GenUiPrepareParams = serde_json::from_value(json!({
        "workspacePath": workspace,
        "sessionId": "sess-1",
        "path": path,
        "html": "<div id=\"chart\">Chart</div>",
        "ownerWebContentsId": 7,
        "instanceKey": "message-1"
    }))
    .unwrap();
    let error = no_registrar
        .prepare_sandbox(params.clone())
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Gen UI requires a desktop sandbox"
    );

    let captured: Arc<Mutex<Vec<PluginSandboxRegisterInput>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_for_closure = Arc::clone(&captured);
    let registrar: Arc<dyn SandboxRegistrar> =
        Arc::new(move |input: PluginSandboxRegisterInput| {
            captured_for_closure.lock().unwrap().push(input.clone());
            let result: Result<PluginSandboxHandle, Error> = Ok(PluginSandboxHandle {
                instance: input.instance.clone(),
                sandbox_id: format!("sandbox-{}", input.scope_id),
                init_id: 1,
                shell_url: "app://gen-ui/shell".to_owned(),
                partition: "persist:gen-ui".to_owned(),
                resource_meta: None,
            });
            let future: Pin<Box<dyn Future<Output = Result<PluginSandboxHandle, Error>> + Send>> =
                Box::pin(async move { result });
            future
        });

    let harness = Harness::new().await;
    let service = Arc::new(GenUiService::with_options(GenUiOptions {
        paths: Some(paths.clone()),
        state_root: None,
        output_root: None,
        registrar: Some(registrar),
    }));
    witcode_plugin_ui::register_gen_ui_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("gen-ui");

    // Persist initial state first; '<' must be escaped when embedded.
    let initial_state = state_json(
        json!({"html": "<b>bold</b>", "n": 2}),
        json!({"peek": true}),
    );
    channel
        .call(
            "setState",
            call_args(set_state_params(
                target_json(&workspace, "sess-1", &path),
                initial_state,
            )),
        )
        .await
        .unwrap();

    let handle = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json(
                &workspace,
                "sess-1",
                &path,
                "<div id=\"chart\">Chart</div>",
                7,
                "message-1",
            )),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&handle, "sandboxId"), "sandbox-message-1");
    assert_eq!(get_i64(&handle, "initId"), 1);
    assert_eq!(get_str(&handle, "shellUrl"), "app://gen-ui/shell");
    assert_eq!(get_str(&handle, "partition"), "persist:gen-ui");
    let handle_instance = handle.get("instance").unwrap();
    let runtime_id = get_str(handle_instance, "runtimeId");
    assert!(runtime_id.starts_with("gen-ui:"));
    assert_eq!(get_i64(handle_instance, "generation"), 1);
    let token = get_str(handle_instance, "token");
    assert!(!token.is_empty());

    let target = typed_target(&workspace, "sess-1", &path);
    let expected_app_identity = gen_ui_app_identity(&target);
    assert_eq!(
        get_str(handle_instance, "appIdentity"),
        expected_app_identity
    );

    let (registered, count) = {
        let guard = captured.lock().unwrap();
        (guard[0].clone(), guard.len())
    };
    assert_eq!(count, 1);
    assert_eq!(registered.content_kind.as_deref(), Some("gen-ui"));
    assert_eq!(registered.owner_web_contents_id, 7);
    assert_eq!(
        registered.workspace_path.as_deref(),
        Some(workspace.as_str())
    );
    assert_eq!(registered.workspace_identity, None);
    assert_eq!(registered.session_id.as_deref(), Some("sess-1"));
    assert_eq!(registered.scope_id, "message-1");
    assert_eq!(registered.plugin_id, None);
    assert_eq!(registered.server_name, None);
    assert_eq!(registered.instance.runtime_id, runtime_id);
    assert_eq!(registered.instance.token, token);
    assert_eq!(registered.instance.app_identity, expected_app_identity);
    assert_eq!(registered.instance.generation, 1);

    let stored_state = service
        .get_state(&target)
        .unwrap()
        .expect("initial state persisted");
    let initial_json = stored_state.serialized().replace('<', "\\u003c");
    assert!(initial_json.contains("\\u003c"));
    let expected_html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><!--__WITCODE_GEN_UI_STYLES__--><script type=\"application/json\" id=\"witcode-gen-ui-initial-state\">{initial_json}</script><script src=\"__WITCODE_GEN_UI_RUNTIME__\"></script></head><body><div id=\"chart\">Chart</div><!--__WITCODE_GEN_UI_INNER_KIT__--></body></html>"
    );
    assert_eq!(registered.html, expected_html);

    let csp = registered.csp.as_ref().unwrap();
    assert_eq!(csp.connect_domains, Some(Vec::new()));
    assert_eq!(csp.frame_domains, Some(Vec::new()));
    assert_eq!(csp.base_uri_domains, Some(Vec::new()));
    let expected_domains: Vec<String> = GEN_UI_STATIC_DOMAINS
        .iter()
        .map(|host| format!("https://{host}"))
        .collect();
    assert_eq!(
        csp.resource_domains.as_deref(),
        Some(expected_domains.as_slice())
    );

    // Serialized register input omits absent provenance fields.
    let wire = serde_json::to_value(&registered).unwrap();
    assert!(wire.get("workspaceIdentity").is_none());
    assert!(wire.get("pluginId").is_none());
    assert!(wire.get("serverName").is_none());

    // No persisted state -> literal null in the initial-state script.
    let empty_path = path_string(
        &paths
            .app_config_dir()
            .join("visualizations")
            .join("empty.html"),
    );
    let second = channel
        .call(
            "prepareSandbox",
            call_args({
                let mut params = prepare_params_json(
                    &workspace,
                    "sess-1",
                    &empty_path,
                    "<p>empty</p>",
                    9,
                    "message-2",
                );
                if let Value::Object(entries) = &mut params {
                    entries.push(("workspaceIdentity".to_owned(), s("identity-1")));
                }
                params
            }),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&second, "sandboxId"), "sandbox-message-2");
    let registered_second = captured.lock().unwrap()[1].clone();
    assert_eq!(
        registered_second.workspace_identity.as_deref(),
        Some("identity-1")
    );
    assert!(registered_second
        .html
        .contains("id=\"witcode-gen-ui-initial-state\">null</script>"));

    // Fragment violation rejects before registering.
    let before = captured.lock().unwrap().len();
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json(
                &workspace,
                "sess-1",
                &path,
                "<html><body>full document</body></html>",
                7,
                "message-3",
            )),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Gen UI requires an HTML fragment"
    );
    assert_eq!(captured.lock().unwrap().len(), before);

    // Oversized fragment rejects.
    let big_html = format!(
        "<div>{}</div>",
        "a".repeat(witcode_plugin_ui::GEN_UI_HTML_MAX_BYTES)
    );
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json(
                &workspace,
                "sess-1",
                &path,
                &big_html,
                7,
                "message-4",
            )),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Gen UI file exceeds 5 MB");
    assert_eq!(captured.lock().unwrap().len(), before);

    // Invalid fields.
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json(
                &workspace,
                "sess-1",
                &path,
                "<div>x</div>",
                0,
                "message-5",
            )),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("ownerWebContentsId"));

    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json(
                &workspace,
                "sess-1",
                &path,
                "<div>x</div>",
                7,
                "",
            )),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("instanceKey"));

    let mut extra =
        prepare_params_json(&workspace, "sess-1", &path, "<div>x</div>", 7, "message-6");
    if let Value::Object(entries) = &mut extra {
        entries.push(("extraField".to_owned(), Value::Bool(true)));
    }
    let error = channel
        .call("prepareSandbox", call_args(extra))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Invalid params for prepareSandbox"));
}
