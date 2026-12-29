// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Getting the guest of a `Faulted` VM to run again.
//!
//! Its memory is intact and its devices run. Only the release of the
//! vCPU pause failed, so that is what is tried again.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use slog::{error, info, Logger};

use super::reap::CADENCE;
use super::run_state::{LeaveFailed, RunControl};
use super::{resume_device_set, VmController, VmRunState};

impl VmController {
    fn release_faulted(&self) -> anyhow::Result<()> {
        // A failed try to park them can leave some of them parked.
        resume_device_set(&self.named_devices());
        self.release_pause()
    }

    /// An operator's `resume` of a faulted VM.
    pub(super) fn resume_faulted(
        &self,
    ) -> Result<(), LeaveFailed<anyhow::Error>> {
        self.run.leave_fault(true, || self.release_faulted())
    }

    /// Start the retries of a VM that is faulted and is where its guest
    /// belongs. Does nothing for any other.
    pub(super) fn retry_fault(self: &Arc<Self>) {
        if !self.run.retries_fault()
            || self.retrying_fault.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let ctrl = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("fault-retry".into())
            .spawn(move || ctrl.retry_until_running());
        if let Err(e) = spawned {
            self.retrying_fault.store(false, Ordering::SeqCst);
            error!(self.log, "no thread to retry the release of a faulted VM; \
                send resume"; "error" => %e);
        }
    }

    fn retry_until_running(&self) {
        loop {
            retry(
                &self.run,
                || self.release_faulted(),
                thread::sleep,
                &self.log,
            );
            // One that fails gives the VM back to the retries. One that
            // works ends the process.
            while self.run.get() == VmRunState::Stopping {
                thread::sleep(CADENCE.fast);
            }
            self.retrying_fault.store(false, Ordering::SeqCst);
            // A VM that faulted anew before the store found a retry
            // running, and started none.
            if !self.run.retries_fault()
                || self.retrying_fault.swap(true, Ordering::SeqCst)
            {
                return;
            }
        }
    }
}

/// Release the pause until the guest runs, or something else took the VM
/// out of `Faulted`.
fn retry<E: std::fmt::Display>(
    run: &RunControl,
    release: impl Fn() -> Result<(), E>,
    sleep: impl Fn(Duration),
    log: &Logger,
) {
    let mut tries = 0u64;
    loop {
        sleep(if tries < u64::from(CADENCE.fast_tries) {
            CADENCE.fast
        } else {
            CADENCE.slow
        });
        tries += 1;
        match run.leave_fault(false, &release) {
            Ok(()) => {
                info!(log, "the faulted VM's pause is released; its guest \
                    runs again"; "tries" => tries);
                return;
            }
            Err(LeaveFailed::NotFaulted | LeaveFailed::Refused) => return,
            Err(LeaveFailed::Busy) => {}
            Err(LeaveFailed::Step(e)) => error!(log, "a faulted VM's pause \
                still will not release; its guest is intact and stays paused";
                "tries" => tries, "error" => %e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::super::run_state::StepFailed;
    use super::*;

    fn discard() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    fn faulted_by_a_resume() -> RunControl {
        let run = RunControl::new(VmRunState::Paused);
        let _ = run.change(VmRunState::Paused, VmRunState::Running, |_| {
            Err(StepFailed::Faulted(()))
        });
        assert_eq!(run.get(), VmRunState::Faulted);
        run
    }

    #[test]
    fn a_release_that_works_later_brings_the_guest_back() {
        let run = faulted_by_a_resume();
        let calls = Cell::new(0);
        let waits = RefCell::new(Vec::new());
        let release = || {
            calls.set(calls.get() + 1);
            if calls.get() < 8 {
                Err("EBUSY")
            } else {
                Ok(())
            }
        };

        retry(&run, release, |d| waits.borrow_mut().push(d), &discard());

        assert_eq!(run.get(), VmRunState::Running);
        assert!(!run.held());
        assert_eq!(calls.get(), 8);
        let waits = waits.into_inner();
        assert_eq!(waits[0], CADENCE.fast);
        assert_eq!(waits[7], CADENCE.slow);
    }

    #[test]
    fn a_stop_between_two_tries_ends_them() {
        let run = faulted_by_a_resume();
        let (sleeps, tries) = (Cell::new(0), Cell::new(0));
        let sleep = |_| {
            sleeps.set(sleeps.get() + 1);
            if sleeps.get() == 2 {
                let ok = || Ok::<(), ()>(());
                run.stop(Duration::ZERO, ok, ok, ok).expect("stop");
            }
        };
        let release = || {
            tries.set(tries.get() + 1);
            Err::<(), _>("EBUSY")
        };

        retry(&run, release, sleep, &discard());

        assert_eq!(tries.get(), 1);
        assert_eq!(run.get(), VmRunState::Stopping);
    }
}
