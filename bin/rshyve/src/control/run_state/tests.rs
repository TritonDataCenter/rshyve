// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Barrier};

use VmRunState::{
    Faulted, ImportCommitted, ImportFailed, ImportInDoubt, Migrating, Paused,
    Running, Stopped, Stopping,
};

fn import(run: &RunControl) -> Result<(), String> {
    run.admit_import(|| None)
}

fn ok() -> Result<(), ()> {
    Ok(())
}

fn step_ok() -> Result<(), StepFailed<()>> {
    Ok(())
}

/// Counts the calls a stop makes, so a test can say which ran.
#[derive(Default)]
struct Calls {
    order: Mutex<Vec<&'static str>>,
}

impl Calls {
    fn note(&self, what: &'static str) -> Result<(), &'static str> {
        self.order.lock().expect("calls").push(what);
        Ok(())
    }

    fn count(&self, what: &str) -> usize {
        self.order
            .lock()
            .expect("calls")
            .iter()
            .filter(|w| **w == what)
            .count()
    }

    /// Holds, latches and releases.
    fn counts(&self) -> (usize, usize, usize) {
        (
            self.count("hold"),
            self.count("latch"),
            self.count("release"),
        )
    }
}

fn stop(
    run: &RunControl,
    calls: &Calls,
) -> Result<(), StopFailure<&'static str>> {
    run.stop(
        STOP_WAIT,
        || calls.note("hold"),
        || calls.note("latch"),
        || calls.note("release"),
    )
}

#[test]
fn shutdown_reserves_one_grace_period_but_allows_forced_stop() {
    let run = RunControl::new(Running);
    run.begin_shutdown(None, Duration::ZERO)
        .expect("first request");
    assert_eq!(run.shutdown_deadline(), None);
    run.begin_shutdown(NonZeroU32::new(5), Duration::ZERO)
        .expect("add timeout");
    let first = run.shutdown_deadline().expect("deadline armed");
    run.begin_shutdown(NonZeroU32::new(90), Duration::ZERO)
        .expect("repeat request");
    run.begin_shutdown(None, Duration::ZERO)
        .expect("untimed repeat");
    assert_eq!(run.shutdown_deadline(), Some(first));
    assert_eq!(run.get(), VmRunState::PoweringOff);
    assert_eq!(
        serde_json::to_string(&run.get()).expect("state"),
        "\"stopping\""
    );
    assert!(run.change(Running, Paused, |_| step_ok()).is_err());
    assert!(run.admit_source(|| None).is_err());

    let calls = Calls::default();
    stop(&run, &calls).expect("a forced stop must still latch");
    assert_eq!(calls.counts(), (0, 1, 0));
    assert_eq!(run.get(), Stopping);
    assert!(matches!(
        run.begin_shutdown(None, Duration::ZERO),
        Err(ShutdownError::WrongState(Stopping))
    ));
}

#[test]
fn an_acpi_request_cannot_take_a_parked_or_migrating_vm() {
    for run in [RunControl::new(Paused), parked_source()] {
        let state = run.get();
        assert!(
            matches!(run.begin_shutdown(NonZeroU32::new(1), Duration::ZERO),
            Err(ShutdownError::WrongState(seen)) if seen == state)
        );
        assert_eq!(run.shutdown_deadline(), None);
        assert_eq!(run.get(), state);
        assert!(run.held());
    }
}

#[test]
fn busy_shutdown_leaves_the_vm_and_deadline_untouched() {
    let run = RunControl::new(Running);
    let _hold = run.lock_changing();
    assert_eq!(
        run.begin_shutdown(NonZeroU32::new(5), Duration::ZERO),
        Err(ShutdownError::Busy)
    );
    assert_eq!(run.get(), Running);
    assert_eq!(run.shutdown_deadline(), None);
}

/// A source that got as far as its vCPU pause.
fn parked_source() -> RunControl {
    let run = RunControl::new(Running);
    run.admit_source(|| None).expect("claim");
    run.park_migration(ok).expect("parked");
    run
}

/// Wait until a stop on another thread is blocked on `changing`.
fn wait_for_a_blocked_stop(run: &RunControl) {
    while run.contended.load(Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }
}

#[test]
fn an_import_cannot_claim_a_vm_that_is_still_pausing() {
    // The state already says Paused while the devices are parking.
    let run = RunControl::new(Running);
    run.change(Running, Paused, |held| {
        assert_eq!(run.get(), Paused);
        assert_eq!(import(&run), Err(CHANGE_IN_PROGRESS.to_string()));
        *held = true;
        step_ok()
    })
    .expect("pause");

    import(&run).expect("fully paused");
    assert_eq!(run.get(), Migrating);
}

#[test]
fn an_import_cannot_claim_a_vm_that_is_resuming() {
    let run = RunControl::new(Paused);
    run.change(Paused, Running, |held| {
        assert_eq!(import(&run), Err(CHANGE_IN_PROGRESS.to_string()));
        *held = false;
        step_ok()
    })
    .expect("resume");

    assert!(import(&run).is_err());
    assert_eq!(run.get(), Running);
}

