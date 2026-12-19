mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_assets::{register_output_style_channel, OutputStyleService};
use witcode_rpc::{ServerChannel, Value};

fn find_style<'a>(listed: &'a Json, id: &str) -> &'a Json {
    listed["styles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|style| style["id"] == json!(id))
        .unwrap_or_else(|| panic!("style {id} not found in {listed}"))
}

#[tokio::test]
async fn output_style_listing_crud_active_style_and_unknowns() {
    let dir = TempDir::new("output-style");
    let root = dir.path();
    let service = Arc::new(OutputStyleService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_output_style_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("output-style");

    // Default active style is null; list marks "default" as enabled.
    let active = call_json(&channel, "getActiveStyle", json!({})).await;
    assert_eq!(active, json!({ "styleId": null }));
    let listed = call_json(&channel, "listStyles", json!({})).await;
    let styles = listed["styles"].as_array().unwrap();
    assert_eq!(styles.len(), 3, "listed: {listed}");
    assert_eq!(
        styles
            .iter()
            .map(|style| style["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["default", "explanatory", "learning"]
    );
    let default_style = find_style(&listed, "default");
    assert_eq!(default_style["name"], json!("Default"));
    assert_eq!(
        default_style["description"],
        json!("Completes coding tasks efficiently and provides concise responses")
    );
    assert_eq!(default_style["isBuiltIn"], json!(true));
    assert_eq!(default_style["enabled"], json!(true));
    assert_eq!(find_style(&listed, "explanatory")["enabled"], json!(false));
    assert_eq!(find_style(&listed, "learning")["enabled"], json!(false));

    // Styles directory path is created.
    let dir_result = call_json(&channel, "getUserStylesDirectory", json!({})).await;
    let styles_dir = root.join(".claude").join("output-styles");
    assert_eq!(
        dir_result["path"].as_str().unwrap().replace('\\', "/"),
        styles_dir.to_string_lossy().replace('\\', "/")
    );
    assert!(styles_dir.is_dir());

    // setActiveStyle preserves other settings fields.
    let settings_path = root.join(".claude").join("settings.json");
    write_text(
        &settings_path,
        r#"{ "theme": "dark", "outputStyle": "default", "nested": { "a": 1 } }"#,
    );
    call_void(
        &channel,
        "setActiveStyle",
        json!({ "styleId": "explanatory" }),
    )
    .await;
    let settings = read_json(&settings_path);
    assert_eq!(settings["theme"], json!("dark"));
    assert_eq!(settings["nested"], json!({ "a": 1 }));
    assert_eq!(settings["outputStyle"], json!("explanatory"));
    let active = call_json(&channel, "getActiveStyle", json!({})).await;
    assert_eq!(active, json!({ "styleId": "explanatory" }));
    let listed = call_json(&channel, "listStyles", json!({})).await;
    assert_eq!(find_style(&listed, "explanatory")["enabled"], json!(true));
    assert_eq!(find_style(&listed, "default")["enabled"], json!(false));

    // addStyle writes a slugified markdown file and list parses it back.
    call_void(
        &channel,
        "addStyle",
        json!({
            "config": {
                "name": "My Fancy Style",
                "description": "A detailed style",
                "content": "Respond with extra detail."
            }
        }),
    )
    .await;
    let style_file = styles_dir.join("my-fancy-style.md");
    assert_eq!(
        std::fs::read_to_string(&style_file).unwrap(),
        "name: My Fancy Style\ndescription: A detailed style\n\nRespond with extra detail."
    );
    let listed = call_json(&channel, "listStyles", json!({})).await;
    let custom = find_style(&listed, "custom-my-fancy-style");
    assert_eq!(custom["name"], json!("My Fancy Style"));
    assert_eq!(custom["description"], json!("A detailed style"));
    assert_eq!(
        custom["content"],
        json!("name: My Fancy Style\ndescription: A detailed style\n\nRespond with extra detail.")
    );
    assert_eq!(custom["isBuiltIn"], json!(false));
    assert_eq!(custom["enabled"], json!(false));
    assert_eq!(
        custom["filePath"].as_str().unwrap().replace('\\', "/"),
        style_file.to_string_lossy().replace('\\', "/")
    );

    // Activating the custom style marks it enabled and built-ins disabled.
    call_void(
        &channel,
        "setActiveStyle",
        json!({ "styleId": "custom-my-fancy-style" }),
    )
    .await;
    let listed = call_json(&channel, "listStyles", json!({})).await;
    assert_eq!(
        find_style(&listed, "custom-my-fancy-style")["enabled"],
        json!(true)
    );
    assert_eq!(find_style(&listed, "default")["enabled"], json!(false));

    // Markdown files without name/description fall back to filename.
    write_text(&styles_dir.join("fallback.md"), "plain markdown body");
    let listed = call_json(&channel, "listStyles", json!({})).await;
    let fallback = find_style(&listed, "custom-fallback");
    assert_eq!(fallback["name"], json!("fallback"));
    assert_eq!(fallback["description"], json!(""));
    let custom_names: Vec<&str> = listed["styles"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|style| style["isBuiltIn"] == json!(false))
        .map(|style| style["name"].as_str().unwrap())
        .collect();
    assert_eq!(custom_names, vec!["fallback", "My Fancy Style"]);

    // updateStyle accepts both prefixed and raw ids and overwrites content.
    call_void(
        &channel,
        "updateStyle",
        json!({
            "id": "custom-my-fancy-style",
            "config": {
                "name": "Updated Style",
                "description": "Updated description",
                "content": "Updated content"
            }
        }),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&style_file).unwrap(),
        "name: Updated Style\ndescription: Updated description\n\nUpdated content"
    );
    call_void(
        &channel,
        "updateStyle",
        json!({
            "id": "fallback",
            "config": { "name": "Fallback Two", "description": "", "content": "Two" }
        }),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(styles_dir.join("fallback.md")).unwrap(),
        "name: Fallback Two\ndescription: \n\nTwo"
    );

    // updateStyle on a missing directory returns ENOENT.
    let dir2 = TempDir::new("output-style-missing");
    let service2 = Arc::new(OutputStyleService::with_base_dir(dir2.path()));
    let harness2 = Harness::new(Duration::from_millis(200)).await;
    register_output_style_channel(&harness2.server, service2);
    let channel2 = harness2.client.get_channel("output-style");
    let missing_dir = channel2
        .call(
            "updateStyle",
            args(vec![json!({
                "id": "custom-missing",
                "config": { "name": "N", "description": "D", "content": "C" }
            })]),
        )
        .await
        .expect_err("missing styles dir must fail");
    assert_eq!(error_code(&missing_dir).as_deref(), Some("ENOENT"));

    // Path traversal is rejected by add/update/delete.
    let outside = root.join("outside.md");
    write_text(&outside, "outside");
    for bad_name in ["../outside", "bad/name", "bad\\name", ".."] {
        let error = channel
            .call(
                "addStyle",
                args(vec![json!({
                    "config": { "name": bad_name, "description": "d", "content": "c" }
                })]),
            )
            .await
            .expect_err("traversal addStyle must fail");
        assert!(!error_message(&error).is_empty());
    }
    for bad_id in ["../outside", "custom-../../outside", "a/b", "a\\b"] {
        let error = channel
            .call(
                "updateStyle",
                args(vec![json!({
                    "id": bad_id,
                    "config": { "name": "N", "description": "D", "content": "C" }
                })]),
            )
            .await
            .expect_err("traversal updateStyle must fail");
        assert!(!error_message(&error).is_empty());
        let delete_error = channel
            .call("deleteStyle", args(vec![json!({ "id": bad_id })]))
            .await
            .expect_err("traversal deleteStyle must fail");
        assert!(!error_message(&delete_error).is_empty());
    }
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");

    // deleteStyle removes files and succeeds when missing.
    call_void(
        &channel,
        "deleteStyle",
        json!({ "id": "custom-my-fancy-style" }),
    )
    .await;
    assert!(!style_file.exists());
    call_void(
        &channel,
        "deleteStyle",
        json!({ "id": "custom-does-not-exist" }),
    )
    .await;

    // Unknown method / event.
    let unknown = channel
        .call("unknownMethod", args(vec![]))
        .await
        .expect_err("unknown method must fail");
    assert_eq!(error_message(&unknown), "Method not found: unknownMethod");
    let mut subscription = channel
        .listen("onStyleChanged", args(vec![]))
        .await
        .expect("listen enqueues");
    assert!(subscription.recv().await.is_none());
    let event_error = ServerChannel::<String>::listen(
        service.as_ref(),
        Arc::new("ctx".to_owned()),
        "onStyleChanged",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event errors");
    assert_eq!(
        error_message(&event_error),
        "Event not found: onStyleChanged"
    );
}
