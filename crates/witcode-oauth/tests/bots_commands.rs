mod support;

use std::sync::{Arc, Mutex};

use serde_json::{json, Value as Json};
use support::*;
use witcode_oauth::bots::{
    BotEndpoints, BotPromptHandler, BotWorkspaceRefsProvider, BotsService, BotsServiceOptions,
};
use witcode_oauth::{
    register_bots_channel, MemoryCredentialAccess, ServiceResult, BOTS_CHANNEL_NAME,
};
use witcode_rpc::BoxFuture;

struct StaticWorkspaceRefs;

impl BotWorkspaceRefsProvider for StaticWorkspaceRefs {
    fn list_workspace_refs(&self) -> ServiceResult<Vec<Json>> {
        Ok(vec![
            json!({
                "id": "ws-1",
                "label": "Demo",
                "workspacePath": "C:/work/demo",
                "rootPaths": ["C:/work/demo"],
                "projectId": "p1",
                "hostId": "local"
            }),
            json!({
                "id": "ws-2",
                "label": "Workspace B",
                "workspacePath": "C:/work/b",
                "rootPaths": ["C:/work/b"],
                "projectId": "p2",
                "hostId": "local"
            }),
        ])
    }
}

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
async fn bots_feishu_and_weixin_registration_flows_use_http() {
    let tmp = TempDir::new("bots-registration");
    let clock = TestClock::new(1_800_000_000_000);
    let server = MockServer::start(|request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/oauth/v1/app/registration") => {
                assert_eq!(
                    request.header("content-type"),
                    Some("application/x-www-form-urlencoded")
                );
                let body = request.body_text();
                if body.contains("action=init") {
                    MockResponse::json(200, json!({ "supported_auth_methods": ["client_secret"] }))
                } else if body.contains("action=begin") {
                    let host = request.header("host").unwrap_or("127.0.0.1");
                    MockResponse::json(
                        200,
                        json!({
                            "device_code": "dev-1",
                            "verification_uri_complete": format!("http://{host}/verify?code=XYZ"),
                            "user_code": "ABCD",
                            "interval": 5,
                            "expire_in": 600
                        }),
                    )
                } else if body.contains("action=poll") {
                    assert!(body.contains("device_code=dev-1"));
                    MockResponse::json(
                        200,
                        json!({
                            "client_id": "cli_app_1",
                            "client_secret": "cli_secret_1",
                            "user_info": { "tenant_brand": "feishu", "open_id": "ou_bot_owner" },
                            "app_name": "My App"
                        }),
                    )
                } else {
                    MockResponse::json(400, json!({ "error": "bad action" }))
                }
            }
            ("GET", "/ilink/bot/get_bot_qrcode") => {
                assert_eq!(request.query_value("bot_type").as_deref(), Some("3"));
                assert_eq!(request.header("ilink-app-clientversion"), Some("1"));
                MockResponse::json(
                    200,
                    json!({
                        "ret": 0,
                        "qrcode": "qr-token-1",
                        "qrcode_img_content": "https://weixin.example/qr.png",
                        "expires_in": 120
                    }),
                )
            }
            ("GET", "/ilink/bot/get_qrcode_status") => {
                assert_eq!(request.query_value("qrcode").as_deref(), Some("qr-token-1"));
                MockResponse::json(
                    200,
                    json!({
                        "ret": 0,
                        "status": "confirmed",
                        "bot_token": "wx-bot-token-1",
                        "ilink_bot_id": "wx-bot-1"
                    }),
                )
            }
            _ => MockResponse::json(404, json!({ "error": "unexpected" })),
        }
    })
    .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(creds.clone() as Arc<dyn witcode_oauth::CredentialAccess>)
            .endpoints(endpoints_for(&server))
            .clock(clock.clone()),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);

    let begun = to_json(
        &channel
            .call(
                "beginFeishuRegistration",
                args(vec![json!({ "domain": "feishu" })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(begun.get("deviceCode"), Some(&json!("dev-1")));
    assert_eq!(begun.get("userCode"), Some(&json!("ABCD")));
    assert_eq!(begun.get("interval"), Some(&json!(5)));
    assert_eq!(
        begun.get("expiresAt").and_then(Json::as_f64),
        Some(1_800_000_600_000.0)
    );
    assert_eq!(begun.get("domain"), Some(&json!("feishu")));
    assert_eq!(begun.get("pollDomain"), Some(&json!("feishu")));
    let qr_url = begun.get("qrUrl").and_then(Json::as_str).expect("qrUrl");
    assert!(qr_url.contains("code=XYZ"));
    assert!(qr_url.contains("from=sdk"));
    assert!(qr_url.contains("source=node-sdk%2Fzcode"));
    assert!(qr_url.contains("tp=sdk"));

    let polled = to_json(
        &channel
            .call(
                "pollFeishuRegistration",
                args(vec![json!({
                    "deviceCode": "dev-1",
                    "domain": "feishu",
                    "pollDomain": "feishu"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        polled,
        json!({
            "status": "success",
            "appId": "cli_app_1",
            "appSecret": "cli_secret_1",
            "domain": "feishu",
            "appName": "My App",
            "openId": "ou_bot_owner"
        })
    );
    let error = channel
        .call("pollFeishuRegistration", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "deviceCode is required");

    let registration_requests = server.requests_matching("POST", "/oauth/v1/app/registration");
    assert_eq!(registration_requests.len(), 3);
    assert!(registration_requests[0].body_text().contains("action=init"));
    assert!(registration_requests[1]
        .body_text()
        .contains("action=begin"));
    assert!(registration_requests[1]
        .body_text()
        .contains("archetype=PersonalAgent"));
    assert!(registration_requests[2].body_text().contains("action=poll"));

    let weixin_begun = to_json(
        &channel
            .call("beginWeixinRegistration", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(weixin_begun.get("qrCode"), Some(&json!("qr-token-1")));
    assert_eq!(
        weixin_begun.get("qrUrl"),
        Some(&json!("https://weixin.example/qr.png"))
    );
    assert_eq!(weixin_begun.get("interval"), Some(&json!(3)));
    assert_eq!(
        weixin_begun.get("expiresAt").and_then(Json::as_f64),
        Some(1_800_000_120_000.0)
    );
    let weixin_polled = to_json(
        &channel
            .call(
                "pollWeixinRegistration",
                args(vec![json!({ "qrCode": "qr-token-1" })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        weixin_polled,
        json!({
            "status": "success",
            "botToken": "wx-bot-token-1",
            "botId": "wx-bot-1"
        })
    );
    let error = channel
        .call("pollWeixinRegistration", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "qrCode is required");

    // Feishu registration fails explicitly when the environment has no
    // client_secret auth method.
    let no_secret_server = MockServer::start(|_request| {
        MockResponse::json(200, json!({ "supported_auth_methods": ["qr_code"] }))
    })
    .await;
    let no_secret_service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(
                Arc::new(MemoryCredentialAccess::new()) as Arc<dyn witcode_oauth::CredentialAccess>
            )
            .endpoints(endpoints_for(&no_secret_server)),
    ));
    let no_secret_harness = Harness::new().await;
    register_bots_channel(&no_secret_harness.server, Arc::clone(&no_secret_service));
    let no_secret_channel = no_secret_harness.client.get_channel(BOTS_CHANNEL_NAME);
    let error = no_secret_channel
        .call("beginFeishuRegistration", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Current Feishu environment does not support client_secret registration."
    );
}

#[tokio::test]
async fn bots_inbound_bind_help_status_workspace_and_free_message_flow() {
    let tmp = TempDir::new("bots-commands");
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(creds.clone() as Arc<dyn witcode_oauth::CredentialAccess>)
            .workspace_refs_provider(Arc::new(StaticWorkspaceRefs)),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);

    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "hook-1",
                    "provider": "webhook",
                    "name": "Hook",
                    "enabled": true,
                    "allowedWorkspaces": ["*"]
                },
                "webhookSecretValue": "hook-secret"
            })]),
        )
        .await
        .unwrap();
    let bind = to_json(
        &channel
            .call("createBindCode", args(vec![json!({ "botId": "hook-1" })]))
            .await
            .unwrap(),
    );
    let code = bind
        .get("code")
        .and_then(Json::as_str)
        .expect("bind code")
        .to_owned();
    assert_eq!(code.len(), 6);
    assert!(code.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert!(bind.get("expiresAt").and_then(Json::as_f64).is_some());
    let error = channel
        .call("createBindCode", args(vec![json!({ "botId": "missing" })]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Bot not found: missing");
    let error = channel
        .call("createBindCode", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Bot id is required.");

    let inbound = |text: String| {
        let channel = channel.clone();
        async move {
            let messages = to_json(
                &channel
                    .call(
                        "handleInboundMessage",
                        args(vec![json!({
                            "botId": "hook-1",
                            "text": text,
                            "actor": {
                                "provider": "webhook",
                                "botId": "hook-1",
                                "providerUserId": "user-42",
                                "displayName": "Alice",
                                "chatType": "private"
                            }
                        })]),
                    )
                    .await
                    .unwrap(),
            );
            messages.as_array().expect("reply array").clone()
        }
    };

    // /help works before binding and includes the help commands.
    let replies = inbound("/help".to_owned()).await;
    assert_eq!(replies.len(), 1);
    let text = replies[0].get("text").and_then(Json::as_str).unwrap();
    assert!(text.contains("WitCode 机器人命令："));
    assert!(text.contains("**/bind <code>** — 绑定当前聊天"));
    assert_eq!(replies[0].get("botId"), Some(&json!("hook-1")));
    assert_eq!(replies[0].get("provider"), Some(&json!("webhook")));
    assert_eq!(replies[0].get("providerUserId"), Some(&json!("user-42")));

    // /status before binding tells the user to bind.
    let replies = inbound("/status".to_owned()).await;
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("当前 bot 未绑定。请先在 WitCode UI 生成绑定码，然后发送 **/bind <code>**。")
    );

    // Wrong bind code.
    let replies = inbound("/bind ZZZZZZ".to_owned()).await;
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("绑定码无效或已过期，请在 WitCode UI 重新生成。")
    );

    // Correct bind code links the private chat user to the bot.
    let replies = inbound(format!("/bind {code}"));
    let replies = replies.await;
    let bind_text = replies[0].get("text").and_then(Json::as_str).unwrap();
    assert!(bind_text.starts_with("绑定成功。"));
    assert!(bind_text.contains("WitCode 机器人命令："));
    let bots = to_json(&channel.call("listBots", args(vec![])).await.unwrap());
    assert_eq!(bots.pointer("/0/providerUserId"), Some(&json!("user-42")));
    assert_eq!(bots.pointer("/0/displayName"), Some(&json!("Alice")));

    // Reusing the consumed bind code fails.
    let replies = inbound(format!("/bind {code}")).await;
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("绑定码无效或已过期，请在 WitCode UI 重新生成。")
    );

    // /status now shows the selected workspace and draft state.
    let replies = inbound("/status".to_owned()).await;
    let status_text = replies[0].get("text").and_then(Json::as_str).unwrap();
    assert!(status_text.contains("工作区: Demo"), "{status_text}");
    assert!(status_text.contains("模型: -"), "{status_text}");
    assert!(status_text.contains("状态: 草稿"), "{status_text}");
    assert_eq!(replies[0].get("locale"), Some(&json!("zh-CN")));

    // /workspace returns a structured selection prompt.
    let replies = inbound("/workspace".to_owned()).await;
    let selection_reply = &replies[0];
    assert_eq!(
        selection_reply.get("text").and_then(Json::as_str),
        Some("当前 workspace Demo\n选择 workspace")
    );
    let selection = selection_reply.get("selection").expect("selection");
    assert_eq!(selection.get("action"), Some(&json!("workspace.set")));
    assert_eq!(selection.get("currentId"), Some(&json!("ws-1")));
    let options = selection
        .get("options")
        .and_then(Json::as_array)
        .expect("options");
    assert_eq!(options.len(), 2);
    assert_eq!(options[0].get("id"), Some(&json!("ws-1")));
    assert_eq!(options[0].get("isCurrent"), Some(&json!(true)));
    assert_eq!(options[1].get("id"), Some(&json!("ws-2")));
    assert_eq!(options[1].get("isCurrent"), Some(&json!(false)));

    // /workspace ws-2 switches workspace and returns the status reply.
    let replies = inbound("/workspace ws-2".to_owned()).await;
    let switched = replies[0].get("text").and_then(Json::as_str).unwrap();
    assert!(switched.contains("工作区: Workspace B"), "{switched}");

    // /workspace with an unknown value reports workspaceMissing.
    let replies = inbound("/workspace nope".to_owned()).await;
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("未找到可用 workspace。")
    );

    // /new resets to a draft task.
    let replies = inbound("/new".to_owned()).await;
    let new_text = replies[0].get("text").and_then(Json::as_str).unwrap();
    assert!(new_text.contains("工作区: Workspace B"), "{new_text}");
    assert!(new_text.contains("状态: 草稿"), "{new_text}");

    // Unsupported model/mode selection commands return explicit messages.
    let replies = inbound("/model".to_owned()).await;
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("未找到模型供应商。")
    );
    let replies = inbound("/mode".to_owned()).await;
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("机器人已锁定 **yolo** 运行模式，无法切换。")
    );

    // Free text without a host prompt handler must not pretend to succeed.
    let replies = inbound("please fix the bug".to_owned()).await;
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("WitCode Agent 任务服务当前不可用，无法执行这条消息。")
    );

    // State reflects the persisted private context and can be reset.
    let states = to_json(&channel.call("getBotStates", args(vec![])).await.unwrap());
    let state_list = states.as_array().expect("states");
    assert_eq!(state_list.len(), 1);
    assert_eq!(state_list[0].get("botId"), Some(&json!("hook-1")));
    assert_eq!(state_list[0].get("workspaceId"), Some(&json!("ws-2")));
    assert_eq!(state_list[0].get("mode"), Some(&json!("draft")));
    assert!(matches!(
        channel
            .call("resetBotState", args(vec![json!("hook-1")]))
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    assert_eq!(
        to_json(&channel.call("getBotStates", args(vec![])).await.unwrap()),
        json!([])
    );
}

struct RecordingPromptHandler {
    calls: Arc<Mutex<Vec<(Json, Json, Json)>>>,
}

impl BotPromptHandler for RecordingPromptHandler {
    fn handle_prompt<'a>(
        &'a self,
        bot: Json,
        message: Json,
        context: Json,
    ) -> BoxFuture<'a, ServiceResult<Vec<Json>>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((bot, message, context));
            Ok(vec![json!({ "text": "handled by host prompt handler" })])
        })
    }
}

