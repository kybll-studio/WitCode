use std::fmt;
use std::io;
use std::path::Path;

use serde::ser::{SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Contract `preinstalledToolErrorSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreinstalledToolErrorCode {
    Network,
    Interrupted,
    DiskSpace,
    Checksum,
    Extract,
    Runtime,
    Unsupported,
}

impl PreinstalledToolErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Interrupted => "interrupted",
            Self::DiskSpace => "disk-space",
            Self::Checksum => "checksum",
            Self::Extract => "extract",
            Self::Runtime => "runtime",
            Self::Unsupported => "unsupported",
        }
    }

    /// Chinese user-facing reason matching the existing UI locale copy
    /// (`preinstalledTools.error.*`).
    pub const fn message(self) -> &'static str {
        match self {
            Self::Network => "无法连接下载服务器。请检查网络或代理设置。",
            Self::Interrupted => "下载中断，请重试。",
            Self::DiskSpace => "磁盘空间不足。",
            Self::Checksum => "下载的文件已损坏，请重试。",
            Self::Extract => "解压失败，请重试。",
            Self::Runtime => "工具无法在这台电脑上运行。",
            Self::Unsupported => "暂不支持当前系统。",
        }
    }
}

impl fmt::Display for PreinstalledToolErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Internal error classification. Every variant maps onto one of the seven contract error
/// codes so a failure can always be projected into `PreinstalledToolState.error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreinstalledErrorKind {
    Network,
    Interrupted,
    DiskSpace,
    Checksum,
    Extract,
    Runtime,
    Unsupported,
    InvalidInput,
    InvalidManifest,
    Busy,
    Storage,
}

impl PreinstalledErrorKind {
    pub const fn code(self) -> PreinstalledToolErrorCode {
        match self {
            Self::Network => PreinstalledToolErrorCode::Network,
            Self::Interrupted => PreinstalledToolErrorCode::Interrupted,
            Self::DiskSpace => PreinstalledToolErrorCode::DiskSpace,
            Self::Checksum => PreinstalledToolErrorCode::Checksum,
            Self::Extract => PreinstalledToolErrorCode::Extract,
            Self::Runtime => PreinstalledToolErrorCode::Runtime,
            Self::Unsupported => PreinstalledToolErrorCode::Unsupported,
            // Command/lifecycle failures are not persisted into tool state; map them onto the
            // closest closed contract code for diagnostics.
            Self::InvalidInput | Self::InvalidManifest | Self::Busy | Self::Storage => {
                PreinstalledToolErrorCode::Runtime
            }
        }
    }

    pub const fn debug_name(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Interrupted => "interrupted",
            Self::DiskSpace => "disk-space",
            Self::Checksum => "checksum",
            Self::Extract => "extract",
            Self::Runtime => "runtime",
            Self::Unsupported => "unsupported",
            Self::InvalidInput => "invalid-input",
            Self::InvalidManifest => "invalid-manifest",
            Self::Busy => "busy",
            Self::Storage => "storage",
        }
    }
}

/// Coarse stage used to classify an `std::io::Error` without ever formatting a local path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoStage {
    Download,
    Extract,
    Runtime,
    Storage,
}

const MAX_DETAIL_CHARS: usize = 200;

fn sanitize_detail(raw: &str) -> String {
    let mut sanitized: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_DETAIL_CHARS)
        .collect();
    if raw.chars().count() > MAX_DETAIL_CHARS {
        sanitized.push('…');
    }
    sanitized
}

/// Returns true when the OS reports that the target disk is full (ENOSPC on Unix,
/// ERROR_DISK_FULL / ERROR_HANDLE_DISK_FULL on Windows).
pub fn is_disk_full_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    matches!(error.raw_os_error(), Some(28) | Some(112) | Some(39))
}

/// Redacts a local filesystem path for logs: only the final component is kept.
pub fn redact_path(path: &Path) -> String {
    match path.file_name() {
        Some(name) => format!("…/{}", sanitize_detail(&name.to_string_lossy())),
        None => "…".to_owned(),
    }
}

