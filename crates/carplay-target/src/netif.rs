//! CarPlay NCM link isolation. After the role switch the head unit enumerates as `enx...` /
//! `cpncm0`; we configure IPv6 link-local + isolated IPv4 (DHCPv4 or RFC 3927 `169.254.x.y/16`)
//! and pin all CarPlay routes into policy table `100` so CarPlay can never install a default
//! gateway or disturb `wlan0` (`192.168.50.0/24`) SSH / Web OTA sessions (Guardrail 2).
//!
//! This module builds exact `ip`/`sysctl` command plans so every routing rule is unit-testable.

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;

pub const CARPLAY_IF: &str = "cpncm0";
pub const CARPLAY_TABLE: u32 = 100;
/// Persistent iPhone-compatible Ethernet MAC applied to the head unit's CDC-NCM interface before
/// `ip link set up` so `AS22` sees one consistent `deviceID` / `macAddress` / `EUI-64` across boots.
pub const STABLE_CARPLAY_MAC: &str = "d0:81:7a:43:50:32";
/// iPhone/CarlinKit CDC-NCM NTB max sizes (`cdc_ncm-rascar.patch` ceilings).
pub const IPHONE_NCM_RX_MAX: &str = "12288";
pub const IPHONE_NCM_TX_MAX: &str = "15224";

/// One command (argv) in the isolation plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd(pub Vec<String>);

fn cmd(parts: &[&str]) -> Cmd {
    Cmd(parts.iter().map(|s| s.to_string()).collect())
}

/// True if `(ip, prefix_len)` overlaps the debug Wi-Fi AP subnet `192.168.50.0/24`.
pub fn subnet_overlaps_wlan0(ip: Ipv4Addr, prefix_len: u8) -> bool {
    let p = prefix_len.min(32);
    let mask_car = if p == 0 { 0u32 } else { !0u32 << (32 - p) };
    let mask_wlan = !0u32 << 8; // /24
    let common_mask = mask_car & mask_wlan;
    (u32::from(ip) & common_mask) == (u32::from(Ipv4Addr::new(192, 168, 50, 0)) & common_mask)
}

fn ipv4_network(ip: Ipv4Addr, prefix_len: u8) -> Ipv4Addr {
    let p = prefix_len.clamp(1, 32);
    let mask = !0u32 << (32 - p);
    Ipv4Addr::from(u32::from(ip) & mask)
}

/// The full plan to bring up and isolate the CarPlay NCM interface (IPv6 link-local + sysctls).
pub fn isolation_plan(iface: &str, table: u32) -> Vec<Cmd> {
    let t = table.to_string();
    vec![
        // never accept router advertisements or autoconf a default route from the head unit
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.conf.{iface}.accept_ra=0"),
        ]),
        cmd(&["sysctl", "-w", &format!("net.ipv6.conf.{iface}.autoconf=0")]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.conf.{iface}.accept_ra_defrtr=0"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.conf.{iface}.addr_gen_mode=0"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.conf.{iface}.accept_dad=0"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.conf.{iface}.dad_transmits=0"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.neigh.{iface}.delay_first_probe_time=0"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.neigh.{iface}.retrans_time_ms=100"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv6.neigh.{iface}.mcast_solicit=100"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv4.conf.{iface}.arp_ignore=1"),
        ]),
        cmd(&[
            "sysctl",
            "-w",
            &format!("net.ipv4.conf.{iface}.rp_filter=0"),
        ]),
        cmd(&["ip", "link", "set", iface, "up"]),
        // Keep the kernel's fe80::/64 and multicast routes intact in `main` while also adding
        // fe80::/64 into isolated table 100 so link-local ping/RTSP/mDNS work immediately.
        cmd(&[
            "ip",
            "-6",
            "route",
            "replace",
            "fe80::/64",
            "dev",
            iface,
            "table",
            &t,
        ]),
        // policy rules so only traffic in/out of cpncm0 consults table 100 (no default route there)
        cmd(&[
            "ip", "-6", "rule", "add", "iif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-6", "rule", "add", "oif", iface, "table", &t, "priority", "100",
        ]),
    ]
}

