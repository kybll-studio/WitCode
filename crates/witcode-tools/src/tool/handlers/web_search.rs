//! Native multi-engine web search aggregation (`WebSearchAggregate`) and engine
//! status (`SearchEngines`).
//!
//! This is a Rust-native replacement for the MIT `ZCode-Search-Aggregation`
//! upstream plugin: no Node sidecar, no Electron injection. It follows the
//! existing tool pipeline (permission/approval, cancellation, output limits)
//! and only emits `http`/`https` result URLs.
//!
//! Layout:
//! - [`parse`] pure engine parsers (regex + RSS + GitHub JSON)
//! - [`http`] client construction, local proxy probe and bounded response read
//! - [`engine`] one-engine execution and structured failure classification
//! - [`aggregate`] concurrency, de-duplication, both output views, health cache

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError};
use crate::tool::context::ToolContext;
use crate::tool::ports::{
    WebSearchAggregateConfig, DEFAULT_WEB_SEARCH_ENGINE_IDS, WEB_SEARCH_ENGINE_IDS,
};
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
    ToolRuntimePermissionCapability,
};

use super::support::{
    check_allowed_fields, configuration_error_code, handler_failure, with_timeout, PermBuilder,
};

mod aggregate;
mod engine;
mod http;
mod parse;

pub use aggregate::{normalize_result_url, AggregateGroup};
pub use parse::{parse_engine_body, Engine, ParsedResult};

pub const WEB_SEARCH_AGGREGATE_TOOL_NAME: &str = "WebSearchAggregate";
pub const SEARCH_ENGINES_TOOL_NAME: &str = "SearchEngines";
pub const WEB_SEARCH_AGGREGATE_ALIAS: &str = "web_search";
pub const SEARCH_ENGINES_ALIAS: &str = "search_engines";

const DEFAULT_MAX_RESULTS: usize = 8;
const MAX_QUERY_CHARS: usize = 512;
const PROBE_QUERY: &str = "witcode";

// -----------------------------------------------
// Input parsing
// -----------------------------------------------

#[derive(Debug)]
struct AggregateInput {
    query: String,
    engines: Option<Vec<Engine>>,
    group: AggregateGroup,
    max_results: usize,
    force: bool,
}

fn parse_aggregate_input(input: &Value) -> Result<AggregateInput, String> {
    check_allowed_fields(input, &["query", "engines", "group", "maxResults", "force"])?;
    let object = input.as_object().expect("checked object");
    let query = object
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| "`query` must be a string".to_string())?
        .trim()
        .to_string();
    if query.is_empty() {
        return Err("`query` must not be empty".to_string());
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(format!(
            "`query` must be at most {MAX_QUERY_CHARS} characters"
        ));
    }

    let engines = match object.get("engines") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut resolved: Vec<Engine> = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err("`engines` must be an array of engine id strings".to_string());
                };
                let Some(engine) = Engine::from_id(text) else {
                    return Err(format!(
                        "Unknown engine id `{}`; known ids: {}",
                        text.trim(),
                        WEB_SEARCH_ENGINE_IDS.join(", ")
                    ));
                };
                if !resolved.contains(&engine) {
                    resolved.push(engine);
                }
            }
            (!resolved.is_empty()).then_some(resolved)
        }
        Some(_) => return Err("`engines` must be an array of engine id strings".to_string()),
    };

    let group = match object.get("group") {
        None | Some(Value::Null) => AggregateGroup::Interleave,
        Some(Value::String(value)) if value == "engine" => AggregateGroup::Engine,
        Some(Value::String(value)) if value == "interleave" => AggregateGroup::Interleave,
        Some(_) => {
            return Err("`group` must be `engine` or `interleave`".to_string());
        }
    };

    let max_results = match object.get("maxResults") {
        None | Some(Value::Null) => DEFAULT_MAX_RESULTS,
        Some(Value::Number(number)) => {
            let value = number
                .as_u64()
                .ok_or_else(|| "`maxResults` must be an integer between 1 and 20".to_string())?;
            if !(1..=20).contains(&value) {
                return Err("`maxResults` must be an integer between 1 and 20".to_string());
            }
            value as usize
        }
        Some(_) => return Err("`maxResults` must be an integer between 1 and 20".to_string()),
    };

    let force = match object.get("force") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err("`force` must be a boolean".to_string()),
    };

    Ok(AggregateInput {
        query,
        engines,
        group,
        max_results,
        force,
    })
}

