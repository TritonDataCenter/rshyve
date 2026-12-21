// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Dataset Management and Write Zeroes, and the 512e namespace fields a
//! guest reads to align its writes.

use super::*;

fn bytes(offset: u64, len: u64) -> ByteRange {
    ByteRange::new(offset, len).unwrap()
}

const E512: NvmeConfig = NvmeConfig {
    lba_size: LbaSize::B512,
    volatile_write_cache: false,
    msi_policy: MsiPolicy::PerBatch,
    deallocation: Deallocation::Zeroing,
    hints: Some(NsHints {
        physical_bytes: 4096,
        atomic_bytes: Some(4096),
        optimal_write_bytes: 32 * 4096,
    }),
};

const LIST: u64 = 0x60000;

fn setup(config: NvmeConfig) -> (Harness, Arc<Manual>) {
    let manual = Manual::durable(IO_QDEPTH);
    let mut h = Harness::manual_with(&manual, config);
    h.enable();
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    (h, manual)
}

/// A Dataset Management range list of (slba, nlb).
fn put_ranges(h: &Harness, ranges: &[(u64, u32)]) {
    let mut b = Vec::new();
    for &(slba, nlb) in ranges {
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&nlb.to_le_bytes());
        b.extend_from_slice(&slba.to_le_bytes());
    }
    h.mem().write(LIST, &b).expect("range list");
}

fn dsm(ranges: usize, ad: bool) -> Sqe {
    Sqe {
        opcode: NVM_OPC_DSM,
        nsid: 1,
        prp1: LIST,
        cdw10: ranges as u32 - 1,
        cdw11: if ad { DSM_AD } else { 0 },
        ..Sqe::default()
    }
}

fn write_zeroes(slba: u64, nlb: u16, deac: bool) -> Sqe {
    Sqe {
        opcode: NVM_OPC_WRITE_ZEROES,
        nsid: 1,
        cdw10: slba as u32,
        cdw11: (slba >> 32) as u32,
        cdw12: u32::from(nlb - 1) | if deac { WZ_DEAC } else { 0 },
        ..Sqe::default()
    }
}

#[test]
fn deallocate_reaches_the_backend_as_byte_ranges() {
    let (h, manual) = setup(E512);
    put_ranges(&h, &[(1, 7), (100, 0), (64, 1024)]);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, dsm(3, true), 1);
    let req = manual.take().pop().expect("one request");
    assert_eq!(req.op(), BlockOp::Deallocate);
    // The empty range is dropped.
    assert_eq!(
        req.ranges(),
        &[bytes(512, 7 * 512), bytes(64 * 512, 1024 * 512)]
    );
    assert_eq!(req.data().len(), 0);
    assert_eq!((req.lba(), req.blocks()), (0, 0));
    let status = manual.run(&req);
    manual.sink().complete(&[(req.id(), status)]);
    assert_eq!(h.wait_cqe(CQ1, 0, true).status(), Status::SUCCESS);
}

#[test]
fn dataset_management_without_deallocate_does_nothing() {
    let (h, manual) = setup(E512);
    put_ranges(&h, &[(1, 7)]);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, dsm(1, false), 1);
    assert_eq!(h.wait_cqe(CQ1, 0, true).status(), Status::SUCCESS);
    assert!(manual.submitted_queues().is_empty());
}

#[test]
fn write_zeroes_names_its_range_and_deallocate_bit() {
    let (h, manual) = setup(E512);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, write_zeroes(9, 3, true), 1);
    submit_on(&h, 1, SQ1, &mut tail, write_zeroes(16, 8, false), 2);
    let reqs = manual.take();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].op(),
        BlockOp::WriteZeroes {
            deallocate: true,
            fua: false
        }
    );
    assert_eq!(reqs[0].ranges(), &[bytes(9 * 512, 3 * 512)]);
    assert_eq!(
        reqs[1].op(),
        BlockOp::WriteZeroes {
            deallocate: false,
            fua: false
        }
    );
    assert_eq!(reqs[1].ranges(), &[bytes(16 * 512, 8 * 512)]);
}

