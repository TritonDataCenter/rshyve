// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Admin command set.

use std::collections::VecDeque;
use std::sync::Arc;

use vmm_core::mem::MemCtx;

use super::bits::*;
use super::cq::{post_or_hold, Cqe};
use super::dbbuf::{DoorbellBuffers, Pointer, Unwritten};
use super::locked::Locked;
use super::prp::write_to_prp;
use super::queues::{
    io_queue_id, io_queue_index, valid_queue_base, CompQueue, NvmeState,
    QueueInstance, SubQueue,
};
use super::NvmeController;

/// A deleted queue whose commands must finish before the Delete Queue
/// completes.
///
/// Named by instance: the lock is released while it waits, and the
/// driver may create a new queue in the same slot meanwhile.
#[derive(Clone, Copy)]
enum Fence {
    Sq(usize, QueueInstance),
    Cq(u16, QueueInstance),
}

impl Fence {
    fn busy(self, st: &NvmeState) -> bool {
        match self {
            Self::Sq(idx, instance) => st.inflight[idx]
                .any_in_flight(|cmd| cmd.sq_instance == instance),
            Self::Cq(cq_id, instance) => st.inflight.iter().any(|slots| {
                slots.any_in_flight(|cmd| {
                    cmd.cq_id == cq_id && cmd.cq_instance == instance
                })
            }),
        }
    }
}

impl NvmeController {
    /// Process admin SQ doorbell: parse and execute admin commands inline.
    pub(super) fn admin_sq_doorbell(&self, new_tail: u16) {
        let mut st = self.lock();
        if st.admin_doorbell(Pointer::SqTail(ADMIN_QUEUE_ID), new_tail) {
            drop(self.run_admin(st));
        }
    }

    /// Run admin commands until the SQ is empty, or until the admin CQ
    /// has no space for another completion: those wait in the SQ for
    /// the CQ head doorbell.
    pub(super) fn run_admin<'a>(&'a self, mut st: Locked<'a>) -> Locked<'a> {
        let mem = MemCtx::new(Arc::clone(&self.physmap));
        // Process entries in a loop, re-borrowing each iteration to
        // avoid holding a mutable borrow on admin_sq across the call
        // to process_admin_cmd (which borrows the full NvmeState).
        loop {
            // A queue created now could name pages a stuck transfer
            // still writes.
            if st.fence_failed
                || !st.admin_cq.as_ref().is_some_and(CompQueue::has_room)
            {
                break;
            }
            // Read the next SQE from guest memory (borrow admin_sq briefly)
            let (sqe_gpa, sq_head, sq_size) = {
                let sq = match &st.admin_sq {
                    Some(sq) => sq,
                    None => break,
                };
                if sq.head == sq.tail {
                    break;
                }
                let sqe_offset = u64::from(sq.head) * SQE_SIZE as u64;
                (sq.base.checked_add(sqe_offset), sq.head, sq.size)
            };

            let mut sqe_buf = [0u8; SQE_SIZE];
            let fetched = match sqe_gpa {
                Some(gpa) => mem.read(gpa, &mut sqe_buf).is_ok(),
                None => false,
            };
            if !fetched {
                // Advance head past the entry that cannot be read.
                if let Some(sq) = &mut st.admin_sq {
                    sq.head = (sq.head + 1) % sq.size;
                }
                continue;
            }

            let opcode = sqe_buf[SQE_OPC];
            let cid =
                u16::from_le_bytes([sqe_buf[SQE_CID], sqe_buf[SQE_CID + 1]]);
            let nsid = u32::from_le_bytes(
                sqe_buf[SQE_NSID..SQE_NSID + 4].try_into().expect("4 bytes"),
            );
            let prp1 = u64::from_le_bytes(
                sqe_buf[SQE_PRP1..SQE_PRP1 + 8].try_into().expect("8 bytes"),
            );
            let prp2 = u64::from_le_bytes(
                sqe_buf[SQE_PRP2..SQE_PRP2 + 8].try_into().expect("8 bytes"),
            );
            let cdw10 = u32::from_le_bytes(
                sqe_buf[SQE_CDW10..SQE_CDW10 + 4]
                    .try_into()
                    .expect("4 bytes"),
            );
            let cdw11 = u32::from_le_bytes(
                sqe_buf[SQE_CDW11..SQE_CDW11 + 4]
                    .try_into()
                    .expect("4 bytes"),
            );

            let sq_head = (sq_head + 1) % sq_size;
            if let Some(sq) = &mut st.admin_sq {
                sq.head = sq_head;
            }
            if opcode == ADMIN_OPC_ASYNC_EVENT_REQUEST && st.hold_aer() {
                continue;
            }

            let (status, cdw0, fence) = self.process_admin_cmd(
                &mut st, &mem, opcode, nsid, prp1, prp2, cdw10, cdw11,
            );

            // The driver takes a Delete Queue completion as licence to
            // reuse the queue's pages, so their commands finish first.
            if let Some(fence) = fence {
                let admin_cq = st.admin_cq.as_ref().map(|cq| cq.instance);
                let (next, drained) =
                    self.drain(st, self.fences.reset, |st| fence.busy(st));
                st = next;
                // Linux frees the queue's pages on any Delete Queue
                // completion, error status included. A fatal controller
                // posts none; the driver times out and resets.
                if !drained {
                    st.fail_fence();
                    break;
                }
                // A reset while the lock was released took this admin
                // queue away; its completion belongs to no ring now.
                if st.admin_cq.as_ref().map(|cq| cq.instance) != admin_cq {
                    break;
                }
            }

            let cqe = Cqe {
                cdw0,
                sqid: ADMIN_QUEUE_ID,
                cid,
                status,
            };
            // A Delete Queue drain released the lock, so another vCPU
            // may have filled the CQ since the check above.
            let state = &mut *st;
            let posted = match state.admin_cq.as_mut() {
                Some(cq) => post_or_hold(
                    &mem,
                    &mut state.irqs,
                    ADMIN_QUEUE_ID,
                    cq,
                    cqe,
                    sq_head,
                    None,
                ),
                None => break,
            };
            if let Err(error) = posted {
                // The driver will never see this command finish.
                slog::error!(self.log, "nvme: admin CQE write failed";
                    "error" => %error);
                st.csts |= CSTS_CFS;
            }
        }
        st
    }

