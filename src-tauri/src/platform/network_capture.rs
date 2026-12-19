//! Bounded network request capture for the resource manager "network" tab.
//!
//! The wire contract is `ui/vendor/witcode/shared/src/networkCapture.ts`. No network observer is
//! wired yet, so the honest snapshot is an empty record list; [`ingest`] is the seam a future
//! producer uses. URLs are sanitized before they are stored: credentials, fragments and query
//! values never leave this module.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde_json::{json, Value};
use uuid::Uuid;

/// Hard record cap. Older records are folded into `dropped`.
pub const NETWORK_CAPTURE_LIMIT: usize = 1_000;
const MAX_BATCH_RECORDS: usize = 100;
const MAX_URL_LEN: usize = 2_048;
const MAX_CAPTURE_ID_LEN: usize = 100;
const INACTIVE_ERROR: &str = "Network capture is inactive";

struct Record {
    id: u64,
    timestamp: u64,
    process_type: &'static str,
    pid: u64,
    method: String,
    url: String,
}

#[derive(Default)]
struct CaptureState {
    active: bool,
    capture_id: String,
    records: VecDeque<Record>,
    dropped: u64,
    next_id: u64,
}

fn state() -> &'static Mutex<CaptureState> {
    static STATE: OnceLock<Mutex<CaptureState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(CaptureState::default()))
}

fn lock() -> MutexGuard<'static, CaptureState> {
    state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Starts capture. Idempotent while active: the same `captureId` is returned.
pub fn start_capture() -> String {
    let mut state = lock();
    if state.active && !state.capture_id.is_empty() {
        return state.capture_id.clone();
    }
    state.active = true;
    state.capture_id = Uuid::new_v4().to_string();
    state.records.clear();
    state.dropped = 0;
    state.next_id = 0;
    state.capture_id.clone()
}

/// Stops capture, clearing all records and marking the capture inactive.
pub fn stop_capture() {
    let mut state = lock();
    state.active = false;
    state.capture_id.clear();
    state.records.clear();
    state.dropped = 0;
    state.next_id = 0;
}

/// Returns `{captureId, records, dropped}` for the active capture.
pub fn get_network_capture_snapshot() -> Result<Value, String> {
    let state = lock();
    if !state.active {
        return Err(INACTIVE_ERROR.to_owned());
    }
    Ok(snapshot_locked(&state))
}

/// Clears the active capture and rotates `captureId` so late producer batches are rejected.
pub fn clear_network_capture() -> Result<Value, String> {
    let mut state = lock();
    if !state.active {
        return Err(INACTIVE_ERROR.to_owned());
    }
    state.capture_id = Uuid::new_v4().to_string();
    state.records.clear();
    state.dropped = 0;
    state.next_id = 0;
    Ok(Value::Null)
}

/// Producer entry point. A batch is validated as a whole; one invalid record rejects the entire
/// batch and leaves the current capture untouched.
///
/// Today no network observer calls this, which is why the real snapshot is empty rather than
/// fabricated. It is kept `pub(crate)` so a future producer in this crate can feed it directly.
#[allow(dead_code)]
pub(crate) fn ingest(batch: &Value) -> Result<(), String> {
    let object = batch
        .as_object()
        .ok_or_else(|| "network capture batch must be an object".to_owned())?;
    let capture_id = object
        .get("captureId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_CAPTURE_ID_LEN)
        .ok_or_else(|| "network capture batch captureId is invalid".to_owned())?;
    let raw_records = object
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| "network capture batch records must be an array".to_owned())?;
    if raw_records.len() > MAX_BATCH_RECORDS {
        return Err(format!(
            "network capture batch exceeds {MAX_BATCH_RECORDS} records"
        ));
    }
    let dropped = object.get("dropped").and_then(Value::as_u64).unwrap_or(0);

    let mut records = Vec::with_capacity(raw_records.len());
    for raw in raw_records {
        records.push(parse_record(raw)?);
    }

    let mut state = lock();
    if !state.active {
        return Err(INACTIVE_ERROR.to_owned());
    }
    if state.capture_id != capture_id {
        return Err("network capture batch captureId does not match the active capture".to_owned());
    }
    state.dropped = state.dropped.saturating_add(dropped);
    for mut record in records {
        state.next_id += 1;
        record.id = state.next_id;
        state.records.push_back(record);
        while state.records.len() > NETWORK_CAPTURE_LIMIT {
            state.records.pop_front();
            state.dropped = state.dropped.saturating_add(1);
        }
    }
    Ok(())
}

