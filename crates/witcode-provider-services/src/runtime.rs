//! Provider runtime: personal provider config repository, published registry
//! snapshot and the upstream `ProviderConfigService` + `ProviderSettingsFacade`
//! mutation surface.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use witcode_storage::paths::WitcodePaths;

use crate::catalog::BuiltinCatalog;
use crate::entitlement::{AccountEntitlementSnapshot, AccountEntitlementSource};
use crate::json_config::{
    access_is_zhipu_account, is_structurally_empty, overlay_model_config, overlay_provider_config,
    parse_model_config_sparse, parse_provider_config_sparse, validate_model_config_complete,
    JsonMap,
};
use crate::model_rules::{resolve_effective_config, ExactModelRules, ModelRuleIdentity};
use crate::personal_config::{
    decode_provider_config_file, encode_provider_config_file, rule_config, rule_provider_id,
    rule_template_id, same_personal_config, PersonalConfigStore, PersonalSnapshot, PersonalUpdate,
    PERSONAL_CONFIG_SCHEMA_VERSION,
};
use crate::resolver::{
    resolve_owned_order, resolve_provider_config_with_entitlements, OrderedProviderRuleMap,
    ProviderResolution,
};

const DEFAULT_PROVIDER_ID_SEED: &str = "new-provider";
const STANDARD_PERSONAL_GROUP: &str = "standard-personal";

/// Immutable published provider snapshot (registry + config layers).
#[derive(Debug)]
pub struct RuntimeSnapshot {
    pub registry_revision: i64,
    /// `JSON.stringify([witcodeBuiltinRevision, personalRevision])`.
    pub source_config_revision: String,
    pub personal_revision: String,
    pub personal: Arc<PersonalSnapshot>,
    pub resolution: Arc<ProviderResolution>,
    pub degraded: bool,
}

type ChangeListener = Arc<dyn Fn(Arc<RuntimeSnapshot>) + Send + Sync>;

struct RuntimeState {
    snapshot: Option<Arc<RuntimeSnapshot>>,
    listeners: Vec<(u64, ChangeListener)>,
    next_listener_id: u64,
}

/// Cached personal-config read keyed by the exact raw file bytes (or file
/// absence). Matching bytes guarantee the decoded snapshot is identical, so
/// the hot `ensure_started` path avoids JSON decoding, validation and
/// canonicalization when the file did not change; any content edit (including
/// a same-size/same-mtime replacement) changes the bytes and misses the cache.
struct CachedPersonalRead {
    raw: Option<Vec<u8>>,
    snapshot: Arc<PersonalSnapshot>,
    degraded: bool,
}

/// Shared provider runtime used by provider-settings, model-selection and the
/// provisioning target service.
pub struct ProviderRuntime {
    paths: WitcodePaths,
    catalog: Arc<BuiltinCatalog>,
    store: PersonalConfigStore,
    entitlement_source: Option<Arc<dyn AccountEntitlementSource>>,
    personal_cache: Mutex<Option<CachedPersonalRead>>,
    resolution_builds: AtomicU64,
    state: Mutex<RuntimeState>,
    op_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ProviderRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderRuntime")
            .field("paths", &self.paths)
            .field(
                "entitlement_source",
                &self.entitlement_source.as_ref().map(|_| "<source>"),
            )
            .field(
                "resolution_builds",
                &self.resolution_builds.load(Ordering::Relaxed),
            )
            .finish()
    }
}

