// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! firehyve: a microVM built on the shared vmm crates.
//!
//! Direct-kernel boot, virtio devices only. No UEFI, no live
//! migration, no control socket, no PCI passthrough, and no device
//! added after boot. A VM can be saved to disk and started again from
//! it (`snapshot`). Once every device is open the privilege sets are
//! locked and the process drops to a numeric uid
//! (`vmm_machine::privilege`).

mod argfile;
mod console;
mod control;
mod desktop;
mod devices;
mod snapshot;

use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use slog::{error, info, warn};

use vmm_config::Cli;
use vmm_core::unixsock::peercred::{install_policy, ListenerOwner, PeerPolicy};
use vmm_machine::devspec;
use vmm_machine::privilege::{
    LockReport, OpenWitness, PrivPlan, RunAs, SANDBOX_RUN_AS,
};
use vmm_machine::signal::GuestStop;
use vmm_machine::{DeviceRegistry, HotplugEngines, VcpuSetup, VmPauseGate};
use vmm_virtio::vsock::control::{ControlSink, ControlSlot};

use control::{PrivStatus, Runtime, VmLifecycle};

/// Kernel command line used when `--cmdline` is absent. It names
/// `ttyS0`, which is why COM1 is always attached.
use vmm_config::DEFAULT_CMDLINE;

/// How long the exit path waits for the console writer thread. Bounded
/// so a consumer that stopped reading cannot hold the VMM open.
const CONSOLE_FLUSH_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(5);

/// What the sandbox path adds over the flags the device catalog reads.
///
/// The privilege drop has no off switch here: `--priv-drop=false` is
/// refused, so every firehyve ends at `run_as`.
#[derive(Debug)]
struct Hardening {
    run_as: RunAs,
}

/// Read the hardening flags and refuse what the lock would break.
fn hardening_from_cli(cli: &Cli) -> anyhow::Result<Hardening> {
    anyhow::ensure!(
        cli.priv_drop != Some(false),
        "the privilege drop is mandatory on firehyve; --priv-drop=false \
         is refused"
    );
    let default = (SANDBOX_RUN_AS.uid, SANDBOX_RUN_AS.gid);
    let (uid, gid) = cli.run_as_or(Some(default))?.unwrap_or(default);
    // virtio-fs serves FUSE from this process and opens host files for
    // the life of the VM. With file_write gone every write would fail
    // after the lock, so a share is refused up front rather than left
    // to break under the guest.
    if let Some(spec) = cli
        .pci_slot
        .iter()
        .find(|spec| devspec::parts(spec).driver == "virtio-fs")
    {
        anyhow::bail!(
            "virtio-fs cannot run under the privilege lock; remove '-s {spec}'"
        );
    }
    Ok(Hardening {
        run_as: RunAs { uid, gid },
    })
}

/// Lock the privilege sets and drop. One log line, because CI cannot
/// run the syscalls and an operator has to be able to read that the
/// VMM took the locked path.
fn apply_privilege_lock(
    plan: &PrivPlan,
    hardening: &Hardening,
    witness: &OpenWitness,
    log: &slog::Logger,
) -> anyhow::Result<PrivStatus> {
    let report: LockReport = plan
        .lock(witness, Some(hardening.run_as))
        .map_err(|e| anyhow::anyhow!("privilege drop failed: {e}"))?;
    info!(log, "privilege drop: on"; "sets" => report.summary());
    Ok(PrivStatus {
        floor: report.floor.iter().cloned().collect(),
        uid: hardening.run_as.uid,
        gid: hardening.run_as.gid,
    })
}

fn build_info() -> vmm_machine::build_info::BuildInfo {
    vmm_machine::build_info::BuildInfo {
        name: "firehyve",
        version: env!("CARGO_PKG_VERSION"),
        stamp: vmm_machine::build_stamp!(),
        migrate_protocols: &[],
    }
}

