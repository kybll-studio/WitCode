//! RFC 6455 WebSocket handshake helpers and frame codec for the loopback server.
//!
//! Server-to-client frames are always written unmasked with FIN set. Client-to-server frames must
//! be masked, may use fragmentation (with bounded total size and fragment count) and control frames
//! (close/ping/pong) may interleave fragmented data messages. Reserved bits, reserved opcodes,
//! unmasked frames, oversized/fragmented control frames and non-minimal length encodings are
//! rejected with protocol-error close codes.

use base64::Engine as _;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::sha1::sha1;

/// RFC 6455 handshake GUID.
pub(crate) const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub(crate) const OPCODE_CONTINUATION: u8 = 0x0;
pub(crate) const OPCODE_TEXT: u8 = 0x1;
pub(crate) const OPCODE_BINARY: u8 = 0x2;
pub(crate) const OPCODE_CLOSE: u8 = 0x8;
pub(crate) const OPCODE_PING: u8 = 0x9;
pub(crate) const OPCODE_PONG: u8 = 0xA;

/// Standard RFC 6455 close codes used by the transport layer.
pub(crate) const WS_CLOSE_NORMAL: u16 = 1000;
pub(crate) const WS_CLOSE_PROTOCOL_ERROR: u16 = 1002;
pub(crate) const WS_CLOSE_UNSUPPORTED_DATA: u16 = 1003;
pub(crate) const WS_CLOSE_INVALID_PAYLOAD: u16 = 1007;
pub(crate) const WS_CLOSE_MESSAGE_TOO_BIG: u16 = 1009;
pub(crate) const WS_CLOSE_TRY_AGAIN_LATER: u16 = 1013;

/// Maximum size of a control frame payload (RFC 6455 §5.5).
const MAX_CONTROL_PAYLOAD: usize = 125;

/// Returns true when `key` is a canonical base64 encoding of exactly 16 bytes.
pub(crate) fn is_valid_ws_key(key: &str) -> bool {
    let engine = base64::engine::general_purpose::STANDARD;
    let Ok(decoded) = engine.decode(key) else {
        return false;
    };
    decoded.len() == 16 && engine.encode(&decoded) == key
}

/// Computes `Sec-WebSocket-Accept` for a validated `Sec-WebSocket-Key`.
pub(crate) fn websocket_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha1(&input))
}

/// Returns true when `code` is a valid WebSocket close code on the wire (RFC 6455 §7.4).
pub(crate) fn is_valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1011 | 3000..=4999)
}

/// Serializes an unmasked, final server frame.
pub(crate) fn encode_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len <= MAX_CONTROL_PAYLOAD {
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = 0;
    for (idx, ch) in input.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &input[..end]
}

/// Serializes a close frame carrying `code` (when present) and a reason truncated to 123 bytes.
pub(crate) fn encode_close(code: Option<u16>, reason: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    if let Some(code) = code {
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(truncate_utf8(reason, MAX_CONTROL_PAYLOAD - 2).as_bytes());
    }
    encode_frame(OPCODE_CLOSE, &payload)
}

/// A complete WebSocket message (data frames are reassembled) or a control frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Close(Option<u16>, String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
}

/// Frame-level failure kinds with their RFC close codes.
#[derive(Debug)]
pub(crate) enum WsError {
    Protocol(&'static str),
    TooLarge(&'static str),
    InvalidUtf8,
    Io(std::io::Error),
}

impl WsError {
    pub(crate) fn close_code(&self) -> Option<u16> {
        match self {
            Self::Protocol(_) => Some(WS_CLOSE_PROTOCOL_ERROR),
            Self::TooLarge(_) => Some(WS_CLOSE_MESSAGE_TOO_BIG),
            Self::InvalidUtf8 => Some(WS_CLOSE_INVALID_PAYLOAD),
            Self::Io(_) => None,
        }
    }

    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Protocol(msg) | Self::TooLarge(msg) => (*msg).to_owned(),
            Self::InvalidUtf8 => "invalid utf-8 payload".to_owned(),
            Self::Io(err) => err.to_string(),
        }
    }
}

struct Fragment {
    opcode: u8,
    data: Vec<u8>,
    count: usize,
}

/// Incremental reader that yields complete WebSocket messages from a client stream.
pub(crate) struct WsReader<R> {
    reader: R,
    max_frame_bytes: usize,
    max_fragments: usize,
    fragments: Option<Fragment>,
}

