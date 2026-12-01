// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Scan Code Set 1, as RDP sends keys, to evdev key codes.

/// Set 1 make codes below this, and not in [`UNMAPPED`], are their own
/// evdev codes: Linux numbered KEY_ESC (1) to KEY_F12 (88) after them.
const IDENTITY_END: u8 = 0x59;

/// Set 1 codes in the identity range with no key on a PC keyboard.
const UNMAPPED: [u8; 2] = [0x54, 0x55];

/// The E0-prefixed codes a PC keyboard sends, and their evdev codes.
const EXTENDED: [(u8, u16); 23] = [
    (0x1C, 96),  // KEY_KPENTER
    (0x1D, 97),  // KEY_RIGHTCTRL
    (0x20, 113), // KEY_MUTE
    (0x2E, 114), // KEY_VOLUMEDOWN
    (0x30, 115), // KEY_VOLUMEUP
    (0x35, 98),  // KEY_KPSLASH
    (0x37, 99),  // KEY_SYSRQ
    (0x38, 100), // KEY_RIGHTALT
    (0x47, 102), // KEY_HOME
    (0x48, 103), // KEY_UP
    (0x49, 104), // KEY_PAGEUP
    (0x4B, 105), // KEY_LEFT
    (0x4D, 106), // KEY_RIGHT
    (0x4F, 107), // KEY_END
    (0x50, 108), // KEY_DOWN
    (0x51, 109), // KEY_PAGEDOWN
    (0x52, 110), // KEY_INSERT
    (0x53, 111), // KEY_DELETE
    (0x5B, 125), // KEY_LEFTMETA
    (0x5C, 126), // KEY_RIGHTMETA
    (0x5D, 127), // KEY_COMPOSE
    (0x10, 165), // KEY_PREVIOUSSONG
    (0x19, 163), // KEY_NEXTSONG
];

/// The evdev code for a Set 1 make code, `None` for a code no key here
/// sends. Power, sleep and wake are left out on purpose: a remote
/// viewer must not be able to suspend the guest by accident.
pub fn scancode_to_key(code: u8, extended: bool) -> Option<u16> {
    if extended {
        return EXTENDED
            .iter()
            .find(|(sc, _)| *sc == code)
            .map(|(_, key)| *key);
    }
    (code > 0 && code < IDENTITY_END && !UNMAPPED.contains(&code))
        .then_some(u16::from(code))
}

/// Every evdev code [`scancode_to_key`] can return.
pub fn keys() -> impl Iterator<Item = u16> {
    (1..IDENTITY_END)
        .filter(|c| !UNMAPPED.contains(c))
        .map(u16::from)
        .chain(EXTENDED.iter().map(|(_, key)| *key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_main_block_maps_to_its_own_code() {
        assert_eq!(scancode_to_key(0x01, false), Some(1)); // KEY_ESC
        assert_eq!(scancode_to_key(0x1C, false), Some(28)); // KEY_ENTER
        assert_eq!(scancode_to_key(0x58, false), Some(88)); // KEY_F12
        assert_eq!(scancode_to_key(0x00, false), None);
        assert_eq!(scancode_to_key(0x54, false), None);
        assert_eq!(scancode_to_key(0x59, false), None);
        assert_eq!(scancode_to_key(0xFF, false), None);
    }

    #[test]
    fn an_extended_code_is_not_its_plain_twin() {
        assert_eq!(scancode_to_key(0x1D, false), Some(29)); // KEY_LEFTCTRL
        assert_eq!(scancode_to_key(0x1D, true), Some(97)); // KEY_RIGHTCTRL
        assert_eq!(scancode_to_key(0x48, true), Some(103)); // KEY_UP
        assert_eq!(scancode_to_key(0x48, false), Some(72)); // KEY_KP8
        assert_eq!(scancode_to_key(0x5E, true), None, "power stays out");
    }

    #[test]
    fn every_mapped_code_is_advertised_and_below_key_cnt() {
        let keys: Vec<u16> = keys().collect();
        for extended in [false, true] {
            for code in 0..=u8::MAX {
                if let Some(key) = scancode_to_key(code, extended) {
                    assert!(keys.contains(&key), "{code:#x}/{extended}");
                    assert!(key < super::super::protocol::KEY_CNT);
                }
            }
        }
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), keys.len(), "two scan codes share a key");
    }
}
