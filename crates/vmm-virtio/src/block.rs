// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! VirtIO block device.
//!
//! One invariant holds the design together: a backing-store operation
//! owns only host memory, and every guest-memory access needs
//! permission for the ring generation it was authorised under, held
//! until that access finishes. So a reset closes admission, ends every
//! generation, waits for the short guest-access sections, and returns.
//! It never waits for the disk. A driver that programs one ring again
//! retires that ring's generation alone.
//!
//! Requests that reach the disk run on worker threads. Only the ones
//! that touch guest memory alone, such as GET_ID, run inline on the
//! vCPU.
//!
//! All completions go through `VirtioCompletion`, one Mutex-protected
//! used ring writer. Separate write indexes on the inline and async
//! paths corrupt the used index.

use std::fs::File;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use vmm_devices::blkdev::{BackingDisk, DiskOptions, DiskSync};
use vmm_devices::lifecycle::{
    BackingAttach, BlockMigrateState, DeviceStateError, IndicatedState,
    Indicator, VirtioDeviceMigrateState, BLOCK_KIND,
};
use vmm_devices::{FlushError, FlushIntent, Lifecycle, QuiesceGate};

use vmm_core::mem::PhysMap;

#[usdt::provider(provider = "vmm")]
mod probes {
    fn vioblk_notify(queue_idx: u16, num_requests: u32) {}
    fn vioblk_inline(head: u16, rtype: u32, sector: u64) {}
    fn vioblk_dispatch(head: u16, rtype: u32, sector: u64) {}
    fn vioblk_complete(head: u16, status: u8) {}
    fn vioblk_reset_drain(queue_idx: u32, generation: u64) {}
}

use super::bits;
use super::queue::{ChainBuf, Take, VirtQueue, VirtioCompletion};
use super::{Handoff, VirtioDevice};

mod access;
mod budget;
mod discard;
mod ident;
mod io;
#[cfg(test)]
mod tests;
mod worker;

use crate::access::{GuestAccess, RingTag, Session};
use crate::pci::intr::{BackendIntr, IntrSlot};
use crate::pci::notify::{BackendKick, KickSlot};
use access::BackendBarrier;
use budget::{Budget, Charge, PauseGrace};
use io::{parse_header, write_status, ReqLimits};
use worker::{
    blk_io_worker, needs_backend, BlkIoRequest, WorkerCtx, WorkerMsg,
};

pub use ident::BlockId;

/// Default I/O workers for a single-queue virtio-blk device.
///
/// This matches the propolis-server default. bhyve's 16 workers are one
/// pool for all disks. These workers are per disk, as in propolis. Eight
/// give deep queues enough parallel syscalls without contention on the
/// `VirtioCompletion` mutex.
const NUM_WORKERS: usize = 8;
/// Block config size from `capacity` through `write_zeroes_may_unmap`
/// (VirtIO 1.3 §5.2.4). It must match the `cfg_read` buffer, or the
/// Linux modern driver's `BUG_ON(offset + len > device_len)` fires.
pub const BLK_CONFIG_SIZE_EXT: u16 = 60;
const BLK_REQ_HEADER_SIZE: usize = 16;

/// Maximum size of any single segment (128K).
const SIZE_MAX: u32 = 128 * 1024;
/// Maximum number of segments in a single request.
const SEG_MAX: u32 = 126;
/// VirtIO block device serial ID length.
const VIRTIO_BLK_ID_BYTES: usize = 20;

#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct VirtioBlkReqHdr {
    rtype: u32,
    _reserved: u32,
    sector: u64,
}

#[derive(Debug, Clone)]
pub struct VirtioBlockOpts {
    pub disk: DiskOptions,
    pub sector_size: u32,
    /// Number of virtqueues. `None` means "caller decides" (typically
    /// `min(num_vcpus, 4)`). Capped at 8: a zvol has one SPA sync
    /// pipeline, so more queues add worker threads and no throughput.
    pub num_queues: Option<u16>,
    /// C bhyve's `ser=`: the device ID in place of the one made from
    /// the backing path.
    pub serial: Option<String>,
}

impl Default for VirtioBlockOpts {
    fn default() -> Self {
        Self {
            disk: DiskOptions::default(),
            sector_size: 512,
            num_queues: None,
            serial: None,
        }
    }
}

/// Backing-store properties a request is checked against. Copied into
/// each I/O worker so a request can be bounded without the device handle.
#[derive(Debug, Clone, Copy)]
struct DiskLimits {
    capacity: u64,
    read_only: bool,
    can_discard: bool,
}

