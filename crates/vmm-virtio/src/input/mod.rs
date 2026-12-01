// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! virtio-input (device type 18): a keyboard or an absolute tablet that
//! a remote display server types and points with.
//!
//! The host side is the [`KeyboardSink`] and [`PointerSink`] the
//! [`vmm_devices::InputBroker`] routes to, so the RDP server drives
//! these as it drives the PS/2 keyboard and the xHCI tablet in rshyve.
//!
//! Events wait in a bounded backlog until the driver has posted an
//! event buffer, as virtio-console's receive bytes do. Status buffers
//! (LEDs) are taken and returned empty: the keyboard has no LEDs.

pub mod keymap;
pub mod protocol;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use slog::warn;
use vmm_core::mem::PhysMap;
use vmm_devices::input::{KeyboardSink, PointerSink};
use vmm_devices::{Lifecycle, QuiesceGate};

use crate::access::GuestAccess;
use crate::chain_io::ChainWriter;
use crate::pci::intr::{BackendIntr, IntrSlot};
use crate::queue::{ChainBuf, VirtQueue, VirtioCompletion};
use crate::VirtioDevice;
use protocol::*;

pub use protocol::CONFIG_SIZE;

pub const EVENT_QUEUE: u16 = 0;
pub const STATUS_QUEUE: u16 = 1;
pub const NUM_QUEUES: usize = 2;
/// Must be a power of two: `VirtQueue::new` panics otherwise.
pub const QUEUE_SIZE: u16 = 64;
/// One vector per queue plus one for config change.
pub const MSIX_VECTORS: u16 = 3;

/// Events held while the driver has posted no buffer for them. A guest
/// that never posts one must not grow VMM memory; past this, new input
/// is dropped whole, one report at a time.
pub const BACKLOG_MAX: usize = 512;

/// The longest report one host call makes: both axes, three buttons,
/// a wheel step and the SYN.
const REPORT_MAX: usize = 7;

/// Which device this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Keyboard,
    Tablet,
}

impl InputKind {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Keyboard => b"rshyve virtio keyboard",
            Self::Tablet => b"rshyve virtio tablet",
        }
    }

    /// QEMU's product ids for the same two devices, so udev and
    /// libinput treat them as they treat QEMU's.
    fn product(self) -> u16 {
        match self {
            Self::Keyboard => 0x0001,
            Self::Tablet => 0x0003,
        }
    }
}

/// The tablet's button bits as [`PointerSink`] takes them, and their
/// evdev codes.
const BUTTONS: [(u8, u16); 3] = [
    (1 << 0, BTN_LEFT),
    (1 << 1, BTN_MIDDLE),
    (1 << 2, BTN_RIGHT),
];
const WHEEL_UP: u8 = 1 << 3;
const WHEEL_DOWN: u8 = 1 << 4;

/// The config payload for `select`/`subsel`, and its size.
fn config_payload(
    kind: InputKind,
    select: u8,
    subsel: u8,
) -> ([u8; CFG_PAYLOAD], usize) {
    let mut out = [0u8; CFG_PAYLOAD];
    let size = match select {
        CFG_ID_NAME => {
            let name = kind.name();
            out[..name.len()].copy_from_slice(name);
            name.len()
        }
        CFG_ID_DEVIDS => {
            let ids = dev_ids(BUS_VIRTUAL, 0x0627, kind.product(), 1);
            out[..ids.len()].copy_from_slice(&ids);
            ids.len()
        }
        CFG_EV_BITS => event_bits(kind, u16::from(subsel), &mut out),
        CFG_ABS_INFO if kind == InputKind::Tablet => {
            if matches!(u16::from(subsel), ABS_X | ABS_Y) {
                let info = abs_info(0, TABLET_MAX);
                out[..info.len()].copy_from_slice(&info);
                info.len()
            } else {
                0
            }
        }
        // No serial, no properties, and nothing for an unknown select.
        _ => 0,
    };
    (out, size)
}

/// Fill `out` with the codes of event type `ev` this device reports,
/// and return the bitmap's length: up to its last byte with a bit set.
fn event_bits(kind: InputKind, ev: u16, out: &mut [u8; CFG_PAYLOAD]) -> usize {
    let mut set = |code: u16| {
        let byte = usize::from(code / 8);
        if let Some(b) = out.get_mut(byte) {
            *b |= 1 << (code % 8);
        }
    };
    match (kind, ev) {
        (InputKind::Keyboard, EV_KEY) => keymap::keys().for_each(&mut set),
        // A one-byte empty bitmap: the driver reads a size, not a
        // bit, as "repeats keys".
        (InputKind::Keyboard, EV_REP) => return 1,
        (InputKind::Tablet, EV_KEY) => {
            BUTTONS.iter().for_each(|(_, code)| set(*code));
        }
        (InputKind::Tablet, EV_REL) => set(REL_WHEEL),
        (InputKind::Tablet, EV_ABS) => {
            set(ABS_X);
            set(ABS_Y);
        }
        _ => return 0,
    }
    out.iter().rposition(|b| *b != 0).map_or(0, |last| last + 1)
}

