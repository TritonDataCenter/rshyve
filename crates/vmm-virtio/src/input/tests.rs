// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use super::*;
use crate::queue::VirtqDesc;

const MEM_GPA: u64 = 0x1000;
const MEM_LEN: usize = 0x3000;
const DESC_GPA: u64 = 0x1000;
const AVAIL_GPA: u64 = 0x1400;
const USED_GPA: u64 = 0x1600;
/// Event buffer `i` lives at `DATA_GPA + i * DATA_STRIDE`.
const DATA_GPA: u64 = 0x2000;
const DATA_STRIDE: u64 = 0x20;
const UNMAPPED_GPA: u64 = 0x9000_0000;
const VIRTQ_DESC_F_WRITE: u16 = 2;

const KEY_A: u16 = 30;

struct Guest {
    physmap: Arc<PhysMap>,
    dev: VirtioInput,
    queues: Vec<VirtQueue>,
    /// What the driver has published to the event ring.
    avail_idx: u16,
}

impl Guest {
    fn new(kind: InputKind) -> Self {
        let physmap =
            Arc::new(PhysMap::new_anon(MEM_GPA, MEM_LEN).expect("memory"));
        let mut events = VirtQueue::new(QUEUE_SIZE);
        events.set_addr_modern(DESC_GPA, AVAIL_GPA, USED_GPA);
        let dev = VirtioInput::new(
            kind,
            Arc::clone(&physmap),
            slog::Logger::root(slog::Discard, slog::o!()),
        );
        dev.queue_addr_set(EVENT_QUEUE, &events);
        Self {
            physmap,
            dev,
            queues: vec![events],
            avail_idx: 0,
        }
    }

    fn desc(&self, idx: u16, addr: u64, len: u32, flags: u16) {
        self.physmap
            .lookup(DESC_GPA + u64::from(idx) * 16, 16)
            .expect("descriptor")
            .write(&VirtqDesc {
                addr,
                len,
                flags,
                next: 0,
            })
            .expect("write descriptor");
    }

    /// Post descriptor `idx` as an event buffer of `len` bytes at
    /// `addr`, and kick.
    fn post_at(&mut self, idx: u16, addr: u64, len: u32) {
        self.desc(idx, addr, len, VIRTQ_DESC_F_WRITE);
        let slot = u64::from(self.avail_idx % QUEUE_SIZE);
        self.physmap
            .lookup(AVAIL_GPA + 4 + slot * 2, 2)
            .expect("avail entry")
            .write::<u16>(&idx)
            .expect("write avail entry");
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.physmap
            .lookup(AVAIL_GPA + 2, 2)
            .expect("avail idx")
            .write::<u16>(&self.avail_idx)
            .expect("write avail idx");
        self.dev
            .notify_queue(EVENT_QUEUE, &mut self.queues, &self.physmap);
    }

    fn post(&mut self, idx: u16) {
        self.post_at(idx, data_gpa(idx), EVENT_SIZE as u32);
    }

    fn used_idx(&self) -> u16 {
        self.physmap
            .lookup(USED_GPA + 2, 2)
            .expect("used idx")
            .read::<u16>()
            .expect("read used idx")
    }

    /// Used entry `slot`: (descriptor, length).
    fn used(&self, slot: u16) -> (u32, u32) {
        let at = USED_GPA + 4 + u64::from(slot % QUEUE_SIZE) * 8;
        let e = self.physmap.lookup(at, 8).expect("used entry");
        let id = e.read::<u32>().expect("id");
        let len = e.subregion(4, 4).expect("len").read::<u32>().expect("len");
        (id, len)
    }

    /// The event in buffer `idx`.
    fn event(&self, idx: u16) -> Event {
        let mut b = [0u8; EVENT_SIZE];
        self.physmap
            .lookup(data_gpa(idx), EVENT_SIZE)
            .expect("buffer")
            .read_bytes(&mut b)
            .expect("read buffer");
        Event::new(
            u16::from_le_bytes([b[0], b[1]]),
            u16::from_le_bytes([b[2], b[3]]),
            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        )
    }

    /// The events delivered so far, in order.
    fn delivered(&self) -> Vec<Event> {
        (0..self.used_idx())
            .map(|slot| self.used(slot))
            .filter(|(_, len)| *len as usize == EVENT_SIZE)
            .map(|(id, _)| self.event(id as u16))
            .collect()
    }

