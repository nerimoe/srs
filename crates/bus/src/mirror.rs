//! Declarative request matching, reply patching, and generic wire framing for device mirrors.
//!
//! Used by `bus::Device` (on `srs.exe`) and `hook` (in the game process) so requests can be
//! matched and patched from mirrored `State` values in shared memory without running plugin code.

pub const MAX_MIRROR_SLOTS: usize = 16;
pub const MIRROR_WORDS: usize = 32;
pub const MIRROR_MAX_LEN: usize = MIRROR_WORDS * 8;
pub const MIRROR_KEY_MAX: usize = 32;
pub const MIRROR_PATCH_MAX: usize = 4;
pub const MIRROR_SPEC_WORDS: usize = 12;

pub const MIRROR_RING_CAP: usize = 512;

/// How long a read of a [pending](crate::State::is_pending) answer waits for the new one before
/// it takes the current one. About what a rebuild takes; it also bounds the wait if `srs.exe`
/// stops answering.
pub const MIRROR_PENDING_WAIT: std::time::Duration = std::time::Duration::from_micros(100);

/// A broken fragment that [`WireFraming::take_frame`] dropped from a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedFrame;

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

/// Framing discipline applied to serial mirror and streaming packets.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FramingMode {
    /// Unframed raw bytes.
    #[default]
    Raw = 0,
    /// Synchronized by [`WireFraming::sync`] with optional byte-stuffing, length field, and checksum.
    Delimited = 1,
}

impl FramingMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Raw),
            1 => Some(Self::Delimited),
            _ => None,
        }
    }
}

/// Byte-stuffing transform applied whenever a payload byte matches `sync` or `esc`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EscapeMode {
    #[default]
    None = 0,
    /// Encoded as `[esc, byte.wrapping_add(esc_arg)]`; decoded by subtracting `esc_arg`.
    Add = 1,
    /// Encoded as `[esc, byte.wrapping_sub(esc_arg)]`; decoded by adding `esc_arg`.
    Sub = 2,
    /// Encoded and decoded as `[esc, byte ^ esc_arg]`.
    Xor = 3,
}

impl EscapeMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Add),
            2 => Some(Self::Sub),
            3 => Some(Self::Xor),
            _ => None,
        }
    }

    fn encode(self, b: u8, arg: u8) -> u8 {
        match self {
            Self::None => b,
            Self::Add => b.wrapping_add(arg),
            Self::Sub => b.wrapping_sub(arg),
            Self::Xor => b ^ arg,
        }
    }

    fn decode(self, b: u8, arg: u8) -> u8 {
        match self {
            Self::None => b,
            Self::Add => b.wrapping_sub(arg),
            Self::Sub => b.wrapping_add(arg),
            Self::Xor => b ^ arg,
        }
    }
}

/// Trailing single-byte checksum algorithm.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChecksumKind {
    #[default]
    None = 0,
    /// Wrapping sum of `body[checksum_start..]`.
    Sum = 1,
    /// Two's complement (`wrapping_neg`) of wrapping sum of `body[checksum_start..]`.
    NegSum = 2,
    /// Bitwise XOR of `body[checksum_start..]`.
    Xor = 3,
}

impl ChecksumKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Sum),
            2 => Some(Self::NegSum),
            3 => Some(Self::Xor),
            _ => None,
        }
    }

    fn compute(self, bytes: &[u8]) -> Option<u8> {
        match self {
            Self::None => None,
            Self::Sum => Some(bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b))),
            Self::NegSum => Some(bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)).wrapping_neg()),
            Self::Xor => Some(bytes.iter().fold(0u8, |a, &b| a ^ b)),
        }
    }
}

/// Generic declarative wire framing and checksum specification.
///
/// When `mode == FramingMode::Delimited`:
/// - Frames start on wire with `sync`.
/// - If `include_sync` is `true`, `body[0]` is `sync`; otherwise `sync` is omitted from `body`.
/// - Total unframed body length (excluding any trailing checksum) is
///   `body[len_offset] as usize + len_bias as usize`, and must be `>= min_body_len as usize`.
/// - When `checksum != ChecksumKind::None`, the checksum covers `body[checksum_start..body_len]`
///   and is written (escaped if needed) immediately after `body`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireFraming {
    pub mode: FramingMode,
    pub sync: u8,
    pub escape: EscapeMode,
    pub esc: u8,
    pub esc_arg: u8,
    pub include_sync: bool,
    pub len_offset: u8,
    pub len_bias: u8,
    pub min_body_len: u8,
    pub checksum: ChecksumKind,
    pub checksum_start: u8,
}

