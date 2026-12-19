//! Makes connections to an address go to another one instead, as srs.exe says when the game
//! starts (the state `addresses` of `srs`). Nothing here knows any address: without a line, there
//! are no hooks.

use std::ffi::c_void;
use std::net::Ipv4Addr;
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Networking::WinSock::{
    connect, WSAConnect, AF_INET, SOCKADDR, SOCKADDR_IN, SOCKET,
};

use crate::dprintf;
use crate::pe::{hook_table_apply, HookSymbol};
use crate::procaddr::proc_addr_table_push;

static ADDRESSES: OnceLock<Mutex<Vec<(Ipv4Addr, Ipv4Addr)>>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

static mut NEXT_CONNECT: *const c_void = ptr::null();
static mut NEXT_WSA_CONNECT: *const c_void = ptr::null();

/// A line `<from> <to>`: two addresses.
pub fn parse_line(line: &str) -> Result<(Ipv4Addr, Ipv4Addr), String> {
    let mut parts = line.split_whitespace();
    let mut address = |what: &str| {
        let text = parts.next().ok_or(format!("no address {what}"))?;
        text.parse::<Ipv4Addr>().map_err(|_| format!("'{text}' is not an address"))
    };
    let pair = (address("to go from")?, address("to go to")?);
    match parts.next() {
        Some(more) => Err(format!("'{more}' after the addresses")),
        None => Ok(pair),
    }
}

/// Makes connections go where `lines` say, and installs the hooks if there are any. What is
/// wrong with the lines that say nothing is returned.
pub fn connect_hook_push_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut addresses = Vec::new();
    for line in lines {
        match parse_line(line) {
            Ok(pair) => addresses.push(pair),
            Err(why) => wrong.push(format!("'{line}': {why}")),
        }
    }
    if !addresses.is_empty() {
        ADDRESSES.get_or_init(Mutex::default).lock().unwrap().extend(addresses);
        INIT.get_or_init(|| unsafe {
            NEXT_CONNECT = connect as *const c_void;
            NEXT_WSA_CONNECT = WSAConnect as *const c_void;
            let syms = [
                HookSymbol::with_ordinal("connect", 4, hook_connect as *const c_void, None),
                HookSymbol::new("WSAConnect", hook_wsa_connect as *const c_void, None),
            ];
            hook_table_apply(ptr::null_mut(), "ws2_32.dll", &syms);
            proc_addr_table_push(ptr::null_mut(), "ws2_32.dll", &syms);
        });
    }
    wrong
}

/// `name` with the address that its address goes to instead, if it goes anywhere else.
unsafe fn instead(name: *const SOCKADDR, len: i32) -> Option<SOCKADDR_IN> {
    if name.is_null() || (len as usize) < std::mem::size_of::<SOCKADDR_IN>() {
        return None;
    }
    if (*name).sa_family != AF_INET {
        return None;
    }
    let mut to = name.cast::<SOCKADDR_IN>().read_unaligned();
    let from = Ipv4Addr::from(to.sin_addr.S_un.S_addr.to_ne_bytes());
    let addresses = ADDRESSES.get()?.lock().ok()?;
    let (_, instead) = addresses.iter().find(|(address, _)| *address == from)?;
    dprintf!("Connect: {from}:{} -> {instead}\n", u16::from_be(to.sin_port));
    to.sin_addr.S_un.S_addr = u32::from_ne_bytes(instead.octets());
    Some(to)
}

unsafe extern "system" fn hook_connect(socket: SOCKET, name: *const SOCKADDR, len: i32) -> i32 {
    let next: unsafe extern "system" fn(SOCKET, *const SOCKADDR, i32) -> i32 =
        std::mem::transmute(NEXT_CONNECT);
    match instead(name, len) {
        Some(to) => {
            next(socket, ptr::addr_of!(to).cast(), std::mem::size_of::<SOCKADDR_IN>() as i32)
        }
        None => next(socket, name, len),
    }
}

unsafe extern "system" fn hook_wsa_connect(
    socket: SOCKET,
    name: *const SOCKADDR,
    len: i32,
    caller: *const c_void,
    callee: *mut c_void,
    sqos: *const c_void,
    gqos: *const c_void,
) -> i32 {
    type Next = unsafe extern "system" fn(
        SOCKET,
        *const SOCKADDR,
        i32,
        *const c_void,
        *mut c_void,
        *const c_void,
        *const c_void,
    ) -> i32;
    let next: Next = std::mem::transmute(NEXT_WSA_CONNECT);
    match instead(name, len) {
        Some(to) => {
            let len = std::mem::size_of::<SOCKADDR_IN>() as i32;
            next(socket, ptr::addr_of!(to).cast(), len, caller, callee, sqos, gqos)
        }
        None => next(socket, name, len, caller, callee, sqos, gqos),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_two_addresses() {
        let pair = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(127, 83, 82, 1));
        assert_eq!(parse_line("192.0.2.1 127.83.82.1"), Ok(pair));
        assert!(parse_line("192.0.2.1").is_err());
        assert!(parse_line("192.0.2.1 a.example").is_err());
        assert!(parse_line("192.0.2.1 127.0.0.1 more").is_err());
    }
}
