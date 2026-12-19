mod support;

use std::sync::Arc;

use serde_json::{json, Value as Json};
use witcode_share::integrity::sha256_conversation_share_json;
use witcode_share::{
    register_conversation_share_channel, ConversationShareService, ConversationShareServiceOptions,
};
use witcode_storage::paths::WitcodePaths;

use support::{args, to_json, Harness, MockResponse, MockServer, MockSource, TempDir};

fn remote_rows() -> Json {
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
            "text": "Hello from the shared conversation"
        }
    ])
}

fn build_service(temp: &TempDir, base_url: &str) -> ConversationShareService {
    let paths = WitcodePaths::with_base_dir(temp.path());
    let source = Arc::new(MockSource::new(paths.clone(), Vec::new()));
    ConversationShareService::with_options(
        ConversationShareServiceOptions::new(paths)
            .with_base_url(base_url)
            .with_token_provider(Arc::new(|| Box::pin(async { None })))
            .with_source(source),
    )
}

#[tokio::test]
async fn preview_and_continuation_read_and_verify_payloads() {
    let temp = TempDir::new("remote-reads");
    let rows = remote_rows();
    let projection_sha = sha256_conversation_share_json(&rows).unwrap();
    let artifact_sha = sha256_conversation_share_json(&json!([])).unwrap();
    let server = {
        let rows = rows.clone();
        let projection_sha = projection_sha.clone();
        let artifact_sha = artifact_sha.clone();
        MockServer::start(
            move |request| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/v1/shares/abc/preview") => {
                    let mut preview_rows = rows.as_array().unwrap().clone();
                    preview_rows.push(json!({"kind": "futureRowKind", "rowId": 99}));
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "msg": "",
                            "data": {
                                "schema_version": 1,
                                "share": {
                                    "title": "Preview Title",
                                    "access_mode": "public_readonly",
                                    "created_at": 1_700_000_000_000_i64,
                                    "expires_at": 1_700_086_400_000_i64
                                },
                                "rows": Json::Array(preview_rows),
                                "artifacts": [],
                                "integrity": {
                                    "projection_sha256": projection_sha,
                                    "artifact_set_sha256": artifact_sha
                                }
                            }
                        }),
                    )
                }
                ("POST", "/api/v1/shares/abc/continuation") => {
                    let body = request.body_json();
                    assert_eq!(body["schema_version"], 1);
                    assert_eq!(body["client_request_id"], "req-cont-1");
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "msg": "",
                            "data": {
                                "schema_version": 1,
                                "import_grant_id": "grant-1",
                                "import_grant_expires_at": 1_700_100_000_000_i64,
                                "share": {
                                    "title": "Importable Title",
                                    "access_mode": "public_importable",
                                    "created_at": 1_700_000_000_000_i64,
                                    "expires_at": 1_700_086_400_000_i64,
                                    "share_id": "share-1"
                                },
                                "rows": rows,
                                "artifacts": [],
                                "integrity": {
                                    "projection_sha256": projection_sha,
                                    "artifact_set_sha256": artifact_sha
                                }
                            }
                        }),
                    )
                }
                other => MockResponse::json(
                    404,
                    json!({"code": 3211, "msg": format!("unexpected {other:?}")}),
                ),
            },
        )
        .await
    };
    let service = build_service(&temp, &server.base_url);
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");

    let preview = channel
        .call("getPreview", args(vec![json!("abc")]))
        .await
        .expect("getPreview");
    let preview = to_json(&preview);
    assert_eq!(preview["schema_version"], 1);
    assert_eq!(preview["share"]["title"], "Preview Title");
    assert_eq!(preview["rows"].as_array().unwrap().len(), 2);
    assert_eq!(preview["unsupportedRowCount"], 1);
    assert_eq!(preview["artifacts"], json!([]));

    let continuation = channel
        .call(
            "getContinuation",
            args(vec![
                json!({"shareCode": "abc", "clientRequestId": "req-cont-1"}),
            ]),
        )
        .await
        .expect("getContinuation");
    let continuation = to_json(&continuation);
    assert_eq!(continuation["schema_version"], 1);
    assert_eq!(continuation["import_grant_id"], "grant-1");
    assert_eq!(continuation["share"]["share_id"], "share-1");
    assert_eq!(continuation["share"]["access_mode"], "public_importable");
    assert_eq!(continuation["rows"].as_array().unwrap().len(), 2);
    assert_eq!(continuation["rawRows"].as_array().unwrap().len(), 2);
    assert_eq!(continuation["unsupportedRowCount"], 0);
    assert_eq!(
        continuation["integrity"]["projection_sha256"],
        projection_sha.as_str()
    );

    let recorded = server.recorded();
    assert_eq!(recorded.len(), 2);
    assert!(recorded
        .iter()
        .all(|request| request.header("authorization").is_none()));
}

