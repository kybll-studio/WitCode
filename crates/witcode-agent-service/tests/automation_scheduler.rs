//! G12 scheduler state machine tests using a controllable clock and fake
//! `AutomationTurnRunner` (single-step `tick`, no background loop).

use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as Json};
use tempfile::TempDir;
use tokio::sync::Notify;

use witcode_agent_service::{
    compute_retry_at, AutomationClaimOwner, AutomationCreateRequest, AutomationPauseRequest,
    AutomationScheduler, AutomationStore, AutomationTickReport, AutomationTurnExecution,
    AutomationTurnOutcome, AutomationTurnRunner, AutomationUpdateRequest, AutomationWorkspace,
    SqliteAutomationStore,
};

fn real_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct TestClock(Arc<AtomicI64>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(AtomicI64::new(0)))
    }

    fn set(&self, now: i64) {
        self.0.store(now, Ordering::SeqCst);
    }

    fn as_fn(&self) -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let inner = Arc::clone(&self.0);
        Arc::new(move || inner.load(Ordering::SeqCst))
    }
}

struct FakeRunner {
    calls: Mutex<Vec<AutomationTurnExecution>>,
    outcomes: Mutex<VecDeque<AutomationTurnOutcome>>,
    block_next: AtomicBool,
    started: Notify,
    release: Notify,
}

impl FakeRunner {
    fn new(outcomes: Vec<Result<(), String>>) -> Arc<Self> {
        Self::new_outcomes(
            outcomes
                .into_iter()
                .map(|outcome| match outcome {
                    Ok(()) => AutomationTurnOutcome::Succeeded,
                    Err(message) => AutomationTurnOutcome::Failed(message),
                })
                .collect(),
        )
    }

    fn new_outcomes(outcomes: Vec<AutomationTurnOutcome>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(outcomes.into()),
            block_next: AtomicBool::new(false),
            started: Notify::new(),
            release: Notify::new(),
        })
    }

    fn calls(&self) -> Vec<AutomationTurnExecution> {
        self.calls.lock().unwrap().clone()
    }

    fn block_next(&self) {
        self.block_next.store(true, Ordering::SeqCst);
    }
}

impl AutomationTurnRunner for FakeRunner {
    fn run_turn<'a>(
        &'a self,
        execution: AutomationTurnExecution,
    ) -> Pin<Box<dyn Future<Output = AutomationTurnOutcome> + Send + 'a>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(execution);
            if self.block_next.swap(false, Ordering::SeqCst) {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(AutomationTurnOutcome::Succeeded)
        })
    }
}

struct Fixture {
    dir: TempDir,
    db_path: std::path::PathBuf,
    store: SqliteAutomationStore,
    workspace: AutomationWorkspace,
    workspace_path: String,
    identity: &'static str,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("witcode-scheduler-{tag}-"))
            .tempdir()
            .expect("tempdir");
        let ws_path = dir.path().join("workspace");
        let workspace_path = ws_path.to_string_lossy().to_string();
        let identity = "remote-ws-identity";
        let workspace =
            AutomationWorkspace::new(workspace_path.clone(), Some(identity.to_string())).unwrap();
        let db_path = dir.path().join("data").join("tasks-index.sqlite");
        let store = SqliteAutomationStore::new(&db_path);
        Self {
            dir,
            db_path,
            store,
            workspace,
            workspace_path,
            identity,
        }
    }

    fn scheduler(&self, runner: Arc<FakeRunner>, clock: &TestClock) -> Arc<AutomationScheduler> {
        let store: Arc<dyn AutomationStore> = Arc::new(self.store.clone());
        Arc::new(AutomationScheduler::new(store, runner).with_clock(clock.as_fn()))
    }

    fn create(&self, params: Json) -> Json {
        self.store
            .create(&AutomationCreateRequest::new(
                self.workspace.clone(),
                params,
            ))
            .expect("create automation")
    }

    fn record(&self, automation_id: &str) -> Json {
        self.store
            .list(&self.workspace)
            .expect("list automations")
            .into_iter()
            .find(|record| record["automationId"] == json!(automation_id))
            .unwrap_or_else(|| panic!("automation {automation_id} missing"))
    }

    fn record_any(&self, automation_id: &str) -> Json {
        self.store
            .list_all()
            .expect("list all automations")
            .into_iter()
            .find(|record| record["automationId"] == json!(automation_id))
            .unwrap_or_else(|| panic!("automation {automation_id} missing"))
    }

    fn runs(&self, automation_id: &str) -> Vec<Json> {
        self.store
            .list_runs(
                &witcode_agent_service::AutomationRunListRequest::in_workspace(
                    self.workspace.clone(),
                    automation_id,
                ),
            )
            .expect("list runs")
    }
}

fn next_run_at(record: &Json) -> i64 {
    record
        .get("nextRunAt")
        .and_then(Json::as_i64)
        .unwrap_or_else(|| panic!("record missing nextRunAt: {record}"))
}

fn retry_at(record: &Json) -> Option<i64> {
    record.get("retryAt").and_then(Json::as_i64)
}

