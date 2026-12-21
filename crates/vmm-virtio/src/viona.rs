// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! VirtIO network device backed by the viona kernel driver.
//!
//! Viona processes packets in the kernel. Userspace does these tasks:
//!
//! 1. Open `/dev/viona` and bind it to a VNIC and the VMM fd.
//! 2. Program the virtqueue ring addresses into the kernel.
//! 3. Forward queue notifications (kicks) to the kernel.
//! 4. Supply the virtio-net device config (MAC address, status).
//!
//! # Queue layout
//!
//! A device has one or more queue pairs. Pair `k` receives on queue
//! `2k` and transmits on queue `2k + 1`, and each of those is a kernel
//! ring. A device with more than one pair also has a control queue,
//! which userspace serves (see [`ctrl`]).
//!
//! # Where the rest lives
//!
//! - [`ctrl`]: the control queue and the pairs in use
//! - [`halt`]: the teardown order, which gives the VM its hold back
//! - [`hook`]: the kernel notify hook
//! - [`gate`]: stopping the rings for a VM write lock, and starting
//!   them again
//! - [`poll`]: the interrupt poll thread
//! - [`migrate`]: the ring state a migration moves
//! - [`setup`]: opening the link and pointing the kernel at it
//!
//! Every kernel call goes through [`viona_api::LinkOps`] on every
//! platform. On illumos an open `VionaFd` implements it. Tests supply
//! their own link and run the same device code.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vmm_core::mem::PhysMap;
use vmm_core::rings::{KernelRings, RingGate};

use super::pci::intr::{BackendIntr, IntrSlot};
use super::queue::VirtQueue;
use super::{Handoff, VirtioDevice};
use viona_api::LinkOps;

mod ctrl;
mod gate;
mod halt;
mod hook;
mod migrate;
mod poll;
mod setup;

/// Take the link down for `down_for`, then up again, telling the
/// driver each time.
///
/// For a guest restored from a snapshot onto another VNIC: its driver
/// sees the carrier drop and come back, so its network stack starts
/// again on the new link (DHCP, neighbour tables). The MAC the guest
/// driver read at probe stays its own until the guest agent sets the
/// new one.
pub fn bounce_link(
    transport: &Arc<crate::pci::VirtioPciDevice<VirtioViona>>,
    down_for: Duration,
    log: &slog::Logger,
) -> std::io::Result<()> {
    let transport = Arc::clone(transport);
    let log = log.clone();
    std::thread::Builder::new()
        .name("viona-link-bounce".into())
        .spawn(move || {
            transport.device().link_down.store(true, Ordering::Release);
            transport.signal_config_change();
            vmm_core::thread::sleep(down_for);
            transport.device().link_down.store(false, Ordering::Release);
            transport.signal_config_change();
            slog::info!(log, "viona link bounced";
                "down_ms" => down_for.as_millis() as u64);
        })
        .map(drop)
}

#[cfg(test)]
mod tests;

/// Size of the virtio-net device config space of a device with one
/// queue pair.
///
/// Layout: `[0..6]` MAC address, `[6..8]` status (u16).
pub const NET_CONFIG_SIZE: u16 = 8;

/// The config space of a device with more pairs, which adds
/// `[8..10]` max_virtqueue_pairs (u16).
const NET_CONFIG_SIZE_MQ: u16 = 10;

/// The virtqueues of one pair: RX + TX.
pub const NET_NUM_QUEUES: usize = 2;

/// The most queue pairs one device is given, which is the default of
/// the platform's own bhyve.
pub const MAX_QUEUE_PAIRS: u16 = 8;

/// Default virtqueue size for viona queues.
pub const NET_QUEUE_SIZE: u16 = 256;

const ETHERADDRL: usize = 6;

/// Attempts at a ring reset before its error is accepted.
///
/// Only `EINTR` is retried, and each signal delivery interrupts the
/// kernel wait once. The bound stops a signal storm. It does not wait
/// for the kernel.
const RESET_ATTEMPTS: usize = 8;

