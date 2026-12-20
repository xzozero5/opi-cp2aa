//! Phone-side CarPlay AirPlay controller (`AirPlay/566.25.21`):
//! - Discovers the head unit via `:7100` `/ctrl-int/1/connect` invite, `_airplay._tcp` mDNS,
//!   DHCPv4/L2 peer observation, and IPv6/IPv4 neighbours on the isolated CDC-NCM link.
//! - Negotiates `SETUP /setup` (`et=1`), `GET /info`, `eventPort` (`requestUI`, `changeModes`,
//!   `forceKeyFrame`, `hidSendReport`, `setNightMode`), `RECORD /`, `modesChanged` (`MainScreen` +
//!   `MainAudio` = Controller `1/1`), `SETUP / (type=110)` H.264 screen stream, and
//!   `SETUP / (type=100)` `S16BE` PCM RTP media audio stream.
//! - Dynamically switches `MainAudio` (`type=100`) to bidirectional `speechRecognition` /
//!   `telephony` (`input=true`, `dataPort=<our_mic_udp>`) whenever Android Auto opens `CH_MIC`,
//!   forwarding live head-unit microphone RTP packets straight into Android Auto!

use super::{mdns, rtsp, video};
use crate::{
    audio::AudioRing,
    bringup::carplog_deferred,
    dhcp::DhcpHandle,
    h264::{AccessUnit, NalType},
    runtime_config::CarPlayRuntimeConfig,
    sys,
};
use aes::cipher::{KeyIvInit, StreamCipher};
use anyhow::{bail, Context, Result};
use bytes::Bytes;
use plist::{Dictionary, Integer, Value};
use sha2::{Digest, Sha512};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{
        IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpStream, UdpSocket,
    },
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

type Cipher = ctr::Ctr128BE<aes::Aes128>;

const AUDIO_STREAM_TYPE_MAIN: u64 = 100;
const AUDIO_FMT_PCM_48000_16BIT_STEREO: u64 = 1 << 15; // 0x8000
const AUDIO_FMT_PCM_44100_16BIT_STEREO: u64 = 1 << 11; // 0x0800
const AUDIO_FRAMES_PER_PACKET: u32 = 352;
const AUDIO_RTP_PAYLOAD_TYPE: u8 = 100;

/// Supported CarPlay bidirectional input PCM formats `(audioFormat_bit, sample_rate_hz, channels)`,
/// ordered with `16 kHz mono` (`0x10`) first to match Android Auto `CH_MIC` (`16 kHz mono`) 1:1.
const INPUT_AUDIO_FORMATS: &[(u64, u32, u32)] = &[
    (1 << 4, 16_000, 1),  // 0x0010: PCM 16 kHz 16-bit mono
    (1 << 6, 24_000, 1),  // 0x0040: PCM 24 kHz 16-bit mono
    (1 << 8, 32_000, 1),  // 0x0100: PCM 32 kHz 16-bit mono
    (1 << 2, 8_000, 1),   // 0x0004: PCM 8 kHz 16-bit mono
    (1 << 14, 48_000, 1), // 0x4000: PCM 48 kHz 16-bit mono
    (1 << 15, 48_000, 2), // 0x8000: PCM 48 kHz 16-bit stereo
    (1 << 11, 44_100, 2), // 0x0800: PCM 44.1 kHz 16-bit stereo
];

const VOICE_NONE: u8 = 0;
const VOICE_SPEECH_RECOGNIZING: u8 = 1;
const VOICE_PHONE_CALL: u8 = 2;

/// Canonical 42-byte binary plist encoding an empty dictionary (`{}`), with root object `0` at
/// byte offset `8` (required by `AirPlay/210.81` binary-plist parsers on `opcode=5` keepalives).
const KEEPALIVE_STATS_BODY: &[u8; 42] = b"bplist00\xd0\x08\x00\x00\x00\x00\x00\x00\x01\x01\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x09";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarMicSpec {
    pub audio_type: &'static str,
    pub fmt_bit: u64,
    pub rate: u32,
    pub channels: u32,
    pub voice_state: u8,
}

fn dict(values: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Dictionary(
        values
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}
fn number(n: u64) -> Value {
    match i64::try_from(n) {
        Ok(signed) => Value::Integer(Integer::from(signed)),
        Err(_) => Value::Integer(n.into()),
    }
}
fn signed_number(n: i64) -> Value {
    Value::Integer(Integer::from(n))
}
fn text(s: &str) -> Value {
    Value::String(s.into())
}
fn get_i64(v: &Value) -> Option<i64> {
    if let Some(n) = v
        .as_signed_integer()
        .or_else(|| v.as_unsigned_integer().and_then(|u| i64::try_from(u).ok()))
    {
        return Some(n);
    }
    let s = v.as_string()?.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}
fn get_number(v: &Value) -> Option<u64> {
    v.as_unsigned_integer()
        .or_else(|| v.as_signed_integer().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| {
            let s = v.as_string()?.trim();
            s.strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .map_or_else(|| s.parse().ok(), |h| u64::from_str_radix(h, 16).ok())
        })
}
fn port(v: &Value, name: &str) -> Result<u16> {
    v.as_dictionary()
        .and_then(|d| d.get(name))
        .and_then(get_number)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|n| *n != 0)
        .with_context(|| format!("missing/invalid {name}"))
}
fn encode(value: &Value) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    value.to_writer_binary(&mut b)?;
    Ok(b)
}

struct Control {
    socket: TcpStream,
    buffer: Vec<u8>,
    sequence: u32,
    late_replies: HashMap<u32, rtsp::Request>,
}

impl Control {
    fn request(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        self.request_with_timeout(method, path, body, Duration::from_secs(10))
    }

    fn request_with_timeout(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        self.sequence += 1;
        let expected_seq = self.sequence;
        let payload = body.as_ref().map(encode).transpose()?.unwrap_or_default();
        let mut request = format!(
            "{method} {path} RTSP/1.0\r\nCSeq: {expected_seq}\r\nUser-Agent: AirPlay/{}\r\n",
            mdns::SRCVERS
        );
        if body.is_some() {
            request.push_str(&format!(
                "Content-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        request.push_str("\r\n");
        let _ = self.socket.set_read_timeout(Some(timeout));
        self.socket.write_all(request.as_bytes())?;
        self.socket.write_all(&payload)?;

        let reply = loop {
            if let Some(stashed) = self.late_replies.remove(&expected_seq) {
                break stashed;
            }
            let msg = match read_message(&mut self.socket, &mut self.buffer) {
                Ok(m) => m,
                Err(e) => {
                    let _ = self.socket.set_read_timeout(Some(Duration::from_secs(10)));
                    return Err(e);
                }
            };
            if msg.method != "RTSP/1.0" {
                let _ = self.socket.set_read_timeout(Some(Duration::from_secs(10)));
                bail!("invalid RTSP response");
            }
            match msg.cseq().and_then(|s| s.parse::<u32>().ok()) {
                Some(seq) if seq == expected_seq => break msg,
                Some(seq) if seq < expected_seq => {
                    tracing::debug!(
                        seq,
                        expected_seq,
                        "discarding late RTSP reply for earlier timed-out CSeq"
                    );
                }
                Some(seq) => {
                    self.late_replies.insert(seq, msg);
                }
                None => break msg,
            }
        };
        let _ = self.socket.set_read_timeout(Some(Duration::from_secs(10)));

        let status: u16 = reply.uri.parse().context("RTSP status")?;
        if path != "/feedback" {
            carplog_deferred(format!(
                "rtsp {method} {path} (cseq={expected_seq}) -> {status}"
            ));
            tracing::info!(status, method, path, "car RTSP response");
        }
        if !(200..300).contains(&status) {
            bail!("car rejected {method} {path}: RTSP {status}");
        }
        if reply.body.is_empty() {
            return Ok(Value::Dictionary(Dictionary::new()));
        }
        Value::from_reader(std::io::Cursor::new(&reply.body))
            .context("invalid binary plist response")
    }

    fn request_raw(
        &mut self,
        method: &str,
        path: &str,
        content_type: &str,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(u16, Bytes)> {
        self.sequence += 1;
        let expected_seq = self.sequence;
        let request = format!(
            "{method} {path} RTSP/1.0\r\nCSeq: {expected_seq}\r\nUser-Agent: AirPlay/{}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
            mdns::SRCVERS,
            payload.len()
        );
        let _ = self.socket.set_read_timeout(Some(timeout));
        self.socket.write_all(request.as_bytes())?;
        self.socket.write_all(payload)?;

        let reply = loop {
            if let Some(stashed) = self.late_replies.remove(&expected_seq) {
                break stashed;
            }
            let msg = match read_message(&mut self.socket, &mut self.buffer) {
                Ok(m) => m,
                Err(e) => {
                    let _ = self.socket.set_read_timeout(Some(Duration::from_secs(10)));
                    return Err(e);
                }
            };
            if msg.method != "RTSP/1.0" {
                let _ = self.socket.set_read_timeout(Some(Duration::from_secs(10)));
                bail!("invalid RTSP response");
            }
            match msg.cseq().and_then(|s| s.parse::<u32>().ok()) {
                Some(seq) if seq == expected_seq => break msg,
                Some(seq) if seq < expected_seq => {}
                Some(seq) => {
                    self.late_replies.insert(seq, msg);
                }
                None => break msg,
            }
        };
        let _ = self.socket.set_read_timeout(Some(Duration::from_secs(10)));
        let status: u16 = reply.uri.parse().context("RTSP status")?;
        carplog_deferred(format!(
            "rtsp {method} {path} (cseq={expected_seq}) -> {status} ({}B)",
            reply.body.len()
        ));
        Ok((status, reply.body))
    }
}

/// Build the 33-byte CarPlay MFi-SAP `/auth-setup` client hello (`0x01 || ephemeral_x25519_pub`).
/// Uses ephemeral Curve25519 (`ring::agreement::X25519`); the MFi signature is generated by the
/// head unit's own coprocessor (zero Apple secret on our side).
pub fn build_mfi_sap_hello() -> Result<[u8; 33]> {
    let rng = ring::rand::SystemRandom::new();
    let priv_key = ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::X25519, &rng)
        .map_err(|_| anyhow::anyhow!("X25519 keygen failed"))?;
    let pub_key = priv_key
        .compute_public_key()
        .map_err(|_| anyhow::anyhow!("X25519 pubkey failed"))?;
    let mut out = [0u8; 33];
    out[0] = 0x01;
    out[1..33].copy_from_slice(pub_key.as_ref());
    Ok(out)
}

fn read_message(socket: &mut TcpStream, buffer: &mut Vec<u8>) -> Result<rtsp::Request> {
    loop {
        match rtsp::Request::parse(buffer) {
            Ok((message, used)) => {
                buffer.drain(..used);
                return Ok(message);
            }
            Err(rtsp::RtspParseError::Incomplete) => {}
            Err(e) => return Err(e.into()),
        }
        if buffer.len() > 2 * 1024 * 1024 {
            bail!("RTSP message exceeds 2 MiB");
        }
        let mut temp = [0u8; 8192];
        let n = socket.read(&mut temp)?;
        if n == 0 {
            bail!("car closed RTSP connection");
        }
        buffer.extend_from_slice(&temp[..n]);
    }
}

fn with_port(peer: SocketAddr, port: u16) -> SocketAddr {
    match peer {
        SocketAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(*v6.ip(), port, 0, v6.scope_id())),
        SocketAddr::V4(v4) => SocketAddr::V4(SocketAddrV4::new(*v4.ip(), port)),
    }
}

fn configure_tcp(socket: TcpStream) -> Result<TcpStream> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    Ok(socket)
}

fn tcp(address: SocketAddr) -> Result<TcpStream> {
    let socket = TcpStream::connect_timeout(&address, Duration::from_secs(3))?;
    configure_tcp(socket)
}

/// Locate the car's IPv6 link-local neighbour on the isolated NCM link.
pub fn find_peer(iface: &str) -> Result<SocketAddrV6> {
    let iface_c = std::ffi::CString::new(iface)?;
    // SAFETY: iface_c is a valid NUL-terminated interface name.
    let scope = unsafe { libc::if_nametoindex(iface_c.as_ptr()) };
    if scope == 0 {
        bail!("NCM interface {iface} missing");
    }
    for _ in 0..25 {
        probe_ipv6_multicast(iface);
        if let Some(v6) = read_ipv6_neighbours(iface).into_iter().next() {
            let peer = SocketAddrV6::new(v6, 5000, 0, scope);
            carplog_deferred(format!("found car IPv6 peer {peer} on {iface}"));
            return Ok(peer);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("no car IPv6 neighbour on {iface}")
}

fn probe_ipv6_multicast(iface: &str) {
    let _ = std::process::Command::new("ping")
        .args(["-6", "-c", "1", "-W", "1", "-I", iface, "ff02::1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn read_ipv6_neighbours(iface: &str) -> Vec<Ipv6Addr> {
    let Ok(out) = std::process::Command::new("ip")
        .args(["-6", "neigh", "show", "dev", iface])
        .output()
    else {
        return Vec::new();
    };
    let mut res = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.contains("FAILED") || line.contains("INCOMPLETE") {
            continue;
        }
        if let Some(addr) = line
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<Ipv6Addr>().ok())
        {
            if addr.segments()[0] & 0xffc0 == 0xfe80 && !res.contains(&addr) {
                res.push(addr);
            }
        }
    }
    res
}

fn read_ipv4_candidates(iface: &str, extra_v4: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    let mut res = Vec::new();
    let our_v4 = mdns::iface_ipv4(iface);
    for &ip in extra_v4 {
        if !ip.is_loopback() && Some(ip) != our_v4 && !res.contains(&ip) {
            res.push(ip);
        }
    }
    if let Some(v4) = our_v4 {
        let oct = v4.octets();
        if oct[0..2] != [169, 254] {
            let gw = Ipv4Addr::new(oct[0], oct[1], oct[2], 1);
            if gw != v4 && !res.contains(&gw) {
                res.push(gw);
            }
        }
    }
    if let Ok(out) = std::process::Command::new("ip")
        .args(["-4", "neigh", "show", "dev", iface])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if line.contains("FAILED") || line.contains("INCOMPLETE") {
                continue;
            }
            if let Some(addr) = line
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<Ipv4Addr>().ok())
            {
                if !addr.is_loopback() && Some(addr) != our_v4 && !res.contains(&addr) {
                    res.push(addr);
                }
            }
        }
    }
    res
}

fn collect_candidates(
    iface: &str,
    scope: u32,
    snap: &mdns::DiscoverySnapshot,
    leased_acked_v4: Option<Ipv4Addr>,
    dhcp_peers: &[Ipv4Addr],
) -> Vec<SocketAddr> {
    let mut ports = Vec::with_capacity(3);
    if let Some(p) = snap.airplay_port.filter(|p| *p != 0) {
        ports.push(p);
    }
    for fallback_p in [5000u16, 7000u16] {
        if !ports.contains(&fallback_p) {
            ports.push(fallback_p);
        }
    }

    let v6_neigh = read_ipv6_neighbours(iface);
    let v4_cands = read_ipv4_candidates(iface, dhcp_peers);

    let mut out = Vec::new();
    let mut push = |sa: SocketAddr| {
        if !out.contains(&sa) {
            out.push(sa);
        }
    };

    for &p in &ports {
        if let Some(ip) = snap.invite_peer {
            match ip {
                IpAddr::V6(v6) => push(SocketAddr::V6(SocketAddrV6::new(v6, p, 0, scope))),
                IpAddr::V4(v4) => push(SocketAddr::V4(SocketAddrV4::new(v4, p))),
            }
        }
        for &v4 in &snap.airplay_v4 {
            push(SocketAddr::V4(SocketAddrV4::new(v4, p)));
        }
        if let Some(v4) = leased_acked_v4 {
            push(SocketAddr::V4(SocketAddrV4::new(v4, p)));
        }
        for &v6 in &snap.airplay_v6 {
            push(SocketAddr::V6(SocketAddrV6::new(v6, p, 0, scope)));
        }
        for &v6 in &v6_neigh {
            push(SocketAddr::V6(SocketAddrV6::new(v6, p, 0, scope)));
        }
        for &v4 in &v4_cands {
            push(SocketAddr::V4(SocketAddrV4::new(v4, p)));
        }
    }
    out
}

/// Sequentially dial AirPlay candidate endpoints (`250 ms` timeout per candidate) so we **never**
/// open two simultaneous TCP connections to a single-session `airplayd` (`[::]:5000`) when both
/// IPv4 (`172.20.10.2:5000`) and IPv6 (`[fe80::...]:5000`) are reachable.
fn connect_first_candidate(
    candidates: &[SocketAddr],
    per_addr_timeout: Duration,
) -> Result<(TcpStream, SocketAddr)> {
    let mut last_err = String::from("no candidates");
    for &addr in candidates {
        match TcpStream::connect_timeout(&addr, per_addr_timeout) {
            Ok(stream) => return Ok((configure_tcp(stream)?, addr)),
            Err(e) => last_err = format!("{addr}: {e}"),
        }
    }
    bail!("all AirPlay candidate connects failed (last: {last_err})")
}

fn ntp_now() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    ((now.as_secs() + 2_208_988_800) << 32)
        | ((u64::from(now.subsec_nanos()) << 32) / 1_000_000_000)
}

fn timing_reply(request: &[u8], now: u64) -> Option<[u8; 32]> {
    if request.len() < 32 || request[0] & 0xc0 != 0x80 || request[1..4] != [0xd2, 0x00, 0x07] {
        return None;
    }
    let mut reply = [0u8; 32];
    reply[..4].copy_from_slice(&[0x80, 0xd3, 0, 7]);
    reply[8..16].copy_from_slice(&request[24..32]);
    reply[16..24].copy_from_slice(&now.to_be_bytes());
    reply[24..32].copy_from_slice(&now.to_be_bytes());
    Some(reply)
}

const RESOURCE_MAIN_SCREEN: i64 = 1;
const RESOURCE_MAIN_AUDIO: i64 = 2;
const ENTITY_CONTROLLER: u64 = 1;
const ENTITY_ACCESSORY: u64 = 2;

fn build_modes_params(
    screen_to_car: bool,
    claim_audio: bool,
    voice_state: u8,
    screen_borrowed: bool,
    audio_borrowed: bool,
    audio_deferred: bool,
) -> Value {
    let screen_perm = if screen_to_car {
        ENTITY_ACCESSORY
    } else {
        ENTITY_CONTROLLER
    };
    let screen_cur = if screen_borrowed {
        ENTITY_ACCESSORY
    } else {
        screen_perm
    };
    let audio_perm = if claim_audio && !audio_deferred {
        ENTITY_CONTROLLER
    } else {
        ENTITY_ACCESSORY
    };
    let audio_cur = if audio_borrowed {
        ENTITY_ACCESSORY
    } else {
        audio_perm
    };
    let resources = Value::Array(vec![
        dict([
            ("resourceID", number(RESOURCE_MAIN_SCREEN as u64)),
            ("entity", number(screen_cur)),
            ("permanentEntity", number(screen_perm)),
        ]),
        dict([
            ("resourceID", number(RESOURCE_MAIN_AUDIO as u64)),
            ("entity", number(audio_cur)),
            ("permanentEntity", number(audio_perm)),
        ]),
    ]);
    let phone_call_entity = if voice_state == VOICE_PHONE_CALL {
        ENTITY_CONTROLLER
    } else {
        0
    };
    let (speech_entity, speech_mode) = if voice_state == VOICE_SPEECH_RECOGNIZING {
        (ENTITY_CONTROLLER, 2i64) // 2 = Recognizing (Apple CarPlay Spec §23.3.3.2)
    } else {
        (0u64, -1i64)
    };
    let app_states = Value::Array(vec![
        dict([
            ("appStateID", number(2)),
            ("entity", number(phone_call_entity)),
        ]),
        dict([("appStateID", number(3)), ("entity", number(0))]),
        dict([
            ("appStateID", number(1)),
            ("entity", number(speech_entity)),
            ("speechMode", signed_number(speech_mode)),
        ]),
    ]);
    dict([("resources", resources), ("appStates", app_states)])
}

fn build_modes_changed(
    screen_to_car: bool,
    claim_audio: bool,
    voice_state: u8,
    screen_borrowed: bool,
    audio_borrowed: bool,
    audio_deferred: bool,
) -> Value {
    dict([
        ("type", text("modesChanged")),
        (
            "params",
            build_modes_params(
                screen_to_car,
                claim_audio,
                voice_state,
                screen_borrowed,
                audio_borrowed,
                audio_deferred,
            ),
        ),
    ])
}

