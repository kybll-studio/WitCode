//! Service-channel registration and completeness self-checks.
//!
//! [`IMPLEMENTED_CHANNELS`] is the canonical inventory of channels wired by
//! [`register_all`]. It is checked against `witcode_shared::SERVICE_CHANNELS` and
//! the contract descriptor-only channels (`descriptorsOutsideServiceChannels`)
//! so drift is caught by tests.

use std::sync::Arc;

use witcode_rpc::ChannelServer;
use witcode_shared::channels::service_channels as sc;

use crate::extensions::ContextFreeChannel;
use crate::services::HostServices;

/// Channels declared by the generated contract outside
/// `witcode_shared::SERVICE_CHANNELS` (`descriptorsOutsideServiceChannels`).
pub const DESCRIPTOR_ONLY_CHANNELS: [&str; 1] = [witcode_plugin_ui::GEN_UI_CHANNEL];

/// Channels provided at runtime by installed [`crate::HostChannelExtension`]s
/// instead of the built-in service crates.
///
/// `witcode-agent-service` and `witcode-task-service` depend on `witcode-host`, so
/// `witcode-host` cannot depend on them directly; the assembly layer
/// (`src-tauri/src/host.rs`, host integration tests) builds them against the
/// shared `Arc<HostServices>` and installs them through [`crate::HostRuntime`].
pub const EXTENSION_CHANNELS: [&str; 2] = [sc::WITCODE_TASK, sc::WITCODE_AGENT];

/// Total number of service channels in the generated host channel contract:
/// the 65 upstream `ServiceChannel` constants (`witcode_shared::SERVICE_CHANNELS`)
/// plus the 1 descriptor-only channel (`gen-ui`) = 66.
pub const TOTAL_SERVICE_CHANNELS: usize =
    witcode_shared::SERVICE_CHANNELS.len() + DESCRIPTOR_ONLY_CHANNELS.len();

/// Every service channel registered by [`register_all`].
///
/// All 66 of the 66 contract channels are covered by the host:
///
/// - settings: `setting`, `credential`, `system`, `onboarding-record`, `broadcast` (5)
/// - files: `file`, `media-preview`, `terminal`, `file-watcher` (4)
/// - git: `git`, `git-checkpoint` (2)
/// - provider services: `provider-settings`, `model-selection`,
///   `provider-provisioning-target`, `provider-provisioning-status` (4)
/// - project: `project`, `window-project`, `task-groups`, `window-controller`,
///   `window-project-changes` (5)
/// - assets: `commands`, `skills`, `subagents`, `hooks`, `memory`, `output-style` (6)
/// - session: `witcode-session` (1)
/// - client services: `client-config`, `client-scenes`, `usage-stats`, `feedback` (4)
/// - sync: `mcp-sync`, `plugin-sync`, `skill-sync`, `settings-sync`,
///   `user-config-sync`, `device-sync-state` (6)
/// - remote: `source-server-management`, `source-server-workspace`,
///   `remote-projects`, `window-remote-projects` (4)
/// - extensions: `plugins`, `plugin-management`, `extensions`,
///   `extension-views`, `extension-grants` (5)
/// - plugin UI: `plugin-ui-bridge`, `plugin-ui-sampling`,
///   `plugin-ui-app-tools`, `gen-ui` (4; `gen-ui` is a descriptor-only channel)
/// - worktrees: `managed-worktrees`, `managed-worktree-inventory` (2)
/// - misc: `cloud-content`, `highspeed-card`, `marketing-touch`,
///   `off-peak-task`, `prompt-attachment-transfer`, `voice-input`,
///   `cua-permission`, `cua-pip-session` (8)
/// - oauth: `oauth`, `coding-plan-subscription`, `bots` (3)
/// - share: `conversation-share` (1)
/// - agent/task extensions: `witcode-task`, `witcode-agent` (2; installed via
///   [`crate::HostRuntime::install_extension`])
pub const IMPLEMENTED_CHANNELS: [&str; 66] = [
    sc::SETTING,
    sc::CREDENTIAL,
    sc::SYSTEM,
    sc::ONBOARDING_RECORD,
    sc::BROADCAST,
    sc::FILE,
    sc::MEDIA_PREVIEW,
    sc::TERMINAL,
    sc::FILE_WATCHER,
    sc::GIT,
    sc::GIT_CHECKPOINT,
    sc::PROVIDER_SETTINGS,
    sc::MODEL_SELECTION,
    sc::PROVIDER_PROVISIONING_TARGET,
    sc::PROVIDER_PROVISIONING_STATUS,
    sc::PROJECT,
    sc::WINDOW_PROJECT,
    sc::TASK_GROUPS,
    sc::WINDOW_CONTROLLER,
    sc::WINDOW_PROJECT_CHANGES,
    sc::COMMANDS,
    sc::SKILLS,
    sc::SUBAGENTS,
    sc::HOOKS,
    sc::MEMORY,
    sc::OUTPUT_STYLE,
    sc::WITCODE_SESSION,
    sc::CLIENT_CONFIG,
    sc::CLIENT_SCENES,
    sc::USAGE_STATS,
    sc::FEEDBACK,
    // sync (6)
    sc::MCP_SYNC,
    sc::PLUGIN_SYNC,
    sc::SKILL_SYNC,
    sc::SETTINGS_SYNC,
    sc::USER_CONFIG_SYNC,
    sc::DEVICE_SYNC_STATE,
    // remote (4)
    sc::SOURCE_SERVER_MANAGEMENT,
    sc::SOURCE_SERVER_WORKSPACE,
    sc::REMOTE_PROJECTS,
    sc::WINDOW_REMOTE_PROJECTS,
    // extensions (5)
    sc::PLUGINS,
    sc::PLUGIN_MANAGEMENT,
    sc::EXTENSIONS,
    sc::EXTENSION_VIEWS,
    sc::EXTENSION_GRANTS,
    // plugin UI + gen-ui (4)
    sc::PLUGIN_UI_BRIDGE,
    sc::PLUGIN_UI_SAMPLING,
    sc::PLUGIN_UI_APP_TOOLS,
    witcode_plugin_ui::GEN_UI_CHANNEL,
    // worktrees (2)
    sc::MANAGED_WORKTREES,
    sc::MANAGED_WORKTREE_INVENTORY,
    // misc (8)
    sc::CLOUD_CONTENT,
    sc::HIGHSPEED_CARD,
    sc::MARKETING_TOUCH,
    sc::OFF_PEAK_TASK,
    sc::PROMPT_ATTACHMENT_TRANSFER,
    sc::VOICE_INPUT,
    sc::CUA_PERMISSION,
    sc::CUA_PIP_SESSION,
    // oauth (3)
    sc::O_AUTH,
    sc::CODING_PLAN_SUBSCRIPTION,
    sc::BOTS,
    // share (1)
    sc::CONVERSATION_SHARE,
    // agent/task extensions (2)
    sc::WITCODE_TASK,
    sc::WITCODE_AGENT,
];

