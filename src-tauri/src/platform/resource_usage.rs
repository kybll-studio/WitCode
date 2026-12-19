//! Native resource usage sampling for the resource manager window (CPU / memory tabs).
//!
//! The Electron reference implementation samples process metrics in Node's main process.
//! That code cannot be reused from Tauri, so this module re-implements the same contract with
//! Win32 APIs:
//!
//! - process tree / names: `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)`,
//! - CPU: `GetProcessTimes` (kernel + user, 100 ns units) and `GetSystemTimes` for the machine,
//! - memory: `GetProcessMemoryInfo` (working set) and `GlobalMemoryStatusEx`,
//! - logical CPU count: [`std::thread::available_parallelism`].
//!
//! The snapshot shape matches `ResourceUsageSnapshot` from
//! `ui/vendor/witcode/shared/src/protocol.ts`. CPU percentages are normalized per machine
//! (100% = every logical core busy). A process row that has no CPU baseline yet is reported
//! with `sampled: false` and `cpuPercent: 0`; it must never be fabricated as sampled.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Error returned while sampling has not been enabled by the resource manager window.
pub const INACTIVE_ERROR: &str = "Resource sampling is inactive";

/// Error returned on platforms where the native sampler is not implemented.
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub const UNAVAILABLE_ERROR: &str = "resource usage sampling is unavailable on this platform";

/// Machine-wide CPU counters from `GetSystemTimes`, in 100 ns units.
///
/// `kernel` includes idle time (Windows semantics), so `kernel + user` is the total time
/// accumulated by all logical cores and `(kernel - idle) + user` is the busy portion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
struct SystemTimes {
    idle: u64,
    kernel: u64,
    user: u64,
}

/// Baseline recorded for one process between two samples. Used both for CPU deltas and to
/// detect pid reuse: a different command or a backwards CPU counter means a new process.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
struct ProcessBaseline {
    command: String,
    cpu_time_100ns: u64,
}

#[derive(Debug, Default)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
struct SamplerState {
    active: bool,
    system_baseline: Option<SystemTimes>,
    process_baselines: HashMap<u32, ProcessBaseline>,
}

static SAMPLER_STATE: OnceLock<Mutex<SamplerState>> = OnceLock::new();

fn sampler_state() -> &'static Mutex<SamplerState> {
    SAMPLER_STATE.get_or_init(|| Mutex::new(SamplerState::default()))
}

fn lock_sampler_state() -> MutexGuard<'static, SamplerState> {
    sampler_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Enables or disables sampling and resets every CPU baseline.
///
/// Enabling does not snapshot immediately: the first [`get_resource_usage_snapshot`] call
/// records the baseline, and the second one produces CPU deltas. Disabling drops the
/// baselines and makes subsequent snapshot requests fail closed.
pub fn set_resource_usage_sampling_active(active: bool) -> Result<(), String> {
    let mut state = lock_sampler_state();
    state.active = active;
    state.system_baseline = None;
    state.process_baselines.clear();
    Ok(())
}

/// Returns one resource usage snapshot for the current process tree.
///
/// Fails explicitly while sampling is inactive (the UI shows the error instead of a
/// fabricated success) and on platforms where the native sampler is unavailable.
pub fn get_resource_usage_snapshot() -> Result<serde_json::Value, String> {
    let mut state = lock_sampler_state();
    if !state.active {
        return Err(INACTIVE_ERROR.to_owned());
    }

    #[cfg(target_os = "windows")]
    {
        windows_impl::sample(&mut state)
    }

    #[cfg(not(target_os = "windows"))]
    {
        Err(UNAVAILABLE_ERROR.to_owned())
    }
}

// ── Pure helpers (unit tested on every platform) ──

/// Rounds a percentage to two decimals and clamps it to `0..=100`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn round_percent(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    ((value * 100.0).round() / 100.0).clamp(0.0, 100.0)
}

/// Computes `(total, busy)` CPU deltas in 100 ns units from two `GetSystemTimes` samples.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn system_cpu_deltas(previous: SystemTimes, current: SystemTimes) -> (u64, u64) {
    let idle = current.idle.saturating_sub(previous.idle);
    let kernel = current.kernel.saturating_sub(previous.kernel);
    let user = current.user.saturating_sub(previous.user);
    // `kernel` already contains idle time in the Windows accounting model.
    let total = kernel.saturating_add(user);
    let busy = kernel.saturating_sub(idle).saturating_add(user);
    (total, busy)
}

