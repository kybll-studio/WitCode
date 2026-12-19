//! `ModelSelectionService`: WitCode v4.2.0 `model-selection` channel facade.

use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use witcode_provider::{
    resolve_effective_model_selection, resolve_initial_model_selection,
    EffectiveModelSelectionInput, InitialModelSelectionResolution, ModelSelection,
    ModelSelectionProviderKind, SelectionModelView, SelectionProviderView, SelectionRegistryView,
};
use witcode_storage::paths::WitcodePaths;

use crate::catalog::BuiltinCatalog;
use crate::model_rules::resolve_legacy_reasoning_level;
use crate::personal_config::{rule_config, rule_template_id};
use crate::resolver::{serialize_registry_model_config, serialize_registry_provider_config};
use crate::runtime::{ProviderRuntime, RuntimeSnapshot};

const START_PLAN_PROVIDER_IDS: [&str; 2] =
    ["account:zai-start-plan", "account:bigmodel-start-plan"];
const BUILTIN_ACCOUNT_PROVIDER_IDS: [&str; 6] = [
    "account:zai-individual-coding-plan",
    "account:zai-team-coding-plan",
    "account:zai-start-plan",
    "account:bigmodel-individual-coding-plan",
    "account:bigmodel-team-coding-plan",
    "account:bigmodel-start-plan",
];
const OFF_PEAK_PROVIDER_IDS: [&str; 2] = [
    "account:zai-offpeak-idle-plan",
    "account:bigmodel-offpeak-idle-plan",
];

/// Host classifier shared with the managed worker (`createNodeModelSelectionFacade`).
pub fn classify_provider(provider_id: &str) -> ModelSelectionProviderKind {
    if START_PLAN_PROVIDER_IDS.contains(&provider_id) {
        return ModelSelectionProviderKind::Ordinary;
    }
    if BUILTIN_ACCOUNT_PROVIDER_IDS.contains(&provider_id) {
        return ModelSelectionProviderKind::AccountPlan;
    }
    if OFF_PEAK_PROVIDER_IDS.contains(&provider_id) {
        return ModelSelectionProviderKind::AccountOffpeak;
    }
    ModelSelectionProviderKind::Ordinary
}

/// Parsed `getView(input?)` input.
#[derive(Debug, Clone, Default)]
pub struct ModelSelectionViewInput {
    pub selection: Option<ModelSelection>,
}

fn to_selection_registry_view(snapshot: &RuntimeSnapshot) -> SelectionRegistryView {
    let providers = snapshot
        .resolution
        .registry_providers
        .iter()
        .map(|provider| {
            let visibility = match provider.config.get("visibility").and_then(Value::as_str) {
                Some("hidden") => Some(witcode_provider::ProviderVisibility::Hidden),
                Some("visible") => Some(witcode_provider::ProviderVisibility::Visible),
                _ => None,
            };
            let models = provider
                .models
                .iter()
                .map(|model| {
                    let config_value =
                        Value::Object(serialize_registry_model_config(&model.config));
                    let config = serde_json::from_value(config_value).unwrap_or_default();
                    SelectionModelView {
                        model_id: model.model_id.clone(),
                        config,
                    }
                })
                .collect();
            SelectionProviderView {
                provider_id: provider.provider_id.clone(),
                visibility,
                models,
            }
        })
        .collect();
    SelectionRegistryView {
        revision: snapshot.registry_revision.max(0) as u64,
        providers,
    }
}

fn legacy_reasoning_for(
    snapshot: &RuntimeSnapshot,
    catalog: &BuiltinCatalog,
    selection: &ModelSelection,
) -> Option<String> {
    let provider_rule = snapshot
        .resolution
        .effective_providers
        .get_rule(&selection.provider_id)?;
    let provider_config = rule_config(provider_rule);
    let template_id = rule_template_id(provider_rule);
    resolve_legacy_reasoning_level(
        &catalog.legacy_model_rules,
        &snapshot.personal.models,
        &provider_config,
        template_id,
        selection,
    )
}

