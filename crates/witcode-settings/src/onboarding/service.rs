//! Native port of upstream `onboardingRecordService.ts`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value};
use tokio::sync::Mutex as AsyncMutex;
use witcode_rpc::Error;
use witcode_storage::atomic_file::{atomic_write_text, AtomicWriteOptions};

use crate::error::{storage_error, ServiceResult};
use crate::onboarding::record::{
    parse_record_entry, OnboardingDecision, OnboardingRecordEntry, OnboardingRecordFile,
    OnboardingSettingsSyncPatch,
};
use crate::setting::schema::APP_SETTINGS_OCCUPATIONS;

pub type LoadUserIdFuture = Pin<Box<dyn Future<Output = ServiceResult<Option<String>>> + Send>>;
pub type LoadUserIdFn = Arc<dyn Fn() -> LoadUserIdFuture + Send + Sync>;

pub type HasExistingLocalTaskFuture = Pin<Box<dyn Future<Output = ServiceResult<bool>> + Send>>;
pub type HasExistingLocalTaskFn = Arc<dyn Fn() -> HasExistingLocalTaskFuture + Send + Sync>;

/// Options for [`OnboardingRecordService`] (upstream
/// `CreateOnboardingRecordServiceOptions`).
pub struct OnboardingRecordServiceOptions {
    /// Defaults to `{appConfigDir}/onboarding-record.json`.
    pub record_file: PathBuf,
    pub load_user_id: LoadUserIdFn,
    pub has_existing_local_task: HasExistingLocalTaskFn,
}

impl OnboardingRecordServiceOptions {
    pub fn new(
        record_file: impl Into<PathBuf>,
        load_user_id: LoadUserIdFn,
        has_existing_local_task: HasExistingLocalTaskFn,
    ) -> Self {
        Self {
            record_file: record_file.into(),
            load_user_id,
            has_existing_local_task,
        }
    }
}

/// Convenience loader returning a fixed user id (tests / signed-out wiring).
pub fn static_user_id(user_id: Option<String>) -> LoadUserIdFn {
    Arc::new(move || {
        let value = user_id.clone();
        Box::pin(async move { Ok(value) })
    })
}

/// Convenience evidence probe reporting no existing local task.
pub fn no_existing_local_task() -> HasExistingLocalTaskFn {
    Arc::new(|| Box::pin(async { Ok(false) }))
}

/// Convenience evidence probe reporting an existing local task.
pub fn always_existing_local_task() -> HasExistingLocalTaskFn {
    Arc::new(|| Box::pin(async { Ok(true) }))
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn has_identity_record(file: &OnboardingRecordFile, user_id: Option<&str>) -> bool {
    file.entries
        .iter()
        .any(|entry| entry.user_id.as_deref() == user_id)
        || file
            .decisions
            .iter()
            .any(|decision| decision.user_id.as_deref() == user_id)
}

/// Reads the record file; missing, unreadable or invalid JSON/schema all behave
/// as "never recorded" (warn on unexpected failures, matching upstream).
pub async fn read_record_file(file_path: &Path) -> Option<OnboardingRecordFile> {
    let bytes = match tokio::fs::read(file_path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(
                target: "witcode_settings::onboarding",
                "read onboarding record failed: {error}"
            );
            return None;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let parsed = serde_json::from_str::<Value>(&text)
        .map_err(|error| error.to_string())
        .and_then(|value| crate::onboarding::record::parse_record_file(&value));
    match parsed {
        Ok(file) => Some(file),
        Err(error) => {
            tracing::warn!(
                target: "witcode_settings::onboarding",
                "invalid onboarding record json, treating as missing: {error}"
            );
            None
        }
    }
}

async fn write_record_file(file_path: &Path, file: &OnboardingRecordFile) -> ServiceResult<()> {
    if let Some(parent) = file_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            storage_error(witcode_storage::error::StorageError::io(parent, error))
        })?;
    }
    let content = serde_json::to_string_pretty(file)
        .map_err(|error| Error::new(format!("Unable to serialize onboarding record: {error}")))?;
    atomic_write_text(file_path, &content, &AtomicWriteOptions::default()).map_err(storage_error)
}

