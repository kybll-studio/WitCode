//! Hardened git CLI process runner.
//!
//! Mirrors the upstream `gitCommandProvider` + `gitEnvironmentProvider`:
//! binary discovery, sanitized environment, `-c core.fsmonitor=`,
//! `--no-ext-diff --no-textconv` guards, read-only filter-driver disabling,
//! timeouts and bounded output capture.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Notify;

use crate::config::{
    default_git_binary_candidates, get_git_command_env, DEFAULT_GIT_DISCOVERY_TIMEOUT_MS,
};
use crate::error::{plain_error, GIT_BINARY_UNAVAILABLE_ERROR};

const PATCH_OUTPUT_SUBCOMMANDS: [&str; 3] = ["diff", "show", "log"];
const PATCH_OUTPUT_GUARD_ARGS: [&str; 2] = ["--no-ext-diff", "--no-textconv"];
const FILTER_DISABLED_SUBCOMMANDS: [&str; 7] = [
    "status",
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "show",
    "log",
];
const FILTER_CONFIG_DISCOVERY_ARGS: [&str; 6] = [
    "config",
    "--includes",
    "--null",
    "--name-only",
    "--get-regexp",
    r"^filter\..*\.(clean|smudge|process|required)$",
];
const FILTER_DRIVER_KEY_PREFIX: &str = "filter.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

#[derive(Debug, Clone)]
pub struct GitInstallation {
    pub binary: String,
    pub version: Option<GitVersion>,
}

#[derive(Debug, Clone)]
pub struct GitRunOptions {
    pub cwd: PathBuf,
    pub args: Vec<String>,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
    /// Extra environment overrides (e.g. `GIT_INDEX_FILE` for checkpoint
    /// commits). Applied on top of the sanitized environment.
    pub env: Vec<(String, String)>,
}

impl GitRunOptions {
    pub fn new<A, S>(cwd: impl Into<PathBuf>, args: A) -> Self
    where
        A: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            cwd: cwd.into(),
            args: args.into_iter().map(Into::into).collect(),
            timeout_ms: crate::config::DEFAULT_GIT_COMMAND_TIMEOUT_MS,
            max_output_bytes: crate::config::DEFAULT_GIT_OUTPUT_BYTES,
            env: Vec::new(),
        }
    }

    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn envs(mut self, entries: impl IntoIterator<Item = (String, String)>) -> Self {
        self.env.extend(entries);
        self
    }
}

#[derive(Debug, Clone)]
pub struct GitCommandResult {
    pub binary_path: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub output_truncated: bool,
    pub duration_ms: u64,
    pub timeout_ms: u64,
}

/// Parses `git version X.Y(.Z)?`.
pub fn parse_git_version(output: &str) -> Option<GitVersion> {
    let lowercase = output.to_ascii_lowercase();
    let marker = "git version ";
    let index = lowercase.find(marker)?;
    let rest = &lowercase[index + marker.len()..];
    let mut parts = rest.split(|character: char| !character.is_ascii_digit());
    let major: u32 = parts.next()?.parse().ok()?;
    // after the major digits the iterator yields the separator then minor
    let minor_text = parts.find(|part| !part.is_empty())?;
    let minor: u32 = minor_text.parse().ok()?;
    let patch_text = parts.find(|part| !part.is_empty());
    let patch: u32 = patch_text.and_then(|text| text.parse().ok()).unwrap_or(0);
    Some(GitVersion {
        major,
        minor,
        patch,
    })
}

pub fn supports_git_config_count(version: Option<GitVersion>) -> bool {
    match version {
        Some(version) => version.major > 2 || (version.major == 2 && version.minor >= 31),
        None => false,
    }
}

/// Builds the spawn argv: config prefix first, protective diff flags right
/// after the subcommand, then caller args.
pub fn build_product_git_args(args: &[String]) -> Vec<String> {
    let mut out = vec!["-c".to_owned(), "core.fsmonitor=".to_owned()];
    let Some(subcommand) = args.first() else {
        return out;
    };
    out.push(subcommand.clone());
    if PATCH_OUTPUT_SUBCOMMANDS.contains(&subcommand.as_str()) {
        for guard in PATCH_OUTPUT_GUARD_ARGS {
            out.push(guard.to_owned());
        }
    }
    out.extend(args.iter().skip(1).cloned());
    out
}

pub fn should_disable_git_filters(args: &[String]) -> bool {
    args.first()
        .is_some_and(|subcommand| FILTER_DISABLED_SUBCOMMANDS.contains(&subcommand.as_str()))
}

