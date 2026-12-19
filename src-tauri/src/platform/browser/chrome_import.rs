//! Real Chrome data import: Windows App-Bound (v20) cookies through an elevated helper and real
//! LocalStorage key/value import via a temporary browser profile + CDP.
//!
//! Security boundaries:
//! - The elevated helper is only spawned when the caller explicitly opts in
//!   (`allow_elevated_chrome_decryption`). UAC cancellation / failure is surfaced as an error; we
//!   never silently retry or inject ciphertext as a cookie value.
//! - Helper protocol is a one-shot stdio exchange with a single line in / single line out; the
//!   returned master key is held in a stack array for the shortest possible time and never logged
//!   or returned over IPC. Outside Windows the helper is never spawned.
//! - LocalStorage values are read from a *copy* of Chrome's leveldb through a short-lived,
//!   headless browser instance over CDP; the live profile is never modified. Origins are validated
//!   with the same allowlist used for site permissions; a live embedded guest is required for
//!   injection. No value, key or profile path appears in result payloads or logs.
//!
//! Only counts/status codes cross the IPC boundary.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};

use super::chrome_crypto;
use super::SharedSession;

const CDP_SET_COOKIE_TIMEOUT: Duration = Duration::from_secs(5);
const CDP_STORAGE_TIMEOUT: Duration = Duration::from_secs(10);
const HELPER_PROCESS_TIMEOUT: Duration = Duration::from_secs(90);
const HELPER_PROTOCOL: &str = "WITCODE_BROWSER_IMPORT_V1";
const MAX_COOKIE_DB_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LEVELDB_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LOCAL_STORAGE_ENTRIES: usize = 10_000;

struct RawCookie {
    host_key: String,
    name: String,
    value: String,
    encrypted_value: Vec<u8>,
    path: String,
    expires_utc: i64,
    is_secure: bool,
    is_httponly: bool,
    same_site: Option<&'static str>,
}

enum CookieReadError {
    Missing,
    Code(&'static str),
}

#[derive(Debug)]
enum CookieValueError {
    AppBound,
    Unsupported,
    Failed,
}

#[derive(Default)]
struct LocalStateInfo {
    os_crypt_encrypted_key: Option<String>,
    app_bound_encrypted_key: Option<String>,
    chrome_executable_path: Option<String>,
    last_used: Option<String>,
    profile_dirs: Vec<String>,
}

/// Entry point used by BrowserManager::import_chrome_browser_data.
pub(super) fn import_chrome_browser_data(
    session: &SharedSession,
    active_guest: Option<&str>,
    allow_elevated_chrome_decryption: bool,
) -> Value {
    let profile = match discover_chrome_profile() {
        Ok(profile) => profile,
        Err(code) => return failure_result(code),
    };
    import_chrome_browser_data_from_profile(
        &profile,
        session,
        active_guest,
        allow_elevated_chrome_decryption,
    )
}

/// Imports from an already-resolved Chrome profile directory (split from profile discovery so
/// unit tests can exercise the import pipeline without mutating process environment).
pub(super) fn import_chrome_browser_data_from_profile(
    profile: &Path,
    session: &SharedSession,
    active_guest: Option<&str>,
    allow_elevated_chrome_decryption: bool,
) -> Value {
    // Chrome stores `Local State` (os_crypt key + profile metadata) in the User Data root,
    // i.e. the parent of the profile directory (`Default`, `Profile 1`, ...).
    let local_state = match profile.parent().map(|parent| parent.join("Local State")) {
        Some(parent_state) if parent_state.is_file() => read_local_state(&parent_state),
        _ => read_local_state(&profile.join("Local State")),
    };
    let decrypt_key = match local_state.os_crypt_encrypted_key.as_deref() {
        Some(raw) => unwrap_os_crypt_key(raw).ok(),
        None => None,
    };

    // The App-Bound master key is only requested if the caller opted in AND at least one v20
    // cookie exists. A zeroed array is held for the whole import so the helper is spawned once.
    let mut app_bound_key = [0u8; 32];
    let mut app_bound_key_ready = false;

    let mut issues: BTreeSet<&'static str> = BTreeSet::new();
    let mut cookies_imported = 0u32;
    let mut cookies_skipped = 0u32;
    let mut cookies_failed = 0u32;
    let mut cookie_error: Option<&'static str> = None;

    match read_chrome_cookies(profile) {
        Ok(cookies) => {
            if cookies.is_empty() {
                // Fresh profile without cookies: nothing to import.
            } else if let Some(guest_key) = active_guest {
                let needs_app_bound = cookies.iter().any(|cookie| {
                    cookie.encrypted_value.starts_with(b"v20")
                        && !cookie.name.is_empty()
                        && !cookie.name.contains('\0')
                });
                if needs_app_bound && allow_elevated_chrome_decryption {
                    match request_app_bound_master_key(&local_state, profile) {
                        Ok(key) => {
                            app_bound_key = key;
                            app_bound_key_ready = true;
                        }
                        Err(code) => {
                            issues.insert(code);
                            if cookie_error.is_none() {
                                cookie_error = Some(code);
                            }
                        }
                    }
                }
                for cookie in &cookies {
                    if cookie.name.is_empty() || cookie.name.contains('\0') {
                        cookies_skipped += 1;
                        continue;
                    }
                    let value = match resolve_cookie_value(
                        cookie,
                        decrypt_key.as_ref(),
                        if app_bound_key_ready {
                            Some(&app_bound_key)
                        } else {
                            None
                        },
                        allow_elevated_chrome_decryption,
                    ) {
                        Ok(value) => value,
                        Err(CookieValueError::AppBound) => {
                            cookies_failed += 1;
                            issues.insert(if allow_elevated_chrome_decryption {
                                "chrome_cookie_app_bound_decryption_failed"
                            } else {
                                "chrome_cookie_elevation_required"
                            });
                            continue;
                        }
                        Err(CookieValueError::Unsupported) => {
                            cookies_failed += 1;
                            issues.insert("chrome_cookie_protection_unsupported");
                            continue;
                        }
                        Err(CookieValueError::Failed) => {
                            cookies_failed += 1;
                            continue;
                        }
                    };
                    match inject_cookie(session, guest_key, cookie, &value) {
                        Ok(()) => cookies_imported += 1,
                        Err(()) => cookies_failed += 1,
                    }
                }
            } else {
                // A live embedded guest is required to inject cookies; fail closed and report.
                cookies_skipped = cookies.len() as u32;
                cookie_error = Some("chrome_browser_data_import_unavailable");
            }
        }
        Err(CookieReadError::Missing) => {}
        Err(CookieReadError::Code(code)) => {
            issues.insert(code);
            cookie_error = Some(code);
        }
    }
    // Wipe the helper-derived key immediately after cookie processing.
    app_bound_key.fill(0);

    let local_storage = import_local_storage(profile, session, active_guest);
    let mut local_storage_error = local_storage.error;
    if local_storage.origins_failed > 0 && local_storage_error.is_none() {
        local_storage_error = Some("chrome_local_storage_import_failed");
    }
    if let Some(error) = local_storage_error {
        issues.insert(error);
    }

    // Only surface a cookie error when no cookie was imported and none was merely skipped
    // because no live guest exists (the guest-unavailable error is explicit in cookie_error).
    let mut top_error = cookie_error;
    if top_error.is_none() && cookies_imported == 0 && cookies_failed > 0 && cookies_skipped == 0 {
        top_error = if issues.contains("chrome_cookie_app_bound_decryption_failed") {
            Some("chrome_cookie_app_bound_decryption_failed")
        } else if issues.contains("chrome_cookie_elevation_required") {
            Some("chrome_cookie_elevation_required")
        } else if issues.contains("chrome_cookie_protection_unsupported") {
            Some("chrome_cookie_protection_unsupported")
        } else {
            Some("chrome_cookie_access_denied")
        };
    }
    if top_error.is_none() && local_storage_error.is_some() {
        top_error = local_storage_error;
    }

    let mut result = json!({
        "success": top_error.is_none(),
        "cookies": {
            "imported": cookies_imported,
            "skipped": cookies_skipped,
            "failed": cookies_failed
        },
        "localStorage": {
            "originsImported": local_storage.origins_imported,
            "entriesImported": local_storage.entries_imported,
            "originsSkipped": local_storage.origins_skipped,
            "originsFailed": local_storage.origins_failed
        }
    });
    if !issues.is_empty() {
        result["issues"] = json!(issues.iter().copied().collect::<Vec<_>>());
    }
    if let Some(error) = top_error {
        result["error"] = json!(error);
    }
    result
}

fn failure_result(code: &'static str) -> Value {
    json!({
        "success": false,
        "error": code,
        "cookies": { "imported": 0, "skipped": 0, "failed": 0 },
        "localStorage": {
            "originsImported": 0,
            "entriesImported": 0,
            "originsSkipped": 0,
            "originsFailed": 0
        }
    })
}

fn resolve_cookie_value(
    cookie: &RawCookie,
    key: Option<&[u8; 32]>,
    app_bound_key: Option<&[u8; 32]>,
    allow_elevated_chrome_decryption: bool,
) -> Result<String, CookieValueError> {
    if cookie.encrypted_value.is_empty() {
        return Ok(cookie.value.clone());
    }
    let encrypted = &cookie.encrypted_value;
    if encrypted.starts_with(b"v20") {
        // v20 values can only be decrypted with the master key returned by the elevated helper.
        // Without opt-in or a successful handshake we fail closed; never inject ciphertext.
        if !allow_elevated_chrome_decryption {
            return Err(CookieValueError::AppBound);
        }
        let Some(key) = app_bound_key else {
            return Err(CookieValueError::AppBound);
        };
        let plain = chrome_crypto::decrypt_v20_cookie_value(key, encrypted)
            .ok_or(CookieValueError::Failed)?;
        let plain = strip_host_hash_prefix(plain, &cookie.host_key);
        return String::from_utf8(plain).map_err(|_| CookieValueError::Failed);
    }
    if encrypted.starts_with(b"v10") || encrypted.starts_with(b"v11") {
        let Some(key) = key else {
            return Err(CookieValueError::Unsupported);
        };
        let plain = decrypt_chrome_cookie_value(key, &cookie.host_key, encrypted)
            .ok_or(CookieValueError::Failed)?;
        return String::from_utf8(plain).map_err(|_| CookieValueError::Failed);
    }
    // Unknown protection prefix: never inject ciphertext as a cookie value.
    Err(CookieValueError::Unsupported)
}

fn decrypt_chrome_cookie_value(
    key: &[u8; 32],
    host_key: &str,
    encrypted: &[u8],
) -> Option<Vec<u8>> {
    // Format: 3-byte version prefix + 12-byte nonce + ciphertext + 16-byte tag.
    if encrypted.len() < 3 + 12 + 16 {
        return None;
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&encrypted[3..15]);
    let body = &encrypted[15..];
    let ciphertext = &body[..body.len() - 16];
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&body[body.len() - 16..]);
    let plain = chrome_crypto::aes256_gcm_decrypt(key, &nonce, ciphertext, &tag)?;
    Some(strip_host_hash_prefix(plain, host_key))
}

