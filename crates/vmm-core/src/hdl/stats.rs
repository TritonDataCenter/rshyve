// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sample kernel counters on demand, outside the vCPU run loop.
use super::VmmHdl;
use bhyve_api::{ioctls, vm_stat_desc, vm_stats};
use std::io::{ErrorKind, Result};
use std::sync::OnceLock;

const FIELDS: &[(&[u8], &str)] = &[
    (b"vcpu migration across host cpus", "migrations"),
    (b"total number of vm exits", "exits"),
    (b"Number of vpid invalidations done", "invvpid_done"),
    (b"Number of vpid invalidations saved", "invvpid_saved"),
    (b"number of times rdmsr was intercepted", "rdmsr"),
    (b"number of times wrmsr was intercepted", "wrmsr"),
    (b"number of times hlt was intercepted", "hlt"),
    (b"ipis sent from vcpu", "ipi_sent"),
    (b"ipis received by vcpu", "ipi_received"),
];

/// Kernel stat indices are fixed at module load. Only cache the indices
/// of counters we export. Missing counters are normal across VMM versions.
#[derive(Default)]
struct Layout {
    indices: [Option<usize>; FIELDS.len()],
}

#[derive(Default)]
struct Sample {
    values: [Option<u64>; FIELDS.len()],
}

impl Sample {
    fn counters(self) -> impl Iterator<Item = (&'static str, u64)> + Clone {
        FIELDS
            .iter()
            .zip(self.values)
            .filter_map(|(&(_, name), value)| Some((name, value?)))
    }
}

fn sample(
    cpuid: i32,
    cache: &OnceLock<Layout>,
    mut read: impl FnMut(&mut vm_stats) -> Result<()>,
    mut describe: impl FnMut(&mut vm_stat_desc) -> Result<()>,
) -> Result<Sample> {
    let mut stats = vm_stats {
        cpuid,
        index: 0,
        num_entries: 0,
        tv: [0; 2],
        statbuf: [0; 64],
    };
    let mut out = Sample::default();
    let cached = cache.get();
    let mut layout = Layout::default();
    let mut start = 0usize;
    loop {
        stats.index =
            i32::try_from(start).map_err(|_| ErrorKind::InvalidData)?;
        read(&mut stats)?;
        let values = stats
            .statbuf
            .get(..stats.num_entries as usize)
            .ok_or(ErrorKind::InvalidData)?;
        if cached.is_none() {
            for i in start..start + values.len() {
                let mut d = vm_stat_desc {
                    index: i32::try_from(i)
                        .map_err(|_| ErrorKind::InvalidData)?,
                    desc: [0; 128],
                };
                describe(&mut d)?;
                let desc = d.desc.split(|b| *b == 0).next().unwrap_or_default();
                if let Some(slot) =
                    FIELDS.iter().position(|&(key, _)| key == desc)
                {
                    layout.indices[slot] = Some(i);
                }
            }
        }
        for (slot, index) in
            cached.unwrap_or(&layout).indices.iter().enumerate()
        {
            if let Some(offset) = index.and_then(|i| i.checked_sub(start)) {
                if let Some(value) = values.get(offset) {
                    out.values[slot] = Some(*value);
                }
            }
        }
        if values.len() < stats.statbuf.len() {
            // Concurrent first scrapes may race to publish the same layout.
            // A failed read publishes nothing and the next scrape retries.
            if cached.is_none() {
                let _ = cache.set(layout);
            }
            return Ok(out);
        }
        start += values.len();
    }
}

impl VmmHdl {
    pub fn kernel_counters(
        &self,
        cpuid: i32,
    ) -> Result<impl Iterator<Item = (&'static str, u64)> + Clone> {
        static LAYOUT: OnceLock<Layout> = OnceLock::new();
        sample(
            cpuid,
            &LAYOUT,
            |stats| {
                // SAFETY: stats is writable for the fixed-size vm_stats copy.
                unsafe { self.inner.ioctl(ioctls::VM_STATS_IOC, stats) }
                    .map(drop)
            },
            |desc| {
                // SAFETY: desc is one writable vm_stat_desc for this ioctl.
                unsafe { self.inner.ioctl(ioctls::VM_STAT_DESC, desc) }
                    .map(drop)
            },
        )
        .map(Sample::counters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_discovery_is_retried_and_only_names_are_cached() {
        let cache = OnceLock::new();
        let read = |s: &mut vm_stats| {
            s.num_entries = if s.index == 0 { 64 } else { 1 };
            s.statbuf[0] = s.cpuid as u64 + s.index as u64;
            Ok(())
        };
        let fail = |_: &mut vm_stat_desc| Err(ErrorKind::Interrupted.into());
        assert!(sample(1, &cache, read, fail).is_err());
        assert!(cache.get().is_none());
        let describe = |d: &mut vm_stat_desc| {
            let desc: &[u8] = match d.index {
                0 => b"total number of vm exits",
                64 => b"vcpu migration across host cpus",
                _ => b"future counter",
            };
            d.desc[..desc.len()].copy_from_slice(desc);
            Ok(())
        };
        let first = sample(1, &cache, read, describe).unwrap();
        assert!(first.counters().eq([("migrations", 65), ("exits", 1)]));
        let next = sample(4, &cache, read, fail).unwrap();
        assert!(next.counters().eq([("migrations", 68), ("exits", 4)]));
    }

    #[test]
    fn invalid_stat_count_does_not_publish_a_layout() {
        for count in [-1, 65] {
            let cache = OnceLock::new();
            let read = |s: &mut vm_stats| {
                s.num_entries = count;
                Ok(())
            };
            let result = sample(0, &cache, read, |_| unreachable!());
            assert!(
                matches!(result, Err(e) if e.kind() == ErrorKind::InvalidData)
            );
            assert!(cache.get().is_none());
        }
    }
}
