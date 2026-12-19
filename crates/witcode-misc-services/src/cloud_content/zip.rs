//! Minimal ZIP reader + raw DEFLATE (RFC 1951) decoder used by the content
//! bundle cache.
//!
//! The upstream implementation relies on `yauzl` (`validateEntrySizes: true`,
//! `strictFileNames: true`). This module keeps the same observable safety
//! properties (bounded entry count, no encrypted entries, bounded expanded
//! size, strict path handling in the caller) without adding a new dependency.

/// Metadata view over one central-directory entry and its compressed payload.
pub struct RawZipEntry<'a> {
    pub name: String,
    pub is_dir: bool,
    pub encrypted: bool,
    pub method: u16,
    pub crc32: u32,
    pub compressed_size: usize,
    pub uncompressed_size: usize,
    pub external_type: u32,
    compressed: &'a [u8],
}

impl RawZipEntry<'_> {
    /// Decompresses the entry payload, refusing output larger than `max_output`.
    pub fn decompress(&self, max_output: usize) -> Result<Vec<u8>, String> {
        let expected = self.uncompressed_size;
        if expected > max_output {
            return Err("bundle_expanded_size".to_owned());
        }
        let data = match self.method {
            0 => {
                if self.compressed.len() != expected {
                    return Err("bundle_zip".to_owned());
                }
                self.compressed.to_vec()
            }
            8 => inflate_raw(self.compressed, max_output)?,
            _ => return Err("bundle_zip".to_owned()),
        };
        if data.len() != expected {
            return Err("bundle_zip".to_owned());
        }
        if crc32(&data) != self.crc32 {
            return Err("bundle_zip".to_owned());
        }
        Ok(data)
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|slice| u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|slice| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Parses the central directory and returns every entry.
pub fn list_entries(bytes: &[u8]) -> Result<Vec<RawZipEntry<'_>>, String> {
    if bytes.len() < 22 {
        return Err("bundle_zip".to_owned());
    }
    let eocd_min = bytes.len().saturating_sub(22 + u16::MAX as usize + 1);
    let mut eocd_offset = None;
    let mut cursor = bytes.len() - 22;
    loop {
        if read_u32(bytes, cursor) == Some(0x0605_4b50) {
            let comment_len = read_u16(bytes, cursor + 20).unwrap_or(0) as usize;
            if cursor + 22 + comment_len == bytes.len() {
                eocd_offset = Some(cursor);
                break;
            }
        }
        if cursor == 0 || cursor - 1 < eocd_min {
            break;
        }
        cursor -= 1;
    }
    let eocd = eocd_offset.ok_or_else(|| "bundle_zip".to_owned())?;
    let disk = read_u16(bytes, eocd + 4).unwrap_or(1);
    let cd_disk = read_u16(bytes, eocd + 6).unwrap_or(1);
    let entries_disk = read_u16(bytes, eocd + 8).unwrap_or(0);
    let total_entries = read_u16(bytes, eocd + 10).unwrap_or(0);
    let cd_size = read_u32(bytes, eocd + 12).unwrap_or(0);
    let cd_offset = read_u32(bytes, eocd + 16).unwrap_or(0);
    if disk != 0
        || cd_disk != 0
        || entries_disk != total_entries
        || total_entries == 0xFFFF
        || cd_size == 0xFFFF_FFFF
        || cd_offset == 0xFFFF_FFFF
    {
        return Err("bundle_zip".to_owned());
    }
    let cd_start = cd_offset as usize;
    let cd_end = cd_start
        .checked_add(cd_size as usize)
        .ok_or_else(|| "bundle_zip".to_owned())?;
    if cd_end > bytes.len() {
        return Err("bundle_zip".to_owned());
    }

    let mut entries = Vec::new();
    let mut position = cd_start;
    for _ in 0..total_entries {
        if read_u32(bytes, position) != Some(0x0201_4b50) {
            return Err("bundle_zip".to_owned());
        }
        let flags = read_u16(bytes, position + 8).ok_or_else(|| "bundle_zip".to_owned())?;
        let method = read_u16(bytes, position + 10).ok_or_else(|| "bundle_zip".to_owned())?;
        let crc = read_u32(bytes, position + 16).ok_or_else(|| "bundle_zip".to_owned())?;
        let compressed_size =
            read_u32(bytes, position + 20).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        let uncompressed_size =
            read_u32(bytes, position + 24).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        let name_len =
            read_u16(bytes, position + 28).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        let extra_len =
            read_u16(bytes, position + 30).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        let comment_len =
            read_u16(bytes, position + 32).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        let external_attrs =
            read_u32(bytes, position + 38).ok_or_else(|| "bundle_zip".to_owned())?;
        let local_offset =
            read_u32(bytes, position + 42).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        if compressed_size == 0xFFFF_FFFF || uncompressed_size == 0xFFFF_FFFF {
            return Err("bundle_zip".to_owned());
        }
        let name_start = position + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "bundle_zip".to_owned())?;
        let name_bytes = bytes
            .get(name_start..name_end)
            .ok_or_else(|| "bundle_zip".to_owned())?;
        // yauzl strictFileNames rejects invalid UTF-8 / embedded NUL; NUL is
        // later rejected by the bundle path validator as well.
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| "bundle_path".to_owned())?
            .to_owned();
        position = name_end
            .checked_add(extra_len)
            .and_then(|value| value.checked_add(comment_len))
            .ok_or_else(|| "bundle_zip".to_owned())?;
        if position > cd_end {
            return Err("bundle_zip".to_owned());
        }

        if read_u32(bytes, local_offset) != Some(0x0403_4b50) {
            return Err("bundle_zip".to_owned());
        }
        let local_name_len =
            read_u16(bytes, local_offset + 26).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        let local_extra_len =
            read_u16(bytes, local_offset + 28).ok_or_else(|| "bundle_zip".to_owned())? as usize;
        let data_start = local_offset
            .checked_add(30)
            .and_then(|value| value.checked_add(local_name_len))
            .and_then(|value| value.checked_add(local_extra_len))
            .ok_or_else(|| "bundle_zip".to_owned())?;
        let data_end = data_start
            .checked_add(compressed_size)
            .ok_or_else(|| "bundle_zip".to_owned())?;
        let compressed = bytes
            .get(data_start..data_end)
            .ok_or_else(|| "bundle_zip".to_owned())?;
        entries.push(RawZipEntry {
            is_dir: name.ends_with('/'),
            name,
            encrypted: flags & 1 != 0,
            method,
            crc32: crc,
            compressed_size,
            uncompressed_size,
            external_type: (external_attrs >> 16) & 0o170000,
            compressed,
        });
    }
    Ok(entries)
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