/// Build the isolated IPv4 address + policy-routing plan for `iface`. Never installs a default
/// route, and if the car's subnet overlaps `192.168.50.0/24` (`wlan0`), suppresses the `main`-table
/// prefix route (`noprefixroute`) so `wlan0` SSH / Web OTA stays 100% untouched.
pub fn ipv4_isolation_plan(iface: &str, ip: Ipv4Addr, prefix_len: u8, table: u32) -> Vec<Cmd> {
    let p = prefix_len.clamp(8, 30);
    let t = table.to_string();
    let cidr = format!("{ip}/{p}");
    let net_cidr = format!("{}/{p}", ipv4_network(ip, p));
    let ip_s = ip.to_string();
    let overlaps_wlan = subnet_overlaps_wlan0(ip, p);

    let mut plan = vec![
        cmd(&["ip", "-4", "addr", "flush", "dev", iface]),
        if overlaps_wlan {
            cmd(&[
                "ip",
                "-4",
                "addr",
                "add",
                &cidr,
                "brd",
                "+",
                "dev",
                iface,
                "noprefixroute",
            ])
        } else {
            cmd(&["ip", "-4", "addr", "add", &cidr, "brd", "+", "dev", iface])
        },
        cmd(&[
            "ip", "-4", "route", "replace", &net_cidr, "dev", iface, "scope", "link", "src", &ip_s,
            "table", &t,
        ]),
        cmd(&[
            "ip", "-4", "rule", "del", "from", &ip_s, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-4", "rule", "del", "iif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-4", "rule", "del", "oif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-4", "rule", "add", "from", &ip_s, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-4", "rule", "add", "iif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-4", "rule", "add", "oif", iface, "table", &t, "priority", "100",
        ]),
    ];
    if !overlaps_wlan {
        plan.push(cmd(&[
            "ip", "-4", "route", "replace", &net_cidr, "dev", iface, "scope", "link", "src", &ip_s,
            "metric", "200",
        ]));
    }
    plan
}