fn parse_record(raw: &Value) -> Result<Record, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "network capture record must be an object".to_owned())?;
    let timestamp = object
        .get("timestamp")
        .and_then(Value::as_u64)
        .ok_or_else(|| "network capture record timestamp is invalid".to_owned())?;
    let process_type = match object.get("processType").and_then(Value::as_str) {
        Some("main") => "main",
        Some("host") => "host",
        Some("renderer") => "renderer",
        Some("cli") => "cli",
        _ => return Err("network capture record processType is invalid".to_owned()),
    };
    let pid = object
        .get("pid")
        .and_then(Value::as_u64)
        .ok_or_else(|| "network capture record pid is invalid".to_owned())?;
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= 32)
        .ok_or_else(|| "network capture record method is invalid".to_owned())?;
    let raw_url = object
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "network capture record url is invalid".to_owned())?;
    let url = sanitize_network_capture_url(raw_url)
        .ok_or_else(|| "network capture record url is not http/ws".to_owned())?;
    Ok(Record {
        id: 0,
        timestamp,
        process_type,
        pid,
        method: method.to_owned(),
        url,
    })
}

fn snapshot_locked(state: &CaptureState) -> Value {
    let records: Vec<Value> = state
        .records
        .iter()
        .map(|record| {
            json!({
                "id": record.id,
                "timestamp": record.timestamp,
                "processType": record.process_type,
                "pid": record.pid,
                "method": record.method,
                "url": record.url,
            })
        })
        .collect();
    json!({
        "captureId": state.capture_id,
        "records": records,
        "dropped": state.dropped,
    })
}

/// Mirrors `sanitizeNetworkCaptureUrl` from the shared package: only http/https/ws/wss, no
/// credentials, no fragment, every query value replaced with `[redacted]`, capped at 2048 bytes.
pub(crate) fn sanitize_network_capture_url(value: &str) -> Option<String> {
    let value = value.trim();
    let scheme_end = value.find("://")?;
    let scheme = &value[..scheme_end];
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "ws" | "wss"
    ) {
        return None;
    }

    let rest = &value[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    // Strip userinfo (`user:password@`).
    let host = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    if host.is_empty() || host.starts_with(':') || host.contains(char::is_whitespace) {
        return None;
    }

    let remainder = &rest[authority_end..];
    let without_fragment = remainder.split('#').next().unwrap_or("");
    let (path, query) = match without_fragment.find('?') {
        Some(index) => (
            &without_fragment[..index],
            Some(&without_fragment[index + 1..]),
        ),
        None => (without_fragment, None),
    };

    let mut sanitized = format!("{}://{}", scheme.to_ascii_lowercase(), host);
    sanitized.push_str(path);
    if let Some(query) = query {
        if !query.is_empty() {
            let pairs: Vec<String> = query
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    let key = pair.split('=').next().unwrap_or("");
                    format!("{key}=[redacted]")
                })
                .collect();
            if !pairs.is_empty() {
                sanitized.push('?');
                sanitized.push_str(&pairs.join("&"));
            }
        }
    }
    Some(truncate_utf8(sanitized, MAX_URL_LEN))
}

