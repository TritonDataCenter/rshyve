// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The migration source.
//!
//! This module owns the order of the phases:
//!
//! 1. Pause the vCPUs, so the guest submits nothing new. The VM pause
//!    stops every kernel ring worker first and keeps them stopped
//!    until the VM resumes: `VM_PAUSE`, the VM-wide state export and
//!    `VM_RESUME` all take the VM write lock (see
//!    [`vmm_core::rings`]).
//! 2. Pause the devices and drain them: every request in flight
//!    completes and writes its completion. Every thread that writes
//!    guest memory has to be stopped before the last dirty pass, or
//!    that pass ships a used ring the destination never sees filled.
//! 3. Flush every backing store, then wait for the ZFS barrier. The
//!    destination disk must hold every write that the guest saw
//!    complete before the guest resumes there.
//! 4. Wait at the cutover gate for the orchestrator's go.
//! 5. The final pass: send the dirty pages, export the devices, then
//!    send what is dirty again. Then the time data and device state.
//! 6. Check that no page is still dirty, hand over, then detach every
//!    disk the destination attaches anew.
//!
//! Anything that fails from step 1 on rolls the source back: devices
//! resume, the vCPUs run again, and the kernel rings start after
//! them. After the gate's go a failure does not roll back: the source
//! stays paused until the orchestrator tells it which side keeps the
//! guest. The one exception is the cutover deadline: with no commit by
//! then, the gate turns `abort` and the source rolls back.

use std::io::Read;
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vmm_core::cpuid::CpuBaseline;
use vmm_core::hdl::VmmHdl;
use vmm_core::mem::MemCtx;
use vmm_devices::lifecycle::{
    DeviceStateError, DeviceStatePayload, HypervMigrateState, PlatformIdentity,
    PlatformStatePayload,
};
use vmm_devices::FlushError;

use crate::codec::{
    DeviceIdentity, Message, MigrateError, MigrationPreamble, ProtocolOffer,
    ProtocolSelect, PAGE_BATCH_FLAG_ZSTD,
};
use crate::converge::Precopy;
use crate::cpu;
use crate::cutover::{Cutover, Gated};
use crate::late::Owners;
use crate::limits::{BATCH_SIZE, MAX_SERIALIZED_BYTES, ZSTD_LEVEL};
use crate::pages::{
    are_contiguous, build_contiguous_gpas, page_buffer_len, read_pages,
};
use crate::protocol::{
    at_least, geometry_blocker, protocol_blocker, PageIter, PAGE_SIZE,
    PROTOCOL_RON_V10, PROTOCOL_RON_V6, SOURCE_OFFER,
};
use crate::record_failure;
use crate::state;
use crate::wait::{unless_cancelled, Abandoned};
use crate::wire::{
    cancel_or, not_cancelled, set_phase, Chan, Deadlines, Transport,
};
use crate::xsave::XsaveLayout;
use crate::GateState;
use crate::MigrationPhase;
use crate::MigrationStatus;
use crate::StopGate;
use crate::VmPauseFn;

/// The byte the ZFS barrier sends when the final incremental is on the
/// destination.
pub const ZFS_BARRIER_OK: u8 = 0;

/// Stop every device worker and every kernel ring, then wait for them
/// to quiesce. Runs after the vCPUs pause.
///
/// A running device writes guest memory after the final dirty pass. A
/// running kernel ring moves the indices that the export reads.
pub type DevicePrePauseFn =
    Box<dyn FnOnce() -> Result<(), DeviceStateError> + Send>;

/// Read out every device's migration state. A pure read: the pause
/// already happened. Called again when the final pass finds pages
/// written after the first export.
pub type DeviceExportFn =
    Box<dyn Fn() -> Result<Vec<DeviceStatePayload>, DeviceStateError> + Send>;

/// Read out the state of every device with no PCI address, each under
/// its registry id. A pure read, like [`DeviceExportFn`].
pub type PlatformExportFn =
    Box<dyn Fn() -> Result<Vec<PlatformStatePayload>, DeviceStateError> + Send>;

/// Flush device writeback caches. Called after the vCPU pause has
/// quiesced the vCPUs and before the ZFS barrier, so `zfs send` sees
/// every write the guest was told was complete.
///
/// Runs on a helper a stop can leave behind, so it must stop between
/// devices once [`Abandoned`] is set.
pub type DeviceFlushFn =
    Box<dyn FnOnce(&Abandoned) -> Result<(), DeviceFlushError> + Send>;

