#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as Json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_project::db::{write_transaction, SharedDb};
use witcode_project::{value_to_json, ProjectHost};
use witcode_rpc::{
    ChannelClient, ChannelServer, Error, FrameSink, ServerChannel, Subscription, Value,
};
use witcode_storage::paths::WitcodePaths;

pub type TestServer = ChannelServer<String>;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique temporary directory under `std::env::temp_dir()` removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let unique = format!(
            "witcode-project-{label}-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0),
            TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    pub fn paths(&self) -> WitcodePaths {
        WitcodePaths::with_base_dir(&self.path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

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
            Duration::from_secs(3),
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

pub async fn setup(label: &str) -> (TempDir, Arc<ProjectHost>, Harness) {
    let temp = TempDir::new(label);
    let host = Arc::new(ProjectHost::new(temp.paths()).expect("open project host"));
    let harness = Harness::new().await;
    host.register(&harness.server);
    (temp, host, harness)
}

pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

/// Calls `ServerChannel::listen` directly (the RPC client surfaces server
/// listen errors asynchronously by closing the event stream, so error-message
/// assertions go through the channel contract itself).
pub fn direct_listen<C: Send + Sync + 'static, Ch: ServerChannel<C>>(
    channel: &Ch,
    ctx: Arc<C>,
    event: &str,
) -> Result<Subscription, Error> {
    channel.listen(ctx, event, args(vec![]), Arc::new(|_value| {}))
}

pub fn to_json(value: &Value) -> Json {
    value_to_json(value)
}

pub fn error_message(error: &Error) -> String {
    error.message()
}

/// Reads an integral JSON number whether it arrived as an integer or as a
/// floating number (RPC `Value` only has an i32 integer tag, so large i64
/// values such as timestamps are transmitted as JSON numbers/floats).
pub fn json_i64(value: &Json) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.fract() == 0.0)
            .map(|number| number as i64)
    })
}

pub fn field_i64(value: &Json, key: &str) -> Option<i64> {
    json_i64(value.get(key)?)
}

pub fn str_field<'a>(value: &'a Json, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Json::as_str)
        .unwrap_or_else(|| panic!("missing string field {key} in {value}"))
}

pub fn arr_field<'a>(value: &'a Json, key: &str) -> &'a Vec<Json> {
    value
        .get(key)
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("missing array field {key} in {value}"))
}

/// Inserts a task row directly into `tasks-index.sqlite` for tests.
#[derive(Debug, Clone)]
pub struct TestTask {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub task_id: String,
    pub title: String,
    pub pinned: bool,
    pub archived: bool,
    pub deleted: bool,
    pub cli_deleted: bool,
    pub cli_created_at: Option<i64>,
    pub cli_updated_at: Option<i64>,
    pub status: Option<String>,
    pub project_id: Option<String>,
    pub searchable_text: String,
    pub cron_automation_id: Option<String>,
    pub off_peak_task_id: Option<String>,
    pub meta_extra: Json,
    pub deleted_at_ms: Option<i64>,
}

impl TestTask {
    pub fn new(workspace_path: &str, task_id: &str, title: &str) -> Self {
        Self {
            workspace_path: workspace_path.to_owned(),
            workspace_identity: None,
            task_id: task_id.to_owned(),
            title: title.to_owned(),
            pinned: false,
            archived: false,
            deleted: false,
            cli_deleted: false,
            cli_created_at: Some(1_700_000_000_000),
            cli_updated_at: Some(1_700_000_000_000),
            status: None,
            project_id: None,
            searchable_text: String::new(),
            cron_automation_id: None,
            off_peak_task_id: None,
            meta_extra: json!({}),
            deleted_at_ms: None,
        }
    }

    pub fn pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    pub fn archived(mut self, archived: bool) -> Self {
        self.archived = archived;
        self
    }

    pub fn deleted(mut self, deleted: bool) -> Self {
        self.deleted = deleted;
        self
    }

    pub fn created_at(mut self, at: i64) -> Self {
        self.cli_created_at = Some(at);
        self
    }

    pub fn updated_at(mut self, at: i64) -> Self {
        self.cli_updated_at = Some(at);
        self
    }

    pub fn status(mut self, status: &str) -> Self {
        self.status = Some(status.to_owned());
        self
    }

    pub fn project(mut self, project_id: &str) -> Self {
        self.project_id = Some(project_id.to_owned());
        self
    }

    pub fn searchable(mut self, text: &str) -> Self {
        self.searchable_text = text.to_owned();
        self
    }

    pub fn identity(mut self, identity: &str) -> Self {
        self.workspace_identity = Some(identity.to_owned());
        self
    }

