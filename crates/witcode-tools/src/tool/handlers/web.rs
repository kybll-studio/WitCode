//! WebFetch / WebSearch handlers with real HTTP (reqwest) and strict URL,
//! protocol, redirect and response-size limits. Tests use local TcpListener
//! mock servers (loopback HTTP is permitted only for loopback hosts).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use url::Url;

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::tool::context::ToolContext;
use crate::tool::ports::{WebSearchBackend, WebSearchRequest};
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{
    check_allowed_fields, configuration_error, handler_failure, with_timeout, PermBuilder,
};

// Shared proxy settings module (single source in `witcode-settings`). witcode-tools'
// reqwest build does not enable the `socks` feature, so clients built here
// reject SOCKS proxy URLs with an explicit configuration error.
#[path = "../../../../witcode-settings/src/proxy.rs"]
pub mod proxy;

pub use proxy::{ProxyConfigError, ProxySettings};

pub const WEBFETCH_TOOL_NAME: &str = "WebFetch";
pub const WEBSEARCH_TOOL_NAME: &str = "WebSearch";
const MAX_WEBFETCH_URL_CHARS: usize = 2_000;
const MAX_WEBFETCH_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
const MAX_WEBFETCH_OUTPUT_CHARS: usize = 100_000;
const MAX_WEBFETCH_REDIRECTS: usize = 10;
const WEBFETCH_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_WEBSEARCH_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_WEBSEARCH_MAX_USES: u32 = 8;
const MAX_WEBSEARCH_MAX_USES: u32 = 8;

fn webfetch_error(code: &str, message: impl Into<String>, extra: Value) -> ToolError {
    let mut context = serde_json::Map::new();
    context.insert("webFetchCode".into(), json!(code));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    ToolError::Core(
        CoreError::tool_execution(message.into())
            .code(code)
            .context(Value::Object(context)),
    )
}

fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    match normalized.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => false,
    }
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.octets()[0] == 0
        }
        IpAddr::V6(ip) => {
            ip.is_unspecified()
                || ip.is_unique_local()
                || (ip.segments()[0] & 0xffc0) == 0xfe80
                || ip.is_multicast()
        }
    }
}

struct NormalizedWebFetchUrl {
    url: Url,
}

fn normalize_webfetch_url(raw: &str) -> Result<NormalizedWebFetchUrl, ToolError> {
    if raw.chars().count() > MAX_WEBFETCH_URL_CHARS {
        return Err(webfetch_error(
            "webfetch_invalid_url",
            "URL is too long",
            json!({"maxLength": MAX_WEBFETCH_URL_CHARS, "urlLength": raw.chars().count()}),
        ));
    }
    let trimmed = raw.trim();
    let mut url = Url::parse(trimmed).map_err(|_| {
        webfetch_error(
            "webfetch_invalid_url",
            format!("Invalid URL: {raw}"),
            json!({"url": raw}),
        )
    })?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(webfetch_error(
            "webfetch_unsupported_protocol",
            "WebFetch only supports http and https URLs",
            json!({"protocol": format!("{}:", url.scheme()), "url": raw}),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(webfetch_error(
            "webfetch_credentials_in_url",
            "WebFetch URLs must not include credentials",
            json!({"url": redact_credentials(&url)}),
        ));
    }
    let Some(host) = url.host_str().map(|host| host.to_string()) else {
        return Err(webfetch_error(
            "webfetch_invalid_url",
            "URL must include a hostname",
            json!({"url": url.to_string()}),
        ));
    };
    let loopback = is_loopback_host(&host);
    let literal_ip = host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
        .ok();
    if let Some(ip) = literal_ip {
        if is_private_ip(ip) && !loopback {
            return Err(webfetch_error(
                "webfetch_invalid_url",
                "WebFetch blocks non-public IPv4 hosts",
                json!({"hostname": host, "url": url.to_string()}),
            ));
        }
    } else {
        let lowercase = host.to_ascii_lowercase();
        if lowercase.ends_with(".local") || lowercase.ends_with(".internal") {
            return Err(webfetch_error(
                "webfetch_invalid_url",
                "WebFetch requires a public hostname",
                json!({"hostname": host, "url": url.to_string()}),
            ));
        }
        if !loopback && !lowercase.contains('.') {
            return Err(webfetch_error(
                "webfetch_invalid_url",
                "Invalid URL",
                json!({"hostname": host, "url": url.to_string()}),
            ));
        }
    }
    if url.scheme() == "http" && !loopback {
        url.set_scheme("https").map_err(|_| {
            webfetch_error(
                "webfetch_invalid_url",
                format!("Invalid URL: {raw}"),
                json!({"url": raw}),
            )
        })?;
    }
    Ok(NormalizedWebFetchUrl { url })
}

fn redact_credentials(url: &Url) -> String {
    let mut clone = url.clone();
    let _ = clone.set_username("");
    let _ = clone.set_password(None);
    clone.to_string()
}

fn effective_port(url: &Url) -> String {
    match url.port() {
        Some(port) => port.to_string(),
        None => {
            if url.scheme() == "https" {
                "443".to_string()
            } else {
                "80".to_string()
            }
        }
    }
}

fn same_host_modulo_www(left: &str, right: &str) -> bool {
    let strip = |host: &str| {
        let lower = host.to_ascii_lowercase();
        lower.strip_prefix("www.").unwrap_or(&lower).to_string()
    };
    strip(left) == strip(right)
}

fn is_permitted_redirect(from: &Url, to: &Url) -> bool {
    if !to.username().is_empty() || to.password().is_some() {
        return false;
    }
    let (Some(from_host), Some(to_host)) = (from.host_str(), to.host_str()) else {
        return false;
    };
    if is_loopback_host(from_host) != is_loopback_host(to_host) {
        return false;
    }
    if from.scheme() != to.scheme() || effective_port(from) != effective_port(to) {
        return false;
    }
    if !same_host_modulo_www(from_host, to_host) {
        return false;
    }
    if let Ok(ip) = to_host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
    {
        if is_private_ip(ip) && !is_loopback_host(to_host) {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone)]
struct RedirectRecord {
    from: String,
    to: String,
    status: u16,
}

#[derive(Debug, Clone)]
struct FetchedContent {
    final_url: String,
    status: u16,
    status_text: String,
    content_type: String,
    bytes: usize,
    text: String,
    redirects: Vec<RedirectRecord>,
}

enum FetchOutcome {
    Content(FetchedContent),
    RedirectDetected {
        original_url: String,
        redirect_url: String,
        status: u16,
        status_text: String,
        redirects: Vec<RedirectRecord>,
    },
    HttpError {
        final_url: String,
        status: u16,
        status_text: String,
        retry_after: Option<String>,
        redirects: Vec<RedirectRecord>,
    },
}

fn http_status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        418 => "I'm a teapot",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown Status",
    }
}