// virtio-net feature bits (virtio 1.3 §5.1.3).
const VIRTIO_NET_F_MAC: u32 = 1 << 5;
const VIRTIO_NET_F_STATUS: u32 = 1 << 16;
const VIRTIO_NET_F_CTRL_VQ: u32 = 1 << 17;
const VIRTIO_NET_F_MQ: u32 = 1 << 22;

const VIRTIO_NET_S_LINK_UP: u16 = 1;

/// Per-ring initialization state.
///
/// A kick to a ring in `Init` is dropped to prevent a kernel NULL
/// pointer dereference.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RingState {
    /// No addresses programmed.
    Init,
    /// `ring_init` succeeded. The kernel holds the addresses.
    Ready,
    /// The kernel refused to run this ring.
    ///
    /// No ioctl goes to it until a device reset. A refusal does not
    /// heal on its own, and the guest controls the rate of kicks and
    /// ring writes. An ioctl and a log line per refusal would let the
    /// guest flood the host log.
    ///
    /// A ring the kernel refuses to *retire* never gets this state.
    /// The kernel still holds its pages, so the link is destroyed.
    Error,
}

/// VirtIO network device backed by the illumos viona kernel driver.
///
/// Only illumos can open a link, so [`VirtioViona::new`] fails
/// elsewhere. Everything above the link is the same code on every
/// platform.
pub struct VirtioViona {
    inner: Arc<Mutex<VionaInner>>,

    /// The VM's ring gate. Every hook change goes through it, and it
    /// stops this link's rings for every other write-lock ioctl.
    rings: Arc<RingGate>,

    /// This device's entry in `rings`, which holds only a weak
    /// reference to it.
    _member: Arc<dyn KernelRings>,

    /// The transport interrupt path, installed after the transport
    /// exists.
    ///
    /// Outside `inner` because the poll thread reads it on every wakeup
    /// and must not wait on the device lock. The halt drops that lock
    /// across an untimed kernel call.
    interrupt: Arc<IntrSlot>,

    /// The link status the config reports is down. Outside `inner`, so
    /// a config read during a bounce does not wait on the device lock.
    link_down: AtomicBool,
}

/// Device state under the device lock.
struct VionaInner {
    /// The in-kernel link. On illumos, the open `/dev/viona` handle.
    ///
    /// Shared, so the halt keeps the link after it drops the device
    /// lock. The halt makes untimed kernel calls.
    link: Arc<dyn LinkOps>,

    mac_addr: [u8; ETHERADDRL],

    /// Features the kernel driver offers.
    dev_features: u32,

    /// Features the guest negotiated.
    negotiated_features: u64,

    /// The queue pairs the kernel link has, fixed when the device is
    /// built. The three per-ring lists below have two entries a pair.
    pairs: u16,

    /// How many of those pairs the driver put in use.
    use_pairs: Arc<ctrl::UsePairs>,

    /// The last change to the pairs in use was refused. One warning
    /// per run of refusals, as for a kick.
    pairs_refused: bool,

    /// Rings a control command found with an interrupt pending, for
    /// the transport to raise once it lets go of its lock.
    found_pending: Vec<u16>,

    /// Per-ring initialization state.
    ring_state: Vec<RingState>,

    /// The last kick to this ring was refused.
    ///
    /// Holds the warning down to one line per run of refusals, which
    /// the guest cannot lengthen by kicking faster.
    kick_refused: Vec<bool>,

    /// Set while the ring gate holds this link's rings reset, with the
    /// state each one goes back to.
    ///
    /// While it is set no call may start a ring worker: a kick, a ring
    /// program or a restore changes the saved state instead.
    stopped: Option<viona_api::Quiesced>,

    /// Where the guest takes each ring's interrupt as an MSI-X
    /// message. The kernel injects a ring that has a route here. A
    /// ring that has none goes through the poll thread.
    ///
    /// The kernel forgets a route whenever the ring is programmed
    /// (`viona_ring.c`, `viona_ring_init`), so it is written again
    /// after every program and every gate restart.
    msi: Vec<Option<(u64, u64)>>,

