//! Declarative request matching, reply patching, and wire framing for device mirrors.
//!
//! Used by `bus::Device` (on `srs.exe`) and `hook` (in the game process) so requests can be
//! matched and patched from mirrored `State` values in shared memory without running plugin code.

pub const MAX_MIRROR_SLOTS: usize = 16;
pub const MIRROR_WORDS: usize = 32;
pub const MIRROR_MAX_LEN: usize = MIRROR_WORDS * 8;
pub const MIRROR_KEY_MAX: usize = 32;
pub const MIRROR_PATCH_MAX: usize = 4;
pub const MIRROR_SPEC_WORDS: usize = 11;

pub const MIRROR_RING_CAP: usize = 512;

/// One locally-answered mirror or write-behind event drained asynchronously by `srs.exe`.
#[derive(Clone, Copy, Debug)]
pub struct MirrorEvent<'a> {
    pub slot_idx: usize,
    pub slot_name: &'a str,
    pub kind: MirrorKind,
    pub code: u32,
    pub write_behind: bool,
    pub req: &'a [u8],
    pub reply: &'a [u8],
}

/// Request/response transport mode for a mirrored slot.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MirrorKind {
    #[default]
    None = 0,
    HidRead = 1,
    Ioctl = 2,
    SerialReqReply = 3,
    SerialStream = 4,
    WriteBehind = 5,
}

impl MirrorKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::HidRead),
            2 => Some(Self::Ioctl),
            3 => Some(Self::SerialReqReply),
            4 => Some(Self::SerialStream),
            5 => Some(Self::WriteBehind),
            _ => None,
        }
    }
}

/// Wire framing & checksum codec applied by the hook when matching requests or formatting replies.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WireCodec {
    #[default]
    Raw = 0,
    /// SEGA SG framing (`0xE0` sync, `0xD0` escape, unframed body `[len, ..., sum]`).
    Sg = 1,
    /// SEGA 837-15070 / 837-15093 framing (`0xE0` sync, `0xD0` escape, sum over `body[1..]`).
    Led15070 = 2,
    /// SEGA 837-15330 slider framing (`0xFF` sync, `0xFD` escape, negated sum over `body`).
    Slider = 3,
}

impl WireCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Raw),
            1 => Some(Self::Sg),
            2 => Some(Self::Led15070),
            3 => Some(Self::Slider),
            _ => None,
        }
    }
}

/// Copies `len` bytes from the unframed request at `src_offset` to the unframed reply at `dst_offset`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyPatch {
    pub src_offset: u8,
    pub dst_offset: u8,
    pub len: u8,
}

/// Declarative description of which requests match a mirrored `State` and how to format replies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MirrorSpec {
    pub kind: MirrorKind,
    pub codec: WireCodec,
    /// IOCTL code for [`MirrorKind::Ioctl`], or period in microseconds for [`MirrorKind::SerialStream`].
    pub code: u32,
    /// Required unframed request length, or `0` to match any length `>= key_bytes.len()`.
    pub exact_len: u8,
    pub key_bytes: Vec<u8>,
    pub key_mask: Vec<u8>,
    pub patches: Vec<CopyPatch>,
}

impl MirrorSpec {
    pub fn hid_read() -> Self {
        Self { kind: MirrorKind::HidRead, ..Self::default() }
    }

    pub fn ioctl(code: u32) -> Self {
        Self { kind: MirrorKind::Ioctl, code, ..Self::default() }
    }

    pub fn serial_req(codec: WireCodec, key_bytes: &[u8], key_mask: &[u8]) -> Self {
        Self {
            kind: MirrorKind::SerialReqReply,
            codec,
            key_bytes: key_bytes.to_vec(),
            key_mask: key_mask.to_vec(),
            ..Self::default()
        }
    }

    pub fn serial_stream(codec: WireCodec, period_us: u32) -> Self {
        Self { kind: MirrorKind::SerialStream, codec, code: period_us, ..Self::default() }
    }

    pub fn write_behind(codec: WireCodec, key_bytes: &[u8], key_mask: &[u8]) -> Self {
        Self {
            kind: MirrorKind::WriteBehind,
            codec,
            key_bytes: key_bytes.to_vec(),
            key_mask: key_mask.to_vec(),
            ..Self::default()
        }
    }

