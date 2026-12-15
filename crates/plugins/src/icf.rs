//! Minimal SEGA ALLS/Nu `amfs/ICF1` (and `ICF2`) header reader.
//!
//! Decrypts the AES-128-CBC ICF container, verifies length and IEEE CRC32, and extracts
//! the 4-char `game_id`, 3-char `platform_prefix`, and 1-byte `platform_gen`.

use std::path::Path;

const ICF_KEY: [u8; 16] = [
    0x09, 0xca, 0x5e, 0xfd, 0x30, 0xc9, 0xaa, 0xef, 0x38, 0x04, 0xd0, 0xa7, 0xe3, 0xfa, 0x71, 0x20,
];
const ICF_IV: [u8; 16] = [
    0xb1, 0x55, 0xc2, 0x2c, 0x2e, 0x7f, 0x04, 0x91, 0xfa, 0x7f, 0x0f, 0xdc, 0x21, 0x7a, 0xff, 0x90,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcfHeader {
    pub game_id: String,
    pub platform_prefix: String,
    pub platform_gen: u8,
}

/// Probes `amfs/ICF1` and `amfs/ICF2` in `game_dir` (and `root_dir` if different).
pub fn read_icf_from_dirs(game_dir: &Path, root_dir: &Path) -> Option<IcfHeader> {
    let dirs: &[&Path] = if game_dir == root_dir { &[game_dir] } else { &[game_dir, root_dir] };
    for dir in dirs {
        for name in ["ICF1", "ICF2"] {
            if let Ok(bytes) = std::fs::read(dir.join("amfs").join(name)) {
                if let Some(hdr) = parse_icf(&bytes) {
                    return Some(hdr);
                }
            }
        }
    }
    None
}

/// Result of checking an `amfs` folder for a readable `ICF1` / `ICF2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcfStatus {
    /// At least one of `ICF1` or `ICF2` exists and parses cleanly.
    Ok,
    /// Neither `ICF1` nor `ICF2` exists in the folder (or the folder does not exist).
    Missing,
    /// `ICF1` and/or `ICF2` exists, but none could be read and decrypted as a valid ICF.
    Invalid,
}

/// Checks `amfs_dir` for a valid `ICF1` or `ICF2`.
pub fn check_dir(amfs_dir: &Path) -> IcfStatus {
    let mut saw_any = false;
    for name in ["ICF1", "ICF2"] {
        let path = amfs_dir.join(name);
        if !path.exists() {
            continue;
        }
        saw_any = true;
        if std::fs::read(&path).is_ok_and(|bytes| parse_icf(&bytes).is_some()) {
            return IcfStatus::Ok;
        }
    }
    if saw_any {
        IcfStatus::Invalid
    } else {
        IcfStatus::Missing
    }
}

/// Decrypts an encrypted ICF file and extracts its header metadata if valid.
pub fn parse_icf(ciphertext: &[u8]) -> Option<IcfHeader> {
    if ciphertext.len() < 0x40 || ciphertext.len() % 16 != 0 {
        return None;
    }
    let plain = aes128_cbc_decrypt(&ICF_KEY, &ICF_IV, ciphertext);

    let declared_len = u32::from_le_bytes(plain[4..8].try_into().ok()?) as usize;
    if declared_len != plain.len() {
        return None;
    }
    let expected_crc = u32::from_le_bytes(plain[0..4].try_into().ok()?);
    if crc32(&plain[4..]) != expected_crc {
        return None;
    }

    let game_bytes = &plain[0x18..0x1c];
    let plat_bytes = &plain[0x1c..0x1f];
    if !game_bytes.iter().all(|b| b.is_ascii_alphanumeric())
        || !plat_bytes.iter().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let game_id = std::str::from_utf8(game_bytes).ok()?.to_ascii_uppercase();
    let platform_prefix = std::str::from_utf8(plat_bytes).ok()?.to_ascii_uppercase();
    Some(IcfHeader { game_id, platform_prefix, platform_gen: plain[0x1f] })
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
    0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
    0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
    0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
    0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
    0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
    0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
    0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
    0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
    0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
    0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
    0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
    0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
    0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
    0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
    0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
];