/// Why the backing stores were not all flushed.
#[derive(Debug, thiserror::Error)]
pub enum DeviceFlushError {
    #[error("{device}: {source}")]
    Device {
        device: &'static str,
        source: FlushError,
    },
    /// The flush ended before it reached every device.
    #[error("{0}")]
    Stopped(String),
}

/// Resume the devices after a migration fails with the guest paused.
pub type DeviceResumeFn = Box<dyn Fn() + Send>;

/// Runs once, right after the commit went out: give up every disk the
/// destination attaches anew. The source cannot take the commit back,
/// so a failure is the owner's to report.
pub type CommittedFn = Box<dyn FnOnce() + Send>;

/// Read the Hyper-V enlightenment out, and drop its overlay pages
/// first so the RAM image carries the guest's own bytes.
///
/// `None` for a VM started without `--hyperv`.
pub type HypervExportFn =
    Box<dyn FnOnce() -> Option<HypervMigrateState> + Send>;

/// Source settings, other than the stream.
pub struct SourceConfig {
    pub num_cpus: u32,
    pub mem_size: u64,
    pub cpu_baseline: CpuBaseline,
    /// Every device that carries migration state. The destination
    /// compares topology before it accepts a page.
    pub devices: Vec<DeviceIdentity>,
    /// The same for the devices with no PCI address.
    pub platform: Vec<PlatformIdentity>,
    pub deadlines: Deadlines,
    /// Socket where the GZ agent reports the final ZFS incremental.
    pub zfs_barrier: Option<PathBuf>,
    /// The cutover gate's socket. See [`crate::gate`].
    pub gate: Option<PathBuf>,
    /// How long the gate waits for an answer.
    pub gate_budget: Duration,
    /// A disk changes hands at the commit, which only a destination of
    /// the current protocol does.
    pub handover: bool,
    /// Whether the guest has the Hyper-V enlightenment, so the
    /// destination can refuse before the RAM transfer.
    pub hyperv: bool,
    /// Whether a disk was given a physical sector size.
    pub physical_sectors: bool,
}

/// Device lifecycle hooks that the phases call.
pub struct SourceHooks {
    pub pre_pause: DevicePrePauseFn,
    pub flush: DeviceFlushFn,
    pub export: DeviceExportFn,
    pub export_platform: PlatformExportFn,
    pub resume: DeviceResumeFn,
    pub committed: CommittedFn,
    pub hyperv: HypervExportFn,
    pub pause_vm: VmPauseFn,
    pub resume_vm: VmPauseFn,
    pub gate: Box<dyn StopGate>,
}

pub fn run_source<S: Transport>(
    stream: S,
    hdl: Arc<VmmHdl>,
    memctx: &MemCtx,
    config: SourceConfig,
    hooks: SourceHooks,
    status: Arc<Mutex<MigrationStatus>>,
    log: &slog::Logger,
) -> Result<(), MigrateError> {
    let result = run_watched(stream, hdl, memctx, config, hooks, &status, log);
    if let Err(error) = &result {
        record_failure(&status, error);
    }
    result
}

