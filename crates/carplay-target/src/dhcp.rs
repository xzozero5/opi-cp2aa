//! Isolated Dual-Role CDC-NCM IPv4 Auto-Configuration:
//! 1. **Isolated DHCPv4 Server (`172.20.10.1/24` -> `172.20.10.2/24`, `table 100`):**
//!    Hardware `usbmon` capture on the 2019 MG3 (`Desay SV AS22`) proved that `AS22` runs a DHCPv4
//!    client (`udhcpc`) on `usb0`, transmitting a `342-byte` `DHCPDISCOVER` (`0.0.0.0:68 ->
//!    255.255.255.255:67`) within `240 µs` of `USB_CDC_NOTIFY_NETWORK_CONNECTION(1)` (matching a
//!    real iPhone's USB CDC-NCM `172.20.10.1/24` DHCP server). Answering `DHCPDISCOVER ->
//!    DHCPOFFER` and `DHCPREQUEST -> DHCPACK` gives `AS22` its IPv4 lease in `<50 ms` so its
//!    `CarPlayControlClient` can query `_carplay-ctrl._tcp` and dial `:7100/ctrl-int/1/connect`.
//! 2. **Isolated DHCPv4 Client + RFC 3927 `169.254.x.y/16` IPv4LL Fallback:**
//!    For head units that run BusyBox `udhcpd` (DHCP server) or `avahi-autoipd`/`zcip` (IPv4LL),
//!    if no `CarDhcp` request arrives in the first `60 ms`, we probe as a DHCP client (`sp=68 ->
//!    dp=67`) and fall back to RFC 3927 `169.254.x.y/16` at `400 ms`.
//! 3. **Strict Guardrail 2 Isolation:**
//!    Opens `AF_PACKET` (`SOCK_DGRAM`) bound exclusively to `ifindex` *before* `ip link set up`
//!    (never missing `+240 µs` frames) and pins all IPv4 addresses/routes into `table 100` with
//!    zero default routes so `wlan0` (`192.168.50.1/24`) SSH and Web OTA are never touched.

use crate::bringup::carplog;
use crate::netif;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
pub const DHCP_DISCOVER: u8 = 1;
pub const DHCP_OFFER: u8 = 2;
pub const DHCP_REQUEST: u8 = 3;
pub const DHCP_ACK: u8 = 5;
pub const DHCP_NAK: u8 = 6;
pub const DHCP_INFORM: u8 = 8;

