// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sample the wired RAM backing before vCPU threads enter the guest.
const MAX_SAMPLES: usize = 2048;

/// Treat the 2 MiB chunks in all RAM regions as a single sequence.
/// Vary the offset in successive buckets so a power-of-two stride
/// does not always probe the same node in interleaved RAM.
fn sample_slots(chunks: usize) -> impl Iterator<Item = usize> {
    let count = chunks.min(MAX_SAMPLES);
    (0..count).map(move |i| {
        // Even the entire 64-bit address space has only 2^43 chunks.
        let start = i * chunks / count;
        let end = (i + 1) * chunks / count;
        start + i % (end - start)
    })
}

#[cfg(target_os = "illumos")]
use {
    super::PhysMap,
    std::collections::BTreeMap,
    std::io::{Error, Result},
};

#[cfg(target_os = "illumos")]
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
        let regions = self.guest_ram();
        let chunks = regions.iter().map(|(_, len)| len.div_ceil(STRIDE)).sum();
        let mut slots = sample_slots(chunks).peekable();
        let mut next = 0;
        for (base, len) in regions {
            let first = next;
            next += len.div_ceil(STRIDE);
            if slots.peek().is_none_or(|&slot| slot >= next) {
                continue;
            }
            let view = self
                .lookup_untracked(base, len)
                .ok_or_else(|| Error::other("guest RAM mapping missing"))?;
            while slots.peek().is_some_and(|&slot| slot < next) {
                let mut addrs = [0u64; LIMIT];
                let mut n = 0;
                while n < LIMIT {
                    let Some(slot) = slots.next_if(|&slot| slot < next) else {
                        break;
                    };
                    let offset = (slot - first) * STRIDE;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_covers_small_vms_and_bounds_large_ones() {
        for chunks in [0, 1, 256, MAX_SAMPLES] {
            assert!(sample_slots(chunks).eq(0..chunks));
        }
        for chunks in [MAX_SAMPLES + 1, 8192, 32768, 1 << 30] {
            let slots: Vec<_> = sample_slots(chunks).collect();
            assert_eq!(slots.len(), MAX_SAMPLES);
            assert!(slots.windows(2).all(|p| p[0] < p[1]));
            assert_eq!(slots[0], 0);
            assert!(slots[MAX_SAMPLES - 1] < chunks);
            assert!(
                slots[MAX_SAMPLES - 1] >= chunks - chunks.div_ceil(MAX_SAMPLES)
            );
        }
    }

    #[test]
    fn alternating_nodes_are_both_sampled() {
        let even = sample_slots(4096).filter(|slot| slot % 2 == 0).count();
        assert_eq!(even, MAX_SAMPLES / 2);
    }
}
