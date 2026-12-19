//! OAuth account credential loading for account-provider model requests.
//!
//! Mirrors the credential-material subset of the upstream
//! `oauthCredentialRepo.ts` + `accountProviderRequestAuthService.ts`:
//!
//! * login state comes from the encrypted credential store keys
//!   (`oauth:active_provider`, `oauth:<provider>:access_token`,
//!   `oauth:<provider>:user_info`, `witcodejwt`,
//!   `oauth:linked_bigmodel`);
//! * start-plan requests use the shared WitCode JWT;
//! * individual/team/off-peak/highspeed requests use the family access token
//!   (the linked BigModel token wins for the BigModel family);
//! * missing credentials, a family mismatch, or an expired/invalid JWT fail
//!   closed with an explicit error.
//!
//! Token refresh and the project-token exchange for `team-coding-plan` are NOT
//! ported here. Refresh remains owned by `witcode-oauth` / client services; this
//! module performs a read-only snapshot immediately before each attempt and
//! reports `401`/expiry failures as auth errors instead of silently retrying
//! with stale material.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use witcode_provider::{RuntimeAccountAccess, ZhipuAccountMode, ZhipuAccountType};
use witcode_storage::credentials::CredentialStore;

pub const ACTIVE_PROVIDER_KEY: &str = "oauth:active_provider";
pub const WITCODE_JWT_TOKEN_KEY: &str = "witcodejwt";
pub const OAUTH_LINKED_BIGMODEL_KEY: &str = "oauth:linked_bigmodel";
pub const OAUTH_SESSION_REVISION_KEY: &str = "oauth:session_revision";

/// Upstream JWT clock skew allowance (30 seconds).
pub const JWT_EXPIRY_SKEW_SECONDS: i64 = 30;

const ZAI_PROVIDER_ID: &str = "zai";
const ZAI_CN_PROVIDER_ID: &str = "zai_cn";
const BIGMODEL_PROVIDER_ID: &str = "bigmodel";

/// Account credential resolution failure. Every variant is fail-closed: the
/// model attempt must be aborted instead of sending an unauthenticated request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountAuthError {
    /// No active login / family material is available.
    CredentialUnavailable { family: String },
    /// The WitCode JWT exists but is expired (or its expiry cannot be trusted).
    SessionExpired { family: String },
    /// Stored OAuth state is malformed.
    InvalidSession { family: String, reason: String },
    /// Reading the encrypted credential store failed.
    Storage { reason: String },
    /// The caller-provided account scope does not match the current account.
    ScopeInvalidated,
    /// Scope validation needs account settings that are not wired in this host.
    ScopeValidationUnavailable,
}

impl AccountAuthError {
    /// User-facing message (the upstream service uses the same text for a
    /// missing account credential).
    pub fn message(&self, provider_id: &str) -> String {
        match self {
            AccountAuthError::CredentialUnavailable { .. } => {
                format!("Account request credential is unavailable: {provider_id}")
            }
            AccountAuthError::SessionExpired { .. } => {
                format!("WitCode account session has expired: {provider_id}")
            }
            AccountAuthError::InvalidSession { reason, .. } => {
                format!("WitCode account session is invalid: {provider_id} ({reason})")
            }
            AccountAuthError::Storage { reason } => {
                format!("WitCode credential store is unavailable: {reason}")
            }
            AccountAuthError::ScopeInvalidated => "project_token_scope_invalidated".to_string(),
            AccountAuthError::ScopeValidationUnavailable => {
                "project_token_scope_validation_unavailable".to_string()
            }
        }
    }
}

/// Read-only OAuth credential snapshot used to authenticate one model attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthAccountCredentials {
    pub family: String,
    pub plan_kind: String,
    pub login_provider: String,
    pub witcode_user_id: String,
    pub account_identity: String,
    pub api_key: String,
    pub witcode_jwt_token: Option<String>,
}

/// Paid-plan account identity for one family (direct login or linked BigModel
/// credentials). Used by the entitlement pipeline; never exposes tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaidAccountIdentity {
    pub account_identity: String,
}