/// A request taken from a ring: its head, header, chain and budget,
/// and the worker it goes to.
type Request = (u16, VirtioBlkReqHdr, Vec<ChainBuf>, Charge, usize);

/// Requests taken from one ring and not yet handed to a worker.
struct Taken<'a> {
    dev: &'a VirtioBlock,
    _admission: vmm_devices::quiesce::Admission<'a>,
    tag: RingTag,
    completion: Arc<VirtioCompletion>,
    requests: Vec<Request>,
}

impl Taken<'_> {
    fn dispatch(self) {
        #[cfg(test)]
        worker::run_park(&self.dev.ctx.parks.before_dispatch);
        for (head, header, chain, charge, worker) in self.requests {
            self.dev.dispatch(
                self.tag,
                &self.completion,
                head,
                &header,
                chain,
                charge,
                worker,
            );
        }
    }
}

/// VirtIO block device.
pub struct VirtioBlock {
    capacity: u64,
    sector_size: u32,
    read_only: bool,
    can_discard: bool,
    num_queues: u16,
    /// What GET_ID answers.
    id: Mutex<BlockId>,
    /// Feature bits the driver accepted. They set which request limits
    /// apply.
    features: AtomicU64,
    /// Number of I/O worker threads per queue.
    workers_per_queue: usize,
    /// Per-worker I/O sender channels (flat: queue_idx * workers_per_queue + worker_idx).
    io_txs: Arc<[mpsc::Sender<WorkerMsg>]>,
    /// Taken and joined by the halt, which holds the lock to its end.
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
    /// Per-queue round-robin counter for dispatching to workers.
    next_worker: Vec<AtomicUsize>,
    physmap: Arc<PhysMap>,
    /// The transport interrupt path, installed after the transport
    /// exists.
    interrupt: Arc<IntrSlot>,
    /// Per-queue completion handlers, created on first notification.
    completions: Mutex<Vec<Option<Arc<VirtioCompletion>>>>,
    /// The backing store. Shared with every worker, so the descriptor
    /// outlives a device that is dropped while a syscall is running.
    /// A worker holding a bare fd number would resume against whatever
    /// the host reopened on it.
    disk: Arc<BackingDisk>,
    /// Lifecycle state indicator.
    indicator: Indicator,
    gate: Arc<QuiesceGate>,
    pause_grace: PauseGrace,
    /// Shared with every I/O worker.
    ctx: WorkerCtx,
}

impl VirtioBlock {
    fn pause_for(&self, grace: Duration) {
        self.indicator.pause();
        self.gate.pause_with_grace(grace);
    }

    /// Send every worker away and wait until it has gone.
    ///
    /// A worker first runs what was queued to it. One still in a call to
    /// the disk holds this up, and teardown stops waiting on a halt that
    /// takes too long.
    fn stop_workers(&self, workers: &mut Vec<thread::JoinHandle<()>>) {
        self.gate.retire();
        for tx in self.io_txs.iter() {
            // A worker that has gone needs no telling.
            let _ = tx.send(WorkerMsg::Stop);
        }
        for worker in workers.drain(..) {
            // A panic ends the process in the release profile.
            let _ = worker.join();
        }
    }

    /// Install the transport interrupt path once the transport exists.
    pub fn install_interrupt(&self, intr: Arc<BackendIntr>) {
        self.interrupt.install(intr);
    }

    /// Install the path a worker drains a starved ring through, once
    /// the transport exists.
    pub fn install_kick(&self, kick: Arc<BackendKick>) {
        self.ctx.kick.install(kick);
    }

