//! stdio framing for MCP servers.
//!
//! The official TypeScript MCP SDK (`@modelcontextprotocol/client` / `StdioClientTransport`)
//! writes newline-delimited JSON (one compact JSON object per line) and never uses LSP-style
//! headers on stdio. Some third-party MCP servers speak the LSP `Content-Length` framing, so
//! the inbound decoder auto-detects both formats while outbound framing defaults to newline
//! (configurable for tests/compatibility).

use serde_json::Value;

/// Default maximum accepted frame size (16 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StdioFraming {
    /// `JSON\n` — upstream `@modelcontextprotocol/client` behavior.
    #[default]
    Newline,
    /// `Content-Length: N\r\n\r\n<JSON>` — LSP-style framing used by some servers.
    ContentLength,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FramingError {
    #[error("invalid Content-Length header: {0}")]
    InvalidHeader(String),
    #[error("frame exceeds maximum size ({size} > {max})")]
    FrameTooLarge { size: usize, max: usize },
}

/// Incremental decoder that accepts newline-delimited JSON and `Content-Length` frames.
#[derive(Debug)]
pub struct StdioDecoder {
    buffer: Vec<u8>,
    max_frame_bytes: usize,
}

impl StdioDecoder {
    pub fn new(max_frame_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            max_frame_bytes: max_frame_bytes.max(1),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Return the next complete JSON frame, or `None` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FramingError> {
        loop {
            // Skip leading blank lines / whitespace between frames.
            let leading = self
                .buffer
                .iter()
                .take_while(|byte| matches!(byte, b'\r' | b'\n'))
                .count();
            if leading > 0 {
                self.buffer.drain(..leading);
            }
            if self.buffer.is_empty() {
                return Ok(None);
            }

            if starts_with_content_length_prefix(&self.buffer) {
                return self.next_content_length_frame();
            }

            let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') else {
                if self.buffer.len() > self.max_frame_bytes.saturating_add(MAX_HEADER_BYTES) {
                    return Err(FramingError::FrameTooLarge {
                        size: self.buffer.len(),
                        max: self.max_frame_bytes,
                    });
                }
                return Ok(None);
            };

            let mut line = self.buffer[..newline].to_vec();
            self.buffer.drain(..=newline);
            while line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            if line.len() > self.max_frame_bytes {
                return Err(FramingError::FrameTooLarge {
                    size: line.len(),
                    max: self.max_frame_bytes,
                });
            }
            return Ok(Some(line));
        }
    }

    fn next_content_length_frame(&mut self) -> Result<Option<Vec<u8>>, FramingError> {
        let Some((header_end, separator_len)) = find_header_end(&self.buffer) else {
            if self.buffer.len() > MAX_HEADER_BYTES {
                return Err(FramingError::InvalidHeader(
                    "Content-Length header block is too large".to_string(),
                ));
            }
            return Ok(None);
        };
        let headers = &self.buffer[..header_end];
        let content_length = parse_content_length(headers)?;
        if content_length > self.max_frame_bytes {
            return Err(FramingError::FrameTooLarge {
                size: content_length,
                max: self.max_frame_bytes,
            });
        }
        let body_start = header_end + separator_len;
        let body_end = body_start.saturating_add(content_length);
        if self.buffer.len() < body_end {
            return Ok(None);
        }
        let body = self.buffer[body_start..body_end].to_vec();
        self.buffer.drain(..body_end);
        Ok(Some(body))
    }
}

fn starts_with_content_length_prefix(buffer: &[u8]) -> bool {
    const PREFIX: &[u8] = b"content-length";
    let probe_len = buffer.len().min(PREFIX.len());
    let lower: Vec<u8> = buffer[..probe_len]
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();
    // JSON frames start with `{` / `[` so a short prefix such as `c` or `content` can only be
    // the start of a Content-Length header block for a text-based MCP server payload.
    PREFIX.starts_with(&lower)
}

fn find_header_end(buffer: &[u8]) -> Option<(usize, usize)> {
    if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
        return Some((position, 4));
    }
    buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|position| (position, 2))
}

fn parse_content_length(headers: &[u8]) -> Result<usize, FramingError> {
    let text = std::str::from_utf8(headers)
        .map_err(|err| FramingError::InvalidHeader(format!("headers are not UTF-8: {err}")))?;
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let value = value.trim();
            return value.parse::<usize>().map_err(|err| {
                FramingError::InvalidHeader(format!("bad Content-Length `{value}`: {err}"))
            });
        }
    }
    Err(FramingError::InvalidHeader(
        "Content-Length header is missing".to_string(),
    ))
}

pub fn encode_message(
    message: &Value,
    framing: StdioFraming,
) -> Result<Vec<u8>, serde_json::Error> {
    let body = serde_json::to_vec(message)?;
    Ok(match framing {
        StdioFraming::Newline => {
            let mut out = Vec::with_capacity(body.len() + 1);
            out.extend_from_slice(&body);
            out.push(b'\n');
            out
        }
        StdioFraming::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", body.len());
            let mut out = Vec::with_capacity(header.len() + body.len());
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(&body);
            out
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn newline_frames_roundtrip_and_skip_blank_lines() {
        let value = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        let encoded = encode_message(&value, StdioFraming::Newline).unwrap();
        let mut decoder = StdioDecoder::new(1024);
        decoder.push(b"\r\n");
        decoder.push(&encoded[..7]);
        assert_eq!(decoder.next_frame().unwrap(), None);
        decoder.push(&encoded[7..]);
        let frame = decoder.next_frame().unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&frame).unwrap(), value);
        assert_eq!(decoder.next_frame().unwrap(), None);
    }

    #[test]
    fn decodes_content_length_frames_case_insensitively_and_partially() {
        let body = br#"{"jsonrpc":"2.0","id":2,"result":{}}"#;
        let raw = format!(
            "content-length: {}\r\nContent-Type: application/json\r\n\r\n",
            body.len()
        );
        let mut decoder = StdioDecoder::new(1024);
        let combined = [raw.as_bytes(), body].concat();
        for chunk in combined.chunks(3) {
            decoder.push(chunk);
        }
        let mut frames = Vec::new();
        while let Some(frame) = decoder.next_frame().unwrap() {
            frames.push(frame);
        }
        assert_eq!(frames, vec![body.to_vec()]);
    }

    #[test]
    fn rejects_oversized_frames() {
        let big = vec![b'a'; 64];
        let mut decoder = StdioDecoder::new(16);
        decoder.push(&big);
        decoder.push(b"\n");
        assert!(matches!(
            decoder.next_frame(),
            Err(FramingError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn content_length_encode_matches_header_format() {
        let value = json!({"ok": true});
        let encoded = encode_message(&value, StdioFraming::ContentLength).unwrap();
        let text = String::from_utf8(encoded).unwrap();
        let body = serde_json::to_string(&value).unwrap();
        assert_eq!(
            text,
            format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
        );
    }
}