    /// Process a single admin command.
    ///
    /// Returns the status, the command-specific result, and the queue
    /// whose commands the completion must wait for: Delete Queue may
    /// only complete once the commands it took away have finished.
    fn process_admin_cmd(
        &self,
        st: &mut NvmeState,
        mem: &MemCtx,
        opcode: u8,
        nsid: u32,
        prp1: u64,
        prp2: u64,
        cdw10: u32,
        cdw11: u32,
    ) -> (u16, u32, Option<Fence>) {
        let qid = (cdw10 & 0xFFFF) as u16;
        let deleted = io_queue_index(qid).and_then(|idx| match opcode {
            ADMIN_OPC_DELETE_IO_SQ => st.io_sqs[idx]
                .as_ref()
                .map(|sq| Fence::Sq(idx, sq.instance)),
            ADMIN_OPC_DELETE_IO_CQ => st.io_cqs[idx]
                .as_ref()
                .map(|cq| Fence::Cq(qid, cq.instance)),
            _ => None,
        });
        let (status, cdw0) = match opcode {
            ADMIN_OPC_IDENTIFY => {
                self.admin_identify(st, mem, nsid, prp1, prp2, cdw10, cdw11)
            }
            ADMIN_OPC_CREATE_IO_CQ => {
                self.admin_create_io_cq(st, prp1, cdw10, cdw11)
            }
            ADMIN_OPC_CREATE_IO_SQ => {
                self.admin_create_io_sq(st, prp1, cdw10, cdw11)
            }
            ADMIN_OPC_DELETE_IO_SQ => self.admin_delete_io_sq(st, cdw10),
            ADMIN_OPC_DELETE_IO_CQ => self.admin_delete_io_cq(st, cdw10),
            ADMIN_OPC_GET_FEATURES => {
                Self::admin_get_features(st, cdw10, cdw11)
            }
            ADMIN_OPC_SET_FEATURES => {
                Self::admin_set_features(st, cdw10, cdw11)
            }
            ADMIN_OPC_ABORT => {
                // The command runs to its own completion. Bit 0 clear
                // would tell the driver that it was aborted.
                (SC_SUCCESS, ABORT_NOT_ABORTED)
            }
            ADMIN_OPC_GET_LOG_PAGE => {
                Self::admin_get_log_page(st, mem, prp1, prp2, cdw10)
            }
            ADMIN_OPC_DBBUF_CONFIG => {
                self.admin_dbbuf_config(st, mem, prp1, prp2)
            }
            // Only reached past the limit: run_admin holds the rest.
            ADMIN_OPC_ASYNC_EVENT_REQUEST => (SC_AER_LIMIT_EXCEEDED, 0),
            _ => (SC_INVALID_OPCODE | (SC_DNR), 0),
        };
        (status, cdw0, deleted.filter(|_| status == SC_SUCCESS))
    }

