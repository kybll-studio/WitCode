//! `provider-settings.testModelConnectivity` real connectivity probe.
//!
//! Mirrors the upstream eligibility gate from `providerFacadeServices.ts` and
//! performs a real streaming request through [`witcode_provider::ProviderClient`]
//! with the same probe messages and option selection used by the formal model
//! execution chain. No fake success is produced: every transport, HTTP or
//! stream failure is reported as `{ success: false, error: { message } }`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use witcode_provider::{
    ApiType, ChatRequest, ModelConfig, ModelInputMessage, ModelOptions, ProviderClient, StreamEvent,
};

use crate::runtime::ProviderRuntime;

const PROBE_SYSTEM_PROMPT: &str = "You are WitCode connectivity probe.";
const PROBE_USER_PROMPT: &str = "hi";
const PROBE_MAX_OUTPUT_TOKENS_CAP: u64 = 512;
const PROBE_STREAM_IDLE_TIMEOUT_MS: u64 = 30_000;
const PROBE_TIMEOUT_SECS: u64 = 60;

/// Parsed `ProviderSettingsConnectivityRequest` input.
#[derive(Debug, Clone)]
pub struct ConnectivityTestInput {
    pub workspace_path: Option<String>,
    pub workspace_identity: Option<String>,
    pub provider_id: String,
    pub model_id: String,
}

fn unavailable(code: &str) -> Value {
    let message = if code == "provider-unavailable" {
        "This provider is currently unavailable for connectivity testing."
    } else {
        "This model is currently unavailable for connectivity testing."
    };
    json!({
        "success": false,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn execution_failure(message: impl Into<String>) -> Value {
    json!({
        "success": false,
        "error": {
            "message": message.into(),
        }
    })
}

fn headers_from_config(config: &serde_json::Map<String, Value>) -> BTreeMap<String, String> {
    config
        .get("api")
        .and_then(Value::as_object)
        .and_then(|api| api.get("headers"))
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Runs the connectivity test against the current published registry snapshot.
pub async fn run_connectivity_test(
    runtime: &Arc<ProviderRuntime>,
    input: &ConnectivityTestInput,
) -> Result<Value, String> {
    let snapshot = runtime.ensure_started().await?;

    let provider = snapshot
        .resolution
        .resolved_providers
        .iter()
        .filter(|provider| {
            provider.config.get("visibility").and_then(Value::as_str) != Some("hidden")
        })
        .find(|provider| provider.provider_id == input.provider_id);
    let model = provider.and_then(|provider| {
        provider
            .models
            .iter()
            .find(|model| model.model_id == input.model_id)
    });
    let provider_executable = snapshot
        .resolution
        .registry_providers
        .iter()
        .any(|registry| registry.provider_id == input.provider_id);

    let unavailable_code = match (provider, model) {
        (None, _) => Some("provider-unavailable"),
        (Some(provider), _) if !provider.enabled => Some("provider-unavailable"),
        (Some(_), None) => Some("model-unavailable"),
        (Some(_), Some(model)) if !model.enabled || !model.issues.is_empty() => {
            Some("model-unavailable")
        }
        (Some(_), Some(_)) if !provider_executable => Some("provider-unavailable"),
        (Some(_), Some(model)) if !model.executable => Some("model-unavailable"),
        _ => None,
    };
    if let Some(code) = unavailable_code {
        return Ok(unavailable(code));
    }
    let provider = provider.expect("eligible provider");
    let model = model.expect("eligible model");

    let provider_config = &provider.config;
    let api = provider_config.get("api").and_then(Value::as_object);
    let api_type_name = api
        .and_then(|api| api.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(api_type) = ApiType::parse(api_type_name) else {
        return Ok(execution_failure(format!(
            "不支持的 API 类型: {api_type_name}"
        )));
    };
    let base_url = api
        .and_then(|api| api.get("baseUrl"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let model_config: ModelConfig =
        match serde_json::from_value(Value::Object(model.config.clone())) {
            Ok(config) => config,
            Err(error) => {
                return Ok(execution_failure(format!("无法解析模型配置: {error}")));
            }
        };
    let reasoning_level = model_config
        .option_specs
        .as_ref()
        .and_then(|specs| specs.reasoning_level.as_ref())
        .and_then(|spec| spec.values.as_ref())
        .and_then(|values| values.first())
        .cloned();
    let max_output_tokens = model_config
        .option_specs
        .as_ref()
        .and_then(|specs| specs.max_output_tokens.as_ref())
        .and_then(|spec| spec.max)
        .map(|max| max.min(PROBE_MAX_OUTPUT_TOKENS_CAP) as u32);
    let api_key = provider_config
        .get("access")
        .and_then(Value::as_object)
        .and_then(|access| access.get("apiKey"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let headers = headers_from_config(provider_config);

    let mut client = ProviderClient::new(api_type, input.model_id.clone(), base_url, model_config)
        .with_provider_id(input.provider_id.clone())
        .with_options(ModelOptions {
            reasoning_level,
            max_output_tokens,
        })
        .with_stream_idle_timeout_ms(PROBE_STREAM_IDLE_TIMEOUT_MS);
    if let Some(api_key) = api_key {
        client = client.with_api_key(api_key);
    }
    if !headers.is_empty() {
        client = client.with_headers(headers);
    }

    let request = ChatRequest::new(
        input.model_id.clone(),
        vec![
            ModelInputMessage::system(PROBE_SYSTEM_PROMPT),
            ModelInputMessage::user(PROBE_USER_PROMPT),
        ],
    );
    let probe = async move {
        let stream = client.stream(&request).await?;
        stream.collect_events().await
    };
    match tokio::time::timeout(Duration::from_secs(PROBE_TIMEOUT_SECS), probe).await {
        Err(_) => Ok(execution_failure("模型连通性测试超时")),
        Ok(Err(error)) => Ok(execution_failure(error.to_string())),
        Ok(Ok(events)) => {
            let finished = events
                .iter()
                .any(|event| matches!(event, StreamEvent::Finish { .. }));
            if finished {
                Ok(json!({ "success": true }))
            } else {
                Ok(execution_failure("模型连通性测试流在 finish 事件前结束"))
            }
        }
    }
}
