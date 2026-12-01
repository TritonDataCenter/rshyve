// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests for the tap network device, with a datagram socket pair in
//! place of the tap.

use super::*;
use crate::bits;
use crate::queue::VirtqDesc;
use std::os::unix::net::UnixDatagram;
use std::time::Instant;

const DESC_GPA: u64 = 0x1000;
const AVAIL_GPA: u64 = 0x1100;
const USED_GPA: u64 = 0x1200;
const DATA_GPA: u64 = 0x2000;
const MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 1];

fn device() -> (Arc<PhysMap>, VirtioNetTap, UnixDatagram) {
    let physmap =
        Arc::new(PhysMap::new_anon(DESC_GPA, 0x2000).expect("memory"));
    let (ours, peer) = UnixDatagram::pair().expect("socket pair");
    ours.set_nonblocking(true).expect("nonblocking");
    let dev = VirtioNetTap::new(
        ours.into(),
        MAC,
        Arc::clone(&physmap),
        slog::Logger::root(slog::Discard, slog::o!()),
    )
    .expect("device");
    (physmap, dev, peer)
}

fn queue(physmap: &PhysMap) -> VirtQueue {
    let mut queue = VirtQueue::new(4);
    queue.set_addr_modern(DESC_GPA, AVAIL_GPA, USED_GPA);
    for at in [AVAIL_GPA, USED_GPA] {
        physmap
            .lookup(at, 4)
            .expect("ring header")
            .write_bytes(&[0; 4])
            .expect("zero ring header");
    }
    queue
}

/// Publish descriptor 0 naming `len` bytes at `DATA_GPA`.
fn post(physmap: &PhysMap, len: u32, writable: bool, avail_idx: u16) {
    physmap
        .lookup(DESC_GPA, 16)
        .expect("descriptor")
        .write(&VirtqDesc {
            addr: DATA_GPA,
            len,
            flags: if writable {
                bits::VRING_DESC_F_WRITE
            } else {
                0
            },
            next: 0,
        })
        .expect("write descriptor");
    let slot = u64::from(avail_idx.wrapping_sub(1) % 4);
    physmap
        .lookup(AVAIL_GPA + 4 + slot * 2, 2)
        .expect("avail entry")
        .write::<u16>(&0)
        .expect("write avail entry");
    physmap
        .lookup(AVAIL_GPA + 2, 2)
        .expect("avail index")
        .write::<u16>(&avail_idx)
        .expect("write avail index");
}

fn used_idx(physmap: &PhysMap) -> u16 {
    physmap
        .lookup(USED_GPA + 2, 2)
        .expect("used index")
        .read::<u16>()
        .expect("read used index")
}

fn used_len(physmap: &PhysMap, slot: u64) -> u32 {
    physmap
        .lookup(USED_GPA + 8 + slot * 8, 4)
        .expect("used length")
        .read::<u32>()
        .expect("read used length")
}

fn read(physmap: &PhysMap, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    physmap
        .lookup(DATA_GPA, len)
        .expect("data")
        .read_bytes(&mut buf)
        .expect("read data");
    buf
}