fn web_fetch_cache() -> &'static Mutex<HashMap<String, (Instant, FetchedContent)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, FetchedContent)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(url: &str) -> Option<FetchedContent> {
    let mut cache = web_fetch_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((inserted, content)) = cache.get(url) {
        if inserted.elapsed() <= WEBFETCH_CACHE_TTL {
            return Some(content.clone());
        }
        cache.remove(url);
    }
    None
}

fn cache_put(url: &str, content: &FetchedContent) {
    let mut cache = web_fetch_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|_, (inserted, _)| inserted.elapsed() <= WEBFETCH_CACHE_TTL);
    cache.insert(url.to_string(), (Instant::now(), content.clone()));
}

fn strip_tag_block(html: &str, tag: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut result = String::with_capacity(html.len());
    let mut cursor = 0usize;
    while let Some(relative_start) = lower[cursor..].find(&open) {
        let start = cursor + relative_start;
        result.push_str(&html[cursor..start]);
        let after_open = &lower[start..];
        let Some(end_relative) = after_open.find(&close) else {
            return result;
        };
        cursor = start + end_relative + close.len();
    }
    result.push_str(&html[cursor..]);
    result
}

fn decode_entities(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "...")
}

fn html_to_text(html: &str) -> String {
    let mut content = strip_tag_block(html, "script");
    content = strip_tag_block(&content, "style");
    content = strip_tag_block(&content, "noscript");
    let mut output = String::with_capacity(content.len());
    let mut in_tag = false;
    for character in content.chars() {
        match character {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                output.push(' ');
            }
            _ if !in_tag => output.push(character),
            _ => {}
        }
    }
    let decoded = decode_entities(&output);
    let mut lines: Vec<String> = Vec::new();
    for line in decoded.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.trim().is_empty() {
            if lines.last().map(|last| !last.is_empty()).unwrap_or(false) {
                lines.push(String::new());
            }
        } else {
            lines.push(collapsed);
        }
    }
    lines.join("\n").trim().to_string()
}

fn extract_text(content_type: &str, body: &str) -> String {
    let lower = content_type.to_ascii_lowercase();
    if lower.contains("text/html") || lower.contains("application/xhtml") {
        html_to_text(body)
    } else if lower.contains("application/json") || lower.contains("+json") {
        match serde_json::from_str::<Value>(body) {
            Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| body.to_string()),
            Err(_) => body.to_string(),
        }
    } else {
        body.to_string()
    }
}

