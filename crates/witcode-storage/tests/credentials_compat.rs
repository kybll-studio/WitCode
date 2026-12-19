use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use tempfile::TempDir;
use witcode_storage::credentials::legacy::legacy_key_candidates;
use witcode_storage::credentials::{
    advance_credential_generation, credential_generation, migrate_credential_record,
    parse_credential_record, read_raw_credential_record, reset_bound_credential_store,
    write_credential_record_locked, CredentialCipher, CredentialEnv, CredentialRecord,
    CredentialStore, KeyCache, LegacyCredentialCipher, ResetStatus, SystemCredentialCipher,
    SystemCredentialCipherOptions, SystemKeyring, UnavailableSecretStore,
};
use witcode_storage::error::{
    CredentialKeyFailureDiagnostic, CredentialKeyFailureStage, StorageError,
    CREDENTIAL_DECRYPT_ERROR_CODE, CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE,
};

fn error_stage(error: &StorageError) -> CredentialKeyFailureStage {
    match error {
        StorageError::SecureStorageUnavailable {
            diagnostic: Some(diagnostic),
            ..
        } => diagnostic.stage,
        other => panic!("expected unavailable error, got {other:?}"),
    }
}

fn env_cipher(dir: &TempDir, env: CredentialEnv) -> Arc<SystemCredentialCipher> {
    let options = SystemCredentialCipherOptions {
        file_path: dir.path().join("credentials.json"),
        env,
        keyring: Some(Arc::new(SystemKeyring::with_store(Arc::new(
            UnavailableSecretStore,
        )))),
        cache: None,
        private_file_fallback: false,
        on_fallback: None,
        on_reset: None,
    };
    Arc::new(SystemCredentialCipher::new(options))
}

#[test]
fn credential_file_write_format_load_and_update() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("credentials.json");
    let cipher = env_cipher(
        &dir,
        CredentialEnv::empty().with_secret("fixture-managed-secret"),
    );
    cipher.initialize().unwrap();
    let encoded = cipher.encrypt("fixture-plaintext-凭据").unwrap();
    assert!(encoded.starts_with("enc:v2:env:f68b1fae3358a297e3b7f910:"));
    let record: CredentialRecord = BTreeMap::from([
        ("token".to_string(), encoded.clone()),
        ("second".to_string(), cipher.encrypt("two").unwrap()),
    ]);
    write_credential_record_locked(&file, &record).unwrap();
    let raw_text = fs::read_to_string(&file).unwrap();
    assert!(raw_text.ends_with('\n'));
    // 2-space pretty JSON, object values are strings.
    assert!(raw_text.contains("\n  \"second\": \"enc:v2:"));
    let parsed: serde_json::Value = serde_json::from_str(&raw_text).unwrap();
    assert_eq!(parsed["token"], encoded);
    let strict = read_raw_credential_record(&file).unwrap();
    assert_eq!(strict, record);

    let store = CredentialStore::new(&file, cipher.clone());
    store.assert_writable().unwrap();
    assert_eq!(
        store.load("token").unwrap().unwrap(),
        "fixture-plaintext-凭据"
    );
    assert_eq!(store.load("missing").unwrap(), None);
    let many = store.load_many(&["token", "missing"]).unwrap();
    assert_eq!(many["token"].as_deref(), Some("fixture-plaintext-凭据"));
    assert_eq!(many["missing"], None);

    store.save("oauth:active_provider", "zai").unwrap();
    let after_save = read_raw_credential_record(&file).unwrap();
    assert!(after_save.contains_key("oauth:session_revision"));
    assert_eq!(store.load("oauth:active_provider").unwrap().unwrap(), "zai");

    // CAS expected mismatch returns false without changing file.
    let before = fs::read(&file).unwrap();
    let changed = store
        .update_many(
            &BTreeMap::from([("token".to_string(), Some("changed".to_string()))]),
            Some(&BTreeMap::from([(
                "token".to_string(),
                Some("wrong".to_string()),
            )])),
        )
        .unwrap();
    assert!(!changed);
    assert_eq!(fs::read(&file).unwrap(), before);

    store.delete_if_value("token", "wrong").unwrap();
    assert_eq!(
        store.load("token").unwrap().unwrap(),
        "fixture-plaintext-凭据"
    );
    assert!(store
        .delete_if_value("token", "fixture-plaintext-凭据")
        .unwrap());
    assert_eq!(store.load("token").unwrap(), None);

    store.save_replacing("new-key", "v", &["second"]).unwrap();
    assert_eq!(store.load("new-key").unwrap().unwrap(), "v");
    assert_eq!(store.load("second").unwrap(), None);

    // Validation errors.
    assert!(matches!(
        store.load("   "),
        Err(StorageError::EmptyCredentialKey)
    ));
    assert!(matches!(
        store.save("k", ""),
        Err(StorageError::EmptyCredentialValue)
    ));
    assert!(matches!(
        parse_credential_record(serde_json::json!({"a": 1})),
        Err(StorageError::InvalidCredentialRecord { .. })
    ));
    assert!(matches!(
        parse_credential_record(serde_json::json!([])),
        Err(StorageError::InvalidCredentialRecord { .. })
    ));
}

