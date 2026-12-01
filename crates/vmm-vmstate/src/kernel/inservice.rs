// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Interrupts in service in a saved local APIC.
//!
//! With APIC virtualization the processor ends an interrupt by the
//! in-service vector the VMCS names, not by the ISR bits. The kernel's
//! LAPIC import restores the bits and leaves that vector at zero. A
//! vCPU that was paused inside a handler then sends an EOI that clears
//! nothing, and the bit blocks its priority class on that vCPU for
//! good.
//!
//! So on an Intel host the bits are not imported, and the EOI the
//! guest still owes finds nothing in service. Until that EOI only the
//! guest's own interrupt flag and task priority keep a lower interrupt
//! out of the handler, which is how Linux and Windows run one.
//! Userspace cannot ask whether the kernel uses APIC virtualization,
//! so an Intel host without it loses the bits too.

use std::mem::offset_of;

use bhyve_api::{vdi_lapic_page_v1, vdi_lapic_v1};

const ISR_LEN: usize = 8 * 4;
const ISR_AT: usize =
    offset_of!(vdi_lapic_v1, vl_lapic) + offset_of!(vdi_lapic_page_v1, vlp_isr);

/// Clear every in-service bit of one saved LAPIC and return the
/// vectors that were set.
///
/// A blob too short to hold them is left alone. The import checks the
/// length of each blob against the kernel's before it gets here.
pub(super) fn clear(lapic: &mut [u8]) -> Vec<u8> {
    let Some(isr) = lapic.get_mut(ISR_AT..ISR_AT + ISR_LEN) else {
        return Vec::new();
    };
    let mut vectors = Vec::new();
    for (word, bytes) in isr.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let bits = u32::from_le_bytes(*bytes);
        for bit in (0..32).filter(|bit| bits & (1 << bit) != 0) {
            vectors.push((word * 32 + bit) as u8);
        }
        *bytes = [0; 4];
    }
    vectors
}

#[cfg(test)]
pub(super) mod tests {
    use std::mem::size_of;

    use super::*;

    const _: () = assert!(ISR_AT == 28 && size_of::<vdi_lapic_v1>() == 200);

    /// Vectors 31 and 255 at the ends, and 0x91 preempted by the clock
    /// at 0xd1.
    pub(crate) const IN_A_HANDLER: [u32; 8] =
        [1 << 31, 0, 0, 0, 1 << 17, 0, 1 << 17, 1 << 31];

    const PAGE: usize = offset_of!(vdi_lapic_v1, vl_lapic);

    fn put(blob: &mut [u8], at: usize, words: &[u32]) {
        let bytes = blob[PAGE + at..].as_chunks_mut::<4>().0;
        for (word, bytes) in words.iter().zip(bytes) {
            *bytes = word.to_le_bytes();
        }
    }

    fn get(blob: &[u8], at: usize, words: usize) -> Vec<u32> {
        let bytes = blob[PAGE + at..].as_chunks::<4>().0;
        bytes[..words]
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect()
    }

    /// A saved LAPIC with these in-service words. The fields on either
    /// side of them are set, and so is a pending copy of the clock.
    pub(crate) fn lapic(isr: [u32; 8]) -> Vec<u8> {
        let mut blob = vec![0u8; size_of::<vdi_lapic_v1>()];
        put(&mut blob, offset_of!(vdi_lapic_page_v1, vlp_tpr), &[0xf0]);
        put(&mut blob, offset_of!(vdi_lapic_page_v1, vlp_svr), &[0x1df]);
        put(&mut blob, offset_of!(vdi_lapic_page_v1, vlp_isr), &isr);
        put(
            &mut blob,
            offset_of!(vdi_lapic_page_v1, vlp_tmr),
            &[u32::MAX, 0, 0, 0, 0, 2],
        );
        put(
            &mut blob,
            offset_of!(vdi_lapic_page_v1, vlp_irr),
            &[0, 0, 0, 0, 0, 0, 1 << 17],
        );
        blob
    }

    #[test]
    fn in_service_bits_go_and_the_rest_stays() {
        let mut saved = lapic(IN_A_HANDLER);

        assert_eq!(clear(&mut saved), [31_u8, 0x91, 0xd1, 255]);

        let field = |at, words| get(&saved, at, words);
        assert_eq!(field(offset_of!(vdi_lapic_page_v1, vlp_isr), 8), [0; 8]);
        assert_eq!(field(offset_of!(vdi_lapic_page_v1, vlp_svr), 1), [0x1df]);
        assert_eq!(
            field(offset_of!(vdi_lapic_page_v1, vlp_tmr), 8),
            [u32::MAX, 0, 0, 0, 0, 2, 0, 0]
        );
        assert_eq!(saved, lapic([0; 8]));
    }

    #[test]
    fn a_lapic_with_nothing_in_service_is_not_changed() {
        let mut saved = lapic([0; 8]);

        assert!(clear(&mut saved).is_empty());
        assert_eq!(saved, lapic([0; 8]));
    }

    #[test]
    fn a_short_blob_is_left_alone() {
        let mut short = lapic(IN_A_HANDLER);
        short.truncate(ISR_AT + ISR_LEN - 1);
        let before = short.clone();

        assert!(clear(&mut short).is_empty());
        assert_eq!(short, before);
    }
}
