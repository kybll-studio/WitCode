//! Wire-level tests for the five native provider protocols: request
//! construction (headers/URL/body/message mapping/option maps) and stream /
//! non-stream response parsing.

#![allow(clippy::result_large_err)]

use serde_json::{json, Value};
use witcode_provider::{
    build_request, ApiType, ChatRequest, ContentBlock, MessageContent, ModelCacheControl,
    ModelConfig, ModelInputMessage, ModelOptions, ModelToolCall, ModelToolChoice, ProtocolParser,
    RequestContext, SseEvent, StreamEvent,
};

fn model_config(api_type: ApiType) -> ModelConfig {
    let (reasoning_map, max_map) = match api_type {
        ApiType::AnthropicMessages => (
            r#"{"thinking":{"type":"adaptive"},"output_config":{"effort":reasoningLevel}}"#,
            r#"{"max_tokens":maxOutputTokens}"#,
        ),
        ApiType::OpenAiChatCompletions => (
            r#"{"reasoning_effort":reasoningLevel}"#,
            r#"{"max_tokens":maxOutputTokens}"#,
        ),
        ApiType::OpenAiResponses => (
            r#"{"reasoning":{"effort":reasoningLevel}}"#,
            r#"{"max_output_tokens":maxOutputTokens}"#,
        ),
        ApiType::GoogleGenerativeAi => (
            r#"{"generationConfig":{"thinkingConfig":{"thinkingLevel":reasoningLevel}}}"#,
            r#"{"generationConfig":{"maxOutputTokens":maxOutputTokens}}"#,
        ),
        ApiType::GoogleInteractions => (
            r#"{"generation_config":{"thinking_level":reasoningLevel,"thinking_summaries":"auto"}}"#,
            r#"{"generation_config":{"max_output_tokens":maxOutputTokens}}"#,
        ),
    };
    serde_json::from_value(json!({
        "enabled": true,
        "properties": {
            "contextWindow": 128000,
            "supportsToolCall": true,
            "supportsJsonSchemaOutput": true,
            "supportsMidConversationSystem": false,
            "inputFormat": {
                "supportsText": true,
                "supportsImage": true,
                "supportsVideo": true,
                "supportsPdf": true
            },
            "outputFormat": {"supportsText": true}
        },
        "optionSpecs": {
            "reasoningLevel": {"values": ["low", "high"], "map": reasoning_map},
            "maxOutputTokens": {"max": 8192, "map": max_map}
        }
    }))
    .unwrap()
}

fn ctx(api_type: ApiType, model: &str, base_url: &str) -> RequestContext {
    let mut context = RequestContext::new(api_type, model, base_url, model_config(api_type))
        .with_api_key("test-secret-key")
        .with_options(ModelOptions {
            reasoning_level: Some("high".into()),
            max_output_tokens: Some(2048),
        })
        .with_provider_id("fixture")
        .with_session_id("sess_abc123");
    context.request_id = Some("req_fixed".into());
    context.trace_id = Some("trace_fixed".into());
    context
}

fn tool(name: &str) -> witcode_provider::ModelToolContract {
    serde_json::from_value(json!({
        "name": name,
        "description": "Read a file",
        "inputSchema": {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }
    }))
    .unwrap()
}

fn parse_frames(
    api_type: ApiType,
    frames: &[Value],
) -> Result<Vec<StreamEvent>, witcode_provider::LlmError> {
    let mut parser = ProtocolParser::new(api_type);
    let mut events = Vec::new();
    for frame in frames {
        let event = SseEvent {
            event: None,
            data: frame.to_string(),
            id: None,
            retry: None,
        };
        events.extend(parser.feed_sse(&event)?);
    }
    events.extend(parser.finish());
    Ok(events)
}

fn event_names(events: &[StreamEvent]) -> Vec<&'static str> {
    events
        .iter()
        .map(|event| match event {
            StreamEvent::Start => "start",
            StreamEvent::CompactStreamBoundary { .. } => "compact_stream_boundary",
            StreamEvent::TextStart { .. } => "text_start",
            StreamEvent::TextDelta { .. } => "text_delta",
            StreamEvent::TextEnd { .. } => "text_end",
            StreamEvent::ReasoningStart { .. } => "reasoning_start",
            StreamEvent::ReasoningDelta { .. } => "reasoning_delta",
            StreamEvent::ReasoningEnd { .. } => "reasoning_end",
            StreamEvent::ToolInputStart { .. } => "tool_input_start",
            StreamEvent::ToolInputDelta { .. } => "tool_input_delta",
            StreamEvent::ToolInputEnd { .. } => "tool_input_end",
            StreamEvent::ToolCall { .. } => "tool_call",
            StreamEvent::ProviderToolResult { .. } => "provider_tool_result",
            StreamEvent::Finish { .. } => "finish",
            StreamEvent::Error { .. } => "error",
        })
        .collect()
}

fn collected_text(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>()
}