    /// Write cache warnings go to a discarding logger. Use
    /// [`new_with_logger`](Self::new_with_logger) to see them.
    ///
    /// A device over a bare file has no path, so without a `serial` its
    /// ID is the one C bhyve would make from an empty path.
    pub fn new(
        file: File,
        opts: &VirtioBlockOpts,
        physmap: Arc<PhysMap>,
        num_queues: u16,
    ) -> std::io::Result<Self> {
        Self::new_with_logger(
            file,
            opts,
            physmap,
            num_queues,
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
    }

    pub fn new_with_logger(
        file: File,
        opts: &VirtioBlockOpts,
        physmap: Arc<PhysMap>,
        num_queues: u16,
        log: &slog::Logger,
    ) -> std::io::Result<Self> {
        Self::with_budget(
            file,
            opts,
            physmap,
            num_queues,
            budget::INFLIGHT_BYTES,
            PauseGrace::DEFAULT,
            log,
        )
    }

    /// A device over `disk`, which a migration destination opens only
    /// at [`Lifecycle::attach_backing`], answering GET_ID with `id`.
    pub fn with_disk(
        disk: BackingDisk,
        opts: &VirtioBlockOpts,
        id: BlockId,
        physmap: Arc<PhysMap>,
        num_queues: u16,
    ) -> std::io::Result<Self> {
        Self::build(
            disk,
            opts,
            id,
            physmap,
            num_queues,
            budget::INFLIGHT_BYTES,
            PauseGrace::DEFAULT,
        )
    }

    fn with_budget(
        file: File,
        opts: &VirtioBlockOpts,
        physmap: Arc<PhysMap>,
        num_queues: u16,
        inflight_bytes: u64,
        pause_grace: PauseGrace,
        log: &slog::Logger,
    ) -> std::io::Result<Self> {
        // Turns a zvol's write cache on before any I/O, so first guest
        // writes already hit the fast path.
        let disk = DiskSync::new(Arc::new(file), opts.disk, log)?;
        let disk = BackingDisk::from_disk(Arc::new(disk), log)?;
        let id =
            BlockId::bhyve(opts.serial.as_deref(), std::path::Path::new(""));
        Self::build(
            disk,
            opts,
            id,
            physmap,
            num_queues,
            inflight_bytes,
            pause_grace,
        )
    }

    fn build(
        disk: BackingDisk,
        opts: &VirtioBlockOpts,
        id: BlockId,
        physmap: Arc<PhysMap>,
        num_queues: u16,
        inflight_bytes: u64,
        pause_grace: PauseGrace,
    ) -> std::io::Result<Self> {
        if num_queues > budget::MAX_QUEUES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "virtio-blk takes at most {} queues",
                    budget::MAX_QUEUES
                ),
            ));
        }
        // VirtIO 1.3 sec 5.2.4: capacity is in 512-byte sectors
        // whatever `blk_size` is, and sec 5.2.6 puts the request
        // sector in the same units. `sector_size` is the logical block
        // size the guest is told to align to, not the unit of either.
        let capacity = disk.capacity() / bits::SECTOR_SIZE;
        let read_only = disk.read_only();
        if opts.disk.read_only != read_only
            || (opts.disk.nodelete && disk.can_discard())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "virtio-blk options disagree with backing disk policy",
            ));
        }
        let disk = Arc::new(disk);

        let limits = DiskLimits {
            capacity,
            read_only,
            can_discard: disk.can_discard(),
        };
        let workers_per_queue = if num_queues <= 1 { NUM_WORKERS } else { 2 };
        let total_workers = num_queues as usize * workers_per_queue;
        let gate = Arc::new(QuiesceGate::new(total_workers));
        let ctx = WorkerCtx {
            physmap: Arc::clone(&physmap),
            gate: Arc::clone(&gate),
            access: Arc::new(GuestAccess::new(num_queues as usize)),
            backend: Arc::new(BackendBarrier::new()),
            budget: Budget::new(inflight_bytes),
            kick: Arc::new(KickSlot::new()),
            slot: 0,
            #[cfg(test)]
            parks: Arc::new(worker::WorkerParks::default()),
        };
        let mut io_txs = Vec::with_capacity(total_workers);
        let mut workers = Vec::with_capacity(total_workers);
        let mut next_worker = Vec::with_capacity(num_queues as usize);

        for q in 0..num_queues {
            for i in 0..workers_per_queue {
                let (tx, rx) = mpsc::channel::<WorkerMsg>();
                let mut ctx = ctx.clone();
                ctx.slot = i;
                let disk = Arc::clone(&disk);

                let worker = thread::Builder::new()
                    .name(format!("virtio-blk-q{q}-io-{i}"))
                    .spawn(move || {
                        blk_io_worker(rx, disk, limits, ctx);
                    })
                    .expect("failed to spawn virtio-blk I/O worker");

                workers.push(worker);
                io_txs.push(tx);
            }
            next_worker.push(AtomicUsize::new(0));
        }

        let io_txs: Arc<[mpsc::Sender<WorkerMsg>]> = io_txs.into();
        // Weak, because the workers hold the gate: an owning reference
        // would keep their channels open after the device is gone.
        let wake = Arc::downgrade(&io_txs);
        gate.on_hold(move || {
            if let Some(txs) = wake.upgrade() {
                for tx in txs.iter() {
                    // A worker that has gone needs no wake.
                    let _ = tx.send(WorkerMsg::Wake);
                }
            }
        });

        let completions = (0..num_queues as usize).map(|_| None).collect();

        Ok(Self {
            capacity,
            sector_size: opts.sector_size,
            read_only,
            can_discard: limits.can_discard,
            num_queues,
            id: Mutex::new(id),
            features: AtomicU64::new(0),
            workers_per_queue,
            io_txs,
            workers: Mutex::new(workers),
            next_worker,
            physmap,
            interrupt: Arc::new(IntrSlot::new()),
            completions: Mutex::new(completions),
            disk,
            indicator: Indicator::new(),
            gate,
            pause_grace,
            ctx,
        })
    }

    pub fn num_queues(&self) -> u16 {
        self.num_queues
    }

    pub fn config_size(&self) -> u16 {
        BLK_CONFIG_SIZE_EXT
    }

    /// What GET_ID answers.
    fn device_id(&self) -> [u8; VIRTIO_BLK_ID_BYTES] {
        self.id.lock().expect("block id lock").0
    }

    /// Return the queue's `VirtioCompletion`, and create it on first
    /// use.
    ///
    /// The caller's permission covers the used-index read here and the
    /// session stamped on the handler. A reset refuses permission for
    /// its whole duration, so neither can reach the slot the next
    /// driver finds.
    fn get_completion(
        &self,
        access: &Session<'_>,
        queue_idx: u16,
        queue: &VirtQueue,
    ) -> Arc<VirtioCompletion> {
        let mut slots = self.completions.lock().expect("completion lock");
        let idx = queue_idx as usize;
        if idx < slots.len() {
            if let Some(ref c) = slots[idx] {
                return Arc::clone(c);
            }
        }

        let intr = Arc::clone(&self.interrupt);
        // The handler carries the ring it belongs to. MSI-X gives each
        // virtqueue its own vector, and the guest driver only looks at
        // the ring that vector names, so a completion raised on any
        // other index is never collected.
        let interrupt_fn = move |session| {
            intr.raise(session, queue_idx);
        };

        let c = VirtioCompletion::new(
            queue,
            Arc::clone(&self.physmap),
            access.intr(),
            interrupt_fn,
        );
        // Force an interrupt for the first 32 completions. After a
        // migration, EVENT_IDX suppression can otherwise hide
        // completions from the guest and stall its disk I/O.
        c.set_force_interrupt(32);
        if idx < slots.len() {
            slots[idx] = Some(Arc::clone(&c));
        }
        c
    }

    /// End the generations that own the retired rings, wait for the
    /// guest-memory sections still inside them, and drop their
    /// used-ring writers.
    ///
    /// `queue` names the one ring a driver programmed again, or is
    /// `None` for a device reset. A reprogrammed queue ends only its own
    /// generation and writer. A request in flight on another queue
    /// names a ring the driver still owns, and discarding it leaves
    /// that request unanswered forever.
    ///
    /// Admission closes for every queue before the wait. A section
    /// refused before it takes the lock never queues on it.
    /// `std::sync::RwLock` gives the writer no priority, and the guest
    /// controls how much stale work waits, so the guest must not be
    /// able to starve this.
    ///
    /// This does not wait for the disk. A backend operation owns only
    /// host memory, so it is retired and finishes into buffers the next
    /// generation discards. The wait covers bounded copies and ring
    /// walks, so a vCPU can run it.
    fn retire_rings(&self, queue: Option<u16>) {
        match queue {
            Some(idx) => {
                let generation = self.ctx.access.close_queue(idx);
                probes::vioblk_reset_drain!(|| (u32::from(idx), generation));
            }
            None => {
                self.ctx.access.close_all();
                probes::vioblk_reset_drain!(|| (u32::MAX, 0));
            }
        }
        self.ctx.backend.retire();
        self.ctx.access.drain();

        {
            let mut slots = self.completions.lock().expect("lock");
            match queue {
                Some(idx) => {
                    if let Some(slot) = slots.get_mut(usize::from(idx)) {
                        *slot = None;
                    }
                }
                None => {
                    for slot in slots.iter_mut() {
                        *slot = None;
                    }
                }
            }
        }
        self.ctx.access.reopen(
            self.interrupt.next_session(self.ctx.access.intr_session()),
        );
    }

    /// On refusal the status byte is written and the used length the
    /// guest is owed is returned. A refused head still goes back on the
    /// used ring: `pop_avail` has already taken it out of the available
    /// ring, and virtio-blk has no abort path to recover it.
    fn check_request(
        &self,
        chain: &[ChainBuf],
        physmap: &PhysMap,
    ) -> Result<(VirtioBlkReqHdr, usize), u32> {
        let refuse = |chain: &[ChainBuf]| {
            write_status(physmap, chain, bits::VIRTIO_BLK_S_IOERR)
        };
        if chain.len() < 2 {
            return Err(refuse(chain));
        }
        let Some(header) = parse_header(chain, physmap) else {
            return Err(refuse(chain));
        };
        // Segment count and segment size are the guest's to pick, so
        // the advertised limits hold only where they are checked.
        let limits =
            ReqLimits::negotiated(self.features.load(Ordering::Acquire));
        let Some(data_bytes) = io::span(chain, &limits) else {
            return Err(refuse(chain));
        };

        if header.rtype == bits::VIRTIO_BLK_T_IN
            || header.rtype == bits::VIRTIO_BLK_T_OUT
        {
            // A request with no data buffer would pass the sector range
            // check whatever sector it named, because 0 + 0 is never
            // past the capacity.
            if data_bytes == 0 {
                return Err(refuse(chain));
            }
            let sectors_needed =
                (data_bytes as u64).div_ceil(bits::SECTOR_SIZE);
            if header
                .sector
                .checked_add(sectors_needed)
                .is_none_or(|end| end > self.capacity)
            {
                return Err(refuse(chain));
            }
        }
        Ok((header, data_bytes))
    }

    /// Run a request that touches guest memory and nothing else.
    ///
    /// Returns (status, used_ring_len).
    fn local_request(
        &self,
        header: &VirtioBlkReqHdr,
        chain: &[ChainBuf],
        physmap: &PhysMap,
    ) -> (u8, u32) {
        match header.rtype {
            bits::VIRTIO_BLK_T_GET_ID => {
                // The data segment is the chain without its header and
                // status byte, the same span `io::fold` and
                // `discard::read_payload` use. The ID must not go into
                // the status descriptor: the used length would count
                // that byte twice, and `write_status` would overwrite
                // the first byte of the ID.
                let Some(data) = chain
                    .len()
                    .checked_sub(1)
                    .and_then(|end| chain.get(1..end))
                else {
                    return (bits::VIRTIO_BLK_S_IOERR, 1);
                };
                let id = self.device_id();
                for buf in data {
                    let ChainBuf::Writable { addr, len } = buf else {
                        continue;
                    };
                    // A driver may pad the chain, so an empty buffer is
                    // not the answer's buffer.
                    let n = (*len as usize).min(VIRTIO_BLK_ID_BYTES);
                    if n == 0 {
                        continue;
                    }
                    // Report a used length only for bytes the device
                    // wrote. Otherwise the guest reads stale buffer
                    // contents as the device ID.
                    let wrote = physmap
                        .lookup(*addr, n)
                        .is_some_and(|sub| sub.write_bytes(&id[..n]).is_ok());
                    return if wrote {
                        (bits::VIRTIO_BLK_S_OK, n as u32 + 1)
                    } else {
                        (bits::VIRTIO_BLK_S_IOERR, 1)
                    };
                }
                (bits::VIRTIO_BLK_S_IOERR, 1)
            }
            _ => (bits::VIRTIO_BLK_S_UNSUPP, 1),
        }
    }

    /// Hand a request to the worker `take_queue` chose for it.
    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &self,
        tag: RingTag,
        completion: &Arc<VirtioCompletion>,
        head: u16,
        header: &VirtioBlkReqHdr,
        chain: Vec<ChainBuf>,
        charge: Charge,
        worker: usize,
    ) {
        probes::vioblk_dispatch!(|| (head, header.rtype, header.sector));
        let base = usize::from(tag.queue_idx()) * self.workers_per_queue;
        // A closed channel means the worker is gone during shutdown.
        // The request carries its ring, so nothing else has to undo.
        if let Some(tx) = self.io_txs.get(base + worker) {
            let _ = tx.send(WorkerMsg::Io(BlkIoRequest {
                rtype: header.rtype,
                sector: header.sector,
                chain,
                head,
                completion: Arc::clone(completion),
                tag,
                charge,
            }));
        }
    }

    /// Take what the ring holds, answer what needs no worker, and
    /// return the rest for [`Taken::dispatch`].
    ///
    /// ALL used ring writes go through VirtioCompletion, never through
    /// VirtQueue::push_used(). Two paths tracking the used index
    /// independently make it diverge.
    ///
    /// The whole body runs under one guest-access session and makes no
    /// backing-store call, so a reset waiting for it waits for ring
    /// walks and short memory copies, bounded by the queue size.
    fn take_queue<'a>(
        &'a self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> (bool, Option<Taken<'a>>) {
        let queue = match queues.get_mut(queue_idx as usize) {
            Some(q) => q,
            None => return (false, None),
        };
        // The chains stay in the ring; the resume after the attach
        // kicks every queue.
        if !self.disk.is_attached() {
            return (false, None);
        }

        // Held until the hand-off to a worker. A pause waits for it,
        // so it never sees parked workers with a request still on the
        // way.
        let Some(admission) = self.gate.admit() else {
            return (false, None);
        };

        let Some(session) = self.ctx.access.enter_current(queue_idx) else {
            // A retirement owns the ring. Its queue state goes with it.
            return (false, None);
        };
        let completion = self.get_completion(&session, queue_idx, queue);
        let tag = session.tag();

        // Bound the work retained by one notification to the queue size.
        let max_requests = usize::from(queue.size());
        let mut requests: Vec<Request> = Vec::new();
        // Results already finished, published together at the end.
        let mut finished: Vec<(u16, u32)> = Vec::new();

        let flow = completion.flow();
        let mut on_head = |queue: &mut VirtQueue, head: u16| -> Take {
            let chain = match queue.collect_chain(physmap, head) {
                Some(c) => c,
                None => {
                    // `pop_avail` already took this head out of the
                    // available ring, so it has to go back on the
                    // used ring. Dropping it burns the descriptor
                    // for the life of the device: the block layer
                    // has no abort path for virtio-blk.
                    finished.push((head, 0));
                    return Take::Keep;
                }
            };

            let (header, span) = match self.check_request(&chain, physmap) {
                Ok(checked) => checked,
                Err(len) => {
                    finished.push((head, len));
                    return Take::Keep;
                }
            };

            if needs_backend(header.rtype) {
                // Out of budget, the chain stays in the ring. The
                // completion that frees budget kicks this queue.
                let cost = budget::cost(header.rtype, span);
                let Some(charge) = self.ctx.budget.charge(queue_idx, cost)
                else {
                    return Take::GiveBack;
                };
                let turn = self.next_worker[usize::from(queue_idx)]
                    .fetch_add(1, Ordering::Relaxed);
                let worker = flow.assign(self.workers_per_queue, turn);
                requests.push((head, header, chain, charge, worker));
                return Take::Keep;
            }

            probes::vioblk_inline!(|| (head, header.rtype, header.sector));
            let (status, written) =
                self.local_request(&header, &chain, physmap);
            write_status(physmap, &chain, status);
            probes::vioblk_complete!(|| (head, status));
            finished.push((head, written));
            Take::Keep
        };

        // With every worker of this queue busy a kick starts nothing
        // sooner, so the ring is left unarmed and the next worker to
        // finish drains it. Only EVENT_IDX can leave it unarmed.
        if queue.event_idx_enabled() {
            let mut left = max_requests;
            let mut armed = false;
            loop {
                let before = queue.last_avail_idx();
                left -= queue.drain_avail_quiet(physmap, left, &mut on_head);
                // Armed, told of a new entry, and the cursor still has
                // not moved: the entry cannot be read, and asking again
                // would spin. A head the drain refused does move it.
                if armed && queue.last_avail_idx() == before {
                    break;
                }
                if flow.go_quiet(self.workers_per_queue) {
                    break;
                }
                #[cfg(test)]
                worker::run_park(&self.ctx.parks.before_arm);
                // The threshold moves here, so the ring is read again
                // whatever the drain took. An entry the guest added
                // before the arm was judged against the old threshold
                // and is never kicked for (sec 2.7.10).
                queue.update_used_event(physmap);
                armed = true;
                if left == 0 || !queue.has_new_avail(physmap) {
                    break;
                }
            }
        } else {
            queue.drain_avail_until(physmap, max_requests, &mut on_head);
        }

        probes::vioblk_notify!(|| (
            queue_idx,
            (finished.len() + requests.len()) as u32
        ));

        let raise = completion.publish_batch(&finished);
        drop(session);

        let taken = (!requests.is_empty()).then_some(Taken {
            dev: self,
            _admission: admission,
            tag,
            completion,
            requests,
        });
        (raise, taken)
    }

    /// Drain every ring, not only the starved ones: a migration
    /// destination does not have the source's starved marks.
    fn kick_all(&self) {
        for queue_idx in 0..self.num_queues {
            self.ctx.kick.kick(queue_idx);
        }
    }
}

