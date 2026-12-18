# Testing rshyve and firehyve on SmartOS

Use this checklist for a feature branch. Start with the build and both Linux
guest checks. Measure performance only after correctness passes. Keep host
addresses, keys, guest images, transcripts and site-specific scripts outside
the repository and PR. [General testing](docs/testing.md) covers local tests,
manual boot and other devices.

## Build an identifiable pair

Fetch the base and feature refs. Record their full object IDs. Use the same
toolchain, build flags and guest images for both. On an illumos builder with
the [build prerequisites](docs/testing.md#build), use a **fresh checkout per
revision**. Run these commands in each checkout, with Bash.

```bash
set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/tools/bin:/opt/local/bin:$PATH"
git submodule update --init third_party/libtpms
test -z "$(git status --porcelain --ignore-submodules=none)"
git rev-parse HEAD
git submodule status third_party/libtpms
rustc -V
cargo -V
eval "$(tools/build-stamp.sh)"
cargo build --locked --release -j 10 -p rshyve -p firehyve
tools/check-needed.sh target/release/{rshyve,firehyve}
for binary in target/release/{rshyve,firehyve}; do
    "$binary" --version
    digest -a sha256 "$binary"
done
cargo test --locked --release -j 10 -p vmm_storage --lib nvme
```

Run `cargo test --workspace --locked --no-fail-fast -j 10` on the feature
revision as well. Record the exit status and totals, including ignored tests.
Run `cargo audit` separately and keep existing exceptions visible.

For a builder without Git access, export each revision from a trusted
checkout. The root archive omits the contents of the submodule. The following
commands prepare one revision locally, with `rev` set to its full commit ID.

```bash
set -euo pipefail
stage=$(mktemp -d)
git archive "$rev" | tar xf - -C "$stage"
tpm=$(git rev-parse "${rev}:third_party/libtpms")
git -C third_party/libtpms archive "$tpm" | tar xf - -C "$stage/third_party/libtpms"
source tools/build-rev.sh
build_stamp_exports "$PWD" "$rev" > "$stage/stamp.env"
```

Transfer only that tree to a new, empty directory on the builder. Source
`./stamp.env` there instead of running the Git and stamp commands above.
Never reuse a target directory across source copies with preserved timestamps.

Copy just the two release binaries per revision into separate directories on
the test node. Compare SHA-256 and `--version` on both machines. Stop on a
mismatch, a dirty stamp or an unstamped executable. Leave installed VMMs
alone. Record `uname -a`, UTC start time and a unique run ID.

## Boot firehyve

Use a private staging directory and a unique VM name for each run. Check that
the name is absent from `/dev/vmm` first. The runner cleans up that exact name.
The test node needs `socat`. The staging machine needs the Rust musl target,
cpio, Python 3 and rsync. Set `VMM_FIREHYVE_HOST`, `VMM_FIREHYVE_KEY`,
`VMM_FIREHYVE_DIR` and `VMM_FIREHYVE_BIN` in the local environment. The
last variable points to the local copy of the illumos executable.

Use a Linux kernel with RNG and vsock. To build one with
Docker and stage the fixture from the repository root, run

```bash
(cd kernel && KERNEL_EXTRA_CONFIG="rng.config vsock.config" \
    KERNEL_OUT_SUFFIX=-guest ./build.sh)
export VMM_FIREHYVE_KERNEL_SRC="$PWD/kernel/vmlinux-fastboot-guest"
rustup target add x86_64-unknown-linux-musl
tools/virtiofs-stage.sh
```

On the node, in that staging directory, run

```bash
export VMM_FIREHYVE_VM="fh-$(uuid -v4 | cut -c1-12)"
test ! -e "/dev/vmm/$VMM_FIREHYVE_VM" || exit 1
bash virtiofs-run.sh devices || exit 1
test ! -e "/dev/vmm/$VMM_FIREHYVE_VM"
```

Require `VFSTEST: DONE pass=4 fail=0 result=OK`, the host echo transcript
and `VIRTIOFS-TEST: PASS`. Save `run-devices.log` before reusing a directory.
The four checks cover RNG binding, RNG data, refusal of guest-initiated
vsock connects and host-initiated echo. The runner stops the VM after the
verdict, so check guest-initiated shutdown separately.

The privilege lock is mandatory. It rejects virtio-fs at startup even
with read-only shares. The old default share tests cannot boot this VMM.

## Check ACPI shutdown

Use a disposable UEFI Linux guest with a private boot disk, a fresh
marker and a different log for each boot.

1. Check that Linux sees the ACPI power button and the guest is set
   to power off on a press. Start a service whose stop hook writes the
   run ID to disk and syncs it. Save a checksum of a separate synced
   payload. Keep verified fio writes active in a disposable file.
2. Run `vmadm stop "$uuid"` without a control socket. Repeat on a fresh
   boot with `--control-socket` and send `{"command":"shutdown"}`.
   Confirm the guest runs the hook and enters S5 without escalation.
   Boot the same disk after each stop and check the marker and checksum.
3. Configure the guest to ignore the button. Send two SIGTERMs to the
   verified VMM PID a few seconds apart and an untimed socket `shutdown`.
   After 35 seconds check that the same process is alive, the socket
   reports `stopping` with `shutdown_phase` set to `guest` and the log
   shows no forced halt. Check that `reset` is refused and the same VM
   is still running. Send `stop` and verify prompt exit. On another boot,
   run `vmadm stop "$uuid" -t 40` and check that the guest outlasts
   30 seconds and `vmadm` enforces its timeout. Verify the VM instance
   and process are gone.
4. With the button still ignored, send an untimed `shutdown`, then
   `{"command":"shutdown","timeout_secs":5}`. Repeat with 30 seconds
   after two seconds. Expect a single forced halt about five seconds
   after the first timed request. Check for the timeout warning and
   `VM shutdown complete`. A zone halt on the external `vmadm` timeout
   can bypass that cleanup. Record which component forced the stop.
5. Restore normal guest button handling. Pause the VM and request
   `shutdown` with a two-second timeout. Check for an error naming
   `resume` and `stop` and confirm it remains paused past the timeout.
   Send SIGTERM, confirm the pause holds, then resume and check for
   the shutdown hook and S5 without sending another request.
6. On a fresh boot, request socket shutdown as soon as the socket
   responds, before Linux registers the button. Confirm the VMM logs
   the request. If boot continues, wait for the guest service and fio,
   then send SIGTERM to the verified VMM PID. Check for the shutdown
   hook and S5. Repeat with SIGTERM first and socket shutdown second.

### Qualify other guest operating systems

Repeat the managed and socket shutdown tests on each guest OS. Record
the OS version, image and power-button policy before changing settings.
Use a separate disposable I/O file and verify the synced payload and
shutdown marker after every clean poweroff.

- **Windows Server** — Run DiskSpd during shutdown. Check the System
  event log for orderly shutdown, unexpected power loss and storage
  resets. Confirm the default power-button action for the image.
- **illumos** — Check the guest's power-button handling and service
  shutdown logs. Run verified fio writes and use an SMF stop method
  to record the marker. Confirm the guest entered S5 in the VMM log.

## Install from an ISO and exercise AHCI disks

Run `cargo test --locked --release -p vmm_storage --lib ahci` first.
The controller tests include writes across pause and durable flush,
write-cache changes, read-only media and reset during DMA.

Use a disposable UEFI VM. Verify the running executable's SHA-256 via
`/proc/<pid>/object/a.out`. Some older rshyve brand launchers reject
`model=ahci` before exec. To test the VMM in isolation, use the bhyve
brand with a private copy of rshyve at `/bhyve.zone` inside the test
zone. Check the generated arguments and record which launcher ran.

### Install and cold boot

1. Verify the installer ISO checksum. Attach it as a read-only CD-ROM
   and give the VM a single blank 4 GiB zvol on a separate controller.
   The equivalent arguments are

   ```text
   -s 3,ahci-cd,/scratch/extended.iso,bootindex=1
   -s 4,ahci-hd,/dev/zvol/rdsk/<scratch>/install,bootindex=2
   ```

2. Boot Alpine Extended x86_64 with UEFI. The Extended image includes
   the offline installation packages. Verify the target's PCI address,
   capacity and lack of mounted filesystems. **Installation erases the
   target.** Only if this is the disposable disk at `/dev/sda`, run
   `KERNELOPTS='console=tty0 console=ttyS0,115200' setup-disk -m sys -s 0 /dev/sda`.
3. Mount the installed root, write a random file there, record its
   SHA-256 outside the VM, sync, unmount and power off. Remove the CD
   and cold boot from the disk alone. Check the UEFI boot entry,
   writable root mount and checksum.

### Cross-check C bhyve and rshyve

Use a clone of a prepared Linux boot disk at slot 4. Attach a 512 MiB
scratch zvol at slot 8, a 640 MiB raw file at slot 10 and a seed ISO
at slot 3. Keep paths and PCI slots identical across VMMs. Resolve each
guest disk by PCI path and size on every boot. Linux can swap the names.
Stop if either data disk has partitions, signatures or mounts on first use.

1. In C bhyve, save the model, serial and capacity of all three disks.
   Write the same random 8 MiB marker to a file on root and the start of
   each disposable data disk. Sync and power off.
2. Boot rshyve. Compare the identities, marker bytes and ISO checksum.
   Run the following on **each verified scratch disk**. Save the digest
   per PCI slot outside the guest.

   ```bash
   set -euo pipefail
   fio --name=ahci --filename="${disk:?}" --direct=1 --ioengine=io_uring \
       --iodepth=16 --rw=write --bs=128k --size=96M --offset=16M \
       --verify=crc32c --do_verify=1 --end_fsync=1
   dd if=/dev/urandom of="$disk" bs=4M count=1 seek=30 conv=fsync
   dd if="$disk" bs=1M skip=16 count=108 status=none | sha256sum
   ```

3. On each verified data disk, exercise Linux libata resets during I/O.
   Run as root in the guest. Confirm ten link resets on the selected
   port in the kernel log, no I/O errors, successful fio exit and
   unchanged digests. A scan alone does not prove a reset occurred.

   ```bash
   set -euo pipefail
   dev=$(basename "$(readlink -f "${disk:?}")")
   addr=$(basename "$(readlink -f "/sys/block/$dev/device")")
   host=/sys/class/scsi_host/host${addr%%:*}
   [[ $(cat "$host/proc_name") == ahci ]]
   fio --name=reset --filename="$disk" --direct=1 --ioengine=io_uring \
       --iodepth=16 --rw=randwrite --bs=4k --size=128M --offset=160M \
       --verify=crc32c --verify_backlog=256 --verify_fatal=1 \
       --end_fsync=1 --loops=12 &
   job=$!
   sleep 0.3
   for i in {1..10}; do
       kill -0 "$job"
       echo '- - -' > "$host/scan"
       kill -0 "$job"
   done
   wait "$job"
   ```

4. Cold boot both VMMs in turn. Recheck the markers and saved digests.
   For performance comparisons, set each zone CPU cap before boot and
   verify the effective value with kstat during I/O. Record the guest
   queue depth. Compare C bhyve at its default and at depth one with
   rshyve's non-queued port. Use the same prefilled region, direct
   io_uring, one job, depth 16, 4 KiB random I/O, 70% reads and a
   fixed seed for each run. Record IOPS and p99 write latency.

## Exercise rshyve NVMe under load

Use the lab's pre-provisioned, offline Linux guest harness. Do not rerun its
setup script. Reserve the harness, check for other benchmark zones by alias,
and use a private clone of the prepared boot disk plus private input, output,
seed and scratch zvols. Copy the seed contents. Use a fresh run directory,
with the runner's work directory and zvol parent both pointing at this run.
Use a read-only LOFS mount of the selected binary directory at `/rt` and
set the zone's `rshyve-path` to `/rt/rshyve`. Check the running process's
`/proc/<pid>/object/a.out` digest against the staged binary.

| PCI slot | Guest device | Purpose |
| --- | --- | --- |
| 4 | virtio-blk | Prepared UEFI Linux boot disk with fio and systemd |
| 5 | virtio-blk | Input tar, extracted to `/root/in` |
| 6 | virtio-blk | Output tar of `/root/out` |
| 7 | virtio-blk | NoCloud seed with per-boot runner |
| 8 | NVMe | **Disposable 8 GiB disk, overwritten in full** |

Use four vCPUs, 8 GiB RAM and no NIC. The per-boot script prints
`NVB_BEGIN`, runs `bash /root/in/run.sh`, records its status in
`/root/out/rc`, writes the output tar, syncs and prints `NVB_END`.
The shutdown test ends the VM before that last step.

From the checkout, prepare the two input archives outside the tree.

```bash
set -euo pipefail
payload=$(mktemp -d)
cp tools/nvme-guest-test.sh "$payload/run.sh"
for test in verify shutdown; do
    mode=erase-nvme-scratch
    if [[ $test = shutdown ]]; then mode=shutdown; fi
    echo "$mode" > "$payload/mode"
    COPYFILE_DISABLE=1 tar --format ustar -cf "$payload/$test.tar" \
        -C "$payload" run.sh mode
done
echo "$payload"
```

### Run the checks

On the node, copy the payloads into the private run directory. Use a unique
tag per boot. For the normal verify payload, invoke the lab runner from that
directory. Set `RSHYVE_DIR` to the absolute directory containing the selected
binary. Verify the runner uses the private zvol paths **before** starting it.

```bash
export RSHYVE_DIR="$PWD/$candidate"
bash nvb_run.sh rshyve nvme "$tag-verify" verify.tar 300
```

The guest script refuses the wrong controller, size, partition layout, mounts
or holders. Confirm separately that the disk is disposable. Expect these
results in the tag's output directory.

1. `random.json` and `sequential.json` show successful CRC32C write and
   read-back. The four random jobs have separate 512 MiB ranges. The 1 MiB
   sequential job covers the whole disk. fio 3.39 can prefix the random
   job's JSON with a multi-writer warning. Preserve the raw output, confirm
   the 512 MiB offset increment, then parse from the first opening brace.
   Require both read and write totals of 2 GiB random and 8 GiB sequential.
2. Ten resets, two seconds apart, overlap 4 KiB reads and a rate-limited
   verifying writer on disjoint ranges. Require both jobs to finish without
   errors and the controller to return live. Check `reset.log` for timeouts,
   aborts, fatal states and I/O errors before interpreting any detach noise.
3. Each of ten driver unbinds starts after reads progress. The detached
   reader may fail when the namespace disappears. Its five-second runtime
   bounds the usual wait when it keeps running. Each bind must bring the
   disk back live and pass a fresh 64 MiB verification. Require ten
   `rebind N verified` lines and check all ten `rebind-N.json` files.
4. Require `NVB_END rc=0`, `out/rc` equal to zero and no unexpected errors in
   `dmesg.log`, `console.log` or `platform.log`. A host timeout, missing archive,
   panic, device fence or fatal error is a failed run. Do not count partial
   cycles as a pass.

Boot `shutdown.tar` separately with a fresh tag. The original lab runner
waits for `NVB_END` and calls `zoneadm halt`, which cannot prove poweroff.
In the private runner, replace its completion loop for this payload with
the following check. Here `U` is the test zone UUID, `C` its console log and
`msgs` the runner's log decoder. Skip output extraction for this payload.

```bash
ok=no
for i in $(seq 1 90); do
    if [[ $(zoneadm -z "$U" list -p | cut -d: -f3) == installed ]]; then
        msgs "$C" | grep -Eq 'NVB_SHUTDOWN reads=[1-9][0-9]*' && ok=yes
        break
    fi
    sleep 1
done
```

Require `ok=yes` and a clean poweroff in the logs **before** cleanup.
A forced halt on timeout is cleanup only. Save the logs before uninstalling
the test zone. Check that its exact UUID has no remaining zone or dataset.

### Performance and follow-up coverage

For a short session, prioritize one complete correctness pass and shutdown.
If time permits, repeat with `primarycache=metadata` on the private data
zvol. Record the original value **and source** and restore them on every exit.
Metadata-only caching still caches metadata. It does not disable drive caches.

For a full comparison, run candidate NVMe, base NVMe, candidate virtio-blk
and C bhyve virtio-blk, then reverse the order. Repeat for both cache modes.
Keep the guest, disk preparation, CPU count and RAM identical. Use direct
io_uring, warm the disk, then run two 15-second samples per workload after
a two-second ramp. Check every fio JSON job's error field before using its
numbers. Retain per-run IOPS, MiB/s, p99 completion latency and host counters.

| Workload | Jobs × depth |
| --- | --- |
| 4 KiB random reads and writes, separately | 4 × 32 and 1 × 1 |
| 4 KiB mixed random I/O | 4 × 8 |
| 1 MiB sequential reads and writes, separately | 1 × 16 |

Report the commits, hashes, run tags, guest kernel, test counts, timeouts,
retries and untested cases. Repeat apparent regressions on a shared host
before drawing conclusions. Migration, Windows and alternative storage
backends require their own fixtures and test windows.

Remove only the disposable volumes and boot clone created for this run.
Verify the original disks and cache properties are unchanged. Never sweep
unrelated zones or kernel VM instances by wildcard.

## Verify guest TRIM on SmartOS

Use the offline Linux harness above with fresh private disks. Keep slots
4 through 7 for the harness. **The fill stage formats slots 8 through 11.**
Use this exact scratch layout, with no partitions, mounts or holders.
The last two disks are unformatted controls.

| PCI slot (decimal) | Size (MiB) | Model | Backing |
| --- | ---: | --- | --- |
| 8 | 512 | virtio-blk | sparse zvol |
| 9 | 576 | NVMe | sparse zvol |
| 10 | 640 | virtio-blk | sparse ZFS file |
| 11 | 704 | NVMe | sparse ZFS file |
| 12 | 768 | virtio-blk | sparse ZFS file with `nodelete` |
| 13 | 832 | NVMe | sparse ZFS file with `nodelete` |

Create d8 and d9 with `zfs create -s -b 8K -V <size>M` under a private
dataset. Pass the raw character devices to the zone. Create d10 through
d13 with `mkfile -n <size>m` in a dedicated ZFS directory and mount it
read-write at `/scratch` in the test zone. Set the zone's
`bhyve-extra-opts` to the following single line.

```text
-s 10,virtio-blk,/scratch/d10 -s 11,nvme,/scratch/d11 -s 12,virtio-blk,/scratch/d12,nodelete -s 13,nvme,/scratch/d13,nodelete
```

Use a Linux guest with fio, e2fsprogs, util-linux and coreutils. From
the checkout, make a separate input archive for each boot.

```bash
set -euo pipefail
payload=$(mktemp -d)
cp tools/trim-guest-test.sh "$payload/run.sh"
for mode in fill-empty-trim-scratch trim verify stress; do
    echo "$mode" > "$payload/mode"
    COPYFILE_DISABLE=1 tar --format ustar -cf "$payload/$mode.tar" \
        -C "$payload" run.sh mode
done
```

Boot once per archive in that order, retaining all six scratch disks.
After each stage require `NVB_END`, a zero guest return code and the
expected VMM digest. Save the output directory for each boot. Inspect
`run.log` and `dmesg.log` for errors. Slots 8 through 11 must report
an 8 MiB discard limit (8388608 bytes) and both controls must report
zero. On Linux with NVMe command-set Identify support, also check
`queue/max_discard_segments` under each active disk in `/sys/class/block`.
Expect eight segments. The NVMe controller page (Identify CNS 06h, CSI
0) reports DMRL 8, DMRSL 16384 and DMSL 131072 for a 512-byte LBA.
For 4096-byte LBAs expect 8, 2048 and 16384. Run the controller tests
to check the exact boundary and rejection of the entire command if
any range exceeds the limit.

```sh
cargo test --locked -p vmm_storage --lib nvme::tests::zeroing
```

1. The fill stage uses ext4 with discard disabled, writes and verifies a
   256 MiB fio file with CRC32C, and records SHA-256 for two other files
   per disk. Check every fio log for `err= 0`. Record host allocation.
2. The trim stage verifies the survivors, deletes the fio file, syncs,
   runs `fstrim`, syncs again and checks both survivors. Measure again.
3. The verify stage checks that the deleted file is absent and validates
   the survivors after a fresh boot. Compare the eight SHA-256 values
   from each boot against those saved on the host after fill.
4. The stress stage frees a fresh 16 MiB file ten times per disk while
   fio writes and verifies a separate file. Require successful pressure
   jobs, positive `trims_during_fio`, and unchanged checksums. Compare
   `trim_us` per slot between builds, using fresh disks for each run.
   The timings include the guest command overhead. Check for an 8 MiB
   discard limit on virtio disks in the candidate.

For host measurements, set `P` to the private dataset and `D` to the
host directory containing d10 through d13. Wait for ZFS accounting to
settle and repeat until readings are stable.

```sh
zfs list -Hp -o name,usedbydataset,usedbysnapshots,refreservation,volblocksize "$P/d8" "$P/d9"
du -k "$D/d10" "$D/d11" "$D/d12" "$D/d13"
```

The zvol values are bytes and `du -k` reports KiB. Expect roughly
256 MiB released on each active disk. Metadata and partially occupied
ZFS blocks affect the exact result. Require stable controls and a drop
on **each** active backing store. Guest `fstrim` counts include space
that was already free. Snapshots can retain blocks and reservations
can hide changes in pool availability. Use fresh disks without either.

The in-flight virtio pause and reset tests require the illumos ZFS
file discard path. CI checks that both names appear in the illumos
test inventory via `tools/test-parity.expected`. To run them, set
`TMPDIR` to a writable ZFS directory on illumos and require two passes.

```sh
cargo test --locked -p vmm_virtio --lib discard_in_flight -- --ignored
```

After saving results, remove the test zone, private clone and scratch
storage. Check that no test VM or zone remains.

## Measure foreground I/O during discard

Use the isolated TRIM fixture above with fresh, unmounted scratch zvols
in slots 8 and 9. This test overwrites their contents. Use four vCPUs
and run each disk separately with the zone CPU cap set to 200 and 300.
Check the effective cap and the running VMM digest for each boot.

- Prewrite the first 128 MiB. Run fio there with direct io_uring, one
  job at depth 16, 4 KiB random I/O and 70% reads. Keep the seed fixed.
- Compare foreground alone with eight background writers on the same
  disk. Give each writer a separate 8 MiB region starting at 256 MiB.
  Each writes 8 KiB at its own start every 4 ms. Compare writes alone,
  writes followed by an 8 KiB discard, and writes followed by an 8 MiB
  discard. The larger range is sparse. Both cases free the same amount
  of freshly written data. Count completed cycles to check the load.
- Run the workloads in both orders. Record per-run IOPS, read and write
  p99 completion latencies, and zone CPU from the change in user and
  system CPU time over each steady interval. Check fio errors and
  verify a checksum outside both regions before accepting results.

The write-only control isolates the added cost of discard. These
measurements include guest scheduling and backend work. They cannot
attribute a latency change to admission accounting alone.
