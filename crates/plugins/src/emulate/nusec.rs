//! Security functions of the keychip: billing files, play counts and the trace log.

const fn nusec_ioctl(function: u32, access: u32) -> u32 {
    (0x22 << 16) | (access << 14) | (function << 2)
}

pub const COMMANDS: &[(u32, &str)] = &[
    (nusec_ioctl(0x845, 2), "ping"),
    (nusec_ioctl(0x854, 3), "get_play_count"),
    (nusec_ioctl(0x855, 3), "add_play_count"),
    (nusec_ioctl(0x862, 3), "erase_trace_log"),
    (nusec_ioctl(0x863, 3), "td_erase_used"),
    (nusec_ioctl(0x864, 3), "put_trace_log"),
    (nusec_ioctl(0x865, 3), "get_trace_log"),
    (nusec_ioctl(0x866, 3), "get_trace_log_state"),
    (nusec_ioctl(0x867, 3), "get_nvram_available"),
    (nusec_ioctl(0x871, 3), "get_billing_ca_cert"),
    (nusec_ioctl(0x872, 3), "get_billing_pubkey"),
    (nusec_ioctl(0x881, 3), "get_play_limit"),
    (nusec_ioctl(0x882, 3), "put_play_limit"),
    (nusec_ioctl(0x883, 3), "get_nearfull"),
    (nusec_ioctl(0x884, 3), "put_nearfull"),
    (nusec_ioctl(0x893, 3), "get_nvram_geometry"),
];

use windows_sys::Win32::Foundation::{
    ERROR_DISK_FULL, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER,
};

use srs_plugin::{config, CommandChannel, Event, Export, Flow, Host, Request, Result};

use super::{handle_state, Emulator, IoctlChannelRaw};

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

struct Keychip {
    host: Host,
    billing_ca: String,
    billing_pub: String,
    play_count: u32,
    play_limit: u32,
    nearfull: u32,
    log: Vec<[u8; LOG_RECORD_SIZE]>,
    log_head: usize,
    log_tail: usize,
    play_count_added: Event,
}

fn le32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn reply_u32(cmd: &mut Request, value: u32) {
    cmd.reply(&value.to_le_bytes());
}

/// Replies with as much of the file as the caller has room for.
fn reply_file(host: Host, path: &str, cmd: &mut Request) {
    match std::fs::read(path) {
        Ok(bytes) => cmd.reply(&bytes),
        Err(e) => {
            host.log(format!("cannot read billing file '{path}': {e}"));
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
                    self.play_count_added.publish(&buf);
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
            IOCTL_GET_BILLING_CA_CERT => reply_file(self.host, &self.billing_ca, cmd),
            IOCTL_GET_BILLING_PUBKEY => reply_file(self.host, &self.billing_pub, cmd),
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
        Flow::Stop
    }
}

config! {
    pub struct Settings {
        billing_ca: String = r"DEVICE\ca.crt",
        billing_pub: String = r"DEVICE\billing.pub",
        billing_type: u16 = 1,
    }
}

pub struct Nusec;

impl Emulator for Nusec {
    const NAME: &'static str = "nusec";
    const PLUGIN: &'static str = "emulate.nusec";
    const COMMANDS: &'static [(u32, &'static str)] = COMMANDS;
    type Config = Settings;
    type Raw = IoctlChannelRaw;

    fn raw(commands: CommandChannel, _unit: u32) -> IoctlChannelRaw {
        IoctlChannelRaw(commands)
    }

    fn init(host: Host, commands: CommandChannel, svc: Export, config: Settings) -> Result<()> {
        init(host, commands, svc, config)
    }
}

fn init(
    host: Host,
    device: CommandChannel,
    iface: Export,
    config: Settings,
) -> Result<()> {
    handle_state(
        device,
        Keychip {
            host,
            billing_ca: config.billing_ca,
            billing_pub: config.billing_pub,
            play_count: 0,
            play_limit: 1024,
            nearfull: (u32::from(config.billing_type) << 16) + 512,
            log: vec![[0; LOG_RECORD_SIZE]; LOG_CAP],
            log_head: 0,
            log_tail: 0,
            play_count_added: iface.event("nusec.play_count.added")?,
        },
        Keychip::handle,
    )
}
