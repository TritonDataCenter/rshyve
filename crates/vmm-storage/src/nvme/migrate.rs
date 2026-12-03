// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Controller state a live migration carries.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use vmm_devices::lifecycle::{
    DeviceMigrateState, DeviceStateError, NvmeMigrateBackend, NvmeMigrateCq,
    NvmeMigrateCqe, NvmeMigrateDoorbellBuffers, NvmeMigrateIdentity,
    NvmeMigrateNamespace, NvmeMigrateQueueCounts, NvmeMigrateSq,
    NvmeMigrateState,
};
use vmm_devices::pci::device::replay_migrate_pci_state;
use vmm_devices::pci::msix::MsixImportError;
use vmm_devices::Lifecycle;

use super::bits::*;
use super::cq::{Cqe, Held};
use super::dbbuf::{DoorbellBuffers, Pointer};
use super::queues::{
    io_queue_id, io_queue_index, CompQueue, NvmeState, SubQueue,
};
use super::NvmeController;

/// One bit for each queue ID among `made` whose driver has yet to
/// write its shadow entry.
fn by_register(
    bufs: &DoorbellBuffers,
    made: impl Iterator<Item = Pointer>,
) -> u16 {
    made.filter(|which| bufs.by_register(*which))
        .fold(0, |bits, which| bits | (1 << which.qid()))
}

impl NvmeController {
    /// Drains first: a command in a backend has left its SQ and has no
    /// CQE yet, so a payload taken around it would lose it.
    pub(super) fn export_state(
        &self,
    ) -> Result<Option<DeviceMigrateState>, DeviceStateError> {
        // Refused whether or not the guest enabled the controller: the
        // source would still hold the attachment.
        if let Some(why) = self.migration_blocker() {
            return Err(DeviceStateError::Export(why));
        }
        let st = self.lock();
        let (mut st, drained) = self.drain_all(st, self.fences.reset);
        let state = if drained {
            Ok(self.snapshot(&st))
        } else {
            Err(DeviceStateError::Export(format!(
                "{} commands still in flight",
                st.in_flight()
            )))
        };
        self.reopen(&mut st);
        state
    }

    /// A disabled controller has no queues, but still carries its
    /// identity: a driver resetting it has already read Identify.
    fn snapshot(&self, st: &NvmeState) -> Option<DeviceMigrateState> {
        let wire_sq = |sq: &SubQueue| NvmeMigrateSq {
            base: sq.base,
            size: sq.size,
            head: sq.head,
            tail: sq.tail,
            cq_id: sq.cq_id,
        };
        let wire_cq = |cq: &CompQueue| NvmeMigrateCq {
            base: cq.base,
            size: cq.size,
            head: cq.head,
            tail: cq.tail,
            phase: cq.phase,
            iv: cq.iv,
            ien: cq.ien,
            held: cq
                .held
                .iter()
                .map(|held| NvmeMigrateCqe {
                    sqid: held.cqe.sqid,
                    cid: held.cqe.cid,
                    status: held.cqe.status,
                    cdw0: held.cqe.cdw0,
                })
                .collect(),
        };

        slog::info!(self.log, "nvme: exporting controller state";
            "cc" => format!("{:#x}", st.cc),
            "csts" => format!("{:#x}", st.csts),
            "aqa" => format!("{:#x}", st.aqa),
            "io_sqs" => st.num_io_sqs,
            "io_cqs" => st.num_io_cqs,
            "msix_enabled" => self.msix.is_enabled());

        Some(DeviceMigrateState::Nvme(NvmeMigrateState {
            cc: st.cc,
            csts: st.csts,
            aqa: st.aqa,
            asq_base: st.asq_base,
            acq_base: st.acq_base,
            admin_sq: st.admin_sq.as_ref().map(wire_sq),
            admin_cq: st.admin_cq.as_ref().map(wire_cq),
            io_sqs: st
                .io_sqs
                .iter()
                .map(|sq| sq.as_ref().map(wire_sq))
                .collect(),
            io_cqs: st
                .io_cqs
                .iter()
                .map(|cq| cq.as_ref().map(wire_cq))
                .collect(),
            num_io_queues: st.num_io_sqs.max(st.num_io_cqs),
            io_queue_counts: Some(NvmeMigrateQueueCounts {
                sqs: st.num_io_sqs,
                cqs: st.num_io_cqs,
            }),
            pci: self.pci_state.lock().expect("pci lock").migrate_state(),
            msix: self.msix.export_state(),
            namespace: Some(self.namespace()),
            backend: Some(self.backend.identity()),
            identity: Some(identity_reported(st)),
            aers_held: st.aers_held,
            doorbell_buffers: st.dbbuf.as_ref().map(|bufs| {
                let (shadow, eventidx) = bufs.pages();
                let sqs = st.io_sqs.iter().enumerate();
                let cqs = st.io_cqs.iter().enumerate();
                NvmeMigrateDoorbellBuffers {
                    shadow,
                    eventidx,
                    sq_by_register: by_register(
                        bufs,
                        sqs.filter(|(_, sq)| sq.is_some())
                            .map(|(idx, _)| Pointer::SqTail(io_queue_id(idx))),
                    ),
                    cq_by_register: by_register(
                        bufs,
                        cqs.filter(|(_, cq)| cq.is_some())
                            .map(|(idx, _)| Pointer::CqHead(io_queue_id(idx))),
                    ),
                }
            }),
        }))
    }

