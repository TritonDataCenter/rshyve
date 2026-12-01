// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A guest's control and cursor requests, in any order and of any
//! shape, must never panic the virtio-gpu device or what a display
//! server reads from it.

#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use vmm_core::mem::PhysMap;
use vmm_devices::display::{DisplaySource, Rect};
use vmm_virtio::gpu::VirtioGpu;
use vmm_virtio::queue::ChainBuf;

const MEM_GPA: u64 = 0x10_0000;
const MEM_LEN: usize = 0x40_0000;
const REQ_GPA: u64 = MEM_GPA;
const RESP_GPA: u64 = MEM_GPA + 0x1000;
/// Where pixel backing may point; the requests name it themselves.
const BACKING_GPA: u64 = MEM_GPA + 0x2000;
const REQ_MAX: usize = 2048;

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes([self.byte()?, self.byte()?]))
    }
    fn take(&mut self, n: usize) -> &[u8] {
        let n = n.min(self.0.len());
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }
}

fuzz_target!(|data: &[u8]| {
    let physmap =
        Arc::new(PhysMap::new_anon(MEM_GPA, MEM_LEN).expect("memory"));
    let gpu = VirtioGpu::with_budget(
        640,
        480,
        8 << 20,
        Arc::clone(&physmap),
        slog::Logger::root(slog::Discard, slog::o!()),
    )
    .expect("device");
    let display = gpu.display_handle();
    let mut input = Input(data);
    while let Some(op) = input.byte() {
        match op % 4 {
            0 | 1 => {
                let len = usize::from(input.u16().unwrap_or(0)) % REQ_MAX;
                let req = input.take(len).to_vec();
                let resp = u32::from(input.byte().unwrap_or(24));
                if !req.is_empty() {
                    physmap
                        .lookup(REQ_GPA, req.len())
                        .expect("request")
                        .write_bytes(&req)
                        .expect("write");
                }
                let bufs = [
                    ChainBuf::Readable {
                        addr: REQ_GPA,
                        len: req.len() as u32,
                    },
                    ChainBuf::Writable {
                        addr: RESP_GPA,
                        len: resp,
                    },
                ];
                if op % 4 == 0 {
                    gpu.handle_ctrl(&bufs, &physmap);
                } else {
                    gpu.handle_cursor(&bufs, &physmap);
                }
            }
            2 => {
                let at = u64::from(input.u16().unwrap_or(0)) * 16;
                let bytes = input.take(256).to_vec();
                if let Some(sub) = physmap.lookup(BACKING_GPA + at, bytes.len())
                {
                    let _ = sub.write_bytes(&bytes);
                }
            }
            _ => {
                let (width, height) = display.size();
                let _ = display.take_damage();
                let _ = display.cursor();
                let mut buf = vec![0u8; width as usize * height as usize * 4];
                display
                    .read_rect(
                        Rect {
                            x: 0,
                            y: 0,
                            width,
                            height,
                        },
                        &mut buf,
                    )
                    .expect("the whole display reads");
                let side = u32::from(input.u16().unwrap_or(0));
                let _ = display.request_size(side, side);
            }
        }
    }
});
