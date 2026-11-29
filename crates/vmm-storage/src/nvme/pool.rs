// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The backing file or zvol behind the async interface.
//!
//! Its `preadv` and `pwritev` block, so a pool of threads runs them
//! straight between the store and the guest pages and reports each
//! request to the sink as it finishes.
//!
//! A worker that reports a request is given the next one the
//! controller submits from inside that report, so under load a request
//! passes from the guest's queue to a thread with no queue and no wake
//! between them.
//!
//! A store that answers from memory is served best by a few threads. A
//! store that makes each request wait for a device goes only as fast as
//! the number of requests inside it, so more threads start while that
//! is what the requests are doing.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use vmm_devices::blkdev::DiskSync;
use vmm_devices::{FlushError, FlushIntent};

use super::backend::{
    AsyncBackend, BackendFactory, BlockOp, BlockRequest, BlockStatus,
    CompletionSink, RequestId,
};
use super::bits::MAX_QUEUE_SIZE;
use super::io::IoBackend;

/// Workers that take requests as they come.
pub(super) const NUM_WORKERS: usize = 8;

/// Workers that start only while the store holds requests up.
const STANDBY_WORKERS: usize = 24;

/// Every thread of a pool.
pub(super) const ALL_WORKERS: usize = NUM_WORKERS + STANDBY_WORKERS;

/// A request the store took longer than this over waited for a device.
/// A copy of a few blocks from memory takes less.
const HELD_UP: Duration = Duration::from_micros(50);

/// How long a standby worker with nothing to run waits for a request
/// before it stands down.
const LINGER: Duration = Duration::from_millis(1);

#[cfg(test)]
thread_local! {
    /// Fail the spawn of this worker on this thread.
    // Some clippy releases flag a `const` initializer as not const.
    #[allow(clippy::missing_const_for_thread_local)]
    pub(super) static FAIL_SPAWN: Cell<Option<usize>> =
        const { Cell::new(None) };
}

fn spawn_worker(
    i: usize,
    body: impl FnOnce() + Send + 'static,
) -> io::Result<thread::JoinHandle<()>> {
    #[cfg(test)]
    if FAIL_SPAWN.with(|f| f.get()) == Some(i) {
        return Err(io::Error::other("no thread for the test"));
    }
    thread::Builder::new()
        .name(format!("nvme-io-{i}"))
        .spawn(body)
}

/// Looks at the queue this many times before a worker sleeps. A
/// request that comes within a few microseconds then costs no wake.
const SPINS_BEFORE_SLEEP: u32 = 64;

/// The most requests a worker finishes before it reports them
/// together. The virtio-blk workers use the same number.
const BATCH_MAX: usize = 16;

/// How many requests a worker that finds `queued` waiting runs before
/// it reports: one more for every two each worker has waiting, so a
/// short backlog is not held back.
fn batch_for(queued: usize) -> usize {
    (queued / (2 * NUM_WORKERS) + 1).min(BATCH_MAX)
}

#[derive(Default)]
struct Pending {
    requests: VecDeque<BlockRequest>,
    /// Workers asleep on `Shared::ready`.
    asleep: usize,
    /// Standby workers asleep on `Shared::called`.
    parked: usize,
    /// How many of those have been called and have yet to wake.
    calls: usize,
    /// Nothing more will be queued.
    stopped: bool,
}

/// Requests that have finished, with what each came to.
type Finished = Vec<(RequestId, BlockStatus)>;

struct Shared {
    pending: Mutex<Pending>,
    ready: Condvar,
    called: Condvar,
    /// `Pending::requests.len()`, `Pending::asleep` and the parked
    /// standby workers not yet called, changed only under the lock and
    /// read without it.
    queued: AtomicUsize,
    asleep: AtomicUsize,
    spare: AtomicUsize,
    /// What each worker has finished and not reported. A worker waits
    /// on the store with its own lock free, so a drain can take what
    /// it holds.
    finished: [Mutex<Finished>; ALL_WORKERS],
    /// The `report_at_once` calls in force.
    at_once: AtomicUsize,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            pending: Mutex::default(),
            ready: Condvar::new(),
            called: Condvar::new(),
            queued: AtomicUsize::new(0),
            asleep: AtomicUsize::new(0),
            spare: AtomicUsize::new(0),
            finished: std::array::from_fn(|_| Mutex::default()),
            at_once: AtomicUsize::new(0),
        }
    }
}

