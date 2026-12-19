//! Structural PNG validation for captured guest screenshots.
//!
//! Captures are produced by WebView2 (`Page.captureScreenshot` or the `CapturePreview` fallback).
//! A hidden OS window can make `CapturePreview` silently return an all-dark image, and a broken
//! transport can truncate or corrupt the payload. Before a capture is reported as a success the
//! bytes must therefore be a structurally complete PNG: valid signature, a first IHDR chunk of
//! exactly 13 bytes with non-zero dimensions within the PNG maximum (2^31 - 1), at least one
//! non-empty IDAT chunk with all IDAT chunks consecutive, a terminating empty IEND chunk, valid
//! chunk CRCs and no trailing bytes. The compressed pixel stream itself is not inflated here.

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const IHDR_LEN: u32 = 13;
const MAX_CHUNK_LEN: u32 = 0x7fff_ffff;
/// PNG spec upper bound on image dimensions (2^31 - 1).
const MAX_IMAGE_DIMENSION: u32 = 0x7fff_ffff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PngDimensions {
    pub width: u32,
    pub height: u32,
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn parse_ihdr(data: &[u8]) -> Result<PngDimensions, String> {
    if data.len() != IHDR_LEN as usize {
        return Err(format!(
            "invalid PNG: IHDR length {} (expected {IHDR_LEN})",
            data.len()
        ));
    }
    let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if width == 0 || height == 0 {
        return Err(format!("invalid PNG: zero dimension {width}x{height}"));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(format!(
            "invalid PNG: dimensions {width}x{height} exceed the PNG maximum {MAX_IMAGE_DIMENSION}"
        ));
    }
    let bit_depth = data[8];
    let color_type = data[9];
    let compression = data[10];
    let filter = data[11];
    let interlace = data[12];
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !valid_depth {
        return Err(format!(
            "invalid PNG: unsupported IHDR bit depth {bit_depth} for color type {color_type}"
        ));
    }
    if compression != 0 || filter != 0 || interlace > 1 {
        return Err("invalid PNG: unsupported IHDR compression/filter/interlace".to_owned());
    }
    Ok(PngDimensions { width, height })
}

fn parse_png_structure(bytes: &[u8]) -> Result<PngDimensions, String> {
    if bytes.len() < 8 {
        return Err(format!(
            "not a PNG: payload too short ({} bytes)",
            bytes.len()
        ));
    }
    if bytes[..8] != PNG_SIGNATURE {
        return Err("not a PNG: bad signature".to_owned());
    }
    let mut offset = 8usize;
    let mut dimensions: Option<PngDimensions> = None;
    let mut saw_idat = false;
    let mut idat_closed = false;
    let mut chunk_index = 0usize;
    while offset < bytes.len() {
        if bytes.len() - offset < 12 {
            return Err(format!(
                "invalid PNG: truncated chunk header at offset {offset}"
            ));
        }
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]);
        if length > MAX_CHUNK_LEN {
            return Err(format!("invalid PNG: chunk length {length} out of range"));
        }
        let kind = &bytes[offset + 4..offset + 8];
        if !kind.iter().all(u8::is_ascii_alphabetic) {
            return Err(format!("invalid PNG: bad chunk type at offset {offset}"));
        }
        let length_usize = length as usize;
        let data_start = offset + 8;
        let data_end = data_start
            .checked_add(length_usize)
            .ok_or_else(|| "invalid PNG: chunk length overflow".to_owned())?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| "invalid PNG: chunk length overflow".to_owned())?;
        if crc_end > bytes.len() {
            return Err(format!(
                "invalid PNG: truncated chunk {} at offset {offset}",
                String::from_utf8_lossy(kind)
            ));
        }
        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let actual_crc = crc32(&bytes[offset + 4..data_end]);
        if expected_crc != actual_crc {
            return Err(format!(
                "invalid PNG: CRC mismatch for chunk {}",
                String::from_utf8_lossy(kind)
            ));
        }
        let kind_label = std::str::from_utf8(kind).unwrap_or("????");
        if chunk_index == 0 {
            if kind != b"IHDR" {
                return Err("not a PNG: missing IHDR chunk".to_owned());
            }
            dimensions = Some(parse_ihdr(&bytes[data_start..data_end])?);
        } else if kind == b"IHDR" {
            return Err("invalid PNG: duplicate IHDR chunk".to_owned());
        }
        match kind {
            b"IDAT" => {
                if idat_closed {
                    return Err("invalid PNG: IDAT chunks must be consecutive".to_owned());
                }
                if length == 0 {
                    // Deliberately stricter than the PNG spec (which permits empty chunks as
                    // long as the overall zlib stream is non-empty): WebView2 screenshots always
                    // emit non-empty consecutive IDAT chunks, and rejecting empty ones keeps the
                    // structural validator fail-closed without inflating the pixel stream.
                    return Err("invalid PNG: IDAT chunk must not be empty".to_owned());
                }
                saw_idat = true;
            }
            b"IEND" => {
                if length != 0 {
                    return Err("invalid PNG: IEND chunk must be empty".to_owned());
                }
                if !saw_idat {
                    return Err("invalid PNG: missing IDAT chunk".to_owned());
                }
                if crc_end != bytes.len() {
                    return Err("invalid PNG: trailing data after IEND".to_owned());
                }
                return Ok(dimensions.expect("IHDR parsed before IEND"));
            }
            _ => {
                if saw_idat {
                    idat_closed = true;
                }
                if kind_label.is_empty() {
                    return Err("invalid PNG: empty chunk type".to_owned());
                }
            }
        }
        offset = crc_end;
        chunk_index += 1;
    }
    if dimensions.is_none() {
        return Err("not a PNG: missing IHDR chunk".to_owned());
    }
    if !saw_idat {
        return Err("invalid PNG: missing IDAT chunk".to_owned());
    }
    Err("invalid PNG: missing IEND chunk".to_owned())
}

