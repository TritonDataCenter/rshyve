// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! MMIO through FreeBSD's INST_EMUL exit.
//!
//! The kernel decodes the faulting instruction and leaves executing it
//! to userspace. This splits a decoded move into the bus access and,
//! for a load, the register write that finishes it. The semantics
//! follow `emulate_mov` and `emulate_movx` in FreeBSD's
//! `vmm_instruction_emul.c`; anything else is refused.

use std::io::{Error, ErrorKind, Result};

use bhyve_api::vm_reg_name::{self, *};
use bhyve_api_freebsd::{
    vie, VIE_OP_TYPE_MOV, VIE_OP_TYPE_MOVSX, VIE_OP_TYPE_MOVZX,
};

/// ModRM register numbers, REX.R included, to register names.
const GPR_MAP: [vm_reg_name; 16] = [
    VM_REG_GUEST_RAX,
    VM_REG_GUEST_RCX,
    VM_REG_GUEST_RDX,
    VM_REG_GUEST_RBX,
    VM_REG_GUEST_RSP,
    VM_REG_GUEST_RBP,
    VM_REG_GUEST_RSI,
    VM_REG_GUEST_RDI,
    VM_REG_GUEST_R8,
    VM_REG_GUEST_R9,
    VM_REG_GUEST_R10,
    VM_REG_GUEST_R11,
    VM_REG_GUEST_R12,
    VM_REG_GUEST_R13,
    VM_REG_GUEST_R14,
    VM_REG_GUEST_R15,
];

/// Where the value of an MMIO load goes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum ReadTarget {
    /// A general register written at `size` bytes, after the loaded
    /// value is sign extended from its own width or not.
    Gpr {
        reg: vm_reg_name,
        size: u8,
        sign_extend: bool,
    },
    /// An 8-bit register: the low byte of `reg`, or bits 8-15 for
    /// %ah, %ch, %dh and %bh.
    Byte { reg: vm_reg_name, high: bool },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Read { bytes: u8, target: ReadTarget },
    Write { bytes: u8, value: u64 },
}

fn mask(size: u8) -> u64 {
    match size {
        8 => u64::MAX,
        n => (1u64 << (u32::from(n) * 8)) - 1,
    }
}

fn gpr(vie: &vie) -> vm_reg_name {
    GPR_MAP[usize::from(vie.reg() & 0xf)]
}

/// Without a REX prefix, ModRM.reg 4 to 7 name the legacy high bytes.
fn byte_reg(vie: &vie) -> (vm_reg_name, bool) {
    let reg = vie.reg();
    if !vie.rex_present() && reg & 0x4 != 0 {
        (GPR_MAP[usize::from(reg & 0x3)], true)
    } else {
        (GPR_MAP[usize::from(reg & 0xf)], false)
    }
}

/// The bus access a decoded instruction makes, or `None` for one this
/// does not emulate. `read_reg` reads a guest register for a store.
pub(super) fn decode(
    vie: &vie,
    read_reg: impl Fn(vm_reg_name) -> Result<u64>,
) -> Option<Result<Access>> {
    let size = vie.opsize();
    if !matches!(size, 1 | 2 | 4 | 8) {
        return None;
    }
    let load = |bytes, target| Some(Ok(Access::Read { bytes, target }));
    let store = |bytes, value: Result<u64>| {
        Some(value.map(|v| Access::Write {
            bytes,
            value: v & mask(bytes),
        }))
    };
    match (vie.op.op_type, vie.op.op_byte) {
        (VIE_OP_TYPE_MOV, 0x88) => {
            let (reg, high) = byte_reg(vie);
            store(1, read_reg(reg).map(|v| if high { v >> 8 } else { v }))
        }
        (VIE_OP_TYPE_MOV, 0x89) => store(size, read_reg(gpr(vie))),
        (VIE_OP_TYPE_MOV, 0x8a) => {
            let (reg, high) = byte_reg(vie);
            load(1, ReadTarget::Byte { reg, high })
        }
        (VIE_OP_TYPE_MOV, 0x8b) => load(
            size,
            ReadTarget::Gpr {
                reg: gpr(vie),
                size,
                sign_extend: false,
            },
        ),
        (VIE_OP_TYPE_MOV, 0xa1) => load(
            size,
            ReadTarget::Gpr {
                reg: VM_REG_GUEST_RAX,
                size,
                sign_extend: false,
            },
        ),
        (VIE_OP_TYPE_MOV, 0xa3) => store(size, read_reg(VM_REG_GUEST_RAX)),
        (VIE_OP_TYPE_MOV, 0xc6) => store(1, Ok(vie.immediate as u64)),
        (VIE_OP_TYPE_MOV, 0xc7) => store(size, Ok(vie.immediate as u64)),
        (VIE_OP_TYPE_MOVZX, 0xb6) | (VIE_OP_TYPE_MOVZX, 0xb7) => {
            let bytes = if vie.op.op_byte == 0xb6 { 1 } else { 2 };
            load(
                bytes,
                ReadTarget::Gpr {
                    reg: gpr(vie),
                    size,
                    sign_extend: false,
                },
            )
        }
        (VIE_OP_TYPE_MOVSX, 0xbe) => load(
            1,
            ReadTarget::Gpr {
                reg: gpr(vie),
                size,
                sign_extend: true,
            },
        ),
        _ => None,
    }
}

/// The access a kernel-decoded instruction makes. The kernel has
/// already advanced %rip past it, so one this does not emulate is an
/// error and not an exit the caller could retry.
pub(super) fn access(
    vie: &vie,
    read_reg: impl Fn(vm_reg_name) -> Result<u64>,
) -> Result<Access> {
    decode(vie, read_reg).unwrap_or_else(|| {
        Err(Error::new(
            ErrorKind::Unsupported,
            format!(
                "MMIO instruction not emulated: opcode {:#04x}, type {}",
                vie.op.op_byte, vie.op.op_type,
            ),
        ))
    })
}

