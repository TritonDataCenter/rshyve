// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The backend is told where each queue's MSI-X message goes, and is
//! told again when a mask, the enable bit or a reset moves it.

use vmm_core::common::WriteOp;
use vmm_devices::pci::bits::RegCmd;

use super::*;

const VECTOR: u16 = 1;
const ADDR: u64 = 0xFEE0_4000;
const DATA: u64 = 0x51;
/// Where vector 1's entry starts in the table BAR.
const ENTRY: usize = 16;
/// Where the MSI-X capability sits in config space.
const MSIX_CAP: u8 = 0x40;
const MSIX_ENABLE: u32 = 1 << 31;
const MSIX_FUNC_MASK: u32 = 1 << 30;

/// A backend that keeps the last route it was given for each queue.
#[derive(Default)]
struct RoutedDevice {
    routes: Mutex<[Option<(u64, u64)>; 2]>,
}

impl VirtioDevice for RoutedDevice {
    fn device_features(&self) -> u64 {
        0
    }

    fn set_features(&self, _features: u64) {}

    fn cfg_read(&self, _offset: u16, _len: u8) -> u32 {
        0
    }

    fn cfg_write(&self, _offset: u16, _val: u32, _len: u8) {}

    fn reset(&self) {}

    fn process_queue(
        &self,
        _queue_idx: u16,
        _queue: &mut VirtQueue,
        _head: u16,
        _physmap: &PhysMap,
    ) -> u32 {
        0
    }

    fn queue_intr_route(&self, queue_idx: u16, route: Option<(u64, u64)>) {
        self.routes.lock().expect("routes lock")[usize::from(queue_idx)] =
            route;
    }
}

struct Rig {
    dev: Arc<VirtioPciDevice<RoutedDevice>>,
}

impl Rig {
    fn new() -> Self {
        let dev = VirtioPciDevice::new(
            RoutedDevice::default(),
            bits::VIRTIO_DEV_TYPE_NET,
            2,
            4,
            8,
            None,
            Arc::new(PhysMap::new()),
            Arc::new(PioBus::new()),
            Arc::new(MmioBus::new()),
            Some(null_msix(3)),
        );
        Self { dev }
    }

    fn route(&self, queue: usize) -> Option<(u64, u64)> {
        self.dev.device.routes.lock().expect("routes lock")[queue]
    }

    fn table(&self, offset: usize, val: u32) {
        let bytes = val.to_le_bytes();
        let wo = WriteOp::from_buf(&bytes);
        self.dev.bar_rw(BarN::BAR4, offset, RWOp::Write(&wo));
    }

    fn msix_control(&self, bits: u32) {
        self.dev.cap_chain_write(MSIX_CAP, bits);
    }

    /// Give queue 0 the test vector, through the legacy register a
    /// driver that turned MSI-X on uses.
    fn assign(&self, vector: u16) {
        let wo = WriteOp::from_buf(&[0, 0]);
        self.dev.bar_rw(
            BarN::BAR0,
            usize::from(bits::LEGACY_REG_QUEUE_SELECT),
            RWOp::Write(&wo),
        );
        let bytes = vector.to_le_bytes();
        let wo = WriteOp::from_buf(&bytes);
        self.dev.bar_rw(
            BarN::BAR0,
            usize::from(bits::LEGACY_REG_MSIX_QUEUE_VECTOR),
            RWOp::Write(&wo),
        );
    }

    /// A driver that has programmed and unmasked the vector, turned
    /// MSI-X on and given the vector to queue 0.
    fn routed() -> Self {
        let rig = Self::new();
        rig.dev
            .cfg_write(0x04, 2, u32::from(RegCmd::MMIO_EN.bits()));
        rig.table(ENTRY, ADDR as u32);
        rig.table(ENTRY + 4, 0);
        rig.table(ENTRY + 8, DATA as u32);
        rig.table(ENTRY + 12, 0);
        rig.msix_control(MSIX_ENABLE);
        rig.assign(VECTOR);
        rig
    }
}

#[test]
fn a_queue_with_a_live_vector_has_a_route() {
    let rig = Rig::routed();

    assert_eq!(rig.route(0), Some((ADDR, DATA)));
    assert_eq!(rig.route(1), None, "queue 1 was given no vector");
}

/// A kernel backend sends whatever it holds, so the route has to be
/// gone by the time the mask write returns to the guest.
#[test]
fn masking_the_vector_takes_the_route_away_and_unmasking_gives_it_back() {
    let rig = Rig::routed();

    rig.table(ENTRY + 12, 1);
    assert_eq!(rig.route(0), None);

    rig.table(ENTRY + 12, 0);
    assert_eq!(rig.route(0), Some((ADDR, DATA)));
}

#[test]
fn the_function_mask_and_the_enable_bit_take_every_route_away() {
    let rig = Rig::routed();

    rig.msix_control(MSIX_ENABLE | MSIX_FUNC_MASK);
    assert_eq!(rig.route(0), None, "the function mask is set");
    rig.msix_control(MSIX_ENABLE);
    assert_eq!(rig.route(0), Some((ADDR, DATA)));

    rig.msix_control(0);
    assert_eq!(rig.route(0), None, "MSI-X is off");
}

#[test]
fn a_new_address_reaches_the_backend() {
    let rig = Rig::routed();

    rig.table(ENTRY, 0xFEE0_5000);

    assert_eq!(rig.route(0), Some((0xFEE0_5000, DATA)));
}

#[test]
fn taking_the_vector_from_the_queue_takes_the_route_away() {
    let rig = Rig::routed();

    rig.assign(bits::VIRTIO_MSI_NO_VECTOR);

    assert_eq!(rig.route(0), None);
}

/// The next driver starts with no vectors, and a route left behind
/// would deliver its interrupts to the last driver's handler.
#[test]
fn a_device_reset_takes_every_route_away() {
    let rig = Rig::routed();

    let wo = WriteOp::from_buf(&[0]);
    rig.dev.bar_rw(
        BarN::BAR0,
        usize::from(bits::LEGACY_REG_DEVICE_STATUS),
        RWOp::Write(&wo),
    );

    assert_eq!(rig.route(0), None);
}