#[tokio::test]
async fn remote_reads_reject_tampered_payload_and_newer_schema() {
    let temp = TempDir::new("remote-reads-bad");
    let rows = remote_rows();
    let valid_projection_sha = sha256_conversation_share_json(&rows).unwrap();
    let artifact_sha = sha256_conversation_share_json(&json!([])).unwrap();
    let server = {
        let rows = rows.clone();
        let artifact_sha = artifact_sha.clone();
        MockServer::start(move |request| {
            let host = request.header("host").unwrap_or("127.0.0.1").to_owned();
            let _ = host;
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/api/v1/shares/tampered/continuation") => {
                    let mut tampered_rows = rows.clone();
                    tampered_rows[1]["text"] = json!("tampered after hashing");
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "msg": "",
                            "data": {
                                "schema_version": 1,
                                "import_grant_id": "grant-1",
                                "import_grant_expires_at": 1_700_100_000_000_i64,
                                "share": {
                                    "title": "Tampered",
                                    "access_mode": "public_importable",
                                    "created_at": 1,
                                    "expires_at": 2,
                                    "share_id": "share-1"
                                },
                                "rows": tampered_rows,
                                "artifacts": [],
                                "integrity": {
                                    "projection_sha256": valid_projection_sha,
                                    "artifact_set_sha256": artifact_sha
                                }
                            }
                        }),
                    )
                }
                ("POST", "/api/v1/shares/newer/continuation") => MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "msg": "",
                        "data": {
                            "schema_version": 2,
                            "import_grant_id": "grant-1",
                            "import_grant_expires_at": 1,
                            "share": {
                                "title": "Newer",
                                "access_mode": "public_importable",
                                "created_at": 1,
                                "expires_at": 2,
                                "share_id": "share-1"
                            },
                            "rows": [],
                            "artifacts": [],
                            "integrity": {
                                "projection_sha256": valid_projection_sha,
                                "artifact_set_sha256": artifact_sha
                            }
                        }
                    }),
                ),
                ("GET", "/api/v1/shares/newer/preview") => MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "msg": "",
                        "data": {
                            "schema_version": 2,
                            "share": {
                                "title": "Newer",
                                "access_mode": "public_readonly",
                                "created_at": 1,
                                "expires_at": 2
                            },
                            "rows": [],
                            "artifacts": [],
                            "integrity": {
                                "projection_sha256": valid_projection_sha,
                                "artifact_set_sha256": artifact_sha
                            }
                        }
                    }),
                ),
                other => MockResponse::json(
                    404,
                    json!({"code": 3211, "msg": format!("unexpected {other:?}")}),
                ),
            }
        })
        .await
    };
    let service = build_service(&temp, &server.base_url);
    let harness = Harness::new().await;
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");

    let error = channel
        .call(
            "getContinuation",
            args(vec![
                json!({"shareCode": "tampered", "clientRequestId": "req-1"}),
            ]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "ConversationShareClientError");
    assert_eq!(
        rpc.kind,
        Some(witcode_rpc::Value::String("invalid_contract".to_owned()))
    );
    assert_eq!(rpc.message, "Conversation share integrity check failed");

    let error = channel
        .call(
            "getContinuation",
            args(vec![
                json!({"shareCode": "newer", "clientRequestId": "req-2"}),
            ]),
        )
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(
        rpc.kind,
        Some(witcode_rpc::Value::String(
            "unsupported_schema_version".to_owned()
        ))
    );
    assert_eq!(
        rpc.message,
        "Conversation share payload requires a newer WitCode version"
    );

    let error = channel
        .call("getPreview", args(vec![json!("newer")]))
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(
        rpc.kind,
        Some(witcode_rpc::Value::String(
            "unsupported_schema_version".to_owned()
        ))
    );
    assert_eq!(
        rpc.message,
        "Conversation share payload requires a newer WitCode version"
    );
}
