// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Shadow doorbells: commands taken and completions acknowledged
//! without a doorbell write, and the interrupts that go with them.

use super::*;

mod admin;

pub(super) const SHADOW: u64 = 0x70000;
pub(super) const EVENTIDX: u64 = 0x71000;
pub(super) const DATA: u64 = 0x50000;

pub(super) fn sq_slot(qid: u16) -> u64 {
    u64::from(qid) * 8
}

pub(super) fn cq_slot(qid: u16) -> u64 {
    u64::from(qid) * 8 + 4
}

pub(super) fn word(h: &Harness, gpa: u64) -> u32 {
    u32::from_le_bytes(h.read_guest(gpa, 4).try_into().expect("four bytes"))
}

pub(super) fn set_word(h: &Harness, gpa: u64, value: u32) {
    h.mem()
        .write(gpa, &value.to_le_bytes())
        .expect("write word");
}

pub(super) fn config(h: &mut Harness, shadow: u64, eventidx: u64) -> Cqe {
    h.admin(Sqe {
        opcode: ADMIN_OPC_DBBUF_CONFIG,
        prp1: shadow,
        prp2: eventidx,
        ..Sqe::default()
    })
}

/// A controller with shadow doorbells and I/O queue pair 1, on a
/// backend that works on `parallelism` requests at once.
fn shadowed(parallelism: u32) -> (Harness, Arc<Manual>) {
    let manual = Arc::new(Manual {
        parallelism,
        ..Manual::bare(IO_QDEPTH, false)
    });
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    (h, manual)
}

/// Queue `count` reads on SQ 1 from `tail` the way a driver with
/// shadow doorbells does when the EventIdx asks for nothing: the
/// entries and its own copy of the tail, and no register write.
fn queue_quietly(h: &Harness, tail: &mut u16, count: u16) {
    for _ in 0..count {
        put_sqe(h, SQ1, *tail, Sqe::read(0, 1, DATA, 0), 0x100 + *tail);
        *tail = (*tail + 1) % IO_QDEPTH;
    }
    set_word(h, SHADOW + sq_slot(1), u32::from(*tail));
}

/// Finish each request in its own call to the sink, as the workers of
/// a pool do.
fn finish_each(manual: &Arc<Manual>, reqs: Vec<BlockRequest>) {
    for req in reqs {
        let me = Arc::clone(manual);
        std::thread::spawn(move || {
            let status = me.run(&req);
            me.sink().complete(&[(req.id(), status)]);
        })
        .join()
        .expect("completion thread");
    }
}

#[test]
fn identify_offers_doorbell_buffer_config() {
    let mut h = Harness::new();
    h.enable();
    let cqe = h.admin(Sqe {
        opcode: ADMIN_OPC_IDENTIFY,
        prp1: DATA,
        cdw10: u32::from(IDENTIFY_CNS_CONTROLLER),
        ..Sqe::default()
    });
    assert_eq!(cqe.status(), Status::SUCCESS);
    let oacs = h.read_guest(DATA + 256, 2);
    assert_eq!(u16::from_le_bytes([oacs[0], oacs[1]]), OACS_DBBUF);
}

#[test]
fn a_config_naming_no_two_guest_pages_is_refused() {
    let mut h = Harness::new();
    h.enable();
    let refused = Status::of(SC_INVALID_FIELD | SC_DNR);
    for (shadow, eventidx) in [
        (0, EVENTIDX),
        (SHADOW, 0),
        (SHADOW + 0x10, EVENTIDX),
        (SHADOW, EVENTIDX + 0x800),
        (SHADOW, SHADOW),
        (SHADOW, GUEST_RAM as u64),
    ] {
        assert_eq!(
            config(&mut h, shadow, eventidx).status(),
            refused,
            "{shadow:#x} {eventidx:#x}"
        );
    }
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
}

#[test]
fn an_idle_queue_asks_for_the_doorbell_at_its_tail() {
    let (h, manual) = shadowed(u32::MAX);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 1);
    h.sq_doorbell(1, tail);

    assert_eq!(manual.queued(), 1);
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 1);
}

#[test]
fn a_busy_backend_takes_quiet_commands_as_others_complete() {
    let (h, manual) = shadowed(1);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 1);
    h.sq_doorbell(1, tail);
    assert_eq!(manual.queued(), 1);
    // One in flight is all this backend works on, so it does not ask.
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 0);

    queue_quietly(&h, &mut tail, 2);
    assert_eq!(manual.queued(), 1, "no register write, nothing taken yet");

    manual.complete_all();
    assert_eq!(manual.queued(), 2, "the completion took both");
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 0, "still busy");

    manual.complete_all();
    assert_eq!(manual.queued(), 0);
    // Idle again: the next command must come with a register write.
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 3);
}