async fn fetch_url(
    client: &reqwest::Client,
    normalized: &NormalizedWebFetchUrl,
    raw_url: &str,
) -> Result<FetchOutcome, ToolError> {
    let mut current = normalized.url.clone();
    let mut redirects: Vec<RedirectRecord> = Vec::new();
    for _ in 0..=MAX_WEBFETCH_REDIRECTS {
        let response = client.get(current.clone()).send().await.map_err(|error| {
            webfetch_error(
                "webfetch_fetch_failed",
                format!("WebFetch request failed: {error}"),
                json!({"url": current.to_string()}),
            )
        })?;
        let status = response.status();
        let status_code = status.as_u16();
        let status_text = status
            .canonical_reason()
            .map(|text| text.to_string())
            .unwrap_or_else(|| http_status_text(status_code).to_string());
        if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
            else {
                return Err(webfetch_error(
                    "webfetch_missing_redirect_location",
                    "Redirect response is missing a Location header",
                    json!({"url": current.to_string(), "status": status_code}),
                ));
            };
            let target = current.join(location).map_err(|_| {
                webfetch_error(
                    "webfetch_unsafe_redirect",
                    format!("Redirect Location is not a valid URL: {location}"),
                    json!({"location": location, "url": current.to_string()}),
                )
            })?;
            if !is_permitted_redirect(&current, &target) {
                let original_url = current.to_string();
                let redirect_url = target.to_string();
                let redirects_for_output = redirects.clone();
                return Ok(FetchOutcome::RedirectDetected {
                    original_url,
                    redirect_url,
                    status: status_code,
                    status_text,
                    redirects: redirects_for_output,
                });
            }
            if redirects.len() >= MAX_WEBFETCH_REDIRECTS {
                return Err(webfetch_error(
                    "webfetch_too_many_redirects",
                    "WebFetch exceeded the maximum number of redirects",
                    json!({"maxRedirects": MAX_WEBFETCH_REDIRECTS, "url": raw_url}),
                ));
            }
            redirects.push(RedirectRecord {
                from: current.to_string(),
                to: target.to_string(),
                status: status_code,
            });
            current = target;
            continue;
        }
        if status_code >= 400 {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.to_string());
            return Ok(FetchOutcome::HttpError {
                final_url: current.to_string(),
                status: status_code,
                status_text,
                retry_after,
                redirects,
            });
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("text/plain")
            .to_string();
        let mut body: Vec<u8> = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            webfetch_error(
                "webfetch_fetch_failed",
                format!("Failed to read response body: {error}"),
                json!({"url": current.to_string()}),
            )
        })? {
            if body.len() + chunk.len() > MAX_WEBFETCH_RESPONSE_BYTES {
                return Err(webfetch_error(
                    "webfetch_response_too_large",
                    "Response body exceeds the maximum allowed size",
                    json!({"maxBytes": MAX_WEBFETCH_RESPONSE_BYTES, "url": current.to_string()}),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let text_body = String::from_utf8_lossy(&body).to_string();
        let extracted = extract_text(&content_type, &text_body);
        return Ok(FetchOutcome::Content(FetchedContent {
            final_url: current.to_string(),
            status: status_code,
            status_text,
            content_type,
            bytes: body.len(),
            text: extracted,
            redirects,
        }));
    }
    Err(webfetch_error(
        "webfetch_too_many_redirects",
        "WebFetch exceeded the maximum number of redirects",
        json!({"maxRedirects": MAX_WEBFETCH_REDIRECTS, "url": raw_url}),
    ))
}

fn parse_webfetch_input(input: &Value) -> Result<(String, String), String> {
    check_allowed_fields(input, &["url", "prompt"])?;
    let object = input.as_object().expect("checked object");
    let Some(url) = object.get("url").and_then(Value::as_str) else {
        return Err("`url` must be a string".to_string());
    };
    let Some(prompt) = object.get("prompt").and_then(Value::as_str) else {
        return Err("`prompt` must be a string".to_string());
    };
    Ok((url.to_string(), prompt.to_string()))
}

fn validate_webfetch_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    let (url, _) =
        parse_webfetch_input(input).map_err(|message| ToolHandlerFailure::new(1, message))?;
    normalize_webfetch_url(&url).map_err(|error| match error {
        ToolError::Core(core) => ToolHandlerFailure::new(1, core.message),
        ToolError::HandlerFailure(failure) => failure,
    })?;
    Ok(())
}

pub struct WebFetchHandler {
    proxy_settings: Option<ProxySettings>,
}

impl WebFetchHandler {
    /// Creates a handler that resolves persisted proxy settings from the
    /// desktop settings files on each fetch.
    pub fn new() -> Self {
        Self {
            proxy_settings: None,
        }
    }

    /// Creates a handler with explicit proxy settings (tests / host injection).
    pub fn with_proxy_settings(settings: ProxySettings) -> Self {
        Self {
            proxy_settings: Some(settings),
        }
    }

    fn resolve_proxy_settings(&self) -> Result<ProxySettings, ProxyConfigError> {
        match &self.proxy_settings {
            Some(settings) => Ok(settings.clone()),
            None => proxy::load_proxy_settings_from_env(),
        }
    }

    fn build_http_client(&self) -> Result<reqwest::Client, ProxyConfigError> {
        let settings = self.resolve_proxy_settings()?;
        proxy::build_http_client(&settings, false, |builder| {
            builder
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .user_agent("WitCode-WebFetch/4.2")
        })
    }
}

impl Default for WebFetchHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ToolHandler for WebFetchHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let (raw_url, _prompt) =
            parse_webfetch_input(&input).map_err(|message| handler_failure(1, message))?;
        let normalized = normalize_webfetch_url(&raw_url)?;
        let started = Instant::now();
        let cached = cache_get(&raw_url);
        let (outcome, cache_hit) = if let Some(content) = cached {
            (FetchOutcome::Content(content), true)
        } else {
            let client = self.build_http_client().map_err(|error| {
                webfetch_error(
                    "webfetch_proxy_config_error",
                    format!("Failed to build HTTP client: {error}"),
                    json!({}),
                )
            })?;
            let fetched = tokio::select! {
                _ = context.cancel.cancelled() => {
                    return Err(ToolError::Core(CoreError::new(
                        CoreErrorType::ToolCancelled,
                        "WebFetch was cancelled before the page could be processed",
                    ).code("webfetch_cancelled")));
                }
                result = tokio::time::timeout(
                    Duration::from_secs(60),
                    fetch_url(&client, &normalized, &raw_url),
                ) => {
                    match result {
                        Ok(value) => value?,
                        Err(_) => {
                            return Err(webfetch_error(
                                "webfetch_fetch_failed",
                                "WebFetch request timed out after 60s",
                                json!({"url": raw_url}),
                            ));
                        }
                    }
                }
            };
            if let FetchOutcome::Content(content) = &fetched {
                cache_put(&raw_url, content);
            }
            (fetched, false)
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        match outcome {
            FetchOutcome::Content(content) => {
                let mut result = content.text;
                let mut truncated = false;
                if result.chars().count() > MAX_WEBFETCH_OUTPUT_CHARS {
                    result = result.chars().take(MAX_WEBFETCH_OUTPUT_CHARS).collect();
                    truncated = true;
                }
                Ok(json!({
                    "url": raw_url,
                    "finalUrl": content.final_url,
                    "status": content.status,
                    "statusText": content.status_text,
                    "contentType": content.content_type,
                    "bytes": content.bytes,
                    "durationMs": duration_ms,
                    "result": result,
                    "cacheHit": cache_hit,
                    "redirects": content.redirects.iter().map(|redirect| json!({
                        "from": redirect.from,
                        "to": redirect.to,
                        "status": redirect.status,
                    })).collect::<Vec<_>>(),
                    "truncated": truncated,
                }))
            }
            FetchOutcome::RedirectDetected {
                original_url,
                redirect_url,
                status,
                status_text,
                redirects,
            } => {
                let result = [
                    "REDIRECT DETECTED: The URL redirects to a different host.".to_string(),
                    String::new(),
                    format!("Original URL: {original_url}"),
                    format!("Redirect URL: {redirect_url}"),
                    format!("Status: {status} {status_text}"),
                    String::new(),
                    "To complete your request, I need to fetch content from the redirected URL. Please use WebFetch again with these parameters:".to_string(),
                    format!("- url: \"{redirect_url}\""),
                ]
                .join("\n");
                Ok(json!({
                    "url": raw_url,
                    "finalUrl": original_url,
                    "status": status,
                    "statusText": status_text,
                    "contentType": "text/plain",
                    "bytes": result.len(),
                    "durationMs": duration_ms,
                    "result": result,
                    "cacheHit": false,
                    "redirects": redirects.iter().map(|redirect| json!({
                        "from": redirect.from,
                        "to": redirect.to,
                        "status": redirect.status,
                    })).collect::<Vec<_>>(),
                    "truncated": false,
                }))
            }
            FetchOutcome::HttpError {
                final_url,
                status,
                status_text,
                retry_after,
                redirects,
            } => {
                let retry_line = retry_after
                    .map(|value| format!("\nRetry-After: {value}"))
                    .unwrap_or_default();
                let result = format!(
                    "The server returned HTTP {status} {status_text}.{retry_line}\n\nThe response body was not retrieved. If this URL requires authentication, use an authenticated tool (e.g. `gh` for GitHub, or an MCP-provided fetch tool) instead of WebFetch."
                );
                Ok(json!({
                    "url": raw_url,
                    "finalUrl": final_url,
                    "status": status,
                    "statusText": status_text,
                    "contentType": "text/plain",
                    "bytes": 0,
                    "durationMs": duration_ms,
                    "result": result,
                    "cacheHit": false,
                    "redirects": redirects.iter().map(|redirect| json!({
                        "from": redirect.from,
                        "to": redirect.to,
                        "status": redirect.status,
                    })).collect::<Vec<_>>(),
                    "truncated": false,
                }))
            }
        }
    }
}

