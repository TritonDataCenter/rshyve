// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The event queue: the transport reset a restored guest is owed.
//!
//! A guest restored from a snapshot holds connections whose host ends
//! were in the process that saved it. The reset event tells its driver
//! to drop every connection and read the CID again (VirtIO 1.3 sec
//! 5.10.6.7). Listening sockets survive it, so the guest agent goes on
//! accepting.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use vmm_core::mem::PhysMap;

use super::{VirtioVsock, VSOCK_EVENT_QUEUE};
use crate::pci::VirtioPciDevice;
use crate::queue::{ChainBuf, VirtQueue};

/// `VIRTIO_VSOCK_EVENT_TRANSPORT_RESET`.
const EVENT_TRANSPORT_RESET: u32 = 0;
/// `struct virtio_vsock_event` is one le32.
const EVENT_LEN: u32 = 4;

/// Post a transport reset to the guest driver.
///
/// The event goes into a buffer the driver posted before the snapshot.
/// A driver with none posted gets it on its next event-queue kick.
pub fn reset_transport(transport: &Arc<VirtioPciDevice<VirtioVsock>>) {
    transport
        .device()
        .shared
        .transport_reset
        .store(true, Ordering::Release);
    transport.backend_kick().kick(VSOCK_EVENT_QUEUE);
}

impl VirtioVsock {
    /// Write the pending reset into one event buffer. Returns whether a
    /// buffer was used.
    pub(super) fn post_event(
        &self,
        queue: &mut VirtQueue,
        physmap: &PhysMap,
    ) -> bool {
        if !self.shared.transport_reset.load(Ordering::Acquire) {
            return false;
        }
        let Some(head) = queue.pop_avail(physmap) else {
            return false;
        };
        let written = queue
            .collect_chain(physmap, head)
            .and_then(|chain| {
                chain.into_iter().find_map(|buf| match buf {
                    ChainBuf::Writable { addr, len } if len >= EVENT_LEN => {
                        Some(addr)
                    }
                    _ => None,
                })
            })
            .and_then(|addr| physmap.lookup(addr, EVENT_LEN as usize))
            .is_some_and(|sub| {
                sub.write_bytes(&EVENT_TRANSPORT_RESET.to_le_bytes())
                    .is_ok()
            });
        if written {
            self.shared.transport_reset.store(false, Ordering::Release);
        }
        // A buffer too small for the event is still returned, empty, so
        // the driver does not wait on it for ever.
        queue.push_used(physmap, head, if written { EVENT_LEN } else { 0 });
        queue.update_used_event(physmap);
        true
    }
}
