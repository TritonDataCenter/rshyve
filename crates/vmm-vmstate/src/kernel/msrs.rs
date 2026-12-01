// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The MSR values a payload may hand the kernel.
//!
//! bhyve's MSR import does not check values (vmx_msr_set has no mask),
//! and the host itself loads some of them with wrmsr around a VM entry.
//! A noncanonical LSTAR there is a #GP in host kernel context. A guest
//! cannot set one (its own WRMSR faults), so only a tampered save or a
//! hostile peer carries one; it is refused here.

use std::collections::HashSet;
use std::mem::size_of;

use bhyve_api::vdi_field_entry_v1;

use crate::StateError;

const MSR_TSC: u32 = 0x10;
const MSR_MTRR_CAP: u32 = 0xFE;
const MSR_SYSENTER_CS: u32 = 0x174;
const MSR_SYSENTER_ESP: u32 = 0x175;
const MSR_SYSENTER_EIP: u32 = 0x176;
const MSR_MTRR_VAR_BASE: u32 = 0x200;
const MSR_MTRR_64K: u32 = 0x250;
const MSR_MTRR_16K: u32 = 0x258;
const MSR_MTRR_4K: u32 = 0x268;
const MSR_PAT: u32 = 0x277;
const MSR_MTRR_DEF_TYPE: u32 = 0x2FF;
const MSR_EFER: u32 = 0xC000_0080;
const MSR_STAR: u32 = 0xC000_0081;
const MSR_LSTAR: u32 = 0xC000_0082;
const MSR_CSTAR: u32 = 0xC000_0083;
const MSR_SF_MASK: u32 = 0xC000_0084;
const MSR_KGSBASE: u32 = 0xC000_0102;

/// The kernel's VMM_MTRR_VAR_MAX: base and mask pairs it exports.
const MTRR_VAR_PAIRS: u32 = 10;

/// The MSRs that hold a linear address the CPU requires canonical.
const ADDRESS_MSRS: [u32; 5] = [
    MSR_LSTAR,
    MSR_CSTAR,
    MSR_KGSBASE,
    MSR_SYSENTER_ESP,
    MSR_SYSENTER_EIP,
];

/// Whether the kernel's default MSR export lists `id`.
fn exported(id: u32) -> bool {
    matches!(
        id,
        MSR_EFER
            | MSR_KGSBASE
            | MSR_STAR
            | MSR_LSTAR
            | MSR_CSTAR
            | MSR_SF_MASK
            | MSR_SYSENTER_CS
            | MSR_SYSENTER_ESP
            | MSR_SYSENTER_EIP
            | MSR_PAT
            | MSR_TSC
            | MSR_MTRR_CAP
            | MSR_MTRR_DEF_TYPE
            | MSR_MTRR_64K
    ) || (MSR_MTRR_4K..MSR_MTRR_4K + 8).contains(&id)
        || (MSR_MTRR_16K..MSR_MTRR_16K + 2).contains(&id)
        || (MSR_MTRR_VAR_BASE..MSR_MTRR_VAR_BASE + 2 * MTRR_VAR_PAIRS)
            .contains(&id)
}

/// Canonical for 48-bit linear addresses: bits 63..47 all equal.
fn canonical(addr: u64) -> bool {
    let top = addr >> 47;
    top == 0 || top == (1 << 17) - 1
}

/// Refuse an MSR blob that names an MSR the kernel does not export,
/// names one twice, or puts a noncanonical address in one.
pub(super) fn check_msr_blob(
    vcpuid: i32,
    blob: &[u8],
) -> Result<(), StateError> {
    let item = size_of::<vdi_field_entry_v1>();
    if !blob.len().is_multiple_of(item) {
        return Err(StateError::State(format!(
            "vcpu {vcpuid} MSR: {} bytes is not a whole number of entries",
            blob.len()
        )));
    }
    let mut seen = HashSet::new();
    for entry in blob.chunks_exact(item) {
        let id = u32::from_le_bytes(entry[0..4].try_into().expect("4 bytes"));
        let value =
            u64::from_le_bytes(entry[8..16].try_into().expect("8 bytes"));
        if !exported(id) {
            return Err(StateError::State(format!(
                "vcpu {vcpuid} MSR: {id:#x} is not an MSR this host imports"
            )));
        }
        if !seen.insert(id) {
            return Err(StateError::State(format!(
                "vcpu {vcpuid} MSR: {id:#x} appears twice"
            )));
        }
        if ADDRESS_MSRS.contains(&id) && !canonical(value) {
            return Err(StateError::State(format!(
                "vcpu {vcpuid} MSR: {id:#x} holds noncanonical {value:#x}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn msr_entries(entries: &[(u32, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(id, value) in entries {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// A few MSRs as a real export carries them.
#[cfg(test)]
pub(crate) fn sample_msrs() -> Vec<u8> {
    msr_entries(&[
        (MSR_EFER, 0xD01),
        (MSR_LSTAR, 0xFFFF_FFFF_8100_0000),
        (MSR_KGSBASE, 0),
        (MSR_PAT, 0x0007_0406_0007_0406),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_shaped_blob_passes() {
        check_msr_blob(0, &sample_msrs()).expect("a real export");
        let mtrrs: Vec<(u32, u64)> = (0..2 * MTRR_VAR_PAIRS)
            .map(|i| (MSR_MTRR_VAR_BASE + i, 0))
            .collect();
        check_msr_blob(0, &msr_entries(&mtrrs)).expect("variable MTRRs");
    }

    #[test]
    fn a_noncanonical_address_is_refused() {
        for id in ADDRESS_MSRS {
            let blob = msr_entries(&[(id, 0x0000_8000_0000_0000)]);
            let err = check_msr_blob(0, &blob).expect_err("noncanonical");
            assert!(err.to_string().contains("noncanonical"), "{err}");
        }
    }

    #[test]
    fn an_msr_outside_the_export_is_refused() {
        // IA32_SPEC_CTRL: real, writable, and never in the export.
        let err = check_msr_blob(0, &msr_entries(&[(0x48, 0)]))
            .expect_err("unknown MSR");
        assert!(err.to_string().contains("0x48"), "{err}");
        let past = MSR_MTRR_VAR_BASE + 2 * MTRR_VAR_PAIRS;
        check_msr_blob(0, &msr_entries(&[(past, 0)])).expect_err("past MTRRs");
    }

    #[test]
    fn an_msr_named_twice_is_refused() {
        let blob = msr_entries(&[(MSR_EFER, 0xD01), (MSR_EFER, 0)]);
        let err = check_msr_blob(0, &blob).expect_err("twice");
        assert!(err.to_string().contains("twice"), "{err}");
    }

    #[test]
    fn canonical_is_the_48_bit_rule() {
        assert!(canonical(0));
        assert!(canonical(0x0000_7FFF_FFFF_FFFF));
        assert!(canonical(0xFFFF_8000_0000_0000));
        assert!(!canonical(0x0000_8000_0000_0000));
        assert!(!canonical(0xFFFF_7FFF_FFFF_FFFF));
    }
}
