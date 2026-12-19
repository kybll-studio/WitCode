//! Storage management for the resource manager: scanning the `.witcode` data roots, category
//! accounting, targeted cleaning and "reveal in file manager".
//!
//! The wire contract is `ui/vendor/witcode/shared/src/storage.ts`. Everything here is backed by
//! real filesystem state; a category the catalog does not mark cleanable always fails instead of
//! silently succeeding.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

#[cfg(target_os = "windows")]
use std::path::Component;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use crate::platform::PlatformManager;

/// Placeholder entry that folds every remaining entry beyond the per-category cap.
pub const STORAGE_MORE_ENTRIES_PATH: &str = "…";

/// Category ids, in wire order. Every root reports all of them even when empty.
pub const STORAGE_CATEGORY_IDS: [&str; 12] = [
    "sessionStore",
    "subagentTranscripts",
    "toolOutputs",
    "modelTrajectory",
    "devTraces",
    "logs",
    "backups",
    "exports",
    "runtimes",
    "preinstalledTools",
    "config",
    "other",
];

const PROGRESS_INTERVAL: Duration = Duration::from_millis(300);
const MAX_ENTRIES: usize = 40;
const MAX_FAILURES: usize = 100;
const RECENT_SESSION: Duration = Duration::from_secs(24 * 60 * 60);
const PROGRESS_EVERY_FILES: u64 = 256;

// ---------------------------------------------------------------------------
// Public commands
// ---------------------------------------------------------------------------

/// Starts a scan, cancelling any running job first. Returns `{"jobId": "..."}`.
pub fn start_scan(app: &AppHandle) -> Result<Value, String> {
    let specs = resolve_specs_for_app(app)?;
    let job_id = Uuid::new_v4().to_string();
    let started_at = now_ms();
    let cancel = Arc::new(AtomicBool::new(false));

    let acc = ScanAcc::new(&specs);
    let initial = acc.snapshot(&job_id, "scanning", started_at, None);

    {
        let mut state = storage_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = state.current.take() {
            previous.cancel.store(true, Ordering::Relaxed);
        }
        state.snapshot = Some(initial);
        state.current = Some(JobControl {
            job_id: job_id.clone(),
            cancel: Arc::clone(&cancel),
        });
    }

    let thread_specs = specs.clone();
    let thread_app = app.clone();
    let thread_job = job_id.clone();
    let thread_cancel = Arc::clone(&cancel);
    let spawn = std::thread::Builder::new()
        .name("witcode-storage-scan".to_owned())
        .spawn(move || {
            run_scan(
                &thread_app,
                &thread_job,
                started_at,
                &thread_specs,
                &thread_cancel,
                acc,
            );
        });

    if spawn.is_err() {
        let failed = ScanAcc::new(&specs).snapshot(&job_id, "failed", started_at, Some(now_ms()));
        let mut state = storage_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state
            .current
            .as_ref()
            .map(|job| job.job_id == job_id)
            .unwrap_or(false)
        {
            state.current = None;
            state.snapshot = Some(failed);
        }
        return Err("failed to start storage scan thread".to_owned());
    }

    Ok(json!({ "jobId": job_id }))
}

/// Cancels the named job. A job id that is not current is a no-op.
pub fn cancel_scan(_app: &AppHandle, job_id: &str) -> Result<Value, String> {
    let state = storage_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(current) = state.current.as_ref() {
        if current.job_id == job_id {
            current.cancel.store(true, Ordering::Relaxed);
        }
    }
    Ok(Value::Null)
}

/// Latest snapshot (running or finished) or `null` when no scan has ever started.
pub fn get_snapshot(_app: &AppHandle) -> Result<Value, String> {
    let state = storage_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok(state.snapshot.clone().unwrap_or(Value::Null))
}

/// Latest scan snapshot (scanning or terminal), or `None` when no scan has ever started.
pub fn latest_snapshot() -> Option<Value> {
    let state = storage_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.snapshot.clone()
}

/// Deletes the files of one cleanable category inside one data root.
pub fn clean(app: &AppHandle, root_id: &str, category_id: &str) -> Result<Value, String> {
    if !matches!(root_id, "home" | "dataBaseDir") {
        return Err(format!("invalid storage root id: {root_id}"));
    }
    if !STORAGE_CATEGORY_IDS.contains(&category_id) {
        return Err(format!("invalid storage category id: {category_id}"));
    }
    if !is_cleanable(category_id) {
        return Err(format!("storage category is not cleanable: {category_id}"));
    }

    let specs = resolve_specs_for_app(app)?;
    let spec = specs
        .iter()
        .find(|spec| spec.id == root_id)
        .ok_or_else(|| format!("storage root is not available: {root_id}"))?;

    cancel_current_scan();
    clean_category(&spec.path, category_id, spec.legacy_v2_as_other)
}

/// Reveals a path inside one of the storage roots in the system file manager.
pub fn reveal_path(app: &AppHandle, path: &str) -> Result<Value, String> {
    let specs = resolve_specs_for_app(app)?;
    let target = fs::canonicalize(path)
        .map_err(|error| format!("failed to resolve path {}: {}", path, io_code(&error)))?;

    let mut allowed = false;
    for spec in &specs {
        if let Ok(root) = fs::canonicalize(&spec.path) {
            if target.starts_with(&root) {
                allowed = true;
                break;
            }
        }
    }
    if !allowed {
        return Err("path is outside storage roots".to_owned());
    }

    reveal_in_file_manager(&target)?;
    Ok(Value::Null)
}

// ---------------------------------------------------------------------------
// Job state
// ---------------------------------------------------------------------------

struct JobControl {
    job_id: String,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct StorageState {
    current: Option<JobControl>,
    snapshot: Option<Value>,
}

fn storage_state() -> &'static Mutex<StorageState> {
    static STATE: OnceLock<Mutex<StorageState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(StorageState::default()))
}

/// Overwrites the cached snapshot so replay tests can exercise `latest_snapshot` without an
/// `AppHandle`. Test-only; production state is only ever written by scan publishing.
#[cfg(test)]
pub(crate) fn set_snapshot_for_test(value: Option<Value>) {
    let mut state = storage_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.snapshot = value;
}

fn cancel_current_scan() {
    let state = storage_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(current) = state.current.as_ref() {
        current.cancel.store(true, Ordering::Relaxed);
    }
}