/// Machine-normalized CPU percentage from a process delta and the machine-wide total delta.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn process_cpu_percent(process_delta_100ns: u64, total_delta_100ns: u64) -> f64 {
    if total_delta_100ns == 0 {
        return 0.0;
    }
    round_percent(process_delta_100ns as f64 * 100.0 / total_delta_100ns as f64)
}

/// Machine-wide CPU percentage between two samples.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn system_cpu_percent(previous: SystemTimes, current: SystemTimes) -> f64 {
    let (total, busy) = system_cpu_deltas(previous, current);
    process_cpu_percent(busy, total)
}

/// Returns every pid reachable from `root` through `(pid, parent_pid)` edges, including the
/// root itself. Cycles and duplicate edges are tolerated. The result is sorted by pid so the
/// snapshot order is deterministic.
fn collect_process_tree(root: u32, table: &[(u32, u32)]) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, parent_pid) in table {
        children.entry(parent_pid).or_default().push(pid);
    }

    let mut visited: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<u32> = VecDeque::from([root]);
    let mut tree: Vec<u32> = Vec::new();
    while let Some(pid) = queue.pop_front() {
        if !visited.insert(pid) {
            continue;
        }
        tree.push(pid);
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                if !visited.contains(&kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    tree.sort_unstable();
    tree
}

/// Strips a trailing `.exe` (case-insensitive) and falls back to `unknown` for empty names.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn exe_stem(exe_name: &str) -> String {
    let trimmed = exe_name.trim();
    let stem = if trimmed.to_ascii_lowercase().ends_with(".exe") {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    };
    if stem.is_empty() {
        "unknown".to_owned()
    } else {
        stem.to_owned()
    }
}

/// Display identity of one process tree row.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
struct ProcessIdentity {
    name: String,
    category: &'static str,
    group_key: &'static str,
    group_label: &'static str,
}

/// Minimal, honest classification of the current process tree.
///
/// There is no registry mapping plugins to OS processes yet, so plugin categories are never
/// fabricated. WebView2 renderers and `conhost` are attributed to base services; every other
/// descendant is reported as a task process.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn classify_process(pid: u32, current_pid: u32, exe_name: &str) -> ProcessIdentity {
    if pid == current_pid {
        return ProcessIdentity {
            name: "witcode-main".to_owned(),
            category: "base",
            group_key: "main",
            group_label: "Main",
        };
    }

    let lower = exe_name.to_ascii_lowercase();
    let stem = exe_stem(exe_name);

    if lower.contains("msedgewebview2") {
        return ProcessIdentity {
            name: format!("witcode-renderer-{pid}"),
            category: "base",
            group_key: "renderer",
            group_label: "Renderer",
        };
    }

    if stem.eq_ignore_ascii_case("conhost") {
        return ProcessIdentity {
            name: stem,
            category: "base",
            group_key: "utility",
            group_label: "Utility",
        };
    }

    ProcessIdentity {
        name: stem,
        category: "task",
        group_key: "task",
        group_label: "Task",
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn epoch_millis() -> Result<u64, String> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| format!("system clock is before the Unix epoch: {error}"))?;
    u64::try_from(elapsed.as_millis()).map_err(|_| "system clock is out of range".to_owned())
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn logical_cpu_count() -> u32 {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .min(u32::MAX as usize) as u32
}

