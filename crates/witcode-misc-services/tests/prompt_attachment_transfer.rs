mod common;

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    args, direct_listen_error, error_message, expect_no_event, recv_event, to_json, Harness,
    TempDir,
};
use serde_json::{json, Value as Json};
use tokio::sync::Notify;
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    register_prompt_attachment_transfer_channel, PromptAttachmentRemoteBackend,
    PromptAttachmentScope, PromptAttachmentStageParams, PromptAttachmentTransferChannel,
    PromptAttachmentTransferService, PromptAttachmentTransferServiceOptions,
    PromptAttachmentUploadHandle, PromptAttachmentUploadMetadata, ServiceError, ServiceResult,
};
use witcode_rpc::Value;
use witcode_shared::channels::service_channels::PROMPT_ATTACHMENT_TRANSFER;

type RecordedChunk = (String, u64, u64, Vec<u8>);

struct BackendInner {
    begins: Mutex<Vec<(PromptAttachmentUploadMetadata, i64)>>,
    chunks: Mutex<Vec<RecordedChunk>>,
    committed: Mutex<Vec<(String, i64)>>,
    aborted: Mutex<Vec<String>>,
    cleaned: Mutex<Vec<String>>,
    next_id: AtomicU64,
    block_chunks: AtomicBool,
    fail_chunk_index: AtomicI64,
    fail_commit: AtomicBool,
    fail_cleanup: AtomicBool,
    empty_ref: AtomicBool,
    block_called: Notify,
}

#[derive(Clone)]
struct FakeBackend {
    inner: Arc<BackendInner>,
}

impl FakeBackend {
    fn new() -> Self {
        Self {
            inner: Arc::new(BackendInner {
                begins: Mutex::new(Vec::new()),
                chunks: Mutex::new(Vec::new()),
                committed: Mutex::new(Vec::new()),
                aborted: Mutex::new(Vec::new()),
                cleaned: Mutex::new(Vec::new()),
                next_id: AtomicU64::new(0),
                block_chunks: AtomicBool::new(false),
                fail_chunk_index: AtomicI64::new(-1),
                fail_commit: AtomicBool::new(false),
                fail_cleanup: AtomicBool::new(false),
                empty_ref: AtomicBool::new(false),
                block_called: Notify::new(),
            }),
        }
    }

    fn begins(&self) -> Vec<(PromptAttachmentUploadMetadata, i64)> {
        self.inner.begins.lock().unwrap().clone()
    }

    fn chunks(&self) -> Vec<RecordedChunk> {
        self.inner.chunks.lock().unwrap().clone()
    }

    fn committed(&self) -> Vec<(String, i64)> {
        self.inner.committed.lock().unwrap().clone()
    }

    fn aborted(&self) -> Vec<String> {
        self.inner.aborted.lock().unwrap().clone()
    }

    fn cleaned(&self) -> Vec<String> {
        self.inner.cleaned.lock().unwrap().clone()
    }

    fn set_block_chunks(&self, block: bool) {
        self.inner.block_chunks.store(block, Ordering::SeqCst);
    }

    fn set_fail_chunk_index(&self, index: i64) {
        self.inner.fail_chunk_index.store(index, Ordering::SeqCst);
    }

    fn set_fail_commit(&self, fail: bool) {
        self.inner.fail_commit.store(fail, Ordering::SeqCst);
    }

    fn set_fail_cleanup(&self, fail: bool) {
        self.inner.fail_cleanup.store(fail, Ordering::SeqCst);
    }

    fn set_empty_ref(&self, empty: bool) {
        self.inner.empty_ref.store(empty, Ordering::SeqCst);
    }
}

