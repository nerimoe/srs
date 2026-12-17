//! Framing of the SG reader protocol (streaming).

use bus::{ChecksumKind, EscapeMode, FramingMode, WireFraming};
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::ERROR_CRC;

use winhook::hr_from_win32;

const SG_SYNC: u8 = 0xE0;

pub(super) const FRAMING: WireFraming = WireFraming {
    mode: FramingMode::Delimited,
    sync: SG_SYNC,
    escape: EscapeMode::Sub,
    esc: 0xD0,
    esc_arg: 1,
    include_sync: false,
    len_offset: 0,
    len_bias: 0,
    min_body_len: 5,
    checksum: ChecksumKind::Sum,
    checksum_start: 0,
};

/// Takes the next complete frame off `src`, unescaped and without the sync byte or checksum:
/// `[length, address, sequence, command, payload_len, payload...]`.
///
/// Leaves incomplete frames in `src` and returns `Ok(None)`. On framing or checksum errors,
/// advances past the corrupt bytes and returns `Err(ERROR_CRC)` so the caller can continue.
pub fn decode_frame(src: &mut Vec<u8>) -> Result<Option<Vec<u8>>, HRESULT> {
    let Some(out) = FRAMING.take_frame(src).map_err(|()| hr_from_win32(ERROR_CRC))? else {
        return Ok(None);
    };
    if out[4] as usize > out.len() - 5 {
        return Err(hr_from_win32(ERROR_CRC));
    }
    Ok(Some(out))
}

pub fn encode_frame(dest: &mut Vec<u8>, body: &[u8]) {
    let _ = FRAMING.encode_vec(body, dest);
}

/// The parts of a request, as `decode_frame` returns it: address, sequence, command and payload.
pub fn split(frame: &[u8]) -> Option<(u8, u8, u8, &[u8])> {
    let &[_, addr, seq, code, len, ref payload @ ..] = frame else {
        return None;
    };
    Some((addr, seq, code, &payload[..payload.len().min(len as usize)]))
}

/// The body of an answer to the request `seq` for `code` at `addr`, as the board makes it.
pub fn reply_body(addr: u8, seq: u8, code: u8, status: u8, payload: &[u8]) -> Vec<u8> {
    let n = payload.len() as u8;
    [&[6 + n, addr, seq, code, status, n][..], payload].concat()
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
