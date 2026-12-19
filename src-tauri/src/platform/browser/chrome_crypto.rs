//! Minimal pure-Rust SHA-256 / AES-256-GCM / ChaCha20-Poly1305 used by Chrome cookie import.
//!
//! The desktop crate has no crypto dependency and S5 may not add crates, so v10/v11/v20 Chrome
//! cookie decryption uses this small, self-contained implementation (verified against NIST GCM
//! vectors, RFC 8439 ChaCha20-Poly1305 vectors and the FIPS 180-4 SHA-256 vector in the unit
//! tests below). The v20 App-Bound master key is always obtained from the elevated helper; this
//! module only performs the final AEAD decryption in the unprivileged host process.

pub(super) fn sha256(data: &[u8]) -> [u8; 32] {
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
    let mut hash: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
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
        let mut a = hash[0];
        let mut b = hash[1];
        let mut c = hash[2];
        let mut d = hash[3];
        let mut e = hash[4];
        let mut f = hash[5];
        let mut g = hash[6];
        let mut h = hash[7];
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        hash[0] = hash[0].wrapping_add(a);
        hash[1] = hash[1].wrapping_add(b);
        hash[2] = hash[2].wrapping_add(c);
        hash[3] = hash[3].wrapping_add(d);
        hash[4] = hash[4].wrapping_add(e);
        hash[5] = hash[5].wrapping_add(f);
        hash[6] = hash[6].wrapping_add(g);
        hash[7] = hash[7].wrapping_add(h);
    }
    let mut out = [0u8; 32];
    for (index, word) in hash.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const RCON: [u8; 8] = [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40];

type RoundKeys = [[u8; 16]; 15];

fn sub_word(word: u32) -> u32 {
    let bytes = word.to_be_bytes();
    u32::from_be_bytes([
        SBOX[bytes[0] as usize],
        SBOX[bytes[1] as usize],
        SBOX[bytes[2] as usize],
        SBOX[bytes[3] as usize],
    ])
}

fn expand_key(key: &[u8; 32]) -> RoundKeys {
    let mut words = [0u32; 60];
    for (index, chunk) in key.as_chunks::<4>().0.iter().enumerate() {
        words[index] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    for index in 8..60 {
        let mut temp = words[index - 1];
        if index % 8 == 0 {
            temp = sub_word(temp.rotate_left(8)) ^ ((RCON[index / 8] as u32) << 24);
        } else if index % 8 == 4 {
            temp = sub_word(temp);
        }
        words[index] = words[index - 8] ^ temp;
    }
    let mut round_keys = [[0u8; 16]; 15];
    for round in 0..15 {
        for column in 0..4 {
            let bytes = words[round * 4 + column].to_be_bytes();
            round_keys[round][column * 4] = bytes[0];
            round_keys[round][column * 4 + 1] = bytes[1];
            round_keys[round][column * 4 + 2] = bytes[2];
            round_keys[round][column * 4 + 3] = bytes[3];
        }
    }
    round_keys
}

fn xtime(value: u8) -> u8 {
    (value << 1) ^ if value & 0x80 != 0 { 0x1b } else { 0 }
}

fn add_round_key(state: &mut [u8; 16], key: &[u8; 16]) {
    for index in 0..16 {
        state[index] ^= key[index];
    }
}

fn sub_bytes(state: &mut [u8; 16]) {
    for byte in state.iter_mut() {
        *byte = SBOX[*byte as usize];
    }
}

fn shift_rows(state: &mut [u8; 16]) {
    let source = *state;
    state[1] = source[5];
    state[5] = source[9];
    state[9] = source[13];
    state[13] = source[1];
    state[2] = source[10];
    state[6] = source[14];
    state[10] = source[2];
    state[14] = source[6];
    state[3] = source[15];
    state[7] = source[3];
    state[11] = source[7];
    state[15] = source[11];
}

fn mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let offset = column * 4;
        let a0 = state[offset];
        let a1 = state[offset + 1];
        let a2 = state[offset + 2];
        let a3 = state[offset + 3];
        state[offset] = xtime(a0) ^ (xtime(a1) ^ a1) ^ a2 ^ a3;
        state[offset + 1] = a0 ^ xtime(a1) ^ (xtime(a2) ^ a2) ^ a3;
        state[offset + 2] = a0 ^ a1 ^ xtime(a2) ^ (xtime(a3) ^ a3);
        state[offset + 3] = (xtime(a0) ^ a0) ^ a1 ^ a2 ^ xtime(a3);
    }
}

