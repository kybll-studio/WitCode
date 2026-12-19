#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value as Json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_rpc::{BoxFuture, ChannelClient, ChannelServer, EventListener, FrameSink, Value};
use witcode_storage::paths::WitcodePaths;
use witcode_worktrees::{
    CreateManagedWorktreeRequest, GitBackendError, GitCreateOptions, ManagedWorktreeInfo,
    NativeGitWorktreeBackend, PruneWorktreesRequest, RemoveManagedWorktreeRequest,
    RemoveManagedWorktreeResult, ResolvedManagedWorktree, ResolvedOrphanWorktree,
    WorktreeGitBackend,
};

pub type TestServer = ChannelServer<String>;

/// Unique temp directory under the system temp dir, removed recursively on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "witcode-worktrees-{prefix}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if std::fs::remove_dir_all(&self.path).is_ok() {
            return;
        }
        make_writable_recursive(&self.path);
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn force_remove_dir(path: &Path) {
    if std::fs::remove_dir_all(path).is_ok() {
        return;
    }
    make_writable_recursive(path);
    let _ = std::fs::remove_dir_all(path);
}

#[allow(clippy::permissions_set_readonly_false)]
fn make_writable_recursive(path: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if metadata.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                make_writable_recursive(&entry.path());
            }
        }
    }
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(path, permissions);
    }
}

pub fn data_paths(root: &Path) -> WitcodePaths {
    WitcodePaths::with_base_dir(root.join("data"))
}

pub fn git_command(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git")
}

pub fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = git_command(dir, args);
    if !output.status.success() {
        panic!(
            "git {:?} failed in {}: stdout={} stderr={}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn configured_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create repo dir");
    run_git(dir, &["init", "-q", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Test User"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    run_git(dir, &["config", "commit.gpgsign", "false"]);
    run_git(dir, &["config", "core.autocrlf", "false"]);
}

/// Creates a real git repository with one commit and returns the HEAD SHA.
pub fn init_repo(dir: &Path) -> String {
    configured_repo(dir);
    std::fs::write(dir.join("hello.txt"), "hello\n").expect("write hello");
    run_git(dir, &["add", "hello.txt"]);
    run_git(dir, &["commit", "-q", "-m", "initial commit"]);
    run_git(dir, &["rev-parse", "HEAD"]).trim().to_owned()
}

/// Creates a real git repository with no commits (unborn HEAD on `main`).
pub fn init_unborn_repo(dir: &Path) {
    configured_repo(dir);
}

pub fn create_project(paths: &WitcodePaths, roots: &[&Path], name: &str) -> String {
    let roots_json: Vec<Json> = roots
        .iter()
        .map(|root| Json::String(root.to_string_lossy().into_owned()))
        .collect();
    let service = witcode_project::project_service::ProjectService::new(paths.clone())
        .expect("open project service");
    let project = service
        .save_project(&json!({ "roots": roots_json, "name": name }))
        .expect("save project");
    project.id
}

pub fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn envelope_new_task(command_id: &str, text: &str) -> Json {
    json!({
        "commandId": command_id,
        "clientId": "test-client",
        "sessionId": null,
        "issuedAt": 1,
        "type": "createSession",
        "payload": {
            "workspaceId": "workspace-1",
            "firstInput": { "text": text }
        }
    })
}

pub fn envelope_new_task_with_session(command_id: &str, session_id: &str, text: &str) -> Json {
    json!({
        "commandId": command_id,
        "clientId": "test-client",
        "sessionId": null,
        "issuedAt": 1,
        "type": "createSession",
        "payload": {
            "workspaceId": "workspace-1",
            "sessionId": session_id,
            "firstInput": { "text": text }
        }
    })
}

pub fn envelope_fork(command_id: &str, parent_session_id: &str) -> Json {
    json!({
        "commandId": command_id,
        "clientId": "test-client",
        "sessionId": parent_session_id,
        "issuedAt": 1,
        "type": "forkAssistant",
        "baseRevision": 1,
        "baseLogEpoch": "epoch-1",
        "payload": {
            "target": { "turnId": "turn-1", "rowId": "row-1" }
        }
    })
}

/// Captures event values as JSON for assertions.
#[derive(Clone, Default)]
pub struct EventLog {
    inner: Arc<Mutex<Vec<Json>>>,
}

impl EventLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn listener(&self) -> EventListener {
        let log = self.clone();
        Arc::new(move |value: Value| {
            let json = witcode_worktrees::wire::value_to_json(&value);
            log.inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(json);
        })
    }

    pub fn values(&self) -> Vec<Json> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn last(&self) -> Option<Json> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last()
            .cloned()
    }
}

