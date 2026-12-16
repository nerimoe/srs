use std::sync::atomic::Ordering;
use std::sync::Arc;

use shared::{
    measure_sleep_1ms_us, precise_sleep_us, qpc_now, NamedEvent, ShmHandle, FIXED_AIME_ID,
    FIXED_MIFARE_UID, LED_MAGIC_BYTE, LED_SLOTS,
};
use srs_plugin::builtin::{Card, Nfc, Slider, SLIDER_CELLS};
use srs_plugin::games::{Chusan, Mai2};
use srs_plugin::{export, Ctx, Error, Plugin, Result};

struct BenchState {
    shm: ShmHandle,
    ev_io4: NamedEvent,
    ev_nfc: NamedEvent,
    ev_slider: NamedEvent,
}

struct BenchPlugin;
export!(BenchPlugin);

impl Plugin for BenchPlugin {
    const NAME: &'static str = "bench_srs_plugin";
    type Config = ();
    type Uses = ();

    fn start(ctx: Ctx, (): (), (): ()) -> Result<Self> {
        let (shm_name, shm) = ShmHandle::open_from_env().map_err(Error)?;
        let sleep_us = measure_sleep_1ms_us();
        let _ = shm.get().backend_sleep_1ms_us.compare_exchange(
            0,
            sleep_us,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let ev_io4 = NamedEvent::open(&shm_name, "io4").map_err(Error)?;
        let ev_nfc = NamedEvent::open(&shm_name, "nfc").map_err(Error)?;
        let ev_slider = NamedEvent::open(&shm_name, "slider").map_err(Error)?;
        let state = Arc::new(BenchState { shm, ev_io4, ev_nfc, ev_slider });

        // Mai2 buttons (SDEZ)
        let st = state.clone();
        ctx.when(move |ctx, mai2: Mai2| {
            let buttons = mai2.buttons()?;
            let st = st.clone();
            ctx.spawn("io4_mai2", move |stop| {
                let shm = st.shm.get();
                let freq = shm.qpc_freq.load(Ordering::Acquire);
                shm.io4_active.store(1, Ordering::Release);
                while !stop.is_set() && shm.shutdown.load(Ordering::Acquire) == 0 {
                    if !st.ev_io4.wait(50) {
                        continue;
                    }
                    if stop.is_set() || shm.shutdown.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    let pulse_us = shm.io4_pulse_us.load(Ordering::Acquire);
                    let cmd_mask = shm.io4_cmd_mask.load(Ordering::Acquire).max(1);
                    if pulse_us > 0 {
                        shm.io4_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.io4_seq.fetch_add(1, Ordering::Release);
                        shm.io4_target_bit.store(cmd_mask, Ordering::Release);
                        buttons.set(cmd_mask);
                        precise_sleep_us(pulse_us as u64, freq);
                        shm.io4_target_bit.store(0, Ordering::Release);
                        buttons.set(0);
                        shm.io4_pulse_done.fetch_add(1, Ordering::Release);
                    } else {
                        let cur = shm.io4_target_bit.load(Ordering::Acquire);
                        let next = if cur == 0 { cmd_mask } else { 0 };
                        shm.io4_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.io4_seq.fetch_add(1, Ordering::Release);
                        shm.io4_target_bit.store(next, Ordering::Release);
                        buttons.set(next);
                    }
                }
            })
        })?;

        // Mai2 LED 15070 FET output (SDEZ)
        let st = state.clone();
        ctx.when_service("led15070", move |_, boards| {
            st.shm.get().led_active.store(1, Ordering::Release);
            let st = st.clone();
            boards.state("led15070.fet.updated")?.subscribe(false, move |u| {
                let Some(data) = u.data else { return };
                if data.len() >= 4 && data[0] == 0 && data[3] == LED_MAGIC_BYTE {
                    let slot = (data[1] as usize) % LED_SLOTS;
                    st.shm.get().led_recv_qpc[slot].store(qpc_now(), Ordering::Release);
                    st.shm.get().led_recv_count.fetch_add(1, Ordering::Release);
                }
            })?;
            Ok(())
        })?;

        // NFC reader (SDEZ)
        let st = state.clone();
        ctx.when(move |ctx, nfc: Nfc| {
            let st = st.clone();
            ctx.spawn("nfc", move |stop| {
                let shm = st.shm.get();
                shm.nfc_active.store(1, Ordering::Release);
                while !stop.is_set() && shm.shutdown.load(Ordering::Acquire) == 0 {
                    if !st.ev_nfc.wait(50) {
                        continue;
                    }
                    if stop.is_set() || shm.shutdown.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    let target = shm.nfc_card_target.load(Ordering::Acquire);
                    if target != 0 {
                        shm.nfc_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.nfc_card_present.store(1, Ordering::Release);
                        nfc.set_card(Some(Card::aime_with_uid(FIXED_AIME_ID, &FIXED_MIFARE_UID)));
                    } else {
                        shm.nfc_card_present.store(0, Ordering::Release);
                        nfc.release_card();
                    }
                }
            })
        })?;

        // CHUNITHM IR1 / IR5 (SDHD)
        let st = state.clone();
        ctx.when(move |ctx, chusan: Chusan| {
            let irs = chusan.irs()?;
            let st = st.clone();
            ctx.spawn("io4_chusan", move |stop| {
                let shm = st.shm.get();
                let freq = shm.qpc_freq.load(Ordering::Acquire);
                shm.io4_active.store(1, Ordering::Release);
                while !stop.is_set() && shm.shutdown.load(Ordering::Acquire) == 0 {
                    if !st.ev_io4.wait(50) {
                        continue;
                    }
                    if stop.is_set() || shm.shutdown.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    let pulse_us = shm.io4_pulse_us.load(Ordering::Acquire);
                    let cmd_mask = shm.io4_cmd_mask.load(Ordering::Acquire).max(1);
                    if pulse_us > 0 {
                        shm.io4_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.io4_seq.fetch_add(1, Ordering::Release);
                        shm.io4_target_bit.store(cmd_mask, Ordering::Release);
                        irs.set(cmd_mask);
                        precise_sleep_us(pulse_us as u64, freq);
                        shm.io4_target_bit.store(0, Ordering::Release);
                        irs.set(0);
                        shm.io4_pulse_done.fetch_add(1, Ordering::Release);
                    } else {
                        let cur = shm.io4_target_bit.load(Ordering::Acquire);
                        let next = if cur == 0 { cmd_mask } else { 0 };
                        shm.io4_emit_qpc.store(qpc_now(), Ordering::Release);
                        shm.io4_seq.fetch_add(1, Ordering::Release);
                        shm.io4_target_bit.store(next, Ordering::Release);
                        irs.set(next);
                    }
                }
            })
        })?;

        // CHUNITHM Slider + Slider LEDs (SDHD)
        let st = state;
        ctx.when(move |ctx, slider: Slider| {
            let touch = slider.touch()?;
            let st_led = st.clone();
            st_led.shm.get().led_active.store(1, Ordering::Release);
            slider.on_lights(move |leds| {
                if let Some(&[slot, _seq_hi, magic]) = leds.first() {
                    if magic == LED_MAGIC_BYTE {
                        let idx = (slot as usize) % LED_SLOTS;
                        st_led.shm.get().led_recv_qpc[idx].store(qpc_now(), Ordering::Release);
                        st_led.shm.get().led_recv_count.fetch_add(1, Ordering::Release);
                    }
                }
            })?;

            let st_touch = st.clone();
            ctx.spawn("slider", move |stop| {
                let shm = st_touch.shm.get();
                shm.slider_active.store(1, Ordering::Release);
                let mut cells = [0u8; SLIDER_CELLS];
                touch.set(&cells);
                while !stop.is_set() && shm.shutdown.load(Ordering::Acquire) == 0 {
                    if !st_touch.ev_slider.wait(50) {
                        continue;
                    }
                    if stop.is_set() || shm.shutdown.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    let seq = shm.slider_seq.fetch_add(1, Ordering::AcqRel) + 1;
                    cells[0] = ((seq % 250) + 1) as u8;
                    shm.slider_emit_qpc.store(qpc_now(), Ordering::Release);
                    touch.set(&cells);
                    shm.slider_callbacks.fetch_add(1, Ordering::Release);
                }
            })
        })?;

        Ok(Self)
    }
}