    fn cfg(&self, select: u8, subsel: u8) -> (u8, Vec<u8>) {
        self.dev.cfg_write(0, u32::from(select), 1);
        self.dev.cfg_write(1, u32::from(subsel), 1);
        let size = self.dev.cfg_read(2, 1) as u8;
        let payload = (0..u16::from(size))
            .map(|i| self.dev.cfg_read(CFG_HEADER as u16 + i, 1) as u8)
            .collect();
        (size, payload)
    }
}

fn data_gpa(idx: u16) -> u64 {
    DATA_GPA + u64::from(idx) * DATA_STRIDE
}

fn key(code: u16, down: bool) -> Event {
    Event::new(EV_KEY, code, u32::from(down))
}

fn bit(bitmap: &[u8], code: u16) -> bool {
    bitmap
        .get(usize::from(code / 8))
        .is_some_and(|b| b & (1 << (code % 8)) != 0)
}

#[test]
fn the_keyboard_describes_itself() {
    let g = Guest::new(InputKind::Keyboard);
    let (size, name) = g.cfg(CFG_ID_NAME, 0);
    assert_eq!(&name, b"rshyve virtio keyboard");
    assert_eq!(usize::from(size), name.len());

    let (size, ids) = g.cfg(CFG_ID_DEVIDS, 0);
    assert_eq!(size, 8);
    assert_eq!(u16::from_le_bytes([ids[0], ids[1]]), BUS_VIRTUAL);

    let (_, keys) = g.cfg(CFG_EV_BITS, EV_KEY as u8);
    assert!(bit(&keys, KEY_A));
    assert!(bit(&keys, 103), "KEY_UP");
    assert!(!bit(&keys, BTN_LEFT));
    assert!(!bit(&keys, 116), "KEY_POWER is not offered");

    let (size, _) = g.cfg(CFG_EV_BITS, EV_REP as u8);
    assert_eq!(size, 1, "a size says the keyboard repeats");
    assert_eq!(g.cfg(CFG_EV_BITS, EV_ABS as u8).0, 0);
    assert_eq!(g.cfg(CFG_ABS_INFO, ABS_X as u8).0, 0);
}

#[test]
fn the_tablet_describes_its_axes_and_buttons() {
    let g = Guest::new(InputKind::Tablet);
    let (_, abs) = g.cfg(CFG_EV_BITS, EV_ABS as u8);
    assert!(bit(&abs, ABS_X) && bit(&abs, ABS_Y));
    let (_, keys) = g.cfg(CFG_EV_BITS, EV_KEY as u8);
    for code in [BTN_LEFT, BTN_MIDDLE, BTN_RIGHT] {
        assert!(bit(&keys, code));
    }
    assert!(!bit(&keys, KEY_A));
    let (_, rel) = g.cfg(CFG_EV_BITS, EV_REL as u8);
    assert!(bit(&rel, REL_WHEEL));

    for axis in [ABS_X, ABS_Y] {
        let (size, info) = g.cfg(CFG_ABS_INFO, axis as u8);
        assert_eq!(size, 20);
        let max = u32::from_le_bytes([info[4], info[5], info[6], info[7]]);
        assert_eq!(max, TABLET_MAX);
    }
    assert_eq!(g.cfg(CFG_ABS_INFO, 2).0, 0, "no third axis");
}

/// The guest picks select, subsel, offsets and widths: nothing it picks
/// reads outside the config or writes anything but the two selectors.
#[test]
fn config_access_is_bounded() {
    let g = Guest::new(InputKind::Tablet);
    for select in 0..=u8::MAX {
        for subsel in [0u8, 1, 3, 0x14, 0x7F, 0xFF] {
            let (size, _) = g.cfg(select, subsel);
            assert!(usize::from(size) <= CFG_PAYLOAD);
        }
    }
    for offset in [CONFIG_SIZE - 1, CONFIG_SIZE, u16::MAX - 1, u16::MAX] {
        for len in [1u8, 2, 4, 8, 255] {
            let _ = g.dev.cfg_read(offset, len);
            g.dev.cfg_write(offset, u32::MAX, len);
        }
    }
    assert_eq!(g.dev.cfg_read(CONFIG_SIZE, 4), 0);
    // A wide write at 0 sets both selectors and nothing past them.
    g.dev.cfg_write(0, 0xAABB_0503, 4);
    assert_eq!(g.dev.cfg_read(0, 2), 0x0503);
    assert_eq!(g.dev.cfg_read(2, 1), 8, "the device ids");
}