pub fn format_webfetch_model_content(output: &Value) -> String {
    output
        .get("result")
        .and_then(Value::as_str)
        .map(|result| result.to_string())
        .unwrap_or_else(|| serde_json::to_string(output).unwrap_or_default())
}

pub fn create_webfetch_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        WEBFETCH_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::Network,
        RiskLevel::Medium,
        true,
    )
    .description(
        "Fetches a URL, converts the page to markdown, and answers `prompt` against it using a small fast model.\n\n- Fails on authenticated/private URLs — use an authenticated MCP tool or `gh` for those instead.\n- Fails on localhost and other hostnames without a dot; for a local server, use curl via Bash.\n- HTTP is upgraded to HTTPS. Cross-host redirects are returned to you rather than followed; call again with the redirect URL.\n- Responses are cached for 15 minutes per URL.",
    )
    .search_hint("fetch and extract content from a URL")
    .timeout_ms(60_000)
    .max_output_bytes(100_000);
    let permission = PermBuilder::new(
        "webfetch",
        "WebFetch performs an outbound network GET request to the requested domain",
    )
    .risk(RiskLevel::Medium)
    .scope(SideEffectScope::Network)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::Network])
    .allow_patterns(&[ToolPermissionPatternSource::Network])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "url": {"type": "string", "description": "The URL to fetch content from"},
            "prompt": {"type": "string", "description": "The prompt to run on the fetched content"}
        },
        "required": ["url", "prompt"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Fetch a public URL, convert readable content to markdown, and answer a prompt from it",
            permission,
            Arc::new(WebFetchHandler::default()),
            schema,
        ),
        60_000,
        Some(60_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_webfetch_input(input)));
    spec.format_model_content = Some(Arc::new(format_webfetch_model_content));
    spec
}

