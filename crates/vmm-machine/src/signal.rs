// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The shutdown watchdog: the SIGTERM escalation, and the clock every
//! teardown is held to.
//!
//! The handler only publishes atomic flags. The watchdog delivers
//! requests and owns escalation outside the signal context.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use slog::{error, info, warn, Logger};

use vmm_core::hdl::{SuspendHow, VmmHdl};
use vmm_core::machine::Machine;

/// One latch for SIGTERM and control shutdown. Also inhibits re-exec.
static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);

/// Consumed by the watchdog. The separate reboot veto stays set.
static POWEROFF_PENDING: AtomicBool = AtomicBool::new(false);

/// How often the poller reads the flag the handler writes.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How long an immediate suspend gets to reach teardown.
const GRACEFUL_BUDGET: Duration = Duration::from_secs(30);

/// How long the hard stop gets before the process is ended.
///
/// This covers a VMM that never reached its teardown at all. A teardown
/// that is running is held to [`TEARDOWN_DEADLINE`] instead, because
/// its own work scales with the device count and this constant cannot.
const HARD_BUDGET: Duration = Duration::from_secs(20);

/// How long the last log line gets to leave the async drain.
///
/// The terminal exit is the raw syscall, which does not flush anything,
/// and the line it writes first is the only record of why the VMM was
/// ended.
const LOG_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Exit code for a VMM that outlived its own shutdown.
///
/// Distinct from the guest-caused codes `main` returns, because this
/// one says the VMM itself would not stop.
const WEDGED_EXIT: i32 = 4;

/// When a running teardown must be finished by.
///
/// A clock, not a flag: teardown ends in `VM_DESTROY_SELF`. On illumos
/// that ioctl purges the vmm_drv holds and then waits for every lease
/// to break in an untimed `cv_wait` (`vmm_sol_dev.c`, `vmm_drv_purge`).
/// A lease that never breaks holds the ioctl for as long as it is held.
/// Teardown therefore cannot be trusted to end on its own, and the
/// escalation must keep a clock on it. A flag that stood the escalation
/// down would hand a stuck lease the whole process.
static TEARDOWN_DEADLINE: Mutex<Option<Instant>> = Mutex::new(None);

/// The result of one attempt to deliver a host shutdown request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownDelivery {
    /// The controller is paused or busy. Retry on the next poll.
    Deferred,
    /// A later operator request may raise a fresh ACPI event.
    ButtonPressed,
    /// A VM suspend has latched. Only teardown or escalation remains.
    Suspended,
}

/// How a shutdown reaches the VM.
///
/// Indirected through a trait so the escalation is testable without a
/// live /dev/vmm handle, and so a VM with a control plane can stop
/// through it. Only the control plane knows whether an operator has
/// the VM paused.
pub trait GuestStop: Send + Sync + 'static {
    fn request_poweroff(&self) -> io::Result<ShutdownDelivery>;

    /// When to force a halt. ACPI guests can wait for the operator
    /// indefinitely, or acquire a deadline from a later socket request.
    fn poweroff_deadline(&self, started: Instant) -> Option<Instant> {
        Some(started + GRACEFUL_BUDGET)
    }

    /// Stop the VM whether the guest agreed or not.
    fn halt(&self) -> io::Result<()>;
}

/// Stop backed only by the VM handle.
///
/// Right for a VM with no control socket, which is the only kind that
/// cannot be paused: both `pause` and the migration that pauses arrive
/// over that socket.
pub struct HdlStop(Arc<VmmHdl>);

/// The `source` a suspend that did not come from a guest CPU carries.
///
/// `VM_SUSPEND` records it as the requesting vCPU, and the kernel reads
/// -1 as "a device or the VMM". Zero names guest CPU 0, so a stop the
/// operator asked for would be reported against a CPU that did not ask.
pub const SUSPEND_SOURCE_VMM: i32 = -1;

impl HdlStop {
    pub fn new(hdl: Arc<VmmHdl>) -> Self {
        Self(hdl)
    }
}

