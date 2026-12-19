//! Signed `witcode-html://` preview grants.
//!
//! A grant binds a local workspace root, a workspace-relative HTML path and an expiration time
//! with HMAC-SHA256. URL layout:
//!
//! ```text
//! witcode-html://<expires>.<sig_hex[..32]>.<sig_hex[32..]>/<encoded-file-root-url>/<encoded-rel-path>
//! ```
//!
//! - The URL host carries the exclusive expiry (Unix seconds) and the hex HMAC-SHA256 signature.
//! - The first path segment is the percent-encoded display root URL (`file:///C:/proj/`), matching
//!   `browserPreviewSourceUrl` in `platform.ts` so the renderer can render the source path without
//!   verifying the signature.
//! - Remaining path segments are the percent-encoded workspace-relative path.
//!
//! Verification (`resolve_preview_source` / `resolveBrowserPreviewSource`) re-computes the HMAC,
//! checks expiry, canonicalizes the root and target (rejecting symlink/junction escapes), enforces
//! root prefix containment, requires an HTML extension, and refuses Windows device names, NTFS
//! alternate data streams (`:stream`), UNC/device paths, traversal segments and case-fold escapes.

use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::url_policy::{
    contains_escaped_sep_or_nul, encode_path_segment_all, encode_rel_path, is_html_path,
    is_safe_workspace_root, is_unc_or_device_path, local_display_url, local_file_path,
    percent_decode, preview_path_valid, root_is_windows, strip_verbatim_prefix,
};

/// Domain separator mixed into the HMAC message.
const GRANT_DOMAIN: &str = "witcode-html-preview-grant-v1";
/// Host format: `<expires>.<hex32>.<hex32>`.
const SIG_HEX_LEN: usize = 64;
const SIG_LABEL_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreviewGrantError {
    #[error("invalid preview URL")]
    InvalidUrl,
    #[error("invalid preview grant host")]
    InvalidHost,
    #[error("invalid preview root")]
    InvalidRoot,
    #[error("preview root is unsafe or too broad")]
    UnsafeRoot,
    #[error("invalid preview relative path")]
    InvalidRelPath,
    #[error("preview target must be an HTML file")]
    NotHtml,
    #[error("preview grant expired")]
    Expired,
    #[error("preview grant signature mismatch")]
    BadSignature,
    #[error("empty signing key")]
    EmptyKey,
    #[error("invalid expiration")]
    InvalidExpiration,
    #[error("preview root not found")]
    RootNotFound,
    #[error("preview target not found")]
    TargetNotFound,
    #[error("preview target escapes workspace root")]
    OutsideRoot,
    #[error("preview target is not a regular file")]
    NotFile,
    #[error("preview target failed local path safety checks")]
    UnsafeTarget,
}

/// A resolved and verified preview resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPreview {
    pub root: PathBuf,
    pub rel_path: String,
    pub path: PathBuf,
    pub file_url: String,
    pub expires_at: u64,
}

/// Grant data before signing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewGrant {
    pub root: PathBuf,
    pub rel_path: String,
    pub expires_at: u64,
}

/// HMAC-SHA256 signer/verifier for `witcode-html://` preview grants.
#[derive(Clone)]
pub struct PreviewGrantSigner {
    key: Vec<u8>,
}

impl std::fmt::Debug for PreviewGrantSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewGrantSigner")
            .field("key_len", &self.key.len())
            .finish()
    }
}

impl PreviewGrantSigner {
    /// Creates a signer from a caller-injected secret key (recommended: >= 32 random bytes).
    pub fn new(key: impl AsRef<[u8]>) -> Result<Self, PreviewGrantError> {
        let key = key.as_ref();
        if key.is_empty() {
            return Err(PreviewGrantError::EmptyKey);
        }
        Ok(Self { key: key.to_vec() })
    }

    /// Signs a grant for `root` + `rel_path` valid until `expires_at` (exclusive upper bound).
    pub fn sign(
        &self,
        root: &Path,
        rel_path: &str,
        expires_at: u64,
    ) -> Result<String, PreviewGrantError> {
        self.sign_grant(&PreviewGrant {
            root: root.to_path_buf(),
            rel_path: rel_path.to_owned(),
            expires_at,
        })
    }

