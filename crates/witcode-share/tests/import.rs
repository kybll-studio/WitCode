mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_rpc::Value;
use witcode_share::integrity::sha256_conversation_share_json;
use witcode_share::util::sha256_hex;
use witcode_share::{
    register_conversation_share_channel, ConversationShareService, ConversationShareServiceOptions,
};
use witcode_storage::paths::WitcodePaths;

use support::{args, to_json, Harness, MockResponse, MockServer, MockSource, TempDir};

fn raw_rows() -> Json {
    json!([
        {
            "rowId": 1,
            "turnId": "turn-1",
            "productTurnId": "pt-1",
            "createdAt": 1_700_000_000_000_i64,
            "createdAtSeq": 1,
            "kind": "turnHeader",
            "origin": "userInput",
            "state": "completedSuccess",
            "startedAt": 1_700_000_000_000_i64,
            "endedAt": 1_700_000_000_200_i64
        },
        {
            "rowId": 2,
            "turnId": "turn-1",
            "entityId": "ent-2",
            "productTurnId": "pt-1",
            "createdAt": 1_700_000_000_010_i64,
            "createdAtSeq": 2,
            "kind": "userInput",
            "origin": "realUser",
            "text": "Here is a note",
            "attachments": [
                {
                    "ref": "witcode-artifact://share/share-input-artifact-1",
                    "fileName": "note.txt",
                    "mime": "text/plain",
                    "bytes": 5
                }
            ]
        }
    ])
}

fn descriptor(artifact_type: &str, extension: &str, mime_type: &str) -> Json {
    let bytes = b"note!";
    json!({
        "artifact_id": "share-input-artifact-1",
        "logical_artifact_key": "share-input-key-1",
        "producer_product_turn_id": "share-product-turn-1",
        "artifact_version": 1,
        "state": "current",
        "ref": "witcode-artifact://share/share-input-artifact-1",
        "artifact_type": artifact_type,
        "display_name": format!("note.{extension}"),
        "extension": extension,
        "mime_type": mime_type,
        "size_bytes": bytes.len() as i64,
        "sha256": sha256_hex(bytes)
    })
}

fn continuation_with(
    download_base: &str,
    share_id: &str,
    title: &str,
    rows: &Json,
    descriptor: &Json,
    projection_sha_override: Option<&str>,
    artifact_sha_override: Option<&str>,
) -> Json {
    let mut wire_artifact = descriptor.clone();
    if let Some(object) = wire_artifact.as_object_mut() {
        object.insert(
            "download_url".to_owned(),
            Json::String(format!("{download_base}/download/note.txt")),
        );
        object.insert(
            "download_url_expires_at".to_owned(),
            json!(1_700_100_000_000_i64),
        );
    }
    let projection_sha = projection_sha_override
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| sha256_conversation_share_json(rows).unwrap());
    let artifact_sha = artifact_sha_override
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            sha256_conversation_share_json(&Json::Array(vec![descriptor.clone()])).unwrap()
        });
    json!({
        "schema_version": 1,
        "import_grant_id": "grant-1",
        "import_grant_expires_at": 1_700_100_000_000_i64,
        "share": {
            "title": title,
            "access_mode": "public_importable",
            "created_at": 1_700_000_000_000_i64,
            "expires_at": 1_700_086_400_000_i64,
            "share_id": share_id
        },
        "rows": rows,
        "artifacts": [wire_artifact],
        "integrity": {
            "projection_sha256": projection_sha,
            "artifact_set_sha256": artifact_sha
        }
    })
}

fn import_input(workspace: &str, share_code: &str, client_request_id: &str) -> Json {
    json!({
        "shareCode": share_code,
        "clientRequestId": client_request_id,
        "targetWorkspacePath": workspace,
        "locale": "zh-CN"
    })
}

fn make_service(
    temp: &TempDir,
    base_url: &str,
    source: Arc<MockSource>,
    conversation_root: &std::path::Path,
) -> ConversationShareService {
    ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url(base_url)
            .with_share_web_url("https://zcode.z.ai/cn/share")
            .with_token_provider(Arc::new(|| Box::pin(async { None })))
            .with_source(source)
            .with_conversation_workspace_root(conversation_root)
            .with_download_timeout_ms(5_000),
    )
}