// ── Windows implementation ──

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::collections::HashMap;
    use std::mem::size_of;

    use serde_json::{json, Value};
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, GetProcessTimes, GetSystemTimes, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{
        classify_process, collect_process_tree, epoch_millis, logical_cpu_count,
        process_cpu_percent, round_percent, system_cpu_deltas, system_cpu_percent, ProcessBaseline,
        SamplerState, SystemTimes,
    };

    /// RAII wrapper so every Win32 handle is closed on all exit paths.
    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // Closing a valid handle cannot fail in a way we can act on here.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct RawProcess {
        pid: u32,
        parent_pid: u32,
        exe_name: String,
    }

    #[derive(Debug, Clone, Copy)]
    struct ProcessMetrics {
        cpu_time_100ns: u64,
        working_set_bytes: u64,
    }

    fn filetime_to_u64(time: FILETIME) -> u64 {
        ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64
    }

    fn wide_to_string(buffer: &[u16]) -> String {
        let end = buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..end])
    }

    fn query_process_table() -> Result<Vec<RawProcess>, String> {
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .map_err(|error| format!("CreateToolhelp32Snapshot failed: {error}"))?;
        let handle = OwnedHandle(handle);

        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut processes = Vec::new();
        if unsafe { Process32FirstW(handle.0, &mut entry) }.is_ok() {
            loop {
                processes.push(RawProcess {
                    pid: entry.th32ProcessID,
                    parent_pid: entry.th32ParentProcessID,
                    exe_name: wide_to_string(&entry.szExeFile),
                });
                if unsafe { Process32NextW(handle.0, &mut entry) }.is_err() {
                    break;
                }
            }
        }
        Ok(processes)
    }

    fn query_system_times() -> Result<SystemTimes, String> {
        let mut idle = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }
            .map_err(|error| format!("GetSystemTimes failed: {error}"))?;
        Ok(SystemTimes {
            idle: filetime_to_u64(idle),
            kernel: filetime_to_u64(kernel),
            user: filetime_to_u64(user),
        })
    }

    /// Returns `(total_physical_bytes, available_physical_bytes)`.
    fn query_system_memory() -> Result<(u64, u64), String> {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        unsafe { GlobalMemoryStatusEx(&mut status) }
            .map_err(|error| format!("GlobalMemoryStatusEx failed: {error}"))?;
        Ok((status.ullTotalPhys, status.ullAvailPhys))
    }

    /// Reads CPU time and working set for one process. Returns `None` when the process has
    /// exited or cannot be opened (it is then reported as unsampled topology only).
    fn query_process_metrics(pid: u32) -> Option<ProcessMetrics> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let handle = OwnedHandle(handle);

        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) }
            .ok()?;
        let cpu_time_100ns = filetime_to_u64(kernel) + filetime_to_u64(user);

        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let working_set_bytes = match unsafe {
            GetProcessMemoryInfo(
                handle.0,
                &mut counters,
                size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            )
        } {
            Ok(()) => counters.WorkingSetSize as u64,
            Err(_) => 0,
        };

        Some(ProcessMetrics {
            cpu_time_100ns,
            working_set_bytes,
        })
    }

    pub(super) fn sample(state: &mut SamplerState) -> Result<Value, String> {
        let sampled_at = epoch_millis()?;
        let cpu_count = logical_cpu_count();
        let (memory_total, memory_available) = query_system_memory()?;
        let system_now = query_system_times()?;
        let table = query_process_table()?;

        let current_pid = unsafe { GetCurrentProcessId() };
        let tree_edges: Vec<(u32, u32)> = table
            .iter()
            .map(|process| (process.pid, process.parent_pid))
            .collect();
        let tree = collect_process_tree(current_pid, &tree_edges);
        let by_pid: HashMap<u32, &RawProcess> =
            table.iter().map(|process| (process.pid, process)).collect();

        let system_delta = state
            .system_baseline
            .map(|previous| system_cpu_deltas(previous, system_now));
        let system_cpu = state
            .system_baseline
            .map(|previous| system_cpu_percent(previous, system_now))
            .unwrap_or(0.0);

        let mut next_baselines: HashMap<u32, ProcessBaseline> = HashMap::with_capacity(tree.len());
        let mut processes: Vec<Value> = Vec::with_capacity(tree.len());
        let mut app_delta_100ns: u64 = 0;
        let mut app_memory_bytes: u64 = 0;

        for pid in tree {
            let Some(raw) = by_pid.get(&pid) else {
                continue;
            };
            let identity = classify_process(pid, current_pid, &raw.exe_name);
            let metrics = query_process_metrics(pid);

            // A baseline is only valid when the command is unchanged and the CPU counter did
            // not move backwards (pid reuse protection).
            let (sampled, delta_100ns) = match (metrics, state.process_baselines.get(&pid)) {
                (Some(current), Some(baseline))
                    if baseline.command == raw.exe_name
                        && current.cpu_time_100ns >= baseline.cpu_time_100ns =>
                {
                    (true, current.cpu_time_100ns - baseline.cpu_time_100ns)
                }
                _ => (false, 0),
            };

            let cpu_percent = match system_delta {
                Some((total, _)) if sampled => process_cpu_percent(delta_100ns, total),
                _ => 0.0,
            };
            let memory_bytes = metrics.map(|value| value.working_set_bytes).unwrap_or(0);

            app_delta_100ns = app_delta_100ns.saturating_add(delta_100ns);
            app_memory_bytes = app_memory_bytes.saturating_add(memory_bytes);

            if let Some(current) = metrics {
                next_baselines.insert(
                    pid,
                    ProcessBaseline {
                        command: raw.exe_name.clone(),
                        cpu_time_100ns: current.cpu_time_100ns,
                    },
                );
            }

            processes.push(json!({
                "pid": pid,
                "name": identity.name,
                "category": identity.category,
                "groupKey": identity.group_key,
                "groupLabel": identity.group_label,
                "cpuPercent": cpu_percent,
                "memoryBytes": memory_bytes,
                "sampled": sampled,
            }));
        }

        let app_cpu_percent = match system_delta {
            Some((total, _)) => process_cpu_percent(app_delta_100ns, total),
            None => 0.0,
        };

        state.system_baseline = Some(system_now);
        state.process_baselines = next_baselines;

        Ok(json!({
            "sampledAt": sampled_at,
            "logicalCpuCount": cpu_count,
            "system": {
                "cpuPercent": round_percent(system_cpu),
                "memoryTotalBytes": memory_total,
                "memoryUsedBytes": memory_total.saturating_sub(memory_available),
            },
            "app": {
                "cpuPercent": app_cpu_percent,
                "memoryBytes": app_memory_bytes,
            },
            "processes": processes,
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn round_percent_clamps_and_rounds_to_two_decimals() {
        assert_eq!(round_percent(12.3456), 12.35);
        assert_eq!(round_percent(0.004), 0.0);
        assert_eq!(round_percent(-3.0), 0.0);
        assert_eq!(round_percent(150.0), 100.0);
        assert_eq!(round_percent(f64::NAN), 0.0);
    }

    #[test]
    fn system_cpu_deltas_follow_windows_idle_accounting() {
        // Half the accumulated core time was idle: 50% busy.
        let previous = SystemTimes {
            idle: 100,
            kernel: 1_000,
            user: 500,
        };
        let current = SystemTimes {
            idle: 200,
            kernel: 1_100,
            user: 600,
        };
        assert_eq!(system_cpu_deltas(previous, current), (200, 100));
        assert_eq!(system_cpu_percent(previous, current), 50.0);

        // No elapsed time yields zero, never NaN.
        assert_eq!(system_cpu_deltas(previous, previous), (0, 0));
        assert_eq!(system_cpu_percent(previous, previous), 0.0);

        // Fully idle machine: kernel delta equals idle delta.
        let idle_now = SystemTimes {
            idle: 1_000,
            kernel: 1_000,
            user: 0,
        };
        assert_eq!(
            system_cpu_deltas(SystemTimes::default(), idle_now),
            (1_000, 0)
        );
        assert_eq!(system_cpu_percent(SystemTimes::default(), idle_now), 0.0);

        // Fully busy machine: no idle time accumulated.
        let busy_now = SystemTimes {
            idle: 0,
            kernel: 200,
            user: 200,
        };
        assert_eq!(
            system_cpu_deltas(SystemTimes::default(), busy_now),
            (400, 400)
        );
        assert_eq!(system_cpu_percent(SystemTimes::default(), busy_now), 100.0);
    }

    #[test]
    fn process_cpu_percent_is_machine_normalized_and_bounded() {
        assert_eq!(process_cpu_percent(50, 400), 12.5);
        assert_eq!(process_cpu_percent(0, 400), 0.0);
        assert_eq!(process_cpu_percent(400, 400), 100.0);
        // A counter anomaly can exceed the machine total; it must clamp instead of overflowing.
        assert_eq!(process_cpu_percent(800, 400), 100.0);
        assert_eq!(process_cpu_percent(100, 0), 0.0);
    }

    #[test]
    fn collect_process_tree_keeps_only_reachable_descendants() {
        let table = [
            (100u32, 1u32), // current process
            (200, 100),     // child
            (300, 100),     // child
            (400, 200),     // grandchild
            (500, 888),     // unrelated subtree
            (600, 400),     // great-grandchild
            (999, 600),     // descendant
            (100, 999),     // cycle back to the root
        ];
        assert_eq!(
            collect_process_tree(100, &table),
            vec![100, 200, 300, 400, 600, 999]
        );
        // A root that is not in the table is still reported and has no children.
        assert_eq!(collect_process_tree(42, &table), vec![42]);
    }

    #[test]
    fn classify_process_uses_honest_categories_and_groups() {
        let main = classify_process(10, 10, "witcode-desktop.exe");
        assert_eq!(main.name, "witcode-main");
        assert_eq!(main.category, "base");
        assert_eq!(main.group_key, "main");
        assert_eq!(main.group_label, "Main");

        let renderer = classify_process(20, 10, "msedgewebview2.exe");
        assert_eq!(renderer.name, "witcode-renderer-20");
        assert_eq!(renderer.category, "base");
        assert_eq!(renderer.group_key, "renderer");
        assert_eq!(renderer.group_label, "Renderer");

        let conhost = classify_process(30, 10, "CONHOST.EXE");
        assert_eq!(conhost.name, "CONHOST");
        assert_eq!(conhost.category, "base");
        assert_eq!(conhost.group_key, "utility");
        assert_eq!(conhost.group_label, "Utility");

        let task = classify_process(40, 10, "node.exe");
        assert_eq!(task.name, "node");
        assert_eq!(task.category, "task");
        assert_eq!(task.group_key, "task");
        assert_eq!(task.group_label, "Task");

        // WebView2 detection is case-insensitive and wins over the generic task bucket.
        assert_eq!(
            classify_process(50, 10, "MSEdgeWebView2.exe").group_key,
            "renderer"
        );

        let unnamed = classify_process(60, 10, "");
        assert_eq!(unnamed.name, "unknown");
        assert_eq!(unnamed.category, "task");
    }

    #[test]
    fn exe_stem_strips_only_a_trailing_exe() {
        assert_eq!(exe_stem("node.exe"), "node");
        assert_eq!(exe_stem("NODE.EXE"), "NODE");
        assert_eq!(exe_stem("node"), "node");
        assert_eq!(exe_stem("node.exe.exe"), "node.exe");
        assert_eq!(exe_stem("  conhost.exe  "), "conhost");
        assert_eq!(exe_stem(""), "unknown");
    }

    // Only one stateful sampler test may exist per platform: the sampler state is a process
    // global and Rust tests run in parallel. On Windows the lifecycle test below covers the
    // inactive failure path as well.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn snapshot_fails_closed_while_inactive() {
        set_resource_usage_sampling_active(false).unwrap();
        assert_eq!(
            get_resource_usage_snapshot().unwrap_err(),
            INACTIVE_ERROR,
            "inactive sampling must never fabricate a snapshot"
        );
        // Enabling on an unsupported platform is still allowed; the snapshot is the gate.
        set_resource_usage_sampling_active(true).unwrap();
        assert_eq!(
            get_resource_usage_snapshot().unwrap_err(),
            UNAVAILABLE_ERROR
        );
        set_resource_usage_sampling_active(false).unwrap();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_snapshot_lifecycle_reports_a_real_process_tree() {
        set_resource_usage_sampling_active(false).unwrap();
        assert_eq!(get_resource_usage_snapshot().unwrap_err(), INACTIVE_ERROR);

        set_resource_usage_sampling_active(true).unwrap();

        let first = match get_resource_usage_snapshot() {
            Ok(value) => value,
            Err(error) => panic!("first snapshot failed: {error}"),
        };
        assert!(first["sampledAt"].as_u64().unwrap() > 0);
        assert!(first["logicalCpuCount"].as_u64().unwrap() >= 1);

        let system = &first["system"];
        let total_memory = system["memoryTotalBytes"].as_u64().unwrap();
        let used_memory = system["memoryUsedBytes"].as_u64().unwrap();
        assert!(total_memory > 0);
        assert!(used_memory <= total_memory);
        assert!((0.0..=100.0).contains(&system["cpuPercent"].as_f64().unwrap()));
        assert!((0.0..=100.0).contains(&first["app"]["cpuPercent"].as_f64().unwrap()));

        let current_pid = std::process::id();
        let processes = first["processes"].as_array().unwrap();
        assert!(!processes.is_empty());
        let current_row = processes
            .iter()
            .find(|row| row["pid"].as_u64() == Some(current_pid as u64))
            .unwrap_or_else(|| panic!("current pid {current_pid} missing from process tree"));
        assert_eq!(current_row["name"], json!("witcode-main"));
        assert_eq!(current_row["category"], json!("base"));
        assert_eq!(current_row["groupKey"], json!("main"));
        assert_eq!(current_row["groupLabel"], json!("Main"));
        assert_eq!(
            current_row["sampled"],
            json!(false),
            "the first sample has no CPU baseline yet"
        );
        assert_eq!(current_row["cpuPercent"], json!(0.0));
        assert!(current_row["memoryBytes"].as_u64().unwrap() > 0);

        let second = get_resource_usage_snapshot().unwrap();
        let second_current = second["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["pid"].as_u64() == Some(current_pid as u64))
            .expect("current process row");
        assert_eq!(
            second_current["sampled"],
            json!(true),
            "the second sample must carry a CPU delta"
        );
        assert!((0.0..=100.0).contains(&second_current["cpuPercent"].as_f64().unwrap()));
        assert!(
            (0.0..=100.0).contains(&second["system"]["cpuPercent"].as_f64().unwrap()),
            "system CPU must be normalized to 0..=100"
        );
        assert!((0.0..=100.0).contains(&second["app"]["cpuPercent"].as_f64().unwrap()));

        set_resource_usage_sampling_active(false).unwrap();
        assert_eq!(get_resource_usage_snapshot().unwrap_err(), INACTIVE_ERROR);
    }
}
