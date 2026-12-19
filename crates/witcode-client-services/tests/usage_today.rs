//! Today-range coverage for the local App Usage snapshot.
//!
//! These tests drive the real session database schema (CLI migration 0010) and
//! assert the local-day boundary, local-hour buckets, session titles and the
//! top-20 session ordering exposed to the UI.

mod common;

use std::path::{Path, PathBuf};

use common::TempDir;
use rusqlite::{params, Connection};
use serde_json::{json, Value as Json};
use witcode_client_services::usage_stats::app_usage::load_app_usage_snapshot;
use witcode_storage::sqlite::session_db::{SessionDatabase, SessionDatabaseOptions};

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;
/// 2026-01-15T00:00:00Z
const DAY_START: i64 = 1_768_435_200_000;
/// 2026-01-15T12:00:00Z
const NOW: i64 = DAY_START + 12 * HOUR_MS;

fn open_database(temp: &TempDir) -> (PathBuf, SessionDatabase) {
    let path = temp.path().join(".witcode/cli/db/db.sqlite");
    let opened = SessionDatabase::open(&path, &SessionDatabaseOptions::new())
        .expect("open session database");
    (path, opened.database)
}

fn insert_session(conn: &Connection, id: &str, title: &str) {
    conn.execute(
        "insert into session \
         (id, project_id, slug, directory, title, version, time_created, time_updated) \
         values (?1, 'test', ?1, '.', ?2, '4.2.0', 0, 0)",
        params![id, title],
    )
    .expect("insert session row");
}

#[allow(clippy::too_many_arguments)]
fn insert_model(
    conn: &Connection,
    id: &str,
    session_id: &str,
    started_at: i64,
    completed_at: Option<i64>,
    model_id: &str,
    total_tokens: i64,
) {
    conn.execute(
        "insert into model_usage \
         (id, logical_request_id, session_id, query_source, provider_id, model_id, status, \
          started_at, completed_at, computed_total_tokens) \
         values (?1, ?1, ?2, 'main_turn', 'test-provider', ?3, 'completed', ?4, ?5, ?6)",
        params![
            id,
            session_id,
            model_id,
            started_at,
            completed_at,
            total_tokens
        ],
    )
    .expect("insert model usage row");
}

fn insert_turn(conn: &Connection, session_id: &str, turn_id: &str, started_at: i64) {
    conn.execute(
        "insert into turn_usage \
         (session_id, turn_id, status, started_at, completed_at, computed_total_tokens) \
         values (?1, ?2, 'completed', ?3, ?3, 0)",
        params![session_id, turn_id, started_at],
    )
    .expect("insert turn usage row");
}

fn today_snapshot(path: &Path, time_zone: &str, now: i64) -> Json {
    load_app_usage_snapshot(path, "today", Some(time_zone), now)
        .expect("load today app usage snapshot")
}

