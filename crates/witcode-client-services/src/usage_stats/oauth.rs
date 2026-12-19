//! OAuth credential material loading and account-access resolution for
//! usage-stats. Mirrors upstream `oauthCredentialRepo.ts`,
//! `accountProviderConnectionResolver.ts` and `accountProviderRequestAuthService.ts`.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value as Json;

use crate::credentials::CredentialAccess;
use crate::error::{ServiceError, ServiceResult};
use crate::settings::SettingsSnapshot;
use serde_json::json;

const ACTIVE_PROVIDER_KEY: &str = "oauth:active_provider";
const SESSION_REVISION_KEY: &str = "oauth:session_revision";
const WITCODE_JWT_TOKEN_KEY: &str = "witcodejwt";
const OAUTH_LINKED_BIGMODEL_KEY: &str = "oauth:linked_bigmodel";
const ZAI_PROVIDER_ID: &str = "zai";
const ZAI_CN_PROVIDER_ID: &str = "zai_cn";
const BIGMODEL_PROVIDER_ID: &str = "bigmodel";

pub const ZAI_INDIVIDUAL_PROVIDER_ID: &str = "account:zai-individual-coding-plan";
pub const ZAI_TEAM_PROVIDER_ID: &str = "account:zai-team-coding-plan";
pub const ZAI_START_PROVIDER_ID: &str = "account:zai-start-plan";
pub const BIGMODEL_INDIVIDUAL_PROVIDER_ID: &str = "account:bigmodel-individual-coding-plan";
pub const BIGMODEL_TEAM_PROVIDER_ID: &str = "account:bigmodel-team-coding-plan";
pub const BIGMODEL_START_PROVIDER_ID: &str = "account:bigmodel-start-plan";

pub fn is_zai_coding_plan_provider_id(id: &str) -> bool {
    matches!(
        id,
        ZAI_INDIVIDUAL_PROVIDER_ID | ZAI_TEAM_PROVIDER_ID | ZAI_START_PROVIDER_ID
    )
}

pub fn is_start_plan_provider_id(id: &str) -> bool {
    matches!(id, ZAI_START_PROVIDER_ID | BIGMODEL_START_PROVIDER_ID)
}

pub fn is_individual_coding_plan_provider_id(id: &str) -> bool {
    matches!(
        id,
        ZAI_INDIVIDUAL_PROVIDER_ID | BIGMODEL_INDIVIDUAL_PROVIDER_ID
    )
}

pub fn is_coding_plan_provider_id(id: &str) -> bool {
    matches!(
        id,
        ZAI_INDIVIDUAL_PROVIDER_ID
            | ZAI_TEAM_PROVIDER_ID
            | ZAI_START_PROVIDER_ID
            | BIGMODEL_INDIVIDUAL_PROVIDER_ID
            | BIGMODEL_TEAM_PROVIDER_ID
            | BIGMODEL_START_PROVIDER_ID
    )
}

pub fn provider_family_for_id(id: &str) -> Option<&'static str> {
    match id {
        ZAI_INDIVIDUAL_PROVIDER_ID | ZAI_TEAM_PROVIDER_ID | ZAI_START_PROVIDER_ID => Some("zai"),
        BIGMODEL_INDIVIDUAL_PROVIDER_ID
        | BIGMODEL_TEAM_PROVIDER_ID
        | BIGMODEL_START_PROVIDER_ID => Some("bigmodel"),
        _ => None,
    }
}

