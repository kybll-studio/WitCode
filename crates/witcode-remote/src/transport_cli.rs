//! Real system-CLI transport for Source Server connections.
//!
//! Supported connection kinds mirror upstream remote backends:
//! * `ssh` uses the system `ssh` executable (plus `sshpass` when a password or
//!   key passphrase must be supplied non-interactively).
//! * `wsl` uses `wsl.exe` / `wsl` with `--exec bash -lc`.
//! * `docker` uses the `docker` executable with `exec [-i] <container> sh -lc`.
//!
//! When an external tool is missing or a connection fails, the transport
//! returns an explicit error; it never fabricates success.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value as Json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::codes::*;
use crate::error::{ServiceError, ServiceResult};
use crate::model::{ProfileTarget, ServerInfo};
use crate::transport::{
    quote_shell_arg, read_last_json_line, read_server_command_result, read_unique_version,
    structured_command_error, transport_spawn_error, BoxFuture, DaemonStatus, ExecResult,
    IngressInfo, InstallOrUpdateOptions, ProbeResult, ReleaseAsset, ResolvedTarget,
    SourceServerTransport, TransportContext,
};

struct RawOutput {
    exit_code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl RawOutput {
    fn into_exec_result(self) -> ExecResult {
        ExecResult {
            exit_code: self.exit_code,
            stdout: String::from_utf8_lossy(&self.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&self.stderr).into_owned(),
        }
    }
}

/// System process based transport. Clones share no mutable state and are cheap.
#[derive(Debug, Clone)]
pub struct CliSourceServerTransport {
    command_timeout: Duration,
}

impl Default for CliSourceServerTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl CliSourceServerTransport {
    pub fn new() -> Self {
        Self {
            command_timeout: Duration::from_secs(120),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.command_timeout = timeout;
        self
    }

    pub fn timeout(&self) -> Duration {
        self.command_timeout
    }

    async fn run_process(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> ServiceResult<RawOutput> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true);
        for (key, value) in env {
            command.env(key, value);
        }
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .spawn()
            .map_err(|error| transport_spawn_error(program, &error))?;
        if let Some(bytes) = stdin {
            if let Some(mut child_stdin) = child.stdin.take() {
                if let Err(error) = child_stdin.write_all(&bytes).await {
                    return Err(ServiceError::new(format!(
                        "Failed to write remote command stdin: {error}"
                    )));
                }
                let _ = child_stdin.shutdown().await;
            }
        }
        let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return Err(ServiceError::new(format!(
                    "Remote transport process '{program}' failed: {error}"
                )))
            }
            Err(_) => {
                return Err(ServiceError::new(format!(
                    "Remote transport command timed out after {}s",
                    timeout.as_secs()
                ))
                .with_code(REMOTE_CONNECTION_TIMEOUT)
                .with_retryable(true))
            }
        };
        let exit_code = output.status.code().unwrap_or(-1);
        Ok(RawOutput {
            exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    /// Runs one shell command string on the remote target.
    async fn run_remote_shell(
        &self,
        target: &ResolvedTarget,
        command: &str,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> ServiceResult<RawOutput> {
        match &target.target {
            ProfileTarget::Ssh(ssh) => {
                let secret = target
                    .password
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        target
                            .private_key_passphrase
                            .as_deref()
                            .filter(|value| !value.is_empty())
                    });
                let mut ssh_args: Vec<String> = vec![
                    "-o".to_owned(),
                    "ConnectTimeout=10".to_owned(),
                    "-o".to_owned(),
                    "StrictHostKeyChecking=accept-new".to_owned(),
                    "-o".to_owned(),
                    "NumberOfPasswordPrompts=1".to_owned(),
                    "-o".to_owned(),
                    if secret.is_some() {
                        "BatchMode=no".to_owned()
                    } else {
                        "BatchMode=yes".to_owned()
                    },
                    "-p".to_owned(),
                    ssh.port.unwrap_or(22).to_string(),
                    "-l".to_owned(),
                    ssh.username.clone(),
                ];
                if let Some(key_path) = ssh
                    .private_key_path
                    .as_deref()
                    .filter(|value| !value.is_empty())
                {
                    ssh_args.push("-i".to_owned());
                    ssh_args.push(expand_local_tilde(key_path));
                }
                ssh_args.push("--".to_owned());
                ssh_args.push(ssh.host.clone());
                ssh_args.push(command.to_owned());
                if let Some(secret) = secret {
                    if !executable_available("sshpass") {
                        return Err(ServiceError::new(
                            "SSH password/passphrase authentication requires the 'sshpass' executable on PATH; use a private key, SSH agent, or ssh.config alias instead",
                        )
                        .with_code(REMOTE_AUTHENTICATION_UNSUPPORTED)
                        .with_retryable(false));
                    }
                    let mut args = vec!["-e".to_owned()];
                    args.extend(ssh_args);
                    self.run_process(
                        "sshpass",
                        &args,
                        &[("SSHPASS".to_owned(), secret.to_owned())],
                        stdin,
                        timeout,
                    )
                    .await
                } else {
                    self.run_process("ssh", &ssh_args, &[], stdin, timeout)
                        .await
                }
            }
            ProfileTarget::Wsl(wsl) => {
                let program = if cfg!(windows) { "wsl.exe" } else { "wsl" };
                let mut args: Vec<String> = Vec::new();
                if let Some(distro) = wsl.distro.as_deref().filter(|value| !value.is_empty()) {
                    args.push("-d".to_owned());
                    args.push(distro.to_owned());
                }
                if let Some(user) = wsl.user.as_deref().filter(|value| !value.is_empty()) {
                    args.push("-u".to_owned());
                    args.push(user.to_owned());
                }
                args.push("--exec".to_owned());
                args.push("bash".to_owned());
                args.push("-lc".to_owned());
                args.push(command.to_owned());
                self.run_process(program, &args, &[], stdin, timeout).await
            }
            ProfileTarget::Docker(docker) => {
                let container = docker.container.trim();
                let valid = !container.is_empty()
                    && container
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric())
                    && container
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
                if !valid {
                    return Err(ServiceError::new("Invalid Docker container reference"));
                }
                let mut args: Vec<String> = vec!["exec".to_owned()];
                if stdin.is_some() {
                    args.push("-i".to_owned());
                }
                args.push(container.to_owned());
                args.push("sh".to_owned());
                args.push("-lc".to_owned());
                args.push(command.to_owned());
                self.run_process("docker", &args, &[], stdin, timeout).await
            }
        }
    }