#[test]
fn a_doorbell_write_that_comes_late_does_not_take_the_tail_back() {
    let (h, manual) = shadowed(u32::MAX);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 3);
    h.sq_doorbell(1, 3);
    assert_eq!(manual.queued(), 3);

    // A write for tail 1 that was on its way when 3 was read.
    h.sq_doorbell(1, 1);
    manual.complete_all();
    assert_eq!(manual.queued(), 0, "nothing was read a second time");
    assert_eq!(manual.submitted_queues().len(), 3);
}

#[test]
fn a_completion_raises_as_it_does_without_the_buffers() {
    let (h, manual) = shadowed(u32::MAX);
    set_word(&h, EVENTIDX + cq_slot(1), 0xAA);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 3);
    h.sq_doorbell(1, tail);

    let before = h.msi_count();
    finish_each(&manual, manual.take());
    assert_eq!(h.msi_count(), before + 3, "one for each report");
    // With room in the queue the head is the driver's business: a
    // doorbell write for it would be an exit inside its handler.
    assert_eq!(word(&h, EVENTIDX + cq_slot(1)), 0xAA);
}

#[test]
fn the_shadow_head_makes_room_without_a_doorbell_write() {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    // A CQ of four entries takes three completions.
    h.create_io_queues_sized(1, IO_QDEPTH, 4, SQ1, CQ1);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 3);
    h.sq_doorbell(1, tail);
    manual.complete_all();
    h.wait_cqe(CQ1, 2, true);

    // The driver takes all three and says so only in its own copy.
    set_word(&h, SHADOW + cq_slot(1), 3);
    queue_quietly(&h, &mut tail, 2);
    h.sq_doorbell(1, tail);
    manual.complete_all();
    assert_eq!(h.wait_cqe(CQ1, 3, true).status(), Status::SUCCESS);
    assert_eq!(h.wait_cqe(CQ1, 0, false).status(), Status::SUCCESS);
}

#[test]
fn a_queue_freed_one_slot_at_a_time_gives_up_all_it_held() {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    // A CQ of two entries takes one completion.
    h.create_io_queues_sized(1, IO_QDEPTH, 2, SQ1, CQ1);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 3);
    h.sq_doorbell(1, tail);
    manual.complete_all();
    h.wait_cqe(CQ1, 0, true);
    assert_eq!(word(&h, EVENTIDX + cq_slot(1)), 0, "asked at the head");

    set_word(&h, SHADOW + cq_slot(1), 1);
    h.cq_doorbell(1, 1);
    assert_eq!(h.wait_cqe(CQ1, 1, true).status(), Status::SUCCESS);
    // One is still held, so the next head move must be told too.
    assert_eq!(word(&h, EVENTIDX + cq_slot(1)), 1);

    set_word(&h, SHADOW + cq_slot(1), 0);
    h.cq_doorbell(1, 0);
    assert_eq!(h.wait_cqe(CQ1, 0, false).status(), Status::SUCCESS);
}

#[test]
fn a_second_config_keeps_what_the_driver_queued_quietly() {
    let (mut h, manual) = shadowed(1);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 1);
    h.sq_doorbell(1, tail);
    queue_quietly(&h, &mut tail, 1);
    assert_eq!(manual.queued(), 1, "the second waits for the first");

    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    assert_eq!(word(&h, SHADOW + sq_slot(1)), 2);
    assert_eq!(manual.queued(), 2, "the config took the second");
    manual.complete_all();
    for slot in 0..2 {
        assert_eq!(h.wait_cqe(CQ1, slot, true).status(), Status::SUCCESS);
    }
}

const OTHER: u64 = 0x72000;

#[test]
fn a_config_that_keeps_the_shadow_page_does_not_write_it() {
    let (mut h, manual) = shadowed(u32::MAX);
    // Values no sample of the page takes for a pointer, so only a
    // write of the controller's own pointers would change them.
    set_word(&h, SHADOW + cq_slot(1), 7);
    set_word(&h, SHADOW + sq_slot(ADMIN_QUEUE_ID), 0xAAAA);

    assert_eq!(config(&mut h, SHADOW, OTHER).status(), Status::SUCCESS);
    assert_eq!(word(&h, SHADOW + cq_slot(1)), 7);
    assert_eq!(word(&h, SHADOW + sq_slot(ADMIN_QUEUE_ID)), 0xAAAA);
    assert_eq!(
        word(&h, OTHER + sq_slot(ADMIN_QUEUE_ID)),
        u32::from(h.admin_tail),
        "the new EventIdx page starts from the pointers held here"
    );

    let mut tail = 0;
    queue_quietly(&h, &mut tail, 1);
    h.sq_doorbell(1, tail);
    assert_eq!(manual.queued(), 1);
    assert_eq!(word(&h, OTHER + sq_slot(1)), 1);
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 0, "the old page is left");
}

