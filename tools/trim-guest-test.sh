#!/usr/bin/env bash
# Offline Linux guest only. Destructive on the four blank scratch disks
# in RSHYVE_HOWTO_TEST.md. The two nodelete controls stay unformatted.
set -euo pipefail
mode=$(cat /root/in/mode)
case "$mode" in
    fill-empty-trim-scratch|trim|verify|stress) ;;
    *) echo "Unknown TRIM test mode" >&2; exit 1 ;;
esac
cd /root/out
mnt=$(mktemp -d)
cleanup() {
    if mountpoint -q "$mnt"; then umount "$mnt"; fi
    rmdir "$mnt"
    dmesg > dmesg.log
}
trap cleanup EXIT
exec >run.log 2>&1
lsblk -b -D
declare -a disks
for slot in {8..13}; do
    printf -v pci '0000:00:%02x.0' "$slot"
    matches=()
    for sys in /sys/class/block/*; do
        [[ $(readlink -f "$sys") == */"$pci"/* ]] && matches+=("$sys")
    done
    [[ ${#matches[@]} == 1 ]]
    sys=${matches[0]}
    disk=/dev/${sys##*/}
    if (( slot % 2 )); then
        [[ $disk == /dev/nvme*n1 ]]
    else
        [[ $disk == /dev/vd? ]]
    fi
    [[ -b $disk && $(blockdev --getsize64 "$disk") == $((slot * 64 * 1024 * 1024)) ]]
    [[ $(lsblk -nrpo NAME "$disk") == "$disk" ]]
    mounts=$(lsblk -nrpo MOUNTPOINTS "$disk")
    holders=$(ls -A "$sys/holders")
    [[ -z $mounts && -z $holders ]]
    limit=$(cat "$sys/queue/discard_max_bytes")
    echo "$pci $disk discard_max_bytes=$limit"
    if (( slot >= 12 )); then
        [[ $limit == 0 ]]
        continue
    fi
    segments=$(cat "$sys/queue/max_discard_segments")
    echo "$pci $disk max_discard_segments=$segments"
    [[ $limit == 8388608 && $segments == 8 ]]
    if [[ $mode == fill-empty-trim-scratch ]]; then
        signatures=$(wipefs --noheadings --output TYPE "$disk")
        [[ -z $signatures ]]
    else
        [[ $(blkid -s LABEL -o value "$disk") == "trim-$slot" ]]
    fi
    disks[slot]=$disk
done

# Run only after verify. Keep the pressure file allocated while repeatedly
# creating and freeing a separate extent on the same filesystem.
stress() {
    local slot=$1 disk=$2 started round active=0
    fio --name=pressure --filename=pressure --rw=write --bs=4k \
        --ioengine=io_uring --iodepth=16 --direct=1 --rate=8m --size=32m --fallocate=none \
        --refill_buffers=1 --verify=crc32c --do_verify=1 --verify_fatal=1 \
        --end_fsync=1 --output="/root/out/pressure-$slot.log" &
    writer=$!
    trap 'wait "$writer" || true' EXIT
    for _ in {1..100}; do
        kill -0 "$writer"
        if [[ -s pressure ]]; then break; fi
        sleep 0.05
    done
    [[ -s pressure ]]
    for round in {1..10}; do
        dd if=/dev/urandom of=temporary bs=1M count=16 conv=fsync status=none
        rm temporary
        sync -f .
        started=$(date +%s%N)
        fstrim -v "$mnt"
        echo "slot=$slot round=$round trim_us=$(( ($(date +%s%N) - started) / 1000 ))"
        if kill -0 "$writer" 2>/dev/null; then active=$((active + 1)); fi
    done
    wait "$writer"
    trap - EXIT
    echo "slot=$slot trims_during_fio=$active"
    (( active > 0 ))
    rm pressure
    sync -f .
    fstrim "$mnt"
}

for slot in {8..11}; do
    disk=${disks[slot]}
    echo "slot=$slot mode=$mode"
    if [[ $mode == fill-empty-trim-scratch ]]; then
        mkfs.ext4 -q -E nodiscard,lazy_itable_init=0 -L "trim-$slot" "$disk"
    fi
    mount -o nodiscard "$disk" "$mnt"
    (
        cd "$mnt"
        if [[ $mode == fill-empty-trim-scratch ]]; then
            dd if=/dev/urandom of=before bs=1M count=16 status=none
            fio --name=fill --filename=discard-me --rw=write --bs=128k \
                --direct=1 --size=256m --refill_buffers=1 --verify=crc32c \
                --do_verify=1 --verify_fatal=1 --end_fsync=1 \
                --output="/root/out/fio-$slot.log"
            dd if=/dev/urandom of=after bs=1M count=16 status=none
            sha256sum before after >checksums
        elif [[ $mode == trim ]]; then
            sha256sum -c checksums
            rm discard-me
            sync
            fstrim -v "$mnt"
            sync
        else
            [[ ! -e discard-me ]]
            if [[ $mode == stress ]]; then
                sha256sum -c checksums
                stress "$slot" "$disk"
            fi
        fi
        cat checksums
        sha256sum -c checksums
    )
    umount "$mnt"
done
