# CLI reference

```
rshyve   [OPTIONS] <VM_NAME>
firehyve [OPTIONS] --kernel <PATH> <VM_NAME>
```

Both binaries use one flag grammar (`crates/vmm-config`). This page
describes rshyve. [firehyve](#firehyve) lists how firehyve differs.

## bhyve flags

These are the flags that the zone brand's `boot.c` builds.

| Flag | Description |
|------|-------------|
| `-c <N>` | vCPU count, or `cpus=N`. Add `maxcpus=M` for hotplug CPU slots ([Hotplug](#hotplug)). `sockets=`, `cores=` and `threads=` are refused: the VMM programs one socket with one thread per core |
| `-m <SIZE>` | Memory size. A bare number is MiB. Suffixes K, M, G, T |
| `-s <slot,driver[,config]>` | PCI device, repeatable. See [devices.md](devices.md) |
| `-l <device,config>` | LPC device, repeatable: `bootrom`, `com1`, `com2` |
| `-U <UUID>` | VM UUID, for SMBIOS Type 1 and the metadata key `sdc:uuid`. NVMe disk names are made from it ([NVMe disk names](#nvme-disk-names)). A value that is not a UUID is a startup error, as in C bhyve. Any form that `uuid` parses is accepted and used in lowercase with hyphens |
| `-B <smbios>` | SMBIOS fields: `1,manufacturer=X,product=Y,...` |
| `-H` | Exit the vCPU to the VMM on HLT (`VM_CAP_HALT_EXIT`). The VMM runs the vCPU again at once |
| `-S` | Take guest memory from the VMM reservoir (`VCF_RESERVOIR_MEM`). In C bhyve, `-S` means wired memory, which this VMM does not implement. Guest memory is always wired |
| `-A` | Accepted because `boot.c` passes it. ACPI tables are always built |
| `-o <key=value>` | Config option, repeatable. The VMM reads `hotplug.maxmem`, `hotplug.memslot` and `memory.use_reservoir` (`true` is the same as `-S`). Other keys are ignored. A misspelled `hotplug.` key is an error |

`-D`, `-k` and `--json-config` are C bhyve flags that this VMM refuses.
`-D` would change the lifecycle that the zone brand relies on. `-k` and
`--json-config` name configuration files that nothing here reads.

## Other flags

### Boot

| Flag | Description |
|------|-------------|
| `--kernel <PATH>` | Direct boot of a Linux bzImage or PVH ELF. The VMM reads the format from the file. No UEFI |
| `--initrd <PATH>` | initrd or initramfs |
| `--cmdline <STRING>` | Kernel command line. Default `console=ttyS0 earlyprintk=serial` |
| `--cmdline-base64 <B64>` | The same, in base64, for a zone attribute that cannot hold spaces. Use it or `--cmdline`, not both |

### Migration and control

| Flag | Description |
|------|-------------|
| `--control-socket <PATH>` | Unix socket for [control commands](#control-socket-commands) |
| `--migrate-listen <ADDR>` | Start as a migration destination. `host:port` binds TCP and accepts one connection, with no address check. A path that starts with `/` or ends in `.sock` is a Unix socket that the VMM connects to |
| `--no-track-dirty` | Turn off dirty-page tracking. It is on otherwise, and migration needs it |
| `--vcpu-locality <MODE>` | Experimental SmartOS rshyve placement. Omit for normal scheduling. See [vCPU locality](#vcpu-locality). |
| `--x2apic` | Experimental, off by default. Advertise x2APIC to the guest on SmartOS VMM interface 21 or newer. The guest selects the mode. Use the same setting on v16 migration peers. |
| `--invpcid` | Experimental, off by default. Require INVPCID on each SmartOS rshyve vCPU, including hot-add. Refuses unsupported hosts. Use the same option at both ends of migration (v16 or newer). |
| `--cpu-baseline <PROFILE>` | CPU feature mask: `host` (default) or `native`, `avx2` or `no-avx512`, `sse42` or `sse4.2` or `westmere` |
| `--migrate-protocols` | Print the migration stream versions that this build sends and accepts, one per line, newest first, then exit. It must be the only argument |

See [migration.md](migration.md).

### Platform

| Flag | Description |
|------|-------------|
| `--vtpm` | Add a TPM 2.0 (CRB at 0xFED40000, TPM2 ACPI table) |
| `--vtpm-state-dir <PATH>` | vTPM NV state. Default `/var/db/rshyve/<vm>/tpm` |
| `--hyperv` | Hyper-V Tier 1 enlightenments |
| `--tsc-freq-hz <HZ>` | Guest TSC frequency for the Hyper-V reference TSC. Default: the host frequency |

### Metadata agent

When the command line gives no `-l com2` backend, rshyve runs a SmartOS
metadata agent on COM2 ([mdata.md](mdata.md)).

| Flag | Description |
|------|-------------|
| `--mdata-nics <JSON>` | Network config, `sdc:nics` format |
| `--mdata-resolvers <JSON>` | DNS resolvers, for example `'["192.0.2.53"]'` |
| `--mdata-ssh-keys <KEYS>` | SSH authorized keys for root |
| `--mdata-root-pw-file <PATH>` | File that holds the root password |
| `--mdata-root-pw <PASS>` | Root password. Other processes can read it from the process arguments. Use `--mdata-root-pw-file` |

### Hotplug

| Flag | Description |
|------|-------------|
| `--hotplug` | Publish the ACPI hotplug interface: the GPE0 block, the PCI, CPU and memory register files, and their AML. Off by default |
| `-c cpus=N,maxcpus=M` | `M` CPU slots, of which `N` boot. CPU hot-add needs `M` more than `N`. `M` is at most 64 |
| `-o hotplug.maxmem=SIZE` | The guest address window for hot-added memory. Needs `--hotplug` and reservoir memory (`-S` or `-o memory.use_reservoir=true`) |
| `-o hotplug.memslot=SIZE` | Size of one memory slot. Default `128M`. It must divide `hotplug.maxmem`, and the window can have at most 8 slots |

Sizes use the `-m` grammar.

A hot-add runs `VM_ALLOC_MEMSEG` on a live VM, and that ioctl stops
every vCPU until it returns. With reservoir memory, one test measured
this stop at 233 to 270 ms per GiB added. Without reservoir memory, the
kernel also creates and zeroes every page while the vCPUs wait. That
work alone measured about 400 ms per GiB at VM create. So memory
hot-add needs reservoir memory. Size the host reservoir first, for
example `/usr/lib/rsrvrctl -c 512 -a <MiB>`.

illumos cannot remove a CPU or memory: it has no `vm_deactivate_cpu` and
no `VM_FREE_MEMSEG`. `cpu-remove` and `mem-remove` are always refused,
with that reason. Device removal is a request: the guest must run
`_EJ0`. A guest that never does leaves the slot in `remove-pending`.

A VM that hot-added anything cannot be a migration source. The
destination is built from the boot command line.

Example, a VM that can grow from 2 to 8 CPUs and add up to 4 GiB:

```bash
rshyve -H -S --hotplug \
  -c cpus=2,maxcpus=8 -m 2G \
  -o hotplug.maxmem=4G -o hotplug.memslot=512M \
  -s 0,hostbridge \
  -s 4,virtio-blk,/dev/zvol/rdsk/zones/$UUID/disk0 \
  -s 29:0,virtio-net-viona,net0 \
  -s 31,lpc \
  -l bootrom,/usr/share/bhyve/uefi-rom.bin \
  -l com1,stdio \
  --control-socket /var/run/rshyve/growable/control.sock \
  growable
```

That VM claims I/O ports `0xAFE0` (GPE0), `0xAE00` (PCI slots), `0xAF00`
(CPU slots) and `0x0A00` (memory slots). Without `--hotplug` it claims
none of them, and the ACPI tables do not change.

## PCI slot syntax

`[bus:]dev[:func],driver[,config...]`. Only bus 0 exists.

```
-s 4,nvme,/dev/zvol/rdsk/zones/disk0
-s 5,nvme,mantablock=/var/run/mantablock/<uuid>.sock,volume=<uuid>
-s 6,virtio-net-viona,net0,promiscphys
-s 0:5:0,passthru,/dev/ppt0
-s 30:0,fbuf,vga=off,unix=/var/run/rshyve/myvm/vnc.sock
-s 8,virtio-console,/var/run/rshyve/myvm/console.sock
-s 12,virtio-fs,/export/shared,tag=shared,ro
```

Add `bootindex=N` to a disk spec to set the firmware boot order
(rshyve).

### NVMe disk names

An NVMe controller reports the serial number, model and firmware
revision that C bhyve reports for the same slot. Its namespace has an
NGUID and no EUI-64, where C bhyve reports an EUI-64 alone. NVMe
requires an EUI-64 to be globally unique or 0h, and C bhyve's holds
only 16 bits of the VM name hashed with the address, so two
controllers of a VM, or two VMs, can share one. The NGUID holds 80
bits of the MD5 of the `-U` UUID and the controller's PCI address
whole, so no two controllers of a VM share one. The SUBNQN is also
derived from the `-U` UUID where C bhyve uses the VM name. The bhyve
brand passes the zone's UUID, which is the same on every host; the VM
name it passes, `SYSbhyve-<zone did>`, comes from a host-local
counter. Without `-U` the VM name is used. `eui64=` reports the given
EUI-64 and no NGUID, as C bhyve does.

A guest names its disks after these (illumos takes a disk's devid
from the NGUID, else the EUI-64; Linux's WWID prefers the NGUID too),
so a VM moved between C bhyve and this VMM sees its NVMe disks
renamed. So does a guest first started under an earlier build of
this VMM, which reported NVMe 1.0 with no EUI-64, the serial
`TRITON-NVME-<n>` and the model `Triton VMM NVMe Controller`: Linux's
`/dev/disk/by-id/nvme-*` names and illumos's devids change once.
Mounting by filesystem UUID or label is unaffected.

### NVMe on a MantaBlock volume

```
-s <slot>,nvme,mantablock=<socket>,volume=<uuid>[,allow-volatile][,spin-us=<n>][,ser=<serial>][,eui64=<n>]
```

When the first field after `nvme` is `mantablock=`, the namespace is a
MantaBlock volume and not a file. rshyve connects to the engine's Unix
socket at `<socket>` (an absolute path) and attaches `<uuid>`. A spec
whose first field is a path is the file disk it always was.

| Option | Meaning |
|--------|---------|
| `mantablock=<socket>` | Required, first. The engine's socket for the volume |
| `volume=<uuid>` | Required. The volume to attach |
| `allow-volatile` | Take an engine whose writes are not durable when they complete. For tests and measurement |
| `spin-us=<n>` | How long each queue's completion thread polls after its last completion before it sleeps, 0 to 10000 µs. Default 50. While I/O comes faster than this, the thread keeps one CPU busy; a sleep costs about 15 µs of latency on the next completion |
| `ser=<serial>` | The controller's serial number in place of `NVME-<slot>-<func>`, cut to 20 bytes and space-padded, as in C bhyve. Also taken after a file path |
| `eui64=<n>` | A namespace EUI-64, reported with no NGUID in place of the NGUID made from the VM UUID and address, as C bhyve reports it, read as C's `strtoull(n, NULL, 0)` reads it (`0x` hex, leading `0` octal) and reported most significant byte first, so `eui64=0x0102030405060708` reads back as `01:02:...:08`. C bhyve on x86 reports the bytes reversed. `0` is no value, as in C bhyve, and keeps the made NGUID. Also taken after a file path |

The namespace has 4 KiB logical blocks. It reports no volatile write
cache when the engine says every write is durable when it completes.
An engine that does not say so is refused at startup, unless
`allow-volatile` is given: the namespace then reports a volatile write
cache, and the guest sends flushes.

The grammar is strict: an unknown option, a repeated option or a
relative socket path is a startup error. A ring option after a file
path (`nvme,/disk,volume=...`) is an error too, so a misplaced option
cannot boot the guest on the file. If the engine cannot be reached or
refuses the volume, rshyve does not start.

A VM with such a disk cannot migrate yet, as a source or as a
destination.

## LPC device syntax

```
-l bootrom,/usr/share/bhyve/uefi-rom.bin             # UEFI ROM
-l bootrom,/opt/fw/BHYVE_UEFI_CODE.fd,/path/VARS.fd  # ROM and variable store
-l bootrom,uefi                                      # /usr/share/bhyve/uefi-rom.bin
-l bootrom,bios                                      # /usr/share/bhyve/uefi-csm-rom.bin
-l com1,stdio                                        # serial on stdout and stdin
-l com1,/dev/zconsole                                # serial on a character device
-l com2,socket,/path/to/socket                       # listen on a Unix socket; no mdata agent
```

A varfile cannot be used with `--migrate-listen`.
[firmware-edk2-bhyve.md](firmware-edk2-bhyve.md#use-with-rshyve) tells
how to manage variable stores.

## Control socket commands

With `--control-socket`, send one JSON object per line. Each request
gets one response. It is normally one JSON line with `success` and, on
failure, `error`. `metrics-prometheus` is the exception: it returns
Prometheus text on several lines.

```bash
echo '{"command":"status"}' | socat - UNIX-CONNECT:/var/run/rshyve/myvm/control.sock
```

| Command | Fields | Effect |
|---------|--------|--------|
| `status` | | VM state, name, vCPU count, memory, uptime |
| `pause`, `resume` | | Pause or resume the devices and the vCPUs |
| `shutdown` | optional `timeout_secs` | ACPI power button when running, refused when paused |
| `reset` | | Immediate reset of a running or paused VM |
| `stop` | | `VM_SUSPEND_HALT` |
| `metrics` | | Counters as JSON |
| `metrics-prometheus` | | Counters in Prometheus text format, on several lines |
| `migrate-source` | `target_addr`, optional `zfs_barrier` | Start a migration to a Unix socket path or a `host:port` |
| `migrate-dest` | `listen_addr`, optional `allow_cpu_feature_mismatch` | Take a migration into this paused VM, over TCP |
| `migrate-status` | | Migration phase and progress |
| `migrate-config` | | The configuration a destination needs |
| `device-list`, `device-add`, `device-remove` | `spec`, `id` | PCI hotplug |
| `cpu-list`, `cpu-add`, `cpu-remove` | `id` | CPU hotplug |
| `mem-list`, `mem-add`, `mem-remove` | `bytes` | Memory hotplug |

A successful `shutdown` reports `stopping`. While in that state,
`status` includes `shutdown_phase`. The value `guest` means the guest
can still run and answer the button. The value `suspend` means the VMM
is stopping the vCPUs. Other states omit the field.

By default the guest can take as long as it needs. Send
`{"command":"shutdown","timeout_secs":60}`
to force a halt if teardown has not begun within 60 seconds. The first
explicit timeout (a positive integer in seconds, up to 4294967295)
starts when accepted, even after an earlier untimed request. Repeating
the request leaves that deadline unchanged. Once the guest clears the
pending event, a new request can press the button again.
Resume a paused VM before requesting shutdown. Once shutdown starts,
`reset` is refused. Use `stop` to halt a guest that no longer responds.
See [stopping a VM](platform.md#stopping-a-vm) for escalation behavior.

`migrate-source` and `migrate-dest` refuse a
loopback address, the wildcard address and port 0.
[migration.md](migration.md#usage) has the migration
details.

### Hotplug commands

`device-add` takes the same `slot,driver[,config]` spec as `-s` and
returns the id that `device-remove` needs. `device-remove` asks the
guest. The device goes when the guest runs `_EJ0`, and `device-list`
shows `remove-pending` until then.

```bash
echo '{"command":"device-list"}' | socat - ...
echo '{"command":"device-add","spec":"5,virtio-blk,/dev/zvol/rdsk/zones/d1"}' | socat - ...
echo '{"command":"device-remove","id":"virtio-blk@5"}' | socat - ...

echo '{"command":"cpu-list"}' | socat - ...
echo '{"command":"cpu-add","id":2}' | socat - ...

# bytes, rounded up to a whole hotplug.memslot
echo '{"command":"mem-list"}' | socat - ...
echo '{"command":"mem-add","bytes":536870912}' | socat - ...
```

A request for an engine that the VM was not started with is refused,
with the missing flag. A hot-add needs a running VM: a paused or
migrating VM answers with its state.

## firehyve

firehyve is a microVM over the same crates, with a much smaller device
list. It uses the same flag grammar. A flag that would change the guest
is refused at startup. The items that the bhyve zone brand puts on
every zone are accepted, logged and not used, because a refusal would
stop an unmodified brand from starting the binary.

| Item | firehyve |
|------|----------|
| `--kernel` | Required. There is no UEFI. `-l bootrom,<rom>`, which `boot.c` adds to every zone, is logged and ignored |
| `-l com1` | `stdio`, or an absolute device path such as `/dev/zconsole`, served in both directions so `zlogin -C` works. Another backend falls back to stdio, with a warning |
| `-l com2` | COM2 is always present, transmit only, copied to stdout. A `com2` backend is logged and ignored. There is no metadata agent |
| `-s <slot>,<driver>` | `virtio-blk` (and `virtio-blk-pci`), `virtio-net-viona`, `virtio-rnd`, `virtio-console`, `virtio-fs` and `virtio-vsock` attach. `hostbridge` and `lpc` name what the chipset already made. `fbuf` and `xhci` are logged and not attached. `nvme`, `ahci-*`, `passthru` and unknown drivers are refused |
| `-s ...,bootindex=N` | Refused. A direct boot has no firmware boot order |
| `--migrate-listen`, `--control-socket`, `--invpcid`, `--x2apic`, `--vcpu-locality` | Refused |
| `--vtpm`, `--vtpm-state-dir`, `--hyperv`, `--tsc-freq-hz` | Refused |
| `--mdata-nics`, `--mdata-resolvers`, `--mdata-ssh-keys`, `--mdata-root-pw` | Refused. `--mdata-root-pw-file` is accepted and ignored |
| `--hotplug` | Accepted for CPU and memory hot-add, with the same `-c maxcpus=` and `-o hotplug.*` options. There is no PCI hot-add: the device set is fixed at boot. The commands arrive on the vsock `CONTROL` verb, so the VM also needs a `-s <slot>,virtio-vsock,<path>,cid=<n>` device |

| Privilege drop | Mandatory; `--priv-drop=false` is refused. Once every device is open the privilege sets are locked to `file_read` (plus `proc_clock_highres` when inherited) with the inheritable set cleared, and the process drops to `--run-as-uid`/`--run-as-gid`, default 8123:8123, a numeric id with no passwd entry. Before the drop, every listener socket is chowned to that identity when no other user can write any directory on its canonical path; elsewhere it stays root-owned. The run-as identity needs search on every directory of that path. One log line reports the sets and ids. `virtio-fs` is refused, because it opens host files for the life of the VM. A guest-initiated vsock connect to `<path>_<port>` is refused after the drop, because an AF_UNIX connect needs `file_write`; host-initiated connects still work. Give each VM its own run-as uid: listeners admit that uid, so two VMs that share one admit each other |

A guest reset ends the firehyve process with exit code 0. A poweroff
gives 1, a halt 2, a triple fault 3 and a guest fault 4.

Example:

```bash
firehyve -c 2 -m 512M \
  -s 4,virtio-blk,/dev/zvol/rdsk/zones/$UUID/disk0 \
  -l com1,stdio \
  --kernel /var/tmp/vmlinux --cmdline "console=ttyS0 root=/dev/vda" \
  guest
```

### firehyve CONTROL verb

firehyve has no control socket. It serves its commands on the
host socket of a `virtio-vsock` device. A peer that sends `CONNECT
<port>` joins a guest port. A peer that sends `CONTROL` talks to the VMM
and reaches no guest. One request per line, and one answer line: `OK
...` or `ERR <reason>`.

```
CONTROL
device-list                     -> OK 2 virtio-blk@4,0.4.0,present ...
cpu-list                        -> OK 4 0,present,boot 2,absent,hotplug ...
cpu-add 2                       -> OK 2,present
mem-list                        -> OK 1 boot,1073741824,present
mem-add 134217728               -> OK slot0,present
status                          -> OK 9 state,running uptime_ms,1234 cpus_online,2 ...
metrics                         -> OK 20 uptime_ms,1234 vcpus,2 total.exits,70 ... vcpu0.exits,40 ...
halt                            -> OK halt,requested
device-add 5,virtio-blk,/path   -> ERR device-add is not supported: ...
shutdown                        -> ERR shutdown is not supported: ...
```

Every answer is one line, at most 16 KiB. A list answer is `OK
<count>` followed by one field per record, and a record is its values
joined by commas, so a client splits on whitespace and then on commas.
No value carries a space or a comma. `status` and `metrics` answer
`key,value` records only. `metrics` gives the uptime, the vCPU count,
each exit bucket summed over every vCPU (`total.*`, hot-added vCPUs
included), then each vCPU's own buckets; the line at the 64-vCPU
ceiling fits the cap. `mem-add` takes BYTES on both transports, not
the `-m` size grammar. `halt` is the hard stop. `shutdown` is refused
by name: a microVM has no ACPI power button, so a graceful stop is the
guest agent's Shutdown frame over vsock, followed by `halt`.
`device-add` and `device-remove` are gone: the device set is fixed at
boot, and after the privilege lock the VMM could not open a new
backing file anyway.

The socket is the path in the device spec, for example
`-s 9,virtio-vsock,/var/run/firehyve/guest.sock,cid=3`. Two gates
stand in front of it: the socket is 0600, and it is owned by the
run-as identity when no other user can write any directory on its
canonical path (otherwise it stays root-owned). The VMM makes only the
socket's own directory, which must sit in one that exists; on a secure
path that directory stays root-owned with mode 0711. And the accept loop reads the peer's
credentials with `getpeerucred(3C)` and admits the VMM's own uid in
its own zone or uid 0 in the global zone. A global-zone peer connecting
through a path under the zone root is reported with zone id 0, so that
is the case the CN agent is, and it is the only peer that can reach a
path under the zone root. There is no token: after the lock it would
protect nothing the peer gate does not.

```bash
printf 'CONTROL\ncpu-add 2\n' \
  | socat - UNIX-CONNECT:/var/run/firehyve/guest.sock
```

## Example: the boot.c command line

This is the command line that `boot.c` builds for a typical SmartOS
bhyve zone:

```bash
rshyve -H -A \
  -U $UUID \
  -B "1,manufacturer=Joyent,product=SmartDC HVM,serial=$ZONENAME" \
  -c $VCPUS -m ${RAM}M \
  -s 0,hostbridge \
  -s 4:0,virtio-blk,/dev/zvol/rdsk/zones/$UUID/disk0 \
  -s 29:0,virtio-net-viona,net0 \
  -s 31,lpc \
  -l bootrom,/usr/share/bhyve/uefi-rom.bin \
  -l com1,/dev/zconsole \
  -l com2,socket,/tmp/vm.ttyb \
  SYSbhyve-$ZONENAME
```

### Kernel CPU counters on SmartOS

The LP64 layouts for `VM_STATS_IOC` and `VM_STAT_DESC` are checked in
`bhyve_api_sys` alongside their Rust definitions.

The control socket samples kernel counters on each metrics request, including
hot-added CPUs. The JSON field `kernel` maps decimal vCPU IDs to counters.
Prometheus uses `vmm_kernel_vcpu_<name>_total{vcpu="0"}`. Names are
`exits`, `migrations`, `invvpid_done`, `invvpid_saved`, `ipi_sent`,
`ipi_received`, `hlt`, `rdmsr` and `wrmsr`. Missing counters or failed
samples are omitted. A failed kernel read emits a warning limited to
one per minute per process. Only a complete descriptor lookup is cached,
and each request reads fresh values. Existing `vcpus` exit counts cover returns to userspace.
Kernel exits include events handled internally. Take two samples in the
same VM and divide each difference by the elapsed time. The migration
counter includes first entry and forced resets of the last CPU.

### vCPU locality

`--vcpu-locality observe` logs the home lgroups of guest RAM at startup.
Up to 4 GiB it samples every 2 MiB. Larger guests use at most 2,048
samples spread across all RAM regions, so the result estimates placement.
`mem` also gives each vCPU thread a weak preference for
the group containing a strict majority of samples, provided its CPU count
in the caller's processor set covers all configured slots. Otherwise the
scheduler chooses freely. A numeric lgroup ID skips the RAM scan, requests that group
and fails startup if there are too few visible CPUs. Thread-level affinity
errors are logged and leave scheduling to the OS.

This hint applies to boot and hot-added vCPUs. Device workers keep their
normal scheduling. Placement is local to each host and computed once
per start. RAM stays where the kernel put it. Compare `observe` with
`mem` on the same workload, recording throughput, p99 and the change in
kernel migrations per second. Use `plgrp PID` to verify actual homes.
