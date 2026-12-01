// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The work a backend defers from a kick runs with the register lock
//! released, and before the interrupt for that kick.

use std::sync::Weak;

use vmm_core::common::WriteOp;

use super::*;

const RAM_GPA: u64 = 0x4000;

/// What the transport looked like when the hand-off ran.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    lock_free: bool,
    isr: u8,
}

/// A backend that defers work from every kick and asks for an
/// interrupt.
#[derive(Default)]
struct DeferringDevice {
    transport: Mutex<Weak<VirtioPciDevice<DeferringDevice>>>,
    seen: Mutex<Vec<Seen>>,
}

impl VirtioDevice for DeferringDevice {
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

    fn notify_queue_split<'a>(
        &'a self,
        _queue_idx: u16,
        _queues: &mut [VirtQueue],
        _physmap: &PhysMap,
    ) -> (bool, Option<crate::Handoff<'a>>) {
        let handoff = Box::new(move || {
            let transport = self
                .transport
                .lock()
                .expect("transport slot")
                .upgrade()
                .expect("the transport is alive");
            self.seen.lock().expect("seen lock").push(Seen {
                lock_free: transport.virtio_state.try_lock().is_ok(),
                isr: transport
                    .isr_status
                    .load(std::sync::atomic::Ordering::Acquire),
            });
        });
        (true, Some(handoff))
    }
}

#[test]
fn deferred_work_runs_outside_the_lock_and_before_the_interrupt() {
    let physmap = Arc::new(
        PhysMap::new_anon(RAM_GPA, 0x4000).expect("create guest memory"),
    );
    let dev = VirtioPciDevice::new(
        DeferringDevice::default(),
        bits::VIRTIO_DEV_TYPE_BLOCK,
        1,
        4,
        8,
        None,
        physmap,
        Arc::new(PioBus::new()),
        Arc::new(MmioBus::new()),
        None,
    );
    *dev.device.transport.lock().expect("transport slot") =
        Arc::downgrade(&dev);
    let write = |reg: u16, val: &[u8]| {
        let wo = WriteOp::from_buf(val);
        dev.bar_rw(BarN::BAR0, usize::from(reg), RWOp::Write(&wo));
    };
    write(
        bits::LEGACY_REG_DEVICE_STATUS,
        &[bits::STATUS_ACKNOWLEDGE
            | bits::STATUS_DRIVER
            | bits::STATUS_DRIVER_OK],
    );
    let pfn = (RAM_GPA / vmm_core::common::PAGE_SIZE as u64) as u32;
    write(bits::LEGACY_REG_QUEUE_PFN, &pfn.to_le_bytes());

    write(bits::LEGACY_REG_QUEUE_NOTIFY, &[0, 0]);

    assert_eq!(
        *dev.device.seen.lock().expect("seen lock"),
        [Seen {
            lock_free: true,
            isr: 0,
        }],
    );
    assert_eq!(
        dev.isr_status.load(std::sync::atomic::Ordering::Acquire),
        bits::ISR_QUEUE_INTR,
        "the interrupt the kick asked for was not raised",
    );
}
