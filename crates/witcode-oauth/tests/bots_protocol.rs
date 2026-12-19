#![recursion_limit = "256"]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::Engine;
use serde_json::{json, Value as Json};
use support::*;
use witcode_oauth::bots::{BotEndpoints, BotsService, BotsServiceOptions};
use witcode_oauth::{register_bots_channel, MemoryCredentialAccess, BOTS_CHANNEL_NAME};

fn endpoints_for(server: &MockServer) -> BotEndpoints {
    let base = server.base_url().to_owned();
    BotEndpoints {
        feishu_open_base_url: base.clone(),
        lark_open_base_url: base.clone(),
        feishu_accounts_base_url: base.clone(),
        lark_accounts_base_url: base.clone(),
        weixin_ilink_base_url: base.clone(),
        telegram_api_base_url: base,
    }
}

#[tokio::test]
async fn bots_webhook_callback_secret_validation_dedupe_and_delivery() {
    let tmp = TempDir::new("bots-webhook-callback");
    let server = MockServer::start(|request| {
        if request.method == "POST" && request.path == "/hook" {
            MockResponse::json(200, json!({ "ok": true }))
        } else {
            MockResponse::json(404, json!({ "error": "unexpected" }))
        }
    })
    .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(creds.clone() as Arc<dyn witcode_oauth::CredentialAccess>)
            .endpoints(endpoints_for(&server)),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);
    let secret = "whsec-callback-111";
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "hook-1",
                    "provider": "webhook",
                    "name": "Hook",
                    "enabled": true,
                    "providerUserId": "user-1",
                    "allowedWorkspaces": ["*"],
                    "webhookUrl": format!("{}/hook", server.base_url()),
                    "webhookAuthHeaderName": "x-callback-secret"
                },
                "webhookSecretValue": secret
            })]),
        )
        .await
        .unwrap();

    let valid_payload = json!({
        "botId": "hook-1",
        "text": "/help",
        "userId": "user-1",
        "displayName": "Alice",
        "chatType": "private",
        "messageId": "m-1",
        "webhookSecret": secret
    });
    let response = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![json!("webhook"), valid_payload.clone()]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(response.get("ok"), Some(&json!(true)));
    let replies = response
        .get("replies")
        .and_then(Json::as_array)
        .expect("replies");
    assert_eq!(replies.len(), 1);
    assert!(replies[0]
        .get("text")
        .and_then(Json::as_str)
        .unwrap()
        .contains("WitCode 机器人命令："));
    let hook_requests = server.requests_matching("POST", "/hook");
    assert_eq!(hook_requests.len(), 1);
    assert_eq!(hook_requests[0].header("x-callback-secret"), Some(secret));
    let body = hook_requests[0].body_json();
    assert_eq!(body.get("type"), Some(&json!("witcode.bot.message")));
    assert_eq!(body.get("botId"), Some(&json!("hook-1")));
    assert_eq!(body.get("provider"), Some(&json!("webhook")));
    assert_eq!(body.get("userId"), Some(&json!("user-1")));
    assert!(body
        .get("text")
        .and_then(Json::as_str)
        .unwrap()
        .contains("WitCode 机器人命令："));

    // Duplicate provider message id is deduplicated and not delivered again.
    let duplicate = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![json!("webhook"), valid_payload.clone()]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(duplicate, json!({ "ok": true, "replies": [] }));
    assert_eq!(server.requests_matching("POST", "/hook").len(), 1);

    // A wrong webhook secret returns a failure reply and sends nothing.
    let wrong_secret = json!({
        "botId": "hook-1",
        "text": "/status",
        "userId": "user-1",
        "messageId": "m-2",
        "webhookSecret": "wrong-secret"
    });
    let response = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![json!("webhook"), wrong_secret]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(response.get("ok"), Some(&json!(true)));
    let replies = response.get("replies").and_then(Json::as_array).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("Webhook secret 校验失败。")
    );
    assert_eq!(server.requests_matching("POST", "/hook").len(), 1);

    // handleProviderCallback returns the replies array directly.
    let callback_payload = json!({
        "botId": "hook-1",
        "text": "/status",
        "userId": "user-1",
        "messageId": "m-3",
        "webhookSecret": secret
    });
    let replies = to_json(
        &channel
            .call(
                "handleProviderCallback",
                args(vec![json!("webhook"), callback_payload]),
            )
            .await
            .unwrap(),
    );
    let replies = replies.as_array().expect("callback replies");
    assert_eq!(replies.len(), 1);
    let status_text = replies[0].get("text").and_then(Json::as_str).unwrap();
    assert!(status_text.contains("工作区:"), "{status_text}");
    assert_eq!(server.requests_matching("POST", "/hook").len(), 2);

    // Payload without required fields yields no replies.
    let empty = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![json!("webhook"), json!({ "botId": "hook-1" })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(empty, json!({ "ok": true, "replies": [] }));

    // Unsupported provider status/result semantics.
    let unsupported = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![json!("mystery"), json!({})]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        unsupported,
        json!({ "ok": false, "replies": [], "status": 400 })
    );
    let unsupported_replies = to_json(
        &channel
            .call(
                "handleProviderCallback",
                args(vec![json!("mystery"), json!({})]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(unsupported_replies, json!([]));
}

#[tokio::test]
async fn bots_feishu_telegram_weixin_callbacks_and_testbot_protocols() {
    let tmp = TempDir::new("bots-provider-protocol");
    let send_counter = Arc::new(AtomicUsize::new(0));
    let counter_for_server = Arc::clone(&send_counter);
    let server = MockServer::start(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/open-apis/auth/v3/tenant_access_token/internal") => {
                let body = request.body_json();
                assert_eq!(body.get("app_id"), Some(&json!("cli_app")));
                assert_eq!(body.get("app_secret"), Some(&json!("cli-secret")));
                MockResponse::json(
                    200,
                    json!({ "code": 0, "tenant_access_token": "tenant-token", "expire": 7200 }),
                )
            }
            ("GET", "/open-apis/application/v6/applications/cli_app") => {
                assert_eq!(request.header("authorization"), Some("Bearer tenant-token"));
                MockResponse::json(
                    200,
                    json!({ "code": 0, "data": { "app": { "app_name": "Feishu Bot" } } }),
                )
            }
            ("POST", "/open-apis/im/v1/messages") => {
                assert_eq!(request.header("authorization"), Some("Bearer tenant-token"));
                assert_eq!(
                    request.query_value("receive_id_type").as_deref(),
                    Some("open_id")
                );
                let body = request.body_json();
                assert_eq!(body.get("receive_id"), Some(&json!("ou_owner")));
                assert_eq!(body.get("msg_type"), Some(&json!("interactive")));
                let content = body.get("content").and_then(Json::as_str).unwrap();
                assert!(content.contains("WitCode 机器人命令："), "{content}");
                let id = counter_for_server.fetch_add(1, Ordering::SeqCst) + 1;
                MockResponse::json(
                    200,
                    json!({ "code": 0, "data": { "message_id": format!("om_send_{id}") } }),
                )
            }
            ("POST", "/ilink/bot/getconfig") => {
                assert_eq!(
                    request.header("authorization"),
                    Some("Bearer wx-bot-token-1")
                );
                assert_eq!(
                    request.header("authorizationtype"),
                    Some("ilink_bot_token")
                );
                assert!(request.header("x-wechat-uin").is_some());
                assert_eq!(
                    request.body_json().pointer("/base_info/channel_version"),
                    Some(&json!("2.0.0"))
                );
                MockResponse::json(200, json!({ "ret": 0 }))
            }
            ("GET", "/bottg-token-1/getMe") => MockResponse::json(
                200,
                json!({ "ok": true, "result": { "id": 1, "is_bot": true, "username": "test_bot" } }),
            ),
            ("POST", "/bottg-token-1/sendMessage") => {
                let body = request.body_json();
                assert_eq!(body.get("chat_id"), Some(&json!("77")));
                let text = body.get("text").and_then(Json::as_str).unwrap();
                assert!(text.contains("WitCode 机器人命令："), "{text}");
                MockResponse::json(200, json!({ "ok": true, "result": { "message_id": 99 } }))
            }
            _ => MockResponse::json(404, json!({ "error": "unexpected" })),
        }
    })
    .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(creds.clone() as Arc<dyn witcode_oauth::CredentialAccess>)
            .endpoints(endpoints_for(&server)),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);

    let feishu_secret = "feishu-token-222";
    let saved = to_json(
        &channel
            .call(
                "saveBot",
                args(vec![json!({
                    "bot": {
                        "id": "feishu-1",
                        "provider": "feishu",
                        "name": "Feishu Bot",
                        "enabled": true,
                        "feishuAppId": "cli_app",
                        "providerUserId": "ou_owner",
                        "allowedWorkspaces": ["*"]
                    },
                    "credentialValue": "cli-secret",
                    "webhookSecretValue": feishu_secret
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        saved.get("credentialRef").and_then(Json::as_str),
        Some("bot:feishu-1:credential")
    );
    assert_eq!(
        saved.get("webhookSecretRef").and_then(Json::as_str),
        Some("bot:feishu-1:webhook-secret")
    );
    assert!(!saved.to_string().contains("cli-secret"));
    assert!(!saved.to_string().contains(feishu_secret));

    let tested = to_json(
        &channel
            .call("testBot", args(vec![json!("feishu-1")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        tested,
        json!({
            "ok": true,
            "message": "Feishu app credentials are valid.",
            "provider": "feishu"
        })
    );

    let feishu_event = |message_id: &str, token: &str| {
        json!({
            "botId": "feishu-1",
            "header": { "token": token, "event_id": format!("evt-{message_id}") },
            "event": {
                "sender": {
                    "sender_type": "user",
                    "sender_id": { "open_id": "ou_owner" },
                    "sender_name": "Owner"
                },
                "message": {
                    "message_id": message_id,
                    "chat_type": "p2p",
                    "message_type": "text",
                    "content": "{\"text\":\"/help\"}"
                }
            }
        })
    };

    // Wrong verification token is rejected with 401.
    let rejected = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![
                    json!("feishu"),
                    feishu_event("om_in_0", "wrong-token"),
                ]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        rejected,
        json!({
            "ok": false,
            "replies": [],
            "status": 401,
            "responseBody": { "error": "Webhook secret 校验失败。" }
        })
    );
    assert_eq!(send_counter.load(Ordering::SeqCst), 0);

    // Valid private message replies through Feishu send API.
    let response = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![
                    json!("feishu"),
                    feishu_event("om_in_1", feishu_secret),
                ]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(response.get("ok"), Some(&json!(true)));
    let replies = response.get("replies").and_then(Json::as_array).unwrap();
    assert_eq!(replies.len(), 1);
    assert!(replies[0]
        .get("text")
        .and_then(Json::as_str)
        .unwrap()
        .contains("WitCode 机器人命令："));
    assert_eq!(send_counter.load(Ordering::SeqCst), 1);

    // Same message id is deduplicated and not sent twice.
    let duplicated = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![
                    json!("feishu"),
                    feishu_event("om_in_1", feishu_secret),
                ]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(duplicated, json!({ "ok": true, "replies": [] }));
    assert_eq!(send_counter.load(Ordering::SeqCst), 1);

    // New message id goes through handleProviderCallback directly.
    let replies = to_json(
        &channel
            .call(
                "handleProviderCallback",
                args(vec![
                    json!("feishu"),
                    feishu_event("om_in_2", feishu_secret),
                ]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(replies.as_array().map(Vec::len), Some(1));
    assert_eq!(send_counter.load(Ordering::SeqCst), 2);
    assert_eq!(
        server
            .requests_matching("GET", "/open-apis/application/v6/applications/cli_app")
            .len(),
        1
    );

    // Weixin testBot with stored token and missing token branch.
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "wx-1",
                    "provider": "weixin",
                    "name": "Weixin Bot",
                    "enabled": true,
                    "allowedWorkspaces": ["*"]
                },
                "credentialValue": "wx-bot-token-1"
            })]),
        )
        .await
        .unwrap();
    let wx_tested = to_json(
        &channel
            .call("testBot", args(vec![json!("wx-1")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        wx_tested,
        json!({
            "ok": true,
            "message": "Weixin iLink API is reachable.",
            "provider": "weixin"
        })
    );
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "wx-2",
                    "provider": "weixin",
                    "name": "Weixin 2",
                    "enabled": true
                }
            })]),
        )
        .await
        .unwrap();
    let wx_missing = to_json(
        &channel
            .call("testBot", args(vec![json!("wx-2")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        wx_missing,
        json!({
            "ok": false,
            "message": "Weixin iLink bot token is missing. Scan the Weixin login QR code first.",
            "provider": "weixin"
        })
    );

    // Telegram testBot and inbound callback.
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "tg-1",
                    "provider": "telegram",
                    "name": "TG Bot",
                    "enabled": true,
                    "providerUserId": "77",
                    "allowedWorkspaces": ["*"]
                },
                "credentialValue": "tg-token-1"
            })]),
        )
        .await
        .unwrap();
    let tg_tested = to_json(
        &channel
            .call("testBot", args(vec![json!("tg-1")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        tg_tested,
        json!({
            "ok": true,
            "message": "Telegram bot is reachable.",
            "provider": "telegram"
        })
    );
    let tg_payload = json!({
        "botId": "tg-1",
        "update": {
            "update_id": 1,
            "message": {
                "message_id": 10,
                "from": { "id": 77, "username": "tguser", "first_name": "TG" },
                "chat": { "id": 77, "type": "private" },
                "text": "/help"
            }
        }
    });
    let response = to_json(
        &channel
            .call(
                "handleProviderCallbackResponse",
                args(vec![json!("telegram"), tg_payload]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(response.get("ok"), Some(&json!(true)));
    assert_eq!(
        response
            .get("replies")
            .and_then(Json::as_array)
            .map(Vec::len),
        Some(1)
    );
}

fn feishu_protocol_state() -> Json {
    let template_parts = json!([{
        "type": "channelMention",
        "refId": "m0",
        "targetId": "ou_1",
        "idType": "open_id",
        "channel": "feishu",
        "entityType": "unknown",
        "name": "Alice"
    }]);
    json!({
        "version": 3,
        "bots": {
            "[\"feishu-1\",\"oc_group\"]": {
                "botId": "feishu-1",
                "workspacePath": "C:/work/demo",
                "workspaceIdentity": "ws-1",
                "mode": "draft",
                "activeTaskId": null,
                "group": {
                    "chatId": "oc_group",
                    "enabled": true,
                    "ownerId": "ou_owner",
                    "authorizationId": "auth-1",
                    "name": "Group Chat",
                    "historyEnabled": true,
                    "taskIds": [],
                    "inputs": {},
                    "deliveries": {}
                }
            },
            "[\"feishu-1\",\"oc_group\",\"th-1\"]": {
                "botId": "feishu-1",
                "workspacePath": "C:/work/demo",
                "workspaceIdentity": "ws-1",
                "activeTaskId": "task-1",
                "mode": "running",
                "updatedAt": 1,
                "draftOptions": { "provider": "glm", "mode": "default" },
                "group": {
                    "chatId": "oc_group",
                    "threadId": "th-1",
                    "rootMessageId": "om_root",
                    "topicActive": true,
                    "enabled": true,
                    "ownerId": "ou_owner",
                    "authorizationId": "auth-1",
                    "chatMode": "topic",
                    "historyEnabled": true,
                    "taskIds": ["task-1"],
                    "taskWorkspaces": {},
                    "deliveries": {
                        "unknown-delivery": {
                            "id": "unknown-delivery",
                            "taskId": "task-1",
                            "text": "Maybe delivered",
                            "status": "unknown",
                            "updatedAt": 1
                        },
                        "failed-delivery": {
                            "id": "failed-delivery",
                            "taskId": "task-1",
                            "text": "Retry me",
                            "status": "failed",
                            "lastError": "boom",
                            "updatedAt": 1
                        }
                    },
                    "inputs": {
                        "input-1": {
                            "taskId": "task-1",
                            "admission": "accepted",
                            "progress": { "status": "running" },
                            "source": {
                                "appId": "cli_app",
                                "botId": "feishu-1",
                                "provider": "feishu",
                                "chatId": "oc_group",
                                "threadId": "th-1",
                                "authorizationId": "auth-1",
                                "messageId": "om_anchor",
                                "contentParts": template_parts,
                                "messages": [
                                    { "id": "om_anchor", "contentParts": template_parts }
                                ],
                                "topicContext": {
                                    "hasGap": false,
                                    "messages": [
                                        {
                                            "id": "om_res",
                                            "chatId": "oc_group",
                                            "threadId": "th-1",
                                            "kind": "file",
                                            "deleted": false
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

#[tokio::test]
async fn bots_reply_to_channel_is_idempotent_and_reconciles_group_results() {
    let tmp = TempDir::new("bots-reply");
    let send_counter = Arc::new(AtomicUsize::new(0));
    let counter_for_server = Arc::clone(&send_counter);
    let server =
        MockServer::start(
            move |request| match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/open-apis/auth/v3/tenant_access_token/internal") => MockResponse::json(
                    200,
                    json!({ "code": 0, "tenant_access_token": "tenant-token", "expire": 7200 }),
                ),
                ("GET", "/open-apis/application/v6/applications/cli_app") => MockResponse::json(
                    200,
                    json!({ "code": 0, "data": { "app": { "app_name": "Feishu Bot" } } }),
                ),
                ("POST", "/open-apis/im/v1/messages/om_anchor/reply")
                | ("POST", "/open-apis/im/v1/messages/om_root/reply") => {
                    assert_eq!(request.header("authorization"), Some("Bearer tenant-token"));
                    let body = request.body_json();
                    assert_eq!(body.get("msg_type"), Some(&json!("interactive")));
                    assert_eq!(body.get("reply_in_thread"), Some(&json!(true)));
                    let content = body.get("content").and_then(Json::as_str).unwrap();
                    let uuid = body.get("uuid").and_then(Json::as_str).expect("uuid");
                    assert!(uuid.ends_with("-0"));
                    let id = counter_for_server.fetch_add(1, Ordering::SeqCst) + 1;
                    let message_id = format!("om_reply_{id}");
                    let matched = content.contains("Retry me")
                        || content.contains("Hello @Alice!")
                        || content.contains("@Alicia");
                    assert!(matched, "{content}");
                    MockResponse::json(
                        200,
                        json!({ "code": 0, "data": { "message_id": message_id } }),
                    )
                }
                ("GET", "/open-apis/im/v1/chats/oc_group/members") => MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "items": [
                                { "member_id": "ou_1", "name": "Alice" },
                                { "member_id": "ou_2", "name": "Bob" },
                                { "member_id": "ou_3", "name": "Alicia" }
                            ],
                            "has_more": false
                        }
                    }),
                ),
                _ => MockResponse::json(404, json!({ "error": "unexpected" })),
            },
        )
        .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(creds.clone() as Arc<dyn witcode_oauth::CredentialAccess>)
            .endpoints(endpoints_for(&server)),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "feishu-1",
                    "provider": "feishu",
                    "name": "Feishu Bot",
                    "enabled": true,
                    "feishuAppId": "cli_app",
                    "providerUserId": "ou_owner",
                    "allowedWorkspaces": ["*"]
                },
                "credentialValue": "cli-secret"
            })]),
        )
        .await
        .unwrap();
    service
        .repository()
        .write_state(&feishu_protocol_state())
        .unwrap();

    let reply_request = json!({
        "taskId": "task-1",
        "inputId": "input-1",
        "toolCallId": "tool-1",
        "workspacePath": "C:/work/demo",
        "workspaceIdentity": "ws-1",
        "authorizationId": "auth-1",
        "parts": [
            { "type": "text", "text": "Hello " },
            { "type": "mention", "refId": "m0" },
            { "type": "text", "text": "!" }
        ]
    });
    let receipt = to_json(
        &channel
            .call("replyToChannel", args(vec![reply_request.clone()]))
            .await
            .unwrap(),
    );
    assert_eq!(receipt.get("status"), Some(&json!("sent")));
    let delivery_id = receipt
        .get("deliveryId")
        .and_then(Json::as_str)
        .expect("deliveryId")
        .to_owned();
    assert_eq!(delivery_id.len(), 64);
    assert_eq!(receipt.get("providerMessageId"), Some(&json!("om_reply_1")));
    let reply_requests =
        server.requests_matching("POST", "/open-apis/im/v1/messages/om_anchor/reply");
    assert_eq!(reply_requests.len(), 1);
    let first_body = reply_requests[0].body_json();
    let uuid = first_body.get("uuid").and_then(Json::as_str).unwrap();
    assert_eq!(uuid, format!("{}-0", &delivery_id[..40]));

    // Replaying the same request returns the saved receipt without resending.
    let replay = to_json(
        &channel
            .call("replyToChannel", args(vec![reply_request.clone()]))
            .await
            .unwrap(),
    );
    assert_eq!(replay, receipt);
    assert_eq!(
        server
            .requests_matching("POST", "/open-apis/im/v1/messages/om_anchor/reply")
            .len(),
        1
    );

    // Same idempotency key with different content conflicts.
    let mut conflicting = reply_request.clone();
    conflicting["parts"] = json!([{ "type": "text", "text": "Different text" }]);
    let error = channel
        .call("replyToChannel", args(vec![conflicting]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Channel reply idempotency conflict");

    // Validation errors.
    let error = channel
        .call("replyToChannel", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Channel reply taskId is required");
    let mut empty_parts = reply_request.clone();
    empty_parts["toolCallId"] = json!("tool-empty-parts");
    empty_parts["parts"] = json!([]);
    let error = channel
        .call("replyToChannel", args(vec![empty_parts]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Channel reply must contain 1–50 content parts"
    );

    // reconcileGroupResult flips an unknown delivery to sent when received.
    let reconciled = to_json(
        &channel
            .call(
                "reconcileGroupResult",
                args(vec![json!({
                    "botId": "feishu-1",
                    "chatId": "oc_group",
                    "threadId": "th-1",
                    "deliveryId": "unknown-delivery",
                    "received": true
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(reconciled.get("status"), Some(&json!("sent")));
    assert!(reconciled.get("lastError").is_none());
    let error = channel
        .call(
            "reconcileGroupResult",
            args(vec![json!({
                "botId": "feishu-1",
                "chatId": "oc_group",
                "threadId": "th-1",
                "deliveryId": "unknown-delivery",
                "received": true
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Saved group result cannot be reconciled in the current state"
    );

    // resendGroupResult retries a failed delivery through the provider.
    let resent = to_json(
        &channel
            .call(
                "resendGroupResult",
                args(vec![json!({
                    "botId": "feishu-1",
                    "chatId": "oc_group",
                    "threadId": "th-1",
                    "deliveryId": "failed-delivery"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(resent.get("status"), Some(&json!("sent")));
    assert_eq!(resent.get("providerMessageId"), Some(&json!("om_reply_2")));
    assert!(resent.get("lastError").is_none());
    assert_eq!(
        server
            .requests_matching("POST", "/open-apis/im/v1/messages/om_anchor/reply")
            .len(),
        1
    );
    assert_eq!(
        server
            .requests_matching("POST", "/open-apis/im/v1/messages/om_root/reply")
            .len(),
        1
    );
    let error = channel
        .call(
            "resendGroupResult",
            args(vec![json!({
                "botId": "feishu-1",
                "chatId": "oc_group",
                "threadId": "th-1",
                "deliveryId": "missing-delivery"
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Saved group result unavailable");

    // mentionName returns structured clarification without part indexes.
    let mention_request = |tool_call_id: &str, parts: Json| {
        json!({
            "taskId": "task-1",
            "inputId": "input-1",
            "toolCallId": tool_call_id,
            "workspacePath": "C:/work/demo",
            "workspaceIdentity": "ws-1",
            "authorizationId": "auth-1",
            "parts": parts
        })
    };
    let ambiguous = to_json(
        &channel
            .call(
                "replyToChannel",
                args(vec![mention_request(
                    "tool-mention-1",
                    json!([{ "type": "mentionName", "name": "li" }]),
                )]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(ambiguous.get("status"), Some(&json!("needs_clarification")));
    let unresolved = ambiguous
        .get("unresolved")
        .and_then(Json::as_array)
        .expect("unresolved");
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].get("name"), Some(&json!("li")));
    assert_eq!(unresolved[0].get("reason"), Some(&json!("ambiguous")));
    assert_eq!(unresolved[0].get("truncated"), Some(&json!(false)));
    assert!(unresolved[0].get("partIndex").is_none());
    let candidates = unresolved[0]
        .get("candidates")
        .and_then(Json::as_array)
        .expect("candidates");
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].get("name"), Some(&json!("Alice")));
    assert_eq!(candidates[0].get("kind"), Some(&json!("user")));
    assert_eq!(
        candidates[0].get("label"),
        Some(&json!("Alice (user, …ou_1)"))
    );
    assert!(candidates[0]
        .get("ref")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .starts_with("name:"));
    assert_eq!(candidates[1].get("name"), Some(&json!("Alicia")));
    assert_eq!(
        candidates[1].get("label"),
        Some(&json!("Alicia (user, …ou_3)"))
    );
    let chosen_ref = candidates[1]
        .get("ref")
        .and_then(Json::as_str)
        .unwrap()
        .to_owned();

    // A candidateRef from the clarification resolves to a channelMention part.
    let resolved_reply = to_json(
        &channel
            .call(
                "replyToChannel",
                args(vec![mention_request(
                    "tool-mention-2",
                    json!([{
                        "type": "mentionName",
                        "name": "li",
                        "candidateRef": chosen_ref
                    }]),
                )]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(resolved_reply.get("status"), Some(&json!("sent")));
    assert_eq!(
        resolved_reply.get("providerMessageId"),
        Some(&json!("om_reply_3"))
    );
    let resolved_delivery_id = resolved_reply
        .get("deliveryId")
        .and_then(Json::as_str)
        .expect("deliveryId")
        .to_owned();
    let state = service.repository().read_state().unwrap();
    let saved_delivery = state
        .pointer(&format!(
            "/bots/[\"feishu-1\",\"oc_group\",\"th-1\"]/group/deliveries/{resolved_delivery_id}"
        ))
        .cloned()
        .expect("saved delivery");
    assert_eq!(
        saved_delivery.get("contentParts"),
        Some(&json!([{
            "type": "channelMention",
            "refId": chosen_ref,
            "name": "Alicia",
            "channel": "feishu",
            "targetId": "ou_3",
            "idType": "open_id",
            "entityType": "user"
        }]))
    );

    // Expired candidate refs and missing names produce the matching reasons.
    let expired = to_json(
        &channel
            .call(
                "replyToChannel",
                args(vec![mention_request(
                    "tool-mention-expired",
                    json!([{
                        "type": "mentionName",
                        "name": "li",
                        "candidateRef": "name:expired"
                    }]),
                )]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        expired.pointer("/unresolved/0/reason"),
        Some(&json!("selection_expired"))
    );
    let missing = to_json(
        &channel
            .call(
                "replyToChannel",
                args(vec![mention_request(
                    "tool-mention-missing",
                    json!([{ "type": "mentionName", "name": "zzz" }]),
                )]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        missing.pointer("/unresolved/0/reason"),
        Some(&json!("not_found"))
    );
    assert_eq!(
        missing.pointer("/unresolved/0/candidates"),
        Some(&json!([]))
    );
    assert_eq!(
        missing.pointer("/unresolved/0/truncated"),
        Some(&json!(false))
    );
}

#[tokio::test]
async fn bots_topic_details_topic_resource_validation_and_read() {
    let tmp = TempDir::new("bots-topic");
    let server = MockServer::start(|request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/open-apis/auth/v3/tenant_access_token/internal") => {
                MockResponse::json(
                    200,
                    json!({ "code": 0, "tenant_access_token": "tenant-token", "expire": 7200 }),
                )
            }
            ("GET", "/open-apis/application/v6/applications/cli_app") => {
                MockResponse::json(
                    200,
                    json!({ "code": 0, "data": { "app": { "app_name": "Feishu Bot" } } }),
                )
            }
            ("GET", "/open-apis/im/v1/messages/om_res") => {
                assert_eq!(request.header("authorization"), Some("Bearer tenant-token"));
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "items": [{
                                "message_id": "om_res",
                                "chat_id": "oc_group",
                                "thread_id": "th-1",
                                "deleted": false,
                                "msg_type": "file",
                                "body": {
                                    "content": "{\"file_key\":\"file_v2_abc\",\"file_name\":\"report.txt\",\"mime_type\":\"text/plain\"}"
                                }
                            }]
                        }
                    }),
                )
            }
            ("GET", "/open-apis/im/v1/messages/om_res/resources/file_v2_abc") => {
                assert_eq!(request.header("authorization"), Some("Bearer tenant-token"));
                assert_eq!(request.query_value("type").as_deref(), Some("file"));
                MockResponse::bytes(200, b"hello resource".to_vec())
                    .with_header("Content-Type", "text/plain")
            }
            _ => MockResponse::json(404, json!({ "error": "unexpected" })),
        }
    })
    .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(creds.clone() as Arc<dyn witcode_oauth::CredentialAccess>)
            .endpoints(endpoints_for(&server)),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "feishu-1",
                    "provider": "feishu",
                    "name": "Feishu Bot",
                    "enabled": true,
                    "feishuAppId": "cli_app",
                    "providerUserId": "ou_owner",
                    "allowedWorkspaces": ["*"]
                },
                "credentialValue": "cli-secret"
            })]),
        )
        .await
        .unwrap();
    service
        .repository()
        .write_state(&feishu_protocol_state())
        .unwrap();

    let details = to_json(
        &channel
            .call(
                "getTopicDetails",
                args(vec![json!({
                    "botId": "feishu-1",
                    "chatId": "oc_group",
                    "threadId": "th-1",
                    "taskId": "task-1",
                    "workspacePath": "C:/work/demo",
                    "workspaceIdentity": "ws-1"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        details,
        json!({
            "messageCount": 1,
            "hasGap": false,
            "historyEnabled": true,
            "summaries": []
        })
    );
    let error = channel
        .call(
            "getTopicDetails",
            args(vec![json!({
                "botId": "feishu-1",
                "chatId": "oc_group",
                "threadId": "th-1",
                "taskId": "task-unknown",
                "workspacePath": "C:/work/demo",
                "workspaceIdentity": "ws-1"
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Topic task scope mismatch");

    let resource_request = json!({
        "taskId": "task-1",
        "inputId": "input-1",
        "botId": "feishu-1",
        "chatId": "oc_group",
        "workspacePath": "C:/work/demo",
        "workspaceIdentity": "ws-1",
        "authorizationId": "auth-1",
        "messageId": "om_res"
    });
    let requests_before_validate = server.request_count();
    assert!(matches!(
        channel
            .call(
                "validateTopicResource",
                args(vec![resource_request.clone()])
            )
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    assert_eq!(server.request_count(), requests_before_validate);

    let mut read_request = resource_request.clone();
    read_request["resourceIndex"] = json!(0);
    let resource = to_json(
        &channel
            .call("readTopicResource", args(vec![read_request.clone()]))
            .await
            .unwrap(),
    );
    assert_eq!(
        resource,
        json!({
            "kind": "file",
            "filename": "report.txt",
            "mimeType": "text/plain",
            "sizeBytes": 14,
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(b"hello resource")
        })
    );
    let message_reads = server.requests_matching("GET", "/open-apis/im/v1/messages/om_res");
    assert_eq!(message_reads.len(), 1);
    let downloads = server.requests_matching(
        "GET",
        "/open-apis/im/v1/messages/om_res/resources/file_v2_abc",
    );
    assert_eq!(downloads.len(), 1);

    let mut bad_index = read_request;
    bad_index["resourceIndex"] = json!(5);
    let error = channel
        .call("readTopicResource", args(vec![bad_index]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Topic resource index unavailable");

    let mut wrong_message = resource_request.clone();
    wrong_message["messageId"] = json!("om_other");
    let error = channel
        .call("validateTopicResource", args(vec![wrong_message]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Topic resource is not in this task's admitted archive"
    );
    let mut missing_auth = resource_request;
    missing_auth
        .as_object_mut()
        .unwrap()
        .remove("authorizationId");
    let error = channel
        .call("validateTopicResource", args(vec![missing_auth]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Topic resource authorization unavailable"
    );

    // retryTopicPreparation reaches the explicit non-retryable error.
    let error = channel
        .call(
            "retryTopicPreparation",
            args(vec![json!({
                "botId": "feishu-1",
                "chatId": "oc_group",
                "threadId": "th-1",
                "taskId": "task-1",
                "messageId": "om_res",
                "workspacePath": "C:/work/demo",
                "workspaceIdentity": "ws-1"
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Topic preparation is no longer retryable"
    );
}
