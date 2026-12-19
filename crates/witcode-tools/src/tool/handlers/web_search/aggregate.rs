//! Parallel aggregation, cross-engine de-duplication, both output views and
//! the in-process reachability cache.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{json, Value};
use url::Url;

use crate::tool::ports::WebSearchAggregateConfig;

use super::engine::{failure_kind_is_cached, run_engine, EngineOutcome};
use super::parse::{Engine, ParsedResult};

/// Failed engines are skipped for 10 minutes unless `force` clears the cache.
pub(crate) const ENGINE_SKIP_TTL: Duration = Duration::from_secs(10 * 60);

/// Extra wall-clock budget above the per-engine timeout for the whole fan-out.
pub(crate) const AGGREGATE_TIMEOUT_GRACE_MS: u64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateGroup {
    /// Results grouped per engine.
    Engine,
    /// Round-robin across engines.
    Interleave,
}

impl AggregateGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Engine => "engine",
            Self::Interleave => "interleave",
        }
    }
}

pub struct AggregateOptions<'a> {
    pub query: &'a str,
    pub engines: Vec<Engine>,
    pub group: AggregateGroup,
    pub max_results: usize,
    pub force: bool,
    /// Proxy actually in use (resolved `auto` probe or manual URL); `None`
    /// means a direct connection.
    pub proxy: Option<&'a str>,
}

struct HealthCache {
    unavailable_since: Mutex<HashMap<Engine, Instant>>,
    last_success: Mutex<HashMap<Engine, Instant>>,
}