#[tokio::test]
async fn bots_free_message_delegates_to_injected_prompt_handler() {
    let tmp = TempDir::new("bots-prompt");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(test_paths(tmp.path()))
            .credentials(
                Arc::new(MemoryCredentialAccess::new()) as Arc<dyn witcode_oauth::CredentialAccess>
            )
            .workspace_refs_provider(Arc::new(StaticWorkspaceRefs))
            .prompt_handler(Arc::new(RecordingPromptHandler {
                calls: Arc::clone(&calls),
            })),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "hook-1",
                    "provider": "webhook",
                    "name": "Hook",
                    "enabled": true,
                    "providerUserId": "user-42",
                    "allowedWorkspaces": ["*"]
                }
            })]),
        )
        .await
        .unwrap();
    let messages = to_json(
        &channel
            .call(
                "handleInboundMessage",
                args(vec![json!({
                    "botId": "hook-1",
                    "text": "please fix the bug",
                    "actor": {
                        "provider": "webhook",
                        "botId": "hook-1",
                        "providerUserId": "user-42",
                        "chatType": "private"
                    }
                })]),
            )
            .await
            .unwrap(),
    );
    let replies = messages.as_array().expect("replies");
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].get("text").and_then(Json::as_str),
        Some("handled by host prompt handler")
    );
    assert_eq!(replies[0].get("botId"), Some(&json!("hook-1")));
    assert_eq!(replies[0].get("provider"), Some(&json!("webhook")));
    assert_eq!(replies[0].get("providerUserId"), Some(&json!("user-42")));
    let recorded = calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].1.get("text"),
        Some(&json!("please fix the bug"))
    );
    assert_eq!(recorded[0].2.get("workspaceId"), Some(&json!("ws-1")));
}

