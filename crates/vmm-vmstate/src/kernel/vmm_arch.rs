// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The per-vCPU VMM_ARCH entries a payload may hand the kernel.
//!
//! The kernel's import takes any vector for a pending hardware
//! exception (`vmm_data_write_varch_vcpu`), and SVM then asserts the
//! vector is below 32 when it injects it (`svm_inject_event`): a host
//! panic at the vCPU's first run. A guest cannot make one, so only a
//! tampered save or a hostile peer carries one; it is refused here.

use std::collections::HashSet;
use std::mem::size_of;

use bhyve_api::{
    vdi_field_entry_v1, VAI_PEND_EXCP, VAI_PEND_EXTINT, VAI_PEND_INTINFO,
    VAI_PEND_NMI,
};

use crate::StateError;

const INTINFO_VECTOR: u64 = 0xff;
const INTINFO_TYPE: u64 = 0x700;
const INTINFO_RSVD: u64 = 0x7fff_f000;
const INTINFO_VALID: u64 = 1 << 31;
const INTINFO_DEL_ERRCODE: u64 = 1 << 11;
const INTINFO_HWINTR: u64 = 0 << 8;
const INTINFO_NMI: u64 = 2 << 8;
const INTINFO_HWEXCP: u64 = 3 << 8;
const INTINFO_SWINTR: u64 = 4 << 8;
const INTINFO_PRIV_SWEXCP: u64 = 5 << 8;
const INTINFO_SWEXCP: u64 = 6 << 8;
const IDT_DB: u64 = 1;
const IDT_NMI: u64 = 2;
const IDT_BP: u64 = 3;
const IDT_OF: u64 = 4;
const IDT_DF: u64 = 8;

/// What the kernel's `vm_inject_exception` can leave pending: a
/// hardware exception that is neither an NMI nor a double fault.
fn pending_exception_ok(val: u64) -> bool {
    if val & INTINFO_VALID == 0 {
        return true;
    }
    let vector = val & INTINFO_VECTOR;
    val & INTINFO_TYPE == INTINFO_HWEXCP
        && val & INTINFO_RSVD == 0
        && vector < 32
        && vector != IDT_NMI
        && vector != IDT_DF
}

/// An event a CPU can have had in delivery when the guest exited.
///
/// The kernel's `vm_exit_intinfo` takes more than this, and VMX fails
/// the entry on what no CPU produces, which loses the guest after the
/// source has committed. Types 5 and 6 are VMX's software exceptions:
/// INT1, and INT3 or INTO. SVM has neither and reports them as
/// hardware exceptions. Only a hardware exception has an error code.
fn exit_intinfo_ok(val: u64, amd_host: bool) -> bool {
    if val & INTINFO_VALID == 0 {
        return true;
    }
    if val & INTINFO_RSVD != 0 {
        return false;
    }
    let vector = val & INTINFO_VECTOR;
    let errcode = val & INTINFO_DEL_ERRCODE != 0;
    match val & INTINFO_TYPE {
        INTINFO_HWEXCP => vector < 32 && vector != IDT_NMI,
        INTINFO_HWINTR | INTINFO_SWINTR => !errcode,
        INTINFO_NMI => vector == IDT_NMI && !errcode,
        INTINFO_PRIV_SWEXCP => !amd_host && vector == IDT_DB && !errcode,
        INTINFO_SWEXCP => {
            !amd_host && (vector == IDT_BP || vector == IDT_OF) && !errcode
        }
        _ => false,
    }
}