    /// On a migration destination, the logger for the poll thread that
    /// starts after the ring state is restored.
    deferred_poll: Option<slog::Logger>,

    poller: Option<halt::Poller>,

    /// The logger the interrupt wiring carried.
    ///
    /// `VirtioViona::new` gets none, so a halt reports through the
    /// first logger the device received.
    log: Option<slog::Logger>,

    /// The kernel notify hook, and what the guest may still change.
    hook: hook::NotifyHook,

    /// The link is destroyed, or about to be. Nothing may program it
    /// again.
    halted: bool,

    /// The delete has run. The gate has nothing left to stop here.
    deleted: bool,
}

impl Drop for VionaInner {
    /// A device dropped under the gate leaves its rings reset. Writing
    /// them back here would start workers no gate stopped.
    fn drop(&mut self) {
        if let Some(rings) = self.stopped.take() {
            rings.discard();
        }
    }
}

impl VionaInner {
    /// The link, by value, so a caller can drop the device lock and
    /// keep it.
    fn link(&self) -> Arc<dyn LinkOps> {
        Arc::clone(&self.link)
    }

    /// The link, borrowed for one call under the device lock.
    fn link_ref(&self) -> &dyn LinkOps {
        self.link.as_ref()
    }

    /// How many rings the kernel link has.
    fn rings(&self) -> u16 {
        self.pairs * NET_NUM_QUEUES as u16
    }

    /// Whether `queue_idx` is a ring the kernel runs, which is every
    /// queue of every pair except one the driver uses as its control
    /// queue.
    fn is_kernel_ring(&self, queue_idx: u16) -> bool {
        queue_idx < self.rings() && self.ctrl_queue() != Some(queue_idx)
    }

    /// Where a halt reports, discarding when the device got no logger.
    fn log(&self) -> slog::Logger {
        self.log
            .clone()
            .unwrap_or_else(|| slog::Logger::root(slog::Discard, slog::o!()))
    }
}

impl VirtioViona {
    /// Install the transport interrupt path once the transport exists.
    pub fn install_interrupt(&self, intr: Arc<BackendIntr>) {
        self.interrupt.install(intr);
    }

    /// The slot the poll thread reads, for a test that runs the thread
    /// body by hand.
    #[cfg(test)]
    pub(super) fn interrupt_slot(&self) -> Arc<IntrSlot> {
        Arc::clone(&self.interrupt)
    }

    /// How many virtqueues the transport gives this device: two a
    /// pair, and the control queue when there is more than one pair.
    pub fn queue_count(&self) -> usize {
        let inner = self.inner.lock().expect("viona lock poisoned");
        let ctrl = usize::from(inner.pairs > 1);
        usize::from(inner.rings()) + ctrl
    }

    /// The size of this device's config space.
    pub fn config_size(&self) -> u16 {
        let inner = self.inner.lock().expect("viona lock poisoned");
        if inner.pairs > 1 {
            NET_CONFIG_SIZE_MQ
        } else {
            NET_CONFIG_SIZE
        }
    }

    /// Kick an in-kernel virtqueue ring.
    ///
    /// Only kicks if the queue is a kernel ring, features have been
    /// negotiated, and the ring has been initialized via `ring_init`.
    /// Silently ignores kicks to unconfigured or out-of-range queues
    /// to prevent kernel NULL pointer dereferences in the mac layer.
    fn ring_kick(inner: &mut VionaInner, queue_idx: u16) {
        let idx = queue_idx as usize;
        if !inner.is_kernel_ring(queue_idx) {
            return;
        }
        if inner.negotiated_features == 0 {
            return;
        }
        if inner.ring_state[idx] != RingState::Ready {
            return;
        }
        // The ring is reset under the gate. The gate kicks it when it
        // puts it back.
        if inner.stopped.is_some() {
            return;
        }
        match inner.link_ref().ring_kick(queue_idx) {
            Ok(()) => inner.kick_refused[idx] = false,
            // The kernel refuses a kick to a ring it does not run, and
            // a guest can spin on QUEUE_NOTIFY, so log once per run.
            // No quarantine: a migration export pauses the kernel rings
            // but leaves them `Ready`, and an aborted export must not
            // leave a dead NIC.
            Err(e) => {
                if !inner.kick_refused[idx] {
                    inner.kick_refused[idx] = true;
                    slog::warn!(inner.log(), "viona ring kick refused";
                        "ring" => queue_idx, "error" => %e);
                }
            }
        }
    }