/// Parses `filter.<driver>.<variable>` keys from the config discovery output.
/// Returns `None` on any unexpected format (fail-closed).
pub fn parse_git_filter_driver_names(stdout: &str) -> Option<Vec<String>> {
    let mut drivers: Vec<String> = Vec::new();
    for raw_key in stdout.split('\0') {
        if raw_key.is_empty() {
            continue;
        }
        let lowercase = raw_key.to_ascii_lowercase();
        if !lowercase.starts_with(FILTER_DRIVER_KEY_PREFIX) {
            return None;
        }
        let last_dot = raw_key.rfind('.')?;
        if last_dot < FILTER_DRIVER_KEY_PREFIX.len() {
            return None;
        }
        let driver = &raw_key[FILTER_DRIVER_KEY_PREFIX.len()..last_dot];
        if driver.is_empty() {
            return None;
        }
        if !drivers.iter().any(|existing| existing == driver) {
            drivers.push(driver.to_owned());
        }
    }
    Some(drivers)
}

pub fn build_disabled_filter_config_entries(drivers: &[String]) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for driver in drivers {
        entries.push((format!("filter.{driver}.clean"), String::new()));
        entries.push((format!("filter.{driver}.process"), String::new()));
        entries.push((format!("filter.{driver}.smudge"), String::new()));
        entries.push((format!("filter.{driver}.required"), "false".to_owned()));
    }
    entries
}

/// Merges extra config entries into the environment's `GIT_CONFIG_COUNT`
/// sequence (case-insensitive key handling for Windows).
fn merge_git_config_env(env: &mut Vec<(OsString, OsString)>, entries: &[(String, String)]) {
    if entries.is_empty() {
        return;
    }
    let mut existing_count = 0usize;
    let mut existing_keys: std::collections::HashMap<usize, String> =
        std::collections::HashMap::new();
    let mut existing_values: std::collections::HashMap<usize, String> =
        std::collections::HashMap::new();
    env.retain(|(key, value)| {
        let upper = key.to_string_lossy().to_ascii_uppercase();
        if upper == "GIT_CONFIG_COUNT" {
            if let Ok(count) = value.to_string_lossy().parse::<usize>() {
                existing_count = count;
            }
            return false;
        }
        if let Some(rest) = upper.strip_prefix("GIT_CONFIG_") {
            if let Some((kind, index)) = rest.split_once('_') {
                if let Ok(parsed_index) = index.parse::<usize>() {
                    if kind == "KEY" {
                        existing_keys.insert(parsed_index, value.to_string_lossy().into_owned());
                        return false;
                    }
                    if kind == "VALUE" {
                        existing_values.insert(parsed_index, value.to_string_lossy().into_owned());
                        return false;
                    }
                }
            }
        }
        true
    });

    let mut combined: Vec<(String, String)> = Vec::new();
    for index in 0..existing_count {
        if let (Some(key), Some(value)) = (existing_keys.get(&index), existing_values.get(&index)) {
            combined.push((key.clone(), value.clone()));
        }
    }
    combined.extend(entries.iter().cloned());

    env.push((
        OsString::from("GIT_CONFIG_COUNT"),
        OsString::from(combined.len().to_string()),
    ));
    for (index, (key, value)) in combined.iter().enumerate() {
        env.push((
            OsString::from(format!("GIT_CONFIG_KEY_{index}")),
            OsString::from(key.clone()),
        ));
        env.push((
            OsString::from(format!("GIT_CONFIG_VALUE_{index}")),
            OsString::from(value.clone()),
        ));
    }
}

#[cfg(windows)]
fn hide_console_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.as_std_mut().creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_command: &mut Command) {}

async fn read_capped<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    limit: usize,
    notify: Arc<Notify>,
    truncated_flag: Arc<AtomicBool>,
) -> Vec<u8> {
    let mut buffer = vec![0u8; 8192];
    let mut collected: Vec<u8> = Vec::new();
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                if collected.len() + read > limit {
                    truncated_flag.store(true, Ordering::SeqCst);
                    notify.notify_one();
                    break;
                }
                collected.extend_from_slice(&buffer[..read]);
            }
            Err(_) => break,
        }
    }
    collected
}

async fn collect_reader(handle: Option<tokio::task::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    let Some(mut handle) = handle else {
        return Vec::new();
    };
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut handle).await {
        Ok(Ok(bytes)) => bytes,
        _ => {
            handle.abort();
            Vec::new()
        }
    }
}

enum WaitOutcome {
    Exited(std::io::Result<std::process::ExitStatus>),
    TimedOut,
    Truncated,
}

