// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The devices `--display` adds, and the RDP server on the GPU.

use std::sync::Arc;

use slog::info;
use vmm_machine::devspec;
use vmm_virtio::attach::{self, VirtioAttachCtx};
use vmm_virtio::gpu::{GpuDisplay, MAX_HOST_BYTES};
use vmm_virtio::input::{InputKind, VirtioInput};
use vmm_virtio::VirtioPciDevice;

use super::{Desktop, DisplayPlan};

/// What the GPU's resources may hold. A sandbox desktop needs a few
/// frames at the offered size; a guest that asks for more is told it is
/// out of memory, rather than the VMM's heap growing to the default
/// device's 256 MiB, twice over with the surface. Not reservoir memory,
/// so it is kept small.
fn gpu_budget(width: u32, height: u32) -> usize {
    const FLOOR: usize = 32 << 20;
    const FRAMES: usize = 8;
    (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4 * FRAMES)
        .clamp(FLOOR, MAX_HOST_BYTES)
}

/// The devices the attach pass built, collected for the control verbs.
#[derive(Default)]
pub(crate) struct Attached {
    display: Option<Arc<GpuDisplay>>,
    keyboard: Option<Arc<VirtioPciDevice<VirtioInput>>>,
    tablet: Option<Arc<VirtioPciDevice<VirtioInput>>>,
}

impl Attached {
    /// The desktop, once all three devices are on the bus.
    pub(crate) fn finish(self) -> Option<Desktop> {
        Some(Desktop::new(self.display?, self.keyboard?, self.tablet?))
    }
}

impl DisplayPlan {
    /// Build the device for `spec` if it is one of [`Self::specs`], and
    /// `None` for any other spec.
    pub(crate) fn create(
        &self,
        spec: &str,
        ctx: &vmm_machine::PciDeviceCtx<'_>,
        attached: &mut Attached,
    ) -> Option<anyhow::Result<vmm_machine::CreatedPciDevice>> {
        let [gpu, keyboard, tablet] = self.specs();
        let made = if spec == gpu {
            self.attach_gpu(spec, ctx, attached)
        } else if spec == keyboard {
            attach_input(spec, InputKind::Keyboard, ctx, attached)
        } else if spec == tablet {
            attach_input(spec, InputKind::Tablet, ctx, attached)
        } else {
            return None;
        };
        Some(made)
    }

    fn attach_gpu(
        &self,
        spec: &str,
        ctx: &vmm_machine::PciDeviceCtx<'_>,
        attached: &mut Attached,
    ) -> anyhow::Result<vmm_machine::CreatedPciDevice> {
        let (bdf, _, _) = devspec::split(spec)?;
        let lintr = ctx.chipset.route_lintr(&bdf);
        let budget = gpu_budget(self.width, self.height);
        let dev = attach::virtio_gpu_budgeted(
            self.width,
            self.height,
            budget,
            lintr,
            &actx(ctx),
            ctx.log,
        )?;
        let display = dev.device().display_handle();
        let stop = rdp::start(self.rdp.as_ref(), Arc::clone(&display), ctx)?;
        // A device that is not attached never halts, so its server
        // stops here.
        if let Err(e) = ctx.chipset.try_attach_device(bdf, dev.clone()) {
            if let Some(stop) = stop {
                stop();
            }
            return Err(e.into());
        }
        if let Some(stop) = stop {
            dev.device().on_halt(stop);
        }
        info!(ctx.log, "virtio-gpu attached";
            "bdf" => %bdf,
            "resolution" => format!("{}x{}", self.width, self.height),
            "budget_mib" => budget >> 20,
            "rdp" => self
                .rdp
                .as_ref()
                .map_or_else(|| "off".to_string(), |r| r.addr.to_string()),
        );
        attached.display = Some(display);
        Ok(vmm_machine::created(dev))
    }
}

