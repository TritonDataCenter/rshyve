// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sample kernel counters on demand, outside the vCPU run loop.
use super::VmmHdl;
use bhyve_api::{ioctls, vm_stat_desc, vm_stats};
use std::io::{Error, ErrorKind, Result};
use std::sync::Mutex;

fn metric(desc: &[u8]) -> Option<&'static str> {
    match desc {
        b"vcpu migration across host cpus" => Some("migrations"),
        b"total number of vm exits" => Some("exits"),
        b"Number of vpid invalidations done" => Some("invvpid_done"),
        b"Number of vpid invalidations saved" => Some("invvpid_saved"),
        b"number of times rdmsr was intercepted" => Some("rdmsr"),
        b"number of times wrmsr was intercepted" => Some("wrmsr"),
        b"number of times hlt was intercepted" => Some("hlt"),
        b"ipis sent from vcpu" => Some("ipi_sent"),
        b"ipis received by vcpu" => Some("ipi_received"),
        _ => None,
    }
}

impl VmmHdl {
    /// The kernel assigns indices at module load. Share the descriptor
    /// cache across handles while the VMM process holds the module open.
    pub fn kernel_counters(
        &self,
        cpuid: i32,
    ) -> Result<Vec<(&'static str, u64)>> {
        static NAMES: Mutex<Vec<Option<&'static str>>> = Mutex::new(Vec::new());
        let mut stats = vm_stats {
            cpuid,
            index: 0,
            num_entries: 0,
            tv: [0; 2],
            statbuf: [0; 64],
        };
        let mut out = Vec::new();
        loop {
            // SAFETY: VM_STATS_IOC copies a fixed-size vm_stats in and out.
            unsafe { self.inner.ioctl(ioctls::VM_STATS_IOC, &mut stats) }?;
            let values = stats
                .statbuf
                .get(..stats.num_entries as usize)
                .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
            let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
            for &value in values {
                let idx = stats.index as usize;
                if idx == names.len() {
                    let mut d = vm_stat_desc {
                        index: stats.index,
                        desc: [0; 128],
                    };
                    // SAFETY: VM_STAT_DESC takes one writable vm_stat_desc.
                    unsafe { self.inner.ioctl(ioctls::VM_STAT_DESC, &mut d) }?;
                    names.push(metric(
                        d.desc.split(|b| *b == 0).next().unwrap_or_default(),
                    ));
                }
                if let Some(key) = names[idx] {
                    out.push((key, value));
                }
                stats.index += 1;
            }
            if values.len() < stats.statbuf.len() {
                return Ok(out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_layout_and_descriptions() {
        assert_eq!(size_of::<vm_stats>(), 544);
        assert_eq!(std::mem::offset_of!(vm_stats, statbuf), 32);
        assert_eq!(size_of::<vm_stat_desc>(), 132);
        assert_eq!(metric(b"total number of vm exits"), Some("exits"));
        assert_eq!(
            metric(b"Number of vpid invalidations done"),
            Some("invvpid_done")
        );
        assert_eq!(
            metric(b"vcpu migration across host cpus"),
            Some("migrations")
        );
        assert_eq!(metric(b"unknown future counter"), None);
    }
}
