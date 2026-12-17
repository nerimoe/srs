//! What goes over the pipes between srs and a host: a call and its answer on one pipe, what
//! callbacks deliver on another. One message each; numbers are little endian.
//!
//! - Hello, from the host once the DLL is loaded: `ok: u8`, then why not, as text.
//! - Call: `raised: u8` (the caller runs raised, see [`Call::raised`]), `name length: u16`, name,
//!   `count: u8`, then each argument: `kind: u8`, `value: u32`, and the bytes of a buffer, `value`
//!   being their length (or the number, or the callback's).
//! - Answer: `found: u8`, `returned: u32`, then the contents of each `Out` buffer, in order.
//! - Callback: its bytes.

use crate::Arg;

const INT: u8 = 0;
const IN: u8 = 1;
const OUT: u8 = 2;
const CALLBACK: u8 = 3;

/// An argument as the host has it.
pub enum Owned {
    Int(u32),
    In(Vec<u8>),
    Out(Vec<u8>),
    Callback(usize),
}

impl Owned {
    pub fn as_arg(&mut self) -> Arg<'_> {
        match self {
            Owned::Int(n) => Arg::Int(*n),
            Owned::In(data) => Arg::In(data),
            Owned::Out(data) => Arg::Out(data),
            Owned::Callback(len) => Arg::Callback(*len),
        }
    }
}

/// A call as the host has it.
pub struct Call {
    /// The thread of srs that calls runs raised: it is on the game's path, and the host, which
    /// runs the call for it, is then, too.
    pub raised: bool,
    pub name: String,
    pub args: Vec<Owned>,
}

/// For srs, which calls.
#[cfg_attr(target_pointer_width = "32", allow(dead_code))]
pub fn call(raised: bool, name: &str, args: &[Arg<'_>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.push(raised as u8);
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.push(args.len() as u8);
    for arg in args {
        let (kind, value, data): (u8, usize, &[u8]) = match arg {
            Arg::Int(n) => (INT, *n as usize, &[]),
            Arg::In(data) => (IN, data.len(), data),
            Arg::Out(data) => (OUT, data.len(), data),
            Arg::Callback(len) => (CALLBACK, *len, &[]),
        };
        out.push(kind);
        out.extend_from_slice(&(value as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }
}

pub fn read_call(data: &[u8]) -> Option<Call> {
    let mut r = Reader(data);
    let raised = r.u8()? != 0;
    let len = r.u16()? as usize;
    let name = String::from_utf8(r.bytes(len)?.to_vec()).ok()?;
    let count = r.u8()?;
    let mut args = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let (kind, value) = (r.u8()?, r.u32()?);
        args.push(match kind {
            INT => Owned::Int(value),
            IN => Owned::In(r.bytes(value as usize)?.to_vec()),
            OUT => Owned::Out(r.bytes(value as usize)?.to_vec()),
            CALLBACK => Owned::Callback(value as usize),
            _ => return None,
        });
    }
    Some(Call { raised, name, args })
}

pub fn answer(returned: Option<u32>, args: &[Owned]) -> Vec<u8> {
    let mut out = vec![returned.is_some() as u8];
    out.extend_from_slice(&returned.unwrap_or(0).to_le_bytes());
    for arg in args {
        if let Owned::Out(data) = arg {
            out.extend_from_slice(data);
        }
    }
    out
}

#[cfg_attr(target_pointer_width = "32", allow(dead_code))]
/// Fills in the `Out` buffers of `args`, and returns what the function did.
pub fn read_answer(data: &[u8], args: &mut [Arg<'_>]) -> Option<u32> {
    let mut r = Reader(data);
    let (found, returned) = (r.u8()?, r.u32()?);
    for arg in args.iter_mut() {
        if let Arg::Out(buf) = arg {
            let len = buf.len();
            buf.copy_from_slice(r.bytes(len)?);
        }
    }
    (found != 0).then_some(returned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_and_answers_make_it_across() {
        let (mut a, mut b) = ([1u8, 2], [0u8; 3]);
        let wire =
            call(true, "f", &[Arg::Int(7), Arg::In(&a), Arg::Out(&mut b), Arg::Callback(32)]);
        let Call { raised, name, args: mut owned } = read_call(&wire).unwrap();
        assert!(raised);
        assert_eq!(name, "f");
        if let Owned::Out(data) = &mut owned[2] {
            data.copy_from_slice(&[9, 8, 7]);
        }
        let back = answer(Some(5), &owned);
        a[0] = 0;
        let mut args = [Arg::In(&a), Arg::Out(&mut b)];
        assert_eq!(read_answer(&back, &mut args), Some(5));
        assert_eq!(b, [9, 8, 7]);
        assert_eq!(read_answer(&answer(None, &[]), &mut []), None);
    }
}
