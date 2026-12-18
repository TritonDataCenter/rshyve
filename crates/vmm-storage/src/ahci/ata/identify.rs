// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The 512-byte ATA IDENTIFY DEVICE page for a single non-queued disk.
use super::super::port::{ata_bytes, finish_identify, put_word};
use super::command::LBA28;

pub(super) fn identify(
    serial: &[u8; 20],
    sectors: u64,
    mode: u8,
    cache: bool,
) -> [u8; 512] {
    let mut id = [0; 512];
    ata_bytes(&mut id[20..40], serial);
    ata_bytes(&mut id[46..54], b"001");
    ata_bytes(&mut id[54..94], b"BHYVE SATA DISK");
    let lba = sectors.min(LBA28 - 1);
    let selected = |base| {
        if mode & 0xf8 == base {
            1u16 << (8 + (mode & 7))
        } else {
            0
        }
    };
    // LBA48 and both FLUSH commands. No NCQ, FUA, TRIM or SMART.
    let commands = 0x3400;
    for (word, value) in [
        (0, 0x40),
        (1, (sectors / (16 * 63)).min(16383) as u16),
        (3, 16),
        (6, 63),
        (49, 0x0b00),
        (50, 0x4000),
        (53, 6),
        (60, lba as u16),
        (61, (lba >> 16) as u16),
        (63, 7 | selected(0x20)),
        (64, 3),
        (65, 120),
        (66, 120),
        (67, 120),
        (68, 120),
        (76, 0x0e),
        (77, 6),
        (80, 0x03f0),
        (81, 0x28),
        (82, 0x28),
        (83, 0x4000 | commands),
        (84, 0x4000),
        (85, 8 | (u16::from(cache) << 5)),
        (86, 0x8000 | commands),
        (87, 0x4000),
        (88, 0x7f | selected(0x40)),
        (106, 0x4000),
        (209, 0x4000),
        (222, 0x1020),
    ] {
        put_word(&mut id, word, value);
    }
    id[200..208].copy_from_slice(&sectors.to_le_bytes());
    finish_identify(id)
}

#[test]
fn capacity_identity_and_features_match_the_command_set() {
    let id = identify(b"BHYVE-0000-0000-0000", LBA28 + 7, 0x46, true);
    let word = |i: usize| u16::from_le_bytes([id[i * 2], id[i * 2 + 1]]);
    assert_eq!(word(60), 0xffff);
    assert_eq!(word(61), 0xfff);
    assert_eq!(word(100), 7);
    assert_eq!(word(101), 0x1000);
    assert_eq!(word(76) & 0x100, 0);
    assert_eq!(word(83), 0x7400);
    assert_eq!(word(88), 0x407f);
    assert_eq!(word(169), 0);
    assert_eq!(&id[20..26], b"HBVY-E");
    assert_eq!(id.iter().copied().fold(0u8, u8::wrapping_add), 0);
}
