// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The `-s` PCI device catalog: every driver argv or a hot-add can
//! name, and the checks that run over the whole set.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use slog::{info, warn, Logger};

use vmm_config::Cli;
use vmm_core::machine::Machine;
use vmm_devices::chipset::i440fx::I440FxChipset;
use vmm_devices::InputBroker;
use vmm_machine::{devspec, CreatedPciDevice, DeviceRegistry};
use vmm_virtio::attach::{self, VirtioAttachCtx};
use vmm_virtio::viona::MAX_QUEUE_PAIRS;

use crate::{bootorder, msix};

mod display;

use display::{parse_display_config, start_rdp, DisplayConfig, GPU_VNC_SOCKET};

/// The registry, the AHCI-CD flag, and the plumbing a device needs to
/// be built. The context outlives startup so hotplug can build one
/// after the VM is running.
pub type PciDeviceInventory = (
    Arc<DeviceRegistry>,
    bool,
    Arc<vmm_machine::pci::OwnedPciCtx>,
);

/// Parse all `-s` PCI slot specifications and create the devices.
/// Returns the run-time registry, which owns every handle. The run,
/// control and teardown paths read it. The AHCI flag lets the control
/// path reject migration without parsing the specifications again.
pub fn init_pci_devices(
    machine: &Machine,
    chipset: &Arc<I440FxChipset>,
    cli: &Cli,
    num_vcpus: u32,
    input: &Arc<InputBroker>,
    log: &Logger,
) -> anyhow::Result<PciDeviceInventory> {
    let is_migrate = cli.migrate_listen.is_some();

    let specs = driver_specs(is_migrate, &cli.pci_slot)?;
    let has_ahci_cd = specs_have_ahci_cd(&specs);

    let owned = Arc::new(vmm_machine::pci::OwnedPciCtx::new(
        machine, chipset, input, log,
    ));
    let ctx = vmm_machine::PciDeviceCtx::borrow_from(&owned);
    let vm_name = &cli.vm_name;
    let nvme_name = cli.nvme_identity_name();
    let attached =
        vmm_machine::attach_pci_devices(&ctx, &specs, &mut |spec, ctx| {
            parse_and_create_pci_device(
                spec, num_vcpus, is_migrate, vm_name, nvme_name, ctx,
            )
        })?;

    Ok((attached.registry, has_ahci_cd, owned))
}

/// The catalog closure, bound to this VM and handed to the hotplug
/// engine.
///
/// SECURITY: this is the same closure argv drives, so a control request
/// can name no driver and no path that a command line could not. It
/// does open a host file that a socket peer chose, which is authority
/// equal to argv. The peer gate in `vmm_core::unixsock::accept` is what
/// grants it: the peer must share this process's uid and be in this
/// zone or the global zone.
pub fn hotplug_factory(
    cli: &Cli,
    num_vcpus: u32,
) -> vmm_machine::HotplugFactory {
    let vm_name = cli.vm_name.clone();
    let nvme_name = cli.nvme_identity_name().to_owned();
    Box::new(move |spec, ctx| {
        // Never a migration destination: a hot-add happens on a running
        // VM, and the guest programs the new rings itself.
        parse_and_create_pci_device(
            spec, num_vcpus, false, &vm_name, &nvme_name, ctx,
        )
    })
}

/// The specs as the drivers see them, refused if this VM cannot take
/// them. The checks read the stripped specs, so a `bootindex=` in any
/// position cannot hide an option from them.
fn driver_specs(
    is_migrate_dest: bool,
    raw: &[String],
) -> anyhow::Result<Vec<String>> {
    let specs = raw
        .iter()
        .map(|spec| bootorder::strip_bootindex(spec).map(|(s, _)| s))
        .collect::<anyhow::Result<Vec<_>>>()?;
    reject_unmigratable_destination(is_migrate_dest, &specs)?;
    Ok(specs)
}

fn pci_spec_driver(spec: &str) -> Option<&str> {
    Some(devspec::parts(spec).driver).filter(|driver| !driver.is_empty())
}

