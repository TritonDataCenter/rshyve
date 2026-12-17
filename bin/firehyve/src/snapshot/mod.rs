// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Memory snapshots: pause, save, resume, and restore into a new VM.
//!
//! The host is the barrier. It sends `pause`, which stops every device
//! with its I/O drained and then the vCPUs, and makes the disks
//! durable. The host snapshots the disks. `snapshot` writes the VM into
//! three files the host opened, the manifest last; the host renames
//! the manifest into place, and sends `resume` or `halt`.
//!
//! A VM started with `--restore` comes up paused. The host gives the
//! guest agent its new identity setup and sends `release`; only then do
//! the vCPUs run. A restored guest is told that its host side changed:
//! vsock posts a transport reset, and each NIC takes its link down and
//! up, because the host ends of its connections and its VNIC are new.

pub mod devices;
pub mod format;
#[cfg(target_os = "freebsd")]
pub mod freebsd;
pub mod memory;
pub mod restore;
mod save;

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use slog::{info, warn};

use vmm_core::cpuid::CpuBaseline;
use vmm_core::hdl::VmmHdl;
use vmm_core::mem::PhysMap;
use vmm_devices::quiesce::NamedDevice;
use vmm_devices::IndicatedState;
use vmm_machine::signal::{GuestStop, HdlStop};
use vmm_machine::{DeviceRegistry, HotplugEngines, VmPause, VmPauseGate};
use vmm_virtio::pci::VirtioPciDevice;
use vmm_virtio::tap::VirtioNetTap;
use vmm_virtio::viona::VirtioViona;
use vmm_virtio::vsock::control::{ControlReply, SnapshotFiles, SnapshotThen};
use vmm_virtio::vsock::device::VirtioVsock;

use crate::control::VmLifecycle;

/// How long the devices have to drain their in-flight I/O.
const QUIESCE_BUDGET: Duration = Duration::from_secs(10);
/// How long a restored NIC shows its link down.
const LINK_BOUNCE: Duration = Duration::from_millis(1500);
/// How long after `release` the queues are kicked again: the vCPUs
/// have to be running for a driver to take the interrupt.
const KICK_DELAY: Duration = Duration::from_millis(100);

/// The parts of the VM a save and a restore read and write.
pub struct Vm {
    pub hdl: Arc<VmmHdl>,
    pub physmap: Arc<PhysMap>,
    pub registry: Arc<DeviceRegistry>,
    pub num_cpus: u32,
    pub max_cpus: u32,
    pub mem_size: u64,
    pub cpu_baseline: CpuBaseline,
    /// This firehyve's version, for the manifest.
    pub vmm: String,
    /// The one VM pause. Held from a restore until `release`, and from
    /// `pause` until `resume`.
    pub gate: Arc<VmPauseGate>,
    pub log: slog::Logger,
}

impl Vm {
    /// Guest RAM as `(gpa, len)`, ascending.
    pub fn ram(&self) -> Vec<(u64, u64)> {
        self.physmap
            .guest_ram()
            .into_iter()
            .map(|(gpa, len)| (gpa, len as u64))
            .collect()
    }
}

/// The devices a restored guest must be told about.
#[derive(Default)]
pub struct Resets {
    pub vsock: Vec<Arc<VirtioPciDevice<VirtioVsock>>>,
    pub viona: Vec<Arc<VirtioPciDevice<VirtioViona>>>,
    pub tap: Vec<Arc<VirtioPciDevice<VirtioNetTap>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunState {
    Running,
    /// Stopped by `pause` or `snapshot`. `resume` runs it again.
    Paused,
    /// Restored and not yet released.
    Held,
}

impl RunState {
    fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Held => "restored",
        }
    }
}