#[rustfmt::skip]
const INV_SBOX: [u8; 256] = [
    0x52,0x09,0x6a,0xd5,0x30,0x36,0xa5,0x38,0xbf,0x40,0xa3,0x9e,0x81,0xf3,0xd7,0xfb,
    0x7c,0xe3,0x39,0x82,0x9b,0x2f,0xff,0x87,0x34,0x8e,0x43,0x44,0xc4,0xde,0xe9,0xcb,
    0x54,0x7b,0x94,0x32,0xa6,0xc2,0x23,0x3d,0xee,0x4c,0x95,0x0b,0x42,0xfa,0xc3,0x4e,
    0x08,0x2e,0xa1,0x66,0x28,0xd9,0x24,0xb2,0x76,0x5b,0xa2,0x49,0x6d,0x8b,0xd1,0x25,
    0x72,0xf8,0xf6,0x64,0x86,0x68,0x98,0x16,0xd4,0xa4,0x5c,0xcc,0x5d,0x65,0xb6,0x92,
    0x6c,0x70,0x48,0x50,0xfd,0xed,0xb9,0xda,0x5e,0x15,0x46,0x57,0xa7,0x8d,0x9d,0x84,
    0x90,0xd8,0xab,0x00,0x8c,0xbc,0xd3,0x0a,0xf7,0xe4,0x58,0x05,0xb8,0xb3,0x45,0x06,
    0xd0,0x2c,0x1e,0x8f,0xca,0x3f,0x0f,0x02,0xc1,0xaf,0xbd,0x03,0x01,0x13,0x8a,0x6b,
    0x3a,0x91,0x11,0x41,0x4f,0x67,0xdc,0xea,0x97,0xf2,0xcf,0xce,0xf0,0xb4,0xe6,0x73,
    0x96,0xac,0x74,0x22,0xe7,0xad,0x35,0x85,0xe2,0xf9,0x37,0xe8,0x1c,0x75,0xdf,0x6e,
    0x47,0xf1,0x1a,0x71,0x1d,0x29,0xc5,0x89,0x6f,0xb7,0x62,0x0e,0xaa,0x18,0xbe,0x1b,
    0xfc,0x56,0x3e,0x4b,0xc6,0xd2,0x79,0x20,0x9a,0xdb,0xc0,0xfe,0x78,0xcd,0x5a,0xf4,
    0x1f,0xdd,0xa8,0x33,0x88,0x07,0xc7,0x31,0xb1,0x12,0x10,0x59,0x27,0x80,0xec,0x5f,
    0x60,0x51,0x7f,0xa9,0x19,0xb5,0x4a,0x0d,0x2d,0xe5,0x7a,0x9f,0x93,0xc9,0x9c,0xef,
    0xa0,0xe0,0x3b,0x4d,0xae,0x2a,0xf5,0xb0,0xc8,0xeb,0xbb,0x3c,0x83,0x53,0x99,0x61,
    0x17,0x2b,0x04,0x7e,0xba,0x77,0xd6,0x26,0xe1,0x69,0x14,0x63,0x55,0x21,0x0c,0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

fn expand_key(key: &[u8; 16]) -> [[u8; 16]; 11] {
    let mut rk = [[0u8; 16]; 11];
    rk[0] = *key;
    for r in 1..=10 {
        let prev = rk[r - 1];
        let mut cur = [0u8; 16];
        cur[0] = prev[0] ^ SBOX[prev[13] as usize] ^ RCON[r - 1];
        cur[1] = prev[1] ^ SBOX[prev[14] as usize];
        cur[2] = prev[2] ^ SBOX[prev[15] as usize];
        cur[3] = prev[3] ^ SBOX[prev[12] as usize];
        for i in 4..16 {
            cur[i] = prev[i] ^ cur[i - 4];
        }
        rk[r] = cur;
    }
    rk
}

#[inline]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ if x & 0x80 != 0 { 0x1b } else { 0 }
}

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}

fn add_round_key(s: &mut [u8; 16], rk: &[u8; 16]) {
    for i in 0..16 {
        s[i] ^= rk[i];
    }
}

fn inv_shift_rows(s: &mut [u8; 16]) {
    let t = *s;
    s[1] = t[13];
    s[5] = t[1];
    s[9] = t[5];
    s[13] = t[9];
    s[2] = t[10];
    s[6] = t[14];
    s[10] = t[2];
    s[14] = t[6];
    s[3] = t[7];
    s[7] = t[11];
    s[11] = t[15];
    s[15] = t[3];
}

