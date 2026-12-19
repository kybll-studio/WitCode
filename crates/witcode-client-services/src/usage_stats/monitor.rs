//! Response mappers ported from `bigmodelUsageMonitorMapper.ts` and
//! `bigmodelUsageMonitorRange.ts`.

use std::collections::{BTreeMap, HashMap};

use chrono::TimeZone;

use crate::error::ServiceResult;

use serde_json::{json, Map, Value as Json};

use crate::tz::{
    add_days_to_date_key, date_key_to_utc_day_index, format_date_in_time_zone,
    utc_day_index_to_date_key,
};

use super::numbers::{js_num, json_number_array_lenient, number_from_json, to_finite_number};

const ESTIMATED_TOKEN_CHAR_DIVISOR: i64 = 3;

fn value_at<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    value.as_object().and_then(|object| object.get(key))
}

fn object_at<'a>(value: &'a Json, key: &str) -> Option<&'a Map<String, Json>> {
    value_at(value, key).and_then(Json::as_object)
}

fn array_at<'a>(value: &'a Json, key: &str) -> Option<&'a Vec<Json>> {
    value_at(value, key).and_then(Json::as_array)
}

#[allow(dead_code)]
fn nested_array<'a>(value: &'a Json, key: &str, inner: &str) -> Option<&'a Vec<Json>> {
    array_at(value_at(value, key)?, inner)
}

fn string_at<'a>(value: &'a Json, key: &str) -> Option<&'a str> {
    value_at(value, key).and_then(Json::as_str)
}

fn json_to_number_series(value: Option<&Json>) -> Vec<f64> {
    value
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| to_finite_number(Some(item)).unwrap_or(0.0))
                .collect()
        })
        .unwrap_or_default()
}

fn series_numbers_to_json(values: &[f64]) -> Json {
    Json::Array(values.iter().map(|value| js_num(*value)).collect())
}

fn sum_numbers(values: &[f64]) -> f64 {
    values.iter().sum()
}

fn sum_series(series_list: &[Option<&Json>]) -> Option<Vec<f64>> {
    let max_len = series_list
        .iter()
        .map(|series| {
            series
                .and_then(Json::as_array)
                .map(|items| items.len())
                .unwrap_or(0)
        })
        .max()
        .unwrap_or(0);
    if max_len == 0 {
        return None;
    }
    let mut output = vec![0.0; max_len];
    for series in series_list {
        if let Some(items) = series.and_then(Json::as_array) {
            for (index, item) in items.iter().enumerate() {
                output[index] += to_finite_number(Some(item)).unwrap_or(0.0);
            }
        }
    }
    Some(output)
}

fn pick_first_non_empty_series(series_list: &[Option<&Json>]) -> Option<Vec<f64>> {
    for series in series_list {
        if let Some(items) = series.and_then(Json::as_array) {
            if items
                .iter()
                .any(|value| to_finite_number(Some(value)).unwrap_or(0.0) > 0.0)
            {
                return Some(json_to_number_series(*series));
            }
        }
    }
    None
}

fn normalize_number_series(values: Option<&Json>) -> Vec<f64> {
    json_to_number_series(values)
}

fn normalize_number_series_json(values: Option<&Json>) -> Json {
    Json::Array(
        normalize_number_series(values)
            .into_iter()
            .map(js_num)
            .collect(),
    )
}

fn normalize_axis_value(value: &str, granularity: &str) -> String {
    if granularity == "hour" {
        if let Some(time_match) = extract_hour_minute_second(value) {
            return time_match;
        }
    }
    if let Some(date) = extract_date(value) {
        return date;
    }
    value.to_owned()
}

fn extract_hour_minute_second(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index + 4 < bytes.len() + 1 {
        // Look for HH:MM at bytes indices.
        if index + 4 < bytes.len() + 1 && index + 5 <= bytes.len() {
            let slice = &bytes[index..];
            if slice.len() >= 5
                && slice[0].is_ascii_digit()
                && slice[1].is_ascii_digit()
                && slice[2] == b':'
                && slice[3].is_ascii_digit()
                && slice[4].is_ascii_digit()
            {
                let hour = &value[index..index + 2];
                let minute = &value[index + 3..index + 5];
                let mut second = "00".to_owned();
                if slice.len() >= 8
                    && slice[5] == b':'
                    && slice[6].is_ascii_digit()
                    && slice[7].is_ascii_digit()
                {
                    second = value[index + 6..index + 8].to_owned();
                }
                return Some(format!("{hour}:{minute}:{second}"));
            }
        }
        index += 1;
    }
    None
}

fn extract_date(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    for index in 0..bytes.len() {
        if index + 10 > bytes.len() {
            break;
        }
        let slice = &bytes[index..];
        if slice.len() >= 10
            && slice[0..4].iter().all(u8::is_ascii_digit)
            && slice[4] == b'-'
            && slice[5].is_ascii_digit()
            && slice[6].is_ascii_digit()
            && slice[7] == b'-'
            && slice[8].is_ascii_digit()
            && slice[9].is_ascii_digit()
        {
            return Some(value[index..index + 10].to_owned());
        }
    }
    None
}

