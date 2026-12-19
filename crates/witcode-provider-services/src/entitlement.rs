//! Built-in account provider entitlement pipeline (the third config overlay
//! layer of the upstream `AccountProviderService`).
//!
//! Upstream resolves each built-in `access.type == "zhipu-account"` provider's
//! `access.entitled` / `current` state from account connection evidence:
//!
//! * Start Plan: active Start Plan identity + valid shared WitCode JWT, `current`
//!   follows `providerFamilyDomain` (or the login provider's mapped family when
//!   the domain is unset);
//! * Individual / Team Coding Plan: family account identity (direct login or
//!   linked BigModel) plus the connection selection for the family (`current`
//!   requires `providerFamilyDomain == family` and `selection.kind == mode`);
//! * derived `off-peak` / `highspeed` entries inherit the entitlement of the
//!   selected individual/team Coding Plan provider in the same family.
//!
//! The upstream producer additionally queries remote coding-plan availability
//! APIs (subscription list, team detail/customerInfo, Start Plan balance). This
//! crate has no HTTP client dependency, so [`LocalAccountEntitlementSource`]
//! derives the local evidence only and keeps every unknown / unreadable state
//! fail-closed (no entitlement => `entitled: false`, never executable). A
//! remote-backed [`AccountEntitlementSource`] can be injected later without
//! touching the resolver or runtime.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use witcode_settings::setting::schema::{
    migrate_legacy_account_connection_settings, parse_settings,
};
use witcode_storage::credentials::CredentialStore;
use witcode_storage::paths::WitcodePaths;

use crate::account_auth::{
    jwt_expiry_for_test, load_paid_account_identity, load_start_plan_identity, PaidAccountIdentity,
    StartPlanIdentity, JWT_EXPIRY_SKEW_SECONDS, WITCODE_JWT_TOKEN_KEY,
};
use crate::catalog::BuiltinCatalog;
use crate::personal_config::{rule_config, rule_provider_id};

const ACCOUNT_FAMILIES: [&str; 2] = ["zai", "bigmodel"];
const UNSUPPORTED_ACCOUNT_CONFIGURATION: &str = "unsupported-account-configuration";

/// Entitlement / connection state for one built-in account provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AccountProviderEntitlement {
    /// Whether the account connection has a usable plan entitlement.
    pub entitled: bool,
    /// Whether this provider is the currently selected plan for its family.
    /// `None` means "not defined" (derived `off-peak` / `highspeed` entries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Authoritative model whitelist for this plan when the source provides
    /// one (Start Plan). `None` keeps the built-in catalog model list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
}

impl AccountProviderEntitlement {
    fn unentitled(reason: &str) -> Self {
        Self {
            entitled: false,
            current: None,
            unavailable_reason: Some(reason.to_string()),
            models: None,
        }
    }
}

/// Entitlement snapshot for every built-in account provider. Missing provider
/// entries are resolved fail-closed (`entitled: false`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountEntitlementSnapshot {
    pub providers: BTreeMap<String, AccountProviderEntitlement>,
    /// Deterministic revision derived from `providers`; part of the runtime's
    /// `source_config_revision` so credential / settings changes publish a new
    /// provider registry snapshot.
    pub revision: String,
}

impl AccountEntitlementSnapshot {
    pub fn new(providers: BTreeMap<String, AccountProviderEntitlement>) -> Self {
        let revision = serde_json::to_string(&providers).unwrap_or_default();
        Self {
            providers,
            revision,
        }
    }

    pub fn get(&self, provider_id: &str) -> Option<&AccountProviderEntitlement> {
        self.providers.get(provider_id)
    }
}

/// Source of built-in account provider entitlement state.
pub trait AccountEntitlementSource: Send + Sync {
    /// Resolves the entitlement state for the catalog's account providers.
    /// Implementations must fail closed (missing entries / `entitled: false`)
    /// when evidence is unavailable.
    fn resolve(&self, catalog: &BuiltinCatalog) -> AccountEntitlementSnapshot;
}

