mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_assets::memory::{
    PROJECT_MEMORY_FILE_CHANGED_ERROR_CODE, PROJECT_MEMORY_PREVIEW_LIMIT_EXCEEDED_ERROR_CODE,
};
use witcode_assets::{register_memory_channel, MemoryService};
use witcode_rpc::{ServerChannel, Value};

#[tokio::test]
async fn memory_user_crud_project_listing_preview_and_unknowns() {
    let dir = TempDir::new("memory");
    let root = dir.path();
    let service = Arc::new(MemoryService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_memory_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("memory");

    // Missing memory file yields null.
    let loaded = call_json(
        &channel,
        "loadMemory",
        json!({ "workspacePath": root.to_string_lossy(), "agentId": "claude" }),
    )
    .await;
    assert_eq!(loaded, json!({ "memory": null }));

    // getUserMemoryDirectory creates ~/.claude/memory.
    let dir_result = call_json(&channel, "getUserMemoryDirectory", json!({})).await;
    let memory_dir = root.join(".claude").join("memory");
    assert_eq!(
        dir_result["path"].as_str().unwrap().replace('\\', "/"),
        memory_dir.to_string_lossy().replace('\\', "/")
    );
    assert!(memory_dir.is_dir());

    // saveMemory writes config.content into MEMORY.md.
    call_void(
        &channel,
        "saveMemory",
        json!({
            "workspacePath": root.to_string_lossy(),
            "agentId": "claude",
            "config": { "content": "# Memory\n\nRemember this." }
        }),
    )
    .await;
    let memory_file = memory_dir.join("MEMORY.md");
    assert_eq!(
        std::fs::read_to_string(&memory_file).unwrap(),
        "# Memory\n\nRemember this."
    );
    let loaded = call_json(
        &channel,
        "loadMemory",
        json!({ "workspacePath": root.to_string_lossy(), "agentId": "claude" }),
    )
    .await;
    assert_eq!(
        loaded["memory"],
        json!({ "content": "# Memory\n\nRemember this.", "enabled": true })
    );

    // clearMemory truncates the file but keeps it readable as empty content.
    call_void(
        &channel,
        "clearMemory",
        json!({ "workspacePath": root.to_string_lossy(), "agentId": "claude" }),
    )
    .await;
    assert_eq!(std::fs::read_to_string(&memory_file).unwrap(), "");
    let loaded = call_json(
        &channel,
        "loadMemory",
        json!({ "workspacePath": root.to_string_lossy(), "agentId": "claude" }),
    )
    .await;
    assert_eq!(loaded["memory"], json!({ "content": "", "enabled": true }));

    // clearMemory on a missing directory is a no-op success.
    let dir2 = TempDir::new("memory-missing");
    let service2 = Arc::new(MemoryService::with_base_dir(dir2.path()));
    let harness2 = Harness::new(Duration::from_millis(200)).await;
    register_memory_channel(&harness2.server, service2);
    let channel2 = harness2.client.get_channel("memory");
    call_void(
        &channel2,
        "clearMemory",
        json!({ "workspacePath": dir2.path().to_string_lossy(), "agentId": "claude" }),
    )
    .await;
    assert!(!dir2.join(".claude").exists());

    // Parameter validation errors.
    let missing_agent = channel
        .call("loadMemory", args(vec![json!({ "workspacePath": "/tmp" })]))
        .await
        .expect_err("missing agentId must fail");
    assert!(error_message(&missing_agent).contains("agentId"));
    let missing_config = channel
        .call(
            "saveMemory",
            args(vec![
                json!({ "workspacePath": "/tmp", "agentId": "claude" }),
            ]),
        )
        .await
        .expect_err("missing config must fail");
    assert!(error_message(&missing_config).contains("config"));
    let missing_content = channel
        .call(
            "saveMemory",
            args(vec![json!({
                "workspacePath": "/tmp",
                "agentId": "claude",
                "config": {}
            })]),
        )
        .await
        .expect_err("missing content must fail");
    assert!(error_message(&missing_content).contains("content"));

    // Project memory listing.
    let projects_root = root
        .join(".witcode")
        .join("cli")
        .join("memories")
        .join("projects");
    let ws_a = projects_root.join("alpha-0123456789abcdef");
    let ws_a_memory = ws_a.join("memory");
    write_text(&ws_a_memory.join("MEMORY.md"), "# Alpha index\n");
    write_text(&ws_a_memory.join("zeta-note.md"), "zeta content");
    write_text(&ws_a_memory.join("beta-note.md"), "beta content");
    write_text(&ws_a_memory.join("ignored.txt"), "not markdown");
    let ws_b = projects_root.join("beta-project-fedcba9876543210");
    let ws_b_memory = ws_b.join("memory");
    write_text(&ws_b_memory.join("README.md"), "another item");
    // Directory with no recognized memory files is omitted.
    std::fs::create_dir_all(projects_root.join("empty-0011223344556677").join("memory")).unwrap();
    // Regular file where workspace directory is expected is ignored.
    write_text(&projects_root.join("file-not-dir"), "x");

    let listed = channel
        .call("listProjectMemories", args(vec![]))
        .await
        .unwrap();
    let listed = to_json(&listed);
    let workspaces = listed.as_array().unwrap();
    let ids: Vec<&str> = workspaces
        .iter()
        .map(|workspace| workspace["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"alpha-0123456789abcdef"), "listed: {listed}");
    assert!(
        ids.contains(&"beta-project-fedcba9876543210"),
        "listed: {listed}"
    );
    assert!(!ids.contains(&"empty-0011223344556677"));
    assert!(!ids.contains(&"file-not-dir"));
    assert_eq!(workspaces.len(), 2, "listed: {listed}");

    let alpha = workspaces
        .iter()
        .find(|workspace| workspace["id"] == json!("alpha-0123456789abcdef"))
        .unwrap();
    assert_eq!(alpha["label"], json!("alpha"));
    let files = alpha["files"].as_array().unwrap();
    let file_names: Vec<&str> = files
        .iter()
        .map(|file| file["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        file_names,
        vec!["MEMORY.md", "beta-note.md", "zeta-note.md"]
    );
    assert_eq!(files[0]["kind"], json!("index"));
    assert_eq!(files[1]["kind"], json!("item"));
    assert_eq!(files[0]["size"], json!(14));
    assert!(files[0]["updatedAt"].as_f64().unwrap() > 0.0);
    assert!(files[0]["path"]
        .as_str()
        .unwrap()
        .replace('\\', "/")
        .ends_with("alpha-0123456789abcdef/memory/MEMORY.md"));
    assert!(alpha["updatedAt"].as_f64().unwrap() > 0.0);

    let beta = workspaces
        .iter()
        .find(|workspace| workspace["id"] == json!("beta-project-fedcba9876543210"))
        .unwrap();
    assert_eq!(beta["label"], json!("beta-project"));

    // readProjectMemoryFile returns raw content and updatedAt.
    let read = call_json(
        &channel,
        "readProjectMemoryFile",
        json!({
            "workspaceId": "alpha-0123456789abcdef",
            "fileName": "beta-note.md"
        }),
    )
    .await;
    assert_eq!(read["content"], json!("beta content"));
    assert!(read["updatedAt"].as_f64().unwrap() > 0.0);

    // Invalid path segments and non-markdown names are rejected.
    for (workspace_id, file_name) in [
        ("../escape", "MEMORY.md"),
        ("alpha-0123456789abcdef", "../MEMORY.md"),
        ("alpha-0123456789abcdef", "ignored.txt"),
        ("alpha-0123456789abcdef", ""),
        ("..", "MEMORY.md"),
    ] {
        let error = channel
            .call(
                "readProjectMemoryFile",
                args(vec![
                    json!({ "workspaceId": workspace_id, "fileName": file_name }),
                ]),
            )
            .await
            .expect_err("invalid project memory path must fail");
        assert_eq!(error_message(&error), "Invalid Project Memory path");
    }

    // Missing file surfaces ENOENT.
    let missing = channel
        .call(
            "readProjectMemoryFile",
            args(vec![json!({
                "workspaceId": "alpha-0123456789abcdef",
                "fileName": "missing.md"
            })]),
        )
        .await
        .expect_err("missing file must fail");
    assert_eq!(error_code(&missing).as_deref(), Some("ENOENT"));

    // Exact-case matching rejects case aliases (e.g. memory.md for MEMORY.md).
    let case_mismatch = channel
        .call(
            "readProjectMemoryFile",
            args(vec![json!({
                "workspaceId": "alpha-0123456789abcdef",
                "fileName": "memory.md"
            })]),
        )
        .await;
    if let Err(error) = case_mismatch {
        let message = error_message(&error);
        assert!(
            message.contains("does not match exactly") || message.contains("ENOENT"),
            "unexpected case mismatch error: {message}"
        );
    }

    // Preview size limit uses structured error code.
    let oversized = vec![b'x'; 5 * 1024 * 1024 + 1];
    std::fs::write(ws_b_memory.join("huge.md"), oversized).unwrap();
    let too_large = channel
        .call(
            "readProjectMemoryFile",
            args(vec![json!({
                "workspaceId": "beta-project-fedcba9876543210",
                "fileName": "huge.md"
            })]),
        )
        .await
        .expect_err("oversized preview must fail");
    assert_eq!(
        error_code(&too_large).as_deref(),
        Some(PROJECT_MEMORY_PREVIEW_LIMIT_EXCEEDED_ERROR_CODE)
    );
    // Sanity check the exported constants stay distinct.
    assert_ne!(
        PROJECT_MEMORY_FILE_CHANGED_ERROR_CODE,
        PROJECT_MEMORY_PREVIEW_LIMIT_EXCEEDED_ERROR_CODE
    );

    // Unknown method / event.
    let unknown = channel
        .call("unknownMethod", args(vec![]))
        .await
        .expect_err("unknown method must fail");
    assert_eq!(error_message(&unknown), "Method not found: unknownMethod");
    let mut subscription = channel
        .listen("onMemoryChanged", args(vec![]))
        .await
        .expect("listen enqueues");
    assert!(subscription.recv().await.is_none());
    let event_error = ServerChannel::<String>::listen(
        service.as_ref(),
        Arc::new("ctx".to_owned()),
        "onMemoryChanged",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event errors");
    assert_eq!(
        error_message(&event_error),
        "Event not found: onMemoryChanged"
    );
}
