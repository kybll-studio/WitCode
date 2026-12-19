use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use chrono::{Datelike, Days, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use serde_json::{json, Value as Json};
use tempfile::TempDir;

use witcode_agent_service::{
    AutomationCreateRequest, AutomationDeleteRequest, AutomationPauseRequest,
    AutomationRunListRequest, AutomationStore, AutomationStoreError, AutomationStoreErrorKind,
    AutomationUpdateRequest, AutomationWorkspace, HostAutomationPort, SqliteAutomationStore,
    AUTOMATION_CREATE_LIMIT, AUTOMATION_CREATE_LIMIT_CODE,
};
use witcode_tools::tool::handlers::automation::{
    CronCreateHandler, CronListHandler, CronPauseSelfHandler, CronUpdateHandler,
};
use witcode_tools::{
    AutomationPort, CoreError, CoreErrorType, ToolContext, ToolError, ToolHandler, ToolPorts,
};

const BOUND_SESSION_CREATE_ERROR: &str = "Cannot create a scheduled task inside a session that already belongs to a scheduled task. Ask the user to start a new chat to create another scheduled task.";

struct Fixture {
    _dir: TempDir,
    db_path: PathBuf,
    ws_a: PathBuf,
    ws_b: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("witcode-automation-port-{tag}-"))
            .tempdir()
            .expect("tempdir");
        let ws_a = dir.path().join("workspace-a");
        let ws_b = dir.path().join("workspace-b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        let db_path = dir.path().join("data").join("tasks-index.sqlite");
        Self {
            _dir: dir,
            db_path,
            ws_a,
            ws_b,
        }
    }

    fn store(&self) -> SqliteAutomationStore {
        SqliteAutomationStore::new(&self.db_path)
    }

    fn port(&self) -> HostAutomationPort {
        HostAutomationPort::new(&self.db_path)
    }

    fn workspace(&self, ws: &Path) -> AutomationWorkspace {
        AutomationWorkspace::new(ws.to_string_lossy().to_string(), None).unwrap()
    }

    fn identity_workspace(&self, ws: &Path, identity: &str) -> AutomationWorkspace {
        AutomationWorkspace::new(ws.to_string_lossy().to_string(), Some(identity.to_string()))
            .unwrap()
    }

    fn port_for(&self, ws: &Path) -> HostAutomationPort {
        self.port().bind_workspace(self.workspace(ws))
    }

    fn context(&self, ws: &Path, session: &str) -> ToolContext {
        ToolContext::new(ws, ws, session)
    }

    /// Tool context wired to a real handler-facing port bound to `ws`.
    fn ctx_with_port(&self, ws: &Path, session: &str) -> ToolContext {
        let port: Arc<dyn AutomationPort> = Arc::new(self.port_for(ws));
        self.ctx_with_arc(ws, session, port)
    }

    fn ctx_with_bound(
        &self,
        ws: &Path,
        session: &str,
        workspace: AutomationWorkspace,
    ) -> ToolContext {
        let port: Arc<dyn AutomationPort> = Arc::new(self.port().bind_workspace(workspace));
        self.ctx_with_arc(ws, session, port)
    }

    fn ctx_with_arc(&self, ws: &Path, session: &str, port: Arc<dyn AutomationPort>) -> ToolContext {
        ToolContext::new(ws, ws, session).with_ports(ToolPorts {
            automation: Some(port),
            ..Default::default()
        })
    }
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

fn local_dt(ms: i64) -> chrono::DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .expect("valid local timestamp")
}

fn expected_minute_next(anchor: i64, interval: i64) -> i64 {
    anchor + interval * 60_000
}

fn expected_hourly_next(anchor: i64, interval: i64, minute: i64) -> i64 {
    let dt = local_dt(anchor);
    let base_naive = dt
        .date_naive()
        .and_hms_opt(dt.hour(), minute as u32, 0)
        .expect("valid base");
    let base = to_local_ms(base_naive);
    let step = interval * 3_600_000;
    if base > anchor {
        base
    } else {
        let diff = anchor - base;
        base + (diff / step + 1) * step
    }
}

fn expected_daily_next(anchor: i64, interval: i64, hour: i64, minute: i64) -> i64 {
    let dt = local_dt(anchor);
    let base_naive = dt
        .date_naive()
        .and_hms_opt(hour as u32, minute as u32, 0)
        .expect("valid base");
    let base = to_local_ms(base_naive);
    if base > anchor {
        base
    } else {
        let date = dt
            .date_naive()
            .checked_add_days(Days::new(interval as u64))
            .expect("date");
        to_local_ms(
            date.and_hms_opt(hour as u32, minute as u32, 0)
                .expect("valid date"),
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
                    .expect("valid time"),
            );
            if ms > anchor {
                return ms;
            }
        }
    }
    panic!("weekly rule produced no candidate");
}

fn expected_monthly_date_next(
    anchor: i64,
    interval: i64,
    hour: i64,
    minute: i64,
    month_days: &[i64],
) -> i64 {
    let dt = local_dt(anchor);
    let anchor_index = dt.year() as i64 * 12 + (dt.month() as i64 - 1);
    let mut days = month_days.to_vec();
    days.sort_unstable();
    days.dedup();
    for step in 0..36i64 {
        let month_index = anchor_index + step * interval;
        let year = month_index.div_euclid(12) as i32;
        let month = (month_index.rem_euclid(12) + 1) as u32;
        for day in &days {
            if let Some(date) = NaiveDate::from_ymd_opt(year, month, *day as u32) {
                let ms = to_local_ms(
                    date.and_hms_opt(hour as u32, minute as u32, 0)
                        .expect("valid time"),
                );
                if ms > anchor {
                    return ms;
                }
            }
        }
    }
    panic!("monthly rule produced no candidate");
}

fn expected_yearly_next(
    anchor: i64,
    interval: i64,
    hour: i64,
    minute: i64,
    month: u32,
    day: u32,
) -> i64 {
    let dt = local_dt(anchor);
    let anchor_year = dt.year();
    for step in 0..8i64 {
        let year = i32::try_from(anchor_year as i64 + step * interval).expect("year");
        if let Some(date) = NaiveDate::from_ymd_opt(year, month, day) {
            let ms = to_local_ms(
                date.and_hms_opt(hour as u32, minute as u32, 0)
                    .expect("valid time"),
            );
            if ms > anchor {
                return ms;
            }
        }
    }
    panic!("yearly rule produced no candidate");
}

fn expected_next_daily_clock(now: i64, hour: u32, minute: u32) -> i64 {
    let dt = local_dt(now);
    for offset in 0..=1u64 {
        let date = dt
            .date_naive()
            .checked_add_days(Days::new(offset))
            .expect("date");
        let ms = to_local_ms(date.and_hms_opt(hour, minute, 0).expect("valid clock time"));
        if ms > now {
            return ms;
        }
    }
    panic!("daily clock produced no candidate");
}

fn expected_next_weekday(now: i64, weekday_from_monday: u32, hour: u32, minute: u32) -> i64 {
    let dt = local_dt(now);
    for offset in 0..=7u64 {
        let date = dt
            .date_naive()
            .checked_add_days(Days::new(offset))
            .expect("date");
        if date.weekday().num_days_from_monday() == weekday_from_monday {
            let ms = to_local_ms(date.and_hms_opt(hour, minute, 0).expect("valid clock time"));
            if ms > now {
                return ms;
            }
        }
    }
    panic!("weekday clock produced no candidate");
}

fn assert_rule_schema(rule: &Json) -> &serde_json::Map<String, Json> {
    let object = rule.as_object().expect("scheduleRule must be an object");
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
        assert!(
            KEYS.contains(&key.as_str()),
            "scheduleRule has unexpected key: {key}"
        );
    }
    let unit = object
        .get("unit")
        .and_then(Json::as_str)
        .expect("scheduleRule.unit");
    assert!(
        ["minute", "hourly", "daily", "weekly", "monthly", "yearly"].contains(&unit),
        "scheduleRule.unit is outside the shared enum: {unit}"
    );
    let interval = object
        .get("interval")
        .and_then(Json::as_i64)
        .expect("scheduleRule.interval");
    assert!(interval > 0, "interval must be positive");
    let hour = object
        .get("hour")
        .and_then(Json::as_i64)
        .expect("scheduleRule.hour");
    assert!((0..=23).contains(&hour), "hour out of range: {hour}");
    let minute = object
        .get("minute")
        .and_then(Json::as_i64)
        .expect("scheduleRule.minute");
    assert!((0..=59).contains(&minute), "minute out of range: {minute}");
    assert!(
        object.get("anchorAt").and_then(Json::as_i64).is_some(),
        "scheduleRule.anchorAt must be an integer"
    );
    if let Some(weekdays) = object.get("weekdays") {
        for day in weekdays.as_array().expect("weekdays array") {
            let value = day.as_i64().expect("weekday integer");
            assert!((0..=6).contains(&value), "weekday out of range: {value}");
        }
    }
    if let Some(month_days) = object.get("monthDays") {
        for day in month_days.as_array().expect("monthDays array") {
            let value = day.as_i64().expect("monthDay integer");
            assert!((1..=31).contains(&value), "monthDay out of range");
        }
    }
    if let Some(months) = object.get("months") {
        for month in months.as_array().expect("months array") {
            let value = month.as_i64().expect("month integer");
            assert!((1..=12).contains(&value), "month out of range");
        }
    }
    if let Some(mode) = object.get("monthlyMode") {
        let value = mode.as_str().expect("monthlyMode string");
        assert!(value == "date" || value == "weekday");
    }
    object
}

fn assert_protocol_shape(record: &Json) {
    let object = record.as_object().expect("automation object");
    assert!(object
        .get("automationId")
        .and_then(Json::as_str)
        .is_some_and(|value| !value.is_empty()));
    assert!(object.get("title").and_then(Json::as_str).is_some());
    let cron = object
        .get("cronExpr")
        .and_then(Json::as_str)
        .expect("cronExpr");
    assert_eq!(cron.split_whitespace().count(), 5, "cronExpr: {cron}");
    assert!(!object
        .get("prompt")
        .and_then(Json::as_str)
        .unwrap_or("")
        .is_empty());
    assert!(object.get("enabled").and_then(Json::as_bool).is_some());
    let lifecycle = object
        .get("lifecycleStatus")
        .and_then(Json::as_str)
        .expect("lifecycleStatus");
    assert!(["active", "completed", "failed", "paused"].contains(&lifecycle));
    assert!(object
        .get("runCount")
        .and_then(Json::as_i64)
        .is_some_and(|value| value >= 0));
    assert!(object.get("recurring").and_then(Json::as_bool).is_some());
    if let Some(next_run_at) = object.get("nextRunAt") {
        assert!(next_run_at.as_i64().is_some());
    }
    if let Some(max_runs) = object.get("maxRuns") {
        assert!(max_runs.as_i64().is_some_and(|value| value > 0));
    }
    if let Some(schedule_rule) = object.get("scheduleRule") {
        assert_rule_schema(schedule_rule);
    }
}

fn store_error(error: AutomationStoreError) -> (AutomationStoreErrorKind, String) {
    (error.kind(), error.into_message())
}

#[allow(clippy::result_large_err)]
async fn create_via_handler(ctx: &ToolContext, input: Json) -> Result<Json, ToolError> {
    CronCreateHandler
        .handle(input, ctx)
        .await
        .map(|value| value["automation"].clone())
}

#[allow(clippy::result_large_err)]
async fn update_via_handler(ctx: &ToolContext, input: Json) -> Result<Json, ToolError> {
    CronUpdateHandler
        .handle(input, ctx)
        .await
        .map(|value| value["automation"].clone())
}

fn core_error(error: ToolError) -> CoreError {
    match error {
        ToolError::Core(core) => core,
        ToolError::HandlerFailure(failure) => {
            panic!(
                "expected core error, got handler failure: {}",
                failure.message
            )
        }
    }
}

fn handler_failure_message(error: ToolError) -> String {
    match error {
        ToolError::HandlerFailure(failure) => failure.message,
        ToolError::Core(core) => panic!(
            "expected handler validation failure, got core error {:?}: {}",
            core.error_type, core.message
        ),
    }
}

async fn handler_create_error(ctx: &ToolContext, input: Json) -> ToolError {
    create_via_handler(ctx, input)
        .await
        .expect_err("create must be rejected")
}

