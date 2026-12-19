//! JWT expiration parsing mirroring shared `resolveJwtExpiration`.

use base64::Engine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JwtExpiration {
    Valid { expires_at: i64 },
    Expired { expires_at: i64 },
    Unknown,
}

const DEFAULT_CLOCK_SKEW_MS: i64 = 30_000;

pub fn resolve_jwt_expiration(token: &str, now_ms: i64) -> JwtExpiration {
    resolve_jwt_expiration_with_skew(token, now_ms, DEFAULT_CLOCK_SKEW_MS)
}

pub fn resolve_jwt_expiration_with_skew(
    token: &str,
    now_ms: i64,
    clock_skew_ms: i64,
) -> JwtExpiration {
    let Some(payload_segment) = token.split('.').nth(1) else {
        return JwtExpiration::Unknown;
    };
    let normalized = payload_segment.replace('-', "+").replace('_', "/");
    let padded_len = normalized.len().div_ceil(4) * 4;
    let mut padded = normalized;
    while padded.len() < padded_len {
        padded.push('=');
    }
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(padded) else {
        return JwtExpiration::Unknown;
    };
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&decoded) else {
        return JwtExpiration::Unknown;
    };
    let Some(exp) = payload.get("exp").and_then(serde_json::Value::as_f64) else {
        return JwtExpiration::Unknown;
    };
    if !exp.is_finite() || exp <= 0.0 {
        return JwtExpiration::Unknown;
    }
    let expires_at = (exp * 1000.0) as i64;
    if now_ms.saturating_add(clock_skew_ms.max(0)) >= expires_at {
        JwtExpiration::Expired { expires_at }
    } else {
        JwtExpiration::Valid { expires_at }
    }
}
