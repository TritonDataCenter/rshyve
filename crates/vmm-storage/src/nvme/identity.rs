// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a controller calls itself in Identify: its serial number,
//! model, firmware revision, NGUID, EUI-64 and SUBNQN.
//!
//! An illumos guest takes a disk's devid from its NGUID, else its
//! EUI-64, else its model and serial; Linux takes a disk's WWID from
//! the NGUID before the EUI-64 too. Every controller of a VM gets an
//! NGUID of its own, and the same one on every host the VM runs on. A
//! volume with a UUID gives its NGUID to whichever controller holds it.
//!
//! The serial, model, firmware revision and SUBNQN take C bhyve's
//! forms (`usr/src/cmd/bhyve/common/pci_nvme.c`). The namespace IDs do
//! not. C bhyve reports an EUI-64 alone, hashing the PCI address
//! together with the VM name into 16 bits, so two controllers of one VM
//! can share one, and so can two VMs. NVMe requires an EUI-64 to be
//! globally unique or 0h, so this reports 0h and an NGUID carrying 80
//! bits of the name's hash and the address whole. A given `eui64=` is
//! reported as C bhyve reports it, with no NGUID.

use md5::{Digest, Md5};
use vmm_devices::pci::Bdf;

use super::bits::SUBNQN_LEN;

/// Bytes in the Identify Controller serial number field.
pub(super) const SERIAL_LEN: usize = 20;

/// Identify Controller model number, as C bhyve reports it.
pub(super) const MODEL: &str = "bhyve-NVMe";

/// Identify Controller firmware revision, as C bhyve reports it.
pub(super) const FIRMWARE: &str = "1.0";

/// `OUI_FREEBSD_NVME_LOW` from C bhyve's `net/ieee_oui.h`: the FreeBSD
/// OUI and the 16-bit block of it set aside for emulated NVMe, as the
/// top 48 bits of an EUI-64 or of an NGUID's last eight bytes. C
/// bhyve's EUI-64s are in it too.
const OUI_FREEBSD_NVME_LOW: u64 = 0x58_9C_FC_20_00_00;

/// The start of C bhyve's SUBNQN, which names the host's OS.
#[cfg(not(target_os = "freebsd"))]
const SUBNQN_PREFIX: &str = "nqn.2013-12.org.illumos:bhyve-";
#[cfg(target_os = "freebsd")]
const SUBNQN_PREFIX: &str = "nqn.2013-12.org.freebsd:bhyve-";

/// What a controller is built to report in Identify. A restore hands
/// it the identity its source reported instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeIdentity {
    pub(super) serial: [u8; SERIAL_LEN],
    pub(super) cntlid: u16,
    /// The Identify Namespace EUI64 field, in the order it is written.
    pub(super) eui64: [u8; 8],
    /// The Identify Namespace NGUID field, in the order it is written.
    pub(super) nguid: [u8; 16],
    /// The Identify Controller SUBNQN field.
    pub(super) subnqn: [u8; SUBNQN_LEN],
}

impl NvmeIdentity {
    /// What the controller at `bdf` in the VM named `name` reports.
    /// rshyve passes the VM's UUID.
    pub fn for_vm(name: &str, bdf: Bdf) -> Self {
        let (bus, slot, func) = (bdf.bus(), bdf.dev(), bdf.func());
        // Space-padded, as NVMe pads an ASCII field. C bhyve's is
        // NUL-padded, from snprintf() into a zeroed field.
        let mut serial = [b' '; SERIAL_LEN];
        let text = format!("NVME-{slot}-{func}");
        serial[..text.len()].copy_from_slice(text.as_bytes());
        // The NGUID of the controller's one namespace: 64 bits of the
        // name's MD5 as the vendor specific extension, then the OUI, the
        // block, 16 more bits of the MD5 and the address whole, as PCI
        // packs it. Two controllers of one VM never share one.
        let hash = Md5::digest(name.as_bytes());
        let tail = (OUI_FREEBSD_NVME_LOW
            | u64::from(u16::from_be_bytes([hash[0], hash[1]])))
            << 16
            | u64::from(
                u16::from(bus) << 8 | u16::from(slot) << 3 | u16::from(func),
            );
        let mut nguid = [0; 16];
        nguid[..8].copy_from_slice(&hash[2..10]);
        nguid[8..].copy_from_slice(&tail.to_be_bytes());
        // snprintf() into the field: cut to leave room for its NUL.
        let mut subnqn = [0; SUBNQN_LEN];
        let text = format!("{SUBNQN_PREFIX}{name}-{bus}-{slot}-{func}");
        let n = text.len().min(SUBNQN_LEN - 1);
        subnqn[..n].copy_from_slice(&text.as_bytes()[..n]);
        Self {
            serial,
            // C bhyve leaves CNTLID 0 in every controller. This keeps
            // one per address instead, 1 to 256: 0 is reserved in
            // NVMe 1.1 and later, and 0xFFF0 and up are reserved.
            cntlid: 1 + u16::from(slot) + 32 * u16::from(func),
            // An EUI-64 that cannot be globally unique is to be 0h.
            eui64: [0; 8],
            nguid,
            subnqn,
        }
    }

