// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests for the in-flight budget.
//!
//! A pause waits for every request the device took, and the guest
//! picks how much it posts. The budget is what keeps that wait short,
//! and the kick is what keeps a ring it left work in from stalling.

use std::sync::atomic::{AtomicBool, AtomicU64};

use super::*;
use crate::pci::notify::BackendKick;

pub(super) const LIMIT: u64 = 1 << 20;
pub(super) const REQ: usize = 256 * 1024;
const RING: u16 = 64;
const BASE: u64 = 0x10_0000;
const DESC: u64 = BASE;
const AVAIL: u64 = BASE + 0x1000;
const USED: u64 = BASE + 0x2000;
const HDRS: u64 = BASE + 0x3000;
const STATUS: u64 = BASE + 0x4000;
const DATA: u64 = BASE + 0x1_0000;
const MEM: usize = 0x80_0000;
/// The real policy cut to tenths: a 500 ms wait gives 300 ms.
const GRACE: PauseGrace = PauseGrace::new(
    Duration::from_millis(200),
    Duration::from_millis(100),
    Duration::from_millis(300),
);

/// A device behind a stand-in transport. The queue lock plays the
/// transport lock, and the kick path takes it as the real one does.
pub(super) struct Rig {
    physmap: Arc<PhysMap>,
    queues: Mutex<Vec<VirtQueue>>,
    pub(super) block: VirtioBlock,
    /// Cleared when the test resets the device: the transport refuses
    /// a kick on a ring the driver gave up.
    live: AtomicBool,
    /// Holds every request at the disk while set.
    hold: Arc<AtomicBool>,
    /// Bounce chunks that have reached the disk.
    chunks: Arc<AtomicUsize>,
    /// Milliseconds each chunk takes at the disk.
    slow_ms: Arc<AtomicU64>,
}

impl Rig {
    /// One queue holding a read of each length in `lens`, all posted.
    pub(super) fn new(lens: &[usize]) -> Arc<Self> {
        Self::build(bits::VIRTIO_BLK_T_IN, lens)
    }

