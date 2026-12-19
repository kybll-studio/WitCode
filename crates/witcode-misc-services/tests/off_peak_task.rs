mod common;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{
    args, direct_listen_error, error_message, to_json, Harness, MockResponse, MockServer, TempDir,
};
use serde_json::{json, Value as Json};
use witcode_misc_services::off_peak::{
    invalid_response_error, is_off_peak_server_error, off_peak_error_biz_code,
};
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    register_off_peak_task_channel, CreateTaskOptions, HttpOffPeakServerClient,
    HttpOffPeakServerClientOptions, MarkTerminalOptions, ModelSelection, OffPeakBatchStatusResult,
    OffPeakCodingPlanSupport, OffPeakCreateParams, OffPeakCredentials, OffPeakModelSelectionQuery,
    OffPeakModelSelectionResolver, OffPeakProjectExecutionSnapshot, OffPeakServerClient,
    OffPeakStopRunningTaskParams, OffPeakTakeNumberAvailability, OffPeakTakeTicketResult,
    OffPeakTaskChannel, OffPeakTaskService, OffPeakTaskServiceOptions, OffPeakTaskStatus,
    OffPeakTicketState, OffPeakTicketStatusEntry, OffPeakUpdateParams, ServiceError, ServiceResult,
};
use witcode_rpc::Value;
use witcode_shared::channels::service_channels::OFF_PEAK_TASK;
use witcode_storage::paths::WitcodePaths;

struct FakeInner {
    availability: Mutex<Result<OffPeakTakeNumberAvailability, ServiceError>>,
    tickets: Mutex<VecDeque<Result<OffPeakTakeTicketResult, ServiceError>>>,
    statuses: Mutex<VecDeque<Result<OffPeakBatchStatusResult, ServiceError>>>,
    settles: Mutex<VecDeque<Result<(), ServiceError>>>,
    take_calls: Mutex<Vec<String>>,
    batch_calls: Mutex<Vec<Vec<String>>>,
    settle_calls: Mutex<Vec<String>>,
}

#[derive(Clone)]
struct FakeClient {
    inner: Arc<FakeInner>,
}

impl FakeClient {
    fn new() -> Self {
        Self {
            inner: Arc::new(FakeInner {
                availability: Mutex::new(Ok(OffPeakTakeNumberAvailability {
                    can_take_number: true,
                    next_take_at: None,
                })),
                tickets: Mutex::new(VecDeque::new()),
                statuses: Mutex::new(VecDeque::new()),
                settles: Mutex::new(VecDeque::new()),
                take_calls: Mutex::new(Vec::new()),
                batch_calls: Mutex::new(Vec::new()),
                settle_calls: Mutex::new(Vec::new()),
            }),
        }
    }

    fn push_ticket(&self, result: Result<OffPeakTakeTicketResult, ServiceError>) {
        self.inner.tickets.lock().unwrap().push_back(result);
    }

    fn push_status(&self, result: Result<OffPeakBatchStatusResult, ServiceError>) {
        self.inner.statuses.lock().unwrap().push_back(result);
    }

    fn set_availability(&self, result: Result<OffPeakTakeNumberAvailability, ServiceError>) {
        *self.inner.availability.lock().unwrap() = result;
    }

    fn take_calls(&self) -> Vec<String> {
        self.inner.take_calls.lock().unwrap().clone()
    }

    fn batch_calls(&self) -> Vec<Vec<String>> {
        self.inner.batch_calls.lock().unwrap().clone()
    }

    fn settle_calls(&self) -> Vec<String> {
        self.inner.settle_calls.lock().unwrap().clone()
    }
}

impl OffPeakServerClient for FakeClient {
    fn get_take_number_availability(
        &self,
    ) -> StaticFuture<ServiceResult<OffPeakTakeNumberAvailability>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let value = inner.availability.lock().unwrap().clone();
            value
        })
    }

    fn take_ticket(&self, task_id: String) -> StaticFuture<ServiceResult<OffPeakTakeTicketResult>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.take_calls.lock().unwrap().push(task_id);
            inner
                .tickets
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(invalid_response_error("no ticket scripted")))
        })
    }

    fn batch_status(
        &self,
        ticket_ids: Vec<String>,
    ) -> StaticFuture<ServiceResult<OffPeakBatchStatusResult>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.batch_calls.lock().unwrap().push(ticket_ids);
            inner
                .statuses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(OffPeakBatchStatusResult {
                    next_poll_after_ms: None,
                    tickets: Vec::new(),
                }))
        })
    }

    fn settle(&self, ticket_id: String) -> StaticFuture<ServiceResult<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.settle_calls.lock().unwrap().push(ticket_id);
            inner.settles.lock().unwrap().pop_front().unwrap_or(Ok(()))
        })
    }
}

fn ticket(
    ticket_id: &str,
    state: OffPeakTicketState,
    position: Option<i64>,
    next_poll_after_ms: Option<i64>,
    registered_at: i64,
) -> OffPeakTakeTicketResult {
    OffPeakTakeTicketResult {
        ticket_id: ticket_id.to_owned(),
        state,
        position,
        next_poll_after_ms,
        registered_at,
    }
}

fn status_result(
    next_poll_after_ms: Option<i64>,
    tickets: Vec<(&str, OffPeakTicketState, Option<i64>)>,
) -> OffPeakBatchStatusResult {
    OffPeakBatchStatusResult {
        next_poll_after_ms,
        tickets: tickets
            .into_iter()
            .map(|(ticket_id, state, position)| OffPeakTicketStatusEntry {
                ticket_id: ticket_id.to_owned(),
                state,
                position,
                active_deadline: None,
            })
            .collect(),
    }
}

fn model_resolver() -> OffPeakModelSelectionResolver {
    Arc::new(
        |query: OffPeakModelSelectionQuery| -> StaticFuture<ServiceResult<Option<ModelSelection>>> {
            Box::pin(async move {
                if query.model_id == "bad" {
                    return Ok(None);
                }
                Ok(Some(ModelSelection::with_reasoning(
                    "account:zai-offpeak-idle-plan",
                    query.model_id,
                    query.reasoning_level,
                )))
            })
        },
    )
}

fn base_options(
    db_path: PathBuf,
    client: FakeClient,
    now: Arc<AtomicI64>,
) -> OffPeakTaskServiceOptions {
    OffPeakTaskServiceOptions::new(db_path, Arc::new(client))
        .with_now(Arc::new(move || now.load(Ordering::SeqCst)))
        .with_resolve_model_selection(model_resolver())
        .with_resolve_coding_plan_support(Arc::new(|| {
            Box::pin(async {
                Ok(OffPeakCodingPlanSupport::supported(
                    "zai-personal",
                    "zai",
                    "account:zai-individual-coding-plan",
                ))
            })
        }))
        .with_resolve_telemetry_provider_name(Arc::new(|| {
            Box::pin(async { Ok("open.example.com".to_owned()) })
        }))
}

fn create_params(workspace_path: &str) -> Json {
    json!({
        "title": "Off-peak task",
        "prompt": "Do the thing",
        "permissionMode": "default",
        "modelSelection": {
            "providerId": "account:zai-offpeak-idle-plan",
            "modelId": "glm-5",
            "options": { "reasoningLevel": "high" }
        },
        "workspacePath": workspace_path
    })
}