    async fn exec_cli(
        &self,
        target: &ResolvedTarget,
        argv: &[String],
        context: &TransportContext,
    ) -> ServiceResult<ExecResult> {
        let command = build_witcode_cli_command(target.kind(), argv);
        let output = self
            .run_remote_shell(target, &command, None, self.command_timeout)
            .await?;
        let _ = context;
        Ok(output.into_exec_result())
    }

    async fn probe_impl(
        &self,
        target: &ResolvedTarget,
        context: &TransportContext,
    ) -> ServiceResult<ProbeResult> {
        context.throw_if_aborted()?;
        let script = build_probe_script();
        let output = self
            .run_remote_shell(target, &script, None, Duration::from_secs(60))
            .await?;
        let result = output.into_exec_result();
        if result.exit_code != 0 {
            let stderr = result.stderr.trim();
            return Err(ServiceError::new(if stderr.is_empty() {
                "Source Server environment probe failed".to_owned()
            } else {
                stderr.to_owned()
            })
            .with_code(REMOTE_PREFLIGHT_FAILED));
        }
        let sections = parse_probe_sections(&result.stdout);
        let get = |key: &str| sections.get(key).map(|value| value.trim().to_owned());
        let mut invalid_fields: Vec<&str> = Vec::new();
        for field in ["PLATFORM", "ARCH", "ROOT"] {
            if sections
                .get(field)
                .map(|value| value.trim().is_empty())
                .unwrap_or(true)
            {
                invalid_fields.push(field);
            }
        }
        if !matches!(get("INSTALLED").as_deref(), Some("0") | Some("1")) {
            invalid_fields.push("INSTALLED");
        }
        if !sections.contains_key("END") {
            invalid_fields.push("END");
        }
        if !invalid_fields.is_empty() {
            let stderr: String = result.stderr.trim().chars().take(2048).collect();
            return Err(ServiceError::new(format!(
                "Source Server environment probe returned incomplete or invalid output: {}{}",
                invalid_fields.join(", "),
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!("; {stderr}")
                }
            ))
            .with_code(REMOTE_PREFLIGHT_FAILED));
        }
        let reported_platform = get("PLATFORM").unwrap_or_default();
        let kernel_ostype = get("KERNEL").unwrap_or_default();
        let platform = resolve_remote_platform(&reported_platform, &kernel_ostype);
        let arch = normalize_remote_arch(&get("ARCH").unwrap_or_default());
        if platform == "win32" {
            return Err(ServiceError::new(
                "当前 remote 模式仅支持 POSIX shell 环境，暂不支持 Windows 原生远程主机",
            )
            .with_code(REMOTE_PLATFORM_UNSUPPORTED));
        }
        if !matches!(platform.as_str(), "linux" | "darwin")
            || !matches!(arch.as_str(), "x64" | "arm64")
        {
            return Err(ServiceError::new(format!(
                "Unsupported remote platform or architecture: {platform}/{arch}"
            ))
            .with_code(REMOTE_PLATFORM_UNSUPPORTED));
        }
        warn_unsupported_libc(&platform, &get("LIBC").unwrap_or_default(), context);
        let installed = get("INSTALLED").as_deref() == Some("1");
        let install_path = get("ROOT").filter(|value| !value.is_empty());
        if !installed {
            return Ok(ProbeResult {
                platform,
                arch,
                installed: false,
                install_path,
                installed_version: None,
                installed_archive_sha256: None,
                downgraded_from: None,
                daemon_status: None,
            });
        }
        let mut installed_archive_sha256 = None;
        if let Some(release_text) = get("RELEASE") {
            if let Ok(Json::Object(release)) = serde_json::from_str::<Json>(&release_text) {
                if let Some(sha) = release.get("archiveSha256").and_then(Json::as_str) {
                    let lowered = sha.to_lowercase();
                    if lowered.len() == 64 && lowered.chars().all(|ch| ch.is_ascii_hexdigit()) {
                        installed_archive_sha256 = Some(lowered);
                    }
                }
            }
        }
        let installed_version = get("VERSION").and_then(|value| read_unique_version(&value));
        let daemon_status = get("STATUS")
            .and_then(|text| read_last_json_line(&text).ok())
            .map(Json::Object)
            .and_then(|value| DaemonStatus::from_json(&value));
        let downgraded_from = read_downgraded_from(
            &get("DOWNGRADE").unwrap_or_default(),
            &get("RELEASEID").unwrap_or_default(),
        );
        Ok(ProbeResult {
            platform,
            arch,
            installed: true,
            install_path,
            installed_version,
            installed_archive_sha256,
            downgraded_from,
            daemon_status,
        })
    }

    async fn ensure_daemon_impl(
        &self,
        target: &ResolvedTarget,
        observed_status: Option<DaemonStatus>,
        context: &TransportContext,
    ) -> ServiceResult<IngressInfo> {
        context.throw_if_aborted()?;
        let observed_ready = observed_status
            .as_ref()
            .filter(|status| status.is_ready())
            .cloned();
        let (status, reused) = match observed_ready {
            Some(status) => {
                context.log("daemon", "Reusing running Source Server", None, None);
                (status, true)
            }
            None => {
                context.log("daemon", "Starting Source Server", None, None);
                let result = self
                    .exec_cli(
                        target,
                        &[
                            "serve".to_owned(),
                            "--daemon".to_owned(),
                            "--json".to_owned(),
                            "--prepare-credentials".to_owned(),
                        ],
                        context,
                    )
                    .await?;
                if result.exit_code != 0 {
                    return Err(structured_command_error(
                        &result,
                        "Source Server daemon failed to start",
                    ));
                }
                let map = read_last_json_line(&result.stdout)?;
                let value = Json::Object(map);
                let status = DaemonStatus::from_json(&value).ok_or_else(|| {
                    ServiceError::new("Source Server daemon status is unavailable")
                })?;
                if status.port.unwrap_or(0) <= 0 {
                    return Err(ServiceError::new(
                        "Source Server daemon did not report a valid ingress port",
                    ));
                }
                let service_registered = status
                    .extra
                    .get("serviceRegistered")
                    .and_then(Json::as_bool);
                if service_registered == Some(false) {
                    let reason = status
                        .extra
                        .get("serviceFallbackReason")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty());
                    context.log(
                        "daemon",
                        match reason {
                            Some(reason) => format!(
                                "Source Server started in detached fallback mode for this remote environment ({reason})"
                            ),
                            None => "Source Server started in detached fallback mode for this remote environment".to_owned(),
                        },
                        None,
                        None,
                    );
                } else if service_registered == Some(true) {
                    context.log(
                        "daemon",
                        "Source Server registered with the remote OS user service manager",
                        None,
                        None,
                    );
                }
                (status, false)
            }
        };
        let port = status
            .port
            .and_then(|value| u16::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                ServiceError::new("Source Server daemon did not report a valid ingress port")
            })?;
        let token_bytes = self
            .read_file_impl(target, "~/.witcode/server/run/ingress-token")
            .await?;
        let ingress_token = String::from_utf8_lossy(&token_bytes).trim().to_owned();
        if ingress_token.is_empty() {
            return Err(ServiceError::new("Source Server ingress token is missing"));
        }
        Ok(IngressInfo {
            port,
            ingress_token,
            reused_probe_status: reused,
        })
    }

    async fn handshake_impl(
        &self,
        target: &ResolvedTarget,
        ingress: &IngressInfo,
        context: &TransportContext,
    ) -> ServiceResult<ServerInfo> {
        context.throw_if_aborted()?;
        let script = format!(
            r#"token=$(tr -d '\r\n' < "$HOME/.witcode/server/run/ingress-token")
url="http://127.0.0.1:{port}/api/server-info"
if command -v curl >/dev/null 2>&1; then
  curl -fsS -H "Authorization: Bearer $token" "$url"
elif command -v wget >/dev/null 2>&1; then
  wget -qO- --header="Authorization: Bearer $token" "$url"
else
  echo "remote host has neither curl nor wget to query Source Server info" >&2
  exit 127
fi"#,
            port = ingress.port,
        );
        let output = self
            .run_remote_shell(target, &script, None, Duration::from_secs(30))
            .await?;
        let result = output.into_exec_result();
        if result.exit_code != 0 {
            let detail = result.stderr.trim();
            let detail = if detail.is_empty() {
                result.stdout.trim()
            } else {
                detail
            };
            return Err(ServiceError::new(if detail.is_empty() {
                "Source Server info request failed".to_owned()
            } else {
                format!("Source Server info request failed: {detail}")
            }));
        }
        let trimmed = result.stdout.trim();
        let parsed: Json = serde_json::from_str(trimmed)
            .or_else(|_| read_last_json_line(trimmed).map(Json::Object))
            .map_err(|error| {
                ServiceError::new(format!("Server info response is invalid: {error}"))
            })?;
        ServerInfo::parse_json(&parsed).map_err(|error| {
            ServiceError::new(format!(
                "Server info response is invalid: {}",
                error.message
            ))
        })
    }

    async fn read_file_impl(&self, target: &ResolvedTarget, path: &str) -> ServiceResult<Vec<u8>> {
        let command = format!("cat {}", remote_shell_path_expr(path));
        let output = self
            .run_remote_shell(target, &command, None, Duration::from_secs(30))
            .await?;
        if output.exit_code != 0 {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(ServiceError::new(if stderr.is_empty() {
                format!("Failed to read remote file: {path}")
            } else {
                format!("Failed to read remote file: {stderr}")
            })
            .with_code(REMOTE_PREFLIGHT_FAILED));
        }
        Ok(output.stdout)
    }

    async fn upload_impl(
        &self,
        target: &ResolvedTarget,
        local_path: &str,
        remote_path: &str,
        context: &TransportContext,
    ) -> ServiceResult<()> {
        context.throw_if_aborted()?;
        let content = tokio::fs::read(local_path).await.map_err(|error| {
            ServiceError::new(format!(
                "Unable to read local archive for upload '{local_path}': {error}"
            ))
            .with_code(REMOTE_UPLOAD_FAILED)
        })?;
        let target_expr = remote_shell_path_expr(remote_path);
        let command = match remote_parent_path(remote_path) {
            Some(parent) => format!(
                "mkdir -p {} && cat > {}",
                remote_shell_path_expr(&parent),
                target_expr
            ),
            None => format!("cat > {target_expr}"),
        };
        let output = self
            .run_remote_shell(target, &command, Some(content), Duration::from_secs(600))
            .await?;
        if output.exit_code != 0 {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(ServiceError::new(if stderr.is_empty() {
                format!("Remote upload failed: {remote_path}")
            } else {
                format!("Remote upload failed: {stderr}")
            })
            .with_code(REMOTE_UPLOAD_FAILED));
        }
        Ok(())
    }

    async fn install_or_update_impl(
        &self,
        target: &ResolvedTarget,
        release: &ReleaseAsset,
        options: InstallOrUpdateOptions,
        context: &TransportContext,
    ) -> ServiceResult<()> {
        context.throw_if_aborted()?;
        let local_archive_path = release
            .local_archive_path
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ServiceError::new("Source Server local archive is unavailable for upload")
                    .with_code(REMOTE_UPLOAD_FAILED)
            })?;
        let operation_id = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0)
        );
        let bootstrap_root = format!("~/.witcode/server/.bootstrap-{operation_id}");
        let remote_archive = format!("{bootstrap_root}/witcode-server.tar.gz");
        context.log(
            "upload",
            format!("Uploading Source Server {}", release.version),
            None,
            None,
        );
        self.upload_impl(target, local_archive_path, &remote_archive, context)
            .await?;
        context.log("extract", "Extracting Source Server files", None, None);
        let env_prefix = if target.kind() != "ssh" {
            "WITCODE_SERVER_SKIP_SERVICE_REGISTRATION=1 "
        } else {
            ""
        };
        let root_expr = remote_shell_path_expr(&bootstrap_root);
        let archive_expr = remote_shell_path_expr(&remote_archive);
        let extract_dir = format!("{root_expr}/extract");
        let mut args = vec![
            format!("{extract_dir}/bin/zcode"),
            "update".to_owned(),
            "--from-archive".to_owned(),
            archive_expr.clone(),
        ];
        if options.force {
            args.push("--force".to_owned());
        }
        if options.allow_downgrade {
            args.push("--allow-downgrade".to_owned());
        }
        args.push("--server-root".to_owned());
        args.push("\"$HOME/.witcode/server\"".to_owned());
        args.push("--json".to_owned());
        args.push("--progress".to_owned());
        args.push("--prepare-credentials".to_owned());
        let update_command = args.join(" ");
        let script = format!(
            "set -eu; trap 'rm -rf {root_expr}' EXIT; rm -rf {extract_dir}; mkdir -p {extract_dir}; tar -xzf {archive_expr} -C {extract_dir} --strip-components=1; {env_prefix}\"$HOME/.witcode/server/.bootstrap-{operation_id}/extract/bin/zcode\" update --from-archive {archive_expr}{force}{downgrade} --server-root \"$HOME/.witcode/server\" --json --progress --prepare-credentials",
            force = if options.force { " --force" } else { "" },
            downgrade = if options.allow_downgrade { " --allow-downgrade" } else { "" },
        );
        let _ = update_command;
        let output = self
            .run_remote_shell(target, &script, None, Duration::from_secs(600))
            .await?;
        let result = output.into_exec_result();
        for line in result.stdout.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            if let Ok(Json::Object(event)) = serde_json::from_str::<Json>(trimmed) {
                if event.get("type").and_then(Json::as_str)
                    == Some("source-server-install-progress")
                {
                    if let Some(phase) = event.get("phase").and_then(Json::as_str) {
                        let message = match phase {
                            "verify-archive" => "Verifying Source Server archive",
                            "extract" => "Extracting Source Server files",
                            "verify" => "Verifying Source Server files",
                            "restart" => "Restarting Source Server",
                            other => other,
                        };
                        context.log(phase, message, None, None);
                    }
                }
            }
        }
        if result.exit_code != 0 {
            return Err(structured_command_error(
                &result,
                "Source Server archive installation failed",
            ));
        }
        let response = read_last_json_line(&result.stdout)?;
        if response.get("ok").and_then(Json::as_bool) == Some(false)
            || response.get("applied").and_then(Json::as_bool) != Some(true)
        {
            return Err(ServiceError::new(
                "Source Server archive installation did not apply the release",
            ));
        }
        context.log(
            "install",
            format!("Source Server {} installed", release.version),
            None,
            None,
        );
        Ok(())
    }
}