fn run_watched<S: Transport>(
    stream: S,
    hdl: Arc<VmmHdl>,
    memctx: &MemCtx,
    config: SourceConfig,
    hooks: SourceHooks,
    status: &Arc<Mutex<MigrationStatus>>,
    log: &slog::Logger,
) -> Result<(), MigrateError> {
    let cutover = Cutover::start(
        config.deadlines.cutover,
        stream
            .shutter()
            .map_err(|e| MigrateError::Io(format!("cutover deadline: {e}")))?,
        Arc::clone(status),
        log,
    )
    .map_err(|e| MigrateError::Io(format!("cutover deadline: {e}")))?;
    let (stream, watch) =
        crate::stall::watch(stream, config.deadlines.stall, log)
            .map_err(|e| MigrateError::Io(format!("stall watchdog: {e}")))?;
    let mut chan = Chan::new(
        stream,
        tungstenite::protocol::Role::Client,
        config.deadlines,
    )?;

    let resume = hooks.resume;
    let paused = Paused::default();
    let result = run_inner(
        &mut chan,
        &hdl,
        memctx,
        &config,
        hooks.pre_pause,
        hooks.flush,
        (hooks.export, hooks.export_platform),
        hooks.hyperv,
        hooks.committed,
        &hooks.pause_vm,
        &paused,
        &Gated {
            inner: hooks.gate.as_ref(),
            cutover: &cutover,
        },
        &cutover,
        status,
        log,
    );
    // Settled before the gate is read: from here the deadline cannot
    // fire, so the rollback below and the gate agree.
    cutover.finish();
    let result =
        result.map_err(|error| cutover.expired_or(stalled_or(&watch, error)));
    if let Err(error) = &result {
        if crate::is_cancel(error) {
            chan.report_failure(error, log);
        }
    }

    let (phase, gate) = status
        .lock()
        .map(|s| (s.phase, s.gate))
        .unwrap_or((MigrationPhase::Error, GateState::None));
    let rollback = Rollback {
        devices: resume,
        devices_paused: paused.devices.load(Ordering::Acquire),
        vcpus_paused: paused.vcpus.load(Ordering::Acquire),
    };
    finish_source(result, phase, gate, log, rollback, hooks.resume_vm)
}

/// A send the watchdog cut short fails with the stall, not with the
/// broken pipe it caused.
fn stalled_or(
    watch: &crate::stall::Watch,
    error: MigrateError,
) -> MigrateError {
    if !watch.stalled() {
        return error;
    }
    match error {
        MigrateError::Committed(why) => {
            MigrateError::Committed(format!("{}: {why}", watch.reason()))
        }
        _ => MigrateError::Io(watch.reason()),
    }
}

/// The emulated and the platform device state, as the export read it.
type Exported = (Vec<DeviceStatePayload>, Vec<PlatformStatePayload>);

/// What the pause has stopped so far.
#[derive(Default)]
struct Paused {
    vcpus: AtomicBool,
    devices: AtomicBool,
}

/// What a rollback puts back to work.
struct Rollback {
    devices: DeviceResumeFn,
    /// The device pause started. A device never paused is left alone.
    devices_paused: bool,
    /// The vCPU pause succeeded. A resume without it would give up a
    /// pause another owner holds.
    vcpus_paused: bool,
}

/// Roll the source back when a migration failed after the pause.
fn finish_source<E, F>(
    result: Result<(), MigrateError>,
    phase: MigrationPhase,
    gate: GateState,
    log: &slog::Logger,
    rollback_to: Rollback,
    resume_vm: F,
) -> Result<(), MigrateError>
where
    E: std::fmt::Display,
    F: FnOnce() -> Result<(), E>,
{
    // A failure before the pause changed nothing. One at or after the
    // commit cannot be undone: the destination may be running the
    // guest, so the source stays paused and an operator decides. After
    // the gate's go the orchestrator's record says the guest may move,
    // so only its order resumes the source.
    let held = gate == GateState::Go;
    let rollback = rollback_phase(phase) && !held;
    if result.is_err() && held && rollback_phase(phase) {
        slog::error!(
            log,
            "the migration failed after the gate's go; the \
            source stays paused until the orchestrator orders it back"
        );
    }
    if result.is_err() && rollback {
        // Device workers must be available before vCPUs can issue more I/O.
        if rollback_to.devices_paused {
            (rollback_to.devices)();
        }
        if rollback_to.vcpus_paused {
            if let Err(error) = resume_vm() {
                slog::warn!(log, "failed to resume source VM after \
                    migration abort"; "error" => %error);
            }
        }
    }

    result
}

fn rollback_phase(phase: MigrationPhase) -> bool {
    (MigrationPhase::Pause as u8..MigrationPhase::Committed as u8)
        .contains(&(phase as u8))
}

