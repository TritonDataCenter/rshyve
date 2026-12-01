// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The per-vCPU half of the FreeBSD handle.
//!
//! FreeBSD keeps no INIT/SIPI run state for userspace to read or set.
//! An activated vCPU is held with `VM_SUSPEND_CPU` until it is given
//! `VRS_RUN`, either by the boot path or by a SPINUP_AP exit on another
//! vCPU. A held vCPU's thread still calls `VM_RUN`, because an INIT IPI
//! is a kernel rendezvous that every active vCPU has to take part in;
//! each such entry returns a DEBUG exit and parks the thread briefly.
//! [`VmmHdl::pause`] holds the running vCPUs the same way.
//!
//! A SPINUP_AP exit only records the start address in the target's
//! slot. The target's own thread resets and releases it at its next
//! entry: the register ioctls wait for their vCPU to be idle, and a
//! vCPU thread that waited on another could wait on one that is in an
//! INIT rendezvous waiting for it.

use std::io::{Error, ErrorKind, Result};
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use bhyve_api::vm_reg_name::{self, *};
use bhyve_api::{seg_desc, VRS_INIT, VRS_RUN};
use bhyve_api_freebsd as sys;

use super::mmio::{self, Access, ReadTarget};
use super::{unsupported, VmmHdl};
use crate::exits::{
    InoutReq, InoutRes, IoPort, MmioReadReq, MmioReq, MmioRes, MmioWriteReq,
    Suspend, SuspendDetail, VmEntry, VmExit, VmExitKind,
};
use crate::vcpu::EnterError;

/// How long a held vCPU waits between entries. Its thread has to come
/// back to `VM_RUN` to serve an INIT rendezvous; bhyve(8) sleeps 1 ms.
const HELD_POLL: Duration = Duration::from_millis(1);

#[derive(Default)]
pub(super) struct VcpuSlot {
    state: Mutex<SlotState>,
    released: Condvar,
}

#[derive(Default)]
struct SlotState {
    /// Activated in the kernel, so a thread enters it.
    activated: bool,
    /// A thread is in the run loop for this vCPU.
    entered: bool,
    /// The pause epoch at which the thread last found the vCPU held.
    /// From then until a resume it only re-enters to be told so again.
    parked: u64,
    /// Given `VRS_RUN`. It runs unless the VM is paused.
    running: bool,
    /// Suspended in the kernel. `VM_RESUME_CPU` fails on a vCPU that
    /// is not, so every suspend and resume goes through this.
    held: bool,
    /// The real-mode address a SIPI gave this vCPU to start at.
    spinup: Option<u64>,
    /// The load the last exit started, finished by the next entry.
    pending: Option<(u8, ReadTarget)>,
}

