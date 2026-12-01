// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The device ID a disk answers `VIRTIO_BLK_T_GET_ID` with: C bhyve's,
//! so every disk of a VM has its own, and a guest moved from C bhyve
//! keeps the IDs it had.
//!
//! C bhyve's source is `usr/src/cmd/bhyve/common/pci_virtio_block.c`.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use md5::{Digest, Md5};

use super::VIRTIO_BLK_ID_BYTES;

/// The device ID a disk answers `VIRTIO_BLK_T_GET_ID` with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockId(pub(super) [u8; VIRTIO_BLK_ID_BYTES]);

impl BlockId {
    /// What every disk answered before a migration or a snapshot
    /// carried the ID, so what a guest saw whose state carries none.
    pub(super) const UNCARRIED: Self = Self(*b"vmm-virtio-blk\0\0\0\0\0\0");

    /// C bhyve's ID for a disk: `serial` when the spec gives one, else
    /// `BHYVE-` and the first six bytes of the MD5 of `path`, the
    /// backing path exactly as the spec gives it.
    pub fn bhyve(serial: Option<&str>, path: &Path) -> Self {
        let mut id = [0; VIRTIO_BLK_ID_BYTES];
        let text = match serial {
            Some(serial) => serial.as_bytes().to_vec(),
            None => {
                let d = Md5::digest(path.as_os_str().as_bytes());
                format!(
                    "BHYVE-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}",
                    d[0], d[1], d[2], d[3], d[4], d[5]
                )
                .into_bytes()
            }
        };
        // strlcpy() and snprintf() into a zeroed buffer of 20 bytes and
        // a NUL: cut to 20 bytes and NUL-padded.
        let n = text.len().min(VIRTIO_BLK_ID_BYTES);
        id[..n].copy_from_slice(&text[..n]);
        Self(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZVOL: &str =
        "/dev/zvol/rdsk/zones/9e1d7c3a-5b2f-4a68-8c0d-1f2e3a4b5c6d";

    fn of_path(path: &str) -> BlockId {
        BlockId::bhyve(None, Path::new(path))
    }

    /// The first six bytes of each path's MD5, as C bhyve formats
    /// them.
    #[test]
    fn the_id_of_a_path_is_c_bhyve_s() {
        assert_eq!(
            &of_path(&format!("{ZVOL}/disk0")).0,
            b"BHYVE-3A64-7960-BD73"
        );
        assert_eq!(
            &of_path(&format!("{ZVOL}/disk1")).0,
            b"BHYVE-6F95-EAE2-FE81"
        );
        assert_eq!(
            &of_path(&format!("{ZVOL}/disk2")).0,
            b"BHYVE-B9BE-5D94-12FD"
        );
    }

    /// C bhyve hashes the path as it was given, not the file it names.
    #[test]
    fn the_path_is_hashed_as_written() {
        assert_ne!(
            of_path(&format!("{ZVOL}/disk0")),
            of_path(&format!("{ZVOL}//disk0")),
        );
    }

    /// strlcpy() into a zeroed 21-byte buffer: cut to 20 bytes and
    /// NUL-padded.
    #[test]
    fn a_given_serial_replaces_the_hash() {
        let id = BlockId::bhyve(Some("disk0"), Path::new("/any"));
        assert_eq!(&id.0, b"disk0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        let id =
            BlockId::bhyve(Some("0123456789abcdefghijKL"), Path::new("/any"));
        assert_eq!(&id.0, b"0123456789abcdefghij");
    }
}
