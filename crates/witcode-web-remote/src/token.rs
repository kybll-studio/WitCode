//! HMAC-SHA256 session tokens and window binding for Web remote control.
//!
//! Token format mirrors opencode's `packages/server/src/auth.ts`:
//!
//! ```text
//! <expiry_unix_seconds>.<base64url(HMAC-SHA256(derived_key, message))>
//! ```
//!
//! - The signing key is a random secret generated per start (32 bytes from the OS CSPRNG). Stopping
//!   the controller or changing settings revokes the authority; restarting generates a fresh secret
//!   so previously issued tokens can never verify again.
//! - The MAC covers a domain label, the bound `windowControlSessionId`, the bound `deviceToken` and
//!   the expiration, so a token is valid for exactly one window/device binding.
//! - Verification checks format, expiry (exclusive upper bound), revocation flag and signature in
//!   constant time. Any tampering (expiry, signature, binding) fails closed.

use std::fmt;

use base64::Engine as _;
use getrandom::fill as fill_random;
use sha2::{Digest, Sha256};

/// Domain separation label mixed into the derived signing key.
const TOKEN_KEY_LABEL: &[u8] = b"witcode-web-remote-session-v1";
/// Message domain prefix signed by the derived key.
const TOKEN_MESSAGE_DOMAIN: &str = "witcode-web-remote-session";
/// Size of the random per-start session secret.
pub const AUTHORITY_SECRET_BYTES: usize = 32;
/// Size of the random device token (base64url -> 43 chars).
pub const DEVICE_TOKEN_BYTES: usize = 32;
/// Size of random session / window identifiers (base64url -> 22 chars).
pub const SESSION_ID_BYTES: usize = 16;
/// HMAC-SHA256 output length.
const MAC_BYTES: usize = 32;
/// Max token length accepted during parsing (defensive bound).
const MAX_TOKEN_LEN: usize = 160;

/// Errors from token issuance and verification.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("OS random generator failed")]
    RandomUnavailable,
    #[error("authority secret is empty")]
    EmptySecret,
    #[error("token authority is revoked")]
    Revoked,
    #[error("invalid token format")]
    Malformed,
    #[error("token signature mismatch")]
    BadSignature,
    #[error("token expired")]
    Expired,
    #[error("invalid token lifetime")]
    InvalidLifetime,
}

/// Window/device binding that every session token is scoped to.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct WindowBinding {
    pub window_control_session_id: String,
    pub device_token: String,
}

impl fmt::Debug for WindowBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowBinding")
            .field("window_control_session_id", &self.window_control_session_id)
            .field("device_token", &"[redacted]")
            .finish()
    }
}

impl WindowBinding {
    pub fn new(
        window_control_session_id: impl Into<String>,
        device_token: impl Into<String>,
    ) -> Self {
        Self {
            window_control_session_id: window_control_session_id.into(),
            device_token: device_token.into(),
        }
    }
}

/// A freshly issued token together with its exclusive expiry (Unix seconds).
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedToken {
    pub token: String,
    pub expires_at: u64,
}

impl fmt::Debug for IssuedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedToken")
            .field("token", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// A successfully verified token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedToken {
    pub expires_at: u64,
}

/// Generates `len` cryptographically secure random bytes.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], TokenError> {
    let mut buf = [0u8; N];
    fill_random(&mut buf).map_err(|_| TokenError::RandomUnavailable)?;
    Ok(buf)
}

/// Generates `bytes` random bytes encoded as unpadded base64url.
pub fn random_base64url(bytes: usize) -> Result<String, TokenError> {
    let mut buf = vec![0u8; bytes];
    fill_random(&mut buf).map_err(|_| TokenError::RandomUnavailable)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf))
}

/// Generates a 32-byte device token (43 base64url chars).
pub fn generate_device_token() -> Result<String, TokenError> {
    random_base64url(DEVICE_TOKEN_BYTES)
}

