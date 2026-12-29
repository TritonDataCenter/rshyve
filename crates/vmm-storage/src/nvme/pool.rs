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
//! Reads can call standby workers when storage is slow. Writes use a
//! per-pool limit based on how much extra work more writers complete.

mod writers;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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

/// Report slow requests promptly, and recruit help for slow reads.
const HELD_UP: Duration = Duration::from_micros(50);

/// How long a standby worker with nothing to run waits for a request
/// before it stands down.
const LINGER: Duration = Duration::from_millis(1);

/// How long a finished request waits for the worker that keeps it back
/// before the pool reports it for that worker. A batch of requests
/// that the store does not hold up takes less.
const KEPT_BACK: Duration = Duration::from_millis(1);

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
    writers: writers::Writers,
    /// Nothing more will be queued.
    stopped: bool,
}

/// Requests that have finished, with what each came to.
type Finished = Vec<(RequestId, BlockStatus)>;

/// When a worker went on to another request with finished ones kept
/// back: microseconds since the pool began, plus one. Zero when it
/// keeps none back, or they were reported for it.
///
/// Alone on its cache line, since its worker writes it for every
/// batch.
#[derive(Default)]
#[repr(align(64))]
struct KeptSince(AtomicU64);

struct Shared {
    pending: Mutex<Pending>,
    /// Target wakeups to workers eligible for the front request.
    ready: [Condvar; ALL_WORKERS],
    write_mask: AtomicUsize,
    writes: AtomicUsize,
    queued: AtomicUsize,
    /// Bit sets of sleeping and parked workers. Modified under the
    /// pending lock, with unlocked hints to avoid taking it for no work.
    asleep: AtomicUsize,
    spare: AtomicUsize,
    /// What each worker has finished and not reported. A worker waits
    /// on the store with its own lock free, so a drain can take what
    /// it holds.
    finished: [Mutex<Finished>; ALL_WORKERS],
    kept_since: [KeptSince; ALL_WORKERS],
    began: Instant,
    /// The thread that reports what is kept back too long sleeps on
    /// `late`, with no worker keeping anything back.
    late: Condvar,
    late_idle: AtomicBool,
    /// The `report_at_once` calls in force.
    at_once: AtomicUsize,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            pending: Mutex::default(),
            ready: std::array::from_fn(|_| Condvar::new()),
            write_mask: AtomicUsize::new(first_workers(writers::MIN)),
            writes: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            asleep: AtomicUsize::new(0),
            spare: AtomicUsize::new(0),
            finished: std::array::from_fn(|_| Mutex::default()),
            kept_since: std::array::from_fn(|_| KeptSince::default()),
            began: Instant::now(),
            late: Condvar::new(),
            late_idle: AtomicBool::new(false),
            at_once: AtomicUsize::new(0),
        }
    }
}

thread_local! {
    /// Pool and worker ID during completion reporting. Pool zero
    /// means this thread cannot accept a direct handoff.
    // Some clippy releases flag a `const` initializer as not const.
    #[allow(clippy::missing_const_for_thread_local)]
    static REPORTING: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// The request submitted to this thread during that report.
    #[allow(clippy::missing_const_for_thread_local)]
    static HANDED: RefCell<Option<BlockRequest>> = const { RefCell::new(None) };
}