// -----------------------------------------------
// WebSearch
// -----------------------------------------------

type ParsedWebSearchInput = (String, Option<Vec<String>>, Option<Vec<String>>, u32);

fn parse_websearch_input(input: &Value) -> Result<ParsedWebSearchInput, String> {
    check_allowed_fields(
        input,
        &["query", "allowed_domains", "blocked_domains", "maxUses"],
    )?;
    let object = input.as_object().expect("checked object");
    let Some(query) = object.get("query").and_then(Value::as_str) else {
        return Err("`query` must be a string".to_string());
    };
    if query.chars().count() < 2 {
        return Err("String must contain at least 2 character(s)".to_string());
    }
    let parse_domains = |key: &str| -> Result<Option<Vec<String>>, String> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(items)) => {
                let mut domains = Vec::with_capacity(items.len());
                for item in items {
                    let Some(domain) = item.as_str() else {
                        return Err(format!("`{key}` must be an array of strings"));
                    };
                    domains.push(domain.to_string());
                }
                Ok(Some(domains))
            }
            Some(_) => Err(format!("`{key}` must be an array of strings")),
        }
    };
    let allowed_domains = parse_domains("allowed_domains")?;
    let blocked_domains = parse_domains("blocked_domains")?;
    let max_uses = match object.get("maxUses") {
        None | Some(Value::Null) => DEFAULT_WEBSEARCH_MAX_USES,
        Some(Value::Number(number)) => {
            let value = number
                .as_i64()
                .ok_or_else(|| "`maxUses` must be an integer between 1 and 8".to_string())?;
            if !(1..=MAX_WEBSEARCH_MAX_USES as i64).contains(&value) {
                return Err("`maxUses` must be an integer between 1 and 8".to_string());
            }
            value as u32
        }
        Some(_) => return Err("`maxUses` must be an integer between 1 and 8".to_string()),
    };
    Ok((
        query.to_string(),
        allowed_domains,
        blocked_domains,
        max_uses,
    ))
}

fn validate_websearch_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    let (_, allowed, blocked, _) =
        parse_websearch_input(input).map_err(|message| ToolHandlerFailure::new(1, message))?;
    if allowed.is_some() && blocked.is_some() {
        return Err(ToolHandlerFailure::new(
            2,
            "Error: Cannot specify both allowed_domains and blocked_domains in the same request",
        ));
    }
    Ok(())
}

fn domain_matches(host: &str, pattern: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let pattern = pattern.trim().trim_start_matches('.').to_ascii_lowercase();
    if pattern.is_empty() {
        return false;
    }
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

fn result_host(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.to_string()))
        .or_else(|| {
            // Allow bare domain strings from mock/back-end results.
            let trimmed = url.trim().trim_end_matches('/');
            if trimmed.contains("://") || trimmed.is_empty() {
                None
            } else {
                Some(trimmed.split('/').next().unwrap_or("").to_string())
            }
        })
}

