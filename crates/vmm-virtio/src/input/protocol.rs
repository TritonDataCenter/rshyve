// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! virtio-input wire layout (VIRTIO 1.3 5.8) and the evdev codes the
//! devices here report.

/// Driver to device: which config payload to show.
pub const CFG_UNSET: u8 = 0x00;
pub const CFG_ID_NAME: u8 = 0x01;
pub const CFG_ID_SERIAL: u8 = 0x02;
pub const CFG_ID_DEVIDS: u8 = 0x03;
pub const CFG_PROP_BITS: u8 = 0x10;
pub const CFG_EV_BITS: u8 = 0x11;
pub const CFG_ABS_INFO: u8 = 0x12;

/// `select`, `subsel`, `size`, five reserved bytes, then the payload.
pub const CFG_HEADER: usize = 8;
/// The payload union: a string, a bitmap, an absinfo or the ids.
pub const CFG_PAYLOAD: usize = 128;
pub const CONFIG_SIZE: u16 = (CFG_HEADER + CFG_PAYLOAD) as u16;

/// `struct virtio_input_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub type_: u16,
    pub code: u16,
    pub value: u32,
}

/// The bytes one event takes in an event buffer.
pub const EVENT_SIZE: usize = 8;

impl Event {
    pub const fn new(type_: u16, code: u16, value: u32) -> Self {
        Self { type_, code, value }
    }

    pub const fn syn() -> Self {
        Self::new(EV_SYN, SYN_REPORT, 0)
    }

    /// The little-endian form the guest reads.
    pub fn to_le(self) -> [u8; EVENT_SIZE] {
        let mut out = [0u8; EVENT_SIZE];
        out[0..2].copy_from_slice(&self.type_.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }
}

/// `struct virtio_input_absinfo`: min, max, fuzz, flat, res.
pub fn abs_info(min: u32, max: u32) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&min.to_le_bytes());
    out[4..8].copy_from_slice(&max.to_le_bytes());
    out
}

/// `struct virtio_input_devids`: bustype, vendor, product, version.
pub fn dev_ids(
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
) -> [u8; 8] {
    let mut out = [0u8; 8];
    for (i, v) in [bustype, vendor, product, version].into_iter().enumerate() {
        out[i * 2..][..2].copy_from_slice(&v.to_le_bytes());
    }
    out
}

// linux/input-event-codes.h
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_REP: u16 = 0x14;

pub const SYN_REPORT: u16 = 0;

pub const REL_WHEEL: u16 = 0x08;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// One past the highest key code evdev has (`KEY_CNT`).
pub const KEY_CNT: u16 = 0x300;

/// linux/input.h
pub const BUS_VIRTUAL: u16 = 0x06;

/// The tablet's range, which [`vmm_devices::input::PointerSink`] already
/// scales to.
pub const TABLET_MAX: u32 = 0x7FFF;
