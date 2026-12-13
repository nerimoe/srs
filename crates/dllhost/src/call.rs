//! Calling a C function whose arguments are all as wide as a pointer, and callbacks without a
//! context argument, which need a function of their own each.

use std::sync::Mutex;

/// # Safety
/// `address` is a `cdecl` function taking `args.len()` arguments that fit in a pointer.
pub unsafe fn call(address: usize, args: &[usize]) -> Option<usize> {
    type F0 = unsafe extern "C" fn() -> usize;
    type F1 = unsafe extern "C" fn(usize) -> usize;
    type F2 = unsafe extern "C" fn(usize, usize) -> usize;
    type F3 = unsafe extern "C" fn(usize, usize, usize) -> usize;
    type F4 = unsafe extern "C" fn(usize, usize, usize, usize) -> usize;
    type F5 = unsafe extern "C" fn(usize, usize, usize, usize, usize) -> usize;
    type F6 = unsafe extern "C" fn(usize, usize, usize, usize, usize, usize) -> usize;
    use std::mem::transmute;
    Some(match *args {
        [] => transmute::<usize, F0>(address)(),
        [a] => transmute::<usize, F1>(address)(a),
        [a, b] => transmute::<usize, F2>(address)(a, b),
        [a, b, c] => transmute::<usize, F3>(address)(a, b, c),
        [a, b, c, d] => transmute::<usize, F4>(address)(a, b, c, d),
        [a, b, c, d, e] => transmute::<usize, F5>(address)(a, b, c, d, e),
        [a, b, c, d, e, f] => transmute::<usize, F6>(address)(a, b, c, d, e, f),
        _ => return None,
    })
}

type Slot = Mutex<Option<Box<dyn Fn(*const u8) + Send + Sync>>>;

const SLOTS: usize = 8;
static HANDLERS: [Slot; SLOTS] = [const { Mutex::new(None) }; SLOTS];

macro_rules! trampolines {
    ($($i:literal)+) => {
        [$({
            extern "C" fn trampoline(data: *const u8) {
                if let Some(handler) = HANDLERS[$i].lock().unwrap().as_ref() {
                    handler(data);
                }
            }
            trampoline as extern "C" fn(*const u8)
        }),+]
    };
}

static TRAMPOLINES: [extern "C" fn(*const u8); SLOTS] = trampolines!(0 1 2 3 4 5 6 7);

/// A function to hand to a DLL, which calls `handler`. `None` if all are taken; they are not given
/// back, as DLLs are never unloaded.
pub fn callback(handler: Box<dyn Fn(*const u8) + Send + Sync>) -> Option<usize> {
    let mut handler = Some(handler);
    for (slot, trampoline) in HANDLERS.iter().zip(TRAMPOLINES) {
        let mut slot = slot.lock().unwrap();
        if slot.is_none() {
            *slot = handler.take();
            return Some(trampoline as usize);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    extern "C" fn add3(a: usize, b: usize, c: usize) -> usize {
        a + b * 10 + c * 100
    }

    extern "C" fn calls_back(f: extern "C" fn(*const u8), data: *const u8) -> usize {
        f(data);
        7
    }

    #[test]
    fn calls_with_any_number_of_arguments() {
        assert_eq!(unsafe { call(add3 as *const () as usize, &[1, 2, 3]) }, Some(321));
        assert_eq!(unsafe { call(add3 as *const () as usize, &[0; 7]) }, None);
    }

    #[test]
    fn callbacks_reach_their_handler() {
        let seen = Arc::new(AtomicUsize::new(0));
        let got = seen.clone();
        let f = callback(Box::new(move |data| {
            got.store(unsafe { *data } as usize, Ordering::SeqCst);
        }))
        .unwrap();
        let byte = 42u8;
        assert_eq!(
            unsafe { call(calls_back as *const () as usize, &[f, &byte as *const u8 as usize]) },
            Some(7)
        );
        assert_eq!(seen.load(Ordering::SeqCst), 42);
    }
}