    /// Signs a grant using `now_unix_secs + ttl_secs` as expiration.
    pub fn sign_with_ttl(
        &self,
        root: &Path,
        rel_path: &str,
        now_unix_secs: u64,
        ttl_secs: u64,
    ) -> Result<String, PreviewGrantError> {
        let expires_at = now_unix_secs
            .checked_add(ttl_secs)
            .ok_or(PreviewGrantError::InvalidExpiration)?;
        self.sign(root, rel_path, expires_at)
    }

    pub fn sign_grant(&self, grant: &PreviewGrant) -> Result<String, PreviewGrantError> {
        if grant.expires_at == 0 {
            return Err(PreviewGrantError::InvalidExpiration);
        }
        let root_display = canonical_root_path(&grant.root)?;
        let root_norm = normalize_root_for_mac(&root_display);
        let rel = normalize_rel_path(&grant.rel_path, root_is_windows(&root_display))?;
        if !is_html_path(&rel) {
            return Err(PreviewGrantError::NotHtml);
        }
        let mac = hmac_sha256(
            &self.key,
            mac_message(&root_norm, &rel, grant.expires_at).as_bytes(),
        );
        let sig_hex = hex_encode(&mac);
        let host = format!(
            "{}.{}.{}",
            grant.expires_at,
            &sig_hex[..SIG_LABEL_LEN],
            &sig_hex[SIG_LABEL_LEN..]
        );
        let decoded_root_url = local_display_url(&root_display, "", "/");
        let encoded_root = encode_path_segment_all(&decoded_root_url);
        let encoded_rel = encode_rel_path(&rel);
        Ok(format!(
            "{}://{}/{}/{}",
            crate::url_policy::PREVIEW_SCHEME,
            host,
            encoded_root,
            encoded_rel
        ))
    }

    /// Verifies a `witcode-html://` URL at `now_unix_secs` and resolves the canonical local target.
    pub fn verify(
        &self,
        url: &str,
        now_unix_secs: u64,
    ) -> Result<ResolvedPreview, PreviewGrantError> {
        let parsed = parse_grant_url(url)?;

        let root_display =
            percent_decode(&parsed.root_encoded).ok_or(PreviewGrantError::InvalidRoot)?;
        if root_display.chars().any(char::is_control) {
            return Err(PreviewGrantError::InvalidRoot);
        }
        let root_path_str = local_file_path(&root_display).ok_or(PreviewGrantError::InvalidRoot)?;
        if is_unc_or_device_path(&root_path_str) {
            return Err(PreviewGrantError::InvalidRoot);
        }
        let root_norm = normalize_root_for_mac(&root_path_str);
        let windows_rules = root_is_windows(&root_path_str);
        if !preview_path_valid(&parsed.rel_path, windows_rules) {
            return Err(PreviewGrantError::InvalidRelPath);
        }
        if !is_html_path(&parsed.rel_path) {
            return Err(PreviewGrantError::NotHtml);
        }

        let expected = hmac_sha256(
            &self.key,
            mac_message(&root_norm, &parsed.rel_path, parsed.expires_at).as_bytes(),
        );
        let Some(actual_sig) = hex_decode(&parsed.sig_hex) else {
            return Err(PreviewGrantError::BadSignature);
        };
        if !constant_time_eq(&expected, &actual_sig) {
            return Err(PreviewGrantError::BadSignature);
        }
        if now_unix_secs >= parsed.expires_at {
            return Err(PreviewGrantError::Expired);
        }
        if !is_safe_workspace_root(&root_path_str, None) {
            return Err(PreviewGrantError::UnsafeRoot);
        }

        // Canonicalize the root first and require that the physical root still matches the signed
        // root (a swapped junction/symlink alias cannot redirect the grant).
        let canon_root_raw =
            std::fs::canonicalize(&root_path_str).map_err(|_| PreviewGrantError::RootNotFound)?;
        let canon_root =
            strip_verbatim_prefix(&canon_root_raw).ok_or(PreviewGrantError::RootNotFound)?;
        let canon_root_str = path_to_forward_slash(&canon_root)?;
        if normalize_root_for_mac(&canon_root_str) != root_norm {
            return Err(PreviewGrantError::OutsideRoot);
        }

        let mut target = canon_root.clone();
        for seg in parsed.rel_path.split('/') {
            target.push(seg);
        }
        let canon_target_raw =
            std::fs::canonicalize(&target).map_err(|_| PreviewGrantError::TargetNotFound)?;
        let canon_target =
            strip_verbatim_prefix(&canon_target_raw).ok_or(PreviewGrantError::TargetNotFound)?;
        let canon_target_str = path_to_forward_slash(&canon_target)?;
        if is_unc_or_device_path_for_target(&canon_target_str) {
            return Err(PreviewGrantError::UnsafeTarget);
        }
        if !crate::url_policy::path_within_os(&canon_target, &canon_root)
            || canon_target == canon_root
        {
            return Err(PreviewGrantError::OutsideRoot);
        }
        let meta =
            std::fs::metadata(&canon_target).map_err(|_| PreviewGrantError::TargetNotFound)?;
        if !meta.is_file() {
            return Err(PreviewGrantError::NotFile);
        }
        if !is_html_path(&canon_target_str) {
            return Err(PreviewGrantError::NotHtml);
        }

        let clean_target = canon_target_str.trim_end_matches('/');
        let mut file_url = local_display_url(clean_target, "", "");
        file_url.push_str(&parsed.suffix);
        Ok(ResolvedPreview {
            root: canon_root,
            rel_path: parsed.rel_path,
            path: canon_target,
            file_url,
            expires_at: parsed.expires_at,
        })
    }