#[allow(clippy::too_many_arguments)]
fn run_inner<S: Transport>(
    chan: &mut Chan<S>,
    hdl: &Arc<VmmHdl>,
    memctx: &MemCtx,
    config: &SourceConfig,
    device_pre_pause_fn: DevicePrePauseFn,
    device_flush_fn: DeviceFlushFn,
    (device_export_fn, platform_export_fn): (DeviceExportFn, PlatformExportFn),
    hyperv_export_fn: HypervExportFn,
    committed: CommittedFn,
    pause_vm: &VmPauseFn,
    paused: &Paused,
    gate: &dyn StopGate,
    cutover: &Cutover,
    status: &Arc<Mutex<MigrationStatus>>,
    log: &slog::Logger,
) -> Result<(), MigrateError> {
    // ── Sync ──
    set_phase(status, MigrationPhase::Sync);

    chan.send_uncommitted(
        gate,
        &Message::serialized(&ProtocolOffer {
            protocols: SOURCE_OFFER.iter().map(|v| v.to_string()).collect(),
        })?,
    )?;

    let sel: ProtocolSelect = chan.expect_serialized()?;
    if !SOURCE_OFFER.contains(&sel.protocol.as_str()) {
        return Err(MigrateError::ProtocolMismatch(crate::wire::peer_text(
            &sel.protocol,
        )));
    }
    // Found out here, not at the export: by then the gate may have said
    // go, and the source could not roll back by itself.
    if let Some(why) =
        protocol_blocker(&sel.protocol, &config.devices, &config.platform)
    {
        return Err(MigrateError::ProtocolMismatch(why));
    }
    if let Some(why) = geometry_blocker(&sel.protocol, config.physical_sectors)
    {
        return Err(MigrateError::ProtocolMismatch(why));
    }
    if config.handover && sel.protocol == PROTOCOL_RON_V6 {
        return Err(MigrateError::ProtocolMismatch(format!(
            "the destination speaks {}, which cannot attach a disk after \
             the commit",
            crate::wire::peer_text(&sel.protocol)
        )));
    }

    let v10_peer = at_least(&sel.protocol, PROTOCOL_RON_V10);
    let pmu_amd = state::carries_pmu_amd(hdl)?;
    if !v10_peer && pmu_amd {
        return Err(MigrateError::ProtocolMismatch(format!(
            "the destination speaks {}, which cannot carry the AMD PMU \
             state; both ends need {PROTOCOL_RON_V10} or newer",
            crate::wire::peer_text(&sel.protocol)
        )));
    }

    let mut devices = config.devices.clone();
    devices.sort();
    let mut platform = config.platform.clone();
    platform.sort();
    let xsave = XsaveLayout::local(hdl)?;
    chan.send_uncommitted(
        gate,
        &Message::serialized(&MigrationPreamble {
            num_cpus: config.num_cpus,
            mem_size: config.mem_size,
            devices,
            platform,
            cpu_features: Some(cpu::local_features(config.cpu_baseline)),
            xsave: xsave.clone(),
            wall_clock_ns: Some(crate::clock::now_ns()?),
            hyperv: Some(config.hyperv),
            pmu_amd: Some(pmu_amd),
        })?,
    )?;
    chan.expect_okay()?;

    // ── RamPushPrePause: send ALL pages ──
    set_phase(status, MigrationPhase::RamPushPrePause);
    let mut track = kernel_tracking(hdl);
    push_ram_all(chan, &mut track, memctx, gate, status)?;

    // ── Iterative convergence ──
    let mut precopy = Precopy::new();
    for iter in 1.. {
        let started = Instant::now();
        let dirty = push_ram(chan, &mut track, memctx, gate, status)?;
        let took = started.elapsed();
        slog::info!(log, "convergence"; "iter" => iter, "dirty" => dirty,
            "took_ms" => took.as_millis());
        if precopy.done(dirty, took) {
            break;
        }
    }

    // ── Pause ──
    // From here every failure must roll back, so record the phase
    // before the first step that can fail.
    set_phase(status, MigrationPhase::Pause);
    chan.enter_post_pause()?;
    pause_guest(pause_vm, device_pre_pause_fn, paused, gate)?;

    // zvol WCE=1 means writes the guest was told were complete may
    // still sit in cache. `zfs send` ships only committed pool state.
    // A durable sync has no deadline, so a stop does not wait for it.
    // One left behind stops after its current device, and teardown
    // waits for it.
    slog::info!(log, "flushing device backing caches");
    unless_cancelled("migrate-flush", || gate.cancelled(), device_flush_fn)?
        .map_err(|error| {
            MigrateError::Io(format!("device flush failed: {error}"))
        })?;

    if let Some(barrier) = config.zfs_barrier.as_deref() {
        zfs_barrier_wait(barrier, config.deadlines.zfs_barrier, gate, log)?;
    }

    if let Some(path) = config.gate.as_deref() {
        crate::gate::wait(path, config.gate_budget, gate, status, log)?;
    }
    cutover.arm();

    // The destination holds its short post-pause deadline from this
    // signal on, so it goes out only after the waits above.
    chan.send_uncommitted(gate, &Message::PauseSignal)?;

    // Remove the overlay pages before the final pass. The destination
    // reinstalls them from the MSR values, and the RAM image must hold
    // the guest's own bytes at those addresses.
    let hyperv = hyperv_export_fn();

    // ── Post-pause dirty ──
    // Every writer stopped in the pause, so this pass is the last word
    // on guest memory. The device export runs inside it.
    set_phase(status, MigrationPhase::RamPushPostPause);
    let export = || -> Result<Exported, MigrateError> {
        let emulated = device_export_fn()
            .map_err(|e| MigrateError::State(format!("device export: {e}")))?;
        let platform = platform_export_fn()
            .map_err(|e| MigrateError::State(format!("device export: {e}")))?;
        Ok((emulated, platform))
    };
    let owners =
        |(emulated, _): &Exported| Owners::new(&memctx.guest_ram(), emulated);
    let (final_dirty, (mut emulated, platform)) = final_pass(
        chan, &mut track, memctx, gate, status, export, owners, log,
    )?;
    slog::info!(log, "post-pause"; "dirty" => final_dirty);
    let owners = Owners::new(&memctx.guest_ram(), &emulated);

    // ── TimeData ──
    set_phase(status, MigrationPhase::TimeData);
    let time_data = state::export_time_data(hdl, log)?;
    chan.send_uncommitted(gate, &Message::serialized(&time_data)?)?;

    // ── DeviceState ──
    set_phase(status, MigrationPhase::DeviceState);
    let mut dev_state = state::export_device_state(
        hdl,
        config.num_cpus,
        &xsave,
        v10_peer,
        log,
    )?;
    crate::vram::fit_for_peer(&sel.protocol, &mut emulated, log)?;
    dev_state.emulated = emulated;
    dev_state.platform = platform;
    dev_state.hyperv = hyperv;
    slog::info!(log, "exporting device state";
        "devices" => dev_state.emulated.len(),
        "platform" => dev_state.platform.len());
    let mut msg = Message::serialized(&dev_state)?;
    let too_big = |m: &Message| matches!(m, Message::Serialized(d) if d.len() > MAX_SERIALIZED_BYTES);
    if too_big(&msg)
        && crate::vram::drop_both_forms(&mut dev_state.emulated, log)
    {
        msg = Message::serialized(&dev_state)?;
    }
    chan.send_uncommitted(gate, &msg)?;

    // ── RamPull (none needed) ──
    set_phase(status, MigrationPhase::RamPull);
    end_ram(chan, gate, || check_clean(&mut track, memctx, &owners), log)?;

    hand_over(chan, gate, committed, status, log)
}

