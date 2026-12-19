use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::atomic::{read_json_file, write_json_atomic};
use crate::contract::is_valid_tool_id;
use crate::error::PreinstalledError;

/// Persisted installer preferences.
///
/// Field names match the app-settings keys documented in the shared contract
/// (preinstalledToolsAutoInstall and preinstalledToolsAgentDisabled). The default store keeps
/// them in a dedicated JSON file under the release root so wiring to the app settings file can be
/// injected by a SettingsStore implementation without clobbering unrelated settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstallerSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preinstalled_tools_auto_install: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preinstalled_tools_agent_disabled: Option<Vec<String>>,
}

impl InstallerSettings {
    pub fn normalized(mut self) -> Self {
        if let Some(disabled) = self.preinstalled_tools_agent_disabled.as_mut() {
            disabled.retain(|tool_id| is_valid_tool_id(tool_id));
            disabled.sort();
            disabled.dedup();
        }
        self
    }
}

pub trait SettingsStore: Send + Sync {
    fn load(&self) -> Result<InstallerSettings, PreinstalledError>;
    fn save(&self, settings: &InstallerSettings) -> Result<(), PreinstalledError>;
}

/// Default JSON file store (written atomically).
pub struct FileSettingsStore {
    path: PathBuf,
}

impl FileSettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl SettingsStore for FileSettingsStore {
    fn load(&self) -> Result<InstallerSettings, PreinstalledError> {
        Ok(read_json_file::<InstallerSettings>(&self.path)?
            .unwrap_or_default()
            .normalized())
    }

    fn save(&self, settings: &InstallerSettings) -> Result<(), PreinstalledError> {
        write_json_atomic(&self.path, &settings.clone().normalized())
    }
}

/// In-memory store useful for tests or embedders that persist settings elsewhere.
#[derive(Debug, Default)]
pub struct MemorySettingsStore {
    settings: std::sync::Mutex<InstallerSettings>,
}

impl MemorySettingsStore {
    pub fn new(settings: InstallerSettings) -> Self {
        Self {
            settings: std::sync::Mutex::new(settings.normalized()),
        }
    }

    pub fn snapshot(&self) -> InstallerSettings {
        self.settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl SettingsStore for MemorySettingsStore {
    fn load(&self) -> Result<InstallerSettings, PreinstalledError> {
        Ok(self.snapshot())
    }

    fn save(&self, settings: &InstallerSettings) -> Result<(), PreinstalledError> {
        *self
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = settings.clone().normalized();
        Ok(())
    }
}