/// The register write that finishes a load of `bytes` bytes of `data`.
/// `orig` is the register's value before the instruction.
pub(super) fn complete(
    target: ReadTarget,
    bytes: u8,
    data: u64,
    orig: u64,
) -> (vm_reg_name, u64) {
    let data = data & mask(bytes);
    match target {
        ReadTarget::Byte { reg, high } => {
            let shift = if high { 8 } else { 0 };
            let m = 0xffu64 << shift;
            (reg, (orig & !m) | ((data << shift) & m))
        }
        ReadTarget::Gpr {
            reg,
            size,
            sign_extend,
        } => {
            let val = if sign_extend {
                let shift = 64 - u32::from(bytes) * 8;
                (((data << shift) as i64) >> shift) as u64
            } else {
                data
            };
            // A 32-bit write clears the upper half; narrower ones
            // keep the bits they do not cover.
            let val = match size {
                1 | 2 => (val & mask(size)) | (orig & !mask(size)),
                4 => val & mask(4),
                _ => val,
            };
            (reg, val)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regs(r: vm_reg_name) -> Result<u64> {
        Ok(match r {
            VM_REG_GUEST_RAX => 0x1111_2222_3344_5566,
            VM_REG_GUEST_RDX => 0xaaaa_bbbb_cccc_dd77,
            _ => 0,
        })
    }

    #[test]
    fn mov_store_masks_to_the_operand_size() {
        // movl %eax, (mem) -> 89 /r with reg=0
        let v = vie::for_test(VIE_OP_TYPE_MOV, 0x89, 4, 0, false, 0);
        let a = decode(&v, regs).unwrap().unwrap();
        assert_eq!(
            a,
            Access::Write {
                bytes: 4,
                value: 0x3344_5566
            }
        );
    }

    #[test]
    fn a_high_byte_register_stores_bits_8_to_15() {
        // movb %dh, (mem): 88 /r, reg=6 without REX is %dh.
        let v = vie::for_test(VIE_OP_TYPE_MOV, 0x88, 4, 6, false, 0);
        let a = decode(&v, regs).unwrap().unwrap();
        assert_eq!(
            a,
            Access::Write {
                bytes: 1,
                value: 0xdd
            }
        );
    }

    #[test]
    fn a_32_bit_load_clears_the_upper_half() {
        let v = vie::for_test(VIE_OP_TYPE_MOV, 0x8b, 4, 0, false, 0);
        let Some(Ok(Access::Read { bytes, target })) = decode(&v, regs) else {
            panic!("expected a load");
        };
        let (reg, val) = complete(target, bytes, 0xdead_beef, u64::MAX);
        assert_eq!(reg, VM_REG_GUEST_RAX);
        assert_eq!(val, 0xdead_beef);
    }

    #[test]
    fn a_16_bit_load_keeps_the_upper_bits() {
        let v = vie::for_test(VIE_OP_TYPE_MOV, 0x8b, 2, 2, false, 0);
        let Some(Ok(Access::Read { bytes, target })) = decode(&v, regs) else {
            panic!("expected a load");
        };
        let (reg, val) = complete(target, bytes, 0x1234, 0xffff_ffff_ffff_0000);
        assert_eq!(reg, VM_REG_GUEST_RDX);
        assert_eq!(val, 0xffff_ffff_ffff_1234);
    }

    #[test]
    fn movzx_and_movsx_extend_from_the_loaded_width() {
        let zx = vie::for_test(VIE_OP_TYPE_MOVZX, 0xb6, 4, 0, false, 0);
        let Some(Ok(Access::Read { bytes, target })) = decode(&zx, regs) else {
            panic!("expected a load");
        };
        assert_eq!(complete(target, bytes, 0x80, u64::MAX).1, 0x80);

        let sx = vie::for_test(VIE_OP_TYPE_MOVSX, 0xbe, 8, 0, true, 0);
        let Some(Ok(Access::Read { bytes, target })) = decode(&sx, regs) else {
            panic!("expected a load");
        };
        assert_eq!(complete(target, bytes, 0x80, 0).1, u64::MAX - 0x7f);
    }

    #[test]
    fn a_high_byte_load_lands_in_bits_8_to_15() {
        let v = vie::for_test(VIE_OP_TYPE_MOV, 0x8a, 4, 4, false, 0);
        let Some(Ok(Access::Read { bytes, target })) = decode(&v, regs) else {
            panic!("expected a load");
        };
        let (reg, val) = complete(target, bytes, 0x5a, 0x1111_2222_3344_5566);
        assert_eq!(reg, VM_REG_GUEST_RAX);
        assert_eq!(val, 0x1111_2222_3344_5a66);
    }

    #[test]
    fn an_immediate_store_is_masked() {
        let v = vie::for_test(VIE_OP_TYPE_MOV, 0xc7, 2, 0, false, -1);
        assert_eq!(
            decode(&v, regs).unwrap().unwrap(),
            Access::Write {
                bytes: 2,
                value: 0xffff
            }
        );
    }

    #[test]
    fn other_instructions_are_refused() {
        // AND (op_type 4) against MMIO.
        let v = vie::for_test(4, 0x23, 4, 0, false, 0);
        assert!(decode(&v, regs).is_none());
    }

    #[test]
    fn a_decoded_instruction_this_refuses_is_an_error() {
        let v = vie::for_test(4, 0x23, 4, 0, false, 0);
        let e = access(&v, regs).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Unsupported);

        let mov = vie::for_test(VIE_OP_TYPE_MOV, 0x89, 4, 0, false, 0);
        assert!(access(&mov, regs).is_ok());
    }
}
