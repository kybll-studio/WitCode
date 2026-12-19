//! Persisted Source Server directory settings (profiles, servers, workspace history).
//!
//! Upstream stores these arrays in `{appConfigDir}/setting.json` under
//! `connectionProfiles`, `sourceServers`, `sourceServerWorkspaceHistory` and
//! `remoteConversationWorkspaceBySourceServerId`. Unknown top-level keys are
//! preserved because writes patch a single JSON object file atomically.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value as Json};
use witcode_storage::atomic_file::{read_json_object_file_for_update, update_json_object_file};
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{ServiceError, ServiceResult};
use crate::model::{ConnectionProfile, SourceServerRecord, WorkspaceHistoryEntry};

#[derive(Debug, Clone, Default)]
pub struct DirectorySettings {
    pub profiles: Vec<ConnectionProfile>,
    pub servers: Vec<SourceServerRecord>,
    pub workspace_history: Vec<WorkspaceHistoryEntry>,
    pub conversation_workspaces: Map<String, Json>,
}

impl DirectorySettings {
    pub fn profile(&self, profile_id: &str) -> Option<&ConnectionProfile> {
        self.profiles.iter().find(|p| p.profile_id == profile_id)
    }

    pub fn profile_mut(&mut self, profile_id: &str) -> Option<&mut ConnectionProfile> {
        self.profiles
            .iter_mut()
            .find(|p| p.profile_id == profile_id)
    }

    pub fn server(&self, source_server_id: &str) -> Option<&SourceServerRecord> {
        self.servers
            .iter()
            .find(|s| s.source_server_id == source_server_id)
    }

    pub fn server_mut(&mut self, source_server_id: &str) -> Option<&mut SourceServerRecord> {
        self.servers
            .iter_mut()
            .find(|s| s.source_server_id == source_server_id)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SettingsPatch {
    pub connection_profiles: Option<Vec<ConnectionProfile>>,
    pub source_servers: Option<Vec<SourceServerRecord>>,
    pub workspace_history: Option<Vec<WorkspaceHistoryEntry>>,
    pub conversation_workspaces: Option<Map<String, Json>>,
}

impl SettingsPatch {
    pub fn is_empty(&self) -> bool {
        self.connection_profiles.is_none()
            && self.source_servers.is_none()
            && self.workspace_history.is_none()
            && self.conversation_workspaces.is_none()
    }
}

pub struct SettingsStore {
    settings_file: PathBuf,
    lock: Mutex<()>,
}

fn read_json_file(path: &Path) -> Option<Json> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn has_settings_fields(raw: &Json) -> bool {
    raw.get("connectionProfiles").is_some()
        || raw.get("sourceServers").is_some()
        || raw.get("sourceServerWorkspaceHistory").is_some()
        || raw.get("providerFamilyDomain").is_some()
        || raw.get("model").is_some()
}

/// Resolves the active settings file, following the bootstrap `dataBaseDir`
/// pointer when `setting.json` only carries the relocation.
pub fn resolve_settings_file(paths: &WitcodePaths) -> PathBuf {
    for candidate in [paths.setting_file(), paths.bootstrap_setting_file()] {
        let Some(raw) = read_json_file(&candidate) else {
            continue;
        };
        if !has_settings_fields(&raw) {
            if let Some(base) = raw
                .get("dataBaseDir")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let relocated = Path::new(base)
                    .join(DATA_ROOT_DIR_NAME)
                    .join("v2")
                    .join("setting.json");
                if relocated.exists() {
                    return relocated;
                }
            }
        }
        return candidate;
    }
    paths.setting_file()
}

impl SettingsStore {
    pub fn new(paths: &WitcodePaths, settings_file: Option<PathBuf>) -> Self {
        let settings_file = settings_file.unwrap_or_else(|| resolve_settings_file(paths));
        Self {
            settings_file,
            lock: Mutex::new(()),
        }
    }

    pub fn settings_file(&self) -> &Path {
        &self.settings_file
    }

    fn read_raw_unlocked(&self) -> ServiceResult<Map<String, Json>> {
        read_json_object_file_for_update(&self.settings_file).map_err(|error| {
            ServiceError::new(format!(
                "Unable to read settings file {}: {error}",
                self.settings_file.display()
            ))
        })
    }