    /// Get Log Page.
    ///
    /// NUMD is 12 bits of dwords, NVMe 1.0e section 5.10. NVMe 1.2 adds
    /// NUMDU and a log page offset for a controller that sets LPA's
    /// extended data bit. This one leaves LPA zero, so a host asks for
    /// at most 4096 dwords at offset 0.
    fn admin_get_log_page(
        st: &NvmeState,
        mem: &MemCtx,
        prp1: u64,
        prp2: u64,
        cdw10: u32,
    ) -> (u16, u32) {
        let lid = (cdw10 & 0xFF) as u8;
        let dwords = ((cdw10 >> 16) & 0xFFF) as usize + 1;
        let Some(log) = build_log_page(lid, &st.ctrl_ident) else {
            return (SC_INVALID_LOG_PAGE | SC_DNR, 0);
        };

        // The host asks for whole dwords. Any part past the end of the
        // log reads as zero.
        let mut data = vec![0u8; dwords * 4];
        let from_log = data.len().min(log.len());
        data[..from_log].copy_from_slice(&log[..from_log]);

        if write_to_prp(mem, prp1, prp2, &data).is_err() {
            return (SC_DATA_XFER_ERROR, 0);
        }
        (SC_SUCCESS, 0)
    }

    /// Identify a namespace, controller, or namespace list.
    fn admin_identify(
        &self,
        st: &NvmeState,
        mem: &MemCtx,
        nsid: u32,
        prp1: u64,
        prp2: u64,
        cdw10: u32,
        cdw11: u32,
    ) -> (u16, u32) {
        let cns = (cdw10 & 0xFF) as u8;
        let mut list;
        let data: &[u8] = match cns {
            IDENTIFY_CNS_NAMESPACE => {
                if nsid != NSID_ONLY {
                    return (SC_INVALID_NS | SC_DNR, 0);
                }
                &st.ns_ident
            }
            IDENTIFY_CNS_CONTROLLER => &st.ctrl_ident,
            IDENTIFY_CNS_CS_CONTROLLER if (cdw11 >> 24) as u8 == CSI_NVM => {
                list = [0; IDENT_CTRL_SIZE];
                if let Some(limits) = self.config.dsm_limits() {
                    list[3] = limits.ranges;
                    list[4..8].copy_from_slice(
                        &limits.blocks_per_range.to_le_bytes(),
                    );
                    list[8..16].copy_from_slice(
                        &limits.blocks_per_command().to_le_bytes(),
                    );
                }
                &list
            }
            IDENTIFY_CNS_ACTIVE_NS_LIST => {
                if nsid >= NSID_RESERVED_MIN {
                    return (SC_INVALID_NS | SC_DNR, 0);
                }
                list = build_active_ns_list(nsid);
                &list
            }
            IDENTIFY_CNS_NS_DESC_LIST => {
                if nsid != NSID_ONLY {
                    return (SC_INVALID_NS | SC_DNR, 0);
                }
                list = build_ns_desc_list(&st.ns_ident);
                &list
            }
            _ => return (SC_INVALID_FIELD | SC_DNR, 0),
        };

        if write_to_prp(mem, prp1, prp2, data).is_err() {
            return (SC_DATA_XFER_ERROR, 0);
        }
        (SC_SUCCESS, 0)
    }