impl VirtioDevice for VirtioBlock {
    fn device_features(&self) -> u64 {
        let mut f = bits::VIRTIO_BLK_F_FLUSH
            | bits::VIRTIO_BLK_F_SIZE_MAX
            | bits::VIRTIO_BLK_F_SEG_MAX;
        if self.read_only {
            f |= bits::VIRTIO_BLK_F_RO;
        }
        if self.sector_size != 512 {
            f |= bits::VIRTIO_BLK_F_BLK_SIZE;
        }
        if !self.read_only {
            f |= bits::VIRTIO_BLK_F_WRITE_ZEROES;
            if self.can_discard {
                f |= bits::VIRTIO_BLK_F_DISCARD;
            }
        }
        if self.num_queues > 1 {
            f |= bits::VIRTIO_BLK_F_MQ;
        }
        // Ring features. The legacy transport strips EVENT_IDX, which
        // deadlocks a legacy Linux 6.14 guest.
        f |= bits::VIRTIO_F_RING_EVENT_IDX;
        f |= bits::VIRTIO_F_RING_INDIRECT_DESC;
        f
    }

    fn set_features(&self, features: u64) {
        self.features.store(features, Ordering::Release);
    }

    fn cfg_read(&self, offset: u16, len: u8) -> u32 {
        // Layout is `struct virtio_blk_config` (VirtIO 1.3 §5.2.4).
        let mut config = [0u8; 60];
        config[..8].copy_from_slice(&self.capacity.to_le_bytes());
        config[0x08..0x0C].copy_from_slice(&SIZE_MAX.to_le_bytes());
        config[0x0C..0x10].copy_from_slice(&SEG_MAX.to_le_bytes());
        // blk_size
        config[0x14..0x18].copy_from_slice(&self.sector_size.to_le_bytes());
        config[0x22..0x24].copy_from_slice(&self.num_queues.to_le_bytes());
        // DISCARD and WRITE_ZEROES limits (VirtIO 1.3 sec 5.2.4). Linux
        // reads a zero here as "no limit" (drivers/block/virtio_blk.c),
        // so every field a negotiated feature implies must be non-zero.
        if !self.read_only {
            if self.can_discard {
                config[0x24..0x28]
                    .copy_from_slice(&discard::MAX_RANGE_SECTORS.to_le_bytes());
                config[0x28..0x2C]
                    .copy_from_slice(&discard::MAX_SEG.to_le_bytes());
                // Alignment is counted in 512-byte sectors.
                let align = u64::from(self.sector_size)
                    .div_ceil(bits::SECTOR_SIZE)
                    .max(1) as u32;
                config[0x2C..0x30].copy_from_slice(&align.to_le_bytes());
            }
            config[0x30..0x34]
                .copy_from_slice(&discard::MAX_RANGE_SECTORS.to_le_bytes());
            config[0x34..0x38].copy_from_slice(&discard::MAX_SEG.to_le_bytes());
            // WRITE_ZEROES writes zeros and never deallocates.
            config[0x38] = 0;
        }
        crate::cfg_read_bytes(&config, offset, len)
    }

