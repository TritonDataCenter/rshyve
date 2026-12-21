// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a halt or a drop lets go of. A `DiskSync` that goes closes the
//! backing store and gives a zvol its write cache setting back, so these
//! tests watch for it to go.

use std::sync::Weak;

use vmm_devices::lifecycle::prepare_unplug;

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

#[test]
fn a_running_device_that_halts_closes_its_store() {
    let (block, store) = device();
    block.halt();
    assert!(store.upgrade().is_none(), "the backing store is still open");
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