async fn spawn_capture(
    binary: &str,
    args: &[String],
    cwd: &Path,
    env: Vec<(OsString, OsString)>,
    timeout_ms: u64,
    max_output_bytes: usize,
) -> GitCommandResult {
    let started = Instant::now();
    let mut command = Command::new(binary);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in env {
        command.env(key, value);
    }
    hide_console_window(&mut command);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let stderr = if error.kind() == std::io::ErrorKind::NotFound {
                format!("spawn {binary} ENOENT: {error}")
            } else {
                error.to_string()
            };
            return GitCommandResult {
                binary_path: binary.to_owned(),
                stdout: String::new(),
                stderr,
                exit_code: Some(-2),
                timed_out: false,
                output_truncated: false,
                duration_ms: started.elapsed().as_millis() as u64,
                timeout_ms,
            };
        }
    };

    let notify = Arc::new(Notify::new());
    let truncated_flag = Arc::new(AtomicBool::new(false));
    let stdout_handle = child.stdout.take().map(|pipe| {
        tokio::spawn(read_capped(
            pipe,
            max_output_bytes,
            Arc::clone(&notify),
            Arc::clone(&truncated_flag),
        ))
    });
    let stderr_handle = child.stderr.take().map(|pipe| {
        tokio::spawn(read_capped(
            pipe,
            max_output_bytes,
            Arc::clone(&notify),
            Arc::clone(&truncated_flag),
        ))
    });

    let outcome = {
        let wait_future = child.wait();
        tokio::pin!(wait_future);
        let sleep = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms));
        tokio::pin!(sleep);
        let notified = notify.notified();
        tokio::pin!(notified);
        tokio::select! {
            result = &mut wait_future => WaitOutcome::Exited(result),
            _ = &mut sleep => WaitOutcome::TimedOut,
            _ = &mut notified => WaitOutcome::Truncated,
        }
    };

    let (exit_code, timed_out, output_truncated) = match outcome {
        WaitOutcome::Exited(result) => (
            result.ok().and_then(|status| status.code()),
            false,
            truncated_flag.load(Ordering::SeqCst),
        ),
        WaitOutcome::TimedOut => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, true, truncated_flag.load(Ordering::SeqCst))
        }
        WaitOutcome::Truncated => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, false, true)
        }
    };

    let stdout_bytes = collect_reader(stdout_handle).await;
    let stderr_bytes = collect_reader(stderr_handle).await;

    GitCommandResult {
        binary_path: binary.to_owned(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        exit_code,
        timed_out,
        output_truncated,
        duration_ms: started.elapsed().as_millis() as u64,
        timeout_ms,
    }
}

fn immediate_failure(
    binary: &str,
    stderr: String,
    exit_code: Option<i32>,
    started: Instant,
    timeout_ms: u64,
    timed_out: bool,
    output_truncated: bool,
) -> GitCommandResult {
    GitCommandResult {
        binary_path: binary.to_owned(),
        stdout: String::new(),
        stderr,
        exit_code,
        timed_out,
        output_truncated,
        duration_ms: started.elapsed().as_millis() as u64,
        timeout_ms,
    }
}

pub struct GitCommandProvider {
    candidates: Vec<String>,
    cached: Mutex<Option<GitInstallation>>,
}

impl GitCommandProvider {
    pub fn new(candidates: Vec<String>) -> Self {
        Self {
            candidates,
            cached: Mutex::new(None),
        }
    }

    pub fn with_default_candidates() -> Self {
        Self::new(default_git_binary_candidates())
    }

    pub async fn resolve_installation(&self) -> Option<GitInstallation> {
        {
            let guard = self
                .cached
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(installation) = guard.as_ref() {
                return Some(installation.clone());
            }
        }
        for candidate in &self.candidates {
            if let Some(version) = self.probe_candidate(candidate).await {
                let installation = GitInstallation {
                    binary: candidate.clone(),
                    version,
                };
                let mut guard = self
                    .cached
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *guard = Some(installation.clone());
                return Some(installation);
            }
        }
        None
    }

    pub async fn resolve_git_binary(&self) -> Option<String> {
        self.resolve_installation()
            .await
            .map(|installation| installation.binary)
    }

    async fn probe_candidate(&self, candidate: &str) -> Option<Option<GitVersion>> {
        let env = get_git_command_env(&[]);
        let result = spawn_capture(
            candidate,
            &["--version".to_owned()],
            Path::new("."),
            env,
            DEFAULT_GIT_DISCOVERY_TIMEOUT_MS,
            4096,
        )
        .await;
        if result.exit_code == Some(0) && !result.timed_out {
            Some(parse_git_version(&result.stdout))
        } else {
            None
        }
    }

