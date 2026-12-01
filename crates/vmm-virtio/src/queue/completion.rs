// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Used ring completion for asynchronous virtio devices.

use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use vmm_core::mem::{CachedRange, PhysMap};

use super::{bits, read_one, vring_need_event, write_one, VirtQueue};
use crate::pci::intr::IntrSession;

/// Thread-safe used ring writer for async virtio I/O, one per queue.
///
/// It owns the used ring write index of its virtqueue. Every
/// completion, inline or from a worker, must go through it. Do not mix
/// it with `VirtQueue::push_used()`.
///
/// This is the Propolis `Mutex<VqUsed>` pattern:
/// - The `Mutex<u16>` serializes used ring writes, so each entry is
///   complete before the index moves.
/// - A release fence before the index write makes the guest see the
///   entry before the new index.
/// - The interrupt fires after the Mutex is released.
pub struct VirtioCompletion {
    used_addr: u64,
    avail_addr: u64,
    queue_size: u16,
    writer: Mutex<UsedWriter>,
    /// The available ring, which a publish only reads.
    avail: Mutex<CachedRange>,
    physmap: Arc<PhysMap>,
    /// The transport session this handler was built in.
    ///
    /// A device drops its handlers on reset and builds new ones in the
    /// next session. So every used entry this handler publishes belongs
    /// to this session. [`Self::signal`] gives it to the transport,
    /// which refuses a raise for a session that ended.
    session: IntrSession,
    interrupt: Box<dyn Fn(IntrSession) + Send + Sync>,
    /// Whether VIRTIO_F_RING_EVENT_IDX is negotiated.
    event_idx: bool,
    /// The number of completions that still interrupt without
    /// condition. Migration sets it so the guest processes completions
    /// that EVENT_IDX would suppress.
    force_intr_count: AtomicU32,
    flow: Flow,
}

/// The most workers one ring's [`Flow`] can count for.
pub const FLOW_WORKERS: usize = 8;

/// The requests each of a ring's workers holds, and whether the device
/// left guest kicks off while they run.
///
/// With every worker of a ring holding a request, a kick starts
/// nothing sooner: the request waits for a worker either way, and the
/// kick costs a VM exit. So the device stops arming `avail_event`, and
/// the worker that finishes a request drains the ring itself.
///
/// The two sides cannot both miss. The drain sets `quiet` and then
/// reads the counts. A worker lowers its count and then reads `quiet`.
/// Either the drain sees a worker with nothing and arms the ring, or
/// that worker sees `quiet` and drains.
#[derive(Default)]
pub struct Flow {
    held: [AtomicUsize; FLOW_WORKERS],
    quiet: AtomicBool,
}

impl Flow {
    /// Give one request to whichever of the first `workers` workers
    /// holds the fewest, and return that worker. The search starts at
    /// `first`, so a tie does not always go to the same one.
    pub fn assign(&self, workers: usize, first: usize) -> usize {
        let workers = workers.clamp(1, FLOW_WORKERS);
        let mut pick = first % workers;
        let mut least = self.held[pick].load(Ordering::SeqCst);
        for step in 1..workers {
            let worker = (first + step) % workers;
            let held = self.held[worker].load(Ordering::SeqCst);
            if held < least {
                (pick, least) = (worker, held);
            }
        }
        self.held[pick].fetch_add(1, Ordering::SeqCst);
        pick
    }

    /// Leave kicks off if each of the first `workers` workers holds a
    /// request.
    ///
    /// True means the caller must not arm the ring. False means it
    /// must, as it would have with no `Flow`.
    pub fn go_quiet(&self, workers: usize) -> bool {
        let workers = workers.clamp(1, FLOW_WORKERS);
        self.quiet.store(true, Ordering::SeqCst);
        if self.held[..workers]
            .iter()
            .all(|held| held.load(Ordering::SeqCst) > 0)
        {
            return true;
        }
        self.quiet.store(false, Ordering::SeqCst);
        false
    }