    /// Reset one kernel ring, retrying while a signal interrupts it.
    ///
    /// `viona_ioc_ring_reset` waits interruptibly, so `EINTR` means
    /// only that this thread took a signal. It is not a refusal, and
    /// treating it as one would strand a ring the kernel can release.
    fn ring_reset_uninterrupted(
        inner: &VionaInner,
        queue_idx: u16,
    ) -> std::io::Result<()> {
        for _ in 1..RESET_ATTEMPTS {
            match inner.link_ref().ring_reset(queue_idx) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                rc => return rc,
            }
        }
        inner.link_ref().ring_reset(queue_idx)
    }

    /// Program the ring addresses for a queue into the kernel.
    ///
    /// A legacy driver retires a ring by writing `QUEUE_PFN = 0`, and
    /// the kernel refuses `RING_INIT` on a ring that is not reset. So a
    /// running kernel ring is reset first, whatever the driver wrote.
    /// Otherwise the kernel keeps using pages the guest reclaimed.
    ///
    /// Returns a ring the kernel refused to reset. The guest reclaims
    /// the pages of a ring it retires, so the caller must stop the link.
    fn ring_init(
        inner: &mut VionaInner,
        queue_idx: u16,
        queue: &VirtQueue,
    ) -> Option<(u16, std::io::Error)> {
        let idx = queue_idx as usize;
        if !inner.is_kernel_ring(queue_idx)
            || inner.ring_state[idx] == RingState::Error
        {
            return None;
        }
        if let Some(stopped) = inner.stopped.as_mut() {
            // The kernel ring is reset already. What the guest programs
            // now is what the gate starts.
            let state =
                queue.is_configured().then(|| fresh_ring(queue_idx, queue));
            stopped.set_saved(queue_idx, state);
            inner.ring_state[idx] = match state {
                Some(_) => RingState::Ready,
                None => RingState::Init,
            };
            return None;
        }

        if inner.ring_state[idx] == RingState::Ready {
            if let Err(e) = Self::ring_reset_uninterrupted(inner, queue_idx) {
                return Some((queue_idx, e));
            }
            inner.ring_state[idx] = RingState::Init;
        }

        if !queue.is_configured() {
            return None;
        }

        let rc = inner.link_ref().ring_init(
            queue_idx,
            queue.size(),
            queue.desc_addr(),
            queue.avail_addr(),
            queue.used_addr(),
        );
        match rc {
            Ok(()) => {
                inner.ring_state[idx] = RingState::Ready;
                // The program left the kernel with no route.
                if inner.msi[idx].is_some() {
                    Self::write_route(inner, queue_idx);
                }
            }
            // Userspace validated these addresses, so a refusal here is
            // not something the driver can correct by writing them
            // again. The kernel started no worker, so it holds no guest
            // pages: quarantine until the device is reset.
            Err(e) => {
                slog::warn!(inner.log(),
                    "viona ring init refused, quarantining";
                    "ring" => queue_idx, "error" => %e);
                inner.ring_state[idx] = RingState::Error;
            }
        }
        None
    }

    /// Give the kernel the route this ring has, or take it away.
    ///
    /// A refusal leaves the ring on the poll thread, which delivers
    /// every interrupt the kernel does not.
    fn write_route(inner: &mut VionaInner, queue_idx: u16) {
        let idx = usize::from(queue_idx);
        let (addr, msg) = inner.msi[idx].unwrap_or((0, 0));
        if let Err(e) = inner.link_ref().ring_set_msi(queue_idx, addr, msg) {
            slog::warn!(inner.log(), "viona ring MSI-X route refused";
                "ring" => queue_idx, "error" => %e);
            inner.msi[idx] = None;
        }
    }

    /// Set negotiated features in the kernel driver.
    ///
    /// A migration restore needs the error: `VERSION_1` selects the
    /// ring layout it restores, so a refusal is not only a warning.
    fn set_kernel_features(
        inner: &VionaInner,
        features: u64,
    ) -> std::io::Result<()> {
        inner.link_ref().set_features(features)
    }

    /// Take the last driver's features from the kernel at a device reset.
    ///
    /// They choose the receive header layout and the checksum and TSO
    /// handling, and a driver that never writes its features would
    /// inherit them. A refusal costs only that, because one that does
    /// write them replaces them.
    fn clear_kernel_features(inner: &VionaInner) {
        if let Err(e) = Self::set_kernel_features(inner, 0) {
            slog::warn!(inner.log(), "viona kept the last driver's features";
                "error" => %e);
        }
    }
}

