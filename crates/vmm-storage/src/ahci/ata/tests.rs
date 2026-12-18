// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use std::time::{Duration, Instant};
use vmm_core::common::WriteOp;
use vmm_devices::{FlushIntent, Lifecycle};

const CLB: u64 = 0x1000;
const FB: u64 = 0x2000;
const CT: u64 = 0x3000;
const DATA: u64 = 0x4000;
const SIZE: usize = 2 << 20;

fn controller(ro: bool) -> (Arc<AhciCtrl>, tempfile::NamedTempFile) {
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().set_len(SIZE as u64).unwrap();
    let c = AhciCtrl::open_disk(
        file.path(),
        ro,
        Arc::new(PhysMap::new_anon(0, SIZE + 0x4000).unwrap()),
        Arc::new(MmioBus::new()),
        None,
        slog::Logger::root(slog::Discard, slog::o!()),
    )
    .unwrap();
    reg(&c, PX_CLB, CLB as u32);
    reg(&c, PX_FB, FB as u32);
    reg(&c, PX_CMD, PXCMD_FRE | PXCMD_ST);
    (c, file)
}

fn reg(c: &AhciCtrl, off: usize, v: u32) {
    c.abar_write(AHCI_OFFSET + off, &WriteOp::from_buf(&v.to_le_bytes()));
}
fn put(c: &AhciCtrl, addr: u64, data: &[u8]) {
    c.physmap
        .lookup(addr, data.len())
        .unwrap()
        .write_bytes(data)
        .unwrap();
}
fn get(c: &AhciCtrl, addr: u64, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    c.physmap
        .lookup(addr, len)
        .unwrap()
        .read_bytes(&mut data)
        .unwrap();
    data
}
fn submit(c: &AhciCtrl, op: u8, count: u16, write: bool, prds: &[(u64, u32)]) {
    issue(c, op, 0, count, write, prds);
}
fn issue(
    c: &AhciCtrl,
    op: u8,
    feature: u8,
    count: u16,
    write: bool,
    prds: &[(u64, u32)],
) {
    let mut hdr = [0; 32];
    hdr[0] = 5 | if write { 64 } else { 0 };
    hdr[2] = prds.len() as u8;
    hdr[8..16].copy_from_slice(&CT.to_le_bytes());
    let mut table = vec![0; 128 + 16 * prds.len()];
    table[0..4].copy_from_slice(&[0x27, 0x80, op, feature]);
    table[7] = 0x40;
    table[12..14].copy_from_slice(&count.to_le_bytes());
    for (entry, (addr, len)) in
        table[128..].as_chunks_mut::<16>().0.iter_mut().zip(prds)
    {
        entry[..8].copy_from_slice(&addr.to_le_bytes());
        entry[12..].copy_from_slice(&(len - 1).to_le_bytes());
    }
    put(c, CLB, &hdr);
    put(c, CT, &table);
    reg(c, PX_CI, 1);
}
fn wait(c: &AhciCtrl) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = c.state.lock().unwrap();
        if st.transfer == Transfer::Idle {
            return st.port.tfd;
        }
        drop(st);
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[test]
fn identify_and_large_split_dma_round_trip() {
    let (c, _file) = controller(false);
    assert_eq!(c.read_dword(AHCI_OFFSET + PX_SIG), PXSIG_ATA);
    submit(&c, ATA_ATA_IDENTIFY, 0, false, &[(DATA, 512)]);
    assert_eq!(wait(&c), TFD_OK);
    assert_eq!(get(&c, CLB + 4, 4), 512u32.to_le_bytes());
    assert_eq!(get(&c, FB + FIS_OFF_PSFIS as u64, 1), [FIS_TYPE_PIOSETUP]);
    assert_eq!(get(&c, DATA + 200, 8), 4096u64.to_le_bytes());
    let prds = [(DATA, 510), (DATA + 510, SIZE as u32 - 510)];
    let input: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
    put(&c, DATA, &input);
    submit(&c, 0x35, 4096, true, &prds);
    assert_eq!(wait(&c), TFD_OK);
    for op in [0xe7, 0xea] {
        submit(&c, op, 0, false, &[]);
        assert_eq!(wait(&c), TFD_OK);
    }
    put(&c, DATA, &vec![0; SIZE]);
    submit(&c, 0x25, 4096, false, &prds);
    assert_eq!(wait(&c), TFD_OK);
    assert!(get(&c, DATA, SIZE) == input);
    assert_eq!(get(&c, CLB + 4, 4), (SIZE as u32).to_le_bytes());
    assert_eq!(c.read_dword(AHCI_OFFSET + PX_CI), 0);
    c.flush_backing(FlushIntent::Durable).unwrap();
}

