// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The VMM handle on FreeBSD vmm(4).
//!
//! This keeps the method set of the illumos handle, so the machine and
//! device crates above it do not change. Where FreeBSD has no
//! equivalent the method returns `ErrorKind::Unsupported`: dirty page
//! tracking, vmm-data, CPUID tables, FPU state and PCI passthrough. FreeBSD 15.1 also has no destroy-on-close: the destroy
//! goes through `/dev/vmmctl`, which a VMM in capability mode cannot
//! open, so whoever started the VMM destroys the VM after it exits.
//! Keeping a vmmctl descriptor across the drop is not an option, since
//! the kernel lets it destroy any VM its holder can see.
//!
//! Guest RAM is system memory: unnamed segments that `/dev/vmm/<name>`
//! maps at their guest address. A named segment is device memory and
//! needs `/dev/vmm.io`, which nothing here opens. A segment is allocated
//! when it is first mapped, because only then is its guest address
//! known, and a [`RamImage`] region at that address is mapped
//! copy-on-write from the snapshot file (`VM_ALLOC_MEMSEG_FILE`, from
//! the vmm patch in `freebsd/`).
//!
//! A snapshot needs a vmm built with `BHYVE_SNAPSHOT`; the kernel state
//! travels as the opaque `VM_SNAPSHOT_REQ` buffers bhyve(8) uses.

use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bhyve_api::vcpu_cpuid_entry;
use bhyve_api_freebsd as sys;

use crate::mem::Prot;
use crate::rings::{RingGate, RingsStopped};

mod mmio;
#[path = "../hdl/shared.rs"]
mod shared;
#[path = "../hdl/types.rs"]
mod types;
mod vcpu;

pub use types::{
    CreateOpts, FpuArea, FpuComponent, PptdevLimits, RamImage, RamImageRegion,
    SuspendHow, SuspendOutcome, MAX_FPU_AREA_LEN,
};

/// FreeBSD has no interface version ioctl. The exit and entry
/// translation in this backend gives callers the behaviour of this
/// illumos interface version.
const API_VERSION: u32 = bhyve_api::VMM_CURRENT_INTERFACE_VERSION;

/// FreeBSD's PM timer is fixed at `IO_PMTMR` in the kernel.
const KERNEL_PMTMR_PORT: u16 = 0x408;

fn unsupported(what: &str) -> Error {
    Error::new(
        ErrorKind::Unsupported,
        format!("{what} is not available on FreeBSD vmm"),
    )
}

impl SuspendHow {
    fn raw(self) -> i32 {
        match self {
            SuspendHow::Reset => sys::VM_SUSPEND_RESET,
            SuspendHow::PowerOff => sys::VM_SUSPEND_POWEROFF,
            SuspendHow::Halt => sys::VM_SUSPEND_HALT,
        }
    }
}

/// One guest mapping of a segment, kept to answer
/// [`VmmHdl::segment_host_offset`].
#[derive(Clone, Copy)]
struct MemMap {
    gpa: u64,
    segid: i32,
    segoff: i64,
    len: usize,
}

/// A segment created but not yet allocated in the kernel.
#[derive(Clone, Copy)]
struct Seg {
    segid: i32,
    len: usize,
    allocated: bool,
    /// Backed copy-on-write by the RAM image. Wiring it would copy
    /// every page of the image at map time.
    from_image: bool,
}

/// One kernel structure's `VM_SNAPSHOT_REQ` buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelBlob {
    pub name: String,
    pub data: Vec<u8>,
}

/// Largest buffer a kernel structure is given. bhyve(8) uses 40 MiB for
/// the lot; one structure is far smaller.
const SNAPSHOT_BUF_MAX: usize = 64 << 20;
/// How long a pause waits for the vCPU threads to stop.
const PAUSE_SETTLE: Duration = Duration::from_secs(5);
/// How often it looks.
const PAUSE_POLL: Duration = Duration::from_micros(100);