/// Chrome cookies schema v24 prepends SHA-256(host_key) to the plaintext. Strip it only when it
/// actually matches the cookie's own host key, so pre-v24 values pass through unchanged.
fn strip_host_hash_prefix(plain: Vec<u8>, host_key: &str) -> Vec<u8> {
    if plain.len() > 32 {
        let expected = chrome_crypto::sha256(host_key.as_bytes());
        if plain[..32] == expected[..] {
            return plain[32..].to_vec();
        }
    }
    plain
}

fn inject_cookie(
    session: &SharedSession,
    guest_key: &str,
    cookie: &RawCookie,
    value: &str,
) -> Result<(), ()> {
    if cookie.name.is_empty()
        || cookie.name.contains('\0')
        || cookie.host_key.is_empty()
        || cookie.host_key.contains('\0')
    {
        return Err(());
    }
    let mut params = serde_json::Map::new();
    params.insert("name".to_owned(), json!(cookie.name.clone()));
    params.insert("value".to_owned(), json!(value));
    params.insert("domain".to_owned(), json!(cookie.host_key.clone()));
    params.insert(
        "path".to_owned(),
        json!(if cookie.path.is_empty() {
            "/"
        } else {
            cookie.path.as_str()
        }),
    );
    params.insert("secure".to_owned(), json!(cookie.is_secure));
    params.insert("httpOnly".to_owned(), json!(cookie.is_httponly));
    if let Some(same_site) = cookie.same_site {
        params.insert("sameSite".to_owned(), json!(same_site));
    }
    if cookie.expires_utc > 0 {
        // Chrome epoch is microseconds since 1601-01-01 UTC.
        let unix_seconds = cookie.expires_utc / 1_000_000 - 11_644_473_600;
        if unix_seconds > 0 {
            params.insert("expires".to_owned(), json!(unix_seconds));
        }
    }
    let response = session
        .cdp_call(
            guest_key,
            "Network.setCookie",
            &Value::Object(params).to_string(),
            CDP_SET_COOKIE_TIMEOUT,
        )
        .map_err(|_| ())?;
    if response.trim().is_empty() {
        return Ok(());
    }
    match serde_json::from_str::<Value>(&response) {
        Ok(Value::Object(map)) => {
            if map.get("success").and_then(Value::as_bool) == Some(false)
                || map.get("error").is_some_and(|value| !value.is_null())
            {
                return Err(());
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

// ---- profile discovery ----------------------------------------------------------------------

fn chrome_user_data_dir() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    let dir = PathBuf::from(local_app_data)
        .join("Google")
        .join("Chrome")
        .join("User Data");
    dir.is_dir().then_some(dir)
}

fn safe_profile_dir_name(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed == "." || trimmed == ".." {
        return None;
    }
    if trimmed
        .chars()
        .any(|ch| ch == '/' || ch == '\\' || ch == ':' || ch == '\0' || ch.is_control())
    {
        return None;
    }
    Some(trimmed)
}

fn is_profile_candidate(dir: &Path) -> bool {
    dir.is_dir()
        && (dir.join("Cookies").is_file() || dir.join("Local Storage").join("leveldb").is_dir())
}

fn read_local_state(path: &Path) -> LocalStateInfo {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return LocalStateInfo::default(),
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
        return LocalStateInfo::default();
    };
    LocalStateInfo {
        os_crypt_encrypted_key: root
            .pointer("/os_crypt/encrypted_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
        app_bound_encrypted_key: root
            .pointer("/os_crypt/app_bound_encryption_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
        chrome_executable_path: root
            .pointer("/browser/executable_path")
            .and_then(Value::as_str)
            .map(str::to_owned),
        last_used: root
            .pointer("/profile/last_used")
            .and_then(Value::as_str)
            .map(str::to_owned),
        profile_dirs: root
            .pointer("/profile/info_cache")
            .and_then(Value::as_object)
            .map(|cache| cache.keys().cloned().collect())
            .unwrap_or_default(),
    }
}

fn discover_chrome_profile() -> Result<PathBuf, &'static str> {
    let user_data = chrome_user_data_dir().ok_or("chrome_profile_not_found")?;
    discover_chrome_profile_in(&user_data)
}

fn discover_chrome_profile_in(user_data: &Path) -> Result<PathBuf, &'static str> {
    if !user_data.is_dir() {
        return Err("chrome_profile_not_found");
    }
    let state = read_local_state(&user_data.join("Local State"));
    if let Some(name) = state.last_used.as_deref().and_then(safe_profile_dir_name) {
        let dir = user_data.join(name);
        if is_profile_candidate(&dir) {
            return Ok(dir);
        }
    }
    let mut cache_candidates: Vec<PathBuf> = Vec::new();
    for name in &state.profile_dirs {
        let Some(name) = safe_profile_dir_name(name) else {
            continue;
        };
        let dir = user_data.join(name);
        if is_profile_candidate(&dir) && !cache_candidates.contains(&dir) {
            cache_candidates.push(dir);
        }
    }
    match cache_candidates.len() {
        0 => {}
        1 => return Ok(cache_candidates.remove(0)),
        _ => return Err("chrome_profile_ambiguous"),
    }
    let mut scanned: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(user_data) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if safe_profile_dir_name(name).is_none() {
                continue;
            }
            let dir = entry.path();
            if is_profile_candidate(&dir) && !scanned.contains(&dir) {
                scanned.push(dir);
            }
        }
    }
    match scanned.len() {
        1 => Ok(scanned.remove(0)),
        0 => Err("chrome_profile_not_found"),
        _ => Err("chrome_profile_ambiguous"),
    }
}