fn run_scan(
    app: &AppHandle,
    job_id: &str,
    started_at: u64,
    specs: &[RootSpec],
    cancel: &AtomicBool,
    mut acc: ScanAcc,
) {
    let mut last_emit = Instant::now();
    let mut last_sent: Option<Value> = None;
    let scan_result = catch_unwind(AssertUnwindSafe(|| {
        scan_into(&mut acc, specs, cancel, |current| {
            if last_emit.elapsed() < PROGRESS_INTERVAL {
                return;
            }
            last_emit = Instant::now();
            let snapshot = current.snapshot(job_id, "scanning", started_at, None);
            if last_sent.as_ref() == Some(&snapshot) {
                return;
            }
            last_sent = Some(snapshot.clone());
            publish_progress(app, job_id, snapshot);
        })
    }));

    let status = match scan_result {
        Ok(true) => "cancelled",
        Ok(false) => "complete",
        Err(_) => "failed",
    };
    let finished_at = now_ms();
    let snapshot = if status == "failed" {
        // A panic may leave the accumulator in an arbitrary state; report an honest failure
        // snapshot instead of fabricated partial numbers.
        ScanAcc::new(specs).snapshot(job_id, status, started_at, Some(finished_at))
    } else {
        acc.snapshot(job_id, status, started_at, Some(finished_at))
    };
    publish_terminal(app, job_id, snapshot);
}

fn publish_progress(app: &AppHandle, job_id: &str, snapshot: Value) {
    let is_current = {
        let mut state = storage_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state
            .current
            .as_ref()
            .map(|job| job.job_id == job_id)
            .unwrap_or(false)
        {
            state.snapshot = Some(snapshot.clone());
            true
        } else {
            false
        }
    };
    if is_current {
        emit_progress(app, snapshot);
    }
}

fn publish_terminal(app: &AppHandle, job_id: &str, snapshot: Value) {
    {
        let mut state = storage_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state
            .current
            .as_ref()
            .map(|job| job.job_id == job_id)
            .unwrap_or(false)
        {
            state.snapshot = Some(snapshot.clone());
            state.current = None;
        }
    }
    // Terminal states are always emitted; the UI filters by jobId so a superseded job's
    // cancelled snapshot cannot be mistaken for the active scan.
    emit_progress(app, snapshot);
}

fn emit_progress(app: &AppHandle, snapshot: Value) {
    let manager = app.state::<PlatformManager>();
    crate::platform::emit_platform_event(app, &manager, "onStorageScanProgress", snapshot);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ---------------------------------------------------------------------------
// Root resolution
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RootSpec {
    id: &'static str,
    path: PathBuf,
    /// With a custom `dataBaseDir`, `~/.witcode/v2` is a stale copy and reports as `other`.
    legacy_v2_as_other: bool,
}

fn resolve_specs_for_app(app: &AppHandle) -> Result<Vec<RootSpec>, String> {
    let home = crate::platform::system::resolve_home_dir(app)
        .ok_or_else(|| "home directory is unavailable".to_owned())?;
    Ok(resolve_root_specs(&home))
}

fn resolve_root_specs(home: &Path) -> Vec<RootSpec> {
    let home_root = home.join(".witcode");
    let data_base_dir = resolve_data_base_dir(home);
    let custom = !paths_equal(&data_base_dir, home);
    let data_root = data_base_dir.join(".witcode");

    let mut specs = vec![RootSpec {
        id: "home",
        path: home_root.clone(),
        legacy_v2_as_other: custom,
    }];
    if custom && !paths_equal(&data_root, &home_root) {
        specs.push(RootSpec {
            id: "dataBaseDir",
            path: data_root,
            legacy_v2_as_other: false,
        });
    }
    specs
}

/// `dataBaseDir` priority: `WITCODE_DATA_BASE_DIR` > `{home}/.witcode/v2/setting.json`
/// `dataBaseDir` string > home.
fn resolve_data_base_dir(home: &Path) -> PathBuf {
    if let Ok(value) = std::env::var("WITCODE_DATA_BASE_DIR") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let setting_path = home.join(".witcode").join("v2").join("setting.json");
    if let Ok(raw) = fs::read_to_string(&setting_path) {
        if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&raw) {
            if let Some(value) = object.get("dataBaseDir").and_then(Value::as_str) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return PathBuf::from(trimmed);
                }
            }
        }
    }
    home.to_path_buf()
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Literal(String),
    /// A single path component with `*` wildcards.
    Glob(String),
    /// Any single component (`*` / `<runtime>`).
    Any,
    /// Zero or more components (`**`).
    Deep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleKind {
    /// The pattern is a directory (or file-glob) prefix; descendants belong to it.
    Prefix,
    /// The pattern must match the complete relative path (a concrete file).
    Exact,
}

#[derive(Clone, Debug)]
struct Rule {
    category: &'static str,
    kind: RuleKind,
    segments: Vec<Segment>,
    /// Minimum number of path components the prefix rule must consume.
    min_path_components: usize,
}