/// Handle to a FreeBSD vmm instance.
pub struct VmmHdl {
    inner: sys::VmmFd,
    name: String,
    /// Shared with every other handle on this VM.
    rings: Arc<shared::VmRings>,
    maps: Mutex<Vec<MemMap>>,
    segs: Mutex<Vec<Seg>>,
    ram_image: Option<Arc<RamImage>>,
    /// Held by [`Self::pause`]; a vCPU parks instead of re-entering.
    paused: AtomicBool,
    /// Counts pauses, so a vCPU thread can say which one it stopped for.
    pause_epoch: AtomicU64,
    vcpus: Box<[vcpu::VcpuSlot]>,
    /// Wire guest memory when it is mapped. This stands in for the
    /// illumos reservoir: the pages are allocated before the guest runs.
    wired: bool,
    /// Only the handle that created the VM may destroy it on drop.
    owner: bool,
    autodestruct: AtomicBool,
}

impl VmmHdl {
    /// Create a new VM instance and open a handle to it.
    pub fn create(name: &str, opts: &CreateOpts) -> Result<Self> {
        if opts.track_dirty {
            return Err(unsupported("dirty page tracking"));
        }
        let ctl = sys::VmmCtlFd::open()?;
        if opts.force {
            // Failure is expected when no VM has this name.
            let _ = ctl.vm_destroy(name);
        }

        let mut retries = 0;
        loop {
            match ctl.vm_create(name) {
                Ok(()) => break,
                Err(err)
                    if opts.force
                        && matches!(
                            err.raw_os_error(),
                            Some(libc::EEXIST) | Some(libc::EBUSY)
                        )
                        && retries < 20 =>
                {
                    // A destroyed VM stays visible until the kernel
                    // drops its last reference.
                    retries += 1;
                    crate::thread::sleep(Duration::from_millis(100));
                }
                Err(err) => return Err(err),
            }
        }

        let fd = match sys::VmmFd::open(name) {
            Ok(fd) => fd,
            Err(err) => {
                let _ = ctl.vm_destroy(name);
                return Err(err);
            }
        };
        let mut hdl = Self::with_fd(fd, name, opts.use_reservoir, true);
        hdl.ram_image.clone_from(&opts.ram_image);
        Ok(hdl)
    }

    /// Open an existing VM instance.
    pub fn open(name: &str) -> Result<Self> {
        let fd = sys::VmmFd::open(name)?;
        Ok(Self::with_fd(fd, name, false, false))
    }

    fn with_fd(
        inner: sys::VmmFd,
        name: &str,
        wired: bool,
        owner: bool,
    ) -> Self {
        let rings = shared::for_vm(name, inner.as_fd());
        let vcpus = (0..bhyve_api::VM_MAXCPU)
            .map(|_| vcpu::VcpuSlot::default())
            .collect();
        Self {
            inner,
            name: name.to_string(),
            rings,
            maps: Mutex::new(Vec::new()),
            segs: Mutex::new(Vec::new()),
            ram_image: None,
            paused: AtomicBool::new(false),
            pause_epoch: AtomicU64::new(0),
            vcpus,
            wired,
            owner,
            autodestruct: AtomicBool::new(false),
        }
    }

    /// The gate every write-lock ioctl on this VM goes through.
    pub fn rings(&self) -> &Arc<RingGate> {
        &self.rings.gate
    }

    fn proven(&self, rings: &RingsStopped<'_>) -> Result<()> {
        if self.rings.gate.proves(rings) {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::PermissionDenied,
            "the rings of another VM were stopped",
        ))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn api_version(&self) -> Result<u32> {
        Ok(API_VERSION)
    }

    /// # Safety
    ///
    /// `data` must point at the struct `cmd` names.
    unsafe fn ioctl<T>(&self, cmd: u64, data: &mut T) -> Result<()> {
        // SAFETY: passed on from the caller.
        unsafe { self.inner.ioctl(cmd, data as *mut T) }.map(drop)
    }

    // ---------------------------------------------------------------
    // Memory segment management
    // ---------------------------------------------------------------

