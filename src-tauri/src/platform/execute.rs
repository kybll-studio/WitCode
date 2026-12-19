//! Executes parsed `PlatformAction`s against Tauri, the OS and native dialogs.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::platform::action::{ActiveTaskSessionUpdate, PlatformAction};
use crate::platform::{
    associations, browser, cua, deeplink, dialogs, editors, emit_platform_event, export, files,
    icons, mcp, microphone, network_capture, notify, open, preinstalled, print, remote, remote_env,
    resource_manager, resource_usage, screenshot, settings, storage, system, telemetry, update,
    web_remote_control, window, PlatformManager,
};

/// The synced Chrome extension directory shared with `BrowserConfig::production`
/// (`{app_data_dir}/browser/chrome-extension`). Read-only: never creates the directory.
pub fn chrome_extension_directory(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join("browser").join("chrome-extension"))
}

/// Honest status for the Chrome extension bridge: no bridge/native host is bundled in this
/// build, so `listening` stays false and `browsers` stays empty, while
/// `extensionDirectory` reports the real directory browser sync writes to. Shared by
/// `getChromeExtensionBridgeStatus` and the initial payload of
/// `onChromeExtensionBridgeStatusChanged` so a subscriber never sees a different state than a
/// direct query.
pub fn chrome_extension_bridge_status_for_dir(directory: &str) -> Value {
    json!({
        "listening": false,
        "extensionDirectory": directory,
        "browsers": [],
    })
}

/// Derives the bridge status from an explicit app data directory without touching the
/// filesystem (testable core of `chrome_extension_bridge_status`).
pub fn chrome_extension_bridge_status_in_data_dir(app_data_dir: Option<&Path>) -> Value {
    match app_data_dir {
        Some(dir) => {
            let directory = dir.join("browser").join("chrome-extension");
            chrome_extension_bridge_status_for_dir(&directory.to_string_lossy())
        }
        None => chrome_extension_bridge_status_for_dir(""),
    }
}

pub fn chrome_extension_bridge_status(app: &AppHandle) -> Value {
    let app_data_dir = app.path().app_data_dir().ok();
    chrome_extension_bridge_status_in_data_dir(app_data_dir.as_deref())
}

