//! One engine execution: request, status/anti-bot classification, parsing.

use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{json, Value};

use super::http::{fetch, FetchError};
use super::parse::{detect_block, parse_engine_body, Engine, ParsedResult};

pub(crate) const FAILURE_TIME: &str = "timeout";
pub(crate) const FAILURE_UNREACHABLE: &str = "unreachable";
pub(crate) const FAILURE_BLOCKED: &str = "blocked";
pub(crate) const FAILURE_HTTP_STATUS: &str = "http_status";
pub(crate) const FAILURE_PARSE: &str = "parse_failed";

/// Machine-readable failure category returned to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorKind {
    Timeout,
    Unreachable,
    Blocked,
    HttpStatus,
    ParseFailed,
}

impl EngineErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => FAILURE_TIME,
            Self::Unreachable => FAILURE_UNREACHABLE,
            Self::Blocked => FAILURE_BLOCKED,
            Self::HttpStatus => FAILURE_HTTP_STATUS,
            Self::ParseFailed => FAILURE_PARSE,
        }
    }

    /// Only failures that say something about *reachability* feed the 10
    /// minute skip cache. `parse_failed` is a parser/site-structure signal and
    /// must not disable a working engine.
    fn is_reachability_failure(self) -> bool {
        !matches!(self, Self::ParseFailed)
    }
}

#[derive(Debug, Clone)]
pub struct EngineFailure {
    pub kind: EngineErrorKind,
    pub message: String,
}

impl EngineFailure {
    fn new(kind: EngineErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineOutcome {
    pub engine: Engine,
    pub results: Vec<ParsedResult>,
    pub duration_ms: u64,
    pub failure: Option<EngineFailure>,
}

impl EngineOutcome {
    pub fn success(&self) -> bool {
        self.failure.is_none()
    }

    pub fn failure_kind(&self) -> Option<EngineErrorKind> {
        self.failure.as_ref().map(|failure| failure.kind)
    }

    pub fn to_status_json(&self, status: &str) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("id".into(), json!(self.engine.id()));
        object.insert("label".into(), json!(self.engine.label()));
        object.insert("region".into(), json!(self.engine.region()));
        object.insert("status".into(), json!(status));
        object.insert("count".into(), json!(self.results.len()));
        object.insert("durationMs".into(), json!(self.duration_ms));
        if let Some(failure) = &self.failure {
            object.insert("errorType".into(), json!(failure.kind.as_str()));
            object.insert("error".into(), json!(failure.message));
        }
        Value::Object(object)
    }
}

/// Runs one engine under its own timeout. Never panics; every failure becomes
/// a structured `EngineFailure`.
pub async fn run_engine(
    client: &Client,
    engine: Engine,
    query: &str,
    limit: usize,
    timeout_ms: u64,
) -> EngineOutcome {
    let started = Instant::now();
    let limit = limit.clamp(1, 20);
    let deadline = Duration::from_millis(timeout_ms);
    let outcome = tokio::time::timeout(
        deadline,
        fetch_and_parse(client, engine, query, limit, timeout_ms),
    )
    .await;
    let duration_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(Ok(results)) => EngineOutcome {
            engine,
            results,
            duration_ms,
            failure: None,
        },
        Ok(Err(failure)) => EngineOutcome {
            engine,
            results: Vec::new(),
            duration_ms,
            failure: Some(failure),
        },
        Err(_) => EngineOutcome {
            engine,
            results: Vec::new(),
            duration_ms,
            failure: Some(EngineFailure::new(
                EngineErrorKind::Timeout,
                format!("timed out after {timeout_ms}ms"),
            )),
        },
    }
}

async fn fetch_and_parse(
    client: &Client,
    engine: Engine,
    query: &str,
    limit: usize,
    timeout_ms: u64,
) -> Result<Vec<ParsedResult>, EngineFailure> {
    let url = engine.request_url(query, limit);
    let headers: &[(&str, &str)] = match engine {
        Engine::Github => &[
            ("Accept", "application/vnd.github+json"),
            ("X-GitHub-Api-Version", "2022-11-28"),
            ("Accept-Language", "en-US,en;q=0.9"),
        ],
        Engine::Bing => &[
            (
                "Accept",
                "application/rss+xml, application/xml;q=0.9, */*;q=0.8",
            ),
            ("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8"),
        ],
        _ => &[
            (
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
            ("Accept-Language", "zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7"),
        ],
    };
    let response = fetch(client, &url, headers, timeout_ms)
        .await
        .map_err(|error| match error {
            FetchError::Timeout => EngineFailure::new(
                EngineErrorKind::Timeout,
                format!("timed out after {timeout_ms}ms"),
            ),
            FetchError::Unreachable(message) => {
                EngineFailure::new(EngineErrorKind::Unreachable, message)
            }
        })?;

    if engine == Engine::Github && matches!(response.status, 403 | 429) {
        return Err(EngineFailure::new(
            EngineErrorKind::Blocked,
            format!(
                "GitHub API rate limit reached (HTTP {}); unauthenticated limit is 10 requests/minute",
                response.status
            ),
        ));
    }
    if response.status >= 400 {
        return Err(EngineFailure::new(
            EngineErrorKind::HttpStatus,
            format!("HTTP {}", response.status),
        ));
    }
    if let Some(message) = detect_block(engine, &response.body) {
        return Err(EngineFailure::new(EngineErrorKind::Blocked, message));
    }
    let mut results = parse_engine_body(engine, &response.body);
    results.truncate(limit);
    if results.is_empty() {
        return Err(EngineFailure::new(
            EngineErrorKind::ParseFailed,
            format!(
                "HTTP {} returned no parseable results (site structure may have changed)",
                response.status
            ),
        ));
    }
    Ok(results)
}

pub(crate) fn failure_kind_is_cached(kind: EngineErrorKind) -> bool {
    kind.is_reachability_failure()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_kinds_have_stable_contract_names() {
        assert_eq!(EngineErrorKind::Timeout.as_str(), "timeout");
        assert_eq!(EngineErrorKind::Unreachable.as_str(), "unreachable");
        assert_eq!(EngineErrorKind::Blocked.as_str(), "blocked");
        assert_eq!(EngineErrorKind::HttpStatus.as_str(), "http_status");
        assert_eq!(EngineErrorKind::ParseFailed.as_str(), "parse_failed");
    }

    #[test]
    fn parse_failures_do_not_poison_the_reachability_cache() {
        assert!(!failure_kind_is_cached(EngineErrorKind::ParseFailed));
        for kind in [
            EngineErrorKind::Timeout,
            EngineErrorKind::Unreachable,
            EngineErrorKind::Blocked,
            EngineErrorKind::HttpStatus,
        ] {
            assert!(failure_kind_is_cached(kind), "{kind:?}");
        }
    }

    #[test]
    fn status_json_carries_engine_error_and_timing() {
        let outcome = EngineOutcome {
            engine: Engine::Google,
            results: Vec::new(),
            duration_ms: 42,
            failure: Some(EngineFailure::new(
                EngineErrorKind::Unreachable,
                "connection refused",
            )),
        };
        let status = outcome.to_status_json("error");
        assert_eq!(status["id"], "google");
        assert_eq!(status["status"], "error");
        assert_eq!(status["errorType"], "unreachable");
        assert_eq!(status["error"], "connection refused");
        assert_eq!(status["durationMs"], 42);
    }
}
