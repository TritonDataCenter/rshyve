// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Shared virtio device construction for the binaries' device catalogs.
//!
//! Both binaries build the same virtio devices. Only the set of
//! accepted driver names differs. The construction is here so the
//! interrupt back-wire, which needs the transport, has one
//! implementation.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;

use vmm_core::hdl::VmmHdl;
use vmm_core::mem::PhysMap;
use vmm_core::mmio::MmioBus;
use vmm_core::pio::PioBus;

use vmm_devices::audio::AudioBroker;
use vmm_devices::pci::msix::{HdlMsiSink, MsiSink, MsixTable};
use vmm_devices::pci::LintrCfg;

use super::bits;
use super::block::{BlockId, VirtioBlock, VirtioBlockOpts};
use super::console::{
    VirtioConsole, CONSOLE_MSIX_VECTORS, CONSOLE_NUM_QUEUES, CONSOLE_QUEUE_SIZE,
};
use super::fs::{
    VirtioFs, VirtioFsOpts, FS_CONFIG_SIZE, FS_MSIX_VECTORS, FS_NUM_QUEUES,
};
use super::gpu::VirtioGpu;
use super::input::{InputKind, VirtioInput};
use super::pci::VirtioPciDevice;
use super::rng::VirtioRng;
use super::sound::VirtioSound;
use super::tap::{
    VirtioNetTap, NET_MSIX_VECTORS, NET_NUM_QUEUES, NET_QUEUE_SIZE,
};
use super::viona;
use super::viona::VirtioViona;

/// Machine-owned handles every virtio device needs. The field types
/// match `PciDeviceCtx`, so a catalog builds one from plain borrows.
pub struct VirtioAttachCtx<'a> {
    pub physmap: &'a Arc<PhysMap>,
    pub bus_pio: &'a Arc<PioBus>,
    pub bus_mmio: &'a Arc<MmioBus>,
    pub hdl: &'a Arc<VmmHdl>,
}

impl VirtioAttachCtx<'_> {
    /// The MSI-X delivery path for a device built from this context.
    ///
    /// The raw handle stays in the context because viona needs the VM
    /// file descriptor. All other devices use only this sink.
    pub fn msi_sink(&self) -> Arc<dyn MsiSink> {
        HdlMsiSink::new(Arc::clone(self.hdl))
    }
}