#[test]
fn anthropic_request_wire_and_signature_handling() {
    let context = ctx(
        ApiType::AnthropicMessages,
        "claude-fable-5-1",
        "https://api.anthropic.com",
    );
    let mut req = ChatRequest::new(
        "claude-fable-5-1",
        vec![
            ModelInputMessage {
                cache_control: Some(ModelCacheControl::ephemeral()),
                ..ModelInputMessage::system("system one")
            },
            ModelInputMessage::system("system two"),
            ModelInputMessage::user("hello"),
            ModelInputMessage {
                content: MessageContent::Blocks(vec![
                    ContentBlock::Reasoning {
                        text: "thinking...".into(),
                        provider_options: None,
                        block_index: Some(0),
                    },
                    ContentBlock::Text {
                        text: "answer".into(),
                        block_index: Some(1),
                        provider_replay: None,
                    },
                ]),
                tool_calls: Some(vec![ModelToolCall {
                    block_index: Some(2),
                    ..ModelToolCall::new("call_1", "Read", json!({"path": "a.txt"}))
                }]),
                ..ModelInputMessage::assistant("")
            },
            ModelInputMessage::tool("file body", "call_1", "Read"),
            ModelInputMessage::user("follow up"),
        ],
    );
    req.tools = vec![tool("Read")];
    req.tool_choice = Some(ModelToolChoice::auto());
    req.response_json_schema = Some(json!({
        "type": "object",
        "properties": {"ok": {"type": "boolean"}},
        "required": ["ok"]
    }));
    let mut base = context.clone();
    base.headers
        .insert("x-custom".into(), "custom-value".into());
    let prepared = build_request(&base, &req).unwrap();
    assert_eq!(prepared.url, "https://api.anthropic.com/v1/messages");
    assert_eq!(prepared.header("x-api-key"), Some("test-secret-key"));
    assert_eq!(
        prepared.header("authorization"),
        Some("Bearer test-secret-key")
    );
    assert_eq!(prepared.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(prepared.header("x-custom"), Some("custom-value"));
    assert_eq!(prepared.header("x-request-id"), Some("req_fixed"));
    assert_eq!(prepared.header("x-session-id"), Some("abc123"));

    let body = &prepared.body;
    assert_eq!(body["model"], "claude-fable-5-1");
    assert_eq!(body["max_tokens"], 2048);
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(body["output_config"]["effort"], "high");
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert_eq!(body["system"][0]["text"], "system one");
    assert_eq!(
        body["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(body["system"][1]["text"], "system two");
    assert_eq!(body["tool_choice"], json!({"type": "auto"}));
    assert_eq!(body["tools"][0]["name"], "Read");
    assert_eq!(
        body["tools"][0]["input_schema"]["required"],
        json!(["path"])
    );
    assert!(body["tools"][0].get("eager_input_streaming").is_none());
    assert_eq!(body["stream"], true);

    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["text"], "hello");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"][0],
        json!({"type": "thinking", "thinking": "thinking...", "signature": ""})
    );
    assert_eq!(
        messages[1]["content"][1],
        json!({"type": "text", "text": "answer"})
    );
    assert_eq!(
        messages[1]["content"][2],
        json!({"type": "tool_use", "id": "call_1", "name": "Read", "input": {"path": "a.txt"}})
    );
    // Tool result and the following user text are merged into one user turn.
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(
        messages[2]["content"][0],
        json!({"type": "tool_result", "tool_use_id": "call_1", "content": "file body"})
    );
    assert_eq!(
        messages[2]["content"][1],
        json!({"type": "text", "text": "follow up"})
    );

    // Existing Authorization header is preserved over the generated Bearer.
    let mut custom_auth = context.clone();
    custom_auth
        .headers
        .insert("Authorization".into(), "Bearer user-supplied".into());
    let prepared = build_request(&custom_auth, &req).unwrap();
    assert_eq!(
        prepared.header("authorization"),
        Some("Bearer user-supplied")
    );

    // Mid-conversation system messages keep string content when plain.
    let mut mid = req.clone();
    mid.messages = vec![
        ModelInputMessage::user("u1"),
        ModelInputMessage::system("runtime reminder"),
        ModelInputMessage::user("u2"),
    ];
    let prepared = build_request(&context, &mid).unwrap();
    assert_eq!(
        prepared.body["messages"][1],
        json!({"role": "system", "content": "runtime reminder"})
    );

    // Existing /v1 is not doubled; trailing slash trimmed.
    let mut v1 = context.clone();
    v1.base_url = "https://api.anthropic.com/v1/".into();
    assert_eq!(
        build_request(&v1, &req).unwrap().url,
        "https://api.anthropic.com/v1/messages"
    );
}

#[test]
fn anthropic_stream_parses_thinking_text_tool_fragments_and_usage() {
    let frames = vec![
        json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":5,"cache_creation_input_tokens":2}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":"start-sig"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"lo"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"call_1","name":"Read","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ];
    let events = parse_frames(ApiType::AnthropicMessages, &frames).unwrap();
    assert_eq!(
        event_names(&events),
        vec![
            "reasoning_start",
            "reasoning_delta",
            "reasoning_end",
            "text_start",
            "text_delta",
            "text_delta",
            "text_end",
            "tool_input_start",
            "tool_input_delta",
            "tool_input_delta",
            "tool_input_end",
            "tool_call",
            "finish"
        ]
    );
    assert_eq!(collected_text(&events), "Hello");
    match &events[2] {
        StreamEvent::ReasoningEnd {
            provider_metadata, ..
        } => assert_eq!(
            provider_metadata,
            &Some(json!({"anthropic": {"signature": "start-sig"}}))
        ),
        other => panic!("unexpected {other:?}"),
    }
    match &events[11] {
        StreamEvent::ToolCall { tool_call } => {
            assert_eq!(tool_call.id, "call_1");
            assert_eq!(tool_call.name, "Read");
            assert_eq!(tool_call.input, json!({"path": "a"}));
        }
        other => panic!("unexpected {other:?}"),
    }
    match &events[12] {
        StreamEvent::Finish {
            finish_reason,
            usage,
            provider_metadata,
            ..
        } => {
            assert_eq!(finish_reason, "tool-calls");
            assert_eq!(usage.input_tokens, Some(17));
            assert_eq!(usage.output_tokens, Some(7));
            assert_eq!(usage.total_tokens, Some(24));
            assert_eq!(usage.cache_read_tokens, Some(5));
            assert_eq!(usage.cache_write_tokens, Some(2));
            assert_eq!(
                provider_metadata,
                &Some(json!({"rawFinishReason": "tool_use"}))
            );
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn anthropic_non_stream_drops_unsigned_thinking_and_maps_finish() {
    let mut parser = ProtocolParser::new(ApiType::AnthropicMessages);
    let response = parser
        .parse_response_json(&json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "unsigned"},
                {"type": "thinking", "thinking": "signed", "signature": "sig"},
                {"type": "text", "text": "Hello"},
                {"type": "tool_use", "id": "call_1", "name": "Read", "input": {"path": "a"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 3, "output_tokens": 4, "cache_read_input_tokens": 1}
        }))
        .unwrap();
    assert_eq!(response.text, "Hello");
    assert_eq!(response.finish_reason, "tool-calls");
    assert_eq!(response.usage.input_tokens, Some(4));
    assert_eq!(response.usage.output_tokens, Some(4));
    assert_eq!(response.usage.total_tokens, Some(8));
    let reasoning = response.reasoning.unwrap();
    assert_eq!(reasoning.len(), 1);
    assert_eq!(reasoning[0].text, "signed");
    assert_eq!(
        reasoning[0].provider_options,
        Some(json!({"anthropic": {"signature": "sig"}}))
    );
    assert_eq!(response.tool_calls.unwrap()[0].input, json!({"path": "a"}));
}

#[test]
fn anthropic_error_frame_is_classified() {
    let error = parse_frames(
        ApiType::AnthropicMessages,
        &[json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}})],
    )
    .unwrap_err();
    assert!(error.message.contains("Overloaded"));
    assert!(error.is_retryable());
    let error = parse_frames(
        ApiType::AnthropicMessages,
        &[json!({"type":"error","error":{"type":"invalid_request_error","message":"Bad input"}})],
    )
    .unwrap_err();
    assert!(error.message.contains("Bad input"));
    assert!(!error.is_retryable());
}

