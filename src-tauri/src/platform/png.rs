//! Minimal dependency-free PNG encoder used by native window screenshots and app icons.
//!
//! Only RGBA8 images are produced. The zlib stream uses uncompressed "stored" deflate blocks so
//! any standard PNG decoder can read it without pulling in a compression crate; the resulting
//! files are larger than a compressed image but fully valid PNG.

/// The 8-byte PNG signature.
pub const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

/// Upper bound on encoded pixels; keeps a runaway window/icon size from exhausting memory.
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;

const DEFLATE_MAX_STORED_BLOCK: usize = 65_535;

struct Crc32 {
    table: [u32; 256],
    value: u32,
}

impl Crc32 {
    fn new() -> Self {
        let mut table = [0_u32; 256];
        for (index, entry) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 == 1 {
                    0xedb8_8320 ^ (value >> 1)
                } else {
                    value >> 1
                };
            }
            *entry = value;
        }
        Self {
            table,
            value: 0xffff_ffff,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let slot = ((self.value ^ u32::from(byte)) & 0xff) as usize;
            self.value = self.table[slot] ^ (self.value >> 8);
        }
    }

    fn finish(self) -> u32 {
        !self.value
    }
}

/// CRC-32 (IEEE 802.3), the checksum used by PNG chunks. Tests compare it against the standard
/// vectors; the encoder itself folds chunk CRCs through [`Crc32`] without allocating.
#[cfg(test)]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(bytes);
    crc.finish()
}

/// Adler-32, the checksum used by zlib streams.
pub fn adler32(bytes: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    // 5552 is the largest chunk length whose intermediate sums stay below 2^32.
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in bytes.chunks(5_552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = Crc32::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.finish().to_be_bytes());
}

fn zlib_stored_blocks(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / DEFLATE_MAX_STORED_BLOCK * 5 + 11);
    // CMF/FLG: deflate, 32K window, no dictionary, fastest compression level.
    out.extend_from_slice(&[0x78, 0x01]);
    if data.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    let mut offset = 0;
    while offset < data.len() {
        let len = (data.len() - offset).min(DEFLATE_MAX_STORED_BLOCK);
        let is_final = offset + len == data.len();
        out.push(u8::from(is_final));
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.extend_from_slice(&(!(len as u16)).to_le_bytes());
        out.extend_from_slice(&data[offset..offset + len]);
        offset += len;
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

/// Encodes straight (non-premultiplied) RGBA8 pixels as a PNG image.
pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("PNG dimensions must be non-zero".to_owned());
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_PIXELS {
        return Err(format!("PNG image is too large ({width}x{height})"));
    }
    let expected = (pixels * 4) as usize;
    if rgba.len() != expected {
        return Err(format!(
            "PNG pixel buffer has {} bytes, expected {expected}",
            rgba.len()
        ));
    }

    let row_bytes = width as usize * 4;
    let mut raw = Vec::with_capacity(expected + height as usize);
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0); // filter type "None"
        raw.extend_from_slice(row);
    }
    let compressed = zlib_stored_blocks(&raw);

    let mut out = Vec::with_capacity(compressed.len() + 64);
    out.extend_from_slice(&PNG_SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    // bit depth 8, color type 6 (RGBA), compression 0, filter 0, interlace 0.
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    write_chunk(&mut out, b"IHDR", &ihdr);
    write_chunk(&mut out, b"IDAT", &compressed);
    write_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_match_standard_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(
            crc32(b"The quick brown fox jumps over the lazy dog"),
            0x414f_a339
        );
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        // 6,000 bytes crosses the 5,552-byte modular-reduction boundary.
        assert_eq!(adler32(&[1_u8; 6_000]), {
            let mut a: u32 = 1;
            let mut b: u32 = 0;
            for _ in 0..6_000 {
                a = (a + 1) % 65_521;
                b = (b + a) % 65_521;
            }
            (b << 16) | a
        });
    }

    fn read_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    /// Decodes the stored-block zlib stream this encoder emits and returns the raw scanlines.
    fn decode_stored_zlib(stream: &[u8]) -> Vec<u8> {
        assert_eq!(&stream[..2], &[0x78, 0x01]);
        let mut offset = 2;
        let mut raw = Vec::new();
        loop {
            let header = stream[offset];
            offset += 1;
            let len = u16::from_le_bytes(stream[offset..offset + 2].try_into().unwrap()) as usize;
            let nlen = u16::from_le_bytes(stream[offset + 2..offset + 4].try_into().unwrap());
            assert_eq!(!(len as u16), nlen);
            offset += 4;
            raw.extend_from_slice(&stream[offset..offset + len]);
            offset += len;
            if header & 1 == 1 {
                break;
            }
        }
        let expected_adler = read_u32(stream, offset);
        assert_eq!(expected_adler, adler32(&raw));
        raw
    }

    fn parse_chunks(png: &[u8]) -> Vec<(&[u8; 4], Vec<u8>)> {
        assert_eq!(&png[..8], &PNG_SIGNATURE);
        let mut chunks = Vec::new();
        let mut offset = 8;
        while offset < png.len() {
            let length = read_u32(png, offset) as usize;
            let kind: &[u8; 4] = png[offset + 4..offset + 8].try_into().unwrap();
            let data = png[offset + 8..offset + 8 + length].to_vec();
            let stored_crc = read_u32(png, offset + 8 + length);
            let mut crc = Crc32::new();
            crc.update(kind);
            crc.update(&data);
            assert_eq!(stored_crc, crc.finish(), "chunk CRC mismatch");
            chunks.push((kind, data));
            offset += 12 + length;
        }
        chunks
    }

    #[test]
    fn encodes_a_valid_rgba_png_with_exact_pixels() {
        let pixels: Vec<u8> = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 128, // translucent green
            0, 0, 255, 255, // blue
            10, 20, 30, 0, // transparent
        ];
        let png = encode_png_rgba(2, 2, &pixels).unwrap();
        let chunks = parse_chunks(&png);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].0, b"IHDR");
        assert_eq!(chunks[0].1[..8], [0, 0, 0, 2, 0, 0, 0, 2]);
        assert_eq!(&chunks[0].1[8..], &[8, 6, 0, 0, 0]);
        assert_eq!(chunks[1].0, b"IDAT");
        assert_eq!(chunks[2].0, b"IEND");
        assert!(chunks[2].1.is_empty());

        let raw = decode_stored_zlib(&chunks[1].1);
        // Two scanlines, each prefixed with filter type 0.
        assert_eq!(raw.len(), 2 * (1 + 2 * 4));
        assert_eq!(raw[0], 0);
        assert_eq!(&raw[1..9], &pixels[..8]);
        assert_eq!(raw[9], 0);
        assert_eq!(&raw[10..18], &pixels[8..]);
    }

    #[test]
    fn rejects_invalid_dimensions_and_buffers() {
        assert!(encode_png_rgba(0, 1, &[]).is_err());
        assert!(encode_png_rgba(1, 0, &[]).is_err());
        assert!(encode_png_rgba(10_000, 10_000, &[]).is_err());
        let error = encode_png_rgba(2, 2, &[0; 15]).unwrap_err();
        assert!(error.contains("expected 16"), "unexpected error: {error}");
        let png = encode_png_rgba(1, 1, &[1, 2, 3, 4]).unwrap();
        assert_eq!(&png[..8], &PNG_SIGNATURE);
    }
}