pub fn provider_label(provider_id: &str) -> &'static str {
    if matches!(
        provider_id,
        ZAI_INDIVIDUAL_PROVIDER_ID | ZAI_START_PROVIDER_ID
    ) {
        "Z.ai - Coding Plan"
    } else {
        "BigModel - Coding Plan"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAccountAccess {
    pub account_type: String,
    pub mode: String,
    pub entitled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAccountAccess {
    pub family: String,
    pub plan_kind: String,
    pub product_id: Option<String>,
    pub organization_id: Option<String>,
    pub project_id: Option<String>,
}

impl ResolvedAccountAccess {
    pub fn is_team(&self) -> bool {
        self.plan_kind == "team-coding-plan"
    }

    pub fn scope_json(&self) -> Json {
        let team = if self.is_team() {
            json!([
                self.organization_id.clone().unwrap_or_default(),
                self.project_id.clone().unwrap_or_default(),
                self.product_id.clone().unwrap_or_default()
            ])
        } else {
            Json::Null
        };
        json!([self.family, self.plan_kind, team])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountAccess {
    Provider(ProviderAccountAccess),
    Resolved(ResolvedAccountAccess),
}

impl AccountAccess {
    pub fn is_provider(&self) -> bool {
        matches!(self, Self::Provider(_))
    }
}

fn non_empty_string(value: Option<&Json>) -> Option<String> {
    value
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

pub fn parse_account_access(value: &Json) -> ServiceResult<AccountAccess> {
    let Some(object) = value.as_object() else {
        return Err(ServiceError::new("Invalid accountAccess"));
    };
    if object.contains_key("planKind") {
        if object.get("type").and_then(Json::as_str) != Some("zhipu-account") {
            return Err(ServiceError::new("Invalid accountAccess.type"));
        }
        let family = match object.get("family").and_then(Json::as_str) {
            Some("zai") => "zai".to_owned(),
            Some("bigmodel") => "bigmodel".to_owned(),
            _ => return Err(ServiceError::new("Invalid accountAccess.family")),
        };
        let plan_kind = match object.get("planKind").and_then(Json::as_str) {
            Some("start-plan") => "start-plan".to_owned(),
            Some("individual-coding-plan") => "individual-coding-plan".to_owned(),
            Some("team-coding-plan") => "team-coding-plan".to_owned(),
            _ => return Err(ServiceError::new("Invalid accountAccess.planKind")),
        };
        if plan_kind == "team-coding-plan" {
            let product_id = non_empty_string(object.get("productId"))
                .ok_or_else(|| ServiceError::new("Invalid accountAccess.productId"))?;
            let organization_id = non_empty_string(object.get("organizationId"))
                .ok_or_else(|| ServiceError::new("Invalid accountAccess.organizationId"))?;
            let project_id = non_empty_string(object.get("projectId"))
                .ok_or_else(|| ServiceError::new("Invalid accountAccess.projectId"))?;
            return Ok(AccountAccess::Resolved(ResolvedAccountAccess {
                family,
                plan_kind,
                product_id: Some(product_id),
                organization_id: Some(organization_id),
                project_id: Some(project_id),
            }));
        }
        return Ok(AccountAccess::Resolved(ResolvedAccountAccess {
            family,
            plan_kind,
            product_id: None,
            organization_id: None,
            project_id: None,
        }));
    }
    if object.get("type").and_then(Json::as_str) != Some("zhipu-account") {
        return Err(ServiceError::new("Invalid accountAccess.type"));
    }
    let account_type = match object.get("accountType").and_then(Json::as_str) {
        Some("zai") => "zai".to_owned(),
        Some("bigmodel") => "bigmodel".to_owned(),
        _ => return Err(ServiceError::new("Invalid accountAccess.accountType")),
    };
    let mode = match object.get("mode").and_then(Json::as_str) {
        Some(
            value @ ("start-plan"
            | "individual-coding-plan"
            | "team-coding-plan"
            | "off-peak"
            | "highspeed"),
        ) => value.to_owned(),
        _ => return Err(ServiceError::new("Invalid accountAccess.mode")),
    };
    let entitled = object.get("entitled").and_then(Json::as_bool);
    Ok(AccountAccess::Provider(ProviderAccountAccess {
        account_type,
        mode,
        entitled,
    }))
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

#[derive(Debug, Clone)]
struct UserProfile {
    id: String,
    #[allow(dead_code)]
    username: String,
    #[allow(dead_code)]
    display_name: String,
}

fn parse_profile(raw: Option<&String>, provider: Option<&str>) -> Option<UserProfile> {
    let raw = raw?;
    let parsed: Json = serde_json::from_str(raw).ok()?;
    let object = parsed.as_object()?;
    if let (Some(id), Some(username), Some(display_name)) = (
        object.get("id").and_then(Json::as_str),
        object.get("username").and_then(Json::as_str),
        object.get("displayName").and_then(Json::as_str),
    ) {
        return Some(UserProfile {
            id: id.to_owned(),
            username: username.to_owned(),
            display_name: display_name.to_owned(),
        });
    }
    if matches!(provider, Some(ZAI_PROVIDER_ID | ZAI_CN_PROVIDER_ID)) {
        let id = object
            .get("user_id")
            .and_then(Json::as_str)
            .unwrap_or("unknown");
        let name = object
            .get("name")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("");
        let email = object.get("email").and_then(Json::as_str).unwrap_or("");
        let username = if !name.is_empty() {
            name.to_owned()
        } else if !email.is_empty() {
            email.to_owned()
        } else {
            id.to_owned()
        };
        if name.is_empty() && email.is_empty() && id == "unknown" {
            return None;
        }
        return Some(UserProfile {
            id: id.to_owned(),
            username: username.clone(),
            display_name: username,
        });
    }
    None
}

pub fn resolve_start_plan_family_from_oauth_provider(provider: &str) -> Option<&'static str> {
    match provider {
        ZAI_CN_PROVIDER_ID => Some("bigmodel"),
        ZAI_PROVIDER_ID => Some("zai"),
        BIGMODEL_PROVIDER_ID => Some("bigmodel"),
        _ => None,
    }
}

struct SessionSnapshot {
    values: BTreeMap<String, Option<String>>,
}

impl SessionSnapshot {
    fn get(&self, key: &str) -> Option<&String> {
        self.values.get(key).and_then(|value| value.as_ref())
    }

    fn active_provider(&self) -> Option<&str> {
        self.get(ACTIVE_PROVIDER_KEY)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    fn profile(&self, provider: &str) -> Option<UserProfile> {
        let key = format!("oauth:{provider}:user_info");
        let raw = self.get(&key);
        parse_profile(raw, Some(provider))
    }

    fn access_token(&self, provider: &str) -> Option<String> {
        let key = format!("oauth:{provider}:access_token");
        self.get(&key).filter(|value| !value.is_empty()).cloned()
    }

    fn witcode_jwt(&self) -> Option<String> {
        self.get(WITCODE_JWT_TOKEN_KEY).cloned()
    }

    fn linked_bigmodel(&self, profile_id: &str) -> Option<(String, String)> {
        let raw = self.get(OAUTH_LINKED_BIGMODEL_KEY)?;
        let parsed: Json = serde_json::from_str(raw).ok()?;
        let object = parsed.as_object()?;
        let user_id = object.get("userId")?.as_str()?;
        if user_id != profile_id {
            return None;
        }
        let customer_id = object.get("customerId")?.as_str()?;
        if customer_id.trim().is_empty() {
            return None;
        }
        let access_token = object.get("accessToken")?.as_str()?;
        if access_token.trim().is_empty() {
            return None;
        }
        Some((customer_id.to_owned(), access_token.to_owned()))
    }

    fn material_from_snapshot(&self, family: &str) -> Option<OAuthAccountMaterial> {
        let login_provider = self.active_provider()?.to_owned();
        let profile = self.profile(&login_provider)?;
        let access_token = self.access_token(&login_provider)?;
        let direct = login_provider == family;
        let linked = if family == "bigmodel" {
            self.linked_bigmodel(&profile.id)
        } else {
            None
        };
        if !direct && linked.is_none() {
            return None;
        }
        let (account_identity, token) = match linked {
            Some((customer_id, token)) => (customer_id, token),
            None => (profile.id.clone(), access_token),
        };
        Some(OAuthAccountMaterial {
            family: family.to_owned(),
            login_provider,
            witcode_user_id: profile.id,
            session_revision: self.get(SESSION_REVISION_KEY).cloned(),
            account_identity,
            access_token: token,
            witcode_jwt_token: self.witcode_jwt(),
        })
    }

    fn start_plan_material_from_snapshot(&self, family: &str) -> Option<OAuthStartPlanMaterial> {
        if let Some(account) = self.material_from_snapshot(family) {
            return Some(OAuthStartPlanMaterial {
                family: account.family,
                login_provider: account.login_provider,
                witcode_user_id: account.witcode_user_id,
                session_revision: account.session_revision,
                account_identity: account.account_identity,
                witcode_jwt_token: account.witcode_jwt_token,
            });
        }
        let login_provider = self.active_provider()?.to_owned();
        if resolve_start_plan_family_from_oauth_provider(&login_provider) != Some(family) {
            return None;
        }
        let profile = self.profile(&login_provider)?;
        let _tokens = self.access_token(&login_provider)?;
        Some(OAuthStartPlanMaterial {
            family: family.to_owned(),
            login_provider,
            witcode_user_id: profile.id.clone(),
            session_revision: self.get(SESSION_REVISION_KEY).cloned(),
            account_identity: profile.id,
            witcode_jwt_token: self.witcode_jwt(),
        })
    }
}

pub struct OAuthCredentialRepo {
    credentials: Arc<dyn CredentialAccess>,
}

impl OAuthCredentialRepo {
    pub fn new(credentials: Arc<dyn CredentialAccess>) -> Self {
        Self { credentials }
    }

    fn load_snapshot(&self) -> ServiceResult<SessionSnapshot> {
        let mut values = BTreeMap::new();
        let active = self.credentials.load(ACTIVE_PROVIDER_KEY)?;
        values.insert(ACTIVE_PROVIDER_KEY.to_owned(), active.clone());
        values.insert(
            WITCODE_JWT_TOKEN_KEY.to_owned(),
            self.credentials.load(WITCODE_JWT_TOKEN_KEY)?,
        );
        values.insert(
            SESSION_REVISION_KEY.to_owned(),
            self.credentials.load(SESSION_REVISION_KEY)?,
        );
        values.insert(
            OAUTH_LINKED_BIGMODEL_KEY.to_owned(),
            self.credentials.load(OAUTH_LINKED_BIGMODEL_KEY)?,
        );
        if let Some(provider) = active.filter(|value| !value.is_empty()) {
            for key in [
                format!("oauth:{provider}:access_token"),
                format!("oauth:{provider}:refresh_token"),
                format!("oauth:{provider}:user_info"),
            ] {
                let value = self.credentials.load(&key)?;
                values.insert(key, value);
            }
        }
        Ok(SessionSnapshot { values })
    }

    pub fn load_account_material(
        &self,
        family: &str,
    ) -> ServiceResult<Option<OAuthAccountMaterial>> {
        let snapshot = self.load_snapshot()?;
        Ok(snapshot.material_from_snapshot(family))
    }

    pub fn load_start_plan_material(
        &self,
        family: &str,
    ) -> ServiceResult<Option<OAuthStartPlanMaterial>> {
        let snapshot = self.load_snapshot()?;
        Ok(snapshot.start_plan_material_from_snapshot(family))
    }

    pub fn load_account_identity(&self, family: &str) -> ServiceResult<Option<String>> {
        Ok(self
            .load_account_material(family)?
            .map(|material| material.account_identity)
            .map(|identity| identity.trim().to_owned())
            .filter(|identity| !identity.is_empty()))
    }
}

pub fn resolve_current_account_access(
    access: &ProviderAccountAccess,
    settings: &SettingsSnapshot,
    repo: &OAuthCredentialRepo,
) -> ServiceResult<Option<ResolvedAccountAccess>> {
    let family = access.account_type.as_str();
    if access.mode == "start-plan" {
        let material = repo.load_start_plan_material(family)?;
        let Some(material) = material else {
            return Ok(None);
        };
        if material.account_identity.trim().is_empty() {
            return Ok(None);
        }
        let domain = settings.provider_family_domain.clone().or_else(|| {
            resolve_start_plan_family_from_oauth_provider(&material.login_provider)
                .map(ToOwned::to_owned)
        });
        if domain.as_deref() != Some(family) {
            return Ok(None);
        }
        return Ok(Some(ResolvedAccountAccess {
            family: family.to_owned(),
            plan_kind: "start-plan".to_owned(),
            product_id: None,
            organization_id: None,
            project_id: None,
        }));
    }
    if settings.provider_family_domain.as_deref() != Some(family) {
        return Ok(None);
    }
    let Some(selection) = settings.selection(family) else {
        return Ok(None);
    };
    let derived = access.mode == "off-peak" || access.mode == "highspeed";
    if derived {
        if selection.kind != "individual-coding-plan" && selection.kind != "team-coding-plan" {
            return Ok(None);
        }
    } else if selection.kind != access.mode {
        return Ok(None);
    }
    if repo.load_account_identity(family)?.is_none() {
        return Ok(None);
    }
    if selection.kind == "team-coding-plan" {
        let (Some(product_id), Some(organization_id), Some(project_id)) = (
            selection.product_id.clone(),
            selection.organization_id.clone(),
            selection.project_id.clone(),
        ) else {
            return Ok(None);
        };
        return Ok(Some(ResolvedAccountAccess {
            family: family.to_owned(),
            plan_kind: "team-coding-plan".to_owned(),
            product_id: Some(product_id),
            organization_id: Some(organization_id),
            project_id: Some(project_id),
        }));
    }
    Ok(Some(ResolvedAccountAccess {
        family: family.to_owned(),
        plan_kind: selection.kind.clone(),
        product_id: None,
        organization_id: None,
        project_id: None,
    }))
}

pub fn resolve_request_account_access(
    access: Option<&AccountAccess>,
    settings: &SettingsSnapshot,
    repo: &OAuthCredentialRepo,
) -> ServiceResult<Option<ResolvedAccountAccess>> {
    match access {
        None => Ok(None),
        Some(AccountAccess::Resolved(resolved)) => Ok(Some(resolved.clone())),
        Some(AccountAccess::Provider(provider)) => {
            resolve_current_account_access(provider, settings, repo)
        }
    }
}

pub fn assert_unchanged_request_access(
    requested: Option<&AccountAccess>,
    expected: &ResolvedAccountAccess,
    settings: &SettingsSnapshot,
    repo: &OAuthCredentialRepo,
) -> ServiceResult<()> {
    let Some(AccountAccess::Provider(_)) = requested else {
        return Ok(());
    };
    let current = resolve_request_account_access(requested, settings, repo)?;
    let current_scope = current.as_ref().map(ResolvedAccountAccess::scope_json);
    if current_scope.as_ref() != Some(&expected.scope_json()) {
        return Err(ServiceError::new("coding_plan_account_changed"));
    }
    Ok(())
}

pub fn is_same_account_material(
    left: Option<&OAuthAccountMaterial>,
    right: Option<&OAuthAccountMaterial>,
) -> bool {
    left == right
}
