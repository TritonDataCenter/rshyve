// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests for the host buffer a request is bounced through.
//!
//! The buffer is what takes guest memory out of the syscall. A stalled
//! `pwrite` resumes against host bytes, so it cannot put the next
//! tenant of a recycled page on the disk, and a stalled `pread` cannot
//! fill one.

use std::io::Write;
use std::os::unix::fs::FileExt;

use super::*;

const HDR_GPA: u64 = 0x2000;
const STATUS_GPA: u64 = 0x2100;
/// Stands in for a page the driver frees and the guest reuses.
const RECYCLED_GPA: u64 = 0x3000;
const SPARE_GPA: u64 = 0x3400;
const SECTOR: usize = 512;

fn guest_memory() -> Arc<PhysMap> {
    Arc::new(PhysMap::new_anon(0x1000, 0x8000).expect("guest memory"))
}

fn peek(physmap: &PhysMap, gpa: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    physmap
        .lookup(gpa, len)
        .expect("mapped guest range")
        .read_bytes(&mut out)
        .expect("read guest range");
    out
}

/// Header, one data segment, status byte.
fn chain(data: u64, len: u32, writable: bool) -> Vec<ChainBuf> {
    let payload = if writable {
        ChainBuf::Writable { addr: data, len }
    } else {
        ChainBuf::Readable { addr: data, len }
    };
    vec![
        ChainBuf::Readable {
            addr: HDR_GPA,
            len: BLK_REQ_HEADER_SIZE as u32,
        },
        payload,
        ChainBuf::Writable {
            addr: STATUS_GPA,
            len: 1,
        },
    ]
}

fn request(
    ctx: &WorkerCtx,
    physmap: &Arc<PhysMap>,
    rtype: u32,
    sector: u64,
    chain: Vec<ChainBuf>,
) -> BlkIoRequest {
    let mut queue = VirtQueue::new(8);
    queue.set_addr_modern(0x1000, 0x1100, 0x1200);
    BlkIoRequest {
        rtype,
        sector,
        chain,
        head: 0,
        completion: detached_completion(&queue, physmap),
        tag: current_tag(&ctx.access, 0),
        charge: Charge::default(),
    }
}

fn backing(bytes: &[u8]) -> Arc<DiskSync> {
    let mut file = tempfile::tempfile().expect("create tempfile");
    file.write_all(bytes).expect("fill the backing file");
    file.flush().expect("flush the backing file");
    disk(file)
}

fn read_backing(disk: &DiskSync, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    disk.file().read_exact_at(&mut out, 0).expect("read back");
    out
}

fn writable_disk(capacity: u64) -> DiskLimits {
    DiskLimits {
        capacity,
        read_only: false,
        can_discard: true,
    }
}

// The decisive write case. The driver recycles the data page between
// the snapshot and the syscall. The disk must hold what the guest
// asked to write, not what the page's next tenant put there.
#[test]
fn a_write_reaches_the_disk_from_its_snapshot() {
    let physmap = guest_memory();
    physmap
        .lookup(RECYCLED_GPA, SECTOR)
        .expect("mapped data page")
        .write_bytes(&[0xAA; SECTOR])
        .expect("stage the payload");
    let ctx = worker_ctx(&physmap);
    let file = backing(&[0u8; SECTOR]);

    {
        let physmap = Arc::clone(&physmap);
        *ctx.parks.at_backend.lock().expect("park lock") =
            Some(Arc::new(move || {
                physmap
                    .lookup(RECYCLED_GPA, SECTOR)
                    .expect("mapped data page")
                    .write_bytes(&[0xBB; SECTOR])
                    .expect("recycle the page");
            }));
    }

    let req = request(
        &ctx,
        &physmap,
        bits::VIRTIO_BLK_T_OUT,
        0,
        chain(RECYCLED_GPA, SECTOR as u32, false),
    );
    let done =
        run_request(&file, &writable_disk(1), &ctx, &mut Bounce::new(), &req);

    assert_eq!(done, Some((0, 1)));
    assert_eq!(
        read_backing(&file, SECTOR),
        vec![0xAA; SECTOR],
        "the write read the recycled page instead of its own snapshot"
    );
}

