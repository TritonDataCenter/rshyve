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

use super::bits::MAX_IO_QUEUES;

/// The queues a page has entries for: the admin queue and every I/O
/// queue.
const QUEUES: usize = MAX_IO_QUEUES + 1;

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

    pub(super) fn qid(self) -> u16 {
        match self {
            Self::SqTail(qid) | Self::CqHead(qid) => qid,
        }
    }

    /// Where [`DoorbellBuffers::unwritten`] keeps this pointer.
    fn slot(self) -> (usize, usize) {
        match self {
            Self::SqTail(qid) => (0, usize::from(qid)),
            Self::CqHead(qid) => (1, usize::from(qid)),
        }
    }
}

pub(super) struct DoorbellBuffers {
    physmap: Arc<PhysMap>,
    shadow: u64,
    eventidx: u64,
    shadow_view: CachedRange,
    eventidx_view: CachedRange,
    /// What the controller put in the shadow entry of a queue whose
    /// driver has never been seen to write one. A driver learns that
    /// its first pages are in use when the command that named them
    /// completes, and until then tells of each move by doorbell
    /// register. The entry is kept at the pointer taken that way, so
    /// what is read there is never behind it.
    unwritten: Unwritten,
}

/// For each shadow entry, what the controller put there if the driver
/// of that queue has never written one.
pub(super) type Unwritten = [[Option<u16>; QUEUES]; 2];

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
            unwritten: [[None; QUEUES]; 2],
        }
    }

    pub(super) fn unwritten(&self) -> Unwritten {
        self.unwritten
    }

    /// Carry over what `was` had of the pages named before. A driver
    /// that wrote a queue's entry there writes it here too, whatever
    /// this page was started with.
    pub(super) fn named_after(&mut self, was: &Unwritten, same_shadow: bool) {
        if same_shadow {
            self.unwritten = *was;
            return;
        }
        for (kind, was) in self.unwritten.iter_mut().zip(was) {
            for (put, was) in kind.iter_mut().zip(was) {
                if was.is_none() {
                    *put = None;
                }
            }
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
    /// is gone, the value is no queue position at all, or the entry
    /// still holds what the controller put there.
    pub(super) fn driver(&mut self, which: Pointer) -> Option<u16> {
        let view =
            self.shadow_view
                .get(&self.physmap, self.shadow, PAGE_SIZE)?;
        let raw: u32 = view.read_at(which.offset()).ok()?;
        let raw = u32::from_le(raw);
        if let Some(put) = self.unwritten_mut(which) {
            if put.is_some_and(|put| u32::from(put) == raw) {
                return None;
            }
            *put = None;
        }
        u16::try_from(raw).ok()
    }

    fn unwritten_mut(&mut self, which: Pointer) -> Option<&mut Option<u16>> {
        let (kind, qid) = which.slot();
        self.unwritten[kind].get_mut(qid)
    }

    /// Whether the driver has never written a shadow entry for
    /// `which`, as [`Self::driver`] last found. A doorbell register
    /// write then carries the pointer, as it does with no buffers.
    pub(super) fn by_register(&self, which: Pointer) -> bool {
        let (kind, qid) = which.slot();
        self.unwritten[kind].get(qid).is_some_and(Option::is_some)
    }

    /// Take the driver of `which` to have yet to write its entry,
    /// which holds `value`, as a migration source had it.
    pub(super) fn follow_by_register(&mut self, which: Pointer, value: u16) {
        if let Some(put) = self.unwritten_mut(which) {
            *put = Some(value);
        }
    }

    /// Follow a pointer that came by register: the entry and the
    /// EventIdx both take it.
    ///
    /// The driver is inside its doorbell write for this queue, so it
    /// writes the entry at no other place meanwhile.
    pub(super) fn rang(
        &mut self,
        which: Pointer,
        value: u16,
    ) -> io::Result<()> {
        self.set_driver(which, value)?;
        self.set_eventidx(which, value)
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
            .write_at(which.offset(), &u32::from(value).to_le())?;
        if let Some(put) = self.unwritten_mut(which) {
            *put = Some(value);
        }
        Ok(())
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

    /// Some drivers ring the admin registers even with buffers enabled.
    /// Once the driver writes a shadow pointer, a delayed register
    /// value must never take it back. Arm and check again at each move.
    /// The opposite cursor stays fixed, bounding the loop to one ring.
    pub(super) fn admin_pointer(
        &mut self,
        which: Pointer,
        rung: u16,
        at: &mut u16,
        limit: u16,
        size: u16,
    ) -> io::Result<()> {
        // Only a driver still using registers can reconfigure the
        // buffers by register when its shadow entry is unusable.
        let fallback = if self.by_register(which) { rung } else { *at };
        let shadow = self.driver(which);
        if self.by_register(which) {
            *at = rung;
            return self.rang(which, rung);
        }
        let first = shadow.filter(|&v| v < size).unwrap_or(fallback);
        if may_advance(*at, first, limit, size) {
            *at = first;
        }
        while let Some(next) = self.try_arm(which, *at)? {
            if !may_advance(*at, next, limit, size) {
                break;
            }
            *at = next;
        }
        Ok(())
    }

    /// Ask for a doorbell write when the driver moves `which` past
    /// `at`, and return the pointer it holds after that.
    ///
    /// The driver stores its pointer and then loads the EventIdx. With
    /// the barrier between this store and this load, one side always
    /// sees the other's store.
    pub(super) fn arm(&mut self, which: Pointer, at: u16) -> Option<u16> {
        self.try_arm(which, at).ok().flatten()
    }

    fn try_arm(&mut self, which: Pointer, at: u16) -> io::Result<Option<u16>> {
        self.set_eventidx(which, at)?;
        fence(Ordering::SeqCst);
        Ok(self.driver(which))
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
