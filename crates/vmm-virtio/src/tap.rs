// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! VirtIO network device (type 1) over a host descriptor that moves one
//! Ethernet frame per read and per write: a FreeBSD tap(4).
//!
//! The host wires the tap to the guest's network, so the device only
//! moves frames. It offers the MAC and link status and no offloads, so
//! every frame is a whole Ethernet frame with a header of zeros and
//! fits one receive chain.
//!
//! The shape is the console's: a reader thread queues frames and pairs
//! them with receive chains the guest posted, and the transmit queue
//! drains inline on the vCPU.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use slog::{debug, warn};
use vmm_core::mem::PhysMap;
use vmm_devices::lifecycle::{IndicatedState, Indicator};
use vmm_devices::{Lifecycle, QuiesceGate};

use crate::access::{GuestAccess, Session};
use crate::pci::intr::{BackendIntr, IntrSlot};
use crate::queue::{ChainBuf, VirtQueue, VirtioCompletion};
use crate::VirtioDevice;

/// receiveq and transmitq, with no control queue.
pub const NET_NUM_QUEUES: usize = 2;
/// receiveq: host to guest.
pub const NET_RX_QUEUE: u16 = 0;
/// transmitq: guest to host.
pub const NET_TX_QUEUE: u16 = 1;
/// Must be a power of two: `VirtQueue::new` panics otherwise.
pub const NET_QUEUE_SIZE: u16 = 256;
/// `mac` and `status` of `virtio_net_config`.
pub const NET_CONFIG_SIZE: u16 = 8;
/// One vector per queue plus one for config change.
pub const NET_MSIX_VECTORS: u16 = 3;
/// Frames held while the guest has posted no receive chain.
pub const NET_RX_BACKLOG_FRAMES: usize = 256;

const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_MRG_RXBUF: u64 = 1 << 15;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_S_LINK_UP: u16 = 1;

/// `virtio_net_hdr` without `num_buffers`, which a legacy driver that
/// negotiated neither VERSION_1 nor MRG_RXBUF does not have.
const HDR_LEN_LEGACY: usize = 10;
/// `virtio_net_hdr` with `num_buffers`.
const HDR_LEN: usize = 12;
/// The largest frame either way: a jumbo frame with a VLAN tag. With
/// no offloads the guest neither sends nor expects more.
const FRAME_MAX: usize = 9216 + 18;
/// How long the reader sleeps in `poll` before it looks at `shutdown`.
const READ_POLL: Duration = Duration::from_millis(100);
/// Frames the reader takes before it delivers them and looks at the
/// shutdown flag again.
const READ_BURST: usize = 64;

/// State shared with the reader thread.
struct TapShared {
    tap: File,
    physmap: Arc<PhysMap>,
    /// Frames read from the tap with no guest chain to land in yet.
    backlog: Mutex<VecDeque<Vec<u8>>>,
    /// Guest receive chains with no frame to fill them yet.
    pending_rx: Mutex<VecDeque<(u16, Vec<ChainBuf>)>>,
    rx_completion: Mutex<Option<Arc<VirtioCompletion>>>,
    /// Permission to touch the guest's ring and chains. The reader
    /// delivers on its own, so a reset takes the ring back from it.
    access: GuestAccess,
    interrupt: Arc<IntrSlot>,
    /// Held for a whole delivery pass, so a pause can wait out the one
    /// in flight before a snapshot copies guest memory.
    delivery: Mutex<()>,
    /// The negotiated features, which fix the header length.
    features: AtomicU64,
    shutdown: AtomicBool,
    gate: QuiesceGate,
    /// Frames dropped for want of room, for the warning.
    dropped: AtomicU64,
    /// Set while the backlog is full, so the warning is emitted once
    /// per burst.
    overflowed: AtomicBool,
    log: slog::Logger,
}

impl TapShared {
    fn hdr_len(&self) -> usize {
        let features = self.features.load(Ordering::Acquire);
        if features & (crate::bits::VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MRG_RXBUF)
            != 0
        {
            HDR_LEN
        } else {
            HDR_LEN_LEGACY
        }
    }

    /// Drop the used-ring writer and the stashed chains. Chains are
    /// dropped, not completed: the guest abandons its ring and reposts.
    fn forget_rx_ring(&self) {
        *self.rx_completion.lock().expect("rx completion lock") = None;
        self.pending_rx.lock().expect("pending rx lock").clear();
    }

