//! Shared data-sync request/response shapes (upstream `remote-sync.ts`).

use serde_json::{Map, Value as Json};
use witcode_rpc::Value;

use crate::error::{plain_error, SyncResult};
use crate::util::{json_to_value, json_type_name};

#[derive(Debug, Clone)]
pub struct DataSyncImportItem {
    pub key: String,
    /// `createOnly` or `overwrite` (upstream treats anything other than
    /// `createOnly` as overwrite).
    pub mode: String,
    pub expected_target_hash: Option<String>,
}

impl DataSyncImportItem {
    pub fn is_create_only(&self) -> bool {
        self.mode == "createOnly"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSyncImportResultItem {
    pub key: String,
    pub status: &'static str,
    pub error: Option<String>,
}

impl DataSyncImportResultItem {
    pub fn failed(key: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            status: "failed",
            error: Some(error.into()),
        }
    }

    pub fn simple(key: impl Into<String>, status: &'static str) -> Self {
        Self {
            key: key.into(),
            status,
            error: None,
        }
    }

    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("key".to_owned(), Json::String(self.key.clone()));
        map.insert("status".to_owned(), Json::String(self.status.to_owned()));
        if let Some(error) = &self.error {
            map.insert("error".to_owned(), Json::String(error.clone()));
        }
        Json::Object(map)
    }

    pub fn to_value(&self) -> Value {
        json_to_value(self.to_json())
    }
}

#[derive(Debug, Clone, Default)]
pub struct DataSyncWorkspaceMapping {
    pub source_workspace_path: Option<String>,
    pub target_workspace_path: Option<String>,
}

/// Parses `params.keys`.
pub fn parse_keys(params: &Map<String, Json>) -> SyncResult<Vec<String>> {
    match params.get("keys") {
        Some(Json::Array(items)) => {
            let mut keys = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(text) => keys.push(text.clone()),
                    other => {
                        return Err(plain_error(format!(
                            "keys must contain strings (got {})",
                            json_type_name(other)
                        )))
                    }
                }
            }
            Ok(keys)
        }
        Some(other) => Err(plain_error(format!(
            "keys must be an array (got {})",
            json_type_name(other)
        ))),
        None => Err(plain_error("Missing keys")),
    }
}

/// Parses `params.items` (data-sync import item list).
pub fn parse_import_items(params: &Map<String, Json>) -> SyncResult<Vec<DataSyncImportItem>> {
    let Some(Json::Array(items)) = params.get("items") else {
        return match params.get("items") {
            Some(other) => Err(plain_error(format!(
                "items must be an array (got {})",
                json_type_name(other)
            ))),
            None => Err(plain_error("Missing items")),
        };
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(object) = item else {
            return Err(plain_error(format!(
                "items must be objects (got {})",
                json_type_name(item)
            )));
        };
        let key = match object.get("key") {
            Some(Json::String(text)) => text.clone(),
            Some(other) => {
                return Err(plain_error(format!(
                    "item.key must be a string (got {})",
                    json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing item.key")),
        };
        let mode = match object.get("mode") {
            Some(Json::String(text)) => text.clone(),
            Some(other) => {
                return Err(plain_error(format!(
                    "item.mode must be a string (got {})",
                    json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing item.mode")),
        };
        let expected_target_hash = match object.get("expectedTargetHash") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) => Some(text.clone()),
            Some(other) => {
                return Err(plain_error(format!(
                    "item.expectedTargetHash must be a string (got {})",
                    json_type_name(other)
                )))
            }
        };
        parsed.push(DataSyncImportItem {
            key,
            mode,
            expected_target_hash,
        });
    }
    Ok(parsed)
}

/// Parses optional `params.workspace` (`{ sourceWorkspacePath, targetWorkspacePath }`).
pub fn parse_workspace(params: &Map<String, Json>) -> SyncResult<Option<DataSyncWorkspaceMapping>> {
    match params.get("workspace") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(map)) => Ok(Some(DataSyncWorkspaceMapping {
            source_workspace_path: map
                .get("sourceWorkspacePath")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
            target_workspace_path: map
                .get("targetWorkspacePath")
                .and_then(Json::as_str)
                .map(ToOwned::to_owned),
        })),
        Some(other) => Err(plain_error(format!(
            "workspace must be an object (got {})",
            json_type_name(other)
        ))),
    }
}

/// Converts an import result list into `{ results: [...] }`.
pub fn import_results_json(results: &[DataSyncImportResultItem]) -> Json {
    let mut map = Map::new();
    map.insert(
        "results".to_owned(),
        Json::Array(
            results
                .iter()
                .map(DataSyncImportResultItem::to_json)
                .collect(),
        ),
    );
    Json::Object(map)
}

pub fn import_results_value(results: &[DataSyncImportResultItem]) -> Value {
    json_to_value(import_results_json(results))
}
