// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a controller shows the guest, chosen per device.

use vmm_devices::blkdev::{MAX_DISCARD_RANGES, MAX_DISCARD_RANGE_BYTES};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LbaSize {
    /// LBADS 9. What the file backend has always shown.
    #[default]
    B512,
    /// LBADS 12.
    B4096,
}

impl LbaSize {
    pub fn bytes(self) -> u32 {
        match self {
            Self::B512 => 512,
            Self::B4096 => 4096,
        }
    }
}

/// How many MSIs a batch of completions raises.
///
/// A batch is every completion written under one hold of the state
/// lock: one doorbell, one call to the completion sink.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MsiPolicy {
    /// One per completion queue that got completions.
    #[default]
    PerBatch,
    /// One per completion, to measure what batching saves.
    PerCompletion,
}

/// Commands and readback guarantees the store implements.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Deallocation {
    #[default]
    Disabled,
    /// Dataset Management only. No readback guarantee advertised.
    Discard,
    /// Dataset Management and Write Zeroes with DEAC. Both read as zeros.
    Zeroing,
}

impl Deallocation {
    pub(super) fn oncs(self) -> u16 {
        use super::bits::{ONCS_DSM, ONCS_WRITE_ZEROES};
        match self {
            Self::Disabled => 0,
            Self::Discard => ONCS_DSM,
            Self::Zeroing => ONCS_DSM | ONCS_WRITE_ZEROES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeConfig {
    pub lba_size: LbaSize,
    /// Whether Identify reports a volatile write cache.
    ///
    /// Without one the guest sends no flush and takes every completed
    /// write as durable, so the controller refuses a backend that does
    /// not say its writes are.
    pub volatile_write_cache: bool,
    pub msi_policy: MsiPolicy,
    pub deallocation: Deallocation,
    /// The physical block, atomic and optimal write sizes to report.
    pub hints: Option<super::bits::NsHints>,
}

impl Default for NvmeConfig {
    fn default() -> Self {
        Self {
            lba_size: LbaSize::B512,
            volatile_write_cache: true,
            msi_policy: MsiPolicy::PerBatch,
            deallocation: Deallocation::Disabled,
            hints: None,
        }
    }
}

/// NVM Command Set section 3.3.3.1. DMRL counts ranges, while DMRSL
/// and DMSL count logical blocks in the namespace's current format.
#[derive(Clone, Copy)]
pub(super) struct DsmLimits {
    pub ranges: u8,
    pub blocks_per_range: u32,
}

impl DsmLimits {
    pub fn blocks_per_command(self) -> u64 {
        u64::from(self.ranges) * u64::from(self.blocks_per_range)
    }
}

impl NvmeConfig {
    pub(super) fn dsm_limits(self) -> Option<DsmLimits> {
        match self.deallocation {
            Deallocation::Discard => Some(DsmLimits {
                ranges: MAX_DISCARD_RANGES,
                blocks_per_range: MAX_DISCARD_RANGE_BYTES
                    / self.lba_size.bytes(),
            }),
            Deallocation::Disabled | Deallocation::Zeroing => None,
        }
    }
}
