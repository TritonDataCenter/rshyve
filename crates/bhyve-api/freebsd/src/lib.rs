// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The FreeBSD 15 vmm(4) interface: the structs and ioctls of
//! `<machine/vmm.h>`, `<machine/vmm_dev.h>` and `<dev/vmm/vmm_dev.h>`.
//!
//! FreeBSD bhyve and illumos bhyve share an ancestor but not an ABI.
//! The ioctl numbers, `struct vm_exit` and the run protocol all differ,
//! so this crate is separate from `bhyve_api_sys`. The register and
//! capability numbering is shared up to `VM_REG_GUEST_ENTRY_INST_LENGTH`.
//!
//! The layouts were checked against the 15.1-RELEASE headers with
//! `offsetof`; the `const` assertions below hold those values.

#![allow(non_camel_case_types)]

#[cfg(target_os = "freebsd")]
mod fd;

#[cfg(target_os = "freebsd")]
pub use fd::{VmmCtlFd, VmmFd};

use std::mem::size_of;

/// `SPECNAMELEN - VM_MAX_PREFIXLEN - VM_MAX_SUFFIXLEN - 1`.
pub const VM_MAX_NAMELEN: usize = 255 - 10 - 15 - 1;
/// `VM_MAX_SUFFIXLEN + 1`: the bytes in a segment name.
pub const VM_MAX_SEG_NAMELEN: usize = 16;
/// `VM_MAXMEMDOM + 3`: system memory segments plus the boot ROM,
/// framebuffer and PCI ROM.
pub const VM_MAX_MEMSEGS: i32 = 11;

pub const VM_MEMMAP_F_WIRED: i32 = 0x01;

/// `CPU_SETSIZE` is 1024 on amd64, so a `cpuset_t` is 128 bytes.
pub const CPUSET_BYTES: usize = 128;

#[repr(C)]
pub struct vmmctl_vm_create {
    pub name: [u8; VM_MAX_NAMELEN + 1],
    pub reserved: [i32; 16],
}

#[repr(C)]
pub struct vmmctl_vm_destroy {
    pub name: [u8; VM_MAX_NAMELEN + 1],
    pub reserved: [i32; 16],
}

#[repr(C)]
pub struct vm_memseg {
    pub segid: i32,
    pub len: usize,
    pub name: [u8; VM_MAX_SEG_NAMELEN],
    pub ds_mask: *mut libc::c_void,
    pub ds_mask_size: usize,
    pub ds_policy: i32,
}

#[repr(C)]
pub struct vm_memmap {
    pub gpa: u64,
    pub segid: i32,
    pub segoff: i64,
    pub len: usize,
    pub prot: i32,
    pub flags: i32,
}

#[repr(C)]
pub struct vm_munmap {
    pub gpa: u64,
    pub len: usize,
}