    pub(super) fn restore_state(
        &self,
        state: &DeviceMigrateState,
    ) -> Result<(), DeviceStateError> {
        let DeviceMigrateState::Nvme(mig) = state else {
            return Err(DeviceStateError::WrongKind {
                want: vmm_devices::lifecycle::NVME_KIND,
                got: state.kind(),
            });
        };
        // Every field is checked before any of it is applied. The
        // doorbell handlers divide by a queue size and index a ring by
        // head and tail, so a payload the checks let through would
        // abort the VMM on the guest's first doorbell write.
        check_nvme_state(mig)?;
        self.msix
            .check_import_state(&mig.msix)
            .map_err(msix_error)?;
        if let Some(why) = self.migration_blocker() {
            return Err(DeviceStateError::Invalid(why));
        }
        let source = mig.backend.clone().unwrap_or(NvmeMigrateBackend::File);
        let local = self.backend.identity();
        if source != local {
            return Err(DeviceStateError::invalid(format!(
                "the source disk is on {source}, this one on {local}",
            )));
        }
        let local = self.namespace();
        // A v2 source carried no capacity or write protection, so only
        // its one shape can be checked.
        let source = mig.namespace.unwrap_or(NvmeMigrateNamespace {
            block_size: 512,
            volatile_write_cache: true,
            ..local
        });
        if source != local {
            return Err(DeviceStateError::invalid(format!(
                "the source namespace is {source:?}, this one {local:?}",
            )));
        }
        // A v13 or older source reported NVMe 1.0 and no namespace IDs.
        let Some(identity) = &mig.identity else {
            return Err(DeviceStateError::invalid(
                "the source carries no controller identity, so its guest \
                 saw another one",
            ));
        };
        check_identity(identity)?;
        if let Some(bufs) = &mig.doorbell_buffers {
            for gpa in [bufs.shadow, bufs.eventidx] {
                if !DoorbellBuffers::writable(&self.physmap, gpa) {
                    return Err(DeviceStateError::invalid(format!(
                        "the doorbell buffer page {gpa:#x} is not \
                         writable guest memory",
                    )));
                }
            }
        }
        // A held completion keeps its command's tag, and this backend
        // has only so many per queue.
        let held = held_per_sq(mig);
        if let Some(sqid) = held
            .iter()
            .skip(1)
            .position(|&n| n > usize::from(self.depth))
        {
            return Err(DeviceStateError::invalid(format!(
                "SQ {} holds more completions than its depth {}",
                sqid + 1,
                self.depth,
            )));
        }

        // Checked and applied under one hold, so no command is admitted
        // between the two.
        let mut st = self.lock();
        let (sqs, cqs) = granted_counts(mig);
        if sqs.max(cqs) > st.max_io_queues {
            return Err(DeviceStateError::invalid(format!(
                "{sqs} SQs and {cqs} CQs are past the {} this backend serves",
                st.max_io_queues,
            )));
        }
        // Their completions would be matched against queues the import
        // is about to replace.
        if st.in_flight() > 0 {
            return Err(DeviceStateError::invalid(
                "the controller has commands in flight",
            ));
        }

        slog::info!(self.log, "nvme: restoring controller state";
            "cc" => format!("{:#x}", mig.cc),
            "csts" => format!("{:#x}", mig.csts),
            "aqa" => format!("{:#x}", mig.aqa),
            "io_sqs" => sqs,
            "io_cqs" => cqs);

        // The guest named its disk after what the source reported, which
        // this controller now reports until the next cold boot.
        adopt_identity(&mut st, identity);
        st.cc = mig.cc;
        st.csts = mig.csts;
        st.aqa = mig.aqa;
        st.asq_base = mig.asq_base;
        st.acq_base = mig.acq_base;
        st.num_io_sqs = sqs;
        st.num_io_cqs = cqs;

        // One fresh instance for every imported queue: nothing from
        // before the import may complete into one.
        let instance = st.next_instance();

        let live_sq = |sq: &NvmeMigrateSq| SubQueue {
            base: sq.base,
            size: sq.size,
            head: sq.head,
            tail: sq.tail,
            cq_id: sq.cq_id,
            instance,
        };
        let live_cq = |cq: &NvmeMigrateCq| CompQueue {
            base: cq.base,
            size: cq.size,
            head: cq.head,
            tail: cq.tail,
            phase: cq.phase,
            iv: cq.iv,
            ien: cq.ien,
            instance,
            held: VecDeque::new(),
        };

        st.retire_queues();
        st.admin_sq = mig.admin_sq.as_ref().map(live_sq);
        st.admin_cq = mig.admin_cq.as_ref().map(live_cq);
        for (idx, wire) in mig.io_sqs.iter().enumerate() {
            st.set_sq(idx, wire.as_ref().map(live_sq));
        }
        for (idx, wire) in mig.io_cqs.iter().enumerate() {
            st.set_cq(idx, wire.as_ref().map(live_cq));
        }
        self.restore_held(&mut st, mig);
        st.aers_held = mig.aers_held;
        st.dbbuf = mig.doorbell_buffers.map(|wire| {
            let mut bufs = DoorbellBuffers::new(
                Arc::clone(&self.physmap),
                wire.shadow,
                wire.eventidx,
            );
            // A driver that had yet to write an entry still tells of
            // that pointer by register, and the entry holds it.
            for (idx, sq) in st.io_sqs.iter().enumerate() {
                let qid = io_queue_id(idx);
                if let Some(sq) = sq {
                    if wire.sq_by_register & (1 << qid) != 0 {
                        bufs.follow_by_register(Pointer::SqTail(qid), sq.tail);
                    }
                }
            }
            for (idx, cq) in st.io_cqs.iter().enumerate() {
                let qid = io_queue_id(idx);
                if let Some(cq) = cq {
                    if wire.cq_by_register & (1 << qid) != 0 {
                        bufs.follow_by_register(Pointer::CqHead(qid), cq.head);
                    }
                }
            }
            bufs
        });
        // Nothing runs before the source has committed to never running
        // the guest again: the two would share the disk. Resume opens
        // admission and takes the commands the guest left queued.
        st.admission.paused = true;
        self.counts.paused.store(true, Ordering::Release);
        drop(st);

        // After the checks, so a refused payload changes nothing.
        let bar_writes = self
            .pci_state
            .lock()
            .expect("pci lock")
            .bar_replay_writes(&mig.pci.bar_addrs);
        replay_migrate_pci_state(self, &bar_writes, &mig.pci);

        self.msix.import_state(&mig.msix).map_err(msix_error)
    }
}