#[test]
fn a_resume_after_an_import_claim_leaves_it_migrating() {
    let run = RunControl::new(Paused);
    import(&run).expect("claim");

    let resumed =
        run.change(Paused, Running, |_| -> Result<(), StepFailed<()>> {
            panic!("a resume must not touch a migrating VM")
        });

    assert_eq!(resumed, Err(ChangeFailed::WrongState));
    assert_eq!(run.get(), Migrating);
}

#[test]
fn a_second_import_is_refused() {
    let run = RunControl::new(Paused);
    import(&run).expect("first");
    assert!(import(&run).is_err());
    assert_eq!(run.get(), Migrating);
}

#[test]
fn of_racing_imports_exactly_one_wins() {
    for _ in 0..200 {
        let run = Arc::new(RunControl::new(Paused));
        let start = Arc::new(Barrier::new(2));
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let run = Arc::clone(&run);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    import(&run).is_ok()
                })
            })
            .collect();
        let wins = racers
            .into_iter()
            .map(|r| r.join().expect("racer"))
            .filter(|won| *won)
            .count();
        assert_eq!(wins, 1);
    }
}

#[test]
fn a_refused_import_leaves_the_vm_paused() {
    let run = RunControl::new(Paused);
    let refused = run.admit_import(|| Some("blocked".to_string()));
    assert_eq!(refused, Err("blocked".to_string()));
    assert_eq!(run.get(), Paused);
    assert!(!run.topology.ejects_held());
}

#[test]
fn ejects_wait_for_the_whole_import() {
    // The import restores into the device set it was admitted with.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    assert!(run.topology.ejects_held());

    run.end_migration(ok).expect("ended");
    assert!(!run.topology.ejects_held());
}

#[test]
fn ejects_wait_for_a_migrated_source_to_hand_off() {
    let run = parked_source();
    assert!(run.topology.ejects_held());
    run.hand_off(ok).expect("handed off");
    assert!(!run.topology.ejects_held());
}

#[test]
fn a_source_refusal_runs_under_the_topology_lock_and_rolls_back() {
    let run = RunControl::new(Running);
    let refused = run.admit_source(|| {
        assert_eq!(run.get(), Migrating);
        assert!(run.topology.is_held(), "topology not held");
        Some("grew".to_string())
    });
    assert_eq!(refused, Err("grew".to_string()));
    assert_eq!(run.get(), Running);
    assert!(!run.topology.ejects_held());
}

#[test]
fn an_import_refusal_runs_under_the_topology_lock() {
    let run = RunControl::new(Paused);
    run.admit_import(|| {
        assert!(run.topology.is_held(), "topology not held");
        None
    })
    .expect("admitted");
}

#[test]
fn a_source_cannot_claim_a_vm_that_is_resuming() {
    let run = RunControl::new(Paused);
    run.change(Paused, Running, |held| {
        let claimed = run.admit_source(|| None);
        assert_eq!(claimed, Err(CHANGE_IN_PROGRESS.to_string()));
        *held = false;
        step_ok()
    })
    .expect("resume");
    run.admit_source(|| None).expect("running");
}

#[test]
fn a_stop_during_a_source_refusal_waits_for_it() {
    let run = RunControl::new(Running);
    let calls = Calls::default();
    std::thread::scope(|s| {
        let refused = run.admit_source(|| {
            s.spawn(|| stop(&run, &calls).expect("stop"));
            wait_for_a_blocked_stop(&run);
            assert_eq!(calls.counts(), (0, 0, 0), "a stop ran inside it");
            Some("grew".to_string())
        });
        assert!(refused.is_err());
    });
    // The claim rolled back first, so the stop found a running VM.
    assert_eq!(calls.counts(), (0, 1, 0));
    assert_eq!(run.get(), Stopping);
}

#[test]
fn a_failed_pause_rolls_back_before_a_stop_runs() {
    let run = RunControl::new(Running);
    let failed =
        run.change(Running, Paused, |_| Err(StepFailed::Undone("stuck")));
    assert_eq!(failed, Err(ChangeFailed::Step("stuck")));
    assert_eq!(run.get(), Running);

    let calls = Calls::default();
    std::thread::scope(|s| {
        let failed = run.change(Running, Paused, |_| {
            s.spawn(|| stop(&run, &calls).expect("stop"));
            wait_for_a_blocked_stop(&run);
            Err(StepFailed::Undone("stuck"))
        });
        assert_eq!(failed, Err(ChangeFailed::Step("stuck")));
    });
    assert_eq!(calls.counts(), (0, 1, 0));
    assert_eq!(run.get(), Stopping);
}

#[test]
fn a_stop_waits_for_a_pause_in_progress_and_releases_its_hold() {
    // Paused is published before the vCPUs park. A stop that ran then
    // would see no pause to release, and the pause that lands after it
    // would hold the vCPUs away from the suspend for ever.
    let run = RunControl::new(Running);
    let calls = Calls::default();
    std::thread::scope(|s| {
        run.change(Running, Paused, |held| {
            s.spawn(|| stop(&run, &calls).expect("stop"));
            wait_for_a_blocked_stop(&run);
            assert_eq!(calls.counts(), (0, 0, 0), "a stop ran inside a pause");
            *held = true;
            step_ok()
        })
        .expect("pause");
    });

    assert_eq!(calls.counts(), (0, 1, 1));
    assert_eq!(run.get(), Stopping);
    assert!(!run.held());
}

