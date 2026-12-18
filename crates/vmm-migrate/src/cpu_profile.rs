// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The CPU contract follows the negotiated protocol in both directions.
use crate::codec::MigrateError;
use crate::cpu::{local_features, CpuFeatures};
use crate::protocol::{at_least, PROTOCOL_RON_V16};
use vmm_core::cpuid::{CpuBaseline, CpuidTable, INVPCID, X2APIC};

#[derive(Clone, Copy, Debug)]
pub struct CpuProfile {
    baseline: CpuBaseline,
    guest: Option<CpuFeatures>,
}

impl CpuProfile {
    pub fn new(baseline: CpuBaseline, table: Option<&CpuidTable>) -> Self {
        Self {
            baseline,
            guest: table.map(guest_features),
        }
    }

    /// Canonical CLI spelling to recreate this mask on a destination.
    pub fn baseline_name(&self) -> &'static str {
        match self.baseline {
            CpuBaseline::Host => "host",
            CpuBaseline::Avx2 => "avx2",
            CpuBaseline::Sse42 => "sse42",
        }
    }

    pub fn x2apic(&self) -> bool {
        self.guest.is_some_and(|f| f.leaf1_ecx & X2APIC != 0)
    }

    pub fn invpcid(&self) -> bool {
        self.guest.is_some_and(|f| f.leaf7_ebx & INVPCID != 0)
    }

    pub(crate) fn for_peer(
        &self,
        protocol: &str,
    ) -> Result<CpuFeatures, MigrateError> {
        if let Some(guest) = self.guest {
            if at_least(protocol, PROTOCOL_RON_V16) {
                return Ok(guest);
            }
            if guest.leaf1_ecx & X2APIC != 0 || guest.leaf7_ebx & INVPCID != 0 {
                return Err(MigrateError::ProtocolMismatch(
                    "x2APIC or INVPCID requires migration protocol v16".into(),
                ));
            }
        }
        Ok(local_features(self.baseline))
    }
}

fn guest_features(table: &CpuidTable) -> CpuFeatures {
    let entries = table.entries_for(0);
    let leaf = |n| {
        entries
            .iter()
            .find(|e| e.vce_function == n && e.vce_index == 0)
    };
    CpuFeatures {
        leaf1_ecx: leaf(1).map_or(0, |e| e.vce_ecx),
        leaf1_edx: leaf(1).map_or(0, |e| e.vce_edx),
        leaf7_ebx: leaf(7).map_or(0, |e| e.vce_ebx),
        leaf7_ecx: leaf(7).map_or(0, |e| e.vce_ecx),
        leaf7_edx: leaf(7).map_or(0, |e| e.vce_edx),
        xcr0: leaf(13).map_or(3, |e| e.vce_eax),
    }
}

/// The destination already has a CPUID table. Neither gaining a new
/// interrupt mode nor losing a VM execution control is a safe override.
pub(crate) fn check_controls(
    src: &CpuFeatures,
    dst: &CpuFeatures,
    protocol: &str,
) -> Result<(), MigrateError> {
    if at_least(protocol, PROTOCOL_RON_V16)
        && ((src.leaf1_ecx ^ dst.leaf1_ecx) & X2APIC != 0
            || (src.leaf7_ebx ^ dst.leaf7_ebx) & INVPCID != 0)
    {
        return Err(MigrateError::PreambleMismatch(
            "guest x2APIC and INVPCID settings must match".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PROTOCOL_RON_V15;
    use vmm_core::cpuid::CpuidSource;

    #[test]
    fn baseline_aliases_round_trip_through_migrate_config() {
        for (alias, canonical) in [
            ("native", "host"),
            ("no-avx512", "avx2"),
            ("westmere", "sse42"),
        ] {
            let baseline = alias.parse::<CpuBaseline>().unwrap();
            let profile = CpuProfile::new(baseline, None);
            assert_eq!(profile.baseline_name(), canonical);
            assert_eq!(canonical.parse::<CpuBaseline>().unwrap(), baseline);
        }
    }

    struct Recorded(u32, u32);
    impl CpuidSource for Recorded {
        fn cpuid(
            &self,
            leaf: u32,
            _: u32,
        ) -> std::io::Result<(u32, u32, u32, u32)> {
            Ok(match leaf {
                0 => (7, 0, 0, 0),
                1 => (0, 0, self.0, 0),
                7 => (0, self.1, 0, 0),
                _ => (0, 0, 0, 0),
            })
        }
    }

    #[test]
    fn migration_uses_the_programmed_bits_and_refuses_unsafe_downgrades() {
        let baseline = CpuBaseline::Host;
        let profile = |a, b| {
            CpuProfile::new(
                baseline,
                Some(
                    &CpuidTable::build_from(&Recorded(a, b), baseline, &[], 4)
                        .unwrap(),
                ),
            )
        };
        let off = profile(0, 0);
        assert_eq!(
            off.for_peer(PROTOCOL_RON_V15).unwrap(),
            local_features(baseline)
        );
        let default = off.for_peer(PROTOCOL_RON_V16).unwrap();
        assert_eq!(default.leaf7_ebx, 0);
        for (a, b) in [(X2APIC, 0), (0, INVPCID), (X2APIC, INVPCID)] {
            let on = profile(a, b);
            assert!(on.for_peer(PROTOCOL_RON_V15).is_err());
            let guest = on.for_peer(PROTOCOL_RON_V16).unwrap();
            assert_eq!((guest.leaf1_ecx & X2APIC, guest.leaf7_ebx), (a, b));
            assert!(check_controls(&guest, &guest, PROTOCOL_RON_V16).is_ok());
            assert!(check_controls(&guest, &default, PROTOCOL_RON_V16).is_err());
            assert!(check_controls(&default, &guest, PROTOCOL_RON_V16).is_err());
        }
    }
}