fn normalize_search_results(
    backend_payload: &Value,
    allowed: Option<&[String]>,
    blocked: Option<&[String]>,
) -> Vec<Value> {
    let raw_results = backend_payload
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    for item in raw_results {
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        if url.trim().is_empty() || !seen.insert(url.to_string()) {
            continue;
        }
        let host = result_host(url).unwrap_or_default();
        if let Some(allowed) = allowed {
            if !allowed.iter().any(|pattern| domain_matches(&host, pattern)) {
                continue;
            }
        }
        if let Some(blocked) = blocked {
            if blocked.iter().any(|pattern| domain_matches(&host, pattern)) {
                continue;
            }
        }
        let mut result = serde_json::Map::new();
        if let Some(title) = item.get("title").and_then(Value::as_str) {
            result.insert("title".into(), json!(title));
        }
        result.insert("url".into(), json!(url));
        if let Some(page_age) = item.get("pageAge").and_then(Value::as_str) {
            result.insert("pageAge".into(), json!(page_age));
        }
        results.push(Value::Object(result));
    }
    results
}

pub struct WebSearchHandler;

#[async_trait]
impl ToolHandler for WebSearchHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let (query, allowed_domains, blocked_domains, max_uses) =
            parse_websearch_input(&input).map_err(|message| handler_failure(1, message))?;
        if allowed_domains.is_some() && blocked_domains.is_some() {
            return Err(handler_failure(
                2,
                "Error: Cannot specify both allowed_domains and blocked_domains in the same request",
            ));
        }
        let backend = context.ports.web_search.clone().ok_or_else(|| {
            configuration_error(
                "WebSearch is not configured for this runtime: no web search backend was provided",
            )
        })?;
        let started = Instant::now();
        let request = WebSearchRequest {
            query: query.clone(),
            allowed_domains: allowed_domains.clone(),
            blocked_domains: blocked_domains.clone(),
            max_uses: Some(max_uses),
            model: None,
        };
        let payload = tokio::select! {
            _ = context.cancel.cancelled() => {
                return Err(ToolError::Core(CoreError::new(
                    CoreErrorType::ToolCancelled,
                    "WebSearch was cancelled",
                ).code("websearch_cancelled")));
            }
            result = tokio::time::timeout(Duration::from_secs(60), backend.search(request)) => {
                match result {
                    Ok(value) => value?,
                    Err(_) => {
                        return Err(ToolError::Core(
                            CoreError::tool_execution("WebSearch timed out after 60s")
                                .code("websearch_timeout"),
                        ));
                    }
                }
            }
        };
        let results = normalize_search_results(
            &payload,
            allowed_domains.as_deref(),
            blocked_domains.as_deref(),
        );
        let sources = match payload.get("sources").and_then(Value::as_array) {
            Some(items) if !items.is_empty() => items
                .iter()
                .filter_map(|item| {
                    let url = item.get("url").and_then(Value::as_str)?;
                    let mut source = serde_json::Map::new();
                    if let Some(title) = item.get("title").and_then(Value::as_str) {
                        source.insert("title".into(), json!(title));
                    }
                    source.insert("url".into(), json!(url));
                    Some(Value::Object(source))
                })
                .collect::<Vec<_>>(),
            _ => results
                .iter()
                .filter_map(|item| {
                    let url = item.get("url").and_then(Value::as_str)?;
                    let mut source = serde_json::Map::new();
                    if let Some(title) = item.get("title").and_then(Value::as_str) {
                        source.insert("title".into(), json!(title));
                    }
                    source.insert("url".into(), json!(url));
                    Some(Value::Object(source))
                })
                .collect::<Vec<_>>(),
        };
        let mut output = serde_json::Map::new();
        output.insert("query".into(), json!(query));
        output.insert("results".into(), Value::Array(results));
        output.insert("sources".into(), Value::Array(sources));
        if let Some(summary) = payload.get("summary").and_then(Value::as_str) {
            output.insert("summary".into(), json!(summary));
        }
        output.insert(
            "durationMs".into(),
            json!(started.elapsed().as_millis() as u64),
        );
        if let Some(requests) = payload.get("webSearchRequests").and_then(Value::as_u64) {
            output.insert("webSearchRequests".into(), json!(requests));
        }
        if let Some(usage) = payload.get("modelUsage") {
            output.insert("modelUsage".into(), usage.clone());
        }
        Ok(Value::Object(output))
    }
}

pub fn format_websearch_model_content(output: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(summary) = output.get("summary").and_then(Value::as_str) {
        lines.push(summary.to_string());
        lines.push(String::new());
    }
    if let Some(results) = output.get("results").and_then(Value::as_array) {
        for result in results {
            let title = result
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled");
            let url = result.get("url").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("- [{title}]({url})"));
        }
    }
    if lines.is_empty() {
        "No search results found.".to_string()
    } else {
        lines.join("\n")
    }
}