    /// Convenience for `resolveBrowserPreviewSource`: returns the source `file:///` URL or `None`.
    pub fn resolve_preview_source(&self, url: &str, now_unix_secs: u64) -> Option<String> {
        self.verify(url, now_unix_secs).ok().map(|r| r.file_url)
    }
}

struct ParsedGrantUrl {
    expires_at: u64,
    sig_hex: String,
    root_encoded: String,
    rel_path: String,
    suffix: String,
}

fn parse_grant_url(url: &str) -> Result<ParsedGrantUrl, PreviewGrantError> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(PreviewGrantError::InvalidUrl);
    }
    let scheme_prefix = format!("{}://", crate::url_policy::PREVIEW_SCHEME);
    if trimmed.len() <= scheme_prefix.len()
        || !trimmed.as_bytes()[..scheme_prefix.len()].eq_ignore_ascii_case(scheme_prefix.as_bytes())
    {
        return Err(PreviewGrantError::InvalidUrl);
    }
    let after_scheme = &trimmed[scheme_prefix.len()..];
    let (body, suffix) = split_suffix(after_scheme);
    if suffix.chars().any(char::is_control) {
        return Err(PreviewGrantError::InvalidUrl);
    }
    let Some((host, path)) = body.split_once('/') else {
        return Err(PreviewGrantError::InvalidUrl);
    };
    if host.is_empty() || host.contains('@') || host.contains(':') {
        return Err(PreviewGrantError::InvalidHost);
    }
    let host_parts: Vec<&str> = host.split('.').collect();
    if host_parts.len() != 3 {
        return Err(PreviewGrantError::InvalidHost);
    }
    let expires_str = host_parts[0];
    if expires_str.is_empty() || !expires_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PreviewGrantError::InvalidHost);
    }
    let expires_at = expires_str
        .parse::<u64>()
        .map_err(|_| PreviewGrantError::InvalidHost)?;
    if expires_at == 0 {
        return Err(PreviewGrantError::InvalidHost);
    }
    let (p1, p2) = (host_parts[1], host_parts[2]);
    if p1.len() != SIG_LABEL_LEN
        || p2.len() != SIG_LABEL_LEN
        || !p1.bytes().all(|b| b.is_ascii_hexdigit())
        || !p2.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(PreviewGrantError::InvalidHost);
    }
    let mut sig_hex = String::with_capacity(SIG_HEX_LEN);
    sig_hex.push_str(&p1.to_ascii_lowercase());
    sig_hex.push_str(&p2.to_ascii_lowercase());

    if path.is_empty() || path.ends_with('/') {
        return Err(PreviewGrantError::InvalidUrl);
    }
    let raw_segments: Vec<&str> = path.split('/').collect();
    if raw_segments.len() < 2 {
        return Err(PreviewGrantError::InvalidUrl);
    }
    let root_encoded = raw_segments[0];
    if root_encoded.is_empty() || root_encoded.contains('\\') {
        return Err(PreviewGrantError::InvalidRoot);
    }
    let decoded_root = percent_decode(root_encoded).ok_or(PreviewGrantError::InvalidRoot)?;
    if encode_path_segment_all(&decoded_root) != root_encoded {
        return Err(PreviewGrantError::InvalidRoot);
    }
    let mut rel_segments = Vec::with_capacity(raw_segments.len() - 1);
    for raw in &raw_segments[1..] {
        if raw.is_empty() || raw.contains('\\') || raw.chars().any(char::is_control) {
            return Err(PreviewGrantError::InvalidRelPath);
        }
        if contains_escaped_sep_or_nul(raw) {
            return Err(PreviewGrantError::InvalidRelPath);
        }
        let decoded = percent_decode(raw).ok_or(PreviewGrantError::InvalidRelPath)?;
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.chars().any(char::is_control)
        {
            return Err(PreviewGrantError::InvalidRelPath);
        }
        rel_segments.push(decoded);
    }
    let rel_path = rel_segments.join("/");
    let rel_raw = raw_segments[1..].join("/");
    if encode_rel_path(&rel_path) != rel_raw {
        return Err(PreviewGrantError::InvalidRelPath);
    }
    Ok(ParsedGrantUrl {
        expires_at,
        sig_hex,
        root_encoded: root_encoded.to_owned(),
        rel_path,
        suffix: suffix.to_owned(),
    })
}