/// Installer error.
///
/// `message` is always one of the bounded Chinese user-facing reasons; `detail` is optional
/// diagnostic context that never contains local absolute paths or download URLs. Serializing the
/// error yields the contract payload `{ "code": "<contract code>", "message": "<reason>" }`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct PreinstalledError {
    kind: PreinstalledErrorKind,
    message: String,
    detail: Option<String>,
}

impl PreinstalledError {
    pub fn new(
        kind: PreinstalledErrorKind,
        message: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        let detail = sanitize_detail(&detail.into());
        Self {
            kind,
            message: message.into(),
            detail: if detail.is_empty() {
                None
            } else {
                Some(detail)
            },
        }
    }

    fn contract(kind: PreinstalledErrorKind, detail: impl Into<String>) -> Self {
        let message = kind.code().message().to_owned();
        Self::new(kind, message, detail)
    }

    pub fn network(detail: impl Into<String>) -> Self {
        Self::contract(PreinstalledErrorKind::Network, detail)
    }

    pub fn interrupted() -> Self {
        Self::contract(PreinstalledErrorKind::Interrupted, "")
    }

    pub fn disk_space(detail: impl Into<String>) -> Self {
        Self::contract(PreinstalledErrorKind::DiskSpace, detail)
    }

    pub fn checksum(detail: impl Into<String>) -> Self {
        Self::contract(PreinstalledErrorKind::Checksum, detail)
    }

    pub fn extract(detail: impl Into<String>) -> Self {
        Self::contract(PreinstalledErrorKind::Extract, detail)
    }

    pub fn runtime(detail: impl Into<String>) -> Self {
        Self::contract(PreinstalledErrorKind::Runtime, detail)
    }

    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self::contract(PreinstalledErrorKind::Unsupported, detail)
    }

    pub fn invalid_input(detail: impl Into<String>) -> Self {
        Self::new(
            PreinstalledErrorKind::InvalidInput,
            "预装工具命令无效或参数不受支持。",
            detail,
        )
    }

    pub fn invalid_manifest(detail: impl Into<String>) -> Self {
        Self::new(
            PreinstalledErrorKind::InvalidManifest,
            "预装工具清单无效。",
            detail,
        )
    }

    pub fn busy(detail: impl Into<String>) -> Self {
        Self::new(
            PreinstalledErrorKind::Busy,
            "预装工具正忙，请稍后再试。",
            detail,
        )
    }

    pub fn storage(detail: impl Into<String>) -> Self {
        Self::new(
            PreinstalledErrorKind::Storage,
            "预装工具状态保存失败。",
            detail,
        )
    }

    /// Maps an I/O error without embedding any filesystem path.
    pub fn from_io(stage: IoStage, error: &io::Error) -> Self {
        if is_disk_full_error(error) {
            return Self::disk_space(format!("stage={}", stage_name(stage)));
        }
        let detail = format!("stage={} io={:?}", stage_name(stage), error.kind());
        match stage {
            IoStage::Download => Self::network(detail),
            IoStage::Extract => Self::extract(detail),
            IoStage::Runtime => Self::runtime(detail),
            IoStage::Storage => Self::storage(detail),
        }
    }

    pub const fn kind(&self) -> PreinstalledErrorKind {
        self.kind
    }

    pub const fn code(&self) -> PreinstalledToolErrorCode {
        self.kind.code()
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}

const fn stage_name(stage: IoStage) -> &'static str {
    match stage {
        IoStage::Download => "download",
        IoStage::Extract => "extract",
        IoStage::Runtime => "runtime",
        IoStage::Storage => "storage",
    }
}

impl Serialize for PreinstalledError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("PreinstalledError", 2)?;
        state.serialize_field("code", self.code().as_str())?;
        state.serialize_field("message", &self.message)?;
        state.end()
    }
}