/// Generates a 16-byte session identifier (22 base64url chars).
pub fn generate_session_id() -> Result<String, TokenError> {
    random_base64url(SESSION_ID_BYTES)
}

/// Per-start signing authority holding the random secret and revocation state.
pub struct TokenAuthority {
    secret: [u8; AUTHORITY_SECRET_BYTES],
    revoked: bool,
}

impl fmt::Debug for TokenAuthority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenAuthority")
            .field("secret_len", &self.secret.len())
            .field("revoked", &self.revoked)
            .finish()
    }
}

impl TokenAuthority {
    /// Creates a fresh authority with a random 32-byte secret.
    pub fn generate() -> Result<Self, TokenError> {
        Ok(Self {
            secret: random_bytes::<AUTHORITY_SECRET_BYTES>()?,
            revoked: false,
        })
    }

    /// Creates an authority from a caller-injected secret (tests / deterministic setups).
    pub fn from_secret(secret: &[u8]) -> Result<Self, TokenError> {
        if secret.is_empty() {
            return Err(TokenError::EmptySecret);
        }
        // Hash arbitrary-length secrets into a fixed 32-byte key.
        let digest = Sha256::digest(secret);
        let mut key = [0u8; AUTHORITY_SECRET_BYTES];
        key.copy_from_slice(&digest);
        Ok(Self {
            secret: key,
            revoked: false,
        })
    }

    /// Whether this authority has been revoked.
    pub fn is_revoked(&self) -> bool {
        self.revoked
    }

    /// Revokes every token issued by this authority. Idempotent.
    pub fn revoke(&mut self) {
        self.revoked = true;
    }

    /// Replaces the secret with a fresh random one and clears the revoked flag. Used when a new
    /// session starts; any token signed with the previous secret stops verifying.
    pub fn rotate_secret(&mut self) -> Result<(), TokenError> {
        self.secret = random_bytes::<AUTHORITY_SECRET_BYTES>()?;
        self.revoked = false;
        Ok(())
    }

    /// Issues a session token bound to `binding`, valid until `now_secs + ttl_secs` (exclusive).
    pub fn issue(
        &self,
        binding: &WindowBinding,
        now_secs: u64,
        ttl_secs: u64,
    ) -> Result<IssuedToken, TokenError> {
        if self.revoked {
            return Err(TokenError::Revoked);
        }
        if ttl_secs == 0 {
            return Err(TokenError::InvalidLifetime);
        }
        let expires_at = now_secs
            .checked_add(ttl_secs)
            .ok_or(TokenError::InvalidLifetime)?;
        if expires_at == 0 || expires_at > MAX_UNIX_SECONDS {
            return Err(TokenError::InvalidLifetime);
        }
        let expiry = expires_at.to_string();
        let mac = self.sign(&expiry, binding);
        let token = format!("{expiry}.{}", base64_url_encode(&mac));
        Ok(IssuedToken { token, expires_at })
    }

    /// Verifies `token` for `binding` at `now_secs`.
    pub fn verify(
        &self,
        token: &str,
        binding: &WindowBinding,
        now_secs: u64,
    ) -> Result<VerifiedToken, TokenError> {
        if self.revoked {
            return Err(TokenError::Revoked);
        }
        let (expiry_str, sig_part) = parse_token(token)?;
        let actual = base64_url_decode(sig_part).ok_or(TokenError::Malformed)?;
        if actual.len() != MAC_BYTES {
            return Err(TokenError::Malformed);
        }
        let expected = self.sign(expiry_str, binding);
        if !constant_time_eq(&expected, &actual) {
            return Err(TokenError::BadSignature);
        }
        let expires_at = expiry_str
            .parse::<u64>()
            .map_err(|_| TokenError::Malformed)?;
        if now_secs >= expires_at {
            return Err(TokenError::Expired);
        }
        Ok(VerifiedToken { expires_at })
    }

