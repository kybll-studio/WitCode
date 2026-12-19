//! Writes for the usage observability tables (`model_usage`, `tool_usage`,
//! `turn_usage`) created by CLI migration 0010.
//!
//! The read side lives in `witcode-client-services` (`query_app_usage`); this
//! module only records observations that actually happened at runtime. Every
//! write is idempotent because a cold restore or a duplicated live event must
//! never double-count usage:
//!
//! - `model_usage` uses a deterministic primary key (`insert or replace`);
//! - `tool_usage` upserts on the unique `(session_id, tool_call_id)` index;
//! - `turn_usage` upserts on its `(session_id, turn_id)` primary key and
//!   re-aggregates from the two per-request tables inside one transaction.

use rusqlite::{
    named_params, Connection, OptionalExtension, Result as SqlResult, Transaction,
    TransactionBehavior,
};
use serde::Serialize;

use super::sql_consts::CLI_MIGRATION_0010_SQL;

/// Creates the three usage tables when they are missing. The migration SQL is
/// entirely `create ... if not exists`, so running it on an already-migrated
/// database is a no-op.
pub fn ensure_usage_schema(conn: &Connection) -> SqlResult<()> {
    conn.execute_batch(CLI_MIGRATION_0010_SQL)
}

/// Row status shared by the three tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageStatus {
    Running,
    Completed,
    Error,
    Cancelled,
}

impl UsageStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One completed or failed model request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsageRecord {
    pub id: String,
    pub logical_request_id: String,
    pub attempt_index: i64,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub trace_id: Option<String>,
    pub query_source: String,
    pub provider_id: String,
    pub model_id: String,
    pub status: UsageStatus,
    pub started_at: i64,
    pub first_token_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub time_to_first_token_ms: Option<i64>,
    pub finish_reason: Option<String>,
    pub tool_call_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub provider_total_tokens: Option<i64>,
    pub computed_total_tokens: i64,
    /// Failed attempts that preceded this terminal record. A successful retry
    /// records the number of failures before it; a final failure records every
    /// failed attempt of the logical request.
    pub retry_count: i64,
    pub retryable: bool,
    /// True when this failed request was rejected for exceeding the model's
    /// context window. Only meaningful on `status = error` rows.
    pub context_exceeded: bool,
    pub error_type: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub raw_usage_json: Option<String>,
}

/// Inserts (or replaces) one `model_usage` row for a logical request. Retries
/// of the same logical request re-use it: any earlier attempt row (a distinct
/// event id) is deleted first so a retried request counts once. The caller
/// supplies a deterministic `id`, so replaying the same terminal event is a
/// no-op.
pub fn record_model_usage(conn: &Connection, record: &ModelUsageRecord) -> SqlResult<()> {
    let transaction = conn.unchecked_transaction()?;
    transaction.execute(
        "delete from model_usage \
         where session_id = :session_id and logical_request_id = :logical_request_id \
         and id <> :id",
        named_params! {
            ":session_id": record.session_id,
            ":logical_request_id": record.logical_request_id,
            ":id": record.id,
        },
    )?;
    transaction.execute(
        r#"
        insert or replace into model_usage (
          id, logical_request_id, attempt_index, session_id, turn_id, trace_id,
          query_source, provider_id, model_id, status, started_at, first_token_at,
          completed_at, duration_ms, time_to_first_token_ms, finish_reason,
          tool_call_count, input_tokens, output_tokens, reasoning_tokens,
          cache_creation_input_tokens, cache_read_input_tokens,
          provider_total_tokens, computed_total_tokens, retry_count, retryable,
          cancelled_by_user, context_exceeded, error_type, error_code,
          error_message, raw_usage_json
        ) values (
          :id, :logical_request_id, :attempt_index, :session_id, :turn_id, :trace_id,
          :query_source, :provider_id, :model_id, :status, :started_at, :first_token_at,
          :completed_at, :duration_ms, :time_to_first_token_ms, :finish_reason,
          :tool_call_count, :input_tokens, :output_tokens, :reasoning_tokens,
          :cache_creation_input_tokens, :cache_read_input_tokens,
          :provider_total_tokens, :computed_total_tokens, :retry_count, :retryable,
          0, :context_exceeded, :error_type, :error_code,
          :error_message, :raw_usage_json
        )
        "#,
        named_params! {
            ":id": record.id,
            ":logical_request_id": record.logical_request_id,
            ":attempt_index": record.attempt_index,
            ":session_id": record.session_id,
            ":turn_id": record.turn_id,
            ":trace_id": record.trace_id,
            ":query_source": record.query_source,
            ":provider_id": record.provider_id,
            ":model_id": record.model_id,
            ":status": record.status.as_str(),
            ":started_at": record.started_at,
            ":first_token_at": record.first_token_at,
            ":completed_at": record.completed_at,
            ":duration_ms": record.duration_ms,
            ":time_to_first_token_ms": record.time_to_first_token_ms,
            ":finish_reason": record.finish_reason,
            ":tool_call_count": record.tool_call_count,
            ":input_tokens": record.input_tokens,
            ":output_tokens": record.output_tokens,
            ":reasoning_tokens": record.reasoning_tokens,
            ":cache_creation_input_tokens": record.cache_creation_input_tokens,
            ":cache_read_input_tokens": record.cache_read_input_tokens,
            ":provider_total_tokens": record.provider_total_tokens,
            ":computed_total_tokens": record.computed_total_tokens,
            ":retry_count": record.retry_count,
            ":retryable": record.retryable as i64,
            ":context_exceeded": record.context_exceeded as i64,
            ":error_type": record.error_type,
            ":error_code": record.error_code,
            ":error_message": record.error_message,
            ":raw_usage_json": record.raw_usage_json,
        },
    )?;
    transaction.commit()
}

/// A `tool_call_started` observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolUsageStartRecord {
    pub id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub trace_id: Option<String>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub side_effect_scope: Option<String>,
    pub read_only: Option<bool>,
    pub started_at: i64,
}

/// Inserts a running `tool_usage` row, or refreshes the fields known at start
/// time when the same call was already recorded. A replay never downgrades an
/// already-terminal row back to `running`.
pub fn upsert_tool_usage_start(conn: &Connection, record: &ToolUsageStartRecord) -> SqlResult<()> {
    let transaction = conn.unchecked_transaction()?;
    transaction.execute(
        r#"
        insert into tool_usage (
          id, session_id, turn_id, trace_id, tool_call_id, tool_name,
          side_effect_scope, read_only, status, started_at
        ) values (
          :id, :session_id, :turn_id, :trace_id, :tool_call_id, :tool_name,
          :side_effect_scope, :read_only, 'running', :started_at
        )
        on conflict(session_id, tool_call_id) do update set
          turn_id = excluded.turn_id,
          trace_id = coalesce(excluded.trace_id, tool_usage.trace_id),
          tool_name = excluded.tool_name,
          side_effect_scope = coalesce(excluded.side_effect_scope, tool_usage.side_effect_scope),
          read_only = coalesce(excluded.read_only, tool_usage.read_only),
          started_at = min(tool_usage.started_at, excluded.started_at),
          status = case
            when tool_usage.status in ('completed', 'error', 'cancelled') then tool_usage.status
            else 'running'
          end
        "#,
        named_params! {
            ":id": record.id,
            ":session_id": record.session_id,
            ":turn_id": record.turn_id,
            ":trace_id": record.trace_id,
            ":tool_call_id": record.tool_call_id,
            ":tool_name": record.tool_name,
            ":side_effect_scope": record.side_effect_scope,
            ":read_only": record.read_only.map(|value| value as i64),
            ":started_at": record.started_at,
        },
    )?;
    transaction.commit()
}