#[test]
fn openai_chat_request_wire_and_stream_parsing() {
    let context = ctx(
        ApiType::OpenAiChatCompletions,
        "gpt-test",
        "https://api.openai.test/v1/",
    );
    let mut req = ChatRequest::new(
        "gpt-test",
        vec![
            ModelInputMessage::system("sys-a"),
            ModelInputMessage::system("sys-b"),
            ModelInputMessage::user(""),
            ModelInputMessage {
                content: MessageContent::Blocks(vec![ContentBlock::text("look")]),
                tool_calls: Some(vec![ModelToolCall {
                    block_index: Some(1),
                    ..ModelToolCall::new("call_1", "Read", json!({"path": "a"}))
                }]),
                ..ModelInputMessage::assistant("")
            },
            ModelInputMessage::tool("content", "call_1", "Read"),
        ],
    );
    req.tools = vec![tool("Read")];
    req.response_json_schema = Some(json!({"type": "object", "properties": {}}));
    let prepared = build_request(&context, &req).unwrap();
    assert_eq!(prepared.url, "https://api.openai.test/v1/chat/completions");
    assert_eq!(
        prepared.header("authorization"),
        Some("Bearer test-secret-key")
    );
    let body = &prepared.body;
    assert_eq!(body["model"], "gpt-test");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["max_tokens"], 2048);
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "sys-asys-b"})
    );
    assert_eq!(
        body["messages"][1],
        json!({"role": "user", "content": "(no content)"})
    );
    assert_eq!(body["messages"][2]["role"], "assistant");
    assert_eq!(body["messages"][2]["content"], "look");
    assert_eq!(
        body["messages"][2]["tool_calls"][0],
        json!({"id":"call_1","type":"function","function":{"name":"Read","arguments":"{\"path\":\"a\"}"}})
    );
    assert_eq!(
        body["messages"][3],
        json!({"role":"tool","tool_call_id":"call_1","content":"content"})
    );
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "Read");
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(
        body["response_format"]["json_schema"]["schema"]["type"],
        "object"
    );

    // Stream: reasoning -> text -> fragmented tool call -> finish chunk -> usage chunk -> [DONE].
    let mut parser = ProtocolParser::new(ApiType::OpenAiChatCompletions);
    let mut events = Vec::new();
    let chunks = vec![
        json!({"choices":[{"index":0,"delta":{"reasoning_content":"think"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"content":"Hel"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"Read","arguments":"{\"path\":"}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"max_tokens"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"prompt_tokens_details":{"cached_tokens":1},"completion_tokens_details":{"reasoning_tokens":1}}}),
    ];
    for chunk in &chunks {
        events.extend(
            parser
                .feed_sse(&SseEvent {
                    event: None,
                    data: chunk.to_string(),
                    id: None,
                    retry: None,
                })
                .unwrap(),
        );
    }
    events.extend(
        parser
            .feed_sse(&SseEvent {
                event: None,
                data: "[DONE]".into(),
                id: None,
                retry: None,
            })
            .unwrap(),
    );
    assert_eq!(collected_text(&events), "Hello");
    assert_eq!(
        event_names(&events),
        vec![
            "reasoning_start",
            "reasoning_delta",
            "reasoning_end",
            "text_start",
            "text_delta",
            "text_delta",
            "text_end",
            "tool_input_start",
            "tool_input_delta",
            "tool_input_delta",
            "tool_input_end",
            "tool_call",
            "finish"
        ]
    );
    let finish = events.last().unwrap();
    match finish {
        StreamEvent::Finish {
            finish_reason,
            usage,
            provider_metadata,
            ..
        } => {
            assert_eq!(finish_reason, "other");
            assert_eq!(
                provider_metadata,
                &Some(json!({"rawFinishReason": "max_tokens"}))
            );
            assert_eq!(usage.input_tokens, Some(3));
            assert_eq!(usage.output_tokens, Some(2));
            assert_eq!(usage.total_tokens, Some(5));
            assert_eq!(usage.cache_read_tokens, Some(1));
            assert_eq!(usage.reasoning_tokens, Some(1));
        }
        other => panic!("unexpected {other:?}"),
    }
    let tool_call_events = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolCall { tool_call } => Some(tool_call),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_call_events.len(), 1);
    assert_eq!(tool_call_events[0].id, "call_1");
    assert_eq!(tool_call_events[0].input, json!({"path": "a"}));

    // Non-stream parsing.
    let response = parser
        .parse_response_json(&json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "ok",
                    "reasoning_content": "why",
                    "tool_calls": [{
                        "id": "call_9",
                        "type": "function",
                        "function": {"name": "Read", "arguments": "{\"path\":\"b\"}"}
                    }]
                }
            }],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
        }))
        .unwrap();
    assert_eq!(response.text, "ok");
    assert_eq!(response.finish_reason, "tool-calls");
    assert_eq!(response.reasoning.unwrap()[0].text, "why");
    assert_eq!(response.tool_calls.unwrap()[0].input, json!({"path": "b"}));
    assert_eq!(response.usage.total_tokens, Some(10));
}