    fn sign(&self, expiry: &str, binding: &WindowBinding) -> [u8; MAC_BYTES] {
        let derived = hmac_sha256(&self.secret, TOKEN_KEY_LABEL);
        let message = format!(
            "{TOKEN_MESSAGE_DOMAIN}\n{}\n{}\n{}",
            binding.window_control_session_id, binding.device_token, expiry
        );
        hmac_sha256(&derived, message.as_bytes())
    }
}

/// Upper bound on Unix seconds matching the Relay V2 contract (`253_402_300_799`).
pub const MAX_UNIX_SECONDS: u64 = 253_402_300_799;

fn parse_token(token: &str) -> Result<(&str, &str), TokenError> {
    if token.is_empty() || token.len() > MAX_TOKEN_LEN {
        return Err(TokenError::Malformed);
    }
    if token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(TokenError::Malformed);
    }
    let (expiry, sig) = token.split_once('.').ok_or(TokenError::Malformed)?;
    if sig.contains('.') {
        return Err(TokenError::Malformed);
    }
    if expiry.is_empty()
        || expiry.len() > 12
        || !expiry.bytes().all(|b| b.is_ascii_digit())
        || sig.is_empty()
    {
        return Err(TokenError::Malformed);
    }
    Ok((expiry, sig))
}

