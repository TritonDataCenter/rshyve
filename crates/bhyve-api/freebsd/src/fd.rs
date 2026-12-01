// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The `/dev/vmmctl` and `/dev/vmm/<name>` handles.

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};

use crate::{
    vmmctl_vm_create, vmmctl_vm_destroy, VMMCTL_VM_CREATE, VMMCTL_VM_DESTROY,
    VM_MAX_NAMELEN,
};

pub const VMM_PATH_PREFIX: &str = "/dev/vmm";
pub const VMM_CTL_PATH: &str = "/dev/vmmctl";

/// # Safety
///
/// `data` must point at the struct `cmd` names.
unsafe fn ioctl<T>(fd: RawFd, cmd: u64, data: *mut T) -> Result<i32> {
    // SAFETY: the caller vouches for `data`.
    match unsafe { libc::ioctl(fd, cmd as libc::c_ulong, data) } {
        -1 => Err(Error::last_os_error()),
        other => Ok(other),
    }
}

/// A VM name as the kernel takes it, NUL padded.
fn vm_name(name: &str) -> Result<[u8; VM_MAX_NAMELEN + 1]> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > VM_MAX_NAMELEN || bytes.contains(&0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("VM name must be 1 to {VM_MAX_NAMELEN} bytes without NUL"),
        ));
    }
    let mut out = [0u8; VM_MAX_NAMELEN + 1];
    out[..bytes.len()].copy_from_slice(bytes);
    Ok(out)
}

pub struct VmmCtlFd(File);

impl VmmCtlFd {
    pub fn open() -> Result<Self> {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(VMM_CTL_PATH)?;
        Ok(Self(f))
    }

    pub fn vm_create(&self, name: &str) -> Result<()> {
        let mut req = vmmctl_vm_create {
            name: vm_name(name)?,
            reserved: [0; 16],
        };
        // SAFETY: vmmctl_vm_create is the struct VMMCTL_VM_CREATE takes.
        unsafe { ioctl(self.0.as_raw_fd(), VMMCTL_VM_CREATE, &mut req) }?;
        Ok(())
    }

    pub fn vm_destroy(&self, name: &str) -> Result<()> {
        let mut req = vmmctl_vm_destroy {
            name: vm_name(name)?,
            reserved: [0; 16],
        };
        // SAFETY: vmmctl_vm_destroy is the struct VMMCTL_VM_DESTROY takes.
        unsafe { ioctl(self.0.as_raw_fd(), VMMCTL_VM_DESTROY, &mut req) }?;
        Ok(())
    }
}

pub struct VmmFd(File);

impl VmmFd {
    pub fn open(name: &str) -> Result<Self> {
        vm_name(name)?;
        let path = format!("{VMM_PATH_PREFIX}/{name}");
        let f = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self(f))
    }

    /// Issue an ioctl against this VM.
    ///
    /// # Safety
    ///
    /// `data` must point at the struct `cmd` names, valid for whatever
    /// the kernel copies in and out.
    pub unsafe fn ioctl<T>(&self, cmd: u64, data: *mut T) -> Result<i32> {
        // SAFETY: passed on from the caller.
        unsafe { ioctl(self.0.as_raw_fd(), cmd, data) }
    }
}

impl AsRawFd for VmmFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl AsFd for VmmFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