    /// Doorbell Buffer Config: the driver's shadow doorbell page and
    /// the EventIdx page.
    ///
    /// The driver has rung every queue by register until now, so its
    /// copy of each pointer starts from the one held here, and the
    /// EventIdx with it.
    fn admin_dbbuf_config(
        &self,
        st: &mut NvmeState,
        mem: &MemCtx,
        shadow: u64,
        eventidx: u64,
    ) -> (u16, u32) {
        let page_ok = |gpa: u64| {
            valid_queue_base(gpa)
                && DoorbellBuffers::writable(&self.physmap, gpa)
        };
        if shadow == eventidx || !page_ok(shadow) || !page_ok(eventidx) {
            return (SC_INVALID_FIELD | SC_DNR, 0);
        }
        // A driver that names pages a second time has its pointers in
        // the first ones, ahead of what was last read there.
        let (mut new_shadow, mut new_eventidx) = (true, true);
        let mut was = None;
        if let Some(old) = st.dbbuf.as_mut() {
            let (was_shadow, was_eventidx) = old.pages();
            new_shadow = was_shadow != shadow;
            new_eventidx = was_eventidx != eventidx;
            for (idx, sq) in st.io_sqs.iter_mut().enumerate() {
                let which = Pointer::SqTail(io_queue_id(idx));
                if let (Some(sq), Some(tail)) = (sq, old.driver(which)) {
                    sq.advance_tail(tail);
                }
            }
            for (idx, cq) in st.io_cqs.iter_mut().enumerate() {
                let which = Pointer::CqHead(io_queue_id(idx));
                if let (Some(cq), Some(head)) = (cq, old.driver(which)) {
                    cq.advance_head(head);
                }
            }
            was = Some(old.unwritten());
        }
        // The driver may be moving its pointers in a shadow page it
        // named before, and a value written back there could be an
        // older one.
        if new_shadow || new_eventidx {
            let pages = DoorbellBuffers::new(
                Arc::clone(&self.physmap),
                shadow,
                eventidx,
            );
            if let Err(status) =
                Self::start_buffers(st, pages, new_shadow, new_eventidx, was)
            {
                return (status, 0);
            }
        }
        // What the old pages held is acted on now: the driver sent no
        // doorbell write for it and may send none.
        for idx in 0..MAX_IO_QUEUES {
            let written = st.drain_held(mem, idx);
            self.held_written(st, written);
        }
        self.admit_all(st);
        (SC_SUCCESS, 0)
    }

    /// Put every queue's pointers in whichever of the two pages of
    /// `bufs` is new, and use `bufs` from here on.
    fn start_buffers(
        st: &mut NvmeState,
        mut bufs: DoorbellBuffers,
        new_shadow: bool,
        new_eventidx: bool,
        was: Option<Unwritten>,
    ) -> Result<(), u16> {
        for (which, at) in st.sq_tails().chain(st.cq_heads()) {
            if new_shadow && bufs.set_driver(which, at).is_err() {
                return Err(SC_INVALID_FIELD | SC_DNR);
            }
            if new_eventidx && bufs.set_eventidx(which, at).is_err() {
                return Err(SC_INVALID_FIELD | SC_DNR);
            }
        }
        if let Some(was) = was {
            bufs.named_after(&was, !new_shadow);
        }
        st.dbbuf = Some(bufs);
        Ok(())
    }

    /// Start a new queue's shadow pointer and EventIdx from zero. The
    /// slot may hold what a deleted queue left there.
    fn start_shadow(st: &mut NvmeState, which: Pointer) -> bool {
        let Some(bufs) = st.dbbuf.as_mut() else {
            return true;
        };
        bufs.set_driver(which, 0)
            .and_then(|()| bufs.set_eventidx(which, 0))
            .is_ok()
    }