impl GuestStop for HdlStop {
    fn request_poweroff(&self) -> io::Result<ShutdownDelivery> {
        self.0
            .suspend(SuspendHow::PowerOff, SUSPEND_SOURCE_VMM)
            .map(|_| ShutdownDelivery::Suspended)
    }

    fn halt(&self) -> io::Result<()> {
        self.0
            .suspend(SuspendHow::Halt, SUSPEND_SOURCE_VMM)
            .map(drop)
    }
}

extern "C" fn sigterm_handler(_sig: libc::c_int) {
    request_shutdown();
}

/// Signal-safe publication shared by SIGTERM and socket shutdown.
pub fn request_shutdown() {
    SIGTERM_RECEIVED.store(true, Ordering::Relaxed);
    POWEROFF_PENDING.store(true, Ordering::Release);
}

fn take_poweroff_request() -> bool {
    POWEROFF_PENDING.swap(false, Ordering::Acquire)
}

/// Give the running teardown a deadline the escalation holds it to.
///
/// Teardown calls this before its first wait, with a budget sized from
/// the work it is about to do. A later call can only push the deadline
/// out: shortening one would cut a running flush short.
pub fn arm_teardown_deadline(budget: Duration) {
    // A budget too large to add to the clock leaves the deadline
    // unarmed, which keeps the fixed escalation rather than granting an
    // unbounded one.
    let Some(deadline) = Instant::now().checked_add(budget) else {
        return;
    };
    let mut armed = TEARDOWN_DEADLINE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if armed.is_none_or(|current| deadline > current) {
        *armed = Some(deadline);
    }
}

/// The deadline a running teardown armed, if any.
fn teardown_deadline() -> Option<Instant> {
    // A panic in a caller must not take the escalation with it, so the
    // poison is stepped over rather than raised.
    *TEARDOWN_DEADLINE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Borrow the flag the handler writes.
///
/// A caller that must re-read the flag at a later decision point takes
/// the borrow. A caller that only needs the value now calls
/// [`sigterm_received`].
pub fn sigterm_flag() -> &'static AtomicBool {
    &SIGTERM_RECEIVED
}

/// Whether SIGTERM or a control request has asked for shutdown.
pub fn sigterm_received() -> bool {
    SIGTERM_RECEIVED.load(Ordering::Relaxed)
}

/// Which shutdown the VMM reached first.
enum Shutdown {
    /// SIGTERM arrived and nothing has been asked of the guest yet.
    Signal,
    /// Teardown is running and armed the clock it must finish inside.
    Teardown(Instant),
}

/// Wait until the VMM starts to shut down, either way.
///
/// The deadline is read before the flag. A SIGTERM that lands on a
/// teardown that is already running must watch that teardown, because
/// the guest it would ask to stop has stopped.
fn wait_for_shutdown(
    wait: &impl Fn(Duration),
    take_request: &impl Fn() -> bool,
    deadline_of: &impl Fn() -> Option<Instant>,
) -> Shutdown {
    loop {
        if let Some(deadline) = deadline_of() {
            return Shutdown::Teardown(deadline);
        }
        if take_request() {
            return Shutdown::Signal;
        }
        wait(POLL_INTERVAL);
    }
}

/// Watch every shutdown, and end a VMM that outlives its own.
///
/// Not the signal alone: a guest that powers itself off runs the same
/// teardown, over the same devices and the same `VM_DESTROY_SELF`, and
/// it is the common path on a node. It needs the same watch.
fn watchdog(
    vm: &dyn GuestStop,
    wait: impl Fn(Duration),
    now: impl Fn() -> Instant,
    take_request: impl Fn() -> bool,
    deadline_of: impl Fn() -> Option<Instant>,
    give_up: impl FnOnce(),
    log: &Logger,
) {
    match wait_for_shutdown(&wait, &take_request, &deadline_of) {
        // The guest has stopped already, so it is asked for nothing.
        Shutdown::Teardown(deadline) => {
            watch_teardown(&wait, &now, &deadline_of, deadline, give_up, log)
        }
        Shutdown::Signal => {
            info!(log, "host requested guest shutdown");
            shutdown_sequence(
                vm,
                wait,
                now,
                take_request,
                deadline_of,
                give_up,
                log,
            )
        }
    }
}