/// Terminal `tool_call_result` / `tool_call_error` observation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolUsageSettlement {
    pub status: Option<UsageStatus>,
    pub completed_at: i64,
    pub duration_ms: Option<i64>,
    pub first_output_at: Option<i64>,
    pub exit_code: Option<i64>,
    pub output_bytes: Option<i64>,
    pub stdout_bytes: Option<i64>,
    pub stderr_bytes: Option<i64>,
    pub truncated: Option<bool>,
    pub error_type: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

/// Settles the running row for `(session_id, tool_call_id)`. Rows are never
/// created here: the unique index is written by
/// [`upsert_tool_usage_start`], and a result without its start is dropped
/// rather than stored with a placeholder tool name. Returns the number of
/// rows updated (0 or 1).
pub fn settle_tool_usage(
    conn: &Connection,
    session_id: &str,
    tool_call_id: &str,
    settlement: &ToolUsageSettlement,
) -> SqlResult<usize> {
    let transaction = conn.unchecked_transaction()?;
    let updated = transaction.execute(
        r#"
        update tool_usage set
          status = coalesce(:status, status),
          completed_at = :completed_at,
          duration_ms = coalesce(
            :duration_ms,
            case when :completed_at >= started_at then :completed_at - started_at end
          ),
          first_output_at = coalesce(:first_output_at, first_output_at),
          time_to_first_output_ms = case
            when coalesce(:first_output_at, first_output_at) >= started_at
            then coalesce(:first_output_at, first_output_at) - started_at
            else time_to_first_output_ms
          end,
          exit_code = coalesce(:exit_code, exit_code),
          output_bytes = coalesce(:output_bytes, output_bytes),
          stdout_bytes = coalesce(:stdout_bytes, stdout_bytes),
          stderr_bytes = coalesce(:stderr_bytes, stderr_bytes),
          truncated = coalesce(:truncated, truncated),
          error_type = coalesce(:error_type, error_type),
          error_code = coalesce(:error_code, error_code),
          error_message = coalesce(:error_message, error_message)
        where session_id = :session_id and tool_call_id = :tool_call_id
        "#,
        named_params! {
            ":status": settlement.status.map(UsageStatus::as_str),
            ":completed_at": settlement.completed_at,
            ":duration_ms": settlement.duration_ms,
            ":first_output_at": settlement.first_output_at,
            ":exit_code": settlement.exit_code,
            ":output_bytes": settlement.output_bytes,
            ":stdout_bytes": settlement.stdout_bytes,
            ":stderr_bytes": settlement.stderr_bytes,
            ":truncated": settlement.truncated.map(|value| value as i64),
            ":error_type": settlement.error_type,
            ":error_code": settlement.error_code,
            ":error_message": settlement.error_message,
            ":session_id": session_id,
            ":tool_call_id": tool_call_id,
        },
    )?;
    transaction.commit()?;
    Ok(updated)
}

/// Settles every `tool_usage` row of `(session_id, turn_id)` that is still
/// `running` when its turn reaches a terminal state.
///
/// A cancelled turn can interrupt a tool between `tool_call_started` and
/// `tool_call_result` (the runtime returns without emitting a result), so the
/// row would otherwise stay `running` forever and be invisible to the error /
/// duration aggregates. Only `running` rows are touched: already-settled rows
/// (live result replayed late) keep their status and timestamps, which makes
/// repeated settlement idempotent. Returns the number of rows updated.
pub fn settle_running_tools_for_turn(
    conn: &Connection,
    session_id: &str,
    turn_id: &str,
    status: UsageStatus,
    completed_at: i64,
) -> SqlResult<usize> {
    if status == UsageStatus::Running {
        return Ok(0);
    }
    conn.execute(
        r#"
        update tool_usage set
          status = :status,
          completed_at = coalesce(completed_at, :completed_at),
          duration_ms = coalesce(
            duration_ms,
            case when :completed_at >= started_at then :completed_at - started_at end
          )
        where session_id = :session_id
          and turn_id = :turn_id
          and status = 'running'
        "#,
        named_params! {
            ":status": status.as_str(),
            ":completed_at": completed_at,
            ":session_id": session_id,
            ":turn_id": turn_id,
        },
    )
}

/// Terminal observation for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnUsageSettlement {
    pub session_id: String,
    pub turn_id: String,
    pub trace_id: Option<String>,
    pub status: UsageStatus,
    /// `turn_started` timestamp tracked in memory; falls back to the earliest
    /// model request, then to `completed_at`.
    pub started_at: Option<i64>,
    pub completed_at: i64,
    pub retryable: bool,
    pub cancelled_by_user: bool,
    pub context_exceeded: bool,
    pub error_type: Option<String>,
    pub error_code: Option<String>,
}

