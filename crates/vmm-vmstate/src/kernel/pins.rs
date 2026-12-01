// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The interrupt pin levels in a saved IOAPIC and ATPIC.
//!
//! The kernel keeps one assert count per pin and only sends an
//! interrupt when the count goes from 0 to 1. The userspace devices
//! that assert those pins do not save their own side: a restored device
//! starts with every pin low and raises again from its restored rings.
//! A count kept from the save is then never matched by a deassert, and
//! a device that thinks its pin is high never asserts it again.

use std::mem::size_of;
use std::sync::Arc;

use bhyve_api::{
    vdi_atpic_v1, vdi_hpet_v1, vdi_ioapic_v1, vdi_version_entry_v1, VDC_ATPIC,
    VDC_HPET, VDC_IOAPIC,
};
use vmm_core::hdl::VmmHdl;

use super::checks::read_class_layouts;
use super::{import_device_state_into, ImportSink, KernelSink};
use crate::xsave::XsavePlan;
use crate::{DevicePayload, KernelState, StateError};

const HPET_TIMER_LEVEL: u64 = 1 << 1;
const HPET_TIMER_ENABLE: u64 = 1 << 2;
const HPET_TIMER_FSB: u64 = 1 << 14;
const HPET_TIMER_ROUTE_SHIFT: u64 = 9;
const HPET_TIMER_ROUTE_MASK: u64 = 0x1f;

/// Import `state` into a VM whose userspace devices are restored next,
/// then run `restore_devices`.
///
/// A restored device raises its INTx pin from its rings. Raised before
/// the import, the assert lands on a masked default RTE, and the import
/// then sets the count back to the saved one: the device holds its pin
/// high and the kernel never delivers that pin again.
///
/// Time data must already be imported. The VM must be paused.
///
/// # Errors
///
/// The import's error, or the one `restore_devices` gives.
pub fn import_before_devices<E: From<StateError>>(
    hdl: &Arc<VmmHdl>,
    state: KernelState,
    num_cpus: u32,
    xsave: &XsavePlan<'_>,
    v10_peer: bool,
    log: &slog::Logger,
    restore_devices: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    let layouts = read_class_layouts(hdl)?;
    import_before_devices_into(
        &KernelSink { hdl },
        &layouts,
        state,
        num_cpus,
        xsave,
        (crate::cpu::host_is_amd(), v10_peer),
        log,
        restore_devices,
    )
}

fn import_before_devices_into<E: From<StateError>>(
    sink: &dyn ImportSink,
    layouts: &[vdi_version_entry_v1],
    mut state: KernelState,
    num_cpus: u32,
    xsave: &XsavePlan<'_>,
    host: (bool, bool),
    log: &slog::Logger,
    restore_devices: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    clear_device_levels(&mut state)?;
    import_device_state_into(
        sink, layouts, &state, num_cpus, xsave, host, log,
    )?;
    restore_devices()
}

/// Set every IOAPIC and ATPIC pin count to what the kernel's own
/// devices hold: the HPET timers that are level-triggered and pending.
/// The PIT and the RTC only pulse, so they hold no count.
fn clear_device_levels(state: &mut KernelState) -> Result<(), StateError> {
    let hpet: vdi_hpet_v1 = read(payload(state, VDC_HPET, "hpet")?)?;
    let held = hpet_levels(&hpet);

    let ioapic = payload_mut(state, VDC_IOAPIC, "ioapic")?;
    let mut pins: vdi_ioapic_v1 = read(ioapic)?;
    pins.vi_pin_level = held;
    write(ioapic, &pins);

    let atpic = payload_mut(state, VDC_ATPIC, "atpic")?;
    let mut chips: vdi_atpic_v1 = read(atpic)?;
    for chip in &mut chips.va_chip {
        chip.vac_level = [0; 8];
    }
    write(atpic, &chips);
    Ok(())
}

fn hpet_levels(hpet: &vdi_hpet_v1) -> [u32; 32] {
    let mut levels = [0u32; 32];
    for (n, timer) in hpet.vh_timers.iter().enumerate() {
        let config = timer.vht_config;
        let pending = hpet.vh_isr & (1 << n) != 0;
        let level = config & HPET_TIMER_LEVEL != 0
            && config & HPET_TIMER_ENABLE != 0
            && config & HPET_TIMER_FSB == 0;
        if pending && level {
            let pin =
                (config >> HPET_TIMER_ROUTE_SHIFT) & HPET_TIMER_ROUTE_MASK;
            levels[pin as usize] += 1;
        }
    }
    levels
}

