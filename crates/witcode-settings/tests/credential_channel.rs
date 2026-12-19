mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};
use support::*;
use tempfile::tempdir;
use witcode_rpc::Value;
use witcode_settings::channels::{register_all, LocalServiceSet, RegisterOptions};
use witcode_settings::credential::{
    CredentialMutationEvent, CredentialMutationOperation, CredentialService,
    CredentialServiceOptions, InspectStoreResult, RecoverStoreResult,
};
use witcode_settings::onboarding::{
    no_existing_local_task, static_user_id, OnboardingRecordService, OnboardingRecordServiceOptions,
};
use witcode_settings::{
    BroadcastService, SettingService, SettingServiceOptions, SystemService, SystemServiceOptions,
};
use witcode_storage::credentials::{CredentialEnv, InMemorySecretStore, KeyCache, SystemKeyring};
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

const PLAINTEXT: &str = "sk-test-plaintext-凭据-9f3a7c";

fn keyring_env() -> (Arc<InMemorySecretStore>, Arc<SystemKeyring>, CredentialEnv) {
    let store = Arc::new(InMemorySecretStore::new());
    let keyring = Arc::new(SystemKeyring::with_store(store.clone()));
    (store, keyring, CredentialEnv::empty())
}

fn build_service(
    paths: &WitcodePaths,
    local_desktop_recovery: bool,
    events: Arc<Mutex<Vec<CredentialMutationEvent>>>,
) -> (Arc<CredentialService>, Arc<InMemorySecretStore>) {
    build_service_with_store(paths, local_desktop_recovery, events, None)
}

fn build_service_with_store(
    paths: &WitcodePaths,
    local_desktop_recovery: bool,
    events: Arc<Mutex<Vec<CredentialMutationEvent>>>,
    shared_store: Option<Arc<InMemorySecretStore>>,
) -> (Arc<CredentialService>, Arc<InMemorySecretStore>) {
    let (fresh_store, _, env) = keyring_env();
    let store = shared_store.unwrap_or(fresh_store);
    let keyring = Arc::new(SystemKeyring::with_store(store.clone()));
    let credentials_file = paths.credentials_file().unwrap();
    let listener = Arc::new(move |event: CredentialMutationEvent| {
        events.lock().unwrap().push(event);
    });
    let options = CredentialServiceOptions::new(credentials_file)
        .with_env(env)
        .with_keyring(keyring)
        .with_cache(Arc::new(KeyCache::new()))
        .with_local_desktop_recovery(local_desktop_recovery)
        .with_on_did_mutate(listener);
    (Arc::new(CredentialService::new(options)), store)
}