/// True when any bootindex-stripped spec names the ahci-cd driver.
///
/// Read from the spec text alone. The attach seam is device-agnostic and
/// reports no driver names, so the flag cannot come from the handles it
/// returns.
fn specs_have_ahci_cd(specs: &[String]) -> bool {
    specs
        .iter()
        .any(|spec| pci_spec_driver(spec) == Some("ahci-cd"))
}

/// `specs` must be bootindex-stripped.
fn reject_unmigratable_destination(
    is_migrate_dest: bool,
    specs: &[String],
) -> anyhow::Result<()> {
    if is_migrate_dest {
        if let Some(driver) = specs.iter().find_map(|spec| {
            let driver = pci_spec_driver(spec)?;
            (driver == "ahci-cd").then_some(driver)
        }) {
            anyhow::bail!(
                "{driver} is not supported on a migration destination"
            );
        }
        // Without the source's shape the placeholder would show the
        // guest another disk.
        if let Some(spec) = specs
            .iter()
            .find(|spec| is_mantablock_nvme(spec) && !has_ring_shape(spec))
        {
            anyhow::bail!(
                "a MantaBlock disk on a migration destination needs \
                 ring-shape=; take the -s list from the source's \
                 migrate-config ({spec})"
            );
        }
    }
    Ok(())
}

pub(crate) fn is_mantablock_nvme(spec: &str) -> bool {
    let parts = devspec::parts(spec);
    parts.driver == "nvme" && parts.config.starts_with("mantablock=")
}

fn has_ring_shape(spec: &str) -> bool {
    devspec::parts(spec)
        .config
        .split(',')
        .any(|opt| opt.starts_with("ring-shape="))
}

/// The shape a ring disk must have, if its spec names one. A
/// destination must have one: `driver_specs` refuses that first, with a
/// clearer error.
fn ring_shape(
    opts: &devspec::MantaBlockOpts,
    is_migrate_dest: bool,
) -> anyhow::Result<Option<vmm_mantablock::RingShape>> {
    let shape = opts
        .ring_shape
        .as_deref()
        .map(str::parse::<vmm_mantablock::RingShape>)
        .transpose()
        .map_err(|e| anyhow::anyhow!("nvme: {e}"))?;
    anyhow::ensure!(
        shape.is_some() || !is_migrate_dest,
        "nvme: volume {} on a migration destination needs ring-shape=",
        opts.volume
    );
    // Only a destination may build a disk it does not attach.
    anyhow::ensure!(
        shape.is_none() || is_migrate_dest,
        "nvme: ring-shape= is for a migration destination \
         (--migrate-listen) only (volume {})",
        opts.volume
    );
    Ok(shape)
}

fn reject_ahci_hd<T>() -> anyhow::Result<T> {
    anyhow::bail!(
        "AHCI device type 'ahci-hd' is not implemented; use virtio-blk or nvme"
    );
}

