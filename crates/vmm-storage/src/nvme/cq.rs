// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Writing completions into a guest completion queue.
//!
//! A completion is never dropped. When the ring is full it waits in
//! the queue's held list for the guest's CQ head doorbell, keeping its
//! command's tag so the controller admits no more than it can hold.
//!
//! Writing a completion only notes the interrupt it owes; the state
//! lock raises them once it is released.

use std::io;
use std::sync::atomic::{fence, Ordering};

use vmm_core::mem::MemCtx;
use vmm_devices::pci::msix::MsixTable;

use super::bits::*;
use super::dbbuf::Pointer;
use super::queues::{io_queue_id, CompQueue, NvmeState};
use super::MsiPolicy;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cqe {
    pub(super) cdw0: u32,
    pub(super) sqid: u16,
    pub(super) cid: u16,
    /// The status field without the phase bit.
    pub(super) status: u16,
}

/// A completion waiting for space in its CQ.
#[derive(Debug, Clone, Copy)]
pub(super) struct Held {
    pub(super) cqe: Cqe,
    /// The command's tag in its SQ, given back once this is written.
    /// An admin command has none.
    pub(super) tag: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Posted {
    Written,
    Held,
}

impl CompQueue {
    fn is_full(&self) -> bool {
        let next = if self.tail + 1 >= self.size {
            0
        } else {
            self.tail + 1
        };
        next == self.head
    }

    /// Whether a new completion would be written now, not held.
    pub(super) fn has_room(&self) -> bool {
        self.held.is_empty() && !self.is_full()
    }

    fn write(
        &mut self,
        mem: &MemCtx,
        cqe: Cqe,
        sq_head: u16,
    ) -> io::Result<()> {
        let Some(gpa) = self
            .base
            .checked_add(u64::from(self.tail) * CQE_SIZE as u64)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "CQ base wraps",
            ));
        };

        let mut body = [0u8; CQE_STATUS];
        body[CQE_DW0..CQE_DW0 + 4].copy_from_slice(&cqe.cdw0.to_le_bytes());
        body[CQE_SQHD..CQE_SQHD + 2].copy_from_slice(&sq_head.to_le_bytes());
        body[CQE_SQID..CQE_SQID + 2].copy_from_slice(&cqe.sqid.to_le_bytes());
        body[CQE_CID..CQE_CID + 2].copy_from_slice(&cqe.cid.to_le_bytes());
        // Status bits 15:1, phase tag bit 0.
        let status = (cqe.status << 1) | u16::from(self.phase);

        let outside = || {
            io::Error::new(io::ErrorKind::InvalidInput, "CQ entry is unmapped")
        };
        let slot = mem.lookup(gpa, CQE_SIZE).ok_or_else(outside)?;
        slot.write_bytes(&body)?;
        // A driver that sees the phase bit turn takes the whole entry
        // as written, so the status word goes last and in one store.
        fence(Ordering::Release);
        slot.subregion(CQE_STATUS, 2)
            .ok_or_else(outside)?
            .write(&status.to_le())?;

        self.tail += 1;
        if self.tail >= self.size {
            self.tail = 0;
            self.phase = !self.phase;
        }
        Ok(())
    }
}

/// Interrupts owed for the completions written under the state lock,
/// one slot per CQ: the admin CQ, then I/O CQs 1 to 15.
#[derive(Default)]
pub(super) struct Irqs {
    owed: [(u16, u16); MAX_IO_QUEUES + 1],
}

