//! `ProviderSettingsService`: WitCode v4.2.0 `provider-settings` channel facade.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::catalog::BuiltinCatalog;
use crate::connectivity::{run_connectivity_test, ConnectivityTestInput};
use crate::json_config::{parse_model_config_sparse, parse_provider_config_sparse, JsonMap};
use crate::runtime::{
    CreatePersonalProviderInput, ProviderRuleMetadata, ProviderRuntime, ResolveModelConfigInput,
    RuntimeSnapshot, SavePersonalModelDraftInput,
};

/// Builds the upstream `ProviderSettingsView` JSON shape from a snapshot.
pub fn build_provider_settings_view(catalog: &BuiltinCatalog, snapshot: &RuntimeSnapshot) -> Value {
    let executable_ids: HashSet<&str> = snapshot
        .resolution
        .registry_providers
        .iter()
        .map(|provider| provider.provider_id.as_str())
        .collect();
    let visible_providers: Vec<_> = snapshot
        .resolution
        .resolved_providers
        .iter()
        .filter(|provider| {
            provider.config.get("visibility").and_then(Value::as_str) != Some("hidden")
        })
        .collect();
    let provider_order: Vec<Value> = visible_providers
        .iter()
        .filter(|provider| {
            provider.config.get("group").and_then(Value::as_str) == Some("standard-personal")
        })
        .map(|provider| Value::String(provider.provider_id.clone()))
        .collect();
    let providers: Vec<Value> = visible_providers
        .iter()
        .map(|provider| {
            let mut obj = Map::new();
            obj.insert(
                "providerId".into(),
                Value::String(provider.provider_id.clone()),
            );
            if let Some(provider_name) = &provider.provider_name {
                obj.insert("providerName".into(), Value::String(provider_name.clone()));
            }
            if let Some(template_id) = &provider.template_id {
                obj.insert("templateId".into(), Value::String(template_id.clone()));
            }
            obj.insert("enabled".into(), Value::Bool(provider.enabled));
            obj.insert(
                "executable".into(),
                Value::Bool(executable_ids.contains(provider.provider_id.as_str())),
            );
            if let Some(template_config) = &provider.template_config {
                obj.insert(
                    "templateConfig".into(),
                    Value::Object(template_config.clone()),
                );
            }
            if let Some(effective_builtin_config) = &provider.effective_builtin_config {
                obj.insert(
                    "effectiveBuiltinConfig".into(),
                    Value::Object(effective_builtin_config.clone()),
                );
            }
            if let Some(personal_config) = snapshot.personal.provider_config(&provider.provider_id)
            {
                obj.insert(
                    "personalConfig".into(),
                    Value::Object(personal_config.clone()),
                );
            }
            obj.insert(
                "effectiveConfig".into(),
                Value::Object(provider.config.clone()),
            );
            obj.insert(
                "issues".into(),
                serde_json::to_value(&provider.provider_issues).unwrap_or_else(|_| json!([])),
            );
            let models: Vec<Value> = provider
                .models
                .iter()
                .map(|model| {
                    let mut model_obj = Map::new();
                    model_obj.insert("kind".into(), Value::String("candidate".into()));
                    model_obj.insert("modelId".into(), Value::String(model.model_id.clone()));
                    model_obj.insert("builtin".into(), Value::Bool(model.builtin));
                    model_obj.insert(
                        "effectiveBuiltinConfig".into(),
                        Value::Object(model.effective_builtin_config.clone()),
                    );
                    if let Some(exact) = snapshot
                        .personal
                        .models
                        .get_exact(&provider.provider_id, &model.model_id)
                    {
                        model_obj.insert("personalExactConfig".into(), Value::Object(exact));
                    }
                    if let Some(rule) = snapshot
                        .personal
                        .models
                        .get_exact_rule(&provider.provider_id, &model.model_id)
                    {
                        model_obj.insert("useRecommendedConfig".into(), Value::Bool(!rule.manual));
                    }
                    model_obj.insert(
                        "effectiveConfig".into(),
                        Value::Object(model.config.clone()),
                    );
                    model_obj.insert("enabled".into(), Value::Bool(model.enabled));
                    model_obj.insert("executable".into(), Value::Bool(model.executable));
                    model_obj.insert("selectable".into(), Value::Bool(model.selectable));
                    model_obj.insert(
                        "issues".into(),
                        serde_json::to_value(&model.issues).unwrap_or_else(|_| json!([])),
                    );
                    Value::Object(model_obj)
                })
                .collect();
            obj.insert("models".into(), Value::Array(models));
            Value::Object(obj)
        })
        .collect();
    let provider_templates: Vec<Value> = catalog
        .templates
        .iter()
        .map(|template| {
            json!({
                "templateId": template.template_id,
                "templateNameMap": Value::Object(template.template_name_map.clone()),
                "config": Value::Object(template.config.clone()),
            })
        })
        .collect();
    json!({
        "revision": snapshot.registry_revision,
        "providerTemplates": provider_templates,
        "providerOrder": provider_order,
        "providers": providers,
    })
}

