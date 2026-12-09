//! Framing of the SG reader protocol (streaming).

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::ERROR_CRC;

use winhook::hr_from_win32;

const SG_SYNC: u8 = 0xE0;
const SG_ESC: u8 = 0xD0;

/// Takes the next complete frame off `src`, unescaped and without the sync byte or checksum:
/// `[length, address, sequence, command, payload_len, payload...]`.
///
/// Leaves incomplete frames in `src` and returns `Ok(None)`. On framing or checksum errors,
/// advances past the corrupt bytes and returns `Err(ERROR_CRC)` so the caller can continue.
pub fn decode_frame(src: &mut Vec<u8>) -> Result<Option<Vec<u8>>, HRESULT> {
    if let Some(pos) = src.iter().position(|&b| b == SG_SYNC) {
        if pos > 0 {
            src.drain(..pos);
        }
    } else {
        src.clear();
        return Ok(None);
    }

    let mut out = Vec::with_capacity(64);
    let mut escape = false;

    for (idx, &byte) in src.iter().enumerate().skip(1) {
        let consumed = idx + 1;
        if byte == SG_SYNC {
            // Unexpected sync before frame finished: drop the broken fragment, keep the new sync.
            src.drain(..idx);
            return Err(hr_from_win32(ERROR_CRC));
        } else if byte == SG_ESC {
            escape = true;
            continue;
        } else if escape {
            out.push(byte.wrapping_add(1));
            escape = false;
        } else {
            out.push(byte);
        }

        let frame_len = out[0] as usize;
        if frame_len < 5 {
            src.drain(..consumed);
            return Err(hr_from_win32(ERROR_CRC));
        }

        if out.len() == frame_len + 1 {
            let sum: u8 = out[..frame_len]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            let expected = out.pop().unwrap();
            src.drain(..consumed);
            if sum != expected {
                return Err(hr_from_win32(ERROR_CRC));
            }
            // Payload length byte must fit within the frame body (header is 5 bytes).
            if out[4] as usize > frame_len - 5 {
                return Err(hr_from_win32(ERROR_CRC));
            }
            return Ok(Some(out));
        }
    }

    Ok(None)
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
        let body = [6, 0, 0xE0, 0xD0, 1, 0xE0];
        let mut wire = Vec::new();
        encode_frame(&mut wire, &body);
        assert_eq!(decode_frame(&mut wire).unwrap(), Some(body.to_vec()));
        assert!(wire.is_empty());

        encode_frame(&mut wire, &body);
        *wire.last_mut().unwrap() ^= 1;
        assert!(decode_frame(&mut wire).is_err());
        assert!(wire.is_empty());
    }

    #[test]
    fn streaming_handles_partial_coalesced_and_garbage_bytes() {
        let a = [5, 0, 1, 0x40, 0];
        let b = [6, 0, 2, 0x42, 1, 0xAB];
        let mut wire = vec![0x11, 0x22]; // leading garbage
        encode_frame(&mut wire, &a);
        encode_frame(&mut wire, &b);

        // Feed split across two chunks
        let split = 5;
        let mut buf = wire[..split].to_vec();
        assert_eq!(decode_frame(&mut buf).unwrap(), None);
        buf.extend_from_slice(&wire[split..]);

        assert_eq!(decode_frame(&mut buf).unwrap(), Some(a.to_vec()));
        assert_eq!(decode_frame(&mut buf).unwrap(), Some(b.to_vec()));
        assert_eq!(decode_frame(&mut buf).unwrap(), None);
        assert!(buf.is_empty());
    }

    #[test]
    fn resyncs_after_truncated_frame() {
        let valid = [5, 0, 7, 0x30, 0];
        let mut buf = vec![SG_SYNC, 5, 0, 1]; // truncated frame
        encode_frame(&mut buf, &valid);

        assert!(decode_frame(&mut buf).is_err());
        assert_eq!(decode_frame(&mut buf).unwrap(), Some(valid.to_vec()));
        assert!(buf.is_empty());
    }
}