/// The lifecycle verbs, over one VM.
pub struct VmControl {
    vm: Vm,
    stop: HdlStop,
    resets: Resets,
    /// Set once the CPU and memory engines exist, after the vCPUs.
    hotplug: OnceLock<HotplugEngines>,
    /// Why this VM cannot be saved, for devices without snapshot state.
    no_snapshot: OnceLock<&'static str>,
    /// Held across a whole verb, so two sessions cannot interleave a
    /// pause with a save.
    run: Mutex<RunState>,
}

impl VmControl {
    /// `restored` says the VM came from `--restore` and its pause is
    /// still held.
    pub fn new(vm: Vm, resets: Resets, restored: bool) -> Arc<Self> {
        let stop = HdlStop::new(Arc::clone(&vm.hdl));
        let run = if restored {
            RunState::Held
        } else {
            RunState::Running
        };
        Arc::new(Self {
            vm,
            stop,
            resets,
            hotplug: OnceLock::new(),
            no_snapshot: OnceLock::new(),
            run: Mutex::new(run),
        })
    }

    pub fn set_hotplug(&self, hotplug: HotplugEngines) {
        if self.hotplug.set(hotplug).is_err() {
            warn!(self.vm.log, "hotplug engines were installed twice");
        }
    }

    pub fn refuse_snapshots(&self, why: &'static str) {
        let _ = self.no_snapshot.set(why);
    }

    /// A panic elsewhere cannot leave one enum half written.
    fn lock(&self) -> MutexGuard<'_, RunState> {
        self.run.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn named_devices(&self) -> Vec<NamedDevice> {
        vmm_machine::registry_named_devices(&self.vm.registry)
    }

    /// The saved shape is the boot shape, so a VM that grew cannot be
    /// saved.
    fn refuse_growth(&self) -> Result<(), String> {
        let Some(hotplug) = self.hotplug.get() else {
            return Ok(());
        };
        let cpus = hotplug.cpu.as_ref().map_or(0, |cpus| {
            (cpus.boot_cpus()..cpus.max_cpus())
                .filter(|id| cpus.is_online(*id))
                .count()
        });
        let bytes = hotplug.mem.as_ref().map_or(0, |mem| mem.bytes_added());
        if cpus > 0 || bytes > 0 {
            return Err(format!(
                "a VM that grew after boot cannot be saved ({cpus} CPUs and \
                 {bytes} bytes added)"
            ));
        }
        Ok(())
    }

    /// Stop every device with its I/O drained, then the vCPUs, then make
    /// the disks durable, and set `run` to what the VM is now. Anything
    /// that fails puts the VM back running if it can.
    fn pause_now(&self, run: &mut RunState) -> Result<(), String> {
        let devices = self.named_devices();
        for named in &devices {
            if named.device.lifecycle_state() != Some(IndicatedState::Pause) {
                named.device.pause_within(QUIESCE_BUDGET);
            }
        }
        let report = vmm_devices::quiesce::wait_all_quiesced_named(
            &devices,
            QUIESCE_BUDGET,
        );
        if !report.is_empty() {
            resume_devices(&devices);
            return Err(format!(
                "devices did not drain in {} s: {:?}",
                QUIESCE_BUDGET.as_secs(),
                report.names()
            ));
        }
        if let Err(e) = self.vm.gate.pause() {
            resume_devices(&devices);
            return Err(format!("pause the vCPUs: {e}"));
        }
        let held = devices
            .iter()
            .try_for_each(|named| named.device.pause_for_migration())
            .map_err(|e| format!("a device kept running: {e}"))
            .and_then(|()| {
                vmm_machine::flush_durable(&self.vm.registry, || false)
                    .map_err(|e| format!("make the disks durable: {e}"))
            });
        if let Err(why) = held {
            if let Err(e) = self.resume_now() {
                warn!(self.vm.log, "the VM stays paused"; "error" => &e);
                *run = RunState::Paused;
            }
            return Err(why);
        }
        *run = RunState::Paused;
        Ok(())
    }

