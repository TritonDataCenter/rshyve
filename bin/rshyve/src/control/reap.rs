// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Retrying a pause release that nobody else will retry.

use std::io;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use slog::{error, Logger};

#[derive(Debug, Clone, Copy)]
pub(super) struct Cadence {
    pub(super) fast_tries: u32,
    pub(super) fast: Duration,
    pub(super) slow: Duration,
    /// How long the pause may stay held, from the first try on, before
    /// the process ends.
    pub(super) give_up_after: Duration,
}

/// Slow retries keep a release that fails for good out of the log.
pub(super) const CADENCE: Cadence = Cadence {
    fast_tries: 5,
    fast: Duration::from_secs(2),
    slow: Duration::from_secs(30),
    give_up_after: RELEASE_GIVE_UP,
};

/// A held pause keeps the guest's whole memory on this node. Past this
/// the process ends, and the zone's restart policy and the instance's
/// autodestruct reclaim it.
const RELEASE_GIVE_UP: Duration = Duration::from_secs(300);

/// How often a wait between retries looks for a release made elsewhere.
const REAP_POLL: Duration = Duration::from_millis(250);

/// How long the deadline waits for a lock on the pause to come free. A
/// stop that is about to succeed holds it for less, and a release hung
/// in its ioctl holds it for good.
const BUSY_GRACE: Duration = Duration::from_secs(2);
const BUSY_POLL: Duration = Duration::from_millis(20);

type GiveUp = Box<dyn FnOnce() + Send>;
/// Whether the pause is still held, or `None` while its lock is taken.
type StillHeld = Box<dyn Fn() -> Option<bool> + Send>;

struct Charge {
    still_held: StillHeld,
    give_up: GiveUp,
}

enum Arm {
    Armed(Charge),
    Disarmed,
    Fired,
}

type Shared = (Mutex<Arm>, Condvar);

/// Runs `give_up` once its clock runs out, from a thread of its own,
/// unless dropped first or the pause is no longer held.
///
/// WHY a thread: a release can hang in its ioctl, and a check made by
/// the reaper between releases would then never run.
struct Deadline {
    shared: Arc<Shared>,
    at: Instant,
    watched: bool,
}

impl Deadline {
    fn new(at: Instant, charge: Charge) -> Self {
        Self {
            shared: Arc::new((Mutex::new(Arm::Armed(charge)), Condvar::new())),
            at,
            watched: false,
        }
    }

    /// Start the timer thread, unless it runs. False when the host has no
    /// thread for it.
    fn watch(&mut self, spawn: Spawn<'_>, log: &Logger) -> bool {
        if !self.watched {
            let (shared, at) = (Arc::clone(&self.shared), self.at);
            match spawn(Box::new(move || watch(&shared, at))) {
                Ok(()) => self.watched = true,
                Err(e) => error!(log, "no timer for the release deadline";
                    "error" => %e),
            }
        }
        self.watched
    }

    fn left(&self) -> Duration {
        self.at.saturating_duration_since(Instant::now())
    }

    fn fire(&self) {
        fire(&self.shared);
    }

    /// The deadline ran: the process is ending, or the pause was already
    /// gone.
    fn fired(&self) -> bool {
        matches!(*lock(&self.shared), Arm::Fired)
    }
}

type Work = Box<dyn FnOnce() + Send>;
/// How the deadline gets its thread. A function, so that a test can have
/// a host with no thread left.
type Spawn<'a> = &'a dyn Fn(Work) -> io::Result<()>;

fn spawn_timer(work: Work) -> io::Result<()> {
    thread::Builder::new()
        .name("release-deadline".into())
        .spawn(work)
        .map(drop)
}

impl Drop for Deadline {
    fn drop(&mut self) {
        let mut arm = lock(&self.shared);
        if matches!(*arm, Arm::Armed(_)) {
            *arm = Arm::Disarmed;
        }
        self.shared.1.notify_all();
    }
}

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, Arm> {
    shared.0.lock().unwrap_or_else(PoisonError::into_inner)
}

