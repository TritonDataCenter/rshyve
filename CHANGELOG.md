# Changelog

Notable changes per release, newest first. Format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[semantic versioning](https://semver.org/spec/v2.0.0.html).

Add an entry under `Unreleased` for anything a user or an operator would
notice: a new device, a changed flag, a changed default, a removed
feature, or a security fix.

## Unreleased

### Added

- The NVMe controller takes Doorbell Buffer Config (shadow doorbells). A
  driver that uses it, as Linux does, rings few doorbells, and its
  completions cost fewer interrupts under load.

### Changed

- The NVMe controller runs 24 standby workers beside its 8, for a store
  that makes each request wait, and a worker with a deep backlog reports
  up to 16 requests together. A finished request waits at most about a
  millisecond for that report.
- The live migration stream is `vmm-migrate-ron/15`. v15 carries an NVMe
  controller's shadow doorbell pages, and a VM with an NVMe disk moves
  only on v15, in either direction. A VM without one still moves on v14.
- A new RDP login takes the display from the client before it, once its
  password is right. That client is told that another one took over, if
  it still reads, and keys and buttons it held are released. Up to four
  clients can be logging in at a time. Past that the host with the most
  gives one up, so one host that connects and says nothing no longer keeps
  the others out.

### Fixed

- An NVMe completion entry's status and phase are written in one store.
  A driver could see the phase bit before the status.
- An RDP client that told the server it acknowledges no frames keeps its
  picture when the guest changes the display size, as a reset does. The
  server waited for its acknowledgements after that, and the picture
  froze after three frames.
- An RDP client that takes only 32x32 pointers gets its own pointer when
  the guest's is larger, rather than one it may refuse.
- An RDP click lands at the position it names, not at the last mouse
  move, and the middle button of a plain RDP mouse works.
- An RDP client that is slow to read no longer gets frames for a picture
  size the guest has left, or for a graphics pipeline that the client has
  opened again since. Some clients end the session over one.

### Security

- The VMM workspace and both standalone guest tools now require
  `serde_json` 1.0.157 or later to address RUSTSEC-2026-0649,
  RUSTSEC-2026-0650 and RUSTSEC-2026-0659.
- The RDP server is built on IronRDP 0.15 (`ironrdp-server`), which
  takes `rsa` to 0.10.0 and `curve25519-dalek` to 5.1.0 and so clears
  RUSTSEC-2023-0071 and RUSTSEC-2026-0620. The three patched copies of
  IronRDP crates are gone: IronRDP now has those fixes or a setting for
  each.

## 0.9.0 - 2026-12-01

### Added

- FreeBSD 15.1 as a second host kernel for `firehyve`: a vmm(4) backend
  behind the same `VmmHdl`, a Capsicum privilege lock, `virtio-net-tap`,
  and snapshot and restore with copy-on-write guest RAM. Restore needs
  the `vmm.ko` patch in `freebsd/`; `freebsd/architecture.md` explains the
  port.
- `firehyve`, a microVM binary over the same crates as `rshyve`: direct
  kernel boot, virtio devices, stdio serial console, no UEFI, migration,
  control socket or passthrough.
- `fhrun`, which runs a Linux binary inside a `firehyve` microVM like a
  child process.
- virtio-fs, virtio-vsock and virtio-console devices; PCI, CPU and memory
  hot-plug behind `--hotplug`.
- A vTPM 2.0 over libtpms, with a TCG PTP CRB, a TPM2 ACPI table and
  file-backed NV state.
- Repository gates: public-surface, unsafe-comment, CI-coverage,
  dependency-boundary and test-parity, each with a CI self-test.
- `vmm-mantablock`, an NVMe backend that sends I/O to the MantaBlock
  engine over a shared-memory ring. `rshyve` uses it for
  `-s <slot>,nvme,mantablock=<socket>,volume=<uuid>`.
- `rshyve --ring-config <path>`: MantaBlock ring disks and migration
  settings from a file, so a VM with several ring disks fits the brand's
  `bhyve-extra-opts` limit. See `docs/migration-gate.md`.
- `rshyve --migrate-protocols` prints the migration stream versions the
  build speaks, one per line. The control plane uses it to find a version
  both hosts speak before a live migration.
- MantaBlock ring disks: live migration with a cutover gate, I/O held
  across an engine restart and resumed on reattach, 512-byte sector
  volumes, Dataset Management and Write Zeroes, and boot from a ring
  disk with `bootindex=`.
- `virtio-gpu`, a 2D display for `rshyve`, served over VNC on a Unix
  socket and, as an option, over RDP with TLS. `virtio-snd` plays guest
  audio to the RDP client. See `docs/remote-desktop.md`.
- The VNC server sends ZRLE and only the tiles that changed, speaks RFB
  3.3 and 3.7 as well as 3.8, reports a guest resolution change, and
  sends the guest cursor. A new client replaces the one in service.
- The xHCI tablet reports a scroll wheel.
- `virtio-net-viona` multiqueue: one queue pair per vCPU, up to 8, with
  `qpair=<n>` to set the count. The kernel injects the interrupts of a
  ring whose MSI-X vector is unmasked.
- NVMe: an async storage backend interface, Asynchronous Event Requests,
  separate submission and completion queue counts, the namespace lists
  (Identify CNS 2 and 3), and SMART and Firmware Slot log pages. Windows
  Server 2025 boots from an NVMe disk.
- Live migration carries FPU and XSAVE state, the debug registers, the
  interrupt shadow, AMD PMU state, the framebuffer, the xHCI controller,
  the LPC UARTs, the PS/2 controller and the ACPI and chipset registers.
  The destination refuses a source whose XSAVE layout it cannot hold, or
  whose wall clock differs by more than 60 s.
- Migration control: a stop cancels a migration in progress, a failed
  import ends in `import-failed`, `import-in-doubt` or
  `import-committed`, and `resume` takes `force` for an import in doubt.
- `firehyve` memory snapshot and restore, with `--restore` for a resume
  or a fork, and arguments from an `@file`.
- `firehyve` desktop builds: `virtio-gpu` and `virtio-input`, with RDP on
  a Unix socket.
- `firehyve` `CONTROL` verbs `status`, `metrics` and `halt`.
- Privilege drop: `firehyve` locks its privilege sets and changes to an
  unprivileged uid once every device is open. `rshyve` has the same
  behind `--priv-drop`, off by default.
- One peer-credential check on every Unix listener: the VMM's own uid in
  its zone, or root in the global zone.
- `rshyve` and `firehyve` are version 0.9.0. `--version` prints a build
  stamp of commit time and commit, the migration stream versions and
  the kernel interface versions. `--version --json` prints the same.
- A sandbox guest kernel configuration and a workflow that builds it.
- Fuzz targets for the virtio-gpu and virtio-input queues.

### Changed

- `rshyve` is the project name. Earlier documents called it
  `rust-bhyve`, `vmmnew` or `vmm`.
- A writable virtio-blk or NVMe backing disk is refused when:
  - it is a block device node (`/dev/dsk/...`, `/dev/zvol/dsk/...`,
    `/dev/lofi/...`), because specfs hides flush errors; use the raw
    node (a zvol in place of lofi) or attach it read-only;
  - `DKIOCGETWCE` fails with an errno other than ENOTSUP or ENOTTY;
  - its write cache is on and refreshing it with `DKIOCSETWCE` fails;
  - its write cache is on and the flush probe answers ENOTSUP;
  - the flush probe answers ENOTTY (raw lofi, for example) or any errno
    but ENOTSUP.

  A disk whose driver answers the probe with ENOTSUP and whose cache is
  off or not controllable is accepted with no-op flushes. Only a zvol's
  write cache is changed; other disks are left as found.
- Guest disks have identities of their own. An NVMe controller reports
  NVMe 1.4, serial `NVME-<slot>-<func>`, model `bhyve-NVMe`, and an
  NGUID and SUBNQN made from the VM's `-U`, with no EUI-64 unless
  `eui64=` gives one; virtio-blk answers GET_ID
  with `ser=`/`serial=`, or `BHYVE-` and the MD5 of the backing path, as
  C bhyve does. Every disk used to answer one constant. A guest first
  started under an earlier build, or moved from C bhyve, sees its disks
  renamed once. A `-U` that is not a UUID is refused at startup.
- The live migration stream is `vmm-migrate-ron/14`. v14 carries each
  disk's identity, which the destination reports until the guest's next
  cold boot, and a VM with an NVMe or virtio-blk disk, or with viona,
  moves only on v14. v13 added virtio-gpu and virtio-snd state. Builds
  before v12 sent the framebuffer VRAM as zstd or as LZ4, and v10 with or
  without the source wall clock, under one version string. A v12 or
  later build sends both VRAM forms to a v8 to v10 peer and takes either
  from one.
- The migration pre-copy runs its dirty passes back to back and pauses
  the guest once a pass takes 50 ms or less, with a limit of 30 passes
  or 30 s. It used to run 5 passes 500 ms apart.
- The guest CPUID table is built from the kernel's own answers, so a
  feature that bhyve does not enable (x2APIC, INVPCID, XSAVES, RDTSCP)
  is not advertised. Each vCPU reports its own L3 cache.
- Lower host CPU cost on the disk and network paths: virtio rings are
  resolved once per memory map, virtio-blk hands requests to its workers
  outside the transport lock, and the UART implements the FIFO enable
  bit so a guest sees a 16550A.
- Guest flushes on a raw disk send `DKIOCFLUSHWRITECACHE`, and a flush
  error goes back to the guest.
- `firehyve` has no PCI hot-add: `device-add` and `device-remove` are
  refused, and the device set is fixed at boot. It refuses `virtio-fs`,
  which cannot work after the privilege drop.
- PCI passthrough never enables legacy INTx. A device that cannot
  interrupt through MSI is refused at attach.
- An unknown `fbuf` option is a startup error. `password-file=` reads the
  VNC password from a file.
- The `vmm-metrics` crate is part of `vmm-core`.

### Fixed

- The legacy virtio transport offers indirect descriptors, as C bhyve
  does for its block and network devices. Without them a legacy-only
  illumos guest (OmniOS r151054) ran out of ring entries under parallel
  disk I/O and suspended its pool.
- A vCPU paused inside an interrupt handler no longer arrives on an
  Intel destination with that vector stuck in service. A Windows guest
  could lose its clock interrupt after a migration.
- The migration destination imports kernel state before it restores the
  devices, so an INTx device that raised its pin during the restore
  keeps delivering interrupts.
- A device with no migration payload, such as a disabled NVMe
  controller, stays paused on the destination. Its attach used to fail
  after the source had committed.
- A vCPU keeps a pending port or MMIO result across a pause.
- Windows `stornvme` started no I/O queues when it asked for more
  submission queues than completion queues, and spun one vCPU on a
  refused Asynchronous Event Request.
- virtio-blk applies `seg_max` and `size_max` only when the guest
  negotiated them, which a UEFI boot did not.
- A bounded socket write no longer loses its last send to a close.
- Two vCPUs that wrote one device's command register or BAR at the same
  time could deadlock.