// The decisive read case. A read parked at the disk while a reset
// lands and the guest reuses the page must copy nothing back.
#[test]
fn a_read_parked_across_a_reset_lands_nothing_in_a_recycled_page() {
    let physmap = guest_memory();
    let ctx = worker_ctx(&physmap);
    let file = backing(&[0xAB; SECTOR]);

    {
        let physmap = Arc::clone(&physmap);
        let session = ctx.clone();
        *ctx.parks.at_backend.lock().expect("park lock") =
            Some(Arc::new(move || {
                end_session(&session);
                physmap
                    .lookup(RECYCLED_GPA, SECTOR)
                    .expect("mapped data page")
                    .write_bytes(&[0xBB; SECTOR])
                    .expect("recycle the page");
            }));
    }

    let req = request(
        &ctx,
        &physmap,
        bits::VIRTIO_BLK_T_IN,
        0,
        chain(RECYCLED_GPA, SECTOR as u32, true),
    );
    let done =
        run_request(&file, &writable_disk(1), &ctx, &mut Bounce::new(), &req);

    assert!(done.is_none(), "a closed session published a used entry");
    assert_eq!(
        peek(&physmap, RECYCLED_GPA, SECTOR),
        vec![0xBB; SECTOR],
        "the read wrote disk data into a recycled page"
    );
}

// The buffer is reused, so a request that cannot fill it must copy
// none of it. Otherwise the guest gets the last request's data.
#[test]
fn a_short_read_copies_nothing_into_the_guest() {
    let physmap = guest_memory();
    physmap
        .lookup(SPARE_GPA, SECTOR)
        .expect("mapped data page")
        .write_bytes(&[0x11; SECTOR])
        .expect("stage the second page");
    let ctx = worker_ctx(&physmap);
    // Two sectors of capacity, one sector of file: the second read
    // passes the range check and then runs off the end.
    let file = backing(&[0xAB; SECTOR]);
    let limits = writable_disk(2);
    let mut bounce = Bounce::new();

    let first = request(
        &ctx,
        &physmap,
        bits::VIRTIO_BLK_T_IN,
        0,
        chain(RECYCLED_GPA, SECTOR as u32, true),
    );
    assert_eq!(
        run_request(&file, &limits, &ctx, &mut bounce, &first),
        Some((0, SECTOR as u32 + 1))
    );
    assert_eq!(peek(&physmap, RECYCLED_GPA, SECTOR), vec![0xAB; SECTOR]);

    let second = request(
        &ctx,
        &physmap,
        bits::VIRTIO_BLK_T_IN,
        1,
        chain(SPARE_GPA, SECTOR as u32, true),
    );
    assert_eq!(
        run_request(&file, &limits, &ctx, &mut bounce, &second),
        Some((0, 1)),
        "a read past the end of the file must report only a status byte"
    );
    assert_eq!(
        peek(&physmap, STATUS_GPA, 1),
        vec![bits::VIRTIO_BLK_S_IOERR]
    );
    assert_eq!(
        peek(&physmap, SPARE_GPA, SECTOR),
        vec![0x11; SECTOR],
        "the short read copied the last request's bytes into the guest"
    );
}