#[tokio::test]
async fn credential_save_encrypts_on_disk_loads_and_deletes_without_plaintext() {
    let dir = tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let credentials_file = paths.credentials_file().unwrap();
    let events: Arc<Mutex<Vec<CredentialMutationEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let (service, keyring_store) = build_service(&paths, false, Arc::clone(&events));

    let harness = Harness::new(Duration::from_millis(100)).await;
    register_all(
        &harness.server,
        &LocalServiceSet::new(
            Arc::new(SettingService::new(SettingServiceOptions::new(
                paths.clone(),
            ))),
            Arc::clone(&service),
            Arc::new(SystemService::new(SystemServiceOptions::default())),
            Arc::new(OnboardingRecordService::new(
                OnboardingRecordServiceOptions::new(
                    paths.onboarding_record_file(),
                    static_user_id(None),
                    no_existing_local_task(),
                ),
            )),
            Arc::new(BroadcastService::new(Default::default())),
        ),
        RegisterOptions::default(),
    );
    let channel = harness.client.get_channel("credential");

    // Missing key -> null.
    let value = channel
        .call("load", args(vec![json!("provider:zai:apiKey")]))
        .await
        .unwrap();
    assert!(matches!(value, Value::Null));

    // Save encrypts to disk; plaintext never appears in the file or keyring store.
    let saved = channel
        .call(
            "save",
            args(vec![json!("provider:zai:apiKey"), json!(PLAINTEXT)]),
        )
        .await
        .unwrap();
    assert!(matches!(saved, Value::Undefined));
    assert!(credentials_file.exists());
    let raw_text = std::fs::read_to_string(&credentials_file).unwrap();
    assert!(
        !raw_text.contains(PLAINTEXT),
        "plaintext must not be written to disk"
    );
    assert!(!raw_text.contains("plaintext"));
    let raw: serde_json::Value = serde_json::from_str(&raw_text).unwrap();
    let stored = raw["provider:zai:apiKey"].as_str().unwrap();
    assert!(
        stored.starts_with("enc:v2:"),
        "encrypted format prefix: {stored}"
    );
    assert!(!keyring_store.snapshot_keys().is_empty());

    // Load returns the plaintext over RPC.
    let loaded = channel
        .call("load", args(vec![json!("provider:zai:apiKey")]))
        .await
        .unwrap();
    assert_eq!(loaded, Value::String(PLAINTEXT.to_string()));

    // A fresh service instance (new key cache) decrypts from the shared keyring-backed key.
    let (fresh_service, _) = build_service_with_store(
        &paths,
        false,
        Arc::new(Mutex::new(Vec::new())),
        Some(Arc::clone(&keyring_store)),
    );
    assert_eq!(
        fresh_service.load("provider:zai:apiKey").unwrap(),
        Some(PLAINTEXT.to_string())
    );

    // Host-private key is rejected on the RPC surface but usable internally.
    for command in ["load", "save", "delete"] {
        let call_args = match command {
            "save" => args(vec![json!("oauth:linked_bigmodel"), json!("x")]),
            _ => args(vec![json!("oauth:linked_bigmodel")]),
        };
        let error = channel.call(command, call_args).await.unwrap_err();
        assert_eq!(
            error.message(),
            "Host private credential",
            "command {command}"
        );
    }
    service
        .save("oauth:linked_bigmodel", "host-only-value")
        .unwrap();
    assert_eq!(
        service.load("oauth:linked_bigmodel").unwrap(),
        Some("host-only-value".to_string())
    );

    // Delete removes the key and emits delete mutation.
    channel
        .call("delete", args(vec![json!("provider:zai:apiKey")]))
        .await
        .unwrap();
    let loaded = channel
        .call("load", args(vec![json!("provider:zai:apiKey")]))
        .await
        .unwrap();
    assert!(matches!(loaded, Value::Null));

    let recorded = events.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            CredentialMutationEvent {
                operation: CredentialMutationOperation::Save,
                keys: vec!["provider:zai:apiKey".to_string()],
            },
            CredentialMutationEvent {
                operation: CredentialMutationOperation::Save,
                keys: vec!["oauth:linked_bigmodel".to_string()],
            },
            CredentialMutationEvent {
                operation: CredentialMutationOperation::Delete,
                keys: vec!["provider:zai:apiKey".to_string()],
            },
        ]
    );

    // Missing/invalid args are structured errors.
    let error = channel
        .call("save", args(vec![json!("k")]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Missing argument: value");
    let error = channel
        .call("load", args(vec![json!("   ")]))
        .await
        .unwrap_err();
    assert!(error.message().contains("credential key"));
    let error = channel.call("unknown", args(vec![])).await.unwrap_err();
    assert_eq!(error.message(), "Method not found: unknown");

    // RPC recovery is fail-closed by default (feature_disabled).
    for command in ["inspectStore", "recoverStore"] {
        let call_args = if command == "recoverStore" {
            args(vec![json!("a".repeat(64))])
        } else {
            args(vec![])
        };
        let error = channel.call(command, call_args).await.unwrap_err();
        assert_eq!(
            rpc_kind(&error).as_deref(),
            Some("feature_disabled"),
            "command {command}"
        );
        assert_eq!(
            error.message(),
            "Credential store recovery is only available from local Desktop"
        );
    }
}

#[tokio::test]
async fn inspect_and_recover_follow_upstream_contract() {
    let dir = tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let credentials_file = paths.credentials_file().unwrap();
    let events: Arc<Mutex<Vec<CredentialMutationEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let (service, _) = build_service(&paths, true, Arc::clone(&events));
    let harness = Harness::new(Duration::from_millis(100)).await;
    witcode_settings::channels::register_credential_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("credential");

    // Missing file is healthy and inspect does not create anything.
    let inspected = to_json(&channel.call("inspectStore", args(vec![])).await.unwrap());
    assert_eq!(inspected, json!({ "status": "healthy" }));
    assert!(!credentials_file.exists());

    // Invalid fingerprint format is rejected before touching the file.
    let error = channel
        .call("recoverStore", args(vec![json!("not-a-fingerprint")]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Invalid credential recovery fingerprint");
    let error = channel
        .call("recoverStore", args(vec![json!("A".repeat(64))]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Invalid credential recovery fingerprint");

    // Write a valid encrypted credential, then inspect -> healthy.
    service.save("k1", PLAINTEXT).unwrap();
    let inspected = to_json(&channel.call("inspectStore", args(vec![])).await.unwrap());
    assert_eq!(inspected, json!({ "status": "healthy" }));
    let loaded = service.load("k1").unwrap();
    assert_eq!(loaded.as_deref(), Some(PLAINTEXT));

    // Corrupt the file (invalid JSON) -> corrupt with sha256 fingerprint, no backup created.
    let corrupt_bytes = b"{ definitely not json".to_vec();
    std::fs::write(&credentials_file, &corrupt_bytes).unwrap();
    let expected_fp = witcode_storage::hex::encode(&Sha256::digest(&corrupt_bytes));
    let inspected = to_json(&channel.call("inspectStore", args(vec![])).await.unwrap());
    assert_eq!(
        inspected,
        json!({ "status": "corrupt", "fingerprint": expected_fp })
    );
    let before: Vec<_> = std::fs::read_dir(credentials_file.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        before
            .iter()
            .all(|name| !name.to_string_lossy().contains(".corrupt-")),
        "inspectStore must not create backups"
    );

    // A non-object JSON (valid JSON, invalid record) is also corrupt.
    std::fs::write(&credentials_file, b"[]").unwrap();
    let inspected = to_json(&channel.call("inspectStore", args(vec![])).await.unwrap());
    assert_eq!(inspected["status"], "corrupt");

    // Restore original corrupt bytes and recover with the matching fingerprint.
    std::fs::write(&credentials_file, &corrupt_bytes).unwrap();

    // Wrong fingerprint -> changed, file untouched.
    let wrong = "0".repeat(64);
    let result = to_json(
        &channel
            .call("recoverStore", args(vec![json!(wrong)]))
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "status": "changed" }));
    assert_eq!(std::fs::read(&credentials_file).unwrap(), corrupt_bytes);

    // Matching fingerprint -> recovered with verified backup, generation file and "{}" body.
    let result = to_json(
        &channel
            .call("recoverStore", args(vec![json!(expected_fp)]))
            .await
            .unwrap(),
    );
    assert_eq!(result["status"], "recovered");
    let backup_path = std::path::PathBuf::from(str_field(&result, "backupPath"));
    assert!(backup_path.exists(), "backup file exists");
    assert_eq!(std::fs::read(&backup_path).unwrap(), corrupt_bytes);
    let backup_name = backup_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        backup_name.starts_with(&format!("credentials.json.corrupt-{}.", &expected_fp[..24]))
            && backup_name.ends_with(".bak"),
        "backup name: {backup_name}"
    );
    let generation_file = WitcodePaths::credential_recovery_generation_file_for(&credentials_file);
    let generation = std::fs::read_to_string(&generation_file).unwrap();
    assert!(uuid::Uuid::parse_str(&generation).is_ok());
    assert_eq!(std::fs::read_to_string(&credentials_file).unwrap(), "{}\n");

    // Recovery emits onDidMutate {operation: "recover", keys: []}.
    let recorded = events.lock().unwrap().clone();
    assert_eq!(
        recorded.last(),
        Some(&CredentialMutationEvent {
            operation: CredentialMutationOperation::Recover,
            keys: Vec::new(),
        })
    );

    // After recovery the store is healthy and writable again; stale fingerprint -> changed.
    let inspected = to_json(&channel.call("inspectStore", args(vec![])).await.unwrap());
    assert_eq!(inspected, json!({ "status": "healthy" }));
    let result = to_json(
        &channel
            .call("recoverStore", args(vec![json!(expected_fp)]))
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "status": "changed" }));
    service.save("k2", "after-recovery").unwrap();
    assert_eq!(
        service.load("k2").unwrap().as_deref(),
        Some("after-recovery")
    );

    // Typed result shapes match the wire payloads.
    let inspect_healthy: InspectStoreResult = InspectStoreResult::Healthy;
    assert_eq!(
        serde_json::to_value(&inspect_healthy).unwrap(),
        json!({"status":"healthy"})
    );
    let recovered: RecoverStoreResult = RecoverStoreResult::Recovered {
        backup_path: "/tmp/x.bak".to_string(),
    };
    assert_eq!(
        serde_json::to_value(&recovered).unwrap(),
        json!({"status":"recovered","backupPath":"/tmp/x.bak"})
    );
}

