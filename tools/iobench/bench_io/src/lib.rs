#![allow(clippy::missing_safety_doc)]

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use shared::{
    measure_sleep_1ms_us, precise_sleep_us, qpc_now, NamedEvent, ShmHandle, LED_MAGIC_BYTE,
    LED_SLOTS,
};
#[cfg(target_arch = "x86_64")]
use shared::{FIXED_AIME_ID, FIXED_MIFARE_UID};

struct BenchState {
    shm: ShmHandle,
    ev_io4: NamedEvent,
    #[cfg(target_arch = "x86_64")]
    ev_nfc: NamedEvent,
    #[cfg(target_arch = "x86")]
    ev_slider: NamedEvent,
}

static STATE: OnceLock<Arc<BenchState>> = OnceLock::new();
static IO4_THREAD: OnceLock<()> = OnceLock::new();
#[cfg(target_arch = "x86_64")]
static NFC_THREAD: OnceLock<()> = OnceLock::new();
#[cfg(target_arch = "x86")]
static SLIDER_THREAD: OnceLock<()> = OnceLock::new();

fn state() -> Option<&'static Arc<BenchState>> {
    Some(STATE.get_or_init(|| {
        let (shm_name, shm) = ShmHandle::open_from_env().expect("bench_io: failed to open SHM");
        let sleep_us = measure_sleep_1ms_us();
        let _ = shm.get().backend_sleep_1ms_us.compare_exchange(
            0,
            sleep_us,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let ev_io4 = NamedEvent::open(&shm_name, "io4").expect("bench_io: failed to open io4 event");
        #[cfg(target_arch = "x86_64")]
        let ev_nfc = NamedEvent::open(&shm_name, "nfc").expect("bench_io: failed to open nfc event");
        #[cfg(target_arch = "x86")]
        let ev_slider =
            NamedEvent::open(&shm_name, "slider").expect("bench_io: failed to open slider event");
        Arc::new(BenchState {
            shm,
            ev_io4,
            #[cfg(target_arch = "x86_64")]
            ev_nfc,
            #[cfg(target_arch = "x86")]
            ev_slider,
        })
    }))
}

fn spawn_io4_thread() {
    IO4_THREAD.get_or_init(|| {
        let Some(st) = state().cloned() else { return };
        std::thread::Builder::new()
            .name("bench_io4_trigger".into())
            .spawn(move || {
                let shm = st.shm.get();
                let freq = shm.qpc_freq.load(Ordering::Acquire);
                shm.io4_active.store(1, Ordering::Release);
                while shm.shutdown.load(Ordering::Acquire) == 0 {
                    if !st.ev_io4.wait(50) {
                        continue;
                    }
                    if shm.shutdown.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    let pulse_us = shm.io4_pulse_us.load(Ordering::Acquire);
                    let cmd_mask = shm.io4_cmd_mask.load(Ordering::Acquire).max(1);
                    if pulse_us > 0 {
                        shm.io4_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.io4_seq.fetch_add(1, Ordering::Release);
                        shm.io4_target_bit.store(cmd_mask, Ordering::Release);
                        precise_sleep_us(pulse_us as u64, freq);
                        shm.io4_target_bit.store(0, Ordering::Release);
                        shm.io4_pulse_done.fetch_add(1, Ordering::Release);
                    } else {
                        let cur = shm.io4_target_bit.load(Ordering::Acquire);
                        let next = if cur == 0 { cmd_mask } else { 0 };
                        shm.io4_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.io4_seq.fetch_add(1, Ordering::Release);
                        shm.io4_target_bit.store(next, Ordering::Release);
                    }
                }
            })
            .expect("spawn bench_io4_trigger");
    });
}