fn parse_search_engines_input(input: &Value) -> Result<bool, String> {
    check_allowed_fields(input, &["probe"])?;
    let object = input.as_object().expect("checked object");
    match object.get("probe") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err("`probe` must be a boolean".to_string()),
    }
}

fn validate_aggregate_input(input: &Value) -> Result<(), crate::error::ToolHandlerFailure> {
    parse_aggregate_input(input)
        .map(|_| ())
        .map_err(|message| crate::error::ToolHandlerFailure::new(1, message))
}

fn validate_engines_input(input: &Value) -> Result<(), crate::error::ToolHandlerFailure> {
    parse_search_engines_input(input)
        .map(|_| ())
        .map_err(|message| crate::error::ToolHandlerFailure::new(1, message))
}

fn cancel_error(code: &str, message: &str) -> ToolError {
    ToolError::Core(CoreError::new(CoreErrorType::ToolCancelled, message).code(code))
}

fn configured_engines(config: &WebSearchAggregateConfig) -> Vec<Engine> {
    let mut engines: Vec<Engine> = config
        .engines
        .iter()
        .filter_map(|id| Engine::from_id(id))
        .collect();
    if engines.is_empty() {
        engines = DEFAULT_WEB_SEARCH_ENGINE_IDS
            .iter()
            .filter_map(|id| Engine::from_id(id))
            .collect();
    }
    if engines.is_empty() {
        engines = Engine::ALL.to_vec();
    }
    engines
}

// -----------------------------------------------
// WebSearchAggregate handler
// -----------------------------------------------

pub struct WebSearchAggregateHandler;

#[async_trait]
impl ToolHandler for WebSearchAggregateHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed =
            parse_aggregate_input(&input).map_err(|message| handler_failure(1, message))?;
        let config = context
            .ports
            .web_search_aggregate
            .clone()
            .unwrap_or_default();
        if !config.enabled {
            return Err(configuration_error_code(
                "web_search_aggregate_disabled",
                "WebSearchAggregate is disabled by the `webSearchAggregateEnabled` setting",
            ));
        }
        let engines = parsed
            .engines
            .unwrap_or_else(|| configured_engines(&config));
        if engines.is_empty() {
            return Err(configuration_error_code(
                "web_search_aggregate_no_engines",
                "No usable search engine is configured (webSearchAggregateEngines is empty)",
            ));
        }
        let (client, proxy) = http::build_client(&config)
            .await
            .map_err(|message| configuration_error_code("web_search_aggregate_config", message))?;
        let options = aggregate::AggregateOptions {
            query: &parsed.query,
            engines,
            group: parsed.group,
            max_results: parsed.max_results,
            force: parsed.force,
            proxy: proxy.as_deref(),
        };
        tokio::select! {
            _ = context.cancel.cancelled() => Err(cancel_error(
                "web_search_aggregate_cancelled",
                "WebSearchAggregate was cancelled",
            )),
            output = aggregate::run_aggregate(&client, &config, &options) => Ok(output),
        }
    }
}

