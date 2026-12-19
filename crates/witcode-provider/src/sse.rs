//! Incremental Server-Sent Events decoder shared by all five protocols.
//!
//! Handles chunks split anywhere (including inside UTF-8 codepoints and
//! between CR/LF), multi-line `data:` fields joined by `\n`, `:` comments,
//! `event:`/`id:`/`retry:` fields, CRLF/LF/CR line endings, a leading UTF-8
//! BOM, frames without a trailing blank line and the `[DONE]` sentinel.

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

impl SseEvent {
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
}

#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    started: bool,
    event_name: Option<String>,
    data_lines: Vec<String>,
    last_event_id: Option<String>,
    pending_retry: Option<u64>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes, returning all events completed by this chunk.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        if chunk.is_empty() {
            return Vec::new();
        }
        self.buffer.extend_from_slice(chunk);
        self.drain_lines(false)
    }

    /// Flush remaining buffered lines and any pending event (used at EOF).
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = self.drain_lines(true);
        if !self.buffer.is_empty() {
            // Final line without trailing newline.
            let line_bytes = std::mem::take(&mut self.buffer);
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            self.process_line(&line, &mut events);
        }
        self.strip_bom_if_needed();
        self.dispatch(&mut events);
        events
    }

    /// Reset decoder state (e.g. when reusing across responses).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn strip_bom_if_needed(&mut self) -> bool {
        if self.started {
            return false;
        }
        const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
        if self.buffer.is_empty() {
            return true;
        }
        if self.buffer.len() < 3 {
            if BOM.starts_with(&self.buffer[..]) {
                // Wait for the remaining BOM bytes.
                return true;
            }
            self.started = true;
            return false;
        }
        if self.buffer.starts_with(&BOM) {
            self.buffer.drain(..3);
        }
        self.started = true;
        false
    }

    fn drain_lines(&mut self, finishing: bool) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if self.buffer.is_empty() {
            return events;
        }
        if !self.started && self.strip_bom_if_needed() {
            return events;
        }
        loop {
            if self.buffer.is_empty() {
                break;
            }
            let mut line_end: Option<(usize, usize)> = None;
            let mut index = 0usize;
            while index < self.buffer.len() {
                match self.buffer[index] {
                    b'\n' => {
                        line_end = Some((index, 1));
                        break;
                    }
                    b'\r' => {
                        if index + 1 < self.buffer.len() {
                            let consumed = if self.buffer[index + 1] == b'\n' {
                                2
                            } else {
                                1
                            };
                            line_end = Some((index, consumed));
                            break;
                        }
                        if finishing {
                            line_end = Some((index, 1));
                            break;
                        }
                        // CR at chunk end: might be part of CRLF across chunks.
                        break;
                    }
                    _ => index += 1,
                }
            }
            let Some((end, consumed)) = line_end else {
                break;
            };
            let line_bytes: Vec<u8> = self.buffer.drain(..end + consumed).collect();
            let line = String::from_utf8_lossy(&line_bytes[..end]).into_owned();
            self.process_line(&line, &mut events);
        }
        if finishing {
            self.strip_bom_if_needed();
        }
        events
    }

    fn process_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(events);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => {
                let value = value.strip_prefix(' ').unwrap_or(value);
                (field, value)
            }
            None => (line, ""),
        };
        match field {
            "event" => self.event_name = Some(value.to_string()),
            "data" => self.data_lines.push(value.to_string()),
            "id" => {
                if !value.contains('\0') {
                    self.last_event_id = Some(value.to_string());
                }
            }
            "retry" if !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()) => {
                if let Ok(parsed) = value.parse::<u64>() {
                    self.pending_retry = Some(parsed);
                }
            }
            _ => {}
        }
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        let event_name = self.event_name.take();
        let retry = self.pending_retry.take();
        if self.data_lines.is_empty() {
            return;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        events.push(SseEvent {
            event: event_name,
            data,
            id: self.last_event_id.clone(),
            retry,
        });
    }
}

/// Convenience: decode a complete SSE byte slice at once.
pub fn decode_sse_bytes(bytes: &[u8]) -> Vec<SseEvent> {
    let mut decoder = SseDecoder::new();
    let mut events = decoder.feed(bytes);
    events.extend(decoder.finish());
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_events(events: Vec<SseEvent>) -> Vec<String> {
        events.into_iter().map(|event| event.data).collect()
    }

    #[test]
    fn decodes_frames_split_across_chunks_and_crlf() {
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        events.extend(decoder.feed(b"event: message_start\r"));
        events.extend(decoder.feed(b"\ndata: {\"type\":\"message_start\"}\r\n\r"));
        events.extend(decoder.feed(b"\ndata: second\r\ndata: line\r\n"));
        assert_eq!(
            events.len(),
            1,
            "first frame completes when the pending CR pairs with LF"
        );
        assert_eq!(events[0].data, "{\"type\":\"message_start\"}");
        events.extend(decoder.finish());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.as_deref(), Some("message_start"));
        assert_eq!(events[0].data, "{\"type\":\"message_start\"}");
        assert_eq!(events[1].data, "second\nline");
    }

    #[test]
    fn decodes_multiline_data_comments_and_done() {
        let raw = ": keep-alive\n\n\
                   event: delta\n\
                   data: line1\n\
                   data: line2\n\n\
                   data: {\"text\":\"héllo\"}\n\n\
                   data: [DONE]\n\n";
        let events = decode_sse_bytes(raw.as_bytes());
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event.as_deref(), Some("delta"));
        assert_eq!(events[0].data, "line1\nline2");
        assert_eq!(events[1].data, "{\"text\":\"héllo\"}");
        assert!(events[2].is_done());
    }

    #[test]
    fn splits_utf8_codepoints_without_corruption() {
        let payload = "data: {\"text\":\"你好世界\"}\n\n".as_bytes();
        // Split every byte individually, including inside UTF-8 sequences.
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for byte in payload {
            events.extend(decoder.feed(std::slice::from_ref(byte)));
        }
        events.extend(decoder.finish());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "{\"text\":\"你好世界\"}");
    }

    #[test]
    fn handles_bom_leading_space_and_missing_trailing_newline() {
        let bytes =
            b"\xEF\xBB\xBFdata:  two-space\ndata:no-space\r\rid: 7\nretry: 1000\ndata: last";
        let events = decode_sse_bytes(bytes);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, " two-space\nno-space");
        assert_eq!(events[1].data, "last");
        assert_eq!(events[1].id.as_deref(), Some("7"));
        assert_eq!(events[1].retry, Some(1000));
    }

    #[test]
    fn empty_frames_and_event_without_data_do_not_dispatch() {
        let mut decoder = SseDecoder::new();
        let mut events = decoder.feed(b"\n\n: comment\n\nevent: ping\n\n");
        events.extend(decoder.finish());
        assert!(events.is_empty());
    }

    #[test]
    fn retains_last_event_id_and_handles_cr_only_line_endings() {
        let mut decoder = SseDecoder::new();
        let mut events = decoder.feed(b"id: abc\rdata: one\r\rdata: two\r\r");
        events.extend(decoder.finish());
        assert_eq!(events.len(), 2);
        assert_eq!(data_events(events.clone()), vec!["one", "two"]);
        assert_eq!(events[1].id.as_deref(), Some("abc"));
    }
}