    /// One queue holding a request of type `rtype` for each length in
    /// `lens`.
    pub(super) fn build(rtype: u32, lens: &[usize]) -> Arc<Self> {
        let physmap =
            Arc::new(PhysMap::new_anon(BASE, MEM).expect("guest memory"));
        let file = tempfile::tempfile().expect("create tempfile");
        file.set_len(lens.iter().sum::<usize>() as u64)
            .expect("size the backing file");
        let block = VirtioBlock::with_budget(
            file,
            &VirtioBlockOpts::default(),
            Arc::clone(&physmap),
            1,
            LIMIT,
            GRACE,
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .expect("create VirtioBlock");

        let mut queue = VirtQueue::new(RING);
        queue.set_addr_modern(DESC, AVAIL, USED);

        let mut data = DATA;
        let mut sector = 0u64;
        for (i, &len) in lens.iter().enumerate() {
            let hdr = HDRS + i as u64 * 16;
            physmap
                .lookup(hdr, BLK_REQ_HEADER_SIZE)
                .expect("mapped header")
                .write(&VirtioBlkReqHdr {
                    rtype,
                    _reserved: 0,
                    sector,
                })
                .expect("write header");
            let first = 3 * i as u16;
            let descs = [
                VirtqDesc {
                    addr: hdr,
                    len: BLK_REQ_HEADER_SIZE as u32,
                    flags: bits::VRING_DESC_F_NEXT,
                    next: first + 1,
                },
                VirtqDesc {
                    addr: data,
                    len: len as u32,
                    flags: if rtype == bits::VIRTIO_BLK_T_IN {
                        bits::VRING_DESC_F_NEXT | bits::VRING_DESC_F_WRITE
                    } else {
                        bits::VRING_DESC_F_NEXT
                    },
                    next: first + 2,
                },
                VirtqDesc {
                    addr: STATUS + i as u64,
                    len: 1,
                    flags: bits::VRING_DESC_F_WRITE,
                    next: 0,
                },
            ];
            for (j, desc) in descs.iter().enumerate() {
                physmap
                    .lookup(DESC + u64::from(first + j as u16) * 16, 16)
                    .expect("mapped descriptor")
                    .write(desc)
                    .expect("write descriptor");
            }
            poke(&physmap, AVAIL + 4 + 2 * i as u64, &first.to_le_bytes());
            data += len as u64;
            sector += (len / 512) as u64;
        }
        poke(&physmap, AVAIL + 2, &(lens.len() as u16).to_le_bytes());

        let hold = Arc::new(AtomicBool::new(false));
        let chunks = Arc::new(AtomicUsize::new(0));
        let slow_ms = Arc::new(AtomicU64::new(0));
        let (held, seen, slow) =
            (Arc::clone(&hold), Arc::clone(&chunks), Arc::clone(&slow_ms));
        *block.ctx.parks.each_backend.lock().expect("park lock") =
            Some(Arc::new(move || {
                seen.fetch_add(1, Ordering::AcqRel);
                while held.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                thread::sleep(Duration::from_millis(
                    slow.load(Ordering::Acquire),
                ));
            }));

        let rig = Arc::new(Rig {
            physmap,
            queues: Mutex::new(vec![queue]),
            block,
            live: AtomicBool::new(true),
            hold,
            chunks,
            slow_ms,
        });
        let weak = Arc::downgrade(&rig);
        rig.block.install_kick(BackendKick::new(move |queue_idx| {
            if let Some(rig) = weak.upgrade() {
                rig.kick(queue_idx);
            }
        }));
        rig
    }

    /// What a guest write to the notify register does.
    pub(super) fn kick(&self, queue_idx: u16) {
        let mut queues = self.queues.lock().expect("queue lock");
        if self.live.load(Ordering::Acquire) {
            self.block
                .notify_queue(queue_idx, &mut queues, &self.physmap);
        }
    }

    pub(super) fn used(&self) -> u16 {
        self.queues.lock().expect("queue lock")[0]
            .read_used_ring_idx(&self.physmap)
    }

    fn taken(&self) -> u16 {
        self.queues.lock().expect("queue lock")[0].last_avail_idx()
    }

    pub(super) fn in_flight(&self) -> (u64, usize) {
        self.block.ctx.budget.in_flight()
    }

    pub(super) fn hold(&self, on: bool) {
        self.hold.store(on, Ordering::Release);
    }

    pub(super) fn chunks(&self) -> usize {
        self.chunks.load(Ordering::Acquire)
    }

    pub(super) fn slow(&self, ms: u64) {
        self.slow_ms.store(ms, Ordering::Release);
    }
}

#[test]
fn the_budget_refuses_past_its_limit_but_never_a_lone_request() {
    let budget = Budget::new(LIMIT);

    let big = budget.charge(0, 2 * LIMIT).expect("a lone request runs");
    assert!(
        budget.charge(0, 512).is_none(),
        "work joined a lone request"
    );
    drop(big);

    let charges: Vec<_> = (0..4)
        .map(|_| budget.charge(0, LIMIT / 4).expect("fits the budget"))
        .collect();
    assert!(budget.charge(0, 512).is_none(), "a full budget took more");
    assert!(
        budget.charge(0, 2 * LIMIT).is_none(),
        "a large request ran beside others"
    );
    assert_eq!(budget.in_flight(), (LIMIT, 4));
    drop(charges);
    assert_eq!(budget.in_flight(), (0, 0));
}

#[test]
fn a_starved_queue_is_due_once_half_the_budget_is_free() {
    let budget = Budget::new(LIMIT);
    let mut charges: Vec<_> = (0..4)
        .map(|_| budget.charge(0, LIMIT / 4).expect("fits the budget"))
        .collect();
    assert!(budget.charge(2, LIMIT / 4).is_none());

    charges.pop();
    assert!(budget.take_kicks().is_empty(), "kicked with a quarter free");
    charges.pop();
    assert_eq!(budget.take_kicks(), [2], "half free, and no kick due");
    assert!(budget.take_kicks().is_empty(), "one release kicked twice");

    // With nothing in flight no later release would come, so the last
    // one releases the queue whatever is free.
    let budget = Budget::new(LIMIT);
    let lone = budget.charge(0, 2 * LIMIT).expect("a lone request runs");
    assert!(budget.charge(1, 512).is_none());
    drop(lone);
    assert_eq!(budget.take_kicks(), [1]);
}

#[test]
fn range_commands_charge_the_maximum_work_the_payload_can_name() {
    for opcode in [bits::VIRTIO_BLK_T_DISCARD, bits::VIRTIO_BLK_T_WRITE_ZEROES]
    {
        let budget = Budget::new(budget::INFLIGHT_BYTES);
        let segment = budget::cost(opcode, discard::SEG_SIZE);
        assert_eq!(segment, 8 << 20);
        let full =
            budget::cost(opcode, discard::SEG_SIZE * discard::MAX_SEG as usize);
        assert_eq!(full, budget::INFLIGHT_BYTES);
        let ticket = budget.charge(0, full).unwrap();
        assert!(budget.charge(1, segment).is_none());
        drop(ticket);
        assert_eq!(budget.take_kicks(), [1]);
        assert!(budget.charge(1, segment).is_some());
    }
}

/// A FLUSH names no data bytes. Without a floor on the
/// cost and a cap on the count, a guest could queue any number of them.
#[test]
fn work_with_no_data_bytes_is_still_bounded() {
    assert_eq!(budget::cost(bits::VIRTIO_BLK_T_FLUSH, 0), 0);
    let budget = Budget::new(budget::INFLIGHT_BYTES);
    let charges: Vec<_> = (0..budget::MAX_REQUESTS)
        .map(|_| {
            budget
                .charge(0, budget::cost(bits::VIRTIO_BLK_T_FLUSH, 0))
                .expect("under the cap")
        })
        .collect();
    assert_eq!(
        budget.in_flight(),
        (
            budget::MAX_REQUESTS as u64 * budget::MIN_COST,
            budget::MAX_REQUESTS
        )
    );
    assert!(budget.charge(0, 0).is_none(), "took past the request cap");
    assert!(
        budget.charge(0, 4096).is_none(),
        "took past the request cap"
    );
    drop(charges);
    assert_eq!(budget.in_flight(), (0, 0));
    assert_eq!(budget.take_kicks(), [0]);
}

/// A head larger than the budget runs only alone. Kicking its queue
/// while anything is in flight drains the ring only to give it back.
#[test]
fn a_head_past_the_budget_is_kicked_only_when_it_can_run() {
    let budget = Budget::new(LIMIT);
    let mut charges: Vec<_> = (0..4)
        .map(|_| budget.charge(0, LIMIT / 8).expect("fits the budget"))
        .collect();
    assert!(budget.charge(1, 2 * LIMIT).is_none());

    while charges.len() > 1 {
        charges.pop();
        assert!(
            budget.take_kicks().is_empty(),
            "kicked a head that cannot run yet"
        );
    }
    charges.pop();
    assert_eq!(budget.take_kicks(), [1]);
}

/// The queue kicked first gets the freed budget first, so the first
/// place takes turns.
#[test]
fn starved_queues_are_kicked_in_turn() {
    let budget = Budget::new(LIMIT);
    let mut firsts = Vec::new();
    for _ in 0..3 {
        let full = budget.charge(0, LIMIT).expect("an idle budget");
        for queue in 0..3 {
            assert!(budget.charge(queue, LIMIT / 4).is_none());
        }
        drop(full);
        let kicks = budget.take_kicks();
        assert_eq!(kicks.len(), 3, "a starved queue was left out");
        firsts.push(kicks[0]);
    }
    assert_eq!(firsts, [0, 1, 2], "one queue always went first");
}

/// Turns go round the queues that are due, not round queue numbers.
/// By number, the queue after a long gap would go first nearly every
/// time.
#[test]
fn sparse_starved_queues_take_turns() {
    let budget = Budget::new(LIMIT);
    let mut firsts = Vec::new();
    for _ in 0..4 {
        let full = budget.charge(0, LIMIT).expect("an idle budget");
        for queue in [0, 63] {
            assert!(budget.charge(queue, LIMIT / 4).is_none());
        }
        drop(full);
        let kicks = budget.take_kicks();
        assert_eq!(kicks.len(), 2, "a starved queue was left out");
        firsts.push(kicks[0]);
    }
    assert_eq!(firsts, [0, 63, 0, 63], "one queue always went first");
}

#[test]
fn a_ring_past_the_budget_drains_without_a_guest_kick() {
    const N: usize = 12;
    let rig = Rig::new(&[REQ; N]);
    rig.hold(true);

    rig.kick(0);
    assert_eq!(rig.taken(), (LIMIT as usize / REQ) as u16);
    assert_eq!(rig.in_flight(), (LIMIT, LIMIT as usize / REQ));
    rig.kick(0);
    assert_eq!(rig.taken(), (LIMIT as usize / REQ) as u16, "took past it");

    // No guest kick from here on: the completions drain the ring.
    rig.hold(false);
    wait_for("the ring stalled behind the budget", || {
        rig.used() == N as u16
    });
    assert_eq!(rig.block.ctx.budget.peak(), (LIMIT, LIMIT as usize / REQ));
    for i in 0..N as u64 {
        assert_eq!(peek(&rig.physmap, STATUS + i), bits::VIRTIO_BLK_S_OK);
    }
}

#[test]
fn a_request_larger_than_the_budget_runs_alone() {
    let big = 2 * LIMIT as usize;
    let rig = Rig::new(&[big, big, 4096]);
    rig.hold(true);

    rig.kick(0);
    assert_eq!(rig.taken(), 1);

    rig.hold(false);
    wait_for("a request past the budget never ran", || rig.used() == 3);
    assert_eq!(rig.block.ctx.budget.peak(), (big as u64, 1));
}

#[test]
fn a_pause_waits_for_the_budget_alone() {
    const N: usize = 12;
    let taken = (LIMIT as usize / REQ) as u16;
    let rig = Rig::new(&[REQ; N]);
    rig.hold(true);
    rig.kick(0);
    assert_eq!(rig.taken(), taken);

    let paused = Instant::now();
    rig.block.pause();
    rig.hold(false);
    wait_for("the device did not quiesce", || rig.block.is_quiesced());
    assert!(
        paused.elapsed() < Duration::from_secs(2),
        "quiesce took {:?}",
        paused.elapsed()
    );

    // The pause waited for what was taken and took nothing more. The
    // rest is still the guest's, where a migration carries it.
    assert_eq!(rig.used(), taken);
    assert_eq!(rig.taken(), taken);
    assert_eq!(rig.in_flight(), (0, 0));
    rig.kick(0);
    assert_eq!(rig.taken(), taken, "a paused device took a chain");

    rig.block.resume();
    wait_for("resume left chains in the ring", || rig.used() == N as u16);
}

#[test]
fn a_reset_gives_the_budget_back() {
    let rig = Rig::new(&[REQ; 12]);
    rig.hold(true);
    rig.kick(0);
    assert_eq!(rig.in_flight(), (LIMIT, LIMIT as usize / REQ));

    rig.live.store(false, Ordering::Release);
    VirtioDevice::reset(&rig.block);
    rig.hold(false);

    // Budget kept by a dead session would starve the next driver.
    wait_for("the budget outlived the session", || {
        rig.in_flight() == (0, 0)
    });
    assert_eq!(rig.used(), 0, "a closed session published");
}

/// A pause that lands after the device took a request and before it
/// handed it to a worker. The pause is in force at once, so the
/// workers park while the request is still on its way to one of them.
/// The parked worker must take it and answer it, and the device must
/// not report quiet until it has: a migration that exported in that
/// window would carry a ring cursor past a request nobody answers.
#[test]
fn a_parked_worker_answers_a_request_that_reaches_it_late() {
    let rig = Rig::new(&[REQ]);
    let (at_tx, at_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    *rig.block
        .ctx
        .parks
        .before_dispatch
        .lock()
        .expect("park lock") = Some(Arc::new(move || {
        at_tx.send(()).expect("report the park");
        go_rx
            .lock()
            .expect("go lock")
            .recv()
            .expect("wait for the test");
    }));

    let kicker = {
        let rig = Arc::clone(&rig);
        thread::spawn(move || rig.kick(0))
    };
    at_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the request never reached the dispatch");
    // The kick holds the transport lock here, so the ring cursor is
    // read only once it returns.

    let (paused_tx, paused_rx) = mpsc::channel::<()>();
    let pauser = {
        let rig = Arc::clone(&rig);
        thread::spawn(move || {
            rig.block.pause();
            paused_tx.send(()).expect("report the pause");
        })
    };
    let gate = Arc::clone(&rig.block.gate);
    wait_for("the workers did not park", || gate.is_quiesced());
    assert!(
        paused_rx.try_recv().is_err(),
        "the pause returned with a request on its way to a worker"
    );
    assert!(!rig.block.is_quiesced(), "quiet with a request taken");

    // Held at the disk, the request keeps the device from quiet after
    // the parked worker has taken it.
    rig.hold(true);
    go_tx.send(()).expect("release the dispatch");
    paused_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the pause never returned");
    kicker.join().expect("kick thread");
    pauser.join().expect("pause thread");
    assert_eq!(rig.taken(), 1);
    wait_for("the parked worker left the request", || rig.chunks() == 1);
    thread::sleep(Duration::from_millis(100));
    assert!(!rig.block.is_quiesced(), "quiet with a request at the disk");

    rig.hold(false);
    wait_for("the device did not quiesce", || rig.block.is_quiesced());
    assert_eq!(rig.used(), 1, "quiet with the request unanswered");
    assert_eq!(peek(&rig.physmap, STATUS), bits::VIRTIO_BLK_S_OK);
    assert_eq!(rig.in_flight(), (0, 0));
    rig.block.resume();
}

/// The grace follows the caller's wait: a caller who waits long lets
/// one large request finish where a short wait would stop it.
#[test]
fn a_long_wait_lets_a_request_past_the_budget_finish() {
    const BIG: usize = 4 * LIMIT as usize;
    let rig = Rig::build(bits::VIRTIO_BLK_T_IN, &[BIG]);
    // 16 chunks of 40 ms, well past the grace a pause with no wait gets.
    rig.slow(40);
    rig.kick(0);
    wait_for("the request never reached the disk", || rig.chunks() > 0);

    rig.block.pause_within(Duration::from_secs(5));
    wait_for("the pause stopped a request inside the grace", || {
        rig.block.is_quiesced()
    });
    assert_eq!(rig.used(), 1);
    assert_eq!(rig.chunks(), BIG / REQ);
    assert_eq!(peek(&rig.physmap, STATUS), bits::VIRTIO_BLK_S_OK);
    assert_eq!(rig.in_flight(), (0, 0));
    rig.block.resume();
}

/// One that runs past a short wait's grace stops between chunks, still
/// owed, so the device does not report quiet and that pause fails.
/// After the resume the request ends, and the next pause succeeds.
#[test]
fn a_short_wait_holds_a_request_past_its_grace_until_a_retry() {
    const BIG: usize = 4 * LIMIT as usize;
    let rig = Rig::build(bits::VIRTIO_BLK_T_IN, &[BIG]);
    // 16 chunks of 25 ms: 400 ms if nothing stops it.
    rig.slow(25);
    rig.kick(0);
    wait_for("the request never reached the disk", || rig.chunks() > 0);

    let at_pause = rig.chunks();
    rig.block.pause_within(Duration::from_millis(300));
    thread::sleep(Duration::from_secs(1));
    let moved = rig.chunks();
    assert!(moved > at_pause, "the pause stopped it inside the grace");
    assert!(moved < BIG / REQ, "it ran on past the grace");
    assert_eq!(rig.used(), 0, "the request ran on through the pause");
    assert!(!rig.block.is_quiesced(), "quiet with a request half done");

    rig.block.resume();
    wait_for("the resume did not finish the request", || rig.used() == 1);
    assert_eq!(peek(&rig.physmap, STATUS), bits::VIRTIO_BLK_S_OK);
    rig.block.pause_within(Duration::from_millis(300));
    wait_for("the retry did not quiesce", || rig.block.is_quiesced());
    assert_eq!(rig.in_flight(), (0, 0));
    rig.block.resume();
}

#[test]
fn the_grace_leaves_the_caller_time_for_the_rest() {
    let grace = PauseGrace::DEFAULT;
    assert_eq!(grace.within(Duration::from_secs(5)), Duration::from_secs(3));
    assert_eq!(
        grace.within(Duration::from_secs(30)),
        Duration::from_secs(28)
    );
    assert_eq!(grace.within(Duration::from_secs(3)), Duration::from_secs(1));
    assert_eq!(
        grace.within(Duration::from_millis(20)),
        Duration::from_millis(10)
    );
    assert_eq!(grace.unknown(), Duration::from_secs(3));
}

/// A flush must not sync while a request past the budget is part way
/// through. A drain does not stop such a request, and the flush waits
/// for it to end.
#[test]
fn a_flush_waits_for_a_write_past_the_budget() {
    const BIG: usize = 4 * LIMIT as usize;
    let rig = Rig::build(bits::VIRTIO_BLK_T_OUT, &[BIG]);
    rig.slow(10);
    rig.kick(0);
    wait_for("the write never reached the disk", || rig.chunks() > 0);

    rig.block
        .flush_backing(FlushIntent::Durable)
        .expect("flush the disk");
    assert_eq!(rig.chunks(), BIG / REQ, "synced with the write half done");
    assert_eq!(rig.used(), 1);
    assert_eq!(peek(&rig.physmap, STATUS), bits::VIRTIO_BLK_S_OK);
}

/// A worker the drain parked can still take work that was on its way
/// to it. The flush must wait for that work too.
#[test]
fn a_flush_waits_for_work_a_parked_worker_takes() {
    let rig = Rig::new(&[REQ]);
    let (at_tx, at_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    *rig.block
        .ctx
        .parks
        .before_dispatch
        .lock()
        .expect("park lock") = Some(Arc::new(move || {
        at_tx.send(()).expect("report the park");
        go_rx
            .lock()
            .expect("go lock")
            .recv()
            .expect("wait for the test");
    }));
    let kicker = {
        let rig = Arc::clone(&rig);
        thread::spawn(move || rig.kick(0))
    };
    at_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the request never reached the dispatch");

    let (done_tx, done_rx) = mpsc::channel();
    let flusher = {
        let rig = Arc::clone(&rig);
        thread::spawn(move || {
            let flushed = rig.block.flush_backing(FlushIntent::Durable);
            done_tx.send(rig.used()).expect("report the flush");
            flushed
        })
    };
    let gate = Arc::clone(&rig.block.gate);
    wait_for("the drain did not park the workers", || gate.is_quiesced());

    // The workers stay parked with the request queued, so the gate
    // alone reads quiet.
    let skip = &rig.block.ctx.parks.parked_skips_work;
    skip.store(true, Ordering::Release);
    go_tx.send(()).expect("release the dispatch");
    kicker.join().expect("kick thread");
    assert!(
        done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "the flush synced with a request queued to a worker"
    );

    skip.store(false, Ordering::Release);
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(5)),
        Ok(1),
        "the flush synced before the request was answered"
    );
    flusher
        .join()
        .expect("flush thread")
        .expect("flush the disk");
}

/// Where the device writes `avail_event`: past the last used entry.
const AVAIL_EVENT: u64 = USED + 4 + RING as u64 * 8;

fn avail_event(rig: &Rig) -> u16 {
    u16::from_le_bytes([
        peek(&rig.physmap, AVAIL_EVENT),
        peek(&rig.physmap, AVAIL_EVENT + 1),
    ])
}

/// A rig whose driver negotiated EVENT_IDX, with the first `posted` of
/// its requests on the ring.
fn event_idx_rig(lens: &[usize], posted: u16) -> Arc<Rig> {
    let rig = Rig::new(lens);
    rig.queues.lock().expect("queue lock")[0].set_event_idx(true);
    poke(&rig.physmap, AVAIL + 2, &posted.to_le_bytes());
    rig
}

/// A kick starts a request sooner only while a worker is free to take
/// it, so that is when the ring asks for one.
#[test]
fn a_ring_with_a_free_worker_stays_armed() {
    let rig = event_idx_rig(&[4096], 1);
    rig.hold(true);

    rig.kick(0);
    wait_for("the request never reached the disk", || rig.chunks() == 1);

    assert_eq!(avail_event(&rig), 1, "the ring was left unarmed");
    rig.hold(false);
    wait_for("the request was never answered", || rig.used() == 1);
}

/// The guest decides whether to kick when it adds an entry. One added
/// after the drain and before the arm was judged against the old
/// threshold, so the device has to find it: the guest never will.
#[test]
fn an_entry_added_between_the_drain_and_the_arm_is_taken() {
    let rig = event_idx_rig(&[4096; 2], 1);
    let physmap = Arc::clone(&rig.physmap);
    *rig.block.ctx.parks.before_arm.lock().expect("park lock") =
        Some(Arc::new(move || {
            poke(&physmap, AVAIL + 2, &2u16.to_le_bytes());
        }));

    rig.kick(0);

    wait_for("the entry added before the arm was never taken", || {
        rig.used() == 2
    });
    assert_eq!(avail_event(&rig), 2);
}

/// A head the device refuses still moves the ring cursor. The valid
/// request behind it was not kicked for either, so stopping at the
/// refusal would leave it in the ring for good.
#[test]
fn a_refused_head_does_not_hide_the_request_behind_it() {
    let rig = event_idx_rig(&[4096; 2], 1);
    let physmap = Arc::clone(&rig.physmap);
    *rig.block.ctx.parks.before_arm.lock().expect("park lock") =
        Some(Arc::new(move || {
            // Entry 1 names a descriptor past the ring. Entry 2 is the
            // second request.
            poke(&physmap, AVAIL + 4 + 2, &RING.to_le_bytes());
            poke(&physmap, AVAIL + 4 + 4, &3u16.to_le_bytes());
            poke(&physmap, AVAIL + 2, &3u16.to_le_bytes());
        }));

    rig.kick(0);

    wait_for("the request behind a refused head was never taken", || {
        rig.used() == 2
    });
}

/// Add one refused entry before the next arm, and again before every
/// arm after it, up to `limit`. A park hook runs once, so this one
/// puts itself back.
fn feed_refused_entries(rig: &Arc<Rig>, fed: &Arc<AtomicU64>, limit: u64) {
    let weak = Arc::downgrade(rig);
    let fed = Arc::clone(fed);
    *rig.block.ctx.parks.before_arm.lock().expect("park lock") =
        Some(Arc::new(move || {
            let Some(rig) = weak.upgrade() else {
                return;
            };
            let n = fed.load(Ordering::SeqCst);
            if n == limit {
                return;
            }
            let slot = AVAIL + 4 + 2 * (n % u64::from(RING));
            poke(&rig.physmap, slot, &RING.to_le_bytes());
            poke(&rig.physmap, AVAIL + 2, &((n + 1) as u16).to_le_bytes());
            fed.store(n + 1, Ordering::SeqCst);
            feed_refused_entries(&rig, &fed, limit);
        }));
}

/// A guest that adds a refused entry each time the ring is armed kept
/// its vCPU in the drain for as long as it liked, and a pause waits
/// for that vCPU. Refused entries count against the cap of one kick.
#[test]
fn refused_entries_end_the_drain_at_its_cap() {
    let rig = event_idx_rig(&[4096], 0);
    let fed = Arc::new(AtomicU64::new(0));
    // The feeding stops well past the cap, so a drain with no cap
    // still returns and fails the count below.
    feed_refused_entries(&rig, &fed, 8 * u64::from(RING));

    rig.kick(0);

    let fed = fed.load(Ordering::SeqCst);
    assert!(fed > 1, "the feeder ran {fed} times");
    assert!(
        fed <= u64::from(RING) + 1,
        "the drain took {fed} refused entries in one kick"
    );
}

/// With every worker busy the ring is left unarmed, which saves the
/// guest a VM exit per request. Nothing kicks for what the guest adds
/// then, so the workers must take it as they finish, and arm the ring
/// again once one of them is free.
#[test]
fn busy_workers_take_what_the_guest_adds_with_kicks_off() {
    let rig = event_idx_rig(&[4096; 10], 8);
    rig.hold(true);
    rig.kick(0);
    wait_for("the workers never all reached the disk", || {
        rig.chunks() == 8
    });
    assert_eq!(
        avail_event(&rig),
        0,
        "the ring was armed with no free worker"
    );

    // Two more requests, and no kick for them.
    poke(&rig.physmap, AVAIL + 2, &10u16.to_le_bytes());
    rig.hold(false);

    wait_for("requests added with kicks off were never taken", || {
        rig.used() == 10
    });
    wait_for("the ring was not armed once a worker was free", || {
        avail_event(&rig) == 10
    });
}

/// Waking a worker is a call into the kernel, so the transport runs
/// the hand-off after it lets go of its lock. Nothing may reach a
/// worker before then.
#[test]
fn a_split_notify_hands_nothing_on_until_the_handoff_runs() {
    let rig = Rig::new(&[4096]);
    let (raise, handoff) = {
        let mut queues = rig.queues.lock().expect("queue lock");
        rig.block.notify_queue_split(0, &mut queues, &rig.physmap)
    };
    assert!(!raise, "nothing is finished yet");
    let handoff = handoff.expect("a read needs a worker");
    assert_eq!(rig.taken(), 1, "the head was not taken from the ring");

    thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.chunks(), 0, "a worker ran before the hand-off");

