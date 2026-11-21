//! CarPlay `_carplay-ctrl._tcp` mDNS announcer/responder + `:7100` `/ctrl-int/1/connect` HTTP
//! invite server + lightweight `_airplay._tcp` mDNS browser scoped to the CDC-NCM interface.
//!
//! Reference layout: Apple CarPlay Control mDNS specification (399-byte real-device
//! announcement vector with NSEC + `ip6.arpa.` PTR, extended with IPv4 `A` + `{A, AAAA}`
//! host NSEC when CDC-NCM IPv4 is active).

use crate::bringup::carplog;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::net::{TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CTRL_PORT: u16 = 7100;
pub const MDNS_PORT: u16 = 5353;
pub const DEVICE_ID: &str = "02:43:50:32:41:41";
pub const SRCVERS: &str = "566.25.21";
const CTRL_INSTANCE: &str = "iPhone";
const CTRL_HOST: &str = "iPhone";
const CTRL_MODEL: &str = "D84AP";
const CTRL_TTL: u32 = 4500;

const MDNS_MCAST_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_MCAST_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x00fb);

pub fn device_id_for_iface(iface: &str) -> String {
    crate::netif::iface_mac_address(iface).unwrap_or_else(|| DEVICE_ID.to_string())
}

mod rrtype {
    pub const A: u16 = 1;
    pub const PTR: u16 = 12;
    pub const TXT: u16 = 16;
    pub const AAAA: u16 = 28;
    pub const SRV: u16 = 33;
    pub const NSEC: u16 = 47;
}

fn class_field(unique: bool) -> u16 {
    const IN: u16 = 1;
    const FLUSH: u16 = 1 << 15;
    if unique {
        IN | FLUSH
    } else {
        IN
    }
}

/// Parameters of the iPhone-compatible `_carplay-ctrl._tcp.local.` mDNS announcement.
#[derive(Debug, Clone)]
pub struct CtrlAdvert<'a> {
    pub instance: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub link_local: Ipv6Addr,
    pub ipv4: Option<Ipv4Addr>,
    pub srcvers: &'a str,
    pub device_id: &'a str,
    pub model: &'a str,
    pub ttl: u32,
}

impl CtrlAdvert<'_> {
    pub fn packet(&self) -> Vec<u8> {
        let service = "_carplay-ctrl._tcp.local.".to_string();
        let instance = format!("{}.{service}", self.instance);
        let host = format!("{}.local.", self.host);
        let reverse = reverse_name(&self.link_local);
        let device_info = format!("{}._device-info._tcp.local.", self.instance);

        let mut answers = vec![
            Record::unique(
                &instance,
                Rdata::Srv {
                    port: self.port,
                    target: &host,
                },
            ),
            Record::unique(&host, Rdata::Aaaa(self.link_local.octets())),
        ];
        if let Some(v4) = self.ipv4 {
            answers.push(Record::unique(&host, Rdata::A(v4.octets())));
        }
        answers.extend([
            Record::unique(&reverse, Rdata::Ptr(&host)),
            Record::unique(
                &instance,
                Rdata::Txt(vec![
                    format!("id={}", self.device_id),
                    format!("srcvers={}", self.srcvers),
                ]),
            ),
            Record::shared(&service, Rdata::Ptr(&instance)),
            Record::shared("_services._dns-sd._udp.local.", Rdata::Ptr(&service)),
            Record::shared(
                &device_info,
                Rdata::Txt(vec![format!("model={}", self.model)]),
            ),
        ]);

        let host_types: &[u16] = if self.ipv4.is_some() {
            &[rrtype::A, rrtype::AAAA]
        } else {
            &[rrtype::AAAA]
        };
        let additionals = [
            Record::unique(
                &instance,
                Rdata::Nsec {
                    types: &[rrtype::TXT, rrtype::SRV],
                },
            ),
            Record::unique(&host, Rdata::Nsec { types: host_types }),
            Record::unique(
                &reverse,
                Rdata::Nsec {
                    types: &[rrtype::PTR],
                },
            ),
        ];

        let mut out = PacketWriter::default();
        out.header(answers.len(), additionals.len());
        for rec in answers.iter().chain(additionals.iter()) {
            out.record(rec, self.ttl);
        }
        out.finish()
    }
}

fn reverse_name(addr: &Ipv6Addr) -> String {
    use std::fmt::Write as _;
    let mut name = addr
        .octets()
        .iter()
        .rev()
        .flat_map(|byte| [byte & 0x0f, byte >> 4])
        .fold(String::with_capacity(73), |mut s, nibble| {
            let _ = write!(s, "{nibble:X}.");
            s
        });
    name.push_str("ip6.arpa.");
    name
}