/// What the device holds between the driver's buffers and the host's
/// input.
struct Queued {
    events: VecDeque<Event>,
    /// Event chains the driver posted that no event fills yet.
    buffers: VecDeque<(u16, Vec<ChainBuf>)>,
}

/// The tablet's last report, so a report carries only what changed.
#[derive(Default)]
struct PointerState {
    buttons: u8,
}

/// A virtio-input keyboard or tablet.
pub struct VirtioInput {
    kind: InputKind,
    physmap: Arc<PhysMap>,
    /// `select` and `subsel`, as the driver last wrote them.
    selected: Mutex<(u8, u8)>,
    queued: Mutex<Queued>,
    completion: Mutex<Option<Arc<VirtioCompletion>>>,
    /// Host threads deliver on their own, so a reset takes the event
    /// ring back from them as virtio-console's does.
    access: GuestAccess,
    interrupt: Arc<IntrSlot>,
    /// No registered workers: the gate's job here is `is_paused`.
    gate: QuiesceGate,
    pointer: Mutex<PointerState>,
    overflowed: AtomicBool,
    keysym_logged: AtomicBool,
    log: slog::Logger,
}

impl VirtioInput {
    pub fn new(
        kind: InputKind,
        physmap: Arc<PhysMap>,
        log: slog::Logger,
    ) -> Self {
        Self {
            kind,
            physmap,
            selected: Mutex::new((CFG_UNSET, 0)),
            queued: Mutex::new(Queued {
                events: VecDeque::new(),
                buffers: VecDeque::new(),
            }),
            completion: Mutex::new(None),
            access: GuestAccess::new(NUM_QUEUES),
            interrupt: Arc::new(IntrSlot::new()),
            gate: QuiesceGate::new(0),
            pointer: Mutex::default(),
            overflowed: AtomicBool::new(false),
            keysym_logged: AtomicBool::new(false),
            log,
        }
    }

    pub fn kind(&self) -> InputKind {
        self.kind
    }

    /// Install the transport interrupt path once the transport exists.
    pub fn install_interrupt(&self, intr: Arc<BackendIntr>) {
        self.interrupt.install(intr);
    }