thread_local! {
    /// The pool whose worker this thread is, while it reports a
    /// request. Zero when none.
    // Some clippy releases flag a `const` initializer as not const.
    #[allow(clippy::missing_const_for_thread_local)]
    static REPORTING: Cell<usize> = const { Cell::new(0) };
    /// The request submitted to this thread during that report.
    #[allow(clippy::missing_const_for_thread_local)]
    static HANDED: RefCell<Option<BlockRequest>> = const { RefCell::new(None) };
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().expect("nvme: pool lock")
    }

    fn id(&self) -> usize {
        self as *const Self as usize
    }

    /// Returns the request when the pool has stopped.
    ///
    /// The worker that reports takes the request itself only when
    /// nothing waits in the queue: what waits there is older.
    fn push(&self, req: BlockRequest) -> Option<BlockRequest> {
        if REPORTING.get() == self.id()
            && self.queued.load(Ordering::Acquire) == 0
        {
            let handed = HANDED.with(|slot| {
                let mut slot = slot.borrow_mut();
                if slot.is_none() {
                    *slot = Some(req);
                    None
                } else {
                    Some(req)
                }
            });
            return self.queue(handed?);
        }
        self.queue(req)
    }

    fn queue(&self, req: BlockRequest) -> Option<BlockRequest> {
        let mut pending = self.lock();
        if pending.stopped {
            return Some(req);
        }
        pending.requests.push_back(req);
        self.queued.store(pending.requests.len(), Ordering::Release);
        None
    }

    /// Wake a sleeping worker for each request that waits.
    fn wake(&self) {
        if self.asleep.load(Ordering::Acquire) == 0 {
            return;
        }
        let wanted = {
            let pending = self.lock();
            pending.requests.len().min(pending.asleep)
        };
        for _ in 0..wanted {
            self.ready.notify_one();
        }
    }

    fn pop(&self, pending: &mut Pending) -> Option<BlockRequest> {
        let req = pending.requests.pop_front()?;
        self.queued.store(pending.requests.len(), Ordering::Release);
        Some(req)
    }

    /// A request that already waits, if there is one.
    fn take_queued(&self) -> Option<BlockRequest> {
        if self.queued.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.pop(&mut self.lock())
    }

    /// The next request. `None` once the pool has stopped and the
    /// queue is empty, and for a standby worker also when none came
    /// within `LINGER`.
    fn take(&self, standby: bool) -> Option<BlockRequest> {
        for _ in 0..SPINS_BEFORE_SLEEP {
            if let Some(req) = self.take_queued() {
                return Some(req);
            }
            std::hint::spin_loop();
        }
        let until = standby.then(|| Instant::now() + LINGER);
        let mut pending = self.lock();
        loop {
            if let Some(req) = self.pop(&mut pending) {
                return Some(req);
            }
            if pending.stopped {
                return None;
            }
            let left = match until {
                Some(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return None;
                    }
                    Some(left)
                }
                None => None,
            };
            pending.asleep += 1;
            self.asleep.store(pending.asleep, Ordering::Release);
            pending = match left {
                Some(left) => {
                    self.ready
                        .wait_timeout(pending, left)
                        .expect("nvme: pool lock")
                        .0
                }
                None => self.ready.wait(pending).expect("nvme: pool lock"),
            };
            pending.asleep -= 1;
            self.asleep.store(pending.asleep, Ordering::Release);
        }
    }

    /// Start a standby worker when one is parked and a request waits.
    fn call_standby(&self) {
        if self.queued.load(Ordering::Acquire) == 0
            || self.spare.load(Ordering::Acquire) == 0
        {
            return;
        }
        let mut pending = self.lock();
        if pending.requests.is_empty() || pending.calls == pending.parked {
            return;
        }
        pending.calls += 1;
        self.spare
            .store(pending.parked - pending.calls, Ordering::Release);
        drop(pending);
        self.called.notify_one();
    }

    /// Sleep until called. False once the pool has stopped.
    fn park(&self) -> bool {
        let mut pending = self.lock();
        pending.parked += 1;
        self.spare
            .store(pending.parked - pending.calls, Ordering::Release);
        while pending.calls == 0 && !pending.stopped {
            pending = self.called.wait(pending).expect("nvme: pool lock");
        }
        pending.parked -= 1;
        pending.calls = pending.calls.saturating_sub(1);
        self.spare
            .store(pending.parked - pending.calls, Ordering::Release);
        !pending.stopped
    }

    /// Run `report`, and return the request it submitted to this
    /// thread, if any. A thread that will not `stay` is submitted none.
    fn reporting(
        &self,
        stay: bool,
        report: impl FnOnce(),
    ) -> Option<BlockRequest> {
        if !stay {
            report();
            return None;
        }
        let outer = REPORTING.replace(self.id());
        report();
        REPORTING.set(outer);
        HANDED.take()
    }

    fn stop(&self) {
        self.lock().stopped = true;
        self.ready.notify_all();
        self.called.notify_all();
    }

    fn finished(&self, worker: usize) -> MutexGuard<'_, Finished> {
        self.finished[worker].lock().expect("nvme: finished lock")
    }

    /// Note a request `worker` finished. Returns how many it holds
    /// now, or `None` when it may hold none back.
    ///
    /// The count of `report_at_once` calls is read after the request
    /// is where `take_finished` finds it, and `take_finished` runs
    /// after that count was raised, so one of the two sees the other.
    fn finish(
        &self,
        worker: usize,
        done: (RequestId, BlockStatus),
    ) -> Option<usize> {
        let held = {
            let mut finished = self.finished(worker);
            finished.push(done);
            finished.len()
        };
        (self.at_once.load(Ordering::SeqCst) == 0).then_some(held)
    }

    /// Give the sink what `worker` holds. `spare` comes back as the
    /// buffer just reported, emptied.
    fn report(
        &self,
        worker: usize,
        sink: &dyn CompletionSink,
        spare: &mut Finished,
    ) {
        std::mem::swap(&mut *self.finished(worker), spare);
        if !spare.is_empty() {
            sink.complete(spare);
            spare.clear();
        }
    }

    fn report_at_once(&self, on: bool) {
        if on {
            self.at_once.fetch_add(1, Ordering::SeqCst);
            return;
        }
        // A pool that started between the two calls of a pair gets
        // only the second.
        let mut calls = self.at_once.load(Ordering::SeqCst);
        while calls > 0 {
            match self.at_once.compare_exchange_weak(
                calls,
                calls - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(now) => calls = now,
            }
        }
    }

    fn take_finished(&self) -> Finished {
        let mut all = Vec::new();
        for held in &self.finished {
            all.append(&mut held.lock().expect("nvme: finished lock"));
        }
        all
    }
}

