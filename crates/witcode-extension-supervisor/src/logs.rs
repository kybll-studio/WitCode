//! Log entries and the supervisor ring buffer.
//!
//! Mirrors the vendor log console contract (`logs.ts`): the supervisor is the
//! owner of the ring buffer (2000 entries), seq increments monotonically, and
//! messages are truncated to 4096 UTF-8 bytes including the truncation marker.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

pub const EXTENSION_LOG_BUFFER_LIMIT: usize = 2000;
pub const EXTENSION_LOG_MESSAGE_MAX_BYTES: usize = 4096;
pub const EXTENSION_LOG_TRUNCATED_MARKER: &str = "…[truncated]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionLogLevel {
    Info,
    Warn,
    Error,
}

impl ExtensionLogLevel {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "info" => Some(Self::Info),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionLogEntry {
    pub seq: u64,
    pub ts: u64,
    pub level: ExtensionLogLevel,
    pub gen: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionLogsSnapshot {
    pub entries: Vec<ExtensionLogEntry>,
    pub last_seq: u64,
}

/// Truncates a log message to at most `max_bytes` UTF-8 bytes without splitting a
/// character, appending the vendor truncation marker.
pub fn truncate_extension_log_message(message: &str, max_bytes: usize) -> String {
    if message.len() <= max_bytes {
        return message.to_owned();
    }
    let marker_bytes = EXTENSION_LOG_TRUNCATED_MARKER.len();
    if max_bytes <= marker_bytes {
        // Keep an explicit bounded result even for degenerate limits.
        let mut out = String::new();
        for character in message.chars() {
            if out.len() + character.len_utf8() > max_bytes {
                break;
            }
            out.push(character);
        }
        return out;
    }
    let budget = max_bytes - marker_bytes;
    let mut bytes = 0usize;
    let mut cut = 0usize;
    for (index, character) in message.char_indices() {
        let next = bytes + character.len_utf8();
        if next > budget {
            cut = index;
            break;
        }
        bytes = next;
        cut = index + character.len_utf8();
    }
    let mut out = String::with_capacity(cut + marker_bytes);
    out.push_str(&message[..cut]);
    out.push_str(EXTENSION_LOG_TRUNCATED_MARKER);
    out
}

pub struct LogStore {
    entries: VecDeque<ExtensionLogEntry>,
    seq: u64,
    limit: usize,
}

impl Default for LogStore {
    fn default() -> Self {
        Self::new(EXTENSION_LOG_BUFFER_LIMIT)
    }
}

impl LogStore {
    pub fn new(limit: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            seq: 0,
            limit: limit.max(1),
        }
    }

    pub fn push(
        &mut self,
        level: ExtensionLogLevel,
        gen: u64,
        plugin_id: Option<&str>,
        message: &str,
        ts: u64,
    ) -> ExtensionLogEntry {
        self.seq += 1;
        let entry = ExtensionLogEntry {
            seq: self.seq,
            ts,
            level,
            gen,
            plugin_id: plugin_id
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
            message: truncate_extension_log_message(message, EXTENSION_LOG_MESSAGE_MAX_BYTES),
        };
        self.entries.push_back(entry.clone());
        while self.entries.len() > self.limit {
            self.entries.pop_front();
        }
        entry
    }

    pub fn last_seq(&self) -> u64 {
        self.seq
    }

    pub fn snapshot(&self, since_seq: Option<u64>) -> ExtensionLogsSnapshot {
        let entries = match since_seq {
            None => self.entries.iter().cloned().collect(),
            Some(since) => self
                .entries
                .iter()
                .filter(|entry| entry.seq > since)
                .cloned()
                .collect(),
        };
        ExtensionLogsSnapshot {
            entries,
            last_seq: self.seq,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_respects_utf8_boundaries_and_limit() {
        let marker = EXTENSION_LOG_TRUNCATED_MARKER;
        let marker_len = marker.len();
        let message = format!("{}😀{}", "a".repeat(4080), "b".repeat(100));
        let truncated = truncate_extension_log_message(&message, EXTENSION_LOG_MESSAGE_MAX_BYTES);
        assert!(truncated.len() <= EXTENSION_LOG_MESSAGE_MAX_BYTES);
        assert!(truncated.ends_with(marker));
        assert_eq!(
            truncate_extension_log_message("short", EXTENSION_LOG_MESSAGE_MAX_BYTES),
            "short"
        );
        // Emoji crosses the budget boundary: no broken UTF-8 character.
        let emoji = "😀".repeat(2000);
        let truncated = truncate_extension_log_message(&emoji, 100);
        assert!(truncated.len() <= 100);
        assert!(truncated.ends_with(marker));
        assert!(truncated.is_char_boundary(truncated.len()));
        assert_eq!(
            truncate_extension_log_message(&"x".repeat(10), 10),
            "x".repeat(10)
        );
        assert!(marker_len > 0);
    }

    #[test]
    fn ring_buffer_keeps_limit_and_seq_continuous() {
        let mut store = LogStore::new(3);
        for index in 0..5 {
            store.push(
                ExtensionLogLevel::Info,
                1,
                None,
                &format!("message {index}"),
                index as u64,
            );
        }
        let snapshot = store.snapshot(None);
        assert_eq!(snapshot.last_seq, 5);
        assert_eq!(snapshot.entries.len(), 3);
        assert_eq!(snapshot.entries[0].seq, 3);
        assert_eq!(snapshot.entries[2].seq, 5);
        let since = store.snapshot(Some(4));
        assert_eq!(since.entries.len(), 1);
        assert_eq!(since.entries[0].seq, 5);
        assert_eq!(since.last_seq, 5);
    }
}