fn db_path(temp: &TempDir) -> PathBuf {
    WitcodePaths::with_base_dir(temp.join("base")).tasks_index_db_path()
}

#[tokio::test]
async fn off_peak_create_persists_and_validates() {
    let temp = TempDir::new("offpeak-create");
    let now = Arc::new(AtomicI64::new(1_000_000));
    let client = FakeClient::new();
    client.push_ticket(Ok(ticket(
        "ticket-1",
        OffPeakTicketState::Queued,
        Some(2),
        Some(30_000),
        1_000_000,
    )));
    let service = Arc::new(OffPeakTaskService::new(base_options(
        db_path(&temp),
        client.clone(),
        Arc::clone(&now),
    )));
    let harness = Harness::new().await;
    register_off_peak_task_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(OFF_PEAK_TASK);

    let created = to_json(
        &channel
            .call("createTask", args(vec![create_params("/workspace")]))
            .await
            .expect("createTask"),
    );
    assert_eq!(created["ok"], json!(true));
    assert_eq!(created["ticketInitialState"], json!("queued"));
    assert_eq!(created["queuePosition"], json!(2));
    assert_eq!(created["providerName"], json!("open.example.com"));
    let task = &created["task"];
    let task_id = task["offPeakTaskId"].as_str().expect("task id").to_owned();
    assert!(task_id.starts_with("offpeak-"));
    assert_eq!(task["serverTicketId"], json!("ticket-1"));
    assert_eq!(task["status"], json!("queued"));
    assert_eq!(task["title"], json!("Off-peak task"));
    assert_eq!(task["permissionMode"], json!("default"));
    assert_eq!(task["workspaceKey"], json!("/workspace"));
    assert_eq!(task["schedulable"], json!(false));
    assert_eq!(task["queuedAt"], json!(1_000_000));
    assert_eq!(task.get("nextPollAt"), None);
    assert_eq!(
        task["modelSelection"]["providerId"],
        json!("account:zai-offpeak-idle-plan")
    );
    assert_eq!(task["modelSelection"]["modelId"], json!("glm-5"));
    assert_eq!(
        task["modelSelection"]["options"]["reasoningLevel"],
        json!("high")
    );
    assert_eq!(client.take_calls(), vec![task_id.clone()]);

    // Scheduling snapshot written after the returned `created` value.
    let fetched = to_json(
        &channel
            .call("get", args(vec![json!(task_id)]))
            .await
            .expect("get"),
    );
    assert_eq!(fetched["serverTicketId"], json!("ticket-1"));
    assert_eq!(fetched["queuePosition"], json!(2));
    assert_eq!(fetched["registeredAt"], json!(1_000_000));
    assert_eq!(fetched["nextPollAt"], json!(1_030_000));

    // Persistence round-trip through a fresh service instance on the same database.
    let reloaded = Arc::new(OffPeakTaskService::new(base_options(
        db_path(&temp),
        FakeClient::new(),
        Arc::clone(&now),
    )));
    let reloaded_task = reloaded
        .get(&task_id)
        .await
        .unwrap()
        .expect("persisted task");
    assert_eq!(reloaded_task.server_ticket_id.as_deref(), Some("ticket-1"));
    assert_eq!(reloaded_task.next_poll_at, Some(1_030_000));
    let listed = reloaded.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].off_peak_task_id, task_id);

    // Client validation failures.
    let mut bad_title = create_params("/workspace");
    bad_title["title"] = json!("   ");
    let result = to_json(
        &channel
            .call("createTask", args(vec![bad_title]))
            .await
            .expect("bad title result"),
    );
    assert_eq!(result["ok"], json!(false));
    assert_eq!(result["failureStage"], json!("client_validation"));
    assert_eq!(result["errorCategory"], json!("client_validation"));
    assert_eq!(result["errorCode"], json!(""));
    assert_eq!(result["providerName"], json!("open.example.com"));

    let mut missing_title = create_params("/workspace");
    missing_title.as_object_mut().unwrap().remove("title");
    let result = to_json(
        &channel
            .call("createTask", args(vec![missing_title]))
            .await
            .expect("missing title result"),
    );
    assert_eq!(result["ok"], json!(false));
    assert_eq!(result["failureStage"], json!("client_validation"));

    let mut bad_mode = create_params("/workspace");
    bad_mode["permissionMode"] = json!("bogus");
    let result = to_json(
        &channel
            .call("createTask", args(vec![bad_mode]))
            .await
            .expect("bad mode result"),
    );
    assert_eq!(result["errorCategory"], json!("client_validation"));

    let mut bad_selection = create_params("/workspace");
    bad_selection["modelSelection"] = json!({ "providerId": "p", "modelId": "bad" });
    let result = to_json(
        &channel
            .call("createTask", args(vec![bad_selection]))
            .await
            .expect("bad model result"),
    );
    assert_eq!(result["errorCategory"], json!("client_validation"));
    assert_eq!(client.take_calls().len(), 1);

    let mut malformed_selection = create_params("/workspace");
    malformed_selection["modelSelection"] = json!({ "providerId": "p" });
    let result = to_json(
        &channel
            .call("createTask", args(vec![malformed_selection]))
            .await
            .expect("malformed selection result"),
    );
    assert_eq!(result["errorCategory"], json!("client_validation"));

    // Invalid additionalDirectories is a local persist failure after taking a ticket.
    let mut bad_dirs = create_params("/workspace");
    bad_dirs["additionalDirectories"] = json!(["ok", ""]);
    client.push_ticket(Ok(ticket(
        "ticket-dirs",
        OffPeakTicketState::Queued,
        None,
        None,
        1_000_000,
    )));
    let result = to_json(
        &channel
            .call("createTask", args(vec![bad_dirs]))
            .await
            .expect("bad dirs result"),
    );
    assert_eq!(result["ok"], json!(false));
    assert_eq!(result["failureStage"], json!("local_persist"));
    assert_eq!(result["errorCategory"], json!("local_persist"));
    assert_eq!(result["errorCode"], json!(""));
    assert_eq!(client.take_calls().len(), 2);

    // Ticket request failures.
    client.push_ticket(Err(ServiceError::named("OffPeakServerError", "biz 3101")
        .with_status(403)
        .with_code(Value::Int(3101))));
    let result = to_json(
        &channel
            .call("createTask", args(vec![create_params("/workspace")]))
            .await
            .expect("3101 result"),
    );
    assert_eq!(result["ok"], json!(false));
    assert_eq!(result["failureStage"], json!("ticket_request"));
    assert_eq!(result["errorCategory"], json!("eligibility_3101"));
    assert_eq!(result["errorCode"], json!("3101"));

    client.push_ticket(Err(ServiceError::named("OffPeakServerError", "quota")
        .with_status(429)
        .with_code(Value::Int(3103))));
    let result = to_json(
        &channel
            .call("createTask", args(vec![create_params("/workspace")]))
            .await
            .expect("3103 result"),
    );
    assert_eq!(result["errorCategory"], json!("quota_3103"));
    assert_eq!(result["errorCode"], json!("3103"));

    client.push_ticket(Err(ServiceError::new("network down")));
    let result = to_json(
        &channel
            .call("createTask", args(vec![create_params("/workspace")]))
            .await
            .expect("network result"),
    );
    assert_eq!(result["errorCategory"], json!("network"));
    assert_eq!(result["errorCode"], json!(""));

    client.push_ticket(Err(invalid_response_error("bad json")));
    let result = to_json(
        &channel
            .call("createTask", args(vec![create_params("/workspace")]))
            .await
            .expect("invalid response result"),
    );
    assert_eq!(result["errorCategory"], json!("invalid_response"));
    assert_eq!(result["errorCode"], json!(""));

    // Bound sessions: duplicate active binding is rejected before taking a ticket.
    let mut bound = create_params("/bound-ws");
    bound["boundSessionId"] = json!("sess-9");
    client.push_ticket(Ok(ticket(
        "ticket-bound",
        OffPeakTicketState::Queued,
        None,
        None,
        1_000_000,
    )));
    let bound_result = to_json(
        &channel
            .call("createTask", args(vec![bound.clone()]))
            .await
            .expect("bound create"),
    );
    assert_eq!(bound_result["ok"], json!(true));
    assert_eq!(bound_result["task"]["sessionId"], json!("sess-9"));
    let takes_before = client.take_calls().len();
    let duplicate = to_json(
        &channel
            .call("createTask", args(vec![bound]))
            .await
            .expect("duplicate bound"),
    );
    assert_eq!(duplicate["ok"], json!(false));
    assert_eq!(duplicate["failureStage"], json!("client_validation"));
    assert_eq!(duplicate["errorCategory"], json!("client_validation"));
    assert_eq!(duplicate["errorCode"], json!("session_bound"));
    assert_eq!(client.take_calls().len(), takes_before);

    // projectId requires the prepareProjectExecution hook; bound sessions are rejected.
    let mut project_bound = create_params("/ignored");
    project_bound["projectId"] = json!("proj-1");
    project_bound["boundSessionId"] = json!("sess-10");
    let result = to_json(
        &channel
            .call("createTask", args(vec![project_bound]))
            .await
            .expect("project bound"),
    );
    assert_eq!(result["errorCategory"], json!("client_validation"));
    assert_eq!(result["errorCode"], json!(""));
    assert_eq!(client.take_calls().len(), takes_before);

    // With a prepareProjectExecution resolver the snapshot fields are merged in.
    let project_client = FakeClient::new();
    project_client.push_ticket(Ok(ticket(
        "ticket-proj",
        OffPeakTicketState::Ready,
        None,
        None,
        1_000_000,
    )));
    let project_temp = TempDir::new("offpeak-proj");
    let project_service = Arc::new(OffPeakTaskService::new(
        base_options(
            db_path(&project_temp),
            project_client.clone(),
            Arc::clone(&now),
        )
        .with_prepare_project_execution(Arc::new(|project_id| {
            Box::pin(async move {
                Ok(OffPeakProjectExecutionSnapshot {
                    project_id: Some(project_id),
                    host_id: "host-1".to_owned(),
                    workspace_path: "/proj/ws".to_owned(),
                    workspace_identity: Some("ident-proj".to_owned()),
                    additional_directories: vec!["/extra".to_owned()],
                })
            })
        })),
    ));
    let project_harness = Harness::new().await;
    register_off_peak_task_channel(&project_harness.server, project_service);
    let mut project_params = create_params("");
    project_params["projectId"] = json!("proj-1");
    let result = to_json(
        &project_harness
            .channel(OFF_PEAK_TASK)
            .call("createTask", args(vec![project_params]))
            .await
            .expect("project create"),
    );
    assert_eq!(result["ok"], json!(true));
    assert_eq!(result["ticketInitialState"], json!("ready"));
    let task = &result["task"];
    assert_eq!(task["projectId"], json!("proj-1"));
    assert_eq!(task["hostId"], json!("host-1"));
    assert_eq!(task["workspacePath"], json!("/proj/ws"));
    assert_eq!(task["workspaceIdentity"], json!("ident-proj"));
    assert_eq!(task["workspaceKey"], json!("ident-proj"));
    assert_eq!(task["additionalDirectories"], json!(["/extra"]));

    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct = OffPeakTaskChannel::new(Arc::clone(&service));
    let error = direct_listen_error(&direct, "onNope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onNope");
}

