use crate::error::Result;
use crate::paths::{current_platform_node_name, system_home_dir};

use super::format::{decrypt_error, digest_bytes, open, seal, LEGACY_PREFIX};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyKeyContext {
    pub platform_node: String,
    pub home_dir: String,
    pub username: String,
}

impl LegacyKeyContext {
    pub fn current() -> Self {
        Self::with_current_environment(current_platform_node_name().to_string(), current_username())
    }

    pub fn with_current_environment(platform_node: String, username: String) -> Self {
        let home_dir = system_home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            platform_node,
            home_dir,
            username,
        }
    }
}

fn current_username() -> String {
    #[cfg(windows)]
    {
        if let Ok(value) = std::env::var("USERNAME") {
            if !value.is_empty() {
                return value;
            }
        }
    }
    #[cfg(not(windows))]
    {
        for key in ["USER", "LOGNAME"] {
            if let Ok(value) = std::env::var(key) {
                if !value.is_empty() {
                    return value;
                }
            }
        }
    }
    "unknown".to_string()
}

/// Upstream `legacyKeyCandidates(env)` derived from `secret` (raw `WITCODE_CREDENTIAL_SECRET`).
pub fn legacy_key_candidates_for(
    secret: Option<&str>,
    context: &LegacyKeyContext,
) -> Vec<[u8; 32]> {
    let fallback = format!(
        "witcode-credential-fallback:{}:{}:{}",
        context.platform_node, context.home_dir, context.username
    );
    let raw_candidate = match secret {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => fallback.clone(),
    };
    let trimmed_candidate = match secret.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }) {
        Some(value) => value,
        None => fallback.clone(),
    };
    let mut keys: Vec<[u8; 32]> = Vec::new();
    for candidate in [raw_candidate, trimmed_candidate, fallback] {
        let key = digest_bytes(candidate.as_bytes());
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

pub fn legacy_key_candidates(secret: Option<&str>) -> Vec<[u8; 32]> {
    legacy_key_candidates_for(secret, &LegacyKeyContext::current())
}

#[derive(Clone)]
pub struct LegacyCredentialCipher {
    keys: Vec<[u8; 32]>,
    write_key: [u8; 32],
}

impl std::fmt::Debug for LegacyCredentialCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegacyCredentialCipher")
            .field("key_count", &self.keys.len())
            .finish()
    }
}

impl LegacyCredentialCipher {
    /// `keys` must be non-empty; the first key is used for writing.
    pub fn from_keys(keys: Vec<[u8; 32]>) -> Self {
        Self::from_keys_with_write_key(
            keys.clone(),
            *keys.first().expect("at least one legacy key"),
        )
    }

    pub fn from_keys_with_write_key(keys: Vec<[u8; 32]>, write_key: [u8; 32]) -> Self {
        Self { keys, write_key }
    }

    pub fn encrypt(&self, value: &str) -> Result<String> {
        Ok(format!("{LEGACY_PREFIX}{}", seal(value, &self.write_key)?))
    }

    pub fn decrypt(&self, value: &str) -> Result<String> {
        if let Some(payload) = value.strip_prefix(LEGACY_PREFIX) {
            for key in &self.keys {
                if let Ok(plain) = open(payload, key) {
                    return Ok(plain);
                }
            }
            return Err(decrypt_error());
        }
        if value.starts_with("enc:") {
            return Err(decrypt_error());
        }
        Ok(value.to_string())
    }

    pub fn keys(&self) -> &[[u8; 32]] {
        &self.keys
    }
}

/// Legacy v1 cipher (explicit fixture / old containers). New data should use `SystemCredentialCipher`.
pub fn create_legacy_credential_cipher(secret: Option<&str>) -> LegacyCredentialCipher {
    LegacyCredentialCipher::from_keys(legacy_key_candidates(secret))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::StorageError;

    const PLAIN: &str = "fixture-plaintext-凭据";
    const V1: &str =
        "enc:v1:qrvM3e7_ABEiM0RV.dyCKbKU5DHLpdktWMXwjOw.JcD171WQBZnUphmOcvekGj29npLfud2L";
    const V1_TRIM: &str =
        "enc:v1:_-7dzLuqmYh3ZlVE.wFhQ9c9J6Jq0_FXnqKvcgw.vNj3jYSfhPysijgrcDfPyudS5yCgcqcQ";

    #[test]
    fn decrypts_node_fixture_with_managed_secret() {
        let cipher =
            LegacyCredentialCipher::from_keys(vec![digest_bytes(b"fixture-managed-secret")]);
        assert_eq!(cipher.decrypt(V1).unwrap(), PLAIN);
        let encrypted = cipher.encrypt(PLAIN).unwrap();
        assert!(encrypted.starts_with("enc:v1:"));
        assert_eq!(cipher.decrypt(&encrypted).unwrap(), PLAIN);
        assert_eq!(cipher.decrypt("plain-value").unwrap(), "plain-value");
        assert!(matches!(
            cipher.decrypt("enc:unknown:abc").unwrap_err(),
            StorageError::CredentialDecryptFailed
        ));
    }

    #[test]
    fn decrypts_padded_secret_with_raw_and_trimmed_candidates() {
        let context = LegacyKeyContext {
            platform_node: "fixture-os".into(),
            home_dir: "/home/fixture".into(),
            username: "fixture".into(),
        };
        let raw_cipher = LegacyCredentialCipher::from_keys(legacy_key_candidates_for(
            Some("  fixture-padded-secret  "),
            &context,
        ));
        assert_eq!(raw_cipher.decrypt(V1_TRIM).unwrap(), PLAIN);
        // Only the trimmed key candidate is required to decrypt the historical trim ciphertext.
        let trimmed_cipher =
            LegacyCredentialCipher::from_keys(vec![digest_bytes(b"fixture-padded-secret")]);
        assert_eq!(trimmed_cipher.decrypt(V1_TRIM).unwrap(), PLAIN);
    }

    #[test]
    fn candidate_order_and_dedup_match_upstream() {
        let context = LegacyKeyContext {
            platform_node: "linux".into(),
            home_dir: "/home/u".into(),
            username: "u".into(),
        };
        let fallback = digest_bytes(b"witcode-credential-fallback:linux:/home/u:u");
        assert_eq!(legacy_key_candidates_for(None, &context), vec![fallback]);
        assert_eq!(
            legacy_key_candidates_for(Some(""), &context),
            vec![fallback]
        );
        assert_eq!(
            legacy_key_candidates_for(Some("  "), &context),
            vec![digest_bytes(b"  "), fallback]
        );
        let keys = legacy_key_candidates_for(Some("secret"), &context);
        assert_eq!(keys, vec![digest_bytes(b"secret"), fallback]);
        let keys = legacy_key_candidates_for(Some(" secret "), &context);
        assert_eq!(
            keys,
            vec![digest_bytes(b" secret "), digest_bytes(b"secret"), fallback]
        );
    }
}