#[test]
fn corrupt_credential_record_is_backed_up_before_failing() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("credentials.json");
    let cipher = env_cipher(
        &dir,
        CredentialEnv::empty().with_secret("fixture-managed-secret"),
    );
    let store = CredentialStore::new(&file, cipher);
    // Invalid UTF-8 bytes.
    let bad_bytes = b"{\"a\":\"\xff\xfe\"}";
    fs::write(&file, bad_bytes).unwrap();
    let err = read_raw_credential_record(&file).unwrap_err();
    let backup = match err {
        StorageError::CorruptCredentialRecord {
            path,
            backup_path: Some(backup),
        } => {
            assert_eq!(path, file);
            backup
        }
        other => panic!("unexpected error: {other:?}"),
    };
    assert_eq!(fs::read(&backup).unwrap(), bad_bytes);
    assert_eq!(
        fs::read(&file).unwrap(),
        bad_bytes,
        "corrupt file must not be overwritten"
    );
    // Backup name is content-addressed and stable.
    let err2 = read_raw_credential_record(&file).unwrap_err();
    match err2 {
        StorageError::CorruptCredentialRecord {
            backup_path: Some(second),
            ..
        } => assert_eq!(second, backup),
        other => panic!("unexpected error: {other:?}"),
    }

    // JSON array (valid JSON, invalid record shape) is also corrupt.
    fs::write(&file, b"[]").unwrap();
    let err = read_raw_credential_record(&file).unwrap_err();
    match err {
        StorageError::CorruptCredentialRecord {
            backup_path: Some(array_backup),
            ..
        } => {
            assert_ne!(array_backup, backup);
            assert_eq!(fs::read(&array_backup).unwrap(), b"[]");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Store load propagates the corrupt error and leaves the file alone.
    let err = store.load("token").unwrap_err();
    assert!(matches!(err, StorageError::CorruptCredentialRecord { .. }));
    assert_eq!(fs::read(&file).unwrap(), b"[]");
}

#[test]
fn explicit_secret_file_and_config_errors() {
    let dir = TempDir::new().unwrap();
    let secret_file = dir.path().join("managed-secret.txt");
    fs::write(&secret_file, "0123456789abcdef0123456789abcdef").unwrap();
    let cipher = env_cipher(
        &dir,
        CredentialEnv::empty().with_secret_file(secret_file.to_string_lossy()),
    );
    let encoded = cipher.encrypt("hello").unwrap();
    assert!(encoded.starts_with("enc:v2:env:"));
    assert_eq!(cipher.decrypt(&encoded).unwrap(), "hello");

    // Both managed secret sources configured -> stage config.
    let both = env_cipher(
        &dir,
        CredentialEnv::empty()
            .with_secret("short")
            .with_secret_file(secret_file.to_string_lossy()),
    );
    let err = both.initialize().unwrap_err();
    assert_eq!(error_stage(&err), CredentialKeyFailureStage::Config);
    assert_eq!(err.code(), Some(CREDENTIAL_SECURE_STORAGE_UNAVAILABLE_CODE));

    // Explicit secret file missing -> stage config.
    let missing = env_cipher(
        &dir,
        CredentialEnv::empty().with_secret_file(dir.path().join("missing.txt").to_string_lossy()),
    );
    let err = missing.initialize().unwrap_err();
    assert_eq!(error_stage(&err), CredentialKeyFailureStage::Config);

    // Secret file too short -> stage config.
    let short_file = dir.path().join("short-secret.txt");
    fs::write(&short_file, "too-short").unwrap();
    let short = env_cipher(
        &dir,
        CredentialEnv::empty().with_secret_file(short_file.to_string_lossy()),
    );
    let err = short.initialize().unwrap_err();
    assert_eq!(error_stage(&err), CredentialKeyFailureStage::Config);
}

#[test]
fn discovered_secret_file_size_and_mode_constraints() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("credentials.json");
    let cipher = env_cipher(&dir, CredentialEnv::empty());
    // No secret file, no keyring, credentials contain v2:env ciphertext -> managed stage.
    fs::write(
        &file,
        r#"{"token":"enc:v2:env:f68b1fae3358a297e3b7f910:AAAA.AAAA.AAAA"}"#,
    )
    .unwrap();
    let err = cipher
        .decrypt("enc:v2:env:f68b1fae3358a297e3b7f910:AAAA.AAAA.AAAA")
        .unwrap_err();
    assert_eq!(error_stage(&err), CredentialKeyFailureStage::Managed);

    // A valid 32+ byte credential-secret next to the file resolves the key.
    let secret_path = dir.path().join("credential-secret");
    fs::write(&secret_path, "0123456789abcdef0123456789abcdef").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o644)).unwrap();
        let insecure = env_cipher(&dir, CredentialEnv::empty());
        let err = insecure.initialize().unwrap_err();
        assert_eq!(error_stage(&err), CredentialKeyFailureStage::Managed);
        fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let secure = env_cipher(&dir, CredentialEnv::empty());
    let encrypted = secure.encrypt("managed-value").unwrap();
    assert!(encrypted.starts_with("enc:v2:env:"));
    assert_eq!(secure.decrypt(&encrypted).unwrap(), "managed-value");

    // Too-short discovered file is invalid.
    fs::write(&secret_path, "short").unwrap();
    let bad = env_cipher(&dir, CredentialEnv::empty());
    let err = bad.initialize().unwrap_err();
    assert_eq!(error_stage(&err), CredentialKeyFailureStage::Managed);
}