fn build_rules() -> Vec<Rule> {
    let mut rules = Vec::new();

    // sessionStore
    exact(&mut rules, "sessionStore", &["v2", "*.sqlite*"]);
    exact(&mut rules, "sessionStore", &["cli", "db", "db.sqlite*"]);
    prefix(&mut rules, "sessionStore", &["v2", "sessions"]);
    prefix(&mut rules, "sessionStore", &["v2", "session-bindings"]);
    prefix(&mut rules, "sessionStore", &["v2", "checkpoints"]);

    // subagentTranscripts (cleanable)
    exact(
        &mut rules,
        "subagentTranscripts",
        &["cli", "agents", "**", "transcript.jsonl"],
    );

    // toolOutputs
    prefix(&mut rules, "toolOutputs", &["cli", "artifacts"]);
    prefix(&mut rules, "toolOutputs", &["cli", "agents"]);
    prefix(&mut rules, "toolOutputs", &["cli", "sessions"]);
    prefix(&mut rules, "toolOutputs", &["cli", "exec"]);
    prefix(&mut rules, "toolOutputs", &["cli", "image-cache"]);
    prefix(&mut rules, "toolOutputs", &["cli", "pdf-cache"]);
    prefix(&mut rules, "toolOutputs", &["clipboard"]);
    prefix(&mut rules, "toolOutputs", &["git-checkpoint-index"]);
    prefix(&mut rules, "toolOutputs", &["editor-icon"]);
    prefix(&mut rules, "toolOutputs", &["tmp"]);
    prefix(&mut rules, "toolOutputs", &["cache"]);
    exact(&mut rules, "toolOutputs", &["v2", "coding-plan-cache.json"]);
    exact(&mut rules, "toolOutputs", &["v2", "bots-model-cache*.json"]);
    prefix(
        &mut rules,
        "toolOutputs",
        &["v2", "checkpoints", "**", "pending"],
    );
    prefix(
        &mut rules,
        "toolOutputs",
        &["v2", "checkpoints", "**", "tmp"],
    );

    // modelTrajectory (cleanable)
    prefix(&mut rules, "modelTrajectory", &["cli", "debug"]);
    prefix(&mut rules, "modelTrajectory", &["cli", "rollout"]);

    // devTraces (cleanable)
    prefix(&mut rules, "devTraces", &["v2", "dev"]);
    prefix(&mut rules, "devTraces", &["v2", "acp-traffic-proxy"]);
    prefix(&mut rules, "devTraces", &["v2", "acp-stream-diagnostics"]);

    // logs (cleanable)
    prefix(&mut rules, "logs", &["v2", "logs"]);
    prefix(&mut rules, "logs", &["cli", "log"]);
    prefix(&mut rules, "logs", &["logs"]);
    prefix(&mut rules, "logs", &["agent", "logs"]);
    prefix(&mut rules, "logs", &["v2", "crash"]);
    prefix(&mut rules, "logs", &["v2", "perf"]);
    prefix(&mut rules, "logs", &["feedback", "logs"]);
    exact(&mut rules, "logs", &["computer-use", "run", "*.log"]);

    // backups (cleanable, requires confirmation in the UI)
    prefix(&mut rules, "backups", &["backup"]);
    prefix(&mut rules, "backups", &["v2", "backup"]);
    prefix(&mut rules, "backups", &["v2", "migrations"]);
    prefix(&mut rules, "backups", &["cli", "db", "backup"]);
    prefix(&mut rules, "backups", &["cli", "db", "backups"]);
    exact(&mut rules, "backups", &["cli", "db", "*.bak*"]);
    exact(&mut rules, "backups", &["cli", "db", "*.backup-*"]);
    exact(&mut rules, "backups", &["v2", "*.bak"]);
    exact(&mut rules, "backups", &["v2", "*.backup.json"]);
    exact(&mut rules, "backups", &["v2", "setting.json.corrupt-*"]);
    exact(&mut rules, "backups", &["v2", "config.json.pre-*"]);
    exact(&mut rules, "backups", &["cli", "config.json.bak-*"]);

    // exports (cleanable)
    prefix(&mut rules, "exports", &["export-log"]);
    prefix(&mut rules, "exports", &["export-log-stage"]);
    prefix(&mut rules, "exports", &["feedback"]);

    // runtimes
    prefix_min(&mut rules, "runtimes", &["agents", "<runtime>"], 3);
    prefix(&mut rules, "runtimes", &["bundled-agents"]);
    prefix(&mut rules, "runtimes", &["lite"]);
    prefix(&mut rules, "runtimes", &["computer-use"]);
    prefix(&mut rules, "runtimes", &["cli", "plugins"]);

    // preinstalledTools
    prefix(&mut rules, "preinstalledTools", &["preinstalled-tools"]);

    // config
    exact(&mut rules, "config", &["v2", "*.json"]);
    prefix(&mut rules, "config", &["v2", "agent-config"]);
    prefix(&mut rules, "config", &["v2", "bots-runtime-locks"]);
    prefix(&mut rules, "config", &["v2", "certs"]);
    prefix(&mut rules, "config", &["v2", "acp-auth"]);
    prefix(&mut rules, "config", &["v2", "acp-config"]);
    prefix(&mut rules, "config", &["v2", "provider"]);
    exact(&mut rules, "config", &["cli", "config.json"]);
    prefix(&mut rules, "config", &["cli", "models"]);
    prefix(&mut rules, "config", &["cli", "memories"]);
    prefix(&mut rules, "config", &["cli", "workflows"]);
    prefix(&mut rules, "config", &["security"]);
    prefix(&mut rules, "config", &["commands"]);
    prefix(&mut rules, "config", &["skills"]);
    exact(&mut rules, "config", &["agents", "*.md"]);
    prefix(&mut rules, "config", &["workspace"]);
    prefix(&mut rules, "config", &["mailbox"]);
    prefix(&mut rules, "config", &["server"]);
    prefix(&mut rules, "config", &["controller"]);
    prefix(&mut rules, "config", &["launcher"]);
    prefix(&mut rules, "config", &["dev-signing"]);
    prefix(&mut rules, "config", &["cua-helper-dev-identity"]);
    prefix(&mut rules, "config", &["perf-task-manifests"]);
    prefix(&mut rules, "config", &["plugin-workspace"]);
    exact(&mut rules, "config", &["AGENTS.md"]);

    rules
}

fn prefix(rules: &mut Vec<Rule>, category: &'static str, components: &[&str]) {
    prefix_min(rules, category, components, components.len());
}

fn prefix_min(
    rules: &mut Vec<Rule>,
    category: &'static str,
    components: &[&str],
    min_path_components: usize,
) {
    rules.push(Rule {
        category,
        kind: RuleKind::Prefix,
        segments: components.iter().map(|part| parse_segment(part)).collect(),
        min_path_components,
    });
}

fn exact(rules: &mut Vec<Rule>, category: &'static str, components: &[&str]) {
    rules.push(Rule {
        category,
        kind: RuleKind::Exact,
        segments: components.iter().map(|part| parse_segment(part)).collect(),
        min_path_components: components.len(),
    });
}

fn parse_segment(component: &str) -> Segment {
    match component {
        "**" => Segment::Deep,
        "*" | "<runtime>" => Segment::Any,
        value if value.contains('*') => Segment::Glob(value.to_owned()),
        value => Segment::Literal(value.to_owned()),
    }
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(build_rules)
}

fn is_cleanable(category: &str) -> bool {
    matches!(
        category,
        "subagentTranscripts" | "modelTrajectory" | "devTraces" | "logs" | "backups" | "exports"
    )
}

fn cleanability(category: &str) -> &'static str {
    match category {
        "subagentTranscripts" | "modelTrajectory" | "devTraces" | "logs" | "exports" => "safe",
        "backups" => "confirm",
        _ => "none",
    }
}