pub fn create_websearch_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        WEBSEARCH_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::Network,
        RiskLevel::Low,
        false,
    )
    .description("Search the web. Returns result blocks with titles and URLs. US-only.\n\n- The current month is (provided in the conversation below) — use this when searching for recent information.\n- `allowed_domains` / `blocked_domains` filter results.\n- After answering from results, end with a \"Sources:\" list of the URLs you used as markdown links.")
    .search_hint("search the web for current information")
    .timeout_ms(60_000)
    .max_output_bytes(20_000);
    let permission = PermBuilder::new(
        "websearch",
        "WebSearch performs read-only provider-native web searches through an internal model request",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Network)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
        ToolPermissionPatternSource::Network,
    ])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "minLength": 2, "description": "The search query to use"},
            "allowed_domains": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Only include search results from these domains"
            },
            "blocked_domains": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Never include search results from these domains"
            },
            "maxUses": {
                "type": "integer",
                "minimum": 1,
                "maximum": 8,
                "description": "Maximum provider-native searches in the internal web_search request, default 8"
            }
        },
        "required": ["query"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "web_search",
            permission,
            Arc::new(WebSearchHandler),
            schema,
        ),
        60_000,
        Some(120_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_websearch_input(input)));
    spec.format_model_content = Some(Arc::new(format_websearch_model_content));
    spec
}

/// Real HTTP backend for `WebSearch`. Sends a GET request to a configured
/// search endpoint (`?q=...&allowed_domains=...&...`) and parses a JSON
/// response with `{ "results": [{ "title", "url", "pageAge"? }], "sources"?, "summary"? }`.
pub struct HttpWebSearchBackend {
    endpoint: String,
    client: reqwest::Client,
    max_response_bytes: usize,
    timeout_secs: u64,
}

impl HttpWebSearchBackend {
    /// Builds the backend using persisted proxy settings resolved from the
    /// desktop settings files.
    pub fn new(endpoint: impl Into<String>) -> Result<Self, CoreError> {
        let endpoint = endpoint.into();
        let settings = proxy::load_proxy_settings_from_env().map_err(|error| {
            CoreError::configuration(format!(
                "Invalid proxy configuration for WebSearch: {error}"
            ))
        })?;
        Self::new_with_proxy_settings(endpoint, &settings)
    }

    /// Builds the backend with explicit proxy settings (tests / host injection).
    pub fn new_with_proxy_settings(
        endpoint: impl Into<String>,
        settings: &ProxySettings,
    ) -> Result<Self, CoreError> {
        let endpoint = endpoint.into();
        let parsed = Url::parse(&endpoint).map_err(|error| {
            CoreError::new(
                CoreErrorType::ConfigurationError,
                format!("Invalid WebSearch endpoint URL: {error}"),
            )
        })?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(CoreError::new(
                CoreErrorType::ConfigurationError,
                "WebSearch endpoint must use http or https",
            ));
        }
        let client = proxy::build_http_client(settings, false, |builder| {
            builder
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .user_agent("WitCode-WebSearch/4.2")
        })
        .map_err(|error| {
            CoreError::new(
                CoreErrorType::ConfigurationError,
                format!("Failed to build WebSearch HTTP client: {error}"),
            )
        })?;
        Ok(Self {
            endpoint,
            client,
            max_response_bytes: MAX_WEBSEARCH_RESPONSE_BYTES,
            timeout_secs: 60,
        })
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }
}