/// Local account connection evidence: the host credential store (OAuth
/// session / JWT / linked BigModel) plus the persisted account connection
/// settings (`providerFamilyDomain`, `providerFamilyConnectionSelections`).
pub struct LocalAccountEntitlementSource {
    paths: WitcodePaths,
    credential_store: CredentialStore,
    cache: Mutex<Option<EntitlementCacheEntry>>,
}

/// Cached entitlement snapshot keyed by the raw source bytes (settings file +
/// credential store file) and the catalog revision. The JWT expiry is tracked
/// separately so a cached Start Plan entitlement expires on time even when the
/// credential files are unchanged.
struct EntitlementCacheEntry {
    catalog_revision: String,
    settings_raw: Option<Vec<u8>>,
    credentials_raw: Option<Vec<u8>>,
    snapshot: AccountEntitlementSnapshot,
    /// Local (unverified) JWT `exp` observed while resolving, if any.
    jwt_exp: Option<i64>,
    /// Unix seconds used for the JWT lifetime check when the snapshot was
    /// resolved.
    computed_at: i64,
}

impl EntitlementCacheEntry {
    fn matches(
        &self,
        catalog_revision: &str,
        settings_raw: &Option<Vec<u8>>,
        credentials_raw: &Option<Vec<u8>>,
        now_unix_seconds: i64,
    ) -> bool {
        self.catalog_revision == catalog_revision
            && self.settings_raw.as_ref() == settings_raw.as_ref()
            && self.credentials_raw.as_ref() == credentials_raw.as_ref()
            && jwt_accepting_at(self.jwt_exp, self.computed_at)
                == jwt_accepting_at(self.jwt_exp, now_unix_seconds)
    }
}

impl fmt::Debug for LocalAccountEntitlementSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalAccountEntitlementSource")
            .field("paths", &self.paths)
            .field("credential_store", &self.credential_store)
            .finish()
    }
}

impl LocalAccountEntitlementSource {
    pub fn new(paths: WitcodePaths, credential_store: CredentialStore) -> Self {
        Self {
            paths,
            credential_store,
            cache: Mutex::new(None),
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    fn resolve_inner(
        &self,
        catalog: &BuiltinCatalog,
        now: i64,
    ) -> Result<AccountEntitlementSnapshot, String> {
        let settings = read_account_connection_settings(&self.paths.bootstrap_setting_file())?;

        let mut paid_identities: BTreeMap<&str, Option<PaidAccountIdentity>> = BTreeMap::new();
        let mut start_identities: BTreeMap<&str, Option<StartPlanIdentity>> = BTreeMap::new();
        for family in ACCOUNT_FAMILIES {
            // Storage / malformed session errors are fail-closed: no identity.
            let paid = load_paid_account_identity(&self.credential_store, family)
                .ok()
                .flatten();
            let start = load_start_plan_identity(&self.credential_store, family, now)
                .ok()
                .flatten();
            paid_identities.insert(family, paid);
            start_identities.insert(family, start);
        }

        let mut entries: Vec<CatalogAccountProvider> = Vec::new();
        for rule in &catalog.builtin_providers {
            let config = rule_config(rule);
            let Some(access) = config.get("access").and_then(Value::as_object) else {
                continue;
            };
            if access.get("type").and_then(Value::as_str) != Some("zhipu-account") {
                continue;
            }
            let Some(provider_id) = rule_provider_id(rule) else {
                continue;
            };
            let Some(family) = access.get("accountType").and_then(Value::as_str) else {
                continue;
            };
            let Some(mode) = access.get("mode").and_then(Value::as_str) else {
                continue;
            };
            entries.push(CatalogAccountProvider {
                provider_id: provider_id.to_string(),
                family: family.to_string(),
                mode: mode.to_string(),
            });
        }

        let mut providers: BTreeMap<String, AccountProviderEntitlement> = BTreeMap::new();
        for entry in &entries {
            if is_derived_mode(&entry.mode) {
                continue;
            }
            let paid = paid_identities
                .get(entry.family.as_str())
                .and_then(Option::as_ref);
            let start = start_identities
                .get(entry.family.as_str())
                .and_then(Option::as_ref);
            let state = resolve_regular_account_provider(
                &settings,
                &entry.family,
                &entry.mode,
                paid,
                start,
            );
            providers.insert(entry.provider_id.clone(), state);
        }
        for entry in &entries {
            if !is_derived_mode(&entry.mode) {
                continue;
            }
            let state =
                resolve_derived_account_provider(&settings, &entry.family, &entries, &providers);
            providers.insert(entry.provider_id.clone(), state);
        }
        Ok(AccountEntitlementSnapshot::new(providers))
    }

    fn resolve_fail_closed(
        &self,
        catalog: &BuiltinCatalog,
        now: i64,
    ) -> AccountEntitlementSnapshot {
        match self.resolve_inner(catalog, now) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "account provider entitlement resolution failed closed"
                );
                AccountEntitlementSnapshot::new(BTreeMap::new())
            }
        }
    }

    fn cached_snapshot(
        &self,
        catalog_revision: &str,
        settings_raw: &Option<Vec<u8>>,
        credentials_raw: &Option<Vec<u8>>,
        now: i64,
    ) -> Option<AccountEntitlementSnapshot> {
        let cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.as_ref().and_then(|entry| {
            entry
                .matches(catalog_revision, settings_raw, credentials_raw, now)
                .then(|| entry.snapshot.clone())
        })
    }

    fn store_cache(&self, entry: EntitlementCacheEntry) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = Some(entry);
    }
}

