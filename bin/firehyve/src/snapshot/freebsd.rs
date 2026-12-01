// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Snapshots on FreeBSD vmm.
//!
//! The three files and the manifest are the ones illumos writes. The
//! state file carries the kernel's `VM_SNAPSHOT_REQ` buffers in place of
//! vmm-data, so a snapshot restores only on a vmm built the same way on
//! the same CPU. A restore does not copy guest RAM in: the VM was built
//! with the memory file as its copy-on-write RAM image.

use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use vmm_core::hdl::KernelBlob;
use vmm_core::vcpu::{Vcpu, VRS_RUN};
use vmm_devices::lifecycle::{DeviceStatePayload, PlatformStatePayload};
use vmm_machine::VmPause;
use vmm_virtio::vsock::control::SnapshotFiles;
use vmm_vmstate::cpu::CpuFeatures;

use super::format::{Refused, DEVICES_MAX, STATE_FILE};
use super::restore::{check_cpu, Opened};
use super::save::{check_files, write_files, Saved};
use super::{devices, Vm};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreebsdState {
    pub cpu_features: CpuFeatures,
    pub kernel: Vec<SavedBlob>,
    /// The vCPUs that had been given `VRS_RUN`.
    pub running: Vec<u32>,
    pub devices: Vec<DeviceStatePayload>,
    pub platform: Vec<PlatformStatePayload>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedBlob {
    pub name: String,
    pub data: Vec<u8>,
}

fn vcpu(vm: &Vm, id: u32) -> anyhow::Result<Vcpu> {
    let id = i32::try_from(id)
        .map_err(|_| anyhow::anyhow!("vCPU {id} exceeds the vCPU id"))?;
    Ok(Vcpu::new_for_thread(id, Arc::clone(&vm.hdl)))
}

pub fn save(vm: &Vm, files: &SnapshotFiles) -> Result<Saved, String> {
    let started = Instant::now();
    check_files(vm, files)?;

    let kernel = vm
        .hdl
        .snapshot_kernel()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|b| SavedBlob {
            name: b.name,
            data: b.data,
        })
        .collect();
    let mut running = Vec::new();
    for id in 0..vm.num_cpus {
        let (state, _) = vcpu(vm, id)
            .and_then(|v| Ok(v.get_run_state()?))
            .map_err(|e| format!("vCPU {id} run state: {e}"))?;
        if state & VRS_RUN != 0 {
            running.push(id);
        }
    }
    let (pci, platform) =
        devices::export(&vm.registry).map_err(|e| e.to_string())?;
    let state = FreebsdState {
        cpu_features: vmm_vmstate::cpu::local_features(vm.cpu_baseline),
        kernel,
        running,
        devices: pci,
        platform,
    };
    let bytes =
        serde_json::to_vec(&state).map_err(|e| format!("{STATE_FILE}: {e}"))?;
    write_files(vm, files, &bytes, started)
}

fn parse(bytes: &[u8], vm: &Vm) -> Result<FreebsdState, Refused> {
    let state: FreebsdState = serde_json::from_slice(bytes)
        .map_err(|e| Refused(format!("{STATE_FILE}: {e}")))?;
    if let Some(id) = state.running.iter().find(|&&id| id >= vm.num_cpus) {
        return Err(Refused(format!(
            "{STATE_FILE} runs vCPU {id}, this VM has {}",
            vm.num_cpus
        )));
    }
    let devices = state.devices.len() + state.platform.len();
    if devices > DEVICES_MAX {
        return Err(Refused(format!(
            "{STATE_FILE} carries {devices} device states, more than \
             {DEVICES_MAX}"
        )));
    }
    Ok(state)
}

/// The vmm patch checks restored state on the VMX path only. An SVM
/// restore still writes the VMCB control area from the buffer.
fn check_host(is_amd: bool) -> Result<(), Refused> {
    if is_amd {
        return Err(Refused(
            "restore on FreeBSD needs an Intel host: the kernel does not \
             check restored SVM state"
                .to_string(),
        ));
    }
    Ok(())
}

/// Load the saved state into a VM built from the snapshot's RAM image.
/// The VM is left paused for `release`.
pub fn apply(
    opened: Opened,
    vm: &Vm,
    machine: &vmm_core::machine::Machine,
    vmexit_on_hlt: bool,
) -> anyhow::Result<()> {
    check_host(vmm_vmstate::cpu::host_is_amd())?;
    let state = parse(&opened.state_bytes(vm)?, vm)?;
    check_cpu(&state.cpu_features, vm)?;

    for vcpu in machine.vcpus() {
        vmm_machine::activate_one(vcpu, vmexit_on_hlt)?;
    }
    vm.gate.pause()?;

    let blobs: Vec<KernelBlob> = state
        .kernel
        .into_iter()
        .map(|b| KernelBlob {
            name: b.name,
            data: b.data,
        })
        .collect();
    vm.hdl.restore_kernel(&blobs)?;
    devices::restore(&vm.registry, &state.devices, &state.platform)?;
    for id in state.running {
        vcpu(vm, id)?.set_run_state(VRS_RUN)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_host;

    #[test]
    fn an_amd_host_refuses_a_restore() {
        assert!(check_host(true).is_err());
        assert!(check_host(false).is_ok());
    }
}