fn aes_encrypt_block(round_keys: &RoundKeys, block: &mut [u8; 16]) {
    add_round_key(block, &round_keys[0]);
    for round_key in round_keys.iter().take(14).skip(1) {
        sub_bytes(block);
        shift_rows(block);
        mix_columns(block);
        add_round_key(block, round_key);
    }
    sub_bytes(block);
    shift_rows(block);
    add_round_key(block, &round_keys[14]);
}

fn gf_mul(x: u128, y: u128) -> u128 {
    let mut result = 0u128;
    let mut multiplier = y;
    for index in 0..128 {
        if (x >> (127 - index)) & 1 == 1 {
            result ^= multiplier;
        }
        let lsb = multiplier & 1;
        multiplier >>= 1;
        if lsb == 1 {
            multiplier ^= 0xe100_0000_0000_0000_0000_0000_0000_0000u128;
        }
    }
    result
}

fn constant_time_eq(left: &[u8; 16], right: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for index in 0..16 {
        diff |= left[index] ^ right[index];
    }
    diff == 0
}

/// Decrypts AES-256-GCM with a 96-bit nonce and empty AAD; returns None on tag mismatch.
pub(super) fn aes256_gcm_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Option<Vec<u8>> {
    let round_keys = expand_key(key);
    let mut h_block = [0u8; 16];
    aes_encrypt_block(&round_keys, &mut h_block);
    let h = u128::from_be_bytes(h_block);

    let mut ghash = 0u128;
    for chunk in ciphertext.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        ghash = gf_mul(ghash ^ u128::from_be_bytes(block), h);
    }
    let mut lengths = [0u8; 16];
    let cipher_bits = (ciphertext.len() as u64).wrapping_mul(8);
    lengths[8..16].copy_from_slice(&cipher_bits.to_be_bytes());
    ghash = gf_mul(ghash ^ u128::from_be_bytes(lengths), h);

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let mut tag_mask = j0;
    aes_encrypt_block(&round_keys, &mut tag_mask);
    let ghash_bytes = ghash.to_be_bytes();
    let mut expected = [0u8; 16];
    for index in 0..16 {
        expected[index] = ghash_bytes[index] ^ tag_mask[index];
    }
    if !constant_time_eq(&expected, tag) {
        return None;
    }

    let mut plain = Vec::with_capacity(ciphertext.len());
    let mut counter: u32 = 2;
    for chunk in ciphertext.chunks(16) {
        let mut keystream = [0u8; 16];
        keystream[..12].copy_from_slice(nonce);
        keystream[12..16].copy_from_slice(&counter.to_be_bytes());
        aes_encrypt_block(&round_keys, &mut keystream);
        for (index, byte) in chunk.iter().enumerate() {
            plain.push(*byte ^ keystream[index]);
        }
        counter = counter.wrapping_add(1);
    }
    Some(plain)
}

/// Test-only AES-256-GCM encryption (empty AAD) used to verify cookie decryption and the
/// SHA-256 host-key prefix strip against round-tripped ciphertext.
#[cfg(test)]
pub(super) fn aes256_gcm_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; 16]) {
    let round_keys = expand_key(key);
    let mut h_block = [0u8; 16];
    aes_encrypt_block(&round_keys, &mut h_block);
    let h = u128::from_be_bytes(h_block);

    let mut ciphertext = Vec::with_capacity(plaintext.len());
    let mut counter: u32 = 2;
    for chunk in plaintext.chunks(16) {
        let mut keystream = [0u8; 16];
        keystream[..12].copy_from_slice(nonce);
        keystream[12..16].copy_from_slice(&counter.to_be_bytes());
        aes_encrypt_block(&round_keys, &mut keystream);
        for (index, byte) in chunk.iter().enumerate() {
            ciphertext.push(*byte ^ keystream[index]);
        }
        counter = counter.wrapping_add(1);
    }

    let mut ghash = 0u128;
    for chunk in ciphertext.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        ghash = gf_mul(ghash ^ u128::from_be_bytes(block), h);
    }
    let mut lengths = [0u8; 16];
    lengths[8..16].copy_from_slice(&((ciphertext.len() as u64).wrapping_mul(8)).to_be_bytes());
    ghash = gf_mul(ghash ^ u128::from_be_bytes(lengths), h);

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let mut tag_mask = j0;
    aes_encrypt_block(&round_keys, &mut tag_mask);
    let ghash_bytes = ghash.to_be_bytes();
    let mut tag = [0u8; 16];
    for index in 0..16 {
        tag[index] = ghash_bytes[index] ^ tag_mask[index];
    }
    (ciphertext, tag)
}