impl AccountEntitlementSource for LocalAccountEntitlementSource {
    fn resolve(&self, catalog: &BuiltinCatalog) -> AccountEntitlementSnapshot {
        let now = match account_clock_now() {
            Ok(now) => now,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "account provider entitlement resolution failed closed"
                );
                return AccountEntitlementSnapshot::new(BTreeMap::new());
            }
        };
        let settings_path = self.paths.bootstrap_setting_file();
        let credentials_path = self.credential_store.file_path();
        // Raw unreadable inputs bypass the cache so transient errors keep
        // failing closed instead of serving a stale cached snapshot.
        let Ok(settings_raw) = read_raw_input(&settings_path) else {
            return self.resolve_fail_closed(catalog, now);
        };
        let Ok(credentials_raw) = read_raw_input(credentials_path) else {
            return self.resolve_fail_closed(catalog, now);
        };
        if let Some(snapshot) =
            self.cached_snapshot(&catalog.revision, &settings_raw, &credentials_raw, now)
        {
            return snapshot;
        }
        let snapshot = match self.resolve_inner(catalog, now) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // Resolution errors (invalid settings, clock error) fail
                // closed and are not cached, so a transient read failure can
                // never pin a stale snapshot.
                tracing::debug!(
                    %error,
                    "account provider entitlement resolution failed closed"
                );
                return AccountEntitlementSnapshot::new(BTreeMap::new());
            }
        };
        // Track the local JWT expiry so a cached Start Plan eligibility turns
        // unentitled as soon as the token expires. When the credential store
        // cannot be read, skip caching (fail closed, no stale persistence).
        let jwt_exp = match self.credential_store.load(WITCODE_JWT_TOKEN_KEY) {
            Ok(token) => token.as_deref().and_then(local_jwt_expiry),
            Err(_) => return snapshot,
        };
        // Cache only when the inputs were stable across the resolution; a
        // concurrent write or read error must not pair old bytes with a new
        // snapshot.
        let settings_stable =
            matches!(read_raw_input(&settings_path), Ok(after) if after == settings_raw);
        let credentials_stable =
            matches!(read_raw_input(credentials_path), Ok(after) if after == credentials_raw);
        if settings_stable && credentials_stable {
            self.store_cache(EntitlementCacheEntry {
                catalog_revision: catalog.revision.clone(),
                settings_raw,
                credentials_raw,
                snapshot: snapshot.clone(),
                jwt_exp,
                computed_at: now,
            });
        }
        snapshot
    }
}