// ---- LocalStorage import --------------------------------------------------------------------

struct LocalStorageOutcome {
    origins_imported: u32,
    entries_imported: u32,
    origins_skipped: u32,
    origins_failed: u32,
    error: Option<&'static str>,
}

/// Reads real localStorage key/value pairs from a temporary copy of Chrome's leveldb by starting
/// a short-lived browser instance with CDP, then injects them into the live embedded guest.
/// The live Chrome profile is never opened by the browser we spawn.
fn import_local_storage(
    profile: &Path,
    session: &SharedSession,
    active_guest: Option<&str>,
) -> LocalStorageOutcome {
    let leveldb = profile.join("Local Storage").join("leveldb");
    if !leveldb.is_dir() {
        return LocalStorageOutcome {
            origins_imported: 0,
            entries_imported: 0,
            origins_skipped: 0,
            origins_failed: 0,
            error: None,
        };
    }
    let origins = scan_local_storage_origins(&leveldb);
    let Some(guest_key) = active_guest else {
        // Preserve the existing guest restriction: never store localStorage without a live guest.
        return LocalStorageOutcome {
            origins_imported: 0,
            entries_imported: 0,
            origins_skipped: origins.len() as u32,
            origins_failed: 0,
            error: Some("chrome_browser_data_import_unavailable"),
        };
    };
    if origins.is_empty() {
        return LocalStorageOutcome {
            origins_imported: 0,
            entries_imported: 0,
            origins_skipped: 0,
            origins_failed: 0,
            error: None,
        };
    }

    #[cfg(windows)]
    {
        match read_local_storage_via_cdp(&leveldb, &origins) {
            Ok(entries) => {
                let mut imported_origins = BTreeSet::new();
                let mut entries_imported = 0u32;
                let mut injection_failed = false;
                for (origin, key, value) in &entries {
                    match inject_local_storage_item(session, guest_key, origin, key, value) {
                        Ok(()) => {
                            imported_origins.insert(origin.as_str());
                            entries_imported += 1;
                        }
                        Err(()) => {
                            injection_failed = true;
                            break;
                        }
                    }
                }
                let origins_imported = imported_origins.len() as u32;
                LocalStorageOutcome {
                    origins_imported,
                    entries_imported,
                    origins_skipped: 0,
                    origins_failed: u32::from(injection_failed),
                    error: None,
                }
            }
            Err(error) => LocalStorageOutcome {
                origins_imported: 0,
                entries_imported: 0,
                origins_skipped: 0,
                origins_failed: 1,
                error: Some(error),
            },
        }
    }
    #[cfg(not(windows))]
    {
        let _ = session;
        let _ = guest_key;
        LocalStorageOutcome {
            origins_imported: 0,
            entries_imported: 0,
            origins_skipped: origins.len() as u32,
            origins_failed: 0,
            error: Some("chrome_local_storage_import_failed"),
        }
    }
}

fn inject_local_storage_item(
    session: &SharedSession,
    guest_key: &str,
    origin: &str,
    key: &str,
    value: &str,
) -> Result<(), ()> {
    let params = json!({
        "storageId": { "securityOrigin": origin, "isLocalStorage": true },
        "key": key,
        "value": value,
    })
    .to_string();
    let response = session
        .cdp_call(
            guest_key,
            "DOMStorage.setDOMStorageItem",
            &params,
            CDP_STORAGE_TIMEOUT,
        )
        .map_err(|_| ())?;
    if response.trim().is_empty() {
        return Ok(());
    }
    match serde_json::from_str::<Value>(&response) {
        Ok(Value::Object(map)) if map.get("error").is_some_and(|value| !value.is_null()) => Err(()),
        _ => Ok(()),
    }
}

fn scan_local_storage_origins(leveldb: &Path) -> Vec<String> {
    let mut origins = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(leveldb) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let extension = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if extension != "log" && extension != "ldb" && extension != "sst" {
                continue;
            }
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            if metadata.len() > MAX_LEVELDB_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            collect_meta_origins(&bytes, &mut origins);
        }
    }
    origins.into_iter().collect()
}

