mod support;

use std::sync::{Arc, Mutex};

use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};
use support::*;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use witcode_oauth::bots::{
    BotEndpoints, BotWorkspaceRefsProvider, BotsChannel, BotsService, BotsServiceOptions,
};
use witcode_oauth::{
    register_bots_channel, MemoryCredentialAccess, ServiceResult, BOTS_CHANNEL_NAME,
};

#[derive(Clone, Default)]
struct LogCollector {
    entries: Arc<Mutex<Vec<String>>>,
}

struct FieldRecorder {
    parts: Vec<String>,
}

impl Visit for FieldRecorder {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.parts.push(format!("{}={:?}", field.name(), value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.parts.push(format!("{}={}", field.name(), value));
    }
}

impl Subscriber for LogCollector {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut recorder = FieldRecorder { parts: Vec::new() };
        event.record(&mut recorder);
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(format!(
                "{} {}",
                event.metadata().level(),
                recorder.parts.join(" ")
            ));
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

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
        weixin_ilink_base_url: base,
        telegram_api_base_url: server.base_url().to_owned(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[tokio::test]
async fn bots_config_crud_secrets_validation_and_channel_errors() {
    let tmp = TempDir::new("bots-config");
    let collector = LogCollector::default();
    let _guard = tracing::subscriber::set_default(collector.clone());
    let server = MockServer::start(|request| {
        if request.path == "/hook" && request.method == "POST" {
            MockResponse::json(200, json!({ "ok": true }))
        } else {
            MockResponse::json(404, json!({ "error": "unexpected" }))
        }
    })
    .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let paths = test_paths(tmp.path());
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(paths.clone())
            .credentials(Arc::clone(&creds) as Arc<dyn witcode_oauth::CredentialAccess>)
            .endpoints(endpoints_for(&server))
            .workspace_refs_provider(Arc::new(StaticWorkspaceRefs)),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);

    // Defaults.
    assert_eq!(
        to_json(&channel.call("getConfig", args(vec![])).await.unwrap()),
        json!({ "version": 3, "bots": [] })
    );
    assert_eq!(
        to_json(&channel.call("listBots", args(vec![])).await.unwrap()),
        json!([])
    );
    assert_eq!(
        to_json(&channel.call("getBotStates", args(vec![])).await.unwrap()),
        json!([])
    );
    assert_eq!(
        to_json(&channel.call("getStatus", args(vec![])).await.unwrap()),
        json!({
            "botsCount": 0,
            "enabledBotsCount": 0,
            "contextsCount": 0,
            "botRuntime": []
        })
    );
    assert_eq!(
        to_json(
            &channel
                .call("getUserConfigOptions", args(vec![]))
                .await
                .unwrap()
        ),
        json!([])
    );
    assert_eq!(
        to_json(
            &channel
                .call("getStorageIssues", args(vec![]))
                .await
                .unwrap()
        ),
        json!([])
    );
    assert!(matches!(
        channel
            .call("syncAppRuntimePreferences", args(vec![json!({})]))
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    let refs = to_json(
        &channel
            .call("listWorkspaceRefs", args(vec![json!({})]))
            .await
            .unwrap(),
    );
    assert_eq!(
        refs,
        json!([
            {
                "id": "ws-1",
                "label": "Demo",
                "workspacePath": "C:/work/demo",
                "rootPaths": ["C:/work/demo"],
                "projectId": "p1",
                "hostId": "local"
            },
            {
                "id": "ws-2",
                "label": "Workspace B",
                "workspacePath": "C:/work/b",
                "rootPaths": ["C:/work/b"],
                "projectId": "p2",
                "hostId": "local"
            }
        ])
    );

    // Save a webhook bot with a secret; the secret is stored as a credential,
    // never returned and never persisted in plaintext config/state files.
    let webhook_secret = "whsec-config-test-123";
    let saved = to_json(
        &channel
            .call(
                "saveBot",
                args(vec![json!({
                    "bot": {
                        "id": "hook-1",
                        "provider": "webhook",
                        "name": "My Hook",
                        "enabled": true,
                        "webhookUrl": format!("{}/hook", server.base_url()),
                        "webhookAuthHeaderName": "x-custom-secret",
                        "providerUserId": "shared-user",
                        "allowedWorkspaces": ["*"]
                    },
                    "webhookSecretValue": webhook_secret
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(saved.get("id").and_then(Json::as_str), Some("hook-1"));
    assert_eq!(
        saved.get("webhookSecretRef").and_then(Json::as_str),
        Some("bot:hook-1:webhook-secret")
    );
    assert_eq!(
        saved.get("webhookUrl").and_then(Json::as_str),
        Some(format!("{}/hook", server.base_url()).as_str())
    );
    assert_eq!(
        saved.get("replyMode").and_then(Json::as_str),
        Some("assistant_changes")
    );
    assert!(!saved.to_string().contains(webhook_secret));
    assert_eq!(
        creds
            .snapshot()
            .get("bot:hook-1:webhook-secret")
            .map(String::as_str),
        Some(webhook_secret)
    );
    let config_file = paths.app_config_dir().join("bot-config.v3.json");
    let config_text = read_text(&config_file);
    assert!(!config_text.contains(webhook_secret));
    let config_json = read_json(&config_file);
    assert_eq!(config_json.get("version"), Some(&json!(3)));
    assert_eq!(config_json.pointer("/bots/0/id"), Some(&json!("hook-1")));
    let listed = to_json(&channel.call("listBots", args(vec![])).await.unwrap());
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    assert!(!listed.to_string().contains(webhook_secret));

    // Validation errors.
    let error = channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": { "provider": "webhook", "name": "No Id", "enabled": false }
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Bot id is required.");
    let error = channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "hook-2",
                    "provider": "webhook",
                    "name": "Duplicate User",
                    "enabled": true,
                    "providerUserId": "shared-user"
                }
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "An enabled bot with this provider user already exists."
    );
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "tg-1",
                    "provider": "telegram",
                    "name": "TG 1",
                    "enabled": true,
                    "credentialRef": "bot:shared:credential"
                }
            })]),
        )
        .await
        .unwrap();
    let error = channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "tg-2",
                    "provider": "telegram",
                    "name": "TG 2",
                    "enabled": true,
                    "credentialRef": "bot:shared:credential"
                }
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Enabled polling bots cannot share the same credential."
    );
    channel
        .call("deleteBot", args(vec![json!("tg-1")]))
        .await
        .unwrap();