pub(super) struct WorkerPool {
    shared: Arc<Shared>,
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
    /// Dropped after the workers stop, so a zvol write cache is turned
    /// back off only once nothing writes through it.
    disk: Arc<DiskSync>,
    capacity: u64,
    durable: bool,
    sink: Arc<dyn CompletionSink>,
    log: slog::Logger,
}

impl WorkerPool {
    /// The pool keeps no `io` of its own, so the store closes once the
    /// workers and `disk` are gone.
    pub(super) fn factory(
        disk: Arc<DiskSync>,
        io: Arc<dyn IoBackend>,
        log: slog::Logger,
    ) -> io::Result<BackendFactory> {
        let capacity = disk.file().metadata()?.len();
        Ok(Box::new(move |sink| {
            Ok(Arc::new(Self::spawn(disk, io, capacity, sink, log)?)
                as Arc<dyn AsyncBackend>)
        }))
    }

    /// Fails when a worker thread cannot start. The ones that started
    /// are stopped again, so nothing is left running.
    pub(super) fn spawn(
        disk: Arc<DiskSync>,
        io: Arc<dyn IoBackend>,
        capacity: u64,
        sink: Arc<dyn CompletionSink>,
        log: slog::Logger,
    ) -> io::Result<Self> {
        let durable = io.durable_writes();

        let shared = Arc::new(Shared::default());
        let count = NUM_WORKERS + STANDBY_WORKERS;
        let mut workers = Vec::with_capacity(count);
        for i in 0..count {
            let queue = Arc::clone(&shared);
            let io = Arc::clone(&io);
            let sink = Arc::clone(&sink);
            let standby = i >= NUM_WORKERS;
            let started = spawn_worker(i, move || {
                worker(&queue, io.as_ref(), sink.as_ref(), standby, i)
            });
            match started {
                Ok(handle) => workers.push(handle),
                Err(e) => {
                    shared.stop();
                    for handle in workers {
                        if handle.join().is_err() {
                            slog::error!(log, "nvme: I/O worker panicked");
                        }
                    }
                    slog::error!(log, "nvme: an I/O worker did not start";
                        "error" => %e);
                    return Err(e);
                }
            }
        }

        Ok(Self {
            shared,
            workers: Mutex::new(workers),
            disk,
            capacity,
            durable,
            sink,
            log,
        })
    }

    /// Stop the queue and wait for the workers, which first finish
    /// what was queued.
    fn stop(&self) {
        self.shared.stop();
        let workers = std::mem::take(
            &mut *self.workers.lock().expect("nvme: pool workers lock"),
        );
        // A worker that held the last controller reference runs this
        // from `Drop`, so its own handle is in the list. Joining the
        // running thread would deadlock; it is on its way out either way.
        let me = thread::current().id();
        for worker in workers {
            if worker.thread().id() == me {
                continue;
            }
            if worker.join().is_err() {
                slog::error!(self.log, "nvme: I/O worker panicked");
            }
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.stop();
    }
}

impl AsyncBackend for WorkerPool {
    fn capacity(&self) -> u64 {
        self.capacity
    }

    fn queue_depth(&self) -> u16 {
        MAX_QUEUE_SIZE
    }

    fn parallelism(&self) -> u32 {
        NUM_WORKERS as u32
    }