fn collect_meta_origins(bytes: &[u8], origins: &mut BTreeSet<String>) {
    const NEEDLE: &[u8] = b"META:";
    let mut cursor = 0usize;
    while cursor + NEEDLE.len() <= bytes.len() {
        let Some(offset) = bytes[cursor..]
            .windows(NEEDLE.len())
            .position(|window| window == NEEDLE)
        else {
            break;
        };
        let start = cursor + offset + NEEDLE.len();
        let mut end = start;
        while end < bytes.len() {
            let byte = bytes[end];
            if (0x21..=0x7e).contains(&byte) {
                end += 1;
            } else {
                break;
            }
        }
        if end > start {
            if let Ok(text) = std::str::from_utf8(&bytes[start..end]) {
                if text.starts_with("http://") || text.starts_with("https://") {
                    if let Ok(normalized) =
                        witcode_browser::permissions::validate_site_permission_origin(text)
                    {
                        origins.insert(normalized);
                    }
                }
            }
        }
        cursor = start;
    }
}

// ---- cookie database read -------------------------------------------------------------------

fn read_chrome_cookies(profile_dir: &Path) -> Result<Vec<RawCookie>, CookieReadError> {
    let cookies_path = profile_dir.join("Cookies");
    if !cookies_path.is_file() {
        return Err(CookieReadError::Missing);
    }
    let metadata = std::fs::metadata(&cookies_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            CookieReadError::Code("chrome_cookie_access_denied")
        } else {
            CookieReadError::Code("chrome_profile_locked")
        }
    })?;
    if metadata.len() > MAX_COOKIE_DB_BYTES {
        return Err(CookieReadError::Code("chrome_data_import_failed"));
    }
    // Copy the database (and WAL if present) to a private temp file so a running Chrome lock
    // never blocks us and our reads never touch the live profile.
    let temp_path = std::env::temp_dir().join(format!(
        "witcode-chrome-cookies-{}.db",
        uuid::Uuid::new_v4()
    ));
    struct TempCleanup(Vec<PathBuf>);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let mut cleanup = TempCleanup(vec![temp_path.clone()]);
    std::fs::copy(&cookies_path, &temp_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            CookieReadError::Code("chrome_cookie_access_denied")
        } else {
            CookieReadError::Code("chrome_profile_locked")
        }
    })?;
    let wal_path = profile_dir.join("Cookies-wal");
    if wal_path.is_file() {
        let temp_wal = PathBuf::from(format!("{}-wal", temp_path.to_string_lossy()));
        if std::fs::copy(&wal_path, &temp_wal).is_ok() {
            cleanup.0.push(temp_wal);
        }
    }
    let cookies = read_cookies_sqlite(&temp_path)?;
    drop(cleanup);
    Ok(cookies)
}

#[cfg(windows)]
fn read_cookies_sqlite(path: &Path) -> Result<Vec<RawCookie>, CookieReadError> {
    sqlite::query_cookies(path)
}

#[cfg(not(windows))]
fn read_cookies_sqlite(_path: &Path) -> Result<Vec<RawCookie>, CookieReadError> {
    Err(CookieReadError::Code("chrome_import_not_supported"))
}

// ---- DPAPI key unwrap -----------------------------------------------------------------------

#[cfg(windows)]
fn dpapi_unprotect(data: &[u8]) -> Result<Vec<u8>, ()> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};

    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).map_err(|_| ())?,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(&input, None, None, None, None, 0, &mut output).map_err(|_| ())?;
        let plain = if output.pbData.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec()
        };
        if !output.pbData.is_null() {
            let _ = LocalFree(Some(HLOCAL(output.pbData.cast::<std::ffi::c_void>())));
        }
        Ok(plain)
    }
}

#[cfg(windows)]
fn unwrap_os_crypt_key(raw_base64: &str) -> Result<[u8; 32], ()> {
    use base64::Engine as _;

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw_base64.trim())
        .map_err(|_| ())?;
    // Chrome prefixes the DPAPI-protected key with the ASCII string "DPAPI".
    if !decoded.starts_with(b"DPAPI") {
        return Err(());
    }
    let plain = dpapi_unprotect(&decoded[5..])?;
    if plain.len() != 32 {
        return Err(());
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&plain);
    Ok(key)
}

#[cfg(not(windows))]
fn unwrap_os_crypt_key(_raw_base64: &str) -> Result<[u8; 32], ()> {
    Err(())
}

// ---- App-Bound helper client ---------------------------------------------------------------

/// Stable helper error codes. Never include OS error text, paths or key material in results.
fn helper_executable_path() -> Option<PathBuf> {
    const NAME: &str = "witcode-browser-import-helper.exe";
    if let Some(path) = std::env::var_os("WITCODE_BROWSER_IMPORT_HELPER_PATH") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join(NAME), dir.join("resources").join(NAME)]
        .into_iter()
        .find(|candidate| candidate.is_file())
}

/// Ask the helper for the App-Bound master key. Called at most once per import, only when the
/// caller explicitly opted in and v20 cookies were found. The helper binary is resolved from the
/// install directory (or an explicit env override for development); no download, no auto-elevation
/// and no retry on UAC cancellation.
#[cfg(windows)]
fn request_app_bound_master_key(
    local_state: &LocalStateInfo,
    profile: &Path,
) -> Result<[u8; 32], &'static str> {
    use std::io::{BufRead, BufReader, Write};

    let Some(encoded_key) = local_state.app_bound_encrypted_key.as_deref() else {
        return Err("chrome_cookie_app_bound_unavailable");
    };
    let Some(helper) = helper_executable_path() else {
        return Err("chrome_cookie_helper_not_found");
    };
    let chrome_exe =
        find_chrome_executable(profile).ok_or("chrome_cookie_app_bound_unavailable")?;
    let key_bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded_key.trim())
        .map_err(|_| "chrome_cookie_app_bound_unavailable")?;
    if key_bytes.is_empty() || key_bytes.len() > 65_536 {
        return Err("chrome_cookie_app_bound_unavailable");
    }
    let chrome_path = chrome_exe
        .to_str()
        .ok_or("chrome_cookie_app_bound_unavailable")?
        .as_bytes();
    let request = format!(
        "{}\t{}\t{}",
        HELPER_PROTOCOL,
        base64::engine::general_purpose::STANDARD.encode(&key_bytes),
        base64::engine::general_purpose::STANDARD.encode(chrome_path)
    );

    let mut helper_command = Command::new(&helper);
    helper_command
        .arg("--broker")
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: the helper is a console-subsystem exe; without this
        // flag spawning it from the GUI host opens a visible console window.
        helper_command.creation_flags(0x0800_0000);
    }
    let mut child = helper_command
        .spawn()
        .map_err(|_| "chrome_cookie_helper_not_found")?;

    let mut stdin = child.stdin.take().ok_or("chrome_cookie_helper_not_found")?;
    stdin
        .write_all(request.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .map_err(|_| "chrome_cookie_app_bound_decryption_failed")?;
    drop(stdin);
    let stdout = child
        .stdout
        .take()
        .ok_or("chrome_cookie_helper_not_found")?;

    // Read on a worker so the host can enforce the deadline and kill the helper (and its UAC
    // chain) on timeout. The helper has its own watchdog; this is the outer safety net.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let parsed = reader
            .read_line(&mut line)
            .map_err(|_| "chrome_cookie_app_bound_decryption_failed")
            .and_then(|_| parse_helper_response(&line));
        let _ = tx.send(parsed);
    });
    let outcome = rx.recv_timeout(HELPER_PROCESS_TIMEOUT).map_err(|_| {
        let _ = child.kill();
        "chrome_cookie_app_bound_decryption_failed"
    })?;
    let _ = child.wait();
    outcome
}