    /// Runs a git command with the product hardening applied.
    ///
    /// Returns `Err` only when no git binary is available (matching upstream
    /// `commandProvider.run` throwing `GIT_BINARY_UNAVAILABLE_ERROR`); every
    /// other failure is represented inside [`GitCommandResult`].
    pub async fn run(
        &self,
        options: GitRunOptions,
    ) -> Result<GitCommandResult, witcode_rpc::Error> {
        let started = Instant::now();
        let installation = self
            .resolve_installation()
            .await
            .ok_or_else(|| plain_error(GIT_BINARY_UNAVAILABLE_ERROR))?;
        let binary = installation.binary.clone();
        let mut env = get_git_command_env(&options.env);
        let mut extra_config_args: Vec<String> = Vec::new();

        if should_disable_git_filters(&options.args) {
            let probe_timeout = options
                .timeout_ms
                .min(crate::config::DEFAULT_GIT_COMMAND_TIMEOUT_MS);
            let probe_args = build_product_git_args(
                &FILTER_CONFIG_DISCOVERY_ARGS
                    .iter()
                    .map(|arg| (*arg).to_owned())
                    .collect::<Vec<_>>(),
            );
            let probe = spawn_capture(
                &binary,
                &probe_args,
                &options.cwd,
                env.clone(),
                probe_timeout,
                crate::config::DEFAULT_GIT_OUTPUT_BYTES,
            )
            .await;

            if probe.timed_out
                || probe.output_truncated
                || !matches!(probe.exit_code, Some(0) | Some(1))
            {
                let stderr = if probe.exit_code == Some(-2) {
                    probe.stderr.clone()
                } else {
                    let trimmed = probe.stderr.trim();
                    if trimmed.is_empty() {
                        "Failed to inspect Git filter configuration before read-only Git command."
                            .to_owned()
                    } else {
                        trimmed.to_owned()
                    }
                };
                return Ok(immediate_failure(
                    &binary,
                    stderr,
                    probe.exit_code,
                    started,
                    options.timeout_ms,
                    probe.timed_out,
                    probe.output_truncated,
                ));
            }

            let drivers = if probe.exit_code == Some(0) {
                parse_git_filter_driver_names(&probe.stdout)
            } else {
                Some(Vec::new())
            };
            let Some(drivers) = drivers else {
                return Ok(immediate_failure(
                    &binary,
                    "Failed to parse Git filter configuration output.".to_owned(),
                    Some(-1),
                    started,
                    options.timeout_ms,
                    false,
                    false,
                ));
            };

            if !drivers.is_empty() {
                if supports_git_config_count(installation.version) {
                    let entries = build_disabled_filter_config_entries(&drivers);
                    merge_git_config_env(&mut env, &entries);
                } else {
                    if drivers.iter().any(|driver| driver.contains('=')) {
                        return Ok(immediate_failure(
                            &binary,
                            "Refusing to run read-only Git command: filter driver name contains '=' and Git < 2.31 does not support GIT_CONFIG_COUNT."
                                .to_owned(),
                            Some(-1),
                            started,
                            options.timeout_ms,
                            false,
                            false,
                        ));
                    }
                    for (key, value) in build_disabled_filter_config_entries(&drivers) {
                        extra_config_args.push("-c".to_owned());
                        extra_config_args.push(format!("{key}={value}"));
                    }
                }
            }
        }

        let mut spawn_args = extra_config_args;
        spawn_args.extend(build_product_git_args(&options.args));
        let result = spawn_capture(
            &binary,
            &spawn_args,
            &options.cwd,
            env,
            options.timeout_ms,
            options.max_output_bytes,
        )
        .await;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_version_output() {
        assert_eq!(
            parse_git_version("git version 2.52.0.windows.1\n"),
            Some(GitVersion {
                major: 2,
                minor: 52,
                patch: 0
            })
        );
        assert_eq!(
            parse_git_version("git version 2.31.1"),
            Some(GitVersion {
                major: 2,
                minor: 31,
                patch: 1
            })
        );
        assert_eq!(parse_git_version("not git"), None);
        assert!(supports_git_config_count(Some(GitVersion {
            major: 2,
            minor: 31,
            patch: 0
        })));
        assert!(!supports_git_config_count(Some(GitVersion {
            major: 2,
            minor: 30,
            patch: 9
        })));
    }

    #[test]
    fn builds_product_args_with_guards() {
        let args = vec!["diff".to_owned(), "--numstat".to_owned()];
        assert_eq!(
            build_product_git_args(&args),
            vec![
                "-c",
                "core.fsmonitor=",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat"
            ]
        );
        let args = vec!["status".to_owned(), "--porcelain=v2".to_owned()];
        assert_eq!(
            build_product_git_args(&args),
            vec!["-c", "core.fsmonitor=", "status", "--porcelain=v2"]
        );
    }

    #[test]
    fn parses_filter_driver_names() {
        let parsed = parse_git_filter_driver_names(
            "filter.lfs.clean\0filter.lfs.process\0filter.my.Driver.required\0",
        );
        assert_eq!(parsed, Some(vec!["lfs".to_owned(), "my.Driver".to_owned()]));
        assert_eq!(parse_git_filter_driver_names("core.autocrlf\0"), None);
        assert_eq!(parse_git_filter_driver_names("filter..clean\0"), None);
    }
}
