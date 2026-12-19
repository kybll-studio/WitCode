//! OAuth account credential loading from the encrypted credential store.

mod support;

use serde_json::json;
use support::{test_credential_store, test_paths, TempDir};
use witcode_provider::{RuntimeAccountAccess, ZhipuAccountMode, ZhipuAccountType};
use witcode_provider_services::{
    account_scope_for_credentials, load_account_credentials, load_account_credentials_at,
    validate_expected_account_scope, AccountAuthError,
};
use witcode_storage::credentials::CredentialStore;

const ACTIVE_PROVIDER: &str = "oauth:active_provider";
const JWT_KEY: &str = "witcodejwt";
const LINKED_BIGMODEL: &str = "oauth:linked_bigmodel";

fn encode_base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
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

fn store_with_session(dir: &TempDir, provider: &str, access_token: &str) -> CredentialStore {
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    store
        .save(ACTIVE_PROVIDER, provider)
        .expect("save active provider");
    store
        .save(&format!("oauth:{provider}:access_token"), access_token)
        .expect("save access token");
    store
        .save(
            &format!("oauth:{provider}:user_info"),
            &json!({"id": "user-1", "username": "tester", "displayName": "Tester"}).to_string(),
        )
        .expect("save profile");
    store
}

fn access(account_type: ZhipuAccountType, mode: ZhipuAccountMode) -> RuntimeAccountAccess {
    RuntimeAccountAccess::new(account_type, mode, true)
}

#[test]
fn individual_plan_reads_family_access_token() {
    let dir = TempDir::new("account-auth-individual");
    let store = store_with_session(&dir, "zai", "zai-access-token");
    store
        .save(JWT_KEY, &jwt_with_exp(4_102_444_800))
        .expect("save jwt");

    let credentials = load_account_credentials(
        &store,
        &access(
            ZhipuAccountType::Zai,
            ZhipuAccountMode::IndividualCodingPlan,
        ),
    )
    .expect("credentials");
    assert_eq!(credentials.family, "zai");
    assert_eq!(credentials.plan_kind, "individual-coding-plan");
    assert_eq!(credentials.login_provider, "zai");
    assert_eq!(credentials.witcode_user_id, "user-1");
    assert_eq!(credentials.api_key, "zai-access-token");
    let scope = account_scope_for_credentials(&credentials).expect("scope");
    assert_eq!(scope.len(), 64);
    validate_expected_account_scope(&credentials, &scope).expect("scope matches");
    assert_eq!(
        validate_expected_account_scope(&credentials, &"0".repeat(64)),
        Err(AccountAuthError::ScopeInvalidated)
    );
}

#[test]
fn start_plan_uses_shared_jwt_and_maps_zai_cn_to_bigmodel() {
    let dir = TempDir::new("account-auth-start-plan");
    let store = store_with_session(&dir, "zai_cn", "cn-access-token");
    let jwt = jwt_with_exp(4_102_444_800);
    store.save(JWT_KEY, &jwt).expect("save jwt");

    let credentials = load_account_credentials(
        &store,
        &access(ZhipuAccountType::Bigmodel, ZhipuAccountMode::StartPlan),
    )
    .expect("start-plan credentials");
    assert_eq!(credentials.family, "bigmodel");
    assert_eq!(credentials.plan_kind, "start-plan");
    assert_eq!(credentials.api_key, jwt);
    assert!(credentials.witcode_jwt_token.is_some());
    assert!(account_scope_for_credentials(&credentials).is_none());
}

#[test]
fn start_plan_with_expired_jwt_is_rejected() {
    let dir = TempDir::new("account-auth-expired");
    let store = store_with_session(&dir, "zai", "zai-access-token");
    store.save(JWT_KEY, &jwt_with_exp(1_000)).expect("save jwt");

    let error = load_account_credentials_at(
        &store,
        &access(ZhipuAccountType::Zai, ZhipuAccountMode::StartPlan),
        2_000,
    )
    .expect_err("expired jwt must fail closed");
    assert_eq!(
        error,
        AccountAuthError::SessionExpired {
            family: "zai".to_string()
        }
    );
    assert!(error.message("account:zai-start-plan").contains("expired"));
}

#[test]
fn linked_bigmodel_token_is_preferred_for_bigmodel_family() {
    let dir = TempDir::new("account-auth-linked");
    let store = store_with_session(&dir, "zai", "zai-access-token");
    store
        .save(
            LINKED_BIGMODEL,
            &json!({
                "userId": "user-1",
                "customerId": "customer-9",
                "accessToken": "linked-bigmodel-token"
            })
            .to_string(),
        )
        .expect("save linked bigmodel");

    let credentials = load_account_credentials(
        &store,
        &access(
            ZhipuAccountType::Bigmodel,
            ZhipuAccountMode::IndividualCodingPlan,
        ),
    )
    .expect("linked credentials");
    assert_eq!(credentials.family, "bigmodel");
    assert_eq!(credentials.account_identity, "customer-9");
    assert_eq!(credentials.api_key, "linked-bigmodel-token");
}

#[test]
fn missing_login_state_fails_closed() {
    let dir = TempDir::new("account-auth-missing");
    let store = test_credential_store(&test_paths(dir.path()));
    let error = load_account_credentials(
        &store,
        &access(
            ZhipuAccountType::Zai,
            ZhipuAccountMode::IndividualCodingPlan,
        ),
    )
    .expect_err("missing credentials must fail closed");
    assert_eq!(
        error,
        AccountAuthError::CredentialUnavailable {
            family: "zai".to_string()
        }
    );
    assert_eq!(
        error.message("account:zai-individual-coding-plan"),
        "Account request credential is unavailable: account:zai-individual-coding-plan"
    );
}

#[test]
fn missing_family_access_token_fails_closed() {
    let dir = TempDir::new("account-auth-empty-token");
    let paths = test_paths(dir.path());
    let store = test_credential_store(&paths);
    store.save(ACTIVE_PROVIDER, "zai").expect("active provider");
    store
        .save(
            "oauth:zai:user_info",
            &json!({"id": "user-1", "username": "tester", "displayName": "Tester"}).to_string(),
        )
        .expect("profile");
    // No `oauth:zai:access_token` entry.

    let error = load_account_credentials(
        &store,
        &access(
            ZhipuAccountType::Zai,
            ZhipuAccountMode::IndividualCodingPlan,
        ),
    )
    .expect_err("missing family token must fail closed");
    assert!(matches!(
        error,
        AccountAuthError::CredentialUnavailable { .. }
    ));
}
