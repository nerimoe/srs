//! Framing of the SG reader protocol.

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::ERROR_CRC;

use winhook::hr_from_win32;

const SG_SYNC: u8 = 0xE0;
const SG_ESC: u8 = 0xD0;

/// Returns the frame without sync byte and checksum: length, address, sequence number, command,
/// payload length, payload.
pub fn decode_frame(raw: &[u8]) -> Result<Vec<u8>, HRESULT> {
    if raw.is_empty() || raw[0] != SG_SYNC {
        return Err(hr_from_win32(ERROR_CRC));
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 1usize;
    while i < raw.len() {
        let b = raw[i];
        i += 1;
        if b == SG_SYNC {
            return Err(hr_from_win32(ERROR_CRC));
        } else if b == SG_ESC {
            if i >= raw.len() {
                return Err(hr_from_win32(ERROR_CRC));
            }
            out.push(raw[i].wrapping_add(1));
            i += 1;
        } else {
            out.push(b);
        }
    }
    if out.len() < 2 || out.len() != (out[0] as usize) + 1 {
        return Err(hr_from_win32(ERROR_CRC));
    }
    let sum: u8 = out[..out.len() - 1]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    if sum != *out.last().unwrap() {
        return Err(hr_from_win32(ERROR_CRC));
    }
    out.pop();
    Ok(out)
}

pub fn encode_frame(dest: &mut Vec<u8>, body: &[u8]) {
    dest.push(SG_SYNC);
    let mut sum = 0u8;
    for &b in body {
        sum = sum.wrapping_add(b);
        push_esc(dest, b);
    }
    push_esc(dest, sum);
}

fn push_esc(dest: &mut Vec<u8>, b: u8) {
    if b == SG_SYNC || b == SG_ESC {
        dest.push(SG_ESC);
        dest.push(b.wrapping_sub(1));
    } else {
        dest.push(b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_with_escape_bytes() {
        let body = [6, 0, 0xE0, 0xD0, 3, 0];
        let mut wire = Vec::new();
        encode_frame(&mut wire, &body);
        assert_eq!(decode_frame(&wire).unwrap(), body);
        *wire.last_mut().unwrap() ^= 1;
        assert!(decode_frame(&wire).is_err());
    }
}