    /// Queue a frame for the guest, dropping it when the backlog is full.
    fn queue_frame(&self, frame: Vec<u8>) {
        let mut backlog = self.backlog.lock().expect("backlog lock");
        if backlog.len() >= NET_RX_BACKLOG_FRAMES {
            drop(backlog);
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if !self.overflowed.swap(true, Ordering::Relaxed) {
                warn!(self.log, "virtio-net-tap receive backlog full, dropping";
                    "dropped_total" => dropped);
            }
            return;
        }
        self.overflowed.store(false, Ordering::Relaxed);
        backlog.push_back(frame);
    }

    /// Pair queued frames with posted chains and publish them.
    fn deliver_rx(&self) {
        // A paused device must not touch guest memory. Frames stay in
        // the backlog and go out on resume.
        if self.gate.is_paused() {
            return;
        }
        let _delivery = self.delivery.lock().expect("delivery lock");
        let raise = {
            let Some(_session) = self.access.enter_current(NET_RX_QUEUE) else {
                return;
            };
            let completion = {
                let guard =
                    self.rx_completion.lock().expect("rx completion lock");
                match guard.as_ref() {
                    Some(c) => Arc::clone(c),
                    None => return,
                }
            };
            let hdr_len = self.hdr_len();
            let mut raise = false;
            loop {
                if self.gate.is_paused() {
                    break;
                }
                let Some(frame) =
                    self.backlog.lock().expect("backlog lock").pop_front()
                else {
                    break;
                };
                let next = self
                    .pending_rx
                    .lock()
                    .expect("pending rx lock")
                    .pop_front();
                let Some((head, bufs)) = next else {
                    self.backlog
                        .lock()
                        .expect("backlog lock")
                        .push_front(frame);
                    break;
                };
                match self.write_frame(&bufs, hdr_len, &frame) {
                    Some(written) => {
                        raise |= completion.publish_batch(&[(head, written)]);
                    }
                    None => {
                        // The chain cannot hold the frame. The frame is
                        // dropped and the chain kept for the next one.
                        self.dropped.fetch_add(1, Ordering::Relaxed);
                        self.pending_rx
                            .lock()
                            .expect("pending rx lock")
                            .push_front((head, bufs));
                    }
                }
            }
            raise.then_some(completion)
        };
        // Raised outside the permission: a reset must not wait on it.
        if let Some(completion) = raise {
            completion.signal();
        }
    }

    /// Write the header and `frame` into one chain, or `None` when the
    /// chain is too small or unmapped.
    fn write_frame(
        &self,
        bufs: &[ChainBuf],
        hdr_len: usize,
        frame: &[u8],
    ) -> Option<u32> {
        let capacity: usize = bufs
            .iter()
            .filter_map(|b| match b {
                ChainBuf::Writable { len, .. } => Some(*len as usize),
                ChainBuf::Readable { .. } => None,
            })
            .sum();
        let total = hdr_len + frame.len();
        if capacity < total {
            return None;
        }
        let mut hdr = [0u8; HDR_LEN];
        if hdr_len == HDR_LEN {
            // num_buffers: the whole frame is in this one chain.
            hdr[10] = 1;
        }
        let mut written = 0usize;
        for buf in bufs {
            let ChainBuf::Writable { addr, len } = buf else {
                continue;
            };
            if written == total {
                break;
            }
            let want = (*len as usize).min(total - written);
            let sub = self.physmap.lookup(*addr, want)?;
            let mut part = Vec::with_capacity(want);
            for i in written..written + want {
                part.push(if i < hdr_len {
                    hdr[i]
                } else {
                    frame[i - hdr_len]
                });
            }
            sub.write_bytes(&part).ok()?;
            written += want;
        }
        u32::try_from(written).ok()
    }
}

fn reader_loop(shared: Arc<TapShared>) {
    let mut buf = vec![0u8; FRAME_MAX];
    let timeout = Timespec::try_from(READ_POLL).expect("poll timeout fits");
    while !shared.shutdown.load(Ordering::Acquire) {
        let mut fds = [PollFd::new(&shared.tap, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => {
                warn!(shared.log, "virtio-net-tap poll failed"; "error" => %error);
                return;
            }
        }
        let mut queued = false;
        for _ in 0..READ_BURST {
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            match (&shared.tap).read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    shared.queue_frame(buf[..n].to_vec());
                    queued = true;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    warn!(shared.log, "virtio-net-tap read failed";
                        "error" => %error);
                    return;
                }
            }
        }
        if queued {
            shared.deliver_rx();
        }
    }
}

