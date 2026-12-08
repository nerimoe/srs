use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, E_INVALIDARG, E_NOTIMPL, S_OK};

use winhook::iobuf::{hr_from_win32, ConstIoBuf, IoBuf};

pub const FELICA_CMD_POLL: u8 = 0x00;
pub const FELICA_CMD_READ_WITHOUT_ENCRYPTION: u8 = 0x06;
pub const FELICA_CMD_WRITE_WITHOUT_ENCRYPTION: u8 = 0x08;
pub const FELICA_CMD_GET_SYSTEM_CODE: u8 = 0x0C;
pub const FELICA_CMD_ACTIVE: u8 = 0xA4;

/// Virtual MIFARE Classic card state (Aime / Banapass block emulation).
#[derive(Debug, Default, Clone)]
pub struct MifareCard {
    pub block1: [u8; 16],
    pub block2: [u8; 16],
}

impl MifareCard {
    pub fn populate_aime(&mut self, luid: &[u8; 10]) -> HRESULT {
        self.block1 = [0u8; 16];
        self.block2 = [0u8; 16];
        for &b in luid {
            if (b & 0xF0) > 0x90 || (b & 0x0F) > 0x09 {
                return E_INVALIDARG;
            }
        }
        self.block2[6..16].copy_from_slice(luid);
        S_OK
    }

    pub fn populate_raw_blocks(&mut self, blocks_32: &[u8; 32]) {
        self.block1.copy_from_slice(&blocks_32[0..16]);
        self.block2.copy_from_slice(&blocks_32[16..32]);
    }

    pub fn read_block(&self, block_no: u8) -> [u8; 16] {
        match block_no {
            1 => self.block1,
            2 => self.block2,
            _ => [0u8; 16],
        }
    }
}

/// Virtual FeliCa / Amusement IC card state machine.
#[derive(Debug, Clone)]
pub struct FeliCaCard {
    pub idm: u64,
    pub pmm: u64,
    pub system_code: u16,
}

impl Default for FeliCaCard {
    fn default() -> Self {
        Self {
            idm: 0,
            pmm: Self::amusement_ic_pmm(false),
            system_code: 0x88B4,
        }
    }
}

impl FeliCaCard {
    pub fn amusement_ic_pmm(is_mobile: bool) -> u64 {
        if is_mobile {
            0x0018_0000_0001_4300
        } else {
            0x00F1_0000_0001_4300
        }
    }

    pub fn transact(&self, req: &mut ConstIoBuf<'_>, res: &mut IoBuf<'_>) -> HRESULT {
        let Ok(code) = req.read_u8() else {
            return E_INVALIDARG;
        };
        let hr = res.write_u8(code.wrapping_add(1));
        if hr < 0 {
            return hr;
        }

        if code != FELICA_CMD_POLL {
            let Ok(idm) = req.read_be64() else {
                return E_INVALIDARG;
            };
            if idm != self.idm {
                return hr_from_win32(ERROR_FILE_NOT_FOUND);
            }
            let hr = res.write_be64(idm);
            if hr < 0 {
                return hr;
            }
        }

        match code {
            FELICA_CMD_POLL => {
                let Ok(sys_code) = req.read_be16() else {
                    return E_INVALIDARG;
                };
                let Ok(req_code) = req.read_u8() else {
                    return E_INVALIDARG;
                };
                let Ok(_time_slot) = req.read_u8() else {
                    return E_INVALIDARG;
                };
                if sys_code != 0xFFFF && sys_code != self.system_code {
                    return hr_from_win32(ERROR_FILE_NOT_FOUND);
                }
                let _ = res.write_be64(self.idm);
                let _ = res.write_be64(self.pmm);
                if req_code == 0x01 {
                    let _ = res.write_be16(self.system_code);
                }
                S_OK
            }
            FELICA_CMD_GET_SYSTEM_CODE => {
                let _ = res.write_u8(1);
                res.write_be16(self.system_code)
            }
            FELICA_CMD_READ_WITHOUT_ENCRYPTION => {
                let Ok(sc_count) = req.read_u8() else {
                    return E_INVALIDARG;
                };
                for _ in 0..sc_count {
                    if req.read_be16().is_err() {
                        return E_INVALIDARG;
                    }
                }
                let Ok(block_count) = req.read_u8() else {
                    return E_INVALIDARG;
                };
                let mut blocks = Vec::with_capacity(block_count as usize);
                for _ in 0..block_count {
                    let _ = req.read_u8();
                    let Ok(bnum) = req.read_u8() else {
                        return E_INVALIDARG;
                    };
                    blocks.push(bnum);
                }
                let _ = res.write_be16(0);
                let _ = res.write_u8(block_count);
                for bnum in blocks {
                    if bnum == 0x82 {
                        let _ = res.write_be64(self.idm);
                        let _ = res.write_be64(0x0078_0000_0000_0000);
                    } else {
                        let _ = res.write_be64(0);
                        let _ = res.write_be64(0);
                    }
                }
                S_OK
            }
            FELICA_CMD_WRITE_WITHOUT_ENCRYPTION => res.write_be16(0),
            FELICA_CMD_ACTIVE => res.write_u8(0),
            _ => E_NOTIMPL,
        }
    }
}
