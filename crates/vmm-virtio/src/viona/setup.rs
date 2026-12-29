// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Link open and kernel notification setup.

use std::os::fd::BorrowedFd;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use viona_api::{LinkOps, PromiscMode};
use vmm_core::rings::{KernelRings, RingGate};

use super::gate::GateMember;
use super::{
    RingState, VionaInner, VirtioViona, ETHERADDRL, MAX_QUEUE_PAIRS,
    NET_NUM_QUEUES,
};
use crate::pci::intr::IntrSlot;

impl VirtioViona {
    /// Create a new viona-backed virtio-net device.
    ///
    /// # Arguments
    ///
    /// - `vnic_name` - Name of the VNIC (e.g., "vnic0")
    /// - `vm` - The VMM instance the link serves
    /// - `rings` - That VM's ring gate
    /// - `pairs` - Queue pairs to offer the guest, at most
    ///   [`MAX_QUEUE_PAIRS`]. A kernel with no multiqueue support
    ///   gives one.
    ///
    /// # Errors
    ///
    /// Returns an error if the platform has no viona driver, if the
    /// VNIC link ID cannot be resolved, or if the viona device cannot
    /// be opened and associated with the VM.
    pub fn new(
        vnic_name: &str,
        vm: BorrowedFd<'_>,
        rings: Arc<RingGate>,
        pairs: u16,
    ) -> std::io::Result<Self> {
        let (link, mac_addr, dev_features) = open_link(vnic_name, vm)?;
        // Queue pairs came with interface version 6. An older kernel
        // has neither the command that allocates them nor the one
        // that polls them.
        let multiqueue = viona_api::api_version()
            .is_ok_and(|v| v >= viona_api::ApiVersion::V6 as u32);
        let pairs = if multiqueue { pairs } else { 1 };
        Self::with_link(link, mac_addr, dev_features, pairs, rings)
    }

    /// A device around one link, before the guest has programmed it,
    /// with its rings in the VM's gate.
    ///
    /// The link keeps `pairs` pairs for its whole life. The kernel
    /// builds every ring again when the count changes, so a count that
    /// followed the driver's features would have to stop every ring
    /// first.
    pub(super) fn with_link(
        link: Arc<dyn LinkOps>,
        mac_addr: [u8; ETHERADDRL],
        dev_features: u32,
        pairs: u16,
        rings: Arc<RingGate>,
    ) -> std::io::Result<Self> {
        let pairs = pairs.clamp(1, MAX_QUEUE_PAIRS);
        // A fresh link has one pair and every ring reset.
        if pairs > 1 {
            link.set_pairs(pairs).map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!("viona refused {pairs} queue pairs: {e}"),
                )
            })?;
        }
        let ring_count = usize::from(pairs) * NET_NUM_QUEUES;
        let inner = Arc::new(Mutex::new(VionaInner {
            link,
            mac_addr,
            dev_features,
            negotiated_features: 0,
            pairs,
            use_pairs: Arc::new(Mutex::new(1)),
            pairs_refused: false,
            found_pending: Vec::new(),
            ring_state: vec![RingState::Init; ring_count],
            kick_refused: vec![false; ring_count],
            stopped: None,
            msi: vec![None; ring_count],
            deferred_poll: None,
            poller: None,
            log: None,
            hook: Default::default(),
            halted: false,
            deleted: false,
        }));
        let member: Arc<dyn KernelRings> =
            Arc::new(GateMember(Arc::downgrade(&inner)));
        rings.register(Arc::downgrade(&member))?;
        Ok(Self {
            inner,
            rings,
            _member: member,
            interrupt: Arc::new(IntrSlot::new()),
            link_down: AtomicBool::new(false),
            last_refused: Mutex::default(),
        })
    }

    /// Enable promiscuous mode on the viona device.
    ///
    /// With `enable`, the VNIC receives all physical traffic. VMs with
    /// `allow_mac_spoofing=true` in the zone config need this.
    pub fn set_promisc(&self, enable: bool) -> std::io::Result<()> {
        let mode = if enable {
            PromiscMode::All
        } else {
            PromiscMode::None
        };
        let inner = self.inner.lock().expect("viona lock");
        // Unlike the other halted guards, this one returns an error: the
        // caller must not believe the guest receives every frame.
        if inner.halted {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "the viona link is destroyed",
            ));
        }
        inner.link_ref().set_promisc(mode)
    }
}

/// Open the kernel link for `vnic_name` and read what it offers.
///
/// Returns the features with the link because the device does not hold
/// the handle yet.
fn open_link(
    vnic_name: &str,
    vm: BorrowedFd<'_>,
) -> std::io::Result<(Arc<dyn LinkOps>, [u8; ETHERADDRL], u32)> {
    let vnic = dladm::Handle::open()?.vnic(vnic_name)?;

    let viona_fd = viona_api::VionaFd::new(vnic.link_id, vm).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!(
                "failed to create viona instance for '{}' (link_id={}): {}",
                vnic_name, vnic.link_id, e
            ),
        )
    })?;

    let dev_features = viona_fd.get_features().map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("VNA_IOC_GET_FEATURES failed: {}", e),
        )
    })?;

    // The legacy transport carries only the low 32 bits.
    Ok((Arc::new(viona_fd), vnic.mac_addr, dev_features as u32))
}