impl<R: AsyncRead + Unpin> WsReader<R> {
    pub(crate) fn new(reader: R, max_frame_bytes: usize, max_fragments: usize) -> Self {
        Self {
            reader,
            max_frame_bytes,
            max_fragments,
            fragments: None,
        }
    }

    pub(crate) fn into_inner(self) -> R {
        self.reader
    }

    async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), WsError> {
        self.reader
            .read_exact(buf)
            .await
            .map(|_| ())
            .map_err(WsError::Io)
    }

    /// Reads the next complete message or control frame.
    pub(crate) async fn read_message(&mut self) -> Result<WsMessage, WsError> {
        loop {
            let mut header = [0u8; 2];
            self.read_exact(&mut header).await?;
            let fin = header[0] & 0x80 != 0;
            if header[0] & 0x70 != 0 {
                return Err(WsError::Protocol("reserved bits must be zero"));
            }
            let opcode = header[0] & 0x0f;
            if header[1] & 0x80 == 0 {
                return Err(WsError::Protocol("client frames must be masked"));
            }
            let len_code = header[1] & 0x7f;
            let is_control = matches!(opcode, OPCODE_CLOSE | OPCODE_PING | OPCODE_PONG);
            let is_data = matches!(opcode, OPCODE_CONTINUATION | OPCODE_TEXT | OPCODE_BINARY);
            if !is_control && !is_data {
                return Err(WsError::Protocol("reserved opcode"));
            }
            if is_control && !fin {
                return Err(WsError::Protocol("control frames must not be fragmented"));
            }
            if is_control && len_code > MAX_CONTROL_PAYLOAD as u8 {
                return Err(WsError::Protocol("control frame payload too long"));
            }

            let payload_len: usize = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut raw = [0u8; 2];
                    self.read_exact(&mut raw).await?;
                    let value = usize::from(u16::from_be_bytes(raw));
                    if value < 126 {
                        return Err(WsError::Protocol("non-minimal payload length"));
                    }
                    value
                }
                127 => {
                    let mut raw = [0u8; 8];
                    self.read_exact(&mut raw).await?;
                    let value = u64::from_be_bytes(raw);
                    if value & (1 << 63) != 0 {
                        return Err(WsError::Protocol("invalid payload length"));
                    }
                    if value < 65_536 {
                        return Err(WsError::Protocol("non-minimal payload length"));
                    }
                    usize::try_from(value).map_err(|_| WsError::TooLarge("frame too large"))?
                }
                _ => unreachable!("7-bit length"),
            };

            if is_data {
                if payload_len > self.max_frame_bytes {
                    return Err(WsError::TooLarge("frame too large"));
                }
                match opcode {
                    OPCODE_CONTINUATION => {
                        let Some(fragment) = self.fragments.as_ref() else {
                            return Err(WsError::Protocol("unexpected continuation frame"));
                        };
                        if fragment.count + 1 > self.max_fragments {
                            return Err(WsError::TooLarge("too many fragments"));
                        }
                        if fragment.data.len().saturating_add(payload_len) > self.max_frame_bytes {
                            return Err(WsError::TooLarge("message too large"));
                        }
                    }
                    OPCODE_TEXT | OPCODE_BINARY => {
                        if self.fragments.is_some() {
                            return Err(WsError::Protocol(
                                "new data frame while fragmented message is in progress",
                            ));
                        }
                    }
                    _ => unreachable!("validated data opcode"),
                }
            }

            let mut mask = [0u8; 4];
            self.read_exact(&mut mask).await?;
            let mut payload = vec![0u8; payload_len];
            self.read_exact(&mut payload).await?;
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }

            match opcode {
                OPCODE_CONTINUATION => {
                    let fragment = self
                        .fragments
                        .as_mut()
                        .ok_or(WsError::Protocol("unexpected continuation frame"))?;
                    fragment.count += 1;
                    fragment.data.extend_from_slice(&payload);
                    if fin {
                        let fragment = self
                            .fragments
                            .take()
                            .ok_or(WsError::Protocol("missing fragment state"))?;
                        return complete_message(fragment.opcode, fragment.data);
                    }
                }
                OPCODE_TEXT | OPCODE_BINARY => {
                    if fin {
                        return complete_message(opcode, payload);
                    }
                    self.fragments = Some(Fragment {
                        opcode,
                        data: payload,
                        count: 1,
                    });
                }
                OPCODE_CLOSE => return parse_close_payload(&payload),
                OPCODE_PING => return Ok(WsMessage::Ping(payload)),
                OPCODE_PONG => return Ok(WsMessage::Pong(payload)),
                _ => unreachable!("validated opcode"),
            }
        }
    }
}