impl VirtioDevice for VirtioViona {
    fn device_features(&self) -> u64 {
        let inner = self.inner.lock().expect("viona lock poisoned");
        let mut features = u64::from(inner.dev_features);
        features |= u64::from(VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS);
        // The driver sets the pairs in use through the control queue,
        // so the two are offered together.
        if inner.pairs > 1 {
            features |= u64::from(VIRTIO_NET_F_CTRL_VQ | VIRTIO_NET_F_MQ);
        }
        // Strip EVENT_IDX: viona handles rings in-kernel and
        // manages its own notification suppression protocol.
        // Don't advertise it from userspace.
        features &= !super::bits::VIRTIO_F_RING_EVENT_IDX;
        features
    }

    fn set_features(&self, features: u64) {
        let mut inner = self.inner.lock().expect("viona lock poisoned");
        // A halt in progress dropped this lock and is in an untimed
        // kernel call. An ioctl here waits for that call while it holds
        // this guard, and every other vCPU waits for the guard: a
        // hot-unplug stall.
        if inner.halted {
            return;
        }
        inner.negotiated_features = features;
        // The guest can write the register again, so log the refusal
        // and let the driver decide.
        if let Err(e) = Self::set_kernel_features(&inner, features) {
            slog::warn!(inner.log(), "viona set features failed";
                "features" => features, "error" => %e);
        }
        let stuck = Self::retire_ctrl_ring(&mut inner);
        drop(inner);
        // As for a reset: a ring the kernel would not give back takes
        // the link with it, with the device lock dropped.
        if let Some((ring, err)) = stuck {
            self.destroy_stopped_ring(ring, &err);
        }
    }

    fn cfg_read(&self, offset: u16, len: u8) -> u32 {
        let inner = self.inner.lock().expect("viona lock poisoned");

        // Build the full config in a buffer, then extract the
        // requested slice. This correctly handles all access widths
        // and alignments.
        let status = if self.link_down.load(Ordering::Acquire) {
            0
        } else {
            VIRTIO_NET_S_LINK_UP
        };
        let [status_lo, status_hi] = status.to_le_bytes();
        let [pairs_lo, pairs_hi] = inner.pairs.to_le_bytes();
        let cfg: [u8; NET_CONFIG_SIZE_MQ as usize] = [
            inner.mac_addr[0],
            inner.mac_addr[1],
            inner.mac_addr[2],
            inner.mac_addr[3],
            inner.mac_addr[4],
            inner.mac_addr[5],
            status_lo,
            status_hi,
            pairs_lo,
            pairs_hi,
        ];
        let size = if inner.pairs > 1 {
            NET_CONFIG_SIZE_MQ
        } else {
            NET_CONFIG_SIZE
        };

        crate::cfg_read_bytes(&cfg[..usize::from(size)], offset, len)
    }

    fn cfg_write(&self, _offset: u16, _val: u32, _len: u8) {
        // virtio-net config is read-only.
    }

    fn process_queue(
        &self,
        _queue_idx: u16,
        queue: &mut VirtQueue,
        head: u16,
        physmap: &PhysMap,
    ) -> u32 {
        // Only the control queue comes here. `notify_queue` sends
        // every other queue's kick to the kernel.
        self.ctrl_command(queue, head, physmap)
    }

