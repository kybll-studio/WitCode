use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{broadcast, watch, Semaphore};

use crate::archive::{
    apply_rewrites, extract_tar_gz, verify_archive_file, verify_required_files,
    ArchiveIdentityExpectation, ArchiveLimits, ExtractOptions,
};
use crate::atomic::{
    cleanup_stale_temp_files, read_json_file, remove_dir_all_retry, write_json_atomic,
};
use crate::checks::run_runtime_checks;
use crate::contract::{
    is_valid_tool_id, validate_configurations, validate_installation, LogLevel,
    PreinstalledToolArch, PreinstalledToolConfiguration, PreinstalledToolInstallation,
    PreinstalledToolInstalledSummary, PreinstalledToolManifest, PreinstalledToolPhase,
    PreinstalledToolPlatform, PreinstalledToolState, PreinstalledToolStatus,
    PreinstalledToolTarget, PreinstalledToolsCommand, PreinstalledToolsRelease,
    PreinstalledToolsState,
};
use crate::download::{CancellationToken, DownloadOptions, DownloadTransport};
use crate::entries::sync_bin_entries;
use crate::error::{IoStage, PreinstalledError, PreinstalledErrorKind, PreinstalledToolErrorCode};
use crate::manifest::ManifestProvider;
use crate::paths::{PreinstalledToolsPaths, ToolPaths};
use crate::settings::{FileSettingsStore, InstallerSettings, SettingsStore};

pub const DEFAULT_PROGRESS_INTERVAL_BYTES: u64 = 256 * 1024;
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;
pub const DEFAULT_MAX_CONCURRENT_PREPARES: usize = 1;

static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_STAGING_ID: AtomicU64 = AtomicU64::new(1);

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn storage_error(error: &std::io::Error) -> PreinstalledError {
    PreinstalledError::from_io(IoStage::Storage, error)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let shifted = days_since_epoch + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = (if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    }) as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