/// Commands to tear the isolation down (best-effort on disconnect).
pub fn teardown_plan(iface: &str, table: u32) -> Vec<Cmd> {
    let t = table.to_string();
    vec![
        cmd(&[
            "ip", "-6", "rule", "del", "iif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-6", "rule", "del", "oif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&["ip", "-6", "route", "flush", "table", &t]),
        cmd(&[
            "ip", "-4", "rule", "del", "iif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&[
            "ip", "-4", "rule", "del", "oif", iface, "table", &t, "priority", "100",
        ]),
        cmd(&["ip", "-4", "rule", "del", "table", &t, "priority", "100"]),
        cmd(&["ip", "-4", "route", "flush", "table", &t]),
    ]
}

/// Convert a `sysctl -w net.<proto>.<tree>.<iface>.<leaf>=<val>` command into a direct
/// `/proc/sys/net/...` path + value so `apply` avoids spawning 11 child processes (`~500 ms` on H616).
pub fn fast_proc_sysctl_target(argv: &[String]) -> Option<(String, &str)> {
    if argv.len() != 3 || argv[0] != "sysctl" || argv[1] != "-w" {
        return None;
    }
    let (key, val) = argv[2].split_once('=')?;
    for prefix in ["net.ipv6.conf.", "net.ipv6.neigh.", "net.ipv4.conf."] {
        if let Some(rest) = key.strip_prefix(prefix) {
            let (iface, leaf) = rest.rsplit_once('.')?;
            if !iface.is_empty() && !leaf.is_empty() && !iface.contains('/') && !leaf.contains('/')
            {
                let dir = prefix.trim_end_matches('.').replace('.', "/");
                return Some((format!("/proc/sys/{dir}/{iface}/{leaf}"), val));
            }
        }
    }
    None
}

/// Run a plan, writing `/proc/sys/net/...` sysctls directly (`<1 ms`) and falling back to
/// child process execution via `.output()` (suppressing benign `RTNETLINK` stderr spam); a failing
/// step is logged at `debug` without aborting the rest.
pub fn apply(plan: &[Cmd]) {
    for Cmd(argv) in plan {
        if let Some((proc_path, val)) = fast_proc_sysctl_target(argv) {
            if std::fs::write(&proc_path, format!("{val}\n")).is_ok() {
                tracing::debug!("netif: {proc_path} = {val}");
                continue;
            }
        }
        match Command::new(&argv[0]).args(&argv[1..]).output() {
            Ok(out) if out.status.success() => tracing::debug!("netif: {}", argv.join(" ")),
            Ok(out) => tracing::debug!(
                "netif: `{}` exited {} stderr={}",
                argv.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => tracing::warn!("netif: `{}` failed: {e}", argv.join(" ")),
        }
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
}

fn iface_is_up(sys_class_net: &Path, iface: &str) -> bool {
    let Some(raw) = read_trimmed(&sys_class_net.join(iface).join("flags")) else {
        return false;
    };
    let hex = raw.trim_start_matches("0x").trim_start_matches("0X");
    u32::from_str_radix(hex, 16)
        .map(|f| (f & 0x1) != 0)
        .unwrap_or(false)
}

/// Core implementation of [`configure_ncm_ntb_sizes`] against `sys_class_net` for testability.
/// Returns the summary string logged to `CP2AA-CARPLAY.log`.
pub fn configure_ncm_ntb_sizes_at(
    sys_class_net: &Path,
    iface: &str,
    ncm_ntb_iphone: bool,
) -> String {
    let ncm_dir = sys_class_net.join(iface).join("cdc_ncm");
    let rx_path = ncm_dir.join("rx_max");
    let tx_path = ncm_dir.join("tx_max");
    if !ncm_dir.exists() {
        return format!(
            "ncm_ntb({iface}): cdc_ncm sysfs missing (ncm_ntb_iphone={ncm_ntb_iphone})"
        );
    }
    let pre_rx = read_trimmed(&rx_path);
    let pre_tx = read_trimmed(&tx_path);
    if !ncm_ntb_iphone {
        return format!("ncm_ntb({iface}): keeping stock rx_max={pre_rx:?} tx_max={pre_tx:?}");
    }
    if iface_is_up(sys_class_net, iface) {
        let _ = Command::new("ip")
            .args(["link", "set", "dev", iface, "down"])
            .output();
    }
    let rx_res = std::fs::write(&rx_path, format!("{IPHONE_NCM_RX_MAX}\n"))
        .err()
        .map(|e| e.to_string());
    let tx_res = std::fs::write(&tx_path, format!("{IPHONE_NCM_TX_MAX}\n"))
        .err()
        .map(|e| e.to_string());
    let post_rx = read_trimmed(&rx_path);
    let post_tx = read_trimmed(&tx_path);
    format!(
        "ncm_ntb({iface}): iphone=true rx_max {:?}->{:?} (err={rx_res:?}) tx_max {:?}->{:?} (err={tx_res:?})",
        pre_rx, post_rx, pre_tx, post_tx
    )
}

/// Configure CDC-NCM `rx_max` (`12288`) and `tx_max` (`15224`) while `iface` is `DOWN` (before
/// `ip link set up`), triggering kernel `cdc_ncm_update_rxtx_max` -> `USB_CDC_SET_NTB_INPUT_SIZE`
/// (`0x21/0x86`) when `ncm_ntb_iphone` is enabled.
pub fn configure_ncm_ntb_sizes(iface: &str, ncm_ntb_iphone: bool) {
    let summary = configure_ncm_ntb_sizes_at(Path::new("/sys/class/net"), iface, ncm_ntb_iphone);
    tracing::info!("{summary}");
    crate::bringup::carplog_deferred(summary);
}

/// Apply [`STABLE_CARPLAY_MAC`] (`D0:81:7A:43:50:32`) to `iface` while the interface is still
/// `DOWN` (before `DhcpHandle::start` and `ip link set up`), ensuring Ethernet frames, EUI-64
/// `fe80::`, DHCPv4, `_carplay-ctrl._tcp`, and `SETUP /setup` share one persistent identity.
pub fn ensure_stable_carplay_mac(iface: &str) {
    if iface_mac_address(iface).as_deref() == Some("D0:81:7A:43:50:32") {
        return;
    }
    let _ = Command::new("ip")
        .args(["link", "set", "dev", iface, "down"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = Command::new("ip")
        .args(["link", "set", "dev", iface, "address", STABLE_CARPLAY_MAC])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Read the 6-byte hardware MAC address of `iface` from `/sys/class/net/<iface>/address`.
pub fn iface_mac_bytes(iface: &str) -> Option<[u8; 6]> {
    let raw = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    parse_mac_bytes(raw.trim())
}

pub fn parse_mac_bytes(text: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = text.split(':');
    for slot in &mut out {
        let p = parts.next()?;
        if p.len() != 2 {
            return None;
        }
        *slot = u8::from_str_radix(p, 16).ok()?;
    }
    if parts.next().is_some() || out == [0; 6] {
        return None;
    }
    Some(out)
}

/// Uppercase `XX:XX:XX:XX:XX:XX` hardware MAC of `iface`, used to keep Ethernet MAC, DHCPv4
/// `chaddr`, `_carplay-ctrl._tcp` `id=`, and `SETUP /setup` `deviceID`/`macAddress` identical.
pub fn iface_mac_address(iface: &str) -> Option<String> {
    let b = iface_mac_bytes(iface)?;
    Some(format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    ))
}

/// Wait up to `timeout` for the CarPlay NCM interface to appear (renamed by udev).
pub fn wait_for_iface(iface: &str, timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    let path = format!("/sys/class/net/{iface}");
    while start.elapsed() < timeout {
        if std::path::Path::new(&path).exists() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

fn scan_usb0_netif() -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/net").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(canon) = std::fs::canonicalize(entry.path()) else {
            continue;
        };
        if canon.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some("5101000.usb" | "5101400.usb" | "5100000.usb")
            )
        }) {
            return Some(name);
        }
    }
    None
}

/// Discover the actual CDC-NCM network interface created under USB0 (e.g. `enx524c1388ea5d` on MG3
/// when systemd `.link` `NamePolicy=mac` renames `usb0`). Waits for any transient `usb*` name to
/// settle via `udevadm settle` so the returned interface name does not vanish mid-setup.
pub fn discover_carplay_iface(timeout: std::time::Duration) -> Option<String> {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if let Some(name) = scan_usb0_netif() {
            if name.starts_with("usb") {
                let _ = Command::new("udevadm")
                    .args(["settle", "--timeout=2"])
                    .status();
                std::thread::sleep(std::time::Duration::from_millis(80));
                if let Some(settled) = scan_usb0_netif() {
                    return Some(settled);
                }
            }
            return Some(name);
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    None
}

/// Install a highest-priority `/run/systemd/network/01-cp2aa-carplay-ncm.network` guard matching
/// `Driver=cdc_ncm` (`Unmanaged=yes`) so Armbian's `/run/systemd/network/10-netplan-all-eth-interfaces.network`
/// never launches external DHCPv6/RA/LLMNR on the head unit's CDC-NCM interface (`enx...` / `usb0`).
pub fn install_networkd_unmanaged_guard() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let dir = std::path::Path::new("/run/systemd/network");
        if !dir.exists() && std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let link_path = dir.join("01-cp2aa-carplay-ncm.link");
        let link_content = format!(
            "# Managed exclusively by cp2aa-daemon (carplay-target::netif).\n[Match]\nDriver=cdc_ncm\n\n[Link]\nNamePolicy=kernel\nMACAddress={STABLE_CARPLAY_MAC}\n"
        );
        let link_needs_write = std::fs::read_to_string(&link_path)
            .map(|existing| existing != link_content)
            .unwrap_or(true);
        if link_needs_write && std::fs::write(&link_path, &link_content).is_ok() {
            let _ = Command::new("udevadm")
                .args(["control", "--reload"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        let net_path = dir.join("01-cp2aa-carplay-ncm.network");
        let content = "# Managed exclusively by cp2aa-daemon (carplay-target::netif).\n[Match]\nDriver=cdc_ncm\n\n[Link]\nUnmanaged=yes\n";
        let needs_write = std::fs::read_to_string(&net_path)
            .map(|existing| existing != content)
            .unwrap_or(true);
        if needs_write && std::fs::write(&net_path, content).is_ok() {
            let _ = Command::new("networkctl")
                .arg("reload")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    });
}

/// Patch `avahi-daemon.conf` text so `[server]` sets `allow-interfaces=wlan0,br-dev`, preventing
/// `opi-cp2aa.local` from colliding with `iPhone.local` on the CarPlay CDC-NCM interface (`enx...`).
pub fn patch_avahi_conf(existing: &str) -> String {
    let mut out = Vec::new();
    let mut in_server = false;
    let mut inserted = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_server && !inserted {
                out.push("allow-interfaces=wlan0,br-dev".to_string());
                inserted = true;
            }
            in_server = trimmed.eq_ignore_ascii_case("[server]");
            out.push(line.to_string());
            continue;
        }
        if in_server
            && (trimmed.starts_with("allow-interfaces=")
                || trimmed.starts_with("#allow-interfaces="))
        {
            if !inserted {
                out.push("allow-interfaces=wlan0,br-dev".to_string());
                inserted = true;
            }
            continue;
        }
        out.push(line.to_string());
    }
    if !inserted {
        if !in_server {
            out.push("[server]".to_string());
        }
        out.push("allow-interfaces=wlan0,br-dev".to_string());
    }
    let mut res = out.join("\n");
    res.push('\n');
    res
}

/// Return `true` if `avahi-daemon.conf` already confines `[server]` to `wlan0,br-dev`.
pub fn avahi_conf_is_isolated(existing: &str) -> bool {
    let mut in_server = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_server = trimmed.eq_ignore_ascii_case("[server]");
            continue;
        }
        if in_server {
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == "allow-interfaces" && v.trim() == "wlan0,br-dev" {
                    return true;
                }
            }
        }
    }
    false
}

