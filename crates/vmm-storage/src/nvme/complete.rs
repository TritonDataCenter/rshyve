// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Finishing commands, and the drains that wait for them.

use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use vmm_core::mem::MemCtx;

use super::backend::{BlockRequest, BlockStatus, CompletionSink, RequestId};
use super::bits::*;
use super::cq::{Cqe, Posted};
use super::dbbuf::Pointer;
use super::inflight::Admitted;
use super::locked::Locked;
use super::queues::{io_queue_index, NvmeState};
use super::NvmeController;

/// Weak, so a backend's threads never keep the controller, and with it
/// the backend, alive.
pub(super) struct Completions(pub(super) Weak<NvmeController>);

/// Commands a completion takes from one I/O SQ before it looks at the
/// next, so a queue with a backlog does not keep the others waiting.
/// A doorbell write takes its own queue whole.
const ARBITRATION_BURST: usize = 8;

thread_local! {
    /// The controller this thread is submitting to, with its state lock
    /// held. Zero when none.
    // Some clippy releases flag a `const` initializer as not const.
    #[allow(clippy::missing_const_for_thread_local)]
    static SUBMITTING: Cell<usize> = const { Cell::new(0) };
}

impl CompletionSink for Completions {
    fn complete(&self, done: &[(RequestId, BlockStatus)]) {
        let Some(ctrl) = self.0.upgrade() else {
            return;
        };
        // A backend that finishes a request inside `submit` would take
        // a lock this thread holds. Its completions wait for `submit`
        // to return instead.
        if SUBMITTING.get() == Arc::as_ptr(&ctrl) as usize {
            ctrl.deferred
                .lock()
                .expect("nvme: deferred lock")
                .extend(done);
            return;
        }
        ctrl.complete(done);
    }
}

/// A completion for a queue the driver deleted or reset would land in a
/// ring it has given to something else.
fn current(st: &NvmeState, idx: usize, cmd: &Admitted) -> bool {
    let sq_live = st.io_sqs[idx]
        .as_ref()
        .is_some_and(|sq| sq.instance == cmd.sq_instance);
    let cq_live = io_queue_index(cmd.cq_id)
        .and_then(|cq_idx| st.io_cqs[cq_idx].as_ref())
        .is_some_and(|cq| cq.instance == cmd.cq_instance);
    sq_live && cq_live
}

impl NvmeController {
    fn complete(&self, done: &[(RequestId, BlockStatus)]) {
        let mem = MemCtx::new(Arc::clone(&self.physmap));
        let mut st = self.lock();
        self.finish_all(&mut st, &mem, done);
        self.after_finish(&mut st);
    }

    /// Hand `req` to the backend, then finish whatever it completed
    /// before returning.
    pub(super) fn submit(
        &self,
        st: &mut NvmeState,
        mem: &MemCtx,
        req: BlockRequest,
    ) {
        let me = self as *const Self as usize;
        let outer = SUBMITTING.replace(me);
        self.backend.submit(req);
        SUBMITTING.set(outer);
        st.kick = true;
        let done = std::mem::take(
            &mut *self.deferred.lock().expect("nvme: deferred lock"),
        );
        self.finish_all(st, mem, &done);
        // A tag freed here may belong to another queue that is waiting
        // for one.
        if !done.is_empty() {
            self.after_finish(st);
        }
    }

    fn finish_all(
        &self,
        st: &mut NvmeState,
        mem: &MemCtx,
        done: &[(RequestId, BlockStatus)],
    ) {
        for &(id, status) in done {
            let Some(cmd) = io_queue_index(id.queue)
                .and_then(|idx| st.inflight[idx].finish(id.tag, id.serial))
            else {
                // A backend fault, not the guest's: the command it
                // meant to finish is still waiting.
                slog::warn!(self.log, "nvme: completion for no command";
                    "queue" => id.queue, "tag" => id.tag);
                continue;
            };
            self.post(st, mem, id, cmd, status.nvme(cmd.opcode));
        }
    }