#[cfg(not(windows))]
fn request_app_bound_master_key(
    _local_state: &LocalStateInfo,
    _profile: &Path,
) -> Result<[u8; 32], &'static str> {
    Err("chrome_cookie_app_bound_unavailable")
}

/// Parse one helper protocol line. Exposed as a plain function so error mapping can be unit tested
/// without spawning a process. The key bytes are copied into a 32-byte array and the source line
/// is dropped by the caller.
fn parse_helper_response(line: &str) -> Result<[u8; 32], &'static str> {
    let line = line.trim_end_matches(['\r', '\n']);
    let mut fields = line.split('\t');
    if fields.next() != Some(HELPER_PROTOCOL) {
        return Err("chrome_cookie_helper_invalid_response");
    }
    match fields.next() {
        Some("OK") => {
            let Some(encoded_key) = fields.next() else {
                return Err("chrome_cookie_helper_invalid_response");
            };
            if fields.next().is_some() {
                return Err("chrome_cookie_helper_invalid_response");
            }
            let key = base64::engine::general_purpose::STANDARD
                .decode(encoded_key)
                .map_err(|_| "chrome_cookie_helper_invalid_response")?;
            if key.len() != 32 {
                return Err("chrome_cookie_helper_invalid_response");
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&key);
            Ok(out)
        }
        Some("ERR") => match fields.next() {
            // UAC cancellation is a terminal user decision: never retry or degrade silently.
            Some("elevation_cancelled") | Some("elevation_failed") => {
                Err("chrome_cookie_elevation_required")
            }
            Some("validation_failed")
            | Some("unsupported_key")
            | Some("cng_failed")
            | Some("decryption_failed")
            | Some("service_failed")
            | Some("service_channel_failed") => Err("chrome_cookie_app_bound_decryption_failed"),
            _ => Err("chrome_cookie_helper_invalid_response"),
        },
        _ => Err("chrome_cookie_helper_invalid_response"),
    }
}

#[cfg(windows)]
fn find_chrome_executable(profile: &Path) -> Option<PathBuf> {
    // Chrome stores its executable path in Local State; fall back to the standard install
    // locations. Only absolute .exe paths under Program Files are accepted by the helper.
    let user_data = profile.parent()?;
    let state = read_local_state(&user_data.join("Local State"));
    if let Some(path) = state.chrome_executable_path.as_deref() {
        let path = PathBuf::from(path);
        if path.is_absolute()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Some(path);
        }
    }
    let program_files = std::env::var_os("ProgramFiles")?;
    let candidates = [
        PathBuf::from(&program_files)
            .join("Google")
            .join("Chrome")
            .join("Application")
            .join("chrome.exe"),
        PathBuf::from(&program_files)
            .join("Google")
            .join("Chromebeta")
            .join("Application")
            .join("chrome.exe"),
    ];
    candidates.into_iter().find(|path| path.is_file())
}

#[cfg(not(windows))]
fn find_chrome_executable(_profile: &Path) -> Option<PathBuf> {
    None
}

// ---- LocalStorage CDP reader ---------------------------------------------------------------

type StorageEntries = Vec<(String, String, String)>;