fn automation_id_of(record: &Json) -> String {
    record["automationId"]
        .as_str()
        .expect("automationId")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_due_is_not_claimed_and_due_active_automation_runs_once() {
    let fixture = Fixture::new("due");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let created = fixture.create(json!({
        "prompt": "run scheduled",
        "cronExpr": "* * * * *",
        "mode": "plan",
        "modelSelection": {"providerId": "prov", "modelId": "mod"}
    }));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);

    clock.set(scheduled - 1);
    let before_due = scheduler.tick(scheduled - 1).await;
    assert_eq!(before_due, AutomationTickReport::default());
    assert!(runner.calls().is_empty(), "not due => no turn");
    assert_eq!(fixture.runs(&automation_id).len(), 0);

    clock.set(scheduled);
    let report = scheduler.tick(scheduled).await;
    assert_eq!(
        report,
        AutomationTickReport {
            claimed: 1,
            succeeded: 1,
            failed: 0
        }
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    let execution = &calls[0];
    assert_eq!(execution.automation_id, automation_id);
    assert_eq!(execution.session_id, execution.request.session_id);
    assert!(
        execution.session_id.starts_with("sess_"),
        "fresh session id expected, got {}",
        execution.session_id
    );
    assert_eq!(
        execution.request.workspace_path,
        std::path::PathBuf::from(&fixture.workspace_path)
    );
    assert_eq!(
        execution.request.workspace_identity.as_deref(),
        Some(fixture.identity)
    );
    assert_eq!(execution.request.input, "run scheduled");
    assert_eq!(execution.request.mode.as_str(), "plan");
    assert_eq!(
        execution.request.automation_id.as_deref(),
        Some(automation_id.as_str())
    );
    assert!(
        execution.request.automation_turn,
        "automation turns must set automation_turn=true"
    );
    let model = execution
        .request
        .model
        .as_ref()
        .expect("model selection mapped");
    assert_eq!(model.provider_id, "prov");
    assert_eq!(model.model_id, "mod");

    let record = fixture.record(&automation_id);
    assert_eq!(record["lifecycleStatus"], json!("active"));
    assert_eq!(record["enabled"], json!(true));
    assert_eq!(record["runCount"], json!(1));
    assert_eq!(record["lastRunAt"], json!(scheduled));
    assert_eq!(record["dispatchStatus"], json!("dispatched"));
    assert_eq!(record["dispatchAttempts"], json!(0));
    assert!(retry_at(&record).is_none());
    assert!(record.get("lastError").is_none());
    let next = next_run_at(&record);
    assert!(
        next > scheduled,
        "nextRunAt {next} must advance past {scheduled}"
    );

    let runs = fixture.runs(&automation_id);
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run["runId"], json!(format!("{automation_id}:{scheduled}")));
    assert_eq!(run["trigger"], json!("schedule"));
    assert_eq!(run["dispatchStatus"], json!("dispatched"));
    assert_eq!(run["outcome"], json!("succeeded"));
    assert_eq!(run["attempts"], json!(1));
    assert_eq!(run["sessionId"], json!(execution.session_id));

    // The same tick instant must not re-claim a rescheduled automation.
    let again = scheduler.tick(scheduled).await;
    assert_eq!(again, AutomationTickReport::default());
    assert_eq!(runner.calls().len(), 1);

    drop(fixture.dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_tick_is_single_flight_while_turn_is_running() {
    let fixture = Fixture::new("single-flight");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![]);
    runner.block_next();
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let created = fixture.create(json!({"prompt": "long run", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    clock.set(scheduled);

    let first_scheduler = Arc::clone(&scheduler);
    let first_tick = tokio::spawn(async move { first_scheduler.tick(scheduled).await });
    tokio::time::timeout(Duration::from_secs(5), runner.started.notified())
        .await
        .expect("first runner call started");

    // While the first claim is running, a second tick claims nothing.
    let second = scheduler.tick(scheduled).await;
    assert_eq!(second, AutomationTickReport::default());

    // A manual run also observes the single-flight lock.
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let manual = store
        .begin_manual_run(
            &fixture.workspace,
            &automation_id,
            "manual-while-running",
            "sess_manual",
            scheduled,
        )
        .expect("manual claim query");
    assert!(
        manual.is_none(),
        "manual run must be rejected while a scheduled claim holds running=1"
    );

    // Another direct store claim also sees running=1 (existing row not claimed).
    let direct = store.claim_due(scheduled).expect("direct claim");
    assert!(
        direct.is_empty(),
        "conditional running 0->1 blocks re-claim"
    );

    runner.release.notify_one();
    let report = tokio::time::timeout(Duration::from_secs(5), first_tick)
        .await
        .expect("first tick completes")
        .expect("first tick task");
    assert_eq!(
        report,
        AutomationTickReport {
            claimed: 1,
            succeeded: 1,
            failed: 0
        }
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 1, "single claim => single turn");
    let record = fixture.record(&automation_id);
    assert_eq!(record["runCount"], json!(1));
    assert_eq!(record["lifecycleStatus"], json!("active"));
    assert_eq!(record["dispatchStatus"], json!("dispatched"));
    let runs = fixture.runs(&automation_id);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["attempts"], json!(1));
    assert_eq!(runs[0]["sessionId"], json!(calls[0].session_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_failure_backs_off_and_retry_reuses_run_id_and_session() {
    let fixture = Fixture::new("retry");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![Err("provider down".to_string()), Ok(())]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let created = fixture.create(json!({"prompt": "retry me", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    clock.set(scheduled);

    let first = scheduler.tick(scheduled).await;
    assert_eq!(
        first,
        AutomationTickReport {
            claimed: 1,
            succeeded: 0,
            failed: 1
        }
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    let first_session = calls[0].session_id.clone();

    let expected_retry = compute_retry_at(scheduled, 1);
    assert_eq!(expected_retry, scheduled + 30_000);
    let failed_record = fixture.record(&automation_id);
    assert_eq!(failed_record["dispatchStatus"], json!("failed_to_dispatch"));
    assert_eq!(failed_record["dispatchAttempts"], json!(1));
    assert_eq!(retry_at(&failed_record), Some(expected_retry));
    assert_eq!(failed_record["lastError"], json!("provider down"));
    assert_eq!(failed_record["lifecycleStatus"], json!("active"));
    assert_eq!(failed_record["enabled"], json!(true));
    assert_eq!(failed_record["runCount"], json!(0));
    assert_eq!(
        next_run_at(&failed_record),
        scheduled,
        "next_run_at stays stable across retries so the runId is reused"
    );
    let failed_run = &fixture.runs(&automation_id)[0];
    assert_eq!(
        failed_run["runId"],
        json!(format!("{automation_id}:{scheduled}"))
    );
    assert_eq!(failed_run["dispatchStatus"], json!("failed_to_dispatch"));
    assert_eq!(failed_run["outcome"], json!("failed"));
    assert_eq!(failed_run["error"], json!("provider down"));
    assert_eq!(failed_run["attempts"], json!(1));
    assert_eq!(failed_run["sessionId"], json!(first_session));

    // One ms before retryAt must NOT bypass backoff via the past next_run_at.
    clock.set(expected_retry - 1);
    let early = scheduler.tick(expected_retry - 1).await;
    assert_eq!(early, AutomationTickReport::default());
    assert_eq!(runner.calls().len(), 1);

    clock.set(expected_retry);
    let second = scheduler.tick(expected_retry).await;
    assert_eq!(
        second,
        AutomationTickReport {
            claimed: 1,
            succeeded: 1,
            failed: 0
        }
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1].session_id, first_session,
        "retry must reuse the same session"
    );
    assert_eq!(
        calls[1].request.automation_id,
        calls[0].request.automation_id
    );
    assert!(calls[1].request.automation_turn);

    let record = fixture.record(&automation_id);
    assert_eq!(record["dispatchStatus"], json!("dispatched"));
    assert_eq!(record["dispatchAttempts"], json!(0));
    assert!(retry_at(&record).is_none());
    assert!(record.get("lastError").is_none());
    assert_eq!(record["runCount"], json!(1));
    assert_eq!(record["lastRunAt"], json!(expected_retry));
    assert!(next_run_at(&record) > expected_retry);

    let runs = fixture.runs(&automation_id);
    assert_eq!(runs.len(), 1, "retry updates the same run row");
    let run = &runs[0];
    assert_eq!(run["runId"], json!(format!("{automation_id}:{scheduled}")));
    assert_eq!(run["attempts"], json!(2));
    assert_eq!(run["dispatchStatus"], json!("dispatched"));
    assert_eq!(run["outcome"], json!("succeeded"));
    assert!(run.get("error").is_none());
    assert_eq!(run["sessionId"], json!(first_session));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bound_target_task_session_is_used_for_scheduled_and_retry_attempts() {
    let fixture = Fixture::new("bound-session");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![Err("boom".to_string()), Ok(())]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let created = fixture.create(json!({
        "prompt": "bound prompt",
        "cronExpr": "* * * * *",
        "targetTaskId": "sess-bound-1"
    }));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    clock.set(scheduled);

    let first = scheduler.tick(scheduled).await;
    assert_eq!(first.claimed, 1);
    assert_eq!(first.failed, 1);
    let record = fixture.record(&automation_id);
    let retry = retry_at(&record).expect("retryAt");
    clock.set(retry);
    let second = scheduler.tick(retry).await;
    assert_eq!(second.claimed, 1);
    assert_eq!(second.succeeded, 1);

    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].session_id, "sess-bound-1");
    assert_eq!(calls[1].session_id, "sess-bound-1");
    assert_eq!(calls[0].request.session_id, "sess-bound-1");
    assert_eq!(calls[1].request.session_id, "sess-bound-1");
    let runs = fixture.runs(&automation_id);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["sessionId"], json!("sess-bound-1"));
    assert_eq!(runs[0]["attempts"], json!(2));
    assert_eq!(runs[0]["outcome"], json!("succeeded"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recurring_automation_skips_round_after_max_attempts_then_resumes_next_schedule() {
    let fixture = Fixture::new("max-attempts-recurring");
    let clock = TestClock::new();
    let mut outcomes: Vec<Result<(), String>> = (0..5)
        .map(|index| Err(format!("failure-{index}")))
        .collect();
    outcomes.push(Ok(()));
    let runner = FakeRunner::new(outcomes);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let created = fixture.create(json!({"prompt": "recurring", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    let mut now = scheduled;
    for attempt in 1..=4i64 {
        clock.set(now);
        let report = scheduler.tick(now).await;
        assert_eq!(
            report,
            AutomationTickReport {
                claimed: 1,
                succeeded: 0,
                failed: 1
            }
        );
        let record = fixture.record(&automation_id);
        assert_eq!(record["dispatchAttempts"], json!(attempt));
        assert_eq!(record["dispatchStatus"], json!("failed_to_dispatch"));
        let expected_retry = compute_retry_at(now, attempt);
        assert_eq!(retry_at(&record), Some(expected_retry));
        assert_eq!(record["lifecycleStatus"], json!("active"));
        assert_eq!(record["enabled"], json!(true));
        assert_eq!(next_run_at(&record), scheduled);
        let early = scheduler.tick(expected_retry - 1).await;
        assert_eq!(early.claimed, 0, "backoff must not be bypassed");
        now = expected_retry;
    }
    // 5th transient failure hits DISPATCH_MAX_ATTEMPTS.
    clock.set(now);
    let fifth = scheduler.tick(now).await;
    assert_eq!(
        fifth,
        AutomationTickReport {
            claimed: 1,
            succeeded: 0,
            failed: 1
        }
    );
    let skipped = fixture.record(&automation_id);
    assert_eq!(skipped["dispatchStatus"], json!("idle"));
    assert_eq!(skipped["dispatchAttempts"], json!(0));
    assert!(retry_at(&skipped).is_none());
    assert_eq!(skipped["lifecycleStatus"], json!("active"));
    assert_eq!(skipped["enabled"], json!(true));
    assert_eq!(skipped["lastError"], json!("failure-4"));
    assert_eq!(skipped["runCount"], json!(0));
    let next_scheduled = next_run_at(&skipped);
    assert!(
        next_scheduled > now,
        "round skipped to the next normal schedule: {next_scheduled} <= {now}"
    );

    let calls = runner.calls();
    assert_eq!(calls.len(), 5);
    assert!(
        calls
            .iter()
            .all(|call| call.session_id == calls[0].session_id),
        "all retry attempts reuse one session"
    );
    let runs = fixture.runs(&automation_id);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0]["runId"],
        json!(format!("{automation_id}:{scheduled}"))
    );
    assert_eq!(runs[0]["attempts"], json!(5));
    assert_eq!(runs[0]["outcome"], json!("failed"));
    assert_eq!(runs[0]["error"], json!("failure-4"));

    // The next scheduled cycle claims a fresh run row and succeeds.
    clock.set(next_scheduled);
    let resumed = scheduler.tick(next_scheduled).await;
    assert_eq!(
        resumed,
        AutomationTickReport {
            claimed: 1,
            succeeded: 1,
            failed: 0
        }
    );
    let record = fixture.record(&automation_id);
    assert_eq!(record["lifecycleStatus"], json!("active"));
    assert_eq!(record["runCount"], json!(1));
    let runs = fixture.runs(&automation_id);
    assert_eq!(runs.len(), 2);
    let fresh = runs
        .iter()
        .find(|run| run["runId"] == json!(format!("{automation_id}:{next_scheduled}")))
        .unwrap_or_else(|| panic!("missing next cycle run: {runs:?}"));
    assert_eq!(fresh["attempts"], json!(1));
    assert_eq!(fresh["dispatchStatus"], json!("dispatched"));
    assert_eq!(fresh["outcome"], json!("succeeded"));
    assert_eq!(runner.calls().len(), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finite_automation_becomes_failed_terminal_after_max_attempts() {
    let fixture = Fixture::new("max-attempts-finite");
    let clock = TestClock::new();
    let runner = FakeRunner::new(
        (0..5)
            .map(|index| Err(format!("finite-failure-{index}")))
            .collect(),
    );
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let created = fixture.create(json!({
        "prompt": "one shot",
        "cronExpr": "* * * * *",
        "recurring": false
    }));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    let mut now = scheduled;
    for attempt in 1..=5i64 {
        clock.set(now);
        let report = scheduler.tick(now).await;
        assert_eq!(
            report,
            AutomationTickReport {
                claimed: 1,
                succeeded: 0,
                failed: 1
            }
        );
        let record = fixture.record(&automation_id);
        if attempt < 5 {
            let expected_retry = compute_retry_at(now, attempt);
            assert_eq!(retry_at(&record), Some(expected_retry));
            now = expected_retry;
        }
    }
    let failed = fixture.record(&automation_id);
    assert_eq!(failed["lifecycleStatus"], json!("failed"));
    assert_eq!(failed["enabled"], json!(false));
    assert_eq!(failed["dispatchStatus"], json!("failed_to_dispatch"));
    assert_eq!(failed["dispatchAttempts"], json!(0));
    assert!(failed.get("nextRunAt").is_none());
    assert!(failed.get("retryAt").is_none());
    assert_eq!(failed["lastError"], json!("finite-failure-4"));

    // A failed terminal automation is never claimed again.
    let later = scheduler.tick(now + 86_400_000).await;
    assert_eq!(later, AutomationTickReport::default());
    assert_eq!(runner.calls().len(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_one_shot_can_be_revived_by_update_and_runs_again() {
    let fixture = Fixture::new("completed-revive");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let created = fixture.create(json!({
        "prompt": "annual once",
        "cronExpr": "0 0 1 1 *",
        "recurring": false
    }));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    clock.set(scheduled);
    let first = scheduler.tick(scheduled).await;
    assert_eq!(
        first,
        AutomationTickReport {
            claimed: 1,
            succeeded: 1,
            failed: 0
        }
    );
    let completed = fixture.record(&automation_id);
    assert_eq!(completed["lifecycleStatus"], json!("completed"));
    assert_eq!(completed["enabled"], json!(false));
    assert!(completed.get("nextRunAt").is_none());
    assert_eq!(completed["runCount"], json!(1));

    // Completed is terminal for the scheduler.
    let idle = scheduler.tick(scheduled + 86_400_000).await;
    assert_eq!(idle, AutomationTickReport::default());
    assert_eq!(runner.calls().len(), 1);

    // Revive by editing the schedule + switching to recurring.
    let revived = fixture
        .store
        .update(&AutomationUpdateRequest::new(
            fixture.workspace.clone(),
            automation_id.clone(),
            json!({"cronExpr": "0 1 1 1 *", "recurring": true}),
        ))
        .expect("revive automation");
    assert_eq!(revived["lifecycleStatus"], json!("active"));
    assert_eq!(revived["enabled"], json!(true));
    let revived_next = next_run_at(&revived);
    assert_ne!(revived_next, scheduled);

    clock.set(revived_next);
    let second = scheduler.tick(revived_next).await;
    assert_eq!(
        second,
        AutomationTickReport {
            claimed: 1,
            succeeded: 1,
            failed: 0
        }
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].automation_id, automation_id);
    let record = fixture.record(&automation_id);
    assert_eq!(record["runCount"], json!(2));
    assert_eq!(record["lifecycleStatus"], json!("active"));
    assert_eq!(record["enabled"], json!(true));
    let runs = fixture.runs(&automation_id);
    assert_eq!(runs.len(), 2, "revived cycle creates its own run row");
    let revived_run = runs
        .iter()
        .find(|run| run["runId"] == json!(format!("{automation_id}:{revived_next}")))
        .unwrap_or_else(|| panic!("missing revived run row: {runs:?}"));
    assert_eq!(revived_run["outcome"], json!("succeeded"));
    assert_eq!(revived_run["attempts"], json!(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_and_paused_automations_are_not_claimed() {
    let fixture = Fixture::new("expired-paused");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);

    let end_at = real_now_ms() + 3_600_000;
    let expiring = fixture.create(json!({
        "prompt": "expires",
        "cronExpr": "* * * * *",
        "endAt": end_at
    }));
    let expiring_id = automation_id_of(&expiring);
    let expiring_scheduled = next_run_at(&expiring);
    assert!(expiring_scheduled < end_at, "endAt must be after first run");

    let paused = fixture.create(json!({
        "prompt": "paused",
        "cronExpr": "* * * * *"
    }));
    let paused_id = automation_id_of(&paused);
    let paused_scheduled = next_run_at(&paused);
    let paused_result = fixture
        .store
        .pause(&AutomationPauseRequest::new(
            fixture.workspace.clone(),
            paused_id.clone(),
        ))
        .expect("pause automation");
    assert!(paused_result.is_some());

    let now = expiring_scheduled.max(paused_scheduled) + 3_600_001;
    assert!(now > end_at);
    clock.set(now);
    let report = scheduler.tick(now).await;
    assert_eq!(report, AutomationTickReport::default());
    assert!(runner.calls().is_empty());

    let expired_record = fixture.record(&expiring_id);
    assert_eq!(expired_record["lifecycleStatus"], json!("completed"));
    assert_eq!(expired_record["enabled"], json!(false));
    assert!(expired_record.get("nextRunAt").is_none());

    let paused_record = fixture.record(&paused_id);
    assert_eq!(paused_record["lifecycleStatus"], json!("paused"));
    assert_eq!(paused_record["enabled"], json!(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_running_turn_refreshes_claim_heartbeat() {
    let fixture = Fixture::new("heartbeat");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![]);
    runner.block_next();
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let runner_port: Arc<dyn AutomationTurnRunner> = runner.clone();
    let scheduler = Arc::new(
        AutomationScheduler::new(store, runner_port)
            .with_clock(clock.as_fn())
            .with_heartbeat_interval(Duration::from_millis(10)),
    );

    let created = fixture.create(json!({"prompt": "slow", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    clock.set(scheduled);

    let tick_scheduler = Arc::clone(&scheduler);
    let tick = tokio::spawn(async move { tick_scheduler.tick(scheduled).await });
    tokio::time::timeout(Duration::from_secs(5), runner.started.notified())
        .await
        .expect("runner started");
    let claimed_before = claimed_at_from_db(&fixture.db_path, &automation_id);
    assert_eq!(claimed_before, Some(scheduled));

    // Advance the injected clock: the heartbeat must persist the new
    // timestamp while the turn is still in flight.
    let heart_beat_at = scheduled + 777;
    clock.set(heart_beat_at);
    let mut refreshed = None;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if claimed_at_from_db(&fixture.db_path, &automation_id) == Some(heart_beat_at) {
            refreshed = Some(heart_beat_at);
            break;
        }
    }
    assert_eq!(
        refreshed,
        Some(heart_beat_at),
        "heartbeat must refresh claimed_at with the scheduler clock"
    );

    runner.release.notify_one();
    let report = tokio::time::timeout(Duration::from_secs(5), tick)
        .await
        .expect("tick completes")
        .expect("tick task");
    assert_eq!(report.claimed, 1);
    assert_eq!(report.succeeded, 1);
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        None,
        "settlement releases the claim"
    );
}

fn claimed_at_from_db(db_path: &Path, automation_id: &str) -> Option<i64> {
    let connection = rusqlite::Connection::open(db_path).expect("open tasks index db");
    connection
        .query_row(
            "SELECT claimed_at FROM automations WHERE automation_id = ?1",
            [automation_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .expect("query claimed_at")
}

fn running_from_db(db_path: &Path, automation_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(db_path).expect("open tasks index db");
    connection
        .query_row(
            "SELECT running FROM automations WHERE automation_id = ?1",
            [automation_id],
            |row| row.get::<_, i64>(0),
        )
        .expect("query running")
}

fn execute_sql(db_path: &Path, sql: &str, automation_id: &str) {
    let connection = rusqlite::Connection::open(db_path).expect("open tasks index db");
    connection
        .execute(sql, rusqlite::params![automation_id])
        .expect("execute sql");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_and_failed_turn_outcomes_do_not_settle_as_success() {
    let fixture = Fixture::new("turn-outcomes");
    let clock = TestClock::new();
    let runner = FakeRunner::new_outcomes(vec![
        AutomationTurnOutcome::Cancelled("user stopped".into()),
        AutomationTurnOutcome::Failed("automation turn failed: error_max_turns".into()),
        AutomationTurnOutcome::Failed("automation turn failed: error_max_budget".into()),
        AutomationTurnOutcome::Failed("automation turn failed: error_max_tool_calls".into()),
    ]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);
    let created = fixture.create(json!({"prompt": "outcomes", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);

    // Cancelled: run outcome `stopped`, transient retry scheduled, schedule not advanced.
    clock.set(scheduled);
    let cancelled = scheduler.tick(scheduled).await;
    assert_eq!(
        cancelled,
        AutomationTickReport {
            claimed: 1,
            succeeded: 0,
            failed: 1
        }
    );
    let record = fixture.record(&automation_id);
    assert_eq!(record["lifecycleStatus"], json!("active"));
    assert_eq!(record["dispatchStatus"], json!("failed_to_dispatch"));
    assert_eq!(record["dispatchAttempts"], json!(1));
    assert_eq!(record["lastError"], json!("user stopped"));
    assert_eq!(next_run_at(&record), scheduled);
    let retry_one = retry_at(&record).expect("cancelled should retry");
    assert_eq!(retry_one, compute_retry_at(scheduled, 1));
    let run = fixture.runs(&automation_id).remove(0);
    assert_eq!(run["outcome"], json!("stopped"));
    assert_eq!(run["error"], json!("user stopped"));
    assert_eq!(run["attempts"], json!(1));
    assert_eq!(record["runCount"], json!(0));

    // Each ErrorMax* failure backs off and stays failed (never `succeeded`).
    let mut now = retry_one;
    for (index, message) in [
        "automation turn failed: error_max_turns",
        "automation turn failed: error_max_budget",
        "automation turn failed: error_max_tool_calls",
    ]
    .into_iter()
    .enumerate()
    {
        let attempt_number = index as i64 + 2;
        clock.set(now);
        let report = scheduler.tick(now).await;
        assert_eq!(
            report,
            AutomationTickReport {
                claimed: 1,
                succeeded: 0,
                failed: 1
            },
            "attempt {attempt_number}"
        );
        let record = fixture.record(&automation_id);
        assert_eq!(record["dispatchStatus"], json!("failed_to_dispatch"));
        assert_eq!(record["dispatchAttempts"], json!(attempt_number));
        assert_eq!(record["lastError"], json!(message));
        assert_eq!(next_run_at(&record), scheduled);
        let run = fixture.runs(&automation_id).remove(0);
        assert_eq!(run["outcome"], json!("failed"));
        assert_eq!(run["error"], json!(message));
        assert_eq!(record["runCount"], json!(0));
        let expected_retry = compute_retry_at(now, attempt_number);
        assert_eq!(retry_at(&record), Some(expected_retry));
        now = expected_retry;
    }
    // No success was recorded anywhere.
    assert_eq!(fixture.record(&automation_id)["runCount"], json!(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_runtime_releases_claim_without_consuming_attempt() {
    let fixture = Fixture::new("unavailable");
    let clock = TestClock::new();
    let runner = FakeRunner::new_outcomes(vec![
        AutomationTurnOutcome::Unavailable("witcode agent service is no longer available".into()),
        AutomationTurnOutcome::Succeeded,
    ]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);
    let created = fixture.create(json!({"prompt": "shutdown", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    clock.set(scheduled);

    let first = scheduler.tick(scheduled).await;
    assert_eq!(first.claimed, 1);
    assert_eq!(first.failed, 1);
    let record = fixture.record(&automation_id);
    assert_eq!(record["dispatchStatus"], json!("idle"));
    assert_eq!(record["dispatchAttempts"], json!(0));
    assert!(retry_at(&record).is_none());
    assert_eq!(next_run_at(&record), scheduled);
    assert_eq!(record["lifecycleStatus"], json!("active"));
    assert_eq!(record["enabled"], json!(true));
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 0);
    assert_eq!(claimed_at_from_db(&fixture.db_path, &automation_id), None);
    let pending_run = fixture.runs(&automation_id).remove(0);
    assert_eq!(pending_run["dispatchStatus"], json!("claimed"));
    assert!(pending_run.get("outcome").is_none());
    assert!(pending_run.get("error").is_none());
    assert_eq!(pending_run["attempts"], json!(1));

    // The released round is claimable again immediately and reuses the run row.
    let second = scheduler.tick(scheduled).await;
    assert_eq!(
        second,
        AutomationTickReport {
            claimed: 1,
            succeeded: 1,
            failed: 0
        }
    );
    let record = fixture.record(&automation_id);
    assert_eq!(record["dispatchStatus"], json!("dispatched"));
    assert_eq!(record["runCount"], json!(1));
    assert!(next_run_at(&record) > scheduled);
    let run = fixture.runs(&automation_id).remove(0);
    assert_eq!(run["outcome"], json!("succeeded"));
    assert_eq!(run["attempts"], json!(2));
    assert_eq!(runner.calls().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_reclaim_invalidates_old_attempt_settlement_and_heartbeat() {
    let fixture = Fixture::new("stale-ownership");
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let created = fixture.create(json!({"prompt": "long", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);

    let first_claims = store.claim_due(scheduled).expect("first claim");
    assert_eq!(first_claims.len(), 1);
    let claim = &first_claims[0];
    let run_id = claim.run_id.clone();
    assert_eq!(claim.attempts, 1);
    let old_owner = AutomationClaimOwner::Scheduled {
        run_id: run_id.clone(),
        attempt: 1,
    };
    assert!(store
        .touch_claim(
            &fixture.workspace,
            &automation_id,
            &old_owner,
            scheduled + 500
        )
        .expect("old heartbeat"));
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        Some(scheduled + 500)
    );

    // 10+ minutes later the claim is stale; reclaim settles attempt 1 and
    // schedules a backoff retry.
    let stale_now = scheduled + 500 + 10 * 60_000 + 1;
    let stale_claims = store.claim_due(stale_now).expect("stale sweep");
    assert!(stale_claims.is_empty());
    let after_reclaim = fixture.record(&automation_id);
    assert_eq!(after_reclaim["dispatchStatus"], json!("failed_to_dispatch"));
    assert_eq!(after_reclaim["dispatchAttempts"], json!(1));
    assert_eq!(
        after_reclaim["lastError"],
        json!("automation claim expired before settlement")
    );
    let retry = retry_at(&after_reclaim).expect("retry after stale reclaim");
    assert_eq!(retry, stale_now + 30_000);
    assert_eq!(next_run_at(&after_reclaim), scheduled);
    let stale_run = fixture.runs(&automation_id).remove(0);
    assert_eq!(stale_run["outcome"], json!("failed"));
    assert_eq!(
        stale_run["error"],
        json!("automation claim expired before settlement")
    );

    // Retry claim increments the shared run row to attempt 2.
    let second_claims = store.claim_due(retry).expect("retry claim");
    assert_eq!(second_claims.len(), 1);
    assert_eq!(second_claims[0].run_id, run_id);
    assert_eq!(second_claims[0].attempts, 2);
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 1);
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        Some(retry)
    );
    let active_run = fixture.runs(&automation_id).remove(0);
    assert_eq!(active_run["attempts"], json!(2));
    assert_eq!(active_run["dispatchStatus"], json!("claimed"));
    assert!(active_run.get("outcome").is_none());

    // Old attempt's heartbeat must not extend the new claim.
    assert!(!store
        .touch_claim(&fixture.workspace, &automation_id, &old_owner, retry + 123)
        .expect("stale heartbeat"));
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        Some(retry)
    );

    // Old attempt's late success/failure settlements are ignored entirely.
    store
        .finish_scheduled_run(
            &fixture.workspace,
            &automation_id,
            &run_id,
            &claim.session_id,
            1,
            retry + 200,
        )
        .expect("stale finish ignored");
    store
        .fail_scheduled_run(
            &fixture.workspace,
            &automation_id,
            &run_id,
            &claim.session_id,
            Some("late failure"),
            false,
            1,
            retry + 300,
        )
        .expect("stale fail ignored");
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 1);
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        Some(retry)
    );
    let still_claimed = fixture.record(&automation_id);
    assert_eq!(still_claimed["dispatchStatus"], json!("claimed"));
    assert_eq!(still_claimed["dispatchAttempts"], json!(1));
    assert_eq!(
        still_claimed["lastError"],
        json!("automation claim expired before settlement")
    );
    assert_eq!(still_claimed["runCount"], json!(0));
    assert_eq!(next_run_at(&still_claimed), scheduled);
    let still_active_run = fixture.runs(&automation_id).remove(0);
    assert_eq!(still_active_run["attempts"], json!(2));
    assert_eq!(still_active_run["dispatchStatus"], json!("claimed"));
    assert!(still_active_run.get("outcome").is_none());

    // The current owner (attempt 2) settles normally.
    store
        .finish_scheduled_run(
            &fixture.workspace,
            &automation_id,
            &run_id,
            &claim.session_id,
            2,
            retry + 500,
        )
        .expect("current finish");
    let settled = fixture.record(&automation_id);
    assert_eq!(settled["dispatchStatus"], json!("dispatched"));
    assert_eq!(settled["dispatchAttempts"], json!(0));
    assert!(retry_at(&settled).is_none());
    assert!(settled.get("lastError").is_none());
    assert_eq!(settled["runCount"], json!(1));
    assert!(next_run_at(&settled) > retry);
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 0);
    let finished_run = fixture.runs(&automation_id).remove(0);
    assert_eq!(finished_run["outcome"], json!("succeeded"));
    assert_eq!(finished_run["attempts"], json!(2));
    assert!(finished_run.get("error").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_manual_reclaim_ignores_old_settlement_and_heartbeat() {
    let fixture = Fixture::new("manual-stale-ownership");
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let created = fixture.create(json!({"prompt": "manual", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let now = real_now_ms();

    let _ = store
        .begin_manual_run(
            &fixture.workspace,
            &automation_id,
            "manual-a",
            "sess-a",
            now,
        )
        .expect("claim a")
        .expect("manual a claimed");
    let owner_a = AutomationClaimOwner::Manual {
        run_id: "manual-a".into(),
    };
    assert!(store
        .touch_claim(&fixture.workspace, &automation_id, &owner_a, now + 100)
        .expect("heartbeat a"));

    // 11 minutes later the stale manual claim is reclaimed by manual run B.
    let later = now + 11 * 60_000;
    let _ = store
        .begin_manual_run(
            &fixture.workspace,
            &automation_id,
            "manual-b",
            "sess-b",
            later,
        )
        .expect("claim b")
        .expect("manual b claimed after stale reclaim");
    let runs = fixture.runs(&automation_id);
    let run_a = runs
        .iter()
        .find(|run| run["runId"] == json!("manual-a"))
        .expect("run a");
    assert_eq!(run_a["outcome"], json!("failed"));
    assert_eq!(
        run_a["error"],
        json!("automation claim expired before manual run")
    );
    let run_b = runs
        .iter()
        .find(|run| run["runId"] == json!("manual-b"))
        .expect("run b");
    assert_eq!(run_b["outcome"], json!("running"));

    // Old manual heartbeat/settlement cannot touch B's lock or run row.
    assert!(!store
        .touch_claim(&fixture.workspace, &automation_id, &owner_a, later + 50)
        .expect("stale heartbeat a"));
    store
        .finish_manual_run(
            &fixture.workspace,
            &automation_id,
            "manual-a",
            "sess-a",
            "succeeded",
            None,
        )
        .expect("stale finish a");
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 1);
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        Some(later)
    );
    let runs = fixture.runs(&automation_id);
    assert_eq!(
        runs.iter()
            .find(|run| run["runId"] == json!("manual-b"))
            .expect("run b")["outcome"],
        json!("running")
    );
    assert_eq!(
        runs.iter()
            .find(|run| run["runId"] == json!("manual-a"))
            .expect("run a")["outcome"],
        json!("failed")
    );

    // B settles and releases the lock.
    let owner_b = AutomationClaimOwner::Manual {
        run_id: "manual-b".into(),
    };
    assert!(store
        .touch_claim(&fixture.workspace, &automation_id, &owner_b, later + 100)
        .expect("heartbeat b"));
    store
        .finish_manual_run(
            &fixture.workspace,
            &automation_id,
            "manual-b",
            "sess-b",
            "failed",
            Some("b failed"),
        )
        .expect("finish b");
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 0);
    let finished_b = fixture
        .runs(&automation_id)
        .into_iter()
        .find(|run| run["runId"] == json!("manual-b"))
        .expect("run b");
    assert_eq!(finished_b["outcome"], json!("failed"));
    assert_eq!(finished_b["error"], json!("b failed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_at_sweep_preserves_in_flight_lock_until_settlement() {
    let fixture = Fixture::new("end-at-in-flight");
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let created = fixture.create(json!({"prompt": "cross end", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    let end_at = scheduled + 1_000;
    let updated = fixture
        .store
        .update(&AutomationUpdateRequest::new(
            fixture.workspace.clone(),
            automation_id.clone(),
            json!({"endAt": end_at}),
        ))
        .expect("set endAt");
    assert_eq!(next_run_at(&updated), scheduled);

    let claims = store.claim_due(scheduled).expect("claim");
    assert_eq!(claims.len(), 1);
    let claim = &claims[0];

    // The turn is still running past endAt: sweep completes the plan but must
    // keep the `running` lock so no manual/scheduled run can overlap.
    let after_end = end_at + 1;
    assert!(store.claim_due(after_end).expect("end sweep").is_empty());
    let expired = fixture.record(&automation_id);
    assert_eq!(expired["lifecycleStatus"], json!("completed"));
    assert_eq!(expired["enabled"], json!(false));
    assert!(expired.get("nextRunAt").is_none());
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 1);
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        Some(scheduled)
    );
    let manual = store
        .begin_manual_run(
            &fixture.workspace,
            &automation_id,
            "manual-while-expired-running",
            "sess_manual",
            after_end + 10,
        )
        .expect("manual query");
    assert!(
        manual.is_none(),
        "in-flight turn past endAt must still block manual runs"
    );
    assert!(store
        .claim_due(after_end + 20)
        .expect("second sweep")
        .is_empty());

    // Settlement of the in-flight attempt completes cleanly.
    store
        .finish_scheduled_run(
            &fixture.workspace,
            &automation_id,
            &claim.run_id,
            &claim.session_id,
            claim.attempts,
            after_end + 100,
        )
        .expect("finish after endAt");
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 0);
    assert_eq!(claimed_at_from_db(&fixture.db_path, &automation_id), None);
    let settled = fixture.record(&automation_id);
    assert_eq!(settled["lifecycleStatus"], json!("completed"));
    assert_eq!(settled["enabled"], json!(false));
    assert!(settled.get("nextRunAt").is_none());
    assert!(retry_at(&settled).is_none());
    assert_eq!(settled["runCount"], json!(1));
    let run = fixture.runs(&automation_id).remove(0);
    assert_eq!(run["outcome"], json!("succeeded"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_and_reenable_reset_retry_backoff_and_failed_attempts() {
    let fixture = Fixture::new("pause-retry-reset");
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let created = fixture.create(json!({"prompt": "retry reset", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    // Force a controlled past schedule (store methods use wall-clock `now_ms`).
    execute_sql(
        &fixture.db_path,
        "UPDATE automations SET next_run_at = 1000000 WHERE automation_id = ?1",
        &automation_id,
    );

    let claims = store.claim_due(1_000_000).expect("claim");
    assert_eq!(claims.len(), 1);
    let claim = &claims[0];
    store
        .fail_scheduled_run(
            &fixture.workspace,
            &automation_id,
            &claim.run_id,
            &claim.session_id,
            Some("boom"),
            false,
            claim.attempts,
            1_000_000,
        )
        .expect("transient failure");
    let failed = fixture.record(&automation_id);
    assert_eq!(failed["dispatchAttempts"], json!(1));
    let old_retry = retry_at(&failed).expect("retry");
    assert_eq!(old_retry, 1_030_000);

    // Pause clears the old backoff / failure counter.
    let paused = store
        .pause(&AutomationPauseRequest::new(
            fixture.workspace.clone(),
            automation_id.clone(),
        ))
        .expect("pause")
        .expect("paused record");
    assert_eq!(paused["lifecycleStatus"], json!("paused"));
    assert_eq!(paused["enabled"], json!(false));
    assert_eq!(paused["dispatchStatus"], json!("idle"));
    assert_eq!(paused["dispatchAttempts"], json!(0));
    assert!(retry_at(&paused).is_none());

    // Re-enabling starts a fresh cycle anchored at wall-clock now.
    store
        .set_enabled(&fixture.workspace, &automation_id, true)
        .expect("re-enable");
    let enabled = fixture.record(&automation_id);
    assert_eq!(enabled["lifecycleStatus"], json!("active"));
    assert_eq!(enabled["enabled"], json!(true));
    assert_eq!(enabled["dispatchStatus"], json!("idle"));
    assert_eq!(enabled["dispatchAttempts"], json!(0));
    assert!(retry_at(&enabled).is_none());
    let new_next = next_run_at(&enabled);
    assert!(new_next > old_retry, "new plan {new_next} must be future");

    // The old retry timestamp must not trigger early via stale retry_at.
    assert!(store
        .claim_due(old_retry)
        .expect("old retry tick")
        .is_empty());

    // First failure of the new cycle starts again at attempt 1.
    let claims = store.claim_due(new_next).expect("new cycle claim");
    assert_eq!(claims.len(), 1);
    let claim = &claims[0];
    store
        .fail_scheduled_run(
            &fixture.workspace,
            &automation_id,
            &claim.run_id,
            &claim.session_id,
            Some("new boom"),
            false,
            claim.attempts,
            new_next,
        )
        .expect("new failure");
    let record = fixture.record(&automation_id);
    assert_eq!(record["dispatchAttempts"], json!(1));
    assert_eq!(
        retry_at(&record),
        Some(compute_retry_at(new_next, 1)),
        "re-enabled automation must not inherit old retry/failure state"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_due_rows_are_quarantined_once_and_missing_next_is_repaired() {
    let fixture = Fixture::new("malformed-quarantine");
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());

    // 1) Invalid workspace path due row: quarantined once with lastError.
    let malformed = fixture.create(json!({"prompt": "bad workspace", "cronExpr": "* * * * *"}));
    let malformed_id = automation_id_of(&malformed);
    execute_sql(
        &fixture.db_path,
        "UPDATE automations SET workspace_path = '   ', next_run_at = 0 WHERE automation_id = ?1",
        &malformed_id,
    );
    assert!(store.claim_due(1_000).expect("claim sweep").is_empty());
    let quarantined = fixture.record(&malformed_id);
    assert_eq!(quarantined["lifecycleStatus"], json!("failed"));
    assert_eq!(quarantined["enabled"], json!(false));
    assert_eq!(quarantined["dispatchStatus"], json!("failed_to_dispatch"));
    assert!(
        quarantined["lastError"]
            .as_str()
            .is_some_and(|message| message.contains("workspace")),
        "unexpected lastError: {}",
        quarantined["lastError"]
    );
    let updated_at = quarantined["updatedAt"].clone();
    assert!(store.claim_due(2_000).expect("second sweep").is_empty());
    assert_eq!(
        fixture.record(&malformed_id)["updatedAt"],
        updated_at,
        "quarantined row must not be rewritten on every tick"
    );

    // 2) Mismatched workspaceKey due row is quarantined too.
    let mismatched = fixture.create(json!({"prompt": "bad key", "cronExpr": "* * * * *"}));
    let mismatched_id = automation_id_of(&mismatched);
    execute_sql(
        &fixture.db_path,
        "UPDATE automations SET workspace_key = 'wrong-key', next_run_at = 0 WHERE automation_id = ?1",
        &mismatched_id,
    );
    assert!(store.claim_due(3_000).expect("claim sweep").is_empty());
    let quarantined = fixture.record_any(&mismatched_id);
    assert_eq!(quarantined["lifecycleStatus"], json!("failed"));
    assert!(
        quarantined["lastError"]
            .as_str()
            .is_some_and(|message| message.contains("workspace key")),
        "unexpected lastError: {}",
        quarantined["lastError"]
    );

    // 3) Repairable A3 row (active + enabled + next_run_at NULL) gets a next run.
    let repairable = fixture.create(json!({"prompt": "missing next", "cronExpr": "0 9 * * *"}));
    let repairable_id = automation_id_of(&repairable);
    execute_sql(
        &fixture.db_path,
        "UPDATE automations SET next_run_at = NULL, retry_at = NULL, running = 0, enabled = 1, \
            lifecycle_status = 'active' WHERE automation_id = ?1",
        &repairable_id,
    );
    assert!(store.claim_due(4_000).expect("repair sweep").is_empty());
    let repaired = fixture.record(&repairable_id);
    assert_eq!(repaired["lifecycleStatus"], json!("active"));
    assert!(repaired["nextRunAt"].as_i64().is_some());

    // 4) Unrepairable A3 row (invalid cron, active + missing next) is quarantined.
    let broken = fixture.create(json!({"prompt": "broken rule", "cronExpr": "0 9 * * *"}));
    let broken_id = automation_id_of(&broken);
    execute_sql(
        &fixture.db_path,
        "UPDATE automations SET next_run_at = NULL, retry_at = NULL, running = 0, enabled = 1, \
            lifecycle_status = 'active', cron_expr = 'bad cron', schedule_rule = NULL \
         WHERE automation_id = ?1",
        &broken_id,
    );
    assert!(store.claim_due(5_000).expect("repair sweep").is_empty());
    let broken_record = fixture.record(&broken_id);
    assert_eq!(broken_record["lifecycleStatus"], json!("failed"));
    assert_eq!(broken_record["enabled"], json!(false));
    assert!(broken_record.get("nextRunAt").is_none());
    assert!(broken_record.get("lastError").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_recovery_accounts_attempts_and_bounds_repeated_crashes() {
    let fixture = Fixture::new("crash-recovery-recurring");
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let created = fixture.create(json!({"prompt": "crashy", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    let mut now = scheduled;
    for attempt in 1..=5i64 {
        let claims = store.claim_due(now).expect("claim before crash");
        assert_eq!(claims.len(), 1, "attempt {attempt} claim");
        assert_eq!(claims[0].attempts, attempt);
        assert_eq!(running_from_db(&fixture.db_path, &automation_id), 1);
        let recovered = store
            .recover_orphaned_claims(now + 500)
            .expect("recover after crash");
        assert_eq!(recovered, 1);
        assert_eq!(
            store
                .recover_orphaned_claims(now + 600)
                .expect("second recovery"),
            0
        );
        let record = fixture.record(&automation_id);
        assert_eq!(record["runCount"], json!(0));
        assert_eq!(
            record["lastError"],
            json!("automation claim recovered after restart")
        );
        let run = fixture.runs(&automation_id).remove(0);
        assert_eq!(run["outcome"], json!("failed"));
        assert_eq!(
            run["error"],
            json!("automation claim recovered after restart")
        );
        if attempt < 5 {
            assert_eq!(record["dispatchStatus"], json!("failed_to_dispatch"));
            assert_eq!(record["dispatchAttempts"], json!(attempt));
            let retry = retry_at(&record).expect("crash backoff");
            assert_eq!(retry, compute_retry_at(now + 500, attempt));
            now = retry;
        } else {
            // 5th crash sits at the dispatch attempt cap: recurring automation
            // skips the round instead of retrying forever.
            assert_eq!(record["dispatchStatus"], json!("idle"));
            assert_eq!(record["dispatchAttempts"], json!(0));
            assert!(retry_at(&record).is_none());
            assert_eq!(record["lifecycleStatus"], json!("active"));
            assert_eq!(record["enabled"], json!(true));
            assert!(next_run_at(&record) > now + 500);
        }
    }

    let finite_fixture = Fixture::new("crash-recovery-finite");
    let finite_store: Arc<dyn AutomationStore> = Arc::new(finite_fixture.store.clone());
    let finite = finite_fixture.create(json!({
        "prompt": "finite crashy",
        "cronExpr": "* * * * *",
        "recurring": false
    }));
    let finite_id = automation_id_of(&finite);
    let mut now = next_run_at(&finite);
    for attempt in 1..=5i64 {
        let claims = finite_store.claim_due(now).expect("finite claim");
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].attempts, attempt);
        assert_eq!(
            finite_store
                .recover_orphaned_claims(now + 500)
                .expect("finite recovery"),
            1
        );
        let record = finite_fixture.record(&finite_id);
        if attempt < 5 {
            now = retry_at(&record).expect("finite retry");
        } else {
            assert_eq!(record["lifecycleStatus"], json!("failed"));
            assert_eq!(record["enabled"], json!(false));
            assert_eq!(record["dispatchStatus"], json!("failed_to_dispatch"));
            assert_eq!(record["dispatchAttempts"], json!(0));
            assert!(record.get("nextRunAt").is_none());
            assert!(retry_at(&record).is_none());
        }
    }
    assert!(finite_store
        .claim_due(now + 86_400_000)
        .expect("far future")
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permanent_failure_is_terminal_and_clears_schedule_state() {
    let fixture = Fixture::new("permanent-failure");
    let store: Arc<dyn AutomationStore> = Arc::new(fixture.store.clone());
    let created = fixture.create(json!({"prompt": "permanent", "cronExpr": "* * * * *"}));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);
    let claims = store.claim_due(scheduled).expect("claim");
    assert_eq!(claims.len(), 1);
    let claim = &claims[0];
    store
        .fail_scheduled_run(
            &fixture.workspace,
            &automation_id,
            &claim.run_id,
            &claim.session_id,
            Some("permanent configuration error"),
            true,
            claim.attempts,
            scheduled + 1_000,
        )
        .expect("permanent failure");
    let record = fixture.record(&automation_id);
    assert_eq!(record["lifecycleStatus"], json!("failed"));
    assert_eq!(record["enabled"], json!(false));
    assert_eq!(record["dispatchStatus"], json!("failed_to_dispatch"));
    assert_eq!(record["dispatchAttempts"], json!(0));
    assert!(record.get("nextRunAt").is_none());
    assert!(retry_at(&record).is_none());
    assert_eq!(record["lastError"], json!("permanent configuration error"));
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 0);
    assert_eq!(claimed_at_from_db(&fixture.db_path, &automation_id), None);
    let run = fixture.runs(&automation_id).remove(0);
    assert_eq!(run["outcome"], json!("failed"));
    assert_eq!(run["error"], json!("permanent configuration error"));
    assert!(store
        .claim_due(scheduled + 86_400_000)
        .expect("far future")
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_paused_running_claim_preserves_in_flight_lock_until_settlement() {
    let fixture = Fixture::new("restart-paused-running");
    let clock = TestClock::new();
    let runner = FakeRunner::new(vec![Ok(())]);
    let scheduler = fixture.scheduler(Arc::clone(&runner), &clock);
    let created = fixture.create(json!({
        "prompt": "paused while running",
        "cronExpr": "* * * * *"
    }));
    let automation_id = automation_id_of(&created);
    let scheduled = next_run_at(&created);

    runner.block_next();
    clock.set(scheduled);
    let scheduler_task = tokio::spawn(async move { scheduler.tick(scheduled).await });
    tokio::time::timeout(Duration::from_secs(5), runner.started.notified())
        .await
        .expect("turn starts");

    let paused = fixture
        .store
        .pause(&AutomationPauseRequest::new(
            fixture.workspace.clone(),
            automation_id.clone(),
        ))
        .expect("pause query")
        .expect("running active automation is paused");
    assert_eq!(paused["lifecycleStatus"], json!("paused"));
    assert_eq!(paused["enabled"], json!(false));
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 1);
    let claimed_before = claimed_at_from_db(&fixture.db_path, &automation_id);
    assert_eq!(claimed_before, Some(scheduled));

    // W3-L5: restarting a paused automation with an in-flight turn is a no-op
    // and must not clear the running lock or let a second turn overlap.
    fixture
        .store
        .restart(&fixture.workspace, &automation_id)
        .expect("restart paused");
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 1);
    assert_eq!(
        claimed_at_from_db(&fixture.db_path, &automation_id),
        claimed_before
    );
    let after_restart = fixture.record(&automation_id);
    assert_eq!(after_restart["lifecycleStatus"], json!("paused"));
    assert_eq!(after_restart["enabled"], json!(false));

    runner.release.notify_one();
    let report = tokio::time::timeout(Duration::from_secs(5), scheduler_task)
        .await
        .expect("tick completes")
        .expect("scheduler task join");
    assert_eq!(report.succeeded, 1);
    assert_eq!(running_from_db(&fixture.db_path, &automation_id), 0);
    assert_eq!(claimed_at_from_db(&fixture.db_path, &automation_id), None);
}