/// Upserts one `turn_usage` row, aggregating token / call counts from
/// `model_usage` and `tool_usage` inside the same transaction.
///
/// The transaction is opened `BEGIN IMMEDIATE`: it reads the aggregates and
/// then writes the upsert, and a deferred (read-first) transaction can fail
/// with `SQLITE_BUSY_SNAPSHOT` when another WAL writer commits in between.
/// Running tool rows of the turn are settled first so the aggregates already
/// reflect a cancelled / failed / interrupted turn.
pub fn settle_turn_usage(conn: &Connection, settlement: &TurnUsageSettlement) -> SqlResult<()> {
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    settle_running_tools_for_turn(
        &transaction,
        &settlement.session_id,
        &settlement.turn_id,
        settlement.status,
        settlement.completed_at,
    )?;
    #[allow(clippy::type_complexity)]
    let (
        model_request_count,
        model_retry_count,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_creation_tokens,
        cache_read_tokens,
        computed_total_tokens,
        first_model_start_at,
        first_token_at,
    ): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<i64>,
        Option<i64>,
    ) = transaction.query_row(
        r#"
            select
              count(*),
              coalesce(sum(retry_count), 0),
              coalesce(sum(input_tokens), 0),
              coalesce(sum(output_tokens), 0),
              coalesce(sum(reasoning_tokens), 0),
              coalesce(sum(cache_creation_input_tokens), 0),
              coalesce(sum(cache_read_input_tokens), 0),
              coalesce(sum(computed_total_tokens), 0),
              min(started_at),
              min(first_token_at)
            from model_usage
            where session_id = :session_id and turn_id = :turn_id
            "#,
        named_params! {
            ":session_id": settlement.session_id,
            ":turn_id": settlement.turn_id,
        },
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
            ))
        },
    )?;
    let (tool_call_count, tool_error_count): (i64, i64) = transaction.query_row(
        r#"
        select
          count(*),
          coalesce(sum(case when status = 'error' then 1 else 0 end), 0)
        from tool_usage
        where session_id = :session_id and turn_id = :turn_id
        "#,
        named_params! {
            ":session_id": settlement.session_id,
            ":turn_id": settlement.turn_id,
        },
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    let started_at = settlement
        .started_at
        .or(first_model_start_at)
        .unwrap_or(settlement.completed_at);
    let duration_ms =
        (settlement.completed_at >= started_at).then_some(settlement.completed_at - started_at);
    let time_to_first_token_ms = first_token_at
        .filter(|first| *first >= started_at)
        .map(|first| first - started_at);

    transaction.execute(
        r#"
        insert into turn_usage (
          session_id, turn_id, trace_id, status, started_at, first_model_start_at,
          first_token_at, completed_at, duration_ms, time_to_first_token_ms,
          model_request_count, model_retry_count, tool_call_count, tool_error_count,
          input_tokens, output_tokens, reasoning_tokens, cache_creation_input_tokens,
          cache_read_input_tokens, computed_total_tokens, retryable, cancelled_by_user,
          context_exceeded, error_type, error_code
        ) values (
          :session_id, :turn_id, :trace_id, :status, :started_at, :first_model_start_at,
          :first_token_at, :completed_at, :duration_ms, :time_to_first_token_ms,
          :model_request_count, :model_retry_count, :tool_call_count, :tool_error_count,
          :input_tokens, :output_tokens, :reasoning_tokens, :cache_creation_input_tokens,
          :cache_read_input_tokens, :computed_total_tokens, :retryable, :cancelled_by_user,
          :context_exceeded, :error_type, :error_code
        )
        on conflict(session_id, turn_id) do update set
          trace_id = excluded.trace_id,
          status = excluded.status,
          started_at = excluded.started_at,
          first_model_start_at = excluded.first_model_start_at,
          first_token_at = excluded.first_token_at,
          completed_at = excluded.completed_at,
          duration_ms = excluded.duration_ms,
          time_to_first_token_ms = excluded.time_to_first_token_ms,
          model_request_count = excluded.model_request_count,
          model_retry_count = excluded.model_retry_count,
          tool_call_count = excluded.tool_call_count,
          tool_error_count = excluded.tool_error_count,
          input_tokens = excluded.input_tokens,
          output_tokens = excluded.output_tokens,
          reasoning_tokens = excluded.reasoning_tokens,
          cache_creation_input_tokens = excluded.cache_creation_input_tokens,
          cache_read_input_tokens = excluded.cache_read_input_tokens,
          computed_total_tokens = excluded.computed_total_tokens,
          retryable = excluded.retryable,
          cancelled_by_user = excluded.cancelled_by_user,
          context_exceeded = excluded.context_exceeded,
          error_type = excluded.error_type,
          error_code = excluded.error_code
        "#,
        named_params! {
            ":session_id": settlement.session_id,
            ":turn_id": settlement.turn_id,
            ":trace_id": settlement.trace_id,
            ":status": settlement.status.as_str(),
            ":started_at": started_at,
            ":first_model_start_at": first_model_start_at,
            ":first_token_at": first_token_at,
            ":completed_at": settlement.completed_at,
            ":duration_ms": duration_ms,
            ":time_to_first_token_ms": time_to_first_token_ms,
            ":model_request_count": model_request_count,
            ":model_retry_count": model_retry_count,
            ":tool_call_count": tool_call_count,
            ":tool_error_count": tool_error_count,
            ":input_tokens": input_tokens,
            ":output_tokens": output_tokens,
            ":reasoning_tokens": reasoning_tokens,
            ":cache_creation_input_tokens": cache_creation_tokens,
            ":cache_read_input_tokens": cache_read_tokens,
            ":computed_total_tokens": computed_total_tokens,
            ":retryable": settlement.retryable as i64,
            ":cancelled_by_user": settlement.cancelled_by_user as i64,
            ":context_exceeded": settlement.context_exceeded as i64,
            ":error_type": settlement.error_type,
            ":error_code": settlement.error_code,
        },
    )?;
    transaction.commit()?;
    Ok(())
}

// ---- Read side: status bar / usage details -------------------------------

/// Latest completed model request's model identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLatestModel {
    pub provider_id: String,
    pub model_id: String,
}

/// Error counts for the session status bar. Cancelled turns are never errors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageErrorCounts {
    pub turns: i64,
    pub tools: i64,
    pub retries: i64,
    pub total: i64,
}

/// One tool row aggregated from `tool_usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageToolRow {
    pub name: String,
    pub count: i64,
    pub errors: i64,
    pub duration_ms: i64,
}

/// Turn-level aggregate for the latest turn with completed model requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLastTurn {
    pub turn_id: Option<String>,
    pub status: Option<String>,
    pub requests: i64,
    pub retries: i64,
    pub tool_calls: i64,
    pub tool_errors: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub total_tokens: i64,
    pub duration_ms: i64,
    pub ttft_ms: Option<i64>,
}

/// Speed / TTFT / cache metrics for the latest turn (same definitions as the
/// reference status bar plugin: pure generation speed and turn-level TTFT).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLastMetrics {
    pub tps_gen: Option<f64>,
    pub tps_last: Option<f64>,
    pub tps_e2e: Option<f64>,
    pub tps_request: Option<f64>,
    pub gen_ms: i64,
    pub gen_output_tokens: i64,
    pub gen_requests: i64,
    pub output_coverage: Option<f64>,
    pub turn_output_tokens: i64,
    pub turn_duration_ms: i64,
    pub ttft_ms: Option<i64>,
    pub ttft_partial: bool,
    pub client_ms: Option<i64>,
    pub api_ttft_ms: Option<i64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cache_fresh_tokens: i64,
    pub model_id: Option<String>,
    pub provider_id: Option<String>,
    /// Completion timestamp (epoch ms) of the latest completed request.
    pub at: Option<i64>,
}

/// Rich per-session detail derived from the three usage tables. Every field
/// is additive on top of the historical token aggregates.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDetails {
    pub completed_request_count: i64,
    pub turn_count: i64,
    pub tool_call_count: i64,
    pub retry_count: i64,
    pub last_request_input: i64,
    pub last_completed_at: Option<i64>,
    pub context_exceeded_at: Option<i64>,
    pub context_exceeded: bool,
    pub latest_model: Option<UsageLatestModel>,
    pub errors: UsageErrorCounts,
    pub tools: Vec<UsageToolRow>,
    pub last: UsageLastMetrics,
    pub last_turn: UsageLastTurn,
    /// Optional persisted change summary (`session.summary_*`); `None` until written.
    pub code_additions: Option<i64>,
    pub code_deletions: Option<i64>,
    pub code_files: Option<i64>,
}

fn usage_table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "select count(*) from sqlite_master where type = 'table' and name = ?1",
        [table],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .unwrap_or(false)
}

