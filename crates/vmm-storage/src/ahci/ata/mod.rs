// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! ATA disk attached to port zero. Only one command owns the backend.
//! Stopping the port revokes guest memory access immediately. The next
//! command waits for the old syscall to return, even across resets.

mod command;
mod identify;
#[cfg(test)]
mod tests;
mod worker;

use super::{
    bits::*,
    decode::{parse_prdt_limit, CmdHdr, Prd},
    AhciCtrl, AhciState, Media,
};
use command::{Command, MAX_TRANSFER, SECTOR};
use std::io;
use std::path::Path;
use std::sync::{mpsc, Arc};
use vmm_core::{mem::PhysMap, mmio::MmioBus};
use vmm_devices::blkdev::{bhyve_serial, BackingDisk, DiskOptions, DiskSync};
use vmm_devices::pci::IntrPin;
use vmm_devices::quiesce::QuiesceGate;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Transfer {
    Idle,
    Active,
    Cancelled,
}

pub(super) struct Disk {
    pub(super) store: Arc<DiskSync>,
    pub(super) gate: QuiesceGate,
    serial: [u8; 20],
    sectors: u64,
    read_only: bool,
    tx: mpsc::SyncSender<Option<Request>>,
    #[cfg(test)]
    park: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
}

struct Request {
    slot: usize,
    fis: [u8; FIS_D2H_LEN],
    op: Command,
    prds: Vec<Prd>,
    cache: bool,
}

impl Disk {
    pub(super) fn stop(&self) {
        let _ = self.tx.try_send(None);
    }
}

impl AhciCtrl {
    /// Open a bhyve-compatible ATA disk. Each PCI function has one
    /// non-queued port and one worker. Migration is unsupported.
    pub fn open_disk(
        path: &Path,
        read_only: bool,
        physmap: Arc<PhysMap>,
        bus_mmio: Arc<MmioBus>,
        intr_pin: Option<Arc<dyn IntrPin>>,
        log: slog::Logger,
    ) -> io::Result<Arc<Self>> {
        let backing = BackingDisk::open(
            path,
            DiskOptions {
                read_only,
                nodelete: true,
            },
            &log,
        )?;
        let bytes = backing.capacity();
        if !bytes.is_multiple_of(SECTOR)
            || !(1..(1u64 << 48)).contains(&(bytes / SECTOR))
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,"ahci-hd requires whole 512-byte sectors and a nonzero 48-bit sector count"));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let disk = Disk {
            store: backing
                .get()
                .cloned()
                .ok_or_else(|| io::Error::other("AHCI disk is detached"))?,
            // Only an active request counts toward drain, never the
            // receiver sleeping between commands.
            gate: QuiesceGate::new(0),
            serial: bhyve_serial(path),
            sectors: bytes / SECTOR,
            read_only,
            tx,
            #[cfg(test)]
            park: std::sync::Mutex::new(None),
        };
        let ctrl = Self::controller(
            Media::Disk(Box::new(disk)),
            physmap,
            bus_mmio,
            intr_pin,
            log,
        );
        worker::spawn(Arc::downgrade(&ctrl), rx)?;
        Ok(ctrl)
    }

    pub(super) fn disk_idle(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|s| s.transfer == Transfer::Idle)
    }

    pub(super) fn kick_disk(&self) {
        let needs =
            self.handle_port(&mut self.state.lock().expect("ahci: state lock"));
        if needs {
            self.refresh_intr();
        }
    }

    fn disk_prds(
        &self,
        table: &[u8],
        hdr: CmdHdr,
        op: Command,
    ) -> Result<Vec<Prd>, u32> {
        if hdr.write != matches!(op, Command::Write(_))
            || hdr.atapi
            || hdr.cfl_dwords != 5
        {
            return Err(TFD_ABORT);
        }
        let prds = parse_prdt_limit(table, hdr.prdtl, MAX_TRANSFER)
            .map_err(|_| TFD_ABORT)?;
        let mut remaining = op.bytes();
        for p in &prds {
            remaining =
                remaining.checked_sub(u64::from(p.len)).ok_or(TFD_ABORT)?;
            self.physmap
                .lookup(p.dba, p.len as usize)
                .ok_or(TFD_ABORT)?;
        }
        if remaining != 0 {
            return Err(TFD_ABORT);
        }
        Ok(prds)
    }

    pub(super) fn issue_disk(
        &self,
        st: &mut AhciState,
        d: &Disk,
        slot: usize,
        mut fis: [u8; FIS_D2H_LEN],
        table: &[u8],
        hdr: CmdHdr,
    ) -> bool {
        let op = match Command::decode(&fis, d.sectors) {
            Ok(op) => op,
            Err(tfd) => return self.complete(st, slot, &fis, tfd),
        };
        let Ok(prds) = self.disk_prds(table, hdr, op) else {
            return self.complete(st, slot, &fis, TFD_ABORT);
        };
        match op {
            Command::Identify => {
                let page =
                    identify::identify(&d.serial, d.sectors, st.mode, st.cache);
                if self.scatter_to_prdt(&prds, &page) != Some(page.len())
                    || !self.write_prdbc(st, slot, page.len() as u32)
                {
                    return self.complete(st, slot, &fis, TFD_ABORT);
                }
                self.pio_setup(st, &fis, true);
            }
            Command::Power => fis[12] = 0xff,
            Command::Idle => {}
            Command::TransferMode(mode) => st.mode = mode,
            Command::Cache(true) => st.cache = true,
            Command::Write(_) if d.read_only => {
                return self.complete(st, slot, &fis, TFD_ABORT)
            }
            _ => {
                let request = Request {
                    slot,
                    fis,
                    op,
                    prds,
                    cache: st.cache,
                };
                if d.tx.try_send(Some(request)).is_err() {
                    return self.complete(st, slot, &fis, TFD_ABORT);
                }
                st.transfer = Transfer::Active;
                st.port.tfd = ATA_S_BUSY;
                return false;
            }
        }
        self.complete(st, slot, &fis, TFD_OK)
    }

    fn pio_setup(&self, st: &mut AhciState, fis: &[u8; 20], read: bool) {
        let mut setup = super::port::build_piosetup_fis();
        setup[1] = if read { 0x20 } else { 0 };
        setup[2] = (TFD_OK | ATA_S_DRQ) as u8;
        setup[4..14].copy_from_slice(&fis[4..14]);
        setup[15] = TFD_OK as u8;
        setup[16..18].copy_from_slice(&(SECTOR as u16).to_le_bytes());
        self.write_fis(st, FIS_OFF_PSFIS, &setup);
    }
}