fn complete_message(opcode: u8, data: Vec<u8>) -> Result<WsMessage, WsError> {
    if opcode == OPCODE_TEXT {
        String::from_utf8(data)
            .map(WsMessage::Text)
            .map_err(|_| WsError::InvalidUtf8)
    } else {
        Ok(WsMessage::Binary(data))
    }
}

fn parse_close_payload(payload: &[u8]) -> Result<WsMessage, WsError> {
    if payload.is_empty() {
        return Ok(WsMessage::Close(None, String::new()));
    }
    if payload.len() == 1 {
        return Err(WsError::Protocol("invalid close payload"));
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !is_valid_close_code(code) {
        return Err(WsError::Protocol("invalid close code"));
    }
    let reason = std::str::from_utf8(&payload[2..])
        .map_err(|_| WsError::InvalidUtf8)?
        .to_owned();
    Ok(WsMessage::Close(Some(code), reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_validation_and_accept_vector() {
        assert!(is_valid_ws_key("dGhlIHNhbXBsZSBub25jZQ=="));
        assert_eq!(
            websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        for bad in [
            "",
            "short",
            "dGhlIHNhbXBsZSBub25jZQ",
            "dGhlIHNhbXBsZSBub25jZR==",
            "AAAAAAAAAAAAAAAAAAAA",
            "AAAAAAAAAAAAAAAAAAAAAAAA",
            "dGhlIHNhbXBsZSBub25jZQ== ",
        ] {
            assert!(!is_valid_ws_key(bad), "expected rejection: {bad:?}");
        }
        // Non-canonical trailing bits are rejected by re-encoding comparison.
        let mut raw = [0u8; 16];
        raw[0] = 0xff;
        let canonical = base64::engine::general_purpose::STANDARD.encode(raw);
        assert!(is_valid_ws_key(&canonical));
        let mut mutated = canonical.into_bytes();
        let last = mutated.len() - 3;
        mutated[last] = b'B';
        let mutated = String::from_utf8(mutated).unwrap();
        assert!(!is_valid_ws_key(&mutated));
    }

    #[test]
    fn frame_encoding_uses_minimal_lengths_and_unmasked_server_bits() {
        let short = encode_frame(OPCODE_TEXT, b"hi");
        assert_eq!(short, vec![0x81, 0x02, b'h', b'i']);

        let medium = encode_frame(OPCODE_BINARY, &[0u8; 126]);
        assert_eq!(&medium[..4], &[0x82, 126, 0x00, 0x7e]);
        assert_eq!(medium.len(), 4 + 126);

        let large_payload = vec![0u8; 65_536];
        let large = encode_frame(OPCODE_BINARY, &large_payload);
        assert_eq!(&large[..10], &[0x82, 127, 0, 0, 0, 0, 0, 1, 0, 0]);
        assert_eq!(large.len(), 10 + 65_536);
    }

    #[test]
    fn close_frames_truncate_reason_and_validate_codes() {
        for code in [1000u16, 1001, 1002, 1003, 1007, 1011, 3000, 4999] {
            assert!(is_valid_close_code(code), "expected valid: {code}");
        }
        for code in [0u16, 999, 1004, 1005, 1006, 1012, 1015, 2999, 5000, 65535] {
            assert!(!is_valid_close_code(code), "expected invalid: {code}");
        }
        let frame = encode_close(Some(4004), &"x".repeat(200));
        assert_eq!(frame[0], 0x88);
        assert_eq!(frame[1], 125);
        let code = u16::from_be_bytes([frame[2], frame[3]]);
        assert_eq!(code, 4004);
        assert_eq!(frame.len(), 2 + 125);

        let empty = encode_close(None, "ignored");
        assert_eq!(empty, vec![0x88, 0x00]);

        let utf8 = encode_close(Some(1000), &"汉".repeat(100));
        assert!(utf8.len() <= 2 + MAX_CONTROL_PAYLOAD);
        assert!(std::str::from_utf8(&utf8[4..]).is_ok());
    }
}