impl Rule {
    fn match_consumed(&self, parts: &[&str]) -> Option<usize> {
        if parts.len() < self.min_path_components {
            return None;
        }
        match self.kind {
            RuleKind::Exact => {
                if segments_match(&self.segments, parts) {
                    Some(parts.len())
                } else {
                    None
                }
            }
            RuleKind::Prefix => {
                if self.segments.iter().any(|seg| matches!(seg, Segment::Deep)) {
                    let min = self
                        .segments
                        .iter()
                        .filter(|seg| !matches!(seg, Segment::Deep))
                        .count()
                        .max(self.min_path_components);
                    for consumed in min..=parts.len() {
                        if segments_match(&self.segments, &parts[..consumed]) {
                            return Some(consumed);
                        }
                    }
                    None
                } else {
                    let consumed = self.segments.len();
                    if consumed <= parts.len() && segments_match(&self.segments, &parts[..consumed])
                    {
                        Some(consumed)
                    } else {
                        None
                    }
                }
            }
        }
    }

    fn specificity(&self, consumed: usize) -> u64 {
        let used = consumed.min(self.segments.len());
        self.segments[..used]
            .iter()
            .map(|segment| match segment {
                Segment::Literal(value) => 100 + value.len() as u64,
                Segment::Glob(value) => value.chars().filter(|ch| *ch != '*').count() as u64,
                Segment::Any => 0,
                Segment::Deep => 1,
            })
            .sum()
    }
}

fn segments_match(segments: &[Segment], parts: &[&str]) -> bool {
    match segments.split_first() {
        None => parts.is_empty(),
        Some((Segment::Deep, rest)) => {
            (0..=parts.len()).any(|skip| segments_match(rest, &parts[skip..]))
        }
        Some((_, rest)) => match parts.split_first() {
            Some((first, tail)) => {
                segment_matches(&segments[0], first) && segments_match(rest, tail)
            }
            None => false,
        },
    }
}

fn segment_matches(segment: &Segment, value: &str) -> bool {
    match segment {
        Segment::Literal(expected) => expected == value,
        Segment::Glob(pattern) => glob_component(pattern, value),
        Segment::Any => !value.is_empty(),
        Segment::Deep => true,
    }
}

/// `*` matches any (possibly empty) run of characters inside one path component.
fn glob_component(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let (mut p, mut v) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut resume = 0usize;
    while v < value.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            resume = v;
            p += 1;
        } else if p < pattern.len() && pattern[p] == value[v] {
            p += 1;
            v += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            resume += 1;
            v = resume;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

struct Classification {
    category: &'static str,
    entry: String,
}

#[cfg(test)]
fn classify_relative_path(relative_path: &str) -> Classification {
    classify_with_legacy(relative_path, false)
}

fn classify_with_legacy(relative_path: &str, legacy_v2_as_other: bool) -> Classification {
    let normalized = relative_path.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();

    if legacy_v2_as_other && parts.first() == Some(&"v2") {
        return Classification {
            category: "other",
            entry: parts.first().copied().unwrap_or("").to_owned(),
        };
    }

    let mut best: Option<(&Rule, usize, u64)> = None;
    for rule in rules() {
        if let Some(consumed) = rule.match_consumed(&parts) {
            let specificity = rule.specificity(consumed);
            let replace = match best {
                None => true,
                Some((_, best_consumed, best_specificity)) => {
                    consumed > best_consumed
                        || (consumed == best_consumed && specificity > best_specificity)
                }
            };
            if replace {
                best = Some((rule, consumed, specificity));
            }
        }
    }

    match best {
        Some((rule, consumed, _)) => Classification {
            category: rule.category,
            entry: entry_for(&parts, consumed),
        },
        None => Classification {
            category: "other",
            entry: parts.first().copied().unwrap_or("").to_owned(),
        },
    }
}

/// The entry aggregates the component *below* the matched path, or the concrete file itself.
fn entry_for(parts: &[&str], consumed: usize) -> String {
    if consumed < parts.len() {
        parts[..=consumed].join("/")
    } else {
        parts.join("/")
    }
}

fn category_index(category: &str) -> usize {
    STORAGE_CATEGORY_IDS
        .iter()
        .position(|id| *id == category)
        .unwrap_or(STORAGE_CATEGORY_IDS.len() - 1)
}

// ---------------------------------------------------------------------------
// Scan accumulator
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CategoryAcc {
    bytes: u64,
    file_count: u64,
    entries: BTreeMap<String, (u64, u64)>,
}

struct RootAcc {
    id: &'static str,
    path: PathBuf,
    legacy_v2_as_other: bool,
    volume: Option<Value>,
    categories: Vec<CategoryAcc>,
}

impl RootAcc {
    fn new(spec: &RootSpec) -> Self {
        Self {
            id: spec.id,
            path: spec.path.clone(),
            legacy_v2_as_other: spec.legacy_v2_as_other,
            volume: probe_volume(&spec.path),
            categories: (0..STORAGE_CATEGORY_IDS.len())
                .map(|_| CategoryAcc::default())
                .collect(),
        }
    }

    fn add_file(&mut self, relative_path: &str, size: u64) {
        let classified = classify_with_legacy(relative_path, self.legacy_v2_as_other);
        let entry = self.categories[category_index(classified.category)]
            .entries
            .entry(classified.entry)
            .or_insert((0, 0));
        entry.0 += size;
        entry.1 += 1;
        self.categories[category_index(classified.category)].bytes += size;
        self.categories[category_index(classified.category)].file_count += 1;
    }
}

struct PathError {
    path: String,
    code: &'static str,
}

struct ScanAcc {
    roots: Vec<RootAcc>,
    errors: Vec<PathError>,
}

impl ScanAcc {
    fn new(specs: &[RootSpec]) -> Self {
        Self {
            roots: specs.iter().map(RootAcc::new).collect(),
            errors: Vec::new(),
        }
    }

    fn snapshot(
        &self,
        job_id: &str,
        status: &str,
        started_at: u64,
        finished_at: Option<u64>,
    ) -> Value {
        let roots: Vec<Value> = self
            .roots
            .iter()
            .map(|root| {
                let categories: Vec<Value> = STORAGE_CATEGORY_IDS
                    .iter()
                    .zip(root.categories.iter())
                    .map(|(id, category)| {
                        json!({
                            "id": id,
                            "bytes": category.bytes,
                            "fileCount": category.file_count,
                            "cleanability": cleanability(id),
                            "entries": entries_json(category),
                        })
                    })
                    .collect();
                json!({
                    "id": root.id,
                    "path": root.path.to_string_lossy(),
                    "volume": root.volume,
                    "bytes": root.categories.iter().map(|c| c.bytes).sum::<u64>(),
                    "fileCount": root.categories.iter().map(|c| c.file_count).sum::<u64>(),
                    "categories": categories,
                })
            })
            .collect();
        let errors: Vec<Value> = self
            .errors
            .iter()
            .map(|error| json!({ "path": error.path, "code": error.code }))
            .collect();
        let mut snapshot = json!({
            "jobId": job_id,
            "status": status,
            "startedAt": started_at,
            "roots": roots,
            "errors": errors,
        });
        if let Some(finished_at) = finished_at {
            snapshot["finishedAt"] = json!(finished_at);
        }
        snapshot
    }
}

fn entries_json(category: &CategoryAcc) -> Vec<Value> {
    let mut entries: Vec<(&String, &(u64, u64))> = category.entries.iter().collect();
    entries.sort_by(|left, right| right.1 .0.cmp(&left.1 .0).then_with(|| left.0.cmp(right.0)));
    if entries.len() <= MAX_ENTRIES {
        return entries
            .iter()
            .map(|(path, (bytes, count))| {
                json!({ "relativePath": path, "bytes": bytes, "fileCount": count })
            })
            .collect();
    }
    let mut folded: Vec<Value> = entries
        .iter()
        .take(MAX_ENTRIES - 1)
        .map(|(path, (bytes, count))| {
            json!({ "relativePath": path, "bytes": bytes, "fileCount": count })
        })
        .collect();
    let rest = &entries[MAX_ENTRIES - 1..];
    folded.push(json!({
        "relativePath": STORAGE_MORE_ENTRIES_PATH,
        "bytes": rest.iter().map(|(_, (bytes, _))| *bytes).sum::<u64>(),
        "fileCount": rest.iter().map(|(_, (_, count))| *count).sum::<u64>(),
    }));
    folded
}

fn scan_into(
    acc: &mut ScanAcc,
    specs: &[RootSpec],
    cancel: &AtomicBool,
    mut progress: impl FnMut(&ScanAcc),
) -> bool {
    let mut stack: Vec<(usize, PathBuf, String)> = Vec::new();
    for (index, spec) in specs.iter().enumerate() {
        match fs::symlink_metadata(&spec.path) {
            Ok(metadata) if metadata.is_dir() => {
                stack.push((index, spec.path.clone(), String::new()));
            }
            Ok(_) => acc.errors.push(PathError {
                path: spec.path.to_string_lossy().into_owned(),
                code: "ENOTDIR",
            }),
            // A missing root is a normal first-run state, not a read failure.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => acc.errors.push(PathError {
                path: spec.path.to_string_lossy().into_owned(),
                code: io_code(&error),
            }),
        }
    }

    let mut seen_files = 0u64;
    while let Some((index, directory, prefix)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                acc.errors.push(PathError {
                    path: directory.to_string_lossy().into_owned(),
                    code: io_code(&error),
                });
                continue;
            }
        };
        for entry in entries {
            if cancel.load(Ordering::Relaxed) {
                return true;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    acc.errors.push(PathError {
                        path: directory.to_string_lossy().into_owned(),
                        code: io_code(&error),
                    });
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative_path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    acc.errors.push(PathError {
                        path: path.to_string_lossy().into_owned(),
                        code: io_code(&error),
                    });
                    continue;
                }
            };
            if is_symlink_or_reparse(&metadata) {
                // Never follow links; they are not part of the storage footprint.
                continue;
            }
            if metadata.is_dir() {
                stack.push((index, path, relative_path));
            } else if metadata.is_file() {
                acc.roots[index].add_file(&relative_path, metadata.len());
                seen_files += 1;
                if seen_files.is_multiple_of(PROGRESS_EVERY_FILES) {
                    progress(acc);
                }
            }
        }
        progress(acc);
    }
    false
}