/// Check that no guest page changed after the final pass, and only
/// then end the RAM phase.
///
/// Nothing on this end writes guest memory after the device export, so
/// a check here holds at the commit too. It comes before the
/// destination says it holds everything: a failure after that would
/// leave the destination unsure whether this end committed.
fn end_ram<S: Transport>(
    chan: &mut Chan<S>,
    gate: &dyn StopGate,
    clean: impl FnOnce() -> Result<(), MigrateError>,
    log: &slog::Logger,
) -> Result<(), MigrateError> {
    if let Err(error) = clean() {
        chan.report_failure(&error, log);
        return Err(error);
    }
    chan.send_uncommitted(gate, &Message::MemEnd)
}

/// Three steps, and the order is the whole point. The destination says
/// it holds everything; this end commits, which is the promise never to
/// run the guest again; only then does the destination start it. A
/// destination that resumed before the commit would run a second copy
/// of the guest against the same disk whenever this end rolled back.
fn hand_over<S: Transport>(
    chan: &mut Chan<S>,
    gate: &dyn StopGate,
    committed: CommittedFn,
    status: &Arc<Mutex<MigrationStatus>>,
    log: &slog::Logger,
) -> Result<(), MigrateError> {
    set_phase(status, MigrationPhase::Finish);
    chan.expect_okay()?;
    gate.commit()?;

    set_phase(status, MigrationPhase::Committed);
    let sent = chan.send(&Message::Okay);
    // Whether or not the commit arrived, this end never runs the guest
    // again by itself, and the destination cannot attach a disk this
    // end still holds.
    committed();
    sent.map_err(|e| {
        MigrateError::Committed(format!(
            "the commit may not have reached the destination: {e}"
        ))
    })?;
    if let Err(e) = chan.set_read_deadline(chan.deadlines().started) {
        slog::warn!(log, "the wait for the start keeps the short deadline";
            "error" => %e);
    }
    chan.expect_okay().map_err(|e| {
        MigrateError::Committed(format!(
            "the destination never confirmed it started the guest: {e}"
        ))
    })?;

    chan.close();
    Ok(())
}