#[tokio::test]
async fn unbound_port_fails_closed_and_identity_workspaces_isolate() {
    let fx = Fixture::new("binding");
    let unbound = fx.port();
    let ctx_unbound = fx.context(&fx.ws_a, "sess_unbound");

    let error = unbound.list(&ctx_unbound).await.expect_err("unbound list");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert!(error.message.contains("not bound to a workspace"));
    let error = unbound
        .create(
            &json!({"cron": "0 9 * * *", "prompt": "p", "title": "t"}),
            &ctx_unbound,
        )
        .await
        .expect_err("unbound create");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    let error = unbound
        .update(&json!({"id": "auto_x", "title": "t"}), &ctx_unbound)
        .await
        .expect_err("unbound update");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    let error = unbound
        .delete("auto_x", &ctx_unbound)
        .await
        .expect_err("unbound delete");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);

    let ws_a_str = fx.ws_a.to_string_lossy().to_string();
    let ws_identity_a = fx.identity_workspace(&fx.ws_a, "remote-A");
    let ws_identity_b = fx.identity_workspace(&fx.ws_a, "remote-B");
    let ws_path_key = fx.workspace(&fx.ws_a);
    let ctx_id_a = fx.ctx_with_bound(&fx.ws_a, "sess_remote_a", ws_identity_a.clone());
    let ctx_id_b = fx.ctx_with_bound(&fx.ws_a, "sess_remote_b", ws_identity_b.clone());
    let ctx_path_key = fx.ctx_with_bound(&fx.ws_a, "sess_path_key", ws_path_key.clone());

    let created = create_via_handler(
        &ctx_id_a,
        json!({"cron": "0 9 * * *", "prompt": "Remote A task", "title": "Remote A"}),
    )
    .await
    .expect("create identity A");
    let id_a = created["automationId"].as_str().unwrap().to_string();
    assert_protocol_shape(&created);

    let stored_a = fx.store().list(&ws_identity_a).expect("list identity A");
    assert_eq!(stored_a.len(), 1);
    assert_eq!(stored_a[0]["workspaceKey"], json!("remote-A"));
    assert_eq!(stored_a[0]["workspaceIdentity"], json!("remote-A"));
    assert_eq!(stored_a[0]["workspacePath"], json!(ws_a_str));
    assert_eq!(stored_a[0]["targetTaskId"], json!("sess_remote_a"));

    // Same path but different identity (and path-keyed) views are isolated.
    let port_b = fx.port().bind_workspace(ws_identity_b.clone());
    let port_path = fx.port().bind_workspace(ws_path_key.clone());
    assert!(port_b.list(&ctx_id_b).await.expect("list B").is_empty());
    assert!(port_path
        .list(&ctx_path_key)
        .await
        .expect("list path")
        .is_empty());
    let error = port_b
        .update(
            &json!({"id": id_a, "title": "Hijack", "cron": "0 18 * * *"}),
            &ctx_id_b,
        )
        .await
        .expect_err("other identity must not update");
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    assert_eq!(error.message, format!("Automation not found: {id_a}"));
    assert!(!port_b.delete(&id_a, &ctx_id_b).await.expect("delete B"));
    assert!(!port_path
        .delete(&id_a, &ctx_path_key)
        .await
        .expect("delete path"));

    // Identity B can create its own record; A still sees only its own.
    let created_b = create_via_handler(
        &ctx_id_b,
        json!({"cron": "0 8 * * *", "prompt": "Remote B task", "title": "Remote B"}),
    )
    .await
    .expect("create identity B");
    let id_b = created_b["automationId"].as_str().unwrap().to_string();
    assert_ne!(id_a, id_b);
    let list_a = fx.store().list(&ws_identity_a).unwrap();
    let list_b = fx.store().list(&ws_identity_b).unwrap();
    assert_eq!(list_a.len(), 1);
    assert_eq!(list_b.len(), 1);
    assert_eq!(list_a[0]["automationId"], json!(id_a));
    assert_eq!(list_b[0]["automationId"], json!(id_b));

    // Identity A port can update its own record.
    let port_a = fx.port().bind_workspace(ws_identity_a.clone());
    let updated = port_a
        .update(&json!({"id": id_a, "title": "Remote A renamed"}), &ctx_id_a)
        .await
        .expect("identity A update");
    assert_eq!(updated["title"], json!("Remote A renamed"));
    assert_eq!(updated["workspaceKey"], json!("remote-A"));
}

#[tokio::test]
async fn port_crud_list_and_workspace_isolation() {
    let fx = Fixture::new("crud");
    let port_a = fx.port_for(&fx.ws_a);
    let port_b = fx.port_for(&fx.ws_b);
    let ctx_a = fx.context(&fx.ws_a, "sess_a1");
    let ctx_b = fx.context(&fx.ws_b, "sess_b1");
    let ws_a_str = fx.ws_a.to_string_lossy().to_string();
    let ws_b_str = fx.ws_b.to_string_lossy().to_string();

    let created = port_a
        .create(
            &json!({"cron": "0 9 * * *", "prompt": "Check the build", "title": "Morning check"}),
            &ctx_a,
        )
        .await
        .expect("create automation");
    assert_protocol_shape(&created);
    let id = created["automationId"]
        .as_str()
        .expect("automationId")
        .to_string();
    assert_eq!(created["title"], json!("Morning check"));
    assert_eq!(created["cronExpr"], json!("0 9 * * *"));
    assert_eq!(created["prompt"], json!("Check the build"));
    assert_eq!(created["enabled"], json!(true));
    assert_eq!(created["lifecycleStatus"], json!("active"));
    assert_eq!(created["workspaceKey"], json!(ws_a_str));
    assert_eq!(created["targetTaskId"], json!("sess_a1"));
    assert_eq!(created["mode"], json!("build"));
    assert_eq!(created["recurring"], json!(true));
    assert_eq!(
        created["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(
            created["createdAt"].as_i64().unwrap(),
            9,
            0
        ))
    );

    // Workspace isolation: B cannot list/read A's automation.
    assert!(port_b.list(&ctx_b).await.expect("list b").is_empty());
    let listed = port_a.list(&ctx_a).await.expect("list a");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["automationId"], json!(id));

    // Cross-workspace update is an explicit not-found error.
    let error = port_b
        .update(
            &json!({"id": id, "title": "Hijacked", "cron": "0 18 * * *"}),
            &ctx_b,
        )
        .await
        .expect_err("cross-workspace update must fail");
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    assert_eq!(error.message, format!("Automation not found: {id}"));

    // Cross-workspace delete reports false (not deleted).
    assert!(!port_b.delete(&id, &ctx_b).await.expect("delete in b"));

    // Same-workspace update persists the patch.
    let updated = port_a
        .update(
            &json!({"id": id, "title": "Evening check", "cron": "0 18 * * *"}),
            &ctx_a,
        )
        .await
        .expect("update");
    assert_protocol_shape(&updated);
    assert_eq!(updated["automationId"], json!(id));
    assert_eq!(updated["title"], json!("Evening check"));
    assert_eq!(updated["cronExpr"], json!("0 18 * * *"));
    assert_eq!(updated["prompt"], json!("Check the build"));
    assert!(updated.get("scheduleRule").is_none());
    assert_eq!(
        updated["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(
            updated["updatedAt"].as_i64().unwrap(),
            18,
            0
        ))
    );

    // Store list_runs is workspace-scoped and starts empty.
    let runs = fx
        .store()
        .list_runs(&AutomationRunListRequest::in_workspace(
            fx.workspace(&fx.ws_a),
            id.clone(),
        ))
        .expect("list runs");
    assert!(runs.is_empty());

    assert!(port_a.delete(&id, &ctx_a).await.expect("delete in a"));
    assert!(!port_a.delete(&id, &ctx_a).await.expect("delete again"));
    assert!(port_a
        .list(&ctx_a)
        .await
        .expect("list after delete")
        .is_empty());

    // Workspace B's automation namespace is unaffected.
    let created_b = port_b
        .create(
            &json!({"cron": "0 8 * * *", "prompt": "B prompt", "title": "B title"}),
            &ctx_b,
        )
        .await
        .expect("create in b");
    assert_protocol_shape(&created_b);
    assert_eq!(created_b["workspaceKey"], json!(ws_b_str));
    assert_eq!(port_a.list(&ctx_a).await.expect("list a2").len(), 0);
    assert_eq!(port_b.list(&ctx_b).await.expect("list b2").len(), 1);
}

#[tokio::test]
async fn handler_create_delay_persists_canonical_minute_rule() {
    let fx = Fixture::new("delay");
    let ctx = fx.ctx_with_port(&fx.ws_a, "sess_delay");
    let before = chrono::Utc::now().timestamp_millis();
    let created = create_via_handler(
        &ctx,
        json!({"delayMinutes": 5, "prompt": "Remind me", "title": "In 5m"}),
    )
    .await
    .expect("delay create through handler");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&created);

    assert_eq!(created["title"], json!("In 5m"));
    assert_eq!(created["recurring"], json!(false));
    assert_eq!(created["enabled"], json!(true));
    assert_eq!(created["lifecycleStatus"], json!("active"));
    assert_eq!(created["mode"], json!("build"));
    assert_eq!(created["prompt"], json!("Remind me"));
    assert!(created.get("maxRuns").is_none());

    let rule = assert_rule_schema(created.get("scheduleRule").expect("delay scheduleRule"));
    assert_eq!(rule["unit"], json!("minute"));
    assert_eq!(rule["interval"], json!(5));
    let anchor = rule["anchorAt"].as_i64().expect("anchorAt");
    assert!(anchor >= before && anchor <= after, "anchorAt={anchor}");
    let next_run_at = created["nextRunAt"].as_i64().expect("nextRunAt");
    assert_eq!(next_run_at, expected_minute_next(anchor, 5));
    assert_eq!(
        rule["hour"].as_i64(),
        Some(local_dt(next_run_at).hour() as i64)
    );
    assert_eq!(
        rule["minute"].as_i64(),
        Some(local_dt(next_run_at).minute() as i64)
    );
    let target = local_dt(next_run_at);
    assert_eq!(
        created["cronExpr"],
        json!(format!(
            "{} {} {} {} *",
            target.minute(),
            target.hour(),
            target.day(),
            target.month()
        ))
    );

    // Full persisted record (handler projection omits binding fields).
    let stored = fx
        .store()
        .list(&fx.workspace(&fx.ws_a))
        .expect("stored records");
    assert_eq!(stored.len(), 1);
    assert_protocol_shape(&stored[0]);
    assert_eq!(stored[0]["automationId"], created["automationId"]);
    assert_eq!(stored[0]["targetTaskId"], json!("sess_delay"));
    assert_eq!(stored[0]["workspaceKey"], json!(fx.ws_a.to_string_lossy()));
    assert_eq!(stored[0]["workspacePath"], json!(fx.ws_a.to_string_lossy()));
    assert_eq!(stored[0]["scheduleRule"]["anchorAt"].as_i64(), Some(anchor));
    assert!(stored[0].get("modelSelection").is_none());
}