pub(crate) fn format_iso8601_utc(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_seconds = duration.as_secs();
    let days = (total_seconds / 86_400) as i64;
    let seconds_of_day = total_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Manifest source supplied to the installer runtime.
pub enum ManifestInput {
    /// Resolved configurations from contract Initialize.tools (None = catalog unavailable).
    Configurations(Option<Vec<PreinstalledToolConfiguration>>),
    /// Injectable provider (built-in catalog, remote descriptor, tests).
    Provider(Arc<dyn ManifestProvider>),
}

/// Optional external usage probe used to block deletion while a tool is in use.
pub trait ToolUsageGuard: Send + Sync {
    fn is_in_use(&self, tool_id: &str) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallProgress {
    Phase {
        tool_id: String,
        phase: PreinstalledToolPhase,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    Download {
        tool_id: String,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    Completed {
        tool_id: String,
        resource_id: String,
        version: String,
    },
    Failed {
        tool_id: String,
        error: PreinstalledToolErrorCode,
    },
}

/// Runtime event stream. Maps onto the process protocol (state / log) and exposes detailed
/// phase/download/completion progress for tests and embedders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallerEvent {
    Initialized,
    State(PreinstalledToolsState),
    Progress(InstallProgress),
    Log { level: LogLevel, message: String },
}

pub type EventSink = Arc<dyn Fn(InstallerEvent) + Send + Sync>;

pub struct InstallerOptions {
    pub data_root: PathBuf,
    pub release: PreinstalledToolsRelease,
    pub auto_prepare: bool,
    pub manifest: ManifestInput,
    pub windows_entry_shim: Option<PathBuf>,
    pub transport: Arc<dyn DownloadTransport>,
    pub settings_store: Option<Arc<dyn SettingsStore>>,
    pub usage_guard: Option<Arc<dyn ToolUsageGuard>>,
    pub platform: Option<PreinstalledToolPlatform>,
    pub arch: Option<PreinstalledToolArch>,
    pub progress_interval_bytes: u64,
    pub max_concurrent_prepares: usize,
    pub event_channel_capacity: usize,
    pub idle_timeout: Duration,
}

impl InstallerOptions {
    pub fn new(
        data_root: PathBuf,
        release: PreinstalledToolsRelease,
        manifest: ManifestInput,
        transport: Arc<dyn DownloadTransport>,
    ) -> Self {
        Self {
            data_root,
            release,
            auto_prepare: false,
            manifest,
            windows_entry_shim: None,
            transport,
            settings_store: None,
            usage_guard: None,
            platform: None,
            arch: None,
            progress_interval_bytes: DEFAULT_PROGRESS_INTERVAL_BYTES,
            max_concurrent_prepares: DEFAULT_MAX_CONCURRENT_PREPARES,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            idle_timeout: crate::download::DEFAULT_IDLE_TIMEOUT,
        }
    }

    pub fn with_auto_prepare(mut self, auto_prepare: bool) -> Self {
        self.auto_prepare = auto_prepare;
        self
    }

    pub fn with_windows_entry_shim(mut self, shim: Option<PathBuf>) -> Self {
        self.windows_entry_shim = shim;
        self
    }

    pub fn with_settings_store(mut self, store: Arc<dyn SettingsStore>) -> Self {
        self.settings_store = Some(store);
        self
    }

    pub fn with_usage_guard(mut self, guard: Arc<dyn ToolUsageGuard>) -> Self {
        self.usage_guard = Some(guard);
        self
    }

    pub fn with_platform(
        mut self,
        platform: PreinstalledToolPlatform,
        arch: PreinstalledToolArch,
    ) -> Self {
        self.platform = Some(platform);
        self.arch = Some(arch);
        self
    }

    pub fn with_progress_interval_bytes(mut self, bytes: u64) -> Self {
        self.progress_interval_bytes = bytes;
        self
    }

    pub fn with_max_concurrent_prepares(mut self, max: usize) -> Self {
        self.max_concurrent_prepares = max;
        self
    }

    pub fn with_event_channel_capacity(mut self, capacity: usize) -> Self {
        self.event_channel_capacity = capacity;
        self
    }

    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Lifecycle {
    Idle,
    Preparing {
        phase: PreinstalledToolPhase,
        downloaded_bytes: Option<u64>,
    },
    Failed {
        code: PreinstalledToolErrorCode,
    },
}

struct ToolRuntimeState {
    installed: Option<PreinstalledToolInstallation>,
    lifecycle: Lifecycle,
    entry_out_of_sync: bool,
    last_emitted_download_bytes: u64,
}

struct ActiveTask {
    cancel: CancellationToken,
    done: watch::Receiver<bool>,
    task_id: u64,
}

struct CoreState {
    configs: Option<HashMap<String, PreinstalledToolConfiguration>>,
    order: Vec<String>,
    tools: HashMap<String, ToolRuntimeState>,
    unlisted_installed: HashMap<String, PreinstalledToolInstallation>,
    auto_install_enabled: bool,
    agent_disabled: Vec<String>,
    tasks: HashMap<String, ActiveTask>,
    disposed: bool,
}

enum PrepareStart {
    Ready {
        snapshot: PreinstalledToolsState,
        changed: bool,
    },
    Started {
        snapshot: PreinstalledToolsState,
        cancel: CancellationToken,
        done_tx: watch::Sender<bool>,
        task_id: u64,
    },
}

#[derive(Default)]
struct RecoveryReport {
    installed: HashMap<String, PreinstalledToolInstallation>,
    removed_tools: usize,
    removed_staging: usize,
    removed_orphans: usize,
    corrupted_records: usize,
}

fn verify_stored_installation(
    tool_paths: &ToolPaths,
    tool_id: &str,
    record: PreinstalledToolInstallation,
) -> Option<PreinstalledToolInstallation> {
    validate_installation(&record).ok()?;
    if record.tool_id != tool_id {
        return None;
    }
    let expected_dir = tool_paths.version_dir(&record.resource_id);
    let expected_canonical = fs::canonicalize(&expected_dir).ok()?;
    let recorded_canonical = fs::canonicalize(&record.installation_dir).ok()?;
    if expected_canonical != recorded_canonical {
        return None;
    }
    verify_required_files(&expected_dir, &record.required_files).ok()?;
    Some(record)
}

fn recover_filesystem(
    paths: &PreinstalledToolsPaths,
    known_ids: Option<&[String]>,
) -> Result<RecoveryReport, PreinstalledError> {
    fs::create_dir_all(&paths.root_dir).map_err(|error| storage_error(&error))?;
    fs::create_dir_all(&paths.bin_dir).map_err(|error| storage_error(&error))?;
    fs::create_dir_all(&paths.tools_dir).map_err(|error| storage_error(&error))?;
    let mut report = RecoveryReport::default();
    let entries = fs::read_dir(&paths.tools_dir).map_err(|error| storage_error(&error))?;
    for entry in entries {
        let entry = entry.map_err(|error| storage_error(&error))?;
        let file_name = entry.file_name();
        let Some(tool_id) = file_name.to_str().map(str::to_owned) else {
            continue;
        };
        let file_type = entry.file_type().map_err(|error| storage_error(&error))?;
        if !file_type.is_dir() || !is_valid_tool_id(&tool_id) {
            continue;
        }
        if let Some(known) = known_ids {
            if !known.iter().any(|id| id == &tool_id) {
                if remove_dir_all_retry(&entry.path()).is_ok() {
                    report.removed_tools += 1;
                }
                continue;
            }
        }
        let tool_paths = paths.tool_paths_for_valid_id(&tool_id);
        if tool_paths.staging_dir.exists() && remove_dir_all_retry(&tool_paths.staging_dir).is_ok()
        {
            report.removed_staging += 1;
        }
        cleanup_stale_temp_files(&tool_paths.root_dir);
        cleanup_stale_temp_files(&tool_paths.versions_dir);
        let record = match read_json_file::<PreinstalledToolInstallation>(&tool_paths.record_path) {
            Ok(Some(record)) => Some(record),
            Ok(None) => None,
            Err(_) => {
                report.corrupted_records += 1;
                let _ = fs::remove_file(&tool_paths.record_path);
                None
            }
        };
        let mut valid_record: Option<PreinstalledToolInstallation> = None;
        if let Some(record) = record {
            match verify_stored_installation(&tool_paths, &tool_id, record) {
                Some(verified) => valid_record = Some(verified),
                None => {
                    report.corrupted_records += 1;
                    let _ = fs::remove_file(&tool_paths.record_path);
                }
            }
        }
        if tool_paths.versions_dir.exists() {
            let keep_id = valid_record
                .as_ref()
                .map(|record| record.resource_id.clone());
            let version_entries =
                fs::read_dir(&tool_paths.versions_dir).map_err(|error| storage_error(&error))?;
            for version_entry in version_entries {
                let version_entry = version_entry.map_err(|error| storage_error(&error))?;
                let name = version_entry.file_name();
                let keep = keep_id
                    .as_deref()
                    .is_some_and(|resource_id| name.to_str() == Some(resource_id));
                if keep {
                    continue;
                }
                let version_path = version_entry.path();
                let is_dir = version_entry
                    .file_type()
                    .map(|kind| kind.is_dir())
                    .unwrap_or(false);
                let removed = if is_dir {
                    remove_dir_all_retry(&version_path).is_ok()
                } else {
                    fs::remove_file(&version_path).is_ok()
                };
                if removed {
                    report.removed_orphans += 1;
                }
            }
        }
        if let Some(record) = valid_record {
            report.installed.insert(tool_id, record);
        }
    }
    cleanup_stale_temp_files(&paths.root_dir);
    Ok(report)
}

pub struct Installer {
    paths: PreinstalledToolsPaths,
    platform: PreinstalledToolPlatform,
    arch: PreinstalledToolArch,
    transport: Arc<dyn DownloadTransport>,
    settings_store: Arc<dyn SettingsStore>,
    usage_guard: Option<Arc<dyn ToolUsageGuard>>,
    windows_entry_shim: Option<PathBuf>,
    progress_interval_bytes: u64,
    idle_timeout: Duration,
    queue: Arc<Semaphore>,
    entry_sync: Mutex<()>,
    state: Mutex<CoreState>,
    events_tx: broadcast::Sender<InstallerEvent>,
    event_sink: RwLock<Option<EventSink>>,
}

impl Installer {
    pub async fn start(options: InstallerOptions) -> Result<Arc<Self>, PreinstalledError> {
        let platform = match options.platform {
            Some(platform) => platform,
            None => PreinstalledToolPlatform::current()?,
        };
        let arch = match options.arch {
            Some(arch) => arch,
            None => PreinstalledToolArch::current()?,
        };
        let paths = PreinstalledToolsPaths::resolve(&options.data_root, options.release)?;
        let configurations = match options.manifest {
            ManifestInput::Configurations(configs) => configs,
            ManifestInput::Provider(provider) => provider.load()?,
        };
        if let Some(configs) = &configurations {
            validate_configurations(configs, platform, arch)?;
        }
        let known_ids: Option<Vec<String>> = configurations.as_ref().map(|configs| {
            configs
                .iter()
                .map(|config| config.tool_id.clone())
                .collect()
        });
        let settings_store: Arc<dyn SettingsStore> = options.settings_store.unwrap_or_else(|| {
            Arc::new(FileSettingsStore::new(paths.root_dir.join("settings.json")))
        });
        let settings = match settings_store.load() {
            Ok(settings) => settings.normalized(),
            Err(error) => {
                tracing::warn!(
                    kind = error.kind().debug_name(),
                    "failed to load preinstalled tools settings; using defaults"
                );
                InstallerSettings::default()
            }
        };
        let auto_install_enabled = settings
            .preinstalled_tools_auto_install
            .unwrap_or(options.auto_prepare);
        let agent_disabled = settings
            .preinstalled_tools_agent_disabled
            .unwrap_or_default();

        let cleanup_paths = paths.clone();
        let cleanup_known = known_ids.clone();
        let recovery = tokio::task::spawn_blocking(move || {
            recover_filesystem(&cleanup_paths, cleanup_known.as_deref())
        })
        .await
        .map_err(|_| PreinstalledError::storage("recovery task panicked"))??;
        tracing::info!(
            removed_tools = recovery.removed_tools,
            removed_staging = recovery.removed_staging,
            removed_orphans = recovery.removed_orphans,
            corrupted_records = recovery.corrupted_records,
            "preinstalled tools recovery finished"
        );

        let mut configs_map: Option<HashMap<String, PreinstalledToolConfiguration>> = None;
        let mut order = Vec::new();
        let mut tools_map: HashMap<String, ToolRuntimeState> = HashMap::new();
        let unlisted_installed;
        if let Some(configs) = configurations {
            let mut map = HashMap::new();
            for config in configs {
                let tool_id = config.tool_id.clone();
                order.push(tool_id.clone());
                let installed = recovery.installed.get(&tool_id).cloned();
                tools_map.insert(
                    tool_id.clone(),
                    ToolRuntimeState {
                        installed,
                        lifecycle: Lifecycle::Idle,
                        entry_out_of_sync: false,
                        last_emitted_download_bytes: 0,
                    },
                );
                map.insert(tool_id, config);
            }
            configs_map = Some(map);
            unlisted_installed = HashMap::new();
        } else {
            unlisted_installed = recovery.installed;
        }

        let (events_tx, _) = broadcast::channel(options.event_channel_capacity.max(16));
        let runtime = Arc::new(Self {
            paths,
            platform,
            arch,
            transport: options.transport,
            settings_store,
            usage_guard: options.usage_guard,
            windows_entry_shim: options.windows_entry_shim,
            progress_interval_bytes: options.progress_interval_bytes,
            idle_timeout: options.idle_timeout,
            queue: Arc::new(Semaphore::new(options.max_concurrent_prepares.max(1))),
            entry_sync: Mutex::new(()),
            state: Mutex::new(CoreState {
                configs: configs_map,
                order,
                tools: tools_map,
                unlisted_installed,
                auto_install_enabled,
                agent_disabled,
                tasks: HashMap::new(),
                disposed: false,
            }),
            events_tx,
            event_sink: RwLock::new(None),
        });

        runtime.emit(InstallerEvent::Initialized);
        if let Err(error) = runtime.sync_entries_sync() {
            tracing::warn!(
                kind = error.kind().debug_name(),
                "initial entry sync failed"
            );
            runtime.mark_tools_out_of_sync(None);
        }
        runtime.emit_state();

        if options.auto_prepare && auto_install_enabled {
            let ids = runtime.order_snapshot();
            for tool_id in ids {
                if let Err(error) = runtime.enqueue_prepare(&tool_id) {
                    tracing::debug!(
                        tool_id = %tool_id,
                        kind = error.kind().debug_name(),
                        "auto prepare skipped"
                    );
                }
            }
        }
        Ok(runtime)
    }

    pub fn state(&self) -> PreinstalledToolsState {
        let state = lock_unpoisoned(&self.state);
        self.snapshot_locked(&state)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<InstallerEvent> {
        self.events_tx.subscribe()
    }

    pub fn set_event_sink(&self, sink: Option<EventSink>) {
        let mut guard = self
            .event_sink
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = sink;
    }

    pub fn is_disposed(&self) -> bool {
        lock_unpoisoned(&self.state).disposed
    }

    pub async fn execute_command(
        self: &Arc<Self>,
        command: PreinstalledToolsCommand,
    ) -> Result<PreinstalledToolsState, PreinstalledError> {
        if self.is_disposed() {
            return Err(PreinstalledError::invalid_input("installer disposed"));
        }
        match command {
            PreinstalledToolsCommand::SetAutoInstall { enabled } => {
                self.command_set_auto_install(enabled).await
            }
            PreinstalledToolsCommand::SetAgentEnabled { tool_id, enabled } => {
                self.command_set_agent_enabled(&tool_id, enabled)
            }
            PreinstalledToolsCommand::SyncEntries { tool_id } => {
                self.command_sync_entries(&tool_id)
            }
            PreinstalledToolsCommand::Prepare { tool_id } => self.enqueue_prepare(&tool_id),
            PreinstalledToolsCommand::Cancel { tool_id } => self.command_cancel(&tool_id),
            PreinstalledToolsCommand::Delete { tool_id } => self.command_delete(&tool_id),
        }
    }

    pub async fn wait_for_tool(&self, tool_id: &str) {
        let mut receiver = {
            let state = lock_unpoisoned(&self.state);
            state.tasks.get(tool_id).map(|task| task.done.clone())
        };
        if let Some(receiver) = receiver.as_mut() {
            wait_for_done(receiver).await;
        }
    }

    pub async fn wait_for_all_idle(&self) {
        let mut receivers: Vec<watch::Receiver<bool>> = {
            let state = lock_unpoisoned(&self.state);
            state.tasks.values().map(|task| task.done.clone()).collect()
        };
        for receiver in &mut receivers {
            wait_for_done(receiver).await;
        }
    }

    pub async fn cancel_and_wait(&self, tool_id: &str) -> Result<(), PreinstalledError> {
        if !is_valid_tool_id(tool_id) {
            return Err(PreinstalledError::invalid_input("invalid tool id"));
        }
        let (cancel, mut receiver) = {
            let state = lock_unpoisoned(&self.state);
            match state.tasks.get(tool_id) {
                Some(task) => (Some(task.cancel.clone()), Some(task.done.clone())),
                None => (None, None),
            }
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        if let Some(receiver) = receiver.as_mut() {
            wait_for_done(receiver).await;
        }
        Ok(())
    }

    pub async fn dispose(&self) -> Result<(), PreinstalledError> {
        let receivers: Vec<watch::Receiver<bool>> = {
            let mut state = lock_unpoisoned(&self.state);
            if state.disposed {
                return Ok(());
            }
            state.disposed = true;
            let cancels: Vec<CancellationToken> = state
                .tasks
                .values()
                .map(|task| task.cancel.clone())
                .collect();
            for cancel in cancels {
                cancel.cancel();
            }
            state.tasks.values().map(|task| task.done.clone()).collect()
        };
        for mut receiver in receivers {
            wait_for_done(&mut receiver).await;
        }
        self.emit(InstallerEvent::Log {
            level: LogLevel::Info,
            message: "preinstalled tools runtime disposed".to_owned(),
        });
        Ok(())
    }

    fn emit(&self, event: InstallerEvent) {
        let _ = self.events_tx.send(event.clone());
        let sink = {
            let guard = self
                .event_sink
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.clone()
        };
        if let Some(sink) = sink {
            sink(event);
        }
    }

    fn emit_state(&self) {
        let snapshot = self.state();
        self.emit(InstallerEvent::State(snapshot));
    }

    fn snapshot_locked(&self, state: &CoreState) -> PreinstalledToolsState {
        let mut tools = Vec::with_capacity(state.order.len());
        for tool_id in &state.order {
            let Some(config) = state
                .configs
                .as_ref()
                .and_then(|configs| configs.get(tool_id))
            else {
                continue;
            };
            let Some(runtime) = state.tools.get(tool_id) else {
                continue;
            };
            let target = config
                .manifest
                .as_ref()
                .map(|manifest| PreinstalledToolTarget {
                    resource_id: manifest.resource_id.clone(),
                    version: manifest.version.clone(),
                    archive_size_bytes: manifest.archive.size_bytes,
                    installed_size_bytes: manifest.installed_size_bytes,
                });
            let installed =
                runtime
                    .installed
                    .as_ref()
                    .map(|record| PreinstalledToolInstalledSummary {
                        resource_id: record.resource_id.clone(),
                        version: record.version.clone(),
                        installed_size_bytes: record.installed_size_bytes,
                    });
            let (status, phase, downloaded_bytes, error) = match &runtime.lifecycle {
                Lifecycle::Preparing {
                    phase,
                    downloaded_bytes,
                } => (
                    PreinstalledToolStatus::Preparing,
                    Some(*phase),
                    *downloaded_bytes,
                    None,
                ),
                Lifecycle::Failed { code } => {
                    (PreinstalledToolStatus::Failed, None, None, Some(*code))
                }
                Lifecycle::Idle => {
                    let ready = installed.as_ref().is_some_and(|summary| {
                        target
                            .as_ref()
                            .is_none_or(|target| target.resource_id == summary.resource_id)
                    });
                    (
                        if ready {
                            PreinstalledToolStatus::Ready
                        } else {
                            PreinstalledToolStatus::NotInstalled
                        },
                        None,
                        None,
                        None,
                    )
                }
            };
            let deletion_blocked = self
                .usage_guard
                .as_ref()
                .is_some_and(|guard| guard.is_in_use(tool_id))
                .then_some(true);
            tools.push(PreinstalledToolState {
                agent_enabled: !state.agent_disabled.contains(tool_id),
                entry_out_of_sync: runtime.entry_out_of_sync,
                tool_id: tool_id.clone(),
                display_name: config.display_name.clone(),
                status,
                target,
                installed,
                phase,
                downloaded_bytes,
                error,
                deletion_blocked,
            });
        }
        PreinstalledToolsState {
            auto_install_enabled: state.auto_install_enabled,
            tools,
        }
    }

    fn order_snapshot(&self) -> Vec<String> {
        lock_unpoisoned(&self.state).order.clone()
    }

    fn configured_tool(
        &self,
        tool_id: &str,
    ) -> Result<PreinstalledToolConfiguration, PreinstalledError> {
        if !is_valid_tool_id(tool_id) {
            return Err(PreinstalledError::invalid_input("invalid tool id"));
        }
        let state = lock_unpoisoned(&self.state);
        state
            .configs
            .as_ref()
            .and_then(|configs| configs.get(tool_id))
            .cloned()
            .ok_or_else(|| PreinstalledError::invalid_input("unknown tool id"))
    }

    fn tool_known(&self, tool_id: &str) -> bool {
        if !is_valid_tool_id(tool_id) {
            return false;
        }
        let state = lock_unpoisoned(&self.state);
        if state.tools.contains_key(tool_id) || state.unlisted_installed.contains_key(tool_id) {
            return true;
        }
        self.paths
            .tool(tool_id)
            .map(|tool_paths| tool_paths.record_path.exists())
            .unwrap_or(false)
    }

    fn mark_tools_out_of_sync(&self, only: Option<&str>) {
        let mut state = lock_unpoisoned(&self.state);
        if let Some(tool_id) = only {
            if let Some(tool) = state.tools.get_mut(tool_id) {
                tool.entry_out_of_sync = true;
            }
            return;
        }
        let disabled = state.agent_disabled.clone();
        for (tool_id, tool) in &mut state.tools {
            if tool.installed.is_some() && !disabled.contains(tool_id) {
                tool.entry_out_of_sync = true;
            }
        }
    }

    fn sync_entries_sync(&self) -> Result<(), PreinstalledError> {
        let _guard = lock_unpoisoned(&self.entry_sync);
        let installations: Vec<(String, PreinstalledToolInstallation)> = {
            let state = lock_unpoisoned(&self.state);
            let mut list = Vec::new();
            for tool_id in &state.order {
                if state.agent_disabled.contains(tool_id) {
                    continue;
                }
                if let Some(record) = state
                    .tools
                    .get(tool_id)
                    .and_then(|tool| tool.installed.as_ref())
                {
                    list.push((tool_id.clone(), record.clone()));
                }
            }
            for (tool_id, record) in &state.unlisted_installed {
                if state.agent_disabled.contains(tool_id) {
                    continue;
                }
                list.push((tool_id.clone(), record.clone()));
            }
            list
        };
        sync_bin_entries(
            &self.paths.bin_dir,
            &installations,
            self.windows_entry_shim.as_deref(),
        )?;
        let mut state = lock_unpoisoned(&self.state);
        for tool in state.tools.values_mut() {
            tool.entry_out_of_sync = false;
        }
        Ok(())
    }

    async fn command_set_auto_install(
        self: &Arc<Self>,
        enabled: bool,
    ) -> Result<PreinstalledToolsState, PreinstalledError> {
        let settings = {
            let state = lock_unpoisoned(&self.state);
            InstallerSettings {
                preinstalled_tools_auto_install: Some(enabled),
                preinstalled_tools_agent_disabled: Some(state.agent_disabled.clone()),
            }
        };
        self.settings_store.save(&settings)?;
        {
            let mut state = lock_unpoisoned(&self.state);
            state.auto_install_enabled = enabled;
        }
        self.emit_state();
        if enabled {
            let ids = self.order_snapshot();
            for tool_id in ids {
                if let Err(error) = self.enqueue_prepare(&tool_id) {
                    if !matches!(
                        error.kind(),
                        PreinstalledErrorKind::Busy | PreinstalledErrorKind::Unsupported
                    ) {
                        tracing::warn!(
                            tool_id = %tool_id,
                            kind = error.kind().debug_name(),
                            "auto prepare failed to start"
                        );
                    }
                }
            }
        }
        Ok(self.state())
    }

    fn command_set_agent_enabled(
        &self,
        tool_id: &str,
        enabled: bool,
    ) -> Result<PreinstalledToolsState, PreinstalledError> {
        if !is_valid_tool_id(tool_id) {
            return Err(PreinstalledError::invalid_input("invalid tool id"));
        }
        if !self.tool_known(tool_id) {
            return Err(PreinstalledError::invalid_input("unknown tool id"));
        }
        let mut disabled = lock_unpoisoned(&self.state).agent_disabled.clone();
        if enabled {
            disabled.retain(|id| id != tool_id);
        } else if !disabled.iter().any(|id| id == tool_id) {
            disabled.push(tool_id.to_owned());
        }
        disabled.sort();
        disabled.dedup();
        let settings = {
            let state = lock_unpoisoned(&self.state);
            InstallerSettings {
                preinstalled_tools_auto_install: Some(state.auto_install_enabled),
                preinstalled_tools_agent_disabled: Some(disabled.clone()),
            }
        };
        self.settings_store.save(&settings)?;
        {
            let mut state = lock_unpoisoned(&self.state);
            state.agent_disabled = disabled;
        }
        if let Err(error) = self.sync_entries_sync() {
            tracing::warn!(
                tool_id = %tool_id,
                kind = error.kind().debug_name(),
                "entry sync failed after agent toggle"
            );
            self.mark_tools_out_of_sync(Some(tool_id));
        }
        let snapshot = self.state();
        self.emit(InstallerEvent::State(snapshot.clone()));
        Ok(snapshot)
    }

    fn command_sync_entries(
        &self,
        tool_id: &str,
    ) -> Result<PreinstalledToolsState, PreinstalledError> {
        if !is_valid_tool_id(tool_id) {
            return Err(PreinstalledError::invalid_input("invalid tool id"));
        }
        if !self.tool_known(tool_id) {
            return Err(PreinstalledError::invalid_input("unknown tool id"));
        }
        match self.sync_entries_sync() {
            Ok(()) => {
                let snapshot = self.state();
                self.emit(InstallerEvent::State(snapshot.clone()));
                Ok(snapshot)
            }
            Err(error) => {
                self.mark_tools_out_of_sync(Some(tool_id));
                self.emit_state();
                Err(error)
            }
        }
    }

    fn command_cancel(&self, tool_id: &str) -> Result<PreinstalledToolsState, PreinstalledError> {
        if !is_valid_tool_id(tool_id) {
            return Err(PreinstalledError::invalid_input("invalid tool id"));
        }
        if !self.tool_known(tool_id) {
            return Err(PreinstalledError::invalid_input("unknown tool id"));
        }
        let cancel = {
            let state = lock_unpoisoned(&self.state);
            state.tasks.get(tool_id).map(|task| task.cancel.clone())
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
            tracing::info!(tool_id = %tool_id, "cancel requested");
        }
        Ok(self.state())
    }

    fn command_delete(&self, tool_id: &str) -> Result<PreinstalledToolsState, PreinstalledError> {
        if !is_valid_tool_id(tool_id) {
            return Err(PreinstalledError::invalid_input("invalid tool id"));
        }
        let tool_paths = self.paths.tool(tool_id)?;
        {
            let state = lock_unpoisoned(&self.state);
            let known = state.tools.contains_key(tool_id)
                || state.unlisted_installed.contains_key(tool_id)
                || tool_paths.record_path.exists();
            if !known {
                return Err(PreinstalledError::invalid_input("unknown tool id"));
            }
            if state.tasks.contains_key(tool_id) {
                return Err(PreinstalledError::busy("tool is preparing"));
            }
        }
        if let Some(guard) = &self.usage_guard {
            if guard.is_in_use(tool_id) {
                return Err(PreinstalledError::busy("tool is in use"));
            }
        }
        let had_installation = {
            let state = lock_unpoisoned(&self.state);
            state
                .tools
                .get(tool_id)
                .and_then(|tool| tool.installed.as_ref())
                .is_some()
                || state.unlisted_installed.contains_key(tool_id)
                || tool_paths.record_path.exists()
        };
        if !had_installation {
            let snapshot = {
                let mut state = lock_unpoisoned(&self.state);
                let mut changed = false;
                if let Some(tool) = state.tools.get_mut(tool_id) {
                    if tool.lifecycle != Lifecycle::Idle || tool.entry_out_of_sync {
                        tool.lifecycle = Lifecycle::Idle;
                        tool.entry_out_of_sync = false;
                        changed = true;
                    }
                }
                if changed {
                    Some(self.snapshot_locked(&state))
                } else {
                    None
                }
            };
            if let Some(snapshot) = snapshot {
                self.emit(InstallerEvent::State(snapshot.clone()));
                return Ok(snapshot);
            }
            return Ok(self.state());
        }
        match fs::remove_file(&tool_paths.record_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage_error(&error)),
        }
        {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(tool) = state.tools.get_mut(tool_id) {
                tool.installed = None;
                tool.lifecycle = Lifecycle::Idle;
                tool.entry_out_of_sync = false;
            }
            state.unlisted_installed.remove(tool_id);
        }
        let remove_result = remove_dir_all_retry(&tool_paths.root_dir);
        if self.sync_entries_sync().is_err() {
            self.mark_tools_out_of_sync(Some(tool_id));
        }
        let snapshot = self.state();
        self.emit(InstallerEvent::State(snapshot.clone()));
        match remove_result {
            Ok(()) => Ok(snapshot),
            Err(error) => Err(error),
        }
    }

    fn enqueue_prepare(
        self: &Arc<Self>,
        tool_id: &str,
    ) -> Result<PreinstalledToolsState, PreinstalledError> {
        let config = self.configured_tool(tool_id)?;
        let manifest = config.manifest.clone().ok_or_else(|| {
            PreinstalledError::unsupported("no target manifest for current platform")
        })?;
        let start = {
            let mut state = lock_unpoisoned(&self.state);
            if state.disposed {
                return Err(PreinstalledError::invalid_input("installer disposed"));
            }
            if state.tasks.contains_key(tool_id) {
                return Err(PreinstalledError::busy("tool is already preparing"));
            }
            let already_current = {
                let Some(tool) = state.tools.get_mut(tool_id) else {
                    return Err(PreinstalledError::invalid_input("unknown tool id"));
                };
                if matches!(tool.lifecycle, Lifecycle::Preparing { .. }) {
                    return Err(PreinstalledError::busy("tool is already preparing"));
                }
                if tool
                    .installed
                    .as_ref()
                    .is_some_and(|installed| installed.resource_id == manifest.resource_id)
                {
                    let was_failed = matches!(tool.lifecycle, Lifecycle::Failed { .. });
                    if was_failed {
                        tool.lifecycle = Lifecycle::Idle;
                    }
                    Some(was_failed)
                } else {
                    tool.lifecycle = Lifecycle::Preparing {
                        phase: PreinstalledToolPhase::Queued,
                        downloaded_bytes: None,
                    };
                    tool.last_emitted_download_bytes = 0;
                    None
                }
            };
            if let Some(changed) = already_current {
                PrepareStart::Ready {
                    snapshot: self.snapshot_locked(&state),
                    changed,
                }
            } else {
                let cancel = CancellationToken::new();
                let (done_tx, done_rx) = watch::channel(false);
                let task_id = NEXT_TASK_ID.fetch_add(1, Ordering::Relaxed);
                state.tasks.insert(
                    tool_id.to_owned(),
                    ActiveTask {
                        cancel: cancel.clone(),
                        done: done_rx,
                        task_id,
                    },
                );
                PrepareStart::Started {
                    snapshot: self.snapshot_locked(&state),
                    cancel,
                    done_tx,
                    task_id,
                }
            }
        };
        match start {
            PrepareStart::Ready { snapshot, changed } => {
                if changed {
                    self.emit(InstallerEvent::State(snapshot.clone()));
                }
                Ok(snapshot)
            }
            PrepareStart::Started {
                snapshot,
                cancel,
                done_tx,
                task_id,
            } => {
                self.emit(InstallerEvent::Progress(InstallProgress::Phase {
                    tool_id: tool_id.to_owned(),
                    phase: PreinstalledToolPhase::Queued,
                    downloaded_bytes: 0,
                    total_bytes: manifest.archive.size_bytes,
                }));
                self.emit(InstallerEvent::State(snapshot.clone()));
                let runtime = Arc::clone(self);
                let tool_id_owned = tool_id.to_owned();
                tokio::spawn(async move {
                    runtime
                        .run_prepare_task(tool_id_owned, manifest, cancel, done_tx, task_id)
                        .await;
                });
                Ok(snapshot)
            }
        }
    }

    async fn run_prepare_task(
        self: Arc<Self>,
        tool_id: String,
        manifest: PreinstalledToolManifest,
        cancel: CancellationToken,
        done_tx: watch::Sender<bool>,
        task_id: u64,
    ) {
        struct DoneGuard(watch::Sender<bool>);
        impl Drop for DoneGuard {
            fn drop(&mut self) {
                let _ = self.0.send(true);
            }
        }
        let _done_guard = DoneGuard(done_tx);
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.finish_prepare_failed(&tool_id, task_id, PreinstalledError::interrupted());
                return;
            }
            acquired = self.queue.clone().acquire_owned() => match acquired {
                Ok(permit) => permit,
                Err(_) => {
                    self.finish_prepare_failed(
                        &tool_id,
                        task_id,
                        PreinstalledError::runtime("prepare queue closed"),
                    );
                    return;
                }
            },
        };
        let result = self.run_prepare_inner(&tool_id, &manifest, &cancel).await;
        drop(permit);
        match result {
            Ok(record) => self.finish_prepare_success(&tool_id, task_id, record),
            Err(error) => self.finish_prepare_failed(&tool_id, task_id, error),
        }
    }

    async fn run_prepare_inner(
        self: &Arc<Self>,
        tool_id: &str,
        manifest: &PreinstalledToolManifest,
        cancel: &CancellationToken,
    ) -> Result<PreinstalledToolInstallation, PreinstalledError> {
        let tool_paths = self.paths.tool(tool_id)?;
        let staging_id = NEXT_STAGING_ID.fetch_add(1, Ordering::Relaxed);
        let work_dir = tool_paths.staging_dir.join(format!(
            "{}-{}-{staging_id}",
            manifest.resource_id,
            std::process::id()
        ));
        let archive_path = work_dir.join("archive.tar.gz");
        let extract_dir = work_dir.join("extracted");
        let final_dir = tool_paths.version_dir(&manifest.resource_id);
        let installation_dir = final_dir
            .to_str()
            .ok_or_else(|| PreinstalledError::unsupported("installation path is not utf-8"))?
            .to_owned();

        let step_result = async {
            for dir in [
                &tool_paths.root_dir,
                &tool_paths.versions_dir,
                &tool_paths.staging_dir,
                &work_dir,
            ] {
                fs::create_dir_all(dir).map_err(|error| storage_error(&error))?;
            }
            if cancel.is_cancelled() {
                return Err(PreinstalledError::interrupted());
            }

            // Downloading + verifying (ordered fallback over manifest.downloadUrls).
            let mut verified = false;
            let mut last_error: Option<PreinstalledError> = None;
            for url in &manifest.download_urls {
                if cancel.is_cancelled() {
                    return Err(PreinstalledError::interrupted());
                }
                self.transition_phase(
                    tool_id,
                    PreinstalledToolPhase::Downloading,
                    Some(0),
                    manifest.archive.size_bytes,
                );
                let _ = fs::remove_file(&archive_path);
                let progress = self.make_progress_callback(tool_id, manifest.archive.size_bytes);
                let outcome = self
                    .transport
                    .download(
                        url,
                        &archive_path,
                        &DownloadOptions {
                            max_bytes: manifest.archive.size_bytes,
                            idle_timeout: self.idle_timeout,
                        },
                        cancel,
                        &progress,
                    )
                    .await;
                match outcome {
                    Ok(_) => {
                        self.transition_phase(
                            tool_id,
                            PreinstalledToolPhase::Verifying,
                            None,
                            manifest.archive.size_bytes,
                        );
                        let path = archive_path.clone();
                        let expected_sha = manifest.archive.sha256.clone();
                        let expected_size = manifest.archive.size_bytes;
                        let cancel_verify = cancel.clone();
                        let verify_result = tokio::task::spawn_blocking(move || {
                            verify_archive_file(&path, expected_size, &expected_sha, &cancel_verify)
                        })
                        .await
                        .map_err(|_| PreinstalledError::runtime("verify task panicked"))?;
                        match verify_result {
                            Ok(()) => {
                                verified = true;
                                break;
                            }
                            Err(error) => {
                                if error.kind() == PreinstalledErrorKind::Interrupted {
                                    return Err(error);
                                }
                                last_error = Some(error);
                            }
                        }
                    }
                    Err(error) => {
                        if matches!(
                            error.kind(),
                            PreinstalledErrorKind::Network | PreinstalledErrorKind::Checksum
                        ) {
                            last_error = Some(error);
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
            if !verified {
                return Err(last_error
                    .unwrap_or_else(|| PreinstalledError::network("no download url succeeded")));
            }

            // Extracting + rewriting + required files.
            if cancel.is_cancelled() {
                return Err(PreinstalledError::interrupted());
            }
            self.transition_phase(
                tool_id,
                PreinstalledToolPhase::Extracting,
                None,
                manifest.archive.size_bytes,
            );
            let manifest_for_extract = manifest.clone();
            let archive_for_extract = archive_path.clone();
            let extract_dir_for_task = extract_dir.clone();
            let installation_dir_for_task = installation_dir.clone();
            let cancel_extract = cancel.clone();
            tokio::task::spawn_blocking(move || -> Result<(), PreinstalledError> {
                let identity = ArchiveIdentityExpectation::from_manifest(&manifest_for_extract);
                let options = ExtractOptions {
                    limits: ArchiveLimits::new(manifest_for_extract.installed_size_bytes),
                    cancel: &cancel_extract,
                    identity: Some(&identity),
                };
                extract_tar_gz(&archive_for_extract, &extract_dir_for_task, &options)?;
                if let Some(rules) = &manifest_for_extract.rewrite {
                    apply_rewrites(
                        &extract_dir_for_task,
                        rules,
                        &installation_dir_for_task,
                        manifest_for_extract.installed_size_bytes,
                        &cancel_extract,
                    )?;
                }
                verify_required_files(&extract_dir_for_task, &manifest_for_extract.required_files)?;
                Ok(())
            })
            .await
            .map_err(|_| PreinstalledError::extract("extract task panicked"))??;
            if cancel.is_cancelled() {
                return Err(PreinstalledError::interrupted());
            }

            // Checking: move version dir into place, run runtime checks, atomically write record.
            self.transition_phase(
                tool_id,
                PreinstalledToolPhase::Checking,
                None,
                manifest.archive.size_bytes,
            );
            let final_dir_for_move = final_dir.clone();
            let extract_dir_for_move = extract_dir.clone();
            tokio::task::spawn_blocking(move || -> Result<(), PreinstalledError> {
                if final_dir_for_move.exists() {
                    remove_dir_all_retry(&final_dir_for_move)?;
                }
                fs::rename(&extract_dir_for_move, &final_dir_for_move)
                    .map_err(|error| storage_error(&error))
            })
            .await
            .map_err(|_| PreinstalledError::storage("publish task panicked"))??;

            let publish_result: Result<PreinstalledToolInstallation, PreinstalledError> = async {
                run_runtime_checks(&final_dir, manifest, cancel).await?;
                if cancel.is_cancelled() {
                    return Err(PreinstalledError::interrupted());
                }
                let record = PreinstalledToolInstallation {
                    schema_version: 1,
                    tool_id: manifest.tool_id.clone(),
                    resource_id: manifest.resource_id.clone(),
                    version: manifest.version.clone(),
                    platform: self.platform,
                    arch: self.arch,
                    installation_dir: installation_dir.clone(),
                    installed_size_bytes: manifest.installed_size_bytes,
                    required_files: manifest.required_files.clone(),
                    entries: manifest.entries.clone(),
                    installed_at: format_iso8601_utc(SystemTime::now()),
                };
                validate_installation(&record)
                    .map_err(|_| PreinstalledError::storage("generated installation is invalid"))?;
                let record_path = tool_paths.record_path.clone();
                let record_for_write = record.clone();
                tokio::task::spawn_blocking(move || {
                    write_json_atomic(&record_path, &record_for_write)
                })
                .await
                .map_err(|_| PreinstalledError::storage("record task panicked"))??;
                Ok(record)
            }
            .await;
            let record = match publish_result {
                Ok(record) => record,
                Err(error) => {
                    let _ = remove_dir_all_retry(&final_dir);
                    return Err(error);
                }
            };
            {
                let mut state = lock_unpoisoned(&self.state);
                if let Some(tool) = state.tools.get_mut(tool_id) {
                    tool.installed = Some(record.clone());
                } else {
                    state
                        .unlisted_installed
                        .insert(tool_id.to_owned(), record.clone());
                }
            }
            let versions_dir_cleanup = tool_paths.versions_dir.clone();
            let active_resource_id = manifest.resource_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let Ok(entries) = fs::read_dir(&versions_dir_cleanup) else {
                    return;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_str() == Some(active_resource_id.as_str()) {
                        continue;
                    }
                    let path = entry.path();
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        let _ = remove_dir_all_retry(&path);
                    } else {
                        let _ = fs::remove_file(&path);
                    }
                }
            })
            .await;
            Ok(record)
        }
        .await;
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        if step_result.is_err() {
            let _ = remove_dir_all_retry(&work_dir);
        }
        step_result
    }

    fn make_progress_callback(
        self: &Arc<Self>,
        tool_id: &str,
        total_bytes: u64,
    ) -> impl Fn(u64) + Send + Sync + 'static {
        let runtime = Arc::clone(self);
        let tool_id = tool_id.to_owned();
        move |bytes: u64| {
            runtime.record_download_progress(&tool_id, bytes.min(total_bytes), total_bytes);
        }
    }

    fn record_download_progress(&self, tool_id: &str, bytes: u64, total_bytes: u64) {
        let should_emit = {
            let mut state = lock_unpoisoned(&self.state);
            let Some(tool) = state.tools.get_mut(tool_id) else {
                return;
            };
            let interval = self.progress_interval_bytes;
            let last_emitted = tool.last_emitted_download_bytes;
            match &mut tool.lifecycle {
                Lifecycle::Preparing {
                    phase: current_phase,
                    downloaded_bytes,
                } if *current_phase == PreinstalledToolPhase::Downloading => {
                    *downloaded_bytes = Some(bytes);
                    bytes > 0
                        && (interval == 0
                            || bytes == total_bytes
                            || bytes.saturating_sub(last_emitted) >= interval)
                }
                _ => false,
            }
        };
        if !should_emit {
            return;
        }
        {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(tool) = state.tools.get_mut(tool_id) {
                tool.last_emitted_download_bytes = bytes;
            }
        }
        self.emit(InstallerEvent::Progress(InstallProgress::Download {
            tool_id: tool_id.to_owned(),
            downloaded_bytes: bytes,
            total_bytes,
        }));
        self.emit_state();
    }

    fn transition_phase(
        &self,
        tool_id: &str,
        phase: PreinstalledToolPhase,
        downloaded_bytes: Option<u64>,
        total_bytes: u64,
    ) {
        {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(tool) = state.tools.get_mut(tool_id) {
                if let Lifecycle::Preparing {
                    phase: current_phase,
                    downloaded_bytes: current_bytes,
                } = &mut tool.lifecycle
                {
                    *current_phase = phase;
                    *current_bytes = downloaded_bytes;
                    tool.last_emitted_download_bytes = downloaded_bytes.unwrap_or(0);
                }
            }
        }
        self.emit(InstallerEvent::Progress(InstallProgress::Phase {
            tool_id: tool_id.to_owned(),
            phase,
            downloaded_bytes: downloaded_bytes.unwrap_or(0),
            total_bytes,
        }));
        self.emit_state();
    }

    fn finish_prepare_success(
        &self,
        tool_id: &str,
        task_id: u64,
        record: PreinstalledToolInstallation,
    ) {
        {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(tool) = state.tools.get_mut(tool_id) {
                tool.installed = Some(record.clone());
                tool.lifecycle = Lifecycle::Idle;
                tool.last_emitted_download_bytes = 0;
            } else {
                state
                    .unlisted_installed
                    .insert(tool_id.to_owned(), record.clone());
            }
        }
        let sync_result = self.sync_entries_sync();
        let snapshot = {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(tool) = state.tools.get_mut(tool_id) {
                if sync_result.is_err() {
                    tool.entry_out_of_sync = true;
                }
            }
            if state
                .tasks
                .get(tool_id)
                .is_some_and(|task| task.task_id == task_id)
            {
                state.tasks.remove(tool_id);
            }
            self.snapshot_locked(&state)
        };
        if let Err(error) = &sync_result {
            tracing::warn!(
                tool_id = %tool_id,
                kind = error.kind().debug_name(),
                "entry sync failed after install"
            );
        }
        self.emit(InstallerEvent::Progress(InstallProgress::Completed {
            tool_id: tool_id.to_owned(),
            resource_id: record.resource_id.clone(),
            version: record.version.clone(),
        }));
        self.emit(InstallerEvent::State(snapshot));
    }

    fn finish_prepare_failed(&self, tool_id: &str, task_id: u64, error: PreinstalledError) {
        let code = error.code();
        let snapshot = {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(tool) = state.tools.get_mut(tool_id) {
                tool.lifecycle = Lifecycle::Failed { code };
                tool.last_emitted_download_bytes = 0;
            }
            if state
                .tasks
                .get(tool_id)
                .is_some_and(|task| task.task_id == task_id)
            {
                state.tasks.remove(tool_id);
            }
            self.snapshot_locked(&state)
        };
        tracing::warn!(
            tool_id = %tool_id,
            kind = error.kind().debug_name(),
            code = %code,
            "prepare failed"
        );
        self.emit(InstallerEvent::Progress(InstallProgress::Failed {
            tool_id: tool_id.to_owned(),
            error: code,
        }));
        self.emit(InstallerEvent::State(snapshot));
    }
}

async fn wait_for_done(receiver: &mut watch::Receiver<bool>) {
    if *receiver.borrow() {
        return;
    }
    while receiver.changed().await.is_ok() {
        if *receiver.borrow() {
            return;
        }
    }
}
