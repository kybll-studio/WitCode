//! One-time pairing codes for Web remote control.
//!
//! Mirrors opencode's `packages/server/src/pairing.ts`: a code is 16 random bytes encoded as
//! unpadded base64url (22 chars), valid for 5 minutes by default, single-use, and the store has a
//! hard capacity. Expired codes never verify and are purged on every operation. Stopping the
//! controller or changing settings calls [`PairingCodeStore::revoke_all`] so outstanding codes are
//! invalidated immediately.

use std::collections::HashMap;

use getrandom::fill as fill_random;

use crate::security::RemoteLimits;
use crate::token::MAX_UNIX_SECONDS;

/// Bytes of entropy in a pairing code (16 bytes -> 22 base64url chars).
pub const PAIRING_CODE_BYTES: usize = 16;
/// Expected length of an unpadded base64url encoding of 16 bytes.
pub const PAIRING_CODE_LEN: usize = 22;

/// Pairing store configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairingConfig {
    /// Lifetime of a code in seconds (default 300).
    pub ttl_secs: u64,
    /// Maximum number of simultaneously active codes (default 1000).
    pub capacity: usize,
}

impl Default for PairingConfig {
    fn default() -> Self {
        Self {
            ttl_secs: crate::security::DEFAULT_PAIRING_TTL_SECS,
            capacity: crate::security::DEFAULT_MAX_PAIRING_CODES,
        }
    }
}

impl PairingConfig {
    pub fn from_limits(limits: &RemoteLimits) -> Self {
        Self {
            ttl_secs: limits.pairing_ttl_secs,
            capacity: limits.max_pairing_codes,
        }
    }

    pub fn validate(&self) -> Result<(), PairingError> {
        if self.ttl_secs == 0 || self.capacity == 0 {
            return Err(PairingError::InvalidConfig);
        }
        Ok(())
    }
}

/// Errors from pairing code operations.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PairingError {
    #[error("invalid pairing configuration")]
    InvalidConfig,
    #[error("OS random generator failed")]
    RandomUnavailable,
    #[error("pairing code capacity reached")]
    CapacityExceeded,
    #[error("pairing code is invalid or already used")]
    InvalidCode,
    #[error("pairing code expired")]
    Expired,
    #[error("too many failed pairing attempts; try again later")]
    RateLimited,
}

/// Failure rate-limit configuration for [`PairingCodeStore::consume`].
///
/// After `max_failures` failed attempts within `window_secs`, further attempts are rejected with
/// [`PairingError::RateLimited`] until `lockout_secs` have elapsed. A successful consume resets the
/// counter. The first attempt is never delayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimitConfig {
    /// Consecutive failures required to trigger the lockout (default 10).
    pub max_failures: u32,
    /// Sliding window in seconds in which failures are counted (default 60).
    pub window_secs: u64,
    /// Lockout duration in seconds once the threshold is reached (default 60).
    pub lockout_secs: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_failures: 10,
            window_secs: 60,
            lockout_secs: 60,
        }
    }
}

impl RateLimitConfig {
    pub fn validate(&self) -> Result<(), PairingError> {
        if self.max_failures == 0 || self.window_secs == 0 || self.lockout_secs == 0 {
            return Err(PairingError::InvalidConfig);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RateLimitState {
    config: RateLimitConfig,
    failures: u32,
    window_start: u64,
    locked_until: Option<u64>,
}

impl RateLimitState {
    fn new(config: RateLimitConfig) -> Result<Self, PairingError> {
        config.validate()?;
        Ok(Self {
            config,
            failures: 0,
            window_start: 0,
            locked_until: None,
        })
    }

    /// Returns true while the lockout is active; clears it once `now_secs` reaches the deadline.
    fn is_locked(&mut self, now_secs: u64) -> bool {
        match self.locked_until {
            Some(until) if now_secs < until => true,
            Some(_) => {
                self.locked_until = None;
                self.failures = 0;
                false
            }
            None => false,
        }
    }

    fn record_failure(&mut self, now_secs: u64) {
        if self.locked_until.is_some() {
            return;
        }
        if self.failures == 0
            || now_secs >= self.window_start.saturating_add(self.config.window_secs)
        {
            self.window_start = now_secs;
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= self.config.max_failures {
            self.locked_until = Some(now_secs.saturating_add(self.config.lockout_secs));
        }
    }

    fn record_success(&mut self) {
        self.failures = 0;
        self.locked_until = None;
    }
}

/// A freshly issued one-time pairing code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingCode {
    pub code: String,
    pub expires_at: u64,
    pub ttl_secs: u64,
}

/// In-memory store of one-time pairing codes keyed by code string.
#[derive(Clone)]
pub struct PairingCodeStore {
    config: PairingConfig,
    entries: HashMap<String, u64>,
    rate_limit: Option<RateLimitState>,
}

impl std::fmt::Debug for PairingCodeStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingCodeStore")
            .field("config", &self.config)
            .field("active_entries", &self.entries.len())
            .field(
                "rate_limit",
                &self.rate_limit.as_ref().map(|state| state.config),
            )
            .finish()
    }
}

impl PairingCodeStore {
    pub fn new(config: PairingConfig) -> Result<Self, PairingError> {
        Self::new_with_rate_limit(config, RateLimitConfig::default())
    }

