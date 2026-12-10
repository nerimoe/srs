//! Keychip security driver IOCTL opcode names.

use bus::CommandNames;

const FILE_WRITE_ACCESS: u32 = 2;
const FILE_RW: u32 = 3;

const fn ioctl(function: u32, access: u32) -> u32 {
    (0x22 << 16) | (access << 14) | (function << 2)
}

pub const COMMANDS: CommandNames = &[
    (ioctl(0x845, FILE_WRITE_ACCESS), "ping"),
    (ioctl(0x854, FILE_RW), "get_play_count"),
    (ioctl(0x855, FILE_RW), "add_play_count"),
    (ioctl(0x862, FILE_RW), "erase_trace_log"),
    (ioctl(0x863, FILE_RW), "td_erase_used"),
    (ioctl(0x864, FILE_RW), "put_trace_log"),
    (ioctl(0x865, FILE_RW), "get_trace_log"),
    (ioctl(0x866, FILE_RW), "get_trace_log_state"),
    (ioctl(0x867, FILE_RW), "get_nvram_available"),
    (ioctl(0x871, FILE_RW), "get_billing_ca_cert"),
    (ioctl(0x872, FILE_RW), "get_billing_pubkey"),
    (ioctl(0x881, FILE_RW), "get_play_limit"),
    (ioctl(0x882, FILE_RW), "put_play_limit"),
    (ioctl(0x883, FILE_RW), "get_nearfull"),
    (ioctl(0x884, FILE_RW), "put_nearfull"),
    (ioctl(0x893, FILE_RW), "get_nvram_geometry"),
];