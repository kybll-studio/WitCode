//! Channel name constants.
//!
//! Generated from the upstream WitCode v4.2.0 TypeScript source
//! (`packages/shared/src/channels.ts`, commit `82a618d4`); do not edit manually.

/// `(SERVICE_CHANNELS key, channel name)` pairs in upstream source order.
pub const SERVICE_CHANNELS: [(&str, &str); 65] = [
    ("File", "file"),
    ("MediaPreview", "media-preview"),
    ("System", "system"),
    ("Terminal", "terminal"),
    ("Git", "git"),
    ("GitCheckpoint", "git-checkpoint"),
    ("Setting", "setting"),
    ("Credential", "credential"),
    ("CuaPermission", "cua-permission"),
    ("CuaPipSession", "cua-pip-session"),
    ("Broadcast", "broadcast"),
    ("WitCodeTask", "witcode-task"),
    ("WindowController", "window-controller"),
    ("WitCodeAgent", "witcode-agent"),
    ("WitCodeSession", "witcode-session"),
    ("Project", "project"),
    ("ManagedWorktrees", "managed-worktrees"),
    ("ManagedWorktreeInventory", "managed-worktree-inventory"),
    ("TaskGroups", "task-groups"),
    ("RemoteProjects", "remote-projects"),
    ("WindowProject", "window-project"),
    ("WindowRemoteProjects", "window-remote-projects"),
    ("WindowProjectChanges", "window-project-changes"),
    ("ConversationShare", "conversation-share"),
    ("FileWatcher", "file-watcher"),
    ("OAuth", "oauth"),
    ("ProviderSettings", "provider-settings"),
    ("ModelSelection", "model-selection"),
    ("ProviderProvisioningTarget", "provider-provisioning-target"),
    ("SourceServerWorkspace", "source-server-workspace"),
    ("SourceServerManagement", "source-server-management"),
    ("DeviceSyncState", "device-sync-state"),
    ("ProviderProvisioningStatus", "provider-provisioning-status"),
    ("Extensions", "extensions"),
    ("ExtensionViews", "extension-views"),
    ("ExtensionGrants", "extension-grants"),
    ("UsageStats", "usage-stats"),
    ("CodingPlanSubscription", "coding-plan-subscription"),
    ("ClientConfig", "client-config"),
    ("ClientScenes", "client-scenes"),
    ("CloudContent", "cloud-content"),
    ("MarketingTouch", "marketing-touch"),
    ("VoiceInput", "voice-input"),
    ("Skills", "skills"),
    ("SkillSync", "skill-sync"),
    ("McpSync", "mcp-sync"),
    ("PluginSync", "plugin-sync"),
    ("UserConfigSync", "user-config-sync"),
    ("Plugins", "plugins"),
    ("PluginManagement", "plugin-management"),
    ("PluginUiBridge", "plugin-ui-bridge"),
    ("PluginUiSampling", "plugin-ui-sampling"),
    ("PluginUiAppTools", "plugin-ui-app-tools"),
    ("Subagents", "subagents"),
    ("Commands", "commands"),
    ("Hooks", "hooks"),
    ("Memory", "memory"),
    ("OutputStyle", "output-style"),
    ("SettingsSync", "settings-sync"),
    ("Bots", "bots"),
    ("Feedback", "feedback"),
    ("PromptAttachmentTransfer", "prompt-attachment-transfer"),
    ("OffPeakTask", "off-peak-task"),
    ("HighspeedCard", "highspeed-card"),
    ("OnboardingRecord", "onboarding-record"),
];