    /// The reverse of [`Self::pause_now`]. A refused resume keeps the
    /// pause held, and the caller keeps the VM paused with it.
    fn resume_now(&self) -> Result<(), String> {
        self.vm
            .gate
            .resume()
            .map_err(|e| format!("resume the vCPUs: {e}"))?;
        let devices = self.named_devices();
        resume_devices(&devices);
        for named in &devices {
            if let Err(e) = named.device.resume_after_migration() {
                warn!(self.vm.log, "a device's rings stayed paused";
                    "device" => named.device.type_name(), "error" => %e);
            }
        }
        Ok(())
    }

    /// Run a restored guest, and tell it that its host side is new.
    fn release_now(&self) -> Result<(), String> {
        resume_devices(&self.named_devices());
        self.vm
            .gate
            .resume()
            .map_err(|e| format!("start the vCPUs: {e}"))?;
        for vsock in &self.resets.vsock {
            vmm_virtio::vsock::device::reset_transport(vsock);
        }
        for nic in &self.resets.viona {
            if let Err(e) =
                vmm_virtio::viona::bounce_link(nic, LINK_BOUNCE, &self.vm.log)
            {
                warn!(self.vm.log, "the NIC link was not bounced";
                    "error" => %e);
            }
        }
        for nic in &self.resets.tap {
            if let Err(e) =
                vmm_virtio::tap::bounce_link(nic, LINK_BOUNCE, &self.vm.log)
            {
                warn!(self.vm.log, "the tap link was not bounced";
                    "error" => %e);
            }
        }
        // The restore raised an interrupt per live queue while the
        // vCPUs were stopped. This one reaches a running driver.
        let devices = self.vm.registry.lifecycle_devices();
        let log = self.vm.log.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("restore-kick".into())
            .spawn(move || {
                vmm_core::thread::sleep(KICK_DELAY);
                for device in &devices {
                    device.post_restore_kick();
                }
            })
        {
            warn!(log, "the queues were not kicked after release";
                "error" => %e);
        }
        info!(self.vm.log, "restored VM released");
        Ok(())
    }

    /// Let paused vCPUs run into a suspend already requested: a vCPU
    /// held by the pause never sees it.
    fn run_into_stop(&self, run: &mut RunState) -> std::io::Result<()> {
        if *run != RunState::Running {
            self.resume_now().map_err(std::io::Error::other)?;
            *run = RunState::Running;
        }
        Ok(())
    }
}

fn resume_devices(devices: &[NamedDevice]) {
    for named in devices {
        if matches!(
            named.device.lifecycle_state(),
            None | Some(IndicatedState::Pause)
        ) {
            named.device.resume();
        }
    }
}

fn growth_refused(run: RunState) -> Option<String> {
    (run != RunState::Running)
        .then(|| format!("the VM is {}; hot-add needs it running", run.name()))
}

fn ok(word: &str) -> ControlReply {
    ControlReply::record(["state".to_string(), word.to_string()])
}