// A request larger than the buffer is split, and every byte of every
// segment must still reach its own place.
#[test]
fn a_request_past_the_buffer_moves_every_byte() {
    const SEG: usize = 128 * 1024;
    const SEGS: usize = 3;
    const TOTAL: usize = SEG * SEGS;
    assert!(TOTAL > io::BOUNCE_BYTES, "the split path is not exercised");

    let physmap =
        Arc::new(PhysMap::new_anon(0x100000, 0x100000).expect("guest memory"));
    let base = 0x100000u64;
    let hdr = base;
    let status = base + 0x1000;
    let data = base + 0x10000;

    // A pattern that changes across every segment boundary.
    let disk: Vec<u8> = (0..TOTAL).map(|i| (i / 4096) as u8).collect();
    let file = backing(&disk);

    let ctx = worker_ctx(&physmap);
    let limits = writable_disk((TOTAL / 512) as u64);
    let mut queue = VirtQueue::new(8);
    queue.set_addr_modern(base + 0x2000, base + 0x3000, base + 0x4000);

    let read_chain: Vec<ChainBuf> = std::iter::once(ChainBuf::Readable {
        addr: hdr,
        len: BLK_REQ_HEADER_SIZE as u32,
    })
    .chain((0..SEGS).map(|i| ChainBuf::Writable {
        addr: data + (i * SEG) as u64,
        len: SEG as u32,
    }))
    .chain(std::iter::once(ChainBuf::Writable {
        addr: status,
        len: 1,
    }))
    .collect();

    let req = BlkIoRequest {
        rtype: bits::VIRTIO_BLK_T_IN,
        sector: 0,
        chain: read_chain,
        head: 7,
        completion: detached_completion(&queue, &physmap),
        tag: current_tag(&ctx.access, 0),
        charge: Charge::default(),
    };
    let mut bounce = Bounce::new();
    assert_eq!(
        run_request(&file, &limits, &ctx, &mut bounce, &req),
        Some((7, TOTAL as u32 + 1))
    );
    assert_eq!(peek(&physmap, data, TOTAL), disk, "a split read lost bytes");

    // Write the same bytes back to a fresh file through the same split.
    let out = backing(&vec![0u8; TOTAL]);
    let write_chain: Vec<ChainBuf> = std::iter::once(ChainBuf::Readable {
        addr: hdr,
        len: BLK_REQ_HEADER_SIZE as u32,
    })
    .chain((0..SEGS).map(|i| ChainBuf::Readable {
        addr: data + (i * SEG) as u64,
        len: SEG as u32,
    }))
    .chain(std::iter::once(ChainBuf::Writable {
        addr: status,
        len: 1,
    }))
    .collect();
    let req = BlkIoRequest {
        rtype: bits::VIRTIO_BLK_T_OUT,
        sector: 0,
        chain: write_chain,
        head: 8,
        completion: detached_completion(&queue, &physmap),
        tag: current_tag(&ctx.access, 0),
        charge: Charge::default(),
    };
    assert_eq!(
        run_request(&out, &limits, &ctx, &mut bounce, &req),
        Some((8, 1))
    );
    assert_eq!(read_backing(&out, TOTAL), disk, "a split write lost bytes");
}

// The advertised seg_max and size_max bound nothing until they are
// checked, and the guest builds the chain.
#[test]
fn a_chain_past_the_advertised_limits_is_refused() {
    let agreed = ReqLimits::negotiated(
        bits::VIRTIO_BLK_F_SEG_MAX | bits::VIRTIO_BLK_F_SIZE_MAX,
    );
    assert_eq!(
        io::span(&segments(io::MAX_SEGMENTS, SIZE_MAX), &agreed),
        Some(io::MAX_REQ_BYTES)
    );
    assert_eq!(
        io::span(&segments(io::MAX_SEGMENTS + 1, 512), &agreed),
        None,
        "a chain past seg_max was accepted"
    );
    assert_eq!(
        io::span(&segments(1, SIZE_MAX + 1), &agreed),
        None,
        "a segment past size_max was accepted"
    );

    // A driver that agreed to no limit is still held to the cap.
    let none = ReqLimits::negotiated(0);
    assert_eq!(none, ReqLimits::UNLIMITED);
    assert_eq!(
        io::span(&segments(1, io::MAX_UNLIMITED_REQ_BYTES as u32 + 1), &none),
        None,
        "a request past the cap was accepted"
    );
    assert_eq!(
        io::span(
            &segments(2, io::MAX_UNLIMITED_REQ_BYTES as u32 / 2 + 1),
            &none
        ),
        None,
        "two segments past the cap were accepted"
    );
}

/// The read edk2 made to load the boot file: one 832 KiB descriptor.
/// The firmware negotiates neither SEG_MAX nor SIZE_MAX, so the
/// advertised limits do not bind it.
const FIRMWARE_READ: usize = 0xd_0000;

