#!/usr/bin/env bash
# Offline Linux guest only. Destructive on the four blank scratch disks
# in RSHYVE_HOWTO_TEST.md. The two nodelete controls stay unformatted.
set -euo pipefail
mode=$(cat /root/in/mode)
case "$mode" in
    fill-empty-trim-scratch|trim|verify) ;;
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
    (( limit > 0 ))
    if [[ $mode == fill-empty-trim-scratch ]]; then
        signatures=$(wipefs --noheadings --output TYPE "$disk")
        [[ -z $signatures ]]
    else
        [[ $(blkid -s LABEL -o value "$disk") == "trim-$slot" ]]
    fi
    disks[slot]=$disk
done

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
        fi
        cat checksums
        sha256sum -c checksums
    )
    umount "$mnt"
done