    handoff();
    wait_for("the request never reached a worker", || rig.used() == 1);
}

#[test]
fn a_notify_that_needs_no_worker_defers_nothing() {
    let rig = Rig::new(&[]);
    let mut queues = rig.queues.lock().expect("queue lock");
    let (raise, handoff) =
        rig.block.notify_queue_split(0, &mut queues, &rig.physmap);

    assert!(!raise);
    assert!(handoff.is_none());
}

/// An idle worker waits for work with no timeout, so only the wake the
/// device registers with its gate gets it to park for a pause.
#[test]
fn a_pause_parks_workers_that_are_waiting_for_work() {
    let rig = Rig::new(&[]);

    rig.block.pause();

    assert!(
        rig.block.gate.wait_quiesced(Duration::from_secs(5)),
        "an idle worker never parked",
    );
    rig.block.resume();
}

/// The wake carries nothing. A worker that takes one reads the gate
/// before it waits again.
#[test]
fn a_wake_sends_an_idle_worker_to_the_gate() {
    let physmap = Arc::new(PhysMap::new_anon(BASE, MEM).expect("guest memory"));
    let ctx = worker_ctx(&physmap);
    let gate = Arc::clone(&ctx.gate);
    // The worker has read the gate as open by the time it says so,
    // and nothing but a message ends the wait that follows.
    let (waiting_tx, waiting_rx) = mpsc::channel();
    *ctx.parks.before_wait.lock().expect("park lock") =
        Some(Arc::new(move || {
            waiting_tx.send(()).expect("the test is listening");
        }));
    let (tx, rx) = mpsc::channel();
    let file = disk(tempfile::tempfile().expect("create tempfile"));
    let limits = DiskLimits {
        capacity: 1,
        read_only: true,
        can_discard: false,
    };
    let worker = thread::spawn(move || {
        blk_io_worker(rx, worker_disk(file), limits, ctx)
    });
    waiting_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the worker never went to wait");

    gate.pause();
    assert!(
        !gate.wait_quiesced(Duration::from_millis(50)),
        "the worker parked with nothing to wake it",
    );
    tx.send(WorkerMsg::Wake).expect("wake the worker");
    assert!(
        gate.wait_quiesced(Duration::from_secs(5)),
        "the worker did not park on the wake",
    );

    gate.resume();
    drop(tx);
    worker
        .join()
        .expect("the worker exits when the channel disconnects");
}

/// The gate's wake holds the worker channels weakly. Held strongly it
/// would keep them open, and the workers of a dropped device would
/// wait for ever.
#[test]
fn dropping_the_device_ends_its_workers() {
    let physmap = Arc::new(PhysMap::new_anon(BASE, MEM).expect("guest memory"));
    let block = VirtioBlock::new(
        tempfile::tempfile().expect("create tempfile"),
        &VirtioBlockOpts::default(),
        physmap,
        1,
    )
    .expect("create VirtioBlock");
    let gate = Arc::clone(&block.gate);

    drop(block);

    wait_for("the workers outlived the device", || {
        Arc::strong_count(&gate) == 1
    });
}

fn peek(physmap: &PhysMap, gpa: u64) -> u8 {
    let mut out = [0u8; 1];
    physmap
        .lookup(gpa, 1)
        .expect("mapped guest byte")
        .read_bytes(&mut out)
        .expect("read guest byte");
    out[0]
}