fn msix_error(error: MsixImportError) -> DeviceStateError {
    DeviceStateError::invalid(format!("MSI-X table: {error}"))
}

impl NvmeController {
    fn namespace(&self) -> NvmeMigrateNamespace {
        NvmeMigrateNamespace {
            block_size: self.geometry.block_size,
            volatile_write_cache: self.config.volatile_write_cache,
            total_blocks: self.geometry.total_blocks,
            read_only: self.read_only,
        }
    }

    /// Put back the completions the source was holding, each with a free
    /// tag in its SQ. The payload passed its checks.
    fn restore_held(&self, st: &mut NvmeState, mig: &NvmeMigrateState) {
        for (cq_id, wire) in wire_cqs(mig) {
            for held in &wire.held {
                let tag = io_queue_index(held.sqid)
                    .and_then(|idx| st.inflight[idx].reserve_held(self.depth));
                let cq = match io_queue_index(cq_id) {
                    None => st.admin_cq.as_mut(),
                    Some(idx) => st.io_cqs[idx].as_mut(),
                };
                if let Some(cq) = cq {
                    cq.held.push_back(Held {
                        cqe: Cqe {
                            cdw0: held.cdw0,
                            sqid: held.sqid,
                            cid: held.cid,
                            status: held.status,
                        },
                        tag,
                    });
                }
            }
        }
    }
}