#[async_trait]
impl WebSearchBackend for HttpWebSearchBackend {
    async fn search(&self, request: WebSearchRequest) -> Result<Value, CoreError> {
        let mut url = Url::parse(&self.endpoint).map_err(|error| {
            CoreError::tool_execution(format!("Invalid WebSearch endpoint: {error}"))
                .code("websearch_failed")
        })?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", &request.query);
            if let Some(allowed) = &request.allowed_domains {
                pairs.append_pair("allowed_domains", &allowed.join(","));
            }
            if let Some(blocked) = &request.blocked_domains {
                pairs.append_pair("blocked_domains", &blocked.join(","));
            }
            if let Some(max_uses) = request.max_uses {
                pairs.append_pair("max_uses", &max_uses.to_string());
            }
            if let Some(model) = &request.model {
                pairs.append_pair("model", model);
            }
        }
        let response = self
            .client
            .get(url)
            .timeout(Duration::from_secs(self.timeout_secs))
            .send()
            .await
            .map_err(|error| {
                CoreError::tool_execution(format!("WebSearch request failed: {error}"))
                    .code("websearch_failed")
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(CoreError::tool_execution(format!(
                "WebSearch endpoint returned HTTP {}",
                status.as_u16()
            ))
            .code("websearch_failed"));
        }
        let mut response = response;
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            CoreError::tool_execution(format!("Failed to read WebSearch response: {error}"))
                .code("websearch_failed")
        })? {
            if body.len() + chunk.len() > self.max_response_bytes {
                return Err(CoreError::tool_execution(
                    "WebSearch response exceeds the maximum allowed size",
                )
                .code("websearch_response_too_large"));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice::<Value>(&body).map_err(|error| {
            CoreError::tool_execution(format!("Invalid WebSearch JSON response: {error}"))
                .code("websearch_failed")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn start_mock_server(
        body: String,
        content_type: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn webfetch_fetches_local_mock_html_and_extracts_text() {
        let (base, server) = start_mock_server(
            "<html><head><style>body{}</style><script>alert(1)</script></head><body><h1>Hello &amp; Welcome</h1><p>Mock page body</p></body></html>".to_string(),
            "text/html; charset=utf-8",
        )
        .await;
        let url = format!("{base}/page");
        let ctx = ToolContext::new(std::env::temp_dir(), std::env::temp_dir(), "session-web");
        let output = WebFetchHandler::default()
            .handle(json!({"url": url, "prompt": "summarize"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output["status"], 200);
        assert_eq!(output["contentType"], "text/html; charset=utf-8");
        let result = output["result"].as_str().unwrap();
        assert!(result.contains("Hello & Welcome"));
        assert!(result.contains("Mock page body"));
        assert!(!result.contains("alert(1)"));
        assert_eq!(output["cacheHit"], false);
        // Second call hits the in-memory cache.
        let cached = WebFetchHandler::default()
            .handle(json!({"url": url, "prompt": "summarize"}), &ctx)
            .await
            .unwrap();
        assert_eq!(cached["cacheHit"], true);
        assert_eq!(format_webfetch_model_content(&output), result);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn webfetch_does_not_follow_cross_host_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let response = "HTTP/1.1 302 Found\r\nLocation: http://example.com/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let ctx = ToolContext::new(std::env::temp_dir(), std::env::temp_dir(), "session-web");
        let output = WebFetchHandler::default()
            .handle(
                json!({"url": format!("http://{addr}/start"), "prompt": "x"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output["result"]
            .as_str()
            .unwrap()
            .contains("REDIRECT DETECTED"));
        assert_eq!(output["status"], 302);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn webfetch_validates_urls_and_protocols() {
        let ctx = ToolContext::new(std::env::temp_dir(), std::env::temp_dir(), "session-web");
        for (input, expected_code) in [
            (
                json!({"url": "ftp://example.com/x", "prompt": "x"}),
                "webfetch_unsupported_protocol",
            ),
            (
                json!({"url": "https://user:pass@example.com/x", "prompt": "x"}),
                "webfetch_credentials_in_url",
            ),
            (
                json!({"url": "not a url", "prompt": "x"}),
                "webfetch_invalid_url",
            ),
        ] {
            let error = WebFetchHandler::default()
                .handle(input, &ctx)
                .await
                .unwrap_err();
            match error {
                ToolError::Core(core) => assert_eq!(core.code.as_deref(), Some(expected_code)),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(
            validate_webfetch_input(&json!({"url": "https://example.com", "prompt": ""})).is_ok()
        );
    }

    #[tokio::test]
    async fn websearch_uses_injected_http_backend_and_filters_domains() {
        let payload = json!({
            "results": [
                {"title": "Allowed", "url": "https://docs.example.com/a", "pageAge": "1 day"},
                {"title": "Blocked", "url": "https://spam.test/b"},
                {"title": "Other", "url": "https://other.org/c"}
            ]
        });
        let (base, server) = start_mock_server(payload.to_string(), "application/json").await;
        let backend = Arc::new(HttpWebSearchBackend::new(base).unwrap());
        let ctx = ToolContext::new(std::env::temp_dir(), std::env::temp_dir(), "session-search")
            .with_ports(crate::tool::ports::ToolPorts {
                web_search: Some(backend),
                ..Default::default()
            });
        let output = WebSearchHandler
            .handle(
                json!({"query": "witcode rust", "allowed_domains": ["example.com"]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output["query"], "witcode rust");
        let results = output["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["title"], "Allowed");
        assert_eq!(results[0]["pageAge"], "1 day");
        assert_eq!(output["sources"][0]["url"], "https://docs.example.com/a");
        assert!(format_websearch_model_content(&output).contains("Allowed"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn websearch_validation_and_missing_backend_errors() {
        let ctx = ToolContext::new(std::env::temp_dir(), std::env::temp_dir(), "session-search");
        let error = WebSearchHandler
            .handle(
                json!({"query": "ab", "allowed_domains": ["a.com"], "blocked_domains": ["b.com"]}),
                &ctx,
            )
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, 2);
                assert!(failure
                    .message
                    .contains("Cannot specify both allowed_domains and blocked_domains"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let error = WebSearchHandler
            .handle(json!({"query": "ab"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => assert_eq!(core.error_type, CoreErrorType::ConfigurationError),
            other => panic!("unexpected {other:?}"),
        }
        assert!(validate_websearch_input(&json!({"query": "x"})).is_err());
        assert!(validate_websearch_input(&json!({"query": "ok", "maxUses": 9})).is_err());
    }
}
