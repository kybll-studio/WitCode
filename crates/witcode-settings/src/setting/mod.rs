//! `setting` channel service implementation (upstream `ISettingService`).

pub mod error;
pub mod schema;
pub mod service;

pub use error::AppSettingsSchemaError;
pub use schema::{
    default_settings, is_locale, normalize_settings_patch, parse_settings, AppSettings,
    PatchFields, SchemaMode, APP_SETTINGS_OCCUPATIONS, BROWSER_USE_DEFAULT_BROWSERS,
    DYNAMIC_WORKFLOW_MODES, SUPPORTED_LOCALES, TOOL_SEARCH_MODES,
};
pub use service::{
    SettingService, SettingServiceOptions, SettingUpdatedEvent, ShareCredentialKeyFn,
    UserInstructions, UserInstructionsPath, ValidateDataBaseDirFn, USER_INSTRUCTIONS_MAX_BYTES,
    USER_INSTRUCTIONS_TOO_LARGE_ERROR_CODE,
};