fn screen_take_constraint(info: &Value) -> Option<i64> {
    let resources = info
        .as_dictionary()?
        .get("modes")?
        .as_dictionary()?
        .get("resources")?
        .as_array()?;
    let screen = resources
        .iter()
        .filter_map(Value::as_dictionary)
        .find(|r| r.get("resourceID").and_then(get_i64) == Some(RESOURCE_MAIN_SCREEN))?;
    if screen.get("transferType").and_then(get_i64) != Some(1) {
        return None;
    }
    screen.get("takeConstraint").and_then(get_i64)
}

fn needs_initial_screen_sync(info: &Value) -> bool {
    screen_take_constraint(info).is_some()
}

/// Choose `(audioFormat_bit, sample_rate_hz)` for `type=100` `audioType="media"` from `/info`.
pub fn select_media_audio_format(info: &Value) -> (u64, u32) {
    let Some(list) = info
        .as_dictionary()
        .and_then(|d| d.get("audioFormats"))
        .and_then(Value::as_array)
    else {
        return (AUDIO_FMT_PCM_48000_16BIT_STEREO, 48_000);
    };
    let mut media_mask = 0u64;
    let mut any_main_mask = 0u64;
    for entry in list.iter().filter_map(Value::as_dictionary) {
        let ty = entry.get("type").and_then(get_number);
        let at = entry.get("audioType").and_then(Value::as_string);
        let out = entry
            .get("audioOutputFormats")
            .and_then(get_number)
            .unwrap_or(0);
        if ty.is_none() || ty == Some(AUDIO_STREAM_TYPE_MAIN) {
            any_main_mask |= out;
            if at.is_none() || at == Some("media") {
                media_mask |= out;
            }
        }
    }
    let mask = if media_mask != 0 {
        media_mask
    } else {
        any_main_mask
    };
    if mask & AUDIO_FMT_PCM_48000_16BIT_STEREO != 0 || mask == 0 {
        (AUDIO_FMT_PCM_48000_16BIT_STEREO, 48_000)
    } else if mask & AUDIO_FMT_PCM_44100_16BIT_STEREO != 0 {
        (AUDIO_FMT_PCM_44100_16BIT_STEREO, 44_100)
    } else {
        (AUDIO_FMT_PCM_48000_16BIT_STEREO, 48_000)
    }
}

fn collect_input_audio_masks(info: &Value) -> Option<(u64, u64, u64)> {
    let list = info
        .as_dictionary()
        .and_then(|d| d.get("audioFormats"))
        .and_then(Value::as_array)?;

    let mut speech_mask = 0u64;
    let mut telephony_mask = 0u64;
    let mut generic_in_mask = 0u64;

    for entry in list.iter().filter_map(Value::as_dictionary) {
        let ty = entry.get("type").and_then(get_number);
        if ty.is_some() && ty != Some(AUDIO_STREAM_TYPE_MAIN) {
            continue;
        }
        let inp = entry
            .get("audioInputFormats")
            .and_then(get_number)
            .unwrap_or(0);
        let out = entry
            .get("audioOutputFormats")
            .and_then(get_number)
            .unwrap_or(inp);
        let both = if out != 0 { inp & out } else { inp };
        if both == 0 {
            continue;
        }
        match entry.get("audioType").and_then(Value::as_string) {
            Some("speechRecognition") => speech_mask |= both,
            Some("telephony") => telephony_mask |= both,
            None | Some("default") => generic_in_mask |= both,
            _ => {}
        }
    }
    Some((speech_mask, telephony_mask, generic_in_mask))
}

fn select_from_priority_masks(order: [(&'static str, u8, u64); 3]) -> Option<CarMicSpec> {
    for (audio_type, voice_state, mask) in order {
        if mask == 0 {
            continue;
        }
        if let Some(&(fmt_bit, rate, channels)) = INPUT_AUDIO_FORMATS
            .iter()
            .find(|&&(bit, _, _)| mask & bit != 0)
        {
            return Some(CarMicSpec {
                audio_type,
                fmt_bit,
                rate,
                channels,
                voice_state,
            });
        }
    }
    None
}

fn default_telephony_mic_spec() -> CarMicSpec {
    CarMicSpec {
        audio_type: "telephony",
        fmt_bit: 1 << 4,
        rate: 16_000,
        channels: 1,
        voice_state: VOICE_PHONE_CALL,
    }
}

/// Select the best bidirectional microphone stream (`speechRecognition` preferred, else
/// `telephony`) from `/info.audioFormats` `audioInputFormats & audioOutputFormats`.
pub fn select_input_audio_spec(info: &Value) -> Option<CarMicSpec> {
    let Some((speech_mask, telephony_mask, generic_in_mask)) = collect_input_audio_masks(info)
    else {
        return Some(default_telephony_mic_spec());
    };
    select_from_priority_masks([
        ("speechRecognition", VOICE_SPEECH_RECOGNIZING, speech_mask),
        ("telephony", VOICE_PHONE_CALL, telephony_mask),
        ("telephony", VOICE_PHONE_CALL, generic_in_mask),
    ])
}

/// Select the best bidirectional full-duplex telephony stream (`telephony` preferred, else
/// `speechRecognition`) for active voice calls (e.g. Discord/LINE/phone over HFP SCO).
pub fn select_telephony_audio_spec(info: &Value) -> Option<CarMicSpec> {
    let Some((speech_mask, telephony_mask, generic_in_mask)) = collect_input_audio_masks(info)
    else {
        return Some(default_telephony_mic_spec());
    };
    select_from_priority_masks([
        ("telephony", VOICE_PHONE_CALL, telephony_mask),
        ("telephony", VOICE_PHONE_CALL, generic_in_mask),
        ("speechRecognition", VOICE_SPEECH_RECOGNIZING, speech_mask),
    ])
}

pub fn desired_mic_spec(
    speech: Option<CarMicSpec>,
    telephony: Option<CarMicSpec>,
    mic_requested: bool,
    call_active: bool,
) -> Option<CarMicSpec> {
    if call_active {
        telephony.or(speech)
    } else if mic_requested {
        speech.or(telephony)
    } else {
        None
    }
}

fn same_mic_spec(a: Option<CarMicSpec>, b: Option<CarMicSpec>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.audio_type == y.audio_type
                && x.fmt_bit == y.fmt_bit
                && x.rate == y.rate
                && x.channels == y.channels
                && x.voice_state == y.voice_state
        }
        _ => false,
    }
}

fn summarize_info(info: &Value) -> String {
    let Some(d) = info.as_dictionary() else {
        return "<non-dict>".into();
    };
    let mut parts = Vec::new();
    for k in [
        "name",
        "model",
        "manufacturer",
        "sourceVersion",
        "osBuildVersion",
        "statusFlags",
        "features",
        "modes",
        "audioFormats",
    ] {
        if let Some(v) = d.get(k) {
            let mut s = format!("{v:?}");
            if s.len() > 240 {
                s.truncate(237);
                s.push_str("...");
            }
            parts.push(format!("{k}={s}"));
        }
    }
    let keys: Vec<&str> = d.keys().map(String::as_str).collect();
    parts.push(format!("allKeys={keys:?}"));
    parts.join(" ")
}

fn summarize_displays(displays: &Value) -> String {
    let Some(arr) = displays.as_array() else {
        return format!("{displays:?}");
    };
    let entries: Vec<String> = arr
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let Some(d) = entry.as_dictionary() else {
                return format!("[{idx}]={entry:?}");
            };
            let mut fields = Vec::new();
            if let Some(uuid) = d.get("uuid").and_then(Value::as_string) {
                fields.push(format!("uuid={uuid:?}"));
            }
            if let Some(w) = d
                .get("widthPixels")
                .or_else(|| d.get("width"))
                .and_then(get_number)
            {
                fields.push(format!("width={w}"));
            }
            if let Some(h) = d
                .get("heightPixels")
                .or_else(|| d.get("height"))
                .and_then(get_number)
            {
                fields.push(format!("height={h}"));
            }
            for key in [
                "widthPhysical",
                "heightPhysical",
                "maxFPS",
                "features",
                "primaryInputDevice",
            ] {
                if let Some(val) = d.get(key) {
                    if key == "features" {
                        if let Some(n) = get_number(val) {
                            fields.push(format!("features=0x{n:x}"));
                            continue;
                        }
                    }
                    fields.push(format!("{key}={val:?}"));
                }
            }
            format!("[{idx}]{{{}}}", fields.join(", "))
        })
        .collect();
    entries.join(" ")
}

fn build_audio_setup_plist(
    audio_type: &str,
    fmt_bit: u64,
    input: bool,
    our_mic_data_port: Option<u16>,
    our_rtcp_port: u16,
) -> Value {
    let mut s = Dictionary::new();
    s.insert("streamConnectionID".into(), number(0));
    s.insert("type".into(), number(AUDIO_STREAM_TYPE_MAIN));
    s.insert("audioType".into(), text(audio_type));
    s.insert("audioFormat".into(), number(fmt_bit));
    s.insert("input".into(), Value::Boolean(input));
    if let Some(dp) = our_mic_data_port {
        s.insert("dataPort".into(), number(u64::from(dp)));
    }
    s.insert(
        "audioLatencyMs".into(),
        number(if input { 60 } else { 100 }),
    );
    s.insert("supportsRTPPacketRedundancy".into(), Value::Boolean(false));
    s.insert(
        "supportsHighAccuracyTimestamps".into(),
        Value::Boolean(true),
    );
    s.insert("controlPort".into(), number(u64::from(our_rtcp_port)));
    dict([("streams", Value::Array(vec![Value::Dictionary(s)]))])
}

const SCREEN_STREAM_TYPE: u64 = 110;

fn build_stream_teardown_plist(stream_type: u64, uuid: Option<&Value>) -> Value {
    let mut s = Dictionary::new();
    s.insert("type".into(), number(stream_type));
    if let Some(u) = uuid {
        s.insert("uuid".into(), u.clone());
    }
    dict([("streams", Value::Array(vec![Value::Dictionary(s)]))])
}

fn build_audio_teardown_plist() -> Value {
    build_stream_teardown_plist(AUDIO_STREAM_TYPE_MAIN, None)
}

/// Strip an RFC 3550 RTP v2 header (including optional CSRC list, header extension, and padding)
/// and return the raw `S16BE` PCM payload bytes.
pub fn extract_rtp_payload(pkt: &[u8]) -> Option<&[u8]> {
    if pkt.len() < 12 || (pkt[0] >> 6) != 2 {
        return None;
    }
    let padding = (pkt[0] & 0x20) != 0;
    let extension = (pkt[0] & 0x10) != 0;
    let cc = (pkt[0] & 0x0f) as usize;
    let mut offset = 12 + cc * 4;
    if extension {
        if offset + 4 > pkt.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([pkt[offset + 2], pkt[offset + 3]]) as usize;
        offset = offset.checked_add(4 + ext_words * 4)?;
    }
    let end = if padding {
        let pad_len = *pkt.last()? as usize;
        if pad_len == 0 || pad_len > pkt.len() {
            return None;
        }
        pkt.len() - pad_len
    } else {
        pkt.len()
    };
    (offset < end).then_some(&pkt[offset..end])
}

/// Choose RTP samples per packet: `20 ms` (`rate / 50`) for bidirectional `input=true` voice
/// streams (`320` for `16 kHz telephony`, `480` for `24 kHz speechRecognition`), while preserving
/// `AUDIO_FRAMES_PER_PACKET` (`352`) for output-only `media` audio.
pub fn audio_frames_per_packet(rate: u32, input: bool) -> u32 {
    if input {
        (rate / 50).clamp(160, 960)
    } else {
        AUDIO_FRAMES_PER_PACKET
    }
}

/// Inspect raw 16-bit PCM bytes as both big-endian (`S16BE`) and little-endian (`S16LE`),
/// returning `(be_peak, le_peak, be_mean_abs_diff, le_mean_abs_diff)` to diagnose endianness
/// and microphone signal level.
pub fn pcm_s16_endian_stats(pcm: &[u8]) -> (u16, u16, u32, u32) {
    let pairs = pcm.len() / 2;
    if pairs == 0 {
        return (0, 0, 0, 0);
    }
    let mut be_peak = 0u16;
    let mut le_peak = 0u16;
    let mut prev_be = 0i32;
    let mut prev_le = 0i32;
    let mut be_diff_sum = 0u64;
    let mut le_diff_sum = 0u64;
    for (idx, c) in pcm[..pairs * 2].chunks_exact(2).enumerate() {
        let be = i16::from_be_bytes([c[0], c[1]]);
        let le = i16::from_le_bytes([c[0], c[1]]);
        be_peak = be_peak.max(be.unsigned_abs());
        le_peak = le_peak.max(le.unsigned_abs());
        let be_i = i32::from(be);
        let le_i = i32::from(le);
        if idx > 0 {
            be_diff_sum += u64::from(be_i.abs_diff(prev_be));
            le_diff_sum += u64::from(le_i.abs_diff(prev_le));
        }
        prev_be = be_i;
        prev_le = le_i;
    }
    if pairs < 2 {
        return (be_peak, le_peak, 0, 0);
    }
    let steps = (pairs - 1) as u64;
    (
        be_peak,
        le_peak,
        (be_diff_sum / steps) as u32,
        (le_diff_sum / steps) as u32,
    )
}