    /// Finish a command the controller ends itself, before a backend
    /// sees it.
    pub(super) fn finish_now(
        &self,
        st: &mut NvmeState,
        mem: &MemCtx,
        id: RequestId,
        status: u16,
    ) {
        if let Some(cmd) = io_queue_index(id.queue)
            .and_then(|idx| st.inflight[idx].finish(id.tag, id.serial))
        {
            self.post(st, mem, id, cmd, status);
        }
    }

    /// Writes no completion when the command's queues are gone.
    fn post(
        &self,
        st: &mut NvmeState,
        mem: &MemCtx,
        id: RequestId,
        cmd: Admitted,
        status: u16,
    ) {
        let Some(idx) = io_queue_index(id.queue) else {
            return;
        };
        let cq_idx = io_queue_index(cmd.cq_id);
        // The lock-free count drops when the lock is released, once
        // this command's CQE is written.
        st.retiring += 1;
        if st.drain_waiters > 0 {
            self.drained.notify_all();
        }

        let posted = match cq_idx {
            Some(cq_idx) if current(st, idx, &cmd) => {
                let sq_head = st.sq_head(id.queue);
                let cqe = Cqe {
                    cdw0: 0,
                    sqid: id.queue,
                    cid: cmd.cid,
                    status,
                };
                st.post_io(mem, cq_idx, cqe, sq_head, Some(id.tag))
            }
            _ => None,
        };
        match posted {
            // The tag goes back when the guest gets the completion.
            Some(Ok(Posted::Held)) => {}
            Some(Err(error)) => {
                // The driver will never see this command finish.
                slog::error!(self.log, "nvme: I/O CQE write failed";
                    "error" => %error);
                st.csts |= CSTS_CFS;
                st.inflight[idx].release(id.tag);
            }
            Some(Ok(Posted::Written)) | None => {
                st.inflight[idx].release(id.tag);
            }
        }
    }

    /// Completions held for want of space go in now, and the commands
    /// that waited for them are admitted.
    pub(super) fn cq_head_doorbell(&self, qid: u16, new_head: u16) {
        let mem = MemCtx::new(Arc::clone(&self.physmap));
        let mut st = self.lock();
        let idx = io_queue_index(qid);
        let moved = match idx {
            Some(idx) if st.dbbuf.is_some() => st.io_cq_head(&mem, idx),
            _ => {
                let cq = match idx {
                    None if qid == ADMIN_QUEUE_ID => st.admin_cq.as_mut(),
                    None => None,
                    Some(idx) => st.io_cqs[idx].as_mut(),
                };
                let Some(cq) = cq else {
                    return;
                };
                if new_head >= cq.size {
                    return;
                }
                cq.head = new_head;
                // A driver that keeps a shadow copy of the admin head
                // writes this register for every move.
                if let Some(bufs) = st.dbbuf.as_mut() {
                    if bufs
                        .set_eventidx(Pointer::CqHead(ADMIN_QUEUE_ID), new_head)
                        .is_err()
                    {
                        st.csts |= CSTS_CFS;
                    }
                }
                st.flush_held(&mem, idx)
            }
        };
        if let Err(error) = moved {
            slog::error!(self.log, "nvme: held CQE write failed";
                "error" => %error);
            st.csts |= CSTS_CFS;
        }
        if idx.is_some() {
            self.after_finish(&mut st);
        } else if st.admin_sq.as_ref().is_some_and(|sq| sq.head != sq.tail) {
            drop(self.run_admin(st));
        }
    }

    pub(super) fn flush_all_held(&self, st: &mut NvmeState) {
        let mem = MemCtx::new(Arc::clone(&self.physmap));
        let cqs = std::iter::once(None).chain((0..MAX_IO_QUEUES).map(Some));
        for idx in cqs {
            // An I/O CQ of a driver with shadow doorbells is read from
            // the driver's own head, which a pause may have left ahead.
            let flushed = match idx {
                Some(io) if st.dbbuf.is_some() => st
                    .io_cq_head(&mem, io)
                    .and_then(|()| st.drain_held(&mem, io)),
                _ => st.flush_held(&mem, idx),
            };
            if let Err(error) = flushed {
                slog::error!(self.log, "nvme: held CQE write failed";
                    "error" => %error);
                st.csts |= CSTS_CFS;
            }
        }
    }