    fn cfg_write(&self, _: u16, _: u32, _: u8) {}

    /// Pop available chains, run or dispatch each one, and complete
    /// them.
    ///
    /// The return value asks the transport to raise the interrupt,
    /// rather than raising it here. This runs under the transport's
    /// register lock, and a reset on another vCPU has to take that
    /// lock before it can start, so an interrupt injected here would
    /// put a call into the kernel on the reset's path. The transport
    /// drops the lock first. Workers raise their own completions:
    /// they hold no transport lock.
    fn notify_queue(
        &self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> bool {
        let (raise, taken) = self.take_queue(queue_idx, queues, physmap);
        if let Some(taken) = taken {
            taken.dispatch();
        }
        raise
    }

    /// Waking a worker is a call into the kernel, so the hand-off runs
    /// after the transport lock is released. A request that crosses a
    /// reset there is dropped by the worker on its ring tag, as one
    /// already queued to it is.
    fn notify_queue_split<'a>(
        &'a self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> (bool, Option<Handoff<'a>>) {
        let (raise, taken) = self.take_queue(queue_idx, queues, physmap);
        let handoff = taken
            .map(|taken| Box::new(move || taken.dispatch()) as Handoff<'a>);
        (raise, handoff)
    }

    fn process_queue(
        &self,
        _: u16,
        _: &mut VirtQueue,
        _: u16,
        _: &PhysMap,
    ) -> u32 {
        0 // not called: notify_queue is overridden
    }

    /// The handler snapshots the ring it was built on, so a ring the
    /// driver programs again needs a new one. A worker still holding
    /// the old handler finishes into the old ring, which the driver
    /// gave up when it moved.
    fn queue_addr_set(&self, queue_idx: u16, _queue: &VirtQueue) {
        // A driver may program a ring again without a device reset.
        // Dropping the cached writer is not sufficient: a worker that
        // holds it can still publish into the old ring. So this queue's
        // generation ends too.
        self.retire_rings(Some(queue_idx));
    }

    /// Reset the device. Return only when no worker can write into the
    /// guest memory this ring used.
    ///
    /// The illumos driver treats one register write as the whole reset.
    /// `virtio_legacy_device_reset_locked` does not poll, and
    /// `virtio_main.c` states the contract: "when we reset the device,
    /// it should immediately stop using any DMA memory we have
    /// previously passed to it". `virtio_shutdown` then reclaims those
    /// buffers. So this is synchronous.
    ///
    /// Synchronous is safe because this waits neither for the disk nor
    /// for interrupt delivery. Admission closes, every generation ends,
    /// and the wait covers only guest-memory sections. Each is a
    /// bounded copy or ring walk, so the wait has no deadline.
    ///
    /// Ending every generation stops further raises for the old
    /// session. A raise already past that check is abandoned, not
    /// waited for: injection is a kernel call, and this runs on a vCPU.
    fn reset(&self) {
        self.retire_rings(None);
        self.features.store(0, Ordering::Release);
    }

    fn export_device_state(
        &self,
    ) -> Result<Option<VirtioDeviceMigrateState>, DeviceStateError> {
        Ok(Some(VirtioDeviceMigrateState::Block(BlockMigrateState {
            id: self.device_id(),
        })))
    }

    /// A guest names the disk after its ID, so this disk answers what
    /// the source did until the next cold boot, whatever its own path or
    /// serial gives. State that carries no ID is from a build whose
    /// disks all answered one constant.
    fn restore_device_state(
        &self,
        state: Option<&VirtioDeviceMigrateState>,
        _physmap: &PhysMap,
    ) -> Result<(), DeviceStateError> {
        let id = match state {
            Some(VirtioDeviceMigrateState::Block(s)) => BlockId(s.id),
            None => BlockId::UNCARRIED,
            Some(other) => {
                return Err(DeviceStateError::WrongKind {
                    want: BLOCK_KIND,
                    got: other.kind(),
                })
            }
        };
        *self.id.lock().expect("block id lock") = id;
        Ok(())
    }
}

impl Lifecycle for VirtioBlock {
    fn type_name(&self) -> &'static str {
        BLOCK_KIND
    }