    /// Creates a store with an explicit failure rate limit.
    pub fn new_with_rate_limit(
        config: PairingConfig,
        rate_limit: RateLimitConfig,
    ) -> Result<Self, PairingError> {
        config.validate()?;
        let state = RateLimitState::new(rate_limit)?;
        Ok(Self {
            config,
            entries: HashMap::new(),
            rate_limit: Some(state),
        })
    }

    /// Creates a store without built-in failure rate limiting (callers must rate-limit elsewhere).
    pub fn new_without_rate_limit(config: PairingConfig) -> Result<Self, PairingError> {
        config.validate()?;
        Ok(Self {
            config,
            entries: HashMap::new(),
            rate_limit: None,
        })
    }

    pub fn from_limits(limits: &RemoteLimits) -> Result<Self, PairingError> {
        Self::new(PairingConfig::from_limits(limits))
    }

    pub fn config(&self) -> PairingConfig {
        self.config
    }

    /// Active failure rate-limit configuration, if enabled.
    pub fn rate_limit_config(&self) -> Option<RateLimitConfig> {
        self.rate_limit.map(|state| state.config)
    }

    /// Issues a new code at `now_secs`, purging expired codes first. Fails closed when the active
    /// code capacity is reached (no silent eviction of live codes).
    pub fn issue(&mut self, now_secs: u64) -> Result<PairingCode, PairingError> {
        self.purge_expired(now_secs);
        if self.entries.len() >= self.config.capacity {
            return Err(PairingError::CapacityExceeded);
        }
        let expires_at = now_secs
            .checked_add(self.config.ttl_secs)
            .filter(|expiry| *expiry <= MAX_UNIX_SECONDS)
            .ok_or(PairingError::InvalidConfig)?;
        let code = self.generate_unique_code()?;
        self.entries.insert(code.clone(), expires_at);
        Ok(PairingCode {
            code,
            expires_at,
            ttl_secs: self.config.ttl_secs,
        })
    }

    /// Consumes `code` at `now_secs`.
    ///
    /// The code is compared against every active entry in constant time (all entries are scanned
    /// and compared byte-by-byte with no early exit) and the matching entry is removed only after
    /// a match, so a valid code is never burned by a mismatch. A replay fails with
    /// [`PairingError::InvalidCode`]; expired codes are removed and reported as expired. Failed
    /// attempts feed the built-in rate limiter (see [`RateLimitConfig`]).
    pub fn consume(&mut self, code: &str, now_secs: u64) -> Result<(), PairingError> {
        if let Some(state) = self.rate_limit.as_mut() {
            if state.is_locked(now_secs) {
                return Err(PairingError::RateLimited);
            }
        }
        if !is_well_formed_code(code) {
            self.record_failure(now_secs);
            return Err(PairingError::InvalidCode);
        }
        let mut matched: Option<String> = None;
        for stored in self.entries.keys() {
            if constant_time_eq(stored.as_bytes(), code.as_bytes()) {
                matched = Some(stored.clone());
            }
        }
        let Some(matched) = matched else {
            self.record_failure(now_secs);
            return Err(PairingError::InvalidCode);
        };
        let Some(expires_at) = self.entries.remove(&matched) else {
            self.record_failure(now_secs);
            return Err(PairingError::InvalidCode);
        };
        if now_secs >= expires_at {
            self.record_failure(now_secs);
            return Err(PairingError::Expired);
        }
        if let Some(state) = self.rate_limit.as_mut() {
            state.record_success();
        }
        Ok(())
    }