    /// Admit again on queues that stopped at their depth and now have
    /// room.
    ///
    /// A driver with shadow doorbells queues commands without a
    /// doorbell write while the backend is busy, so then every queue
    /// is looked at.
    fn after_finish(&self, st: &mut NvmeState) {
        // A backend that completes inside `submit` comes back here
        // from inside the pass, which then runs once more instead of
        // nesting for every command.
        if st.polling {
            st.repoll = true;
            return;
        }
        st.polling = true;
        loop {
            st.repoll = false;
            let shadowed = st.dbbuf.is_some();
            // Only a pass over every queue comes back to one it left
            // with commands waiting.
            let burst = if shadowed {
                ARBITRATION_BURST
            } else {
                usize::MAX
            };
            let throttled = st.throttled;
            for idx in 0..MAX_IO_QUEUES {
                let waited = throttled & (1u16 << idx) != 0
                    && st.inflight[idx].has_room(self.depth);
                if (waited || (shadowed && st.io_sqs[idx].is_some()))
                    && self.admit_burst(st, idx, burst)
                {
                    st.repoll = true;
                }
            }
            if !st.repoll {
                break;
            }
        }
        st.polling = false;
    }

    /// One pass over the SQs for a hold of the lock that stopped at its
    /// budget. Returns whether this pass stopped there too.
    pub(super) fn admit_owed(&self) -> bool {
        let mut st = self.lock();
        if st.dbbuf.is_some() {
            self.after_finish(&mut st);
        } else {
            self.admit_all(&mut st);
        }
        st.admit_owed
    }

    /// Wait, with the state lock released, until `busy` turns false or
    /// `budget` passes. Returns the lock and whether `busy` turned
    /// false.
    pub(super) fn drain<'a>(
        &'a self,
        mut st: Locked<'a>,
        budget: Duration,
        busy: impl Fn(&NvmeState) -> bool,
    ) -> (Locked<'a>, bool) {
        self.counts.drains.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + budget;
        st.drain_waiters += 1;
        self.counts.drain_waiters.fetch_add(1, Ordering::SeqCst);
        // A worker can wait on the store for one queue's request with
        // a finished one of another queue not yet reported.
        self.backend.report_at_once(true);
        let held = self.backend.take_finished();
        if !held.is_empty() {
            let mem = MemCtx::new(Arc::clone(&self.physmap));
            self.finish_all(&mut st, &mem, &held);
            self.after_finish(&mut st);
            // A caller that finds the drain done takes the device as
            // quiet, with no interrupt owed.
            st.settle_now();
        }
        let done = loop {
            if !busy(&st) {
                break true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break false;
            }
            st.wait(left);
        };
        self.backend.report_at_once(false);
        st.drain_waiters -= 1;
        self.counts.drain_waiters.fetch_sub(1, Ordering::SeqCst);
        (st, done)
    }

    /// Close admission and wait for every command in flight.
    ///
    /// Admission stays closed until [`Self::reopen`], whether or not the
    /// drain finished.
    pub(super) fn drain_all<'a>(
        &'a self,
        mut st: Locked<'a>,
        budget: Duration,
    ) -> (Locked<'a>, bool) {
        st.admission.draining += 1;
        // An MSI still on its way counts too: a reset that cleared the
        // pending bits under it would leave one set for a driver that
        // is gone.
        self.drain(st, budget, |st| {
            st.in_flight() > 0 || self.counts.raising.load(Ordering::SeqCst) > 0
        })
    }

    /// End a [`Self::drain_all`], and admit what the guest queued
    /// while it ran.
    pub(super) fn reopen(&self, st: &mut NvmeState) {
        st.admission.draining -= 1;
        self.admit_all(st);
    }
}