impl PromptAttachmentRemoteBackend for FakeBackend {
    fn begin_upload(
        &self,
        metadata: PromptAttachmentUploadMetadata,
        total_bytes: i64,
    ) -> StaticFuture<ServiceResult<PromptAttachmentUploadHandle>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let next = inner.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            inner.begins.lock().unwrap().push((metadata, total_bytes));
            Ok(PromptAttachmentUploadHandle {
                upload_id: format!("upload-{next}"),
            })
        })
    }

    fn upload_chunk(
        &self,
        upload_id: String,
        chunk_index: u64,
        offset: u64,
        data: Vec<u8>,
    ) -> StaticFuture<ServiceResult<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner
                .chunks
                .lock()
                .unwrap()
                .push((upload_id, chunk_index, offset, data));
            if inner.fail_chunk_index.load(Ordering::SeqCst) == chunk_index as i64 {
                return Err(ServiceError::new("chunk failed"));
            }
            if inner.block_chunks.load(Ordering::SeqCst) {
                inner.block_called.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    }

    fn commit_upload(
        &self,
        upload_id: String,
        total_bytes: i64,
    ) -> StaticFuture<ServiceResult<String>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner
                .committed
                .lock()
                .unwrap()
                .push((upload_id.clone(), total_bytes));
            if inner.fail_commit.load(Ordering::SeqCst) {
                return Err(ServiceError::new("commit failed"));
            }
            if inner.empty_ref.load(Ordering::SeqCst) {
                return Ok(String::new());
            }
            let suffix = upload_id.strip_prefix("upload-").unwrap_or("0");
            Ok(format!("remote-ref-{suffix}"))
        })
    }

    fn abort_upload(&self, upload_id: String) -> StaticFuture<ServiceResult<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.aborted.lock().unwrap().push(upload_id);
            Ok(())
        })
    }

    fn cleanup_ref(&self, ref_path: String) -> StaticFuture<ServiceResult<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.cleaned.lock().unwrap().push(ref_path);
            if inner.fail_cleanup.load(Ordering::SeqCst) {
                return Err(ServiceError::new("cleanup failed"));
            }
            Ok(())
        })
    }
}

fn stage_json(operation_id: &str, local_path: &str, size_bytes: Option<i64>) -> Json {
    let mut value = json!({
        "operationId": operation_id,
        "sessionId": "sess-1",
        "workspacePath": "/workspace",
        "localPath": local_path,
        "fileName": "photo.png",
        "mime": "image/png"
    });
    if let Some(size) = size_bytes {
        value["sizeBytes"] = json!(size);
    }
    value
}

fn read_state(state_dir: &std::path::Path) -> Json {
    let raw = std::fs::read_to_string(state_dir.join("transfers.json")).expect("state file");
    serde_json::from_str(&raw).expect("state json")
}