#[test]
fn a_key_reaches_posted_buffers_in_order() {
    let mut g = Guest::new(InputKind::Keyboard);
    for i in 0..4 {
        g.post(i);
    }
    g.dev.scancode_event(true, 0x1E, false);
    g.dev.scancode_event(false, 0x1E, false);
    assert_eq!(
        g.delivered(),
        [
            key(KEY_A, true),
            Event::syn(),
            key(KEY_A, false),
            Event::syn()
        ]
    );
}

#[test]
fn input_waits_for_a_buffer() {
    let mut g = Guest::new(InputKind::Keyboard);
    g.dev.scancode_event(true, 0x48, true);
    assert_eq!(g.used_idx(), 0);
    g.post(0);
    g.post(1);
    assert_eq!(g.delivered(), [key(103, true), Event::syn()]);
}

#[test]
fn a_guest_that_posts_nothing_cannot_grow_the_backlog() {
    let mut g = Guest::new(InputKind::Keyboard);
    for i in 0..10_000u32 {
        g.dev.scancode_event(i % 2 == 0, 0x1E, false);
    }
    assert!(g.dev.queued().events.len() <= BACKLOG_MAX);
    // What is held is whole reports: every key is followed by its SYN.
    let held: Vec<Event> = g.dev.queued().events.iter().copied().collect();
    assert_eq!(held.len() % 2, 0);
    for pair in held.chunks(2) {
        assert_eq!(pair[0].type_, EV_KEY);
        assert_eq!(pair[1], Event::syn());
    }
    for i in 0..QUEUE_SIZE {
        g.post(i);
    }
    assert_eq!(g.used_idx(), QUEUE_SIZE);
}

#[test]
fn a_buffer_too_small_goes_back_empty_and_the_event_waits() {
    let mut g = Guest::new(InputKind::Keyboard);
    g.post_at(0, data_gpa(0), 4);
    g.dev.scancode_event(true, 0x1E, false);
    assert_eq!(g.used(0), (0, 0));
    g.post(1);
    g.post(2);
    assert_eq!(g.delivered(), [key(KEY_A, true), Event::syn()]);
}

#[test]
fn an_unmapped_buffer_goes_back_empty_and_the_event_waits() {
    let mut g = Guest::new(InputKind::Keyboard);
    g.post_at(0, UNMAPPED_GPA, EVENT_SIZE as u32);
    g.dev.scancode_event(true, 0x1E, false);
    assert_eq!(g.used(0), (0, 0));
    g.post(1);
    assert_eq!(g.delivered(), [key(KEY_A, true)]);
}

/// A guest can publish one descriptor over and over. The stash stops at
/// the ring size and the rest go back at once.
#[test]
fn the_stash_is_bounded_by_the_ring() {
    let mut g = Guest::new(InputKind::Keyboard);
    for _ in 0..QUEUE_SIZE {
        g.post(0);
    }
    assert_eq!(g.used_idx(), 0);
    for _ in 0..10 {
        g.post(0);
    }
    assert_eq!(g.used_idx(), 10);
    assert_eq!(g.dev.queued().buffers.len(), usize::from(QUEUE_SIZE));
}

#[test]
fn a_reset_forgets_held_input_and_buffers() {
    let mut g = Guest::new(InputKind::Tablet);
    g.post(0);
    g.dev.pointer_event(1, 10, 10);
    g.dev.pointer_event(1, 20, 20);
    VirtioDevice::reset(&g.dev);
    assert!(g.dev.queued().events.is_empty());
    assert!(g.dev.queued().buffers.is_empty());
    // The held button is forgotten with the driver, so the next report
    // presses it again.
    let mut g2 = Guest::new(InputKind::Tablet);
    g2.dev.pointer_event(1, 0, 0);
    VirtioDevice::reset(&g2.dev);
    for i in 0..8 {
        g2.post(i);
    }
    g2.dev.pointer_event(1, 5, 5);
    assert!(g2.delivered().contains(&key(BTN_LEFT, true)));
}

