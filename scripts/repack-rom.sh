#!/usr/bin/env bash
# Repack an existing validated appliance image with newly built daemon binaries.
# Only regular files are accepted; this script never targets an SD card or block device.
set -euo pipefail
workspace=$(realpath "${3:-/work}")
base=$(realpath "${1:?Usage: repack-rom.sh BASE.img NEW.img [WORKSPACE]}")
output=$(realpath -m "${2:?new image path required}")
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$workspace/Cargo.toml" | head -n1)
test -f "$base" && test ! -b "$base"
test "$base" != "$output"
test ! -e "$output"
test -n "$version"
for bin in cp2aa-daemon cp2aa-ctl; do
    file "$workspace/dist/$bin" | grep -qi 'aarch64\|arm aarch64'
done
mkdir -p "$(dirname "$output")"
cp --reflink=auto --sparse=always "$base" "$output"
tmp=$(mktemp -d /tmp/cp2aa-repack.XXXXXX)
boot_loop= root_loop=
cleanup() {
    mountpoint -q "$tmp/boot" && umount "$tmp/boot" || true
    mountpoint -q "$tmp/root" && umount "$tmp/root" || true
    test -z "$boot_loop" || losetup -d "$boot_loop"
    test -z "$root_loop" || losetup -d "$root_loop"
    rm -f "$tmp/RELEASE.txt"
    rmdir "$tmp/boot" "$tmp/root" "$tmp" 2>/dev/null || true
}
trap cleanup EXIT
mkdir "$tmp/boot" "$tmp/root"
parts=$(sfdisk --json "$output")
sector=$(jq -r '.partitiontable.sectorsize' <<< "$parts")
part_loop() {
    local start size
    start=$(jq -r ".partitiontable.partitions[$1].start" <<< "$parts")
    size=$(jq -r ".partitiontable.partitions[$1].size" <<< "$parts")
    losetup --find --show --offset "$((start * sector))" --sizelimit "$((size * sector))" "$output"
}
boot_loop=$(part_loop 0)
root_loop=$(part_loop 1)
mount -t vfat "$boot_loop" "$tmp/boot"
mount -t ext4 "$root_loop" "$tmp/root"
install -m 0755 "$workspace/dist/cp2aa-daemon" "$workspace/dist/cp2aa-ctl" "$tmp/root/usr/local/bin/"
install -m 0755 "$workspace/os-image/overlay/usr/local/sbin/cp2aa-selftest" "$tmp/root/usr/local/sbin/"
install -m 0755 "$workspace/os-image/overlay/usr/local/sbin/cp2aa-bt-init" "$tmp/root/usr/local/sbin/"
install -m 0755 "$workspace/scripts/car-test.sh" "$tmp/root/usr/local/sbin/cp2aa-car-test"
mkdir -p "$tmp/root/etc/modprobe.d" "$tmp/root/etc/udev/rules.d" "$tmp/root/etc/systemd/network"
install -m 0644 "$workspace/os-image/overlay/etc/modprobe.d/cp2aa-btusb.conf" "$tmp/root/etc/modprobe.d/"
install -m 0644 "$workspace/os-image/overlay/etc/udev/rules.d/85-cp2aa-btusb.rules" "$tmp/root/etc/udev/rules.d/"
install -m 0644 "$workspace/os-image/overlay/etc/systemd/network/10-bnep-keep-name.link" "$tmp/root/etc/systemd/network/"
install -m 0644 "$workspace/os-image/overlay/etc/systemd/network/25-bnep.network" "$tmp/root/etc/systemd/network/"
install -m 0644 "$workspace/os-image/overlay/etc/systemd/network/26-bnep-type.network" "$tmp/root/etc/systemd/network/"
mkdir -p "$tmp/root/lib/firmware/rtl_bt" "$tmp/root/usr/share/licenses/cp2aa/rtl_bt"
install -m 0644 "$workspace/os-image/overlay/lib/firmware/rtl_bt/"rtl8761* "$tmp/root/lib/firmware/rtl_bt/"
install -m 0644 "$workspace/os-image/overlay/usr/share/licenses/cp2aa/rtl_bt/copyright" "$tmp/root/usr/share/licenses/cp2aa/rtl_bt/"
mkdir -p "$tmp/root/usr/share/licenses/cp2aa/google-libsbc"
install -m 0644 "$workspace/crates/aa-sink/vendor/google-libsbc/LICENSE" \
    "$workspace/crates/aa-sink/vendor/google-libsbc/UPSTREAM.md" "$tmp/root/usr/share/licenses/cp2aa/google-libsbc/"
{
    echo "OPi-CP2AA v$version Production Appliance ROM"
    echo 'Board: Orange Pi Zero 2 (H616)'
    echo 'Default: carplay mode, AA Right Rail, USB BT (TP-Link UB500 / RTL8761BU) + HFP mSBC 16kHz'
    for bin in cp2aa-daemon cp2aa-ctl; do
        hash=$(sha256sum "$workspace/dist/$bin" | cut -d ' ' -f1)
        echo "$hash  /usr/local/bin/$bin"
    done
} > "$tmp/RELEASE.txt"
install -m 0644 "$tmp/RELEASE.txt" "$tmp/root/usr/share/cp2aa/RELEASE.txt"
cp "$tmp/RELEASE.txt" "$tmp/boot/CP2AA-RELEASE.txt"
sync
umount "$tmp/boot" "$tmp/root"
fsck.fat -n "$boot_loop"
e2fsck -fn "$root_loop"
losetup -d "$boot_loop" "$root_loop"
boot_loop= root_loop=
bash "$workspace/scripts/verify-rom.sh" "$output" "$workspace" "$version"
sha256sum "$output" > "$output.sha256"
echo "Verified $output"
