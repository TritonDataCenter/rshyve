// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Start a VM from a snapshot directory.
//!
//! The files are opened read-only and nothing in the directory is
//! changed, so any number of VMs can restore from one directory at
//! once. Everything runs before the privilege lock and before the vCPU
//! threads start.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[cfg(not(target_os = "freebsd"))]
use vmm_vmstate::kernel::{self, ClockGap};
#[cfg(not(target_os = "freebsd"))]
use vmm_vmstate::xsave::{XsaveLayout, XsavePlan};

#[cfg(not(target_os = "freebsd"))]
use super::format::SavedState;
use super::format::{
    LocalShape, MachineShape, Manifest, Refused, MANIFEST_FILE, MANIFEST_MAX,
    MEMORY_FILE, STATE_FILE, STATE_MAX,
};
#[cfg(not(target_os = "freebsd"))]
use super::memory;
use super::{devices, Vm};
#[cfg(not(target_os = "freebsd"))]
use vmm_machine::VmPause;

/// A snapshot directory, opened and its manifest parsed. Nothing is
/// compared with the VM yet: that needs the VM built.
pub struct Opened {
    manifest: Manifest,
    state: File,
    memory: File,
}

/// Open one file of the directory. A symlink is refused, so the
/// directory cannot point the restore at a file outside it. O_NONBLOCK
/// keeps a FIFO from holding the open before the regular-file check;
/// it does nothing to reads of a regular file.
fn open_in(dir: &Path, name: &str) -> Result<File, Refused> {
    let path = dir.join(name);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| Refused(format!("{}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| Refused(format!("{}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(Refused(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// Read at most `max` bytes, refusing a file that holds more.
fn read_capped(name: &str, file: &File, max: u64) -> Result<Vec<u8>, Refused> {
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Refused(format!("{name}: {e}")))?;
    if bytes.len() as u64 > max {
        return Err(Refused(format!("{name} is larger than {max} bytes")));
    }
    Ok(bytes)
}

fn file_len(name: &str, file: &File) -> Result<u64, Refused> {
    file.metadata()
        .map(|m| m.len())
        .map_err(|e| Refused(format!("{name}: {e}")))
}

impl Opened {
    /// Open the three files and parse the manifest. A directory with no
    /// manifest is a save that never finished, and is refused.
    pub fn open(dir: &Path) -> Result<Self, Refused> {
        let manifest_file = open_in(dir, MANIFEST_FILE)?;
        let manifest = Manifest::parse(&read_capped(
            MANIFEST_FILE,
            &manifest_file,
            MANIFEST_MAX,
        )?)?;
        Ok(Self {
            manifest,
            state: open_in(dir, STATE_FILE)?,
            memory: open_in(dir, MEMORY_FILE)?,
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Check the snapshot against `machine` and read its state. Still
    /// nothing is written to the VM.
    /// The state file's bytes, once the manifest matches this VM and
    /// the file matches the manifest.
    pub(super) fn state_bytes(&self, vm: &Vm) -> Result<Vec<u8>, Refused> {
        let local = LocalShape {
            machine: vm_shape(vm),
            ram: vm.ram(),
        };
        self.manifest.check(
            &local,
            file_len(STATE_FILE, &self.state)?,
            file_len(MEMORY_FILE, &self.memory)?,
        )?;
        let bytes = read_capped(STATE_FILE, &self.state, STATE_MAX)?;
        let crc = crc32fast::hash(&bytes);
        if crc != self.manifest.state.crc32 {
            return Err(Refused(format!(
                "{STATE_FILE} has CRC {crc:#010x}, the manifest says {:#010x}",
                self.manifest.state.crc32
            )));
        }
        Ok(bytes)
    }

    /// The memory file as a copy-on-write RAM image for a new VM.
    #[cfg(target_os = "freebsd")]
    pub fn ram_image(
        &self,
    ) -> anyhow::Result<std::sync::Arc<vmm_core::hdl::RamImage>> {
        let regions = self
            .manifest
            .memory
            .regions
            .iter()
            .map(|r| vmm_core::hdl::RamImageRegion {
                gpa: r.gpa,
                len: r.len,
                offset: r.offset,
            })
            .collect();
        Ok(std::sync::Arc::new(vmm_core::hdl::RamImage {
            file: self.memory.try_clone()?,
            regions,
        }))
    }

    #[cfg(not(target_os = "freebsd"))]
    fn checked(&self, vm: &Vm) -> Result<SavedState, Refused> {
        let bytes = self.state_bytes(vm)?;
        let state = SavedState::parse(&bytes, &vm_shape(vm))?;
        check_cpu(&state.cpu_features, vm)?;
        state
            .xsave
            .validate()
            .map_err(|e| Refused(format!("saved XSAVE layout: {e}")))?;
        Ok(state)
    }

    #[cfg(not(target_os = "freebsd"))]
    pub fn apply(
        self,
        vm: &Vm,
        machine: &vmm_core::machine::Machine,
        vmexit_on_hlt: bool,
    ) -> anyhow::Result<()> {
        let state = self.checked(vm)?;
        let hdl = &vm.hdl;
        let local_xsave = XsaveLayout::local(hdl)?;
        let plan = XsavePlan {
            source: &state.xsave,
            local: &local_xsave,
            guest: u64::from(state.cpu_features.xcr0),
        };
        plan.check().map_err(|e| Refused(format!("XSAVE: {e}")))?;

        // The reset sets the VMCS/VMCB host-state fields; the import
        // then writes every guest-state field over it.
        for vcpu in machine.vcpus() {
            vmm_machine::activate_one(vcpu, vmexit_on_hlt)?;
            vcpu.reboot_state().map_err(|e| {
                anyhow::anyhow!("failed to reset vCPU {}: {e}", vcpu.id())
            })?;
        }
        vm.gate.pause()?;

        memory::load(&vm.physmap, &self.manifest.memory, &self.memory)
            .map_err(|e| anyhow::anyhow!("{MEMORY_FILE}: {e}"))?;
        kernel::import_time_data(hdl, &state.time, ClockGap::Frozen, &vm.log)?;
        kernel::import_before_devices(
            hdl,
            state.kernel,
            vm.num_cpus,
            &plan,
            true,
            &vm.log,
            || -> anyhow::Result<()> {
                Ok(devices::restore(
                    &vm.registry,
                    &state.devices,
                    &state.platform,
                )?)
            },
        )
    }
}

/// The shape a state file is checked against.
pub(super) fn vm_shape(vm: &Vm) -> MachineShape {
    MachineShape {
        num_cpus: vm.num_cpus,
        max_cpus: vm.max_cpus,
        mem_size: vm.mem_size,
        devices: devices::identities(&vm.registry),
    }
}

/// Refuse a guest that was shown CPU features this host lacks.
pub(super) fn check_cpu(
    saved: &vmm_vmstate::cpu::CpuFeatures,
    vm: &Vm,
) -> Result<(), Refused> {
    let here = vmm_vmstate::cpu::local_features(vm.cpu_baseline);
    let missing = vmm_vmstate::cpu::missing(saved, &here);
    if missing.is_empty() {
        return Ok(());
    }
    Err(Refused(format!(
        "the guest was shown CPU features this host lacks: {missing}"
    )))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn a_directory_without_a_manifest_is_an_unfinished_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in [STATE_FILE, MEMORY_FILE] {
            File::create(dir.path().join(name)).expect("create");
        }
        let err = Opened::open(dir.path()).err().expect("no manifest");
        assert!(err.0.contains(MANIFEST_FILE), "{err}");
    }

    #[test]
    fn a_manifest_that_is_a_symlink_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::NamedTempFile::new().expect("outside file");
        std::os::unix::fs::symlink(
            outside.path(),
            dir.path().join(MANIFEST_FILE),
        )
        .expect("symlink");
        let err = Opened::open(dir.path()).err().expect("symlink");
        assert!(err.0.contains(MANIFEST_FILE), "{err}");
    }

    #[test]
    fn an_oversized_manifest_is_refused_before_it_is_parsed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut file =
            File::create(dir.path().join(MANIFEST_FILE)).expect("create");
        file.write_all(&vec![b' '; MANIFEST_MAX as usize + 1])
            .expect("write");
        let err = Opened::open(dir.path()).err().expect("too large");
        assert!(err.0.contains("larger than"), "{err}");
    }

    #[test]
    fn a_manifest_that_is_a_fifo_is_refused_without_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(MANIFEST_FILE);
        let c_path = std::ffi::CString::new(
            std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()),
        )
        .expect("a path without NUL");
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(Opened::open(&root).err().map(|e| e.0));
        });
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("open returned")
            .expect("a FIFO is refused");
        assert!(err.contains("not a regular file"), "{err}");
    }
}