#[tokio::test]
async fn bots_feishu_group_activation_and_member_names_with_mock_http() {
    let tmp = TempDir::new("bots-group");
    let server = MockServer::start(|request| {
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
            ("GET", "/open-apis/im/v1/chats/oc_group") => {
                assert_eq!(request.header("authorization"), Some("Bearer tenant-token"));
                MockResponse::json(
                    200,
                    json!({ "code": 0, "data": { "name": "Group Chat", "chat_mode": "group" } }),
                )
            }
            ("GET", "/open-apis/im/v1/chats/oc_group/members") => {
                assert_eq!(request.header("authorization"), Some("Bearer tenant-token"));
                assert_eq!(
                    request.query_value("member_id_type").as_deref(),
                    Some("open_id")
                );
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "items": [
                                { "member_id": "ou_1", "name": "Alice" },
                                { "member_id": "ou_2", "name": "Bob" }
                            ],
                            "has_more": false
                        }
                    }),
                )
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
                    "credentialValue": "cli-secret"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(saved.get("name"), Some(&json!("Feishu Bot")));
    assert_eq!(
        saved.get("credentialRef").and_then(Json::as_str),
        Some("bot:feishu-1:credential")
    );
    assert!(!saved.to_string().contains("cli-secret"));
    assert_eq!(
        creds
            .snapshot()
            .get("bot:feishu-1:credential")
            .map(String::as_str),
        Some("cli-secret")
    );

    let error = channel
        .call(
            "setGroupEnabled",
            args(vec![
                json!({ "botId": "missing", "chatId": "oc_group", "enabled": true }),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Bot owner unavailable");
    assert!(matches!(
        channel
            .call(
                "setGroupEnabled",
                args(vec![json!({
                    "botId": "feishu-1",
                    "chatId": "oc_group",
                    "enabled": true
                })]),
            )
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));

    let states = to_json(&channel.call("getBotStates", args(vec![])).await.unwrap());
    let group_state = states
        .as_array()
        .unwrap()
        .iter()
        .find(|state| state.pointer("/group/chatId") == Some(&json!("oc_group")))
        .expect("group context");
    assert_eq!(group_state.pointer("/group/enabled"), Some(&json!(true)));
    assert_eq!(
        group_state.pointer("/group/ownerId"),
        Some(&json!("ou_owner"))
    );
    assert_eq!(
        group_state.pointer("/group/name"),
        Some(&json!("Group Chat"))
    );
    assert_eq!(
        group_state.pointer("/group/chatMode"),
        Some(&json!("group"))
    );
    assert!(group_state
        .pointer("/group/authorizationId")
        .and_then(Json::as_str)
        .map(|value| !value.is_empty())
        .unwrap_or(false));
    assert_eq!(group_state.pointer("/group/taskIds"), Some(&json!([])));

    let names = to_json(
        &channel
            .call(
                "getGroupMemberNames",
                args(vec![json!({ "botId": "feishu-1", "chatId": "oc_group" })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(names, json!({ "ou_1": "Alice", "ou_2": "Bob" }));

    // Unknown group authorization fails explicitly.
    let error = channel
        .call(
            "getGroupMemberNames",
            args(vec![json!({ "botId": "feishu-1", "chatId": "oc_other" })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Group member names are unavailable for this group"
    );
}