fn align_usage_series(
    source_x_time: &[String],
    target_x_time: &[String],
    values: Option<&Json>,
    granularity: &str,
) -> Vec<f64> {
    let source_values = json_to_number_series(values);
    if source_x_time.is_empty() && source_values.len() == target_x_time.len() {
        return source_values;
    }
    let mut values_by_time: HashMap<String, f64> = HashMap::new();
    for (index, time) in source_x_time.iter().enumerate() {
        values_by_time.insert(
            normalize_axis_value(time, granularity),
            source_values.get(index).copied().unwrap_or(0.0),
        );
    }
    target_x_time
        .iter()
        .enumerate()
        .map(|(index, time)| {
            let normalized = normalize_axis_value(time, granularity);
            values_by_time.get(&normalized).copied().unwrap_or_else(|| {
                if source_x_time.is_empty() {
                    source_values.get(index).copied().unwrap_or(0.0)
                } else {
                    0.0
                }
            })
        })
        .collect()
}

fn source_x_time_list(payload: &Json, key: &str) -> Vec<String> {
    array_at(payload, key)
        .map(|items| {
            items
                .iter()
                .filter_map(Json::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn build_tool_usages(tool_data: &Json) -> Vec<Json> {
    let total_usage = value_at(tool_data, "totalUsage");
    let mut tools = Vec::new();
    type ToolDefinition<'a> = (&'a str, &'a str, Option<&'a Vec<Json>>, Option<f64>);
    let defs: Vec<ToolDefinition> = vec![
        (
            "network-search",
            "联网搜索 MCP",
            array_at(tool_data, "networkSearchCount"),
            total_usage
                .and_then(|usage| value_at(usage, "totalNetworkSearchCount"))
                .and_then(Json::as_f64),
        ),
        (
            "web-reader",
            "网页读取 MCP",
            array_at(tool_data, "webReadMcpCount"),
            total_usage
                .and_then(|usage| value_at(usage, "totalWebReadMcpCount"))
                .and_then(Json::as_f64),
        ),
        (
            "zread",
            "开源仓库 MCP",
            array_at(tool_data, "zreadMcpCount"),
            total_usage
                .and_then(|usage| value_at(usage, "totalZreadMcpCount"))
                .and_then(Json::as_f64),
        ),
    ];
    for (tool_code, display_name, daily, total) in defs {
        let daily_calls: Vec<Json> = match daily {
            Some(items) => json_number_array_lenient(Some(&Json::Array(items.clone()))),
            None => Vec::new(),
        };
        let total_calls = match total {
            Some(total) => total,
            None => daily
                .map(|items| {
                    items
                        .iter()
                        .map(|value| value.as_f64().unwrap_or(0.0))
                        .sum()
                })
                .unwrap_or(0.0),
        };
        tools.push(json!({
            "toolCode": tool_code,
            "displayName": display_name,
            "totalCalls": js_num(total_calls),
            "dailyCalls": daily_calls,
        }));
    }
    let total_search_mcp = total_usage
        .and_then(|usage| value_at(usage, "totalSearchMcpCount"))
        .and_then(Json::as_f64)
        .unwrap_or(0.0);
    if total_search_mcp > 0.0 {
        tools.push(json!({
            "toolCode": "search-mcp",
            "displayName": "Search MCP",
            "totalCalls": js_num(total_search_mcp),
            "dailyCalls": [],
        }));
    }
    tools
}

/// Port of `buildUsageStatsSnapshotFromMonitor`.
pub fn build_usage_stats_snapshot_from_monitor(
    range: &str,
    time_zone: Option<&str>,
    generated_at: i64,
    model_data: &Json,
    tool_data: &Json,
) -> Json {
    let x_time = source_x_time_list(model_data, "x_time");
    let tokens_usage = json_to_number_series(
        array_at(model_data, "tokensUsage")
            .map(|_| value_at(model_data, "tokensUsage").unwrap_or(&Json::Null)),
    );
    let model_call_count = json_to_number_series(
        array_at(model_data, "modelCallCount")
            .map(|_| value_at(model_data, "modelCallCount").unwrap_or(&Json::Null)),
    );

    let mut daily: Vec<Json> = Vec::with_capacity(x_time.len());
    for (index, date) in x_time.iter().enumerate() {
        let total_estimated_tokens = tokens_usage.get(index).copied().unwrap_or(0.0);
        let message_count = model_call_count.get(index).copied().unwrap_or(0.0);
        daily.push(json!({
            "date": date,
            "label": date,
            "totalCharacters": js_num(total_estimated_tokens * ESTIMATED_TOKEN_CHAR_DIVISOR as f64),
            "totalEstimatedTokens": js_num(total_estimated_tokens),
            "sessionCount": if message_count > 0.0 { 1 } else { 0 },
            "messageCount": js_num(message_count),
            "activityScore": js_num(total_estimated_tokens),
        }));
    }

    let total_usage = value_at(model_data, "totalUsage");
    let total_tokens = total_usage
        .and_then(|usage| value_at(usage, "totalTokensUsage"))
        .and_then(|value| number_from_json(Some(value)))
        .unwrap_or(0.0);
    let total_calls = total_usage
        .and_then(|usage| value_at(usage, "totalModelCallCount"))
        .and_then(|value| number_from_json(Some(value)))
        .unwrap_or(0.0);
    let daily_tokens: Vec<f64> = daily
        .iter()
        .map(|day| {
            day.get("totalEstimatedTokens")
                .and_then(Json::as_f64)
                .unwrap_or(0.0)
        })
        .collect();
    let active_day_count = daily_tokens.iter().filter(|tokens| **tokens > 0.0).count();
    let mut most_active_day: Option<usize> = None;
    for (index, tokens) in daily_tokens.iter().enumerate() {
        match most_active_day {
            None => most_active_day = Some(index),
            Some(best) if *tokens > daily_tokens[best] => most_active_day = Some(index),
            _ => {}
        }
    }
    let most_active_day_json = most_active_day
        .and_then(|index| daily.get(index).cloned())
        .unwrap_or(Json::Null);
    let first_active = daily_tokens.iter().position(|tokens| *tokens > 0.0);
    let last_active = daily_tokens
        .iter()
        .enumerate()
        .rev()
        .find(|(_, tokens)| **tokens > 0.0)
        .map(|(index, _)| index);

    let summary_list: Vec<&Json> = total_usage
        .and_then(|usage| array_at(usage, "modelSummaryList"))
        .or_else(|| array_at(model_data, "modelSummaryList"))
        .map(|items| items.iter().collect())
        .unwrap_or_default();
    let mut models: Vec<(String, f64, f64)> = Vec::new();
    for entry in summary_list {
        let Some(model_name) = string_at(entry, "modelName").filter(|name| !name.is_empty()) else {
            continue;
        };
        let total_estimated_tokens = value_at(entry, "totalTokens")
            .and_then(|value| number_from_json(Some(value)))
            .unwrap_or(0.0);
        let share = if total_tokens > 0.0 {
            total_estimated_tokens / total_tokens
        } else {
            0.0
        };
        models.push((model_name.to_owned(), total_estimated_tokens, share));
    }
    models.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let models_json: Vec<Json> = models
        .iter()
        .map(|(model_id, tokens, share)| {
            json!({
                "modelId": model_id,
                "totalCharacters": js_num(tokens * ESTIMATED_TOKEN_CHAR_DIVISOR as f64),
                "totalEstimatedTokens": js_num(*tokens),
                "inputCharacters": 0,
                "inputEstimatedTokens": 0,
                "outputCharacters": 0,
                "outputEstimatedTokens": 0,
                "sessionCount": 0,
                "messageCount": 0,
                "share": js_num(*share),
            })
        })
        .collect();
    let favorite_model = models.first().map(|(model_id, tokens, share)| {
        json!({
            "modelId": model_id,
            "totalCharacters": js_num(tokens * ESTIMATED_TOKEN_CHAR_DIVISOR as f64),
            "totalEstimatedTokens": js_num(*tokens),
            "share": js_num(*share),
        })
    });
    let first_active_date = first_active
        .and_then(|index| daily.get(index))
        .and_then(|day| day.get("date").cloned())
        .unwrap_or(Json::Null);
    let last_active_date = last_active
        .and_then(|index| daily.get(index))
        .and_then(|day| day.get("date").cloned())
        .unwrap_or(Json::Null);
    let max_activity_score = daily_tokens.iter().copied().fold(0.0_f64, f64::max);

    json!({
        "range": range,
        "generatedAt": generated_at,
        "timeZone": time_zone.unwrap_or("UTC"),
        "estimatedTokenCharDivisor": ESTIMATED_TOKEN_CHAR_DIVISOR,
        "summary": {
            "totalSessions": js_num(total_calls),
            "totalCharacters": js_num(total_tokens * ESTIMATED_TOKEN_CHAR_DIVISOR as f64),
            "totalEstimatedTokens": js_num(total_tokens),
            "totalMessages": js_num(total_calls),
            "activeDays": active_day_count,
            "mostActiveDay": most_active_day_json,
            "favoriteModel": favorite_model.unwrap_or(Json::Null),
            "longestSessionMs": 0,
            "longestStreakDays": 0,
            "currentStreakDays": 0,
            "firstActivityDate": first_active_date,
            "lastActivityDate": last_active_date,
            "peakHour": Json::Null,
        },
        "daily": daily,
        // Heatmap structure kept empty to satisfy downstream shape.
        "heatmap": {
            "startDate": first_active_date,
            "endDate": last_active_date,
            "maxActivityScore": js_num(max_activity_score),
            "weeks": [],
            "monthLabels": [],
        },
        "models": models_json,
        "source": "bigmodel-monitor",
        "tools": build_tool_usages(tool_data),
    })
}

// ── Coding Plan usage mapping ───────────────────────────────────────────────

#[derive(Debug, Clone)]
struct CreditModelData {
    model_name: String,
    sort_order: f64,
    tokens_usage: Vec<f64>,
    credits_usage: Vec<f64>,
    cached_input_tokens_usage: Vec<f64>,
    uncached_input_tokens_usage: Vec<f64>,
    output_tokens_usage: Vec<f64>,
    cached_input_credits_usage: Vec<f64>,
    uncached_input_credits_usage: Vec<f64>,
    output_credits_usage: Vec<f64>,
    total_tokens: f64,
    total_credits: f64,
}

impl CreditModelData {
    fn to_json(&self) -> Json {
        json!({
            "modelName": self.model_name,
            "sortOrder": js_num(self.sort_order),
            "tokensUsage": series_numbers_to_json(&self.tokens_usage),
            "creditsUsage": series_numbers_to_json(&self.credits_usage),
            "cachedInputTokensUsage": series_numbers_to_json(&self.cached_input_tokens_usage),
            "uncachedInputTokensUsage": series_numbers_to_json(&self.uncached_input_tokens_usage),
            "outputTokensUsage": series_numbers_to_json(&self.output_tokens_usage),
            "cachedInputCreditsUsage": series_numbers_to_json(&self.cached_input_credits_usage),
            "uncachedInputCreditsUsage": series_numbers_to_json(&self.uncached_input_credits_usage),
            "outputCreditsUsage": series_numbers_to_json(&self.output_credits_usage),
            "totalTokens": js_num(self.total_tokens),
            "totalCredits": js_num(self.total_credits),
        })
    }

    fn to_summary_json(&self) -> Json {
        json!({
            "modelName": self.model_name,
            "totalTokens": js_num(self.total_tokens),
            "totalCredits": js_num(self.total_credits),
            "sortOrder": js_num(self.sort_order),
        })
    }
}

#[derive(Debug, Clone)]
struct CreditToolData {
    tool_code: String,
    tool_name: String,
    sort_order: f64,
    usage_count: Vec<f64>,
    credits_usage: Vec<f64>,
    total_usage_count: f64,
    total_credits: f64,
}

impl CreditToolData {
    fn to_json(&self) -> Json {
        json!({
            "toolCode": self.tool_code,
            "toolName": self.tool_name,
            "sortOrder": js_num(self.sort_order),
            "usageCount": series_numbers_to_json(&self.usage_count),
            "creditsUsage": series_numbers_to_json(&self.credits_usage),
            "totalUsageCount": js_num(self.total_usage_count),
            "totalCredits": js_num(self.total_credits),
        })
    }

    fn to_summary_json(&self) -> Json {
        json!({
            "toolCode": self.tool_code,
            "toolName": self.tool_name,
            "totalUsageCount": js_num(self.total_usage_count),
            "totalCredits": js_num(self.total_credits),
            "sortOrder": js_num(self.sort_order),
        })
    }
}

fn sort_order_of(item: &Json, index: usize) -> f64 {
    value_at(item, "sortOrder")
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(index as f64)
}

fn is_breakdown_bucket(item: &Json) -> bool {
    const CODES: [&str; 9] = [
        "cached_input",
        "cachedInput",
        "cache_input",
        "cacheInput",
        "uncached_input",
        "uncachedInput",
        "output",
        "output_tokens",
        "outputTokens",
    ];
    if let Some(code) = string_at(item, "modelCode").map(str::trim) {
        if CODES.contains(&code) {
            return true;
        }
    }
    if let Some(name) = string_at(item, "modelName").map(|value| value.trim().to_lowercase()) {
        return name == "缓存" || name == "未缓存" || name == "输出";
    }
    false
}

fn normalize_credit_model_data_list(
    payload: &Json,
    target_x_time: &[String],
    granularity: &str,
) -> Vec<CreditModelData> {
    let source_x_time = source_x_time_list(payload, "xTime");
    let mut items = Vec::new();
    let Some(list) = array_at(payload, "modelDataList") else {
        return items;
    };
    for (index, item) in list.iter().enumerate() {
        if !item.is_object() {
            continue;
        }
        let has_name = string_at(item, "modelName")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        let has_code = string_at(item, "modelCode")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if !has_name && !has_code {
            continue;
        }
        if is_breakdown_bucket(item) {
            continue;
        }
        let cached_input_tokens_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            value_at(item, "cachedInputTokensUsage"),
            granularity,
        );
        let uncached_input_tokens_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            value_at(item, "uncachedInputTokensUsage"),
            granularity,
        );
        let output_tokens_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            value_at(item, "outputTokensUsage"),
            granularity,
        );
        let cached_input_credits_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            value_at(item, "cachedInputCreditsUsage"),
            granularity,
        );
        let uncached_input_credits_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            value_at(item, "uncachedInputCreditsUsage"),
            granularity,
        );
        let output_credits_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            value_at(item, "outputCreditsUsage"),
            granularity,
        );
        let summed_tokens = sum_series(&[
            value_at(item, "cachedInputTokensUsage"),
            value_at(item, "uncachedInputTokensUsage"),
            value_at(item, "outputTokensUsage"),
        ]);
        let token_series = pick_first_non_empty_series(&[
            value_at(item, "totalTokensUsage"),
            value_at(item, "tokensUsage"),
        ])
        .or_else(|| {
            summed_tokens.map(|values| {
                values
                    .into_iter()
                    .map(|value| if value.is_finite() { value } else { 0.0 })
                    .collect()
            })
        })
        .unwrap_or_default();
        let summed_credits = sum_series(&[
            value_at(item, "cachedInputCreditsUsage"),
            value_at(item, "uncachedInputCreditsUsage"),
            value_at(item, "outputCreditsUsage"),
        ]);
        let credit_series = pick_first_non_empty_series(&[value_at(item, "totalCreditsUsage")])
            .or_else(|| {
                summed_credits.map(|values| {
                    values
                        .into_iter()
                        .map(|value| if value.is_finite() { value } else { 0.0 })
                        .collect()
                })
            })
            .unwrap_or_default();
        let model_name = string_at(item, "modelName")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                string_at(item, "modelCode")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or("unknown")
            .to_owned();
        let tokens_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            Some(&series_numbers_to_json(&token_series)),
            granularity,
        );
        let credits_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            Some(&series_numbers_to_json(&credit_series)),
            granularity,
        );
        let total_tokens = to_finite_number(value_at(item, "totalTokens"))
            .unwrap_or_else(|| sum_numbers(&token_series));
        let total_credits = to_finite_number(value_at(item, "totalCredits"))
            .unwrap_or_else(|| sum_numbers(&credit_series));
        items.push(CreditModelData {
            model_name,
            sort_order: sort_order_of(item, index),
            tokens_usage,
            credits_usage,
            cached_input_tokens_usage,
            uncached_input_tokens_usage,
            output_tokens_usage,
            cached_input_credits_usage,
            uncached_input_credits_usage,
            output_credits_usage,
            total_tokens,
            total_credits,
        });
    }
    items.sort_by(|left, right| {
        left.sort_order
            .partial_cmp(&right.sort_order)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    items
}

fn normalize_credit_tool_data_list(
    payload: &Json,
    target_x_time: &[String],
    granularity: &str,
) -> Vec<CreditToolData> {
    let source_x_time = source_x_time_list(payload, "xTime");
    let mut items = Vec::new();
    let Some(list) = array_at(payload, "mcpDataList") else {
        return items;
    };
    for (index, item) in list.iter().enumerate() {
        if !item.is_object() {
            continue;
        }
        let non_empty = |key: &str| {
            string_at(item, key)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        if non_empty("mcpCode").is_none()
            && non_empty("mcpName").is_none()
            && non_empty("toolCode").is_none()
            && non_empty("toolName").is_none()
        {
            continue;
        }
        let usage_series = pick_first_non_empty_series(&[
            value_at(item, "mcpCallCount"),
            value_at(item, "usageCount"),
        ])
        .unwrap_or_default();
        let credit_series = json_to_number_series(value_at(item, "creditsUsage"));
        let tool_code = non_empty("mcpCode")
            .or_else(|| non_empty("toolCode"))
            .or_else(|| non_empty("mcpName"))
            .unwrap_or("unknown")
            .to_owned();
        let tool_name = non_empty("mcpName")
            .or_else(|| non_empty("toolName"))
            .or_else(|| non_empty("mcpCode"))
            .unwrap_or(tool_code.as_str())
            .to_owned();
        let usage_json = series_numbers_to_json(&usage_series);
        let credit_json = series_numbers_to_json(&credit_series);
        let usage_count = align_usage_series(
            &source_x_time,
            target_x_time,
            Some(&usage_json),
            granularity,
        );
        let credits_usage = align_usage_series(
            &source_x_time,
            target_x_time,
            Some(&credit_json),
            granularity,
        );
        let total_usage_count = to_finite_number(value_at(item, "totalUsageCount"))
            .unwrap_or_else(|| sum_numbers(&usage_series));
        let total_credits = to_finite_number(value_at(item, "totalCredits"))
            .unwrap_or_else(|| sum_numbers(&credit_series));
        items.push(CreditToolData {
            tool_code,
            tool_name,
            sort_order: sort_order_of(item, index),
            usage_count,
            credits_usage,
            total_usage_count,
            total_credits,
        });
    }
    items.sort_by(|left, right| {
        left.sort_order
            .partial_cmp(&right.sort_order)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    items
}

#[allow(dead_code)]
fn derive_granularity(x_time: &[String]) -> &'static str {
    if x_time
        .iter()
        .any(|value| extract_hour_minute_second(value).is_some())
    {
        "hour"
    } else {
        "day"
    }
}

fn sum_credit_model_tokens(payload: &Json) -> f64 {
    let Some(items) = array_at(payload, "modelDataList") else {
        return 0.0;
    };
    let objects: Vec<&Json> = items.iter().filter(|item| item.is_object()).collect();
    let has_real_model_row = objects.iter().any(|item| !is_breakdown_bucket(item));
    let effective: Vec<&Json> = if has_real_model_row {
        objects
            .into_iter()
            .filter(|item| !is_breakdown_bucket(item))
            .collect()
    } else {
        objects
    };
    let mut values: Vec<f64> = Vec::new();
    for item in effective {
        let summed = sum_series(&[
            value_at(item, "cachedInputTokensUsage"),
            value_at(item, "uncachedInputTokensUsage"),
            value_at(item, "outputTokensUsage"),
        ]);
        let token_series = pick_first_non_empty_series(&[
            value_at(item, "totalTokensUsage"),
            value_at(item, "tokensUsage"),
        ])
        .or_else(|| {
            summed.map(|values| {
                values
                    .into_iter()
                    .map(|value| if value.is_finite() { value } else { 0.0 })
                    .collect()
            })
        })
        .unwrap_or_default();
        match to_finite_number(value_at(item, "totalTokens")) {
            Some(total) => values.push(total),
            None => values.extend(token_series),
        }
    }
    sum_numbers(&values)
}

fn build_detail_summary(summary: Option<&Map<String, Json>>) -> Json {
    let metric = |key: &str, field: &str| -> Option<f64> {
        summary
            .and_then(|object| object.get(key))
            .and_then(Json::as_object)
            .and_then(|object| object.get(field))
            .and_then(|value| to_finite_number(Some(value)))
    };
    json!({
        "cacheHitRate": metric("cacheHitRate", "value").map(js_num).unwrap_or(Json::Null),
        "cacheHitRateTrend": metric("cacheHitRate", "trend").map(js_num).unwrap_or(Json::Null),
        "totalCredits": js_num(metric("totalCredits", "value").unwrap_or(0.0)),
        "totalCreditsTrend": metric("totalCredits", "trend").map(js_num).unwrap_or(Json::Null),
        "averageDailyCredits": js_num(metric("averageDailyCredits", "value").unwrap_or(0.0)),
        "averageDailyCreditsTrend": metric("averageDailyCredits", "trend").map(js_num).unwrap_or(Json::Null),
    })
}

fn level_for_tokens(value: f64, max: f64) -> i64 {
    if value <= 0.0 || max <= 0.0 {
        return 0;
    }
    let scaled = ((value / max) * 4.0).ceil();
    scaled.clamp(1.0, 4.0) as i64
}

fn is_date_key(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn build_activity_heatmap(series: &[Json]) -> Json {
    struct Cell {
        date: String,
        total_tokens: f64,
        turn_count: f64,
        tool_call_count: f64,
    }
    let mut cells: Vec<Cell> = Vec::new();
    for item in series {
        if !item.is_object() {
            continue;
        }
        let date = string_at(item, "date")
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let total_tokens = to_finite_number(value_at(item, "totalTokens")).unwrap_or(0.0);
        let turn_count = to_finite_number(value_at(item, "modelCallCount")).unwrap_or(0.0);
        let tool_call_count = to_finite_number(value_at(item, "mcpCalls")).unwrap_or(0.0);
        if !is_date_key(&date) {
            continue;
        }
        cells.push(Cell {
            date,
            total_tokens,
            turn_count,
            tool_call_count,
        });
    }
    cells.sort_by(|left, right| left.date.cmp(&right.date));
    let max_tokens = cells
        .iter()
        .map(|cell| cell.total_tokens)
        .fold(0.0_f64, f64::max);
    let start_date = cells
        .first()
        .map(|cell| Json::String(cell.date.clone()))
        .unwrap_or(Json::Null);
    let end_date = cells
        .last()
        .map(|cell| Json::String(cell.date.clone()))
        .unwrap_or(Json::Null);
    let mut by_date: HashMap<&str, &Cell> = HashMap::new();
    for cell in &cells {
        by_date.insert(cell.date.as_str(), cell);
    }
    let mut week_starts: BTreeMap<i64, Vec<Json>> = BTreeMap::new();
    for cell in &cells {
        let Some(day_index) = date_key_to_utc_day_index(&cell.date) else {
            continue;
        };
        let weekday = chrono::DateTime::from_timestamp_millis(day_index * 86_400_000)
            .map(|dt| {
                use chrono::Datelike;
                dt.weekday().num_days_from_sunday() as i64
            })
            .unwrap_or(0);
        let week_start = day_index - weekday;
        week_starts.entry(week_start).or_insert_with(|| {
            let mut days = Vec::with_capacity(7);
            for offset in 0..7 {
                let date = utc_day_index_to_date_key(week_start + offset);
                match by_date.get(date.as_str()) {
                    Some(source) => days.push(json!({
                        "date": date,
                        "level": level_for_tokens(source.total_tokens, max_tokens),
                        "totalTokens": js_num(source.total_tokens),
                        "turnCount": js_num(source.turn_count),
                        "toolCallCount": js_num(source.tool_call_count),
                    })),
                    None => days.push(Json::Null),
                }
            }
            days
        });
    }
    let weeks: Vec<Json> = week_starts
        .into_values()
        .enumerate()
        .map(|(index, days)| {
            json!({
                "weekIndex": index,
                "days": days,
            })
        })
        .collect();
    json!({
        "startDate": start_date,
        "endDate": end_date,
        "maxTokens": js_num(max_tokens),
        "weeks": weeks,
    })
}

pub struct CodingPlanUsageBuildParams<'a> {
    pub request_range: &'a str,
    pub provider_id: &'a str,
    pub provider_name: &'a str,
    pub quota: Option<Json>,
    pub granularity: &'a str,
    pub x_time: Vec<String>,
    pub start_date_key: &'a str,
    pub end_date_key: &'a str,
    pub activity_data: &'a Json,
    pub model_detail_data: &'a Json,
    pub tool_detail_data: &'a Json,
    pub health_data: &'a Json,
    pub generated_at: i64,
}

/// Port of `buildCodingPlanUsageSnapshotFromMonitor`.
pub fn build_coding_plan_usage_snapshot_from_monitor(
    params: &CodingPlanUsageBuildParams<'_>,
) -> Json {
    let model_usage = object_at(params.model_detail_data, "modelUsage");
    let tool_usage = object_at(params.tool_detail_data, "mcpUsage");
    let model_detail = model_usage.map(|map| Json::Object(map.clone()));
    let tool_detail = tool_usage.map(|map| Json::Object(map.clone()));

    let model_data_list = match &model_detail {
        Some(detail) => {
            normalize_credit_model_data_list(detail, &params.x_time, params.granularity)
        }
        None => Vec::new(),
    };
    let model_summary_list: Vec<Json> = model_data_list
        .iter()
        .map(CreditModelData::to_summary_json)
        .collect();
    let tool_data_list = match &tool_detail {
        Some(detail) => normalize_credit_tool_data_list(detail, &params.x_time, params.granularity),
        None => Vec::new(),
    };
    let tool_summary_list: Vec<Json> = tool_data_list
        .iter()
        .map(CreditToolData::to_summary_json)
        .collect();
    let total_tokens_usage = match &model_detail {
        Some(detail) => sum_credit_model_tokens(detail),
        None => 0.0,
    };
    let total_model_call_count = model_detail
        .as_ref()
        .and_then(|detail| array_at(detail, "modelDataList"))
        .map(|items| items.len() as f64)
        .unwrap_or(0.0);

    let activity_summary = object_at(params.activity_data, "summary");
    let activity_series: Vec<Json> = array_at(params.activity_data, "series")
        .cloned()
        .unwrap_or_default();
    let heatmap = build_activity_heatmap(&activity_series);
    let favorite_model_name = model_data_list
        .first()
        .map(|model| Json::String(model.model_name.clone()))
        .unwrap_or(Json::Null);
    let summary_value = |key: &str| -> f64 {
        activity_summary
            .and_then(|summary| summary.get(key))
            .and_then(|value| to_finite_number(Some(value)))
            .unwrap_or(0.0)
    };
    let peak_date = activity_summary
        .and_then(|summary| summary.get("peakDailyTokensDate"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| Json::String(value.to_owned()))
        .unwrap_or(Json::Null);

    let health_x_time = value_at(params.health_data, "x_time")
        .or_else(|| value_at(params.health_data, "xTime"))
        .and_then(|value| value.as_array())
        .map(|items| {
            Json::Array(
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(|text| Json::String(text.to_owned())))
                    .collect(),
            )
        })
        .unwrap_or_else(|| Json::Array(Vec::new()));

    json!({
        "range": params.request_range,
        "rangeStartDate": params.start_date_key,
        "rangeEndDate": params.end_date_key,
        "generatedAt": params.generated_at,
        "sourceProvider": {
            "id": params.provider_id,
            "name": params.provider_name,
        },
        "quota": params.quota.clone().unwrap_or(Json::Null),
        "activity": {
            "summary": {
                "totalTokens": js_num(summary_value("totalTokens")),
                "peakDailyTokens": js_num(summary_value("peakDailyTokens")),
                "peakDailyTokensDate": peak_date,
                "totalUsageDurationMs": js_num(summary_value("totalUsageDurationMs")),
                "currentStreakDays": js_num(summary_value("currentStreakDays")),
                "longestStreakDays": js_num(summary_value("longestStreakDays")),
                "favoriteModelName": favorite_model_name,
            },
            "heatmap": heatmap,
        },
        "detail": {
            "model": build_detail_summary(object_at(params.model_detail_data, "summary")),
            "tool": build_detail_summary(object_at(params.tool_detail_data, "summary")),
        },
        "modelUsage": {
            "xTime": params.x_time,
            "granularity": params.granularity,
            "totalModelCallCount": js_num(total_model_call_count),
            "totalTokensUsage": js_num(total_tokens_usage),
            "modelDataList": model_data_list.iter().map(CreditModelData::to_json).collect::<Vec<_>>(),
            "modelSummaryList": model_summary_list,
        },
        "toolUsage": {
            "xTime": params.x_time,
            "granularity": params.granularity,
            "toolDataList": tool_data_list.iter().map(CreditToolData::to_json).collect::<Vec<_>>(),
            "toolSummaryList": tool_summary_list,
        },
        "health": {
            "xTime": health_x_time,
            "proMaxDecodeSpeed": normalize_number_series_json(value_at(params.health_data, "proMaxDecodeSpeed")),
            "liteDecodeSpeed": normalize_number_series_json(value_at(params.health_data, "liteDecodeSpeed")),
        },
    })
}

// ── Ranges ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct MonitorTimeRange {
    pub start_time: String,
    pub end_time: String,
}

#[derive(Debug, Clone)]
pub struct CodingPlanUsageTimeRange {
    pub start_time: String,
    pub end_time: String,
    pub granularity: String,
    pub x_time: Vec<String>,
    pub start_date_key: String,
    pub end_date_key: String,
}

fn format_local_datetime(date: chrono::DateTime<chrono::Local>) -> String {
    use chrono::{Datelike, Timelike};
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        date.year(),
        date.month(),
        date.day(),
        date.hour(),
        date.minute(),
        date.second()
    )
}

pub fn resolve_usage_time_range(range: &str, now: i64) -> MonitorTimeRange {
    let days = match range {
        "7d" => 7,
        "30d" => 30,
        _ => 30,
    };
    let local = chrono::DateTime::<chrono::Local>::from(
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now)
            .unwrap_or_else(chrono::Utc::now),
    );
    let end = local
        .date_naive()
        .and_hms_opt(23, 59, 59)
        .expect("valid end time");
    let end_dt = chrono::Local
        .from_local_datetime(&end)
        .single()
        .unwrap_or(local);
    let start_date = end_dt.date_naive() - chrono::Duration::days(i64::from(days.min(30)) - 1);
    let start = start_date.and_hms_opt(0, 0, 0).expect("valid start time");
    let start_dt = chrono::Local
        .from_local_datetime(&start)
        .single()
        .unwrap_or(local);
    MonitorTimeRange {
        start_time: format_local_datetime(start_dt),
        end_time: format_local_datetime(end_dt),
    }
}