#[repr(C)]
pub struct vm_register {
    pub cpuid: i32,
    pub regnum: i32,
    pub regval: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct seg_desc {
    pub base: u64,
    pub limit: u32,
    pub access: u32,
}

#[repr(C)]
pub struct vm_seg_desc {
    pub cpuid: i32,
    pub regnum: i32,
    pub desc: seg_desc,
}

#[repr(C)]
pub struct vm_run {
    pub cpuid: i32,
    pub cpuset: *mut u8,
    pub cpusetsize: usize,
    pub vm_exit: *mut vm_exit,
}

#[repr(C)]
pub struct vm_exception {
    pub cpuid: i32,
    pub vector: i32,
    pub error_code: u32,
    pub error_code_valid: i32,
    pub restart_instruction: i32,
}

/// The message comes first here; illumos puts the address first.
#[repr(C)]
pub struct vm_lapic_msi {
    pub msg: u64,
    pub addr: u64,
}

#[repr(C)]
pub struct vm_lapic_irq {
    pub cpuid: i32,
    pub vector: i32,
}

#[repr(C)]
pub struct vm_ioapic_irq {
    pub irq: i32,
}

#[repr(C)]
pub struct vm_isa_irq {
    pub atpic_irq: i32,
    pub ioapic_irq: i32,
}

#[repr(C)]
pub struct vm_isa_irq_trigger {
    pub atpic_irq: i32,
    pub trigger: i32,
}

#[repr(C)]
pub struct vm_capability {
    pub cpuid: i32,
    pub captype: i32,
    pub capval: i32,
    pub allcpus: i32,
}

// enum vm_cap_type
pub const VM_CAP_HALT_EXIT: i32 = 0;
pub const VM_CAP_UNRESTRICTED_GUEST: i32 = 3;

#[repr(C)]
pub struct vm_suspend {
    pub how: i32,
}

#[repr(C)]
pub struct vm_activate_cpu {
    pub vcpuid: i32,
}

#[repr(C)]
pub struct vm_rtc_time {
    pub secs: i64,
}

#[repr(C)]
pub struct vm_rtc_data {
    pub offset: i32,
    pub value: u8,
}

#[repr(C)]
pub struct vm_cpu_topology {
    pub sockets: u16,
    pub cores: u16,
    pub threads: u16,
    pub maxcpus: u16,
}

/// `VM_ALLOC_MEMSEG_FILE`, from the vmm patch in `freebsd/`: system
/// memory segment `segid` as a copy-on-write view of a regular file.
#[repr(C)]
pub struct vm_memseg_file {
    pub segid: i32,
    pub len: usize,
    pub fd: i32,
    pub offset: i64,
}

/// `struct vm_snapshot_buffer`. The kernel copies to and from `buf`
/// and counts down `buf_rem`.
#[repr(C)]
pub struct vm_snapshot_buffer {
    pub buf_start: *mut u8,
    pub buf_size: usize,
    pub buf: *mut u8,
    pub buf_rem: usize,
}

/// `struct vm_snapshot_meta`, for `VM_SNAPSHOT_REQ`.
#[repr(C)]
pub struct vm_snapshot_meta {
    pub dev_data: *mut libc::c_void,
    pub dev_name: *const libc::c_char,
    pub dev_req: i32,
    pub buffer: vm_snapshot_buffer,
    pub op: i32,
}

// enum vm_snapshot_op
pub const VM_SNAPSHOT_SAVE: i32 = 0;
pub const VM_SNAPSHOT_RESTORE: i32 = 1;

// enum snapshot_req
pub const STRUCT_VIOAPIC: i32 = 1;
pub const STRUCT_VM: i32 = 2;
pub const STRUCT_VLAPIC: i32 = 3;
pub const STRUCT_VHPET: i32 = 5;
pub const STRUCT_VMCX: i32 = 6;
pub const STRUCT_VATPIC: i32 = 7;
pub const STRUCT_VATPIT: i32 = 8;
pub const STRUCT_VPMTMR: i32 = 9;
pub const STRUCT_VRTC: i32 = 10;

/// The kernel structures and the order bhyve(8) saves and restores
/// them in (`usr.sbin/bhyve/snapshot.c`).
pub const SNAPSHOT_KERN_STRUCTS: [(&str, i32); 9] = [
    ("vhpet", STRUCT_VHPET),
    ("vm", STRUCT_VM),
    ("vioapic", STRUCT_VIOAPIC),
    ("vlapic", STRUCT_VLAPIC),
    ("vmcx", STRUCT_VMCX),
    ("vatpit", STRUCT_VATPIT),
    ("vatpic", STRUCT_VATPIC),
    ("vpmtmr", STRUCT_VPMTMR),
    ("vrtc", STRUCT_VRTC),
];

// enum vm_suspend_how
pub const VM_SUSPEND_NONE: i32 = 0;
pub const VM_SUSPEND_RESET: i32 = 1;
pub const VM_SUSPEND_POWEROFF: i32 = 2;
pub const VM_SUSPEND_HALT: i32 = 3;
pub const VM_SUSPEND_TRIPLEFAULT: i32 = 4;
pub const VM_SUSPEND_DESTROY: i32 = 5;

// enum vm_exitcode
pub const VM_EXITCODE_INOUT: i32 = 0;
pub const VM_EXITCODE_VMX: i32 = 1;
pub const VM_EXITCODE_BOGUS: i32 = 2;
pub const VM_EXITCODE_RDMSR: i32 = 3;
pub const VM_EXITCODE_WRMSR: i32 = 4;
pub const VM_EXITCODE_HLT: i32 = 5;
pub const VM_EXITCODE_MTRAP: i32 = 6;
pub const VM_EXITCODE_PAUSE: i32 = 7;
pub const VM_EXITCODE_PAGING: i32 = 8;
pub const VM_EXITCODE_INST_EMUL: i32 = 9;
pub const VM_EXITCODE_SPINUP_AP: i32 = 10;
pub const VM_EXITCODE_RENDEZVOUS: i32 = 12;
pub const VM_EXITCODE_IOAPIC_EOI: i32 = 13;
pub const VM_EXITCODE_SUSPENDED: i32 = 14;
pub const VM_EXITCODE_INOUT_STR: i32 = 15;
pub const VM_EXITCODE_TASK_SWITCH: i32 = 16;
pub const VM_EXITCODE_MONITOR: i32 = 17;
pub const VM_EXITCODE_MWAIT: i32 = 18;
pub const VM_EXITCODE_SVM: i32 = 19;
pub const VM_EXITCODE_REQIDLE: i32 = 20;
pub const VM_EXITCODE_DEBUG: i32 = 21;
pub const VM_EXITCODE_VMINSN: i32 = 22;
pub const VM_EXITCODE_BPT: i32 = 23;
pub const VM_EXITCODE_IPI: i32 = 24;
pub const VM_EXITCODE_DB: i32 = 25;

// enum vie_op_type, from <machine/vmm_instruction_emul.h>
pub const VIE_OP_TYPE_MOV: u8 = 1;
pub const VIE_OP_TYPE_MOVSX: u8 = 2;
pub const VIE_OP_TYPE_MOVZX: u8 = 3;

/// `struct vm_inout`. The first 16 bits are `bytes:3, in:1, string:1,
/// rep:1`, low bit first.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_inout {
    pub flags: u16,
    pub port: u16,
    pub eax: u32,
}

