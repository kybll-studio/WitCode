mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{args, direct_listen_error, error_message, Harness, TempDir};
use serde_json::json;
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    implemented_channel_names, register_all, CloudContentChannel, CloudContentService,
    CloudContentServiceOptions, CuaPermissionChannel, CuaPermissionService, CuaPipSessionChannel,
    CuaPipSessionService, HighspeedCardChannel, HighspeedCardService, HighspeedCardServiceOptions,
    HttpHighspeedTransport, HttpHighspeedTransportOptions, HttpOffPeakServerClient,
    HttpOffPeakServerClientOptions, MarketingTouchChannel, MarketingTouchService,
    MarketingTouchServiceOptions, MiscServices, OffPeakCredentials, OffPeakTaskChannel,
    OffPeakTaskService, OffPeakTaskServiceOptions, PromptAttachmentTransferChannel,
    PromptAttachmentTransferService, PromptAttachmentTransferServiceOptions, VoiceInputChannel,
    VoiceInputService,
};
use witcode_rpc::ServerChannel;
use witcode_shared::channels::service_channels::{
    CLOUD_CONTENT, CUA_PERMISSION, CUA_PIP_SESSION, HIGHSPEED_CARD, MARKETING_TOUCH, OFF_PEAK_TASK,
    PROMPT_ATTACHMENT_TRANSFER, VOICE_INPUT,
};
use witcode_storage::paths::WitcodePaths;

