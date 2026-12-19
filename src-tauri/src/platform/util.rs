//! Shared pure helpers for parsing platform bridge arguments and small encodings.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{Map, Value};

pub fn arg_object<'a>(
    args: &'a [Value],
    method: &str,
    index: usize,
    name: &str,
) -> Result<&'a Map<String, Value>, String> {
    match args.get(index) {
        Some(Value::Object(map)) => Ok(map),
        Some(Value::Null) | None => Err(format!("invalid arguments for {method}: missing {name}")),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be an object"
        )),
    }
}

pub fn arg_string(
    args: &[Value],
    method: &str,
    index: usize,
    name: &str,
) -> Result<String, String> {
    match args.get(index) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(Value::Null) | None => Err(format!("invalid arguments for {method}: missing {name}")),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be a string"
        )),
    }
}

pub fn arg_optional_string(
    args: &[Value],
    method: &str,
    index: usize,
    name: &str,
) -> Result<Option<String>, String> {
    match args.get(index) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be a string"
        )),
    }
}

pub fn arg_bool(args: &[Value], method: &str, index: usize, name: &str) -> Result<bool, String> {
    match args.get(index) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Null) | None => Err(format!("invalid arguments for {method}: missing {name}")),
        Some(_) => Err(format!(
            "invalid arguments for {method}: {name} must be a boolean"
        )),
    }
}

pub fn arg_string_array(
    args: &[Value],
    method: &str,
    index: usize,
    name: &str,
) -> Result<Vec<String>, String> {
    let invalid = || format!("invalid arguments for {method}: {name} must be an array of strings");
    match args.get(index) {
        Some(Value::Array(items)) => {
            let mut result = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => result.push(text.clone()),
                    _ => return Err(invalid()),
                }
            }
            Ok(result)
        }
        Some(Value::Null) | None => Err(format!("invalid arguments for {method}: missing {name}")),
        Some(_) => Err(invalid()),
    }
}

/// Decodes binary payloads passed through the JSON platform bridge.
///
/// Tauri's IPC serializes JS `ArrayBuffer`/`Uint8Array` arguments as JSON, which arrives either as
/// an array of numbers or as an object with contiguous numeric keys. Base64 strings are accepted
/// as well for explicit programmatic callers. `max_bytes` is enforced before allocating.
pub fn decode_byte_payload(
    value: &Value,
    max_bytes: usize,
    arg_name: &str,
) -> Result<Vec<u8>, String> {
    match value {
        Value::String(text) => {
            let bytes = STANDARD
                .decode(text.as_bytes())
                .map_err(|_| format!("{arg_name} must be a byte array or base64 string"))?;
            if bytes.len() > max_bytes {
                return Err(format!(
                    "{arg_name} is too large ({} bytes, cap {max_bytes})",
                    bytes.len()
                ));
            }
            Ok(bytes)
        }
        Value::Array(items) => {
            if items.len() > max_bytes {
                return Err(format!(
                    "{arg_name} is too large ({} bytes, cap {max_bytes})",
                    items.len()
                ));
            }
            let mut bytes = Vec::with_capacity(items.len());
            for item in items {
                let Some(byte) = item.as_u64().and_then(|value| u8::try_from(value).ok()) else {
                    return Err(format!("{arg_name} must contain bytes between 0 and 255"));
                };
                bytes.push(byte);
            }
            Ok(bytes)
        }
        Value::Object(map) => {
            if map.len() > max_bytes {
                return Err(format!(
                    "{arg_name} is too large ({} bytes, cap {max_bytes})",
                    map.len()
                ));
            }
            let mut indexed: Vec<(usize, u8)> = Vec::with_capacity(map.len());
            for (key, value) in map {
                let index: usize = key
                    .parse()
                    .map_err(|_| format!("{arg_name} must contain only numeric byte indexes"))?;
                let byte = value
                    .as_u64()
                    .and_then(|value| u8::try_from(value).ok())
                    .ok_or_else(|| format!("{arg_name} must contain bytes between 0 and 255"))?;
                indexed.push((index, byte));
            }
            indexed.sort_by_key(|(index, _)| *index);
            let mut bytes = Vec::with_capacity(indexed.len());
            for (expected, (index, byte)) in indexed.into_iter().enumerate() {
                if index != expected {
                    return Err(format!("{arg_name} byte indexes must be contiguous from 0"));
                }
                bytes.push(byte);
            }
            Ok(bytes)
        }
        _ => Err(format!("{arg_name} must be a byte array or base64 string")),
    }
}

/// Pure-Rust SHA-256 digest (FIPS 180-4), hex encoded lowercase.
pub fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut message = input.to_vec();
    message.push(0x80);
    while (message.len() % 64) != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    let (chunks, _) = message.as_chunks::<64>();
    for chunk in chunks {
        let mut w = [0_u32; 64];
        let (words, _) = chunk.as_chunks::<4>();
        for (index, word) in words.iter().enumerate() {
            w[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut output = String::with_capacity(64);
    for word in h {
        output.push_str(&format!("{word:08x}"));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn argument_helpers_report_explicit_errors() {
        let args = vec![json!("abc"), json!(true), json!(["a", "b"])];
        assert_eq!(arg_string(&args, "m", 0, "value").unwrap(), "abc");
        assert_eq!(
            arg_string(&args, "m", 1, "value").unwrap_err(),
            "invalid arguments for m: value must be a string"
        );
        assert_eq!(
            arg_string(&args, "m", 9, "value").unwrap_err(),
            "invalid arguments for m: missing value"
        );
        assert!(arg_bool(&args, "m", 1, "flag").unwrap());
        assert_eq!(
            arg_string_array(&args, "m", 2, "paths").unwrap(),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert_eq!(
            arg_string_array(&[json!(["a", 1])], "m", 0, "paths").unwrap_err(),
            "invalid arguments for m: paths must be an array of strings"
        );
        assert_eq!(
            arg_object(&[json!([1])], "m", 0, "payload").unwrap_err(),
            "invalid arguments for m: payload must be an object"
        );
        assert_eq!(
            arg_object(&[json!({ "a": 1 })], "m", 0, "payload")
                .unwrap()
                .get("a"),
            Some(&json!(1))
        );
    }

    #[test]
    fn byte_payload_decoding_accepts_bridge_shapes() {
        assert_eq!(
            decode_byte_payload(&json!([1, 2, 255]), 16, "data").unwrap(),
            vec![1, 2, 255]
        );
        assert_eq!(
            decode_byte_payload(&json!({ "1": 2, "0": 1 }), 16, "data").unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            decode_byte_payload(&json!("AQID"), 16, "data").unwrap(),
            vec![1, 2, 3]
        );
        assert!(decode_byte_payload(&json!({"0": 1, "2": 3}), 16, "data").is_err());
        assert!(decode_byte_payload(&json!({"x": 1}), 16, "data").is_err());
        assert!(decode_byte_payload(&json!([256]), 16, "data").is_err());
        assert!(decode_byte_payload(&json!([1, 2, 3]), 2, "data")
            .unwrap_err()
            .contains("too large"));
        assert!(decode_byte_payload(&json!(42), 16, "data").is_err());
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }
}
