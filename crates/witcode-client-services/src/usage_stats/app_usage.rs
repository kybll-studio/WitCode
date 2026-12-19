//! Local App Usage statistics from the agent session SQLite database.
//!
//! Ports the upstream CLI bootstrap usage-stats builder and `queryAppUsage`
//! from `repositories/usage.ts`.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value as Json};

use crate::error::{ServiceError, ServiceResult};
use crate::tz::{day_index_to_date, local_hour_of_day, resolve_tz_offset_ms};

use super::numbers::js_num;

const DAY_MS: i64 = 86_400_000;
const TOP_SESSIONS: usize = 20;

#[derive(Debug, Clone, Default)]
pub struct AppUsageTotals {
    pub total_tokens: f64,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub reasoning_tokens: f64,
    pub cache_creation_tokens: f64,
    pub cache_read_tokens: f64,
    pub model_request_count: f64,
    pub model_error_count: f64,
    pub model_retry_count: f64,
    pub avg_time_to_first_token_ms: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct TurnTotals {
    pub total_sessions: f64,
    pub total_turns: f64,
    pub avg_turn_duration_ms: Option<f64>,
    pub longest_session_ms: f64,
}

#[derive(Debug, Clone, Default)]
pub struct ToolTotals {
    pub tool_call_count: f64,
    pub tool_error_count: f64,
}

#[derive(Debug, Clone)]
pub struct AppUsageModelRow {
    pub model_id: Option<String>,
    pub total_tokens: f64,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub request_count: f64,
}

#[derive(Debug, Clone)]
pub struct AppUsageToolRow {
    pub tool_name: String,
    pub call_count: f64,
    pub error_count: f64,
    pub avg_duration_ms: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct AppUsageDayRow {
    pub day_index: i64,
    pub total_tokens: f64,
    pub turn_count: f64,
    pub tool_call_count: f64,
}

#[derive(Debug, Clone)]
pub struct AppUsageDayModelRow {
    pub day_index: i64,
    pub model_id: Option<String>,
    pub total_tokens: f64,
}

/// One local-hour bucket of today's `model_usage` tokens, aggregated by model.
#[derive(Debug, Clone)]
pub struct AppUsageHourModelRow {
    pub hour: u32,
    pub model_id: Option<String>,
    pub total_tokens: f64,
}

/// One session active today, aggregated from `model_usage`.
#[derive(Debug, Clone)]
pub struct AppUsageSessionRow {
    pub session_id: String,
    pub title: Option<String>,
    pub request_count: f64,
    pub total_tokens: f64,
    pub last_activity_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct AppUsageQueryResult {
    pub totals: AppUsageTotals,
    pub turn_totals: TurnTotals,
    pub tool_totals: ToolTotals,
    pub models: Vec<AppUsageModelRow>,
    pub tools: Vec<AppUsageToolRow>,
    pub days: Vec<AppUsageDayRow>,
    pub day_models: Vec<AppUsageDayModelRow>,
    /// Only filled for the `today` range.
    pub hourly_by_model: Vec<AppUsageHourModelRow>,
    /// Only filled for the `today` range.
    pub sessions: Vec<AppUsageSessionRow>,
}

#[derive(Debug, Clone)]
pub struct BuildAppUsageOptions {
    pub range: String,
    pub time_zone: String,
    pub tz_offset_ms: i64,
    pub generated_at: i64,
    pub since: i64,
    pub until: i64,
}

fn sql_number(value: &SqlValue) -> f64 {
    match value {
        SqlValue::Integer(integer) => *integer as f64,
        SqlValue::Real(real) => *real,
        SqlValue::Text(text) => text.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn sql_opt_number(value: &SqlValue) -> Option<f64> {
    match value {
        SqlValue::Null => None,
        SqlValue::Integer(integer) => Some(*integer as f64),
        SqlValue::Real(real) => Some(*real),
        SqlValue::Text(text) => text.parse::<f64>().ok(),
        _ => None,
    }
}

fn table_exists(connection: &Connection, table: &str) -> bool {
    let count: Result<i64, _> = connection.query_row(
        "select count(*) from sqlite_master where type = 'table' and name = ?1",
        [table],
        |row| row.get(0),
    );
    count.unwrap_or(0) > 0
}

fn column_exists(connection: &Connection, table: &str, column: &str) -> bool {
    let Ok(mut statement) = connection.prepare(&format!("pragma table_info({table})")) else {
        return false;
    };
    let Ok(mut rows) = statement.query([]) else {
        return false;
    };
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                if row
                    .get::<_, String>(1)
                    .map(|name| name == column)
                    .unwrap_or(false)
                {
                    return true;
                }
            }
            _ => return false,
        }
    }
}

pub fn query_app_usage(
    connection: &Connection,
    since: i64,
    until: i64,
    tz_offset_ms: i64,
) -> ServiceResult<AppUsageQueryResult> {
    let has_model = table_exists(connection, "model_usage");
    let has_turn = table_exists(connection, "turn_usage");
    let has_tool = table_exists(connection, "tool_usage");
    if !has_model {
        return Ok(AppUsageQueryResult::default());
    }
    let map_err =
        |error: rusqlite::Error| ServiceError::new(format!("App usage query failed: {error}"));

    let has_retry = column_exists(connection, "model_usage", "retry_count");
    let retry_expr = if has_retry {
        "coalesce(sum(retry_count), 0)"
    } else {
        "0"
    };
    let totals_sql = format!(
        "select
           coalesce(sum(computed_total_tokens), 0) as totalTokens,
           coalesce(sum(input_tokens), 0) as inputTokens,
           coalesce(sum(output_tokens), 0) as outputTokens,
           coalesce(sum(reasoning_tokens), 0) as reasoningTokens,
           coalesce(sum(cache_creation_input_tokens), 0) as cacheCreationTokens,
           coalesce(sum(cache_read_input_tokens), 0) as cacheReadTokens,
           count(*) as modelRequestCount,
           coalesce(sum(case when status = 'error' then 1 else 0 end), 0) as modelErrorCount,
           {retry_expr} as modelRetryCount,
           avg(time_to_first_token_ms) as avgTimeToFirstTokenMs
         from model_usage
         where started_at >= ?1 and started_at <= ?2"
    );
    let totals = connection
        .query_row(&totals_sql, rusqlite::params![since, until], |row| {
            Ok(AppUsageTotals {
                total_tokens: sql_number(&row.get::<_, SqlValue>(0)?),
                input_tokens: sql_number(&row.get::<_, SqlValue>(1)?),
                output_tokens: sql_number(&row.get::<_, SqlValue>(2)?),
                reasoning_tokens: sql_number(&row.get::<_, SqlValue>(3)?),
                cache_creation_tokens: sql_number(&row.get::<_, SqlValue>(4)?),
                cache_read_tokens: sql_number(&row.get::<_, SqlValue>(5)?),
                model_request_count: sql_number(&row.get::<_, SqlValue>(6)?),
                model_error_count: sql_number(&row.get::<_, SqlValue>(7)?),
                model_retry_count: sql_number(&row.get::<_, SqlValue>(8)?),
                avg_time_to_first_token_ms: sql_opt_number(&row.get::<_, SqlValue>(9)?),
            })
        })
        .map_err(map_err)?;

    let (turn_totals, longest_session_ms) = if has_turn {
        let totals = connection
            .query_row(
                "select
                   count(distinct session_id) as totalSessions,
                   count(*) as totalTurns,
                   avg(case when status = 'completed' then duration_ms else null end) as avgTurnDurationMs
                 from turn_usage
                 where started_at >= ?1 and started_at <= ?2",
                rusqlite::params![since, until],
                |row| {
                    Ok(TurnTotals {
                        total_sessions: sql_number(&row.get::<_, SqlValue>(0)?),
                        total_turns: sql_number(&row.get::<_, SqlValue>(1)?),
                        avg_turn_duration_ms: sql_opt_number(&row.get::<_, SqlValue>(2)?),
                        longest_session_ms: 0.0,
                    })
                },
            )
            .map_err(map_err)?;
        let longest = connection
            .query_row(
                "select coalesce(max(sessionDurationMs), 0) as longestSessionMs
                 from (
                   select coalesce(sum(case when status = 'completed' then duration_ms else 0 end), 0)
                     as sessionDurationMs
                   from turn_usage
                   where started_at >= ?1 and started_at <= ?2
                   group by session_id
                 )",
                rusqlite::params![since, until],
                |row| Ok(sql_number(&row.get::<_, SqlValue>(0)?)),
            )
            .map_err(map_err)?;
        (totals, longest)
    } else {
        (TurnTotals::default(), 0.0)
    };
    let turn_totals = TurnTotals {
        longest_session_ms,
        ..turn_totals
    };

    let tool_totals = if has_tool {
        connection
            .query_row(
                "select
                   count(*) as toolCallCount,
                   coalesce(sum(case when status = 'error' then 1 else 0 end), 0) as toolErrorCount
                 from tool_usage
                 where started_at >= ?1 and started_at <= ?2",
                rusqlite::params![since, until],
                |row| {
                    Ok(ToolTotals {
                        tool_call_count: sql_number(&row.get::<_, SqlValue>(0)?),
                        tool_error_count: sql_number(&row.get::<_, SqlValue>(1)?),
                    })
                },
            )
            .map_err(map_err)?
    } else {
        ToolTotals::default()
    };

    let mut stmt = connection
        .prepare(
            "select
               model_id as modelId,
               coalesce(sum(computed_total_tokens), 0) as totalTokens,
               coalesce(sum(input_tokens), 0) as inputTokens,
               coalesce(sum(output_tokens), 0) as outputTokens,
               count(*) as requestCount
             from model_usage
             where started_at >= ?1 and started_at <= ?2
             group by model_id
             order by totalTokens desc",
        )
        .map_err(map_err)?;
    let models = stmt
        .query_map(rusqlite::params![since, until], |row| {
            Ok(AppUsageModelRow {
                model_id: row.get::<_, Option<String>>(0)?,
                total_tokens: sql_number(&row.get::<_, SqlValue>(1)?),
                input_tokens: sql_number(&row.get::<_, SqlValue>(2)?),
                output_tokens: sql_number(&row.get::<_, SqlValue>(3)?),
                request_count: sql_number(&row.get::<_, SqlValue>(4)?),
            })
        })
        .map_err(map_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_err)?;

    let tools = if has_tool {
        let mut stmt = connection
            .prepare(
                "select
                   tool_name as toolName,
                   count(*) as callCount,
                   coalesce(sum(case when status = 'error' then 1 else 0 end), 0) as errorCount,
                   avg(duration_ms) as avgDurationMs
                 from tool_usage
                 where started_at >= ?1 and started_at <= ?2
                 group by tool_name
                 order by callCount desc",
            )
            .map_err(map_err)?;
        let rows = stmt
            .query_map(rusqlite::params![since, until], |row| {
                Ok(AppUsageToolRow {
                    tool_name: row.get::<_, String>(0)?,
                    call_count: sql_number(&row.get::<_, SqlValue>(1)?),
                    error_count: sql_number(&row.get::<_, SqlValue>(2)?),
                    avg_duration_ms: sql_opt_number(&row.get::<_, SqlValue>(3)?),
                })
            })
            .map_err(map_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_err)?;
        rows
    } else {
        Vec::new()
    };

    let mut day_map: HashMap<i64, AppUsageDayRow> = HashMap::new();
    {
        let mut stmt = connection
            .prepare(
                "select
                   cast((started_at + ?1) / ?2 as integer) as dayIndex,
                   coalesce(sum(computed_total_tokens), 0) as totalTokens
                 from model_usage
                 where started_at >= ?3 and started_at <= ?4
                 group by dayIndex",
            )
            .map_err(map_err)?;
        let rows = stmt
            .query_map(
                rusqlite::params![tz_offset_ms, DAY_MS, since, until],
                |row| {
                    Ok((
                        row.get::<_, SqlValue>(0)?,
                        sql_number(&row.get::<_, SqlValue>(1)?),
                    ))
                },
            )
            .map_err(map_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_err)?;
        for (day_value, total_tokens) in rows {
            let day_index = sql_number(&day_value) as i64;
            day_map.insert(
                day_index,
                AppUsageDayRow {
                    day_index,
                    total_tokens,
                    turn_count: 0.0,
                    tool_call_count: 0.0,
                },
            );
        }
    }
    if has_turn {
        let mut stmt = connection
            .prepare(
                "select cast((started_at + ?1) / ?2 as integer) as dayIndex, count(*) as turnCount
                 from turn_usage
                 where started_at >= ?3 and started_at <= ?4
                 group by dayIndex",
            )
            .map_err(map_err)?;
        let rows = stmt
            .query_map(
                rusqlite::params![tz_offset_ms, DAY_MS, since, until],
                |row| {
                    Ok((
                        row.get::<_, SqlValue>(0)?,
                        sql_number(&row.get::<_, SqlValue>(1)?),
                    ))
                },
            )
            .map_err(map_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_err)?;
        for (day_value, turn_count) in rows {
            let day_index = sql_number(&day_value) as i64;
            let entry = day_map.entry(day_index).or_insert_with(|| AppUsageDayRow {
                day_index,
                total_tokens: 0.0,
                turn_count: 0.0,
                tool_call_count: 0.0,
            });
            entry.turn_count = turn_count;
        }
    }
    if has_tool {
        let mut stmt = connection
            .prepare(
                "select cast((started_at + ?1) / ?2 as integer) as dayIndex, count(*) as toolCallCount
                 from tool_usage
                 where started_at >= ?3 and started_at <= ?4
                 group by dayIndex",
            )
            .map_err(map_err)?;
        let rows = stmt
            .query_map(
                rusqlite::params![tz_offset_ms, DAY_MS, since, until],
                |row| {
                    Ok((
                        row.get::<_, SqlValue>(0)?,
                        sql_number(&row.get::<_, SqlValue>(1)?),
                    ))
                },
            )
            .map_err(map_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_err)?;
        for (day_value, tool_call_count) in rows {
            let day_index = sql_number(&day_value) as i64;
            let entry = day_map.entry(day_index).or_insert_with(|| AppUsageDayRow {
                day_index,
                total_tokens: 0.0,
                turn_count: 0.0,
                tool_call_count: 0.0,
            });
            entry.tool_call_count = tool_call_count;
        }
    }
    let mut days: Vec<AppUsageDayRow> = day_map.into_values().collect();
    days.sort_by_key(|day| day.day_index);

    let day_models = {
        let mut stmt = connection
            .prepare(
                "select
                   cast((started_at + ?1) / ?2 as integer) as dayIndex,
                   model_id as modelId,
                   coalesce(sum(computed_total_tokens), 0) as totalTokens
                 from model_usage
                 where started_at >= ?3 and started_at <= ?4
                 group by dayIndex, model_id",
            )
            .map_err(map_err)?;
        let rows = stmt
            .query_map(
                rusqlite::params![tz_offset_ms, DAY_MS, since, until],
                |row| {
                    Ok(AppUsageDayModelRow {
                        day_index: sql_number(&row.get::<_, SqlValue>(0)?) as i64,
                        model_id: row.get::<_, Option<String>>(1)?,
                        total_tokens: sql_number(&row.get::<_, SqlValue>(2)?),
                    })
                },
            )
            .map_err(map_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_err)?;
        rows
    };

    Ok(AppUsageQueryResult {
        totals,
        turn_totals,
        tool_totals,
        models,
        tools,
        days,
        day_models,
        hourly_by_model: Vec::new(),
        sessions: Vec::new(),
    })
}

/// Start of the local calendar day containing `at_ms` in `time_zone`.
///
/// The UTC offset can change at a DST transition inside that day (for
/// example 02:00 in US zones), so the offset used to derive the day index is
/// refined against the candidate midnight once. Unknown zones resolve to UTC,
/// matching [`resolve_tz_offset_ms`].
fn local_day_start_ms(at_ms: i64, time_zone: &str, tz_offset_ms: i64) -> i64 {
    let mut offset = tz_offset_ms;
    let mut start = (at_ms + offset).div_euclid(DAY_MS) * DAY_MS - offset;
    for _ in 0..3 {
        let resolved = resolve_tz_offset_ms(time_zone, start);
        if resolved == offset {
            break;
        }
        offset = resolved;
        let next = (at_ms + offset).div_euclid(DAY_MS) * DAY_MS - offset;
        if next == start {
            break;
        }
        start = next;
    }
    start
}

/// Today-only breakdown: local-hour token buckets per model and the top
/// sessions by tokens.
///
/// Hour buckets are computed row by row with
/// [`crate::tz::local_hour_of_day`], so the result does not depend on SQLite's
/// local-time settings and each row uses the UTC offset in effect at its own
/// `started_at` (DST-safe).
fn query_today_breakdown(
    connection: &Connection,
    since: i64,
    until: i64,
    time_zone: &str,
) -> ServiceResult<(Vec<AppUsageHourModelRow>, Vec<AppUsageSessionRow>)> {
    let map_err =
        |error: rusqlite::Error| ServiceError::new(format!("App usage query failed: {error}"));
    if !table_exists(connection, "model_usage") {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut hourly: HashMap<(u32, Option<String>), f64> = HashMap::new();
    {
        let mut stmt = connection
            .prepare(
                "select started_at, model_id, computed_total_tokens
                 from model_usage
                 where started_at >= ?1 and started_at <= ?2",
            )
            .map_err(map_err)?;
        let rows = stmt
            .query_map(rusqlite::params![since, until], |row| {
                Ok((
                    row.get::<_, SqlValue>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, SqlValue>(2)?,
                ))
            })
            .map_err(map_err)?;
        for row in rows {
            let (started_at, model_id, total_tokens) = row.map_err(map_err)?;
            let hour = local_hour_of_day(sql_number(&started_at) as i64, Some(time_zone));
            *hourly.entry((hour, model_id)).or_insert(0.0) += sql_number(&total_tokens);
        }
    }
    let mut hourly_by_model: Vec<AppUsageHourModelRow> = hourly
        .into_iter()
        .map(|((hour, model_id), total_tokens)| AppUsageHourModelRow {
            hour,
            model_id,
            total_tokens,
        })
        .collect();
    hourly_by_model.sort_by(|left, right| {
        left.hour
            .cmp(&right.hour)
            .then_with(|| right.total_tokens.total_cmp(&left.total_tokens))
            .then_with(|| left.model_id.cmp(&right.model_id))
    });

    let has_session = table_exists(connection, "session");
    let sql = if has_session {
        "select
           m.session_id as sessionId,
           s.title as title,
           count(*) as requestCount,
           coalesce(sum(m.computed_total_tokens), 0) as totalTokens,
           max(coalesce(m.completed_at, m.started_at)) as lastActivityAt
         from model_usage m
         left join session s on s.id = m.session_id
         where m.started_at >= ?1 and m.started_at <= ?2
         group by m.session_id
         order by totalTokens desc, m.session_id asc
         limit ?3"
    } else {
        "select
           m.session_id as sessionId,
           null as title,
           count(*) as requestCount,
           coalesce(sum(m.computed_total_tokens), 0) as totalTokens,
           max(coalesce(m.completed_at, m.started_at)) as lastActivityAt
         from model_usage m
         where m.started_at >= ?1 and m.started_at <= ?2
         group by m.session_id
         order by totalTokens desc, m.session_id asc
         limit ?3"
    };
    let mut stmt = connection.prepare(sql).map_err(map_err)?;
    let sessions = stmt
        .query_map(
            rusqlite::params![since, until, TOP_SESSIONS as i64],
            |row| {
                let title = row
                    .get::<_, Option<String>>(1)?
                    .filter(|title| !title.trim().is_empty());
                Ok(AppUsageSessionRow {
                    session_id: row.get::<_, String>(0)?,
                    title,
                    request_count: sql_number(&row.get::<_, SqlValue>(2)?),
                    total_tokens: sql_number(&row.get::<_, SqlValue>(3)?),
                    last_activity_at: sql_number(&row.get::<_, SqlValue>(4)?) as i64,
                })
            },
        )
        .map_err(map_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_err)?;

    Ok((hourly_by_model, sessions))
}

fn level_for(tokens: f64, max: f64) -> i64 {
    if tokens <= 0.0 || max <= 0.0 {
        return 0;
    }
    let ratio = tokens / max;
    if ratio > 0.75 {
        4
    } else if ratio > 0.5 {
        3
    } else if ratio > 0.25 {
        2
    } else {
        1
    }
}

pub fn build_app_usage_snapshot(
    result: &AppUsageQueryResult,
    options: &BuildAppUsageOptions,
) -> Json {
    let totals = &result.totals;
    let turn_totals = &result.turn_totals;
    let tool_totals = &result.tool_totals;

    let cache_denom = if totals.input_tokens > 0.0 {
        totals.input_tokens
    } else {
        totals.cache_creation_tokens + totals.cache_read_tokens
    };
    let cache_hit_rate = if cache_denom > 0.0 {
        totals.cache_read_tokens / cache_denom
    } else {
        0.0
    };
    let model_error_rate = if totals.model_request_count > 0.0 {
        totals.model_error_count / totals.model_request_count
    } else {
        0.0
    };
    let tool_error_rate = if tool_totals.tool_call_count > 0.0 {
        tool_totals.tool_error_count / tool_totals.tool_call_count
    } else {
        0.0
    };

    let mut day_token_map: HashMap<i64, (f64, f64, f64)> = HashMap::new();
    for day in &result.days {
        day_token_map.insert(
            day.day_index,
            (day.total_tokens, day.turn_count, day.tool_call_count),
        );
    }

    let end_day_index = (options.until + options.tz_offset_ms).div_euclid(DAY_MS);
    let start_day_index = if options.range != "all" {
        (options.since + options.tz_offset_ms).div_euclid(DAY_MS)
    } else {
        let mut indexes: Vec<i64> = result.days.iter().map(|day| day.day_index).collect();
        indexes.extend(result.day_models.iter().map(|day| day.day_index));
        indexes.into_iter().min().unwrap_or(end_day_index)
    };

    let mut active_days = 0i64;
    let mut current_streak_days = 0i64;
    let mut longest_streak_days = 0i64;
    let mut running_streak_days = 0i64;
    let mut streak_broken = false;
    let mut day_index = end_day_index;
    while day_index >= start_day_index {
        let tokens = day_token_map
            .get(&day_index)
            .map(|(tokens, _, _)| *tokens)
            .unwrap_or(0.0);
        if tokens > 0.0 {
            active_days += 1;
            running_streak_days += 1;
            longest_streak_days = longest_streak_days.max(running_streak_days);
            if !streak_broken {
                current_streak_days += 1;
            }
        } else if !streak_broken {
            streak_broken = true;
            running_streak_days = 0;
        } else {
            running_streak_days = 0;
        }
        day_index -= 1;
    }

    let max_tokens = result
        .days
        .iter()
        .map(|day| day.total_tokens)
        .fold(0.0_f64, f64::max);

    let mut weeks: Vec<Json> = Vec::new();
    let mut week: Vec<Json> = Vec::new();
    let mut day_index = start_day_index;
    while day_index <= end_day_index {
        let entry = day_token_map.get(&day_index);
        let total_tokens = entry.map(|value| value.0).unwrap_or(0.0);
        let turn_count = entry.map(|value| value.1).unwrap_or(0.0);
        let tool_call_count = entry.map(|value| value.2).unwrap_or(0.0);
        week.push(json!({
            "date": day_index_to_date(day_index),
            "level": level_for(total_tokens, max_tokens),
            "totalTokens": js_num(total_tokens),
            "turnCount": js_num(turn_count),
            "toolCallCount": js_num(tool_call_count),
        }));
        if week.len() == 7 {
            let week_index = weeks.len();
            weeks.push(json!({
                "weekIndex": week_index,
                "days": std::mem::take(&mut week),
            }));
        }
        day_index += 1;
    }
    if !week.is_empty() {
        while week.len() < 7 {
            week.push(Json::Null);
        }
        let week_index = weeks.len();
        weeks.push(json!({
            "weekIndex": week_index,
            "days": week,
        }));
    }

    let heatmap = json!({
        "startDate": day_index_to_date(start_day_index),
        "endDate": day_index_to_date(end_day_index),
        "maxTokens": js_num(max_tokens),
        "weeks": weeks,
    });

    let mut daily_map: HashMap<i64, Vec<(Option<String>, f64)>> = HashMap::new();
    for day_model in &result.day_models {
        let inner = daily_map.entry(day_model.day_index).or_default();
        if let Some(existing) = inner
            .iter_mut()
            .find(|(model_id, _)| model_id == &day_model.model_id)
        {
            existing.1 += day_model.total_tokens;
        } else {
            inner.push((day_model.model_id.clone(), day_model.total_tokens));
        }
    }
    let mut daily_model_usage: Vec<Json> = Vec::new();
    let mut day_index = start_day_index;
    while day_index <= end_day_index {
        let models = daily_map
            .get(&day_index)
            .map(|entries| {
                entries
                    .iter()
                    .map(|(model_id, total_tokens)| {
                        json!({
                            "modelId": model_id.clone().map(Json::String).unwrap_or(Json::Null),
                            "totalTokens": js_num(*total_tokens),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        daily_model_usage.push(json!({
            "date": day_index_to_date(day_index),
            "models": models,
        }));
        day_index += 1;
    }

    let total_model_tokens: f64 = result.models.iter().map(|model| model.total_tokens).sum();
    let models: Vec<Json> = result
        .models
        .iter()
        .map(|model| {
            json!({
                "modelId": model.model_id.clone().map(Json::String).unwrap_or(Json::Null),
                "totalTokens": js_num(model.total_tokens),
                "inputTokens": js_num(model.input_tokens),
                "outputTokens": js_num(model.output_tokens),
                "requestCount": js_num(model.request_count),
                "share": js_num(if total_model_tokens > 0.0 {
                    model.total_tokens / total_model_tokens
                } else {
                    0.0
                }),
            })
        })
        .collect();
    let favorite_model = result.models.first().map(|model| {
        json!({
            "modelId": model.model_id.clone().map(Json::String).unwrap_or(Json::Null),
            "totalTokens": js_num(model.total_tokens),
            "share": js_num(if total_model_tokens > 0.0 {
                model.total_tokens / total_model_tokens
            } else {
                0.0
            }),
        })
    });

    let tools: Vec<Json> = result
        .tools
        .iter()
        .map(|tool| {
            json!({
                "toolName": tool.tool_name,
                "callCount": js_num(tool.call_count),
                "errorCount": js_num(tool.error_count),
                "errorRate": js_num(if tool.call_count > 0.0 {
                    tool.error_count / tool.call_count
                } else {
                    0.0
                }),
                "avgDurationMs": match tool.avg_duration_ms {
                    Some(value) => js_num(value),
                    None => Json::Null,
                },
            })
        })
        .collect();

    let summary = json!({
        "totalTokens": js_num(totals.total_tokens),
        "inputTokens": js_num(totals.input_tokens),
        "outputTokens": js_num(totals.output_tokens),
        "reasoningTokens": js_num(totals.reasoning_tokens),
        "cacheCreationTokens": js_num(totals.cache_creation_tokens),
        "cacheReadTokens": js_num(totals.cache_read_tokens),
        "cacheHitRate": js_num(cache_hit_rate),
        "totalSessions": js_num(turn_totals.total_sessions),
        "totalTurns": js_num(turn_totals.total_turns),
        "toolCallCount": js_num(tool_totals.tool_call_count),
        "toolErrorRate": js_num(tool_error_rate),
        "modelErrorRate": js_num(model_error_rate),
        "requestCount": js_num(totals.model_request_count),
        "retryCount": js_num(totals.model_retry_count),
        "avgTimeToFirstTokenMs": match totals.avg_time_to_first_token_ms {
            Some(value) => js_num(value),
            None => Json::Null,
        },
        "avgTurnDurationMs": match turn_totals.avg_turn_duration_ms {
            Some(value) => js_num(value),
            None => Json::Null,
        },
        "activeDays": active_days,
        "currentStreakDays": current_streak_days,
        "longestSessionMs": js_num(turn_totals.longest_session_ms),
        "longestStreakDays": longest_streak_days,
        "peakDayTokens": js_num(max_tokens),
        "favoriteModel": favorite_model.unwrap_or(Json::Null),
    });

    let hourly_by_model: Vec<Json> = result
        .hourly_by_model
        .iter()
        .map(|entry| {
            json!({
                "hour": entry.hour,
                "modelId": entry.model_id.clone().map(Json::String).unwrap_or(Json::Null),
                "totalTokens": js_num(entry.total_tokens),
            })
        })
        .collect();
    let sessions: Vec<Json> = result
        .sessions
        .iter()
        .map(|session| {
            json!({
                "sessionId": session.session_id,
                "title": session.title.clone().map(Json::String).unwrap_or(Json::Null),
                "requestCount": js_num(session.request_count),
                "totalTokens": js_num(session.total_tokens),
                "lastActivityAt": session.last_activity_at,
            })
        })
        .collect();

    let mut snapshot = json!({
        "range": options.range,
        "generatedAt": options.generated_at,
        "timeZone": options.time_zone,
        "source": "agent-db",
        "summary": summary,
        "heatmap": heatmap,
        "dailyModelUsage": daily_model_usage,
        "models": models,
        "tools": tools,
    });
    // Optional today-only fields: keep the 7d/30d/all payload shape unchanged.
    if options.range == "today" {
        if let Some(object) = snapshot.as_object_mut() {
            object.insert("hourlyByModel".to_owned(), Json::Array(hourly_by_model));
            object.insert("sessions".to_owned(), Json::Array(sessions));
        }
    }
    snapshot
}

pub fn empty_app_usage_result() -> AppUsageQueryResult {
    AppUsageQueryResult::default()
}

/// Computes `getAppUsageSnapshot(request)` against the local session database.
pub fn load_app_usage_snapshot(
    db_path: &Path,
    range: &str,
    time_zone: Option<&str>,
    now: i64,
) -> ServiceResult<Json> {
    let time_zone = time_zone.unwrap_or("UTC");
    let until = now;
    let tz_offset_ms = resolve_tz_offset_ms(time_zone, until);
    let range_days = match range {
        "7d" => 7,
        "30d" => 30,
        _ => 30,
    };
    let since = if range == "all" {
        0
    } else if range == "today" {
        // Today = local calendar day 00:00 through now in the requested zone.
        local_day_start_ms(until, time_zone, tz_offset_ms)
    } else {
        until - i64::from(range_days) * DAY_MS
    };
    let options = BuildAppUsageOptions {
        range: range.to_owned(),
        time_zone: time_zone.to_owned(),
        tz_offset_ms,
        generated_at: until,
        since,
        until,
    };
    let result = if db_path.is_file() {
        match Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(connection) => {
                let mut result = query_app_usage(&connection, since, until, tz_offset_ms)?;
                if range == "today" {
                    let (hourly_by_model, sessions) =
                        query_today_breakdown(&connection, since, until, time_zone)?;
                    result.hourly_by_model = hourly_by_model;
                    result.sessions = sessions;
                }
                result
            }
            Err(error) => {
                tracing::warn!(
                    target: "witcode.usage_stats",
                    error = %error,
                    path = %db_path.display(),
                    "unable to open session db; returning empty app usage snapshot"
                );
                empty_app_usage_result()
            }
        }
    } else {
        empty_app_usage_result()
    };
    Ok(build_app_usage_snapshot(&result, &options))
}