/// Header, one large data segment, status byte, as the firmware
/// builds them.
fn firmware_chain(hdr: u64, data: u64, status: u64) -> Vec<ChainBuf> {
    vec![
        ChainBuf::Readable {
            addr: hdr,
            len: BLK_REQ_HEADER_SIZE as u32,
        },
        ChainBuf::Writable {
            addr: data,
            len: FIRMWARE_READ as u32,
        },
        ChainBuf::Writable {
            addr: status,
            len: 1,
        },
    ]
}

#[test]
fn a_segment_past_size_max_is_accepted_when_size_max_was_not_negotiated() {
    let physmap = guest_memory();
    let header = VirtioBlkReqHdr {
        rtype: bits::VIRTIO_BLK_T_IN,
        _reserved: 0,
        sector: 0,
    };
    physmap
        .lookup(HDR_GPA, BLK_REQ_HEADER_SIZE)
        .expect("mapped request header")
        .write(&header)
        .expect("write request header");
    let chain = firmware_chain(HDR_GPA, RECYCLED_GPA, STATUS_GPA);
    let block = make_test_block(2 * FIRMWARE_READ as u64);

    // What edk2's VirtioBlkDxe accepts of the offered bits.
    block.set_features(bits::VIRTIO_BLK_F_FLUSH);
    assert!(
        block.check_request(&chain, &physmap).is_ok(),
        "the firmware's boot file read was refused"
    );

    // Linux agrees to both limits and is held to them.
    block.set_features(
        bits::VIRTIO_BLK_F_FLUSH
            | bits::VIRTIO_BLK_F_SEG_MAX
            | bits::VIRTIO_BLK_F_SIZE_MAX,
    );
    assert!(block.check_request(&chain, &physmap).is_err());

    // A reset forgets the last driver's agreement.
    VirtioDevice::reset(&block);
    assert!(block.check_request(&chain, &physmap).is_ok());
}

#[test]
fn a_worker_reads_a_segment_past_size_max() {
    let physmap =
        Arc::new(PhysMap::new_anon(0x100000, 0x200000).expect("guest memory"));
    let base = 0x100000u64;
    let data = base + 0x10000;

    let disk: Vec<u8> = (0..FIRMWARE_READ).map(|i| (i / 4096) as u8).collect();
    let file = backing(&disk);
    let ctx = worker_ctx(&physmap);
    let limits = writable_disk((FIRMWARE_READ / SECTOR) as u64);
    let mut queue = VirtQueue::new(8);
    queue.set_addr_modern(base + 0x2000, base + 0x3000, base + 0x4000);

    let req = BlkIoRequest {
        rtype: bits::VIRTIO_BLK_T_IN,
        sector: 0,
        chain: firmware_chain(base, data, base + 0x1000),
        head: 3,
        completion: detached_completion(&queue, &physmap),
        tag: current_tag(&ctx.access, 0),
        charge: Charge::default(),
    };
    let mut bounce = Bounce::new();
    assert_eq!(
        run_request(&file, &limits, &ctx, &mut bounce, &req),
        Some((3, FIRMWARE_READ as u32 + 1))
    );
    assert_eq!(
        peek(&physmap, data, FIRMWARE_READ),
        disk,
        "the boot file read lost bytes"
    );
}

/// Header, `segs` data segments of `len` bytes, status byte.
fn segments(segs: usize, len: u32) -> Vec<ChainBuf> {
    std::iter::once(ChainBuf::Readable {
        addr: HDR_GPA,
        len: BLK_REQ_HEADER_SIZE as u32,
    })
    .chain((0..segs).map(|_| ChainBuf::Writable {
        addr: RECYCLED_GPA,
        len,
    }))
    .chain(std::iter::once(ChainBuf::Writable {
        addr: STATUS_GPA,
        len: 1,
    }))
    .collect()
}

// Each bit binds only its own limit, and the total drops to the
// advertised product only when both bind it. A check that mixed the
// two up would refuse a correct driver or let a large one through.
#[test]
fn seg_max_alone_bounds_the_segment_count_only() {
    let limits = ReqLimits::negotiated(bits::VIRTIO_BLK_F_SEG_MAX);
    assert_eq!(
        io::span(&segments(io::MAX_SEGMENTS + 1, 512), &limits),
        None,
        "a chain past seg_max was accepted"
    );
    // One segment past both size_max and the two-limit total.
    let len = io::MAX_REQ_BYTES as u32 + SECTOR as u32;
    assert_eq!(
        io::span(&segments(1, len), &limits),
        Some(len as usize),
        "size_max or the two-limit total held a driver that agreed to neither"
    );
}

