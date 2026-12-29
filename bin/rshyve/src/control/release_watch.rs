// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An alert for a pause release that hangs in its ioctl.
//!
//! It only reports. The guest may exist nowhere but in this process, so
//! the release is left to finish however long it takes. A VM that a stop
//! owns gets its deadline from [`super::reap`].

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use slog::{error, warn, Logger};
use vmm_migrate::VmPauseFn;

use super::VmRunState;

#[derive(Debug, Clone, Copy)]
struct Cadence {
    first: Duration,
    again: Duration,
}

/// A release takes well under a second.
const ALERT: Cadence = Cadence {
    first: Duration::from_secs(10),
    again: Duration::from_secs(300),
};

type Work = Box<dyn FnOnce() + Send>;
type Spawn<'a> = &'a dyn Fn(Work) -> io::Result<()>;

fn spawn_alert(work: Work) -> io::Result<()> {
    thread::Builder::new()
        .name("release-alert".into())
        .spawn(work)
        .map(drop)
}

#[derive(Default)]
pub(super) struct ReleaseWatch {
    /// The releases reported as hung. A count, as the thread of one that
    /// returned can still end after the next one hangs.
    hung: Arc<AtomicUsize>,
}

impl ReleaseWatch {
    /// Whether a release has been in the kernel for longer than it should.
    pub(super) fn hung(&self) -> bool {
        self.hung.load(Ordering::Acquire) > 0
    }

    /// Run `release`, and log while it hangs. `state` is read for each
    /// line, as a stop can claim the VM in the meantime.
    pub(super) fn run<T>(
        &self,
        state: impl Fn() -> VmRunState + Send + 'static,
        release: impl FnOnce() -> T,
        log: &Logger,
    ) -> T {
        self.run_with(ALERT, &spawn_alert, state, release, log)
    }

    fn run_with<T>(
        &self,
        cadence: Cadence,
        spawn: Spawn<'_>,
        state: impl Fn() -> VmRunState + Send + 'static,
        release: impl FnOnce() -> T,
        log: &Logger,
    ) -> T {
        let (returned, watched) = mpsc::channel::<()>();
        let hung = Arc::clone(&self.hung);
        let alert_log = log.clone();
        if let Err(e) = spawn(Box::new(move || {
            alert(cadence, &watched, &hung, &state, &alert_log);
        })) {
            // The guest waits for this release, so it goes ahead.
            warn!(log, "no thread to watch a pause release"; "error" => %e);
        }
        let result = release();
        drop(returned);
        result
    }
}

/// The last resume of an import at boot, with a hang logged. No
/// controller exists yet to report it in `status`.
pub(crate) fn watch_import_resume(resume: VmPauseFn, log: Logger) -> VmPauseFn {
    let watch = ReleaseWatch::default();
    Box::new(move || watch.run(|| VmRunState::ImportCommitted, &resume, &log))
}

/// Ends when the other end of `returned` is dropped.
fn alert(
    cadence: Cadence,
    returned: &mpsc::Receiver<()>,
    hung: &AtomicUsize,
    state: &impl Fn() -> VmRunState,
    log: &Logger,
) {
    let began = Instant::now();
    let mut wait = cadence.first;
    let mut reported = false;
    while returned.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
        if !std::mem::replace(&mut reported, true) {
            hung.fetch_add(1, Ordering::AcqRel);
        }
        wait = cadence.again;
        let state = state();
        let held_secs = began.elapsed().as_secs();
        if matches!(state, VmRunState::Stopping | VmRunState::Stopped) {
            error!(log, "a stopping VM's pause release hangs in the kernel";
                "held_secs" => held_secs);
        } else {
            error!(log, "a pause release hangs in the kernel; the guest is \
                intact and stays paused until it returns. A stop or a \
                restart now loses the guest's memory";
                "state" => ?state, "held_secs" => held_secs);
        }
    }
    if reported {
        hung.fetch_sub(1, Ordering::AcqRel);
        warn!(log, "the hung pause release returned";
            "held_secs" => began.elapsed().as_secs());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOON: Cadence = Cadence {
        first: Duration::from_millis(5),
        again: Duration::from_millis(5),
    };
    const HANG: Duration = Duration::from_secs(10);

    fn discard() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    fn until(done: impl Fn() -> bool) -> bool {
        let end = Instant::now() + HANG;
        while !done() {
            if Instant::now() >= end {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    #[test]
    fn a_hung_release_is_reported_until_it_returns() {
        let watch = ReleaseWatch::default();
        let seen = watch.run_with(
            SOON,
            &spawn_alert,
            || VmRunState::Migrating,
            || until(|| watch.hung()),
            &discard(),
        );
        assert!(seen, "the hang was never reported");
        assert!(until(|| !watch.hung()), "the report outlived the hang");
    }

    #[test]
    fn another_release_that_returns_leaves_the_report() {
        let watch = ReleaseWatch::default();
        let seen = watch.run_with(
            SOON,
            &spawn_alert,
            || VmRunState::Migrating,
            || {
                assert!(until(|| watch.hung()));
                watch.run_with(
                    ALERT,
                    &spawn_alert,
                    || VmRunState::Running,
                    || (),
                    &discard(),
                );
                thread::sleep(Duration::from_millis(50));
                watch.hung()
            },
            &discard(),
        );
        assert!(seen, "the report of the hung release is gone");
        assert!(until(|| !watch.hung()));
    }

    #[test]
    fn a_prompt_release_is_not_reported() {
        let watch = ReleaseWatch::default();
        let out = watch.run(|| VmRunState::Running, || 7, &discard());
        assert_eq!(out, 7);
        assert!(!watch.hung());
    }

    #[test]
    fn a_host_with_no_thread_left_still_gets_its_release() {
        let watch = ReleaseWatch::default();
        let none = |_: Work| Err(io::Error::from(io::ErrorKind::WouldBlock));
        let out = watch.run_with(
            SOON,
            &none,
            || VmRunState::Migrating,
            || true,
            &discard(),
        );
        assert!(out);
    }
}