/// Build a virtio-blk device and its PCI transport.
///
/// The caller routes the INTx pin before this call and attaches the
/// returned device to the chipset after it, so this function names no
/// chipset type.
///
/// `defer_open` is for a migration destination: the disk is opened only
/// when the device attaches its backing store, after the commit.
pub fn virtio_blk(
    path: &Path,
    opts: &VirtioBlockOpts,
    num_vcpus: u32,
    lintr: Option<LintrCfg>,
    defer_open: bool,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioBlock>>> {
    let log = log.new(slog::o!("path" => path.display().to_string()));
    let disk = vmm_devices::blkdev::BackingDisk::new(
        path,
        opts.read_only,
        defer_open,
        &log,
    )
    .with_context(|| format!("failed to open disk: {}", path.display()))?;

    // A zvol has one SPA sync pipeline, so more than about 4 queues
    // gives no more throughput.
    let num_queues: u16 = opts
        .num_queues
        .unwrap_or_else(|| std::cmp::min(num_vcpus as u16, 4).max(1));

    // C bhyve's ID, from the path as the spec gives it, so a guest
    // moved from C bhyve keeps its disk IDs.
    let id = BlockId::bhyve(opts.serial.as_deref(), path);
    let blk = VirtioBlock::with_disk(
        disk,
        opts,
        id,
        Arc::clone(ctx.physmap),
        num_queues,
    )
    .with_context(|| {
        format!("failed to create virtio-blk for: {}", path.display())
    })?;

    let cfg_size = blk.config_size();
    // One MSI-X vector per queue, plus one for config change.
    let msix = Arc::new(MsixTable::new(num_queues + 1, ctx.msi_sink()));

    let pci_dev = VirtioPciDevice::new(
        blk,
        bits::VIRTIO_DEV_TYPE_BLOCK,
        num_queues as usize,
        128,
        cfg_size,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    );

    // Workers raise through the transport so the interrupt takes the
    // MSI-X vector when the guest enabled it, and INTx otherwise.
    pci_dev.device().install_interrupt(pci_dev.backend_intr());
    // A worker drains a ring it left chains in for want of budget.
    pci_dev.device().install_kick(pci_dev.backend_kick());

    Ok(pci_dev)
}

/// Build a viona device and its PCI transport on `vnic_name`.
///
/// `defer_poll` holds the in-kernel interrupt poll thread back until ring
/// state is restored; a binary with no migration path passes `false`.
///
/// `pairs` is the queue pairs to offer the guest. The device has at
/// most [`viona::MAX_QUEUE_PAIRS`], and one on a kernel older than
/// viona interface version 6.
pub fn virtio_viona(
    vnic_name: &str,
    promiscphys: bool,
    pairs: u16,
    lintr: Option<LintrCfg>,
    defer_poll: bool,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioViona>>> {
    anyhow::ensure!(
        !vnic_name.is_empty(),
        "virtio-net-viona requires a VNIC name"
    );
    if pairs > viona::MAX_QUEUE_PAIRS {
        slog::warn!(log, "viona qpair is above the most a device has";
            "vnic" => vnic_name,
            "asked" => pairs,
            "most" => viona::MAX_QUEUE_PAIRS);
    }

    use std::os::fd::AsFd;
    let dev = VirtioViona::new(
        vnic_name,
        ctx.hdl.as_fd(),
        Arc::clone(ctx.hdl.rings()),
        pairs,
    )
    .with_context(|| {
        format!("failed to create viona device for VNIC: {vnic_name}")
    })?;

    if promiscphys {
        dev.set_promisc(true).with_context(|| {
            format!("failed to set promiscphys on {vnic_name}")
        })?;
    }

    // The poll thread reads the interrupt slot on every wakeup, so it
    // can start before the transport exists.
    let intr_log = log.new(slog::o!("component" => "viona-intr"));
    if defer_poll {
        dev.defer_intr_poll(intr_log);
    } else {
        dev.start_intr_poll(intr_log);
    }

    Ok(viona_transport(
        dev,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        ctx.msi_sink(),
    ))
}

/// Put a viona device behind a PCI transport sized for its queue
/// pairs, with one MSI-X vector per queue and one for config change.
pub(crate) fn viona_transport(
    dev: VirtioViona,
    lintr: Option<LintrCfg>,
    physmap: Arc<PhysMap>,
    bus_pio: Arc<PioBus>,
    bus_mmio: Arc<MmioBus>,
    msi: Arc<dyn MsiSink>,
) -> Arc<VirtioPciDevice<VirtioViona>> {
    let queues = dev.queue_count();
    let config_size = dev.config_size();
    let msix = Arc::new(MsixTable::new(queues as u16 + 1, msi));

    let pci_dev = VirtioPciDevice::new(
        dev,
        bits::VIRTIO_DEV_TYPE_NET,
        queues,
        viona::NET_QUEUE_SIZE,
        config_size,
        lintr,
        physmap,
        bus_pio,
        bus_mmio,
        Some(msix),
    );

    pci_dev.device().install_interrupt(pci_dev.backend_intr());

    pci_dev
}

/// Build a virtio-console device and its PCI transport from a socket
/// path.
///
/// The interrupt path comes from the transport, so the device gets it
/// only after `VirtioPciDevice::new` returns.
pub fn virtio_console(
    socket_path: &Path,
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioConsole>>> {
    let console =
        VirtioConsole::new(socket_path, Arc::clone(ctx.physmap), log.clone())?;
    let cfg_size = console.config_size();

    // One vector per queue, plus one for config change.
    let msix = Arc::new(MsixTable::new(CONSOLE_MSIX_VECTORS, ctx.msi_sink()));

    let pci_dev = VirtioPciDevice::new(
        console,
        bits::VIRTIO_DEV_TYPE_CONSOLE,
        CONSOLE_NUM_QUEUES,
        CONSOLE_QUEUE_SIZE,
        cfg_size,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    );

    // Only the receive queue completes out of band. The transport
    // raises for the transmit queue itself.
    pci_dev.device().install_interrupt(pci_dev.backend_intr());

    Ok(pci_dev)
}

/// Build a virtio-fs device and its PCI transport from parsed options.
///
/// `queue_size` must already come from
/// [`super::fs::clamp_queue_size`]: `VirtQueue::new` panics on a size
/// that is not a power of two.
///
/// The interrupt path comes from the transport, so the device gets it
/// only after `VirtioPciDevice::new` returns.
pub fn virtio_fs(
    opts: &VirtioFsOpts,
    queue_size: u16,
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioFs>>> {
    let fs = VirtioFs::new(opts, Arc::clone(ctx.physmap), log.clone())?;

    let msix = Arc::new(MsixTable::new(FS_MSIX_VECTORS, ctx.msi_sink()));

    let pci_dev = VirtioPciDevice::new(
        fs,
        bits::VIRTIO_DEV_TYPE_FS,
        FS_NUM_QUEUES,
        queue_size,
        FS_CONFIG_SIZE,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    );

    // Both queues complete out of band, so the raise carries the queue
    // index and each queue raises its own MSI-X vector.
    pci_dev.device().install_interrupt(pci_dev.backend_intr());

    Ok(pci_dev)
}

/// Build a virtio-gpu device and its PCI transport.
///
/// The device offers the guest one `width` x `height` display. The
/// caller serves it from `pci_dev.device().display_handle()`.
///
/// The interrupt path is installed after `VirtioPciDevice::new`
/// returns, since the device answers paced flips from its own thread.
pub fn virtio_gpu(
    width: u32,
    height: u32,
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioGpu>>> {
    virtio_gpu_budgeted(
        width,
        height,
        super::gpu::MAX_HOST_BYTES,
        lintr,
        ctx,
        log,
    )
}

/// [`virtio_gpu`] with the device's host memory held to `budget`.
pub fn virtio_gpu_budgeted(
    width: u32,
    height: u32,
    budget: usize,
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioGpu>>> {
    let gpu = VirtioGpu::with_budget(
        width,
        height,
        budget,
        Arc::clone(ctx.physmap),
        log.clone(),
    )?;
    // Control and cursor queues, plus a config change vector.
    let msix = Arc::new(MsixTable::new(3, ctx.msi_sink()));
    Ok(gpu_transport(
        gpu,
        lintr,
        ctx.physmap,
        ctx.bus_pio,
        ctx.bus_mmio,
        Some(msix),
    ))
}

/// The transport around `gpu`, wired to tell the driver of a new
/// display size. Apart from [`virtio_gpu`] so a test can build it with
/// no VM to deliver MSI-X to.
fn gpu_transport(
    gpu: VirtioGpu,
    lintr: Option<LintrCfg>,
    physmap: &Arc<PhysMap>,
    bus_pio: &Arc<PioBus>,
    bus_mmio: &Arc<MmioBus>,
    msix: Option<Arc<MsixTable>>,
) -> Arc<VirtioPciDevice<VirtioGpu>> {
    let pci_dev = VirtioPciDevice::new(
        gpu,
        bits::VIRTIO_DEV_TYPE_GPU,
        super::gpu::NUM_QUEUES,
        256,
        super::gpu::CONFIG_SIZE,
        lintr,
        Arc::clone(physmap),
        Arc::clone(bus_pio),
        Arc::clone(bus_mmio),
        msix,
    );
    announce_size_changes(&pci_dev);
    pci_dev.device().install_interrupt(pci_dev.backend_intr());
    pci_dev
}

/// A new display size reaches the driver as a config change. Weak,
/// because the device lives inside the transport.
fn announce_size_changes(pci_dev: &Arc<VirtioPciDevice<VirtioGpu>>) {
    let transport = Arc::downgrade(pci_dev);
    pci_dev.device().on_config_change(Box::new(move || {
        if let Some(transport) = transport.upgrade() {
            transport.signal_config_change();
        }
    }));
}

/// Build a virtio-sound device and its PCI transport. The guest's
/// playback goes to whatever sink `audio` has bound.
///
/// Ordering is load-bearing: the interrupt path is installed after
/// `VirtioPciDevice::new` returns, since the device completes playback
/// messages from its own thread.
pub fn virtio_snd(
    audio: Arc<AudioBroker>,
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioSound>>> {
    let sound = VirtioSound::new(audio, Arc::clone(ctx.physmap), log.clone())?;
    // Control, event, transmit and receive queues, plus a config change
    // vector.
    let msix = Arc::new(MsixTable::new(5, ctx.msi_sink()));
    let pci_dev = VirtioPciDevice::new(
        sound,
        bits::VIRTIO_DEV_TYPE_SOUND,
        super::sound::protocol::NUM_QUEUES,
        256,
        super::sound::CONFIG_SIZE,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    );
    pci_dev.device().install_interrupt(pci_dev.backend_intr());
    Ok(pci_dev)
}

/// Build a virtio-input keyboard or tablet and its PCI transport.
///
/// The interrupt path is installed after `VirtioPciDevice::new`
/// returns, since the device delivers input from host threads.
pub fn virtio_input(
    kind: InputKind,
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> Arc<VirtioPciDevice<VirtioInput>> {
    let dev = VirtioInput::new(kind, Arc::clone(ctx.physmap), log.clone());
    let msix =
        Arc::new(MsixTable::new(super::input::MSIX_VECTORS, ctx.msi_sink()));
    let pci_dev = VirtioPciDevice::new(
        dev,
        bits::VIRTIO_DEV_TYPE_INPUT,
        super::input::NUM_QUEUES,
        super::input::QUEUE_SIZE,
        super::input::CONFIG_SIZE,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    );
    pci_dev.device().install_interrupt(pci_dev.backend_intr());
    pci_dev
}

/// Build a virtio-rnd device and its PCI transport.
/// Create a virtio-net device over the tap at `path`, with guest MAC
/// `mac`.
pub fn virtio_net_tap(
    path: &Path,
    mac: [u8; 6],
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<Arc<VirtioPciDevice<VirtioNetTap>>> {
    let net =
        VirtioNetTap::open(path, mac, Arc::clone(ctx.physmap), log.clone())?;
    let cfg_size = net.config_size();
    let msix = Arc::new(MsixTable::new(NET_MSIX_VECTORS, ctx.msi_sink()));
    let pci_dev = VirtioPciDevice::new(
        net,
        bits::VIRTIO_DEV_TYPE_NET,
        NET_NUM_QUEUES,
        NET_QUEUE_SIZE,
        cfg_size,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    );
    // Only the receive queue completes out of band; the transport
    // raises for the transmit queue on its own.
    pci_dev.device().install_interrupt(pci_dev.backend_intr());
    Ok(pci_dev)
}

pub fn virtio_rng(
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
) -> Arc<VirtioPciDevice<VirtioRng>> {
    // One queue, plus a config change vector.
    let msix = Arc::new(MsixTable::new(2, ctx.msi_sink()));
    VirtioPciDevice::new(
        VirtioRng::new(),
        bits::VIRTIO_DEV_TYPE_RNG,
        1,
        64,
        0,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    )
}

#[cfg(test)]
mod tests {
    use vmm_core::common::{RWOp, ReadOp, WriteOp};
    use vmm_devices::display::DisplaySource;
    use vmm_devices::pci::device::PciDevice;
    use vmm_devices::pci::BarN;

    use super::*;

    fn read_u8(dev: &VirtioPciDevice<VirtioGpu>, bar: BarN, off: u16) -> u8 {
        let mut ro = ReadOp::new(1);
        dev.bar_rw(bar, usize::from(off), RWOp::Read(&mut ro));
        ro.buf()[0]
    }

    /// A display server asking for a new size is announced to the
    /// driver: a new config generation and the config change interrupt.
    #[test]
    fn a_requested_size_reaches_the_driver_as_a_config_change() {
        let physmap = Arc::new(PhysMap::new());
        let log = slog::Logger::root(slog::Discard, slog::o!());
        let gpu = VirtioGpu::new(1024, 768, Arc::clone(&physmap), log)
            .expect("a device");
        let pci_dev = gpu_transport(
            gpu,
            None,
            &physmap,
            &Arc::new(PioBus::new()),
            &Arc::new(MmioBus::new()),
            None,
        );
        let ready = bits::STATUS_ACKNOWLEDGE
            | bits::STATUS_DRIVER
            | bits::STATUS_FEATURES_OK
            | bits::STATUS_DRIVER_OK;
        pci_dev.bar_rw(
            BarN::BAR0,
            usize::from(bits::LEGACY_REG_DEVICE_STATUS),
            RWOp::Write(&WriteOp::from_buf(&[ready])),
        );
        let generation = || {
            read_u8(&pci_dev, BarN::BAR2, bits::COMMON_CFG_CONFIG_GENERATION)
        };
        let before = generation();

        assert!(pci_dev.device().display_handle().request_size(800, 600));

        assert_eq!(generation(), before.wrapping_add(1));
        let isr = read_u8(&pci_dev, BarN::BAR0, bits::LEGACY_REG_ISR_STATUS);
        assert_eq!(isr & bits::ISR_CFG_CHANGE, bits::ISR_CFG_CHANGE);
    }
}