#[test]
fn a_stop_gives_up_on_a_change_that_outlasts_its_wait() {
    // The SIGTERM watchdog calls the stop, and its budgets must run.
    let run = RunControl::new(Running);
    run.change(Running, Paused, |held| {
        std::thread::scope(|s| {
            let late = s
                .spawn(|| run.stop(Duration::from_millis(20), ok, ok, ok))
                .join()
                .expect("stop thread");
            assert_eq!(late, Err(StopFailure::Busy));
        });
        *held = true;
        step_ok()
    })
    .expect("pause");
    assert_eq!(run.get(), Paused);
}

#[test]
fn a_pause_runs_under_the_topology_lock() {
    // A hot-add holds it from its Running check to its last step, so
    // the device set a pause parks is the whole set.
    let run = RunControl::new(Running);
    run.change(Running, Paused, |held| {
        assert!(run.topology.is_held(), "topology not held");
        *held = true;
        step_ok()
    })
    .expect("pause");
}

#[test]
fn a_stop_parks_a_running_source_before_it_latches() {
    // Its vCPUs would reach the suspend at once and teardown would run
    // under the migration thread.
    let run = RunControl::new(Running);
    run.admit_source(|| None).expect("claim");
    let calls = Calls::default();

    stop(&run, &calls).expect("stop");

    assert_eq!(*calls.order.lock().expect("calls"), ["hold", "latch"]);
    assert!(run.held());
    assert!(run.cancelled());
    let refused = run.park_migration(|| -> Result<(), ()> {
        panic!("paused a stopping VM")
    });
    assert_eq!(refused, Err(None));

    let end = Calls::default();
    assert_eq!(run.end_migration(|| end.note("release")), Ok(false));
    assert_eq!(end.counts(), (0, 0, 1));
    assert_eq!(run.get(), Stopping);
    assert!(!run.held());
}

#[test]
fn a_stop_cancels_a_paused_source_and_leaves_the_release_to_it() {
    let run = parked_source();
    let calls = Calls::default();
    stop(&run, &calls).expect("stop");
    assert_eq!(calls.counts(), (0, 1, 0), "released under the migration");
    assert!(run.cancelled());

    assert!(!run.commit(), "committed after a stop");
    assert_eq!(
        run.release_migration(
            || -> Result<(), ()> { panic!("released") },
            || true
        ),
        Err(None)
    );

    let end = Calls::default();
    assert_eq!(run.end_migration(|| end.note("release")), Ok(false));
    assert_eq!(end.counts(), (0, 0, 1));
    assert!(!run.held());
}

#[test]
fn a_stop_cancels_an_import_and_leaves_the_release_to_it() {
    // The import runs on a VM the operator paused, so its vCPUs are
    // parked although the state is not Paused.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    let calls = Calls::default();

    stop(&run, &calls).expect("stop");

    assert_eq!(calls.counts(), (0, 1, 0));
    assert!(run.cancelled());
    assert!(!run.commit(), "committed after a stop");
    let end = Calls::default();
    assert_eq!(run.end_migration(|| end.note("release")), Ok(false));
    assert_eq!(end.counts(), (0, 0, 1));
    assert_eq!(run.get(), Stopping);
}

#[test]
fn a_second_stop_during_a_migration_releases_nothing() {
    // The watchdog's halt follows its poweroff.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    stop(&run, &Calls::default()).expect("first");
    let second = Calls::default();
    stop(&run, &second).expect("second");
    assert_eq!(second.counts(), (0, 0, 0));
    assert!(run.held());
}

#[test]
fn a_stop_after_the_destination_commit_leaves_it_to_finish() {
    // The import still resumes the devices, so teardown has to wait.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    assert!(run.commit());
    let calls = Calls::default();

    stop(&run, &calls).expect("stop");

    assert_eq!(calls.counts(), (0, 1, 0));
    assert!(!run.cancelled());
    assert_eq!(
        run.release_migration(
            || -> Result<(), ()> { panic!("released") },
            || true
        ),
        Err(None)
    );
    let end = Calls::default();
    assert_eq!(run.end_migration(|| end.note("release")), Ok(false));
    assert_eq!(end.counts(), (0, 0, 1));
}

#[test]
fn a_stop_after_the_source_commit_waits_for_the_handover() {
    // A release now would let teardown cut off the commit the
    // destination is waiting for.
    let run = parked_source();
    assert!(run.commit());
    let calls = Calls::default();

    stop(&run, &calls).expect("stop");

    assert_eq!(calls.counts(), (0, 1, 0));
    assert!(!run.cancelled());
    let end = Calls::default();
    assert_eq!(run.hand_off(|| end.note("release")), Ok(false));
    assert_eq!(end.counts(), (0, 0, 1));
    assert_eq!(run.get(), Stopping);
    assert!(!run.topology.ejects_held());
}

