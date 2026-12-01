// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The files in a snapshot directory, and the checks a restore runs on
//! them before any byte reaches the VM.
//!
//! ```text
//! manifest.json   the shape, the sizes and a CRC-32 per file region
//! state.json      vCPU, kernel device, emulated device and clock state
//! memory.img      guest RAM, the regions back to back, zero runs as holes
//! ```
//!
//! The host renames `manifest.json` into place last, so a directory
//! without one is an unfinished save and is refused. Every field read
//! back is treated as hostile: the sizes are capped before anything is
//! allocated, and the shape must equal the VM this process built.

use serde::{Deserialize, Serialize};

use vmm_devices::lifecycle::{DeviceStatePayload, PlatformStatePayload};
use vmm_vmstate::cpu::CpuFeatures;
use vmm_vmstate::xsave::XsaveLayout;
use vmm_vmstate::{KernelState, TimeData};

pub const MANIFEST_FILE: &str = "manifest.json";
pub const STATE_FILE: &str = "state.json";
pub const MEMORY_FILE: &str = "memory.img";

/// What `format` must say.
pub const FORMAT: &str = "firehyve-snapshot";
/// Bumped with any change a reader of the old layout would misread.
pub const VERSION: u32 = 1;

/// The largest manifest read back. A real one is a few KiB.
pub const MANIFEST_MAX: u64 = 64 * 1024;
/// The largest state file read back. A 64-vCPU guest with AVX-512 is
/// about 5 MiB of JSON.
pub const STATE_MAX: u64 = 32 * 1024 * 1024;
/// Device and memory region counts a manifest may name.
pub const DEVICES_MAX: usize = 64;
pub const REGIONS_MAX: usize = 8;

/// The commit record of one save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    /// The firehyve that wrote it. Logged, never compared.
    pub vmm: String,
    pub machine: MachineShape,
    pub state: FileDigest,
    pub memory: MemoryImage,
}

/// What the restoring VM must have been started as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineShape {
    pub num_cpus: u32,
    pub max_cpus: u32,
    pub mem_size: u64,
    /// Every device with state, by registry id, sorted.
    pub devices: Vec<DeviceIdent>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct DeviceIdent {
    pub id: String,
    /// The device's `type_name()`.
    pub kind: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDigest {
    pub len: u64,
    pub crc32: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryImage {
    pub len: u64,
    pub regions: Vec<MemRegion>,
}

/// One guest RAM region and where it sits in `memory.img`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemRegion {
    pub gpa: u64,
    pub len: u64,
    pub offset: u64,
    pub crc32: u32,
}

/// Everything but the RAM.
#[cfg_attr(target_os = "freebsd", allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedState {
    pub time: TimeData,
    /// The saving host's XSAVE layout, which the FPU areas are in.
    pub xsave: XsaveLayout,
    /// What the guest was shown, after the CPU baseline mask.
    pub cpu_features: CpuFeatures,
    pub kernel: KernelState,
    /// PCI devices, by address.
    pub devices: Vec<DeviceStatePayload>,
    /// Devices with no PCI address, by registry id.
    pub platform: Vec<PlatformStatePayload>,
}

/// The VM this process built, as a restore compares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalShape {
    pub machine: MachineShape,
    /// `(gpa, len)` of each guest RAM region, ascending.
    pub ram: Vec<(u64, u64)>,
}

/// Why a snapshot directory cannot be restored.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("snapshot refused: {0}")]
pub struct Refused(pub String);

fn refuse(why: impl Into<String>) -> Refused {
    Refused(why.into())
}

impl Manifest {
    /// Parse a manifest read from disk. `bytes` is already capped at
    /// [`MANIFEST_MAX`] by the caller.
    pub fn parse(bytes: &[u8]) -> Result<Self, Refused> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|e| refuse(format!("{MANIFEST_FILE}: {e}")))?;
        if manifest.format != FORMAT {
            return Err(refuse(format!(
                "{MANIFEST_FILE} is not a {FORMAT} manifest"
            )));
        }
        if manifest.version != VERSION {
            return Err(refuse(format!(
                "{MANIFEST_FILE} is version {}, this firehyve reads {VERSION}",
                manifest.version
            )));
        }
        Ok(manifest)
    }

    /// Check the manifest against this VM and the files on disk.
    ///
    /// `state_len` and `memory_len` are the files' sizes from `fstat`.
    pub fn check(
        &self,
        local: &LocalShape,
        state_len: u64,
        memory_len: u64,
    ) -> Result<(), Refused> {
        check_shape(&self.machine, &local.machine)?;
        if self.state.len != state_len {
            return Err(refuse(format!(
                "{STATE_FILE} is {state_len} bytes, the manifest says {}",
                self.state.len
            )));
        }
        if state_len > STATE_MAX {
            return Err(refuse(format!(
                "{STATE_FILE} is {state_len} bytes, more than {STATE_MAX}"
            )));
        }
        if self.memory.len != memory_len {
            return Err(refuse(format!(
                "{MEMORY_FILE} is {memory_len} bytes, the manifest says {}",
                self.memory.len
            )));
        }
        check_regions(&self.memory, &local.ram)
    }
}

