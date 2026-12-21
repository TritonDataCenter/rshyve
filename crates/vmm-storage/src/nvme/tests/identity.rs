// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a controller reports in Identify, read the way a guest reads
//! it.
//!
//! The bhyve brand puts a VM's disks on the functions of one device.
//! Guests identify a disk by its NGUID or EUI-64, and illumos without
//! either by model and serial, so these decide whether a guest sees
//! each disk, and whether it keeps knowing it.

use super::*;
use vmm_devices::lifecycle::{DeviceMigrateState, NvmeMigrateIdentity};

/// The fields a guest names a disk by.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    serial: Vec<u8>,
    model: Vec<u8>,
    firmware: Vec<u8>,
    cntlid: u16,
    nguid: Vec<u8>,
    eui64: Vec<u8>,
    subnqn: Vec<u8>,
}

fn identify(h: &mut Harness) -> Seen {
    let prp1 = 0x20000;
    let cqe = h.admin(Sqe {
        opcode: ADMIN_OPC_IDENTIFY,
        prp1,
        cdw10: u32::from(IDENTIFY_CNS_CONTROLLER),
        ..Sqe::default()
    });
    assert_eq!(cqe.status(), Status::SUCCESS);
    let ctrl = h.read_guest(prp1, IDENT_CTRL_SIZE);
    let cqe = h.admin(Sqe {
        opcode: ADMIN_OPC_IDENTIFY,
        prp1,
        nsid: 1,
        cdw10: u32::from(IDENTIFY_CNS_NAMESPACE),
        ..Sqe::default()
    });
    assert_eq!(cqe.status(), Status::SUCCESS);
    let ns = h.read_guest(prp1, IDENT_NS_SIZE);
    Seen {
        serial: ctrl[4..24].to_vec(),
        model: ctrl[24..64].to_vec(),
        firmware: ctrl[64..72].to_vec(),
        cntlid: u16::from_le_bytes([ctrl[78], ctrl[79]]),
        nguid: ns[104..120].to_vec(),
        eui64: ns[120..128].to_vec(),
        subnqn: ctrl[768..1024].to_vec(),
    }
}

fn identify_as(identity: NvmeIdentity) -> Seen {
    let mut h = Harness::with_identity(identity);
    h.enable();
    identify(&mut h)
}

fn on_sysbhyve_5(func: u8) -> NvmeIdentity {
    NvmeIdentity::for_vm("SYSbhyve-5", Bdf::new_unchecked(0, 4, func))
}

/// The serial, model and firmware revision a C bhyve guest on the same
/// host reported for its disks at 0:4:3 and 0:4:4, an NGUID of this
/// VMM's own, and no EUI-64.
#[test]
fn a_guest_sees_the_identity_of_each_disk() {
    let three = identify_as(on_sysbhyve_5(3));
    assert_eq!(three.serial, b"NVME-4-3            ");
    assert_eq!(three.model, format!("{:<40}", "bhyve-NVMe").as_bytes());
    assert_eq!(three.firmware, b"1.0     ");
    assert_eq!(
        three.nguid,
        [
            0x25, 0x07, 0x2C, 0x2E, 0xED, 0xF1, 0x91, 0xC1, 0x58, 0x9C, 0xFC,
            0x20, 0x0D, 0xB4, 0x00, 0x23
        ]
    );
    assert_eq!(three.eui64, [0; 8]);

    let four = identify_as(on_sysbhyve_5(4));
    assert_eq!(four.serial, b"NVME-4-4            ");
    assert_eq!(
        four.nguid,
        [
            0x25, 0x07, 0x2C, 0x2E, 0xED, 0xF1, 0x91, 0xC1, 0x58, 0x9C, 0xFC,
            0x20, 0x0D, 0xB4, 0x00, 0x24
        ]
    );
    assert_eq!(four.eui64, [0; 8]);
}

#[test]
fn controllers_on_two_functions_of_one_device_differ() {
    let one = identify_as(on_sysbhyve_5(1));
    let two = identify_as(on_sysbhyve_5(2));
    assert_ne!(one.serial, two.serial, "serial");
    assert_ne!(one.cntlid, two.cntlid, "CNTLID");
    assert_ne!(one.nguid, two.nguid, "NGUID");
}

