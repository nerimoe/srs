//! Security functions of the keychip: billing files, play counts and the trace log.
//!
//! A game that accounts for its plays asks the keychip for the certificate of the billing server
//! and for the key of the keychip, and does not go on without them (error 949). This keychip has
//! those of segatools (its `pki`, in the public domain), which are what a server for games run
//! this way has the other half of. A server with others gives its own, for `billing_ca` and
//! `billing_pub` to name.

use windows_sys::Win32::Foundation::{
    ERROR_DISK_FULL, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER,
};

use srs_plugin::command::{Handlers, Request};
use srs_plugin::{config, Ctx, Export, Flow, MergeMode, Result, State};
use srs_sega as builtin;

use super::{handle_state, Emulator};

const LOG_CAP: usize = 7154;
const LOG_RECORD_SIZE: usize = 60;

const FILE_WRITE_ACCESS: u32 = 2;
const FILE_RW: u32 = 3;

const fn ioctl(function: u32, access: u32) -> u32 {
    (0x22 << 16) | (access << 14) | (function << 2)
}

const IOCTL_PING: u32 = ioctl(0x845, FILE_WRITE_ACCESS);
const IOCTL_GET_PLAY_COUNT: u32 = ioctl(0x854, FILE_RW);
const IOCTL_ADD_PLAY_COUNT: u32 = ioctl(0x855, FILE_RW);
const IOCTL_ERASE_TRACE_LOG: u32 = ioctl(0x862, FILE_RW);
const IOCTL_TD_ERASE_USED: u32 = ioctl(0x863, FILE_RW);
const IOCTL_PUT_TRACE_LOG: u32 = ioctl(0x864, FILE_RW);
const IOCTL_GET_TRACE_LOG: u32 = ioctl(0x865, FILE_RW);
const IOCTL_GET_TRACE_LOG_STATE: u32 = ioctl(0x866, FILE_RW);
const IOCTL_GET_NVRAM_AVAILABLE: u32 = ioctl(0x867, FILE_RW);
const IOCTL_GET_BILLING_CA_CERT: u32 = ioctl(0x871, FILE_RW);
const IOCTL_GET_BILLING_PUBKEY: u32 = ioctl(0x872, FILE_RW);
const IOCTL_GET_PLAY_LIMIT: u32 = ioctl(0x881, FILE_RW);
const IOCTL_PUT_PLAY_LIMIT: u32 = ioctl(0x882, FILE_RW);
const IOCTL_GET_NEARFULL: u32 = ioctl(0x883, FILE_RW);
const IOCTL_PUT_NEARFULL: u32 = ioctl(0x884, FILE_RW);
const IOCTL_GET_NVRAM_GEOMETRY: u32 = ioctl(0x893, FILE_RW);

/// The certificate of the billing server and the key of the keychip that segatools comes with.
const BILLING_CA: &[u8] = include_bytes!("billing/ca.crt");
const BILLING_PUB: &[u8] = include_bytes!("billing/billing.pub");

struct Keychip {
    ctx: Ctx,
    billing_ca: String,
    billing_pub: String,
    play_count: u32,
    play_limit: u32,
    nearfull: u32,
    log: Vec<[u8; LOG_RECORD_SIZE]>,
    log_head: usize,
    log_tail: usize,
    play_count_added: State,
}

fn le32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn reply_u32(cmd: &mut Request, value: u32) {
    cmd.reply(&value.to_le_bytes());
}

/// A billing file: the one at `path`, or `own` where the settings name none.
fn billing_file(path: &str, own: &[u8]) -> std::io::Result<Vec<u8>> {
    match path.trim() {
        "" => Ok(own.to_vec()),
        path => std::fs::read(path),
    }
}

/// Replies with as much of the file as the caller has room for.
fn reply_file(ctx: Ctx, path: &str, own: &[u8], cmd: &mut Request) {
    match billing_file(path, own) {
        Ok(bytes) => cmd.reply(&bytes),
        Err(e) => {
            ctx.log(format!("cannot read billing file '{path}': {e}"));
            cmd.set_status(ERROR_FILE_NOT_FOUND);
        }
    }
}