impl SourceServerTransport for CliSourceServerTransport {
    fn probe<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ProbeResult>> {
        Box::pin(async move { self.probe_impl(target, &context).await })
    }

    fn install_or_update<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        release: &'a ReleaseAsset,
        options: InstallOrUpdateOptions,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            self.install_or_update_impl(target, release, options, &context)
                .await
        })
    }

    fn ensure_daemon<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        observed_status: Option<DaemonStatus>,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<IngressInfo>> {
        Box::pin(async move {
            self.ensure_daemon_impl(target, observed_status, &context)
                .await
        })
    }

    fn handshake<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        ingress: &'a IngressInfo,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ServerInfo>> {
        Box::pin(async move { self.handshake_impl(target, ingress, &context).await })
    }

    fn exec<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        argv: Vec<String>,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ExecResult>> {
        Box::pin(async move {
            context.throw_if_aborted()?;
            self.exec_cli(target, &argv, &context).await
        })
    }

    fn read_file<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        path: &'a str,
    ) -> BoxFuture<'a, ServiceResult<Vec<u8>>> {
        Box::pin(async move { self.read_file_impl(target, path).await })
    }

    fn upload<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        local_path: &'a str,
        remote_path: &'a str,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            self.upload_impl(target, local_path, remote_path, &context)
                .await
        })
    }

    fn prepare_conversation_workspace<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<String>> {
        Box::pin(async move {
            context.throw_if_aborted()?;
            let script = "mkdir -p \"$HOME/.witcode/workspace/default\" && printf '%s\\n' \"$HOME/.witcode/workspace/default\"";
            let output = self
                .run_remote_shell(target, script, None, Duration::from_secs(30))
                .await?;
            let result = output.into_exec_result();
            if result.exit_code != 0 {
                let detail = result.stderr.trim();
                return Err(ServiceError::new(if detail.is_empty() {
                    "Failed to prepare Source Server conversation workspace".to_owned()
                } else {
                    format!("Failed to prepare Source Server conversation workspace: {detail}")
                }));
            }
            let path = result
                .stdout
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    ServiceError::new("Remote host did not report a conversation workspace path")
                })?;
            Ok(path)
        })
    }
}