#[test]
fn bad_direction_short_prdt_read_only_and_failed_read_report_errors() {
    for (ro, write, bytes) in
        [(false, false, 512), (false, true, 510), (true, true, 512)]
    {
        let (c, file) = controller(ro);
        put(&c, DATA, &[3; 512]);
        submit(&c, 0xca, 1, write, &[(DATA, bytes)]);
        assert_eq!(wait(&c), TFD_ABORT);
        assert_ne!(c.read_dword(AHCI_OFFSET + PX_IS) & PXIS_TFES, 0);
        assert_eq!(std::fs::read(file.path()).unwrap()[0], 0);
    }
    let (c, file) = controller(false);
    file.as_file().set_len(0).unwrap();
    submit(&c, 0xc8, 1, false, &[(DATA, 512)]);
    assert_eq!(wait(&c), command::IO_ERROR);
    assert_ne!(c.read_dword(AHCI_OFFSET + PX_IS) & PXIS_TFES, 0);
}

#[test]
fn reset_revokes_dma_and_holds_new_commands_until_the_worker_returns() {
    let (c, _file) = controller(false);
    let Media::Disk(d) = &c.media else {
        unreachable!()
    };
    let (tx, rx) = mpsc::channel();
    *d.park.lock().unwrap() = Some(rx);
    submit(&c, 0xc8, 1, false, &[(DATA, 512)]);
    c.pause();
    assert!(!c.is_quiesced());
    c.abar_write(HBA_GHC, &WriteOp::from_buf(&GHC_HR.to_le_bytes()));
    c.resume();
    reg(&c, PX_CMD, PXCMD_ST | PXCMD_FRE);
    put(&c, DATA, &[0xab; 512]);
    submit(&c, 0x30, 1, true, &[(DATA, 512)]);
    assert_eq!(c.read_dword(AHCI_OFFSET + PX_CI), 1);
    tx.send(()).unwrap();
    assert_eq!(wait(&c), TFD_OK);
    assert_eq!(*c.completion_count.lock().unwrap(), 1);
    assert_eq!(get(&c, DATA, 512), [0xab; 512]);
    submit(&c, 0x20, 1, false, &[(DATA, 512)]);
    assert_eq!(wait(&c), TFD_OK);
    assert_eq!(get(&c, DATA, 512), [0xab; 512]);
}

#[test]
fn durable_flush_preserves_a_paused_write_until_resume() {
    let (c, file) = controller(false);
    c.pause();
    put(&c, DATA, &[0xa5; 512]);
    submit(&c, 0x35, 1, true, &[(DATA, 512)]);
    c.flush_backing(FlushIntent::Durable).unwrap();
    assert!(c.is_quiesced());
    assert_eq!(c.read_dword(AHCI_OFFSET + PX_CI), 1);
    assert_eq!(*c.completion_count.lock().unwrap(), 0);
    assert_eq!(&std::fs::read(file.path()).unwrap()[..512], &[0; 512]);

    c.resume();
    assert_eq!(wait(&c), TFD_OK);
    assert_eq!(c.read_dword(AHCI_OFFSET + PX_CI), 0);
    assert_eq!(*c.completion_count.lock().unwrap(), 1);
    assert_eq!(&std::fs::read(file.path()).unwrap()[..512], &[0xa5; 512]);
}

#[test]
fn identify_tracks_cache_changes_after_set_features_completes() {
    let (c, _file) = controller(false);
    for (feature, enabled) in [(0x82, false), (0x02, true)] {
        issue(&c, ATA_SETFEATURES, feature, 0, false, &[]);
        assert_eq!(wait(&c), TFD_OK);
        submit(&c, ATA_ATA_IDENTIFY, 0, false, &[(DATA, 512)]);
        assert_eq!(wait(&c), TFD_OK);
        assert_ne!(get(&c, DATA + 82 * 2, 1)[0] & 0x20, 0);
        assert_eq!(get(&c, DATA + 85 * 2, 1)[0] & 0x20 != 0, enabled);
    }
}