#[test]
fn a_config_that_keeps_the_eventidx_page_does_not_start_it_over() {
    let (mut h, manual) = shadowed(u32::MAX);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 2);
    h.sq_doorbell(1, tail);
    assert_eq!(manual.queued(), 2);
    set_word(&h, EVENTIDX + cq_slot(1), 0xAA);

    assert_eq!(config(&mut h, OTHER, EVENTIDX).status(), Status::SUCCESS);
    assert_eq!(word(&h, OTHER + sq_slot(1)), 2, "the new shadow page");
    assert_eq!(word(&h, EVENTIDX + cq_slot(1)), 0xAA);
}

const OTHER_EVENTIDX: u64 = 0x73000;

/// A controller with I/O queue pair 1 whose driver names its first
/// pages after it made the queues, and has yet to see that config
/// complete.
fn named_with_queues(sq_depth: u16, cq_depth: u16) -> (Harness, Arc<Manual>) {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    h.create_io_queues_sized(1, sq_depth, cq_depth, SQ1, CQ1);
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    (h, manual)
}

/// Queue a read at `tail` and write the doorbell register, with the
/// shadow entry left alone, as a driver does before it has taken its
/// pages up.
fn ring(h: &Harness, tail: &mut u16, depth: u16) {
    put_sqe(h, SQ1, *tail, Sqe::read(0, 1, DATA, 0), 0x100 + *tail);
    *tail = (*tail + 1) % depth;
    h.sq_doorbell(1, *tail);
}

#[test]
fn a_driver_that_has_not_taken_its_pages_up_is_followed_by_register() {
    let (h, manual) = named_with_queues(IO_QDEPTH, IO_QDEPTH);
    let mut tail = 0;
    for _ in 0..2 {
        ring(&h, &mut tail, IO_QDEPTH);
        assert_eq!(manual.queued(), usize::from(tail));
        // The entry follows, so nothing read there is behind the tail.
        assert_eq!(word(&h, SHADOW + sq_slot(1)), u32::from(tail));
        assert_eq!(word(&h, EVENTIDX + sq_slot(1)), u32::from(tail));
    }

    // The driver takes the pages up.
    queue_quietly(&h, &mut tail, 1);
    h.sq_doorbell(1, tail);
    assert_eq!(manual.queued(), 3);

    // From here a register write only says to look.
    h.sq_doorbell(1, 1);
    manual.complete_all();
    assert_eq!(manual.queued(), 0, "nothing was read a second time");
    assert_eq!(manual.submitted_queues().len(), 3);
}

/// The first entry a driver writes can be the value the queue started
/// from, once the ring has wrapped. No register write comes with it
/// here: a completion finds it.
#[test]
fn a_tail_that_wraps_to_where_it_started_is_seen() {
    let (h, manual) = named_with_queues(4, IO_QDEPTH);
    let mut tail = 0;
    for _ in 0..2 {
        ring(&h, &mut tail, 4);
    }
    manual.complete_all();
    ring(&h, &mut tail, 4);
    assert_eq!((tail, manual.queued()), (3, 1));

    put_sqe(&h, SQ1, 3, Sqe::read(0, 1, DATA, 0), 0x200);
    set_word(&h, SHADOW + sq_slot(1), 0);
    manual.complete_all();
    assert_eq!(manual.submitted_queues().len(), 4);
}

#[test]
fn a_head_that_comes_by_register_makes_room() {
    let (h, manual) = named_with_queues(IO_QDEPTH, 2);
    let mut tail = 0;
    for _ in 0..2 {
        ring(&h, &mut tail, IO_QDEPTH);
    }
    manual.complete_all();
    h.wait_cqe(CQ1, 0, true);

    h.cq_doorbell(1, 1);
    assert_eq!(h.wait_cqe(CQ1, 1, true).status(), Status::SUCCESS);
    assert_eq!(word(&h, SHADOW + cq_slot(1)), 1);
    assert_eq!(word(&h, EVENTIDX + cq_slot(1)), 1);
}