#[tokio::test]
async fn corrupt_store_refuses_silent_overwrite_and_decrypt_errors_are_structured() {
    let dir = tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let credentials_file = paths.credentials_file().unwrap();
    std::fs::create_dir_all(credentials_file.parent().unwrap()).unwrap();
    let (service, _) = build_service(&paths, false, Arc::new(Mutex::new(Vec::new())));

    // A corrupt credential file makes load/save fail loudly (never reset to empty).
    std::fs::write(&credentials_file, "corrupt!").unwrap();
    let error = service.load("k").unwrap_err();
    assert!(
        error.message().contains("corrupt"),
        "message: {}",
        error.message()
    );
    let error = service.save("k", "v").unwrap_err();
    assert!(error.message().contains("corrupt"));
    assert_eq!(
        std::fs::read_to_string(&credentials_file).unwrap(),
        "corrupt!"
    );

    // Restore a clean encrypted record, then tamper the ciphertext -> decrypt error code.
    std::fs::remove_file(&credentials_file).unwrap();
    service.save("k", PLAINTEXT).unwrap();
    let mut raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&credentials_file).unwrap()).unwrap();
    let original = raw["k"].as_str().unwrap().to_string();
    let mut tampered = original.clone();
    tampered.push_str("AAAA");
    raw["k"] = json!(tampered);
    std::fs::write(
        &credentials_file,
        serde_json::to_string_pretty(&raw).unwrap(),
    )
    .unwrap();
    let error = service.load("k").unwrap_err();
    assert_eq!(
        rpc_code(&error).as_deref(),
        Some("WITCODE_CREDENTIAL_DECRYPT_FAILED"),
        "message: {}",
        error.message()
    );
    // The error must not leak the stored ciphertext or plaintext.
    assert!(!error.message().contains(PLAINTEXT));
    assert!(!error.message().contains(&original));

    // Empty values are accepted (upstream credentialValueSchema = z.string()).
    std::fs::remove_file(&credentials_file).unwrap();
    service.save("empty", "").unwrap();
    assert_eq!(service.load("empty").unwrap().as_deref(), Some(""));
}