    pub fn cron(mut self, id: &str) -> Self {
        self.cron_automation_id = Some(id.to_owned());
        self
    }

    pub fn off_peak(mut self, id: &str) -> Self {
        self.off_peak_task_id = Some(id.to_owned());
        self
    }

    pub fn meta(mut self, extra: Json) -> Self {
        self.meta_extra = extra;
        self
    }
}

pub fn insert_task(db: &SharedDb, task: &TestTask) {
    let workspace_key = task
        .workspace_identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&task.workspace_path)
        .to_owned();
    let created = task.cli_created_at.unwrap_or(0);
    let updated = task.cli_updated_at.unwrap_or(0);
    let mut meta = task.meta_extra.as_object().cloned().unwrap_or_default();
    meta.insert("taskId".to_owned(), Json::String(task.task_id.clone()));
    meta.insert(
        "traceId".to_owned(),
        Json::String(format!("witcode-{}", task.task_id)),
    );
    meta.insert("title".to_owned(), Json::String(task.title.clone()));
    meta.insert(
        "workspacePath".to_owned(),
        Json::String(task.workspace_path.clone()),
    );
    if let Some(identity) = &task.workspace_identity {
        meta.insert(
            "workspaceIdentity".to_owned(),
            Json::String(identity.clone()),
        );
    }
    meta.insert("createdAt".to_owned(), Json::from(created));
    meta.insert("updatedAt".to_owned(), Json::from(updated));
    meta.insert("mode".to_owned(), Json::String("build".to_owned()));
    meta.insert("provider".to_owned(), Json::String("glm".to_owned()));
    if let Some(status) = &task.status {
        meta.insert("status".to_owned(), Json::String(status.clone()));
    }
    let meta_json = serde_json::to_string(&Json::Object(meta)).unwrap_or_default();
    let root_path = task.workspace_path.clone();
    let deleted_i = if task.deleted { 1 } else { 0 };
    let cli_deleted_i = if task.cli_deleted { 1 } else { 0 };
    let pinned_i = if task.pinned { 1 } else { 0 };
    let archived_i = if task.archived { 1 } else { 0 };
    db.with(|conn| {
        write_transaction(conn, |conn| {
            conn.execute(
                "INSERT INTO tasks(workspace_key,workspace_path,workspace_identity,task_id,title,task_status,provider,mode,created_at,updated_at,pinned,archived,deleted,title_overridden,meta_json,host_id,root_path,project_id,handoff_pending,cli_title,cli_title_source,cli_created_at,cli_updated_at,cli_last_outcome,cli_deleted,searchable_text,cron_automation_id,off_peak_task_id) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,0,?,'local',?,?,0,?,'default',?,?,?,?,?,?,?)",
                rusqlite::params![
                    workspace_key,
                    task.workspace_path,
                    task.workspace_identity,
                    task.task_id,
                    task.title,
                    task.status,
                    "glm",
                    "build",
                    created,
                    updated,
                    pinned_i,
                    archived_i,
                    deleted_i,
                    meta_json,
                    root_path,
                    task.project_id,
                    task.title,
                    task.cli_created_at,
                    task.cli_updated_at,
                    task.status,
                    cli_deleted_i,
                    task.searchable_text,
                    task.cron_automation_id,
                    task.off_peak_task_id,
                ],
            )
            .map_err(|error| Error::new(format!("insert task failed: {error}")))?;
            Ok(())
        })
    })
    .expect("insert task");
}

pub fn read_task_row(
    db: &SharedDb,
    workspace_path: &str,
    task_id: &str,
) -> Option<(i64, i64, i64, i64, i64, i64)> {
    db.with(|conn| {
        conn.query_row(
            "SELECT pinned,archived,deleted,cli_deleted,title_overridden,coalesce(cli_deleted,0) FROM tasks WHERE workspace_key=? AND task_id=?",
            rusqlite::params![workspace_path, task_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .ok()
        .ok_or_else(|| Error::new("no task row"))
    })
    .ok()
}

pub fn find_task_field(
    db: &SharedDb,
    workspace_path: &str,
    task_id: &str,
    column: &str,
) -> Option<Json> {
    db.with(|conn| {
        let sql = format!("SELECT {column} FROM tasks WHERE workspace_key=? AND task_id=?");
        let value: Option<Option<String>> = conn
            .query_row(&sql, rusqlite::params![workspace_path, task_id], |row| {
                row.get::<_, Option<String>>(0)
            })
            .ok();
        Ok(value.flatten().map(Json::String))
    })
    .ok()
    .flatten()
}