impl Keychip {
    fn handle(&mut self, cmd: &mut Request) -> Flow {
        match cmd.opcode {
            IOCTL_PING => {}
            IOCTL_GET_PLAY_COUNT => reply_u32(cmd, self.play_count),
            IOCTL_ADD_PLAY_COUNT => {
                let Some(delta) = le32(cmd.data, 0) else {
                    cmd.set_status(ERROR_INVALID_PARAMETER);
                    return Flow::Stop;
                };
                self.play_count = self.play_count.wrapping_add(delta);
                if self.play_count_added.has_subscribers() {
                    let mut buf = [0u8; 8];
                    buf[..4].copy_from_slice(&delta.to_le_bytes());
                    buf[4..].copy_from_slice(&self.play_count.to_le_bytes());
                    self.play_count_added.set(&buf);
                }
                reply_u32(cmd, self.play_count);
            }
            IOCTL_ERASE_TRACE_LOG => match le32(cmd.data, 0) {
                Some(count) => self.log_tail += (count as usize).min(self.log_head - self.log_tail),
                None => cmd.set_status(ERROR_INVALID_PARAMETER),
            },
            IOCTL_TD_ERASE_USED => {
                self.log_head = 0;
                self.log_tail = 0;
            }
            IOCTL_PUT_TRACE_LOG => {
                let Ok(record) = cmd.data.try_into() else {
                    cmd.set_status(ERROR_INVALID_PARAMETER);
                    return Flow::Stop;
                };
                if self.log_head - self.log_tail >= LOG_CAP {
                    cmd.set_status(ERROR_DISK_FULL);
                    return Flow::Stop;
                }
                self.log[self.log_head % LOG_CAP] = record;
                self.log_head += 1;
            }
            IOCTL_GET_TRACE_LOG => {
                let (Some(pos), Some(count)) = (le32(cmd.data, 0), le32(cmd.data, 4)) else {
                    cmd.set_status(ERROR_INVALID_PARAMETER);
                    return Flow::Stop;
                };
                if cmd.capacity() < count as usize * LOG_RECORD_SIZE {
                    cmd.set_status(ERROR_INSUFFICIENT_BUFFER);
                    return Flow::Stop;
                }
                for i in (pos as usize..self.log_head).take(count as usize) {
                    cmd.reply(&self.log[i % LOG_CAP]);
                }
            }
            IOCTL_GET_TRACE_LOG_STATE => {
                reply_u32(cmd, (self.log_head - self.log_tail) as u32);
                reply_u32(cmd, self.log_tail as u32);
            }
            IOCTL_GET_NVRAM_AVAILABLE => {
                reply_u32(cmd, (LOG_CAP - (self.log_head - self.log_tail)) as u32);
            }
            IOCTL_GET_NVRAM_GEOMETRY => {
                reply_u32(cmd, 10);
                reply_u32(cmd, 4096);
            }
            IOCTL_GET_BILLING_CA_CERT => reply_file(self.ctx, &self.billing_ca, BILLING_CA, cmd),
            IOCTL_GET_BILLING_PUBKEY => reply_file(self.ctx, &self.billing_pub, BILLING_PUB, cmd),
            IOCTL_GET_PLAY_LIMIT => reply_u32(cmd, self.play_limit),
            IOCTL_PUT_PLAY_LIMIT => match le32(cmd.data, 0) {
                Some(value) => self.play_limit = value,
                None => cmd.set_status(ERROR_INVALID_PARAMETER),
            },
            IOCTL_GET_NEARFULL => reply_u32(cmd, self.nearfull),
            IOCTL_PUT_NEARFULL => match le32(cmd.data, 0) {
                Some(value) => self.nearfull = value,
                None => cmd.set_status(ERROR_INVALID_PARAMETER),
            },
            _ => return Flow::Continue,
        }
        if matches!(cmd.opcode, IOCTL_PING | IOCTL_GET_NEARFULL | IOCTL_GET_NVRAM_GEOMETRY) {
            cmd.keep();
        }
        Flow::Stop
    }
}