fn validate_custom_date(value: Option<&Json>, label: &str) -> ServiceResult<String> {
    let trimmed = value.and_then(Json::as_str).map(str::trim).unwrap_or("");
    if !is_date_key(trimmed) {
        return Err(crate::error::ServiceError::new(format!(
            "coding_plan_usage_custom_{label}_date_invalid"
        )));
    }
    Ok(trimmed.to_owned())
}

pub fn resolve_coding_plan_usage_time_range(
    range: &str,
    custom_start_date: Option<&Json>,
    custom_end_date: Option<&Json>,
    time_zone: Option<&str>,
    now: i64,
) -> ServiceResult<CodingPlanUsageTimeRange> {
    let end_date_key = format_date_in_time_zone(now, time_zone);
    match range {
        "today" => {
            let x_time = (0..24).map(|hour| format!("{hour:02}:00:00")).collect();
            Ok(CodingPlanUsageTimeRange {
                start_time: format!("{end_date_key} 00:00:00"),
                end_time: format!("{end_date_key} 23:59:59"),
                granularity: "hour".to_owned(),
                x_time,
                start_date_key: end_date_key.clone(),
                end_date_key,
            })
        }
        "7d" | "30d" => {
            let days = if range == "7d" { 7 } else { 30 };
            let start_date_key = add_days_to_date_key(&end_date_key, -(days - 1));
            let x_time = (0..days)
                .map(|index| add_days_to_date_key(&start_date_key, index))
                .collect();
            Ok(CodingPlanUsageTimeRange {
                start_time: format!("{start_date_key} 00:00:00"),
                end_time: format!("{end_date_key} 23:59:59"),
                granularity: "day".to_owned(),
                x_time,
                start_date_key,
                end_date_key,
            })
        }
        "custom" => {
            let start_date_key = validate_custom_date(custom_start_date, "start")?;
            let custom_end = validate_custom_date(custom_end_date, "end")?;
            let start_index = date_key_to_utc_day_index(&start_date_key).unwrap_or(0);
            let end_index = date_key_to_utc_day_index(&custom_end).unwrap_or(0);
            let days = end_index - start_index + 1;
            if days <= 0 {
                return Err(crate::error::ServiceError::new(
                    "coding_plan_usage_custom_range_invalid_order",
                ));
            }
            if days > 30 {
                return Err(crate::error::ServiceError::new(
                    "coding_plan_usage_custom_range_too_long",
                ));
            }
            let x_time = (0..days)
                .map(|index| add_days_to_date_key(&start_date_key, index))
                .collect();
            Ok(CodingPlanUsageTimeRange {
                start_time: format!("{start_date_key} 00:00:00"),
                end_time: format!("{custom_end} 23:59:59"),
                granularity: "day".to_owned(),
                x_time,
                start_date_key,
                end_date_key: custom_end,
            })
        }
        other => {
            // Zod schema rejects unknown ranges before the mapper runs.
            Err(crate::error::ServiceError::new(format!(
                "Invalid coding plan usage range: {other}"
            )))
        }
    }
}

pub fn resolve_credit_usage_activity_time_range(
    time_zone: Option<&str>,
    now: i64,
) -> MonitorTimeRange {
    let end_date_key = format_date_in_time_zone(now, time_zone);
    let start_date_key = add_days_to_date_key(&end_date_key, -365);
    MonitorTimeRange {
        start_time: format!("{start_date_key} 00:00:00"),
        end_time: format!("{end_date_key} 23:59:59"),
    }
}

pub fn resolve_model_performance_time_range(
    time_zone: Option<&str>,
    range: &str,
    now: i64,
) -> MonitorTimeRange {
    let end_date_key = format_date_in_time_zone(now, time_zone);
    let start_date_key = add_days_to_date_key(&end_date_key, if range == "7d" { -6 } else { -29 });
    MonitorTimeRange {
        start_time: format!("{start_date_key} 00:00:00"),
        end_time: format!("{end_date_key} 23:59:59"),
    }
}