#[cfg(target_arch = "x86_64")]
fn spawn_nfc_thread() {
    NFC_THREAD.get_or_init(|| {
        let Some(st) = state().cloned() else { return };
        std::thread::Builder::new()
            .name("bench_nfc_trigger".into())
            .spawn(move || {
                let shm = st.shm.get();
                shm.nfc_active.store(1, Ordering::Release);
                while shm.shutdown.load(Ordering::Acquire) == 0 {
                    if !st.ev_nfc.wait(50) {
                        continue;
                    }
                    if shm.shutdown.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    let target = shm.nfc_card_target.load(Ordering::Acquire);
                    if target != 0 {
                        shm.nfc_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.nfc_card_present.store(1, Ordering::Release);
                    } else {
                        shm.nfc_card_present.store(0, Ordering::Release);
                    }
                }
            })
            .expect("spawn bench_nfc_trigger");
    });
}

// ---- x86_64: mai2io + aimeio ----

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_get_api_version() -> u16 {
    0x0101
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_init() -> i32 {
    if state().is_none() {
        return -1;
    }
    spawn_io4_thread();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_poll() -> i32 {
    if let Some(st) = state() {
        st.shm.get().io4_poll_calls.fetch_add(1, Ordering::Relaxed);
    }
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn mai2_io_get_opbtns(opbtn: *mut u8) {
    if !opbtn.is_null() {
        *opbtn = 0;
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn mai2_io_get_gamebtns(player1: *mut u16, player2: *mut u16) {
    let bit = state().map_or(0, |st| st.shm.get().io4_target_bit.load(Ordering::Acquire) as u16);
    if !player1.is_null() {
        *player1 = bit;
    }
    if !player2.is_null() {
        *player2 = 0;
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_led_init() -> i32 {
    if let Some(st) = state() {
        st.shm.get().led_active.store(1, Ordering::Release);
        0
    } else {
        -1
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn mai2_io_led_set_fet_output(board: u8, rgb: *const u8) {
    if board != 0 || rgb.is_null() {
        return;
    }
    let slice = std::slice::from_raw_parts(rgb, 3);
    if slice[2] == LED_MAGIC_BYTE {
        if let Some(st) = state() {
            let slot = (slice[0] as usize) % LED_SLOTS;
            st.shm.get().led_recv_qpc[slot].store(qpc_now(), Ordering::Release);
            st.shm.get().led_recv_count.fetch_add(1, Ordering::Release);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_led_dc_update(_board: u8, _rgb: *const u8) {}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_led_gs_update(_board: u8, _rgb: *const u8) {}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_led_cam_set(_state: u8) {}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_led_billboard_set(_board: u8, _rgb: *const u8) {}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_touch_init(_cb: *const c_void) -> i32 {
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_touch_set_sens(_sens: *const u8) {}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn mai2_io_touch_update(_player_1: bool, _player_2: bool) {}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn aime_io_get_api_version() -> u16 {
    0x0100
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn aime_io_init() -> i32 {
    if state().is_none() {
        return -1;
    }
    spawn_nfc_thread();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn aime_io_nfc_poll(_unit_no: u8) -> i32 {
    if let Some(st) = state() {
        st.shm.get().nfc_poll_calls.fetch_add(1, Ordering::Relaxed);
    }
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn aime_io_nfc_get_aime_id(
    unit_no: u8,
    luid: *mut u8,
    luid_size: usize,
) -> i32 {
    if unit_no != 0 || luid.is_null() || luid_size < FIXED_AIME_ID.len() {
        return 1;
    }
    let Some(st) = state() else { return 1 };
    if st.shm.get().nfc_card_present.load(Ordering::Acquire) == 0 {
        return 1;
    }
    std::ptr::copy_nonoverlapping(FIXED_AIME_ID.as_ptr(), luid, FIXED_AIME_ID.len());
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn aime_io_nfc_get_mifare_uid(
    unit_no: u8,
    uid: *mut u8,
    uid_size: usize,
) -> i32 {
    if unit_no != 0 || uid.is_null() || uid_size < FIXED_MIFARE_UID.len() {
        return 1;
    }
    let Some(st) = state() else { return 1 };
    if st.shm.get().nfc_card_present.load(Ordering::Acquire) == 0 {
        return 1;
    }
    std::ptr::copy_nonoverlapping(FIXED_MIFARE_UID.as_ptr(), uid, FIXED_MIFARE_UID.len());
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn aime_io_nfc_get_felica_id(_unit_no: u8, _idm: *mut u64) -> i32 {
    1
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn aime_io_nfc_radio_on(_unit_no: u8) -> i32 {
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn aime_io_nfc_radio_off(_unit_no: u8) -> i32 {
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn aime_io_led_set_color(_unit_no: u8, _r: u8, _g: u8, _b: u8) {}

// ---- x86: chuniio (hosted in x86 dllhost by srs) ----

#[cfg(target_arch = "x86")]
#[no_mangle]
pub extern "C" fn chuni_io_get_api_version() -> u16 {
    0x0102
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub extern "C" fn chuni_io_jvs_init() -> i32 {
    if state().is_none() {
        return -1;
    }
    spawn_io4_thread();
    0
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn chuni_io_jvs_poll(opbtn: *mut u8, beams: *mut u8) {
    if !opbtn.is_null() {
        *opbtn = 0;
    }
    if let Some(st) = state() {
        st.shm.get().io4_poll_calls.fetch_add(1, Ordering::Relaxed);
        if !beams.is_null() {
            *beams = st.shm.get().io4_target_bit.load(Ordering::Acquire) as u8;
        }
    } else if !beams.is_null() {
        *beams = 0;
    }
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn chuni_io_jvs_read_coin_counter(total: *mut u16) {
    if !total.is_null() {
        *total = 0;
    }
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub extern "C" fn chuni_io_slider_init() -> i32 {
    if let Some(st) = state() {
        st.shm.get().led_active.store(1, Ordering::Release);
        0
    } else {
        -1
    }
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub extern "C" fn chuni_io_slider_start(callback: extern "C" fn(*const u8)) {
    SLIDER_THREAD.get_or_init(|| {
        let Some(st) = state().cloned() else { return };
        std::thread::Builder::new()
            .name("bench_slider_trigger".into())
            .spawn(move || {
                let shm = st.shm.get();
                shm.slider_active.store(1, Ordering::Release);
                // Send an initial zero frame so the slider baseline is clean.
                let mut cells = [0u8; 32];
                callback(cells.as_ptr());
                while shm.shutdown.load(Ordering::Acquire) == 0 {
                    if !st.ev_slider.wait(50) {
                        continue;
                    }
                    if shm.shutdown.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    let seq = shm.slider_seq.fetch_add(1, Ordering::AcqRel) + 1;
                    cells[0] = ((seq % 250) + 1) as u8;
                    shm.slider_emit_qpc.store(qpc_now(), Ordering::Release);
                    callback(cells.as_ptr());
                    shm.slider_callbacks.fetch_add(1, Ordering::Release);
                }
            })
            .expect("spawn bench_slider_trigger");
    });
}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub extern "C" fn chuni_io_slider_stop() {}

#[cfg(target_arch = "x86")]
#[no_mangle]
pub unsafe extern "C" fn chuni_io_slider_set_leds(rgb: *const u8) {
    if rgb.is_null() {
        return;
    }
    let slice = std::slice::from_raw_parts(rgb, 3);
    if slice[2] == LED_MAGIC_BYTE {
        if let Some(st) = state() {
            let slot = (slice[0] as usize) % LED_SLOTS;
            st.shm.get().led_recv_qpc[slot].store(qpc_now(), Ordering::Release);
            st.shm.get().led_recv_count.fetch_add(1, Ordering::Release);
        }
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(
    _hinst: *mut c_void,
    _reason: u32,
    _reserved: *mut c_void,
) -> i32 {
    1
}