impl Irqs {
    fn note(&mut self, qid: u16, cq: &CompQueue) {
        if !cq.ien {
            return;
        }
        if let Some((count, vector)) = self.owed.get_mut(usize::from(qid)) {
            *count = count.saturating_add(1);
            *vector = cq.iv;
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.owed.iter().all(|&(count, _)| count == 0)
    }

    pub(super) fn raise(&self, msix: &MsixTable, policy: MsiPolicy) {
        for &(count, vector) in &self.owed {
            let times = match policy {
                MsiPolicy::PerBatch => count.min(1),
                MsiPolicy::PerCompletion => count,
            };
            for _ in 0..times {
                msix.fire(vector);
            }
        }
    }
}

/// Write `cqe` into CQ `qid`, owing its interrupt, or hold it behind
/// the completions already waiting.
///
/// An error means the CQE could not be written, which loses the
/// completion: the caller reports a fatal controller status.
pub(super) fn post_or_hold(
    mem: &MemCtx,
    irqs: &mut Irqs,
    qid: u16,
    cq: &mut CompQueue,
    cqe: Cqe,
    sq_head: u16,
    tag: Option<u16>,
) -> io::Result<Posted> {
    if !cq.has_room() {
        cq.held.push_back(Held { cqe, tag });
        return Ok(Posted::Held);
    }
    cq.write(mem, cqe, sq_head)?;
    irqs.note(qid, cq);
    Ok(Posted::Written)
}

impl NvmeState {
    /// [`post_or_hold`] for I/O CQ `idx`. `None` when the queue is
    /// gone.
    ///
    /// A driver with shadow doorbells reports its head without a
    /// doorbell write, so a queue that looks full is looked at again
    /// first, and a completion that has to wait asks for the write.
    pub(super) fn post_io(
        &mut self,
        mem: &MemCtx,
        idx: usize,
        cqe: Cqe,
        sq_head: u16,
        tag: Option<u16>,
    ) -> Option<io::Result<Posted>> {
        let qid = io_queue_id(idx);
        let shadowed = self.dbbuf.is_some();
        if shadowed && !self.io_cqs.get(idx)?.as_ref()?.has_room() {
            if let Err(error) = self.io_cq_head(mem, idx, None) {
                return Some(Err(error));
            }
        }
        let cq = self.io_cqs.get_mut(idx)?.as_mut()?;
        let posted =
            post_or_hold(mem, &mut self.irqs, qid, cq, cqe, sq_head, tag);
        if shadowed && matches!(posted, Ok(Posted::Held)) {
            if let Err(error) = self.drain_held(mem, idx) {
                return Some(Err(error));
            }
        }
        Some(posted)
    }

    /// Take the head of I/O CQ `idx` from the driver's shadow copy.
    /// A doorbell write only says to look: its value may be older than
    /// what was already read there. `rung` is the value of one, which
    /// is the head only for a driver that has put nothing in its copy
    /// yet.
    pub(super) fn io_cq_head(
        &mut self,
        mem: &MemCtx,
        idx: usize,
        rung: Option<u16>,
    ) -> io::Result<()> {
        let which = Pointer::CqHead(io_queue_id(idx));
        let Self { io_cqs, dbbuf, .. } = self;
        let (Some(bufs), Some(cq)) =
            (dbbuf.as_mut(), io_cqs.get_mut(idx).and_then(Option::as_mut))
        else {
            return Ok(());
        };
        let moved = match (bufs.driver(which), rung) {
            (Some(head), _) => cq.advance_head(head),
            (None, Some(head)) if bufs.by_register(which) => {
                let moved = cq.advance_head(head);
                if moved {
                    bufs.rang(which, head)?;
                }
                moved
            }
            (None, _) => false,
        };
        if !moved {
            return Ok(());
        }
        self.drain_held(mem, idx)
    }

    /// Write what I/O CQ `idx` holds into the space it has. While
    /// anything is still held, the driver is asked to write the
    /// doorbell when it next moves the head: it sends none otherwise,
    /// and nothing else would find the space.
    pub(super) fn drain_held(
        &mut self,
        mem: &MemCtx,
        idx: usize,
    ) -> io::Result<()> {
        loop {
            self.flush_held(mem, Some(idx))?;
            let Self { io_cqs, dbbuf, .. } = self;
            let (Some(bufs), Some(cq)) =
                (dbbuf.as_mut(), io_cqs.get_mut(idx).and_then(Option::as_mut))
            else {
                return Ok(());
            };
            if cq.held.is_empty() {
                return Ok(());
            }
            let moved = bufs
                .arm(Pointer::CqHead(io_queue_id(idx)), cq.head)
                .is_some_and(|head| cq.advance_head(head));
            if !moved {
                return Ok(());
            }
        }
    }

    /// Write what CQ `idx` holds while it has space, `None` being the
    /// admin CQ, and give back the tags of what was written.
    pub(super) fn flush_held(
        &mut self,
        mem: &MemCtx,
        idx: Option<usize>,
    ) -> io::Result<()> {
        let mut heads = [0u16; MAX_IO_QUEUES + 1];
        for (sqid, head) in heads.iter_mut().enumerate() {
            *head = self.sq_head(sqid as u16);
        }
        let qid = idx.map_or(ADMIN_QUEUE_ID, io_queue_id);
        let cq = match idx {
            None => self.admin_cq.as_mut(),
            Some(idx) => self.io_cqs.get_mut(idx).and_then(Option::as_mut),
        };
        let Some(cq) = cq else {
            return Ok(());
        };

        let mut result = Ok(());
        let mut done = Vec::new();
        while !cq.is_full() {
            let Some(held) = cq.held.pop_front() else {
                break;
            };
            let sq_head =
                heads.get(usize::from(held.cqe.sqid)).copied().unwrap_or(0);
            match cq.write(mem, held.cqe, sq_head) {
                Ok(()) => self.irqs.note(qid, cq),
                Err(error) => result = Err(error),
            }
            done.push(held);
        }
        self.release_held(done);
        result
    }
}
