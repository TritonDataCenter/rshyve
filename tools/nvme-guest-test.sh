#!/usr/bin/env bash
# Destructive Linux guest test for the dedicated, unpartitioned 8 GiB
# scratch disk in PCI slot 8. See RSHYVE_HOWTO_TEST.md before running.
set -euo pipefail
cd /root/out
mode=$(cat /root/in/mode)
slot=0000:00:08.0
pci=/sys/bus/pci/devices/$slot
driver=/sys/bus/pci/drivers/nvme
ctrl=/sys/class/nvme/nvme0
disk=/dev/nvme0n1
trap 'dmesg > dmesg.log' EXIT

check_disk() {
    [[ $pci/driver -ef $driver && $ctrl/device -ef $pci ]]
    [[ -b $disk && $(cat "$ctrl/state") == live ]]
    [[ $(blockdev --getsize64 "$disk") == 8589934592 ]]
    [[ $(lsblk -nrpo NAME "$disk") == "$disk" ]]
    local mounts holders
    mounts=$(lsblk -nrpo MOUNTPOINTS "$disk")
    holders=$(ls -A /sys/block/nvme0n1/holders)
    [[ -z $mounts && -z $holders ]]
}

job() {
    local name=$1
    shift
    fio --name="$name" --filename="$disk" --direct=1 --ioengine=io_uring \
        --iodepth=32 --group_reporting --exitall_on_error --output-format=json \
        --output="$name.json" "$@"
}

verify() {
    local name=$1
    shift
    job "$name" --verify=crc32c --do_verify=1 --verify_fatal=1 "$@"
}

# Prove that the reader made progress before disrupting it.
reads() { awk '{print $1}' /sys/block/nvme0n1/stat; }
start_reads() {
    local before
    before=$(reads)
    job "$1" --readonly --rw=randread --bs=4k --numjobs=4 --offset=4G --size=4G \
        --runtime="$2" --time_based &
    reader=$!
    for _ in {1..100}; do
        kill -0 "$reader"
        if (( $(reads) > before )); then return; fi
        sleep 0.1
    done
    echo "no read progress" >&2
    exit 1
}

check_disk
uname -r
fio --version
if [[ $mode == shutdown ]]; then
    start_reads shutdown 180
    sleep 3
    before=$(reads)
    sleep 1
    count=$(( $(reads) - before ))
    kill -0 "$reader"
    (( count > 0 ))
    echo "NVB_SHUTDOWN reads=$count" > /dev/kmsg
    systemctl poweroff --no-block
    wait "$reader"
    exit 1  # The VM should have powered off.
fi
[[ $mode == erase-nvme-scratch ]] || exit 2
verify random --rw=randwrite --bs=4k --numjobs=4 --size=512M --offset_increment=512M
verify sequential --rw=write --bs=1M --size=8G
echo "initial verify passed"

start_reads reset-read 35
# Keep the writer busy across all ten resets, then read back its full range.
verify reset-write --rw=randwrite --bs=4k --size=512M --rate_iops=4000 &
writer=$!
for i in {1..10}; do
    sleep 2
    kill -0 "$reader" "$writer"
    echo 1 > "$ctrl/reset_controller"
    echo "reset $i $(cat "$ctrl/state")"
done
wait "$writer"
wait "$reader"
check_disk
dmesg > reset.log
if grep -Ei 'nvme.*(timeout|timed out|abort|controller is down|fatal)|I/O error' reset.log; then
    exit 1
fi

for i in {1..10}; do
    start_reads "detach-$i" 5
    echo "$slot" > "$driver/unbind"
    udevadm settle --timeout=10
    [[ ! -e $pci/driver && ! -b $disk ]]
    rc=0
    wait "$reader" || rc=$?
    echo "$slot" > "$driver/bind"
    for _ in {1..100}; do
        if [[ -b $disk ]] && [[ $(cat "$ctrl/state") == live ]]; then break; fi
        sleep 0.1
    done
    udevadm settle --timeout=10
    check_disk
    verify "rebind-$i" --rw=randwrite --bs=4k --size=64M
    echo "rebind $i verified (detached reader rc=$rc)"
done