fn wait_for_used(physmap: &PhysMap, want: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if used_idx(physmap) == want {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// A frame from the guest's MAC to the broadcast address.
fn frame() -> Vec<u8> {
    let mut f = vec![0xff; 6];
    f.extend(MAC);
    f.extend(12..60u8);
    f
}

#[test]
fn a_sent_frame_reaches_the_tap_without_its_header() {
    let (physmap, dev, peer) = device();
    dev.set_features(bits::VIRTIO_F_VERSION_1);
    let mut queues = [queue(&physmap), queue(&physmap)];
    let mut chain = vec![0xaa; HDR_LEN];
    chain.extend(frame());
    physmap
        .lookup(DATA_GPA, chain.len())
        .expect("data")
        .write_bytes(&chain)
        .expect("write frame");
    post(&physmap, chain.len() as u32, false, 1);

    dev.notify_queue(NET_TX_QUEUE, &mut queues, &physmap);

    let mut got = [0u8; 128];
    let n = peer.recv(&mut got).expect("frame on the tap");
    assert_eq!(&got[..n], frame().as_slice());
    assert_eq!(used_idx(&physmap), 1);
}

#[test]
fn a_frame_from_another_mac_is_not_sent() {
    let (physmap, dev, peer) = device();
    dev.set_features(bits::VIRTIO_F_VERSION_1);
    let mut queues = [queue(&physmap), queue(&physmap)];
    let mut chain = vec![0; HDR_LEN];
    let mut spoofed = frame();
    spoofed[6..12].copy_from_slice(&[0x02, 0, 0, 0, 0, 2]);
    chain.extend(spoofed);
    physmap
        .lookup(DATA_GPA, chain.len())
        .expect("data")
        .write_bytes(&chain)
        .expect("write frame");
    post(&physmap, chain.len() as u32, false, 1);
    peer.set_nonblocking(true).expect("nonblocking");

    dev.notify_queue(NET_TX_QUEUE, &mut queues, &physmap);

    assert_eq!(used_idx(&physmap), 1);
    assert!(
        peer.recv(&mut [0u8; 128]).is_err(),
        "spoofed frame was sent"
    );
    assert_eq!(dev.dropped(), 1);
}

#[test]
fn pause_waits_for_a_delivery_in_flight() {
    let (_physmap, dev, _peer) = device();
    let held = dev.shared.delivery.lock().expect("delivery");
    let paused = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            dev.pause();
            paused.store(true, Ordering::Release);
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!paused.load(Ordering::Acquire), "pause did not wait");
        drop(held);
    });
    assert!(paused.load(Ordering::Acquire));
}

#[test]
fn a_frame_from_the_tap_lands_with_one_buffer_in_the_header() {
    let (physmap, dev, peer) = device();
    dev.set_features(bits::VIRTIO_F_VERSION_1);
    let mut queues = [queue(&physmap), queue(&physmap)];
    post(&physmap, 2048, true, 1);
    dev.notify_queue(NET_RX_QUEUE, &mut queues, &physmap);

    peer.send(&frame()).expect("send frame");

    assert!(wait_for_used(&physmap, 1), "frame was not delivered");
    assert_eq!(used_len(&physmap, 0), (HDR_LEN + 60) as u32);
    let got = read(&physmap, HDR_LEN + 60);
    let mut hdr = [0u8; HDR_LEN];
    hdr[10] = 1;
    assert_eq!(&got[..HDR_LEN], &hdr);
    assert_eq!(&got[HDR_LEN..], frame().as_slice());
}

#[test]
fn a_legacy_driver_gets_the_short_header() {
    let (physmap, dev, peer) = device();
    let mut queues = [queue(&physmap), queue(&physmap)];
    post(&physmap, 2048, true, 1);
    dev.notify_queue(NET_RX_QUEUE, &mut queues, &physmap);

    peer.send(&frame()).expect("send frame");

    assert!(wait_for_used(&physmap, 1), "frame was not delivered");
    assert_eq!(used_len(&physmap, 0), (HDR_LEN_LEGACY + 60) as u32);
    assert_eq!(
        &read(&physmap, HDR_LEN_LEGACY + 60)[HDR_LEN_LEGACY..],
        frame()
    );
}

#[test]
fn a_frame_that_arrives_first_waits_for_a_chain() {
    let (physmap, dev, peer) = device();
    dev.set_features(bits::VIRTIO_F_VERSION_1);
    let mut queues = [queue(&physmap), queue(&physmap)];
    peer.send(&frame()).expect("send frame");
    let deadline = Instant::now() + Duration::from_secs(5);
    while dev.shared.backlog.lock().expect("backlog").is_empty() {
        assert!(Instant::now() < deadline, "frame was not read");
        std::thread::sleep(Duration::from_millis(5));
    }

    post(&physmap, 2048, true, 1);
    dev.notify_queue(NET_RX_QUEUE, &mut queues, &physmap);

    assert!(wait_for_used(&physmap, 1), "frame was not delivered");
}