fn split_suffix(s: &str) -> (&str, &str) {
    match s.find(['?', '#']) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    }
}

fn normalize_rel_path(rel_path: &str, windows_rules: bool) -> Result<String, PreviewGrantError> {
    if rel_path.is_empty()
        || rel_path.contains('\\')
        || rel_path.chars().any(char::is_control)
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
    {
        return Err(PreviewGrantError::InvalidRelPath);
    }
    if !preview_path_valid(rel_path, windows_rules) {
        return Err(PreviewGrantError::InvalidRelPath);
    }
    Ok(rel_path.to_owned())
}

fn canonical_root_path(root: &Path) -> Result<String, PreviewGrantError> {
    let raw = root
        .to_str()
        .ok_or(PreviewGrantError::InvalidRoot)?
        .replace('\\', "/");
    if raw.is_empty() || is_unc_or_device_path(&raw) {
        return Err(PreviewGrantError::UnsafeRoot);
    }
    let canon = std::fs::canonicalize(root).map_err(|_| PreviewGrantError::RootNotFound)?;
    let canon = strip_verbatim_prefix(&canon).ok_or(PreviewGrantError::UnsafeRoot)?;
    let canon_str = path_to_forward_slash(&canon)?;
    if !is_safe_workspace_root(&canon_str, None) {
        return Err(PreviewGrantError::UnsafeRoot);
    }
    Ok(canon_str)
}

fn normalize_root_for_mac(root_forward_slash: &str) -> String {
    let trimmed = root_forward_slash.trim_end_matches('/').replace('\\', "/");
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed
    }
}

fn path_to_forward_slash(path: &Path) -> Result<String, PreviewGrantError> {
    let s = path.to_str().ok_or(PreviewGrantError::InvalidRoot)?;
    if s.is_empty() || s.chars().any(char::is_control) {
        return Err(PreviewGrantError::InvalidRoot);
    }
    Ok(s.replace('\\', "/"))
}

fn is_unc_or_device_path_for_target(target_forward_slash: &str) -> bool {
    let native = if cfg!(windows) {
        target_forward_slash.replace('/', "\\")
    } else {
        target_forward_slash.to_owned()
    };
    is_unc_or_device_path(&native)
}

fn mac_message(root_norm: &str, rel_path: &str, expires_at: u64) -> String {
    format!("{GRANT_DOMAIN}\n{root_norm}\n{rel_path}\n{expires_at}")
}

