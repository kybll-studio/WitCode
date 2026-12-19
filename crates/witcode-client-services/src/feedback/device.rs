//! Host platform/device snapshot helpers for feedback.

use serde_json::{json, Value as Json};

use crate::settings::{WITCODE_BUILD_TIME, WITCODE_COMMIT, WITCODE_VERSION};

pub(crate) fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        "linux" => "linux",
        other => other,
    }
}

pub(crate) fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "arm" => "arm",
        other => other,
    }
}

pub(crate) fn node_os_type() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows_NT",
        "macos" => "Darwin",
        "linux" => "Linux",
        other => other,
    }
}

pub(crate) fn os_release() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "unknown".to_owned()
}

pub(crate) fn build_device_snapshot() -> Json {
    let release = os_release();
    json!({
        "appVersion": WITCODE_VERSION,
        "buildCommitId": WITCODE_COMMIT,
        "buildTime": WITCODE_BUILD_TIME,
        "osType": node_os_type(),
        "osPlatform": node_platform(),
        "osRelease": release.clone(),
        "osVersion": release,
        "osArch": node_arch(),
    })
}