pub fn build_witcode_cli_command(kind: &str, argv: &[String]) -> String {
    let has_server_root = argv.iter().any(|arg| arg == "--server-root");
    let starts_daemon = (argv.first().map(String::as_str) == Some("serve")
        && argv.iter().any(|arg| arg == "--daemon"))
        || argv.first().map(String::as_str) == Some("restart");
    let env_prefix = if kind != "ssh" && starts_daemon {
        "WITCODE_SERVER_SKIP_SERVICE_REGISTRATION=1 "
    } else {
        ""
    };
    let mut command = format!("{env_prefix}\"$HOME/.witcode/server/bin/zcode\"");
    for arg in argv {
        command.push(' ');
        command.push_str(&quote_shell_arg(arg));
    }
    if !has_server_root {
        command.push_str(" --server-root \"$HOME/.witcode/server\"");
    }
    command
}

fn build_probe_script() -> String {
    [
        "set +e",
        "printf '__WITCODE_PROBE_PLATFORM__\\n'",
        "uname -s || exit $?",
        "printf '__WITCODE_PROBE_ARCH__\\n'",
        "uname -m || exit $?",
        "printf '__WITCODE_PROBE_ROOT__\\n'",
        "printf '%s\\n' \"$HOME/.witcode/server\"",
        "printf '__WITCODE_PROBE_KERNEL__\\n'",
        "if [ -r /proc/sys/kernel/ostype ]; then cat /proc/sys/kernel/ostype; else printf '\\n'; fi",
        "printf '__WITCODE_PROBE_LIBC__\\n'",
        "if libc_version=$(getconf GNU_LIBC_VERSION 2>/dev/null); then printf '%s\\n' \"$libc_version\"; else for musl_loader in /lib/ld-musl-*.so.1; do if [ -e \"$musl_loader\" ]; then printf 'musl\\n'; break; fi; done; fi",
        "printf '__WITCODE_PROBE_INSTALLED__\\n'",
        "if [ -f \"$HOME/.witcode/server/bin/zcode\" ]; then printf '1\\n'; else printf '0\\n'; fi",
        "printf '__WITCODE_PROBE_RELEASE__\\n'",
        "if [ -r \"$HOME/.witcode/server/current.json\" ]; then cat \"$HOME/.witcode/server/current.json\"; fi",
        "printf '__WITCODE_PROBE_RELEASEID__\\n'",
        "if [ -r \"$HOME/.witcode/server/current.json\" ]; then sed -n 's/^[[:space:]]*\"releaseId\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' \"$HOME/.witcode/server/current.json\" | head -n 1; fi",
        "printf '__WITCODE_PROBE_DOWNGRADE__\\n'",
        "if [ -r \"$HOME/.witcode/server/downgrade.json\" ]; then tr -d '\\r\\n' < \"$HOME/.witcode/server/downgrade.json\"; printf '\\n'; fi",
        "printf '__WITCODE_PROBE_VERSION__\\n'",
        "if [ -r \"$HOME/.witcode/server/current.json\" ]; then sed -n 's/^[[:space:]]*\"version\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' \"$HOME/.witcode/server/current.json\" | head -n 1; fi",
        "printf '__WITCODE_PROBE_STATUS__\\n'",
        "if [ -r \"$HOME/.witcode/server/run/status.json\" ]; then status_pid=$(sed -n 's/^[[:space:]]*\"pid\"[[:space:]]*:[[:space:]]*\\([0-9][0-9]*\\).*/\\1/p' \"$HOME/.witcode/server/run/status.json\" | head -n 1); if [ -n \"$status_pid\" ] && kill -0 \"$status_pid\" 2>/dev/null; then tr -d '\\r\\n' < \"$HOME/.witcode/server/run/status.json\"; printf '\\n'; fi; fi",
        "printf '__WITCODE_PROBE_END__\\n'",
    ]
    .join("; ")
}

