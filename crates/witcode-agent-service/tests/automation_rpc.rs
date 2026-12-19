mod common;

use std::time::{Duration, Instant};

use chrono::{Datelike, Days, Local, LocalResult, NaiveDateTime, TimeZone, Timelike};
use common::{call_json, call_raw, ServiceHarness, TestDir, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value as Json};

fn local_dt(ms: i64) -> chrono::DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .expect("valid local timestamp")
}

fn to_local_ms(naive: NaiveDateTime) -> i64 {
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(datetime) => datetime.timestamp_millis(),
        LocalResult::Ambiguous(earliest, latest) => {
            earliest.timestamp_millis().min(latest.timestamp_millis())
        }
        LocalResult::None => panic!("local time does not exist in this timezone"),
    }
}

fn expected_minute_next(anchor: i64, interval: i64) -> i64 {
    anchor + interval * 60_000
}

fn expected_hourly_next(anchor: i64, interval: i64, minute: i64) -> i64 {
    let dt = local_dt(anchor);
    let base = to_local_ms(
        dt.date_naive()
            .and_hms_opt(dt.hour(), minute as u32, 0)
            .expect("base"),
    );
    let step = interval * 3_600_000;
    if base > anchor {
        base
    } else {
        base + ((anchor - base) / step + 1) * step
    }
}

fn expected_daily_next(anchor: i64, interval: i64, hour: i64, minute: i64) -> i64 {
    let dt = local_dt(anchor);
    let base = to_local_ms(
        dt.date_naive()
            .and_hms_opt(hour as u32, minute as u32, 0)
            .expect("base"),
    );
    if base > anchor {
        base
    } else {
        let date = dt
            .date_naive()
            .checked_add_days(Days::new(interval as u64))
            .expect("date");
        to_local_ms(
            date.and_hms_opt(hour as u32, minute as u32, 0)
                .expect("target"),
        )
    }
}

fn expected_weekly_next(
    anchor: i64,
    interval: i64,
    hour: i64,
    minute: i64,
    weekdays: &[i64],
) -> i64 {
    let dt = local_dt(anchor);
    let anchor_monday = dt
        .date_naive()
        .checked_sub_days(Days::new(dt.weekday().num_days_from_monday() as u64))
        .expect("monday");
    let mut offsets: Vec<u64> = weekdays.iter().map(|day| ((day + 6) % 7) as u64).collect();
    offsets.sort_unstable();
    offsets.dedup();
    let step_days = interval as u64 * 7;
    for step in 0..10u64 {
        let monday = anchor_monday
            .checked_add_days(Days::new(step * step_days))
            .expect("monday");
        for offset in &offsets {
            let date = monday.checked_add_days(Days::new(*offset)).expect("date");
            let ms = to_local_ms(
                date.and_hms_opt(hour as u32, minute as u32, 0)
                    .expect("target"),
            );
            if ms > anchor {
                return ms;
            }
        }
    }
    panic!("weekly rule produced no candidate");
}

fn expected_next_daily_clock(now: i64, hour: u32, minute: u32) -> i64 {
    let dt = local_dt(now);
    for offset in 0..=1u64 {
        let date = dt
            .date_naive()
            .checked_add_days(Days::new(offset))
            .expect("date");
        let ms = to_local_ms(date.and_hms_opt(hour, minute, 0).expect("target"));
        if ms > now {
            return ms;
        }
    }
    panic!("daily clock produced no candidate");
}

fn assert_rule_schema(rule: &Json) -> &serde_json::Map<String, Json> {
    let object = rule.as_object().expect("scheduleRule object");
    const KEYS: [&str; 9] = [
        "unit",
        "interval",
        "hour",
        "minute",
        "anchorAt",
        "weekdays",
        "monthDays",
        "months",
        "monthlyMode",
    ];
    for key in object.keys() {
        assert!(KEYS.contains(&key.as_str()), "unexpected rule key {key}");
    }
    let unit = object["unit"].as_str().expect("unit");
    assert!(["minute", "hourly", "daily", "weekly", "monthly", "yearly"].contains(&unit));
    assert!(object["interval"].as_i64().is_some_and(|value| value > 0));
    assert!((0..=23).contains(&object["hour"].as_i64().expect("hour")));
    assert!((0..=59).contains(&object["minute"].as_i64().expect("minute")));
    assert!(object["anchorAt"].as_i64().is_some());
    if let Some(weekdays) = object.get("weekdays") {
        for day in weekdays.as_array().expect("weekdays") {
            assert!((0..=6).contains(&day.as_i64().expect("weekday")));
        }
    }
    if let Some(month_days) = object.get("monthDays") {
        for day in month_days.as_array().expect("monthDays") {
            assert!((1..=31).contains(&day.as_i64().expect("monthDay")));
        }
    }
    if let Some(months) = object.get("months") {
        for month in months.as_array().expect("months") {
            assert!((1..=12).contains(&month.as_i64().expect("month")));
        }
    }
    object
}