    /// Count `n` requests `worker` has answered. True means kicks are
    /// off, and the caller must drain the ring.
    pub fn done(&self, worker: usize, n: usize) -> bool {
        if let Some(held) = self.held.get(worker) {
            // A request nobody assigned, as a test builds one, must
            // not wrap the count.
            #[allow(deprecated)]
            let _ = held.fetch_update(
                Ordering::SeqCst,
                Ordering::SeqCst,
                |count| Some(count.saturating_sub(n)),
            );
        }
        self.quiet.load(Ordering::SeqCst)
    }

    /// Requests assigned and not yet answered.
    pub fn in_flight(&self) -> usize {
        self.held
            .iter()
            .map(|held| held.load(Ordering::SeqCst))
            .sum()
    }
}

/// The used index and the ring it is written into.
struct UsedWriter {
    idx: u16,
    used: CachedRange,
}

impl VirtioCompletion {
    /// Create a completion handler for a configured virtqueue.
    ///
    /// The start position is the used index in guest memory. From then
    /// on, only this handler writes the used ring index.
    pub fn new(
        queue: &VirtQueue,
        physmap: Arc<PhysMap>,
        session: IntrSession,
        interrupt: impl Fn(IntrSession) + Send + Sync + 'static,
    ) -> Arc<Self> {
        let (used_addr, queue_size) = queue.used_ring_info();
        let avail_addr = queue.avail_addr();
        let idx_gpa = used_addr + 2;
        let initial_idx = physmap
            .lookup(idx_gpa, 2)
            .and_then(|sub| sub.read::<u16>().ok())
            .unwrap_or(0);

        let event_idx = queue.event_idx_enabled();
        Arc::new(Self {
            used_addr,
            avail_addr,
            queue_size,
            writer: Mutex::new(UsedWriter {
                idx: initial_idx,
                used: CachedRange::default(),
            }),
            avail: Mutex::new(CachedRange::default()),
            physmap,
            session,
            interrupt: Box::new(interrupt),
            event_idx,
            force_intr_count: AtomicU32::new(0),
            flow: Flow::default(),
        })
    }

    /// The count of requests this ring's device has in flight.
    pub fn flow(&self) -> &Flow {
        &self.flow
    }

    /// Complete one request: write used entry, raise interrupt if needed.
    ///
    /// Safe from any thread (vCPU inline path or I/O worker).
    #[inline]
    pub fn complete(&self, desc_idx: u16, len: u32) {
        if self.publish_batch(&[(desc_idx, len)]) {
            self.signal();
        }
    }

    /// Publish used entries and report whether the guest wants an
    /// interrupt.
    ///
    /// Every step touches guest memory: the used entries, the used
    /// index and the driver's suppression fields. A device that guards
    /// guest access must hold that permission across the whole call,
    /// and must call [`Self::signal`] outside it.
    ///
    /// The Mutex is held across all writes, so no other thread can
    /// interleave entries.
    pub fn publish_batch(&self, entries: &[(u16, u32)]) -> bool {
        if entries.is_empty() {
            return false;
        }
        let old_idx;
        let new_idx;
        {
            let mut writer = self.writer.lock().expect("completion lock");
            old_idx = writer.idx;
            for &(desc_idx, len) in entries {
                self.write_used_entry(&mut writer, desc_idx, len);
            }
            new_idx = writer.idx;
        }
        self.should_interrupt(old_idx, new_idx)
    }

    /// Bytes of either ring past its entries: the event field, which
    /// is there only under EVENT_IDX.
    fn event_field_bytes(&self) -> usize {
        if self.event_idx {
            2
        } else {
            0
        }
    }

    /// Read a `T` that starts `offset` bytes into the available ring.
    fn avail_read<T: Copy>(&self, offset: usize) -> Option<T> {
        let len =
            4 + usize::from(self.queue_size) * 2 + self.event_field_bytes();
        let mut avail = self.avail.lock().expect("completion lock");
        match avail.get(&self.physmap, self.avail_addr, len) {
            Some(ring) => ring.read_at(offset).ok(),
            None => read_one(&self.physmap, self.avail_addr, offset),
        }
    }

