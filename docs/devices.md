# Devices

This page lists the devices and their options.
[features.md](features.md) gives the defaults, the limits and the
caveats of each one.

## PCI devices

Attach a PCI device with `-s <slot>[:<func>],<driver>[,<config>]`.

| Driver | rshyve | firehyve | Type | Description |
|--------|:---:|:---:|------|-------------|
| `hostbridge` | yes | yes | Chipset | i440fx host bridge. The chipset always puts it at 0.0.0 |
| `lpc` | yes | yes | Chipset | ISA/LPC bridge. The chipset always puts it at slot 1 |
| `virtio-blk` | yes | yes | Storage | virtio block device, multiqueue |
| `virtio-blk-pci` | yes | yes | Storage | Another name for `virtio-blk` |
| `virtio-net-viona` | yes | yes | Network | virtio network through the viona kernel driver |
| `virtio-rnd` | yes | yes | Misc | virtio entropy source |
| `virtio-console` | yes | yes | Serial | virtio console on a Unix socket |
| `virtio-fs` | yes | yes | Filesystem | FUSE passthrough of a host directory |
| `virtio-vsock` | no | yes | Socket | vsock streams to a host Unix socket |
| `nvme` | yes | refused | Storage | NVMe 1.4 controller, on a file, a zvol or a MantaBlock volume |
| `ahci-cd` | yes | refused | Storage | ATAPI CD-ROM, read-only |
| `ahci-hd` | yes | refused | Storage | SATA hard disk |
| `fbuf` | yes | ignored | Display | Framebuffer with a VNC server on a Unix socket |
| `virtio-gpu` | yes | desktop builds | Display | virtio 2D GPU with a VNC server on a Unix socket, and RDP over TLS as an option. See [remote-desktop.md](remote-desktop.md) |
| `virtio-snd` | yes | refused | Audio | virtio sound, playback only, sent to the `virtio-gpu` RDP server |
| `xhci` | yes | ignored | USB | xHCI controller with an absolute-pointer tablet |
| `passthru` | yes | refused | Passthrough | PCI device passthrough through the PPT driver |

**refused** means a startup error that names the driver. **ignored**
means firehyve accepts the driver at startup, because the bhyve zone
brand adds it to every zone, logs a warning and attaches nothing.

An unknown driver name is different in each binary. firehyve refuses to
start. rshyve logs a warning, skips the device and boots without it, so
a typo in `-s` gives a VM without that disk and no error.

## LPC devices

| Device | Description |
|--------|-------------|
| `bootrom` | UEFI firmware ROM and an optional variable store (rshyve) |
| `com1` | 16550 UART at 0x3F8, IRQ 4 |
| `com2` | 16550 UART at 0x2F8, IRQ 3. rshyve runs its metadata agent here when no backend is given |

## Kernel-emulated devices

The bhyve kernel module emulates these devices. rshyve reads and writes
their state for live migration.

| Device | Description |
|--------|-------------|
| LAPIC | Local APIC, one per vCPU |
| IOAPIC | I/O APIC |
| ATPIC | 8259 PIC pair |
| ATPIT | 8254 PIT |
| HPET | High Precision Event Timer |
| RTC | MC146818 real-time clock |
| PM timer | ACPI power-management timer |

## Storage

### virtio-blk

```
-s 4,virtio-blk,/dev/zvol/rdsk/zones/disk0              # read-write
-s 4,virtio-blk,/dev/zvol/rdsk/zones/disk0,ro           # read-only
-s 4,virtio-blk,/dev/zvol/rdsk/zones/disk0,nodelete     # no DISCARD
-s 4,virtio-blk,/path/to/disk.img,sectorsize=4096       # 4 KiB logical blocks
-s 4,virtio-blk,/dev/zvol/rdsk/zones/disk0,num-queues=4 # four queues
```

- Transitional virtio PCI transport: legacy and modern.
- Options: `ro`, `nodelete`, `sectorsize=N` (a power of two, 512 to
  65536), `num-queues=N` (1 to 8). The default queue count is the vCPU
  count, at most 4. A `sectorsize` or `num-queues` value that is out of
  range is ignored and the default stays. Other options are ignored.
- 128 descriptors per queue.
- Writable disks offer WRITE_ZEROES. SmartOS ZFS files and raw zvols
  supporting unmap also offer DISCARD unless `nodelete` is set.
  A read-only disk offers neither.
