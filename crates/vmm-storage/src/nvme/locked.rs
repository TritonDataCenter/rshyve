// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The controller state lock. Completions are written under it and
//! their interrupts noted; releasing it raises one MSI per completion
//! queue for all of them, so the guest's handler never meets the lock.
//! The backend is told of the requests it was given the same way, so
//! no thread is woken into a lock its waker still holds. So is the
//! admitter thread, when a hold stopped taking commands at its budget.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::Ordering;
use std::sync::MutexGuard;
use std::time::Duration;

use super::queues::NvmeState;
use super::NvmeController;

pub(super) struct Locked<'a> {
    ctrl: &'a NvmeController,
    guard: Option<MutexGuard<'a, NvmeState>>,
}

impl NvmeController {
    pub(super) fn lock(&self) -> Locked<'_> {
        Locked {
            ctrl: self,
            guard: Some(self.state.lock().expect("nvme: state lock")),
        }
    }
}

impl Locked<'_> {
    /// Release the lock for the MSIs, the backend kick and the call to
    /// the admitter thread it owes, and take it again if `keep`.
    /// Returns whether the lock was released.
    ///
    /// `raising` goes up before `in_flight` drops, both under the lock,
    /// so a lock-free reader never sees the device quiet while a CQE or
    /// its MSI is still pending, and a reset never clears pending bits
    /// under a raise.
    fn settle(&mut self, keep: bool) -> bool {
        let Some(mut guard) = self.guard.take() else {
            return false;
        };
        let ctrl = self.ctrl;
        let counts = &ctrl.counts;
        let retired = std::mem::take(&mut guard.retiring);
        let irqs = std::mem::take(&mut guard.irqs);
        let kick = std::mem::take(&mut guard.kick);
        let owed = std::mem::take(&mut guard.admit_owed);
        let raise = !irqs.is_empty();
        if !raise && !kick && !owed {
            counts.in_flight.fetch_sub(retired, Ordering::AcqRel);
            if keep {
                self.guard = Some(guard);
            } else {
                end_hold(ctrl, &mut guard);
            }
            return false;
        }
        end_hold(ctrl, &mut guard);
        if raise {
            counts.raising.fetch_add(1, Ordering::SeqCst);
        }
        counts.in_flight.fetch_sub(retired, Ordering::AcqRel);
        drop(guard);
        if kick {
            ctrl.backend.kick();
        }
        if raise {
            irqs.raise(&ctrl.msix, ctrl.config.msi_policy);
            counts.raising.fetch_sub(1, Ordering::SeqCst);
        }
        if owed {
            ctrl.admitter.call();
        }
        // A drain counts itself before it reads `raising`, so one of
        // the two sees the other and the wake is not lost.
        let waiting = raise && counts.drain_waiters.load(Ordering::SeqCst) > 0;
        if keep || waiting {
            let guard = ctrl.state.lock().expect("nvme: state lock");
            if waiting {
                ctrl.drained.notify_all();
            }
            if keep {
                self.guard = Some(guard);
            }
        }
        true
    }

    /// Raise the MSIs this hold owes now, and keep the lock.
    pub(super) fn settle_now(&mut self) {
        self.settle(true);
    }

    /// Returns at once when settling what was owed released the lock:
    /// a completion may have come in that gap, so the caller looks
    /// again before it sleeps.
    pub(super) fn wait(&mut self, timeout: Duration) {
        if self.settle(true) {
            return;
        }
        let Some(mut guard) = self.guard.take() else {
            return;
        };
        end_hold(self.ctrl, &mut guard);
        let (guard, _) = self
            .ctrl
            .drained
            .wait_timeout(guard, timeout)
            .expect("nvme: state lock");
        self.guard = Some(guard);
    }
}

/// The lock is about to be released, so the next hold starts its
/// admission budget over.
fn end_hold(ctrl: &NvmeController, st: &mut NvmeState) {
    if st.admit_spent != 0 {
        ctrl.counts
            .most_taken
            .fetch_max(st.admit_spent, Ordering::Relaxed);
        st.admit_spent = 0;
    }
}

impl Deref for Locked<'_> {
    type Target = NvmeState;

    fn deref(&self) -> &NvmeState {
        self.guard.as_ref().expect("nvme: the state lock is held")
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut NvmeState {
        self.guard.as_mut().expect("nvme: the state lock is held")
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // Unwinding poisons the lock, and taking it again would turn
        // one panic into an abort.
        if !std::thread::panicking() {
            self.settle(false);
        }
    }
}