#[test]
fn ranges_past_the_end_and_unoffered_commands_are_refused() {
    let (h, manual) = setup(E512);
    put_ranges(&h, &[(0, 1), (BACKING_BLOCKS - 1, 2)]);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, dsm(2, true), 1);
    assert_eq!(
        h.wait_cqe(CQ1, 0, true).status(),
        Status::of(SC_LBA_OUT_OF_RANGE | SC_DNR)
    );
    submit_on(
        &h,
        1,
        SQ1,
        &mut tail,
        write_zeroes(BACKING_BLOCKS - 1, 2, false),
        2,
    );
    assert_eq!(
        h.wait_cqe(CQ1, 1, true).status(),
        Status::of(SC_INVALID_FIELD | SC_DNR)
    );
    assert!(manual.submitted_queues().is_empty());

    // A backend that does not take them is not offered them.
    let plain = NvmeConfig {
        deallocation: Deallocation::Disabled,
        ..E512
    };
    let (h, manual) = setup(plain);
    put_ranges(&h, &[(0, 1)]);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, dsm(1, true), 1);
    submit_on(&h, 1, SQ1, &mut tail, write_zeroes(0, 1, false), 2);
    for i in 0..2 {
        assert_eq!(
            h.wait_cqe(CQ1, i, true).status(),
            Status::of(SC_INVALID_OPCODE | SC_DNR)
        );
    }
    assert!(manual.submitted_queues().is_empty());
}

#[test]
fn a_512e_namespace_reports_its_physical_block_and_oncs() {
    let (mut h, _manual) = setup(E512);
    let ns = namespace::identify(&mut h, IDENTIFY_CNS_NAMESPACE);
    assert_eq!((ns[24], ns[33]), (0x12, 0x09));
    assert_eq!(u16::from_le_bytes([ns[36], ns[37]]), 7, "NAWUPF");
    assert_eq!(u16::from_le_bytes([ns[64], ns[65]]), 7, "NPWG");
    let ctrl = namespace::identify(&mut h, IDENTIFY_CNS_CONTROLLER);
    assert_eq!(u16::from_le_bytes([ctrl[520], ctrl[521]]), 0x0c, "ONCS");
    assert_eq!(ctrl[525], 0, "VWC");
}

#[test]
fn discard_only_does_not_offer_write_zeroes_or_promise_readback() {
    let (mut h, manual) = setup(NvmeConfig {
        deallocation: Deallocation::Discard,
        ..E512
    });
    let ctrl = namespace::identify(&mut h, IDENTIFY_CNS_CONTROLLER);
    assert_eq!(u16::from_le_bytes([ctrl[520], ctrl[521]]), ONCS_DSM);
    let ns = namespace::identify(&mut h, IDENTIFY_CNS_NAMESPACE);
    assert_eq!(ns[33], 0);
    let mut tail = 0;
    submit_on(&h, 1, SQ1, &mut tail, write_zeroes(1, 1, true), 1);
    assert_eq!(
        h.wait_cqe(CQ1, 0, true).status(),
        Status::of(SC_INVALID_OPCODE | SC_DNR)
    );
    assert!(manual.submitted_queues().is_empty());
    put_ranges(&h, &[(1, 3), (2, 2)]);
    submit_on(&h, 1, SQ1, &mut tail, dsm(2, true), 2);
    let req = manual.take().pop().expect("DSM request");
    assert_eq!(req.ranges(), &[bytes(512, 1536), bytes(1024, 1024)]);
    manual.sink().complete(&[(req.id(), BlockStatus::Success)]);
    assert_eq!(h.wait_cqe(CQ1, 1, true).status(), Status::SUCCESS);
}

fn discard_pool() -> (Harness, Arc<TestBackend>) {
    let disk = backing_disk();
    let backend = TestBackend::new(Arc::clone(&disk));
    let log = slog::Logger::root(slog::Discard, slog::o!());
    let factory = WorkerPool::factory(disk, backend.clone(), log).unwrap();
    let mut h = Harness::from_factory(
        factory,
        false,
        FENCE_BUDGETS,
        NvmeConfig {
            deallocation: Deallocation::Discard,
            ..NvmeConfig::default()
        },
    )
    .unwrap();
    h.enable();
    h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
    put_ranges(&h, &[(1, 1)]);
    (h, backend)
}

#[test]
fn discard_reports_a_backend_failure() {
    let (h, backend) = discard_pool();
    backend.disk.file().set_len(512).unwrap();
    submit_on(&h, 1, SQ1, &mut 0, dsm(1, true), 1);
    assert_eq!(
        h.wait_cqe(CQ1, 0, true).status(),
        Status::of(SC_INTERNAL_ERROR)
    );
    assert_eq!(backend.started(), 1);
}

