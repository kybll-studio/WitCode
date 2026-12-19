//! Credential repository mirroring `oauthCredentialRepo.ts`.
//!
//! All session reads are compare-and-set safe: a snapshot is re-read if the
//! active provider or session revision changes concurrently, and writes carry
//! the originating snapshot as `expected` so two OAuth flows cannot overwrite
//! each other.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value as Json};
use uuid::Uuid;

use crate::credential::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};
use crate::oauth::types::{
    access_token_key, is_builtin_oauth_provider, is_zai_oauth_provider, parse_profile_from_stored,
    persisted_profile_json, read_linked_bigmodel, refresh_token_key, user_info_key,
    OAuthAccountAvailability, OAuthLinkedBigModel, OAuthLoginAttribution, OAuthTokenSet,
    OAuthUserProfile, OAuthWebsiteSession, ACTIVE_PROVIDER_KEY, BIGMODEL_PROVIDER_ID,
    LOGIN_ATTRIBUTION_KEY, OAUTH_LINKED_BIGMODEL_KEY, OAUTH_SESSION_REVISION_KEY,
    WITCODE_JWT_TOKEN_KEY, ZAI_CN_PROVIDER_ID, ZAI_PROVIDER_ID,
};

pub const KNOWN_OAUTH_PROVIDER_IDS: [&str; 3] =
    [BIGMODEL_PROVIDER_ID, ZAI_PROVIDER_ID, ZAI_CN_PROVIDER_ID];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OAuthSessionSnapshot {
    pub values: BTreeMap<String, Option<String>>,
}