/// A destination takes no command a second time, and goes on taking
/// the pointers of a driver that has yet to write its entries.
#[test]
fn pointers_taken_by_register_cross_a_migration() {
    let (src, manual) = named_with_queues(IO_QDEPTH, IO_QDEPTH);
    let mut tail = 0;
    for _ in 0..2 {
        ring(&src, &mut tail, IO_QDEPTH);
    }
    manual.complete_all();
    src.cq_doorbell(1, 2);
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("an enabled controller has state");

    let there = Manual::new(IO_QDEPTH);
    let dst = Harness::manual(&there);
    for page in [SHADOW, SQ1, CQ1] {
        dst.mem()
            .write(page, &src.read_guest(page, 4096))
            .expect("guest memory");
    }
    dst.ctrl.restore_migrate_state(&state).expect("restore");
    dst.ctrl.resume();
    assert!(there.submitted_queues().is_empty());
    assert!(
        !dst.wait_cqe(CQ1, 2, false).phase,
        "nothing was taken from the queue and completed here"
    );

    ring(&dst, &mut tail, IO_QDEPTH);
    assert_eq!(there.queued(), 1, "the tail still comes by register");
    there.complete_all();
    assert_eq!(dst.wait_cqe(CQ1, 2, true).status(), Status::SUCCESS);
    dst.cq_doorbell(1, 3);
    assert_eq!(
        word(&dst, SHADOW + cq_slot(1)),
        3,
        "the head still comes by register"
    );
}

/// A driver that kept its pointers in the pages named before keeps
/// them in the new ones, and its register writes still only say to
/// look.
#[test]
fn a_late_doorbell_write_after_other_pages_does_not_take_the_tail_back() {
    let (mut h, manual) = shadowed(u32::MAX);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 3);
    h.sq_doorbell(1, tail);
    manual.complete_all();
    assert_eq!(
        config(&mut h, OTHER, OTHER_EVENTIDX).status(),
        Status::SUCCESS
    );

    h.sq_doorbell(1, 1);
    assert_eq!(manual.queued(), 0, "nothing was read a second time");
    assert_eq!(manual.submitted_queues().len(), 3);
}

/// A CQ of two entries with one completion written, one held, and the
/// driver's head already past the written one in its own copy only.
fn held_behind_a_moved_head() -> (Harness, Arc<Manual>) {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    h.create_io_queues_sized(1, IO_QDEPTH, 2, SQ1, CQ1);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 2);
    h.sq_doorbell(1, tail);
    manual.complete_all();
    h.wait_cqe(CQ1, 0, true);
    set_word(&h, SHADOW + cq_slot(1), 1);
    (h, manual)
}

#[test]
fn a_second_config_writes_what_the_moved_head_made_room_for() {
    let (mut h, _manual) = held_behind_a_moved_head();
    let before = h.msi_count();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    assert_eq!(h.wait_cqe(CQ1, 1, true).status(), Status::SUCCESS);
    assert_eq!(h.msi_count(), before + 2, "one for each queue");

    // The doorbell write the driver had on its way finds nothing new.
    h.cq_doorbell(1, 1);
    assert_eq!(h.msi_count(), before + 2);
}

#[test]
fn a_config_with_other_pages_writes_what_the_moved_head_made_room_for() {
    let (mut h, _manual) = held_behind_a_moved_head();
    assert_eq!(config(&mut h, EVENTIDX, SHADOW).status(), Status::SUCCESS);
    assert_eq!(h.wait_cqe(CQ1, 1, true).status(), Status::SUCCESS);
    assert_eq!(
        word(&h, EVENTIDX + cq_slot(1)),
        1,
        "the head, in the new page"
    );
}

#[test]
fn held_completions_cross_a_migration_with_the_head_already_moved() {
    let (src, _manual) = held_behind_a_moved_head();
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("an enabled controller has state");

    let dst = Harness::manual(&Manual::new(IO_QDEPTH));
    dst.mem()
        .write(SHADOW, &src.read_guest(SHADOW, 4096))
        .expect("the shadow page");
    dst.ctrl.restore_migrate_state(&state).expect("restore");
    dst.ctrl.resume();
    assert_eq!(dst.wait_cqe(CQ1, 1, true).status(), Status::SUCCESS);
}

