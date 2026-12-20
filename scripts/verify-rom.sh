#!/usr/bin/env bash
# Inspect a completed disk image without modifying its partitions.
set -euo pipefail
image=$(realpath "${1:?Usage: verify-rom.sh IMAGE.img}")
workspace=${2:-/work}
default_version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$workspace/Cargo.toml" | head -n1)
expected_version=${3:-${default_version:-0.8.3}}
verify_dir=$(mktemp -d /tmp/cp2aa-verify.XXXXXX)
boot_loop=
root_loop=
cleanup() {
    mountpoint -q "$verify_dir/yt_merged" && umount "$verify_dir/yt_merged" || true
    mountpoint -q "$verify_dir/yt_tmp" && umount "$verify_dir/yt_tmp" || true
    mountpoint -q "$verify_dir/boot" && umount "$verify_dir/boot" || true
    mountpoint -q "$verify_dir/root" && umount "$verify_dir/root" || true
    [ -z "$boot_loop" ] || losetup -d "$boot_loop"
    [ -z "$root_loop" ] || losetup -d "$root_loop"
    rm -rf "$verify_dir/mock_net" "$verify_dir/mock_addr_bt" 2>/dev/null || true
    rmdir "$verify_dir/yt_merged" "$verify_dir/yt_tmp" "$verify_dir/boot" "$verify_dir/root" "$verify_dir" 2>/dev/null || true
}
trap cleanup EXIT
mkdir "$verify_dir/boot" "$verify_dir/root"
partitions=$(sfdisk --json "$image")
sector_size=$(jq -r '.partitiontable.sectorsize' <<< "$partitions")
offset() { jq -r ".partitiontable.partitions[$1].start" <<< "$partitions"; }
length() { jq -r ".partitiontable.partitions[$1].size" <<< "$partitions"; }
boot_loop=$(losetup --find --show --read-only --offset "$(( $(offset 0) * sector_size ))" --sizelimit "$(( $(length 0) * sector_size ))" "$image")
root_loop=$(losetup --find --show --read-only --offset "$(( $(offset 1) * sector_size ))" --sizelimit "$(( $(length 1) * sector_size ))" "$image")
fsck.fat -n "$boot_loop"
e2fsck -fn "$root_loop"
mount -t vfat -o ro "$boot_loop" "$verify_dir/boot"
mount -t ext4 -o ro,noload "$root_loop" "$verify_dir/root"
root="$verify_dir/root"
root_uuid=$(blkid -s UUID -o value "$root_loop")
grep -Fx "rootdev=UUID=$root_uuid" "$verify_dir/boot/armbianEnv.txt"
grep -qx 'rootfstype=ext4' "$verify_dir/boot/armbianEnv.txt"
cmp "$workspace/dist/cp2aa-daemon" "$root/usr/local/bin/cp2aa-daemon"
cmp "$workspace/dist/cp2aa-ctl" "$root/usr/local/bin/cp2aa-ctl"
cmp "$workspace/scripts/car-test.sh" "$root/usr/local/sbin/cp2aa-car-test"
cmp "$workspace/os-image/overlay/usr/local/sbin/cp2aa-selftest" "$root/usr/local/sbin/cp2aa-selftest"
cmp "$workspace/os-image/overlay/usr/local/sbin/cp2aa-bt-init" "$root/usr/local/sbin/cp2aa-bt-init"
cmp "$workspace/os-image/overlay/etc/modprobe.d/cp2aa-btusb.conf" "$root/etc/modprobe.d/cp2aa-btusb.conf"
cmp "$workspace/os-image/overlay/etc/udev/rules.d/85-cp2aa-btusb.rules" "$root/etc/udev/rules.d/85-cp2aa-btusb.rules"
cmp "$workspace/os-image/overlay/lib/firmware/rtl_bt/rtl8761bu_fw.bin" "$root/lib/firmware/rtl_bt/rtl8761bu_fw.bin"
cmp "$workspace/os-image/overlay/lib/firmware/rtl_bt/rtl8761bu_config.bin" "$root/lib/firmware/rtl_bt/rtl8761bu_config.bin"
cmp "$workspace/os-image/overlay/lib/firmware/rtl_bt/rtl8761b_fw.bin" "$root/lib/firmware/rtl_bt/rtl8761b_fw.bin"
cmp "$workspace/os-image/overlay/lib/firmware/rtl_bt/rtl8761b_config.bin" "$root/lib/firmware/rtl_bt/rtl8761b_config.bin"
cmp "$workspace/crates/aa-sink/vendor/google-libsbc/LICENSE" "$root/usr/share/licenses/cp2aa/google-libsbc/LICENSE"
grep -Fq "OPi-CP2AA v$expected_version Production Appliance ROM" "$verify_dir/boot/CP2AA-RELEASE.txt"
cmp "$verify_dir/boot/CP2AA-RELEASE.txt" "$root/usr/share/cp2aa/RELEASE.txt"
# Verify the hashes recorded INSIDE the image as well as comparing external binaries.
# Previous releases carried a new version label with stale hashes from the base image.
for binary in cp2aa-daemon cp2aa-ctl; do
    recorded=$(awk -v bin="$binary" '$2 ~ ("/" bin "$") { print $1 }' "$root/usr/share/cp2aa/RELEASE.txt")
    actual=$(sha256sum "$root/usr/local/bin/$binary" | cut -d ' ' -f1)
    test "$recorded" = "$actual"