#[tokio::test]
async fn local_stage_adopt_cancel_cleanup_and_dispose() {
    let temp = TempDir::new("attachment-local");
    let file = temp.join("photo.png");
    std::fs::write(&file, b"1234567").unwrap();
    let file_text = file.to_string_lossy().into_owned();
    let state_dir = temp.join("state");
    let service = Arc::new(PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(state_dir.clone()).with_now(Arc::new(|| 1_500)),
    ));
    let harness = Harness::new().await;
    register_prompt_attachment_transfer_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(PROMPT_ATTACHMENT_TRANSFER);
    let mut events = channel
        .listen("onDynamicProgress", Value::String("op-local".to_owned()))
        .await
        .expect("listen progress");

    // Local zero-copy staging: no fabricated progress, byte size from file metadata.
    let staged = to_json(
        &channel
            .call(
                "stage",
                args(vec![stage_json("op-local", &file_text, None)]),
            )
            .await
            .expect("stage local"),
    );
    assert_eq!(staged["operationId"], json!("op-local"));
    assert_eq!(staged["ref"], json!(file_text));
    assert_eq!(staged["bytes"], json!(7));
    assert_eq!(staged["staged"], json!(false));
    let state = read_state(&state_dir);
    assert_eq!(state["transfers"]["op-local"]["staged"], json!(false));
    assert_eq!(state["transfers"]["op-local"]["refPath"], json!(file_text));
    assert_eq!(state["transfers"]["op-local"]["phase"], json!("local"));
    assert!(expect_no_event(&mut events, Duration::from_millis(120)).await);

    // Declared sizeBytes wins when positive.
    let staged = to_json(
        &channel
            .call(
                "stage",
                args(vec![stage_json("op-sized", &file_text, Some(42))]),
            )
            .await
            .expect("stage sized"),
    );
    assert_eq!(staged["bytes"], json!(42));

    // Adopt removes tracking state but keeps the local file and remote ref.
    let adopted = channel
        .call("adopt", args(vec![json!("op-local")]))
        .await
        .expect("adopt");
    assert!(matches!(adopted, Value::Undefined));
    let state = read_state(&state_dir);
    assert!(state["transfers"].get("op-local").is_none());
    assert!(file.exists());
    channel
        .call("adopt", args(vec![json!("op-local")]))
        .await
        .expect("adopt missing id is a no-op");

    // Cancel (also exposed as cleanup) removes tracking state without touching the file.
    channel
        .call("cancel", args(vec![json!("op-sized")]))
        .await
        .expect("cancel");
    assert!(file.exists());
    assert!(read_state(&state_dir)["transfers"]
        .get("op-sized")
        .is_none());
    assert!(expect_no_event(&mut events, Duration::from_millis(80)).await);

    let staged = to_json(
        &channel
            .call(
                "stage",
                args(vec![stage_json("op-cleanup", &file_text, Some(1))]),
            )
            .await
            .expect("stage cleanup"),
    );
    assert_eq!(staged["bytes"], json!(1));
    channel
        .call("cleanup", args(vec![json!("op-cleanup")]))
        .await
        .expect("cleanup");
    assert!(read_state(&state_dir)["transfers"]
        .get("op-cleanup")
        .is_none());
    assert!(file.exists());

    // Stale cleanup removes persisted local records and leaves local files intact.
    channel
        .call("stage", args(vec![stage_json("op-a", &file_text, Some(1))]))
        .await
        .expect("stage a");
    channel
        .call("stage", args(vec![stage_json("op-b", &file_text, Some(1))]))
        .await
        .expect("stage b");
    let removed = service.cleanup_stale().await.expect("cleanup stale");
    assert_eq!(removed, 2);
    assert!(read_state(&state_dir)["transfers"]
        .as_object()
        .unwrap()
        .is_empty());
    assert!(file.exists());

    // Persisted state is reloaded by a fresh service instance.
    channel
        .call(
            "stage",
            args(vec![stage_json("op-persist", &file_text, Some(1))]),
        )
        .await
        .expect("stage persist");
    let reloaded = PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(state_dir.clone()),
    );
    assert_eq!(reloaded.cleanup_stale().await.expect("reloaded cleanup"), 1);

    // Argument validation and unknown method/event errors.
    let error = channel
        .call("adopt", args(vec![json!(5)]))
        .await
        .expect_err("bad arg");
    assert!(!error_message(&error).is_empty());
    let error = channel
        .call("stage", args(vec![json!({ "operationId": "x" })]))
        .await
        .expect_err("missing fields");
    assert!(error_message(&error).contains("required"));
    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct_channel = PromptAttachmentTransferChannel::new(Arc::clone(&service));
    let error = direct_listen_error(&direct_channel, "onOther", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onOther");
    let error = direct_listen_error(&direct_channel, "onDynamicProgress", Value::Undefined);
    assert_eq!(error_message(&error), "operationId must be a string");
    let error = direct_listen_error(
        &direct_channel,
        "onDynamicProgress",
        Value::Array(vec![Value::Int(1)]),
    );
    assert_eq!(error_message(&error), "operationId must be a string");

    // Disposal rejects further stages and clears persisted state.
    service.dispose_all().await;
    assert!(service.is_disposed());
    let error = channel
        .call(
            "stage",
            args(vec![stage_json("op-late", &file_text, Some(1))]),
        )
        .await
        .expect_err("disposed stage");
    assert_eq!(error_message(&error), "Attachment transfer is disposed");
}