    pub fn with_exact_len(mut self, exact_len: u8) -> Self {
        self.exact_len = exact_len;
        self
    }

    pub fn with_patch(mut self, src_offset: u8, dst_offset: u8, len: u8) -> Self {
        self.patches.push(CopyPatch { src_offset, dst_offset, len });
        self
    }
}

/// Fixed-size compiled mirror specification stored inside shared-memory slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShmMirrorSpec {
    pub kind: u8,
    pub codec: u8,
    pub key_len: u8,
    pub exact_len: u8,
    pub copy_count: u8,
    pub _pad: [u8; 3],
    pub code: u32,
    pub key_bytes: [u8; MIRROR_KEY_MAX],
    pub key_mask: [u8; MIRROR_KEY_MAX],
    pub copy_src: [u8; MIRROR_PATCH_MAX],
    pub copy_dst: [u8; MIRROR_PATCH_MAX],
    pub copy_len: [u8; MIRROR_PATCH_MAX],
}

impl ShmMirrorSpec {
    pub fn compile(spec: &MirrorSpec) -> Result<Self, String> {
        if spec.key_bytes.len() > MIRROR_KEY_MAX {
            return Err(format!(
                "mirror key length {} exceeds {MIRROR_KEY_MAX}",
                spec.key_bytes.len()
            ));
        }
        if !spec.key_mask.is_empty() && spec.key_mask.len() != spec.key_bytes.len() {
            return Err("mirror key_mask length must match key_bytes length".into());
        }
        if spec.patches.len() > MIRROR_PATCH_MAX {
            return Err(format!(
                "mirror patch count {} exceeds {MIRROR_PATCH_MAX}",
                spec.patches.len()
            ));
        }
        let mut out = Self {
            kind: spec.kind as u8,
            codec: spec.codec as u8,
            key_len: spec.key_bytes.len() as u8,
            exact_len: spec.exact_len,
            copy_count: spec.patches.len() as u8,
            _pad: [0; 3],
            code: spec.code,
            ..Self::default()
        };
        out.key_bytes[..spec.key_bytes.len()].copy_from_slice(&spec.key_bytes);
        if spec.key_mask.is_empty() {
            out.key_mask[..spec.key_bytes.len()].fill(0xFF);
        } else {
            out.key_mask[..spec.key_mask.len()].copy_from_slice(&spec.key_mask);
        }
        for (i, p) in spec.patches.iter().enumerate() {
            out.copy_src[i] = p.src_offset;
            out.copy_dst[i] = p.dst_offset;
            out.copy_len[i] = p.len;
        }
        Ok(out)
    }

    pub fn to_words(&self) -> [u64; MIRROR_SPEC_WORDS] {
        let mut bytes = [0u8; MIRROR_SPEC_WORDS * 8];
        bytes[0] = self.kind;
        bytes[1] = self.codec;
        bytes[2] = self.key_len;
        bytes[3] = self.exact_len;
        bytes[4] = self.copy_count;
        bytes[8..12].copy_from_slice(&self.code.to_le_bytes());
        bytes[12..44].copy_from_slice(&self.key_bytes);
        bytes[44..76].copy_from_slice(&self.key_mask);
        bytes[76..80].copy_from_slice(&self.copy_src);
        bytes[80..84].copy_from_slice(&self.copy_dst);
        bytes[84..88].copy_from_slice(&self.copy_len);
        std::array::from_fn(|i| u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap()))
    }

    pub fn from_words(words: &[u64; MIRROR_SPEC_WORDS]) -> Self {
        let mut bytes = [0u8; MIRROR_SPEC_WORDS * 8];
        for (i, &w) in words.iter().enumerate() {
            bytes[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
        }
        let mut out = Self {
            kind: bytes[0],
            codec: bytes[1],
            key_len: bytes[2],
            exact_len: bytes[3],
            copy_count: bytes[4],
            _pad: [0; 3],
            code: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            ..Self::default()
        };
        out.key_bytes.copy_from_slice(&bytes[12..44]);
        out.key_mask.copy_from_slice(&bytes[44..76]);
        out.copy_src.copy_from_slice(&bytes[76..80]);
        out.copy_dst.copy_from_slice(&bytes[80..84]);
        out.copy_len.copy_from_slice(&bytes[84..88]);
        out
    }

    pub fn kind(&self) -> MirrorKind {
        MirrorKind::from_u8(self.kind).unwrap_or(MirrorKind::None)
    }

    pub fn codec(&self) -> WireCodec {
        WireCodec::from_u8(self.codec).unwrap_or(WireCodec::Raw)
    }
}