/// Wait for the GZ agent to finish the final ZFS incremental.
///
/// The connect tells the agent that the vCPUs are paused. The byte that
/// comes back is the agent's result. Every failure fails the migration:
/// a destination disk older than guest memory lacks writes that the
/// guest saw complete.
fn zfs_barrier_wait(
    barrier_path: &Path,
    budget: Duration,
    gate: &dyn StopGate,
    log: &slog::Logger,
) -> Result<(), MigrateError> {
    slog::info!(log, "waiting for post-pause ZFS sync";
        "barrier" => %barrier_path.display());
    let mut stream = crate::connect::unix(barrier_path, || gate.cancelled())?
        .map_err(|e| {
        MigrateError::Io(format!("ZFS barrier connect failed: {e}"))
    })?;
    let clone = stream
        .try_clone()
        .map_err(|e| MigrateError::Io(format!("ZFS barrier socket: {e}")))?;
    let shut_log = log.clone();
    gate.on_stop(Box::new(move || {
        if let Err(e) = clone.shutdown(Shutdown::Both) {
            slog::debug!(shut_log, "the ZFS barrier was already closed";
                "error" => %e);
        }
    }));
    stream.set_read_timeout(Some(budget)).map_err(|e| {
        MigrateError::Io(format!("ZFS barrier read timeout: {e}"))
    })?;
    let mut status = [0u8; 1];
    stream.read_exact(&mut status).map_err(|e| {
        cancel_or(
            gate,
            MigrateError::Io(format!("ZFS barrier reported nothing: {e}")),
        )
    })?;
    if status[0] != ZFS_BARRIER_OK {
        return Err(MigrateError::Io(format!(
            "ZFS barrier reported failure (status {})",
            status[0],
        )));
    }
    slog::info!(log, "post-pause ZFS sync complete");
    Ok(())
}

/// Reads and clears the kernel's dirty bitmap for `[gpa, gpa + len)`.
type TrackFn<'a> = dyn FnMut(u64, usize, &mut [u8]) -> std::io::Result<()> + 'a;

fn kernel_tracking(
    hdl: &VmmHdl,
) -> impl FnMut(u64, usize, &mut [u8]) -> std::io::Result<()> + '_ {
    move |gpa, len, bm| hdl.track_dirty_pages(gpa, len, bm)
}

/// Pause the vCPUs, then pause and drain the devices.
///
/// The vCPUs go first, as in Propolis: a guest that still runs keeps
/// submitting to devices that are trying to drain.
fn pause_guest(
    pause_vm: &VmPauseFn,
    device_pre_pause_fn: DevicePrePauseFn,
    paused: &Paused,
    gate: &dyn StopGate,
) -> Result<(), MigrateError> {
    pause_vm().map_err(|e| {
        cancel_or(gate, MigrateError::Io(format!("pause: {e}")))
    })?;
    paused.vcpus.store(true, Ordering::Release);
    not_cancelled(gate)?;
    // Set before the call: a pause that fails half way still left
    // some devices paused, and the rollback must resume them.
    paused.devices.store(true, Ordering::Release);
    device_pre_pause_fn()
        .map_err(|e| MigrateError::State(format!("device pause: {e}")))
}