#[test]
fn openai_responses_request_replays_encrypted_reasoning_and_include_rule() {
    let context = ctx(
        ApiType::OpenAiResponses,
        "gpt-5.4",
        "https://gateway.example.com/v1",
    );
    let reasoning_block =
        |item_id: &str, text: &str, enc: Option<Value>, block_index: Option<u32>| {
            ContentBlock::Reasoning {
                text: text.into(),
                provider_options: Some(json!({
                    "openai": {
                        "itemId": item_id,
                        "reasoningEncryptedContent": enc.unwrap_or(Value::Null)
                    }
                })),
                block_index,
            }
        };
    let mut assistant = ModelInputMessage {
        content: MessageContent::Blocks(vec![
            reasoning_block("rs_0", "legacy summary", None, None),
            reasoning_block("rs_1", "first summary", None, Some(1)),
            reasoning_block(
                "rs_1",
                "second summary",
                Some(json!("opaque-encrypted")),
                Some(2),
            ),
        ]),
        tool_calls: Some(vec![ModelToolCall {
            id: "call_1".into(),
            name: "Read".into(),
            input: json!({"path": "README.md"}),
            provider_executed: None,
            block_index: Some(3),
            provider_replay: None,
        }]),
        provider_id: Some("fixture".into()),
        model_id: Some("gpt-5.4".into()),
        ..ModelInputMessage::assistant("")
    };
    assistant.role = witcode_provider::ModelRole::Assistant;
    let mut req = ChatRequest::new(
        "gpt-5.4",
        vec![
            ModelInputMessage::user("read the file"),
            assistant,
            ModelInputMessage::tool("ok", "call_1", "Read"),
        ],
    );
    req.tools = vec![tool("Read")];
    let prepared = build_request(&context, &req).unwrap();
    assert_eq!(prepared.url, "https://gateway.example.com/v1/responses");
    let body = &prepared.body;
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
    assert_eq!(body["max_output_tokens"], 2048);
    let input = body["input"].as_array().unwrap();
    assert_eq!(
        input[0],
        json!({"role":"user","content":[{"type":"input_text","text":"read the file"}]})
    );
    assert_eq!(
        input[1],
        json!({
            "type": "reasoning",
            "id": "rs_1",
            "encrypted_content": "opaque-encrypted",
            "summary": [
                {"type": "summary_text", "text": "first summary"},
                {"type": "summary_text", "text": "second summary"}
            ]
        })
    );
    assert_eq!(
        input[2],
        json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "Read",
            "arguments": "{\"path\":\"README.md\"}"
        })
    );
    assert_eq!(
        input[3],
        json!({"type":"function_call_output","call_id":"call_1","output":"ok"})
    );

    // Reasoning map that does not write `reasoning` omits include.
    let mut no_reasoning_cfg = model_config(ApiType::OpenAiResponses);
    no_reasoning_cfg
        .option_specs
        .as_mut()
        .unwrap()
        .reasoning_level
        .as_mut()
        .unwrap()
        .map = Some("{}".into());
    let mut no_reasoning_context = context.clone();
    no_reasoning_context.model_config = no_reasoning_cfg;
    let prepared = build_request(&no_reasoning_context, &req).unwrap();
    assert!(prepared.body.get("include").is_none());
    assert!(prepared.body.get("reasoning").is_none());
    assert_eq!(prepared.body["max_output_tokens"], 2048);

    // Other model drops encrypted reasoning but keeps function calls.
    let mut switched = req.clone();
    switched.model = "gpt-other".into();
    let other_context = ctx(
        ApiType::OpenAiResponses,
        "gpt-other",
        "https://gateway.example.com/v1",
    );
    let prepared = build_request(&other_context, &switched).unwrap();
    let input = prepared.body["input"].as_array().unwrap();
    assert!(input.iter().all(|item| item["type"] != "reasoning"));
    assert!(input.iter().any(|item| item["type"] == "function_call"));
}