#[test]
fn an_unconfirmed_source_lets_ejects_go_and_waits_for_a_stop() {
    let run = parked_source();
    assert!(run.commit());
    assert_eq!(
        run.end_committed(|| -> Result<(), ()> { panic!("released") }),
        Ok(true)
    );
    assert_eq!(run.get(), Migrating);
    assert!(run.held());
    assert!(!run.topology.ejects_held());

    let calls = Calls::default();
    stop(&run, &calls).expect("stop");
    assert_eq!(calls.counts(), (0, 1, 1));
}

#[test]
fn an_unconfirmed_source_gives_a_stop_its_pause_back() {
    let run = parked_source();
    assert!(run.commit());
    stop(&run, &Calls::default()).expect("stop");
    let end = Calls::default();
    assert_eq!(run.end_committed(|| end.note("release")), Ok(false));
    assert_eq!(end.counts(), (0, 0, 1));
    assert!(!run.held());
    assert!(!run.topology.ejects_held());
}

#[test]
fn a_failed_latch_gives_back_the_pause_a_stop_took() {
    let run = RunControl::new(Running);
    run.admit_source(|| None).expect("claim");
    let calls = Calls::default();

    let failed = run.stop(
        STOP_WAIT,
        || calls.note("hold"),
        || Err("EIO"),
        || calls.note("release"),
    );

    assert_eq!(failed, Err(StopFailure::NotLatched("EIO")));
    assert_eq!(calls.counts(), (1, 0, 1));
    assert_eq!(run.get(), Migrating);
    assert!(!run.held());
    assert!(!run.cancelled());
}

#[test]
fn a_release_the_handover_could_not_make_is_left_to_reap() {
    let run = parked_source();
    assert!(run.commit());
    stop(&run, &Calls::default()).expect("stop");
    assert_eq!(
        run.try_must_reap(),
        Some(false),
        "reaped under the migration"
    );

    assert_eq!(run.hand_off(|| Err("EBUSY")), Err("EBUSY"));
    assert!(run.held());
    assert_eq!(run.try_must_reap(), Some(true));

    let retry = Calls::default();
    stop(&run, &retry).expect("retried");
    assert_eq!(retry.counts(), (0, 0, 1));
    assert_eq!(run.try_must_reap(), Some(false));
}

#[test]
fn a_finished_source_stays_paused() {
    let run = parked_source();
    assert!(run.commit());
    assert_eq!(run.hand_off(ok), Ok(true));
    assert_eq!(run.get(), Stopped);
    assert!(run.held());
    assert_eq!(run.try_must_reap(), Some(true));

    let calls = Calls::default();
    stop(&run, &calls).expect("stop");
    assert_eq!(calls.counts(), (0, 1, 1));
    assert_eq!(run.try_must_reap(), Some(false));
}

#[test]
fn only_a_migrated_source_is_reaped() {
    for state in [Running, Paused, Migrating, Faulted] {
        assert_eq!(
            RunControl::new(state).try_must_reap(),
            Some(false),
            "{state:?}"
        );
    }
}

#[test]
fn the_status_check_does_not_wait_for_a_busy_lock() {
    let run = RunControl::new(Stopped);
    assert_eq!(run.try_must_reap(), Some(true));
    let _changing = run.lock_changing();
    assert_eq!(run.try_must_reap(), None);
}

#[test]
fn a_migration_ends_in_the_state_its_pause_says() {
    // A destination that resumed the guest.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    run.release_migration(ok, || true).expect("released");
    assert_eq!(run.end_migration(ok), Ok(true));
    assert_eq!(run.get(), Running);

    // A source whose rollback could not resume the vCPUs, and parked
    // its devices again.
    let run = parked_source();
    assert_eq!(
        run.release_migration(|| Err("EBUSY"), || true),
        Err(Some("EBUSY"))
    );
    assert_eq!(run.end_migration(ok), Ok(true));
    assert_eq!(run.get(), Paused);
}

#[test]
fn a_failed_import_takes_only_a_retry_or_a_stop() {
    // The guest is half written, and the source may run it too.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    assert_eq!(run.fail_import(false, ok), Ok(true));
    assert_eq!(run.get(), ImportFailed);
    assert!(run.held());
    assert!(!run.topology.ejects_held());

    let never = |_: &mut bool| -> Result<(), StepFailed<()>> {
        panic!("a failed import resumed")
    };
    assert_eq!(
        run.change(Paused, Running, never),
        Err(ChangeFailed::WrongState)
    );
    import(&run).expect("a retry");
    assert_eq!(run.get(), Migrating);
    assert_eq!(run.fail_import(false, ok), Ok(true));

    let calls = Calls::default();
    stop(&run, &calls).expect("stop");
    assert_eq!(calls.counts(), (0, 1, 1));
}

#[test]
fn an_import_that_said_it_was_ready_is_in_doubt() {
    // The source may have committed, so this may be the only copy.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    assert!(run.commit());
    assert_eq!(run.fail_import(false, ok), Ok(true));
    assert_eq!(run.get(), ImportInDoubt);
    assert_eq!(import(&run), Err(IN_DOUBT.to_string()));

    run.change(ImportInDoubt, Running, |held| {
        *held = false;
        step_ok()
    })
    .expect("forced resume");
    assert_eq!(run.get(), Running);
}