fn parse_probe_sections(output: &str) -> HashMap<String, String> {
    static SECTION_RE: OnceLock<Regex> = OnceLock::new();
    let regex = SECTION_RE.get_or_init(|| {
        Regex::new(r"__WITCODE_PROBE_([A-Z]+)__\r?\n").expect("probe section regex")
    });
    let mut sections = HashMap::new();
    let matches: Vec<_> = regex.find_iter(output).collect();
    for (index, matched) in matches.iter().enumerate() {
        let Some(captures) = regex.captures(matched.as_str()) else {
            continue;
        };
        let Some(name) = captures.get(1) else {
            continue;
        };
        let value_start = matched.end();
        let value_end = matches
            .get(index + 1)
            .map(|next| next.start())
            .unwrap_or(output.len());
        sections.insert(
            name.as_str().to_owned(),
            output[value_start..value_end].to_owned(),
        );
    }
    sections
}

fn normalize_remote_platform(raw: &str) -> String {
    let token = raw.trim().to_lowercase();
    match token.as_str() {
        "darwin" | "macos" => "darwin".to_owned(),
        "linux" | "gnu/linux" => "linux".to_owned(),
        "windows_nt" => "win32".to_owned(),
        other
            if other.starts_with("mingw")
                || other.starts_with("msys")
                || other.starts_with("cygwin") =>
        {
            "win32".to_owned()
        }
        other => other.to_owned(),
    }
}