#[test]
fn today_snapshot_buckets_local_hours_and_aggregates_sessions() {
    let temp = TempDir::new("usage-today-hours");
    let (path, database) = open_database(&temp);
    let conn = database.connection();

    insert_session(conn, "s1", "First session");
    insert_session(conn, "s2", "");
    insert_session(conn, "s3", "Third session");

    let ten = DAY_START + 10 * HOUR_MS;
    let eleven = DAY_START + 11 * HOUR_MS;
    insert_model(
        conn,
        "m-0",
        "s1",
        DAY_START,
        Some(DAY_START + MINUTE_MS),
        "m1",
        50,
    );
    insert_model(
        conn,
        "m-10a",
        "s1",
        ten,
        Some(ten + 5 * MINUTE_MS),
        "m1",
        1_000,
    );
    insert_model(conn, "m-10b", "s1", ten + 30 * MINUTE_MS, None, "m1", 200);
    insert_model(
        conn,
        "m-11a",
        "s2",
        eleven,
        Some(eleven + MINUTE_MS),
        "m2",
        500,
    );
    insert_model(conn, "m-11b", "s2", eleven + 5 * MINUTE_MS, None, "m1", 300);
    // Previous local day 23:59 and a request that starts after "now" are out.
    insert_model(conn, "m-prev", "s3", DAY_START - MINUTE_MS, None, "m1", 999);
    insert_model(conn, "m-next", "s3", NOW + MINUTE_MS, None, "m1", 999);
    // Inclusive upper bound: exactly at `now` still counts.
    insert_model(conn, "m-now", "s3", NOW, None, "m1", 10);

    insert_turn(conn, "s1", "turn-1", ten);
    insert_turn(conn, "s2", "turn-2", eleven);
    drop(database);

    let snapshot = today_snapshot(&path, "UTC", NOW);
    assert_eq!(snapshot["range"], json!("today"));
    assert_eq!(snapshot["timeZone"], json!("UTC"));
    assert_eq!(snapshot["generatedAt"], json!(NOW));
    assert_eq!(snapshot["source"], json!("agent-db"));
    assert_eq!(snapshot["summary"]["totalTokens"], json!(2_060));
    assert_eq!(snapshot["summary"]["totalTurns"], json!(2));

    assert_eq!(
        snapshot["hourlyByModel"],
        json!([
            { "hour": 0, "modelId": "m1", "totalTokens": 50 },
            { "hour": 10, "modelId": "m1", "totalTokens": 1_200 },
            { "hour": 11, "modelId": "m2", "totalTokens": 500 },
            { "hour": 11, "modelId": "m1", "totalTokens": 300 },
            { "hour": 12, "modelId": "m1", "totalTokens": 10 },
        ])
    );

    assert_eq!(
        snapshot["sessions"],
        json!([
            {
                "sessionId": "s1",
                "title": "First session",
                "requestCount": 3,
                "totalTokens": 1_250,
                "lastActivityAt": ten + 30 * MINUTE_MS,
            },
            {
                "sessionId": "s2",
                "title": null,
                "requestCount": 2,
                "totalTokens": 800,
                "lastActivityAt": eleven + 5 * MINUTE_MS,
            },
            {
                "sessionId": "s3",
                "title": "Third session",
                "requestCount": 1,
                "totalTokens": 10,
                "lastActivityAt": NOW,
            },
        ])
    );
}