#[test]
fn openai_responses_stream_reasoning_metadata_tool_call_and_text() {
    let encrypted = "opaque-encrypted-reasoning";
    let frames = vec![
        json!({"type":"response.created","response":{"id":"resp_1","created_at":1,"model":"gpt-5.4"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","encrypted_content":null}}),
        json!({"type":"response.reasoning_summary_part.added","item_id":"rs_1","summary_index":0}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"first summary"}),
        json!({"type":"response.reasoning_summary_part.done","item_id":"rs_1","summary_index":0}),
        json!({"type":"response.reasoning_summary_part.added","item_id":"rs_1","summary_index":1}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"second summary"}),
        json!({"type":"response.reasoning_summary_part.done","item_id":"rs_1","summary_index":1}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","encrypted_content":encrypted}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":1,"delta":"{\"path\":"}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":1,"delta":"\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":"{\"path\":\"README.md\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1}}}),
    ];
    let events = parse_frames(ApiType::OpenAiResponses, &frames).unwrap();
    let ends: Vec<&Value> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ReasoningEnd {
                provider_metadata: Some(metadata),
                ..
            } => Some(metadata),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends,
        vec![
            &json!({"openai":{"itemId":"rs_1"}}),
            &json!({"openai":{"itemId":"rs_1","reasoningEncryptedContent":encrypted}})
        ]
    );
    let tool_calls: Vec<&ModelToolCall> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolCall { tool_call } => Some(tool_call),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].id, "call_1");
    assert_eq!(tool_calls[0].input, json!({"path": "README.md"}));
    assert!(event_names(&events).contains(&"tool_input_start"));
    assert_eq!(
        event_names(&events)
            .iter()
            .filter(|name| **name == "tool_input_delta")
            .count(),
        2
    );
    match events.last().unwrap() {
        StreamEvent::Finish {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "tool-calls");
            assert_eq!(usage.input_tokens, Some(1));
            assert_eq!(usage.output_tokens, Some(1));
            assert_eq!(usage.total_tokens, Some(2));
        }
        other => panic!("unexpected {other:?}"),
    }

    // Text stream and non-stream part.
    let text_frames = vec![
        json!({"type":"response.created","response":{"id":"resp_3"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_3"}}),
        json!({"type":"response.output_text.delta","item_id":"msg_3","delta":"done"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_3"}}),
        json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1,"output_tokens":1}}}),
    ];
    let events = parse_frames(ApiType::OpenAiResponses, &text_frames).unwrap();
    assert_eq!(collected_text(&events), "done");
    match events.last().unwrap() {
        StreamEvent::Finish { finish_reason, .. } => assert_eq!(finish_reason, "stop"),
        other => panic!("unexpected {other:?}"),
    }

    let mut parser = ProtocolParser::new(ApiType::OpenAiResponses);
    let response = parser
        .parse_response_json(&json!({
            "id": "resp_2",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "id": "rs_2",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "sum"}],
                    "encrypted_content": "enc"
                },
                {
                    "id": "msg_2",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done", "annotations": []}]
                },
                {
                    "type": "function_call",
                    "id": "fc_2",
                    "call_id": "call_2",
                    "name": "Read",
                    "arguments": "{\"path\":\"x\"}"
                }
            ],
            "usage": {
                "input_tokens": 4,
                "output_tokens": 2,
                "total_tokens": 6,
                "input_tokens_details": {"cached_tokens": 1},
                "output_tokens_details": {"reasoning_tokens": 1}
            }
        }))
        .unwrap();
    assert_eq!(response.text, "done");
    assert_eq!(response.finish_reason, "tool-calls");
    assert_eq!(response.tool_calls.unwrap()[0].id, "call_2");
    let reasoning = &response.reasoning.unwrap()[0];
    assert_eq!(reasoning.text, "sum");
    assert_eq!(
        reasoning.provider_options,
        Some(json!({"openai":{"itemId":"rs_2","reasoningEncryptedContent":"enc"}}))
    );
    assert_eq!(response.usage.total_tokens, Some(6));
    assert_eq!(response.usage.cache_read_tokens, Some(1));
    assert_eq!(response.usage.reasoning_tokens, Some(1));
}

#[test]
fn google_generate_content_request_signature_replay_and_headers() {
    let context = ctx(
        ApiType::GoogleGenerativeAi,
        "gemini-4-argon",
        "https://opencode.ai/inference/go/google/v1beta",
    );
    let mut req = ChatRequest::new(
        "gemini-4-argon",
        vec![
            ModelInputMessage::user("hi"),
            ModelInputMessage {
                content: MessageContent::Blocks(vec![ContentBlock::Text {
                    text: "Checking both files.".into(),
                    block_index: Some(0),
                    provider_replay: Some(json!({"google":{"thoughtSignature":"sig-text"}})),
                }]),
                tool_calls: Some(vec![
                    ModelToolCall {
                        block_index: Some(1),
                        provider_replay: Some(json!({"google":{"thoughtSignature":"sig-call"}})),
                        ..ModelToolCall::new("call_a", "Read", json!({"file_path": "a.txt"}))
                    },
                    ModelToolCall {
                        block_index: Some(2),
                        ..ModelToolCall::new("call_b", "Read", json!({"file_path": "b.txt"}))
                    },
                ]),
                ..ModelInputMessage::assistant("")
            },
            ModelInputMessage::tool("alpha", "call_a", "Read"),
            ModelInputMessage::tool("beta", "call_b", "Read"),
        ],
    );
    req.tools = vec![tool("Read")];
    let prepared = build_request(&context, &req).unwrap();
    assert_eq!(
        prepared.url,
        "https://opencode.ai/inference/go/google/v1beta/models/gemini-4-argon:streamGenerateContent?alt=sse"
    );
    assert_eq!(prepared.header("x-goog-api-key"), Some("test-secret-key"));
    assert_eq!(prepared.header("x-opencode-session"), Some("abc123"));
    assert_eq!(prepared.header("x-session-id"), Some("abc123"));
    let body = &prepared.body;
    assert_eq!(
        body["generationConfig"],
        json!({"thinkingConfig":{"thinkingLevel":"high"},"maxOutputTokens":2048})
    );
    assert!(body.to_string().find("thinkingBudget").is_none());
    assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "Read");
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(contents[0], json!({"role":"user","parts":[{"text":"hi"}]}));
    assert_eq!(
        contents[1],
        json!({
            "role": "model",
            "parts": [
                {"text":"Checking both files.","thoughtSignature":"sig-text"},
                {"functionCall":{"id":"call_a","name":"Read","args":{"file_path":"a.txt"}},"thoughtSignature":"sig-call"},
                {"functionCall":{"id":"call_b","name":"Read","args":{"file_path":"b.txt"}}}
            ]
        })
    );
    assert_eq!(
        contents[2],
        json!({
            "role": "user",
            "parts": [
                {"functionResponse":{"id":"call_a","name":"Read","response":{"result":"alpha"}}},
                {"functionResponse":{"id":"call_b","name":"Read","response":{"result":"beta"}}}
            ]
        })
    );
    let serialized = body.to_string();
    assert!(serialized
        .find("skip_thought_signature_validator")
        .is_none());

    // Non-stream URL and no Go session header for the Zen Google path.
    let mut nonstream = req.clone();
    nonstream.stream = false;
    let mut zen = context.clone();
    zen.base_url = "https://opencode.ai/inference/google/v1beta".into();
    let prepared = build_request(&zen, &nonstream).unwrap();
    assert_eq!(
        prepared.url,
        "https://opencode.ai/inference/google/v1beta/models/gemini-4-argon:generateContent"
    );
    assert!(prepared.header("x-opencode-session").is_none());
}

