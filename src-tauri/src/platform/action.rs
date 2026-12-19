//! Pure parsing/dispatch layer for `witcode_platform_call`.
//!
//! Arguments are validated here without touching Tauri or the OS so dispatch matching,
//! argument shapes and error messages stay unit-testable.

use serde_json::{Map, Value};

use crate::platform::associations::{parse_file_application_target, FileApplicationTarget};
use crate::platform::cua::{parse_onboarding_args, CuaPermissionOnboardingOptions};
use crate::platform::deeplink::{parse_oauth_state_registration, OAuthStateRegistration};
use crate::platform::editors::{parse_open_in_editor_request, OpenInEditorRequest};
use crate::platform::files::{
    parse_save_file_request, parse_temp_text_attachment, parse_workflow_artifact_request,
    SaveFileRequest, TempTextAttachmentRequest, WorkflowArtifactRequest,
};
use crate::platform::icons::{parse_application_icon_request, ApplicationIconLocator};
use crate::platform::mcp::{
    parse_load_request, parse_migrate_request, parse_save_request, LoadMcpRequest, SaveMcpRequest,
};
use crate::platform::microphone::MicrophoneSettingsTarget;
use crate::platform::not_implemented_error;
use crate::platform::notify::{
    parse_extension_notification, parse_task_notification, ExtensionNotificationPayload,
    TaskNotificationPayload,
};
use crate::platform::open::validate_external_url;
use crate::platform::preinstalled::{parse_command, PreinstalledToolsCommand};
use crate::platform::settings::{
    validate_arms_custom_event_payload, validate_local_ttft_batch,
    validate_renderer_action_trace_batch, validate_renderer_heap_sample,
    validate_telemetry_event_payload,
};
use crate::platform::system::is_supported_locale;
use crate::platform::util;
use crate::platform::web_remote_control::{
    parse_auth_state_change, parse_start_context, WebRemoteAuthStateChange,
};
use witcode_web_remote::StartContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleBarTheme {
    Light,
    Dark,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopCommand {
    NewTask,
    OpenWorkspace,
    CloseActiveContext,
    CloseWindow,
    MinimizeWindow,
    ToggleMaximizeWindow,
    ToggleFullScreen,
    ResetWindowSize,
    ResetZoom,
    ZoomIn,
    ZoomOut,
    OpenFeedback,
    OpenCommunity,
    ShowAbout,
    OpenChangelog,
    CheckForUpdates,
    ExportLogs,
    ToggleDevTools,
    ToggleWitCodeStdioTapDevProxy,
    SetWitCodeEndpointProduction,
    SetWitCodeEndpointTest,
    SetWitCodeEndpointCustom,
    ResetWitCodeEndpoint,
    ClearAllData,
    RelaunchApp,
    GetCuaOsSupport,
    ClearCodingPlanWebviewStorage,
    OpenResourceManager,
}

/// Outcome of `syncActiveTaskSession(sessionId)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveTaskSessionUpdate {
    Set(String),
    Clear,
    /// Session ids longer than 255 characters are ignored, keeping the previous value.
    Ignore,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlatformAction {
    SelectDirectory,
    SelectDirectories,
    SelectFile,
    SelectFiles,
    OpenExternal {
        url: String,
    },
    OpenInFileManager {
        path: String,
    },
    OpenExternalFile {
        path: String,
    },
    OpenFeedback,
    OpenCommunity,
    CanOpenCommunity {
        locale: String,
    },
    GetSystemLanguageTag,
    GetSystemLocale,
    GetComputerUsername,
    GetDeviceId,
    GetPathForFile,
    SetTitleBarTheme {
        theme: TitleBarTheme,
    },
    SetApplicationLocale {
        locale: String,
    },
    GetDesktopWindowChromeState,
    GetDesktopZoomLevel,
    GetWindowControlsOverlayMetrics,
    ExecuteDesktopCommand {
        command: DesktopCommand,
        payload: Option<String>,
    },
    ShowTaskNotification {
        payload: TaskNotificationPayload,
    },
    SyncWindowUnreadCount {
        count: i64,
    },
    GetCloseToTrayCapability,
    GetUpdateState,
    GetAutoUpdatePreferences,
    SetAutoDownloadAndInstallUpdates {
        enabled: bool,
    },
    SkipUpdateVersion {
        version: String,
    },
    AcknowledgePostUpdateReleaseNotes {
        version: String,
    },
    DownloadUpdate,
    CancelUpdateDownload,
    QuitAndInstallUpdate,
    RegisterOAuthState {
        registration: OAuthStateRegistration,
    },
    NotifyRendererReady,
    CreateTempTextAttachment {
        request: TempTextAttachmentRequest,
    },
    MaterializeWorkflowArtifactFile {
        request: WorkflowArtifactRequest,
    },
    SaveFile {
        request: SaveFileRequest,
    },
    CreateLocalMediaPreviewUrl {
        path: String,
    },
    ExportLogs,
    GetChromeExtensionBridgeStatus,
    ListSSHConfigAliases,
    IsDockerAvailable,
    ListDockerContainers,
    ListWSLDistros,
    GetWitCodeStdioTapDevState,
    GetInstalledEditors {
        file_path: Option<String>,
    },
    OpenInEditor {
        request: OpenInEditorRequest,
    },
    LoadMcpFromUserDirectory {
        request: LoadMcpRequest,
    },
    SaveMcpToUserDirectory {
        request: SaveMcpRequest,
    },
    MigrateLegacyCommonMcp {
        legacy_storage_dir: Option<String>,
    },
    SetReplyLanguage {
        language: String,
    },
    SyncAppSettings {
        patch: Map<String, Value>,
    },
    SyncTelemetryContext {
        context: Value,
    },
    SyncWindowTabs {
        paths: Vec<String>,
    },
    SyncActiveTaskSession {
        update: ActiveTaskSessionUpdate,
    },
    ActivateOrSetWorkspace {
        path: String,
    },
    SetShortcutRecordingActive {
        active: bool,
    },
    GetDesktopSessionActivity,
    ReportTelemetryEvent {
        payload: Value,
    },
    ReportArmsCustomEvent {
        payload: Value,
    },
    GetRendererActionTraceConfig,
    ReportRendererActionTraceBatch {
        batch: Value,
    },
    ReportLocalTtftBatch {
        batch: Value,
    },
    ReportRendererHeapSample {
        sample: Value,
    },
    ShowExtensionNotification {
        payload: ExtensionNotificationPayload,
    },
    UpdateDataBaseDir {
        data_base_dir: Option<String>,
    },
    GetWebRemoteControlStatus,
    /// G8 R2 remote session methods.
    ConnectRemote {
        target: Value,
        request_id: Option<String>,
        context: Option<Value>,
    },
    CancelPendingRemoteConnection {
        request_id: Option<String>,
    },
    BindRemoteWorkspaceSessionContext {
        context: Value,
    },
    DisposeRemoteSession {
        session_id: String,
    },
    RequestSourceSettingsAttachment {
        source_server_id: String,
    },
    /// R0 Web remote control methods.
    StartWebRemoteControl {
        context: StartContext,
    },
    StopWebRemoteControl,
    NotifyWebRemoteControlAuthStateChanged {
        change: WebRemoteAuthStateChange,
    },
    SyncWebRemoteControlWorkspaces {
        workspaces: Value,
    },
    /// G9 desktop capabilities.
    PrintPageToPdf,
    OpenUpdateStatusWindow,
    MicrophoneEnsureAccess,
    MicrophoneResetAccess,
    MicrophoneOpenSettings {
        target: MicrophoneSettingsTarget,
    },
    GetPreinstalledToolsState,
    ExecutePreinstalledToolsCommand {
        command: PreinstalledToolsCommand,
    },
    OpenCuaPermissionOnboarding {
        options: Option<CuaPermissionOnboardingOptions>,
    },
    CancelCuaPermissionOnboarding {
        operation_id: String,
    },
    PrepareCuaHelperPermissionDrag,
    StartCuaHelperPermissionDrag,
    IsLocalDevelopmentRuntime,
    GetFileApplications {
        target: FileApplicationTarget,
    },
    OpenFileWithApplication {
        application_id: String,
        target: FileApplicationTarget,
    },
    GetApplicationIcon {
        locators: Vec<ApplicationIconLocator>,
    },
    CaptureWindowScreenshot,
    /// Resource manager window + sampling/storage actions.
    GetResourceUsageSnapshot,
    SetResourceUsageSamplingActive {
        active: bool,
    },
    GetNetworkCaptureSnapshot,
    ClearNetworkCapture,
    OpenResourceManager,
    StorageStartScan,
    StorageCancelScan {
        job_id: String,
    },
    StorageGetSnapshot,
    StorageClean {
        root_id: String,
        category_id: String,
    },
    StorageRevealPath {
        path: String,
    },
    /// G8 embedded browser (B1 core set); parsed by `platform::browser::action`.
    Browser(crate::platform::browser::BrowserAction),
}

pub fn parse_call_args(args: Option<Value>) -> Result<Vec<Value>, String> {
    match args {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err("invalid platform method arguments: expected array".to_owned()),
    }
}

pub fn parse_subscription_args(args: Option<Value>) -> Result<Vec<Value>, String> {
    match args {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err("invalid platform subscription arguments: expected array".to_owned()),
    }
}

fn required_string(
    args: &[Value],
    method: &str,
    index: usize,
    name: &str,
) -> Result<String, String> {
    match args.get(index) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be a string"
        )),
        None => Err(format!("invalid arguments for {method}: missing {name}")),
    }
}