impl OAuthSessionSnapshot {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).and_then(|value| value.as_deref())
    }

    pub fn active_provider(&self) -> Option<String> {
        self.get(ACTIVE_PROVIDER_KEY).map(ToOwned::to_owned)
    }

    pub fn session_revision(&self) -> Option<String> {
        self.get(OAUTH_SESSION_REVISION_KEY).map(ToOwned::to_owned)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthIdentityMaterial {
    pub login_provider: String,
    pub witcode_user_id: String,
    pub session_revision: Option<String>,
    pub witcode_jwt_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthAccountMaterial {
    pub family: String,
    pub login_provider: String,
    pub witcode_user_id: String,
    pub session_revision: Option<String>,
    pub account_identity: String,
    pub access_token: String,
    pub witcode_jwt_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthStartPlanMaterial {
    pub family: String,
    pub login_provider: String,
    pub witcode_user_id: String,
    pub session_revision: Option<String>,
    pub account_identity: String,
    pub witcode_jwt_token: Option<String>,
}

pub fn resolve_start_plan_family_from_oauth_provider(provider: &str) -> Option<&'static str> {
    match provider {
        ZAI_PROVIDER_ID => Some("zai"),
        BIGMODEL_PROVIDER_ID | ZAI_CN_PROVIDER_ID => Some("bigmodel"),
        _ => None,
    }
}

pub fn is_credential_decrypt_error(error: &ServiceError) -> bool {
    error.message.contains("凭据解密失败")
        || error.message.contains("CredentialDecryptFailed")
        || error.message.contains("credential decrypt")
}

pub struct OAuthCredentialRepo {
    credentials: Arc<dyn CredentialAccess>,
    known_provider_ids: Vec<String>,
}

impl OAuthCredentialRepo {
    pub fn new(credentials: Arc<dyn CredentialAccess>, provider_ids: &[String]) -> Self {
        let mut known_provider_ids: Vec<String> = KNOWN_OAUTH_PROVIDER_IDS
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        for provider_id in provider_ids {
            if !provider_id.is_empty() && !known_provider_ids.contains(provider_id) {
                known_provider_ids.push(provider_id.clone());
            }
        }
        Self {
            credentials,
            known_provider_ids,
        }
    }

    pub fn credentials(&self) -> &Arc<dyn CredentialAccess> {
        &self.credentials
    }

    pub fn session_keys(&self) -> Vec<String> {
        let mut keys = vec![
            ACTIVE_PROVIDER_KEY.to_owned(),
            WITCODE_JWT_TOKEN_KEY.to_owned(),
            OAUTH_SESSION_REVISION_KEY.to_owned(),
            OAUTH_LINKED_BIGMODEL_KEY.to_owned(),
        ];
        for provider in &self.known_provider_ids {
            keys.push(access_token_key(provider));
            keys.push(refresh_token_key(provider));
            keys.push(user_info_key(provider));
        }
        keys
    }

    fn clear_corrupt_oauth_session(
        &self,
        expected: Option<&OAuthSessionSnapshot>,
    ) -> ServiceResult<()> {
        let mut changes: BTreeMap<String, Option<String>> = self
            .session_keys()
            .into_iter()
            .map(|key| (key, None))
            .collect();
        changes.insert(
            OAUTH_SESSION_REVISION_KEY.to_owned(),
            Some(Uuid::new_v4().to_string()),
        );
        match self
            .credentials
            .update_many(&changes, expected.map(|snapshot| &snapshot.values))
        {
            Ok(_) => Ok(()),
            Err(error) if is_credential_decrypt_error(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub async fn load_session_snapshot(&self) -> ServiceResult<OAuthSessionSnapshot> {
        for _attempt in 0..3 {
            let identity_keys = [ACTIVE_PROVIDER_KEY, OAUTH_SESSION_REVISION_KEY];
            let identity = match self.credentials.load_many(&identity_keys) {
                Ok(values) => values,
                Err(error) if is_credential_decrypt_error(&error) => {
                    self.clear_corrupt_oauth_session(None)?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let provider = identity
                .get(ACTIVE_PROVIDER_KEY)
                .cloned()
                .flatten()
                .filter(|value| !value.is_empty());
            let mut keys: Vec<String> = vec![
                ACTIVE_PROVIDER_KEY.to_owned(),
                WITCODE_JWT_TOKEN_KEY.to_owned(),
                OAUTH_SESSION_REVISION_KEY.to_owned(),
            ];
            if let Some(provider) = provider.as_deref() {
                keys.push(access_token_key(provider));
                keys.push(refresh_token_key(provider));
                keys.push(user_info_key(provider));
            }
            let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            let snapshot = match self.credentials.load_many(&key_refs) {
                Ok(values) => values,
                Err(error) if is_credential_decrypt_error(&error) => {
                    let expected = OAuthSessionSnapshot {
                        values: identity.clone(),
                    };
                    self.clear_corrupt_oauth_session(Some(&expected))?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let snapshot_provider = snapshot
                .get(ACTIVE_PROVIDER_KEY)
                .cloned()
                .flatten()
                .filter(|value| !value.is_empty());
            let identity_matches = snapshot_provider == provider
                && snapshot.get(OAUTH_SESSION_REVISION_KEY)
                    == identity.get(OAUTH_SESSION_REVISION_KEY);
            if !identity_matches {
                continue;
            }
            let Some(provider) = provider else {
                return Ok(OAuthSessionSnapshot { values: snapshot });
            };
            if !is_builtin_oauth_provider(&provider) {
                return Ok(OAuthSessionSnapshot { values: snapshot });
            }
            let mut full_keys = key_refs.clone();
            full_keys.push(OAUTH_LINKED_BIGMODEL_KEY);
            match self.credentials.load_many(&full_keys) {
                Ok(full) => {
                    let full_provider = full
                        .get(ACTIVE_PROVIDER_KEY)
                        .cloned()
                        .flatten()
                        .filter(|value| !value.is_empty());
                    if full_provider == Some(provider.clone())
                        && full.get(OAUTH_SESSION_REVISION_KEY)
                            == snapshot.get(OAUTH_SESSION_REVISION_KEY)
                    {
                        return Ok(OAuthSessionSnapshot { values: full });
                    }
                }
                Err(error) if is_credential_decrypt_error(&error) => {
                    // A corrupt linked BigModel entry must only clear that link,
                    // never sign out the still-valid primary session.
                    let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
                    changes.insert(OAUTH_LINKED_BIGMODEL_KEY.to_owned(), None);
                    changes.insert(
                        OAUTH_SESSION_REVISION_KEY.to_owned(),
                        Some(Uuid::new_v4().to_string()),
                    );
                    match self.credentials.update_many(&changes, Some(&snapshot)) {
                        Ok(_) => {}
                        Err(update_error) if is_credential_decrypt_error(&update_error) => {}
                        Err(update_error) => return Err(update_error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(ServiceError::new(
            "OAuth session changed while reading credentials",
        ))
    }

    pub fn profile_from_snapshot(
        &self,
        snapshot: &OAuthSessionSnapshot,
        provider: &str,
    ) -> Option<OAuthUserProfile> {
        let raw = snapshot.get(&user_info_key(provider))?;
        parse_profile_from_stored(raw, Some(provider))
    }

    pub fn token_set_from_snapshot(
        &self,
        snapshot: &OAuthSessionSnapshot,
        provider: &str,
    ) -> Option<OAuthTokenSet> {
        let access_token = snapshot.get(&access_token_key(provider))?.to_owned();
        if access_token.is_empty() {
            return None;
        }
        let refresh_token = snapshot
            .get(&refresh_token_key(provider))
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let witcode_jwt_token = snapshot
            .get(WITCODE_JWT_TOKEN_KEY)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let mut linked_big_model: Option<OAuthLinkedBigModel> = None;
        if let Some(raw) = snapshot.get(OAUTH_LINKED_BIGMODEL_KEY) {
            if let Ok(parsed) = serde_json::from_str::<Json>(raw) {
                let raw_user_id = parsed.get("userId").and_then(Json::as_str);
                let profile_id = self.profile_from_snapshot(snapshot, provider).map(|p| p.id);
                if let (Some(raw_user_id), Some(profile_id)) = (raw_user_id, profile_id) {
                    if raw_user_id == profile_id {
                        let customer_id = parsed
                            .get("customerId")
                            .and_then(Json::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty());
                        let access_token = parsed
                            .get("accessToken")
                            .and_then(Json::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty());
                        if let (Some(customer_id), Some(access_token)) = (customer_id, access_token)
                        {
                            linked_big_model = Some(OAuthLinkedBigModel {
                                customer_id: customer_id.to_owned(),
                                access_token: access_token.to_owned(),
                            });
                        }
                    }
                }
            }
        }
        Some(OAuthTokenSet {
            access_token,
            refresh_token,
            expires_at: None,
            witcode_jwt_token,
            linked_big_model,
        })
    }

    pub async fn load_identity_material(&self) -> ServiceResult<Option<OAuthIdentityMaterial>> {
        let snapshot = self.load_session_snapshot().await?;
        let Some(provider) = snapshot.active_provider() else {
            return Ok(None);
        };
        let Some(profile) = self.profile_from_snapshot(&snapshot, &provider) else {
            return Ok(None);
        };
        let Some(jwt) = snapshot
            .get(WITCODE_JWT_TOKEN_KEY)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        Ok(Some(OAuthIdentityMaterial {
            login_provider: provider,
            witcode_user_id: profile.id,
            session_revision: snapshot.session_revision(),
            witcode_jwt_token: jwt.to_owned(),
        }))
    }

    fn material_from_snapshot(
        &self,
        snapshot: &OAuthSessionSnapshot,
        family: &str,
    ) -> Option<OAuthAccountMaterial> {
        let login_provider = snapshot.active_provider()?;
        let profile = self.profile_from_snapshot(snapshot, &login_provider)?;
        let tokens = self.token_set_from_snapshot(snapshot, &login_provider)?;
        let direct = login_provider == family;
        let linked = if family == "bigmodel" {
            tokens.linked_big_model.as_ref()
        } else {
            None
        };
        if !direct && linked.is_none() {
            return None;
        }
        let (account_identity, access_token) = match linked {
            Some(linked) => (linked.customer_id.clone(), linked.access_token.clone()),
            None => (profile.id.clone(), tokens.access_token.clone()),
        };
        Some(OAuthAccountMaterial {
            family: family.to_owned(),
            login_provider,
            witcode_user_id: profile.id,
            session_revision: snapshot.session_revision(),
            account_identity,
            access_token,
            witcode_jwt_token: tokens.witcode_jwt_token,
        })
    }

    pub async fn load_family_material(
        &self,
        family: &str,
    ) -> ServiceResult<Option<OAuthAccountMaterial>> {
        let snapshot = self.load_session_snapshot().await?;
        Ok(self.material_from_snapshot(&snapshot, family))
    }

    pub async fn load_start_plan_material(
        &self,
        family: &str,
    ) -> ServiceResult<Option<OAuthStartPlanMaterial>> {
        let snapshot = self.load_session_snapshot().await?;
        if let Some(account) = self.material_from_snapshot(&snapshot, family) {
            return Ok(Some(OAuthStartPlanMaterial {
                family: account.family,
                login_provider: account.login_provider,
                witcode_user_id: account.witcode_user_id,
                session_revision: account.session_revision,
                account_identity: account.account_identity,
                witcode_jwt_token: account.witcode_jwt_token,
            }));
        }
        let Some(login_provider) = snapshot.active_provider() else {
            return Ok(None);
        };
        if resolve_start_plan_family_from_oauth_provider(&login_provider) != Some(family) {
            return Ok(None);
        }
        let Some(profile) = self.profile_from_snapshot(&snapshot, &login_provider) else {
            return Ok(None);
        };
        let Some(tokens) = self.token_set_from_snapshot(&snapshot, &login_provider) else {
            return Ok(None);
        };
        Ok(Some(OAuthStartPlanMaterial {
            family: family.to_owned(),
            login_provider,
            witcode_user_id: profile.id.clone(),
            session_revision: snapshot.session_revision(),
            account_identity: profile.id,
            witcode_jwt_token: tokens.witcode_jwt_token,
        }))
    }

    pub async fn load_website_session(&self) -> ServiceResult<Option<OAuthWebsiteSession>> {
        let snapshot = self.load_session_snapshot().await?;
        let Some(provider) = snapshot.active_provider() else {
            return Ok(None);
        };
        let Some(profile) = self.profile_from_snapshot(&snapshot, &provider) else {
            return Ok(None);
        };
        let Some(tokens) = self.token_set_from_snapshot(&snapshot, &provider) else {
            return Ok(None);
        };
        let legacy_oauth_token = if provider == ZAI_PROVIDER_ID || provider == BIGMODEL_PROVIDER_ID
        {
            Some(tokens.access_token)
        } else {
            None
        };
        Ok(Some(OAuthWebsiteSession {
            login_provider: provider,
            user_id: profile.id,
            session_revision: snapshot.session_revision(),
            witcode_jwt_token: tokens.witcode_jwt_token,
            legacy_oauth_token,
        }))
    }

    pub async fn load_account_availability(&self) -> ServiceResult<OAuthAccountAvailability> {
        let snapshot = self.load_session_snapshot().await?;
        let provider = snapshot.active_provider();
        let profile = provider
            .as_deref()
            .and_then(|provider| self.profile_from_snapshot(&snapshot, provider));
        let families: Vec<String> = ["zai", "bigmodel"]
            .into_iter()
            .filter(|family| self.material_from_snapshot(&snapshot, family).is_some())
            .map(ToOwned::to_owned)
            .collect();
        Ok(OAuthAccountAvailability {
            login_provider: profile.as_ref().and(provider.clone()),
            user_id: profile.map(|profile| profile.id),
            session_revision: snapshot.session_revision(),
            families,
        })
    }

    pub async fn commit_session(
        &self,
        expected: &OAuthSessionSnapshot,
        provider: &str,
        token_set: &OAuthTokenSet,
        profile: &OAuthUserProfile,
    ) -> ServiceResult<bool> {
        let mut changes: BTreeMap<String, Option<String>> = self
            .session_keys()
            .into_iter()
            .map(|key| (key, None))
            .collect();
        changes.insert(ACTIVE_PROVIDER_KEY.to_owned(), Some(provider.to_owned()));
        changes.insert(
            OAUTH_SESSION_REVISION_KEY.to_owned(),
            Some(Uuid::new_v4().to_string()),
        );
        changes.insert(
            WITCODE_JWT_TOKEN_KEY.to_owned(),
            token_set.witcode_jwt_token.clone(),
        );
        changes.insert(
            OAUTH_LINKED_BIGMODEL_KEY.to_owned(),
            token_set.linked_big_model.as_ref().map(|linked| {
                json!({
                    "userId": profile.id,
                    "customerId": linked.customer_id,
                    "accessToken": linked.access_token,
                })
                .to_string()
            }),
        );
        changes.insert(
            access_token_key(provider),
            Some(token_set.access_token.clone()),
        );
        changes.insert(refresh_token_key(provider), token_set.refresh_token.clone());
        changes.insert(
            user_info_key(provider),
            Some(persisted_profile_json(provider, profile).to_string()),
        );
        self.credentials
            .update_many(&changes, Some(&expected.values))
    }

    pub async fn clear_session(&self, expected: &OAuthSessionSnapshot) -> ServiceResult<bool> {
        let mut changes: BTreeMap<String, Option<String>> = self
            .session_keys()
            .into_iter()
            .map(|key| (key, None))
            .collect();
        changes.insert(
            OAUTH_SESSION_REVISION_KEY.to_owned(),
            Some(Uuid::new_v4().to_string()),
        );
        self.credentials
            .update_many(&changes, Some(&expected.values))
    }

    pub async fn clear_active_session(
        &self,
        expected: Option<&OAuthSessionSnapshot>,
    ) -> ServiceResult<bool> {
        match expected {
            Some(snapshot) => self.clear_session(snapshot).await,
            None => {
                let snapshot = self.load_session_snapshot().await?;
                self.clear_session(&snapshot).await
            }
        }
    }

    pub async fn load_active_provider(&self) -> ServiceResult<Option<String>> {
        match self.credentials.load(ACTIVE_PROVIDER_KEY) {
            Ok(provider) => Ok(provider.filter(|value| !value.is_empty())),
            Err(error) if is_credential_decrypt_error(&error) => {
                self.clear_corrupt_oauth_session(None)?;
                let provider = self.credentials.load(ACTIVE_PROVIDER_KEY)?;
                Ok(provider.filter(|value| !value.is_empty()))
            }
            Err(error) => Err(error),
        }
    }

    pub async fn load_token_set(&self, provider: &str) -> ServiceResult<Option<OAuthTokenSet>> {
        let snapshot = self.load_session_snapshot().await?;
        Ok(self.token_set_from_snapshot(&snapshot, provider))
    }

    pub async fn load_user_profile(
        &self,
        provider: &str,
    ) -> ServiceResult<Option<OAuthUserProfile>> {
        let snapshot = self.load_session_snapshot().await?;
        Ok(self.profile_from_snapshot(&snapshot, provider))
    }

    pub async fn load_cached_session_tokens(
        &self,
        provider: &str,
    ) -> ServiceResult<Option<Vec<(String, String)>>> {
        let snapshot = self.load_session_snapshot().await?;
        if snapshot.active_provider().as_deref() != Some(provider) {
            return Ok(None);
        }
        Ok(Some(vec![
            (
                WITCODE_JWT_TOKEN_KEY.to_owned(),
                snapshot
                    .get(WITCODE_JWT_TOKEN_KEY)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
            ),
            (
                access_token_key(provider),
                snapshot
                    .get(&access_token_key(provider))
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
            ),
        ]))
    }

    pub async fn save_token_set(
        &self,
        provider: &str,
        token_set: &OAuthTokenSet,
        expected: Option<&OAuthSessionSnapshot>,
    ) -> ServiceResult<bool> {
        let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
        changes.insert(
            access_token_key(provider),
            Some(token_set.access_token.clone()),
        );
        changes.insert(refresh_token_key(provider), token_set.refresh_token.clone());
        changes.insert(
            WITCODE_JWT_TOKEN_KEY.to_owned(),
            token_set.witcode_jwt_token.clone(),
        );
        changes.insert(
            OAUTH_SESSION_REVISION_KEY.to_owned(),
            Some(Uuid::new_v4().to_string()),
        );
        match expected {
            Some(snapshot) => self
                .credentials
                .update_many(&changes, Some(&snapshot.values)),
            None => {
                let snapshot = self.load_session_snapshot().await?;
                self.credentials
                    .update_many(&changes, Some(&snapshot.values))
            }
        }
    }

    pub async fn save_user_profile(
        &self,
        provider: &str,
        profile: &OAuthUserProfile,
        expected: Option<&OAuthSessionSnapshot>,
    ) -> ServiceResult<bool> {
        let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
        changes.insert(
            user_info_key(provider),
            Some(persisted_profile_json(provider, profile).to_string()),
        );
        changes.insert(
            OAUTH_SESSION_REVISION_KEY.to_owned(),
            Some(Uuid::new_v4().to_string()),
        );
        match expected {
            Some(snapshot) => self
                .credentials
                .update_many(&changes, Some(&snapshot.values)),
            None => {
                let snapshot = self.load_session_snapshot().await?;
                self.credentials
                    .update_many(&changes, Some(&snapshot.values))
            }
        }
    }

    pub async fn save_login_attribution(
        &self,
        attribution: &OAuthLoginAttribution,
    ) -> ServiceResult<()> {
        let mut object = serde_json::Map::new();
        for (key, value) in [
            ("channel_id", attribution.channel_id.as_deref()),
            ("utm_source", attribution.utm_source.as_deref()),
            ("utm_campaign", attribution.utm_campaign.as_deref()),
        ] {
            if let Some(trimmed) = value.map(str::trim).filter(|value| !value.is_empty()) {
                object.insert(key.to_owned(), Json::String(trimmed.to_owned()));
            }
        }
        if object.is_empty() {
            return Ok(());
        }
        self.credentials
            .save(LOGIN_ATTRIBUTION_KEY, &Json::Object(object).to_string())
    }

    pub async fn load_login_attribution(&self) -> ServiceResult<Option<OAuthLoginAttribution>> {
        let raw = match self.credentials.load(LOGIN_ATTRIBUTION_KEY) {
            Ok(value) => value,
            Err(error) if is_credential_decrypt_error(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(raw) = raw.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let Ok(parsed) = serde_json::from_str::<Json>(&raw) else {
            let _ = self.credentials.delete(LOGIN_ATTRIBUTION_KEY);
            return Ok(None);
        };
        let stored = match parsed.get("params") {
            Some(params) if params.is_object() => params.clone(),
            _ => parsed,
        };
        let read = |key: &str| -> Option<String> {
            stored
                .get(key)
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
        };
        let attribution = OAuthLoginAttribution {
            channel_id: read("channel_id"),
            utm_source: read("utm_source"),
            utm_campaign: read("utm_campaign"),
        };
        if attribution.is_empty() {
            let _ = self.credentials.delete(LOGIN_ATTRIBUTION_KEY);
            return Ok(None);
        }
        Ok(Some(attribution))
    }

    pub async fn clear_all(&self) -> ServiceResult<()> {
        let snapshot = self.load_session_snapshot().await?;
        if !self.clear_session(&snapshot).await? {
            return Err(ServiceError::new("OAuth session changed before logout"));
        }
        Ok(())
    }

    pub async fn clear_provider(&self, provider: &str) -> ServiceResult<()> {
        let snapshot = self.load_session_snapshot().await?;
        if snapshot.active_provider().as_deref() == Some(provider) {
            self.clear_session(&snapshot).await?;
            return Ok(());
        }
        let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
        changes.insert(access_token_key(provider), None);
        changes.insert(refresh_token_key(provider), None);
        changes.insert(user_info_key(provider), None);
        changes.insert(
            OAUTH_SESSION_REVISION_KEY.to_owned(),
            Some(Uuid::new_v4().to_string()),
        );
        self.credentials
            .update_many(&changes, Some(&snapshot.values))?;
        Ok(())
    }
}

/// Reads the linked BigModel association stored inside a poll/profile payload.
pub fn parse_linked_bigmodel_field(data: &Json) -> ServiceResult<Option<OAuthLinkedBigModel>> {
    read_linked_bigmodel(data.get("bigmodel"))
}

pub fn is_zai_provider(provider: &str) -> bool {
    is_zai_oauth_provider(provider)
}
