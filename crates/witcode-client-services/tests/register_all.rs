mod common;

use std::sync::Arc;

use common::{args, json_str, rpc_error, to_json, Harness, TempDir};
use witcode_client_services::client_config::{ClientConfigService, ClientConfigServiceOptions};
use witcode_client_services::client_scenes::{ClientScenesService, ClientScenesServiceOptions};
use witcode_client_services::feedback::{FeedbackService, FeedbackServiceOptions};
use witcode_client_services::settings::SettingsSnapshot;
use witcode_client_services::usage_stats::{UsageStatsService, UsageStatsServiceOptions};
use witcode_client_services::{register_all, MemoryCredentialAccess};
use witcode_shared::channels::service_channels::{
    CLIENT_CONFIG, CLIENT_SCENES, FEEDBACK, USAGE_STATS,
};
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

#[tokio::test]
async fn register_all_exposes_every_service_channel() {
    let temp = TempDir::new("register-all");
    let env = WitcodeEnv::from_pairs(Vec::<(String, String)>::new());
    let paths = WitcodePaths::with_env_and_base(env.clone(), temp.path());

    let client_config = Arc::new(ClientConfigService::new(
        ClientConfigServiceOptions::new(paths.clone())
            .with_env(env.clone())
            .with_endpoint_origin("http://127.0.0.1:9"),
    ));
    let client_scenes = Arc::new(ClientScenesService::new(
        ClientScenesServiceOptions::new(paths.clone())
            .with_env(env.clone())
            .with_endpoint_origin("http://127.0.0.1:9"),
    ));
    let usage_stats = Arc::new(UsageStatsService::new(
        UsageStatsServiceOptions::new(paths.clone())
            .with_env(env.clone())
            .with_credentials(Arc::new(MemoryCredentialAccess::new())),
    ));
    let feedback = Arc::new(FeedbackService::new(
        FeedbackServiceOptions::new(paths)
            .with_env(env)
            .with_credentials(Arc::new(MemoryCredentialAccess::new()))
            .with_settings(SettingsSnapshot::default())
            .with_base_url("http://127.0.0.1:9"),
    ));
    let harness = Harness::new().await;
    register_all(
        &harness.server,
        Arc::clone(&client_config),
        Arc::clone(&client_scenes),
        Arc::clone(&usage_stats),
        Arc::clone(&feedback),
    );

    for channel_name in [CLIENT_CONFIG, CLIENT_SCENES, USAGE_STATS, FEEDBACK] {
        let channel = harness.channel(channel_name);
        let error = channel
            .call("nope", args(vec![]))
            .await
            .expect_err("unknown method");
        assert_eq!(rpc_error(&error).message, "Method not found: nope");
    }

    // Lightweight calls that do not touch the network confirm the registered services.
    let snapshot = to_json(
        &harness
            .channel(FEEDBACK)
            .call("getDeviceSnapshot", args(vec![]))
            .await
            .expect("feedback device snapshot"),
    );
    assert_eq!(
        json_str(&snapshot, "/appVersion"),
        env!("CARGO_PKG_VERSION")
    );

    let usage = to_json(
        &harness
            .channel(USAGE_STATS)
            .call("getAppUsageSnapshot", args(vec![serde_json::json!({})]))
            .await
            .expect("empty app usage snapshot"),
    );
    assert_eq!(json_str(&usage, "/source"), "agent-db");
    assert_eq!(usage["summary"]["totalTokens"], serde_json::json!(0));
}