/// Builds the upstream `ModelSelectionView` JSON shape.
pub fn build_model_selection_view(
    catalog: &BuiltinCatalog,
    snapshot: &RuntimeSnapshot,
    revision: i64,
    input: Option<&ModelSelectionViewInput>,
) -> Value {
    let registry = to_selection_registry_view(snapshot);
    let legacy = |selection: &ModelSelection| legacy_reasoning_for(snapshot, catalog, selection);

    let normalized_default =
        snapshot
            .personal
            .default_model_selection
            .as_ref()
            .and_then(|configured_default| {
                let ordinary = |_provider_id: &str| ModelSelectionProviderKind::Ordinary;
                let legacy_ref: &dyn Fn(&ModelSelection) -> Option<String> = &legacy;
                let mut resolve_input =
                    EffectiveModelSelectionInput::new(Some(configured_default), &registry);
                resolve_input.classify_provider = &ordinary;
                resolve_input.resolve_legacy_reasoning_level = Some(legacy_ref);
                resolve_effective_model_selection(&resolve_input).effective_selection
            });
    let initial = resolve_initial_model_selection(normalized_default.as_ref(), &registry);

    let providers: Vec<Value> = snapshot
        .resolution
        .registry_providers
        .iter()
        .filter(|provider| {
            provider.config.get("visibility").and_then(Value::as_str) != Some("hidden")
        })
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
            obj.insert(
                "config".into(),
                Value::Object(serialize_registry_provider_config(&provider.config)),
            );
            let models: Vec<Value> = provider
                .models
                .iter()
                .map(|model| {
                    json!({
                        "modelId": model.model_id,
                        "config": Value::Object(serialize_registry_model_config(&model.config)),
                    })
                })
                .collect();
            obj.insert("models".into(), Value::Array(models));
            Value::Object(obj)
        })
        .collect();

    let mut view = Map::new();
    view.insert("revision".into(), json!(revision));
    view.insert("providers".into(), Value::Array(providers));
    if !matches!(initial, InitialModelSelectionResolution::None) {
        if let Some(selection) = initial.selection() {
            if let Ok(value) = serde_json::to_value(selection) {
                view.insert("preferredSelection".into(), value);
            }
        }
    }
    if let Some(input) = input {
        let legacy_ref: &dyn Fn(&ModelSelection) -> Option<String> = &legacy;
        let classify = |provider_id: &str| classify_provider(provider_id);
        let mut resolve_input =
            EffectiveModelSelectionInput::new(input.selection.as_ref(), &registry);
        resolve_input.classify_provider = &classify;
        resolve_input.resolve_legacy_reasoning_level = Some(legacy_ref);
        let result = resolve_effective_model_selection(&resolve_input);
        let effective_value = match &result.effective_selection {
            Some(selection) => serde_json::to_value(selection).unwrap_or(Value::Null),
            None => Value::Null,
        };
        view.insert("effectiveSelection".into(), effective_value);
        if let Some(issue) = result.selection_issue {
            view.insert(
                "selectionIssue".into(),
                Value::String(issue.as_str().to_string()),
            );
        }
    }
    Value::Object(view)
}

/// Parses the optional `input` argument of `model-selection.getView`.
pub fn parse_model_selection_view_input(
    input: Option<&Value>,
) -> Result<Option<ModelSelectionViewInput>, String> {
    let Some(value) = input else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let object = value
        .as_object()
        .ok_or_else(|| "input must be an object".to_string())?;
    let selection = match object.get("selection") {
        None | Some(Value::Null) => None,
        Some(selection_value) => Some(ModelSelection::parse_json(selection_value)?),
    };
    Ok(Some(ModelSelectionViewInput { selection }))
}

type ViewListener = Arc<dyn Fn(Value) + Send + Sync>;