    fn durable_writes(&self) -> bool {
        self.durable
    }

    fn submit(&self, req: BlockRequest) {
        if let Some(req) = self.shared.push(req) {
            let id = req.id();
            // No worker will ever take it, and its tag stays taken until
            // it completes.
            slog::error!(self.log, "nvme: I/O failed, the workers are gone";
                "queue" => id.queue(), "tag" => id.tag());
            self.sink.complete(&[(id, BlockStatus::Internal)]);
        }
    }

    fn kick(&self) {
        self.shared.wake();
    }

    fn report_at_once(&self, on: bool) {
        self.shared.report_at_once(on);
    }

    fn take_finished(&self) -> Vec<(RequestId, BlockStatus)> {
        self.shared.take_finished()
    }

    fn flush(&self, intent: FlushIntent) -> Result<(), FlushError> {
        vmm_devices::quiesce::sync_file(&self.disk, intent, "nvme")
    }

    fn halt(&self) {
        self.stop();
    }
}

/// Whether `op` only moves data, with no wait on a sync or a discard
/// behind it.
fn is_transfer(op: BlockOp) -> bool {
    matches!(op, BlockOp::Read | BlockOp::Write { fua: false })
}

/// With a deep backlog a worker runs several requests before the
/// report, so they cost one pass through the controller and one
/// interrupt. With a short one each request is reported as it
/// finishes. A request that waits on the store longer than a transfer
/// holds no finished one back, and is reported alone.
///
/// A request the store held up is reported at once, and a standby
/// worker is called for what waits behind it. The request after it is
/// reported alone too, as is the first of a standby worker, so nothing
/// finished waits on a store known to be slow. A standby worker runs
/// while its requests are held up like that, and parks again after one
/// that was not or when none comes.
///
/// What a worker has finished and not reported is in its place in
/// `Shared::finished`, where a drain finds it while the worker waits
/// on the store for the next request of the batch.
fn worker(
    shared: &Shared,
    io: &dyn IoBackend,
    sink: &dyn CompletionSink,
    standby: bool,
    me: usize,
) {
    let mut spare = Vec::with_capacity(BATCH_MAX);
    loop {
        if standby && !shared.park() {
            return;
        }
        let mut handed = None;
        let mut held_up = standby;
        while let Some(first) = handed.take().or_else(|| shared.take(standby)) {
            let batch = if held_up {
                1
            } else {
                batch_for(shared.queued.load(Ordering::Acquire))
            };
            let mut next = Some(first);
            while let Some(req) = next.take() {
                let transfer = is_transfer(req.op());
                if !transfer {
                    shared.report(me, sink, &mut spare);
                }
                let began = Instant::now();
                let done = (req.id(), run(&req, io));
                held_up = began.elapsed() > HELD_UP;
                // The request is done with guest memory before its
                // completion lets the driver have the pages back.
                drop(req);
                let held = shared.finish(me, done);
                if held_up {
                    shared.call_standby();
                } else if transfer && held.is_some_and(|held| held < batch) {
                    next = shared.take_queued();
                }
            }
            let stay = held_up || !standby;
            handed =
                shared.reporting(stay, || shared.report(me, sink, &mut spare));
            if !stay {
                break;
            }
        }
        if !standby {
            return;
        }
    }
}

fn run(req: &BlockRequest, io: &dyn IoBackend) -> BlockStatus {
    // A reset or a Delete Queue since the submission took the pages
    // back. The controller drops whatever this reports.
    if !req.data().is_live() {
        return BlockStatus::DataTransfer;
    }
    let len = req.data().len();
    match req.op() {
        BlockOp::Read => {
            let Ok(iov) = req.data().iovec() else {
                return BlockStatus::DataTransfer;
            };
            match io.read_at(&iov, req.byte_offset()) {
                Ok(n) if n == len => BlockStatus::Success,
                _ => BlockStatus::DataTransfer,
            }
        }
        BlockOp::Write { fua } => {
            let Ok(iov) = req.data().iovec() else {
                return BlockStatus::DataTransfer;
            };
            match io.write_at(&iov, req.byte_offset()) {
                Ok(n) if n == len => {}
                _ => return BlockStatus::DataTransfer,
            }
            if fua && io.sync().is_err() {
                return BlockStatus::Internal;
            }
            BlockStatus::Success
        }
        BlockOp::Flush => match io.sync() {
            Ok(()) => BlockStatus::Success,
            Err(_) => BlockStatus::Internal,
        },
        // The controller offers these only to a backend that takes them.
        BlockOp::Deallocate | BlockOp::WriteZeroes { .. } => {
            BlockStatus::Unsupported
        }
    }
}

#[cfg(test)]
mod tests {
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

        fn write_at(&self, _: &GuestIoVec, _: u64) -> io::Result<usize> {
            Ok(512)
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
            zero: Vec::new(),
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
}