impl WireFraming {
    pub const RAW: Self = Self {
        mode: FramingMode::Raw,
        sync: 0,
        escape: EscapeMode::None,
        esc: 0,
        esc_arg: 0,
        include_sync: false,
        len_offset: 0,
        len_bias: 0,
        min_body_len: 0,
        checksum: ChecksumKind::None,
        checksum_start: 0,
    };

    fn from_bytes(bytes: &[u8; 11]) -> Option<Self> {
        Some(Self {
            mode: FramingMode::from_u8(bytes[0])?,
            sync: bytes[1],
            escape: EscapeMode::from_u8(bytes[2])?,
            esc: bytes[3],
            esc_arg: bytes[4],
            include_sync: bytes[5] != 0,
            len_offset: bytes[6],
            len_bias: bytes[7],
            min_body_len: bytes[8],
            checksum: ChecksumKind::from_u8(bytes[9])?,
            checksum_start: bytes[10],
        })
    }

    fn to_bytes(self) -> [u8; 11] {
        [
            self.mode as u8,
            self.sync,
            self.escape as u8,
            self.esc,
            self.esc_arg,
            u8::from(self.include_sync),
            self.len_offset,
            self.len_bias,
            self.min_body_len,
            self.checksum as u8,
            self.checksum_start,
        ]
    }

    /// Encodes an unframed `body` into `out`, returning the encoded byte count.
    pub fn encode(&self, body: &[u8], out: &mut [u8]) -> Option<usize> {
        let mut pos = 0usize;
        let ok = self.encode_with(body, |b| {
            let slot = out.get_mut(pos)?;
            *slot = b;
            pos += 1;
            Some(())
        });
        ok.map(|()| pos)
    }

    /// Appends an encoded frame for unframed `body` onto `dest`.
    pub fn encode_vec(&self, body: &[u8], dest: &mut Vec<u8>) -> bool {
        self.encode_with(body, |b| {
            dest.push(b);
            Some(())
        })
        .is_some()
    }

    fn encode_with(&self, body: &[u8], mut push: impl FnMut(u8) -> Option<()>) -> Option<()> {
        if self.mode == FramingMode::Raw {
            for &b in body {
                push(b)?;
            }
            return Some(());
        }
        if body.len() < self.min_body_len as usize {
            return None;
        }
        if self.include_sync && body.first().copied() != Some(self.sync) {
            return None;
        }
        push(self.sync)?;
        let start = usize::from(self.include_sync);
        let push_escaped = |b: u8, push: &mut dyn FnMut(u8) -> Option<()>| -> Option<()> {
            if self.escape != EscapeMode::None && (b == self.sync || b == self.esc) {
                push(self.esc)?;
                push(self.escape.encode(b, self.esc_arg))
            } else {
                push(b)
            }
        };
        for &b in &body[start..] {
            push_escaped(b, &mut push)?;
        }
        if self.checksum != ChecksumKind::None {
            let range = body.get(self.checksum_start as usize..)?;
            let chk = self.checksum.compute(range)?;
            push_escaped(chk, &mut push)?;
        }
        Some(())
    }

    /// Decodes one complete frame matching all bytes of `raw` into `out`, returning body length.
    pub fn decode_exact(&self, raw: &[u8], out: &mut [u8; MIRROR_MAX_LEN]) -> Option<usize> {
        if self.mode == FramingMode::Raw {
            if raw.len() > out.len() {
                return None;
            }
            out[..raw.len()].copy_from_slice(raw);
            return Some(raw.len());
        }
        if raw.first().copied() != Some(self.sync) {
            return None;
        }
        match self.decode_delimited_prefix(raw, out) {
            Ok(Some((consumed, body_len))) if consumed == raw.len() => Some(body_len),
            _ => None,
        }
    }

