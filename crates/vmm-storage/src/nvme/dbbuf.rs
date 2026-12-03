// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Shadow doorbells: Doorbell Buffer Config, NVMe 1.4c 5.7 and 7.13.
//!
//! The driver keeps its queue pointers in a page of its own and writes
//! a doorbell register only when a pointer passes the value the
//! controller left for that queue in a second page, the EventIdx. The
//! controller reads the pointers when it has a use for them, so a busy
//! queue costs the guest no exit.

use std::io;
use std::sync::atomic::{fence, Ordering};
use std::sync::Arc;

use vmm_core::common::PAGE_SIZE;
use vmm_core::mem::{CachedRange, PhysMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pointer {
    SqTail(u16),
    CqHead(u16),
}

impl Pointer {
    /// CAP.DSTRD is 0: four bytes each, a queue's tail and then its
    /// head.
    fn offset(self) -> usize {
        match self {
            Self::SqTail(qid) => usize::from(qid) * 8,
            Self::CqHead(qid) => usize::from(qid) * 8 + 4,
        }
    }
}

pub(super) struct DoorbellBuffers {
    physmap: Arc<PhysMap>,
    shadow: u64,
    eventidx: u64,
    shadow_view: CachedRange,
    eventidx_view: CachedRange,
}

fn unmapped() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "doorbell buffer is unmapped")
}

impl DoorbellBuffers {
    pub(super) fn new(
        physmap: Arc<PhysMap>,
        shadow: u64,
        eventidx: u64,
    ) -> Self {
        Self {
            physmap,
            shadow,
            eventidx,
            shadow_view: CachedRange::default(),
            eventidx_view: CachedRange::default(),
        }
    }

    /// Whether the page at `gpa` is guest memory that can be written.
    pub(super) fn writable(physmap: &PhysMap, gpa: u64) -> bool {
        physmap
            .lookup(gpa, PAGE_SIZE)
            .is_some_and(|page| page.is_writable())
    }

    /// The guest addresses of the shadow page and the EventIdx page.
    pub(super) fn pages(&self) -> (u64, u64) {
        (self.shadow, self.eventidx)
    }

    /// The pointer the driver holds for `which`. `None` when the page
    /// is gone or the value is no queue position at all.
    pub(super) fn driver(&mut self, which: Pointer) -> Option<u16> {
        let view =
            self.shadow_view
                .get(&self.physmap, self.shadow, PAGE_SIZE)?;
        let raw: u32 = view.read_at(which.offset()).ok()?;
        u16::try_from(u32::from_le(raw)).ok()
    }

    /// Start the driver's copy of `which` from `value`, for a queue it
    /// has rung by register until now.
    pub(super) fn set_driver(
        &mut self,
        which: Pointer,
        value: u16,
    ) -> io::Result<()> {
        self.shadow_view
            .get(&self.physmap, self.shadow, PAGE_SIZE)
            .ok_or_else(unmapped)?
            .write_at(which.offset(), &u32::from(value).to_le())
    }

    pub(super) fn set_eventidx(
        &mut self,
        which: Pointer,
        value: u16,
    ) -> io::Result<()> {
        self.eventidx_view
            .get(&self.physmap, self.eventidx, PAGE_SIZE)
            .ok_or_else(unmapped)?
            .write_at(which.offset(), &u32::from(value).to_le())
    }

    /// Ask for a doorbell write when the driver moves `which` past
    /// `at`, and return the pointer it holds after that.
    ///
    /// The driver stores its pointer and then loads the EventIdx. With
    /// the barrier between this store and this load, one side always
    /// sees the other's store.
    pub(super) fn arm(&mut self, which: Pointer, at: u16) -> Option<u16> {
        self.set_eventidx(which, at).ok()?;
        fence(Ordering::SeqCst);
        self.driver(which)
    }
}

/// How far `to` is ahead of `from` in a ring of `size` entries. `None`
/// when `from` is no position in the ring.
fn ahead(from: u16, to: u16, size: u16) -> Option<u16> {
    match to.checked_sub(from) {
        Some(step) => Some(step),
        None => size.checked_sub(from)?.checked_add(to),
    }
}

/// Whether a driver could have moved a pointer of a ring of `size`
/// entries from `from` to `to`: `to` is another position in the ring,
/// and no further ahead than `limit`.
pub(super) fn may_advance(from: u16, to: u16, limit: u16, size: u16) -> bool {
    if to >= size || to == from {
        return false;
    }
    matches!(
        (ahead(from, to, size), ahead(from, limit, size)),
        (Some(step), Some(room)) if step <= room
    )
}