    /// Create I/O Completion Queue.
    pub(super) fn admin_create_io_cq(
        &self,
        st: &mut NvmeState,
        prp1: u64,
        cdw10: u32,
        cdw11: u32,
    ) -> (u16, u32) {
        let qid = (cdw10 & 0xFFFF) as u16;
        let qsize = ((cdw10 >> 16) & 0xFFFF) + 1; // Convert 0-based to 1-based
        let iv = ((cdw11 >> 16) & 0xFFFF) as u16;
        let ien = (cdw11 & CQ_IEN) != 0;

        let Some(idx) = io_queue_index(qid) else {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        };
        if qid > st.num_io_cqs {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        }
        if qsize < 2 || qsize > u32::from(MAX_QUEUE_SIZE) {
            return (SC_INVALID_QUEUE_SIZE | SC_DNR, 0);
        }
        let qsize = qsize as u16;

        if st.io_cqs[idx].is_some() {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        }
        // A vector the table cannot hold would leave the driver polling
        // a queue that never raises.
        if iv >= NVME_MSIX_COUNT {
            return (SC_INVALID_INTR_VECTOR | SC_DNR, 0);
        }
        if !self.queue_base_ok(prp1, qsize.into(), CQE_SIZE) {
            return (SC_INVALID_FIELD | SC_DNR, 0);
        }
        if !Self::start_shadow(st, Pointer::CqHead(qid)) {
            return (SC_INTERNAL_ERROR, 0);
        }
        let instance = st.next_instance();
        st.set_cq(
            idx,
            Some(CompQueue {
                base: prp1,
                size: qsize,
                head: 0,
                tail: 0,
                phase: true,
                iv,
                ien,
                instance,
                held: VecDeque::new(),
            }),
        );

        (SC_SUCCESS, 0)
    }

    /// Create I/O Submission Queue.
    pub(super) fn admin_create_io_sq(
        &self,
        st: &mut NvmeState,
        prp1: u64,
        cdw10: u32,
        cdw11: u32,
    ) -> (u16, u32) {
        let qid = (cdw10 & 0xFFFF) as u16;
        let qsize = ((cdw10 >> 16) & 0xFFFF) + 1;
        let cq_id = ((cdw11 >> 16) & 0xFFFF) as u16;

        let Some(idx) = io_queue_index(qid) else {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        };
        if qid > st.num_io_sqs {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        }
        if qsize < 2 || qsize > u32::from(MAX_QUEUE_SIZE) {
            return (SC_INVALID_QUEUE_SIZE | SC_DNR, 0);
        }
        let qsize = qsize as u16;

        if st.io_sqs[idx].is_some() {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        }

        let Some(cq_idx) = io_queue_index(cq_id) else {
            return (SC_CQ_INVALID | SC_DNR, 0);
        };
        if st.io_cqs[cq_idx].is_none() {
            return (SC_CQ_INVALID | SC_DNR, 0);
        }

        if !self.queue_base_ok(prp1, qsize.into(), SQE_SIZE) {
            return (SC_INVALID_FIELD | SC_DNR, 0);
        }
        if !Self::start_shadow(st, Pointer::SqTail(qid)) {
            return (SC_INTERNAL_ERROR, 0);
        }
        let instance = st.next_instance();
        st.set_sq(
            idx,
            Some(SubQueue {
                base: prp1,
                size: qsize,
                head: 0,
                tail: 0,
                cq_id,
                instance,
            }),
        );

        (SC_SUCCESS, 0)
    }

    /// Delete I/O Submission Queue.
    fn admin_delete_io_sq(&self, st: &mut NvmeState, cdw10: u32) -> (u16, u32) {
        let qid = (cdw10 & 0xFFFF) as u16;
        let Some(idx) = io_queue_index(qid) else {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        };
        if st.io_sqs[idx].is_none() {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        }
        st.set_sq(idx, None);
        st.throttled &= !(1u16 << idx);
        (SC_SUCCESS, 0)
    }

    /// Delete I/O Completion Queue.
    fn admin_delete_io_cq(&self, st: &mut NvmeState, cdw10: u32) -> (u16, u32) {
        let qid = (cdw10 & 0xFFFF) as u16;
        let Some(idx) = io_queue_index(qid) else {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        };
        if st.io_cqs[idx].is_none() {
            return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
        }
        // A CQ that an SQ still names cannot be deleted.
        for sq in st.io_sqs.iter().flatten() {
            if sq.cq_id == qid {
                return (SC_INVALID_QUEUE_ID | SC_DNR, 0);
            }
        }
        st.set_cq(idx, None);
        (SC_SUCCESS, 0)
    }

