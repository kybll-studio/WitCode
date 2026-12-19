use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::error::{Result, StorageError};

pub const LEGACY_PREFIX: &str = "enc:v1:";
pub const SYSTEM_PREFIX: &str = "enc:v2:";
pub const OS_CIPHERTEXT_PREFIX: &str = "enc:v2:os:";
pub const ENV_CIPHERTEXT_PREFIX: &str = "enc:v2:env:";
pub const CREDENTIAL_SOURCE_FILE: &str = "credential-source";
pub const CREDENTIAL_SECRET_FILE: &str = "credential-secret";
pub const OS_SOURCE_MARKER: &str = "os\n";
pub const SYSTEM_SERVICE: &str = "WitCode Credential Encryption";
pub const KEY_BYTES: usize = 32;
pub const IV_BYTES: usize = 12;
pub const TAG_BYTES: usize = 16;

pub fn digest_bytes(value: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(value);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn decrypt_error() -> StorageError {
    StorageError::CredentialDecryptFailed
}

fn is_base64url_chars(part: &str) -> bool {
    part.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// AES-256-GCM seal: `base64url(iv).base64url(authTag).base64url(ciphertext)`.
pub fn seal(value: &str, key: &[u8; 32]) -> Result<String> {
    let mut iv = [0u8; IV_BYTES];
    getrandom::fill(&mut iv).map_err(|e| StorageError::json("credential-rng", e.to_string()))?;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| decrypt_error())?;
    let mut combined = cipher
        .encrypt(Nonce::from_slice(&iv), Payload::from(value.as_bytes()))
        .map_err(|_| decrypt_error())?;
    if combined.len() < TAG_BYTES {
        return Err(decrypt_error());
    }
    let tag_start = combined.len() - TAG_BYTES;
    let tag = combined.split_off(tag_start);
    let seal = format!(
        "{}.{}.{}",
        URL_SAFE_NO_PAD.encode(iv),
        URL_SAFE_NO_PAD.encode(tag),
        URL_SAFE_NO_PAD.encode(combined)
    );
    Ok(seal)
}

/// AES-256-GCM open; any format/authentication failure becomes `CredentialDecryptFailed`.
pub fn open(payload: &str, key: &[u8; 32]) -> Result<String> {
    let parts: Vec<&str> = payload.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|part| !is_base64url_chars(part)) {
        return Err(decrypt_error());
    }
    let iv = URL_SAFE_NO_PAD
        .decode(parts[0])
        .map_err(|_| decrypt_error())?;
    let tag = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| decrypt_error())?;
    let bytes = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| decrypt_error())?;
    if iv.len() != IV_BYTES || tag.len() != TAG_BYTES {
        return Err(decrypt_error());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| decrypt_error())?;
    let mut combined = Vec::with_capacity(bytes.len() + TAG_BYTES);
    combined.extend_from_slice(&bytes);
    combined.extend_from_slice(&tag);
    let plain = cipher
        .decrypt(Nonce::from_slice(&iv), combined.as_slice())
        .map_err(|_| decrypt_error())?;
    // Node's Buffer.toString("utf8") is lossy; mirror that behavior.
    Ok(String::from_utf8_lossy(&plain).into_owned())
}

/// Hex SHA-256 of the key, truncated to 24 characters (upstream `keyFingerprint`).
pub fn key_fingerprint(key: &[u8; 32]) -> String {
    let digest = digest_bytes(key);
    let hex = digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    hex[..24].to_string()
}

pub fn is_key_fingerprint(value: &str) -> bool {
    value.len() == 24
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_encoded_key(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn decode_encoded_key(value: &str) -> Option<[u8; 32]> {
    if !is_encoded_key(value) {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
    if bytes.len() != KEY_BYTES {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Some(key)
}

pub fn encode_key(key: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

pub fn encoded_key_fingerprint(encoded: &str) -> Option<String> {
    decode_encoded_key(encoded).map(|key| key_fingerprint(&key))
}

pub fn generate_encoded_key() -> Result<(ZeroizeKey, String)> {
    use zeroize::Zeroizing;
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| StorageError::json("credential-rng", e.to_string()))?;
    let encoded = encode_key(&key);
    Ok((Zeroizing::new(key), encoded))
}

pub type ZeroizeKey = zeroize::Zeroizing<[u8; 32]>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_roundtrip_and_tamper_rejected() {
        let key = [7u8; 32];
        let sealed = seal("credential-value-测试", &key).unwrap();
        assert_eq!(open(&sealed, &key).unwrap(), "credential-value-测试");
        let mut tampered = sealed.clone().into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        assert!(open(&String::from_utf8(tampered).unwrap(), &key).is_err());
        let other = [8u8; 32];
        assert!(open(&sealed, &other).is_err());
        assert!(open("not-a-seal", &key).is_err());
        assert!(open("a.b.c.d", &key).is_err());
        assert!(open("!!.!!.!!", &key).is_err());
    }

    #[test]
    fn fixture_vectors_decrypt() {
        let plain = "fixture-plaintext-凭据";
        let env_key = digest_bytes(b"fixture-managed-secret");
        assert_eq!(key_fingerprint(&env_key), "f68b1fae3358a297e3b7f910");
        let v2_env = "enc:v2:env:f68b1fae3358a297e3b7f910:ABEiM0RVZneImaq7.u3bqiX4dFNlDG1E2rS7cvQ.0b9jt5ulgFDad7qayVYz7oyxPV30Ft7X";
        assert_eq!(
            open(
                &v2_env["enc:v2:env:f68b1fae3358a297e3b7f910:".len()..],
                &env_key
            )
            .unwrap(),
            plain
        );

        let os_key = [0u8; 32];
        let mut os_key = os_key;
        for (i, byte) in os_key.iter_mut().enumerate() {
            *byte = i as u8;
        }
        assert_eq!(key_fingerprint(&os_key), "630dcd2966c4336691125448");
        let v2_os = "enc:v2:os:630dcd2966c4336691125448:ABEiM0RVZneImaq7.XfFXZim6uMnsczfoxTy1VA.vO-IxzoVLjMYDKF1FPjnRU0vVtK_jPYZ";
        assert_eq!(
            open(
                &v2_os["enc:v2:os:630dcd2966c4336691125448:".len()..],
                &os_key
            )
            .unwrap(),
            plain
        );
        assert_eq!(
            encode_key(&os_key),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
        assert!(is_encoded_key(&encode_key(&os_key)));
    }
}