fn check_shape(
    saved: &MachineShape,
    local: &MachineShape,
) -> Result<(), Refused> {
    if saved.devices.len() > DEVICES_MAX {
        return Err(refuse(format!(
            "the manifest names {} devices, more than {DEVICES_MAX}",
            saved.devices.len()
        )));
    }
    let same = |what: &str, saved: u64, local: u64| {
        if saved == local {
            Ok(())
        } else {
            Err(refuse(format!(
                "the snapshot has {what} {saved}, this VM was started with \
                 {local}"
            )))
        }
    };
    same("vCPUs", saved.num_cpus.into(), local.num_cpus.into())?;
    same("vCPU slots", saved.max_cpus.into(), local.max_cpus.into())?;
    same("memory bytes", saved.mem_size, local.mem_size)?;
    let mut have = saved.devices.clone();
    have.sort();
    if have != local.devices {
        let only_saved: Vec<String> = have
            .iter()
            .filter(|d| !local.devices.contains(d))
            .map(|d| format!("{}({})", d.id, d.kind))
            .collect();
        let only_here: Vec<String> = local
            .devices
            .iter()
            .filter(|d| !have.contains(d))
            .map(|d| format!("{}({})", d.id, d.kind))
            .collect();
        return Err(refuse(format!(
            "device set differs: only in the snapshot {only_saved:?}, only \
             here {only_here:?}"
        )));
    }
    Ok(())
}

/// The regions must be this VM's RAM exactly, in order, packed back to
/// back from offset 0, and fill the image.
fn check_regions(
    image: &MemoryImage,
    ram: &[(u64, u64)],
) -> Result<(), Refused> {
    if image.regions.len() > REGIONS_MAX {
        return Err(refuse(format!(
            "the manifest names {} memory regions, more than {REGIONS_MAX}",
            image.regions.len()
        )));
    }
    let saved: Vec<(u64, u64)> =
        image.regions.iter().map(|r| (r.gpa, r.len)).collect();
    if saved != ram {
        return Err(refuse(format!(
            "memory regions {saved:x?} are not this VM's {ram:x?}"
        )));
    }
    let mut offset: u64 = 0;
    for region in &image.regions {
        if region.offset != offset {
            return Err(refuse(format!(
                "region at {:#x} starts at offset {}, expected {offset}",
                region.gpa, region.offset
            )));
        }
        offset = offset
            .checked_add(region.len)
            .ok_or_else(|| refuse("memory region lengths overflow"))?;
    }
    if offset != image.len {
        return Err(refuse(format!(
            "memory regions cover {offset} bytes of a {}-byte image",
            image.len
        )));
    }
    Ok(())
}