fn watch(shared: &Shared, at: Instant) {
    let mut arm = lock(shared);
    while matches!(*arm, Arm::Armed(_)) {
        let left = at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            drop(arm);
            fire(shared);
            return;
        }
        arm = shared
            .1
            .wait_timeout(arm, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// Run `give_up`, unless it ran, was disarmed, or the pause is gone. The
/// reaper sees a release made elsewhere only when it looks, so one made
/// just before the deadline must not end the process.
fn fire(shared: &Shared) {
    let mut arm = lock(shared);
    if !matches!(*arm, Arm::Armed(_)) {
        return;
    }
    if let Arm::Armed(charge) = std::mem::replace(&mut *arm, Arm::Fired) {
        drop(arm);
        if held_for_good(&charge.still_held) {
            (charge.give_up)();
        }
    }
}

fn held_for_good(still_held: &StillHeld) -> bool {
    let until = Instant::now() + BUSY_GRACE;
    loop {
        match still_held() {
            Some(held) => return held,
            None if Instant::now() >= until => return true,
            None => thread::sleep(BUSY_POLL),
        }
    }
}

/// The process's end, once a pause has been held for `after` from
/// `since`.
fn deadline(
    since: Instant,
    after: Duration,
    still_held: impl Fn() -> Option<bool> + Send + 'static,
    give_up: impl FnOnce() + Send + 'static,
    log: &Logger,
) -> Deadline {
    let log = log.clone();
    let give_up = Box::new(move || {
        error!(log, "a held pause would not release; ending the \
            process so the node gets the guest's memory back";
            "held_secs" => after.as_secs());
        give_up();
    });
    let still_held = Box::new(still_held);
    Deadline::new(
        since + after,
        Charge {
            still_held,
            give_up,
        },
    )
}

/// Make the first release of a stopping VM's pause, begun at `since`,
/// under the deadline that [`reap`] keeps for the ones after it. An error
/// leaves the pause held, for [`reap`] to retry.
pub(super) fn release_once(
    since: Instant,
    release: impl FnOnce() -> anyhow::Result<()>,
    still_held: impl Fn() -> Option<bool> + Send + 'static,
    give_up: impl FnOnce() + Send + 'static,
    log: &Logger,
) -> anyhow::Result<()> {
    let deadline = deadline(since, RELEASE_GIVE_UP, still_held, give_up, log);
    release_under(deadline, &spawn_timer, release, log)
}

fn release_under(
    mut deadline: Deadline,
    spawn: Spawn<'_>,
    release: impl FnOnce() -> anyhow::Result<()>,
    log: &Logger,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        deadline.watch(spawn, log),
        "no thread to time the release"
    );
    release()
}

/// What [`reap`] works on.
pub(super) struct Pause<M, R, H> {
    /// Whether the pause still needs its release, or `None` while its
    /// lock is taken. A stop hung in a release of its own holds that lock
    /// for good, so neither this nor `still_held` waits for it.
    pub(super) must_reap: M,
    pub(super) release: R,
    /// `must_reap` for the deadline's thread.
    pub(super) still_held: H,
}

/// Retry `release` while `must_reap`. `stuck` is told when the fast
/// tries are spent, and again when the retries end. `give_up` runs once
/// the pause has been held for `give_up_after` from `since`, even when a
/// release is hung, the first one included; in production it does not
/// return.
pub(super) fn reap<E: std::fmt::Display>(
    since: Instant,
    cadence: Cadence,
    pause: Pause<
        impl Fn() -> Option<bool>,
        impl Fn() -> Result<(), E>,
        impl Fn() -> Option<bool> + Send + 'static,
    >,
    stuck: impl Fn(bool),
    give_up: impl FnOnce() + Send + 'static,
    log: &Logger,
) {
    reap_with(&spawn_timer, since, cadence, pause, stuck, give_up, log);
}

/// The same, over a caller-supplied spawn for the deadline's thread.
fn reap_with<E: std::fmt::Display>(
    spawn: Spawn<'_>,
    since: Instant,
    cadence: Cadence,
    pause: Pause<
        impl Fn() -> Option<bool>,
        impl Fn() -> Result<(), E>,
        impl Fn() -> Option<bool> + Send + 'static,
    >,
    stuck: impl Fn(bool),
    give_up: impl FnOnce() + Send + 'static,
    log: &Logger,
) {
    let Pause {
        must_reap,
        release,
        still_held,
    } = pause;
    let mut deadline =
        deadline(since, cadence.give_up_after, still_held, give_up, log);
    let mut attempt: u64 = 0;
    loop {
        let held = must_reap();
        if held == Some(false) {
            break;
        }
        if deadline.fired() {
            // The status keeps saying why until the process ends.
            return;
        }
        attempt += 1;
        // A release can hang for good, so none starts before the thread
        // that would end it. With no thread to be had, the deadline is
        // still checked below.
        if deadline.watch(spawn, log) && held == Some(true) {
            match release() {
                Ok(()) => break,
                Err(e) => error!(log, "failed to release a held pause";
                    "attempt" => attempt, "error" => %e),
            }
        }
        let left = deadline.left();
        if left.is_zero() {
            deadline.fire();
            continue;
        }
        let wait = if attempt < u64::from(cadence.fast_tries) {
            cadence.fast
        } else {
            if attempt == u64::from(cadence.fast_tries) {
                error!(log, "a held pause will not release; the VM cannot \
                    finish its stop, retrying slowly";
                    "retry_secs" => cadence.slow.as_secs());
                stuck(true);
            }
            cadence.slow
        };
        sleep_while(wait.min(left), &|| {
            !deadline.fired() && must_reap() != Some(false)
        });
    }
    stuck(false);
}

/// Sleep for `total`, or less once `held` turns false.
fn sleep_while(total: Duration, held: &impl Fn() -> bool) {
    let mut left = total;
    while !left.is_zero() && held() {
        let slice = left.min(REAP_POLL);
        thread::sleep(slice);
        left -= slice;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    const NOW: Cadence = Cadence {
        fast_tries: 2,
        fast: Duration::ZERO,
        slow: Duration::ZERO,
        give_up_after: Duration::from_secs(3600),
    };

    /// A pause whose deadline finds it as `must_reap` does.
    fn pause<R>(
        must_reap: impl Fn() -> bool,
        release: R,
    ) -> Pause<
        impl Fn() -> Option<bool>,
        R,
        impl Fn() -> Option<bool> + Send + 'static,
    > {
        Pause {
            must_reap: move || Some(must_reap()),
            release,
            still_held: || Some(true),
        }
    }

    fn never() {
        panic!("gave up");
    }

    fn discard() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    const HANG: Duration = Duration::from_secs(10);

    #[test]
    fn a_release_is_retried_past_the_fast_tries() {
        let calls = AtomicUsize::new(0);
        let release = || match calls.fetch_add(1, Ordering::AcqRel) {
            0..=7 => Err("EBUSY"),
            _ => Ok(()),
        };
        reap(
            Instant::now(),
            NOW,
            pause(|| true, release),
            |_| {},
            never,
            &discard(),
        );
        assert_eq!(calls.load(Ordering::Acquire), 9);
    }

    #[test]
    fn the_retries_end_once_nothing_is_left() {
        let calls = AtomicUsize::new(0);
        let release = || {
            calls.fetch_add(1, Ordering::AcqRel);
            Err("EBUSY")
        };
        let held = || calls.load(Ordering::Acquire) < 3;
        reap(
            Instant::now(),
            NOW,
            pause(held, release),
            |_| {},
            never,
            &discard(),
        );
        assert_eq!(calls.load(Ordering::Acquire), 3);
    }

    #[test]
    fn nothing_is_released_when_nothing_is_held() {
        let release = || -> Result<(), &str> { panic!("released") };
        reap(
            Instant::now(),
            NOW,
            pause(|| false, release),
            |_| {},
            never,
            &discard(),
        );
    }

    #[test]
    fn a_release_that_keeps_failing_is_reported() {
        // Otherwise a stopped VM sits in `stopping` with nothing saying
        // why.
        let calls = AtomicUsize::new(0);
        let reports = Mutex::new(Vec::new());
        let release = || match calls.fetch_add(1, Ordering::AcqRel) {
            0..=3 => Err("EBUSY"),
            _ => Ok(()),
        };
        reap(
            Instant::now(),
            NOW,
            pause(|| true, release),
            |stuck| reports.lock().expect("reports").push(stuck),
            never,
            &discard(),
        );
        assert_eq!(*reports.lock().expect("reports"), [true, false]);
    }

    #[test]
    fn a_release_that_fails_for_too_long_ends_the_process() {
        let reports = Mutex::new(Vec::new());
        let (gave_up_tx, gave_up) = mpsc::channel();
        let release = || {
            thread::sleep(Duration::from_millis(1));
            Err("EBUSY")
        };
        reap(
            Instant::now(),
            Cadence {
                give_up_after: Duration::from_millis(50),
                ..NOW
            },
            pause(|| true, release),
            |stuck| reports.lock().expect("reports").push(stuck),
            move || gave_up_tx.send(()).expect("gave up"),
            &discard(),
        );
        gave_up.recv_timeout(HANG).expect("the process ended");
        // The status keeps saying why until the process ends.
        assert!(!reports.lock().expect("reports").contains(&false));
    }

    /// The very first release can be the one that hangs.
    #[test]
    fn a_hung_release_still_ends_the_process() {
        for fails_first in [0, 1] {
            let (gave_up_tx, gave_up) = mpsc::channel();
            let (hung_tx, hung) = mpsc::channel();
            let (unblock, blocked) = mpsc::channel::<()>();
            let blocked = Mutex::new(blocked);
            let reports = Mutex::new(Vec::new());
            let calls = AtomicUsize::new(0);
            thread::scope(|s| {
                let reaper = s.spawn(|| {
                    let release = || {
                        if calls.fetch_add(1, Ordering::AcqRel) >= fails_first {
                            hung_tx.send(()).expect("hung");
                            let _ = blocked.lock().expect("blocked").recv();
                        }
                        Err("EBUSY")
                    };
                    // The deadline ends the process only under a release
                    // that has started and not returned.
                    let pause = Pause {
                        must_reap: || Some(true),
                        release,
                        still_held: move || {
                            Some(hung.recv_timeout(HANG).is_ok())
                        },
                    };
                    reap(
                        Instant::now(),
                        Cadence {
                            give_up_after: Duration::from_millis(500),
                            ..NOW
                        },
                        pause,
                        |stuck| reports.lock().expect("reports").push(stuck),
                        move || gave_up_tx.send(()).expect("gave up"),
                        &discard(),
                    );
                });
                gave_up
                    .recv_timeout(HANG)
                    .expect("the deadline fired under a hung release");
                assert!(!reaper.is_finished(), "the release returned");
                drop(unblock);
                reaper.join().expect("the reaper");
            });
            assert_eq!(calls.load(Ordering::Acquire), fails_first + 1);
            assert!(!reports.lock().expect("reports").contains(&false));
        }
    }

    /// The release a migration makes as it ends, before any retry.
    #[test]
    fn a_first_release_that_hangs_ends_the_process() {
        let (gave_up_tx, gave_up) = mpsc::channel();
        let (unblock, blocked) = mpsc::channel::<()>();
        let timed = deadline(
            Instant::now(),
            Duration::from_millis(20),
            || None,
            move || gave_up_tx.send(()).expect("gave up"),
            &discard(),
        );
        thread::scope(|s| {
            let releasing = s.spawn(move || {
                let release = || {
                    let _ = blocked.recv();
                    Ok(())
                };
                release_under(timed, &spawn_timer, release, &discard())
            });
            gave_up.recv_timeout(HANG).expect("the process ended");
            assert!(!releasing.is_finished(), "the release returned");
            drop(unblock);
        });
    }

    #[test]
    fn a_first_release_without_its_timer_is_left_to_the_retries() {
        let timed =
            deadline(Instant::now(), HANG, || Some(true), never, &discard());
        let no_thread = |_: Work| Err(io::Error::from(io::ErrorKind::Other));
        let release = || panic!("released");
        release_under(timed, &no_thread, release, &discard())
            .expect_err("nothing would end a release that hung");
    }

    /// The retries go on with the time the first try left them.
    #[test]
    fn the_first_try_and_the_retries_share_one_limit() {
        const LIMIT: Duration = Duration::from_secs(60);
        let (gave_up_tx, gave_up) = mpsc::channel();
        let began = Instant::now();
        let Some(since) = began.checked_sub(LIMIT) else {
            return;
        };
        reap(
            since,
            Cadence {
                give_up_after: LIMIT,
                ..NOW
            },
            pause(|| true, || Err("EBUSY")),
            |_| {},
            move || gave_up_tx.send(()).expect("gave up"),
            &discard(),
        );
        gave_up.recv_timeout(HANG).expect("the process ended");
        assert!(began.elapsed() < LIMIT, "a new limit began");
    }

    /// A stop hung in its own release keeps the lock, and the host has no
    /// thread for the timer.
    #[test]
    fn a_lock_that_stays_taken_does_not_stop_the_reaper() {
        let (gave_up_tx, gave_up) = mpsc::channel();
        let pause = Pause {
            must_reap: || None,
            release: || -> Result<(), &str> { panic!("released") },
            still_held: || None,
        };
        reap_with(
            &|_| Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Instant::now(),
            Cadence {
                fast: Duration::from_millis(5),
                slow: Duration::from_millis(5),
                give_up_after: Duration::from_millis(50),
                ..NOW
            },
            pause,
            |_| {},
            move || gave_up_tx.send(()).expect("gave up"),
            &discard(),
        );
        assert_eq!(gave_up.try_recv(), Ok(()));
    }

    /// The deadline drops what would end the process, and never runs it.
    #[test]
    fn a_release_that_works_disarms_the_deadline() {
        let (gave_up_tx, gave_up) = mpsc::channel::<()>();
        let calls = AtomicUsize::new(0);
        let release = || match calls.fetch_add(1, Ordering::AcqRel) {
            0 => Err("EBUSY"),
            _ => Ok(()),
        };
        reap(
            Instant::now(),
            NOW,
            pause(|| true, release),
            |_| {},
            move || gave_up_tx.send(()).expect("gave up"),
            &discard(),
        );
        assert_eq!(
            gave_up.recv_timeout(HANG),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    fn charge(
        still_held: impl Fn() -> Option<bool> + Send + 'static,
    ) -> (Shared, mpsc::Receiver<()>) {
        let (gave_up_tx, gave_up) = mpsc::channel();
        let charge = Charge {
            still_held: Box::new(still_held),
            give_up: Box::new(move || gave_up_tx.send(()).expect("gave up")),
        };
        ((Mutex::new(Arm::Armed(charge)), Condvar::new()), gave_up)
    }

    /// The reaper has not looked yet, and the deadline runs out.
    #[test]
    fn a_pause_released_just_before_the_deadline_ends_nothing() {
        let (shared, gave_up) = charge(|| Some(false));
        watch(&shared, Instant::now());
        assert_eq!(gave_up.try_recv(), Err(mpsc::TryRecvError::Disconnected));

        // The stop that releases it holds the lock as the time runs out.
        let looks = AtomicUsize::new(0);
        let (shared, gave_up) =
            charge(move || match looks.fetch_add(1, Ordering::AcqRel) {
                0 => None,
                _ => Some(false),
            });
        watch(&shared, Instant::now());
        assert_eq!(gave_up.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    /// A release hung in its ioctl never gives the lock back.
    #[test]
    fn a_lock_that_stays_taken_does_not_stop_the_deadline() {
        let (shared, gave_up) = charge(|| None);
        watch(&shared, Instant::now());
        assert_eq!(gave_up.try_recv(), Ok(()));
    }

    /// Nothing would end a release that hung with no thread to time it.
    #[test]
    fn no_release_starts_without_its_timer() {
        let refusals = AtomicUsize::new(0);
        let released = AtomicBool::new(false);
        let spawn = |work: Work| {
            if refusals.fetch_add(1, Ordering::AcqRel) < 3 {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            spawn_timer(work)
        };
        let release = || -> Result<(), &str> {
            assert_eq!(refusals.load(Ordering::Acquire), 4);
            released.store(true, Ordering::Release);
            Ok(())
        };
        let pause = pause(|| true, release);
        reap_with(
            &spawn,
            Instant::now(),
            NOW,
            pause,
            |_| {},
            never,
            &discard(),
        );
        assert!(released.load(Ordering::Acquire));
    }

    #[test]
    fn a_host_with_no_thread_left_still_reaches_the_deadline() {
        let (gave_up_tx, gave_up) = mpsc::channel();
        let release = || -> Result<(), &str> { panic!("released") };
        reap_with(
            &|_| Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Instant::now(),
            Cadence {
                fast: Duration::from_millis(5),
                slow: Duration::from_millis(5),
                give_up_after: Duration::from_millis(50),
                ..NOW
            },
            pause(|| true, release),
            |_| {},
            move || gave_up_tx.send(()).expect("gave up"),
            &discard(),
        );
        assert_eq!(gave_up.try_recv(), Ok(()));
    }

    #[test]
    fn a_release_made_elsewhere_ends_the_wait_at_once() {
        let held = AtomicBool::new(true);
        let started = Instant::now();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                held.store(false, Ordering::Release);
            });
            reap(
                Instant::now(),
                Cadence {
                    fast_tries: 1,
                    slow: Duration::from_secs(30),
                    ..NOW
                },
                pause(|| held.load(Ordering::Acquire), || Err("EBUSY")),
                |_| {},
                never,
                &discard(),
            );
        });
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
