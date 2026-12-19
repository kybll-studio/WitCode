#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Number, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_rpc::{Channel, ChannelClient, ChannelServer, Error, FrameSink, Value};
use witcode_share::preview_refs::PreviewFileChange;
use witcode_share::sources::{
    ArtifactStat, AttachmentRead, AttachmentTarget, ConversationShareSource,
    CreateImportedSessionParams, LocalConversationShareSource, MaterializedArtifact,
    SessionSummary, ShareBoxFuture,
};
use witcode_share::ShareError;
use witcode_storage::paths::WitcodePaths;

pub type TestServer = ChannelServer<String>;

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
            "test-context".to_owned(),
            Duration::from_millis(50),
            false,
        );
        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                let _ = server_for_pump.handle_message(&frame);
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                let _ = client_for_pump.handle_message(&frame);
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

    pub fn channel(&self, name: &str) -> Channel {
        self.client.get_channel(name)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "witcode-share-{prefix}-{}-{nanos}-{id}",
            std::process::id()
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
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

pub fn to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => Number::from_f64(*inner)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Object(entries) => {
            let mut map = Map::new();
            for (key, entry) in entries {
                map.insert(key.clone(), to_json(entry));
            }
            Json::Object(map)
        }
    }
}

pub fn rpc_details(error: &Error) -> Json {
    error
        .as_rpc()
        .and_then(|rpc| rpc.details.as_ref())
        .map(to_json)
        .unwrap_or(Json::Null)
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn body_json(&self) -> Json {
        serde_json::from_slice(&self.body).expect("request body should be json")
    }
}

#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl MockResponse {
    pub fn json(status: u16, body: Json) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: serde_json::to_vec(&body).expect("json body"),
        }
    }

    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
            body,
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

pub struct MockServer {
    pub base_url: String,
    pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<RecordedRequest> {
    let mut buffer: Vec<u8> = Vec::new();
    let header_end = loop {
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
        let mut chunk = [0u8; 8192];
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > 16 * 1024 * 1024 {
            return None;
        }
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body: Vec<u8> = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let mut chunk = [0u8; 8192];
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

impl MockServer {
    pub async fn start<F>(responder: F) -> Self
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let address = listener.local_addr().expect("local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let responder = Arc::new(responder);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                let responder = Arc::clone(&responder);
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    let response = responder(&request);
                    recorded
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(request);
                    let mut head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        response.status,
                        reason_phrase(response.status),
                        response.body.len()
                    );
                    for (name, value) in &response.headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&response.body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            base_url: format!("http://{address}/api/v1"),
            requests,
            task,
        }
    }

    pub fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn request_count(&self, method: &str, path_suffix: &str) -> usize {
        self.recorded()
            .iter()
            .filter(|request| request.method == method && request.path.ends_with(path_suffix))
            .count()
    }
}

pub struct MockSource {
    local: LocalConversationShareSource,
    pub rows: Mutex<Vec<Json>>,
    pub revision: i64,
    pub log_epoch: String,
    pub attachments: Mutex<HashMap<String, (String, Vec<u8>)>>,
    pub file_changes: Mutex<HashMap<(i64, String), Vec<PreviewFileChange>>>,
    pub sessions: Mutex<Vec<SessionSummary>>,
    pub created_sessions: Mutex<Vec<CreateImportedSessionParams>>,
}

impl MockSource {
    pub fn new(paths: WitcodePaths, rows: Vec<Json>) -> Self {
        let local = LocalConversationShareSource::new(paths);
        Self {
            local,
            rows: Mutex::new(rows),
            revision: 7,
            log_epoch: "epoch-1".to_owned(),
            attachments: Mutex::new(HashMap::new()),
            file_changes: Mutex::new(HashMap::new()),
            sessions: Mutex::new(Vec::new()),
            created_sessions: Mutex::new(Vec::new()),
        }
    }