impl VmLifecycle for VmControl {
    fn state(&self) -> &'static str {
        // A verb holds the lock for as long as it runs, and a save runs
        // for seconds; `status` must not wait that out.
        match self.run.try_lock() {
            Ok(run) => run.name(),
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().name(),
            Err(std::sync::TryLockError::WouldBlock) => "busy",
        }
    }

    fn pause(&self) -> ControlReply {
        let mut run = self.lock();
        if *run == RunState::Running {
            if let Err(why) = self.pause_now(&mut run) {
                return ControlReply::refused(why);
            }
            info!(self.vm.log, "VM paused");
        }
        ok(run.name())
    }

    fn resume(&self) -> ControlReply {
        let mut run = self.lock();
        match *run {
            RunState::Running => {}
            RunState::Paused => {
                if let Err(why) = self.resume_now() {
                    return ControlReply::refused(why);
                }
                *run = RunState::Running;
                info!(self.vm.log, "VM resumed");
            }
            RunState::Held => {
                return ControlReply::refused(
                    "this VM was restored and is not released; send release",
                )
            }
        }
        ok(run.name())
    }

    fn release(&self) -> ControlReply {
        let mut run = self.lock();
        if *run != RunState::Held {
            return ControlReply::refused(
                "release is only for a VM started with --restore and not \
                 yet released",
            );
        }
        if let Err(why) = self.release_now() {
            return ControlReply::refused(why);
        }
        *run = RunState::Running;
        ok(run.name())
    }

    fn snapshot(
        &self,
        then: SnapshotThen,
        files: SnapshotFiles,
    ) -> ControlReply {
        if let Some(why) = self.no_snapshot.get() {
            return ControlReply::refused(*why);
        }
        let mut run = self.lock();
        if let Err(why) = self.refuse_growth() {
            return ControlReply::refused(why);
        }
        let paused_here = *run == RunState::Running;
        if paused_here {
            if let Err(why) = self.pause_now(&mut run) {
                return ControlReply::refused(why);
            }
        }
        #[cfg(target_os = "freebsd")]
        let saved = freebsd::save(&self.vm, &files);
        #[cfg(not(target_os = "freebsd"))]
        let saved = save::save(&self.vm, &files);
        let saved = match saved {
            Ok(saved) => saved,
            Err(why) => {
                warn!(self.vm.log, "snapshot failed"; "error" => &why);
                if paused_here {
                    match self.resume_now() {
                        Ok(()) => *run = RunState::Running,
                        Err(e) => warn!(self.vm.log, "the VM stays paused";
                            "error" => &e),
                    }
                }
                return ControlReply::refused(why);
            }
        };
        info!(self.vm.log, "snapshot written";
            "memory_bytes" => saved.memory_len,
            "state_bytes" => saved.state.len,
            "ms" => saved.elapsed_ms);
        let next = match then {
            SnapshotThen::Hold => Ok(()),
            SnapshotThen::Resume if *run == RunState::Held => {
                self.release_now().map(|()| *run = RunState::Running)
            }
            SnapshotThen::Resume => {
                self.resume_now().map(|()| *run = RunState::Running)
            }
            SnapshotThen::Exit => self
                .stop
                .halt()
                .and_then(|()| self.run_into_stop(&mut run))
                .map_err(|e| format!("halt: {e}")),
        };
        if let Err(why) = next {
            return ControlReply::refused(format!(
                "the snapshot is written, then: {why}"
            ));
        }
        ControlReply::list(vec![
            vec!["state".into(), run.name().into()],
            vec!["state_bytes".into(), saved.state.len.to_string()],
            vec!["state_crc32".into(), format!("{:08x}", saved.state.crc32)],
            vec!["memory_bytes".into(), saved.memory_len.to_string()],
            vec!["regions".into(), saved.regions.to_string()],
            vec!["ms".into(), saved.elapsed_ms.to_string()],
        ])
    }

    fn grow(&self, add: &mut dyn FnMut() -> ControlReply) -> ControlReply {
        let run = self.lock();
        match growth_refused(*run) {
            Some(why) => ControlReply::refused(why),
            None => add(),
        }
    }
}

/// The signal path and the `halt` verb stop through this, so a paused
/// VM still stops.
impl GuestStop for VmControl {
    fn request_poweroff(
        &self,
    ) -> std::io::Result<vmm_machine::signal::ShutdownDelivery> {
        let delivery = self.stop.request_poweroff()?;
        self.run_into_stop(&mut self.lock())?;
        Ok(delivery)
    }

    fn halt(&self) -> std::io::Result<()> {
        // Before the lock: a save in progress holds it, and the suspend
        // has to be pending when it lets go.
        self.stop.halt()?;
        self.run_into_stop(&mut self.lock())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new vCPU would run under the pause, and a held VM is the
    /// saved shape until it is released.
    #[test]
    fn hot_add_needs_a_running_vm() {
        assert_eq!(growth_refused(RunState::Running), None);
        for run in [RunState::Paused, RunState::Held] {
            let why = growth_refused(run).expect("refused");
            assert!(why.contains(run.name()), "{why}");
        }
    }
}