/// Standard iPhone-compatible CDC-NCM gateway/server IPv4 in isolated `table 100`.
pub const CARPLAY_SERVER_IP: Ipv4Addr = Ipv4Addr::new(172, 20, 10, 1);
/// IPv4 address leased to the CarPlay head unit when it acts as a DHCPv4 client (`udhcpc`).
pub const CARPLAY_CLIENT_LEASE_IP: Ipv4Addr = Ipv4Addr::new(172, 20, 10, 2);
pub const CARPLAY_SERVER_PREFIX: u8 = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DhcpReply {
    pub msg_type: u8,
    pub yiaddr: Ipv4Addr,
    pub prefix_len: u8,
    pub server_ip: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarDhcpReq {
    pub msg_type: u8,
    pub xid: u32,
    pub flags: u16,
    pub ciaddr: Ipv4Addr,
    pub requested_ip: Option<Ipv4Addr>,
    pub client_mac: [u8; 6],
    pub host_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L3Observation {
    Dhcp(DhcpReply),
    CarDhcp(CarDhcpReq),
    PeerIpv4(Ipv4Addr),
}

#[derive(Debug, Clone, Default)]
pub struct DhcpSnapshot {
    pub mode: &'static str,
    pub assigned_ip: Option<Ipv4Addr>,
    pub prefix_len: u8,
    pub server_ip: Option<Ipv4Addr>,
    pub leased_peer_ip: Option<Ipv4Addr>,
    pub peer_acked: bool,
    pub observed_peers: Vec<Ipv4Addr>,
}

pub struct DhcpHandle {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<DhcpSnapshot>>,
}

impl Drop for DhcpHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl DhcpHandle {
    pub fn snapshot(&self) -> DhcpSnapshot {
        self.state.lock().unwrap().clone()
    }

    /// Synchronously bind `AF_PACKET` to `iface` (even while `iface` is still `DOWN` before
    /// `ip link set up`!) and spawn the dual-role DHCPv4 server/client worker thread so not even
    /// a `+240 µs` post-link-up `DHCPDISCOVER` from the head unit can be missed.
    pub fn start(iface: &str, session_stop: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(DhcpSnapshot::default()));
        start_platform_worker(iface, stop.clone(), session_stop, state.clone());
        Self { stop, state }
    }
}

/// Deterministic RFC 3927 IPv4 Link-Local (`169.254.1..=254.1..=254`) derived from our MAC,
/// avoiding reserved `169.254.0.x` / `169.254.255.x` and stepping away from any `conflict`.
pub fn derive_ipv4ll(mac: [u8; 6], conflict: Option<Ipv4Addr>) -> Ipv4Addr {
    let mut b2 = (mac[4] ^ mac[2]).clamp(1, 254);
    let mut b3 = (mac[5].wrapping_add(mac[3])).clamp(1, 254);
    let mut cand = Ipv4Addr::new(169, 254, b2, b3);
    if conflict == Some(cand) {
        b3 = if b3 < 254 { b3 + 1 } else { 1 };
        b2 = if b2 < 254 { b2 } else { 1 };
        cand = Ipv4Addr::new(169, 254, b2, b3);
    }
    cand
}

pub fn build_dhcp_discover(xid: u32, mac: [u8; 6]) -> Vec<u8> {
    let mut p = bootp_base(xid, mac);
    p.extend_from_slice(&[53, 1, DHCP_DISCOVER]);
    append_common_dhcp_opts(&mut p, mac);
    p.push(255);
    if p.len() < 300 {
        p.resize(300, 0);
    }
    p
}

pub fn build_dhcp_request(
    xid: u32,
    mac: [u8; 6],
    requested_ip: Ipv4Addr,
    server_ip: Option<Ipv4Addr>,
) -> Vec<u8> {
    let mut p = bootp_base(xid, mac);
    p.extend_from_slice(&[53, 1, DHCP_REQUEST]);
    p.extend_from_slice(&[50, 4]);
    p.extend_from_slice(&requested_ip.octets());
    if let Some(srv) = server_ip {
        p.extend_from_slice(&[54, 4]);
        p.extend_from_slice(&srv.octets());
    }
    append_common_dhcp_opts(&mut p, mac);
    p.push(255);
    if p.len() < 300 {
        p.resize(300, 0);
    }
    p
}

/// Build an RFC 2131 `BOOTREPLY` (`DHCPOFFER`, `DHCPACK`, or `DHCPNAK`) answering the head unit's
/// `udhcpc` DHCPv4 client on the isolated CarPlay CDC-NCM link.
pub fn build_dhcp_server_reply(
    req: &CarDhcpReq,
    msg_type: u8,
    server_ip: Ipv4Addr,
    yiaddr: Ipv4Addr,
    prefix_len: u8,
) -> Vec<u8> {
    let mut p = vec![0u8; 240];
    p[0] = 2; // BOOTREPLY
    p[1] = 1; // Ethernet (10Mb)
    p[2] = 6; // hlen = 6
    p[4..8].copy_from_slice(&req.xid.to_be_bytes());
    p[10..12].copy_from_slice(&req.flags.to_be_bytes());
    if msg_type != DHCP_NAK {
        p[12..16].copy_from_slice(&req.ciaddr.octets());
        p[16..20].copy_from_slice(&yiaddr.octets());
        p[20..24].copy_from_slice(&server_ip.octets());
    }
    p[28..34].copy_from_slice(&req.client_mac);
    p[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    // Option 53: DHCP Message Type
    p.extend_from_slice(&[53, 1, msg_type]);
    // Option 54: Server Identifier (mandatory per RFC 2131; BusyBox udhcpc drops offers without it)
    p.extend_from_slice(&[54, 4]);
    p.extend_from_slice(&server_ip.octets());

    if msg_type != DHCP_NAK {
        let pfx = prefix_len.clamp(8, 30);
        let mask_u32 = !0u32 << (32 - pfx);
        let mask = Ipv4Addr::from(mask_u32);
        let bcast = Ipv4Addr::from(u32::from(yiaddr) | !mask_u32);

        // Option 51: IP Address Lease Time (3600s)
        p.extend_from_slice(&[51, 4]);
        p.extend_from_slice(&3600u32.to_be_bytes());
        // Option 58: Renewal (T1) Time (1800s)
        p.extend_from_slice(&[58, 4]);
        p.extend_from_slice(&1800u32.to_be_bytes());
        // Option 59: Rebinding (T2) Time (3150s)
        p.extend_from_slice(&[59, 4]);
        p.extend_from_slice(&3150u32.to_be_bytes());
        // Option 1: Subnet Mask
        p.extend_from_slice(&[1, 4]);
        p.extend_from_slice(&mask.octets());
        // Option 28: Broadcast Address
        p.extend_from_slice(&[28, 4]);
        p.extend_from_slice(&bcast.octets());
        // Option 3: Router (on-link CarPlay peer = server_ip)
        p.extend_from_slice(&[3, 4]);
        p.extend_from_slice(&server_ip.octets());
        // Option 6: DNS Server
        p.extend_from_slice(&[6, 4]);
        p.extend_from_slice(&server_ip.octets());
        // Option 15: Domain Name = "local"
        p.extend_from_slice(&[15, 5]);
        p.extend_from_slice(b"local");
    }

    p.push(255);
    if p.len() < 300 {
        p.resize(300, 0);
    }
    p
}

/// Choose `(dst_mac, dst_ip)` for a DHCPv4 server reply per RFC 2131 §4.1 (with `force_broadcast`
/// fallback when a client retries `DHCPDISCOVER`).
pub fn dhcp_reply_targets(
    req: &CarDhcpReq,
    msg_type: u8,
    yiaddr: Ipv4Addr,
    l2_src_mac: Option<[u8; 6]>,
    force_broadcast: bool,
) -> ([u8; 6], Ipv4Addr) {
    if msg_type == DHCP_NAK || force_broadcast {
        ([0xff; 6], Ipv4Addr::BROADCAST)
    } else if !req.ciaddr.is_unspecified() {
        (l2_src_mac.unwrap_or(req.client_mac), req.ciaddr)
    } else if (req.flags & 0x8000) != 0 {
        ([0xff; 6], Ipv4Addr::BROADCAST)
    } else {
        (req.client_mac, yiaddr)
    }
}

fn bootp_base(xid: u32, mac: [u8; 6]) -> Vec<u8> {
    let mut p = vec![0u8; 240];
    p[0] = 1; // BOOTREQUEST
    p[1] = 1; // Ethernet (10Mb)
    p[2] = 6; // hlen = 6
    p[4..8].copy_from_slice(&xid.to_be_bytes());
    p[10..12].copy_from_slice(&0x8000u16.to_be_bytes()); // Broadcast flag
    p[28..34].copy_from_slice(&mac);
    p[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
    p
}

fn append_common_dhcp_opts(p: &mut Vec<u8>, mac: [u8; 6]) {
    // Option 61: Client-identifier (0x01 + MAC)
    p.extend_from_slice(&[61, 7, 1]);
    p.extend_from_slice(&mac);
    // Option 12: Host Name = "iPhone"
    p.extend_from_slice(&[12, 6]);
    p.extend_from_slice(b"iPhone");
    // Option 55: Parameter Request List (Subnet Mask, Router, DNS, Domain, Broadcast)
    p.extend_from_slice(&[55, 5, 1, 3, 6, 15, 28]);
}

fn internet_checksum(chunks: &[&[u8]]) -> u16 {
    let mut sum: u32 = 0;
    let mut carry_byte: Option<u8> = None;
    for chunk in chunks {
        let mut slice = *chunk;
        if let Some(prev) = carry_byte.take() {
            if let Some((&first, rest)) = slice.split_first() {
                sum += u32::from(u16::from_be_bytes([prev, first]));
                slice = rest;
            } else {
                carry_byte = Some(prev);
                continue;
            }
        }
        let mut it = slice.chunks_exact(2);
        for pair in &mut it {
            sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
        }
        if let Some(&rem) = it.remainder().first() {
            carry_byte = Some(rem);
        }
    }
    if let Some(last) = carry_byte {
        sum += u32::from(u16::from_be_bytes([last, 0]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let folded = !(sum as u16);
    if folded == 0 {
        0xffff
    } else {
        folded
    }
}

/// Wrap a UDP payload into a raw IPv4 `src_ip:src_port -> dst_ip:dst_port` packet with valid IPv4
/// and UDP checksums for `AF_PACKET` `SOCK_DGRAM` (`ETH_P_IP`).
pub fn wrap_ipv4_udp(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = (8 + payload.len()) as u16;
    let total_len = (20 + 8 + payload.len()) as u16;
    let mut ip = [0u8; 20];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&total_len.to_be_bytes());
    ip[4..6].copy_from_slice(&1u16.to_be_bytes());
    ip[8] = 64; // TTL
    ip[9] = 17; // UDP
    ip[12..16].copy_from_slice(&src_ip.octets());
    ip[16..20].copy_from_slice(&dst_ip.octets());
    let ip_csum = internet_checksum(&[&ip]);
    ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    let mut udp = [0u8; 8];
    udp[0..2].copy_from_slice(&src_port.to_be_bytes());
    udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    udp[4..6].copy_from_slice(&udp_len.to_be_bytes());
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src_ip.octets());
    pseudo[4..8].copy_from_slice(&dst_ip.octets());
    pseudo[9] = 17;
    pseudo[10..12].copy_from_slice(&udp_len.to_be_bytes());
    let udp_csum = internet_checksum(&[&pseudo, &udp, payload]);
    udp[6..8].copy_from_slice(&udp_csum.to_be_bytes());

    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&ip);
    out.extend_from_slice(&udp);
    out.extend_from_slice(payload);
    out
}

/// Wrap a UDP payload into a raw IPv4 `0.0.0.0:src_port -> 255.255.255.255:dst_port` packet.
pub fn wrap_ipv4_udp_broadcast(src_port: u16, dst_port: u16, payload: &[u8]) -> Vec<u8> {
    wrap_ipv4_udp(
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
        src_port,
        dst_port,
        payload,
    )
}

/// RFC 3927 §2.4 Gratuitous ARP Announcement (`spa == tpa == ip`, `tha == 00:00:00:00:00:00`).
pub fn build_arp_announce(mac: [u8; 6], ip: Ipv4Addr) -> [u8; 28] {
    let mut arp = [0u8; 28];
    arp[0..2].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
    arp[2..4].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
    arp[4] = 6;
    arp[5] = 4;
    arp[6..8].copy_from_slice(&1u16.to_be_bytes()); // ARP Request
    arp[8..14].copy_from_slice(&mac);
    arp[14..18].copy_from_slice(&ip.octets());
    arp[24..28].copy_from_slice(&ip.octets());
    arp
}

fn mask_to_prefix(mask: Ipv4Addr) -> u8 {
    u32::from(mask).leading_ones() as u8
}

fn default_prefix_for(ip: Ipv4Addr) -> u8 {
    let o = ip.octets();
    if o[0] == 169 && o[1] == 254 {
        16
    } else if o[0] == 10 {
        8
    } else if o[0] == 172 && (16..=31).contains(&o[1]) {
        16
    } else {
        24
    }
}

pub fn parse_dhcp_reply(pkt: &[u8], expected_xid: u32, our_mac: [u8; 6]) -> Option<DhcpReply> {
    if pkt.len() < 240 || pkt[0] != 2 {
        return None;
    }
    let xid = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if xid != expected_xid || pkt[28..34] != our_mac || pkt[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }
    let yiaddr = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
    let siaddr = Ipv4Addr::new(pkt[20], pkt[21], pkt[22], pkt[23]);

    let mut msg_type: Option<u8> = None;
    let mut subnet_mask: Option<Ipv4Addr> = None;
    let mut server_id: Option<Ipv4Addr> = None;
    let mut i = 240;
    while i < pkt.len() {
        let opt = pkt[i];
        if opt == 0 {
            i += 1;
            continue;
        }
        if opt == 255 {
            break;
        }
        let len = *pkt.get(i + 1)? as usize;
        let data = pkt.get(i + 2..i + 2 + len)?;
        match (opt, len) {
            (53, 1) => msg_type = Some(data[0]),
            (1, 4) => subnet_mask = Some(Ipv4Addr::new(data[0], data[1], data[2], data[3])),
            (54, 4) => server_id = Some(Ipv4Addr::new(data[0], data[1], data[2], data[3])),
            _ => {}
        }
        i += 2 + len;
    }
    let msg_type = msg_type?;
    let prefix_len = subnet_mask
        .map(mask_to_prefix)
        .filter(|&p| (8..=30).contains(&p))
        .unwrap_or_else(|| default_prefix_for(yiaddr));
    let server_ip = server_id.or_else(|| (!siaddr.is_unspecified()).then_some(siaddr));
    Some(DhcpReply {
        msg_type,
        yiaddr,
        prefix_len,
        server_ip,
    })
}

pub fn parse_car_dhcp_request(pkt: &[u8], our_mac: [u8; 6]) -> Option<CarDhcpReq> {
    if pkt.len() < 240 || pkt[0] != 1 || pkt[1] != 1 || pkt[2] != 6 {
        return None;
    }
    if pkt[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }
    let mut client_mac = [0u8; 6];
    client_mac.copy_from_slice(&pkt[28..34]);
    if client_mac == our_mac || client_mac == [0; 6] {
        return None;
    }
    let xid = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let flags = u16::from_be_bytes([pkt[10], pkt[11]]);
    let ciaddr = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);

    let mut msg_type: Option<u8> = None;
    let mut requested_ip: Option<Ipv4Addr> = None;
    let mut host_name: Option<String> = None;
    let mut i = 240;
    while i < pkt.len() {
        let opt = pkt[i];
        if opt == 0 {
            i += 1;
            continue;
        }
        if opt == 255 {
            break;
        }
        let len = *pkt.get(i + 1)? as usize;
        let data = pkt.get(i + 2..i + 2 + len)?;
        match (opt, len) {
            (53, 1) => msg_type = Some(data[0]),
            (50, 4) => requested_ip = Some(Ipv4Addr::new(data[0], data[1], data[2], data[3])),
            (12, n) if n >= 1 => {
                host_name = Some(String::from_utf8_lossy(data).trim().to_string());
            }
            _ => {}
        }
        i += 2 + len;
    }

    Some(CarDhcpReq {
        msg_type: msg_type?,
        xid,
        flags,
        ciaddr,
        requested_ip,
        client_mac,
        host_name,
    })
}

pub fn parse_l3_frame(
    ethertype: u16,
    l3: &[u8],
    our_xid: u32,
    our_mac: [u8; 6],
) -> Option<L3Observation> {
    match ethertype {
        0x0806 if l3.len() >= 28 => {
            // ARP
            let htype = u16::from_be_bytes([l3[0], l3[1]]);
            let ptype = u16::from_be_bytes([l3[2], l3[3]]);
            if htype != 1 || ptype != 0x0800 || l3[8..14] == our_mac {
                return None;
            }
            let spa = Ipv4Addr::new(l3[14], l3[15], l3[16], l3[17]);
            if !spa.is_unspecified() && !spa.is_loopback() && !spa.is_broadcast() {
                return Some(L3Observation::PeerIpv4(spa));
            }
            None
        }
        0x0800 if l3.len() >= 20 && (l3[0] >> 4) == 4 => {
            let ihl = ((l3[0] & 0x0f) as usize) * 4;
            if ihl < 20 || l3.len() < ihl {
                return None;
            }
            let proto = l3[9];
            let src_ip = Ipv4Addr::new(l3[12], l3[13], l3[14], l3[15]);
            if proto == 17 && l3.len() >= ihl + 8 {
                let sp = u16::from_be_bytes([l3[ihl], l3[ihl + 1]]);
                let dp = u16::from_be_bytes([l3[ihl + 2], l3[ihl + 3]]);
                let avail = l3.len() - ihl;
                let ulen = (u16::from_be_bytes([l3[ihl + 4], l3[ihl + 5]]) as usize).min(avail);
                if sp == 67 && dp == 68 && ulen >= 8 {
                    let payload = &l3[ihl + 8..ihl + ulen];
                    if let Some(mut reply) = parse_dhcp_reply(payload, our_xid, our_mac) {
                        if reply.server_ip.is_none() && !src_ip.is_unspecified() {
                            reply.server_ip = Some(src_ip);
                        }
                        return Some(L3Observation::Dhcp(reply));
                    }
                } else if sp == 68 && dp == 67 && ulen >= 8 {
                    let payload = &l3[ihl + 8..ihl + ulen];
                    if let Some(req) = parse_car_dhcp_request(payload, our_mac) {
                        return Some(L3Observation::CarDhcp(req));
                    }
                }
            }
            if !src_ip.is_unspecified()
                && !src_ip.is_loopback()
                && !src_ip.is_multicast()
                && !src_ip.is_broadcast()
            {
                return Some(L3Observation::PeerIpv4(src_ip));
            }
            None
        }
        _ => None,
    }
}

fn summarize_l3_frame(ethertype: u16, l3: &[u8]) -> String {
    match ethertype {
        0x0806 if l3.len() >= 28 => {
            let op = u16::from_be_bytes([l3[6], l3[7]]);
            let spa = Ipv4Addr::new(l3[14], l3[15], l3[16], l3[17]);
            let tpa = Ipv4Addr::new(l3[24], l3[25], l3[26], l3[27]);
            format!("ARP op={op} {spa} -> {tpa}")
        }
        0x0800 if l3.len() >= 20 && (l3[0] >> 4) == 4 => {
            let ihl = ((l3[0] & 0x0f) as usize) * 4;
            let proto = l3[9];
            let src = Ipv4Addr::new(l3[12], l3[13], l3[14], l3[15]);
            let dst = Ipv4Addr::new(l3[16], l3[17], l3[18], l3[19]);
            if proto == 17 && l3.len() >= ihl + 8 {
                let sp = u16::from_be_bytes([l3[ihl], l3[ihl + 1]]);
                let dp = u16::from_be_bytes([l3[ihl + 2], l3[ihl + 3]]);
                format!("IPv4 UDP {src}:{sp} -> {dst}:{dp}")
            } else if proto == 6 && l3.len() >= ihl + 14 {
                let sp = u16::from_be_bytes([l3[ihl], l3[ihl + 1]]);
                let dp = u16::from_be_bytes([l3[ihl + 2], l3[ihl + 3]]);
                let flags = l3[ihl + 13];
                format!("IPv4 TCP {src}:{sp} -> {dst}:{dp} flags=0x{flags:02x}")
            } else {
                format!("IPv4 proto={proto} {src} -> {dst}")
            }
        }
        0x86dd if l3.len() >= 40 => {
            let nh = l3[6];
            if nh == 17 && l3.len() >= 48 {
                let sp = u16::from_be_bytes([l3[40], l3[41]]);
                let dp = u16::from_be_bytes([l3[42], l3[43]]);
                format!("IPv6 UDP :{sp} -> :{dp}")
            } else if nh == 6 && l3.len() >= 54 {
                let sp = u16::from_be_bytes([l3[40], l3[41]]);
                let dp = u16::from_be_bytes([l3[42], l3[43]]);
                format!("IPv6 TCP :{sp} -> :{dp}")
            } else {
                format!("IPv6 nh={nh}")
            }
        }
        _ => format!("ethertype=0x{ethertype:04x}"),
    }
}

fn format_mac(m: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        m[0], m[1], m[2], m[3], m[4], m[5]
    )
}

#[cfg(target_os = "linux")]
fn iface_is_up(iface: &str) -> bool {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/flags"))
        .ok()
        .and_then(|s| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok())
        .is_some_and(|flags| (flags & (libc::IFF_UP as u32)) != 0)
}

#[cfg(target_os = "linux")]
fn start_platform_worker(
    iface: &str,
    stop: Arc<AtomicBool>,
    session_stop: Arc<AtomicBool>,
    state: Arc<Mutex<DhcpSnapshot>>,
) {
    let Ok(c_if) = std::ffi::CString::new(iface) else {
        return;
    };
    // SAFETY: `c_if` is a NUL-terminated string.
    let ifindex = unsafe { libc::if_nametoindex(c_if.as_ptr()) };
    if ifindex == 0 {
        return;
    }
    let mac = netif::iface_mac_bytes(iface).unwrap_or([0x02, 0x43, 0x50, 0x32, 0x41, 0x41]);

    // Synchronously open & bind `AF_PACKET` BEFORE returning so callers can invoke `DhcpHandle::start`
    // right BEFORE `ip link set <iface> up` and capture `AS22`'s `+240 µs` `DHCPDISCOVER #1`!
    // SAFETY: `AF_PACKET` `SOCK_DGRAM` bound exclusively to `ifindex` for isolated L2 DHCP/ARP.
    let fd = unsafe {
        let s = libc::socket(
            libc::AF_PACKET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            i32::from((libc::ETH_P_ALL as u16).to_be()),
        );
        if s < 0 {
            let e = std::io::Error::last_os_error();
            carplog(&format!(
                "WARN dhcpv4 AF_PACKET open on {iface} failed: {e}"
            ));
            let ll = derive_ipv4ll(mac, None);
            netif::apply(&netif::ipv4_isolation_plan(
                iface,
                ll,
                16,
                netif::CARPLAY_TABLE,
            ));
            let mut g = state.lock().unwrap();
            g.mode = "ipv4ll";
            g.assigned_ip = Some(ll);
            g.prefix_len = 16;
            carplog(&format!("dhcpv4 fallback ipv4ll {ll}/16 on {iface}"));
            return;
        }
        let rcvbuf: libc::c_int = 262_144;
        let _ = libc::setsockopt(
            s,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const rcvbuf).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let mut sll: libc::sockaddr_ll = std::mem::zeroed();
        sll.sll_family = libc::AF_PACKET as libc::sa_family_t;
        sll.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
        sll.sll_ifindex = ifindex as libc::c_int;
        if libc::bind(
            s,
            (&raw const sll).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        ) < 0
        {
            let e = std::io::Error::last_os_error();
            libc::close(s);
            carplog(&format!("WARN dhcpv4 bind on {iface} failed: {e}"));
            return;
        }
        let tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 30_000,
        };
        let _ = libc::setsockopt(
            s,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const tv).cast::<libc::c_void>(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        s
    };

    let iface_owned = iface.to_string();
    if std::thread::Builder::new()
        .name("cp2aa-dhcp".into())
        .spawn(move || {
            run_dhcp_worker(&iface_owned, ifindex, mac, fd, stop, session_stop, state);
        })
        .is_err()
    {
        // SAFETY: `fd` was not transferred to a worker thread when `spawn` failed.
        unsafe {
            libc::close(fd);
        }
    }
}

#[cfg(target_os = "linux")]
fn run_dhcp_worker(
    iface: &str,
    ifindex: u32,
    mac: [u8; 6],
    fd: libc::c_int,
    stop: Arc<AtomicBool>,
    session_stop: Arc<AtomicBool>,
    state: Arc<Mutex<DhcpSnapshot>>,
) {
    let rnd = crate::sys::random32();
    let xid = u32::from_ne_bytes([rnd[0], rnd[1], rnd[2], rnd[3]]).max(1);

    let send_l2_to = |dst_mac: [u8; 6], ethertype: u16, payload: &[u8]| {
        // SAFETY: valid `sockaddr_ll` send on bound `fd`.
        unsafe {
            let mut dst: libc::sockaddr_ll = std::mem::zeroed();
            dst.sll_family = libc::AF_PACKET as libc::sa_family_t;
            dst.sll_protocol = ethertype.to_be();
            dst.sll_ifindex = ifindex as libc::c_int;
            dst.sll_halen = 6;
            dst.sll_addr[..6].copy_from_slice(&dst_mac);
            let _ = libc::sendto(
                fd,
                payload.as_ptr().cast::<libc::c_void>(),
                payload.len(),
                0,
                (&raw const dst).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            );
        }
    };
    let send_l2 = |ethertype: u16, payload: &[u8]| send_l2_to([0xff; 6], ethertype, payload);

    // Wait briefly for `netif::isolation_plan` to set `IFF_UP` before transmitting anything;
    // incoming frames on `fd` are already buffered by the kernel during this window!
    let wait_up = Instant::now();
    while !iface_is_up(iface)
        && wait_up.elapsed() < Duration::from_millis(400)
        && !stop.load(Ordering::Relaxed)
        && !session_stop.load(Ordering::Relaxed)
    {
        std::thread::sleep(Duration::from_millis(10));
    }

    let discover_wire = wrap_ipv4_udp_broadcast(68, 67, &build_dhcp_discover(xid, mac));
    let started = Instant::now();
    // Wait 60 ms before our first client DHCPDISCOVER so DHCP-client head units (like MG3 AS22,
    // which transmits DHCPDISCOVER at +240 µs!) switch us cleanly into `server_mode` with zero
    // redundant client broadcast probes.
    let probe_schedule_ms: &[u64] = &[60, 240, 600, 1050, 1650, 2400];
    let mut next_probe_idx = 0usize;
    let mut leased = false;
    let mut server_mode = false;
    let mut offers_sent = 0u32;
    let mut ipv4ll_applied = false;
    let mut pending_offer: Option<(DhcpReply, Instant)> = None;
    let mut second_arp_at: Option<(Ipv4Addr, Instant)> = None;
    let mut rx_logged = 0u32;
    let mut buf = [0u8; 2048];

    carplog(&format!(
        "dhcpv4 dual-role started on {iface} (ifindex={ifindex} mac={} xid=0x{xid:08x})",
        format_mac(mac)
    ));

    while !stop.load(Ordering::Relaxed) && !session_stop.load(Ordering::Relaxed) {
        let elapsed_ms = started.elapsed().as_millis() as u64;

        if !server_mode
            && !leased
            && pending_offer.is_none()
            && next_probe_idx < probe_schedule_ms.len()
            && elapsed_ms >= probe_schedule_ms[next_probe_idx]
        {
            send_l2(libc::ETH_P_IP as u16, &discover_wire);
            next_probe_idx += 1;
        }

        // If neither a car DHCP client nor a car DHCP server spoke within 400 ms, configure
        // RFC 3927 IPv4LL so `_carplay-ctrl._tcp` has a valid `A` record while continuing to
        // listen for both late `DHCPDISCOVER` (from car `udhcpc`) and `DHCPOFFER` (from `udhcpd`).
        if !server_mode
            && !leased
            && !ipv4ll_applied
            && pending_offer.is_none()
            && elapsed_ms >= 400
        {
            let conflict = state.lock().unwrap().observed_peers.first().copied();
            let ll = derive_ipv4ll(mac, conflict);
            netif::apply(&netif::ipv4_isolation_plan(
                iface,
                ll,
                16,
                netif::CARPLAY_TABLE,
            ));
            let arp = build_arp_announce(mac, ll);
            send_l2(libc::ETH_P_ARP as u16, &arp);
            second_arp_at = Some((ll, Instant::now() + Duration::from_millis(120)));
            ipv4ll_applied = true;
            {
                let mut g = state.lock().unwrap();
                g.mode = "ipv4ll";
                g.assigned_ip = Some(ll);
                g.prefix_len = 16;
            }
            carplog(&format!(
                "dhcpv4 assigned RFC3927 IPv4LL {ll}/16 on {iface} (continuing dual-role listen)"
            ));
        }

        if let Some((ip, due)) = second_arp_at {
            if Instant::now() >= due {
                second_arp_at = None;
                let arp = build_arp_announce(mac, ip);
                send_l2(libc::ETH_P_ARP as u16, &arp);
            }
        }

        if let Some((ref offer, req_at)) = pending_offer.clone() {
            if !server_mode && !leased && req_at.elapsed() >= Duration::from_millis(200) {
                apply_lease(iface, mac, offer, &state, &send_l2, "offer-timeout-commit");
                second_arp_at = Some((offer.yiaddr, Instant::now() + Duration::from_millis(120)));
                leased = true;
                pending_offer = None;
            }
        }

        // SAFETY: bounded read into `buf` + `sockaddr_ll` on valid `fd`.
        let (n, proto_be, l2_src) = unsafe {
            let mut from: libc::sockaddr_ll = std::mem::zeroed();
            let mut flen = std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t;
            let r = libc::recvfrom(
                fd,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
                0,
                (&raw mut from).cast::<libc::sockaddr>(),
                &raw mut flen,
            );
            if r <= 0 {
                continue;
            }
            // Ignore our own outgoing frames (PACKET_OUTGOING = 4)
            if from.sll_pkttype == 4 {
                continue;
            }
            let src_mac = if from.sll_halen >= 6 {
                let mut m = [0u8; 6];
                m.copy_from_slice(&from.sll_addr[..6]);
                if m == mac {
                    continue;
                }
                Some(m)
            } else {
                None
            };
            (r as usize, u16::from_be(from.sll_protocol), src_mac)
        };

        if rx_logged < 12 {
            rx_logged += 1;
            carplog(&format!(
                "ncm rx frame #{rx_logged} on {iface}: src={:?} len={n}B {}",
                l2_src.map(format_mac),
                summarize_l3_frame(proto_be, &buf[..n])
            ));
        }

        if let Some(obs) = parse_l3_frame(proto_be, &buf[..n], xid, mac) {
            match obs {
                L3Observation::CarDhcp(req) => {
                    if !matches!(req.msg_type, DHCP_DISCOVER | DHCP_REQUEST | DHCP_INFORM) {
                        continue;
                    }
                    if !server_mode {
                        server_mode = true;
                        pending_offer = None;
                        netif::apply(&netif::ipv4_isolation_plan(
                            iface,
                            CARPLAY_SERVER_IP,
                            CARPLAY_SERVER_PREFIX,
                            netif::CARPLAY_TABLE,
                        ));
                        netif::strip_default_routes(iface);
                        let arp = build_arp_announce(mac, CARPLAY_SERVER_IP);
                        send_l2(libc::ETH_P_ARP as u16, &arp);
                        second_arp_at = Some((
                            CARPLAY_SERVER_IP,
                            Instant::now() + Duration::from_millis(100),
                        ));
                        {
                            let mut g = state.lock().unwrap();
                            g.mode = "dhcp-server";
                            g.assigned_ip = Some(CARPLAY_SERVER_IP);
                            g.prefix_len = CARPLAY_SERVER_PREFIX;
                            g.server_ip = Some(CARPLAY_SERVER_IP);
                            g.leased_peer_ip = Some(CARPLAY_CLIENT_LEASE_IP);
                            if !g.observed_peers.contains(&CARPLAY_CLIENT_LEASE_IP) {
                                g.observed_peers.insert(0, CARPLAY_CLIENT_LEASE_IP);
                            }
                        }
                        carplog(&format!(
                            "dhcpv4 server activated on {iface}: server={}/{} -> leasing {} to car mac={} host={:?}",
                            CARPLAY_SERVER_IP,
                            CARPLAY_SERVER_PREFIX,
                            CARPLAY_CLIENT_LEASE_IP,
                            format_mac(req.client_mac),
                            req.host_name
                        ));
                    }

                    let reply_type = match req.msg_type {
                        DHCP_DISCOVER => DHCP_OFFER,
                        DHCP_INFORM => DHCP_ACK,
                        DHCP_REQUEST => {
                            let desired = req
                                .requested_ip
                                .or_else(|| (!req.ciaddr.is_unspecified()).then_some(req.ciaddr));
                            if desired.is_none_or(|ip| ip == CARPLAY_CLIENT_LEASE_IP) {
                                DHCP_ACK
                            } else {
                                DHCP_NAK
                            }
                        }
                        _ => continue,
                    };

                    let bootp = build_dhcp_server_reply(
                        &req,
                        reply_type,
                        CARPLAY_SERVER_IP,
                        CARPLAY_CLIENT_LEASE_IP,
                        CARPLAY_SERVER_PREFIX,
                    );

                    // On the first DISCOVER, honor RFC 2131 §4.1 strictly (unicast to chaddr/yiaddr
                    // when flags=0, broadcast when flags=0x8000). If the client retries DISCOVER
                    // despite an earlier unicast OFFER, also send broadcast so BSD-socket clients
                    // bound to 0.0.0.0:68 receive it too.
                    let force_bcast = req.msg_type == DHCP_DISCOVER && offers_sent > 0;
                    if req.msg_type == DHCP_DISCOVER {
                        offers_sent += 1;
                    }
                    let (dst_mac, dst_ip) = dhcp_reply_targets(
                        &req,
                        reply_type,
                        CARPLAY_CLIENT_LEASE_IP,
                        l2_src,
                        false,
                    );
                    let wire = wrap_ipv4_udp(CARPLAY_SERVER_IP, dst_ip, 67, 68, &bootp);
                    send_l2_to(dst_mac, libc::ETH_P_IP as u16, &wire);
                    if force_bcast && dst_ip != Ipv4Addr::BROADCAST {
                        let bcast_wire =
                            wrap_ipv4_udp(CARPLAY_SERVER_IP, Ipv4Addr::BROADCAST, 67, 68, &bootp);
                        send_l2_to([0xff; 6], libc::ETH_P_IP as u16, &bcast_wire);
                    }
                    if reply_type == DHCP_ACK {
                        state.lock().unwrap().peer_acked = true;
                        let arp = build_arp_announce(mac, CARPLAY_SERVER_IP);
                        send_l2(libc::ETH_P_ARP as u16, &arp);
                    }
                    let reply_name = match reply_type {
                        DHCP_OFFER => "DHCPOFFER",
                        DHCP_ACK => "DHCPACK",
                        DHCP_NAK => "DHCPNAK",
                        _ => "DHCPREPLY",
                    };
                    carplog(&format!(
                        "dhcpv4 server rx type={} xid=0x{:08x} flags=0x{:04x} req_ip={:?} ciaddr={} from {} -> tx {reply_name} {} (dst_ip={dst_ip} dst_mac={})",
                        req.msg_type,
                        req.xid,
                        req.flags,
                        req.requested_ip,
                        req.ciaddr,
                        format_mac(req.client_mac),
                        CARPLAY_CLIENT_LEASE_IP,
                        format_mac(dst_mac)
                    ));
                }
                L3Observation::PeerIpv4(peer_ip) => {
                    let assigned = state.lock().unwrap().assigned_ip;
                    if Some(peer_ip) != assigned {
                        let mut g = state.lock().unwrap();
                        if !g.observed_peers.contains(&peer_ip) {
                            g.observed_peers.push(peer_ip);
                            drop(g);
                            carplog(&format!("ncm observed car IPv4 peer {peer_ip} on {iface}"));
                        }
                    }
                }
                L3Observation::Dhcp(reply) if !server_mode => match reply.msg_type {
                    DHCP_OFFER if !leased => {
                        carplog(&format!(
                            "dhcpv4 rx DHCPOFFER {}/{} server={:?} on {iface}",
                            reply.yiaddr, reply.prefix_len, reply.server_ip
                        ));
                        let req = wrap_ipv4_udp_broadcast(
                            68,
                            67,
                            &build_dhcp_request(xid, mac, reply.yiaddr, reply.server_ip),
                        );
                        send_l2(libc::ETH_P_IP as u16, &req);
                        pending_offer = Some((reply, Instant::now()));
                    }
                    DHCP_ACK => {
                        apply_lease(iface, mac, &reply, &state, &send_l2, "ack");
                        second_arp_at =
                            Some((reply.yiaddr, Instant::now() + Duration::from_millis(120)));
                        leased = true;
                        pending_offer = None;
                    }
                    DHCP_NAK => {
                        carplog(&format!("WARN dhcpv4 rx DHCPNAK on {iface}"));
                        pending_offer = None;
                    }
                    _ => {}
                },
                L3Observation::Dhcp(_) => {}
            }
        }
    }

    // SAFETY: `fd` is owned solely by this worker thread.
    unsafe {
        libc::close(fd);
    }
}

#[cfg(target_os = "linux")]
fn apply_lease(
    iface: &str,
    mac: [u8; 6],
    reply: &DhcpReply,
    state: &Arc<Mutex<DhcpSnapshot>>,
    send_l2: &impl Fn(u16, &[u8]),
    reason: &str,
) {
    netif::apply(&netif::ipv4_isolation_plan(
        iface,
        reply.yiaddr,
        reply.prefix_len,
        netif::CARPLAY_TABLE,
    ));
    netif::strip_default_routes(iface);
    let arp = build_arp_announce(mac, reply.yiaddr);
    send_l2(libc::ETH_P_ARP as u16, &arp);
    {
        let mut g = state.lock().unwrap();
        g.mode = "dhcp";
        g.assigned_ip = Some(reply.yiaddr);
        g.prefix_len = reply.prefix_len;
        if let Some(srv) = reply.server_ip {
            g.server_ip = Some(srv);
            if !g.observed_peers.contains(&srv) {
                g.observed_peers.insert(0, srv);
            }
        }
    }
    carplog(&format!(
        "dhcpv4 configured lease {}/{} server={:?} ({reason}) on {iface}",
        reply.yiaddr, reply.prefix_len, reply.server_ip
    ));
}

#[cfg(not(target_os = "linux"))]
fn start_platform_worker(
    _iface: &str,
    _stop: Arc<AtomicBool>,
    _session_stop: Arc<AtomicBool>,
    _state: Arc<Mutex<DhcpSnapshot>>,
) {
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ones_complement_sum(chunks: &[&[u8]]) -> u16 {
        let mut sum: u32 = 0;
        let mut buf = Vec::new();
        for c in chunks {
            buf.extend_from_slice(c);
        }
        if buf.len() % 2 == 1 {
            buf.push(0);
        }
        for pair in buf.chunks_exact(2) {
            sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        sum as u16
    }

    #[test]
    fn discover_and_offer_ack_roundtrip_via_l3_parser() {
        let mac = [0xfa, 0xd1, 0xe3, 0x82, 0x7d, 0xd8];
        let xid = 0x1234_5678;
        let disc = build_dhcp_discover(xid, mac);
        assert_eq!(disc.len(), 300);
        assert_eq!(&disc[236..240], &DHCP_MAGIC_COOKIE);
        let wire = wrap_ipv4_udp_broadcast(68, 67, &disc);
        assert_eq!(wire.len(), 328); // + 14B Ethernet II = 342B on USB NCM!
        assert_eq!(wire[0], 0x45);
        assert_eq!(&wire[16..20], &[255, 255, 255, 255]);
        assert_eq!(ones_complement_sum(&[&wire[..20]]), 0xffff);

        // Construct a synthetic DHCPOFFER from head unit 192.168.1.1 -> 192.168.1.2/24
        let mut offer = vec![0u8; 240];
        offer[0] = 2; // BOOTREPLY
        offer[1] = 1;
        offer[2] = 6;
        offer[4..8].copy_from_slice(&xid.to_be_bytes());
        offer[16..20].copy_from_slice(&[192, 168, 1, 2]);
        offer[28..34].copy_from_slice(&mac);
        offer[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        offer.extend_from_slice(&[
            53, 1, DHCP_OFFER, 1, 4, 255, 255, 255, 0, 54, 4, 192, 168, 1, 1, 255,
        ]);

        let l3 = wrap_ipv4_udp(
            Ipv4Addr::new(192, 168, 1, 1),
            Ipv4Addr::BROADCAST,
            67,
            68,
            &offer,
        );
        let parsed = parse_l3_frame(0x0800, &l3, xid, mac);
        assert_eq!(
            parsed,
            Some(L3Observation::Dhcp(DhcpReply {
                msg_type: DHCP_OFFER,
                yiaddr: Ipv4Addr::new(192, 168, 1, 2),
                prefix_len: 24,
                server_ip: Some(Ipv4Addr::new(192, 168, 1, 1)),
            }))
        );

        let req = build_dhcp_request(
            xid,
            mac,
            Ipv4Addr::new(192, 168, 1, 2),
            Some(Ipv4Addr::new(192, 168, 1, 1)),
        );
        assert!(req.windows(6).any(|w| w == [50, 4, 192, 168, 1, 2]));
        assert!(req.windows(6).any(|w| w == [54, 4, 192, 168, 1, 1]));
    }

    #[test]
    fn car_udhcpc_342b_discover_and_request_answered_by_isolated_dhcp_server() {
        let our_mac = [0x4e, 0x4a, 0xed, 0x1a, 0xee, 0x59];
        let car_mac = [0x82, 0x03, 0xa6, 0x60, 0x41, 0x44];
        let car_xid = 0x77aa_5511;

        // Build BusyBox udhcpc's exact 300B BOOTP DHCPDISCOVER (flags=0x0000 unicast -> 328B L3 / 342B Eth)
        let mut car_disc = build_dhcp_discover(car_xid, car_mac);
        car_disc[10..12].copy_from_slice(&0u16.to_be_bytes());
        let car_disc_l3 = wrap_ipv4_udp_broadcast(68, 67, &car_disc);
        assert_eq!(car_disc_l3.len(), 328);

        // Must NOT match when `chaddr == our_mac`, MUST match as `CarDhcp` when `chaddr == car_mac`!
        assert_eq!(
            parse_l3_frame(0x0800, &car_disc_l3, 99, car_mac),
            None,
            "must ignore our own reflected DHCPDISCOVER"
        );
        let Some(L3Observation::CarDhcp(req)) = parse_l3_frame(0x0800, &car_disc_l3, 99, our_mac)
        else {
            panic!("expected CarDhcp observation for AS22 342B DHCPDISCOVER");
        };
        assert_eq!(req.msg_type, DHCP_DISCOVER);
        assert_eq!(req.xid, car_xid);
        assert_eq!(req.flags, 0);
        assert_eq!(req.client_mac, car_mac);

        // Build our DHCPOFFER (172.20.10.1 -> 172.20.10.2/24) and verify client parser + checksums!
        let offer_bootp = build_dhcp_server_reply(
            &req,
            DHCP_OFFER,
            CARPLAY_SERVER_IP,
            CARPLAY_CLIENT_LEASE_IP,
            CARPLAY_SERVER_PREFIX,
        );
        assert_eq!(offer_bootp.len(), 300);
        let (dst_mac, dst_ip) = dhcp_reply_targets(
            &req,
            DHCP_OFFER,
            CARPLAY_CLIENT_LEASE_IP,
            Some(car_mac),
            false,
        );
        assert_eq!(dst_mac, car_mac);
        assert_eq!(dst_ip, CARPLAY_CLIENT_LEASE_IP);

        let offer_l3 = wrap_ipv4_udp(CARPLAY_SERVER_IP, dst_ip, 67, 68, &offer_bootp);
        assert_eq!(ones_complement_sum(&[&offer_l3[..20]]), 0xffff);
        let udp_len = u16::from_be_bytes([offer_l3[24], offer_l3[25]]);
        let mut pseudo = [0u8; 12];
        pseudo[0..4].copy_from_slice(&CARPLAY_SERVER_IP.octets());
        pseudo[4..8].copy_from_slice(&dst_ip.octets());
        pseudo[9] = 17;
        pseudo[10..12].copy_from_slice(&udp_len.to_be_bytes());
        assert_eq!(
            ones_complement_sum(&[&pseudo, &offer_l3[20..]]),
            0xffff,
            "UDP checksum must verify cleanly for BusyBox udhcpc raw socket"
        );

        // Verify a standard DHCP client (`parse_dhcp_reply`) accepts our DHCPOFFER + Server-ID!
        let parsed_offer =
            parse_dhcp_reply(&offer_bootp, car_xid, car_mac).expect("valid DHCPOFFER");
        assert_eq!(parsed_offer.msg_type, DHCP_OFFER);
        assert_eq!(parsed_offer.yiaddr, CARPLAY_CLIENT_LEASE_IP);
        assert_eq!(parsed_offer.prefix_len, 24);
        assert_eq!(parsed_offer.server_ip, Some(CARPLAY_SERVER_IP));

        // Now car sends DHCPREQUEST for 172.20.10.2 -> server replies DHCPACK!
        let car_req_bootp = build_dhcp_request(
            car_xid,
            car_mac,
            CARPLAY_CLIENT_LEASE_IP,
            Some(CARPLAY_SERVER_IP),
        );
        let car_req_l3 = wrap_ipv4_udp_broadcast(68, 67, &car_req_bootp);
        let Some(L3Observation::CarDhcp(req2)) = parse_l3_frame(0x0800, &car_req_l3, 99, our_mac)
        else {
            panic!("expected CarDhcp REQUEST");
        };
        assert_eq!(req2.msg_type, DHCP_REQUEST);
        assert_eq!(req2.requested_ip, Some(CARPLAY_CLIENT_LEASE_IP));
        assert_eq!(req2.flags, 0x8000);
        let (ack_mac, ack_ip) =
            dhcp_reply_targets(&req2, DHCP_ACK, CARPLAY_CLIENT_LEASE_IP, None, false);
        assert_eq!(ack_mac, [0xff; 6]);
        assert_eq!(ack_ip, Ipv4Addr::BROADCAST);

        let ack_bootp = build_dhcp_server_reply(
            &req2,
            DHCP_ACK,
            CARPLAY_SERVER_IP,
            CARPLAY_CLIENT_LEASE_IP,
            CARPLAY_SERVER_PREFIX,
        );
        let parsed_ack = parse_dhcp_reply(&ack_bootp, car_xid, car_mac).expect("valid DHCPACK");
        assert_eq!(parsed_ack.msg_type, DHCP_ACK);
        assert_eq!(parsed_ack.yiaddr, CARPLAY_CLIENT_LEASE_IP);
    }

    #[test]
    fn arp_sniffer_and_ipv4ll_conflict_avoidance() {
        let our_mac = [0xfa, 0xd1, 0xe3, 0x82, 0x7d, 0xd8];
        let car_mac = [0x52, 0x4c, 0x13, 0x88, 0xea, 0x5d];
        let car_ll = Ipv4Addr::new(169, 254, 98, 21);
        let arp = build_arp_announce(car_mac, car_ll);
        assert_eq!(
            parse_l3_frame(0x0806, &arp, 1, our_mac),
            Some(L3Observation::PeerIpv4(car_ll))
        );

        let first = derive_ipv4ll(our_mac, None);
        assert_eq!(first.octets()[0..2], [169, 254]);
        assert!((1..=254).contains(&first.octets()[2]));
        assert!((1..=254).contains(&first.octets()[3]));
        let stepped = derive_ipv4ll(our_mac, Some(first));
        assert_ne!(stepped, first);
    }
}
