mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_rpc::Value;
use witcode_share::{
    register_conversation_share_channel, ConversationShareService, ConversationShareServiceOptions,
};
use witcode_storage::paths::WitcodePaths;

use support::{
    args, capabilities_json, rpc_details, sample_rows, to_json, Harness, MockResponse, MockServer,
    MockSource, TempDir,
};

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn multipart_field(body: &[u8], name: &str) -> Vec<u8> {
    let marker = format!("name=\"{name}\"");
    let position = find_subslice(body, marker.as_bytes()).expect("multipart field marker");
    let after = &body[position..];
    let header_end = find_subslice(after, b"\r\n\r\n").expect("multipart header end") + 4;
    let content = &after[header_end..];
    let content_end = find_subslice(content, b"\r\n--").expect("multipart boundary");
    content[..content_end].to_vec()
}

fn publish_input(workspace: &str) -> Json {
    json!({
        "workspacePath": workspace,
        "sessionId": "sess-1",
        "title": "  Weekly Report  ",
        "accessMode": "private",
        "ttlMs": 86_400_000_i64,
        "selection": {"kind": "all"},
        "clientRequestId": "req-1",
        "disclosureAcceptedAt": 1_700_000_000_000_i64,
        "locale": "zh-CN"
    })
}

fn pdf_bytes() -> Vec<u8> {
    b"%PDF-1.4\n% test report\n".to_vec()
}