impl VcpuSlot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl VmmHdl {
    fn slot(&self, cpuid: i32) -> Result<&VcpuSlot> {
        usize::try_from(cpuid)
            .ok()
            .and_then(|i| self.vcpus.get(i))
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidInput, format!("no vCPU {cpuid}"))
            })
    }

    fn cpu_op(&self, cmd: u64, cpuid: i32) -> Result<()> {
        let mut cpu = sys::vm_activate_cpu { vcpuid: cpuid };
        // SAFETY: VM_ACTIVATE_CPU, VM_SUSPEND_CPU and VM_RESUME_CPU
        // all read a vm_activate_cpu.
        unsafe { self.ioctl(cmd, &mut cpu) }
    }

    fn hold(&self, s: &mut SlotState, cpuid: i32) -> Result<()> {
        if !s.held {
            self.cpu_op(sys::VM_SUSPEND_CPU, cpuid)?;
            s.held = true;
        }
        Ok(())
    }

    fn release(&self, s: &mut SlotState, cpuid: i32) -> Result<()> {
        if s.held {
            self.cpu_op(sys::VM_RESUME_CPU, cpuid)?;
            s.held = false;
        }
        Ok(())
    }

    /// Hold or release every vCPU that has been given `VRS_RUN`; an AP
    /// waiting for a SIPI stays held. Each slot is locked across its
    /// ioctl, so a SIPI cannot change the vCPU between the look and
    /// the call. Every vCPU is tried, and the first error returned.
    pub(super) fn hold_running(&self, hold: bool) -> Result<()> {
        let mut first = Ok(());
        for (id, slot) in self.vcpus.iter().enumerate() {
            let mut s = slot.lock();
            if !s.running {
                continue;
            }
            let done = i32::try_from(id)
                .map_err(|_| {
                    Error::new(ErrorKind::InvalidInput, "vCPU id exceeds i32")
                })
                .and_then(|id| {
                    if hold {
                        self.hold(&mut s, id)
                    } else {
                        self.release(&mut s, id)
                    }
                });
            if first.is_ok() {
                first = done;
            }
        }
        first
    }

    /// The thread running `cpuid` has ended, so a pause does not wait
    /// for it.
    pub(crate) fn vcpu_leave(&self, cpuid: i32) {
        if let Ok(slot) = self.slot(cpuid) {
            slot.lock().entered = false;
        }
    }

    pub(super) fn wake_all(&self) {
        for slot in self.vcpus.iter() {
            slot.released.notify_all();
        }
    }

    /// Activate `cpuid`, held until it is given `VRS_RUN`.
    pub(crate) fn vcpu_activate(&self, cpuid: i32) -> Result<()> {
        let slot = self.slot(cpuid)?;
        self.set_unrestricted_guest(cpuid)?;
        self.cpu_op(sys::VM_ACTIVATE_CPU, cpuid)?;
        let mut s = slot.lock();
        self.hold(&mut s, cpuid)?;
        s.activated = true;
        s.running = false;
        Ok(())
    }

    /// The first vCPU whose thread has not yet stopped for the pause
    /// that began at `epoch`. A thread stops once it has finished the
    /// exit it was handling and has come back to find its vCPU held; a
    /// SIPI it sent on the way has to be taken by its target too.
    pub(super) fn first_unparked(&self, epoch: u64) -> Option<usize> {
        self.vcpus.iter().position(|slot| {
            let s = slot.lock();
            s.entered && (s.parked != epoch || s.spinup.is_some())
        })
    }

    /// Let `cpuid` run with paging off, as the PVH entry and a real
    /// mode AP start do. illumos always allows it; FreeBSD only on
    /// request. AMD has no such restriction and no capability for it.
    fn set_unrestricted_guest(&self, cpuid: i32) -> Result<()> {
        let mut cap = sys::vm_capability {
            cpuid,
            captype: sys::VM_CAP_UNRESTRICTED_GUEST,
            capval: 1,
            allcpus: 0,
        };
        // SAFETY: vm_capability is the struct VM_SET_CAPABILITY reads.
        match unsafe { self.ioctl(sys::VM_SET_CAPABILITY, &mut cap) } {
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            other => other,
        }
    }

    /// The register numbers agree with illumos up to here; past it
    /// illumos has XCR0 where FreeBSD has the segment bases.
    fn check_reg(reg: vm_reg_name) -> Result<i32> {
        if (reg as i32) <= VM_REG_GUEST_ENTRY_INST_LENGTH as i32 {
            return Ok(reg as i32);
        }
        Err(unsupported(&format!("register {reg:?}")))
    }

    pub(crate) fn vcpu_set_reg(
        &self,
        cpuid: i32,
        reg: vm_reg_name,
        val: u64,
    ) -> Result<()> {
        let mut vr = sys::vm_register {
            cpuid,
            regnum: Self::check_reg(reg)?,
            regval: val,
        };
        // SAFETY: vm_register is the struct VM_SET_REGISTER reads.
        unsafe { self.ioctl(sys::VM_SET_REGISTER, &mut vr) }
    }

    pub(crate) fn vcpu_get_reg(
        &self,
        cpuid: i32,
        reg: vm_reg_name,
    ) -> Result<u64> {
        let mut vr = sys::vm_register {
            cpuid,
            regnum: Self::check_reg(reg)?,
            regval: 0,
        };
        // SAFETY: vm_register is the struct VM_GET_REGISTER fills.
        unsafe { self.ioctl(sys::VM_GET_REGISTER, &mut vr) }?;
        Ok(vr.regval)
    }

    pub(crate) fn vcpu_inject_exception(
        &self,
        cpuid: i32,
        vector: i32,
        error_code: Option<u32>,
        restart: bool,
    ) -> Result<()> {
        let mut exc = sys::vm_exception {
            cpuid,
            vector,
            error_code: error_code.unwrap_or(0),
            error_code_valid: i32::from(error_code.is_some()),
            restart_instruction: i32::from(restart),
        };
        // SAFETY: vm_exception is the struct VM_INJECT_EXCEPTION reads.
        unsafe { self.ioctl(sys::VM_INJECT_EXCEPTION, &mut exc) }
    }

    /// `VRS_RUN` once released, `VRS_INIT` while held. There is no SIPI
    /// vector to report.
    pub(crate) fn vcpu_run_state(&self, cpuid: i32) -> Result<(u32, u8)> {
        let running = self.slot(cpuid)?.lock().running;
        Ok((if running { VRS_RUN } else { VRS_INIT }, 0))
    }

    /// Release `cpuid` with `VRS_RUN`, or hold it with anything else.
    pub(crate) fn vcpu_set_run_state(
        &self,
        cpuid: i32,
        state: u32,
        _sipi_vector: u8,
    ) -> Result<()> {
        let slot = self.slot(cpuid)?;
        let run = state & VRS_RUN != 0;
        let mut s = slot.lock();
        if run == s.running {
            return Ok(());
        }
        // A paused VM keeps the vCPU suspended; resume() lets it run.
        if run && self.paused.load(Ordering::Acquire) {
            s.running = true;
            return Ok(());
        }
        if run {
            self.release(&mut s, cpuid)?;
        } else {
            self.hold(&mut s, cpuid)?;
        }
        s.running = run;
        drop(s);
        slot.released.notify_all();
        Ok(())
    }

    /// Put `cpuid` in its power-on register state, as libvmmapi's
    /// `vcpu_reset` does. The run state is left alone.
    pub(crate) fn vcpu_reset(&self, cpuid: i32) -> Result<()> {
        let set = |reg, val| self.vcpu_set_reg(cpuid, reg, val);
        let desc = |reg, base, limit, access| {
            self.vcpu_set_segment_desc(
                cpuid,
                reg,
                &seg_desc {
                    base,
                    limit,
                    access,
                },
            )
        };
        set(VM_REG_GUEST_RFLAGS, 0x2)?;
        set(VM_REG_GUEST_RIP, 0xfff0)?;
        // CR0.NE only; ET|NW|CD per the SDM breaks some guests.
        set(VM_REG_GUEST_CR0, 1 << 5)?;
        set(VM_REG_GUEST_CR2, 0)?;
        set(VM_REG_GUEST_CR3, 0)?;
        set(VM_REG_GUEST_CR4, 0)?;
        desc(VM_REG_GUEST_CS, 0xffff_0000, 0xffff, 0x93)?;
        set(VM_REG_GUEST_CS, 0xf000)?;
        for seg in [
            VM_REG_GUEST_SS,
            VM_REG_GUEST_DS,
            VM_REG_GUEST_ES,
            VM_REG_GUEST_FS,
            VM_REG_GUEST_GS,
        ] {
            desc(seg, 0, 0xffff, 0x93)?;
            set(seg, 0)?;
        }
        set(VM_REG_GUEST_EFER, 0)?;
        for reg in [
            VM_REG_GUEST_RAX,
            VM_REG_GUEST_RBX,
            VM_REG_GUEST_RCX,
            VM_REG_GUEST_RSI,
            VM_REG_GUEST_RDI,
            VM_REG_GUEST_RBP,
            VM_REG_GUEST_RSP,
            VM_REG_GUEST_R8,
            VM_REG_GUEST_R9,
            VM_REG_GUEST_R10,
            VM_REG_GUEST_R11,
            VM_REG_GUEST_R12,
            VM_REG_GUEST_R13,
            VM_REG_GUEST_R14,
            VM_REG_GUEST_R15,
        ] {
            set(reg, 0)?;
        }
        set(VM_REG_GUEST_RDX, 0xf00)?;
        desc(VM_REG_GUEST_GDTR, 0, 0xffff, 0)?;
        desc(VM_REG_GUEST_IDTR, 0, 0xffff, 0)?;
        desc(VM_REG_GUEST_TR, 0, 0, 0x8b)?;
        set(VM_REG_GUEST_TR, 0)?;
        desc(VM_REG_GUEST_LDTR, 0, 0xffff, 0x82)?;
        set(VM_REG_GUEST_LDTR, 0)?;
        set(VM_REG_GUEST_DR6, 0xffff_0ff0)?;
        set(VM_REG_GUEST_DR7, 0x400)?;
        set(VM_REG_GUEST_INTR_SHADOW, 0)
    }

    pub(crate) fn vcpu_set_segment_desc(
        &self,
        cpuid: i32,
        reg: vm_reg_name,
        desc: &seg_desc,
    ) -> Result<()> {
        let mut vsd = sys::vm_seg_desc {
            cpuid,
            regnum: Self::check_reg(reg)?,
            desc: sys::seg_desc {
                base: desc.base,
                limit: desc.limit,
                access: desc.access,
            },
        };
        // SAFETY: vm_seg_desc is the struct VM_SET_SEGMENT_DESCRIPTOR
        // reads.
        unsafe { self.ioctl(sys::VM_SET_SEGMENT_DESCRIPTOR, &mut vsd) }
    }

    pub(crate) fn vcpu_get_segment_desc(
        &self,
        cpuid: i32,
        reg: vm_reg_name,
    ) -> Result<seg_desc> {
        let mut vsd = sys::vm_seg_desc {
            cpuid,
            regnum: Self::check_reg(reg)?,
            desc: sys::seg_desc::default(),
        };
        // SAFETY: vm_seg_desc is the struct VM_GET_SEGMENT_DESCRIPTOR
        // fills.
        unsafe { self.ioctl(sys::VM_GET_SEGMENT_DESCRIPTOR, &mut vsd) }?;
        Ok(seg_desc {
            base: vsd.desc.base,
            limit: vsd.desc.limit,
            access: vsd.desc.access,
        })
    }

    pub(crate) fn vcpu_get_fpu(
        &self,
        _cpuid: i32,
        _buf: &mut [u8],
    ) -> Result<()> {
        Err(unsupported("guest FPU state"))
    }

    pub(crate) fn vcpu_set_fpu(&self, _cpuid: i32, _buf: &[u8]) -> Result<()> {
        Err(unsupported("guest FPU state"))
    }

    /// Leave a SIPI for `target`'s thread. A target that is running is
    /// held first, so it leaves the guest and finds the request. A SIPI
    /// for a vCPU that was never activated starts nothing.
    fn request_spinup(&self, target: i32, rip: u64) -> Result<()> {
        let Ok(slot) = self.slot(target) else {
            return Ok(());
        };
        let mut s = slot.lock();
        if !s.activated {
            return Ok(());
        }
        self.hold(&mut s, target)?;
        s.running = false;
        s.spinup = Some(rip);
        drop(s);
        slot.released.notify_all();
        Ok(())
    }

    /// Start this vCPU in real mode at `rip`, as bhyve(8)'s `spinup_ap`.
    fn spinup_self(&self, cpuid: i32, rip: u64) -> Result<()> {
        self.vcpu_reset(cpuid)?;
        self.vcpu_set_reg(cpuid, VM_REG_GUEST_RIP, 0)?;
        let mut cs = self.vcpu_get_segment_desc(cpuid, VM_REG_GUEST_CS)?;
        cs.base = rip;
        self.vcpu_set_segment_desc(cpuid, VM_REG_GUEST_CS, &cs)?;
        self.vcpu_set_reg(cpuid, VM_REG_GUEST_CS, rip >> 4)?;
        self.vcpu_set_run_state(cpuid, VRS_RUN, 0)
    }

    /// Carry out what the caller did with the last exit. A SIPI that
    /// arrived since replaces it: the vCPU starts over.
    fn finish_entry(&self, cpuid: i32, entry: &VmEntry) -> Result<()> {
        let slot = self.slot(cpuid)?;
        let (pending, spinup) = {
            let mut s = slot.lock();
            s.entered = true;
            (s.pending.take(), s.spinup)
        };
        if let Some(rip) = spinup {
            let started = self.spinup_self(cpuid, rip);
            let mut s = slot.lock();
            if s.spinup == Some(rip) {
                s.spinup = None;
            }
            return started;
        }
        match entry {
            VmEntry::Run
            | VmEntry::DiscardInstr
            | VmEntry::InoutFulfill(InoutRes::Out(_))
            | VmEntry::MmioFulfill(MmioRes::Write { .. }) => Ok(()),
            VmEntry::InoutFulfill(InoutRes::In(io, val)) => {
                let rax = self.vcpu_get_reg(cpuid, VM_REG_GUEST_RAX)?;
                let val = in_result(rax, io.bytes, *val);
                self.vcpu_set_reg(cpuid, VM_REG_GUEST_RAX, val)
            }
            VmEntry::MmioFulfill(MmioRes::Read { data, .. }) => {
                let (bytes, target) = pending.ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "an MMIO read result with no load waiting for it",
                    )
                })?;
                let reg = match target {
                    ReadTarget::Gpr { reg, .. }
                    | ReadTarget::Byte { reg, .. } => reg,
                };
                let orig = self.vcpu_get_reg(cpuid, reg)?;
                let (reg, val) = mmio::complete(target, bytes, *data, orig);
                self.vcpu_set_reg(cpuid, reg, val)
            }
        }
    }

    /// Finish `entry`, run `cpuid` and translate its next exit.
    pub(crate) fn vcpu_enter(
        &self,
        cpuid: i32,
        entry: &VmEntry,
    ) -> std::result::Result<VmExit, EnterError> {
        self.finish_entry(cpuid, entry).map_err(EnterError::Os)?;

        let mut exit = sys::vm_exit::default();
        let mut cpuset = [0u8; sys::CPUSET_BYTES];
        let mut run = sys::vm_run {
            cpuid,
            cpuset: cpuset.as_mut_ptr(),
            cpusetsize: cpuset.len(),
            vm_exit: &mut exit,
        };
        // SAFETY: vm_run is the struct VM_RUN reads; the exit and the
        // cpuset it points at live on this stack past the call.
        if let Err(e) = unsafe { self.ioctl(sys::VM_RUN, &mut run) } {
            return Err(match e.raw_os_error() {
                Some(libc::EINTR) => EnterError::Interrupted,
                _ => EnterError::Os(e),
            });
        }

        let kind = self.translate(cpuid, &exit).map_err(EnterError::Os)?;
        Ok(VmExit {
            rip: exit.rip,
            inst_len: exit.inst_length as u8,
            kind,
        })
    }

    fn translate(&self, cpuid: i32, exit: &sys::vm_exit) -> Result<VmExitKind> {
        Ok(match exit.exitcode {
            sys::VM_EXITCODE_INOUT => {
                // SAFETY: the exit code names the inout member.
                let io = unsafe { exit.u.inout };
                if io.is_string() {
                    return Ok(VmExitKind::Unknown(sys::VM_EXITCODE_INOUT_STR));
                }
                let port = IoPort {
                    port: io.port,
                    bytes: io.bytes(),
                };
                if io.is_in() {
                    VmExitKind::Inout(InoutReq::In(port))
                } else {
                    VmExitKind::Inout(InoutReq::Out(port, io.eax))
                }
            }
            sys::VM_EXITCODE_INST_EMUL => {
                // SAFETY: the exit code names the inst_emul member.
                let emul = unsafe { exit.u.inst_emul };
                self.mmio_exit(cpuid, &emul)?
            }
            sys::VM_EXITCODE_RDMSR => {
                // SAFETY: the exit code names the msr member.
                VmExitKind::Rdmsr(unsafe { exit.u.msr.code })
            }
            sys::VM_EXITCODE_WRMSR => {
                // SAFETY: the exit code names the msr member.
                let msr = unsafe { exit.u.msr };
                VmExitKind::Wrmsr(msr.code, msr.wval)
            }
            sys::VM_EXITCODE_HLT => VmExitKind::Hlt,
            sys::VM_EXITCODE_BOGUS
            | sys::VM_EXITCODE_REQIDLE
            | sys::VM_EXITCODE_PAUSE
            | sys::VM_EXITCODE_MTRAP
            | sys::VM_EXITCODE_RENDEZVOUS
            | sys::VM_EXITCODE_IOAPIC_EOI => VmExitKind::Bogus,
            sys::VM_EXITCODE_SUSPENDED => {
                // SAFETY: the exit code names the suspended member.
                let how = unsafe { exit.u.suspended.how };
                let kind = match how {
                    sys::VM_SUSPEND_RESET => Suspend::Reset,
                    sys::VM_SUSPEND_POWEROFF => Suspend::PowerOff,
                    sys::VM_SUSPEND_HALT | sys::VM_SUSPEND_DESTROY => {
                        Suspend::Halt
                    }
                    sys::VM_SUSPEND_TRIPLEFAULT => Suspend::TripleFault(-1),
                    _ => return Ok(VmExitKind::Unknown(exit.exitcode)),
                };
                VmExitKind::Suspended(SuspendDetail {
                    kind,
                    when: Duration::ZERO,
                })
            }
            sys::VM_EXITCODE_SPINUP_AP => {
                // SAFETY: the exit code names the spinup_ap member.
                let ap = unsafe { exit.u.spinup_ap };
                self.request_spinup(ap.vcpu, ap.rip)?;
                VmExitKind::Bogus
            }
            sys::VM_EXITCODE_DEBUG => {
                let slot = self.slot(cpuid)?;
                let mut s = slot.lock();
                let paused = self.paused.load(Ordering::Acquire);
                if s.running && !paused {
                    VmExitKind::Debug
                } else {
                    // Only a hold seen under the pause counts. An AP
                    // held for a SIPI can still be released if the
                    // pause has not been published yet.
                    if paused {
                        s.parked = self.pause_epoch.load(Ordering::Acquire);
                    }
                    let _ = slot
                        .released
                        .wait_timeout(s, HELD_POLL)
                        .unwrap_or_else(|e| e.into_inner());
                    VmExitKind::Bogus
                }
            }
            sys::VM_EXITCODE_VMX => {
                // SAFETY: the exit code names the vmx member.
                VmExitKind::VmxError(unsafe { exit.u.vmx.status })
            }
            sys::VM_EXITCODE_SVM => {
                // SAFETY: the exit code names the svm member.
                VmExitKind::SvmError(unsafe { exit.u.svm.exitcode })
            }
            sys::VM_EXITCODE_PAGING => {
                // SAFETY: the exit code names the paging member.
                let p = unsafe { exit.u.paging };
                VmExitKind::Paging(p.gpa, p.fault_type)
            }
            code => VmExitKind::Unknown(code),
        })
    }

    /// The bus access behind an INST_EMUL exit. The kernel has already
    /// moved RIP past the instruction.
    fn mmio_exit(
        &self,
        cpuid: i32,
        emul: &sys::vm_exit_inst_emul,
    ) -> Result<VmExitKind> {
        let vie = &emul.vie;
        if vie.decoded == 0 {
            return Ok(VmExitKind::InstEmul {
                inst: vie.inst,
                num_valid: vie.num_valid,
            });
        }
        let access = mmio::access(vie, |reg| self.vcpu_get_reg(cpuid, reg))?;
        Ok(match access {
            Access::Read { bytes, target } => {
                self.slot(cpuid)?.lock().pending = Some((bytes, target));
                VmExitKind::Mmio(MmioReq::Read(MmioReadReq {
                    addr: emul.gpa,
                    bytes,
                }))
            }
            Access::Write { bytes, value } => {
                VmExitKind::Mmio(MmioReq::Write(MmioWriteReq {
                    addr: emul.gpa,
                    data: value,
                    bytes,
                }))
            }
        })
    }
}

/// RAX after an IN of `bytes` bytes read `val`. A 1- or 2-byte IN
/// writes AL or AX and keeps the rest; a 4-byte IN writes EAX, which
/// zero-extends into RAX like every 32-bit register write.
fn in_result(rax: u64, bytes: u8, val: u32) -> u64 {
    match bytes {
        1 => (rax & !0xff) | u64::from(val & 0xff),
        2 => (rax & !0xffff) | u64::from(val & 0xffff),
        _ => u64::from(val),
    }
}

#[cfg(test)]
mod tests {
    use super::in_result;

    const RAX: u64 = 0x1111_2222_3344_5566;

    #[test]
    fn a_byte_in_writes_al_alone() {
        assert_eq!(in_result(RAX, 1, 0xffff_ffaa), 0x1111_2222_3344_55aa);
    }

    #[test]
    fn a_word_in_writes_ax_alone() {
        assert_eq!(in_result(RAX, 2, 0xffff_aabb), 0x1111_2222_3344_aabb);
    }

    #[test]
    fn a_dword_in_zero_extends_into_rax() {
        assert_eq!(in_result(RAX, 4, 0xaabb_ccdd), 0xaabb_ccdd);
    }
}