fn account_clock_now() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|_| "system clock is before the Unix epoch".to_string())
}

fn read_raw_input(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Extracts the local (unverified) JWT `exp` claim; mirrors the lifetime gate
/// used by `load_start_plan_identity` (unparseable tokens yield `None`).
fn local_jwt_expiry(token: &str) -> Option<i64> {
    jwt_expiry_for_test(token.trim())
}

/// Whether a JWT with `exp` passes the local lifetime check at `now`.
fn jwt_accepting_at(jwt_exp: Option<i64>, now_unix_seconds: i64) -> bool {
    jwt_exp.is_some_and(|exp| exp > now_unix_seconds + JWT_EXPIRY_SKEW_SECONDS)
}

struct CatalogAccountProvider {
    provider_id: String,
    family: String,
    mode: String,
}

fn is_derived_mode(mode: &str) -> bool {
    matches!(mode, "off-peak" | "highspeed")
}

#[derive(Debug, Clone, Default)]
struct AccountConnectionSettings {
    provider_family_domain: Option<String>,
    selections: BTreeMap<String, FamilyConnectionSelection>,
}

#[derive(Debug, Clone)]
struct FamilyConnectionSelection {
    kind: String,
    product_id: Option<String>,
    organization_id: Option<String>,
    project_id: Option<String>,
}

impl FamilyConnectionSelection {
    fn team_identity_complete(&self) -> bool {
        self.kind == "team-coding-plan"
            && self.product_id.is_some()
            && self.organization_id.is_some()
            && self.project_id.is_some()
    }
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn read_account_connection_settings(path: &Path) -> Result<AccountConnectionSettings, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AccountConnectionSettings::default());
        }
        Err(error) => {
            return Err(format!("failed to read settings file: {error}"));
        }
    };
    let value: Value =
        serde_json::from_str(&raw).map_err(|error| format!("invalid settings JSON: {error}"))?;
    let migrated = migrate_legacy_account_connection_settings(&value);
    let settings =
        parse_settings(&migrated).map_err(|error| format!("invalid settings: {error}"))?;

    let provider_family_domain = settings
        .get("providerFamilyDomain")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|domain| ACCOUNT_FAMILIES.contains(domain))
        .map(str::to_string);

    let mut selections = BTreeMap::new();
    if let Some(object) = settings
        .get("providerFamilyConnectionSelections")
        .and_then(Value::as_object)
    {
        for family in ACCOUNT_FAMILIES {
            let Some(selection) = object.get(family).and_then(Value::as_object) else {
                continue;
            };
            let Some(kind) = selection.get("kind").and_then(Value::as_str) else {
                continue;
            };
            selections.insert(
                family.to_string(),
                FamilyConnectionSelection {
                    kind: kind.to_string(),
                    product_id: nonempty_string(selection.get("productId")),
                    organization_id: nonempty_string(selection.get("organizationId")),
                    project_id: nonempty_string(selection.get("projectId")),
                },
            );
        }
    }

    Ok(AccountConnectionSettings {
        provider_family_domain,
        selections,
    })
}