#[tokio::test]
async fn handler_create_interval_carrier_builds_shared_schema_rules_and_next_run() {
    let fx = Fixture::new("carrier");
    let store = fx.store();
    let workspace = fx.workspace(&fx.ws_a);

    // ── daily interval 40 with compatible cron "0 9 * * *" ──
    let ctx_daily = fx.ctx_with_port(&fx.ws_a, "sess_carrier_daily");
    let before = chrono::Utc::now().timestamp_millis();
    let daily = create_via_handler(
        &ctx_daily,
        json!({
            "cron": "0 9 * * *",
            "intervalUnit": "daily",
            "interval": 40,
            "prompt": "Every 40 days",
            "title": "Every 40 days"
        }),
    )
    .await
    .expect("daily carrier create");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&daily);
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
    assert_eq!(daily["recurring"], json!(true));
    assert_eq!(daily["cronExpr"], json!("0 9 * * *"));
    assert!(daily.get("maxRuns").is_none());

    // ── hourly interval 2 with compatible cron "15 * * * *" ──
    let ctx_hourly = fx.ctx_with_port(&fx.ws_a, "sess_carrier_hourly");
    let hourly = create_via_handler(
        &ctx_hourly,
        json!({
            "cron": "15 * * * *",
            "intervalUnit": "hourly",
            "interval": 2,
            "prompt": "Every 2 hours",
            "title": "Every 2 hours"
        }),
    )
    .await
    .expect("hourly carrier create");
    assert_protocol_shape(&hourly);
    let rule = assert_rule_schema(hourly.get("scheduleRule").expect("hourly rule"));
    assert_eq!(rule["unit"], json!("hourly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(0));
    assert_eq!(rule["minute"], json!(15));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert_eq!(
        hourly["nextRunAt"].as_i64(),
        Some(expected_hourly_next(anchor, 2, 15))
    );
    assert_eq!(hourly["recurring"], json!(true));
    assert_eq!(hourly["cronExpr"], json!("15 * * * *"));

    // ── weekly interval 2 with compatible cron "30 8 * * 1,3" ──
    let ctx_weekly = fx.ctx_with_port(&fx.ws_a, "sess_carrier_weekly");
    let weekly = create_via_handler(
        &ctx_weekly,
        json!({
            "cron": "30 8 * * 1,3",
            "intervalUnit": "weekly",
            "interval": 2,
            "prompt": "Every 2 weeks",
            "title": "Every 2 weeks"
        }),
    )
    .await
    .expect("weekly carrier create");
    assert_protocol_shape(&weekly);
    let rule = assert_rule_schema(weekly.get("scheduleRule").expect("weekly rule"));
    assert_eq!(rule["unit"], json!("weekly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(8));
    assert_eq!(rule["minute"], json!(30));
    assert_eq!(rule["weekdays"], json!([1, 3]));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert_eq!(
        weekly["nextRunAt"].as_i64(),
        Some(expected_weekly_next(anchor, 2, 8, 30, &[1, 3]))
    );
    assert_eq!(weekly["recurring"], json!(true));
    assert_eq!(weekly["cronExpr"], json!("30 8 * * 1,3"));

    // ── monthly interval 2 with compatible cron "15 7 1,15 * *" ──
    let ctx_monthly = fx.ctx_with_port(&fx.ws_a, "sess_carrier_monthly");
    let monthly = create_via_handler(
        &ctx_monthly,
        json!({
            "cron": "15 7 1,15 * *",
            "intervalUnit": "monthly",
            "interval": 2,
            "prompt": "Every 2 months",
            "title": "Every 2 months"
        }),
    )
    .await
    .expect("monthly carrier create");
    assert_protocol_shape(&monthly);
    let rule = assert_rule_schema(monthly.get("scheduleRule").expect("monthly rule"));
    assert_eq!(rule["unit"], json!("monthly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(7));
    assert_eq!(rule["minute"], json!(15));
    assert_eq!(rule["monthDays"], json!([1, 15]));
    assert_eq!(rule["monthlyMode"], json!("date"));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert_eq!(
        monthly["nextRunAt"].as_i64(),
        Some(expected_monthly_date_next(anchor, 2, 7, 15, &[1, 15]))
    );
    assert_eq!(monthly["recurring"], json!(true));
    assert_eq!(monthly["cronExpr"], json!("15 7 1,15 * *"));

    // ── yearly interval 2 with compatible cron "0 6 15 6 *" ──
    let ctx_yearly = fx.ctx_with_port(&fx.ws_a, "sess_carrier_yearly");
    let yearly = create_via_handler(
        &ctx_yearly,
        json!({
            "cron": "0 6 15 6 *",
            "intervalUnit": "yearly",
            "interval": 2,
            "prompt": "Every 2 years",
            "title": "Every 2 years"
        }),
    )
    .await
    .expect("yearly carrier create");
    assert_protocol_shape(&yearly);
    let rule = assert_rule_schema(yearly.get("scheduleRule").expect("yearly rule"));
    assert_eq!(rule["unit"], json!("yearly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(6));
    assert_eq!(rule["minute"], json!(0));
    assert_eq!(rule["months"], json!([6]));
    assert_eq!(rule["monthDays"], json!([15]));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert_eq!(
        yearly["nextRunAt"].as_i64(),
        Some(expected_yearly_next(anchor, 2, 6, 0, 6, 15))
    );
    assert_eq!(yearly["recurring"], json!(true));
    assert_eq!(yearly["cronExpr"], json!("0 6 15 6 *"));

    // Every persisted record must satisfy the shared schema.
    let stored = store.list(&workspace).expect("stored carrier records");
    assert_eq!(stored.len(), 5);
    for record in &stored {
        assert_protocol_shape(record);
        assert_rule_schema(record.get("scheduleRule").expect("stored rule"));
    }
}

#[tokio::test]
async fn handler_create_minute_cron_inference_and_plain_cron() {
    let fx = Fixture::new("cron-create");
    let store = fx.store();
    let workspace = fx.workspace(&fx.ws_a);

    // "*/10 * * * *" infers an anchored minute rule.
    let ctx_minute = fx.ctx_with_port(&fx.ws_a, "sess_infer");
    let before = chrono::Utc::now().timestamp_millis();
    let inferred = create_via_handler(
        &ctx_minute,
        json!({"cron": "*/10 * * * *", "prompt": "Every 10m", "title": "Every 10m"}),
    )
    .await
    .expect("minute cron create");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&inferred);
    let rule = assert_rule_schema(inferred.get("scheduleRule").expect("inferred rule"));
    assert_eq!(rule["unit"], json!("minute"));
    assert_eq!(rule["interval"], json!(10));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert_eq!(
        inferred["nextRunAt"].as_i64(),
        Some(expected_minute_next(anchor, 10))
    );
    assert_eq!(inferred["cronExpr"], json!("*/10 * * * *"));
    assert_eq!(inferred["recurring"], json!(true));

    // Plain daily cron keeps no scheduleRule and schedules the next local 9:00.
    let ctx_plain = fx.ctx_with_port(&fx.ws_a, "sess_plain");
    let before = chrono::Utc::now().timestamp_millis();
    let plain = create_via_handler(
        &ctx_plain,
        json!({"cron": "0 9 * * *", "prompt": "Daily 9", "title": "Daily 9"}),
    )
    .await
    .expect("plain cron create");
    assert_protocol_shape(&plain);
    assert!(plain.get("scheduleRule").is_none());
    assert_eq!(plain["cronExpr"], json!("0 9 * * *"));
    assert_eq!(plain["recurring"], json!(true));
    assert_eq!(
        plain["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(before, 9, 0))
    );

    // Handler CronList projects the persisted records.
    let listed = CronListHandler
        .handle(json!({}), &ctx_plain)
        .await
        .expect("CronList");
    let automations = listed["automations"].as_array().expect("automations");
    assert_eq!(automations.len(), 2);
    for automation in automations {
        assert_protocol_shape(automation);
    }

    // Store records carry the inferred rule and anchor fields.
    let stored = store.list(&workspace).expect("stored");
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().any(|record| {
        record["automationId"] == inferred["automationId"] && record.get("scheduleRule").is_some()
    }));
    assert!(stored.iter().any(|record| {
        record["automationId"] == plain["automationId"] && record.get("scheduleRule").is_none()
    }));
}

#[tokio::test]
async fn handler_update_only_cron_clears_or_infers_schedule_rule() {
    let fx = Fixture::new("update-cron");
    let store = fx.store();
    let workspace = fx.workspace(&fx.ws_a);

    // Create with delay => minute schedule rule, then update only cron/title.
    let ctx_delay = fx.ctx_with_port(&fx.ws_a, "sess_h3_delay");
    let delayed = create_via_handler(
        &ctx_delay,
        json!({"delayMinutes": 5, "prompt": "Reminder", "title": "Reminder"}),
    )
    .await
    .expect("delay create");
    let delayed_id = delayed["automationId"].as_str().unwrap().to_string();
    assert!(delayed.get("scheduleRule").is_some());

    let before = chrono::Utc::now().timestamp_millis();
    let updated = update_via_handler(
        &ctx_delay,
        json!({"id": delayed_id, "title": "Evening", "cron": "0 18 * * *"}),
    )
    .await
    .expect("update delay automation to cron");
    assert_protocol_shape(&updated);
    assert_eq!(updated["automationId"], json!(delayed_id));
    assert_eq!(updated["cronExpr"], json!("0 18 * * *"));
    assert_eq!(updated["title"], json!("Evening"));
    assert!(
        updated.get("scheduleRule").is_none(),
        "old delay rule must be cleared"
    );
    assert_eq!(
        updated["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(before, 18, 0))
    );

    // Update to "*/10 * * * *" infers a fresh anchored minute rule.
    let ctx_infer = fx.ctx_with_port(&fx.ws_a, "sess_h3_infer");
    let second = create_via_handler(
        &ctx_infer,
        json!({"delayMinutes": 5, "prompt": "Second", "title": "Second"}),
    )
    .await
    .expect("second delay create");
    let second_id = second["automationId"].as_str().unwrap().to_string();
    let before = chrono::Utc::now().timestamp_millis();
    let inferred = update_via_handler(
        &ctx_infer,
        json!({"id": second_id, "title": "Every 10 minutes", "cron": "*/10 * * * *"}),
    )
    .await
    .expect("update to minute cron");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&inferred);
    let rule = assert_rule_schema(inferred.get("scheduleRule").expect("inferred rule"));
    assert_eq!(rule["unit"], json!("minute"));
    assert_eq!(rule["interval"], json!(10));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert_eq!(
        inferred["nextRunAt"].as_i64(),
        Some(expected_minute_next(anchor, 10))
    );
    assert_eq!(inferred["cronExpr"], json!("*/10 * * * *"));

    // Plain cron record: title-only update preserves cron/nextRunAt and adds no rule.
    let ctx_plain = fx.ctx_with_port(&fx.ws_a, "sess_h3_plain");
    let plain = create_via_handler(
        &ctx_plain,
        json!({"cron": "0 9 * * *", "prompt": "Plain", "title": "Plain"}),
    )
    .await
    .expect("plain create");
    let plain_id = plain["automationId"].as_str().unwrap().to_string();
    let plain_next = plain["nextRunAt"].as_i64().expect("next");
    let renamed = update_via_handler(
        &ctx_plain,
        json!({"id": plain_id, "title": "Plain renamed"}),
    )
    .await
    .expect("title-only update");
    assert_protocol_shape(&renamed);
    assert_eq!(renamed["title"], json!("Plain renamed"));
    assert_eq!(renamed["cronExpr"], json!("0 9 * * *"));
    assert!(renamed.get("scheduleRule").is_none());
    assert_eq!(renamed["nextRunAt"].as_i64(), Some(plain_next));

    // Carrier-created record: title-only update preserves the rule anchor and nextRunAt.
    let ctx_keep = fx.ctx_with_port(&fx.ws_a, "sess_h3_keep");
    let keep = create_via_handler(
        &ctx_keep,
        json!({
            "cron": "0 9 * * *",
            "intervalUnit": "daily",
            "interval": 2,
            "prompt": "Keep rule",
            "title": "Keep rule"
        }),
    )
    .await
    .expect("carrier create");
    let keep_id = keep["automationId"].as_str().unwrap().to_string();
    let keep_rule = keep["scheduleRule"].clone();
    let keep_next = keep["nextRunAt"].as_i64().expect("next");
    let renamed = update_via_handler(
        &ctx_keep,
        json!({"id": keep_id, "title": "Keep rule renamed"}),
    )
    .await
    .expect("carrier title-only update");
    assert_protocol_shape(&renamed);
    // Handler projection omits unchanged fields? project_automation includes
    // scheduleRule when present in store response, so it must still be there.
    assert_eq!(renamed.get("scheduleRule"), Some(&keep_rule));
    assert_eq!(renamed["nextRunAt"].as_i64(), Some(keep_next));

    // Carrier update on an existing plain cron supplies the rule without a new cron.
    let ctx_carrier = fx.ctx_with_port(&fx.ws_a, "sess_h3_carrier");
    let before_weekly = chrono::Utc::now().timestamp_millis();
    let plain_weekly = create_via_handler(
        &ctx_carrier,
        json!({"cron": "0 9 * * 1", "prompt": "Monday", "title": "Monday"}),
    )
    .await
    .expect("plain weekly create");
    let weekly_id = plain_weekly["automationId"].as_str().unwrap().to_string();
    assert!(plain_weekly.get("scheduleRule").is_none());
    assert_eq!(
        plain_weekly["nextRunAt"].as_i64(),
        Some(expected_next_weekday(before_weekly, 0, 9, 0))
    );
    let before = chrono::Utc::now().timestamp_millis();
    let weekly_rule = update_via_handler(
        &ctx_carrier,
        json!({"id": weekly_id, "title": "Every 2 weeks", "intervalUnit": "weekly", "interval": 2}),
    )
    .await
    .expect("carrier update");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&weekly_rule);
    let rule = assert_rule_schema(weekly_rule.get("scheduleRule").expect("weekly rule"));
    assert_eq!(rule["unit"], json!("weekly"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(rule["hour"], json!(9));
    assert_eq!(rule["minute"], json!(0));
    assert_eq!(rule["weekdays"], json!([1]));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(anchor >= before && anchor <= after);
    assert_eq!(weekly_rule["cronExpr"], json!("0 9 * * 1"));
    assert_eq!(weekly_rule["recurring"], json!(true));
    assert!(weekly_rule.get("maxRuns").is_none());
    assert_eq!(
        weekly_rule["nextRunAt"].as_i64(),
        Some(expected_weekly_next(anchor, 2, 9, 0, &[1]))
    );

    // Carrier update with a new compatible cron takes its fields from that cron.
    let before = chrono::Utc::now().timestamp_millis();
    let hourly = update_via_handler(
        &ctx_carrier,
        json!({
            "id": weekly_id,
            "title": "Every 3 hours",
            "cron": "20 * * * *",
            "intervalUnit": "hourly",
            "interval": 3
        }),
    )
    .await
    .expect("carrier update with cron");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&hourly);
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

    // Persisted tree contains all five records with schema-valid rules only
    // where expected.
    let stored = store.list(&workspace).unwrap();
    assert_eq!(stored.len(), 5);
    for record in &stored {
        assert_protocol_shape(record);
    }
}

#[tokio::test]
async fn handler_validation_errors_and_direct_port_parity() {
    let fx = Fixture::new("validation");
    let ctx = fx.ctx_with_port(&fx.ws_a, "sess_validation");
    let ws = fx.workspace(&fx.ws_a);
    let store = fx.store();

    let create_cases = [
        (
            json!({"cron": "* * * * *", "prompt": "p"}),
            "`title` is required",
        ),
        (
            json!({"cron": "* * * * *", "title": "t"}),
            "`prompt` is required",
        ),
        (
            json!({"cron": "* * * * *", "prompt": "p", "title": "t", "intervalUnit": "minute"}),
            "intervalUnit and interval must be set together",
        ),
        (
            json!({"cron": "0 9 * * *", "prompt": "p", "title": "t", "intervalUnit": "minute", "interval": 20, "recurring": false}),
            "intervalUnit is a recurring carrier and requires recurring=true",
        ),
        (
            json!({"cron": "0 9 * * *", "prompt": "p", "title": "t", "intervalUnit": "minute", "interval": 20, "maxRuns": 3}),
            "intervalUnit is a recurring carrier and cannot combine with maxRuns",
        ),
        (
            json!({"delayMinutes": 8, "cron": "* * * * *", "prompt": "p", "title": "t"}),
            "a relative delay must omit cron; the host computes the schedule from its real clock",
        ),
        (
            json!({"delayMinutes": 8, "recurring": true, "prompt": "p", "title": "t"}),
            "a relative delay creates a one-shot automation and cannot use recurring=true",
        ),
        (
            json!({"delayMinutes": 8, "maxRuns": 2, "prompt": "p", "title": "t"}),
            "a relative delay runs once and cannot use maxRuns",
        ),
        (
            json!({"delayMinutes": 8, "intervalUnit": "daily", "interval": 2, "prompt": "p", "title": "t"}),
            "intervalUnit is a recurring carrier and cannot combine with a relative delayMinutes",
        ),
        (
            json!({"cron": "0 9 * * *", "prompt": "p", "title": "t", "intervalUnit": "daily", "interval": 0}),
            "`interval` must be between 1 and 200",
        ),
        (
            json!({"prompt": "p", "title": "t"}),
            "cron is required when delayMinutes is not set",
        ),
    ];
    for (input, expected) in create_cases {
        let message = handler_failure_message(handler_create_error(&ctx, input).await);
        assert_eq!(message, expected);
    }

    // One carrier receives handler validation; invalid fields fail before port.
    let error = handler_create_error(
        &ctx,
        json!({"cron": "0 9 * * *", "prompt": "p", "title": "t", "bogus": 1}),
    )
    .await;
    let message = handler_failure_message(error);
    assert!(message.contains("bogus"), "message: {message}");

    // W3-L3: handler path also rejects recurring=true + numeric maxRuns (store
    // validation surfaces as InvalidInput before any record is created).
    let recurring_error = handler_create_error(
        &ctx,
        json!({"cron": "* * * * *", "prompt": "p", "title": "t", "recurring": true, "maxRuns": 2}),
    )
    .await;
    match recurring_error {
        ToolError::Core(core) => {
            assert_eq!(core.error_type, CoreErrorType::InvalidInput);
            assert_eq!(
                core.message,
                "recurring=true cannot be combined with a numeric maxRuns"
            );
        }
        ToolError::HandlerFailure(failure) => {
            panic!(
                "expected store InvalidInput, got handler failure: {}",
                failure.message
            )
        }
    }

    // Failed handler validations never create records.
    assert!(store.list(&ws).unwrap().is_empty());

    // ── Direct port validation mirrors handler rules (InvalidInput). ──
    let port = fx.port_for(&fx.ws_a);
    let ctx = fx.context(&fx.ws_a, "sess_direct");
    let direct_cases = [
        (
            json!({"cron": "* * * * *", "prompt": "p"}),
            "`title` is required",
        ),
        (
            json!({"cron": "* * * * *", "title": "t"}),
            "`prompt` is required",
        ),
        (
            json!({"prompt": "p", "title": "t"}),
            "cron is required when delayMinutes is not set",
        ),
        (
            json!({"intervalUnit": "hourly", "interval": 2, "prompt": "p", "title": "t"}),
            "cron is required when delayMinutes is not set",
        ),
        (
            json!({"cron": "* * * * *", "delayMinutes": 5, "prompt": "p", "title": "t"}),
            "a relative delay must omit cron; the host computes the schedule from its real clock",
        ),
        (
            json!({"delayMinutes": 5, "recurring": true, "prompt": "p", "title": "t"}),
            "a relative delay creates a one-shot automation and cannot use recurring=true",
        ),
        (
            json!({"cron": "0 9 * * *", "prompt": "p", "title": "t", "intervalUnit": "hourly"}),
            "intervalUnit and interval must be set together",
        ),
        (
            json!({"cron": "0 9 * * *", "prompt": "p", "title": "t", "intervalUnit": "hourly", "interval": 2, "maxRuns": 3}),
            "intervalUnit is a recurring carrier and cannot combine with maxRuns",
        ),
        (
            json!({"cron": "* * * * *", "prompt": "p", "title": "t", "recurring": true, "maxRuns": 2}),
            "recurring=true cannot be combined with a numeric maxRuns",
        ),
        (
            json!({"cron": "0 9 * * *", "prompt": "p", "title": "t", "bogus": 1}),
            "Unexpected field `bogus`",
        ),
    ];
    for (input, expected) in direct_cases {
        let error = port.create(&input, &ctx).await.expect_err("direct reject");
        assert_eq!(
            error.error_type,
            CoreErrorType::InvalidInput,
            "input: {input}"
        );
        assert_eq!(error.message, expected);
    }
    assert!(store.list(&ws).unwrap().is_empty());

    // Direct valid carrier (with cron) succeeds and produces the shared rule.
    let direct = port
        .create(
            &json!({
                "cron": "0 9 * * *",
                "intervalUnit": "daily",
                "interval": 2,
                "prompt": "Direct carrier",
                "title": "Direct carrier"
            }),
            &ctx,
        )
        .await
        .expect("direct carrier create");
    assert_protocol_shape(&direct);
    assert_eq!(direct["scheduleRule"]["unit"], json!("daily"));
    assert_eq!(direct["scheduleRule"]["interval"], json!(2));
    let id = direct["automationId"].as_str().unwrap().to_string();

    // Update validation: handler requires id + title and rejects conflicts.
    let update_cases = [
        (json!({"id": id, "maxRuns": 2}), "`title` is required"),
        (
            json!({"id": id, "title": "t", "recurring": true, "maxRuns": 2}),
            "recurring=true cannot be combined with a numeric maxRuns",
        ),
        (
            json!({"id": id, "title": "t", "maxRuns": null}),
            "Clearing maxRuns requires recurring=true in the same update",
        ),
        (
            json!({"id": id, "title": "t", "intervalUnit": "daily"}),
            "intervalUnit and interval must be set together",
        ),
        (
            json!({"id": id, "title": "t", "intervalUnit": "daily", "interval": 2, "recurring": false}),
            "intervalUnit is a recurring carrier and cannot combine with recurring=false",
        ),
        (
            json!({"id": id, "title": "t", "intervalUnit": "daily", "interval": 2, "maxRuns": 2}),
            "intervalUnit is a recurring carrier and only allows maxRuns=null with recurring=true",
        ),
    ];
    for (input, expected) in update_cases {
        let error = update_via_handler(&ctx, input)
            .await
            .expect_err("update reject");
        let message = handler_failure_message(error);
        assert_eq!(message, expected);
    }

    // Direct port update uses the same validation and error classes.
    let port_ctx = fx.context(&fx.ws_a, "sess_direct_update");
    let update_error = port
        .update(&json!({"id": id, "cron": "0 18 * * *"}), &port_ctx)
        .await
        .expect_err("missing title");
    assert_eq!(update_error.error_type, CoreErrorType::InvalidInput);
    assert_eq!(update_error.message, "`title` is required");
    let update_error = port
        .update(&json!({"id": id}), &port_ctx)
        .await
        .expect_err("missing title empty update");
    assert_eq!(update_error.error_type, CoreErrorType::InvalidInput);
    assert_eq!(update_error.message, "`title` is required");
    let update_error = port
        .update(&json!({"id": id, "title": "t", "bogus": 1}), &port_ctx)
        .await
        .expect_err("unknown field");
    assert_eq!(update_error.error_type, CoreErrorType::InvalidInput);
    assert!(update_error.message.contains("bogus"));
    let update_error = port
        .update(
            &json!({"id": id, "title": "t", "recurring": true, "maxRuns": 2}),
            &port_ctx,
        )
        .await
        .expect_err("recurring with maxRuns");
    assert_eq!(update_error.error_type, CoreErrorType::InvalidInput);
    let update_error = port
        .update(
            &json!({"id": id, "title": "t", "intervalUnit": "daily", "interval": 2, "recurring": false}),
            &port_ctx,
        )
        .await
        .expect_err("carrier recurring false");
    assert_eq!(update_error.error_type, CoreErrorType::InvalidInput);

    // Delete input errors remain typed.
    let error = port.delete("   ", &port_ctx).await.expect_err("blank id");
    assert_eq!(error.error_type, CoreErrorType::InvalidInput);
    let error = port
        .pause_self("", &port_ctx)
        .await
        .expect_err("blank pause id");
    assert_eq!(error.error_type, CoreErrorType::InvalidInput);

    // Record is unchanged by all failed updates.
    let stored = store.list(&ws).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0]["title"], json!("Direct carrier"));
    assert_eq!(stored[0]["scheduleRule"]["interval"], json!(2));
}

#[tokio::test]
async fn bound_session_cannot_create_second_automation() {
    let fx = Fixture::new("bound-session");
    let store = fx.store();
    let ws_a = fx.workspace(&fx.ws_a);
    let ws_b = fx.workspace(&fx.ws_b);

    let ctx_a = fx.ctx_with_port(&fx.ws_a, "sess_bound");
    let first = create_via_handler(
        &ctx_a,
        json!({"cron": "0 9 * * *", "prompt": "First", "title": "First"}),
    )
    .await
    .expect("first create");
    assert_protocol_shape(&first);

    let error = handler_create_error(
        &ctx_a,
        json!({"cron": "0 18 * * *", "prompt": "Second", "title": "Second"}),
    )
    .await;
    let core = core_error(error);
    assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
    assert_eq!(core.message, BOUND_SESSION_CREATE_ERROR);
    assert_eq!(store.list(&ws_a).expect("list a").len(), 1);

    // Direct port creates in the same session are also rejected.
    let port = fx.port_for(&fx.ws_a);
    let ctx_plain = fx.context(&fx.ws_a, "sess_bound");
    let error = port
        .create(
            &json!({"cron": "0 19 * * *", "prompt": "Third", "title": "Third"}),
            &ctx_plain,
        )
        .await
        .expect_err("second direct create must be rejected");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert_eq!(error.message, BOUND_SESSION_CREATE_ERROR);
    assert_eq!(store.list(&ws_a).expect("list a after reject").len(), 1);

    // Another session in the same workspace can still create.
    let ctx_other = fx.ctx_with_port(&fx.ws_a, "sess_other");
    create_via_handler(
        &ctx_other,
        json!({"cron": "0 8 * * *", "prompt": "Other", "title": "Other"}),
    )
    .await
    .expect("different session create");
    assert_eq!(store.list(&ws_a).expect("list a two").len(), 2);

    // The same session id in another workspace is a different binding scope.
    let ctx_b = fx.ctx_with_port(&fx.ws_b, "sess_bound");
    create_via_handler(
        &ctx_b,
        json!({"cron": "0 7 * * *", "prompt": "B bound", "title": "B bound"}),
    )
    .await
    .expect("same session in workspace B");
    assert_eq!(store.list(&ws_b).expect("list b").len(), 1);
    assert_eq!(store.list(&ws_a).expect("list a final").len(), 2);

    assert!(store
        .has_task_binding(&ws_a, "sess_bound")
        .expect("bound query"));
    assert!(store
        .has_task_binding(&ws_a, "sess_other")
        .expect("bound query"));
    assert!(!store
        .has_task_binding(&ws_a, "sess_missing")
        .expect("bound query"));
    assert!(store
        .has_task_binding(&ws_b, "sess_bound")
        .expect("bound query b"));
    let empty_error = store
        .has_task_binding(&ws_a, "   ")
        .expect_err("empty targetTaskId must be rejected");
    assert_eq!(empty_error.kind(), AutomationStoreErrorKind::InvalidInput);
}

#[tokio::test]
async fn global_create_limit_and_concurrent_creates() {
    let fx = Fixture::new("limit-global");
    let store = fx.store();
    let ws_a = fx.workspace(&fx.ws_a);
    let ws_b = fx.workspace(&fx.ws_b);

    for index in 0..10 {
        store
            .create(&AutomationCreateRequest::new(
                ws_a.clone(),
                json!({
                    "prompt": format!("A {index}"),
                    "title": format!("A {index}"),
                    "cronExpr": "0 9 * * *"
                }),
            ))
            .expect("fill workspace A");
    }
    for index in 0..10 {
        store
            .create(&AutomationCreateRequest::new(
                ws_b.clone(),
                json!({
                    "prompt": format!("B {index}"),
                    "title": format!("B {index}"),
                    "cronExpr": "0 9 * * *"
                }),
            ))
            .expect("fill workspace B");
    }
    assert_eq!(store.list_all().expect("list all").len(), 20);

    let error = store
        .create(&AutomationCreateRequest::new(
            ws_a.clone(),
            json!({"prompt": "Over A", "title": "Over A", "cronExpr": "0 9 * * *"}),
        ))
        .expect_err("21st in A must hit the global limit");
    let (kind, message) = store_error(error);
    assert_eq!(kind, AutomationStoreErrorKind::LimitReached);
    assert_eq!(message, "automation limit reached (max 20)");

    let error = store
        .create(&AutomationCreateRequest::new(
            ws_b.clone(),
            json!({"prompt": "Over B", "title": "Over B", "cronExpr": "0 9 * * *"}),
        ))
        .expect_err("21st in B must hit the global limit");
    assert_eq!(error.kind(), AutomationStoreErrorKind::LimitReached);

    // Tool path maps the limit error to the stable code.
    let ctx = fx.ctx_with_port(&fx.ws_a, "sess_over_limit");
    let error = core_error(
        handler_create_error(
            &ctx,
            json!({"cron": "0 9 * * *", "prompt": "Over tool", "title": "Over tool"}),
        )
        .await,
    );
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    assert_eq!(error.code.as_deref(), Some(AUTOMATION_CREATE_LIMIT_CODE));
    assert!(error.message.contains(AUTOMATION_CREATE_LIMIT_CODE));
    assert!(error.message.contains("automation limit reached (max 20)"));
    assert_eq!(
        store.list_all().expect("list all after").len() as i64,
        AUTOMATION_CREATE_LIMIT
    );

    // Concurrent creates serialize on BEGIN IMMEDIATE and never exceed 20.
    let fx_concurrent = Fixture::new("limit-concurrent");
    let store_concurrent = fx_concurrent.store();
    let workspace_concurrent = fx_concurrent.workspace(&fx_concurrent.ws_b);
    for index in 0..18 {
        store_concurrent
            .create(&AutomationCreateRequest::new(
                workspace_concurrent.clone(),
                json!({
                    "prompt": format!("Seed {index}"),
                    "title": format!("Seed {index}"),
                    "cronExpr": "0 9 * * *"
                }),
            ))
            .expect("seed");
    }
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for index in 0..4 {
        let store = store_concurrent.clone();
        let workspace = workspace_concurrent.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            match store.create(&AutomationCreateRequest::new(
                workspace,
                json!({
                    "prompt": format!("Concurrent {index}"),
                    "title": format!("Concurrent {index}"),
                    "cronExpr": "0 9 * * *"
                }),
            )) {
                Ok(_) => "ok",
                Err(error) if error.kind() == AutomationStoreErrorKind::LimitReached => "limit",
                Err(error) => panic!(
                    "unexpected concurrent store error {:?}: {}",
                    error.kind(),
                    error.message()
                ),
            }
        }));
    }
    let mut ok_count = 0;
    let mut limit_count = 0;
    for handle in handles {
        match handle.join().expect("concurrent create thread") {
            "ok" => ok_count += 1,
            "limit" => limit_count += 1,
            other => panic!("unexpected outcome: {other}"),
        }
    }
    assert_eq!(ok_count, 2);
    assert_eq!(limit_count, 2);
    assert_eq!(
        store_concurrent.list_all().expect("list all").len() as i64,
        AUTOMATION_CREATE_LIMIT
    );
}

#[tokio::test]
async fn malformed_schedule_rule_rejected_without_mutation() {
    let fx = Fixture::new("malformed");
    let store = fx.store();
    let ws = fx.workspace(&fx.ws_a);
    let now = chrono::Utc::now().timestamp_millis();

    let base = store
        .create(&AutomationCreateRequest::new(
            ws.clone(),
            json!({"prompt": "Base", "title": "Base", "cronExpr": "0 9 * * *"}),
        ))
        .expect("create base");
    let id = base["automationId"].as_str().unwrap().to_string();

    let bad_rules = vec![
        json!({"unit": "bogus", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "day", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": 0, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": -1, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": 1201, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": i64::MAX, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": "5", "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": 1.5, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": 1, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": 1, "hour": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": 1, "hour": 0, "minute": 0}),
        json!({"unit": "daily", "interval": 1, "hour": 24, "minute": 0, "anchorAt": now}),
        json!({"unit": "daily", "interval": 1, "hour": 0, "minute": 60, "anchorAt": now}),
        json!({"unit": "daily", "interval": 1, "hour": 0, "minute": 0, "anchorAt": i64::MAX}),
        json!({"unit": "daily", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now, "extra": 1}),
        json!({"unit": "weekly", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "weekly", "interval": 1, "hour": 0, "minute": 0, "weekdays": [], "anchorAt": now}),
        json!({"unit": "weekly", "interval": 1, "hour": 0, "minute": 0, "weekdays": [7], "anchorAt": now}),
        json!({"unit": "monthly", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now}),
        json!({"unit": "monthly", "interval": 1, "hour": 0, "minute": 0, "monthDays": [32], "anchorAt": now}),
        json!({"unit": "monthly", "interval": 1, "hour": 0, "minute": 0, "monthDays": [1], "monthlyMode": "weekday", "anchorAt": now}),
        json!({"unit": "yearly", "interval": 1, "hour": 0, "minute": 0, "months": [13], "anchorAt": now}),
    ];
    let started = Instant::now();
    for rule in &bad_rules {
        let error = store
            .create(&AutomationCreateRequest::new(
                ws.clone(),
                json!({
                    "prompt": "Bad rule",
                    "title": "Bad rule",
                    "cronExpr": "0 9 * * *",
                    "scheduleRule": rule
                }),
            ))
            .expect_err("malformed rule must be rejected");
        assert_eq!(
            error.kind(),
            AutomationStoreErrorKind::InvalidInput,
            "rule: {rule}"
        );
    }
    for non_object in [json!("bad"), json!([1, 2]), json!(5)] {
        let error = store
            .create(&AutomationCreateRequest::new(
                ws.clone(),
                json!({
                    "prompt": "Bad rule",
                    "title": "Bad rule",
                    "cronExpr": "0 9 * * *",
                    "scheduleRule": non_object
                }),
            ))
            .expect_err("non-object scheduleRule must be rejected");
        assert_eq!(error.kind(), AutomationStoreErrorKind::InvalidInput);
    }
    for bad_cron in ["0 0 31 2 *", "not a cron"] {
        let error = store
            .create(&AutomationCreateRequest::new(
                ws.clone(),
                json!({"prompt": "Bad cron", "title": "Bad cron", "cronExpr": bad_cron}),
            ))
            .expect_err("invalid cron must be rejected");
        assert_eq!(error.kind(), AutomationStoreErrorKind::InvalidInput);
    }
    // Impossible-date cron and malformed rules fail fast (bounded day scan,
    // validated fields) instead of looping minute-by-minute.
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "malformed input batch took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(store.list_all().expect("list all").len(), 1);

    // Malformed updates reject without mutating the stored record.
    let bad_updates = [
        json!({"title": "X", "scheduleRule": {"unit": "daily", "interval": 200_000_000, "hour": 0, "minute": 0, "anchorAt": now}}),
        json!({"title": "X", "scheduleRule": {"unit": "monthly", "interval": 2, "hour": 0, "minute": 0, "monthDays": [31], "anchorAt": i64::MAX}}),
        json!({"title": "X", "scheduleRule": "bad"}),
        json!({"title": "X", "scheduleRule": {"unit": "minute", "interval": 5}}),
        json!({"title": "X", "cronExpr": "0 0 31 2 *"}),
        json!({"title": "X", "cronExpr": "not a cron"}),
        json!({"title": "X", "intervalUnit": "daily", "interval": 201}),
    ];
    for patch in bad_updates {
        let error = store
            .update(&AutomationUpdateRequest::new(ws.clone(), id.clone(), patch))
            .expect_err("malformed update must be rejected");
        assert_eq!(error.kind(), AutomationStoreErrorKind::InvalidInput);
    }
    let stored = store.list(&ws).expect("list after rejected updates");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0]["title"], json!("Base"));
    assert_eq!(stored[0]["cronExpr"], json!("0 9 * * *"));
    assert!(stored[0].get("scheduleRule").is_none());
    assert_eq!(stored[0]["nextRunAt"], base["nextRunAt"]);
    assert_eq!(stored[0]["updatedAt"], base["updatedAt"]);

    // Valid strict scheduleRule creation is normalized and schema-valid.
    let before = chrono::Utc::now().timestamp_millis();
    let direct = store
        .create(&AutomationCreateRequest::new(
            ws.clone(),
            json!({
                "prompt": "Strict rule",
                "title": "Strict rule",
                "cronExpr": "0 9 * * *",
                "scheduleRule": {
                    "unit": "daily",
                    "interval": 2,
                    "hour": 9,
                    "minute": 0,
                    "anchorAt": now
                }
            }),
        ))
        .expect("valid strict rule");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&direct);
    let rule = assert_rule_schema(direct.get("scheduleRule").expect("rule"));
    let anchor = rule["anchorAt"].as_i64().unwrap();
    assert!(
        anchor >= before && anchor <= after,
        "create must re-anchor to now"
    );
    assert_eq!(rule["unit"], json!("daily"));
    assert_eq!(rule["interval"], json!(2));
    assert_eq!(
        direct["nextRunAt"].as_i64(),
        Some(expected_daily_next(anchor, 2, 9, 0))
    );
}