#[test]
fn a_stopped_import_leaves_the_stop_in_charge() {
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    stop(&run, &Calls::default()).expect("stop");
    let end = Calls::default();
    assert_eq!(run.fail_import(false, || end.note("release")), Ok(false));
    assert_eq!(end.counts(), (0, 0, 1));
    assert_eq!(run.get(), Stopping);
}

#[test]
fn a_stop_wakes_a_migration_blocked_on_its_peer() {
    let run = parked_source();
    let woken = Arc::new(AtomicUsize::new(0));
    let by_waker = Arc::clone(&woken);
    run.on_stop(Box::new(move || {
        by_waker.fetch_add(1, Ordering::AcqRel);
    }));
    assert_eq!(woken.load(Ordering::Acquire), 0);

    stop(&run, &Calls::default()).expect("stop");
    assert_eq!(woken.load(Ordering::Acquire), 1);

    // A socket opened after the stop is shut at once.
    let late = Arc::clone(&woken);
    run.on_stop(Box::new(move || {
        late.fetch_add(1, Ordering::AcqRel);
    }));
    assert_eq!(woken.load(Ordering::Acquire), 2);
}

#[test]
fn a_stop_after_the_commit_lets_the_handover_finish() {
    let run = parked_source();
    let woken = Arc::new(AtomicBool::new(false));
    let by_waker = Arc::clone(&woken);
    run.on_stop(Box::new(move || by_waker.store(true, Ordering::Release)));
    assert!(run.commit());
    stop(&run, &Calls::default()).expect("stop");
    assert!(!woken.load(Ordering::Acquire));
}

#[test]
fn a_handover_a_stop_waits_for_is_still_cut_off_in_time() {
    // A send on illumos has no deadline of its own.
    let run = parked_source();
    let (tx, rx) = std::sync::mpsc::channel();
    run.on_stop(Box::new(move || {
        let _ = tx.send(());
    }));
    run.wake_after(Duration::from_millis(10));
    rx.recv_timeout(Duration::from_secs(10))
        .expect("the sockets were never shut");
    assert!(!run.cancelled(), "a committed handover was cancelled");
}

#[test]
fn an_ended_migration_drops_its_wakers() {
    let run = parked_source();
    let socket = Arc::new(());
    let held = Arc::clone(&socket);
    run.on_stop(Box::new(move || drop(held)));
    run.end_migration(ok).expect("ended");
    assert_eq!(Arc::strong_count(&socket), 1, "the socket clone leaked");
}

struct Owner {
    run: RunControl,
    /// Whether the source's commit reached this import.
    confirmed: bool,
    resumed: AtomicUsize,
}

fn owner(run: RunControl) -> Owner {
    Owner {
        run,
        confirmed: false,
        resumed: AtomicUsize::new(0),
    }
}

impl LeaseOwner for Owner {
    fn abandon(&self) {
        self.run
            .abandon_migration(Abandoned {
                confirmed: self.confirmed,
                resume_devices: || {
                    self.resumed.fetch_add(1, Ordering::AcqRel);
                },
                release: || -> Result<(), ()> { panic!("released") },
            })
            .expect("abandoned");
    }
}

fn unwind_with_a_lease(owner: &Owner) {
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _lease = MigrationLease::new(owner);
        panic!("migration thread");
    }));
    assert!(panicked.is_err());
}

#[test]
fn an_unwound_migration_faults_a_vm_it_paused() {
    let owner = owner(parked_source());
    unwind_with_a_lease(&owner);
    assert_eq!(owner.run.get(), Faulted);
    assert!(!owner.run.topology.ejects_held());

    let calls = Calls::default();
    stop(&owner.run, &calls).expect("stop");
    assert_eq!(calls.counts(), (0, 1, 1));
}

#[test]
fn an_unwound_import_can_be_retried() {
    let owner = owner(RunControl::new(Paused));
    import(&owner.run).expect("claim");
    unwind_with_a_lease(&owner);
    assert_eq!(owner.run.get(), ImportFailed);
    import(&owner.run).expect("retry");
}

#[test]
fn an_unwind_after_the_devices_parked_puts_them_back() {
    // The vCPUs still run, and would run against dead device rings.
    let owner = owner(RunControl::new(Running));
    owner.run.admit_source(|| None).expect("claim");
    owner.run.parking_devices();
    unwind_with_a_lease(&owner);
    assert_eq!(owner.run.get(), Running);
    assert_eq!(owner.resumed.load(Ordering::Acquire), 1);
    assert!(!owner.run.topology.ejects_held());
}

#[test]
fn an_unwind_after_a_rollback_resumed_the_devices_runs_the_vm() {
    let owner = owner(RunControl::new(Running));
    owner.run.admit_source(|| None).expect("claim");
    owner.run.parking_devices();
    owner.run.devices_resumed();
    unwind_with_a_lease(&owner);
    assert_eq!(owner.run.get(), Running);
    assert_eq!(owner.resumed.load(Ordering::Acquire), 0);
}

#[test]
fn an_unwound_import_that_said_it_was_ready_keeps_the_guest() {
    // Faulted takes only a stop, which would discard what may be the
    // only copy of the guest.
    for (confirmed, to) in [(false, ImportInDoubt), (true, ImportCommitted)] {
        let mut owner = owner(RunControl::new(Paused));
        owner.confirmed = confirmed;
        import(&owner.run).expect("claim");
        assert!(owner.run.commit());
        unwind_with_a_lease(&owner);
        assert_eq!(owner.run.get(), to);
        assert!(import(&owner.run).is_err(), "{to:?} took a retry");
    }
}

