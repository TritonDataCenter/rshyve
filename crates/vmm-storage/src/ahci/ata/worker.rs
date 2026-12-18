// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Guest copies share the port lock with reset. No guest mapping or
//! controller lock is held across a host storage syscall.
use super::*;
use std::os::unix::fs::FileExt;
use std::sync::Weak;

pub(super) fn spawn(
    owner: Weak<AhciCtrl>,
    rx: mpsc::Receiver<Option<Request>>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("ahci-hd".into())
        .spawn(move || {
            let mut buf = Vec::new();
            while let Ok(Some(req)) = rx.recv() {
                let Some(ctrl) = owner.upgrade() else { break };
                let Media::Disk(d) = &ctrl.media else { break };
                #[cfg(test)]
                if let Some(rx) = d.park.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                let result = req.run(&ctrl, d, &mut buf);
                ctrl.finish_disk(req, result);
            }
        })?;
    Ok(())
}

impl Request {
    fn run(
        &self,
        ctrl: &AhciCtrl,
        d: &Disk,
        buf: &mut Vec<u8>,
    ) -> io::Result<()> {
        let range = match self.op {
            Command::Flush | Command::Cache(false) => return d.store.sync(),
            Command::Read(r) | Command::Write(r) | Command::Verify(r) => r,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        let write = matches!(self.op, Command::Write(_));
        let verify = matches!(self.op, Command::Verify(_));
        let mut offset = range.offset();
        let mut cursor = Cursor {
            entries: &self.prds,
            used: 0,
        };
        while offset < range.end() {
            let len = (range.end() - offset).min(128 * 1024) as usize;
            buf.resize(len, 0);
            if write {
                cursor.copy(ctrl, buf, true)?;
                d.store.file().write_all_at(buf, offset)?;
            } else {
                d.store.file().read_exact_at(buf, offset)?;
                if !verify {
                    cursor.copy(ctrl, buf, false)?;
                }
            }
            offset += len as u64;
        }
        if write && !self.cache {
            d.store.sync()?;
        }
        Ok(())
    }
}

struct Cursor<'a> {
    entries: &'a [Prd],
    used: usize,
}

impl Cursor<'_> {
    fn copy(
        &mut self,
        ctrl: &AhciCtrl,
        mut buf: &mut [u8],
        from_guest: bool,
    ) -> io::Result<()> {
        let state = ctrl.state.lock().expect("ahci: state lock");
        if state.transfer != Transfer::Active {
            return Err(io::ErrorKind::Interrupted.into());
        }
        while !buf.is_empty() {
            let prd = self.entries.first().ok_or(io::ErrorKind::InvalidData)?;
            let n = buf.len().min(prd.len as usize - self.used);
            let addr = prd
                .dba
                .checked_add(self.used as u64)
                .ok_or(io::ErrorKind::InvalidData)?;
            let sub = ctrl
                .physmap
                .lookup(addr, n)
                .ok_or(io::ErrorKind::InvalidData)?;
            if from_guest {
                sub.read_bytes(&mut buf[..n])?;
            } else {
                sub.write_bytes(&buf[..n])?;
            }
            buf = &mut buf[n..];
            self.used += n;
            if self.used == prd.len as usize {
                self.used = 0;
                self.entries = &self.entries[1..];
            }
        }
        Ok(())
    }
}

impl AhciCtrl {
    fn finish_disk(&self, req: Request, result: io::Result<()>) {
        let mut st = self.state.lock().expect("ahci: state lock");
        let mut irq = false;
        if st.transfer == Transfer::Active {
            let bytes = req.op.bytes() as u32;
            let tfd = if result.is_err() {
                command::IO_ERROR
            } else if bytes != 0 && !self.write_prdbc(&st, req.slot, bytes) {
                TFD_ABORT
            } else {
                if let Command::Cache(cache) = req.op {
                    st.cache = cache;
                }
                match req.fis[2] {
                    0x20 | 0x24 => self.pio_setup(&mut st, &req.fis, true),
                    0x30 | 0x34 => self.pio_setup(&mut st, &req.fis, false),
                    _ => {}
                }
                TFD_OK
            };
            irq = self.complete(&mut st, req.slot, &req.fis, tfd);
        }
        st.transfer = Transfer::Idle;
        irq |= self.handle_port(&mut st);
        drop(st);
        if irq {
            self.refresh_intr();
        }
    }
}
