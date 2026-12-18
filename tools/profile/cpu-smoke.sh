#!/usr/bin/env bash
# Exercise the CPU options in a diskless SmartOS VM. Run from a private
# lab directory with a Linux PVH kernel and the cpu-guest initramfs.
set -euo pipefail
umask 077

if (( $# < 3 )); then
    echo "usage: $0 rshyve kernel cpu.cpio [--invpcid] [--x2apic]" >&2
    exit 2
fi
bin=$1 kernel=$2 initrd=$3
shift 3
invpcid=0 x2apic=0
for arg in "$@"; do
    case $arg in
        --invpcid) invpcid=1 ;;
        --x2apic) x2apic=1 ;;
        *) echo "unknown flag $arg" >&2; exit 2 ;;
    esac
done
for tool in json socat uuid; do command -v "$tool" >/dev/null; done
id=$(uuid -v4)
vm=cpuf-${id:0:12}
[[ ! -e /dev/vmm/$vm ]]
dir=$PWD/$vm
mkdir "$dir"
sock=$dir/control.sock
log=$dir/console.log
echo "Test logs in $dir"

request() {
    printf '%s\n' "$1" | socat -T3 - "UNIX-CONNECT:$sock"
}
cleanup() {
    if kill -0 "$pid" 2>/dev/null; then
        request '{"command":"stop"}' >/dev/null || true
        for _ in {1..30}; do
            kill -0 "$pid" 2>/dev/null || break
            sleep 0.1
        done
        kill -TERM "$pid" 2>/dev/null || true
    fi
    wait "$pid" || true
    if [[ -e /dev/vmm/$vm ]]; then
        echo "VM still present after stop: $vm" >&2
        exit 1
    fi
}
wait_for() {
    for _ in {1..150}; do
        kill -0 "$pid" 2>/dev/null || break
        if grep -q "$1" "$log"; then return; fi
        sleep 0.2
    done
    tail -20 "$log" >&2
    return 1
}

"$bin" -m 512M -c cpus=4,maxcpus=6 --hotplug -s 4,virtio-rnd \
    -l com1,stdio --kernel "$kernel" --initrd "$initrd" \
    --cmdline 'console=ttyS0 panic=-1' --control-socket "$sock" \
    --vcpu-locality mem --cpu-baseline westmere "$@" "$vm" \
    >"$log" 2>&1 </dev/null &
pid=$!
trap cleanup EXIT
wait_for 'CPUTEST done'
for cpu in 0 1 2 3; do
    grep -q "CPUTEST cpu=$cpu .*invpcid=$invpcid x2apic=$x2apic" "$log"
    grep -q "CPUTEST round=$cpu ops=[1-9]" "$log"
done
awk '/CPUTEST ready workers=3/ { ready = 1 }
     /CPUTEST round=0 / { exit !ready }' "$log"
grep -q 'guest RAM placement.*samples: 256' "$log"
request '{"command":"migrate-config"}' >"$dir/config"
[[ $(json config.cpu_baseline <"$dir/config") == sse42 ]]
bool=(false true)
[[ $(json config.invpcid <"$dir/config") == "${bool[invpcid]}" ]]
[[ $(json config.x2apic <"$dir/config") == "${bool[x2apic]}" ]]

# Exercise a sparse ID only after timing is complete. This checks the
# host's setup and metrics, independent of guest OS CPU onlining.
request '{"command":"cpu-add","id":5}' >"$dir/add"
[[ $(json success <"$dir/add") == true ]]
[[ $(json id <"$dir/add") == 5 ]]
request '{"command":"metrics"}' >"$dir/metrics"
request '{"command":"metrics-prometheus"}' >"$dir/prom"
for cpu in 0 1 2 3 5; do
    [[ $(json "kernel.$cpu.exits" <"$dir/metrics") =~ ^[0-9]+$ ]]
    grep -q "^vmm_kernel_vcpu_exits_total{vcpu=\"$cpu\"} " "$dir/prom"
done
[[ -z $(json kernel.4 <"$dir/metrics") ]]
if grep -q 'vcpu="4"' "$dir/prom"; then exit 1; fi
echo 'CPU smoke checks passed'
