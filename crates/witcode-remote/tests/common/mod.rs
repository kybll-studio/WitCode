#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as Json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_rpc::{Channel, ChannelClient, ChannelServer, Error, FrameSink, Value};
use witcode_storage::paths::WitcodePaths;

pub type TestServer = ChannelServer<String>;

/// Wires a `ChannelClient` and `ChannelServer` through in-memory frame queues.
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

/// Temporary directory under `std::env::temp_dir()` removed on drop.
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
            "witcode-remote-{prefix}-{}-{nanos}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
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

/// Builds the positional-argument array for a channel `call`.
pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

pub fn json_to_value(value: Json) -> Value {
    Value::from(value)
}

pub fn to_json(value: &Value) -> Json {
    witcode_remote::wire::value_to_json(value)
}

pub fn rpc_error(error: &Error) -> &witcode_rpc::RpcError {
    error.as_rpc().expect("expected structured RpcError")
}

pub fn write_settings_file(paths: &WitcodePaths, settings: Json) {
    let file = paths.setting_file();
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("create settings dir");
    }
    std::fs::write(&file, serde_json::to_string_pretty(&settings).unwrap())
        .expect("write settings");
}

pub fn ssh_target(alias: Option<&str>) -> Json {
    let mut target = json!({
        "kind": "ssh",
        "host": "Example.COM",
        "port": 2222,
        "username": "alice",
    });
    if let Some(alias) = alias {
        target["sshConfigAlias"] = Json::String(alias.to_owned());
    }
    target
}

pub fn profile_json(
    profile_id: &str,
    source_server_id: Option<&str>,
    transport: &str,
    target: Json,
) -> Json {
    let mut profile = json!({
        "profileId": profile_id,
        "displayName": format!("Profile {profile_id}"),
        "createdAt": 1000,
        "lifecycleState": "active",
        "transport": transport,
        "target": target,
    });
    if let Some(source_id) = source_server_id {
        profile["sourceServerId"] = Json::String(source_id.to_owned());
    }
    profile
}

pub fn server_json(source_server_id: &str, display_name: &str) -> Json {
    json!({
        "sourceServerId": source_server_id,
        "displayName": display_name,
        "installState": "installed",
        "declaredWorkspaces": [],
    })
}

pub fn base_settings(profiles: Vec<Json>, servers: Vec<Json>) -> Json {
    json!({
        "connectionProfiles": profiles,
        "sourceServers": servers,
        "sourceServerWorkspaceHistory": [],
        "remoteConversationWorkspaceBySourceServerId": {},
    })
}

pub fn project_cache_json(project_id: &str, name: &str, root: &str) -> Json {
    json!({
        "projectId": project_id,
        "name": name,
        "roots": [{ "rootPath": root, "position": 0, "isPrimary": true }],
    })
}
