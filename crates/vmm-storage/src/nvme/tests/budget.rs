// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The budget of commands one hold of the state lock takes from the
//! submission queues, and the thread that takes the rest.

use super::super::io::ADMIT_BUDGET;
use super::dbbuf::{
    config, cq_slot, set_word, sq_slot, word, DATA, EVENTIDX, SHADOW,
};
use super::*;

const DEPTH: u16 = 4096;
const BIG_SQ: u64 = 0x10_0000;
const BIG_CQ: u64 = 0x20_0000;

/// Shadow doorbells and a 4096-entry queue pair 1 whose every entry is
/// a command the controller ends itself: there is no namespace 7.
fn deep_queue() -> (Harness, Arc<Manual>) {
    let manual = Manual::new(DEPTH);
    let mut h = Harness::manual(&manual);
    h.enable();
    assert_eq!(config(&mut h, SHADOW, EVENTIDX).status(), Status::SUCCESS);
    h.create_io_queues(1, DEPTH, BIG_SQ, BIG_CQ);
    let sqe = Sqe {
        opcode: NVM_OPC_READ,
        nsid: 7,
        ..Sqe::default()
    };
    for slot in 0..DEPTH {
        put_sqe(&h, BIG_SQ, slot, sqe, slot);
    }
    (h, manual)
}

/// Commands taken from the SQs, ever.
fn taken(h: &Harness) -> u64 {
    h.ctrl.state.lock().expect("state lock").serial
}

fn most_taken(h: &Harness) -> usize {
    h.ctrl.counts.most_taken.load(Ordering::Relaxed)
}