/// Reject every shared-grammar flag firehyve cannot honor, so an
/// operator learns at startup instead of from a guest that misbehaves.
///
/// An option the bhyve zone brand puts on every zone is accepted and
/// logged, because a refusal means an unmodified brand can never start
/// this binary. An option that changes guest behaviour is still refused.
fn validate_cli(cli: &Cli, log: &slog::Logger) -> anyhow::Result<()> {
    anyhow::ensure!(
        cli.vcpu_locality.is_none(),
        "--vcpu-locality requires SmartOS rshyve"
    );
    anyhow::ensure!(!cli.x2apic, "--x2apic requires SmartOS rshyve");
    anyhow::ensure!(!cli.invpcid, "--invpcid requires SmartOS rshyve");
    anyhow::ensure!(
        cli.migrate_listen.is_none(),
        "firehyve does not support --migrate-listen; live migration is rshyve only"
    );
    anyhow::ensure!(
        cli.control_socket.is_none(),
        "firehyve does not support --control-socket"
    );
    anyhow::ensure!(
        cli.ring_config.is_none(),
        "firehyve does not support --ring-config; MantaBlock disks are rshyve only"
    );
    anyhow::ensure!(
        !cli.vtpm && cli.vtpm_state_dir.is_none(),
        "firehyve does not support --vtpm; vTPM is rshyve only"
    );
    anyhow::ensure!(
        !cli.hyperv && cli.tsc_freq_hz.is_none(),
        "firehyve does not support --hyperv; enlightenments are rshyve only"
    );
    anyhow::ensure!(
        cli.mdata_nics.is_none()
            && cli.mdata_resolvers.is_none()
            && cli.mdata_ssh_keys.is_none()
            && cli.mdata_root_pw.is_none(),
        "firehyve does not support the --mdata-* flags; there is no COM2 agent"
    );
    // `boot.c` appends `-l bootrom,<rom>` to every bhyve zone. It uses
    // a default ROM when the zonecfg attr is unset, and nothing turns
    // this off. firehyve boots the kernel directly, so nothing loads
    // from the ROM and guest behaviour does not change. A refusal
    // blocks the unmodified brand, so the entry is accepted and logged.
    for entry in cli.lpc.iter().filter(|a| a.starts_with("bootrom,")) {
        warn!(log, "bootrom ignored";
            "requested" => entry.trim_start_matches("bootrom,"),
            "reason" => "firehyve boots the kernel directly and has no \
                         UEFI path",
        );
    }
    // A misspelled hotplug key otherwise gives a VM with no hot-add
    // window and no error.
    cli.check_hotplug_options()?;
    console::report_serial_backends(&cli.lpc, log);
    // attach_pci_devices takes bootindex-stripped specs, and a
    // direct-booted kernel has no firmware boot order for an index to
    // steer. Accepting the token would silently drop it.
    if let Some(spec) = cli
        .pci_slot
        .iter()
        .find(|s| s.split(',').any(|f| f.starts_with("bootindex=")))
    {
        anyhow::bail!(
            "firehyve boots the kernel directly and has no boot order; \
             remove bootindex from '-s {spec}'"
        );
    }
    anyhow::ensure!(
        cli.kernel.is_some() || cli.restore.is_some(),
        "firehyve has no UEFI path; --kernel is required"
    );
    anyhow::ensure!(
        cli.restore.is_none() || cli.display.is_none(),
        "{}",
        desktop::NO_SNAPSHOT
    );
    Ok(())
}

/// What a restored VM does when its guest asks for a reboot.
///
/// The brand restarts the zone with the same argv, `--restore` and
/// all, so a reboot would put the guest back at the snapshot and lose
/// everything it did since. It halts instead, and the host starts the
/// zone again with a boot argv.
fn restored_outcome(
    outcome: vmm_machine::RunOutcome,
    restored: bool,
    log: &slog::Logger,
) -> vmm_machine::RunOutcome {
    if restored && outcome == vmm_machine::RunOutcome::Reboot {
        warn!(log, "guest reboot after a restore; halting instead";
            "reason" => "the zone would restore the same snapshot again");
        return vmm_machine::RunOutcome::Halt;
    }
    outcome
}

/// The devices with no PCI address that a snapshot carries, under the
/// ids rshyve uses for them.
fn register_platform_devices(
    registry: &DeviceRegistry,
    devices: [(&str, Arc<dyn vmm_devices::Lifecycle>); 4],
) -> anyhow::Result<()> {
    for (id, device) in devices {
        vmm_machine::register_platform(registry, id, device)
            .map_err(|e| anyhow::anyhow!("failed to register {id}: {e}"))?;
    }
    Ok(())
}

/// Arm every vsock control slot with the machine inventory.
///
/// Returns the sink so the caller can report that the interface is up,
/// and `None` when the machine has no vsock device to serve it on.
fn install_control_sink(
    slots: &[ControlSlot],
    registry: &Arc<DeviceRegistry>,
    hotplug: HotplugEngines,
    num_cpus: u32,
    max_cpus: u32,
    mem_size: usize,
    runtime: Runtime,
) -> Option<Arc<dyn ControlSink>> {
    if slots.is_empty() {
        return None;
    }
    let sink: Arc<dyn ControlSink> = Arc::new(control::Inventory::new(
        Arc::clone(registry),
        hotplug,
        num_cpus,
        max_cpus,
        mem_size,
        runtime,
    ));
    for slot in slots {
        slot.install(Arc::clone(&sink));
    }
    Some(sink)
}

/// Load the kernel and enter the BSP at its entry point.
fn load_and_enter_kernel(
    cli: &Cli,
    machine: &vmm_core::machine::Machine,
    cmdline: &str,
    mem_size: usize,
    acpi: &vmm_machine::AcpiTables,
    log: &slog::Logger,
) -> anyhow::Result<()> {
    let kernel_path = cli
        .kernel
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("--kernel is required"))?;
    // The protocol comes out of the file, so there is no --boot flag.
    // Reading the image and copying it into guest memory are timed
    // apart: they are the two largest items on the boot path and they
    // have different fixes, so one number for both hides which is
    // moving.
    let t_read = Instant::now();
    let kernel = vmm_boot::BootImage::open(kernel_path)?;
    let initrd = cli
        .initrd
        .as_deref()
        .map(vmm_boot::InitrdImage::open)
        .transpose()?;
    let read_us = t_read.elapsed().as_micros() as u64;

    let t_load = Instant::now();
    let entry = kernel.load(
        machine.memctx(),
        cmdline,
        initrd.as_ref(),
        mem_size,
        acpi.rsdp_addr(),
    )?;
    info!(log, "kernel loaded";
        "protocol" => format!("{:?}", kernel.protocol()),
        "entry" => format!("{entry:#x}"),
        "read_us" => read_us,
        "load_us" => t_load.elapsed().as_micros() as u64,
        "cmdline" => cmdline,
    );

    // `BspEntry::Custom` only borrows the closure, so it needs a name.
    let setup_bsp = |bsp: &vmm_core::vcpu::Vcpu| kernel.setup_bsp(bsp);
    vmm_machine::activate_vcpus(
        machine,
        cli.vmexit_on_hlt,
        vmm_machine::BspEntry::Custom(&setup_bsp),
        log,
    )?;

    Ok(())
}