/// The last RAM pass, with the vCPUs and every device stopped.
///
/// One pass on the wire in two rounds, with the device export between
/// them. A read through the tracked mapping marks a page dirty, and
/// a late completion writes one. The second round sends those pages
/// while the guest is still paused, and the devices are exported again
/// so their state matches that memory. A page still dirty after that
/// fails the commit in [`check_clean`].
#[allow(clippy::too_many_arguments)]
fn final_pass<S: Transport, T>(
    chan: &mut Chan<S>,
    track: &mut TrackFn<'_>,
    memctx: &MemCtx,
    gate: &dyn StopGate,
    status: &Arc<Mutex<MigrationStatus>>,
    export: impl Fn() -> Result<T, MigrateError>,
    owners: impl FnOnce(&T) -> Owners,
    log: &slog::Logger,
) -> Result<(u64, T), MigrateError> {
    let mut sent = send_round(chan, track, memctx, gate, status)?;
    let mut exported = export()?;
    let late = dirty_pages(track, memctx)?;
    if !late.is_empty() {
        slog::warn!(log, "pages written after the first final round; \
            sending them again while paused";
            "pages" => late.len(),
            "first" => owners(&exported).describe(&late));
        sent += send_dirty(late.iter().copied(), gate, |batch| {
            send_batch_sparse(chan, memctx, gate, batch, status)
        })?;
        // A real write moved a ring, so the first export is stale.
        exported = export()?;
    }
    if let Ok(mut s) = status.lock() {
        s.dirty_pages_remaining = sent;
    }
    end_pass(chan, gate)?;
    Ok((sent, exported))
}

/// Read and clear the dirty bitmap, and list every dirty page.
fn dirty_pages(
    track: &mut TrackFn<'_>,
    memctx: &MemCtx,
) -> Result<Vec<u64>, MigrateError> {
    let mut pages = Vec::new();
    for (gpa, len) in memctx.guest_ram() {
        let mut bm = vec![0u8; crate::protocol::bitmap_size(len)];
        track(gpa, len, &mut bm)
            .map_err(|e| MigrateError::Io(format!("track_dirty: {e}")))?;
        pages.extend(PageIter::new(&bm, gpa, len));
    }
    Ok(pages)
}

/// Refuse to hand over while a guest page is still dirty.
///
/// The final pass already sent one more round after the export, so a
/// page dirty here was written by something that still runs while the
/// guest is paused. The bits this read clears do not matter: a failed
/// attempt rolls back, and the next one starts with a full pass.
fn check_clean(
    track: &mut TrackFn<'_>,
    memctx: &MemCtx,
    owners: &Owners,
) -> Result<(), MigrateError> {
    let left = dirty_pages(track, memctx)?;
    if !left.is_empty() {
        return Err(MigrateError::State(format!(
            "{} guest pages were written after the final pass: {}",
            left.len(),
            owners.describe(&left)
        )));
    }
    Ok(())
}

/// Always every page, whatever the dirty bitmap says.
///
/// A failed attempt cleared the bits of the pages it sent, and a
/// destination of a new attempt holds none of them. A dirty-only first
/// pass would leave those pages behind.
fn push_ram_all<S: Transport>(
    chan: &mut Chan<S>,
    track: &mut TrackFn<'_>,
    memctx: &MemCtx,
    gate: &dyn StopGate,
    status: &Arc<Mutex<MigrationStatus>>,
) -> Result<(), MigrateError> {
    for (gpa, len) in memctx.guest_ram() {
        let bm_len = crate::protocol::bitmap_size(len);
        let mut bm = vec![0u8; bm_len];
        // Failing here rather than on the next pass: tracking that does
        // not work costs a full RAM copy before it is noticed.
        track(gpa, len, &mut bm).map_err(|e| {
            MigrateError::Io(format!("dirty tracking unavailable: {e}"))
        })?;

        let num_pages = len / PAGE_SIZE;
        let mut off = 0;
        while off < num_pages {
            let count = BATCH_SIZE.min(num_pages - off);
            let base = gpa + (off * PAGE_SIZE) as u64;
            send_batch(chan, memctx, gate, base, count, status)?;
            off += count;
        }
    }
    end_pass(chan, gate)
}

fn push_ram<S: Transport>(
    chan: &mut Chan<S>,
    track: &mut TrackFn<'_>,
    memctx: &MemCtx,
    gate: &dyn StopGate,
    status: &Arc<Mutex<MigrationStatus>>,
) -> Result<u64, MigrateError> {
    let total = send_round(chan, track, memctx, gate, status)?;
    if let Ok(mut s) = status.lock() {
        s.dirty_pages_remaining = total;
    }
    end_pass(chan, gate)?;
    Ok(total)
}