/// Returns the implemented channel names in registration order.
pub fn implemented_channel_names() -> &'static [&'static str] {
    &IMPLEMENTED_CHANNELS
}

/// Returns the built-in channel names registered directly by [`register_all`]
/// without a runtime-installed extension.
pub fn builtin_channel_names() -> Vec<&'static str> {
    IMPLEMENTED_CHANNELS
        .iter()
        .copied()
        .filter(|name| !EXTENSION_CHANNELS.contains(name))
        .collect()
}

/// Returns whether `name` is declared by the generated host channel contract.
pub fn is_known_channel_name(name: &str) -> bool {
    witcode_shared::SERVICE_CHANNELS
        .iter()
        .any(|(_, known)| *known == name)
        || DESCRIPTOR_ONLY_CHANNELS.contains(&name)
}

/// Returns whether [`register_all`] will register `name` on `server` for this
/// host instance: built-in channels are always registered, extension channels
/// only when their [`crate::HostChannelExtension`] is installed and alive.
pub fn is_channel_registered(services: &HostServices, name: &str) -> bool {
    if !IMPLEMENTED_CHANNELS.contains(&name) {
        return false;
    }
    if EXTENSION_CHANNELS.contains(&name) {
        services.extension_channel_names().contains(&name)
    } else {
        true
    }
}

/// Returns the contract channel names that are not implemented.
///
/// All 66 contract channels are covered, so this is empty.
pub fn missing_channel_names() -> Vec<&'static str> {
    let mut missing: Vec<&'static str> = witcode_shared::SERVICE_CHANNELS
        .iter()
        .map(|(_, name)| *name)
        .filter(|name| !IMPLEMENTED_CHANNELS.contains(name))
        .collect();
    for name in DESCRIPTOR_ONLY_CHANNELS {
        if !IMPLEMENTED_CHANNELS.contains(&name) {
            missing.push(name);
        }
    }
    missing
}