    fn notify_queue(
        &self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> bool {
        let (raise, handoff) =
            self.notify_queue_split(queue_idx, queues, physmap);
        if let Some(handoff) = handoff {
            handoff();
        }
        raise
    }

    fn notify_queue_split<'a>(
        &'a self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> (bool, Option<Handoff<'a>>) {
        // Forward the notification to the kernel driver.
        // The kernel handles popping descriptors, processing packets,
        // and pushing used entries.
        let ctrl = {
            let mut inner = self.inner.lock().expect("viona lock poisoned");
            let ctrl = inner.ctrl_queue() == Some(queue_idx);
            if !ctrl {
                Self::ring_kick(&mut inner, queue_idx);
            }
            ctrl
        };
        // The one queue userspace serves. Its answer goes back through
        // the transport, like any software queue's.
        if ctrl {
            return self.ctrl_notify(queue_idx, queues, physmap);
        }
        // Outside the device lock: a hook change goes through the gate,
        // which takes this lock itself.
        self.retry_hook();

        // Return false: the kernel handles interrupts directly,
        // so the PCI transport should not raise a legacy interrupt.
        (false, None)
    }

    fn kernel_ring_indices(
        &self,
        queue_idx: u16,
    ) -> Result<Option<(u16, u16)>, vmm_devices::lifecycle::DeviceStateError>
    {
        // The control queue is served here, so its cursors are the
        // ones the transport keeps.
        let kernel = self
            .inner
            .lock()
            .expect("viona lock poisoned")
            .is_kernel_ring(queue_idx);
        if !kernel {
            return Ok(None);
        }
        // Always an answer or an error: viona owns both cursors of
        // every ring it runs, and the pair userspace keeps stands in
        // for neither.
        self.kernel_ring_state(queue_idx).map(Some)
    }

    fn export_device_state(
        &self,
    ) -> Result<
        Option<vmm_devices::lifecycle::VirtioDeviceMigrateState>,
        vmm_devices::lifecycle::DeviceStateError,
    > {
        Ok(self.export_pairs())
    }

    fn check_device_state(
        &self,
        state: Option<&vmm_devices::lifecycle::VirtioDeviceMigrateState>,
        features: u64,
    ) -> Result<(), vmm_devices::lifecycle::DeviceStateError> {
        ctrl::check_pairs(state, features)
    }

    fn restore_device_state(
        &self,
        state: Option<&vmm_devices::lifecycle::VirtioDeviceMigrateState>,
        _physmap: &PhysMap,
    ) -> Result<(), vmm_devices::lifecycle::DeviceStateError> {
        self.restore_pairs(state)
    }

    fn reset_all_rings(
        &self,
    ) -> Result<(), vmm_devices::lifecycle::DeviceStateError> {
        self.reset_all_rings()
    }

    fn restore_ring_state(
        &self,
        queue_idx: u16,
        size: u16,
        desc: u64,
        avail: u64,
        used: u64,
        avail_idx: u16,
        used_idx: u16,
        msix_addr: u64,
        msix_data: u32,
    ) -> Result<(), vmm_devices::lifecycle::DeviceStateError> {
        self.ring_set_state(
            queue_idx, size, desc, avail, used, avail_idx, used_idx, msix_addr,
            msix_data,
        )
    }

    fn pause_rings_for_export(
        &self,
    ) -> Result<(), vmm_devices::lifecycle::DeviceStateError> {
        self.pause_rings()
    }

    fn resume_rings_after_migration(
        &self,
    ) -> Result<(), vmm_devices::lifecycle::DeviceStateError> {
        self.resume_rings()
    }

    fn set_notify_addrs(&self, pio_port: u16, mmio_addr: u64) {
        self.set_notify_addrs(pio_port, mmio_addr);
    }

    fn start_poll_deferred(&self) {
        self.start_poll_deferred();
    }

