// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! I/O submission, and the checks a command passes before a backend
//! sees it.

use std::io;
use std::sync::Arc;

use vmm_core::mem::{GuestIoVec, MemCtx};
use vmm_devices::blkdev::{ByteRange, DiskSync};

use super::backend::{BlockOp, BlockRequest, GuestData, Liveness, RequestId};
use super::bits::*;
use super::dbbuf::Pointer;
use super::inflight::Admitted;
use super::prp;
use super::queues::{io_queue_id, io_queue_index, NvmeState};
use super::NvmeController;

/// A synchronous store, run on the worker pool.
///
/// A trait rather than [`DiskSync`] so a test can hold a transfer open and
/// watch what a reset or a shutdown does with it.
pub trait IoBackend: Send + Sync + 'static {
    fn read_at(&self, iov: &GuestIoVec, offset: u64) -> io::Result<usize>;
    fn write_at(&self, iov: &GuestIoVec, offset: u64) -> io::Result<usize>;
    fn sync(&self) -> io::Result<()>;
    fn discard(&self, _ranges: &[ByteRange]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Whether a write is durable when `write_at` returns.
    fn durable_writes(&self) -> bool {
        false
    }
}

impl IoBackend for DiskSync {
    fn read_at(&self, iov: &GuestIoVec, offset: u64) -> io::Result<usize> {
        iov.read_from(self.file(), offset)
    }

    fn write_at(&self, iov: &GuestIoVec, offset: u64) -> io::Result<usize> {
        iov.write_to(self.file(), offset)
    }

    fn sync(&self) -> io::Result<()> {
        DiskSync::sync(self)
    }

    fn discard(&self, ranges: &[ByteRange]) -> io::Result<()> {
        DiskSync::discard(self, ranges)
    }
}

/// Commands taken from the submission queues under one hold of the
/// state lock. The admitter thread takes what is left.
pub(super) const ADMIT_BUDGET: usize = 1024;

struct NvmCmd {
    opcode: u8,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cid: u16,
    nsid: u32,
    slba: u64,
    /// 1-based.
    nlb: u32,
    prp1: u64,
    prp2: u64,
    fua: bool,
}

fn le_u32(sqe: &[u8; SQE_SIZE], at: usize) -> u32 {
    u32::from_le_bytes([sqe[at], sqe[at + 1], sqe[at + 2], sqe[at + 3]])
}

fn le_u64(sqe: &[u8; SQE_SIZE], at: usize) -> u64 {
    u64::from(le_u32(sqe, at)) | (u64::from(le_u32(sqe, at + 4)) << 32)
}

impl NvmCmd {
    fn decode(sqe: &[u8; SQE_SIZE]) -> Self {
        let cdw12 = le_u32(sqe, SQE_CDW12);
        Self {
            opcode: sqe[SQE_OPC],
            cdw10: le_u32(sqe, SQE_CDW10),
            cdw11: le_u32(sqe, SQE_CDW11),
            cdw12,
            cid: u16::from_le_bytes([sqe[SQE_CID], sqe[SQE_CID + 1]]),
            nsid: le_u32(sqe, SQE_NSID),
            slba: le_u64(sqe, SQE_CDW10),
            // CDW12 bits 15:0 are the 0-based block count.
            nlb: (cdw12 & 0xFFFF) + 1,
            prp1: le_u64(sqe, SQE_PRP1),
            prp2: le_u64(sqe, SQE_PRP2),
            // CDW12 bit 30 is Force Unit Access.
            fua: (cdw12 & (1u32 << 30)) != 0,
        }
    }
}

struct Checked {
    op: BlockOp,
    byte_offset: u64,
    len: usize,
    ranges: Vec<ByteRange>,
}

impl NvmeController {
    pub(super) fn io_sq_doorbell(&self, qid: u16, new_tail: u16) {
        let Some(idx) = io_queue_index(qid) else {
            return;
        };
        let mut st = self.lock();
        let NvmeState {
            dbbuf,
            io_sqs,
            csts,
            ..
        } = &mut *st;
        let Some(sq) = io_sqs[idx].as_mut() else {
            return;
        };
        match dbbuf.as_mut() {
            None => {
                if new_tail >= sq.size {
                    return;
                }
                sq.tail = new_tail;
            }
            // With shadow doorbells the write only says to look. The
            // tail is the driver's own copy, which may already be past
            // a value written here, and an empty queue cannot tell an
            // old value from a full lap of new commands. A driver that
            // has put nothing in its copy yet still tells by register.
            Some(bufs) => {
                let which = Pointer::SqTail(qid);
                let tail = bufs.driver(which);
                if tail.is_none()
                    && bufs.by_register(which)
                    && sq.advance_tail(new_tail)
                    && bufs.rang(which, new_tail).is_err()
                {
                    *csts |= CSTS_CFS;
                }
            }
        }
        self.admit(&mut st, idx);
    }