fn resolve_regular_account_provider(
    settings: &AccountConnectionSettings,
    family: &str,
    mode: &str,
    paid_identity: Option<&PaidAccountIdentity>,
    start_identity: Option<&StartPlanIdentity>,
) -> AccountProviderEntitlement {
    let selection = settings.selections.get(family);
    match mode {
        "start-plan" => {
            let current = start_identity.is_some_and(|identity| {
                let effective_family = settings
                    .provider_family_domain
                    .as_deref()
                    .or(identity.login_provider_family.as_deref());
                effective_family == Some(family) && !identity.account_identity.trim().is_empty()
            });
            match start_identity {
                Some(identity) if !identity.account_identity.trim().is_empty() => {
                    AccountProviderEntitlement {
                        entitled: true,
                        current: Some(current),
                        unavailable_reason: None,
                        models: None,
                    }
                }
                _ => AccountProviderEntitlement {
                    entitled: false,
                    current: Some(false),
                    unavailable_reason: Some("not-connected".to_string()),
                    models: None,
                },
            }
        }
        "individual-coding-plan" => {
            let current = settings.provider_family_domain.as_deref() == Some(family)
                && selection.is_some_and(|selection| selection.kind == mode);
            match paid_identity {
                Some(identity) if !identity.account_identity.trim().is_empty() => {
                    AccountProviderEntitlement {
                        entitled: true,
                        current: Some(current),
                        unavailable_reason: None,
                        models: None,
                    }
                }
                _ => AccountProviderEntitlement {
                    entitled: false,
                    current: Some(current),
                    unavailable_reason: Some("not-connected".to_string()),
                    models: None,
                },
            }
        }
        "team-coding-plan" => {
            let current = settings.provider_family_domain.as_deref() == Some(family)
                && selection.is_some_and(|selection| selection.kind == mode);
            let team_selected = settings.provider_family_domain.as_deref() == Some(family)
                && selection.is_some_and(FamilyConnectionSelection::team_identity_complete);
            let connected =
                paid_identity.is_some_and(|identity| !identity.account_identity.trim().is_empty());
            if connected && team_selected {
                AccountProviderEntitlement {
                    entitled: true,
                    current: Some(true),
                    unavailable_reason: None,
                    models: None,
                }
            } else {
                AccountProviderEntitlement {
                    entitled: false,
                    current: Some(current),
                    unavailable_reason: Some(if connected {
                        "not-entitled".to_string()
                    } else {
                        "not-connected".to_string()
                    }),
                    models: None,
                }
            }
        }
        _ => AccountProviderEntitlement::unentitled(UNSUPPORTED_ACCOUNT_CONFIGURATION),
    }
}

fn resolve_derived_account_provider(
    settings: &AccountConnectionSettings,
    family: &str,
    entries: &[CatalogAccountProvider],
    providers: &BTreeMap<String, AccountProviderEntitlement>,
) -> AccountProviderEntitlement {
    if settings.provider_family_domain.as_deref() != Some(family) {
        return AccountProviderEntitlement::unentitled("not-connected");
    }
    let Some(selection) = settings.selections.get(family) else {
        return AccountProviderEntitlement::unentitled("not-connected");
    };
    if !matches!(
        selection.kind.as_str(),
        "individual-coding-plan" | "team-coding-plan"
    ) {
        return AccountProviderEntitlement::unentitled("not-connected");
    }
    if selection.kind == "team-coding-plan" && !selection.team_identity_complete() {
        return AccountProviderEntitlement::unentitled("not-entitled");
    }
    let Some(source) = entries.iter().find(|entry| {
        entry.family == family && entry.mode == selection.kind && !is_derived_mode(&entry.mode)
    }) else {
        return AccountProviderEntitlement::unentitled("not-connected");
    };
    match providers.get(&source.provider_id) {
        Some(state) if state.entitled => AccountProviderEntitlement {
            entitled: true,
            current: None,
            unavailable_reason: None,
            models: None,
        },
        Some(state) => AccountProviderEntitlement {
            entitled: false,
            current: None,
            unavailable_reason: state
                .unavailable_reason
                .clone()
                .or_else(|| Some("not-entitled".to_string())),
            models: None,
        },
        None => AccountProviderEntitlement::unentitled("not-connected"),
    }
}
