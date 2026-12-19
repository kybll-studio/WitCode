//! `terminalService` channel handler (mirrors upstream `terminal/terminalService.ts`).
//!
//! Real PTY sessions are backed by `portable-pty` (ConPTY on Windows, native
//! POSIX PTYs elsewhere). Shell selection, cwd fallback, environment shaping,
//! output buffering before the first subscriber, resize, exit events and
//! process cleanup follow the upstream service contract.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
#[cfg(windows)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use witcode_rpc::{
    BoxFuture, CancellationToken, Error, EventListener, ServerChannel, Subscription, Value,
};
use witcode_shared::channels::service_channels;
use witcode_shared::PreinstalledEnvironment;

use crate::error::{invalid_params, plain_error};
use crate::util::{
    call_args, is_same_or_under, optional_string_field, path_to_string, require_arg,
    require_object, require_string_field, resolve_lexical_path, utf16_len, value_as_finite_f64,
};

const TERMINAL_UNSUBSCRIBED_OUTPUT_MAX_CHARS: usize = 1_048_576;
const FONT_FAMILY_FALLBACKS: &[&str] = &[
    "ui-monospace",
    "SFMono-Regular",
    "SF Mono",
    "Menlo",
    "Monaco",
    "Consolas",
    "Cascadia Mono",
    "JetBrains Mono",
    "MesloLGS NF",
    "Hack Nerd Font",
    "Noto Sans Mono CJK SC",
    "monospace",
];
#[cfg(target_os = "macos")]
const DARWIN_GUI_FALLBACK_PATHS: &[&str] = &[
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];
const DEFAULT_CLEANUP_GRACE_MS: u64 = 500;
/// `portable-pty` creates ConPTY with `PSEUDOCONSOLE_INHERIT_CURSOR`, which
/// makes ConPTY emit a cursor-position query (`ESC[6n`) at startup and wait
/// for the terminal to report its cursor. When no client answers (an
/// unattached session, or before the UI mounts), conhost spins at 100% CPU
/// and `ClosePseudoConsole` during teardown blocks forever. The service
/// answers this handshake itself with the home position and consumes the
/// startup query so attached clients do not send a duplicate reply into the
/// shell's input stream.
#[cfg(windows)]
const CONPTY_CURSOR_QUERY: &[u8] = b"\x1b[6n";
#[cfg(windows)]
const CONPTY_CURSOR_HOME_REPORT: &[u8] = b"\x1b[1;1R";

/// Hook used by worktree removal lease checks (upstream `isCwdBlocked`).
pub type CwdBlockedHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Options for [`TerminalService`]. Defaults mirror upstream fallback behavior.
pub struct TerminalServiceOptions {
    pub font_family: Option<String>,
    /// Installer-backed environment snapshot injected into every PTY child.
    pub preinstalled_environment: Arc<PreinstalledEnvironment>,
    /// Test/platform override for the resolved shell executable.
    pub shell_override: Option<String>,
    pub is_cwd_blocked: Option<CwdBlockedHook>,
    /// How long to wait for PTY output to drain after the child exits before
    /// forcing the exit event / terminal cleanup.
    pub cleanup_grace_ms: u64,
}

impl Default for TerminalServiceOptions {
    fn default() -> Self {
        Self {
            font_family: None,
            preinstalled_environment: Arc::new(PreinstalledEnvironment::default()),
            shell_override: None,
            is_cwd_blocked: None,
            cleanup_grace_ms: DEFAULT_CLEANUP_GRACE_MS,
        }
    }
}

struct EventState {
    data_listeners: BTreeMap<u64, EventListener>,
    exit_listeners: BTreeMap<u64, EventListener>,
    pending: VecDeque<String>,
    pending_utf16: usize,
    next_listener: u64,
    closed: bool,
}

struct CompletionState {
    reader_done: bool,
    exit_code: Option<i32>,
    finished: bool,
}

struct TerminalInstance {
    id: u64,
    id_string: String,
    cwd: String,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    events: Mutex<EventState>,
    completion: Mutex<CompletionState>,
    inner: Weak<TerminalInner>,
    #[cfg(windows)]
    conpty_handshake_done: AtomicBool,
}

