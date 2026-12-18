// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! DISCARD and WRITE_ZEROES payload handling (VirtIO 1.3, 5.2.6.2).
//!
//! The two commands share a payload but not their guarantees. After
//! WRITE_ZEROES the range MUST read back as zeros, so it writes. After
//! DISCARD the data is unspecified. A successful request frees the
//! named ranges through the backing disk.
//!
//! An OK for WRITE_ZEROES without a write corrupts data. ext4 routes
//! inode-table initialisation and unwritten-extent conversion through
//! `sb_issue_zeroout`, which has no fallback when the device reports
//! success. The guest then keeps whatever the backing store held.
//!
//! [`plan`] reads guest memory and runs under guest-access permission.
//! [`zero`] reaches the disk and must run without it.

use std::fs::File;
use std::os::unix::fs::FileExt;

use vmm_core::mem::PhysMap;
use vmm_devices::blkdev::{
    ByteRange, MAX_DISCARD_RANGES, MAX_DISCARD_RANGE_BYTES,
};

use super::DiskLimits;
use crate::bits;
use crate::queue::ChainBuf;

/// Size of one `struct virtio_blk_discard_write_zeroes`.
pub(super) const SEG_SIZE: usize = 16;

/// Segments accepted in one request of either kind. Published as
/// `max_discard_seg` and `max_write_zeroes_seg`.
pub(super) const MAX_SEG: u32 = MAX_DISCARD_RANGES as u32;

/// Eight ranges of 8 MiB fit in the device's 64 MiB admission budget.
/// The same limit applies to DISCARD and WRITE_ZEROES.
pub(super) const MAX_RANGE_SECTORS: u32 =
    MAX_DISCARD_RANGE_BYTES / bits::SECTOR_SIZE as u32;

/// The only flag defined for WRITE_ZEROES. It is not legal on DISCARD.
const FLAG_UNMAP: u32 = 1 << 0;

/// Bytes written per `pwrite` in the zero loop.
const ZERO_CHUNK: usize = 128 * 1024;

/// Byte offset and length pairs held in host memory.
///
/// Fixed size so that reading a payload never allocates: the whole of
/// [`plan`] runs under guest-access permission, and a reset waits for
/// it.
pub(super) struct Ranges {
    ranges: [ByteRange; MAX_SEG as usize],
    len: usize,
}

impl Ranges {
    pub(super) fn bytes(&self) -> &[ByteRange] {
        &self.ranges[..self.len]
    }
}

/// Copy the request payload out of guest memory.
///
/// The payload is copied because a vCPU can rewrite guest memory after
/// any check made against it in place.
fn read_payload<'a>(
    chain: &[ChainBuf],
    physmap: &PhysMap,
    out: &'a mut [u8; SEG_SIZE * MAX_SEG as usize],
) -> Option<&'a [u8]> {
    let mut used = 0usize;
    for buf in &chain[1..chain.len() - 1] {
        // A device-writable data buffer has no meaning here, and reading
        // one would let the guest name a range it never supplied.
        let ChainBuf::Readable { addr, len } = buf else {
            return None;
        };
        let n = *len as usize;
        let end = used.checked_add(n)?;
        if end > out.len() {
            return None;
        }
        let sub = physmap.lookup(*addr, n)?;
        sub.read_bytes(&mut out[used..end]).ok()?;
        used = end;
    }
    Some(&out[..used])
}

/// Validate one DISCARD or WRITE_ZEROES request against guest memory.
///
/// The caller must hold guest-access permission for the request's ring.
pub(super) fn plan(
    limits: &DiskLimits,
    rtype: u32,
    chain: &[ChainBuf],
    physmap: &PhysMap,
) -> Result<Ranges, u8> {
    let write_zeroes = rtype == bits::VIRTIO_BLK_T_WRITE_ZEROES;

    if limits.read_only {
        return Err(bits::VIRTIO_BLK_S_IOERR);
    }
    if !write_zeroes && !limits.can_discard {
        return Err(bits::VIRTIO_BLK_S_UNSUPP);
    }
    // Header, at least one payload buffer, status byte.
    if chain.len() < 3 {
        return Err(bits::VIRTIO_BLK_S_IOERR);
    }

    let mut raw = [0u8; SEG_SIZE * MAX_SEG as usize];
    let Some(payload) = read_payload(chain, physmap, &mut raw) else {
        return Err(bits::VIRTIO_BLK_S_IOERR);
    };
    if payload.is_empty() || !payload.len().is_multiple_of(SEG_SIZE) {
        return Err(bits::VIRTIO_BLK_S_IOERR);
    }

    // The length check above leaves no remainder.
    let (segments, _) = payload.as_chunks::<SEG_SIZE>();
    let mut out = Ranges {
        ranges: [ByteRange::default(); MAX_SEG as usize],
        len: 0,
    };
    for raw in segments {
        let sector =
            u64::from_le_bytes(raw[..8].try_into().expect("8 byte field"));
        let num_sectors =
            u32::from_le_bytes(raw[8..12].try_into().expect("4 byte field"));
        let flags =
            u32::from_le_bytes(raw[12..16].try_into().expect("4 byte field"));

        // UNMAP is defined for WRITE_ZEROES only, and every other bit is
        // reserved. OK for an unimplemented flag tells the guest that an
        // action occurred when it did not.
        let allowed = if write_zeroes { FLAG_UNMAP } else { 0 };
        if flags & !allowed != 0 {
            return Err(bits::VIRTIO_BLK_S_UNSUPP);
        }
        if num_sectors > MAX_RANGE_SECTORS {
            return Err(bits::VIRTIO_BLK_S_IOERR);
        }
        out.ranges[out.len] = ByteRange::from_blocks(
            sector,
            u64::from(num_sectors),
            bits::SECTOR_SIZE,
            limits.capacity,
        )
        .ok_or(bits::VIRTIO_BLK_S_IOERR)?;
        out.len += 1;
    }

    Ok(out)
}

/// Write zeros without holding guest-access permission.
pub(super) fn zero(file: &File, ranges: &Ranges) -> u8 {
    for range in ranges.bytes() {
        if !write_zero_range(file, range.offset(), range.len()) {
            return bits::VIRTIO_BLK_S_IOERR;
        }
    }
    bits::VIRTIO_BLK_S_OK
}

fn write_zero_range(file: &File, mut offset: u64, mut remaining: u64) -> bool {
    let zeros = vec![0u8; ZERO_CHUNK];
    while remaining > 0 {
        let chunk = remaining.min(ZERO_CHUNK as u64) as usize;
        if i64::try_from(offset).is_err()
            || file.write_all_at(&zeros[..chunk], offset).is_err()
        {
            return false;
        }
        offset += chunk as u64;
        remaining -= chunk as u64;
    }
    true
}