    fn queue_intr_route(&self, queue_idx: u16, route: Option<(u64, u64)>) {
        let idx = usize::from(queue_idx);
        let mut inner = self.inner.lock().expect("viona lock poisoned");
        // Same reason as `set_features`: no ioctl under this guard
        // once the halt has let it go.
        if inner.halted || idx >= inner.msi.len() || inner.msi[idx] == route {
            return;
        }
        inner.msi[idx] = route;
        // A ring that is not programmed, or that the gate holds reset,
        // gets its route when it starts.
        if inner.stopped.is_some() || inner.ring_state[idx] != RingState::Ready
        {
            return;
        }
        Self::write_route(&mut inner, queue_idx);
    }

    fn queue_addr_set(&self, queue_idx: u16, queue: &VirtQueue) {
        let stuck = {
            let mut inner = self.inner.lock().expect("viona lock poisoned");
            // The halt destroys the link with this lock dropped, so a
            // guest write can arrive during the halt. A ring marked
            // `Ready` then sends the next kick to a destroyed link.
            if inner.halted {
                return;
            }
            Self::ring_init(&mut inner, queue_idx, queue)
        };

        // A legacy driver frees the ring DMA after it writes
        // QUEUE_PFN = 0, so a ring the kernel refused to reset takes the
        // link with it.
        let Some((ring, err)) = stuck else {
            return;
        };
        self.destroy_stopped_ring(ring, &err);
    }

    fn reset(&self) {
        let stuck = {
            let mut inner = self.inner.lock().expect("viona lock poisoned");
            // As in `set_features`: no ioctl under this guard after the
            // halt released it. The halt already cleared the fields
            // below, and nothing sets them again.
            if inner.halted {
                return;
            }
            inner.negotiated_features = 0;
            // A device reset is the way out of a quarantine, so the
            // driver gets a warning again if the kernel refuses the new
            // rings.
            inner.kick_refused.fill(false);
            inner.msi.fill(None);
            inner.found_pending.clear();
            // The next driver starts on one pair until it asks for
            // more. No ring has to be stopped for this.
            Self::use_pairs_reset(&mut inner);
            let rings = inner.rings();

            // Under the gate the kernel rings are reset already, and
            // must stay so until it starts them.
            if let Some(stopped) = inner.stopped.as_mut() {
                for ring in 0..rings {
                    stopped.set_saved(ring, None);
                }
                inner.ring_state.fill(RingState::Init);
                Self::clear_kernel_features(&inner);
                return;
            }

            // Stop every kernel worker before the guest programs the
            // rings again. The transport publishes DEVICE_STATUS 0 when
            // this returns, and an illumos driver then frees the ring
            // DMA at once. A ring not proved stopped stops the link.
            let mut stuck = None;
            for ring in 0..rings {
                match Self::ring_reset_uninterrupted(&inner, ring) {
                    Ok(()) => inner.ring_state[ring as usize] = RingState::Init,
                    Err(e) => {
                        stuck = Some((ring, e));
                        break;
                    }
                }
            }
            // Only once no worker runs: the features give the header
            // layout a worker reads and writes. A link that is about to
            // go keeps them.
            if stuck.is_none() {
                Self::clear_kernel_features(&inner);
            }
            stuck
        };

        // The device lock is dropped first. The destroy joins the poll
        // thread and makes an untimed kernel call, and a vCPU that holds
        // this guard through that blocks every other vCPU.
        let Some((ring, err)) = stuck else {
            return;
        };
        self.destroy_stopped_ring(ring, &err);
    }
}

/// The state of a ring the guest just programmed, with both cursors at
/// the start, which is what `ring_init` gives the kernel.
fn fresh_ring(queue_idx: u16, queue: &VirtQueue) -> viona_api::vioc_ring_state {
    viona_api::vioc_ring_state {
        vrs_index: queue_idx,
        vrs_qsize: queue.size(),
        vrs_qaddr_desc: queue.desc_addr(),
        vrs_qaddr_avail: queue.avail_addr(),
        vrs_qaddr_used: queue.used_addr(),
        ..Default::default()
    }
}
