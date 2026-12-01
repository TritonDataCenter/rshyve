// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The emulated devices' share of a snapshot, read from and given back
//! to the registry.
//!
//! The device payloads are the live-migration ones, and each device
//! checks its own as it restores it: queue sizes, ring addresses inside
//! guest memory, MSI-X vectors. This file checks that every device
//! gets exactly one payload and no payload names a device this VM does
//! not have.

use std::collections::BTreeSet;
use std::sync::Arc;

use vmm_devices::lifecycle::{
    DeviceStateError, DeviceStatePayload, PlatformStatePayload, WireBdf,
};
use vmm_devices::Lifecycle;
use vmm_machine::DeviceRegistry;

use super::format::{DeviceIdent, Refused};

/// A PCI device with state, under its wire address.
struct PciEntry {
    ident: DeviceIdent,
    bdf: WireBdf,
    device: Arc<dyn Lifecycle>,
}

/// A device with no PCI address, under its registry id.
struct PlatformEntry {
    ident: DeviceIdent,
    device: Arc<dyn Lifecycle>,
}

fn pci_entries(registry: &DeviceRegistry) -> Vec<PciEntry> {
    registry
        .list()
        .into_iter()
        .filter_map(|slot| {
            let bdf = slot.bdf?;
            let device = slot.lifecycle?;
            Some(PciEntry {
                ident: DeviceIdent {
                    id: slot.id,
                    kind: device.type_name().to_string(),
                },
                bdf: bdf.into(),
                device,
            })
        })
        .collect()
}

fn platform_entries(registry: &DeviceRegistry) -> Vec<PlatformEntry> {
    registry
        .list()
        .into_iter()
        .filter(|slot| slot.bdf.is_none())
        .filter_map(|slot| {
            let device = slot.lifecycle?;
            device.migrates_by_id().then(|| PlatformEntry {
                ident: DeviceIdent {
                    id: slot.id,
                    kind: device.type_name().to_string(),
                },
                device,
            })
        })
        .collect()
}

/// Every device a snapshot carries, sorted, for the manifest.
pub fn identities(registry: &DeviceRegistry) -> Vec<DeviceIdent> {
    let mut out: Vec<DeviceIdent> = pci_entries(registry)
        .into_iter()
        .map(|e| e.ident)
        .chain(platform_entries(registry).into_iter().map(|e| e.ident))
        .collect();
    out.sort();
    out
}

/// Why this VM cannot be saved, or `None`.
pub fn blocker(registry: &DeviceRegistry) -> Option<String> {
    let blocking: Vec<String> = registry
        .list()
        .into_iter()
        .filter_map(|slot| {
            let why = match (&slot.pci, &slot.lifecycle) {
                (Some(_), None) => {
                    "a PCI device with no lifecycle carries no state".into()
                }
                (_, Some(lifecycle)) => lifecycle.migration_blocker()?,
                (None, None) => return None,
            };
            Some(format!("{}: {why}", slot.id))
        })
        .collect();
    (!blocking.is_empty())
        .then(|| format!("this VM cannot be saved: {}", blocking.join("; ")))
}

/// Read every device's state. The devices must be paused.
pub fn export(
    registry: &DeviceRegistry,
) -> Result<
    (Vec<DeviceStatePayload>, Vec<PlatformStatePayload>),
    DeviceStateError,
> {
    let pci = pci_entries(registry)
        .into_iter()
        .map(|e| {
            Ok(DeviceStatePayload {
                bdf: e.bdf,
                state: e.device.export_migrate_state()?,
            })
        })
        .collect::<Result<Vec<_>, DeviceStateError>>()?;
    let platform = platform_entries(registry)
        .into_iter()
        .map(|e| {
            let state = e.device.export_migrate_state()?.ok_or_else(|| {
                DeviceStateError::Export(format!(
                    "{} exported no state",
                    e.ident.id
                ))
            })?;
            Ok(PlatformStatePayload {
                id: e.ident.id,
                state,
            })
        })
        .collect::<Result<Vec<_>, DeviceStateError>>()?;
    Ok((pci, platform))
}

