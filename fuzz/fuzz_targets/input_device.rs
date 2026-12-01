// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A guest's config accesses and rings, mixed with host input, must
//! never panic a virtio-input device.

#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use vmm_core::mem::PhysMap;
use vmm_devices::input::{KeyboardSink, PointerSink};
use vmm_devices::Lifecycle;
use vmm_virtio::input::{InputKind, VirtioInput, EVENT_QUEUE, STATUS_QUEUE};
use vmm_virtio::{VirtQueue, VirtioDevice};

const MEM_GPA: u64 = 0x1000;
const MEM_LEN: usize = 0x3000;
const DESC_GPA: u64 = 0x1000;
const AVAIL_GPA: u64 = 0x1100;
const USED_GPA: u64 = 0x1200;
const QUEUE_SIZE: u16 = 16;

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        match self.0.split_first() {
            Some((&b, rest)) => {
                self.0 = rest;
                b
            }
            None => 0,
        }
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&first, rest)) = data.split_first() else {
        return;
    };
    let kind = if first & 1 == 0 {
        InputKind::Keyboard
    } else {
        InputKind::Tablet
    };
    let physmap =
        Arc::new(PhysMap::new_anon(MEM_GPA, MEM_LEN).expect("memory"));
    let dev = VirtioInput::new(
        kind,
        Arc::clone(&physmap),
        slog::Logger::root(slog::Discard, slog::o!()),
    );
    let mut queues: Vec<VirtQueue> = (0..2)
        .map(|_| {
            let mut q = VirtQueue::new(QUEUE_SIZE);
            q.set_addr_modern(DESC_GPA, AVAIL_GPA, USED_GPA);
            q
        })
        .collect();
    dev.queue_addr_set(EVENT_QUEUE, &queues[0]);

    let mut input = Input(rest);
    while !input.0.is_empty() {
        match input.byte() % 10 {
            0 => {
                let (offset, val, len) =
                    (input.u16(), input.u32(), input.byte());
                dev.cfg_write(offset, val, len);
            }
            1 => {
                let (offset, len) = (input.u16(), input.byte());
                dev.cfg_read(offset, len);
            }
            // Descriptors, the avail ring and the buffers, as the
            // guest writes them.
            2 => {
                let at = u64::from(input.u16()) % MEM_LEN as u64;
                let n = usize::from(input.byte()) % 64;
                let bytes: Vec<u8> = (0..n).map(|_| input.byte()).collect();
                if let Some(sub) = physmap.lookup(MEM_GPA + at, bytes.len()) {
                    let _ = sub.write_bytes(&bytes);
                }
            }
            3 => {
                let queue = if input.byte() & 1 == 0 {
                    EVENT_QUEUE
                } else {
                    STATUS_QUEUE
                };
                dev.notify_queue(queue, &mut queues, &physmap);
            }
            4 => {
                let (down, code, ext) =
                    (input.byte(), input.byte(), input.byte());
                dev.scancode_event(down & 1 == 1, code, ext & 1 == 1);
            }
            5 => {
                let (b, x, y) = (input.byte(), input.u16(), input.u16());
                dev.pointer_event(b, x, y);
            }
            6 => {
                let (code, down) = (input.u16(), input.byte());
                let _ = dev.key(code, down & 1 == 1);
            }
            7 => {
                let _ = dev.scroll(input.byte() as i8);
            }
            8 => VirtioDevice::reset(&dev),
            _ => {
                if input.byte() & 1 == 0 {
                    dev.pause();
                } else {
                    dev.resume();
                }
            }
        }
    }
});
