// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::super::{DiskOps, Dkioc, DKIOC};
use super::Discard;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::sync::Arc;

const DKIOC_CANFREE: i32 = DKIOC | 60;
const DKIOCFREE: i32 = DKIOC | 50;

pub(in crate::blkdev) fn probe(file: &Arc<File>) -> Option<Discard> {
    let kind = file.metadata().ok()?.file_type();
    if kind.is_file() {
        // F_FREESP has no non-destructive capability query.
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: fstatvfs fills stat on success.
        if unsafe { libc::fstatvfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: fstatvfs succeeded above.
        let stat = unsafe { stat.assume_init() };
        return stat
            .f_basetype
            .map(|b| b as u8)
            .starts_with(b"zfs\0")
            .then_some(freesp);
    }
    if !kind.is_char_device()
        || Dkioc(Arc::clone(file)).drive_name().ok()? != "zvol"
    {
        return None;
    }
    let mut enabled = 0i32;
    // SAFETY: DKIOC_CANFREE copies out one int.
    unsafe {
        vmm_api_common::ioctl(
            file.as_raw_fd(),
            DKIOC_CANFREE,
            std::ptr::from_mut(&mut enabled).cast(),
        )
    }
    .ok()?;
    (enabled != 0).then_some(unmap)
}

fn freesp(file: &File, start: u64, len: u64) -> io::Result<()> {
    // SAFETY: flock consists entirely of integer fields. The range
    // fits off_t and is nonempty after validation in apply.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = start as _;
    lock.l_len = len as _;
    // SAFETY: F_FREESP takes a pointer to a native flock.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FREESP, &mut lock) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// sys/dkio.h dkioc_free_list_t with one inline dkioc_free_list_ext_t.
#[repr(C)]
struct FreeList {
    flags: u64,
    num_exts: u64,
    offset: u64,
    start: u64,
    len: u64,
}

fn unmap(file: &File, start: u64, len: u64) -> io::Result<()> {
    let mut list = FreeList {
        flags: 0,
        num_exts: 1,
        offset: 0,
        start,
        len,
    };
    // SAFETY: the list contains exactly the one extent DKIOCFREE copies in.
    unsafe {
        vmm_api_common::ioctl(
            file.as_raw_fd(),
            DKIOCFREE,
            std::ptr::from_mut(&mut list).cast(),
        )
    }?;
    Ok(())
}
