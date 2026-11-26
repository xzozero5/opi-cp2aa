#!/bin/bash
# Armbian hook: runs chrooted inside the image after packages are installed.
# Args: $RELEASE $LINUXFAMILY $BOARD $BUILD_DESKTOP $ARCH
set -euxo pipefail

# 1. Root FS overlay (systemd units, hostapd/dnsmasq, sshd drop-ins, scripts, daemon binaries)
cp -a /tmp/overlay/rootfs/. /
while IFS= read -r -d '' d; do
    rel=${d#/tmp/overlay/rootfs}
    chmod 0755 "${rel:-/}"
done < <(find /tmp/overlay/rootfs -type d -print0)
chmod 0755 /usr/local/sbin/* /usr/local/bin/*
chmod 0755 /usr/local/sbin/cp2aa-wifi-mode /usr/local/sbin/cp2aa-bt-addr-fix
chmod 0755 /etc/systemd/system/aw859a-bluetooth.service.d

# 2. Device tree overlay
mkdir -p /boot/overlay-user
if command -v dtc >/dev/null; then
    dtc -@ -I dts -O dtb -o /boot/overlay-user/sun50i-h616-opi-zero2-carplay-otg.dtbo \
        /tmp/overlay/sun50i-h616-opi-zero2-carplay-otg.dts
fi
grep -q '^user_overlays=' /boot/armbianEnv.txt \
    && sed -i 's/^user_overlays=.*/user_overlays=sun50i-h616-opi-zero2-carplay-otg/' /boot/armbianEnv.txt \
    || echo 'user_overlays=sun50i-h616-opi-zero2-carplay-otg' >> /boot/armbianEnv.txt
# Quiet + fast boot, console stays on ttyS0 (passive UART fallback)
sed -i 's/^verbosity=.*/verbosity=0/' /boot/armbianEnv.txt
grep -q '^extraargs=' /boot/armbianEnv.txt \
    || echo 'extraargs=quiet loglevel=3 systemd.show_status=false' >> /boot/armbianEnv.txt

# 3. USB mode file on the FAT boot partition (editable from any computer)
[ -f /boot/cp2aa-mode.txt ] || install -m 0644 /usr/share/cp2aa/cp2aa-mode.txt.default /boot/cp2aa-mode.txt
install -m 0644 /usr/share/cp2aa/RELEASE.txt /boot/CP2AA-RELEASE.txt

# 3b. GUARDRAIL 2: IPQoS 0x00 directly in the main configs too (drop-ins exist in overlay)
grep -q '^IPQoS' /etc/ssh/sshd_config || echo 'IPQoS 0x00' >> /etc/ssh/sshd_config
grep -q '^ *IPQoS' /etc/ssh/ssh_config || printf 'Host *\n    IPQoS 0x00\n' >> /etc/ssh/ssh_config
mkdir -p /usr/share/doc/cp2aa
chmod 0644 /etc/systemd/system/hostapd@wlan0.service.d/10-cp2aa.conf \
    /etc/systemd/system/bluetooth.service.d/10-cp2aa.conf \
    /etc/systemd/system/aw859a-bluetooth.service.d/10-cp2aa-addr.conf \
    /etc/systemd/resolved.conf.d/10-cp2aa.conf \
    /etc/systemd/journald.conf.d/10-cp2aa.conf /etc/systemd/system/cp2aa-*.service \
    /etc/systemd/system/dnsmasq-cp2aa@.service /etc/systemd/network/* \
    /etc/systemd/network/05-eth0.network /etc/systemd/network/24-br-pan.netdev \
    /etc/systemd/network/24-br-pan.network /etc/systemd/network/25-bnep.network \
    /etc/udev/rules.d/*.rules /etc/sysctl.d/90-cp2aa.conf \
    /etc/initramfs-tools/conf.d/* /etc/initramfs-tools/modules \
    /etc/hostapd/wlan0.conf /etc/bluetooth/main.conf /etc/modules-load.d/cp2aa-bt.conf /etc/cp2aa/*.conf \
    /etc/avahi/services/cp2aa.service \
    /etc/ssh/sshd_config.d/10-cp2aa.conf /etc/ssh/ssh_config.d/10-cp2aa.conf \
    /etc/default/cpufrequtils /usr/share/cp2aa/*
if [ -d /etc/cp2aa/aa ]; then
    chmod 0755 /etc/cp2aa/aa
    [ -f /etc/cp2aa/aa/headunit.crt ] && chmod 0644 /etc/cp2aa/aa/headunit.crt
    [ -f /etc/cp2aa/aa/headunit.key ] && chmod 0600 /etc/cp2aa/aa/headunit.key
fi
[ -d /etc/bluetooth ] && chmod 0555 /etc/bluetooth

# 3c. Pin Avahi away from usb0 (persistent under working overlayroot=tmpfs)
if [ -f /etc/avahi/avahi-daemon.conf ]; then
    awk '
        BEGIN { in_srv = 0; done = 0 }
        /^\[/ {
            if (in_srv && !done) { print "allow-interfaces=wlan0,br-dev"; done = 1 }
            in_srv = (tolower($0) ~ /^\[server\]/)
            print
            next
        }
        in_srv && $0 ~ /^[#;[:space:]]*allow-interfaces=/ {
            if (!done) { print "allow-interfaces=wlan0,br-dev"; done = 1 }
            next
        }
        { print }
        END {
            if (!done) {
                if (!in_srv) print "[server]"
                print "allow-interfaces=wlan0,br-dev"
            }
        }
    ' /etc/avahi/avahi-daemon.conf > /etc/avahi/avahi-daemon.conf.tmp
    mv /etc/avahi/avahi-daemon.conf.tmp /etc/avahi/avahi-daemon.conf
    chmod 0644 /etc/avahi/avahi-daemon.conf
fi

# 3d. Prevent FAT32 /boot corruption: mount /boot ro pass 0 and drop double-comma fstab typo
if [ -f /etc/fstab ]; then
    awk '
        /^[[:space:]]*#/ || NF < 6 { print; next }
        {
            gsub(/,,+/, ",", $4)
            gsub(/^,|,$/, "", $4)
            if ($2 == "/boot" && $3 == "vfat") {
                if ($4 == "" || $4 == "defaults") {
                    $4 = "defaults,ro"
                } else if ($4 !~ /(^|,)ro(,|$)/) {
                    $4 = $4 ",ro"
                }
                $6 = "0"
            }
            print $1 "\t" $2 "\t" $3 "\t" $4 "\t" $5 "\t" $6
        }
    ' /etc/fstab > /etc/fstab.tmp
    mv /etc/fstab.tmp /etc/fstab
    chmod 0644 /etc/fstab
fi

# 3e. Built-in YouTube engine (official standalone yt-dlp zipapp; runs on Python 3 + Deno)
curl -fL --retry 3 -o /usr/share/cp2aa/yt-dlp \
    https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp
chmod 0755 /usr/share/cp2aa/yt-dlp
/usr/bin/python3 /usr/share/cp2aa/yt-dlp --version

curl -fL --retry 3 -o /tmp/deno.zip \
    https://github.com/denoland/deno/releases/latest/download/deno-aarch64-unknown-linux-gnu.zip
/usr/bin/python3 -m zipfile -e /tmp/deno.zip /usr/local/bin
chmod 0755 /usr/local/bin/deno
rm -f /tmp/deno.zip
test -s /usr/local/bin/deno

# 3f. Clean hosts NSS resolution (omit uninstalled mymachines/myhostname modules that cause EBUSY)
if [ -f /etc/nsswitch.conf ]; then
    awk '
        BEGIN { replaced = 0 }
        /^[[:space:]]*hosts:/ {
            if (!replaced) {
                print "hosts:          files dns"
                replaced = 1
            }
            next
        }
        { print }
        END {
            if (!replaced) {
                print "hosts:          files dns"
            }
        }
    ' /etc/nsswitch.conf > /etc/nsswitch.conf.tmp
    mv /etc/nsswitch.conf.tmp /etc/nsswitch.conf
    chmod 0644 /etc/nsswitch.conf
fi

# 3g. Enable UWE5622/Marlin3 Bluetooth SCO over HCI (UART) instead of unconnected PCM pins
for pskey in /lib/firmware/bt_configure_pskey.ini /lib/firmware/uwe5621ds/bt_configure_pskey.ini; do
    if [ -f "$pskey" ]; then
        sed -i -E 's/^(g_sys_sco_transmit_mode[[:space:]]*=[[:space:]]*)0/\11/' "$pskey"
    fi
done

# 4. Default root password & ensure non-empty SSH host keys without runtime armbian-firstrun
echo 'root:cp2aa' | chpasswd
rm -f /root/.not_logged_in_yet
for k in rsa ecdsa ed25519; do
    if [ ! -s "/etc/ssh/ssh_host_${k}_key" ] || [ ! -s "/etc/ssh/ssh_host_${k}_key.pub" ]; then
        rm -f "/etc/ssh/ssh_host_${k}_key" "/etc/ssh/ssh_host_${k}_key.pub"
    fi
done
find /etc/ssh -maxdepth 1 -name 'ssh_host_*' -size 0 -delete
if [ ! -s /etc/ssh/ssh_host_rsa_key ] || [ ! -s /etc/ssh/ssh_host_ecdsa_key ] || [ ! -s /etc/ssh/ssh_host_ed25519_key ]; then
    ssh-keygen -A
fi
for s in armbian-firstrun.service armbian-firstrun-config.service armbian-hardware-optimize.service; do
    systemctl disable "$s" 2>/dev/null || true
    systemctl mask "$s" 2>/dev/null || true
done

# Remove armbian-ramlog symlink (/var/log/journal -> /var/log.hdd/journal) since journald is volatile
rm -rf /var/log/journal /var/log.hdd

# 5. Services: Always-On AP stack is OS-level, decoupled from cp2aa-daemon
systemctl disable hostapd.service dnsmasq.service 2>/dev/null || true
systemctl disable serial-getty@ttyGS0.service dnsmasq-cp2aa@br-dev.service 2>/dev/null || true
systemctl disable rsyslog.service 2>/dev/null || true
systemctl mask rsyslog.service 2>/dev/null || true
systemctl disable wpa_supplicant.service 2>/dev/null || true
systemctl enable systemd-resolved.service 2>/dev/null || true
systemctl enable cp2aa-wifi-ap.service hostapd@wlan0.service dnsmasq-cp2aa@wlan0.service \
                 cp2aa-usb-mode.service cp2aa-daemon.service cp2aa-data.service \
                 cp2aa-bt-addr-fix.service cp2aa-bt-init.service bluetooth.service \
                 avahi-daemon.service ssh.service \
                 cp2aa-cpufreq.service systemd-networkd.service \
                 cp2aa-selftest.service
# We manage /data ourselves; don't let Armbian grow the rootfs over the free space
systemctl disable armbian-resize-filesystem.service 2>/dev/null || true

# 6. Boot time: drop what we don't need (FR-1.4)
for s in apt-daily.timer apt-daily-upgrade.timer man-db.timer e2scrub_all.timer \
         armbian-ramlog.service armbian-zram-config.service armbian-hardware-monitor.service \
         armbian-led-state.service keyboard-setup.service systemd-networkd-wait-online.service \
         NetworkManager-wait-online.service; do
    systemctl disable "$s" 2>/dev/null || true
    systemctl mask "$s" 2>/dev/null || true
done

# 7. Read-only root (GUARDRAIL 4): overlayroot tmpfs; /data stays writable
cat > /etc/overlayroot.conf <<'EOF'
overlayroot="tmpfs:swap=0,recurse=0"
overlayroot_cfgdisk="disabled"
EOF

mkdir -p /data
# Note: /etc/resolv.conf -> /run/systemd/resolve/resolv.conf is applied in config-opi-cp2aa.conf
# (post_post_debootstrap_tweaks__cp2aa_resolv_conf) AFTER Armbian's late apt update and post-tweaks.
exit 0