/// Provider settings service facade.
pub struct ProviderSettingsService {
    runtime: Arc<ProviderRuntime>,
}

impl ProviderSettingsService {
    pub fn new(runtime: Arc<ProviderRuntime>) -> Self {
        Self { runtime }
    }

    /// Convenience constructor creating a dedicated runtime from `paths`.
    pub fn from_paths(paths: witcode_storage::paths::WitcodePaths) -> Result<Self, String> {
        let runtime = ProviderRuntime::new(paths)?;
        Ok(Self::new(runtime))
    }

    pub fn runtime(&self) -> &Arc<ProviderRuntime> {
        &self.runtime
    }

    pub async fn get_view(&self) -> Result<Value, String> {
        let snapshot = self.runtime.ensure_started().await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn refresh(&self, reason: &str) -> Result<Value, String> {
        let snapshot = self.runtime.refresh(reason).await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn create_personal_provider(
        &self,
        input: CreatePersonalProviderInput,
    ) -> Result<Value, String> {
        let result = self.runtime.create_personal_provider(input).await?;
        let view = build_provider_settings_view(self.runtime.catalog(), &result.snapshot);
        Ok(json!({
            "providerId": result.provider_id,
            "view": view,
        }))
    }

    pub async fn resolve_model_config(
        &self,
        input: ResolveModelConfigInput,
    ) -> Result<Value, String> {
        self.runtime.resolve_model_config(input).await
    }

    pub async fn save_personal_provider_overlay(
        &self,
        provider_id: &str,
        config: JsonMap,
        metadata: Option<ProviderRuleMetadata>,
    ) -> Result<Value, String> {
        let snapshot = self
            .runtime
            .save_personal_provider_overlay(provider_id, config, metadata)
            .await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn delete_personal_provider(&self, provider_id: &str) -> Result<Value, String> {
        let snapshot = self.runtime.delete_personal_provider(provider_id).await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn reorder_personal_providers(
        &self,
        provider_ids: &[String],
    ) -> Result<Value, String> {
        let snapshot = self
            .runtime
            .reorder_personal_providers(provider_ids)
            .await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn reorder_personal_models(
        &self,
        provider_id: &str,
        model_ids: &[String],
    ) -> Result<Value, String> {
        let snapshot = self
            .runtime
            .reorder_personal_models(provider_id, model_ids)
            .await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn add_personal_model(
        &self,
        provider_id: &str,
        model_id: &str,
        config: JsonMap,
        use_recommended_config: Option<bool>,
    ) -> Result<Value, String> {
        let snapshot = self
            .runtime
            .add_personal_model(provider_id, model_id, config, use_recommended_config)
            .await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn rename_personal_model(
        &self,
        provider_id: &str,
        current_model_id: &str,
        next_model_id: &str,
    ) -> Result<Value, String> {
        let snapshot = self
            .runtime
            .rename_personal_model(provider_id, current_model_id, next_model_id)
            .await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn delete_personal_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<Value, String> {
        let snapshot = self
            .runtime
            .delete_personal_model(provider_id, model_id)
            .await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn save_personal_model_draft(
        &self,
        input: SavePersonalModelDraftInput,
    ) -> Result<Value, String> {
        let snapshot = self.runtime.save_personal_model_draft(input).await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn set_personal_model_enabled(
        &self,
        provider_id: &str,
        model_id: &str,
        enabled: bool,
    ) -> Result<Value, String> {
        let snapshot = self
            .runtime
            .set_personal_model_enabled(provider_id, model_id, enabled)
            .await?;
        Ok(build_provider_settings_view(
            self.runtime.catalog(),
            &snapshot,
        ))
    }

    pub async fn test_model_connectivity(
        &self,
        input: ConnectivityTestInput,
    ) -> Result<Value, String> {
        run_connectivity_test(&self.runtime, &input).await
    }

    /// Subscribes a raw `onDidChange` handler receiving `ProviderSettingsView`
    /// JSON values. Returns a subscription id for [`unsubscribe_view`].
    pub fn subscribe_view(&self, listener: Arc<dyn Fn(Value) + Send + Sync>) -> u64 {
        let runtime = Arc::clone(&self.runtime);
        self.runtime.subscribe_changes(Arc::new(move |snapshot| {
            let view = build_provider_settings_view(runtime.catalog(), &snapshot);
            listener(view);
        }))
    }

    pub fn unsubscribe_view(&self, subscription_id: u64) {
        self.runtime.unsubscribe_changes(subscription_id);
    }
}

// ============================================================================
// Wire input parsing helpers
// ============================================================================

fn optional_string_property(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn required_string_property(object: &Map<String, Value>, key: &str) -> Result<String, String> {
    match object.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(format!("{key} must be a string")),
        None => Err(format!("Missing argument: {key}")),
    }
}

pub fn parse_create_provider_input(
    input: Option<&Value>,
) -> Result<CreatePersonalProviderInput, String> {
    let Some(Value::Object(object)) = input else {
        if input.is_some() && !input.is_some_and(Value::is_null) {
            return Err("input must be an object".to_string());
        }
        return Ok(CreatePersonalProviderInput::default());
    };
    let initial_config = match object.get("initialConfig") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_provider_config_sparse(value)?),
    };
    Ok(CreatePersonalProviderInput {
        template_id: optional_string_property(object, "templateId")?,
        provider_name: optional_string_property(object, "providerName")?,
        locale: optional_string_property(object, "locale")?,
        initial_config,
    })
}

pub fn parse_provider_rule_metadata(
    metadata: Option<&Value>,
) -> Result<Option<ProviderRuleMetadata>, String> {
    let Some(Value::Object(object)) = metadata else {
        if metadata.is_some() && !metadata.is_some_and(Value::is_null) {
            return Err("metadata must be an object".to_string());
        }
        return Ok(None);
    };
    let nullable_string = |key: &str| -> Result<Option<Option<String>>, String> {
        match object.get(key) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(Value::String(text)) => Ok(Some(Some(text.clone()))),
            Some(_) => Err(format!("metadata.{key} must be a string or null")),
        }
    };
    let enabled = match object.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err("metadata.enabled must be a boolean".to_string()),
    };
    Ok(Some(ProviderRuleMetadata {
        template_id: nullable_string("templateId")?,
        provider_name: nullable_string("providerName")?,
        enabled,
    }))
}

pub fn parse_resolve_model_config_input(input: &Value) -> Result<ResolveModelConfigInput, String> {
    let object = input
        .as_object()
        .ok_or_else(|| "input must be an object".to_string())?;
    let provider_id = required_string_property(object, "providerId")?;
    if let Some(personal_config_value) = object.get("personalConfig") {
        let model_id = required_string_property(object, "modelId")?;
        let original_model_id = required_string_property(object, "originalModelId")?;
        let personal_config = parse_model_config_sparse(personal_config_value)?;
        Ok(ResolveModelConfigInput {
            provider_id,
            model_id,
            original_model_id: Some(original_model_id),
            personal_config: Some(personal_config),
        })
    } else {
        let model_id = required_string_property(object, "modelId")?;
        Ok(ResolveModelConfigInput {
            provider_id,
            model_id,
            original_model_id: None,
            personal_config: None,
        })
    }
}

pub fn parse_save_personal_model_draft_input(
    input: &Value,
) -> Result<SavePersonalModelDraftInput, String> {
    let object = input
        .as_object()
        .ok_or_else(|| "input must be an object".to_string())?;
    let provider_id = required_string_property(object, "providerId")?;
    let original_model_id = required_string_property(object, "originalModelId")?;
    let next_model_id = required_string_property(object, "nextModelId")?;
    let personal_config = object
        .get("personalConfig")
        .cloned()
        .ok_or_else(|| "Missing argument: personalConfig".to_string())?;
    let use_recommended_config = match object.get("useRecommendedConfig") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err("useRecommendedConfig must be a boolean".to_string()),
    };
    let based_on_revision = match object.get("basedOnRevision") {
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| "basedOnRevision must be an integer".to_string())?,
        Some(_) => return Err("basedOnRevision must be an integer".to_string()),
        None => return Err("Missing argument: basedOnRevision".to_string()),
    };
    Ok(SavePersonalModelDraftInput {
        provider_id,
        original_model_id,
        next_model_id,
        personal_config,
        use_recommended_config,
        based_on_revision,
    })
}

pub fn parse_connectivity_input(input: &Value) -> Result<ConnectivityTestInput, String> {
    let object = input
        .as_object()
        .ok_or_else(|| "input must be an object".to_string())?;
    let provider_id = required_string_property(object, "providerId")?;
    let model_id = required_string_property(object, "modelId")?;
    Ok(ConnectivityTestInput {
        workspace_path: optional_string_property(object, "workspacePath")?,
        workspace_identity: optional_string_property(object, "workspaceIdentity")?,
        provider_id,
        model_id,
    })
}