impl vm_inout {
    pub fn bytes(&self) -> u8 {
        (self.flags & 0x7) as u8
    }
    pub fn is_in(&self) -> bool {
        self.flags & (1 << 3) != 0
    }
    pub fn is_string(&self) -> bool {
        self.flags & (1 << 4) != 0
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_guest_paging {
    pub cr3: u64,
    pub cpl: i32,
    pub cpu_mode: i32,
    pub paging_mode: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vie_op {
    pub op_byte: u8,
    pub op_type: u8,
    pub op_flags: u16,
}

/// `struct vie`, the kernel's decode of the instruction behind an
/// INST_EMUL exit. The bitfields are stored as the bytes clang lays
/// them out in; the accessors pick them apart.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct vie {
    pub inst: [u8; 15],
    pub num_valid: u8,
    pub num_processed: u8,
    /// `addrsize:4, opsize:4`
    sizes: u8,
    /// `rex_w, rex_r, rex_x, rex_b, rex_present, repz, repnz,
    /// opsize_override`
    prefixes: u8,
    /// `addrsize_override:1, segment_override:1, mod:2, reg:4`
    modrm_hi: u8,
    /// `rm:4, ss:2, vex_present:1, vex_l:1`
    modrm_lo: u8,
    /// `index:4, base:4`
    sib: u8,
    pub disp_bytes: u8,
    pub imm_bytes: u8,
    pub scale: u8,
    vex: u8,
    _sparebytes: [u8; 2],
    pub base_register: i32,
    pub index_register: i32,
    pub segment_register: i32,
    pub displacement: i64,
    pub immediate: i64,
    pub decoded: u8,
    _sparebyte: u8,
    pub op: vie_op,
}

impl vie {
    pub fn opsize(&self) -> u8 {
        self.sizes >> 4
    }
    pub fn rex_present(&self) -> bool {
        self.prefixes & (1 << 4) != 0
    }
    /// ModRM.reg, with REX.R already folded in by the decoder.
    pub fn reg(&self) -> u8 {
        self.modrm_hi >> 4
    }

    /// A vie with the given fields set, for tests of a decoder.
    #[doc(hidden)]
    pub fn for_test(
        op_type: u8,
        op_byte: u8,
        opsize: u8,
        reg: u8,
        rex_present: bool,
        immediate: i64,
    ) -> Self {
        Self {
            inst: [0; 15],
            num_valid: 0,
            num_processed: 0,
            sizes: (opsize & 0xf) << 4,
            prefixes: u8::from(rex_present) << 4,
            modrm_hi: (reg & 0xf) << 4,
            modrm_lo: 0,
            sib: 0,
            disp_bytes: 0,
            imm_bytes: 0,
            scale: 0,
            vex: 0,
            _sparebytes: [0; 2],
            base_register: 0,
            index_register: 0,
            segment_register: 0,
            displacement: 0,
            immediate,
            decoded: 1,
            _sparebyte: 0,
            op: vie_op {
                op_byte,
                op_type,
                op_flags: 0,
            },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit_inst_emul {
    pub gpa: u64,
    pub gla: u64,
    pub cs_base: u64,
    pub cs_d: i32,
    pub paging: vm_guest_paging,
    pub vie: vie,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit_paging {
    pub gpa: u64,
    pub fault_type: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit_vmx {
    pub status: i32,
    pub exit_reason: u32,
    pub exit_qualification: u64,
    pub inst_type: i32,
    pub inst_error: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit_svm {
    pub exitcode: u64,
    pub exitinfo1: u64,
    pub exitinfo2: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit_msr {
    pub code: u32,
    pub wval: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit_spinup_ap {
    pub vcpu: i32,
    pub rip: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit_suspended {
    pub how: i32,
}

/// The members of the exit payload this tree reads. `raw` fixes the
/// size; the largest kernel member is `inst_emul`.
#[repr(C)]
#[derive(Clone, Copy)]
pub union vm_exit_payload {
    pub inout: vm_inout,
    pub paging: vm_exit_paging,
    pub inst_emul: vm_exit_inst_emul,
    pub vmx: vm_exit_vmx,
    pub svm: vm_exit_svm,
    pub msr: vm_exit_msr,
    pub spinup_ap: vm_exit_spinup_ap,
    pub suspended: vm_exit_suspended,
    raw: [u64; 15],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct vm_exit {
    pub exitcode: i32,
    pub inst_length: i32,
    pub rip: u64,
    pub u: vm_exit_payload,
}

impl Default for vm_exit {
    fn default() -> Self {
        Self {
            exitcode: VM_EXITCODE_BOGUS,
            inst_length: 0,
            rip: 0,
            u: vm_exit_payload { raw: [0; 15] },
        }
    }
}

const fn ioc(dir: u64, group: u8, num: u8, len: usize) -> u64 {
    dir | (((len as u64) & 0x1fff) << 16) | ((group as u64) << 8) | num as u64
}
const IOC_IN: u64 = 0x8000_0000;
const IOC_INOUT: u64 = 0xc000_0000;
const fn iow<T>(group: u8, num: u8) -> u64 {
    ioc(IOC_IN, group, num, size_of::<T>())
}
const fn iowr<T>(group: u8, num: u8) -> u64 {
    ioc(IOC_INOUT, group, num, size_of::<T>())
}

pub const VMMCTL_VM_CREATE: u64 = iowr::<vmmctl_vm_create>(b'V', 0);
pub const VMMCTL_VM_DESTROY: u64 = iowr::<vmmctl_vm_destroy>(b'V', 1);

pub const VM_RUN: u64 = iow::<vm_run>(b'v', 1);
pub const VM_SET_CAPABILITY: u64 = iow::<vm_capability>(b'v', 2);
pub const VM_SUSPEND: u64 = iow::<vm_suspend>(b'v', 4);
pub const VM_ALLOC_MEMSEG: u64 = iow::<vm_memseg>(b'v', 14);
pub const VM_MMAP_MEMSEG: u64 = iow::<vm_memmap>(b'v', 16);
pub const VM_MUNMAP_MEMSEG: u64 = iow::<vm_munmap>(b'v', 19);
pub const VM_SET_REGISTER: u64 = iow::<vm_register>(b'v', 20);
pub const VM_GET_REGISTER: u64 = iowr::<vm_register>(b'v', 21);
pub const VM_SET_SEGMENT_DESCRIPTOR: u64 = iow::<vm_seg_desc>(b'v', 22);
pub const VM_GET_SEGMENT_DESCRIPTOR: u64 = iowr::<vm_seg_desc>(b'v', 23);
pub const VM_INJECT_EXCEPTION: u64 = iow::<vm_exception>(b'v', 30);
pub const VM_LAPIC_IRQ: u64 = iow::<vm_lapic_irq>(b'v', 31);
pub const VM_IOAPIC_ASSERT_IRQ: u64 = iow::<vm_ioapic_irq>(b'v', 33);
pub const VM_IOAPIC_DEASSERT_IRQ: u64 = iow::<vm_ioapic_irq>(b'v', 34);
pub const VM_IOAPIC_PULSE_IRQ: u64 = iow::<vm_ioapic_irq>(b'v', 35);
pub const VM_LAPIC_MSI: u64 = iow::<vm_lapic_msi>(b'v', 36);
pub const VM_SET_TOPOLOGY: u64 = iow::<vm_cpu_topology>(b'v', 63);
pub const VM_ISA_ASSERT_IRQ: u64 = iow::<vm_isa_irq>(b'v', 80);
pub const VM_ISA_DEASSERT_IRQ: u64 = iow::<vm_isa_irq>(b'v', 81);
pub const VM_ISA_PULSE_IRQ: u64 = iow::<vm_isa_irq>(b'v', 82);
pub const VM_ISA_SET_IRQ_TRIGGER: u64 = iow::<vm_isa_irq_trigger>(b'v', 83);
pub const VM_ACTIVATE_CPU: u64 = iow::<vm_activate_cpu>(b'v', 90);
pub const VM_SUSPEND_CPU: u64 = iow::<vm_activate_cpu>(b'v', 92);
pub const VM_RESUME_CPU: u64 = iow::<vm_activate_cpu>(b'v', 93);
pub const VM_RTC_WRITE: u64 = iow::<vm_rtc_data>(b'v', 101);
pub const VM_RTC_SETTIME: u64 = iow::<vm_rtc_time>(b'v', 102);
/// Present only in a vmm built with `BHYVE_SNAPSHOT`.
pub const VM_SNAPSHOT_REQ: u64 = iowr::<vm_snapshot_meta>(b'v', 113);
pub const VM_RESTORE_TIME: u64 = iowr::<i32>(b'v', 115);
/// Present only in a vmm carrying the patch in `freebsd/`.
pub const VM_ALLOC_MEMSEG_FILE: u64 = iow::<vm_memseg_file>(b'v', 120);

const _: () = {
    assert!(size_of::<vmmctl_vm_create>() == 296);
    assert!(size_of::<vm_memseg>() == 56);
    assert!(size_of::<vm_memmap>() == 40);
    assert!(size_of::<vm_seg_desc>() == 24);
    assert!(size_of::<vm_run>() == 32);
    assert!(size_of::<vm_exception>() == 20);
    assert!(size_of::<vm_lapic_msi>() == 16);
    assert!(size_of::<vm_capability>() == 16);
    assert!(size_of::<vm_rtc_data>() == 8);
    assert!(size_of::<vm_exit>() == 136);
    assert!(size_of::<vm_memseg_file>() == 32);
    assert!(size_of::<vm_snapshot_meta>() == 64);
    assert!(size_of::<vie>() == 64);
    assert!(std::mem::offset_of!(vie, disp_bytes) == 22);
    assert!(std::mem::offset_of!(vie, base_register) == 28);
    assert!(std::mem::offset_of!(vie, decoded) == 56);
    assert!(std::mem::offset_of!(vie, op) == 58);
    assert!(std::mem::offset_of!(vm_exit_inst_emul, paging) == 32);
    assert!(std::mem::offset_of!(vm_exit_inst_emul, vie) == 56);
    assert!(std::mem::offset_of!(vm_exit_msr, wval) == 8);
    assert!(std::mem::offset_of!(vm_exit_spinup_ap, rip) == 8);
    // The values the 15.1 headers produce.
    assert!(VMMCTL_VM_CREATE == 0xc128_5600);
    assert!(VM_RUN == 0x8020_7601);
    assert!(VM_ALLOC_MEMSEG == 0x8038_760e);
    assert!(VM_GET_SEGMENT_DESCRIPTOR == 0xc018_7617);
    assert!(VM_RTC_SETTIME == 0x8008_7666);
    assert!(VM_SNAPSHOT_REQ == 0xc040_7671);
    assert!(VM_RESTORE_TIME == 0xc004_7673);
    assert!(VM_ALLOC_MEMSEG_FILE == 0x8020_7678);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vie_bitfields_match_the_clang_layout() {
        // Bytes 17-21 as the 15.1 headers lay out addrsize=0xA,
        // opsize=5, rex_w, rex_present, opsize_override,
        // addrsize_override, segment_override, mod=3, reg=0xB, rm=6.
        let mut v = vie::for_test(0, 0, 0, 0, false, 0);
        v.sizes = 0x5a;
        v.prefixes = 0x91;
        v.modrm_hi = 0xbf;
        v.modrm_lo = 0x06;
        assert_eq!(v.opsize(), 5);
        assert!(v.rex_present());
        assert_eq!(v.reg(), 0xb);
    }

    #[test]
    fn inout_bitfields_match_the_clang_layout() {
        // bytes=4, in, string, rep; port 0x3f8.
        let io = vm_inout {
            flags: 0x3c,
            port: 0x3f8,
            eax: 0,
        };
        assert_eq!(io.bytes(), 4);
        assert!(io.is_in());
        assert!(io.is_string());
    }
}
