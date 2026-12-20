#!/bin/sh
# Enable a persistent MG3 screen/handshake test or export evidence to the boot partition.
# Run as root on the Orange Pi: sh car-test.sh start | export
set -eu
[ "$(id -u)" = 0 ] || { echo 'Run on the Orange Pi as root' >&2; exit 1; }
case "${1:-start}" in
    start)
        modprobe usb_f_uac1
        mkdir -p /data/logs
        if [ -f /data/daemon.env ] && [ ! -f /data/daemon.env.before-car-test ]; then
            cp /data/daemon.env /data/daemon.env.before-car-test
        fi
        # EnvironmentFile affects only the bridge daemon, never Wi-Fi or SSH.
        printf 'CP2AA_ARGS=--test-pattern\n' > /data/daemon.env.new
        mv /data/daemon.env.new /data/daemon.env
        sync
        systemctl restart cp2aa-daemon
        echo 'MG3 test enabled. Connect USB-C to the car, wait 60 seconds, then export logs.'
        ;;
    export)
        exec 9>/run/cp2aa-log-export.lock
        flock -n 9 || { echo 'Another export is in progress' >&2; exit 1; }
        mount -o remount,rw /boot
        trap 'sync; mount -o remount,ro /boot' EXIT
        OUT=/boot/CP2AA-TEST
        mkdir -p "$OUT"
        journalctl -b -u cp2aa-daemon --no-pager > "$OUT/journal.txt" 2>&1 || true
        dmesg > "$OUT/dmesg.txt" 2>&1 || true
        ip -d addr > "$OUT/network.txt" 2>&1 || true
        lsusb -t > "$OUT/usb-tree.txt" 2>&1 || true
        cp /data/logs/CP2AA-CARPLAY.log "$OUT/handshake.log" 2>/dev/null || true
        cp /data/logs/CP2AA-USB.log "$OUT/usb-snapshots.log" 2>/dev/null || true
        cp /data/logs/CP2AA-USBMON.log "$OUT/usbmon.log" 2>/dev/null || true
        cp /data/carplay-auto.state "$OUT/carplay-auto.state" 2>/dev/null || true
        cp /data/logs/CP2AA-DIAG.txt "$OUT/boot-diagnostics.txt" 2>/dev/null || true
        cp /data/logs/CP2AA-HEALTH.log "$OUT/health.log" 2>/dev/null || true
        cp /data/logs/CP2AA-HEALTH.log.previous "$OUT/health.previous.log" 2>/dev/null || true
        curl --max-time 20 -fsS http://127.0.0.1/api/logbundle -o "$OUT/bundle.log" || true
        curl --max-time 5 -fsS http://127.0.0.1/api/status -o "$OUT/status.json" || true
        sync
        echo "Logs exported to $OUT. Copy CP2AA-TEST from the SD boot partition."
        ;;
    *) echo 'Usage: sh car-test.sh start | export' >&2; exit 2 ;;
esac