config! {
    #[name(en = "Keychip (emulated)", zh = "Keychip（模拟）", ja = "キーチップ（エミュレート）")]
    #[doc(
        en = "The keychip that the game talks to, emulated by srs according to [keychip]. The settings below are for billing.",
        zh = "游戏所连接的 keychip，由 srs 按 [keychip] 的设置模拟。以下各项用于计费。",
        ja = "ゲームが接続するキーチップ。srs が [keychip] の設定に従ってエミュレートします。以下の項目は課金用です。",
    )]
    pub struct Settings {
        #[name(en = "Billing certificate", zh = "计费证书", ja = "課金の証明書")]
        #[doc(
            en = "The certificate file of the billing server. Empty: the one built into srs, the same as that of segatools.",
            zh = "计费服务器的证书文件。留空则使用 srs 内置的证书，与 segatools 附带的相同。",
            ja = "課金サーバーの証明書ファイル。空欄なら srs 内蔵の証明書（segatools 付属のものと同じ）を使います。",
        )]
        #[advanced]
        billing_ca: String = "",
        #[name(en = "Billing key", zh = "计费公钥", ja = "課金の公開鍵")]
        #[doc(
            en = "The public key file of the keychip, whose other half the billing server has. Empty: the one built into srs, the same as that of segatools.",
            zh = "keychip 的公钥文件，与计费服务器持有的私钥配对。留空则使用 srs 内置的公钥，与 segatools 附带的相同。",
            ja = "キーチップの公開鍵ファイル。課金サーバーが持つ秘密鍵と対になります。空欄なら srs 内蔵の公開鍵（segatools 付属のものと同じ）を使います。",
        )]
        #[advanced]
        billing_pub: String = "",
        #[name(en = "Billing type", zh = "计费类型", ja = "課金の種類")]
        #[advanced]
        billing_type: u16 = 1,
    }
}

pub struct Nusec;

impl Emulator for Nusec {
    const NAME: &'static str = "nusec";
    const CATEGORY: srs_plugin::Category = srs_sega::category::NETWORK;
    const PLUGIN: &'static str = "emulate.nusec";
    type Device = builtin::Nusec;
    type Config = Settings;

    fn init(ctx: Ctx, commands: Handlers, iface: Export, config: Settings) -> Result<()> {
        handle_state(
            commands,
            Keychip {
                ctx,
                billing_ca: config.billing_ca,
                billing_pub: config.billing_pub,
                play_count: 0,
                play_limit: 1024,
                nearfull: (u32::from(config.billing_type) << 16) + 512,
                log: vec![[0; LOG_RECORD_SIZE]; LOG_CAP],
                log_head: 0,
                log_tail: 0,
                play_count_added: iface.state("nusec.play_count.added", MergeMode::Latest)?,
            },
            Keychip::handle,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keychip_has_billing_files_of_its_own_unless_the_settings_name_others() {
        // A certificate that fits where the game has room for it, and an RSA key, both in DER.
        assert!(BILLING_CA.starts_with(&[0x30, 0x82]) && BILLING_CA.len() <= 1024);
        assert!(BILLING_PUB.starts_with(&[0x30, 0x81]) && BILLING_PUB.len() == 162);
        assert_eq!(billing_file("", BILLING_CA).unwrap(), BILLING_CA);
        assert_eq!(billing_file("  ", BILLING_PUB).unwrap(), BILLING_PUB);

        let file = std::env::temp_dir().join(format!("srs_billing_{}.pub", std::process::id()));
        std::fs::write(&file, b"another").unwrap();
        assert_eq!(billing_file(&file.to_string_lossy(), BILLING_PUB).unwrap(), b"another");
        std::fs::remove_file(&file).unwrap();
        // A file that is named and not there is not made up for.
        assert!(billing_file(&file.to_string_lossy(), BILLING_PUB).is_err());
    }
}