fn health_cache() -> &'static HealthCache {
    static CACHE: OnceLock<HealthCache> = OnceLock::new();
    CACHE.get_or_init(|| HealthCache {
        unavailable_since: Mutex::new(HashMap::new()),
        last_success: Mutex::new(HashMap::new()),
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn clear_health_cache() {
    let cache = health_cache();
    lock(&cache.unavailable_since).clear();
    lock(&cache.last_success).clear();
}

fn recent_failure_age(engine: Engine) -> Option<Duration> {
    let cache = health_cache();
    let failures = lock(&cache.unavailable_since);
    let since = failures.get(&engine)?;
    let age = since.elapsed();
    (age < ENGINE_SKIP_TTL).then_some(age)
}

fn mark_failure(engine: Engine) {
    let cache = health_cache();
    lock(&cache.unavailable_since).insert(engine, Instant::now());
    lock(&cache.last_success).remove(&engine);
}

fn mark_success(engine: Engine) {
    let cache = health_cache();
    lock(&cache.unavailable_since).remove(&engine);
    lock(&cache.last_success).insert(engine, Instant::now());
}

fn last_success_age(engine: Engine) -> Option<Duration> {
    let cache = health_cache();
    let successes = lock(&cache.last_success);
    successes.get(&engine).map(Instant::elapsed)
}

/// Whether the engine is currently inside a failure skip window.
#[cfg(test)]
fn is_recently_unavailable(engine: Engine) -> bool {
    recent_failure_age(engine).is_some()
}

/// Updates the reachability cache from one engine outcome. Used by both the
/// aggregate search and the explicit `SearchEngines` probe path.
pub(crate) fn record_outcome(outcome: &EngineOutcome) {
    match outcome.failure_kind() {
        Some(kind) if failure_kind_is_cached(kind) => mark_failure(outcome.engine),
        Some(_) => {}
        None => mark_success(outcome.engine),
    }
}

pub(crate) fn cache_age(engine: Engine) -> Option<Duration> {
    recent_failure_age(engine)
}

pub(crate) fn success_age(engine: Engine) -> Option<Duration> {
    last_success_age(engine)
}

/// Runs the requested engines concurrently and returns the structured tool
/// output. Engine failures are data (not an `Err`) so a partial result still
/// reaches the model.
pub async fn run_aggregate(
    client: &Client,
    config: &WebSearchAggregateConfig,
    options: &AggregateOptions<'_>,
) -> Value {
    let started = Instant::now();
    if options.force {
        clear_health_cache();
    }
    let mut requested: Vec<Engine> = Vec::new();
    for engine in &options.engines {
        if !requested.contains(engine) {
            requested.push(*engine);
        }
    }
    let mut runnable: Vec<Engine> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for engine in &requested {
        if let Some(age) = recent_failure_age(*engine) {
            skipped.push(json!({
                "id": engine.id(),
                "label": engine.label(),
                "region": engine.region(),
                "status": "skipped",
                "count": 0,
                "cached": true,
                "error": format!(
                    "skipped: last failure was {}s ago (recently unreachable cache; use force=true to retry)",
                    age.as_secs()
                ),
            }));
        } else {
            runnable.push(*engine);
        }
    }

    let mut outcomes: HashMap<Engine, EngineOutcome> = HashMap::new();
    if !runnable.is_empty() {
        let mut join_set = tokio::task::JoinSet::new();
        for engine in &runnable {
            let client = client.clone();
            let engine = *engine;
            let query = options.query.to_string();
            let limit = options.max_results;
            let timeout_ms = config.timeout_ms;
            join_set
                .spawn(async move { run_engine(&client, engine, &query, limit, timeout_ms).await });
        }
        let total_ms = config.timeout_ms.saturating_add(AGGREGATE_TIMEOUT_GRACE_MS);
        let collect = async {
            while let Some(joined) = join_set.join_next().await {
                if let Ok(outcome) = joined {
                    outcomes.insert(outcome.engine, outcome);
                }
            }
        };
        if tokio::time::timeout(Duration::from_millis(total_ms), collect)
            .await
            .is_err()
        {
            join_set.abort_all();
            while join_set.join_next().await.is_some() {}
        }
        // Engines that never produced an outcome hit the aggregate deadline.
        for engine in &runnable {
            if !outcomes.contains_key(engine) {
                outcomes.insert(
                    *engine,
                    EngineOutcome {
                        engine: *engine,
                        results: Vec::new(),
                        duration_ms: total_ms,
                        failure: Some(super::engine::EngineFailure {
                            kind: super::engine::EngineErrorKind::Timeout,
                            message: format!(
                                "aggregate deadline exceeded (per-engine timeout {}ms + {}ms grace)",
                                config.timeout_ms, AGGREGATE_TIMEOUT_GRACE_MS
                            ),
                        }),
                    },
                );
            }
        }
    }

    for outcome in outcomes.values() {
        record_outcome(outcome);
    }

    // Keep requested engine order for statuses and grouped output.
    let mut statuses: Vec<Value> = Vec::new();
    let mut groups: Vec<(Engine, Vec<ParsedResult>, u64)> = Vec::new();
    for engine in &requested {
        if let Some(outcome) = outcomes.get(engine) {
            statuses.push(outcome.to_status_json(if outcome.success() { "ok" } else { "error" }));
            groups.push((*engine, outcome.results.clone(), outcome.duration_ms));
        }
    }
    statuses.extend(skipped.iter().cloned());

    let deduped = dedupe_across_engines(&groups);
    // The per-engine `count` reflects post-dedupe results for this query (a
    // group can become empty when every hit also appeared on an earlier
    // engine).
    for status in statuses.iter_mut() {
        if status.get("status").and_then(Value::as_str) != Some("ok") {
            continue;
        }
        let Some(id) = status.get("id").and_then(Value::as_str) else {
            continue;
        };
        let kept = deduped
            .groups
            .iter()
            .find(|group| group.engine.id() == id)
            .map(|group| group.results.len())
            .unwrap_or(0);
        if let Some(object) = status.as_object_mut() {
            object.insert("count".into(), json!(kept));
        }
    }
    let grouped: Vec<Value> = deduped
        .groups
        .iter()
        .map(|group| {
            json!({
                "id": group.engine.id(),
                "label": group.engine.label(),
                "region": group.engine.region(),
                "durationMs": group.duration_ms,
                "results": group.results,
            })
        })
        .collect();
    let interleaved = interleave(&deduped.groups);
    let result_count = if options.group == AggregateGroup::Interleave {
        interleaved.len()
    } else {
        grouped
            .iter()
            .filter_map(|group| group.get("results").and_then(Value::as_array))
            .map(Vec::len)
            .sum()
    };

    json!({
        "query": options.query,
        "group": options.group.as_str(),
        "durationMs": started.elapsed().as_millis() as u64,
        "proxy": options.proxy,
        "proxyMode": config.proxy_mode.as_str(),
        "engines": statuses,
        "grouped": grouped,
        "interleaved": interleaved,
        "duplicatesRemoved": deduped.duplicates,
        "resultCount": result_count,
    })
}

struct DedupedGroup {
    engine: Engine,
    duration_ms: u64,
    results: Vec<Value>,
}

struct Deduped {
    groups: Vec<DedupedGroup>,
    duplicates: usize,
}

/// Drops duplicate normalized URLs across engines, keeping the first hit and
/// recording every engine that returned it in `engines`.
fn dedupe_across_engines(groups: &[(Engine, Vec<ParsedResult>, u64)]) -> Deduped {
    let mut seen: HashMap<String, (usize, usize)> = HashMap::new();
    let mut items: Vec<Vec<Value>> = vec![Vec::new(); groups.len()];
    let mut duplicates = 0usize;
    for (group_index, (engine, results, _)) in groups.iter().enumerate() {
        for result in results {
            let key = normalize_result_url(&result.url);
            if let Some(&(first_group, first_index)) = seen.get(&key) {
                duplicates += 1;
                if let Some(engines) = items[first_group][first_index]
                    .get_mut("engines")
                    .and_then(Value::as_array_mut)
                {
                    let id = engine.id();
                    if !engines.iter().any(|value| value.as_str() == Some(id)) {
                        engines.push(json!(id));
                    }
                }
                continue;
            }
            let item = json!({
                "title": result.title,
                "url": result.url,
                "snippet": result.snippet,
                "engines": [engine.id()],
            });
            seen.insert(key, (group_index, items[group_index].len()));
            items[group_index].push(item);
        }
    }
    let groups = groups
        .iter()
        .enumerate()
        .filter_map(|(index, (engine, _, duration_ms))| {
            let results = items[index].clone();
            (!results.is_empty()).then_some(DedupedGroup {
                engine: *engine,
                duration_ms: *duration_ms,
                results,
            })
        })
        .collect();
    Deduped { groups, duplicates }
}

/// Round-robin merge: engine 1 result 1, engine 2 result 1, ..., then rank 2.
fn interleave(groups: &[DedupedGroup]) -> Vec<Value> {
    let max = groups
        .iter()
        .map(|group| group.results.len())
        .max()
        .unwrap_or(0);
    let mut out = Vec::new();
    for rank in 0..max {
        for group in groups {
            if let Some(item) = group.results.get(rank) {
                let mut item = item.clone();
                if let Some(object) = item.as_object_mut() {
                    object.insert("engine".into(), json!(group.engine.id()));
                    object.insert("engineLabel".into(), json!(group.engine.label()));
                    object.insert("rank".into(), json!(rank + 1));
                }
                out.push(item);
            }
        }
    }
    out
}

/// URL normalization used only for de-duplication.
///
/// Lowercases scheme/host (the `url` crate already does), drops the fragment
/// and tracking parameters (`utm_*`, `fbclid`, `gclid`, `msclkid`), and removes
/// a trailing slash from non-root paths.
pub fn normalize_result_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut url) = Url::parse(trimmed) else {
        return trimmed.to_ascii_lowercase();
    };
    if url.scheme() != "http" && url.scheme() != "https" {
        return trimmed.to_ascii_lowercase();
    }
    url.set_fragment(None);
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| {
            let lower = key.to_ascii_lowercase();
            !(lower.starts_with("utm_") || matches!(lower.as_str(), "fbclid" | "gclid" | "msclkid"))
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !kept.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in kept {
            pairs.append_pair(&key, &value);
        }
        drop(pairs);
    }
    if url.path().len() > 1 && url.path().ends_with('/') {
        let path = url.path().trim_end_matches('/').to_string();
        url.set_path(&path);
    }
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(title: &str, url: &str) -> ParsedResult {
        ParsedResult {
            title: title.to_string(),
            url: url.to_string(),
            snippet: format!("{title} snippet"),
        }
    }

    #[test]
    fn normalizes_tracking_parameters_and_trailing_slashes() {
        let normalized = normalize_result_url(
            "HTTPS://Example.COM:443/path/?utm_source=x&fbclid=y&gclid=z&id=7#frag",
        );
        assert_eq!(normalized, "https://example.com/path?id=7");
        assert_eq!(
            normalize_result_url("https://example.com/"),
            "https://example.com/"
        );
        assert_eq!(
            normalize_result_url("https://example.com/a/"),
            "https://example.com/a"
        );
    }

    #[test]
    fn dedupe_keeps_first_hit_and_records_all_engines() {
        let groups = vec![
            (
                Engine::Baidu,
                vec![result("A", "https://example.com/a?utm_source=x")],
                10,
            ),
            (
                Engine::Bing,
                vec![
                    result("A mirror", "https://example.com/a/"),
                    result("B", "https://example.com/b"),
                ],
                20,
            ),
        ];
        let deduped = dedupe_across_engines(&groups);
        assert_eq!(deduped.duplicates, 1);
        assert_eq!(deduped.groups.len(), 2);
        assert_eq!(
            deduped.groups[0].results[0]["engines"],
            json!(["baidu", "bing"])
        );
        assert_eq!(deduped.groups[1].results[0]["title"], "B");
    }

    #[test]
    fn interleave_alternates_engines_and_marks_rank() {
        let groups = vec![
            DedupedGroup {
                engine: Engine::Baidu,
                duration_ms: 1,
                results: vec![json!({"title":"a1"}), json!({"title":"a2"})],
            },
            DedupedGroup {
                engine: Engine::Bing,
                duration_ms: 2,
                results: vec![json!({"title":"b1"})],
            },
        ];
        let out = interleave(&groups);
        let titles: Vec<&str> = out
            .iter()
            .map(|item| item["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["a1", "b1", "a2"]);
        assert_eq!(out[1]["engine"], "bing");
        assert_eq!(out[2]["rank"], 2);
    }

    #[test]
    fn reachability_cache_skips_failures_until_cleared() {
        clear_health_cache();
        assert!(!is_recently_unavailable(Engine::Google));
        mark_failure(Engine::Google);
        assert!(is_recently_unavailable(Engine::Google));
        assert!(!is_recently_unavailable(Engine::Baidu));
        // `force=true` calls `clear_health_cache` before running.
        clear_health_cache();
        assert!(!is_recently_unavailable(Engine::Google));
        mark_success(Engine::Google);
        assert!(!is_recently_unavailable(Engine::Google));
        assert!(last_success_age(Engine::Google).is_some());
        clear_health_cache();
    }

    #[test]
    fn failed_engine_keeps_other_engine_results() {
        let groups = vec![
            (
                Engine::Baidu,
                vec![result("kept", "https://example.com/kept")],
                10,
            ),
            (Engine::Google, Vec::new(), 20),
        ];
        let deduped = dedupe_across_engines(&groups);
        assert_eq!(deduped.groups.len(), 1);
        assert_eq!(deduped.groups[0].engine, Engine::Baidu);
        assert_eq!(deduped.groups[0].results.len(), 1);
        let interleaved = interleave(&deduped.groups);
        assert_eq!(interleaved.len(), 1);
    }
}
