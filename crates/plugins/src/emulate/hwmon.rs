//! Hardware monitor IOCTL opcode names.

use bus::CommandNames;

pub const COMMANDS: CommandNames = &[
    ((0x8000 << 16) | (1 << 14) | (0x800 << 2), "get_cpu_temp"),
];