pub async fn wait_until<F: FnMut() -> bool>(timeout_ms: u64, mut predicate: F) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if predicate() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out after {timeout_ms}ms waiting for condition");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_for_true<F, Fut>(timeout_ms: u64, mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if predicate().await {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out after {timeout_ms}ms waiting for async condition");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_for_event<F: Fn(&Json) -> bool>(
    log: &EventLog,
    timeout_ms: u64,
    predicate: F,
) -> Json {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Some(found) = log.values().into_iter().find(|value| predicate(value)) {
            return found;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for event; captured={:?}", log.values());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_for_settlement(log: &EventLog) -> Json {
    wait_for_event(log, 30_000, |value| value.get("outcome").is_some()).await
}

pub async fn wait_for_failed_creation(creations: &EventLog, creation_id: &str) -> Json {
    let id = creation_id.to_owned();
    wait_for_event(creations, 30_000, move |snapshot| {
        snapshot.as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item.get("id").and_then(Json::as_str) == Some(id.as_str())
                    && item.get("phase").and_then(Json::as_str) == Some("failed")
            })
        })
    })
    .await;
    let values = creations.values();
    for snapshot in values.into_iter().rev() {
        if let Some(items) = snapshot.as_array() {
            if let Some(item) = items
                .iter()
                .find(|item| item.get("id").and_then(Json::as_str) == Some(creation_id))
            {
                return item.clone();
            }
        }
    }
    panic!("failed creation record not found");
}

/// In-memory repository seeded for orchestration tests.
pub fn memory_project(
    repo_path: &Path,
    project_id: &str,
    name: &str,
) -> witcode_worktrees::WorktreeProject {
    witcode_worktrees::WorktreeProject {
        id: project_id.to_owned(),
        name: name.to_owned(),
        roots: vec![witcode_worktrees::WorktreeProjectRoot {
            root_path: path_string(repo_path),
            position: 0,
            is_primary: true,
        }],
    }
}

// ── Channel harness ───────────────────────────────────────────────────────────

/// Wires a Rust `ChannelClient` and `ChannelServer` through two async frame queues.
pub struct Harness {
    pub client: ChannelClient,
    pub server: TestServer,
    tasks: Vec<JoinHandle<()>>,
}

impl Harness {
    pub async fn new() -> Self {
        let (client_to_server_tx, mut client_to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = client_to_server_tx.send(frame);
        });
        let client = ChannelClient::new(client_sink);

        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = server_to_client_tx.send(frame);
        });
        let server = ChannelServer::<String>::with_options(
            server_sink,
            "test-ctx".to_owned(),
            Duration::from_secs(10),
            false,
        );

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                if let Err(error) = server_for_pump.handle_message(&frame) {
                    eprintln!("harness server decode error: {error}");
                }
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                if let Err(error) = client_for_pump.handle_message(&frame) {
                    eprintln!("harness client decode error: {error}");
                }
            }
        });

        client
            .wait_initialized()
            .await
            .expect("client should receive Initialize");

        Self {
            client,
            server,
            tasks: vec![server_pump, client_pump],
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

pub fn rpc_error_message(error: &witcode_rpc::Error) -> String {
    error.message()
}

// ── Gated backend wrapper ─────────────────────────────────────────────────────

pub struct Hold {
    pub entered: Arc<tokio::sync::Notify>,
    pub release: Arc<tokio::sync::Notify>,
}

impl Hold {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        })
    }

    pub async fn wait_entered(&self) {
        tokio::time::timeout(Duration::from_secs(20), self.entered.notified())
            .await
            .expect("backend operation should reach the hold gate");
    }

    pub fn release(&self) {
        self.release.notify_one();
    }
}

/// Wraps the real native git backend and optionally blocks `create` / `remove`
/// until the test releases a gate (for testing in-progress states).
pub struct ControlledGitBackend {
    inner: NativeGitWorktreeBackend,
    create_hold: Option<Arc<Hold>>,
    remove_hold: Option<Arc<Hold>>,
}