fn inv_mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = c * 4;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        s[i] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
        s[i + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
        s[i + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
        s[i + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
    }
}

fn aes128_decrypt_block(block: &[u8; 16], rk: &[[u8; 16]; 11]) -> [u8; 16] {
    let mut s = *block;
    add_round_key(&mut s, &rk[10]);
    for r in (1..=9).rev() {
        inv_shift_rows(&mut s);
        for b in &mut s {
            *b = INV_SBOX[*b as usize];
        }
        add_round_key(&mut s, &rk[r]);
        inv_mix_columns(&mut s);
    }
    inv_shift_rows(&mut s);
    for b in &mut s {
        *b = INV_SBOX[*b as usize];
    }
    add_round_key(&mut s, &rk[0]);
    s
}

fn aes128_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let rk = expand_key(key);
    let mut out = Vec::with_capacity(data.len());
    let mut prev = *iv;
    for chunk in data.chunks_exact(16) {
        let ct: [u8; 16] = chunk.try_into().unwrap();
        let mut pt = aes128_decrypt_block(&ct, &rk);
        for i in 0..16 {
            pt[i] ^= prev[i];
        }
        out.extend_from_slice(&pt);
        prev = ct;
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn shift_rows(s: &mut [u8; 16]) {
        let t = *s;
        s[1] = t[5];
        s[5] = t[9];
        s[9] = t[13];
        s[13] = t[1];
        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];
        s[3] = t[15];
        s[7] = t[3];
        s[11] = t[7];
        s[15] = t[11];
    }

    fn mix_columns(s: &mut [u8; 16]) {
        for c in 0..4 {
            let i = c * 4;
            let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
            s[i] = gf_mul(a0, 2) ^ gf_mul(a1, 3) ^ a2 ^ a3;
            s[i + 1] = a0 ^ gf_mul(a1, 2) ^ gf_mul(a2, 3) ^ a3;
            s[i + 2] = a0 ^ a1 ^ gf_mul(a2, 2) ^ gf_mul(a3, 3);
            s[i + 3] = gf_mul(a0, 3) ^ a1 ^ a2 ^ gf_mul(a3, 2);
        }
    }

    fn aes128_encrypt_block(block: &[u8; 16], rk: &[[u8; 16]; 11]) -> [u8; 16] {
        let mut s = *block;
        add_round_key(&mut s, &rk[0]);
        for r in 1..=9 {
            for b in &mut s {
                *b = SBOX[*b as usize];
            }
            shift_rows(&mut s);
            mix_columns(&mut s);
            add_round_key(&mut s, &rk[r]);
        }
        for b in &mut s {
            *b = SBOX[*b as usize];
        }
        shift_rows(&mut s);
        add_round_key(&mut s, &rk[10]);
        s
    }

    pub(crate) fn make_test_icf(game_id: &[u8; 4], plat: &[u8; 3], plat_gen: u8) -> Vec<u8> {
        let mut plain = vec![0u8; 0x40];
        plain[4..8].copy_from_slice(&(0x40u32).to_le_bytes());
        plain[0x18..0x1c].copy_from_slice(game_id);
        plain[0x1c..0x1f].copy_from_slice(plat);
        plain[0x1f] = plat_gen;
        let c = crc32(&plain[4..]);
        plain[0..4].copy_from_slice(&c.to_le_bytes());

        let rk = expand_key(&ICF_KEY);
        let mut out = Vec::with_capacity(plain.len());
        let mut prev = ICF_IV;
        for chunk in plain.chunks_exact(16) {
            let mut blk: [u8; 16] = chunk.try_into().unwrap();
            for i in 0..16 {
                blk[i] ^= prev[i];
            }
            let ct = aes128_encrypt_block(&blk, &rk);
            out.extend_from_slice(&ct);
            prev = ct;
        }
        out
    }

    #[test]
    fn roundtrips_icf_header_and_rejects_corruption() {
        let enc = make_test_icf(b"SDGA", b"ACA", 0);
        let hdr = parse_icf(&enc).expect("valid ICF should parse");
        assert_eq!(hdr.game_id, "SDGA");
        assert_eq!(hdr.platform_prefix, "ACA");
        assert_eq!(hdr.platform_gen, 0);

        let mut bad = enc.clone();
        bad[0] ^= 0xff;
        assert!(parse_icf(&bad).is_none());
    }

    #[test]
    fn check_dir_distinguishes_missing_invalid_and_valid_icf() {
        let dir = std::env::temp_dir().join(format!("srs-icf-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(check_dir(&dir), IcfStatus::Missing);

        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(check_dir(&dir), IcfStatus::Missing);

        let icf1 = dir.join("ICF1");
        let icf2 = dir.join("ICF2");
        std::fs::write(&icf1, b"not an icf").unwrap();
        assert_eq!(check_dir(&dir), IcfStatus::Invalid);

        std::fs::write(&icf2, make_test_icf(b"SDEZ", b"ACA", 1)).unwrap();
        assert_eq!(check_dir(&dir), IcfStatus::Ok);

        std::fs::remove_file(&icf2).unwrap();
        std::fs::write(&icf1, make_test_icf(b"SDEZ", b"ACA", 1)).unwrap();
        assert_eq!(check_dir(&dir), IcfStatus::Ok);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
