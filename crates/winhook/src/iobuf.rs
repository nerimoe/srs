use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, E_FAIL, S_OK};

#[inline]
pub const fn hr_from_win32(err: u32) -> HRESULT {
    if err == 0 {
        S_OK
    } else {
        ((err & 0x0000_FFFF) | (7 << 16) | 0x8000_0000) as HRESULT
    }
}

#[inline]
pub const fn hr_to_win32(hr: HRESULT) -> u32 {
    if hr >= 0 {
        0
    } else if ((hr as u32) >> 16) & 0x1FFF == 7 {
        (hr as u32) & 0xFFFF
    } else {
        hr as u32
    }
}

#[inline]
pub const fn succeeded(hr: HRESULT) -> bool {
    hr >= 0
}

#[inline]
pub const fn failed(hr: HRESULT) -> bool {
    hr < 0
}

/// Mutable byte buffer with cursor position (safe Rust counterpart to capnhook `struct iobuf`).
#[derive(Debug)]
pub struct IoBuf<'a> {
    pub bytes: &'a mut [u8],
    pub pos: usize,
}

impl<'a> IoBuf<'a> {
    pub fn new(bytes: &'a mut [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    pub fn written(&self) -> &[u8] {
        &self.bytes[..self.pos]
    }

    pub fn write(&mut self, src: &[u8]) -> HRESULT {
        if src.len() > self.remaining() {
            return hr_from_win32(ERROR_INSUFFICIENT_BUFFER);
        }
        self.bytes[self.pos..self.pos + src.len()].copy_from_slice(src);
        self.pos += src.len();
        S_OK
    }

    pub fn write_u8(&mut self, val: u8) -> HRESULT {
        self.write(&[val])
    }

    pub fn write_le16(&mut self, val: u16) -> HRESULT {
        self.write(&val.to_le_bytes())
    }

    pub fn write_be16(&mut self, val: u16) -> HRESULT {
        self.write(&val.to_be_bytes())
    }

    pub fn write_le32(&mut self, val: u32) -> HRESULT {
        self.write(&val.to_le_bytes())
    }

    pub fn write_be32(&mut self, val: u32) -> HRESULT {
        self.write(&val.to_be_bytes())
    }

    pub fn write_be64(&mut self, val: u64) -> HRESULT {
        self.write(&val.to_be_bytes())
    }

    /// Shift as many bytes as fit from `src` (a Vec or slice queue) into `self`.
    pub fn shift_from_vec(&mut self, src: &mut Vec<u8>) -> usize {
        let count = self.remaining().min(src.len());
        if count == 0 {
            return 0;
        }
        self.bytes[self.pos..self.pos + count].copy_from_slice(&src[..count]);
        self.pos += count;
        src.drain(..count);
        count
    }
}

/// Immutable byte buffer with read cursor (safe Rust counterpart to `struct const_iobuf`).
#[derive(Debug)]
pub struct ConstIoBuf<'a> {
    pub bytes: &'a [u8],
    pub pos: usize,
}

impl<'a> ConstIoBuf<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    pub fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    pub fn read_exact(&mut self, dst: &mut [u8]) -> HRESULT {
        if dst.len() > self.remaining() {
            return E_FAIL;
        }
        dst.copy_from_slice(&self.bytes[self.pos..self.pos + dst.len()]);
        self.pos += dst.len();
        S_OK
    }

    pub fn read_u8(&mut self) -> Result<u8, HRESULT> {
        let mut b = [0u8; 1];
        let hr = self.read_exact(&mut b);
        if failed(hr) {
            Err(hr)
        } else {
            Ok(b[0])
        }
    }

    pub fn read_le16(&mut self) -> Result<u16, HRESULT> {
        let mut b = [0u8; 2];
        let hr = self.read_exact(&mut b);
        if failed(hr) {
            Err(hr)
        } else {
            Ok(u16::from_le_bytes(b))
        }
    }

    pub fn read_be16(&mut self) -> Result<u16, HRESULT> {
        let mut b = [0u8; 2];
        let hr = self.read_exact(&mut b);
        if failed(hr) {
            Err(hr)
        } else {
            Ok(u16::from_be_bytes(b))
        }
    }

    pub fn read_le32(&mut self) -> Result<u32, HRESULT> {
        let mut b = [0u8; 4];
        let hr = self.read_exact(&mut b);
        if failed(hr) {
            Err(hr)
        } else {
            Ok(u32::from_le_bytes(b))
        }
    }

    pub fn read_be32(&mut self) -> Result<u32, HRESULT> {
        let mut b = [0u8; 4];
        let hr = self.read_exact(&mut b);
        if failed(hr) {
            Err(hr)
        } else {
            Ok(u32::from_be_bytes(b))
        }
    }

    pub fn read_be64(&mut self) -> Result<u64, HRESULT> {
        let mut b = [0u8; 8];
        let hr = self.read_exact(&mut b);
        if failed(hr) {
            Err(hr)
        } else {
            Ok(u64::from_be_bytes(b))
        }
    }
}