#[tokio::test]
async fn import_installs_artifacts_creates_session_and_reuses_persisted_result() {
    let temp = TempDir::new("import");
    let workspace = temp.path().join("workspace");
    let conversation_root = temp.path().join("conversation-root");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_text = workspace.to_string_lossy().into_owned();

    let server = MockServer::start(|request| match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/v1/shares/abc/continuation") => {
            let host = request.header("host").unwrap().to_owned();
            let body = request.body_json();
            assert_eq!(body["schema_version"], 1);
            assert_eq!(body["client_request_id"], "req-import-1");
            let download_base = format!("http://{host}");
            let rows = raw_rows();
            let descriptor = descriptor("text", "txt", "text/plain");
            MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "msg": "",
                    "data": continuation_with(&download_base, "share-1", "Shared Title", &rows, &descriptor, None, None)
                }),
            )
        }
        ("GET", "/download/note.txt") => {
            MockResponse::bytes(200, "text/plain", b"note!".to_vec())
        }
        other => MockResponse::json(404, json!({"code": 3211, "msg": format!("unexpected {other:?}")})),
    })
    .await;

    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths, Vec::new()));
    let service = make_service(
        &temp,
        &server.base_url,
        Arc::clone(&source),
        &conversation_root,
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let mut progress = channel
        .listen("onDynamicImportProgress", Value::String("imp-1".to_owned()))
        .await
        .expect("listen import progress");
    tokio::time::sleep(Duration::from_millis(30)).await;

    let result = channel
        .call(
            "importShare",
            args(vec![
                import_input(&workspace_text, "abc", "req-import-1"),
                json!("imp-1"),
            ]),
        )
        .await
        .expect("importShare");
    let result = to_json(&result);
    assert_eq!(result["workspacePath"], workspace_text);
    assert_eq!(result["shareUrl"], "https://zcode.z.ai/cn/share/abc");
    assert_eq!(result["title"], "Shared Title");
    assert_eq!(result["reused"], false);
    assert!(result.get("fallbackReason").is_none());
    assert!(result.get("workspaceIdentity").is_none());
    let session_id = result["sessionId"].as_str().unwrap().to_owned();
    let context_id = result["contextId"].as_str().unwrap().to_owned();
    assert!(session_id.starts_with("share-import-"));
    assert!(context_id.starts_with("shared-context-"));

    let mut events: Vec<Json> = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), progress.recv())
            .await
            .expect("progress event timeout")
            .expect("progress stream closed");
        let event = to_json(&event);
        assert_eq!(event["operationId"], "imp-1");
        let phase = event["phase"].as_str().unwrap().to_owned();
        events.push(event);
        if phase == "complete" {
            break;
        }
    }
    let phases: Vec<&str> = events
        .iter()
        .map(|event| event["phase"].as_str().unwrap())
        .collect();
    assert_eq!(
        phases,
        vec![
            "downloading",
            "downloading",
            "installing",
            "committing",
            "complete"
        ]
    );
    assert_eq!(events[0]["completedArtifacts"], 0);
    assert_eq!(events[0]["totalArtifacts"], 1);
    assert_eq!(events[1]["completedArtifacts"], 1);
    assert_eq!(events[4]["completedArtifacts"], 1);

    // Installed files.
    let share_root = workspace.join(".witcode-share");
    let import_root = share_root.join("share-1");
    let artifact_path = import_root.join("shared-artifacts").join("note.txt");
    assert_eq!(std::fs::read(&artifact_path).unwrap(), b"note!");
    assert!(!import_root.join(".witcode-share-import.json").exists());
    let conversation: Json = serde_json::from_slice(
        &std::fs::read(import_root.join("shared-conversation.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(conversation["formatVersion"], 1);
    assert_eq!(conversation["shareId"], "share-1");
    assert_eq!(conversation["contextId"], context_id);
    assert_eq!(conversation["title"], "Shared Title");
    assert_eq!(conversation["rows"].as_array().unwrap().len(), 2);
    assert_eq!(
        conversation["artifacts"][0]["artifactId"],
        "share-input-artifact-1"
    );
    assert_eq!(
        conversation["artifacts"][0]["workspaceRelativePath"],
        ".witcode-share/share-1/shared-artifacts/note.txt"
    );

    // Session creation parameters.
    {
        let created = source.created_sessions.lock().unwrap().clone();
        assert_eq!(created.len(), 1);
        let params = &created[0];
        assert_eq!(params.session_id, session_id);
        assert_eq!(params.title, "来自分享：Shared Title");
        assert!(params.workspace_path == workspace_text);
        assert_eq!(params.workspace_identity, None);
        assert!(params
            .markdown
            .starts_with("# Shared conversation: Shared Title"));
        assert!(params.markdown.contains("## User\n\nHere is a note"));
        assert!(params.markdown.contains("### Attachments"));
        assert!(params
            .markdown
            .contains("- Path: .witcode-share/share-1/shared-artifacts/note.txt"));
        assert!(params.markdown.ends_with('\n'));
        assert_eq!(params.provenance["shareId"], "share-1");
        assert_eq!(params.provenance["contextId"], context_id);
        assert_eq!(
            params.provenance["shareUrl"],
            "https://zcode.z.ai/cn/share/abc"
        );
        assert_eq!(params.provenance["status"], "pending");
        assert_eq!(params.provenance["formatterVersion"], 1);
        assert_eq!(
            params.provenance["markdownSha256"],
            sha256_hex(params.markdown.as_bytes())
        );
        assert_eq!(
            params.provenance["installedArtifacts"][0]["artifactId"],
            "share-input-artifact-1"
        );
        assert_eq!(
            params.provenance["installedArtifacts"][0]["workspaceRelativePath"],
            ".witcode-share/share-1/shared-artifacts/note.txt"
        );
    }

    // Persistent import index under the conversation workspace root.
    let index_path = conversation_root.join(".witcode-share-imports.json");
    let index: Json = serde_json::from_slice(&std::fs::read(&index_path).unwrap()).unwrap();
    let expected_key = format!("abc\u{0}{workspace_text}\u{0}req-import-1");
    assert!(index.get(&expected_key).is_some(), "index keys: {index}");
    assert_eq!(index[&expected_key]["sessionId"], session_id.as_str());
    assert_eq!(index[&expected_key]["contextId"], context_id.as_str());

    assert_eq!(server.request_count("POST", "/continuation"), 1);
    assert_eq!(server.request_count("GET", "/download/note.txt"), 1);
    let continuation_request = server
        .recorded()
        .into_iter()
        .find(|request| request.path.ends_with("/continuation"))
        .unwrap();
    assert!(
        continuation_request.header("authorization").is_none(),
        "continuation is authorized by share code + request id, no auth header required"
    );

    // Same service reuses the completed result without another HTTP request.
    let reused = channel
        .call(
            "importShare",
            args(vec![
                import_input(&workspace_text, "abc", "req-import-1"),
                json!("imp-2"),
            ]),
        )
        .await
        .expect("reused import");
    let reused = to_json(&reused);
    assert_eq!(reused["reused"], true);
    assert_eq!(reused["sessionId"], session_id.as_str());
    assert_eq!(reused["contextId"], context_id.as_str());
    assert_eq!(server.request_count("POST", "/continuation"), 1);

    // A fresh service instance restores the completed import from disk.
    let source2 = Arc::new(MockSource::new(
        WitcodePaths::with_base_dir(temp.path()),
        Vec::new(),
    ));
    let service2 = make_service(&temp, &server.base_url, source2, &conversation_root);
    let harness2 = Harness::new().await;
    register_conversation_share_channel(&harness2.server, service2);
    let channel2 = harness2.channel("conversation-share");
    let persisted = channel2
        .call(
            "importShare",
            args(vec![
                import_input(&workspace_text, "abc", "req-import-1"),
                json!("imp-3"),
            ]),
        )
        .await
        .expect("persisted import reuse");
    let persisted = to_json(&persisted);
    assert_eq!(persisted["reused"], true);
    assert_eq!(persisted["sessionId"], session_id.as_str());
    assert_eq!(server.request_count("POST", "/continuation"), 1);

    // getImportedConversation round-trips from disk (also across instances).
    let imported = channel2
        .call(
            "getImportedConversation",
            args(vec![json!({
                "workspacePath": workspace_text,
                "contextId": context_id
            })]),
        )
        .await
        .expect("getImportedConversation");
    let imported = to_json(&imported);
    assert_eq!(imported["shareId"], "share-1");
    assert_eq!(imported["contextId"], context_id.as_str());
    assert_eq!(imported["title"], "Shared Title");
    assert_eq!(imported["rows"].as_array().unwrap().len(), 2);
    assert_eq!(imported["unsupportedRowCount"], 0);
    assert_eq!(
        imported["artifacts"][0]["workspaceRelativePath"],
        ".witcode-share/share-1/shared-artifacts/note.txt"
    );
    let missing = channel2
        .call(
            "getImportedConversation",
            args(vec![json!({
                "workspacePath": workspace_text,
                "contextId": "shared-context-missing"
            })]),
        )
        .await
        .expect("missing imported conversation");
    assert_eq!(to_json(&missing), Json::Null);
}

#[tokio::test]
async fn import_failure_branches_clean_up_import_owned_directory() {
    let temp = TempDir::new("import-fail");
    let workspace = temp.path().join("workspace");
    let conversation_root = temp.path().join("conversation-root");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_text = workspace.to_string_lossy().into_owned();

    // 1. Integrity verification failure on continuation payload.
    let tamper_server = {
        MockServer::start(move |request| match request.path.as_str() {
            "/api/v1/shares/abc/continuation" => {
                let host = request.header("host").unwrap().to_owned();
                let rows = raw_rows();
                let descriptor = descriptor("text", "txt", "text/plain");
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "msg": "",
                        "data": continuation_with(
                            &format!("http://{host}"),
                            "share-1",
                            "Tampered",
                            &rows,
                            &descriptor,
                            Some(&"0".repeat(64)),
                            None
                        )
                    }),
                )
            }
            _ => MockResponse::json(404, json!({"code": 3211, "msg": "not found"})),
        })
        .await
    };
    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths, Vec::new()));
    let service = make_service(
        &temp,
        &tamper_server.base_url,
        Arc::clone(&source),
        &conversation_root,
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call(
            "importShare",
            args(vec![
                import_input(&workspace_text, "abc", "req-bad-1"),
                json!("imp-bad-1"),
            ]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "ConversationShareClientError");
    assert_eq!(rpc.kind, Some(Value::String("invalid_contract".to_owned())));
    assert_eq!(rpc.message, "Conversation share integrity check failed");
    assert!(!workspace.join(".witcode-share").join("share-1").exists());
    assert!(source.created_sessions.lock().unwrap().is_empty());
    assert!(!conversation_root
        .join(".witcode-share-imports.json")
        .exists());

    // 2. Non-importable artifact format (executable disguised as text).
    let type_server = {
        MockServer::start(move |request| match request.path.as_str() {
            "/api/v1/shares/abc/continuation" => {
                let host = request.header("host").unwrap().to_owned();
                let rows = raw_rows();
                let descriptor = descriptor("text", "exe", "application/x-msdownload");
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "msg": "",
                        "data": continuation_with(
                            &format!("http://{host}"),
                            "share-type",
                            "Bad Type",
                            &rows,
                            &descriptor,
                            None,
                            None
                        )
                    }),
                )
            }
            _ => MockResponse::json(404, json!({"code": 3211, "msg": "not found"})),
        })
        .await
    };
    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths, Vec::new()));
    let service = make_service(
        &temp,
        &type_server.base_url,
        Arc::clone(&source),
        &conversation_root,
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call(
            "importShare",
            args(vec![
                import_input(&workspace_text, "abc", "req-bad-2"),
                json!("imp-bad-2"),
            ]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "ConversationShareServiceError");
    assert_eq!(rpc.kind, Some(Value::String("invalid_contract".to_owned())));
    assert_eq!(rpc.message, "Conversation artifact type is not importable");
    assert!(!workspace.join(".witcode-share").join("share-type").exists());
    assert_eq!(
        type_server.request_count("POST", "/continuation"),
        1,
        "artifact downloads must not start for a rejected type"
    );

    // 3. Downloaded bytes do not match the manifest digest.
    let mismatch_server = {
        MockServer::start(move |request| match request.path.as_str() {
            "/api/v1/shares/abc/continuation" => {
                let host = request.header("host").unwrap().to_owned();
                let rows = raw_rows();
                let descriptor = descriptor("text", "txt", "text/plain");
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "msg": "",
                        "data": continuation_with(
                            &format!("http://{host}"),
                            "share-mismatch",
                            "Mismatch",
                            &rows,
                            &descriptor,
                            None,
                            None
                        )
                    }),
                )
            }
            "/download/note.txt" => MockResponse::bytes(200, "text/plain", b"other".to_vec()),
            _ => MockResponse::json(404, json!({"code": 3211, "msg": "not found"})),
        })
        .await
    };
    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths, Vec::new()));
    let service = make_service(
        &temp,
        &mismatch_server.base_url,
        Arc::clone(&source),
        &conversation_root,
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call(
            "importShare",
            args(vec![
                import_input(&workspace_text, "abc", "req-bad-3"),
                json!("imp-bad-3"),
            ]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "ConversationShareServiceError");
    assert_eq!(rpc.kind, Some(Value::String("invalid_contract".to_owned())));
    assert_eq!(rpc.message, "Conversation artifact integrity check failed");
    assert_eq!(rpc_details(&error)["issues"][0]["code"], "artifact_changed");
    assert!(!workspace
        .join(".witcode-share")
        .join("share-mismatch")
        .exists());
    assert!(source.created_sessions.lock().unwrap().is_empty());

    // 4. Hostile share_id stays inside `.witcode-share` after sanitization.
    let traversal_server = {
        MockServer::start(move |request| match request.path.as_str() {
            "/api/v1/shares/abc/continuation" => {
                let rows = json!([
                    {
                        "rowId": 1,
                        "turnId": "turn-1",
                        "productTurnId": "pt-1",
                        "createdAt": 1_700_000_000_000_i64,
                        "createdAtSeq": 1,
                        "kind": "turnHeader",
                        "origin": "userInput",
                        "state": "completedSuccess",
                        "startedAt": 1_700_000_000_000_i64
                    },
                    {
                        "rowId": 2,
                        "turnId": "turn-1",
                        "productTurnId": "pt-1",
                        "createdAt": 1_700_000_000_010_i64,
                        "createdAtSeq": 2,
                        "kind": "assistantText",
                        "state": "complete",
                        "text": "hello"
                    }
                ]);
                let descriptor = descriptor("text", "txt", "text/plain");
                let data = continuation_with(
                    "http://127.0.0.1:1",
                    "../escape",
                    "Traversal",
                    &rows,
                    &descriptor,
                    None,
                    None,
                );
                let mut data = data;
                data["artifacts"] = json!([]);
                data["integrity"]["artifact_set_sha256"] =
                    Json::String(sha256_conversation_share_json(&json!([])).unwrap());
                let rows_value = rows.clone();
                data["rows"] = rows_value;
                MockResponse::json(200, json!({"code": 0, "msg": "", "data": data}))
            }
            _ => MockResponse::json(404, json!({"code": 3211, "msg": "not found"})),
        })
        .await
    };
    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths, Vec::new()));
    let service = make_service(
        &temp,
        &traversal_server.base_url,
        Arc::clone(&source),
        &conversation_root,
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let result = channel
        .call(
            "importShare",
            args(vec![
                import_input(&workspace_text, "abc", "req-bad-4"),
                json!("imp-bad-4"),
            ]),
        )
        .await
        .expect("traversal share_id is sanitized, not rejected");
    assert_eq!(to_json(&result)["reused"], false);
    let sanitized_root = workspace.join(".witcode-share").join("..-escape");
    assert!(sanitized_root.join("shared-conversation.json").exists());
    assert!(!temp.path().join("escape").exists());
    assert!(!workspace.join("escape").exists());
}

fn rpc_details(error: &witcode_rpc::Error) -> Json {
    use support::rpc_details;
    rpc_details(error)
}