    /// With shadow doorbells, look for commands the driver queued
    /// without a doorbell write. When there are none and the backend
    /// could start another command at once, the driver is asked to
    /// write the doorbell for its next. Returns whether the tail moved.
    fn refill(&self, st: &mut NvmeState, idx: usize) -> bool {
        let busy = st.in_flight() >= self.parallelism;
        let NvmeState { dbbuf, io_sqs, .. } = st;
        let (Some(bufs), Some(sq)) = (dbbuf.as_mut(), io_sqs[idx].as_mut())
        else {
            return false;
        };
        let which = Pointer::SqTail(io_queue_id(idx));
        if bufs.driver(which).is_some_and(|tail| sq.advance_tail(tail)) {
            return true;
        }
        // A command in flight looks at every queue when it completes.
        if busy {
            return false;
        }
        bufs.arm(which, sq.tail)
            .is_some_and(|tail| sq.advance_tail(tail))
    }

    /// The checks and the submit run under the state lock, which closing
    /// admission also takes, so a drain that counted nothing in flight
    /// is never overtaken. A command not admitted stays in the guest's
    /// queue with the head on it.
    pub(super) fn admit(&self, st: &mut NvmeState, idx: usize) {
        self.admit_burst(st, idx, usize::MAX);
    }

    /// [`Self::admit`] for at most `burst` commands. Returns whether it
    /// stopped there, with the queue not known to be empty. It also
    /// stops, and returns false, once this hold of the lock has taken
    /// [`ADMIT_BUDGET`] commands.
    pub(super) fn admit_burst(
        &self,
        st: &mut NvmeState,
        idx: usize,
        burst: usize,
    ) -> bool {
        if !st.admission.is_open() || st.fence_failed {
            return false;
        }
        st.throttled &= !(1u16 << idx);
        let mem = MemCtx::new(Arc::clone(&self.physmap));
        let mut taken = 0;
        loop {
            if taken == burst {
                return true;
            }
            if st.admit_spent >= ADMIT_BUDGET {
                st.admit_owed = true;
                return false;
            }
            let Some(sq) = st.io_sqs[idx].as_ref() else {
                return false;
            };
            let (cq_id, sq_instance) = (sq.cq_id, sq.instance);
            if sq.head == sq.tail {
                if self.refill(st, idx) {
                    continue;
                }
                return false;
            }
            // Nothing submitted here can complete without its CQ.
            let Some((cq_idx, cq_instance)) =
                io_queue_index(cq_id).and_then(|cq_idx| {
                    st.io_cqs[cq_idx].as_ref().map(|cq| (cq_idx, cq.instance))
                })
            else {
                return false;
            };
            if !st.inflight[idx].has_room(self.depth) {
                st.throttled |= 1u16 << idx;
                return false;
            }

            let Some(sq) = st.io_sqs[idx].as_mut() else {
                return false;
            };
            let entry =
                sq.base.checked_add(u64::from(sq.head) * SQE_SIZE as u64);
            sq.head = (sq.head + 1) % sq.size;
            taken += 1;
            st.admit_spent += 1;
            let mut sqe = [0u8; SQE_SIZE];
            if entry.is_none_or(|gpa| mem.read(gpa, &mut sqe).is_err()) {
                continue;
            }
            let cmd = NvmCmd::decode(&sqe);

            st.serial += 1;
            let serial = st.serial;
            let admitted = Admitted {
                serial,
                cid: cmd.cid,
                opcode: cmd.opcode,
                cq_id,
                sq_instance,
                cq_instance,
            };
            let Some(tag) = st.inflight[idx].admit(self.depth, admitted) else {
                return false;
            };
            self.counts.admitted();
            let id = RequestId {
                queue: io_queue_id(idx),
                tag,
                serial,
            };

            match self.check(&cmd, &mem) {
                Err(status) => self.finish_now(st, &mem, id, status),
                // With no volatile cache every completed write is
                // already durable, so there is nothing to flush.
                Ok(Checked {
                    op: BlockOp::Flush, ..
                }) if !st.volatile_write_cache => {
                    self.finish_now(st, &mem, id, SC_SUCCESS)
                }
                // A Dataset Management with nothing to deallocate.
                Ok(Checked { op, ref ranges, .. })
                    if op.is_range_op() && ranges.is_empty() =>
                {
                    self.finish_now(st, &mem, id, SC_SUCCESS)
                }
                Ok(Checked {
                    op,
                    byte_offset,
                    len,
                    ranges,
                }) => self.submit(
                    st,
                    &mem,
                    BlockRequest {
                        id,
                        op,
                        // Dataset Management carries LBAs in the range list.
                        lba: if op == BlockOp::Flush
                            || op == BlockOp::Deallocate
                        {
                            0
                        } else {
                            cmd.slba
                        },
                        blocks: if op == BlockOp::Flush
                            || op == BlockOp::Deallocate
                        {
                            0
                        } else {
                            cmd.nlb
                        },
                        ranges,
                        byte_offset,
                        data: GuestData {
                            mem: MemCtx::new(Arc::clone(&self.physmap)),
                            prp1: cmd.prp1,
                            prp2: cmd.prp2,
                            len,
                            live: Liveness {
                                epochs: Arc::clone(&st.epochs),
                                sq: idx,
                                sq_instance,
                                cq: cq_idx,
                                cq_instance,
                            },
                        },
                    },
                ),
            }
        }
    }