#[test]
fn an_unwound_import_whose_devices_started_is_faulted() {
    let owner = owner(RunControl::new(Paused));
    import(&owner.run).expect("claim");
    assert!(owner.run.commit());
    owner.run.devices_resumed();
    unwind_with_a_lease(&owner);
    assert_eq!(owner.run.get(), Faulted);
}

#[test]
fn an_import_the_source_committed_to_takes_no_second_import() {
    // The source stays paused, so another import would overwrite the
    // only copy of the guest. A plain resume and a stop are safe.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    assert!(run.commit());
    assert_eq!(run.fail_import(true, ok), Ok(true));
    assert_eq!(run.get(), ImportCommitted);
    assert!(run.held());
    assert_eq!(import(&run), Err(HOLDS_THE_GUEST.to_string()));

    run.change(ImportCommitted, Running, |held| {
        *held = false;
        step_ok()
    })
    .expect("resume");
    assert_eq!(run.get(), Running);
}

#[test]
fn a_committed_import_that_will_not_resume_is_kept_for_a_stop_or_resume() {
    // The final resume failed and the devices parked again.
    let run = RunControl::new(Paused);
    import(&run).expect("claim");
    assert!(run.commit());
    run.devices_resumed();
    assert_eq!(
        run.release_migration(|| Err("EBUSY"), || true),
        Err(Some("EBUSY"))
    );
    assert_eq!(run.fail_import(true, ok), Ok(true));
    assert_eq!(run.get(), ImportCommitted);

    let calls = Calls::default();
    stop(&run, &calls).expect("stop");
    assert_eq!(calls.counts(), (0, 1, 1));
}

#[test]
fn a_released_lease_leaves_the_state_alone() {
    let owner = owner(parked_source());
    MigrationLease::new(&owner).release();
    assert_eq!(owner.run.get(), Migrating);
}

#[test]
fn reset_cannot_interrupt_shutdown_or_migration() {
    assert!(Running.allows_reset());
    assert!(Paused.allows_reset());
    let shutting_down = RunControl::new(Running);
    shutting_down.begin_shutdown(None, Duration::ZERO).unwrap();
    for run in [shutting_down, parked_source()] {
        let state = run.get();
        let calls = Calls::default();
        let refused = run.stop_from(
            STOP_WAIT,
            VmRunState::allows_reset,
            || calls.note("hold"),
            || calls.note("latch"),
            || calls.note("release"),
        );
        assert_eq!(refused, Err(StopFailure::WrongState(state)));
        assert_eq!(calls.counts(), (0, 0, 0));
        assert_eq!(run.get(), state);
    }
}

#[test]
fn a_migration_whose_devices_will_not_park_again_ends_faulted() {
    // Paused would let an import write into running devices.
    let run = parked_source();
    assert_eq!(
        run.release_migration(|| Err("EBUSY"), || false),
        Err(Some("EBUSY"))
    );
    assert_eq!(run.end_migration(ok), Ok(true));
    assert_eq!(run.get(), Faulted);
    assert!(run.held());
}

#[test]
fn an_operator_resume_that_cannot_park_again_faults_the_vm() {
    let run = RunControl::new(Paused);
    let failed =
        run.change(Paused, Running, |_| Err(StepFailed::Faulted("EBUSY")));
    assert_eq!(failed, Err(ChangeFailed::Faulted("EBUSY")));
    assert_eq!(run.get(), Faulted);
}

#[test]
fn a_faulted_vm_takes_no_pause_resume_or_migration() {
    let run = RunControl::new(Paused);
    let _ = run.change(Paused, Running, |_| Err(StepFailed::Faulted(())));
    assert_eq!(run.get(), Faulted);

    assert!(import(&run).is_err());
    assert!(run.admit_source(|| None).is_err());
    let never = |_: &mut bool| -> Result<(), StepFailed<()>> {
        panic!("a faulted VM changed")
    };
    assert_eq!(
        run.change(Running, Paused, never),
        Err(ChangeFailed::WrongState)
    );
    assert_eq!(
        run.change(Paused, Running, never),
        Err(ChangeFailed::WrongState)
    );

    let calls = Calls::default();
    stop(&run, &calls).expect("stop");
    assert_eq!(calls.counts(), (0, 1, 1));
    assert_eq!(run.get(), Stopping);
}

fn faulted_import() -> RunControl {
    let run = RunControl::new(Paused);
    import(&run).expect("import");
    assert!(run.commit());
    let released = run.release_migration(|| Err("EBUSY"), || false);
    assert_eq!(released, Err(Some("EBUSY")));
    assert_eq!(run.fail_import(true, ok), Ok(true));
    assert_eq!(run.get(), Faulted);
    run
}

