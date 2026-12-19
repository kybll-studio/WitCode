pub mod credential_file;
pub mod format;
pub mod keyring;
pub mod legacy;
pub mod system_cipher;

pub use credential_file::{
    advance_credential_generation, assert_credential_generation, credential_generation,
    parse_credential_record, read_raw_credential_record, read_raw_credential_record_locked,
    validate_credential_key, validate_credential_value, with_credential_file_mutation,
    with_credential_file_read, CredentialRecord, CredentialStore, OAUTH_LINKED_BIGMODEL_KEY,
    OAUTH_SESSION_REVISION_KEY, WRITE_PROBE_VALUE,
};
pub use format::{
    decode_encoded_key, digest_bytes, encode_key, encoded_key_fingerprint, generate_encoded_key,
    is_encoded_key, is_key_fingerprint, key_fingerprint, open, seal, CREDENTIAL_SECRET_FILE,
    CREDENTIAL_SOURCE_FILE, ENV_CIPHERTEXT_PREFIX, KEY_BYTES, LEGACY_PREFIX, OS_CIPHERTEXT_PREFIX,
    OS_SOURCE_MARKER, SYSTEM_PREFIX, SYSTEM_PREFIX as V2_PREFIX, SYSTEM_SERVICE,
};
#[cfg(windows)]
pub use keyring::WindowsCredentialStore;
pub use keyring::{
    InMemorySecretStore, KeyringProvider, SecretStore, SecretStoreError, SystemKeyring,
    UnavailableSecretStore,
};
pub use legacy::{
    create_legacy_credential_cipher, legacy_key_candidates, legacy_key_candidates_for,
    LegacyCredentialCipher, LegacyKeyContext,
};
pub use system_cipher::{
    migrate_credential_record, prepare_credential_secret_locked, prepare_server_credential_storage,
    reset_bound_credential_store, system_service_name, write_credential_record_locked,
    CredentialCipher, CredentialEnv, CredentialKeyFailureCallback, CredentialStoreResetCallback,
    CredentialStoreResetEvent, KeyCache, KeySource, ResetStatus, SystemCredentialCipher,
    SystemCredentialCipherOptions,
};
