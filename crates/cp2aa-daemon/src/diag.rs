//! Diagnostic `.log` bundle: daemon scrollback + system state, for pasting back into Claude Code.

use crate::logbus::LogBus;
use crate::state::Telemetry;
use std::process::Command;

/// Commands whose output is captured into the bundle (best-effort; missing tools are noted).
const COMMANDS: &[(&str, &[&str])] = &[
    ("periodic health and link counters", &["cat", "/data/logs/CP2AA-HEALTH.log"]),
    ("previous health counters", &["cat", "/data/logs/CP2AA-HEALTH.log.previous"]),
    ("persistent daemon log", &["cat", "/data/logs/CP2AA-DAEMON.log"]),
    ("previous daemon log", &["cat", "/data/logs/CP2AA-DAEMON.log.previous"]),
    ("boot diagnostics and storage", &["cat", "/data/logs/CP2AA-DIAG.txt"]),
    ("carplay runtime config", &["cat", "/data/carplay.conf"]),
    ("carplay auto-step state", &["cat", "/data/carplay-auto.state"]),
    ("usbmon bus 1 capture", &["cat", "/data/logs/CP2AA-USBMON.log"]),
    ("early USB/kernel snapshots", &["cat", "/data/logs/CP2AA-USB.log"]),
    ("persistent handshake log", &["cat", "/data/logs/CP2AA-CARPLAY.log"]),
    ("boot handshake log", &["cat", "/boot/CP2AA-CARPLAY.log"]),
    ("gadget audio module", &["sh", "-c", "lsmod | grep -E 'uac1|u_audio|libcomposite|usb_f_fs'"]),
    ("journalctl -b -n 400 -u cp2aa-daemon", &["journalctl", "-b", "-n", "400", "-u", "cp2aa-daemon"]),
    ("dmesg | tail", &["sh", "-c", "dmesg | tail -n 200"]),
    ("lsusb -t", &["lsusb", "-t"]),
    ("ip -d addr", &["ip", "-d", "addr"]),
    ("ip neigh", &["ip", "neigh"]),
    ("ip rule", &["ip", "rule"]),
    ("ip -4 route show table all", &["ip", "-4", "route", "show", "table", "all"]),
    ("ip -6 route show table all", &["ip", "-6", "route", "show", "table", "all"]),
    ("configfs tree", &["sh", "-c", "find /sys/kernel/config/usb_gadget -maxdepth 3 2>/dev/null"]),
    ("usb-mode", &["cat", "/run/cp2aa/usb-mode"]),
    // Did the head unit (USB host) actually enumerate+configure our gadget?
    //   "configured" = host set a config (iPhone recognised); "not attached"/"default"/"addressed"
    //   = host is not (yet) talking to us. The bound UDC and VBUS/role knobs help tell power vs data.
    ("udc state", &["sh", "-c", "for d in /sys/class/udc/*; do echo \"$(basename $d): state=$(cat $d/state 2>/dev/null) speed=$(cat $d/current_speed 2>/dev/null)\"; done"]),
    ("gadget UDC binding", &["sh", "-c", "cat /sys/kernel/config/usb_gadget/*/UDC 2>/dev/null"]),
    ("usb role", &["sh", "-c", "for r in /sys/class/usb_role/*/role; do echo \"$r: $(cat $r 2>/dev/null)\"; done"]),
    // Where can we force the musb into peripheral? List every role/mode knob + extcon the board exposes.
    ("musb role/mode knobs", &["sh", "-c",
        "echo '[usb_role]'; ls -l /sys/class/usb_role/ 2>/dev/null; \
         echo '[debugfs musb]'; ls -l /sys/kernel/debug/musb-hdrc* 2>/dev/null; \
         echo '[debugfs mode]'; cat /sys/kernel/debug/musb-hdrc*/mode 2>/dev/null; \
         echo '[any usb mode files]'; find /sys/devices/platform/soc -maxdepth 5 \\( -name mode -o -name usb0_mode -o -name dr_mode \\) -path '*usb*' 2>/dev/null -exec sh -c 'echo \"$1 = $(cat $1 2>/dev/null)\"' _ {} \\; ; \
         echo '[extcon]'; for e in /sys/class/extcon/*; do [ -e \"$e/name\" ] && echo \"$e: $(cat $e/name) state=$(cat $e/state 2>/dev/null)\"; done"]),
];

pub fn build_bundle(logs: &LogBus, telem: &Telemetry) -> String {
    let mut s = String::new();
    s.push_str("==== OPi-CP2AA diagnostic bundle ====\n");
    s.push_str(&format!(
        "telemetry: {}\n\n",
        serde_json::to_string_pretty(telem).unwrap_or_default()
    ));

    let zones = crate::state::read_thermal_zones();
    s.push_str("==== thermal zones ====\n");
    if zones.is_empty() {
        s.push_str("[unavailable]\n\n");
    } else {
        for (name, c) in &zones {
            s.push_str(&format!("{name}: {c:.1} C\n"));
        }
        s.push('\n');
    }

    s.push_str("==== daemon log (in-RAM scrollback) ====\n");
    s.push_str(&logs.as_text());
    s.push('\n');

    for (title, argv) in COMMANDS {
        s.push_str(&format!("\n==== {title} ====\n"));
        match Command::new(argv[0]).args(&argv[1..]).output() {
            Ok(out) => {
                s.push_str(&String::from_utf8_lossy(&out.stdout));
                if !out.stderr.is_empty() {
                    s.push_str(&format!(
                        "[stderr] {}",
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            }
            Err(e) => s.push_str(&format!("[unavailable: {e}]\n")),
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use carplay_target::UsbMode;

    #[test]
    fn bundle_has_header_and_logs() {
        let bus = LogBus::new(8);
        bus.push("INFO", "boot", "hello-bundle".into());
        let telem = crate::state::SharedState::new(UsbMode::CarPlay, 30).telemetry();
        let b = build_bundle(&bus, &telem);
        assert!(b.contains("diagnostic bundle"));
        assert!(b.contains("hello-bundle"));
        assert!(b.contains("telemetry:"));
    }
}