#[test]
fn reset_managed_stage_clears_ciphertext_and_moves_bad_secret() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("credentials.json");
    let secret = dir.path().join("credential-secret");
    fs::write(&file, r#"{"a":"enc:v2:env:abc:AAAA.AAAA.AAAA"}"#).unwrap();
    fs::write(&secret, "short").unwrap();
    let cache = KeyCache::new();
    let diagnostic = CredentialKeyFailureDiagnostic {
        stage: CredentialKeyFailureStage::Managed,
        error_code: None,
        os_code: None,
    };
    let event = reset_bound_credential_store(&file, &cache, None, &diagnostic);
    assert_eq!(event.status, ResetStatus::Reset);
    assert_eq!(event.cleared_entries, 1);
    assert!(event.backup_path.is_some());
    let moved = event.moved_secret_path.expect("bad secret must be moved");
    assert!(moved.to_string_lossy().contains(".invalid-"));
    assert!(moved.is_file());
    assert!(!secret.exists());
    assert_eq!(fs::read_to_string(&file).unwrap(), "{}\n");
    assert!(!credential_generation(&file).unwrap().is_empty());

    // Invalid secret file only, no env ciphertext: only moves the file, does not clear data.
    let dir2 = TempDir::new().unwrap();
    let file2 = dir2.path().join("credentials.json");
    let secret2 = dir2.path().join("credential-secret");
    fs::write(&file2, r#"{"a":"plain"}"#).unwrap();
    fs::write(&secret2, "short").unwrap();
    let event = reset_bound_credential_store(&file2, &cache, None, &diagnostic);
    assert_eq!(event.status, ResetStatus::Reset);
    assert!(event.moved_secret_path.is_some());
    assert!(event.backup_path.is_none());
    assert_eq!(fs::read_to_string(&file2).unwrap(), r#"{"a":"plain"}"#);
}

#[test]
fn generation_helpers_and_migration_skip_undecryptable_values() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("credentials.json");
    assert_eq!(credential_generation(&file).unwrap(), "");
    let gen = advance_credential_generation(&file).unwrap();
    assert_eq!(credential_generation(&file).unwrap(), gen);

    let cipher = env_cipher(
        &dir,
        CredentialEnv::empty().with_secret("fixture-managed-secret"),
    );
    let legacy =
        LegacyCredentialCipher::from_keys(legacy_key_candidates(Some("fixture-managed-secret")));
    let legacy_value = legacy.encrypt("legacy").unwrap();
    let env_value = cipher.encrypt("new").unwrap();
    let record: CredentialRecord = BTreeMap::from([
        ("old".to_string(), legacy_value),
        ("new".to_string(), env_value.clone()),
        ("plain".to_string(), "plain-value".to_string()),
    ]);
    let migrated = migrate_credential_record(&record, cipher.as_ref())
        .unwrap()
        .expect("legacy/plain values should migrate");
    assert!(migrated["old"].starts_with("enc:v2:"));
    assert_eq!(migrated["new"], env_value);
    assert!(migrated["plain"].starts_with("enc:v2:"));
    assert_eq!(cipher.decrypt(&migrated["old"]).unwrap(), "legacy");
    assert_eq!(cipher.decrypt(&migrated["plain"]).unwrap(), "plain-value");
    // Already v2 record returns None (no change).
    assert!(migrate_credential_record(&migrated, cipher.as_ref())
        .unwrap()
        .is_none());

    // A mixed record with a wrong-key v2 value fails before migrating (unavailable, not decrypt error).
    let mut wrong_key = record.clone();
    wrong_key.insert(
        "wrong".to_string(),
        "enc:v2:env:000000000000000000000000:AAAA.AAAA.AAAA".to_string(),
    );
    let err = migrate_credential_record(&wrong_key, cipher.as_ref()).unwrap_err();
    assert!(matches!(err, StorageError::SecureStorageUnavailable { .. }));

    // Malformed v2 ciphertext yields a decrypt error, which upstream ignores during migration.
    let mut mixed = record.clone();
    mixed.insert(
        "bad".to_string(),
        "enc:v2:env:f68b1fae3358a297e3b7f910:not-a-seal".to_string(),
    );
    let migrated_mixed = migrate_credential_record(&mixed, cipher.as_ref())
        .unwrap()
        .expect("decrypt errors on existing v2 values are ignored");
    assert_eq!(
        migrated_mixed["bad"],
        "enc:v2:env:f68b1fae3358a297e3b7f910:not-a-seal"
    );
    assert!(migrated_mixed["old"].starts_with("enc:v2:"));

    // Decrypt failure on malformed v2 value surfaces the upstream error code.
    let err = cipher
        .decrypt("enc:v2:env:f68b1fae3358a297e3b7f910:not-a-seal")
        .unwrap_err();
    assert!(matches!(err, StorageError::CredentialDecryptFailed));
    assert_eq!(err.code(), Some(CREDENTIAL_DECRYPT_ERROR_CODE));
    assert!(err.is_credential_decrypt_error());
}

#[test]
fn debug_output_never_contains_secret_material() {
    let dir = TempDir::new().unwrap();
    let env = CredentialEnv::empty()
        .with_secret("super-secret-fixture-value")
        .with_secret_file("C:\\secret-file.txt");
    let env_debug = format!("{env:?}");
    assert!(!env_debug.contains("super-secret-fixture-value"));
    let cipher = SystemCredentialCipher::new(SystemCredentialCipherOptions::new(
        dir.path().join("credentials.json"),
        env,
    ));
    let cipher_debug = format!("{cipher:?}");
    assert!(!cipher_debug.contains("super-secret-fixture-value"));
    assert!(!cipher_debug.contains("secret-file.txt"));
}