#[tokio::test]
async fn completed_recurring_revival_and_restart_semantics() {
    let fx = Fixture::new("revive");
    let store = fx.store();
    let ws = fx.workspace(&fx.ws_a);

    // A finite automation exhausted its runs and is completed.
    let ctx = fx.ctx_with_port(&fx.ws_a, "sess_revive");
    let created = create_via_handler(
        &ctx,
        json!({
            "cron": "0 9 * * *",
            "recurring": false,
            "maxRuns": 1,
            "prompt": "Once",
            "title": "Once"
        }),
    )
    .await
    .expect("finite create");
    let id = created["automationId"].as_str().unwrap().to_string();
    assert_eq!(created["maxRuns"], json!(1));
    assert_eq!(created["recurring"], json!(false));
    let conn = rusqlite::Connection::open(&fx.db_path).expect("open sqlite");
    conn.execute(
        "UPDATE automations SET lifecycle_status = 'completed', enabled = 0, \
            next_run_at = NULL, scheduled_run_count = 1 WHERE automation_id = ?1",
        rusqlite::params![id],
    )
    .expect("force completed");

    let revived = update_via_handler(
        &ctx,
        json!({"id": id, "title": "Revived", "recurring": true}),
    )
    .await
    .expect("revive completed automation");
    assert_protocol_shape(&revived);
    assert_eq!(revived["title"], json!("Revived"));
    assert_eq!(revived["recurring"], json!(true));
    assert_eq!(revived["enabled"], json!(true));
    assert_eq!(revived["lifecycleStatus"], json!("active"));
    assert!(revived.get("maxRuns").is_none());
    let stored = store.list(&ws).expect("stored after revive");
    let record = stored
        .iter()
        .find(|record| record["automationId"] == json!(id))
        .expect("revived record");
    assert_eq!(
        record["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(
            record["updatedAt"].as_i64().unwrap(),
            9,
            0
        ))
    );
    assert_eq!(
        conn.query_row(
            "SELECT scheduled_run_count, max_runs FROM automations WHERE automation_id = ?1",
            rusqlite::params![id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .unwrap(),
        (1, None)
    );

    // endAt in the past completes the automation and clears nextRunAt;
    // clearing endAt revives it.
    let ended = store
        .update(&AutomationUpdateRequest::new(
            ws.clone(),
            id.clone(),
            json!({"title": "Revived", "endAt": 1}),
        ))
        .expect("endAt past");
    assert_eq!(ended["lifecycleStatus"], json!("completed"));
    assert_eq!(ended["enabled"], json!(false));
    assert!(ended.get("nextRunAt").is_none());
    let unended = store
        .update(&AutomationUpdateRequest::new(
            ws.clone(),
            id.clone(),
            json!({"endAt": null}),
        ))
        .expect("clear endAt");
    assert_eq!(unended["lifecycleStatus"], json!("active"));
    assert_eq!(unended["enabled"], json!(true));
    assert_eq!(
        unended["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(
            unended["updatedAt"].as_i64().unwrap(),
            9,
            0
        ))
    );

    // Failed restart resets runtime state and dispatch counters.
    let ctx_restart = fx.ctx_with_port(&fx.ws_a, "sess_restart");
    let second = create_via_handler(
        &ctx_restart,
        json!({"cron": "0 9 * * *", "prompt": "Restart me", "title": "Restart me"}),
    )
    .await
    .expect("second create");
    let second_id = second["automationId"].as_str().unwrap().to_string();
    conn.execute(
        "UPDATE automations SET lifecycle_status = 'failed', enabled = 1, running = 1, \
            claimed_at = 123, run_count = 5, scheduled_run_count = 3, dispatch_attempts = 2, \
            retry_at = 999, last_error = 'boom', dispatch_status = 'failed_to_dispatch', \
            next_run_at = NULL WHERE automation_id = ?1",
        rusqlite::params![second_id],
    )
    .expect("force failed");
    let before_restart = chrono::Utc::now().timestamp_millis();
    let after_restart = chrono::Utc::now().timestamp_millis();
    store
        .restart(&ws, &second_id)
        .expect("restart failed automation");
    let restarted = store
        .list(&ws)
        .unwrap()
        .into_iter()
        .find(|record| record["automationId"] == json!(second_id))
        .expect("restarted record");
    assert_eq!(restarted["enabled"], json!(true));
    assert_eq!(restarted["lifecycleStatus"], json!("active"));
    assert_eq!(restarted["runCount"], json!(0));
    assert_eq!(restarted["dispatchStatus"], json!("idle"));
    assert_eq!(restarted["dispatchAttempts"], json!(0));
    assert!(restarted.get("retryAt").is_none());
    assert!(restarted.get("lastError").is_none());
    let restarted_next = restarted["nextRunAt"].as_i64().expect("next after restart");
    assert!(restarted_next >= before_restart);
    assert_eq!(
        restarted_next,
        expected_next_daily_clock(restarted["updatedAt"].as_i64().unwrap(), 9, 0)
    );
    assert!(restarted_next > before_restart - 1 && restarted_next <= after_restart + 86_400_000);
    let sql_state: (i64, i64, Option<i64>) = conn
        .query_row(
            "SELECT scheduled_run_count, running, claimed_at FROM automations WHERE automation_id = ?1",
            rusqlite::params![second_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(sql_state, (0, 0, None));

    // Completed automations are terminal: restart is a no-op.
    conn.execute(
        "UPDATE automations SET lifecycle_status = 'completed', enabled = 0, \
            run_count = 7, next_run_at = NULL, running = 0, claimed_at = NULL \
         WHERE automation_id = ?1",
        rusqlite::params![second_id],
    )
    .unwrap();
    store
        .restart(&ws, &second_id)
        .expect("restart completed is a no-op");
    let completed = store
        .list(&ws)
        .unwrap()
        .into_iter()
        .find(|record| record["automationId"] == json!(second_id))
        .expect("completed record");
    assert_eq!(completed["lifecycleStatus"], json!("completed"));
    assert_eq!(completed["enabled"], json!(false));
    assert_eq!(completed["runCount"], json!(7));
    assert!(completed.get("nextRunAt").is_none());

    // Legacy paused records resume to active (existing RPC contract).
    conn.execute(
        "UPDATE automations SET lifecycle_status = 'paused', enabled = 0, next_run_at = NULL \
         WHERE automation_id = ?1",
        rusqlite::params![second_id],
    )
    .unwrap();
    store
        .restart(&ws, &second_id)
        .expect("restart paused resumes");
    let resumed = store
        .list(&ws)
        .unwrap()
        .into_iter()
        .find(|record| record["automationId"] == json!(second_id))
        .unwrap();
    assert_eq!(resumed["lifecycleStatus"], json!("active"));
    assert_eq!(resumed["enabled"], json!(true));
    assert!(resumed["nextRunAt"].as_i64().is_some());

    // Active restart is a no-op (counters stay intact).
    let before_noop = store
        .list(&ws)
        .unwrap()
        .into_iter()
        .find(|record| record["automationId"] == json!(second_id))
        .unwrap();
    store
        .restart(&ws, &second_id)
        .expect("active restart no-op");
    let after_noop = store
        .list(&ws)
        .unwrap()
        .into_iter()
        .find(|record| record["automationId"] == json!(second_id))
        .unwrap();
    assert_eq!(after_noop["runCount"], before_noop["runCount"]);
    assert_eq!(after_noop["nextRunAt"], before_noop["nextRunAt"]);

    let missing = store
        .restart(&ws, "auto_missing")
        .expect_err("restart missing");
    assert_eq!(missing.kind(), AutomationStoreErrorKind::NotFound);
    assert_eq!(missing.message(), "Automation not found: auto_missing");
}

#[tokio::test]
async fn workspace_scoped_store_ops_and_legacy_rule_enable() {
    let fx = Fixture::new("scoped");
    let store = fx.store();
    let ws_a = fx.workspace(&fx.ws_a);
    let ws_b = fx.workspace(&fx.ws_b);

    let created = store
        .create(&AutomationCreateRequest::new(
            ws_a.clone(),
            json!({
                "prompt": "Scoped task",
                "title": "Scoped task",
                "cronExpr": "0 9 * * *",
                "targetTaskId": "sess_a_bound"
            }),
        ))
        .expect("create scoped");
    let id = created["automationId"].as_str().unwrap().to_string();
    {
        let conn = rusqlite::Connection::open(&fx.db_path).unwrap();
        conn.execute(
            "INSERT INTO automation_runs (\
                run_id, automation_id, workspace_key, scheduled_at, trigger, model_selection, \
                dispatch_status, outcome, session_id, error, attempts, created_at, updated_at\
             ) VALUES ('run-a', ?1, ?2, NULL, 'manual', NULL, 'dispatched', 'succeeded', \
                'sess_run_a', NULL, 1, 10, 10)",
            rusqlite::params![id, ws_a.workspace_key],
        )
        .expect("insert run");
    }

    // Cross-workspace operations fail and leave the record/run untouched.
    let (kind, message) = store_error(
        store
            .set_enabled(&ws_b, &id, false)
            .expect_err("cross-workspace set_enabled"),
    );
    assert_eq!(kind, AutomationStoreErrorKind::NotFound);
    assert_eq!(message, format!("Automation not found: {id}"));
    let (kind, message) = store_error(
        store
            .restart(&ws_b, &id)
            .expect_err("cross-workspace restart"),
    );
    assert_eq!(kind, AutomationStoreErrorKind::NotFound);
    assert_eq!(message, format!("Automation not found: {id}"));
    let error = store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_b.clone(),
            id.clone(),
        ))
        .expect_err("cross-workspace list_runs");
    assert_eq!(error.kind(), AutomationStoreErrorKind::NotFound);
    assert_eq!(error.message(), format!("Automation not found: {id}"));
    assert!(!store
        .delete_run(&ws_b, "run-a")
        .expect("cross-workspace delete_run"));
    assert!(!store
        .delete(&AutomationDeleteRequest::in_workspace(
            ws_b.clone(),
            id.clone()
        ))
        .expect("cross-workspace delete"));
    let (kind, message) = store_error(
        store
            .update(&AutomationUpdateRequest::new(
                ws_b.clone(),
                id.clone(),
                json!({"title": "Hijack"}),
            ))
            .expect_err("cross-workspace update"),
    );
    assert_eq!(kind, AutomationStoreErrorKind::NotFound);
    assert_eq!(message, format!("Automation not found: {id}"));
    let error = store
        .begin_manual_run(&ws_b, &id, "run-cross", "sess_cross", 1_000)
        .expect_err("cross-workspace manual claim");
    assert_eq!(error.kind(), AutomationStoreErrorKind::NotFound);
    assert!(!store
        .has_task_binding(&ws_b, "sess_a_bound")
        .expect("binding in B"));
    assert!(store
        .has_task_binding(&ws_a, "sess_a_bound")
        .expect("binding in A"));
    assert!(store.list(&ws_b).unwrap().is_empty());
    assert_eq!(store.list_all().unwrap().len(), 1);

    // Unscoped legacy request shapes are rejected, never treated as global.
    let (kind, message) = store_error(
        store
            .delete(&AutomationDeleteRequest::new(id.clone()))
            .expect_err("unscoped delete"),
    );
    assert_eq!(kind, AutomationStoreErrorKind::InvalidInput);
    assert_eq!(message, "workspacePath is required");
    let (kind, message) = store_error(
        store
            .list_runs(&AutomationRunListRequest::new(id.clone()))
            .expect_err("unscoped list_runs"),
    );
    assert_eq!(kind, AutomationStoreErrorKind::InvalidInput);
    assert_eq!(message, "workspacePath is required");
    assert_eq!(store.list(&ws_a).unwrap().len(), 1);

    // Owning-workspace operations work and are scoped.
    let runs = store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_a.clone(),
            id.clone(),
        ))
        .expect("own list_runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["runId"], json!("run-a"));
    assert_eq!(runs[0]["outcome"], json!("succeeded"));
    assert_eq!(runs[0]["workspaceKey"], json!(ws_a.workspace_key));
    store.set_enabled(&ws_a, &id, false).expect("disable own");
    let disabled = store.list(&ws_a).unwrap().remove(0);
    assert_eq!(disabled["enabled"], json!(false));
    assert_eq!(disabled["lifecycleStatus"], json!("paused"));
    assert!(disabled.get("nextRunAt").is_none());
    store.set_enabled(&ws_a, &id, true).expect("enable own");
    let enabled = store.list(&ws_a).unwrap().remove(0);
    assert_eq!(enabled["enabled"], json!(true));
    assert_eq!(enabled["lifecycleStatus"], json!("active"));
    assert!(enabled["nextRunAt"].as_i64().is_some());
    store.set_enabled(&ws_a, &id, false).expect("disable again");
    store.restart(&ws_a, &id).expect("restart paused own");
    let resumed = store.list(&ws_a).unwrap().remove(0);
    assert_eq!(resumed["lifecycleStatus"], json!("active"));
    assert_eq!(resumed["enabled"], json!(true));
    assert!(resumed["nextRunAt"].as_i64().is_some());
    assert!(store.delete_run(&ws_a, "run-a").expect("delete own run"));
    assert!(!store
        .delete_run(&ws_a, "run-a")
        .expect("delete missing run"));
    assert!(store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_a.clone(),
            id.clone(),
        ))
        .unwrap()
        .is_empty());

    // Missing-record error branches.
    let missing_update = store
        .update(&AutomationUpdateRequest::new(
            ws_a.clone(),
            "auto_missing".to_string(),
            json!({"title": "x"}),
        ))
        .expect_err("update missing");
    let (kind, message) = store_error(missing_update);
    assert_eq!(kind, AutomationStoreErrorKind::NotFound);
    assert_eq!(message, "Automation not found: auto_missing");
    assert!(!store
        .delete(&AutomationDeleteRequest::in_workspace(
            ws_a.clone(),
            "auto_missing"
        ))
        .expect("delete missing"));
    assert_eq!(
        store
            .restart(&ws_a, "auto_missing")
            .expect_err("restart missing")
            .kind(),
        AutomationStoreErrorKind::NotFound
    );
    assert_eq!(
        store
            .set_enabled(&ws_a, "auto_missing", false)
            .expect_err("toggle missing")
            .kind(),
        AutomationStoreErrorKind::NotFound
    );
    assert_eq!(
        store
            .list_runs(&AutomationRunListRequest::in_workspace(
                ws_a.clone(),
                "auto_missing".to_string(),
            ))
            .expect_err("runs missing")
            .kind(),
        AutomationStoreErrorKind::NotFound
    );
    assert_eq!(
        store
            .begin_manual_run(&ws_a, "auto_missing", "run-missing", "sess", 1)
            .expect_err("claim missing")
            .kind(),
        AutomationStoreErrorKind::NotFound
    );
    assert!(store
        .pause(&AutomationPauseRequest::new(ws_b.clone(), id.clone()))
        .expect("pause other")
        .is_none());

    // Legacy short unit names still parse tolerantly when re-enabling.
    let make_legacy = |tag: &str, rule_text: &str| -> String {
        let created = store
            .create(&AutomationCreateRequest::new(
                ws_a.clone(),
                json!({
                    "prompt": tag,
                    "title": tag,
                    "cronExpr": "0 9 * * *"
                }),
            ))
            .expect("legacy base create");
        let legacy_id = created["automationId"].as_str().unwrap().to_string();
        let conn = rusqlite::Connection::open(&fx.db_path).unwrap();
        conn.execute(
            "UPDATE automations SET schedule_rule = ?2, next_run_at = NULL WHERE automation_id = ?1",
            rusqlite::params![legacy_id, rule_text],
        )
        .expect("write legacy rule");
        legacy_id
    };
    let legacy_rules = [
        ("legacy-hour", r#"{"unit":"hour","interval":2}"#),
        ("legacy-year", r#"{"unit":"year","interval":1}"#),
        (
            "legacy-day",
            r#"{"unit":"day","interval":2,"hour":9,"minute":0}"#,
        ),
    ];
    let before = chrono::Utc::now().timestamp_millis();
    for (tag, rule_text) in legacy_rules {
        let legacy_id = make_legacy(tag, rule_text);
        store
            .set_enabled(&ws_a, &legacy_id, false)
            .expect("disable legacy");
        store
            .set_enabled(&ws_a, &legacy_id, true)
            .unwrap_or_else(|error| panic!("enable legacy {tag}: {}", error.message()));
        let record = store
            .list(&ws_a)
            .unwrap()
            .into_iter()
            .find(|record| record["automationId"] == json!(legacy_id))
            .expect("legacy record");
        assert_eq!(record["enabled"], json!(true));
        assert_eq!(record["lifecycleStatus"], json!("active"));
        let next = record["nextRunAt"]
            .as_i64()
            .unwrap_or_else(|| panic!("legacy {tag} must produce a next run time"));
        assert!(next > before, "legacy {tag} nextRunAt={next}");
        assert!(
            record["scheduleRule"].is_object(),
            "legacy {tag} raw rule kept"
        );
    }

    // Unknown units are rejected instead of silently falling back to minutes.
    let unknown_id = make_legacy("legacy-unknown", r#"{"unit":"fortnight","interval":1}"#);
    store
        .set_enabled(&ws_a, &unknown_id, false)
        .expect("disable unknown legacy");
    let error = store
        .set_enabled(&ws_a, &unknown_id, true)
        .expect_err("unknown unit must fail closed");
    assert_eq!(error.kind(), AutomationStoreErrorKind::InvalidInput);
    assert!(error.message().contains("scheduleRule"));
    let unknown = store
        .list(&ws_a)
        .unwrap()
        .into_iter()
        .find(|record| record["automationId"] == json!(unknown_id))
        .expect("unknown legacy record");
    assert_eq!(unknown["enabled"], json!(false));
    assert_eq!(unknown["lifecycleStatus"], json!("paused"));
    assert!(unknown.get("nextRunAt").is_none());

    // Own-workspace delete removes definition and runs.
    let deletable = store
        .create(&AutomationCreateRequest::new(
            ws_a.clone(),
            json!({"prompt": "Delete me", "title": "Delete me", "cronExpr": "0 9 * * *"}),
        ))
        .expect("create deletable");
    let deletable_id = deletable["automationId"].as_str().unwrap().to_string();
    {
        let conn = rusqlite::Connection::open(&fx.db_path).unwrap();
        conn.execute(
            "INSERT INTO automation_runs (\
                run_id, automation_id, workspace_key, scheduled_at, trigger, model_selection, \
                dispatch_status, outcome, session_id, error, attempts, created_at, updated_at\
             ) VALUES ('run-del', ?1, ?2, NULL, 'manual', NULL, 'dispatched', 'succeeded', \
                'sess_run_del', NULL, 1, 10, 10)",
            rusqlite::params![deletable_id, ws_a.workspace_key],
        )
        .unwrap();
    }
    assert!(store
        .delete(&AutomationDeleteRequest::in_workspace(
            ws_a.clone(),
            deletable_id.clone()
        ))
        .expect("own delete"));
    assert!(!store
        .delete(&AutomationDeleteRequest::in_workspace(
            ws_a.clone(),
            deletable_id.clone()
        ))
        .expect("delete again"));
    let remaining_run: i64 = rusqlite::Connection::open(&fx.db_path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM automation_runs WHERE run_id = 'run-del'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_run, 0);
}

#[tokio::test]
async fn manual_run_single_flight_and_plan_isolation() {
    let fx = Fixture::new("manual");
    let store = fx.store();
    let ws_a = fx.workspace(&fx.ws_a);
    let ws_b = fx.workspace(&fx.ws_b);

    let created = store
        .create(&AutomationCreateRequest::new(
            ws_a.clone(),
            json!({
                "prompt": "Manual task",
                "title": "Manual task",
                "cronExpr": "0 9 * * *",
                "targetTaskId": "sess_bound_manual",
                "modelSelection": {"providerId": "prov-1", "modelId": "model-1"}
            }),
        ))
        .expect("create manual automation");
    let id = created["automationId"].as_str().unwrap().to_string();
    let original_next = created["nextRunAt"].as_i64().expect("nextRunAt");
    let now = 1_700_000_000_000i64;

    // Two concurrent manual claims: exactly one wins the running lock.
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for run_id in ["run_manual_1", "run_manual_2"] {
        let store = store.clone();
        let workspace = ws_a.clone();
        let barrier = Arc::clone(&barrier);
        let id = id.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let claimed = store
                .begin_manual_run(&workspace, &id, run_id, "sess_fresh", now)
                .expect("claim result");
            (run_id, claimed)
        }));
    }
    let mut winner: Option<(String, Json)> = None;
    let mut duplicate_count = 0;
    for handle in handles {
        let (run_id, claimed) = handle.join().expect("claim thread");
        match claimed {
            Some(automation) => {
                assert!(winner.is_none(), "more than one claim succeeded");
                winner = Some((run_id.to_string(), automation));
            }
            None => duplicate_count += 1,
        }
    }
    assert_eq!(duplicate_count, 1);
    let (winner_run_id, claimed) = winner.expect("exactly one claim must win");

    assert_eq!(claimed["runCount"], json!(1));
    assert_eq!(claimed["lastRunAt"], json!(now));
    assert_eq!(claimed["nextRunAt"].as_i64(), Some(original_next));
    assert_eq!(claimed["lifecycleStatus"], json!("active"));
    assert_eq!(claimed["enabled"], json!(true));
    assert_eq!(claimed["dispatchStatus"], json!("idle"));
    assert_eq!(claimed["dispatchAttempts"], json!(0));
    assert!(claimed.get("lastError").is_none());

    let conn = rusqlite::Connection::open(&fx.db_path).expect("open sqlite");
    let sql_state: (i64, Option<i64>, Option<i64>, i64, i64) = conn
        .query_row(
            "SELECT running, claimed_at, next_run_at, scheduled_run_count, run_count \
             FROM automations WHERE automation_id = ?1",
            rusqlite::params![id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(sql_state, (1, Some(now), Some(original_next), 0, 1));

    let runs = store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_a.clone(),
            id.clone(),
        ))
        .expect("list runs after claim");
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run["runId"], json!(winner_run_id));
    assert_eq!(run["automationId"], json!(id));
    assert_eq!(run["workspaceKey"], json!(ws_a.workspace_key));
    assert_eq!(run["scheduledAt"], json!(now));
    assert_eq!(run["trigger"], json!("manual"));
    assert_eq!(run["dispatchStatus"], json!("dispatched"));
    assert_eq!(run["outcome"], json!("running"));
    assert_eq!(run["sessionId"], json!("sess_bound_manual"));
    assert_eq!(run["attempts"], json!(1));
    assert_eq!(
        run["modelSelection"],
        json!({"providerId": "prov-1", "modelId": "model-1"})
    );

    // A second claim while running returns None (duplicate).
    assert!(store
        .begin_manual_run(&ws_a, &id, "run_dup", "sess_fresh", now + 1_000)
        .expect("duplicate claim")
        .is_none());
    assert_eq!(
        store
            .list_runs(&AutomationRunListRequest::in_workspace(
                ws_a.clone(),
                id.clone()
            ))
            .unwrap()
            .len(),
        1
    );

    // Settling as failed updates the run and releases only the running lock.
    store
        .finish_manual_run(
            &ws_a,
            &id,
            &winner_run_id,
            "sess_bound_manual",
            "failed",
            Some("boom"),
        )
        .expect("finish failed");
    let runs = store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_a.clone(),
            id.clone(),
        ))
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["outcome"], json!("failed"));
    assert_eq!(runs[0]["error"], json!("boom"));
    assert_eq!(runs[0]["sessionId"], json!("sess_bound_manual"));
    let after_finish = store.list(&ws_a).unwrap().remove(0);
    assert_eq!(after_finish["nextRunAt"].as_i64(), Some(original_next));
    assert_eq!(after_finish["lifecycleStatus"], json!("active"));
    assert_eq!(after_finish["enabled"], json!(true));
    assert_eq!(after_finish["runCount"], json!(1));
    assert_eq!(after_finish["lastRunAt"], json!(now));
    assert!(after_finish.get("lastError").is_none());
    assert_eq!(after_finish["dispatchStatus"], json!("idle"));
    let sql_state: (i64, Option<i64>, Option<i64>, i64) = conn
        .query_row(
            "SELECT running, claimed_at, next_run_at, scheduled_run_count \
             FROM automations WHERE automation_id = ?1",
            rusqlite::params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(sql_state, (0, None, Some(original_next), 0));

    // A stale claim (older than 10 minutes) is reclaimed and then settled.
    let stale_at = now - 11 * 60_000;
    conn.execute(
        "UPDATE automations SET running = 1, claimed_at = ?2 WHERE automation_id = ?1",
        rusqlite::params![id, stale_at],
    )
    .unwrap();
    let stale_claim = store
        .begin_manual_run(&ws_a, &id, "run_stale", "sess_fresh", now)
        .expect("stale reclaim")
        .expect("stale claim must be reclaimed");
    assert_eq!(stale_claim["runCount"], json!(2));
    assert_eq!(stale_claim["nextRunAt"].as_i64(), Some(original_next));
    store
        .finish_manual_run(
            &ws_a,
            &id,
            "run_stale",
            "sess_bound_manual",
            "succeeded",
            None,
        )
        .expect("finish stale success");
    let stale_run = store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_a.clone(),
            id.clone(),
        ))
        .unwrap()
        .into_iter()
        .find(|run| run["runId"] == json!("run_stale"))
        .expect("stale run row");
    assert_eq!(stale_run["outcome"], json!("succeeded"));
    assert!(stale_run.get("error").is_none());

    // Cross-workspace finish never touches the owning workspace rows.
    store
        .begin_manual_run(&ws_a, &id, "run_x", "sess_fresh", now + 5_000)
        .expect("claim for cross finish")
        .expect("free claim");
    store
        .finish_manual_run(
            &ws_b,
            &id,
            "run_x",
            "sess_other",
            "failed",
            Some("wrong workspace"),
        )
        .expect("cross finish is a no-op");
    let cross_run = store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_a.clone(),
            id.clone(),
        ))
        .unwrap()
        .into_iter()
        .find(|run| run["runId"] == json!("run_x"))
        .expect("run_x");
    assert_eq!(cross_run["outcome"], json!("running"));
    assert_eq!(cross_run["sessionId"], json!("sess_bound_manual"));
    let still_running: (i64, i64) = conn
        .query_row(
            "SELECT running, run_count FROM automations WHERE automation_id = ?1",
            rusqlite::params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(still_running, (1, 3));
    store
        .finish_manual_run(&ws_a, &id, "run_x", "sess_bound_manual", "succeeded", None)
        .expect("finish on owner");
    let error = store
        .begin_manual_run(&ws_b, &id, "run_b", "sess_b", now + 6_000)
        .expect_err("cross-workspace claim");
    assert_eq!(error.kind(), AutomationStoreErrorKind::NotFound);

    // Automations without targetTaskId use the caller-provided fresh session.
    let unbound = store
        .create(&AutomationCreateRequest::new(
            ws_a.clone(),
            json!({"prompt": "Fresh session", "title": "Fresh session", "cronExpr": "0 9 * * *"}),
        ))
        .expect("create unbound");
    let unbound_id = unbound["automationId"].as_str().unwrap().to_string();
    store
        .begin_manual_run(&ws_a, &unbound_id, "run_fresh", "sess_fresh_1", now + 7_000)
        .expect("fresh claim")
        .expect("fresh automation claim");
    let fresh_run = store
        .list_runs(&AutomationRunListRequest::in_workspace(
            ws_a.clone(),
            unbound_id.clone(),
        ))
        .unwrap()
        .remove(0);
    assert_eq!(fresh_run["sessionId"], json!("sess_fresh_1"));
    assert_eq!(fresh_run["outcome"], json!("running"));
    store
        .finish_manual_run(
            &ws_a,
            &unbound_id,
            "run_fresh",
            "sess_fresh_1",
            "succeeded",
            None,
        )
        .expect("finish fresh");
}