/// Start Plan identity derived from the active OAuth login (`StartPlanMaterial`
/// equivalent). Only returned when the active login and shared WitCode JWT are
/// both present and the JWT is unexpired at the supplied clock value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartPlanIdentity {
    pub account_identity: String,
    pub login_provider: String,
    /// Family this login provider maps to for Start Plan
    /// (`resolve_start_plan_family_from_oauth_provider`).
    pub login_provider_family: Option<String>,
}

/// Loads the paid-plan identity for `family` from the OAuth credential store.
///
/// Mirrors the identity subset of [`load_account_credentials_at`]: requires an
/// active provider profile plus family material with a non-empty access token
/// (direct family login, or the linked BigModel credential for `bigmodel`).
/// Missing or malformed state returns `Ok(None)`; storage failures return an
/// error so callers can fail closed.
pub(crate) fn load_paid_account_identity(
    store: &CredentialStore,
    family: &str,
) -> Result<Option<PaidAccountIdentity>, AccountAuthError> {
    let session = SessionSnapshot::load(store, family)?;
    let Some(login_provider) = session.active_provider.clone() else {
        return Ok(None);
    };
    let Some(profile) = session.profile(&login_provider) else {
        return Ok(None);
    };
    let Some(material) = session.account_material(family, &login_provider, &profile) else {
        return Ok(None);
    };
    if material.access_token.trim().is_empty() || material.account_identity.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(PaidAccountIdentity {
        account_identity: material.account_identity,
    }))
}

/// Loads the Start Plan identity for `family` at `now_unix_seconds`.
///
/// Mirrors the Start Plan branch of [`load_account_credentials_at`]: an active
/// login with a profile/access token, Start Plan account material (including
/// the `zai_cn` → `bigmodel` login-provider mapping), and a valid shared WitCode
/// JWT (30 s skew, unparseable/expired tokens fail closed as `Ok(None)`).
pub(crate) fn load_start_plan_identity(
    store: &CredentialStore,
    family: &str,
    now_unix_seconds: i64,
) -> Result<Option<StartPlanIdentity>, AccountAuthError> {
    let session = SessionSnapshot::load(store, family)?;
    let Some(login_provider) = session.active_provider.clone() else {
        return Ok(None);
    };
    let Some(profile) = session.profile(&login_provider) else {
        return Ok(None);
    };
    if session.access_token(&login_provider).is_none() {
        return Ok(None);
    }
    let Some(material) = session
        .account_material(family, &login_provider, &profile)
        .or_else(|| {
            let mapped = start_plan_family_for_login_provider(&login_provider)?;
            (mapped == family).then(|| FamilyMaterial {
                account_identity: profile.id.clone(),
                access_token: String::new(),
            })
        })
    else {
        return Ok(None);
    };
    if material.account_identity.trim().is_empty() {
        return Ok(None);
    }
    let Some(jwt) = session.jwt.clone() else {
        return Ok(None);
    };
    if validate_jwt_at(&jwt, now_unix_seconds).is_err() {
        return Ok(None);
    }
    Ok(Some(StartPlanIdentity {
        account_identity: material.account_identity,
        login_provider_family: start_plan_family_for_login_provider(&login_provider)
            .map(str::to_string),
        login_provider,
    }))
}

/// Loads account credentials using the current clock.
pub fn load_account_credentials(
    store: &CredentialStore,
    access: &RuntimeAccountAccess,
) -> Result<OAuthAccountCredentials, AccountAuthError> {
    let now = now_unix_seconds()?;
    load_account_credentials_at(store, access, now)
}

