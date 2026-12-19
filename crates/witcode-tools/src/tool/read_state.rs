//! Read-before-write file state tracking.
//! Ported from `core/src/tool/read-file-state.ts`.

use crate::paths::{current_flavor, normalize_tool_path_for_comparison};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct ReadFileStateEntry {
    pub path: String,
    pub requested_path: Option<String>,
    pub content: Option<String>,
    pub content_sha256: Option<String>,
    pub offset: Option<u64>,
    pub limit: Option<u64>,
    pub is_partial_view: bool,
    pub read_at: DateTime<Utc>,
    pub source_tool: Option<String>,
    pub revision_id: Option<String>,
    pub mtime_ms: Option<u64>,
    pub size_bytes: Option<u64>,
}

pub type ReadFileStateMap = HashMap<String, ReadFileStateEntry>;

pub fn create_read_file_state_path_key(file_path: &str) -> String {
    normalize_tool_path_for_comparison(file_path, current_flavor())
}

/// Replace the file's latest state entry (latest view wins).
pub fn set_read_file_state_entry(state: &mut ReadFileStateMap, entry: ReadFileStateEntry) {
    let key = create_read_file_state_path_key(&entry.path);
    state.insert(key, entry);
}

pub fn requested_path_field(requested_path: Option<&str>, path: &str) -> Option<String> {
    requested_path
        .filter(|requested| *requested != path)
        .map(str::to_string)
}

pub fn find_latest_read_file_state<'a>(
    state: &'a ReadFileStateMap,
    file_path: &str,
) -> Option<&'a ReadFileStateEntry> {
    state.get(&create_read_file_state_path_key(file_path))
}

pub fn normalize_read_file_state_mtime_ms(mtime_ms: Option<f64>) -> Option<u64> {
    let value = mtime_ms?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some(value.floor() as u64)
}

/// sha256 over UTF-16LE code units (matching upstream JS string hashing).
pub fn hash_read_file_state_content(content: &str) -> String {
    let mut hasher = Sha256::new();
    let mut buffer = Vec::with_capacity(content.len() * 2);
    for unit in content.encode_utf16() {
        buffer.extend_from_slice(&unit.to_le_bytes());
    }
    hasher.update(&buffer);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn read_file_state_content_matches(entry: &ReadFileStateEntry, content: &str) -> bool {
    if let Some(recorded) = &entry.content {
        return recorded == content;
    }
    entry.content_sha256.as_deref() == Some(hash_read_file_state_content(content).as_str())
}

pub fn revision_id(mtime_ms: u64, size_bytes: u64) -> String {
    format!("mtime:{mtime_ms}:size:{size_bytes}")
}

/// Detect line endings of a file's content: CRLF when CRLF count > LF count.
pub fn detect_line_endings(content: &str) -> &'static str {
    let bytes = content.as_bytes();
    let mut crlf = 0usize;
    let mut lf = 0usize;
    for index in 0..bytes.len() {
        if bytes[index] != b'\n' {
            continue;
        }
        if index > 0 && bytes[index - 1] == b'\r' {
            crlf += 1;
        } else {
            lf += 1;
        }
    }
    if crlf > lf {
        "CRLF"
    } else {
        "LF"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_is_utf16le_sha256() {
        // sha256 of UTF-16LE bytes for "hi": 68 00 69 00
        let expected = {
            let mut hasher = Sha256::new();
            hasher.update([0x68, 0x00, 0x69, 0x00]);
            let digest = hasher.finalize();
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        assert_eq!(hash_read_file_state_content("hi"), expected);
        // Lone surrogate differences are distinguishable because UTF-16 units are hashed.
        assert_ne!(
            hash_read_file_state_content("\u{1F600}"),
            hash_read_file_state_content("\u{FFFD}")
        );
    }

    #[test]
    fn state_matches_by_content_or_sha() {
        let entry = ReadFileStateEntry {
            path: "/a".into(),
            requested_path: None,
            content: None,
            content_sha256: Some(hash_read_file_state_content("abc")),
            offset: None,
            limit: None,
            is_partial_view: false,
            read_at: Utc::now(),
            source_tool: Some("Read".into()),
            revision_id: None,
            mtime_ms: None,
            size_bytes: None,
        };
        assert!(read_file_state_content_matches(&entry, "abc"));
        assert!(!read_file_state_content_matches(&entry, "abd"));

        let with_content = ReadFileStateEntry {
            content: Some("abc".into()),
            ..entry
        };
        assert!(read_file_state_content_matches(&with_content, "abc"));
    }

    #[test]
    fn latest_entry_replaces_previous_view() {
        let mut state = ReadFileStateMap::new();
        let make = |offset: Option<u64>, source: &str| ReadFileStateEntry {
            path: "/a/b.txt".into(),
            requested_path: None,
            content: Some("x".into()),
            content_sha256: None,
            offset,
            limit: None,
            is_partial_view: false,
            read_at: Utc::now(),
            source_tool: Some(source.into()),
            revision_id: None,
            mtime_ms: None,
            size_bytes: None,
        };
        set_read_file_state_entry(&mut state, make(Some(1), "Read"));
        set_read_file_state_entry(&mut state, make(Some(50), "Edit"));
        assert_eq!(state.len(), 1);
        let latest = find_latest_read_file_state(&state, "/a/b.txt").unwrap();
        assert_eq!(latest.offset, Some(50));
        assert_eq!(latest.source_tool.as_deref(), Some("Edit"));
    }

    #[test]
    fn mtime_normalization_and_line_endings() {
        assert_eq!(normalize_read_file_state_mtime_ms(Some(1234.9)), Some(1234));
        assert_eq!(normalize_read_file_state_mtime_ms(Some(-1.0)), None);
        assert_eq!(normalize_read_file_state_mtime_ms(Some(f64::NAN)), None);
        assert_eq!(detect_line_endings("a\r\nb\r\n"), "CRLF");
        assert_eq!(detect_line_endings("a\nb\r\n"), "LF");
        assert_eq!(detect_line_endings("a\nb\n"), "LF");
    }
}