/// What the controller reports in Identify, read from the pages the
/// guest reads.
fn identity_reported(st: &NvmeState) -> NvmeMigrateIdentity {
    let ascii = |range| {
        String::from_utf8_lossy(&st.ctrl_ident[range])
            .trim_end_matches(' ')
            .to_string()
    };
    let ctrl = &st.ctrl_ident;
    NvmeMigrateIdentity {
        version: u32::from_le_bytes(
            ctrl[IDENT_CTRL_VER].try_into().expect("4 bytes"),
        ),
        serial: ctrl[IDENT_CTRL_SN].to_vec(),
        model: ascii(IDENT_CTRL_MN),
        firmware: ascii(IDENT_CTRL_FR),
        cntlid: u16::from_le_bytes(
            ctrl[IDENT_CTRL_CNTLID].try_into().expect("2 bytes"),
        ),
        nguid: st.ns_ident[IDENT_NS_NGUID].try_into().expect("16 bytes"),
        eui64: st.ns_ident[IDENT_NS_EUI64].try_into().expect("8 bytes"),
        subnqn: ctrl[IDENT_CTRL_SUBNQN].to_vec(),
    }
}

/// Refuse an identity this controller cannot report: another NVMe
/// version, which the VS register is fixed at, or a field longer than
/// the page holds.
fn check_identity(id: &NvmeMigrateIdentity) -> Result<(), DeviceStateError> {
    if id.version != NVME_VS_1_4 {
        return Err(DeviceStateError::invalid(format!(
            "the source reported NVMe version {:#x}, and this controller \
             reports only 1.4",
            id.version,
        )));
    }
    let fields = [
        ("serial", id.serial.len(), IDENT_CTRL_SN.len(), true),
        ("model", id.model.len(), IDENT_CTRL_MN.len(), false),
        (
            "firmware revision",
            id.firmware.len(),
            IDENT_CTRL_FR.len(),
            false,
        ),
        ("SUBNQN", id.subnqn.len(), IDENT_CTRL_SUBNQN.len(), true),
    ];
    for (what, len, field, whole) in fields {
        if len > field || (whole && len != field) {
            return Err(DeviceStateError::invalid(format!(
                "the source's {what} is {len} bytes, and its field {field}",
            )));
        }
    }
    Ok(())
}

/// Write a checked identity into the pages Identify answers from.
fn adopt_identity(st: &mut NvmeState, id: &NvmeMigrateIdentity) {
    let ctrl = &mut st.ctrl_ident;
    ctrl[IDENT_CTRL_SN].copy_from_slice(&id.serial);
    for (range, text) in
        [(IDENT_CTRL_MN, &id.model), (IDENT_CTRL_FR, &id.firmware)]
    {
        let field = &mut ctrl[range];
        field.fill(b' ');
        field[..text.len()].copy_from_slice(text.as_bytes());
    }
    ctrl[IDENT_CTRL_CNTLID].copy_from_slice(&id.cntlid.to_le_bytes());
    ctrl[IDENT_CTRL_SUBNQN].copy_from_slice(&id.subnqn);
    st.ns_ident[IDENT_NS_NGUID].copy_from_slice(&id.nguid);
    st.ns_ident[IDENT_NS_EUI64].copy_from_slice(&id.eui64);
}

/// Every CQ in a payload with its queue id, the admin CQ first.
fn wire_cqs(
    mig: &NvmeMigrateState,
) -> impl Iterator<Item = (u16, &NvmeMigrateCq)> {
    let admin = mig.admin_cq.as_ref().map(|cq| (ADMIN_QUEUE_ID, cq));
    let io =
        mig.io_cqs.iter().enumerate().filter_map(|(idx, cq)| {
            cq.as_ref().map(|cq| (io_queue_id(idx), cq))
        });
    admin.into_iter().chain(io)
}

/// Held completions per SQ id, the admin SQ at 0. An id past the last
/// I/O queue is counted nowhere; [`check_held`] refuses it.
fn held_per_sq(mig: &NvmeMigrateState) -> [usize; MAX_IO_QUEUES + 1] {
    let mut count = [0usize; MAX_IO_QUEUES + 1];
    for (_, cq) in wire_cqs(mig) {
        for held in &cq.held {
            if let Some(n) = count.get_mut(usize::from(held.sqid)) {
                *n += 1;
            }
        }
    }
    count
}