#[tokio::test]
async fn credential_file_env_override_and_recovery_scope_from_options() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("root");
    let assigned = dir.path().join("assigned").join("creds.json");
    std::fs::create_dir_all(assigned.parent().unwrap()).unwrap();
    let env = WitcodeEnv::from_pairs([(
        "WITCODE_CREDENTIALS_FILE",
        assigned.to_string_lossy().into_owned(),
    )]);
    let paths = WitcodePaths::with_env_and_base(env, root.clone());
    assert_eq!(paths.credentials_file().unwrap(), assigned);

    let events = Arc::new(Mutex::new(Vec::new()));
    let (service, _) = build_service(&paths, true, events);
    let harness = Harness::new(Duration::from_millis(100)).await;
    witcode_settings::channels::register_credential_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("credential");
    channel
        .call("save", args(vec![json!("token"), json!("value")]))
        .await
        .unwrap();
    assert!(assigned.exists());
    assert!(!root
        .join(".witcode")
        .join("v2")
        .join("credentials.json")
        .exists());
    let inspected = to_json(&channel.call("inspectStore", args(vec![])).await.unwrap());
    assert_eq!(inspected, json!({ "status": "healthy" }));

    // RegisterOptions.local_desktop_recovery=true opens inspect/recover on the channel.
    let events2 = Arc::new(Mutex::new(Vec::new()));
    let (service2, _) = build_service(&paths, false, events2);
    let harness2 = Harness::new(Duration::from_millis(100)).await;
    witcode_settings::channels::register_all(
        &harness2.server,
        &LocalServiceSet::new(
            Arc::new(SettingService::new(SettingServiceOptions::new(
                paths.clone(),
            ))),
            Arc::clone(&service2),
            Arc::new(SystemService::new(SystemServiceOptions::default())),
            Arc::new(OnboardingRecordService::new(
                OnboardingRecordServiceOptions::new(
                    paths.onboarding_record_file(),
                    static_user_id(None),
                    no_existing_local_task(),
                ),
            )),
            Arc::new(BroadcastService::new(Default::default())),
        ),
        RegisterOptions::local_desktop(),
    );
    let channel2 = harness2.client.get_channel("credential");
    let inspected = to_json(&channel2.call("inspectStore", args(vec![])).await.unwrap());
    assert_eq!(inspected, json!({ "status": "healthy" }));
}
