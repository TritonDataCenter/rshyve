# The rshyve zone brand

A SmartOS zone of brand `rshyve` runs one guest under `/usr/sbin/rshyve`.
The brand is one program, `rshyve-brand` (`bin/rshyve-brand`), plus three
XML files in `bin/rshyve-brand/brand/`.

## What is installed

| Path | Source |
|---|---|
| `/usr/lib/brand/rshyve/rshyve-brand` | `target/release/rshyve-brand` |
| `/usr/lib/brand/rshyve/init` | symlink to `rshyve-brand` |
| `/usr/lib/brand/rshyve/config.xml` | `brand/config.xml` |
| `/usr/lib/brand/rshyve/platform.xml` | `brand/platform.xml` |
| `/etc/zones/SYSrshyve.xml` | `brand/SYSrshyve.xml` |

`zoneadm` and `zoneadmd` run `rshyve-brand` in the global zone for
`install`, `attach`, `detach`, `uninstall`, `boot` and `statechange`.
The kernel runs `init` inside the zone, where it execs rshyve with the
program path and command line the boot hook left in
`/var/run/rshyve/argv`.

## Running another rshyve

The `rshyve-path` attr names the program init runs in place of
`/usr/sbin/rshyve`, as a path inside the zone. The file must be a
regular, executable file on a file system the zone has read-only, such
as a global zone directory the zone configuration mounts with `add fs`
and the `ro` option. A zone whose `rshyve-path` cannot be used does not
boot.

This is how a node takes a new rshyve without a new platform image:
keep the build in a global zone directory that each zone mounts
read-only and names in `rshyve-path`. Replace the file there and a zone
runs it from its next boot.

The choice is in the zone configuration, which only the global zone can
change, and is read at each zone boot. A guest reset does not reread it.

## Firmware

A zone with `bootrom` set to `uefi` boots rshyve's own UEFI firmware
when the platform image has it:

| Path | What |
|---|---|
| `/usr/share/rshyve/uefi-code.fd` | The code image, shared by every zone. |
| `/usr/share/rshyve/uefi-vars.fd` | An empty variable store. |
| `/var/db/rshyve/uefi-vars.fd`, in the zone | The zone's own variable store. |

The boot hook copies the empty store into a zone that has none. From
then on it holds what the guest's firmware writes, such as boot
entries, and is never replaced. It belongs with the vTPM state in the
same directory: a guest that seals a secret to the TPM needs both, so
keep and move them together.

rshyve does not live migrate a guest that has a variable store, so a zone
that boots this firmware cannot be live migrated.

On an image without those files, `uefi` means the bhyve brand's ROM,
`/usr/share/bhyve/uefi-rom.bin`, which keeps no variables and has no
TPM support. `bios` always means that brand's CSM ROM. The bhyve brand
does not use rshyve's firmware.

## Creating a zone

The caller creates the zonepath dataset and the guest's zvols, writes
the zone configuration, then runs:

```
zoneadm -z <zone> install -q <quota GiB> -U <uuid> -x nodataset
```

The install hook sets the dataset quota and creates `config/`,
`root/tmp/` and the zone's core dump dataset. There is no template
image.

## Zone configuration

`device` and `net` resources and their properties mean what they mean
to the `bhyve` brand, except that:

- A disk of model `ahci` is refused unless its `media` is `cdrom`.
- `virtio1` is not read.
- Of a `guest-block-size` such as `512/4096`, the guest gets only the
  first, logical size.
- PCI slots `0:0:0` and `0:1:0` belong to the chipset and cannot be a
  disk's `pci-slot`.

These `attr` resources are read at boot:

| attr | Meaning |
|---|---|
| `ram` | Guest memory in MiB. |
| `vcpus` | vCPU count, or `cpus=N,maxcpus=M`, as `rshyve -c` takes it. |
| `bootrom` | `uefi`, `bios`, a path to a ROM, or `<code>,<variable store>`. Default `bios`. See "Firmware". |
| `com1`, `com2` | Serial port backends. |
| `hostbridge` | Passed on as the `bhyve` brand does. rshyve has one host bridge and ignores the value. |
| `vnc-port` | `-1` leaves out the frame buffer and the tablet. |
| `vnc-password` | Base64 of the VNC password. rshyve reads it from a file in the zone, so it is not in the process arguments. |
| `hyperv` | `true` adds `--hyperv`. For Windows guests. |
| `vtpm` | `true` adds a TPM 2.0. Its state is kept in the zone under `/var/db/rshyve/tpm`. |
| `cpu-baseline` | `host`, `avx2` or `sse42`, as `--cpu-baseline` takes it. |
| `reservoir` | `true` takes guest memory from the VMM reservoir. |
| `rshyve-path` | The rshyve to run, as the zone sees it. See above. |
| `bhyve-extra-opts` | Further rshyve arguments, split on blanks. |