pub fn format_web_search_aggregate_model_content(output: &Value) -> String {
    let query = output.get("query").and_then(Value::as_str).unwrap_or("");
    let mut lines = vec![format!("# Web search: {query}")];
    let engines = output
        .get("engines")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let ok_engines = engines
        .iter()
        .filter(|engine| engine.get("status").and_then(Value::as_str) == Some("ok"))
        .count();
    let errors = engines
        .iter()
        .filter(|engine| engine.get("status").and_then(Value::as_str) == Some("error"))
        .count();
    let skipped = engines
        .iter()
        .filter(|engine| engine.get("status").and_then(Value::as_str) == Some("skipped"))
        .count();
    let result_count = output
        .get("resultCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let duration = output
        .get("durationMs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let proxy = output.get("proxy").and_then(Value::as_str);
    lines.push(format!(
        "{ok_engines} engine(s) returned results · {result_count} result(s) · {:.1}s · {}",
        duration as f64 / 1000.0,
        proxy
            .map(|proxy| format!("proxy {proxy}"))
            .unwrap_or_else(|| "direct".to_string())
    ));
    if let Some(duplicates) = output.get("duplicatesRemoved").and_then(Value::as_u64) {
        if duplicates > 0 {
            lines.push(format!(
                "{duplicates} duplicate URL(s) removed across engines"
            ));
        }
    }
    lines.push(String::new());

    let group = output
        .get("group")
        .and_then(Value::as_str)
        .unwrap_or("interleave");
    if group == "engine" {
        for group_value in output
            .get("grouped")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let label = group_value
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("Engine");
            let duration = group_value
                .get("durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let results = group_value
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            lines.push(format!(
                "## {label} ({} result(s), {:.1}s)",
                results.len(),
                duration as f64 / 1000.0
            ));
            for (index, result) in results.iter().enumerate() {
                lines.push(format_result_line(index + 1, result, false));
            }
            lines.push(String::new());
        }
    } else {
        for (index, result) in output
            .get("interleaved")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            lines.push(format_result_line(index + 1, result, true));
        }
        lines.push(String::new());
    }

    if errors > 0 || skipped > 0 {
        lines.push("## Engine status".to_string());
        for engine in &engines {
            let Some(status) = engine.get("status").and_then(Value::as_str) else {
                continue;
            };
            if status == "ok" {
                continue;
            }
            let label = engine
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("Engine");
            let error = engine
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unavailable");
            match engine.get("errorType").and_then(Value::as_str) {
                Some(kind) => lines.push(format!("- {label} ({kind}): {error}")),
                None => lines.push(format!("- {label}: {error}")),
            }
        }
        lines.push(String::new());
    }

    if result_count == 0 {
        lines.push(
            "No engine returned results. The query may be too narrow, the network may be restricted, or the engines may be rate-limiting this host."
                .to_string(),
        );
    }
    lines.join("\n").trim_end().to_string()
}

fn format_result_line(index: usize, result: &Value, with_engine: bool) -> String {
    let title = result
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Untitled");
    let url = result.get("url").and_then(Value::as_str).unwrap_or("");
    let engine = result.get("engineLabel").and_then(Value::as_str);
    let mut line = format!("{index}. [{title}]({url})");
    if with_engine {
        if let Some(engine) = engine {
            line.push_str(&format!(" — {engine}"));
        }
    }
    let snippet = result.get("snippet").and_then(Value::as_str).unwrap_or("");
    if !snippet.is_empty() {
        line.push('\n');
        line.push_str("   ");
        line.push_str(snippet);
    }
    line
}

pub fn create_web_search_aggregate_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        WEB_SEARCH_AGGREGATE_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::Network,
        RiskLevel::Medium,
        true,
    )
    .description(
        "Searches multiple engines in parallel (Baidu, Bing, 360, Sogou, GitHub, Google News, Yahoo, DuckDuckGo) and merges/deduplicates the results.\n\n- `engines` restricts the fan-out; default: Baidu, Bing, 360, Sogou, GitHub.\n- `group=interleave` (default) round-robins results; `group=engine` groups them per engine.\n- Results include the engine, duration and a structured failure type for engines that failed (`timeout`, `unreachable`, `blocked`, `http_status`, `parse_failed`).\n- Recently failed engines are skipped for 10 minutes; pass `force=true` to retry them.\n- Only http/https result URLs are returned; proxy settings come from the app settings, not tool input.",
    )
    .search_hint("search multiple engines in parallel and aggregate results")
    .timeout_ms(65_000)
    .max_output_bytes(60_000);
    let permission = PermBuilder::new(
        "websearch.aggregate",
        "WebSearchAggregate performs read-only outbound GET requests to multiple search engines",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Network)
    .needs_approval(true)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
        ToolPermissionPatternSource::Network,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::Network])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "minLength": 1,
                "maxLength": 512,
                "description": "Search query (Chinese or English)"
            },
            "engines": {
                "type": "array",
                "items": {
                    "type": "string",
                    "enum": WEB_SEARCH_ENGINE_IDS
                },
                "description": "Optional engine subset; defaults to the engines configured in settings"
            },
            "group": {
                "type": "string",
                "enum": ["engine", "interleave"],
                "default": "interleave",
                "description": "`engine` groups results by engine; `interleave` round-robins them"
            },
            "maxResults": {
                "type": "integer",
                "minimum": 1,
                "maximum": 20,
                "default": 8,
                "description": "Maximum results per engine"
            },
            "force": {
                "type": "boolean",
                "default": false,
                "description": "Ignore the 10-minute recently-unreachable cache and retry every engine"
            }
        },
        "required": ["query"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Search multiple engines in parallel and aggregate/deduplicate the results",
            permission,
            Arc::new(WebSearchAggregateHandler),
            schema,
        ),
        65_000,
        Some(65_000),
    );
    spec.aliases = vec![WEB_SEARCH_AGGREGATE_ALIAS.to_string()];
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_aggregate_input(input)));
    spec.format_model_content = Some(Arc::new(format_web_search_aggregate_model_content));
    spec
}