    /// Write a `T` that starts `offset` bytes into the used ring.
    fn used_write<T: Copy>(
        &self,
        writer: &mut UsedWriter,
        offset: usize,
        val: &T,
    ) {
        let len =
            4 + usize::from(self.queue_size) * 8 + self.event_field_bytes();
        // write to guest memory; no recovery if unmapped
        let _ = match writer.used.get(&self.physmap, self.used_addr, len) {
            Some(ring) => ring.write_at(offset, val).ok(),
            None => write_one(&self.physmap, self.used_addr, offset, val),
        };
    }

    /// Raise the interrupt a publish asked for.
    ///
    /// It is separate from the publish so a device can deliver outside
    /// the permission that wrote the ring. Delivery can block, and
    /// VirtIO 1.3 sec 2.4.1 forbids queue interaction after a reset
    /// completes. So the raise names the session of this handler, not
    /// the current one. The transport refuses a thread that stalled
    /// here across a whole reset, and the next driver gets no stray
    /// interrupt.
    #[inline]
    pub fn signal(&self) {
        (self.interrupt)(self.session);
    }

    /// Make the next `count` completions interrupt without EVENT_IDX
    /// suppression. Migration uses it so the guest processes stale
    /// used entries.
    pub fn set_force_interrupt(&self, count: u32) {
        self.force_intr_count.store(count, Ordering::Release);
    }

