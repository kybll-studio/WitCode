//! Local environment discovery: SSH config aliases, Docker/WSL detection and stdio tap dev state.
//!
//! All parsers are pure and unit-tested; only the thin handler wrappers spawn OS commands,
//! always with a bounded timeout and capped output capture.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::platform::open::current_platform_name;
use crate::platform::system::resolve_config_dir;

pub const MAX_SSH_ALIAS_COUNT: usize = 200;
pub const MAX_SSH_INCLUDE_DEPTH: usize = 8;
const COMMAND_OUTPUT_CAP: usize = 8 * 1024 * 1024;
const DOCKER_TIMEOUT: Duration = Duration::from_secs(8);
const WSL_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConfigAliasOption {
    pub alias: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WslDistro {
    pub name: String,
    pub is_default: bool,
    pub state: String,
    pub version: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockerContainerInfo {
    pub id: String,
    pub image: String,
    pub name: String,
    pub state: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WitCodeStdioTapDevState {
    pub enabled: bool,
    pub visible: bool,
    pub log_dir: String,
    pub state_path: String,
}

// ---------------------------------------------------------------------------
// Bounded child process execution
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct CommandOutput {
    pub success: bool,
    pub status_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

fn read_capped<R: Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if output.len() < cap {
                        let take = (cap - output.len()).min(read);
                        output.extend_from_slice(&buffer[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        output
    })
}

fn run_command_with_timeout(
    program: &OsStr,
    args: &[&str],
    timeout: Duration,
    extra_env: &[(&str, &str)],
) -> Result<CommandOutput, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to start {}: {error}", program.to_string_lossy()))?;
    let stdout_handle = child
        .stdout
        .take()
        .map(|stdout| read_capped(stdout, COMMAND_OUTPUT_CAP));
    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| read_capped(stderr, COMMAND_OUTPUT_CAP));

    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    Ok(CommandOutput {
        success: status.is_some_and(|status| status.success()) && !timed_out,
        status_code: status.and_then(|status| status.code()),
        stdout,
        stderr,
        timed_out,
    })
}

// ---------------------------------------------------------------------------
// SSH config alias parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshBlock {
    pub patterns: Vec<String>,
    pub directives: Vec<(String, String)>,
    pub source: String,
    pub from_host_directive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigEntry {
    Block(SshBlock),
    Include { source: String, tokens: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshAliasMeta {
    pub alias: String,
    pub source: String,
}

/// Splits an SSH config line into tokens, honouring quotes and the restricted backslash escapes
/// that OpenSSH accepts (Windows paths keep their literal backslashes).
pub fn split_ssh_tokens(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(active_quote) = quote {
            if ch == '\\' {
                match chars.get(index + 1) {
                    None => current.push('\\'),
                    Some(&next) if next == active_quote || next == '\\' => {
                        current.push(next);
                        index += 1;
                    }
                    Some(_) => current.push('\\'),
                }
            } else if ch == active_quote {
                quote = None;
            } else {
                current.push(ch);
            }
            index += 1;
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            '\\' => match chars.get(index + 1) {
                None => current.push('\\'),
                Some(&next) if next.is_whitespace() || matches!(next, '\\' | '\'' | '"' | '#') => {
                    current.push(next);
                    index += 1;
                }
                Some(_) => current.push('\\'),
            },
            c => current.push(c),
        }
        index += 1;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

pub fn strip_ssh_inline_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(active_quote) = quote {
            if ch == active_quote {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '#' => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_config_entries(content: &str, source: &str) -> Vec<ConfigEntry> {
    let mut entries = vec![ConfigEntry::Block(SshBlock {
        patterns: vec!["*".to_owned()],
        directives: Vec::new(),
        source: source.to_owned(),
        from_host_directive: false,
    })];
    for raw_line in content.split('\n') {
        let stripped = strip_ssh_inline_comment(raw_line.trim_end_matches('\r')).trim();
        if stripped.is_empty() {
            continue;
        }
        let tokens = split_ssh_tokens(stripped);
        let Some(raw_key) = tokens.first() else {
            continue;
        };
        let key = raw_key.to_ascii_lowercase();
        if key == "include" {
            if tokens.len() > 1 {
                entries.push(ConfigEntry::Include {
                    source: source.to_owned(),
                    tokens: tokens[1..].to_vec(),
                });
            }
            continue;
        }
        if key == "host" {
            entries.push(ConfigEntry::Block(SshBlock {
                patterns: tokens[1..].to_vec(),
                directives: Vec::new(),
                source: source.to_owned(),
                from_host_directive: true,
            }));
            continue;
        }
        if tokens.len() < 2 {
            continue;
        }
        let value = tokens[1..].join(" ");
        if let Some(ConfigEntry::Block(block)) = entries.last_mut() {
            block.directives.push((key, value));
        }
    }
    entries
}

fn join_under_home(home: &Path, rest: &str) -> String {
    let mut path = home.to_path_buf();
    for part in rest.split(['/', '\\']).filter(|part| !part.is_empty()) {
        path.push(part);
    }
    path.to_string_lossy().into_owned()
}

pub fn expand_home_token(raw_path: &str, home: &Path) -> String {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let home_text = home.to_string_lossy().into_owned();
    let with_home_var = if trimmed == "%d" {
        home_text.clone()
    } else if let Some(rest) = trimmed
        .strip_prefix("%d/")
        .or_else(|| trimmed.strip_prefix("%d\\"))
    {
        join_under_home(home, rest)
    } else {
        trimmed.to_owned()
    };
    if with_home_var == "~" {
        return home_text;
    }
    if let Some(rest) = with_home_var
        .strip_prefix("~/")
        .or_else(|| with_home_var.strip_prefix("~\\"))
    {
        return join_under_home(home, rest);
    }
    with_home_var
}

fn is_connectable_alias_pattern(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() || trimmed == "*" || trimmed.starts_with('!') {
        return false;
    }
    !trimmed.contains(['?', '*', '[', '\\', ']'])
}

pub fn build_alias_metas(blocks: &[SshBlock]) -> Vec<SshAliasMeta> {
    let mut aliases = Vec::new();
    let mut seen = HashSet::new();
    for block in blocks {
        if !block.from_host_directive || block.patterns.len() != 1 {
            continue;
        }
        let alias = block.patterns[0].trim();
        if alias.is_empty()
            || !is_connectable_alias_pattern(alias)
            || !seen.insert(alias.to_owned())
        {
            continue;
        }
        aliases.push(SshAliasMeta {
            alias: alias.to_owned(),
            source: block.source.clone(),
        });
        if aliases.len() >= MAX_SSH_ALIAS_COUNT {
            break;
        }
    }
    aliases
}

/// Wildcard match supporting `*` (any run) and `?` (single char).
pub fn wildcard_match(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let (mut p, mut v) = (0_usize, 0_usize);
    let mut star: Option<usize> = None;
    let mut star_value = 0_usize;
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            star_value = v;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            star_value += 1;
            v = star_value;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn match_host_pattern(pattern: &str, alias: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains(['*', '?']) {
        return pattern == alias;
    }
    wildcard_match(pattern, alias)
}

fn block_matches_alias(patterns: &[String], alias: &str) -> bool {
    let mut matched_positive = false;
    for raw_pattern in patterns {
        let pattern = raw_pattern.trim();
        if pattern.is_empty() {
            continue;
        }
        if let Some(negated) = pattern.strip_prefix('!') {
            if !negated.is_empty() && match_host_pattern(negated, alias) {
                return false;
            }
            continue;
        }
        if match_host_pattern(pattern, alias) {
            matched_positive = true;
        }
    }
    matched_positive
}

fn to_valid_port(raw: &str) -> Option<u16> {
    let parsed = raw.trim().parse::<u32>().ok()?;
    if (1..=65_535).contains(&parsed) {
        Some(parsed as u16)
    } else {
        None
    }
}

fn normalize_identity_path(raw: &str, home: &Path) -> Option<String> {
    let expanded = expand_home_token(raw, home);
    let trimmed = expanded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub fn build_fallback_options(
    blocks: &[SshBlock],
    metas: &[SshAliasMeta],
    home: &Path,
) -> Vec<SshConfigAliasOption> {
    metas
        .iter()
        .map(|meta| {
            let mut host: Option<String> = None;
            let mut port: Option<u16> = None;
            let mut username: Option<String> = None;
            let mut private_key_path: Option<String> = None;
            for block in blocks {
                if !block_matches_alias(&block.patterns, &meta.alias) {
                    continue;
                }
                for (key, value) in &block.directives {
                    match key.as_str() {
                        "hostname" => {
                            if host.is_none() {
                                let trimmed = value.trim();
                                if !trimmed.is_empty() {
                                    host = Some(trimmed.to_owned());
                                }
                            }
                        }
                        "port" => {
                            if port.is_none() {
                                port = to_valid_port(value);
                            }
                        }
                        "user" => {
                            if username.is_none() {
                                let trimmed = value.trim();
                                if !trimmed.is_empty() {
                                    username = Some(trimmed.to_owned());
                                }
                            }
                        }
                        "identityfile" if private_key_path.is_none() => {
                            private_key_path = normalize_identity_path(value, home);
                        }
                        _ => {}
                    }
                }
            }
            SshConfigAliasOption {
                host: Some(host.unwrap_or_else(|| meta.alias.clone())),
                port,
                username,
                private_key_path,
                source: Some(meta.source.clone()),
                alias: meta.alias.clone(),
            }
        })
        .collect()
}

fn has_glob_pattern(value: &str) -> bool {
    value.contains(['*', '?'])
}

fn expand_glob_pattern(pattern: &Path) -> Vec<PathBuf> {
    use std::path::Component;
    let mut candidates = vec![PathBuf::new()];
    for component in pattern.components() {
        let text = component.as_os_str().to_string_lossy().into_owned();
        // Only normal path components can be globs; prefixes (e.g. `\\?\C:`) contain `?`
        // characters that must not be interpreted as wildcards.
        let wildcard = matches!(component, Component::Normal(_)) && text.contains(['*', '?']);
        if !wildcard {
            for candidate in &mut candidates {
                candidate.push(component.as_os_str());
            }
            continue;
        }
        let mut next = Vec::new();
        for base in &candidates {
            let read_target: &Path = if base.as_os_str().is_empty() {
                Path::new(".")
            } else {
                base.as_path()
            };
            let Ok(entries) = fs::read_dir(read_target) else {
                continue;
            };
            let mut names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
            names.sort();
            for name in names {
                if wildcard_match(&text, &name.to_string_lossy()) {
                    let mut candidate = base.clone();
                    candidate.push(name);
                    next.push(candidate);
                }
            }
        }
        candidates = next;
        if candidates.is_empty() {
            break;
        }
    }
    candidates
        .into_iter()
        .filter(|path| {
            fs::metadata(path)
                .map(|meta| meta.is_file())
                .unwrap_or(false)
        })
        .collect()
}

fn resolve_include_targets(tokens: &[String], base_dir: &Path, home: &Path) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut visited = HashSet::new();
    for token in tokens {
        let expanded = expand_home_token(token, home);
        if expanded.is_empty() {
            continue;
        }
        let raw = Path::new(&expanded);
        let absolute = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            base_dir.join(raw)
        };
        if !has_glob_pattern(&expanded) {
            if absolute.is_file() && visited.insert(absolute.clone()) {
                results.push(absolute);
            }
            continue;
        }
        for matched in expand_glob_pattern(&absolute) {
            if visited.insert(matched.clone()) {
                results.push(matched);
            }
        }
    }
    results
}

fn load_config_blocks(
    config_path: &Path,
    home: &Path,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> Vec<SshBlock> {
    if depth > MAX_SSH_INCLUDE_DEPTH {
        return Vec::new();
    }
    let normalized = fs::canonicalize(config_path)
        .map(crate::platform::open::strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| config_path.to_path_buf());
    if !visited.insert(normalized.clone()) {
        return Vec::new();
    }
    let Ok(content) = fs::read_to_string(&normalized) else {
        return Vec::new();
    };
    let source = normalized.to_string_lossy().into_owned();
    let base_dir = normalized
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut blocks = Vec::new();
    for entry in parse_config_entries(&content, &source) {
        match entry {
            ConfigEntry::Block(block) => blocks.push(block),
            ConfigEntry::Include { tokens, .. } => {
                for include_path in resolve_include_targets(&tokens, &base_dir, home) {
                    blocks.extend(load_config_blocks(&include_path, home, visited, depth + 1));
                }
            }
        }
    }
    blocks
}

pub fn list_ssh_config_aliases_in(home: &Path) -> Vec<SshConfigAliasOption> {
    let root_config = home.join(".ssh").join("config");
    if !root_config.is_file() {
        return Vec::new();
    }
    let mut visited = HashSet::new();
    let blocks = load_config_blocks(&root_config, home, &mut visited, 0);
    let metas = build_alias_metas(&blocks);
    if metas.is_empty() {
        return Vec::new();
    }
    build_fallback_options(&blocks, &metas, home)
}

pub fn list_ssh_config_aliases(app: &tauri::AppHandle) -> Value {
    let home = crate::platform::system::resolve_home_dir(app);
    let options = home
        .map(|home| list_ssh_config_aliases_in(&home))
        .unwrap_or_default();
    serde_json::to_value(options).unwrap_or_else(|_| Value::Array(Vec::new()))
}

// ---------------------------------------------------------------------------
// Docker detection
// ---------------------------------------------------------------------------

pub fn real_is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
    }
}

fn docker_executable_names(platform: &str) -> &'static [&'static str] {
    if platform == "win32" {
        &["docker.exe", "docker.cmd", "docker.bat", "docker"]
    } else {
        &["docker"]
    }
}

pub fn fallback_docker_commands(platform: &str, home: &Path) -> Vec<PathBuf> {
    match platform {
        "darwin" => vec![
            PathBuf::from("/usr/local/bin/docker"),
            PathBuf::from("/opt/homebrew/bin/docker"),
            PathBuf::from("/Applications/OrbStack.app/Contents/MacOS/xbin/docker"),
            home.join(".orbstack/bin/docker"),
            PathBuf::from("/Applications/Docker.app/Contents/Resources/bin/docker"),
        ],
        "linux" => vec![
            PathBuf::from("/usr/local/bin/docker"),
            PathBuf::from("/usr/bin/docker"),
            PathBuf::from("/snap/bin/docker"),
        ],
        "win32" => vec![
            PathBuf::from(r"C:\Program Files\Docker\Docker\resources\bin\docker.exe"),
            PathBuf::from(r"C:\ProgramData\DockerDesktop\version-bin\docker.exe"),
        ],
        _ => Vec::new(),
    }
}

pub fn resolve_docker_command(
    platform: &str,
    path_var: &str,
    home: &Path,
    is_executable: &dyn Fn(&Path) -> bool,
) -> String {
    let delimiter = if platform == "win32" { ';' } else { ':' };
    let names = docker_executable_names(platform);
    for directory in path_var.split(delimiter) {
        let trimmed = directory.trim();
        if trimmed.is_empty() {
            continue;
        }
        for name in names {
            let candidate = Path::new(trimmed).join(name);
            if is_executable(&candidate) {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    for candidate in fallback_docker_commands(platform, home) {
        if is_executable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "docker".to_owned()
}

pub fn parse_docker_container_list(raw_output: &str) -> Vec<DockerContainerInfo> {
    let normalized = raw_output.replace('\r', "");
    let mut containers = Vec::new();
    for line in normalized.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = parsed.get("ID").and_then(Value::as_str) else {
            continue;
        };
        let Some(names) = parsed.get("Names").and_then(Value::as_str) else {
            continue;
        };
        if id.is_empty() || names.is_empty() {
            continue;
        }
        let text = |key: &str| {
            parsed
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        containers.push(DockerContainerInfo {
            id: id.to_owned(),
            image: text("Image"),
            name: names.to_owned(),
            state: text("State"),
            status: text("Status"),
        });
    }
    containers
}

fn resolve_docker_for_current_platform() -> String {
    let platform = current_platform_name();
    let path_var = std::env::var("PATH").unwrap_or_default();
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    resolve_docker_command(platform, &path_var, &home, &real_is_executable_file)
}

fn docker_error_message(output: &CommandOutput, fallback: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !stdout.is_empty() {
        return stdout;
    }
    if let Some(code) = output.status_code {
        format!("{fallback} (exit code {code})")
    } else {
        fallback.to_owned()
    }
}

pub fn is_docker_available() -> bool {
    let program = resolve_docker_for_current_platform();
    match run_command_with_timeout(
        OsStr::new(&program),
        &["version", "--format", "{{.Server.Version}}"],
        DOCKER_TIMEOUT,
        &[],
    ) {
        Ok(output) => output.success,
        Err(_) => false,
    }
}

pub fn list_docker_containers() -> Result<Vec<DockerContainerInfo>, String> {
    let program = resolve_docker_for_current_platform();
    let output = run_command_with_timeout(
        OsStr::new(&program),
        &["ps", "--format", "{{json .}}"],
        DOCKER_TIMEOUT,
        &[],
    )?;
    if output.timed_out {
        return Err("docker ps timed out".to_owned());
    }
    if !output.success {
        return Err(docker_error_message(&output, "docker ps failed"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_docker_container_list(&stdout))
}

// ---------------------------------------------------------------------------
// WSL detection
// ---------------------------------------------------------------------------

/// Decodes `wsl.exe` output, which is commonly UTF-16LE (with NUL bytes) on Windows.
pub fn decode_wsl_output(buffer: &[u8]) -> String {
    if buffer.is_empty() {
        return String::new();
    }
    if buffer.contains(&0) {
        let (pairs, _) = buffer.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        char::decode_utf16(units)
            .map(|item| item.unwrap_or('\u{FFFD}'))
            .collect()
    } else {
        String::from_utf8_lossy(buffer).into_owned()
    }
}

fn normalize_wsl_output(raw: &str) -> String {
    raw.replace('\0', "")
        .trim_start_matches('\u{FEFF}')
        .replace('\r', "")
}

pub fn parse_wsl_distro_list(raw_output: &str) -> Vec<WslDistro> {
    let normalized = normalize_wsl_output(raw_output);
    let mut distros = Vec::new();
    for line in normalized.split('\n') {
        let line = line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        // Split on runs of two or more spaces, matching upstream's column layout; single spaces
        // stay inside a column (distro names may contain spaces).
        let mut columns: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut space_run = 0_usize;
        for ch in line.trim().chars() {
            if ch.is_whitespace() {
                space_run += 1;
                if space_run == 2 && !current.is_empty() {
                    columns.push(current.trim().to_owned());
                    current.clear();
                }
            } else {
                if space_run == 1 && !current.is_empty() {
                    current.push(' ');
                }
                space_run = 0;
                current.push(ch);
            }
        }
        if !current.trim().is_empty() {
            columns.push(current.trim().to_owned());
        }
        let cleaned: Vec<String> = columns
            .into_iter()
            .map(|part| part.trim().to_owned())
            .filter(|part| !part.is_empty())
            .collect();
        if cleaned.len() < 3 {
            continue;
        }
        let version_token = cleaned.last().map(String::as_str).unwrap_or("");
        let Ok(parsed_version) = version_token.parse::<i32>() else {
            continue;
        };
        let state = cleaned.get(cleaned.len() - 2).cloned().unwrap_or_default();
        let name_token = cleaned[..cleaned.len() - 2].join(" ");
        let name_token = name_token.trim();
        let is_default = name_token.starts_with('*');
        let name = name_token.trim_start_matches('*').trim();
        if name.is_empty() {
            continue;
        }
        distros.push(WslDistro {
            name: name.to_owned(),
            is_default,
            state,
            version: match parsed_version {
                1 => Some(1),
                2 => Some(2),
                _ => None,
            },
        });
    }
    distros
}

pub fn list_wsl_distros() -> Result<Vec<WslDistro>, String> {
    if current_platform_name() != "win32" {
        return Ok(Vec::new());
    }
    let output = run_command_with_timeout(
        OsStr::new("wsl.exe"),
        &["-l", "-v", "--all"],
        WSL_TIMEOUT,
        &[],
    )?;
    if output.timed_out {
        return Err("wsl.exe -l -v --all timed out".to_owned());
    }
    let stdout_text = normalize_wsl_output(&decode_wsl_output(&output.stdout));
    if !output.success {
        let stderr_text = normalize_wsl_output(&decode_wsl_output(&output.stderr))
            .trim()
            .to_owned();
        let detail = if !stderr_text.is_empty() {
            stderr_text
        } else if !stdout_text.trim().is_empty() {
            stdout_text.trim().to_owned()
        } else if let Some(code) = output.status_code {
            format!("wsl.exe failed (exit code {code})")
        } else {
            "wsl.exe failed".to_owned()
        };
        return Err(detail);
    }
    Ok(parse_wsl_distro_list(&stdout_text))
}

// ---------------------------------------------------------------------------
// stdio tap dev state
// ---------------------------------------------------------------------------

pub fn read_stdio_tap_dev_state(
    config_dir: &Path,
    runtime_env: Option<&str>,
) -> WitCodeStdioTapDevState {
    let visible = runtime_env.map(str::trim) == Some("development");
    let dev_dir = config_dir.join("dev");
    let state_path = dev_dir.join("witcode-stdio-tap.json");
    let log_dir = dev_dir.join("stdio-traffic");
    let file_enabled = fs::read_to_string(&state_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    WitCodeStdioTapDevState {
        enabled: visible && file_enabled,
        visible,
        log_dir: log_dir.to_string_lossy().into_owned(),
        state_path: state_path.to_string_lossy().into_owned(),
    }
}

pub fn get_witcode_stdio_tap_dev_state(app: &tauri::AppHandle) -> Value {
    let config_dir = resolve_config_dir(app).unwrap_or_default();
    let runtime_env = std::env::var("WITCODE_RUNTIME_ENV").ok();
    let state = read_stdio_tap_dev_state(&config_dir, runtime_env.as_deref());
    serde_json::to_value(state).unwrap_or(Value::Null)
}

fn format_iso_utc_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = crate::platform::files::civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Persists the stdio tap dev proxy toggle (`dev/witcode-stdio-tap.json`). The effective `enabled`
/// flag is always forced off outside development runtimes.
pub fn set_stdio_tap_dev_enabled_in_dir(
    config_dir: &Path,
    runtime_env: Option<&str>,
    enabled: bool,
) -> Result<WitCodeStdioTapDevState, String> {
    let visible = runtime_env.map(str::trim) == Some("development");
    let dev_dir = config_dir.join("dev");
    fs::create_dir_all(&dev_dir)
        .map_err(|error| format!("failed to create stdio tap dev directory: {error}"))?;
    let state_path = dev_dir.join("witcode-stdio-tap.json");
    crate::platform::settings::write_json_atomic(
        &state_path,
        &serde_json::json!({
            "enabled": visible && enabled,
            "updatedAt": format_iso_utc_now(),
        }),
    )?;
    Ok(read_stdio_tap_dev_state(config_dir, runtime_env))
}

/// Toggles the dev stdio tap proxy from the desktop menu command.
pub fn toggle_witcode_stdio_tap_dev_proxy(app: &tauri::AppHandle) -> Result<Value, String> {
    let config_dir = resolve_config_dir(app)
        .ok_or_else(|| "failed to resolve WitCode config directory".to_owned())?;
    let runtime_env = std::env::var("WITCODE_RUNTIME_ENV").ok();
    let current = read_stdio_tap_dev_state(&config_dir, runtime_env.as_deref());
    let next =
        set_stdio_tap_dev_enabled_in_dir(&config_dir, runtime_env.as_deref(), !current.enabled)?;
    serde_json::to_value(next)
        .map_err(|error| format!("failed to serialize stdio tap state: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("witcode-remote-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ssh_tokenizer_and_comment_stripping_respect_quotes_and_windows_paths() {
        assert_eq!(
            split_ssh_tokens(strip_ssh_inline_comment(r#"Host box  # comment"#).trim()),
            vec!["Host", "box"]
        );
        assert_eq!(strip_ssh_inline_comment("Host box # comment"), "Host box ");
        assert_eq!(
            strip_ssh_inline_comment("Host \"a#b\" # c"),
            "Host \"a#b\" "
        );
        assert_eq!(
            split_ssh_tokens(r#"IdentityFile "C:\Users\me\My Keys\id_ed25519""#),
            vec!["IdentityFile", r"C:\Users\me\My Keys\id_ed25519"]
        );
        assert_eq!(
            split_ssh_tokens(r"HostName example.com User me"),
            vec!["HostName", "example.com", "User", "me"]
        );
        assert_eq!(
            split_ssh_tokens(r#"ProxyCommand ssh -W "%h:%p" jump"#),
            vec!["ProxyCommand", "ssh", "-W", "%h:%p", "jump"]
        );
        assert_eq!(
            split_ssh_tokens(r"IdentityFile C:\Users\me\id_rsa"),
            vec!["IdentityFile", r"C:\Users\me\id_rsa"]
        );
    }

    #[test]
    fn ssh_parser_extracts_aliases_with_directives_and_filters_globs() {
        let home = Path::new("/home/me");
        let config = r#"
Host *
  ServerAliveInterval 60

Host prod
  HostName prod.example.com
  User deploy
  Port 2222
  IdentityFile ~/.ssh/prod_key

Host staging
  HostName 10.0.0.5
  Port notaport
  User admin

Host web-* db?
  HostName ignored.example.com

Host !blocked fallback
  HostName ignored2.example.com

Host prod
  HostName duplicate.example.com

Host windows-box
  HostName win.example.com
  IdentityFile C:\keys\win_rsa
"#;
        let blocks = parse_config_entries(config, "/home/me/.ssh/config")
            .into_iter()
            .filter_map(|entry| match entry {
                ConfigEntry::Block(block) => Some(block),
                ConfigEntry::Include { .. } => None,
            })
            .collect::<Vec<_>>();
        let metas = build_alias_metas(&blocks);
        assert_eq!(
            metas
                .iter()
                .map(|meta| meta.alias.as_str())
                .collect::<Vec<_>>(),
            vec!["prod", "staging", "windows-box"]
        );
        let options = build_fallback_options(&blocks, &metas, home);
        assert_eq!(options[0].alias, "prod");
        assert_eq!(options[0].host.as_deref(), Some("prod.example.com"));
        assert_eq!(options[0].port, Some(2222));
        assert_eq!(options[0].username.as_deref(), Some("deploy"));
        assert_eq!(
            options[0].private_key_path.clone(),
            Some(
                Path::new("/home/me")
                    .join(".ssh")
                    .join("prod_key")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(options[0].source.as_deref(), Some("/home/me/.ssh/config"));

        assert_eq!(options[1].alias, "staging");
        assert_eq!(options[1].host.as_deref(), Some("10.0.0.5"));
        assert_eq!(options[1].port, None);
        assert_eq!(options[1].username.as_deref(), Some("admin"));

        assert_eq!(options[2].alias, "windows-box");
        assert_eq!(options[2].host.as_deref(), Some("win.example.com"));
        assert_eq!(
            options[2].private_key_path.as_deref(),
            Some(r"C:\keys\win_rsa")
        );
    }

    #[test]
    fn ssh_host_fallbacks_use_alias_and_apply_wildcards() {
        let home = Path::new("/home/me");
        let config = r#"
Host *
  User globaluser
  Port 2200

Host alpha beta
  HostName shared.example.com

Host team-*
  User teamuser

Host team-special
  HostName special.example.com
"#;
        let blocks = parse_config_entries(config, "src")
            .into_iter()
            .filter_map(|entry| match entry {
                ConfigEntry::Block(block) => Some(block),
                ConfigEntry::Include { .. } => None,
            })
            .collect::<Vec<_>>();
        let metas = vec![
            SshAliasMeta {
                alias: "single".to_owned(),
                source: "src".to_owned(),
            },
            SshAliasMeta {
                alias: "team-special".to_owned(),
                source: "src".to_owned(),
            },
        ];
        let options = build_fallback_options(&blocks, &metas, home);
        assert_eq!(options[0].host.as_deref(), Some("single"));
        assert_eq!(options[0].username.as_deref(), Some("globaluser"));
        assert_eq!(options[0].port, Some(2200));
        assert_eq!(options[1].host.as_deref(), Some("special.example.com"));
        assert_eq!(options[1].username.as_deref(), Some("globaluser"));
        assert!(block_matches_alias(&["team-*".to_owned()], "team-special"));
        assert!(!block_matches_alias(
            &["*.example.com".to_owned(), "!bad.example.com".to_owned()],
            "bad.example.com"
        ));
        assert!(block_matches_alias(
            &["*.example.com".to_owned(), "!bad.example.com".to_owned()],
            "good.example.com"
        ));
    }

    #[test]
    fn ssh_config_loader_follows_relative_globs_tilde_includes_and_cycles() {
        let home = temp_dir("ssh-home");
        let ssh_dir = home.join(".ssh");
        let conf_d = ssh_dir.join("conf.d");
        fs::create_dir_all(&conf_d).unwrap();
        fs::write(
            ssh_dir.join("config"),
            "Include conf.d/*.conf\nInclude ~/.ssh/extra\nHost root-box\n  HostName root.example.com\n",
        )
        .unwrap();
        fs::write(
            conf_d.join("a.conf"),
            "Host alpha\n  HostName alpha.example.com\n  IdentityFile %d/.ssh/alpha_key\nInclude ../config\n",
        )
        .unwrap();
        fs::write(conf_d.join("b.conf"), "Host beta\n  User beta-user\n").unwrap();
        fs::write(conf_d.join("ignored.txt"), "Host nope\n").unwrap();
        fs::write(
            ssh_dir.join("extra"),
            "Host gamma\n  HostName gamma.example.com\n  Port 2022\n",
        )
        .unwrap();

        let options = list_ssh_config_aliases_in(&home);
        let aliases: Vec<&str> = options.iter().map(|option| option.alias.as_str()).collect();
        assert_eq!(aliases, vec!["alpha", "beta", "gamma", "root-box"]);
        assert_eq!(
            options[0].private_key_path.as_deref(),
            Some(
                home.join(".ssh")
                    .join("alpha_key")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(options[1].host.as_deref(), Some("beta"));
        assert_eq!(options[1].username.as_deref(), Some("beta-user"));
        assert_eq!(options[2].port, Some(2022));
        assert!(list_ssh_config_aliases_in(&temp_dir("ssh-empty")).is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn docker_command_resolution_and_output_parsing() {
        let home = Path::new("/home/me");
        let custom_docker = Path::new("/opt/custom").join("docker");
        let usr_local_docker = Path::new("/usr/local/bin").join("docker");
        let is_exec = |path: &Path| path == custom_docker || path == usr_local_docker;
        assert_eq!(
            resolve_docker_command("linux", ":/opt/custom:/bin", home, &is_exec),
            custom_docker.to_string_lossy().into_owned()
        );
        assert_eq!(
            resolve_docker_command("linux", "/nope", home, &is_exec),
            "/usr/local/bin/docker"
        );
        let win_shim = Path::new(r"C:\tools").join("docker.cmd");
        assert_eq!(
            resolve_docker_command("win32", r"C:\tools", home, &|path| path == win_shim),
            win_shim.to_string_lossy().into_owned()
        );
        assert_eq!(
            resolve_docker_command("linux", "", home, &|_| false),
            "docker"
        );
        assert!(
            fallback_docker_commands("darwin", home).contains(&home.join(".orbstack/bin/docker"))
        );
        assert!(fallback_docker_commands("plan9", home).is_empty());

        let raw = concat!(
            "{\"ID\":\"abc123\",\"Image\":\"ubuntu:latest\",\"Names\":\"web\",\"State\":\"running\",\"Status\":\"Up 2 hours\"}\r\n",
            "not-json\n",
            "{\"ID\":\"\",\"Names\":\"skip\"}\n",
            "{\"ID\":\"def456\",\"Names\":\"db\",\"Image\":\"postgres\",\"State\":\"exited\"}\n"
        );
        let containers = parse_docker_container_list(raw);
        assert_eq!(containers.len(), 2);
        assert_eq!(
            containers[0],
            DockerContainerInfo {
                id: "abc123".to_owned(),
                image: "ubuntu:latest".to_owned(),
                name: "web".to_owned(),
                state: "running".to_owned(),
                status: "Up 2 hours".to_owned(),
            }
        );
        assert_eq!(containers[1].id, "def456");
        assert_eq!(containers[1].name, "db");
        assert_eq!(containers[1].state, "exited");
        assert_eq!(containers[1].status, "");
    }

    #[test]
    fn wsl_output_decoding_handles_utf16le_and_utf8() {
        let text = "  NAME            STATE           VERSION\r\n* Ubuntu          Running         2\r\n  Debian          Stopped         1\r\n";
        let utf16: Vec<u8> = text
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        assert_eq!(decode_wsl_output(&utf16), text);
        assert_eq!(decode_wsl_output(text.as_bytes()), text);
        assert_eq!(decode_wsl_output(&[]), "");
        assert!(normalize_wsl_output("\u{FEFF}a\0\r\n").starts_with('a'));
    }

    #[test]
    fn wsl_distro_list_parser_matches_column_layout() {
        let raw = "  NAME            STATE           VERSION\r\n* Ubuntu 22       Running         2\r\n  Debian          Stopped         1\r\n  Legacy          Stopped         3\r\n  Odd\n  Spaced Name     Running         x\n";
        let distros = parse_wsl_distro_list(raw);
        assert_eq!(
            distros,
            vec![
                WslDistro {
                    name: "Ubuntu 22".to_owned(),
                    is_default: true,
                    state: "Running".to_owned(),
                    version: Some(2),
                },
                WslDistro {
                    name: "Debian".to_owned(),
                    is_default: false,
                    state: "Stopped".to_owned(),
                    version: Some(1),
                },
                WslDistro {
                    name: "Legacy".to_owned(),
                    is_default: false,
                    state: "Stopped".to_owned(),
                    version: None,
                },
            ]
        );
    }

    #[test]
    fn stdio_tap_state_requires_development_runtime_and_enabled_file() {
        let config = temp_dir("stdio-tap");
        let initial = read_stdio_tap_dev_state(&config, Some("production"));
        assert!(!initial.enabled);
        assert!(!initial.visible);
        assert!(initial.log_dir.ends_with("stdio-traffic"));
        assert!(initial.state_path.ends_with("witcode-stdio-tap.json"));

        let dev_dir = config.join("dev");
        fs::create_dir_all(&dev_dir).unwrap();
        fs::write(dev_dir.join("witcode-stdio-tap.json"), "{\"enabled\":true}").unwrap();
        let hidden = read_stdio_tap_dev_state(&config, Some("production"));
        assert!(!hidden.enabled);
        assert!(!hidden.visible);
        let visible = read_stdio_tap_dev_state(&config, Some("development"));
        assert!(visible.enabled);
        assert!(visible.visible);

        fs::write(
            dev_dir.join("witcode-stdio-tap.json"),
            "{\"enabled\":false}",
        )
        .unwrap();
        let disabled = read_stdio_tap_dev_state(&config, Some("development"));
        assert!(!disabled.enabled);
        assert!(disabled.visible);

        fs::write(dev_dir.join("witcode-stdio-tap.json"), "not json").unwrap();
        let corrupt = read_stdio_tap_dev_state(&config, Some("development"));
        assert!(!corrupt.enabled);
        assert!(corrupt.visible);
        let _ = fs::remove_dir_all(&config);
    }

    #[test]
    fn stdio_tap_toggle_persists_and_respects_runtime_visibility() {
        let config = temp_dir("stdio-tap-set");
        let enabled = set_stdio_tap_dev_enabled_in_dir(&config, Some("development"), true).unwrap();
        assert!(enabled.enabled);
        assert!(enabled.visible);
        let stored: Value = serde_json::from_str(
            &fs::read_to_string(config.join("dev").join("witcode-stdio-tap.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["enabled"], Value::Bool(true));
        assert!(stored["updatedAt"].as_str().unwrap().ends_with('Z'));

        let disabled =
            set_stdio_tap_dev_enabled_in_dir(&config, Some("development"), false).unwrap();
        assert!(!disabled.enabled);

        let hidden = set_stdio_tap_dev_enabled_in_dir(&config, Some("production"), true).unwrap();
        assert!(!hidden.enabled);
        assert!(!hidden.visible);
        let stored: Value = serde_json::from_str(
            &fs::read_to_string(config.join("dev").join("witcode-stdio-tap.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["enabled"], Value::Bool(false));
        let _ = fs::remove_dir_all(&config);
    }
}