/// Fix the peer policy for the life of the process, before any socket
/// is bound and naming the identity the process ends at. Every listener
/// bound after this is chowned to that identity.
fn install_peer_policy(hardening: &Hardening) -> anyhow::Result<()> {
    let policy = PeerPolicy::for_process(Some(ListenerOwner {
        uid: hardening.run_as.uid,
        gid: hardening.run_as.gid,
    }))?;
    install_policy(policy)
        .map_err(|_| anyhow::anyhow!("the peer policy was installed twice"))
}

/// The phase sequence. Ordering is load-bearing: ACPI tables are written
/// before the kernel is loaded because the loader is handed the RSDP
/// address, and the SIGTERM handler is installed after the vCPU threads
/// exist so a power-off reaches a running VM.
fn run(
    cli: Cli,
    log: &slog::Logger,
) -> anyhow::Result<vmm_machine::RunOutcome> {
    // Phase 1: reject what this binary cannot honor. The hot-add
    // window is checked before the VM exists, so a bad window costs no
    // boot.
    validate_cli(&cli, log)?;
    let started = Instant::now();
    // Opened before the VM exists, so a missing or unfinished snapshot
    // costs no VM. It is checked against the VM once that is built.
    let restore = cli
        .restore
        .as_deref()
        .map(snapshot::restore::Opened::open)
        .transpose()?;
    if let Some(opened) = &restore {
        info!(log, "restoring from a snapshot";
            "dir" => cli.restore.as_deref().map(|d| d.display().to_string()),
            // The file says this, so it is cut and escaped.
            "saved_by" => opened
                .manifest()
                .vmm
                .chars()
                .take(80)
                .collect::<String>()
                .escape_debug()
                .to_string());
    }
    let restoring = restore.is_some();
    // FreeBSD maps a restored VM's RAM from the memory file when it
    // allocates it, so the image goes in before the VM exists.
    #[cfg(target_os = "freebsd")]
    let ram_image = restore.as_ref().map(|o| o.ram_image()).transpose()?;
    #[cfg(not(target_os = "freebsd"))]
    let ram_image = None;
    let hardening = hardening_from_cli(&cli)?;
    // Read before the lock: it names a password file.
    let display = desktop::DisplayPlan::from_cli(&cli)?;
    // The inherited set is read now, before any device opens, and the
    // lock runs once the last one has. A platform without privilege
    // sets refuses here rather than boot unreduced.
    let plan = PrivPlan::begin_from_process()
        .map_err(|e| anyhow::anyhow!("privilege drop cannot start: {e}"))?;
    // Before the first socket is bound, because the peer gate runs for
    // the life of the VM and every listener is chowned to the identity
    // the process ends at.
    install_peer_policy(&hardening)?;
    // Resolved here, not at load time: a command line that is malformed
    // or supplied twice must cost no VM. `--cmdline-base64` is the form
    // the bhyve zone brand can carry, because it splits its only
    // pass-through attr on whitespace.
    let cmdline = cli
        .kernel_cmdline()?
        .unwrap_or_else(|| DEFAULT_CMDLINE.to_string());
    // Read once. The MADT slot count, the CPU register file and the
    // hot-add engine all use it, so the guest never sees a slot that
    // no engine can fill.
    let vm_opts = vmm_machine::VmOpts::from_cli(&cli)?;
    let mem_window = vmm_machine::mem_hotplug_window(&vm_opts)?;

    // Phase 2: create the VM. No bootrom, so nothing goes into guest
    // memory before finalize.
    let num_cpus = vm_opts.num_cpus;
    let max_cpus = vm_opts.max_cpus;
    let mem_size = vm_opts.mem_size;
    let version = build_info().short();
    let opts = vmm_machine::MachineOpts {
        vm_name: &cli.vm_name,
        num_cpus,
        mem_size,
        create_opts: vmm_core::hdl::CreateOpts {
            force: true,
            use_reservoir: cli.use_reservoir(),
            // Dirty tracking exists to serve live migration, which this
            // binary does not have. A snapshot copies all of RAM.
            track_dirty: false,
            ram_image,
        },
        banner: "firehyve starting",
        version: &version,
    };
    let mut pre_finalize = vmm_machine::no_pre_finalize;
    let build = vmm_machine::build_machine(&opts, &mut pre_finalize, log)?;
    let machine = build.machine;

    // CPUID stays outside build_machine because rshyve adds Hyper-V
    // leaves at this point. firehyve applies the baseline only.
    let baseline: vmm_core::cpuid::CpuBaseline = cli.cpu_baseline.parse()?;
    // Keep the table: a CPU added later must get the same one as the
    // boot CPUs.
    let cpuid = vmm_core::cpuid::apply_cpuid_table(
        machine.hdl(),
        num_cpus,
        baseline,
        false,
        &[],
        log,
    )
    .map_err(|e| anyhow::anyhow!("failed to apply CPU baseline: {e}"))?;

    // Phase 3: chipset and kernel-emulated devices.
    let chipset_devs = vmm_machine::init_chipset(&machine, log)?;

    // Phase 4: timers, PM, pvpanic.
    let timer_pm = vmm_machine::setup_timers_and_pm(
        &machine,
        vmm_machine::HotplugOpts::from_vm(&vm_opts),
        log,
    )?;

    // Phase 5: serial console, then the COM2 marker channel.
    let com1 =
        console::setup_console(&machine, &chipset_devs.pic, &cli.lpc, log)?;
    let com2 = console::setup_com2(&machine, &chipset_devs.pic, log)?;

    // Phase 6: fw_cfg, ACPI, SMBIOS. No boot order, no TPM2 table.
    let (fwcfg, acpi) = vmm_machine::setup_fwcfg_and_acpi(
        &machine,
        &vm_opts,
        vmm_devices::acpi::PowerButton::Absent,
        Vec::new(),
        None,
        log,
    )?;

    // Phase 7: PCI devices. An unknown driver name is an error, not a
    // silent omission.
    let input = Arc::new(vmm_devices::InputBroker::default());
    let owned_ctx = Arc::new(vmm_machine::pci::OwnedPciCtx::new(
        &machine,
        &chipset_devs.chipset,
        &input,
        log,
    ));
    let ctx = vmm_machine::PciDeviceCtx::borrow_from(&owned_ctx);
    // The factory borrows the list, so it ends with this block.
    let mut attached = devices::Attached::default();
    let mut desktop_devices = desktop::Attached::default();
    let mut specs = cli.pci_slot.clone();
    specs.extend(display.iter().flat_map(desktop::DisplayPlan::specs));
    let attachment = {
        let mut factory = |spec: &str, ctx: &vmm_machine::PciDeviceCtx<'_>| {
            if let Some(made) = display
                .as_ref()
                .and_then(|plan| plan.create(spec, ctx, &mut desktop_devices))
            {
                return made;
            }
            devices::create_pci_device(
                spec,
                num_cpus,
                ctx,
                &mut attached,
                restoring,
            )
        };
        vmm_machine::attach_pci_devices(&ctx, &specs, &mut factory)?
    };
    let control_slots = std::mem::take(&mut attached.control);

    // The PM phase runs before the registry exists, so its handles are
    // registered here. Without them the GPE0 block is not reset.
    vmm_machine::register_pm_devices(&attachment.registry, &timer_pm)?;
    // The earlier phases built these outside the `-s` factory. A
    // snapshot carries their state under these ids.
    register_platform_devices(
        &attachment.registry,
        [
            ("lpc/com1", com1),
            ("lpc/com2", com2),
            ("chipset/i440fx", Arc::clone(&chipset_devs.chipset) as _),
            ("fwcfg", fwcfg),
        ],
    )?;

    // No PCI hotplug engine: the device set is fixed at boot, so there
    // is nothing to add and no eject to finish. CPU and memory hot-add
    // keep their engines; neither opens a host file.
    let pci_hotplug = None;
    let mem_hotplug = vmm_machine::start_mem_hotplug(
        mem_window,
        &machine,
        timer_pm.hotplug.as_ref(),
        log,
    )?;

    let vm = snapshot::Vm {
        hdl: Arc::clone(machine.hdl()),
        physmap: Arc::clone(machine.physmap()),
        registry: Arc::clone(&attachment.registry),
        num_cpus,
        max_cpus,
        mem_size: mem_size as u64,
        cpu_baseline: baseline,
        vmm: version.clone(),
        gate: VmPauseGate::over_hdl(Arc::clone(machine.hdl())),
        log: log.clone(),
    };

    // Phase 8: load the kernel and enter the BSP at its entry point, or
    // load the snapshot and hold the vCPUs paused for `release`.
    match restore {
        Some(opened) => {
            let t_restore = Instant::now();
            #[cfg(target_os = "freebsd")]
            snapshot::freebsd::apply(opened, &vm, &machine, cli.vmexit_on_hlt)?;
            #[cfg(not(target_os = "freebsd"))]
            opened.apply(&vm, &machine, cli.vmexit_on_hlt)?;
            info!(log, "snapshot restored; vCPUs held for release";
                "restore_us" => t_restore.elapsed().as_micros() as u64);
        }
        None => load_and_enter_kernel(
            &cli, &machine, &cmdline, mem_size, &acpi, log,
        )?,
    }

    // The guest can run now, so tell the brand. `vmadm create` waits on
    // this rename, not on the process, and stops after 300 s. C bhyve
    // calls `mark_provisioned` at the same point in `main`, after it
    // starts the vCPUs. The rename needs file access, so it must stay
    // before any privilege drop.
    vmm_machine::provision::mark_provisioned(log);

    // Phase 8b: lock. Every device is open, the kernel is loaded and
    // the brand has its rename. From here the process holds file_read
    // and its descriptors, and runs as a uid that cannot reopen
    // /dev/vmm.
    let witness = OpenWitness {
        vmm_open: true,
        expected_devices: devices::witness_ids(&cli.pci_slot)
            .into_iter()
            .chain(display.iter().flat_map(desktop::DisplayPlan::witness_ids))
            .collect(),
        present_devices: attachment
            .registry
            .list()
            .into_iter()
            .map(|device| device.id)
            .collect(),
    };
    let privilege = apply_privilege_lock(&plan, &hardening, &witness, log)?;

    // Phase 9: run. The fleet, not the fixed set, because a CPU added
    // later has to join the same event channel and the same roster.
    let fleet = vmm_machine::spawn_vcpu_fleet(
        &machine,
        num_cpus,
        build.api_version,
        None,
        None,
        log,
    )
    .map_err(|e| {
        anyhow::anyhow!("failed to start the boot vCPU threads: {e}")
    })?;
    let cpu_hotplug = vmm_machine::start_cpu_hotplug(
        timer_pm.hotplug.as_ref(),
        VcpuSetup {
            max_cpus,
            boot_cpus: num_cpus,
            vmexit_on_hlt: cli.vmexit_on_hlt,
            invpcid: false,
            cpuid: cpuid.clone(),
        },
        &fleet,
        log,
    );
    let hotplug = HotplugEngines {
        pci: pci_hotplug,
        cpu: cpu_hotplug,
        mem: mem_hotplug,
    };
    let vcpu_metrics = fleet.metrics.clone();

    // One stop for the signal path and the CONTROL halt verb. It goes
    // through the lifecycle, so a paused VM still stops.
    let vm_control = snapshot::VmControl::new(
        vm,
        std::mem::take(&mut attached.resets),
        restoring,
    );
    vm_control.set_hotplug(hotplug.clone());
    if display.is_some() {
        vm_control.refuse_snapshots(desktop::NO_SNAPSHOT);
    }
    let stop: Arc<dyn GuestStop> = Arc::clone(&vm_control) as _;
    let lifecycle: Arc<dyn VmLifecycle> = vm_control;

    // firehyve has no control socket, so the inventory is served on the
    // vsock host socket. The registry is complete only after the attach
    // pass, and the CPU engine exists only after the fleet. Until this
    // point an empty slot refuses each request, so no peer gets a
    // partial answer.
    if install_control_sink(
        &control_slots,
        &attachment.registry,
        hotplug.clone(),
        num_cpus,
        max_cpus,
        mem_size,
        Runtime {
            stop: Arc::clone(&stop),
            lifecycle,
            started,
            metrics: vcpu_metrics,
            privilege,
            desktop: desktop_devices.finish(),
        },
    )
    .is_some()
    {
        info!(log, "vsock CONTROL enabled";
            "sockets" => control_slots.len());
    }

    vmm_machine::signal::install_sigterm_handler_with(stop, log);
    let outcome = vmm_machine::run_fleet_event_loop(
        &machine,
        fleet,
        &hotplug,
        None,
        &attachment.registry,
        log,
    );

    // The vsock control sink holds a handle. Without this call the
    // drain threads outlive the event loop.
    hotplug.shutdown();
    outcome.map(|outcome| restored_outcome(outcome, restoring, log))
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();

    if vmm_machine::entry::version_requested(&args) {
        return build_info().print(vmm_machine::entry::json_requested(&args));
    }
    vmm_machine::entry::register_probes("firehyve");

    let args = match argfile::expand(args, 0) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("firehyve: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cli =
        Cli::try_parse_named("firehyve", args).unwrap_or_else(|e| e.exit());
    let log = vmm_machine::entry::setup_logger("firehyve");

    let outcome = run(cli, &log);
    // The guest's last COM2 bytes carry fhrun's payload status, and a
    // writer thread holds them. An exit before the flush loses them.
    if !vmm_devices::uart::backend::flush_stdout(CONSOLE_FLUSH_TIMEOUT) {
        warn!(log, "console output was still draining at exit");
    }
    match outcome {
        Ok(outcome) => vmm_machine::entry::exit_code(outcome, &log),
        Err(e) => {
            error!(log, "fatal error"; "error" => format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{FromArgMatches, Parser};

    /// The zone brand reads the exit code: `boot.c` sets
    /// ZONE_ATTR_INITRESTART0 on every bhyve zone, so exit 0 restarts
    /// the guest and anything else halts the zone. The tests in
    /// `vmm_machine::entry` pin every value. This test checks the
    /// function this binary calls, not a copy of it.
    #[test]
    fn a_powered_off_guest_does_not_exit_zero() {
        use vmm_machine::RunOutcome;
        let log = quiet();
        assert_eq!(
            vmm_machine::entry::exit_code(RunOutcome::Reboot, &log),
            ExitCode::SUCCESS
        );
        for outcome in [
            RunOutcome::PowerOff,
            RunOutcome::Halt,
            RunOutcome::TripleFault(0),
            RunOutcome::GuestFault,
        ] {
            assert_ne!(
                vmm_machine::entry::exit_code(outcome, &log),
                ExitCode::SUCCESS,
                "{outcome:?} would restart the zone"
            );
        }
    }

    fn cli_from(args: &[&str]) -> Cli {
        let matches = Cli::command_named("firehyve")
            .try_get_matches_from(args)
            .expect("argv parses");
        Cli::from_arg_matches(&matches).expect("from_arg_matches")
    }

    /// A logger that keeps nothing. The tests that care what was
    /// logged live in `console`, which has a recording drain.
    fn quiet() -> slog::Logger {
        slog::Logger::root(slog::Discard, slog::o!())
    }

    /// The MADT slot count, the CPU register file and the hot-add engine
    /// must describe one machine. Each reads `VmOpts`. If the CPU
    /// ceiling reaches only some of them, the register file and the
    /// tables disagree.
    #[test]
    fn one_cpu_ceiling_feeds_the_registers_and_the_engine() {
        let cli = Cli::try_parse_from([
            "firehyve",
            "-c",
            "cpus=2,maxcpus=8",
            "--hotplug",
            "-m",
            "512M",
            "vm",
        ])
        .expect("a hotplug command line");
        let opts = vmm_machine::VmOpts::from_cli(&cli).expect("vm options");

        assert_eq!(opts.num_cpus, 2);
        assert_eq!(opts.max_cpus, 8);

        // The register file the guest reads.
        let hotplug = vmm_machine::pm::HotplugOpts::from_vm(&opts);
        assert_eq!(hotplug.max_cpus, opts.max_cpus);
        assert_eq!(hotplug.num_cpus, opts.num_cpus);
        assert!(hotplug.enabled);

        // The engine that brings a vCPU online.
        let setup = VcpuSetup {
            max_cpus: opts.max_cpus,
            boot_cpus: opts.num_cpus,
            vmexit_on_hlt: cli.vmexit_on_hlt,
            invpcid: false,
            cpuid: None,
        };
        assert_eq!(setup.max_cpus, hotplug.max_cpus);
        assert_eq!(setup.boot_cpus, hotplug.num_cpus);
    }

    /// A stop nothing reaches: the tests here never halt a VM.
    struct NoStop;

    impl GuestStop for NoStop {
        fn request_poweroff(
            &self,
        ) -> std::io::Result<vmm_machine::signal::ShutdownDelivery> {
            Ok(vmm_machine::signal::ShutdownDelivery::Suspended)
        }
        fn halt(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A VM the tests never pause.
    struct NoLifecycle;

    impl VmLifecycle for NoLifecycle {
        fn state(&self) -> &'static str {
            "running"
        }
        fn pause(&self) -> vmm_virtio::vsock::control::ControlReply {
            vmm_virtio::vsock::control::ControlReply::refused("test")
        }
        fn resume(&self) -> vmm_virtio::vsock::control::ControlReply {
            vmm_virtio::vsock::control::ControlReply::refused("test")
        }
        fn release(&self) -> vmm_virtio::vsock::control::ControlReply {
            vmm_virtio::vsock::control::ControlReply::refused("test")
        }
        fn snapshot(
            &self,
            _then: vmm_virtio::vsock::control::SnapshotThen,
            _files: vmm_virtio::vsock::control::SnapshotFiles,
        ) -> vmm_virtio::vsock::control::ControlReply {
            vmm_virtio::vsock::control::ControlReply::refused("test")
        }
        fn grow(
            &self,
            add: &mut dyn FnMut() -> vmm_virtio::vsock::control::ControlReply,
        ) -> vmm_virtio::vsock::control::ControlReply {
            add()
        }
    }

    fn runtime() -> Runtime {
        Runtime {
            stop: Arc::new(NoStop),
            lifecycle: Arc::new(NoLifecycle),
            started: Instant::now(),
            metrics: Vec::new(),
            privilege: PrivStatus {
                floor: vec!["file_read".into()],
                uid: 8123,
                gid: 8123,
            },
            desktop: None,
        }
    }

    #[test]
    fn a_machine_with_no_vsock_device_arms_no_control_sink() {
        let registry = Arc::new(DeviceRegistry::new());
        assert!(install_control_sink(
            &[],
            &registry,
            HotplugEngines::default(),
            2,
            2,
            1 << 30,
            runtime(),
        )
        .is_none());
    }

    #[test]
    fn every_vsock_slot_is_armed_with_the_machine_inventory() {
        // Two slots: with a second `-s ...,virtio-vsock`, both sockets
        // must answer.
        let registry = Arc::new(DeviceRegistry::new());
        registry
            .insert(vmm_machine::RegisteredDevice::new(
                "virtio-vsock@5",
                vmm_machine::parse_bdf("5"),
                None,
                None,
                None,
            ))
            .expect("insert");
        let slots = vec![ControlSlot::default(), ControlSlot::default()];

        let sink = install_control_sink(
            &slots,
            &registry,
            HotplugEngines::default(),
            2,
            2,
            1 << 30,
            runtime(),
        )
        .expect("armed");

        for slot in &slots {
            assert!(slot.sink().is_some(), "a slot was left empty");
        }
        // The sink reads the registry the attach pass filled, not a copy.
        assert_eq!(
            vmm_virtio::vsock::control::answer_line(
                sink.as_ref(),
                "device-list"
            ),
            "OK 1 virtio-vsock@5,0.5.0,present"
        );
        assert_eq!(
            vmm_virtio::vsock::control::answer_line(sink.as_ref(), "cpu-list"),
            "OK 2 0,present,boot 1,present,boot"
        );
    }

    #[test]
    fn kernel_is_required() {
        let cli = cli_from(&["firehyve", "guest"]);
        let err = validate_cli(&cli, &quiet()).expect_err("no --kernel");
        assert!(err.to_string().contains("--kernel"), "got: {err}");
    }

    #[test]
    fn rshyve_cpu_options_are_rejected() {
        for option in ["--invpcid", "--x2apic", "--vcpu-locality=mem"] {
            let cli =
                cli_from(&["firehyve", "--kernel", "linux", option, "guest"]);
            let err = validate_cli(&cli, &quiet()).expect_err("rshyve only");
            assert!(err
                .to_string()
                .contains(option.split('=').next().unwrap()));
        }
    }

    #[test]
    fn migration_flags_are_rejected() {
        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "--migrate-listen",
            "0.0.0.0:4567",
            "guest",
        ]);
        let err =
            validate_cli(&cli, &quiet()).expect_err("migration is rshyve only");
        assert!(err.to_string().contains("--migrate-listen"), "got: {err}");
    }

    #[test]
    fn control_socket_is_rejected() {
        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "--control-socket",
            "/tmp/ctl.sock",
            "guest",
        ]);
        let err = validate_cli(&cli, &quiet()).expect_err("no control socket");
        assert!(err.to_string().contains("--control-socket"), "got: {err}");
    }

    /// `boot.c` appends `-l bootrom,<rom>` to every bhyve zone, and
    /// nothing turns this off. A refusal means an unmodified brand can
    /// never start firehyve. The kernel boots directly, so the ROM is
    /// unused.
    ///
    /// Mutation this kills: a bail on a bootrom entry.
    #[test]
    fn the_bootrom_the_brand_always_appends_is_accepted() {
        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "-l",
            "bootrom,/usr/share/bhyve/BHYVE_UEFI.fd",
            "guest",
        ]);
        validate_cli(&cli, &quiet()).expect("the brand always sends this");
    }

    #[test]
    fn a_bootindex_token_is_rejected() {
        // attach_pci_devices takes bootindex-stripped specs, and a
        // direct-booted kernel has no firmware boot order to steer.
        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "-s",
            "4,virtio-blk,/tmp/d.img,bootindex=1",
            "guest",
        ]);
        let err = validate_cli(&cli, &quiet()).expect_err("no boot order");
        assert!(err.to_string().contains("bootindex"), "got: {err}");
    }

    /// The `com1` zonecfg attr is `/dev/zconsole` on every bhyve zone
    /// tritond-vmadm builds, so this entry must not be refused.
    ///
    /// Mutation this kills: refusing a com1 backend that is not stdio.
    #[test]
    fn the_console_backend_the_brand_emits_is_accepted() {
        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "-l",
            "com1,/dev/zconsole",
            "guest",
        ]);
        validate_cli(&cli, &quiet()).expect("the brand always sends this");
    }

    /// The argv `boot.c` builds for a bhyve zone must start firehyve.
    ///
    /// Every element here comes from a real zone:
    /// - `boot.c` always appends `-l bootrom,...`.
    /// - `com1` and `com2` come from zonecfg attrs that tritond-vmadm
    ///   always sets.
    /// - The kernel, initrd and command line arrive through
    ///   `bhyve_extra_opts`. The brand splits it on space and tab, so
    ///   the command line is base64.
    ///
    /// Mutation this kills: a refusal of any one of the three.
    #[test]
    fn the_argv_the_bhyve_brand_builds_is_accepted() {
        let cmdline = "root=/dev/ram0 init=/init console=ttyS0 panic=-1";
        // The literal is the value tritond-vmadm puts in the attr. A
        // literal keeps the base64 crate out of this binary's
        // dependency graph, which deny-firehyve.toml controls.
        let encoded =
            "cm9vdD0vZGV2L3JhbTAgaW5pdD0vaW5pdCBjb25zb2xlPXR0eVMwIHBhbmljPS0x";
        // The brand's split breaks the plain form.
        assert!(cmdline.split([' ', '\t']).count() > 1);
        assert_eq!(encoded.split([' ', '\t']).count(), 1);

        let cli = cli_from(&[
            "firehyve",
            "-c",
            "1",
            "-m",
            "2048",
            "-s",
            "0,hostbridge",
            "-s",
            "31,lpc",
            "-l",
            "bootrom,/usr/share/bhyve/BHYVE_UEFI.fd",
            "-l",
            "com1,/dev/zconsole",
            "-l",
            "com2,socket,/tmp/vm.ttyb",
            "-H",
            "-B",
            "1,manufacturer=Joyent",
            "--kernel",
            "/vmlinux",
            "--cmdline-base64",
            encoded,
            "3fe75ae1-8624-4764-80a3-2f4a332f3604",
        ]);

        validate_cli(&cli, &quiet()).expect("the brand's argv must boot");
        assert_eq!(cli.kernel_cmdline().unwrap().as_deref(), Some(cmdline));
    }

    /// The sandbox desktop words do not fit in the brand's one
    /// attribute, so they come from an `@` file the node writes.
    #[test]
    fn an_at_file_supplies_the_display_flag() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(
            dir.path(),
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("chmod");
        let path = dir.path().join("args");
        std::fs::write(
            &path,
            "-S --no-track-dirty --display 1280x800,rdp=unix:/rdp/rdp.sock,rdp-cert=/rdp/cert.pem,\
             rdp-key=/rdp/key.pem,rdp-user=sandbox,rdp-password-file=/rdp/password\n",
        )
        .expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod");
        let at = format!("@{}", path.display());
        let argv: Vec<OsString> =
            ["firehyve", "--kernel", "/rt/vmlinux", &at, "guest"]
                .iter()
                .map(OsString::from)
                .collect();
        // SAFETY: geteuid takes no argument and cannot fail.
        let me = unsafe { libc::geteuid() };
        let argv = argfile::expand(argv, me).expect("expands");
        assert_eq!(argv[3], "-S", "the words go where the @ word stood");
        assert_eq!(argv.last().unwrap(), "guest");
        let cli = Cli::try_parse_named("firehyve", argv).expect("parses");
        assert!(
            cli.display.as_deref().is_some_and(
                |d| d.starts_with("1280x800,rdp=unix:/rdp/rdp.sock,")
            )
        );
        assert_eq!(cli.vm_name, "guest");
    }

    /// The relaxations are scoped to what the brand forces. An option
    /// that would change guest behaviour is still refused.
    ///
    /// Mutation this kills: accepting more than the two options the
    /// brand forces on every zone.
    #[test]
    fn the_refusals_that_protect_guest_behaviour_are_kept() {
        let base = ["firehyve", "--kernel", "/tmp/vmlinux"];
        let cases: [(&str, &[&str]); 4] = [
            ("--vtpm", &["--vtpm"]),
            ("--hyperv", &["--hyperv"]),
            ("--mdata-", &["--mdata-ssh-keys", "ssh-rsa AAAA"]),
            ("--control-socket", &["--control-socket", "/tmp/c.sock"]),
        ];
        for (want, extra) in cases {
            let mut argv = base.to_vec();
            argv.extend_from_slice(extra);
            argv.push("guest");
            let cli = cli_from(&argv);
            let err = validate_cli(&cli, &quiet())
                .expect_err("must stay refused")
                .to_string();
            assert!(err.contains(want), "for {want} got: {err}");
        }
    }

    /// The drop has no off switch, and ends at the fixed numeric id.
    #[test]
    fn the_drop_is_mandatory_and_ends_at_8123() {
        let cli = cli_from(&["firehyve", "--kernel", "/tmp/vmlinux", "guest"]);
        let hardening = hardening_from_cli(&cli).expect("ok");
        assert_eq!(hardening.run_as, SANDBOX_RUN_AS);

        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "--priv-drop=false",
            "guest",
        ]);
        let err = hardening_from_cli(&cli).expect_err("no off switch");
        assert!(err.to_string().contains("--priv-drop=false"), "{err}");

        // The bare flag says what happens anyway.
        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "--priv-drop",
            "guest",
        ]);
        hardening_from_cli(&cli).expect("on is the only setting");
    }

    #[test]
    fn an_explicit_identity_replaces_the_default() {
        let cli = cli_from(&[
            "firehyve",
            "--kernel",
            "/tmp/vmlinux",
            "--run-as-uid",
            "5000",
            "--run-as-gid",
            "5001",
            "guest",
        ]);
        let hardening = hardening_from_cli(&cli).expect("ok");
        assert_eq!(
            hardening.run_as,
            RunAs {
                uid: 5000,
                gid: 5001
            }
        );
    }

    /// The peer policy names the identity every listener is chowned to
    /// and the uid the accept loop admits: the one the process ends at.
    #[test]
    fn the_peer_policy_carries_the_run_as_identity() {
        let hardening = Hardening {
            run_as: RunAs {
                uid: 5000,
                gid: 5001,
            },
        };
        let policy = PeerPolicy::for_process(Some(ListenerOwner {
            uid: hardening.run_as.uid,
            gid: hardening.run_as.gid,
        }))
        .expect("policy");
        assert_eq!(policy.uid, 5000);
        assert_eq!(
            policy.owner,
            Some(ListenerOwner {
                uid: 5000,
                gid: 5001
            })
        );
    }

    /// virtio-fs opens host files for the life of the VM, which the
    /// lock forbids. Refused up front, not left to fail under the
    /// guest, and the spec is read the way the attach pass reads it,
    /// so a space after the comma does not slip past.
    #[test]
    fn virtio_fs_is_refused_under_the_drop() {
        for spec in [
            "5,virtio-fs,tag=share,path=/export",
            "5, virtio-fs,tag=share,path=/export",
            " 5 ,virtio-fs ,tag=share,path=/export",
        ] {
            let cli = cli_from(&[
                "firehyve",
                "--kernel",
                "/tmp/vmlinux",
                "-s",
                spec,
                "guest",
            ]);
            let err = hardening_from_cli(&cli)
                .expect_err("virtio-fs cannot run locked");
            assert!(err.to_string().contains("virtio-fs"), "{spec}: {err}");
        }
    }

    #[test]
    fn a_plain_direct_boot_command_line_validates() {
        let cli = cli_from(&[
            "firehyve",
            "-c",
            "2",
            "-m",
            "512M",
            "-s",
            "4,virtio-blk,/tmp/d.img",
            "-l",
            "com1,stdio",
            "--kernel",
            "/tmp/vmlinux",
            "guest",
        ]);
        validate_cli(&cli, &quiet()).expect("accepted");
    }
}
