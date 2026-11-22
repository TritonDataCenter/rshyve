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

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;

use vmm_devices::blkdev::DiskSync;
use vmm_devices::{FlushError, FlushIntent};

use super::backend::{
    AsyncBackend, BackendFactory, BlockOp, BlockRequest, BlockStatus,
    CompletionSink,
};
use super::bits::MAX_QUEUE_SIZE;
use super::io::IoBackend;

/// Matches the C bhyve blockif thread count.
pub(super) const NUM_WORKERS: usize = 8;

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
/// it reports.
///
/// A finished request held for the report keeps its completion from
/// the guest, which pays only when the wait in the queue is already
/// longer: with a backlog of twice what the workers have in hand, each
/// further request in the batch adds less than the queue did.
fn batch_for(queued: usize) -> usize {
    (queued / (2 * NUM_WORKERS) + 1).min(BATCH_MAX)
}

#[derive(Default)]
struct Pending {
    requests: VecDeque<BlockRequest>,
    /// Workers asleep on `Shared::ready`.
    asleep: usize,
    /// Nothing more will be queued.
    stopped: bool,
}

#[derive(Default)]
struct Shared {
    pending: Mutex<Pending>,
    ready: Condvar,
    /// `Pending::requests.len()` and `Pending::asleep`, changed only
    /// under the lock and read without it.
    queued: AtomicUsize,
    asleep: AtomicUsize,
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

    /// The request, back, when the pool has stopped.
    ///
    /// The worker that reports takes the request itself only when
    /// nothing waits in the queue: what waits there is older.
    fn push(&self, req: BlockRequest) -> Result<(), BlockRequest> {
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
            let Some(back) = handed else {
                return Ok(());
            };
            return self.queue(back);
        }
        self.queue(req)
    }

    fn queue(&self, req: BlockRequest) -> Result<(), BlockRequest> {
        let mut pending = self.lock();
        if pending.stopped {
            return Err(req);
        }
        pending.requests.push_back(req);
        self.queued.store(pending.requests.len(), Ordering::Release);
        Ok(())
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

    /// The next request, or `None` once the pool has stopped and the
    /// queue is empty.
    fn take(&self) -> Option<BlockRequest> {
        for _ in 0..SPINS_BEFORE_SLEEP {
            if let Some(req) = self.take_queued() {
                return Some(req);
            }
            std::hint::spin_loop();
        }
        let mut pending = self.lock();
        loop {
            if let Some(req) = self.pop(&mut pending) {
                return Some(req);
            }
            if pending.stopped {
                return None;
            }
            pending.asleep += 1;
            self.asleep.store(pending.asleep, Ordering::Release);
            pending = self.ready.wait(pending).expect("nvme: pool lock");
            pending.asleep -= 1;
            self.asleep.store(pending.asleep, Ordering::Release);
        }
    }

    /// Run `report`, and return the request it submitted to this
    /// thread, if any.
    fn reporting(&self, report: impl FnOnce()) -> Option<BlockRequest> {
        let outer = REPORTING.replace(self.id());
        report();
        REPORTING.set(outer);
        HANDED.take()
    }

    fn stop(&self) {
        self.lock().stopped = true;
        self.ready.notify_all();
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
        let mut workers = Vec::with_capacity(NUM_WORKERS);
        for i in 0..NUM_WORKERS {
            let queue = Arc::clone(&shared);
            let io = Arc::clone(&io);
            let sink = Arc::clone(&sink);
            let started = spawn_worker(i, move || {
                worker(&queue, io.as_ref(), sink.as_ref())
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
        if let Err(req) = self.shared.push(req) {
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
fn worker(shared: &Shared, io: &dyn IoBackend, sink: &dyn CompletionSink) {
    let mut done = Vec::with_capacity(BATCH_MAX);
    let mut handed = None;
    while let Some(first) = handed.take().or_else(|| shared.take()) {
        let batch = batch_for(shared.queued.load(Ordering::Acquire));
        let mut next = Some(first);
        while let Some(req) = next.take() {
            let transfer = is_transfer(req.op());
            if !transfer && !done.is_empty() {
                sink.complete(&done);
                done.clear();
            }
            done.push((req.id(), run(&req, io)));
            // The request is done with guest memory before its
            // completion lets the driver have the pages back.
            drop(req);
            if transfer && done.len() < batch {
                next = shared.take_queued();
            }
        }
        handed = shared.reporting(|| sink.complete(&done));
        done.clear();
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