#[test]
fn a_full_queue_gives_up_what_it_held_when_the_shadow_head_moves() {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    // A CQ of four entries takes three completions.
    h.create_io_queues_sized(1, IO_QDEPTH, 4, SQ1, CQ1);
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 5);
    h.sq_doorbell(1, tail);
    manual.complete_all();
    assert!(!h.wait_cqe(CQ1, 3, false).phase, "the fourth slot is free");

    let before = h.msi_count();
    set_word(&h, SHADOW + cq_slot(1), 3);
    h.cq_doorbell(1, 3);
    assert_eq!(h.wait_cqe(CQ1, 3, true).status(), Status::SUCCESS);
    // The ring wrapped, so the fifth completion has the other phase.
    assert_eq!(h.wait_cqe(CQ1, 0, false).status(), Status::SUCCESS);
    assert_eq!(h.msi_count(), before + 1);
}

#[test]
fn a_queue_made_after_the_config_starts_from_zero() {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    // What a queue deleted earlier left in the slots.
    set_word(&h, SHADOW + sq_slot(1), 5);
    set_word(&h, SHADOW + cq_slot(1), 7);
    set_word(&h, EVENTIDX + sq_slot(1), 9);

    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    assert_eq!(word(&h, SHADOW + sq_slot(1)), 0);
    assert_eq!(word(&h, SHADOW + cq_slot(1)), 0);
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 0);
    assert_eq!(manual.queued(), 0);
}

#[test]
fn queues_that_exist_at_the_config_keep_their_place() {
    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    let mut tail = 0;
    for cid in 0..2 {
        submit_on(&h, 1, SQ1, &mut tail, Sqe::read(0, 1, DATA, 0), cid);
    }
    manual.complete_all();
    h.cq_doorbell(1, 1);

    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    assert_eq!(word(&h, SHADOW + sq_slot(1)), 2);
    assert_eq!(word(&h, SHADOW + cq_slot(1)), 1);
    assert_eq!(manual.queued(), 0, "the stale slots admitted nothing");
}

#[test]
fn the_admin_queue_is_asked_for_every_doorbell() {
    let (mut h, _manual) = shadowed(u32::MAX);
    let tail = u32::from(h.admin_tail);
    assert_eq!(word(&h, EVENTIDX + sq_slot(ADMIN_QUEUE_ID)), tail);

    let cqe = h.admin(Sqe {
        opcode: ADMIN_OPC_IDENTIFY,
        prp1: DATA,
        cdw10: u32::from(IDENTIFY_CNS_CONTROLLER),
        ..Sqe::default()
    });
    assert_eq!(cqe.status(), Status::SUCCESS);
    assert_eq!(word(&h, EVENTIDX + sq_slot(ADMIN_QUEUE_ID)), tail + 1);
    assert_eq!(
        word(&h, EVENTIDX + cq_slot(ADMIN_QUEUE_ID)),
        h.admin_cq_head as u32
    );
}

#[test]
fn a_reset_forgets_the_buffers() {
    let (mut h, manual) = shadowed(u32::MAX);
    h.reg_write32(REG_CC, 0);
    h.enable();
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    set_word(&h, EVENTIDX + sq_slot(1), 0xAA);

    // Its own copy of the tail means nothing now.
    let mut tail = 0;
    queue_quietly(&h, &mut tail, 2);
    manual.complete_all();
    assert_eq!(manual.queued(), 0);

    h.sq_doorbell(1, 1);
    assert_eq!(manual.queued(), 1, "the register is the tail again");
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 0xAA);
}

/// The real pool: the driver writes the register once, while a worker
/// is free. What it queues after that, with every worker busy, comes
/// with no register write, and each worker finds it as it reports.
#[test]
fn the_worker_pool_drains_a_queue_it_was_told_of_once() {
    let (mut h, backend) = Harness::held();
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);

    let hold = backend.hold_scope();
    let mut tail = 0;
    queue_quietly(&h, &mut tail, crate::nvme::NUM_WORKERS as u16);
    h.sq_doorbell(1, tail);
    backend.wait_in_flight(crate::nvme::NUM_WORKERS);
    assert_eq!(word(&h, EVENTIDX + sq_slot(1)), 0, "no worker is free");

    queue_quietly(&h, &mut tail, 32);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(backend.started(), crate::nvme::NUM_WORKERS);

    drop(hold);
    for slot in 0..40 {
        assert_eq!(h.wait_cqe(CQ1, slot, true).status(), Status::SUCCESS);
    }
}