/// Refuse a VMM_ARCH blob that names an entry the kernel does not
/// import per vCPU, names one twice, or holds an event the kernel
/// could not have produced.
pub(super) fn check_vmm_arch_blob(
    vcpuid: i32,
    blob: &[u8],
    amd_host: bool,
) -> Result<(), StateError> {
    let item = size_of::<vdi_field_entry_v1>();
    if !blob.len().is_multiple_of(item) {
        return Err(StateError::State(format!(
            "vcpu {vcpuid} VMM_ARCH: {} bytes is not a whole number of \
             entries",
            blob.len()
        )));
    }
    let mut seen = HashSet::new();
    for entry in blob.chunks_exact(item) {
        let id = u32::from_le_bytes(entry[0..4].try_into().expect("4 bytes"));
        let value =
            u64::from_le_bytes(entry[8..16].try_into().expect("8 bytes"));
        let ok = match id {
            VAI_PEND_NMI | VAI_PEND_EXTINT => true,
            VAI_PEND_EXCP => pending_exception_ok(value),
            VAI_PEND_INTINFO => exit_intinfo_ok(value, amd_host),
            _ => {
                return Err(StateError::State(format!(
                    "vcpu {vcpuid} VMM_ARCH: entry {id} is not one this \
                     host imports"
                )));
            }
        };
        if !seen.insert(id) {
            return Err(StateError::State(format!(
                "vcpu {vcpuid} VMM_ARCH: entry {id} appears twice"
            )));
        }
        if !ok {
            return Err(StateError::State(format!(
                "vcpu {vcpuid} VMM_ARCH: entry {id} holds an event the \
                 kernel cannot inject, {value:#x}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn arch_entries(entries: &[(u32, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(id, value) in entries {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// The four entries a real export carries, nothing pending.
#[cfg(test)]
pub(crate) fn sample_vmm_arch() -> Vec<u8> {
    arch_entries(&[
        (VAI_PEND_NMI, 0),
        (VAI_PEND_EXTINT, 0),
        (VAI_PEND_EXCP, 0),
        (VAI_PEND_INTINFO, 0),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEL_ERRCODE: u64 = INTINFO_DEL_ERRCODE;
    const SWINTR: u64 = INTINFO_SWINTR;
    const INTINFO_RESV1: u64 = 1 << 8;
    const INTINFO_RESV7: u64 = 7 << 8;

    fn check(id: u32, value: u64) -> Result<(), StateError> {
        check_vmm_arch_blob(0, &arch_entries(&[(id, value)]), false)
    }

    fn check_amd(id: u32, value: u64) -> Result<(), StateError> {
        check_vmm_arch_blob(0, &arch_entries(&[(id, value)]), true)
    }

    #[test]
    fn a_real_export_passes() {
        check_vmm_arch_blob(0, &sample_vmm_arch(), false).expect("idle vCPU");
        // #PF with an error code, as vm_inject_exception stores it.
        let pf = INTINFO_VALID | INTINFO_HWEXCP | DEL_ERRCODE | 14 | (2 << 32);
        check(VAI_PEND_EXCP, pf).expect("pending #PF");
        check(VAI_PEND_INTINFO, pf).expect("#PF in delivery");
        check(VAI_PEND_INTINFO, INTINFO_VALID | INTINFO_NMI | 2)
            .expect("NMI in delivery");
        check(VAI_PEND_INTINFO, INTINFO_VALID | SWINTR | 0x80)
            .expect("INT 0x80 in delivery");
        check(VAI_PEND_INTINFO, INTINFO_VALID | 0x30)
            .expect("external interrupt in delivery");
        // INT3 and INT1 in delivery on a VMX source.
        check(VAI_PEND_INTINFO, INTINFO_VALID | (6 << 8) | 3).expect("INT3");
        check(VAI_PEND_INTINFO, INTINFO_VALID | (5 << 8) | 1).expect("INT1");
        check(VAI_PEND_INTINFO, INTINFO_VALID | (6 << 8) | 4).expect("INTO");
        // A double fault is derived at entry, so it is only ever seen
        // in delivery. VMX exports the error code without its flag.
        let df = INTINFO_VALID | INTINFO_HWEXCP | 8;
        check(VAI_PEND_INTINFO, df | DEL_ERRCODE).expect("#DF, SVM");
        check(VAI_PEND_INTINFO, df).expect("#DF, VMX");
        check(
            VAI_PEND_INTINFO,
            INTINFO_VALID | INTINFO_HWEXCP | 14 | (2 << 32),
        )
        .expect("#PF as VMX exports it");
        check(VAI_PEND_NMI, 1).expect("pending NMI");
    }

    #[test]
    fn a_pending_exception_the_host_would_assert_on_is_refused() {
        // SVM: VERIFY(vector < 32) at injection.
        for vector in [32, 0x80, 0xff] {
            let v = INTINFO_VALID | INTINFO_HWEXCP | vector;
            assert!(check(VAI_PEND_EXCP, v).is_err(), "vector {vector}");
            assert!(check(VAI_PEND_INTINFO, v).is_err(), "vector {vector}");
        }
        assert!(
            check(VAI_PEND_EXCP, INTINFO_VALID | INTINFO_HWEXCP | 2).is_err()
        );
        assert!(check(VAI_PEND_EXCP, INTINFO_VALID | SWINTR | 3).is_err());
        assert!(check(VAI_PEND_EXCP, INTINFO_VALID | INTINFO_NMI | 2).is_err());
        let rsvd = INTINFO_VALID | INTINFO_HWEXCP | 14 | (1 << 12);
        assert!(check(VAI_PEND_EXCP, rsvd).is_err());
        assert!(check(VAI_PEND_INTINFO, rsvd).is_err());
        assert!(
            check(VAI_PEND_INTINFO, INTINFO_VALID | INTINFO_NMI | 3).is_err()
        );
        for kind in [INTINFO_RESV1, INTINFO_RESV7] {
            assert!(check(VAI_PEND_INTINFO, INTINFO_VALID | kind | 3).is_err());
        }
    }

    #[test]
    fn an_amd_host_takes_only_what_svm_produces() {
        check_vmm_arch_blob(0, &sample_vmm_arch(), true).expect("idle vCPU");
        // INT3 in delivery, as SVM reports it.
        check_amd(VAI_PEND_INTINFO, INTINFO_VALID | INTINFO_HWEXCP | 3)
            .expect("#BP");
        assert!(
            check_amd(VAI_PEND_INTINFO, INTINFO_VALID | (6 << 8) | 3).is_err()
        );
        assert!(
            check_amd(VAI_PEND_INTINFO, INTINFO_VALID | (5 << 8) | 1).is_err()
        );
    }

    #[test]
    fn an_event_no_cpu_produces_is_refused() {
        assert!(check(VAI_PEND_INTINFO, INTINFO_VALID | INTINFO_HWEXCP | 2)
            .is_err());
        let df = INTINFO_VALID | INTINFO_HWEXCP | DEL_ERRCODE | 8;
        assert!(check(VAI_PEND_EXCP, df).is_err(), "#DF is never pending");
        for bad in [
            INTINFO_VALID | DEL_ERRCODE | 0x20,
            INTINFO_VALID | SWINTR | DEL_ERRCODE | 0x80,
            INTINFO_VALID | INTINFO_NMI | DEL_ERRCODE | 2,
            INTINFO_VALID | (5 << 8) | 3,
            INTINFO_VALID | (6 << 8) | 1,
            INTINFO_VALID | (6 << 8) | DEL_ERRCODE | 3,
        ] {
            assert!(check(VAI_PEND_INTINFO, bad).is_err(), "{bad:#x}");
        }
    }

    #[test]
    fn a_value_that_is_not_pending_is_not_judged() {
        check(VAI_PEND_EXCP, 0xff).expect("not valid, so ignored");
        check(VAI_PEND_INTINFO, INTINFO_HWEXCP | 0xff).expect("not valid");
    }

    #[test]
    fn unknown_and_repeated_entries_are_refused() {
        // VAI_VM_IS_PAUSED is VM-wide and the kernel answers EPERM.
        assert!(check(bhyve_api::VAI_VM_IS_PAUSED, 1).is_err());
        assert!(check(0, 0).is_err());
        let twice = arch_entries(&[(VAI_PEND_NMI, 0), (VAI_PEND_NMI, 1)]);
        assert!(check_vmm_arch_blob(0, &twice, false).is_err());
        assert!(check_vmm_arch_blob(0, &[0u8; 15], false).is_err());
    }
}