#[tokio::test]
async fn off_peak_lifecycle_pause_continue_cancel_delete_and_update() {
    let temp = TempDir::new("offpeak-lifecycle");
    let now = Arc::new(AtomicI64::new(1_000_000));
    let client = FakeClient::new();
    client.push_ticket(Ok(ticket(
        "ticket-1",
        OffPeakTicketState::Queued,
        Some(1),
        Some(30_000),
        1_000_000,
    )));
    let changed = Arc::new(AtomicUsize::new(0));
    let wake = Arc::new(AtomicUsize::new(0));
    let stopped = Arc::new(Mutex::new(Vec::<OffPeakStopRunningTaskParams>::new()));
    let changed_for_hook = Arc::clone(&changed);
    let wake_for_hook = Arc::clone(&wake);
    let stopped_for_hook = Arc::clone(&stopped);
    let service = Arc::new(OffPeakTaskService::new(
        base_options(db_path(&temp), client.clone(), Arc::clone(&now))
            .with_on_tasks_changed(Arc::new(move || {
                changed_for_hook.fetch_add(1, Ordering::SeqCst);
            }))
            .with_request_scheduler_wake(Arc::new(move || {
                wake_for_hook.fetch_add(1, Ordering::SeqCst);
            }))
            .with_stop_running_task(Arc::new(move |params| {
                stopped_for_hook.lock().unwrap().push(params);
                Box::pin(async { Ok(()) })
            })),
    ));
    let harness = Harness::new().await;
    register_off_peak_task_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(OFF_PEAK_TASK);

    let created = to_json(
        &channel
            .call("createTask", args(vec![create_params("/workspace")]))
            .await
            .expect("create"),
    );
    let task_id = created["task"]["offPeakTaskId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Pause / edit window.
    let paused = to_json(
        &channel
            .call("pauseTask", args(vec![json!(task_id)]))
            .await
            .expect("pause"),
    );
    assert_eq!(paused["status"], json!("paused"));
    assert_eq!(
        channel
            .call("pauseTask", args(vec![json!(task_id)]))
            .await
            .expect("pause twice"),
        Value::Null
    );

    let updated = to_json(
        &channel
            .call(
                "updateTask",
                args(vec![
                    json!(task_id),
                    json!({
                        "title": "Edited title",
                        "prompt": "Edited prompt",
                        "permissionMode": "plan",
                        "modelSelection": {
                            "providerId": "account:zai-offpeak-idle-plan",
                            "modelId": "glm-6",
                            "options": { "reasoningLevel": "low" }
                        }
                    }),
                ]),
            )
            .await
            .expect("update"),
    );
    assert_eq!(updated["title"], json!("Edited title"));
    assert_eq!(updated["prompt"], json!("Edited prompt"));
    assert_eq!(updated["permissionMode"], json!("plan"));
    assert_eq!(updated["modelSelection"]["modelId"], json!("glm-6"));
    assert_eq!(
        updated["modelSelection"]["options"]["reasoningLevel"],
        json!("low")
    );

    // Explicit null or invalid replacement model selections are rejected.
    let cleared = channel
        .call(
            "updateTask",
            args(vec![json!(task_id), json!({ "modelSelection": null })]),
        )
        .await
        .expect("clear model");
    assert_eq!(cleared, Value::Null);
    let invalid = channel
        .call(
            "updateTask",
            args(vec![
                json!(task_id),
                json!({ "modelSelection": { "providerId": "p", "modelId": "bad" } }),
            ]),
        )
        .await
        .expect("invalid model");
    assert_eq!(invalid, Value::Null);
    let updated = to_json(
        &channel
            .call(
                "updateTask",
                args(vec![json!(task_id), json!({ "title": "No model change" })]),
            )
            .await
            .expect("update title only"),
    );
    assert_eq!(updated["title"], json!("No model change"));
    assert_eq!(updated["modelSelection"]["modelId"], json!("glm-6"));

    // Continue with an alive ticket: polls status and updates snapshot.
    client.push_status(Ok(status_result(
        None,
        vec![("ticket-1", OffPeakTicketState::Ready, None)],
    )));
    let continued = to_json(
        &channel
            .call("continueTask", args(vec![json!(task_id)]))
            .await
            .expect("continue"),
    );
    assert_eq!(continued["status"], json!("queued"));
    assert_eq!(continued["schedulable"], json!(true));
    assert_eq!(continued.get("queuePosition"), None);
    assert_eq!(client.batch_calls(), vec![vec!["ticket-1".to_owned()]]);
    assert_eq!(client.take_calls().len(), 1);

    // Continue with a dead/missing ticket re-takes a ticket.
    channel
        .call("pauseTask", args(vec![json!(task_id)]))
        .await
        .expect("pause 2");
    now.store(1_010_000, Ordering::SeqCst);
    client.push_status(Ok(status_result(None, vec![])));
    client.push_ticket(Ok(ticket(
        "ticket-2",
        OffPeakTicketState::Ready,
        Some(5),
        Some(1_000),
        1_010_000,
    )));
    let retaken = to_json(
        &channel
            .call("continueTask", args(vec![json!(task_id)]))
            .await
            .expect("continue retake"),
    );
    assert_eq!(retaken["serverTicketId"], json!("ticket-2"));
    assert_eq!(retaken["schedulable"], json!(true));
    assert_eq!(retaken["queuePosition"], json!(5));
    assert_eq!(retaken["registeredAt"], json!(1_010_000));
    assert_eq!(retaken["nextPollAt"], json!(1_011_000));
    assert_eq!(client.take_calls().last().unwrap(), &task_id);
    assert!(wake.load(Ordering::SeqCst) >= 1);

    // Continue with a failing status poll treats the ticket as alive (no retake).
    channel
        .call("pauseTask", args(vec![json!(task_id)]))
        .await
        .expect("pause 3");
    let takes_before = client.take_calls().len();
    client.push_status(Err(ServiceError::new("status offline")));
    let continued = to_json(
        &channel
            .call("continueTask", args(vec![json!(task_id)]))
            .await
            .expect("continue offline"),
    );
    assert_eq!(continued["status"], json!("queued"));
    assert_eq!(continued["serverTicketId"], json!("ticket-2"));
    assert_eq!(client.take_calls().len(), takes_before);

    // Missing ids return null / no-op.
    assert_eq!(
        channel
            .call("get", args(vec![json!("missing")]))
            .await
            .expect("get missing"),
        Value::Null
    );
    assert_eq!(
        channel
            .call("pauseTask", args(vec![json!("missing")]))
            .await
            .expect("pause missing"),
        Value::Null
    );
    assert_eq!(
        channel
            .call("cancelTask", args(vec![json!("missing")]))
            .await
            .expect("cancel missing"),
        Value::Null
    );

    // Running task cancel: marks cancelled, stops the loop, settles the ticket.
    let running_id = task_id.clone();
    let running = service
        .repo()
        .mark_running(&running_id, 1_010_000, Some("conv-1"), None, None)
        .expect("mark running")
        .expect("running row");
    assert_eq!(running.status, OffPeakTaskStatus::Running);
    let cancelled = to_json(
        &channel
            .call("cancelTask", args(vec![json!(task_id)]))
            .await
            .expect("cancel"),
    );
    assert_eq!(cancelled["status"], json!("cancelled"));
    assert_eq!(cancelled["endedAt"], json!(1_010_000));
    {
        let calls = stopped.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].conversation_id, "conv-1");
        assert_eq!(calls[0].workspace_path, "/workspace");
    }
    // Cancel is idempotent on terminal tasks and does not call stop again.
    let again = to_json(
        &channel
            .call("cancelTask", args(vec![json!(task_id)]))
            .await
            .expect("cancel again"),
    );
    assert_eq!(again["status"], json!("cancelled"));
    assert_eq!(stopped.lock().unwrap().len(), 1);
    common::wait_until("settle after cancel", || {
        client
            .settle_calls()
            .iter()
            .any(|ticket| ticket == "ticket-2")
    })
    .await;
    let settled = service.repo().get(&task_id).expect("get").expect("row");
    assert!(settled.settled_at.is_some());

    // History deletion only applies to started tasks and is idempotent.
    let history = to_json(
        &channel
            .call("deleteHistory", args(vec![json!(task_id)]))
            .await
            .expect("delete history"),
    );
    assert_eq!(history["historyDeletedAt"], json!(1_010_000));
    let history_again = to_json(
        &channel
            .call("deleteHistory", args(vec![json!(task_id)]))
            .await
            .expect("delete history again"),
    );
    assert_eq!(history_again["historyDeletedAt"], json!(1_010_000));
    assert_eq!(
        channel
            .call("deleteHistory", args(vec![json!("missing")]))
            .await
            .expect("history missing"),
        Value::Null
    );

    // A never-started task keeps its history (no marker written).
    client.push_ticket(Ok(ticket(
        "ticket-3",
        OffPeakTicketState::Queued,
        None,
        None,
        1_010_000,
    )));
    let unstarted = to_json(
        &channel
            .call("createTask", args(vec![create_params("/workspace")]))
            .await
            .expect("create unstarted"),
    );
    let unstarted_id = unstarted["task"]["offPeakTaskId"]
        .as_str()
        .unwrap()
        .to_owned();
    let history = to_json(
        &channel
            .call("deleteHistory", args(vec![json!(unstarted_id)]))
            .await
            .expect("history unstarted"),
    );
    assert_eq!(history.get("historyDeletedAt"), None);

    // deleteTask cancels non-terminal tasks then removes the row.
    let deleted = channel
        .call("deleteTask", args(vec![json!(unstarted_id)]))
        .await
        .expect("delete task");
    assert!(matches!(deleted, Value::Undefined));
    assert_eq!(
        channel
            .call("get", args(vec![json!(unstarted_id)]))
            .await
            .expect("get deleted"),
        Value::Null
    );
    channel
        .call("deleteTask", args(vec![json!("missing")]))
        .await
        .expect("delete missing");

    // Editing a missing task returns null; list returns remaining tasks.
    assert_eq!(
        channel
            .call(
                "updateTask",
                args(vec![json!("missing"), json!({ "title": "x" })])
            )
            .await
            .expect("update missing"),
        Value::Null
    );
    let listed = to_json(&channel.call("list", args(vec![])).await.expect("list"));
    assert!(listed.as_array().is_some());
    assert!(changed.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn off_peak_projects_model_selection_issues_and_sync_cycle() {
    let temp = TempDir::new("offpeak-sync");
    let now = Arc::new(AtomicI64::new(2_000_000));
    let client = FakeClient::new();
    let wake = Arc::new(AtomicUsize::new(0));
    let wake_hook = Arc::clone(&wake);
    let service = Arc::new(OffPeakTaskService::new(
        base_options(db_path(&temp), client.clone(), Arc::clone(&now)).with_request_scheduler_wake(
            Arc::new(move || {
                wake_hook.fetch_add(1, Ordering::SeqCst);
            }),
        ),
    ));
    let harness = Harness::new().await;
    register_off_peak_task_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(OFF_PEAK_TASK);

    // Coding plan support and take-number availability.
    let support = to_json(
        &channel
            .call("getCodingPlanSupport", args(vec![]))
            .await
            .expect("support"),
    );
    assert_eq!(support["supported"], json!(true));
    assert_eq!(support["kind"], json!("zai-personal"));
    assert_eq!(support["providerFamily"], json!("zai"));
    assert_eq!(
        support["providerId"],
        json!("account:zai-individual-coding-plan")
    );
    let availability = to_json(
        &channel
            .call("getTakeNumberAvailability", args(vec![]))
            .await
            .expect("availability"),
    );
    assert_eq!(availability["canTakeNumber"], json!(true));
    client.set_availability(Err(ServiceError::named(
        "OffPeakServerError",
        "availability down",
    )
    .with_status(503)));
    let error = channel
        .call("getTakeNumberAvailability", args(vec![]))
        .await
        .expect_err("availability failure");
    assert_eq!(error_message(&error), "availability down");

    // Directly inserted legacy selection that no longer resolves.
    let legacy = service
        .repo()
        .create(
            &OffPeakCreateParams {
                project_id: None,
                host_id: None,
                additional_directories: None,
                title: "Legacy".to_owned(),
                prompt: "Legacy prompt".to_owned(),
                permission_mode: "default".to_owned(),
                model_selection: ModelSelection::with_reasoning(
                    "other-provider",
                    "legacy",
                    Some("high".to_owned()),
                ),
                workspace_path: "/legacy".to_owned(),
                workspace_identity: None,
                bound_session_id: None,
            },
            &CreateTaskOptions {
                server_ticket_id: Some("ticket-legacy".to_owned()),
                registered_at: Some(2_000_000),
                schedulable: true,
                now: Some(2_000_000),
                ..CreateTaskOptions::default()
            },
        )
        .expect("legacy create");
    let legacy_get = to_json(
        &channel
            .call("get", args(vec![json!(legacy.off_peak_task_id)]))
            .await
            .expect("legacy get"),
    );
    assert_eq!(legacy_get["schedulable"], json!(false));
    assert_eq!(
        legacy_get["modelSelectionIssue"]["code"],
        json!("repair-required")
    );
    assert_eq!(
        legacy_get["modelSelectionIssue"]["legacyModelId"],
        json!("legacy")
    );
    assert_eq!(
        legacy_get["modelSelectionIssue"]["legacyReasoningLevel"],
        json!("high")
    );
    // Repair through updateTask.
    let repaired = to_json(
        &channel
            .call(
                "updateTask",
                args(vec![
                    json!(legacy.off_peak_task_id),
                    json!({
                        "modelSelection": {
                            "providerId": "account:zai-offpeak-idle-plan",
                            "modelId": "glm-5"
                        }
                    }),
                ]),
            )
            .await
            .expect("repair"),
    );
    assert_eq!(
        repaired["modelSelection"]["providerId"],
        json!("account:zai-offpeak-idle-plan")
    );
    assert_eq!(repaired.get("modelSelectionIssue"), None);
    // The legacy task's ticket stays non-terminal; remove it before sync tests.
    let _ = service
        .repo()
        .mark_terminal(
            &legacy.off_peak_task_id,
            &MarkTerminalOptions {
                status: OffPeakTaskStatus::Cancelled,
                ended_at: 2_000_000,
                failure_reason: None,
                files_changed: None,
                dispatch_error: None,
                expected: None,
            },
        )
        .expect("cancel legacy");

    // Two queued tasks for the sync cycle.
    client.push_ticket(Ok(ticket(
        "ticket-s1",
        OffPeakTicketState::Queued,
        Some(1),
        None,
        2_000_000,
    )));
    client.push_ticket(Ok(ticket(
        "ticket-s2",
        OffPeakTicketState::Queued,
        Some(4),
        None,
        2_000_000,
    )));
    let first = to_json(
        &channel
            .call("createTask", args(vec![create_params("/sync-ws")]))
            .await
            .expect("create s1"),
    );
    let id_one = first["task"]["offPeakTaskId"].as_str().unwrap().to_owned();
    let second = to_json(
        &channel
            .call("createTask", args(vec![create_params("/sync-ws")]))
            .await
            .expect("create s2"),
    );
    let id_two = second["task"]["offPeakTaskId"].as_str().unwrap().to_owned();

    client.push_status(Ok(status_result(
        Some(7_000),
        vec![
            ("ticket-s1", OffPeakTicketState::Ready, Some(1)),
            ("ticket-s2", OffPeakTicketState::Queued, Some(4)),
        ],
    )));
    service.run_sync_cycle().await;
    let task_one = service.repo().get(&id_one).unwrap().unwrap();
    assert!(task_one.schedulable);
    assert_eq!(task_one.queue_position, Some(1));
    assert_eq!(task_one.next_poll_at, Some(2_005_000));
    let task_two = service.repo().get(&id_two).unwrap().unwrap();
    assert!(!task_two.schedulable);
    assert_eq!(task_two.queue_position, Some(4));
    assert!(wake.load(Ordering::SeqCst) >= 1);
    let mut last_batch = client.batch_calls().last().unwrap().clone();
    last_batch.sort();
    assert_eq!(
        last_batch,
        vec!["ticket-s1".to_owned(), "ticket-s2".to_owned()]
    );

    // Expired queued ticket fails with the ticket-expired marker and settles.
    client.push_status(Ok(status_result(
        None,
        vec![
            ("ticket-s1", OffPeakTicketState::Expired, None),
            ("ticket-s2", OffPeakTicketState::Active, None),
        ],
    )));
    now.store(2_010_000, Ordering::SeqCst);
    service.run_sync_cycle().await;
    let task_one = service.repo().get(&id_one).unwrap().unwrap();
    assert_eq!(task_one.status, OffPeakTaskStatus::Failed);
    assert_eq!(
        task_one.failure_reason.as_deref(),
        Some("off-peak-ticket-expired")
    );
    assert_eq!(task_one.ended_at, Some(2_010_000));
    assert_eq!(task_one.settled_at, Some(2_010_000));
    assert!(client.settle_calls().contains(&"ticket-s1".to_owned()));
    let task_two = service.repo().get(&id_two).unwrap().unwrap();
    assert_eq!(task_two.status, OffPeakTaskStatus::Queued);
    assert_eq!(task_two.queue_position, None);

    // Sync failure keeps the task and does not crash; next cycle recovers.
    client.push_status(Err(ServiceError::new("batch offline")));
    service.run_sync_cycle().await;
    let task_two = service.repo().get(&id_two).unwrap().unwrap();
    assert_eq!(task_two.status, OffPeakTaskStatus::Queued);

    // A queued task without a ticket is closed as ticket-expired during sync.
    let legacy_unticketed = service
        .repo()
        .create(
            &OffPeakCreateParams {
                project_id: None,
                host_id: None,
                additional_directories: None,
                title: "No ticket".to_owned(),
                prompt: "No ticket prompt".to_owned(),
                permission_mode: "default".to_owned(),
                model_selection: ModelSelection::with_reasoning(
                    "account:zai-offpeak-idle-plan",
                    "glm-5",
                    None,
                ),
                workspace_path: "/sync-ws".to_owned(),
                workspace_identity: None,
                bound_session_id: None,
            },
            &CreateTaskOptions {
                now: Some(2_010_000),
                ..CreateTaskOptions::default()
            },
        )
        .expect("create unticketed");
    // Complete task two through the fake status so only the legacy row remains.
    client.push_status(Ok(status_result(
        None,
        vec![("ticket-s2", OffPeakTicketState::Expired, None)],
    )));
    service.run_sync_cycle().await;
    let task_two = service.repo().get(&id_two).unwrap().unwrap();
    assert_eq!(task_two.status, OffPeakTaskStatus::Failed);
    let legacy_unticketed_row = service
        .repo()
        .get(&legacy_unticketed.off_peak_task_id)
        .unwrap()
        .unwrap();
    assert_eq!(legacy_unticketed_row.status, OffPeakTaskStatus::Failed);
    assert_eq!(
        legacy_unticketed_row.failure_reason.as_deref(),
        Some("off-peak-ticket-expired")
    );
    assert!(legacy_unticketed_row.settled_at.is_some());

    // Running task with expired ticket also stops the running loop.
    let stopped = Arc::new(Mutex::new(Vec::<OffPeakStopRunningTaskParams>::new()));
    let stopped_hook = Arc::clone(&stopped);
    let stop_temp = TempDir::new("offpeak-stop");
    let stop_service = Arc::new(OffPeakTaskService::new(
        base_options(db_path(&stop_temp), FakeClient::new(), Arc::clone(&now))
            .with_stop_running_task(Arc::new(move |params| {
                stopped_hook.lock().unwrap().push(params);
                Box::pin(async { Ok(()) })
            })),
    ));
    let row = stop_service
        .repo()
        .create(
            &OffPeakCreateParams::from_json(&create_params("/run-ws")).unwrap(),
            &CreateTaskOptions {
                server_ticket_id: Some("ticket-run".to_owned()),
                registered_at: Some(2_010_000),
                now: Some(2_010_000),
                ..CreateTaskOptions::default()
            },
        )
        .unwrap();
    stop_service
        .repo()
        .mark_running(
            &row.off_peak_task_id,
            2_010_000,
            Some("conv-run"),
            None,
            None,
        )
        .unwrap();
    stop_service
        .handle_ticket_expired_during_run(&row.off_peak_task_id, None)
        .await
        .expect("expired during run");
    let stopped_rows = stopped.lock().unwrap();
    assert_eq!(stopped_rows.len(), 1);
    assert_eq!(stopped_rows[0].conversation_id, "conv-run");
    let failed = stop_service
        .repo()
        .get(&row.off_peak_task_id)
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, OffPeakTaskStatus::Failed);
    assert_eq!(
        failed.failure_reason.as_deref(),
        Some("off-peak-ticket-expired")
    );
}