#[tokio::test]
async fn register_all_exposes_every_service_channel() {
    let temp = TempDir::new("register-all");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));

    let cloud_content = Arc::new(CloudContentService::new(CloudContentServiceOptions::new(
        temp.join("content-cache"),
    )));

    let draw_headers = Arc::new(
        || -> StaticFuture<witcode_misc_services::ServiceResult<Vec<(String, String)>>> {
            Box::pin(async { Ok(Vec::new()) })
        },
    );
    let healthy_headers = Arc::new(
        || -> StaticFuture<witcode_misc_services::ServiceResult<Vec<(String, String)>>> {
            Box::pin(async { Ok(Vec::new()) })
        },
    );
    let highspeed_transport = Arc::new(HttpHighspeedTransport::with_options(
        HttpHighspeedTransportOptions::new(
            "http://127.0.0.1:9/api/v1/highspeed/draw",
            "http://127.0.0.1:9/api/v1/highspeed/",
            draw_headers,
            healthy_headers,
        ),
    ));
    let highspeed_card = Arc::new(HighspeedCardService::new(HighspeedCardServiceOptions::new(
        highspeed_transport,
    )));

    let marketing_touch = Arc::new(MarketingTouchService::new(
        MarketingTouchServiceOptions::new(
            "http://127.0.0.1:9",
            "4.2.0",
            Arc::new(|| Box::pin(async { Ok(None) })),
            Arc::new(|| Some("6f1d7a1e-6a8e-4d2b-9a5e-3f4a1b2c3d4e".to_owned())),
        )
        .with_request_timeout(Duration::from_millis(200)),
    ));

    let off_peak_client = Arc::new(HttpOffPeakServerClient::new(
        HttpOffPeakServerClientOptions::new(
            "http://127.0.0.1:9",
            OffPeakCredentials {
                jwt: "jwt".to_owned(),
                coding_plan_api_key: "key".to_owned(),
                kind: "zai-personal".to_owned(),
                organization_id: None,
                project_id: None,
            },
        ),
    ));
    let off_peak_task = Arc::new(OffPeakTaskService::new(
        OffPeakTaskServiceOptions::new(paths.tasks_index_db_path(), off_peak_client)
            .with_resolve_model_selection(Arc::new(|query| {
                Box::pin(async move {
                    Ok(Some(witcode_misc_services::ModelSelection::with_reasoning(
                        "account:zai-offpeak-idle-plan",
                        query.model_id,
                        query.reasoning_level,
                    )))
                })
            })),
    ));

    let prompt_attachment_transfer = Arc::new(PromptAttachmentTransferService::new(
        PromptAttachmentTransferServiceOptions::new(temp.join("prompt-state")),
    ));
    let voice_input = Arc::new(VoiceInputService::new());
    let cua_permission = Arc::new(CuaPermissionService::unavailable());
    let cua_pip_session = Arc::new(CuaPipSessionService::unavailable());

    let harness = Harness::new().await;
    let services = MiscServices::new(
        Arc::clone(&cloud_content),
        Arc::clone(&highspeed_card),
        Arc::clone(&marketing_touch),
        Arc::clone(&off_peak_task),
        Arc::clone(&prompt_attachment_transfer),
        Arc::clone(&voice_input),
        Arc::clone(&cua_permission),
        Arc::clone(&cua_pip_session),
    );
    register_all(&harness.server, &services);

    assert_eq!(
        implemented_channel_names(),
        [
            CLOUD_CONTENT,
            HIGHSPEED_CARD,
            MARKETING_TOUCH,
            OFF_PEAK_TASK,
            PROMPT_ATTACHMENT_TRANSFER,
            VOICE_INPUT,
            CUA_PERMISSION,
            CUA_PIP_SESSION,
        ]
    );

    for channel_name in implemented_channel_names() {
        let channel = harness.channel(channel_name);
        let error = channel
            .call("nope", args(vec![]))
            .await
            .expect_err("unknown method");
        assert_eq!(error_message(&error), "Method not found: nope");
    }

    // Unknown event text for every channel adapter.
    type DirectListenerCheck = Box<dyn Fn(&str) -> witcode_rpc::Error>;
    let direct_channels: Vec<(&str, DirectListenerCheck)> = vec![
        (
            CloudContentChannel::channel_name(),
            Box::new({
                let channel = CloudContentChannel::new(Arc::clone(&cloud_content));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
        (
            HighspeedCardChannel::channel_name(),
            Box::new({
                let channel = HighspeedCardChannel::new(Arc::clone(&highspeed_card));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
        (
            MarketingTouchChannel::channel_name(),
            Box::new({
                let channel = MarketingTouchChannel::new(Arc::clone(&marketing_touch));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
        (
            OffPeakTaskChannel::channel_name(),
            Box::new({
                let channel = OffPeakTaskChannel::new(Arc::clone(&off_peak_task));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
        (
            PromptAttachmentTransferChannel::channel_name(),
            Box::new({
                let channel =
                    PromptAttachmentTransferChannel::new(Arc::clone(&prompt_attachment_transfer));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
        (
            VoiceInputChannel::channel_name(),
            Box::new({
                let channel = VoiceInputChannel::new(Arc::clone(&voice_input));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
        (
            CuaPermissionChannel::channel_name(),
            Box::new({
                let channel = CuaPermissionChannel::new(Arc::clone(&cua_permission));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
        (
            CuaPipSessionChannel::channel_name(),
            Box::new({
                let channel = CuaPipSessionChannel::new(Arc::clone(&cua_pip_session));
                move |event| direct_listen_error(&channel, event, witcode_rpc::Value::Undefined)
            }),
        ),
    ];
    assert_eq!(direct_channels.len(), 8);
    for (channel_name, listen_error) in direct_channels {
        let error = listen_error("missingEvent");
        assert_eq!(
            error_message(&error),
            "Event not found: missingEvent",
            "channel {channel_name}"
        );
    }

    // A couple of lightweight calls confirm the registered services respond.
    let status = common::to_json(
        &harness
            .channel(CUA_PERMISSION)
            .call(
                "getStatus",
                args(vec![json!("/workspace"), json!("identity"), json!({})]),
            )
            .await
            .expect("cua permission status"),
    );
    assert_eq!(status["available"], json!(false));

    let pip = harness
        .channel(CUA_PIP_SESSION)
        .call("dispose", args(vec![]))
        .await
        .expect("pip dispose");
    assert!(matches!(pip, witcode_rpc::Value::Undefined));

    let off_peak_support = common::to_json(
        &harness
            .channel(OFF_PEAK_TASK)
            .call("getCodingPlanSupport", args(vec![]))
            .await
            .expect("off-peak support"),
    );
    assert_eq!(off_peak_support["supported"], json!(false));
    assert_eq!(off_peak_support["reason"], json!("connection_unselected"));

    // Service wrappers expose the canonical channel names.
    let _ = ServerChannel::<String>::listen(
        &CloudContentChannel::new(Arc::clone(&cloud_content)),
        Arc::new("ctx".to_owned()),
        "nope",
        witcode_rpc::Value::Undefined,
        Arc::new(|_| {}),
    );
}