    pub(super) fn admit_all(&self, st: &mut NvmeState) {
        let shadowed = st.dbbuf.is_some();
        for idx in 0..MAX_IO_QUEUES {
            let pending = st.io_sqs[idx]
                .as_ref()
                .is_some_and(|sq| shadowed || sq.head != sq.tail);
            if pending {
                self.admit(st, idx);
            }
        }
    }

    fn check(&self, cmd: &NvmCmd, mem: &MemCtx) -> Result<Checked, u16> {
        if cmd.nsid != 1 {
            return Err(SC_INVALID_NS | SC_DNR);
        }
        let required = match cmd.opcode {
            NVM_OPC_DSM => ONCS_DSM,
            NVM_OPC_WRITE_ZEROES => ONCS_WRITE_ZEROES,
            _ => 0,
        };
        if required != 0 {
            if self.config.deallocation.oncs() & required == 0 {
                return Err(SC_INVALID_OPCODE | SC_DNR);
            }
            if self.read_only {
                return Err(SC_WRITE_TO_RO_RANGE | SC_DNR);
            }
        }
        if cmd.opcode == NVM_OPC_DSM {
            return self.check_dsm(cmd, mem);
        }
        let block = u64::from(self.geometry.block_size);
        let range = ByteRange::from_blocks(
            cmd.slba,
            u64::from(cmd.nlb),
            block,
            self.geometry.total_blocks,
        )
        .ok_or(SC_INVALID_FIELD | SC_DNR)?;
        let byte_offset = range.offset();
        if cmd.opcode == NVM_OPC_WRITE_ZEROES {
            // No data moves, so MDTS does not apply.
            return Ok(Checked {
                op: BlockOp::WriteZeroes {
                    deallocate: cmd.cdw12 & WZ_DEAC != 0,
                    fua: cmd.fua,
                },
                byte_offset,
                len: 0,
                ranges: vec![range],
            });
        }
        let len = match range.len() {
            n if n <= MAX_XFER_BYTES => n as usize,
            _ => return Err(SC_INVALID_FIELD | SC_DNR),
        };
        let op = match cmd.opcode {
            NVM_OPC_READ => BlockOp::Read,
            NVM_OPC_WRITE if self.read_only => {
                return Err(SC_WRITE_TO_RO_RANGE | SC_DNR);
            }
            NVM_OPC_WRITE => BlockOp::Write { fua: cmd.fua },
            NVM_OPC_FLUSH => {
                return Ok(Checked {
                    op: BlockOp::Flush,
                    byte_offset: 0,
                    len: 0,
                    ranges: Vec::new(),
                });
            }
            _ => return Err(SC_INVALID_OPCODE | SC_DNR),
        };
        Ok(Checked {
            op,
            byte_offset,
            len,
            ranges: Vec::new(),
        })
    }

    /// Dataset Management: the range list is read once, here, so the
    /// guest cannot change it under the backend. Only the deallocate
    /// attribute does anything; the others are hints.
    fn check_dsm(&self, cmd: &NvmCmd, mem: &MemCtx) -> Result<Checked, u16> {
        let done = |ranges| {
            Ok(Checked {
                op: BlockOp::Deallocate,
                byte_offset: 0,
                len: 0,
                ranges,
            })
        };
        let deallocate = cmd.cdw11 & DSM_AD != 0;
        let limits = self.config.dsm_limits();
        if !deallocate && limits.is_none() {
            return done(Vec::new());
        }
        // NR is zero-based. DMRL counts every descriptor, even empty ones.
        let count = (cmd.cdw10 & 0xff) as usize + 1;
        if limits.is_some_and(|limit| count > usize::from(limit.ranges)) {
            return Err(SC_COMMAND_SIZE_LIMIT_EXCEEDED | SC_DNR);
        }
        let mut list = vec![0u8; count * DSM_RANGE_BYTES];
        let len = list.len();
        if prp::copy_from_prp(mem, cmd.prp1, cmd.prp2, len, &mut list).is_err()
        {
            return Err(SC_DATA_XFER_ERROR);
        }
        let block = u64::from(self.geometry.block_size);
        let mut ranges = Vec::with_capacity(count);
        let (whole, _) = list.as_chunks::<DSM_RANGE_BYTES>();
        for r in whole {
            let nlb = u32::from_le_bytes([r[4], r[5], r[6], r[7]]);
            // DMSL is exactly DMRL times DMRSL. Checking the count and
            // each length bounds the total even when ranges overlap.
            if limits.is_some_and(|limit| nlb > limit.blocks_per_range) {
                return Err(SC_COMMAND_SIZE_LIMIT_EXCEEDED | SC_DNR);
            }
            if !deallocate || nlb == 0 {
                continue;
            }
            let slba =
                u64::from_le_bytes(r[8..16].try_into().unwrap_or([0; 8]));
            ranges.push(
                ByteRange::from_blocks(
                    slba,
                    u64::from(nlb),
                    block,
                    self.geometry.total_blocks,
                )
                .ok_or(SC_LBA_OUT_OF_RANGE | SC_DNR)?,
            );
        }
        done(ranges)
    }
}