fn attach_input(
    spec: &str,
    kind: InputKind,
    ctx: &vmm_machine::PciDeviceCtx<'_>,
    attached: &mut Attached,
) -> anyhow::Result<vmm_machine::CreatedPciDevice> {
    let (bdf, _, _) = devspec::split(spec)?;
    let lintr = ctx.chipset.route_lintr(&bdf);
    let dev = attach::virtio_input(kind, lintr, &actx(ctx), ctx.log);
    ctx.chipset.try_attach_device(bdf, dev.clone())?;
    match kind {
        InputKind::Keyboard => {
            ctx.input.set_keyboard(dev.clone());
            attached.keyboard = Some(dev.clone());
        }
        InputKind::Tablet => {
            ctx.input.set_pointer(dev.clone());
            attached.tablet = Some(dev.clone());
        }
    }
    info!(ctx.log, "virtio-input attached"; "bdf" => %bdf, "kind" => ?kind);
    Ok(vmm_machine::created(dev))
}

fn actx<'a>(ctx: &'a vmm_machine::PciDeviceCtx<'_>) -> VirtioAttachCtx<'a> {
    VirtioAttachCtx {
        physmap: ctx.physmap,
        bus_pio: ctx.bus_pio,
        bus_mmio: ctx.bus_mmio,
        hdl: ctx.vmm_hdl,
    }
}

#[cfg(feature = "rdp")]
mod rdp {
    use std::sync::Arc;

    use vmm_machine::rdpspec::RdpSpec;
    use vmm_virtio::gpu::{GpuDisplay, HaltHook};

    /// Serve `display` over RDP when the plan asked for it. The socket
    /// is bound and the TLS files read now, before the privilege lock.
    pub(super) fn start(
        rdp: Option<&RdpSpec>,
        display: Arc<GpuDisplay>,
        ctx: &vmm_machine::PciDeviceCtx<'_>,
    ) -> anyhow::Result<Option<HaltHook>> {
        let Some(r) = rdp else {
            return Ok(None);
        };
        let server = vmm_rdp::RdpServer::start(
            "desktop-rdp",
            display,
            Arc::clone(ctx.input),
            ctx.audio,
            vmm_rdp::RdpConfig {
                addr: r.addr.clone(),
                cert: r.cert.clone(),
                key: r.key.clone(),
                username: r.username.clone(),
                password: r.password.clone(),
            },
            ctx.log.new(slog::o!("component" => "desktop-rdp")),
        )?;
        Ok(Some(Box::new(move || server.shutdown())))
    }
}

/// Without the `rdp` feature there is no server: the plan's parser has
/// already refused a flag that asks for one.
#[cfg(not(feature = "rdp"))]
mod rdp {
    use std::sync::Arc;

    use vmm_machine::rdpspec::RdpSpec;
    use vmm_virtio::gpu::{GpuDisplay, HaltHook};

    pub(super) fn start(
        rdp: Option<&RdpSpec>,
        _display: Arc<GpuDisplay>,
        _ctx: &vmm_machine::PciDeviceCtx<'_>,
    ) -> anyhow::Result<Option<HaltHook>> {
        anyhow::ensure!(rdp.is_none(), "an RDP plan passed the parser");
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_holds_a_few_frames_and_stays_below_the_default() {
        assert_eq!(gpu_budget(640, 480), 32 << 20);
        assert_eq!(gpu_budget(1920, 1080), 1920 * 1080 * 4 * 8);
        assert_eq!(gpu_budget(3840, 2160), 3840 * 2160 * 4 * 8);
        assert_eq!(gpu_budget(u32::MAX, u32::MAX), MAX_HOST_BYTES);
        // The offered mode must fit twice, or the device refuses to
        // build.
        for (w, h) in [(640, 480), (1920, 1080), (3840, 2160)] {
            assert!(w as usize * h as usize * 4 <= gpu_budget(w, h) / 2);
        }
    }
}