#[test]
fn reset_drains_an_admitted_discard() {
    let (h, backend) = discard_pool();
    let hold = backend.hold_scope();
    submit_on(&h, 1, SQ1, &mut 0, dsm(1, true), 1);
    backend.wait_in_flight(1);
    let ctrl = Arc::clone(&h.ctrl);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let start = Instant::now();
            while ctrl.drain_count() == 0 && start.elapsed() < WAIT {
                std::thread::sleep(Duration::from_millis(1));
            }
            let waiting = ctrl.drain_count() != 0;
            drop(hold);
            assert!(waiting);
        });
        h.reg_write32(REG_CC, 0);
        assert_eq!(backend.in_flight(), 0);
    });
    assert_eq!(h.csts() & CSTS_RDY, 0);
}

#[test]
fn nvm_identify_reports_all_three_discard_limits_in_namespace_blocks() {
    for (lba_size, blocks) in
        [(LbaSize::B512, 16384u32), (LbaSize::B4096, 2048)]
    {
        let (mut h, _) = setup(NvmeConfig {
            lba_size,
            deallocation: Deallocation::Discard,
            hints: None,
            ..E512
        });
        let identify = Sqe {
            opcode: ADMIN_OPC_IDENTIFY,
            cdw10: 6,
            prp1: LIST,
            ..Sqe::default()
        };
        h.fill(LIST, PAGE_SIZE, 0xaa);
        assert_eq!(h.admin(identify).status(), Status::SUCCESS);
        let mut expected = vec![0; PAGE_SIZE];
        expected[3] = 8;
        expected[4..8].copy_from_slice(&blocks.to_le_bytes());
        expected[8..16].copy_from_slice(&(8 * u64::from(blocks)).to_le_bytes());
        assert_eq!(h.read_guest(LIST, PAGE_SIZE), expected);
        let bad = Sqe {
            opcode: ADMIN_OPC_IDENTIFY,
            cdw10: 6,
            cdw11: 2 << 24,
            prp1: LIST,
            ..Sqe::default()
        };
        assert_eq!(
            h.admin(bad).status(),
            Status::of(SC_INVALID_FIELD | SC_DNR)
        );
    }
}

#[test]
fn discard_limits_do_not_enable_other_stores() {
    for deallocation in [Deallocation::Disabled, Deallocation::Zeroing] {
        let (mut h, _) = setup(NvmeConfig {
            deallocation,
            ..E512
        });
        let page = namespace::identify(&mut h, 6);
        assert!(page.iter().all(|byte| *byte == 0));
    }
    let (h, manual) = setup(E512);
    put_ranges(&h, &[(0, 1); 9]);
    submit_on(&h, 1, SQ1, &mut 0, dsm(9, true), 1);
    assert_eq!(manual.take()[0].ranges().len(), 9);
}

#[test]
fn oversized_dsm_never_submits_a_valid_prefix() {
    for (lba_size, blocks) in [(LbaSize::B512, 16384), (LbaSize::B4096, 2048)] {
        let manual = Manual::durable(IO_QDEPTH);
        *manual.disk.lock().unwrap() = vec![0; 64 << 20];
        let mut h = Harness::manual_with(
            &manual,
            NvmeConfig {
                lba_size,
                deallocation: Deallocation::Discard,
                hints: None,
                ..E512
            },
        );
        h.enable();
        h.create_io_queues(1, IO_QDEPTH, SQ1, CQ1);
        let mut tail = 0;
        for (i, (ranges, ad)) in [
            (&[(0, 1); 9][..], true),
            (&[(0, 1), (1, blocks + 1)][..], true),
            (&[(0, 0); 9][..], true),
            (&[(0, blocks + 1)][..], false),
        ]
        .into_iter()
        .enumerate()
        {
            put_ranges(&h, ranges);
            submit_on(
                &h,
                1,
                SQ1,
                &mut tail,
                dsm(ranges.len(), ad),
                i as u16 + 1,
            );
            assert!(manual.submitted_queues().is_empty());
            assert_eq!(
                h.wait_cqe(CQ1, i as u16, true).status(),
                Status::of(0x183 | SC_DNR)
            );
        }
        let ranges: [_; 8] =
            std::array::from_fn(|i| (i as u64 * u64::from(blocks), blocks));
        put_ranges(&h, &ranges);
        submit_on(&h, 1, SQ1, &mut tail, dsm(8, true), 5);
        let req = manual.take().pop().expect("64 MiB DSM");
        assert_eq!(req.ranges().len(), 8);
        assert_eq!(req.ranges()[7].end(), 64 << 20);
    }
}