#[test]
fn google_generate_content_stream_and_error_parsing() {
    let frames = vec![
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]}}],"usageMetadata":{"promptTokenCount":5}}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"lo","thoughtSignature":"sig-text"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"totalTokenCount":7,"cachedContentTokenCount":1,"thoughtsTokenCount":1}}),
    ];
    let events = parse_frames(ApiType::GoogleGenerativeAi, &frames).unwrap();
    assert_eq!(collected_text(&events), "Hello");
    let delta_replays: Vec<&Option<Value>> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta {
                provider_replay, ..
            } => Some(provider_replay),
            _ => None,
        })
        .collect();
    assert_eq!(delta_replays.len(), 2);
    assert_eq!(delta_replays[0], &None);
    assert_eq!(
        delta_replays[1],
        &Some(json!({"google":{"thoughtSignature":"sig-text"}}))
    );
    match events.last().unwrap() {
        StreamEvent::Finish {
            finish_reason,
            usage,
            provider_metadata,
            ..
        } => {
            assert_eq!(finish_reason, "stop");
            assert_eq!(provider_metadata, &Some(json!({"rawFinishReason":"STOP"})));
            assert_eq!(usage.input_tokens, Some(5));
            assert_eq!(usage.output_tokens, Some(2));
            assert_eq!(usage.total_tokens, Some(7));
            assert_eq!(usage.cache_read_tokens, Some(1));
            assert_eq!(usage.reasoning_tokens, Some(1));
        }
        other => panic!("unexpected {other:?}"),
    }

    // Thought summary + function call chunk.
    let frames = vec![
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"plan","thought":true,"thoughtSignature":"tsig"}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"Read","args":{"path":"a"}},"thoughtSignature":"sig-call"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}),
    ];
    let events = parse_frames(ApiType::GoogleGenerativeAi, &frames).unwrap();
    assert_eq!(
        event_names(&events),
        vec![
            "reasoning_start",
            "reasoning_delta",
            "reasoning_end",
            "tool_input_start",
            "tool_input_delta",
            "tool_input_end",
            "tool_call",
            "finish"
        ]
    );
    match &events[2] {
        StreamEvent::ReasoningEnd {
            provider_metadata, ..
        } => assert_eq!(
            provider_metadata,
            &Some(json!({"google":{"thoughtSignature":"tsig"}}))
        ),
        other => panic!("unexpected {other:?}"),
    }
    match &events[6] {
        StreamEvent::ToolCall { tool_call } => {
            assert_eq!(tool_call.input, json!({"path":"a"}));
            assert_eq!(
                tool_call.provider_replay,
                Some(json!({"google":{"thoughtSignature":"sig-call"}}))
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    match &events[7] {
        StreamEvent::Finish { finish_reason, .. } => assert_eq!(finish_reason, "tool-calls"),
        other => panic!("unexpected {other:?}"),
    }

    // Google and OpenCode error bodies surface their messages and do not retry.
    for payload in [
        json!({"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Function call is missing a thought_signature"}}),
        json!({"type":"error","error":{"type":"MissingSessionID","message":"Request is missing x-opencode-session"}}),
    ] {
        let error = parse_frames(ApiType::GoogleGenerativeAi, &[payload]).unwrap_err();
        assert!(!error.is_retryable());
        assert!(
            error.message.contains("thought_signature")
                || error.message.contains("x-opencode-session"),
            "unexpected error message: {}",
            error.message
        );
    }
}

#[test]
fn google_interactions_stateless_request_and_stream() {
    let context = ctx(
        ApiType::GoogleInteractions,
        "gemini-4-neon",
        "https://generativelanguage.googleapis.com/v1beta",
    );
    let mut req = ChatRequest::new(
        "gemini-4-neon",
        vec![
            ModelInputMessage::system("system prompt"),
            ModelInputMessage::user("Read a.txt"),
            ModelInputMessage {
                content: MessageContent::Blocks(vec![ContentBlock::Reasoning {
                    text: "Need the file.".into(),
                    provider_options: Some(json!({"google":{"signature":"SIG_THOUGHT"}})),
                    block_index: Some(0),
                }]),
                tool_calls: Some(vec![ModelToolCall {
                    block_index: Some(1),
                    ..ModelToolCall::new("call_a", "Read", json!({"file_path":"a.txt"}))
                }]),
                ..ModelInputMessage::assistant("")
            },
            ModelInputMessage::tool("alpha", "call_a", "Read"),
        ],
    );
    req.tools = vec![tool("Read")];
    let prepared = build_request(&context, &req).unwrap();
    assert_eq!(
        prepared.url,
        "https://generativelanguage.googleapis.com/v1beta/interactions"
    );
    assert_eq!(prepared.header("x-goog-api-key"), Some("test-secret-key"));
    let body = &prepared.body;
    assert_eq!(body["model"], "gemini-4-neon");
    assert_eq!(body["store"], false);
    assert!(body.get("previous_interaction_id").is_none());
    assert_eq!(body["stream"], true);
    assert_eq!(body["system_instruction"], "system prompt");
    assert_eq!(
        body["generation_config"],
        json!({
            "thinking_level": "high",
            "thinking_summaries": "auto",
            "max_output_tokens": 2048
        })
    );
    let serialized = body.to_string();
    assert!(serialized.contains("\"type\":\"thought\""));
    assert!(serialized.contains("\"signature\":\"SIG_THOUGHT\""));
    assert!(serialized.contains("\"type\":\"function_result\""));
    assert!(serialized.contains("\"type\":\"function_call\""));
    assert_eq!(
        body["input"].as_array().unwrap()[0],
        json!({"type":"text","text":"Read a.txt"})
    );

    // Stream requires_action + completed usage.
    let frames = vec![
        json!({"event_type":"interaction.created","interaction":{"model":"gemini-4-neon","status":"in_progress"}}),
        json!({"event_type":"step.start","index":0,"step":{"type":"thought","signature":"SIG_THOUGHT"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_summary","content":{"type":"text","text":"Need the file."}}}),
        json!({"event_type":"step.stop","index":0}),
        json!({"event_type":"step.start","index":1,"step":{"type":"function_call","id":"call_1","name":"Read"}}),
        json!({"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"{\"file_path\":\"a.txt\"}"}}),
        json!({"event_type":"step.stop","index":1}),
        json!({"event_type":"interaction.requires_action","status":"requires_action"}),
        json!({"event_type":"interaction.completed","interaction":{"status":"requires_action","usage":{"total_input_tokens":96,"total_output_tokens":16,"total_tokens":112}}}),
    ];
    let events = parse_frames(ApiType::GoogleInteractions, &frames).unwrap();
    assert_eq!(
        event_names(&events),
        vec![
            "reasoning_start",
            "reasoning_delta",
            "reasoning_end",
            "tool_input_start",
            "tool_input_delta",
            "tool_input_end",
            "tool_call",
            "finish"
        ]
    );
    match &events[0] {
        StreamEvent::ReasoningStart {
            provider_metadata, ..
        } => assert_eq!(
            provider_metadata,
            &Some(json!({"google":{"signature":"SIG_THOUGHT"}}))
        ),
        other => panic!("unexpected {other:?}"),
    }
    match &events[2] {
        StreamEvent::ReasoningEnd {
            provider_metadata, ..
        } => assert_eq!(
            provider_metadata,
            &Some(json!({"google":{"signature":"SIG_THOUGHT"}}))
        ),
        other => panic!("unexpected {other:?}"),
    }
    match &events[6] {
        StreamEvent::ToolCall { tool_call } => {
            assert_eq!(tool_call.id, "call_1");
            assert_eq!(tool_call.input, json!({"file_path":"a.txt"}));
        }
        other => panic!("unexpected {other:?}"),
    }
    match &events[7] {
        StreamEvent::Finish {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "tool-calls");
            assert_eq!(usage.input_tokens, Some(96));
            assert_eq!(usage.output_tokens, Some(16));
            assert_eq!(usage.total_tokens, Some(112));
        }
        other => panic!("unexpected {other:?}"),
    }

    // Text stream.
    let text_frames = vec![
        json!({"event_type":"interaction.created","interaction":{"model":"gemini-4-neon","status":"in_progress"}}),
        json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"upstream-e2e-ok"}}),
        json!({"event_type":"step.stop","index":0}),
        json!({"event_type":"interaction.completed","interaction":{"status":"completed","usage":{"total_input_tokens":96,"total_output_tokens":4,"total_tokens":100}}}),
    ];
    let events = parse_frames(ApiType::GoogleInteractions, &text_frames).unwrap();
    assert_eq!(collected_text(&events), "upstream-e2e-ok");
    match events.last().unwrap() {
        StreamEvent::Finish {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "stop");
            assert_eq!(usage.total_tokens, Some(100));
        }
        other => panic!("unexpected {other:?}"),
    }

    // Non-stream response.
    let mut parser = ProtocolParser::new(ApiType::GoogleInteractions);
    let response = parser
        .parse_response_json(&json!({
            "status": "requires_action",
            "model": "gemini-4-neon",
            "steps": [
                {"type":"thought","signature":"SIG_T","summary":[{"type":"text","text":"Need the file."}]},
                {"type":"function_call","id":"call_a","name":"Read","arguments":{"file_path":"a.txt"}}
            ],
            "usage": {"total_input_tokens": 10, "total_output_tokens": 5}
        }))
        .unwrap();
    assert_eq!(response.finish_reason, "tool-calls");
    assert_eq!(response.usage.total_tokens, Some(15));
    let reasoning = response.reasoning.as_ref().unwrap();
    assert_eq!(
        reasoning[0].provider_options,
        Some(json!({"google":{"signature":"SIG_T"}}))
    );
    assert_eq!(reasoning[0].text, "Need the file.");
    assert_eq!(
        response.tool_calls.as_ref().unwrap()[0].input,
        json!({"file_path":"a.txt"})
    );

    // Error event surfaces provider message.
    let error = parse_frames(
        ApiType::GoogleInteractions,
        &[json!({
            "event_type": "interaction.failed",
            "interaction": {"status":"failed","error":{"message":"Interaction failed badly"}}
        })],
    )
    .unwrap_err();
    assert!(error.message.contains("Interaction failed badly"));
    let _ = ModelToolChoice::auto();
}

