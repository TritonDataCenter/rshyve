// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Optional placement for vCPU threads only. The kernel can still
//! move a thread to another CPU, including one outside its home.
use slog::Logger;
use vmm_config::VcpuLocality;
use vmm_core::mem::PhysMap;

#[cfg(any(test, target_os = "illumos"))]
fn select(
    mode: VcpuLocality,
    counts: &std::collections::BTreeMap<i32, usize>,
    total: usize,
    slots: u32,
    cpus: impl Fn(i32) -> i32,
) -> anyhow::Result<Option<i32>> {
    let fits = |id| u32::try_from(cpus(id)).is_ok_and(|n| n >= slots);
    match mode {
        VcpuLocality::Observe => Ok(None),
        VcpuLocality::Memory => Ok(counts
            .iter()
            .find(|&(&id, &n)| n > total / 2 && fits(id))
            .map(|(&id, _)| id)),
        VcpuLocality::Group(group) => {
            let id = group.get();
            anyhow::ensure!(
                fits(id),
                "lgroup {id} lacks {slots} available CPUs"
            );
            Ok(Some(id))
        }
    }
}

#[cfg(target_os = "illumos")]
pub fn choose(
    mode: VcpuLocality,
    ram: &PhysMap,
    slots: u32,
    log: &Logger,
) -> anyhow::Result<Option<i32>> {
    let (counts, total) = match mode {
        VcpuLocality::Group(_) => Default::default(),
        VcpuLocality::Observe | VcpuLocality::Memory => ram.ram_lgroups()?,
    };
    if mode == VcpuLocality::Observe {
        slog::info!(log, "guest RAM placement"; "samples" => total, "groups" => ?counts);
        return Ok(None);
    }
    // SAFETY: a caller view limits candidates to this processor set.
    let cookie = unsafe { libc::lgrp_init(libc::LGRP_VIEW_CALLER) };
    if cookie == libc::LGRP_COOKIE_NONE {
        return Err(std::io::Error::last_os_error().into());
    }
    let home = select(mode, &counts, total, slots, |id| {
        // SAFETY: the snapshot lives through select. Null and zero
        // request the count of CPUs directly in this lgroup.
        unsafe {
            libc::lgrp_cpus(
                cookie,
                id,
                std::ptr::null_mut(),
                0,
                libc::LGRP_CONTENT_DIRECT,
            )
        }
    });
    // SAFETY: release the one snapshot taken above, including on error.
    unsafe { libc::lgrp_fini(cookie) };
    let home = home?;
    slog::info!(log, "guest RAM placement";
        "samples" => total, "groups" => ?counts, "vcpu_home" => ?home);
    Ok(home)
}

#[cfg(not(target_os = "illumos"))]
pub fn choose(
    _: VcpuLocality,
    _: &PhysMap,
    _: u32,
    _: &Logger,
) -> anyhow::Result<Option<i32>> {
    anyhow::bail!("--vcpu-locality requires SmartOS")
}

#[cfg(target_os = "illumos")]
pub(crate) fn prefer(id: i32, log: &Logger) {
    const MY_ID: libc::id_t = -1;
    // SAFETY: scalar arguments, scoped to this LWP. Leave the
    // scheduler in control if the CPU set has since changed.
    let rc = unsafe {
        libc::lgrp_affinity_set(libc::P_LWPID, MY_ID, id, libc::LGRP_AFF_WEAK)
    };
    if rc != 0 {
        slog::warn!(log,"cannot set vCPU locality";"lgroup"=>id,"error"=>%std::io::Error::last_os_error());
    } else {
        // SAFETY: scalar query for this same LWP.
        let actual = unsafe { libc::lgrp_home(libc::P_LWPID, MY_ID) };
        slog::info!(log,"vCPU locality";"requested"=>id,"home"=>actual);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_a_majority_and_enough_cpus_for_hotplug() {
        let counts = [(1, 7), (2, 3)].into_iter().collect();
        let plan = |mode: &str, n, slots| {
            select(mode.parse().unwrap(), &counts, n, slots, |id| match id {
                1 => 4,
                2 => 8,
                _ => -1,
            })
        };
        assert_eq!(plan("mem", 10, 4).unwrap(), Some(1));
        assert_eq!(plan("mem", 14, 4).unwrap(), None);
        assert_eq!(plan("mem", 10, 5).unwrap(), None);
        assert_eq!(plan("observe", 10, 4).unwrap(), None);
        assert_eq!(plan("2", 10, 6).unwrap(), Some(2));
        for bad in ["3", "1"] {
            assert!(plan(bad, 10, 8).is_err());
        }
    }
}