/// Loads account credentials at an explicit clock value (tests / retries).
pub fn load_account_credentials_at(
    store: &CredentialStore,
    access: &RuntimeAccountAccess,
    now_unix_seconds: i64,
) -> Result<OAuthAccountCredentials, AccountAuthError> {
    let family = account_type_id(access.account_type);
    let session = SessionSnapshot::load(store, family)?;
    let login_provider =
        session
            .active_provider
            .clone()
            .ok_or_else(|| AccountAuthError::CredentialUnavailable {
                family: family.to_string(),
            })?;
    let profile = session.profile(&login_provider).ok_or_else(|| {
        AccountAuthError::CredentialUnavailable {
            family: family.to_string(),
        }
    })?;
    // The access token proves the active provider is still logged in even
    // when start-plan only consumes the shared JWT below.
    let _login_access_token = session.access_token(&login_provider).ok_or_else(|| {
        AccountAuthError::CredentialUnavailable {
            family: family.to_string(),
        }
    })?;

    match access.mode {
        ZhipuAccountMode::StartPlan => {
            let material = session
                .account_material(family, &login_provider, &profile)
                .or_else(|| {
                    // 国内账号（zai_cn）没有 BigModel 家族 token；start-plan
                    // 按登录 provider 归属到 bigmodel 家族（upstream
                    // `resolve_start_plan_family_from_oauth_provider`）。
                    let mapped = start_plan_family_for_login_provider(&login_provider)?;
                    (mapped == family).then(|| FamilyMaterial {
                        account_identity: profile.id.clone(),
                        access_token: String::new(),
                    })
                })
                .ok_or_else(|| AccountAuthError::CredentialUnavailable {
                    family: family.to_string(),
                })?;
            let jwt =
                session
                    .jwt
                    .clone()
                    .ok_or_else(|| AccountAuthError::CredentialUnavailable {
                        family: family.to_string(),
                    })?;
            validate_jwt_at(&jwt, now_unix_seconds).map_err(|reason| match reason {
                JwtValidationError::Expired => AccountAuthError::SessionExpired {
                    family: family.to_string(),
                },
                JwtValidationError::Invalid(reason) => AccountAuthError::InvalidSession {
                    family: family.to_string(),
                    reason,
                },
            })?;
            Ok(OAuthAccountCredentials {
                family: family.to_string(),
                plan_kind: "start-plan".to_string(),
                login_provider,
                witcode_user_id: profile.id,
                account_identity: material.account_identity,
                api_key: jwt.clone(),
                witcode_jwt_token: Some(jwt),
            })
        }
        mode => {
            let material = session
                .account_material(family, &login_provider, &profile)
                .ok_or_else(|| AccountAuthError::CredentialUnavailable {
                    family: family.to_string(),
                })?;
            if material.access_token.trim().is_empty() {
                return Err(AccountAuthError::CredentialUnavailable {
                    family: family.to_string(),
                });
            }
            Ok(OAuthAccountCredentials {
                family: family.to_string(),
                plan_kind: plan_kind_id(mode).to_string(),
                login_provider,
                witcode_user_id: profile.id,
                account_identity: material.account_identity,
                api_key: material.access_token,
                witcode_jwt_token: session.jwt.clone(),
            })
        }
    }
}

/// Computes the upstream request account scope for plans where the host can
/// derive it without account settings. `None` means the scope is unavailable
/// (start-plan has no scope upstream; team/off-peak/highspeed need the account
/// settings selection).
pub fn account_scope_for_credentials(credentials: &OAuthAccountCredentials) -> Option<String> {
    if credentials.plan_kind != "individual-coding-plan" {
        return None;
    }
    let jwt = credentials
        .witcode_jwt_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let payload = serde_json::to_string(&json!([
        credentials.family,
        credentials.plan_kind,
        Value::Null,
        jwt,
        credentials.account_identity,
        credentials.witcode_user_id,
    ]))
    .ok()?;
    let digest = Sha256::digest(payload.as_bytes());
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Validates `expectedAccountScope` for plans whose scope can be derived.
/// Team/off-peak/highspeed scopes require account settings that are not wired
/// into this host yet, so they fail closed rather than skipping the check.
pub fn validate_expected_account_scope(
    credentials: &OAuthAccountCredentials,
    expected_account_scope: &str,
) -> Result<(), AccountAuthError> {
    match account_scope_for_credentials(credentials) {
        Some(scope) if scope == expected_account_scope => Ok(()),
        Some(_) => Err(AccountAuthError::ScopeInvalidated),
        None => Err(AccountAuthError::ScopeValidationUnavailable),
    }
}

fn now_unix_seconds() -> Result<i64, AccountAuthError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|_| AccountAuthError::Storage {
            reason: "system clock is before the Unix epoch".to_string(),
        })
}