#[tokio::test]
async fn off_peak_update_params_and_helpers() {
    let parsed = OffPeakUpdateParams::from_json(&json!({})).expect("empty update");
    assert!(parsed.title.is_none() && parsed.model_selection.is_none());
    let parsed = OffPeakUpdateParams::from_json(&json!({ "modelSelection": null })).unwrap();
    assert_eq!(parsed.model_selection, Some(None));
    let parsed =
        OffPeakUpdateParams::from_json(&json!({ "modelSelection": { "providerId": "p" } }))
            .unwrap();
    assert!(parsed.model_selection_invalid);
    assert!(OffPeakUpdateParams::from_json(&json!({ "title": 5 })).is_err());
    assert!(OffPeakCreateParams::from_json(&json!("nope")).is_err());

    // Http client error accessors.
    let error = ServiceError::named("OffPeakServerError", "biz")
        .with_status(429)
        .with_code(Value::Int(3103));
    assert!(is_off_peak_server_error(&error));
    assert_eq!(off_peak_error_biz_code(&error), Some(3103));
    assert!(!is_off_peak_server_error(&ServiceError::new("x")));
}

#[tokio::test]
async fn off_peak_http_client_endpoints_headers_and_errors() {
    let server = MockServer::start(|request| match (request.method.as_str(), request.path()) {
        ("GET", "/api/v1/off-peak/ticket/availability") => MockResponse::json(
            200,
            json!({ "code": 0, "data": { "can_take_number": false, "next_take_at": 12345 } }),
        ),
        ("POST", "/api/v1/off-peak/ticket") => MockResponse::json(
            200,
            json!({
                "ticket_id": "t-1",
                "state": "ready",
                "position": null,
                "next_poll_after": 5
            }),
        ),
        ("POST", "/api/v1/off-peak/ticket/status") => MockResponse::json(
            200,
            json!({
                "next_poll_after": 7,
                "tickets": [
                    { "ticket_id": "t-1", "state": "ready", "position": 2, "active_deadline": 999 }
                ]
            }),
        ),
        ("POST", "/api/v1/off-peak/ticket/t%2F1/settle") => MockResponse::json(200, json!({})),
        _ => MockResponse::text(404, "not found"),
    })
    .await;

    let client = HttpOffPeakServerClient::new(
        HttpOffPeakServerClientOptions::new(
            server.base_url.clone(),
            OffPeakCredentials {
                jwt: "jwt-1".to_owned(),
                coding_plan_api_key: "key-1".to_owned(),
                kind: "bigmodel-team".to_owned(),
                organization_id: Some(" org-1 ".to_owned()),
                project_id: Some("proj-1".to_owned()),
            },
        )
        .with_client_language("zh-CN"),
    );

    let availability = client
        .get_take_number_availability()
        .await
        .expect("availability");
    assert!(!availability.can_take_number);
    assert_eq!(availability.next_take_at, Some(12345));

    let taken = client
        .take_ticket("task-abc".to_owned())
        .await
        .expect("take");
    assert_eq!(taken.ticket_id, "t-1");
    assert_eq!(taken.state, OffPeakTicketState::Ready);
    assert_eq!(taken.position, None);
    assert_eq!(taken.next_poll_after_ms, Some(5_000));
    assert!(taken.registered_at > 0);

    let status = client
        .batch_status(vec!["t-1".to_owned()])
        .await
        .expect("batch status");
    assert_eq!(status.next_poll_after_ms, Some(7_000));
    assert_eq!(status.tickets.len(), 1);
    assert_eq!(status.tickets[0].ticket_id, "t-1");
    assert_eq!(status.tickets[0].state, OffPeakTicketState::Ready);
    assert_eq!(status.tickets[0].position, Some(2));
    assert_eq!(status.tickets[0].active_deadline, Some(999));

    client.settle("t/1".to_owned()).await.expect("settle");
    // Empty batch and empty settle calls never issue requests.
    let empty = client.batch_status(vec![]).await.expect("empty batch");
    assert!(empty.tickets.is_empty());

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    let availability_request = &requests[0];
    assert_eq!(
        availability_request.header("authorization"),
        Some("Bearer jwt-1")
    );
    assert_eq!(
        availability_request.header("x-coding-plan-api-key"),
        Some("key-1")
    );
    assert_eq!(
        availability_request.header("bigmodel-organization"),
        Some("org-1")
    );
    assert_eq!(
        availability_request.header("bigmodel-project"),
        Some("proj-1")
    );
    assert_eq!(
        availability_request.header("x-client-language"),
        Some("zh-CN")
    );
    assert!(availability_request.header("x-request-id").is_some());
    assert!(availability_request.header("content-type").is_none());

    let take_request = &requests[1];
    assert_eq!(take_request.json(), json!({ "task_id": "task-abc" }));
    assert!(take_request
        .header("content-type")
        .is_some_and(|value| value.contains("application/json")));
    let status_request = &requests[2];
    assert_eq!(status_request.json(), json!({ "ticket_ids": ["t-1"] }));
    let settle_request = &requests[3];
    assert_eq!(settle_request.method, "POST");
    assert!(settle_request.body.is_empty());

    // Error responses become typed OffPeakServerError values.
    let error_server = MockServer::start(|request| match request.path() {
        "/api/v1/off-peak/ticket/availability" => MockResponse::json(
            429,
            json!({ "code": 3103, "msg": "quota exceeded", "next_take_at": 777 }),
        )
        .with_header("x-request-id", "srv-req-1"),
        "/api/v1/off-peak/ticket" => {
            MockResponse::json(200, json!({ "ticket_id": "t", "state": "bogus" }))
        }
        "/api/v1/off-peak/ticket/status" => MockResponse::json(
            200,
            json!({ "tickets": [{ "ticket_id": "t", "state": "inv" }] }),
        ),
        _ => MockResponse::json(200, json!({})),
    })
    .await;
    let error_client = HttpOffPeakServerClient::new(HttpOffPeakServerClientOptions::new(
        error_server.base_url.clone(),
        OffPeakCredentials {
            jwt: "jwt".to_owned(),
            coding_plan_api_key: "key".to_owned(),
            kind: "zai-personal".to_owned(),
            organization_id: None,
            project_id: None,
        },
    ));
    let error = error_client
        .get_take_number_availability()
        .await
        .expect_err("429");
    assert!(is_off_peak_server_error(&error));
    assert_eq!(error.status(), Some(429));
    assert_eq!(off_peak_error_biz_code(&error), Some(3103));
    assert_eq!(
        error.message,
        "off-peak /ticket/availability failed: HTTP 429 code=3103 quota exceeded"
    );
    let details = to_json(error.details().expect("details"));
    assert_eq!(details["nextTakeAt"], json!(777));
    assert_eq!(details["requestId"], json!("srv-req-1"));
    assert_eq!(details["bizCode"], json!(3103));

    let error = error_client
        .take_ticket("t".to_owned())
        .await
        .expect_err("bad take");
    assert_eq!(error.name, "OffPeakInvalidResponse");
    let error = error_client
        .batch_status(vec!["t".to_owned()])
        .await
        .expect_err("bad batch");
    assert_eq!(error.name, "OffPeakInvalidResponse");

    // Availability unavailable without next_take_at is an invalid response.
    let invalid_server =
        MockServer::start(|_| MockResponse::json(200, json!({ "can_take_number": false }))).await;
    let invalid_client = HttpOffPeakServerClient::new(HttpOffPeakServerClientOptions::new(
        invalid_server.base_url.clone(),
        OffPeakCredentials {
            jwt: "jwt".to_owned(),
            coding_plan_api_key: "key".to_owned(),
            kind: "zai-personal".to_owned(),
            organization_id: None,
            project_id: None,
        },
    ));
    let error = invalid_client
        .get_take_number_availability()
        .await
        .expect_err("missing next_take_at");
    assert_eq!(error.name, "OffPeakInvalidResponse");
    assert_eq!(
        error.message,
        "off-peak availability missing next_take_at while unavailable"
    );
}