fn hex_preview(bytes: &[u8], max_len: usize) -> String {
    use std::fmt::Write as _;
    let take = bytes.len().min(max_len);
    let mut out = String::with_capacity(take * 2);
    for b in &bytes[..take] {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Build one 12-byte RTP header with explicit `payload_type` (marker bit set on `seq == 0`) + PCM payload.
pub fn build_audio_rtp_packet_with_pt(
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    payload_type: u8,
    pcm_s16be: &[u8],
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(12 + pcm_s16be.len());
    pkt.push(0x80);
    let marker = if seq == 0 { 0x80 } else { 0x00 };
    pkt.push(marker | (payload_type & 0x7f));
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&timestamp.to_be_bytes());
    pkt.extend_from_slice(&ssrc.to_be_bytes());
    pkt.extend_from_slice(pcm_s16be);
    pkt
}

/// Build one 12-byte RTP header (`PT=100`, marker bit set on `seq == 0`) + `S16BE` PCM payload.
pub fn build_audio_rtp_packet(seq: u16, timestamp: u32, ssrc: u32, pcm_s16be: &[u8]) -> Vec<u8> {
    build_audio_rtp_packet_with_pt(seq, timestamp, ssrc, AUDIO_RTP_PAYLOAD_TYPE, pcm_s16be)
}

#[allow(clippy::too_many_arguments)]
fn spawn_audio_rtp_workers(
    rtp_sock: UdpSocket,
    rtcp_sock: UdpSocket,
    mic_rx_sock: Option<(UdpSocket, u32, u32)>,
    data_dst: SocketAddr,
    out_rate: u32,
    out_channels: u32,
    audio_ring: AudioRing,
    events: Arc<EventState>,
    session_stop: Arc<AtomicBool>,
    stream_stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let is_input = mic_rx_sock.is_some();
    let frames_per_packet = audio_frames_per_packet(out_rate.max(8_000), is_input);
    let tx_pt = Arc::new(AtomicU8::new(AUDIO_RTP_PAYLOAD_TYPE));

    let stop_rtcp_sess = session_stop.clone();
    let stop_rtcp_str = stream_stop.clone();
    let _ = std::thread::Builder::new()
        .name("cp2aa-audio-rtcp".into())
        .spawn(move || {
            let _ = rtcp_sock.set_read_timeout(Some(Duration::from_millis(200)));
            let mut b = [0u8; 512];
            while !stop_rtcp_sess.load(Ordering::Relaxed) && !stop_rtcp_str.load(Ordering::Relaxed)
            {
                let _ = rtcp_sock.recv_from(&mut b);
            }
        });

    if let Some((mic_sock, mic_rate, mic_ch)) = mic_rx_sock {
        let stop_mic_sess = session_stop.clone();
        let stop_mic_str = stream_stop.clone();
        let mic_ring = audio_ring.clone();
        let tx_pt_rx = tx_pt.clone();
        let _ = std::thread::Builder::new()
            .name("cp2aa-car-mic".into())
            .spawn(move || {
                let _ = mic_sock.set_read_timeout(Some(Duration::from_millis(100)));
                let mut b = [0u8; 2048];
                let mut rx_count = 0u64;
                let mut win_be_peak = 0u16;
                let mut win_le_peak = 0u16;
                let mut first_rtp_ts: Option<u32> = None;
                while !stop_mic_sess.load(Ordering::Relaxed)
                    && !stop_mic_str.load(Ordering::Relaxed)
                {
                    if let Ok((n, from)) = mic_sock.recv_from(&mut b) {
                        if n >= 12 {
                            if let Some(pcm_be) = extract_rtp_payload(&b[..n]) {
                                let pkt_pt = b[1] & 0x7f;
                                let pkt_ts = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                                if rx_count == 0 && (96..=127).contains(&pkt_pt) {
                                    tx_pt_rx.store(pkt_pt, Ordering::Relaxed);
                                }
                                let (be_peak, le_peak, be_diff, le_diff) =
                                    pcm_s16_endian_stats(pcm_be);
                                win_be_peak = win_be_peak.max(be_peak);
                                win_le_peak = win_le_peak.max(le_peak);
                                mic_ring.push_mic_s16be(pcm_be, mic_rate, mic_ch);
                                rx_count += 1;
                                if rx_count == 1 {
                                    first_rtp_ts = Some(pkt_ts);
                                    carplog_deferred(format!(
                                        "MIC first RTP packet from car {from} ({}B PCM @ {mic_rate}Hz/{mic_ch}ch pt={pkt_pt} hdr_hex={} be_peak={be_peak} le_peak={le_peak} be_diff={be_diff} le_diff={le_diff} hex={})",
                                        pcm_be.len(),
                                        hex_preview(&b[..12], 12),
                                        hex_preview(pcm_be, 12)
                                    ));
                                } else if rx_count == 2 {
                                    let ts_delta = first_rtp_ts
                                        .map(|prev| pkt_ts.wrapping_sub(prev))
                                        .unwrap_or(0);
                                    carplog_deferred(format!(
                                        "MIC second RTP packet from car (pt={pkt_pt} hdr_hex={} ts_delta={ts_delta})",
                                        hex_preview(&b[..12], 12)
                                    ));
                                } else if rx_count % 250 == 0 {
                                    carplog_deferred(format!(
                                        "MIC received {rx_count} RTP packets from car (pt={pkt_pt} be_peak={win_be_peak} le_peak={win_le_peak} be_diff={be_diff} le_diff={le_diff})"
                                    ));
                                    win_be_peak = 0;
                                    win_le_peak = 0;
                                }
                            }
                        }
                    }
                }
            });
    }

    std::thread::Builder::new()
        .name("cp2aa-audio".into())
        .spawn(move || {
            let rate = out_rate.max(8_000);
            let ch = out_channels.clamp(1, 2);
            let period_ns = u64::from(frames_per_packet) * 1_000_000_000 / u64::from(rate);
            let period = Duration::from_nanos(period_ns);
            let rnd = sys::random32();
            let ssrc = u32::from_ne_bytes([rnd[4], rnd[5], rnd[6], rnd[7]]).max(1);
            let mut seq = 0u16;
            let mut ts = 0u32;
            let frame_bytes = frames_per_packet as usize * ch as usize * 2;
            let mut pcm_be = Vec::with_capacity(frame_bytes);
            let silence = vec![0u8; frame_bytes];
            let mut sent = 0u64;
            let mut win_tx_be_peak = 0u16;
            let mut next_due = Instant::now();

            while !session_stop.load(Ordering::Relaxed) && !stream_stop.load(Ordering::Relaxed) {
                let payload: &[u8] = if events.audio_borrowed.load(Ordering::Relaxed) {
                    &silence
                } else {
                    audio_ring.pull_pcm_s16be(frames_per_packet as usize, rate, ch, &mut pcm_be);
                    &pcm_be
                };
                if is_input {
                    let (be_peak, _, _, _) = pcm_s16_endian_stats(payload);
                    win_tx_be_peak = win_tx_be_peak.max(be_peak);
                }
                let cur_pt = tx_pt.load(Ordering::Relaxed);
                let pkt = build_audio_rtp_packet_with_pt(seq, ts, ssrc, cur_pt, payload);
                if let Err(e) = rtp_sock.send_to(&pkt, data_dst) {
                    carplog_deferred(format!("WARN audio RTP send_to {data_dst} ended: {e}"));
                    break;
                }
                seq = seq.wrapping_add(1);
                ts = ts.wrapping_add(frames_per_packet);
                sent += 1;
                if sent == 1 {
                    carplog_deferred(format!(
                        "AUDIO first S16BE RTP packet sent -> {data_dst} ({rate} Hz / {ch}ch frames={frames_per_packet} pt={cur_pt})"
                    ));
                } else if sent == 200 || sent % 2000 == 0 {
                    let st = audio_ring.stats();
                    if is_input {
                        carplog_deferred(format!(
                            "AUDIO streamed {sent} RTP pkts (active={} aa_media_in={} aa_voice_in={} car_mic_in={} tx_be_peak={win_tx_be_peak})",
                            st.active_packets_out,
                            st.media_chunks_in,
                            st.voice_chunks_in,
                            st.mic_rtp_packets_in
                        ));
                        win_tx_be_peak = 0;
                    } else {
                        carplog_deferred(format!(
                            "AUDIO streamed {sent} RTP pkts (active={} aa_media_in={} aa_voice_in={} car_mic_in={})",
                            st.active_packets_out,
                            st.media_chunks_in,
                            st.voice_chunks_in,
                            st.mic_rtp_packets_in
                        ));
                    }
                }

                next_due += period;
                let now = Instant::now();
                if next_due > now {
                    std::thread::sleep(next_due - now);
                } else if now - next_due > Duration::from_millis(100) {
                    next_due = now;
                }
            }
        })?;
    Ok(())
}

fn parse_info_display(info: &Value, fallback_uuid: &str) -> (u32, u32, Value) {
    let mut w = 800u32;
    let mut h = 480u32;
    let mut uuid: Option<Value> = None;
    if let Some(d) = info.as_dictionary() {
        if let Some(disp) = d
            .get("displays")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_dictionary)
        {
            let pw = disp
                .get("widthPixels")
                .or_else(|| disp.get("width"))
                .and_then(get_number)
                .unwrap_or(0);
            let ph = disp
                .get("heightPixels")
                .or_else(|| disp.get("height"))
                .and_then(get_number)
                .unwrap_or(0);
            if pw > 0 && ph > 0 {
                w = pw as u32;
                h = ph as u32;
            }
            uuid = disp.get("uuid").cloned();
        }
        if uuid.is_none() {
            uuid = d.get("uuid").cloned();
        }
    }
    (w, h, uuid.unwrap_or_else(|| text(fallback_uuid)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarInputEvent {
    Touch {
        down: bool,
        x: u32,
        y: u32,
        max_x: u32,
        max_y: u32,
    },
    NightMode(bool),
    MediaKey {
        usage_page: u16,
        usage: u16,
        down: bool,
    },
}

#[derive(Debug, Clone)]
struct TouchHidSpec {
    uuid: String,
    uses_report_id: bool,
    max_x: u32,
    max_y: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MediaFieldKind {
    Variable {
        bit_offset: usize,
        bit_size: usize,
        usage_page: u16,
        usage: u16,
    },
    Array {
        bit_offset: usize,
        bit_size: usize,
        logical_min: i32,
        logical_max: i32,
        usages: Vec<(u16, u16)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaField {
    report_id: Option<u8>,
    kind: MediaFieldKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaHidSpec {
    uuid: String,
    uses_report_id: bool,
    fields: Vec<MediaField>,
}

const HID_PAGE_TELEPHONY: u16 = 0x0b;
const HID_PAGE_CONSUMER: u16 = 0x0c;

fn hid_signed(data: &[u8]) -> i32 {
    match data.len() {
        0 => 0,
        1 => i32::from(data[0] as i8),
        2 => i32::from(i16::from_le_bytes([data[0], data[1]])),
        _ => i32::from_le_bytes([data[0], data[1], data[2], data[3]]),
    }
}

fn decode_hid_usage(page: u16, data: &[u8], val: u32) -> (u16, u16) {
    if data.len() == 4 {
        ((val >> 16) as u16, (val & 0xffff) as u16)
    } else {
        (page, val as u16)
    }
}

fn inspect_media_descriptor(desc: &[u8]) -> Option<(bool, Vec<MediaField>)> {
    #[derive(Clone, Copy, Default)]
    struct HidGlobals {
        page: u16,
        logical_min: i32,
        logical_max: i32,
        report_size: usize,
        report_count: usize,
        report_id: Option<u8>,
    }

    let mut globals = HidGlobals::default();
    let mut stack: Vec<HidGlobals> = Vec::new();
    let mut uses_report_id = false;
    let mut bit_offsets: HashMap<Option<u8>, usize> = HashMap::new();
    let mut local_usages: Vec<(u16, u16)> = Vec::new();
    let mut usage_min: Option<(u16, u16)> = None;
    let mut usage_max: Option<(u16, u16)> = None;
    let mut fields: Vec<MediaField> = Vec::new();

    let mut i = 0;
    while i < desc.len() {
        let b = desc[i];
        if b == 0xfe {
            let len = desc.get(i + 1).copied().unwrap_or(0) as usize;
            i = i.saturating_add(3 + len);
            continue;
        }
        let sz = match b & 0x03 {
            3 => 4,
            n => n as usize,
        };
        let Some(data) = desc.get(i + 1..i + 1 + sz) else {
            break;
        };
        i += 1 + sz;
        let val = data
            .iter()
            .rev()
            .fold(0u32, |acc, &x| (acc << 8) | u32::from(x));
        let kind = (b >> 2) & 0x03;
        let tag = b >> 4;
        match (kind, tag) {
            (1, 0x0) => globals.page = val as u16,
            (1, 0x1) => globals.logical_min = hid_signed(data),
            (1, 0x2) => {
                let s = hid_signed(data);
                globals.logical_max = if globals.logical_min >= 0 && s < 0 {
                    i32::try_from(val).unwrap_or(i32::MAX)
                } else {
                    s
                };
            }
            (1, 0x7) => globals.report_size = val as usize,
            (1, 0x8) => {
                globals.report_id = Some(val as u8);
                uses_report_id = true;
            }
            (1, 0x9) => globals.report_count = val as usize,
            (1, 0xA) => stack.push(globals),
            (1, 0xB) => {
                if let Some(prev) = stack.pop() {
                    globals = prev;
                }
            }
            (2, 0x0) => local_usages.push(decode_hid_usage(globals.page, data, val)),
            (2, 0x1) => usage_min = Some(decode_hid_usage(globals.page, data, val)),
            (2, 0x2) => usage_max = Some(decode_hid_usage(globals.page, data, val)),
            (0, 0x8) => {
                let mut resolved = std::mem::take(&mut local_usages);
                if let (Some((min_p, min_u)), Some((max_p, max_u))) = (usage_min, usage_max) {
                    if min_p == max_p && max_u >= min_u {
                        let span = (max_u - min_u).min(255);
                        for u in min_u..=min_u.saturating_add(span) {
                            resolved.push((min_p, u));
                        }
                    }
                }
                let total_bits = globals.report_size.saturating_mul(globals.report_count);
                let cur_off = bit_offsets.entry(globals.report_id).or_insert(0);
                let is_const = (val & 0x01) != 0;
                let is_var = (val & 0x02) != 0;
                if !is_const
                    && globals.report_size > 0
                    && globals.report_count > 0
                    && !resolved.is_empty()
                {
                    if is_var {
                        for k in 0..globals.report_count {
                            let (up, uid) = resolved
                                .get(k)
                                .copied()
                                .or_else(|| resolved.last().copied())
                                .unwrap();
                            if matches!(up, HID_PAGE_TELEPHONY | HID_PAGE_CONSUMER) && uid != 0 {
                                fields.push(MediaField {
                                    report_id: globals.report_id,
                                    kind: MediaFieldKind::Variable {
                                        bit_offset: *cur_off + k * globals.report_size,
                                        bit_size: globals.report_size,
                                        usage_page: up,
                                        usage: uid,
                                    },
                                });
                            }
                        }
                    } else if resolved.iter().any(|&(up, uid)| {
                        matches!(up, HID_PAGE_TELEPHONY | HID_PAGE_CONSUMER) && uid != 0
                    }) {
                        for k in 0..globals.report_count {
                            fields.push(MediaField {
                                report_id: globals.report_id,
                                kind: MediaFieldKind::Array {
                                    bit_offset: *cur_off + k * globals.report_size,
                                    bit_size: globals.report_size,
                                    logical_min: globals.logical_min,
                                    logical_max: globals.logical_max,
                                    usages: resolved.clone(),
                                },
                            });
                        }
                    }
                }
                *cur_off = cur_off.saturating_add(total_bits);
                usage_min = None;
                usage_max = None;
            }
            (0, _) => {
                local_usages.clear();
                usage_min = None;
                usage_max = None;
            }
            _ => {}
        }
    }

    (!fields.is_empty()).then_some((uses_report_id, fields))
}

fn extract_hid_bits_le(payload: &[u8], bit_offset: usize, bit_size: usize) -> Option<u32> {
    if bit_size == 0 || bit_size > 32 || bit_offset.checked_add(bit_size)? > payload.len() * 8 {
        return None;
    }
    let mut out = 0u32;
    for b in 0..bit_size {
        let abs = bit_offset + b;
        let bit = (payload[abs / 8] >> (abs % 8)) & 1;
        out |= u32::from(bit) << b;
    }
    Some(out)
}

fn decode_media_keys(spec: &MediaHidSpec, report: &[u8]) -> Option<Vec<(u16, u16)>> {
    let (rid, payload) = if spec.uses_report_id {
        let (&id, rest) = report.split_first()?;
        (Some(id), rest)
    } else {
        (None, report)
    };
    if !spec.fields.iter().any(|f| f.report_id == rid) {
        return None;
    }
    let mut active: Vec<(u16, u16)> = Vec::new();
    for field in spec.fields.iter().filter(|f| f.report_id == rid) {
        match &field.kind {
            MediaFieldKind::Variable {
                bit_offset,
                bit_size,
                usage_page,
                usage,
            } => {
                if extract_hid_bits_le(payload, *bit_offset, *bit_size).is_some_and(|v| v != 0) {
                    let key = (*usage_page, *usage);
                    if !active.contains(&key) {
                        active.push(key);
                    }
                }
            }
            MediaFieldKind::Array {
                bit_offset,
                bit_size,
                logical_min,
                logical_max,
                usages,
            } => {
                let Some(raw) = extract_hid_bits_le(payload, *bit_offset, *bit_size) else {
                    continue;
                };
                let val_i = if *logical_min < 0 && *bit_size < 32 {
                    let sign_bit = 1u32 << (*bit_size - 1);
                    if raw & sign_bit != 0 {
                        i64::from(raw) - (1i64 << *bit_size)
                    } else {
                        i64::from(raw)
                    }
                } else if *logical_min < 0 {
                    i64::from(raw as i32)
                } else {
                    i64::from(raw)
                };
                if val_i < i64::from(*logical_min) || val_i > i64::from(*logical_max) {
                    continue;
                }
                let idx = if *logical_min >= 1
                    || usages.first().is_some_and(|&(_, u)| u == 0)
                    || *logical_max == (usages.len() as i32) - 1
                {
                    Some((val_i - i64::from(*logical_min)) as usize)
                } else if val_i > 0 {
                    Some((val_i - 1) as usize)
                } else {
                    None
                };
                if let Some((up, uid)) = idx.and_then(|k| usages.get(k).copied()) {
                    if matches!(up, HID_PAGE_TELEPHONY | HID_PAGE_CONSUMER) && uid != 0 {
                        let key = (up, uid);
                        if !active.contains(&key) {
                            active.push(key);
                        }
                    }
                }
            }
        }
    }
    Some(active)
}

fn inspect_touch_descriptor(
    desc: &[u8],
    fallback_w: u32,
    fallback_h: u32,
) -> Option<(bool, u32, u32)> {
    let mut page: u16 = 0;
    let mut logical_max: u32 = 0;
    let mut uses_report_id = false;
    let mut is_digitizer = false;
    let mut usages: Vec<(u16, u16)> = Vec::new();
    let mut max_x: Option<u32> = None;
    let mut max_y: Option<u32> = None;
    let mut i = 0;
    while i < desc.len() {
        let b = desc[i];
        if b == 0xfe {
            let len = desc.get(i + 1).copied().unwrap_or(0) as usize;
            i += 3 + len;
            continue;
        }
        let sz = match b & 0x03 {
            3 => 4,
            n => n as usize,
        };
        let Some(data) = desc.get(i + 1..i + 1 + sz) else {
            break;
        };
        i += 1 + sz;
        let val = data
            .iter()
            .rev()
            .fold(0u32, |acc, &x| (acc << 8) | u32::from(x));
        let kind = (b >> 2) & 0x03;
        let tag = b >> 4;
        match (kind, tag) {
            (1, 0x0) => {
                page = val as u16;
                if page == 0x0d {
                    is_digitizer = true;
                }
            }
            (1, 0x2) => logical_max = val,
            (1, 0x8) => uses_report_id = true,
            (2, 0x0) => usages.push((page, val as u16)),
            (0, 0x8) => {
                for &(up, uid) in &usages {
                    if up == 0x01 && uid == 0x30 && logical_max > 1 {
                        max_x = Some(logical_max);
                    } else if up == 0x01 && uid == 0x31 && logical_max > 1 {
                        max_y = Some(logical_max);
                    }
                }
                usages.clear();
            }
            (0, _) => usages.clear(),
            _ => {}
        }
    }
    is_digitizer.then(|| {
        (
            uses_report_id,
            max_x.unwrap_or(fallback_w.max(1)),
            max_y.unwrap_or(fallback_h.max(1)),
        )
    })
}

fn parse_hid_specs(
    info: &Value,
    disp_w: u32,
    disp_h: u32,
) -> (Vec<TouchHidSpec>, Vec<MediaHidSpec>) {
    let Some(devs) = info
        .as_dictionary()
        .and_then(|d| d.get("hidDevices"))
        .and_then(Value::as_array)
    else {
        return (Vec::new(), Vec::new());
    };
    let mut touch_specs = Vec::new();
    let mut media_specs = Vec::new();
    for entry in devs.iter().filter_map(Value::as_dictionary) {
        let uuid = entry
            .get("uuid")
            .and_then(Value::as_string)
            .unwrap_or_default()
            .to_string();
        let name = entry.get("name").and_then(Value::as_string).unwrap_or("?");
        let desc = entry
            .get("hidDescriptor")
            .and_then(Value::as_data)
            .unwrap_or(&[]);
        carplog_deferred(format!(
            "car hid desc uuid={uuid} name={name:?} len={} hex={}",
            desc.len(),
            crate::iap2::session::hex(desc)
        ));
        let mut classified = false;
        if let Some((uses_report_id, max_x, max_y)) = inspect_touch_descriptor(desc, disp_w, disp_h)
        {
            carplog_deferred(format!(
                "car hid touch uuid={uuid} name={name:?} report_id={uses_report_id} max={max_x}x{max_y}"
            ));
            touch_specs.push(TouchHidSpec {
                uuid: uuid.clone(),
                uses_report_id,
                max_x,
                max_y,
            });
            classified = true;
        }
        if let Some((uses_report_id, fields)) = inspect_media_descriptor(desc) {
            carplog_deferred(format!(
                "car hid media uuid={uuid} name={name:?} report_id={uses_report_id} fields={}",
                fields.len()
            ));
            media_specs.push(MediaHidSpec {
                uuid: uuid.clone(),
                uses_report_id,
                fields,
            });
            classified = true;
        }
        if !classified {
            carplog_deferred(format!(
                "car hid other uuid={uuid} name={name:?} desc_len={}",
                desc.len()
            ));
        }
    }
    (touch_specs, media_specs)
}

fn parse_night_mode_flag(v: &Value) -> Option<bool> {
    let d = v.as_dictionary()?;
    let lookup = |dict: &Dictionary| {
        for key in ["isNightMode", "nightMode"] {
            if let Some(val) = dict.get(key) {
                if let Some(b) = val.as_boolean() {
                    return Some(b);
                }
                if let Some(n) = get_i64(val) {
                    return Some(n != 0);
                }
            }
        }
        None
    };
    lookup(d).or_else(|| {
        d.get("params")
            .and_then(Value::as_dictionary)
            .and_then(lookup)
    })
}

#[derive(Default)]
struct EventState {
    request_ui: AtomicBool,
    ui_granted: AtomicBool,
    screen_owned_by_car: AtomicBool,
    audio_deferred: AtomicBool,
    force_keyframe: AtomicBool,
    force_keyframe_notify: AtomicBool,
    modes_dirty: AtomicBool,
    claim_audio: AtomicBool,
    voice_state: AtomicU8,
    screen_borrowed: AtomicBool,
    audio_borrowed: AtomicBool,
    screen_teardown_pending: AtomicBool,
    unborrow_keyframe_pending: AtomicBool,
    inputs: std::sync::Mutex<std::collections::VecDeque<CarInputEvent>>,
    waker: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
}

impl EventState {
    fn notify_waker(&self) {
        if let Some(w) = self.waker.lock().unwrap().as_ref().cloned() {
            w();
        }
    }

    fn push_input(&self, ev: CarInputEvent) {
        {
            let mut q = self.inputs.lock().unwrap();
            if q.len() >= 256 {
                q.pop_front();
            }
            q.push_back(ev);
        }
        self.notify_waker();
    }
}

fn evaluate_change_modes(cmd: &Value, state: &EventState) -> (bool, Value) {
    const TAKE: i64 = 1;
    const UNTAKE: i64 = 2;
    const BORROW: i64 = 3;
    const UNBORROW: i64 = 4;

    let Some(resources) = cmd
        .as_dictionary()
        .and_then(|d| d.get("params"))
        .and_then(Value::as_dictionary)
        .and_then(|p| p.get("resources"))
        .and_then(Value::as_array)
    else {
        return (false, dict([("status", number(1))]));
    };

    let mut updates = Vec::new();
    for r in resources {
        let Some(d) = r.as_dictionary() else {
            return (false, dict([("status", number(1))]));
        };
        match d.get("transferType").and_then(get_i64) {
            Some(t @ (TAKE | UNTAKE | BORROW | UNBORROW)) => {
                if let Some(id @ (RESOURCE_MAIN_SCREEN | RESOURCE_MAIN_AUDIO)) =
                    d.get("resourceID").and_then(get_i64)
                {
                    updates.push((id, t));
                }
            }
            _ => return (false, dict([("status", number(1))])),
        }
    }

    for (id, t) in updates {
        if id == RESOURCE_MAIN_SCREEN {
            match t {
                TAKE => {
                    state.screen_owned_by_car.store(true, Ordering::Relaxed);
                    state.screen_borrowed.store(false, Ordering::Relaxed);
                    state.ui_granted.store(false, Ordering::Relaxed);
                    state.screen_teardown_pending.store(true, Ordering::SeqCst);
                }
                UNTAKE => {
                    state.screen_owned_by_car.store(false, Ordering::Relaxed);
                    state.screen_borrowed.store(false, Ordering::Relaxed);
                    state.modes_dirty.store(true, Ordering::Relaxed);
                    state.ui_granted.store(true, Ordering::Release);
                    state.force_keyframe.store(true, Ordering::Relaxed);
                }
                BORROW => {
                    state.screen_borrowed.store(true, Ordering::Relaxed);
                    state.modes_dirty.store(true, Ordering::Relaxed);
                }
                UNBORROW => {
                    let was_borrowed = state.screen_borrowed.swap(false, Ordering::Relaxed);
                    if state.screen_owned_by_car.load(Ordering::Relaxed) {
                        state.screen_owned_by_car.store(false, Ordering::Relaxed);
                        state.modes_dirty.store(true, Ordering::Relaxed);
                        state.ui_granted.store(true, Ordering::Release);
                        state.force_keyframe.store(true, Ordering::Relaxed);
                    } else if was_borrowed {
                        state.modes_dirty.store(true, Ordering::Relaxed);
                        state
                            .unborrow_keyframe_pending
                            .store(true, Ordering::Relaxed);
                    }
                }
                _ => {}
            }
        } else if id == RESOURCE_MAIN_AUDIO {
            state
                .audio_borrowed
                .store(matches!(t, TAKE | BORROW), Ordering::Relaxed);
            state.modes_dirty.store(true, Ordering::Relaxed);
        }
    }

    let reply = dict([
        ("status", number(0)),
        (
            "params",
            build_modes_params(
                state.screen_owned_by_car.load(Ordering::Relaxed),
                state.claim_audio.load(Ordering::Relaxed),
                state.voice_state.load(Ordering::Relaxed),
                state.screen_borrowed.load(Ordering::Relaxed),
                state.audio_borrowed.load(Ordering::Relaxed),
                state.audio_deferred.load(Ordering::Relaxed),
            ),
        ),
    ]);
    (true, reply)
}

fn spawn_event_responder(
    mut events: TcpStream,
    stop: Arc<AtomicBool>,
    state: Arc<EventState>,
    touch_specs: Vec<TouchHidSpec>,
    media_specs: Vec<MediaHidSpec>,
    disp_w: u32,
    disp_h: u32,
) -> std::io::Result<()> {
    events.set_read_timeout(Some(Duration::from_millis(200)))?;
    std::thread::Builder::new()
        .name("cp2aa-events".into())
        .spawn(move || {
            let mut buffer = Vec::new();
            let mut last_touch_down: Option<bool> = None;
            let mut touch_move_count: u32 = 0;
            let mut media_pressed: HashMap<String, Vec<(u16, u16)>> = HashMap::new();
            while !stop.load(Ordering::Relaxed) {
                match read_message(&mut events, &mut buffer) {
                    Ok(request) => {
                        let parsed = Value::from_reader(std::io::Cursor::new(&request.body)).ok();
                        let cmd_type = parsed
                            .as_ref()
                            .and_then(Value::as_dictionary)
                            .and_then(|d| d.get("type"))
                            .and_then(Value::as_string)
                            .map(str::to_owned);
                        let mut reply_plist: Option<Value> = None;
                        let mut notify_modes = false;

                        match cmd_type.as_deref() {
                            Some("requestUI") => {
                                state.request_ui.store(true, Ordering::Relaxed);
                                state.screen_owned_by_car.store(false, Ordering::Relaxed);
                                if state.screen_borrowed.swap(false, Ordering::Relaxed) {
                                    state
                                        .unborrow_keyframe_pending
                                        .store(true, Ordering::Relaxed);
                                } else {
                                    state.force_keyframe.store(true, Ordering::Relaxed);
                                }
                                state.modes_dirty.store(true, Ordering::Relaxed);
                                state.ui_granted.store(true, Ordering::Release);
                                notify_modes = true;
                                carplog_deferred("car event: requestUI".into());
                                tracing::info!("car event: requestUI");
                            }
                            Some("changeModes") => {
                                if let Some(ref v) = parsed {
                                    let (accepted, body) = evaluate_change_modes(v, &state);
                                    carplog_deferred(format!(
                                        "car event: changeModes accepted={accepted} screen_borrowed={} audio_borrowed={} cmd={v:?}",
                                        state.screen_borrowed.load(Ordering::Relaxed),
                                        state.audio_borrowed.load(Ordering::Relaxed),
                                    ));
                                    tracing::info!(accepted, "car event: changeModes");
                                    notify_modes = accepted;
                                    reply_plist = Some(body);
                                } else {
                                    reply_plist = Some(dict([("status", number(1))]));
                                }
                            }
                            Some("forceKeyFrame") => {
                                state.force_keyframe.store(true, Ordering::Relaxed);
                                state.force_keyframe_notify.store(true, Ordering::Relaxed);
                                state.notify_waker();
                                carplog_deferred("car event: forceKeyFrame".into());
                                tracing::info!("car event: forceKeyFrame");
                            }
                            Some("hidSendReport") => {
                                let dev_uuid = parsed
                                    .as_ref()
                                    .and_then(Value::as_dictionary)
                                    .and_then(|d| d.get("uuid"))
                                    .and_then(Value::as_string)
                                    .unwrap_or_default();
                                if let Some(report) = parsed
                                    .as_ref()
                                    .and_then(Value::as_dictionary)
                                    .and_then(|d| d.get("hidReport"))
                                    .and_then(Value::as_data)
                                {
                                    let touch_match = touch_specs
                                        .iter()
                                        .find(|s| !s.uuid.is_empty() && s.uuid == dev_uuid)
                                        .or_else(|| {
                                            (dev_uuid.is_empty() && touch_specs.len() == 1)
                                                .then(|| &touch_specs[0])
                                        });
                                    let media_match = media_specs
                                        .iter()
                                        .find(|s| !s.uuid.is_empty() && s.uuid == dev_uuid)
                                        .or_else(|| {
                                            (dev_uuid.is_empty()
                                                && touch_specs.is_empty()
                                                && media_specs.len() == 1)
                                                .then(|| &media_specs[0])
                                        });
                                    let is_non_touch = !touch_specs.is_empty()
                                        && !dev_uuid.is_empty()
                                        && touch_specs.iter().all(|s| s.uuid != dev_uuid);
                                    let mut media_handled = false;
                                    if let Some(mspec) = media_match {
                                        if let Some(next_keys) = decode_media_keys(mspec, report) {
                                            let prev_keys =
                                                media_pressed.entry(mspec.uuid.clone()).or_default();
                                            for &(usage_page, usage) in prev_keys.iter() {
                                                if !next_keys.contains(&(usage_page, usage)) {
                                                    tracing::info!(
                                                        uuid = %mspec.uuid,
                                                        usage_page,
                                                        usage,
                                                        down = false,
                                                        "car HID media key"
                                                    );
                                                    carplog_deferred(format!(
                                                        "car hid key uuid={} page=0x{usage_page:02x} usage=0x{usage:04x} down=false",
                                                        mspec.uuid
                                                    ));
                                                    state.push_input(CarInputEvent::MediaKey {
                                                        usage_page,
                                                        usage,
                                                        down: false,
                                                    });
                                                }
                                            }
                                            for &(usage_page, usage) in &next_keys {
                                                if !prev_keys.contains(&(usage_page, usage)) {
                                                    tracing::info!(
                                                        uuid = %mspec.uuid,
                                                        usage_page,
                                                        usage,
                                                        down = true,
                                                        "car HID media key"
                                                    );
                                                    carplog_deferred(format!(
                                                        "car hid key uuid={} page=0x{usage_page:02x} usage=0x{usage:04x} down=true",
                                                        mspec.uuid
                                                    ));
                                                    state.push_input(CarInputEvent::MediaKey {
                                                        usage_page,
                                                        usage,
                                                        down: true,
                                                    });
                                                }
                                            }
                                            *prev_keys = next_keys;
                                            media_handled = true;
                                        }
                                    }
                                    if !media_handled {
                                        let body = if touch_match
                                            .is_some_and(|s| s.uses_report_id)
                                            && report.len() >= 6
                                        {
                                            &report[1..]
                                        } else {
                                            report
                                        };
                                        if !is_non_touch && body.len() >= 5 {
                                            let down = body[0] & 1 != 0;
                                            let x = u32::from(u16::from_le_bytes([body[1], body[2]]));
                                            let y = u32::from(u16::from_le_bytes([body[3], body[4]]));
                                            let (max_x, max_y) = touch_match
                                                .map(|s| (s.max_x, s.max_y))
                                                .unwrap_or((disp_w.max(1), disp_h.max(1)));
                                            if last_touch_down != Some(down) {
                                                last_touch_down = Some(down);
                                                if down {
                                                    touch_move_count = 0;
                                                    tracing::info!(
                                                        down,
                                                        x,
                                                        y,
                                                        max_x,
                                                        max_y,
                                                        "car touch HID edge"
                                                    );
                                                    carplog_deferred(format!(
                                                        "car touch down={down} x={x}/{max_x} y={y}/{max_y}"
                                                    ));
                                                } else {
                                                    let moves = touch_move_count;
                                                    touch_move_count = 0;
                                                    tracing::info!(
                                                        down,
                                                        x,
                                                        y,
                                                        max_x,
                                                        max_y,
                                                        moves,
                                                        "car touch HID edge"
                                                    );
                                                    carplog_deferred(format!(
                                                        "car touch down={down} x={x}/{max_x} y={y}/{max_y} moves={moves}"
                                                    ));
                                                }
                                            } else {
                                                if down {
                                                    touch_move_count =
                                                        touch_move_count.saturating_add(1);
                                                }
                                                tracing::debug!(
                                                    down,
                                                    x,
                                                    y,
                                                    max_x,
                                                    max_y,
                                                    "car touch HID"
                                                );
                                            }
                                            state.push_input(CarInputEvent::Touch {
                                                down,
                                                x,
                                                y,
                                                max_x,
                                                max_y,
                                            });
                                        } else {
                                            carplog_deferred(format!(
                                                "car HID report uuid={dev_uuid} {}B: {}",
                                                report.len(),
                                                crate::iap2::session::hex(report)
                                            ));
                                        }
                                    }
                                }
                            }
                            Some("setNightMode") => {
                                let night = parsed
                                    .as_ref()
                                    .and_then(parse_night_mode_flag)
                                    .unwrap_or(false);
                                carplog_deferred(format!("car event: setNightMode night={night}"));
                                tracing::info!(night, "car event: setNightMode");
                                state.push_input(CarInputEvent::NightMode(night));
                            }
                            Some(other) => {
                                carplog_deferred(format!("car event: {other}"));
                                tracing::info!(cmd = other, "car event");
                            }
                            None => {
                                if let Some(v) = parsed {
                                    tracing::info!("car event: {v:?}");
                                }
                            }
                        }

                        let mut resp = rtsp::Response::ok(request.cseq());
                        if let Some(plist_val) = reply_plist {
                            if let Ok(bytes) = encode(&plist_val) {
                                resp = resp.body("application/x-apple-binary-plist", bytes);
                            }
                        }
                        if events.write_all(&resp.encode()).is_err() {
                            break;
                        }
                        if notify_modes {
                            state.notify_waker();
                        }
                    }
                    Err(e)
                        if e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            )
                        }) => {}
                    Err(e) => {
                        tracing::warn!("car event channel ended: {e}");
                        carplog_deferred(format!("WARN car event channel ended: {e}"));
                        break;
                    }
                }
            }
            stop.store(true, Ordering::Relaxed);
        })?;
    Ok(())
}

struct Workers(Arc<AtomicBool>);
impl Drop for Workers {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn open_main_audio_stream(
    control: &mut Control,
    peer: SocketAddr,
    udp_bind: SocketAddr,
    mic_mode: Option<CarMicSpec>,
    media_fmt: (u64, u32),
    audio_ring: &AudioRing,
    events_state: &Arc<EventState>,
    session_stop: &Arc<AtomicBool>,
) -> Option<Arc<AtomicBool>> {
    let (Ok(rtp_sock), Ok(rtcp_sock)) = (UdpSocket::bind(udp_bind), UdpSocket::bind(udp_bind))
    else {
        carplog_deferred("WARN audio UDP socket bind failed".into());
        return None;
    };
    let our_rtcp_port = rtcp_sock.local_addr().map(|a| a.port()).unwrap_or(0);

    let (req_plist, mic_rx_sock, out_rate, out_ch, label) = if let Some(spec) = mic_mode {
        let our_mic_port = rtp_sock.local_addr().map(|a| a.port()).unwrap_or(0);
        if our_mic_port == 0 {
            return None;
        }
        let Ok(mic_sock) = rtp_sock.try_clone() else {
            carplog_deferred("WARN car mic UDP socket clone failed".into());
            return None;
        };
        let plist = build_audio_setup_plist(
            spec.audio_type,
            spec.fmt_bit,
            true,
            Some(our_mic_port),
            our_rtcp_port,
        );
        (
            plist,
            Some((mic_sock, spec.rate, spec.channels)),
            spec.rate,
            spec.channels,
            format!(
                "{} input=true micPort={our_mic_port} fmt=0x{:x}@{}Hz/{}ch",
                spec.audio_type, spec.fmt_bit, spec.rate, spec.channels
            ),
        )
    } else {
        let plist = build_audio_setup_plist("media", media_fmt.0, false, None, our_rtcp_port);
        (
            plist,
            None,
            media_fmt.1,
            2,
            format!(
                "media input=false fmt=0x{:x}@{}Hz/2ch",
                media_fmt.0, media_fmt.1
            ),
        )
    };

    let reply = match control.request_with_timeout(
        "SETUP",
        "/",
        Some(req_plist),
        Duration::from_millis(1200),
    ) {
        Ok(r) => r,
        Err(e) => {
            carplog_deferred(format!("WARN audio SETUP ({label}) rejected: {e:#}"));
            return None;
        }
    };

    let audio_entry = reply
        .as_dictionary()
        .and_then(|d| d.get("streams"))
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter().find(|v| {
                v.as_dictionary()
                    .and_then(|d| d.get("type"))
                    .and_then(get_number)
                    == Some(AUDIO_STREAM_TYPE_MAIN)
            })
        });
    let Some(Ok(audio_data_port)) = audio_entry.map(|e| port(e, "dataPort")) else {
        carplog_deferred(format!("WARN audio SETUP ({label}) reply lacked dataPort"));
        return None;
    };
    let car_rtcp = audio_entry.and_then(|e| port(e, "controlPort").ok());
    if let Some(cp) = car_rtcp {
        let _ = rtcp_sock.connect(with_port(peer, cp));
    }

    let stream_stop = Arc::new(AtomicBool::new(false));
    let data_dst = with_port(peer, audio_data_port);
    if let Err(e) = spawn_audio_rtp_workers(
        rtp_sock,
        rtcp_sock,
        mic_rx_sock,
        data_dst,
        out_rate,
        out_ch,
        audio_ring.clone(),
        events_state.clone(),
        session_stop.clone(),
        stream_stop.clone(),
    ) {
        carplog_deferred(format!("WARN audio worker spawn failed: {e}"));
        return None;
    }
    if mic_mode.is_some() {
        carplog_deferred(format!(
            "audio SETUP ({label}) car reply entry={audio_entry:?}"
        ));
    }
    carplog_deferred(format!(
        "audio stream connected ({label}) -> car dataPort={audio_data_port} controlPort={car_rtcp:?}"
    ));
    // Refresh the car's H.264 decoder with a fresh IDR whenever MainAudio switches between
    // media and telephony/speechRecognition so Desay SV never freezes on a stale frame.
    events_state.force_keyframe.store(true, Ordering::Relaxed);
    events_state
        .force_keyframe_notify
        .store(true, Ordering::Relaxed);
    events_state.notify_waker();
    Some(stream_stop)
}

fn open_screen_channel(
    control: &mut Control,
    peer: SocketAddr,
    display_id: Value,
    session_stop: &Arc<AtomicBool>,
) -> Result<(TcpStream, Cipher)> {
    let connection_id =
        u64::from_le_bytes(sys::random32()[..8].try_into().unwrap()) & 0x7fff_ffff_ffff_ffff;
    let connection_id = connection_id.max(1);
    let screen_setup = control.request(
        "SETUP",
        "/",
        Some(dict([(
            "streams",
            Value::Array(vec![dict([
                ("type", number(110)),
                ("streamConnectionID", number(connection_id)),
                ("latencyMs", number(25)),
                ("uuid", display_id),
            ])]),
        )])),
    )?;
    let stream = screen_setup
        .as_dictionary()
        .and_then(|d| d.get("streams"))
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter().find(|v| {
                v.as_dictionary()
                    .and_then(|d| d.get("type"))
                    .and_then(get_number)
                    == Some(110)
            })
        })
        .context("screen stream missing from SETUP reply")?;
    let data_port = port(stream, "dataPort")?;
    let screen = tcp(with_port(peer, data_port))?;
    if let Ok(mut screen_rd) = screen.try_clone() {
        let _ = screen_rd.set_read_timeout(Some(Duration::from_millis(250)));
        let stop_rd = session_stop.clone();
        let _ = std::thread::Builder::new()
            .name("cp2aa-screen-rx".into())
            .spawn(move || {
                let mut b = [0u8; 512];
                while !stop_rd.load(Ordering::Relaxed) {
                    match screen_rd.read(&mut b) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(ref e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            });
    }
    carplog_deferred(format!(
        "screen stream connected dataPort={data_port} streamConnectionID={connection_id}"
    ));
    let (key, iv) = stream_key(connection_id);
    let cipher = Cipher::new(&key.into(), &iv.into());
    Ok((screen, cipher))
}

pub struct Client {
    control: Control,
    screen: Option<TcpStream>,
    display_id: Value,
    needs_idr_prime: bool,
    cipher: Cipher,
    workers: Workers,
    audio_stream_stop: Option<Arc<AtomicBool>>,
    audio_ring: AudioRing,
    peer: SocketAddr,
    udp_bind: SocketAddr,
    media_audio_fmt: (u64, u32),
    speech_mic_spec: Option<CarMicSpec>,
    telephony_mic_spec: Option<CarMicSpec>,
    claim_audio: bool,
    mic_enabled: bool,
    active_mic_spec: Option<CarMicSpec>,
    touch_uuids: Vec<String>,
    events: Arc<EventState>,
    _discovery: Option<mdns::CarPlayDiscovery>,
    _dhcp: Option<DhcpHandle>,
    codec_sent: bool,
    pending_video_config: bool,
    last_sps_pps: Option<(Bytes, Bytes)>,
    last_in_pts: Option<u64>,
    out_pts_90k: u64,
    frames_sent: u64,
    feedback_count: u64,
    width: u32,
    height: u32,
    stats_keepalive: bool,
    last_feedback: Instant,
}

impl Client {
    pub fn discover_and_connect(iface: &str) -> Result<Self> {
        let cfg = CarPlayRuntimeConfig::load_default();
        Self::discover_and_connect_with(iface, &cfg, None, None)
    }

    pub fn discover_and_connect_with(
        iface: &str,
        cfg: &CarPlayRuntimeConfig,
        dhcp: Option<DhcpHandle>,
        audio_ring: Option<AudioRing>,
    ) -> Result<Self> {
        Self::discover_and_connect_full(iface, cfg, None, dhcp, audio_ring)
    }

    pub fn discover_and_connect_full(
        iface: &str,
        cfg: &CarPlayRuntimeConfig,
        pre_discovery: Option<mdns::CarPlayDiscovery>,
        dhcp: Option<DhcpHandle>,
        audio_ring: Option<AudioRing>,
    ) -> Result<Self> {
        let iface_c = std::ffi::CString::new(iface)?;
        // SAFETY: iface_c is a valid NUL-terminated interface name.
        let scope = unsafe { libc::if_nametoindex(iface_c.as_ptr()) };
        if scope == 0 {
            bail!("NCM interface {iface} missing");
        }
        crate::netif::strip_default_routes(iface);
        let device_id = mdns::device_id_for_iface(iface);
        let discovery = pre_discovery.unwrap_or_else(|| mdns::CarPlayDiscovery::start(iface));

        let iface_bg = iface.to_string();
        std::thread::spawn(move || probe_ipv6_multicast(&iface_bg));

        if cfg.wait_invite_ms > 0 {
            let invite_wait = Instant::now();
            while invite_wait.elapsed() < Duration::from_millis(cfg.wait_invite_ms) {
                if discovery.snapshot().invites > 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        // Give the car's `udhcpc` up to 180 ms to complete DHCPOFFER->DHCPACK (`172.20.10.2`)
        // before falling back to IPv6 link-local so IPv4 `172.20.10.2:5000` is preferred cleanly.
        if cfg.dhcp && dhcp.is_some() {
            let dhcp_grace = Instant::now();
            while dhcp_grace.elapsed() < Duration::from_millis(180) {
                let ds = dhcp.as_ref().map(|d| d.snapshot()).unwrap_or_default();
                if ds.peer_acked || ds.mode == "dhcp-client" {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut last_strip = Instant::now();
        let mut last_probe = Instant::now();
        let mut last_err = String::from("no car AirPlay peer discovered yet");
        while Instant::now() < deadline {
            if last_strip.elapsed() >= Duration::from_secs(2) {
                crate::netif::strip_default_routes(iface);
                last_strip = Instant::now();
            }
            let snap = discovery.snapshot();
            if !cfg.dial_direct && snap.invites == 0 {
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            let dhcp_snap = dhcp.as_ref().map(|d| d.snapshot()).unwrap_or_default();
            let leased_acked_v4 = dhcp_snap
                .peer_acked
                .then_some(dhcp_snap.leased_peer_ip)
                .flatten();
            let candidates = collect_candidates(
                iface,
                scope,
                &snap,
                leased_acked_v4,
                &dhcp_snap.observed_peers,
            );
            if !candidates.is_empty() {
                carplog_deferred(format!(
                    "dialing {} AirPlay candidate(s) sequentially on {iface} (invites={}, dhcp_mode={}, peer_acked={}, v4_mdns={}): {candidates:?}",
                    candidates.len(),
                    snap.invites,
                    dhcp_snap.mode,
                    dhcp_snap.peer_acked,
                    snap.ipv4_announced
                ));
                match connect_first_candidate(&candidates, Duration::from_millis(250)) {
                    Ok((stream, peer)) => {
                        let local_v4 = dhcp_snap
                            .assigned_ip
                            .or_else(|| mdns::iface_ipv4(iface))
                            .filter(|ip| !ip.is_loopback());
                        carplog_deferred(format!(
                            "connected AirPlay RTSP control -> {peer} (invites={}, local_v4={local_v4:?})",
                            snap.invites
                        ));
                        tracing::info!(
                            %peer,
                            invites = snap.invites,
                            "connected to car AirPlay receiver"
                        );
                        return Self::handshake(
                            stream,
                            peer,
                            local_v4,
                            &device_id,
                            cfg,
                            Some(discovery),
                            dhcp,
                            audio_ring,
                        );
                    }
                    Err(e) => last_err = e.to_string(),
                }
            }
            if last_probe.elapsed() >= Duration::from_millis(600) {
                let iface_bg = iface.to_string();
                std::thread::spawn(move || probe_ipv6_multicast(&iface_bg));
                last_probe = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        bail!("could not connect to car AirPlay receiver on {iface}: {last_err}")
    }

    pub fn connect(peer: SocketAddrV6) -> Result<Self> {
        let cfg = CarPlayRuntimeConfig {
            auth_setup: false,
            audio: false,
            mic: false,
            ..Default::default()
        };
        Self::connect_with_config(SocketAddr::V6(peer), &cfg, None)
    }

    pub fn connect_with_config(
        addr: SocketAddr,
        cfg: &CarPlayRuntimeConfig,
        audio_ring: Option<AudioRing>,
    ) -> Result<Self> {
        let stream = tcp(addr)?;
        Self::handshake(
            stream,
            addr,
            None,
            mdns::DEVICE_ID,
            cfg,
            None,
            None,
            audio_ring,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handshake(
        control_stream: TcpStream,
        peer: SocketAddr,
        local_v4: Option<Ipv4Addr>,
        device_id: &str,
        cfg: &CarPlayRuntimeConfig,
        discovery: Option<mdns::CarPlayDiscovery>,
        dhcp: Option<DhcpHandle>,
        audio_ring: Option<AudioRing>,
    ) -> Result<Self> {
        let workers = Workers(Arc::new(AtomicBool::new(false)));
        let udp_bind: SocketAddr = if peer.is_ipv6() {
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0))
        } else if let Some(v4) = local_v4.filter(|_| !peer.ip().is_loopback()) {
            SocketAddr::V4(SocketAddrV4::new(v4, 0))
        } else {
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        };
        let timing = UdpSocket::bind(udp_bind)?;
        timing.set_read_timeout(Some(Duration::from_millis(200)))?;
        let timing_port = timing.local_addr()?.port();
        let stop = workers.0.clone();
        std::thread::Builder::new()
            .name("cp2aa-timing".into())
            .spawn(move || {
                let mut b = [0u8; 256];
                let mut synced = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    if let Ok((n, from)) = timing.recv_from(&mut b) {
                        if let Some(reply) = timing_reply(&b[..n], ntp_now()) {
                            if timing.send_to(&reply, from).is_ok() {
                                synced += 1;
                                if synced == 1 {
                                    carplog_deferred(format!(
                                        "TIMING first RTCP 0xD2->0xD3 sync replied to {from}"
                                    ));
                                }
                            }
                        }
                    }
                }
            })?;

        let mut control = Control {
            socket: control_stream,
            buffer: Vec::new(),
            sequence: 0,
            late_replies: HashMap::new(),
        };
        if cfg.auth_setup {
            match build_mfi_sap_hello().and_then(|hello| {
                control.request_raw(
                    "POST",
                    "/auth-setup",
                    "application/octet-stream",
                    &hello,
                    Duration::from_millis(800),
                )
            }) {
                Ok((status, body)) => {
                    carplog_deferred(format!(
                        "mfi-sap /auth-setup completed: status={status} reply_len={}",
                        body.len()
                    ));
                }
                Err(e) => {
                    carplog_deferred(format!(
                        "WARN mfi-sap /auth-setup non-fatal error (continuing): {e:#}"
                    ));
                }
            }
        }
        let uuid_bytes = sys::random32();
        let hex = crate::iap2::session::hex(&uuid_bytes[..16]).to_ascii_uppercase();
        let uuid = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        let setup = control.request(
            "SETUP",
            "/setup",
            Some(dict([
                ("deviceID", text(device_id)),
                ("macAddress", text(device_id)),
                ("model", text("iPhone8.1")),
                ("name", text("iPhone")),
                ("osName", text("iPhone OS")),
                ("osVersion", text("15.0.2")),
                ("osBuildVersion", text("19A404")),
                ("sourceVersion", text(mdns::SRCVERS)),
                ("sessionUUID", text(&uuid)),
                ("sessionCorrelationUUID", text(&uuid)),
                ("timingPort", number(u64::from(timing_port))),
                ("et", number(1)),
                ("statsCollectionEnabled", Value::Boolean(false)),
                ("updateSessionRequest", Value::Boolean(false)),
                ("keepAliveLowPower", Value::Boolean(true)),
                ("isScreenMirroringSession", Value::Boolean(false)),
                ("features", Value::Array(vec![])),
            ])),
        )?;
        let event_port = port(&setup, "eventPort")?;
        let keep_alive_port = port(&setup, "keepAlivePort").ok();
        carplog_deferred(format!(
            "setup ok: deviceID={device_id} eventPort={event_port} keepAlivePort={keep_alive_port:?} timingPort={timing_port}"
        ));

        if let Some(keep_port) = keep_alive_port {
            let keep = UdpSocket::bind(udp_bind)?;
            keep.connect(with_port(peer, keep_port))?;
            let stop = workers.0.clone();
            std::thread::Builder::new()
                .name("cp2aa-keepalive".into())
                .spawn(move || {
                    let mut last = Instant::now() - Duration::from_secs(1);
                    while !stop.load(Ordering::Relaxed) {
                        if last.elapsed() >= Duration::from_secs(1) {
                            let _ = keep.send(&[0; 4]);
                            last = Instant::now();
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                })?;
        }

        let info = control.request("GET", "/info", Some(Value::Dictionary(Dictionary::new())))?;
        let (width, height, display_id) = parse_info_display(&info, &uuid);
        let stats_keepalive = info
            .as_dictionary()
            .and_then(|d| d.get("keepAliveSendStatsAsBody"))
            .and_then(Value::as_boolean)
            .unwrap_or(false);
        let status_flags = info
            .as_dictionary()
            .and_then(|d| d.get("statusFlags"))
            .and_then(get_number);
        let screen_take = screen_take_constraint(&info);
        let initial_sync = needs_initial_screen_sync(&info);
        let media_audio_fmt = select_media_audio_format(&info);
        let speech_mic_spec = select_input_audio_spec(&info);
        let telephony_mic_spec = select_telephony_audio_spec(&info);
        tracing::info!(
            width,
            height,
            stats_keepalive,
            ?status_flags,
            ?screen_take,
            initial_sync,
            ?media_audio_fmt,
            ?speech_mic_spec,
            ?telephony_mic_spec,
            "car display, media audio & mic negotiated"
        );
        carplog_deferred(format!(
            "car /info display={width}x{height} uuid={display_id:?} statusFlags={status_flags:?} statsKeepAlive={stats_keepalive} screenTake={screen_take:?} initialSync={initial_sync} mediaAudio=0x{:x}@{} carMicSpeech={speech_mic_spec:?} carMicTel={telephony_mic_spec:?}",
            media_audio_fmt.0, media_audio_fmt.1
        ));
        carplog_deferred(format!("car /info summary: {}", summarize_info(&info)));
        if let Some(d) = info.as_dictionary() {
            if let Some(displays) = d.get("displays") {
                carplog_deferred(format!(
                    "car /info displays: {}",
                    summarize_displays(displays)
                ));
            }
            if let Some(modes) = d.get("modes") {
                carplog_deferred(format!("car /info modes: {modes:?}"));
            }
            if let Some(af) = d.get("audioFormats") {
                carplog_deferred(format!("car /info audioFormats: {af:?}"));
            }
            if let Some(al) = d.get("audioLatencies") {
                carplog_deferred(format!("car /info audioLatencies: {al:?}"));
            }
        }

        let claim_audio = cfg.audio;
        let (touch_specs, media_specs) = parse_hid_specs(&info, width, height);
        let touch_uuids: Vec<String> = touch_specs.iter().map(|t| t.uuid.clone()).collect();
        let events_sock = tcp(with_port(peer, event_port))?;
        let events_state = Arc::new(EventState::default());
        events_state
            .claim_audio
            .store(claim_audio, Ordering::Relaxed);
        spawn_event_responder(
            events_sock,
            workers.0.clone(),
            events_state.clone(),
            touch_specs,
            media_specs,
            width,
            height,
        )?;
        if let Some(night) = parse_night_mode_flag(&info) {
            carplog_deferred(format!("car /info initial nightMode={night}"));
            events_state.push_input(CarInputEvent::NightMode(night));
        }

        if !peer.ip().is_loopback() {
            let wait = Instant::now();
            while wait.elapsed() < Duration::from_millis(60) {
                if events_state.request_ui.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        control.request("RECORD", "/", None)?;

        let defer_now = cfg.defer_screen_until_ui
            && screen_take.is_some_and(|c| c >= 1000)
            && !events_state.ui_granted.load(Ordering::Relaxed);

        let ring = audio_ring.unwrap_or_default();
        let (screen, cipher, audio_stream_stop, needs_idr_prime) = if defer_now {
            events_state
                .screen_owned_by_car
                .store(true, Ordering::Relaxed);
            events_state.audio_deferred.store(true, Ordering::Relaxed);
            events_state.modes_dirty.store(false, Ordering::Relaxed);
            control.request(
                "POST",
                "/command",
                Some(build_modes_changed(
                    true,
                    claim_audio,
                    VOICE_NONE,
                    false,
                    false,
                    true,
                )),
            )?;
            carplog_deferred(
                "deferred MainScreen take (takeConstraint>=1000); holding MainScreen=2/2 + 1Hz /feedback until requestUI/Untake"
                    .to_string(),
            );
            let (dummy_key, dummy_iv) = stream_key(0);
            (
                None,
                Cipher::new(&dummy_key.into(), &dummy_iv.into()),
                None,
                false,
            )
        } else {
            events_state
                .screen_owned_by_car
                .store(false, Ordering::Relaxed);
            events_state.audio_deferred.store(false, Ordering::Relaxed);
            if initial_sync || cfg.force_screen_sync {
                let _ = control.request(
                    "POST",
                    "/command",
                    Some(build_modes_changed(
                        true,
                        claim_audio,
                        VOICE_NONE,
                        false,
                        false,
                        false,
                    )),
                );
            }
            events_state.modes_dirty.store(false, Ordering::Relaxed);
            control.request(
                "POST",
                "/command",
                Some(build_modes_changed(
                    false,
                    claim_audio,
                    VOICE_NONE,
                    false,
                    false,
                    false,
                )),
            )?;
            let (scr, ciph) =
                open_screen_channel(&mut control, peer, display_id.clone(), &workers.0)?;
            let aud = if claim_audio {
                open_main_audio_stream(
                    &mut control,
                    peer,
                    udp_bind,
                    None,
                    media_audio_fmt,
                    &ring,
                    &events_state,
                    &workers.0,
                )
            } else {
                None
            };
            (Some(scr), ciph, aud, true)
        };

        let mut feedback_count = 0u64;
        let last_feedback = if !peer.ip().is_loopback() {
            if let Ok(fb_reply) = control.request("POST", "/feedback", None) {
                feedback_count = 1;
                carplog_deferred(format!(
                    "FEEDBACK #1 ok (statsKeepAlive={stats_keepalive} reply={fb_reply:?})"
                ));
                Instant::now()
            } else {
                Instant::now() - Duration::from_secs(1)
            }
        } else {
            Instant::now() - Duration::from_secs(1)
        };

        let mut client = Self {
            control,
            screen,
            display_id,
            needs_idr_prime,
            cipher,
            workers,
            audio_stream_stop,
            audio_ring: ring,
            peer,
            udp_bind,
            media_audio_fmt,
            speech_mic_spec,
            telephony_mic_spec,
            claim_audio,
            mic_enabled: cfg.mic,
            active_mic_spec: None,
            touch_uuids,
            events: events_state,
            _discovery: discovery,
            _dhcp: dhcp,
            codec_sent: false,
            pending_video_config: false,
            last_sps_pps: None,
            last_in_pts: None,
            out_pts_90k: 0,
            frames_sent: 0,
            feedback_count,
            width,
            height,
            stats_keepalive,
            last_feedback,
        };
        if !peer.ip().is_loopback() && client.screen.is_some() {
            client.wake_touch_hid();
        }
        Ok(client)
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn is_screen_open(&self) -> bool {
        self.screen.is_some()
    }

    pub fn is_screen_active(&self) -> bool {
        self.screen.is_some()
            && !self.events.screen_borrowed.load(Ordering::Relaxed)
            && !self.events.screen_owned_by_car.load(Ordering::Relaxed)
            && !self.events.screen_teardown_pending.load(Ordering::Relaxed)
    }

    pub fn take_needs_idr_prime(&mut self) -> bool {
        std::mem::replace(&mut self.needs_idr_prime, false)
    }

    /// Consume a pending car `forceKeyFrame` notification without flushing queued P-frames so
    /// an idle producer (e.g. Standby HUD) can immediately encode a fresh IDR.
    pub fn take_force_keyframe_request(&mut self) -> bool {
        self.events
            .force_keyframe_notify
            .swap(false, Ordering::Relaxed)
    }

    /// Register a callback invoked whenever reverse-RTSP events or HID inputs arrive.
    pub fn set_event_waker(&self, waker: std::sync::Arc<dyn Fn() + Send + Sync>) {
        *self.events.waker.lock().unwrap() = Some(waker);
    }

    pub fn drain_inputs(&self) -> Vec<CarInputEvent> {
        let mut q = self.events.inputs.lock().unwrap();
        q.drain(..).collect()
    }

    /// Seamlessly swap `MainAudio` (`type=100`) between output-only `media` (`48 kHz` stereo) and
    /// bidirectional `speechRecognition` / `telephony` (`input=true` car microphone RTP -> AA).
    fn try_open_mic_stream(&mut self, spec: CarMicSpec) -> bool {
        // Keep appStateID=2 (phoneCall) = 0 in modesChanged for telephony calls:
        // Desay SV AS22 (AirPlay/210.81) locks out CarPlay HID touchscreen while phoneCall=1
        // and sends MainScreen Take(1) ~10s after phoneCall returns to 0, kicking CarPlay back
        // to the car's Home menu. SETUP / with audioType="telephony" (input=true) opens the
        // full-duplex 16 kHz mic+speaker RTP stream cleanly without triggering that lockout.
        let modes_voice_state = if spec.voice_state == VOICE_PHONE_CALL {
            VOICE_NONE
        } else {
            spec.voice_state
        };
        self.events
            .voice_state
            .store(modes_voice_state, Ordering::Relaxed);
        let _ = self.control.request_with_timeout(
            "POST",
            "/command",
            Some(build_modes_changed(
                self.events.screen_owned_by_car.load(Ordering::Relaxed),
                self.claim_audio,
                modes_voice_state,
                self.events.screen_borrowed.load(Ordering::Relaxed),
                self.events.audio_borrowed.load(Ordering::Relaxed),
                self.events.audio_deferred.load(Ordering::Relaxed),
            )),
            Duration::from_millis(1000),
        );
        if let Some(stop_tok) = open_main_audio_stream(
            &mut self.control,
            self.peer,
            self.udp_bind,
            Some(spec),
            self.media_audio_fmt,
            &self.audio_ring,
            &self.events,
            &self.workers.0,
        ) {
            self.audio_stream_stop = Some(stop_tok);
            self.active_mic_spec = Some(spec);
            return true;
        }
        false
    }

    /// Re-assert standard CarPlay HID touchscreen input mode (`hidSetInputMode`, `inputMode=0`)
    /// so Desay SV AS22 keeps routing touch events both on initial launch and across
    /// `MainAudio` `media <-> telephony` stream transitions during calls.
    fn wake_touch_hid(&mut self) {
        if self.touch_uuids.is_empty() {
            return;
        }
        let uuids = self.touch_uuids.clone();
        for uuid in uuids {
            let cmd = dict([
                ("type", text("hidSetInputMode")),
                (
                    "params",
                    dict([("uuid", text(&uuid)), ("inputMode", number(0))]),
                ),
            ]);
            let _ = self.control.request_with_timeout(
                "POST",
                "/command",
                Some(cmd),
                Duration::from_millis(400),
            );
        }
    }

    fn switch_audio_mode(&mut self, want: Option<CarMicSpec>) {
        if let Some(old_stop) = self.audio_stream_stop.take() {
            old_stop.store(true, Ordering::Relaxed);
            let _ = self.control.request_with_timeout(
                "TEARDOWN",
                "/",
                Some(build_audio_teardown_plist()),
                Duration::from_millis(800),
            );
        }

        if let Some(spec) = want {
            if self.try_open_mic_stream(spec) {
                self.wake_touch_hid();
                return;
            }
            if spec.audio_type == "telephony" {
                carplog_deferred(
                    "WARN car refused telephony mic stream; falling back to speechRecognition/media"
                        .to_string(),
                );
                self.telephony_mic_spec = None;
                if let Some(speech) = self.speech_mic_spec {
                    if !same_mic_spec(Some(speech), Some(spec)) && self.try_open_mic_stream(speech)
                    {
                        self.wake_touch_hid();
                        return;
                    }
                }
            } else {
                // Car rejected `input=true` -> disable CarPlay mic swap for the rest of this
                // session and immediately restore `media` audio so sound never drops!
                carplog_deferred(
                    "WARN car refused mic stream; falling back to media audio".to_string(),
                );
                self.mic_enabled = false;
            }
        }

        self.events.voice_state.store(VOICE_NONE, Ordering::Relaxed);
        self.active_mic_spec = None;
        let _ = self.control.request_with_timeout(
            "POST",
            "/command",
            Some(build_modes_changed(
                self.events.screen_owned_by_car.load(Ordering::Relaxed),
                self.claim_audio,
                VOICE_NONE,
                self.events.screen_borrowed.load(Ordering::Relaxed),
                self.events.audio_borrowed.load(Ordering::Relaxed),
                self.events.audio_deferred.load(Ordering::Relaxed),
            )),
            Duration::from_millis(1000),
        );
        self.audio_stream_stop = open_main_audio_stream(
            &mut self.control,
            self.peer,
            self.udp_bind,
            None,
            self.media_audio_fmt,
            &self.audio_ring,
            &self.events,
            &self.workers.0,
        );
        self.wake_touch_hid();
    }

    /// Write bytes to the `dataPort` TCP screen stream, clearing the local video channel on
    /// `BrokenPipe`/`ConnectionReset`/`ConnectionAborted` without aborting the RTSP session.
    fn write_screen(&mut self, data: &[u8], context: &str) -> Result<bool> {
        let Some(ref mut scr) = self.screen else {
            return Ok(false);
        };
        let started = Instant::now();
        let result = scr.write_all(data);
        if started.elapsed() >= Duration::from_millis(100) {
            carplog_deferred(format!(
                "VIDEO transport write slow context={context} bytes={} elapsed_ms={} ok={}",
                data.len(),
                started.elapsed().as_millis(),
                result.is_ok()
            ));
        }
        match result {
            Ok(()) => Ok(true),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                carplog_deferred(format!(
                    "WARN dataPort {context} disconnected ({}); clearing local screen stream",
                    err.kind()
                ));
                self.screen = None;
                self.codec_sent = false;
                self.pending_video_config = false;
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }

    pub fn send_frame(&mut self, avcc: &Bytes, pts: u64, idr: bool) -> Result<()> {
        if !self.is_screen_active() {
            return Ok(());
        }
        let _ = self.events.force_keyframe.swap(false, Ordering::Relaxed);
        let idr_au = if idr || !self.codec_sent {
            Some(parse_avcc(avcc)?)
        } else {
            None
        };
        let mut sps_pps_changed = false;
        if let Some(ref au) = idr_au {
            if let (Some(sps), Some(pps)) = (au.sps(), au.pps()) {
                let pair = (sps.clone(), pps.clone());
                if self.last_sps_pps.as_ref() != Some(&pair) {
                    sps_pps_changed = true;
                }
            }
        }
        let first_ever = self.frames_sent == 0;
        let need_config = !self.codec_sent || self.pending_video_config || sps_pps_changed;
        if need_config {
            if !idr {
                if !self.codec_sent {
                    return Ok(());
                }
            } else {
                let parsed_au = idr_au.as_ref().expect("parsed above");
                let cached_au;
                let config_au = if parsed_au.sps().is_some() && parsed_au.pps().is_some() {
                    parsed_au
                } else if self.codec_sent {
                    if let Some((ref sps, ref pps)) = self.last_sps_pps {
                        cached_au = AccessUnit {
                            nals: vec![sps.clone(), pps.clone()],
                        };
                        &cached_au
                    } else {
                        parsed_au
                    }
                } else {
                    parsed_au
                };
                let config = video::packetize_codec_data(config_au, pts)
                    .context("first IDR lacks SPS/PPS")?;
                let (enc_w, enc_h) = config_au
                    .sps()
                    .and_then(|s| crate::h264::parse_sps(s))
                    .map(|i| (i.width, i.height))
                    .unwrap_or((800, 480));
                let mut config = config.to_vec();
                config[6] = 4;
                config[16..20].copy_from_slice(&(enc_w as f32).to_le_bytes());
                config[20..24].copy_from_slice(&(enc_h as f32).to_le_bytes());
                if !self.write_screen(&config, "VideoConfig")? {
                    return Ok(());
                }
                self.codec_sent = true;
                self.pending_video_config = false;
                if let (Some(sps), Some(pps)) = (config_au.sps(), config_au.pps()) {
                    self.last_sps_pps = Some((sps.clone(), pps.clone()));
                }
                carplog_deferred(format!("VIDEO codec config sent {enc_w}x{enc_h}"));
            }
        }
        let stream_pts = match self.last_in_pts {
            None => 0,
            Some(prev) if pts > prev && (pts - prev) <= 90_000 * 5 => {
                self.out_pts_90k = self.out_pts_90k.saturating_add(pts - prev);
                self.out_pts_90k
            }
            Some(_) => {
                self.out_pts_90k = self.out_pts_90k.saturating_add(3000);
                self.out_pts_90k
            }
        };
        self.last_in_pts = Some(pts);
        let mut packet = video::packetize_frame(avcc, stream_pts).to_vec();
        self.cipher
            .apply_keystream(&mut packet[video::STREAM_HEADER_LEN..]);
        if !self.write_screen(&packet, "frame")? {
            return Ok(());
        }
        self.frames_sent += 1;
        if first_ever {
            carplog_deferred("VIDEO first encrypted IDR sent".to_string());
        } else if self.frames_sent == 30 || self.frames_sent == 150 || self.frames_sent % 300 == 0 {
            carplog_deferred(format!("VIDEO streamed {} frames", self.frames_sent));
        }
        Ok(())
    }

    pub fn maintain(&mut self) -> Result<()> {
        if self.workers.0.load(Ordering::Relaxed) {
            bail!("session workers stopped");
        }
        if self
            .events
            .screen_teardown_pending
            .swap(false, Ordering::SeqCst)
        {
            let had_screen = self.screen.take().is_some();
            self.codec_sent = false;
            self.pending_video_config = false;
            self.last_sps_pps = None;
            self.last_in_pts = None;
            self.events.modes_dirty.store(false, Ordering::Relaxed);
            if had_screen {
                let _ = self.control.request_with_timeout(
                    "TEARDOWN",
                    "/",
                    Some(build_stream_teardown_plist(
                        SCREEN_STREAM_TYPE,
                        Some(&self.display_id),
                    )),
                    Duration::from_millis(800),
                );
            }
            let audio_deferred = self.events.audio_deferred.load(Ordering::Relaxed);
            let _ = self.control.request(
                "POST",
                "/command",
                Some(build_modes_changed(
                    true,
                    self.claim_audio,
                    self.events.voice_state.load(Ordering::Relaxed),
                    false,
                    self.events.audio_borrowed.load(Ordering::Relaxed),
                    audio_deferred,
                )),
            );
            carplog_deferred(format!(
                "MainScreen Take(1) -> tore down type=110 (had_screen={had_screen}); audio_deferred={audio_deferred}"
            ));
        }
        if self
            .events
            .unborrow_keyframe_pending
            .swap(false, Ordering::Relaxed)
            && self.screen.is_some()
        {
            self.pending_video_config = true;
            self.needs_idr_prime = true;
        }
        if self.screen.is_none() && self.events.ui_granted.load(Ordering::Acquire) {
            self.events.ui_granted.store(false, Ordering::Relaxed);
            self.events
                .screen_owned_by_car
                .store(false, Ordering::Relaxed);
            self.events.screen_borrowed.store(false, Ordering::Relaxed);
            self.events.audio_deferred.store(false, Ordering::Relaxed);
            self.events.modes_dirty.store(false, Ordering::Relaxed);
            self.events.force_keyframe.store(false, Ordering::Relaxed);
            self.events
                .force_keyframe_notify
                .store(false, Ordering::Relaxed);
            self.events
                .unborrow_keyframe_pending
                .store(false, Ordering::Relaxed);
            self.control.request(
                "POST",
                "/command",
                Some(build_modes_changed(
                    false,
                    self.claim_audio,
                    self.events.voice_state.load(Ordering::Relaxed),
                    false,
                    self.events.audio_borrowed.load(Ordering::Relaxed),
                    false,
                )),
            )?;
            let (scr, ciph) = open_screen_channel(
                &mut self.control,
                self.peer,
                self.display_id.clone(),
                &self.workers.0,
            )?;
            self.screen = Some(scr);
            self.cipher = ciph;
            self.codec_sent = false;
            self.pending_video_config = false;
            self.last_sps_pps = None;
            self.last_in_pts = None;
            self.needs_idr_prime = true;
            if self.claim_audio && self.audio_stream_stop.is_none() {
                self.audio_stream_stop = open_main_audio_stream(
                    &mut self.control,
                    self.peer,
                    self.udp_bind,
                    None,
                    self.media_audio_fmt,
                    &self.audio_ring,
                    &self.events,
                    &self.workers.0,
                );
            }
            carplog_deferred(
                "MainScreen activated after requestUI/Untake -> screen & audio open!".to_string(),
            );
        }
        if self.events.modes_dirty.swap(false, Ordering::Relaxed) {
            let body = build_modes_changed(
                self.events.screen_owned_by_car.load(Ordering::Relaxed),
                self.events.claim_audio.load(Ordering::Relaxed),
                self.events.voice_state.load(Ordering::Relaxed),
                self.events.screen_borrowed.load(Ordering::Relaxed),
                self.events.audio_borrowed.load(Ordering::Relaxed),
                self.events.audio_deferred.load(Ordering::Relaxed),
            );
            let _ = self.control.request("POST", "/command", Some(body));
        }
        let audio_active = !self.events.audio_deferred.load(Ordering::Relaxed)
            && (self.audio_stream_stop.is_some() || self.active_mic_spec.is_some());
        let call_active = self.audio_ring.is_call_active();
        let mic_requested = self.audio_ring.is_mic_requested();
        let want_spec = if audio_active
            && self.claim_audio
            && self.mic_enabled
            && !self.events.audio_borrowed.load(Ordering::Relaxed)
        {
            desired_mic_spec(
                self.speech_mic_spec,
                self.telephony_mic_spec,
                mic_requested,
                call_active,
            )
        } else {
            None
        };
        if audio_active && !same_mic_spec(want_spec, self.active_mic_spec) {
            self.switch_audio_mode(want_spec);
        }
        if self.last_feedback.elapsed() >= Duration::from_secs(1) {
            let fb_reply = self.control.request("POST", "/feedback", None)?;
            self.feedback_count += 1;
            if self.feedback_count <= 3 {
                carplog_deferred(format!(
                    "FEEDBACK #{} ok (statsKeepAlive={} reply={fb_reply:?})",
                    self.feedback_count, self.stats_keepalive
                ));
            }
            if self.screen.is_some() {
                let body: &[u8] = if self.stats_keepalive {
                    KEEPALIVE_STATS_BODY
                } else {
                    &[]
                };
                let mut buf = Vec::with_capacity(128 + body.len());
                buf.resize(128, 0);
                buf[..4].copy_from_slice(&(body.len() as u32).to_le_bytes());
                buf[4] = if self.stats_keepalive { 5 } else { 2 };
                if self.stats_keepalive {
                    buf[124..128].copy_from_slice(&(body.len() as f32).to_le_bytes());
                }
                buf.extend_from_slice(body);
                let _ = self.write_screen(&buf, "keepalive")?;
            }
            self.last_feedback = Instant::now();
        }
        Ok(())
    }
}

fn parse_avcc(data: &Bytes) -> Result<AccessUnit> {
    let mut offset = 0;
    let mut nals = Vec::new();
    while offset < data.len() {
        if data.len() - offset < 4 {
            bail!("truncated AVCC length");
        }
        let size = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if size == 0 || size > data.len() - offset {
            bail!("invalid AVCC NAL size");
        }
        let nal = data.slice(offset..offset + size);
        if NalType::of(&nal) != NalType::Aud {
            nals.push(nal);
        }
        offset += size;
    }
    Ok(AccessUnit { nals })
}

fn stream_key(id: u64) -> ([u8; 16], [u8; 16]) {
    let derive = |label: &[u8]| {
        let mut hash = Sha512::new();
        hash.update(label);
        hash.update(id.to_string().as_bytes());
        hash.update([0u8; 16]);
        let mut key = [0u8; 16];
        key.copy_from_slice(&hash.finalize()[..16]);
        key
    };
    (derive(b"AirPlayStreamKey"), derive(b"AirPlayStreamIV"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_stream_key_matches_known_vector() {
        let (key, iv) = stream_key(0);
        assert_eq!(
            crate::iap2::session::hex(&key),
            "51376cf5cf85231963cec9ba9f4806b6"
        );
        assert_eq!(
            crate::iap2::session::hex(&iv),
            "025641101bed4a53c861a33a234074e2"
        );
    }

    #[test]
    fn aes_ctr_cipher_is_contiguous_across_unaligned_frame_chunks() {
        let (key, iv) = stream_key(12345);
        let parts: [&[u8]; 3] = [&[0xa1; 20], &[0xb2; 10], &[0xc3; 40]];
        let mut split = Cipher::new(&key.into(), &iv.into());
        let mut split_ct = Vec::new();
        let mut whole = Vec::new();
        for p in parts {
            let mut buf = p.to_vec();
            split.apply_keystream(&mut buf);
            split_ct.extend_from_slice(&buf);
            whole.extend_from_slice(p);
        }
        let mut single = Cipher::new(&key.into(), &iv.into());
        single.apply_keystream(&mut whole);
        assert_eq!(split_ct, whole);
    }

    #[test]
    fn modes_changed_claims_main_audio_when_enabled_and_honours_borrow() {
        let m = build_modes_changed(false, true, VOICE_SPEECH_RECOGNIZING, false, false, false);
        let params = m.as_dictionary().unwrap()["params"]
            .as_dictionary()
            .unwrap();
        let res = params["resources"].as_array().unwrap();
        let main_audio = res[1].as_dictionary().unwrap();
        assert_eq!(main_audio["resourceID"].as_unsigned_integer(), Some(2));
        assert_eq!(main_audio["entity"].as_unsigned_integer(), Some(1));
        assert_eq!(main_audio["permanentEntity"].as_unsigned_integer(), Some(1));

        // When audio is deferred (initial defer_now before audio opens), MainAudio stays with car (2/2).
        let deferred = build_modes_changed(true, true, VOICE_NONE, false, false, true);
        let def_res = deferred.as_dictionary().unwrap()["params"]
            .as_dictionary()
            .unwrap()["resources"]
            .as_array()
            .unwrap();
        let def_audio = def_res[1].as_dictionary().unwrap();
        assert_eq!(def_audio["entity"].as_unsigned_integer(), Some(2));
        assert_eq!(def_audio["permanentEntity"].as_unsigned_integer(), Some(2));

        let app_states = params["appStates"].as_array().unwrap();
        assert_eq!(app_states.len(), 3);
        let speech = app_states[2].as_dictionary().unwrap();
        assert_eq!(speech["appStateID"].as_unsigned_integer(), Some(1));
        assert_eq!(speech["entity"].as_unsigned_integer(), Some(1));
        assert_eq!(speech["speechMode"].as_signed_integer(), Some(2));

        let state = EventState::default();
        state.claim_audio.store(true, Ordering::Relaxed);
        let borrow_cmd = dict([(
            "params",
            dict([(
                "resources",
                Value::Array(vec![dict([
                    ("resourceID", number(2)),
                    ("transferType", number(3)),
                ])]),
            )]),
        )]);
        let (accepted, reply) = evaluate_change_modes(&borrow_cmd, &state);
        assert!(accepted);
        assert!(state.audio_borrowed.load(Ordering::Relaxed));
        let reply_res = reply.as_dictionary().unwrap()["params"]
            .as_dictionary()
            .unwrap()["resources"]
            .as_array()
            .unwrap();
        let audio_after = reply_res[1].as_dictionary().unwrap();
        assert_eq!(audio_after["entity"].as_unsigned_integer(), Some(2));
        assert_eq!(
            audio_after["permanentEntity"].as_unsigned_integer(),
            Some(1)
        );

        let take_screen_cmd = dict([(
            "params",
            dict([(
                "resources",
                Value::Array(vec![dict([
                    ("resourceID", number(1)),
                    ("transferType", number(1)),
                ])]),
            )]),
        )]);
        let (accepted_take, take_reply) = evaluate_change_modes(&take_screen_cmd, &state);
        assert!(accepted_take);
        assert!(state.screen_owned_by_car.load(Ordering::Relaxed));
        assert!(!state.screen_borrowed.load(Ordering::Relaxed));
        assert!(!state.ui_granted.load(Ordering::Relaxed));
        assert!(state.screen_teardown_pending.load(Ordering::Relaxed));
        let take_res = take_reply.as_dictionary().unwrap()["params"]
            .as_dictionary()
            .unwrap()["resources"]
            .as_array()
            .unwrap();
        assert_eq!(
            take_res[0].as_dictionary().unwrap()["entity"].as_unsigned_integer(),
            Some(2)
        );
        assert_eq!(
            take_res[0].as_dictionary().unwrap()["permanentEntity"].as_unsigned_integer(),
            Some(2)
        );
        // MainAudio remains owned by controller (permanentEntity=1) despite MainScreen Take(1).
        assert_eq!(
            take_res[1].as_dictionary().unwrap()["permanentEntity"].as_unsigned_integer(),
            Some(1)
        );

        let untake_screen_cmd = dict([(
            "params",
            dict([(
                "resources",
                Value::Array(vec![dict([
                    ("resourceID", number(1)),
                    ("transferType", number(2)),
                ])]),
            )]),
        )]);
        let (accepted_untake, _) = evaluate_change_modes(&untake_screen_cmd, &state);
        assert!(accepted_untake);
        assert!(!state.screen_owned_by_car.load(Ordering::Relaxed));
        assert!(state.ui_granted.load(Ordering::Relaxed));
        assert!(state.force_keyframe.load(Ordering::Relaxed));

        let borrow_screen_cmd = dict([(
            "params",
            dict([(
                "resources",
                Value::Array(vec![dict([
                    ("resourceID", number(1)),
                    ("transferType", number(3)),
                ])]),
            )]),
        )]);
        assert!(evaluate_change_modes(&borrow_screen_cmd, &state).0);
        assert!(state.screen_borrowed.load(Ordering::Relaxed));

        let unborrow_screen_cmd = dict([(
            "params",
            dict([(
                "resources",
                Value::Array(vec![dict([
                    ("resourceID", number(1)),
                    ("transferType", number(4)),
                ])]),
            )]),
        )]);
        assert!(evaluate_change_modes(&unborrow_screen_cmd, &state).0);
        assert!(!state.screen_borrowed.load(Ordering::Relaxed));
        assert!(state.modes_dirty.load(Ordering::Relaxed));
        assert!(state.unborrow_keyframe_pending.load(Ordering::Relaxed));

        let hello = build_mfi_sap_hello().unwrap();
        assert_eq!(hello[0], 0x01);
        assert!(hello[1..].iter().any(|&b| b != 0));
    }

    #[test]
    fn rtp_payload_extractor_and_mic_format_selector() {
        let pkt = build_audio_rtp_packet(0, 352, 0xdead_beef, &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(
            extract_rtp_payload(&pkt),
            Some(&[0x12, 0x34, 0x56, 0x78][..])
        );

        let info = dict([(
            "audioFormats",
            Value::Array(vec![
                dict([
                    ("type", number(100)),
                    ("audioType", text("media")),
                    ("audioOutputFormats", number(0x8000)),
                ]),
                dict([
                    ("type", number(100)),
                    ("audioType", text("speechRecognition")),
                    ("audioInputFormats", number(0x50)), // 16k + 24k mono
                    ("audioOutputFormats", number(0x50)),
                ]),
            ]),
        )]);
        let spec = select_input_audio_spec(&info).expect("speechRecognition selected");
        assert_eq!(spec.audio_type, "speechRecognition");
        assert_eq!(spec.rate, 16_000);
        assert_eq!(spec.channels, 1);
    }

    #[test]
    fn timing_copies_origin_and_uses_network_byte_order() {
        let mut request = [0u8; 32];
        request[0] = 0x80;
        request[1] = 0xd2;
        request[3] = 7;
        request[24..].copy_from_slice(&123u64.to_be_bytes());
        let reply = timing_reply(&request, 456).unwrap();
        assert_eq!(&reply[..4], &[0x80, 0xd3, 0, 7]);
        assert_eq!(&reply[8..16], &123u64.to_be_bytes());
        assert_eq!(&reply[16..24], &456u64.to_be_bytes());
        assert!(timing_reply(&request[..10], 0).is_none());
    }

    #[test]
    fn numeric_plists_accept_receiver_decimal_and_hex_strings() {
        assert_eq!(get_number(&text("0x8000")), Some(32768));
        assert_eq!(get_number(&text("100")), Some(100));
    }

    #[test]
    fn client_switches_to_car_mic_input_stream_and_delivers_s16le_pcm() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let event_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let video_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let audio_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        audio_udp
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let peer = listener.local_addr().unwrap();
        let event_port = event_listener.local_addr().unwrap().port();
        let video_port = video_listener.local_addr().unwrap().port();
        let audio_port = audio_udp.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut buffer = Vec::new();
            let mut connection = 0;
            let mut events = None;
            let mut setup_count = 0usize;
            let mut our_mic_port = 0u16;
            for (method, path) in [
                ("POST", "/auth-setup"),
                ("SETUP", "/setup"),
                ("GET", "/info"),
                ("RECORD", "/"),
                ("POST", "/command"),
                ("SETUP", "/"),
                ("SETUP", "/"),
                ("TEARDOWN", "/"),
                ("POST", "/command"),
                ("SETUP", "/"),
                ("POST", "/feedback"),
            ] {
                let request = read_message(&mut socket, &mut buffer).unwrap();
                assert_eq!(
                    (request.method.as_str(), request.uri.as_str()),
                    (method, path)
                );
                if path == "/auth-setup" {
                    assert_eq!(request.body.len(), 33);
                    assert_eq!(request.body[0], 0x01);
                    socket
                        .write_all(
                            &rtsp::Response::ok(request.cseq())
                                .body("application/octet-stream", vec![0xaa; 1076])
                                .encode(),
                        )
                        .unwrap();
                    continue;
                }
                let body = if path == "/setup" {
                    dict([("eventPort", number(event_port.into()))])
                } else if path == "/info" {
                    dict([
                        (
                            "displays",
                            Value::Array(vec![dict([
                                ("widthPixels", text("1024")),
                                ("heightPixels", number(600)),
                                ("uuid", text("screen-1")),
                            ])]),
                        ),
                        (
                            "audioFormats",
                            Value::Array(vec![
                                dict([
                                    ("type", text("100")),
                                    ("audioType", text("media")),
                                    ("audioOutputFormats", text("0x8000")),
                                ]),
                                dict([
                                    ("type", text("100")),
                                    ("audioType", text("speechRecognition")),
                                    ("audioInputFormats", text("0x10")),
                                    ("audioOutputFormats", text("0x10")),
                                ]),
                            ]),
                        ),
                    ])
                } else if method == "RECORD" {
                    let (event, _) = event_listener.accept().unwrap();
                    events = Some(event);
                    Value::Dictionary(Dictionary::new())
                } else if method == "SETUP" {
                    setup_count += 1;
                    let setup = Value::from_reader(std::io::Cursor::new(&request.body)).unwrap();
                    let stream = setup.as_dictionary().unwrap()["streams"]
                        .as_array()
                        .unwrap()[0]
                        .as_dictionary()
                        .unwrap();
                    if setup_count == 1 {
                        connection = get_number(&stream["streamConnectionID"]).unwrap();
                        dict([(
                            "streams",
                            Value::Array(vec![dict([
                                ("type", number(110)),
                                ("dataPort", number(video_port.into())),
                            ])]),
                        )])
                    } else if setup_count == 2 {
                        assert_eq!(stream["audioType"].as_string(), Some("media"));
                        assert_eq!(stream["input"].as_boolean(), Some(false));
                        dict([(
                            "streams",
                            Value::Array(vec![dict([
                                ("type", number(100)),
                                ("dataPort", number(audio_port.into())),
                            ])]),
                        )])
                    } else {
                        assert_eq!(stream["audioType"].as_string(), Some("speechRecognition"));
                        assert_eq!(stream["input"].as_boolean(), Some(true));
                        our_mic_port = port(&Value::Dictionary(stream.clone()), "dataPort")
                            .expect("client advertised mic dataPort");
                        // Simulate MG3 sending one 16 kHz mono S16BE RTP packet from its mic
                        // using a dynamic payload type (99) so speaker TX mirrors PT=99!
                        let car_mic_tx = UdpSocket::bind("127.0.0.1:0").unwrap();
                        let mic_rtp = build_audio_rtp_packet_with_pt(
                            1,
                            320,
                            0x1122_3344,
                            99,
                            &[0x12, 0x34, 0xff, 0xfe],
                        );
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(25));
                            let _ = car_mic_tx.send_to(&mic_rtp, ("127.0.0.1", our_mic_port));
                        });
                        dict([(
                            "streams",
                            Value::Array(vec![dict([
                                ("type", number(100)),
                                ("dataPort", number(audio_port.into())),
                            ])]),
                        )])
                    }
                } else {
                    Value::Dictionary(Dictionary::new())
                };
                socket
                    .write_all(
                        &rtsp::Response::ok(request.cseq())
                            .body("application/x-apple-binary-plist", encode(&body).unwrap())
                            .encode(),
                    )
                    .unwrap();
            }

            let (mut video, _) = video_listener.accept().unwrap();
            video
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut header = [0u8; 128];
            video.read_exact(&mut header).unwrap();
            if header[4] == 2 {
                // Keepalive fires as soon as `screen` is open (before `codec_sent`).
                let ka_size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
                assert_eq!(ka_size, 0);
                video.read_exact(&mut header).unwrap();
            }
            assert_eq!(header[4], 1);
            let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            let mut config = vec![0; size];
            video.read_exact(&mut config).unwrap();
            video.read_exact(&mut header).unwrap();
            assert_eq!(header[4], 0);
            let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            let mut encrypted = vec![0; size];
            video.read_exact(&mut encrypted).unwrap();
            let (key, iv) = stream_key(connection);
            Cipher::new(&key.into(), &iv.into()).apply_keystream(&mut encrypted);
            assert!(parse_avcc(&Bytes::from(encrypted)).unwrap().is_idr());

            // Verify outgoing speaker RTP on the bidirectional `input=true` stream uses the SAME
            // UDP source port (`our_mic_port`), 20 ms framing (`12 + 320*2 = 652` B), and mirrored PT=99.
            let _ = audio_udp.set_read_timeout(Some(Duration::from_millis(100)));
            let rtp_deadline = Instant::now() + Duration::from_secs(2);
            let mut rtp_buf = [0u8; 2048];
            let mut saw_matched_20ms_pt99 = false;
            while Instant::now() < rtp_deadline {
                if let Ok((n, src)) = audio_udp.recv_from(&mut rtp_buf) {
                    if src.port() == our_mic_port && n == 12 + 320 * 2 && (rtp_buf[1] & 0x7f) == 99
                    {
                        saw_matched_20ms_pt99 = true;
                        break;
                    }
                }
            }
            assert!(
                saw_matched_20ms_pt99,
                "expected outgoing 20ms PT=99 RTP packet from shared dataPort={our_mic_port}"
            );
            drop(events);
        });

        let ring = AudioRing::new();
        let cfg = CarPlayRuntimeConfig {
            auth_setup: true,
            ..CarPlayRuntimeConfig::default()
        };
        let mut client = Client::connect_with_config(peer, &cfg, Some(ring.clone())).unwrap();

        // Trigger Android Auto opening CH_MIC -> maintain() swaps CarPlay to speechRecognition!
        ring.set_mic_requested(true);
        client.maintain().unwrap();

        let pattern = crate::test_pattern::TestPattern::load();
        let au = pattern
            .access_units()
            .iter()
            .find(|au| au.is_idr() && au.sps().is_some() && au.pps().is_some())
            .unwrap();
        client.send_frame(&au.to_avcc(), 90_000, true).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_mic = None;
        while Instant::now() < deadline {
            if let Some(pcm_le) = ring.pull_mic_16k_mono_s16le(320) {
                got_mic = Some(pcm_le);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let pcm_le = got_mic.expect("received car mic PCM in AudioRing");
        assert_eq!(pcm_le, vec![0x34, 0x12, 0xfe, 0xff]);
        server.join().unwrap();
    }

    #[test]
    fn defer_screen_until_ui_waits_for_request_ui_when_take_constraint_never() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let event_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let video_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let audio_udp = UdpSocket::bind("127.0.0.1:0").unwrap();

        let peer = listener.local_addr().unwrap();
        let event_port = event_listener.local_addr().unwrap().port();
        let video_port = video_listener.local_addr().unwrap().port();
        let audio_port = audio_udp.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut buffer = Vec::new();
            let mut events: Option<TcpStream> = None;

            // Phase 1: handshake with defer_screen_until_ui=true & takeConstraint=1000.
            // Expect NO SETUP / during handshake, and modesChanged reporting MainScreen = 2/2!
            for (method, path) in [
                ("SETUP", "/setup"),
                ("GET", "/info"),
                ("RECORD", "/"),
                ("POST", "/command"),
            ] {
                let request = read_message(&mut socket, &mut buffer).unwrap();
                assert_eq!(
                    (request.method.as_str(), request.uri.as_str()),
                    (method, path)
                );
                let body = if path == "/setup" {
                    dict([("eventPort", number(event_port.into()))])
                } else if path == "/info" {
                    dict([
                        (
                            "displays",
                            Value::Array(vec![dict([
                                ("widthPixels", number(1024)),
                                ("heightPixels", number(600)),
                                ("uuid", text("as22-screen")),
                            ])]),
                        ),
                        (
                            "modes",
                            dict([(
                                "resources",
                                Value::Array(vec![dict([
                                    ("resourceID", number(1)),
                                    ("transferType", number(1)),
                                    ("takeConstraint", number(1000)),
                                    ("borrowConstraint", number(1000)),
                                ])]),
                            )]),
                        ),
                    ])
                } else if method == "RECORD" {
                    let (ev, _) = event_listener.accept().unwrap();
                    events = Some(ev);
                    Value::Dictionary(Dictionary::new())
                } else if path == "/command" {
                    let cmd = Value::from_reader(std::io::Cursor::new(&request.body)).unwrap();
                    let res = cmd.as_dictionary().unwrap()["params"]
                        .as_dictionary()
                        .unwrap()["resources"]
                        .as_array()
                        .unwrap();
                    let main_screen = res[0].as_dictionary().unwrap();
                    assert_eq!(main_screen["entity"].as_signed_integer(), Some(2));
                    assert_eq!(main_screen["permanentEntity"].as_signed_integer(), Some(2));
                    Value::Dictionary(Dictionary::new())
                } else {
                    Value::Dictionary(Dictionary::new())
                };
                socket
                    .write_all(
                        &rtsp::Response::ok(request.cseq())
                            .body("application/x-apple-binary-plist", encode(&body).unwrap())
                            .encode(),
                    )
                    .unwrap();
            }

            // Simulate MG3 sending POST /command { type: "requestUI" } over reverse eventPort!
            let mut ev = events.expect("eventPort accepted");
            ev.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let req_ui = encode(&dict([("type", text("requestUI"))])).unwrap();
            let req_pkt = format!(
                "POST /command RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
                req_ui.len()
            );
            ev.write_all(req_pkt.as_bytes()).unwrap();
            ev.write_all(&req_ui).unwrap();
            let mut ev_buf = Vec::new();
            let ev_resp = read_message(&mut ev, &mut ev_buf).unwrap();
            assert_eq!(ev_resp.uri, "200");

            // Phase 2: maintain() may emit a 1 Hz POST /feedback while requestUI is in flight,
            // then claims MainScreen = 1/1 and opens SETUP / (110) + SETUP / (100)!
            let mut setup_idx = 0usize;
            let mut seen_feedback = false;
            let reply_ok = |sock: &mut TcpStream, req: &rtsp::Request, body: Value| {
                sock.write_all(
                    &rtsp::Response::ok(req.cseq())
                        .body("application/x-apple-binary-plist", encode(&body).unwrap())
                        .encode(),
                )
                .unwrap();
            };
            let first = read_message(&mut socket, &mut buffer).unwrap();
            let first_after_feedback =
                if (first.method.as_str(), first.uri.as_str()) == ("POST", "/feedback") {
                    seen_feedback = true;
                    reply_ok(&mut socket, &first, Value::Dictionary(Dictionary::new()));
                    None
                } else {
                    Some(first)
                };
            let mut pending = first_after_feedback;
            for (method, path) in [("POST", "/command"), ("SETUP", "/"), ("SETUP", "/")] {
                let request = pending
                    .take()
                    .unwrap_or_else(|| read_message(&mut socket, &mut buffer).unwrap());
                assert_eq!(
                    (request.method.as_str(), request.uri.as_str()),
                    (method, path)
                );
                let body = if path == "/command" {
                    let cmd = Value::from_reader(std::io::Cursor::new(&request.body)).unwrap();
                    let res = cmd.as_dictionary().unwrap()["params"]
                        .as_dictionary()
                        .unwrap()["resources"]
                        .as_array()
                        .unwrap();
                    let main_screen = res[0].as_dictionary().unwrap();
                    assert_eq!(main_screen["entity"].as_signed_integer(), Some(1));
                    assert_eq!(main_screen["permanentEntity"].as_signed_integer(), Some(1));
                    Value::Dictionary(Dictionary::new())
                } else {
                    setup_idx += 1;
                    if setup_idx == 1 {
                        dict([(
                            "streams",
                            Value::Array(vec![dict([
                                ("type", number(110)),
                                ("dataPort", number(video_port.into())),
                            ])]),
                        )])
                    } else {
                        dict([(
                            "streams",
                            Value::Array(vec![dict([
                                ("type", number(100)),
                                ("dataPort", number(audio_port.into())),
                            ])]),
                        )])
                    }
                };
                reply_ok(&mut socket, &request, body);
            }
            if !seen_feedback {
                let request = read_message(&mut socket, &mut buffer).unwrap();
                assert_eq!(
                    (request.method.as_str(), request.uri.as_str()),
                    ("POST", "/feedback")
                );
                reply_ok(&mut socket, &request, Value::Dictionary(Dictionary::new()));
            }
            let (_video, _) = video_listener.accept().unwrap();
        });

        let cfg = CarPlayRuntimeConfig {
            auth_setup: false,
            defer_screen_until_ui: true,
            audio: true,
            mic: false,
            ..Default::default()
        };

        let mut client = Client::connect_with_config(peer, &cfg, None).unwrap();
        assert!(
            !client.is_screen_open(),
            "screen must stay deferred while takeConstraint=1000 and UI not requested"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !client.is_screen_open() {
            client.maintain().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(client.is_screen_open(), "screen opened on requestUI");
        assert!(
            client.take_needs_idr_prime(),
            "newly opened deferred screen must signal IDR prime"
        );
        server.join().unwrap();
    }

    fn make_avcc(nals: &[&[u8]]) -> Bytes {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        Bytes::from(out)
    }

    fn make_test_client(
        with_screen: bool,
        last_feedback: Instant,
        stats_keepalive: bool,
    ) -> (Client, Option<TcpStream>, TcpStream, SocketAddr) {
        let ctrl_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ctrl_addr = ctrl_listener.local_addr().unwrap();
        let ctrl_sock = TcpStream::connect(ctrl_addr).unwrap();
        let (ctrl_server, _) = ctrl_listener.accept().unwrap();
        ctrl_server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let (screen, vid_server) = if with_screen {
            let vid_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let vid_addr = vid_listener.local_addr().unwrap();
            let vid_sock = TcpStream::connect(vid_addr).unwrap();
            let (srv, _) = vid_listener.accept().unwrap();
            srv.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            (Some(vid_sock), Some(srv))
        } else {
            (None, None)
        };

        let events = Arc::new(EventState::default());
        events.claim_audio.store(true, Ordering::Relaxed);
        let (key, iv) = stream_key(0);
        let client = Client {
            control: Control {
                socket: ctrl_sock,
                buffer: Vec::new(),
                sequence: 0,
                late_replies: HashMap::new(),
            },
            screen,
            display_id: text("uuid-test"),
            needs_idr_prime: false,
            cipher: Cipher::new(&key.into(), &iv.into()),
            workers: Workers(Arc::new(AtomicBool::new(false))),
            audio_stream_stop: None,
            audio_ring: AudioRing::default(),
            peer: ctrl_addr,
            udp_bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            media_audio_fmt: (AUDIO_FMT_PCM_48000_16BIT_STEREO, 48_000),
            speech_mic_spec: None,
            telephony_mic_spec: None,
            claim_audio: true,
            mic_enabled: false,
            active_mic_spec: None,
            touch_uuids: Vec::new(),
            events,
            _discovery: None,
            _dhcp: None,
            codec_sent: false,
            pending_video_config: false,
            last_sps_pps: None,
            last_in_pts: None,
            out_pts_90k: 0,
            frames_sent: 0,
            feedback_count: 0,
            width: 800,
            height: 480,
            stats_keepalive,
            last_feedback,
        };
        (client, vid_server, ctrl_server, ctrl_addr)
    }

    fn read_stream_packet(sock: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 128];
        sock.read_exact(&mut hdr).unwrap();
        let len = u32::from_le_bytes(hdr[..4].try_into().unwrap()) as usize;
        let opcode = hdr[4];
        let mut body = vec![0u8; len];
        if len > 0 {
            sock.read_exact(&mut body).unwrap();
        }
        (opcode, body)
    }

    #[test]
    fn is_screen_active_respects_open_borrow_owned_and_teardown_flags() {
        let (client, _vid, _ctrl, _) = make_test_client(false, Instant::now(), false);
        assert!(!client.is_screen_open());
        assert!(!client.is_screen_active());

        let (client, _vid, _ctrl, _) = make_test_client(true, Instant::now(), false);
        assert!(client.is_screen_open());
        assert!(client.is_screen_active());

        client.events.screen_borrowed.store(true, Ordering::Relaxed);
        assert!(client.is_screen_open());
        assert!(!client.is_screen_active());
        client
            .events
            .screen_borrowed
            .store(false, Ordering::Relaxed);
        assert!(client.is_screen_active());

        client
            .events
            .screen_owned_by_car
            .store(true, Ordering::Relaxed);
        assert!(!client.is_screen_active());
        client
            .events
            .screen_owned_by_car
            .store(false, Ordering::Relaxed);
        assert!(client.is_screen_active());

        client
            .events
            .screen_teardown_pending
            .store(true, Ordering::Relaxed);
        assert!(!client.is_screen_active());
        client
            .events
            .screen_teardown_pending
            .store(false, Ordering::Relaxed);
        assert!(client.is_screen_active());
    }

    #[test]
    fn force_keyframe_retains_pframes_without_resending_unchanged_video_config() {
        let (mut client, vid_srv, _ctrl, _) = make_test_client(true, Instant::now(), false);
        let mut vid_srv = vid_srv.unwrap();
        let sps = [0x67, 0x42, 0x00, 0x1e, 0x9a];
        let sps2 = [0x67, 0x42, 0x00, 0x1f, 0x9a];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let idr_nal = [0x65, 0x88, 0x84, 0x21];
        let p_nal = [0x41, 0x9a, 0x22, 0x11];

        let idr_au = make_avcc(&[&sps, &pps, &idr_nal]);
        let idr_au_changed = make_avcc(&[&sps2, &pps, &idr_nal]);
        let p_au = make_avcc(&[&p_nal]);
        let idr_no_sps = make_avcc(&[&idr_nal]);

        // Initial frame must be an IDR; P-frame beforehand waits without advancing frames_sent.
        client.send_frame(&p_au, 0, false).unwrap();
        assert_eq!(client.frames_sent, 0);
        assert!(!client.codec_sent);

        // First IDR transmits VideoConfig (opcode=1) + encrypted IDR (opcode=0).
        client.send_frame(&idr_au, 3_000, true).unwrap();
        assert!(client.codec_sent);
        assert!(!client.pending_video_config);
        assert_eq!(client.frames_sent, 1);
        assert_eq!(read_stream_packet(&mut vid_srv).0, 1);
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);

        // Routine forceKeyFrame does NOT re-arm pending_video_config or drop P-frames.
        client.events.force_keyframe.store(true, Ordering::Relaxed);
        client.send_frame(&p_au, 6_000, false).unwrap();
        assert!(client.codec_sent);
        assert!(!client.pending_video_config);
        assert_eq!(client.frames_sent, 2);
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);

        client.send_frame(&p_au, 9_000, false).unwrap();
        assert!(!client.pending_video_config);
        assert_eq!(client.frames_sent, 3);
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);

        // Subsequent IDR with unchanged SPS/PPS emits only the encrypted IDR (no redundant VideoConfig).
        client.events.force_keyframe.store(true, Ordering::Relaxed);
        client.send_frame(&idr_no_sps, 12_000, true).unwrap();
        assert_eq!(client.frames_sent, 4);
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);

        client.events.force_keyframe.store(true, Ordering::Relaxed);
        client.send_frame(&idr_au, 15_000, true).unwrap();
        assert_eq!(client.frames_sent, 5);
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);

        // Actual SPS/PPS change still emits an updated VideoConfig before the IDR.
        client.send_frame(&idr_au_changed, 18_000, true).unwrap();
        assert_eq!(client.frames_sent, 6);
        let (cfg_op, cfg_body) = read_stream_packet(&mut vid_srv);
        assert_eq!(cfg_op, 1);
        assert!(!cfg_body.is_empty());
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);
    }

    #[test]
    fn take_force_keyframe_request_is_edge_triggered_without_resetting_stream() {
        let (mut client, vid_srv, _ctrl, _) = make_test_client(true, Instant::now(), false);
        let mut vid_srv = vid_srv.unwrap();
        let sps = [0x67, 0x42, 0x00, 0x1e, 0x9a];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let idr_nal = [0x65, 0x88, 0x84, 0x21];
        let p_nal = [0x41, 0x9a, 0x22, 0x11];

        let idr_au = make_avcc(&[&sps, &pps, &idr_nal]);
        let p_au = make_avcc(&[&p_nal]);

        client.send_frame(&idr_au, 0, true).unwrap();
        assert_eq!(read_stream_packet(&mut vid_srv).0, 1);
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);
        assert!(!client.take_force_keyframe_request());
        assert!(!client.take_needs_idr_prime());

        // Car sends periodic forceKeyFrame: edge-triggered notify does NOT set needs_idr_prime,
        // queued P-frames keep streaming, and unchanged SPS/PPS does not re-emit VideoConfig.
        client.events.force_keyframe.store(true, Ordering::Relaxed);
        client
            .events
            .force_keyframe_notify
            .store(true, Ordering::Relaxed);
        assert!(client.take_force_keyframe_request());
        assert!(!client.take_force_keyframe_request());
        assert!(!client.take_needs_idr_prime());

        client.send_frame(&p_au, 3_000, false).unwrap();
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);
        assert!(!client.pending_video_config);

        client.send_frame(&idr_au, 6_000, true).unwrap();
        assert_eq!(read_stream_packet(&mut vid_srv).0, 0);
        assert!(!client.pending_video_config);
    }

    #[test]
    fn keepalive_runs_before_codec_sent_and_broken_pipe_recovers_cleanly() {
        let (mut client, vid_srv, mut ctrl_srv, _) =
            make_test_client(true, Instant::now() - Duration::from_secs(2), true);
        let mut vid_srv = vid_srv.unwrap();
        assert!(!client.codec_sent);

        let rtsp = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let req = read_message(&mut ctrl_srv, &mut buf).unwrap();
            assert_eq!(
                (req.method.as_str(), req.uri.as_str()),
                ("POST", "/feedback")
            );
            ctrl_srv
                .write_all(
                    &rtsp::Response::ok(req.cseq())
                        .body(
                            "application/x-apple-binary-plist",
                            encode(&Value::Dictionary(Dictionary::new())).unwrap(),
                        )
                        .encode(),
                )
                .unwrap();
        });

        client.maintain().unwrap();
        rtsp.join().unwrap();

        let (op, body) = read_stream_packet(&mut vid_srv);
        assert_eq!(op, 5);
        assert_eq!(body.as_slice(), KEEPALIVE_STATS_BODY);

        // Close peer dataPort socket and confirm send_frame clears self.screen without failing RTSP.
        drop(vid_srv);
        let p_au = make_avcc(&[&[0x41, 0x9a, 0x22]]);
        client.codec_sent = true;
        for pts in 1..=16u64 {
            client.send_frame(&p_au, pts * 3_000, false).unwrap();
            if !client.is_screen_open() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!client.is_screen_open());
        assert!(!client.codec_sent);
        assert!(!client.pending_video_config);
    }

    #[test]
    fn maintain_handles_unborrow_rekey_and_take_teardown_keeping_audio() {
        let (mut client, _vid_srv, mut ctrl_srv, _) = make_test_client(true, Instant::now(), false);
        client.codec_sent = true;
        client.audio_stream_stop = Some(Arc::new(AtomicBool::new(false)));

        // Unborrow(4) primes VideoConfig + needs_idr_prime without closing dataPort.
        client
            .events
            .unborrow_keyframe_pending
            .store(true, Ordering::Relaxed);
        client.maintain().unwrap();
        assert!(client.is_screen_open());
        assert!(client.codec_sent);
        assert!(client.pending_video_config);
        assert!(client.take_needs_idr_prime());

        // Take(1) triggers screen teardown (type=110) + modesChanged (MainScreen=2/2, MainAudio=1/1).
        let take_cmd = dict([(
            "params",
            dict([(
                "resources",
                Value::Array(vec![dict([
                    ("resourceID", number(1)),
                    ("transferType", number(1)),
                ])]),
            )]),
        )]);
        assert!(evaluate_change_modes(&take_cmd, &client.events).0);
        assert!(!client.is_screen_active());

        let rtsp = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let td = read_message(&mut ctrl_srv, &mut buf).unwrap();
            assert_eq!((td.method.as_str(), td.uri.as_str()), ("TEARDOWN", "/"));
            let td_val = Value::from_reader(std::io::Cursor::new(&td.body)).unwrap();
            let td_s = td_val.as_dictionary().unwrap()["streams"]
                .as_array()
                .unwrap()[0]
                .as_dictionary()
                .unwrap();
            assert_eq!(td_s["type"].as_unsigned_integer(), Some(110));
            assert_eq!(td_s["uuid"].as_string(), Some("uuid-test"));
            ctrl_srv
                .write_all(&rtsp::Response::ok(td.cseq()).encode())
                .unwrap();

            let cmd = read_message(&mut ctrl_srv, &mut buf).unwrap();
            assert_eq!(
                (cmd.method.as_str(), cmd.uri.as_str()),
                ("POST", "/command")
            );
            let cmd_val = Value::from_reader(std::io::Cursor::new(&cmd.body)).unwrap();
            let res = cmd_val.as_dictionary().unwrap()["params"]
                .as_dictionary()
                .unwrap()["resources"]
                .as_array()
                .unwrap();
            assert_eq!(
                res[0].as_dictionary().unwrap()["permanentEntity"].as_unsigned_integer(),
                Some(2)
            );
            assert_eq!(
                res[1].as_dictionary().unwrap()["permanentEntity"].as_unsigned_integer(),
                Some(1)
            );
            ctrl_srv
                .write_all(&rtsp::Response::ok(cmd.cseq()).encode())
                .unwrap();
        });

        client.maintain().unwrap();
        rtsp.join().unwrap();

        assert!(!client.is_screen_open());
        assert!(!client.is_screen_active());
        assert!(!client.codec_sent);
        assert!(!client.pending_video_config);
        assert!(
            client.audio_stream_stop.is_some(),
            "MainAudio must stay open after MainScreen Take(1)"
        );
    }

    #[test]
    fn summarize_displays_formats_physical_fps_and_features() {
        let displays = Value::Array(vec![dict([
            ("uuid", text("disp-1")),
            ("widthPixels", number(1024)),
            ("heightPixels", number(600)),
            ("widthPhysical", number(154)),
            ("heightPhysical", number(86)),
            ("maxFPS", number(60)),
            ("features", number(0x1e)),
            ("primaryInputDevice", number(1)),
        ])]);
        let summary = summarize_displays(&displays);
        assert!(summary.contains("width=1024"));
        assert!(summary.contains("height=600"));
        assert!(summary.contains("widthPhysical=Integer(154)"));
        assert!(summary.contains("heightPhysical=Integer(86)"));
        assert!(summary.contains("maxFPS=Integer(60)"));
        assert!(summary.contains("features=0x1e"));
        assert!(summary.contains("primaryInputDevice=Integer(1)"));
    }

    #[test]
    fn dynamic_hid_variable_consumer_and_telephony_fields_decode_non_sequential_bits() {
        // Combo HID descriptor with Report ID 1 (Consumer: 2 Const bits, ScanNext 0xB5, ScanPrev 0xB6)
        // and Report ID 2 (Telephony: HookSwitch 0x20, PhoneMute 0x2F).
        let desc: &[u8] = &[
            0x05, 0x0C, // Usage Page (Consumer)
            0x09, 0x01, // Usage (Consumer Control)
            0xA1, 0x01, // Collection (Application)
            0x85, 0x01, // Report ID (1)
            0x75, 0x02, // Report Size (2)
            0x95, 0x01, // Report Count (1)
            0x81, 0x03, // Input (Const, Var, Abs) padding
            0x15, 0x00, // Logical Minimum (0)
            0x25, 0x01, // Logical Maximum (1)
            0x75, 0x01, // Report Size (1)
            0x95, 0x02, // Report Count (2)
            0x09, 0xB5, // Usage (Scan Next Track) -> bit 2
            0x09, 0xB6, // Usage (Scan Previous Track) -> bit 3
            0x81, 0x02, // Input (Data, Var, Abs)
            0x75, 0x04, // Report Size (4)
            0x95, 0x01, // Report Count (1)
            0x81, 0x03, // Input (Const)
            0xC0, // End Collection
            0x05, 0x0B, // Usage Page (Telephony)
            0x09, 0x05, // Usage (Headset)
            0xA1, 0x01, // Collection (Application)
            0x85, 0x02, // Report ID (2)
            0x75, 0x01, // Report Size (1)
            0x95, 0x02, // Report Count (2)
            0x09, 0x20, // Usage (Hook Switch) -> bit 0
            0x09, 0x2F, // Usage (Phone Mute) -> bit 1
            0x81, 0x02, // Input (Data, Var, Abs)
            0x75, 0x06, // Report Size (6)
            0x95, 0x01, // Report Count (1)
            0x81, 0x03, // Input (Const)
            0xC0, // End Collection
        ];
        let (uses_id, fields) = inspect_media_descriptor(desc).unwrap();
        assert!(uses_id);
        let spec = MediaHidSpec {
            uuid: "btn-tele".into(),
            uses_report_id: uses_id,
            fields,
        };
        assert_eq!(decode_media_keys(&spec, &[1, 0x00]), Some(vec![]));
        assert_eq!(
            decode_media_keys(&spec, &[1, 0x04]),
            Some(vec![(HID_PAGE_CONSUMER, 0x00B5)])
        );
        assert_eq!(
            decode_media_keys(&spec, &[1, 0x0C]),
            Some(vec![
                (HID_PAGE_CONSUMER, 0x00B5),
                (HID_PAGE_CONSUMER, 0x00B6)
            ])
        );
        assert_eq!(
            decode_media_keys(&spec, &[2, 0x02]),
            Some(vec![(HID_PAGE_TELEPHONY, 0x002F)])
        );
        assert_eq!(decode_media_keys(&spec, &[9, 0x01]), None);
    }

    #[test]
    fn dynamic_hid_array_selector_and_usage_range_decode_keys() {
        // 1-byte Data Array selector without Report ID using LogicalMin(0) sentinel + Usage list.
        let desc_array: &[u8] = &[
            0x05, 0x0C, // Usage Page (Consumer)
            0x09, 0x01, // Usage (Consumer Control)
            0xA1, 0x01, // Collection (Application)
            0x15, 0x00, // Logical Min (0 = none)
            0x25, 0x03, // Logical Max (3)
            0x75, 0x08, // Report Size (8)
            0x95, 0x01, // Report Count (1)
            0x09, 0xB5, // 1 -> Scan Next
            0x09, 0xB6, // 2 -> Scan Prev
            0x09, 0xCD, // 3 -> Play/Pause
            0x81, 0x00, // Input (Data, Array, Abs)
            0xC0,
        ];
        let (uses_id, fields) = inspect_media_descriptor(desc_array).unwrap();
        assert!(!uses_id);
        let spec = MediaHidSpec {
            uuid: "buttons".into(),
            uses_report_id: uses_id,
            fields,
        };
        assert_eq!(decode_media_keys(&spec, &[0x00]), Some(vec![]));
        assert_eq!(
            decode_media_keys(&spec, &[0x01]),
            Some(vec![(HID_PAGE_CONSUMER, 0x00B5)])
        );
        assert_eq!(
            decode_media_keys(&spec, &[0x03]),
            Some(vec![(HID_PAGE_CONSUMER, 0x00CD)])
        );

        // UsageMin..UsageMax range with LogicalMin(1).
        let desc_range: &[u8] = &[
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, //
            0x15, 0x01, 0x25, 0x02, // LogicalMin(1), LogicalMax(2)
            0x19, 0xE9, 0x29, 0xEA, // UsageMin(VolUp 0xE9), UsageMax(VolDown 0xEA)
            0x75, 0x08, 0x95, 0x01, 0x81, 0x00, 0xC0,
        ];
        let (uses_id2, fields2) = inspect_media_descriptor(desc_range).unwrap();
        let spec2 = MediaHidSpec {
            uuid: "vol".into(),
            uses_report_id: uses_id2,
            fields: fields2,
        };
        assert_eq!(decode_media_keys(&spec2, &[0x00]), Some(vec![]));
        assert_eq!(
            decode_media_keys(&spec2, &[0x02]),
            Some(vec![(HID_PAGE_CONSUMER, 0x00EA)])
        );
    }

    #[test]
    fn event_responder_emits_media_key_edges_for_hid_reports() {
        let desc_buttons: Vec<u8> = vec![
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02,
            0x09, 0xB5, 0x09, 0xB6, 0x81, 0x02, 0x75, 0x06, 0x95, 0x01, 0x81, 0x03, 0xC0,
        ];
        let info = dict([(
            "hidDevices",
            Value::Array(vec![dict([
                ("uuid", text("btn-uuid")),
                ("name", text("Buttons")),
                ("hidDescriptor", Value::Data(desc_buttons)),
            ])]),
        )]);
        let (touch_specs, media_specs) = parse_hid_specs(&info, 800, 480);
        assert!(touch_specs.is_empty());
        assert_eq!(media_specs.len(), 1);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let ev_client = TcpStream::connect(addr).unwrap();
        let (mut ev_car, _) = listener.accept().unwrap();
        ev_car
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(EventState::default());
        spawn_event_responder(
            ev_client,
            stop.clone(),
            state.clone(),
            touch_specs,
            media_specs,
            800,
            480,
        )
        .unwrap();

        let mut car_buf = Vec::new();
        for (cseq, bytes) in [(1, vec![0x01]), (2, vec![0x02]), (3, vec![0x00])] {
            let body = encode(&dict([
                ("type", text("hidSendReport")),
                ("uuid", text("btn-uuid")),
                ("hidReport", Value::Data(bytes)),
            ]))
            .unwrap();
            let req = format!(
                "POST /command RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            ev_car.write_all(req.as_bytes()).unwrap();
            ev_car.write_all(&body).unwrap();
            let resp = read_message(&mut ev_car, &mut car_buf).unwrap();
            assert_eq!(resp.uri, "200");
        }
        stop.store(true, Ordering::Relaxed);

        let got: Vec<CarInputEvent> = state.inputs.lock().unwrap().drain(..).collect();
        assert_eq!(
            got,
            vec![
                CarInputEvent::MediaKey {
                    usage_page: HID_PAGE_CONSUMER,
                    usage: 0x00B5,
                    down: true,
                },
                CarInputEvent::MediaKey {
                    usage_page: HID_PAGE_CONSUMER,
                    usage: 0x00B5,
                    down: false,
                },
                CarInputEvent::MediaKey {
                    usage_page: HID_PAGE_CONSUMER,
                    usage: 0x00B6,
                    down: true,
                },
                CarInputEvent::MediaKey {
                    usage_page: HID_PAGE_CONSUMER,
                    usage: 0x00B6,
                    down: false,
                },
            ]
        );
    }

    #[test]
    fn event_waker_fires_on_touch_hid_reports_and_control_events() {
        let (client, _vid, _ctrl, _) = make_test_client(false, Instant::now(), false);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_cb = wakes.clone();
        client.set_event_waker(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::Relaxed);
        }));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let ev_client = TcpStream::connect(addr).unwrap();
        let (mut ev_car, _) = listener.accept().unwrap();
        ev_car
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let touch_specs = vec![TouchHidSpec {
            uuid: "touch-uuid".into(),
            uses_report_id: false,
            max_x: 32767,
            max_y: 32767,
        }];
        spawn_event_responder(
            ev_client,
            stop.clone(),
            client.events.clone(),
            touch_specs,
            Vec::new(),
            800,
            480,
        )
        .unwrap();

        let mut car_buf = Vec::new();
        for (cseq, payload) in [
            (
                1,
                dict([
                    ("type", text("hidSendReport")),
                    ("uuid", text("touch-uuid")),
                    ("hidReport", Value::Data(vec![0x01, 100, 0, 200, 0])),
                ]),
            ),
            (
                2,
                dict([
                    ("type", text("hidSendReport")),
                    ("uuid", text("touch-uuid")),
                    ("hidReport", Value::Data(vec![0x01, 120, 0, 210, 0])),
                ]),
            ),
            (
                3,
                dict([
                    ("type", text("hidSendReport")),
                    ("uuid", text("touch-uuid")),
                    ("hidReport", Value::Data(vec![0x00, 120, 0, 210, 0])),
                ]),
            ),
            (4, dict([("type", text("forceKeyFrame"))])),
        ] {
            let body = encode(&payload).unwrap();
            let req = format!(
                "POST /command RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            ev_car.write_all(req.as_bytes()).unwrap();
            ev_car.write_all(&body).unwrap();
            let resp = read_message(&mut ev_car, &mut car_buf).unwrap();
            assert_eq!(resp.uri, "200");
        }
        stop.store(true, Ordering::Relaxed);

        assert_eq!(wakes.load(Ordering::Relaxed), 4);
        let got = client.drain_inputs();
        assert_eq!(got.len(), 3);
        assert!(matches!(
            got[0],
            CarInputEvent::Touch {
                down: true,
                x: 100,
                y: 200,
                ..
            }
        ));
        assert!(matches!(
            got[2],
            CarInputEvent::Touch {
                down: false,
                x: 120,
                y: 210,
                ..
            }
        ));
    }

    #[test]
    fn mg3_telephony_and_speech_mic_selection() {
        let speech_entry = dict([
            ("audioType", text("speechRecognition")),
            ("type", Value::Integer(100u64.into())),
            ("audioInputFormats", Value::Integer(64u64.into())),
            ("audioOutputFormats", Value::Integer(64u64.into())),
        ]);
        let telephony_entry = dict([
            ("audioType", text("telephony")),
            ("type", Value::Integer(100u64.into())),
            ("audioInputFormats", Value::Integer(276u64.into())),
            ("audioOutputFormats", Value::Integer(276u64.into())),
        ]);
        let info = dict([(
            "audioFormats",
            Value::Array(vec![telephony_entry, speech_entry]),
        )]);

        let speech = select_input_audio_spec(&info).expect("speech spec");
        assert_eq!(speech.audio_type, "speechRecognition");
        assert_eq!(speech.rate, 24_000);
        assert_eq!(speech.voice_state, VOICE_SPEECH_RECOGNIZING);

        let telephony = select_telephony_audio_spec(&info).expect("telephony spec");
        assert_eq!(telephony.audio_type, "telephony");
        assert_eq!(telephony.rate, 16_000);
        assert_eq!(telephony.voice_state, VOICE_PHONE_CALL);

        // Idle -> None; Call active -> telephony; Mic requested (no call) -> speechRecognition
        assert!(desired_mic_spec(Some(speech), Some(telephony), false, false).is_none());
        let call_want = desired_mic_spec(Some(speech), Some(telephony), true, true).unwrap();
        assert_eq!(call_want.audio_type, "telephony");
        let mic_want = desired_mic_spec(Some(speech), Some(telephony), true, false).unwrap();
        assert_eq!(mic_want.audio_type, "speechRecognition");
        // Fallback if telephony missing
        let fallback_want = desired_mic_spec(Some(speech), None, false, true).unwrap();
        assert_eq!(fallback_want.audio_type, "speechRecognition");
    }

    #[test]
    fn audio_frames_per_packet_uses_20ms_for_input_and_352_for_media() {
        assert_eq!(audio_frames_per_packet(16_000, true), 320);
        assert_eq!(audio_frames_per_packet(24_000, true), 480);
        assert_eq!(audio_frames_per_packet(8_000, true), 160);
        assert_eq!(audio_frames_per_packet(48_000, false), 352);
        assert_eq!(audio_frames_per_packet(44_100, false), 352);
    }

    #[test]
    fn build_audio_rtp_packet_with_pt_sets_dynamic_pt_and_marker() {
        let first = build_audio_rtp_packet_with_pt(0, 0, 0x0102_0304, 99, &[0xaa, 0xbb]);
        assert_eq!(first[0], 0x80);
        assert_eq!(first[1], 0x80 | 99);
        let next = build_audio_rtp_packet_with_pt(1, 320, 0x0102_0304, 99, &[0xcc, 0xdd]);
        assert_eq!(next[1], 99);
        assert_eq!(&next[12..], &[0xcc, 0xdd]);
    }

    #[test]
    fn pcm_s16_endian_stats_distinguishes_big_vs_little_endian_ramps() {
        assert_eq!(pcm_s16_endian_stats(&[]), (0, 0, 0, 0));
        assert_eq!(pcm_s16_endian_stats(&[0x12]), (0, 0, 0, 0));

        // Smooth big-endian linear ramp -> small be_diff, huge byte-swapped le_diff
        let mut be_ramp = Vec::new();
        let mut le_ramp = Vec::new();
        for i in 0i16..64 {
            let s = i * 200;
            be_ramp.extend_from_slice(&s.to_be_bytes());
            le_ramp.extend_from_slice(&s.to_le_bytes());
        }
        let (be_pk, _le_pk, be_diff, le_diff) = pcm_s16_endian_stats(&be_ramp);
        assert_eq!(be_pk, 63 * 200);
        assert_eq!(be_diff, 200);
        assert!(le_diff > be_diff * 5);

        let (_be_pk2, le_pk2, be_diff2, le_diff2) = pcm_s16_endian_stats(&le_ramp);
        assert_eq!(le_pk2, 63 * 200);
        assert_eq!(le_diff2, 200);
        assert!(be_diff2 > le_diff2 * 5);
    }
}
