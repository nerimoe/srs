use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};

use winhook::dprintf;
use winhook::path::path_transform;

use crate::config::SystemConfig;

const SYSFILE_SIZE: usize = 0x6000;
const BLOCK_SIZE: usize = 4 + 4 + 1 + 503; // 512 bytes

pub fn crc32(bytes: &[u8], init: u32) -> u32 {
    let mut crc = !init;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

pub fn init(cfg: &SystemConfig) -> HRESULT {
    // On the drive of the system files of a cabinet, wherever that is here.
    let Some(sys_path) = path_transform("E:\\sysfile.dat").filter(|_| cfg.enable) else {
        return S_FALSE;
    };

    let Ok(mut data) = std::fs::read(&sys_path) else {
        dprintf!(
            "System: First run detected (sysfile.dat missing); settings apply after first run\n"
        );
        return S_OK;
    };

    if data.len() != SYSFILE_SIZE {
        dprintf!(
            "System: Unexpected sysfile.dat size (0x{:x} != 0x{:x}), skipping patch\n",
            data.len(),
            SYSFILE_SIZE
        );
        return S_OK;
    }

    let mut dipsw_bits = 0u8;
    for (i, &on) in cfg.dipsw.iter().enumerate() {
        if on {
            dipsw_bits |= 1 << i;
            dprintf!("System: DipSw{}=1\n", i + 1);
        }
    }
    let freeplay = u8::from(cfg.freeplay);
    if cfg.freeplay {
        dprintf!("System: Freeplay enabled\n");
    }

    // Patch CreditBlock at 0x0000 and mirror at 0x3000:
    // [0..4] crc32, [4..10] padding, [10] freeplay
    let mut credit_block = [0u8; BLOCK_SIZE];
    credit_block.copy_from_slice(&data[0..BLOCK_SIZE]);
    credit_block[10] = freeplay;
    let credit_crc = crc32(&credit_block[4..], 0);
    credit_block[0..4].copy_from_slice(&credit_crc.to_le_bytes());
    data[0..BLOCK_SIZE].copy_from_slice(&credit_block);
    data[0x3000..0x3000 + BLOCK_SIZE].copy_from_slice(&credit_block);

    // Patch DipSwBlock at 0x2800 and mirror at 0x5800:
    // [0..4] crc32, [4..8] padding, [8] dip_switches
    let mut dip_block = [0u8; BLOCK_SIZE];
    dip_block.copy_from_slice(&data[0x2800..0x2800 + BLOCK_SIZE]);
    dip_block[8] = dipsw_bits;
    let dip_crc = crc32(&dip_block[4..], 0);
    dip_block[0..4].copy_from_slice(&dip_crc.to_le_bytes());
    data[0x2800..0x2800 + BLOCK_SIZE].copy_from_slice(&dip_block);
    data[0x5800..0x5800 + BLOCK_SIZE].copy_from_slice(&dip_block);

    if let Err(e) = std::fs::write(&sys_path, &data) {
        dprintf!("System: Failed writing sysfile.dat: {e}\n");
    }

    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_standard_vector() {
        assert_eq!(crc32(b"123456789", 0), 0xCBF4_3926);
    }
}