/// Generated channel name constants (values of upstream `SERVICE_CHANNELS`).
pub mod service_channels {
    /// `File`
    pub const FILE: &str = "file";
    /// `MediaPreview`
    pub const MEDIA_PREVIEW: &str = "media-preview";
    /// `System`
    pub const SYSTEM: &str = "system";
    /// `Terminal`
    pub const TERMINAL: &str = "terminal";
    /// `Git`
    pub const GIT: &str = "git";
    /// `GitCheckpoint`
    pub const GIT_CHECKPOINT: &str = "git-checkpoint";
    /// `Setting`
    pub const SETTING: &str = "setting";
    /// `Credential`
    pub const CREDENTIAL: &str = "credential";
    /// `CuaPermission`
    pub const CUA_PERMISSION: &str = "cua-permission";
    /// `CuaPipSession`
    pub const CUA_PIP_SESSION: &str = "cua-pip-session";
    /// `Broadcast`
    pub const BROADCAST: &str = "broadcast";
    /// `WitCodeTask`
    pub const WITCODE_TASK: &str = "witcode-task";
    /// `WindowController`
    pub const WINDOW_CONTROLLER: &str = "window-controller";
    /// `WitCodeAgent`
    pub const WITCODE_AGENT: &str = "witcode-agent";
    /// `WitCodeSession`
    pub const WITCODE_SESSION: &str = "witcode-session";
    /// `Project`
    pub const PROJECT: &str = "project";
    /// `ManagedWorktrees`
    pub const MANAGED_WORKTREES: &str = "managed-worktrees";
    /// `ManagedWorktreeInventory`
    pub const MANAGED_WORKTREE_INVENTORY: &str = "managed-worktree-inventory";
    /// `TaskGroups`
    pub const TASK_GROUPS: &str = "task-groups";
    /// `RemoteProjects`
    pub const REMOTE_PROJECTS: &str = "remote-projects";
    /// `WindowProject`
    pub const WINDOW_PROJECT: &str = "window-project";
    /// `WindowRemoteProjects`
    pub const WINDOW_REMOTE_PROJECTS: &str = "window-remote-projects";
    /// `WindowProjectChanges`
    pub const WINDOW_PROJECT_CHANGES: &str = "window-project-changes";
    /// `ConversationShare`
    pub const CONVERSATION_SHARE: &str = "conversation-share";
    /// `FileWatcher`
    pub const FILE_WATCHER: &str = "file-watcher";
    /// `OAuth`
    pub const O_AUTH: &str = "oauth";
    /// `ProviderSettings`
    pub const PROVIDER_SETTINGS: &str = "provider-settings";
    /// `ModelSelection`
    pub const MODEL_SELECTION: &str = "model-selection";
    /// `ProviderProvisioningTarget`
    pub const PROVIDER_PROVISIONING_TARGET: &str = "provider-provisioning-target";
    /// `SourceServerWorkspace`
    pub const SOURCE_SERVER_WORKSPACE: &str = "source-server-workspace";
    /// `SourceServerManagement`
    pub const SOURCE_SERVER_MANAGEMENT: &str = "source-server-management";
    /// `DeviceSyncState`
    pub const DEVICE_SYNC_STATE: &str = "device-sync-state";
    /// `ProviderProvisioningStatus`
    pub const PROVIDER_PROVISIONING_STATUS: &str = "provider-provisioning-status";
    /// `Extensions`
    pub const EXTENSIONS: &str = "extensions";
    /// `ExtensionViews`
    pub const EXTENSION_VIEWS: &str = "extension-views";
    /// `ExtensionGrants`
    pub const EXTENSION_GRANTS: &str = "extension-grants";
    /// `UsageStats`
    pub const USAGE_STATS: &str = "usage-stats";
    /// `CodingPlanSubscription`
    pub const CODING_PLAN_SUBSCRIPTION: &str = "coding-plan-subscription";
    /// `ClientConfig`
    pub const CLIENT_CONFIG: &str = "client-config";
    /// `ClientScenes`
    pub const CLIENT_SCENES: &str = "client-scenes";
    /// `CloudContent`
    pub const CLOUD_CONTENT: &str = "cloud-content";
    /// `MarketingTouch`
    pub const MARKETING_TOUCH: &str = "marketing-touch";
    /// `VoiceInput`
    pub const VOICE_INPUT: &str = "voice-input";
    /// `Skills`
    pub const SKILLS: &str = "skills";
    /// `SkillSync`
    pub const SKILL_SYNC: &str = "skill-sync";
    /// `McpSync`
    pub const MCP_SYNC: &str = "mcp-sync";
    /// `PluginSync`
    pub const PLUGIN_SYNC: &str = "plugin-sync";
    /// `UserConfigSync`
    pub const USER_CONFIG_SYNC: &str = "user-config-sync";
    /// `Plugins`
    pub const PLUGINS: &str = "plugins";
    /// `PluginManagement`
    pub const PLUGIN_MANAGEMENT: &str = "plugin-management";
    /// `PluginUiBridge`
    pub const PLUGIN_UI_BRIDGE: &str = "plugin-ui-bridge";
    /// `PluginUiSampling`
    pub const PLUGIN_UI_SAMPLING: &str = "plugin-ui-sampling";
    /// `PluginUiAppTools`
    pub const PLUGIN_UI_APP_TOOLS: &str = "plugin-ui-app-tools";
    /// `Subagents`
    pub const SUBAGENTS: &str = "subagents";
    /// `Commands`
    pub const COMMANDS: &str = "commands";
    /// `Hooks`
    pub const HOOKS: &str = "hooks";
    /// `Memory`
    pub const MEMORY: &str = "memory";
    /// `OutputStyle`
    pub const OUTPUT_STYLE: &str = "output-style";
    /// `SettingsSync`
    pub const SETTINGS_SYNC: &str = "settings-sync";
    /// `Bots`
    pub const BOTS: &str = "bots";
    /// `Feedback`
    pub const FEEDBACK: &str = "feedback";
    /// `PromptAttachmentTransfer`
    pub const PROMPT_ATTACHMENT_TRANSFER: &str = "prompt-attachment-transfer";
    /// `OffPeakTask`
    pub const OFF_PEAK_TASK: &str = "off-peak-task";
    /// `HighspeedCard`
    pub const HIGHSPEED_CARD: &str = "highspeed-card";
    /// `OnboardingRecord`
    pub const ONBOARDING_RECORD: &str = "onboarding-record";
}

