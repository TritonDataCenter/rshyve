// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use vmm_core::mem::{GuestIoVec, MemCtx, PhysMap};

use super::super::backend::{GuestData, Liveness, RequestId};
use super::*;

const WAIT: Duration = Duration::from_secs(5);
const SLOW: u64 = 1;
const GATED: u64 = 2;

/// A store that answers at once, except that block `SLOW` takes a
/// millisecond and block `GATED` waits for the gate.
#[derive(Default)]
struct Scripted {
    open: Mutex<bool>,
    opened: Condvar,
    at_the_gate: AtomicUsize,
}

impl IoBackend for Scripted {
    fn read_at(&self, _: &GuestIoVec, offset: u64) -> io::Result<usize> {
        match offset / 512 {
            SLOW => thread::sleep(Duration::from_millis(1)),
            GATED => {
                self.at_the_gate.fetch_add(1, Ordering::SeqCst);
                let mut open = self.open.lock().expect("gate");
                while !*open {
                    open = self.opened.wait(open).expect("gate");
                }
            }
            _ => {}
        }
        Ok(512)
    }

    fn write_at(&self, iov: &GuestIoVec, offset: u64) -> io::Result<usize> {
        self.read_at(iov, offset)
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

/// The tags of each call to the sink.
#[derive(Default)]
struct Reports(Mutex<Vec<Vec<u16>>>);

impl CompletionSink for Reports {
    fn complete(&self, done: &[(RequestId, BlockStatus)]) {
        let tags = done.iter().map(|(id, _)| id.tag()).collect();
        self.0.lock().expect("reports").push(tags);
    }
}

fn request(
    mem: &Arc<PhysMap>,
    tag: u16,
    op: BlockOp,
    block: u64,
) -> BlockRequest {
    BlockRequest {
        id: RequestId {
            queue: 1,
            tag,
            serial: u64::from(tag),
        },
        op,
        lba: block,
        blocks: 1,
        byte_offset: block * 512,
        ranges: Vec::new(),
        data: GuestData {
            mem: MemCtx::new(Arc::clone(mem)),
            prp1: 0x1000,
            prp2: 0,
            len: 512,
            live: Liveness {
                epochs: Arc::default(),
                sq: 0,
                sq_instance: 0,
                cq: 0,
                cq_instance: 0,
            },
        },
    }
}

/// One worker over `requests`, all queued before it starts.
fn one_worker(
    requests: Vec<BlockRequest>,
) -> (
    Arc<Shared>,
    Arc<Scripted>,
    Arc<Reports>,
    thread::JoinHandle<()>,
) {
    let shared = Arc::new(Shared::default());
    let reports = Arc::new(Reports::default());
    let sink = Arc::clone(&reports) as Arc<dyn CompletionSink>;
    let (io, worker) = start(&shared, requests, sink);
    (shared, io, reports, worker)
}

fn start(
    shared: &Arc<Shared>,
    requests: Vec<BlockRequest>,
    sink: Arc<dyn CompletionSink>,
) -> (Arc<Scripted>, thread::JoinHandle<()>) {
    for req in requests {
        assert!(shared.queue(req).is_none());
    }
    let io = Arc::new(Scripted::default());
    let (queue, store) = (Arc::clone(shared), Arc::clone(&io));
    let worker = thread::spawn(move || {
        worker(&queue, store.as_ref(), sink.as_ref(), false, 0)
    });
    (io, worker)
}

fn guest_ram() -> Arc<PhysMap> {
    Arc::new(PhysMap::new_anon(0, 1 << 20).expect("guest RAM"))
}

#[test]
fn a_batch_grows_with_the_backlog() {
    assert_eq!(batch_for(0), 1);
    assert_eq!(batch_for(2 * NUM_WORKERS - 1), 1);
    assert_eq!(batch_for(2 * NUM_WORKERS), 2);
    assert_eq!(batch_for(2 * NUM_WORKERS * (BATCH_MAX - 1)), BATCH_MAX);
    assert_eq!(batch_for(usize::MAX), BATCH_MAX);
}

#[test]
fn a_flush_is_reported_alone() {
    let mem = guest_ram();
    let write = |tag| request(&mem, tag, BlockOp::Write { fua: false }, 0);
    let mut requests = vec![write(0), write(1)];
    requests.push(request(&mem, 2, BlockOp::Flush, 0));
    requests.extend((3..60).map(write));
    let (shared, _io, reports, worker) = one_worker(requests);
    shared.stop();
    worker.join().expect("worker");

    let reports = reports.0.lock().expect("reports");
    let all: Vec<u16> = reports.iter().flatten().copied().collect();
    assert_eq!(all, (0..60).collect::<Vec<u16>>());
    assert!(reports.contains(&vec![2]), "{reports:?}");
}

/// Submits `next` from inside a report, as the controller does, and
/// notes how many requests wait in the queue after each.
struct Resubmit {
    shared: Arc<Shared>,
    next: Mutex<Vec<BlockRequest>>,
    waiting: Mutex<Vec<usize>>,
    reports: Reports,
}

impl CompletionSink for Resubmit {
    fn complete(&self, done: &[(RequestId, BlockStatus)]) {
        self.reports.complete(done);
        if let Some(req) = self.next.lock().expect("next").pop() {
            assert!(self.shared.push(req).is_none());
            let waiting = self.shared.queued.load(Ordering::SeqCst);
            self.waiting.lock().expect("waiting").push(waiting);
        }
    }
}

/// Run `queued` on one worker whose first report submits `next`.
/// Returns the tags in the order reported, and how many requests
/// waited in the queue once `next` was submitted.
fn resubmit(queued: &[u16], next: u16) -> (Vec<u16>, Vec<usize>) {
    let mem = guest_ram();
    let read = |tag: &u16| request(&mem, *tag, BlockOp::Read, 0);
    let shared = Arc::new(Shared::default());
    let sink = Arc::new(Resubmit {
        shared: Arc::clone(&shared),
        next: Mutex::new(vec![read(&next)]),
        waiting: Mutex::default(),
        reports: Reports::default(),
    });
    let requests = queued.iter().map(read).collect();
    let (_io, worker) = start(&shared, requests, Arc::clone(&sink) as _);

    let reported = || -> Vec<u16> {
        let reports = sink.reports.0.lock().expect("reports");
        reports.iter().flatten().copied().collect()
    };
    let start = Instant::now();
    while reported().len() <= queued.len() {
        assert!(start.elapsed() < WAIT, "reported {:?}", reported());
        thread::sleep(Duration::from_millis(1));
    }
    shared.stop();
    worker.join().expect("worker");
    let waiting = sink.waiting.lock().expect("waiting").clone();
    (reported(), waiting)
}

#[test]
fn a_reporting_worker_takes_the_next_request_itself() {
    assert_eq!(resubmit(&[0], 1), (vec![0, 1], vec![0]));
}

#[test]
fn a_reporting_worker_leaves_the_next_behind_what_waits() {
    assert_eq!(resubmit(&[0, 1], 2), (vec![0, 1, 2], vec![2]));
}

fn finished(tag: u16) -> (RequestId, BlockStatus) {
    let id = RequestId {
        queue: 1,
        tag,
        serial: u64::from(tag),
    };
    (id, BlockStatus::Success)
}

#[test]
fn what_a_worker_keeps_back_is_overdue_after_its_time_and_not_before() {
    let shared = Shared::default();
    shared.finished(3).push(finished(7));
    let before = Instant::now();
    shared.keep(3);
    let after = Instant::now();
    assert!(shared.kept_due().is_some());

    assert!(shared.take_overdue(before + KEPT_BACK / 2).is_empty());
    assert_eq!(shared.take_overdue(after + KEPT_BACK), [finished(7)]);
    assert!(shared.finished(3).is_empty());
    assert_eq!(shared.kept_due(), None, "taken once");
}

#[test]
fn a_worker_that_reports_keeps_nothing_back() {
    let shared = Shared::default();
    let reports = Reports::default();
    shared.finished(0).push(finished(1));
    shared.keep(0);

    shared.report(0, &reports, &mut Vec::new());
    assert_eq!(*reports.0.lock().expect("reports"), [vec![1]]);
    assert_eq!(shared.kept_due(), None);
    assert!(shared.take_overdue(Instant::now() + KEPT_BACK).is_empty());
}

/// The time of the first call to the sink.
#[derive(Default)]
struct Timed(Mutex<Option<Instant>>);

impl CompletionSink for Timed {
    fn complete(&self, _: &[(RequestId, BlockStatus)]) {
        self.0
            .lock()
            .expect("timed")
            .get_or_insert_with(Instant::now);
    }
}

/// A finished request is kept back and no worker runs at all, as when
/// each one waits on the store.
#[test]
fn a_request_kept_back_is_reported_with_no_worker_free() {
    let shared = Arc::new(Shared::default());
    let reported = Arc::new(Timed::default());
    let (queue, sink) = (Arc::clone(&shared), Arc::clone(&reported));
    let late = thread::spawn(move || queue.report_late(sink.as_ref()));

    // The thread sleeps with nothing kept back, and is told.
    let start = Instant::now();
    while !shared.late_idle.load(Ordering::SeqCst) {
        assert!(start.elapsed() < WAIT, "the late thread never slept");
        thread::sleep(Duration::from_millis(1));
    }
    shared.finished(5).push(finished(9));
    let kept = Instant::now();
    shared.keep(5);

    let at = loop {
        if let Some(at) = *reported.0.lock().expect("timed") {
            break at;
        }
        assert!(start.elapsed() < WAIT, "the request was never reported");
        thread::sleep(Duration::from_millis(1));
    };
    // The time kept is in whole microseconds.
    assert!(
        at.duration_since(kept) >= KEPT_BACK - Duration::from_micros(1),
        "reported before it was overdue"
    );
    assert!(shared.finished(5).is_empty());

    shared.stop();
    late.join().expect("late thread");
}

/// Run a quick read and then a gated one on a worker with a
/// backlog, and take what the worker holds while it waits at the
/// gate. Returns the tags taken.
fn take_at_the_gate() -> Vec<u16> {
    let mem = guest_ram();
    let read = |tag, block| request(&mem, tag, BlockOp::Read, block);
    // A backlog deep enough for a batch of two.
    let mut requests = vec![read(0, 0), read(1, GATED)];
    requests.extend((2..40).map(|tag| read(tag, 0)));
    let (shared, io, reports, worker) = one_worker(requests);

    let start = Instant::now();
    while io.at_the_gate.load(Ordering::SeqCst) == 0 {
        assert!(start.elapsed() < WAIT, "the gated read never started");
        thread::sleep(Duration::from_millis(1));
    }
    // A machine that held the first read up had it reported.
    let early = reports.0.lock().expect("reports").concat();
    let taken: Vec<u16> = shared
        .take_finished()
        .iter()
        .map(|(id, _)| id.tag())
        .collect();
    assert_eq!([early, taken.clone()].concat(), [0]);
    assert!(shared.take_finished().is_empty());

    *io.open.lock().expect("gate") = true;
    io.opened.notify_all();
    shared.stop();
    worker.join().expect("worker");
    // Each request once: what was taken is reported no more.
    let mut all = reports.0.lock().expect("reports").concat();
    all.extend(taken.iter().copied());
    all.sort_unstable();
    assert_eq!(all, (0..40).collect::<Vec<u16>>());
    taken
}

/// A worker waits on the store with a finished request of its
/// batch unreported. A drain has to reach that one.
#[test]
fn what_a_worker_holds_can_be_taken_while_it_waits_on_the_store() {
    // A run in which the machine held the quick read up has
    // nothing to take, so it is tried again.
    let held = (0..50).any(|_| take_at_the_gate() == [0]);
    assert!(held, "the worker never held a finished request");
}

#[test]
fn report_at_once_calls_nest_and_an_end_with_no_start_does_nothing() {
    let shared = Shared::default();
    let calls = || shared.at_once.load(Ordering::SeqCst);
    shared.report_at_once(false);
    assert_eq!(calls(), 0);
    shared.report_at_once(true);
    shared.report_at_once(true);
    shared.report_at_once(false);
    assert_eq!(calls(), 1);
    shared.report_at_once(false);
    assert_eq!(calls(), 0);
}

#[test]
fn nothing_is_held_back_while_a_drain_waits() {
    let mem = guest_ram();
    let requests = (0..60)
        .map(|tag| request(&mem, tag, BlockOp::Read, 0))
        .collect();
    let shared = Arc::new(Shared::default());
    shared.report_at_once(true);
    let reports = Arc::new(Reports::default());
    let sink = Arc::clone(&reports) as Arc<dyn CompletionSink>;
    let (_io, worker) = start(&shared, requests, sink);
    shared.stop();
    worker.join().expect("worker");

    let reports = reports.0.lock().expect("reports");
    assert_eq!(reports.len(), 60, "{reports:?}");
    assert!(reports.iter().all(|report| report.len() == 1));
}

#[test]
fn after_a_request_the_store_held_up_the_next_is_reported_alone() {
    let mem = guest_ram();
    let read = |tag, block| request(&mem, tag, BlockOp::Read, block);
    // A backlog deep enough for a batch of two.
    let mut requests = vec![read(0, SLOW), read(1, 0), read(2, GATED)];
    requests.extend((3..40).map(|tag| read(tag, 0)));
    let (shared, io, reports, worker) = one_worker(requests);

    let start = Instant::now();
    while io.at_the_gate.load(Ordering::SeqCst) == 0 {
        assert!(start.elapsed() < WAIT, "the gated read never started");
        thread::sleep(Duration::from_millis(1));
    }
    // The worker now waits on the store with nothing unreported.
    assert_eq!(*reports.0.lock().expect("reports"), [vec![0], vec![1]]);

    *io.open.lock().expect("gate") = true;
    io.opened.notify_all();
    shared.stop();
    worker.join().expect("worker");
}

#[test]
fn writer_limit_covers_queued_batched_and_direct_writes_including_fua() {
    let mem = guest_ram();
    let shared = Shared::default();
    for fua in [true, false] {
        let op = BlockOp::Write { fua };
        let submit = || assert!(shared.push(request(&mem, 1, op, 0)).is_none());
        assert!(shared.reporting(true, writers::MIN, submit).is_none());
        assert!(shared.take_queued(writers::MIN).is_none());
        assert_eq!(shared.take_queued(0).unwrap().op(), op);
        assert_eq!(shared.reporting(true, 0, submit).unwrap().op(), op);
    }
    let last = ALL_WORKERS - 1;
    for op in [BlockOp::Read, BlockOp::Flush] {
        let submit = || assert!(shared.push(request(&mem, 2, op, 0)).is_none());
        assert_eq!(shared.reporting(true, last, submit).unwrap().op(), op);
    }
}

#[test]
fn wake_only_eligible_writers_then_wake_waiting_readers() {
    let shared = Shared::default();
    let mem = guest_ram();
    let write = BlockOp::Write { fua: false };
    let reader = 1 << writers::MIN;
    shared.asleep.store(1 | reader, Ordering::Relaxed);
    shared.spare.store(1 << NUM_WORKERS, Ordering::Relaxed);
    for op in [write, BlockOp::Read] {
        assert!(shared.queue(request(&mem, 0, op, 0)).is_none());
    }
    shared.wake();
    assert_eq!(shared.asleep.load(Ordering::Relaxed), reader);
    shared.call_standby(false);
    assert_ne!(shared.spare.load(Ordering::Relaxed), 0);
    assert_eq!(shared.take_queued(0).unwrap().op(), write);
    assert_eq!(shared.asleep.load(Ordering::Relaxed), 0);
    assert_eq!(
        shared.take_queued(writers::MIN).unwrap().op(),
        BlockOp::Read
    );
}

#[test]
fn shrinking_leaves_dispatched_writes_alone_and_stops_new_handoffs() {
    let shared = Shared::default();
    let mem = guest_ram();
    let last = ALL_WORKERS - 1;
    shared
        .write_mask
        .store(first_workers(ALL_WORKERS), Ordering::Relaxed);
    shared.spare.store(1 << last, Ordering::Relaxed);
    let submit = || {
        let write = BlockOp::Write { fua: false };
        assert!(shared.push(request(&mem, 1, write, 0)).is_none());
    };
    submit();
    shared.call_standby(true);
    assert_eq!(shared.spare.load(Ordering::Relaxed), 0);
    let dispatched = shared.take_queued(last).unwrap();
    shared
        .write_mask
        .store(first_workers(writers::MIN), Ordering::Relaxed);
    assert_eq!(run(&dispatched, &Scripted::default()), BlockStatus::Success);
    assert!(shared.reporting(true, last, submit).is_none());
    assert!(shared.take_queued(last).is_none());
    assert!(shared.take_queued(0).is_some());
}

#[test]
fn a_saturated_pool_drains_every_write_once_on_stop() {
    let shared = Arc::new(Shared::default());
    let reports = Arc::new(Reports::default());
    let store = Arc::new(Scripted::default());
    let mem = guest_ram();
    let workers: Vec<_> = (0..NUM_WORKERS)
        .map(|me| {
            let queue = Arc::clone(&shared);
            let io = Arc::clone(&store);
            let sink = Arc::clone(&reports);
            thread::spawn(move || {
                worker(&queue, io.as_ref(), sink.as_ref(), false, me)
            })
        })
        .collect();
    for tag in 0..32 {
        let op = BlockOp::Write { fua: tag % 2 == 0 };
        assert!(shared.queue(request(&mem, tag, op, GATED)).is_none());
    }
    shared.wake();
    let start = Instant::now();
    while store.at_the_gate.load(Ordering::SeqCst) < writers::MIN
        || shared.asleep.load(Ordering::Acquire).count_ones() as usize
            != NUM_WORKERS - writers::MIN
    {
        assert!(start.elapsed() < WAIT, "workers never reached the limit");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(store.at_the_gate.load(Ordering::SeqCst), writers::MIN);
    shared.stop();
    *store.open.lock().expect("gate") = true;
    store.opened.notify_all();
    for handle in workers {
        handle.join().expect("worker");
    }
    let mut tags: Vec<_> = reports
        .0
        .lock()
        .expect("reports")
        .iter()
        .flatten()
        .copied()
        .collect();
    tags.sort_unstable();
    assert_eq!(tags, (0..32).collect::<Vec<_>>());
}
