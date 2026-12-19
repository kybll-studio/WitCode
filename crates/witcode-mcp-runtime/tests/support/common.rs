#![allow(dead_code)]

//! Shared helpers for integration tests: unique temp directories under
//! `std::env::temp_dir()` (always cleaned up) and mock server configuration builders.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use witcode_mcp::{CommonServerConfig, HttpServerConfig, ServerConfig, StdioServerConfig};

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let unique = format!(
            "witcode-mcp-runtime-{prefix}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    pub fn write(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&path, content).expect("write temp file");
        path
    }

    pub fn write_json(&self, relative: &str, value: &Value) -> PathBuf {
        self.write(relative, &serde_json::to_string_pretty(value).unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn mock_server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_witcode-mcp-runtime-mock-server")
}

pub fn mock_server_command(log_path: &Path, extra_args: &[&str]) -> Command {
    let mut command = Command::new(mock_server_bin());
    command.arg("--log").arg(log_path);
    command.args(extra_args);
    command
}

pub fn mock_stdio_config(log_path: &Path, extra_args: &[&str]) -> StdioServerConfig {
    let mut args = vec!["--log".to_string(), log_path.to_string_lossy().into_owned()];
    args.extend(extra_args.iter().map(|value| value.to_string()));
    StdioServerConfig {
        command: mock_server_bin().to_string(),
        args,
        cwd: None,
        env: BTreeMap::new(),
        common: CommonServerConfig::default(),
    }
}

pub fn mock_stdio_server(log_path: &Path) -> ServerConfig {
    ServerConfig::Stdio(mock_stdio_config(log_path, &[]))
}

pub fn mock_http_server(url: &str) -> ServerConfig {
    ServerConfig::Http(HttpServerConfig {
        url: url.to_string(),
        headers: BTreeMap::new(),
        oauth: None,
        common: CommonServerConfig::default(),
    })
}

pub async fn wait_until<F>(timeout: Duration, mut condition: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

pub fn read_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub async fn wait_for_log(path: &Path, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if read_log(path).contains(needle) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}
