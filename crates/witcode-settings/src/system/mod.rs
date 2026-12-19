//! `system` channel service implementation (upstream `ISystemService`) plus the
//! Tauri-independent Windows integrated terminal shell discovery.

pub mod service;
pub mod shells;

pub use service::{
    IntranetProbeResult, IntranetProbeServiceTargetResult, IntranetProbeTargetResult,
    IntranetProbeTcpTargetResult, NowMsFn, ServiceProbeFn, ServiceProbeParams, ServiceProbeResult,
    SystemInfo, SystemService, SystemServiceOptions, TcpProbeFn, TcpProbeParams,
};
pub use shells::{
    discover_windows_git_bash, list_integrated_terminal_shell_options, GitBashDiscoveryOverrides,
    GitBashInstallation, IntegratedTerminalShellOption, IsExecutableFn, ReadRegistryInstallRootsFn,
    ReadTextFileFn, FIXED_GIT_BASH_PATHS,
};
