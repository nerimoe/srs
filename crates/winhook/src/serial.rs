use std::ptr;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Devices::Communication::COMMTIMEOUTS;
use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, HANDLE, S_OK};

const fn serial_ctl(func: u32) -> u32 {
    (0x001B << 16) | (func << 2)
}

pub const IOCTL_SERIAL_SET_BAUD_RATE: u32 = serial_ctl(1);
pub const IOCTL_SERIAL_SET_QUEUE_SIZE: u32 = serial_ctl(2);
pub const IOCTL_SERIAL_SET_LINE_CONTROL: u32 = serial_ctl(3);
pub const IOCTL_SERIAL_SET_TIMEOUTS: u32 = serial_ctl(7);
pub const IOCTL_SERIAL_GET_TIMEOUTS: u32 = serial_ctl(8);
pub const IOCTL_SERIAL_SET_DTR: u32 = serial_ctl(9);
pub const IOCTL_SERIAL_CLR_DTR: u32 = serial_ctl(10);
pub const IOCTL_SERIAL_SET_RTS: u32 = serial_ctl(12);
pub const IOCTL_SERIAL_CLR_RTS: u32 = serial_ctl(13);
pub const IOCTL_SERIAL_SET_WAIT_MASK: u32 = serial_ctl(17);
pub const IOCTL_SERIAL_WAIT_ON_MASK: u32 = serial_ctl(18);
pub const IOCTL_SERIAL_PURGE: u32 = serial_ctl(19);
pub const IOCTL_SERIAL_GET_BAUD_RATE: u32 = serial_ctl(20);
pub const IOCTL_SERIAL_GET_LINE_CONTROL: u32 = serial_ctl(21);
pub const IOCTL_SERIAL_SET_CHARS: u32 = serial_ctl(23);
pub const IOCTL_SERIAL_SET_HANDFLOW: u32 = serial_ctl(25);
pub const IOCTL_SERIAL_GET_MODEMSTATUS: u32 = serial_ctl(26);
pub const IOCTL_SERIAL_GET_COMMSTATUS: u32 = serial_ctl(27);

use std::time::Duration;

use crate::iobuf::hr_from_win32;
use crate::iohook::{iohook_open_nul_fd, Irp, IrpOp, SerialStatus};

/// Pure-Rust virtual UART / COM port emulation (replaces `capnhook/hooklib/uart`).
pub struct VirtualUart {
    pub port_no: u32,
    pub fd: HANDLE,
    pub baud_rate: u32,
    pub stop_bits: u8,
    pub parity: u8,
    pub word_length: u8,
    pub timeouts: COMMTIMEOUTS,
    pub wait_mask: u32,
    pub written: Vec<u8>,
    pub readable: Vec<u8>,
}

unsafe impl Send for VirtualUart {}

impl VirtualUart {
    pub fn new(port_no: u32) -> Result<Self, HRESULT> {
        let fd = iohook_open_nul_fd()?;
        Ok(Self {
            port_no,
            fd,
            baud_rate: 115200,
            stop_bits: 0,
            parity: 0,
            word_length: 8,
            timeouts: COMMTIMEOUTS {
                ReadIntervalTimeout: 0,
                ReadTotalTimeoutMultiplier: 0,
                ReadTotalTimeoutConstant: 0,
                WriteTotalTimeoutMultiplier: 0,
                WriteTotalTimeoutConstant: 0,
            },
            wait_mask: 0,
            written: Vec::with_capacity(512),
            readable: Vec::with_capacity(512),
        })
    }