fn multimodal_tool_message(call_id: &str, tool_name: &str) -> ModelInputMessage {
    let mut message = ModelInputMessage::tool("", call_id, tool_name);
    message.content = MessageContent::Blocks(vec![
        ContentBlock::text("meta"),
        ContentBlock::Image {
            media_type: "image/png".into(),
            data_url: "data:image/png;base64,QUJDRA==".into(),
            detail: None,
            source: None,
        },
    ]);
    message
}

#[test]
fn anthropic_tool_result_blocks_wire_text_and_image_array() {
    let context = ctx(
        ApiType::AnthropicMessages,
        "claude-fable-5-1",
        "https://api.anthropic.com",
    );
    let req = ChatRequest::new(
        "claude-fable-5-1",
        vec![multimodal_tool_message("call_1", "browser_screenshot")],
    );
    let prepared = build_request(&context, &req).unwrap();
    assert_eq!(
        prepared.body["messages"][0]["content"][0],
        json!({
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": [
                {"type": "text", "text": "meta"},
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "QUJDRA=="
                    }
                }
            ]
        })
    );

    // Text-only tool results keep the legacy string content shape.
    let text_req = ChatRequest::new(
        "claude-fable-5-1",
        vec![ModelInputMessage::tool("plain", "call_1", "Read")],
    );
    let prepared = build_request(&context, &text_req).unwrap();
    assert_eq!(
        prepared.body["messages"][0]["content"][0],
        json!({"type": "tool_result", "tool_use_id": "call_1", "content": "plain"})
    );
}