#[test]
fn today_range_respects_time_zone_midnight_and_cross_midnight() {
    // UTC+8: 2026-01-15 00:00 local == 2026-01-14T16:00Z.
    // UTC-5: 2026-01-15 00:00 local == 2026-01-15T05:00Z.
    let cases = [
        ("Asia/Shanghai", DAY_START - 8 * HOUR_MS, 20),
        ("America/New_York", DAY_START + 5 * HOUR_MS, 7),
    ];
    for (time_zone, local_midnight, local_hour_now) in cases {
        let temp = TempDir::new("usage-today-tz");
        let (path, database) = open_database(&temp);
        let conn = database.connection();
        insert_session(conn, "prev", "Previous day");
        insert_session(conn, "today", "Today");

        // 23:59 of the previous local day.
        insert_model(
            conn,
            "m-2359",
            "prev",
            local_midnight - MINUTE_MS,
            None,
            "m1",
            900,
        );
        // 00:00 and 00:01 of the local day.
        insert_model(conn, "m-0000", "today", local_midnight, None, "m1", 100);
        insert_model(
            conn,
            "m-0001",
            "today",
            local_midnight + MINUTE_MS,
            None,
            "m1",
            200,
        );
        // Local time at `now`.
        insert_model(conn, "m-now", "today", NOW, None, "m1", 300);
        // After now: excluded even though it is still the same local day.
        insert_model(conn, "m-after", "prev", NOW + HOUR_MS, None, "m1", 900);
        drop(database);

        let snapshot = today_snapshot(&path, time_zone, NOW);
        assert_eq!(
            snapshot["summary"]["totalTokens"],
            json!(600),
            "{time_zone}: cross-midnight rows must be split by the local day"
        );
        assert_eq!(
            snapshot["hourlyByModel"],
            json!([
                { "hour": 0, "modelId": "m1", "totalTokens": 300 },
                { "hour": local_hour_now, "modelId": "m1", "totalTokens": 300 },
            ]),
            "{time_zone}: hour buckets must use the requested zone"
        );
        let sessions = snapshot["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 1, "{time_zone}: only today's session");
        assert_eq!(sessions[0]["sessionId"], json!("today"));
        assert_eq!(sessions[0]["totalTokens"], json!(600));
    }
}

#[test]
fn today_snapshot_without_database_returns_empty_optional_fields() {
    let temp = TempDir::new("usage-today-empty");
    let missing = temp.path().join("missing.sqlite");

    let snapshot = today_snapshot(&missing, "UTC", NOW);
    assert_eq!(snapshot["range"], json!("today"));
    assert_eq!(snapshot["summary"]["totalTokens"], json!(0));
    assert_eq!(snapshot["hourlyByModel"], json!([]));
    assert_eq!(snapshot["sessions"], json!([]));
    assert_eq!(snapshot["source"], json!("agent-db"));

    let week = load_app_usage_snapshot(&missing, "7d", Some("UTC"), NOW)
        .expect("load 7d app usage snapshot");
    assert!(week.get("hourlyByModel").is_none());
    assert!(week.get("sessions").is_none());
}

#[test]
fn today_sessions_keep_top_20_sorted_by_tokens() {
    let temp = TempDir::new("usage-today-top20");
    let (path, database) = open_database(&temp);
    let conn = database.connection();
    for index in 1..=21 {
        let session_id = format!("s{index:02}");
        insert_session(conn, &session_id, &format!("Session {index}"));
        insert_model(
            conn,
            &format!("m{index:02}"),
            &session_id,
            DAY_START + HOUR_MS,
            None,
            "m1",
            index * 10,
        );
    }
    drop(database);

    let snapshot = today_snapshot(&path, "UTC", NOW);
    assert_eq!(snapshot["summary"]["totalTokens"], json!(2_310));
    let sessions = snapshot["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 20);
    assert_eq!(sessions[0]["sessionId"], json!("s21"));
    assert_eq!(sessions[0]["totalTokens"], json!(210));
    assert_eq!(sessions[19]["sessionId"], json!("s02"));
    assert_eq!(sessions[19]["totalTokens"], json!(20));
    let tokens: Vec<i64> = sessions
        .iter()
        .map(|session| session["totalTokens"].as_i64().expect("token total"))
        .collect();
    let mut sorted = tokens.clone();
    sorted.sort_unstable_by(|left, right| right.cmp(left));
    assert_eq!(tokens, sorted);
}

/// Manual performance probe: 100k `model_usage` rows spread over 30 days.
///
/// This mirrors a long-lived local database: about 1.7k rows fall inside the
/// today window (00:00 to the fixed noon `now`), while the table as a whole
/// holds 100k rows.
/// Run with `cargo test -p witcode-client-services --test usage_today -- --ignored
/// --nocapture today_snapshot_100k_rows`.
#[test]
#[ignore = "manual 100k-row performance measurement"]
fn today_snapshot_100k_rows_stays_under_100ms() {
    let temp = TempDir::new("usage-today-perf");
    let (path, database) = open_database(&temp);
    let conn = database.connection();
    for index in 0..500 {
        insert_session(conn, &format!("perf-{index}"), "Perf session");
    }
    {
        let transaction = conn.unchecked_transaction().expect("begin perf insert");
        // Append chronologically over 30 days, like a real local database:
        // today's rows are the tail of the table and its indexes.
        let mut started_at = NOW - 30 * DAY_MS;
        let step = DAY_MS / 3_334;
        for index in 0..100_000i64 {
            let session_id = format!("perf-{}", index % 500);
            let id = format!("perf-model-{index}");
            transaction
                .execute(
                    "insert into model_usage \
                     (id, logical_request_id, session_id, query_source, provider_id, model_id, \
                      status, started_at, completed_at, computed_total_tokens) \
                     values (?1, ?1, ?2, 'main_turn', 'test-provider', ?3, 'completed', ?4, ?4, ?5)",
                    params![id, session_id, if index % 3 == 0 { "m1" } else { "m2" }, started_at, 100],
                )
                .expect("insert perf row");
            started_at += step;
        }
        transaction.commit().expect("commit perf rows");
    }
    drop(database);

    // Warm the OS page cache / finish WAL recovery before the timed call.
    let _ = today_snapshot(&path, "UTC", NOW);
    let started = std::time::Instant::now();
    let snapshot = today_snapshot(&path, "UTC", NOW);
    let elapsed = started.elapsed();
    eprintln!(
        "today snapshot over 100_000 model_usage rows took {:?} ({} sessions returned)",
        elapsed,
        snapshot["sessions"]
            .as_array()
            .map(|rows| rows.len())
            .unwrap_or(0)
    );
    assert_eq!(
        snapshot["sessions"].as_array().map(|rows| rows.len()),
        Some(20)
    );
    assert!(
        elapsed < std::time::Duration::from_millis(100),
        "today snapshot took {elapsed:?}, exceeding the 100ms budget"
    );
}
