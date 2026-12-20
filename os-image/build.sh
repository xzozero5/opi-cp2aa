#!/usr/bin/env bash
# Runs inside docker/Dockerfile.armbian (see `make build-image`).
# Produces dist/opi-cp2aa-<date>.img.xz for the Orange Pi Zero 2.
set -euo pipefail

WORK=/work
ARMBIAN=/armbian
VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$WORK/Cargo.toml" | head -n1)
[ -n "$VERSION" ] || { echo 'Workspace version missing' >&2; exit 1; }

# 1. userpatches: board config, kernel fragment, DT overlay, customize-image hook, rootfs overlay
rm -rf "$ARMBIAN/userpatches"
mkdir -p "$ARMBIAN/userpatches/overlay"
cp -a "$WORK/os-image/config/userpatches/." "$ARMBIAN/userpatches/"
cp -a "$WORK/os-image/overlay/." "$ARMBIAN/userpatches/overlay/rootfs/"
mkdir -p "$ARMBIAN/userpatches/overlay/rootfs/usr/local/bin"
install -m 0755 "$WORK/dist/cp2aa-daemon" "$WORK/dist/cp2aa-ctl" \
        "$ARMBIAN/userpatches/overlay/rootfs/usr/local/bin/"
cp "$WORK/os-image/config/dts/"*.dts "$ARMBIAN/userpatches/overlay/"
install -m 0755 "$WORK/scripts/car-test.sh" \
    "$ARMBIAN/userpatches/overlay/rootfs/usr/local/sbin/cp2aa-car-test"
mkdir -p "$ARMBIAN/userpatches/overlay/rootfs/usr/share/cp2aa"
mkdir -p "$ARMBIAN/userpatches/overlay/rootfs/usr/share/licenses/cp2aa/google-libsbc"
install -m 0644 "$WORK/crates/aa-sink/vendor/google-libsbc/LICENSE" \
    "$WORK/crates/aa-sink/vendor/google-libsbc/UPSTREAM.md" \
    "$ARMBIAN/userpatches/overlay/rootfs/usr/share/licenses/cp2aa/google-libsbc/"
if [ -f "$WORK/dist/aa-cert/headunit.crt" ] && [ -f "$WORK/dist/aa-cert/headunit.key" ]; then
    mkdir -p "$ARMBIAN/userpatches/overlay/rootfs/etc/cp2aa/aa"
    install -m 0644 "$WORK/dist/aa-cert/headunit.crt" \
        "$ARMBIAN/userpatches/overlay/rootfs/etc/cp2aa/aa/headunit.crt"
    install -m 0600 "$WORK/dist/aa-cert/headunit.key" \
        "$ARMBIAN/userpatches/overlay/rootfs/etc/cp2aa/aa/headunit.key"
fi
bundle_apk=0
case "$VERSION" in
    0.7.*)
        if [ -f "$WORK/dist/cp2aa-companion.apk" ]; then
            bundle_apk=1
            install -m 0644 "$WORK/dist/cp2aa-companion.apk" \
                "$ARMBIAN/userpatches/overlay/rootfs/usr/share/cp2aa/cp2aa-companion.apk"
        fi
        ;;
esac
{
    echo "OPi-CP2AA v$VERSION Production Appliance ROM"
    echo 'Board: Orange Pi Zero 2 (H616)'
    echo 'Default: carplay mode, embedded H.264 standby HUD'
    sha256sum "$WORK/dist/cp2aa-daemon" "$WORK/dist/cp2aa-ctl"
    if [ "$bundle_apk" -eq 1 ]; then
        sha256sum "$WORK/dist/cp2aa-companion.apk"
    fi
} > "$ARMBIAN/userpatches/overlay/rootfs/usr/share/cp2aa/RELEASE.txt"

# 2. Force fresh uInitrd regeneration so busybox + overlay.ko are always embedded, then build
rm -rf "$ARMBIAN/cache/initrd/"*
cd "$ARMBIAN"
./compile.sh opi-cp2aa \
    KERNEL_CONFIGURE=no \
    COMPRESS_OUTPUTIMAGE=sha,xz \
    SHARE_LOG=no

mkdir -p "$WORK/dist"
img_xz=$(ls -1 output/images/*.img.xz | head -n1)
out_name="OPi-CP2AA-v${VERSION}-orangepizero2.img.xz"
cp -v "$img_xz" "$WORK/dist/$out_name"
(cd "$WORK/dist" && sha256sum "$out_name" > "${out_name}.sha256")