/// Request presented by a hook proxy for zero-allocation mirror lookup.
#[derive(Clone, Copy, Debug)]
pub enum MirrorQuery<'a> {
    HidRead,
    Ioctl { code: u32, input: &'a [u8] },
    SerialReq { raw_write: &'a [u8] },
    SerialStream { since_last_us: u32 },
    WriteBehind { raw_write: &'a [u8] },
}

/// Decodes a single complete framed request into `out`, returning its unframed body length.
/// Returns `None` if incomplete, malformed, or containing trailing bytes.
pub fn decode_request(
    codec: WireCodec,
    raw: &[u8],
    out: &mut [u8; MIRROR_MAX_LEN],
) -> Option<usize> {
    match codec {
        WireCodec::Raw => {
            if raw.len() > out.len() {
                return None;
            }
            out[..raw.len()].copy_from_slice(raw);
            Some(raw.len())
        }
        WireCodec::Sg => decode_sg(raw, out),
        WireCodec::Led15070 => decode_led15070(raw, out),
        WireCodec::Slider => decode_slider(raw, out),
    }
}

/// Checks whether an unframed request matches `spec`'s key/length pattern.
pub fn matches_key(spec: &ShmMirrorSpec, req: &[u8]) -> bool {
    let key_len = spec.key_len as usize;
    if key_len > MIRROR_KEY_MAX || req.len() < key_len {
        return false;
    }
    if spec.exact_len != 0 && req.len() != spec.exact_len as usize {
        return false;
    }
    for i in 0..key_len {
        let mask = spec.key_mask[i];
        if (req[i] & mask) != (spec.key_bytes[i] & mask) {
            return false;
        }
    }
    true
}

#[cfg(test)]
/// Applies `spec`'s declarative byte patches from `unframed_req` onto `body` and encodes with `codec`.
pub fn format_reply(
    spec: &ShmMirrorSpec,
    unframed_req: &[u8],
    raw_value: &[u8],
    out: &mut [u8],
) -> Option<usize> {
    let mut unframed = [0u8; MIRROR_MAX_LEN];
    format_reply_into(spec, unframed_req, raw_value, out, &mut unframed).map(|(enc_len, _)| enc_len)
}

/// Applies patches from `unframed_req` onto `raw_value`, writes the patched unframed reply into
/// `unframed_out`, encodes into wire `out`, and returns `(encoded_len, unframed_len)`.
pub fn format_reply_into(
    spec: &ShmMirrorSpec,
    unframed_req: &[u8],
    raw_value: &[u8],
    out: &mut [u8],
    unframed_out: &mut [u8; MIRROR_MAX_LEN],
) -> Option<(usize, usize)> {
    if raw_value.is_empty() && spec.kind() == MirrorKind::WriteBehind {
        return Some((0, 0));
    }
    if raw_value.len() > unframed_out.len() {
        return None;
    }
    let body_len = raw_value.len();
    unframed_out[..body_len].copy_from_slice(raw_value);
    let patches = (spec.copy_count as usize).min(MIRROR_PATCH_MAX);
    for i in 0..patches {
        let src = spec.copy_src[i] as usize;
        let dst = spec.copy_dst[i] as usize;
        let len = spec.copy_len[i] as usize;
        if src.checked_add(len)? > unframed_req.len() || dst.checked_add(len)? > body_len {
            return None;
        }
        unframed_out[dst..dst + len].copy_from_slice(&unframed_req[src..src + len]);
    }
    let enc_len = encode_reply(spec.codec(), &unframed_out[..body_len], out)?;
    Some((enc_len, body_len))
}

pub fn encode_reply(codec: WireCodec, body: &[u8], out: &mut [u8]) -> Option<usize> {
    match codec {
        WireCodec::Raw => {
            if body.len() > out.len() {
                return None;
            }
            out[..body.len()].copy_from_slice(body);
            Some(body.len())
        }
        WireCodec::Sg => encode_sg(body, out),
        WireCodec::Led15070 => encode_led15070(body, out),
        WireCodec::Slider => encode_slider(body, out),
    }
}

fn push_byte(out: &mut [u8], pos: &mut usize, b: u8) -> Option<()> {
    if *pos >= out.len() {
        return None;
    }
    out[*pos] = b;
    *pos += 1;
    Some(())
}

fn push_esc(out: &mut [u8], pos: &mut usize, esc: u8, sync: u8, b: u8) -> Option<()> {
    if b == sync || b == esc {
        push_byte(out, pos, esc)?;
        push_byte(out, pos, b.wrapping_sub(1))
    } else {
        push_byte(out, pos, b)
    }
}

fn decode_sg(raw: &[u8], out: &mut [u8; MIRROR_MAX_LEN]) -> Option<usize> {
    const SYNC: u8 = 0xE0;
    const ESC: u8 = 0xD0;
    if raw.first().copied() != Some(SYNC) {
        return None;
    }
    let mut len = 0usize;
    let mut escape = false;
    for (idx, &byte) in raw.iter().enumerate().skip(1) {
        if byte == SYNC {
            return None;
        } else if byte == ESC {
            if escape {
                return None;
            }
            escape = true;
            continue;
        }
        let val = if escape {
            escape = false;
            byte.wrapping_add(1)
        } else {
            byte
        };
        if len >= out.len() {
            return None;
        }
        out[len] = val;
        len += 1;
        let frame_len = out[0] as usize;
        if frame_len < 5 {
            return None;
        }
        if len == frame_len + 1 {
            if idx + 1 != raw.len() {
                return None;
            }
            let sum = out[..frame_len].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            if sum != out[frame_len] || out[4] as usize > frame_len - 5 {
                return None;
            }
            return Some(frame_len);
        }
    }
    None
}

fn encode_sg(body: &[u8], out: &mut [u8]) -> Option<usize> {
    const SYNC: u8 = 0xE0;
    const ESC: u8 = 0xD0;
    let mut pos = 0;
    push_byte(out, &mut pos, SYNC)?;
    let mut sum = 0u8;
    for &b in body {
        sum = sum.wrapping_add(b);
        push_esc(out, &mut pos, ESC, SYNC, b)?;
    }
    push_esc(out, &mut pos, ESC, SYNC, sum)?;
    Some(pos)
}

fn decode_led15070(raw: &[u8], out: &mut [u8; MIRROR_MAX_LEN]) -> Option<usize> {
    const SYNC: u8 = 0xE0;
    const ESC: u8 = 0xD0;
    if raw.first().copied() != Some(SYNC) {
        return None;
    }
    out[0] = SYNC;
    let mut len = 1usize;
    let mut escape = false;
    for (idx, &byte) in raw.iter().enumerate().skip(1) {
        if byte == SYNC {
            return None;
        } else if byte == ESC {
            if escape {
                return None;
            }
            escape = true;
            continue;
        }
        let val = if escape {
            escape = false;
            byte.wrapping_add(1)
        } else {
            byte
        };
        if len >= out.len() {
            return None;
        }
        out[len] = val;
        len += 1;
        if len >= 4 {
            let expected_total = out[3] as usize + 5;
            if len == expected_total {
                if idx + 1 != raw.len() {
                    return None;
                }
                let sum = out[1..len - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
                if sum != out[len - 1] {
                    return None;
                }
                return Some(len - 1);
            }
        }
    }
    None
}

fn encode_led15070(body: &[u8], out: &mut [u8]) -> Option<usize> {
    const SYNC: u8 = 0xE0;
    const ESC: u8 = 0xD0;
    if body.len() < 4 || body[0] != SYNC {
        return None;
    }
    let mut pos = 0;
    push_byte(out, &mut pos, SYNC)?;
    let mut sum = 0u8;
    for &b in &body[1..] {
        sum = sum.wrapping_add(b);
        push_esc(out, &mut pos, ESC, SYNC, b)?;
    }
    push_esc(out, &mut pos, ESC, SYNC, sum)?;
    Some(pos)
}

fn decode_slider(raw: &[u8], out: &mut [u8; MIRROR_MAX_LEN]) -> Option<usize> {
    const SYNC: u8 = 0xFF;
    const ESC: u8 = 0xFD;
    if raw.first().copied() != Some(SYNC) {
        return None;
    }
    out[0] = SYNC;
    let mut len = 1usize;
    let mut escape = false;
    for (idx, &byte) in raw.iter().enumerate().skip(1) {
        if byte == SYNC {
            return None;
        } else if byte == ESC {
            if escape {
                return None;
            }
            escape = true;
            continue;
        }
        let val = if escape {
            escape = false;
            byte.wrapping_add(1)
        } else {
            byte
        };
        if len >= out.len() {
            return None;
        }
        out[len] = val;
        len += 1;
        if len >= 3 && len == out[2] as usize + 4 {
            if idx + 1 != raw.len() {
                return None;
            }
            if out[..len].iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0 {
                return None;
            }
            return Some(len - 1);
        }
    }
    None
}

fn encode_slider(body: &[u8], out: &mut [u8]) -> Option<usize> {
    const SYNC: u8 = 0xFF;
    const ESC: u8 = 0xFD;
    if body.len() < 3 || body[0] != SYNC {
        return None;
    }
    let mut pos = 0;
    push_byte(out, &mut pos, SYNC)?;
    let mut sum = SYNC;
    for &b in &body[1..] {
        sum = sum.wrapping_add(b);
        push_esc(out, &mut pos, ESC, SYNC, b)?;
    }
    push_esc(out, &mut pos, ESC, SYNC, sum.wrapping_neg())?;
    Some(pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_spec_roundtrips_through_words() {
        let spec = MirrorSpec::serial_req(
            WireCodec::Sg,
            &[5, 0x00, 0x00, 0x42, 0x00],
            &[0xFF, 0xFF, 0x00, 0xFF, 0xFF],
        )
        .with_exact_len(5)
        .with_patch(2, 2, 1);
        let shm = ShmMirrorSpec::compile(&spec).unwrap();
        assert_eq!(ShmMirrorSpec::from_words(&shm.to_words()), shm);
        assert_eq!(shm.kind(), MirrorKind::SerialReqReply);
        assert_eq!(shm.codec(), WireCodec::Sg);
    }

    #[test]
    fn sg_decode_match_and_seq_patch_handle_escape_bytes() {
        let spec = MirrorSpec::serial_req(
            WireCodec::Sg,
            &[5, 0x00, 0x00, 0x42, 0x00],
            &[0xFF, 0xFF, 0x00, 0xFF, 0xFF],
        )
        .with_exact_len(5)
        .with_patch(2, 2, 1);
        let shm = ShmMirrorSpec::compile(&spec).unwrap();
        let template_reply = [7u8, 0x00, 0x00, 0x42, 0x00, 0x01, 0x00];

        // Sequence 0xE0 requires escaping both seq and checksum on the wire.
        let mut req_wire = [0u8; 32];
        let req_len = encode_sg(&[5, 0x00, 0xE0, 0x42, 0x00], &mut req_wire).unwrap();

        let mut unframed = [0u8; MIRROR_MAX_LEN];
        let ulen = decode_request(WireCodec::Sg, &req_wire[..req_len], &mut unframed).unwrap();
        assert!(matches_key(&shm, &unframed[..ulen]));

        let mut out_wire = [0u8; 64];
        let out_len =
            format_reply(&shm, &unframed[..ulen], &template_reply, &mut out_wire).unwrap();

        let mut decoded_reply = [0u8; MIRROR_MAX_LEN];
        let dlen = decode_sg(&out_wire[..out_len], &mut decoded_reply).unwrap();
        assert_eq!(&decoded_reply[..dlen], &[7u8, 0x00, 0xE0, 0x42, 0x00, 0x01, 0x00]);
    }

    #[test]
    fn led15070_and_slider_codecs_roundtrip() {
        let mut wire = [0u8; 64];
        let led_body = [0xE0, 0x11, 0x01, 0x02, 0xD0, 0xE0];
        let n = encode_led15070(&led_body, &mut wire).unwrap();
        let mut dec = [0u8; MIRROR_MAX_LEN];
        let dn = decode_led15070(&wire[..n], &mut dec).unwrap();
        assert_eq!(&dec[..dn], &led_body);

        let slider_body = [0xFF, 0x01, 0x02, 0xFD, 0xFF];
        let n = encode_slider(&slider_body, &mut wire).unwrap();
        let dn = decode_slider(&wire[..n], &mut dec).unwrap();
        assert_eq!(&dec[..dn], &slider_body);
    }
}