struct TerminalInner {
    terminals: Mutex<BTreeMap<u64, Arc<TerminalInstance>>>,
    next_id: AtomicU64,
    font_family: Option<String>,
    preinstalled_environment: Arc<PreinstalledEnvironment>,
    shell_override: Option<String>,
    is_cwd_blocked: Option<CwdBlockedHook>,
    cleanup_grace: Duration,
}

/// Native Rust implementation of the `terminal` service channel.
pub struct TerminalService {
    inner: Arc<TerminalInner>,
}

impl Default for TerminalService {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TerminalService {
    fn drop(&mut self) {
        self.dispose_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn dedupe_font_family_stack(primary: &str) -> String {
    let mut stack: Vec<String> = primary
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    for fallback in FONT_FAMILY_FALLBACKS {
        if !stack.iter().any(|existing| existing == fallback) {
            stack.push((*fallback).to_owned());
        }
    }
    stack.join(", ")
}

fn resolve_font_profile(font_family: Option<&str>) -> (String, &'static str) {
    let custom = font_family.map(str::trim).filter(|value| !value.is_empty());
    match custom {
        Some(primary) => (dedupe_font_family_stack(primary), "custom"),
        None => (FONT_FAMILY_FALLBACKS.join(", "), "fallback"),
    }
}

fn env_key_matches(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.eq_ignore_ascii_case(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn env_get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(candidate, _)| env_key_matches(candidate, key))
        .map(|(_, value)| value.as_str())
}

fn env_remove(env: &mut Vec<(String, String)>, key: &str) {
    env.retain(|(candidate, _)| !env_key_matches(candidate, key));
}

fn env_set(env: &mut Vec<(String, String)>, key: &str, value: impl Into<String>) {
    env_remove(env, key);
    env.push((key.to_owned(), value.into()));
}

fn is_utf8_locale(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let Some(index) = lower.find("utf") else {
        return false;
    };
    let rest = &lower[index + 3..];
    rest.starts_with('8') || rest.starts_with("-8")
}

fn is_missing_or_c_locale(value: Option<&str>) -> bool {
    let normalized = value.unwrap_or("").trim().to_ascii_uppercase();
    normalized.is_empty() || normalized == "C" || normalized == "POSIX"
}

fn resolve_fallback_utf8_locale(env: &[(String, String)]) -> String {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Some(value) = env_get(env, key) {
            if is_utf8_locale(value) {
                return value.to_owned();
            }
        }
    }
    if cfg!(target_os = "macos") {
        "en_US.UTF-8".to_owned()
    } else {
        "C.UTF-8".to_owned()
    }
}

#[cfg(target_os = "macos")]
fn merge_path_entries(entries: &[Option<&str>]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::new();
    for entry in entries.iter().flatten() {
        for item in entry.split(':') {
            let trimmed = item.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
                continue;
            }
            merged.push(trimmed.to_owned());
        }
    }
    merged.join(":")
}

/// Shapes the child environment exactly like upstream `resolveTerminalEnv`.
pub fn resolve_terminal_env(env: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut next_env = env.clone();
    let fallback_locale = resolve_fallback_utf8_locale(&env);

    #[cfg(target_os = "macos")]
    {
        let current_path = env_get(&env, "PATH").map(ToOwned::to_owned);
        let mut entries: Vec<Option<&str>> = vec![current_path.as_deref()];
        entries.extend(DARWIN_GUI_FALLBACK_PATHS.iter().map(|path| Some(*path)));
        env_set(&mut next_env, "PATH", merge_path_entries(&entries));
    }

    let original_term = env_get(&env, "TERM").map(ToOwned::to_owned);
    env_set(&mut next_env, "TERM", "xterm-256color");
    let colorterm = env_get(&env, "COLORTERM")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("truecolor");
    env_set(&mut next_env, "COLORTERM", colorterm);
    if env_get(&env, "CI") == Some("1") && original_term.as_deref() == Some("dumb") {
        env_remove(&mut next_env, "CI");
    }

    if is_missing_or_c_locale(env_get(&next_env, "LANG")) {
        env_set(&mut next_env, "LANG", fallback_locale.clone());
    }
    if is_missing_or_c_locale(env_get(&next_env, "LC_CTYPE")) {
        env_set(&mut next_env, "LC_CTYPE", fallback_locale.clone());
    }
    if let Some(lc_all) = env_get(&next_env, "LC_ALL").map(ToOwned::to_owned) {
        if is_missing_or_c_locale(Some(&lc_all)) {
            env_set(&mut next_env, "LC_ALL", fallback_locale);
        }
    }
    next_env
}

#[cfg(unix)]
fn executable_file(candidate: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(candidate)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn executable_file(candidate: &Path) -> bool {
    std::fs::metadata(candidate)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

fn is_executable(command: &str) -> bool {
    if command.is_empty() {
        return false;
    }
    if command.contains('/') || command.contains('\\') {
        return executable_file(Path::new(command));
    }
    let Some(path_env) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_env)
        .filter(|directory| !directory.as_os_str().is_empty())
        .any(|directory| executable_file(&directory.join(command)))
}

/// Resolves the terminal shell like upstream `resolveTerminalShell`.
pub fn resolve_terminal_shell() -> Result<String, Error> {
    #[cfg(windows)]
    {
        let comspec = std::env::var("ComSpec").ok();
        let candidates = [
            Some("pwsh.exe".to_owned()),
            Some("powershell.exe".to_owned()),
            comspec,
            Some("cmd.exe".to_owned()),
        ];
        for candidate in candidates.into_iter().flatten() {
            if !candidate.is_empty() && is_executable(&candidate) {
                return Ok(candidate);
            }
        }
        Err(plain_error(
            "No usable Windows shell found for terminal startup",
        ))
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").ok();
        let candidates = [
            shell,
            Some("/bin/zsh".to_owned()),
            Some("/bin/bash".to_owned()),
            Some("/bin/sh".to_owned()),
        ];
        for candidate in candidates.into_iter().flatten() {
            if !candidate.is_empty() && is_executable(&candidate) {
                return Ok(candidate);
            }
        }
        Err(plain_error("No usable shell found for terminal startup"))
    }
}

fn is_usable_directory(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

/// Resolves a usable starting cwd with upstream fallback order.
pub fn resolve_terminal_cwd(cwd: Option<&str>) -> Result<String, Error> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(cwd) = cwd.filter(|value| !value.is_empty()) {
        candidates.push(cwd.to_owned());
    }
    if let Some(home) = std::env::var("HOME").ok().filter(|value| !value.is_empty()) {
        candidates.push(home);
    }
    if let Ok(home) = witcode_storage::paths::system_home_dir() {
        candidates.push(path_to_string(&home));
    }
    candidates.push("/".to_owned());
    for candidate in candidates {
        if is_usable_directory(Path::new(&candidate)) {
            return Ok(candidate);
        }
    }
    Err(plain_error(
        "No usable working directory found for terminal startup",
    ))
}

#[cfg(windows)]
fn parse_windows_build_number(text: &str) -> Option<u32> {
    text.split('.').nth(2).and_then(|part| {
        let digits: String = part.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if digits.is_empty() {
            None
        } else {
            digits.parse().ok()
        }
    })
}

#[cfg(windows)]
fn windows_build_number() -> Option<u32> {
    static BUILD: OnceLock<Option<u32>> = OnceLock::new();
    *BUILD.get_or_init(|| {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = std::process::Command::new("cmd")
            .args(["/C", "ver"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let bracket = text.find('[')?;
        let inside = &text[bracket + 1..];
        let end = inside.find(']').unwrap_or(inside.len());
        let inside = &inside[..end];
        let start = inside.find(|ch: char| ch.is_ascii_digit())?;
        parse_windows_build_number(&inside[start..])
    })
}

fn windows_pty_info_value() -> Option<Value> {
    #[cfg(windows)]
    {
        let mut fields = vec![("backend".to_owned(), Value::String("conpty".to_owned()))];
        if let Some(build) = windows_build_number() {
            if build <= i32::MAX as u32 {
                fields.push(("buildNumber".to_owned(), Value::Int(build as i32)));
            }
        }
        Some(Value::Object(fields))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Incremental UTF-8 decoding that preserves multibyte characters split across
/// PTY read chunks and replaces invalid sequences with U+FFFD.
fn decode_utf8_streaming(carry: &mut Vec<u8>, bytes: &[u8]) -> String {
    carry.extend_from_slice(bytes);
    let mut output = String::new();
    loop {
        if carry.is_empty() {
            break;
        }
        match std::str::from_utf8(carry) {
            Ok(valid) => {
                output.push_str(valid);
                carry.clear();
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if valid_up_to > 0 {
                    if let Ok(valid) = std::str::from_utf8(&carry[..valid_up_to]) {
                        output.push_str(valid);
                    }
                    carry.drain(..valid_up_to);
                }
                match error.error_len() {
                    Some(invalid_len) => {
                        output.push('\u{fffd}');
                        let remove = invalid_len.min(carry.len());
                        carry.drain(..remove);
                    }
                    None => {
                        // Incomplete sequence at the end of the chunk; keep the
                        // tail (at most 3 bytes for UTF-8) until the next read.
                        if carry.len() > 4 {
                            output.push('\u{fffd}');
                            carry.remove(0);
                            continue;
                        }
                        break;
                    }
                }
            }
        }
    }
    output
}

fn push_terminal_data(instance: &TerminalInstance, chunk: String) {
    if chunk.is_empty() {
        return;
    }
    let mut events = lock(&instance.events);
    if events.closed {
        return;
    }
    if events.data_listeners.is_empty() {
        let chars = utf16_len(&chunk);
        events.pending.push_back(chunk);
        events.pending_utf16 += chars;
        while events.pending_utf16 > TERMINAL_UNSUBSCRIBED_OUTPUT_MAX_CHARS
            && events.pending.len() > 1
        {
            if let Some(dropped) = events.pending.pop_front() {
                events.pending_utf16 = events.pending_utf16.saturating_sub(utf16_len(&dropped));
            }
        }
    } else {
        // Hold the lock while delivering so concurrent reader chunks cannot be
        // reordered relative to each other.
        let listeners: Vec<EventListener> = events.data_listeners.values().cloned().collect();
        for listener in listeners {
            listener(Value::String(chunk.clone()));
        }
    }
}

#[cfg(windows)]
fn send_conpty_cursor_report(instance: &TerminalInstance) {
    let mut writer_guard = lock(&instance.writer);
    if instance.conpty_handshake_done.load(Ordering::SeqCst) {
        return;
    }
    let Some(writer) = writer_guard.as_mut() else {
        return;
    };
    match writer
        .write_all(CONPTY_CURSOR_HOME_REPORT)
        .and_then(|()| writer.flush())
    {
        Ok(()) => {
            instance.conpty_handshake_done.store(true, Ordering::SeqCst);
        }
        Err(error) => {
            tracing::debug!(
                "[terminal] failed to answer ConPTY cursor query for terminal {}: {error}",
                instance.id_string
            );
        }
    }
}

fn finish_terminal(instance: &Arc<TerminalInstance>, exit_code: i32) {
    {
        let mut completion = lock(&instance.completion);
        if completion.finished {
            return;
        }
        completion.finished = true;
    }
    let exit_listeners: Vec<EventListener> = {
        let mut events = lock(&instance.events);
        events.closed = true;
        events.pending.clear();
        events.pending_utf16 = 0;
        events.data_listeners.clear();
        std::mem::take(&mut events.exit_listeners)
            .into_values()
            .collect()
    };
    if let Some(inner) = instance.inner.upgrade() {
        let mut terminals = lock(&inner.terminals);
        if terminals
            .get(&instance.id)
            .is_some_and(|existing| Arc::ptr_eq(existing, instance))
        {
            terminals.remove(&instance.id);
        }
    }
    #[cfg(windows)]
    send_conpty_cursor_report(instance);
    let writer = lock(&instance.writer).take();
    drop(writer);
    let master = lock(&instance.master).take();
    drop(master);
    for listener in exit_listeners {
        listener(Value::Int(exit_code));
    }
}

fn dispose_terminal(instance: &Arc<TerminalInstance>) {
    {
        let mut completion = lock(&instance.completion);
        if completion.finished {
            return;
        }
        completion.finished = true;
    }
    if let Some(inner) = instance.inner.upgrade() {
        let mut terminals = lock(&inner.terminals);
        if terminals
            .get(&instance.id)
            .is_some_and(|existing| Arc::ptr_eq(existing, instance))
        {
            terminals.remove(&instance.id);
        }
    }
    {
        let mut events = lock(&instance.events);
        events.closed = true;
        events.pending.clear();
        events.pending_utf16 = 0;
        events.data_listeners.clear();
        events.exit_listeners.clear();
    }
    #[cfg(windows)]
    send_conpty_cursor_report(instance);
    if let Some(mut killer) = lock(&instance.killer).take() {
        let _ = killer.kill();
    }
    let writer = lock(&instance.writer).take();
    drop(writer);
    let master = lock(&instance.master).take();
    drop(master);
}

fn reader_loop(instance: Arc<TerminalInstance>, mut reader: Box<dyn Read + Send>) {
    let mut buffer = [0u8; 8192];
    let mut carry: Vec<u8> = Vec::new();
    #[cfg(windows)]
    let mut startup_handshake: Option<Vec<u8>> = Some(Vec::new());
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                #[cfg(windows)]
                if let Some(mut pending) = startup_handshake.take() {
                    pending.extend_from_slice(&buffer[..count]);
                    if pending.starts_with(CONPTY_CURSOR_QUERY) {
                        send_conpty_cursor_report(&instance);
                        let text = decode_utf8_streaming(
                            &mut carry,
                            &pending[CONPTY_CURSOR_QUERY.len()..],
                        );
                        push_terminal_data(&instance, text);
                    } else if CONPTY_CURSOR_QUERY.starts_with(&pending) {
                        startup_handshake = Some(pending);
                        continue;
                    } else {
                        // The session did not start with the ConPTY cursor
                        // handshake; pass buffered bytes through untouched.
                        // Teardown still tries to answer the handshake before
                        // closing the PTY as a fail-closed backstop.
                        let text = decode_utf8_streaming(&mut carry, &pending);
                        push_terminal_data(&instance, text);
                    }
                    continue;
                }
                let text = decode_utf8_streaming(&mut carry, &buffer[..count]);
                push_terminal_data(&instance, text);
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::Interrupted {
                    tracing::debug!(
                        "[terminal] PTY read ended for terminal {}: {error}",
                        instance.id_string
                    );
                }
                break;
            }
        }
    }
    #[cfg(windows)]
    if let Some(pending) = startup_handshake.take() {
        if !pending.is_empty() {
            let text = decode_utf8_streaming(&mut carry, &pending);
            push_terminal_data(&instance, text);
        }
    }
    if !carry.is_empty() {
        let tail = String::from_utf8_lossy(&carry).into_owned();
        push_terminal_data(&instance, tail);
    }
    let exit_code = {
        let mut completion = lock(&instance.completion);
        completion.reader_done = true;
        completion.exit_code
    };
    if let Some(code) = exit_code {
        finish_terminal(&instance, code);
    }
}

fn waiter_loop(
    instance: Arc<TerminalInstance>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    grace: Duration,
) {
    let exit_code = match child.wait() {
        Ok(status) => status.exit_code() as i32,
        Err(error) => {
            tracing::warn!(
                "[terminal] failed waiting for terminal {}: {error}",
                instance.id_string
            );
            1
        }
    };
    {
        let mut completion = lock(&instance.completion);
        completion.exit_code = Some(exit_code);
        if completion.reader_done {
            drop(completion);
            finish_terminal(&instance, exit_code);
            return;
        }
    }
    let deadline = Instant::now() + grace;
    loop {
        {
            let completion = lock(&instance.completion);
            if completion.finished {
                return;
            }
            if completion.reader_done {
                drop(completion);
                finish_terminal(&instance, exit_code);
                return;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    finish_terminal(&instance, exit_code);
}

fn parse_dimension(value: Option<&Value>, name: &str, method: &str) -> Result<u16, Error> {
    let Some(value) = value else {
        return Err(invalid_params(
            method,
            format!("missing required field '{name}'"),
        ));
    };
    let Some(number) = value_as_finite_f64(value) else {
        return Err(invalid_params(
            method,
            format!("field '{name}' must be a finite number"),
        ));
    };
    let truncated = number.trunc();
    if truncated < 1.0 || truncated > u16::MAX as f64 {
        return Err(invalid_params(
            method,
            format!("field '{name}' must be between 1 and {}", u16::MAX),
        ));
    }
    Ok(truncated as u16)
}

impl TerminalService {
    pub fn new() -> Self {
        Self::with_options(TerminalServiceOptions::default())
    }

    pub fn with_options(options: TerminalServiceOptions) -> Self {
        Self {
            inner: Arc::new(TerminalInner {
                terminals: Mutex::new(BTreeMap::new()),
                next_id: AtomicU64::new(0),
                font_family: options.font_family,
                preinstalled_environment: options.preinstalled_environment,
                shell_override: options.shell_override,
                is_cwd_blocked: options.is_cwd_blocked,
                cleanup_grace: Duration::from_millis(options.cleanup_grace_ms),
            }),
        }
    }

    /// Stops all terminals (host shutdown cleanup).
    pub fn dispose_all(&self) {
        let instances: Vec<Arc<TerminalInstance>> =
            lock(&self.inner.terminals).values().cloned().collect();
        for instance in instances {
            dispose_terminal(&instance);
        }
    }

    pub fn active_terminal_count(&self) -> usize {
        lock(&self.inner.terminals).len()
    }

    fn lookup(&self, id: &str) -> Result<Arc<TerminalInstance>, Error> {
        let parsed = id.parse::<u64>().ok();
        let instance =
            parsed.and_then(|numeric| lock(&self.inner.terminals).get(&numeric).cloned());
        instance.ok_or_else(|| plain_error(format!("Terminal not found: {id}")))
    }

    fn create_terminal(
        &self,
        cols: u16,
        rows: u16,
        cwd_param: Option<&str>,
    ) -> Result<Value, Error> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let id_string = id.to_string();
        let shell = match &self.inner.shell_override {
            Some(shell) if !shell.trim().is_empty() => shell.clone(),
            _ => resolve_terminal_shell()?,
        };
        let cwd = resolve_terminal_cwd(cwd_param)?;
        let mut env = resolve_terminal_env(std::env::vars().collect());
        if let Err(error) = self
            .inner
            .preinstalled_environment
            .apply_to_string_env(&mut env)
        {
            return Err(plain_error(format!(
                "Failed to prepare terminal environment: {error}"
            )));
        }
        let (font_family, font_family_source) =
            resolve_font_profile(self.inner.font_family.as_deref());

        if let Some(is_blocked) = &self.inner.is_cwd_blocked {
            if is_blocked(&cwd) {
                return Err(plain_error("worktree.removing"));
            }
        }

        let spawn_result = (|| -> Result<_, String> {
            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|error| error.to_string())?;
            let portable_pty::PtyPair { slave, master } = pair;
            let mut command = CommandBuilder::new(&shell);
            command.cwd(Path::new(&cwd));
            command.env_clear();
            for (key, value) in &env {
                command.env(key, value);
            }
            let child = slave
                .spawn_command(command)
                .map_err(|error| error.to_string())?;
            drop(slave);
            let reader = master
                .try_clone_reader()
                .map_err(|error| error.to_string())?;
            let writer = master.take_writer().map_err(|error| error.to_string())?;
            let killer = child.clone_killer();
            Ok((master, writer, killer, child, reader))
        })();

        let (master, writer, killer, child, reader) = match spawn_result {
            Ok(parts) => parts,
            Err(message) => {
                return Err(plain_error(format!(
                    "Failed to start terminal with shell '{shell}' in '{cwd}': {message}"
                )));
            }
        };

        let instance = Arc::new(TerminalInstance {
            id,
            id_string: id_string.clone(),
            cwd: cwd.clone(),
            master: Mutex::new(Some(master)),
            writer: Mutex::new(Some(writer)),
            killer: Mutex::new(Some(killer)),
            events: Mutex::new(EventState {
                data_listeners: BTreeMap::new(),
                exit_listeners: BTreeMap::new(),
                pending: VecDeque::new(),
                pending_utf16: 0,
                next_listener: 0,
                closed: false,
            }),
            completion: Mutex::new(CompletionState {
                reader_done: false,
                exit_code: None,
                finished: false,
            }),
            inner: Arc::downgrade(&self.inner),
            #[cfg(windows)]
            conpty_handshake_done: AtomicBool::new(false),
        });

        lock(&self.inner.terminals).insert(id, Arc::clone(&instance));

        let reader_instance = Arc::clone(&instance);
        let waiter_instance = Arc::clone(&instance);
        let grace = self.inner.cleanup_grace;
        let reader_spawn = thread::Builder::new()
            .name(format!("witcode-terminal-reader-{id_string}"))
            .spawn(move || reader_loop(reader_instance, reader));
        if let Err(error) = reader_spawn {
            dispose_terminal(&instance);
            return Err(plain_error(format!(
                "Failed to start terminal reader thread: {error}"
            )));
        }
        let waiter_spawn = thread::Builder::new()
            .name(format!("witcode-terminal-waiter-{id_string}"))
            .spawn(move || waiter_loop(waiter_instance, child, grace));
        if let Err(error) = waiter_spawn {
            dispose_terminal(&instance);
            return Err(plain_error(format!(
                "Failed to start terminal waiter thread: {error}"
            )));
        }

        let mut fields = vec![
            ("id".to_owned(), Value::String(id_string)),
            ("shell".to_owned(), Value::String(shell)),
            ("fontFamily".to_owned(), Value::String(font_family)),
            (
                "fontFamilySource".to_owned(),
                Value::String(font_family_source.to_owned()),
            ),
        ];
        if let Some(windows_pty) = windows_pty_info_value() {
            fields.push(("windowsPty".to_owned(), windows_pty));
        }
        Ok(Value::Object(fields))
    }

    fn write_terminal(&self, id: &str, data: &str) -> Result<Value, Error> {
        let instance = self.lookup(id)?;
        let mut writer = lock(&instance.writer);
        let Some(writer) = writer.as_mut() else {
            return Err(plain_error(format!("Terminal not found: {id}")));
        };
        writer
            .write_all(data.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|error| plain_error(format!("Failed to write to terminal {id}: {error}")))?;
        Ok(Value::Undefined)
    }

    fn resize_terminal(&self, id: &str, cols: u16, rows: u16) -> Result<Value, Error> {
        let instance = self.lookup(id)?;
        let master = lock(&instance.master);
        let Some(master) = master.as_ref() else {
            return Err(plain_error(format!("Terminal not found: {id}")));
        };
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| plain_error(format!("Failed to resize terminal {id}: {error}")))?;
        Ok(Value::Undefined)
    }

    fn dispose_by_id(&self, id: &str) {
        if let Ok(instance) = self.lookup(id) {
            dispose_terminal(&instance);
        }
    }

    fn list_under_path(&self, path: &str) -> Value {
        let root = resolve_lexical_path(path);
        let ids: Vec<Value> = lock(&self.inner.terminals)
            .values()
            .filter(|instance| {
                let terminal_cwd = resolve_lexical_path(&instance.cwd);
                is_same_or_under(&root, &terminal_cwd)
            })
            .map(|instance| Value::String(instance.id_string.clone()))
            .collect();
        Value::Array(ids)
    }

    fn add_data_listener(
        &self,
        instance: &Arc<TerminalInstance>,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        let mut events = lock(&instance.events);
        if events.closed {
            return Err(plain_error(format!(
                "Terminal not found: {}",
                instance.id_string
            )));
        }
        let listener_id = events.next_listener;
        events.next_listener += 1;
        let replay: Vec<String> = if events.data_listeners.is_empty() && !events.pending.is_empty()
        {
            events.pending_utf16 = 0;
            events.pending.drain(..).collect()
        } else {
            Vec::new()
        };
        events.data_listeners.insert(listener_id, listener.clone());
        // Replay buffered output while holding the lock so concurrent reader
        // chunks are delivered strictly after the replay.
        for chunk in replay {
            listener(Value::String(chunk));
        }
        drop(events);
        let weak_instance = Arc::downgrade(instance);
        Ok(Subscription::new(move || {
            if let Some(instance) = weak_instance.upgrade() {
                lock(&instance.events).data_listeners.remove(&listener_id);
            }
        }))
    }

    fn add_exit_listener(
        &self,
        instance: &Arc<TerminalInstance>,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        let mut events = lock(&instance.events);
        if events.closed {
            return Err(plain_error(format!(
                "Terminal not found: {}",
                instance.id_string
            )));
        }
        let listener_id = events.next_listener;
        events.next_listener += 1;
        events.exit_listeners.insert(listener_id, listener);
        drop(events);
        let weak_instance = Arc::downgrade(instance);
        Ok(Subscription::new(move || {
            if let Some(instance) = weak_instance.upgrade() {
                lock(&instance.events).exit_listeners.remove(&listener_id);
            }
        }))
    }

    fn listen_event(
        &self,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        let id = match arg {
            Value::String(id) => id,
            _ => "undefined".to_owned(),
        };
        match event {
            "onDynamicData" => {
                let instance = self.lookup(&id)?;
                self.add_data_listener(&instance, listener)
            }
            "onDynamicExit" => {
                let instance = self.lookup(&id)?;
                self.add_exit_listener(&instance, listener)
            }
            other => Err(plain_error(format!("Event not found: {other}"))),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for TerminalService {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move {
            let args = call_args(&arg)?;
            match command.as_str() {
                "create" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let cols = parse_dimension(params.get("cols"), "cols", &command)?;
                    let rows = parse_dimension(params.get("rows"), "rows", &command)?;
                    let cwd = optional_string_field(params, "cwd", &command)?;
                    self.create_terminal(cols, rows, cwd.as_deref())
                }
                "write" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let id = require_string_field(params, "id", &command)?;
                    let data = require_string_field(params, "data", &command)?;
                    self.write_terminal(&id, &data)
                }
                "resize" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let id = require_string_field(params, "id", &command)?;
                    let cols = parse_dimension(params.get("cols"), "cols", &command)?;
                    let rows = parse_dimension(params.get("rows"), "rows", &command)?;
                    self.resize_terminal(&id, cols, rows)
                }
                "dispose" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let id = require_string_field(params, "id", &command)?;
                    self.dispose_by_id(&id);
                    Ok(Value::Undefined)
                }
                "listTerminalIdsUnderPath" => {
                    let params = require_object(require_arg(args, &command)?, &command)?;
                    let path = require_string_field(params, "path", &command)?;
                    Ok(self.list_under_path(&path))
                }
                other => Err(plain_error(format!("Method not found: {other}"))),
            }
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.listen_event(event, arg, listener)
    }
}

/// Registers the `terminal` channel on a [`witcode_rpc::ChannelServer`].
pub fn register_terminal_service<C: Send + Sync + 'static>(
    server: &witcode_rpc::ChannelServer<C>,
    service: Arc<TerminalService>,
) {
    server.register_channel(service_channels::TERMINAL, service);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn env_shaping_sets_interactive_defaults() {
        let input = env(&[
            ("CI", "1"),
            ("TERM", "dumb"),
            ("LANG", "C"),
            ("LC_CTYPE", "POSIX"),
        ]);
        let shaped = resolve_terminal_env(input);
        assert_eq!(env_get(&shaped, "TERM"), Some("xterm-256color"));
        assert_eq!(env_get(&shaped, "COLORTERM"), Some("truecolor"));
        assert_eq!(env_get(&shaped, "CI"), None);
        assert_eq!(env_get(&shaped, "LANG"), Some("C.UTF-8"));
        assert_eq!(env_get(&shaped, "LC_CTYPE"), Some("C.UTF-8"));
    }

    #[test]
    fn env_shaping_preserves_utf8_locale_and_colorterm() {
        let input = env(&[("LANG", "zh_CN.UTF-8"), ("COLORTERM", "24bit")]);
        let shaped = resolve_terminal_env(input);
        assert_eq!(env_get(&shaped, "LANG"), Some("zh_CN.UTF-8"));
        assert_eq!(env_get(&shaped, "COLORTERM"), Some("24bit"));
    }

    #[test]
    fn streaming_utf8_decoder_handles_split_multibyte() {
        let text = "a😀b中文";
        let bytes = text.as_bytes();
        let mut carry = Vec::new();
        let mut output = String::new();
        for chunk in bytes.chunks(2) {
            output.push_str(&decode_utf8_streaming(&mut carry, chunk));
        }
        assert_eq!(output, text);
        assert!(carry.is_empty());
    }

    #[test]
    fn streaming_utf8_decoder_replaces_invalid_bytes() {
        let mut carry = Vec::new();
        let output = decode_utf8_streaming(&mut carry, &[b'a', 0xff, b'b']);
        assert_eq!(output, "a\u{fffd}b");
    }

    #[test]
    fn dimension_validation() {
        assert_eq!(
            parse_dimension(Some(&Value::Int(80)), "cols", "resize").unwrap(),
            80
        );
        assert!(parse_dimension(Some(&Value::Int(0)), "cols", "resize").is_err());
        assert!(parse_dimension(Some(&Value::String("80".to_owned())), "cols", "resize").is_err());
    }
}