#[test]
fn the_tablet_reports_changes_and_wheel_steps() {
    let mut g = Guest::new(InputKind::Tablet);
    for i in 0..32 {
        g.post(i);
    }
    g.dev.pointer_event(0, 100, u16::MAX);
    g.dev.pointer_event(1, 100, 200);
    g.dev.pointer_event(1, 110, 200);
    g.dev.pointer_event(1 | WHEEL_UP, 110, 200);
    g.dev.pointer_event(1, 110, 200);
    g.dev.pointer_event(WHEEL_DOWN, 110, 200);
    let ev = g.delivered();

    let abs = |axis, v| Event::new(EV_ABS, axis, v);
    assert_eq!(
        &ev[..3],
        [abs(ABS_X, 100), abs(ABS_Y, TABLET_MAX), Event::syn()]
    );
    let presses = ev.iter().filter(|e| **e == key(BTN_LEFT, true)).count();
    let releases = ev.iter().filter(|e| **e == key(BTN_LEFT, false)).count();
    assert_eq!((presses, releases), (1, 1));
    let up = Event::new(EV_REL, REL_WHEEL, 1);
    let down = Event::new(EV_REL, REL_WHEEL, u32::MAX);
    assert_eq!(ev.iter().filter(|e| **e == up).count(), 1);
    assert_eq!(ev.iter().filter(|e| **e == down).count(), 1);
}

#[test]
fn each_device_takes_only_its_own_input() {
    let mut k = Guest::new(InputKind::Keyboard);
    let mut t = Guest::new(InputKind::Tablet);
    k.post(0);
    t.post(0);
    k.dev.pointer_event(1, 1, 1);
    t.dev.scancode_event(true, 0x1E, false);
    assert_eq!(k.used_idx() + t.used_idx(), 0);
    assert!(t.dev.key(KEY_A, true).is_err());
    assert!(k.dev.key(BTN_LEFT, true).is_err());
    assert!(k.dev.key(116, true).is_err(), "KEY_POWER");
    assert!(k.dev.key(u16::MAX, true).is_err());
    k.dev.key(KEY_A, true).expect("a key it has");
    assert_eq!(k.delivered(), [key(KEY_A, true)]);
}

#[test]
fn a_paused_device_holds_input_until_resume() {
    let mut g = Guest::new(InputKind::Keyboard);
    g.post(0);
    g.post(1);
    g.dev.pause();
    g.dev.scancode_event(true, 0x1E, false);
    assert_eq!(g.used_idx(), 0);
    g.dev.resume();
    assert_eq!(g.delivered(), [key(KEY_A, true), Event::syn()]);
}

#[test]
fn status_buffers_go_back_unread() {
    let g = Guest::new(InputKind::Keyboard);
    let mut status = VirtQueue::new(QUEUE_SIZE);
    status.set_addr_modern(DESC_GPA, AVAIL_GPA, USED_GPA);
    g.desc(0, data_gpa(0), 8, 0);
    g.physmap
        .lookup(AVAIL_GPA + 2, 2)
        .expect("avail idx")
        .write::<u16>(&3)
        .expect("write");
    let mut queues = vec![VirtQueue::new(QUEUE_SIZE), status];
    g.dev.notify_queue(STATUS_QUEUE, &mut queues, &g.physmap);
    assert_eq!(g.used_idx(), 3);
    assert_eq!(g.used(2), (0, 0));
}

#[test]
fn a_migration_is_refused_with_a_reason() {
    let g = Guest::new(InputKind::Keyboard);
    assert!(g.dev.migration_blocker().is_some());
}

#[test]
fn a_scroll_is_one_wheel_report() {
    let mut t = Guest::new(InputKind::Tablet);
    for i in 0..4 {
        t.post(i);
    }
    t.dev.scroll(-3).expect("a tablet scrolls");
    assert_eq!(
        t.delivered(),
        [Event::new(EV_REL, REL_WHEEL, (-3i32) as u32), Event::syn()]
    );
    assert!(Guest::new(InputKind::Keyboard).dev.scroll(1).is_err());
}