#[test]
fn openai_responses_tool_result_blocks_wire_input_items() {
    let context = ctx(
        ApiType::OpenAiResponses,
        "gpt-5.4",
        "https://gateway.example.com/v1",
    );
    let req = ChatRequest::new(
        "gpt-5.4",
        vec![multimodal_tool_message("call_1", "browser_screenshot")],
    );
    let prepared = build_request(&context, &req).unwrap();
    let input = prepared.body["input"].as_array().expect("input array");
    assert!(
        input.iter().any(|item| {
            item == &json!({
                "type": "function_call_output",
                "call_id": "call_1",
                "output": [
                    {"type": "input_text", "text": "meta"},
                    {"type": "input_image", "image_url": "data:image/png;base64,QUJDRA=="}
                ]
            })
        }),
        "unexpected Responses input: {input:?}"
    );

    // Text-only blocks fall back to the legacy string output.
    let mut text_blocks = ModelInputMessage::tool("", "call_1", "Read");
    text_blocks.content = MessageContent::Blocks(vec![ContentBlock::text("plain")]);
    let req = ChatRequest::new("gpt-5.4", vec![text_blocks]);
    let prepared = build_request(&context, &req).unwrap();
    let input = prepared.body["input"].as_array().unwrap();
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["output"] == "plain"),
        "plain blocks should keep string output: {input:?}"
    );
}

#[test]
fn google_generative_tool_result_blocks_wire_inline_image_parts() {
    let context = ctx(
        ApiType::GoogleGenerativeAi,
        "gemini-4-argon",
        "https://opencode.ai/inference/go/google/v1beta",
    );
    let req = ChatRequest::new(
        "gemini-4-argon",
        vec![multimodal_tool_message("call_1", "browser_screenshot")],
    );
    let prepared = build_request(&context, &req).unwrap();
    let contents = prepared.body["contents"]
        .as_array()
        .expect("contents array");
    let part = contents
        .iter()
        .flat_map(|content| content["parts"].as_array().cloned().unwrap_or_default())
        .find(|part| part.get("functionResponse").is_some())
        .expect("functionResponse part");
    let response = &part["functionResponse"];
    assert_eq!(response["id"], "call_1");
    assert_eq!(response["name"], "browser_screenshot");
    assert_eq!(
        response["response"]["result"],
        "meta\n\n[Attached image/png]"
    );
    assert_eq!(
        response["parts"],
        json!([{"inlineData": {"mimeType": "image/png", "data": "QUJDRA=="}}])
    );
    assert!(
        !response["response"].to_string().contains("QUJDRA=="),
        "text response must not embed image bytes"
    );
}

#[test]
fn google_interactions_tool_result_blocks_wire_image_items() {
    let context = ctx(
        ApiType::GoogleInteractions,
        "gemini-4-neon",
        "https://generativelanguage.googleapis.com/v1beta",
    );
    let req = ChatRequest::new(
        "gemini-4-neon",
        vec![multimodal_tool_message("call_1", "browser_screenshot")],
    );
    let prepared = build_request(&context, &req).unwrap();
    let input = prepared.body["input"].as_array().expect("input array");
    let item = input
        .iter()
        .find(|item| item["type"] == "function_result")
        .expect("function_result item");
    assert_eq!(item["call_id"], "call_1");
    assert_eq!(item["name"], "browser_screenshot");
    assert_eq!(
        item["result"],
        json!([
            {"type": "text", "text": "meta"},
            {"type": "image", "mime_type": "image/png", "data": "QUJDRA=="}
        ])
    );
}

#[test]
fn openai_chat_tool_result_blocks_degrade_media_to_placeholder_text() {
    let context = ctx(
        ApiType::OpenAiChatCompletions,
        "gpt-test",
        "https://api.openai.test/v1/",
    );
    let req = ChatRequest::new(
        "gpt-test",
        vec![multimodal_tool_message("call_1", "browser_screenshot")],
    );
    let prepared = build_request(&context, &req).unwrap();
    let messages = prepared.body["messages"].as_array().expect("messages");
    let tool_message = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool message");
    assert_eq!(tool_message["tool_call_id"], "call_1");
    assert_eq!(tool_message["content"], "meta\n\n[Attached image/png]");
    assert!(
        !prepared.body.to_string().contains("QUJDRA=="),
        "chat tool role cannot carry image bytes; must not leak base64"
    );
}