    /// Get Features command.
    pub(super) fn admin_get_features(
        st: &NvmeState,
        cdw10: u32,
        cdw11: u32,
    ) -> (u16, u32) {
        let fid = (cdw10 & 0xFF) as u8;
        match fid {
            FEAT_NUM_QUEUES => {
                // CDW0 bits 31:16 = num CQs allocated (0-based)
                // CDW0 bits 15:0  = num SQs allocated (0-based)
                let sqs = u32::from(st.num_io_sqs.saturating_sub(1));
                let cqs = u32::from(st.num_io_cqs.saturating_sub(1));
                (SC_SUCCESS, sqs | (cqs << 16))
            }
            // With no cache to report, the feature is not there to get.
            FEAT_VOLATILE_WC if !st.volatile_write_cache => {
                (SC_INVALID_FIELD | SC_DNR, 0)
            }
            FEAT_VOLATILE_WC => (SC_SUCCESS, 1),
            FEAT_TEMP_THRESHOLD => temperature_threshold(cdw11),
            FEAT_ERROR_RECOVERY | FEAT_POWER_MGMT | FEAT_ARBITRATION
            | FEAT_INTR_COALESCING | FEAT_INTR_VECTOR_CFG
            | FEAT_WRITE_ATOMICITY | FEAT_ASYNC_EVENT_CFG => (SC_SUCCESS, 0),
            _ => (SC_INVALID_FIELD | SC_DNR, 0),
        }
    }

    /// Set Features command.
    pub(super) fn admin_set_features(
        st: &mut NvmeState,
        cdw10: u32,
        cdw11: u32,
    ) -> (u16, u32) {
        let fid = (cdw10 & 0xFF) as u8;
        match fid {
            FEAT_NUM_QUEUES => {
                // SQ and CQ counts, each 0-based, in CDW11
                let requested_sq = (cdw11 & 0xFFFF) + 1;
                let requested_cq = ((cdw11 >> 16) & 0xFFFF) + 1;
                let max = u32::from(st.max_io_queues);
                let alloc_sq = requested_sq.min(max);
                let alloc_cq = requested_cq.min(max);
                st.num_io_sqs = alloc_sq as u16;
                st.num_io_cqs = alloc_cq as u16;
                let result_sq = alloc_sq.saturating_sub(1);
                let result_cq = alloc_cq.saturating_sub(1);
                (SC_SUCCESS, result_sq | (result_cq << 16))
            }
            FEAT_VOLATILE_WC if !st.volatile_write_cache => {
                (SC_INVALID_FIELD | SC_DNR, 0)
            }
            // The cache cannot be turned off here. A guest told that it
            // was would stop sending flushes and take each completed
            // write as durable.
            FEAT_VOLATILE_WC if cdw11 & 1 == 0 => {
                (SC_FEATURE_NOT_CHANGEABLE | SC_DNR, 0)
            }
            FEAT_VOLATILE_WC => (SC_SUCCESS, 0),
            // Accepted and not kept. Each tunes work this controller
            // does not do, and Get Features goes on giving its default.
            FEAT_TEMP_THRESHOLD | FEAT_ERROR_RECOVERY | FEAT_POWER_MGMT
            | FEAT_ARBITRATION | FEAT_INTR_COALESCING
            | FEAT_INTR_VECTOR_CFG | FEAT_WRITE_ATOMICITY
            | FEAT_ASYNC_EVENT_CFG => (SC_SUCCESS, 0),
            _ => (SC_INVALID_FIELD | SC_DNR, 0),
        }
    }
}

/// Get Features Temperature Threshold. The composite temperature is
/// the one sensor; its over threshold is the WCTEMP Identify reports,
/// and its under threshold 0 K. Set Features is accepted and not kept.
fn temperature_threshold(cdw11: u32) -> (u16, u32) {
    let tmpsel = (cdw11 >> 16) & 0xF;
    let thsel = (cdw11 >> 20) & 0x3;
    match (tmpsel, thsel) {
        (0, 0) => (SC_SUCCESS, u32::from(TEMP_THRESHOLD_K)),
        (0, 1) => (SC_SUCCESS, 0),
        _ => (SC_INVALID_FIELD | SC_DNR, 0),
    }
}