fn account_type_id(account_type: ZhipuAccountType) -> &'static str {
    match account_type {
        ZhipuAccountType::Zai => ZAI_PROVIDER_ID,
        ZhipuAccountType::Bigmodel => BIGMODEL_PROVIDER_ID,
    }
}

fn plan_kind_id(mode: ZhipuAccountMode) -> &'static str {
    match mode {
        ZhipuAccountMode::StartPlan => "start-plan",
        ZhipuAccountMode::IndividualCodingPlan => "individual-coding-plan",
        ZhipuAccountMode::TeamCodingPlan => "team-coding-plan",
        // `off-peak` / `highspeed` are access modes derived from an
        // individual/team coding plan upstream; credential material is the
        // same family access token.
        ZhipuAccountMode::Offpeak => "off-peak",
        ZhipuAccountMode::Highspeed => "highspeed",
    }
}

fn start_plan_family_for_login_provider(provider: &str) -> Option<&'static str> {
    match provider {
        ZAI_CN_PROVIDER_ID | BIGMODEL_PROVIDER_ID => Some("bigmodel"),
        ZAI_PROVIDER_ID => Some("zai"),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct UserProfile {
    id: String,
}

#[derive(Debug, Clone)]
struct FamilyMaterial {
    account_identity: String,
    access_token: String,
}

struct SessionSnapshot {
    values: BTreeMap<String, Option<String>>,
    active_provider: Option<String>,
    jwt: Option<String>,
    linked_bigmodel: Option<(String, String, String)>,
}

impl SessionSnapshot {
    fn load(store: &CredentialStore, family: &str) -> Result<Self, AccountAuthError> {
        let active_provider = store
            .load(ACTIVE_PROVIDER_KEY)
            .map_err(storage_error)?
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let mut keys = vec![
            WITCODE_JWT_TOKEN_KEY.to_string(),
            OAUTH_LINKED_BIGMODEL_KEY.to_string(),
            OAUTH_SESSION_REVISION_KEY.to_string(),
        ];
        keys.push(format!("oauth:{family}:access_token"));
        keys.push(format!("oauth:{family}:user_info"));
        if let Some(provider) = active_provider.as_deref() {
            for prefix in [provider, ZAI_CN_PROVIDER_ID] {
                keys.push(format!("oauth:{prefix}:access_token"));
                keys.push(format!("oauth:{prefix}:user_info"));
            }
        }
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let values = store.load_many(&key_refs).map_err(storage_error)?;
        let jwt = values
            .get(WITCODE_JWT_TOKEN_KEY)
            .and_then(Clone::clone)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let linked_bigmodel = values
            .get(OAUTH_LINKED_BIGMODEL_KEY)
            .and_then(Clone::clone)
            .and_then(|raw| parse_linked_bigmodel(&raw));
        Ok(Self {
            values,
            active_provider,
            jwt,
            linked_bigmodel,
        })
    }

    fn get(&self, key: &str) -> Option<&String> {
        self.values.get(key).and_then(Option::as_ref)
    }

    fn access_token(&self, provider: &str) -> Option<String> {
        self.get(&format!("oauth:{provider}:access_token"))
            .filter(|value| !value.is_empty())
            .cloned()
    }

    fn profile(&self, provider: &str) -> Option<UserProfile> {
        parse_profile(self.get(&format!("oauth:{provider}:user_info")), provider)
    }

    fn account_material(
        &self,
        family: &str,
        login_provider: &str,
        profile: &UserProfile,
    ) -> Option<FamilyMaterial> {
        let direct = login_provider == family;
        let linked = if family == BIGMODEL_PROVIDER_ID {
            self.linked_bigmodel_for(&profile.id)
        } else {
            None
        };
        if !direct && linked.is_none() {
            return None;
        }
        match linked {
            Some((customer_id, access_token)) => Some(FamilyMaterial {
                account_identity: customer_id,
                access_token,
            }),
            None => Some(FamilyMaterial {
                account_identity: profile.id.clone(),
                access_token: self.access_token(login_provider)?,
            }),
        }
    }

    fn linked_bigmodel_for(&self, profile_id: &str) -> Option<(String, String)> {
        let (user_id, customer_id, access_token) = self.linked_bigmodel.as_ref()?;
        if user_id != profile_id || customer_id.trim().is_empty() || access_token.trim().is_empty()
        {
            return None;
        }
        Some((customer_id.clone(), access_token.clone()))
    }
}

fn storage_error(error: witcode_storage::error::StorageError) -> AccountAuthError {
    AccountAuthError::Storage {
        reason: error.to_string(),
    }
}

fn parse_profile(raw: Option<&String>, provider: &str) -> Option<UserProfile> {
    let parsed: Value = serde_json::from_str(raw?).ok()?;
    let object = parsed.as_object()?;
    if let Some(id) = object.get("id").and_then(Value::as_str) {
        if object.get("username").and_then(Value::as_str).is_some()
            && object.get("displayName").and_then(Value::as_str).is_some()
        {
            return Some(UserProfile { id: id.to_string() });
        }
    }
    if matches!(provider, ZAI_PROVIDER_ID | ZAI_CN_PROVIDER_ID) {
        let id = object
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let email = object.get("email").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() && email.is_empty() && id == "unknown" {
            return None;
        }
        return Some(UserProfile { id: id.to_string() });
    }
    None
}

/// Parses the linked BigModel credential: `{userId, customerId, accessToken}`.
fn parse_linked_bigmodel(raw: &str) -> Option<(String, String, String)> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let object = parsed.as_object()?;
    let user_id = object.get("userId")?.as_str()?.to_string();
    let customer_id = object.get("customerId")?.as_str()?.to_string();
    let access_token = object.get("accessToken")?.as_str()?.to_string();
    if customer_id.trim().is_empty() || access_token.trim().is_empty() {
        return None;
    }
    Some((user_id, customer_id, access_token))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JwtValidationError {
    Expired,
    Invalid(String),
}

/// Local JWT lifetime check: parses `exp` only and performs NO signature
/// verification (same as upstream `resolveJwtExpiration`). The token is only
/// used for local expiry gating; the server remains the authority on validity
/// and rejects forged tokens.
fn validate_jwt_at(token: &str, now_unix_seconds: i64) -> Result<(), JwtValidationError> {
    let exp = jwt_expiry_seconds(token)?;
    if exp <= now_unix_seconds + JWT_EXPIRY_SKEW_SECONDS {
        return Err(JwtValidationError::Expired);
    }
    Ok(())
}

/// Extracts `exp` from the JWT payload (no signature verification; local
/// lifetime check only). Unparseable tokens are rejected (fail-closed) rather
/// than assumed valid.
fn jwt_expiry_seconds(token: &str) -> Result<i64, JwtValidationError> {
    let mut parts = token.split('.');
    let _header = parts
        .next()
        .ok_or_else(|| JwtValidationError::Invalid("missing JWT header".to_string()))?;
    let payload = parts
        .next()
        .ok_or_else(|| JwtValidationError::Invalid("missing JWT payload".to_string()))?;
    let _signature = parts
        .next()
        .ok_or_else(|| JwtValidationError::Invalid("missing JWT signature".to_string()))?;
    if parts.next().is_some() {
        return Err(JwtValidationError::Invalid(
            "unexpected JWT segments".to_string(),
        ));
    }
    let bytes = decode_base64url(payload)
        .ok_or_else(|| JwtValidationError::Invalid("invalid JWT payload encoding".to_string()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| JwtValidationError::Invalid("invalid JWT payload JSON".to_string()))?;
    let exp = value
        .get("exp")
        .and_then(|exp| {
            exp.as_i64()
                .or_else(|| exp.as_f64().map(|number| number as i64))
        })
        .ok_or_else(|| JwtValidationError::Invalid("missing JWT exp".to_string()))?;
    if exp <= 0 {
        return Err(JwtValidationError::Invalid("invalid JWT exp".to_string()));
    }
    Ok(exp)
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    if trimmed.len() % 4 == 1 || trimmed.contains('=') {
        return None;
    }
    let mut output = Vec::with_capacity(trimmed.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in trimmed.bytes() {
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1u32 << bits).wrapping_sub(1);
        }
    }
    Some(output)
}

/// Exposed for tests and hosts that validate JWT freshness independently.
pub fn jwt_expiry_for_test(token: &str) -> Option<i64> {
    jwt_expiry_seconds(token).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_base64url(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut output = String::new();
        let mut buffer: u32 = 0;
        let mut bits = 0u32;
        for byte in bytes {
            buffer = (buffer << 8) | u32::from(*byte);
            bits += 8;
            while bits >= 6 {
                bits -= 6;
                output.push(TABLE[((buffer >> bits) & 0x3f) as usize] as char);
            }
        }
        if bits > 0 {
            output.push(TABLE[((buffer << (6 - bits)) & 0x3f) as usize] as char);
        }
        output
    }

    fn jwt_with_exp(exp: i64) -> String {
        let header = encode_base64url(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = encode_base64url(format!(r#"{{"exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.signature")
    }

    #[test]
    fn base64url_roundtrip_and_jwt_expiry() {
        let payload = br#"{"exp":1700000100,"sub":"user"}"#;
        let encoded = encode_base64url(payload);
        assert_eq!(
            decode_base64url(&encoded).as_deref(),
            Some(payload.as_slice())
        );
        let token = jwt_with_exp(1_700_000_100);
        assert_eq!(jwt_expiry_seconds(&token), Ok(1_700_000_100));
    }

    #[test]
    fn jwt_validation_is_fail_closed() {
        assert_eq!(
            validate_jwt_at(&jwt_with_exp(100), 100),
            Err(JwtValidationError::Expired)
        );
        assert_eq!(
            validate_jwt_at(&jwt_with_exp(130), 100),
            Err(JwtValidationError::Expired),
            "30s skew"
        );
        assert_eq!(validate_jwt_at(&jwt_with_exp(131), 100), Ok(()));
        assert!(matches!(
            validate_jwt_at("not-a-jwt", 100),
            Err(JwtValidationError::Invalid(_))
        ));
        let header = encode_base64url(b"{}");
        let payload = encode_base64url(br#"{"sub":"user"}"#);
        let no_exp = format!("{header}.{payload}.sig");
        assert!(matches!(
            validate_jwt_at(&no_exp, 100),
            Err(JwtValidationError::Invalid(_))
        ));
    }

    #[test]
    fn scope_matches_upstream_individual_shape() {
        let credentials = OAuthAccountCredentials {
            family: "zai".to_string(),
            plan_kind: "individual-coding-plan".to_string(),
            login_provider: "zai".to_string(),
            witcode_user_id: "user-1".to_string(),
            account_identity: "user-1".to_string(),
            api_key: "token".to_string(),
            witcode_jwt_token: Some("jwt".to_string()),
        };
        let scope = account_scope_for_credentials(&credentials).expect("scope");
        assert_eq!(scope.len(), 64);
        let digest = Sha256::digest(
            json!([
                "zai",
                "individual-coding-plan",
                null,
                "jwt",
                "user-1",
                "user-1"
            ])
            .to_string()
            .as_bytes(),
        );
        let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(scope, expected);
        assert_eq!(
            validate_expected_account_scope(&credentials, &scope),
            Ok(())
        );
        assert_eq!(
            validate_expected_account_scope(&credentials, &"0".repeat(64)),
            Err(AccountAuthError::ScopeInvalidated)
        );
        let team = OAuthAccountCredentials {
            plan_kind: "team-coding-plan".to_string(),
            ..credentials
        };
        assert_eq!(
            validate_expected_account_scope(&team, &"0".repeat(64)),
            Err(AccountAuthError::ScopeValidationUnavailable)
        );
    }
}
