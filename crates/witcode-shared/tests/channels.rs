use std::collections::HashSet;

use witcode_shared::channels::{platform_channels, service_channels};
use witcode_shared::{PLATFORM_CHANNELS, SERVICE_CHANNELS};

#[test]
fn service_channels_match_upstream_inventory() {
    assert_eq!(SERVICE_CHANNELS.len(), 65);
    let mut keys = HashSet::new();
    let mut names = HashSet::new();
    for (key, name) in SERVICE_CHANNELS {
        assert!(keys.insert(key), "duplicate ServiceChannels key {key}");
        assert!(names.insert(name), "duplicate ServiceChannels name {name}");
        assert!(!name.is_empty());
        assert!(
            name.bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
            "unexpected channel name {name}"
        );
    }

    assert_eq!(SERVICE_CHANNELS[0], ("File", "file"));
    assert_eq!(
        SERVICE_CHANNELS[SERVICE_CHANNELS.len() - 1],
        ("OnboardingRecord", "onboarding-record")
    );
    assert_eq!(service_channels::FILE, "file");
    assert_eq!(service_channels::MEDIA_PREVIEW, "media-preview");
    assert_eq!(service_channels::WITCODE_AGENT, "witcode-agent");
    assert_eq!(service_channels::WINDOW_CONTROLLER, "window-controller");
    assert_eq!(
        service_channels::PROVIDER_PROVISIONING_STATUS,
        "provider-provisioning-status"
    );
    assert_eq!(service_channels::ONBOARDING_RECORD, "onboarding-record");

    for (key, name) in SERVICE_CHANNELS {
        assert!(
            matches!(
                key,
                "File"
                    | "MediaPreview"
                    | "System"
                    | "Terminal"
                    | "Git"
                    | "GitCheckpoint"
                    | "Setting"
                    | "Credential"
                    | "CuaPermission"
                    | "CuaPipSession"
                    | "Broadcast"
                    | "WitCodeTask"
                    | "WindowController"
                    | "WitCodeAgent"
                    | "WitCodeSession"
                    | "Project"
                    | "ManagedWorktrees"
                    | "ManagedWorktreeInventory"
                    | "TaskGroups"
                    | "RemoteProjects"
                    | "WindowProject"
                    | "WindowRemoteProjects"
                    | "WindowProjectChanges"
                    | "ConversationShare"
                    | "FileWatcher"
                    | "OAuth"
                    | "ProviderSettings"
                    | "ModelSelection"
                    | "ProviderProvisioningTarget"
                    | "SourceServerWorkspace"
                    | "SourceServerManagement"
                    | "DeviceSyncState"
                    | "ProviderProvisioningStatus"
                    | "Extensions"
                    | "ExtensionViews"
                    | "ExtensionGrants"
                    | "UsageStats"
                    | "CodingPlanSubscription"
                    | "ClientConfig"
                    | "ClientScenes"
                    | "CloudContent"
                    | "MarketingTouch"
                    | "VoiceInput"
                    | "Skills"
                    | "SkillSync"
                    | "McpSync"
                    | "PluginSync"
                    | "UserConfigSync"
                    | "Plugins"
                    | "PluginManagement"
                    | "PluginUiBridge"
                    | "PluginUiSampling"
                    | "PluginUiAppTools"
                    | "Subagents"
                    | "Commands"
                    | "Hooks"
                    | "Memory"
                    | "OutputStyle"
                    | "SettingsSync"
                    | "Bots"
                    | "Feedback"
                    | "PromptAttachmentTransfer"
                    | "OffPeakTask"
                    | "HighspeedCard"
                    | "OnboardingRecord"
            ),
            "unexpected service key {key} -> {name}"
        );
    }
}

#[test]
fn platform_channels_match_upstream_inventory() {
    assert_eq!(PLATFORM_CHANNELS.len(), 177);
    let mut keys = HashSet::new();
    let mut names = HashSet::new();
    for (key, name) in PLATFORM_CHANNELS {
        assert!(keys.insert(key), "duplicate PlatformChannels key {key}");
        assert!(names.insert(name), "duplicate PlatformChannels name {name}");
        assert!(
            name.starts_with("witcode:"),
            "unexpected platform name {name}"
        );
    }

    assert_eq!(
        PLATFORM_CHANNELS[0],
        (
            "ExecutePreinstalledToolsCommand",
            "witcode:preinstalled-tools:command"
        )
    );
    assert_eq!(
        PLATFORM_CHANNELS[PLATFORM_CHANNELS.len() - 1],
        ("GetDeviceId", "witcode:get-device-id")
    );
    assert_eq!(
        platform_channels::SELECT_DIRECTORY,
        "witcode:select-directory"
    );
    assert_eq!(platform_channels::LOG, "witcode:log");
    assert_eq!(platform_channels::GET_DEVICE_ID, "witcode:get-device-id");
}
