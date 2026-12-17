// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Admin doorbells with a shadow page and a delayed register write.

use super::*;

fn get_features() -> Sqe {
    Sqe {
        opcode: ADMIN_OPC_GET_FEATURES,
        cdw10: u32::from(FEAT_NUM_QUEUES),
        ..Sqe::default()
    }
}

#[test]
fn one_admin_doorbell_covers_two_submissions() {
    let (h, _manual) = shadowed(u32::MAX);
    let slot = sq_slot(ADMIN_QUEUE_ID);
    let start = h.admin_tail;
    assert_eq!(word(&h, EVENTIDX + slot), u32::from(start));
    // Only the first move crosses EventIdx. Its write arrives after
    // the second command has been published.
    for tail in [start, start + 1] {
        put_sqe(&h, ASQ, tail, get_features(), tail);
        set_word(&h, SHADOW + slot, u32::from(tail + 1));
    }
    h.sq_doorbell(ADMIN_QUEUE_ID, start + 1);
    for index in [start, start + 1] {
        let cqe = Cqe::decode(
            &h.read_guest(ACQ + u64::from(index) * CQE_SIZE as u64, CQE_SIZE),
        );
        assert_eq!(
            (cqe.phase, cqe.cid, cqe.status()),
            (true, index, Status::SUCCESS)
        );
    }
    assert_eq!(word(&h, EVENTIDX + slot), u32::from(start + 2));
    // A stale notification must not run a lap of old commands.
    let before = h.msi_count();
    h.sq_doorbell(ADMIN_QUEUE_ID, start + 1);
    assert_eq!(h.msi_count(), before);
    // An invalid shadow value must not make that old write authoritative.
    set_word(&h, SHADOW + slot, u32::MAX);
    h.sq_doorbell(ADMIN_QUEUE_ID, start + 1);
    assert_eq!(h.msi_count(), before);
    assert_eq!(word(&h, EVENTIDX + slot), u32::from(start + 2));
}

#[test]
fn a_delayed_admin_head_frees_both_slots_across_wrap() {
    let (mut h, _manual) = shadowed(u32::MAX);
    while h.admin_tail != ADMIN_QDEPTH - 1 {
        assert_eq!(h.admin(get_features()).status(), Status::SUCCESS);
    }
    h.submit_admin(get_features());
    h.submit_admin(get_features());
    let slot = cq_slot(ADMIN_QUEUE_ID);
    set_word(&h, SHADOW + slot, 0);
    set_word(&h, SHADOW + slot, 1);
    h.cq_doorbell(ADMIN_QUEUE_ID, 0);
    let head = h.ctrl.lock().admin_cq.as_ref().expect("admin CQ").head;
    assert_eq!(head, 1);
    assert_eq!(word(&h, EVENTIDX + slot), 1);
}

#[test]
fn admin_register_doorbells_survive_migration() {
    let (src, _manual) = shadowed(u32::MAX);
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("NVMe state");
    let mut dst = Harness::new();
    for page in [SHADOW, EVENTIDX, ASQ, ACQ] {
        dst.mem()
            .write(page, &src.read_guest(page, 4096))
            .expect("guest memory");
    }
    dst.ctrl.restore_migrate_state(&state).expect("restore");
    dst.ctrl.resume();
    dst.admin_tail = src.admin_tail;
    dst.admin_cq_head = src.admin_cq_head;
    for _ in 0..ADMIN_QDEPTH {
        assert_eq!(dst.admin(get_features()).status(), Status::SUCCESS);
    }
}