/// A new press can wake a guest that cleared the first event during
/// boot. Neither a retry nor a new press restarts the shutdown clock.
fn shutdown_sequence(
    vm: &dyn GuestStop,
    wait: impl Fn(Duration),
    now: impl Fn() -> Instant,
    take_request: impl Fn() -> bool,
    deadline_of: impl Fn() -> Option<Instant>,
    give_up: impl FnOnce(),
    log: &Logger,
) {
    use ShutdownDelivery::{Deferred, Suspended};
    let started = now();
    let mut delivery = Some(Deferred);
    let mut armed = wait_for_teardown(
        &wait,
        &now,
        &deadline_of,
        || vm.poweroff_deadline(started),
        || {
            let requested = take_request();
            if delivery == Some(Suspended)
                || (!requested && delivery != Some(Deferred))
            {
                return;
            }
            delivery = match vm.request_poweroff() {
                Ok(result) => Some(result),
                Err(e) => {
                    warn!(log, "the stop request did not reach the VM"; "error" => %e);
                    None
                }
            };
        },
    );

    if armed.is_none() {
        warn!(log, "the guest did not stop in time; halting it";
            "waited_secs" => now().saturating_duration_since(started).as_secs());
        if let Err(e) = vm.halt() {
            warn!(log, "the halt did not reach the VM"; "error" => %e);
        }
        let hard = now() + HARD_BUDGET;
        armed =
            wait_for_teardown(&wait, &now, &deadline_of, || Some(hard), || {});
    }

    match armed {
        Some(deadline) => {
            watch_teardown(&wait, &now, &deadline_of, deadline, give_up, log)
        }
        None => end_process("the VMM never reached its teardown", give_up, log),
    }
}

/// Give an armed teardown priority over a simultaneous halt deadline.
/// Check again each poll since an operator can add a timeout later.
fn wait_for_teardown(
    wait: &impl Fn(Duration),
    now: &impl Fn() -> Instant,
    deadline_of: &impl Fn() -> Option<Instant>,
    force_at: impl Fn() -> Option<Instant>,
    mut poll: impl FnMut(),
) -> Option<Instant> {
    loop {
        if let Some(deadline) = deadline_of() {
            return Some(deadline);
        }
        let slice = force_at().map_or(POLL_INTERVAL, |end| {
            end.saturating_duration_since(now()).min(POLL_INTERVAL)
        });
        if slice.is_zero() {
            return None;
        }
        poll();
        wait(slice);
    }
}

/// Hold a running teardown to the deadline it armed.
///
/// A thread of its own: the watchdog is not the thread that drives
/// teardown, so it still reaches the terminal exit while that thread is
/// parked in an ioctl. A watchdog on the teardown thread would be
/// parked with it.
///
/// The loop ends because both `wait` and `now` move the same clock: a
/// sleep of a non-zero slice always advances a monotonic clock.
fn watch_teardown(
    wait: &impl Fn(Duration),
    now: &impl Fn() -> Instant,
    deadline_of: &impl Fn() -> Option<Instant>,
    armed: Instant,
    give_up: impl FnOnce(),
    log: &Logger,
) {
    info!(log, "teardown is running; the escalation keeps a clock on it";
        "budget_secs" => armed.saturating_duration_since(now()).as_secs());
    loop {
        let deadline = deadline_of().unwrap_or(armed);
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() {
            break;
        }
        wait(left.min(POLL_INTERVAL));
    }

    end_process("teardown did not finish inside its deadline", give_up, log);
}