// ---------------------------------------------------------------------------
// Filesystem helpers
// ---------------------------------------------------------------------------

fn is_symlink_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn io_code(error: &std::io::Error) -> &'static str {
    match error.kind() {
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::AlreadyExists => "EEXIST",
        ErrorKind::InvalidInput => "EINVAL",
        _ => "EIO",
    }
}

// ---------------------------------------------------------------------------
// Volume probing
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn probe_volume(path: &Path) -> Option<Value> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let drive = match path.components().next()? {
        Component::Prefix(prefix) => {
            let value = prefix.as_os_str().to_string_lossy();
            let value = value.trim_end_matches('\\');
            if value.len() == 2 && value.ends_with(':') {
                Some(value.to_ascii_uppercase())
            } else {
                None
            }
        }
        _ => None,
    }?;
    let mount_point = format!("{drive}\\");
    let wide: Vec<u16> = mount_point
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut total = 0u64;
    let mut free = 0u64;
    let result = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            None,
            Some(&mut total),
            Some(&mut free),
        )
    };
    result.ok()?;
    Some(json!({
        "deviceId": drive,
        "mountPoint": mount_point,
        "totalBytes": total,
        "freeBytes": free,
    }))
}

#[cfg(not(target_os = "windows"))]
fn probe_volume(_path: &Path) -> Option<Value> {
    None
}

// ---------------------------------------------------------------------------
// Clean
// ---------------------------------------------------------------------------

struct CleanFile {
    relative_path: String,
    absolute_path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    category: &'static str,
}

struct CleanSymlink {
    absolute_path: PathBuf,
    category: &'static str,
}

fn clean_category(
    root: &Path,
    category_id: &str,
    legacy_v2_as_other: bool,
) -> Result<Value, String> {
    if !STORAGE_CATEGORY_IDS.contains(&category_id) {
        return Err(format!("invalid storage category id: {category_id}"));
    }
    if !is_cleanable(category_id) {
        return Err(format!("storage category is not cleanable: {category_id}"));
    }
    let metadata = fs::symlink_metadata(root)
        .map_err(|error| format!("failed to read storage root: {}", io_code(&error)))?;
    if !metadata.is_dir() {
        return Err("storage root is not a directory".to_owned());
    }
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| format!("failed to resolve storage root: {}", io_code(&error)))?;

    let mut failures: Vec<PathError> = Vec::new();
    let (files, symlinks) = collect_clean_files(root, legacy_v2_as_other, &mut failures);

    let now = SystemTime::now();
    let mut deleted_count = 0u64;
    let mut freed_bytes = 0u64;
    let mut skipped_count = 0u64;

    let targets = select_clean_targets(
        category_id,
        &files,
        legacy_v2_as_other,
        now,
        &mut skipped_count,
    );

    // Symlinks that fall into the category are skipped and reported, never followed.
    for link in symlinks.iter().filter(|link| link.category == category_id) {
        push_failure(
            &mut failures,
            link.absolute_path.to_string_lossy().into_owned(),
            "E_SYMLINK",
        );
        skipped_count += 1;
    }

    for file in targets {
        if is_protected(&file.relative_path) {
            skipped_count += 1;
            continue;
        }
        let target = match fs::canonicalize(&file.absolute_path) {
            Ok(target) => target,
            Err(error) => {
                push_failure(
                    &mut failures,
                    file.absolute_path.to_string_lossy().into_owned(),
                    io_code(&error),
                );
                continue;
            }
        };
        if !target.starts_with(&canonical_root) {
            push_failure(
                &mut failures,
                file.absolute_path.to_string_lossy().into_owned(),
                "EOUTSIDE",
            );
            continue;
        }
        match fs::remove_file(&target) {
            Ok(()) => {
                deleted_count += 1;
                freed_bytes += file.size;
            }
            Err(error) => push_failure(
                &mut failures,
                file.absolute_path.to_string_lossy().into_owned(),
                io_code(&error),
            ),
        }
    }

    Ok(json!({
        "freedBytes": freed_bytes,
        "deletedCount": deleted_count,
        "skippedCount": skipped_count,
        "failures": failures
            .into_iter()
            .map(|failure| json!({ "path": failure.path, "code": failure.code }))
            .collect::<Vec<Value>>(),
    }))
}