#[tokio::test]
async fn remote_stage_chunks_progress_persistence_and_cleanup() {
    let temp = TempDir::new("attachment-remote");
    let file = temp.join("photo.png");
    std::fs::write(&file, b"abcdefg").unwrap();
    let file_text = file.to_string_lossy().into_owned();
    let state_dir = temp.join("state");
    let backend = Arc::new(FakeBackend::new());
    let service = Arc::new(PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(state_dir.clone())
            .with_backend(backend.clone())
            .with_chunk_size(3)
            .with_progress_min_interval_ms(0)
            .with_now(Arc::new(|| 5_000)),
    ));
    let harness = Harness::new().await;
    register_prompt_attachment_transfer_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(PROMPT_ATTACHMENT_TRANSFER);

    let mut events = channel
        .listen("onDynamicProgress", Value::String("op-1".to_owned()))
        .await
        .expect("listen op-1");
    let mut params = stage_json("op-1", &file_text, Some(5));
    params["workspaceIdentity"] = json!("  ident-1  ");
    params["remoteSessionId"] = json!("remote-1");
    let staged = to_json(
        &channel
            .call("stage", args(vec![params.clone()]))
            .await
            .expect("remote stage"),
    );
    assert_eq!(
        staged,
        json!({
            "operationId": "op-1",
            "ref": "remote-ref-1",
            "bytes": 7,
            "staged": true
        })
    );

    let begins = backend.begins();
    assert_eq!(begins.len(), 1);
    let (metadata, total) = &begins[0];
    assert_eq!(total, &7);
    assert_eq!(metadata.operation_id, "op-1");
    assert_eq!(metadata.session_id, "sess-1");
    assert_eq!(metadata.workspace_path, "/workspace");
    assert_eq!(metadata.workspace_identity.as_deref(), Some("  ident-1  "));
    assert_eq!(metadata.remote_session_id.as_deref(), Some("remote-1"));
    assert_eq!(metadata.local_path, file_text);
    assert_eq!(metadata.file_name, "photo.png");
    assert_eq!(metadata.mime, "image/png");
    assert_eq!(metadata.size_bytes, Some(5));
    assert_eq!(metadata.kind, "image");
    assert_eq!(metadata.workspace_key, "ident-1");
    assert_eq!(metadata.trace_id, "ident-1\0remote-1\0op-1");

    let chunks = backend.chunks();
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].0, "upload-1");
    assert_eq!((chunks[0].1, chunks[0].2), (0, 0));
    assert_eq!(chunks[0].3, b"abc");
    assert_eq!((chunks[1].1, chunks[1].2), (1, 3));
    assert_eq!(chunks[1].3, b"def");
    assert_eq!((chunks[2].1, chunks[2].2), (2, 6));
    assert_eq!(chunks[2].3, b"g");
    assert_eq!(backend.committed(), vec![("upload-1".to_owned(), 7)]);

    let mut progress = Vec::new();
    for _ in 0..5 {
        progress.push(recv_event(&mut events).await);
    }
    assert!(expect_no_event(&mut events, Duration::from_millis(60)).await);
    let phases: Vec<&str> = progress
        .iter()
        .map(|event| event["phase"].as_str().unwrap())
        .collect();
    assert_eq!(
        phases,
        vec![
            "uploading",
            "uploading",
            "uploading",
            "committing",
            "complete"
        ]
    );
    let uploaded: Vec<i64> = progress
        .iter()
        .map(|event| event["uploadedBytes"].as_i64().unwrap())
        .collect();
    assert_eq!(uploaded, vec![3, 6, 7, 7, 7]);
    for event in &progress {
        assert_eq!(event["operationId"], json!("op-1"));
        assert_eq!(event["totalBytes"], json!(7));
    }

    let state = read_state(&state_dir);
    assert_eq!(state["transfers"]["op-1"]["staged"], json!(true));
    assert_eq!(state["transfers"]["op-1"]["phase"], json!("committed"));
    assert_eq!(state["transfers"]["op-1"]["refPath"], json!("remote-ref-1"));
    assert_eq!(state["transfers"]["op-1"]["uploadId"], json!("upload-1"));

    // Adopt removes the record but never cleans up the committed remote ref.
    channel
        .call("adopt", args(vec![json!("op-1")]))
        .await
        .expect("adopt remote");
    assert!(read_state(&state_dir)["transfers"].get("op-1").is_none());
    assert!(backend.cleaned().is_empty());

    // Second operation with text mime and no workspace identity.
    let mut op2_events = channel
        .listen("onDynamicProgress", Value::String("op-2".to_owned()))
        .await
        .expect("listen op-2");
    let mut op2_params = stage_json("op-2", &file_text, None);
    op2_params["workspacePath"] = json!("/ws2");
    op2_params["mime"] = json!("text/plain");
    let staged = to_json(
        &channel
            .call("stage", args(vec![op2_params]))
            .await
            .expect("stage op-2"),
    );
    assert_eq!(staged["ref"], json!("remote-ref-2"));
    assert_eq!(staged["bytes"], json!(7));
    let begins = backend.begins();
    let (metadata, _) = begins.last().unwrap();
    assert_eq!(metadata.kind, "file");
    assert_eq!(metadata.workspace_key, "/ws2");
    assert_eq!(metadata.trace_id, "/ws2\0\0op-2");
    for _ in 0..5 {
        let _ = recv_event(&mut op2_events).await;
    }

    // cleanup emits canceled(0,total) and cleans up the remote ref.
    let cleaned = channel
        .call("cleanup", args(vec![json!("op-2")]))
        .await
        .expect("cleanup op-2");
    assert!(matches!(cleaned, Value::Undefined));
    let canceled = recv_event(&mut op2_events).await;
    assert_eq!(
        canceled,
        json!({
            "operationId": "op-2",
            "phase": "canceled",
            "uploadedBytes": 0,
            "totalBytes": 7
        })
    );
    assert!(backend.cleaned().contains(&"remote-ref-2".to_owned()));
    assert!(read_state(&state_dir)["transfers"].get("op-2").is_none());
    assert!(expect_no_event(&mut op2_events, Duration::from_millis(60)).await);

    // Cleanup of an unknown operation id is a silent no-op.
    channel
        .call("cleanup", args(vec![json!("op-missing")]))
        .await
        .expect("cleanup missing");

    // Re-staging the same operation id cleans up the previously staged ref.
    channel
        .call("stage", args(vec![stage_json("op-4", &file_text, None)]))
        .await
        .expect("stage op-4 first");
    let staged = to_json(
        &channel
            .call("stage", args(vec![stage_json("op-4", &file_text, None)]))
            .await
            .expect("stage op-4 replace"),
    );
    let replaced_ref = staged["ref"].as_str().unwrap().to_owned();
    assert!(replaced_ref.starts_with("remote-ref-"));
    assert!(backend.cleaned().iter().any(|path| path == "remote-ref-3"));
    let state = read_state(&state_dir);
    assert_eq!(state["transfers"]["op-4"]["refPath"], json!(replaced_ref));

    // Backend chunk failure removes state, aborts upload and surfaces the error.
    let mut fail_events = channel
        .listen("onDynamicProgress", Value::String("op-fail".to_owned()))
        .await
        .expect("listen fail");
    backend.set_fail_chunk_index(1);
    let error = channel
        .call("stage", args(vec![stage_json("op-fail", &file_text, None)]))
        .await
        .expect_err("chunk failure");
    assert_eq!(error_message(&error), "chunk failed");
    backend.set_fail_chunk_index(-1);
    assert!(read_state(&state_dir)["transfers"].get("op-fail").is_none());
    assert!(!backend.aborted().is_empty());
    // The first chunk succeeded before the failure, so its progress event is emitted;
    // the failure itself must not fabricate a complete/canceled event.
    let progress_before_failure = recv_event(&mut fail_events).await;
    assert_eq!(
        progress_before_failure,
        json!({
            "operationId": "op-fail",
            "phase": "uploading",
            "uploadedBytes": 3,
            "totalBytes": 7
        })
    );
    assert!(expect_no_event(&mut fail_events, Duration::from_millis(60)).await);

    // Commit failure aborts the upload and surfaces the commit error.
    backend.set_fail_commit(true);
    let error = channel
        .call(
            "stage",
            args(vec![stage_json("op-commit-fail", &file_text, None)]),
        )
        .await
        .expect_err("commit failure");
    assert_eq!(error_message(&error), "commit failed");
    backend.set_fail_commit(false);
    assert!(read_state(&state_dir)["transfers"]
        .get("op-commit-fail")
        .is_none());

    // Empty committed path is rejected instead of faking success.
    backend.set_empty_ref(true);
    let error = channel
        .call(
            "stage",
            args(vec![stage_json("op-empty-ref", &file_text, None)]),
        )
        .await
        .expect_err("empty ref");
    assert_eq!(
        error_message(&error),
        "Remote attachment staging returned no path"
    );
    backend.set_empty_ref(false);
    assert!(read_state(&state_dir)["transfers"]
        .get("op-empty-ref")
        .is_none());

    // Missing local file fails before uploading.
    let error = channel
        .call(
            "stage",
            args(vec![stage_json(
                "op-missing-file",
                "/definitely/missing",
                None,
            )]),
        )
        .await
        .expect_err("missing local file");
    assert!(!error_message(&error).is_empty());
    assert!(read_state(&state_dir)["transfers"]
        .get("op-missing-file")
        .is_none());
}