/// End a VMM that will not stop on its own.
///
/// Nothing is left to try. A node must not keep the memory of a VM that
/// will not stop, so the process goes without its teardown. Unflushed
/// device writes are power-loss equivalent and inside the
/// volatile-write-cache contract the block devices advertise.
///
/// This ends every wedge that userspace can break. It cannot end one
/// the kernel holds. `VM_DESTROY_SELF` waits for the vmm_drv leases in
/// an untimed `cv_wait` (`vmm_sol_dev.c`, `vmm_lease_block`), and a
/// thread parked there is not `T_WAKEABLE`, so `pokelwps` (`lwp.c`)
/// steps over it and `exitlwps` waits for it. `_exit` does not reach
/// that thread either.
///
/// The exit usually frees the process all the same, for a different
/// reason. `proc_exit` (`exit.c`) sets `SEXITING` before it calls
/// `exitlwps`, viona ring workers are LWPs of this same process, and
/// `vring_need_bail_ext` (`viona_ring.c`) tests that flag. A worker that
/// reaches the test drops its lease, and the destroy that waited for the
/// lease returns.
///
/// It does not free the process when a worker cannot reach that test:
/// one inside the mac perimeter, or in the untimed `cv_wait` of
/// `viona_tx_wait_outstanding` (`viona_tx.c`), which neither heeds
/// signals nor rechecks the bail. Only a kernel that bounds those waits
/// closes that case. The log line below is the record of it.
fn end_process(reason: &'static str, give_up: impl FnOnce(), log: &Logger) {
    error!(log, "the VMM outlived its own shutdown; ending the process";
        "reason" => reason,
        "exit_code" => WEDGED_EXIT);
    give_up();
}

/// End a VMM that cannot finish a stop, the way the watchdog does.
pub fn exit_wedged(reason: &'static str, log: &Logger) {
    end_process(reason, terminal_exit, log);
}

/// End the process with the watchdog's exit code, for a caller that
/// already logged why.
pub fn terminate_wedged() {
    terminal_exit();
}

/// End the process without the exit path a wedged VMM can block in.
///
/// `exit` runs the atexit handlers and flushes stdio, either of which
/// can wait on a lock a stuck thread holds. `_exit` is the syscall
/// alone. It is not a guarantee: see [`end_process`] for the one wedge
/// that no exit escapes.
fn terminal_exit() {
    // The async log drain hands the last line to another thread, and
    // `_exit` does not wait for it.
    vmm_core::thread::sleep(LOG_DRAIN_GRACE);
    // SAFETY: `_exit` takes an int, does not return, and reads no Rust
    // state. It is the async-signal-safe half of `exit`.
    unsafe { libc::_exit(WEDGED_EXIT) }
}

/// Install the SIGTERM handler and start the shutdown watchdog.
///
/// The watchdog covers both ways a VMM shuts down: the signal, and a
/// guest that stops itself.
pub fn install_sigterm_handler(machine: &Machine, log: &Logger) {
    install_sigterm_handler_with(
        Arc::new(HdlStop::new(machine.hdl().clone())),
        log,
    )
}

// illumos signal(3C) sets SA_RESETHAND. A second SIGTERM would then
// kill the VMM while the guest is flushing or teardown is running.
fn install_stop_handler() -> io::Result<()> {
    // SAFETY: sigaction is a C record whose spare fields can be zeroed.
    // The handler has the one-argument ABI and only stores an atomic.
    // sigemptyset initializes the mask before the kernel reads it.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction =
            sigterm_handler as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        if libc::sigemptyset(&mut action.sa_mask) != 0
            || libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut())
                != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The same install over a caller-supplied stop.
pub fn install_sigterm_handler_with(stop: Arc<dyn GuestStop>, log: &Logger) {
    let log_sig = log.clone();
    if let Err(e) = install_stop_handler() {
        // SIGTERM keeps its default action, so `vmadm stop` kills the
        // VMM outright: no teardown, no device halt, and the instance
        // is left to autodestruct.
        error!(log, "SIGTERM handler not installed; a stop will kill the \
            VMM with no teardown";
            "error" => %e);
    }
    thread::Builder::new()
        .name("shutdown-watchdog".into())
        .spawn(move || {
            watchdog(
                stop.as_ref(),
                vmm_core::thread::sleep,
                Instant::now,
                take_poweroff_request,
                teardown_deadline,
                terminal_exit,
                &log_sig,
            );
        })
        .expect("failed to spawn the shutdown watchdog thread");
}

#[cfg(test)]
mod tests;