fn parse_open_external_arg(args: &[Value]) -> Result<String, String> {
    match args.first() {
        Some(Value::String(url)) => Ok(url.clone()),
        Some(Value::Object(object)) => match object.get("url") {
            Some(Value::String(url)) => Ok(url.clone()),
            Some(_) => Err("invalid arguments for openExternal: url must be a string".to_owned()),
            None => Err("invalid arguments for openExternal: missing url".to_owned()),
        },
        Some(_) => Err("invalid arguments for openExternal: url must be a string".to_owned()),
        None => Err("invalid arguments for openExternal: missing url".to_owned()),
    }
}

fn parse_non_negative_integer(args: &[Value], method: &str, name: &str) -> Result<i64, String> {
    let invalid =
        || format!("invalid arguments for {method}: {name} must be a non-negative integer");
    match args.first() {
        Some(Value::Number(number)) => {
            if let Some(value) = number.as_i64() {
                if value >= 0 {
                    Ok(value)
                } else {
                    Err(invalid())
                }
            } else if let Some(value) = number.as_f64() {
                if value.is_finite()
                    && value >= 0.0
                    && value.fract() == 0.0
                    && value <= i64::MAX as f64
                {
                    Ok(value as i64)
                } else {
                    Err(invalid())
                }
            } else {
                Err(invalid())
            }
        }
        Some(Value::Null) | None => Err(format!("invalid arguments for {method}: missing {name}")),
        Some(_) => Err(invalid()),
    }
}

fn required_value(args: &[Value], method: &str, name: &str) -> Result<Value, String> {
    args.first()
        .cloned()
        .ok_or_else(|| format!("invalid arguments for {method}: missing {name}"))
}

fn optional_string_arg(
    args: &[Value],
    method: &str,
    index: usize,
    name: &str,
) -> Result<Option<String>, String> {
    match args.get(index) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be a string"
        )),
    }
}

fn optional_object_arg(
    args: &[Value],
    method: &str,
    index: usize,
    name: &str,
) -> Result<Option<Value>, String> {
    match args.get(index) {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => Ok(Some(value.clone())),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be an object"
        )),
    }
}

fn parse_active_task_session_update(args: &[Value]) -> ActiveTaskSessionUpdate {
    match args.first() {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                ActiveTaskSessionUpdate::Clear
            } else if trimmed.chars().count() > 255 {
                ActiveTaskSessionUpdate::Ignore
            } else {
                ActiveTaskSessionUpdate::Set(trimmed.to_owned())
            }
        }
        _ => ActiveTaskSessionUpdate::Clear,
    }
}

fn parse_desktop_command(raw: &str) -> Result<DesktopCommand, String> {
    if raw.is_empty() {
        return Err(
            "invalid arguments for executeDesktopCommand: command must not be empty".to_owned(),
        );
    }
    let command = match raw {
        "newTask" => DesktopCommand::NewTask,
        "openWorkspace" => DesktopCommand::OpenWorkspace,
        "closeActiveContext" => DesktopCommand::CloseActiveContext,
        "closeWindow" => DesktopCommand::CloseWindow,
        "minimizeWindow" => DesktopCommand::MinimizeWindow,
        "toggleMaximizeWindow" => DesktopCommand::ToggleMaximizeWindow,
        "toggleFullScreen" => DesktopCommand::ToggleFullScreen,
        "resetWindowSize" => DesktopCommand::ResetWindowSize,
        "resetZoom" => DesktopCommand::ResetZoom,
        "zoomIn" => DesktopCommand::ZoomIn,
        "zoomOut" => DesktopCommand::ZoomOut,
        "openFeedback" => DesktopCommand::OpenFeedback,
        "openCommunity" => DesktopCommand::OpenCommunity,
        "showAbout" => DesktopCommand::ShowAbout,
        "openChangelog" => DesktopCommand::OpenChangelog,
        "checkForUpdates" => DesktopCommand::CheckForUpdates,
        "exportLogs" => DesktopCommand::ExportLogs,
        "toggleDevTools" => DesktopCommand::ToggleDevTools,
        "toggleWitCodeStdioTapDevProxy" => DesktopCommand::ToggleWitCodeStdioTapDevProxy,
        "setWitCodeEndpointProduction" => DesktopCommand::SetWitCodeEndpointProduction,
        "setWitCodeEndpointTest" => DesktopCommand::SetWitCodeEndpointTest,
        "setWitCodeEndpointCustom" => DesktopCommand::SetWitCodeEndpointCustom,
        "resetWitCodeEndpoint" => DesktopCommand::ResetWitCodeEndpoint,
        "clearAllData" => DesktopCommand::ClearAllData,
        "relaunchApp" | "restartAfterCrash" => DesktopCommand::RelaunchApp,
        "getCuaOsSupport" => DesktopCommand::GetCuaOsSupport,
        "clearCodingPlanWebviewStorage" => DesktopCommand::ClearCodingPlanWebviewStorage,
        "openResourceManager" => DesktopCommand::OpenResourceManager,
        other => {
            return Err(not_implemented_error(&format!(
                "executeDesktopCommand:{other}"
            )));
        }
    };
    Ok(command)
}