    fn queued(&self) -> std::sync::MutexGuard<'_, Queued> {
        self.queued.lock().expect("virtio-input: queue lock")
    }

    /// Press or release evdev key `code`. Refused for a code this
    /// device does not advertise, which the driver would drop anyway.
    pub fn key(&self, code: u16, down: bool) -> Result<(), &'static str> {
        let advertised = match self.kind {
            InputKind::Keyboard => keymap::keys().any(|k| k == code),
            InputKind::Tablet => false,
        };
        if !advertised {
            return Err("not a key this keyboard has");
        }
        self.report(&[Event::new(EV_KEY, code, u32::from(down))]);
        Ok(())
    }

    /// Turn the wheel `steps` notches, up for a positive count.
    /// Refused for the keyboard, which has no wheel.
    pub fn scroll(&self, steps: i8) -> Result<(), &'static str> {
        if self.kind != InputKind::Tablet {
            return Err("the keyboard has no wheel");
        }
        if steps != 0 {
            let value = i32::from(steps) as u32;
            self.report(&[Event::new(EV_REL, REL_WHEEL, value)]);
        }
        Ok(())
    }

    /// Queue one report and hand it to the driver. A report that would
    /// overrun the backlog is dropped whole, so the driver never sees
    /// half of one.
    fn report(&self, events: &[Event]) {
        debug_assert!(events.len() <= REPORT_MAX);
        {
            let mut q = self.queued();
            if q.events.len() + events.len() + 1 > BACKLOG_MAX {
                if !self.overflowed.swap(true, Ordering::Relaxed) {
                    warn!(self.log, "virtio-input dropped input: the guest \
                        posts no event buffers";
                        "device" => ?self.kind, "held" => q.events.len());
                }
                return;
            }
            self.overflowed.store(false, Ordering::Relaxed);
            q.events.extend(events.iter().copied());
            q.events.push_back(Event::syn());
        }
        self.deliver();
    }

    /// Move held events into posted buffers and publish them.
    fn deliver(&self) {
        // A paused device must not touch guest memory; the events wait
        // for resume.
        if self.gate.is_paused() {
            return;
        }
        let Some(_session) = self.access.enter_current(EVENT_QUEUE) else {
            return;
        };
        let Some(completion) = self
            .completion
            .lock()
            .expect("virtio-input: completion lock")
            .clone()
        else {
            return;
        };
        let mut done: Vec<(u16, u32)> = Vec::new();
        {
            let mut q = self.queued();
            while !q.events.is_empty() {
                let Some((head, bufs)) = q.buffers.pop_front() else {
                    break;
                };
                let mut writer = ChainWriter::new(&bufs, &self.physmap);
                // A buffer too small for an event goes back empty, and
                // the event waits for the next one.
                if writer.capacity() < EVENT_SIZE {
                    done.push((head, 0));
                    continue;
                }
                let Some(event) = q.events.front().copied() else {
                    break;
                };
                if std::io::Write::write_all(&mut writer, &event.to_le())
                    .is_ok()
                {
                    q.events.pop_front();
                    done.push((head, EVENT_SIZE as u32));
                } else {
                    done.push((head, 0));
                }
            }
        }
        if completion.publish_batch(&done) {
            completion.signal();
        }
    }

    fn ensure_completion(
        &self,
        session: &crate::access::Session<'_>,
        queue: &VirtQueue,
    ) -> Arc<VirtioCompletion> {
        let mut slot = self
            .completion
            .lock()
            .expect("virtio-input: completion lock");
        if let Some(c) = slot.as_ref() {
            return Arc::clone(c);
        }
        let intr = Arc::clone(&self.interrupt);
        let completion = VirtioCompletion::new(
            queue,
            Arc::clone(&self.physmap),
            session.intr(),
            move |session| intr.raise(session, EVENT_QUEUE),
        );
        *slot = Some(Arc::clone(&completion));
        completion
    }

    /// Take the driver's event buffers and hold them for input.
    fn stash_events(&self, queue: &mut VirtQueue, physmap: &PhysMap) {
        let Some(session) = self.access.enter_current(EVENT_QUEUE) else {
            return;
        };
        let completion = self.ensure_completion(&session, queue);
        // The stash is bounded by the ring: a guest that posts the same
        // descriptor again and again gets the extra ones back empty.
        let max = usize::from(queue.size());
        let mut refused: Vec<(u16, u32)> = Vec::new();
        {
            let mut q = self.queued();
            queue.drain_avail(physmap, max, |queue, head| {
                if q.buffers.len() >= max {
                    refused.push((head, 0));
                    return;
                }
                match queue.collect_chain(physmap, head) {
                    Some(chain) => q.buffers.push_back((head, chain)),
                    None => refused.push((head, 0)),
                }
            });
        }
        if completion.publish_batch(&refused) {
            completion.signal();
        }
        // Dropped first: `deliver` takes its own permission, and a
        // second read lock behind a waiting writer deadlocks.
        drop(session);
        self.deliver();
    }

    /// Return the driver's status buffers unread.
    fn drain_status(&self, queue: &mut VirtQueue, physmap: &PhysMap) -> bool {
        let old_used_idx = queue.read_used_idx(physmap);
        let max = usize::from(queue.size());
        let popped = queue.drain_avail(physmap, max, |queue, head| {
            queue.push_used(physmap, head, 0);
        });
        popped > 0 && queue.should_notify_guest(physmap, old_used_idx)
    }

    /// End the session that owns the event ring, wait out deliveries in
    /// it, and drop what named that ring.
    fn retire_event_ring(&self) {
        self.access.close_queue(EVENT_QUEUE);
        self.access.drain();
        *self
            .completion
            .lock()
            .expect("virtio-input: completion lock") = None;
        self.queued().buffers.clear();
        self.access
            .reopen(self.interrupt.next_session(self.access.intr_session()));
    }
}

impl KeyboardSink for VirtioInput {
    /// VNC's keysyms are not mapped: firehyve serves RDP only.
    fn key_event(&self, _down: bool, _keysym: u32) {
        if !self.keysym_logged.swap(true, Ordering::Relaxed) {
            warn!(
                self.log,
                "virtio-input keyboard takes scan codes, not \
                keysyms; a VNC key was dropped"
            );
        }
    }

    fn scancode_event(&self, down: bool, code: u8, extended: bool) {
        if self.kind != InputKind::Keyboard {
            return;
        }
        if let Some(key) = keymap::scancode_to_key(code, extended) {
            self.report(&[Event::new(EV_KEY, key, u32::from(down))]);
        }
    }
}