/// Send every dirty page once, without ending the pass.
fn send_round<S: Transport>(
    chan: &mut Chan<S>,
    track: &mut TrackFn<'_>,
    memctx: &MemCtx,
    gate: &dyn StopGate,
    status: &Arc<Mutex<MigrationStatus>>,
) -> Result<u64, MigrateError> {
    let mut total: u64 = 0;
    for (gpa, len) in memctx.guest_ram() {
        let bm_len = crate::protocol::bitmap_size(len);
        let mut bm = vec![0u8; bm_len];
        track(gpa, len, &mut bm)
            .map_err(|e| MigrateError::Io(format!("track_dirty: {e}")))?;
        total += send_dirty(PageIter::new(&bm, gpa, len), gate, |batch| {
            send_batch_sparse(chan, memctx, gate, batch, status)
        })?;
    }
    Ok(total)
}

fn send_dirty(
    pages: impl Iterator<Item = u64>,
    gate: &dyn StopGate,
    mut send: impl FnMut(&[u64]) -> Result<(), MigrateError>,
) -> Result<u64, MigrateError> {
    let mut total = 0;
    let mut batch: Vec<u64> = Vec::with_capacity(BATCH_SIZE);
    for gpa in pages {
        batch.push(gpa);
        total += 1;
        if batch.len() >= BATCH_SIZE {
            not_cancelled(gate)?;
            send(&batch)?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        not_cancelled(gate)?;
        send(&batch)?;
    }
    Ok(total)
}

fn end_pass<S: Transport>(
    chan: &mut Chan<S>,
    gate: &dyn StopGate,
) -> Result<(), MigrateError> {
    chan.send_uncommitted(gate, &Message::MemEnd)?;
    not_cancelled(gate)?;
    chan.expect_mem_done()
}

fn send_batch<S: Transport>(
    chan: &mut Chan<S>,
    memctx: &MemCtx,
    gate: &dyn StopGate,
    base_gpa: u64,
    count: usize,
    status: &Arc<Mutex<MigrationStatus>>,
) -> Result<(), MigrateError> {
    let raw_size = page_buffer_len(count)?;
    let gpas = build_contiguous_gpas(base_gpa, count)?;
    let mut buf = vec![0u8; raw_size];
    read_pages(memctx, &gpas, &mut buf)?;
    let (data, flags) = compress(&buf);
    chan.send_uncommitted(
        gate,
        &Message::PageBatch {
            base_gpa,
            page_count: page_count(count)?,
            flags,
            data,
        },
    )?;
    if let Ok(mut s) = status.lock() {
        s.pages_transferred += count as u64;
        s.bytes_transferred += raw_size as u64;
    }
    Ok(())
}

fn send_batch_sparse<S: Transport>(
    chan: &mut Chan<S>,
    memctx: &MemCtx,
    gate: &dyn StopGate,
    gpas: &[u64],
    status: &Arc<Mutex<MigrationStatus>>,
) -> Result<(), MigrateError> {
    if gpas.is_empty() {
        return Ok(());
    }
    let base = gpas[0];
    if are_contiguous(gpas) {
        return send_batch(chan, memctx, gate, base, gpas.len(), status);
    }
    let raw_size = page_buffer_len(gpas.len())?;
    let count = gpas.len();
    let mut buf = vec![0u8; raw_size];
    read_pages(memctx, gpas, &mut buf)?;
    let (data, flags) = compress(&buf);
    chan.send_uncommitted(gate, &Message::MemFetch(gpas.to_vec()))?;
    chan.send_uncommitted(
        gate,
        &Message::PageBatch {
            base_gpa: base,
            page_count: page_count(count)?,
            flags,
            data,
        },
    )?;
    if let Ok(mut s) = status.lock() {
        s.pages_transferred += count as u64;
        s.bytes_transferred += raw_size as u64;
    }
    Ok(())
}

fn page_count(count: usize) -> Result<u32, MigrateError> {
    u32::try_from(count).map_err(|_| {
        MigrateError::Codec(format!("invalid page count: {count}"))
    })
}

fn compress(raw: &[u8]) -> (Vec<u8>, u32) {
    match zstd::bulk::compress(raw, ZSTD_LEVEL) {
        Ok(c) if c.len() < raw.len() => (c, PAGE_BATCH_FLAG_ZSTD),
        _ => (raw.to_vec(), 0),
    }
}

#[cfg(test)]
mod tests;