// -----------------------------------------------
// SearchEngines handler
// -----------------------------------------------

pub struct SearchEnginesHandler;

#[async_trait]
impl ToolHandler for SearchEnginesHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let probe =
            parse_search_engines_input(&input).map_err(|message| handler_failure(1, message))?;
        let config = context
            .ports
            .web_search_aggregate
            .clone()
            .unwrap_or_default();
        let configured = configured_engines(&config);
        let mut statuses: Vec<Value> = Vec::new();
        let mut proxy_actual: Option<String> = None;
        let mut probed = false;

        if probe && config.enabled {
            let (client, proxy) = http::build_client(&config).await.map_err(|message| {
                configuration_error_code("web_search_aggregate_config", message)
            })?;
            proxy_actual = proxy;
            probed = true;
            let mut join_set = tokio::task::JoinSet::new();
            for engine in Engine::ALL {
                let client = client.clone();
                let timeout_ms = config.timeout_ms.min(10_000);
                join_set.spawn(async move {
                    engine::run_engine(&client, engine, PROBE_QUERY, 2, timeout_ms).await
                });
            }
            let collect = async {
                while let Some(joined) = join_set.join_next().await {
                    if let Ok(outcome) = joined {
                        aggregate::record_outcome(&outcome);
                    }
                }
            };
            let deadline = config.timeout_ms.saturating_add(2_000);
            if tokio::time::timeout(Duration::from_millis(deadline), collect)
                .await
                .is_err()
            {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
            }
        }

        for engine in Engine::ALL {
            let mut entry = json!({
                "id": engine.id(),
                "label": engine.label(),
                "region": engine.region(),
                "needsProxy": engine.needs_proxy(),
                "default": configured.contains(&engine),
            });
            let object = entry.as_object_mut().expect("object");
            let failure_age = aggregate::cache_age(engine);
            let success_age = aggregate::success_age(engine);
            if let Some(age) = failure_age {
                object.insert("status".into(), json!("unavailable"));
                object.insert("cached".into(), json!(true));
                object.insert(
                    "error".into(),
                    json!(format!(
                        "recently unreachable ({}s ago); probe:true retries immediately",
                        age.as_secs()
                    )),
                );
            } else if let Some(age) = success_age {
                object.insert("status".into(), json!("ok"));
                object.insert("lastSuccessSecondsAgo".into(), json!(age.as_secs()));
            } else {
                object.insert("status".into(), json!("unknown"));
            }
            statuses.push(entry);
        }

        let mut output = json!({
            "enabled": config.enabled,
            "probed": probed,
            "probeRequested": probe,
            "proxyMode": config.proxy_mode.as_str(),
            "proxy": proxy_actual,
            "configuredEngines": config.engines,
            "engines": statuses,
        });
        if probe && !config.enabled {
            output["probeSkipped"] =
                json!("WebSearchAggregate is disabled by webSearchAggregateEnabled=false");
        }
        Ok(output)
    }
}