pub fn parse_action(method: &str, args: Option<Value>) -> Result<PlatformAction, String> {
    let args = parse_call_args(args)?;
    match method {
        "selectDirectory" => Ok(PlatformAction::SelectDirectory),
        "selectDirectories" => Ok(PlatformAction::SelectDirectories),
        "selectFile" => Ok(PlatformAction::SelectFile),
        "selectFiles" => Ok(PlatformAction::SelectFiles),
        "openExternal" => {
            let raw = parse_open_external_arg(&args)?;
            let url = validate_external_url(&raw)?;
            Ok(PlatformAction::OpenExternal { url })
        }
        "openInFileManager" => Ok(PlatformAction::OpenInFileManager {
            path: required_string(&args, method, 0, "path")?,
        }),
        "openExternalFile" => Ok(PlatformAction::OpenExternalFile {
            path: required_string(&args, method, 0, "path")?,
        }),
        "openFeedback" => Ok(PlatformAction::OpenFeedback),
        "openCommunity" => Ok(PlatformAction::OpenCommunity),
        "canOpenCommunity" => Ok(PlatformAction::CanOpenCommunity {
            locale: required_string(&args, method, 0, "locale")?,
        }),
        "getSystemLanguageTag" => Ok(PlatformAction::GetSystemLanguageTag),
        "getSystemLocale" => Ok(PlatformAction::GetSystemLocale),
        "getComputerUsername" => Ok(PlatformAction::GetComputerUsername),
        "getDeviceId" => Ok(PlatformAction::GetDeviceId),
        "getPathForFile" => Ok(PlatformAction::GetPathForFile),
        "setTitleBarTheme" => {
            let raw = required_string(&args, method, 0, "theme")?;
            let theme = match raw.as_str() {
                "light" => TitleBarTheme::Light,
                "dark" => TitleBarTheme::Dark,
                "system" => TitleBarTheme::System,
                _ => {
                    return Err(
                        "invalid arguments for setTitleBarTheme: expected light, dark, or system"
                            .to_owned(),
                    );
                }
            };
            Ok(PlatformAction::SetTitleBarTheme { theme })
        }
        "setApplicationLocale" => {
            let locale = required_string(&args, method, 0, "locale")?;
            if !is_supported_locale(&locale) {
                return Err(format!(
                    "invalid arguments for setApplicationLocale: unsupported locale: {locale}"
                ));
            }
            Ok(PlatformAction::SetApplicationLocale { locale })
        }
        "getDesktopWindowChromeState" => Ok(PlatformAction::GetDesktopWindowChromeState),
        "getDesktopZoomLevel" => Ok(PlatformAction::GetDesktopZoomLevel),
        "getWindowControlsOverlayMetrics" => Ok(PlatformAction::GetWindowControlsOverlayMetrics),
        "executeDesktopCommand" => Ok(PlatformAction::ExecuteDesktopCommand {
            command: parse_desktop_command(&required_string(&args, method, 0, "command")?)?,
            payload: optional_string_arg(&args, method, 1, "payload")?,
        }),
        "showTaskNotification" => Ok(PlatformAction::ShowTaskNotification {
            payload: parse_task_notification(&args)?,
        }),
        "syncWindowUnreadCount" => Ok(PlatformAction::SyncWindowUnreadCount {
            count: parse_non_negative_integer(&args, method, "count")?,
        }),
        "getCloseToTrayCapability" => Ok(PlatformAction::GetCloseToTrayCapability),
        "getUpdateState" => Ok(PlatformAction::GetUpdateState),
        "getAutoUpdatePreferences" => Ok(PlatformAction::GetAutoUpdatePreferences),
        "setAutoDownloadAndInstallUpdates" => {
            Ok(PlatformAction::SetAutoDownloadAndInstallUpdates {
                enabled: util::arg_bool(&args, method, 0, "enabled")?,
            })
        }
        "skipUpdateVersion" => Ok(PlatformAction::SkipUpdateVersion {
            version: required_string(&args, method, 0, "version")?,
        }),
        "acknowledgePostUpdateReleaseNotes" => {
            Ok(PlatformAction::AcknowledgePostUpdateReleaseNotes {
                version: required_string(&args, method, 0, "version")?,
            })
        }
        "downloadUpdate" => Ok(PlatformAction::DownloadUpdate),
        "cancelUpdateDownload" => Ok(PlatformAction::CancelUpdateDownload),
        "quitAndInstallUpdate" => Ok(PlatformAction::QuitAndInstallUpdate),
        "registerOAuthState" => {
            let value = args.first().cloned().unwrap_or(Value::Null);
            Ok(PlatformAction::RegisterOAuthState {
                registration: parse_oauth_state_registration(&value)?,
            })
        }
        "notifyRendererReady" => Ok(PlatformAction::NotifyRendererReady),
        "createTempTextAttachment" => Ok(PlatformAction::CreateTempTextAttachment {
            request: parse_temp_text_attachment(&args)?,
        }),
        "materializeWorkflowArtifactFile" => Ok(PlatformAction::MaterializeWorkflowArtifactFile {
            request: parse_workflow_artifact_request(&args)?,
        }),
        "saveFile" => Ok(PlatformAction::SaveFile {
            request: parse_save_file_request(&args)?,
        }),
        "createLocalMediaPreviewUrl" => Ok(PlatformAction::CreateLocalMediaPreviewUrl {
            path: required_string(&args, method, 0, "path")?,
        }),
        "exportLogs" => Ok(PlatformAction::ExportLogs),
        "getChromeExtensionBridgeStatus" => Ok(PlatformAction::GetChromeExtensionBridgeStatus),
        "listSSHConfigAliases" => Ok(PlatformAction::ListSSHConfigAliases),
        "isDockerAvailable" => Ok(PlatformAction::IsDockerAvailable),
        "listDockerContainers" => Ok(PlatformAction::ListDockerContainers),
        "listWSLDistros" => Ok(PlatformAction::ListWSLDistros),
        "getWitCodeStdioTapDevState" => Ok(PlatformAction::GetWitCodeStdioTapDevState),
        "getInstalledEditors" => Ok(PlatformAction::GetInstalledEditors {
            file_path: util::arg_optional_string(&args, method, 0, "filePath")?,
        }),
        "openInEditor" => Ok(PlatformAction::OpenInEditor {
            request: parse_open_in_editor_request(&args)?,
        }),
        "loadMcpFromUserDirectory" => Ok(PlatformAction::LoadMcpFromUserDirectory {
            request: parse_load_request(&args)?,
        }),
        "saveMcpToUserDirectory" => Ok(PlatformAction::SaveMcpToUserDirectory {
            request: parse_save_request(&args)?,
        }),
        "migrateLegacyCommonMcp" => Ok(PlatformAction::MigrateLegacyCommonMcp {
            legacy_storage_dir: parse_migrate_request(&args)?,
        }),
        "setReplyLanguage" => Ok(PlatformAction::SetReplyLanguage {
            language: required_string(&args, method, 0, "language")?,
        }),
        "syncAppSettings" => Ok(PlatformAction::SyncAppSettings {
            patch: util::arg_object(&args, method, 0, "patch")?.clone(),
        }),
        "syncTelemetryContext" => Ok(PlatformAction::SyncTelemetryContext {
            context: required_value(&args, method, "context")?,
        }),
        "syncWindowTabs" => Ok(PlatformAction::SyncWindowTabs {
            paths: util::arg_string_array(&args, method, 0, "paths")?,
        }),
        "syncActiveTaskSession" => Ok(PlatformAction::SyncActiveTaskSession {
            update: parse_active_task_session_update(&args),
        }),
        "activateOrSetWorkspace" => {
            let path = required_string(&args, method, 0, "path")?;
            if path.trim().is_empty() {
                return Err(
                    "invalid arguments for activateOrSetWorkspace: path must not be empty"
                        .to_owned(),
                );
            }
            Ok(PlatformAction::ActivateOrSetWorkspace { path })
        }
        "setShortcutRecordingActive" => Ok(PlatformAction::SetShortcutRecordingActive {
            active: util::arg_bool(&args, method, 0, "active")?,
        }),
        "getDesktopSessionActivity" => Ok(PlatformAction::GetDesktopSessionActivity),
        "reportTelemetryEvent" => {
            let payload = required_value(&args, method, "payload")?;
            validate_telemetry_event_payload(&payload)?;
            Ok(PlatformAction::ReportTelemetryEvent { payload })
        }
        "reportArmsCustomEvent" => {
            let payload = required_value(&args, method, "payload")?;
            validate_arms_custom_event_payload(&payload)?;
            Ok(PlatformAction::ReportArmsCustomEvent { payload })
        }
        "getRendererActionTraceConfig" => Ok(PlatformAction::GetRendererActionTraceConfig),
        "reportRendererActionTraceBatch" => {
            let batch = required_value(&args, method, "batch")?;
            validate_renderer_action_trace_batch(&batch)?;
            Ok(PlatformAction::ReportRendererActionTraceBatch { batch })
        }
        "reportLocalTtftBatch" => {
            let batch = required_value(&args, method, "batch")?;
            validate_local_ttft_batch(&batch)?;
            Ok(PlatformAction::ReportLocalTtftBatch { batch })
        }
        "reportRendererHeapSample" => {
            let sample = required_value(&args, method, "sample")?;
            validate_renderer_heap_sample(&sample)?;
            Ok(PlatformAction::ReportRendererHeapSample { sample })
        }
        "showExtensionNotification" => Ok(PlatformAction::ShowExtensionNotification {
            payload: parse_extension_notification(&args)?,
        }),
        "updateDataBaseDir" => {
            // `undefined` (JSON null) resets to the default data directory.
            let data_base_dir = match args.first() {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.clone()),
                Some(_) => {
                    return Err(
                        "invalid arguments for updateDataBaseDir: dataBaseDir must be a string"
                            .to_owned(),
                    );
                }
            };
            Ok(PlatformAction::UpdateDataBaseDir { data_base_dir })
        }
        "getWebRemoteControlStatus" => Ok(PlatformAction::GetWebRemoteControlStatus),
        // G8 R2 remote session methods.
        "connectRemote" => {
            let target = match args.first() {
                None | Some(Value::Null) => {
                    return Err("invalid arguments for connectRemote: missing target".to_owned());
                }
                Some(value) => value.clone(),
            };
            Ok(PlatformAction::ConnectRemote {
                target,
                request_id: optional_string_arg(&args, method, 1, "requestId")?,
                context: optional_object_arg(&args, method, 2, "context")?,
            })
        }
        "cancelPendingRemoteConnection" => Ok(PlatformAction::CancelPendingRemoteConnection {
            request_id: optional_string_arg(&args, method, 0, "requestId")?,
        }),
        "bindRemoteWorkspaceSessionContext" => {
            Ok(PlatformAction::BindRemoteWorkspaceSessionContext {
                context: required_value(&args, method, "context")?,
            })
        }
        "disposeRemoteSession" => Ok(PlatformAction::DisposeRemoteSession {
            session_id: required_string(&args, method, 0, "sessionId")?,
        }),
        "requestSourceSettingsAttachment" => Ok(PlatformAction::RequestSourceSettingsAttachment {
            source_server_id: required_string(&args, method, 0, "sourceServerId")?,
        }),
        // R0 Web remote control methods.
        "startWebRemoteControl" => {
            let context_value = required_value(&args, method, "context")?;
            Ok(PlatformAction::StartWebRemoteControl {
                context: parse_start_context(&context_value)?,
            })
        }
        "stopWebRemoteControl" => Ok(PlatformAction::StopWebRemoteControl),
        "notifyWebRemoteControlAuthStateChanged" => {
            let change_value = args.first().cloned().unwrap_or(Value::Null);
            Ok(PlatformAction::NotifyWebRemoteControlAuthStateChanged {
                change: parse_auth_state_change(&change_value)?,
            })
        }
        "syncWebRemoteControlWorkspaces" => Ok(PlatformAction::SyncWebRemoteControlWorkspaces {
            workspaces: required_value(&args, method, "workspaces")?,
        }),
        // G9 desktop capabilities.
        "printPageToPdf" => Ok(PlatformAction::PrintPageToPdf),
        "openUpdateStatusWindow" => Ok(PlatformAction::OpenUpdateStatusWindow),
        "microphoneEnsureAccess" => Ok(PlatformAction::MicrophoneEnsureAccess),
        "microphoneResetAccess" => Ok(PlatformAction::MicrophoneResetAccess),
        "microphoneOpenSettings" => {
            let raw = required_string(&args, method, 0, "target")?;
            Ok(PlatformAction::MicrophoneOpenSettings {
                target: MicrophoneSettingsTarget::parse(&raw)?,
            })
        }
        "getPreinstalledToolsState" => Ok(PlatformAction::GetPreinstalledToolsState),
        "executePreinstalledToolsCommand" => {
            let command = required_value(&args, method, "command")?;
            Ok(PlatformAction::ExecutePreinstalledToolsCommand {
                command: parse_command(&command)?,
            })
        }
        "openCuaPermissionOnboarding" => Ok(PlatformAction::OpenCuaPermissionOnboarding {
            options: parse_onboarding_args(&args)?,
        }),
        "cancelCuaPermissionOnboarding" => Ok(PlatformAction::CancelCuaPermissionOnboarding {
            operation_id: required_string(&args, method, 0, "operationId")?,
        }),
        "prepareCuaHelperPermissionDrag" => Ok(PlatformAction::PrepareCuaHelperPermissionDrag),
        "startCuaHelperPermissionDrag" => Ok(PlatformAction::StartCuaHelperPermissionDrag),
        "isLocalDevelopmentRuntime" => Ok(PlatformAction::IsLocalDevelopmentRuntime),
        "getFileApplications" => Ok(PlatformAction::GetFileApplications {
            target: parse_file_application_target(
                method,
                &required_value(&args, method, "target")?,
            )?,
        }),
        "openFileWithApplication" => {
            let application_id = required_string(&args, method, 0, "applicationId")?;
            let target_value = args
                .get(1)
                .cloned()
                .ok_or_else(|| format!("invalid arguments for {method}: missing target"))?;
            Ok(PlatformAction::OpenFileWithApplication {
                application_id,
                target: parse_file_application_target(method, &target_value)?,
            })
        }
        "getApplicationIcon" => Ok(PlatformAction::GetApplicationIcon {
            locators: parse_application_icon_request(&required_value(&args, method, "request")?)?,
        }),
        "captureWindowScreenshot" => Ok(PlatformAction::CaptureWindowScreenshot),
        // Resource manager window + sampling/storage actions.
        "getResourceUsageSnapshot" => Ok(PlatformAction::GetResourceUsageSnapshot),
        "setResourceUsageSamplingActive" => Ok(PlatformAction::SetResourceUsageSamplingActive {
            active: util::arg_bool(&args, method, 0, "active")?,
        }),
        "getNetworkCaptureSnapshot" => Ok(PlatformAction::GetNetworkCaptureSnapshot),
        "clearNetworkCapture" => Ok(PlatformAction::ClearNetworkCapture),
        "openResourceManager" => Ok(PlatformAction::OpenResourceManager),
        "storageStartScan" => Ok(PlatformAction::StorageStartScan),
        "storageCancelScan" => {
            let job_id = required_string(&args, method, 0, "jobId")?;
            if job_id.trim().is_empty() {
                return Err(
                    "invalid arguments for storageCancelScan: jobId must not be empty".to_owned(),
                );
            }
            Ok(PlatformAction::StorageCancelScan { job_id })
        }
        "storageGetSnapshot" => Ok(PlatformAction::StorageGetSnapshot),
        "storageClean" => {
            let target = util::arg_object(&args, method, 0, "target")?;
            let root_id = match target.get("rootId") {
                Some(Value::String(value)) => value.clone(),
                Some(_) => {
                    return Err(
                        "invalid arguments for storageClean: rootId must be a string".to_owned(),
                    );
                }
                None => {
                    return Err("invalid arguments for storageClean: missing rootId".to_owned());
                }
            };
            if !matches!(root_id.as_str(), "home" | "dataBaseDir") {
                return Err(format!(
                    "invalid arguments for storageClean: unsupported rootId: {root_id}"
                ));
            }
            let category_id = match target.get("categoryId") {
                Some(Value::String(value)) => value.clone(),
                Some(_) => {
                    return Err(
                        "invalid arguments for storageClean: categoryId must be a string"
                            .to_owned(),
                    );
                }
                None => {
                    return Err("invalid arguments for storageClean: missing categoryId".to_owned());
                }
            };
            if !matches!(
                category_id.as_str(),
                "sessionStore"
                    | "subagentTranscripts"
                    | "toolOutputs"
                    | "modelTrajectory"
                    | "devTraces"
                    | "logs"
                    | "backups"
                    | "exports"
                    | "runtimes"
                    | "preinstalledTools"
                    | "config"
                    | "other"
            ) {
                return Err(format!(
                    "invalid arguments for storageClean: unsupported categoryId: {category_id}"
                ));
            }
            Ok(PlatformAction::StorageClean {
                root_id,
                category_id,
            })
        }
        "storageRevealPath" => {
            let path = required_string(&args, method, 0, "path")?;
            if path.trim().is_empty() {
                return Err(
                    "invalid arguments for storageRevealPath: path must not be empty".to_owned(),
                );
            }
            Ok(PlatformAction::StorageRevealPath { path })
        }
        other => match crate::platform::browser::parse_browser_action(other, &args) {
            Some(result) => result.map(PlatformAction::Browser),
            None => Err(not_implemented_error(other)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn call_arguments_must_be_an_array_or_absent() {
        assert_eq!(parse_call_args(None).unwrap(), Vec::<Value>::new());
        assert_eq!(
            parse_call_args(Some(Value::Null)).unwrap(),
            Vec::<Value>::new()
        );
        assert_eq!(
            parse_call_args(Some(json!([1, "two"]))).unwrap(),
            vec![json!(1), json!("two")]
        );
        assert_eq!(
            parse_call_args(Some(json!({ "method": "x" }))).unwrap_err(),
            "invalid platform method arguments: expected array"
        );
        assert_eq!(
            parse_subscription_args(Some(json!("bad"))).unwrap_err(),
            "invalid platform subscription arguments: expected array"
        );
    }

    #[test]
    fn dispatched_methods_map_to_expected_actions() {
        let cases: Vec<(&str, Option<Value>, PlatformAction)> = vec![
            ("selectDirectory", None, PlatformAction::SelectDirectory),
            ("selectDirectories", None, PlatformAction::SelectDirectories),
            ("selectFile", None, PlatformAction::SelectFile),
            ("selectFiles", None, PlatformAction::SelectFiles),
            ("openFeedback", None, PlatformAction::OpenFeedback),
            ("openCommunity", None, PlatformAction::OpenCommunity),
            (
                "canOpenCommunity",
                Some(json!(["zh-CN"])),
                PlatformAction::CanOpenCommunity {
                    locale: "zh-CN".to_owned(),
                },
            ),
            (
                "getSystemLanguageTag",
                None,
                PlatformAction::GetSystemLanguageTag,
            ),
            ("getSystemLocale", None, PlatformAction::GetSystemLocale),
            (
                "getComputerUsername",
                None,
                PlatformAction::GetComputerUsername,
            ),
            ("getDeviceId", None, PlatformAction::GetDeviceId),
            (
                "getPathForFile",
                Some(json!([{ "name": "a.txt" }])),
                PlatformAction::GetPathForFile,
            ),
            (
                "setTitleBarTheme",
                Some(json!(["dark"])),
                PlatformAction::SetTitleBarTheme {
                    theme: TitleBarTheme::Dark,
                },
            ),
            (
                "setApplicationLocale",
                Some(json!(["ja-JP"])),
                PlatformAction::SetApplicationLocale {
                    locale: "ja-JP".to_owned(),
                },
            ),
            (
                "getDesktopWindowChromeState",
                None,
                PlatformAction::GetDesktopWindowChromeState,
            ),
            (
                "getDesktopZoomLevel",
                None,
                PlatformAction::GetDesktopZoomLevel,
            ),
            (
                "getWindowControlsOverlayMetrics",
                None,
                PlatformAction::GetWindowControlsOverlayMetrics,
            ),
            (
                "getCloseToTrayCapability",
                None,
                PlatformAction::GetCloseToTrayCapability,
            ),
            (
                "openInFileManager",
                Some(json!(["C:/tmp"])),
                PlatformAction::OpenInFileManager {
                    path: "C:/tmp".to_owned(),
                },
            ),
            (
                "openExternalFile",
                Some(json!(["C:/tmp/a.txt"])),
                PlatformAction::OpenExternalFile {
                    path: "C:/tmp/a.txt".to_owned(),
                },
            ),
        ];
        for (method, args, expected) in cases {
            assert_eq!(
                parse_action(method, args).unwrap(),
                expected,
                "method {method}"
            );
        }
    }

    #[test]
    fn open_external_validates_scheme_whitelist() {
        assert_eq!(
            parse_action("openExternal", Some(json!(["https://example.com/a?b=1"]))).unwrap(),
            PlatformAction::OpenExternal {
                url: "https://example.com/a?b=1".to_owned(),
            }
        );
        assert_eq!(
            parse_action("openExternal", Some(json!(["http://localhost:3000"]))).unwrap(),
            PlatformAction::OpenExternal {
                url: "http://localhost:3000".to_owned(),
            }
        );
        assert_eq!(
            parse_action(
                "openExternal",
                Some(json!([{ "url": "https://example.com", "sourceUrl": "https://x" }]))
            )
            .unwrap(),
            PlatformAction::OpenExternal {
                url: "https://example.com".to_owned(),
            }
        );

        for blocked in [
            "file:///C:/Windows/System32/calc.exe",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "mailto:a@example.com",
            "ftp://example.com/file",
            "witcode://oauth/callback",
            "https://example.com/\nnewline",
            "not a url",
            "",
        ] {
            let error = parse_action("openExternal", Some(json!([blocked]))).unwrap_err();
            assert!(
                error.starts_with("invalid external URL")
                    || error.starts_with("unsupported external URL scheme"),
                "unexpected error for {blocked:?}: {error}"
            );
        }
        assert_eq!(
            parse_action("openExternal", Some(json!([{ "nope": 1 }]))).unwrap_err(),
            "invalid arguments for openExternal: missing url"
        );
    }

    #[test]
    fn unsupported_methods_use_canonical_not_implemented_error() {
        assert_eq!(
            parse_action("notARealMethod", Some(json!([]))).unwrap_err(),
            "Platform method not implemented: notARealMethod"
        );
        assert_eq!(
            parse_action("someUnimplementedMethod", Some(json!([{}]))).unwrap_err(),
            "Platform method not implemented: someUnimplementedMethod"
        );
        assert_eq!(
            parse_action("executeDesktopCommand", Some(json!(["pullMobileLogs"]))).unwrap_err(),
            "Platform method not implemented: executeDesktopCommand:pullMobileLogs"
        );
    }

    #[test]
    fn desktop_commands_parse_supported_window_and_help_commands() {
        let cases = [
            ("closeWindow", DesktopCommand::CloseWindow),
            ("minimizeWindow", DesktopCommand::MinimizeWindow),
            ("toggleMaximizeWindow", DesktopCommand::ToggleMaximizeWindow),
            ("toggleFullScreen", DesktopCommand::ToggleFullScreen),
            ("resetWindowSize", DesktopCommand::ResetWindowSize),
            ("resetZoom", DesktopCommand::ResetZoom),
            ("zoomIn", DesktopCommand::ZoomIn),
            ("zoomOut", DesktopCommand::ZoomOut),
            ("openFeedback", DesktopCommand::OpenFeedback),
            ("openCommunity", DesktopCommand::OpenCommunity),
            ("showAbout", DesktopCommand::ShowAbout),
            ("relaunchApp", DesktopCommand::RelaunchApp),
            ("restartAfterCrash", DesktopCommand::RelaunchApp),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                parse_action("executeDesktopCommand", Some(json!([raw]))).unwrap(),
                PlatformAction::ExecuteDesktopCommand {
                    command: expected,
                    payload: None,
                },
                "command {raw}"
            );
        }
        assert_eq!(
            parse_action("executeDesktopCommand", Some(json!([""]))).unwrap_err(),
            "invalid arguments for executeDesktopCommand: command must not be empty"
        );
        assert_eq!(
            parse_action("executeDesktopCommand", None).unwrap_err(),
            "invalid arguments for executeDesktopCommand: missing command"
        );
    }

    #[test]
    fn argument_errors_are_explicit_and_do_not_panic() {
        assert_eq!(
            parse_action("openInFileManager", Some(json!([42]))).unwrap_err(),
            "invalid arguments for openInFileManager: path must be a string"
        );
        assert_eq!(
            parse_action("openInFileManager", None).unwrap_err(),
            "invalid arguments for openInFileManager: missing path"
        );
        assert_eq!(
            parse_action("canOpenCommunity", Some(json!([{}]))).unwrap_err(),
            "invalid arguments for canOpenCommunity: locale must be a string"
        );
        assert_eq!(
            parse_action("setTitleBarTheme", Some(json!(["blue"]))).unwrap_err(),
            "invalid arguments for setTitleBarTheme: expected light, dark, or system"
        );
        assert_eq!(
            parse_action("setApplicationLocale", Some(json!(["fr-FR"]))).unwrap_err(),
            "invalid arguments for setApplicationLocale: unsupported locale: fr-FR"
        );
    }

    #[test]
    fn unread_count_requires_a_non_negative_integer() {
        assert_eq!(
            parse_action("syncWindowUnreadCount", Some(json!([3]))).unwrap(),
            PlatformAction::SyncWindowUnreadCount { count: 3 }
        );
        assert_eq!(
            parse_action("syncWindowUnreadCount", Some(json!([0.0]))).unwrap(),
            PlatformAction::SyncWindowUnreadCount { count: 0 }
        );
        for bad in [json!([-1]), json!([1.5]), json!(["2"]), json!([true])] {
            let error = parse_action("syncWindowUnreadCount", Some(bad.clone())).unwrap_err();
            assert_eq!(
                error,
                "invalid arguments for syncWindowUnreadCount: count must be a non-negative integer",
                "payload {bad}"
            );
        }
        assert_eq!(
            parse_action("syncWindowUnreadCount", None).unwrap_err(),
            "invalid arguments for syncWindowUnreadCount: missing count"
        );
    }

    #[test]
    fn new_platform_methods_parse_into_expected_actions() {
        assert_eq!(
            parse_action("getUpdateState", None).unwrap(),
            PlatformAction::GetUpdateState
        );
        assert_eq!(
            parse_action("setAutoDownloadAndInstallUpdates", Some(json!([true]))).unwrap(),
            PlatformAction::SetAutoDownloadAndInstallUpdates { enabled: true }
        );
        assert_eq!(
            parse_action("skipUpdateVersion", Some(json!(["4.3.0"]))).unwrap(),
            PlatformAction::SkipUpdateVersion {
                version: "4.3.0".to_owned()
            }
        );
        assert_eq!(
            parse_action("downloadUpdate", None).unwrap(),
            PlatformAction::DownloadUpdate
        );
        assert_eq!(
            parse_action(
                "registerOAuthState",
                Some(json!([{ "state": "s1", "provider": "zai" }]))
            )
            .unwrap(),
            PlatformAction::RegisterOAuthState {
                registration: OAuthStateRegistration {
                    state: "s1".to_owned(),
                    provider: Some("zai".to_owned()),
                }
            }
        );
        assert_eq!(
            parse_action("notifyRendererReady", None).unwrap(),
            PlatformAction::NotifyRendererReady
        );
        assert_eq!(
            parse_action("createLocalMediaPreviewUrl", Some(json!(["C:/tmp/a.mp4"]))).unwrap(),
            PlatformAction::CreateLocalMediaPreviewUrl {
                path: "C:/tmp/a.mp4".to_owned()
            }
        );
        assert_eq!(
            parse_action("getInstalledEditors", None).unwrap(),
            PlatformAction::GetInstalledEditors { file_path: None }
        );
        assert_eq!(
            parse_action("getInstalledEditors", Some(json!(["/tmp/a.rs"]))).unwrap(),
            PlatformAction::GetInstalledEditors {
                file_path: Some("/tmp/a.rs".to_owned())
            }
        );
        match parse_action(
            "openInEditor",
            Some(json!(["vscode", "/tmp/proj", { "pathKind": "directory" }])),
        )
        .unwrap()
        {
            PlatformAction::OpenInEditor { request } => {
                assert_eq!(request.editor_id, "vscode");
                assert_eq!(request.path, "/tmp/proj");
                assert_eq!(request.options.path_kind.as_deref(), Some("directory"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            parse_action("loadMcpFromUserDirectory", None).unwrap(),
            PlatformAction::LoadMcpFromUserDirectory {
                request: LoadMcpRequest::default()
            }
        );
        match parse_action(
            "saveMcpToUserDirectory",
            Some(json!([{
                "action": "upsert", "source": "witcodeagentmcp", "name": "srv",
                "config": { "command": "npx" }
            }])),
        )
        .unwrap()
        {
            PlatformAction::SaveMcpToUserDirectory { request } => {
                assert_eq!(request.name, "srv");
                assert!(request.config.is_some());
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            parse_action(
                "migrateLegacyCommonMcp",
                Some(json!([{ "legacyStorageDir": "/tmp/legacy" }]))
            )
            .unwrap(),
            PlatformAction::MigrateLegacyCommonMcp {
                legacy_storage_dir: Some("/tmp/legacy".to_owned())
            }
        );
        assert_eq!(
            parse_action("setReplyLanguage", Some(json!([" zh-CN "]))).unwrap(),
            PlatformAction::SetReplyLanguage {
                language: " zh-CN ".to_owned()
            }
        );
        match parse_action(
            "syncAppSettings",
            Some(json!([{ "receivePreviewUpdates": true }])),
        )
        .unwrap()
        {
            PlatformAction::SyncAppSettings { patch } => {
                assert_eq!(patch.get("receivePreviewUpdates"), Some(&json!(true)));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            parse_action("syncWindowTabs", Some(json!([["/a", "/b"]]))).unwrap(),
            PlatformAction::SyncWindowTabs {
                paths: vec!["/a".to_owned(), "/b".to_owned()]
            }
        );
        assert_eq!(
            parse_action("syncActiveTaskSession", Some(json!([" s-1 "]))).unwrap(),
            PlatformAction::SyncActiveTaskSession {
                update: ActiveTaskSessionUpdate::Set("s-1".to_owned())
            }
        );
        assert_eq!(
            parse_action("syncActiveTaskSession", Some(json!([null]))).unwrap(),
            PlatformAction::SyncActiveTaskSession {
                update: ActiveTaskSessionUpdate::Clear
            }
        );
        assert_eq!(
            parse_action("syncActiveTaskSession", Some(json!(["x".repeat(256)]))).unwrap(),
            PlatformAction::SyncActiveTaskSession {
                update: ActiveTaskSessionUpdate::Ignore
            }
        );
        assert_eq!(
            parse_action("activateOrSetWorkspace", Some(json!(["/tmp/ws"]))).unwrap(),
            PlatformAction::ActivateOrSetWorkspace {
                path: "/tmp/ws".to_owned()
            }
        );
        assert_eq!(
            parse_action("setShortcutRecordingActive", Some(json!([false]))).unwrap(),
            PlatformAction::SetShortcutRecordingActive { active: false }
        );
        assert_eq!(
            parse_action("getDesktopSessionActivity", None).unwrap(),
            PlatformAction::GetDesktopSessionActivity
        );
        assert_eq!(
            parse_action("getRendererActionTraceConfig", None).unwrap(),
            PlatformAction::GetRendererActionTraceConfig
        );
        assert!(parse_action("reportTelemetryEvent", Some(json!([{}]))).is_err());
        assert!(parse_action("reportArmsCustomEvent", Some(json!([{}]))).is_err());
        assert!(parse_action("reportLocalTtftBatch", Some(json!([[]]))).is_err());
        assert!(parse_action("reportRendererHeapSample", Some(json!(["x"]))).is_err());
        assert!(parse_action(
            "reportRendererActionTraceBatch",
            Some(json!([{ "version": 2 }]))
        )
        .is_err());
        assert!(parse_action("syncTelemetryContext", None).is_err());
        assert!(parse_action("activateOrSetWorkspace", Some(json!(["  "]))).is_err());
        assert!(parse_action("syncWindowTabs", Some(json!([[1]]))).is_err());
        assert!(parse_action("setAutoDownloadAndInstallUpdates", Some(json!(["yes"]))).is_err());
        assert_eq!(
            parse_action(
                "showExtensionNotification",
                Some(json!([{ "pluginId": "p", "title": "t", "body": "b" }]))
            )
            .unwrap(),
            PlatformAction::ShowExtensionNotification {
                payload: ExtensionNotificationPayload {
                    plugin_id: "p".to_owned(),
                    title: "t".to_owned(),
                    body: "b".to_owned(),
                    view_id: None,
                }
            }
        );
    }

    #[test]
    fn resource_manager_methods_parse_into_expected_actions() {
        assert_eq!(
            parse_action("getResourceUsageSnapshot", None).unwrap(),
            PlatformAction::GetResourceUsageSnapshot
        );
        assert_eq!(
            parse_action("setResourceUsageSamplingActive", Some(json!([true]))).unwrap(),
            PlatformAction::SetResourceUsageSamplingActive { active: true }
        );
        assert_eq!(
            parse_action("setResourceUsageSamplingActive", Some(json!([false]))).unwrap(),
            PlatformAction::SetResourceUsageSamplingActive { active: false }
        );
        assert_eq!(
            parse_action("setResourceUsageSamplingActive", Some(json!(["yes"]))).unwrap_err(),
            "invalid arguments for setResourceUsageSamplingActive: active must be a boolean"
        );
        assert_eq!(
            parse_action("setResourceUsageSamplingActive", None).unwrap_err(),
            "invalid arguments for setResourceUsageSamplingActive: missing active"
        );

        assert_eq!(
            parse_action("getNetworkCaptureSnapshot", None).unwrap(),
            PlatformAction::GetNetworkCaptureSnapshot
        );
        assert_eq!(
            parse_action("clearNetworkCapture", None).unwrap(),
            PlatformAction::ClearNetworkCapture
        );
        assert_eq!(
            parse_action("openResourceManager", None).unwrap(),
            PlatformAction::OpenResourceManager
        );

        assert_eq!(
            parse_action("storageStartScan", None).unwrap(),
            PlatformAction::StorageStartScan
        );
        assert_eq!(
            parse_action("storageGetSnapshot", None).unwrap(),
            PlatformAction::StorageGetSnapshot
        );
        assert_eq!(
            parse_action("storageCancelScan", Some(json!(["job-1"]))).unwrap(),
            PlatformAction::StorageCancelScan {
                job_id: "job-1".to_owned()
            }
        );
        for (args, expected) in [
            (
                json!([""]),
                "invalid arguments for storageCancelScan: jobId must not be empty",
            ),
            (
                json!(["   "]),
                "invalid arguments for storageCancelScan: jobId must not be empty",
            ),
            (
                json!([42]),
                "invalid arguments for storageCancelScan: jobId must be a string",
            ),
            (
                json!([]),
                "invalid arguments for storageCancelScan: missing jobId",
            ),
        ] {
            assert_eq!(
                parse_action("storageCancelScan", Some(args)).unwrap_err(),
                expected
            );
        }

        assert_eq!(
            parse_action(
                "storageClean",
                Some(json!([{ "rootId": "home", "categoryId": "logs" }]))
            )
            .unwrap(),
            PlatformAction::StorageClean {
                root_id: "home".to_owned(),
                category_id: "logs".to_owned()
            }
        );
        assert_eq!(
            parse_action(
                "storageClean",
                Some(json!([{ "rootId": "dataBaseDir", "categoryId": "other" }]))
            )
            .unwrap(),
            PlatformAction::StorageClean {
                root_id: "dataBaseDir".to_owned(),
                category_id: "other".to_owned()
            }
        );
        assert_eq!(
            parse_action(
                "storageClean",
                Some(json!([{ "rootId": "root", "categoryId": "logs" }]))
            )
            .unwrap_err(),
            "invalid arguments for storageClean: unsupported rootId: root"
        );
        assert_eq!(
            parse_action(
                "storageClean",
                Some(json!([{ "rootId": "home", "categoryId": "secrets" }]))
            )
            .unwrap_err(),
            "invalid arguments for storageClean: unsupported categoryId: secrets"
        );
        assert_eq!(
            parse_action("storageClean", Some(json!([{ "categoryId": "logs" }]))).unwrap_err(),
            "invalid arguments for storageClean: missing rootId"
        );
        assert_eq!(
            parse_action("storageClean", Some(json!([{ "rootId": "home" }]))).unwrap_err(),
            "invalid arguments for storageClean: missing categoryId"
        );
        assert_eq!(
            parse_action(
                "storageClean",
                Some(json!([{ "rootId": 1, "categoryId": "logs" }]))
            )
            .unwrap_err(),
            "invalid arguments for storageClean: rootId must be a string"
        );
        assert_eq!(
            parse_action("storageClean", Some(json!([]))).unwrap_err(),
            "invalid arguments for storageClean: missing target"
        );
        assert_eq!(
            parse_action("storageClean", Some(json!(["home"]))).unwrap_err(),
            "invalid arguments for storageClean: target must be an object"
        );

        assert_eq!(
            parse_action("storageRevealPath", Some(json!(["C:/tmp/log"]))).unwrap(),
            PlatformAction::StorageRevealPath {
                path: "C:/tmp/log".to_owned()
            }
        );
        assert_eq!(
            parse_action("storageRevealPath", Some(json!(["  "]))).unwrap_err(),
            "invalid arguments for storageRevealPath: path must not be empty"
        );
        assert_eq!(
            parse_action("storageRevealPath", None).unwrap_err(),
            "invalid arguments for storageRevealPath: missing path"
        );
    }

    #[test]
    fn new_desktop_commands_parse_and_unknown_commands_stay_unimplemented() {
        let cases = [
            ("newTask", DesktopCommand::NewTask),
            ("openWorkspace", DesktopCommand::OpenWorkspace),
            ("closeActiveContext", DesktopCommand::CloseActiveContext),
            ("openChangelog", DesktopCommand::OpenChangelog),
            ("checkForUpdates", DesktopCommand::CheckForUpdates),
            ("exportLogs", DesktopCommand::ExportLogs),
            ("toggleDevTools", DesktopCommand::ToggleDevTools),
            (
                "toggleWitCodeStdioTapDevProxy",
                DesktopCommand::ToggleWitCodeStdioTapDevProxy,
            ),
            (
                "setWitCodeEndpointProduction",
                DesktopCommand::SetWitCodeEndpointProduction,
            ),
            (
                "setWitCodeEndpointTest",
                DesktopCommand::SetWitCodeEndpointTest,
            ),
            ("resetWitCodeEndpoint", DesktopCommand::ResetWitCodeEndpoint),
            ("getCuaOsSupport", DesktopCommand::GetCuaOsSupport),
            (
                "clearCodingPlanWebviewStorage",
                DesktopCommand::ClearCodingPlanWebviewStorage,
            ),
            ("openResourceManager", DesktopCommand::OpenResourceManager),
            (
                "setWitCodeEndpointCustom",
                DesktopCommand::SetWitCodeEndpointCustom,
            ),
            ("clearAllData", DesktopCommand::ClearAllData),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                parse_action("executeDesktopCommand", Some(json!([raw]))).unwrap(),
                PlatformAction::ExecuteDesktopCommand {
                    command: expected,
                    payload: None,
                },
                "command {raw}"
            );
        }
        assert_eq!(
            parse_action(
                "executeDesktopCommand",
                Some(json!(["setWitCodeEndpointCustom", "https://example.com"]))
            )
            .unwrap(),
            PlatformAction::ExecuteDesktopCommand {
                command: DesktopCommand::SetWitCodeEndpointCustom,
                payload: Some("https://example.com".to_owned()),
            }
        );
        assert_eq!(
            parse_action("executeDesktopCommand", Some(json!(["closeWindow", 42]))).unwrap_err(),
            "invalid arguments for executeDesktopCommand: payload must be a string"
        );
    }

    #[test]
    fn task_notification_dispatch_validates_payload() {
        let action = parse_action(
            "showTaskNotification",
            Some(json!([{
                "taskId": "task-1",
                "status": "completed",
                "title": "Done",
                "body": "Task finished"
            }])),
        )
        .unwrap();
        match action {
            PlatformAction::ShowTaskNotification { payload } => {
                assert_eq!(payload.task_id, "task-1");
                assert_eq!(payload.status, "completed");
                assert_eq!(payload.title, "Done");
                assert_eq!(payload.body, "Task finished");
                assert_eq!(payload.request_id, None);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let invalid_status = parse_action(
            "showTaskNotification",
            Some(json!([{
                "taskId": "task-1",
                "status": "weird",
                "title": "Done",
                "body": "Task finished"
            }])),
        )
        .unwrap_err();
        assert!(invalid_status.contains("unsupported status"));
    }

    #[test]
    fn new_bridge_members_parse_into_expected_actions() {
        use crate::platform::associations::FilePathKind;

        assert_eq!(
            parse_action("updateDataBaseDir", Some(json!(["D:\\.witcode"]))).unwrap(),
            PlatformAction::UpdateDataBaseDir {
                data_base_dir: Some("D:\\.witcode".to_owned()),
            }
        );
        assert_eq!(
            parse_action("updateDataBaseDir", None).unwrap(),
            PlatformAction::UpdateDataBaseDir {
                data_base_dir: None
            }
        );
        assert_eq!(
            parse_action("updateDataBaseDir", Some(json!([null]))).unwrap(),
            PlatformAction::UpdateDataBaseDir {
                data_base_dir: None
            }
        );
        assert_eq!(
            parse_action("updateDataBaseDir", Some(json!([42]))).unwrap_err(),
            "invalid arguments for updateDataBaseDir: dataBaseDir must be a string"
        );

        assert_eq!(
            parse_action("getWebRemoteControlStatus", None).unwrap(),
            PlatformAction::GetWebRemoteControlStatus
        );
        assert_eq!(
            parse_action("captureWindowScreenshot", None).unwrap(),
            PlatformAction::CaptureWindowScreenshot
        );

        let target = FileApplicationTarget {
            path: "C:\\a\\b.txt".to_owned(),
            path_kind: FilePathKind::File,
            is_remote: false,
        };
        assert_eq!(
            parse_action(
                "getFileApplications",
                Some(json!([{ "path": "C:\\a\\b.txt", "pathKind": "file" }]))
            )
            .unwrap(),
            PlatformAction::GetFileApplications {
                target: target.clone(),
            }
        );
        assert_eq!(
            parse_action(
                "openFileWithApplication",
                Some(json!(["progid:txtfile", { "path": "C:\\a\\b.txt", "pathKind": "file" }]))
            )
            .unwrap(),
            PlatformAction::OpenFileWithApplication {
                application_id: "progid:txtfile".to_owned(),
                target,
            }
        );
        assert_eq!(
            parse_action("getFileApplications", None).unwrap_err(),
            "invalid arguments for getFileApplications: missing target"
        );
        assert_eq!(
            parse_action("openFileWithApplication", Some(json!(["progid:txtfile"]))).unwrap_err(),
            "invalid arguments for openFileWithApplication: missing target"
        );
        assert_eq!(
            parse_action(
                "openFileWithApplication",
                Some(json!([{ "path": "a", "pathKind": "file" }, { "path": "a", "pathKind": "file" }]))
            )
            .unwrap_err(),
            "invalid arguments for openFileWithApplication: applicationId must be a string"
        );

        assert_eq!(
            parse_action("getApplicationIcon", Some(json!([{ "locators": [] }]))).unwrap(),
            PlatformAction::GetApplicationIcon { locators: vec![] }
        );
        assert_eq!(
            parse_action("getApplicationIcon", Some(json!(["com.apple.Safari"]))).unwrap(),
            PlatformAction::GetApplicationIcon {
                locators: vec![ApplicationIconLocator::DarwinBundleId(
                    "com.apple.Safari".to_owned()
                )],
            }
        );
        assert_eq!(
            parse_action("getApplicationIcon", None).unwrap_err(),
            "invalid arguments for getApplicationIcon: missing request"
        );
        assert!(parse_action("getApplicationIcon", Some(json!([42]))).is_err());

        // G9 desktop capabilities parse into explicit actions.
        assert_eq!(
            parse_action("printPageToPdf", None).unwrap(),
            PlatformAction::PrintPageToPdf
        );
        assert_eq!(
            parse_action("openUpdateStatusWindow", None).unwrap(),
            PlatformAction::OpenUpdateStatusWindow
        );
        // Methods that remain outside the implemented set still fail explicitly.
        assert_eq!(
            parse_action("someFuturePlatformMethod", Some(json!([]))).unwrap_err(),
            "Platform method not implemented: someFuturePlatformMethod"
        );

        // G8 B1 browser methods are dispatched through the browser parser.
        assert_eq!(
            parse_action(
                "captureBrowserGuestPage",
                Some(json!([{ "webContentsId": 41 }]))
            )
            .unwrap(),
            PlatformAction::Browser(crate::platform::browser::BrowserAction::CaptureGuestPage {
                web_contents_id: 41,
                clip: None,
            })
        );
        // G8 B2 browser methods parse through the browser parser.
        assert!(matches!(
            parse_action(
                "browserViewSuspendReady",
                Some(json!([{ "tabId": "tab-1", "generation": 2 }]))
            )
            .unwrap(),
            PlatformAction::Browser(crate::platform::browser::BrowserAction::SuspendReady(_))
        ));
        assert!(matches!(
            parse_action(
                "browserViewEnsureResident",
                Some(json!([
                    { "tabId": "tab-1", "workspaceKey": "ws", "sessionId": "s" }
                ]))
            )
            .unwrap(),
            PlatformAction::Browser(crate::platform::browser::BrowserAction::EnsureResident(_))
        ));
        assert!(matches!(
            parse_action(
                "browserViewPromoteDraftTabs",
                Some(json!([
                    { "tabIds": ["tab-1"], "workspaceKey": "ws", "sessionId": "s" }
                ]))
            )
            .unwrap(),
            PlatformAction::Browser(crate::platform::browser::BrowserAction::PromoteDraftTabs(_))
        ));
        // G8 B3 browser methods parse through the browser parser.
        for (method, args) in [
            (
                "resolveEmbeddedBrowserPermissionPrompt",
                Some(json!([{
                    "requestId": "req-1",
                    "resolution": { "action": "allow-session" }
                }])),
            ),
            ("getEmbeddedBrowserSitePermissions", None),
            (
                "setEmbeddedBrowserSitePermission",
                Some(json!([{
                    "origin": "https://example.com",
                    "permission": "media",
                    "state": "allow"
                }])),
            ),
            (
                "resetEmbeddedBrowserSitePermission",
                Some(json!([{ "origin": "https://example.com" }])),
            ),
            ("clearEmbeddedBrowserSitePermissions", None),
            (
                "resolveBrowserPreviewSource",
                Some(json!(["witcode-html://1.aaaa.bbbb/x/index.html"])),
            ),
            (
                "signBrowserPreviewUrl",
                Some(json!([{
                    "workspaceRoot": "C:\\work\\demo",
                    "filePath": "file:///C:/work/demo/index.html"
                }])),
            ),
        ] {
            assert!(
                matches!(
                    parse_action(method, args).unwrap(),
                    PlatformAction::Browser(_)
                ),
                "{method} should parse into a browser action"
            );
        }
        // S5 browser methods parse through the browser parser too.
        for (method, args) in [
            (
                "browserViewScreenshotSurfaceReady",
                Some(json!([{
                    "requestId": "req-1",
                    "workspaceKey": "ws",
                    "sessionId": "s",
                    "tabId": "tab-1",
                    "browserId": "iab:1",
                    "browserGeneration": 1,
                    "webContentsId": 41,
                    "viewport": { "width": 800, "height": 600 },
                    "surfaceScale": 1.0
                }])),
            ),
            ("importChromeBrowserData", Some(json!([]))),
            ("clearEmbeddedBrowserData", Some(json!(["cache"]))),
            ("openChromeExtensionDirectory", Some(json!([]))),
            ("openBrowserExtensionsPage", Some(json!(["chrome"]))),
        ] {
            assert!(
                matches!(
                    parse_action(method, args).unwrap(),
                    PlatformAction::Browser(_)
                ),
                "{method} should parse into a browser action"
            );
        }
    }

    #[test]
    fn g9_remote_and_web_remote_methods_parse_into_expected_actions() {
        use crate::platform::web_remote_control::{WebRemoteAuthState, WebRemoteAuthStateChange};

        assert_eq!(
            parse_action(
                "connectRemote",
                Some(json!([{ "kind": "ssh", "host": "example" }]))
            )
            .unwrap(),
            PlatformAction::ConnectRemote {
                target: json!({ "kind": "ssh", "host": "example" }),
                request_id: None,
                context: None,
            }
        );
        assert_eq!(
            parse_action(
                "connectRemote",
                Some(json!([
                    { "kind": "ssh" },
                    "req-1",
                    { "workspacePath": "/tmp/ws", "workspaceIdentity": "id-1" }
                ]))
            )
            .unwrap(),
            PlatformAction::ConnectRemote {
                target: json!({ "kind": "ssh" }),
                request_id: Some("req-1".to_owned()),
                context: Some(json!({ "workspacePath": "/tmp/ws", "workspaceIdentity": "id-1" })),
            }
        );
        assert_eq!(
            parse_action(
                "connectRemote",
                Some(json!([{ "kind": "ssh" }, null, null]))
            )
            .unwrap(),
            PlatformAction::ConnectRemote {
                target: json!({ "kind": "ssh" }),
                request_id: None,
                context: None,
            }
        );
        assert_eq!(
            parse_action("connectRemote", Some(json!([]))).unwrap_err(),
            "invalid arguments for connectRemote: missing target"
        );
        assert_eq!(
            parse_action("connectRemote", Some(json!([null]))).unwrap_err(),
            "invalid arguments for connectRemote: missing target"
        );
        assert_eq!(
            parse_action("connectRemote", Some(json!([{}, 1]))).unwrap_err(),
            "invalid arguments for connectRemote: requestId must be a string"
        );
        assert_eq!(
            parse_action("connectRemote", Some(json!([{}, "r", "bad"]))).unwrap_err(),
            "invalid arguments for connectRemote: context must be an object"
        );

        assert_eq!(
            parse_action("cancelPendingRemoteConnection", None).unwrap(),
            PlatformAction::CancelPendingRemoteConnection { request_id: None }
        );
        assert_eq!(
            parse_action("cancelPendingRemoteConnection", Some(json!(["req-1"]))).unwrap(),
            PlatformAction::CancelPendingRemoteConnection {
                request_id: Some("req-1".to_owned()),
            }
        );
        assert_eq!(
            parse_action("cancelPendingRemoteConnection", Some(json!([null]))).unwrap(),
            PlatformAction::CancelPendingRemoteConnection { request_id: None }
        );
        assert_eq!(
            parse_action("cancelPendingRemoteConnection", Some(json!([2]))).unwrap_err(),
            "invalid arguments for cancelPendingRemoteConnection: requestId must be a string"
        );

        let context = json!({ "remoteSessionId": "s-1", "workspacePath": "/tmp/ws" });
        assert_eq!(
            parse_action(
                "bindRemoteWorkspaceSessionContext",
                Some(json!([context.clone()]))
            )
            .unwrap(),
            PlatformAction::BindRemoteWorkspaceSessionContext { context }
        );
        assert_eq!(
            parse_action("bindRemoteWorkspaceSessionContext", Some(json!([]))).unwrap_err(),
            "invalid arguments for bindRemoteWorkspaceSessionContext: missing context"
        );

        assert_eq!(
            parse_action("disposeRemoteSession", Some(json!(["s-1"]))).unwrap(),
            PlatformAction::DisposeRemoteSession {
                session_id: "s-1".to_owned(),
            }
        );
        assert_eq!(
            parse_action("disposeRemoteSession", Some(json!([]))).unwrap_err(),
            "invalid arguments for disposeRemoteSession: missing sessionId"
        );
        assert_eq!(
            parse_action("requestSourceSettingsAttachment", Some(json!(["srv-1"]))).unwrap(),
            PlatformAction::RequestSourceSettingsAttachment {
                source_server_id: "srv-1".to_owned(),
            }
        );
        assert_eq!(
            parse_action("requestSourceSettingsAttachment", Some(json!([1]))).unwrap_err(),
            "invalid arguments for requestSourceSettingsAttachment: sourceServerId must be a string"
        );

        match parse_action(
            "startWebRemoteControl",
            Some(json!([{ "workspacePath": "/tmp/ws", "theme": "dark", "initialTaskId": "t-1" }])),
        )
        .unwrap()
        {
            PlatformAction::StartWebRemoteControl { context } => {
                assert_eq!(context.workspace_path, "/tmp/ws");
                assert_eq!(context.initial_task_id.as_deref(), Some("t-1"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            parse_action("startWebRemoteControl", Some(json!([]))).unwrap_err(),
            "invalid arguments for startWebRemoteControl: missing context"
        );
        assert!(parse_action(
            "startWebRemoteControl",
            Some(json!([{ "workspacePath": "" }]))
        )
        .is_err());
        assert_eq!(
            parse_action("stopWebRemoteControl", None).unwrap(),
            PlatformAction::StopWebRemoteControl
        );
        assert_eq!(
            parse_action(
                "notifyWebRemoteControlAuthStateChanged",
                Some(json!([{ "state": "signed-out" }]))
            )
            .unwrap(),
            PlatformAction::NotifyWebRemoteControlAuthStateChanged {
                change: WebRemoteAuthStateChange {
                    state: WebRemoteAuthState::SignedOut,
                },
            }
        );
        assert!(parse_action(
            "notifyWebRemoteControlAuthStateChanged",
            Some(json!([{ "state": "bogus" }]))
        )
        .is_err());

        let workspaces = json!([{ "workspacePath": "/w", "label": "W", "kind": "local" }]);
        assert_eq!(
            parse_action(
                "syncWebRemoteControlWorkspaces",
                Some(json!([workspaces.clone()]))
            )
            .unwrap(),
            PlatformAction::SyncWebRemoteControlWorkspaces { workspaces }
        );
        assert_eq!(
            parse_action("syncWebRemoteControlWorkspaces", Some(json!([]))).unwrap_err(),
            "invalid arguments for syncWebRemoteControlWorkspaces: missing workspaces"
        );
    }

    #[test]
    fn g9_microphone_preinstalled_and_cua_methods_parse() {
        use crate::platform::cua::CuaPermissionKind;
        use crate::platform::preinstalled::PreinstalledToolsCommand;

        assert_eq!(
            parse_action("microphoneEnsureAccess", None).unwrap(),
            PlatformAction::MicrophoneEnsureAccess
        );
        assert_eq!(
            parse_action("microphoneResetAccess", None).unwrap(),
            PlatformAction::MicrophoneResetAccess
        );
        assert_eq!(
            parse_action("microphoneOpenSettings", Some(json!(["privacy"]))).unwrap(),
            PlatformAction::MicrophoneOpenSettings {
                target: crate::platform::microphone::MicrophoneSettingsTarget::Privacy,
            }
        );
        assert_eq!(
            parse_action("microphoneOpenSettings", Some(json!(["sound"]))).unwrap(),
            PlatformAction::MicrophoneOpenSettings {
                target: crate::platform::microphone::MicrophoneSettingsTarget::Sound,
            }
        );
        assert!(parse_action("microphoneOpenSettings", Some(json!(["other"]))).is_err());
        assert_eq!(
            parse_action("microphoneOpenSettings", Some(json!([]))).unwrap_err(),
            "invalid arguments for microphoneOpenSettings: missing target"
        );

        assert_eq!(
            parse_action("getPreinstalledToolsState", None).unwrap(),
            PlatformAction::GetPreinstalledToolsState
        );
        assert_eq!(
            parse_action(
                "executePreinstalledToolsCommand",
                Some(json!([{ "type": "delete", "toolId": "ripgrep" }]))
            )
            .unwrap(),
            PlatformAction::ExecutePreinstalledToolsCommand {
                command: PreinstalledToolsCommand::Delete {
                    tool_id: "ripgrep".to_owned(),
                },
            }
        );
        assert_eq!(
            parse_action("executePreinstalledToolsCommand", Some(json!([]))).unwrap_err(),
            "invalid arguments for executePreinstalledToolsCommand: missing command"
        );
        assert!(parse_action(
            "executePreinstalledToolsCommand",
            Some(json!([{ "type": "prepare", "toolId": "BAD" }]))
        )
        .is_err());

        assert_eq!(
            parse_action("openCuaPermissionOnboarding", None).unwrap(),
            PlatformAction::OpenCuaPermissionOnboarding { options: None }
        );
        assert_eq!(
            parse_action("openCuaPermissionOnboarding", Some(json!([null]))).unwrap(),
            PlatformAction::OpenCuaPermissionOnboarding { options: None }
        );
        match parse_action(
            "openCuaPermissionOnboarding",
            Some(json!([{ "operationId": "op-1", "requiredPermissions": ["accessibility"] }])),
        )
        .unwrap()
        {
            PlatformAction::OpenCuaPermissionOnboarding {
                options: Some(options),
            } => {
                assert_eq!(options.operation_id.as_deref(), Some("op-1"));
                assert_eq!(
                    options.required_permissions,
                    Some(vec![CuaPermissionKind::Accessibility])
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(parse_action(
            "openCuaPermissionOnboarding",
            Some(json!([{ "initialPermission": "camera" }]))
        )
        .is_err());
        assert_eq!(
            parse_action("cancelCuaPermissionOnboarding", Some(json!(["op-1"]))).unwrap(),
            PlatformAction::CancelCuaPermissionOnboarding {
                operation_id: "op-1".to_owned(),
            }
        );
        assert_eq!(
            parse_action("cancelCuaPermissionOnboarding", Some(json!([]))).unwrap_err(),
            "invalid arguments for cancelCuaPermissionOnboarding: missing operationId"
        );
        assert_eq!(
            parse_action("prepareCuaHelperPermissionDrag", None).unwrap(),
            PlatformAction::PrepareCuaHelperPermissionDrag
        );
        assert_eq!(
            parse_action("startCuaHelperPermissionDrag", None).unwrap(),
            PlatformAction::StartCuaHelperPermissionDrag
        );
        assert_eq!(
            parse_action("isLocalDevelopmentRuntime", None).unwrap(),
            PlatformAction::IsLocalDevelopmentRuntime
        );
    }
}