#[tokio::test]
async fn preflight_reports_budgets_and_blocking_selection() {
    let temp = TempDir::new("preflight");
    let workspace = temp.path().join("workspace");
    let conversation_root = temp.path().join("conversation-root");
    std::fs::create_dir_all(&workspace).unwrap();
    let pdf = pdf_bytes();
    std::fs::write(workspace.join("report.pdf"), &pdf).unwrap();

    let server = MockServer::start(|request| {
        if request.path == "/api/v1/shares/capabilities" {
            MockResponse::json(
                200,
                json!({"code": 0, "msg": "", "data": capabilities_json()}),
            )
        } else {
            MockResponse::json(404, json!({"code": 3211, "msg": "not found"}))
        }
    })
    .await;
    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths.clone(), sample_rows()));
    source.attachments.lock().unwrap().insert(
        MockSource::attachment_key(2, 0),
        ("text/plain".to_owned(), b"note!".to_vec()),
    );
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(paths)
            .with_base_url(&server.base_url)
            .with_token("preflight-token")
            .with_source(source.clone())
            .with_conversation_workspace_root(&conversation_root),
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let workspace_text = workspace.to_string_lossy().into_owned();

    let result = channel
        .call(
            "preflight",
            args(vec![json!({
                "workspacePath": workspace_text,
                "sessionId": "sess-1",
                "selection": {"kind": "all"}
            })]),
        )
        .await
        .expect("preflight");
    let result = to_json(&result);
    assert_eq!(result["revision"], 7);
    assert_eq!(result["logEpoch"], "epoch-1");
    assert_eq!(result["blockingIssues"], json!([]));
    assert_eq!(result["skippableWarnings"], json!([]));
    assert_eq!(result["deferredIssues"], json!([]));
    assert_eq!(
        result["supportedArtifactTypes"].as_array().unwrap().len(),
        3
    );
    assert_eq!(result["ttlOptions"]["defaultMs"], 86_400_000_i64);
    assert_eq!(
        result["capabilitiesFingerprint"].as_str().unwrap().len(),
        64
    );
    let turns = result["turnResults"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["productTurnId"], "pt-1");
    assert_eq!(turns[0]["rowBudget"], json!({"count": 4, "limit": 1000}));
    let budget = &turns[0]["artifactBudget"];
    assert_eq!(budget["countLimit"], 10);
    assert_eq!(budget["bytesLimit"], 5_000_000);
    let items = budget["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let total_bytes: i64 = items
        .iter()
        .map(|item| item["bytes"].as_i64().unwrap())
        .sum();
    assert_eq!(total_bytes, 5 + pdf.len() as i64);
    assert!(items
        .iter()
        .all(|item| item["key"].as_str().unwrap().len() == 24));

    // Invalid selection -> blocking issue and no turn results.
    let invalid = channel
        .call(
            "preflight",
            args(vec![json!({
                "workspacePath": workspace_text,
                "sessionId": "sess-1",
                "selection": {"kind": "rowAnchors", "rowIds": [999]}
            })]),
        )
        .await
        .expect("invalid selection preflight");
    let invalid = to_json(&invalid);
    assert_eq!(invalid["blockingIssues"][0]["code"], "invalid_selection");
    assert_eq!(invalid["blockingIssues"][0]["scope"], "conversation");
    assert_eq!(invalid["turnResults"], json!([]));

    // Running turn / active tool call -> blocking issues attributed to the turn.
    {
        let mut rows = source.rows.lock().unwrap();
        rows[0]["state"] = json!("running");
        rows[2]["status"] = json!("running");
    }
    let blocked = channel
        .call(
            "preflight",
            args(vec![json!({
                "workspacePath": workspace_text,
                "sessionId": "sess-1",
                "selection": {"kind": "all"}
            })]),
        )
        .await
        .expect("blocked preflight");
    let blocked = to_json(&blocked);
    let codes: Vec<&str> = blocked["blockingIssues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"running_turn"));
    assert!(codes.contains(&"active_tool_call"));
    let turn_codes: Vec<&str> = blocked["turnResults"][0]["blockingIssues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["code"].as_str().unwrap())
        .collect();
    assert!(turn_codes.contains(&"running_turn"));
    assert!(turn_codes.contains(&"active_tool_call"));
}

#[tokio::test]
async fn publish_full_flow_uploads_artifacts_and_emits_progress() {
    let temp = TempDir::new("publish");
    let workspace = temp.path().join("workspace");
    let conversation_root = temp.path().join("conversation-root");
    std::fs::create_dir_all(&workspace).unwrap();
    let pdf = pdf_bytes();
    std::fs::write(workspace.join("report.pdf"), &pdf).unwrap();
    let workspace_text = workspace.to_string_lossy().into_owned();

    let state = Arc::new(Mutex::new(Json::Null));
    let uploads = Arc::new(Mutex::new(Vec::<Json>::new()));
    let confirm_bodies = Arc::new(Mutex::new(Vec::<Json>::new()));
    let confirm_calls = Arc::new(AtomicUsize::new(0));
    let server = {
        let state = Arc::clone(&state);
        let uploads = Arc::clone(&uploads);
        let confirm_bodies = Arc::clone(&confirm_bodies);
        let confirm_calls = Arc::clone(&confirm_calls);
        MockServer::start(
            move |request| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/v1/shares/capabilities") => MockResponse::json(
                    200,
                    json!({"code": 0, "msg": "", "data": capabilities_json()}),
                ),
                ("POST", "/api/v1/shares/preparations") => {
                    *state.lock().unwrap() = request.body_json();
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "msg": "",
                            "data": {
                                "preparation_id": "prep-1",
                                "status": "preparing",
                                "access_mode": "private",
                                "expires_at": 1_700_100_000_000_i64
                            }
                        }),
                    )
                }
                ("POST", "/api/v1/shares/preparations/prep-1/artifacts") => {
                    let descriptor_bytes = multipart_field(&request.body, "descriptor");
                    let descriptor: Json = serde_json::from_slice(&descriptor_bytes).unwrap();
                    assert!(!multipart_field(&request.body, "file").is_empty());
                    let text = String::from_utf8_lossy(&request.body);
                    assert!(text.contains(&format!(
                        "filename=\"{}\"",
                        descriptor["display_name"].as_str().unwrap()
                    )));
                    uploads.lock().unwrap().push(descriptor.clone());
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "msg": "",
                            "data": {
                                "artifact_id": descriptor["artifact_id"],
                                "size_bytes": descriptor["size_bytes"],
                                "sha256": descriptor["sha256"],
                                "status": "uploaded",
                                "safety_status": "passed"
                            }
                        }),
                    )
                }
                ("POST", "/api/v1/shares/preparations/prep-1/confirm") => {
                    confirm_bodies.lock().unwrap().push(request.body_json());
                    let call = confirm_calls.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        MockResponse::json(
                            409,
                            json!({"code": 3215, "msg": "safety check pending"}),
                        )
                        .with_header("retry-after-ms", "1")
                    } else {
                        MockResponse::json(
                            200,
                            json!({
                                "code": 0,
                                "msg": "",
                                "data": {
                                    "share_code": "abc123",
                                    "share_url": "https://zcode.z.ai/share/abc123",
                                    "access_mode": "private",
                                    "expires_at": 1_700_100_000_000_i64
                                }
                            }),
                        )
                    }
                }
                other => MockResponse::json(
                    404,
                    json!({"code": 3211, "msg": format!("unexpected {other:?}")}),
                ),
            },
        )
        .await
    };

    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths.clone(), sample_rows()));
    source.attachments.lock().unwrap().insert(
        MockSource::attachment_key(2, 0),
        ("text/plain".to_owned(), b"note!".to_vec()),
    );
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(paths)
            .with_base_url(&server.base_url)
            .with_share_web_url("https://zcode.z.ai/cn/share")
            .with_token("publish-token")
            .with_source(source)
            .with_conversation_workspace_root(&conversation_root)
            .with_confirm_poll_interval_ms(1)
            .with_confirm_poll_timeout_ms(5_000),
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let mut progress = channel
        .listen("onDynamicPublishProgress", Value::String("op-1".to_owned()))
        .await
        .expect("listen publish progress");
    let mut other_progress = channel
        .listen(
            "onDynamicPublishProgress",
            Value::String("op-other".to_owned()),
        )
        .await
        .expect("listen other progress");
    tokio::time::sleep(Duration::from_millis(30)).await;

    let result = channel
        .call(
            "publish",
            args(vec![publish_input(&workspace_text), json!("op-1")]),
        )
        .await
        .expect("publish");
    let result = to_json(&result);
    assert_eq!(result["share_code"], "abc123");
    assert_eq!(result["share_url"], "https://zcode.z.ai/cn/share/abc123");
    assert_eq!(result["access_mode"], "private");
    assert_eq!(result["expires_at"].as_f64(), Some(1_700_100_000_000_f64));

    let mut events: Vec<Json> = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), progress.recv())
            .await
            .expect("progress event timeout")
            .expect("progress stream closed");
        let event = to_json(&event);
        assert_eq!(event["operationId"], "op-1");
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
            "collecting",
            "uploading",
            "uploading",
            "uploading",
            "checking",
            "complete"
        ]
    );
    assert_eq!(events[0]["completedArtifacts"], 0);
    assert_eq!(events[0]["totalArtifacts"], 0);
    assert_eq!(events[1]["completedArtifacts"], 0);
    assert_eq!(events[1]["totalArtifacts"], 2);
    assert_eq!(events[3]["completedArtifacts"], 2);
    assert_eq!(events[4]["totalArtifacts"], 2);
    assert_eq!(events[5]["completedArtifacts"], 2);
    assert!(events.iter().all(|event| event.get("warnings").is_none()));
    // Filtered subscription for another operation receives nothing.
    let other = tokio::time::timeout(Duration::from_millis(100), other_progress.recv()).await;
    assert!(
        other.is_err(),
        "other operation subscription must stay silent"
    );

    let preparation = state.lock().unwrap().clone();
    assert_eq!(preparation["title"], "Weekly Report");
    assert_eq!(preparation["client_request_id"], "req-1");
    assert_eq!(preparation["schema_version"], 1);
    assert_eq!(preparation["access_mode"], "private");
    assert_eq!(preparation["ttl_ms"], 86_400_000_i64);
    assert_eq!(preparation["artifact_count"], 2);
    assert_eq!(preparation["source_session_id"], "sess-1");
    assert_eq!(preparation["payload_sha256"].as_str().unwrap().len(), 64);

    let uploads = uploads.lock().unwrap().clone();
    assert_eq!(uploads.len(), 2);
    let pdf_descriptor = uploads
        .iter()
        .find(|descriptor| descriptor["artifact_type"] == "pdf")
        .expect("pdf descriptor")
        .clone();
    assert_eq!(pdf_descriptor["display_name"], "report.pdf");
    assert_eq!(pdf_descriptor["extension"], "pdf");
    assert_eq!(pdf_descriptor["size_bytes"], pdf.len() as i64);
    assert_eq!(
        pdf_descriptor["producer_product_turn_id"],
        "share-product-turn-1"
    );
    assert_eq!(
        pdf_descriptor["ref"],
        "witcode-artifact://share/share-artifact-1"
    );
    let txt_descriptor = uploads
        .iter()
        .find(|descriptor| descriptor["artifact_type"] == "text")
        .expect("text descriptor")
        .clone();
    assert_eq!(txt_descriptor["artifact_id"], "share-input-artifact-1");
    assert_eq!(txt_descriptor["display_name"], "note.txt");
    assert_eq!(txt_descriptor["size_bytes"], 5);

    let bodies = confirm_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0], bodies[1],
        "pending retry must resend the same DTO"
    );
    let confirm = &bodies[1];
    assert_eq!(
        confirm["selected_product_turn_ids"],
        json!(["share-product-turn-1"])
    );
    let rows = confirm["projection"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row["rowId"], (index + 1) as i64);
    }
    assert_eq!(rows[0]["kind"], "turnHeader");
    assert_eq!(rows[0]["productTurnId"], "share-product-turn-1");
    assert_eq!(rows[1]["kind"], "userInput");
    assert_eq!(
        rows[1]["attachments"][0]["ref"],
        "witcode-artifact://share/share-input-artifact-1"
    );
    assert_eq!(
        rows[1]["attachments"][0]["previewRef"],
        "witcode-artifact://share/share-input-artifact-1"
    );
    assert_eq!(rows[1]["attachments"][0]["bytes"], 5);
    assert_eq!(rows[4]["kind"], "artifact");
    assert_eq!(rows[4]["artifactVersionId"], "share-artifact-1");
    assert_eq!(rows[4]["logicalArtifactKey"], "share-artifact-key-1");
    assert_eq!(rows[4]["ref"], "witcode-artifact://share/share-artifact-1");
    let rows_text = serde_json::to_string(rows).unwrap();
    assert!(!rows_text.contains("\"pt-1\""));
    assert!(!rows_text.contains("\"turn-1\""));
    assert!(!rows_text.contains("\"ent-1\""));
    assert!(!rows_text.contains("\"tc-1\""));
    assert!(rows_text.contains("\"share-turn-1\""));
    assert!(rows_text.contains("\"share-tool-call-1\""));
    assert!(rows_text.contains("\"share-entity-1\""));
    assert!(confirm["projection"].get("content_blocks").is_none());
    assert_eq!(
        confirm["disclosure_confirmation"],
        json!({"version": 1, "accepted_at": 1_700_000_000_000_i64, "acknowledged_no_secret_detection": true})
    );
    assert_eq!(
        confirm["integrity"]["projection_sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(
        confirm["integrity"]["artifact_set_sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert!(confirm["integrity"].get("content_blocks_sha256").is_none());
    let expected_payload_hash =
        witcode_share::integrity::sha256_conversation_share_json(confirm).unwrap();
    assert_eq!(preparation["payload_sha256"], expected_payload_hash);

    let recorded = server.recorded();
    assert!(recorded.iter().all(|request| {
        request.header("authorization") == Some("Bearer publish-token")
            && request.header("x-request-id").is_some()
    }));
}

#[tokio::test]
async fn publish_failure_branches_do_not_fake_success() {
    let temp = TempDir::new("publish-fail");
    let workspace = temp.path().join("workspace");
    let conversation_root = temp.path().join("conversation-root");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_text = workspace.to_string_lossy().into_owned();

    // Unauthenticated: no token configured.
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({"code": 0, "msg": "", "data": capabilities_json()}),
        )
    })
    .await;
    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths.clone(), sample_rows()));
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(paths.clone())
            .with_base_url(&server.base_url)
            .with_token_provider(Arc::new(|| Box::pin(async { None })))
            .with_source(source.clone())
            .with_conversation_workspace_root(&conversation_root),
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call(
            "publish",
            args(vec![publish_input(&workspace_text), json!("op-unauth")]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(
        rpc.kind,
        Some(Value::String("authentication_required".to_owned()))
    );
    assert_eq!(rpc.message, "Conversation share authentication required");
    assert!(
        server.recorded().is_empty(),
        "no request may be sent without auth"
    );

    // Server rejection with error envelope on prepare.
    let reject_server = MockServer::start(|request| match request.path.as_str() {
        "/api/v1/shares/capabilities" => MockResponse::json(
            200,
            json!({"code": 0, "msg": "", "data": capabilities_json()}),
        ),
        "/api/v1/shares/preparations" => MockResponse::json(
            400,
            json!({
                "code": 3206,
                "msg": "disclosure required",
                "logid": "req-log-1",
                "data": {"rule": "field_invalid", "field": "disclosure_confirmation"}
            }),
        ),
        _ => MockResponse::json(404, json!({"code": 3211, "msg": "not found"})),
    })
    .await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(paths.clone())
            .with_base_url(&reject_server.base_url)
            .with_token("t")
            .with_source(source.clone())
            .with_conversation_workspace_root(&conversation_root),
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call(
            "publish",
            args(vec![publish_input(&workspace_text), json!("op-reject")]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "ConversationShareClientError");
    assert_eq!(
        rpc.kind,
        Some(Value::String("disclosure_required".to_owned()))
    );
    assert_eq!(rpc.code, Some(Value::Int(3206)));
    assert_eq!(rpc.message, "disclosure required");
    let details = rpc_details(&error);
    assert_eq!(details["rejection"]["rule"], "field_invalid");
    assert_eq!(details["requestId"], "req-log-1");

    // Running structure -> invalid_conversation with sanitized issues.
    {
        let mut rows = source.rows.lock().unwrap();
        rows[0]["state"] = json!("running");
    }
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(paths.clone())
            .with_base_url(&server.base_url)
            .with_token("t")
            .with_source(source.clone())
            .with_conversation_workspace_root(&conversation_root),
    );
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call(
            "publish",
            args(vec![publish_input(&workspace_text), json!("op-structure")]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(
        rpc.kind,
        Some(Value::String("invalid_conversation".to_owned()))
    );
    assert_eq!(
        rpc.message,
        "Selected conversation contains unsupported structure"
    );
    let details = rpc_details(&error);
    assert_eq!(details["issues"][0]["code"], "running_turn");
}