#[test]
fn a_faulted_source_releases_its_pause_unasked() {
    let run = parked_source();
    let _ = run.release_migration(|| Err("EBUSY"), || false);
    assert_eq!(run.end_migration(ok), Ok(true));
    assert!(run.retries_fault());

    let failed = run.leave_fault(false, || Err("EBUSY"));
    assert_eq!(failed, Err(LeaveFailed::Step("EBUSY")));
    assert_eq!(run.get(), Faulted);
    assert!(run.held());

    assert_eq!(run.leave_fault(false, ok), Ok(()));
    assert_eq!(run.get(), Running);
    assert!(!run.held());
    let again = || -> Result<(), ()> { panic!("released twice") };
    assert_eq!(run.leave_fault(true, again), Err(LeaveFailed::NotFaulted));
}

/// The stop can come before the retries begin, and its suspend can fail.
#[test]
fn a_stop_that_fails_leaves_the_retries() {
    let run = parked_source();
    let _ = run.release_migration(|| Err("EBUSY"), || false);
    assert_eq!(run.end_migration(ok), Ok(true));

    let seen = AtomicBool::new(false);
    let latch = || {
        // The lock is held here, so only the state can be read.
        seen.store(run.get() == Stopping, Ordering::Release);
        Err("EIO")
    };
    let never = || -> Result<(), &str> { panic!("released") };
    let failed = run.stop(STOP_WAIT, never, latch, never);
    assert_eq!(failed, Err(StopFailure::NotLatched("EIO")));
    assert!(seen.load(Ordering::Acquire));
    assert_eq!(run.get(), Faulted);
    assert!(run.retries_fault());

    // One that works leaves them waiting, and releasing nothing.
    stop(&run, &Calls::default()).expect("stop");
    assert!(run.retries_fault());
    assert_eq!(run.leave_fault(false, ok), Err(LeaveFailed::NotFaulted));
}

/// The source may have the guest back by now.
#[test]
fn a_faulted_import_waits_for_an_operator() {
    let run = faulted_import();
    assert!(!run.retries_fault());
    let unasked = || -> Result<(), ()> { panic!("ran the guest unasked") };
    assert_eq!(run.leave_fault(false, unasked), Err(LeaveFailed::Refused));

    assert_eq!(run.leave_fault(true, ok), Ok(()));
    assert_eq!(run.get(), Running);
}

#[test]
fn a_resumed_import_that_faults_still_waits_for_an_operator() {
    let run = RunControl::new(ImportCommitted);
    let _ =
        run.change(ImportCommitted, Running, |_| Err(StepFailed::Faulted(())));
    assert_eq!(run.get(), Faulted);
    assert!(!run.retries_fault());
}

#[test]
fn a_vm_whose_migration_thread_died_never_runs_its_guest_again() {
    let run = parked_source();
    assert!(run.commit());
    run.abandon_migration(Abandoned {
        confirmed: false,
        resume_devices: || {},
        release: ok,
    })
    .expect("abandoned");
    assert_eq!(run.get(), Faulted);
    assert!(!run.retries_fault());
    for ordered in [false, true] {
        let release = || -> Result<(), ()> { panic!("two copies") };
        let refused = run.leave_fault(ordered, release);
        assert_eq!(refused, Err(LeaveFailed::Refused));
    }
}

#[test]
fn a_failed_suspend_puts_back_the_state_it_took() {
    for from in [Running, Paused, Migrating, Stopped, Faulted] {
        let run = RunControl::new(from);
        let failed = run.stop(STOP_WAIT, ok, || Err(()), || panic!("resumed"));
        assert_eq!(failed, Err(StopFailure::NotLatched(())), "{from:?}");
        assert_eq!(run.get(), from);
    }
}

#[test]
fn a_second_stop_leaves_the_work_to_the_first() {
    let run = RunControl::new(Paused);
    let first = Calls::default();
    let second = Calls::default();
    stop(&run, &first).expect("first");
    stop(&run, &second).expect("second");
    assert_eq!(first.counts(), (0, 1, 1));
    assert_eq!(second.counts(), (0, 0, 0));
}

#[test]
fn a_later_stop_retries_a_release_the_first_could_not_make() {
    // The watchdog's halt follows its poweroff, so a second stop is
    // what gets a paused VM's vCPUs to the suspend after all.
    let run = RunControl::new(Paused);
    let failed = run.stop(STOP_WAIT, ok, ok, || Err(()));
    assert_eq!(failed, Err(StopFailure::NotReleased(())));

    let retry = Calls::default();
    stop(&run, &retry).expect("retried");
    assert_eq!(retry.counts(), (0, 0, 1));
    assert!(!run.held());
}

#[test]
fn a_panic_in_a_step_rolls_the_state_back() {
    let run = RunControl::new(Running);
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ =
            run.change(Running, Paused, |_| -> Result<(), StepFailed<()>> {
                panic!("step")
            });
    }));
    assert!(panicked.is_err());
    assert_eq!(run.get(), Running);
}

#[test]
fn a_panic_in_a_source_refusal_rolls_the_claim_back() {
    let run = RunControl::new(Running);
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ = run.admit_source(|| panic!("refusal"));
    }));
    assert!(panicked.is_err());
    assert_eq!(run.get(), Running);
}