- Each request that reaches the disk goes to a worker thread and through
  a host buffer. [architecture.md](architecture.md#virtio-blk-copies-through-host-memory)
  tells why.

### NVMe (rshyve)

```
-s 4,nvme,/dev/zvol/rdsk/zones/disk0
-s 5,nvme,/path/to/install.iso,ro
-s 6,nvme,mantablock=/path/to/engine.sock,volume=<uuid>
```

- Reports NVMe 1.4, as C bhyve does, and implements the part of it that
  guests use. One namespace, 512-byte logical blocks and a volatile
  write cache.
- I/O goes through an async storage backend. The controller admits a
  command to the backend, which completes it later from its own thread.
  The default backend is 8 worker threads that read and write guest
  memory directly, and 24 more that run only while requests wait on
  the store.
- Pause, reset, flush and export wait for every command in flight.
  Commands that the guest queues in that time stay in the submission
  queue until resume.
- A completion that finds the guest completion queue full is held, not
  dropped, and it crosses a migration.
- MSI-X interrupts, one per completion queue per batch. Maximum
  transfer 2 MiB.
- On a MantaBlock volume, I/O goes to the MantaBlock engine on the same
  host over a shared-memory ring (`crates/vmm-mantablock`). The
  namespace has 4 KiB blocks. It reports no write cache only when the
  engine says that every write is durable when it completes. If the
  engine does not say so, rshyve refuses the volume unless
  `allow-volatile` is given. See
  [cli.md](cli.md#nvme-on-a-mantablock-volume).
- The disk names that the guest sees are described in
  [cli.md](cli.md#nvme-disk-names).
- Writable SmartOS ZFS files and raw zvols supporting unmap offer
  Dataset Management deallocate. `nodelete` and `ro` suppress it.
  `sectorsize=` and `num-queues=` parse and are ignored.

### AHCI hard disk (rshyve)

```
-s 0:4:0,ahci-hd,/dev/zvol/rdsk/zones/disk0,bootindex=2
-s 0:3:0,ahci-cd,/path/to/install.iso,bootindex=1
```

A raw file or zvol opens writable by default. Add `ro` for read-only
access. See [ATA commands and limits](features.md#ahci-hard-disk-rshyve).

### AHCI CD-ROM (rshyve)

```
-s 5,ahci-cd,/path/to/install.iso
```

One ATAPI port with one ISO, read-only. The device takes no options.

## Network

### virtio-net-viona

The illumos viona driver moves the packets in the kernel. The VMM opens
`/dev/viona`, binds it to an existing VNIC and programs the ring
addresses. It tells the kernel where the guest kicks each ring and where
each ring's MSI-X message goes, so neither leaves the kernel. The VMM
delivers the interrupts that the kernel cannot (INTx and masked
vectors), and serves the control queue of a device with more than one
queue pair.

```
-s 6,virtio-net-viona,net0               # basic
-s 6,virtio-net-viona,net0,promiscphys   # promiscuous mode
-s 6,virtio-net-viona,net0,qpair=2       # two queue pairs
```

rshyve offers one queue pair per vCPU, up to 8, unless `qpair` gives a
count. firehyve offers one.

## Serial

### virtio-console

A single-port virtio console. The host end is a Unix socket, mode 0600
in a 0700 directory. The guest sees `/dev/hvc0`.

```
-s 8,virtio-console,/var/run/rshyve/<vm>/console.sock
socat - UNIX-CONNECT:/var/run/rshyve/<vm>/console.sock
```

The config is a socket path and nothing else. One client at a time: a
new connection replaces the old one. Guest output with no client is
discarded. Host input is held, up to 64 KiB, until the guest posts a
receive buffer. There is no multiport and no terminal-size reporting.

### virtio-vsock (firehyve)

```
-s 9,virtio-vsock,/var/run/firehyve/guest.sock,cid=3
```

`cid=` is required and must be 3 or more. A host peer that connects to
the socket and sends `CONNECT <port>` joins a guest port. A peer that
sends `CONTROL` reaches the firehyve hotplug commands
([cli.md](cli.md#firehyve-control-verb)).

## Display (rshyve)

### Framebuffer (fbuf)

A framebuffer with a VNC server on a Unix socket.

```
-s 30:0,fbuf,vga=off,unix=/var/run/rshyve/<vm>/vnc.sock
-s 30:0,fbuf,vga=off,unix=/var/run/rshyve/<vm>/vnc.sock,password-file=/path
-s 30:0,fbuf,vga=off,unix=/var/run/rshyve/<vm>/vnc.sock,w=1920,h=1080
-s 30:1,xhci
```

Options: `unix=`, `password=`, `password-file=`, `w=`, `h=`, and the
literal `vga=off`, which is accepted for bhyve compatibility and does
nothing. Any other option is a startup error. There is no VGA
emulation. Prefer `password-file=`: other processes can read a
`password=` value from the process arguments.

### xHCI tablet

`-s <slot>,xhci` adds a USB controller with an absolute-pointer tablet
for the VNC pointer. The config field is not read, so `xhci,tablet` and
`xhci` are the same.

## PCI passthrough (rshyve)

```
-s 5,passthru,/dev/ppt0
```

Passthrough needs the illumos PPT driver and an Intel VT-d host. illumos
builds no AMD IOMMU module. rshyve refuses a device that advertises
MSI-X, because illumos VT-d does not remap interrupts. Legacy INTx is
never enabled on the device, so a device must have an MSI capability.
rshyve filters guest writes to config space. Passthrough is not fully audited (OSF-5,
OSF-11). [features.md](features.md#pci-passthrough-rshyve) has the
details.

## Filesystem

### virtio-fs

Exports a host directory to the guest as a FUSE filesystem.

```
-s 12,virtio-fs,/export/shared                   # tag "shared", read-write
-s 12,virtio-fs,/export/data,tag=data,ro         # read-only
-s 12,virtio-fs,/export/data,queue-size=256      # deeper queue
```

Options: `tag=<name>` (default: the last path component, at most 36
bytes), `ro`, and `queue-size=<n>` (8 to 1024, rounded up to a power of
two). An unknown option is an error. In a Linux guest:

```
mount -t virtiofs <tag> /mnt
```

- No DAX and no shared-memory window.
- One worker serves both queues, so the high-priority queue gives no
  priority.
- A writable share gives the guest the VMM's credentials on the
  exported tree (OSF-10). Use `ro` unless the guest is trusted.
- No migration state: a VM with virtio-fs cannot migrate.
