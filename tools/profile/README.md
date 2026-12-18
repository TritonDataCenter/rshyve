# Boot-path profiling

DTrace harness that measures the boot cost of a VMM. The scripts attach
to the kernel probe `sdt:vmm::vmm-vexit`, so they need the global zone
and the `dtrace_kernel` privilege. A non-global zone cannot see the
probe, even as root. `run.sh` checks for the probe and stops if it is
missing, so an empty exit count is never read as a fast boot.

    export VMM_PROFILE_BIN=/path/to/target/release/firehyve
    tools/profile/run.sh -d 10 -o /var/tmp/pvh -- \
        -c 1 -m 512M --kernel /var/tmp/vmlinux \
        --initrd /var/tmp/initramfs.cpio \
        --cmdline "console=ttyS0 earlyprintk=serial" \
        -s 4,virtio-rnd -l com1,stdio bench

## Method

To compare the two direct-boot paths, run the command twice with the
same VM (1 vCPU, 512 MiB, virtio-rnd, COM1 on stdio, one initramfs) and
change only `--kernel`: a bzImage, then a PVH ELF. No flag selects the
protocol. The VMM reads it from the file and logs it as `protocol` on
the `kernel validated` line of `vmm.log`, so a run that profiled the
wrong path is visible.

| Number | Source in the output directory |
|---|---|
| VM exits | `profile.out`, the `--- VM exits ---` block |
| Off-CPU time | `profile.out`, the `--- off-CPU time (ns) ---` block |
| Top user stack | `top.txt`, first line |
| Guest boot time | `guest.log`, the kernel's own `[ nn.nnnnnn]` stamps |

Compare a result only with a later run on the same host.

## Scripts

- `profile.d`: VM-exit counts, 997 Hz user and kernel stacks, off-CPU time
- `vmexit.d`: VM-exit counts only
- `sample.d`: stack sampling only, for flame graphs
- `collapse.awk`: DTrace `%k` output to Brendan Gregg collapsed format
- `top-stacks.awk`: the top N collapsed stacks, with percentages

## Four-vCPU TLB shootdown test

Build a small Linux initramfs on a machine with Rust, the
`x86_64-unknown-linux-musl` target and cpio. From the repository root run

    work=$(mktemp -d)
    rustc --edition 2021 --test tools/profile/cpu-guest.rs -o "$work/test"
    "$work/test"
    rustc --edition 2021 -O -C panic=abort -C linker=rust-lld \
        --target x86_64-unknown-linux-musl tools/profile/cpu-guest.rs \
        -o "$work/init"
    (cd "$work" && echo init | cpio -o -H newc > cpu.cpio)

Copy `cpu.cpio` to a private directory on the SmartOS lab host alongside
a direct-boot Linux SMP kernel with serial console and initramfs support.
Use a unique VM name and socket in that directory. Run the following
from there with rshyve in PATH.

    vm=cpu-$(uuid -v4 | cut -c1-12)
    rshyve -m 512M -c 4 -s 4,virtio-rnd -l com1,stdio \
        --kernel "$PWD/linux" --initrd "$PWD/cpu.cpio" \
        --cmdline "console=ttyS0 panic=-1" --control-socket "$PWD/$vm.sock" \
        --vcpu-locality observe "$vm" >"$vm.log" 2>&1 </dev/null &
    pid=$!
    tail -f "$vm.log"

After `CPUTEST done`, interrupt tail and stop the guest. PID 1 waits
so the final counters remain available.

    echo '{"command":"metrics"}' | socat - UNIX-CONNECT:"$PWD/$vm.sock"
    echo '{"command":"stop"}' | socat - UNIX-CONNECT:"$PWD/$vm.sock"
    wait "$pid"

Each operation changes a 4 KiB page to read-only, restores write access
and writes a byte. Three other threads keep the same address space busy.
Check all four CPUID lines and four 1.2-second rounds per boot. Average
the four rates per boot and retain individual p99 values. Alternate the
order of `observe` and `mem` across pairs. Check the RAM sample counts and
requested and actual vCPU homes in the log. For a separate INVPCID trial,
hold placement constant and toggle only `--invpcid`. CPUID reports what
Linux can use. This workload measures the cost of changing protections
and cannot establish which invalidation instructions Linux executed.

### Native CPU checks

The guest starts timing after all three worker threads reach a barrier.
Check for `CPUTEST ready workers=3` before the first round. For a diskless
smoke test on a SmartOS lab node, copy `cpu-smoke.sh` alongside the
fixtures above. Use a short, private working directory and a kernel with
CPU hotplug support. The script requires Bash, json, socat and uuid.

    bash cpu-smoke.sh ./rshyve ./linux ./cpu.cpio
    bash cpu-smoke.sh ./rshyve ./linux ./cpu.cpio --invpcid

On VMM interface 21 or newer, repeat with `--x2apic`. Each run checks
CPUID on the four boot CPUs, the canonical migration baseline and both
metrics formats after adding vCPU 5. The guest does not need to online
the added CPU. The script stops its VM and leaves logs in a unique
directory. Use the separate four-vCPU runs above for performance comparisons.