#[tokio::test]
async fn port_pause_self_requires_automation_runtime_identity() {
    let fx = Fixture::new("pause-self");
    let ctx = fx.ctx_with_port(&fx.ws_a, "sess_pause");
    let created = create_via_handler(
        &ctx,
        json!({"cron": "*/5 * * * *", "prompt": "Check", "title": "Check"}),
    )
    .await
    .expect("create");
    let id = created["automationId"].as_str().unwrap().to_string();
    let port_a = fx.port_for(&fx.ws_a);
    let plain_ctx = fx.context(&fx.ws_a, "sess_probe");

    // No runtime automation identity -> PermissionDenied.
    let error = port_a
        .pause_self(&id, &plain_ctx)
        .await
        .expect_err("plain turn must not pause");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert!(error
        .message
        .contains("only available while running a scheduled automation"));

    // Wrong automation identity -> PermissionDenied.
    let error = port_a
        .pause_self(
            &id,
            &fx.context(&fx.ws_a, "sess_probe")
                .with_automation_id("auto_other"),
        )
        .await
        .expect_err("other automation id must not pause");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);

    // Matching id with automation_turn=false -> PermissionDenied.
    let mut manual = fx.context(&fx.ws_a, "sess_probe");
    manual.automation_id = Some(id.clone());
    manual.automation_turn = false;
    let error = port_a
        .pause_self(&id, &manual)
        .await
        .expect_err("automation_turn=false must not pause");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);

    // Unbound port fails closed even with matching runtime identity.
    let owner_ctx = fx
        .context(&fx.ws_a, "sess_probe")
        .with_automation_id(id.clone());
    let unbound = fx.port();
    let error = unbound
        .pause_self(&id, &owner_ctx)
        .await
        .expect_err("unbound pause must fail closed");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert!(error.message.contains("not bound to a workspace"));

    // Matching identity in a different workspace -> None (conditional no-op).
    let port_b = fx.port_for(&fx.ws_b);
    let other_ws_ctx = fx
        .context(&fx.ws_b, "sess_probe_b")
        .with_automation_id(id.clone());
    assert!(port_b
        .pause_self(&id, &other_ws_ctx)
        .await
        .expect("cross-workspace pause is a no-op")
        .is_none());

    // Handler path pauses exactly once when the runtime identity matches.
    let automation_ctx = ctx
        .clone_for_call("call_pause", witcode_tools::CancelToken::new())
        .with_automation_id(id.clone());
    let paused_output = CronPauseSelfHandler
        .handle(json!({}), &automation_ctx)
        .await
        .expect("CronPauseSelf");
    assert_eq!(paused_output["paused"], json!(true));
    assert_eq!(paused_output["id"], json!(id));
    assert!(port_a
        .pause_self(&id, &owner_ctx)
        .await
        .expect("pause again")
        .is_none());

    // Mutation tools are rejected inside an automation turn at the port layer.
    let error = port_a
        .create(
            &json!({"cron": "* * * * *", "prompt": "p", "title": "t"}),
            &owner_ctx,
        )
        .await
        .expect_err("automation turn must not create");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert!(error.message.contains("CronCreate is not allowed"));
    let error = core_error(
        CronCreateHandler
            .handle(
                json!({"cron": "* * * * *", "prompt": "p", "title": "t"}),
                &automation_ctx,
            )
            .await
            .expect_err("handler must reject automation turn create"),
    );
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert!(error.message.contains("CronCreate is not allowed"));
}