fn read_raw_file(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn lock_state(mutex: &Mutex<RuntimeState>) -> std::sync::MutexGuard<'_, RuntimeState> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ProviderRuntime {
    /// Creates a runtime with the bundled built-in provider catalog. Built-in
    /// account providers stay fail-closed (`entitled: false`) unless an
    /// entitlement source is supplied via [`Self::with_entitlement_source`].
    pub fn new(paths: WitcodePaths) -> Result<Arc<Self>, String> {
        let catalog = BuiltinCatalog::bundled()?;
        Ok(Self::with_catalog(paths, catalog))
    }

    /// Creates a runtime with an explicit built-in catalog (account providers
    /// fail closed).
    pub fn with_catalog(paths: WitcodePaths, catalog: Arc<BuiltinCatalog>) -> Arc<Self> {
        Self::build(paths, catalog, None)
    }

    /// Creates a runtime with the bundled catalog and an account provider
    /// entitlement source (production host wiring).
    pub fn with_entitlement_source(
        paths: WitcodePaths,
        source: Arc<dyn AccountEntitlementSource>,
    ) -> Result<Arc<Self>, String> {
        let catalog = BuiltinCatalog::bundled()?;
        Ok(Self::with_catalog_and_entitlement_source(
            paths, catalog, source,
        ))
    }

    /// Creates a runtime with an explicit catalog and account provider
    /// entitlement source.
    pub fn with_catalog_and_entitlement_source(
        paths: WitcodePaths,
        catalog: Arc<BuiltinCatalog>,
        source: Arc<dyn AccountEntitlementSource>,
    ) -> Arc<Self> {
        Self::build(paths, catalog, Some(source))
    }

    fn build(
        paths: WitcodePaths,
        catalog: Arc<BuiltinCatalog>,
        entitlement_source: Option<Arc<dyn AccountEntitlementSource>>,
    ) -> Arc<Self> {
        let store = PersonalConfigStore::new(paths.provider_config_file());
        Arc::new(Self {
            paths,
            catalog,
            store,
            entitlement_source,
            personal_cache: Mutex::new(None),
            resolution_builds: AtomicU64::new(0),
            state: Mutex::new(RuntimeState {
                snapshot: None,
                listeners: Vec::new(),
                next_listener_id: 0,
            }),
            op_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    pub fn catalog(&self) -> &Arc<BuiltinCatalog> {
        &self.catalog
    }

    pub fn personal_config_file_path(&self) -> &std::path::Path {
        self.store.file_path()
    }

    /// Reads the personal provider config repository without publishing.
    pub(crate) fn read_personal_snapshot_now(
        &self,
    ) -> Result<crate::personal_config::PersonalReadOutcome, String> {
        self.store.read_now()
    }

    /// Subscribes to published snapshot changes (including the initial start
    /// snapshot). Returns a listener id for [`unsubscribe_changes`].
    pub fn subscribe_changes(&self, listener: ChangeListener) -> u64 {
        let mut state = lock_state(&self.state);
        let id = state.next_listener_id;
        state.next_listener_id += 1;
        state.listeners.push((id, listener));
        id
    }

    pub fn unsubscribe_changes(&self, id: u64) {
        let mut state = lock_state(&self.state);
        state
            .listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }

    /// Returns the currently published snapshot if the runtime has started.
    pub fn current_snapshot(&self) -> Option<Arc<RuntimeSnapshot>> {
        lock_state(&self.state).snapshot.clone()
    }

    fn source_config_revision(
        &self,
        personal_revision: &str,
        entitlement: Option<&AccountEntitlementSnapshot>,
    ) -> String {
        match entitlement {
            Some(entitlement) => serde_json::to_string(&json!([
                self.catalog.revision,
                personal_revision,
                entitlement.revision
            ]))
            .unwrap_or_else(|_| {
                format!(
                    "[{:?},{:?},{:?}]",
                    self.catalog.revision, personal_revision, entitlement.revision
                )
            }),
            None => serde_json::to_string(&json!([self.catalog.revision, personal_revision]))
                .unwrap_or_else(|_| {
                    format!("[{:?},{:?}]", self.catalog.revision, personal_revision)
                }),
        }
    }

    fn install_snapshot(
        &self,
        personal: Arc<PersonalSnapshot>,
        degraded: bool,
    ) -> Arc<RuntimeSnapshot> {
        let entitlement = self
            .entitlement_source
            .as_ref()
            .map(|source| source.resolve(&self.catalog));
        let source_config_revision =
            self.source_config_revision(&personal.revision, entitlement.as_ref());
        // Short-circuit on unchanged source revisions (catalog + personal
        // config + entitlement) before rebuilding the whole provider
        // resolution: unchanged sources reuse the published snapshot.
        if let Some(existing) = self.matching_snapshot(&source_config_revision) {
            return existing;
        }
        self.resolution_builds.fetch_add(1, Ordering::Relaxed);
        let resolution = Arc::new(resolve_provider_config_with_entitlements(
            &self.catalog,
            &personal,
            entitlement.as_ref(),
        ));
        let snapshot = {
            let mut state = lock_state(&self.state);
            if let Some(existing) = &state.snapshot {
                if existing.source_config_revision == source_config_revision {
                    return Arc::clone(existing);
                }
            }
            let registry_revision = state
                .snapshot
                .as_ref()
                .map(|previous| previous.registry_revision + 1)
                .unwrap_or(1);
            let snapshot = Arc::new(RuntimeSnapshot {
                registry_revision,
                source_config_revision,
                personal_revision: personal.revision.clone(),
                personal,
                resolution,
                degraded,
            });
            state.snapshot = Some(Arc::clone(&snapshot));
            snapshot
        };
        let listeners: Vec<ChangeListener> = {
            let state = lock_state(&self.state);
            state.listeners.iter().map(|(_, l)| Arc::clone(l)).collect()
        };
        for listener in listeners {
            listener(Arc::clone(&snapshot));
        }
        snapshot
    }

    fn matching_snapshot(&self, source_config_revision: &str) -> Option<Arc<RuntimeSnapshot>> {
        let state = lock_state(&self.state);
        state
            .snapshot
            .as_ref()
            .filter(|existing| existing.source_config_revision == source_config_revision)
            .map(Arc::clone)
    }

    /// Reads the personal config snapshot, reusing the cached decoded snapshot
    /// when the raw file bytes (or file absence) are unchanged. When the file
    /// changed, the store performs the full decode/canonicalization path; the
    /// result is cached only if the file bytes were stable across that read.
    fn read_personal_snapshot_cached(&self) -> Result<(Arc<PersonalSnapshot>, bool), String> {
        let path = self.store.file_path();
        let raw = match read_raw_file(path) {
            Ok(raw) => raw,
            Err(_) => {
                // Read error (non-NotFound): let the store produce the
                // degraded outcome; never serve a stale cached snapshot.
                let outcome = self.store.read_now()?;
                return Ok((Arc::new(outcome.snapshot), outcome.degraded));
            }
        };
        if let Some((snapshot, degraded)) = self.cached_personal_read(&raw) {
            return Ok((snapshot, degraded));
        }
        let outcome = self.store.read_now()?;
        let snapshot = Arc::new(outcome.snapshot);
        let stable = matches!(read_raw_file(path), Ok(after) if after == raw);
        if stable {
            let mut cache = self
                .personal_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *cache = Some(CachedPersonalRead {
                raw,
                snapshot: Arc::clone(&snapshot),
                degraded: outcome.degraded,
            });
        }
        Ok((snapshot, outcome.degraded))
    }

    fn cached_personal_read(&self, raw: &Option<Vec<u8>>) -> Option<(Arc<PersonalSnapshot>, bool)> {
        let cache = self
            .personal_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .as_ref()
            .filter(|entry| entry.raw.as_ref() == raw.as_ref())
            .map(|entry| (Arc::clone(&entry.snapshot), entry.degraded))
    }

    fn read_and_install(&self) -> Result<Arc<RuntimeSnapshot>, String> {
        let (personal, degraded) = self.read_personal_snapshot_cached()?;
        Ok(self.install_snapshot(personal, degraded))
    }

    /// Starts the runtime if needed (mirrors `ProviderRegistryService.start`).
    pub async fn ensure_started(&self) -> Result<Arc<RuntimeSnapshot>, String> {
        let _guard = self.op_lock.lock().await;
        self.ensure_started_locked()
    }

    fn ensure_started_locked(&self) -> Result<Arc<RuntimeSnapshot>, String> {
        if self.entitlement_source.is_none() {
            if let Some(snapshot) = self.current_snapshot() {
                return Ok(snapshot);
            }
        }
        // With an entitlement source, re-evaluate the account provider
        // entitlement snapshot (credentials / settings / JWT expiry) on every
        // start check so stale entitlements never survive without an explicit
        // `refresh`. The personal config and entitlement reads are cached by
        // raw source bytes, and unchanged source revisions short-circuit
        // before the expensive provider resolution runs.
        self.read_and_install()
    }

    /// Explicit refresh: re-reads the personal config file from disk and
    /// publishes a new registry snapshot when the source revisions changed.
    pub async fn refresh(&self, reason: &str) -> Result<Arc<RuntimeSnapshot>, String> {
        let _guard = self.op_lock.lock().await;
        if self.current_snapshot().is_none() {
            self.ensure_started_locked()?;
        }
        tracing::debug!(reason, "refreshing provider runtime");
        self.read_and_install()
    }

    /// Runs a locked personal config update and publishes the resulting
    /// snapshot. Public to the crate for the provisioning target's CAS writes.
    pub(crate) async fn personal_update<T, F>(
        &self,
        transform: F,
    ) -> Result<(PersonalSnapshot, T, bool), String>
    where
        T: Send,
        F: FnOnce(&PersonalSnapshot) -> Result<(Option<PersonalUpdate>, T), String> + Send,
    {
        self.store.update(transform).await
    }

    /// Publishes the latest on-disk personal config (used after CAS writes from
    /// the provisioning target).
    pub(crate) async fn refresh_after_external_write(
        &self,
        reason: &str,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        let _guard = self.op_lock.lock().await;
        if self.current_snapshot().is_none() {
            self.ensure_started_locked()?;
        }
        tracing::debug!(reason, "refreshing provider runtime after external write");
        self.read_and_install()
    }

    async fn mutate<T, Prepare, Transform>(
        &self,
        reason: &str,
        prepare: Prepare,
    ) -> Result<(Arc<RuntimeSnapshot>, T), String>
    where
        T: Send,
        Prepare: FnOnce(&Arc<RuntimeSnapshot>, &Arc<BuiltinCatalog>) -> Result<Transform, String>,
        Transform: FnOnce(&PersonalSnapshot) -> Result<(Option<PersonalUpdate>, T), String>
            + Send
            + 'static,
    {
        let _guard = self.op_lock.lock().await;
        let snapshot = self.ensure_started_locked()?;
        let transform = prepare(&snapshot, &self.catalog)?;
        let (_, value, _written) = self.store.update(transform).await?;
        let next_snapshot = self.read_and_install()?;
        tracing::debug!(reason, "provider settings mutation applied");
        Ok((next_snapshot, value))
    }

    fn require_snapshot(&self) -> Result<Arc<RuntimeSnapshot>, String> {
        self.current_snapshot()
            .ok_or_else(|| "ProviderRuntime 尚未 start()".to_string())
    }

    // ── Resolve model config ────────────────────────────────────────────────

    /// Mirrors `ProviderSettingsFacade.resolveModelConfig`.
    pub async fn resolve_model_config(
        &self,
        input: ResolveModelConfigInput,
    ) -> Result<Value, String> {
        self.ensure_started().await?;
        let snapshot = self.require_snapshot()?;
        let provider_rule = snapshot
            .resolution
            .effective_providers
            .get_rule(&input.provider_id)
            .cloned()
            .ok_or_else(|| format!("Provider 不存在: {}", input.provider_id))?;
        let provider_config = rule_config(&provider_rule);
        let template_id = rule_template_id(&provider_rule);
        let api = provider_config.get("api").and_then(Value::as_object);
        let api_type = api.and_then(|api| api.get("type")).and_then(Value::as_str);
        let base_url = api
            .and_then(|api| api.get("baseUrl"))
            .and_then(Value::as_str);
        let path = vec![
            "providers".to_string(),
            input.provider_id.clone(),
            "models".to_string(),
            input.model_id.clone(),
        ];
        let identity = ModelRuleIdentity {
            provider_id: &input.provider_id,
            template_id,
            model_id: &input.model_id,
            api_type,
            base_url,
        };
        match input.personal_config {
            None => {
                let config = resolve_effective_config(
                    self.catalog.model_rules_ref(),
                    &snapshot.personal.models,
                    &identity,
                );
                let issues = validate_model_config_complete(&Value::Object(config.clone()), &path);
                Ok(json!({
                    "inheritedConfig": Value::Object(config.clone()),
                    "effectiveConfig": Value::Object(config),
                    "issues": issues,
                }))
            }
            Some(personal_config) => {
                let inherited = self.catalog.model_rules.resolve(&identity);
                let mut personal_rules = snapshot.personal.models.clone();
                if let Some(original_model_id) = &input.original_model_id {
                    if original_model_id != &input.model_id {
                        personal_rules = personal_rules.rename_exact_model(
                            &input.provider_id,
                            original_model_id,
                            &input.model_id,
                        );
                    }
                }
                personal_rules = personal_rules.set_exact(
                    &input.provider_id,
                    &input.model_id,
                    personal_config,
                    Some(true),
                )?;
                let config = resolve_effective_config(
                    self.catalog.model_rules_ref(),
                    &personal_rules,
                    &identity,
                );
                let issues = validate_model_config_complete(&Value::Object(config.clone()), &path);
                Ok(json!({
                    "inheritedConfig": Value::Object(inherited),
                    "effectiveConfig": Value::Object(config),
                    "issues": issues,
                }))
            }
        }
    }

    // ── Provider settings mutations ─────────────────────────────────────────

    /// Mirrors `ProviderConfigService.createPersonalProvider`.
    pub async fn create_personal_provider(
        &self,
        input: CreatePersonalProviderInput,
    ) -> Result<CreatePersonalProviderResult, String> {
        let template_id_raw = input
            .template_id
            .as_deref()
            .map(str::trim)
            .map(str::to_string);
        let template_id = template_id_raw.filter(|value| !value.is_empty());
        if let Some(template_id) = &template_id {
            if self.catalog.template(template_id).is_none() {
                return Err(format!("Provider Template 不存在: {template_id}"));
            }
        }
        let initial_config = input.initial_config.clone().unwrap_or_default();
        if initial_config.contains_key("group") {
            return Err("initialConfig 不能包含 group".to_string());
        }
        if initial_config.contains_key("builtinModelIds") {
            return Err("initialConfig 不能包含 builtinModelIds".to_string());
        }
        if initial_config
            .get("access")
            .is_some_and(access_is_zhipu_account)
        {
            return Err(
                "initialConfig 不允许声明 zhipu-account Access：个人 Provider 仅支持 API Key Access"
                    .to_string(),
            );
        }
        let template_id_for_prepare = template_id.clone();
        let provider_name = input.provider_name.clone();
        let locale = input.locale.clone().unwrap_or_else(|| "en-US".to_string());
        let (snapshot, provider_id) = self
            .mutate("create-provider", move |_snapshot, catalog| {
                let catalog = Arc::clone(catalog);
                let template_id = template_id_for_prepare.clone();
                let provider_name = provider_name.clone();
                let locale = locale.clone();
                let initial_config = initial_config.clone();
                Ok(move |current: &PersonalSnapshot| {
                    let mut occupied: HashSet<String> =
                        catalog.builtin_provider_ids().into_iter().collect();
                    for id in current.provider_ids() {
                        occupied.insert(id);
                    }
                    let provider_id = next_personal_provider_id(&occupied, template_id.as_deref());
                    let effective_baselines =
                        resolve_personal_provider_baselines(&catalog, &current.providers);
                    let seed = provider_name.unwrap_or_else(|| {
                        match template_id
                            .as_deref()
                            .and_then(|template_id| catalog.template(template_id))
                        {
                            Some(template) => template.display_name(&locale),
                            None => DEFAULT_PROVIDER_ID_SEED.to_string(),
                        }
                    });
                    let label = next_personal_provider_label(&seed, &effective_baselines);
                    let mut base_config = Map::new();
                    base_config.insert(
                        "group".into(),
                        Value::String(STANDARD_PERSONAL_GROUP.to_string()),
                    );
                    if template_id.is_none() {
                        base_config.insert("access".into(), json!({ "type": "api-key" }));
                    }
                    base_config.insert("personalModelIds".into(), Value::Array(Vec::new()));
                    base_config.insert("modelOrder".into(), Value::Array(Vec::new()));
                    let config = overlay_provider_config(&base_config, &initial_config);
                    let mut providers = current.providers.clone();
                    let rule = make_provider_rule(
                        &provider_id,
                        template_id.clone().map(Some),
                        Some(Some(label)),
                        None,
                        config,
                    );
                    set_provider_rule(&mut providers, rule);
                    let provider_order = append_current_provider_order(
                        &providers,
                        current.provider_order.as_deref(),
                        &provider_id,
                    );
                    let update = PersonalUpdate {
                        providers,
                        models: current.models.clone(),
                        provider_order: Some(provider_order),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), provider_id))
                })
            })
            .await?;
        Ok(CreatePersonalProviderResult {
            provider_id,
            snapshot,
        })
    }

    /// Mirrors `ProviderConfigService.savePersonalProviderOverlay`.
    pub async fn save_personal_provider_overlay(
        &self,
        provider_id: &str,
        config: JsonMap,
        metadata: Option<ProviderRuleMetadata>,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        assert_non_empty_id("providerId", provider_id)?;
        let metadata = metadata.unwrap_or_default();
        let provider_id_owned = provider_id.to_string();
        let config_for_prepare = config.clone();
        let metadata_prepare = metadata.clone();
        let (snapshot, ()) = self
            .mutate("save-provider", move |resolution_snapshot, catalog| {
                let membership = model_membership(resolution_snapshot, &provider_id_owned)?;
                let catalog = Arc::clone(catalog);
                let provider_id = provider_id_owned.clone();
                let config = config_for_prepare.clone();
                let metadata = metadata_prepare.clone();
                Ok(move |current: &PersonalSnapshot| {
                    assert_membership_current(&membership, &provider_id, current)?;
                    let builtin_rule = catalog.builtin_provider_rule(&provider_id);
                    let builtin_config = builtin_rule.map(rule_config);
                    let current_personal = current.provider_config(&provider_id).cloned();
                    let builtin_is_account = builtin_config
                        .as_ref()
                        .and_then(|config| config.get("access"))
                        .and_then(Value::as_object)
                        .and_then(|access| access.get("type"))
                        .and_then(Value::as_str)
                        == Some("zhipu-account");
                    if builtin_is_account && metadata.enabled == Some(false) {
                        return Err(format!("Account Provider 不允许禁用: {provider_id}"));
                    }
                    if builtin_is_account && config.contains_key("access") {
                        return Err(format!(
                            "固定 Account Provider 的 Access 只能由 WitCode Built-in Config 声明: {provider_id}"
                        ));
                    }
                    if builtin_is_account && config.contains_key("api") {
                        return Err(format!(
                            "固定 Account Provider 的 API 配置只能由 WitCode Built-in Config 声明: {provider_id}"
                        ));
                    }
                    if current_personal.is_none() && builtin_config.is_none() {
                        return Err(format!("Personal Provider 尚未创建: {provider_id}"));
                    }
                    let mut normalized = config.clone();
                    if let Some(builtin_config) = &builtin_config {
                        let builtin_group = builtin_config
                            .get("group")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let requested_group = normalized
                            .get("group")
                            .filter(|value| !value.is_null())
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        if let Some(requested) = &requested_group {
                            if Some(requested.as_str()) != builtin_group.as_deref() {
                                return Err(format!(
                                    "Personal Overlay 不能改写 Built-in Provider group: {provider_id}"
                                ));
                            }
                        }
                        normalized.remove("group");
                    } else {
                        let group = normalized
                            .get("group")
                            .filter(|value| !value.is_null())
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| {
                                current_personal.as_ref().and_then(|personal| {
                                    personal
                                        .get("group")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                })
                            });
                        if group.as_deref() != Some(STANDARD_PERSONAL_GROUP) {
                            return Err(format!(
                                "Personal-only Provider 必须使用 standard-personal group: {provider_id}"
                            ));
                        }
                        normalized.insert(
                            "group".into(),
                            Value::String(STANDARD_PERSONAL_GROUP.to_string()),
                        );
                    }
                    let membership_baseline = builtin_config.clone().or_else(|| {
                        current
                            .provider_rule(&provider_id)
                            .and_then(rule_template_id)
                            .and_then(|template_id| catalog.template(template_id))
                            .map(|template| template.config.clone())
                    });
                    let membership_source = normalize_personal_provider_membership(
                        current_personal.as_ref(),
                        membership_baseline.as_ref(),
                        &membership.inherited_model_ids,
                    );
                    let next_config =
                        with_model_membership_from(&normalized, membership_source.as_ref());
                    let mut providers = current.providers.clone();
                    let base_rule = current.provider_rule(&provider_id).cloned();
                    let rule = merge_provider_rule(
                        base_rule.as_ref(),
                        &provider_id,
                        metadata.template_id.clone(),
                        metadata.provider_name.clone(),
                        metadata.enabled,
                        next_config,
                    );
                    set_provider_rule(&mut providers, rule);
                    assert_provider_label_mutation_is_unique(
                        &catalog,
                        &current.providers,
                        &providers,
                        &provider_id,
                    )?;
                    let update = PersonalUpdate {
                        providers,
                        models: current.models.clone(),
                        provider_order: current.provider_order.clone(),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.deletePersonalProvider`.
    pub async fn delete_personal_provider(
        &self,
        provider_id: &str,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        assert_non_empty_id("providerId", provider_id)?;
        let provider_id_owned = provider_id.to_string();
        let (snapshot, ()) = self
            .mutate("delete-provider", move |_snapshot, _catalog| {
                let provider_id = provider_id_owned.clone();
                Ok(move |current: &PersonalSnapshot| {
                    let providers: Vec<JsonMap> = current
                        .providers
                        .iter()
                        .filter(|rule| rule_provider_id(rule) != Some(provider_id.as_str()))
                        .cloned()
                        .collect();
                    let models = current.models.delete_exact_for_provider(&provider_id);
                    let provider_order = current.provider_order.as_ref().map(|order| {
                        order
                            .iter()
                            .filter(|id| *id != &provider_id)
                            .cloned()
                            .collect()
                    });
                    let update = PersonalUpdate {
                        providers,
                        models,
                        provider_order,
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.reorderPersonalProviders`.
    pub async fn reorder_personal_providers(
        &self,
        provider_ids: &[String],
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        let requested = provider_ids.to_vec();
        let (snapshot, ()) = self
            .mutate("reorder-providers", move |_snapshot, _catalog| {
                let requested = requested.clone();
                Ok(move |current: &PersonalSnapshot| {
                    let provider_order = normalize_provider_order(&current.providers, &requested);
                    let update = PersonalUpdate {
                        providers: current.providers.clone(),
                        models: current.models.clone(),
                        provider_order: Some(provider_order),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.reorderPersonalModels`.
    pub async fn reorder_personal_models(
        &self,
        provider_id: &str,
        model_ids: &[String],
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        assert_non_empty_id("providerId", provider_id)?;
        let provider_id_owned = provider_id.to_string();
        let requested = model_ids.to_vec();
        let provider_id_for_prepare = provider_id.to_string();
        let (snapshot, ()) = self
            .mutate("reorder-models", move |resolution_snapshot, catalog| {
                let membership = model_membership(resolution_snapshot, &provider_id_for_prepare)?;
                let catalog = Arc::clone(catalog);
                let provider_id = provider_id_owned.clone();
                let requested = requested.clone();
                Ok(move |current: &PersonalSnapshot| {
                    assert_membership_current(&membership, &provider_id, current)?;
                    let provider = writable_provider_overlay(&catalog, current, &provider_id)?;
                    let builtin_model_ids = membership.inherited_model_ids.clone();
                    let personal_ids = model_ids_from_config(Some(&provider), "personalModelIds");
                    let model_order =
                        resolve_owned_order(&builtin_model_ids, &personal_ids, &requested);
                    let next_config = set_config_array(
                        &provider,
                        "modelOrder",
                        Value::Array(model_order.into_iter().map(Value::String).collect()),
                    );
                    let mut providers = current.providers.clone();
                    set_provider_config(&mut providers, &provider_id, next_config);
                    let update = PersonalUpdate {
                        providers,
                        models: current.models.clone(),
                        provider_order: current.provider_order.clone(),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.addPersonalModel`.
    pub async fn add_personal_model(
        &self,
        provider_id: &str,
        model_id: &str,
        config: JsonMap,
        use_recommended_config: Option<bool>,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        let membership_provider_id = provider_id.to_string();
        let provider_id_owned = provider_id.to_string();
        let model_id_owned = model_id.to_string();
        let (snapshot, ()) = self
            .mutate("add-model", move |resolution_snapshot, catalog| {
                let membership = model_membership(resolution_snapshot, &membership_provider_id)?;
                let normalized_provider_id = normalize_id("providerId", &provider_id_owned)?;
                let normalized_model_id = normalize_id("modelId", &model_id_owned)?;
                let catalog = Arc::clone(catalog);
                let config = config.clone();
                Ok(move |current: &PersonalSnapshot| {
                    assert_membership_current(&membership, &normalized_provider_id, current)?;
                    let provider =
                        writable_provider_overlay(&catalog, current, &normalized_provider_id)?;
                    let builtin_model_ids = membership.inherited_model_ids.clone();
                    if builtin_model_ids.contains(&normalized_model_id) {
                        return Err(format!(
                            "Model 已存在: {normalized_provider_id}/{normalized_model_id}"
                        ));
                    }
                    let current_model_ids =
                        model_ids_from_config(Some(&provider), "personalModelIds");
                    if current_model_ids.contains(&normalized_model_id) {
                        return Err(format!(
                            "Model 已存在: {normalized_provider_id}/{normalized_model_id}"
                        ));
                    }
                    let mut next_personal_ids = current_model_ids.clone();
                    next_personal_ids.push(normalized_model_id.clone());
                    let requested_order = model_ids_from_config(Some(&provider), "modelOrder");
                    let model_order = resolve_owned_order(
                        &builtin_model_ids,
                        &next_personal_ids,
                        &requested_order,
                    );
                    let next_config = set_config_array(
                        &set_config_array(
                            &provider,
                            "personalModelIds",
                            Value::Array(
                                next_personal_ids
                                    .iter()
                                    .cloned()
                                    .map(Value::String)
                                    .collect(),
                            ),
                        ),
                        "modelOrder",
                        Value::Array(model_order.into_iter().map(Value::String).collect()),
                    );
                    let mut providers = current.providers.clone();
                    set_provider_config(&mut providers, &normalized_provider_id, next_config);
                    let next_model_config = overlay_model_config(
                        &config,
                        &json!({ "enabled": true })
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                    let models = current.models.set_exact(
                        &normalized_provider_id,
                        &normalized_model_id,
                        next_model_config,
                        use_recommended_config,
                    )?;
                    let update = PersonalUpdate {
                        providers,
                        models,
                        provider_order: current.provider_order.clone(),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.renamePersonalModel`.
    pub async fn rename_personal_model(
        &self,
        provider_id: &str,
        current_model_id: &str,
        next_model_id: &str,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        let membership_provider_id = provider_id.to_string();
        let provider_id_owned = provider_id.to_string();
        let current_owned = current_model_id.to_string();
        let next_owned = next_model_id.to_string();
        let (snapshot, ()) = self
            .mutate("rename-model", move |resolution_snapshot, _catalog| {
                let membership = model_membership(resolution_snapshot, &membership_provider_id)?;
                let normalized_provider_id = normalize_id("providerId", &provider_id_owned)?;
                let current_id = normalize_id("modelId", &current_owned)?;
                let next_id = normalize_id("modelId", &next_owned)?;
                Ok(move |current: &PersonalSnapshot| {
                    assert_membership_current(&membership, &normalized_provider_id, current)?;
                    if current_id == next_id {
                        return Ok((None, ()));
                    }
                    let provider = current.provider_config(&normalized_provider_id).cloned();
                    let builtin_model_ids = membership.inherited_model_ids.clone();
                    if builtin_model_ids.contains(&current_id) {
                        return Err(format!(
                            "Built-in Model 不能重命名: {normalized_provider_id}/{current_id}"
                        ));
                    }
                    let personal_model_ids =
                        model_ids_from_config(provider.as_ref(), "personalModelIds");
                    if !personal_model_ids.contains(&current_id) {
                        return Err(format!(
                            "Personal Model 不存在: {normalized_provider_id}/{current_id}"
                        ));
                    }
                    if personal_model_ids.contains(&next_id) || builtin_model_ids.contains(&next_id)
                    {
                        return Err(format!("Model 已存在: {normalized_provider_id}/{next_id}"));
                    }
                    let model_ids: Vec<String> = personal_model_ids
                        .iter()
                        .map(|id| {
                            if id == &current_id {
                                next_id.clone()
                            } else {
                                id.clone()
                            }
                        })
                        .collect();
                    let requested_order: Vec<String> =
                        model_ids_from_config(provider.as_ref(), "modelOrder")
                            .into_iter()
                            .map(|id| {
                                if id == current_id {
                                    next_id.clone()
                                } else {
                                    id
                                }
                            })
                            .collect();
                    let model_order =
                        resolve_owned_order(&builtin_model_ids, &model_ids, &requested_order);
                    let mut next_config = provider.clone().unwrap_or_default();
                    next_config = set_config_array(
                        &next_config,
                        "personalModelIds",
                        Value::Array(model_ids.into_iter().map(Value::String).collect()),
                    );
                    next_config = set_config_array(
                        &next_config,
                        "modelOrder",
                        Value::Array(model_order.into_iter().map(Value::String).collect()),
                    );
                    let mut providers = current.providers.clone();
                    set_provider_config(&mut providers, &normalized_provider_id, next_config);
                    let models = current.models.rename_exact_model(
                        &normalized_provider_id,
                        &current_id,
                        &next_id,
                    );
                    let update = PersonalUpdate {
                        providers,
                        models,
                        provider_order: current.provider_order.clone(),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.deletePersonalModel`.
    pub async fn delete_personal_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        let membership_provider_id = provider_id.to_string();
        let provider_id_owned = provider_id.to_string();
        let model_id_owned = model_id.to_string();
        let (snapshot, ()) = self
            .mutate("delete-personal-model", move |resolution_snapshot, _catalog| {
                let membership = model_membership(resolution_snapshot, &membership_provider_id)?;
                let normalized_provider_id = normalize_id("providerId", &provider_id_owned)?;
                let normalized_model_id = normalize_id("modelId", &model_id_owned)?;
                Ok(move |current: &PersonalSnapshot| {
                    assert_membership_current(&membership, &normalized_provider_id, current)?;
                    let provider = current.provider_config(&normalized_provider_id).cloned();
                    let inherited = membership.inherited_model_ids.clone();
                    if inherited.contains(&normalized_model_id) {
                        return Err(format!(
                            "Built-in Model 不能删除: {normalized_provider_id}/{normalized_model_id}"
                        ));
                    }
                    let personal_model_ids =
                        model_ids_from_config(provider.as_ref(), "personalModelIds");
                    if !personal_model_ids.contains(&normalized_model_id) {
                        return Err(format!(
                            "Personal Model 不存在: {normalized_provider_id}/{normalized_model_id}"
                        ));
                    }
                    let remaining: Vec<String> = personal_model_ids
                        .iter()
                        .filter(|id| *id != &normalized_model_id)
                        .cloned()
                        .collect();
                    let requested_order =
                        model_ids_from_config(provider.as_ref(), "modelOrder");
                    let model_order =
                        resolve_owned_order(&inherited, &remaining, &requested_order);
                    let mut next_config = provider.clone().unwrap_or_default();
                    next_config = set_config_array(
                        &next_config,
                        "personalModelIds",
                        Value::Array(remaining.into_iter().map(Value::String).collect()),
                    );
                    next_config = set_config_array(
                        &next_config,
                        "modelOrder",
                        Value::Array(model_order.into_iter().map(Value::String).collect()),
                    );
                    let mut providers = current.providers.clone();
                    set_provider_config(&mut providers, &normalized_provider_id, next_config);
                    let models =
                        current
                            .models
                            .delete_exact(&normalized_provider_id, &normalized_model_id);
                    let update = PersonalUpdate {
                        providers,
                        models,
                        provider_order: current.provider_order.clone(),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.setPersonalModelEnabled`.
    pub async fn set_personal_model_enabled(
        &self,
        provider_id: &str,
        model_id: &str,
        enabled: bool,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        let membership_provider_id = provider_id.to_string();
        let provider_id_owned = provider_id.to_string();
        let model_id_owned = model_id.to_string();
        let (snapshot, ()) = self
            .mutate("set-model-enabled", move |resolution_snapshot, _catalog| {
                let membership = model_membership(resolution_snapshot, &membership_provider_id)?;
                let id = normalize_id("providerId", &provider_id_owned)?;
                let model = normalize_id("modelId", &model_id_owned)?;
                Ok(move |current: &PersonalSnapshot| {
                    assert_membership_current(&membership, &id, current)?;
                    let provider = current.provider_config(&id).cloned();
                    let inherited = membership.inherited_model_ids.clone();
                    let personal_model_ids =
                        model_ids_from_config(provider.as_ref(), "personalModelIds");
                    if !inherited.contains(&model) && !personal_model_ids.contains(&model) {
                        return Err(format!("Model 不存在: {id}/{model}"));
                    }
                    let base = current.models.get_exact(&id, &model).unwrap_or_default();
                    let config = overlay_model_config(
                        &base,
                        &json!({ "enabled": enabled })
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                    let models = current.models.set_exact(&id, &model, config, None)?;
                    let update = PersonalUpdate {
                        providers: current.providers.clone(),
                        models,
                        provider_order: current.provider_order.clone(),
                        default_model_selection: current.default_model_selection.clone(),
                    };
                    Ok((Some(update), ()))
                })
            })
            .await?;
        Ok(snapshot)
    }

    /// Mirrors `ProviderConfigService.savePersonalModelDraft` together with the
    /// facade's `basedOnRevision` check.
    pub async fn save_personal_model_draft(
        &self,
        input: SavePersonalModelDraftInput,
    ) -> Result<Arc<RuntimeSnapshot>, String> {
        let _guard = self.op_lock.lock().await;
        let snapshot = self.ensure_started_locked()?;
        if snapshot.registry_revision != input.based_on_revision {
            return Err(format!(
                "Provider Settings revision conflict: expected {}, current {}",
                input.based_on_revision, snapshot.registry_revision
            ));
        }
        let personal_config = parse_model_config_sparse(&input.personal_config)?;
        let membership = model_membership(&snapshot, &input.provider_id)?;
        let normalized_provider_id = normalize_id("providerId", &input.provider_id)?;
        let original_id = normalize_id("modelId", &input.original_model_id)?;
        let next_id = normalize_id("modelId", &input.next_model_id)?;
        let expected_personal_revision = snapshot.personal_revision.clone();
        let use_recommended_config = input.use_recommended_config;
        let transform = move |current: &PersonalSnapshot| {
            assert_membership_current(&membership, &normalized_provider_id, current)?;
            if current.revision != expected_personal_revision {
                return Err(format!(
                    "Personal Provider Config revision conflict: expected {expected_personal_revision}, current {}",
                    current.revision
                ));
            }
            let recommended = use_recommended_config.unwrap_or_else(|| {
                current
                    .models
                    .get_exact_rule(&normalized_provider_id, &original_id)
                    .map(|rule| !rule.manual)
                    .unwrap_or(true)
            });
            let provider = current.provider_config(&normalized_provider_id).cloned();
            let builtin_model_ids = membership.inherited_model_ids.clone();
            let builtin_set: HashSet<String> = builtin_model_ids.iter().cloned().collect();
            if original_id != next_id && builtin_set.contains(&original_id) {
                return Err(format!(
                    "Built-in Model 不能重命名: {normalized_provider_id}/{original_id}"
                ));
            }
            if original_id != next_id && builtin_set.contains(&next_id) {
                return Err(format!("Model 已存在: {normalized_provider_id}/{next_id}"));
            }
            let personal_model_ids = model_ids_from_config(provider.as_ref(), "personalModelIds");
            let original_exists =
                builtin_set.contains(&original_id) || personal_model_ids.contains(&original_id);
            if !original_exists {
                return Err(format!(
                    "Model 不存在: {normalized_provider_id}/{original_id}"
                ));
            }
            if original_id != next_id
                && (personal_model_ids.contains(&next_id) || builtin_set.contains(&next_id))
            {
                return Err(format!("Model 已存在: {normalized_provider_id}/{next_id}"));
            }
            let mut providers = current.providers.clone();
            let mut models = current.models.clone();
            if original_id != next_id {
                if !personal_model_ids.contains(&original_id) {
                    return Err(format!(
                        "Personal Model 不存在: {normalized_provider_id}/{original_id}"
                    ));
                }
                let model_ids: Vec<String> = personal_model_ids
                    .iter()
                    .map(|id| {
                        if id == &original_id {
                            next_id.clone()
                        } else {
                            id.clone()
                        }
                    })
                    .collect();
                let requested_order: Vec<String> =
                    model_ids_from_config(provider.as_ref(), "modelOrder")
                        .into_iter()
                        .map(|id| {
                            if id == original_id {
                                next_id.clone()
                            } else {
                                id
                            }
                        })
                        .collect();
                let model_order =
                    resolve_owned_order(&builtin_model_ids, &model_ids, &requested_order);
                let mut next_config = provider.clone().unwrap_or_default();
                next_config = set_config_array(
                    &next_config,
                    "personalModelIds",
                    Value::Array(model_ids.into_iter().map(Value::String).collect()),
                );
                next_config = set_config_array(
                    &next_config,
                    "modelOrder",
                    Value::Array(model_order.into_iter().map(Value::String).collect()),
                );
                set_provider_config(&mut providers, &normalized_provider_id, next_config);
                models = models.rename_exact_model(&normalized_provider_id, &original_id, &next_id);
            }
            models =
                if recommended && is_structurally_empty(&Value::Object(personal_config.clone())) {
                    models.delete_exact(&normalized_provider_id, &next_id)
                } else {
                    models.set_exact(
                        &normalized_provider_id,
                        &next_id,
                        personal_config.clone(),
                        Some(recommended),
                    )?
                };
            let update = PersonalUpdate {
                providers,
                models,
                provider_order: current.provider_order.clone(),
                default_model_selection: current.default_model_selection.clone(),
            };
            Ok((Some(update), ()))
        };
        let (_, (), _written) = self.store.update(transform).await?;
        let next_snapshot = self.read_and_install()?;
        tracing::debug!("save-model-draft");
        Ok(next_snapshot)
    }
}

// ============================================================================
// Public input / output types
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct CreatePersonalProviderInput {
    pub template_id: Option<String>,
    pub provider_name: Option<String>,
    pub locale: Option<String>,
    pub initial_config: Option<JsonMap>,
}

#[derive(Debug, Clone)]
pub struct CreatePersonalProviderResult {
    pub provider_id: String,
    pub snapshot: Arc<RuntimeSnapshot>,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderRuleMetadata {
    pub template_id: Option<Option<String>>,
    pub provider_name: Option<Option<String>>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ResolveModelConfigInput {
    pub provider_id: String,
    pub model_id: String,
    pub original_model_id: Option<String>,
    pub personal_config: Option<JsonMap>,
}

#[derive(Debug, Clone)]
pub struct SavePersonalModelDraftInput {
    pub provider_id: String,
    pub original_model_id: String,
    pub next_model_id: String,
    pub personal_config: Value,
    pub use_recommended_config: Option<bool>,
    pub based_on_revision: i64,
}

// ============================================================================
// Internal helpers
// ============================================================================

fn model_membership(
    snapshot: &RuntimeSnapshot,
    provider_id: &str,
) -> Result<ProviderMembership, String> {
    let provider = snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == provider_id)
        .ok_or_else(|| format!("Provider 不存在: {provider_id}"))?;
    Ok(ProviderMembership {
        provider_id: provider_id.to_string(),
        inherited_model_ids: provider
            .models
            .iter()
            .filter(|model| model.builtin)
            .map(|model| model.model_id.clone())
            .collect(),
        personal_revision: snapshot.personal_revision.clone(),
    })
}

struct ProviderMembership {
    provider_id: String,
    inherited_model_ids: Vec<String>,
    personal_revision: String,
}

fn assert_membership_current(
    membership: &ProviderMembership,
    provider_id: &str,
    current: &PersonalSnapshot,
) -> Result<(), String> {
    if membership.provider_id != provider_id || membership.personal_revision != current.revision {
        return Err("Provider Settings membership revision conflict".to_string());
    }
    Ok(())
}

fn assert_non_empty_id(label: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} 不能为空"));
    }
    Ok(())
}

fn normalize_id(label: &str, value: &str) -> Result<String, String> {
    let normalized = value.trim();
    if normalized.is_empty() {
        return Err(format!("{label} 不能为空"));
    }
    Ok(normalized.to_string())
}

fn model_ids_from_config(config: Option<&JsonMap>, key: &str) -> Vec<String> {
    config
        .and_then(|config| config.get(key))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn set_config_array(config: &JsonMap, key: &str, value: Value) -> JsonMap {
    let mut out = config.clone();
    out.insert(key.to_string(), value);
    out
}

fn unique_in_order(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            result.push(value.clone());
        }
    }
    result
}

fn normalize_provider_order(personal_providers: &[JsonMap], requested: &[String]) -> Vec<String> {
    let personal_ids: Vec<String> = personal_providers
        .iter()
        .filter(|rule| {
            rule_config(rule)
                .get("group")
                .and_then(Value::as_str)
                .map(str::to_string)
                .as_deref()
                == Some(STANDARD_PERSONAL_GROUP)
        })
        .filter_map(|rule| rule_provider_id(rule).map(str::to_string))
        .collect();
    resolve_owned_order(&[], &personal_ids, requested)
}

fn append_current_provider_order(
    personal_providers: &[JsonMap],
    current_order: Option<&[String]>,
    added_provider_id: &str,
) -> Vec<String> {
    let current = normalize_provider_order(personal_providers, current_order.unwrap_or(&[]));
    let mut requested: Vec<String> = current
        .into_iter()
        .filter(|id| id != added_provider_id)
        .collect();
    requested.push(added_provider_id.to_string());
    normalize_provider_order(personal_providers, &requested)
}

fn normalize_personal_provider_membership(
    personal: Option<&JsonMap>,
    builtin: Option<&JsonMap>,
    inherited_model_ids: &[String],
) -> Option<JsonMap> {
    let personal = personal?;
    let _ = builtin;
    let builtin_model_ids = unique_in_order(inherited_model_ids);
    let builtin_set: HashSet<String> = builtin_model_ids.iter().cloned().collect();
    let personal_model_ids: Vec<String> =
        unique_in_order(&model_ids_from_config(Some(personal), "personalModelIds"))
            .into_iter()
            .filter(|id| !builtin_set.contains(id))
            .collect();
    let mut normalized = set_config_array(
        personal,
        "personalModelIds",
        Value::Array(
            personal_model_ids
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        ),
    );
    let has_model_order = personal
        .get("modelOrder")
        .is_some_and(|value| !value.is_null());
    if has_model_order {
        let requested = model_ids_from_config(Some(personal), "modelOrder");
        let model_order = resolve_owned_order(&builtin_model_ids, &personal_model_ids, &requested);
        normalized = set_config_array(
            &normalized,
            "modelOrder",
            Value::Array(model_order.into_iter().map(Value::String).collect()),
        );
    }
    Some(normalized)
}

fn with_model_membership_from(normalized: &JsonMap, source: Option<&JsonMap>) -> JsonMap {
    let mut out = Map::new();
    for key in ["group", "logo", "access", "api"] {
        if let Some(value) = normalized.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    if let Some(source) = source {
        for key in ["builtinModelIds", "personalModelIds", "modelOrder"] {
            if let Some(value) = source.get(key) {
                out.insert(key.to_string(), value.clone());
            }
        }
    }
    if let Some(value) = normalized.get("visibility") {
        out.insert("visibility".to_string(), value.clone());
    }
    out
}

fn make_provider_rule(
    provider_id: &str,
    template_id: Option<Option<String>>,
    provider_name: Option<Option<String>>,
    enabled: Option<bool>,
    config: JsonMap,
) -> JsonMap {
    let mut rule = Map::new();
    rule.insert("providerId".into(), Value::String(provider_id.to_string()));
    if let Some(template_id) = template_id {
        rule.insert(
            "templateId".into(),
            template_id.map(Value::String).unwrap_or(Value::Null),
        );
    }
    if let Some(provider_name) = provider_name {
        rule.insert(
            "providerName".into(),
            provider_name.map(Value::String).unwrap_or(Value::Null),
        );
    }
    if let Some(enabled) = enabled {
        rule.insert("enabled".into(), Value::Bool(enabled));
    }
    rule.insert("config".into(), Value::Object(config));
    rule
}

fn merge_provider_rule(
    current: Option<&JsonMap>,
    provider_id: &str,
    template_id: Option<Option<String>>,
    provider_name: Option<Option<String>>,
    enabled: Option<bool>,
    config: JsonMap,
) -> JsonMap {
    let mut rule = current.cloned().unwrap_or_default();
    rule.insert("providerId".into(), Value::String(provider_id.to_string()));
    if let Some(template_id) = template_id {
        rule.insert(
            "templateId".into(),
            template_id.map(Value::String).unwrap_or(Value::Null),
        );
    }
    if let Some(provider_name) = provider_name {
        let trimmed = provider_name.map(|name| name.trim().to_string());
        let value = match trimmed {
            Some(text) if !text.is_empty() => Value::String(text),
            _ => Value::Null,
        };
        rule.insert("providerName".into(), value);
    }
    if let Some(enabled) = enabled {
        rule.insert("enabled".into(), Value::Bool(enabled));
    }
    rule.insert("config".into(), Value::Object(config));
    rule
}

fn set_provider_rule(providers: &mut Vec<JsonMap>, rule: JsonMap) {
    let Some(provider_id) = rule_provider_id(&rule).map(str::to_string) else {
        return;
    };
    if let Some(existing) = providers
        .iter_mut()
        .find(|existing| rule_provider_id(existing) == Some(provider_id.as_str()))
    {
        *existing = rule;
    } else {
        providers.push(rule);
    }
}

fn set_provider_config(providers: &mut Vec<JsonMap>, provider_id: &str, config: JsonMap) {
    if let Some(existing) = providers
        .iter_mut()
        .find(|existing| rule_provider_id(existing) == Some(provider_id))
    {
        existing.insert("config".into(), Value::Object(config));
    } else {
        providers.push(make_provider_rule(provider_id, None, None, None, config));
    }
}

fn writable_provider_overlay(
    catalog: &BuiltinCatalog,
    current: &PersonalSnapshot,
    provider_id: &str,
) -> Result<JsonMap, String> {
    if let Some(config) = current.provider_config(provider_id) {
        return Ok(config.clone());
    }
    if catalog.builtin_provider_rule(provider_id).is_some() {
        return Ok(Map::new());
    }
    Err(format!("Provider 不存在: {provider_id}"))
}

fn resolve_personal_provider_baselines(
    catalog: &BuiltinCatalog,
    personal_providers: &[JsonMap],
) -> OrderedProviderRuleMap {
    let personal = OrderedProviderRuleMap::from_rules(personal_providers.to_vec());
    let personal = personal.map_configs(|config, _id, rule| {
        match rule_template_id(rule).and_then(|template_id| catalog.template(template_id)) {
            Some(template) => overlay_provider_config(&template.config, config),
            None => config.clone(),
        }
    });
    let builtin = OrderedProviderRuleMap::from_rules(catalog.builtin_providers.clone());
    builtin.overlay(&personal)
}

fn assert_provider_label_mutation_is_unique(
    catalog: &BuiltinCatalog,
    current_providers: &[JsonMap],
    next_providers: &[JsonMap],
    provider_id: &str,
) -> Result<(), String> {
    let builtin = OrderedProviderRuleMap::from_rules(catalog.builtin_providers.clone());
    let current_effective = builtin.overlay(&OrderedProviderRuleMap::from_rules(
        current_providers.to_vec(),
    ));
    let next_effective =
        builtin.overlay(&OrderedProviderRuleMap::from_rules(next_providers.to_vec()));
    let label_key = |rule: Option<&JsonMap>| -> Option<String> {
        rule.and_then(|rule| rule.get("providerName"))
            .and_then(Value::as_str)
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
    };
    let current_key = label_key(current_effective.get_rule(provider_id));
    let Some(next_label_raw) = next_effective
        .get_rule(provider_id)
        .and_then(|rule| rule.get("providerName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return Ok(());
    };
    let next_label = next_label_raw.to_string();
    let next_key = next_label.to_lowercase();
    if current_key.as_deref() == Some(next_key.as_str()) {
        return Ok(());
    }
    for (candidate_id, candidate_rule) in next_effective.iter() {
        if candidate_id == provider_id {
            continue;
        }
        let candidate_key = label_key(Some(candidate_rule));
        if candidate_key.as_deref() == Some(next_key.as_str()) {
            return Err(format!("Provider 名称已存在: {next_label}"));
        }
    }
    Ok(())
}

fn next_personal_provider_id(occupied: &HashSet<String>, template_id: Option<&str>) -> String {
    let base = match template_id {
        Some(template_id) => normalize_provider_id_seed(template_id),
        None => DEFAULT_PROVIDER_ID_SEED.to_string(),
    };
    if !occupied.contains(&base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !occupied.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn normalize_provider_id_seed(value: &str) -> String {
    let lowered = value.trim().to_lowercase();
    let mut out = String::new();
    let mut previous_dash = false;
    for ch in lowered.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            previous_dash = false;
        } else if !previous_dash {
            out.push('-');
            previous_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        DEFAULT_PROVIDER_ID_SEED.to_string()
    } else {
        trimmed
    }
}

fn next_personal_provider_label(seed: &str, providers: &OrderedProviderRuleMap) -> String {
    let base = {
        let trimmed = seed.trim();
        if trimmed.is_empty() {
            DEFAULT_PROVIDER_ID_SEED.to_string()
        } else {
            trimmed.to_string()
        }
    };
    let labels: HashSet<String> = providers
        .rules()
        .into_iter()
        .filter_map(|rule| {
            rule.get("providerName")
                .and_then(Value::as_str)
                .map(|name| name.trim().to_lowercase())
                .filter(|name| !name.is_empty())
        })
        .collect();
    if !labels.contains(&base.to_lowercase()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base} {suffix}");
        if !labels.contains(&candidate.to_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Decodes a stored personal provider config file document for the
/// provisioning target envelope (re-exported for convenience).
pub fn decode_envelope_personal_config(config: &JsonMap) -> Result<PersonalUpdate, String> {
    decode_provider_config_file(&json!({
        "schemaVersion": PERSONAL_CONFIG_SCHEMA_VERSION,
        "config": Value::Object(config.clone()),
    }))
}

/// Encodes a personal config update for comparisons.
pub fn encoded_personal_update(update: &PersonalUpdate) -> Value {
    encode_provider_config_file(update)
}

/// Re-export for runtime consumers needing `ExactModelRules` in signatures.
pub fn empty_exact_rules() -> ExactModelRules {
    ExactModelRules::empty()
}

/// Compares two personal updates with the shared codec.
pub fn personal_updates_equal(left: &PersonalUpdate, right: &PersonalUpdate) -> bool {
    same_personal_config(left, right)
}

/// Parses a sparse provider config input (wire facade input validation).
pub fn parse_provider_config_input(value: &Value) -> Result<JsonMap, String> {
    parse_provider_config_sparse(value)
}

/// Parses a sparse model config input.
pub fn parse_model_config_input(value: &Value) -> Result<JsonMap, String> {
    parse_model_config_sparse(value)
}

/// Parses a model selection JSON value.
pub fn parse_model_selection(value: &Value) -> Result<witcode_provider::ModelSelection, String> {
    witcode_provider::ModelSelection::parse_json(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    use crate::catalog::BuiltinCatalog;
    use crate::entitlement::{AccountEntitlementSnapshot, AccountProviderEntitlement};

    const ACCOUNT_PROVIDER_ID: &str = "account:zai-individual-coding-plan";

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let id = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "witcode-provider-runtime-unit-{prefix}-{}-{nanos}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct CountingSource {
        resolve_calls: AtomicUsize,
        snapshot: Mutex<AccountEntitlementSnapshot>,
    }

    impl CountingSource {
        fn new(snapshot: AccountEntitlementSnapshot) -> Arc<Self> {
            Arc::new(Self {
                resolve_calls: AtomicUsize::new(0),
                snapshot: Mutex::new(snapshot),
            })
        }

        fn set(&self, snapshot: AccountEntitlementSnapshot) {
            *self
                .snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
        }

        fn calls(&self) -> usize {
            self.resolve_calls.load(Ordering::SeqCst)
        }
    }

    impl AccountEntitlementSource for CountingSource {
        fn resolve(&self, _catalog: &BuiltinCatalog) -> AccountEntitlementSnapshot {
            self.resolve_calls.fetch_add(1, Ordering::SeqCst);
            self.snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    fn account_entitlements(provider_id: &str, entitled: bool) -> AccountEntitlementSnapshot {
        let mut providers = BTreeMap::new();
        providers.insert(
            provider_id.to_string(),
            AccountProviderEntitlement {
                entitled,
                current: Some(entitled),
                unavailable_reason: None,
                models: None,
            },
        );
        AccountEntitlementSnapshot::new(providers)
    }

    fn runtime_with_source(
        paths: &WitcodePaths,
        source: Arc<CountingSource>,
    ) -> Arc<ProviderRuntime> {
        ProviderRuntime::with_catalog_and_entitlement_source(
            paths.clone(),
            BuiltinCatalog::bundled().expect("bundled catalog"),
            source,
        )
    }

    fn write_personal_provider(paths: &WitcodePaths, provider_name: &str) {
        let config_file = paths.provider_config_file();
        if let Some(parent) = config_file.parent() {
            std::fs::create_dir_all(parent).expect("create config dir");
        }
        let document = json!({
            "schemaVersion": 1,
            "config": {
                "providerConfigRules": {
                    "providerRules": [{
                        "providerId": "personal-unit-provider",
                        "templateId": "anthropic",
                        "providerName": provider_name,
                        "enabled": true,
                        "config": {
                            "group": "standard-personal",
                            "access": { "type": "api-key", "apiKey": "unit-key" },
                            "api": { "baseUrl": "https://example.invalid/v1" },
                            "modelOrder": ["claude-fable-5-1"]
                        }
                    }]
                },
                "modelConfigRules": {
                    "providerModelRules": [],
                    "manualProviderModelRules": []
                },
                "providerOrder": ["personal-unit-provider"]
            }
        });
        std::fs::write(
            &config_file,
            serde_json::to_vec_pretty(&document).expect("config json"),
        )
        .expect("write personal config");
    }

    #[tokio::test]
    async fn ensure_started_short_circuits_resolution_when_sources_are_unchanged() {
        let dir = TempRoot::new("unchanged");
        let paths = WitcodePaths::with_base_dir(&dir.path);
        let source = CountingSource::new(account_entitlements(ACCOUNT_PROVIDER_ID, true));
        let runtime = runtime_with_source(&paths, Arc::clone(&source));

        let first = runtime.ensure_started().await.expect("start");
        assert_eq!(first.registry_revision, 1);
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 1);
        assert_eq!(source.calls(), 1);

        for _ in 0..5 {
            let again = runtime.ensure_started().await.expect("start again");
            assert!(
                Arc::ptr_eq(&first, &again),
                "unchanged sources must reuse the published snapshot"
            );
            assert_eq!(again.registry_revision, 1);
        }
        assert_eq!(
            runtime.resolution_builds.load(Ordering::SeqCst),
            1,
            "provider resolution must not be rebuilt when source revisions are unchanged"
        );
        assert_eq!(
            source.calls(),
            6,
            "the entitlement source is still consulted on every start check"
        );
    }

    #[tokio::test]
    async fn ensure_started_rebuilds_entitlement_snapshot_when_source_changes() {
        let dir = TempRoot::new("entitlement-change");
        let paths = WitcodePaths::with_base_dir(&dir.path);
        let source = CountingSource::new(account_entitlements(ACCOUNT_PROVIDER_ID, true));
        let runtime = runtime_with_source(&paths, Arc::clone(&source));

        let first = runtime.ensure_started().await.expect("start");
        assert!(first
            .resolution
            .registry_providers
            .iter()
            .any(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID));

        source.set(account_entitlements(ACCOUNT_PROVIDER_ID, false));
        let second = runtime.ensure_started().await.expect("recompute");
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.registry_revision, first.registry_revision + 1);
        assert_ne!(second.source_config_revision, first.source_config_revision);
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 2);
        assert!(!second
            .resolution
            .registry_providers
            .iter()
            .any(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID));

        let third = runtime.ensure_started().await.expect("start again");
        assert!(Arc::ptr_eq(&second, &third));
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ensure_started_detects_external_personal_config_edits_despite_cache() {
        let dir = TempRoot::new("personal-change");
        let paths = WitcodePaths::with_base_dir(&dir.path);
        let source = CountingSource::new(account_entitlements(ACCOUNT_PROVIDER_ID, true));
        let runtime = runtime_with_source(&paths, Arc::clone(&source));

        let empty = runtime.ensure_started().await.expect("start without file");
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 1);

        // External write with identical bytes must not trigger a rebuild.
        write_personal_provider(&paths, "Unit Provider");
        let saved = runtime.ensure_started().await.expect("start with file");
        assert_ne!(saved.personal_revision, empty.personal_revision);
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 2);
        write_personal_provider(&paths, "Unit Provider");
        let same = runtime.ensure_started().await.expect("unchanged rewrite");
        assert!(Arc::ptr_eq(&saved, &same));
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 2);

        // A content edit invalidates the personal read cache and rebuilds.
        write_personal_provider(&paths, "Renamed Provider");
        let renamed = runtime.ensure_started().await.expect("changed file");
        assert!(!Arc::ptr_eq(&saved, &renamed));
        assert_eq!(renamed.registry_revision, saved.registry_revision + 1);
        assert_ne!(renamed.personal_revision, saved.personal_revision);
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 3);

        // Removing the file restores the empty personal layer.
        std::fs::remove_file(paths.provider_config_file()).expect("remove config");
        let removed = runtime.ensure_started().await.expect("file removed");
        assert_ne!(removed.personal_revision, renamed.personal_revision);
        assert_eq!(removed.registry_revision, renamed.registry_revision + 1);
        assert_eq!(runtime.resolution_builds.load(Ordering::SeqCst), 4);
    }
}