#[test]
fn a_chain_too_small_drops_the_frame_and_keeps_the_chain() {
    let (physmap, dev, peer) = device();
    dev.set_features(bits::VIRTIO_F_VERSION_1);
    let mut queues = [queue(&physmap), queue(&physmap)];
    post(&physmap, 32, true, 1);
    dev.notify_queue(NET_RX_QUEUE, &mut queues, &physmap);

    peer.send(&frame()).expect("send frame");
    let deadline = Instant::now() + Duration::from_secs(5);
    while dev.dropped() == 0 {
        assert!(Instant::now() < deadline, "frame was not dropped");
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(used_idx(&physmap), 0);
    assert_eq!(dev.shared.pending_rx.lock().expect("pending").len(), 1);
}

#[test]
fn a_paused_device_delivers_on_resume() {
    let (physmap, dev, peer) = device();
    dev.set_features(bits::VIRTIO_F_VERSION_1);
    let mut queues = [queue(&physmap), queue(&physmap)];
    post(&physmap, 2048, true, 1);
    dev.notify_queue(NET_RX_QUEUE, &mut queues, &physmap);
    dev.pause();

    peer.send(&frame()).expect("send frame");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(used_idx(&physmap), 0, "delivered while paused");

    dev.resume();
    assert!(wait_for_used(&physmap, 1), "frame was not delivered");
}

#[test]
fn an_oversized_chain_is_not_sent() {
    let (physmap, dev, peer) = device();
    dev.set_features(bits::VIRTIO_F_VERSION_1);
    let mut queues = [queue(&physmap), queue(&physmap)];
    post(&physmap, (HDR_LEN + FRAME_MAX + 1) as u32, false, 1);
    peer.set_nonblocking(true).expect("nonblocking");
    // The descriptor runs past mapped memory too; either refusal is
    // enough, and the head must still go back.
    dev.notify_queue(NET_TX_QUEUE, &mut queues, &physmap);

    assert_eq!(used_idx(&physmap), 1);
    assert!(peer.recv(&mut [0u8; 16]).is_err(), "frame was sent");
    assert_eq!(dev.dropped(), 1);
}

#[test]
fn halt_stops_the_reader() {
    let (_physmap, dev, _peer) = device();
    let started = Instant::now();
    dev.halt();
    assert!(dev.reader.lock().expect("reader").is_none());
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn the_config_carries_the_mac_and_link_up() {
    let (_physmap, dev, _peer) = device();
    for (i, byte) in MAC.iter().enumerate() {
        assert_eq!(dev.cfg_read(i as u16, 1), u32::from(*byte));
    }
    assert_eq!(dev.cfg_read(6, 2), u32::from(VIRTIO_NET_S_LINK_UP));
}

#[test]
fn macs_parse_strictly() {
    assert_eq!(parse_mac("02:00:00:00:00:01").unwrap(), MAC);
    for bad in [
        "",
        "02:00:00:00:00",
        "02:00:00:00:00:01:02",
        "2:0:0:0:0:1",
        "zz:00:00:00:00:01",
        "01:00:00:00:00:01",
    ] {
        assert!(parse_mac(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_link_reads_down_while_a_bounce_holds_it() {
    let (_physmap, dev, _peer) = device();
    assert_eq!(dev.cfg_read(6, 2), u32::from(VIRTIO_NET_S_LINK_UP));
    dev.link_down.store(true, Ordering::Release);
    assert_eq!(dev.cfg_read(6, 2), 0);
    dev.link_down.store(false, Ordering::Release);
    assert_eq!(dev.cfg_read(6, 2), u32::from(VIRTIO_NET_S_LINK_UP));
}