fn normalize_remote_arch(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "x86_64" | "amd64" => "x64".to_owned(),
        "aarch64" | "arm64e" => "arm64".to_owned(),
        other => other.to_owned(),
    }
}

fn resolve_remote_platform(reported: &str, kernel_ostype: &str) -> String {
    let reported = normalize_remote_platform(reported);
    let kernel = normalize_remote_platform(kernel_ostype);
    if reported == "darwin" && kernel == "linux" {
        "linux".to_owned()
    } else {
        reported
    }
}

fn warn_unsupported_libc(platform: &str, libc_text: &str, context: &TransportContext) {
    if platform != "linux" {
        return;
    }
    let text = libc_text.trim().to_lowercase();
    let detected = if let Some(rest) = text.strip_prefix("glibc ") {
        let mut parts = rest.split('.');
        let major: u64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let minor: u64 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        if major > 2 || (major == 2 && minor >= 28) {
            None
        } else {
            Some(format!("Remote glibc {major}.{minor} is older than"))
        }
    } else if text == "musl" {
        Some("Remote uses musl libc instead of".to_owned())
    } else {
        None
    };
    if let Some(detected) = detected {
        context.log(
            "probe",
            format!(
                "{detected} glibc 2.28 required by the bundled WitCode Source Server runtime. WitCode Source Server may fail to start. Continuing installation or connection."
            ),
            Some("warn"),
            None,
        );
    }
}