pub fn format_search_engines_model_content(output: &Value) -> String {
    let probed = output
        .get("probed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enabled = output
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut lines = vec![format!(
        "# Search engines ({})",
        if probed {
            "live probe"
        } else {
            "cached status"
        }
    )];
    if !enabled {
        lines.push(
            "WebSearchAggregate is disabled in settings (`webSearchAggregateEnabled=false`)."
                .to_string(),
        );
    }
    lines.push(format!(
        "Proxy mode: `{}`{}",
        output
            .get("proxyMode")
            .and_then(Value::as_str)
            .unwrap_or("auto"),
        output
            .get("proxy")
            .and_then(Value::as_str)
            .map(|proxy| format!(" · proxy {proxy}"))
            .unwrap_or_else(|| " · direct".to_string())
    ));
    for region in ["cn", "global"] {
        lines.push(String::new());
        lines.push(if region == "cn" {
            "## Mainland engines (direct)".to_string()
        } else {
            "## Overseas engines (usually need a proxy)".to_string()
        });
        for engine in output
            .get("engines")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if engine.get("region").and_then(Value::as_str) != Some(region) {
                continue;
            }
            let label = engine.get("label").and_then(Value::as_str).unwrap_or("?");
            let id = engine.get("id").and_then(Value::as_str).unwrap_or("?");
            let status = engine
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let state = match status {
                "ok" => "available".to_string(),
                "unavailable" => format!(
                    "unavailable ({})",
                    engine
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("recent failure")
                ),
                _ => "unknown (not probed yet)".to_string(),
            };
            lines.push(format!("- **{label}** (`{id}`): {state}"));
        }
    }
    lines.join("\n")
}