/// Registers every implemented service channel on `server`, sharing the
/// underlying service instances held by `services`.
///
/// This is safe to call once per connection: each call creates fresh channel
/// adapters that subscribe to the shared services, and each connection's
/// dispose path unsubscribes its own listeners. Registering the same channel
/// twice on one server replaces the previous adapter.
pub fn register_all<C: Send + Sync + 'static>(server: &ChannelServer<C>, services: &HostServices) {
    // settings: setting, credential, system, onboarding-record, broadcast
    witcode_settings::register_all(server, &services.local_services, services.register_options);

    // files: file, media-preview, terminal, file-watcher
    witcode_files::register_all(
        server,
        Arc::clone(&services.file_service),
        Arc::clone(&services.file_watcher_service),
        Arc::clone(&services.terminal_service),
        Arc::clone(&services.media_preview_service),
    );

    // git: git, git-checkpoint
    witcode_git::register_all(
        server,
        Arc::clone(&services.git_service),
        Arc::clone(&services.git_checkpoint_service),
    );

    // provider: provider-settings, model-selection,
    // provider-provisioning-target, provider-provisioning-status
    witcode_provider_services::register_all(server, &services.provider_channels);

    // project: project, window-project, task-groups, window-controller,
    // window-project-changes
    witcode_project::register_all(server, &services.project);

    // assets: commands, skills, subagents, hooks, memory, output-style
    witcode_assets::register_all(
        server,
        Arc::clone(&services.commands_service),
        Arc::clone(&services.skills_service),
        Arc::clone(&services.subagents_service),
        Arc::clone(&services.hooks_service),
        Arc::clone(&services.memory_service),
        Arc::clone(&services.output_style_service),
    );

    // session: witcode-session
    witcode_session::register_all(server, Arc::clone(&services.session_service));

    // client services: client-config, client-scenes, usage-stats, feedback
    witcode_client_services::register_all(
        server,
        Arc::clone(&services.client_config_service),
        Arc::clone(&services.client_scenes_service),
        Arc::clone(&services.usage_stats_service),
        Arc::clone(&services.feedback_service),
    );

    // sync: mcp-sync, plugin-sync, skill-sync, settings-sync,
    // user-config-sync, device-sync-state
    witcode_sync::register_all(server, &services.sync_services);

    // remote: source-server-management, source-server-workspace,
    // remote-projects, window-remote-projects
    witcode_remote::register_all(
        server,
        Arc::clone(&services.remote_management_service),
        Arc::clone(&services.remote_workspace_service),
        Arc::clone(&services.remote_projects_service),
        Arc::clone(&services.window_remote_projects_service),
    );

    // extensions: plugins, plugin-management, extensions, extension-views,
    // extension-grants
    witcode_extensions::register_all(
        server,
        Arc::clone(&services.plugins_service),
        Arc::clone(&services.plugin_management_service),
        Arc::clone(&services.extension_services.extensions),
        Arc::clone(&services.extension_services.views),
        Arc::clone(&services.extension_services.grants),
    );

    // plugin UI + gen-ui: plugin-ui-bridge, plugin-ui-sampling,
    // plugin-ui-app-tools, gen-ui
    witcode_plugin_ui::register_all(
        server,
        Arc::clone(&services.plugin_ui_bridge_service),
        Arc::clone(&services.plugin_ui_sampling_service),
        Arc::clone(&services.plugin_ui_app_tools_service),
        Arc::clone(&services.gen_ui_service),
    );

    // worktrees: managed-worktrees, managed-worktree-inventory
    witcode_worktrees::register_all(server, &services.worktree_services);

    // misc: cloud-content, highspeed-card, marketing-touch, off-peak-task,
    // prompt-attachment-transfer, voice-input, cua-permission, cua-pip-session
    witcode_misc_services::register_all(server, &services.misc_services);

    // oauth: oauth, coding-plan-subscription, bots
    witcode_oauth::register_all(
        server,
        Arc::clone(&services.oauth_service),
        Arc::clone(&services.coding_plan_subscription_service),
        Arc::clone(&services.bots_service),
    );

    // share: conversation-share
    witcode_share::register_all(server, Arc::clone(&services.conversation_share_service));

    // late-bound extensions: witcode-task, witcode-agent (installed via HostRuntime)
    for extension in services.extension_channels() {
        for (name, channel) in extension.channels() {
            server.register_channel(name, Arc::new(ContextFreeChannel::<C>::new(channel)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implemented_inventory_is_unique_known_and_consistent() {
        assert_eq!(IMPLEMENTED_CHANNELS.len(), 66);
        assert_eq!(TOTAL_SERVICE_CHANNELS, 66);
        assert_eq!(witcode_shared::SERVICE_CHANNELS.len(), 65);
        assert_eq!(DESCRIPTOR_ONLY_CHANNELS.len(), 1);
        assert_eq!(EXTENSION_CHANNELS.len(), 2);
        let mut seen = std::collections::BTreeSet::new();
        for name in IMPLEMENTED_CHANNELS {
            assert!(seen.insert(name), "duplicate channel name: {name}");
            assert!(
                witcode_shared::SERVICE_CHANNELS
                    .iter()
                    .any(|(_, known)| known == &name)
                    || DESCRIPTOR_ONLY_CHANNELS.contains(&name),
                "unknown channel name: {name}"
            );
        }
        for name in DESCRIPTOR_ONLY_CHANNELS {
            assert!(
                seen.contains(name),
                "descriptor-only channel not wired: {name}"
            );
        }
        for name in EXTENSION_CHANNELS {
            assert!(
                seen.contains(name),
                "extension channel missing from inventory: {name}"
            );
        }
        let builtin = builtin_channel_names();
        assert_eq!(builtin.len(), 64);
        for name in EXTENSION_CHANNELS {
            assert!(
                !builtin.contains(&name),
                "extension channel listed as built-in: {name}"
            );
        }
        assert_eq!(
            missing_channel_names(),
            Vec::<&'static str>::new(),
            "all 66 contract channels must be covered"
        );
        assert_eq!(implemented_channel_names(), &IMPLEMENTED_CHANNELS[..]);
    }
}