enum Rdata<'a> {
    A([u8; 4]),
    Aaaa([u8; 16]),
    Ptr(&'a str),
    Srv { port: u16, target: &'a str },
    Txt(Vec<String>),
    Nsec { types: &'a [u16] },
}

impl Rdata<'_> {
    fn rrtype(&self) -> u16 {
        match self {
            Rdata::A(_) => rrtype::A,
            Rdata::Aaaa(_) => rrtype::AAAA,
            Rdata::Ptr(_) => rrtype::PTR,
            Rdata::Srv { .. } => rrtype::SRV,
            Rdata::Txt(_) => rrtype::TXT,
            Rdata::Nsec { .. } => rrtype::NSEC,
        }
    }
}

struct Record<'a> {
    owner: &'a str,
    unique: bool,
    data: Rdata<'a>,
}

impl<'a> Record<'a> {
    fn unique(owner: &'a str, data: Rdata<'a>) -> Self {
        Self {
            owner,
            unique: true,
            data,
        }
    }
    fn shared(owner: &'a str, data: Rdata<'a>) -> Self {
        Self {
            owner,
            unique: false,
            data,
        }
    }
}

#[derive(Default)]
struct PacketWriter {
    buf: Vec<u8>,
    suffix_at: HashMap<String, u16>,
}

impl PacketWriter {
    fn put16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn header(&mut self, answers: usize, additionals: usize) {
        for f in [0u16, 0x8400, 0, answers as u16, 0, additionals as u16] {
            self.put16(f);
        }
    }

    fn name(&mut self, name: &str) {
        let labels: Vec<&str> = name.trim_end_matches('.').split('.').collect();
        let mut i = 0;
        while i < labels.len() {
            let suffix = labels[i..].join(".");
            if let Some(&at) = self.suffix_at.get(&suffix) {
                self.put16(0xc000 | at);
                return;
            }
            let here = self.buf.len();
            if here < 0x4000 {
                self.suffix_at.entry(suffix).or_insert(here as u16);
            }
            self.buf.push(labels[i].len() as u8);
            self.buf.extend_from_slice(labels[i].as_bytes());
            i += 1;
        }
        self.buf.push(0);
    }