#[tokio::test]
async fn remote_cancel_during_upload_scope_and_stale_cleanup() {
    let temp = TempDir::new("attachment-cancel");
    let file = temp.join("photo.png");
    std::fs::write(&file, b"abcdefg").unwrap();
    let file_text = file.to_string_lossy().into_owned();
    let state_dir = temp.join("state");
    let backend = Arc::new(FakeBackend::new());
    backend.set_block_chunks(true);
    let service = Arc::new(PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(state_dir.clone())
            .with_backend(backend.clone())
            .with_chunk_size(3)
            .with_now(Arc::new(|| 7_000)),
    ));
    let harness = Harness::new().await;
    register_prompt_attachment_transfer_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(PROMPT_ATTACHMENT_TRANSFER);
    let mut events = channel
        .listen("onDynamicProgress", Value::String("op-cancel".to_owned()))
        .await
        .expect("listen cancel");
    // Flush the EventListen frame through the server before driving the service directly.
    let _ = channel.call("nope", args(vec![])).await;

    let params =
        PromptAttachmentStageParams::from_json(&stage_json("op-cancel", &file_text, None)).unwrap();
    let service_for_stage = Arc::clone(&service);
    let stage_task = tokio::spawn(async move { service_for_stage.stage(params).await });
    tokio::time::timeout(
        Duration::from_secs(2),
        backend.inner.block_called.notified(),
    )
    .await
    .expect("upload_chunk should start");

    // While the chunk is in flight the record is persisted with the upload id.
    let state = read_state(&state_dir);
    assert_eq!(
        state["transfers"]["op-cancel"]["uploadId"],
        json!("upload-1")
    );
    assert_eq!(state["transfers"]["op-cancel"]["phase"], json!("uploading"));

    let canceled = channel
        .call("cancel", args(vec![json!("op-cancel")]))
        .await
        .expect("cancel in flight");
    assert!(matches!(canceled, Value::Undefined));
    let error = stage_task.await.unwrap().expect_err("stage aborted");
    assert_eq!(error.name, "AbortError");
    assert_eq!(error.message, "Remote attachment transfer canceled");

    let event = recv_event(&mut events).await;
    assert_eq!(
        event,
        json!({
            "operationId": "op-cancel",
            "phase": "canceled",
            "uploadedBytes": 0,
            "totalBytes": 7
        })
    );
    assert!(expect_no_event(&mut events, Duration::from_millis(80)).await);
    assert_eq!(backend.aborted(), vec!["upload-1".to_owned()]);
    assert!(backend.cleaned().is_empty());
    assert!(read_state(&state_dir)["transfers"]
        .get("op-cancel")
        .is_none());

    // Scope guarding rejects mismatched workspace/session identities.
    backend.set_block_chunks(false);
    let scope_dir = temp.join("state-scope");
    let scoped = Arc::new(PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(scope_dir.clone())
            .with_backend(backend.clone())
            .with_scope(PromptAttachmentScope {
                workspace_path: "/scoped".to_owned(),
                workspace_identity: Some("scope-id".to_owned()),
                remote_session_id: Some("remote-scope".to_owned()),
            }),
    ));
    let scoped_harness = Harness::new().await;
    register_prompt_attachment_transfer_channel(&scoped_harness.server, Arc::clone(&scoped));
    let scoped_channel = scoped_harness.channel(PROMPT_ATTACHMENT_TRANSFER);
    let mut mismatched = stage_json("op-scope", &file_text, None);
    mismatched["workspacePath"] = json!("/other");
    let error = scoped_channel
        .call("stage", args(vec![mismatched]))
        .await
        .expect_err("scope mismatch");
    assert_eq!(error_message(&error), "Remote attachment scope mismatch");
    let mut matched = stage_json("op-scope", &file_text, None);
    matched["workspacePath"] = json!("/scoped");
    matched["workspaceIdentity"] = json!("scope-id");
    matched["remoteSessionId"] = json!("remote-scope");
    let staged = to_json(
        &scoped_channel
            .call("stage", args(vec![matched]))
            .await
            .expect("scoped stage"),
    );
    assert_eq!(staged["staged"], json!(true));

    // Stale staged refs persisted by a previous service instance are cleaned up.
    let stale_service = PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(scope_dir.clone())
            .with_backend(backend.clone()),
    );
    let cleaned_count = stale_service.cleanup_stale().await.expect("stale cleanup");
    assert_eq!(cleaned_count, 1);
    assert!(backend
        .cleaned()
        .contains(&staged["ref"].as_str().unwrap().to_owned()));
    assert!(read_state(&scope_dir)["transfers"]
        .as_object()
        .unwrap()
        .is_empty());

    // A stale in-progress record is aborted via its upload id.
    let partial_dir = temp.join("state-partial");
    std::fs::create_dir_all(&partial_dir).unwrap();
    std::fs::write(
        partial_dir.join("transfers.json"),
        json!({
            "transfers": {
                "op-partial": {
                    "operationId": "op-partial",
                    "sessionId": "s",
                    "workspacePath": "/w",
                    "localPath": "/tmp/x",
                    "fileName": "x",
                    "mime": "text/plain",
                    "bytes": 10,
                    "staged": false,
                    "uploadId": "u-stale",
                    "phase": "uploading",
                    "generation": 1,
                    "createdAt": 1,
                    "updatedAt": 1
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let partial_service = PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(partial_dir.clone())
            .with_backend(backend.clone()),
    );
    let aborted_before = backend.aborted().len();
    assert_eq!(partial_service.cleanup_stale().await.unwrap(), 1);
    assert_eq!(backend.aborted().len(), aborted_before + 1);
    assert_eq!(backend.aborted().last().unwrap(), "u-stale");

    // Cleanup failures keep the stale record; retrying after recovery removes it.
    let keep_dir = temp.join("state-keep");
    std::fs::create_dir_all(&keep_dir).unwrap();
    std::fs::write(
        keep_dir.join("transfers.json"),
        json!({
            "transfers": {
                "op-keep": {
                    "operationId": "op-keep",
                    "sessionId": "s",
                    "workspacePath": "/w",
                    "localPath": "/tmp/x",
                    "fileName": "x",
                    "mime": "text/plain",
                    "bytes": 10,
                    "staged": true,
                    "refPath": "remote-keep",
                    "phase": "committed",
                    "generation": 1,
                    "createdAt": 1,
                    "updatedAt": 1
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    backend.set_fail_cleanup(true);
    let keep_service = PromptAttachmentTransferService::with_options(
        PromptAttachmentTransferServiceOptions::new(keep_dir.clone()).with_backend(backend.clone()),
    );
    assert_eq!(keep_service.cleanup_stale().await.unwrap(), 0);
    assert!(read_state(&keep_dir)["transfers"].get("op-keep").is_some());
    backend.set_fail_cleanup(false);
    assert_eq!(keep_service.cleanup_stale().await.unwrap(), 1);

    // dispose_all cancels active state, cleans committed refs and rejects new stages.
    let staged = to_json(
        &channel
            .call(
                "stage",
                args(vec![stage_json("op-dispose", &file_text, None)]),
            )
            .await
            .expect("stage dispose"),
    );
    let disposed_ref = staged["ref"].as_str().unwrap().to_owned();
    service.dispose_all().await;
    assert!(backend.cleaned().contains(&disposed_ref));
    assert!(read_state(&state_dir)["transfers"]
        .as_object()
        .unwrap()
        .is_empty());
    let error = channel
        .call(
            "stage",
            args(vec![stage_json("op-after", &file_text, None)]),
        )
        .await
        .expect_err("stage after dispose");
    assert_eq!(error_message(&error), "Attachment transfer is disposed");
}

#[test]
fn stage_params_parse_and_defaults() {
    let parsed = PromptAttachmentStageParams::from_json(&json!({
        "operationId": "op",
        "sessionId": "s",
        "workspacePath": "/w",
        "localPath": "/tmp/f",
        "fileName": "f",
        "mime": "text/plain",
        "sizeBytes": 12.9
    }))
    .expect("parse");
    assert_eq!(parsed.size_bytes, Some(12));
    assert!(parsed.workspace_identity.is_none());
    assert!(parsed.remote_session_id.is_none());
    assert!(PromptAttachmentStageParams::from_json(&json!({})).is_err());
    assert!(PromptAttachmentStageParams::from_json(&json!({
        "operationId": "op",
        "sessionId": "s",
        "workspacePath": "/w",
        "localPath": "/tmp/f",
        "fileName": "f",
        "mime": "text/plain",
        "sizeBytes": "big"
    }))
    .is_err());
}