done
grep -qx 'CP2AA_ARGS=--test-pattern' "$root/usr/share/cp2aa/daemon.env.default"
grep -q 'daemon.env.default' "$root/usr/local/sbin/cp2aa-data-init"
verify_v06_common() {
    grep -q '^ExecStartPre=-/bin/mount -o remount,ro /boot' "$root/etc/systemd/system/cp2aa-daemon.service"
    grep -qx 'Type=simple' "$root/etc/systemd/system/hostapd@wlan0.service.d/10-cp2aa.conf"
    grep -qx 'PIDFile=' "$root/etc/systemd/system/hostapd@wlan0.service.d/10-cp2aa.conf"
    grep -qx 'ForwardToSyslog=no' "$root/etc/systemd/journald.conf.d/10-cp2aa.conf"
    test "$(readlink "$root/etc/systemd/system/rsyslog.service")" = /dev/null
    test "$(stat -c %a "$root/etc/systemd/system/hostapd@wlan0.service.d/10-cp2aa.conf")" = 644
    test "$(stat -c %a "$root/etc/systemd/network/10-wlan0.network")" = 644
    ! test -L "$root/etc/systemd/system/multi-user.target.wants/dnsmasq-cp2aa@br-dev.service"
    ! test -L "$root/etc/systemd/system/multi-user.target.wants/serial-getty@ttyGS0.service"
    ! test -L "$root/etc/systemd/system/getty.target.wants/serial-getty@ttyGS0.service"
    grep -q 'thermal_zone' "$root/usr/local/sbin/cp2aa-selftest"
    grep -q 'ieee80211ac' "$root/usr/local/sbin/cp2aa-wifi-ap-pre"
    grep -qx 'OUT=/data/logs/CP2AA-DIAG.txt' "$root/usr/local/sbin/cp2aa-selftest"
    test -x "$root/usr/bin/flock"

    # V0.6.1+ / V0.7.0+ regression gates: /boot RO, masked Armbian writers, SSH keys, Avahi,
    # non-empty initrd busybox + overlay.ko, and TimeoutStopSec=5
    for svc in armbian-firstrun.service armbian-firstrun-config.service armbian-hardware-optimize.service; do
        test "$(readlink "$root/etc/systemd/system/$svc")" = /dev/null
    done
    ! grep -q ',,' "$root/etc/fstab"
    awk '$2 == "/boot" && $3 == "vfat" && $4 ~ /(^|,)ro(,|$)/ && $6 == "0" { found = 1 } END { exit(found ? 0 : 1) }' "$root/etc/fstab"
    for k in rsa ecdsa ed25519; do
        test -s "$root/etc/ssh/ssh_host_${k}_key"
        test -s "$root/etc/ssh/ssh_host_${k}_key.pub"
    done
    grep -qx 'allow-interfaces=wlan0,br-dev' "$root/etc/avahi/avahi-daemon.conf"
    ! test -e "$root/var/log/journal"
    grep -q -- '-s /data/ssh/ssh_host_ed25519_key' "$root/usr/local/sbin/cp2aa-data-init"
    grep -qx 'TimeoutStopSec=5' "$root/etc/systemd/system/cp2aa-daemon.service"
    grep -qx 'BUSYBOX=y' "$root/etc/initramfs-tools/conf.d/cp2aa-busybox"
    grep -qx 'overlay' "$root/etc/initramfs-tools/modules"
    if [ -f "$workspace/dist/aa-cert/headunit.crt" ] && [ -f "$workspace/dist/aa-cert/headunit.key" ]; then
        cmp "$workspace/dist/aa-cert/headunit.crt" "$root/etc/cp2aa/aa/headunit.crt"
        cmp "$workspace/dist/aa-cert/headunit.key" "$root/etc/cp2aa/aa/headunit.key"
        test "$(stat -c %a "$root/etc/cp2aa/aa/headunit.crt")" = 644
        test "$(stat -c %a "$root/etc/cp2aa/aa/headunit.key")" = 600
    fi

    # Extract /boot/uInitrd (strip 64B U-Boot header) and verify busybox + grep + overlay.ko
    initrd_tmp=$(mktemp -d /tmp/cp2aa-initrd.XXXXXX)
    dd if="$verify_dir/boot/uInitrd" of="$initrd_tmp/raw" bs=64 skip=1 status=none
    if zcat "$initrd_tmp/raw" >"$initrd_tmp/initrd.cpio" 2>/dev/null; then
        :
    elif zstdcat "$initrd_tmp/raw" >"$initrd_tmp/initrd.cpio" 2>/dev/null; then
        :
    elif xzcat "$initrd_tmp/raw" >"$initrd_tmp/initrd.cpio" 2>/dev/null; then
        :
    else
        echo 'Failed to decompress /boot/uInitrd payload' >&2
        rm -rf "$initrd_tmp"
        exit 1
    fi
    mkdir -p "$initrd_tmp/fs"
    cpio -t <"$initrd_tmp/initrd.cpio" >/dev/null
    (cd "$initrd_tmp/fs" && cpio -idmu --no-absolute-filenames <"$initrd_tmp/initrd.cpio" 2>/dev/null)
    find "$initrd_tmp/fs" -name 'busybox' -print -quit | grep -q .
    find "$initrd_tmp/fs" -name 'grep' -print -quit | grep -q .
    find "$initrd_tmp/fs" -name 'overlay.ko*' -print -quit | grep -q .
    test -f "$initrd_tmp/fs/scripts/init-bottom/overlayroot"
    qemu_bin=$(command -v qemu-aarch64-static || echo /usr/bin/qemu-aarch64-static)
    test -x "$qemu_bin"
    mkdir -p "$initrd_tmp/fs/usr/bin"
    cp "$qemu_bin" "$initrd_tmp/fs/usr/bin/qemu-aarch64-static"
    chroot "$initrd_tmp/fs" /usr/bin/qemu-aarch64-static /bin/sh -n /scripts/init-bottom/overlayroot
    chroot "$initrd_tmp/fs" /usr/bin/qemu-aarch64-static /bin/sh -c 'echo overlay | grep -q overlay'
    busybox_rel=$(find "$initrd_tmp/fs" -name 'busybox' -print -quit)
    chroot "$initrd_tmp/fs" /usr/bin/qemu-aarch64-static "/${busybox_rel#$initrd_tmp/fs/}" --help >/dev/null
    rm -rf "$initrd_tmp"

    df -h "$root"
    available=$(df --output=avail -k "$root" | tail -n1)
    [ "$available" -gt 200000 ] || { echo 'Rootfs headroom below 200 MB' >&2; exit 1; }
}
verify_v07_bt_common() {
    grep -q '/data/bluetooth' "$root/usr/local/sbin/cp2aa-data-init"
    grep -q 'cp2aa-bt-init.service' "$root/etc/systemd/system/cp2aa-data.service"
    test -x "$root/usr/local/sbin/cp2aa-wifi-band"
    test -x "$root/usr/local/sbin/cp2aa-bt-init"
    test -x "$root/usr/libexec/bluetooth/bluetoothd"
    test -f "$root/etc/bluetooth/main.conf"
    test "$(stat -c %a "$root/etc/bluetooth/main.conf")" = 644
    grep -qx 'AutoEnable = true' "$root/etc/bluetooth/main.conf"
    grep -q -- '--noplugin=sap,vcp,mcp,bap' "$root/etc/systemd/system/bluetooth.service.d/10-cp2aa.conf"
    test "$(stat -c %a "$root/etc/systemd/system/bluetooth.service.d/10-cp2aa.conf")" = 644
    test -L "$root/etc/systemd/system/multi-user.target.wants/cp2aa-bt-init.service"
    test -L "$root/etc/systemd/system/bluetooth.target.wants/bluetooth.service" \
        || test -L "$root/etc/systemd/system/dbus-org.bluez.service"
    test -n "$(find "$root/lib/modules" -name 'rfcomm.ko*' -print -quit)"
}
verify_chroot_python() {
    local chroot_root="$1"
    chroot "$chroot_root" /usr/bin/qemu-aarch64-static /usr/local/bin/deno --version
    chroot "$chroot_root" /usr/bin/qemu-aarch64-static /usr/bin/python3 /usr/share/cp2aa/yt-dlp --version
    chroot "$chroot_root" /usr/bin/qemu-aarch64-static /usr/bin/python3 -c 'import urllib3, certifi, websockets, brotli'
    chroot "$chroot_root" /usr/bin/qemu-aarch64-static /usr/bin/python3 -c '
import errno, socket, sys
try:
    socket.getaddrinfo("offline.cp2aa.invalid", 443)
except socket.gaierror as exc:
    assert exc.errno != errno.EBUSY, f"unexpected EBUSY gaierror: {exc!r}"
    assert exc.errno in (-2, -3), f"unexpected gaierror errno: {exc!r}"
    sys.exit(0)
except OSError as exc:
    sys.exit(f"unexpected OSError on offline getaddrinfo (check /etc/nsswitch.conf): {exc!r}")
sys.exit("expected gaierror for offline invalid host")
'
}
case "$expected_version" in
    0.3.0|0.3.1)
        grep -q '^ExecStartPre=-/bin/mount -o remount,rw /boot' "$root/etc/systemd/system/cp2aa-daemon.service" ;;
    0.6.*)
        verify_v06_common
        ! test -e "$root/usr/share/cp2aa/cp2aa-companion.apk" ;;
    0.7.*)
        verify_v06_common
        verify_v07_bt_common
        grep -qx 'Class = 0x240420' "$root/etc/bluetooth/main.conf"
        CP2AA_WIFI_CONF=/nonexistent CP2AA_HOSTAPD_BASE_CONF="$root/etc/hostapd/wlan0.conf" \
            "$root/usr/local/sbin/cp2aa-wifi-band" status \
            | grep -Fx '{"band":"2.4g","channel":6,"ssid":"OPi-CP2AA"}'
        if [ -f "$workspace/dist/cp2aa-companion.apk" ]; then
            cmp "$workspace/dist/cp2aa-companion.apk" "$root/usr/share/cp2aa/cp2aa-companion.apk"
            test "$(stat -c %a "$root/usr/share/cp2aa/cp2aa-companion.apk")" = 644
        fi
        ;;
    0.8.*|*)
        verify_v06_common
        verify_v07_bt_common
        test -n "$(find "$root/lib/modules" -name 'bnep.ko*' -print -quit)"
        test "$(stat -c %a "$root/etc")" = 755
        test "$(stat -c %a "$root/usr/local/sbin")" = 755
        test "$(stat -c %a "$root/etc/systemd/network")" = 755
        test "$(stat -c %a "$root/etc/bluetooth")" = 555
        grep -q -- '--noplugin=sap,vcp,mcp,bap,hostname' "$root/etc/systemd/system/bluetooth.service.d/10-cp2aa.conf"
        test -x "$root/usr/local/sbin/cp2aa-bt-addr-fix"
        test "$(stat -c %a "$root/usr/local/sbin/cp2aa-bt-addr-fix")" = 755
        test -f "$root/etc/systemd/system/cp2aa-bt-addr-fix.service"
        test "$(stat -c %a "$root/etc/systemd/system/cp2aa-bt-addr-fix.service")" = 644
        test -L "$root/etc/systemd/system/sysinit.target.wants/cp2aa-bt-addr-fix.service"
        test -L "$root/etc/systemd/system/multi-user.target.wants/cp2aa-bt-addr-fix.service"
        test -d "$root/etc/systemd/system/aw859a-bluetooth.service.d"
        test "$(stat -c %a "$root/etc/systemd/system/aw859a-bluetooth.service.d")" = 755
        test -f "$root/etc/systemd/system/aw859a-bluetooth.service.d/10-cp2aa-addr.conf"
        test "$(stat -c %a "$root/etc/systemd/system/aw859a-bluetooth.service.d/10-cp2aa-addr.conf")" = 644
        grep -q 'cp2aa-bt-addr-fix' "$root/etc/systemd/system/aw859a-bluetooth.service.d/10-cp2aa-addr.conf"
        grep -q 'modprobe bnep' "$root/usr/local/sbin/cp2aa-bt-init"
        grep -q 'modprobe btusb' "$root/usr/local/sbin/cp2aa-bt-init"
        grep -q 'br-pan' "$root/usr/local/sbin/cp2aa-bt-init"
        grep -q 'logger -t cp2aa-bt-init' "$root/usr/local/sbin/cp2aa-bt-init"
        grep -q 'class 4 32' "$root/usr/local/sbin/cp2aa-bt-init"
        grep -q 'class 0x260420' "$root/usr/local/sbin/cp2aa-bt-init"
        ! grep -q 'btmgmt --index 0 power on' "$root/usr/local/sbin/cp2aa-bt-init"
        ! grep -q 'btmgmt --index 0 bredr on' "$root/usr/local/sbin/cp2aa-bt-init"
        grep -q '/sys/class/addr_mgt/addr_bt' "$root/usr/local/sbin/cp2aa-selftest"
        grep -q 'cp2aa-bt-addr-fix' "$root/usr/local/sbin/cp2aa-selftest"
        grep -q 'aw859a-bluetooth' "$root/usr/local/sbin/cp2aa-selftest"
        grep -Fq 'bnep|rfcomm|bluetooth' "$root/usr/local/sbin/cp2aa-selftest"
        grep -q 'hciconfig -a' "$root/usr/local/sbin/cp2aa-selftest"
        grep -q 'bluetoothctl show' "$root/usr/local/sbin/cp2aa-selftest"
        grep -q 'bluetoothctl devices Paired' "$root/usr/local/sbin/cp2aa-selftest"
        grep -q 'journalctl -b -u bluetooth -n 80 --no-pager' "$root/usr/local/sbin/cp2aa-selftest"
        grep -q ',256M,L' "$root/usr/local/sbin/cp2aa-data-init"
        grep -q 'udevadm settle --timeout=3' "$root/usr/local/sbin/cp2aa-data-init"
        grep -q '/data/bin/yt-dlp' "$root/usr/local/sbin/cp2aa-data-init"
        grep -q '/data/youtube/cache' "$root/usr/local/sbin/cp2aa-data-init"
        grep -q '/data/youtube/deno' "$root/usr/local/sbin/cp2aa-data-init"
        ! grep -q 'systemd-udev-settle.service' "$root/etc/systemd/system/cp2aa-data.service"
        test -x "$root/usr/bin/ffmpeg"
        test -x "$root/usr/bin/python3"
        test -x "$root/usr/local/bin/deno"
        file "$root/usr/local/bin/deno" | grep -qi 'aarch64\|arm aarch64'
        grep -qx 'Class = 0x260420' "$root/etc/bluetooth/main.conf"
        grep -qx 'ControllerMode = bredr' "$root/etc/bluetooth/main.conf"
        grep -qx 'Privacy = off' "$root/etc/bluetooth/main.conf"
        grep -q 'aw859a-bluetooth.service' "$root/etc/systemd/system/cp2aa-bt-init.service"
        test -f "$root/etc/modules-load.d/cp2aa-bt.conf"
        test "$(stat -c %a "$root/etc/modules-load.d/cp2aa-bt.conf")" = 644
        grep -qx 'rfcomm' "$root/etc/modules-load.d/cp2aa-bt.conf"
        grep -qx 'bnep' "$root/etc/modules-load.d/cp2aa-bt.conf"
        grep -Eq '^g_sys_sco_transmit_mode[[:space:]]*=[[:space:]]*1$' "$root/lib/firmware/bt_configure_pskey.ini"
        grep -q 'scaling_min_freq' "$root/etc/systemd/system/cp2aa-cpufreq.service"
        awk '$1 == "hosts:" { ok = ($2 == "files" && $3 == "dns" && NF == 3) } END { exit(ok ? 0 : 1) }' "$root/etc/nsswitch.conf"
        test -x "$root/usr/sbin/wpa_supplicant" || test -x "$root/sbin/wpa_supplicant"
        test -x "$root/usr/share/cp2aa/yt-dlp"
        test -x "$root/usr/local/sbin/cp2aa-wifi-mode"
        CP2AA_WIFI_CONF=/nonexistent CP2AA_HOSTAPD_BASE_CONF="$root/etc/hostapd/wlan0.conf" \
            "$root/usr/local/sbin/cp2aa-wifi-band" status \
            | grep -Fx '{"band":"5g","channel":149,"ssid":"OPi-CP2AA"}'
        ! test -e "$root/etc/systemd/network/20-eth0.network"
        test -f "$root/etc/systemd/network/05-eth0.network"
        test "$(stat -c %a "$root/etc/systemd/network/05-eth0.network")" = 644
        grep -qx 'Name=end0 eth0' "$root/etc/systemd/network/05-eth0.network"
        test -f "$root/etc/systemd/network/24-br-pan.netdev"
        test "$(stat -c %a "$root/etc/systemd/network/24-br-pan.netdev")" = 644
        grep -qx 'Name=br-pan' "$root/etc/systemd/network/24-br-pan.netdev"
        grep -qx 'Kind=bridge' "$root/etc/systemd/network/24-br-pan.netdev"
        grep -qx 'MTUBytes=1440' "$root/etc/systemd/network/24-br-pan.netdev"
        test -f "$root/etc/systemd/network/24-br-pan.network"
        test "$(stat -c %a "$root/etc/systemd/network/24-br-pan.network")" = 644
        grep -qx 'Name=br-pan' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'MTUBytes=1440' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'RequiredForOnline=no' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'DHCP=yes' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'IPv6AcceptRA=yes' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'MulticastDNS=no' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'LLMNR=no' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'UseDNS=yes' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'UseRoutes=yes' "$root/etc/systemd/network/24-br-pan.network"
        grep -qx 'RouteMetric=200' "$root/etc/systemd/network/24-br-pan.network"
        test -f "$root/etc/systemd/network/25-bnep.network"
        test "$(stat -c %a "$root/etc/systemd/network/25-bnep.network")" = 644
        grep -Fxq 'Name=bnep*' "$root/etc/systemd/network/25-bnep.network"
        grep -qx 'MTUBytes=1440' "$root/etc/systemd/network/25-bnep.network"
        test -f "$root/etc/systemd/resolved.conf.d/10-cp2aa.conf"
        test "$(stat -c %a "$root/etc/systemd/resolved.conf.d/10-cp2aa.conf")" = 644
        grep -qx 'DNSStubListener=no' "$root/etc/systemd/resolved.conf.d/10-cp2aa.conf"
        grep -qx 'FallbackDNS=1.1.1.1 8.8.8.8' "$root/etc/systemd/resolved.conf.d/10-cp2aa.conf"
        test "$(readlink "$root/etc/resolv.conf")" = /run/systemd/resolve/resolv.conf
        ! test -L "$root/etc/systemd/system/multi-user.target.wants/wpa_supplicant.service"
        test "$(readlink "$root/etc/systemd/system/wpa_supplicant.service" 2>/dev/null || true)" != /dev/null
        test -L "$root/etc/systemd/system/sysinit.target.wants/systemd-resolved.service" \
            || test -L "$root/etc/systemd/system/multi-user.target.wants/systemd-resolved.service" \
            || test -L "$root/etc/systemd/system/dbus-org.freedesktop.resolve1.service"
        ! test -e "$root/usr/share/cp2aa/cp2aa-companion.apk"
        CP2AA_MOCK=1 CP2AA_WIFI_CONF=/nonexistent CP2AA_HOSTAPD_BASE_CONF="$root/etc/hostapd/wlan0.conf" \
            CP2AA_SYS_NET=/nonexistent CP2AA_RUN_DIR=/nonexistent CP2AA_NET_RUN_DIR=/nonexistent \
            CP2AA_WIFI_MODE_FILE=/nonexistent CP2AA_WIFI_CLIENT_CONF=/nonexistent \
            CP2AA_PROC_ROUTE=/nonexistent \
            "$root/usr/local/sbin/cp2aa-wifi-mode" status \
            | grep -Fx '{"mode":"ap","ssid":"OPi-CP2AA","ip":"","bnep_up":false,"bnep_ip":"","online":false,"route_dev":""}'
        mkdir -p "$verify_dir/mock_net/br-pan" "$verify_dir/mock_net/bnep0"
        echo 'up' > "$verify_dir/mock_net/br-pan/operstate"
        echo '1' > "$verify_dir/mock_net/br-pan/carrier"
        echo '192.168.44.50' > "$verify_dir/mock_net/br-pan/mock_ipv4"
        ln -s ../br-pan "$verify_dir/mock_net/bnep0/master"
        CP2AA_MOCK=1 CP2AA_WIFI_CONF=/nonexistent CP2AA_HOSTAPD_BASE_CONF="$root/etc/hostapd/wlan0.conf" \
            CP2AA_SYS_NET="$verify_dir/mock_net" CP2AA_RUN_DIR=/nonexistent CP2AA_NET_RUN_DIR=/nonexistent \
            CP2AA_WIFI_MODE_FILE=/nonexistent CP2AA_WIFI_CLIENT_CONF=/nonexistent \
            CP2AA_PROC_ROUTE=/nonexistent \
            "$root/usr/local/sbin/cp2aa-wifi-mode" status \
            | grep -Fx '{"mode":"ap","ssid":"OPi-CP2AA","ip":"","bnep_up":true,"bnep_ip":"192.168.44.50","online":false,"route_dev":""}'
        rm -rf "$verify_dir/mock_net"
        mock_addr_file="$verify_dir/mock_addr_bt"
        printf '35:DA:9A:F9:56:C0\n' > "$mock_addr_file"
        CP2AA_MOCK=1 CP2AA_ADDR_BT_PATH="$mock_addr_file" "$root/usr/local/sbin/cp2aa-bt-addr-fix"
        test "$(wc -c < "$mock_addr_file")" -eq 18
        cmp -s "$mock_addr_file" <(printf '36:DA:9A:F9:56:C0\n')
        printf '00:00:00:00:00:00\n' > "$mock_addr_file"
        CP2AA_MOCK=1 CP2AA_ADDR_BT_PATH="$mock_addr_file" "$root/usr/local/sbin/cp2aa-bt-addr-fix"
        test "$(wc -c < "$mock_addr_file")" -eq 18
        cmp -s "$mock_addr_file" <(printf '02:00:00:00:00:00\n')
        printf '34:DA:9A:F9:56:C0\n' > "$mock_addr_file"
        CP2AA_MOCK=1 CP2AA_ADDR_BT_PATH="$mock_addr_file" "$root/usr/local/sbin/cp2aa-bt-addr-fix"
        test "$(wc -c < "$mock_addr_file")" -eq 18
        cmp -s "$mock_addr_file" <(printf '34:DA:9A:F9:56:C0\n')
        rm -f "$mock_addr_file"
        qemu_bin=$(command -v qemu-aarch64-static || echo /usr/bin/qemu-aarch64-static)
        test -x "$qemu_bin"
        if [ -x "$root/usr/bin/qemu-aarch64-static" ]; then
            verify_chroot_python "$root"
        else
            mkdir -p "$verify_dir/yt_tmp" "$verify_dir/yt_merged"
            mount -t tmpfs tmpfs "$verify_dir/yt_tmp"
            mkdir -p "$verify_dir/yt_tmp/upper" "$verify_dir/yt_tmp/work"
            mount -t overlay overlay -o "lowerdir=$root,upperdir=$verify_dir/yt_tmp/upper,workdir=$verify_dir/yt_tmp/work" "$verify_dir/yt_merged"
            mkdir -p "$verify_dir/yt_merged/usr/bin"
            cp "$qemu_bin" "$verify_dir/yt_merged/usr/bin/qemu-aarch64-static"
            verify_chroot_python "$verify_dir/yt_merged"
            umount "$verify_dir/yt_merged"
            umount "$verify_dir/yt_tmp"
        fi
        ;;
esac
grep -qx 'carplay' "$verify_dir/boot/cp2aa-mode.txt"
grep -qx 'ssid=OPi-CP2AA' "$root/etc/hostapd/wlan0.conf"
grep -q 'overlayroot="tmpfs' "$root/etc/overlayroot.conf"
test -s "$verify_dir/boot/overlay-user/sun50i-h616-opi-zero2-carplay-otg.dtbo"
test -L "$root/etc/systemd/system/multi-user.target.wants/cp2aa-daemon.service"
test -L "$root/etc/systemd/system/multi-user.target.wants/cp2aa-wifi-ap.service"
test -n "$(find "$root/lib/modules" -name 'sprdwl_ng.ko*' -print -quit)"
test -n "$(find "$root/lib/modules" -name 'usb_f_uac1.ko*' -print -quit)"
test -x "$root/usr/bin/curl"
test -x "$root/usr/bin/ping"
qemu-aarch64-static -L "$root" "$root/usr/local/bin/cp2aa-daemon" --version | grep -Fx "cp2aa-daemon $expected_version"
sha256sum "$root/usr/local/bin/cp2aa-daemon" "$root/usr/local/bin/cp2aa-ctl"
echo 'PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files'