/// A completion that finds commands in two queues takes eight from one
/// and then eight from the other, and comes back for what is left.
#[test]
fn a_completion_takes_eight_from_a_queue_before_the_next() {
    let manual = Arc::new(Manual {
        parallelism: 1,
        ..Manual::bare(IO_QDEPTH, false)
    });
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    h.create_io_queues(2, IO_QDEPTH, SQ2, CQ2);

    let mut tail = 0;
    queue_quietly(&h, &mut tail, 1);
    h.sq_doorbell(1, tail);
    queue_quietly(&h, &mut tail, 20);
    for slot in 0..20 {
        put_sqe(&h, SQ2, slot, Sqe::read(0, 1, DATA, 0), 0x200 + slot);
    }
    set_word(&h, SHADOW + sq_slot(2), 20);
    assert_eq!(manual.queued(), 1, "the backend is busy");

    manual.complete_all();
    let turns = [(1, 8), (2, 8), (1, 8), (2, 8), (1, 4), (2, 4)];
    let want: Vec<u16> = turns
        .into_iter()
        .flat_map(|(qid, count)| std::iter::repeat_n(qid, count))
        .collect();
    assert_eq!(manual.submitted_queues()[1..], want);
}

#[test]
fn the_buffers_cross_a_migration() {
    let mut src = Harness::new();
    src.enable();
    assert_eq!(config(&mut src, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    src.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("an enabled controller has state");

    let dst = Harness::new();
    dst.ctrl.restore_migrate_state(&state).expect("restore");
    // What the driver queued without a doorbell write just before the
    // pause arrives with the guest's memory.
    let mut tail = 0;
    queue_quietly(&dst, &mut tail, 2);
    dst.ctrl.resume();
    for slot in 0..2 {
        assert_eq!(dst.wait_cqe(CQ1, slot, true).status(), Status::SUCCESS);
    }
}

#[test]
fn a_payload_with_bad_buffer_pages_is_refused() {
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
    assert_eq!(
        good.doorbell_buffers,
        Some(NvmeMigrateDoorbellBuffers {
            shadow: SHADOW,
            eventidx: EVENTIDX,
            // The harness still rings both admin registers.
            sq_by_register: 1,
            cq_by_register: 1,
        })
    );

    for (shadow, eventidx) in [
        (SHADOW + 8, EVENTIDX),
        (SHADOW, 0),
        (SHADOW, SHADOW),
        (SHADOW, GUEST_RAM as u64),
    ] {
        let mut bad = good.clone();
        bad.doorbell_buffers = Some(NvmeMigrateDoorbellBuffers {
            shadow,
            eventidx,
            ..good.doorbell_buffers.expect("configured pages")
        });
        let dst = Harness::new();
        assert!(
            dst.ctrl
                .restore_migrate_state(&DeviceMigrateState::Nvme(bad))
                .is_err(),
            "{shadow:#x} {eventidx:#x}"
        );
    }
}

#[test]
fn a_payload_with_buffers_and_no_admin_queue_is_refused() {
    use vmm_devices::lifecycle::NvmeMigrateDoorbellBuffers;
    use vmm_devices::DeviceMigrateState;

    let src = Harness::new();
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("a disabled controller has state too");
    let DeviceMigrateState::Nvme(mut payload) = state else {
        panic!("an NVMe payload");
    };
    assert!(payload.admin_sq.is_none());
    let dst = Harness::new();
    dst.ctrl
        .restore_migrate_state(&DeviceMigrateState::Nvme(payload.clone()))
        .expect("a disabled controller restores");

    payload.doorbell_buffers = Some(NvmeMigrateDoorbellBuffers {
        shadow: SHADOW,
        eventidx: EVENTIDX,
        sq_by_register: 0,
        cq_by_register: 0,
    });
    let error = Harness::new()
        .ctrl
        .restore_migrate_state(&DeviceMigrateState::Nvme(payload))
        .expect_err("buffers with no admin queue");
    assert!(error.to_string().contains("no admin SQ"), "{error}");
}

#[test]
fn enabling_the_controller_leaves_no_buffers_behind() {
    use super::super::dbbuf::DoorbellBuffers;

    let manual = Manual::new(IO_QDEPTH);
    let mut h = Harness::manual(&manual);
    h.ctrl.state.lock().expect("state lock").dbbuf = Some(
        DoorbellBuffers::new(Arc::clone(&h.physmap), SHADOW, EVENTIDX),
    );

    h.enable();
    assert!(h.ctrl.state.lock().expect("state lock").dbbuf.is_none());
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, Sqe::read(0, 1, DATA, 0), 1);
    assert_eq!(manual.queued(), 1, "the register is the tail");
}