    fn record(&mut self, rec: &Record, ttl: u32) {
        self.name(rec.owner);
        self.put16(rec.data.rrtype());
        self.put16(class_field(rec.unique));
        self.buf.extend_from_slice(&ttl.to_be_bytes());
        let len_at = self.buf.len();
        self.put16(0);
        match &rec.data {
            Rdata::A(ip) => self.buf.extend_from_slice(ip),
            Rdata::Aaaa(ip) => self.buf.extend_from_slice(ip),
            Rdata::Ptr(target) => self.name(target),
            Rdata::Srv { port, target } => {
                self.put16(0);
                self.put16(0);
                self.put16(*port);
                self.name(target);
            }
            Rdata::Txt(strings) => {
                for s in strings {
                    self.buf.push(s.len() as u8);
                    self.buf.extend_from_slice(s.as_bytes());
                }
            }
            Rdata::Nsec { types } => {
                self.name(rec.owner);
                let bitmap = type_bitmap(types);
                self.buf.push(0);
                self.buf.push(bitmap.len() as u8);
                self.buf.extend_from_slice(&bitmap);
            }
        }
        let rdlength = (self.buf.len() - len_at - 2) as u16;
        self.buf[len_at..len_at + 2].copy_from_slice(&rdlength.to_be_bytes());
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

fn type_bitmap(types: &[u16]) -> Vec<u8> {
    let Some(&highest) = types.iter().max() else {
        return Vec::new();
    };
    let mut map = vec![0u8; highest as usize / 8 + 1];
    for &t in types {
        map[t as usize / 8] |= 0x80 >> (t % 8);
    }
    map
}

/// Build an mDNS `PTR` query for `_airplay._tcp.local.`.
pub fn build_airplay_query() -> Vec<u8> {
    let mut pkt = Vec::with_capacity(36);
    pkt.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in ["_airplay", "_tcp", "local"] {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&rrtype::PTR.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes()); // IN (QM)
    pkt
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AirPlayMdnsRecord {
    pub port: Option<u16>,
    pub ipv6: Vec<Ipv6Addr>,
    pub ipv4: Vec<Ipv4Addr>,
    pub txt: Vec<String>,
}

fn parse_txt_strings(rdata: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rdata.len() {
        let len = rdata[i] as usize;
        i += 1;
        let Some(slice) = rdata.get(i..i + len) else {
            break;
        };
        i += len;
        if !slice.is_empty() {
            out.push(String::from_utf8_lossy(slice).into_owned());
        }
    }
    out
}

fn read_dns_name(pkt: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut end_after_first_jump = None;
    let mut hops = 0u8;
    loop {
        let b = *pkt.get(pos)?;
        if b == 0 {
            let next = end_after_first_jump.unwrap_or(pos + 1);
            return Some((out, next));
        }
        if b & 0xc0 == 0xc0 {
            let b2 = *pkt.get(pos + 1)?;
            if end_after_first_jump.is_none() {
                end_after_first_jump = Some(pos + 2);
            }
            pos = (((b & 0x3f) as usize) << 8) | (b2 as usize);
            hops += 1;
            if hops > 16 {
                return None;
            }
            continue;
        }
        if b & 0xc0 != 0 {
            return None;
        }
        let len = b as usize;
        pos += 1;
        let label = pkt.get(pos..pos + len)?;
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&String::from_utf8_lossy(label));
        pos += len;
    }
}

/// Extract `_airplay._tcp` SRV port, TXT keys, and A/AAAA addresses from an incoming mDNS response.
pub fn parse_airplay_response(pkt: &[u8]) -> Option<AirPlayMdnsRecord> {
    if pkt.len() < 12 || pkt[2] & 0x80 == 0 {
        return None;
    }
    let qd = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let an = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let ns = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let ar = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12;
    for _ in 0..qd {
        let (_, next) = read_dns_name(pkt, pos)?;
        pos = next.checked_add(4)?;
        if pos > pkt.len() {
            return None;
        }
    }

    let total_rr = an.saturating_add(ns).saturating_add(ar);
    let mut raw_rrs = Vec::new();
    let mut mentions_airplay = false;
    let mut srv_target: Option<String> = None;
    let mut rec = AirPlayMdnsRecord::default();

    for _ in 0..total_rr {
        if pos >= pkt.len() {
            break;
        }
        let (owner, next) = read_dns_name(pkt, pos)?;
        if next + 10 > pkt.len() {
            break;
        }
        let rr_type = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rdlen = u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start.checked_add(rdlen)?;
        if rdata_end > pkt.len() {
            break;
        }
        let owner_lc = owner.to_ascii_lowercase();
        if owner_lc.contains("_airplay._tcp") {
            mentions_airplay = true;
            if rr_type == rrtype::SRV && rdlen >= 6 {
                let port = u16::from_be_bytes([pkt[rdata_start + 4], pkt[rdata_start + 5]]);
                if port != 0 {
                    rec.port = Some(port);
                }
                if let Some((target, _)) = read_dns_name(pkt, rdata_start + 6) {
                    srv_target = Some(target.to_ascii_lowercase());
                }
            } else if rr_type == rrtype::TXT {
                for kv in parse_txt_strings(&pkt[rdata_start..rdata_end]) {
                    if !rec.txt.contains(&kv) {
                        rec.txt.push(kv);
                    }
                }
            } else if rr_type == rrtype::PTR {
                if let Some((inst, _)) = read_dns_name(pkt, rdata_start) {
                    if inst.to_ascii_lowercase().contains("_airplay._tcp") {
                        mentions_airplay = true;
                    }
                }
            }
        }
        raw_rrs.push((owner_lc, rr_type, &pkt[rdata_start..rdata_end]));
        pos = rdata_end;
    }

    if !mentions_airplay {
        return None;
    }

    for (owner_lc, rr_type, rdata) in raw_rrs {
        if owner_lc == "iphone.local" {
            continue;
        }
        if let Some(ref target) = srv_target {
            if &owner_lc != target {
                continue;
            }
        }
        match (rr_type, rdata.len()) {
            (rrtype::AAAA, 16) => {
                let v6 = Ipv6Addr::from(<[u8; 16]>::try_from(rdata).unwrap());
                if !v6.is_loopback() && !rec.ipv6.contains(&v6) {
                    rec.ipv6.push(v6);
                }
            }
            (rrtype::A, 4) => {
                let v4 = Ipv4Addr::from(<[u8; 4]>::try_from(rdata).unwrap());
                if !v4.is_loopback() && !rec.ipv4.contains(&v4) {
                    rec.ipv4.push(v4);
                }
            }
            _ => {}
        }
    }
    Some(rec)
}

fn parse_mdns_questions(pkt: &[u8]) -> Vec<(String, u16)> {
    if pkt.len() < 12 || pkt[2] & 0x80 != 0 {
        return Vec::new();
    }
    let qd = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let mut out = Vec::with_capacity(qd.min(16));
    let mut pos = 12;
    for _ in 0..qd.min(16) {
        let Some((name, next)) = read_dns_name(pkt, pos) else {
            break;
        };
        if next + 4 > pkt.len() {
            break;
        }
        let qtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        out.push((name, qtype));
        pos = next + 4;
    }
    out
}

fn is_carplay_ctrl_query(pkt: &[u8]) -> bool {
    if pkt.len() < 12 || pkt[2] & 0x80 != 0 {
        return false;
    }
    for needle in [
        &b"_carplay-ctrl"[..],
        CTRL_HOST.as_bytes(),
        b"_services",
        b"_device-info",
        b"in-addr.arpa",
        b"ip6.arpa",
    ] {
        if pkt
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
        {
            return true;
        }
    }
    false
}

/// Process a single HTTP request on the `:7100` CarPlay Control socket and return `(reply_bytes, valid_invite)`.
pub fn handle_ctrl_invite_request(req: &str) -> (&'static [u8], bool) {
    let first = req.lines().next().unwrap_or("");
    let is_connect = first.contains("/ctrl-int/1/connect");
    let has_devid = req.lines().any(|l| {
        l.to_ascii_lowercase()
            .starts_with("airplay-receiver-device-id:")
    });
    if is_connect && has_devid {
        (b"HTTP/1.1 200 OK\r\n\r\n", true)
    } else {
        (
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            false,
        )
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

#[derive(Debug, Default, Clone)]
pub struct DiscoverySnapshot {
    pub invites: u64,
    pub invite_peer: Option<IpAddr>,
    pub airplay_port: Option<u16>,
    pub airplay_v6: Vec<Ipv6Addr>,
    pub airplay_v4: Vec<Ipv4Addr>,
    pub ipv4_announced: bool,
}

/// Active `:7100` `/ctrl-int/1/connect` server + `_carplay-ctrl._tcp` mDNS announcer +
/// `_airplay._tcp` listener scoped to the CarPlay NCM interface.
pub struct CarPlayDiscovery {
    stop: Arc<AtomicBool>,
    invites: Arc<AtomicU64>,
    state: Arc<Mutex<DiscoverySnapshot>>,
}

impl Drop for CarPlayDiscovery {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl CarPlayDiscovery {
    pub fn start(iface: &str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let invites = Arc::new(AtomicU64::new(0));
        let state = Arc::new(Mutex::new(DiscoverySnapshot::default()));

        match bind_dual_stack_tcp(CTRL_PORT, iface) {
            Ok(listener) => {
                let _ = listener.set_nonblocking(true);
                let stop_c = stop.clone();
                let invites_c = invites.clone();
                let state_c = state.clone();
                let _ = std::thread::Builder::new()
                    .name("cp2aa-ctrl-7100".into())
                    .spawn(move || serve_ctrl_loop(listener, stop_c, invites_c, state_c));
            }
            Err(e) => {
                tracing::warn!("ctrl-advertise: could not bind :{CTRL_PORT}: {e}");
                carplog(&format!(
                    "WARN ctrl-advertise bind :{CTRL_PORT} failed: {e}"
                ));
            }
        }

        let iface_owned = iface.to_string();
        let stop_m = stop.clone();
        let state_m = state.clone();
        let _ = std::thread::Builder::new()
            .name("cp2aa-mdns-ncm".into())
            .spawn(move || run_mdns_loop(&iface_owned, stop_m, state_m));

        Self {
            stop,
            invites,
            state,
        }
    }

    pub fn snapshot(&self) -> DiscoverySnapshot {
        let mut s = self.state.lock().unwrap().clone();
        s.invites = self.invites.load(Ordering::Relaxed);
        s
    }
}

fn serve_ctrl_loop(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    invites: Arc<AtomicU64>,
    state: Arc<Mutex<DiscoverySnapshot>>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut sock, peer)) => {
                let peer_ip = normalize_ip(peer.ip());
                let _ = sock.set_nodelay(true);
                let _ = sock.set_read_timeout(Some(Duration::from_millis(1000)));
                let _ = sock.set_write_timeout(Some(Duration::from_millis(1000)));
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let hdrs: Vec<&str> = req
                    .lines()
                    .take_while(|l| !l.trim().is_empty())
                    .take(10)
                    .collect();
                let (resp, valid) = handle_ctrl_invite_request(&req);
                let _ = sock.write_all(resp);
                let _ = sock.flush();
                let _ = sock.shutdown(Shutdown::Both);
                if valid {
                    let count = invites.fetch_add(1, Ordering::Relaxed) + 1;
                    state.lock().unwrap().invite_peer = Some(peer_ip);
                    tracing::info!(%peer_ip, count, "received /ctrl-int/1/connect invite -> 200 OK");
                    carplog(&format!(
                        "ctrl-int invite #{count} from {peer_ip}: {:?} -> HTTP/1.1 200 OK",
                        hdrs
                    ));
                } else {
                    tracing::warn!(%peer_ip, ?hdrs, "unexpected :7100 request -> 404");
                    carplog(&format!("WARN :7100 non-invite from {peer_ip}: {:?}", hdrs));
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(40)),
        }
    }
}

/// Parse Linux `/proc/net/if_inet6` contents and return the first non-tentative
/// link-local IPv6 address (`scope == 0x20`, `(flags & 0x40) == 0`) for `iface`.
pub fn parse_proc_if_inet6_link_local(iface: &str, contents: &str) -> Option<Ipv6Addr> {
    for line in contents.lines() {
        let mut cols = line.split_whitespace();
        let (
            Some(addr_hex),
            Some(_ifindex),
            Some(_prefix),
            Some(scope_hex),
            Some(flags_hex),
            Some(name),
        ) = (
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
        )
        else {
            continue;
        };
        if name != iface || addr_hex.len() != 32 {
            continue;
        }
        let Ok(scope) = u32::from_str_radix(scope_hex, 16) else {
            continue;
        };
        let Ok(flags) = u32::from_str_radix(flags_hex, 16) else {
            continue;
        };
        // Require IPV6_ADDR_LINKLOCAL (0x20) and exclude IFA_F_TENTATIVE (0x40).
        if scope != 0x20 || (flags & 0x40) != 0 {
            continue;
        }
        if let Ok(bits) = u128::from_str_radix(addr_hex, 16) {
            return Some(Ipv6Addr::from(bits));
        }
    }
    None
}

pub fn iface_link_local_v6(iface: &str) -> Option<Ipv6Addr> {
    let contents = std::fs::read_to_string("/proc/net/if_inet6").ok()?;
    parse_proc_if_inet6_link_local(iface, &contents)
}

#[cfg(unix)]
pub fn iface_ipv4(iface: &str) -> Option<Ipv4Addr> {
    struct IfAddrsGuard(*mut libc::ifaddrs);

    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `libc::getifaddrs` and has not yet been freed.
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `head` is a valid out-pointer for `libc::getifaddrs`.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    let _guard = IfAddrsGuard(head);
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is non-null and points to a node inside the list owned by `_guard`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        if (ifa.ifa_flags & (libc::IFF_UP as u32)) == 0
            || (ifa.ifa_flags & (libc::IFF_LOOPBACK as u32)) != 0
        {
            continue;
        }
        // SAFETY: `ifa.ifa_name` is a non-null NUL-terminated C string from `getifaddrs`.
        let Ok(name) = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_str() else {
            continue;
        };
        if name != iface {
            continue;
        }
        // SAFETY: `ifa.ifa_addr` is non-null and points to a `sockaddr` header initialized by `getifaddrs`.
        if i32::from(unsafe { (*ifa.ifa_addr).sa_family }) != libc::AF_INET {
            continue;
        }
        // SAFETY: `sa_family == AF_INET` guarantees `ifa.ifa_addr` points to a `libc::sockaddr_in`.
        let sin = unsafe { std::ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
        let v4 = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
        if !v4.is_loopback() {
            return Some(v4);
        }
    }
    None
}

#[cfg(not(unix))]
pub fn iface_ipv4(_iface: &str) -> Option<Ipv4Addr> {
    None
}

fn if_index(iface: &str) -> u32 {
    let Ok(c) = std::ffi::CString::new(iface) else {
        return 0;
    };
    // SAFETY: `c` is a valid NUL-terminated string.
    unsafe { libc::if_nametoindex(c.as_ptr()) }
}

fn run_mdns_loop(iface: &str, stop: Arc<AtomicBool>, state: Arc<Mutex<DiscoverySnapshot>>) {
    let ifindex = if_index(iface);
    if ifindex == 0 {
        return;
    }
    let v6_wait = Instant::now();
    let our_v6 = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if let Some(v6) = iface_link_local_v6(iface) {
            break v6;
        }
        if v6_wait.elapsed() >= Duration::from_millis(2000) {
            tracing::warn!("mdns: no non-tentative fe80:: on {iface} within 2s");
            carplog(&format!(
                "WARN mdns no non-tentative fe80:: on {iface} within 2s"
            ));
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let dev_id = device_id_for_iface(iface);
    let our_v4 = iface_ipv4(iface);
    let make_announce = |v4: Option<Ipv4Addr>| {
        CtrlAdvert {
            instance: CTRL_INSTANCE,
            host: CTRL_HOST,
            port: CTRL_PORT,
            link_local: our_v6,
            ipv4: v4,
            srcvers: SRCVERS,
            device_id: &dev_id,
            model: CTRL_MODEL,
            ttl: CTRL_TTL,
        }
        .packet()
    };
    let mut current_v4 = our_v4;
    let mut announce_pkt = make_announce(current_v4);
    let query_pkt = build_airplay_query();

    let v6_sock = match bind_mdns_v6(iface, ifindex) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("mdns: v6 socket on {iface} failed: {e}");
            carplog(&format!("WARN mdns v6 socket on {iface} failed: {e}"));
            return;
        }
    };
    let mut v4_sock = current_v4.and_then(|ip| bind_mdns_v4(iface, ip).ok());
    if current_v4.is_some() && v4_sock.is_some() {
        state.lock().unwrap().ipv4_announced = true;
    }

    let v6_dst = SocketAddr::V6(SocketAddrV6::new(MDNS_MCAST_V6, MDNS_PORT, 0, ifindex));
    let v4_dst = SocketAddr::V4(SocketAddrV4::new(MDNS_MCAST_V4, MDNS_PORT));

    carplog(&format!(
        "mdns active on {iface} (ifindex={ifindex}, id={dev_id}, AAAA={our_v6}, A={current_v4:?}, announce={}B)",
        announce_pkt.len()
    ));

    let send_burst = |pkt: &[u8], query: bool, v4_s: &Option<UdpSocket>| {
        let _ = v6_sock.send_to(pkt, v6_dst);
        if query {
            let _ = v6_sock.send_to(&query_pkt, v6_dst);
        }
        if let Some(s) = v4_s {
            let _ = s.send_to(pkt, v4_dst);
            if query {
                let _ = s.send_to(&query_pkt, v4_dst);
            }
        }
    };

    for i in 0..2 {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        send_burst(&announce_pkt, i == 0, &v4_sock);
        std::thread::sleep(Duration::from_millis(90));
    }

    let mut buf = [0u8; 2048];
    let mut last_announce = Instant::now();
    let mut last_v4_poll = Instant::now();
    let mut logged_queries = 0u32;
    let mut logged_any_queries = 0u32;
    let mut logged_airplay_txt = false;

    while !stop.load(Ordering::Relaxed) {
        // Fast-path poll for newly assigned (or upgraded DHCP server/client) IPv4 on `iface`
        // every 40 ms so the car receives an authoritative `A` record immediately.
        if last_v4_poll.elapsed() >= Duration::from_millis(40) {
            last_v4_poll = Instant::now();
            let latest_v4 = iface_ipv4(iface);
            if latest_v4.is_some() && latest_v4 != current_v4 {
                current_v4 = latest_v4;
                announce_pkt = make_announce(current_v4);
                v4_sock = current_v4.and_then(|ip| bind_mdns_v4(iface, ip).ok());
                state.lock().unwrap().ipv4_announced = v4_sock.is_some();
                carplog(&format!(
                    "mdns upgraded IPv4 on {iface}: A={current_v4:?} v4_sock={} announce={}B",
                    v4_sock.is_some(),
                    announce_pkt.len()
                ));
                send_burst(&announce_pkt, true, &v4_sock);
                std::thread::sleep(Duration::from_millis(45));
                send_burst(&announce_pkt, false, &v4_sock);
                last_announce = Instant::now();
            }
        }

        for sock_opt in [Some(&v6_sock), v4_sock.as_ref()] {
            let Some(sock) = sock_opt else { continue };
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                let pkt = &buf[..n];
                let qs = parse_mdns_questions(pkt);
                if !qs.is_empty() && logged_any_queries < 10 {
                    logged_any_queries += 1;
                    carplog(&format!(
                        "mdns rx query #{logged_any_queries} ({n}B from {from}): {qs:?}"
                    ));
                }
                if is_carplay_ctrl_query(pkt) {
                    if logged_queries < 5 {
                        logged_queries += 1;
                        carplog(&format!(
                            "mdns rx _carplay-ctrl query #{logged_queries} ({n}B from {from}) -> answering A={current_v4:?}"
                        ));
                    }
                    send_burst(&announce_pkt, false, &v4_sock);
                    // Also send unicast directly to `from` in case the querier set the RFC 6762 QU bit.
                    let _ = sock.send_to(&announce_pkt, from);
                }
                if let Some(found) = parse_airplay_response(pkt) {
                    let mut guard = state.lock().unwrap();
                    if let Some(p) = found.port {
                        guard.airplay_port = Some(p);
                    }
                    if !logged_airplay_txt && !found.txt.is_empty() {
                        logged_airplay_txt = true;
                        carplog(&format!(
                            "mdns _airplay._tcp TXT from {from}: {:?}",
                            found.txt
                        ));
                    }
                    for ip in found.ipv6 {
                        if !guard.airplay_v6.contains(&ip) {
                            carplog(&format!(
                                "mdns discovered _airplay._tcp AAAA {ip} port={:?} (from {from})",
                                guard.airplay_port
                            ));
                            guard.airplay_v6.push(ip);
                        }
                    }
                    for ip in found.ipv4 {
                        if !guard.airplay_v4.contains(&ip) {
                            carplog(&format!(
                                "mdns discovered _airplay._tcp A {ip} port={:?} (from {from})",
                                guard.airplay_port
                            ));
                            guard.airplay_v4.push(ip);
                        }
                    }
                    match normalize_ip(from.ip()) {
                        IpAddr::V6(v6) if v6 != our_v6 && !guard.airplay_v6.contains(&v6) => {
                            guard.airplay_v6.push(v6);
                        }
                        IpAddr::V4(v4)
                            if Some(v4) != current_v4 && !guard.airplay_v4.contains(&v4) =>
                        {
                            guard.airplay_v4.push(v4);
                        }
                        _ => {}
                    }
                }
            }
        }

        if last_announce.elapsed() >= Duration::from_millis(1200) {
            send_burst(&announce_pkt, true, &v4_sock);
            last_announce = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(unix)]
fn setsockopt_int(fd: libc::c_int, level: libc::c_int, name: libc::c_int, val: libc::c_int) {
    // SAFETY: `fd` is a valid open socket descriptor and `val` matches the option size.
    unsafe {
        let _ = libc::setsockopt(
            fd,
            level,
            name,
            (&raw const val).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(target_os = "linux")]
fn bind_to_device(fd: libc::c_int, iface: &str) -> std::io::Result<()> {
    // SAFETY: `fd` is a valid open socket descriptor and `iface` bytes are valid for `len`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            iface.as_ptr().cast::<libc::c_void>(),
            iface.len() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn bind_to_device(_fd: libc::c_int, _iface: &str) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn bind_dual_stack_tcp(port: u16, iface: &str) -> std::io::Result<TcpListener> {
    use std::os::fd::FromRawFd;
    // SAFETY: standard POSIX socket creation + bind + listen.
    unsafe {
        let fd = libc::socket(libc::AF_INET6, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
        setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 0);
        if let Err(e) = bind_to_device(fd, iface) {
            tracing::debug!("ctrl-advertise: SO_BINDTODEVICE({iface}) skipped: {e}");
        }
        let mut addr: libc::sockaddr_in6 = std::mem::zeroed();
        addr.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        addr.sin6_port = port.to_be();
        if libc::bind(
            fd,
            (&raw const addr).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        ) < 0
        {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        if libc::listen(fd, 32) < 0 {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        Ok(TcpListener::from_raw_fd(fd))
    }
}

#[cfg(not(unix))]
fn bind_dual_stack_tcp(port: u16, _iface: &str) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0))
}

#[cfg(unix)]
fn bind_mdns_v6(iface: &str, ifindex: u32) -> std::io::Result<UdpSocket> {
    use std::os::fd::FromRawFd;
    // SAFETY: standard POSIX UDP IPv6 multicast socket setup.
    let sock = unsafe {
        let fd = libc::socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
        setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 1);
        setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS, 255);
        setsockopt_int(
            fd,
            libc::IPPROTO_IPV6,
            libc::IPV6_MULTICAST_IF,
            ifindex as libc::c_int,
        );
        if let Err(e) = bind_to_device(fd, iface) {
            libc::close(fd);
            return Err(e);
        }
        let mut addr: libc::sockaddr_in6 = std::mem::zeroed();
        addr.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        addr.sin6_port = MDNS_PORT.to_be();
        if libc::bind(
            fd,
            (&raw const addr).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        ) < 0
        {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        UdpSocket::from_raw_fd(fd)
    };
    sock.join_multicast_v6(&MDNS_MCAST_V6, ifindex)?;
    let _ = sock.set_multicast_loop_v6(false);
    sock.set_nonblocking(true)?;
    Ok(sock)
}

#[cfg(not(unix))]
fn bind_mdns_v6(_iface: &str, ifindex: u32) -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0))?;
    let _ = s.join_multicast_v6(&MDNS_MCAST_V6, ifindex);
    s.set_nonblocking(true)?;
    Ok(s)
}