/// A bit per worker. The lowest IDs are always the primary workers.
fn first_workers(count: usize) -> usize {
    usize::MAX >> (usize::BITS as usize - count)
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
        let (pool, me) = REPORTING.get();
        if pool == self.id()
            && self.eligible(&req) & (1 << me) != 0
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

    /// Worker IDs below the limit may write. Lowering it leaves
    /// already dispatched requests alone, including their FUA sync.
    fn eligible(&self, req: &BlockRequest) -> usize {
        if matches!(req.op(), BlockOp::Write { .. }) {
            self.write_mask.load(Ordering::Relaxed)
        } else {
            usize::MAX
        }
    }

    fn sample_write(&self, elapsed: Duration) {
        if !self
            .writes
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(writers::SAMPLE)
        {
            return;
        }
        let mut pending = self.lock();
        let backlog = pending
            .requests
            .front()
            .is_some_and(|r| matches!(r.op(), BlockOp::Write { .. }));
        let limit = pending.writers.sample(Instant::now(), elapsed, backlog);
        let mask = first_workers(limit);
        let old = self.write_mask.load(Ordering::Relaxed);
        if mask != old {
            self.write_mask.store(mask, Ordering::Relaxed);
            if mask > old {
                self.wake_locked(&pending);
            }
        }
    }

    /// Wake a sleeping worker for each request that waits.
    fn wake(&self) {
        if self.asleep.load(Ordering::Acquire) != 0 {
            self.wake_locked(&self.lock());
        }
    }

    fn wake_locked(&self, pending: &Pending) {
        let Some(front) = pending.requests.front() else {
            return;
        };
        let mut mask =
            self.asleep.load(Ordering::Relaxed) & self.eligible(front);
        for _ in 0..pending.requests.len() {
            if mask == 0 {
                break;
            }
            let me = mask.trailing_zeros() as usize;
            self.asleep.fetch_and(!(1 << me), Ordering::Release);
            self.ready[me].notify_one();
            mask &= mask - 1;
        }
    }

    fn pop(&self, pending: &mut Pending, me: usize) -> Option<BlockRequest> {
        if self.eligible(pending.requests.front()?) & (1 << me) == 0 {
            return None;
        }
        let req = pending.requests.pop_front()?;
        self.queued.store(pending.requests.len(), Ordering::Release);
        // A write at the head may have kept readers asleep. Wake
        // them as soon as the next operation can use the whole pool.
        if matches!(req.op(), BlockOp::Write { .. })
            && pending
                .requests
                .front()
                .is_some_and(|next| !matches!(next.op(), BlockOp::Write { .. }))
        {
            self.wake_locked(pending);
        }
        Some(req)
    }

    /// A request that already waits, if there is one.
    fn take_queued(&self, me: usize) -> Option<BlockRequest> {
        if self.queued.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.pop(&mut self.lock(), me)
    }

    /// The next request. `None` once the pool has stopped and the
    /// queue is empty, and for a standby worker also when none came
    /// within `LINGER`.
    fn take(&self, standby: bool, me: usize) -> Option<BlockRequest> {
        for _ in 0..SPINS_BEFORE_SLEEP {
            if let Some(req) = self.take_queued(me) {
                return Some(req);
            }
            if self.queued.load(Ordering::Relaxed) != 0 {
                break;
            }
            std::hint::spin_loop();
        }
        let until = standby.then(|| Instant::now() + LINGER);
        let mut pending = self.lock();
        loop {
            if let Some(req) = self.pop(&mut pending, me) {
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
            self.asleep.fetch_or(1 << me, Ordering::Release);
            pending = match left {
                Some(left) => {
                    self.ready[me]
                        .wait_timeout(pending, left)
                        .expect("nvme: pool lock")
                        .0
                }
                None => self.ready[me].wait(pending).expect("nvme: pool lock"),
            };
            self.asleep.fetch_and(!(1 << me), Ordering::Release);
        }
    }

    /// Start a standby worker when one is parked and a request waits.
    fn call_standby(&self, write: bool) {
        let candidates = if write {
            self.write_mask.load(Ordering::Relaxed)
        } else {
            usize::MAX
        };
        if self.queued.load(Ordering::Acquire) == 0
            || self.spare.load(Ordering::Acquire) & candidates == 0
        {
            return;
        }
        let pending = self.lock();
        let Some(front) = pending.requests.front() else {
            return;
        };
        let mask = self.spare.load(Ordering::Relaxed) & self.eligible(front);
        if mask != 0 {
            let me = mask.trailing_zeros() as usize;
            self.spare.fetch_and(!(1 << me), Ordering::Release);
            self.ready[me].notify_one();
        }
    }

    /// Sleep until called. False once the pool has stopped.
    fn park(&self, me: usize) -> bool {
        let mut pending = self.lock();
        let bit = 1 << me;
        self.spare.fetch_or(bit, Ordering::Release);
        while self.spare.load(Ordering::Relaxed) & bit != 0 && !pending.stopped
        {
            pending = self.ready[me].wait(pending).expect("nvme: pool lock");
        }
        !pending.stopped
    }

    /// Run `report`, and return the request it submitted to this
    /// thread, if any. A thread that will not `stay` is submitted none.
    fn reporting(
        &self,
        stay: bool,
        me: usize,
        report: impl FnOnce(),
    ) -> Option<BlockRequest> {
        if !stay {
            report();
            return None;
        }
        let outer = REPORTING.replace((self.id(), me));
        report();
        REPORTING.set(outer);
        HANDED.take()
    }

    fn stop(&self) {
        self.lock().stopped = true;
        for ready in &self.ready {
            ready.notify_one();
        }
        self.late.notify_all();
    }

    fn micros(&self, at: Instant) -> u64 {
        let since = at.saturating_duration_since(self.began).as_micros();
        u64::try_from(since).unwrap_or(u64::MAX - 1) + 1
    }

    /// `worker` goes on to another request with finished ones kept
    /// back.
    fn keep(&self, worker: usize) {
        self.kept_since[worker]
            .0
            .store(self.micros(Instant::now()), Ordering::SeqCst);
        if self.late_idle.load(Ordering::SeqCst) {
            // The late thread holds the lock from its look at the
            // times until it sleeps, so this wake finds it asleep.
            drop(self.lock());
            self.late.notify_one();
        }
    }

    /// When the first of what the workers keep back is overdue.
    fn kept_due(&self) -> Option<Instant> {
        self.kept_since
            .iter()
            .map(|since| since.0.load(Ordering::SeqCst))
            .filter(|&since| since != 0)
            .min()
            .map(|since| {
                self.began + Duration::from_micros(since - 1) + KEPT_BACK
            })
    }

    /// What workers have kept back for longer than [`KEPT_BACK`].
    fn take_overdue(&self, now: Instant) -> Finished {
        let now = self.micros(now);
        let limit = KEPT_BACK.as_micros() as u64;
        let mut overdue = Vec::new();
        for (worker, since) in self.kept_since.iter().enumerate() {
            let at = since.0.load(Ordering::SeqCst);
            if at == 0 || now.saturating_sub(at) < limit {
                continue;
            }
            let mut held = self.finished(worker);
            // A worker that reported those and has begun to keep
            // others back stored a later time, and they have theirs.
            if since
                .0
                .compare_exchange(at, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                overdue.append(&mut held);
            }
        }
        overdue
    }

    /// Report what a worker keeps back for too long, until the pool
    /// stops. This thread never waits on the store, so a finished
    /// request does not wait on one the store holds up.
    fn report_late(&self, sink: &dyn CompletionSink) {
        let mut pending = self.lock();
        while !pending.stopped {
            let Some(due) = self.kept_due() else {
                // A worker stores its time and then reads this flag,
                // so one of the two sees the other.
                self.late_idle.store(true, Ordering::SeqCst);
                if self.kept_due().is_none() {
                    pending = self.late.wait(pending).expect("nvme: pool lock");
                }
                self.late_idle.store(false, Ordering::SeqCst);
                continue;
            };
            let left = due.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                pending = self
                    .late
                    .wait_timeout(pending, left)
                    .expect("nvme: pool lock")
                    .0;
                continue;
            }
            // The report takes the controller lock, which a thread
            // that submits holds while it takes this one.
            drop(pending);
            let overdue = self.take_overdue(Instant::now());
            if !overdue.is_empty() {
                sink.complete(&overdue);
            }
            pending = self.lock();
        }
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
        let kept = &self.kept_since[worker].0;
        if kept.load(Ordering::Relaxed) != 0 {
            kept.store(0, Ordering::SeqCst);
        }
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
    /// `None` once a halt closed it. Dropped after the workers stop, so a
    /// zvol write cache is turned back off only once nothing writes
    /// through it.
    disk: Mutex<Option<Arc<DiskSync>>>,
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
        let mut workers = Vec::with_capacity(ALL_WORKERS);
        for i in 0..ALL_WORKERS {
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
                    Self::unwind(&shared, workers, &log);
                    slog::error!(log, "nvme: an I/O worker did not start";
                        "error" => %e);
                    return Err(e);
                }
            }
        }

        let (queue, late) = (Arc::clone(&shared), Arc::clone(&sink));
        let started = thread::Builder::new()
            .name("nvme-io-late".into())
            .spawn(move || queue.report_late(late.as_ref()));
        match started {
            Ok(handle) => workers.push(handle),
            Err(e) => {
                Self::unwind(&shared, workers, &log);
                slog::error!(log, "nvme: the late report thread did not start";
                    "error" => %e);
                return Err(e);
            }
        }

        Ok(Self {
            shared,
            workers: Mutex::new(workers),
            disk: Mutex::new(Some(disk)),
            capacity,
            durable,
            sink,
            log,
        })
    }

    /// Stop the threads of a pool that did not finish starting.
    fn unwind(
        shared: &Shared,
        started: Vec<thread::JoinHandle<()>>,
        log: &slog::Logger,
    ) {
        shared.stop();
        for handle in started {
            if handle.join().is_err() {
                slog::error!(log, "nvme: I/O worker panicked");
            }
        }
    }

    fn disk(&self) -> MutexGuard<'_, Option<Arc<DiskSync>>> {
        self.disk.lock().expect("nvme: pool disk lock")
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
        // Out of the lock: a sync can take seconds.
        let disk = self.disk().clone();
        match disk {
            Some(disk) => {
                vmm_devices::quiesce::sync_file(&disk, intent, "nvme")
            }
            None => Ok(()),
        }
    }

    /// Closes the store too: at a VM stop the process ends without
    /// dropping the controller.
    fn halt(&self) {
        self.stop();
        let disk = self.disk().take();
        // Out of the lock: this can be the last reference, and its drop
        // makes ioctls.
        drop(disk);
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
/// Slow requests recruit a standby for the backlog and force a
/// prompt report. Writes can also recruit up to the current writer
/// limit on a fast store. A standby parks again after a quick read
/// or a millisecond without work.
///
/// What a worker has finished and not reported is in its place in
/// `Shared::finished`, where a drain finds it while the worker waits
/// on the store for the next request of the batch, and where
/// [`Shared::report_late`] finds it after [`KEPT_BACK`].
fn worker(
    shared: &Shared,
    io: &dyn IoBackend,
    sink: &dyn CompletionSink,
    standby: bool,
    me: usize,
) {
    let mut spare = Vec::with_capacity(BATCH_MAX);
    loop {
        if standby && !shared.park(me) {
            return;
        }
        let mut handed = None;
        let mut held_up = standby;
        while let Some(first) =
            handed.take().or_else(|| shared.take(standby, me))
        {
            let batch = if held_up {
                1
            } else {
                batch_for(shared.queued.load(Ordering::Acquire))
            };
            let mut next = Some(first);
            let mut write = false;
            while let Some(req) = next.take() {
                let transfer = is_transfer(req.op());
                write = matches!(req.op(), BlockOp::Write { .. });
                if !transfer {
                    shared.report(me, sink, &mut spare);
                }
                let began = Instant::now();
                let done = (req.id(), run(&req, io));
                let elapsed = began.elapsed();
                held_up = elapsed > HELD_UP;
                if write && done.1 == BlockStatus::Success {
                    shared.sample_write(elapsed);
                }
                // The request is done with guest memory before its
                // completion lets the driver have the pages back.
                drop(req);
                let held = shared.finish(me, done);
                if held_up || write {
                    shared.call_standby(write);
                }
                if !held_up && transfer && held.is_some_and(|held| held < batch)
                {
                    next = shared.take_queued(me);
                    if next.is_some() && held == Some(1) {
                        shared.keep(me);
                    }
                }
            }
            let stay = !standby
                || held_up
                || (write
                    && shared.write_mask.load(Ordering::Relaxed) & (1 << me)
                        != 0);
            handed = shared
                .reporting(stay, me, || shared.report(me, sink, &mut spare));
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
        BlockOp::Deallocate => match io.discard(req.ranges()) {
            Ok(()) => BlockStatus::Success,
            Err(_) => BlockStatus::Internal,
        },
        BlockOp::WriteZeroes { .. } => BlockStatus::Unsupported,
    }
}
#[cfg(test)]
mod tests;
