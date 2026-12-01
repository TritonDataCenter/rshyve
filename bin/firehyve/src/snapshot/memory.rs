// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Guest RAM to `memory.img` and back.
//!
//! One file, the regions back to back, written and read in large
//! sequential chunks. A chunk that is all zero is left as a hole: a
//! guest that has touched little of its RAM saves little.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use vmm_core::mem::PhysMap;

use super::format::{MemRegion, MemoryImage, Refused};

/// One read or write. Large enough that the syscall cost disappears,
/// small enough that the bounce buffer is no burden.
pub const CHUNK: usize = 8 * 1024 * 1024;

/// Copy every RAM region into `file` from offset 0.
///
/// The vCPUs must be paused and every device quiesced: nothing may
/// write guest memory while it is read. The reads take the untracked
/// view, which does not touch the dirty bitmap.
pub fn save(
    physmap: &PhysMap,
    ram: &[(u64, u64)],
    file: &File,
) -> io::Result<MemoryImage> {
    let mut buf = vec![0u8; CHUNK];
    let mut regions = Vec::with_capacity(ram.len());
    let mut offset: u64 = 0;
    for &(gpa, len) in ram {
        let mut crc = crc32fast::Hasher::new();
        let mut done: u64 = 0;
        while done < len {
            let n = chunk_len(len - done);
            let at = gpa + done;
            let chunk = &mut buf[..n];
            physmap
                .lookup_untracked(at, n)
                .ok_or_else(|| unmapped(at, n))?
                .copy_out(chunk)?;
            crc.update(chunk);
            if !is_zero(chunk) {
                file.write_all_at(chunk, offset + done)?;
            }
            done += n as u64;
        }
        regions.push(MemRegion {
            gpa,
            len,
            offset,
            crc32: crc.finalize(),
        });
        offset += len;
    }
    // The holes at the end are not written, so the length is set.
    file.set_len(offset)?;
    Ok(MemoryImage {
        len: offset,
        regions,
    })
}

/// Fill guest RAM from `file`, checking each region's CRC.
///
/// The image was checked against this VM's RAM layout already
/// ([`super::format::Manifest::check`]), so every region is mapped and
/// inside the file. Only before the vCPU threads start: the writes take
/// the untracked view.
#[cfg_attr(target_os = "freebsd", allow(dead_code))]
pub fn load(
    physmap: &PhysMap,
    image: &MemoryImage,
    file: &File,
) -> Result<(), LoadError> {
    let mut buf = vec![0u8; CHUNK];
    for region in &image.regions {
        let mut crc = crc32fast::Hasher::new();
        let mut done: u64 = 0;
        while done < region.len {
            let n = chunk_len(region.len - done);
            let chunk = &mut buf[..n];
            file.read_exact_at(chunk, region.offset + done)?;
            crc.update(chunk);
            let at = region.gpa + done;
            physmap
                .lookup_untracked(at, n)
                .ok_or_else(|| unmapped(at, n))?
                .copy_in(chunk)?;
            done += n as u64;
        }
        let got = crc.finalize();
        if got != region.crc32 {
            return Err(LoadError::Refused(Refused(format!(
                "memory region at {:#x} has CRC {got:#010x}, the manifest \
                 says {:#010x}",
                region.gpa, region.crc32
            ))));
        }
    }
    Ok(())
}

#[cfg_attr(target_os = "freebsd", allow(dead_code))]
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Refused(#[from] Refused),
}

fn chunk_len(left: u64) -> usize {
    usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK))
}

fn is_zero(chunk: &[u8]) -> bool {
    // A fold per page has no early exit inside, so it vectorizes; the
    // `all` still stops at the first page with data.
    chunk
        .chunks(4096)
        .all(|page| page.iter().fold(0u8, |acc, &b| acc | b) == 0)
}

fn unmapped(gpa: u64, len: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("guest range {gpa:#x}+{len:#x} is not mapped"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GPA: u64 = 0x10_0000;

    fn ram(len: usize) -> PhysMap {
        PhysMap::new_anon(GPA, len).expect("anon guest memory")
    }

    fn fill(physmap: &PhysMap, at: u64, bytes: &[u8]) {
        physmap
            .lookup(at, bytes.len())
            .expect("mapped")
            .write_bytes(bytes)
            .expect("write");
    }

    fn read(physmap: &PhysMap, at: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        physmap
            .lookup(at, len)
            .expect("mapped")
            .read_bytes(&mut out)
            .expect("read");
        out
    }

    /// Two chunks and a short tail, so every boundary is crossed.
    const LEN: usize = 2 * CHUNK + 4096;

    #[test]
    fn a_save_loads_back_byte_for_byte() {
        let src = ram(LEN);
        fill(&src, GPA, b"first page");
        fill(&src, GPA + CHUNK as u64 + 17, b"inside the second chunk");
        fill(&src, GPA + LEN as u64 - 4, b"tail");
        let file = tempfile::tempfile().expect("tempfile");

        let image = save(&src, &[(GPA, LEN as u64)], &file).expect("save");
        assert_eq!(image.len, LEN as u64);
        assert_eq!(file.metadata().expect("stat").len(), LEN as u64);

        let dst = ram(LEN);
        load(&dst, &image, &file).expect("load");
        assert_eq!(read(&dst, GPA, 10), b"first page");
        assert_eq!(
            read(&dst, GPA + CHUNK as u64 + 17, 23),
            b"inside the second chunk"
        );
        assert_eq!(read(&dst, GPA + LEN as u64 - 4, 4), b"tail");
    }

    #[test]
    fn a_changed_byte_fails_the_region_crc() {
        let src = ram(LEN);
        fill(&src, GPA + 100, b"guest data");
        let file = tempfile::tempfile().expect("tempfile");
        let image = save(&src, &[(GPA, LEN as u64)], &file).expect("save");

        file.write_all_at(b"X", 100).expect("corrupt");
        let err = load(&ram(LEN), &image, &file).expect_err("corrupt image");
        assert!(matches!(err, LoadError::Refused(_)), "{err}");
    }

    #[test]
    fn an_image_cut_short_is_an_error_not_a_zero_fill() {
        let src = ram(LEN);
        fill(&src, GPA + LEN as u64 - 1, b"z");
        let file = tempfile::tempfile().expect("tempfile");
        let image = save(&src, &[(GPA, LEN as u64)], &file).expect("save");

        file.set_len(CHUNK as u64).expect("truncate");
        let err = load(&ram(LEN), &image, &file).expect_err("short image");
        assert!(matches!(err, LoadError::Io(_)), "{err}");
    }

    #[test]
    fn untouched_memory_is_left_as_holes() {
        // Only the length is written for an all-zero guest; the
        // filesystem keeps the holes.
        let src = ram(LEN);
        let file = tempfile::tempfile().expect("tempfile");
        let image = save(&src, &[(GPA, LEN as u64)], &file).expect("save");
        assert_eq!(image.len, LEN as u64);
        assert_eq!(image.regions[0].crc32, {
            let mut crc = crc32fast::Hasher::new();
            crc.update(&vec![0u8; LEN]);
            crc.finalize()
        });
    }

    #[test]
    fn the_zero_test_sees_one_set_byte_anywhere() {
        let mut buf = vec![0u8; 4099];
        assert!(is_zero(&buf));
        for at in [0, 1, 7, 8, 2048, 4098] {
            buf[at] = 1;
            assert!(!is_zero(&buf), "byte {at}");
            buf[at] = 0;
        }
    }
}
