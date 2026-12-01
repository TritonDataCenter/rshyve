// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The control queue, and the queue pairs the driver puts in use.
//!
//! A device with more than one pair offers `VIRTIO_NET_F_MQ` and the
//! control queue that feature depends on. The driver starts on one
//! pair and sends `VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET` to use more
//! (VirtIO 1.3 sec 5.1.6.5.5). The kernel has no control queue and
//! takes only the count, so the queue is served here.
//!
//! No other command class is offered, and any other command is
//! answered with an error.

use std::sync::{Arc, Mutex};

use vmm_core::mem::PhysMap;
use vmm_devices::lifecycle::{
    DeviceStateError, NetMigrateState, VirtioDeviceMigrateState, NET_KIND,
};

use super::{
    RingState, VionaInner, VirtioViona, NET_NUM_QUEUES, VIRTIO_NET_F_CTRL_VQ,
    VIRTIO_NET_F_MQ,
};
use crate::queue::{ChainBuf, VirtQueue};
use crate::Handoff;

/// How many queue pairs carry traffic.
///
/// The poll thread asks the kernel about the rings of these pairs, and
/// the kernel refuses a count above its own. So the lock is held
/// across every change to the kernel's count and across each poll. It
/// is not part of the device lock because the poll thread must never
/// wait on that one.
pub(super) type UsePairs = Mutex<u16>;

const VIRTIO_NET_CTRL_MQ: u8 = 4;
const VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET: u8 = 0;

const VIRTIO_NET_OK: u8 = 0;
const VIRTIO_NET_ERR: u8 = 1;

/// A class, a command and a pair count, which is the longest command
/// this device takes.
const REQUEST_LEN: usize = 4;

impl VionaInner {
    /// The queue the driver sends control commands on, if it accepted
    /// one.
    ///
    /// It comes after the last pair the driver may use: every pair
    /// once it accepted `MQ`, the first one otherwise (VirtIO 1.3
    /// sec 5.1.2).
    pub(super) fn ctrl_queue(&self) -> Option<u16> {
        let accepted = self.negotiated_features;
        if self.pairs == 1 || accepted & u64::from(VIRTIO_NET_F_CTRL_VQ) == 0 {
            return None;
        }
        if accepted & u64::from(VIRTIO_NET_F_MQ) != 0 {
            Some(self.rings())
        } else {
            Some(NET_NUM_QUEUES as u16)
        }
    }
}

/// Refuse a payload whose pairs in use its own features rule out.
///
/// Only a driver that accepted `MQ` can raise the count past one, as
/// in `ctrl_run`. Without it the driver has no command
/// to change the count either, and the kernel would steer received
/// packets to rings that driver never fills.
pub(super) fn check_pairs(
    state: Option<&VirtioDeviceMigrateState>,
    features: u64,
) -> Result<(), DeviceStateError> {
    let Some(VirtioDeviceMigrateState::Net(net)) = state else {
        return Ok(());
    };
    let mq = features & u64::from(VIRTIO_NET_F_MQ) != 0;
    if net.use_pairs > 1 && !mq {
        return Err(DeviceStateError::invalid(format_args!(
            "{} queue pairs in use by a driver that did not accept MQ",
            net.use_pairs
        )));
    }
    Ok(())
}

impl VirtioViona {
    /// Give back a kernel ring the driver has just made its control
    /// queue.
    ///
    /// A driver that keeps to the order of the specification accepts
    /// its features before it programs a queue, and never gets here.
    /// One that programs queue 2 first and then accepts the control
    /// queue without `MQ` would leave the kernel running a ring that
    /// nothing retires: a queue address write for the control queue
    /// is not sent to the kernel.
    ///
    /// The answer names a ring the kernel would not give back, as
    /// [`Self::ring_init`] does.
    pub(super) fn retire_ctrl_ring(
        inner: &mut VionaInner,
    ) -> Option<(u16, std::io::Error)> {
        let ctrl = inner.ctrl_queue()?;
        let idx = usize::from(ctrl);
        if inner.ring_state.get(idx) != Some(&RingState::Ready) {
            return None;
        }
        inner.msi[idx] = None;
        if let Some(stopped) = inner.stopped.as_mut() {
            // The kernel ring is reset already. The gate must not
            // start it again.
            stopped.set_saved(ctrl, None);
            inner.ring_state[idx] = RingState::Init;
            return None;
        }
        match Self::ring_reset_uninterrupted(inner, ctrl) {
            Ok(()) => {
                inner.ring_state[idx] = RingState::Init;
                None
            }
            Err(e) => Some((ctrl, e)),
        }
    }