fn read_downgraded_from(marker_text: &str, current_release_id: &str) -> Option<String> {
    if marker_text.trim().is_empty() || current_release_id.trim().is_empty() {
        return None;
    }
    let Ok(Json::Object(marker)) = serde_json::from_str::<Json>(marker_text) else {
        return None;
    };
    let release_id = marker.get("releaseId").and_then(Json::as_str)?;
    if release_id != current_release_id.trim() {
        return None;
    }
    marker
        .get("fromVersion")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn remote_shell_path_expr(path: &str) -> String {
    if path == "~" {
        "\"$HOME\"".to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", quote_shell_arg(rest))
    } else {
        quote_shell_arg(path)
    }
}

fn remote_parent_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    let index = trimmed.rfind('/')?;
    if index == 0 {
        return Some("/".to_owned());
    }
    let parent = &trimmed[..index];
    if parent.is_empty() {
        None
    } else {
        Some(parent.to_owned())
    }
}

fn expand_local_tilde(path: &str) -> String {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    if let Some(home) = home {
        if path == "~" {
            return home.to_string_lossy().into_owned();
        }
        if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_owned()
}

fn executable_available(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let direct = dir.join(name);
        if direct.is_file() {
            return true;
        }
        if cfg!(windows) && !name.contains('.') {
            for extension in ["exe", "cmd", "bat", "com"] {
                if dir.join(format!("{name}.{extension}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Helper used by tests: builds the JSON shape of the default `/api/server-info`.
pub fn server_info_fixture(server_id: &str, version: &str) -> Json {
    json!({
        "serverId": server_id,
        "version": version,
        "protocolVersion": 1,
        "authRequired": true,
        "workspaces": [{ "path": "/workspace/project", "label": "project" }],
        "compatibility": {
            "schemaVersion": 1,
            "productVersion": version,
            "minCompatibleVersion": version,
        },
        "migration": { "failedPathCount": 0 },
        "identity": { "osUser": "tester", "hostname": "devbox" },
        "capabilities": { "desktopContinuous": true, "websocketRpc": true },
    })
}

// Keep helper types referenced for callers that construct ExecResult from maps.
pub fn exec_result_from_map(map: &Map<String, Json>) -> ExecResult {
    let exit_code = map
        .get("exitCode")
        .and_then(crate::wire::json_integer)
        .unwrap_or(0) as i32;
    let stdout = map
        .get("stdout")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    let stderr = map
        .get("stderr")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    ExecResult {
        exit_code,
        stdout,
        stderr,
    }
}

// Keep read_server_command_result re-exported for management callers.
pub use crate::transport::read_server_command_result as read_command_result;

#[allow(dead_code)]
fn _assert_read_result_used(result: &ExecResult) -> ServiceResult<Map<String, Json>> {
    read_server_command_result(result, "command failed")
}