    fn record_failure(&mut self, now_secs: u64) {
        if let Some(state) = self.rate_limit.as_mut() {
            state.record_failure(now_secs);
        }
    }

    /// Removes every outstanding code (stop / settings change / auth lost).
    pub fn revoke_all(&mut self) {
        self.entries.clear();
    }

    /// Number of active (unexpired) codes at `now_secs`, purging expired ones.
    pub fn active_count(&mut self, now_secs: u64) -> usize {
        self.purge_expired(now_secs);
        self.entries.len()
    }

    fn purge_expired(&mut self, now_secs: u64) {
        self.entries.retain(|_, expires_at| now_secs < *expires_at);
    }

    fn generate_unique_code(&self) -> Result<String, PairingError> {
        for _ in 0..8 {
            let code = generate_pairing_code()?;
            if !self.entries.contains_key(&code) {
                return Ok(code);
            }
        }
        Err(PairingError::RandomUnavailable)
    }
}

/// Generates a fresh 16-byte base64url pairing code.
pub fn generate_pairing_code() -> Result<String, PairingError> {
    use base64::Engine as _;
    let mut buf = [0u8; PAIRING_CODE_BYTES];
    fill_random(&mut buf).map_err(|_| PairingError::RandomUnavailable)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf))
}

fn is_well_formed_code(code: &str) -> bool {
    code.len() == PAIRING_CODE_LEN
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Constant-time byte comparison: inspects every byte up to the longer length before folding the
/// length check into the result, so mismatches never short-circuit.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_match = a.len() == b.len();
    let max_len = a.len().max(b.len());
    let mut diff = 0u8;
    for index in 0..max_len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        diff |= left ^ right;
    }
    len_match && diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(capacity: usize, ttl_secs: u64) -> PairingCodeStore {
        PairingCodeStore::new(PairingConfig { ttl_secs, capacity }).unwrap()
    }

    #[test]
    fn issued_code_has_contract_shape_and_ttl() {
        let mut store = store(10, 300);
        let issued = store.issue(1_000).unwrap();
        assert_eq!(issued.code.len(), PAIRING_CODE_LEN);
        assert!(issued
            .code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_eq!(issued.ttl_secs, 300);
        assert_eq!(issued.expires_at, 1_300);
        assert_eq!(store.active_count(1_000), 1);
    }

    #[test]
    fn code_is_single_use() {
        let mut store = store(10, 300);
        let issued = store.issue(1_000).unwrap();
        store.consume(&issued.code, 1_001).unwrap();
        assert_eq!(
            store.consume(&issued.code, 1_001).unwrap_err(),
            PairingError::InvalidCode
        );
        assert_eq!(store.active_count(1_001), 0);
    }

    #[test]
    fn code_expires_at_exclusive_boundary_and_is_purged() {
        let mut store = store(10, 300);
        let issued = store.issue(1_000).unwrap();
        assert_eq!(
            store.consume(&issued.code, 1_300).unwrap_err(),
            PairingError::Expired
        );
        // Expired code was removed: a second attempt is simply unknown.
        assert_eq!(
            store.consume(&issued.code, 1_301).unwrap_err(),
            PairingError::InvalidCode
        );
        let first = store.issue(2_000).unwrap();
        assert!(store.consume(&first.code, 2_299).is_ok());
        let second = store.issue(2_000).unwrap();
        assert_eq!(store.active_count(2_299), 1);
        assert_eq!(
            store.consume(&second.code, 2_300).unwrap_err(),
            PairingError::Expired
        );
        assert_eq!(store.active_count(2_301), 0);
    }

    #[test]
    fn capacity_limit_is_enforced_and_freed_by_consume_or_expiry() {
        let mut store = store(2, 300);
        let a = store.issue(1_000).unwrap();
        let b = store.issue(1_000).unwrap();
        assert_ne!(a.code, b.code);
        assert_eq!(
            store.issue(1_000).unwrap_err(),
            PairingError::CapacityExceeded
        );
        // Consuming frees a slot.
        store.consume(&a.code, 1_001).unwrap();
        let c = store.issue(1_002).unwrap();
        assert_eq!(store.active_count(1_002), 2);
        // Expiry frees slots too.
        assert_eq!(
            store.issue(1_002).unwrap_err(),
            PairingError::CapacityExceeded
        );
        let d = store.issue(1_500).unwrap();
        assert_ne!(c.code, d.code);
        assert_eq!(store.active_count(1_500), 1);
    }

    #[test]
    fn malformed_codes_are_rejected_without_consuming() {
        let mut store = store(10, 300);
        let issued = store.issue(1_000).unwrap();
        for bad in [
            "",
            "short",
            "!!!!!!!!!!!!!!!!!!!!!!",
            "AAAAAAAAAAAAAAAAAAAAA=",
            "AAAAAAAAAAAAAAAAAAAAAAA",
            " AAAAAAAAAAAAAAAAAAAAA",
        ] {
            assert_eq!(
                store.consume(bad, 1_001).unwrap_err(),
                PairingError::InvalidCode,
                "{bad:?}"
            );
        }
        // The real code is still valid.
        assert_eq!(store.active_count(1_001), 1);
        store.consume(&issued.code, 1_001).unwrap();
    }

    #[test]
    fn revoke_all_invalidates_pending_codes() {
        let mut store = store(10, 300);
        let issued = store.issue(1_000).unwrap();
        store.revoke_all();
        assert_eq!(store.active_count(1_000), 0);
        assert_eq!(
            store.consume(&issued.code, 1_001).unwrap_err(),
            PairingError::InvalidCode
        );
    }

    #[test]
    fn invalid_config_and_ttl_overflow_are_rejected() {
        assert_eq!(
            PairingCodeStore::new(PairingConfig {
                ttl_secs: 0,
                capacity: 1
            })
            .unwrap_err(),
            PairingError::InvalidConfig
        );
        assert_eq!(
            PairingCodeStore::new(PairingConfig {
                ttl_secs: 1,
                capacity: 0
            })
            .unwrap_err(),
            PairingError::InvalidConfig
        );
        let mut store = store(1, 300);
        assert_eq!(
            store.issue(MAX_UNIX_SECONDS - 100).unwrap_err(),
            PairingError::InvalidConfig
        );
    }

    #[test]
    fn from_limits_mirrors_remote_limits() {
        let limits = RemoteLimits {
            max_pairing_codes: 3,
            pairing_ttl_secs: 42,
            ..RemoteLimits::default()
        };
        let mut store = PairingCodeStore::from_limits(&limits).unwrap();
        let code = store.issue(100).unwrap();
        assert_eq!(code.expires_at, 142);
        assert_eq!(store.config().capacity, 3);
    }

    #[test]
    fn well_formed_mismatches_do_not_consume_the_real_code() {
        let mut store = store(10, 300);
        let issued = store.issue(1_000).unwrap();
        // Well-formed code that differs only in the final character and a fully different code.
        let mut last_changed = issued.code.clone().into_bytes();
        let last = last_changed.len() - 1;
        last_changed[last] = if last_changed[last] == b'A' {
            b'B'
        } else {
            b'A'
        };
        let last_changed = String::from_utf8(last_changed).unwrap();
        for wrong in [last_changed.as_str(), "BBBBBBBBBBBBBBBBBBBBBB"] {
            assert_eq!(
                store.consume(wrong, 1_001).unwrap_err(),
                PairingError::InvalidCode,
                "{wrong}"
            );
        }
        assert_eq!(store.active_count(1_001), 1);
        store.consume(&issued.code, 1_002).unwrap();
        assert_eq!(
            store.consume(&issued.code, 1_002).unwrap_err(),
            PairingError::InvalidCode
        );
    }

    #[test]
    fn rate_limit_blocks_after_threshold_and_recovers_after_lockout() {
        let mut store = PairingCodeStore::new_with_rate_limit(
            PairingConfig {
                ttl_secs: 300,
                capacity: 10,
            },
            RateLimitConfig {
                max_failures: 3,
                window_secs: 60,
                lockout_secs: 30,
            },
        )
        .unwrap();
        let issued = store.issue(1_000).unwrap();
        // A valid code is accepted on the first attempt (limiter never delays the first try).
        store.consume(&issued.code, 1_001).unwrap();
        let issued = store.issue(1_000).unwrap();
        for attempt in 0..3 {
            assert_eq!(
                store
                    .consume("BBBBBBBBBBBBBBBBBBBBBB", 1_002 + attempt)
                    .unwrap_err(),
                PairingError::InvalidCode
            );
        }
        // Threshold reached: even the real code is refused during the lockout.
        assert_eq!(
            store.consume(&issued.code, 1_010).unwrap_err(),
            PairingError::RateLimited
        );
        assert_eq!(store.active_count(1_010), 1);
        // Lockout ends at 1002 + 2 + 30 = 1034 (inclusive boundary accepts).
        assert_eq!(
            store.consume(&issued.code, 1_033).unwrap_err(),
            PairingError::RateLimited
        );
        store.consume(&issued.code, 1_034).unwrap();
    }

    #[test]
    fn rate_limit_window_resets_and_success_resets_counter() {
        let mut store = PairingCodeStore::new_with_rate_limit(
            PairingConfig {
                ttl_secs: 300,
                capacity: 10,
            },
            RateLimitConfig {
                max_failures: 3,
                window_secs: 60,
                lockout_secs: 10,
            },
        )
        .unwrap();
        let code = store.issue(100).unwrap();
        // Two failures, then a success: counter resets.
        assert_eq!(
            store.consume("BBBBBBBBBBBBBBBBBBBBBB", 200).unwrap_err(),
            PairingError::InvalidCode
        );
        assert_eq!(
            store.consume("CCCCCCCCCCCCCCCCCCCCCC", 201).unwrap_err(),
            PairingError::InvalidCode
        );
        store.consume(&code.code, 202).unwrap();
        // After success, two more failures do not lock (counter was reset).
        let code2 = store.issue(300).unwrap();
        assert_eq!(
            store.consume("BBBBBBBBBBBBBBBBBBBBBB", 301).unwrap_err(),
            PairingError::InvalidCode
        );
        assert_eq!(
            store.consume("CCCCCCCCCCCCCCCCCCCCCC", 302).unwrap_err(),
            PairingError::InvalidCode
        );
        store.consume(&code2.code, 303).unwrap();

        // Failures spread across a window boundary do not accumulate to a lock.
        let code3 = store.issue(400).unwrap();
        assert_eq!(
            store.consume("BBBBBBBBBBBBBBBBBBBBBB", 401).unwrap_err(),
            PairingError::InvalidCode
        );
        assert_eq!(
            store.consume("CCCCCCCCCCCCCCCCCCCCCC", 402).unwrap_err(),
            PairingError::InvalidCode
        );
        // 462 is >= 401 + 60: window reset, so this is the first failure of a new window.
        assert_eq!(
            store.consume("DDDDDDDDDDDDDDDDDDDDDD", 462).unwrap_err(),
            PairingError::InvalidCode
        );
        store.consume(&code3.code, 463).unwrap();
    }

    #[test]
    fn rate_limit_can_be_disabled_and_rejects_invalid_config() {
        let mut unlimited =
            PairingCodeStore::new_without_rate_limit(PairingConfig::default()).unwrap();
        assert!(unlimited.rate_limit_config().is_none());
        let code = unlimited.issue(1_000).unwrap();
        for attempt in 0..12 {
            assert_eq!(
                unlimited
                    .consume("BBBBBBBBBBBBBBBBBBBBBB", 1_001 + attempt)
                    .unwrap_err(),
                PairingError::InvalidCode
            );
        }
        unlimited.consume(&code.code, 1_100).unwrap();

        assert_eq!(
            PairingCodeStore::new_with_rate_limit(
                PairingConfig::default(),
                RateLimitConfig {
                    max_failures: 0,
                    ..RateLimitConfig::default()
                }
            )
            .unwrap_err(),
            PairingError::InvalidConfig
        );
        let default_store = store(10, 300);
        assert_eq!(
            default_store.rate_limit_config(),
            Some(RateLimitConfig::default())
        );
    }
}
