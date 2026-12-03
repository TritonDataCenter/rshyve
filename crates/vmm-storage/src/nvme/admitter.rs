// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The thread that takes what a hold of the state lock left in the
//! submission queues when it stopped at its budget.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::Duration;

use super::NvmeController;

/// How long the state lock is left free between two passes that each
/// stopped at the budget.
const PAUSE: Duration = Duration::from_micros(100);

#[derive(Default)]
pub(super) struct Parked {
    called: bool,
    stopped: bool,
}

#[derive(Default)]
pub(super) struct Admitter {
    parked: Mutex<Parked>,
    wake: Condvar,
}

impl Admitter {
    /// Start the thread. It keeps no controller alive, and ends once
    /// the controller is gone or [`Self::stop`] is called.
    pub(super) fn start(
        self: &Arc<Self>,
        ctrl: Weak<NvmeController>,
    ) -> io::Result<()> {
        let me = Arc::clone(self);
        thread::Builder::new()
            .name("nvme-admit".into())
            .spawn(move || me.run(&ctrl))
            .map(drop)
    }

    /// The thread stays parked while a test holds this.
    pub(super) fn lock(&self) -> MutexGuard<'_, Parked> {
        self.parked.lock().expect("nvme: admitter lock")
    }

    /// Ask for a pass. Called with the state lock released.
    pub(super) fn call(&self) {
        self.lock().called = true;
        self.wake.notify_one();
    }

    pub(super) fn stop(&self) {
        self.lock().stopped = true;
        self.wake.notify_one();
    }

    fn run(&self, ctrl: &Weak<NvmeController>) {
        loop {
            let mut parked = self.lock();
            while !parked.called && !parked.stopped {
                parked = self.wake.wait(parked).expect("nvme: admitter lock");
            }
            if parked.stopped {
                return;
            }
            parked.called = false;
            drop(parked);

            let Some(ctrl) = ctrl.upgrade() else {
                return;
            };
            let more = ctrl.admit_owed();
            drop(ctrl);
            if more {
                thread::sleep(PAUSE);
            }
        }
    }
}