impl ControlledGitBackend {
    pub fn new(paths: &WitcodePaths) -> Self {
        Self {
            inner: NativeGitWorktreeBackend::from_paths(paths),
            create_hold: None,
            remove_hold: None,
        }
    }

    pub fn with_create_hold(mut self, hold: Arc<Hold>) -> Self {
        self.create_hold = Some(hold);
        self
    }

    pub fn with_remove_hold(mut self, hold: Arc<Hold>) -> Self {
        self.remove_hold = Some(hold);
        self
    }
}

impl WorktreeGitBackend for ControlledGitBackend {
    fn scan<'a>(
        &'a self,
        source_paths: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<ManagedWorktreeInfo>, GitBackendError>> {
        self.inner.scan(source_paths)
    }

    fn create<'a>(
        &'a self,
        request: &'a CreateManagedWorktreeRequest,
        options: &'a GitCreateOptions,
    ) -> BoxFuture<'a, Result<witcode_worktrees::CreateManagedWorktreeResult, GitBackendError>>
    {
        let hold = self.create_hold.clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.entered.notify_one();
                hold.release.notified().await;
            }
            self.inner.create(request, options).await
        })
    }

    fn remove<'a>(
        &'a self,
        request: &'a RemoveManagedWorktreeRequest,
    ) -> BoxFuture<'a, Result<RemoveManagedWorktreeResult, GitBackendError>> {
        let hold = self.remove_hold.clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.entered.notify_one();
                hold.release.notified().await;
            }
            self.inner.remove(request).await
        })
    }

    fn prune<'a>(
        &'a self,
        request: &'a PruneWorktreesRequest,
    ) -> BoxFuture<'a, Result<(), GitBackendError>> {
        self.inner.prune(request)
    }

    fn list_start_refs<'a>(
        &'a self,
        source_path: &'a str,
    ) -> BoxFuture<'a, Result<Option<witcode_worktrees::ManagedWorktreeStartRefs>, GitBackendError>>
    {
        self.inner.list_start_refs(source_path)
    }

    fn is_dirty<'a>(
        &'a self,
        worktree_root: &'a str,
    ) -> BoxFuture<'a, Result<Option<bool>, GitBackendError>> {
        self.inner.is_dirty(worktree_root)
    }

    fn resolve_managed_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedManagedWorktree>, GitBackendError>> {
        self.inner.resolve_managed_worktree(path)
    }

    fn resolve_orphan_worktree<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedOrphanWorktree>, GitBackendError>> {
        self.inner.resolve_orphan_worktree(path)
    }
}

/// Counts invocations for hooks.
#[derive(Clone, Default)]
pub struct Counter(Arc<AtomicUsize>);

impl Counter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn increment(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    pub fn value(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// Collects `reportActivity` JSON snapshots.
#[derive(Clone, Default)]
pub struct ActivityHistory {
    inner: Arc<Mutex<Vec<Json>>>,
}

impl ActivityHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reporter(
        &self,
    ) -> impl Fn(&[witcode_worktrees::ManagedWorktreeActivity]) + Send + Sync + 'static {
        let history = self.clone();
        move |activities: &[witcode_worktrees::ManagedWorktreeActivity]| {
            let json = serde_json::to_value(activities).unwrap_or(Json::Null);
            history
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(json);
        }
    }

    pub fn values(&self) -> Vec<Json> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Helper that waits for a newly started creation to settle and returns the settlement.
pub async fn start_new_task_and_settle(
    services: &witcode_worktrees::ManagedWorktreeServices,
    settle_log: &EventLog,
    workspace_path: &str,
    project_id: &str,
    command_id: &str,
    text: &str,
) -> (String, Json) {
    let started = services
        .worktrees
        .start_new_task(witcode_worktrees::StartNewTaskParams {
            workspace_path: workspace_path.to_owned(),
            workspace_identity: None,
            start_ref: None,
            project_id: project_id.to_owned(),
            envelope: envelope_new_task(command_id, text),
        })
        .await
        .expect("startNewTask should not reject");
    let creation_id = match started {
        witcode_worktrees::StartManagedWorktreeCreationResult::Ok { creation_id } => creation_id,
        other => panic!("expected ok start result, got {other:?}"),
    };
    let settlement = wait_for_settlement(settle_log).await;
    (creation_id, settlement)
}
