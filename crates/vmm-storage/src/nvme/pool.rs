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

/// A request the store took longer than this over waited for a device.
/// A copy of a few blocks from memory takes less.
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
            ready: Condvar::new(),
            called: Condvar::new(),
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
            disk,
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
                    if next.is_some() && held == Some(1) {
                        shared.keep(me);
                    }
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
mod tests;
