// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The guest state the bhyve kernel holds: vCPU registers, the FPU
//! area, the LAPICs, the kernel-emulated platform devices and the guest
//! clock.
//!
//! Live migration and the firehyve snapshot both carry it. Neither the
//! migration transport nor its codecs are in this crate, so a binary
//! that saves a VM to disk does not link a network protocol.

pub mod cpu;
mod error;
pub mod kernel;
mod payload;
pub mod xsave;

pub use error::StateError;
pub use payload::{DevicePayload, KernelState, TimeData, VcpuStatePayload};