pub async fn execute_action(app: &AppHandle, action: PlatformAction) -> Result<Value, String> {
    match action {
        PlatformAction::SelectDirectory => dialogs::select_directory(app).await,
        PlatformAction::SelectDirectories => dialogs::select_directories(app).await,
        PlatformAction::SelectFile => dialogs::select_file(app).await,
        PlatformAction::SelectFiles => dialogs::select_files(app).await,
        PlatformAction::OpenExternal { url } => {
            open::open_external(&url)?;
            Ok(Value::Null)
        }
        PlatformAction::OpenInFileManager { path } => Ok(open::open_in_file_manager(&path)),
        PlatformAction::OpenExternalFile { path } => open::open_external_file(app, &path).await,
        PlatformAction::OpenFeedback => open::open_feedback(app),
        PlatformAction::OpenCommunity => {
            let locale = app.state::<PlatformManager>().current_locale();
            open::open_community(&locale)?;
            Ok(Value::Null)
        }
        PlatformAction::CanOpenCommunity { locale } => {
            Ok(Value::Bool(open::can_open_community(&locale)))
        }
        PlatformAction::GetSystemLanguageTag => Ok(system::get_system_language_tag()),
        PlatformAction::GetSystemLocale => Ok(system::get_system_locale()),
        PlatformAction::GetComputerUsername => Ok(Value::String(get_computer_username())),
        PlatformAction::GetDeviceId => {
            let manager = app.state::<PlatformManager>();
            system::get_device_id(app, &manager).map(Value::String)
        }
        // Tauri webview File objects do not expose a host filesystem path.
        PlatformAction::GetPathForFile => Ok(Value::Null),
        PlatformAction::SetTitleBarTheme { theme } => window::set_title_bar_theme(app, theme),
        PlatformAction::SetApplicationLocale { locale } => {
            let manager = app.state::<PlatformManager>();
            manager.set_locale(&locale)?;
            emit_platform_event(
                app,
                &manager,
                "onApplicationLocaleChanged",
                Value::String(locale),
            );
            Ok(Value::Null)
        }
        PlatformAction::GetDesktopWindowChromeState => window::get_desktop_window_chrome_state(app),
        PlatformAction::GetDesktopZoomLevel => Ok(window::get_desktop_zoom_level(app)),
        // No Electron-style window controls overlay exists in Tauri; callers use safe defaults.
        PlatformAction::GetWindowControlsOverlayMetrics => Ok(Value::Null),
        PlatformAction::ExecuteDesktopCommand { command, payload } => {
            window::execute_desktop_command(app, command, payload.as_deref()).await
        }
        PlatformAction::ShowTaskNotification { payload } => {
            notify::show_task_notification(app, payload)
        }
        PlatformAction::SyncWindowUnreadCount { count } => {
            window::sync_window_unread_count(app, count)
        }
        PlatformAction::GetCloseToTrayCapability => Ok(window::get_close_to_tray_capability(app)),
        PlatformAction::GetUpdateState => {
            let manager = app.state::<PlatformManager>();
            let state = manager.lock().update.state_payload();
            Ok(state)
        }
        PlatformAction::GetAutoUpdatePreferences => Ok(update::get_auto_update_preferences(app)),
        PlatformAction::SetAutoDownloadAndInstallUpdates { enabled } => {
            update::set_auto_download_and_install_updates(app, enabled)
        }
        PlatformAction::SkipUpdateVersion { version } => update::skip_update_version(app, &version),
        PlatformAction::AcknowledgePostUpdateReleaseNotes { version } => {
            update::acknowledge_release_notes(app, &version)
        }
        // No update feed/signature is configured for this build: fail explicitly.
        PlatformAction::DownloadUpdate => Err(update::download_update_error()),
        PlatformAction::CancelUpdateDownload => update::cancel_update_download(app),
        PlatformAction::QuitAndInstallUpdate => update::quit_and_install(app),
        PlatformAction::RegisterOAuthState { registration } => {
            let manager = app.state::<PlatformManager>();
            deeplink::register_oauth_state(&manager, registration);
            Ok(Value::Null)
        }
        PlatformAction::NotifyRendererReady => deeplink::notify_renderer_ready(app),
        PlatformAction::CreateTempTextAttachment { request } => {
            files::create_temp_text_attachment(app, request)
        }
        PlatformAction::MaterializeWorkflowArtifactFile { request } => {
            files::materialize_workflow_artifact_file(app, request)
        }
        PlatformAction::SaveFile { request } => files::save_file(app, request).await,
        PlatformAction::CreateLocalMediaPreviewUrl { path } => {
            files::create_local_media_preview_url(app, &path)
        }
        PlatformAction::ExportLogs => export::export_logs(app),
        PlatformAction::GetChromeExtensionBridgeStatus => {
            // No bridge/native host is bundled (listening stays false), but the extension
            // directory is the real directory shared with BrowserConfig::production.
            Ok(chrome_extension_bridge_status(app))
        }
        PlatformAction::ListSSHConfigAliases => Ok(remote_env::list_ssh_config_aliases(app)),
        PlatformAction::IsDockerAvailable => Ok(Value::Bool(remote_env::is_docker_available())),
        PlatformAction::ListDockerContainers => {
            let containers = remote_env::list_docker_containers()?;
            serde_json::to_value(containers)
                .map_err(|error| format!("failed to serialize Docker containers: {error}"))
        }
        PlatformAction::ListWSLDistros => {
            let distros = remote_env::list_wsl_distros()?;
            serde_json::to_value(distros)
                .map_err(|error| format!("failed to serialize WSL distros: {error}"))
        }
        PlatformAction::GetWitCodeStdioTapDevState => {
            Ok(remote_env::get_witcode_stdio_tap_dev_state(app))
        }
        PlatformAction::GetInstalledEditors { file_path: _ } => {
            Ok(editors::get_installed_editors())
        }
        PlatformAction::OpenInEditor { request } => Ok(editors::open_in_editor(request)),
        // MCP 配置的读写路径与 Host 的 `McpConfigPaths::from_witcode_paths` 同源，
        // 保证保存的文件就是 Host 读取的文件（详见 platform::mcp::McpUserRoots）。
        PlatformAction::LoadMcpFromUserDirectory { request } => mcp::load_user_mcp(&request),
        PlatformAction::SaveMcpToUserDirectory { request } => mcp::save_user_mcp(app, &request),
        PlatformAction::MigrateLegacyCommonMcp { legacy_storage_dir } => Ok(
            mcp::migrate_legacy_common_mcp_for_dir(app, legacy_storage_dir),
        ),
        PlatformAction::SetReplyLanguage { language } => {
            telemetry::set_reply_language(app, &language)
        }
        PlatformAction::SyncAppSettings { patch } => telemetry::sync_app_settings(app, &patch),
        PlatformAction::SyncTelemetryContext { context } => {
            telemetry::sync_telemetry_context(app, &context)
        }
        PlatformAction::SyncWindowTabs { paths } => {
            let manager = app.state::<PlatformManager>();
            manager.lock().window_tabs = settings::dedupe_preserving_order(paths);
            Ok(Value::Null)
        }
        PlatformAction::SyncActiveTaskSession { update } => {
            let manager = app.state::<PlatformManager>();
            match update {
                ActiveTaskSessionUpdate::Set(session_id) => {
                    manager.lock().active_task_session = Some(session_id);
                }
                ActiveTaskSessionUpdate::Clear => {
                    manager.lock().active_task_session = None;
                }
                ActiveTaskSessionUpdate::Ignore => {}
            }
            Ok(Value::Null)
        }
        PlatformAction::ActivateOrSetWorkspace { path } => {
            let manager = app.state::<PlatformManager>();
            let mut inner = manager.lock();
            // Single main window: report `activated: true` when this window already tracks the
            // workspace tab; otherwise register the workspace and report `false`.
            if inner.window_tabs.iter().any(|tab| tab == &path) {
                Ok(json!({ "activated": true }))
            } else {
                inner.window_tabs.push(path);
                Ok(json!({ "activated": false }))
            }
        }
        PlatformAction::SetShortcutRecordingActive { active } => {
            let manager = app.state::<PlatformManager>();
            manager.lock().shortcut_recording_active = active;
            Ok(Value::Null)
        }
        PlatformAction::GetDesktopSessionActivity => {
            let manager = app.state::<PlatformManager>();
            let count = manager.lock().running_sessions.count();
            Ok(json!({ "runningAgentSessionCount": count }))
        }
        PlatformAction::ReportTelemetryEvent { payload } => {
            telemetry::report_telemetry_event(app, &payload)
        }
        PlatformAction::ReportArmsCustomEvent { payload } => {
            telemetry::report_arms_custom_event(app, &payload)
        }
        PlatformAction::GetRendererActionTraceConfig => {
            telemetry::get_renderer_action_trace_config(app)
        }
        PlatformAction::ReportRendererActionTraceBatch { batch } => {
            telemetry::report_renderer_action_trace_batch(app, &batch)
        }
        PlatformAction::ReportLocalTtftBatch { batch } => {
            telemetry::report_local_ttft_batch(app, &batch)
        }
        PlatformAction::ReportRendererHeapSample { sample } => {
            telemetry::report_renderer_heap_sample(app, &sample)
        }
        PlatformAction::ShowExtensionNotification { payload } => {
            notify::show_extension_notification(app, payload)
        }
        PlatformAction::UpdateDataBaseDir { data_base_dir } => {
            settings::update_data_base_dir(app, data_base_dir.as_deref()).await
        }
        // R0 controller backed status (idle serializes to exactly `{"status":"idle"}`).
        PlatformAction::GetWebRemoteControlStatus => {
            web_remote_control::get_web_remote_control_status(app)
        }
        // G8 R2 remote session methods (main-window RemoteSessionManager).
        PlatformAction::ConnectRemote {
            target,
            request_id,
            context,
        } => {
            let runtime = remote::runtime_for(app);
            Ok(runtime.connect_remote(target, request_id, context).await)
        }
        PlatformAction::CancelPendingRemoteConnection { request_id } => {
            let runtime = remote::runtime_for(app);
            runtime.cancel_pending_remote_connection(request_id.as_deref());
            Ok(Value::Null)
        }
        PlatformAction::BindRemoteWorkspaceSessionContext { context } => {
            let runtime = remote::runtime_for(app);
            Ok(runtime.bind_remote_workspace_session_context(&context))
        }
        PlatformAction::DisposeRemoteSession { session_id } => {
            let runtime = remote::runtime_for(app);
            runtime.dispose_remote_session(&session_id).await?;
            Ok(Value::Null)
        }
        PlatformAction::RequestSourceSettingsAttachment { source_server_id } => {
            let runtime = remote::runtime_for(app);
            runtime
                .request_source_settings_attachment(&source_server_id)
                .await
        }
        PlatformAction::StartWebRemoteControl { context } => {
            web_remote_control::start_web_remote_control(app, context).await
        }
        PlatformAction::StopWebRemoteControl => {
            web_remote_control::stop_web_remote_control(app).await
        }
        PlatformAction::NotifyWebRemoteControlAuthStateChanged { change } => {
            web_remote_control::notify_web_remote_control_auth_state_changed(app, change).await
        }
        PlatformAction::SyncWebRemoteControlWorkspaces { workspaces } => {
            web_remote_control::sync_web_remote_control_workspaces(app, &workspaces)
        }
        // G9 desktop capabilities.
        PlatformAction::PrintPageToPdf => print::print_page_to_pdf(app).await,
        PlatformAction::OpenUpdateStatusWindow => update::open_update_status_window(app),
        PlatformAction::MicrophoneEnsureAccess => Ok(json!(microphone::ensure_microphone_access())),
        PlatformAction::MicrophoneResetAccess => Ok(json!(microphone::reset_microphone_access())),
        PlatformAction::MicrophoneOpenSettings { target } => {
            Ok(Value::Bool(microphone::open_microphone_settings(target)))
        }
        PlatformAction::GetPreinstalledToolsState => {
            let manager = app.state::<PlatformManager>();
            Ok(manager.preinstalled_runtime().snapshot())
        }
        PlatformAction::ExecutePreinstalledToolsCommand { command } => {
            let manager = app.state::<PlatformManager>();
            preinstalled::execute_command(&manager.preinstalled_runtime(), command).await
        }
        PlatformAction::OpenCuaPermissionOnboarding { options: _ } => {
            Ok(cua::unsupported_onboarding_result())
        }
        PlatformAction::CancelCuaPermissionOnboarding { operation_id } => {
            Err(cua::cancel_unavailable_error(&operation_id))
        }
        PlatformAction::PrepareCuaHelperPermissionDrag => {
            Ok(cua::unsupported_prepare_drag_result())
        }
        PlatformAction::StartCuaHelperPermissionDrag => Err(cua::start_drag_unavailable_error()),
        PlatformAction::IsLocalDevelopmentRuntime => Ok(Value::Bool(cfg!(debug_assertions))),
        PlatformAction::GetFileApplications { target } => {
            associations::get_file_applications(&target)
        }
        PlatformAction::OpenFileWithApplication {
            application_id,
            target,
        } => associations::open_file_with_application(app, &application_id, &target).await,
        PlatformAction::GetApplicationIcon { locators } => icons::get_application_icon(&locators),
        PlatformAction::CaptureWindowScreenshot => screenshot::capture_window_screenshot(app),
        // Resource manager window + sampling/storage actions.
        PlatformAction::GetResourceUsageSnapshot => resource_usage::get_resource_usage_snapshot(),
        PlatformAction::SetResourceUsageSamplingActive { active } => {
            resource_usage::set_resource_usage_sampling_active(active).map(|_| Value::Null)
        }
        PlatformAction::GetNetworkCaptureSnapshot => {
            network_capture::get_network_capture_snapshot()
        }
        PlatformAction::ClearNetworkCapture => network_capture::clear_network_capture(),
        PlatformAction::OpenResourceManager => resource_manager::open_resource_manager_window(app),
        PlatformAction::StorageStartScan => storage::start_scan(app),
        PlatformAction::StorageCancelScan { job_id } => storage::cancel_scan(app, &job_id),
        PlatformAction::StorageGetSnapshot => storage::get_snapshot(app),
        PlatformAction::StorageClean {
            root_id,
            category_id,
        } => storage::clean(app, &root_id, &category_id),
        PlatformAction::StorageRevealPath { path } => storage::reveal_path(app, &path),
        PlatformAction::Browser(action) => browser::execute(app, action).await,
    }
}