    pub fn attachment_key(row_id: i64, index: usize) -> String {
        format!("{row_id}:{index}")
    }
}

impl ConversationShareSource for MockSource {
    fn load_rows<'a>(
        &'a self,
        _workspace_path: &'a str,
        _session_id: &'a str,
    ) -> ShareBoxFuture<'a, witcode_share::rows::ConversationRowsRead> {
        Box::pin(async move {
            let rows = self
                .rows
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            Ok(witcode_share::rows::ConversationRowsRead {
                rows,
                revision: self.revision,
                log_epoch: self.log_epoch.clone(),
            })
        })
    }

    fn stat_artifact<'a>(
        &'a self,
        workspace_path: &'a str,
        reference: &'a str,
    ) -> ShareBoxFuture<'a, ArtifactStat> {
        self.local.stat_artifact(workspace_path, reference)
    }

    fn read_artifact<'a>(
        &'a self,
        workspace_path: &'a str,
        reference: &'a str,
        max_bytes: i64,
    ) -> ShareBoxFuture<'a, MaterializedArtifact> {
        self.local
            .read_artifact(workspace_path, reference, max_bytes)
    }

    fn file_changes<'a>(
        &'a self,
        _workspace_path: &'a str,
        _session_id: &'a str,
        row_id: i64,
        entity_id: &'a str,
    ) -> ShareBoxFuture<'a, Vec<PreviewFileChange>> {
        Box::pin(async move {
            Ok(self
                .file_changes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&(row_id, entity_id.to_owned()))
                .cloned()
                .unwrap_or_default())
        })
    }

    fn stat_attachment<'a>(&'a self, target: AttachmentTarget<'a>) -> ShareBoxFuture<'a, i64> {
        Box::pin(async move {
            let key = MockSource::attachment_key(target.row_id, target.attachment_index);
            let attachments = self
                .attachments
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match attachments.get(&key) {
                Some((_, bytes)) => Ok(bytes.len() as i64),
                None => Err(ShareError::new(
                    "invalid_conversation",
                    "Conversation input attachment cannot be read",
                )
                .with_reason_code("artifact_read_failed")
                .with_errno("ENOENT")),
            }
        })
    }

    fn read_attachment<'a>(
        &'a self,
        target: AttachmentTarget<'a>,
        _max_bytes: i64,
    ) -> ShareBoxFuture<'a, AttachmentRead> {
        Box::pin(async move {
            let key = MockSource::attachment_key(target.row_id, target.attachment_index);
            let attachments = self
                .attachments
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match attachments.get(&key) {
                Some((media_type, bytes)) => Ok(AttachmentRead {
                    bytes: bytes.clone(),
                    media_type: media_type.clone(),
                }),
                None => Err(ShareError::new(
                    "invalid_conversation",
                    "Conversation input attachment cannot be read",
                )
                .with_reason_code("artifact_read_failed")
                .with_errno("ENOENT")),
            }
        })
    }

    fn create_imported_session(
        &self,
        params: CreateImportedSessionParams,
    ) -> ShareBoxFuture<'_, SessionSummary> {
        Box::pin(async move {
            self.created_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(params.clone());
            let summary = SessionSummary {
                session_id: params.session_id.clone(),
                title: params.title.clone(),
            };
            self.sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(summary.clone());
            Ok(summary)
        })
    }

    fn list_sessions<'a>(
        &'a self,
        _workspace_path: &'a str,
        _limit: usize,
    ) -> ShareBoxFuture<'a, Vec<SessionSummary>> {
        Box::pin(async move {
            Ok(self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone())
        })
    }
}

pub fn capabilities_json() -> Json {
    serde_json::json!({
        "schema_version": 1,
        "content_block_versions": { "tool-presentation": 1 },
        "ttl_ms": 86_400_000_i64,
        "min_ttl_ms": 3_600_000_i64,
        "max_ttl_ms": 2_592_000_000_i64,
        "access_modes": ["private", "public_readonly", "public_importable"],
        "max_rows": 1000,
        "max_payload_bytes": 10_000_000,
        "max_artifact_count": 10,
        "max_artifact_bytes": 1_000_000,
        "max_total_artifact_bytes": 5_000_000,
        "allowed_artifacts": [
            {"type": "pdf", "extensions": ["pdf"], "mime_types": ["application/pdf"]},
            {"type": "text", "extensions": ["txt"], "mime_types": ["text/plain"]},
            {"type": "image", "extensions": ["png"], "mime_types": ["image/png"]}
        ]
    })
}

pub fn sample_rows() -> Vec<Json> {
    serde_json::json!([
        {
            "rowId": 1,
            "turnId": "turn-1",
            "entityId": "ent-1",
            "productTurnId": "pt-1",
            "createdAt": 1_700_000_000_000_i64,
            "createdAtSeq": 1,
            "kind": "turnHeader",
            "origin": "userInput",
            "state": "completedSuccess",
            "startedAt": 1_700_000_000_000_i64,
            "endedAt": 1_700_000_000_200_i64,
            "activeMs": 200,
            "fileChanges": { "additions": 0, "deletions": 0, "files": 0, "state": "active" }
        },
        {
            "rowId": 2,
            "turnId": "turn-1",
            "entityId": "ent-2",
            "productTurnId": "pt-1",
            "createdAt": 1_700_000_000_010_i64,
            "createdAtSeq": 2,
            "kind": "userInput",
            "origin": "realUser",
            "text": "Please summarize the report",
            "attachments": [
                { "ref": "local://att-1", "fileName": "note.txt", "mime": "text/plain", "bytes": 5 }
            ]
        },
        {
            "rowId": 3,
            "turnId": "turn-1",
            "entityId": "ent-3",
            "productTurnId": "pt-1",
            "createdAt": 1_700_000_000_020_i64,
            "createdAtSeq": 3,
            "kind": "toolCall",
            "toolCallId": "tc-1",
            "toolName": "bash",
            "status": "success",
            "inputText": "ls",
            "output": { "text": "report.pdf" },
            "startedAt": 1_700_000_000_030_i64,
            "endedAt": 1_700_000_000_040_i64
        },
        {
            "rowId": 4,
            "turnId": "turn-1",
            "entityId": "ent-4",
            "productTurnId": "pt-1",
            "createdAt": 1_700_000_000_050_i64,
            "createdAtSeq": 4,
            "kind": "assistantText",
            "state": "complete",
            "text": "Done. See [report](report.pdf)"
        }
    ])
    .as_array()
    .cloned()
    .unwrap_or_default()
}