// ── Raw DEFLATE decoder (based on the public-domain zlib "puff" algorithm) ──

const MAX_BITS: usize = 15;
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
    bit_buffer: u32,
    bit_count: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            bit_buffer: 0,
            bit_count: 0,
        }
    }

    fn bits(&mut self, count: u8) -> Result<u32, String> {
        let count_u32 = u32::from(count);
        while self.bit_count < count_u32 {
            if self.position >= self.data.len() {
                return Err("bundle_zip".to_owned());
            }
            self.bit_buffer |= u32::from(self.data[self.position]) << self.bit_count;
            self.position += 1;
            self.bit_count += 8;
        }
        let mask = if count == 32 {
            u32::MAX
        } else {
            (1u32 << count) - 1
        };
        let value = self.bit_buffer & mask;
        self.bit_buffer >>= count;
        self.bit_count -= count_u32;
        Ok(value)
    }

    fn align_byte(&mut self) {
        self.bit_buffer = 0;
        self.bit_count = 0;
    }
}

struct Huffman {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; MAX_BITS + 1];
        for &length in lengths {
            if usize::from(length) > MAX_BITS {
                return Err("bundle_zip".to_owned());
            }
            if length != 0 {
                counts[usize::from(length)] += 1;
            }
        }
        let mut left: i32 = 1;
        for count in counts.iter().skip(1) {
            left <<= 1;
            left -= i32::from(*count);
            if left < 0 {
                return Err("bundle_zip".to_owned());
            }
        }
        let mut offsets = [0usize; MAX_BITS + 1];
        let mut total = 0usize;
        for length in 1..=MAX_BITS {
            offsets[length] = total;
            total += usize::from(counts[length]);
        }
        let mut next = offsets;
        let mut symbols = vec![0u16; total];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                let index = next[usize::from(length)];
                symbols[index] = symbol as u16;
                next[usize::from(length)] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: usize = 0;
        for length in 1..=MAX_BITS {
            code |= reader.bits(1)? as i32;
            let count = i32::from(self.counts[length]);
            if code - count < first {
                return Ok(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("bundle_zip".to_owned())
    }
}

fn fixed_tables() -> Result<(Huffman, Huffman), String> {
    let mut literal_lengths = [0u8; 288];
    for (symbol, length) in literal_lengths.iter_mut().enumerate() {
        *length = match symbol {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let distance_lengths = [5u8; 32];
    Ok((
        Huffman::build(&literal_lengths)?,
        Huffman::build(&distance_lengths)?,
    ))
}

fn dynamic_tables(reader: &mut BitReader<'_>) -> Result<(Huffman, Huffman), String> {
    let literal_count = reader.bits(5)? as usize + 257;
    let distance_count = reader.bits(5)? as usize + 1;
    let code_length_count = reader.bits(4)? as usize + 4;
    if literal_count > 286 || distance_count > 30 {
        return Err("bundle_zip".to_owned());
    }
    let mut code_lengths = [0u8; 19];
    for &index in CODE_LENGTH_ORDER.iter().take(code_length_count) {
        code_lengths[index] = reader.bits(3)? as u8;
    }
    let code_length_table = Huffman::build(&code_lengths)?;
    let total = literal_count + distance_count;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let symbol = code_length_table.decode(reader)?;
        match symbol {
            0..=15 => lengths.push(symbol as u8),
            16 => {
                let Some(&previous) = lengths.last() else {
                    return Err("bundle_zip".to_owned());
                };
                let repeat = reader.bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err("bundle_zip".to_owned());
                }
                lengths.extend(std::iter::repeat_n(previous, repeat));
            }
            17 => {
                let repeat = reader.bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err("bundle_zip".to_owned());
                }
                lengths.extend(std::iter::repeat_n(0u8, repeat));
            }
            18 => {
                let repeat = reader.bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    return Err("bundle_zip".to_owned());
                }
                lengths.extend(std::iter::repeat_n(0u8, repeat));
            }
            _ => return Err("bundle_zip".to_owned()),
        }
    }
    let literal_table = Huffman::build(&lengths[..literal_count])?;
    let distance_table = Huffman::build(&lengths[literal_count..])?;
    Ok((literal_table, distance_table))
}