/// Parse a `-s` PCI slot specification and create the device.
///
/// Format: `[bus:]dev[:func],driver[,config...]`
/// Examples:
///   `4,virtio-blk,/dev/zvol/rdsk/zones/uuid/disk0`
///   `0:5:0,virtio-blk,/path/to/disk.raw`
///
/// Every attach here uses the fallible variant. A panic in
/// `attach_device` would poison the bus lock and stop the whole VM, and
/// this function runs on a control thread as well as at startup.
fn parse_and_create_pci_device(
    spec: &str,
    num_vcpus: u32,
    is_migrate_dest: bool,
    vm_name: &str,
    nvme_name: &str,
    ctx: &vmm_machine::PciDeviceCtx<'_>,
) -> anyhow::Result<CreatedPciDevice> {
    let chipset = ctx.chipset;
    let bus_pio = ctx.bus_pio;
    let bus_mmio = ctx.bus_mmio;
    let physmap = ctx.physmap;
    let vmm_hdl = ctx.vmm_hdl;
    let segids = ctx.segids;
    let input = ctx.input;
    let log = ctx.log;

    let virtio_ctx = VirtioAttachCtx {
        physmap,
        bus_pio,
        bus_mmio,
        hdl: vmm_hdl,
    };

    let (bdf, driver, config) = devspec::split(spec)?;

    match driver {
        "virtio-blk" | "virtio-blk-pci" => {
            anyhow::ensure!(
                !config.is_empty(),
                "virtio-blk requires a disk path"
            );
            let (path, blk_opts) = devspec::parse_blk_config(config);
            let lintr = chipset.route_lintr(&bdf);
            let pci_dev = attach::virtio_blk(
                std::path::Path::new(path),
                &blk_opts,
                num_vcpus,
                lintr,
                is_migrate_dest,
                &virtio_ctx,
                log,
            )?;
            chipset.try_attach_device(bdf, pci_dev.clone())?;
            info!(log, "virtio-blk attached";
                "bdf" => %bdf,
                "path" => config,
                "msix_vectors" => msix::vector_count(pci_dev.as_ref()),
            );
            Ok(vmm_machine::created(pci_dev))
        }
        "virtio-net-viona" => {
            let devspec::VionaSpec {
                vnic: vnic_name,
                promiscphys,
                qpair,
            } = devspec::parse_viona_config(config)?;
            // A queue pair per vCPU keeps each pair's interrupts and
            // its sender on one CPU.
            let pairs = qpair.unwrap_or_else(|| {
                u16::try_from(num_vcpus)
                    .unwrap_or(u16::MAX)
                    .min(MAX_QUEUE_PAIRS)
            });

            // On a migrate destination the rings are not programmed yet, so
            // the poll thread waits for start_poll_deferred() after restore.
            let lintr = chipset.route_lintr(&bdf);
            let pci_dev = attach::virtio_viona(
                vnic_name,
                promiscphys,
                pairs,
                lintr,
                is_migrate_dest,
                &virtio_ctx,
                log,
            )?;
            chipset.try_attach_device(bdf, pci_dev.clone())?;
            info!(log, "virtio-net-viona attached";
                "bdf" => %bdf,
                "vnic" => vnic_name,
                "promiscphys" => promiscphys,
                "queues" => pci_dev.device().queue_count(),
                "msix_vectors" => msix::vector_count(pci_dev.as_ref()),
            );
            Ok(vmm_machine::created(pci_dev))
        }
        "nvme" => match devspec::parse_nvme_config(config)? {
            devspec::NvmeSpec::File(path, blk_opts, ident) => {
                let disk_log = log.new(slog::o!(
                    "component" => "nvme",
                    "path" => path.to_string(),
                ));
                // A destination opens the disk only after the commit:
                // an open zvol refuses the last zfs increment as busy.
                let disk = vmm_devices::blkdev::BackingDisk::new(
                    std::path::Path::new(path),
                    blk_opts,
                    is_migrate_dest,
                    &disk_log,
                )
                .with_context(|| format!("failed to open disk: {path}"))?;
                let nvme = vmm_storage::nvme::NvmeController::with_disk(
                    disk,
                    nvme_identity(nvme_name, bdf, None, &ident),
                    Arc::clone(physmap),
                    Arc::clone(vmm_hdl),
                    Arc::clone(bus_mmio),
                    disk_log,
                )
                .with_context(|| {
                    format!("failed to create nvme for: {path}")
                })?;

                chipset.try_attach_device(bdf, nvme.clone())?;
                info!(log, "nvme attached";
                    "bdf" => %bdf,
                    "path" => path,
                );
                Ok(vmm_machine::created(nvme))
            }
            devspec::NvmeSpec::MantaBlock(opts) => {
                let shape = ring_shape(&opts, is_migrate_dest)?;
                let identity = nvme_identity(
                    nvme_name,
                    bdf,
                    Some(opts.volume.as_bytes()),
                    &opts.ident,
                );
                let nvme = mantablock_nvme(&opts, shape, identity, ctx)?;
                chipset.try_attach_device(bdf, nvme.clone())?;
                info!(log, "nvme attached";
                    "bdf" => %bdf,
                    "volume" => %opts.volume,
                    "socket" => %opts.socket.display(),
                );
                Ok(vmm_machine::created(nvme))
            }
        },
        "virtio-console" => {
            let path = devspec::parse_console_config(config)?;
            let lintr = chipset.route_lintr(&bdf);
            let pci_dev = attach::virtio_console(
                std::path::Path::new(path),
                lintr,
                &virtio_ctx,
                log,
            )?;
            chipset.try_attach_device(bdf, pci_dev.clone())?;
            info!(log, "virtio-console attached";
                "bdf" => %bdf,
                "socket" => path,
                "msix_vectors" => msix::vector_count(pci_dev.as_ref()),
            );
            Ok(vmm_machine::created(pci_dev))
        }
        "virtio-fs" => {
            use vmm_virtio::fs::clamp_queue_size;
            let opts = devspec::parse_fs_config(config)?;
            let queue_size = clamp_queue_size(opts.queue_size);
            let lintr = chipset.route_lintr(&bdf);
            let pci_dev =
                attach::virtio_fs(&opts, queue_size, lintr, &virtio_ctx, log)?;
            chipset.try_attach_device(bdf, pci_dev.clone())?;
            info!(log, "virtio-fs attached";
                "bdf" => %bdf,
                "tag" => &opts.tag,
                "path" => %opts.path.display(),
                "msix_vectors" => msix::vector_count(pci_dev.as_ref()),
            );
            Ok(vmm_machine::created(pci_dev))
        }
        "virtio-rnd" => {
            let lintr = chipset.route_lintr(&bdf);
            let pci_dev = attach::virtio_rng(lintr, &virtio_ctx);
            chipset.try_attach_device(bdf, pci_dev.clone())?;
            info!(log, "virtio-rnd attached";
                "bdf" => %bdf,
                "msix_vectors" => msix::vector_count(pci_dev.as_ref()),
            );
            Ok(vmm_machine::created(pci_dev))
        }
        "virtio-snd" => {
            anyhow::ensure!(
                config.is_empty(),
                "virtio-snd takes no options, got {config:?}"
            );
            let lintr = chipset.route_lintr(&bdf);
            let pci_dev = attach::virtio_snd(
                Arc::clone(ctx.audio),
                lintr,
                &virtio_ctx,
                log,
            )?;
            chipset.try_attach_device(bdf, pci_dev.clone())?;
            info!(log, "virtio-snd attached";
                "bdf" => %bdf,
                "msix_vectors" => msix::vector_count(pci_dev.as_ref()),
            );
            Ok(vmm_machine::created(pci_dev))
        }
        "fbuf" => {
            let segid = segids.alloc().ok_or_else(|| {
                anyhow::anyhow!(
                    "no free memory segment for fbuf (kernel limit is {} per VM)",
                    vmm_core::mem::VM_MAX_MEMSEGS
                )
            })?;

            let DisplayConfig {
                vnc_path,
                vnc_password,
                width,
                height,
                rdp: _,
            } = parse_display_config("fbuf", "vnc.sock", config, vm_name, log)?;

            let fbuf = vmm_hid::fbuf::Framebuffer::new(
                width,
                height,
                &vnc_path,
                vnc_password,
                Arc::clone(bus_mmio),
                Arc::clone(vmm_hdl),
                segid,
                Arc::clone(input),
                log.new(slog::o!("component" => "fbuf")),
            )?;
            chipset.try_attach_device(bdf, fbuf.clone())?;
            info!(log, "fbuf attached";
                "bdf" => %bdf,
                "vnc" => vnc_path.display().to_string(),
                "resolution" => format!("{}x{}", width, height),
            );
            Ok(vmm_machine::created(fbuf))
        }
        "virtio-gpu" => {
            let DisplayConfig {
                vnc_path,
                vnc_password,
                width,
                height,
                rdp,
            } = parse_display_config(
                "virtio-gpu",
                GPU_VNC_SOCKET,
                config,
                vm_name,
                log,
            )?;
            let lintr = chipset.route_lintr(&bdf);
            let pci_dev = attach::virtio_gpu(
                u32::from(width),
                u32::from(height),
                lintr,
                &virtio_ctx,
                log,
            )?;
            // VNC and RDP each take the display's damage through a view
            // of their own; from the device itself, one would take what
            // the other never sees.
            let shared = vmm_devices::display::SharedDisplay::new(
                pci_dev.device().display_handle(),
            );
            let server = vmm_hid::vnc::VncServer::start(
                "gpu-vnc",
                shared.view(),
                &vnc_path,
                vnc_password,
                Arc::clone(input),
                log.new(slog::o!("component" => "virtio-gpu-vnc")),
            )?;
            let rdp_addr = rdp.as_ref().map(|r| r.addr.to_string());
            let rdp_stop = match start_rdp(rdp, shared.view(), ctx, log) {
                Ok(stop) => stop,
                Err(e) => {
                    server.shutdown();
                    return Err(e);
                }
            };
            let stop_servers = move || {
                server.shutdown();
                if let Some(stop) = rdp_stop {
                    stop();
                }
            };
            // A device that is not attached never halts, so its servers
            // stop here.
            if let Err(e) = chipset.try_attach_device(bdf, pci_dev.clone()) {
                stop_servers();
                return Err(e.into());
            }
            pci_dev.device().on_halt(Box::new(stop_servers));
            info!(log, "virtio-gpu attached";
                "bdf" => %bdf,
                "vnc" => vnc_path.display().to_string(),
                "rdp" => rdp_addr.unwrap_or_else(|| "off".to_string()),
                "resolution" => format!("{}x{}", width, height),
                "msix_vectors" => msix::vector_count(pci_dev.as_ref()),
            );
            Ok(vmm_machine::created(pci_dev))
        }
        "xhci" => {
            // The config names the USB device. "tablet" is the only one.
            let lintr = chipset.route_lintr(&bdf);
            let intr_pin = lintr.map(|(_, pin)| pin);
            let xhci = vmm_hid::xhci::XhciController::new_with_logger(
                Arc::clone(physmap),
                Arc::clone(bus_mmio),
                intr_pin,
                log.new(slog::o!("component" => "xhci")),
            );
            chipset.try_attach_device(bdf, xhci.clone())?;
            input.set_pointer(xhci.clone());
            info!(log, "xhci tablet attached"; "bdf" => %bdf);
            Ok(vmm_machine::created(xhci))
        }
        "passthru" => {
            if config.is_empty() {
                anyhow::bail!(
                    "passthru requires a device path (e.g., /dev/ppt0)"
                );
            }
            // The first config field is the /dev/pptN path.
            let path = config.split(',').next().unwrap_or(config);
            let dev = vmm_passthru::PciPassthru::new(
                path,
                Arc::clone(vmm_hdl),
                Arc::clone(bus_pio),
                log.clone(),
            )
            .with_context(|| {
                format!("failed to init passthru device: {}", path)
            })?;
            chipset.try_attach_device(bdf, dev.clone())?;
            info!(log, "passthru attached";
                "bdf" => %bdf,
                "path" => path,
            );
            Ok((Some(dev as Arc<dyn vmm_devices::pci::PciDevice>), None))
        }
        "ahci-cd" => {
            let path = devspec::parse_ahci_cd_path(config)?;
            let media = vmm_storage::ahci::media::IsoMedia::open(
                std::path::Path::new(path),
            )
            .with_context(|| format!("failed to open ISO: {}", path))?;
            let lintr = chipset.route_lintr(&bdf);
            let ahci = vmm_storage::ahci::AhciCtrl::new(
                media,
                Arc::clone(physmap),
                Arc::clone(bus_mmio),
                lintr.map(|(_, pin)| pin),
                log.new(slog::o!("component" => "ahci-cd")),
            );
            chipset.try_attach_device(bdf, ahci.clone())?;
            info!(log, "ahci-cd attached"; "bdf" => %bdf, "path" => path);
            Ok(vmm_machine::created(ahci))
        }
        // A separate arm stops an unsupported disk from becoming a
        // read-only ATAPI device with different guest-visible semantics.
        "ahci-hd" => reject_ahci_hd(),
        "hostbridge" => {
            // The chipset creates this device.
            Ok((None, None))
        }
        "lpc" => {
            // The chipset creates this device.
            Ok((None, None))
        }
        other => {
            warn!(log, "unknown PCI driver, skipping";
                "driver" => other,
                "bdf" => %bdf,
            );
            Ok((None, None))
        }
    }
}