    /// Record a guest memory segment; [`Self::map_memseg`] allocates
    /// it. The name is not passed to the kernel: a named segment would
    /// be device memory, which `/dev/vmm/<name>` does not map.
    pub fn create_memseg(
        &self,
        rings: &RingsStopped<'_>,
        segid: i32,
        len: usize,
        _name: &str,
    ) -> Result<()> {
        self.proven(rings)?;
        if !(0..sys::VM_MAX_MEMSEGS).contains(&segid) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "segment {segid} is past FreeBSD's {} segments",
                    sys::VM_MAX_MEMSEGS
                ),
            ));
        }
        let mut segs = self.lock_segs();
        if segs.iter().any(|s| s.segid == segid) {
            return Err(Error::from_raw_os_error(libc::EEXIST));
        }
        segs.push(Seg {
            segid,
            len,
            allocated: false,
            from_image: false,
        });
        Ok(())
    }

    fn lock_segs(&self) -> std::sync::MutexGuard<'_, Vec<Seg>> {
        self.segs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Allocate `seg` in the kernel for its first mapping at `gpa`:
    /// from the RAM image when a region is exactly that mapping, else
    /// zero-filled. Returns whether the image backs it.
    fn allocate_seg(&self, seg: &Seg, gpa: u64, segoff: i64) -> Result<bool> {
        let region = self.ram_image.as_ref().and_then(|image| {
            image
                .regions
                .iter()
                .find(|r| {
                    segoff == 0 && r.gpa == gpa && r.len == seg.len as u64
                })
                .map(|r| (image, *r))
        });
        if let Some((image, region)) = region {
            let mut arg = sys::vm_memseg_file {
                segid: seg.segid,
                len: seg.len,
                fd: image.file.as_raw_fd(),
                offset: i64::try_from(region.offset).map_err(|_| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "image offset exceeds i64",
                    )
                })?,
            };
            // SAFETY: vm_memseg_file is the struct VM_ALLOC_MEMSEG_FILE
            // reads; the descriptor stays open for the call.
            unsafe { self.ioctl(sys::VM_ALLOC_MEMSEG_FILE, &mut arg) }?;
            return Ok(true);
        }
        let mut arg = sys::vm_memseg {
            segid: seg.segid,
            len: seg.len,
            name: [0; sys::VM_MAX_SEG_NAMELEN],
            ds_mask: std::ptr::null_mut(),
            ds_mask_size: 0,
            ds_policy: 0,
        };
        // SAFETY: vm_memseg is the struct VM_ALLOC_MEMSEG reads.
        unsafe { self.ioctl(sys::VM_ALLOC_MEMSEG, &mut arg) }?;
        Ok(false)
    }

    /// Map a memory segment into the guest physical address space.
    pub fn map_memseg(
        &self,
        rings: &RingsStopped<'_>,
        segid: i32,
        gpa: u64,
        len: usize,
        segoff: i64,
        prot: Prot,
    ) -> Result<()> {
        self.proven(rings)?;
        let wire = {
            let mut segs = self.lock_segs();
            let seg = segs.iter_mut().find(|s| s.segid == segid).ok_or_else(
                || {
                    Error::new(
                        ErrorKind::NotFound,
                        format!("segment {segid} was never created"),
                    )
                },
            )?;
            if !seg.allocated {
                seg.from_image = self.allocate_seg(seg, gpa, segoff)?;
                seg.allocated = true;
            }
            self.wired && !seg.from_image
        };
        let mut map = sys::vm_memmap {
            gpa,
            segid,
            segoff,
            len,
            prot: prot.bits(),
            flags: if wire { sys::VM_MEMMAP_F_WIRED } else { 0 },
        };
        // SAFETY: vm_memmap is the struct VM_MMAP_MEMSEG reads.
        unsafe { self.ioctl(sys::VM_MMAP_MEMSEG, &mut map) }?;
        self.lock_maps().push(MemMap {
            gpa,
            segid,
            segoff,
            len,
        });
        Ok(())
    }

    fn lock_maps(&self) -> std::sync::MutexGuard<'_, Vec<MemMap>> {
        self.maps.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The offset at which this VM's descriptor maps byte `segoff` of
    /// segment `segid`: its guest address, since the descriptor maps
    /// system memory by guest address. The segment must be mapped.
    pub fn segment_host_offset(&self, segid: i32, segoff: i64) -> Result<i64> {
        let maps = self.lock_maps();
        let map = maps
            .iter()
            .find(|m| {
                m.segid == segid
                    && segoff >= m.segoff
                    && (segoff - m.segoff) < m.len as i64
            })
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NotFound,
                    format!("segment {segid} has no guest mapping at {segoff}"),
                )
            })?;
        let gpa = map.gpa + (segoff - map.segoff) as u64;
        i64::try_from(gpa).map_err(|_| {
            Error::new(ErrorKind::InvalidInput, "guest address exceeds i64")
        })
    }

    /// Device memory is reached through `/dev/vmm.io` on FreeBSD.
    pub fn devmem_offset(&self, _segid: i32) -> Result<i64> {
        Err(unsupported("device memory segments"))
    }

    /// Remove a guest mapping. `(gpa, len)` must match the map call.
    pub fn munmap_memseg(
        &self,
        rings: &RingsStopped<'_>,
        gpa: u64,
        len: usize,
    ) -> Result<()> {
        self.proven(rings)?;
        let mut arg = sys::vm_munmap { gpa, len };
        // SAFETY: vm_munmap is the struct VM_MUNMAP_MEMSEG reads.
        unsafe { self.ioctl(sys::VM_MUNMAP_MEMSEG, &mut arg) }?;
        self.lock_maps().retain(|m| !(m.gpa == gpa && m.len == len));
        Ok(())
    }

    // ---------------------------------------------------------------
    // RTC
    // ---------------------------------------------------------------

    /// Set the RTC. FreeBSD takes whole seconds.
    pub fn rtc_settime(&self, time: Duration) -> Result<()> {
        let mut t = sys::vm_rtc_time {
            secs: i64::try_from(time.as_secs()).map_err(|_| {
                Error::new(ErrorKind::InvalidInput, "RTC time exceeds i64")
            })?,
        };
        // SAFETY: vm_rtc_time is the struct VM_RTC_SETTIME reads.
        unsafe { self.ioctl(sys::VM_RTC_SETTIME, &mut t) }
    }

    pub fn rtc_write(&self, offset: i32, value: u8) -> Result<()> {
        let mut data = sys::vm_rtc_data { offset, value };
        // SAFETY: vm_rtc_data is the struct VM_RTC_WRITE reads.
        unsafe { self.ioctl(sys::VM_RTC_WRITE, &mut data) }
    }

    // ---------------------------------------------------------------
    // Interrupts
    // ---------------------------------------------------------------

    pub fn isa_assert_irq(
        &self,
        atpic_irq: i32,
        ioapic_irq: i32,
    ) -> Result<()> {
        self.isa_irq_op(sys::VM_ISA_ASSERT_IRQ, atpic_irq, ioapic_irq)
    }

    pub fn isa_deassert_irq(
        &self,
        atpic_irq: i32,
        ioapic_irq: i32,
    ) -> Result<()> {
        self.isa_irq_op(sys::VM_ISA_DEASSERT_IRQ, atpic_irq, ioapic_irq)
    }

    pub fn isa_pulse_irq(&self, atpic_irq: i32, ioapic_irq: i32) -> Result<()> {
        self.isa_irq_op(sys::VM_ISA_PULSE_IRQ, atpic_irq, ioapic_irq)
    }

    fn isa_irq_op(
        &self,
        cmd: u64,
        atpic_irq: i32,
        ioapic_irq: i32,
    ) -> Result<()> {
        let mut irq = sys::vm_isa_irq {
            atpic_irq,
            ioapic_irq,
        };
        // SAFETY: vm_isa_irq is the struct the ISA IRQ ioctls read.
        unsafe { self.ioctl(cmd, &mut irq) }
    }

    pub fn isa_set_irq_trigger(
        &self,
        irq: i32,
        level_trigger: bool,
    ) -> Result<()> {
        let mut trigger = sys::vm_isa_irq_trigger {
            atpic_irq: irq,
            trigger: i32::from(level_trigger),
        };
        // SAFETY: vm_isa_irq_trigger is the struct
        // VM_ISA_SET_IRQ_TRIGGER reads.
        unsafe { self.ioctl(sys::VM_ISA_SET_IRQ_TRIGGER, &mut trigger) }
    }

    pub fn ioapic_assert_irq(&self, irq: i32) -> Result<()> {
        let mut req = sys::vm_ioapic_irq { irq };
        // SAFETY: vm_ioapic_irq is the struct this ioctl reads.
        unsafe { self.ioctl(sys::VM_IOAPIC_ASSERT_IRQ, &mut req) }
    }

    pub fn ioapic_deassert_irq(&self, irq: i32) -> Result<()> {
        let mut req = sys::vm_ioapic_irq { irq };
        // SAFETY: vm_ioapic_irq is the struct this ioctl reads.
        unsafe { self.ioctl(sys::VM_IOAPIC_DEASSERT_IRQ, &mut req) }
    }

    pub fn lapic_msi(&self, addr: u64, msg: u64) -> Result<()> {
        let mut msi = sys::vm_lapic_msi { msg, addr };
        // SAFETY: vm_lapic_msi is the struct VM_LAPIC_MSI reads.
        unsafe { self.ioctl(sys::VM_LAPIC_MSI, &mut msi) }
    }

    pub fn lapic_irq(&self, cpuid: i32, vector: i32) -> Result<()> {
        let mut irq = sys::vm_lapic_irq { cpuid, vector };
        // SAFETY: vm_lapic_irq is the struct VM_LAPIC_IRQ reads.
        unsafe { self.ioctl(sys::VM_LAPIC_IRQ, &mut irq) }
    }

    // ---------------------------------------------------------------
    // VM capabilities and lifecycle
    // ---------------------------------------------------------------

    pub fn set_topology(
        &self,
        sockets: u16,
        cores: u16,
        threads: u16,
        maxcpus: u16,
    ) -> Result<()> {
        let mut topo = sys::vm_cpu_topology {
            sockets,
            cores,
            threads,
            maxcpus,
        };
        // SAFETY: vm_cpu_topology is the struct VM_SET_TOPOLOGY reads.
        unsafe { self.ioctl(sys::VM_SET_TOPOLOGY, &mut topo) }
    }

    pub fn set_halt_exit(&self, cpuid: i32, enable: bool) -> Result<()> {
        let mut cap = sys::vm_capability {
            cpuid,
            captype: sys::VM_CAP_HALT_EXIT,
            capval: i32::from(enable),
            allcpus: 0,
        };
        // SAFETY: vm_capability is the struct VM_SET_CAPABILITY reads.
        unsafe { self.ioctl(sys::VM_SET_CAPABILITY, &mut cap) }
    }

    pub fn enable_invpcid(&self, _cpuid: i32) -> Result<()> {
        Err(Error::new(
            ErrorKind::Unsupported,
            "--invpcid requires SmartOS",
        ))
    }

    /// Hold every vCPU out of the guest. FreeBSD's kernel timers keep
    /// running; illumos stops them too.
    ///
    /// `VM_SUSPEND_CPU` only asks, and a vCPU that has left the guest
    /// may still have a thread finishing a port access or about to
    /// record a SIPI. This returns once every vCPU thread has come back
    /// and found its vCPU held, which is what `VM_PAUSE` gives illumos.
    /// A pause that cannot be completed is undone.
    pub fn pause(&self) -> Result<()> {
        let epoch = self.pause_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.paused.store(true, Ordering::Release);
        let stopped = self
            .hold_running(true)
            .and_then(|()| self.wait_parked(epoch));
        let Err(error) = stopped else {
            return Ok(());
        };
        self.paused.store(false, Ordering::Release);
        let undone = self.hold_running(false);
        self.wake_all();
        Err(match undone {
            Ok(()) => error,
            Err(undo) => Error::new(
                error.kind(),
                format!("{error}; and the vCPUs were not resumed: {undo}"),
            ),
        })
    }

    fn wait_parked(&self, epoch: u64) -> Result<()> {
        let deadline = std::time::Instant::now() + PAUSE_SETTLE;
        while let Some(id) = self.first_unparked(epoch) {
            if std::time::Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    format!("vCPU {id} did not stop for the pause"),
                ));
            }
            crate::thread::sleep(PAUSE_POLL);
        }
        Ok(())
    }

    /// Let the vCPUs that were running enter the guest again.
    pub fn resume(&self) -> Result<()> {
        self.paused.store(false, Ordering::Release);
        let resumed = self.hold_running(false);
        self.wake_all();
        resumed
    }

    // ---------------------------------------------------------------
    // Snapshots
    // ---------------------------------------------------------------

    /// Save every kernel structure, in the order bhyve(8) uses. The
    /// vCPUs must be held: the kernel freezes them for each request.
    pub fn snapshot_kernel(&self) -> Result<Vec<KernelBlob>> {
        let mut blobs = Vec::new();
        let mut buf = vec![0u8; 256 << 10];
        for (name, req) in sys::SNAPSHOT_KERN_STRUCTS {
            loop {
                match self.snapshot_req(req, sys::VM_SNAPSHOT_SAVE, &mut buf) {
                    Ok(used) => {
                        blobs.push(KernelBlob {
                            name: name.to_string(),
                            data: buf[..used].to_vec(),
                        });
                        break;
                    }
                    Err(e)
                        if e.raw_os_error() == Some(libc::E2BIG)
                            && buf.len() < SNAPSHOT_BUF_MAX =>
                    {
                        buf.resize(buf.len() * 2, 0);
                    }
                    Err(e) => {
                        return Err(Error::new(
                            e.kind(),
                            format!("snapshot of kernel {name}: {e}"),
                        ))
                    }
                }
            }
        }
        Ok(blobs)
    }

    /// Restore the kernel structures [`Self::snapshot_kernel`] saved,
    /// in its order, then rebase the guest clocks on this host's time.
    ///
    /// The kernel checks the values it would act on; this refuses a
    /// snapshot with a structure missing, repeated or unknown.
    pub fn restore_kernel(&self, blobs: &[KernelBlob]) -> Result<()> {
        let known = |name: &str| {
            sys::SNAPSHOT_KERN_STRUCTS.iter().any(|(n, _)| *n == name)
        };
        if let Some(blob) = blobs.iter().find(|b| !known(&b.name)) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("the snapshot has an unknown kernel {:?}", blob.name),
            ));
        }
        for (name, req) in sys::SNAPSHOT_KERN_STRUCTS {
            let mut found = blobs.iter().filter(|b| b.name == name);
            let blob = match (found.next(), found.next()) {
                (Some(blob), None) => blob,
                (None, _) => {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        format!("the snapshot has no kernel {name}"),
                    ))
                }
                (Some(_), Some(_)) => {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        format!("the snapshot has kernel {name} twice"),
                    ))
                }
            };
            let mut data = blob.data.clone();
            self.snapshot_req(req, sys::VM_SNAPSHOT_RESTORE, &mut data)
                .map_err(|e| {
                    Error::new(
                        e.kind(),
                        format!("restore of kernel {name}: {e}"),
                    )
                })?;
        }
        let mut unused = 0i32;
        // SAFETY: VM_RESTORE_TIME reads and writes one int it ignores.
        unsafe { self.ioctl(sys::VM_RESTORE_TIME, &mut unused) }
    }

    /// One `VM_SNAPSHOT_REQ`; returns the bytes the kernel used.
    fn snapshot_req(&self, req: i32, op: i32, buf: &mut [u8]) -> Result<usize> {
        let mut meta = sys::vm_snapshot_meta {
            dev_data: std::ptr::null_mut(),
            dev_name: std::ptr::null(),
            dev_req: req,
            buffer: sys::vm_snapshot_buffer {
                buf_start: buf.as_mut_ptr(),
                buf_size: buf.len(),
                buf: buf.as_mut_ptr(),
                buf_rem: buf.len(),
            },
            op,
        };
        // SAFETY: vm_snapshot_meta is the struct VM_SNAPSHOT_REQ takes;
        // its buffer is `buf`, which outlives the call.
        unsafe { self.ioctl(sys::VM_SNAPSHOT_REQ, &mut meta) }?;
        Ok(buf.len().saturating_sub(meta.buffer.buf_rem))
    }

    /// Destroy the VM through `/dev/vmmctl`.
    pub fn destroy(&self) -> Result<()> {
        sys::VmmCtlFd::open()?.vm_destroy(&self.name)
    }

    /// Arm or disarm destroying the VM when this handle drops. This
    /// covers a failure before the privilege drop; after it, and after
    /// a SIGKILL, the VM is left for `bhyvectl --destroy`.
    pub fn set_autodestruct(&self, enable: bool) -> Result<()> {
        if !self.owner && enable {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "only the handle that created the VM can destroy it on drop",
            ));
        }
        self.autodestruct.store(enable, Ordering::Release);
        Ok(())
    }

    /// Suspend the VM. FreeBSD does not record who asked, so `source`
    /// is dropped.
    pub fn suspend(
        &self,
        how: SuspendHow,
        _source: i32,
    ) -> Result<SuspendOutcome> {
        let mut req = sys::vm_suspend { how: how.raw() };
        // SAFETY: vm_suspend is the struct VM_SUSPEND reads.
        match unsafe { self.ioctl(sys::VM_SUSPEND, &mut req) } {
            Ok(()) => Ok(SuspendOutcome::Requested),
            Err(e) if e.raw_os_error() == Some(libc::EALREADY) => {
                Ok(SuspendOutcome::AlreadyLatched)
            }
            Err(e) => Err(e),
        }
    }

    /// The kernel's PM timer cannot move; accept only its fixed port.
    pub fn pmtmr_locate(
        &self,
        rings: &RingsStopped<'_>,
        port: u16,
    ) -> Result<()> {
        self.proven(rings)?;
        if port == KERNEL_PMTMR_PORT {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::Unsupported,
            format!(
                "the FreeBSD PM timer is fixed at {KERNEL_PMTMR_PORT:#x}, \
                 not {port:#x}"
            ),
        ))
    }

    /// The vmm-data interface the snapshot path reads and writes guest
    /// state through is illumos only.
    pub fn vm_data_op<'a>(
        &'a self,
        rings: &'a RingsStopped<'a>,
        _class: u16,
        _version: u16,
    ) -> Result<bhyve_api::VmmDataOp<'a>> {
        self.proven(rings)?;
        Err(unsupported("vmm-data"))
    }

    pub fn vcpu_data_op(
        &self,
        _vcpuid: i32,
        _class: u16,
        _version: u16,
    ) -> Result<bhyve_api::VmmDataOp<'_>> {
        Err(unsupported("vmm-data"))
    }

    pub fn fpu_area(&self) -> Result<FpuArea> {
        Err(unsupported("guest FPU state"))
    }

    /// FreeBSD emulates CPUID in the kernel and takes no table.
    pub fn set_cpuid(
        &self,
        _vcpuid: i32,
        _entries: &mut [vcpu_cpuid_entry],
        _flags: u32,
    ) -> Result<()> {
        Err(unsupported("a CPUID table"))
    }

    /// FreeBSD has no call that returns the kernel's CPUID answers.
    pub fn legacy_cpuid(
        &self,
        _vcpuid: i32,
        _leaf: u32,
        _subleaf: u32,
    ) -> Result<(u32, u32, u32, u32)> {
        Err(unsupported("a CPUID table"))
    }
}

impl Drop for VmmHdl {
    fn drop(&mut self) {
        if self.owner && self.autodestruct.load(Ordering::Acquire) {
            let _ = self.destroy();
        }
    }
}

impl AsRawFd for VmmHdl {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

impl AsFd for VmmHdl {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inner.as_fd()
    }
}