struct ModelSelectionState {
    revision: i64,
    listeners: Vec<(u64, ViewListener)>,
    next_listener_id: u64,
}

/// Model selection service facade with its own monotonic view revision and
/// `onDidChange` event stream.
pub struct ModelSelectionService {
    runtime: Arc<ProviderRuntime>,
    state: Arc<Mutex<ModelSelectionState>>,
    runtime_subscription_id: u64,
}

impl std::fmt::Debug for ModelSelectionService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelSelectionService")
            .field("runtime", &self.runtime)
            .finish()
    }
}

impl ModelSelectionService {
    pub fn new(runtime: Arc<ProviderRuntime>) -> Self {
        let state = Arc::new(Mutex::new(ModelSelectionState {
            revision: 0,
            listeners: Vec::new(),
            next_listener_id: 0,
        }));
        let listener_state = Arc::clone(&state);
        let listener_runtime = Arc::clone(&runtime);
        let runtime_subscription_id = runtime.subscribe_changes(Arc::new(move |snapshot| {
            emit_view(&listener_runtime, &listener_state, &snapshot);
        }));
        Self {
            runtime,
            state,
            runtime_subscription_id,
        }
    }

    /// Convenience constructor creating a dedicated runtime from `paths`.
    pub fn from_paths(paths: WitcodePaths) -> Result<Self, String> {
        let runtime = ProviderRuntime::new(paths)?;
        Ok(Self::new(runtime))
    }

    pub fn runtime(&self) -> &Arc<ProviderRuntime> {
        &self.runtime
    }

    pub async fn get_view(&self, input: Option<Value>) -> Result<Value, String> {
        let parsed_input = parse_model_selection_view_input(input.as_ref())?;
        let snapshot = self.runtime.ensure_started().await?;
        let revision = {
            let mut state = lock_state(&self.state);
            let base = snapshot.registry_revision;
            if state.revision < base {
                state.revision = base;
            }
            state.revision
        };
        Ok(build_model_selection_view(
            self.runtime.catalog(),
            &snapshot,
            revision,
            parsed_input.as_ref(),
        ))
    }

    /// Subscribes an `onDidChange` listener receiving `ModelSelectionView` JSON.
    pub fn subscribe(&self, listener: ViewListener) -> u64 {
        let mut state = lock_state(&self.state);
        let id = state.next_listener_id;
        state.next_listener_id += 1;
        state.listeners.push((id, listener));
        id
    }

    pub fn unsubscribe(&self, listener_id: u64) {
        let mut state = lock_state(&self.state);
        state.listeners.retain(|(id, _)| *id != listener_id);
    }

    /// Mirrors upstream `createModelSelectionService(...).dispose()`.
    pub fn dispose(&self) {
        self.runtime
            .unsubscribe_changes(self.runtime_subscription_id);
        let mut state = lock_state(&self.state);
        state.listeners.clear();
    }
}

impl Drop for ModelSelectionService {
    fn drop(&mut self) {
        self.runtime
            .unsubscribe_changes(self.runtime_subscription_id);
    }
}

fn lock_state(
    mutex: &Mutex<ModelSelectionState>,
) -> std::sync::MutexGuard<'_, ModelSelectionState> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn emit_view(
    runtime: &Arc<ProviderRuntime>,
    state: &Arc<Mutex<ModelSelectionState>>,
    snapshot: &Arc<RuntimeSnapshot>,
) {
    let (revision, listeners) = {
        let mut guard = lock_state(state);
        guard.revision += 1;
        let base = snapshot.registry_revision;
        if guard.revision < base {
            guard.revision = base;
        }
        let listeners: Vec<_> = guard.listeners.iter().map(|(_, l)| Arc::clone(l)).collect();
        (guard.revision, listeners)
    };
    let view = build_model_selection_view(runtime.catalog(), snapshot, revision, None);
    for listener in listeners {
        listener(view.clone());
    }
}