#[tokio::test]
async fn off_peak_service_with_http_client_creates_and_cancels() {
    let server = MockServer::start(|request| match (request.method.as_str(), request.path()) {
        ("POST", "/api/v1/off-peak/ticket") => MockResponse::json(
            200,
            json!({ "ticket_id": "ticket-http", "state": "queued", "position": 3 }),
        ),
        ("POST", "/api/v1/off-peak/ticket/ticket-http/settle") => {
            MockResponse::json(200, json!({}))
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let http_client = Arc::new(HttpOffPeakServerClient::new(
        HttpOffPeakServerClientOptions::new(
            server.base_url.clone(),
            OffPeakCredentials {
                jwt: "jwt-http".to_owned(),
                coding_plan_api_key: "key-http".to_owned(),
                kind: "zai-personal".to_owned(),
                organization_id: None,
                project_id: None,
            },
        ),
    ));
    let temp = TempDir::new("offpeak-http-service");
    let now = Arc::new(AtomicI64::new(3_000_000));
    let service = Arc::new(OffPeakTaskService::new(
        OffPeakTaskServiceOptions::new(db_path(&temp), http_client)
            .with_now(Arc::new(move || now.load(Ordering::SeqCst)))
            .with_resolve_model_selection(model_resolver()),
    ));
    let harness = Harness::new().await;
    register_off_peak_task_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(OFF_PEAK_TASK);

    let created = to_json(
        &channel
            .call("createTask", args(vec![create_params("/http-ws")]))
            .await
            .expect("create via http"),
    );
    assert_eq!(created["ok"], json!(true));
    assert_eq!(created["ticketInitialState"], json!("queued"));
    assert_eq!(created["queuePosition"], json!(3));
    let task_id = created["task"]["offPeakTaskId"]
        .as_str()
        .unwrap()
        .to_owned();

    let take_requests = server.requests_for_path("/api/v1/off-peak/ticket");
    assert_eq!(take_requests.len(), 1);
    assert_eq!(take_requests[0].json(), json!({ "task_id": task_id }));
    assert_eq!(
        take_requests[0].header("authorization"),
        Some("Bearer jwt-http")
    );

    let cancelled = to_json(
        &channel
            .call("cancelTask", args(vec![json!(task_id)]))
            .await
            .expect("cancel via http"),
    );
    assert_eq!(cancelled["status"], json!("cancelled"));
    common::wait_for_requests(&server, 2).await;
    let settle_requests = server.requests_for_path("/api/v1/off-peak/ticket/ticket-http/settle");
    assert_eq!(settle_requests.len(), 1);
    common::wait_until("settled row", || {
        service
            .repo()
            .get(&task_id)
            .ok()
            .flatten()
            .is_some_and(|task| task.settled_at.is_some())
    })
    .await;

    // Conflict / error helper keeps exact message match.
    let conflict = ServiceError::new(
        "off-peak repository error: UNIQUE constraint failed: off_peak_tasks.workspace_key, off_peak_tasks.session_id",
    );
    assert!(witcode_misc_services::off_peak::is_off_peak_bound_session_conflict(&conflict));
}

#[tokio::test]
async fn executor_wake_and_execution_hooks_notify_cancel() {
    let temp = TempDir::new("offpeak-hooks-cancel");
    let now = Arc::new(AtomicI64::new(3_000_000));
    let client = FakeClient::new();
    client.push_ticket(Ok(ticket(
        "ticket-ready",
        OffPeakTicketState::Ready,
        Some(1),
        Some(5_000),
        3_000_000,
    )));
    let service = Arc::new(OffPeakTaskService::new(base_options(
        db_path(&temp),
        client,
        Arc::clone(&now),
    )));
    let wakes = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wakes);
    service.set_executor_wake_hook(Some(Arc::new(move || {
        wake_counter.fetch_add(1, Ordering::SeqCst);
    })));
    let events: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    service.set_execution_hook(Some(Arc::new(move |task_id: &str, event: &str| {
        recorded
            .lock()
            .unwrap()
            .push((task_id.to_string(), event.to_string()));
    })));

    let created = service
        .create_task(OffPeakCreateParams::from_json(&create_params("/hook-ws")).unwrap())
        .await
        .expect("create task");
    let created_json = serde_json::to_value(&created).expect("serialize create result");
    assert_eq!(
        created_json["ok"],
        json!(true),
        "unexpected create result: {created:?}"
    );
    assert!(
        wakes.load(Ordering::SeqCst) >= 1,
        "create with a Ready ticket must wake the executor"
    );
    let tasks = service.repo().list().unwrap();
    assert_eq!(tasks.len(), 1);
    let task_id = tasks[0].off_peak_task_id.clone();

    let cancelled = service.cancel_task(&task_id).await.expect("cancel task");
    assert_eq!(cancelled.unwrap().status, OffPeakTaskStatus::Cancelled);
    assert_eq!(
        events.lock().unwrap().clone(),
        vec![(task_id, "cancelled".to_string())]
    );
}

#[tokio::test]
async fn execution_hook_reports_ticket_expired_for_running_then_failed_termination() {
    let temp = TempDir::new("offpeak-hooks-expiry");
    let now = Arc::new(AtomicI64::new(3_100_000));
    let client = FakeClient::new();
    let service = Arc::new(OffPeakTaskService::new(base_options(
        db_path(&temp),
        client.clone(),
        Arc::clone(&now),
    )));
    let events: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    service.set_execution_hook(Some(Arc::new(move |task_id: &str, event: &str| {
        recorded
            .lock()
            .unwrap()
            .push((task_id.to_string(), event.to_string()));
    })));
    let row = service
        .repo()
        .create(
            &OffPeakCreateParams::from_json(&create_params("/hook-run-ws")).unwrap(),
            &CreateTaskOptions {
                server_ticket_id: Some("ticket-run".to_owned()),
                registered_at: Some(3_100_000),
                now: Some(3_100_000),
                ..CreateTaskOptions::default()
            },
        )
        .unwrap();
    service
        .repo()
        .mark_running(
            &row.off_peak_task_id,
            3_100_000,
            Some("conv-hook"),
            None,
            None,
        )
        .unwrap();

    client.push_status(Ok(status_result(
        None,
        vec![("ticket-run", OffPeakTicketState::Expired, None)],
    )));
    service.run_sync_cycle().await;
    assert_eq!(
        events.lock().unwrap().clone(),
        vec![(row.off_peak_task_id.clone(), "ticket_expired".to_string())]
    );
    let running = service.repo().get(&row.off_peak_task_id).unwrap().unwrap();
    assert_eq!(running.status, OffPeakTaskStatus::Running);

    service
        .handle_ticket_expired_during_run(&row.off_peak_task_id, None)
        .await
        .expect("expire during run");
    let events_after = events.lock().unwrap().clone();
    assert_eq!(events_after.len(), 2);
    assert_eq!(
        events_after[1],
        (row.off_peak_task_id.clone(), "failed".to_string())
    );
    let failed = service.repo().get(&row.off_peak_task_id).unwrap().unwrap();
    assert_eq!(failed.status, OffPeakTaskStatus::Failed);
    assert_eq!(
        failed.failure_reason.as_deref(),
        Some("off-peak-ticket-expired")
    );
    assert!(
        failed.settled_at.is_some(),
        "default fake settle must close the terminal ticket"
    );
}

#[tokio::test]
async fn update_running_ticket_cas_only_applies_to_running_rows() {
    let temp = TempDir::new("offpeak-update-ticket");
    let now = Arc::new(AtomicI64::new(3_200_000));
    let service = OffPeakTaskService::new(base_options(
        db_path(&temp),
        FakeClient::new(),
        Arc::clone(&now),
    ));
    let create = |ticket_id: &str| {
        service
            .repo()
            .create(
                &OffPeakCreateParams::from_json(&create_params("/cas-ws")).unwrap(),
                &CreateTaskOptions {
                    server_ticket_id: Some(ticket_id.to_owned()),
                    registered_at: Some(3_200_000),
                    now: Some(3_200_000),
                    ..CreateTaskOptions::default()
                },
            )
            .unwrap()
    };

    let running = create("ticket-old");
    service
        .repo()
        .mark_running(&running.off_peak_task_id, 3_200_000, None, None, None)
        .unwrap();
    let updated = service
        .update_ticket_for_executor(&running.off_peak_task_id, "ticket-new", 3_200_100)
        .expect("update running ticket")
        .expect("updated snapshot");
    assert_eq!(updated["serverTicketId"], json!("ticket-new"));
    let reloaded = service
        .repo()
        .get(&running.off_peak_task_id)
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.server_ticket_id.as_deref(), Some("ticket-new"));

    service
        .repo()
        .mark_terminal(
            &running.off_peak_task_id,
            &MarkTerminalOptions {
                status: OffPeakTaskStatus::Cancelled,
                ended_at: 3_200_200,
                failure_reason: None,
                files_changed: None,
                dispatch_error: None,
                expected: None,
            },
        )
        .unwrap();
    assert!(service
        .update_ticket_for_executor(&running.off_peak_task_id, "ticket-late", 3_200_300)
        .expect("update terminal ticket")
        .is_none());
    let terminal = service
        .repo()
        .get(&running.off_peak_task_id)
        .unwrap()
        .unwrap();
    assert_eq!(terminal.server_ticket_id.as_deref(), Some("ticket-new"));

    let queued = create("ticket-queued");
    assert!(service
        .update_ticket_for_executor(&queued.off_peak_task_id, "ticket-wrong", 3_200_400)
        .expect("update queued ticket")
        .is_none());
    let queued_after = service
        .repo()
        .get(&queued.off_peak_task_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        queued_after.server_ticket_id.as_deref(),
        Some("ticket-queued")
    );
}