fn payload<'a>(
    state: &'a KernelState,
    class: u16,
    name: &str,
) -> Result<&'a DevicePayload, StateError> {
    state
        .devices
        .iter()
        .find(|d| d.class == class && d.version == 1)
        .ok_or_else(|| missing(name))
}

fn payload_mut<'a>(
    state: &'a mut KernelState,
    class: u16,
    name: &str,
) -> Result<&'a mut DevicePayload, StateError> {
    state
        .devices
        .iter_mut()
        .find(|d| d.class == class && d.version == 1)
        .ok_or_else(|| missing(name))
}

fn missing(name: &str) -> StateError {
    StateError::State(format!("{name}: no version 1 state in the payload"))
}

/// Only for the plain-integer vmm-data structs, for which every bit
/// pattern is a valid value.
fn read<T: Copy>(dev: &DevicePayload) -> Result<T, StateError> {
    if dev.data.len() != size_of::<T>() {
        return Err(StateError::State(format!(
            "{}: payload has {} bytes, this build reads {}",
            dev.name,
            dev.data.len(),
            size_of::<T>()
        )));
    }
    // SAFETY: the length is checked above, and T is a vmm-data struct
    // of integers only.
    Ok(unsafe { std::ptr::read_unaligned(dev.data.as_ptr().cast::<T>()) })
}

