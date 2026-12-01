// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The kernel state as it is stored and sent.
//!
//! These are migration wire types: a field added here needs
//! `PROTOCOL_RON` in `vmm-migrate` bumped with it.

use serde::{Deserialize, Serialize};

/// Time synchronization data for TSC and boot hrtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeData {
    /// Raw bytes of vdi_time_info_v1.
    pub vmm_time: Vec<u8>,
}

/// State data for a single vCPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcpuStatePayload {
    pub vcpuid: i32,
    /// VDC_REGISTER data.
    pub registers: Vec<u8>,
    /// VDC_MSR data.
    pub msrs: Vec<u8>,
    /// The XSAVE area from VM_GET_FPU, in the source host's layout.
    pub fpu: Vec<u8>,
    /// VDC_LAPIC data.
    pub lapic: Vec<u8>,
    /// VDC_VMM_ARCH data.
    pub vmm_arch: Vec<u8>,
    /// Run state (VRS_HALT, VRS_INIT, VRS_RUN, etc.)
    #[serde(default = "default_run_state")]
    pub run_state: u32,
    /// SIPI vector (for APs in INIT/SIPI wait)
    #[serde(default)]
    pub sipi_vector: u8,
    /// VDC_PMU_AMD data. Only an AMD source whose kernel has the class
    /// sends it.
    #[serde(default)]
    pub pmu_amd: Option<Vec<u8>>,
}

fn default_run_state() -> u32 {
    bhyve_api::VRS_RUN
}

/// A named system device state blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePayload {
    /// Device identifier (e.g., "ioapic", "atpit").
    pub name: String,
    /// VDC class constant.
    pub class: u16,
    /// VDC version used for the data.
    pub version: u16,
    /// Raw device state bytes.
    pub data: Vec<u8>,
}

/// Everything the kernel holds for one VM, the clock aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelState {
    /// Per-vCPU state payloads, indexed by vCPU ID.
    pub vcpus: Vec<VcpuStatePayload>,
    /// System device state payloads (IOAPIC, ATPIT, etc.).
    pub devices: Vec<DevicePayload>,
}
