// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Write a paused VM into the three files the host opened.

use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::time::Instant;

use vmm_virtio::vsock::control::SnapshotFiles;
#[cfg(not(target_os = "freebsd"))]
use vmm_vmstate::kernel;
#[cfg(not(target_os = "freebsd"))]
use vmm_vmstate::xsave::XsaveLayout;

#[cfg(not(target_os = "freebsd"))]
use super::format::SavedState;
use super::format::{
    FileDigest, MachineShape, Manifest, FORMAT, MANIFEST_FILE, MEMORY_FILE,
    STATE_FILE, STATE_MAX, VERSION,
};
use super::{devices, memory, Vm};

/// What a save reports back on the control line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub state: FileDigest,
    pub memory_len: u64,
    pub regions: usize,
    pub elapsed_ms: u64,
}

/// Each file must be a regular file the host opened for writing, and
/// empty: a save never appends to an older one.
fn check_file(name: &str, file: &File) -> Result<(), String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("{name}: cannot stat: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{name}: not a regular file"));
    }
    if meta.len() != 0 {
        return Err(format!("{name}: not empty ({} bytes)", meta.len()));
    }
    // The write below would fail anyway; this says why up front.
    let flags = rustix::fs::fcntl_getfl(file)
        .map_err(|e| format!("{name}: cannot read the open flags: {e}"))?;
    if flags & rustix::fs::OFlags::ACCMODE == rustix::fs::OFlags::RDONLY {
        return Err(format!("{name}: not open for writing"));
    }
    Ok(())
}

/// The three files must be three files: two descriptors for one inode
/// would let the writes overwrite each other under a save that reports
/// success.
fn check_distinct(files: &[(&str, &File)]) -> Result<(), String> {
    let mut seen: Vec<(&str, (u64, u64))> = Vec::new();
    for &(name, file) in files {
        let meta = file
            .metadata()
            .map_err(|e| format!("{name}: cannot stat: {e}"))?;
        let id = (meta.dev(), meta.ino());
        if let Some((other, _)) = seen.iter().find(|(_, s)| *s == id) {
            return Err(format!("{name}: the same file as {other}"));
        }
        seen.push((name, id));
    }
    Ok(())
}

/// Refuse a state the restore would refuse, before anything commits.
fn check_state_len(len: usize) -> Result<(), String> {
    if len as u64 > STATE_MAX {
        return Err(format!(
            "{STATE_FILE}: {len} bytes, larger than a restore takes \
             ({STATE_MAX})"
        ));
    }
    Ok(())
}

fn write_synced(name: &str, file: &File, bytes: &[u8]) -> Result<(), String> {
    file.write_all_at(bytes, 0)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("{name}: {e}"))
}

/// Save the VM. The vCPUs are paused and every device is quiesced.
///
/// The manifest is written last. The host renames it into place after
/// this returns, which is what commits the snapshot.
#[cfg(not(target_os = "freebsd"))]
pub fn save(vm: &Vm, files: &SnapshotFiles) -> Result<Saved, String> {
    let started = Instant::now();
    check_files(vm, files)?;

    let hdl = &vm.hdl;
    let time =
        kernel::export_time_data(hdl, &vm.log).map_err(|e| e.to_string())?;
    let xsave = XsaveLayout::local(hdl).map_err(|e| e.to_string())?;
    let kernel =
        kernel::export_device_state(hdl, vm.num_cpus, &xsave, true, &vm.log)
            .map_err(|e| e.to_string())?;
    let (pci, platform) =
        devices::export(&vm.registry).map_err(|e| e.to_string())?;
    let state = SavedState {
        time,
        xsave,
        cpu_features: vmm_vmstate::cpu::local_features(vm.cpu_baseline),
        kernel,
        devices: pci,
        platform,
    };
    let state_bytes =
        serde_json::to_vec(&state).map_err(|e| format!("{STATE_FILE}: {e}"))?;
    write_files(vm, files, &state_bytes, started)
}