/// Rewrite `conf_path` to isolate `avahi-daemon` onto `wlan0,br-dev` if needed.
/// Returns `true` only when `conf_path` was modified (and `avahi-daemon` should reload).
pub fn isolate_avahi_conf_at(conf_path: &Path) -> bool {
    let Ok(existing) = std::fs::read_to_string(conf_path) else {
        return false;
    };
    if avahi_conf_is_isolated(&existing) {
        return false;
    }
    let next = patch_avahi_conf(&existing);
    if next == existing {
        return false;
    }
    std::fs::write(conf_path, next).is_ok()
}

/// Confine `avahi-daemon` to `wlan0,br-dev` (writable `overlayroot=tmpfs`) once per process so
/// `enx...` has a single authoritative Bonjour identity (`iPhone.local`).
pub fn isolate_avahi_from_carplay() {
    static ISOLATED: std::sync::Once = std::sync::Once::new();
    ISOLATED.call_once(|| {
        if isolate_avahi_conf_at(std::path::Path::new("/etc/avahi/avahi-daemon.conf")) {
            let _ = Command::new("systemctl")
                .args(["--no-block", "reload-or-restart", "avahi-daemon.service"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    });
}

/// Remove any IPv4 or IPv6 default route accidentally installed on `iface` by DHCP/RA so `wlan0`
/// debug SSH/Web UI and default routing are never hijacked (GUARDRAIL 2).
pub fn strip_default_routes(iface: &str) {
    for fam in ["-6", "-4"] {
        let _ = Command::new("ip")
            .args([fam, "route", "del", "default", "dev", iface])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Ensure a non-tentative `fe80::` link-local address exists on `iface`, toggling link state once
/// if an earlier network manager disabled `addr_gen_mode` before `isolation_plan` ran.
pub fn ensure_link_local(iface: &str, timeout: std::time::Duration) -> bool {
    strip_default_routes(iface);
    for proto in ["llmnr", "mdns"] {
        let _ = Command::new("resolvectl")
            .args([proto, iface, "no"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    let start = std::time::Instant::now();
    let mut bounced = false;
    while start.elapsed() < timeout {
        if let Ok(out) = Command::new("ip")
            .args(["-6", "addr", "show", "dev", iface, "scope", "link"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if text
                .lines()
                .any(|l| l.contains("inet6 fe80:") && !l.contains("tentative"))
            {
                return true;
            }
        }
        if !bounced && start.elapsed() >= std::time::Duration::from_millis(300) {
            bounced = true;
            let _ = Command::new("ip")
                .args(["link", "set", iface, "down"])
                .status();
            let _ = Command::new("ip")
                .args(["link", "set", iface, "up"])
                .status();
        }
        std::thread::sleep(std::time::Duration::from_millis(35));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_never_adds_a_default_route() {
        let mut plan = isolation_plan(CARPLAY_IF, CARPLAY_TABLE);
        plan.extend(ipv4_isolation_plan(
            CARPLAY_IF,
            Ipv4Addr::new(169, 254, 10, 20),
            16,
            CARPLAY_TABLE,
        ));
        for Cmd(argv) in &plan {
            let line = argv.join(" ");
            assert!(
                !line.contains("default"),
                "plan must not install a default route: {line}"
            );
            assert!(!line.contains("0.0.0.0/0"));
            assert!(!line.contains("::/0"));
        }
    }

    #[test]
    fn ipv4_plan_protects_wlan0_subnet_overlap() {
        assert!(subnet_overlaps_wlan0(Ipv4Addr::new(192, 168, 50, 2), 24));
        assert!(subnet_overlaps_wlan0(Ipv4Addr::new(192, 168, 1, 2), 16));
        assert!(!subnet_overlaps_wlan0(Ipv4Addr::new(192, 168, 1, 2), 24));
        assert!(!subnet_overlaps_wlan0(Ipv4Addr::new(169, 254, 42, 7), 16));

        let overlap_plan: Vec<String> = ipv4_isolation_plan(
            CARPLAY_IF,
            Ipv4Addr::new(192, 168, 50, 9),
            24,
            CARPLAY_TABLE,
        )
        .into_iter()
        .map(|c| c.0.join(" "))
        .collect();
        assert!(overlap_plan.iter().any(|l| l.contains("noprefixroute")));
    }

    #[test]
    fn plan_pins_routes_into_table_100_and_disables_ra() {
        let plan = isolation_plan(CARPLAY_IF, CARPLAY_TABLE);
        let lines: Vec<String> = plan.iter().map(|c| c.0.join(" ")).collect();
        assert!(lines.iter().any(|l| l.contains("accept_ra=0")));
        assert!(lines
            .iter()
            .any(|l| l == "ip -6 rule add iif cpncm0 table 100 priority 100"));
        assert!(lines
            .iter()
            .any(|l| l.contains("fe80::/64") && l.contains("table 100")));
        assert!(lines.iter().any(|l| l == "ip link set cpncm0 up"));
    }

    #[test]
    fn teardown_is_symmetric_and_avahi_patch_is_idempotent() {
        let t: Vec<String> = teardown_plan(CARPLAY_IF, CARPLAY_TABLE)
            .iter()
            .map(|c| c.0.join(" "))
            .collect();
        assert!(t.iter().any(|l| l.contains("rule del iif cpncm0")));
        assert!(t.iter().any(|l| l == "ip -6 route flush table 100"));
        assert!(t.iter().any(|l| l == "ip -4 route flush table 100"));

        let sample =
            "[server]\n#allow-interfaces=eth0\nuse-ipv4=yes\n[publish]\npublish-addresses=yes\n";
        let patched = patch_avahi_conf(sample);
        assert!(patched.contains("allow-interfaces=wlan0,br-dev\n"));
        assert!(!patched.contains("#allow-interfaces=eth0"));
        assert_eq!(patch_avahi_conf(&patched), patched);

        assert_eq!(
            parse_mac_bytes("fa:d1:e3:82:7d:d8"),
            Some([0xfa, 0xd1, 0xe3, 0x82, 0x7d, 0xd8])
        );
        assert_eq!(
            fast_proc_sysctl_target(&[
                "sysctl".into(),
                "-w".into(),
                "net.ipv6.conf.enx1234.accept_dad=0".into()
            ]),
            Some(("/proc/sys/net/ipv6/conf/enx1234/accept_dad".into(), "0"))
        );
        let sysctl_count = isolation_plan("usb0", 100)
            .iter()
            .filter(|c| fast_proc_sysctl_target(&c.0).is_some())
            .count();
        assert_eq!(sysctl_count, 11);
    }

    #[test]
    fn ipv4_plan_deletes_prior_rules_before_adding() {
        let plan: Vec<String> =
            ipv4_isolation_plan(CARPLAY_IF, Ipv4Addr::new(172, 20, 10, 1), 24, CARPLAY_TABLE)
                .into_iter()
                .map(|c| c.0.join(" "))
                .collect();

        for target in [
            "from 172.20.10.1 table 100 priority 100",
            "iif cpncm0 table 100 priority 100",
            "oif cpncm0 table 100 priority 100",
        ] {
            let del_pos = plan
                .iter()
                .position(|l| l == &format!("ip -4 rule del {target}"))
                .expect("missing ip -4 rule del");
            let add_pos = plan
                .iter()
                .position(|l| l == &format!("ip -4 rule add {target}"))
                .expect("missing ip -4 rule add");
            assert!(
                del_pos < add_pos,
                "rule del must precede rule add for {target}"
            );
        }
    }

    #[test]
    fn configure_ncm_ntb_sizes_writes_iphone_caps_and_handles_missing_sysfs() {
        let dir = std::env::temp_dir().join(format!("cp2aa-ncm-ntb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let missing = configure_ncm_ntb_sizes_at(&dir, "usb0", true);
        assert!(missing.contains("cdc_ncm sysfs missing"));

        let ncm_dir = dir.join("usb0/cdc_ncm");
        std::fs::create_dir_all(&ncm_dir).unwrap();
        std::fs::write(dir.join("usb0/flags"), "0x1002\n").unwrap(); // DOWN (no IFF_UP bit)
        std::fs::write(ncm_dir.join("rx_max"), "16384\n").unwrap();
        std::fs::write(ncm_dir.join("tx_max"), "16384\n").unwrap();

        let kept = configure_ncm_ntb_sizes_at(&dir, "usb0", false);
        assert!(kept.contains("keeping stock"));
        assert_eq!(
            std::fs::read_to_string(ncm_dir.join("rx_max")).unwrap(),
            "16384\n"
        );

        let applied = configure_ncm_ntb_sizes_at(&dir, "usb0", true);
        assert!(applied.contains("iphone=true"));
        assert!(applied.contains("16384"));
        assert!(applied.contains("12288"));
        assert!(applied.contains("15224"));
        assert_eq!(
            std::fs::read_to_string(ncm_dir.join("rx_max")).unwrap(),
            "12288\n"
        );
        assert_eq!(
            std::fs::read_to_string(ncm_dir.join("tx_max")).unwrap(),
            "15224\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn avahi_isolation_returns_early_without_modifying_already_isolated_conf() {
        let dir = std::env::temp_dir().join(format!("cp2aa-avahi-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let conf = dir.join("avahi-daemon.conf");
        let isolated = "[server]\nuse-ipv4=yes\nallow-interfaces = wlan0,br-dev\n#comment=keep\n";
        std::fs::write(&conf, isolated).unwrap();
        assert!(!isolate_avahi_conf_at(&conf));
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), isolated);

        let unisolated = "[server]\n#allow-interfaces=eth0\nuse-ipv4=yes\n";
        std::fs::write(&conf, unisolated).unwrap();
        assert!(isolate_avahi_conf_at(&conf));
        let rewritten = std::fs::read_to_string(&conf).unwrap();
        assert!(avahi_conf_is_isolated(&rewritten));
        assert!(rewritten.contains("allow-interfaces=wlan0,br-dev\n"));
        assert!(!isolate_avahi_conf_at(&conf));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