/// Each held completion names an SQ that posts to its CQ, and has a
/// status a CQE can carry beside the phase bit.
fn check_held(mig: &NvmeMigrateState) -> Result<(), DeviceStateError> {
    let posts_to = |sqid: u16, cq_id: u16| -> bool {
        if sqid == ADMIN_QUEUE_ID {
            return cq_id == ADMIN_QUEUE_ID && mig.admin_sq.is_some();
        }
        io_queue_index(sqid)
            .and_then(|idx| mig.io_sqs.get(idx))
            .and_then(Option::as_ref)
            .is_some_and(|sq| sq.cq_id == cq_id)
    };
    for (cq_id, cq) in wire_cqs(mig) {
        for held in &cq.held {
            if !posts_to(held.sqid, cq_id) {
                return Err(DeviceStateError::invalid(format!(
                    "CQ {cq_id} holds a completion for SQ {}, which does \
                     not post to it",
                    held.sqid,
                )));
            }
            if held.status > CQE_STATUS_MAX {
                return Err(DeviceStateError::invalid(format!(
                    "held status {:#x} does not fit a CQE",
                    held.status,
                )));
            }
        }
    }
    if held_per_sq(mig)
        .iter()
        .any(|&n| n > usize::from(MAX_QUEUE_SIZE))
    {
        return Err(DeviceStateError::invalid(format!(
            "an SQ holds more than {MAX_QUEUE_SIZE} completions",
        )));
    }
    Ok(())
}