    /// C bhyve's `ser=`: cut to the field and space-padded.
    pub fn with_serial(mut self, serial: &str) -> Self {
        let bytes = serial.as_bytes();
        let n = bytes.len().min(SERIAL_LEN);
        self.serial = [b' '; SERIAL_LEN];
        self.serial[..n].copy_from_slice(&bytes[..n]);
        self
    }

    /// Name the namespace after the volume it holds, not the address it
    /// is at, so that another volume there is another disk to the guest.
    ///
    /// The same form as [`Self::for_vm`]'s, with 16 more bits of the
    /// MD5, here of the UUID's bytes, where that has the address.
    pub fn with_volume(mut self, volume: &[u8; 16]) -> Self {
        let hash = Md5::digest(volume);
        let block = OUI_FREEBSD_NVME_LOW.to_be_bytes();
        self.nguid[..8].copy_from_slice(&hash[2..10]);
        self.nguid[8..12].copy_from_slice(&block[2..6]);
        self.nguid[12..14].copy_from_slice(&hash[0..2]);
        self.nguid[14..].copy_from_slice(&hash[10..12]);
        self
    }

    /// C bhyve's `eui64=`, which C bhyve reports with no NGUID, so
    /// neither does this. Zero is no value, as it is there.
    ///
    /// The field holds the value most significant byte first, as NVMe
    /// orders an EUI-64. C bhyve stores it through htobe64() and writes
    /// it with be64enc(), so on x86 its field holds the bytes reversed.
    pub fn with_eui64(mut self, eui64: u64) -> Self {
        if eui64 != 0 {
            self.eui64 = eui64.to_be_bytes();
            self.nguid = [0; 16];
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bdf(dev: u8, func: u8) -> Bdf {
        Bdf::new_unchecked(0, dev, func)
    }

    /// Bytes 2-9 of the name's MD5 as the vendor specific extension,
    /// then FreeBSD's block for bhyve NVMe, bytes 0-1 of the MD5, and
    /// the PCI address as bus, device and function pack it. Expected
    /// values from Python's hashlib.
    #[test]
    fn the_nguid_is_the_name_the_block_and_the_address() {
        let uuid = "3b2f6a1c-8d4e-4f0a-9b1c-2d3e4f5a6b7c";
        let id = NvmeIdentity::for_vm(uuid, bdf(4, 3));
        assert_eq!(
            id.nguid,
            [
                0x0D, 0x36, 0x12, 0x31, 0x28, 0xD4, 0xE6, 0x35, 0x58, 0x9C,
                0xFC, 0x20, 0x32, 0xFC, 0x00, 0x23
            ]
        );
        let id = NvmeIdentity::for_vm(uuid, Bdf::new_unchecked(1, 31, 7));
        assert_eq!(
            id.nguid,
            [
                0x0D, 0x36, 0x12, 0x31, 0x28, 0xD4, 0xE6, 0x35, 0x58, 0x9C,
                0xFC, 0x20, 0x32, 0xFC, 0x01, 0xFF
            ]
        );
        let id = NvmeIdentity::for_vm("SYSbhyve-5", bdf(4, 3));
        assert_eq!(
            id.nguid,
            [
                0x25, 0x07, 0x2C, 0x2E, 0xED, 0xF1, 0x91, 0xC1, 0x58, 0x9C,
                0xFC, 0x20, 0x0D, 0xB4, 0x00, 0x23
            ]
        );
    }

    /// The disk's name follows the volume between VMs and addresses, and
    /// another volume at one address has another. Expected value from
    /// Python's hashlib.
    #[test]
    fn a_volume_names_the_disk_wherever_it_is() {
        const VOLUME: [u8; 16] = [
            0x6f, 0x1c, 0x3a, 0x52, 0x6a, 0x51, 0x4c, 0x5e, 0x9d, 0x3b, 0x0b,
            0x8f, 0x8e, 0x0c, 0x2a, 0x11,
        ];
        let at = |vm, dev| NvmeIdentity::for_vm(vm, bdf(dev, 0));
        let one = at("a", 4).with_volume(&VOLUME);
        assert_eq!(
            one.nguid,
            [
                0xDA, 0x9E, 0x4F, 0x40, 0xF9, 0x4D, 0x26, 0x4E, 0x58, 0x9C,
                0xFC, 0x20, 0x2B, 0xF2, 0x1E, 0x78
            ]
        );
        assert_eq!(at("b", 5).with_volume(&VOLUME).nguid, one.nguid);
        let mut other = VOLUME;
        other[15] ^= 1;
        assert_ne!(at("a", 4).with_volume(&other).nguid, one.nguid);
        // Only the namespace is the volume's. The rest names the
        // controller.
        assert_eq!(one.serial, at("a", 4).serial);
        assert_eq!(one.subnqn, at("a", 4).subnqn);
    }

    /// The made identity has no EUI-64: one that can't be globally
    /// unique is to be 0h.
    #[test]
    fn the_made_identity_has_no_eui64() {
        let id = NvmeIdentity::for_vm("SYSbhyve-5", bdf(4, 3));
        assert_eq!(id.eui64, [0; 8]);
    }

    /// NVMe pads an ASCII field with spaces. C bhyve's serial is an
    /// snprintf into a zeroed field, so it is NUL-padded.
    #[test]
    fn the_serial_is_slot_and_function() {
        let id = NvmeIdentity::for_vm("SYSbhyve-5", bdf(4, 3));
        assert_eq!(&id.serial, b"NVME-4-3            ");
        let id = NvmeIdentity::for_vm("SYSbhyve-5", bdf(31, 7));
        assert_eq!(&id.serial, b"NVME-31-7           ");
    }

    #[test]
    fn a_given_serial_is_space_padded_and_cut_to_the_field() {
        let id = NvmeIdentity::for_vm("vm", bdf(4, 3)).with_serial("disk0");
        assert_eq!(&id.serial, b"disk0               ");
        let long = "0123456789abcdefghijKLMN";
        let id = NvmeIdentity::for_vm("vm", bdf(4, 3)).with_serial(long);
        assert_eq!(&id.serial, b"0123456789abcdefghij");
    }

    /// The guest reads the EUI-64 as it was written, most significant
    /// byte first. C bhyve swaps a given one twice, through htobe64()
    /// and be64enc(), so on x86 its guest reads the bytes reversed.
    ///
    /// A given EUI-64 is C bhyve's answer, which has no NGUID.
    #[test]
    fn a_given_eui64_lands_as_it_was_written() {
        let id = NvmeIdentity::for_vm("vm", bdf(4, 3))
            .with_eui64(0x0102_0304_0506_0708);
        assert_eq!(id.eui64, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(id.nguid, [0; 16]);
    }

    /// C bhyve takes `eui64=0` as no EUI-64 given.
    #[test]
    fn a_zero_eui64_keeps_the_generated_identity() {
        let generated = NvmeIdentity::for_vm("SYSbhyve-5", bdf(4, 3));
        assert_eq!(generated.with_eui64(0), generated);
    }

    /// For every name: the address is in the NGUID whole, so two
    /// controllers of one VM never share one. C bhyve hashed the
    /// address with the name, and `SYSbhyve-196` gave 0:4:5 and 0:10:0
    /// one EUI-64.
    #[test]
    fn every_address_on_the_bus_has_its_own_identity() {
        for name in [
            "SYSbhyve-196",
            "SYSbhyve-5",
            "3b2f6a1c-8d4e-4f0a-9b1c-2d3e4f5a6b7c",
        ] {
            let mut serials = std::collections::BTreeMap::new();
            let mut cntlids = std::collections::BTreeMap::new();
            let mut nguids = std::collections::BTreeMap::new();
            for dev in 0..=31 {
                for func in 0..=7 {
                    let at = bdf(dev, func);
                    let id = NvmeIdentity::for_vm(name, at);
                    // 0 is reserved, and so is 0xFFF0 and up.
                    assert!((1..0xFFF0).contains(&id.cntlid), "{at}");
                    if let Some(other) = serials.insert(id.serial, at) {
                        panic!("{name}: {at} and {other} share a serial");
                    }
                    if let Some(other) = cntlids.insert(id.cntlid, at) {
                        panic!("{name}: {at} and {other} share a CNTLID");
                    }
                    if let Some(other) = nguids.insert(id.nguid, at) {
                        panic!("{name}: {at} and {other} share an NGUID");
                    }
                }
            }
        }
    }
}
