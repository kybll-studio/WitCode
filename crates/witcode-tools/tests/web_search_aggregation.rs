//! Fixture-driven parser tests for the native search aggregation tools.
//!
//! Fixtures live in `test/fixtures/search-aggregation/` and are modeled on the
//! MIT upstream `ZCode-Search-Aggregation` selectors (see that folder's
//! README). No test in this file touches the network; real-network checks are
//! marked `#[ignore]` below and run explicitly with
//! `cargo test -p witcode-tools --test web_search_aggregation -- --ignored`.

use serde_json::json;
use witcode_tools::{
    normalize_result_url, parse_engine_body, Engine, ParsedResult, SearchEnginesHandler,
    ToolContext, ToolError, ToolHandler, WebSearchAggregateConfig, WebSearchAggregateHandler,
    WebSearchProxyMode,
};

fn assertions(engine: Engine, body: &str) -> Vec<ParsedResult> {
    parse_engine_body(engine, body)
}

fn assert_row(row: &ParsedResult, title: &str, url: &str, snippet: &str) {
    assert_eq!(row.title, title, "title");
    assert_eq!(row.url, url, "url");
    assert_eq!(row.snippet, snippet, "snippet");
}

#[test]
fn parses_two_baidu_fixtures() {
    let rows = assertions(
        Engine::Baidu,
        include_str!("../../../test/fixtures/search-aggregation/baidu/basic.html"),
    );
    assert_eq!(rows.len(), 2);
    assert_row(
        &rows[0],
        "Rust 学习 & 入门",
        "https://www.rust-lang.org/learn",
        "Rust 是一门<系统编程>语言，强调内存安全。",
    );
    assert_row(
        &rows[1],
        "示例文档 第二篇",
        "https://example.org/docs/baidu-two",
        "第二篇结果的摘要。",
    );

    let rows = assertions(
        Engine::Baidu,
        include_str!("../../../test/fixtures/search-aggregation/baidu/content-right.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "相对链接结果",
        "https://www.baidu.com/link?url=relative-baidu",
        "来自 content-right 的摘要文本。",
    );
}

#[test]
fn parses_two_bing_rss_fixtures() {
    let rows = assertions(
        Engine::Bing,
        include_str!("../../../test/fixtures/search-aggregation/bing/basic.rss"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "Rust Programming Language",
        "https://www.rust-lang.org/",
        "A language empowering everyone to build reliable software.",
    );

    let rows = assertions(
        Engine::Bing,
        include_str!("../../../test/fixtures/search-aggregation/bing/cdata.rss"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "Rust & WebAssembly",
        "https://example.com/bing/rust-wasm?x=1&y=2",
        "Compile Rust to Wasm <today>.",
    );
}

#[test]
fn parses_two_360_fixtures() {
    let rows = assertions(
        Engine::So,
        include_str!("../../../test/fixtures/search-aggregation/so/basic.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "360 结果一",
        "https://example.com/so-one",
        "360 摘要一 & 说明。",
    );

    let rows = assertions(
        Engine::So,
        include_str!("../../../test/fixtures/search-aggregation/so/relative.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "360 结果二",
        "https://example.com/so-two",
        "360 第二条结果的富摘要。",
    );
}

#[test]
fn parses_two_sogou_fixtures() {
    let rows = assertions(
        Engine::Sogou,
        include_str!("../../../test/fixtures/search-aggregation/sogou/basic.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "搜狗结果一",
        "https://www.sogou.com/link?url=sogou-redir",
        "搜狗摘要一，包含 & 实体。",
    );

    let rows = assertions(
        Engine::Sogou,
        include_str!("../../../test/fixtures/search-aggregation/sogou/str-info.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "搜狗结果二",
        "https://example.com/sogou-two",
        "搜狗第二条结果的摘要。",
    );
}

#[test]
fn parses_two_github_fixtures() {
    let rows = assertions(
        Engine::Github,
        include_str!("../../../test/fixtures/search-aggregation/github/basic.json"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "rust-lang/rust",
        "https://github.com/rust-lang/rust",
        "Empowering everyone to build reliable and efficient software. · ⭐ 100000 · Rust",
    );

    let rows = assertions(
        Engine::Github,
        include_str!("../../../test/fixtures/search-aggregation/github/no-description.json"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "example/no-readme",
        "https://github.com/example/no-readme",
        "(no description) · ⭐ 0",
    );
}

#[test]
fn parses_two_google_news_fixtures() {
    let rows = assertions(
        Engine::Google,
        include_str!("../../../test/fixtures/search-aggregation/google/news.rss"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "Rust 1.90 released",
        "https://news.example.com/rust-1-90",
        "Source: Example News · Date: 2024-01-02",
    );

    let rows = assertions(
        Engine::Google,
        include_str!("../../../test/fixtures/search-aggregation/google/news-entities.rss"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "Rust & C++ interop",
        "https://news.example.com/rust-cpp",
        "Source: Tech Daily · Date: 2024-01-03",
    );
}

#[test]
fn parses_two_yahoo_fixtures() {
    let rows = assertions(
        Engine::Yahoo,
        include_str!("../../../test/fixtures/search-aggregation/yahoo/basic.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "Yahoo 结果一",
        "https://example.com/yahoo-one",
        "Yahoo 摘要一。",
    );

    let rows = assertions(
        Engine::Yahoo,
        include_str!("../../../test/fixtures/search-aggregation/yahoo/paragraph.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "Yahoo 结果二",
        "https://example.com/yahoo-two",
        "Yahoo 第二条结果的段落摘要。",
    );
}

#[test]
fn parses_two_duckduckgo_fixtures() {
    let rows = assertions(
        Engine::DuckDuckGo,
        include_str!("../../../test/fixtures/search-aggregation/ddg/basic.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "DDG 结果一",
        "https://example.com/ddg-one",
        "DDG 摘要一。",
    );

    let rows = assertions(
        Engine::DuckDuckGo,
        include_str!("../../../test/fixtures/search-aggregation/ddg/absolute.html"),
    );
    assert_eq!(rows.len(), 1);
    assert_row(
        &rows[0],
        "DDG 结果二",
        "https://example.com/ddg-two",
        "DDG 第二条摘要。",
    );
}

#[test]
fn drops_javascript_and_data_urls() {
    let html = r#"<a class="result__a" href="javascript:alert(1)">x</a>
<a class="result__snippet">s</a>"#;
    assert!(parse_engine_body(Engine::DuckDuckGo, html).is_empty());
}

#[test]
fn normalizes_urls_for_cross_engine_dedupe() {
    assert_eq!(
        normalize_result_url(
            "HTTPS://Example.COM:443/page/?utm_source=a&fbclid=b&gclid=c&id=2#top"
        ),
        "https://example.com/page?id=2"
    );
    assert_eq!(
        normalize_result_url("http://Example.com/path/"),
        "http://example.com/path"
    );
    assert_eq!(
        normalize_result_url("not a url"),
        "not a url",
        "unparseable values degrade to a lowercase key"
    );
}

#[test]
fn settings_snapshot_parses_config_values() {
    let raw = json!({
        "webSearchAggregateEnabled": false,
        "webSearchAggregateTimeoutMs": 24000,
        "webSearchAggregateProxyMode": "manual",
        "webSearchAggregateProxyUrl": " http://127.0.0.1:7890 ",
        "webSearchAggregateEngines": ["bing", "so360", "nope", "ddg", "bing"]
    });
    let settings = raw.as_object().unwrap();
    let config = WebSearchAggregateConfig::from_settings(settings);
    assert!(!config.enabled);
    assert_eq!(config.timeout_ms, 24000);
    assert_eq!(config.proxy_mode, WebSearchProxyMode::Manual);
    assert_eq!(config.proxy_url.as_deref(), Some("http://127.0.0.1:7890"));
    assert_eq!(config.engines, vec!["bing", "so", "ddg"]);

    let defaults = WebSearchAggregateConfig::default();
    assert!(defaults.enabled);
    assert_eq!(defaults.timeout_ms, 15000);
    assert_eq!(defaults.proxy_mode, WebSearchProxyMode::Auto);
    assert_eq!(
        defaults.engines,
        vec!["baidu", "bing", "so", "sogou", "github"]
    );
}

#[tokio::test]
async fn disabled_config_fails_closed_without_starting_requests() {
    let dir = std::env::temp_dir();
    let mut context = ToolContext::new(dir.clone(), dir, "session-search");
    context.ports.web_search_aggregate = Some(WebSearchAggregateConfig {
        enabled: false,
        ..Default::default()
    });
    let error = WebSearchAggregateHandler
        .handle(json!({"query": "rust"}), &context)
        .await
        .unwrap_err();
    match error {
        ToolError::Core(core) => {
            assert_eq!(core.code.as_deref(), Some("web_search_aggregate_disabled"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn search_engines_default_reads_cache_without_network() {
    let dir = std::env::temp_dir();
    let context = ToolContext::new(dir.clone(), dir, "session-search");
    let output = SearchEnginesHandler
        .handle(json!({}), &context)
        .await
        .unwrap();
    assert_eq!(output["enabled"], true);
    assert_eq!(output["probed"], false);
    let engines = output["engines"].as_array().unwrap();
    assert_eq!(engines.len(), 8);
    assert!(engines
        .iter()
        .any(|engine| engine["id"] == "ddg" && engine["needsProxy"] == true));
    assert!(engines
        .iter()
        .any(|engine| engine["id"] == "baidu" && engine["needsProxy"] == false));
}

#[tokio::test]
async fn search_engines_probe_is_skipped_when_disabled() {
    let dir = std::env::temp_dir();
    let mut context = ToolContext::new(dir.clone(), dir, "session-search");
    context.ports.web_search_aggregate = Some(WebSearchAggregateConfig {
        enabled: false,
        ..Default::default()
    });
    let output = SearchEnginesHandler
        .handle(json!({"probe": true}), &context)
        .await
        .unwrap();
    assert_eq!(output["enabled"], false);
    assert_eq!(output["probed"], false);
    assert!(output["probeSkipped"].is_string());
    let engines = output["engines"].as_array().unwrap();
    assert_eq!(engines.len(), 8);
}

/// Real-network smoke test, never run by default:
/// `cargo test -p witcode-tools --test web_search_aggregation -- --ignored --nocapture`
#[tokio::test]
#[ignore = "requires real network access; run explicitly"]
async fn real_network_aggregate_smoke() {
    let dir = std::env::temp_dir();
    let mut context = ToolContext::new(dir.clone(), dir, "session-search");
    context.ports.web_search_aggregate = Some(WebSearchAggregateConfig {
        proxy_mode: WebSearchProxyMode::Off,
        timeout_ms: 20000,
        engines: vec!["baidu".into(), "bing".into()],
        ..Default::default()
    });
    let output = WebSearchAggregateHandler
        .handle(
            json!({"query": "rust", "maxResults": 3, "force": true}),
            &context,
        )
        .await
        .unwrap();
    println!("{}", serde_json::to_string_pretty(&output).unwrap());
    assert!(output["engines"].is_array());
}