fn truncate_utf8(mut value: String, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn valid_batch(capture_id: &str, count: usize) -> Value {
        let records: Vec<Value> = (0..count)
            .map(|index| {
                json!({
                    "timestamp": index as u64,
                    "processType": if index % 2 == 0 { "main" } else { "renderer" },
                    "pid": 4242,
                    "method": "GET",
                    "url": "https://user:pass@example.com/api?token=secret&page=2#frag",
                })
            })
            .collect();
        json!({ "captureId": capture_id, "records": records, "dropped": 0 })
    }

    #[test]
    fn sanitize_strips_credentials_fragment_and_query_values() {
        assert_eq!(
            sanitize_network_capture_url(
                "https://user:pass@example.com/a/b?token=abc&page=2#section"
            )
            .unwrap(),
            "https://example.com/a/b?token=[redacted]&page=[redacted]"
        );
        assert_eq!(
            sanitize_network_capture_url("wss://socket.example/stream?key=k").unwrap(),
            "wss://socket.example/stream?key=[redacted]"
        );
        assert_eq!(
            sanitize_network_capture_url("HTTPS://EXAMPLE.COM/path#x").unwrap(),
            "https://EXAMPLE.COM/path"
        );
        assert!(sanitize_network_capture_url("ftp://example.com/file").is_none());
        assert!(sanitize_network_capture_url("file:///tmp/a").is_none());
        assert!(sanitize_network_capture_url("not a url").is_none());
        assert!(sanitize_network_capture_url("http:///missing-host").is_none());
        assert!(sanitize_network_capture_url("http://user:pass@/missing-host").is_none());
    }

    #[test]
    fn sanitize_truncates_to_2048_bytes_on_a_char_boundary() {
        let long = format!("https://example.com/{}", "a".repeat(3_000));
        let sanitized = sanitize_network_capture_url(&long).unwrap();
        assert_eq!(sanitized.len(), MAX_URL_LEN);

        let multibyte = format!("https://example.com/{}", "中".repeat(1_000));
        let sanitized = sanitize_network_capture_url(&multibyte).unwrap();
        assert!(sanitized.len() <= MAX_URL_LEN);
        assert!(sanitized.is_char_boundary(sanitized.len()));
    }

    #[test]
    fn capture_lifecycle_is_bounded_and_clear_rotates_capture_id() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stop_capture();

        assert_eq!(get_network_capture_snapshot().unwrap_err(), INACTIVE_ERROR);
        assert_eq!(clear_network_capture().unwrap_err(), INACTIVE_ERROR);

        let capture_id = start_capture();
        assert_eq!(start_capture(), capture_id);
        let empty = get_network_capture_snapshot().unwrap();
        assert_eq!(empty["captureId"], json!(capture_id));
        assert_eq!(empty["records"], json!([]));
        assert_eq!(empty["dropped"], json!(0));

        // Batches above the 100-record schema limit are rejected without partial ingestion.
        let oversized = valid_batch(&capture_id, MAX_BATCH_RECORDS + 1);
        assert!(ingest(&oversized).is_err());
        assert_eq!(
            get_network_capture_snapshot().unwrap()["records"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        ingest(&valid_batch(&capture_id, 2)).unwrap();
        let snapshot = get_network_capture_snapshot().unwrap();
        assert_eq!(snapshot["records"].as_array().unwrap().len(), 2);
        assert_eq!(
            snapshot["records"][0]["url"],
            json!("https://example.com/api?token=[redacted]&page=[redacted]")
        );
        assert_eq!(snapshot["records"][0]["id"], json!(1u64));

        // 1,100 records: the buffer keeps the newest 1,000 and counts the rest as dropped.
        for _ in 0..11 {
            ingest(&valid_batch(&capture_id, 100)).unwrap();
        }
        let snapshot = get_network_capture_snapshot().unwrap();
        assert_eq!(
            snapshot["records"].as_array().unwrap().len(),
            NETWORK_CAPTURE_LIMIT
        );
        assert_eq!(snapshot["dropped"], json!(102u64));

        // Clear rotates the capture id; the old id's late batch is rejected.
        let old_capture_id = capture_id;
        clear_network_capture().unwrap();
        let cleared = get_network_capture_snapshot().unwrap();
        assert_ne!(cleared["captureId"], json!(old_capture_id));
        assert_eq!(cleared["records"], json!([]));
        assert_eq!(cleared["dropped"], json!(0));
        assert!(ingest(&valid_batch(&old_capture_id, 1)).is_err());
        assert_eq!(
            get_network_capture_snapshot().unwrap()["records"],
            json!([])
        );

        stop_capture();
        assert_eq!(get_network_capture_snapshot().unwrap_err(), INACTIVE_ERROR);
    }

    #[test]
    fn invalid_batch_fields_reject_the_whole_batch() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stop_capture();
        let capture_id = start_capture();

        let mut batch = valid_batch(&capture_id, 1);
        batch["records"][0]["processType"] = json!("worker");
        assert!(ingest(&batch).is_err());

        let mut batch = valid_batch(&capture_id, 1);
        batch["records"][0]["url"] = json!("ftp://example.com/x");
        assert!(ingest(&batch).is_err());

        let mut batch = valid_batch(&capture_id, 1);
        batch["records"][0]["method"] = json!("");
        assert!(ingest(&batch).is_err());

        let mut batch = valid_batch(&capture_id, 1);
        batch["records"][0]["pid"] = json!(-1);
        assert!(ingest(&batch).is_err());

        assert_eq!(
            get_network_capture_snapshot().unwrap()["records"],
            json!([])
        );

        stop_capture();
    }
}