#[tokio::test]
async fn store_update_explicit_rule_anchor_clear_and_end_at() {
    let fx = Fixture::new("rule-update");
    let store = fx.store();
    let ws = fx.workspace(&fx.ws_a);
    let supplied_anchor = 1_700_000_000_000i64;

    let before = chrono::Utc::now().timestamp_millis();
    let created = store
        .create(&AutomationCreateRequest::new(
            ws.clone(),
            json!({
                "prompt": "Rule",
                "title": "Rule",
                "cronExpr": "0 9 * * *",
                "scheduleRule": {
                    "unit": "daily",
                    "interval": 2,
                    "hour": 9,
                    "minute": 0,
                    "anchorAt": supplied_anchor
                }
            }),
        ))
        .expect("create strict rule");
    let after = chrono::Utc::now().timestamp_millis();
    assert_protocol_shape(&created);
    let id = created["automationId"].as_str().unwrap().to_string();
    let original_anchor = created["scheduleRule"]["anchorAt"].as_i64().unwrap();
    assert!(original_anchor >= before && original_anchor <= after);
    let original_next = created["nextRunAt"].as_i64().unwrap();
    assert_eq!(original_next, expected_daily_next(original_anchor, 2, 9, 0));

    // Updating with the same rule definition keeps the original anchorAt.
    let preserved = store
        .update(&AutomationUpdateRequest::new(
            ws.clone(),
            id.clone(),
            json!({
                "title": "Rule",
                "scheduleRule": {
                    "unit": "daily",
                    "interval": 2,
                    "hour": 9,
                    "minute": 0,
                    "anchorAt": supplied_anchor
                }
            }),
        ))
        .expect("same rule update");
    assert_protocol_shape(&preserved);
    assert_eq!(
        preserved["scheduleRule"]["anchorAt"].as_i64(),
        Some(original_anchor)
    );
    assert_eq!(preserved["nextRunAt"].as_i64(), Some(original_next));

    // A changed rule definition re-anchors to now.
    let before = chrono::Utc::now().timestamp_millis();
    let changed = store
        .update(&AutomationUpdateRequest::new(
            ws.clone(),
            id.clone(),
            json!({
                "title": "Rule",
                "scheduleRule": {
                    "unit": "daily",
                    "interval": 3,
                    "hour": 9,
                    "minute": 0,
                    "anchorAt": supplied_anchor
                }
            }),
        ))
        .expect("changed rule update");
    let after = chrono::Utc::now().timestamp_millis();
    let new_anchor = changed["scheduleRule"]["anchorAt"].as_i64().unwrap();
    assert!(
        new_anchor >= before && new_anchor <= after,
        "new anchor should be now: {new_anchor}"
    );
    assert_eq!(changed["scheduleRule"]["interval"], json!(3));
    assert_eq!(
        changed["nextRunAt"].as_i64(),
        Some(expected_daily_next(new_anchor, 3, 9, 0))
    );

    // `scheduleRule: null` clears the rule and recomputes from cronExpr.
    let cleared = store
        .update(&AutomationUpdateRequest::new(
            ws.clone(),
            id.clone(),
            json!({"scheduleRule": null}),
        ))
        .expect("clear rule");
    assert_protocol_shape(&cleared);
    assert!(cleared.get("scheduleRule").is_none());
    assert_eq!(
        cleared["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(
            cleared["updatedAt"].as_i64().unwrap(),
            9,
            0
        ))
    );

    // endAt in the past completes and disables; clearing endAt revives.
    let ended = store
        .update(&AutomationUpdateRequest::new(
            ws.clone(),
            id.clone(),
            json!({"endAt": 1}),
        ))
        .expect("endAt past");
    assert_eq!(ended["lifecycleStatus"], json!("completed"));
    assert_eq!(ended["enabled"], json!(false));
    assert!(ended.get("nextRunAt").is_none());
    let revived = store
        .update(&AutomationUpdateRequest::new(
            ws.clone(),
            id.clone(),
            json!({"endAt": null}),
        ))
        .expect("clear endAt");
    assert_eq!(revived["lifecycleStatus"], json!("active"));
    assert_eq!(revived["enabled"], json!(true));
    assert_eq!(
        revived["nextRunAt"].as_i64(),
        Some(expected_next_daily_clock(
            revived["updatedAt"].as_i64().unwrap(),
            9,
            0
        ))
    );
}