/// Give every device the state saved for it. Nothing is restored until
/// the whole set has been matched.
pub fn restore(
    registry: &DeviceRegistry,
    pci: &[DeviceStatePayload],
    platform: &[PlatformStatePayload],
) -> Result<(), Refused> {
    let local_pci = pci_entries(registry);
    let local_platform = platform_entries(registry);

    let mut seen = BTreeSet::new();
    for entry in pci {
        if !local_pci.iter().any(|l| l.bdf == entry.bdf) {
            return Err(Refused(format!(
                "state for {}, where this VM has no device",
                entry.bdf
            )));
        }
        if !seen.insert(entry.bdf) {
            return Err(Refused(format!("two states for {}", entry.bdf)));
        }
    }
    if let Some(missing) = local_pci.iter().find(|l| !seen.contains(&l.bdf)) {
        return Err(Refused(format!(
            "no state for {} ({})",
            missing.ident.id, missing.ident.kind
        )));
    }

    let mut seen = BTreeSet::new();
    for entry in platform {
        if !local_platform.iter().any(|l| l.ident.id == entry.id) {
            return Err(Refused(format!(
                "state for {:?}, which this VM has no device under",
                entry.id
            )));
        }
        if !seen.insert(entry.id.as_str()) {
            return Err(Refused(format!("two states for {:?}", entry.id)));
        }
    }
    if let Some(missing) = local_platform
        .iter()
        .find(|l| !seen.contains(l.ident.id.as_str()))
    {
        return Err(Refused(format!("no state for {}", missing.ident.id)));
    }

    for entry in pci {
        let local = local_pci
            .iter()
            .find(|l| l.bdf == entry.bdf)
            .expect("matched above");
        if entry.state.is_none() && local.device.always_exports_state() {
            return Err(Refused(format!(
                "no state for {} ({}), which always has state",
                local.ident.id, local.ident.kind
            )));
        }
    }
    for entry in pci {
        let Some(state) = &entry.state else {
            continue;
        };
        let local = local_pci
            .iter()
            .find(|l| l.bdf == entry.bdf)
            .expect("matched above");
        local
            .device
            .restore_migrate_state(state)
            .map_err(|e| Refused(format!("{}: {e}", local.ident.id)))?;
    }
    for entry in platform {
        let local = local_platform
            .iter()
            .find(|l| l.ident.id == entry.id)
            .expect("matched above");
        local
            .device
            .restore_migrate_state(&entry.state)
            .map_err(|e| Refused(format!("{}: {e}", local.ident.id)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use vmm_devices::lifecycle::{DeviceMigrateState, UartMigrateState};
    use vmm_machine::RegisteredDevice;

    use super::*;

    /// Holds a UART state, which is the smallest payload to build.
    #[derive(Default)]
    struct Holder {
        state: Mutex<Option<DeviceMigrateState>>,
        by_id: bool,
        always: bool,
    }

    impl Lifecycle for Holder {
        fn type_name(&self) -> &'static str {
            "holder"
        }

        fn migrates_by_id(&self) -> bool {
            self.by_id
        }

        fn always_exports_state(&self) -> bool {
            self.always
        }

        fn export_migrate_state(
            &self,
        ) -> Result<Option<DeviceMigrateState>, DeviceStateError> {
            Ok(self.state.lock().expect("lock").clone())
        }

        fn restore_migrate_state(
            &self,
            state: &DeviceMigrateState,
        ) -> Result<(), DeviceStateError> {
            *self.state.lock().expect("lock") = Some(state.clone());
            Ok(())
        }
    }

    fn uart() -> DeviceMigrateState {
        DeviceMigrateState::Uart(UartMigrateState::default())
    }

    fn registry(pci: &[&str], platform: &[&str]) -> DeviceRegistry {
        let registry = DeviceRegistry::new();
        for slot in pci {
            let holder = Holder {
                state: Mutex::new(Some(uart())),
                by_id: false,
                always: true,
            };
            registry
                .insert(RegisteredDevice::new(
                    format!("holder@{slot}"),
                    vmm_machine::parse_bdf(slot),
                    None,
                    Some(Arc::new(holder) as Arc<dyn Lifecycle>),
                    None,
                ))
                .expect("insert");
        }
        for id in platform {
            let holder = Holder {
                state: Mutex::new(Some(uart())),
                by_id: true,
                always: false,
            };
            vmm_machine::register_platform(&registry, id, Arc::new(holder))
                .expect("register");
        }
        registry
    }

    #[test]
    fn an_export_restores_onto_the_same_shape() {
        let src = registry(&["4", "5"], &["lpc/com1"]);
        let (pci, platform) = export(&src).expect("export");
        assert_eq!(pci.len(), 2);
        assert_eq!(platform.len(), 1);

        let dst = registry(&["4", "5"], &["lpc/com1"]);
        restore(&dst, &pci, &platform).expect("restore");
        assert_eq!(identities(&src), identities(&dst));
    }

    #[test]
    fn a_state_for_a_device_this_vm_lacks_is_refused() {
        let (pci, platform) =
            export(&registry(&["4", "5"], &[])).expect("export");
        let err = restore(&registry(&["4"], &[]), &pci, &platform)
            .expect_err("one device fewer");
        assert!(err.0.contains("no device"), "{err}");
    }

    #[test]
    fn a_device_left_without_state_is_refused() {
        let (pci, platform) = export(&registry(&["4"], &[])).expect("export");
        let err = restore(&registry(&["4", "5"], &[]), &pci, &platform)
            .expect_err("one device more");
        assert!(err.0.contains("no state for holder@5"), "{err}");
    }

    #[test]
    fn two_states_for_one_address_are_refused() {
        let (mut pci, platform) =
            export(&registry(&["4"], &[])).expect("export");
        pci.push(pci[0].clone());
        let err = restore(&registry(&["4"], &[]), &pci, &platform)
            .expect_err("duplicate");
        assert!(err.0.contains("two states"), "{err}");
    }

    #[test]
    fn a_platform_state_under_an_unknown_id_is_refused() {
        let (pci, mut platform) =
            export(&registry(&[], &["lpc/com1"])).expect("export");
        platform[0].id = "lpc/com9".into();
        let err = restore(&registry(&[], &["lpc/com1"]), &pci, &platform)
            .expect_err("unknown id");
        assert!(err.0.contains("lpc/com9"), "{err}");
    }

    #[test]
    fn nothing_is_restored_when_the_set_does_not_match() {
        // The match runs before the first restore, so a refused set
        // leaves every device as it was built.
        let src = registry(&["4", "5"], &[]);
        let (mut pci, platform) = export(&src).expect("export");
        pci[0].state = Some(DeviceMigrateState::Uart(UartMigrateState {
            scr: 0x5a,
            ..UartMigrateState::default()
        }));
        let dst = registry(&["4"], &[]);
        let before = export(&dst).expect("export");
        restore(&dst, &pci, &platform).expect_err("mismatch");
        assert_eq!(export(&dst).expect("export"), before);
    }

    /// A null payload would leave the device at reset under a guest
    /// driver that is still running.
    #[test]
    fn a_null_state_for_a_device_that_always_has_one_is_refused() {
        let (mut pci, platform) =
            export(&registry(&["4"], &[])).expect("export");
        pci[0].state = None;
        let err = restore(&registry(&["4"], &[]), &pci, &platform)
            .expect_err("null state");
        assert!(err.0.contains("always has state"), "{err}");
    }
}