    /// Serve the control queue, and hand the transport the interrupts
    /// a command found pending.
    pub(super) fn ctrl_notify<'a>(
        &'a self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> (bool, Option<Handoff<'a>>) {
        // Read before any command clears a ring, for the reason
        // `deliver_pending` gives.
        let intr = self.interrupt.get();
        let session = intr.as_ref().map(|intr| intr.session());

        let raise = crate::process_avail(self, queue_idx, queues, physmap);

        let found = std::mem::take(
            &mut self
                .inner
                .lock()
                .expect("viona lock poisoned")
                .found_pending,
        );
        let (Some(intr), Some(session)) = (intr, session) else {
            return (raise, None);
        };
        if found.is_empty() {
            return (raise, None);
        }
        let handoff = move || {
            for ring in found {
                intr.raise(session, ring);
            }
        };
        (raise, Some(Box::new(handoff)))
    }

    /// Run one control command and write its answer into the chain.
    /// Returns the bytes written.
    ///
    /// The driver lays a command out as readable bytes followed by
    /// one writable byte for the answer, in as many descriptors as it
    /// likes.
    pub(super) fn ctrl_command(
        &self,
        queue: &VirtQueue,
        head: u16,
        physmap: &PhysMap,
    ) -> u32 {
        let Some(chain) = queue.collect_chain(physmap, head) else {
            return 0;
        };
        let mut request = [0u8; REQUEST_LEN];
        let mut have = 0;
        let mut ack_at = None;
        for buf in chain {
            match buf {
                ChainBuf::Readable { addr, len } => {
                    let take = (REQUEST_LEN - have).min(len as usize);
                    if take == 0 {
                        continue;
                    }
                    let read = physmap.lookup(addr, take).is_some_and(|m| {
                        m.read_bytes(&mut request[have..have + take]).is_ok()
                    });
                    if !read {
                        return 0;
                    }
                    have += take;
                }
                ChainBuf::Writable { addr, len } => {
                    if ack_at.is_none() && len > 0 {
                        ack_at = Some(addr);
                    }
                }
            }
        }
        // A chain with nowhere to put the answer is not a command.
        let Some(ack_at) = ack_at else {
            return 0;
        };
        let ack = if self.ctrl_run(&request[..have]) {
            VIRTIO_NET_OK
        } else {
            VIRTIO_NET_ERR
        };
        let wrote = physmap
            .lookup(ack_at, 1)
            .is_some_and(|m| m.write_bytes(&[ack]).is_ok());
        u32::from(wrote)
    }

    /// Whether the command in `request` was carried out.
    fn ctrl_run(&self, request: &[u8]) -> bool {
        let &[class, command, lo, hi] = request else {
            return false;
        };
        if class != VIRTIO_NET_CTRL_MQ
            || command != VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET
        {
            return false;
        }
        let pairs = u16::from_le_bytes([lo, hi]);

        let mut inner = self.inner.lock().expect("viona lock poisoned");
        // Same reason as `set_features`: no ioctl under this guard
        // once the halt has let it go.
        if inner.halted {
            return false;
        }
        // Only a driver that accepted `MQ` may send this, and only
        // for a count the device offered.
        let mq = inner.negotiated_features & u64::from(VIRTIO_NET_F_MQ) != 0;
        if !mq || pairs == 0 || pairs > inner.pairs {
            return false;
        }
        Self::use_pairs_write(&mut inner, pairs)
    }

    /// Give the kernel the pairs in use, and say whether it took them.
    fn use_pairs_write(inner: &mut VionaInner, pairs: u16) -> bool {
        let use_pairs = Arc::clone(&inner.use_pairs);
        let mut used = use_pairs.lock().expect("viona pairs lock");
        // Also what keeps a device with one pair off a command an old
        // kernel does not have.
        if *used == pairs {
            return true;
        }
        match inner.link_ref().set_use_pairs(pairs) {
            Ok(()) => {
                let was = std::mem::replace(&mut *used, pairs);
                inner.pairs_refused = false;
                Self::collect_pending(inner, was, pairs);
                true
            }
            Err(e) => {
                // The driver can send the command as often as it
                // likes, so only the first refusal in a run is logged.
                if !inner.pairs_refused {
                    inner.pairs_refused = true;
                    slog::warn!(inner.log(), "viona refused the pairs in use";
                        "pairs" => pairs, "error" => %e);
                }
                false
            }
        }
    }

    /// Clear the interrupts left pending on the rings that just came
    /// into use, and keep them for the transport to raise.
    ///
    /// While a pair is out of use the kernel neither signals for its
    /// rings nor answers for them, but a ring that finishes work still
    /// sets its pending flag. The kernel signals only when that flag
    /// goes from clear to set (`viona_ring.c`, `viona_ring_intr`), so
    /// a flag left set would keep the ring from ever waking the poll
    /// thread again.
    fn collect_pending(inner: &mut VionaInner, was: u16, pairs: u16) {
        if pairs <= was {
            return;
        }
        let first = was * NET_NUM_QUEUES as u16;
        let rings = pairs * NET_NUM_QUEUES as u16;
        let Ok(status) = inner.link_ref().intr_status(rings) else {
            return;
        };
        for ring in status.pending().filter(|ring| *ring >= first) {
            // A refusal costs a spin in the poll thread, which reports
            // it there.
            let _ = inner.link_ref().ring_intr_clr(ring);
            if !inner.found_pending.contains(&ring) {
                inner.found_pending.push(ring);
            }
        }
    }

    /// Back to one pair, which is where the next driver starts.
    pub(super) fn use_pairs_reset(inner: &mut VionaInner) {
        Self::use_pairs_write(inner, 1);
    }

    /// The pairs in use, for a migration. A device with one pair has
    /// nothing to say, and its payload stays the one an older build
    /// reads.
    pub(super) fn export_pairs(&self) -> Option<VirtioDeviceMigrateState> {
        let inner = self.inner.lock().expect("viona lock poisoned");
        if inner.pairs == 1 {
            return None;
        }
        let use_pairs = *inner.use_pairs.lock().expect("viona pairs lock");
        Some(VirtioDeviceMigrateState::Net(NetMigrateState { use_pairs }))
    }

    /// Take the pairs in use back from a migration payload.
    /// [`check_pairs`] has seen it against the payload's features.
    pub(super) fn restore_pairs(
        &self,
        state: Option<&VirtioDeviceMigrateState>,
    ) -> Result<(), DeviceStateError> {
        let use_pairs = match state {
            None => 1,
            Some(VirtioDeviceMigrateState::Net(s)) => s.use_pairs,
            Some(other) => {
                return Err(DeviceStateError::WrongKind {
                    want: NET_KIND,
                    got: other.kind(),
                })
            }
        };
        let mut inner = self.inner.lock().expect("viona lock poisoned");
        if use_pairs == 0 || use_pairs > inner.pairs {
            return Err(DeviceStateError::invalid(format_args!(
                "{use_pairs} queue pairs in use on a device with {}",
                inner.pairs
            )));
        }
        if inner.halted {
            return Err(DeviceStateError::invalid(
                "viona pairs restore after the link was destroyed",
            ));
        }
        if Self::use_pairs_write(&mut inner, use_pairs) {
            Ok(())
        } else {
            Err(DeviceStateError::invalid(format_args!(
                "viona refused {use_pairs} queue pairs in use"
            )))
        }
    }
}