    fn parse_directory(raw: &Map<String, Json>) -> ServiceResult<DirectorySettings> {
        let profiles = match raw.get("connectionProfiles") {
            None | Some(Json::Null) => Vec::new(),
            Some(Json::Array(items)) => {
                let mut profiles = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    profiles.push(ConnectionProfile::parse(item).map_err(|error| {
                        ServiceError::new(format!("connectionProfiles[{index}]: {}", error.message))
                    })?);
                }
                profiles
            }
            Some(_) => {
                return Err(ServiceError::new(
                    "settings.connectionProfiles must be an array",
                ))
            }
        };
        let servers = match raw.get("sourceServers") {
            None | Some(Json::Null) => Vec::new(),
            Some(Json::Array(items)) => {
                let mut servers = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    servers.push(SourceServerRecord::parse(item).map_err(|error| {
                        ServiceError::new(format!("sourceServers[{index}]: {}", error.message))
                    })?);
                }
                servers
            }
            Some(_) => return Err(ServiceError::new("settings.sourceServers must be an array")),
        };
        let workspace_history = match raw.get("sourceServerWorkspaceHistory") {
            None | Some(Json::Null) => Vec::new(),
            Some(Json::Array(items)) => {
                let mut history = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    history.push(WorkspaceHistoryEntry::parse(item).map_err(|error| {
                        ServiceError::new(format!(
                            "sourceServerWorkspaceHistory[{index}]: {}",
                            error.message
                        ))
                    })?);
                }
                history
            }
            Some(_) => {
                return Err(ServiceError::new(
                    "settings.sourceServerWorkspaceHistory must be an array",
                ))
            }
        };
        let conversation_workspaces = match raw.get("remoteConversationWorkspaceBySourceServerId") {
            None | Some(Json::Null) => Map::new(),
            Some(Json::Object(map)) => map.clone(),
            Some(_) => {
                return Err(ServiceError::new(
                    "settings.remoteConversationWorkspaceBySourceServerId must be an object",
                ))
            }
        };
        Ok(DirectorySettings {
            profiles,
            servers,
            workspace_history,
            conversation_workspaces,
        })
    }

    pub fn read_directory(&self) -> ServiceResult<DirectorySettings> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let raw = self.read_raw_unlocked()?;
        Self::parse_directory(&raw)
    }

    fn write_patch_unlocked(&self, patch: SettingsPatch) -> ServiceResult<()> {
        let profiles_json = patch
            .connection_profiles
            .map(|profiles| Json::Array(profiles.iter().map(ConnectionProfile::to_json).collect()));
        let servers_json = patch
            .source_servers
            .map(|servers| Json::Array(servers.iter().map(SourceServerRecord::to_json).collect()));
        let history_json = patch.workspace_history.map(|history| {
            Json::Array(history.iter().map(WorkspaceHistoryEntry::to_json).collect())
        });
        let conversations_json = patch.conversation_workspaces.map(Json::Object);
        update_json_object_file(&self.settings_file, move |mut map| {
            if let Some(value) = profiles_json {
                map.insert("connectionProfiles".to_owned(), value);
            }
            if let Some(value) = servers_json {
                map.insert("sourceServers".to_owned(), value);
            }
            if let Some(value) = history_json {
                map.insert("sourceServerWorkspaceHistory".to_owned(), value);
            }
            if let Some(value) = conversations_json {
                map.insert(
                    "remoteConversationWorkspaceBySourceServerId".to_owned(),
                    value,
                );
            }
            map
        })
        .map_err(|error| {
            ServiceError::new(format!(
                "Unable to persist settings file {}: {error}",
                self.settings_file.display()
            ))
        })
    }

    /// Serialized read-modify-write over the persisted directory. The closure
    /// must be synchronous; returning `Some(patch)` writes it atomically before
    /// releasing the lock.
    pub fn update_directory<T>(
        &self,
        operation: impl FnOnce(&mut DirectorySettings) -> ServiceResult<(T, Option<SettingsPatch>)>,
    ) -> ServiceResult<T> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let raw = self.read_raw_unlocked()?;
        let mut directory = Self::parse_directory(&raw)?;
        let (value, patch) = operation(&mut directory)?;
        if let Some(patch) = patch {
            if !patch.is_empty() {
                self.write_patch_unlocked(patch)?;
            }
        }
        Ok(value)
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
