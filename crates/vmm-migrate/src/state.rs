// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The kernel state a migration carries, on the migration's error type.
//!
//! The export, the checks and the import are `vmm_vmstate`'s. This
//! module puts them under the [`DeviceState`] message.

use std::sync::Arc;

use vmm_core::hdl::VmmHdl;
use vmm_vmstate::kernel::{self, ClockGap};
use vmm_vmstate::xsave::{XsaveLayout, XsavePlan};
use vmm_vmstate::KernelState;

use crate::codec::{DeviceState, MigrateError, TimeData};

pub use vmm_vmstate::kernel::carries_pmu_amd;

/// Read the guest clock. The VM must be paused.
pub fn export_time_data(
    hdl: &Arc<VmmHdl>,
    log: &slog::Logger,
) -> Result<TimeData, MigrateError> {
    Ok(kernel::export_time_data(hdl, log)?)
}

/// Set the guest clock from the source's, counting the switchover.
/// `skew_ms` is how far this host's wall clock is ahead of the
/// source's.
pub fn import_time_data(
    hdl: &Arc<VmmHdl>,
    time: &TimeData,
    skew_ms: Option<i64>,
    log: &slog::Logger,
) -> Result<(), MigrateError> {
    let skew_ns = i128::from(skew_ms.unwrap_or(0)) * 1_000_000;
    Ok(kernel::import_time_data(
        hdl,
        time,
        ClockGap::Elapsed { skew_ns },
        log,
    )?)
}

/// Export the kernel's share of the device state. The VM must be
/// paused.
pub fn export_device_state(
    hdl: &Arc<VmmHdl>,
    num_cpus: u32,
    xsave: &XsaveLayout,
    v10_peer: bool,
    log: &slog::Logger,
) -> Result<DeviceState, MigrateError> {
    let KernelState { vcpus, devices } =
        kernel::export_device_state(hdl, num_cpus, xsave, v10_peer, log)?;
    Ok(DeviceState {
        vcpus,
        devices,
        emulated: Vec::new(),
        hyperv: None,
        platform: Vec::new(),
    })
}

/// Check the kernel's share of the payload, apply it, then run
/// `restore_devices`. Time data must already be imported. The VM must
/// be paused.
pub fn import_device_state(
    hdl: &Arc<VmmHdl>,
    state: &DeviceState,
    num_cpus: u32,
    xsave: &XsavePlan<'_>,
    v10_peer: bool,
    log: &slog::Logger,
    restore_devices: impl FnOnce() -> Result<(), MigrateError>,
) -> Result<(), MigrateError> {
    let kernel_state = KernelState {
        vcpus: state.vcpus.clone(),
        devices: state.devices.clone(),
    };
    kernel::import_before_devices(
        hdl,
        kernel_state,
        num_cpus,
        xsave,
        v10_peer,
        log,
        restore_devices,
    )
}