/// Everything a controller payload must satisfy before any of it is
/// applied, matching what the guest-facing create-queue commands
/// enforce.
pub(super) fn check_nvme_state(
    mig: &NvmeMigrateState,
) -> Result<(), DeviceStateError> {
    use super::queues::valid_queue_base;

    fn check_size(what: &str, size: u16) -> Result<(), DeviceStateError> {
        // The doorbell handlers take `% size`, so 0 divides by zero and
        // aborts a VMM built with panic = "abort".
        if !(2..=MAX_QUEUE_SIZE).contains(&size) {
            return Err(DeviceStateError::invalid(format!(
                "{what} size {size} is outside 2..={MAX_QUEUE_SIZE}",
            )));
        }
        Ok(())
    }

    fn check_cursors(
        what: &str,
        size: u16,
        head: u16,
        tail: u16,
    ) -> Result<(), DeviceStateError> {
        if head >= size || tail >= size {
            return Err(DeviceStateError::invalid(format!(
                "{what} head {head} / tail {tail} outside a {size}-entry ring",
            )));
        }
        Ok(())
    }

    fn check_base(what: &str, base: u64) -> Result<(), DeviceStateError> {
        if !valid_queue_base(base) {
            return Err(DeviceStateError::invalid(format!(
                "{what} base {base:#x} is zero or not page-aligned",
            )));
        }
        Ok(())
    }

    fn check_vector(what: &str, iv: u16) -> Result<(), DeviceStateError> {
        // `MsixTable::fire` drops a vector the table does not hold, so
        // the queue would never raise and its I/O would hang. Create
        // I/O Completion Queue refuses the same value.
        if iv >= NVME_MSIX_COUNT {
            return Err(DeviceStateError::invalid(format!(
                "{what} interrupt vector {iv} is outside \
                 0..{NVME_MSIX_COUNT}",
            )));
        }
        Ok(())
    }

    let check_cq =
        |what: &str, cq: &NvmeMigrateCq| -> Result<(), DeviceStateError> {
            check_size(what, cq.size)?;
            check_cursors(what, cq.size, cq.head, cq.tail)?;
            check_vector(what, cq.iv)?;
            check_base(what, cq.base)
        };

    if let Some(bufs) = &mig.doorbell_buffers {
        check_base("the shadow doorbell page", bufs.shadow)?;
        check_base("the EventIdx page", bufs.eventidx)?;
        if bufs.shadow == bufs.eventidx {
            return Err(DeviceStateError::invalid(
                "the shadow doorbell page is also the EventIdx page",
            ));
        }
        if mig.admin_sq.is_none() {
            return Err(DeviceStateError::invalid(
                "doorbell buffer pages with no admin SQ to have named \
                 them on",
            ));
        }
    }

    if !(1..=MAX_IO_QUEUES as u16).contains(&mig.num_io_queues) {
        return Err(DeviceStateError::invalid(format!(
            "num_io_queues {} is outside 1..={MAX_IO_QUEUES}",
            mig.num_io_queues,
        )));
    }
    if mig.io_sqs.len() > MAX_IO_QUEUES || mig.io_cqs.len() > MAX_IO_QUEUES {
        return Err(DeviceStateError::invalid(format!(
            "payload carries {} SQs and {} CQs, this controller has \
             {MAX_IO_QUEUES} of each",
            mig.io_sqs.len(),
            mig.io_cqs.len(),
        )));
    }

    // Create I/O Queue refuses an id past the count Set Features
    // granted, so no payload from a real source carries one.
    fn used<T>(slots: &[Option<T>]) -> usize {
        slots.iter().rposition(Option::is_some).map_or(0, |i| i + 1)
    }
    let (sqs, cqs) = granted_counts(mig);
    for (what, count) in [("SQ", sqs), ("CQ", cqs)] {
        if !(1..=MAX_IO_QUEUES as u16).contains(&count) {
            return Err(DeviceStateError::invalid(format!(
                "the {what} count {count} is outside 1..={MAX_IO_QUEUES}",
            )));
        }
    }
    if used(&mig.io_sqs) > usize::from(sqs)
        || used(&mig.io_cqs) > usize::from(cqs)
    {
        return Err(DeviceStateError::invalid(format!(
            "a queue id is past the {sqs} SQs and {cqs} CQs granted",
        )));
    }

    if let Some(cq) = &mig.admin_cq {
        check_cq("admin CQ", cq)?;
    }
    for (idx, cq) in mig.io_cqs.iter().enumerate() {
        if let Some(cq) = cq {
            check_cq(&format!("IO CQ {}", idx + 1), cq)?;
        }
    }

    // A submission queue names the completion queue its results go to.
    // An SQ whose CQ does not exist would post completions through a
    // `None` slot, or into another queue's ring.
    let cq_exists = |cq_id: u16| -> bool {
        if cq_id == 0 {
            return mig.admin_cq.is_some();
        }
        io_queue_index(cq_id)
            .and_then(|idx| mig.io_cqs.get(idx))
            .is_some_and(|slot| slot.is_some())
    };
    // The admin SQ posts to the admin CQ and an I/O SQ to an I/O CQ:
    // Create I/O SQ refuses CQ 0, and an I/O completion in the admin
    // ring would be read as an admin one.
    let check_sq = |what: &str,
                    sq: &NvmeMigrateSq,
                    admin: bool|
     -> Result<(), DeviceStateError> {
        check_size(what, sq.size)?;
        check_cursors(what, sq.size, sq.head, sq.tail)?;
        check_base(what, sq.base)?;
        if (sq.cq_id == ADMIN_QUEUE_ID) != admin {
            return Err(DeviceStateError::invalid(format!(
                "{what} posts to CQ {}, a queue of the other kind",
                sq.cq_id,
            )));
        }
        if !cq_exists(sq.cq_id) {
            return Err(DeviceStateError::invalid(format!(
                "{what} posts to CQ {}, which the payload does not create",
                sq.cq_id,
            )));
        }
        Ok(())
    };

    if let Some(sq) = &mig.admin_sq {
        check_sq("admin SQ", sq, true)?;
    }
    for (idx, sq) in mig.io_sqs.iter().enumerate() {
        if let Some(sq) = sq {
            check_sq(&format!("IO SQ {}", idx + 1), sq, false)?;
        }
    }
    check_held(mig)?;
    check_aers(mig)
}

/// No more held AERs than AERL lets a driver send, and none without an
/// admin queue to have sent them on.
fn check_aers(mig: &NvmeMigrateState) -> Result<(), DeviceStateError> {
    let limit = AER_LIMIT + 1;
    if mig.aers_held > limit {
        return Err(DeviceStateError::invalid(format!(
            "{} held AERs, the limit is {limit}",
            mig.aers_held,
        )));
    }
    if mig.aers_held > 0 && mig.admin_sq.is_none() {
        return Err(DeviceStateError::invalid(
            "held AERs with no admin SQ to have sent them",
        ));
    }
    Ok(())
}

/// The granted (SQ, CQ) counts. A source without separate counts kept
/// one for both.
fn granted_counts(mig: &NvmeMigrateState) -> (u16, u16) {
    mig.io_queue_counts
        .map_or((mig.num_io_queues, mig.num_io_queues), |c| (c.sqs, c.cqs))
}