#[tokio::test]
async fn handler_delay_300_rule_roundtrips_and_carrier_bound_is_200() {
    let fx = Fixture::new("delay-roundtrip");
    let store = fx.store();
    let workspace = fx.workspace(&fx.ws_a);
    let ctx = fx.ctx_with_port(&fx.ws_a, "sess_delay_300");
    let created = create_via_handler(
        &ctx,
        json!({"delayMinutes": 300, "prompt": "Five hours", "title": "In 5h"}),
    )
    .await
    .expect("delay 300 create through handler");
    assert_protocol_shape(&created);
    let id = created["automationId"].as_str().unwrap().to_string();
    let rule = assert_rule_schema(created.get("scheduleRule").expect("delay rule"));
    assert_eq!(rule["unit"], json!("minute"));
    assert_eq!(rule["interval"], json!(300));
    let anchor = rule["anchorAt"].as_i64().expect("anchorAt");
    let next = created["nextRunAt"].as_i64().expect("nextRunAt");
    assert_eq!(next, expected_minute_next(anchor, 300));

    // Re-submitting the persisted scheduleRule on update must not hit the old
    // carrier bound (200) and must preserve the stored anchor/next run.
    let updated = store
        .update(&AutomationUpdateRequest::new(
            workspace.clone(),
            id.clone(),
            json!({
                "title": "Roundtrip 5h",
                "scheduleRule": created["scheduleRule"].clone()
            }),
        ))
        .expect("stored delay rule must round-trip through update");
    assert_eq!(updated["title"], json!("Roundtrip 5h"));
    assert_eq!(updated["scheduleRule"]["unit"], json!("minute"));
    assert_eq!(updated["scheduleRule"]["interval"], json!(300));
    assert_eq!(updated["scheduleRule"]["anchorAt"], json!(anchor));
    assert_eq!(updated["nextRunAt"], json!(next));

    // Carrier boundary remains 1..=200.
    let port = fx.port_for(&fx.ws_a);
    let direct_ctx = fx.context(&fx.ws_a, "sess_carrier_bound");
    let at_bound = port
        .create(
            &json!({
                "cron": "20 * * * *",
                "intervalUnit": "hourly",
                "interval": 200,
                "prompt": "Every 200 hours",
                "title": "200h"
            }),
            &direct_ctx,
        )
        .await
        .expect("carrier interval 200 is valid");
    assert_eq!(at_bound["scheduleRule"]["unit"], json!("hourly"));
    assert_eq!(at_bound["scheduleRule"]["interval"], json!(200));

    let over_bound = port
        .create(
            &json!({
                "cron": "20 * * * *",
                "intervalUnit": "hourly",
                "interval": 201,
                "prompt": "Too many hours",
                "title": "201h"
            }),
            &direct_ctx,
        )
        .await
        .expect_err("carrier interval 201 must be rejected");
    assert_eq!(over_bound.error_type, CoreErrorType::InvalidInput);
    assert_eq!(over_bound.message, "`interval` must be between 1 and 200");
}
