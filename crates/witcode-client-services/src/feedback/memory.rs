//! Port of `sanitizeCliMemoryDiagnostic` from the shared memory diagnostics
//! module. Only projected counters and bounded stack frames are kept.

use serde_json::{json, Map, Value as Json};

const CLI_MEMORY_MAX_SAMPLES: usize = 8;
const CLI_MEMORY_MAX_ALLOCATIONS: usize = 32;
const CLI_MEMORY_MAX_STACK_DEPTH: usize = 8;
const CLI_MEMORY_COUNTER_KEYS: [&str; 12] = [
    "sessions",
    "eventRows",
    "eventEvicted",
    "eventTransientRetained",
    "v4.publishers",
    "v4.detachedLive",
    "v4.detachedTerminal",
    "v4.rawSeqStates",
    "v4.hydrations",
    "v4.historyOpenings",
    "v4.binaryCacheEntries",
    "v4.binaryCacheBytes",
];
const CLI_MEMORY_FIELDS: [&str; 6] = [
    "rss",
    "heapUsed",
    "heapTotal",
    "external",
    "arrayBuffers",
    "heapLimit",
];
const CLI_MEMORY_DEGRADATION_REASONS: [&str; 7] = [
    "start-budget",
    "start-failed",
    "profile-budget",
    "profile-node-limit",
    "heap-pressure",
    "write-backpressure",
    "profile-error",
];

fn safe_number_json(value: Option<&Json>) -> Json {
    let number = safe_number(value);
    if number.fract() == 0.0 && number <= 9_007_199_254_740_991.0 {
        Json::Number((number as u64).into())
    } else {
        Json::Number(serde_json::Number::from_f64(number).unwrap_or_else(|| 0.into()))
    }
}

fn safe_number(value: Option<&Json>) -> f64 {
    match value {
        Some(Json::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

fn safe_token(value: Option<&Json>) -> String {
    match value {
        Some(Json::String(text))
            if !text.is_empty()
                && text.len() <= 80
                && text.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                }) =>
        {
            text.clone()
        }
        _ => String::new(),
    }
}

fn safe_stack_name(value: Option<&Json>) -> String {
    match value {
        Some(Json::String(text))
            if text.len() <= 64
                && text.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(byte, b'_' | b'$' | b'.' | b'[' | b']' | b'<' | b'>' | b'-')
                }) =>
        {
            text.clone()
        }
        _ => String::new(),
    }
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn sanitize_cli_memory_diagnostic(value: &Json) -> Option<Json> {
    let raw = value.as_object()?;
    if raw.get("format").and_then(Json::as_str) != Some("witcode-cli-memory-v1") {
        return None;
    }
    let samples_raw = raw.get("samples")?.as_array()?;
    let sampler = raw.get("sampler")?.as_object()?;
    let state = sampler.get("state").and_then(Json::as_str)?;
    if !matches!(
        state,
        "active" | "unsupported" | "budget-exceeded" | "error"
    ) {
        return None;
    }

    let mut samples = Vec::new();
    for item in samples_raw
        .iter()
        .rev()
        .take(CLI_MEMORY_MAX_SAMPLES)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let Some(row) = item.as_object() else {
            continue;
        };
        let mut counters = Map::new();
        if let Some(raw_counters) = row.get("counters").and_then(Json::as_object) {
            for key in CLI_MEMORY_COUNTER_KEYS {
                if let Some(Json::Number(_)) = raw_counters.get(key) {
                    counters.insert(key.to_owned(), safe_number_json(raw_counters.get(key)));
                }
            }
        }
        let mut sample = Map::new();
        sample.insert("at".to_owned(), safe_number_json(row.get("at")));
        for key in CLI_MEMORY_FIELDS {
            sample.insert(key.to_owned(), safe_number_json(row.get(key)));
        }
        sample.insert("counters".to_owned(), Json::Object(counters));
        samples.push(Json::Object(sample));
    }

    let mut allocations = Vec::new();
    if let Some(items) = raw.get("allocations").and_then(Json::as_array) {
        for item in items.iter().take(CLI_MEMORY_MAX_ALLOCATIONS) {
            let Some(row) = item.as_object() else {
                continue;
            };
            let Some(stack_items) = row.get("stack").and_then(Json::as_array) else {
                continue;
            };
            let mut stack = Vec::new();
            for frame_item in stack_items
                .iter()
                .rev()
                .take(CLI_MEMORY_MAX_STACK_DEPTH)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                let Some(frame) = frame_item.as_object() else {
                    continue;
                };
                stack.push(json!({
                    "name": safe_stack_name(frame.get("name")),
                    "line": safe_number_json(frame.get("line")),
                    "column": safe_number_json(frame.get("column")),
                }));
            }
            allocations.push(json!({
                "bytes": safe_number_json(row.get("bytes")),
                "stack": stack,
            }));
        }
    }

    let degradation = sampler.get("degradation").and_then(Json::as_object);
    let reason = degradation
        .and_then(|object| object.get("reason"))
        .and_then(Json::as_str)
        .filter(|reason| CLI_MEMORY_DEGRADATION_REASONS.contains(reason));

    let instance_id = raw
        .get("instanceId")
        .and_then(Json::as_str)
        .filter(|text| {
            text.len() == 36 && is_lower_hex(text.replace('-', "").as_str()) && text.contains('-')
        })
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    let bundle_sha256 = raw
        .get("bundleSha256")
        .and_then(Json::as_str)
        .filter(|text| text.len() == 64 && is_lower_hex(text))
        .map(ToOwned::to_owned)
        .unwrap_or_default();

    let mut sampler_out = Map::new();
    sampler_out.insert("state".to_owned(), Json::String(state.to_owned()));
    sampler_out.insert(
        "intervalBytes".to_owned(),
        safe_number_json(sampler.get("intervalBytes")),
    );
    sampler_out.insert(
        "windowStartedAt".to_owned(),
        safe_number_json(sampler.get("windowStartedAt")),
    );
    sampler_out.insert(
        "profileCapturedAt".to_owned(),
        safe_number_json(sampler.get("profileCapturedAt")),
    );
    sampler_out.insert(
        "durationMs".to_owned(),
        safe_number_json(sampler.get("durationMs")),
    );
    if let (Some(degradation), Some(reason)) = (degradation, reason) {
        sampler_out.insert(
            "degradation".to_owned(),
            json!({
                "reason": reason,
                "at": safe_number_json(degradation.get("at")),
                "durationMs": safe_number_json(degradation.get("durationMs")),
            }),
        );
    }

    Some(json!({
        "format": "witcode-cli-memory-v1",
        "timestamp": safe_number_json(raw.get("timestamp")),
        "instanceId": instance_id,
        "pid": safe_number_json(raw.get("pid")),
        "version": safe_token(raw.get("version")),
        "commit": safe_token(raw.get("commit")),
        "node": safe_token(raw.get("node")),
        "v8": safe_token(raw.get("v8")),
        "bundleSha256": bundle_sha256,
        "sampler": Json::Object(sampler_out),
        "samples": samples,
        "allocations": allocations,
    }))
}
