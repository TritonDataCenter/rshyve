# firehyve on FreeBSD

How the FreeBSD port fits together: what the stock kernel provides, what
the patch in this directory adds, which crates carry the port, and what
the process that starts firehyve has to do for it. `README.md` beside
this file covers the patch alone.

## Layers

```
 Linux guest            PVH or bzImage, virtio-blk, virtio-net-tap, vsock, console
 ───────────────────────────────────────────────────────────────────────────
 firehyve               bin/firehyve, crates/vmm-*        uid 8123, Capsicum
   VmmHdl, FreeBSD      crates/vmm-core/src/hdl_freebsd    exits, vCPU state, MMIO
   ioctl layer          crates/bhyve-api/freebsd           15.1 structs, offsets checked
 ───────────────────────────────────────────────────────────────────────────
 vmm.ko                 releng/15.1 + vmm-snapshot-cow.patch, WITH_BHYVE_SNAPSHOT
 tap(4), nullfs, zfs    the supervisor's side of the devices
 ───────────────────────────────────────────────────────────────────────────
 supervisor             jail (allow.vmm, devfs ruleset), tap, disk clone,
                        /dev/vmmctl destroy after exit
```

Booting a guest needs only the stock module. Snapshot and restore need
the patched one.

## The backend

`crates/vmm-core/src/hdl_freebsd` implements the same `VmmHdl` the
illumos backend does, so `vmm-machine`, `vmm-devices` and `vmm-virtio`
do not know which kernel they run on. Where FreeBSD has no equivalent
the method returns `Unsupported`: dirty page tracking, vmm-data, CPUID
tables, FPU state through the handle, and PCI passthrough. None of them
are on firehyve's path.

The differences the backend hides:

- **MMIO.** FreeBSD decodes the faulting instruction in the kernel and
  returns an `INST_EMUL` exit for userspace to finish. `mmio.rs` turns a
  decoded `MOV`, `MOVZX` or `MOVSX` into the bus access and, for a load,
  the register write, which is applied on the next `VM_RUN`. Any other
  instruction is refused. illumos does the whole emulation in the
  kernel and returns a plain MMIO exit.
- **vCPU run state.** FreeBSD keeps no INIT/SIPI state for userspace.
  An activated AP is held with `VM_SUSPEND_CPU` until the boot path or
  a `SPINUP_AP` exit releases it. A held vCPU's thread still enters
  `VM_RUN` about every millisecond, because an INIT IPI is a rendezvous
  every active vCPU must join. `pause` holds running vCPUs the same way.
- **Unrestricted guest.** The PVH entry runs with paging off, which
  FreeBSD only allows after `VM_CAP_UNRESTRICTED_GUEST` is set.
- **Memory.** Guest RAM is unnamed system memsegs mapped through
  `/dev/vmm/<name>`. A segment is allocated when it is first mapped,
  since only then is its guest address known. A restore maps a segment
  copy-on-write from the snapshot's `memory.img` with
  `VM_ALLOC_MEMSEG_FILE`, which the patch adds.
- **Destroy.** 15.1 has no destroy-on-close. The VM outlives the
  process, and whoever started firehyve destroys it through
  `/dev/vmmctl`. firehyve never holds a vmmctl descriptor, because the
  kernel lets that descriptor destroy any VM its holder can see.

## Privilege

`crates/vmm-machine/src/privilege.rs` builds one plan for both
platforms: open every device and file, setuid to the fixed id 8123,
then take privilege away. On illumos that lowers the privilege sets to
a floor. On FreeBSD it is `cap_enter(2)`, which removes every global
namespace. Nothing can be opened or connected to after the lock, so
everything firehyve touches afterwards is a descriptor it already
holds.

Two consequences show up in the code. `std::thread::sleep` panics in
capability mode because `clock_nanosleep` is not capability-enabled, so
the workspace sleeps through `vmm_core::thread::sleep`. And the Unix
socket peer check uses `LOCAL_PEERCRED`; a uid 0 peer is admitted, since
on FreeBSD the supervisor that owns the jail runs as root.

## Snapshot and restore

The snapshot directory is the one illumos writes: `manifest.json`,
`state.json` and `memory.img`, with the manifest renamed into place
last. The difference is inside `state.json`: the kernel state is the
opaque `VM_SNAPSHOT_REQ` buffers bhyve(8) uses, one per kernel device,
instead of illumos vmm-data. A snapshot therefore restores only on a
vmm built the same way on the same CPU model.

Restore (`bin/firehyve/src/snapshot/restore.rs`) runs before the
privilege lock and before any vCPU thread starts:

1. The files are opened read-only and the manifest is parsed.
2. The VM is built with `memory.img` as its copy-on-write RAM image.
   The manifest's sizes and the CRC of `state.json` are then checked,
   before any saved state is loaded. The CRC of `memory.img` is not
   checked: the image is mapped, not read, and reading it would cost
   more than the restore. Its integrity rests on the directory's
   permissions and on a text reference the kernel takes on the file:
   nothing can open it for writing while a VM uses it, and a file
   already open for writing is refused.
3. `restore_kernel` hands each buffer to the kernel. A buffer naming a
   device the backend does not know, or naming one twice, is refused
   here. The patched kernel then validates what it would act on: XCR0
   and the FPU area, the entry MSRs, DR6, the VMCS controls and
   activity state, the LAPIC in-service stack, and the PIT, RTC and
   HPET fields. Stock vmm trusts all of these. The checks are on the
   VMX path, so an AMD host is refused before this step. Once a vCPU
   has run the kernel refuses any further restore into the VM.
4. Device and clock state restore as on illumos, and the guest comes up
   paused until the host sends `release`.

Nothing in the directory changes, so any number of VMs restore from one
snapshot at once. Each gets private copy-on-write pages; the file's
pages are shared until written.

The host protocol is the one `bin/firehyve/src/snapshot/mod.rs`
describes: `pause` drains devices and stops vCPUs, the host snapshots
the disks, `snapshot` writes the three files, then `resume` or `halt`.

## Network and disks

`virtio-net-tap` (`crates/vmm-virtio/src/tap.rs`) is a virtio-net device
over a tap(4) the supervisor opened and wired to the guest's network.
It offers the MAC and link status and no offloads, so each read and
write moves one whole frame. It sends only as its own MAC, raises the
link once attached, and on restore takes the link down and up so the
guest renegotiates. There is no viona on FreeBSD.

Disks are plain files or zvols. On FreeBSD a device's size and flush go
through `DIOCGMEDIASIZE` and `DIOCGFLUSH` rather than `fstat` and
`fsync` (`crates/vmm-devices/src/blkdev.rs`). The parent dataset of any
zvol a guest sees should carry `volmode=dev`, or the host's GEOM tastes
the guest's partition table on every clone; that is the supervisor's
rule, not firehyve's.

## Building the kernel module

```
cd /usr/src && patch -p1 < vmm-snapshot-cow.patch
cd sys/modules/vmm && make WITH_BHYVE_SNAPSHOT=yes
```

`vmm.ko` cannot be unloaded while a VM exists, so swapping it means
stopping every VM on the host. A netboot host image that does not ship
the patched module comes back with the stock one after a reboot, and
restore fails on it with `Unsupported`.

## What the port does not do

- No dirty page tracking and no live migration. `--migrate-listen` is
  rshyve's and FreeBSD has no equivalent of the illumos interface.
- A snapshot is bound to the vmm build and CPU model that wrote it.
- The patch is not upstream. Moving to a newer release means
  re-applying it; `README.md` says how.
- The measurements that motivated the port were taken with one vCPU.