/// RFC 2104 HMAC-SHA256 built on the `sha2` crate (no extra hmac dependency required).
pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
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

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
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

/// Resolves a workspace-relative path into components (used by tests/callers to double-check).
pub fn relative_components(rel_path: &str) -> Option<Vec<&str>> {
    let path = Path::new(rel_path);
    let mut out = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => out.push(part.to_str()?),
            _ => return None,
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn signer() -> PreviewGrantSigner {
        PreviewGrantSigner::new(b"witcode-unit-test-signing-key-0123456789").unwrap()
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_case_1() {
        let key = [0x0bu8; 20];
        let mac = hmac_sha256(&key, b"Hi There");
        assert_eq!(
            hex_encode(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn hex_decode_roundtrip() {
        let raw = [0u8, 1, 15, 16, 127, 128, 255];
        let enc = hex_encode(&raw);
        assert_eq!(hex_decode(&enc).unwrap(), raw);
        assert!(hex_decode("zz").is_none());
    }

    #[test]
    fn sign_and_resolve_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("site");
        fs::create_dir_all(root.join("pages")).unwrap();
        let html = root.join("pages/index.html");
        fs::write(&html, "<h1>hi</h1>").unwrap();

        let signer = signer();
        let url = signer.sign(&root, "pages/index.html", 2_000).unwrap();
        assert!(url.starts_with("witcode-html://2000."));
        let resolved = signer.verify(&url, 1_999).unwrap();
        assert_eq!(resolved.rel_path, "pages/index.html");
        assert!(resolved.file_url.starts_with("file:///"));
        assert!(resolved.file_url.ends_with("/pages/index.html"));
        assert_eq!(
            signer.resolve_preview_source(&url, 1_999),
            Some(resolved.file_url.clone())
        );
    }

    #[test]
    fn expired_grant_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let signer = signer();
        let url = signer.sign(dir.path(), "index.html", 100).unwrap();
        assert!(signer.verify(&url, 99).is_ok());
        assert_eq!(
            signer.verify(&url, 100).unwrap_err(),
            PreviewGrantError::Expired
        );
        assert_eq!(signer.resolve_preview_source(&url, 500), None);
    }

    #[test]
    fn tampered_expiry_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let signer = signer();
        let url = signer.sign(dir.path(), "index.html", 100).unwrap();
        let tampered = url.replacen("witcode-html://100.", "witcode-html://999.", 1);
        assert_eq!(
            signer.verify(&tampered, 10).unwrap_err(),
            PreviewGrantError::BadSignature
        );
    }

    #[test]
    fn tampered_path_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        fs::write(dir.path().join("other.html"), "ok").unwrap();
        let signer = signer();
        let url = signer.sign(dir.path(), "index.html", 100).unwrap();
        let tampered = url.replace("index.html", "other.html");
        assert_eq!(
            signer.verify(&tampered, 10).unwrap_err(),
            PreviewGrantError::BadSignature
        );
    }

    #[test]
    fn wrong_key_or_forged_signature_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let url = signer().sign(dir.path(), "index.html", 100).unwrap();
        let other = PreviewGrantSigner::new(b"another-key").unwrap();
        assert_eq!(
            other.verify(&url, 10).unwrap_err(),
            PreviewGrantError::BadSignature
        );

        let forged = "witcode-html://999.00000000000000000000000000000000.00000000000000000000000000000000/file%3A%2F%2F%2Ftmp%2Findex.html";
        assert!(signer().verify(forged, 10).is_err());
    }

    #[test]
    fn non_html_targets_are_rejected_at_sign_and_verify() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("script.js"), "alert(1)").unwrap();
        let signer = signer();
        assert_eq!(
            signer.sign(dir.path(), "script.js", 100).unwrap_err(),
            PreviewGrantError::NotHtml
        );

        // Server-side check: a signed non-HTML path (manually constructed) cannot resolve even if
        // the file exists; signature covers the path so any such URL must be produced by a key
        // holder, but verify still enforces the `.html` restriction.
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let grant_url = signer.sign(dir.path(), "index.html", 100).unwrap();
        let swapped = grant_url.replace("index.html", "script.js");
        assert_eq!(
            signer.verify(&swapped, 10).unwrap_err(),
            PreviewGrantError::NotHtml
        );
    }

    #[test]
    fn traversal_and_escaped_separator_paths_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let signer = signer();
        assert_eq!(
            signer.sign(dir.path(), "../index.html", 100).unwrap_err(),
            PreviewGrantError::InvalidRelPath
        );
        assert_eq!(
            signer.sign(dir.path(), "a\\b.html", 100).unwrap_err(),
            PreviewGrantError::InvalidRelPath
        );
        let url = signer.sign(dir.path(), "index.html", 100).unwrap();
        let escaped = url.replace("index.html", "index%2ehtml");
        assert!(signer.verify(&escaped, 10).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_device_names_ads_unc_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let signer = signer();
        for bad in [
            "CON.html",
            "sub/PRN.html",
            "NUL.html",
            "COM1.html",
            "LPT¹.html",
            "aux.html",
            "index.html:stream",
            "sub./index.html",
        ] {
            assert_eq!(
                signer.sign(dir.path(), bad, 100).unwrap_err(),
                PreviewGrantError::InvalidRelPath,
                "expected rejection for {bad}"
            );
        }
        // UNC and device namespace roots are refused.
        assert_eq!(
            signer
                .sign(Path::new(r"\\server\share"), "index.html", 100)
                .unwrap_err(),
            PreviewGrantError::UnsafeRoot
        );
        assert_eq!(
            signer
                .sign(Path::new(r"\\?\C:\Windows"), "index.html", 100)
                .unwrap_err(),
            PreviewGrantError::UnsafeRoot
        );
    }

    #[test]
    fn forged_menu_with_query_and_hash_keeps_suffix() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let signer = signer();
        let url = signer.sign(dir.path(), "index.html", 100).unwrap();
        let with_suffix = format!("{url}?page=2#top");
        let resolved = signer.verify(&with_suffix, 10).unwrap();
        assert!(resolved.file_url.ends_with("/index.html?page=2#top"));
    }

    #[test]
    fn wrong_host_shapes_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), "ok").unwrap();
        let signer = signer();
        let url = signer.sign(dir.path(), "index.html", 100).unwrap();
        let with_userinfo = url.replacen("witcode-html://", "witcode-html://user@", 1);
        assert_eq!(
            signer.verify(&with_userinfo, 10).unwrap_err(),
            PreviewGrantError::InvalidHost
        );
        let wrong_scheme = url.replacen("witcode-html://", "https://", 1);
        assert_eq!(
            signer.verify(&wrong_scheme, 10).unwrap_err(),
            PreviewGrantError::InvalidUrl
        );
        assert_eq!(
            signer.verify("witcode-html://1.2.3/file", 10).unwrap_err(),
            PreviewGrantError::InvalidHost
        );
    }

    #[cfg(windows)]
    #[test]
    fn case_folded_root_still_signs_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Index.HTML"), "ok").unwrap();
        let signer = signer();
        let url = signer.sign(dir.path(), "Index.HTML", 100).unwrap();
        // Uppercasing the scheme/host must not matter for scheme, signature host is digits/hex.
        let upper_scheme = format!("WITCODE-HTML://{}", &url["witcode-html://".len()..]);
        assert!(signer.verify(&upper_scheme, 10).is_ok());
    }

    #[test]
    fn empty_key_rejected() {
        assert_eq!(
            PreviewGrantSigner::new(b"").unwrap_err(),
            PreviewGrantError::EmptyKey
        );
    }

    #[test]
    fn relative_components_helper() {
        assert_eq!(relative_components("a/b.html"), Some(vec!["a", "b.html"]));
        assert_eq!(relative_components("../b.html"), None);
        assert_eq!(relative_components(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.html"), "secret").unwrap();
        fs::create_dir_all(dir.path().join("site")).unwrap();
        symlink(
            outside.path().join("secret.html"),
            dir.path().join("site/link.html"),
        )
        .unwrap();
        let signer = signer();
        let url = signer
            .sign(&dir.path().join("site"), "link.html", 100)
            .unwrap();
        assert_eq!(
            signer.verify(&url, 10).unwrap_err(),
            PreviewGrantError::OutsideRoot
        );
    }
}
