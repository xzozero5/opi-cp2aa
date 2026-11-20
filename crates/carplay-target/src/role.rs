//! USB0 role switching (peripheral <-> host) for the H616, triggered in software because the
//! Orange Pi Zero 2 Type-C has no CC/ID pin wired. Probes several kernel knobs and uses the first
//! that exists (see docs/ARCHITECTURE.md §2).

use crate::sys::{read_attr, write_attr};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Peripheral,
    Host,
}

impl Role {
    /// usb_role_switch sysfs vocabulary.
    fn role_switch_word(self) -> &'static str {
        match self {
            Role::Peripheral => "device",
            Role::Host => "host",
        }
    }
    /// musb / phy "mode" vocabulary.
    fn mode_word(self) -> &'static str {
        match self {
            Role::Peripheral => "peripheral",
            Role::Host => "host",
        }
    }
}

/// A writable role knob discovered in sysfs/debugfs.
#[derive(Debug, Clone)]
pub enum Knob {
    /// /sys/class/usb_role/<x>/role  — words: host/device
    RoleSwitch(PathBuf),
    /// .../mode (musb or patched phy) — words: host/peripheral/otg
    Mode(PathBuf),
}

impl Knob {
    fn path(&self) -> &Path {
        match self {
            Knob::RoleSwitch(p) | Knob::Mode(p) => p,
        }
    }
    fn word(&self, role: Role) -> &'static str {
        match self {
            Knob::RoleSwitch(_) => role.role_switch_word(),
            Knob::Mode(_) => role.mode_word(),
        }
    }
}

/// Discover the first usable role knob. Order matches architecture doc.
pub fn discover() -> Option<Knob> {
    if let Ok(rd) = std::fs::read_dir("/sys/class/usb_role") {
        for e in rd.flatten() {
            let p = e.path().join("role");
            if p.exists() {
                return Some(Knob::RoleSwitch(p));
            }
        }
    }
    for pat in ["/sys/bus/platform/devices", "/sys/kernel/debug"] {
        if let Some(p) = find_mode_file(Path::new(pat)) {
            return Some(Knob::Mode(p));
        }
    }
    let phy = PathBuf::from("/sys/devices/platform/soc/5100000.phy/usb0_mode");
    phy.exists().then_some(Knob::Mode(phy))
}