/// VirtIO network device over a tap.
pub struct VirtioNetTap {
    shared: Arc<TapShared>,
    mac: [u8; 6],
    reader: Mutex<Option<JoinHandle<()>>>,
    indicator: Indicator,
    /// Set while [`bounce_link`] holds the link down.
    link_down: AtomicBool,
}

/// Take the link down for `down_for`, then up again, each change
/// announced through the config interrupt. A restored guest learns this
/// way that the host side of its NIC is new.
pub fn bounce_link(
    transport: &Arc<crate::pci::VirtioPciDevice<VirtioNetTap>>,
    down_for: Duration,
    log: &slog::Logger,
) -> io::Result<()> {
    let transport = Arc::clone(transport);
    let log = log.clone();
    std::thread::Builder::new()
        .name("virtio-net-tap-link-bounce".into())
        .spawn(move || {
            transport.device().link_down.store(true, Ordering::Release);
            transport.signal_config_change();
            vmm_core::thread::sleep(down_for);
            transport.device().link_down.store(false, Ordering::Release);
            transport.signal_config_change();
            slog::info!(log, "tap link bounced";
                "down_ms" => down_for.as_millis() as u64);
        })
        .map(drop)
}

impl VirtioNetTap {
    /// Open `path` and start reading frames from it.
    pub fn open(
        path: &Path,
        mac: [u8; 6],
        physmap: Arc<PhysMap>,
        log: slog::Logger,
    ) -> anyhow::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let tap = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        // A tap goes down when its last opener closes it, so a VMM that
        // starts again after a guest reboot has to bring it back up.
        #[cfg(target_os = "freebsd")]
        {
            use std::os::fd::AsRawFd as _;
            /// `VMIO_SIOCSIFFLAGS`, `_IOWINT('V', 0)` in `net/if_tap.h`.
            const VMIO_SIOCSIFFLAGS: libc::c_ulong = 0x2004_5600;
            // SAFETY: the descriptor is open, and this request takes its
            // argument by value.
            let rc = unsafe {
                libc::ioctl(tap.as_raw_fd(), VMIO_SIOCSIFFLAGS, libc::IFF_UP)
            };
            if rc != 0 {
                return Err(io::Error::last_os_error())
                    .with_context(|| format!("bring {} up", path.display()));
            }
        }
        Self::new(tap.into(), mac, physmap, log)
    }

    /// A device over `fd`, which must be non-blocking and move one frame
    /// per read and per write.
    pub fn new(
        fd: OwnedFd,
        mac: [u8; 6],
        physmap: Arc<PhysMap>,
        log: slog::Logger,
    ) -> anyhow::Result<Self> {
        let shared = Arc::new(TapShared {
            tap: File::from(fd),
            physmap,
            backlog: Mutex::new(VecDeque::new()),
            pending_rx: Mutex::new(VecDeque::new()),
            rx_completion: Mutex::new(None),
            access: GuestAccess::new(NET_NUM_QUEUES),
            interrupt: Arc::new(IntrSlot::new()),
            delivery: Mutex::new(()),
            features: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            gate: QuiesceGate::new(0),
            dropped: AtomicU64::new(0),
            overflowed: AtomicBool::new(false),
            log,
        });
        let reader_shared = Arc::clone(&shared);
        let reader = std::thread::Builder::new()
            .name("virtio-net-tap-rx".into())
            .spawn(move || reader_loop(reader_shared))
            .context("spawn virtio-net-tap reader")?;
        Ok(Self {
            shared,
            mac,
            reader: Mutex::new(Some(reader)),
            indicator: Indicator::new(),
            link_down: AtomicBool::new(false),
        })
    }

    /// Install the transport interrupt path once the transport exists.
    pub fn install_interrupt(&self, intr: Arc<BackendIntr>) {
        self.shared.interrupt.install(intr);
    }

    pub const fn config_size(&self) -> u16 {
        NET_CONFIG_SIZE
    }

    /// Frames dropped for a full backlog or a chain too small.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    fn ensure_rx_completion(
        &self,
        access: &Session<'_>,
        queue: &VirtQueue,
    ) -> Arc<VirtioCompletion> {
        let mut slot = self
            .shared
            .rx_completion
            .lock()
            .expect("rx completion lock");
        if let Some(completion) = slot.as_ref() {
            return Arc::clone(completion);
        }
        let intr = Arc::clone(&self.shared.interrupt);
        let completion = VirtioCompletion::new(
            queue,
            Arc::clone(&self.shared.physmap),
            access.intr(),
            move |session| {
                intr.raise(session, NET_RX_QUEUE);
            },
        );
        // An idle guest must wake on its first frame.
        completion.set_force_interrupt(32);
        *slot = Some(Arc::clone(&completion));
        completion
    }

    /// Pop receive chains and hold them until frames arrive.
    fn stash_rx(&self, queue: &mut VirtQueue, physmap: &PhysMap) {
        let Some(session) = self.shared.access.enter_current(NET_RX_QUEUE)
        else {
            return;
        };
        let completion = self.ensure_rx_completion(&session, queue);
        // The stash is bounded by the ring: a guest could otherwise
        // publish one descriptor over and over.
        let max_requests = usize::from(queue.size());
        let mut refused: Vec<u16> = Vec::new();
        let mut pending =
            self.shared.pending_rx.lock().expect("pending rx lock");
        queue.drain_avail(physmap, max_requests, |queue, head| {
            if pending.len() >= max_requests {
                refused.push(head);
                return;
            }
            match queue.collect_chain(physmap, head) {
                Some(chain) => pending.push_back((head, chain)),
                None => refused.push(head),
            }
        });
        drop(pending);
        // Popped heads have to go back on the used ring, or the guest
        // loses the descriptor for the life of the device.
        if !refused.is_empty() {
            debug!(self.shared.log, "virtio-net-tap refused rx chains";
                "count" => refused.len());
            for head in refused {
                completion.complete(head, 0);
            }
        }
        // `deliver_rx` takes its own permission, and a second read lock
        // behind a waiting writer deadlocks.
        drop(session);
        self.shared.deliver_rx();
    }

    fn retire_rx_ring(&self) {
        self.shared.access.close_queue(NET_RX_QUEUE);
        self.shared.access.drain();
        self.shared.forget_rx_ring();
        self.shared.access.reopen(
            self.shared
                .interrupt
                .next_session(self.shared.access.intr_session()),
        );
    }

    /// Send the guest's frames, inline on the vCPU thread.
    fn drain_tx(&self, queue: &mut VirtQueue, physmap: &PhysMap) -> bool {
        let old_used_idx = queue.read_used_idx(physmap);
        let max_requests = usize::from(queue.size());
        let hdr_len = self.shared.hdr_len();
        let mut frame = Vec::with_capacity(HDR_LEN + FRAME_MAX);
        let popped = queue.drain_avail(physmap, max_requests, |queue, head| {
            frame.clear();
            // The guest sends only as its own MAC: the tap has no link
            // protection of its own, as a VNIC does.
            let sendable =
                queue.collect_chain(physmap, head).is_some_and(|chain| {
                    gather(physmap, &chain, hdr_len + FRAME_MAX, &mut frame)
                        && frame.get(hdr_len + 6..hdr_len + 12)
                            == Some(&self.mac[..])
                });
            if sendable {
                self.send(&frame[hdr_len..]);
            } else {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
            queue.push_used(physmap, head, 0);
        });
        popped > 0 && queue.should_notify_guest(physmap, old_used_idx)
    }

    fn send(&self, frame: &[u8]) {
        loop {
            match (&self.shared.tap).write(frame) {
                Ok(_) => return,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // A tap that cannot take the frame drops it, as a
                // congested link would.
                Err(_) => {
                    self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    }
}

/// Copy a chain's readable bytes into `out`, refusing a chain longer
/// than `limit` or one that names unmapped memory.
fn gather(
    physmap: &PhysMap,
    chain: &[ChainBuf],
    limit: usize,
    out: &mut Vec<u8>,
) -> bool {
    for buf in chain {
        let ChainBuf::Readable { addr, len } = buf else {
            continue;
        };
        let len = *len as usize;
        let Some(end) = out.len().checked_add(len) else {
            return false;
        };
        if end > limit {
            return false;
        }
        let Some(sub) = physmap.lookup(*addr, len) else {
            return false;
        };
        let start = out.len();
        out.resize(end, 0);
        if sub.read_bytes(&mut out[start..]).is_err() {
            return false;
        }
    }
    true
}

impl VirtioDevice for VirtioNetTap {
    fn device_features(&self) -> u64 {
        // The transport adds VERSION_1 and strips EVENT_IDX on the
        // legacy path.
        VIRTIO_NET_F_MAC
            | VIRTIO_NET_F_STATUS
            | crate::bits::VIRTIO_F_RING_EVENT_IDX
            | crate::bits::VIRTIO_F_RING_INDIRECT_DESC
    }

    fn set_features(&self, features: u64) {
        // The modern transport calls this once per 32-bit half; the
        // header length is read only once the driver is running.
        self.shared.features.store(features, Ordering::Release);
    }

    fn cfg_read(&self, offset: u16, len: u8) -> u32 {
        let mut cfg = [0u8; NET_CONFIG_SIZE as usize];
        cfg[..6].copy_from_slice(&self.mac);
        let status = if self.link_down.load(Ordering::Acquire) {
            0
        } else {
            VIRTIO_NET_S_LINK_UP
        };
        cfg[6..8].copy_from_slice(&status.to_le_bytes());
        crate::cfg_read_bytes(&cfg, offset, len)
    }

    fn cfg_write(&self, _offset: u16, _val: u32, _len: u8) {}

    fn process_queue(
        &self,
        _queue_idx: u16,
        _queue: &mut VirtQueue,
        _head: u16,
        _physmap: &PhysMap,
    ) -> u32 {
        0 // not called: notify_queue is overridden
    }

    fn notify_queue(
        &self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> bool {
        let Some(queue) = queues.get_mut(usize::from(queue_idx)) else {
            return false;
        };
        match queue_idx {
            NET_RX_QUEUE => {
                self.stash_rx(queue, physmap);
                false
            }
            NET_TX_QUEUE => self.drain_tx(queue, physmap),
            _ => false,
        }
    }

    fn holds_chains(&self, queue_idx: u16) -> bool {
        queue_idx == NET_RX_QUEUE
    }

    fn queue_addr_set(&self, queue_idx: u16, _queue: &VirtQueue) {
        if queue_idx == NET_RX_QUEUE {
            self.retire_rx_ring();
        }
    }

    fn reset(&self) {
        self.retire_rx_ring();
        self.shared.features.store(0, Ordering::Release);
        // Frames read for a driver that is gone are not owed to the next.
        self.shared.backlog.lock().expect("backlog lock").clear();
    }
}

impl Lifecycle for VirtioNetTap {
    fn type_name(&self) -> &'static str {
        "virtio-net-tap"
    }

    fn lifecycle_state(&self) -> Option<IndicatedState> {
        Some(self.indicator.state())
    }

    fn start(&self) -> anyhow::Result<()> {
        self.indicator.start();
        Ok(())
    }

    fn pause(&self) {
        self.indicator.pause();
        self.shared.gate.pause();
        // A delivery that passed its pause check before the gate shut
        // still writes the ring; a snapshot must not copy RAM under it.
        drop(self.shared.delivery.lock().expect("delivery lock"));
    }

    fn is_quiesced(&self) -> bool {
        self.shared.gate.is_quiesced()
    }

    fn resume(&self) {
        self.shared.gate.resume();
        self.indicator.resume();
        self.shared.deliver_rx();
    }

    fn halt(&self) {
        self.indicator.halt();
        self.shared.shutdown.store(true, Ordering::Release);
        if let Some(reader) = self.reader.lock().expect("reader lock").take() {
            // The reader polls with a timeout, so it sees the flag.
            let _ = reader.join();
        }
    }
}

/// Parse `aa:bb:cc:dd:ee:ff`.
pub fn parse_mac(text: &str) -> anyhow::Result<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.split(':');
    for byte in &mut mac {
        let part = parts
            .next()
            .filter(|p| p.len() == 2)
            .ok_or_else(|| anyhow::anyhow!("bad MAC address '{text}'"))?;
        *byte = u8::from_str_radix(part, 16)
            .map_err(|_| anyhow::anyhow!("bad MAC address '{text}'"))?;
    }
    anyhow::ensure!(parts.next().is_none(), "bad MAC address '{text}'");
    anyhow::ensure!(mac[0] & 1 == 0, "MAC address '{text}' is multicast");
    Ok(mac)
}

#[cfg(test)]
mod tests;