    pub fn matches_com_port(name: &str, port_no: u32) -> bool {
        let trimmed =
            name.strip_prefix(r"\\.\").or_else(|| name.strip_prefix(r"\??\")).unwrap_or(name);
        let trimmed = trimmed.strip_suffix(':').unwrap_or(trimmed);
        // Called with every path the game opens, so the split must not assume ASCII.
        let Some((prefix, number)) = trimmed.split_at_checked(3) else {
            return false;
        };
        prefix.eq_ignore_ascii_case("COM") && number.parse() == Ok(port_no)
    }

    /// How long a read of `len` bytes waits for the first byte when there is none, as the game
    /// set it with `SetCommTimeouts`. `None`: nothing says when it ends.
    pub fn read_wait(&self, len: usize) -> Option<Duration> {
        let t = &self.timeouts;
        let (interval, per_byte, fixed) =
            (t.ReadIntervalTimeout, t.ReadTotalTimeoutMultiplier, t.ReadTotalTimeoutConstant);
        let ms = match (interval, per_byte, fixed) {
            // What is there, at once.
            (u32::MAX, 0, 0) => 0,
            // What is there at once, or the first byte that comes in this time.
            (u32::MAX, u32::MAX, _) if fixed != 0 && fixed != u32::MAX => u64::from(fixed),
            _ => u64::from(per_byte) * len as u64 + u64::from(fixed),
        };
        match (interval, ms) {
            (u32::MAX, 0) => Some(Duration::ZERO),
            (_, 0) => None,
            (_, ms) => Some(Duration::from_millis(ms)),
        }
    }

    pub fn handle_irp(&mut self, irp: &mut Irp) -> HRESULT {
        match irp.op {
            IrpOp::Open => {
                irp.fd = self.fd;
                S_OK
            }
            IrpOp::Close => S_OK,
            IrpOp::Read => unsafe {
                let mut dst = irp.read_iobuf();
                dst.shift_from_vec(&mut self.readable);
                irp.read_pos = dst.pos;
                S_OK
            },
            IrpOp::Write => unsafe {
                let data = irp.read_write_bytes();
                self.written.extend_from_slice(data);
                irp.write_pos = irp.write_len;
                S_OK
            },
            IrpOp::Ioctl => self.handle_ioctl(irp),
            IrpOp::Ftype => {
                irp.file_type = windows_sys::Win32::Storage::FileSystem::FILE_TYPE_CHAR;
                S_OK
            }
            _ => hr_from_win32(ERROR_INVALID_FUNCTION),
        }
    }

    pub fn handle_ioctl(&mut self, irp: &mut Irp) -> HRESULT {
        unsafe {
            match irp.ioctl {
                IOCTL_SERIAL_GET_BAUD_RATE => irp.write_read_bytes(&self.baud_rate.to_le_bytes()),
                IOCTL_SERIAL_SET_BAUD_RATE => {
                    let data = irp.read_write_bytes();
                    if data.len() >= 4 {
                        self.baud_rate = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    }
                    S_OK
                }
                IOCTL_SERIAL_GET_LINE_CONTROL => {
                    irp.write_read_bytes(&[self.stop_bits, self.parity, self.word_length])
                }
                IOCTL_SERIAL_SET_LINE_CONTROL => {
                    let data = irp.read_write_bytes();
                    if data.len() >= 3 {
                        self.stop_bits = data[0];
                        self.parity = data[1];
                        self.word_length = data[2];
                    }
                    S_OK
                }
                IOCTL_SERIAL_GET_TIMEOUTS => {
                    let raw = std::slice::from_raw_parts(
                        &self.timeouts as *const COMMTIMEOUTS as *const u8,
                        std::mem::size_of::<COMMTIMEOUTS>(),
                    );
                    irp.write_read_bytes(raw)
                }
                IOCTL_SERIAL_SET_TIMEOUTS => {
                    let data = irp.read_write_bytes();
                    if data.len() >= std::mem::size_of::<COMMTIMEOUTS>() {
                        ptr::copy_nonoverlapping(
                            data.as_ptr(),
                            &mut self.timeouts as *mut COMMTIMEOUTS as *mut u8,
                            std::mem::size_of::<COMMTIMEOUTS>(),
                        );
                    }
                    S_OK
                }
                IOCTL_SERIAL_GET_COMMSTATUS => {
                    let st = SerialStatus {
                        errors: 0,
                        hold_reasons: 0,
                        amount_in_in_queue: self.readable.len() as u32,
                        amount_in_out_queue: self.written.len() as u32,
                        eof_received: 0,
                        wait_for_immediate: 0,
                    };
                    let raw = std::slice::from_raw_parts(
                        &st as *const SerialStatus as *const u8,
                        std::mem::size_of::<SerialStatus>(),
                    );
                    irp.write_read_bytes(raw)
                }
                IOCTL_SERIAL_PURGE => {
                    let data = irp.read_write_bytes();
                    let flags = if data.len() >= 4 {
                        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
                    } else {
                        0x0F
                    };
                    if flags & 0x08 != 0 {
                        self.readable.clear();
                    }
                    if flags & 0x04 != 0 {
                        self.written.clear();
                    }
                    S_OK
                }
                IOCTL_SERIAL_GET_MODEMSTATUS => {
                    // CTS | DSR | RLSD online
                    irp.write_read_bytes(&0x0000_00B0u32.to_le_bytes())
                }
                IOCTL_SERIAL_SET_WAIT_MASK => {
                    let data = irp.read_write_bytes();
                    if data.len() >= 4 {
                        self.wait_mask = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    }
                    S_OK
                }
                IOCTL_SERIAL_WAIT_ON_MASK => irp.write_read_bytes(&self.wait_mask.to_le_bytes()),
                IOCTL_SERIAL_SET_DTR
                | IOCTL_SERIAL_CLR_DTR
                | IOCTL_SERIAL_SET_RTS
                | IOCTL_SERIAL_CLR_RTS
                | IOCTL_SERIAL_SET_QUEUE_SIZE
                | IOCTL_SERIAL_SET_HANDFLOW
                | IOCTL_SERIAL_SET_CHARS => S_OK,
                _ => S_OK,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_waits_as_long_as_the_game_set_it() {
        let mut uart = VirtualUart::new(1).unwrap();
        let mut set = |interval, per_byte, fixed, len| {
            uart.timeouts.ReadIntervalTimeout = interval;
            uart.timeouts.ReadTotalTimeoutMultiplier = per_byte;
            uart.timeouts.ReadTotalTimeoutConstant = fixed;
            uart.read_wait(len)
        };
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(set(0, 0, 0, 64), None);
        assert_eq!(set(u32::MAX, 0, 0, 64), ms(0));
        // As Mono sets it for a game made with Unity.
        assert_eq!(set(u32::MAX, u32::MAX, 1, 1024), ms(1));
        assert_eq!(set(0, 2, 100, 8), ms(116));
        assert_eq!(set(50, 0, 0, 8), None);
    }

    #[test]
    fn com_port_matching() {
        assert!(VirtualUart::matches_com_port("COM3", 3));
        assert!(VirtualUart::matches_com_port(r"\\.\COM21", 21));
        assert!(VirtualUart::matches_com_port("com1:", 1));
        assert!(!VirtualUart::matches_com_port("COM12", 1));
        assert!(!VirtualUart::matches_com_port("CON", 1));
        assert!(!VirtualUart::matches_com_port("D游戏", 1));
    }
}