/// Validates the complete PNG chunk structure and returns its dimensions.
pub fn parse_png_dimensions(bytes: &[u8]) -> Result<PngDimensions, String> {
    parse_png_structure(bytes)
}

/// Validates a captured PNG and returns its dimensions.
pub fn validate_png(bytes: &[u8]) -> Result<PngDimensions, String> {
    parse_png_structure(bytes)
}

#[cfg(test)]
pub(crate) fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + data.len());
    bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
    bytes.extend_from_slice(kind);
    bytes.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    bytes.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ihdr_data(width: u32, height: u32) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data.extend_from_slice(&[8, 6, 0, 0, 0]);
        data
    }

    /// Structurally complete PNG fixture for the structural validator. The IDAT payload is a
    /// valid zlib stream of empty data, not a pixel stream matching `width`/`height`: the
    /// validator intentionally stops at structure/CRC checks and never inflates image data.
    fn tiny_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&PNG_SIGNATURE);
        bytes.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(width, height)));
        bytes.extend_from_slice(&png_chunk(
            b"IDAT",
            &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
        ));
        bytes.extend_from_slice(&png_chunk(b"IEND", &[]));
        bytes
    }

    #[test]
    fn parses_dimensions_from_complete_png() {
        let dims = parse_png_dimensions(&tiny_png(600, 400)).unwrap();
        assert_eq!(
            dims,
            PngDimensions {
                width: 600,
                height: 400
            }
        );
        assert_eq!(validate_png(&tiny_png(1, 1)).unwrap().width, 1);
    }

    #[test]
    fn rejects_short_non_png_and_zero_dimension_payloads() {
        assert!(parse_png_dimensions(&[]).is_err());
        assert!(parse_png_dimensions(&[0u8; 32]).is_err());
        assert!(parse_png_dimensions(&tiny_png(0, 10)).is_err());
        assert!(parse_png_dimensions(&tiny_png(10, 0)).is_err());
        let mut wrong_chunk = tiny_png(10, 10);
        wrong_chunk[12..16].copy_from_slice(b"IDAT");
        assert!(parse_png_dimensions(&wrong_chunk).is_err());
    }

    #[test]
    fn rejects_header_only_truncated_and_missing_chunks() {
        let mut header_only = Vec::new();
        header_only.extend_from_slice(&PNG_SIGNATURE);
        header_only.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(10, 10)));
        assert!(parse_png_dimensions(&header_only).is_err());

        let full = tiny_png(10, 10);
        let mut truncated = full.clone();
        truncated.truncate(full.len() - 3);
        assert!(parse_png_dimensions(&truncated).is_err());

        let mut no_idat = Vec::new();
        no_idat.extend_from_slice(&PNG_SIGNATURE);
        no_idat.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(10, 10)));
        no_idat.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert!(parse_png_dimensions(&no_idat).unwrap_err().contains("IDAT"));

        let mut no_iend = Vec::new();
        no_iend.extend_from_slice(&PNG_SIGNATURE);
        no_iend.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(10, 10)));
        no_iend.extend_from_slice(&png_chunk(b"IDAT", &[1, 2, 3]));
        assert!(parse_png_dimensions(&no_iend).unwrap_err().contains("IEND"));

        let mut trailing = full.clone();
        trailing.extend_from_slice(&[0, 0]);
        assert!(parse_png_dimensions(&trailing)
            .unwrap_err()
            .contains("trailing"));
    }

    #[test]
    fn rejects_bad_ihdr_length_and_crc() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&PNG_SIGNATURE);
        bytes.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(10, 10)));
        bytes.extend_from_slice(&png_chunk(b"IDAT", &[1]));
        bytes.extend_from_slice(&png_chunk(b"IEND", &[]));
        let mut bad_crc = bytes.clone();
        let crc_pos = 8 + 4 + 4 + 13;
        bad_crc[crc_pos] ^= 0xff;
        assert!(parse_png_dimensions(&bad_crc).unwrap_err().contains("CRC"));

        let mut bad_len = Vec::new();
        bad_len.extend_from_slice(&PNG_SIGNATURE);
        let mut short_ihdr = Vec::new();
        short_ihdr.extend_from_slice(&12u32.to_be_bytes());
        short_ihdr.extend_from_slice(b"IHDR");
        short_ihdr.extend_from_slice(&ihdr_data(10, 10)[..8]);
        let crc_input = &short_ihdr[4..];
        short_ihdr.extend_from_slice(&crc32(crc_input).to_be_bytes());
        bad_len.extend_from_slice(&short_ihdr);
        bad_len.extend_from_slice(&png_chunk(b"IDAT", &[1]));
        bad_len.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert!(parse_png_dimensions(&bad_len).is_err());
    }

    #[test]
    fn rejects_invalid_ihdr_field_combinations() {
        let mut data = ihdr_data(10, 10);
        data[8] = 3; // invalid bit depth for RGBA
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&PNG_SIGNATURE);
        bytes.extend_from_slice(&png_chunk(b"IHDR", &data));
        bytes.extend_from_slice(&png_chunk(b"IDAT", &[1]));
        bytes.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert!(parse_png_dimensions(&bytes).is_err());
    }

    #[test]
    fn rejects_oversized_dimensions_and_invalid_idat_sequences() {
        for (width, height) in [(0x8000_0000, 1), (1, 0x8000_0000), (u32::MAX, 1)] {
            let error = parse_png_dimensions(&tiny_png(width, height)).unwrap_err();
            assert!(
                error.contains("dimensions") && error.contains("exceed"),
                "unexpected error for {width}x{height}: {error}"
            );
        }
        let max =
            parse_png_dimensions(&tiny_png(MAX_IMAGE_DIMENSION, MAX_IMAGE_DIMENSION)).unwrap();
        assert_eq!(max.width, MAX_IMAGE_DIMENSION);
        assert_eq!(max.height, MAX_IMAGE_DIMENSION);

        let mut empty_idat = Vec::new();
        empty_idat.extend_from_slice(&PNG_SIGNATURE);
        empty_idat.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(10, 10)));
        empty_idat.extend_from_slice(&png_chunk(b"IDAT", &[]));
        empty_idat.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert!(parse_png_dimensions(&empty_idat)
            .unwrap_err()
            .contains("IDAT chunk must not be empty"));

        let mut split_idat = Vec::new();
        split_idat.extend_from_slice(&PNG_SIGNATURE);
        split_idat.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(10, 10)));
        split_idat.extend_from_slice(&png_chunk(b"IDAT", &[1]));
        split_idat.extend_from_slice(&png_chunk(b"tEXt", b"k\0v"));
        split_idat.extend_from_slice(&png_chunk(b"IDAT", &[2]));
        split_idat.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert!(parse_png_dimensions(&split_idat)
            .unwrap_err()
            .contains("consecutive"));

        let mut consecutive = Vec::new();
        consecutive.extend_from_slice(&PNG_SIGNATURE);
        consecutive.extend_from_slice(&png_chunk(b"IHDR", &ihdr_data(10, 10)));
        consecutive.extend_from_slice(&png_chunk(b"IDAT", &[1]));
        consecutive.extend_from_slice(&png_chunk(b"IDAT", &[2]));
        consecutive.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert_eq!(
            parse_png_dimensions(&consecutive).unwrap(),
            PngDimensions {
                width: 10,
                height: 10
            }
        );
    }
}
