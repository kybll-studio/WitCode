//! Public WitCode error-code constants mirrored from upstream
//! `packages/shared/src/source-server/errorCodes.ts`.

pub const REMOTE_AUTHENTICATION_FAILED: &str = "remote-authentication-failed";
pub const REMOTE_AUTHENTICATION_UNSUPPORTED: &str = "remote-authentication-unsupported";
pub const REMOTE_HOST_UNREACHABLE: &str = "remote-host-unreachable";
pub const REMOTE_CONNECTION_TIMEOUT: &str = "remote-connection-timeout";
pub const REMOTE_HOST_NOT_FOUND: &str = "remote-host-not-found";
pub const REMOTE_HOST_KEY_CHANGED: &str = "remote-host-key-changed";
pub const REMOTE_DOWNLOAD_FAILED: &str = "remote-download-failed";
pub const SOURCE_SERVER_RELEASE_DNS_FAILED: &str = "source-server-release-dns-failed";
pub const REMOTE_UPLOAD_FAILED: &str = "remote-upload-failed";
pub const REMOTE_PREFLIGHT_FAILED: &str = "remote-preflight-failed";
pub const REMOTE_INSTALL_FAILED: &str = "remote-install-failed";
pub const REMOTE_SPACE_INSUFFICIENT: &str = "remote-space-insufficient";
pub const REMOTE_PERMISSION_DENIED: &str = "remote-permission-denied";
pub const REMOTE_PLATFORM_UNSUPPORTED: &str = "remote-platform-unsupported";
pub const REMOTE_CONNECTION_CANCELED: &str = "remote-connection-canceled";
pub const REMOTE_CONNECTION_UNKNOWN: &str = "remote-connection-unknown";
pub const SOURCE_SERVER_INSTALL_REQUIRED: &str = "source-server-install-required";
pub const SOURCE_SERVER_UPGRADE_REQUIRED: &str = "source-server-upgrade-required";
pub const SOURCE_SERVER_UPDATE_RUNNING_TASKS: &str = "source-server-update-running-tasks";
pub const SOURCE_SERVER_DOWNGRADE_UNCONFIRMED: &str = "source-server-downgrade-unconfirmed";
pub const SOURCE_SERVER_UPDATE_IN_PROGRESS: &str = "source-server-update-in-progress";
pub const WORKSPACE_TASK_IDENTITY_CONFLICT: &str = "workspace-task-identity-conflict";
pub const WORKSPACE_CONFIG_FILE_CONFLICT: &str = "workspace-config-file-conflict";
pub const WORKSPACE_MIGRATION_PLAN_DIVERGED: &str = "workspace-migration-plan-diverged";
pub const WORKSPACE_SESSION_GENERATION_CHANGED: &str = "workspace-session-generation-changed";
pub const REMOTE_BIND_CANCELED: &str = "remote-bind-canceled";
pub const REMOTE_WORKSPACE_BIND_SESSION_MISSING: &str = "remote-workspace-bind-session-missing";
pub const REMOTE_WORKSPACE_DIRECTORY_UNAVAILABLE: &str = "remote-workspace-directory-unavailable";
pub const REMOTE_WORKSPACE_DIRECTORY_UNRESPONSIVE: &str = "remote-workspace-directory-unresponsive";
pub const REMOTE_RECOVERY_BUDGET_EXHAUSTED: &str = "remote-recovery-budget-exhausted";
pub const SOURCE_SERVER_IDENTITY_CHANGE_PENDING: &str = "source-server-identity-change-pending";
pub const SOURCE_SERVER_REMOVE_CALLBACK_MISSING: &str = "source-server-remove-callback-missing";
pub const SOURCE_SERVER_REMOVE_CALLBACK_FAILED: &str = "source-server-remove-callback-failed";
pub const SOURCE_SERVER_REMOVE_PERSIST_FAILED: &str = "source-server-remove-persist-failed";
pub const SOURCE_SERVER_STOP_FAILED: &str = "source-server-stop-failed";
pub const SOURCE_SERVER_CONTROL_UNRESPONSIVE: &str = "source-server-control-unresponsive";

pub const PUBLIC_WITCODE_ERROR_CODES: &[&str] = &[
    REMOTE_AUTHENTICATION_FAILED,
    REMOTE_AUTHENTICATION_UNSUPPORTED,
    REMOTE_HOST_UNREACHABLE,
    REMOTE_CONNECTION_TIMEOUT,
    REMOTE_HOST_NOT_FOUND,
    REMOTE_HOST_KEY_CHANGED,
    REMOTE_DOWNLOAD_FAILED,
    SOURCE_SERVER_RELEASE_DNS_FAILED,
    REMOTE_UPLOAD_FAILED,
    REMOTE_PREFLIGHT_FAILED,
    REMOTE_INSTALL_FAILED,
    REMOTE_SPACE_INSUFFICIENT,
    REMOTE_PERMISSION_DENIED,
    REMOTE_PLATFORM_UNSUPPORTED,
    REMOTE_CONNECTION_CANCELED,
    REMOTE_CONNECTION_UNKNOWN,
    SOURCE_SERVER_INSTALL_REQUIRED,
    SOURCE_SERVER_UPGRADE_REQUIRED,
    SOURCE_SERVER_UPDATE_RUNNING_TASKS,
    SOURCE_SERVER_DOWNGRADE_UNCONFIRMED,
    SOURCE_SERVER_UPDATE_IN_PROGRESS,
    WORKSPACE_TASK_IDENTITY_CONFLICT,
    WORKSPACE_CONFIG_FILE_CONFLICT,
    WORKSPACE_MIGRATION_PLAN_DIVERGED,
    WORKSPACE_SESSION_GENERATION_CHANGED,
    REMOTE_BIND_CANCELED,
    REMOTE_WORKSPACE_BIND_SESSION_MISSING,
    REMOTE_WORKSPACE_DIRECTORY_UNAVAILABLE,
    REMOTE_WORKSPACE_DIRECTORY_UNRESPONSIVE,
    REMOTE_RECOVERY_BUDGET_EXHAUSTED,
    SOURCE_SERVER_IDENTITY_CHANGE_PENDING,
    SOURCE_SERVER_REMOVE_CALLBACK_MISSING,
    SOURCE_SERVER_REMOVE_CALLBACK_FAILED,
    SOURCE_SERVER_REMOVE_PERSIST_FAILED,
    SOURCE_SERVER_STOP_FAILED,
    SOURCE_SERVER_CONTROL_UNRESPONSIVE,
];

pub fn is_public_witcode_error_code(value: &str) -> bool {
    PUBLIC_WITCODE_ERROR_CODES.contains(&value)
}