#[test]
fn a_given_serial_and_eui64_reach_the_guest() {
    let seen = identify_as(
        on_sysbhyve_5(3)
            .with_serial("disk0")
            .with_eui64(0x0102_0304_0506_0708),
    );
    assert_eq!(seen.serial, b"disk0               ");
    assert_eq!(seen.eui64, [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(seen.nguid, [0; 16], "C bhyve's answer has no NGUID");
}

/// The state an enabled controller with `identity` exports, and the
/// harness it came from.
fn exported(identity: NvmeIdentity) -> (Harness, Seen, DeviceMigrateState) {
    let mut src = Harness::with_identity(identity);
    src.enable();
    let before = identify(&mut src);
    src.ctrl.pause();
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("an enabled controller has state");
    (src, before, state)
}

/// A destination built as `identity` that took `state` from `src`,
/// resumed, with the guest's admin queue cursors where `src` left them.
fn restored(
    src: &Harness,
    identity: NvmeIdentity,
    state: &DeviceMigrateState,
) -> Harness {
    let mut dst = Harness::with_identity(identity);
    dst.ctrl.restore_migrate_state(state).expect("restore");
    dst.ctrl.resume();
    dst.admin_tail = src.admin_tail;
    dst.admin_cq_head = src.admin_cq_head;
    dst.admin_phase = src.admin_phase;
    dst.next_cid = src.next_cid;
    dst
}

/// vmm-migrate hands a device's state only to the device at the same
/// address, and that device reports what the source did.
#[test]
fn a_restored_controller_reports_the_identity_it_was_built_with() {
    let (src, before, state) = exported(on_sysbhyve_5(3));
    let mut dst = restored(&src, on_sysbhyve_5(3), &state);
    assert_eq!(identify(&mut dst), before);
}

/// The guest named its disks after what the source reported, so a
/// destination built under another name, a memory fork of the VM or
/// one started from a config without `-U`, reports the same until the
/// next cold boot. Linux drops a namespace whose identifiers change
/// across a reset.
#[test]
fn a_destination_reports_the_identity_the_source_did() {
    let mut source = on_sysbhyve_5(3);
    source.nguid = NGUID;
    let (src, before, state) = exported(source);
    let renamed =
        NvmeIdentity::for_vm("SYSbhyve-9", Bdf::new_unchecked(0, 4, 3))
            .with_serial("other");
    assert_ne!(identify_as(renamed), before, "built as another identity");
    let mut dst = restored(&src, renamed, &state);
    assert_eq!(identify(&mut dst), before);

    // And carries it on, for the next migration.
    dst.ctrl.pause();
    let again = dst.ctrl.export_migrate_state().expect("export");
    let (DeviceMigrateState::Nvme(first), Some(DeviceMigrateState::Nvme(next))) =
        (&state, &again)
    else {
        panic!("NVMe payloads");
    };
    assert_eq!(next.identity, first.identity);
}

/// A driver resetting the controller clears CC.EN, and the guest has
/// already named the disk after what Identify reported. A controller
/// moved then must report the same when the driver enables it again.
#[test]
fn a_controller_the_guest_has_disabled_carries_its_identity() {
    let mut src = Harness::with_identity(on_sysbhyve_5(3));
    src.enable();
    let before = identify(&mut src);
    src.reg_write32(REG_CC, 0);
    assert_eq!(src.csts() & CSTS_RDY, 0, "disabled");
    src.ctrl.pause();
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("a disabled controller carries its identity");

    let renamed =
        NvmeIdentity::for_vm("SYSbhyve-9", Bdf::new_unchecked(0, 4, 3));
    let mut dst = Harness::with_identity(renamed);
    dst.ctrl.restore_migrate_state(&state).expect("restore");
    dst.ctrl.resume();
    assert_eq!(dst.csts() & CSTS_RDY, 0, "still disabled");
    dst.enable();
    assert_eq!(identify(&mut dst), before);
}

/// A controller moved before its driver first enables it, as in a VM
/// paused during boot, reports the source's identity once the driver
/// does.
#[test]
fn a_controller_the_guest_never_enabled_carries_its_identity() {
    let source = on_sysbhyve_5(3);
    let before = identify_as(source);
    let src = Harness::with_identity(source);
    src.ctrl.pause();
    let state = src
        .ctrl
        .export_migrate_state()
        .expect("export")
        .expect("a controller never enabled carries its identity");

    let renamed =
        NvmeIdentity::for_vm("SYSbhyve-9", Bdf::new_unchecked(0, 4, 3));
    assert_ne!(identify_as(renamed), before, "built as another");
    let mut dst = Harness::with_identity(renamed);
    dst.ctrl.restore_migrate_state(&state).expect("restore");
    dst.ctrl.resume();
    assert_eq!(dst.csts() & CSTS_RDY, 0, "still disabled");
    dst.enable();
    assert_eq!(identify(&mut dst), before);
}

/// The VS register is this build's, so a source that reported another
/// version cannot be matched; and a field the pages cannot hold is a
/// payload no source made.
#[test]
fn a_destination_refuses_an_identity_it_cannot_report() {
    let cases: [(&str, fn(&mut NvmeMigrateIdentity)); 5] = [
        ("version", |id| id.version = 0x0001_0000),
        ("serial", |id| id.serial.truncate(19)),
        ("model", |id| id.model = "m".repeat(41)),
        ("firmware", |id| id.firmware = "f".repeat(9)),
        ("SUBNQN", |id| id.subnqn.push(0)),
    ];
    for (what, spoil) in cases {
        let (_, _, mut state) = exported(on_sysbhyve_5(3));
        let DeviceMigrateState::Nvme(mig) = &mut state else {
            panic!("an NVMe payload");
        };
        spoil(mig.identity.as_mut().expect("identity"));
        let dst = Harness::with_identity(on_sysbhyve_5(3));
        let err = dst.ctrl.restore_migrate_state(&state).expect_err(what);
        assert!(err.to_string().contains(what), "{what}: {err}");
    }
}

/// A v13 source reported NVMe 1.0 and no namespace IDs, and its payload
/// says nothing of either.
#[test]
fn a_destination_refuses_state_that_carries_no_identity() {
    let (_, _, mut state) = exported(on_sysbhyve_5(3));
    let DeviceMigrateState::Nvme(mig) = &mut state else {
        panic!("an NVMe payload");
    };
    assert!(mig.identity.is_some(), "the source carries its identity");
    mig.identity = None;
    let dst = Harness::with_identity(on_sysbhyve_5(3));
    let err = dst.ctrl.restore_migrate_state(&state).expect_err("none");
    assert!(err.to_string().contains("identity"), "{err}");
}

/// Identify with any CNS: the status, and the page the data lands in.
fn identify_cns(h: &mut Harness, cns: u8, nsid: u32) -> (Status, Vec<u8>) {
    let prp1 = 0x20000;
    h.fill(prp1, PAGE_SIZE, 0xAA);
    let cqe = h.admin(Sqe {
        opcode: ADMIN_OPC_IDENTIFY,
        prp1,
        nsid,
        cdw10: u32::from(cns),
        ..Sqe::default()
    });
    (cqe.status(), h.read_guest(prp1, PAGE_SIZE))
}

/// The NSIDs in an active namespace list, up to its first zero.
fn nsids(list: &[u8]) -> Vec<u32> {
    list.as_chunks::<4>()
        .0
        .iter()
        .map(|&b| u32::from_le_bytes(b))
        .take_while(|&nsid| nsid != 0)
        .collect()
}

/// A guest that reads NVMe 1.1 or later lists the namespaces before it
/// identifies one. The list holds the active NSIDs above the one given.
#[test]
fn the_active_namespace_list_holds_namespace_1() {
    let mut h = Harness::new();
    h.enable();
    let (status, list) = identify_cns(&mut h, IDENTIFY_CNS_ACTIVE_NS_LIST, 0);
    assert_eq!(status, Status::SUCCESS);
    assert_eq!(nsids(&list), [1]);
    assert!(list[4..].iter().all(|&b| b == 0), "the rest is zero");

    let (status, list) = identify_cns(&mut h, IDENTIFY_CNS_ACTIVE_NS_LIST, 1);
    assert_eq!(status, Status::SUCCESS);
    assert!(list.iter().all(|&b| b == 0), "nothing above NSID 1");
}

#[test]
fn the_active_namespace_list_refuses_the_reserved_nsids() {
    let mut h = Harness::new();
    h.enable();
    for nsid in [0xFFFF_FFFE, 0xFFFF_FFFF] {
        let (status, list) =
            identify_cns(&mut h, IDENTIFY_CNS_ACTIVE_NS_LIST, nsid);
        assert_eq!(status, Status::of(SC_INVALID_NS | SC_DNR), "{nsid:#x}");
        assert!(list.iter().all(|&b| b == 0xAA), "{nsid:#x}: no data");
    }
}

/// Linux reads NVMe 1.3 and later and drops a namespace whose
/// descriptor list it cannot read. The list holds the NGUID, the same
/// bytes Identify Namespace reports.
#[test]
fn the_namespace_descriptor_list_holds_the_nguid() {
    let mut h = Harness::with_identity(on_sysbhyve_5(3));
    h.enable();
    let nguid = identify(&mut h).nguid;
    let (status, list) = identify_cns(&mut h, IDENTIFY_CNS_NS_DESC_LIST, 1);
    assert_eq!(status, Status::SUCCESS);
    // NIDT 2 (NGUID), NIDL 16, two reserved bytes, then the ID.
    assert_eq!(list[..4], [2, 16, 0, 0]);
    assert_eq!(list[4..20], nguid[..]);
    assert!(list[20..].iter().all(|&b| b == 0), "the rest is zero");
}

/// With `eui64=` the list is C bhyve's: one EUI-64 descriptor.
#[test]
fn a_given_eui64_is_the_one_descriptor() {
    let identity = on_sysbhyve_5(3).with_eui64(0x0102_0304_0506_0708);
    let mut h = Harness::with_identity(identity);
    h.enable();
    let (status, list) = identify_cns(&mut h, IDENTIFY_CNS_NS_DESC_LIST, 1);
    assert_eq!(status, Status::SUCCESS);
    // NIDT 1 (IEEE EUI-64), NIDL 8, two reserved bytes, then the ID.
    assert_eq!(list[..4], [1, 8, 0, 0]);
    assert_eq!(list[4..12], [1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(list[12..].iter().all(|&b| b == 0), "the rest is zero");
}

const NGUID: [u8; 16] = [
    0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32, 0x10, 0x58, 0x9C, 0xFC, 0x20,
    0x01, 0x23, 0x45, 0x67,
];

/// Identify Namespace bytes 119:104, in the order they are written, and
/// a descriptor for each identifier that is not zero.
#[test]
fn a_namespace_reports_its_nguid() {
    let mut identity = on_sysbhyve_5(3);
    identity.eui64 = [1, 2, 3, 4, 5, 6, 7, 8];
    identity.nguid = NGUID;
    let mut h = Harness::with_identity(identity);
    h.enable();
    let (status, ns) = identify_cns(&mut h, IDENTIFY_CNS_NAMESPACE, 1);
    assert_eq!(status, Status::SUCCESS);
    assert_eq!(ns[104..120], NGUID);
    let eui64 = ns[120..128].to_vec();

    let (status, list) = identify_cns(&mut h, IDENTIFY_CNS_NS_DESC_LIST, 1);
    assert_eq!(status, Status::SUCCESS);
    assert_eq!(list[..4], [1, 8, 0, 0]);
    assert_eq!(list[4..12], eui64[..]);
    // NIDT 2 (NGUID), NIDL 16.
    assert_eq!(list[12..16], [2, 16, 0, 0]);
    assert_eq!(list[16..32], NGUID);
    assert!(list[32..].iter().all(|&b| b == 0), "the rest is zero");
}

/// An EUI-64 of 0h is no EUI-64, and has no descriptor.
#[test]
fn a_namespace_without_an_eui64_lists_only_its_nguid() {
    let mut identity = on_sysbhyve_5(3);
    identity.eui64 = [0; 8];
    identity.nguid = NGUID;
    let mut h = Harness::with_identity(identity);
    h.enable();
    let (_, ns) = identify_cns(&mut h, IDENTIFY_CNS_NAMESPACE, 1);
    assert_eq!(ns[120..128], [0; 8]);
    let (status, list) = identify_cns(&mut h, IDENTIFY_CNS_NS_DESC_LIST, 1);
    assert_eq!(status, Status::SUCCESS);
    assert_eq!(list[..4], [2, 16, 0, 0]);
    assert_eq!(list[4..20], NGUID);
    assert!(list[20..].iter().all(|&b| b == 0), "the rest is zero");
}

#[test]
fn the_namespace_descriptor_list_is_only_for_namespace_1() {
    let mut h = Harness::new();
    h.enable();
    for nsid in [0, 2, 0xFFFF_FFFF] {
        let (status, list) =
            identify_cns(&mut h, IDENTIFY_CNS_NS_DESC_LIST, nsid);
        assert_eq!(status, Status::of(SC_INVALID_NS | SC_DNR), "{nsid:#x}");
        assert!(list.iter().all(|&b| b == 0xAA), "{nsid:#x}: no data");
    }
}

/// Identify Controller names the version the VS register reports, an
/// I/O controller, and SANICAP 0h: NVMe 1.4c requires it cleared when
/// the Sanitize command is not supported, NODMMAS included. C bhyve
/// reports NODMMAS 01b.
#[test]
fn identify_controller_reports_its_version_type_and_sanicap() {
    let mut h = Harness::new();
    h.enable();
    let (status, ctrl) = identify_cns(&mut h, IDENTIFY_CNS_CONTROLLER, 0);
    assert_eq!(status, Status::SUCCESS);
    let dword = |at: usize| {
        u32::from_le_bytes(ctrl[at..at + 4].try_into().expect("4 bytes"))
    };
    assert_eq!(dword(80), h.reg_read32(REG_VS), "VER");
    assert_eq!(ctrl[111], 1, "CNTRLTYPE: I/O controller");
    assert_eq!(dword(328), 0, "SANICAP: no Sanitize command");
}

/// C bhyve reports NVMe 1.4, and an illumos guest reads the EUI-64 only
/// from a controller of 1.1 or later.
#[test]
fn the_controller_reports_nvme_1_4() {
    let h = Harness::new();
    assert_eq!(h.reg_read32(REG_VS), 0x0001_0400);
}

/// The SUBNQN C bhyve's pci_nvme_init_ctrldata() writes: the VM name
/// and the controller's address, NUL-padded.
#[test]
fn the_subnqn_is_c_bhyve_s() {
    #[cfg(not(target_os = "freebsd"))]
    let want = "nqn.2013-12.org.illumos:bhyve-SYSbhyve-5-0-4-3";
    #[cfg(target_os = "freebsd")]
    let want = "nqn.2013-12.org.freebsd:bhyve-SYSbhyve-5-0-4-3";
    let seen = identify_as(on_sysbhyve_5(3));
    assert_eq!(seen.subnqn[..want.len()], *want.as_bytes());
    assert!(seen.subnqn[want.len()..].iter().all(|&b| b == 0));
}

/// An NQN is at most 223 bytes. The name gives way, never the address,
/// or two controllers of one VM would name one subsystem.
#[test]
fn a_long_name_is_cut_and_its_subnqn_keeps_the_address() {
    // 'é' is two bytes, so a cut by bytes alone would split one.
    for name in ["n".repeat(300), "é".repeat(150)] {
        let mut seen = Vec::new();
        for func in [0, 1] {
            let id =
                NvmeIdentity::for_vm(&name, Bdf::new_unchecked(0, 4, func));
            let len = id.subnqn.iter().position(|&b| b == 0).expect("a NUL");
            assert!((222..=223).contains(&len), "{len} bytes");
            let nqn = std::str::from_utf8(&id.subnqn[..len]).expect("UTF-8");
            assert!(nqn.ends_with(&format!("-0-4-{func}")), "{nqn}");
            seen.push(nqn.to_string());
        }
        assert_ne!(seen[0], seen[1]);
    }
}