    /// Consumes the next complete valid frame from streaming buffer `src`.
    ///
    /// Returns `Ok(None)` when more bytes are needed, `Ok(Some(body))` on a valid frame (without
    /// checksum), or `Err(MalformedFrame)` after draining past a malformed fragment.
    pub fn take_frame(&self, src: &mut Vec<u8>) -> Result<Option<Vec<u8>>, MalformedFrame> {
        if self.mode == FramingMode::Raw {
            if src.is_empty() {
                return Ok(None);
            }
            return Ok(Some(std::mem::take(src)));
        }
        if let Some(pos) = src.iter().position(|&b| b == self.sync) {
            if pos > 0 {
                src.drain(..pos);
            }
        } else {
            src.clear();
            return Ok(None);
        }

        let mut buf = [0u8; 4096];
        match self.decode_delimited_prefix(src, &mut buf) {
            Ok(Some((consumed, body_len))) => {
                src.drain(..consumed);
                Ok(Some(buf[..body_len].to_vec()))
            }
            Ok(None) => Ok(None),
            Err(drop_bytes) => {
                src.drain(..drop_bytes);
                Err(MalformedFrame)
            }
        }
    }

    /// Decodes a single delimited frame starting at `raw[0] == self.sync` into `out`.
    ///
    /// - `Ok(Some((consumed_wire, body_len)))` on complete valid frame.
    /// - `Ok(None)` if `raw` ends cleanly mid-frame.
    /// - `Err(drop_wire)` indicating how many prefix bytes of `raw` are invalid and should be discarded.
    fn decode_delimited_prefix(
        &self,
        raw: &[u8],
        out: &mut [u8],
    ) -> Result<Option<(usize, usize)>, usize> {
        let mut len = 0usize;
        if self.include_sync {
            if out.is_empty() {
                return Err(1);
            }
            out[0] = self.sync;
            len = 1;
        }
        let mut escape = false;
        let has_checksum = self.checksum != ChecksumKind::None;
        let mut last_idx = 0usize;
        for (idx, &byte) in raw.iter().enumerate().skip(1) {
            last_idx = idx;
            let consumed = idx + 1;
            if byte == self.sync {
                // Unexpected sync: discard broken fragment while keeping the new sync byte.
                return Err(idx);
            }
            if self.escape != EscapeMode::None && byte == self.esc {
                if escape {
                    return Err(consumed);
                }
                escape = true;
                continue;
            }
            let val = if escape {
                escape = false;
                self.escape.decode(byte, self.esc_arg)
            } else {
                byte
            };
            if len >= out.len() {
                return Err(consumed);
            }
            out[len] = val;
            len += 1;
            if len > self.len_offset as usize {
                let body_len = out[self.len_offset as usize] as usize + self.len_bias as usize;
                if body_len < self.min_body_len as usize {
                    return Err(consumed);
                }
                let expected_total = body_len + usize::from(has_checksum);
                if len == expected_total {
                    if has_checksum {
                        let start = self.checksum_start as usize;
                        if start > body_len {
                            return Err(consumed);
                        }
                        let expected =
                            self.checksum.compute(&out[start..body_len]).ok_or(consumed)?;
                        if expected != out[body_len] {
                            return Err(consumed);
                        }
                    }
                    return Ok(Some((consumed, body_len)));
                }
            }
        }
        let _ = last_idx;
        Ok(None)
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
    pub framing: WireFraming,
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

    pub fn serial_req(framing: WireFraming, key_bytes: &[u8], key_mask: &[u8]) -> Self {
        Self {
            kind: MirrorKind::SerialReqReply,
            framing,
            key_bytes: key_bytes.to_vec(),
            key_mask: key_mask.to_vec(),
            ..Self::default()
        }
    }

    pub fn serial_stream(framing: WireFraming, period_us: u32) -> Self {
        Self { kind: MirrorKind::SerialStream, framing, code: period_us, ..Self::default() }
    }

    pub fn write_behind(framing: WireFraming, key_bytes: &[u8], key_mask: &[u8]) -> Self {
        Self {
            kind: MirrorKind::WriteBehind,
            framing,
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
    pub key_len: u8,
    pub exact_len: u8,
    pub copy_count: u8,
    pub code: u32,
    pub framing: WireFraming,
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
            key_len: spec.key_bytes.len() as u8,
            exact_len: spec.exact_len,
            copy_count: spec.patches.len() as u8,
            code: spec.code,
            framing: spec.framing,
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
        bytes[1] = self.key_len;
        bytes[2] = self.exact_len;
        bytes[3] = self.copy_count;
        bytes[4..8].copy_from_slice(&self.code.to_le_bytes());
        bytes[8..19].copy_from_slice(&self.framing.to_bytes());
        bytes[20..52].copy_from_slice(&self.key_bytes);
        bytes[52..84].copy_from_slice(&self.key_mask);
        bytes[84..88].copy_from_slice(&self.copy_src);
        bytes[88..92].copy_from_slice(&self.copy_dst);
        bytes[92..96].copy_from_slice(&self.copy_len);
        std::array::from_fn(|i| u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap()))
    }

    pub fn from_words(words: &[u64; MIRROR_SPEC_WORDS]) -> Self {
        let mut bytes = [0u8; MIRROR_SPEC_WORDS * 8];
        for (i, &w) in words.iter().enumerate() {
            bytes[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
        }
        let framing_bytes: [u8; 11] = bytes[8..19].try_into().unwrap();
        let mut out = Self {
            kind: bytes[0],
            key_len: bytes[1],
            exact_len: bytes[2],
            copy_count: bytes[3],
            code: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            framing: WireFraming::from_bytes(&framing_bytes).unwrap_or_default(),
            ..Self::default()
        };
        out.key_bytes.copy_from_slice(&bytes[20..52]);
        out.key_mask.copy_from_slice(&bytes[52..84]);
        out.copy_src.copy_from_slice(&bytes[84..88]);
        out.copy_dst.copy_from_slice(&bytes[88..92]);
        out.copy_len.copy_from_slice(&bytes[92..96]);
        out
    }

    pub fn kind(&self) -> MirrorKind {
        MirrorKind::from_u8(self.kind).unwrap_or(MirrorKind::None)
    }

    pub fn framing(&self) -> WireFraming {
        self.framing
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
pub fn decode_request(
    framing: WireFraming,
    raw: &[u8],
    out: &mut [u8; MIRROR_MAX_LEN],
) -> Option<usize> {
    framing.decode_exact(raw, out)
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
/// Applies `spec`'s declarative byte patches from `unframed_req` onto `raw_value` and encodes.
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
    let enc_len = encode_reply(spec.framing(), &unframed_out[..body_len], out)?;
    Some((enc_len, body_len))
}

pub fn encode_reply(framing: WireFraming, body: &[u8], out: &mut [u8]) -> Option<usize> {
    framing.encode(body, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAMING_LENGTH_BODY_SUM: WireFraming = WireFraming {
        mode: FramingMode::Delimited,
        sync: 0xE0,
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

    const FRAMING_HEADER_OFFSET_SUM: WireFraming = WireFraming {
        mode: FramingMode::Delimited,
        sync: 0xE0,
        escape: EscapeMode::Sub,
        esc: 0xD0,
        esc_arg: 1,
        include_sync: true,
        len_offset: 3,
        len_bias: 4,
        min_body_len: 4,
        checksum: ChecksumKind::Sum,
        checksum_start: 1,
    };

    const FRAMING_NEGSUM_STREAM: WireFraming = WireFraming {
        mode: FramingMode::Delimited,
        sync: 0xFF,
        escape: EscapeMode::Sub,
        esc: 0xFD,
        esc_arg: 1,
        include_sync: true,
        len_offset: 2,
        len_bias: 3,
        min_body_len: 3,
        checksum: ChecksumKind::NegSum,
        checksum_start: 0,
    };

    #[test]
    fn shm_spec_roundtrips_through_words() {
        let spec = MirrorSpec::serial_req(
            FRAMING_LENGTH_BODY_SUM,
            &[5, 0x00, 0x00, 0x42, 0x00],
            &[0xFF, 0xFF, 0x00, 0xFF, 0xFF],
        )
        .with_exact_len(5)
        .with_patch(2, 2, 1);
        let shm = ShmMirrorSpec::compile(&spec).unwrap();
        assert_eq!(ShmMirrorSpec::from_words(&shm.to_words()), shm);
        assert_eq!(shm.kind(), MirrorKind::SerialReqReply);
        assert_eq!(shm.framing(), FRAMING_LENGTH_BODY_SUM);
    }

    #[test]
    fn generic_framing_match_and_patch_handle_escape_bytes() {
        let spec = MirrorSpec::serial_req(
            FRAMING_LENGTH_BODY_SUM,
            &[5, 0x00, 0x00, 0x42, 0x00],
            &[0xFF, 0xFF, 0x00, 0xFF, 0xFF],
        )
        .with_exact_len(5)
        .with_patch(2, 2, 1);
        let shm = ShmMirrorSpec::compile(&spec).unwrap();
        let template_reply = [7u8, 0x00, 0x00, 0x42, 0x00, 0x01, 0x00];

        // Byte 0xE0 requires escaping both body and checksum on the wire.
        let mut req_wire = [0u8; 32];
        let req_len =
            FRAMING_LENGTH_BODY_SUM.encode(&[5, 0x00, 0xE0, 0x42, 0x00], &mut req_wire).unwrap();

        let mut unframed = [0u8; MIRROR_MAX_LEN];
        let ulen =
            decode_request(FRAMING_LENGTH_BODY_SUM, &req_wire[..req_len], &mut unframed).unwrap();
        assert!(matches_key(&shm, &unframed[..ulen]));

        let mut out_wire = [0u8; 64];
        let out_len =
            format_reply(&shm, &unframed[..ulen], &template_reply, &mut out_wire).unwrap();

        let mut decoded_reply = [0u8; MIRROR_MAX_LEN];
        let dlen =
            FRAMING_LENGTH_BODY_SUM.decode_exact(&out_wire[..out_len], &mut decoded_reply).unwrap();
        assert_eq!(&decoded_reply[..dlen], &[7u8, 0x00, 0xE0, 0x42, 0x00, 0x01, 0x00]);
    }

    #[test]
    fn generic_framing_roundtrips_all_escape_and_checksum_variants() {
        let mut wire = [0u8; 64];
        let mut dec = [0u8; MIRROR_MAX_LEN];

        for framing in [FRAMING_LENGTH_BODY_SUM, FRAMING_HEADER_OFFSET_SUM, FRAMING_NEGSUM_STREAM] {
            let body: Vec<u8> = match (framing.include_sync, framing.len_offset) {
                (false, 0) => vec![6, 0x00, 0xE0, 0xD0, 1, 0xE0],
                (true, 3) => vec![0xE0, 0x11, 0x01, 0x02, 0xD0, 0xE0],
                (true, 2) => vec![0xFF, 0x01, 0x02, 0xFD, 0xFF],
                _ => unreachable!(),
            };
            let n = framing.encode(&body, &mut wire).unwrap();
            let dn = framing.decode_exact(&wire[..n], &mut dec).unwrap();
            assert_eq!(&dec[..dn], body.as_slice());

            // Streaming decode skips junk prefix and stops cleanly on checksum corruption.
            let mut stream = vec![0x11, 0x22];
            stream.extend_from_slice(&wire[..n]);
            assert_eq!(framing.take_frame(&mut stream), Ok(Some(body.clone())));
            assert!(stream.is_empty());

            stream.extend_from_slice(&wire[..n]);
            *stream.last_mut().unwrap() ^= 1;
            assert_eq!(framing.take_frame(&mut stream), Err(MalformedFrame));
            assert!(stream.is_empty());
        }

        // Verify Add & Xor escape transforms and Xor checksum generically.
        let xor_framing = WireFraming {
            mode: FramingMode::Delimited,
            sync: 0xAA,
            escape: EscapeMode::Xor,
            esc: 0xBB,
            esc_arg: 0x20,
            include_sync: true,
            len_offset: 1,
            len_bias: 2,
            min_body_len: 2,
            checksum: ChecksumKind::Xor,
            checksum_start: 1,
        };
        let add_framing = WireFraming {
            escape: EscapeMode::Add,
            esc_arg: 3,
            checksum: ChecksumKind::Sum,
            ..xor_framing
        };
        let body = [0xAA, 0x03, 0xAA, 0xBB, 0x05];
        for f in [xor_framing, add_framing] {
            let n = f.encode(&body, &mut wire).unwrap();
            let dn = f.decode_exact(&wire[..n], &mut dec).unwrap();
            assert_eq!(&dec[..dn], &body);
        }
    }
}