fn write<T: Copy>(dev: &mut DevicePayload, value: &T) {
    // SAFETY: `value` is a live T of `size_of::<T>()` bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (value as *const T).cast::<u8>(),
            size_of::<T>(),
        )
    };
    dev.data.copy_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::super::checks::fixtures;
    use super::*;

    fn blob<T: Copy>(name: &str, class: u16, value: &T) -> DevicePayload {
        let mut dev = DevicePayload {
            name: name.into(),
            class,
            version: 1,
            data: vec![0; size_of::<T>()],
        };
        write(&mut dev, value);
        dev
    }

    fn state(hpet: &vdi_hpet_v1) -> KernelState {
        let mut ioapic = vdi_ioapic_v1::default();
        ioapic.vi_pin_level[4] = 1;
        ioapic.vi_pin_level[21] = 1;
        ioapic.vi_pin_reg[21] = 0x1_a022;
        let mut atpic = vdi_atpic_v1::default();
        atpic.va_chip[0].vac_level[4] = 1;
        KernelState {
            vcpus: Vec::new(),
            devices: vec![
                blob("ioapic", VDC_IOAPIC, &ioapic),
                blob("atpic", VDC_ATPIC, &atpic),
                blob("hpet", VDC_HPET, hpet),
            ],
        }
    }

    fn ioapic(state: &KernelState) -> vdi_ioapic_v1 {
        read(payload(state, VDC_IOAPIC, "ioapic").unwrap()).unwrap()
    }

    const PIN: usize = 11;

    /// The kernel's IOAPIC pin counts, as far as delivery goes. Before
    /// the import, every RTE is the masked default.
    #[derive(Default)]
    struct PinModel {
        counts: RefCell<[u32; 32]>,
        imported: Cell<bool>,
        delivered: RefCell<Vec<usize>>,
    }

    impl PinModel {
        fn assert_pin(&self, pin: usize) {
            let mut counts = self.counts.borrow_mut();
            counts[pin] += 1;
            if counts[pin] == 1 && self.imported.get() {
                self.delivered.borrow_mut().push(pin);
            }
        }

        fn deassert_pin(&self, pin: usize) {
            let mut counts = self.counts.borrow_mut();
            counts[pin] = counts[pin].saturating_sub(1);
        }
    }

    impl ImportSink for PinModel {
        fn write_class(
            &self,
            class: u16,
            _version: u16,
            _vcpuid: Option<i32>,
            data: &[u8],
        ) -> Result<(), StateError> {
            if class == VDC_IOAPIC {
                let dev = DevicePayload {
                    name: "ioapic".into(),
                    class,
                    version: 1,
                    data: data.to_vec(),
                };
                let pins: vdi_ioapic_v1 = read(&dev)?;
                *self.counts.borrow_mut() = pins.vi_pin_level;
                self.imported.set(true);
            }
            Ok(())
        }

        fn write_reg(
            &self,
            _vcpuid: i32,
            _write: super::super::checks::RegWrite,
        ) -> std::io::Result<()> {
            Ok(())
        }

        fn set_run_state(
            &self,
            _vcpuid: i32,
            _run_state: u32,
            _sipi_vector: u8,
        ) -> Result<(), StateError> {
            Ok(())
        }

        fn set_fpu(
            &self,
            _vcpuid: i32,
            _area: &[u8],
        ) -> Result<(), StateError> {
            Ok(())
        }
    }

    /// A userspace INTx device: it asserts only on a low-to-high edge
    /// of its own idea of the pin.
    struct IntxDevice<'a> {
        model: &'a PinModel,
        high: Cell<bool>,
    }

    impl IntxDevice<'_> {
        fn set(&self, level: bool) {
            match (self.high.replace(level), level) {
                (false, true) => self.model.assert_pin(PIN),
                (true, false) => self.model.deassert_pin(PIN),
                _ => {}
            }
        }
    }

    /// The fixture's class table, with the pin-holding classes at the
    /// size this build reads.
    fn layouts() -> Vec<vdi_version_entry_v1> {
        let mut layouts = fixtures::kernel_layouts();
        for entry in &mut layouts {
            entry.vve_len_expect = match entry.vve_class {
                VDC_IOAPIC => size_of::<vdi_ioapic_v1>() as u16,
                VDC_ATPIC => size_of::<vdi_atpic_v1>() as u16,
                VDC_HPET => size_of::<vdi_hpet_v1>() as u16,
                _ => continue,
            };
        }
        layouts
    }

    fn saved_with_pin(level: u32) -> KernelState {
        let mut saved = state(&vdi_hpet_v1::default());
        let ioapic = payload_mut(&mut saved, VDC_IOAPIC, "ioapic").unwrap();
        let mut pins: vdi_ioapic_v1 = read(ioapic).unwrap();
        pins.vi_pin_level[PIN] = level;
        write(ioapic, &pins);
        let mut full = fixtures::good_state();
        full.devices
            .retain(|d| ![VDC_IOAPIC, VDC_ATPIC, VDC_HPET].contains(&d.class));
        full.devices.extend(saved.devices);
        full
    }

    #[test]
    fn an_intx_device_raised_in_a_restore_keeps_delivering() {
        // Saved low: the restore's raise is new. Saved high: the count
        // is stale, because the restored device starts low.
        for saved_level in [0, 1] {
            let model = PinModel::default();
            let device = IntxDevice {
                model: &model,
                high: Cell::new(false),
            };
            let xsave = fixtures::test_xsave();
            let plan = XsavePlan {
                source: &xsave,
                local: &xsave,
                guest: 0x3,
            };
            import_before_devices_into(
                &model,
                &layouts(),
                saved_with_pin(saved_level),
                1,
                &plan,
                (false, true),
                &slog::Logger::root(slog::Discard, slog::o!()),
                || {
                    device.set(true);
                    Ok::<(), StateError>(())
                },
            )
            .expect("import");
            assert_eq!(*model.delivered.borrow(), [PIN], "{saved_level}");

            // The guest services it, and the device raises again.
            device.set(false);
            device.set(true);
            assert_eq!(*model.delivered.borrow(), [PIN, PIN]);
            assert_eq!(model.counts.borrow()[PIN], 1);
        }
    }

    #[test]
    fn device_levels_are_cleared_and_the_rest_is_kept() {
        let mut state = state(&vdi_hpet_v1::default());
        clear_device_levels(&mut state).expect("clear");
        let pins = ioapic(&state);
        assert_eq!(pins.vi_pin_level, [0; 32]);
        assert_eq!(pins.vi_pin_reg[21], 0x1_a022);
        let atpic: vdi_atpic_v1 =
            read(payload(&state, VDC_ATPIC, "atpic").unwrap()).unwrap();
        assert_eq!(atpic.va_chip[0].vac_level, [0; 8]);
    }

    #[test]
    fn a_pending_level_hpet_timer_keeps_its_pin() {
        let mut hpet = vdi_hpet_v1 {
            vh_isr: 0b101,
            ..Default::default()
        };
        let level = HPET_TIMER_LEVEL | HPET_TIMER_ENABLE;
        hpet.vh_timers[0].vht_config = level | (20 << HPET_TIMER_ROUTE_SHIFT);
        // Level but not pending, and MSI: neither holds a pin.
        hpet.vh_timers[1].vht_config = level | (21 << HPET_TIMER_ROUTE_SHIFT);
        hpet.vh_timers[2].vht_config =
            level | HPET_TIMER_FSB | (22 << HPET_TIMER_ROUTE_SHIFT);
        let mut state = state(&hpet);
        clear_device_levels(&mut state).expect("clear");
        let mut want = [0u32; 32];
        want[20] = 1;
        assert_eq!(ioapic(&state).vi_pin_level, want);
    }

    #[test]
    fn a_short_payload_is_refused() {
        let mut state = state(&vdi_hpet_v1::default());
        state.devices[0].data.pop();
        let err = clear_device_levels(&mut state).expect_err("short");
        assert!(err.to_string().contains("ioapic"), "{err}");
    }
}