/// 宿主用户名最大展示长度，避免异常环境变量把 UI 撑坏。
const MAX_COMPUTER_USERNAME_CHARS: usize = 128;

fn is_unsafe_username_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

/// 清洗宿主用户名：去掉控制/格式字符，压缩空白并限制长度；无效输入返回空串。
pub fn sanitize_computer_username(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !is_unsafe_username_char(*ch))
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .chars()
        .take(MAX_COMPUTER_USERNAME_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// 按 `USERNAME`（Windows 优先）、`USER`、`LOGNAME` 顺序读取并清洗用户名。
pub fn resolve_computer_username_from_env(lookup: impl Fn(&str) -> Option<String>) -> String {
    for key in ["USERNAME", "USER", "LOGNAME"] {
        if let Some(raw) = lookup(key) {
            let username = sanitize_computer_username(&raw);
            if !username.is_empty() {
                return username;
            }
        }
    }
    String::new()
}

/// 读取当前计算机登录用户名；拿不到时返回空串，由 UI 回退到默认占位。
pub fn get_computer_username() -> String {
    resolve_computer_username_from_env(|key| std::env::var(key).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn computer_username_prefers_username_then_user_then_logname() {
        assert_eq!(
            resolve_computer_username_from_env(env_lookup(&[
                ("USERNAME", "Admin"),
                ("USER", "fallback"),
                ("LOGNAME", "log"),
            ])),
            "Admin"
        );
        assert_eq!(
            resolve_computer_username_from_env(env_lookup(&[
                ("USER", "alice"),
                ("LOGNAME", "log"),
            ])),
            "alice"
        );
        assert_eq!(
            resolve_computer_username_from_env(env_lookup(&[("LOGNAME", "bob")])),
            "bob"
        );
        assert_eq!(
            resolve_computer_username_from_env(env_lookup(&[
                ("USERNAME", "  \r\n\t "),
                ("USER", "alice"),
            ])),
            "alice"
        );
        assert_eq!(resolve_computer_username_from_env(env_lookup(&[])), "");
    }

    #[test]
    fn computer_username_sanitizes_controls_whitespace_and_length() {
        assert_eq!(sanitize_computer_username("  Admin \t\r\n"), "Admin");
        assert_eq!(
            sanitize_computer_username("bad\u{0000}\u{202E}name\n"),
            "badname"
        );
        assert_eq!(sanitize_computer_username("John   Doe"), "John Doe");
        assert_eq!(sanitize_computer_username("\u{200B}\u{FEFF} \n"), "");
        assert_eq!(sanitize_computer_username("张三"), "张三");
        let long = "a".repeat(200);
        assert_eq!(
            sanitize_computer_username(&long),
            "a".repeat(MAX_COMPUTER_USERNAME_CHARS)
        );
    }

    #[test]
    fn get_computer_username_never_returns_control_characters() {
        let username = get_computer_username();
        assert!(!username.chars().any(char::is_control));
        assert_eq!(username, get_computer_username());
    }
}
