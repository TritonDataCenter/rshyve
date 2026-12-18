// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sample the wired RAM backing before vCPU threads enter the guest.
use super::PhysMap;
use std::collections::BTreeMap;
use std::io::{Error, Result};

impl PhysMap {
    /// Counts per lgroup and the number of sample addresses, including
    /// any for which the kernel could not identify a locality group.
    pub fn ram_lgroups(&self) -> Result<(BTreeMap<i32, usize>, usize)> {
        // sys/mman.h, one virtual-address request per sample.
        const MEMINFO_VLGRP: u32 = 2 << 16;
        const LIMIT: usize = 256;
        const STRIDE: usize = 2 << 20;
        let mut counts = BTreeMap::new();
        let mut total = 0;
        for (base, len) in self.guest_ram() {
            let view = self
                .lookup_untracked(base, len)
                .ok_or_else(|| Error::other("guest RAM mapping missing"))?;
            for start in (0..len).step_by(STRIDE * LIMIT) {
                let mut addrs = [0u64; LIMIT];
                let mut n = 0;
                for offset in (start..len).step_by(STRIDE).take(LIMIT) {
                    let sample =
                        view.subregion(offset, 1).ok_or_else(|| {
                            Error::other("guest sample outside RAM")
                        })?;
                    // Fault in the mapping before querying its placement.
                    sample.read::<u8>()?;
                    // SAFETY: the parent view holds the mapping for the
                    // entire call. Only the numeric address goes to meminfo.
                    addrs[n] = unsafe { sample.as_ptr() } as u64;
                    n += 1;
                }
                let mut ids = [0u64; LIMIT];
                let mut valid = [0u32; LIMIT];
                // SAFETY: n is bounded by LIMIT. Each address has one
                // result and one validity mask in distinct output arrays.
                let rc = unsafe {
                    libc::meminfo(
                        addrs.as_ptr(),
                        n as i32,
                        &MEMINFO_VLGRP,
                        1,
                        ids.as_mut_ptr(),
                        valid.as_mut_ptr(),
                    )
                };
                if rc != 0 {
                    return Err(Error::last_os_error());
                }
                total += n;
                for (&mask, &id) in valid[..n].iter().zip(&ids) {
                    if mask & 3 == 3 && id <= i32::MAX as u64 {
                        *counts.entry(id as i32).or_default() += 1;
                    }
                }
            }
        }
        Ok((counts, total))
    }
}