fn assert_protocol(record: &Json) {
    assert!(record["automationId"]
        .as_str()
        .is_some_and(|v| !v.is_empty()));
    let cron = record["cronExpr"].as_str().expect("cronExpr");
    assert_eq!(cron.split_whitespace().count(), 5);
    assert!(record["prompt"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(record["enabled"].is_boolean());
    let lifecycle = record["lifecycleStatus"].as_str().expect("lifecycle");
    assert!(["active", "completed", "failed", "paused"].contains(&lifecycle));
    assert!(record["runCount"].as_i64().is_some_and(|v| v >= 0));
    assert!(record["recurring"].is_boolean());
    if let Some(rule) = record.get("scheduleRule") {
        assert_rule_schema(rule);
    }
}

async fn rpc_create(channel: &witcode_rpc::Channel, params: Json) -> Json {
    let record = call_json(channel, "createAutomation", params).await;
    assert_protocol(&record);
    record
}

async fn rpc_list(channel: &witcode_rpc::Channel, workspace: &str) -> Vec<Json> {
    call_json(
        channel,
        "listAutomations",
        json!({"workspacePath": workspace}),
    )
    .await
    .as_array()
    .expect("listAutomations array")
    .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_relative_delay_and_interval_carrier_persist_shared_rules() {
    let dir = TestDir::new("automation-rpc-delay");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    // relativeDelayMinutes persists a canonical minute rule + compatible cron.
    let before = chrono::Utc::now().timestamp_millis();
    let delayed = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Delay task",
            "prompt": "Ping",
            "cronExpr": "* * * * *",
            "relativeDelayMinutes": 7
        }),
    )
    .await;
    let after = chrono::Utc::now().timestamp_millis();
    let delayed_id = delayed["automationId"].as_str().unwrap().to_string();
    assert_eq!(delayed["recurring"], json!(false));
    let rule = assert_rule_schema(delayed.get("scheduleRule").expect("delay rule"));
    assert_eq!(rule["unit"], json!("minute"));
    assert_eq!(rule["interval"], json!(7));
    let anchor = rule["anchorAt"].as_i64().expect("anchorAt");
    assert!(anchor >= before && anchor <= after);
    let next_run_at = delayed["nextRunAt"].as_i64().expect("nextRunAt");
    assert_eq!(next_run_at, expected_minute_next(anchor, 7));
    let target = local_dt(next_run_at);
    assert_eq!(rule["hour"].as_i64(), Some(target.hour() as i64));
    assert_eq!(rule["minute"].as_i64(), Some(target.minute() as i64));
    assert_eq!(
        delayed["cronExpr"],
        json!(format!(
            "{} {} {} {} *",
            target.minute(),
            target.hour(),
            target.day(),
            target.month()
        ))
    );

    // setAutomationEnabled(false) then true keeps the rule and the same plan.
    let disabled = call_raw(
        &channel,
        "setAutomationEnabled",
        json!({
            "workspacePath": ws,
            "automationId": delayed_id,
            "enabled": false
        }),
    )
    .await
    .expect("disable");
    assert_eq!(disabled, json!(null));
    let listed = rpc_list(&channel, &ws).await;
    let record = listed
        .iter()
        .find(|record| record["automationId"] == json!(delayed_id))
        .expect("disabled record");
    assert_eq!(record["enabled"], json!(false));
    assert_eq!(record["lifecycleStatus"], json!("paused"));
    assert!(record.get("nextRunAt").is_none());
    assert_eq!(record["scheduleRule"]["anchorAt"].as_i64(), Some(anchor));

    let enabled = call_raw(
        &channel,
        "setAutomationEnabled",
        json!({
            "workspacePath": ws,
            "automationId": delayed_id,
            "enabled": true
        }),
    )
    .await
    .expect("enable");
    assert_eq!(enabled, json!(null));
    let listed = rpc_list(&channel, &ws).await;
    let record = listed
        .iter()
        .find(|record| record["automationId"] == json!(delayed_id))
        .expect("re-enabled record");
    assert_eq!(record["enabled"], json!(true));
    assert_eq!(record["lifecycleStatus"], json!("active"));
    assert_eq!(record["scheduleRule"]["anchorAt"].as_i64(), Some(anchor));
    assert_eq!(record["cronExpr"], delayed["cronExpr"]);
    assert_eq!(
        record["nextRunAt"].as_i64(),
        Some(next_run_at),
        "re-enabling a scheduled automation must not move its plan"
    );

    // intervalUnit + interval persists the carrier rule (cron display retained).
    let before = chrono::Utc::now().timestamp_millis();
    let daily = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Every 40 days",
            "prompt": "Carrier",
            "cronExpr": "0 9 * * *",
            "intervalUnit": "daily",
            "interval": 40
        }),
    )
    .await;
    let after = chrono::Utc::now().timestamp_millis();
    assert_eq!(daily["recurring"], json!(true));
    assert!(daily.get("maxRuns").is_none());
    assert_eq!(daily["cronExpr"], json!("0 9 * * *"));
    let rule = assert_rule_schema(daily.get("scheduleRule").expect("daily rule"));
    assert_eq!(rule["unit"], json!("daily"));
    assert_eq!(rule["interval"], json!(40));
    assert_eq!(rule["hour"], json!(9));
    assert_eq!(rule["minute"], json!(0));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert_eq!(
        daily["nextRunAt"].as_i64(),
        Some(expected_daily_next(anchor, 40, 9, 0))
    );

    // Shared-schema yearly carrier via RPC.
    let before = chrono::Utc::now().timestamp_millis();
    let yearly = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Every 2 years",
            "prompt": "Yearly carrier",
            "cronExpr": "0 6 15 6 *",
            "intervalUnit": "yearly",
            "interval": 2
        }),
    )
    .await;
    let after = chrono::Utc::now().timestamp_millis();
    let rule = assert_rule_schema(yearly.get("scheduleRule").expect("yearly rule"));
    assert_eq!(rule["unit"], json!("yearly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(6));
    assert_eq!(rule["minute"], json!(0));
    assert_eq!(rule["months"], json!([6]));
    assert_eq!(rule["monthDays"], json!([15]));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert_eq!(yearly["recurring"], json!(true));
    assert!(yearly.get("maxRuns").is_none());

    // Invalid conflict combinations fail with invalidParams and persist nothing.
    let before_count = rpc_list(&channel, &ws).await.len();
    let invalid_carrier = call_raw(
        &channel,
        "createAutomation",
        json!({
            "workspacePath": ws,
            "title": "Bad carrier",
            "prompt": "Bad",
            "cronExpr": "0 9 * * *",
            "intervalUnit": "daily",
            "interval": 201
        }),
    )
    .await
    .expect_err("interval out of range must fail");
    assert!(
        invalid_carrier.starts_with("invalidParams:"),
        "unexpected error: {invalid_carrier}"
    );
    assert_eq!(rpc_list(&channel, &ws).await.len(), before_count);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_update_cron_clears_rule_and_carrier_update_builds_rule() {
    let dir = TestDir::new("automation-rpc-update");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    // Create a rule-bearing automation via relative delay.
    let delayed = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Reminder",
            "prompt": "Remind",
            "cronExpr": "0 9 * * *",
            "relativeDelayMinutes": 5
        }),
    )
    .await;
    let delayed_id = delayed["automationId"].as_str().unwrap().to_string();
    assert!(delayed.get("scheduleRule").is_some());

    // Updating only cronExpr/title clears the old rule and computes from cron.
    let before = chrono::Utc::now().timestamp_millis();
    let updated = call_json(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": delayed_id,
            "title": "Evening",
            "cronExpr": "0 18 * * *"
        }),
    )
    .await;
    assert_protocol(&updated);
    assert_eq!(updated["automationId"], json!(delayed_id));
    assert_eq!(updated["cronExpr"], json!("0 18 * * *"));
    assert_eq!(updated["title"], json!("Evening"));
    assert!(
        updated.get("scheduleRule").is_none(),
        "old scheduleRule must be cleared when cron-only update happens"
    );
    assert_eq!(
        updated["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(before, 18, 0))
    );

    // Plain weekly cron, then carrier update without a new cron.
    let before = chrono::Utc::now().timestamp_millis();
    let weekly = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Monday",
            "prompt": "Monday",
            "cronExpr": "0 9 * * 1"
        }),
    )
    .await;
    let weekly_id = weekly["automationId"].as_str().unwrap().to_string();
    assert!(weekly.get("scheduleRule").is_none());
    assert_eq!(
        weekly["nextRunAt"].as_i64(),
        Some(expected_weekly_next(before, 1, 9, 0, &[1]))
    );
    let before = chrono::Utc::now().timestamp_millis();
    let carrier = call_json(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": weekly_id,
            "title": "Every 2 weeks",
            "intervalUnit": "weekly",
            "interval": 2
        }),
    )
    .await;
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol(&carrier);
    let rule = assert_rule_schema(carrier.get("scheduleRule").expect("weekly rule"));
    assert_eq!(rule["unit"], json!("weekly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(9));
    assert_eq!(rule["minute"], json!(0));
    assert_eq!(rule["weekdays"], json!([1]));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert_eq!(carrier["cronExpr"], json!("0 9 * * 1"));
    assert_eq!(carrier["recurring"], json!(true));
    assert!(carrier.get("maxRuns").is_none());
    assert_eq!(
        carrier["nextRunAt"].as_i64(),
        Some(expected_weekly_next(anchor, 2, 9, 0, &[1]))
    );

    // Carrier update with a new compatible cron takes fields from that cron.
    let before = chrono::Utc::now().timestamp_millis();
    let hourly = call_json(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": weekly_id,
            "title": "Every 3 hours",
            "cronExpr": "20 * * * *",
            "intervalUnit": "hourly",
            "interval": 3
        }),
    )
    .await;
    let after = chrono::Utc::now().timestamp_millis();
    let rule = assert_rule_schema(hourly.get("scheduleRule").expect("hourly rule"));
    assert_eq!(rule["unit"], json!("hourly"));
    assert_eq!(rule["interval"], json!(3));
    assert_eq!(rule["hour"], json!(0));
    assert_eq!(rule["minute"], json!(20));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert_eq!(hourly["cronExpr"], json!("20 * * * *"));
    assert_eq!(
        hourly["nextRunAt"].as_i64(),
        Some(expected_hourly_next(anchor, 3, 20))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_cross_workspace_and_missing_workspace_are_rejected() {
    let dir = TestDir::new("automation-rpc-scope");
    let workspace_a = dir.path().join("workspace-a");
    let workspace_b = dir.path().join("workspace-b");
    std::fs::create_dir_all(&workspace_a).unwrap();
    std::fs::create_dir_all(&workspace_b).unwrap();
    let ws_a = workspace_a.to_string_lossy().to_string();
    let ws_b = workspace_b.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let created = rpc_create(
        &channel,
        json!({
            "workspacePath": ws_a,
            "title": "Owned by A",
            "prompt": "A task",
            "cronExpr": "0 9 * * *"
        }),
    )
    .await;
    let id = created["automationId"].as_str().unwrap().to_string();
    let db_path = harness.service.paths().tasks_index_db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open tasks index");
        conn.execute(
            "INSERT INTO automation_runs (\
                run_id, automation_id, workspace_key, scheduled_at, trigger, model_selection, \
                dispatch_status, outcome, session_id, error, attempts, created_at, updated_at\
             ) VALUES ('run-a-rpc', ?1, ?2, NULL, 'manual', NULL, 'dispatched', 'succeeded', \
                'sess_run_a', NULL, 1, 10, 10)",
            rusqlite::params![id, ws_a],
        )
        .expect("insert A run");
    }

    let not_found = format!("Automation not found: {id}");
    let cross_workspace_cases = [
        (
            "setAutomationEnabled",
            json!({"workspacePath": ws_b, "automationId": id, "enabled": false}),
            not_found.clone(),
        ),
        (
            "restartAutomation",
            json!({"workspacePath": ws_b, "automationId": id}),
            not_found.clone(),
        ),
        (
            "listAutomationRuns",
            json!({"workspacePath": ws_b, "automationId": id}),
            not_found.clone(),
        ),
        (
            "deleteAutomationRun",
            json!({"workspacePath": ws_b, "runId": "run-a-rpc"}),
            "Automation run not found: run-a-rpc".to_string(),
        ),
        (
            "deleteAutomation",
            json!({"workspacePath": ws_b, "automationId": id}),
            not_found.clone(),
        ),
        (
            "updateAutomation",
            json!({"workspacePath": ws_b, "automationId": id, "title": "Hijack"}),
            not_found.clone(),
        ),
    ];
    for (method, params, expected) in cross_workspace_cases {
        let error = call_raw(&channel, method, params)
            .await
            .expect_err("cross-workspace call must fail");
        assert_eq!(error, expected, "method: {method}");
    }

    // Missing or invalid workspacePath is rejected, never treated as global.
    let missing_workspace_cases = [
        ("deleteAutomation", json!({"automationId": id})),
        (
            "setAutomationEnabled",
            json!({"automationId": id, "enabled": false}),
        ),
        ("restartAutomation", json!({"automationId": id})),
        ("listAutomationRuns", json!({"automationId": id})),
        ("deleteAutomationRun", json!({"runId": "run-a-rpc"})),
        (
            "updateAutomation",
            json!({"automationId": id, "title": "Hijack"}),
        ),
        (
            "deleteAutomation",
            json!({"workspacePath": "   ", "automationId": id}),
        ),
    ];
    for (method, params) in missing_workspace_cases {
        let error = call_raw(&channel, method, params)
            .await
            .expect_err("missing workspace must fail");
        assert!(
            error.starts_with("invalidParams:"),
            "{method} unexpected error: {error}"
        );
        assert!(
            error.contains("workspacePath"),
            "{method} error should mention workspacePath: {error}"
        );
    }

    // Workspace B still sees nothing; workspace A is untouched.
    assert!(rpc_list(&channel, &ws_b).await.is_empty());
    let owned = rpc_list(&channel, &ws_a).await;
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0]["automationId"], json!(id));
    assert_eq!(owned[0]["title"], json!("Owned by A"));
    assert_eq!(owned[0]["enabled"], json!(true));
    assert_eq!(owned[0]["lifecycleStatus"], json!("active"));

    let runs = call_json(
        &channel,
        "listAutomationRuns",
        json!({"workspacePath": ws_a, "automationId": id}),
    )
    .await;
    let runs = runs.as_array().expect("runs array");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["runId"], json!("run-a-rpc"));

    let deleted_run = call_raw(
        &channel,
        "deleteAutomationRun",
        json!({"workspacePath": ws_a, "runId": "run-a-rpc"}),
    )
    .await
    .expect("delete own run");
    assert_eq!(deleted_run, json!(null));
    let missing_run = call_raw(
        &channel,
        "deleteAutomationRun",
        json!({"workspacePath": ws_a, "runId": "run-a-rpc"}),
    )
    .await
    .expect_err("delete missing run");
    assert_eq!(missing_run, "Automation run not found: run-a-rpc");
    let runs = call_json(
        &channel,
        "listAutomationRuns",
        json!({"workspacePath": ws_a, "automationId": id}),
    )
    .await;
    assert_eq!(runs, json!([]));

    // Own-workspace delete succeeds and wrong-workspace delete then reports missing.
    let wrong_delete = call_raw(
        &channel,
        "deleteAutomation",
        json!({"workspacePath": ws_b, "automationId": id}),
    )
    .await
    .expect_err("wrong workspace delete");
    assert_eq!(wrong_delete, not_found);
    let deleted = call_raw(
        &channel,
        "deleteAutomation",
        json!({"workspacePath": ws_a, "automationId": id}),
    )
    .await
    .expect("delete own automation");
    assert_eq!(deleted, json!(null));
    assert!(rpc_list(&channel, &ws_a).await.is_empty());
    let gone = call_raw(
        &channel,
        "deleteAutomation",
        json!({"workspacePath": ws_a, "automationId": id}),
    )
    .await
    .expect_err("delete missing automation");
    assert_eq!(gone, format!("Automation not found: {id}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_completed_recurring_revival_and_schedule_validation() {
    let dir = TestDir::new("automation-rpc-revive");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let finite = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Finite",
            "prompt": "Once",
            "cronExpr": "0 9 * * *",
            "recurring": false,
            "maxRuns": 1
        }),
    )
    .await;
    let finite_id = finite["automationId"].as_str().unwrap().to_string();
    assert_eq!(finite["recurring"], json!(false));
    assert_eq!(finite["maxRuns"], json!(1));
    let db_path = harness.service.paths().tasks_index_db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open tasks index");
        let changed = conn
            .execute(
                "UPDATE automations SET lifecycle_status = 'completed', enabled = 0, \
                    next_run_at = NULL, scheduled_run_count = 1 WHERE automation_id = ?1",
                rusqlite::params![finite_id],
            )
            .expect("force completed");
        assert_eq!(changed, 1);
    }

    // CronUpdate-equivalent RPC revives a completed finite automation.
    let revived = call_json(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": finite_id,
            "title": "Recurring again",
            "recurring": true
        }),
    )
    .await;
    assert_protocol(&revived);
    assert_eq!(revived["title"], json!("Recurring again"));
    assert_eq!(revived["recurring"], json!(true));
    assert_eq!(revived["enabled"], json!(true));
    assert_eq!(revived["lifecycleStatus"], json!("active"));
    assert!(revived.get("maxRuns").is_none());
    assert_eq!(
        revived["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(
            revived["updatedAt"].as_i64().unwrap(),
            9,
            0
        ))
    );

    // Malformed scheduleRule / impossible cron are rejected quickly.
    let now = chrono::Utc::now().timestamp_millis();
    let malformed_params = [
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 9 * * *", "scheduleRule": {"unit": "daily", "interval": 999_999_999, "hour": 0, "minute": 0, "anchorAt": now}}),
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 9 * * *", "scheduleRule": {"unit": "daily", "interval": -5, "hour": 0, "minute": 0, "anchorAt": now}}),
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 9 * * *", "scheduleRule": {"unit": "daily", "interval": "5", "hour": 0, "minute": 0, "anchorAt": now}}),
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 9 * * *", "scheduleRule": {"unit": "daily", "interval": 1, "minute": 0, "anchorAt": now}}),
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 9 * * *", "scheduleRule": {"unit": "bogus", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now}}),
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 9 * * *", "scheduleRule": {"unit": "daily", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now, "extra": true}}),
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 9 * * *", "scheduleRule": "bad"}),
        json!({"workspacePath": ws, "prompt": "Bad", "title": "Bad", "cronExpr": "0 0 31 2 *"}),
    ];
    let started = Instant::now();
    let mut malformed_reasons = Vec::new();
    for params in malformed_params {
        let error = call_raw(&channel, "createAutomation", params)
            .await
            .expect_err("malformed create must fail");
        malformed_reasons.push(error);
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "malformed RPC batch took too long: {:?}",
        started.elapsed()
    );
    for reason in &malformed_reasons {
        assert!(
            reason.starts_with("invalidParams:"),
            "unexpected error: {reason}"
        );
    }
    assert_eq!(rpc_list(&channel, &ws).await.len(), 1);

    let bad_update = call_raw(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": finite_id,
            "title": "Hijack",
            "scheduleRule": {"unit": "daily", "interval": 1_000_000_000, "hour": 0, "minute": 0, "anchorAt": now}
        }),
    )
    .await
    .expect_err("malformed update must fail");
    assert!(
        bad_update.starts_with("invalidParams:"),
        "unexpected update error: {bad_update}"
    );
    let stored = rpc_list(&channel, &ws).await;
    let stored = stored
        .iter()
        .find(|record| record["automationId"] == json!(finite_id))
        .expect("finite record");
    assert_eq!(stored["title"], json!("Recurring again"));
    assert_eq!(stored["cronExpr"], json!("0 9 * * *"));

    // UI enumerated scheduleRule create is accepted and fully validated.
    let before = chrono::Utc::now().timestamp_millis();
    let custom = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Custom rule",
            "prompt": "Custom",
            "cronExpr": "0 9 * * *",
            "scheduleRule": {
                "unit": "weekly",
                "interval": 2,
                "hour": 8,
                "minute": 30,
                "weekdays": [1, 3],
                "anchorAt": 1_700_000_000_000i64
            }
        }),
    )
    .await;
    let after = chrono::Utc::now().timestamp_millis();
    let custom_id = custom["automationId"].as_str().unwrap().to_string();
    let rule = assert_rule_schema(custom.get("scheduleRule").expect("custom rule"));
    assert_eq!(rule["unit"], json!("weekly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(8));
    assert_eq!(rule["minute"], json!(30));
    assert_eq!(rule["weekdays"], json!([1, 3]));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(
        anchor >= before && anchor <= after,
        "create re-anchors rule to now"
    );
    assert_eq!(
        custom["nextRunAt"].as_i64(),
        Some(expected_weekly_next(anchor, 2, 8, 30, &[1, 3]))
    );

    // Updating with the same rule definition preserves the stored anchorAt.
    let preserved = call_json(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": custom_id,
            "title": "Custom rule",
            "scheduleRule": {
                "unit": "weekly",
                "interval": 2,
                "hour": 8,
                "minute": 30,
                "weekdays": [1, 3],
                "anchorAt": 1_780_000_000_000i64
            }
        }),
    )
    .await;
    assert_eq!(
        preserved["scheduleRule"]["anchorAt"].as_i64(),
        Some(anchor),
        "unchanged rule definition keeps anchorAt"
    );

    // Updating to a different canonical rule (monthly weekday mode) re-anchors
    // and persists when-driven fields.
    let before = chrono::Utc::now().timestamp_millis();
    let monthly = call_json(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws,
            "automationId": custom_id,
            "title": "First Monday",
            "scheduleRule": {
                "unit": "monthly",
                "interval": 1,
                "hour": 7,
                "minute": 45,
                "weekdays": [1],
                "monthlyMode": "weekday",
                "anchorAt": 1_700_000_000_000i64
            }
        }),
    )
    .await;
    let after = chrono::Utc::now().timestamp_millis();
    let rule = assert_rule_schema(monthly.get("scheduleRule").expect("monthly rule"));
    assert_eq!(rule["unit"], json!("monthly"));
    assert_eq!(rule["interval"], json!(1));
    assert_eq!(rule["hour"], json!(7));
    assert_eq!(rule["minute"], json!(45));
    assert_eq!(rule["weekdays"], json!([1]));
    assert_eq!(rule["monthlyMode"], json!("weekday"));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert!(monthly["nextRunAt"].as_i64().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_delay_schedule_rule_roundtrip_and_unified_interval_bounds() {
    let dir = TestDir::new("automation-rpc-rule-bounds");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    // delayMinutes 300/1440 persist as minute rules; re-submitting the stored
    // scheduleRule on update must succeed (old 200-carrier bound rejected it).
    for delay in [300i64, 1440] {
        let delayed = rpc_create(
            &channel,
            json!({
                "workspacePath": ws,
                "title": format!("Delay {delay}"),
                "prompt": format!("Delay {delay}"),
                "relativeDelayMinutes": delay
            }),
        )
        .await;
        let id = delayed["automationId"].as_str().unwrap().to_string();
        let rule = assert_rule_schema(delayed.get("scheduleRule").expect("delay rule"));
        assert_eq!(rule["unit"], json!("minute"));
        assert_eq!(rule["interval"], json!(delay));
        let anchor = rule["anchorAt"].as_i64().expect("anchorAt");
        let next = delayed["nextRunAt"].as_i64().expect("nextRunAt");
        assert_eq!(next, expected_minute_next(anchor, delay));

        let updated = call_json(
            &channel,
            "updateAutomation",
            json!({
                "workspacePath": ws,
                "automationId": id,
                "title": format!("Roundtrip {delay}"),
                "scheduleRule": delayed["scheduleRule"].clone()
            }),
        )
        .await;
        assert_protocol(&updated);
        assert_eq!(updated["title"], json!(format!("Roundtrip {delay}")));
        let updated_rule = assert_rule_schema(updated.get("scheduleRule").expect("updated rule"));
        assert_eq!(updated_rule["unit"], json!("minute"));
        assert_eq!(updated_rule["interval"], json!(delay));
        assert_eq!(updated_rule["anchorAt"], json!(anchor));
        assert_eq!(updated["nextRunAt"], json!(next));
    }

    let now = chrono::Utc::now().timestamp_millis();
    // Boundary: daily 200/201/1200 are legal (bound is 1200); 1201 is rejected.
    for interval in [200i64, 201, 1200] {
        let created = rpc_create(
            &channel,
            json!({
                "workspacePath": ws,
                "title": format!("Daily {interval}"),
                "prompt": "Daily rule",
                "cronExpr": "0 9 * * *",
                "scheduleRule": {
                    "unit": "daily",
                    "interval": interval,
                    "hour": 9,
                    "minute": 0,
                    "anchorAt": now
                }
            }),
        )
        .await;
        assert_eq!(created["scheduleRule"]["interval"], json!(interval));
    }
    // Boundary: minute 525600 legal; 525601 rejected.
    let minute_max = rpc_create(
        &channel,
        json!({
            "workspacePath": ws,
            "title": "Minute max",
            "prompt": "Minute max",
            "cronExpr": "0 9 * * *",
            "scheduleRule": {
                "unit": "minute",
                "interval": 525600,
                "hour": 9,
                "minute": 0,
                "anchorAt": now
            }
        }),
    )
    .await;
    assert_eq!(minute_max["scheduleRule"]["interval"], json!(525600));

    for (unit, interval, extra) in [
        ("daily", 1201i64, json!({})),
        ("minute", 525601i64, json!({})),
        ("monthly", 1201i64, json!({"monthDays": [1]})),
    ] {
        let mut rule = json!({
            "unit": unit,
            "interval": interval,
            "hour": 9,
            "minute": 0,
            "anchorAt": now
        });
        for (key, value) in extra.as_object().unwrap() {
            rule[key] = value.clone();
        }
        let error = call_raw(
            &channel,
            "createAutomation",
            json!({
                "workspacePath": ws,
                "title": "Bad interval",
                "prompt": "Bad",
                "cronExpr": "0 9 * * *",
                "scheduleRule": rule
            }),
        )
        .await
        .expect_err("out-of-range scheduleRule.interval must be rejected");
        assert!(
            error.starts_with("invalidParams:") && error.contains("interval"),
            "unexpected error for {unit} {interval}: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_workspace_path_identity_and_target_task_binding_are_validated() {
    let dir = TestDir::new("automation-rpc-workspace-binding");
    let workspace_a = dir.path().join("workspace-a");
    let workspace_b = dir.path().join("workspace-b");
    std::fs::create_dir_all(&workspace_a).unwrap();
    std::fs::create_dir_all(&workspace_b).unwrap();
    let ws_a = workspace_a.to_string_lossy().to_string();
    let ws_b = workspace_b.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    for (session_id, path, identity) in [
        ("ses-rpc-ws-a", ws_a.as_str(), "remote-rpc-A"),
        ("ses-rpc-ws-b", ws_b.as_str(), "remote-rpc-B"),
    ] {
        let created = call_json(
            &channel,
            "createSession",
            json!({
                "workspacePath": path,
                "workspaceIdentity": identity,
                "sessionId": session_id,
                "mode": "build",
                "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
            }),
        )
        .await;
        assert_eq!(
            created.pointer("/session/sessionId").and_then(Json::as_str),
            Some(session_id)
        );
    }

    // Cross-paired workspacePath + workspaceIdentity are rejected on create and list.
    for (path, identity) in [
        (ws_a.as_str(), "remote-rpc-B"),
        (ws_b.as_str(), "remote-rpc-A"),
    ] {
        let error = call_raw(
            &channel,
            "createAutomation",
            json!({
                "workspacePath": path,
                "workspaceIdentity": identity,
                "title": "Mismatched",
                "prompt": "Mismatched",
                "cronExpr": "0 9 * * *"
            }),
        )
        .await
        .expect_err("mismatched workspace path/identity must be rejected");
        assert!(
            error.starts_with("invalidParams:") && error.contains("workspacePath"),
            "unexpected create error: {error}"
        );
        let list_error = call_raw(
            &channel,
            "listAutomations",
            json!({
                "workspacePath": path,
                "workspaceIdentity": identity
            }),
        )
        .await
        .expect_err("mismatched list workspace must be rejected");
        assert!(
            list_error.starts_with("invalidParams:") && list_error.contains("workspacePath"),
            "unexpected list error: {list_error}"
        );
    }

    // Matching pair + own session binds successfully.
    let bound = rpc_create(
        &channel,
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "remote-rpc-A",
            "title": "Bound own",
            "prompt": "Own session",
            "cronExpr": "0 9 * * *",
            "targetTaskId": "ses-rpc-ws-a"
        }),
    )
    .await;
    assert_eq!(bound["workspaceKey"], json!("remote-rpc-A"));
    assert_eq!(bound["targetTaskId"], json!("ses-rpc-ws-a"));

    // Cross-workspace targetTaskId is rejected.
    let cross = call_raw(
        &channel,
        "createAutomation",
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "remote-rpc-A",
            "title": "Cross target",
            "prompt": "Cross session",
            "cronExpr": "0 9 * * *",
            "targetTaskId": "ses-rpc-ws-b"
        }),
    )
    .await
    .expect_err("cross-workspace targetTaskId must be rejected");
    assert!(
        cross.contains("targetTaskId") && cross.contains("different workspace"),
        "unexpected cross target error: {cross}"
    );

    // Unknown targetTaskId is rejected fail-closed.
    let unknown = call_raw(
        &channel,
        "createAutomation",
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "remote-rpc-A",
            "title": "Unknown target",
            "prompt": "Unknown session",
            "cronExpr": "0 9 * * *",
            "targetTaskId": "ses-rpc-unknown"
        }),
    )
    .await
    .expect_err("unknown targetTaskId must be rejected");
    assert!(
        unknown.contains("targetTaskId") && unknown.contains("not a known session"),
        "unexpected unknown target error: {unknown}"
    );

    // Mismatched update is rejected without mutating the automation.
    let bound_id = bound["automationId"].as_str().unwrap().to_string();
    let update_error = call_raw(
        &channel,
        "updateAutomation",
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "remote-rpc-B",
            "automationId": bound_id,
            "title": "Hijack"
        }),
    )
    .await
    .expect_err("mismatched update must be rejected");
    assert!(
        update_error.starts_with("invalidParams:"),
        "unexpected update error: {update_error}"
    );
    let listed = call_json(
        &channel,
        "listAutomations",
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "remote-rpc-A"
        }),
    )
    .await
    .as_array()
    .expect("list array")
    .clone();
    let record = listed
        .iter()
        .find(|record| record["automationId"] == json!(bound_id))
        .expect("bound automation");
    assert_eq!(record["title"], json!("Bound own"));
}