/// Native implementation of upstream `IOnboardingRecordService`.
pub struct OnboardingRecordService {
    record_file: PathBuf,
    load_user_id: LoadUserIdFn,
    has_existing_local_task: HasExistingLocalTaskFn,
    write_queue: AsyncMutex<()>,
}

impl OnboardingRecordService {
    pub fn new(options: OnboardingRecordServiceOptions) -> Self {
        Self {
            record_file: options.record_file,
            load_user_id: options.load_user_id,
            has_existing_local_task: options.has_existing_local_task,
            write_queue: AsyncMutex::new(()),
        }
    }

    pub fn record_file(&self) -> &Path {
        &self.record_file
    }

    async fn current_user_id(&self) -> ServiceResult<Option<String>> {
        (self.load_user_id)().await
    }

    pub async fn append_record(&self, device_mid: &str, entry_input: &Value) -> ServiceResult<()> {
        let user_id = self.current_user_id().await?;
        let entry_object = match entry_input {
            Value::Null => Map::new(),
            Value::Object(object) => object.clone(),
            _ => return Err(Error::new("entry must be an object")),
        };
        // Upstream builds `{ userId, ...entry, uploadState: "pending" }`, so an
        // entry object carrying its own userId overrides the service userId.
        let mut record_input = Map::new();
        record_input.insert(
            "userId".to_string(),
            user_id.map(Value::String).unwrap_or(Value::Null),
        );
        for (key, value) in entry_object {
            record_input.insert(key, value);
        }
        record_input.insert(
            "uploadState".to_string(),
            Value::String("pending".to_string()),
        );
        let record_value = Value::Object(record_input);

        let _guard = self.write_queue.lock().await;
        let file_path = self.record_file.clone();
        let existing = read_record_file(&file_path).await;
        let mut file = match existing {
            Some(file) => {
                if file.device_mid != device_mid {
                    tracing::warn!(
                        target: "witcode_settings::onboarding",
                        "deviceMid mismatch, keep existing: {} (incoming: {})",
                        file.device_mid,
                        device_mid
                    );
                }
                file
            }
            None => OnboardingRecordFile::new(device_mid),
        };
        let record = parse_record_entry(&record_value, "entry")
            .map_err(|error| Error::new(format!("Invalid onboarding record entry: {error}")))?;
        let record_user_id = record.user_id.clone();
        match file
            .entries
            .iter()
            .position(|item| item.user_id == record.user_id)
        {
            Some(index) => file.entries[index] = record,
            None => file.entries.push(record),
        }
        file.decisions
            .retain(|decision| decision.user_id != record_user_id);
        write_record_file(&file_path, &file).await
    }

    pub async fn claim_anonymous_record(&self) -> ServiceResult<()> {
        let user_id = match self.current_user_id().await? {
            Some(user_id) if !user_id.is_empty() => user_id,
            _ => return Ok(()),
        };
        let _guard = self.write_queue.lock().await;
        let file_path = self.record_file.clone();
        let Some(mut file) = read_record_file(&file_path).await else {
            return Ok(());
        };
        if has_identity_record(&file, Some(&user_id)) {
            return Ok(());
        }
        if let Some(index) = file
            .entries
            .iter()
            .rposition(|entry| entry.user_id.is_none())
        {
            file.entries[index].user_id = Some(user_id);
            return write_record_file(&file_path, &file).await;
        }
        if let Some(index) = file
            .decisions
            .iter()
            .rposition(|decision| decision.user_id.is_none())
        {
            file.decisions[index].user_id = Some(user_id);
            return write_record_file(&file_path, &file).await;
        }
        Ok(())
    }

    pub async fn should_onboard(&self, device_mid: &str) -> ServiceResult<bool> {
        let user_id = self.current_user_id().await?;
        let existing = read_record_file(&self.record_file).await;
        if let Some(file) = &existing {
            if has_identity_record(file, user_id.as_deref()) {
                return Ok(false);
            }
        }
        if !(self.has_existing_local_task)().await? {
            return Ok(true);
        }
        let _guard = self.write_queue.lock().await;
        let file_path = self.record_file.clone();
        let mut current = read_record_file(&file_path)
            .await
            .unwrap_or_else(|| OnboardingRecordFile::new(device_mid));
        if has_identity_record(&current, user_id.as_deref()) {
            return Ok(false);
        }
        current.decisions.push(OnboardingDecision {
            user_id,
            status: "existing_local_user".to_string(),
            reason: "existing_local_task".to_string(),
            decided_at: now_iso(),
        });
        write_record_file(&file_path, &current).await?;
        Ok(false)
    }