#[test]
fn size_max_alone_bounds_the_segment_size_only() {
    let limits = ReqLimits::negotiated(bits::VIRTIO_BLK_F_SIZE_MAX);
    assert_eq!(
        io::span(&segments(1, SIZE_MAX + 1), &limits),
        None,
        "a segment past size_max was accepted"
    );
    // One segment more than seg_max, each at size_max, so past the
    // two-limit total too.
    let segs = io::MAX_SEGMENTS + 1;
    assert_eq!(
        io::span(&segments(segs, SIZE_MAX), &limits),
        Some(segs * SIZE_MAX as usize),
        "seg_max or the two-limit total held a driver that agreed to neither"
    );
}

// The cap is inclusive. The request is checked whole, against a disk
// large enough that the sector range is not what refuses it.
#[test]
fn a_request_of_exactly_the_cap_is_accepted_and_one_sector_more_is_not() {
    let physmap = guest_memory();
    physmap
        .lookup(HDR_GPA, BLK_REQ_HEADER_SIZE)
        .expect("mapped request header")
        .write(&VirtioBlkReqHdr {
            rtype: bits::VIRTIO_BLK_T_IN,
            _reserved: 0,
            sector: 0,
        })
        .expect("write request header");
    let block = make_test_block(2 * io::MAX_UNLIMITED_REQ_BYTES as u64);
    block.set_features(bits::VIRTIO_BLK_F_FLUSH);

    let cap = io::MAX_UNLIMITED_REQ_BYTES as u32;
    assert_eq!(
        block
            .check_request(&segments(1, cap), &physmap)
            .map(|(_, span)| span),
        Ok(io::MAX_UNLIMITED_REQ_BYTES),
        "a request of exactly the cap was refused"
    );
    assert!(
        block
            .check_request(&segments(1, cap + SECTOR as u32), &physmap)
            .is_err(),
        "a request one sector past the cap was accepted"
    );
    // The cap holds across segments, not only within one.
    assert!(block
        .check_request(&segments(2, cap / 2 + SECTOR as u32), &physmap)
        .is_err());
}

// The write direction of the firmware case: one segment past size_max
// is snapshotted and written whole.
#[test]
fn a_worker_writes_a_segment_past_size_max() {
    let physmap =
        Arc::new(PhysMap::new_anon(0x100000, 0x200000).expect("guest memory"));
    let base = 0x100000u64;
    let data = base + 0x10000;

    let payload: Vec<u8> = (0..FIRMWARE_READ)
        .map(|i| (i / 4096) as u8 ^ 0x5a)
        .collect();
    physmap
        .lookup(data, FIRMWARE_READ)
        .expect("mapped payload")
        .write_bytes(&payload)
        .expect("write payload");
    let file = backing(&vec![0u8; FIRMWARE_READ]);
    let ctx = worker_ctx(&physmap);
    let limits = writable_disk((FIRMWARE_READ / SECTOR) as u64);
    let mut queue = VirtQueue::new(8);
    queue.set_addr_modern(base + 0x2000, base + 0x3000, base + 0x4000);

    let mut chain = firmware_chain(base, data, base + 0x1000);
    chain[1] = ChainBuf::Readable {
        addr: data,
        len: FIRMWARE_READ as u32,
    };
    let req = BlkIoRequest {
        rtype: bits::VIRTIO_BLK_T_OUT,
        sector: 0,
        chain,
        head: 4,
        completion: detached_completion(&queue, &physmap),
        tag: current_tag(&ctx.access, 0),
        charge: Charge::default(),
    };
    let mut bounce = Bounce::new();
    assert_eq!(
        run_request(&file, &limits, &ctx, &mut bounce, &req),
        Some((4, 1))
    );
    assert_eq!(
        read_backing(&file, FIRMWARE_READ),
        payload,
        "the large write lost bytes"
    );
}