#[test]
fn a_change_racing_a_stop_never_reports_the_wrong_state() {
    let run = RunControl::new(Running);
    let started = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !started.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            stop(&run, &Calls::default()).expect("stop");
        });
        let paused = run.change(Running, Paused, |held| {
            started.store(true, Ordering::Release);
            *held = true;
            step_ok()
        });
        assert_eq!(paused, Ok(()));
    });
    assert_eq!(run.get(), Stopping);
    assert!(!run.held());
}

/// A step that releases the pause, as the resume of a held source does.
fn release_step(held: &mut bool) -> Result<(), StepFailed<&'static str>> {
    *held = false;
    Ok(())
}

#[test]
fn a_held_source_runs_again_only_on_the_order() {
    // The gate's go, then a failure: the source keeps its pause.
    let run = parked_source();
    assert_eq!(
        run.end_committed(|| -> Result<(), ()> { panic!("released") }),
        Ok(true)
    );
    assert_eq!(run.get(), Migrating);
    assert!(run.held());

    assert_eq!(run.resume_held(release_step), Ok(()));
    assert_eq!(run.get(), Running);
    assert!(!run.held());
    // Taken once only.
    assert_eq!(run.resume_held(release_step), Err(HeldFailed::NotHeld));
}

#[test]
fn a_committed_source_runs_again_only_on_the_order() {
    let run = parked_source();
    assert!(run.commit());
    run.end_committed(|| -> Result<(), ()> { panic!("released") })
        .expect("ended");
    assert_eq!(run.resume_held(release_step), Ok(()));
    assert_eq!(run.get(), Running);
}

#[test]
fn the_order_waits_for_the_migration_thread() {
    let run = parked_source();
    assert_eq!(run.resume_held(release_step), Err(HeldFailed::Running));
    assert_eq!(run.get(), Migrating);
}

#[test]
fn a_source_whose_destination_started_refuses_the_order() {
    let run = parked_source();
    assert!(run.commit());
    assert_eq!(run.hand_off(ok), Ok(true));
    assert_eq!(run.resume_held(release_step), Err(HeldFailed::NotHeld));
    assert_eq!(run.get(), Stopped);
    assert!(run.held());
}

#[test]
fn a_running_or_paused_vm_refuses_the_order() {
    for state in [Running, Paused, ImportCommitted] {
        let run = RunControl::new(state);
        assert_eq!(
            run.resume_held(release_step),
            Err(HeldFailed::NotHeld),
            "{state:?}"
        );
        assert_eq!(run.get(), state);
    }
}

#[test]
fn a_failed_order_keeps_the_source_held() {
    let run = parked_source();
    run.end_committed(ok).expect("ended");
    let failed = run.resume_held(|_| -> Result<(), StepFailed<&str>> {
        Err(StepFailed::Undone("no engine"))
    });
    assert_eq!(failed, Err(HeldFailed::Step("no engine")));
    assert_eq!(run.get(), Migrating);
    assert!(run.held());
    assert_eq!(run.resume_held(release_step), Ok(()));
}

#[test]
fn migrate_cancel_frees_a_running_source_and_keeps_it_migrating() {
    let run = RunControl::new(Running);
    run.admit_source(|| None).expect("claim");
    let woken = Arc::new(AtomicBool::new(false));
    let by_waker = Arc::clone(&woken);
    run.on_stop(Box::new(move || by_waker.store(true, Ordering::Release)));

    run.cancel_source(|| false).expect("cancel");

    assert!(woken.load(Ordering::Acquire), "the stream stayed open");
    assert!(run.cancelled());
    // No stop: the migration's own end gives the guest back.
    assert_eq!(run.get(), Migrating);
    assert!(!run.commit(), "a cancelled source committed");
}

#[test]
fn migrate_cancel_is_refused_after_the_go() {
    let run = parked_source();
    assert_eq!(run.cancel_source(|| true), Err(PAST_THE_GATE));
    assert!(!run.cancelled());
}

#[test]
fn migrate_cancel_is_refused_after_the_commit() {
    let run = parked_source();
    assert!(run.commit());
    assert_eq!(run.cancel_source(|| false), Err(PAST_THE_GATE));
}

/// A rollback's release that hangs keeps `changing`.
#[test]
fn a_hung_rollback_leaves_the_guest_and_the_commands_answering() {
    let run = parked_source();
    let hung = Barrier::new(2);
    let freed = Barrier::new(2);
    std::thread::scope(|s| {
        s.spawn(|| {
            let release = || {
                hung.wait();
                freed.wait();
                Ok::<(), ()>(())
            };
            run.release_migration(release, || true).expect("released");
            run.end_migration(ok).expect("ended");
        });
        hung.wait();
        assert_eq!(run.cancel_source(|| false), Err(CHANGE_IN_PROGRESS));
        assert_eq!(run.try_must_reap(), None);
        assert_eq!(run.get(), Migrating);
        freed.wait();
    });
    assert_eq!(run.get(), Running, "the guest did not come back");
    assert!(!run.held());
}

#[test]
fn migrate_cancel_needs_a_source() {
    let run = RunControl::new(Running);
    assert_eq!(run.cancel_source(|| false), Err(NO_SOURCE));
    let run = RunControl::new(Paused);
    import(&run).expect("import");
    assert_eq!(run.cancel_source(|| false), Err(NO_SOURCE));
}
