// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a halt or a drop lets go of. A `DiskSync` that goes closes the
//! backing store and gives a zvol its write cache setting back, so these
//! tests watch for it to go.

use std::sync::Weak;

use vmm_devices::lifecycle::prepare_unplug;

use super::inflight::{Rig, LIMIT, REQ};
use super::*;

const BUDGET: Duration = Duration::from_secs(10);

fn device() -> (Arc<VirtioBlock>, Weak<DiskSync>) {
    let block = Arc::new(make_test_block(8192));
    let store = Arc::downgrade(&block.disk.get().expect("an open store"));
    (block, store)
}

#[test]
fn an_unplug_closes_the_store_while_the_device_is_still_referenced() {
    let (block, store) = device();
    let device: Arc<dyn Lifecycle> = block.clone();

    prepare_unplug(&device, BUDGET).expect("unplug");
    assert!(store.upgrade().is_none(), "the backing store is still open");
    assert!(block.is_quiesced());

    // Nothing brings it back.
    block.resume();
    assert!(!block.backing_attached());
    block.halt();
}

/// Every halt waits for the worker that is still at the disk, a second
/// one too: teardown halts a device whose unplug it stopped waiting for.
#[test]
fn a_halt_waits_for_a_worker_at_the_disk() {
    let rig = Rig::new(&[REQ]);
    let store = Arc::downgrade(&rig.block.disk.get().expect("an open store"));
    rig.block.start().expect("start");
    rig.hold(true);
    rig.kick(0);
    wait_for("the request never reached the disk", || rig.chunks() > 0);
    rig.block.pause_within(Duration::from_millis(20));

    thread::scope(|s| {
        let halts = [(); 2].map(|()| s.spawn(|| rig.block.halt()));
        thread::sleep(Duration::from_millis(200));
        assert!(halts.iter().all(|h| !h.is_finished()), "a halt gave up");
        assert!(store.upgrade().is_some(), "closed under a worker");
        assert_eq!(rig.block.indicator.state(), IndicatedState::Pause);
        rig.hold(false);
    });
    assert_eq!(rig.block.indicator.state(), IndicatedState::Halt);
    assert!(store.upgrade().is_none(), "the backing store is still open");
}

/// A pause past its grace holds a large request between chunks. The halt
/// ends it there and then, and nothing more reaches the disk.
#[test]
fn a_halt_ends_a_request_that_a_pause_holds() {
    const BIG: usize = 4 * LIMIT as usize;
    let rig = Rig::build(bits::VIRTIO_BLK_T_OUT, &[BIG]);
    rig.block.start().expect("start");
    rig.slow(25);
    rig.kick(0);
    wait_for("the request never reached the disk", || rig.chunks() > 0);
    rig.block.pause_within(Duration::from_millis(20));
    thread::sleep(Duration::from_millis(200));
    let moved = rig.chunks();
    assert!(moved < BIG / REQ, "the pause never held it");

    rig.block.halt();
    assert_eq!(rig.chunks(), moved, "the halt let the request run on");
    assert_eq!(rig.used(), 0, "a request cut short was reported done");
    assert!(!rig.block.backing_attached());
    assert_eq!(rig.in_flight(), (0, 0));
}

/// A parked worker used to wait for a resume that never came.
#[test]
fn a_paused_device_that_is_dropped_closes_its_store() {
    let (block, store) = device();
    block.pause();
    wait_for("the workers to park", || block.is_quiesced());
    drop(block);
    wait_for("the store to close", || store.upgrade().is_none());
}
