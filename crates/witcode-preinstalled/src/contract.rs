use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::PreinstalledError;
pub use crate::error::PreinstalledToolErrorCode;

pub const PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE: &str = "witcode-tool-resource.json";

/// Alias matching the shared contract type name `PreinstalledToolError`.
pub type PreinstalledToolError = PreinstalledToolErrorCode;
pub const WITCODE_PREINSTALLED_TOOLS_AVAILABLE_ENV: &str = "WITCODE_PREINSTALLED_TOOLS_AVAILABLE";

const MAX_TOOL_ID_LEN: usize = 80;
const MAX_RESOURCE_ID_LEN: usize = 160;
const MAX_VERSION_LEN: usize = 160;
const MAX_ENTRY_NAME_LEN: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreinstalledToolsRelease {
    Production,
    Preview,
    Development,
}

impl PreinstalledToolsRelease {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Preview => "preview",
            Self::Development => "development",
        }
    }
}

impl FromStr for PreinstalledToolsRelease {
    type Err = PreinstalledError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "production" => Ok(Self::Production),
            "preview" => Ok(Self::Preview),
            "development" => Ok(Self::Development),
            _ => Err(PreinstalledError::invalid_input("invalid release")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreinstalledToolPlatform {
    Darwin,
    Win32,
    Linux,
}

impl PreinstalledToolPlatform {
    pub fn current() -> Result<Self, PreinstalledError> {
        match std::env::consts::OS {
            "macos" => Ok(Self::Darwin),
            "windows" => Ok(Self::Win32),
            "linux" => Ok(Self::Linux),
            other => Err(PreinstalledError::unsupported(format!("os={other}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreinstalledToolArch {
    X64,
    Arm64,
}

impl PreinstalledToolArch {
    pub fn current() -> Result<Self, PreinstalledError> {
        match std::env::consts::ARCH {
            "x86_64" => Ok(Self::X64),
            "aarch64" => Ok(Self::Arm64),
            other => Err(PreinstalledError::unsupported(format!("arch={other}"))),
        }
    }
}

/// Mirrors resolvePreinstalledToolsRelease from the shared contract.
pub fn resolve_preinstalled_tools_release(
    runtime_env: &str,
    product_flavor: PreinstalledToolsRelease,
) -> PreinstalledToolsRelease {
    if runtime_env == "development" {
        PreinstalledToolsRelease::Development
    } else {
        product_flavor
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreinstalledToolStatus {
    NotInstalled,
    Preparing,
    Ready,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreinstalledToolPhase {
    Queued,
    Downloading,
    Verifying,
    Extracting,
    Checking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum PreinstalledToolEnv {
    Set { name: String, value: String },
    Default { name: String, value: String },
    Unset { name: String },
}

impl PreinstalledToolEnv {
    pub fn name(&self) -> &str {
        match self {
            Self::Set { name, .. } | Self::Default { name, .. } | Self::Unset { name } => name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolEntry {
    pub name: String,
    pub target: String,
    pub args: Vec<String>,
    pub env: Vec<PreinstalledToolEnv>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreinstalledToolRewriteMode {
    Text,
    Binary,
    BinaryDirPrefix,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolRewriteRule {
    pub path: String,
    pub placeholder: String,
    pub mode: PreinstalledToolRewriteMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolRuntimeCheck {
    pub entry: String,
    pub args: Vec<String>,
    pub expected_output: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolPlatformTarget {
    pub platform: PreinstalledToolPlatform,
    pub arch: PreinstalledToolArch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolArchive {
    pub format: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolResourceArchive {
    pub format: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolResource {
    pub tool_id: String,
    pub resource_id: String,
    pub version: String,
    pub platforms: Vec<PreinstalledToolPlatformTarget>,
    pub binary_arch: PreinstalledToolArch,
    pub installed_size_bytes: u64,
    pub required_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<Vec<PreinstalledToolRewriteRule>>,
    pub entries: Vec<PreinstalledToolEntry>,
    pub runtime_checks: Vec<PreinstalledToolRuntimeCheck>,
    pub archive: PreinstalledToolResourceArchive,
}

/// Unpublished artifact shape: same as resource, archive has no download path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolArtifact {
    pub tool_id: String,
    pub resource_id: String,
    pub version: String,
    pub platforms: Vec<PreinstalledToolPlatformTarget>,
    pub binary_arch: PreinstalledToolArch,
    pub installed_size_bytes: u64,
    pub required_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<Vec<PreinstalledToolRewriteRule>>,
    pub entries: Vec<PreinstalledToolEntry>,
    pub runtime_checks: Vec<PreinstalledToolRuntimeCheck>,
    pub archive: PreinstalledToolArchive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolManifest {
    pub tool_id: String,
    pub resource_id: String,
    pub version: String,
    pub platforms: Vec<PreinstalledToolPlatformTarget>,
    pub binary_arch: PreinstalledToolArch,
    pub installed_size_bytes: u64,
    pub required_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<Vec<PreinstalledToolRewriteRule>>,
    pub entries: Vec<PreinstalledToolEntry>,
    pub runtime_checks: Vec<PreinstalledToolRuntimeCheck>,
    pub archive: PreinstalledToolResourceArchive,
    pub download_urls: Vec<String>,
}

impl PreinstalledToolManifest {
    pub fn from_resource(resource: &PreinstalledToolResource, download_urls: Vec<String>) -> Self {
        Self {
            tool_id: resource.tool_id.clone(),
            resource_id: resource.resource_id.clone(),
            version: resource.version.clone(),
            platforms: resource.platforms.clone(),
            binary_arch: resource.binary_arch,
            installed_size_bytes: resource.installed_size_bytes,
            required_files: resource.required_files.clone(),
            rewrite: resource.rewrite.clone(),
            entries: resource.entries.clone(),
            runtime_checks: resource.runtime_checks.clone(),
            archive: resource.archive.clone(),
            download_urls,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolCatalogEntry {
    pub tool_id: String,
    pub display_name: String,
    pub resources: Vec<PreinstalledToolResource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolConfiguration {
    pub tool_id: String,
    pub display_name: String,
    pub manifest: Option<PreinstalledToolManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolArchiveIdentity {
    pub schema_version: u32,
    pub tool_id: String,
    pub resource_id: String,
    pub version: String,
    pub platforms: Vec<PreinstalledToolPlatformTarget>,
    pub binary_arch: PreinstalledToolArch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolInstallation {
    pub schema_version: u32,
    pub tool_id: String,
    pub resource_id: String,
    pub version: String,
    pub platform: PreinstalledToolPlatform,
    pub arch: PreinstalledToolArch,
    pub installation_dir: String,
    pub installed_size_bytes: u64,
    pub required_files: Vec<String>,
    pub entries: Vec<PreinstalledToolEntry>,
    pub installed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolTarget {
    pub resource_id: String,
    pub version: String,
    pub archive_size_bytes: u64,
    pub installed_size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolInstalledSummary {
    pub resource_id: String,
    pub version: String,
    pub installed_size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolState {
    pub agent_enabled: bool,
    pub entry_out_of_sync: bool,
    pub tool_id: String,
    pub display_name: String,
    pub status: PreinstalledToolStatus,
    pub target: Option<PreinstalledToolTarget>,
    pub installed: Option<PreinstalledToolInstalledSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<PreinstalledToolPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaded_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<PreinstalledToolErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletion_blocked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreinstalledToolsState {
    pub auto_install_enabled: bool,
    pub tools: Vec<PreinstalledToolState>,
}

impl PreinstalledToolsState {
    pub fn empty(auto_install_enabled: bool) -> Self {
        Self {
            auto_install_enabled,
            tools: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum PreinstalledToolsCommand {
    SetAutoInstall {
        enabled: bool,
    },
    SetAgentEnabled {
        #[serde(rename = "toolId")]
        tool_id: String,
        enabled: bool,
    },
    SyncEntries {
        #[serde(rename = "toolId")]
        tool_id: String,
    },
    Prepare {
        #[serde(rename = "toolId")]
        tool_id: String,
    },
    Cancel {
        #[serde(rename = "toolId")]
        tool_id: String,
    },
    Delete {
        #[serde(rename = "toolId")]
        tool_id: String,
    },
}

impl PreinstalledToolsCommand {
    pub fn command_type(&self) -> &'static str {
        match self {
            Self::SetAutoInstall { .. } => "set-auto-install",
            Self::SetAgentEnabled { .. } => "set-agent-enabled",
            Self::SyncEntries { .. } => "sync-entries",
            Self::Prepare { .. } => "prepare",
            Self::Cancel { .. } => "cancel",
            Self::Delete { .. } => "delete",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum MainToPreinstalledToolsMessage {
    Initialize {
        #[serde(rename = "dataRoot")]
        data_root: String,
        release: PreinstalledToolsRelease,
        #[serde(rename = "autoPrepare")]
        auto_prepare: bool,
        tools: Option<Vec<PreinstalledToolConfiguration>>,
        #[serde(rename = "windowsEntryShim", skip_serializing_if = "Option::is_none")]
        windows_entry_shim: Option<String>,
    },
    GetState {
        #[serde(rename = "requestId")]
        request_id: String,
    },
    Command {
        #[serde(rename = "requestId")]
        request_id: String,
        command: PreinstalledToolsCommand,
    },
    Dispose,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum PreinstalledToolsToMainMessage {
    CommandError {
        #[serde(rename = "requestId")]
        request_id: String,
    },
    Initialized,
    State {
        #[serde(rename = "requestId", skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        state: PreinstalledToolsState,
    },
    Log {
        level: LogLevel,
        message: String,
    },
}

pub fn is_valid_tool_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_TOOL_ID_LEN
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

pub fn is_valid_resource_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_RESOURCE_ID_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b'-'))
}

pub fn is_valid_version(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_VERSION_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b'+' | b'-'))
}

pub fn is_valid_entry_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_ENTRY_NAME_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b'-'))
}

pub fn is_valid_env_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || *first == b'_')
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

pub fn is_valid_relative_path(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('\0')
        && !value.contains('\\')
        && !value.contains(':')
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

pub fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .as_bytes()
            .iter()
            .all(|byte| matches!(*byte, b'a'..=b'f' | b'0'..=b'9'))
}

pub fn is_valid_absolute_path(value: &str) -> bool {
    if value.is_empty() || value.contains('\0') {
        return false;
    }
    if value.starts_with('/') {
        return true;
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    if let Some(rest) = value.strip_prefix(r"\\") {
        let mut parts = rest.split('\\');
        if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
            return !server.is_empty() && !share.is_empty();
        }
    }
    false
}

pub fn is_valid_download_url(value: &str) -> bool {
    if value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return false;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        match bracketed.split_once(']') {
            Some((host, _)) => host,
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or("")
    };
    !host.is_empty()
}

fn invalid_manifest(detail: impl Into<String>) -> PreinstalledError {
    PreinstalledError::invalid_manifest(detail)
}

fn validate_entries(
    required_files: &[String],
    entries: &[PreinstalledToolEntry],
    runtime_checks: &[PreinstalledToolRuntimeCheck],
) -> Result<(), PreinstalledError> {
    let mut names: HashSet<String> = HashSet::new();
    for entry in entries {
        if !is_valid_entry_name(&entry.name) {
            return Err(invalid_manifest("无效的入口名"));
        }
        let lowered = entry.name.to_ascii_lowercase();
        if !names.insert(lowered) {
            return Err(invalid_manifest("入口名重复"));
        }
        if !is_valid_relative_path(&entry.target) {
            return Err(invalid_manifest("入口目标必须是归档内的安全相对路径"));
        }
        if !required_files.contains(&entry.target) {
            return Err(invalid_manifest("必需文件必须包含全部入口目标"));
        }
        if entry.args.iter().any(|arg| arg.contains('\0')) {
            return Err(invalid_manifest("入口参数不得包含 NUL"));
        }
        for env in &entry.env {
            if !is_valid_env_name(env.name()) {
                return Err(invalid_manifest("无效的环境变量名"));
            }
            match env {
                PreinstalledToolEnv::Set { value, .. }
                | PreinstalledToolEnv::Default { value, .. } => {
                    if value.contains('\0') {
                        return Err(invalid_manifest("环境变量值不得包含 NUL"));
                    }
                }
                PreinstalledToolEnv::Unset { .. } => {}
            }
        }
    }
    for check in runtime_checks {
        if !entries.iter().any(|entry| entry.name == check.entry) {
            return Err(invalid_manifest("运行检查必须引用本资源入口"));
        }
        if check.expected_output.is_empty() {
            return Err(invalid_manifest("运行检查期望输出不得为空"));
        }
        if check.timeout_ms == 0 {
            return Err(invalid_manifest("运行检查超时必须为正数"));
        }
        if check.args.iter().any(|arg| arg.contains('\0')) {
            return Err(invalid_manifest("运行检查参数不得包含 NUL"));
        }
    }
    Ok(())
}

struct ResourceFieldsRef<'a> {
    tool_id: &'a str,
    resource_id: &'a str,
    version: &'a str,
    platforms: &'a [PreinstalledToolPlatformTarget],
    binary_arch: PreinstalledToolArch,
    installed_size_bytes: u64,
    required_files: &'a [String],
    rewrite: Option<&'a [PreinstalledToolRewriteRule]>,
    entries: &'a [PreinstalledToolEntry],
    runtime_checks: &'a [PreinstalledToolRuntimeCheck],
    archive_format: &'a str,
    archive_size_bytes: u64,
    archive_sha256: &'a str,
    archive_path: Option<&'a str>,
    download_urls: Option<&'a [String]>,
}

fn validate_resource_fields(fields: &ResourceFieldsRef<'_>) -> Result<(), PreinstalledError> {
    let _ = fields.binary_arch;
    if !is_valid_tool_id(fields.tool_id) {
        return Err(invalid_manifest("无效的 toolId"));
    }
    if !is_valid_resource_id(fields.resource_id) {
        return Err(invalid_manifest("无效的 resourceId"));
    }
    if !is_valid_version(fields.version) {
        return Err(invalid_manifest("无效的 version"));
    }
    if fields.platforms.is_empty() {
        return Err(invalid_manifest("资源至少需要一个平台"));
    }
    if fields.installed_size_bytes == 0 {
        return Err(invalid_manifest("installedSizeBytes 必须为正数"));
    }
    if fields.required_files.is_empty() {
        return Err(invalid_manifest("requiredFiles 不能为空"));
    }
    for file in fields.required_files {
        if !is_valid_relative_path(file) {
            return Err(invalid_manifest("requiredFiles 必须是归档内的安全相对路径"));
        }
    }
    if fields.entries.is_empty() {
        return Err(invalid_manifest("entries 不能为空"));
    }
    if fields.runtime_checks.is_empty() {
        return Err(invalid_manifest("runtimeChecks 不能为空"));
    }
    let has_windows = fields
        .platforms
        .iter()
        .any(|target| target.platform == PreinstalledToolPlatform::Win32);
    if let Some(rules) = fields.rewrite {
        for rule in rules {
            if !is_valid_relative_path(&rule.path) {
                return Err(invalid_manifest("rewrite.path 必须是归档内的安全相对路径"));
            }
            if rule.placeholder.is_empty() || rule.placeholder.contains('\0') {
                return Err(invalid_manifest("rewrite.placeholder 非法"));
            }
            if has_windows && rule.mode == PreinstalledToolRewriteMode::BinaryDirPrefix {
                return Err(invalid_manifest("Windows 资源不能声明 binary-dir-prefix"));
            }
        }
    }
    validate_entries(fields.required_files, fields.entries, fields.runtime_checks)?;
    if fields.archive_format != "tar.gz" {
        return Err(invalid_manifest("archive.format 必须为 tar.gz"));
    }
    if fields.archive_size_bytes == 0 {
        return Err(invalid_manifest("archive.sizeBytes 必须为正数"));
    }
    if !is_valid_sha256(fields.archive_sha256) {
        return Err(invalid_manifest("archive.sha256 必须是 64 位小写十六进制"));
    }
    if let Some(path) = fields.archive_path {
        if !is_valid_relative_path(path) {
            return Err(invalid_manifest("archive.path 必须是安全相对路径"));
        }
    }
    if let Some(urls) = fields.download_urls {
        if urls.is_empty() {
            return Err(invalid_manifest("downloadUrls 不能为空"));
        }
        for url in urls {
            if !is_valid_download_url(url) {
                return Err(invalid_manifest("downloadUrls 只允许 http/https 地址"));
            }
        }
    }
    Ok(())
}

pub fn validate_resource(resource: &PreinstalledToolResource) -> Result<(), PreinstalledError> {
    validate_resource_fields(&ResourceFieldsRef {
        tool_id: &resource.tool_id,
        resource_id: &resource.resource_id,
        version: &resource.version,
        platforms: &resource.platforms,
        binary_arch: resource.binary_arch,
        installed_size_bytes: resource.installed_size_bytes,
        required_files: &resource.required_files,
        rewrite: resource.rewrite.as_deref(),
        entries: &resource.entries,
        runtime_checks: &resource.runtime_checks,
        archive_format: &resource.archive.format,
        archive_size_bytes: resource.archive.size_bytes,
        archive_sha256: &resource.archive.sha256,
        archive_path: Some(&resource.archive.path),
        download_urls: None,
    })
}

pub fn validate_manifest(manifest: &PreinstalledToolManifest) -> Result<(), PreinstalledError> {
    validate_resource_fields(&ResourceFieldsRef {
        tool_id: &manifest.tool_id,
        resource_id: &manifest.resource_id,
        version: &manifest.version,
        platforms: &manifest.platforms,
        binary_arch: manifest.binary_arch,
        installed_size_bytes: manifest.installed_size_bytes,
        required_files: &manifest.required_files,
        rewrite: manifest.rewrite.as_deref(),
        entries: &manifest.entries,
        runtime_checks: &manifest.runtime_checks,
        archive_format: &manifest.archive.format,
        archive_size_bytes: manifest.archive.size_bytes,
        archive_sha256: &manifest.archive.sha256,
        archive_path: Some(&manifest.archive.path),
        download_urls: Some(&manifest.download_urls),
    })
}

pub fn validate_catalog(catalog: &[PreinstalledToolCatalogEntry]) -> Result<(), PreinstalledError> {
    let mut tool_ids: HashSet<&str> = HashSet::new();
    let mut entry_owners: HashMap<String, &str> = HashMap::new();
    for tool in catalog {
        if !is_valid_tool_id(&tool.tool_id) {
            return Err(invalid_manifest("无效的 toolId"));
        }
        if tool.display_name.is_empty() {
            return Err(invalid_manifest("displayName 不能为空"));
        }
        if !tool_ids.insert(tool.tool_id.as_str()) {
            return Err(invalid_manifest("工具身份重复"));
        }
        let mut platform_targets: HashSet<(PreinstalledToolPlatform, PreinstalledToolArch)> =
            HashSet::new();
        if tool.resources.is_empty() {
            return Err(invalid_manifest("工具至少需要一个资源"));
        }
        for resource in &tool.resources {
            if resource.tool_id != tool.tool_id {
                return Err(invalid_manifest("资源必须属于当前工具"));
            }
            validate_resource(resource)?;
            for target in &resource.platforms {
                if !platform_targets.insert((target.platform, target.arch)) {
                    return Err(invalid_manifest("同一平台只能有一个资源"));
                }
            }
            for entry in &resource.entries {
                let name = entry.name.to_ascii_lowercase();
                match entry_owners.get(&name) {
                    Some(owner) if *owner != tool.tool_id.as_str() => {
                        return Err(invalid_manifest("不同工具不能共用入口名"));
                    }
                    _ => {
                        entry_owners.insert(name, tool.tool_id.as_str());
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn validate_configuration(
    config: &PreinstalledToolConfiguration,
) -> Result<(), PreinstalledError> {
    if !is_valid_tool_id(&config.tool_id) {
        return Err(invalid_manifest("无效的 toolId"));
    }
    if config.display_name.is_empty() {
        return Err(invalid_manifest("displayName 不能为空"));
    }
    if let Some(manifest) = &config.manifest {
        if manifest.tool_id != config.tool_id {
            return Err(invalid_manifest("资源必须属于当前工具"));
        }
        validate_manifest(manifest)?;
    }
    Ok(())
}

pub fn validate_configurations(
    configurations: &[PreinstalledToolConfiguration],
    platform: PreinstalledToolPlatform,
    arch: PreinstalledToolArch,
) -> Result<(), PreinstalledError> {
    let mut tool_ids: HashSet<&str> = HashSet::new();
    let mut entry_owners: HashMap<String, &str> = HashMap::new();
    for config in configurations {
        validate_configuration(config)?;
        if !tool_ids.insert(config.tool_id.as_str()) {
            return Err(invalid_manifest("工具身份重复"));
        }
        if let Some(manifest) = &config.manifest {
            if !manifest
                .platforms
                .iter()
                .any(|target| target.platform == platform && target.arch == arch)
            {
                return Err(invalid_manifest("资源不支持当前平台"));
            }
            for entry in &manifest.entries {
                let name = entry.name.to_ascii_lowercase();
                match entry_owners.get(&name) {
                    Some(owner) if *owner != config.tool_id.as_str() => {
                        return Err(invalid_manifest("不同工具不能共用入口名"));
                    }
                    _ => {
                        entry_owners.insert(name, config.tool_id.as_str());
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn validate_installation(
    record: &PreinstalledToolInstallation,
) -> Result<(), PreinstalledError> {
    if record.schema_version != 1 {
        return Err(PreinstalledError::storage(
            "unsupported installation schema",
        ));
    }
    if !is_valid_tool_id(&record.tool_id) {
        return Err(PreinstalledError::storage("invalid installation tool id"));
    }
    if !is_valid_resource_id(&record.resource_id) {
        return Err(PreinstalledError::storage(
            "invalid installation resource id",
        ));
    }
    if !is_valid_version(&record.version) {
        return Err(PreinstalledError::storage("invalid installation version"));
    }
    if !is_valid_absolute_path(&record.installation_dir) {
        return Err(PreinstalledError::storage("invalid installation dir"));
    }
    if record.installed_size_bytes == 0 {
        return Err(PreinstalledError::storage("invalid installed size"));
    }
    if record.required_files.is_empty()
        || !record
            .required_files
            .iter()
            .all(|file| is_valid_relative_path(file))
    {
        return Err(PreinstalledError::storage("invalid required files"));
    }
    if record.entries.is_empty() {
        return Err(PreinstalledError::storage("invalid entries"));
    }
    validate_entries(&record.required_files, &record.entries, &[])
        .map_err(|_| PreinstalledError::storage("invalid entries"))?;
    if record.installed_at.is_empty()
        || record.installed_at.len() > 64
        || record.installed_at.chars().any(char::is_control)
        || !record.installed_at.contains('T')
    {
        return Err(PreinstalledError::storage("invalid installedAt"));
    }
    Ok(())
}