    // saveBot with a credentialValue stores the secret securely and does not echo it.
    let cred_value = "cred-value-secret-456";
    let cred_bot = to_json(
        &channel
            .call(
                "saveBot",
                args(vec![json!({
                    "bot": {
                        "id": "cred-bot",
                        "provider": "webhook",
                        "name": "Cred Bot",
                        "enabled": false,
                        "webhookUrl": format!("{}/hook", server.base_url())
                    },
                    "credentialValue": cred_value,
                    "webhookSecretValue": "webhook-secret-789"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        cred_bot.get("credentialRef").and_then(Json::as_str),
        Some("bot:cred-bot:credential")
    );
    assert_eq!(
        cred_bot.get("webhookSecretRef").and_then(Json::as_str),
        Some("bot:cred-bot:webhook-secret")
    );
    assert!(!cred_bot.to_string().contains(cred_value));
    assert!(!cred_bot.to_string().contains("webhook-secret-789"));
    assert_eq!(
        creds
            .snapshot()
            .get("bot:cred-bot:credential")
            .map(String::as_str),
        Some(cred_value)
    );

    // testBot: webhook reachable, sends custom auth header.
    let test_result = to_json(
        &channel
            .call("testBot", args(vec![json!("hook-1")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        test_result,
        json!({
            "ok": true,
            "message": "Webhook outbound endpoint is reachable.",
            "provider": "webhook"
        })
    );
    let hook_requests = server.requests_matching("POST", "/hook");
    assert_eq!(hook_requests.len(), 1);
    assert_eq!(
        hook_requests[0].header("x-custom-secret"),
        Some(webhook_secret)
    );
    let hook_body = hook_requests[0].body_json();
    assert_eq!(hook_body.get("type"), Some(&json!("witcode.bot.test")));
    assert_eq!(hook_body.get("botId"), Some(&json!("hook-1")));
    assert_eq!(hook_body.get("provider"), Some(&json!("webhook")));

    let missing_result = to_json(
        &channel
            .call("testBot", args(vec![json!("missing-bot")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        missing_result,
        json!({ "ok": false, "message": "Bot not found." })
    );

    // Disabled webhook bot and reserved provider.
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "hook-off",
                    "provider": "webhook",
                    "name": "Hook Off",
                    "enabled": false,
                    "webhookUrl": format!("{}/hook", server.base_url())
                },
                "webhookSecretValue": "off-secret"
            })]),
        )
        .await
        .unwrap();
    let disabled = to_json(
        &channel
            .call("testBot", args(vec![json!("hook-off")]))
            .await
            .unwrap(),
    );
    assert_eq!(disabled.get("ok"), Some(&json!(false)));
    assert_eq!(
        disabled.get("message").and_then(Json::as_str),
        Some("Webhook bot is disabled.")
    );
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "discord-1",
                    "provider": "discord",
                    "name": "Discord",
                    "enabled": true
                }
            })]),
        )
        .await
        .unwrap();
    let reserved = to_json(
        &channel
            .call("testBot", args(vec![json!("discord-1")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        reserved,
        json!({
            "ok": false,
            "message": "discord is reserved for a future version.",
            "provider": "discord"
        })
    );

    // Status reflects configured bots.
    let status = to_json(&channel.call("getStatus", args(vec![])).await.unwrap());
    assert_eq!(status.get("botsCount"), Some(&json!(4)));
    assert_eq!(status.get("enabledBotsCount"), Some(&json!(2)));
    let runtime = status
        .get("botRuntime")
        .and_then(Json::as_array)
        .expect("botRuntime");
    let hook_runtime = runtime
        .iter()
        .find(|entry| entry.get("botId") == Some(&json!("hook-1")))
        .expect("hook runtime");
    assert_eq!(hook_runtime.get("status"), Some(&json!("idle")));
    assert_eq!(
        hook_runtime.get("message").and_then(Json::as_str),
        Some("Bot is configured.")
    );
    let off_runtime = runtime
        .iter()
        .find(|entry| entry.get("botId") == Some(&json!("hook-off")))
        .unwrap();
    assert_eq!(off_runtime.get("status"), Some(&json!("disabled")));

    // removeBotSecret clears the secret references and credential entries.
    let removed = to_json(
        &channel
            .call("removeBotSecret", args(vec![json!("cred-bot")]))
            .await
            .unwrap(),
    );
    assert!(removed.get("credentialRef").is_none());
    assert!(removed.get("webhookSecretRef").is_none());
    assert!(removed.get("providerUserId").is_none());
    assert!(!removed.to_string().contains(cred_value));
    assert!(!creds.contains_key("bot:cred-bot:credential"));
    assert!(!creds.contains_key("bot:cred-bot:webhook-secret"));
    let error = channel
        .call("removeBotSecret", args(vec![json!("missing")]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Bot not found: missing");

    // deleteBot removes the config entry and its remaining credentials.
    channel
        .call(
            "saveBot",
            args(vec![json!({
                "bot": {
                    "id": "del-bot",
                    "provider": "webhook",
                    "name": "Delete Me",
                    "enabled": false
                },
                "webhookSecretValue": "delete-secret"
            })]),
        )
        .await
        .unwrap();
    assert!(creds.contains_key("bot:del-bot:webhook-secret"));
    assert!(matches!(
        channel
            .call("deleteBot", args(vec![json!("del-bot")]))
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    assert!(!creds.contains_key("bot:del-bot:webhook-secret"));
    assert!(matches!(
        channel
            .call("deleteBot", args(vec![json!("del-bot")]))
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    let listed = to_json(&channel.call("listBots", args(vec![])).await.unwrap());
    assert!(listed
        .as_array()
        .unwrap()
        .iter()
        .all(|bot| bot.get("id") != Some(&json!("del-bot"))));

    // saveConfig replaces the normalized config file.
    let saved_config = to_json(
        &channel
            .call(
                "saveConfig",
                args(vec![json!({
                    "version": 3,
                    "bots": [{
                        "id": "cfg-1",
                        "provider": "webhook",
                        "name": "Cfg Bot",
                        "enabled": false
                    }]
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(saved_config.get("version"), Some(&json!(3)));
    assert_eq!(
        saved_config.pointer("/bots/0/allowedWorkspaces"),
        Some(&json!(["*"]))
    );
    assert_eq!(
        saved_config.pointer("/bots/0/replyMode"),
        Some(&json!("assistant_changes"))
    );
    let config = to_json(&channel.call("getConfig", args(vec![])).await.unwrap());
    assert_eq!(config.pointer("/bots/0/id"), Some(&json!("cfg-1")));

    // resetBotState / retryPrivateDelivery / watchAutomationRun error paths.
    assert!(matches!(
        channel
            .call("resetBotState", args(vec![json!("hook-1")]))
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    let error = channel
        .call(
            "retryPrivateDelivery",
            args(vec![json!({ "botId": "hook-1", "deliveryId": "d1" })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Private delivery is no longer available"
    );
    let error = channel
        .call("watchAutomationRun", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Invalid automation run watch parameters."
    );
    let error = channel
        .call("watchAutomationRun", args(vec![json!({ "target": {} })]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Bot automation watcher is unavailable in this host."
    );

    // Unknown method and event error text.
    let error = channel
        .call("noSuchMethod", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Method not found: noSuchMethod");
    let direct = BotsChannel::new(Arc::clone(&service));
    let listen_error = match <dyn witcode_rpc::ServerChannel<String>>::listen(
        &direct,
        Arc::new("ctx".to_owned()),
        "onWhatever",
        witcode_rpc::Value::Undefined,
        Arc::new(|_| {}),
    ) {
        Ok(_) => panic!("bots channel must reject events"),
        Err(error) => error,
    };
    assert_eq!(rpc_message(&listen_error), "Event not found: onWhatever");

    // No secret ever reached the tracing subscriber.
    let logs = collector
        .entries
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .join("\n");
    for secret in [
        webhook_secret,
        cred_value,
        "webhook-secret-789",
        "off-secret",
        "delete-secret",
    ] {
        assert!(!logs.contains(secret), "secret leaked into logs: {logs}");
    }
}

#[tokio::test]
async fn bots_storage_corruption_issues_and_recovery() {
    let tmp = TempDir::new("bots-storage");
    let paths = test_paths(tmp.path());
    let config_dir = paths.app_config_dir();
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_path = config_dir.join("bot-config.v3.json");
    let state_path = config_dir.join("bot-state.v3.json");
    let corrupt_config = b"{this is not valid json";
    let corrupt_state = b"{\"version\":3,\"bots\":[]}";
    std::fs::write(&config_path, corrupt_config).unwrap();
    std::fs::write(&state_path, corrupt_state).unwrap();

    let creds = Arc::new(MemoryCredentialAccess::with_values([(
        "bot:keep:webhook-secret",
        "keep-this-secret",
    )]));
    let service = Arc::new(BotsService::with_options(
        BotsServiceOptions::new(paths.clone())
            .credentials(creds.clone() as Arc<dyn witcode_oauth::CredentialAccess>),
    ));
    let harness = Harness::new().await;
    register_bots_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(BOTS_CHANNEL_NAME);

    let issues = to_json(
        &channel
            .call("getStorageIssues", args(vec![]))
            .await
            .unwrap(),
    );
    let issue_list = issues.as_array().expect("issues array");
    assert_eq!(issue_list.len(), 2);
    let config_issue = &issue_list[0];
    assert_eq!(config_issue.get("kind"), Some(&json!("config")));
    assert_eq!(
        config_issue.get("filename"),
        Some(&json!("bot-config.v3.json"))
    );
    assert_eq!(
        config_issue.get("fingerprint"),
        Some(&json!(sha256_hex(corrupt_config)))
    );
    let state_issue = &issue_list[1];
    assert_eq!(state_issue.get("kind"), Some(&json!("state")));
    assert_eq!(
        state_issue.get("filename"),
        Some(&json!("bot-state.v3.json"))
    );
    assert_eq!(
        state_issue.get("fingerprint"),
        Some(&json!(sha256_hex(corrupt_state)))
    );
    // Corrupt files remain untouched after inspection.
    assert_eq!(std::fs::read(&config_path).unwrap(), corrupt_config);
    assert_eq!(std::fs::read(&state_path).unwrap(), corrupt_state);

    // getConfig surfaces the structured corruption error with issue data.
    let error = channel.call("getConfig", args(vec![])).await.unwrap_err();
    let rpc = error.as_rpc().expect("rpc error");
    assert_eq!(rpc.name, "BotStorageCorruptionError");
    assert!(rpc.message.contains("Bot config data is corrupted"));
    let data = rpc.data.as_ref().expect("issue data");
    assert_eq!(
        data.get("kind"),
        Some(&witcode_rpc::Value::String("config".to_owned()))
    );

    // Invalid recovery requests.
    let error = channel
        .call("recoverStorage", args(vec![json!([])]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Invalid Bot recovery request.");
    let error = channel
        .call(
            "recoverStorage",
            args(vec![json!([{
                "kind": "config",
                "filename": "bot-config.v3.json",
                "fingerprint": "deadbeef"
            }])]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "Bot data changed. Reload Bot settings before restoring."
    );
    assert_eq!(std::fs::read(&config_path).unwrap(), corrupt_config);

    // Recovery backs up corrupted files by fingerprint and resets defaults.
    assert!(matches!(
        channel
            .call("recoverStorage", args(vec![issues.clone()]))
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    assert_eq!(read_json(&config_path), json!({ "version": 3, "bots": [] }));
    assert_eq!(read_json(&state_path), json!({ "version": 3, "bots": {} }));
    let backups: Vec<String> = std::fs::read_dir(&config_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    let config_backup = backups
        .iter()
        .find(|name| name.starts_with("bot-config.v3.json.corrupt-"))
        .expect("config backup file");
    let state_backup = backups
        .iter()
        .find(|name| name.starts_with("bot-state.v3.json.corrupt-"))
        .expect("state backup file");
    assert_eq!(
        std::fs::read(config_dir.join(config_backup)).unwrap(),
        corrupt_config
    );
    assert_eq!(
        std::fs::read(config_dir.join(state_backup)).unwrap(),
        corrupt_state
    );
    // Credentials survive storage recovery untouched.
    assert_eq!(
        creds
            .snapshot()
            .get("bot:keep:webhook-secret")
            .map(String::as_str),
        Some("keep-this-secret")
    );
    assert_eq!(
        to_json(
            &channel
                .call("getStorageIssues", args(vec![]))
                .await
                .unwrap()
        ),
        json!([])
    );
    assert_eq!(
        to_json(&channel.call("getConfig", args(vec![])).await.unwrap()),
        json!({ "version": 3, "bots": [] })
    );
}