#[cfg_attr(target_os = "freebsd", allow(dead_code))]
impl SavedState {
    /// Parse the state file. `bytes` is capped and its CRC checked by
    /// the caller. The device payloads are checked again by each device
    /// as it restores them.
    pub fn parse(bytes: &[u8], local: &MachineShape) -> Result<Self, Refused> {
        let state: Self = serde_json::from_slice(bytes)
            .map_err(|e| refuse(format!("{STATE_FILE}: {e}")))?;
        let vcpus = state.kernel.vcpus.len();
        if vcpus != local.num_cpus as usize {
            return Err(refuse(format!(
                "{STATE_FILE} carries {vcpus} vCPUs, this VM has {}",
                local.num_cpus
            )));
        }
        let devices = state.devices.len() + state.platform.len();
        if devices > DEVICES_MAX {
            return Err(refuse(format!(
                "{STATE_FILE} carries {devices} device states, more than \
                 {DEVICES_MAX}"
            )));
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn shape() -> MachineShape {
        MachineShape {
            num_cpus: 2,
            max_cpus: 2,
            mem_size: 2 * GIB,
            devices: vec![
                DeviceIdent {
                    id: "lpc/com1".into(),
                    kind: "uart".into(),
                },
                DeviceIdent {
                    id: "virtio-blk@4".into(),
                    kind: "virtio-blk".into(),
                },
            ],
        }
    }

    fn local() -> LocalShape {
        LocalShape {
            machine: shape(),
            ram: vec![(0, GIB), (4 * GIB, GIB)],
        }
    }

    fn manifest() -> Manifest {
        Manifest {
            format: FORMAT.into(),
            version: VERSION,
            vmm: "firehyve test".into(),
            machine: shape(),
            state: FileDigest { len: 100, crc32: 7 },
            memory: MemoryImage {
                len: 2 * GIB,
                regions: vec![
                    MemRegion {
                        gpa: 0,
                        len: GIB,
                        offset: 0,
                        crc32: 1,
                    },
                    MemRegion {
                        gpa: 4 * GIB,
                        len: GIB,
                        offset: GIB,
                        crc32: 2,
                    },
                ],
            },
        }
    }

    fn check(m: &Manifest) -> Result<(), Refused> {
        m.check(&local(), 100, 2 * GIB)
    }

    fn reason(m: &Manifest) -> String {
        check(m).expect_err("must be refused").0
    }

    #[test]
    fn a_manifest_round_trips_and_matches_its_vm() {
        let m = manifest();
        let bytes = serde_json::to_vec_pretty(&m).expect("encode");
        let back = Manifest::parse(&bytes).expect("decode");
        assert_eq!(back, m);
        check(&back).expect("same shape");
    }

    #[test]
    fn another_format_or_version_is_refused() {
        let mut m = manifest();
        m.format = "rshyve-migration".into();
        let bytes = serde_json::to_vec(&m).expect("encode");
        assert!(Manifest::parse(&bytes).is_err());

        let mut m = manifest();
        m.version = VERSION + 1;
        let bytes = serde_json::to_vec(&m).expect("encode");
        let err = Manifest::parse(&bytes).expect_err("future version");
        assert!(err.0.contains("version"), "{err}");
    }

    #[test]
    fn an_unknown_field_is_refused() {
        let mut value = serde_json::to_value(manifest()).expect("encode");
        value["memory"]["regions"][0]["host_addr"] = 0xdead.into();
        let bytes = serde_json::to_vec(&value).expect("encode");
        assert!(Manifest::parse(&bytes).is_err());
    }

    #[test]
    fn garbage_is_refused_not_a_panic() {
        for bytes in [&b""[..], b"{", b"null", b"[]", &[0xff, 0xfe, 0x00]] {
            assert!(Manifest::parse(bytes).is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn another_cpu_or_memory_shape_is_refused() {
        let mut m = manifest();
        m.machine.num_cpus = 4;
        assert!(reason(&m).contains("vCPUs"));
        let mut m = manifest();
        m.machine.max_cpus = 8;
        assert!(reason(&m).contains("vCPU slots"));
        let mut m = manifest();
        m.machine.mem_size = 4 * GIB;
        assert!(reason(&m).contains("memory bytes"));
    }

    #[test]
    fn another_device_set_is_refused_and_named() {
        let mut m = manifest();
        m.machine.devices[1].kind = "virtio-net-viona".into();
        let why = reason(&m);
        assert!(why.contains("device set differs"), "{why}");
        assert!(why.contains("virtio-net-viona"), "{why}");
    }

    #[test]
    fn the_device_order_does_not_matter() {
        let mut m = manifest();
        m.machine.devices.reverse();
        check(&m).expect("a set, not a list");
    }

    #[test]
    fn a_region_this_vm_does_not_have_is_refused() {
        let mut m = manifest();
        m.memory.regions[1].gpa = 8 * GIB;
        assert!(reason(&m).contains("memory regions"));
    }

    #[test]
    fn overlapping_or_gapped_offsets_are_refused() {
        let mut m = manifest();
        m.memory.regions[1].offset = GIB - 4096;
        assert!(reason(&m).contains("offset"));
        let mut m = manifest();
        m.memory.regions[1].offset = GIB + 4096;
        assert!(reason(&m).contains("offset"));
    }

    #[test]
    fn an_image_that_is_not_the_regions_is_refused() {
        let mut m = manifest();
        m.memory.len = 3 * GIB;
        let err = m.check(&local(), 100, 3 * GIB).expect_err("too long");
        assert!(err.0.contains("cover"), "{err}");
    }

    #[test]
    fn a_file_the_wrong_size_is_refused() {
        let m = manifest();
        let err = m.check(&local(), 100, GIB).expect_err("short image");
        assert!(err.0.contains(MEMORY_FILE), "{err}");
        let err = m.check(&local(), 99, 2 * GIB).expect_err("short state");
        assert!(err.0.contains(STATE_FILE), "{err}");
    }

    #[test]
    fn a_state_file_past_the_cap_is_refused() {
        let mut m = manifest();
        m.state.len = STATE_MAX + 1;
        let err = m
            .check(&local(), STATE_MAX + 1, 2 * GIB)
            .expect_err("too big");
        assert!(err.0.contains("more than"), "{err}");
    }

    #[test]
    fn too_many_regions_or_devices_are_refused_before_they_are_walked() {
        let mut m = manifest();
        m.memory.regions = vec![m.memory.regions[0]; REGIONS_MAX + 1];
        assert!(reason(&m).contains("more than"));
        let mut m = manifest();
        m.machine.devices = vec![m.machine.devices[0].clone(); DEVICES_MAX + 1];
        assert!(reason(&m).contains("more than"));
    }

    #[test]
    fn region_lengths_that_overflow_are_refused() {
        let local = LocalShape {
            machine: shape(),
            ram: vec![(0, u64::MAX), (4 * GIB, 2)],
        };
        let mut m = manifest();
        m.memory.regions[0].len = u64::MAX;
        m.memory.regions[1].len = 2;
        m.memory.regions[1].offset = u64::MAX;
        let err = m.check(&local, 100, 2 * GIB).expect_err("overflow");
        assert!(err.0.contains("overflow"), "{err}");
    }

    #[test]
    fn a_state_with_the_wrong_vcpu_count_is_refused() {
        let state = serde_json::json!({
            "time": { "vmm_time": [] },
            "xsave": { "size": 0, "components": [] },
            "cpu_features": {
                "leaf1_ecx": 0, "leaf1_edx": 0, "leaf7_ebx": 0,
                "leaf7_ecx": 0, "leaf7_edx": 0, "xcr0": 3
            },
            "kernel": { "vcpus": [], "devices": [] },
            "devices": [],
            "platform": []
        });
        let bytes = serde_json::to_vec(&state).expect("encode");
        match SavedState::parse(&bytes, &shape()) {
            Err(err) => assert!(err.0.contains("vCPUs"), "{err}"),
            Ok(_) => panic!("no vCPUs for a 2-vCPU VM"),
        }
    }

    #[test]
    fn a_saved_state_round_trips_through_json() {
        use vmm_devices::lifecycle::{
            DeviceMigrateState, UartMigrateState, VirtioMigrateState, WireBdf,
        };
        let vcpu = |id| vmm_vmstate::VcpuStatePayload {
            vcpuid: id,
            registers: vec![1, 2, 3],
            msrs: vec![4; 32],
            fpu: vec![0xab; 1024],
            lapic: vec![5; 64],
            vmm_arch: vec![6; 16],
            run_state: 1,
            sipi_vector: 0,
            pmu_amd: None,
        };
        let state = SavedState {
            time: TimeData {
                vmm_time: vec![9; 48],
            },
            xsave: serde_json::from_value(serde_json::json!({
                "size": 0, "components": []
            }))
            .expect("layout"),
            cpu_features: CpuFeatures {
                leaf1_ecx: 1,
                leaf1_edx: 2,
                leaf7_ebx: 3,
                leaf7_ecx: 4,
                leaf7_edx: 5,
                xcr0: 7,
            },
            kernel: KernelState {
                vcpus: vec![vcpu(0), vcpu(1)],
                devices: Vec::new(),
            },
            devices: vec![DeviceStatePayload {
                bdf: WireBdf {
                    bus: 0,
                    dev: 4,
                    func: 0,
                },
                state: Some(DeviceMigrateState::Virtio(
                    VirtioMigrateState::default(),
                )),
            }],
            platform: vec![PlatformStatePayload {
                id: "lpc/com1".into(),
                state: DeviceMigrateState::Uart(UartMigrateState {
                    rx: b"queued".to_vec(),
                    ..UartMigrateState::default()
                }),
            }],
        };
        let bytes = serde_json::to_vec(&state).expect("encode");
        let back = SavedState::parse(&bytes, &shape()).expect("decode");
        assert_eq!(back, state);
    }
}