/// Reads the status-bar detail block for one session from the real usage
/// tables. Purely read-only; tables missing on an unmigrated database simply
/// produce an empty detail block.
pub fn load_session_usage_details(conn: &Connection, session_id: &str) -> SqlResult<UsageDetails> {
    let mut details = UsageDetails::default();
    if !usage_table_exists(conn, "model_usage") {
        return Ok(details);
    }
    let has_turn = usage_table_exists(conn, "turn_usage");
    let has_tool = usage_table_exists(conn, "tool_usage");

    #[allow(clippy::type_complexity)]
    let (completed_request_count, session_tool_calls, turns_by_turn_id, retries_completed): (
        i64,
        i64,
        i64,
        i64,
    ) = conn.query_row(
        "select count(*), coalesce(sum(tool_call_count), 0), \
                count(distinct nullif(turn_id, '')), coalesce(sum(retry_count), 0) \
         from model_usage where session_id = ?1 and status = 'completed'",
        [session_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    details.completed_request_count = completed_request_count;
    details.retry_count = retries_completed;

    // Latest completed request row (the reference plugin's `_LAST_ROW_SQL`).
    struct LastRow {
        input_tokens: i64,
        output_tokens: i64,
        reasoning_tokens: i64,
        cache_read_tokens: i64,
        cache_write_tokens: i64,
        model_id: String,
        provider_id: String,
        turn_id: Option<String>,
        started_at: i64,
        first_token_at: Option<i64>,
        completed_at: Option<i64>,
        duration_ms: Option<i64>,
        time_to_first_token_ms: Option<i64>,
    }
    let last_row: Option<LastRow> = conn
        .query_row(
            "select coalesce(input_tokens, 0), coalesce(output_tokens, 0), \
                    coalesce(reasoning_tokens, 0), coalesce(cache_read_input_tokens, 0), \
                    coalesce(cache_creation_input_tokens, 0), coalesce(model_id, ''), \
                    coalesce(provider_id, ''), nullif(turn_id, ''), coalesce(started_at, 0), \
                    first_token_at, completed_at, duration_ms, time_to_first_token_ms \
             from model_usage where session_id = ?1 and status = 'completed' \
             order by coalesce(completed_at, started_at) desc, id desc limit 1",
            [session_id],
            |row| {
                Ok(LastRow {
                    input_tokens: row.get(0)?,
                    output_tokens: row.get(1)?,
                    reasoning_tokens: row.get(2)?,
                    cache_read_tokens: row.get(3)?,
                    cache_write_tokens: row.get(4)?,
                    model_id: row.get(5)?,
                    provider_id: row.get(6)?,
                    turn_id: row.get(7)?,
                    started_at: row.get(8)?,
                    first_token_at: row.get(9)?,
                    completed_at: row.get(10)?,
                    duration_ms: row.get(11)?,
                    time_to_first_token_ms: row.get(12)?,
                })
            },
        )
        .optional()?;

    if let Some(row) = &last_row {
        let completed_at = row.completed_at.unwrap_or(row.started_at);
        let at = Some(completed_at);
        details.last_completed_at = at;
        details.last_request_input = row.input_tokens.max(0);
        if !row.model_id.trim().is_empty() || !row.provider_id.trim().is_empty() {
            details.latest_model = Some(UsageLatestModel {
                provider_id: row.provider_id.clone(),
                model_id: row.model_id.clone(),
            });
        }
        details.last.input_tokens = row.input_tokens;
        details.last.output_tokens = row.output_tokens;
        details.last.reasoning_tokens = row.reasoning_tokens;
        details.last.cache_read_tokens = row.cache_read_tokens;
        details.last.cache_write_tokens = row.cache_write_tokens;
        details.last.cache_fresh_tokens = (row.input_tokens - row.cache_read_tokens).max(0);
        details.last.model_id = (!row.model_id.trim().is_empty()).then(|| row.model_id.clone());
        details.last.provider_id =
            (!row.provider_id.trim().is_empty()).then(|| row.provider_id.clone());
        details.last.at = at;

        if row.output_tokens > 0 {
            if let Some(first) = row.first_token_at {
                if completed_at > first {
                    details.last.tps_last =
                        Some(row.output_tokens as f64 / ((completed_at - first) as f64 / 1000.0));
                }
            }
            let duration = row
                .duration_ms
                .unwrap_or_else(|| completed_at.saturating_sub(row.started_at).max(0));
            if duration > 0 {
                details.last.tps_request =
                    Some(row.output_tokens as f64 / (duration as f64 / 1000.0));
            }
        }

        // Single-request TTFT fallback (used when no turn-level row exists).
        let single_ttft = row
            .first_token_at
            .filter(|first| *first > row.started_at)
            .map(|first| first - row.started_at)
            .or_else(|| row.time_to_first_token_ms.filter(|value| *value > 0));

        if let Some(turn_id) = row.turn_id.clone() {
            details.last_turn.turn_id = Some(turn_id.clone());

            // Turn aggregate row (any status), used for counts and completed TTFT.
            struct TurnRow {
                status: String,
                requests: i64,
                retries: i64,
                tool_calls: i64,
                tool_errors: i64,
                input_tokens: i64,
                output_tokens: i64,
                reasoning_tokens: i64,
                cache_read_tokens: i64,
                cache_write_tokens: i64,
                total_tokens: i64,
                duration_ms: i64,
                ttft_ms: Option<i64>,
                first_token_at: Option<i64>,
                first_model_start_at: Option<i64>,
                started_at: Option<i64>,
            }
            let turn_row: Option<TurnRow> = if has_turn {
                conn.query_row(
                    "select coalesce(status, ''), coalesce(model_request_count, 0), \
                            coalesce(model_retry_count, 0), coalesce(tool_call_count, 0), \
                            coalesce(tool_error_count, 0), coalesce(input_tokens, 0), \
                            coalesce(output_tokens, 0), coalesce(reasoning_tokens, 0), \
                            coalesce(cache_read_input_tokens, 0), \
                            coalesce(cache_creation_input_tokens, 0), \
                            coalesce(computed_total_tokens, 0), coalesce(duration_ms, 0), \
                            time_to_first_token_ms, first_token_at, first_model_start_at, \
                            started_at \
                     from turn_usage where session_id = ?1 and turn_id = ?2",
                    rusqlite::params![session_id, turn_id],
                    |row| {
                        Ok(TurnRow {
                            status: row.get(0)?,
                            requests: row.get(1)?,
                            retries: row.get(2)?,
                            tool_calls: row.get(3)?,
                            tool_errors: row.get(4)?,
                            input_tokens: row.get(5)?,
                            output_tokens: row.get(6)?,
                            reasoning_tokens: row.get(7)?,
                            cache_read_tokens: row.get(8)?,
                            cache_write_tokens: row.get(9)?,
                            total_tokens: row.get(10)?,
                            duration_ms: row.get(11)?,
                            ttft_ms: row.get(12)?,
                            first_token_at: row.get(13)?,
                            first_model_start_at: row.get(14)?,
                            started_at: row.get(15)?,
                        })
                    },
                )
                .optional()?
            } else {
                None
            };

            // Completed model requests of this turn (raw aggregates).
            #[allow(clippy::type_complexity)]
            let (
                agg_requests,
                agg_retries,
                agg_input,
                agg_output,
                agg_reasoning,
                agg_cache_read,
                agg_cache_write,
                agg_total,
                agg_duration,
            ): (i64, i64, i64, i64, i64, i64, i64, i64, i64) = conn.query_row(
                "select count(*), coalesce(sum(retry_count), 0), \
                        coalesce(sum(input_tokens), 0), coalesce(sum(output_tokens), 0), \
                        coalesce(sum(reasoning_tokens), 0), \
                        coalesce(sum(cache_read_input_tokens), 0), \
                        coalesce(sum(cache_creation_input_tokens), 0), \
                        coalesce(sum(computed_total_tokens), 0), \
                        coalesce(sum(coalesce(duration_ms, \
                          case when completed_at is not null and started_at is not null \
                               then max(completed_at - started_at, 0) else 0 end)), 0) \
                 from model_usage where session_id = ?1 and turn_id = ?2 \
                   and status = 'completed'",
                rusqlite::params![session_id, turn_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )?;

            let (in_turn_tools, in_turn_tool_errors): (i64, i64) = if has_tool {
                conn.query_row(
                    "select count(*), \
                            coalesce(sum(case when status = 'error' or error_type is not null \
                                              then 1 else 0 end), 0) \
                     from tool_usage where session_id = ?1 and turn_id = ?2 \
                       and status in ('completed', 'error')",
                    rusqlite::params![session_id, turn_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?
            } else {
                (0, 0)
            };

            let turn_completed = turn_row.as_ref().filter(|turn| turn.status == "completed");

            let last_turn = &mut details.last_turn;
            if let Some(turn) = &turn_row {
                last_turn.status = Some(turn.status.clone());
                last_turn.requests = turn.requests;
                last_turn.retries = turn.retries;
                last_turn.tool_calls = turn.tool_calls.max(in_turn_tools);
                last_turn.tool_errors = turn.tool_errors.max(in_turn_tool_errors);
                last_turn.input_tokens = turn.input_tokens;
                last_turn.output_tokens = turn.output_tokens;
                last_turn.reasoning_tokens = turn.reasoning_tokens;
                last_turn.cache_read_tokens = turn.cache_read_tokens;
                last_turn.cache_write_tokens = turn.cache_write_tokens;
                last_turn.total_tokens = turn.total_tokens;
                last_turn.duration_ms = turn.duration_ms;
                last_turn.ttft_ms = turn.ttft_ms.filter(|value| *value > 0);
            } else {
                last_turn.status = Some("running".to_string());
                last_turn.requests = agg_requests;
                last_turn.retries = agg_retries;
                last_turn.tool_calls = in_turn_tools;
                last_turn.tool_errors = in_turn_tool_errors;
                last_turn.input_tokens = agg_input;
                last_turn.output_tokens = agg_output;
                last_turn.reasoning_tokens = agg_reasoning;
                last_turn.cache_read_tokens = agg_cache_read;
                last_turn.cache_write_tokens = agg_cache_write;
                last_turn.total_tokens = agg_total;
                last_turn.duration_ms = agg_duration;
            }

            // TTFT: completed turn row wins; in-flight / unfinished turns fall
            // back to the first request with a first-token timestamp (partial).
            let mut ttft_ms = single_ttft;
            let mut ttft_partial = false;
            let mut client_ms: Option<i64> = None;
            let mut api_ttft_ms: Option<i64> = None;
            if let Some(turn) = turn_completed {
                let turn_started = turn.started_at;
                let mut ttft_turn = turn.ttft_ms.filter(|value| *value > 0);
                if ttft_turn.is_none() {
                    if let (Some(first), Some(started)) = (turn.first_token_at, turn_started) {
                        if first > started {
                            ttft_turn = Some(first - started);
                        }
                    }
                }
                if ttft_turn.is_some() {
                    ttft_ms = ttft_turn;
                }
                if let (Some(started), Some(first_model)) =
                    (turn_started, turn.first_model_start_at)
                {
                    if first_model >= started {
                        client_ms = Some(first_model - started);
                    }
                }
                api_ttft_ms = match (ttft_turn, client_ms) {
                    (Some(ttft), Some(client)) => Some((ttft - client).max(0)),
                    _ => match (turn.first_token_at, turn.first_model_start_at) {
                        (Some(first), Some(first_model)) if first >= first_model => {
                            Some(first - first_model)
                        }
                        _ => None,
                    },
                };
            } else {
                let first_in_turn: Option<(Option<i64>, Option<i64>)> = conn
                    .query_row(
                        "select started_at, first_token_at from model_usage \
                         where session_id = ?1 and turn_id = ?2 and first_token_at is not null \
                           and started_at is not null \
                         order by started_at asc, id asc limit 1",
                        rusqlite::params![session_id, turn_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((Some(started), Some(first))) = first_in_turn {
                    if first > started {
                        ttft_ms = Some(first - started);
                        api_ttft_ms = ttft_ms;
                        ttft_partial = true;
                    }
                }
            }
            last_turn.ttft_ms = ttft_ms;

            // Generation aggregates for the turn: sum(output) over the windows
            // where the model was actually emitting tokens.
            #[allow(clippy::type_complexity)]
            let (gen_out, gen_ms, gen_req, out_all, e2e_ms): (i64, i64, i64, i64, i64) = conn
                .query_row(
                    "select \
                       coalesce(sum(case when first_token_at is not null \
                                          and completed_at > first_token_at \
                                         then output_tokens else 0 end), 0), \
                       coalesce(sum(case when first_token_at is not null \
                                          and completed_at > first_token_at \
                                         then completed_at - first_token_at else 0 end), 0), \
                       coalesce(sum(case when first_token_at is not null \
                                          and completed_at > first_token_at \
                                         then 1 else 0 end), 0), \
                       coalesce(sum(output_tokens), 0), \
                       coalesce(sum(case when completed_at is not null and started_at is not null \
                                           and completed_at >= started_at \
                                         then completed_at - started_at else 0 end), 0) \
                     from model_usage where session_id = ?1 and turn_id = ?2 \
                       and status = 'completed'",
                    rusqlite::params![session_id, turn_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )?;
            details.last.gen_output_tokens = gen_out;
            details.last.gen_ms = gen_ms;
            details.last.gen_requests = gen_req;
            details.last.turn_output_tokens = out_all;
            details.last.turn_duration_ms = e2e_ms;
            if gen_ms > 0 {
                details.last.tps_gen = Some(gen_out as f64 / (gen_ms as f64 / 1000.0));
            }
            if out_all > 0 {
                details.last.output_coverage = Some(gen_out as f64 / out_all as f64);
            }
            if e2e_ms > 0 {
                details.last.tps_e2e = Some(out_all as f64 / (e2e_ms as f64 / 1000.0));
            }
            details.last.ttft_ms = ttft_ms;
            details.last.ttft_partial = ttft_partial;
            details.last.client_ms = client_ms;
            details.last.api_ttft_ms = api_ttft_ms;
        } else {
            details.last.ttft_ms = single_ttft;
            details.last.ttft_partial = false;
            details.last.api_ttft_ms = single_ttft;
        }
    }

    // Session-level totals from turn_usage / tool_usage.
    if has_turn {
        let (err_turns, err_tool_errors, err_retries): (i64, i64, i64) = conn.query_row(
            "select coalesce(sum(case when status = 'error' then 1 else 0 end), 0), \
                    coalesce(sum(tool_error_count), 0), \
                    coalesce(sum(model_retry_count), 0) \
             from turn_usage where session_id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let tool_error_rows: i64 = if has_tool {
            conn.query_row(
                "select count(*) from tool_usage where session_id = ?1 \
                 and (status = 'error' or error_type is not null)",
                [session_id],
                |row| row.get(0),
            )?
        } else {
            0
        };
        let total_turn_count: i64 = conn.query_row(
            "select count(*) from turn_usage where session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?;
        details.turn_count = if turns_by_turn_id > 0 {
            turns_by_turn_id
        } else {
            total_turn_count
        };
        let model_retry_all: i64 = conn.query_row(
            "select coalesce(sum(retry_count), 0) from model_usage where session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?;
        details.errors = UsageErrorCounts {
            turns: err_turns,
            tools: err_tool_errors.max(tool_error_rows),
            retries: err_retries.max(model_retry_all),
            total: 0,
        };
    } else {
        details.turn_count = turns_by_turn_id;
        let model_retry_all: i64 = conn.query_row(
            "select coalesce(sum(retry_count), 0) from model_usage where session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?;
        let model_err_turns: i64 = conn.query_row(
            "select count(distinct nullif(turn_id, '')) from model_usage \
             where session_id = ?1 and status = 'error'",
            [session_id],
            |row| row.get(0),
        )?;
        details.errors = UsageErrorCounts {
            turns: model_err_turns,
            tools: 0,
            retries: model_retry_all,
            total: 0,
        };
    }
    if has_tool {
        let mut statement = conn.prepare(
            "select tool_name, count(*), \
                    coalesce(sum(duration_ms), 0), \
                    coalesce(sum(case when status = 'error' or error_type is not null \
                                      then 1 else 0 end), 0) \
             from tool_usage where session_id = ?1 \
               and (status in ('completed', 'error') or error_type is not null) \
             group by tool_name order by count(*) desc, tool_name",
        )?;
        let rows = statement.query_map([session_id], |row| {
            Ok(UsageToolRow {
                name: row.get(0)?,
                count: row.get(1)?,
                duration_ms: row.get(2)?,
                errors: row.get(3)?,
            })
        })?;
        for row in rows {
            details.tools.push(row?);
        }
    }
    let tool_rows_total: i64 = details.tools.iter().map(|tool| tool.count).sum();
    details.tool_call_count = session_tool_calls.max(tool_rows_total);
    details.errors.total = details.errors.turns + details.errors.tools + details.errors.retries;
    if details.retry_count == 0 {
        details.retry_count = details.errors.retries;
    }

    let exc_at = conn
        .query_row(
            "select coalesce(max(coalesce(completed_at, started_at)), 0) \
             from model_usage where session_id = ?1 and context_exceeded = 1",
            [session_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .unwrap_or(None)
        .filter(|value| *value > 0);
    details.context_exceeded_at = exc_at;
    details.context_exceeded = match (exc_at, details.last_completed_at) {
        (Some(exceeded_at), Some(last_at)) => exceeded_at >= last_at,
        (Some(_), None) => true,
        _ => false,
    };

    // Optional session change summary; absent columns or NULLs stay None.
    let session_summary: Option<(Option<i64>, Option<i64>, Option<i64>)> = conn
        .query_row(
            "select summary_additions, summary_deletions, summary_files \
             from session where id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .ok()
        .flatten();
    if let Some((additions, deletions, files)) = session_summary {
        details.code_additions = additions;
        details.code_deletions = deletions;
        details.code_files = files;
    }

    Ok(details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::session_db::{SessionDatabase, SessionDatabaseOptions};
    use rusqlite::params;

    const SESSION_ID: &str = "ses-usage-store";

    fn open_database() -> (tempfile::TempDir, SessionDatabase) {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join(".witcode/cli/db/db.sqlite");
        let opened =
            SessionDatabase::open(&path, &SessionDatabaseOptions::new()).expect("open session db");
        let database = opened.database;
        database
            .connection()
            .execute(
                "insert into session \
                 (id, project_id, slug, directory, title, version, time_created, time_updated) \
                 values (?1, 'test', ?1, '.', 'test', '4.2.0', 0, 0)",
                params![SESSION_ID],
            )
            .expect("insert session row");
        (directory, database)
    }

    fn completed_model_record() -> ModelUsageRecord {
        ModelUsageRecord {
            id: "mu_evt-1".to_string(),
            logical_request_id: "req-1".to_string(),
            attempt_index: 0,
            session_id: SESSION_ID.to_string(),
            turn_id: Some("turn-1".to_string()),
            trace_id: Some("trace-1".to_string()),
            query_source: "main_turn".to_string(),
            provider_id: "test-provider".to_string(),
            model_id: "test-model".to_string(),
            status: UsageStatus::Completed,
            started_at: 1_000,
            first_token_at: Some(1_120),
            completed_at: Some(1_500),
            duration_ms: Some(500),
            time_to_first_token_ms: Some(120),
            finish_reason: Some("end_turn".to_string()),
            tool_call_count: 1,
            input_tokens: 25,
            output_tokens: 6,
            reasoning_tokens: 2,
            cache_creation_input_tokens: 1,
            cache_read_input_tokens: 3,
            provider_total_tokens: Some(31),
            computed_total_tokens: 31,
            retry_count: 0,
            retryable: false,
            context_exceeded: false,
            error_type: None,
            error_code: None,
            error_message: None,
            raw_usage_json: Some(r#"{"inputTokens":25,"outputTokens":6}"#.to_string()),
        }
    }

    fn tool_start_record() -> ToolUsageStartRecord {
        ToolUsageStartRecord {
            id: format!("tu_{SESSION_ID}_tool-1"),
            session_id: SESSION_ID.to_string(),
            turn_id: Some("turn-1".to_string()),
            trace_id: Some("trace-1".to_string()),
            tool_call_id: "tool-1".to_string(),
            tool_name: "Read".to_string(),
            side_effect_scope: Some("none".to_string()),
            read_only: Some(true),
            started_at: 1_100,
        }
    }

    fn completed_tool_settlement() -> ToolUsageSettlement {
        ToolUsageSettlement {
            status: Some(UsageStatus::Completed),
            completed_at: 1_180,
            duration_ms: Some(80),
            first_output_at: Some(1_170),
            exit_code: Some(0),
            output_bytes: Some(12),
            stdout_bytes: Some(12),
            stderr_bytes: Some(0),
            truncated: Some(false),
            error_type: None,
            error_code: None,
            error_message: None,
        }
    }

    fn settle_turn(conn: &Connection) {
        settle_turn_usage(
            conn,
            &TurnUsageSettlement {
                session_id: SESSION_ID.to_string(),
                turn_id: "turn-1".to_string(),
                trace_id: Some("trace-1".to_string()),
                status: UsageStatus::Completed,
                started_at: Some(900),
                completed_at: 1_600,
                retryable: false,
                cancelled_by_user: false,
                context_exceeded: false,
                error_type: None,
                error_code: None,
            },
        )
        .expect("settle turn usage");
    }

    #[test]
    fn writes_populate_all_three_usage_tables() {
        let (_directory, database) = open_database();
        let conn = database.connection();

        record_model_usage(conn, &completed_model_record()).expect("model usage");
        upsert_tool_usage_start(conn, &tool_start_record()).expect("tool start");
        settle_tool_usage(conn, SESSION_ID, "tool-1", &completed_tool_settlement())
            .expect("tool result");
        settle_turn(conn);

        #[allow(clippy::type_complexity)]
        let (
            model_rows,
            model_errors,
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cache_creation_tokens,
            cache_read_tokens,
            total_tokens,
            avg_ttft,
            model_id,
            model_status,
        ): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            Option<f64>,
            String,
            String,
        ) = conn
            .query_row(
                "select count(*), \
                        coalesce(sum(case when status = 'error' then 1 else 0 end), 0), \
                        coalesce(sum(input_tokens), 0), coalesce(sum(output_tokens), 0), \
                        coalesce(sum(reasoning_tokens), 0), \
                        coalesce(sum(cache_creation_input_tokens), 0), \
                        coalesce(sum(cache_read_input_tokens), 0), \
                        coalesce(sum(computed_total_tokens), 0), \
                        avg(time_to_first_token_ms), max(model_id), max(status) \
                 from model_usage",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                    ))
                },
            )
            .expect("model usage rows");
        assert_eq!(
            (
                model_rows,
                model_errors,
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cache_creation_tokens,
                cache_read_tokens,
                total_tokens,
                avg_ttft,
            ),
            (1, 0, 25, 6, 2, 1, 3, 31, Some(120.0))
        );
        assert_eq!(model_id, "test-model");
        assert_eq!(model_status, "completed");

        let (tool_rows, tool_errors, tool_name, tool_status, tool_duration) = conn
            .query_row(
                "select count(*), \
                        coalesce(sum(case when status = 'error' then 1 else 0 end), 0), \
                        max(tool_name), max(status), max(duration_ms) \
                 from tool_usage",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .expect("tool usage rows");
        assert_eq!((tool_rows, tool_errors), (1, 0));
        assert_eq!(tool_name, "Read");
        assert_eq!(tool_status, "completed");
        assert_eq!(tool_duration, 80);

        #[allow(clippy::type_complexity)]
        let (turn_rows, turn_status, requests, tools, tokens, duration, ttft, started_at): (
            i64,
            String,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = conn
            .query_row(
                "select count(*), max(status), max(model_request_count), \
                        max(tool_call_count), max(computed_total_tokens), max(duration_ms), \
                        max(time_to_first_token_ms), max(started_at) \
                 from turn_usage where session_id = ?1 and turn_id = 'turn-1'",
                [SESSION_ID],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .expect("turn usage row");
        assert_eq!((turn_rows, requests, tools, tokens), (1, 1, 1, 31));
        assert_eq!(turn_status, "completed");
        assert_eq!((duration, ttft, started_at), (700, 220, 900));
    }

    #[test]
    fn duplicate_writes_do_not_double_count() {
        let (_directory, database) = open_database();
        let conn = database.connection();

        for _ in 0..2 {
            record_model_usage(conn, &completed_model_record()).expect("model usage");
            upsert_tool_usage_start(conn, &tool_start_record()).expect("tool start");
            settle_tool_usage(conn, SESSION_ID, "tool-1", &completed_tool_settlement())
                .expect("tool result");
            settle_turn(conn);
        }
        // A late start replay must not downgrade the settled tool row.
        upsert_tool_usage_start(conn, &tool_start_record()).expect("tool start replay");

        let model_rows: i64 = conn
            .query_row("select count(*) from model_usage", [], |row| row.get(0))
            .unwrap();
        let tool_rows: i64 = conn
            .query_row("select count(*) from tool_usage", [], |row| row.get(0))
            .unwrap();
        let turn_rows: i64 = conn
            .query_row("select count(*) from turn_usage", [], |row| row.get(0))
            .unwrap();
        let tool_status: String = conn
            .query_row("select status from tool_usage", [], |row| row.get(0))
            .unwrap();
        assert_eq!((model_rows, tool_rows, turn_rows), (1, 1, 1));
        assert_eq!(tool_status, "completed");

        let (tokens, requests, tools, turn_total): (i64, i64, i64, i64) = conn
            .query_row(
                "select \
                   (select coalesce(sum(computed_total_tokens), 0) from model_usage), \
                   (select count(*) from model_usage), \
                   (select count(*) from tool_usage), \
                   (select coalesce(sum(computed_total_tokens), 0) from turn_usage)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("aggregate usage counts");
        assert_eq!((tokens, requests, tools, turn_total), (31, 1, 1, 31));
    }

    fn tool_start_record_for(tool_call_id: &str, started_at: i64) -> ToolUsageStartRecord {
        ToolUsageStartRecord {
            id: format!("tu_{SESSION_ID}_{tool_call_id}"),
            session_id: SESSION_ID.to_string(),
            turn_id: Some("turn-1".to_string()),
            trace_id: Some("trace-1".to_string()),
            tool_call_id: tool_call_id.to_string(),
            tool_name: "Bash".to_string(),
            side_effect_scope: Some("shell".to_string()),
            read_only: Some(false),
            started_at,
        }
    }

    fn cancelled_turn_settlement(completed_at: i64) -> TurnUsageSettlement {
        TurnUsageSettlement {
            session_id: SESSION_ID.to_string(),
            turn_id: "turn-1".to_string(),
            trace_id: Some("trace-1".to_string()),
            status: UsageStatus::Cancelled,
            started_at: Some(900),
            completed_at,
            retryable: false,
            cancelled_by_user: true,
            context_exceeded: false,
            error_type: None,
            error_code: None,
        }
    }

    #[test]
    fn settle_cancelled_turn_cancels_running_tools_and_keeps_settled_rows() {
        let (_directory, database) = open_database();
        let conn = database.connection();

        upsert_tool_usage_start(conn, &tool_start_record_for("tool-done", 1_080))
            .expect("start settled tool");
        upsert_tool_usage_start(conn, &tool_start_record_for("tool-running", 1_100))
            .expect("start running tool");
        settle_tool_usage(conn, SESSION_ID, "tool-done", &completed_tool_settlement())
            .expect("settle completed tool");

        settle_turn_usage(conn, &cancelled_turn_settlement(1_600)).expect("settle cancelled turn");

        let (done_status, done_completed, done_duration): (String, i64, i64) = conn
            .query_row(
                "select status, completed_at, duration_ms from tool_usage where tool_call_id = 'tool-done'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("settled tool row");
        assert_eq!(
            (done_status.as_str(), done_completed, done_duration),
            ("completed", 1_180, 80),
            "a live result must not be overwritten by the turn settlement"
        );

        let (running_status, running_completed, running_duration): (String, i64, i64) = conn
            .query_row(
                "select status, completed_at, duration_ms from tool_usage where tool_call_id = 'tool-running'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("interrupted tool row");
        assert_eq!(
            (running_status.as_str(), running_completed, running_duration),
            ("cancelled", 1_600, 500)
        );

        let (turn_status, tool_calls, tool_errors): (String, i64, i64) = conn
            .query_row(
                "select status, tool_call_count, tool_error_count from turn_usage \
                 where session_id = ?1 and turn_id = 'turn-1'",
                [SESSION_ID],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("cancelled turn row");
        assert_eq!(
            (turn_status.as_str(), tool_calls, tool_errors),
            ("cancelled", 2, 0)
        );

        // Re-delivering the terminal event is a no-op: only `running` rows are
        // matched, and the aggregate is recomputed from unchanged rows.
        settle_turn_usage(conn, &cancelled_turn_settlement(1_900)).expect("re-settle turn");
        let (rerun_status, rerun_completed, rerun_duration): (String, i64, i64) = conn
            .query_row(
                "select status, completed_at, duration_ms from tool_usage where tool_call_id = 'tool-running'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("interrupted tool row after replay");
        assert_eq!(
            (rerun_status.as_str(), rerun_completed, rerun_duration),
            ("cancelled", 1_600, 500)
        );
    }

    #[test]
    fn settle_failed_turn_marks_running_tools_error() {
        let (_directory, database) = open_database();
        let conn = database.connection();

        upsert_tool_usage_start(conn, &tool_start_record_for("tool-running", 1_200))
            .expect("start running tool");
        settle_turn_usage(
            conn,
            &TurnUsageSettlement {
                session_id: SESSION_ID.to_string(),
                turn_id: "turn-1".to_string(),
                trace_id: None,
                status: UsageStatus::Error,
                started_at: Some(1_000),
                completed_at: 1_400,
                retryable: true,
                cancelled_by_user: false,
                context_exceeded: false,
                error_type: Some("provider_error".to_string()),
                error_code: None,
            },
        )
        .expect("settle failed turn");

        let (tool_status, tool_completed): (String, i64) = conn
            .query_row(
                "select status, completed_at from tool_usage where tool_call_id = 'tool-running'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("failed tool row");
        assert_eq!((tool_status.as_str(), tool_completed), ("error", 1_400));
        let (turn_status, tool_errors): (String, i64) = conn
            .query_row(
                "select status, tool_error_count from turn_usage where turn_id = 'turn-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("failed turn row");
        assert_eq!((turn_status.as_str(), tool_errors), ("error", 1));
    }

    #[test]
    fn model_usage_retries_replace_one_logical_request_row() {
        let (_directory, database) = open_database();
        let conn = database.connection();

        let mut first = completed_model_record();
        first.id = "mu_attempt_1".to_string();
        first.logical_request_id = "req-shared".to_string();
        first.status = UsageStatus::Error;
        first.first_token_at = None;
        first.retry_count = 1;
        record_model_usage(conn, &first).expect("first failed attempt");

        let mut second = completed_model_record();
        second.id = "mu_attempt_2".to_string();
        second.logical_request_id = "req-shared".to_string();
        second.retry_count = 2;
        record_model_usage(conn, &second).expect("successful attempt");

        let (rows, id, retry_count, status): (i64, String, i64, String) = conn
            .query_row(
                "select count(*), max(id), max(retry_count), max(status) from model_usage \
                 where logical_request_id = 'req-shared'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("logical request row");
        assert_eq!(
            (rows, id.as_str(), retry_count, status.as_str()),
            (1, "mu_attempt_2", 2, "completed")
        );
    }

    #[test]
    fn session_usage_details_report_pure_speed_ttft_and_errors() {
        let (_directory, database) = open_database();
        let conn = database.connection();
        record_model_usage(conn, &completed_model_record()).expect("model usage");
        upsert_tool_usage_start(conn, &tool_start_record()).expect("tool start");
        settle_tool_usage(conn, SESSION_ID, "tool-1", &completed_tool_settlement())
            .expect("settle tool");
        settle_turn_usage(
            conn,
            &TurnUsageSettlement {
                session_id: SESSION_ID.to_string(),
                turn_id: "turn-1".to_string(),
                trace_id: None,
                status: UsageStatus::Completed,
                started_at: Some(900),
                completed_at: 1_600,
                retryable: false,
                cancelled_by_user: false,
                context_exceeded: false,
                error_type: None,
                error_code: None,
            },
        )
        .expect("settle turn");

        let details = load_session_usage_details(conn, SESSION_ID).expect("details");
        assert_eq!(details.completed_request_count, 1);
        assert_eq!(details.turn_count, 1);
        assert_eq!(details.tool_call_count, 1);
        assert_eq!(details.last_request_input, 25);
        assert_eq!(details.last_completed_at, Some(1_500));
        assert_eq!(details.last.ttft_ms, Some(220));
        assert!(!details.last.ttft_partial);
        assert_eq!(details.last.client_ms, Some(100));
        assert_eq!(details.last.api_ttft_ms, Some(120));
        // pure generation speed: output / (first_token_at..completed_at)
        let tps = details.last.tps_gen.expect("tps gen");
        assert!((tps - 6.0 / 0.38).abs() < 1e-9, "tps={tps}");
        assert_eq!(details.last.input_tokens, 25);
        assert_eq!(details.last.cache_read_tokens, 3);
        assert_eq!(details.last.cache_fresh_tokens, 22);
        assert_eq!(details.last.model_id.as_deref(), Some("test-model"));
        assert_eq!(details.errors.total, 0);
        assert_eq!(details.tools.len(), 1);
        assert_eq!(details.tools[0].name, "Read");
        assert_eq!(details.tools[0].count, 1);
    }

    #[test]
    fn cancelled_turns_are_not_counted_as_errors() {
        let (_directory, database) = open_database();
        let conn = database.connection();
        record_model_usage(conn, &completed_model_record()).expect("model usage");
        settle_turn_usage(
            conn,
            &TurnUsageSettlement {
                session_id: SESSION_ID.to_string(),
                turn_id: "turn-1".to_string(),
                trace_id: None,
                status: UsageStatus::Cancelled,
                started_at: Some(1_000),
                completed_at: 1_600,
                retryable: false,
                cancelled_by_user: true,
                context_exceeded: false,
                error_type: None,
                error_code: None,
            },
        )
        .expect("settle cancelled turn");
        let details = load_session_usage_details(conn, SESSION_ID).expect("details");
        assert_eq!(details.errors.turns, 0);
        assert_eq!(details.errors.total, 0);
        // The latest turn is not completed, so TTFT falls back to the partial
        // single-request approximation.
        assert!(details.last.ttft_partial);
        assert_eq!(details.last.ttft_ms, Some(120));
    }

    #[test]
    fn context_exceeded_flags_only_rejections_after_the_last_completed_request() {
        let (_directory, database) = open_database();
        let conn = database.connection();
        record_model_usage(conn, &completed_model_record()).expect("model usage");

        let clean = load_session_usage_details(conn, SESSION_ID).expect("details");
        assert!(!clean.context_exceeded);
        assert_eq!(clean.context_exceeded_at, None);

        let mut exceeded = completed_model_record();
        exceeded.id = "mu_exc".to_string();
        exceeded.logical_request_id = "req-exc".to_string();
        exceeded.turn_id = Some("turn-2".to_string());
        exceeded.status = UsageStatus::Error;
        exceeded.started_at = 2_000;
        exceeded.first_token_at = None;
        exceeded.completed_at = Some(2_100);
        exceeded.time_to_first_token_ms = None;
        exceeded.error_type = Some("model_context_exceeded".to_string());
        exceeded.context_exceeded = true;
        record_model_usage(conn, &exceeded).expect("exceeded usage");

        let flagged = load_session_usage_details(conn, SESSION_ID).expect("details");
        assert!(flagged.context_exceeded);
        assert_eq!(flagged.context_exceeded_at, Some(2_100));
        // The previous completed request still drives the last-turn metrics.
        assert_eq!(flagged.last_completed_at, Some(1_500));
        assert_eq!(flagged.last_request_input, 25);
    }

    #[test]
    fn settle_tool_usage_without_start_does_not_insert_a_row() {
        let (_directory, database) = open_database();
        let conn = database.connection();
        let updated = settle_tool_usage(conn, SESSION_ID, "missing", &completed_tool_settlement())
            .expect("settle missing tool");
        assert_eq!(updated, 0);
        let rows: i64 = conn
            .query_row("select count(*) from tool_usage", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }
}