/// What the NVMe controller at `bdf` is built to report, derived from
/// `name`, with the spec's `ser=` and `eui64=` in place of the defaults.
///
/// `name` is [`Cli::nvme_identity_name`]: the VM's UUID, or without
/// one the VM name. It is part of the NGUID and SUBNQN. A disk on a
/// `volume` takes its NGUID from that instead: another volume attached
/// at the same address must not pass for the first. A migration
/// destination reports what its source did instead, until the guest's
/// next cold boot.
fn nvme_identity(
    name: &str,
    bdf: vmm_devices::pci::Bdf,
    volume: Option<&[u8; 16]>,
    ident: &devspec::NvmeIdentOpts,
) -> vmm_storage::nvme::NvmeIdentity {
    let mut identity = vmm_storage::nvme::NvmeIdentity::for_vm(name, bdf);
    if let Some(volume) = volume {
        identity = identity.with_volume(volume);
    }
    if let Some(serial) = &ident.serial {
        identity = identity.with_serial(serial);
    }
    if let Some(eui64) = ident.eui64 {
        identity = identity.with_eui64(eui64);
    }
    identity
}

/// An NVMe controller on a MantaBlock volume.
///
/// With a `shape`, which only a migration destination has, nothing
/// attaches here: the source holds the volume until its commit, and the
/// orchestrator moves the volume after it. The disk attaches before the
/// guest runs. Any other VM attaches now.
fn mantablock_nvme(
    opts: &devspec::MantaBlockOpts,
    shape: Option<vmm_mantablock::RingShape>,
    identity: vmm_storage::nvme::NvmeIdentity,
    ctx: &vmm_machine::PciDeviceCtx<'_>,
) -> anyhow::Result<Arc<vmm_storage::nvme::NvmeController>> {
    let log = ctx.log.new(slog::o!(
        "component" => "nvme",
        "volume" => opts.volume.to_string(),
    ));
    let mut cfg = vmm_mantablock::Config::new(
        opts.socket.clone(),
        opts.volume,
        log.clone(),
    );
    cfg.allow_volatile = opts.allow_volatile;
    if let Some(us) = opts.spin_us {
        cfg.spin = Duration::from_micros(u64::from(us));
    }
    let (backend, config) = match shape {
        Some(shape) => {
            info!(log, "nvme: the volume attaches after the migration \
                commits"; "shape" => %shape);
            (
                vmm_mantablock::deferred_factory(cfg, shape),
                shape.nvme_config(),
            )
        }
        None => {
            let conn = vmm_mantablock::connect(cfg).with_context(|| {
                format!(
                    "nvme: cannot attach volume {} at {}",
                    opts.volume,
                    opts.socket.display()
                )
            })?;
            if !conn.durable() {
                warn!(
                    log,
                    "nvme: the engine's writes are not durable, so the \
                    guest sees a volatile write cache"
                );
            }
            let config = conn.nvme_config();
            (conn.into_handover_factory(), config)
        }
    };
    vmm_storage::nvme::NvmeController::with_backend(
        backend,
        config,
        false,
        identity,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.vmm_hdl),
        Arc::clone(ctx.bus_mmio),
        log,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A volume names its disk, `eui64=` still replaces that name, and a
    /// disk with no volume keeps the name of its address.
    #[test]
    fn a_volume_names_its_disk_unless_eui64_does() {
        let bdf = vmm_machine::parse_bdf("4").expect("a slot");
        let by_address = vmm_storage::nvme::NvmeIdentity::for_vm("vm", bdf);
        let volume = [7; 16];
        let none = devspec::NvmeIdentOpts::default();
        assert_eq!(nvme_identity("vm", bdf, None, &none), by_address);
        assert_eq!(
            nvme_identity("vm", bdf, Some(&volume), &none),
            by_address.with_volume(&volume)
        );
        let given = devspec::NvmeIdentOpts {
            eui64: Some(17),
            ..Default::default()
        };
        assert_eq!(
            nvme_identity("vm", bdf, Some(&volume), &given),
            by_address.with_eui64(17)
        );
    }

    #[test]
    fn ahci_hd_is_rejected() {
        let error = reject_ahci_hd::<()>().unwrap_err();
        let message = error.to_string();

        assert!(message.contains("not implemented"), "{message}");
        // The refusal has to name what to use instead, or an operator
        // is left with a driver name and no next step.
        assert!(message.contains("virtio-blk"), "{message}");
    }

    #[test]
    fn specs_have_ahci_cd_reads_the_driver_field() {
        let specs = vec![
            "4,virtio-blk,/dev/rdsk/test".to_string(),
            "5,ahci-cd,/x.iso".to_string(),
        ];

        assert!(specs_have_ahci_cd(&specs));
        assert!(!specs_have_ahci_cd(&specs[..1]));
        // A path that merely mentions the driver name is not a match.
        assert!(!specs_have_ahci_cd(&["4,nvme,/ahci-cd".to_string()]));
    }

    #[test]
    fn reject_unmigratable_destination_rejects_ahci_cd() {
        let specs = vec!["5,ahci-cd,/x.iso".to_string()];

        let error = reject_unmigratable_destination(true, &specs).unwrap_err();
        assert!(error.to_string().contains("ahci-cd"));
    }

    #[test]
    fn a_triton_vm_is_accepted_on_a_migration_destination() {
        // The -s list the bhyve brand gives every VM, plus a ring disk.
        let raw: Vec<String> = [
            "0,hostbridge,model=i440fx",
            "3:0,virtio-net-viona,net0",
            "4:0,virtio-rnd",
            "7,nvme,mantablock=/mb/v.sock,volume=x,\
             ring-shape=1:256:4096:1:8:16:8:2:d,bootindex=1",
            "30:0,fbuf,vga=off,unix=/tmp/vm.vnc,password=cGFzcw==",
            "30:1,xhci,tablet",
            "31,lpc",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let specs = driver_specs(true, &raw).expect("a destination");
        assert_eq!(specs.len(), raw.len());
    }

    #[test]
    fn a_mantablock_destination_needs_the_source_shape() {
        // bootindex= in either position must not hide the ring option.
        for ring in [
            "5,nvme,mantablock=/s,volume=x,bootindex=1",
            "5,nvme,bootindex=1,mantablock=/s,volume=x",
        ] {
            let raw = vec!["4,nvme,/disk".to_string(), ring.to_string()];
            let error = driver_specs(true, &raw).unwrap_err();
            assert!(
                error.to_string().contains("ring-shape="),
                "{ring}: {error}"
            );
            assert!(driver_specs(false, &raw).is_ok());
        }
        let shaped = vec![
            "5,nvme,mantablock=/s,volume=x,ring-shape=1:256:4096:1:8:16:8:2:d"
                .to_string(),
        ];
        assert!(driver_specs(true, &shaped).is_ok());
    }

    fn opts(shape: Option<&str>) -> devspec::MantaBlockOpts {
        devspec::MantaBlockOpts {
            socket: "/s".into(),
            volume: "6f1c2a8e-0000-4000-8000-000000000007"
                .parse()
                .expect("a UUID"),
            allow_volatile: false,
            spin_us: None,
            ring_shape: shape.map(str::to_string),
            ident: devspec::NvmeIdentOpts::default(),
        }
    }

    #[test]
    fn a_ring_shape_is_parsed_strictly_and_required_on_a_destination() {
        let none = opts(None);
        let error = ring_shape(&none, true).expect_err("a destination");
        assert!(error.to_string().contains(&none.volume.to_string()));
        assert_eq!(ring_shape(&none, false).expect("not a destination"), None);

        let good = opts(Some("1:256:4096:1:8:16:8:2:d"));
        let shape = ring_shape(&good, true).expect("a shape").expect("some");
        // Elsewhere it would build a disk that never attaches.
        assert!(ring_shape(&good, false).is_err());
        assert_eq!(shape.to_string(), "1:256:4096:1:8:16:8:2:d");
        assert!(ring_shape(&opts(Some("1:256")), true).is_err());
    }

    /// virtio-gpu and virtio-snd carry their state with their
    /// transports, so a destination may hold them.
    #[test]
    fn a_destination_may_hold_virtio_gpu_and_virtio_snd() {
        let specs = vec![
            "7,virtio-gpu,unix=/tmp/gpu.vnc".to_string(),
            "8,virtio-snd".to_string(),
        ];
        assert!(reject_unmigratable_destination(true, &specs).is_ok());
    }

    #[test]
    fn reject_unmigratable_destination_allows_normal_specs() {
        let specs = vec![
            "4,virtio-blk,/dev/rdsk/test".to_string(),
            "5,nvme,/tmp/fbuf".to_string(),
        ];

        assert!(reject_unmigratable_destination(true, &specs).is_ok());
    }
}