#[cfg(unix)]
fn bind_mdns_v4(iface: &str, v4_src: Ipv4Addr) -> std::io::Result<UdpSocket> {
    use std::os::fd::FromRawFd;
    // SAFETY: standard POSIX UDP IPv4 multicast socket setup.
    let sock = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
        if let Err(e) = bind_to_device(fd, iface) {
            libc::close(fd);
            return Err(e);
        }
        let in_addr = libc::in_addr {
            s_addr: u32::from_ne_bytes(v4_src.octets()),
        };
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&raw const in_addr).cast::<libc::c_void>(),
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        );
        let mut addr: libc::sockaddr_in = std::mem::zeroed();
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_port = MDNS_PORT.to_be();
        if libc::bind(
            fd,
            (&raw const addr).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        ) < 0
        {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        UdpSocket::from_raw_fd(fd)
    };
    sock.join_multicast_v4(&MDNS_MCAST_V4, &v4_src)?;
    let _ = sock.set_multicast_loop_v4(false);
    let _ = sock.set_multicast_ttl_v4(255);
    sock.set_nonblocking(true)?;
    Ok(sock)
}

#[cfg(not(unix))]
fn bind_mdns_v4(_iface: &str, v4_src: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))?;
    let _ = s.join_multicast_v4(&MDNS_MCAST_V4, &v4_src);
    s.set_nonblocking(true)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_if_inet6_filters_scope_and_tentative_flags() {
        let sample = "\
00000000000000000000000000000001 01 80 10 80       lo\n\
fe800000000000001111222233334444 05 40 20 80     wlan0\n\
fe800000000000005555666677778888 07 40 20 c0     usb0\n\
fd00000000000000aaaa000000000001 07 40 00 80     usb0\n\
fe80000000000000d2817afffe435032 07 40 20 80     usb0\n";

        assert_eq!(
            parse_proc_if_inet6_link_local("usb0", sample),
            Some("fe80::d281:7aff:fe43:5032".parse::<Ipv6Addr>().unwrap())
        );
        assert_eq!(
            parse_proc_if_inet6_link_local("wlan0", sample),
            Some("fe80::1111:2222:3333:4444".parse::<Ipv6Addr>().unwrap())
        );
        // Loopback uses scope 0x10, not link-local scope 0x20.
        assert_eq!(parse_proc_if_inet6_link_local("lo", sample), None);
        assert_eq!(parse_proc_if_inet6_link_local("eth0", sample), None);
    }

    #[test]
    fn iface_ipv4_excludes_loopback_and_missing_iface() {
        assert_eq!(iface_ipv4("lo"), None);
        assert_eq!(iface_ipv4("cp2aa-nonexistent0"), None);
    }

    #[test]
    fn announce_matches_399_byte_iphone_reference_layout() {
        let payload = CtrlAdvert {
            instance: "iPhone SIM",
            host: "iPhone-SIM",
            port: 50013,
            link_local: "fe80::7c20:b2f1:fecc:d351".parse().unwrap(),
            srcvers: "925.5.1",
            model: "D84AP",
            device_id: "02:00:00:00:00:01",
            ttl: 4500,
            ipv4: None,
        }
        .packet();
        assert_eq!(payload.len(), 399);
        assert_eq!(&payload[..12], &[0, 0, 0x84, 0, 0, 0, 0, 7, 0, 0, 0, 3]);
    }

    #[test]
    fn announce_with_ipv4_publishes_a_record_and_updates_nsec() {
        let payload = CtrlAdvert {
            instance: "iPhone",
            host: "iPhone",
            port: 7100,
            link_local: "fe80::f8d1:e3ff:fe82:7dd8".parse().unwrap(),
            srcvers: SRCVERS,
            model: "D84AP",
            device_id: "FA:D1:E3:82:7D:D8",
            ttl: 4500,
            ipv4: Some(Ipv4Addr::new(169, 254, 42, 99)),
        }
        .packet();
        assert_eq!(u16::from_be_bytes([payload[6], payload[7]]), 8);
        assert!(payload.windows(4).any(|w| w == [169, 254, 42, 99]));
    }

    #[test]
    fn ctrl_invite_requires_connect_path_and_device_id_and_returns_bare_http_200() {
        let ok_req = "GET /ctrl-int/1/connect HTTP/1.1\r\nHost: iPhone.local.:7100\r\nAirPlay-Receiver-Device-ID: 00:11:22:33:44:55\r\n\r\n";
        let (resp, valid) = handle_ctrl_invite_request(ok_req);
        assert!(valid);
        assert_eq!(resp, b"HTTP/1.1 200 OK\r\n\r\n");

        let bad_req = "GET /ctrl-int/1/connect HTTP/1.1\r\nHost: iPhone.local.:7100\r\n\r\n";
        let (_, valid2) = handle_ctrl_invite_request(bad_req);
        assert!(!valid2);
    }

    #[test]
    fn airplay_response_parser_extracts_srv_port_txt_and_addresses() {
        let mut w = PacketWriter::default();
        w.header(4, 0);
        w.record(
            &Record::unique(
                "AS22._airplay._tcp.local.",
                Rdata::Srv {
                    port: 5000,
                    target: "AS22.local.",
                },
            ),
            120,
        );
        w.record(
            &Record::unique(
                "AS22._airplay._tcp.local.",
                Rdata::Txt(vec!["srcvers=210.81".into(), "flags=0x4".into()]),
            ),
            120,
        );
        w.record(
            &Record::unique(
                "AS22.local.",
                Rdata::Aaaa("fe80::1234:5678".parse::<Ipv6Addr>().unwrap().octets()),
            ),
            120,
        );
        w.record(
            &Record::unique("AS22.local.", Rdata::A([169, 254, 1, 1])),
            120,
        );
        let pkt = w.finish();
        let parsed = parse_airplay_response(&pkt).expect("airplay response recognized");
        assert_eq!(parsed.port, Some(5000));
        assert_eq!(parsed.txt, vec!["srcvers=210.81", "flags=0x4"]);
        assert_eq!(
            parsed.ipv6,
            vec!["fe80::1234:5678".parse::<Ipv6Addr>().unwrap()]
        );
        assert_eq!(parsed.ipv4, vec![Ipv4Addr::new(169, 254, 1, 1)]);
    }
}