/// `(PLATFORM_CHANNELS key, channel name)` pairs in upstream source order.
pub const PLATFORM_CHANNELS: [(&str, &str); 177] = [
    (
        "ExecutePreinstalledToolsCommand",
        "witcode:preinstalled-tools:command",
    ),
    (
        "GetPreinstalledToolsState",
        "witcode:preinstalled-tools:get-state",
    ),
    ("PreinstalledToolsState", "witcode:preinstalled-tools:state"),
    ("PluginSandboxDispose", "witcode:plugin-sandbox-dispose"),
    (
        "PluginSandboxCopyImage",
        "witcode:plugin-sandbox-copy-image",
    ),
    (
        "PluginSandboxExecutionActive",
        "witcode:plugin-sandbox-execution-active",
    ),
    (
        "PluginSandboxConsumeUserGesture",
        "witcode:plugin-sandbox-consume-user-gesture",
    ),
    (
        "PluginSandboxOwnerWebContentsId",
        "witcode:plugin-sandbox-owner-web-contents-id",
    ),
    ("SelectDirectory", "witcode:select-directory"),
    ("UpdateDataBaseDir", "witcode:update-data-base-dir"),
    ("SelectDirectories", "witcode:select-directories"),
    ("SelectFile", "witcode:select-file"),
    ("SelectFiles", "witcode:select-files"),
    (
        "CreateTempTextAttachment",
        "witcode:create-temp-text-attachment",
    ),
    (
        "MaterializeWorkflowArtifactFile",
        "witcode:materialize-workflow-artifact-file",
    ),
    ("SaveFile", "witcode:save-file"),
    ("PrintToPdf", "witcode:print-to-pdf"),
    ("MicrophoneAccess", "witcode:microphone-access"),
    ("ResetMicrophoneAccess", "witcode:reset-microphone-access"),
    ("OpenMicrophoneSettings", "witcode:open-microphone-settings"),
    (
        "CaptureBrowserGuestPage",
        "witcode:capture-browser-guest-page",
    ),
    ("RemoteConnectionLog", "witcode:remote-connection-log"),
    ("RemoteSessionClosed", "witcode:remote-session-closed"),
    (
        "RemoteSessionReconnected",
        "witcode:remote-session-reconnected",
    ),
    (
        "ActivateOrSetWorkspace",
        "witcode:activate-or-set-workspace",
    ),
    ("ConnectRemote", "witcode:connect-remote"),
    (
        "RequestSourceSettingsAttachment",
        "witcode:request-source-settings-attachment",
    ),
    (
        "CancelPendingRemoteConnection",
        "witcode:cancel-pending-remote-connection",
    ),
    (
        "BindRemoteWorkspaceSessionContext",
        "witcode:bind-remote-workspace-session-context",
    ),
    ("StartWebRemoteControl", "witcode:start-web-remote-control"),
    ("StopWebRemoteControl", "witcode:stop-web-remote-control"),
    (
        "GetWebRemoteControlStatus",
        "witcode:get-web-remote-control-status",
    ),
    (
        "WebRemoteControlAuthStateChanged",
        "witcode:web-remote-control-auth-state-changed",
    ),
    (
        "WebRemoteControlStatusChanged",
        "witcode:web-remote-control-status-changed",
    ),
    ("DisposeRemoteSession", "witcode:dispose-remote-session"),
    ("IsDockerAvailable", "witcode:is-docker-available"),
    ("ListWSLDistros", "witcode:list-wsl-distros"),
    ("ListDockerContainers", "witcode:list-docker-containers"),
    ("ListSSHConfigAliases", "witcode:list-ssh-config-aliases"),
    (
        "LoadMcpFromUserDirectory",
        "witcode:load-mcp-from-user-directory",
    ),
    (
        "SaveMcpToUserDirectory",
        "witcode:save-mcp-to-user-directory",
    ),
    (
        "GetCloseToTrayCapability",
        "witcode:get-close-to-tray-capability",
    ),
    ("Log", "witcode:log"),
    ("SyncWindowTabs", "witcode:sync-window-tabs"),
    (
        "SyncWebRemoteControlWorkspaces",
        "witcode:sync-web-remote-control-workspaces",
    ),
    (
        "WebRemoteControlReconnectWorkspace",
        "witcode:web-remote-control-reconnect-workspace",
    ),
    (
        "WebRemoteControlRendererAction",
        "witcode:web-remote-control-renderer-action",
    ),
    ("SyncWindowUnreadCount", "witcode:sync-window-unread-count"),
    ("SyncActiveTaskSession", "witcode:sync-active-task-session"),
    ("SyncAppSettings", "witcode:sync-app-settings"),
    (
        "SetShortcutRecordingActive",
        "witcode:set-shortcut-recording-active",
    ),
    ("FocusTab", "witcode:focus-tab"),
    ("NewTab", "witcode:new-tab"),
    (
        "CloseActiveContextRequest",
        "witcode:close-active-context-request",
    ),
    ("OpenBrowserUrl", "witcode:open-browser-url"),
    (
        "EmbeddedBrowserPermissionPrompt",
        "witcode:embedded-browser-permission-prompt",
    ),
    (
        "EmbeddedBrowserPermissionResolve",
        "witcode:embedded-browser-permission-resolve",
    ),
    ("BrowserViewReady", "witcode:browser-view-ready"),
    ("BrowserViewOperation", "witcode:browser-view-operation"),
    ("BrowserViewVisibility", "witcode:browser-view-visibility"),
    (
        "BrowserViewViewportChanged",
        "witcode:browser-view-viewport-changed",
    ),
    (
        "BrowserViewScreenshotSurfacePrepare",
        "witcode:browser-view-screenshot-surface-prepare",
    ),
    (
        "BrowserViewScreenshotSurfaceReady",
        "witcode:browser-view-screenshot-surface-ready",
    ),
    (
        "BrowserViewScreenshotSurfaceRelease",
        "witcode:browser-view-screenshot-surface-release",
    ),
    ("BrowserViewCloseTab", "witcode:browser-view-close-tab"),
    ("BrowserViewSuspend", "witcode:browser-view-suspend"),
    ("BrowserViewRestore", "witcode:browser-view-restore"),
    ("NewTask", "witcode:new-task"),
    ("OpenWorkspace", "witcode:open-workspace"),
    ("OpenWorkspacePath", "witcode:open-workspace-path"),
    ("OpenAttachmentPaths", "witcode:open-attachment-paths"),
    ("OpenFeedbackDialog", "witcode:open-feedback-dialog"),
    ("OpenTicketsPanel", "witcode:open-tickets-panel"),
    (
        "WindowFullscreenChanged",
        "witcode:window-fullscreen-changed",
    ),
    (
        "GetDesktopWindowChromeState",
        "witcode:get-desktop-window-chrome-state",
    ),
    (
        "DesktopWindowChromeStateChanged",
        "witcode:desktop-window-chrome-state-changed",
    ),
    (
        "WindowControlsOverlayChanged",
        "witcode:window-controls-overlay-changed",
    ),
    (
        "WindowControlsOverlayReady",
        "witcode:window-controls-overlay-ready",
    ),
    (
        "GetResourceUsageSnapshot",
        "witcode:get-resource-usage-snapshot",
    ),
    (
        "SetResourceUsageSamplingActive",
        "witcode:set-resource-usage-sampling-active",
    ),
    (
        "GetNetworkCaptureSnapshot",
        "witcode:get-network-capture-snapshot",
    ),
    ("ClearNetworkCapture", "witcode:clear-network-capture"),
    ("OpenResourceManager", "witcode:open-resource-manager"),
    ("StorageStartScan", "witcode:storage-start-scan"),
    ("StorageCancelScan", "witcode:storage-cancel-scan"),
    ("StorageGetSnapshot", "witcode:storage-get-snapshot"),
    ("StorageClean", "witcode:storage-clean"),
    ("StorageRevealPath", "witcode:storage-reveal-path"),
    ("StorageScanProgress", "witcode:storage-scan-progress"),
    ("OpenExternal", "witcode:open-external"),
    ("CanOpenCommunity", "witcode:can-open-community"),
    ("OpenInFileManager", "witcode:open-in-file-manager"),
    ("OpenExternalFile", "witcode:open-external-file"),
    (
        "OpenCuaPermissionOnboarding",
        "witcode:open-cua-permission-onboarding",
    ),
    (
        "CancelCuaPermissionOnboarding",
        "witcode:cancel-cua-permission-onboarding",
    ),
    (
        "PrepareCuaHelperPermissionDrag",
        "witcode:prepare-cua-helper-permission-drag",
    ),
    (
        "StartCuaHelperPermissionDrag",
        "witcode:start-cua-helper-permission-drag",
    ),
    (
        "NotifyCuaHelperPermissionDragEnded",
        "witcode:notify-cua-helper-permission-drag-ended",
    ),
    ("OAuthRegisterState", "witcode:oauth-register-state"),
    ("OAuthCallback", "witcode:oauth-callback"),
    ("PaymentCallback", "witcode:payment-callback"),
    ("ShareImport", "witcode:share-import"),
    ("OAuthCallbackHandled", "witcode:oauth-callback-handled"),
    ("RendererReady", "witcode:renderer-ready"),
    ("SyncTelemetryContext", "witcode:sync-telemetry-context"),
    ("ReportTelemetryEvent", "witcode:report-telemetry-event"),
    ("ReportArmsCustomEvent", "witcode:report-arms-custom-event"),
    (
        "GetRendererActionTraceConfig",
        "witcode:get-renderer-action-trace-config",
    ),
    (
        "RendererActionTraceConfigChanged",
        "witcode:renderer-action-trace-config-changed",
    ),
    (
        "ReportRendererActionTraceBatch",
        "witcode:report-renderer-action-trace-batch",
    ),
    (
        "ReportRendererHeapSample",
        "witcode:report-renderer-heap-sample",
    ),
    ("ReportLocalTtftBatch", "witcode:report-local-ttft-batch"),
    (
        "ReadFinalArmsCustomEventsE2E",
        "witcode:e2e:read-final-arms-custom-events",
    ),
    (
        "ClearFinalArmsCustomEventsE2E",
        "witcode:e2e:clear-final-arms-custom-events",
    ),
    (
        "ConfigureFinalArmsCustomEventsE2E",
        "witcode:e2e:configure-final-arms-custom-events",
    ),
    ("ShowTaskNotification", "witcode:show-task-notification"),
    ("TaskNotificationSound", "witcode:task-notification-sound"),
    ("TaskNotificationClick", "witcode:task-notification-click"),
    (
        "ShowExtensionNotification",
        "witcode:show-extension-notification",
    ),
    (
        "ExtensionNotificationClick",
        "witcode:extension-notification-click",
    ),
    ("ExportLogs", "witcode:export-logs"),
    (
        "CaptureWindowScreenshot",
        "witcode:capture-window-screenshot",
    ),
    (
        "BrowserViewAttachGuest",
        "witcode:browser-view-attach-guest",
    ),
    ("BrowserViewLoadUrl", "witcode:browser-view-load-url"),
    (
        "BrowserPreviewSourceUrl",
        "witcode:browser-preview-source-url",
    ),
    (
        "BrowserViewDownloadStarted",
        "witcode:browser-view-download-started",
    ),
    (
        "BrowserViewDetachGuest",
        "witcode:browser-view-detach-guest",
    ),
    (
        "BrowserViewCloseTabFromRenderer",
        "witcode:browser-view-close-tab-from-renderer",
    ),
    (
        "BrowserViewReportResidency",
        "witcode:browser-view-report-residency",
    ),
    (
        "BrowserViewPromoteDraftTabs",
        "witcode:browser-view-promote-draft-tabs",
    ),
    (
        "BrowserViewSuspendReady",
        "witcode:browser-view-suspend-ready",
    ),
    (
        "BrowserViewEnsureResident",
        "witcode:browser-view-ensure-resident",
    ),
    (
        "BrowserViewRestoreTabs",
        "witcode:browser-view-restore-tabs",
    ),
    (
        "BrowserViewUpdateViewport",
        "witcode:browser-view-update-viewport",
    ),
    (
        "EmbeddedBrowserJavaScriptDialog",
        "witcode:embedded-browser-javascript-dialog",
    ),
    (
        "ImportChromeBrowserData",
        "witcode:import-chrome-browser-data",
    ),
    (
        "ClearEmbeddedBrowserData",
        "witcode:clear-embedded-browser-data",
    ),
    (
        "GetChromeExtensionBridgeStatus",
        "witcode:get-chrome-extension-bridge-status",
    ),
    (
        "ChromeExtensionBridgeStatusChanged",
        "witcode:chrome-extension-bridge-status-changed",
    ),
    (
        "OpenChromeExtensionDirectory",
        "witcode:open-chrome-extension-directory",
    ),
    (
        "OpenBrowserExtensionsPage",
        "witcode:open-browser-extensions-page",
    ),
    (
        "GetEmbeddedBrowserSitePermissions",
        "witcode:get-embedded-browser-site-permissions",
    ),
    (
        "SetEmbeddedBrowserSitePermission",
        "witcode:set-embedded-browser-site-permission",
    ),
    (
        "ClearEmbeddedBrowserSitePermissions",
        "witcode:clear-embedded-browser-site-permissions",
    ),
    (
        "ResetEmbeddedBrowserSitePermission",
        "witcode:reset-embedded-browser-site-permission",
    ),
    ("UpdateReady", "witcode:update-ready"),
    ("UpdateCheckResult", "witcode:update-check-result"),
    ("UpdateStateChanged", "witcode:update-state-changed"),
    ("GetUpdateState", "witcode:get-update-state"),
    ("DownloadUpdate", "witcode:download-update"),
    ("CancelUpdateDownload", "witcode:cancel-update-download"),
    (
        "OpenUpdateStatusWindow",
        "witcode:open-update-status-window",
    ),
    (
        "GetAutoUpdatePreferences",
        "witcode:get-auto-update-preferences",
    ),
    (
        "SetAutoDownloadAndInstallUpdates",
        "witcode:set-auto-download-and-install-updates",
    ),
    (
        "GetDesktopSessionActivity",
        "witcode:get-desktop-session-activity",
    ),
    ("GetDesktopZoomLevel", "witcode:get-desktop-zoom-level"),
    (
        "DesktopZoomLevelChanged",
        "witcode:desktop-zoom-level-changed",
    ),
    (
        "GetWitCodeStdioTapDevState",
        "witcode:get-witcode-stdio-tap-dev-state",
    ),
    ("SettingsChanged", "witcode:settings-changed"),
    (
        "ApplicationLocaleChanged",
        "witcode:application-locale-changed",
    ),
    ("GetSystemLocale", "witcode:get-system-locale"),
    ("GetSystemLanguageTag", "witcode:get-system-language-tag"),
    (
        "PostUpdateReleaseNotes",
        "witcode:post-update-release-notes",
    ),
    (
        "AcknowledgePostUpdateReleaseNotes",
        "witcode:ack-post-update-release-notes",
    ),
    ("SkipUpdateVersion", "witcode:skip-update-version"),
    ("QuitAndInstallUpdate", "witcode:quit-and-install-update"),
    ("GetInstalledEditors", "witcode:get-installed-editors"),
    ("GetFileApplications", "witcode:get-file-applications"),
    (
        "OpenFileWithApplication",
        "witcode:open-file-with-application",
    ),
    ("GetApplicationIcon", "witcode:get-application-icon"),
    ("OpenInEditor", "witcode:open-in-editor"),
    ("ExecuteDesktopCommand", "witcode:execute-desktop-command"),
    ("SetApplicationLocale", "witcode:set-application-locale"),
    ("SetReplyLanguage", "witcode:set-reply-language"),
    ("SetTitleBarTheme", "witcode:set-title-bar-theme"),
    (
        "MigrateLegacyCommonMcp",
        "witcode:migrate-legacy-common-mcp",
    ),
    ("GetDeviceId", "witcode:get-device-id"),
];