    fn lifecycle_state(&self) -> Option<IndicatedState> {
        Some(self.indicator.state())
    }

    fn start(&self) -> anyhow::Result<()> {
        self.indicator.start();
        Ok(())
    }

    fn pause(&self) {
        self.pause_for(self.pause_grace.unknown());
    }

    fn pause_within(&self, budget: Duration) {
        self.pause_for(self.pause_grace.within(budget));
    }

    /// The budget check matters: a worker can park with work still
    /// queued to it.
    fn is_quiesced(&self) -> bool {
        // The gate counts workers that a halt has sent away.
        if self.indicator.state() == IndicatedState::Halt {
            return true;
        }
        self.gate.is_quiesced() && self.ctx.budget.is_idle()
    }

    fn resume(&self) {
        // Nothing may reach a store that is not open yet.
        if !self.disk.is_attached() {
            return;
        }
        self.gate.resume();
        self.indicator.resume();
        self.kick_all();
    }

    /// Nothing else closes the backing store or gives a zvol its write
    /// cache setting back. A device can outlive its unplug, and at a VM
    /// stop the process ends without dropping it.
    fn halt(&self) {
        // Teardown can halt a device that an abandoned unplug is still
        // halting. It must not find the state `Halt` with a worker at
        // the disk.
        let mut workers = self.workers.lock().expect("worker list");
        self.stop_workers(&mut workers);
        self.disk.close();
        self.indicator.halt();
    }

    fn backing_attached(&self) -> bool {
        self.disk.is_attached()
    }

    fn attach_backing(
        &self,
        how: &BackingAttach,
    ) -> Result<(), DeviceStateError> {
        self.disk
            .attach(how.until)
            .map_err(|e| DeviceStateError::Invalid(format!("virtio-blk: {e}")))
    }

    fn flush_backing(&self, intent: FlushIntent) -> Result<(), FlushError> {
        // Nothing was written to a store that never opened.
        let Some(disk) = self.disk.get() else {
            return Ok(());
        };
        // A parked worker can still take queued work.
        let budget = &self.ctx.budget;
        let flushed = vmm_devices::quiesce::flush_file_when(
            &self.gate,
            &disk,
            intent,
            "virtio-blk",
            || budget.is_idle(),
        );
        // Kicks during the flush left their chains in the ring.
        if !self.gate.is_paused() {
            self.kick_all();
        }
        flushed
    }
}