#[cfg(windows)]
fn read_local_storage_via_cdp(
    leveldb: &Path,
    origins: &[String],
) -> Result<StorageEntries, &'static str> {
    let chrome = find_chrome_executable(leveldb).ok_or("chrome_local_storage_import_failed")?;
    let temp_root =
        std::env::temp_dir().join(format!("witcode-chrome-ls-{}", uuid::Uuid::new_v4()));
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _temp_guard = TempDirGuard(temp_root.clone());

    let profile_dir = temp_root.join("Default").join("Local Storage");
    std::fs::create_dir_all(profile_dir.join("leveldb").parent().unwrap())
        .map_err(|_| "chrome_local_storage_import_failed")?;
    copy_dir_recursive(leveldb, &profile_dir.join("leveldb"))
        .map_err(|_| "chrome_local_storage_import_failed")?;

    // Pick a free loopback port, then let Chrome bind it. `--no-first-run` and `--disable-extensions`
    // keep the temporary instance isolated; it never sees the real Chrome profile.
    let port = reserve_loopback_port().ok_or("chrome_local_storage_import_failed")?;
    let mut chrome_command = Command::new(&chrome);
    chrome_command
        .args([
            "--headless=new",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-sync",
            "--remote-allow-origins=*",
        ])
        .arg(format!("--user-data-dir={}", temp_root.display()))
        .arg(format!("--remote-debugging-port={}", port))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: keep the temporary headless browser consoleless.
        chrome_command.creation_flags(0x0800_0000);
    }
    let child = chrome_command
        .spawn()
        .map_err(|_| "chrome_local_storage_import_failed")?;
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child_guard = ChildGuard(child);

    let endpoint = format!("http://127.0.0.1:{}/json/list", port);
    let mut targets: Vec<Value> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if let Ok(response) = http_get_loopback(&endpoint) {
            if let Ok(value) = serde_json::from_str::<Value>(&response) {
                if let Some(array) = value.as_array() {
                    targets = array.clone();
                    if targets
                        .iter()
                        .any(|target| target.get("type").and_then(Value::as_str) == Some("page"))
                    {
                        break;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let ws_url = targets
        .iter()
        .find(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        .and_then(|target| target.get("webSocketDebuggerUrl"))
        .and_then(Value::as_str)
        .ok_or("chrome_local_storage_import_failed")?;
    let mut client = WsClient::connect(ws_url).map_err(|_| "chrome_local_storage_import_failed")?;
    client
        .call("DOMStorage.enable", &json!({}))
        .map_err(|_| "chrome_local_storage_import_failed")?;

    let mut entries = Vec::new();
    for origin in origins {
        let params = json!({
            "storageId": { "securityOrigin": origin, "isLocalStorage": true },
        });
        let response = client
            .call("DOMStorage.getDOMStorageItems", &params)
            .map_err(|_| "chrome_local_storage_import_failed")?;
        let Some(items) = response
            .pointer("/result/entries")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for item in items {
            let Some(pair) = item.as_array() else {
                continue;
            };
            if pair.len() != 2 {
                continue;
            }
            let (Some(key), Some(value)) = (pair[0].as_str(), pair[1].as_str()) else {
                continue;
            };
            if key.is_empty() || key.contains('\0') || value.contains('\0') {
                continue;
            }
            entries.push((origin.clone(), key.to_owned(), value.to_owned()));
            if entries.len() >= MAX_LOCAL_STORAGE_ENTRIES {
                return Ok(entries);
            }
        }
    }
    drop(client);
    drop(child_guard);
    Ok(entries)
}

#[cfg(windows)]
fn copy_dir_recursive(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn reserve_loopback_port() -> Option<u16> {
    use std::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    drop(listener);
    Some(port)
}

#[cfg(windows)]
fn http_get_loopback(url: &str) -> std::io::Result<String> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;

    let rest = url
        .strip_prefix("http://")
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port_str) = authority.split_once(':').unwrap_or((authority, "80"));
    let port: u16 = port_str
        .parse()
        .map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let mut stream = TcpStream::connect((host, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    write!(
        stream,
        "GET /{path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )?;
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    if !status.contains(" 200 ") {
        return Err(std::io::ErrorKind::Other.into());
    }
    let mut body = String::new();
    reader.read_to_string(&mut body)?;
    Ok(body)
}

/// Minimal RFC 6455 client for loopback CDP. Only handles unmasked server text frames with
/// payloads up to 8 MiB; larger responses are rejected rather than truncated.
#[cfg(windows)]
struct WsClient {
    stream: std::net::TcpStream,
    next_id: u64,
}

#[cfg(windows)]
impl WsClient {
    fn connect(url: &str) -> std::io::Result<Self> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpStream;

        let rest = url
            .strip_prefix("ws://")
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port_str) = authority.split_once(':').unwrap_or((authority, "80"));
        let port: u16 = port_str
            .parse()
            .map_err(|_| std::io::ErrorKind::InvalidInput)?;
        let mut stream = TcpStream::connect((host, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        let key_bytes = rand_u64()
            .to_le_bytes()
            .into_iter()
            .chain(rand_u64().to_le_bytes())
            .collect::<Vec<u8>>();
        let key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
        write!(
            stream,
            "GET /{path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut status = String::new();
        reader.read_line(&mut status)?;
        if !status.contains(" 101 ") {
            return Err(std::io::ErrorKind::Other.into());
        }
        loop {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        Ok(Self { stream, next_id: 0 })
    }

    fn call(&mut self, method: &str, params: &Value) -> Result<Value, ()> {
        use std::io::Write;

        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let message = json!({ "id": id, "method": method, "params": params }).to_string();
        let bytes = message.as_bytes();
        // RFC 6455: all client frames MUST be masked.
        let mask = rand_u64().to_le_bytes();
        let len = bytes.len();
        let mut frame = vec![0x81];
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            bytes
                .iter()
                .zip(mask.iter().cycle())
                .map(|(byte, mask)| byte ^ mask),
        );
        self.stream.write_all(&frame).map_err(|_| ())?;

        loop {
            let response = self.read_text_frame()?;
            let value: Value = serde_json::from_str(&response).map_err(|_| ())?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(value);
            }
        }
    }

    fn read_text_frame(&mut self) -> Result<String, ()> {
        use std::io::Read;
        let mut header = [0u8; 2];
        self.stream.read_exact(&mut header).map_err(|_| ())?;
        if header[0] & 0x0f != 0x01 || header[1] & 0x80 != 0 {
            return Err(());
        }
        let mut len = (header[1] & 0x7f) as usize;
        if len == 126 {
            let mut bytes = [0u8; 2];
            self.stream.read_exact(&mut bytes).map_err(|_| ())?;
            len = u16::from_be_bytes(bytes) as usize;
        } else if len == 127 {
            let mut bytes = [0u8; 8];
            self.stream.read_exact(&mut bytes).map_err(|_| ())?;
            len = u64::from_be_bytes(bytes) as usize;
        }
        if len > 8 * 1024 * 1024 {
            return Err(());
        }
        let mut payload = vec![0u8; len];
        self.stream.read_exact(&mut payload).map_err(|_| ())?;
        String::from_utf8(payload).map_err(|_| ())
    }
}

#[cfg(windows)]
fn rand_u64() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

// ---- sqlite through winsqlite3.dll ----------------------------------------------------------

#[cfg(windows)]
mod sqlite {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::path::Path;

    use windows::core::{PCSTR, PCWSTR};
    use windows::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    use super::{CookieReadError, RawCookie};

    type Sqlite = *mut c_void;
    type Stmt = *mut c_void;

    type OpenV2 = unsafe extern "C" fn(*const c_char, *mut Sqlite, c_int, *const c_char) -> c_int;
    type PrepareV2 =
        unsafe extern "C" fn(Sqlite, *const c_char, c_int, *mut Stmt, *mut *const c_char) -> c_int;
    type Step = unsafe extern "C" fn(Stmt) -> c_int;
    type Finalize = unsafe extern "C" fn(Stmt) -> c_int;
    type Close = unsafe extern "C" fn(Sqlite) -> c_int;
    type ColumnText = unsafe extern "C" fn(Stmt, c_int) -> *const u8;
    type ColumnBlob = unsafe extern "C" fn(Stmt, c_int) -> *const c_void;
    type ColumnBytes = unsafe extern "C" fn(Stmt, c_int) -> c_int;
    type ColumnInt64 = unsafe extern "C" fn(Stmt, c_int) -> i64;

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;

    struct ModuleGuard(HMODULE);

    impl Drop for ModuleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }

    struct DbGuard {
        db: Sqlite,
        close: Close,
    }

    impl Drop for DbGuard {
        fn drop(&mut self) {
            if !self.db.is_null() {
                unsafe {
                    let _ = (self.close)(self.db);
                }
            }
        }
    }

    struct StmtGuard {
        stmt: Stmt,
        finalize: Finalize,
    }

    impl Drop for StmtGuard {
        fn drop(&mut self) {
            if !self.stmt.is_null() {
                unsafe {
                    let _ = (self.finalize)(self.stmt);
                }
            }
        }
    }

    unsafe fn load_proc<T: Copy>(
        module: HMODULE,
        name: &'static [u8],
    ) -> Result<T, CookieReadError> {
        let Some(proc) = GetProcAddress(module, PCSTR(name.as_ptr())) else {
            return Err(CookieReadError::Code("chrome_data_import_failed"));
        };
        Ok(std::mem::transmute_copy(&proc))
    }

    pub(super) fn query_cookies(path: &Path) -> Result<Vec<RawCookie>, CookieReadError> {
        let wide_library: Vec<u16> = "winsqlite3.dll"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let module = unsafe { LoadLibraryW(PCWSTR(wide_library.as_ptr())) }
            .map_err(|_| CookieReadError::Code("chrome_data_import_failed"))?;
        let _module_guard = ModuleGuard(module);
        let path_text = path
            .to_str()
            .ok_or(CookieReadError::Code("chrome_data_import_failed"))?;
        let filename = CString::new(path_text)
            .map_err(|_| CookieReadError::Code("chrome_data_import_failed"))?;
        let sql = CString::new(
            "SELECT host_key, name, value, encrypted_value, path, expires_utc, is_secure, is_httponly, samesite FROM cookies",
        )
        .map_err(|_| CookieReadError::Code("chrome_data_import_failed"))?;
        unsafe {
            let open_v2: OpenV2 = load_proc(module, b"sqlite3_open_v2\0")?;
            let prepare_v2: PrepareV2 = load_proc(module, b"sqlite3_prepare_v2\0")?;
            let step: Step = load_proc(module, b"sqlite3_step\0")?;
            let finalize: Finalize = load_proc(module, b"sqlite3_finalize\0")?;
            let close: Close = load_proc(module, b"sqlite3_close\0")?;
            let column_text: ColumnText = load_proc(module, b"sqlite3_column_text\0")?;
            let column_blob: ColumnBlob = load_proc(module, b"sqlite3_column_blob\0")?;
            let column_bytes: ColumnBytes = load_proc(module, b"sqlite3_column_bytes\0")?;
            let column_int64: ColumnInt64 = load_proc(module, b"sqlite3_column_int64\0")?;

            let mut db: Sqlite = std::ptr::null_mut();
            let open_code = open_v2(
                filename.as_ptr(),
                &mut db,
                SQLITE_OPEN_READONLY,
                std::ptr::null(),
            );
            let db_guard = DbGuard { db, close };
            if open_code != SQLITE_OK || db_guard.db.is_null() {
                return Err(CookieReadError::Code("chrome_profile_locked"));
            }

            let mut stmt: Stmt = std::ptr::null_mut();
            let prepare_code = prepare_v2(
                db_guard.db,
                sql.as_ptr(),
                -1,
                &mut stmt,
                std::ptr::null_mut(),
            );
            let stmt_guard = StmtGuard { stmt, finalize };
            if prepare_code != SQLITE_OK || stmt_guard.stmt.is_null() {
                return Err(CookieReadError::Code("chrome_data_import_failed"));
            }

            let read_text = |index: c_int| -> String {
                let ptr = column_text(stmt_guard.stmt, index);
                let len = column_bytes(stmt_guard.stmt, index);
                if ptr.is_null() || len <= 0 {
                    return String::new();
                }
                let slice = std::slice::from_raw_parts(ptr, len as usize);
                String::from_utf8_lossy(slice).into_owned()
            };
            let read_blob = |index: c_int| -> Vec<u8> {
                let ptr = column_blob(stmt_guard.stmt, index);
                let len = column_bytes(stmt_guard.stmt, index);
                if ptr.is_null() || len <= 0 {
                    return Vec::new();
                }
                std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize).to_vec()
            };

            let mut cookies = Vec::new();
            loop {
                let code = step(stmt_guard.stmt);
                if code == SQLITE_DONE {
                    break;
                }
                if code != SQLITE_ROW {
                    return Err(CookieReadError::Code("chrome_profile_locked"));
                }
                let host_key = read_text(0);
                let name = read_text(1);
                let value = read_text(2);
                let encrypted_value = read_blob(3);
                let cookie_path = read_text(4);
                let expires_utc = column_int64(stmt_guard.stmt, 5);
                let is_secure = column_int64(stmt_guard.stmt, 6) != 0;
                let is_httponly = column_int64(stmt_guard.stmt, 7) != 0;
                let same_site_raw = column_int64(stmt_guard.stmt, 8);
                let same_site = match same_site_raw {
                    0 => Some("None"),
                    1 => Some("Lax"),
                    2 => Some("Strict"),
                    _ => None,
                };
                cookies.push(RawCookie {
                    host_key,
                    name,
                    value,
                    encrypted_value,
                    path: cookie_path,
                    expires_utc,
                    is_secure,
                    is_httponly,
                    same_site,
                });
            }
            Ok(cookies)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        chrome_crypto, collect_meta_origins, decrypt_chrome_cookie_value,
        discover_chrome_profile_in, parse_helper_response, resolve_cookie_value,
        scan_local_storage_origins, CookieValueError, RawCookie,
    };
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    fn temp_user_data(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witcode-chrome-profile-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_cookie_profile(user_data: &Path, profile: &str) {
        let dir = user_data.join(profile);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cookies"), b"not-a-real-db").unwrap();
    }

    fn raw_cookie(encrypted_value: Vec<u8>) -> RawCookie {
        RawCookie {
            host_key: ".example.com".to_owned(),
            name: "sid".to_owned(),
            value: String::new(),
            encrypted_value,
            path: "/".to_owned(),
            expires_utc: 0,
            is_secure: true,
            is_httponly: true,
            same_site: None,
        }
    }

    fn v10_cookie(key: &[u8; 32], nonce: &[u8; 12], plain: &[u8]) -> Vec<u8> {
        let (ciphertext, tag) = chrome_crypto::aes256_gcm_encrypt(key, nonce, plain);
        let mut encrypted = b"v10".to_vec();
        encrypted.extend_from_slice(nonce);
        encrypted.extend_from_slice(&ciphertext);
        encrypted.extend_from_slice(&tag);
        encrypted
    }

    #[test]
    fn meta_origin_scan_collects_valid_origins_only() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x00\x01META:https://example.com");
        bytes.extend_from_slice(b"\x00_https://example.com\x00key");
        bytes.extend_from_slice(b"junkMETA:http://localhost:5173\x01");
        bytes.extend_from_slice(b"META:not-a-url\x00META:javascript:alert(1)\x00");
        let mut origins = BTreeSet::new();
        collect_meta_origins(&bytes, &mut origins);
        let collected: Vec<&str> = origins.iter().map(String::as_str).collect();
        assert!(collected.contains(&"https://example.com"));
        assert!(collected.contains(&"http://localhost:5173"));
        assert!(collected
            .iter()
            .all(|origin| origin.starts_with("http://") || origin.starts_with("https://")));
    }

    #[test]
    fn profile_discovery_handles_missing_unique_ambiguous_and_local_state() {
        let missing = temp_user_data("missing");
        assert_eq!(
            discover_chrome_profile_in(&missing).unwrap_err(),
            "chrome_profile_not_found"
        );
        assert_eq!(
            discover_chrome_profile_in(&missing.join("does-not-exist")).unwrap_err(),
            "chrome_profile_not_found"
        );
        let _ = std::fs::remove_dir_all(&missing);

        // Single profile containing Local Storage/leveldb is discovered by directory scan.
        let unique = temp_user_data("unique");
        let default_dir = unique.join("Default");
        std::fs::create_dir_all(default_dir.join("Local Storage").join("leveldb")).unwrap();
        assert_eq!(discover_chrome_profile_in(&unique).unwrap(), default_dir);

        // A second candidate makes the directory scan ambiguous.
        write_cookie_profile(&unique, "Profile 1");
        assert_eq!(
            discover_chrome_profile_in(&unique).unwrap_err(),
            "chrome_profile_ambiguous"
        );

        // Local State profile.last_used wins even when multiple candidates exist; unsafe names
        // are ignored.
        std::fs::write(
            unique.join("Local State"),
            r#"{"profile":{"last_used":"Profile 1","info_cache":{"Profile 1":{},"Default":{}}}}"#,
        )
        .unwrap();
        assert_eq!(
            discover_chrome_profile_in(&unique).unwrap(),
            unique.join("Profile 1")
        );
        std::fs::write(
            unique.join("Local State"),
            r#"{"profile":{"last_used":"../escape","info_cache":{"Default":{},"..":{},"bad/name":{}}}}"#,
        )
        .unwrap();
        assert_eq!(discover_chrome_profile_in(&unique).unwrap(), default_dir);
        let _ = std::fs::remove_dir_all(&unique);
    }

    #[test]
    fn helper_response_parser_validates_key_and_error_codes() {
        use base64::Engine as _;
        let key = [0x5au8; 32];
        let encoded = base64::engine::general_purpose::STANDARD.encode(key);
        let ok = format!("WITCODE_BROWSER_IMPORT_V1\tOK\t{encoded}");
        assert_eq!(parse_helper_response(&ok).unwrap(), key);
        assert_eq!(parse_helper_response(&format!("{ok}\r\n")).unwrap(), key);

        assert_eq!(
            parse_helper_response("WITCODE_BROWSER_IMPORT_V1\tERR\televation_cancelled")
                .unwrap_err(),
            "chrome_cookie_elevation_required"
        );
        assert_eq!(
            parse_helper_response("WITCODE_BROWSER_IMPORT_V1\tERR\tvalidation_failed").unwrap_err(),
            "chrome_cookie_app_bound_decryption_failed"
        );
        // Wrong protocol, truncated OK, bad base64, wrong key length, unknown error code.
        for bad in [
            "OTHER\tOK\tAAAA",
            "WITCODE_BROWSER_IMPORT_V1\tOK",
            "WITCODE_BROWSER_IMPORT_V1\tOK\t!!!",
            &format!(
                "WITCODE_BROWSER_IMPORT_V1\tOK\t{}",
                base64::engine::general_purpose::STANDARD.encode([0u8; 16])
            ),
            "WITCODE_BROWSER_IMPORT_V1\tERR\tsome_unexpected_os_error_with_path",
            "WITCODE_BROWSER_IMPORT_V1",
        ] {
            assert_eq!(
                parse_helper_response(bad).unwrap_err(),
                "chrome_cookie_helper_invalid_response",
                "unexpectedly accepted {bad}"
            );
        }
    }

    #[test]
    fn v20_cookie_is_decrypted_only_with_helper_key() {
        let key = [0x77u8; 32];
        let bad_key = [0x78u8; 32];
        let nonce = [0x33u8; 12];
        let (ciphertext, tag) = chrome_crypto::aes256_gcm_encrypt(&key, &nonce, b"v20-value");
        let mut encrypted = b"v20".to_vec();
        encrypted.extend_from_slice(&nonce);
        encrypted.extend_from_slice(&ciphertext);
        encrypted.extend_from_slice(&tag);
        let cookie = raw_cookie(encrypted);
        assert_eq!(
            resolve_cookie_value(&cookie, None, Some(&key), true).unwrap(),
            "v20-value"
        );
        // No opt-in or no key means fail closed; never pass through ciphertext.
        assert!(matches!(
            resolve_cookie_value(&cookie, None, Some(&key), false),
            Err(CookieValueError::AppBound)
        ));
        assert!(matches!(
            resolve_cookie_value(&cookie, None, None, true),
            Err(CookieValueError::AppBound)
        ));
        assert!(matches!(
            resolve_cookie_value(&cookie, None, Some(&bad_key), true),
            Err(CookieValueError::Failed)
        ));
    }

    #[test]
    fn local_storage_origin_scan_reads_leveldb_files() {
        let dir = temp_user_data("local-storage");
        let leveldb = dir.join("Local Storage").join("leveldb");
        std::fs::create_dir_all(&leveldb).unwrap();
        std::fs::write(
            leveldb.join("000003.log"),
            b"\x00\x01META:https://example.com\x00_https://example.com\x00key\x00value",
        )
        .unwrap();
        std::fs::write(
            leveldb.join("MANIFEST-000001"),
            b"META:https://not-a-leveldb-file.example",
        )
        .unwrap();
        let origins = scan_local_storage_origins(&leveldb);
        assert_eq!(origins, vec!["https://example.com".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cookie_values_decrypt_and_strip_host_hash_only_when_matching() {
        let key = [7u8; 32];
        let nonce = [9u8; 12];
        let host = ".example.com";
        let mut hashed_plain = chrome_crypto::sha256(host.as_bytes()).to_vec();
        hashed_plain.extend_from_slice(b"cookie-value");
        let cookie = raw_cookie(v10_cookie(&key, &nonce, &hashed_plain));
        assert_eq!(
            resolve_cookie_value(&cookie, Some(&key), None, true).unwrap(),
            "cookie-value"
        );
        assert_eq!(
            decrypt_chrome_cookie_value(&key, host, &cookie.encrypted_value).unwrap(),
            b"cookie-value"
        );

        // Pre-v24 plaintext without the host hash passes through unchanged.
        let legacy = raw_cookie(v10_cookie(&key, &nonce, b"legacy-value"));
        assert_eq!(
            resolve_cookie_value(&legacy, Some(&key), None, true).unwrap(),
            "legacy-value"
        );
        // A hash for a different host is not stripped.
        let other_host_hash = {
            let mut plain = chrome_crypto::sha256(b".other.example").to_vec();
            plain.extend_from_slice(b"x");
            plain
        };
        assert_eq!(
            decrypt_chrome_cookie_value(&key, host, &v10_cookie(&key, &nonce, &other_host_hash))
                .unwrap()
                .len(),
            33
        );

        // Tampered ciphertext, plain values, missing key, App-Bound and unknown prefixes.
        let mut tampered = raw_cookie(v10_cookie(&key, &nonce, &hashed_plain));
        let last = tampered.encrypted_value.len() - 1;
        tampered.encrypted_value[last] ^= 1;
        assert!(matches!(
            resolve_cookie_value(&tampered, Some(&key), None, true),
            Err(CookieValueError::Failed)
        ));
        let plain = RawCookie {
            value: "plain-value".to_owned(),
            encrypted_value: Vec::new(),
            ..raw_cookie(Vec::new())
        };
        assert_eq!(
            resolve_cookie_value(&plain, None, None, true).unwrap(),
            "plain-value"
        );
        assert!(matches!(
            resolve_cookie_value(&cookie, None, None, true),
            Err(CookieValueError::Unsupported)
        ));
        assert!(matches!(
            resolve_cookie_value(
                &raw_cookie(b"v20-app-bound".to_vec()),
                Some(&key),
                None,
                true
            ),
            Err(CookieValueError::AppBound)
        ));
        assert!(matches!(
            resolve_cookie_value(&raw_cookie(b"v99-unknown".to_vec()), Some(&key), None, true),
            Err(CookieValueError::Unsupported)
        ));
        assert!(decrypt_chrome_cookie_value(&key, host, b"v10short").is_none());
    }
}