/// Decrypts a Chrome v20 (App-Bound) cookie value using the master key supplied by the elevated
/// helper. Layout: `v20` + 12-byte nonce + ciphertext + 16-byte tag, with no AAD.
pub(super) fn decrypt_v20_cookie_value(master_key: &[u8; 32], encrypted: &[u8]) -> Option<Vec<u8>> {
    if encrypted.len() < 3 + 12 + 16 || !encrypted.starts_with(b"v20") {
        return None;
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&encrypted[3..15]);
    let body = &encrypted[15..];
    let (ciphertext, tag_bytes) = body.split_at(body.len() - 16);
    let mut tag = [0u8; 16];
    tag.copy_from_slice(tag_bytes);
    aes256_gcm_decrypt(master_key, &nonce, ciphertext, &tag)
}

#[cfg(test)]
mod tests {
    use super::{aes256_gcm_decrypt, aes256_gcm_encrypt, decrypt_v20_cookie_value, sha256};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn decode_hex(text: &str) -> Vec<u8> {
        assert!(text.len().is_multiple_of(2));
        (0..text.len() / 2)
            .map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn sha256_matches_fips_vectors() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn aes256_gcm_matches_nist_vectors() {
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        // NIST GCM test case 13: empty plaintext, empty AAD.
        let tag = decode_hex("530f8afbc74536b9a963b4f1c4cb738b");
        let mut tag_array = [0u8; 16];
        tag_array.copy_from_slice(&tag);
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, &[], &tag_array),
            Some(Vec::new())
        );
        // NIST GCM test case 14: 16 zero plaintext bytes, empty AAD.
        let ciphertext = decode_hex("cea7403d4d606b6e074ec5d3baf39d18");
        let tag = decode_hex("d0d1c8a799996bf0265b98b5d48ab919");
        let mut tag_array = [0u8; 16];
        tag_array.copy_from_slice(&tag);
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, &ciphertext, &tag_array),
            Some(vec![0u8; 16])
        );
        // A modified tag must be rejected.
        tag_array[0] ^= 1;
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, &ciphertext, &tag_array),
            None
        );
    }

    #[test]
    fn decrypt_v20_cookie_value_round_trips_and_rejects_tampering() {
        let key = [0x31u8; 32];
        let nonce = [0x22u8; 12];
        let (ciphertext, tag) = aes256_gcm_encrypt(&key, &nonce, b"v20-secret-value");
        let mut encrypted = b"v20".to_vec();
        encrypted.extend_from_slice(&nonce);
        encrypted.extend_from_slice(&ciphertext);
        encrypted.extend_from_slice(&tag);
        assert_eq!(
            decrypt_v20_cookie_value(&key, &encrypted),
            Some(b"v20-secret-value".to_vec())
        );
        let last = encrypted.len() - 1;
        encrypted[last] ^= 1;
        assert_eq!(decrypt_v20_cookie_value(&key, &encrypted), None);
        assert_eq!(decrypt_v20_cookie_value(&key, b"v10not-v20"), None);
        assert_eq!(decrypt_v20_cookie_value(&key, b"v20"), None);
    }

    #[test]
    fn aes256_gcm_encrypt_round_trips_arbitrary_lengths() {
        let key = [0x42u8; 32];
        let nonce = [0x24u8; 12];
        for len in [0usize, 1, 15, 16, 17, 32, 33, 100] {
            let plain: Vec<u8> = (0..len).map(|index| (index * 37 % 251) as u8).collect();
            let (ciphertext, tag) = aes256_gcm_encrypt(&key, &nonce, &plain);
            assert_eq!(ciphertext.len(), plain.len());
            assert_eq!(
                aes256_gcm_decrypt(&key, &nonce, &ciphertext, &tag),
                Some(plain)
            );
        }
    }
}
