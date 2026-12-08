//! Security functions of the keychip: billing files, play counts and the trace log.

use windows_sys::Win32::Foundation::{
    ERROR_DISK_FULL, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, E_INVALIDARG,
};

use srs_plugin::{Device, Event, Failed, Handled, Host, Outcome, Request, Result};
use winhook::hr_from_win32;

use super::Commands;

const LOG_CAP: usize = 7154;
const LOG_RECORD_SIZE: usize = 60;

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

fn reply_u32(cmd: &mut Request, value: u32) -> Outcome {
    cmd.reply(&value.to_le_bytes());
    Handled
}

/// Replies with as much of the file as the caller has room for.
fn reply_file(host: Host, path: &str, cmd: &mut Request) -> Outcome {
    match std::fs::read(path) {
        Ok(bytes) => {
            cmd.reply(&bytes);
            Handled
        }
        Err(e) => {
            host.log(format!("cannot read billing file '{path}': {e}"));
            Failed(hr_from_win32(ERROR_FILE_NOT_FOUND))
        }
    }
}

pub fn init(host: Host, device: Device) -> Result<()> {
    let config = host.config().section("nusec");
    let export = host.export("nusec")?;
    let nusec = Commands::new(
        device,
        Keychip {
            host,
            billing_ca: config.string("billing_ca", r"DEVICE\ca.crt"),
            billing_pub: config.string("billing_pub", r"DEVICE\billing.pub"),
            play_count: 0,
            play_limit: 1024,
            nearfull: ((config.int("billing_type", 1) as u32) << 16) + 512,
            log: vec![[0; LOG_RECORD_SIZE]; LOG_CAP],
            log_head: 0,
            log_tail: 0,
            play_count_added: export.event("play_count_added")?,
        },
    );

    nusec.on("ping", |_, _| Handled)?;
    nusec.on("get_play_count", |st, cmd| reply_u32(cmd, st.play_count))?;
    nusec.on("add_play_count", |st, cmd| {
        let Some(delta) = le32(cmd.data, 0) else {
            return Failed(E_INVALIDARG);
        };
        st.play_count = st.play_count.wrapping_add(delta);
        st.play_count_added
            .publish(&[delta.to_le_bytes(), st.play_count.to_le_bytes()].concat());
        reply_u32(cmd, st.play_count)
    })?;

    nusec.on("erase_trace_log", |st, cmd| {
        let Some(count) = le32(cmd.data, 0) else {
            return Failed(E_INVALIDARG);
        };
        st.log_tail += (count as usize).min(st.log_head - st.log_tail);
        Handled
    })?;
    nusec.on("td_erase_used", |st, _| {
        st.log_head = 0;
        st.log_tail = 0;
        Handled
    })?;
    nusec.on("put_trace_log", |st, cmd| {
        let Ok(record) = cmd.data.try_into() else {
            return Failed(E_INVALIDARG);
        };
        if st.log_head - st.log_tail >= LOG_CAP {
            return Failed(hr_from_win32(ERROR_DISK_FULL));
        }
        st.log[st.log_head % LOG_CAP] = record;
        st.log_head += 1;
        Handled
    })?;
    nusec.on("get_trace_log", |st, cmd| {
        let (Some(pos), Some(count)) = (le32(cmd.data, 0), le32(cmd.data, 4)) else {
            return Failed(E_INVALIDARG);
        };
        if cmd.capacity() < count as usize * LOG_RECORD_SIZE {
            return Failed(hr_from_win32(ERROR_INSUFFICIENT_BUFFER));
        }
        for i in (pos as usize..st.log_head).take(count as usize) {
            cmd.reply(&st.log[i % LOG_CAP]);
        }
        Handled
    })?;
    nusec.on("get_trace_log_state", |st, cmd| {
        reply_u32(cmd, (st.log_head - st.log_tail) as u32);
        reply_u32(cmd, st.log_tail as u32)
    })?;
    nusec.on("get_nvram_available", |st, cmd| {
        reply_u32(cmd, (LOG_CAP - (st.log_head - st.log_tail)) as u32)
    })?;
    nusec.on("get_nvram_geometry", |_, cmd| {
        reply_u32(cmd, 10);
        reply_u32(cmd, 4096)
    })?;

    nusec.on("get_billing_ca_cert", |st, cmd| reply_file(st.host, &st.billing_ca, cmd))?;
    nusec.on("get_billing_pubkey", |st, cmd| reply_file(st.host, &st.billing_pub, cmd))?;
    nusec.on("get_play_limit", |st, cmd| reply_u32(cmd, st.play_limit))?;
    nusec.on("put_play_limit", |st, cmd| {
        let Some(value) = le32(cmd.data, 0) else {
            return Failed(E_INVALIDARG);
        };
        st.play_limit = value;
        Handled
    })?;
    nusec.on("get_nearfull", |st, cmd| reply_u32(cmd, st.nearfull))?;
    nusec.on("put_nearfull", |st, cmd| {
        let Some(value) = le32(cmd.data, 0) else {
            return Failed(E_INVALIDARG);
        };
        st.nearfull = value;
        Handled
    })
}
