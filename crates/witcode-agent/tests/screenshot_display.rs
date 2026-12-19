#![allow(clippy::result_large_err)]

mod common;

use std::sync::Arc;

use serde_json::json;

use common::{
    build_runtime, default_config, read_contract, tool_call, FakeProvider, FakeTools, Script,
    ScriptedApproval,
};
use witcode_agent::events::SessionEventType;
use witcode_agent::runtime::TurnRequest;
use witcode_agent::tool::ToolExecutionOutput;
use witcode_agent::types::{ContentBlock, MessageContent};

async fn browser_screenshot_run(
    output: ToolExecutionOutput,
) -> (
    witcode_agent::events::SessionEvent,
    Vec<witcode_agent::types::ModelInputMessage>,
) {
    let provider = Arc::new(FakeProvider::new(vec![
        Script::tools(
            "",
            vec![tool_call("shot-1", "browser_screenshot", json!({}))],
        ),
        Script::text("done"),
    ]));
    let tools = Arc::new(FakeTools::new(vec![read_contract(
        "browser_screenshot",
        true,
        false,
    )]));
    tools.with_outcome("browser_screenshot", Ok(output));
    let approval = ScriptedApproval::allow();
    let (runtime, sink, _) = build_runtime(provider.clone(), tools, approval, default_config());
    runtime
        .run_turn(TurnRequest::new("capture"))
        .await
        .expect("turn should succeed");
    let events = sink.events();
    let event = events
        .iter()
        .find(|event| event.event_type == SessionEventType::ToolCallResult)
        .expect("tool result event")
        .clone();
    let requests = provider.requests();
    let messages = requests.into_iter().flat_map(|r| r.messages).collect();
    (event, messages)
}

fn image_output(base64: &str) -> ToolExecutionOutput {
    let mut content = MessageContent::Blocks(vec![ContentBlock::text("Screenshot captured")]);
    if let MessageContent::Blocks(blocks) = &mut content {
        blocks.push(ContentBlock::Image {
            media_type: "image/png".to_string(),
            data_url: format!("data:image/png;base64,{base64}"),
            detail: None,
            source: None,
        });
    }
    ToolExecutionOutput::success(content)
}

#[tokio::test]
async fn browser_screenshot_display_is_local_only_and_bounded() {
    let valid = image_output("QUJDRA==");
    let (event, messages) = browser_screenshot_run(valid).await;
    let display = event.payload["result"]["display"].clone();
    assert_eq!(display["kind"], json!("browser_screenshot"));
    assert_eq!(display["imageBase64"], json!("QUJDRA=="));
    assert_eq!(display["mimeType"], json!("image/png"));
    let model_message = messages
        .iter()
        .find(|message| message.tool_name.as_deref() == Some("browser_screenshot"))
        .expect("model tool result message");
    assert_eq!(
        witcode_agent::types::model_message_content_to_text(&model_message.content),
        "Screenshot captured\n\n[Attached image/png]"
    );

    let oversized = "A".repeat(1_572_862) + "BCDE";
    let (event, _) = browser_screenshot_run(image_output(&oversized)).await;
    assert!(event.payload["result"].get("display").is_none());
}

#[tokio::test]
async fn browser_screenshot_display_rejects_invalid_and_empty_images() {
    for base64 in ["", "not!base64", "QUJDRA="] {
        let (event, _) = browser_screenshot_run(image_output(base64)).await;
        assert!(
            event.payload["result"].get("display").is_none(),
            "invalid payload {base64:?} must not be inlined"
        );
    }

    let wrong_mime =
        ToolExecutionOutput::success(MessageContent::Blocks(vec![ContentBlock::Image {
            media_type: "image/jpeg".to_string(),
            data_url: "data:image/jpeg;base64,QUJDRA==".to_string(),
            detail: None,
            source: None,
        }]));
    let (event, _) = browser_screenshot_run(wrong_mime).await;
    assert!(event.payload["result"].get("display").is_none());
}
