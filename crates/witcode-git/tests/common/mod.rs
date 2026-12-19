#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_git::{
    GitCheckpointService, GitCheckpointServiceOptions, GitService, GitServiceOptions,
};
use witcode_rpc::{Channel, ChannelClient, ChannelServer, Error, FrameSink, Value};
use witcode_storage::paths::WitcodePaths;

pub type TestServer = ChannelServer<String>;

/// Unique temporary directory under the OS temp dir, removed on drop.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "witcode-git-test-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn string(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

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
        let server = ChannelServer::<String>::new(server_sink, "test-context".to_owned());

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                if let Err(error) = server_for_pump.handle_message(&frame) {
                    eprintln!("test harness server decode error: {error}");
                }
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                if let Err(error) = client_for_pump.handle_message(&frame) {
                    eprintln!("test harness client decode error: {error}");
                }
            }
        });

        client
            .wait_initialized()
            .await
            .expect("client receives Initialize");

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

pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

pub fn args(items: Vec<Value>) -> Value {
    Value::Array(items)
}

pub fn s(value: &str) -> Value {
    Value::String(value.to_owned())
}

pub fn call_args(params: Value) -> Value {
    Value::Array(vec![params])
}

pub fn get_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field '{key}' in {value:?}"))
}

pub fn get_opt_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub fn get_bool(value: &Value, key: &str) -> bool {
    match value.get(key) {
        Some(Value::Bool(flag)) => *flag,
        other => panic!("expected bool field '{key}', got {other:?}"),
    }
}

pub fn get_i64(value: &Value, key: &str) -> i64 {
    match value.get(key) {
        Some(Value::Int(number)) => *number as i64,
        Some(Value::Float(number)) => *number as i64,
        other => panic!("expected number field '{key}', got {other:?}"),
    }
}

pub fn get_array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("missing array field '{key}' in {value:?}"))
}

pub fn rpc_error(error: &Error) -> &witcode_rpc::RpcError {
    error.as_rpc().expect("expected structured RpcError")
}

pub fn assert_error_message(error: &Error, expected: &str) {
    let rpc = rpc_error(error);
    assert_eq!(rpc.name, "Error", "unexpected error name: {rpc:?}");
    assert_eq!(rpc.message, expected, "unexpected error message: {rpc:?}");
}

pub async fn recv_within<T>(duration: Duration, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(duration, future)
        .await
        .expect("timed out waiting for RPC event")
}

// ── Git test repositories ───────────────────────────────────────────────────

fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    command.env("GIT_TERMINAL_PROMPT", "0");
    command
}

pub fn git_output(cwd: &Path, args: &[&str]) -> std::process::Output {
    git_command(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to run git {args:?}: {error}"))
}

pub fn git_ok(cwd: &Path, args: &[&str]) -> String {
    let output = git_output(cwd, args);
    assert!(
        output.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn git_trimmed(cwd: &Path, args: &[&str]) -> String {
    git_ok(cwd, args).trim().to_owned()
}

pub fn write_file(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    fs::write(path, content).expect("write test file");
}

pub fn write_bytes(root: &Path, relative: &str, content: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    fs::write(path, content).expect("write test binary");
}

/// Initializes a repository with `main` as default branch and hermetic
/// repo-local config so host global settings cannot skew assertions.
pub fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    git_ok(dir, &["init", "-b", "main"]);
    configure_repo(dir);
}

pub fn configure_repo(dir: &Path) {
    git_ok(dir, &["config", "user.name", "WitCode Test"]);
    git_ok(dir, &["config", "user.email", "test@witcode.local"]);
    git_ok(dir, &["config", "core.autocrlf", "false"]);
    git_ok(dir, &["config", "commit.gpgsign", "false"]);
    git_ok(dir, &["config", "tag.gpgSign", "false"]);
    git_ok(dir, &["config", "push.default", "simple"]);
}

pub fn commit_all(dir: &Path, message: &str) -> String {
    git_ok(dir, &["add", "-A"]);
    git_ok(dir, &["commit", "-m", message]);
    git_trimmed(dir, &["rev-parse", "HEAD"])
}

pub fn init_bare_remote(dir: &Path) {
    fs::create_dir_all(dir).expect("create bare remote dir");
    git_ok(dir, &["init", "--bare", "-b", "main"]);
}

pub fn forward_slash(path: &str) -> String {
    path.replace('\\', "/")
}

/// Repo with a single commit containing `a.txt`, `b.txt` and `bin.dat`.
pub fn init_basic_repo(dir: &Path) -> String {
    init_repo(dir);
    write_file(dir, "a.txt", "line1\nline2\n");
    write_file(dir, "b.txt", "b\n");
    write_bytes(dir, "bin.dat", &[0u8, 1, 2, 3, 255, 0, 10]);
    commit_all(dir, "chore: initial commit")
}

pub fn setup_git_service(data_base: &Path) -> Arc<GitService> {
    Arc::new(GitService::new(WitcodePaths::with_base_dir(data_base)))
}

pub fn setup_git_service_with_options(
    data_base: &Path,
    options: GitServiceOptions,
) -> Arc<GitService> {
    let mut options = options;
    if options.paths.is_none() {
        options.paths = Some(WitcodePaths::with_base_dir(data_base));
    }
    Arc::new(GitService::with_options(options))
}

pub fn setup_checkpoint_service(data_base: &Path) -> Arc<GitCheckpointService> {
    Arc::new(GitCheckpointService::new(WitcodePaths::with_base_dir(
        data_base,
    )))
}

pub fn setup_checkpoint_service_with_options(
    data_base: &Path,
    options: GitCheckpointServiceOptions,
) -> Arc<GitCheckpointService> {
    let mut options = options;
    if options.paths.is_none() {
        options.paths = Some(WitcodePaths::with_base_dir(data_base));
    }
    Arc::new(GitCheckpointService::with_options(options))
}

/// Normalizes a path string for display-independent comparisons.
pub fn normalize_for_compare(path: &str) -> String {
    let path = Path::new(path);
    let canonical = if path.exists() {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let rendered = canonical.to_string_lossy().replace('\\', "/");
    let rendered = rendered.strip_prefix("//?/").unwrap_or(&rendered);
    let rendered = rendered
        .strip_prefix("UNC/")
        .map_or_else(|| rendered.to_owned(), |rest| format!("//{rest}"));
    if cfg!(windows) {
        rendered.to_lowercase()
    } else {
        rendered
    }
}

pub fn assert_same_path(actual: &str, expected: &Path) {
    assert_eq!(
        normalize_for_compare(actual),
        normalize_for_compare(&expected.to_string_lossy()),
        "path mismatch: actual={actual} expected={}",
        expected.display()
    );
}
