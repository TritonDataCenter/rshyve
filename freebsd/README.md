# FreeBSD vmm patch

`architecture.md` beside this file explains how the patch, the
backend and the supervisor fit together.

`vmm-snapshot-cow.patch` applies to the `vmm.ko` of FreeBSD
15.1-RELEASE (`releng/15.1`). firehyve's snapshot and restore on FreeBSD
need it; booting a guest does not.

It adds:

- `VM_ALLOC_MEMSEG_FILE`, which makes a system memory segment a
  copy-on-write view of a regular file. A restore maps guest RAM from the
  snapshot's `memory.img` this way instead of copying it in.
- The guest FPU area, the CR0 and CR4 read shadows and, with virtual
  interrupt delivery, the guest interrupt status and EOI-exit bitmap to
  the vCPU snapshot.
- A restart of PIT channel 0 on restore, so a guest that ticks from the
  PIT keeps ticking.
- Checks on restored state the host acts on: XCR0 and the FPU area
  (loaded with `xsetbv` and `xrstor`; the area is bounded by the host
  XCR0, since a vCPU that has not started holds the initial area), the guest MSRs written with
  `wrmsr` on entry, DR6, the VMCS entry and exit controls and activity
  state, the LAPIC in-service stack against the ISR, the PIT byte
  indices, the RTC time and the HPET and PIT frequencies. A snapshot is
  written by the VMM, so it is not trusted after a guest escape;
  upstream accepts these values unchecked. The checks cover VMX only,
  and firehyve refuses to restore on an AMD host.
- A refusal of `VM_SNAPSHOT_REQ` restores and `VM_RESTORE_TIME` once any
  vCPU has entered the guest. A restore happens before the guest runs;
  afterwards the process holding the VM may be under the guest's control.
- An unlock of the RTC on every return from its snapshot routine, which
  upstream leaves locked when the buffer is short.
- A text reference on a file that backs guest RAM: it cannot be opened
  for writing while a VM uses it, and one already open for writing is
  refused.

The module must be built with `BHYVE_SNAPSHOT`, which `GENERIC` leaves
out:

    cd /usr/src && patch -p1 < vmm-snapshot-cow.patch
    cd sys/modules/vmm && make WITH_BHYVE_SNAPSHOT=yes

Loading it needs every VM on the host stopped, since `vmm.ko` cannot be
unloaded while one exists.

To move to another release, apply the patch to that release's source,
resolve any rejects, and regenerate the file with `diff -ru` against the
pristine tree.
