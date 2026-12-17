// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Doorbell buffer pages and shadow pointers no driver should give.

use vmm_core::mem::RegionKind;

use super::dbbuf::{
    config, cq_slot, set_word, sq_slot, word, DATA, EVENTIDX, SHADOW,
};
use super::*;

/// A page of ROM just past the harness's RAM.
const ROM: u64 = GUEST_RAM as u64;

fn with_rom(h: &Harness) {
    h.physmap
        .add_region_anon(ROM, 0x1000, RegionKind::Rom)
        .expect("a ROM page");
}

/// Shadow doorbells, and queue pair 1 with a CQ of `cq_depth` entries
/// and a read in every SQ entry.
fn shadowed(cq_depth: u16) -> (Harness, Arc<Manual>) {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    h.create_io_queues_sized(1, IO_QDEPTH, cq_depth, SQ1, CQ1);
    for slot in 0..IO_QDEPTH {
        put_sqe(&h, SQ1, slot, Sqe::read(0, 1, DATA, 0), slot);
    }
    (h, manual)
}

/// The head and tail the controller holds for SQ 1.
fn sq_cursors(h: &Harness) -> (u16, u16) {
    let st = h.ctrl.state.lock().expect("state lock");
    let sq = st.io_sqs[0].as_ref().expect("SQ 1");
    (sq.head, sq.tail)
}

fn cq_head(h: &Harness) -> u16 {
    let st = h.ctrl.state.lock().expect("state lock");
    st.io_cqs[0].as_ref().expect("CQ 1").head
}

#[test]
fn a_config_refuses_a_page_it_cannot_write_and_writes_nothing() {
    let mut h = Harness::new();
    with_rom(&h);
    h.enable();
    let refused = Status::of(SC_INVALID_FIELD | SC_DNR);
    set_word(&h, SHADOW + sq_slot(ADMIN_QUEUE_ID), 0xAAAA);
    set_word(&h, EVENTIDX + sq_slot(ADMIN_QUEUE_ID), 0xBBBB);

    assert_eq!(config(&mut h, SHADOW, ROM).status(), refused);
    assert_eq!(config(&mut h, ROM, EVENTIDX).status(), refused);
    assert_eq!(word(&h, SHADOW + sq_slot(ADMIN_QUEUE_ID)), 0xAAAA);
    assert_eq!(word(&h, EVENTIDX + sq_slot(ADMIN_QUEUE_ID)), 0xBBBB);
    assert!(h.ctrl.state.lock().expect("state lock").dbbuf.is_none());
}

#[test]
fn a_restore_refuses_a_page_it_cannot_write() {
    use vmm_devices::lifecycle::NvmeMigrateDoorbellBuffers;
    use vmm_devices::DeviceMigrateState;

    let mut src = Harness::new();
    src.enable();
    assert_eq!(config(&mut src, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("an enabled controller has state");
    let DeviceMigrateState::Nvme(good) = state else {
        panic!("an NVMe payload");
    };

    for (shadow, eventidx) in [(ROM, EVENTIDX), (SHADOW, ROM)] {
        let mut bad = good.clone();
        bad.doorbell_buffers = Some(NvmeMigrateDoorbellBuffers {
            shadow,
            eventidx,
            sq_by_register: 0,
            cq_by_register: 0,
        });
        let dst = Harness::new();
        with_rom(&dst);
        let error = dst
            .ctrl
            .restore_migrate_state(&DeviceMigrateState::Nvme(bad))
            .expect_err("a read-only page");
        assert!(error.to_string().contains("not writable"), "{error}");
    }
}

#[test]
fn a_shadow_tail_that_is_no_queue_position_is_not_taken() {
    let (mut h, manual) = shadowed(IO_QDEPTH);
    let no_position = [64u32, 65, 127, 4096, 0xFFFF, 0x1_0000, u32::MAX];
    for bad in no_position {
        set_word(&h, SHADOW + sq_slot(1), bad);
        h.sq_doorbell(1, 1);
        assert_eq!(sq_cursors(&h), (0, 0), "tail {bad:#x}");
    }
    // The same with the tail held here away from zero.
    set_word(&h, SHADOW + sq_slot(1), 3);
    h.sq_doorbell(1, 3);
    for bad in no_position {
        set_word(&h, SHADOW + sq_slot(1), bad);
        h.sq_doorbell(1, 1);
        assert_eq!(sq_cursors(&h), (3, 3), "tail {bad:#x}");
    }
    assert_eq!(manual.queued(), 3);

    // Take up to the backend's depth of 64, which leaves two waiting:
    // head 0, tail 2. A second config samples the page with the queue
    // not empty, and takes no tail behind the one held or a lap on.
    set_word(&h, SHADOW + sq_slot(1), 2);
    h.sq_doorbell(1, 2);
    assert_eq!(manual.queued(), 64);
    assert_eq!(sq_cursors(&h), (0, 2));
    for bad in [1u32, 0] {
        set_word(&h, SHADOW + sq_slot(1), bad);
        assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
        assert_eq!(sq_cursors(&h), (0, 2), "tail {bad}");
    }
}

/// Queue `count` more reads on SQ 1 and finish them.
fn complete(h: &Harness, manual: &Arc<Manual>, tail: &mut u16, count: u16) {
    *tail += count;
    set_word(h, SHADOW + sq_slot(1), u32::from(*tail));
    h.sq_doorbell(1, *tail);
    manual.complete_all();
}

#[test]
fn a_shadow_head_past_the_tail_frees_nothing() {
    let (h, manual) = shadowed(8);
    let mut tail = 0;
    complete(&h, &manual, &mut tail, 1);
    h.wait_cqe(CQ1, 0, true);

    // One completion written: head 0, tail 1.
    for bad in [2u32, 3, 7, 8, 9, 0xFFFF, 0x1_0000, u32::MAX] {
        set_word(&h, SHADOW + cq_slot(1), bad);
        h.cq_doorbell(1, 0);
        assert_eq!(cq_head(&h), 0, "head {bad:#x}");
    }

    // The same with the tail wrapped behind the head: head 5, tail 2.
    complete(&h, &manual, &mut tail, 6);
    set_word(&h, SHADOW + cq_slot(1), 5);
    h.cq_doorbell(1, 0);
    complete(&h, &manual, &mut tail, 3);
    h.wait_cqe(CQ1, 1, false);
    for bad in [3u32, 4, 8, 9, 10, 0xFFFF, 0x1_0000, u32::MAX] {
        set_word(&h, SHADOW + cq_slot(1), bad);
        h.cq_doorbell(1, 0);
        assert_eq!(cq_head(&h), 5, "head {bad:#x}");
    }
    set_word(&h, SHADOW + cq_slot(1), 1);
    h.cq_doorbell(1, 0);
    assert_eq!(cq_head(&h), 1);
}