fn decode_block(
    reader: &mut BitReader<'_>,
    literal: &Huffman,
    distance: &Huffman,
    output: &mut Vec<u8>,
    max_output: usize,
) -> Result<(), String> {
    loop {
        let symbol = literal.decode(reader)?;
        if symbol < 256 {
            if output.len() >= max_output {
                return Err("bundle_expanded_size".to_owned());
            }
            output.push(symbol as u8);
            continue;
        }
        if symbol == 256 {
            return Ok(());
        }
        let length_index = usize::from(symbol - 257);
        if length_index >= LENGTH_BASE.len() {
            return Err("bundle_zip".to_owned());
        }
        let length = usize::from(LENGTH_BASE[length_index])
            + reader.bits(LENGTH_EXTRA[length_index])? as usize;
        let distance_symbol = usize::from(distance.decode(reader)?);
        if distance_symbol >= DIST_BASE.len() {
            return Err("bundle_zip".to_owned());
        }
        let distance_value = usize::from(DIST_BASE[distance_symbol])
            + reader.bits(DIST_EXTRA[distance_symbol])? as usize;
        if distance_value == 0 || distance_value > output.len() {
            return Err("bundle_zip".to_owned());
        }
        if output.len() + length > max_output {
            return Err("bundle_expanded_size".to_owned());
        }
        for _ in 0..length {
            let byte = output[output.len() - distance_value];
            output.push(byte);
        }
    }
}

/// Inflates a raw DEFLATE stream, refusing output larger than `max_output`.
pub fn inflate_raw(input: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    let mut reader = BitReader::new(input);
    let mut output = Vec::new();
    loop {
        let last_block = reader.bits(1)? == 1;
        let block_type = reader.bits(2)?;
        match block_type {
            0 => {
                reader.align_byte();
                let length = reader.bits(16)? as usize;
                let complement = reader.bits(16)? as usize;
                if length != (!complement & 0xFFFF) {
                    return Err("bundle_zip".to_owned());
                }
                if output.len() + length > max_output {
                    return Err("bundle_expanded_size".to_owned());
                }
                for _ in 0..length {
                    output.push(reader.bits(8)? as u8);
                }
            }
            1 => {
                let (literal, distance) = fixed_tables()?;
                decode_block(&mut reader, &literal, &distance, &mut output, max_output)?;
            }
            2 => {
                let (literal, distance) = dynamic_tables(&mut reader)?;
                decode_block(&mut reader, &literal, &distance, &mut output, max_output)?;
            }
            _ => return Err("bundle_zip".to_owned()),
        }
        if last_block {
            return Ok(output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deflate_stored(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(0x01); // BFINAL=1, BTYPE=00 (stored)
        let len = data.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn inflate_handles_stored_deflate_blocks() {
        let payload = b"hello bundle";
        let compressed = deflate_stored(payload);
        assert_eq!(inflate_raw(&compressed, 1024).unwrap(), payload);
        assert!(inflate_raw(&compressed, 4).is_err());
    }

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