    /// Whether the guest needs an interrupt.
    ///
    /// With EVENT_IDX, interrupt only when the move from `old_idx` to
    /// `new_idx` crosses the guest's `used_event` (VirtIO 1.3 sec
    /// 2.7.7.1). Without EVENT_IDX, interrupt unless the guest set
    /// VIRTQ_AVAIL_F_NO_INTERRUPT.
    fn should_interrupt(&self, old_idx: u16, new_idx: u16) -> bool {
        // Force-interrupt mode: always fire for the first N completions.
        // Claimed with one read-modify-write, because two threads that
        // both read the last count and both subtract it wrap the
        // counter to u32::MAX and force every completion after that.
        // `try_update` replaces fetch_update from Rust 1.95; MSRV is 1.94.
        #[allow(deprecated)]
        let forced = self
            .force_intr_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_sub(1)
            })
            .is_ok();
        if forced {
            return true;
        }
        if !self.event_idx {
            if self.avail_addr != 0 {
                if let Some(flags) = self.avail_read::<u16>(0) {
                    return flags & bits::VIRTQ_AVAIL_F_NO_INTERRUPT == 0;
                }
            }
            return true;
        }

        // The used_idx write in write_used_entry must be visible to the
        // guest before the read of used_event. A store-load reorder
        // reads a stale used_event and skips an interrupt the guest
        // expects (QEMU smp_mb() in virtio_split_should_notify()).
        fence(Ordering::SeqCst);

        // Layout: flags(2) + idx(2) + ring(2*N) + used_event(2)
        let used_event_at = 4 + usize::from(self.queue_size) * 2;
        let used_event = match self.avail_read::<u16>(used_event_at) {
            Some(v) => v,
            None => return true, // Unreadable: interrupt.
        };

        vring_need_event(used_event, new_idx, old_idx)
    }

    /// Write one entry and advance the index. Caller holds Mutex.
    fn write_used_entry(
        &self,
        writer: &mut UsedWriter,
        desc_idx: u16,
        len: u32,
    ) {
        let entry = 4 + usize::from(writer.idx % self.queue_size) * 8;
        self.used_write(writer, entry, &u32::from(desc_idx));
        self.used_write(writer, entry + 4, &len);

        // The guest reads the index first, then the entry.
        fence(Ordering::Release);

        let idx = writer.idx.wrapping_add(1);
        writer.idx = idx;
        self.used_write(writer, 2, &idx);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::*;

    #[test]
    fn a_flow_goes_quiet_only_when_every_worker_holds_a_request() {
        let flow = Flow::default();
        assert_eq!(flow.assign(2, 0), 0);
        assert!(!flow.go_quiet(2), "worker 1 holds nothing");
        assert!(!flow.done(1, 0), "a refused quiet was left set");

        assert_eq!(flow.assign(2, 0), 1);
        assert!(flow.go_quiet(2));
        assert!(flow.done(0, 1), "a worker was not told to drain");
        assert_eq!(flow.in_flight(), 1);
    }

    /// Two requests on one worker and none on the other is two in
    /// flight and one worker free. A count of requests would call that
    /// busy and leave the next request waiting behind a slow one.
    #[test]
    fn a_free_worker_keeps_the_ring_armed_whatever_the_others_hold() {
        let flow = Flow::default();
        flow.assign(2, 0);
        flow.assign(2, 0);
        flow.assign(2, 0);
        assert!(flow.go_quiet(2));

        assert!(flow.done(1, 1));
        assert_eq!(flow.in_flight(), 2);
        assert!(
            !flow.go_quiet(2),
            "the ring stayed quiet with a worker free"
        );
    }

    #[test]
    fn a_request_goes_to_the_worker_that_holds_the_fewest() {
        let flow = Flow::default();
        assert_eq!(flow.assign(3, 1), 1);
        assert_eq!(flow.assign(3, 1), 2);
        assert_eq!(flow.assign(3, 1), 0);
        flow.done(2, 1);
        assert_eq!(flow.assign(3, 0), 2);
    }

    #[test]
    fn a_request_nobody_assigned_does_not_wrap_the_flow() {
        let flow = Flow::default();
        assert!(!flow.done(0, 3));
        assert!(!flow.done(FLOW_WORKERS, 1));
        assert_eq!(flow.in_flight(), 0);
    }

    /// With no worker counted, a ring with nothing in flight would be
    /// left unarmed, and then no worker is left to drain it.
    #[test]
    fn an_idle_flow_never_goes_quiet() {
        let flow = Flow::default();
        assert!(!flow.go_quiet(0));
        assert!(!flow.go_quiet(FLOW_WORKERS + 1));
    }

    const AVAIL_GPA: u64 = 0x1100;
    const QUEUE_SIZE: u16 = 8;
    const RACERS: usize = 8;
    const FORCED: u32 = 4;

    /// A completion for a ring whose driver has pushed `used_event`
    /// out of reach, so only the force counter can ask for an
    /// interrupt.
    fn suppressed(physmap: &Arc<PhysMap>) -> Arc<VirtioCompletion> {
        let mut queue = VirtQueue::new(QUEUE_SIZE);
        queue.set_addr_modern(0x1000, AVAIL_GPA, 0x1200);
        queue.set_event_idx(true);
        physmap
            .lookup(AVAIL_GPA + 4 + u64::from(QUEUE_SIZE) * 2, 2)
            .expect("mapped used_event")
            .write::<u16>(&60_000)
            .expect("write used_event");
        VirtioCompletion::new(
            &queue,
            Arc::clone(physmap),
            IntrSession::INITIAL,
            |_| {},
        )
    }

    // Threads can read the same forced count and each subtract it. A
    // plain subtract wraps the counter to u32::MAX, and the guest loses
    // EVENT_IDX suppression on every later completion. N counts must
    // force N interrupts and no more.
    #[test]
    fn a_race_cannot_force_more_interrupts_than_were_asked_for() {
        let physmap =
            Arc::new(PhysMap::new_anon(0x1000, 0x1000).expect("queue memory"));
        let completion = suppressed(&physmap);

        for round in 0..512 {
            completion.set_force_interrupt(FORCED);
            let forced = AtomicUsize::new(0);
            let ready = AtomicUsize::new(0);
            let go = AtomicBool::new(false);
            std::thread::scope(|s| {
                for _ in 0..RACERS {
                    s.spawn(|| {
                        ready.fetch_add(1, Ordering::Release);
                        while !go.load(Ordering::Acquire) {
                            std::hint::spin_loop();
                        }
                        if completion.should_interrupt(0, 1) {
                            forced.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
                while ready.load(Ordering::Acquire) < RACERS {
                    std::hint::spin_loop();
                }
                go.store(true, Ordering::Release);
            });
            let n = forced.load(Ordering::Relaxed);
            assert_eq!(
                n, FORCED as usize,
                "round {round} forced {n} interrupts, not {FORCED}"
            );
        }
    }
}