impl PointerSink for VirtioInput {
    fn pointer_event(&self, buttons: u8, x: u16, y: u16) {
        if self.kind != InputKind::Tablet {
            return;
        }
        let mut events = Vec::with_capacity(REPORT_MAX);
        events.push(Event::new(EV_ABS, ABS_X, u32::from(x).min(TABLET_MAX)));
        events.push(Event::new(EV_ABS, ABS_Y, u32::from(y).min(TABLET_MAX)));
        {
            let mut st = self.pointer.lock().expect("virtio-input: pointer");
            let pressed = buttons & !st.buttons;
            let changed = buttons ^ st.buttons;
            for (bit, code) in BUTTONS {
                if changed & bit != 0 {
                    let down = buttons & bit != 0;
                    events.push(Event::new(EV_KEY, code, u32::from(down)));
                }
            }
            // The wheel bits are steps, not a state: each press is one.
            if pressed & WHEEL_UP != 0 {
                events.push(Event::new(EV_REL, REL_WHEEL, 1));
            }
            if pressed & WHEEL_DOWN != 0 {
                events.push(Event::new(EV_REL, REL_WHEEL, (-1i32) as u32));
            }
            st.buttons = buttons;
        }
        self.report(&events);
    }
}

/// The transport owns the device, so the [`vmm_devices::InputBroker`]
/// holds the transport and reaches the device through it.
impl KeyboardSink for crate::pci::VirtioPciDevice<VirtioInput> {
    fn key_event(&self, down: bool, keysym: u32) {
        self.device().key_event(down, keysym);
    }

    fn scancode_event(&self, down: bool, code: u8, extended: bool) {
        self.device().scancode_event(down, code, extended);
    }
}

impl PointerSink for crate::pci::VirtioPciDevice<VirtioInput> {
    fn pointer_event(&self, buttons: u8, x: u16, y: u16) {
        self.device().pointer_event(buttons, x, y);
    }
}

impl VirtioDevice for VirtioInput {
    fn device_features(&self) -> u64 {
        // Ring features only. The transport adds VERSION_1, which the
        // Linux driver requires, and strips EVENT_IDX on the legacy path.
        crate::bits::VIRTIO_F_RING_EVENT_IDX
            | crate::bits::VIRTIO_F_RING_INDIRECT_DESC
    }

    fn set_features(&self, _features: u64) {}

    fn cfg_read(&self, offset: u16, len: u8) -> u32 {
        let (select, subsel) =
            *self.selected.lock().expect("virtio-input: select lock");
        let (payload, size) = config_payload(self.kind, select, subsel);
        let mut cfg = [0u8; CONFIG_SIZE as usize];
        cfg[0] = select;
        cfg[1] = subsel;
        // At most the 128-byte payload, so it fits the byte.
        cfg[2] = size as u8;
        cfg[CFG_HEADER..].copy_from_slice(&payload);
        crate::cfg_read_bytes(&cfg, offset, len)
    }

    /// Only `select` (offset 0) and `subsel` (offset 1) are writable.
    fn cfg_write(&self, offset: u16, val: u32, len: u8) {
        let mut selected =
            self.selected.lock().expect("virtio-input: select lock");
        for i in 0..u16::from(len.min(4)) {
            let byte = (val >> (8 * i)) as u8;
            match offset.checked_add(i) {
                Some(0) => selected.0 = byte,
                Some(1) => selected.1 = byte,
                _ => {}
            }
        }
    }

    fn process_queue(
        &self,
        _queue_idx: u16,
        _queue: &mut VirtQueue,
        _head: u16,
        _physmap: &PhysMap,
    ) -> u32 {
        0 // not called: notify_queue is overridden
    }

    fn notify_queue(
        &self,
        queue_idx: u16,
        queues: &mut [VirtQueue],
        physmap: &PhysMap,
    ) -> bool {
        let Some(queue) = queues.get_mut(usize::from(queue_idx)) else {
            return false;
        };
        match queue_idx {
            EVENT_QUEUE => {
                self.stash_events(queue, physmap);
                // The completion handler raises for these.
                false
            }
            STATUS_QUEUE => self.drain_status(queue, physmap),
            _ => false,
        }
    }

    fn queue_addr_set(&self, queue_idx: u16, _queue: &VirtQueue) {
        if queue_idx == EVENT_QUEUE {
            self.retire_event_ring();
        }
    }

    /// Input held for a driver that is gone is stale: a key it was
    /// told is down would stick.
    fn reset(&self) {
        self.retire_event_ring();
        self.queued().events.clear();
        self.pointer.lock().expect("virtio-input: pointer").buttons = 0;
        *self.selected.lock().expect("virtio-input: select lock") =
            (CFG_UNSET, 0);
    }
}

impl Lifecycle for VirtioInput {
    fn type_name(&self) -> &'static str {
        "virtio-input"
    }

    fn pause(&self) {
        self.gate.pause();
    }

    fn is_quiesced(&self) -> bool {
        self.gate.is_quiesced()
    }

    fn resume(&self) {
        self.gate.resume();
        self.deliver();
    }

    /// The posted event buffers are held here, outside the rings a
    /// migration carries.
    fn migration_blocker(&self) -> Option<String> {
        Some(
            "virtio-input holds the guest's event buffers, which no \
             migration payload carries yet"
                .to_string(),
        )
    }
}

#[cfg(test)]
mod tests;