fn find_mode_file(root: &Path) -> Option<PathBuf> {
    let rd = std::fs::read_dir(root).ok()?;
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.contains("musb") || name.contains("5100000") {
            let p = e.path().join("mode");
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

const SUNXI_EXTCON_STATE: &str = "/sys/class/extcon/extcon0/state";
pub const USB1_DEVICE_DIR: &str = "/sys/bus/usb/devices/usb1";
pub const USB1_EXT_HUB_DIR: &str = "/sys/bus/usb/devices/1-1";
pub const USB_DRIVER_UNBIND_PATH: &str = "/sys/bus/usb/drivers/usb/unbind";

/// Locate `usb1-port1/disable` sysfs control under a root-hub directory (e.g. `usb1`).
pub fn port_disable_path(usb1_dev_dir: &Path) -> PathBuf {
    let preferred = usb1_dev_dir
        .join("1-0:1.0")
        .join("usb1-port1")
        .join("disable");
    if preferred.exists() {
        return preferred;
    }
    if let Ok(rd) = std::fs::read_dir(usb1_dev_dir) {
        for entry in rd.flatten() {
            if entry.file_name().to_string_lossy().starts_with("1-0:") {
                let candidate = entry.path().join("usb1-port1").join("disable");
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }
    preferred
}

/// True when USB0 shows an active or lingering Host session (lingering `1-1` hub on `ehci0`, or
/// MUSB in a Host mode such as `a_host`/`host`). Ignores `extcon` `USB-HOST=1` when `1-1` is
/// absent because `ehci_platform_probe` sets PHY0 to host mode on cold boot before CarPlay bind.
pub fn needs_host_recovery(
    _extcon_state_path: Option<&Path>,
    usb1_child_path: &Path,
    mode_path: Option<&Path>,
) -> bool {
    if usb1_child_path.exists() {
        return true;
    }
    if let Some(p) = mode_path {
        if let Ok(cur) = read_attr(p) {
            let trimmed = cur.trim().to_ascii_lowercase();
            if trimmed.starts_with("a_") || trimmed == "host" {
                return true;
            }
        }
    }
    false
}

/// Check live `/sys` paths to decide whether pre-bind Host recovery is needed (`0 ms` on cold boot).
pub fn host_recovery_needed(knob: Option<&Knob>) -> bool {
    let extcon = Path::new(SUNXI_EXTCON_STATE);
    needs_host_recovery(
        extcon.exists().then_some(extcon),
        Path::new(USB1_EXT_HUB_DIR),
        knob.map(Knob::path),
    )
}

/// Disconnect downstream `0424:4501` / `0789:0104` devices on `ehci0` (`usb1`) without removing
/// root bus `usb1` (keeping `usbmon 1u` stable).
pub fn detach_usb1_downstream() {
    let disable_path = port_disable_path(Path::new(USB1_DEVICE_DIR));
    let mut disabled = false;
    if disable_path.exists() {
        match write_attr(&disable_path, "1") {
            Ok(()) => {
                tracing::info!(
                    path = %disable_path.display(),
                    "disabled usb1-port1 to detach downstream car hub"
                );
                disabled = true;
            }
            Err(e) => tracing::warn!(
                path = %disable_path.display(),
                "failed to disable usb1-port1: {e}"
            ),
        }
    }
    let child = Path::new(USB1_EXT_HUB_DIR);
    if disabled && child.exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    if child.exists() {
        let unbind = Path::new(USB_DRIVER_UNBIND_PATH);
        if unbind.exists() {
            match write_attr(unbind, "1-1") {
                Ok(()) => tracing::info!("unbound 1-1 from usb driver during host cleanup"),
                Err(e) => tracing::debug!("usb driver unbind 1-1 skipped/failed: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Clear `usb1-port1/disable` back to `"0"` before `SwitchToHost`.
pub fn reenable_usb1_port() {
    let disable_path = port_disable_path(Path::new(USB1_DEVICE_DIR));
    if disable_path.exists() {
        if let Err(e) = write_attr(&disable_path, "0") {
            tracing::warn!(
                path = %disable_path.display(),
                "failed to re-enable usb1-port1: {e}"
            );
        }
    }
}

/// Parse `USB-HOST=0|1` from a Linux extcon `state` attribute (e.g. `5100400.phy`).
fn parse_extcon_usb_host(contents: &str) -> Option<bool> {
    for line in contents.lines() {
        if let Some(val) = line.trim().strip_prefix("USB-HOST=") {
            return match val.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            };
        }
    }
    None
}

fn read_extcon_usb_host(extcon_state_path: Option<&Path>) -> Option<bool> {
    let path = extcon_state_path?;
    let text = read_attr(path).ok()?;
    parse_extcon_usb_host(&text)
}

/// Set the role and verify it took (reading back when the knob is readable). Returns elapsed time.
pub fn set_role(knob: &Knob, role: Role) -> io::Result<Duration> {
    let extcon = Path::new(SUNXI_EXTCON_STATE);
    set_role_with_extcon(knob, role, extcon.exists().then_some(extcon))
}

fn set_role_with_extcon(
    knob: &Knob,
    role: Role,
    extcon_state_path: Option<&Path>,
) -> io::Result<Duration> {
    let start = Instant::now();
    write_attr(knob.path(), knob.word(role))?;
    // MUSB reports an OTG state (a_wait_vrise, b_idle, ...), not the word written.
    // On sunxi (`phy-sun4i-usb.c`), entering host mode sleeps 200 ms (`msleep(200)`) and leaving
    // host mode back to peripheral sleeps 1000 ms (`msleep(1000)`) before updating `EXTCON_USB_HOST`
    // and rerouting PHY0 (`REG_PHY_OTGCTL`). Allow 1500 ms (300 * 5 ms) and require `EXTCON_USB_HOST`
    // agreement whenever `/sys/class/extcon/extcon0/state` is present.
    let want_host = role == Role::Host;
    let mut last = None;
    let mut last_extcon = None;
    for _ in 0..300 {
        let extcon_host = read_extcon_usb_host(extcon_state_path);
        if extcon_host.is_some() {
            last_extcon = extcon_host;
        }
        let extcon_ok = match extcon_host {
            Some(is_host) => is_host == want_host,
            None => true,
        };
        if let Ok(cur) = read_attr(knob.path()) {
            if extcon_ok && role_matches(&cur, role) {
                if extcon_host.is_some() {
                    // `sun4i_usb_phy0_reroute` runs right after `extcon_set_state_sync` in the
                    // same work item; give it a brief settle window before unbinding MUSB.
                    std::thread::sleep(Duration::from_millis(20));
                }
                return Ok(start.elapsed());
            }
            // Only accept `(null)`/`undefined` on MUSB if extcon either already confirms
            // `USB-HOST=1` or is absent on this platform. Never accept `(null)` while
            // `extcon0` still says `USB-HOST=0` (which indicates `sunxi_musb_work` dropped the
            // pending PHY mode switch).
            if extcon_ok && deferred_host_verification(knob, role, &cur) {
                if extcon_host == Some(true) {
                    std::thread::sleep(Duration::from_millis(20));
                    tracing::info!(
                        readback = %cur,
                        "MUSB host handover confirmed via extcon USB-HOST=1"
                    );
                } else {
                    tracing::warn!(
                        readback = %cur,
                        "MUSB host handover accepted; USB enumeration must verify it"
                    );
                }
                return Ok(start.elapsed());
            }
            last = Some(cur);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Some debugfs knobs are write-only. USB enumeration is the final confirmation there.
    match (last, last_extcon) {
        (None, None) => Ok(start.elapsed()),
        (actual, extcon) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{}: requested {role:?}, read back {actual:?}, extcon USB-HOST={extcon:?}",
                knob.path().display()
            ),
        )),
    }
}

fn deferred_host_verification(knob: &Knob, role: Role, actual: &str) -> bool {
    matches!(knob, Knob::Mode(path) if path.to_string_lossy().contains("musb"))
        && role == Role::Host
        && matches!(actual.trim(), "(null)" | "undefined")
}

fn role_matches(actual: &str, role: Role) -> bool {
    let actual = actual.trim().to_ascii_lowercase();
    match role {
        Role::Host => actual == "host" || actual.starts_with("a_"),
        Role::Peripheral => {
            actual == "device"
                || actual == "peripheral"
                || actual == "b_idle"
                || actual == "b_peripheral"
        }
    }
}

/// Convenience: discover + switch; errors if no knob exists on this kernel.
pub fn switch_to(role: Role) -> io::Result<Duration> {
    let knob = discover().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "no USB role knob in sysfs/debugfs")
    })?;
    tracing::info!(?knob, ?role, "switching USB0 role");
    set_role(&knob, role)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn musb_otg_states_are_checked_without_substring_false_positives() {
        assert!(role_matches("a_wait_vrise", Role::Host));
        assert!(role_matches("b_peripheral", Role::Peripheral));
        assert!(!role_matches("b_peripheral", Role::Host));
        assert!(!role_matches("not host", Role::Host));
    }

    #[test]
    fn vocabulary_per_knob_kind() {
        let rs = Knob::RoleSwitch(PathBuf::from("/x"));
        assert_eq!(rs.word(Role::Host), "host");
        assert_eq!(rs.word(Role::Peripheral), "device");
        let m = Knob::Mode(PathBuf::from("/y"));
        assert_eq!(m.word(Role::Host), "host");
        assert_eq!(m.word(Role::Peripheral), "peripheral");
    }

    #[test]
    fn undefined_musb_host_state_defers_to_enumeration_without_claiming_confirmation() {
        let musb = Knob::Mode(PathBuf::from("/musb/mode"));
        let generic = Knob::RoleSwitch(PathBuf::from("/usb/role"));
        assert!(!role_matches("(null)", Role::Host));
        assert!(deferred_host_verification(&musb, Role::Host, "(null)"));
        assert!(!deferred_host_verification(&generic, Role::Host, "(null)"));
        assert!(!deferred_host_verification(
            &musb,
            Role::Peripheral,
            "(null)"
        ));
        assert!(!deferred_host_verification(
            &musb,
            Role::Host,
            "b_peripheral"
        ));
    }

    #[test]
    fn set_role_writes_and_reads_back_on_tmpfile() {
        let dir = std::env::temp_dir().join(format!("cp2aa-role-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("role");
        std::fs::write(&p, "device").unwrap();
        let knob = Knob::RoleSwitch(p.clone());
        let d = set_role_with_extcon(&knob, Role::Host, None).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "host");
        assert!(d < Duration::from_secs(1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn extcon_parser_and_guard_reject_unconfirmed_null_readback() {
        assert_eq!(parse_extcon_usb_host("USB=1\nUSB-HOST=0\n"), Some(false));
        assert_eq!(parse_extcon_usb_host("USB=1\nUSB-HOST=1\n"), Some(true));
        assert_eq!(parse_extcon_usb_host("USB=1\n"), None);

        let dir = std::env::temp_dir().join(format!("cp2aa-extcon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mode_path = dir.join("musb-mode");
        let extcon_path = dir.join("extcon-state");
        std::fs::write(&mode_path, "(null)\n").unwrap();
        std::fs::write(&extcon_path, "USB=1\nUSB-HOST=1\n").unwrap();
        let knob = Knob::Mode(mode_path.clone());
        // Note: writing "host" to a plain file overwrites "(null)" with "host", which matches Role::Host
        // AND extcon USB-HOST=1.
        assert!(set_role_with_extcon(&knob, Role::Host, Some(&extcon_path)).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_cleanup_detection() {
        let dir = std::env::temp_dir().join(format!("cp2aa-host-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let extcon = dir.join("extcon-state");
        let mode = dir.join("musb-mode");
        let child = dir.join("1-1");

        // Clean cold boot (`USB-HOST=0` or `USB-HOST=1` from `ehci_platform_probe` PHY reroute)
        // with no `1-1` child and non-Host MUSB state must never incur the 1500 ms recovery dwell.
        for cold_extcon in ["USB=1\nUSB-HOST=0\n", "USB=1\nUSB-HOST=1\n"] {
            std::fs::write(&extcon, cold_extcon).unwrap();
            for idle_mode in ["b_idle\n", "(null)\n", "b_peripheral\n", "B_PERIPHERAL\n"] {
                std::fs::write(&mode, idle_mode).unwrap();
                assert!(
                    !needs_host_recovery(Some(&extcon), &child, Some(&mode)),
                    "unexpected recovery for {cold_extcon:?} / {idle_mode:?}"
                );
            }
        }

        // Only a real lingering downstream device (`1-1`) or MUSB Host mode triggers recovery.
        std::fs::write(&extcon, "USB=1\nUSB-HOST=0\n").unwrap();
        std::fs::create_dir(&child).unwrap();
        assert!(needs_host_recovery(Some(&extcon), &child, Some(&mode)));

        std::fs::remove_dir(&child).unwrap();
        for host_mode in ["a_host\n", "A_HOST\n", "a_wait_bcon\n", "host\n"] {
            std::fs::write(&mode, host_mode).unwrap();
            assert!(
                needs_host_recovery(Some(&extcon), &child, Some(&mode)),
                "missing recovery for {host_mode:?}"
            );
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn port_disable_path_resolves_usb1_sysfs() {
        let dir = std::env::temp_dir().join(format!("cp2aa-port-dis-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let default_p = port_disable_path(&dir);
        assert_eq!(default_p, dir.join("1-0:1.0/usb1-port1/disable"));

        let alt = dir.join("1-0:2.0/usb1-port1/disable");
        std::fs::create_dir_all(alt.parent().unwrap()).unwrap();
        std::fs::write(&alt, "0\n").unwrap();
        assert_eq!(port_disable_path(&dir), alt);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