    pub async fn dismiss_onboarding(&self, device_mid: &str) -> ServiceResult<()> {
        let user_id = self.current_user_id().await?;
        let _guard = self.write_queue.lock().await;
        let file_path = self.record_file.clone();
        let mut file = read_record_file(&file_path)
            .await
            .unwrap_or_else(|| OnboardingRecordFile::new(device_mid));
        if file.entries.iter().any(|entry| entry.user_id == user_id) {
            return Ok(());
        }
        let decision = OnboardingDecision {
            user_id: user_id.clone(),
            status: "dismissed".to_string(),
            reason: "user_closed".to_string(),
            decided_at: now_iso(),
        };
        match file
            .decisions
            .iter()
            .position(|item| item.user_id == user_id)
        {
            Some(index) => file.decisions[index] = decision,
            None => file.decisions.push(decision),
        }
        write_record_file(&file_path, &file).await
    }

    pub async fn get_latest_entry(&self) -> ServiceResult<Option<OnboardingRecordEntry>> {
        let user_id = self.current_user_id().await?;
        let Some(file) = read_record_file(&self.record_file).await else {
            return Ok(None);
        };
        Ok(file
            .entries
            .iter()
            .rev()
            .find(|entry| entry.user_id == user_id)
            .cloned())
    }

    pub async fn sync_settings_from_record(
        &self,
    ) -> ServiceResult<Option<OnboardingSettingsSyncPatch>> {
        let user_id = self.current_user_id().await?;
        let Some(file) = read_record_file(&self.record_file).await else {
            return Ok(None);
        };
        let Some(latest) = file
            .entries
            .iter()
            .rev()
            .find(|entry| entry.user_id == user_id)
        else {
            return Ok(None);
        };
        let onboarding_occupation = match latest.occupation.as_deref() {
            Some(occupation) if APP_SETTINGS_OCCUPATIONS.contains(&occupation) => {
                occupation.to_string()
            }
            _ => "other".to_string(),
        };
        Ok(Some(OnboardingSettingsSyncPatch {
            onboarding_occupation,
            proactive_suggestions_enabled: latest.proactive_suggestions_enabled.unwrap_or(false),
            memory_enabled: latest.memory_enabled.unwrap_or(false),
        }))
    }

    pub async fn update_record_preferences(&self, patch: &Value) -> ServiceResult<()> {
        let user_id = self.current_user_id().await?;
        let patch_object = match patch {
            Value::Null => Map::new(),
            Value::Object(object) => object.clone(),
            _ => return Err(Error::new("patch must be an object")),
        };
        let _guard = self.write_queue.lock().await;
        let file_path = self.record_file.clone();
        let Some(mut file) = read_record_file(&file_path).await else {
            return Ok(());
        };
        let Some(index) = file
            .entries
            .iter()
            .rposition(|entry| entry.user_id == user_id)
        else {
            return Ok(());
        };
        let mut entry_value = serde_json::to_value(&file.entries[index]).map_err(|error| {
            Error::new(format!("Unable to serialize onboarding entry: {error}"))
        })?;
        let entry_object = entry_value
            .as_object_mut()
            .ok_or_else(|| Error::new("Invalid onboarding record entry"))?;
        for (key, value) in patch_object {
            entry_object.insert(key, value);
        }
        let next = parse_record_entry(&entry_value, "entry")
            .map_err(|error| Error::new(format!("Invalid onboarding record entry: {error}")))?;
        file.entries[index] = next;
        write_record_file(&file_path, &file).await
    }

    pub async fn get_records(&self) -> ServiceResult<Option<OnboardingRecordFile>> {
        Ok(read_record_file(&self.record_file).await)
    }

    pub async fn clear_records(&self) -> ServiceResult<()> {
        let _guard = self.write_queue.lock().await;
        match tokio::fs::remove_file(&self.record_file).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Error::new(format!(
                "Unable to clear onboarding record {}: {error}",
                self.record_file.display()
            ))),
        }
    }
}