/// Refuse files a save would clobber or could not write, and a VM with
/// a device that cannot be saved.
pub(super) fn check_files(
    vm: &Vm,
    files: &SnapshotFiles,
) -> Result<(), String> {
    check_file(MEMORY_FILE, &files.memory)?;
    check_file(STATE_FILE, &files.state)?;
    check_file(MANIFEST_FILE, &files.manifest)?;
    check_distinct(&[
        (MEMORY_FILE, &files.memory),
        (STATE_FILE, &files.state),
        (MANIFEST_FILE, &files.manifest),
    ])?;
    match devices::blocker(&vm.registry) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// Write the state, then guest RAM, then the manifest that commits them.
pub(super) fn write_files(
    vm: &Vm,
    files: &SnapshotFiles,
    state_bytes: &[u8],
    started: Instant,
) -> Result<Saved, String> {
    check_state_len(state_bytes.len())?;
    write_synced(STATE_FILE, &files.state, state_bytes)?;
    let state_digest = FileDigest {
        len: state_bytes.len() as u64,
        crc32: crc32fast::hash(state_bytes),
    };

    let image = memory::save(&vm.physmap, &vm.ram(), &files.memory)
        .and_then(|image| files.memory.sync_all().map(|()| image))
        .map_err(|e| format!("{MEMORY_FILE}: {e}"))?;

    let manifest = Manifest {
        format: FORMAT.to_string(),
        version: VERSION,
        vmm: vm.vmm.clone(),
        machine: MachineShape {
            num_cpus: vm.num_cpus,
            max_cpus: vm.max_cpus,
            mem_size: vm.mem_size,
            devices: devices::identities(&vm.registry),
        },
        state: state_digest,
        memory: image.clone(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("{MANIFEST_FILE}: {e}"))?;
    write_synced(MANIFEST_FILE, &files.manifest, &manifest_bytes)?;

    Ok(Saved {
        state: state_digest,
        memory_len: image.len,
        regions: image.regions.len(),
        elapsed_ms: u64::try_from(started.elapsed().as_millis())
            .unwrap_or(u64::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_writable_file_is_accepted() {
        let file = tempfile::tempfile().expect("tempfile");
        check_file("memory.img", &file).expect("fresh file");
    }

    #[test]
    fn a_file_with_bytes_in_it_is_refused() {
        let file = tempfile::tempfile().expect("tempfile");
        file.write_all_at(b"old", 0).expect("write");
        let err = check_file("memory.img", &file).expect_err("not empty");
        assert!(err.contains("not empty"), "{err}");
    }

    #[test]
    fn a_read_only_descriptor_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("m");
        File::create(&path).expect("create");
        let file = File::open(&path).expect("open read-only");
        let err = check_file("memory.img", &file).expect_err("read only");
        assert!(err.contains("not open for writing"), "{err}");
    }

    #[test]
    fn a_directory_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = File::open(dir.path()).expect("open dir");
        let err = check_file("memory.img", &file).expect_err("a directory");
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn one_file_passed_twice_is_refused() {
        let a = tempfile::tempfile().expect("tempfile");
        let b = tempfile::tempfile().expect("tempfile");
        let again = a.try_clone().expect("dup");
        check_distinct(&[("memory.img", &a), ("state.json", &b)])
            .expect("two files");
        let err = check_distinct(&[
            ("memory.img", &a),
            ("state.json", &b),
            ("manifest.json", &again),
        ])
        .expect_err("one inode twice");
        assert!(err.contains("same file as memory.img"), "{err}");
    }

    #[test]
    fn a_state_a_restore_would_refuse_is_refused() {
        let max = usize::try_from(STATE_MAX).expect("fits");
        check_state_len(max).expect("at the cap");
        let err = check_state_len(max + 1).expect_err("over the cap");
        assert!(err.contains("larger than"), "{err}");
    }
}