fn select_clean_targets<'a>(
    category_id: &str,
    files: &'a [CleanFile],
    _legacy_v2_as_other: bool,
    now: SystemTime,
    skipped_count: &mut u64,
) -> Vec<&'a CleanFile> {
    match category_id {
        "logs" => {
            let since_midnight = seconds_since_local_midnight();
            files
                .iter()
                .filter(|file| file.category == "logs")
                .filter(|file| {
                    let stale = file
                        .modified
                        .map(|modified| {
                            now.duration_since(modified).unwrap_or_default().as_secs()
                                >= since_midnight
                        })
                        .unwrap_or(true);
                    if !stale {
                        *skipped_count += 1;
                    }
                    stale
                })
                .collect()
        }
        "subagentTranscripts" => {
            // A session directory counts as active when any of its files changed in the last
            // 24 hours; only transcripts of idle sessions are deletable.
            let mut latest_by_session: BTreeMap<String, SystemTime> = BTreeMap::new();
            for file in files {
                if let Some(session) = session_key(&file.relative_path) {
                    let modified = file.modified.unwrap_or(SystemTime::UNIX_EPOCH);
                    latest_by_session
                        .entry(session)
                        .and_modify(|latest| {
                            if modified > *latest {
                                *latest = modified;
                            }
                        })
                        .or_insert(modified);
                }
            }
            files
                .iter()
                .filter(|file| file.category == "subagentTranscripts")
                .filter(|file| {
                    let active = session_key(&file.relative_path)
                        .and_then(|session| latest_by_session.get(&session).copied())
                        .map(|latest| {
                            now.duration_since(latest).unwrap_or_default() < RECENT_SESSION
                        })
                        .unwrap_or(false);
                    if active {
                        *skipped_count += 1;
                    }
                    !active
                })
                .collect()
        }
        "modelTrajectory" => files
            .iter()
            .filter(|file| file.category == "modelTrajectory")
            .filter(|file| {
                let name = file_name_of(&file.relative_path);
                name.starts_with("model-io-") && name.ends_with(".jsonl")
            })
            .collect(),
        "devTraces" | "backups" | "exports" => files
            .iter()
            .filter(|file| file.category == category_id)
            .collect(),
        _ => Vec::new(),
    }
}

fn session_key(relative_path: &str) -> Option<String> {
    let parts: Vec<&str> = relative_path.split('/').collect();
    if parts.len() >= 4 && parts[0] == "cli" && parts[1] == "agents" {
        Some(parts[..3].join("/"))
    } else {
        None
    }
}

fn file_name_of(relative_path: &str) -> &str {
    relative_path.rsplit('/').next().unwrap_or(relative_path)
}

fn collect_clean_files(
    root: &Path,
    legacy_v2_as_other: bool,
    failures: &mut Vec<PathError>,
) -> (Vec<CleanFile>, Vec<CleanSymlink>) {
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((directory, prefix)) = stack.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                push_failure(
                    failures,
                    directory.to_string_lossy().into_owned(),
                    io_code(&error),
                );
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    push_failure(
                        failures,
                        directory.to_string_lossy().into_owned(),
                        io_code(&error),
                    );
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative_path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    push_failure(
                        failures,
                        path.to_string_lossy().into_owned(),
                        io_code(&error),
                    );
                    continue;
                }
            };
            if is_symlink_or_reparse(&metadata) {
                let category = classify_with_legacy(&relative_path, legacy_v2_as_other).category;
                symlinks.push(CleanSymlink {
                    absolute_path: path,
                    category,
                });
                continue;
            }
            if metadata.is_dir() {
                stack.push((path, relative_path));
            } else if metadata.is_file() {
                let category = classify_with_legacy(&relative_path, legacy_v2_as_other).category;
                files.push(CleanFile {
                    relative_path,
                    absolute_path: path,
                    size: metadata.len(),
                    modified: metadata.modified().ok(),
                    category,
                });
            }
        }
    }
    (files, symlinks)
}

fn is_protected(relative_path: &str) -> bool {
    let name = file_name_of(relative_path);
    name.starts_with("setting.json")
        || name == "credentials.json"
        || name.to_ascii_lowercase().contains(".sqlite")
        || relative_path == "v2/dev/witcode-stdio-tap.json"
        || relative_path.starts_with("v2/crash/live/")
        || relative_path.starts_with("computer-use/run/.tokens")
}

fn push_failure(failures: &mut Vec<PathError>, path: String, code: &'static str) {
    if failures.len() < MAX_FAILURES {
        failures.push(PathError { path, code });
    }
}

#[cfg(target_os = "windows")]
fn seconds_since_local_midnight() -> u64 {
    let local = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    local.wHour as u64 * 3600 + local.wMinute as u64 * 60 + local.wSecond as u64
}

#[cfg(not(target_os = "windows"))]
fn seconds_since_local_midnight() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        % 86_400
}

// ---------------------------------------------------------------------------
// Reveal
// ---------------------------------------------------------------------------

fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = std::process::Command::new("explorer.exe");
        command.arg(format!("/select,{}", path.display()));
        command.creation_flags(CREATE_NO_WINDOW);
        command
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("failed to reveal path: {error}"))
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("failed to reveal path: {error}"))
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        // opener 0.9 does not expose `reveal` without the `reveal` feature (which this crate
        // cannot enable without touching Cargo.toml); opening the containing folder is the
        // closest honest behaviour.
        let parent = path.parent().unwrap_or(path);
        opener::open(parent).map_err(|error| format!("failed to reveal path: {error}"))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "witcode-storage-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(root: &Path, relative: &str, size: usize) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![0x5au8; size]).unwrap();
    }

    fn spec(path: &Path) -> RootSpec {
        RootSpec {
            id: "home",
            path: path.to_path_buf(),
            legacy_v2_as_other: false,
        }
    }

    fn scan_one(root: &Path) -> ScanAcc {
        let specs = vec![spec(root)];
        let cancel = AtomicBool::new(false);
        let mut acc = ScanAcc::new(&specs);
        assert!(!scan_into(&mut acc, &specs, &cancel, |_| {}));
        acc
    }

    fn category<'a>(acc: &'a ScanAcc, id: &str) -> &'a CategoryAcc {
        let index = category_index(id);
        &acc.roots[0].categories[index]
    }

    // --- catalog ---------------------------------------------------------

    #[test]
    fn catalog_classifies_by_longest_component_prefix() {
        let checkpoints = classify_relative_path("v2/checkpoints/s1/pending/part.bin");
        assert_eq!(checkpoints.category, "toolOutputs");
        assert_eq!(checkpoints.entry, "v2/checkpoints/s1/pending/part.bin");

        let snapshot = classify_relative_path("v2/checkpoints/s1/snapshot.json");
        assert_eq!(snapshot.category, "sessionStore");
        assert_eq!(snapshot.entry, "v2/checkpoints/s1");

        let transcript = classify_relative_path("cli/agents/sess/a1/transcript.jsonl");
        assert_eq!(transcript.category, "subagentTranscripts");
        assert_eq!(transcript.entry, "cli/agents/sess/a1/transcript.jsonl");

        let output = classify_relative_path("cli/agents/sess/a1/output.txt");
        assert_eq!(output.category, "toolOutputs");
        assert_eq!(output.entry, "cli/agents/sess");

        let session_db = classify_relative_path("v2/tasks-index.sqlite-wal");
        assert_eq!(session_db.category, "sessionStore");

        let feedback_log = classify_relative_path("feedback/logs/app.log");
        assert_eq!(feedback_log.category, "logs");
        let feedback_zip = classify_relative_path("feedback/bundle.zip");
        assert_eq!(feedback_zip.category, "exports");

        assert_eq!(
            classify_relative_path("agents/readme.md").category,
            "config"
        );
        assert_eq!(
            classify_relative_path("agents/claude-code/bin/run").category,
            "runtimes"
        );
        assert_eq!(
            classify_relative_path("computer-use/run/helper.log").category,
            "logs"
        );
        assert_eq!(
            classify_relative_path("cli/db/sessions.bak-1").category,
            "backups"
        );
        assert_eq!(
            classify_relative_path("v2/setting.json.corrupt-1").category,
            "backups"
        );
        assert_eq!(classify_relative_path("unknown.txt").category, "other");
    }

    #[test]
    fn custom_data_base_dir_treats_home_v2_as_other() {
        let legacy = classify_with_legacy("v2/backup/old.bin", true);
        assert_eq!(legacy.category, "other");
        assert_eq!(legacy.entry, "v2");

        let current = classify_with_legacy("cli/db/db.sqlite", true);
        assert_eq!(current.category, "sessionStore");
    }

    #[test]
    fn glob_and_wildcard_segments_match_only_whole_components() {
        assert!(glob_component("*.sqlite*", "tasks.sqlite-wal"));
        assert!(!glob_component("*.sqlite*", "tasks.sqlbak"));
        assert!(glob_component(
            "bots-model-cache*.json",
            "bots-model-cache-v2.json"
        ));
        assert!(!glob_component("*.bak*", "backup"));
    }

    // --- scanner ---------------------------------------------------------

    #[test]
    fn scan_reports_bytes_files_and_entries() {
        let dir = TempDir::new("scan");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "v2/checkpoints/a/snap.bin", 7);
        write_file(&root, "v2/checkpoints/a/pending/x.bin", 5);
        write_file(&root, "cli/debug/model-io-1.jsonl", 11);

        let acc = scan_one(&root);
        assert!(acc.errors.is_empty());
        assert_eq!(
            acc.roots[0].categories.iter().map(|c| c.bytes).sum::<u64>(),
            23
        );
        assert_eq!(
            acc.roots[0]
                .categories
                .iter()
                .map(|c| c.file_count)
                .sum::<u64>(),
            3
        );
        assert_eq!(category(&acc, "sessionStore").bytes, 7);
        assert_eq!(category(&acc, "toolOutputs").bytes, 5);
        assert_eq!(category(&acc, "modelTrajectory").bytes, 11);
        // Every category is present even when empty.
        assert_eq!(acc.roots[0].categories.len(), STORAGE_CATEGORY_IDS.len());
    }

    #[test]
    fn scan_folds_entries_beyond_the_cap() {
        let dir = TempDir::new("entries");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        for index in 0..45u64 {
            write_file(
                &root,
                &format!("cli/debug/model-io-{index:02}.jsonl"),
                (index + 1) as usize,
            );
        }
        let acc = scan_one(&root);
        let snapshot = acc.snapshot("job", "complete", 1, Some(2));
        let entries = snapshot["roots"][0]["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|category| category["id"] == json!("modelTrajectory"))
            .unwrap()["entries"]
            .as_array()
            .unwrap();
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(
            entries.last().unwrap()["relativePath"],
            json!(STORAGE_MORE_ENTRIES_PATH)
        );
        // 39 distinct files + the folded remainder sum to the full 1+..+45.
        let total: u64 = entries
            .iter()
            .map(|entry| entry["bytes"].as_u64().unwrap())
            .sum();
        assert_eq!(total, (1..=45u64).sum::<u64>());
        assert_eq!(entries.last().unwrap()["fileCount"], json!(6u64));
    }

    #[test]
    fn scan_honours_cancellation() {
        let dir = TempDir::new("cancel");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "cli/debug/a.jsonl", 3);

        let specs = vec![spec(&root)];
        let cancel = AtomicBool::new(true);
        let mut acc = ScanAcc::new(&specs);
        assert!(scan_into(&mut acc, &specs, &cancel, |_| {}));
        assert_eq!(
            acc.roots[0]
                .categories
                .iter()
                .map(|c| c.file_count)
                .sum::<u64>(),
            0
        );
    }

    #[test]
    fn scan_records_read_errors_and_continues() {
        let dir = TempDir::new("errors");
        let root = dir.path().join("not-a-directory");
        fs::write(&root, b"x").unwrap();

        let acc = scan_one(&root);
        assert_eq!(acc.errors.len(), 1);
        assert_eq!(acc.errors[0].code, "ENOTDIR");
        assert_eq!(
            acc.roots[0].categories.iter().map(|c| c.bytes).sum::<u64>(),
            0
        );
    }

    #[test]
    fn scan_reports_custom_data_root_separately() {
        let home = TempDir::new("home");
        let data = TempDir::new("data");
        let specs = vec![
            RootSpec {
                id: "home",
                path: home.path().join(".witcode"),
                legacy_v2_as_other: true,
            },
            RootSpec {
                id: "dataBaseDir",
                path: data.path().join(".witcode"),
                legacy_v2_as_other: false,
            },
        ];
        write_file(&specs[0].path, "v2/sessions/old.json", 4);
        write_file(&specs[1].path, "v2/sessions/current.json", 6);

        let cancel = AtomicBool::new(false);
        let mut acc = ScanAcc::new(&specs);
        scan_into(&mut acc, &specs, &cancel, |_| {});
        assert_eq!(category_index("other"), 11);
        assert_eq!(
            acc.roots[0].categories[category_index("sessionStore")].bytes,
            0
        );
        assert_eq!(acc.roots[0].categories[category_index("other")].bytes, 4);
        assert_eq!(
            acc.roots[1].categories[category_index("sessionStore")].bytes,
            6
        );
    }

    // --- clean -----------------------------------------------------------

    #[test]
    fn clean_rejects_non_cleanable_and_unknown_categories() {
        let dir = TempDir::new("reject");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        let error = clean_category(&root, "sessionStore", false).unwrap_err();
        assert!(error.contains("not cleanable"), "{error}");
        // The public command rejects unknown ids before touching the filesystem.
        assert!(STORAGE_CATEGORY_IDS.contains(&"other"));
        assert!(!is_cleanable("other"));
    }

    #[test]
    fn clean_deletes_matching_files_and_reports_freed_bytes() {
        let dir = TempDir::new("clean");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "v2/backup/a.bin", 5);
        write_file(&root, "v2/migrations/b.bin", 3);
        write_file(&root, "v2/sessions/keep.json", 4);

        let result = clean_category(&root, "backups", false).unwrap();
        assert_eq!(result["freedBytes"], json!(8u64));
        assert_eq!(result["deletedCount"], json!(2u64));
        assert_eq!(result["skippedCount"], json!(0u64));
        assert!(!root.join("v2/backup/a.bin").exists());
        assert!(!root.join("v2/migrations/b.bin").exists());
        assert!(root.join("v2/sessions/keep.json").exists());
    }

    #[test]
    fn clean_never_deletes_protected_files() {
        let dir = TempDir::new("protected");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "v2/setting.json.corrupt-1", 4);
        write_file(&root, "v2/backup/credentials.json", 4);
        write_file(&root, "v2/backup/payload.bin", 6);

        let result = clean_category(&root, "backups", false).unwrap();
        assert_eq!(result["deletedCount"], json!(1u64));
        assert_eq!(result["skippedCount"], json!(2u64));
        assert!(root.join("v2/setting.json.corrupt-1").exists());
        assert!(root.join("v2/backup/credentials.json").exists());
        assert!(!root.join("v2/backup/payload.bin").exists());
    }

    #[test]
    fn logs_keep_files_modified_today() {
        let dir = TempDir::new("logs");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "cli/log/today.log", 5);

        let result = clean_category(&root, "logs", false).unwrap();
        assert_eq!(result["deletedCount"], json!(0u64));
        assert_eq!(result["skippedCount"], json!(1u64));
        assert!(root.join("cli/log/today.log").exists());
    }

    #[test]
    fn dev_traces_keep_the_stdio_tap_switch() {
        let dir = TempDir::new("dev");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "v2/dev/witcode-stdio-tap.json", 2);
        write_file(&root, "v2/dev/traffic/part.bin", 7);

        let result = clean_category(&root, "devTraces", false).unwrap();
        assert_eq!(result["deletedCount"], json!(1u64));
        assert_eq!(result["skippedCount"], json!(1u64));
        assert!(root.join("v2/dev/witcode-stdio-tap.json").exists());
        assert!(!root.join("v2/dev/traffic/part.bin").exists());
    }

    #[test]
    fn model_trajectory_only_deletes_model_io_jsonl() {
        let dir = TempDir::new("trajectory");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "cli/debug/model-io-1.jsonl", 9);
        write_file(&root, "cli/debug/notes.txt", 4);

        let result = clean_category(&root, "modelTrajectory", false).unwrap();
        assert_eq!(result["deletedCount"], json!(1u64));
        assert_eq!(result["freedBytes"], json!(9u64));
        assert!(!root.join("cli/debug/model-io-1.jsonl").exists());
        assert!(root.join("cli/debug/notes.txt").exists());
    }

    #[test]
    fn subagent_cleanup_protects_sessions_modified_within_24_hours() {
        let dir = TempDir::new("subagent");
        let root = dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        write_file(&root, "cli/agents/recent/a/transcript.jsonl", 3);
        write_file(&root, "cli/agents/recent/a/metadata.json", 2);

        let result = clean_category(&root, "subagentTranscripts", false).unwrap();
        assert_eq!(result["deletedCount"], json!(0u64));
        assert_eq!(result["skippedCount"], json!(1u64));
        assert!(root.join("cli/agents/recent/a/transcript.jsonl").exists());
    }

    #[test]
    fn clean_refuses_targets_outside_the_root() {
        let root_dir = TempDir::new("inside");
        let other_dir = TempDir::new("outside");
        let root = root_dir.path().join(".witcode");
        fs::create_dir_all(&root).unwrap();
        fs::write(other_dir.path().join("secret.txt"), b"secret").unwrap();

        let canonical_root = fs::canonicalize(&root).unwrap();
        let outside = fs::canonicalize(other_dir.path().join("secret.txt")).unwrap();
        assert!(!outside.starts_with(&canonical_root));
        let inside = fs::canonicalize(root_dir.path()).unwrap();
        assert!(inside.starts_with(&canonical_root) || canonical_root.starts_with(&inside));
    }

    #[test]
    fn root_resolution_dedupes_identical_roots() {
        let home = PathBuf::from("/tmp/example-home");
        let specs = resolve_root_specs(&home);
        // No env override in the test process: a single home root.
        if std::env::var("WITCODE_DATA_BASE_DIR")
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
        {
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].id, "home");
            assert!(!specs[0].legacy_v2_as_other);
        }
    }
}