pub fn create_search_engines_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        SEARCH_ENGINES_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::Network,
        RiskLevel::Low,
        false,
    )
    .description(
        "Lists the native search engines, their region and recent reachability.\n\n- Default reads the in-process status cache only (no network requests).\n- `probe=true` sends one lightweight query to every engine and refreshes the status; it requires network approval.\n- Read-only: never changes settings.",
    )
    .search_hint("list search engines and their reachability")
    .timeout_ms(60_000)
    .max_output_bytes(20_000);
    let permission = PermBuilder::new(
        "websearch.engines",
        "SearchEngines lists engine reachability; probe=true performs read-only outbound requests",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Network)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
        ToolPermissionPatternSource::Network,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::Network])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "probe": {
                "type": "boolean",
                "default": false,
                "description": "Send one live probe per engine instead of reading the cache"
            }
        },
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "List native search engines and their recent reachability",
            permission,
            Arc::new(SearchEnginesHandler),
            schema,
        ),
        60_000,
        Some(65_000),
    );
    spec.aliases = vec![SEARCH_ENGINES_ALIAS.to_string()];
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_engines_input(input)));
    spec.resolve_permission_capability = Some(Arc::new(|input, _runtime| {
        if input.get("probe").and_then(Value::as_bool) == Some(true) {
            Some(ToolRuntimePermissionCapability {
                needs_approval: Some(true),
                ..Default::default()
            })
        } else {
            None
        }
    }));
    spec.format_model_content = Some(Arc::new(format_search_engines_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_input_defaults_and_validation() {
        let parsed = parse_aggregate_input(&json!({"query": " rust "})).unwrap();
        assert_eq!(parsed.query, "rust");
        assert!(parsed.engines.is_none());
        assert_eq!(parsed.group, AggregateGroup::Interleave);
        assert_eq!(parsed.max_results, 8);
        assert!(!parsed.force);

        let parsed = parse_aggregate_input(&json!({
            "query": "x",
            "engines": ["baidu", "so360", "duckduckgo", "baidu"],
            "group": "engine",
            "maxResults": 20,
            "force": true
        }))
        .unwrap();
        assert_eq!(
            parsed.engines,
            Some(vec![Engine::Baidu, Engine::So, Engine::DuckDuckGo])
        );
        assert_eq!(parsed.group, AggregateGroup::Engine);

        for (input, message) in [
            (json!({}), "query"),
            (json!({"query": ""}), "empty"),
            (json!({"query": "x".repeat(513)}), "512"),
            (
                json!({"query": "x", "engines": ["unknown"]}),
                "Unknown engine",
            ),
            (json!({"query": "x", "group": "nope"}), "group"),
            (json!({"query": "x", "maxResults": 0}), "maxResults"),
            (json!({"query": "x", "maxResults": 21}), "maxResults"),
            (json!({"query": "x", "force": "yes"}), "force"),
            (json!({"query": "x", "extra": 1}), "Unknown input field"),
        ] {
            let error = parse_aggregate_input(&input).unwrap_err();
            assert!(error.contains(message), "{input:?} -> {error}");
        }
    }

    #[test]
    fn search_engines_input_is_strict() {
        assert!(!parse_search_engines_input(&json!({})).unwrap());
        assert!(parse_search_engines_input(&json!({"probe": true})).unwrap());
        assert!(parse_search_engines_input(&json!({"probe": "yes"})).is_err());
        assert!(parse_search_engines_input(&json!({"force": true})).is_err());
    }

    #[test]
    fn configured_engines_fall_back_to_defaults() {
        let config = WebSearchAggregateConfig {
            engines: Vec::new(),
            ..Default::default()
        };
        assert_eq!(
            configured_engines(&config),
            vec![
                Engine::Baidu,
                Engine::Bing,
                Engine::So,
                Engine::Sogou,
                Engine::Github
            ]
        );
    }

    #[test]
    fn specs_expose_canonical_names_aliases_and_network_permissions() {
        let aggregate = create_web_search_aggregate_tool_spec();
        assert_eq!(aggregate.metadata.name, WEB_SEARCH_AGGREGATE_TOOL_NAME);
        assert_eq!(aggregate.aliases, vec!["web_search".to_string()]);
        assert!(aggregate.metadata.read_only);
        assert!(aggregate.metadata.needs_approval);
        let permission = aggregate.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "websearch.aggregate");
        assert_eq!(permission.side_effect_scope, SideEffectScope::Network);

        let engines = create_search_engines_tool_spec();
        assert_eq!(engines.metadata.name, SEARCH_ENGINES_TOOL_NAME);
        assert_eq!(engines.aliases, vec!["search_engines".to_string()]);
        assert!(engines.metadata.read_only);
        assert!(!engines.metadata.needs_approval);
        let runtime = crate::tool::context::ToolRuntimeContext::default();
        let capability = engines.permission_capability(&json!({"probe": true}), &runtime);
        assert_eq!(capability.needs_approval, Some(true));
        let capability = engines.permission_capability(&json!({}), &runtime);
        assert_eq!(capability.needs_approval, Some(false));
    }

    #[test]
    fn model_content_reports_errors_and_grouped_results() {
        let output = json!({
            "query": "rust",
            "group": "engine",
            "durationMs": 1500,
            "proxy": null,
            "resultCount": 1,
            "duplicatesRemoved": 0,
            "grouped": [{
                "id": "baidu",
                "label": "Baidu",
                "durationMs": 200,
                "results": [{
                    "title": "Rust",
                    "url": "https://www.rust-lang.org/",
                    "snippet": "A language"
                }]
            }],
            "interleaved": [],
            "engines": [
                {"id": "baidu", "label": "Baidu", "status": "ok"},
                {"id": "google", "label": "Google News", "status": "error", "errorType": "unreachable", "error": "connection refused"}
            ]
        });
        let text = format_web_search_aggregate_model_content(&output);
        assert!(text.contains("Rust"));
        assert!(text.contains("Google News (unreachable)"));
        assert!(text.contains("Baidu"));
    }
}