fn wait_taken(h: &Harness, want: u64) {
    let start = Instant::now();
    while taken(h) != want {
        assert!(
            start.elapsed() < WAIT,
            "{} of {want} commands taken in {WAIT:?}",
            taken(h)
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// One aligned store, as a driver makes it.
fn store(physmap: &PhysMap, gpa: u64, value: u32) {
    physmap
        .lookup(gpa, 4)
        .expect("guest RAM")
        .write(&value.to_le())
        .expect("store");
}

#[test]
fn a_doorbell_write_stops_at_the_budget_and_the_rest_is_still_taken() {
    let (h, _manual) = deep_queue();
    set_word(&h, SHADOW + sq_slot(1), 4000);
    h.sq_doorbell(1, 1);

    wait_taken(&h, 4000);
    assert_eq!(most_taken(&h), ADMIT_BUDGET);
    assert_eq!(
        h.wait_cqe(BIG_CQ, 3999, true).status(),
        Status::of(SC_INVALID_NS | SC_DNR)
    );
    // The last pass found the queue empty and asked for the doorbell.
    let start = Instant::now();
    while word(&h, EVENTIDX + sq_slot(1)) != 4000 {
        assert!(start.elapsed() < WAIT, "the queue was not armed");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_completion_report_stops_at_the_budget_and_the_rest_is_still_taken() {
    let (h, manual) = deep_queue();
    put_sqe(&h, BIG_SQ, 0, Sqe::read(0, 1, DATA, 0), 0);
    set_word(&h, SHADOW + sq_slot(1), 1);
    h.sq_doorbell(1, 1);
    assert_eq!(manual.queued(), 1);

    set_word(&h, SHADOW + sq_slot(1), 4000);
    manual.complete_all();

    wait_taken(&h, 4000);
    assert_eq!(most_taken(&h), ADMIT_BUDGET);
    assert_eq!(h.wait_cqe(BIG_CQ, 0, true).status(), Status::SUCCESS);
    h.wait_cqe(BIG_CQ, 3999, true);
}

/// Whether a driver that moved a pointer from `old` to `new` writes
/// the doorbell: nvme_dbbuf_need_event in the Linux driver.
fn need_event(event_idx: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event_idx).wrapping_sub(1) < new.wrapping_sub(old)
}

/// Store a pointer in the shadow page and write its doorbell if the
/// EventIdx asks for it, as nvme_dbbuf_update_and_check_event does.
fn update(ctrl: &NvmeController, slot: u64, old: u16, new: u16) {
    store(&ctrl.physmap, SHADOW + slot, u32::from(new));
    std::sync::atomic::fence(Ordering::SeqCst);
    let mut event_idx = [0u8; 4];
    MemCtx::new(Arc::clone(&ctrl.physmap))
        .read(EVENTIDX + slot, &mut event_idx)
        .expect("EventIdx");
    if need_event(u32::from_le_bytes(event_idx) as u16, new, old) {
        let wo = WriteOp::from_buf(&u32::from(new).to_le_bytes());
        let offset = REG_DOORBELL_BASE + slot as usize;
        ctrl.bar_rw(BarN::BAR0, offset, RWOp::Write(&wo));
    }
}

/// A driver that reaps completions and keeps its tail 2000 entries
/// past the SQ head the last completion named, so the queue is never
/// empty for long. `tail` is where it starts.
fn feed(
    h: &Harness,
    mut tail: u16,
    stop: &Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    const LEAD: u16 = 2000;
    let stop = Arc::clone(stop);
    let ctrl = Arc::clone(&h.ctrl);
    std::thread::spawn(move || {
        let mem = MemCtx::new(Arc::clone(&ctrl.physmap));
        let (mut cq_head, mut phase) = (0u16, true);
        while !stop.load(Ordering::Relaxed) {
            let at = BIG_CQ + u64::from(cq_head) * CQE_SIZE as u64;
            let mut status = [0u8; 1];
            mem.read(at + CQE_STATUS as u64, &mut status).expect("CQE");
            if (status[0] & 1 != 0) != phase {
                std::hint::spin_loop();
                continue;
            }
            // The controller stores the phase last, so the entry is
            // whole once it shows.
            std::sync::atomic::fence(Ordering::Acquire);
            let mut raw = [0u8; CQE_SIZE];
            mem.read(at, &mut raw).expect("CQE");
            let cqe = Cqe::decode(&raw);
            let old_head = cq_head;
            cq_head += 1;
            if cq_head == DEPTH {
                cq_head = 0;
                phase = !phase;
            }
            update(&ctrl, cq_slot(1), old_head, cq_head);
            let old_tail = tail;
            tail = (cqe.sq_head + LEAD) % DEPTH;
            if tail != old_tail {
                update(&ctrl, sq_slot(1), old_tail, tail);
            }
        }
    })
}

#[test]
fn pause_gets_the_lock_while_a_driver_keeps_feeding() {
    let (h, _manual) = deep_queue();
    set_word(&h, SHADOW + sq_slot(1), 2000);
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = feed(&h, 2000, &stop);

    let ctrl = Arc::clone(&h.ctrl);
    let ringer = std::thread::spawn(move || {
        let wo = WriteOp::from_buf(&1u32.to_le_bytes());
        ctrl.bar_rw(BarN::BAR0, REG_DOORBELL_BASE + 8, RWOp::Write(&wo));
    });
    join_within(ringer, WAIT);

    // Long enough for many passes of the admitter thread.
    std::thread::sleep(Duration::from_millis(100));
    let ctrl = Arc::clone(&h.ctrl);
    join_within(std::thread::spawn(move || ctrl.pause()), WAIT);
    assert!(!feeder.is_finished());
    let at_pause = taken(&h);
    assert!(at_pause > ADMIT_BUDGET as u64, "the admitter took nothing");
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(taken(&h), at_pause, "taken while paused");

    h.ctrl.resume();
    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, Ordering::Relaxed);
    feeder.join().expect("feeder");

    // What the driver queued last is taken with no doorbell write.
    let tail = word(&h, SHADOW + sq_slot(1)) as u16;
    let start = Instant::now();
    loop {
        let st = h.ctrl.state.lock().expect("state lock");
        let sq = st.io_sqs[0].as_ref().expect("SQ 1");
        if (sq.head, sq.tail) == (tail, tail) {
            break;
        }
        drop(st);
        assert!(start.elapsed() < WAIT, "commands left in the queue");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(taken(&h) > at_pause);
    assert_eq!(most_taken(&h), ADMIT_BUDGET);
}

/// Ring SQ 1 from another thread with the admitter thread held parked,
/// and return once that write has taken its budget and let the state
/// lock go. The write itself returns when `parked` is dropped.
fn ring_with_the_rest_owed<'a>(
    h: &'a Harness,
) -> (
    std::sync::MutexGuard<'a, super::super::admitter::Parked>,
    std::thread::JoinHandle<()>,
) {
    let parked = h.ctrl.admitter.lock();
    let before = taken(h);
    let ctrl = Arc::clone(&h.ctrl);
    let ringer = std::thread::spawn(move || {
        let wo = WriteOp::from_buf(&1u32.to_le_bytes());
        ctrl.bar_rw(BarN::BAR0, REG_DOORBELL_BASE + 8, RWOp::Write(&wo));
    });
    wait_taken(h, before + ADMIT_BUDGET as u64);
    (parked, ringer)
}

#[test]
fn a_pause_keeps_what_is_owed_until_the_resume() {
    let (h, _manual) = deep_queue();
    set_word(&h, SHADOW + sq_slot(1), 4000);
    let (parked, ringer) = ring_with_the_rest_owed(&h);

    h.ctrl.pause();
    drop(parked);
    join_within(ringer, WAIT);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(taken(&h), ADMIT_BUDGET as u64, "taken while paused");

    h.ctrl.resume();
    wait_taken(&h, 4000);
    assert_eq!(most_taken(&h), ADMIT_BUDGET);
}

#[test]
fn a_reset_drops_what_is_owed() {
    let (mut h, manual) = deep_queue();
    set_word(&h, SHADOW + sq_slot(1), 4000);
    let (parked, ringer) = ring_with_the_rest_owed(&h);

    h.reg_write32(REG_CC, 0);
    drop(parked);
    join_within(ringer, WAIT);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(taken(&h), ADMIT_BUDGET as u64, "taken after the reset");
    assert_eq!(h.csts() & (CSTS_RDY | CSTS_CFS), 0);

    // The controller comes back up and takes commands as before.
    h.enable();
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, Sqe::read(0, 1, DATA, 0), 1);
    assert_eq!(manual.queued(), 1);
}
