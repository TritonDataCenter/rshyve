// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The types every VMM backend's handle speaks.

/// How a VM is asked to stop. The kernel latches the first request and
/// answers `EALREADY` to the rest.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SuspendHow {
    Reset,
    PowerOff,
    Halt,
}

impl std::fmt::Display for SuspendHow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SuspendHow::Reset => "reset",
            SuspendHow::PowerOff => "poweroff",
            SuspendHow::Halt => "halt",
        })
    }
}

/// What a suspend request did. The kernel latches the first request
/// for a VM and refuses the rest, and a refusal is not a failure: the
/// VM is stopping either way.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SuspendOutcome {
    Requested,
    AlreadyLatched,
}

/// MSI and MSI-X vector counts a passthrough device may use.
#[derive(Copy, Clone, Debug)]
pub struct PptdevLimits {
    pub msi: i32,
    pub msix: i32,
}

/// Options for creating a new VM instance.
#[derive(Debug, Clone, Default)]
pub struct CreateOpts {
    /// Force creation even if a VM with this name already exists.
    pub force: bool,
    /// Allocate memory from the VMM reservoir.
    pub use_reservoir: bool,
    /// Enable dirty page tracking (required for live migration).
    pub track_dirty: bool,
    /// Map guest RAM copy-on-write from a snapshot's memory file
    /// instead of allocating it. FreeBSD only.
    pub ram_image: Option<std::sync::Arc<RamImage>>,
}

/// A snapshot's memory file and where each RAM region sits in it.
#[derive(Debug)]
pub struct RamImage {
    pub file: std::fs::File,
    pub regions: Vec<RamImageRegion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamImageRegion {
    pub gpa: u64,
    pub len: u64,
    pub offset: u64,
}

/// The kernel refuses a VM_GET_FPU or VM_SET_FPU buffer past two pages.
pub const MAX_FPU_AREA_LEN: usize = 2 * crate::common::PAGE_SIZE;

/// One XSAVE state component in the standard (non-compacted) format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FpuComponent {
    /// The component's XCR0 bit, as a mask.
    pub feature: u64,
    pub size: u32,
    pub offset: u32,
}

/// What VM_GET_FPU fills and VM_SET_FPU reads on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FpuArea {
    pub size: usize,
    pub components: Vec<FpuComponent>,
}