The boot hook parses the finished command line with rshyve's own
argument parser and fails the boot if that refuses it. It does not do so
when `rshyve-path` is set: that rshyve may take arguments the platform's
does not. It does not catch every bad value: errors in the options of one
device, for example, appear only when rshyve starts, in the zone's
`platform.log`.

A VNIC that already exists in the zone is left as it is. Otherwise the
state change hook creates it over the link that `global-nic` names (a
NIC tag, a physical link, an etherstub, a proteus port, or an overlay
rule as `<tag>/<id>`) and sets its anti-spoofing link properties.

The brand does not derive a `zone.cpu-baseline` rctl from the CPU cap.
Set that rctl in the zone configuration if bursting should be tracked.

## Trying a build without a new platform image

On a host that already has `/usr/sbin/rshyve`, put the four files of
`/usr/lib/brand/rshyve` in a directory and mount it over the brand
directory with `mount -F lofs`. Hooks then run the new program. The
zone does not see that mount, so for such a test point `<initname>` in
the copied `config.xml` at a copy of the program inside the zone root
whose file name is `init`.

## Moving a zone from the bhyve brand

A zone of brand `bhyve` can be moved to `rshyve` and back. The guest's
disks, NICs and addresses do not change, and neither do their PCI slots.
The LPC bridge moves from slot 31 to slot 1. The guest must be
stopped, and `zonecfg` will not change the brand of an installed zone,
so the zone is detached for the change.

Before you start:

- The node needs `/usr/lib/brand/rshyve/rshyve-brand`, and a `vmadm` or
  Triton Cloud agent that knows the `rshyve` brand.
- No disk may have model `ahci` unless its media is `cdrom`.
- Snapshot the zone if you want to return the guest's disks to this
  point: `zfs snapshot -r zones/<uuid>@pre-rshyve`.

To move it:

```
zonecfg -z <uuid> export > /var/tmp/<uuid>.zonecfg    # keep the old config
zonecfg -z <uuid> info attr name=bhyve-extra-opts     # note the value

# stop the guest (tritonctl instance stop, or vmadm stop <uuid>)

zoneadm -z <uuid> detach
zonecfg -z <uuid> "set brand=rshyve"
zoneadm -z <uuid> attach

# start the guest (tritonctl instance start, or vmadm start <uuid>)
```

Between `set brand` and `attach`, on a zone the Triton Cloud agent
made, change `bhyve-extra-opts`: put `--control-socket /tmp/rs.sock` in
place of `-o migrate.export=true`, and take out `-S` if it is there. For
bhyve that wires guest memory, which rshyve always does; for rshyve it
asks for reservoir memory. Leave every other part of the value as it is.

```
zonecfg -z <uuid> 'select attr name=bhyve-extra-opts; set value="<new value>"; end'
```

rshyve ignores `-o` keys it does not know, so a zone made with `vmadm`
alone needs no change to that attr.

Check the result:

```
zoneadm -z <uuid> list -p            # ...:running:...:rshyve:...
vmadm list uuid=<uuid>               # TYPE is RHYV
pgrep -z <uuid> -x rshyve
```

If the platform image has rshyve's firmware (see "Firmware"), a
`bootrom=uefi` zone gets it and a new variable store on its first boot
under `rshyve`. The bhyve brand's ROM kept no variables, so nothing is
lost.

To move it back, stop the guest and do the same with `set
brand=bhyve` and the old `bhyve-extra-opts` value (keep a `-s ...` part
the agent added). The bhyve brand's
attach prints two messages about the `cores` dataset that can be
ignored. The variable store stays in the zone and is not used.

Not covered by this: zones with MantaBlock disks, which already run
rshyve through `/bhyve.zone` and need `rshyve-path` set in its place.