/// Generated channel name constants (values of upstream `PLATFORM_CHANNELS`).
pub mod platform_channels {
    /// `ExecutePreinstalledToolsCommand`
    pub const EXECUTE_PREINSTALLED_TOOLS_COMMAND: &str = "witcode:preinstalled-tools:command";
    /// `GetPreinstalledToolsState`
    pub const GET_PREINSTALLED_TOOLS_STATE: &str = "witcode:preinstalled-tools:get-state";
    /// `PreinstalledToolsState`
    pub const PREINSTALLED_TOOLS_STATE: &str = "witcode:preinstalled-tools:state";
    /// `PluginSandboxDispose`
    pub const PLUGIN_SANDBOX_DISPOSE: &str = "witcode:plugin-sandbox-dispose";
    /// `PluginSandboxCopyImage`
    pub const PLUGIN_SANDBOX_COPY_IMAGE: &str = "witcode:plugin-sandbox-copy-image";
    /// `PluginSandboxExecutionActive`
    pub const PLUGIN_SANDBOX_EXECUTION_ACTIVE: &str = "witcode:plugin-sandbox-execution-active";
    /// `PluginSandboxConsumeUserGesture`
    pub const PLUGIN_SANDBOX_CONSUME_USER_GESTURE: &str =
        "witcode:plugin-sandbox-consume-user-gesture";
    /// `PluginSandboxOwnerWebContentsId`
    pub const PLUGIN_SANDBOX_OWNER_WEB_CONTENTS_ID: &str =
        "witcode:plugin-sandbox-owner-web-contents-id";
    /// `SelectDirectory`
    pub const SELECT_DIRECTORY: &str = "witcode:select-directory";
    /// `UpdateDataBaseDir`
    pub const UPDATE_DATA_BASE_DIR: &str = "witcode:update-data-base-dir";
    /// `SelectDirectories`
    pub const SELECT_DIRECTORIES: &str = "witcode:select-directories";
    /// `SelectFile`
    pub const SELECT_FILE: &str = "witcode:select-file";
    /// `SelectFiles`
    pub const SELECT_FILES: &str = "witcode:select-files";
    /// `CreateTempTextAttachment`
    pub const CREATE_TEMP_TEXT_ATTACHMENT: &str = "witcode:create-temp-text-attachment";
    /// `MaterializeWorkflowArtifactFile`
    pub const MATERIALIZE_WORKFLOW_ARTIFACT_FILE: &str =
        "witcode:materialize-workflow-artifact-file";
    /// `SaveFile`
    pub const SAVE_FILE: &str = "witcode:save-file";
    /// `PrintToPdf`
    pub const PRINT_TO_PDF: &str = "witcode:print-to-pdf";
    /// `MicrophoneAccess`
    pub const MICROPHONE_ACCESS: &str = "witcode:microphone-access";
    /// `ResetMicrophoneAccess`
    pub const RESET_MICROPHONE_ACCESS: &str = "witcode:reset-microphone-access";
    /// `OpenMicrophoneSettings`
    pub const OPEN_MICROPHONE_SETTINGS: &str = "witcode:open-microphone-settings";
    /// `CaptureBrowserGuestPage`
    pub const CAPTURE_BROWSER_GUEST_PAGE: &str = "witcode:capture-browser-guest-page";
    /// `RemoteConnectionLog`
    pub const REMOTE_CONNECTION_LOG: &str = "witcode:remote-connection-log";
    /// `RemoteSessionClosed`
    pub const REMOTE_SESSION_CLOSED: &str = "witcode:remote-session-closed";
    /// `RemoteSessionReconnected`
    pub const REMOTE_SESSION_RECONNECTED: &str = "witcode:remote-session-reconnected";
    /// `ActivateOrSetWorkspace`
    pub const ACTIVATE_OR_SET_WORKSPACE: &str = "witcode:activate-or-set-workspace";
    /// `ConnectRemote`
    pub const CONNECT_REMOTE: &str = "witcode:connect-remote";
    /// `RequestSourceSettingsAttachment`
    pub const REQUEST_SOURCE_SETTINGS_ATTACHMENT: &str =
        "witcode:request-source-settings-attachment";
    /// `CancelPendingRemoteConnection`
    pub const CANCEL_PENDING_REMOTE_CONNECTION: &str = "witcode:cancel-pending-remote-connection";
    /// `BindRemoteWorkspaceSessionContext`
    pub const BIND_REMOTE_WORKSPACE_SESSION_CONTEXT: &str =
        "witcode:bind-remote-workspace-session-context";
    /// `StartWebRemoteControl`
    pub const START_WEB_REMOTE_CONTROL: &str = "witcode:start-web-remote-control";
    /// `StopWebRemoteControl`
    pub const STOP_WEB_REMOTE_CONTROL: &str = "witcode:stop-web-remote-control";
    /// `GetWebRemoteControlStatus`
    pub const GET_WEB_REMOTE_CONTROL_STATUS: &str = "witcode:get-web-remote-control-status";
    /// `WebRemoteControlAuthStateChanged`
    pub const WEB_REMOTE_CONTROL_AUTH_STATE_CHANGED: &str =
        "witcode:web-remote-control-auth-state-changed";
    /// `WebRemoteControlStatusChanged`
    pub const WEB_REMOTE_CONTROL_STATUS_CHANGED: &str = "witcode:web-remote-control-status-changed";
    /// `DisposeRemoteSession`
    pub const DISPOSE_REMOTE_SESSION: &str = "witcode:dispose-remote-session";
    /// `IsDockerAvailable`
    pub const IS_DOCKER_AVAILABLE: &str = "witcode:is-docker-available";
    /// `ListWSLDistros`
    pub const LIST_WSL_DISTROS: &str = "witcode:list-wsl-distros";
    /// `ListDockerContainers`
    pub const LIST_DOCKER_CONTAINERS: &str = "witcode:list-docker-containers";
    /// `ListSSHConfigAliases`
    pub const LIST_SSH_CONFIG_ALIASES: &str = "witcode:list-ssh-config-aliases";
    /// `LoadMcpFromUserDirectory`
    pub const LOAD_MCP_FROM_USER_DIRECTORY: &str = "witcode:load-mcp-from-user-directory";
    /// `SaveMcpToUserDirectory`
    pub const SAVE_MCP_TO_USER_DIRECTORY: &str = "witcode:save-mcp-to-user-directory";
    /// `GetCloseToTrayCapability`
    pub const GET_CLOSE_TO_TRAY_CAPABILITY: &str = "witcode:get-close-to-tray-capability";
    /// `Log`
    pub const LOG: &str = "witcode:log";
    /// `SyncWindowTabs`
    pub const SYNC_WINDOW_TABS: &str = "witcode:sync-window-tabs";
    /// `SyncWebRemoteControlWorkspaces`
    pub const SYNC_WEB_REMOTE_CONTROL_WORKSPACES: &str =
        "witcode:sync-web-remote-control-workspaces";
    /// `WebRemoteControlReconnectWorkspace`
    pub const WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE: &str =
        "witcode:web-remote-control-reconnect-workspace";
    /// `WebRemoteControlRendererAction`
    pub const WEB_REMOTE_CONTROL_RENDERER_ACTION: &str =
        "witcode:web-remote-control-renderer-action";
    /// `SyncWindowUnreadCount`
    pub const SYNC_WINDOW_UNREAD_COUNT: &str = "witcode:sync-window-unread-count";
    /// `SyncActiveTaskSession`
    pub const SYNC_ACTIVE_TASK_SESSION: &str = "witcode:sync-active-task-session";
    /// `SyncAppSettings`
    pub const SYNC_APP_SETTINGS: &str = "witcode:sync-app-settings";
    /// `SetShortcutRecordingActive`
    pub const SET_SHORTCUT_RECORDING_ACTIVE: &str = "witcode:set-shortcut-recording-active";
    /// `FocusTab`
    pub const FOCUS_TAB: &str = "witcode:focus-tab";
    /// `NewTab`
    pub const NEW_TAB: &str = "witcode:new-tab";
    /// `CloseActiveContextRequest`
    pub const CLOSE_ACTIVE_CONTEXT_REQUEST: &str = "witcode:close-active-context-request";
    /// `OpenBrowserUrl`
    pub const OPEN_BROWSER_URL: &str = "witcode:open-browser-url";
    /// `EmbeddedBrowserPermissionPrompt`
    pub const EMBEDDED_BROWSER_PERMISSION_PROMPT: &str =
        "witcode:embedded-browser-permission-prompt";
    /// `EmbeddedBrowserPermissionResolve`
    pub const EMBEDDED_BROWSER_PERMISSION_RESOLVE: &str =
        "witcode:embedded-browser-permission-resolve";
    /// `BrowserViewReady`
    pub const BROWSER_VIEW_READY: &str = "witcode:browser-view-ready";
    /// `BrowserViewOperation`
    pub const BROWSER_VIEW_OPERATION: &str = "witcode:browser-view-operation";
    /// `BrowserViewVisibility`
    pub const BROWSER_VIEW_VISIBILITY: &str = "witcode:browser-view-visibility";
    /// `BrowserViewViewportChanged`
    pub const BROWSER_VIEW_VIEWPORT_CHANGED: &str = "witcode:browser-view-viewport-changed";
    /// `BrowserViewScreenshotSurfacePrepare`
    pub const BROWSER_VIEW_SCREENSHOT_SURFACE_PREPARE: &str =
        "witcode:browser-view-screenshot-surface-prepare";
    /// `BrowserViewScreenshotSurfaceReady`
    pub const BROWSER_VIEW_SCREENSHOT_SURFACE_READY: &str =
        "witcode:browser-view-screenshot-surface-ready";
    /// `BrowserViewScreenshotSurfaceRelease`
    pub const BROWSER_VIEW_SCREENSHOT_SURFACE_RELEASE: &str =
        "witcode:browser-view-screenshot-surface-release";
    /// `BrowserViewCloseTab`
    pub const BROWSER_VIEW_CLOSE_TAB: &str = "witcode:browser-view-close-tab";
    /// `BrowserViewSuspend`
    pub const BROWSER_VIEW_SUSPEND: &str = "witcode:browser-view-suspend";
    /// `BrowserViewRestore`
    pub const BROWSER_VIEW_RESTORE: &str = "witcode:browser-view-restore";
    /// `NewTask`
    pub const NEW_TASK: &str = "witcode:new-task";
    /// `OpenWorkspace`
    pub const OPEN_WORKSPACE: &str = "witcode:open-workspace";
    /// `OpenWorkspacePath`
    pub const OPEN_WORKSPACE_PATH: &str = "witcode:open-workspace-path";
    /// `OpenAttachmentPaths`
    pub const OPEN_ATTACHMENT_PATHS: &str = "witcode:open-attachment-paths";
    /// `OpenFeedbackDialog`
    pub const OPEN_FEEDBACK_DIALOG: &str = "witcode:open-feedback-dialog";
    /// `OpenTicketsPanel`
    pub const OPEN_TICKETS_PANEL: &str = "witcode:open-tickets-panel";
    /// `WindowFullscreenChanged`
    pub const WINDOW_FULLSCREEN_CHANGED: &str = "witcode:window-fullscreen-changed";
    /// `GetDesktopWindowChromeState`
    pub const GET_DESKTOP_WINDOW_CHROME_STATE: &str = "witcode:get-desktop-window-chrome-state";
    /// `DesktopWindowChromeStateChanged`
    pub const DESKTOP_WINDOW_CHROME_STATE_CHANGED: &str =
        "witcode:desktop-window-chrome-state-changed";
    /// `WindowControlsOverlayChanged`
    pub const WINDOW_CONTROLS_OVERLAY_CHANGED: &str = "witcode:window-controls-overlay-changed";
    /// `WindowControlsOverlayReady`
    pub const WINDOW_CONTROLS_OVERLAY_READY: &str = "witcode:window-controls-overlay-ready";
    /// `GetResourceUsageSnapshot`
    pub const GET_RESOURCE_USAGE_SNAPSHOT: &str = "witcode:get-resource-usage-snapshot";
    /// `SetResourceUsageSamplingActive`
    pub const SET_RESOURCE_USAGE_SAMPLING_ACTIVE: &str =
        "witcode:set-resource-usage-sampling-active";
    /// `GetNetworkCaptureSnapshot`
    pub const GET_NETWORK_CAPTURE_SNAPSHOT: &str = "witcode:get-network-capture-snapshot";
    /// `ClearNetworkCapture`
    pub const CLEAR_NETWORK_CAPTURE: &str = "witcode:clear-network-capture";
    /// `OpenResourceManager`
    pub const OPEN_RESOURCE_MANAGER: &str = "witcode:open-resource-manager";
    /// `StorageStartScan`
    pub const STORAGE_START_SCAN: &str = "witcode:storage-start-scan";
    /// `StorageCancelScan`
    pub const STORAGE_CANCEL_SCAN: &str = "witcode:storage-cancel-scan";
    /// `StorageGetSnapshot`
    pub const STORAGE_GET_SNAPSHOT: &str = "witcode:storage-get-snapshot";
    /// `StorageClean`
    pub const STORAGE_CLEAN: &str = "witcode:storage-clean";
    /// `StorageRevealPath`
    pub const STORAGE_REVEAL_PATH: &str = "witcode:storage-reveal-path";
    /// `StorageScanProgress`
    pub const STORAGE_SCAN_PROGRESS: &str = "witcode:storage-scan-progress";
    /// `OpenExternal`
    pub const OPEN_EXTERNAL: &str = "witcode:open-external";
    /// `CanOpenCommunity`
    pub const CAN_OPEN_COMMUNITY: &str = "witcode:can-open-community";
    /// `OpenInFileManager`
    pub const OPEN_IN_FILE_MANAGER: &str = "witcode:open-in-file-manager";
    /// `OpenExternalFile`
    pub const OPEN_EXTERNAL_FILE: &str = "witcode:open-external-file";
    /// `OpenCuaPermissionOnboarding`
    pub const OPEN_CUA_PERMISSION_ONBOARDING: &str = "witcode:open-cua-permission-onboarding";
    /// `CancelCuaPermissionOnboarding`
    pub const CANCEL_CUA_PERMISSION_ONBOARDING: &str = "witcode:cancel-cua-permission-onboarding";
    /// `PrepareCuaHelperPermissionDrag`
    pub const PREPARE_CUA_HELPER_PERMISSION_DRAG: &str =
        "witcode:prepare-cua-helper-permission-drag";
    /// `StartCuaHelperPermissionDrag`
    pub const START_CUA_HELPER_PERMISSION_DRAG: &str = "witcode:start-cua-helper-permission-drag";
    /// `NotifyCuaHelperPermissionDragEnded`
    pub const NOTIFY_CUA_HELPER_PERMISSION_DRAG_ENDED: &str =
        "witcode:notify-cua-helper-permission-drag-ended";
    /// `OAuthRegisterState`
    pub const O_AUTH_REGISTER_STATE: &str = "witcode:oauth-register-state";
    /// `OAuthCallback`
    pub const O_AUTH_CALLBACK: &str = "witcode:oauth-callback";
    /// `PaymentCallback`
    pub const PAYMENT_CALLBACK: &str = "witcode:payment-callback";
    /// `ShareImport`
    pub const SHARE_IMPORT: &str = "witcode:share-import";
    /// `OAuthCallbackHandled`
    pub const O_AUTH_CALLBACK_HANDLED: &str = "witcode:oauth-callback-handled";
    /// `RendererReady`
    pub const RENDERER_READY: &str = "witcode:renderer-ready";
    /// `SyncTelemetryContext`
    pub const SYNC_TELEMETRY_CONTEXT: &str = "witcode:sync-telemetry-context";
    /// `ReportTelemetryEvent`
    pub const REPORT_TELEMETRY_EVENT: &str = "witcode:report-telemetry-event";
    /// `ReportArmsCustomEvent`
    pub const REPORT_ARMS_CUSTOM_EVENT: &str = "witcode:report-arms-custom-event";
    /// `GetRendererActionTraceConfig`
    pub const GET_RENDERER_ACTION_TRACE_CONFIG: &str = "witcode:get-renderer-action-trace-config";
    /// `RendererActionTraceConfigChanged`
    pub const RENDERER_ACTION_TRACE_CONFIG_CHANGED: &str =
        "witcode:renderer-action-trace-config-changed";
    /// `ReportRendererActionTraceBatch`
    pub const REPORT_RENDERER_ACTION_TRACE_BATCH: &str =
        "witcode:report-renderer-action-trace-batch";
    /// `ReportRendererHeapSample`
    pub const REPORT_RENDERER_HEAP_SAMPLE: &str = "witcode:report-renderer-heap-sample";
    /// `ReportLocalTtftBatch`
    pub const REPORT_LOCAL_TTFT_BATCH: &str = "witcode:report-local-ttft-batch";
    /// `ReadFinalArmsCustomEventsE2E`
    pub const READ_FINAL_ARMS_CUSTOM_EVENTS_E2_E: &str =
        "witcode:e2e:read-final-arms-custom-events";
    /// `ClearFinalArmsCustomEventsE2E`
    pub const CLEAR_FINAL_ARMS_CUSTOM_EVENTS_E2_E: &str =
        "witcode:e2e:clear-final-arms-custom-events";
    /// `ConfigureFinalArmsCustomEventsE2E`
    pub const CONFIGURE_FINAL_ARMS_CUSTOM_EVENTS_E2_E: &str =
        "witcode:e2e:configure-final-arms-custom-events";
    /// `ShowTaskNotification`
    pub const SHOW_TASK_NOTIFICATION: &str = "witcode:show-task-notification";
    /// `TaskNotificationSound`
    pub const TASK_NOTIFICATION_SOUND: &str = "witcode:task-notification-sound";
    /// `TaskNotificationClick`
    pub const TASK_NOTIFICATION_CLICK: &str = "witcode:task-notification-click";
    /// `ShowExtensionNotification`
    pub const SHOW_EXTENSION_NOTIFICATION: &str = "witcode:show-extension-notification";
    /// `ExtensionNotificationClick`
    pub const EXTENSION_NOTIFICATION_CLICK: &str = "witcode:extension-notification-click";
    /// `ExportLogs`
    pub const EXPORT_LOGS: &str = "witcode:export-logs";
    /// `CaptureWindowScreenshot`
    pub const CAPTURE_WINDOW_SCREENSHOT: &str = "witcode:capture-window-screenshot";
    /// `BrowserViewAttachGuest`
    pub const BROWSER_VIEW_ATTACH_GUEST: &str = "witcode:browser-view-attach-guest";
    /// `BrowserViewLoadUrl`
    pub const BROWSER_VIEW_LOAD_URL: &str = "witcode:browser-view-load-url";
    /// `BrowserPreviewSourceUrl`
    pub const BROWSER_PREVIEW_SOURCE_URL: &str = "witcode:browser-preview-source-url";
    /// `BrowserViewDownloadStarted`
    pub const BROWSER_VIEW_DOWNLOAD_STARTED: &str = "witcode:browser-view-download-started";
    /// `BrowserViewDetachGuest`
    pub const BROWSER_VIEW_DETACH_GUEST: &str = "witcode:browser-view-detach-guest";
    /// `BrowserViewCloseTabFromRenderer`
    pub const BROWSER_VIEW_CLOSE_TAB_FROM_RENDERER: &str =
        "witcode:browser-view-close-tab-from-renderer";
    /// `BrowserViewReportResidency`
    pub const BROWSER_VIEW_REPORT_RESIDENCY: &str = "witcode:browser-view-report-residency";
    /// `BrowserViewPromoteDraftTabs`
    pub const BROWSER_VIEW_PROMOTE_DRAFT_TABS: &str = "witcode:browser-view-promote-draft-tabs";
    /// `BrowserViewSuspendReady`
    pub const BROWSER_VIEW_SUSPEND_READY: &str = "witcode:browser-view-suspend-ready";
    /// `BrowserViewEnsureResident`
    pub const BROWSER_VIEW_ENSURE_RESIDENT: &str = "witcode:browser-view-ensure-resident";
    /// `BrowserViewRestoreTabs`
    pub const BROWSER_VIEW_RESTORE_TABS: &str = "witcode:browser-view-restore-tabs";
    /// `BrowserViewUpdateViewport`
    pub const BROWSER_VIEW_UPDATE_VIEWPORT: &str = "witcode:browser-view-update-viewport";
    /// `EmbeddedBrowserJavaScriptDialog`
    pub const EMBEDDED_BROWSER_JAVA_SCRIPT_DIALOG: &str =
        "witcode:embedded-browser-javascript-dialog";
    /// `ImportChromeBrowserData`
    pub const IMPORT_CHROME_BROWSER_DATA: &str = "witcode:import-chrome-browser-data";
    /// `ClearEmbeddedBrowserData`
    pub const CLEAR_EMBEDDED_BROWSER_DATA: &str = "witcode:clear-embedded-browser-data";
    /// `GetChromeExtensionBridgeStatus`
    pub const GET_CHROME_EXTENSION_BRIDGE_STATUS: &str =
        "witcode:get-chrome-extension-bridge-status";
    /// `ChromeExtensionBridgeStatusChanged`
    pub const CHROME_EXTENSION_BRIDGE_STATUS_CHANGED: &str =
        "witcode:chrome-extension-bridge-status-changed";
    /// `OpenChromeExtensionDirectory`
    pub const OPEN_CHROME_EXTENSION_DIRECTORY: &str = "witcode:open-chrome-extension-directory";
    /// `OpenBrowserExtensionsPage`
    pub const OPEN_BROWSER_EXTENSIONS_PAGE: &str = "witcode:open-browser-extensions-page";
    /// `GetEmbeddedBrowserSitePermissions`
    pub const GET_EMBEDDED_BROWSER_SITE_PERMISSIONS: &str =
        "witcode:get-embedded-browser-site-permissions";
    /// `SetEmbeddedBrowserSitePermission`
    pub const SET_EMBEDDED_BROWSER_SITE_PERMISSION: &str =
        "witcode:set-embedded-browser-site-permission";
    /// `ClearEmbeddedBrowserSitePermissions`
    pub const CLEAR_EMBEDDED_BROWSER_SITE_PERMISSIONS: &str =
        "witcode:clear-embedded-browser-site-permissions";
    /// `ResetEmbeddedBrowserSitePermission`
    pub const RESET_EMBEDDED_BROWSER_SITE_PERMISSION: &str =
        "witcode:reset-embedded-browser-site-permission";
    /// `UpdateReady`
    pub const UPDATE_READY: &str = "witcode:update-ready";
    /// `UpdateCheckResult`
    pub const UPDATE_CHECK_RESULT: &str = "witcode:update-check-result";
    /// `UpdateStateChanged`
    pub const UPDATE_STATE_CHANGED: &str = "witcode:update-state-changed";
    /// `GetUpdateState`
    pub const GET_UPDATE_STATE: &str = "witcode:get-update-state";
    /// `DownloadUpdate`
    pub const DOWNLOAD_UPDATE: &str = "witcode:download-update";
    /// `CancelUpdateDownload`
    pub const CANCEL_UPDATE_DOWNLOAD: &str = "witcode:cancel-update-download";
    /// `OpenUpdateStatusWindow`
    pub const OPEN_UPDATE_STATUS_WINDOW: &str = "witcode:open-update-status-window";
    /// `GetAutoUpdatePreferences`
    pub const GET_AUTO_UPDATE_PREFERENCES: &str = "witcode:get-auto-update-preferences";
    /// `SetAutoDownloadAndInstallUpdates`
    pub const SET_AUTO_DOWNLOAD_AND_INSTALL_UPDATES: &str =
        "witcode:set-auto-download-and-install-updates";
    /// `GetDesktopSessionActivity`
    pub const GET_DESKTOP_SESSION_ACTIVITY: &str = "witcode:get-desktop-session-activity";
    /// `GetDesktopZoomLevel`
    pub const GET_DESKTOP_ZOOM_LEVEL: &str = "witcode:get-desktop-zoom-level";
    /// `DesktopZoomLevelChanged`
    pub const DESKTOP_ZOOM_LEVEL_CHANGED: &str = "witcode:desktop-zoom-level-changed";
    /// `GetWitCodeStdioTapDevState`
    pub const GET_WITCODE_STDIO_TAP_DEV_STATE: &str = "witcode:get-witcode-stdio-tap-dev-state";
    /// `SettingsChanged`
    pub const SETTINGS_CHANGED: &str = "witcode:settings-changed";
    /// `ApplicationLocaleChanged`
    pub const APPLICATION_LOCALE_CHANGED: &str = "witcode:application-locale-changed";
    /// `GetSystemLocale`
    pub const GET_SYSTEM_LOCALE: &str = "witcode:get-system-locale";
    /// `GetSystemLanguageTag`
    pub const GET_SYSTEM_LANGUAGE_TAG: &str = "witcode:get-system-language-tag";
    /// `PostUpdateReleaseNotes`
    pub const POST_UPDATE_RELEASE_NOTES: &str = "witcode:post-update-release-notes";
    /// `AcknowledgePostUpdateReleaseNotes`
    pub const ACKNOWLEDGE_POST_UPDATE_RELEASE_NOTES: &str = "witcode:ack-post-update-release-notes";
    /// `SkipUpdateVersion`
    pub const SKIP_UPDATE_VERSION: &str = "witcode:skip-update-version";
    /// `QuitAndInstallUpdate`
    pub const QUIT_AND_INSTALL_UPDATE: &str = "witcode:quit-and-install-update";
    /// `GetInstalledEditors`
    pub const GET_INSTALLED_EDITORS: &str = "witcode:get-installed-editors";
    /// `GetFileApplications`
    pub const GET_FILE_APPLICATIONS: &str = "witcode:get-file-applications";
    /// `OpenFileWithApplication`
    pub const OPEN_FILE_WITH_APPLICATION: &str = "witcode:open-file-with-application";
    /// `GetApplicationIcon`
    pub const GET_APPLICATION_ICON: &str = "witcode:get-application-icon";
    /// `OpenInEditor`
    pub const OPEN_IN_EDITOR: &str = "witcode:open-in-editor";
    /// `ExecuteDesktopCommand`
    pub const EXECUTE_DESKTOP_COMMAND: &str = "witcode:execute-desktop-command";
    /// `SetApplicationLocale`
    pub const SET_APPLICATION_LOCALE: &str = "witcode:set-application-locale";
    /// `SetReplyLanguage`
    pub const SET_REPLY_LANGUAGE: &str = "witcode:set-reply-language";
    /// `SetTitleBarTheme`
    pub const SET_TITLE_BAR_THEME: &str = "witcode:set-title-bar-theme";
    /// `MigrateLegacyCommonMcp`
    pub const MIGRATE_LEGACY_COMMON_MCP: &str = "witcode:migrate-legacy-common-mcp";
    /// `GetDeviceId`
    pub const GET_DEVICE_ID: &str = "witcode:get-device-id";
}