fn base64_url_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn base64_url_decode(input: &str) -> Option<Vec<u8>> {
    if input.len() > 64 || input.contains('=') {
        return None;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(input)
        .ok()
}

/// RFC 2104 HMAC-SHA256 built on `sha2` (same construction as `witcode-browser`).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; BLOCK_SIZE];
    let mut outer_pad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        inner_pad[i] ^= key_block[i];
        outer_pad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&out);
    bytes
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> WindowBinding {
        WindowBinding::new("win-session-1", "device-token-1")
    }

    #[test]
    fn hmac_sha256_matches_rfc4231() {
        fn hex(bytes: &[u8]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
        let mac = hmac_sha256(&[0x0bu8; 20], b"Hi There");
        assert_eq!(
            hex(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn random_tokens_have_expected_shape() {
        let device = generate_device_token().unwrap();
        assert_eq!(device.len(), 43);
        assert!(device
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        let sid = generate_session_id().unwrap();
        assert_eq!(sid.len(), 22);
        assert_ne!(generate_session_id().unwrap(), sid);
    }

    #[test]
    fn issue_and_verify_roundtrip() {
        let authority = TokenAuthority::from_secret(b"unit-test-secret").unwrap();
        let issued = authority.issue(&binding(), 1_000, 600).unwrap();
        assert_eq!(issued.expires_at, 1_600);
        assert!(issued.token.starts_with("1600."));
        let verified = authority.verify(&issued.token, &binding(), 1_599).unwrap();
        assert_eq!(verified.expires_at, 1_600);
    }

    #[test]
    fn expired_token_is_rejected_at_exclusive_boundary() {
        let authority = TokenAuthority::generate().unwrap();
        let issued = authority.issue(&binding(), 1_000, 60).unwrap();
        assert!(authority.verify(&issued.token, &binding(), 1_059).is_ok());
        assert_eq!(
            authority
                .verify(&issued.token, &binding(), 1_060)
                .unwrap_err(),
            TokenError::Expired
        );
    }

    #[test]
    fn tampered_expiry_or_signature_is_rejected() {
        let authority = TokenAuthority::generate().unwrap();
        let issued = authority.issue(&binding(), 1_000, 60).unwrap();
        let (_, sig) = issued.token.split_once('.').unwrap();

        let extended = format!("9999999999.{sig}");
        assert_eq!(
            authority.verify(&extended, &binding(), 1_001).unwrap_err(),
            TokenError::BadSignature
        );

        let mut corrupted = sig.as_bytes().to_vec();
        corrupted[0] = if corrupted[0] == b'A' { b'B' } else { b'A' };
        let corrupted = String::from_utf8(corrupted).unwrap();
        let tampered = format!("1060.{corrupted}");
        assert_eq!(
            authority.verify(&tampered, &binding(), 1_001).unwrap_err(),
            TokenError::BadSignature
        );

        for malformed in [
            "",
            "1060",
            "1060.",
            ".abc",
            "1060.a.b",
            "abc.def",
            "1060.dGVzdA",
            "1060.!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!",
            " 1060.abc",
            "1060.abcdefghijklmnopqrstuvwxyz0123456789-_ABCDEFG=",
        ] {
            assert!(
                matches!(
                    authority.verify(malformed, &binding(), 1_001),
                    Err(TokenError::Malformed)
                ),
                "expected malformed for {malformed:?}"
            );
        }
    }

    #[test]
    fn token_is_bound_to_window_and_device_token() {
        let authority = TokenAuthority::generate().unwrap();
        let issued = authority.issue(&binding(), 1_000, 60).unwrap();
        let other_window = WindowBinding::new("win-session-2", "device-token-1");
        let other_device = WindowBinding::new("win-session-1", "device-token-2");
        assert_eq!(
            authority
                .verify(&issued.token, &other_window, 1_001)
                .unwrap_err(),
            TokenError::BadSignature
        );
        assert_eq!(
            authority
                .verify(&issued.token, &other_device, 1_001)
                .unwrap_err(),
            TokenError::BadSignature
        );
    }

    #[test]
    fn revoke_invalidates_tokens_and_new_issuance() {
        let mut authority = TokenAuthority::generate().unwrap();
        let issued = authority.issue(&binding(), 1_000, 60).unwrap();
        authority.revoke();
        assert!(authority.is_revoked());
        assert_eq!(
            authority
                .verify(&issued.token, &binding(), 1_001)
                .unwrap_err(),
            TokenError::Revoked
        );
        assert_eq!(
            authority.issue(&binding(), 1_001, 60).unwrap_err(),
            TokenError::Revoked
        );
        authority.rotate_secret().unwrap();
        assert!(!authority.is_revoked());
        // Old token signed with the old secret never verifies again.
        assert_eq!(
            authority
                .verify(&issued.token, &binding(), 1_001)
                .unwrap_err(),
            TokenError::BadSignature
        );
        let fresh = authority.issue(&binding(), 1_001, 60).unwrap();
        assert!(authority.verify(&fresh.token, &binding(), 1_002).is_ok());
    }

    #[test]
    fn different_authorities_do_not_accept_each_others_tokens() {
        let first = TokenAuthority::generate().unwrap();
        let second = TokenAuthority::generate().unwrap();
        let issued = first.issue(&binding(), 1_000, 60).unwrap();
        assert_eq!(
            second.verify(&issued.token, &binding(), 1_001).unwrap_err(),
            TokenError::BadSignature
        );
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let binding = WindowBinding::new("win-session-debug", "supersecretdevicetoken");
        let debug = format!("{binding:?}");
        assert!(debug.contains("win-session-debug"));
        assert!(!debug.contains("supersecretdevicetoken"));
        assert!(debug.contains("[redacted]"));

        let authority = TokenAuthority::generate().unwrap();
        let issued = authority.issue(&binding, 1_000, 60).unwrap();
        let debug = format!("{issued:?}");
        assert!(debug.contains("1060"));
        assert!(!debug.contains(&issued.token));
        assert!(!debug.contains(issued.token.split_once('.').unwrap().1));
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn invalid_issue_inputs_are_rejected() {
        let authority = TokenAuthority::generate().unwrap();
        assert_eq!(
            authority.issue(&binding(), 1_000, 0).unwrap_err(),
            TokenError::InvalidLifetime
        );
        assert_eq!(
            authority.issue(&binding(), u64::MAX - 1, 10).unwrap_err(),
            TokenError::InvalidLifetime
        );
        assert_eq!(
            TokenAuthority::from_secret(b"").unwrap_err(),
            TokenError::EmptySecret
        );
    }
}
