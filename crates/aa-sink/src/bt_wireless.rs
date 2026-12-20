//! Wireless Android Auto Bluetooth RFCOMM & BlueZ coordinator.
//!
//! Registers a clean-room `org.bluez.Agent1` (`NoInputNoOutput`) and two `org.bluez.Profile1`
//! profiles on Linux (`bluetoothd`):
//! - Android Auto Wireless (`4de17a00-52cb-11e6-bdf4-0800200c9a66`, channel 8): exchanges
//!   `WifiStartRequest` (1) -> `WifiStartResponse` (7) / `WifiInfoRequest` (2) ->
//!   `WifiInfoResponse` (3) -> `WifiConnectStatus` (6) with live `wlan0` hostapd credentials.
//! - Hands-Free Profile HF (`0000111e-0000-1000-8000-00805f9b34fb`): registers the Car Hands-Free
//!   Unit profile so Android sees a car kit, connects HFP, and completes the Service Level
//!   Connection (`AT+BRSF=48` -> `AT+CIND=?` -> `AT+CIND?` -> `AT+CMER=3,0,0,1` [-> `AT+CHLD=?`] ->
//!   `AT+VGS=15` + `AT+VGM=15`) required before AA launches wireless Wi-Fi projection onto TCP `:5288`.

use crate::runner::{AaStatus, DEFAULT_WIRELESS_AA_PORT};
use anyhow::{anyhow, Result};
use prost::Message as _;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const AA_WIRELESS_UUID: &str = "4de17a00-52cb-11e6-bdf4-0800200c9a66";
pub const HFP_HF_UUID: &str = "0000111e-0000-1000-8000-00805f9b34fb";
pub const HFP_AG_UUID: &str = "0000111f-0000-1000-8000-00805f9b34fb";
pub const BT_PANU_UUID: &str = "00001115-0000-1000-8000-00805f9b34fb";
pub const BT_NAP_UUID: &str = "00001116-0000-1000-8000-00805f9b34fb";
pub const DEFAULT_HOSTAPD_CONF: &str = "/run/cp2aa/hostapd-wlan0.conf";
pub const DEFAULT_WLAN_MAC_PATH: &str = "/sys/class/net/wlan0/address";
pub const DEFAULT_BOARD_IP: &str = "192.168.50.1";
pub const AA_RFCOMM_CHANNEL: u16 = 8;
pub const BT_CONNECT_BASE_INTERVAL: Duration = Duration::from_secs(30);
pub const BT_CONNECT_MAX_BACKOFF: Duration = Duration::from_secs(300);
pub const BT_NAP_SCHEDULE_SECS: &[u64] = &[5, 10, 15, 30];
pub const BT_NAP_BASE_INTERVAL: Duration = Duration::from_secs(5);
pub const BT_NAP_MAX_BACKOFF: Duration = Duration::from_secs(30);
pub const BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING: u32 = 4;
pub const BT_PAN_RETRY_DEBOUNCE: Duration = Duration::from_secs(1);
pub const BT_NAP_FLAP_WINDOW: Duration = Duration::from_secs(15);
pub const BT_HFP_CONNECTED_BASE_INTERVAL: Duration = Duration::from_secs(15);
pub const BT_HFP_CONNECTED_MAX_BACKOFF: Duration = Duration::from_secs(60);
pub const BT_HFP_OFFLINE_SCHEDULE_SECS: &[u64] = &[3, 3, 4, 5, 5, 8, 10, 15, 20, 30];
pub const BT_HFP_OFFLINE_BASE_INTERVAL: Duration = Duration::from_secs(3);
pub const BT_HFP_OFFLINE_MAX_BACKOFF: Duration = Duration::from_secs(30);
pub const BT_HFP_CONNECTED_SETTLE: Duration = Duration::from_secs(2);
pub const BT_NAP_CONNECTED_SETTLE: Duration = Duration::from_secs(2);
pub const BT_HFP_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
pub const BT_DBUS_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
use bridge_core::AudioRing;

pub const BT_AA_RECONNECT_FALLBACK_DELAY: Duration = Duration::from_secs(4);
pub const BT_AA_RECONNECT_MAX_RETRIES: u8 = 3;
pub const BT_AA_RECONNECT_RETRY_DELAY: Duration = Duration::from_secs(12);
pub const BT_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const BT_RFCOMM_HEALTHY_TCP_GUARD_MS: u64 = 8_000;

/// Decide whether a freshly connected BT AA RFCOMM channel should immediately emit
/// `WifiStartRequest` or park passively because the phone already has a healthy active TCP
/// Android Auto session (preventing post-call BT ACL reconnects from tearing down live AA video).
pub fn should_send_initial_wifi_start(
    session_connected: bool,
    last_aa_rx_ms: u64,
    now_ms: u64,
) -> bool {
    !(session_connected
        && last_aa_rx_ms > 0
        && now_ms.saturating_sub(last_aa_rx_ms) < BT_RFCOMM_HEALTHY_TCP_GUARD_MS)
}

/// Clamp negotiated Bluetooth SCO MTU to an even `s16le` byte count inside `48..=240`.
pub fn sanitize_sco_mtu(raw_mtu: u16) -> usize {
    if raw_mtu < 48 {
        48
    } else {
        usize::from(raw_mtu & !1).min(240)
    }
}

/// Format a 6-byte little-endian BlueZ `bdaddr_t` as `AA:BB:CC:DD:EE:FF`.
pub fn format_bdaddr_le(addr: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        addr[5], addr[4], addr[3], addr[2], addr[1], addr[0]
    )
}

/// Number of 8 kHz mono samples per timed SCO TX packet when clocking independently of RX.
pub fn sco_fallback_tx_samples(mtu: usize) -> usize {
    (mtu / 2).clamp(24, 120)
}

/// Duration of `samples` at 8 kHz CVSD mono PCM (`120 samples = 15 ms`).
pub fn sco_packet_duration(samples: usize) -> Duration {
    Duration::from_micros((samples as u64).saturating_mul(125))
}

/// Count saturated (`i16::MAX` / `i16::MIN`) S16LE samples in a PCM buffer.
pub fn sco_clipped_samples(pcm: &[u8]) -> usize {
    pcm.chunks_exact(2)
        .filter(|c| {
            let s = i16::from_le_bytes([c[0], c[1]]);
            s == i16::MAX || s == i16::MIN
        })
        .count()
}

/// Peak absolute sample amplitude in an even-length `s16le` PCM buffer (`0..=32768`).
pub fn pcm_s16le_peak(bytes: &[u8]) -> u16 {
    bytes
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
        .max()
        .unwrap_or(0)
}

/// Inspect raw 16-bit PCM bytes as both big-endian (`S16BE`) and little-endian (`S16LE`),
/// returning `(be_peak, le_peak, be_mean_abs_diff, le_mean_abs_diff)` to diagnose controller
/// byte order vs decoded audio noise.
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

/// Byte-swap 16-bit PCM samples in-place (`S16BE <-> S16LE`).
pub fn swap_pcm_s16_bytes(pcm: &mut [u8]) {
    for c in pcm.chunks_exact_mut(2) {
        c.swap(0, 1);
    }
}

/// Automatic detector for controller SCO PCM byte order (`S16LE` vs byte-swapped `S16BE`).
/// Samples the first `6` non-zero SCO RX packets and locks `swap_bytes = true` if big-endian
/// sample-to-sample roughness is more than 3× smoother than little-endian.
#[derive(Debug, Default)]
pub struct ScoEndianDetector {
    samples: u32,
    be_diff_sum: u64,
    le_diff_sum: u64,
    decision: Option<bool>,
}

impl ScoEndianDetector {
    const REQUIRED_PACKETS: u32 = 6;
    const MIN_SIGNAL_PEAK: u16 = 128;

    pub fn feed(&mut self, pcm: &[u8]) -> Option<bool> {
        if self.decision.is_some() {
            return self.decision;
        }
        let (be_peak, le_peak, be_diff, le_diff) = pcm_s16_endian_stats(pcm);
        let pairs = pcm.len() / 2;
        if (be_peak < Self::MIN_SIGNAL_PEAK && le_peak < Self::MIN_SIGNAL_PEAK)
            || (be_diff == 0 && le_diff == 0)
            || (pairs > 0 && sco_clipped_samples(pcm).saturating_mul(2) >= pairs)
        {
            return None;
        }
        self.samples += 1;
        self.be_diff_sum += u64::from(be_diff);
        self.le_diff_sum += u64::from(le_diff);
        if self.samples >= Self::REQUIRED_PACKETS {
            let swap = self.be_diff_sum.saturating_mul(3) < self.le_diff_sum;
            self.decision = Some(swap);
        }
        self.decision
    }

    pub fn decision(&self) -> Option<bool> {
        self.decision
    }

    pub fn averages(&self) -> (u32, u32) {
        if self.samples == 0 {
            (0, 0)
        } else {
            (
                (self.be_diff_sum / u64::from(self.samples)) as u32,
                (self.le_diff_sum / u64::from(self.samples)) as u32,
            )
        }
    }
}

fn sco_hex_preview(bytes: &[u8], max_len: usize) -> String {
    use std::fmt::Write as _;
    let take = bytes.len().min(max_len);
    let mut out = String::with_capacity(take * 2);
    for b in &bytes[..take] {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Partition BlueZ adapters into `(preferred, demoted)`.
/// Whenever at least one USB Bluetooth dongle (`is_usb == true`, e.g. TP-Link UB500 / RTL8761BU)
/// is present, prefer ONLY the USB adapter(s) and demote onboard UART Bluetooth (UWE5622) so the
/// onboard radio is 100% dedicated to 5 GHz Wi-Fi AP and all HFP/mSBC/PAN traffic runs on USB BT.
/// When no USB dongle is present, keep all adapters (seamless fallback to onboard Bluetooth).
pub fn select_preferred_bt_adapters(adapters: &[(String, bool)]) -> (Vec<String>, Vec<String>) {
    let has_usb = adapters.iter().any(|(_, is_usb)| *is_usb);
    if !has_usb {
        return (
            adapters.iter().map(|(p, _)| p.clone()).collect(),
            Vec::new(),
        );
    }
    let mut preferred = Vec::new();
    let mut demoted = Vec::new();
    for (path, is_usb) in adapters {
        if *is_usb {
            preferred.push(path.clone());
        } else {
            demoted.push(path.clone());
        }
    }
    (preferred, demoted)
}

pub const AA_SDP_RECORD: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
    "<record>\n",
    "  <attribute id=\"0x0001\"><sequence>\n",
    "    <uuid value=\"4de17a00-52cb-11e6-bdf4-0800200c9a66\"/>\n",
    "    <uuid value=\"0x1101\"/>\n",
    "  </sequence></attribute>\n",
    "  <attribute id=\"0x0004\"><sequence>\n",
    "    <sequence><uuid value=\"0x0100\"/></sequence>\n",
    "    <sequence><uuid value=\"0x0003\"/><uint8 value=\"0x08\"/></sequence>\n",
    "  </sequence></attribute>\n",
    "  <attribute id=\"0x0005\"><sequence>\n",
    "    <uuid value=\"0x1002\"/>\n",
    "  </sequence></attribute>\n",
    "  <attribute id=\"0x0009\"><sequence><sequence>\n",
    "    <uuid value=\"0x1101\"/>\n",
    "    <uint16 value=\"0x0102\"/>\n",
    "  </sequence></sequence></attribute>\n",
    "  <attribute id=\"0x0100\"><text value=\"Android Auto\"/></attribute>\n",
    "</record>"
);

pub const BT_MSG_WIFI_START_REQUEST: u16 = 1;
pub const BT_MSG_WIFI_INFO_REQUEST: u16 = 2;
pub const BT_MSG_WIFI_INFO_RESPONSE: u16 = 3;
pub const BT_MSG_WIFI_CONNECT_STATUS: u16 = 6;
pub const BT_MSG_WIFI_START_RESPONSE: u16 = 7;

pub const SECURITY_OPEN: i32 = 1;
pub const SECURITY_WPA2_PERSONAL: i32 = 8;
pub const AP_TYPE_DYNAMIC: i32 = 1;

const MAX_RFCOMM_FRAME_LEN: usize = 65_535;

// ── Wireless AA RFCOMM Protobuf Messages ─────────────────────────────────────

#[derive(Clone, PartialEq, prost::Message)]
pub struct WifiStartRequest {
    #[prost(string, required, tag = "1")]
    pub ip_address: String,
    #[prost(int32, required, tag = "2")]
    pub port: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct WifiInfoRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct WifiInfoResponse {
    #[prost(string, required, tag = "1")]
    pub ssid: String,
    #[prost(string, required, tag = "2")]
    pub key: String,
    #[prost(string, required, tag = "3")]
    pub bssid: String,
    #[prost(int32, required, tag = "4")]
    pub security_mode: i32,
    #[prost(int32, required, tag = "5")]
    pub access_point_type: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct WifiConnectStatus {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct WifiStartResponse {
    #[prost(string, optional, tag = "1")]
    pub ip_address: Option<String>,
    #[prost(int32, optional, tag = "2")]
    pub port: Option<i32>,
    #[prost(int32, required, tag = "3")]
    pub status: i32,
}

// ── RFCOMM Wire Framing ([len: u16 BE][msg_id: u16 BE][protobuf]) ────────────

pub fn encode_rfcomm_frame<M: prost::Message>(msg_id: u16, msg: &M) -> Vec<u8> {
    let payload = msg.encode_to_vec();
    encode_raw_rfcomm_frame(msg_id, &payload)
}

pub fn encode_raw_rfcomm_frame(msg_id: u16, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).unwrap_or(u16::MAX);
    let body = &payload[..usize::from(len)];
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&msg_id.to_be_bytes());
    out.extend_from_slice(body);
    out
}

#[derive(Default)]
pub struct RfcommDeframer {
    buf: Vec<u8>,
}

impl RfcommDeframer {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_frame(&mut self) -> Result<Option<(u16, Vec<u8>)>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u16::from_be_bytes([self.buf[0], self.buf[1]]) as usize;
        if len > MAX_RFCOMM_FRAME_LEN {
            return Err(anyhow!("oversized RFCOMM frame length {len}"));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let msg_id = u16::from_be_bytes([self.buf[2], self.buf[3]]);
        let payload = self.buf[4..4 + len].to_vec();
        self.buf.drain(..4 + len);
        Ok(Some((msg_id, payload)))
    }
}

// ── Live Hostapd Credentials & Uppercase MAC Formatting ──────────────────────

pub fn parse_hostapd_wifi(raw: &str) -> (String, String) {
    let mut ssid = "OPi-CP2AA".to_string();
    let mut pass = "88888888".to_string();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "ssid" if !v.trim().is_empty() => ssid = v.trim().to_string(),
                "wpa_passphrase" => pass = v.trim().to_string(),
                _ => {}
            }
        }
    }
    (ssid, pass)
}

pub fn read_hostapd_wifi(path: &Path) -> (String, String) {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_hostapd_wifi(&raw),
        Err(_) => ("OPi-CP2AA".to_string(), "88888888".to_string()),
    }
}

pub fn format_bssid_upper(raw_mac: &str) -> Option<String> {
    let hex_only: String = raw_mac
        .trim()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    if hex_only.len() != 12 {
        return None;
    }
    let upper = hex_only.to_ascii_uppercase();
    let mut out = String::with_capacity(17);
    for (idx, chunk) in upper.as_bytes().chunks_exact(2).enumerate() {
        if idx > 0 {
            out.push(':');
        }
        out.push(chunk[0] as char);
        out.push(chunk[1] as char);
    }
    Some(out)
}

pub fn read_wlan_bssid(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| format_bssid_upper(&s))
        .unwrap_or_else(|| "02:00:00:00:00:01".to_string())
}

// ── Sans-IO Android Auto Wireless Handshake & HFP AG AT Responder ────────────

pub struct AaWirelessBtSession {
    board_ip: String,
    aa_port: u16,
    hostapd_path: PathBuf,
    wlan_mac_path: PathBuf,
}

impl Default for AaWirelessBtSession {
    fn default() -> Self {
        Self {
            board_ip: DEFAULT_BOARD_IP.to_string(),
            aa_port: DEFAULT_WIRELESS_AA_PORT,
            hostapd_path: PathBuf::from(DEFAULT_HOSTAPD_CONF),
            wlan_mac_path: PathBuf::from(DEFAULT_WLAN_MAC_PATH),
        }
    }
}

impl AaWirelessBtSession {
    pub fn with_paths(
        board_ip: impl Into<String>,
        aa_port: u16,
        hostapd_path: impl Into<PathBuf>,
        wlan_mac_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            board_ip: board_ip.into(),
            aa_port,
            hostapd_path: hostapd_path.into(),
            wlan_mac_path: wlan_mac_path.into(),
        }
    }

    pub fn initial_packet(&self) -> Vec<u8> {
        let req = WifiStartRequest {
            ip_address: self.board_ip.clone(),
            port: i32::from(self.aa_port),
        };
        encode_rfcomm_frame(BT_MSG_WIFI_START_REQUEST, &req)
    }

    pub fn on_frame(
        &mut self,
        msg_id: u16,
        payload: &[u8],
    ) -> Result<(Option<&'static str>, Option<Vec<u8>>)> {
        match msg_id {
            BT_MSG_WIFI_START_RESPONSE => {
                let rsp = WifiStartResponse::decode(payload)?;
                tracing::info!(
                    status = rsp.status,
                    ip = ?rsp.ip_address,
                    port = ?rsp.port,
                    "bt: AA phone WifiStartResponse"
                );
                let stage = if rsp.status == 0 {
                    Some("wifi_start_acked")
                } else {
                    Some("wifi_start_rejected")
                };
                Ok((stage, None))
            }
            BT_MSG_WIFI_INFO_REQUEST => {
                let _ = WifiInfoRequest::decode(payload)?;
                let (ssid, key) = read_hostapd_wifi(&self.hostapd_path);
                let bssid = read_wlan_bssid(&self.wlan_mac_path);
                let security_mode = if key.is_empty() {
                    SECURITY_OPEN
                } else {
                    SECURITY_WPA2_PERSONAL
                };
                let rsp = WifiInfoResponse {
                    ssid: ssid.clone(),
                    key,
                    bssid: bssid.clone(),
                    security_mode,
                    access_point_type: AP_TYPE_DYNAMIC,
                };
                tracing::info!(
                    %ssid,
                    %bssid,
                    security_mode,
                    "bt: sending WifiInfoResponse for AA wireless"
                );
                Ok((
                    Some("wifi_info_sent"),
                    Some(encode_rfcomm_frame(BT_MSG_WIFI_INFO_RESPONSE, &rsp)),
                ))
            }
            BT_MSG_WIFI_CONNECT_STATUS => {
                let st = WifiConnectStatus::decode(payload)?;
                tracing::info!(
                    status = st.status,
                    "bt: AA phone WifiConnectStatus (handing off to TCP :5288)"
                );
                let stage = if st.status == 0 {
                    Some("wifi_connecting_5288")
                } else {
                    Some("wifi_connect_failed")
                };
                Ok((stage, None))
            }
            other => {
                tracing::debug!(
                    msg_id = other,
                    len = payload.len(),
                    "bt: ignoring unknown AA RFCOMM message"
                );
                Ok((None, None))
            }
        }
    }
}

pub fn run_aa_rfcomm_loop<S: Read + Write>(
    stream: &mut S,
    session: &mut AaWirelessBtSession,
    should_stop: &dyn Fn() -> bool,
    on_stage: &mut dyn FnMut(&str),
) -> Result<()> {
    run_aa_rfcomm_loop_with_retrigger(stream, session, should_stop, &|| false, on_stage)
}

pub fn run_aa_rfcomm_loop_with_retrigger<S: Read + Write>(
    stream: &mut S,
    session: &mut AaWirelessBtSession,
    should_stop: &dyn Fn() -> bool,
    should_retrigger: &dyn Fn() -> bool,
    on_stage: &mut dyn FnMut(&str),
) -> Result<()> {
    run_aa_rfcomm_loop_with_options(
        stream,
        session,
        true,
        should_stop,
        should_retrigger,
        on_stage,
    )
}

pub fn run_aa_rfcomm_loop_with_options<S: Read + Write>(
    stream: &mut S,
    session: &mut AaWirelessBtSession,
    send_initial: bool,
    should_stop: &dyn Fn() -> bool,
    should_retrigger: &dyn Fn() -> bool,
    on_stage: &mut dyn FnMut(&str),
) -> Result<()> {
    if send_initial {
        let init = session.initial_packet();
        stream.write_all(&init)?;
        stream.flush()?;
        tracing::info!(
            ip = %session.board_ip,
            port = session.aa_port,
            "bt: AA RFCOMM WifiStartRequest sent"
        );
        on_stage("wifi_start_sent");
    }

    let mut deframer = RfcommDeframer::default();
    let mut buf = [0u8; 4096];
    while !should_stop() {
        if should_retrigger() {
            let pkt = session.initial_packet();
            stream.write_all(&pkt)?;
            stream.flush()?;
            tracing::info!(
                ip = %session.board_ip,
                port = session.aa_port,
                "bt: Stage 1 AA reconnect — re-sent WifiStartRequest on open RFCOMM"
            );
            on_stage("wifi_start_resent");
        }
        let n = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        deframer.push(&buf[..n]);
        while let Some((msg_id, payload)) = deframer.next_frame()? {
            let (stage, reply) = session.on_frame(msg_id, &payload)?;
            if let Some(s) = stage {
                on_stage(s);
            }
            if let Some(wire) = reply {
                stream.write_all(&wire)?;
                stream.flush()?;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HfpSlcStage {
    WaitBrsfOk,
    WaitBacOk,
    WaitCindSpecOk,
    WaitCindReadOk,
    WaitCmerOk,
    WaitChldOk,
    WaitVgsOk,
    WaitVgmOk,
    WaitNrecOk,
    Ready,
}

/// Sans-IO Bluetooth HFP Hands-Free (Car Unit, `0x111E`) Service Level Connection client.
pub struct HfpHfClient {
    buf: Vec<u8>,
    stage: HfpSlcStage,
    ag_features: u32,
    three_way: bool,
    selected_codec: u8,
}

impl Default for HfpHfClient {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            stage: HfpSlcStage::WaitBrsfOk,
            ag_features: 0,
            three_way: false,
            selected_codec: 1,
        }
    }
}

impl HfpHfClient {
    pub fn initial_command(&self) -> &'static [u8] {
        // Bit 4 (16): Remote volume control
        // Bit 5 (32): Enhanced call status
        // Bit 7 (128): Codec negotiation (CVSD=1, mSBC=2)
        b"AT+BRSF=176\r"
    }

    pub fn is_ready(&self) -> bool {
        matches!(
            self.stage,
            HfpSlcStage::WaitVgsOk
                | HfpSlcStage::WaitVgmOk
                | HfpSlcStage::WaitNrecOk
                | HfpSlcStage::Ready
        )
    }

    pub fn three_way(&self) -> bool {
        self.three_way
    }

    pub fn ag_features(&self) -> u32 {
        self.ag_features
    }

    pub fn selected_codec(&self) -> u8 {
        self.selected_codec
    }

    /// Feed incoming AT result/unsolicited bytes from the Phone Audio Gateway.
    /// Returns `(bytes_to_write, just_established_slc)`.
    pub fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, bool) {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut established = false;

        while let Some(pos) = self.buf.iter().position(|&b| b == b'\r' || b == b'\n') {
            let raw = self.buf.drain(..=pos).collect::<Vec<u8>>();
            let line = String::from_utf8_lossy(&raw).trim().to_string();
            if line.is_empty() {
                continue;
            }
            let upper = line.to_ascii_uppercase();
            if let Some(rest) = upper.strip_prefix("+BRSF:") {
                if let Ok(mask) = rest.trim().parse::<u32>() {
                    self.ag_features = mask;
                    self.three_way = (mask & 1) != 0;
                    tracing::info!(ag_features = mask, "bt: HFP AG +BRSF features");
                }
            } else if let Some(rest) = line
                .strip_prefix("+BCS:")
                .or_else(|| line.strip_prefix("+bcs:"))
            {
                let id_str = rest.trim();
                match id_str.parse::<u8>() {
                    Ok(id @ (1 | 2)) => {
                        self.selected_codec = id;
                        tracing::info!(codec_id = id, "bt: HFP codec negotiation AT+BCS");
                        out.extend_from_slice(format!("AT+BCS={id}\r").as_bytes());
                    }
                    _ => {
                        tracing::warn!(
                            codec_id = id_str,
                            "bt: HFP unsupported +BCS codec; re-advertising AT+BAC=1,2"
                        );
                        out.extend_from_slice(b"AT+BAC=1,2\r");
                    }
                }
            } else if upper == "RING" {
                tracing::info!("bt: HFP incoming call ring");
            } else if upper.starts_with("+VGS:")
                || upper.starts_with("+VGM:")
                || upper.starts_with("+BSIR:")
                || upper.starts_with("+CIEV:")
                || upper.starts_with("+CLIP:")
                || upper.starts_with("+CCWA:")
                || (upper.starts_with("+CIND:") && self.stage != HfpSlcStage::WaitCindSpecOk)
            {
                tracing::info!(line = %line, "bt: HFP AG event");
            } else if upper.starts_with("AT+") {
                out.extend_from_slice(b"\r\nOK\r\n");
            } else if upper == "OK" {
                match self.stage {
                    HfpSlcStage::WaitBrsfOk => {
                        if (self.ag_features & (1 << 9)) != 0 {
                            self.stage = HfpSlcStage::WaitBacOk;
                            out.extend_from_slice(b"AT+BAC=1,2\r");
                        } else {
                            self.stage = HfpSlcStage::WaitCindSpecOk;
                            out.extend_from_slice(b"AT+CIND=?\r");
                        }
                    }
                    HfpSlcStage::WaitBacOk => {
                        self.stage = HfpSlcStage::WaitCindSpecOk;
                        out.extend_from_slice(b"AT+CIND=?\r");
                    }
                    HfpSlcStage::WaitCindSpecOk => {
                        self.stage = HfpSlcStage::WaitCindReadOk;
                        out.extend_from_slice(b"AT+CIND?\r");
                    }
                    HfpSlcStage::WaitCindReadOk => {
                        self.stage = HfpSlcStage::WaitCmerOk;
                        out.extend_from_slice(b"AT+CMER=3,0,0,1\r");
                    }
                    HfpSlcStage::WaitCmerOk => {
                        if self.three_way {
                            self.stage = HfpSlcStage::WaitChldOk;
                            out.extend_from_slice(b"AT+CHLD=?\r");
                        } else {
                            self.stage = HfpSlcStage::WaitVgsOk;
                            established = true;
                            out.extend_from_slice(b"AT+VGS=15\r");
                        }
                    }
                    HfpSlcStage::WaitChldOk => {
                        self.stage = HfpSlcStage::WaitVgsOk;
                        established = true;
                        out.extend_from_slice(b"AT+VGS=15\r");
                    }
                    HfpSlcStage::WaitVgsOk => {
                        self.stage = HfpSlcStage::WaitVgmOk;
                        out.extend_from_slice(b"AT+VGM=15\r");
                    }
                    HfpSlcStage::WaitVgmOk => {
                        self.stage = HfpSlcStage::WaitNrecOk;
                        out.extend_from_slice(b"AT+NREC=0\r");
                    }
                    HfpSlcStage::WaitNrecOk | HfpSlcStage::Ready => {
                        self.stage = HfpSlcStage::Ready;
                    }
                }
            } else if upper == "ERROR" || upper.starts_with("+CME ERROR") {
                tracing::info!(stage = ?self.stage, line = %line, "bt: HFP AG error");
                match self.stage {
                    HfpSlcStage::WaitChldOk => {
                        self.stage = HfpSlcStage::WaitVgsOk;
                        established = true;
                        out.extend_from_slice(b"AT+VGS=15\r");
                    }
                    HfpSlcStage::WaitVgsOk => {
                        self.stage = HfpSlcStage::WaitVgmOk;
                        out.extend_from_slice(b"AT+VGM=15\r");
                    }
                    HfpSlcStage::WaitVgmOk => {
                        self.stage = HfpSlcStage::WaitNrecOk;
                        out.extend_from_slice(b"AT+NREC=0\r");
                    }
                    HfpSlcStage::WaitNrecOk => {
                        self.stage = HfpSlcStage::Ready;
                    }
                    _ => {}
                }
            }
        }

        (out, established)
    }
}

/// Returns true only when AA TLS identity certificates are installed so BT RFCOMM
/// Wi-Fi handover and outbound `ConnectProfile` attempts do not steer phones onto `:5288` prematurely.
pub fn aa_wireless_certs_ready(status: &AaStatus) -> bool {
    status.cert_installed
}

#[derive(Debug, Clone)]
struct BackoffEntry {
    failures: u32,
    next_try_at: Instant,
}

/// Per-device backoff for `ConnectProfile` (`30s..300s`), BT PAN `NAP` (`5s..15s`), and
/// scheduled car-restart HFP reconnects (`[3, 3, 4, 5, 5, 8, 10, 15, 20, 30]s`).
#[derive(Debug)]
pub struct ConnectBackoffTracker {
    base: Duration,
    max: Duration,
    schedule_secs: Option<&'static [u64]>,
    per_device: HashMap<String, BackoffEntry>,
}

impl Default for ConnectBackoffTracker {
    fn default() -> Self {
        Self::with_limits(BT_CONNECT_BASE_INTERVAL, BT_CONNECT_MAX_BACKOFF)
    }
}

impl ConnectBackoffTracker {
    pub fn with_limits(base: Duration, max: Duration) -> Self {
        Self {
            base,
            max,
            schedule_secs: None,
            per_device: HashMap::new(),
        }
    }

    pub fn with_schedule(schedule_secs: &'static [u64]) -> Self {
        let base = schedule_secs
            .first()
            .copied()
            .map(Duration::from_secs)
            .unwrap_or(BT_HFP_OFFLINE_BASE_INTERVAL);
        let max = schedule_secs
            .last()
            .copied()
            .map(Duration::from_secs)
            .unwrap_or(BT_HFP_OFFLINE_MAX_BACKOFF);
        Self {
            base,
            max,
            schedule_secs: Some(schedule_secs),
            per_device: HashMap::new(),
        }
    }

    pub fn should_try(&self, device_path: &str, now: Instant) -> bool {
        self.per_device
            .get(device_path)
            .is_none_or(|e| now >= e.next_try_at)
    }

    pub fn next_due_after(&self, now: Instant) -> Option<Duration> {
        self.next_due_after_filtered(now, |_, _| true)
    }

    pub fn next_due_after_filtered(
        &self,
        now: Instant,
        mut predicate: impl FnMut(&str, u32) -> bool,
    ) -> Option<Duration> {
        self.per_device
            .iter()
            .filter(|(dev, e)| predicate(dev.as_str(), e.failures))
            .filter_map(|(_, e)| e.next_try_at.checked_duration_since(now))
            .min()
    }

    pub fn reset_at_least_failures(&mut self, min_failures: u32) -> bool {
        let before = self.per_device.len();
        self.per_device.retain(|_, e| e.failures < min_failures);
        self.per_device.len() != before
    }

    pub fn failure_count(&self, device_path: &str) -> u32 {
        self.per_device.get(device_path).map_or(0, |e| e.failures)
    }

    pub fn reset_device(&mut self, device_path: &str) {
        self.per_device.remove(device_path);
    }

    pub fn record_success(&mut self, device_path: &str, now: Instant) {
        self.per_device.insert(
            device_path.to_string(),
            BackoffEntry {
                failures: 0,
                next_try_at: now + self.base,
            },
        );
    }

    pub fn record_failure(&mut self, device_path: &str, now: Instant) -> Duration {
        let failures = self
            .per_device
            .get(device_path)
            .map_or(1, |e| e.failures.saturating_add(1));
        let delay = if let Some(sched) = self.schedule_secs {
            if sched.is_empty() {
                self.base
            } else {
                let idx = ((failures - 1) as usize).min(sched.len() - 1);
                Duration::from_secs(sched[idx])
            }
        } else {
            let shift = (failures - 1).min(4);
            self.base.saturating_mul(1u32 << shift).min(self.max)
        };
        self.per_device.insert(
            device_path.to_string(),
            BackoffEntry {
                failures,
                next_try_at: now + delay,
            },
        );
        delay
    }

    pub fn clear(&mut self) {
        self.per_device.clear();
    }
}

pub fn should_try_connected_hfp(
    hfp_active: bool,
    dev_connected: bool,
    has_hfp_ag: bool,
    connected_for: Option<Duration>,
) -> bool {
    !hfp_active
        && dev_connected
        && has_hfp_ag
        && connected_for.is_some_and(|d| d >= BT_HFP_CONNECTED_SETTLE)
}

#[allow(clippy::too_many_arguments)]
pub fn should_try_connected_nap(
    pan_iface_present: bool,
    dev_connected: bool,
    has_nap_service: bool,
    aa_handover_active: bool,
    aa_streaming: bool,
    nap_failures: u32,
    force_retry: bool,
    connected_for: Option<Duration>,
) -> bool {
    !pan_iface_present
        && dev_connected
        && !aa_handover_active
        && has_nap_service
        && (force_retry
            || (connected_for.is_some_and(|d| d >= BT_NAP_CONNECTED_SETTLE)
                && (!aa_streaming || nap_failures < BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING)))
}

pub fn sync_nap_backoff_on_aa_streaming(
    was_streaming: bool,
    aa_streaming: bool,
    nap_backoff: &mut ConnectBackoffTracker,
) -> bool {
    was_streaming
        && !aa_streaming
        && nap_backoff.reset_at_least_failures(BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING)
}

pub fn consume_pan_retry_request(
    flag: &AtomicBool,
    nap_backoff: &mut ConnectBackoffTracker,
    last_manual_pan_retry_at: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if !flag.swap(false, Ordering::AcqRel) {
        return false;
    }
    if last_manual_pan_retry_at
        .is_some_and(|prev| now.saturating_duration_since(prev) < BT_PAN_RETRY_DEBOUNCE)
    {
        tracing::debug!("bt: ignoring duplicate manual BT PAN retry within 1s debounce");
        return false;
    }
    *last_manual_pan_retry_at = Some(now);
    nap_backoff.clear();
    true
}

pub fn consume_aa_reconnect_request(flag: &AtomicBool) -> bool {
    flag.swap(false, Ordering::AcqRel)
}

pub fn trigger_aa_rfcomm_retriggers(retriggers: &HashMap<String, Arc<AtomicBool>>) -> usize {
    let mut count = 0;
    for (key, flag) in retriggers {
        if key.starts_with("aa:") {
            flag.store(true, Ordering::Release);
            count += 1;
        }
    }
    count
}

pub fn trigger_all_rfcomm_disconnects(disconnects: &HashMap<String, Arc<AtomicBool>>) -> usize {
    let mut count = 0;
    for flag in disconnects.values() {
        flag.store(true, Ordering::Relaxed);
        count += 1;
    }
    count
}

pub fn reconcile_nap_stability(
    pan_iface_present: bool,
    nap_pending_verify: &mut HashMap<String, Instant>,
    nap_backoff: &mut ConnectBackoffTracker,
    now: Instant,
) -> Vec<(String, Duration, u32)> {
    if pan_iface_present {
        let matured: Vec<String> = nap_pending_verify
            .iter()
            .filter(|(_, connected_at)| {
                now.saturating_duration_since(**connected_at) >= BT_NAP_FLAP_WINDOW
            })
            .map(|(dev_path, _)| dev_path.clone())
            .collect();
        for dev_path in matured {
            nap_backoff.record_success(&dev_path, now);
            nap_pending_verify.remove(&dev_path);
        }
        return Vec::new();
    }
    let dropped: Vec<(String, Instant)> = nap_pending_verify.drain().collect();
    let mut flapped = Vec::new();
    for (dev_path, connected_at) in dropped {
        if now.saturating_duration_since(connected_at) < BT_NAP_FLAP_WINDOW {
            let wait = nap_backoff.record_failure(&dev_path, now);
            let attempt = nap_backoff.failure_count(&dev_path);
            flapped.push((dev_path, wait, attempt));
        }
    }
    flapped
}

pub fn is_invalid_args_dbus_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("invalidarguments")
        || lower.contains("invalid arguments")
        || lower.contains("invalid args")
}

pub fn should_fallback_to_hfp_hf_uuid(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("notavailable")
        || lower.contains("not available")
        || lower.contains("doesnotexist")
        || lower.contains("does not exist")
        || is_invalid_args_dbus_error(err)
}

fn contains_addr_not_avail(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("cannot assign requested address")
        || low.contains("eaddrnotavail")
        || low.contains("(99)")
}

pub fn format_bt_pan_last_error_with_journal(err_str: &str, bt_journal: Option<&str>) -> String {
    if contains_addr_not_avail(err_str) || bt_journal.is_some_and(contains_addr_not_avail) {
        "Local BT BNEP MAC invalid (Cannot assign requested address / EADDRNOTAVAIL 99; check unicast hci0 BD_ADDR)"
            .to_string()
    } else if err_str.contains("Input/output error") {
        "Input/output error (enable Bluetooth Tethering + OPi-CP2AA Internet access on phone)"
            .to_string()
    } else {
        err_str.to_string()
    }
}

pub fn format_bt_pan_last_error(err_str: &str) -> String {
    format_bt_pan_last_error_with_journal(err_str, None)
}

pub fn extract_bluetooth_pan_journal_lines(raw: &str) -> String {
    let matches: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|line| {
            let low = line.to_ascii_lowercase();
            low.contains("bnep") || low.contains("network") || low.contains("pan")
        })
        .collect();
    if matches.is_empty() {
        return "<none>".to_string();
    }
    let start = matches.len().saturating_sub(6);
    matches[start..].join(" | ")
}

pub fn sync_hfp_offline_backoff_with_link(
    hfp_offline_backoff: &mut ConnectBackoffTracker,
    hfp_up: bool,
    aa_busy: bool,
) -> bool {
    if hfp_up || aa_busy {
        hfp_offline_backoff.clear();
        true
    } else {
        false
    }
}

pub fn should_try_offline_hfp(
    certs_ready: bool,
    aa_busy: bool,
    hfp_active: bool,
    any_connected: bool,
    dev_connected: bool,
    has_hfp_ag: bool,
) -> bool {
    certs_ready && !aa_busy && !hfp_active && !any_connected && !dev_connected && has_hfp_ag
}

fn iface_is_link_up(dir: &Path) -> bool {
    let oper = std::fs::read_to_string(dir.join("operstate"))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let carrier = std::fs::read_to_string(dir.join("carrier"))
        .unwrap_or_default()
        .trim()
        .to_string();
    oper != "down" && (carrier == "1" || oper == "up")
}

fn is_bt_pan_sysfs_iface(sys_class_net: &Path, name: &str) -> bool {
    if name.starts_with("bnep") {
        return true;
    }
    std::fs::read_to_string(sys_class_net.join(name).join("uevent"))
        .map(|s| s.lines().any(|line| line.trim() == "DEVTYPE=bluetooth"))
        .unwrap_or(false)
}

/// Detect whether any BlueZ PAN `bnep*` (or udev-renamed `DEVTYPE=bluetooth`, or bridged `br-pan`)
/// interface exists and has link/up state in `sys_class_net`.
pub fn detect_bt_pan_iface(sys_class_net: &Path) -> Option<String> {
    let Ok(entries) = std::fs::read_dir(sys_class_net) else {
        return None;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| is_bt_pan_sysfs_iface(sys_class_net, n))
        .collect();
    names.sort();
    for name in &names {
        let dir = sys_class_net.join(name);
        if let Ok(target) = std::fs::read_link(dir.join("master")) {
            let is_br_pan = target.file_name().is_some_and(|f| f == "br-pan")
                || target.to_string_lossy().ends_with("/br-pan");
            if is_br_pan && iface_is_link_up(&sys_class_net.join("br-pan")) {
                return Some("br-pan".to_string());
            }
        }
    }
    names
        .into_iter()
        .find(|name| iface_is_link_up(&sys_class_net.join(name)))
}

// ── Linux BlueZ D-Bus Coordinator & Poll-Based RFCOMM Workers ────────────────

#[allow(clippy::too_many_arguments)]
pub fn spawn_bt_wireless(
    status: Arc<Mutex<AaStatus>>,
    streaming: Arc<AtomicBool>,
    session_connected: Arc<AtomicBool>,
    last_aa_rx_ms: Arc<AtomicU64>,
    pan_retry_requested: Arc<AtomicBool>,
    aa_reconnect_requested: Arc<AtomicBool>,
    audio_ring: AudioRing,
    #[cfg(target_os = "linux")] bt_notify: Arc<tokio::sync::Notify>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(target_os = "linux")]
    {
        linux::spawn_bluez_worker(
            status,
            streaming,
            session_connected,
            last_aa_rx_ms,
            pan_retry_requested,
            aa_reconnect_requested,
            audio_ring,
            bt_notify,
            stop,
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            status,
            streaming,
            session_connected,
            last_aa_rx_ms,
            pan_retry_requested,
            aa_reconnect_requested,
            audio_ring,
            stop,
        );
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::HashMap;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    use zbus::interface;
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    const AGENT_PATH: &str = "/org/cp2aa/agent";
    const AA_PROFILE_PATH: &str = "/org/cp2aa/profile/aa";
    const HFP_PROFILE_PATH: &str = "/org/cp2aa/profile/hfp";

    type HfpCodecs = Arc<Mutex<HashMap<String, u8>>>;

    #[derive(Clone)]
    struct BluezShared {
        conn: zbus::Connection,
        status: Arc<Mutex<AaStatus>>,
        stop: Arc<AtomicBool>,
        aa_active: Arc<AtomicBool>,
        hfp_active: Arc<AtomicBool>,
        hfp_gen: Arc<AtomicU64>,
        hfp_codecs: HfpCodecs,
        session_connected: Arc<AtomicBool>,
        last_aa_rx_ms: Arc<AtomicU64>,
        pan_retry_requested: Arc<AtomicBool>,
        aa_reconnect_requested: Arc<AtomicBool>,
        bt_notify: Arc<tokio::sync::Notify>,
        disconnects: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
        aa_retriggers: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    }

    impl BluezShared {
        fn disconnect_flag(&self, key: &str) -> Arc<AtomicBool> {
            let flag = Arc::new(AtomicBool::new(false));
            let mut map = self.disconnects.lock().unwrap();
            if let Some(prev) = map.insert(key.to_string(), flag.clone()) {
                prev.store(true, Ordering::Relaxed);
            }
            flag
        }

        fn clear_disconnect(&self, key: &str) {
            self.disconnects.lock().unwrap().remove(key);
        }

        fn retrigger_flag(&self, key: &str) -> Arc<AtomicBool> {
            let flag = Arc::new(AtomicBool::new(false));
            self.aa_retriggers
                .lock()
                .unwrap()
                .insert(key.to_string(), flag.clone());
            flag
        }

        fn clear_retrigger(&self, key: &str) {
            self.aa_retriggers.lock().unwrap().remove(key);
        }

        fn trust_device_async(&self, device_path: String) {
            let conn = self.conn.clone();
            tokio::spawn(async move {
                let _ = set_dbus_prop(
                    &conn,
                    "org.bluez",
                    &device_path,
                    "org.bluez.Device1",
                    "Trusted",
                    Value::from(true),
                )
                .await;
            });
        }
    }

    struct Agent1 {
        shared: BluezShared,
    }

    #[interface(name = "org.bluez.Agent1")]
    impl Agent1 {
        #[zbus(name = "Release")]
        async fn release(&self) {}

        #[zbus(name = "RequestPinCode")]
        async fn request_pin_code(&self, device: ObjectPath<'_>) -> zbus::fdo::Result<String> {
            tracing::info!(%device, "bt: Agent1 RequestPinCode -> auto-accept 0000");
            self.shared.trust_device_async(device.to_string());
            Ok("0000".to_string())
        }

        #[zbus(name = "DisplayPinCode")]
        async fn display_pin_code(&self, _device: ObjectPath<'_>, _pincode: &str) {}

        #[zbus(name = "RequestPasskey")]
        async fn request_passkey(&self, device: ObjectPath<'_>) -> zbus::fdo::Result<u32> {
            tracing::info!(%device, "bt: Agent1 RequestPasskey -> auto-accept 0");
            self.shared.trust_device_async(device.to_string());
            Ok(0)
        }

        #[zbus(name = "DisplayPasskey")]
        async fn display_passkey(&self, _device: ObjectPath<'_>, _passkey: u32, _entered: u16) {}

        #[zbus(name = "RequestConfirmation")]
        async fn request_confirmation(
            &self,
            device: ObjectPath<'_>,
            passkey: u32,
        ) -> zbus::fdo::Result<()> {
            tracing::info!(%device, passkey, "bt: Agent1 RequestConfirmation -> auto-accept");
            self.shared.trust_device_async(device.to_string());
            Ok(())
        }

        #[zbus(name = "RequestAuthorization")]
        async fn request_authorization(&self, device: ObjectPath<'_>) -> zbus::fdo::Result<()> {
            tracing::info!(%device, "bt: Agent1 RequestAuthorization -> auto-accept");
            self.shared.trust_device_async(device.to_string());
            Ok(())
        }

        #[zbus(name = "AuthorizeService")]
        async fn authorize_service(
            &self,
            device: ObjectPath<'_>,
            uuid: &str,
        ) -> zbus::fdo::Result<()> {
            tracing::info!(%device, uuid, "bt: Agent1 AuthorizeService -> auto-accept");
            self.shared.trust_device_async(device.to_string());
            Ok(())
        }

        #[zbus(name = "Cancel")]
        async fn cancel(&self) {}
    }

    #[derive(Clone, Copy)]
    enum ProfileKind {
        AndroidAuto,
        HfpHf,
    }

    struct Profile1 {
        kind: ProfileKind,
        shared: BluezShared,
    }

    #[interface(name = "org.bluez.Profile1")]
    impl Profile1 {
        #[zbus(name = "Release")]
        async fn release(&self) {}

        #[zbus(name = "NewConnection")]
        async fn new_connection(
            &self,
            device: ObjectPath<'_>,
            fd: zbus::zvariant::OwnedFd,
            _properties: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<()> {
            let dev_path = device.to_string();
            let dev_label = device_mac_from_path(&dev_path).unwrap_or_else(|| dev_path.clone());
            let std_fd: std::os::fd::OwnedFd = fd.into();
            let file = std::fs::File::from(std_fd);
            let shared = self.shared.clone();

            match self.kind {
                ProfileKind::AndroidAuto => {
                    if !aa_wireless_certs_ready(&shared.status.lock().unwrap()) {
                        tracing::warn!(
                            device = %dev_label,
                            "bt: pausing AA Wireless RFCOMM handoff until headunit.crt + headunit.key installed"
                        );
                        shared.status.lock().unwrap().wireless_stage =
                            Some("waiting_for_cert".into());
                        return Err(zbus::fdo::Error::Failed(
                            "AA TLS certificate missing".into(),
                        ));
                    }
                    let key = format!("aa:{dev_path}");
                    let disconn = shared.disconnect_flag(&key);
                    let retrigger = shared.retrigger_flag(&key);
                    let send_initial = should_send_initial_wifi_start(
                        shared.session_connected.load(Ordering::Relaxed),
                        shared.last_aa_rx_ms.load(Ordering::Relaxed),
                        crate::runner::monotonic_ms(),
                    );
                    shared.aa_active.store(true, Ordering::Relaxed);
                    {
                        let mut st = shared.status.lock().unwrap();
                        st.bt_connected_device = Some(dev_label.clone());
                        if send_initial {
                            st.wireless_stage = Some("bt_rfcomm_connected".into());
                        }
                    }
                    if send_initial {
                        tracing::info!(device = %dev_label, "bt: AA Wireless RFCOMM connected");
                    } else {
                        tracing::info!(
                            device = %dev_label,
                            "bt: AA Wireless RFCOMM connected while TCP AA is healthy; parked without preempting"
                        );
                    }
                    let _ = std::thread::Builder::new()
                        .name("cp2aa-bt-aa".into())
                        .spawn(move || {
                            let mut stream = PollFdStream { file };
                            let mut session = AaWirelessBtSession::default();
                            let stop_check = || {
                                shared.stop.load(Ordering::Relaxed)
                                    || disconn.load(Ordering::Relaxed)
                            };
                            let retrigger_check = || retrigger.swap(false, Ordering::AcqRel);
                            let status_ref = shared.status.clone();
                            let res = run_aa_rfcomm_loop_with_options(
                                &mut stream,
                                &mut session,
                                send_initial,
                                &stop_check,
                                &retrigger_check,
                                &mut |stage| {
                                    status_ref.lock().unwrap().wireless_stage =
                                        Some(stage.to_string());
                                },
                            );
                            match res {
                                Ok(()) => {
                                    tracing::info!(device = %dev_label, "bt: AA RFCOMM ended");
                                }
                                Err(e) => {
                                    tracing::info!(device = %dev_label, "bt: AA RFCOMM ended: {e:#}");
                                }
                            }
                            shared.aa_active.store(false, Ordering::Relaxed);
                            shared.clear_retrigger(&key);
                            shared.clear_disconnect(&key);
                            shared.bt_notify.notify_one();
                        });
                }
                ProfileKind::HfpHf => {
                    let key = format!("hfp:{dev_path}");
                    let disconn = shared.disconnect_flag(&key);
                    let gen = shared.hfp_gen.fetch_add(1, Ordering::Relaxed) + 1;
                    shared.hfp_active.store(true, Ordering::Relaxed);
                    tracing::info!(device = %dev_label, "bt: HFP Hands-Free RFCOMM connected");
                    {
                        let mut st = shared.status.lock().unwrap();
                        if st.bt_connected_device.is_none() {
                            st.bt_connected_device = Some(dev_label.clone());
                        }
                    }
                    shared.bt_notify.notify_one();
                    let _ = std::thread::Builder::new()
                        .name("cp2aa-bt-hfp".into())
                        .spawn(move || {
                            let mut stream = PollFdStream { file };
                            let mut hfp = HfpHfClient::default();
                            if let Err(e) = stream
                                .write_all(hfp.initial_command())
                                .and_then(|()| stream.flush())
                            {
                                tracing::info!(
                                    device = %dev_label,
                                    "bt: HFP Hands-Free write AT+BRSF failed: {e}"
                                );
                                if shared.hfp_gen.load(Ordering::Relaxed) == gen {
                                    shared.hfp_active.store(false, Ordering::Relaxed);
                                }
                                shared.clear_disconnect(&key);
                                return;
                            }
                            let mut buf = [0u8; 512];
                            while !shared.stop.load(Ordering::Relaxed)
                                && !disconn.load(Ordering::Relaxed)
                            {
                                match stream.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        let (reply, slc_done) = hfp.feed(&buf[..n]);
                                        // Publish negotiated codec BEFORE sending AT+BCS ACK so the
                                        // deferred SCO accept sees the new codec immediately.
                                        shared
                                            .hfp_codecs
                                            .lock()
                                            .unwrap()
                                            .insert(dev_label.clone(), hfp.selected_codec());
                                        if slc_done {
                                            tracing::info!(
                                                device = %dev_label,
                                                "bt: HFP Hands-Free SLC established"
                                            );
                                        }
                                        if !reply.is_empty()
                                            && (stream.write_all(&reply).is_err()
                                                || stream.flush().is_err())
                                        {
                                            break;
                                        }
                                    }
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if shared.hfp_gen.load(Ordering::Relaxed) == gen {
                                shared.hfp_active.store(false, Ordering::Relaxed);
                            }
                            shared.clear_disconnect(&key);
                        });
                }
            }
            Ok(())
        }

        #[zbus(name = "RequestDisconnection")]
        async fn request_disconnection(&self, device: ObjectPath<'_>) -> zbus::fdo::Result<()> {
            let prefix = match self.kind {
                ProfileKind::AndroidAuto => "aa:",
                ProfileKind::HfpHf => "hfp:",
            };
            let key = format!("{prefix}{device}");
            if let Some(flag) = self.shared.disconnects.lock().unwrap().get(&key) {
                flag.store(true, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    struct PollFdStream {
        file: std::fs::File,
    }

    impl Read for PollFdStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut pfd = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if rc == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            if (pfd.revents & libc::POLLHUP) != 0 && (pfd.revents & libc::POLLIN) == 0 {
                return Ok(0);
            }
            self.file.read(buf)
        }
    }

    impl Write for PollFdStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.file.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    fn device_mac_from_path(path: &str) -> Option<String> {
        let tail = path.rsplit('/').next()?;
        let raw = tail.strip_prefix("dev_")?;
        format_bssid_upper(raw)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_bluez_worker(
        status: Arc<Mutex<AaStatus>>,
        streaming: Arc<AtomicBool>,
        session_connected: Arc<AtomicBool>,
        last_aa_rx_ms: Arc<AtomicU64>,
        pan_retry_requested: Arc<AtomicBool>,
        aa_reconnect_requested: Arc<AtomicBool>,
        audio_ring: AudioRing,
        bt_notify: Arc<tokio::sync::Notify>,
        stop: Arc<AtomicBool>,
    ) {
        let hfp_codecs: HfpCodecs = Arc::new(Mutex::new(HashMap::new()));
        let sco_ring = audio_ring.clone();
        let sco_stop = stop.clone();
        let sco_codecs = hfp_codecs.clone();
        let _ = std::thread::Builder::new()
            .name("cp2aa-bt-sco".into())
            .spawn(move || run_sco_audio_bridge(sco_ring, sco_stop, sco_codecs));

        let _ = std::thread::Builder::new()
            .name("cp2aa-aa-bt".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    tracing::warn!("bt: cannot create tokio runtime for BlueZ worker");
                    return;
                };
                rt.block_on(async move {
                    while !stop.load(Ordering::Relaxed) {
                        if let Err(e) = run_bluez_session(
                            status.clone(),
                            streaming.clone(),
                            session_connected.clone(),
                            last_aa_rx_ms.clone(),
                            pan_retry_requested.clone(),
                            aa_reconnect_requested.clone(),
                            bt_notify.clone(),
                            hfp_codecs.clone(),
                            stop.clone(),
                        )
                        .await
                        {
                            tracing::debug!("bt: BlueZ unavailable / disconnected ({e:#})");
                        }
                        {
                            let mut st = status.lock().unwrap();
                            st.bt_ready = false;
                            st.bt_pan_connected = false;
                            st.bt_pan_iface = None;
                        }
                        for _ in 0..8 {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                });
            });
    }

    #[repr(C)]
    struct SockaddrSco {
        sco_family: libc::sa_family_t,
        sco_bdaddr: [u8; 6],
    }

    #[repr(C)]
    struct BtVoice {
        setting: u16,
    }

    #[repr(C)]
    struct ScoOptions {
        mtu: u16,
    }

    struct FdGuard(libc::c_int);

    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }

    static SCO_CALL_ACTIVE: AtomicBool = AtomicBool::new(false);

    struct CallActiveGuard(AudioRing);

    impl Drop for CallActiveGuard {
        fn drop(&mut self) {
            SCO_CALL_ACTIVE.store(false, Ordering::Relaxed);
            self.0.set_call_active(false);
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MsbcTransportMode {
        TransparentMsbc,
        ControllerPcm16k { swap_bytes: bool },
    }

    /// Classify a 240-byte (7.5 ms @ 16 kHz mono S16) SCO packet as valid
    /// controller-decoded 16 kHz linear PCM when a controller ignores
    /// BT_VOICE=0x0003 transparent mode. Rejects silence, clipped `ff7f`
    /// saturation, and non-240-byte packets. Returns `Some(swap_bytes)`.
    pub(super) fn classify_controller_pcm16k_packet(
        pkt: &[u8],
        be_pk: u16,
        le_pk: u16,
        be_diff: u32,
        le_diff: u32,
        clipped: usize,
    ) -> Option<bool> {
        if pkt.len() != 240 || clipped >= 20 {
            return None;
        }
        if le_pk > 32 && le_pk < 32_700 && le_diff > 0 && le_diff.saturating_mul(2) < be_diff {
            return Some(false);
        }
        if be_pk > 32 && be_pk < 32_700 && be_diff > 0 && be_diff.saturating_mul(2) < le_diff {
            return Some(true);
        }
        None
    }

    /// Repacketizes continuous 60-byte H2-framed mSBC encoder output into exact controller
    /// SCO packet sizes (e.g. `72` bytes for Realtek RTL8761BU / TP-Link UB500 USB Alt 3,
    /// `60` bytes for Alt 6, `48`/`24` bytes for Alt 2/1). Every 5 × 72-byte packets = 360 bytes
    /// = 6 exact 60-byte mSBC frames with zero drift or framing corruption.
    #[derive(Default)]
    pub(super) struct MsbcTxPacketizer {
        buf: std::collections::VecDeque<u8>,
    }

    impl MsbcTxPacketizer {
        pub(super) fn push_frame(&mut self, frame: &[u8; 60]) {
            self.buf.extend(frame.iter().copied());
        }

        pub(super) fn len(&self) -> usize {
            self.buf.len()
        }

        pub(super) fn pop_packet(&mut self, pkt_len: usize) -> Option<Vec<u8>> {
            if pkt_len == 0 || self.buf.len() < pkt_len {
                return None;
            }
            Some(self.buf.drain(..pkt_len).collect())
        }

        pub(super) fn clear(&mut self) {
            self.buf.clear();
        }
    }

    fn run_msbc_audio_bridge(
        fd: libc::c_int,
        mtu: usize,
        peer: &str,
        ring: &AudioRing,
        stop: &AtomicBool,
    ) {
        let Some(mut codec) = crate::msbc::Codec::new() else {
            tracing::warn!("bt: cannot allocate mSBC codec");
            return;
        };
        let _call_guard = CallActiveGuard(ring.clone());
        SCO_CALL_ACTIVE.store(true, Ordering::Relaxed);
        ring.clear_call_buffers();
        ring.set_call_active(true);
        tracing::info!(
            peer,
            mtu,
            "bt: mSBC transparent SCO connected; software 16kHz duplex codec"
        );
        let mut deframer = crate::msbc::Deframer::default();
        let mut swapped_deframer = crate::msbc::Deframer::default();
        let mut tx_fifo = MsbcTxPacketizer::default();
        let mut rx_buf = [0u8; 1024];
        let mut pending: Option<(Vec<u8>, usize)> = None;
        let mut tx_pkt_len = 60usize.min(mtu.max(24));
        let mut last_tx_at = Instant::now();
        let mut last_rx_at: Option<Instant> = None;
        let mut mode = MsbcTransportMode::TransparentMsbc;
        let mut rx_pkts = 0u64;
        let mut rx_nonzero_pkts = 0u64;
        let mut rx_clipped_samples = 0u64;
        let mut rx_first_len = 0usize;
        let mut rx_min_len = usize::MAX;
        let mut rx_max_len = 0usize;
        let mut rx_be_peak = 0u16;
        let mut rx_le_peak = 0u16;
        let mut last_be_diff = 0u32;
        let mut last_le_diff = 0u32;
        let mut rx_frames = 0u64;
        let mut rx_invalid = 0u64;
        let mut rx_pcm_pkts = 0u64;
        let mut swapped_h2_hits = 0u64;
        let mut rx_bytes = 0u64;
        let mut tx_pkts = 0u64;
        let mut tx_frames = 0u64;
        let mut tx_bytes = 0u64;
        let mut rx_peak = 0u16;
        let mut tx_peak = 0u16;
        let mut logged_rx = false;
        let mut logged_first_pkt = false;
        let mut logged_first_nonzero = false;
        let mut pcm_candidate_pkts = 0u32;
        let mut pcm_le_votes = 0u32;
        let mut pcm_be_votes = 0u32;
        let queue_tx_packet = |mode: MsbcTransportMode,
                               pkt_len: usize,
                               codec: &mut crate::msbc::Codec,
                               tx_fifo: &mut MsbcTxPacketizer,
                               tx_frames: &mut u64,
                               tx_peak: &mut u16|
         -> Option<Vec<u8>> {
            match mode {
                MsbcTransportMode::TransparentMsbc => {
                    while tx_fifo.len() < pkt_len {
                        let pcm = ring.pull_call_mic_16k();
                        *tx_peak =
                            (*tx_peak).max(pcm.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0));
                        let packet = codec.encode(&pcm)?;
                        tx_fifo.push_frame(&packet);
                        *tx_frames += 1;
                    }
                    tx_fifo.pop_packet(pkt_len)
                }
                MsbcTransportMode::ControllerPcm16k { swap_bytes } => {
                    let pcm = ring.pull_call_mic_16k();
                    *tx_peak =
                        (*tx_peak).max(pcm.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0));
                    let mut bytes = Vec::with_capacity(240);
                    for sample in pcm {
                        let pair = if swap_bytes {
                            sample.to_be_bytes()
                        } else {
                            sample.to_le_bytes()
                        };
                        bytes.extend_from_slice(&pair);
                    }
                    *tx_frames += 1;
                    Some(bytes)
                }
            }
        };
        while !stop.load(Ordering::Relaxed) {
            let tx_interval = match mode {
                // mSBC air stream is 8,000 B/s = 125 us/byte (60 B = 7.5 ms, 72 B = 9.0 ms).
                MsbcTransportMode::TransparentMsbc => {
                    Duration::from_micros((tx_pkt_len as u64).saturating_mul(125))
                }
                MsbcTransportMode::ControllerPcm16k { .. } => Duration::from_micros(7500),
            };
            // Once the controller is delivering RX SCO packets, clock TX strictly 1-for-1 on RX.
            // Only fall back to a timer if RX stalls for >= 60 ms (prevents 9 ms timer racing
            // 9.1 ms USB ISO RX packets and transmitting at 1.9x speed).
            let rx_stalled = last_rx_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(60));
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN | if pending.is_some() { libc::POLLOUT } else { 0 },
                revents: 0,
            };
            let timeout = if rx_stalled {
                tx_interval
                    .saturating_sub(last_tx_at.elapsed())
                    .as_millis()
                    .clamp(1, 10) as i32
            } else {
                20
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let mut rx_triggered_tx = false;
            if pfd.revents & libc::POLLIN != 0 {
                let n = unsafe {
                    libc::recv(
                        fd,
                        rx_buf.as_mut_ptr().cast(),
                        rx_buf.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n == 0 {
                    break;
                }
                if n > 0 {
                    last_rx_at = Some(Instant::now());
                    let rx_len = n as usize;
                    let pkt = &rx_buf[..rx_len];
                    rx_pkts += 1;
                    rx_bytes += rx_len as u64;
                    if rx_pkts == 1 {
                        rx_first_len = rx_len;
                    }
                    rx_min_len = rx_min_len.min(rx_len);
                    rx_max_len = rx_max_len.max(rx_len);
                    let even_pkt = &pkt[..(rx_len & !1)];
                    let clipped = sco_clipped_samples(even_pkt);
                    rx_clipped_samples += clipped as u64;
                    let (be_pk, le_pk, be_diff, le_diff) = pcm_s16_endian_stats(even_pkt);
                    rx_be_peak = rx_be_peak.max(be_pk);
                    rx_le_peak = rx_le_peak.max(le_pk);
                    last_be_diff = be_diff;
                    last_le_diff = le_diff;
                    if !logged_first_pkt {
                        logged_first_pkt = true;
                        tracing::info!(
                            peer,
                            bytes = rx_len,
                            be_peak = be_pk,
                            le_peak = le_pk,
                            be_diff,
                            le_diff,
                            clipped,
                            hex = %sco_hex_preview(pkt, 32),
                            "bt: mSBC first RX packet"
                        );
                    }
                    if be_pk > 0 || le_pk > 0 {
                        rx_nonzero_pkts += 1;
                        if !logged_first_nonzero {
                            logged_first_nonzero = true;
                            tracing::info!(
                                peer,
                                pkt_idx = rx_pkts,
                                bytes = rx_len,
                                be_peak = be_pk,
                                le_peak = le_pk,
                                be_diff,
                                le_diff,
                                clipped,
                                hex = %sco_hex_preview(pkt, 32),
                                "bt: mSBC first non-zero RX packet"
                            );
                        }
                    }
                    match mode {
                        MsbcTransportMode::TransparentMsbc => {
                            if (24..=mtu).contains(&rx_len) && rx_len != tx_pkt_len {
                                tracing::info!(
                                    peer,
                                    prev_tx_pkt_len = tx_pkt_len,
                                    new_tx_pkt_len = rx_len,
                                    "bt: mSBC matching TX SCO packet size to controller RX size"
                                );
                                tx_pkt_len = rx_len;
                            }
                            for packet in deframer.push(pkt) {
                                if let Some(pcm) = codec.decode(&packet) {
                                    rx_frames += 1;
                                    let peak =
                                        pcm.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0);
                                    rx_peak = rx_peak.max(peak);
                                    if peak > 0 && !logged_rx {
                                        logged_rx = true;
                                        tracing::info!(
                                            peer,
                                            peak,
                                            rx_frames,
                                            "bt: mSBC first decoded voice"
                                        );
                                    }
                                    let bytes: Vec<u8> =
                                        pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                                    ring.push_voice_16k_mono_s16le(&bytes);
                                } else {
                                    rx_invalid += 1;
                                }
                            }
                            if rx_frames == 0 {
                                // Check whether a 16-bit byte-swapped view carries H2 mSBC headers.
                                if rx_len >= 2 {
                                    let mut swapped = vec![0u8; even_pkt.len()];
                                    for (dst, src) in
                                        swapped.chunks_exact_mut(2).zip(even_pkt.chunks_exact(2))
                                    {
                                        dst[0] = src[1];
                                        dst[1] = src[0];
                                    }
                                    let hits = swapped_deframer.push(&swapped).len() as u64;
                                    if hits > 0 {
                                        let prev = swapped_h2_hits;
                                        swapped_h2_hits += hits;
                                        if prev == 0 {
                                            tracing::info!(
                                                peer,
                                                pkt_idx = rx_pkts,
                                                hits,
                                                "bt: mSBC detected byte-swapped H2 frames"
                                            );
                                        }
                                    }
                                }
                                if let Some(swap_bytes) = classify_controller_pcm16k_packet(
                                    even_pkt, be_pk, le_pk, be_diff, le_diff, clipped,
                                ) {
                                    pcm_candidate_pkts += 1;
                                    if swap_bytes {
                                        pcm_be_votes += 1;
                                    } else {
                                        pcm_le_votes += 1;
                                    }
                                }
                                if rx_pkts >= 16 && pcm_candidate_pkts >= 6 {
                                    let swap_bytes = pcm_be_votes > pcm_le_votes;
                                    mode = MsbcTransportMode::ControllerPcm16k { swap_bytes };
                                    pending = None;
                                    tx_fifo.clear();
                                    tracing::info!(
                                        peer,
                                        swap_bytes,
                                        pcm_candidate_pkts,
                                        pcm_le_votes,
                                        pcm_be_votes,
                                        be_peak = be_pk,
                                        le_peak = le_pk,
                                        be_diff,
                                        le_diff,
                                        hex = %sco_hex_preview(pkt, 32),
                                        "bt: mSBC controller delivered decoded 16kHz PCM; switching to 16kHz PCM duplex"
                                    );
                                }
                            }
                        }
                        MsbcTransportMode::ControllerPcm16k { swap_bytes } => {
                            if !even_pkt.is_empty() {
                                rx_pcm_pkts += 1;
                                if swap_bytes {
                                    let mut pcm_le = vec![0u8; even_pkt.len()];
                                    for (dst, src) in
                                        pcm_le.chunks_exact_mut(2).zip(even_pkt.chunks_exact(2))
                                    {
                                        dst[0] = src[1];
                                        dst[1] = src[0];
                                    }
                                    rx_peak = rx_peak.max(be_pk);
                                    ring.push_voice_16k_mono_s16le(&pcm_le);
                                } else {
                                    rx_peak = rx_peak.max(le_pk);
                                    ring.push_voice_16k_mono_s16le(even_pkt);
                                }
                                if rx_peak > 0 && !logged_rx {
                                    logged_rx = true;
                                    tracing::info!(
                                        peer,
                                        peak = rx_peak,
                                        rx_pcm_pkts,
                                        swap_bytes,
                                        "bt: mSBC controller-PCM first voice forwarded"
                                    );
                                }
                            }
                        }
                    }
                    // RX-clocked TX (1-for-1 per RX packet): eliminates crystal drift and
                    // matches USB ISO Alt-setting packet framing (e.g. 72 B on RTL8761BU ALT3).
                    if pending.is_none() {
                        let Some(tx_pkt) = queue_tx_packet(
                            mode,
                            tx_pkt_len,
                            &mut codec,
                            &mut tx_fifo,
                            &mut tx_frames,
                            &mut tx_peak,
                        ) else {
                            tracing::warn!("bt: mSBC encode failed");
                            break;
                        };
                        pending = Some((tx_pkt, 0));
                        rx_triggered_tx = true;
                    }
                } else {
                    let e = std::io::Error::last_os_error();
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) {
                        break;
                    }
                }
            }
            // Fallback timer TX ONLY if RX has not arrived yet or stalled >= 60 ms.
            let rx_stalled_now =
                last_rx_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(60));
            if pending.is_none()
                && !rx_triggered_tx
                && rx_stalled_now
                && last_tx_at.elapsed() >= tx_interval
            {
                let Some(tx_pkt) = queue_tx_packet(
                    mode,
                    tx_pkt_len,
                    &mut codec,
                    &mut tx_fifo,
                    &mut tx_frames,
                    &mut tx_peak,
                ) else {
                    tracing::warn!("bt: mSBC encode failed");
                    break;
                };
                pending = Some((tx_pkt, 0));
            }
            if pending.is_some() && (rx_triggered_tx || pfd.revents & libc::POLLOUT != 0) {
                if let Some((packet, offset)) = pending.as_mut() {
                    let end = (*offset + mtu).min(packet.len());
                    let n = unsafe {
                        libc::send(
                            fd,
                            packet[*offset..end].as_ptr().cast(),
                            end - *offset,
                            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                        )
                    };
                    match n.cmp(&0) {
                        std::cmp::Ordering::Greater => {
                            *offset += n as usize;
                            tx_bytes += n as u64;
                            last_tx_at = Instant::now();
                            if *offset == packet.len() {
                                tx_pkts += 1;
                                pending = None;
                            }
                        }
                        std::cmp::Ordering::Less => {
                            let e = std::io::Error::last_os_error();
                            if !matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                            ) {
                                break;
                            }
                        }
                        std::cmp::Ordering::Equal => {
                            break;
                        }
                    }
                }
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                break;
            }
        }
        let min_len = if rx_min_len == usize::MAX {
            0
        } else {
            rx_min_len
        };
        tracing::info!(
            peer,
            mode = ?mode,
            rx_pkts,
            rx_bytes,
            rx_first_len,
            rx_min_len = min_len,
            rx_max_len,
            rx_nonzero_pkts,
            rx_clipped_samples,
            rx_be_peak,
            rx_le_peak,
            last_be_diff,
            last_le_diff,
            rx_frames,
            rx_invalid,
            rx_pcm_pkts,
            swapped_h2_hits,
            rx_peak,
            tx_pkts,
            tx_pkt_len,
            tx_frames,
            tx_bytes,
            tx_peak,
            "bt: mSBC SCO closed"
        );
        if rx_bytes > 0 && rx_frames == 0 && rx_pcm_pkts == 0 {
            tracing::warn!(
                peer,
                rx_bytes,
                rx_pkts,
                rx_nonzero_pkts,
                rx_clipped_samples,
                rx_be_peak,
                rx_le_peak,
                "bt: mSBC received no valid H2 frames or 16kHz PCM; controller transport requires investigation"
            );
        }
    }

    fn run_sco_audio_bridge(audio_ring: AudioRing, stop: Arc<AtomicBool>, codecs: HfpCodecs) {
        const BTPROTO_SCO: libc::c_int = 2;
        const SOL_BLUETOOTH: libc::c_int = 274;
        const BT_VOICE: libc::c_int = 11;
        const BT_DEFER_SETUP: libc::c_int = 7;
        const BT_VOICE_CVSD_16BIT: u16 = 0x0060;
        const SOL_SCO: libc::c_int = 17;
        const SCO_OPTIONS: libc::c_int = 1;

        while !stop.load(Ordering::Relaxed) {
            let listen_fd = unsafe {
                libc::socket(
                    libc::AF_BLUETOOTH,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                    BTPROTO_SCO,
                )
            };
            if listen_fd < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EAFNOSUPPORT)
                    || err.raw_os_error() == Some(libc::EPROTONOSUPPORT)
                {
                    tracing::warn!(
                        "bt: kernel lacks BTPROTO_SCO support ({err}); HFP call audio disabled"
                    );
                    return;
                }
                tracing::debug!("bt: SCO socket open failed ({err}); retrying");
                for _ in 0..8 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                continue;
            }
            let _listen_guard = FdGuard(listen_fd);

            let bind_addr = SockaddrSco {
                sco_family: libc::AF_BLUETOOTH as libc::sa_family_t,
                sco_bdaddr: [0; 6],
            };
            let bind_rc = unsafe {
                libc::bind(
                    listen_fd,
                    (&bind_addr as *const SockaddrSco).cast::<libc::sockaddr>(),
                    std::mem::size_of::<SockaddrSco>() as libc::socklen_t,
                )
            };
            if bind_rc < 0 {
                let err = std::io::Error::last_os_error();
                tracing::debug!("bt: SCO bind failed ({err}); retrying");
                for _ in 0..8 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                continue;
            }

            // Without deferred setup Linux accepts inbound SCO using hdev->voice_setting,
            // not this socket's BT_VOICE. Defer until the accepted socket has CVSD/mSBC set.
            let defer: libc::c_int = 1;
            if unsafe {
                libc::setsockopt(
                    listen_fd,
                    SOL_BLUETOOTH,
                    BT_DEFER_SETUP,
                    (&defer as *const libc::c_int).cast(),
                    std::mem::size_of_val(&defer) as libc::socklen_t,
                )
            } < 0
            {
                tracing::warn!(err = %std::io::Error::last_os_error(), "bt: SCO deferred setup failed");
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            let listen_voice = BtVoice {
                setting: BT_VOICE_CVSD_16BIT,
            };
            let listen_voice_rc = unsafe {
                libc::setsockopt(
                    listen_fd,
                    SOL_BLUETOOTH,
                    BT_VOICE,
                    (&listen_voice as *const BtVoice).cast::<libc::c_void>(),
                    std::mem::size_of::<BtVoice>() as libc::socklen_t,
                )
            };
            if listen_voice_rc < 0 {
                tracing::debug!(
                    err = %std::io::Error::last_os_error(),
                    "bt: setsockopt listen BT_VOICE CVSD failed"
                );
            }

            if unsafe { libc::listen(listen_fd, 2) } < 0 {
                let err = std::io::Error::last_os_error();
                tracing::debug!("bt: SCO listen failed ({err}); retrying");
                for _ in 0..8 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                continue;
            }

            tracing::info!("bt: listening for HFP SCO full-duplex voice sockets");
            while !stop.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd {
                    fd: listen_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let prc = unsafe { libc::poll(&mut pfd, 1, 250) };
                if prc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if prc == 0 || (pfd.revents & libc::POLLIN) == 0 {
                    continue;
                }

                let mut peer = SockaddrSco {
                    sco_family: 0,
                    sco_bdaddr: [0; 6],
                };
                let mut peer_len = std::mem::size_of::<SockaddrSco>() as libc::socklen_t;
                let conn_fd = unsafe {
                    libc::accept4(
                        listen_fd,
                        (&mut peer as *mut SockaddrSco).cast::<libc::sockaddr>(),
                        &mut peer_len,
                        libc::SOCK_CLOEXEC,
                    )
                };
                if conn_fd < 0 {
                    continue;
                }
                let _conn_guard = FdGuard(conn_fd);
                let peer_mac = format_bdaddr_le(&peer.sco_bdaddr);
                let codec = codecs.lock().unwrap().get(&peer_mac).copied().unwrap_or(1);
                let connection_voice = BtVoice {
                    setting: if codec == 2 {
                        0x0003
                    } else {
                        BT_VOICE_CVSD_16BIT
                    },
                };
                if unsafe {
                    libc::setsockopt(
                        conn_fd,
                        SOL_BLUETOOTH,
                        BT_VOICE,
                        (&connection_voice as *const BtVoice).cast(),
                        std::mem::size_of::<BtVoice>() as libc::socklen_t,
                    )
                } < 0
                {
                    tracing::warn!(codec, err = %std::io::Error::last_os_error(), "bt: deferred SCO voice setup failed");
                    continue;
                }
                let mut setup_byte = 0u8;
                if unsafe {
                    libc::recv(
                        conn_fd,
                        (&mut setup_byte as *mut u8).cast(),
                        1,
                        libc::MSG_DONTWAIT,
                    )
                } < 0
                {
                    tracing::warn!(err = %std::io::Error::last_os_error(), "bt: deferred SCO accept failed");
                    continue;
                }
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut connected = false;
                while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                    let mut ready = libc::pollfd {
                        fd: conn_fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    if unsafe { libc::poll(&mut ready, 1, 100) } > 0 {
                        connected = ready.revents & libc::POLLOUT != 0
                            && ready.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)
                                == 0;
                        break;
                    }
                }
                if !connected {
                    tracing::warn!("bt: deferred SCO connection did not become ready");
                    continue;
                }

                let mut actual_voice = BtVoice { setting: 0xffff };
                let mut voice_len = std::mem::size_of::<BtVoice>() as libc::socklen_t;
                if unsafe {
                    libc::getsockopt(
                        conn_fd,
                        SOL_BLUETOOTH,
                        BT_VOICE,
                        (&mut actual_voice as *mut BtVoice).cast::<libc::c_void>(),
                        &mut voice_len,
                    )
                } < 0
                {
                    tracing::warn!(
                        err = %std::io::Error::last_os_error(),
                        "bt: getsockopt conn BT_VOICE failed"
                    );
                }

                let mut opts = ScoOptions { mtu: 48 };
                let mut opts_len = std::mem::size_of::<ScoOptions>() as libc::socklen_t;
                let _ = unsafe {
                    libc::getsockopt(
                        conn_fd,
                        SOL_SCO,
                        SCO_OPTIONS,
                        (&mut opts as *mut ScoOptions).cast::<libc::c_void>(),
                        &mut opts_len,
                    )
                };
                let mtu = sanitize_sco_mtu(opts.mtu);
                tracing::info!(peer = %peer_mac, codec, mtu,
                    voice_setting = %format_args!("0x{:04x}", actual_voice.setting),
                    "bt: accepted negotiated SCO transport");
                if codec == 2 {
                    run_msbc_audio_bridge(conn_fd, mtu, &peer_mac, &audio_ring, &stop);
                    continue;
                }

                let _call_guard = CallActiveGuard(audio_ring.clone());
                audio_ring.clear_call_buffers();
                audio_ring.set_call_active(true);
                tracing::info!(
                    peer = %peer_mac,
                    raw_mtu = opts.mtu,
                    mtu,
                    voice_setting = %format_args!("0x{:04x}", actual_voice.setting),
                    "bt: HFP SCO audio link connected — bridging car mic & speakers"
                );

                let mut rx_buf = vec![0u8; mtu];
                let mut rx_pkts = 0u64;
                let mut rx_bytes = 0u64;
                let mut rx_nonzero_pkts = 0u64;
                let mut rx_clipped_samples = 0u64;
                let mut rx_peak = 0u16;
                let mut rx_be_peak = 0u16;
                let mut rx_le_peak = 0u16;
                let mut last_be_diff = 0u32;
                let mut last_le_diff = 0u32;
                let mut logged_first_nonzero = false;
                let mut endian_detector = ScoEndianDetector::default();
                let mut tx_pkts = 0u64;
                let mut tx_bytes = 0u64;
                let mut tx_nonzero_pkts = 0u64;
                let mut tx_peak = 0u16;
                let mut last_tx_at = Instant::now();
                let send_sco_tx = |samples: usize,
                                   tx_pkts: &mut u64,
                                   tx_bytes: &mut u64,
                                   tx_nonzero_pkts: &mut u64,
                                   tx_peak: &mut u16,
                                   last_tx_at: &mut Instant|
                 -> bool {
                    let tx_pcm = audio_ring.pull_mic_8k_mono_s16le(samples);
                    let pk = pcm_s16le_peak(&tx_pcm);
                    let sent = unsafe {
                        libc::send(
                            conn_fd,
                            tx_pcm.as_ptr().cast::<libc::c_void>(),
                            tx_pcm.len(),
                            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                        )
                    };
                    match sent.cmp(&0) {
                        std::cmp::Ordering::Greater => {
                            *tx_pkts += 1;
                            *tx_bytes += sent as u64;
                            if pk > 0 {
                                *tx_nonzero_pkts += 1;
                                *tx_peak = (*tx_peak).max(pk);
                            }
                            *last_tx_at = Instant::now();
                            true
                        }
                        std::cmp::Ordering::Equal => {
                            *last_tx_at = Instant::now();
                            true
                        }
                        std::cmp::Ordering::Less => {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::Interrupted
                                || err.kind() == std::io::ErrorKind::WouldBlock
                            {
                                *last_tx_at = Instant::now();
                                true
                            } else {
                                tracing::debug!("bt: SCO send ended ({err})");
                                false
                            }
                        }
                    }
                };

                while !stop.load(Ordering::Relaxed) {
                    let mut cpfd = libc::pollfd {
                        fd: conn_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let packet_duration = sco_packet_duration(sco_fallback_tx_samples(mtu));
                    let wait_ms = packet_duration
                        .saturating_sub(last_tx_at.elapsed())
                        .as_millis()
                        .clamp(1, 20) as i32;
                    let rc = unsafe { libc::poll(&mut cpfd, 1, wait_ms) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if (cpfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                        && (cpfd.revents & libc::POLLIN) == 0
                    {
                        break;
                    }
                    let mut tx_sent_this_iter = false;
                    if rc > 0 && (cpfd.revents & libc::POLLIN) != 0 {
                        let n = unsafe {
                            libc::recv(conn_fd, rx_buf.as_mut_ptr().cast::<libc::c_void>(), mtu, 0)
                        };
                        if n == 0 {
                            break;
                        }
                        if n < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.kind() != std::io::ErrorKind::Interrupted
                                && err.kind() != std::io::ErrorKind::WouldBlock
                            {
                                tracing::debug!("bt: SCO recv ended ({err})");
                                break;
                            }
                        } else {
                            let rx_len = (n as usize) & !1;
                            if rx_len > 0 {
                                rx_pkts += 1;
                                rx_bytes += rx_len as u64;
                                let pkt = &mut rx_buf[..rx_len];
                                rx_clipped_samples += sco_clipped_samples(pkt) as u64;
                                let (be_pk, le_pk, be_diff, le_diff) = pcm_s16_endian_stats(pkt);
                                rx_be_peak = rx_be_peak.max(be_pk);
                                rx_le_peak = rx_le_peak.max(le_pk);
                                last_be_diff = be_diff;
                                last_le_diff = le_diff;
                                if be_pk > 0 || le_pk > 0 {
                                    rx_nonzero_pkts += 1;
                                    if !logged_first_nonzero {
                                        logged_first_nonzero = true;
                                        tracing::info!(
                                            peer = %peer_mac,
                                            pkt_idx = rx_pkts,
                                            bytes = rx_len,
                                            be_peak = be_pk,
                                            le_peak = le_pk,
                                            be_diff,
                                            le_diff,
                                            hex = %sco_hex_preview(pkt, 24),
                                            "bt: HFP SCO first non-zero RX packet"
                                        );
                                    }
                                }
                                let prev_decision = endian_detector.decision();
                                let suggested_swap = endian_detector.feed(pkt).unwrap_or(false);
                                if prev_decision.is_none() && endian_detector.decision().is_some() {
                                    let (be_diff_avg, le_diff_avg) = endian_detector.averages();
                                    tracing::info!(
                                        peer = %peer_mac,
                                        suggested_swap,
                                        be_diff_avg,
                                        le_diff_avg,
                                        "bt: HFP SCO endianness diagnostic (PCM remains S16LE)"
                                    );
                                }
                                let pk = pcm_s16le_peak(pkt);
                                if pk > 0 {
                                    rx_peak = rx_peak.max(pk);
                                }
                                if rx_pkts == 1 {
                                    tracing::info!(
                                        peer = %peer_mac,
                                        bytes = rx_len,
                                        peak = pk,
                                        hex = %sco_hex_preview(pkt, 12),
                                        "bt: HFP SCO first RX packet"
                                    );
                                }
                                audio_ring.push_voice_8k_mono_s16le(pkt);
                            }
                            let tx_samples = (rx_len / 2).clamp(24, mtu / 2);
                            if !send_sco_tx(
                                tx_samples,
                                &mut tx_pkts,
                                &mut tx_bytes,
                                &mut tx_nonzero_pkts,
                                &mut tx_peak,
                                &mut last_tx_at,
                            ) {
                                break;
                            }
                            tx_sent_this_iter = true;
                        }
                    }
                    if !tx_sent_this_iter
                        && last_tx_at.elapsed() >= packet_duration
                        && !send_sco_tx(
                            sco_fallback_tx_samples(mtu),
                            &mut tx_pkts,
                            &mut tx_bytes,
                            &mut tx_nonzero_pkts,
                            &mut tx_peak,
                            &mut last_tx_at,
                        )
                    {
                        break;
                    }
                }
                tracing::info!(
                    peer = %peer_mac,
                    rx_pkts,
                    rx_bytes,
                    rx_nonzero_pkts,
                    rx_clipped_samples,
                    rx_peak,
                    rx_be_peak,
                    rx_le_peak,
                    rx_be_diff = last_be_diff,
                    rx_le_diff = last_le_diff,
                    sco_swap_bytes = false,
                    tx_pkts,
                    tx_bytes,
                    tx_nonzero_pkts,
                    tx_peak,
                    voice_setting = %format_args!("0x{:04x}", actual_voice.setting),
                    "bt: HFP SCO audio link closed"
                );
            }
        }
    }

    pub(super) struct BluezPollState {
        was_connected: HashMap<String, bool>,
        connected_since: HashMap<String, Instant>,
        configured_adapters: std::collections::HashSet<String>,
        hfp_conn_backoff: ConnectBackoffTracker,
        pub(super) hfp_offline_backoff: ConnectBackoffTracker,
        pub(super) nap_backoff: ConnectBackoffTracker,
        pub(super) nap_pending_verify: HashMap<String, Instant>,
        last_nap_error: HashMap<String, String>,
        last_nap_formatted_error: HashMap<String, String>,
        last_hfp_offline_error: HashMap<String, String>,
        last_manual_pan_retry_at: Option<Instant>,
        pub(super) aa_reconnect_deadline: Option<Instant>,
        pub(super) aa_reconnect_retries_left: u8,
        pub(super) aa_reconnect_next_retry: Option<Instant>,
        was_aa_streaming: bool,
        startup_ticks: u8,
        any_adapter_powered: bool,
        has_paired_devices: bool,
        any_connected: bool,
    }

    impl Default for BluezPollState {
        fn default() -> Self {
            Self {
                was_connected: HashMap::new(),
                connected_since: HashMap::new(),
                configured_adapters: std::collections::HashSet::new(),
                hfp_conn_backoff: ConnectBackoffTracker::with_limits(
                    BT_HFP_CONNECTED_BASE_INTERVAL,
                    BT_HFP_CONNECTED_MAX_BACKOFF,
                ),
                hfp_offline_backoff: ConnectBackoffTracker::with_schedule(
                    BT_HFP_OFFLINE_SCHEDULE_SECS,
                ),
                nap_backoff: ConnectBackoffTracker::with_schedule(BT_NAP_SCHEDULE_SECS),
                nap_pending_verify: HashMap::new(),
                last_nap_error: HashMap::new(),
                last_nap_formatted_error: HashMap::new(),
                last_hfp_offline_error: HashMap::new(),
                last_manual_pan_retry_at: None,
                aa_reconnect_deadline: None,
                aa_reconnect_retries_left: 0,
                aa_reconnect_next_retry: None,
                was_aa_streaming: false,
                startup_ticks: 0,
                any_adapter_powered: false,
                has_paired_devices: false,
                any_connected: false,
            }
        }
    }

    impl BluezPollState {
        pub(super) fn next_wakeup_delay(
            &self,
            now: Instant,
            default_poll: Duration,
            aa_streaming: bool,
        ) -> Duration {
            let nap_due = self
                .nap_backoff
                .next_due_after_filtered(now, |_, failures| {
                    !aa_streaming || failures < BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING
                });
            let reconnect_due = self
                .aa_reconnect_deadline
                .map(|deadline| deadline.saturating_duration_since(now));
            let retry_due = self
                .aa_reconnect_next_retry
                .map(|next| next.saturating_duration_since(now));
            let min_due = [
                self.hfp_offline_backoff.next_due_after(now),
                self.hfp_conn_backoff.next_due_after(now),
                nap_due,
                reconnect_due,
                retry_due,
            ]
            .into_iter()
            .flatten()
            .min();
            let raw = match min_due {
                Some(d) => d.min(default_poll),
                None => default_poll,
            };
            raw.clamp(Duration::from_millis(250), Duration::from_secs(5))
        }
    }

    fn arm_aa_reconnect_cycle(state: &mut BluezPollState, shared: &BluezShared) {
        let retriggered = {
            let map = shared.aa_retriggers.lock().unwrap();
            trigger_aa_rfcomm_retriggers(&map)
        };
        if retriggered > 0 {
            state.aa_reconnect_deadline = Some(Instant::now() + BT_AA_RECONNECT_FALLBACK_DELAY);
            tracing::info!(
                retriggered,
                retries_left = state.aa_reconnect_retries_left,
                fallback_delay_s = BT_AA_RECONNECT_FALLBACK_DELAY.as_secs(),
                "bt: Stage 1 AA reconnect triggered via open AA RFCOMM"
            );
        } else {
            state.aa_reconnect_deadline = Some(Instant::now());
            tracing::info!(
                retries_left = state.aa_reconnect_retries_left,
                "bt: no open AA RFCOMM channel; escalating directly to Stage 2 HFP reconnect"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_bluez_session(
        status: Arc<Mutex<AaStatus>>,
        streaming: Arc<AtomicBool>,
        session_connected: Arc<AtomicBool>,
        last_aa_rx_ms: Arc<AtomicU64>,
        pan_retry_requested: Arc<AtomicBool>,
        aa_reconnect_requested: Arc<AtomicBool>,
        bt_notify: Arc<tokio::sync::Notify>,
        hfp_codecs: HfpCodecs,
        stop: Arc<AtomicBool>,
    ) -> Result<()> {
        let conn = zbus::Connection::system().await?;
        let shared = BluezShared {
            conn: conn.clone(),
            status: status.clone(),
            stop: stop.clone(),
            aa_active: Arc::new(AtomicBool::new(false)),
            hfp_active: Arc::new(AtomicBool::new(false)),
            hfp_gen: Arc::new(AtomicU64::new(0)),
            hfp_codecs,
            session_connected: session_connected.clone(),
            last_aa_rx_ms,
            pan_retry_requested,
            aa_reconnect_requested,
            bt_notify,
            disconnects: Arc::new(Mutex::new(HashMap::new())),
            aa_retriggers: Arc::new(Mutex::new(HashMap::new())),
        };

        conn.object_server()
            .at(
                AGENT_PATH,
                Agent1 {
                    shared: shared.clone(),
                },
            )
            .await?;
        conn.object_server()
            .at(
                AA_PROFILE_PATH,
                Profile1 {
                    kind: ProfileKind::AndroidAuto,
                    shared: shared.clone(),
                },
            )
            .await?;
        conn.object_server()
            .at(
                HFP_PROFILE_PATH,
                Profile1 {
                    kind: ProfileKind::HfpHf,
                    shared: shared.clone(),
                },
            )
            .await?;

        register_agent_and_profiles(&conn).await?;
        let mut poll_state = BluezPollState::default();
        for adapter in configure_adapters(&conn).await? {
            poll_state.configured_adapters.insert(adapter);
        }
        status.lock().unwrap().bt_ready = true;
        tracing::info!("bt: BlueZ Agent1 + AA Wireless, HFP HF & BT PAN NAP maintainer ready");

        let mut was_paused_no_cert = false;
        while !stop.load(Ordering::Relaxed) {
            let aa_streaming = streaming.load(Ordering::Relaxed);
            let aa_session_up = session_connected.load(Ordering::Relaxed);
            if aa_session_up || aa_streaming {
                poll_state.aa_reconnect_deadline = None;
                poll_state.aa_reconnect_retries_left = 0;
                poll_state.aa_reconnect_next_retry = None;
            }
            if consume_aa_reconnect_request(&shared.aa_reconnect_requested) {
                poll_state.aa_reconnect_retries_left = BT_AA_RECONNECT_MAX_RETRIES;
                poll_state.aa_reconnect_next_retry = None;
                arm_aa_reconnect_cycle(&mut poll_state, &shared);
            } else if poll_state
                .aa_reconnect_next_retry
                .is_some_and(|t| Instant::now() >= t)
            {
                poll_state.aa_reconnect_next_retry = None;
                if !aa_session_up && !aa_streaming && poll_state.aa_reconnect_retries_left > 0 {
                    arm_aa_reconnect_cycle(&mut poll_state, &shared);
                } else {
                    poll_state.aa_reconnect_retries_left = 0;
                }
            }
            if let Some(deadline) = poll_state.aa_reconnect_deadline {
                if !aa_session_up && !aa_streaming && !shared.aa_active.load(Ordering::Relaxed) {
                    let fast_cap = Instant::now() + Duration::from_secs(1);
                    if deadline > fast_cap {
                        poll_state.aa_reconnect_deadline = Some(fast_cap);
                    }
                }
            }
            let force_pan_retry = consume_pan_retry_request(
                &shared.pan_retry_requested,
                &mut poll_state.nap_backoff,
                &mut poll_state.last_manual_pan_retry_at,
                Instant::now(),
            );
            if force_pan_retry {
                poll_state.nap_pending_verify.clear();
                poll_state.last_nap_error.clear();
                poll_state.last_nap_formatted_error.clear();
            }
            if sync_nap_backoff_on_aa_streaming(
                poll_state.was_aa_streaming,
                aa_streaming,
                &mut poll_state.nap_backoff,
            ) {
                tracing::info!("bt: AA streaming exited; resuming background Network1 NAP retries");
            }
            poll_state.was_aa_streaming = aa_streaming;

            let aa_busy = aa_streaming || aa_session_up || shared.aa_active.load(Ordering::Relaxed);
            // Block unsolicited NAP attempts while BT AA RFCOMM Wi-Fi handover is in flight OR
            // while an active HFP SCO call is running (avoids BNEP L2CAP storms competing with call audio).
            let aa_handover_active =
                (shared.aa_active.load(Ordering::Relaxed) && !aa_streaming && !aa_session_up)
                    || SCO_CALL_ACTIVE.load(Ordering::Relaxed);
            let certs_ready = aa_wireless_certs_ready(&status.lock().unwrap());
            if !certs_ready {
                was_paused_no_cert = true;
            } else if was_paused_no_cert {
                was_paused_no_cert = false;
                poll_state.hfp_offline_backoff.clear();
                poll_state.last_hfp_offline_error.clear();
            }
            let _ = poll_devices_and_connect(
                &conn,
                &shared,
                certs_ready,
                aa_busy,
                aa_handover_active,
                aa_streaming,
                aa_session_up,
                force_pan_retry,
                &mut poll_state,
            )
            .await;

            if stop.load(Ordering::Relaxed) {
                break;
            }
            if shared.pan_retry_requested.load(Ordering::Acquire)
                && poll_state
                    .last_manual_pan_retry_at
                    .is_none_or(|prev| prev.elapsed() >= BT_PAN_RETRY_DEBOUNCE)
            {
                continue;
            }
            poll_state.startup_ticks = poll_state.startup_ticks.saturating_add(1);
            let fast_startup = !poll_state.any_adapter_powered
                || (poll_state.startup_ticks <= 8
                    && !poll_state.any_connected
                    && !poll_state.has_paired_devices);
            let default_poll = if fast_startup {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(5)
            };
            let wait_for = poll_state.next_wakeup_delay(Instant::now(), default_poll, aa_streaming);
            tokio::select! {
                _ = tokio::time::sleep(wait_for) => {}
                _ = shared.bt_notify.notified() => {}
            }
        }
        Ok(())
    }

    async fn set_dbus_prop(
        conn: &zbus::Connection,
        dest: &str,
        path: &str,
        iface: &str,
        prop: &str,
        val: Value<'_>,
    ) -> Result<()> {
        conn.call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &(iface, prop, val),
        )
        .await?;
        Ok(())
    }

    async fn register_agent_and_profiles(conn: &zbus::Connection) -> Result<()> {
        let agent = ObjectPath::try_from(AGENT_PATH)?;
        let _ = conn
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.AgentManager1"),
                "RegisterAgent",
                &(&agent, "NoInputNoOutput"),
            )
            .await;
        let _ = conn
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.AgentManager1"),
                "RequestDefaultAgent",
                &(&agent,),
            )
            .await;

        let aa_path = ObjectPath::try_from(AA_PROFILE_PATH)?;
        let mut aa_opts: HashMap<&str, Value<'_>> = HashMap::new();
        aa_opts.insert("Name", Value::from("Android Auto"));
        aa_opts.insert("Role", Value::from("server"));
        aa_opts.insert("Channel", Value::from(AA_RFCOMM_CHANNEL));
        aa_opts.insert("ServiceRecord", Value::from(AA_SDP_RECORD));
        aa_opts.insert("RequireAuthentication", Value::from(false));
        aa_opts.insert("RequireAuthorization", Value::from(false));
        let _ = conn
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.ProfileManager1"),
                "UnregisterProfile",
                &(&aa_path,),
            )
            .await;
        conn.call_method(
            Some("org.bluez"),
            "/org/bluez",
            Some("org.bluez.ProfileManager1"),
            "RegisterProfile",
            &(&aa_path, AA_WIRELESS_UUID, aa_opts),
        )
        .await?;

        let hfp_path = ObjectPath::try_from(HFP_PROFILE_PATH)?;
        let mut hfp_opts: HashMap<&str, Value<'_>> = HashMap::new();
        hfp_opts.insert("Name", Value::from("Hands-Free unit"));
        hfp_opts.insert("AutoConnect", Value::from(true));
        hfp_opts.insert("Version", Value::from(0x0107u16));
        hfp_opts.insert("Features", Value::from(0x0030u16));
        hfp_opts.insert("RequireAuthentication", Value::from(false));
        hfp_opts.insert("RequireAuthorization", Value::from(false));
        let _ = conn
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.ProfileManager1"),
                "UnregisterProfile",
                &(&hfp_path,),
            )
            .await;
        if let Err(e) = conn
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.ProfileManager1"),
                "RegisterProfile",
                &(&hfp_path, HFP_HF_UUID, hfp_opts),
            )
            .await
        {
            tracing::warn!("bt: RegisterProfile HFP HF warning (continuing): {e}");
        }
        Ok(())
    }

    type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

    async fn get_managed_objects(conn: &zbus::Connection) -> Result<ManagedObjects> {
        let reply = conn
            .call_method(
                Some("org.bluez"),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .await?;
        Ok(reply.body().deserialize()?)
    }

    fn is_usb_bluetooth_adapter(adapter_path: &str) -> bool {
        let adapter = adapter_path.rsplit('/').next().unwrap_or("hci0");
        let dev_path = Path::new("/sys/class/bluetooth")
            .join(adapter)
            .join("device");
        std::fs::canonicalize(dev_path)
            .ok()
            .and_then(|p| p.to_str().map(|s| s.contains("/usb")))
            .unwrap_or(false)
    }

    async fn apply_car_audio_class(adapter_path: &str) {
        let adapter = adapter_path.rsplit('/').next().unwrap_or("hci0");
        if let Some(idx) = adapter.strip_prefix("hci") {
            let mut cmd = tokio::process::Command::new("btmgmt");
            cmd.args(["--index", idx, "class", "4", "32"])
                .kill_on_drop(true);
            let _ = tokio::time::timeout(Duration::from_secs(1), cmd.output()).await;
        }
        let mut hci_cmd = tokio::process::Command::new("hciconfig");
        hci_cmd
            .args([adapter, "class", "0x260420", "piscan"])
            .kill_on_drop(true);
        let _ = tokio::time::timeout(Duration::from_secs(1), hci_cmd.output()).await;
    }

    async fn demote_onboard_adapter(conn: &zbus::Connection, path: &str) {
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Discoverable",
            Value::from(false),
        )
        .await;
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Pairable",
            Value::from(false),
        )
        .await;
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Powered",
            Value::from(false),
        )
        .await;
    }

    async fn sync_br_pan_mac_with_adapter(adapter_path: &str) {
        let adapter = adapter_path.rsplit('/').next().unwrap_or("hci0");
        let hci_addr_path = Path::new("/sys/class/bluetooth")
            .join(adapter)
            .join("address");
        let br_addr_path = Path::new("/sys/class/net/br-pan/address");
        if !hci_addr_path.exists() || !br_addr_path.exists() {
            return;
        }
        let Ok(hci_mac_raw) = std::fs::read_to_string(&hci_addr_path) else {
            return;
        };
        let Some(hci_mac_upper) = format_bssid_upper(&hci_mac_raw) else {
            return;
        };
        let hci_mac = hci_mac_upper.to_ascii_lowercase();
        let cur_br_mac = std::fs::read_to_string(br_addr_path)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if cur_br_mac == hci_mac {
            return;
        }
        let mut cmd = tokio::process::Command::new("ip");
        cmd.args(["link", "set", "dev", "br-pan", "address", &hci_mac])
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(1), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {}
            Ok(Ok(out)) => {
                tracing::warn!(
                    adapter = %adapter_path,
                    mac = %hci_mac,
                    status = %out.status,
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "bt: failed to sync br-pan MAC to adapter address"
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    adapter = %adapter_path,
                    mac = %hci_mac,
                    error = %err,
                    "bt: failed to execute ip link set dev br-pan address"
                );
            }
            Err(_) => {
                tracing::warn!(
                    adapter = %adapter_path,
                    mac = %hci_mac,
                    "bt: timed out syncing br-pan MAC to adapter address"
                );
            }
        }
    }

    async fn configure_adapter(conn: &zbus::Connection, path: &str) {
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Powered",
            Value::from(true),
        )
        .await;
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Alias",
            Value::from("OPi-CP2AA"),
        )
        .await;
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "PairableTimeout",
            Value::from(0u32),
        )
        .await;
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Pairable",
            Value::from(true),
        )
        .await;
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "DiscoverableTimeout",
            Value::from(0u32),
        )
        .await;
        let _ = set_dbus_prop(
            conn,
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Discoverable",
            Value::from(true),
        )
        .await;
        sync_br_pan_mac_with_adapter(path).await;
        apply_car_audio_class(path).await;
        if let Err(e) = conn
            .call_method(
                Some("org.bluez"),
                path,
                Some("org.bluez.NetworkServer1"),
                "Register",
                &("panu", "br-pan"),
            )
            .await
        {
            let msg = e.to_string();
            if !msg.contains("AlreadyExists") {
                tracing::debug!(
                    adapter = %path,
                    uuid = BT_PANU_UUID,
                    "bt: NetworkServer1.Register panu note: {msg}"
                );
            }
        }
    }

    async fn configure_adapters(conn: &zbus::Connection) -> Result<Vec<String>> {
        let mut discovered = Vec::new();
        if let Ok(objs) = get_managed_objects(conn).await {
            for (path, ifaces) in objs {
                if ifaces.contains_key("org.bluez.Adapter1") {
                    let p = path.to_string();
                    let is_usb = is_usb_bluetooth_adapter(&p);
                    discovered.push((p, is_usb));
                }
            }
        }
        let (preferred, demoted) = select_preferred_bt_adapters(&discovered);
        for path in &demoted {
            tracing::info!(
                adapter = %path,
                "bt: USB Bluetooth dongle present; powering down onboard adapter to dedicate UWE5622 to Wi-Fi"
            );
            demote_onboard_adapter(conn, path).await;
        }
        for path in &preferred {
            configure_adapter(conn, path).await;
        }
        Ok(preferred)
    }

    fn prop_bool(props: &HashMap<String, OwnedValue>, key: &str) -> bool {
        props
            .get(key)
            .and_then(|v| v.downcast_ref::<bool>().ok())
            .unwrap_or(false)
    }

    fn prop_str(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
        props
            .get(key)
            .and_then(|v| v.downcast_ref::<&str>().ok())
            .map(ToOwned::to_owned)
    }

    fn prop_has_uuid(props: &HashMap<String, OwnedValue>, uuid: &str) -> bool {
        let Some(Value::Array(arr)) = props.get("UUIDs").map(|v| &**v) else {
            return false;
        };
        arr.iter()
            .filter_map(|item| item.downcast_ref::<&str>().ok())
            .any(|u| u.eq_ignore_ascii_case(uuid))
    }

    struct BtCandidate {
        path: String,
        label: Option<String>,
        connected: bool,
        has_nap: bool,
        has_hfp_ag: bool,
    }

    async fn call_connect_profile_with_timeout(
        conn: &zbus::Connection,
        dev_path: &str,
        uuid: &str,
        timeout: Duration,
    ) -> std::result::Result<(), String> {
        let args = (uuid,);
        let fut = conn.call_method(
            Some("org.bluez"),
            dev_path,
            Some("org.bluez.Device1"),
            "ConnectProfile",
            &args,
        );
        match tokio::time::timeout(timeout, fut).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!(
                "D-Bus Device1.ConnectProfile({uuid}) timeout after {}s",
                timeout.as_secs()
            )),
        }
    }

    async fn disconnect_device_with_timeout(
        conn: &zbus::Connection,
        dev_path: &str,
        timeout: Duration,
    ) -> std::result::Result<(), String> {
        let fut = conn.call_method(
            Some("org.bluez"),
            dev_path,
            Some("org.bluez.Device1"),
            "Disconnect",
            &(),
        );
        match tokio::time::timeout(timeout, fut).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!(
                "D-Bus Device1.Disconnect timeout after {}s",
                timeout.as_secs()
            )),
        }
    }

    async fn connect_hfp_ag(
        conn: &zbus::Connection,
        dev_path: &str,
    ) -> std::result::Result<&'static str, String> {
        match call_connect_profile_with_timeout(conn, dev_path, HFP_AG_UUID, BT_HFP_CONNECT_TIMEOUT)
            .await
        {
            Ok(()) => Ok("HFP AG"),
            Err(ag_err) if should_fallback_to_hfp_hf_uuid(&ag_err) => {
                match call_connect_profile_with_timeout(
                    conn,
                    dev_path,
                    HFP_HF_UUID,
                    BT_HFP_CONNECT_TIMEOUT,
                )
                .await
                {
                    Ok(()) => Ok("HFP HF"),
                    Err(hf_err) => Err(format!("HFP AG: {ag_err}; HFP HF: {hf_err}")),
                }
            }
            Err(ag_err) => Err(ag_err),
        }
    }

    async fn capture_bt_pan_journal_summary() -> String {
        let mut cmd = tokio::process::Command::new("journalctl");
        cmd.args(["-b", "-u", "bluetooth", "-n", "20", "--no-pager"])
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(1), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                extract_bluetooth_pan_journal_lines(&text)
            }
            Ok(Ok(out)) => format!(
                "(journalctl exit {}: {})",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Ok(Err(err)) => format!("(journalctl exec error: {err})"),
            Err(_) => "(journalctl timeout after 1s)".to_string(),
        }
    }

    async fn connect_bt_nap(
        conn: &zbus::Connection,
        dev_path: &str,
    ) -> std::result::Result<Option<String>, String> {
        let try_connect = |arg: &str| {
            let arg = arg.to_string();
            let path = dev_path.to_string();
            let c = conn.clone();
            async move {
                let args = (arg.as_str(),);
                let fut = c.call_method(
                    Some("org.bluez"),
                    path.as_str(),
                    Some("org.bluez.Network1"),
                    "Connect",
                    &args,
                );
                match tokio::time::timeout(BT_DBUS_CONNECT_TIMEOUT, fut).await {
                    Ok(Ok(reply)) => Ok(reply.body().deserialize::<String>().ok()),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err(format!(
                        "D-Bus Network1.Connect timeout after {}s",
                        BT_DBUS_CONNECT_TIMEOUT.as_secs()
                    )),
                }
            }
        };

        match try_connect("nap").await {
            Ok(iface) => Ok(iface),
            Err(err) if is_invalid_args_dbus_error(&err) => match try_connect(BT_NAP_UUID).await {
                Ok(iface) => Ok(iface),
                Err(uuid_err) => Err(format!("nap: {err}; uuid: {uuid_err}")),
            },
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_devices_and_connect(
        conn: &zbus::Connection,
        shared: &BluezShared,
        certs_ready: bool,
        aa_busy: bool,
        aa_handover_active: bool,
        aa_streaming: bool,
        aa_session_up: bool,
        force_pan_retry: bool,
        state: &mut BluezPollState,
    ) -> Result<()> {
        let pan_iface = detect_bt_pan_iface(Path::new("/sys/class/net"));
        let objs = get_managed_objects(conn).await?;
        let now = Instant::now();
        let mut seen_adapters = std::collections::HashSet::new();
        let mut any_adapter_powered = false;
        let mut connected_name = None;
        let mut any_connected = false;
        let mut candidates = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();

        let mut discovered_adapters = Vec::new();
        for (path, ifaces) in &objs {
            if ifaces.contains_key("org.bluez.Adapter1") {
                let path_str = path.to_string();
                let is_usb = is_usb_bluetooth_adapter(&path_str);
                discovered_adapters.push((path_str, is_usb));
            }
        }
        let (preferred_list, demoted_list) = select_preferred_bt_adapters(&discovered_adapters);
        let preferred_set: std::collections::HashSet<String> = preferred_list.into_iter().collect();
        let demoted_set: std::collections::HashSet<String> = demoted_list.into_iter().collect();

        for (path, ifaces) in &objs {
            let Some(adapter) = ifaces.get("org.bluez.Adapter1") else {
                continue;
            };
            let path_str = path.to_string();
            let powered = prop_bool(adapter, "Powered");
            let discoverable = prop_bool(adapter, "Discoverable");
            let pairable = prop_bool(adapter, "Pairable");
            if demoted_set.contains(&path_str) {
                if powered || discoverable || pairable {
                    tracing::info!(
                        adapter = %path_str,
                        "bt: USB Bluetooth adapter active; powering down onboard adapter"
                    );
                    demote_onboard_adapter(conn, &path_str).await;
                }
                continue;
            }
            seen_adapters.insert(path_str.clone());
            if powered {
                any_adapter_powered = true;
            }
            let newly_seen = state.configured_adapters.insert(path_str.clone());
            if newly_seen || !powered || !discoverable || !pairable {
                tracing::info!(
                    adapter = %path_str,
                    usb_bt = is_usb_bluetooth_adapter(&path_str),
                    newly_seen,
                    powered,
                    discoverable,
                    pairable,
                    "bt: configuring BlueZ adapter + PANU server"
                );
                configure_adapter(conn, &path_str).await;
            }
        }
        state
            .configured_adapters
            .retain(|path| seen_adapters.contains(path));
        state.any_adapter_powered = any_adapter_powered;

        for (path, ifaces) in &objs {
            let Some(dev) = ifaces.get("org.bluez.Device1") else {
                continue;
            };
            let path_str = path.to_string();
            if !preferred_set.is_empty()
                && !preferred_set
                    .iter()
                    .any(|ap| path_str.starts_with(&format!("{ap}/")))
            {
                continue;
            }
            let paired = prop_bool(dev, "Paired");
            let trusted = prop_bool(dev, "Trusted");
            let connected = prop_bool(dev, "Connected");
            let label = prop_str(dev, "Alias")
                .or_else(|| prop_str(dev, "Name"))
                .or_else(|| prop_str(dev, "Address"));
            seen_paths.insert(path_str.clone());

            let prev_connected = state
                .was_connected
                .insert(path_str.clone(), connected)
                .unwrap_or(false);
            if connected {
                any_connected = true;
                state.connected_since.entry(path_str.clone()).or_insert(now);
                connected_name = label.clone().or(connected_name);
                if !prev_connected {
                    state.nap_backoff.reset_device(&path_str);
                    state.nap_pending_verify.remove(&path_str);
                    state.last_nap_error.remove(&path_str);
                    state.last_nap_formatted_error.remove(&path_str);
                    state.hfp_conn_backoff.reset_device(&path_str);
                }
            } else {
                state.connected_since.remove(&path_str);
                state.nap_pending_verify.remove(&path_str);
            }

            if paired {
                if !trusted
                    && set_dbus_prop(
                        conn,
                        "org.bluez",
                        &path_str,
                        "org.bluez.Device1",
                        "Trusted",
                        Value::from(true),
                    )
                    .await
                    .is_ok()
                {
                    tracing::info!(device = ?label, path = %path_str, "bt: auto-trusted paired device");
                }
                let has_nap =
                    ifaces.contains_key("org.bluez.Network1") || prop_has_uuid(dev, BT_NAP_UUID);
                let has_hfp_ag = prop_has_uuid(dev, HFP_AG_UUID);
                candidates.push(BtCandidate {
                    path: path_str,
                    label,
                    connected,
                    has_nap,
                    has_hfp_ag,
                });
            }
        }
        state.connected_since.retain(|k, _| seen_paths.contains(k));
        state.was_connected.retain(|k, _| seen_paths.contains(k));
        state
            .nap_pending_verify
            .retain(|k, _| seen_paths.contains(k));
        candidates.sort_by_key(|c| !c.connected);
        state.has_paired_devices = !candidates.is_empty();
        state.any_connected = any_connected;

        {
            let mut st = shared.status.lock().unwrap();
            st.bt_connected_device = connected_name;
            st.bt_pan_connected = pan_iface.is_some();
            st.bt_pan_iface = pan_iface.clone();
            if pan_iface.is_some() {
                st.bt_pan_last_error = None;
                state.last_nap_error.clear();
                state.last_nap_formatted_error.clear();
            }
        }

        if state.aa_reconnect_deadline.is_some_and(|d| now >= d) {
            state.aa_reconnect_deadline = None;
            if !aa_session_up && !aa_streaming && certs_ready {
                let dropped = {
                    let map = shared.disconnects.lock().unwrap();
                    trigger_all_rfcomm_disconnects(&map)
                };
                tracing::info!(
                    dropped,
                    "bt: Stage 2 AA reconnect fallback — cycling BT link & HFP AG trigger"
                );
                for dev in candidates.iter().filter(|c| c.connected) {
                    let _ = disconnect_device_with_timeout(conn, &dev.path, BT_DISCONNECT_TIMEOUT)
                        .await;
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;
                state.hfp_offline_backoff.clear();
                state.hfp_conn_backoff.clear();
                state.last_hfp_offline_error.clear();
                for dev in &candidates {
                    if dev.has_hfp_ag {
                        match connect_hfp_ag(conn, &dev.path).await {
                            Ok(profile) => {
                                tracing::info!(
                                    device = ?dev.label,
                                    profile,
                                    "bt: Stage 2 AA reconnect — HFP reconnect triggered"
                                );
                                break;
                            }
                            Err(e) => {
                                tracing::debug!(
                                    device = ?dev.label,
                                    error = %e,
                                    "bt: Stage 2 HFP trigger attempt"
                                );
                            }
                        }
                    }
                }
                if state.aa_reconnect_retries_left > 0 {
                    state.aa_reconnect_retries_left -= 1;
                    if state.aa_reconnect_retries_left > 0 {
                        state.aa_reconnect_next_retry =
                            Some(Instant::now() + BT_AA_RECONNECT_RETRY_DELAY);
                        tracing::info!(
                            retries_left = state.aa_reconnect_retries_left,
                            next_retry_s = BT_AA_RECONNECT_RETRY_DELAY.as_secs(),
                            "bt: armed bounded AA reconnect retry"
                        );
                    } else {
                        state.aa_reconnect_next_retry = None;
                    }
                }
                return Ok(());
            } else {
                state.aa_reconnect_retries_left = 0;
                state.aa_reconnect_next_retry = None;
            }
        }

        let mut hfp_up = shared.hfp_active.load(Ordering::Relaxed);
        let mut pan_up = pan_iface.is_some();
        for (_dev_path, next_wait, attempt) in reconcile_nap_stability(
            pan_up,
            &mut state.nap_pending_verify,
            &mut state.nap_backoff,
            now,
        ) {
            let msg = "BT Tethering dropped by phone (enable Bluetooth Tethering + OPi-CP2AA Internet access on phone)".to_string();
            shared.status.lock().unwrap().bt_pan_last_error = Some(msg.clone());
            if attempt == 1 {
                tracing::warn!(
                    attempt,
                    retry_in_s = next_wait.as_secs(),
                    error = %msg,
                    "bt: Network1 NAP dropped immediately after connect"
                );
            } else {
                tracing::debug!(
                    attempt,
                    retry_in_s = next_wait.as_secs(),
                    "bt: Network1 NAP short-lived drop backed off"
                );
            }
            if aa_streaming && attempt == BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING {
                tracing::info!(
                    attempt,
                    "bt: pausing unsolicited Network1 NAP retries while AA streams (resumes on AA exit, reconnect, or Retry BT Net)"
                );
            }
        }

        for dev in candidates.iter().filter(|c| c.connected) {
            let conn_for = state
                .connected_since
                .get(&dev.path)
                .map(|&since| Instant::now().saturating_duration_since(since));

            if should_try_connected_hfp(hfp_up, dev.connected, dev.has_hfp_ag, conn_for)
                && state.hfp_conn_backoff.should_try(&dev.path, Instant::now())
            {
                match connect_hfp_ag(conn, &dev.path).await {
                    Ok(profile) => {
                        state
                            .hfp_conn_backoff
                            .record_success(&dev.path, Instant::now());
                        hfp_up = true;
                        tracing::info!(
                            device = ?dev.label,
                            profile,
                            "bt: ConnectProfile HFP succeeded"
                        );
                    }
                    Err(err) => {
                        let next_wait = state
                            .hfp_conn_backoff
                            .record_failure(&dev.path, Instant::now());
                        if state.hfp_conn_backoff.failure_count(&dev.path) == 1 {
                            tracing::warn!(
                                device = ?dev.label,
                                error = %err,
                                retry_in_s = next_wait.as_secs(),
                                "bt: ConnectProfile HFP failed"
                            );
                        } else {
                            tracing::debug!(
                                device = ?dev.label,
                                error = %err,
                                retry_in_s = next_wait.as_secs(),
                                "bt: ConnectProfile HFP deferred by backoff"
                            );
                        }
                    }
                }
            }

            let has_nap_service = dev.has_nap || dev.has_hfp_ag;
            let nap_failures = state.nap_backoff.failure_count(&dev.path);
            if should_try_connected_nap(
                pan_up,
                dev.connected,
                has_nap_service,
                aa_handover_active,
                aa_streaming,
                nap_failures,
                force_pan_retry,
                conn_for,
            ) && (force_pan_retry || state.nap_backoff.should_try(&dev.path, Instant::now()))
            {
                match connect_bt_nap(conn, &dev.path).await {
                    Ok(iface) => {
                        state
                            .nap_pending_verify
                            .insert(dev.path.clone(), Instant::now());
                        state.last_nap_error.remove(&dev.path);
                        state.last_nap_formatted_error.remove(&dev.path);
                        pan_up = true;
                        {
                            let mut st = shared.status.lock().unwrap();
                            st.bt_pan_connected = true;
                            st.bt_pan_iface = iface
                                .clone()
                                .or_else(|| detect_bt_pan_iface(Path::new("/sys/class/net")));
                            st.bt_pan_last_error = None;
                        }
                        tracing::info!(device = ?dev.label, ?iface, "bt: Network1 NAP connected");
                    }
                    Err(err_str) => {
                        let next_wait = state.nap_backoff.record_failure(&dev.path, Instant::now());
                        let attempt = state.nap_backoff.failure_count(&dev.path);
                        let err_changed = state
                            .last_nap_error
                            .insert(dev.path.clone(), err_str.clone())
                            .as_deref()
                            != Some(err_str.as_str());
                        let bt_journal = if attempt == 1 || err_changed || attempt % 6 == 0 {
                            Some(capture_bt_pan_journal_summary().await)
                        } else {
                            None
                        };
                        let formatted_err = if let Some(journal) = bt_journal.as_deref() {
                            let formatted =
                                format_bt_pan_last_error_with_journal(&err_str, Some(journal));
                            state
                                .last_nap_formatted_error
                                .insert(dev.path.clone(), formatted.clone());
                            formatted
                        } else {
                            state
                                .last_nap_formatted_error
                                .get(&dev.path)
                                .cloned()
                                .unwrap_or_else(|| format_bt_pan_last_error(&err_str))
                        };
                        shared.status.lock().unwrap().bt_pan_last_error =
                            Some(formatted_err.clone());
                        if attempt == 1 || err_changed {
                            tracing::warn!(
                                device = ?dev.label,
                                attempt,
                                error = %formatted_err,
                                retry_in_s = next_wait.as_secs(),
                                bt_journal = %bt_journal.as_deref().unwrap_or("<skipped>"),
                                "bt: Network1 NAP failed"
                            );
                        } else if attempt % 6 == 0 {
                            tracing::info!(
                                device = ?dev.label,
                                attempt,
                                error = %formatted_err,
                                retry_in_s = next_wait.as_secs(),
                                "bt: Network1 NAP retry failed"
                            );
                        } else {
                            tracing::debug!(
                                device = ?dev.label,
                                attempt,
                                error = %formatted_err,
                                retry_in_s = next_wait.as_secs(),
                                "bt: Network1 NAP deferred by backoff"
                            );
                        }
                        if aa_streaming && attempt == BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING {
                            tracing::info!(
                                device = ?dev.label,
                                attempt,
                                "bt: pausing unsolicited Network1 NAP retries while AA streams (resumes on AA exit, reconnect, or Retry BT Net)"
                            );
                        }
                    }
                }
            }
        }

        if sync_hfp_offline_backoff_with_link(&mut state.hfp_offline_backoff, hfp_up, aa_busy) {
            state.last_hfp_offline_error.clear();
        }

        for dev in &candidates {
            if should_try_offline_hfp(
                certs_ready,
                aa_busy,
                hfp_up,
                any_connected,
                dev.connected,
                dev.has_hfp_ag,
            ) && state
                .hfp_offline_backoff
                .should_try(&dev.path, Instant::now())
            {
                let first_try = state.hfp_offline_backoff.failure_count(&dev.path) == 0;
                if first_try {
                    tracing::info!(device = ?dev.label, "bt: attempting HFP pocket reconnect");
                }
                match connect_hfp_ag(conn, &dev.path).await {
                    Ok(profile) => {
                        state
                            .hfp_offline_backoff
                            .record_success(&dev.path, Instant::now());
                        state.last_hfp_offline_error.remove(&dev.path);
                        tracing::info!(
                            device = ?dev.label,
                            profile,
                            "bt: ConnectProfile HFP pocket reconnect succeeded"
                        );
                        break;
                    }
                    Err(err) => {
                        let next_wait = state
                            .hfp_offline_backoff
                            .record_failure(&dev.path, Instant::now());
                        let attempt = state.hfp_offline_backoff.failure_count(&dev.path);
                        let err_changed = state
                            .last_hfp_offline_error
                            .insert(dev.path.clone(), err.clone())
                            .as_deref()
                            != Some(err.as_str());
                        if attempt <= 3 || attempt % 5 == 0 || err_changed {
                            tracing::info!(
                                device = ?dev.label,
                                attempt,
                                error = %err,
                                retry_in_s = next_wait.as_secs(),
                                "bt: HFP pocket reconnect failed; scheduled retry"
                            );
                        } else {
                            tracing::debug!(
                                device = ?dev.label,
                                attempt,
                                error = %err,
                                retry_in_s = next_wait.as_secs(),
                                "bt: HFP pocket reconnect deferred by backoff"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn rfcomm_protobuf_framing_and_roundtrip() {
        let req = WifiStartRequest {
            ip_address: "192.168.50.1".into(),
            port: 5288,
        };
        let wire = encode_rfcomm_frame(BT_MSG_WIFI_START_REQUEST, &req);
        let mut def = RfcommDeframer::default();
        def.push(&wire[..3]);
        assert!(def.next_frame().unwrap().is_none());
        def.push(&wire[3..]);
        let (id, payload) = def.next_frame().unwrap().unwrap();
        assert_eq!(id, BT_MSG_WIFI_START_REQUEST);
        assert_eq!(WifiStartRequest::decode(payload.as_slice()).unwrap(), req);

        let rsp = WifiInfoResponse {
            ssid: "OPi-CP2AA".into(),
            key: "88888888".into(),
            bssid: "AA:BB:CC:DD:EE:FF".into(),
            security_mode: SECURITY_WPA2_PERSONAL,
            access_point_type: AP_TYPE_DYNAMIC,
        };
        let wire2 = encode_rfcomm_frame(BT_MSG_WIFI_INFO_RESPONSE, &rsp);
        def.push(&wire2);
        let (id2, payload2) = def.next_frame().unwrap().unwrap();
        assert_eq!(id2, BT_MSG_WIFI_INFO_RESPONSE);
        assert_eq!(WifiInfoResponse::decode(payload2.as_slice()).unwrap(), rsp);
    }

    #[test]
    fn uppercase_bssid_and_hostapd_parsing() {
        assert_eq!(
            format_bssid_upper("dc:a6:32:e7:5a:fe\n").as_deref(),
            Some("DC:A6:32:E7:5A:FE")
        );
        assert_eq!(
            format_bssid_upper("de-ad-be-ef-00-01").as_deref(),
            Some("DE:AD:BE:EF:00:01")
        );
        assert_eq!(format_bssid_upper("invalid"), None);

        let dir = std::env::temp_dir().join(format!("cp2aa-bt-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hostapd = dir.join("hostapd.conf");
        let mac = dir.join("address");
        std::fs::write(
            &hostapd,
            "interface=wlan0\nssid=MG3-5G\nwpa_passphrase=secret99\n",
        )
        .unwrap();
        std::fs::write(&mac, "02:11:22:ab:cd:ef\n").unwrap();

        assert_eq!(
            read_hostapd_wifi(&hostapd),
            ("MG3-5G".into(), "secret99".into())
        );
        assert_eq!(read_wlan_bssid(&mac), "02:11:22:AB:CD:EF");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn aa_wireless_handshake_exchanges_all_five_messages() {
        struct MockPeer {
            rx: Cursor<Vec<u8>>,
            tx: Vec<u8>,
        }
        impl Read for MockPeer {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.rx.read(buf)
            }
        }
        impl Write for MockPeer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.tx.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!("cp2aa-bt-hs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hostapd = dir.join("hostapd.conf");
        let mac = dir.join("address");
        std::fs::write(&hostapd, "ssid=OPi-5G\nwpa_passphrase=88888888\n").unwrap();
        std::fs::write(&mac, "12:34:56:78:9a:bc\n").unwrap();

        let mut phone_frames = Vec::new();
        phone_frames.extend_from_slice(&encode_rfcomm_frame(
            BT_MSG_WIFI_START_RESPONSE,
            &WifiStartResponse {
                ip_address: Some("192.168.50.1".into()),
                port: Some(5288),
                status: 0,
            },
        ));
        phone_frames.extend_from_slice(&encode_rfcomm_frame(
            BT_MSG_WIFI_INFO_REQUEST,
            &WifiInfoRequest {},
        ));
        phone_frames.extend_from_slice(&encode_rfcomm_frame(
            BT_MSG_WIFI_CONNECT_STATUS,
            &WifiConnectStatus { status: 0 },
        ));

        let mut peer = MockPeer {
            rx: Cursor::new(phone_frames),
            tx: Vec::new(),
        };
        let mut session = AaWirelessBtSession::with_paths("192.168.50.1", 5288, &hostapd, &mac);
        let mut stages = Vec::new();
        run_aa_rfcomm_loop(&mut peer, &mut session, &|| false, &mut |s| {
            stages.push(s.to_string())
        })
        .unwrap();

        assert_eq!(
            stages,
            vec![
                "wifi_start_sent",
                "wifi_start_acked",
                "wifi_info_sent",
                "wifi_connecting_5288"
            ]
        );

        let mut def = RfcommDeframer::default();
        def.push(&peer.tx);
        let (m1, p1) = def.next_frame().unwrap().unwrap();
        assert_eq!(m1, BT_MSG_WIFI_START_REQUEST);
        assert_eq!(
            WifiStartRequest::decode(p1.as_slice()).unwrap(),
            WifiStartRequest {
                ip_address: "192.168.50.1".into(),
                port: 5288
            }
        );

        let (m2, p2) = def.next_frame().unwrap().unwrap();
        assert_eq!(m2, BT_MSG_WIFI_INFO_RESPONSE);
        assert_eq!(
            WifiInfoResponse::decode(p2.as_slice()).unwrap(),
            WifiInfoResponse {
                ssid: "OPi-5G".into(),
                key: "88888888".into(),
                bssid: "12:34:56:78:9A:BC".into(),
                security_mode: SECURITY_WPA2_PERSONAL,
                access_point_type: AP_TYPE_DYNAMIC,
            }
        );
        assert!(def.next_frame().unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hfp_hf_client_completes_slc_with_and_without_three_way_and_codec() {
        // Case 1: AG advertises 3-way calling + codec negotiation (bit 0 & bit 9 in +BRSF: 1023)
        let mut hfp = HfpHfClient::default();
        assert_eq!(hfp.initial_command(), b"AT+BRSF=176\r");
        assert!(!hfp.is_ready());

        let (reply, done) = hfp.feed(b"\r\n+BRSF: 1023\r\n\r\nOK\r\n");
        assert!(!done);
        assert!(hfp.three_way());
        assert_eq!(hfp.ag_features(), 1023);
        assert_eq!(reply, b"AT+BAC=1,2\r");

        let (reply, done) = hfp.feed(b"\r\nOK\r\n");
        assert!(!done);
        assert_eq!(reply, b"AT+CIND=?\r");

        let (reply, done) = hfp.feed(b"\r\n+CIND: (\"service\",(0,1))\r\n\r\nOK\r\n");
        assert!(!done);
        assert_eq!(reply, b"AT+CIND?\r");

        let (reply, done) = hfp.feed(b"\r\n+CIND: 1,0,0,0,5,0,5\r\n\r\nOK\r\n");
        assert!(!done);
        assert_eq!(reply, b"AT+CMER=3,0,0,1\r");

        let (reply, done) = hfp.feed(b"\r\nOK\r\n");
        assert!(!done);
        assert_eq!(reply, b"AT+CHLD=?\r");

        let (reply, done) = hfp.feed(b"\r\n+CHLD: (0,1,2)\r\n\r\nOK\r\n");
        assert!(done);
        assert!(hfp.is_ready());
        assert_eq!(reply, b"AT+VGS=15\r");

        let (reply, done) = hfp.feed(b"\r\nOK\r\n");
        assert!(!done);
        assert_eq!(reply, b"AT+VGM=15\r");

        let (reply, done) = hfp.feed(b"\r\nOK\r\n");
        assert!(!done);
        assert_eq!(reply, b"AT+NREC=0\r");

        let (reply, done) = hfp.feed(b"\r\nOK\r\n");
        assert!(!done);
        assert!(reply.is_empty());

        // Post-SLC codec negotiation (+BCS) & defensive AT+ handling
        let (reply, done) = hfp.feed(b"\r\n+BCS: 2\r\n");
        assert!(!done);
        assert_eq!(reply, b"AT+BCS=2\r");
        let (reply, _) = hfp.feed(b"\r\nOK\r\nAT+VGS=10\r");
        assert_eq!(reply, b"\r\nOK\r\n");

        // Case 2: AG does not advertise 3-way calling (+BRSF: 0) -> SLC ends after AT+CMER
        let mut hfp2 = HfpHfClient::default();
        let (r1, d1) = hfp2.feed(b"+BRSF: 0\r\nOK\r\n");
        assert!(!d1 && !hfp2.three_way());
        assert_eq!(r1, b"AT+CIND=?\r");
        let (r2, d2) = hfp2.feed(b"OK\r\n");
        assert!(!d2 && r2 == b"AT+CIND?\r");
        let (r3, d3) = hfp2.feed(b"OK\r\n");
        assert!(!d3 && r3 == b"AT+CMER=3,0,0,1\r");
        let (r4, d4) = hfp2.feed(b"OK\r\n");
        assert!(d4 && hfp2.is_ready() && r4 == b"AT+VGS=15\r");
        let (r5, _) = hfp2.feed(b"ERROR\r\n");
        assert_eq!(r5, b"AT+VGM=15\r");
        let (r6, _) = hfp2.feed(b"OK\r\n");
        assert_eq!(r6, b"AT+NREC=0\r");
    }

    #[test]
    fn aa_sdp_record_includes_public_browse_root_and_serial_profile() {
        assert!(AA_SDP_RECORD.contains("4de17a00-52cb-11e6-bdf4-0800200c9a66"));
        assert!(AA_SDP_RECORD.contains("id=\"0x0005\""));
        assert!(AA_SDP_RECORD.contains("0x1002"));
        assert!(AA_SDP_RECORD.contains("id=\"0x0009\""));
        assert!(AA_SDP_RECORD.contains("0x0102"));
    }

    #[test]
    fn hfp_hf_and_nap_gating_and_backoff_cadences() {
        // Connected HFP needs dev.connected, !hfp_active, has_hfp_ag, >=2s settle
        assert!(!should_try_connected_hfp(
            false,
            false,
            true,
            Some(Duration::from_secs(5))
        ));
        assert!(!should_try_connected_hfp(
            true,
            true,
            true,
            Some(Duration::from_secs(5))
        ));
        assert!(!should_try_connected_hfp(
            false,
            true,
            false,
            Some(Duration::from_secs(5))
        ));
        assert!(!should_try_connected_hfp(
            false,
            true,
            true,
            Some(Duration::from_secs(1))
        ));
        assert!(should_try_connected_hfp(
            false,
            true,
            true,
            Some(Duration::from_secs(2))
        ));

        // Connected NAP needs dev.connected, !pan_up, !aa_handover_active, has_nap||has_hfp_ag, >=2s settle (unless force_retry),
        // and pauses unsolicited attempts at >=4 failures while AA is actively streaming.
        assert!(!should_try_connected_nap(
            false,
            false,
            true,
            false,
            false,
            0,
            false,
            Some(Duration::from_secs(10))
        ));
        assert!(!should_try_connected_nap(
            true,
            true,
            true,
            false,
            false,
            0,
            true,
            Some(Duration::from_secs(10))
        ));
        assert!(!should_try_connected_nap(
            false,
            true,
            false,
            false,
            false,
            0,
            true,
            Some(Duration::from_secs(10))
        ));
        assert!(!should_try_connected_nap(
            false,
            true,
            true,
            true,
            false,
            0,
            true,
            Some(Duration::from_secs(10))
        ));
        assert!(!should_try_connected_nap(
            false,
            true,
            true,
            false,
            false,
            0,
            false,
            Some(Duration::from_secs(1))
        ));
        assert!(should_try_connected_nap(
            false,
            true,
            true,
            false,
            false,
            0,
            true,
            Some(Duration::from_secs(1))
        ));
        assert!(should_try_connected_nap(
            false,
            true,
            true,
            false,
            false,
            0,
            false,
            Some(Duration::from_secs(2))
        ));
        // While streaming, attempts 1..=4 (failures 0..=3) are allowed; failure_count >= 4 pauses auto retries unless forced or streaming stops.
        assert!(should_try_connected_nap(
            false,
            true,
            true,
            false,
            true,
            BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING - 1,
            false,
            Some(Duration::from_secs(10))
        ));
        assert!(!should_try_connected_nap(
            false,
            true,
            true,
            false,
            true,
            BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING,
            false,
            Some(Duration::from_secs(10))
        ));
        assert!(should_try_connected_nap(
            false,
            true,
            true,
            false,
            true,
            BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING,
            true,
            Some(Duration::from_secs(10))
        ));
        assert!(should_try_connected_nap(
            false,
            true,
            true,
            false,
            false,
            BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING,
            false,
            Some(Duration::from_secs(10))
        ));

        // Offline HFP pocket reconnect only when certs ready, !aa_busy, !hfp_active, !any_connected, !dev_connected
        assert!(!should_try_offline_hfp(
            false, false, false, false, false, true
        ));
        assert!(!should_try_offline_hfp(
            true, true, false, false, false, true
        ));
        assert!(!should_try_offline_hfp(
            true, false, true, false, false, true
        ));
        assert!(!should_try_offline_hfp(
            true, false, false, true, false, true
        ));
        assert!(should_try_offline_hfp(
            true, false, false, false, false, true
        ));

        let dev = "/org/bluez/hci0/dev_10_16_B1_CA_F4_BA";
        let t0 = Instant::now();
        let mut hfp_conn = ConnectBackoffTracker::with_limits(
            BT_HFP_CONNECTED_BASE_INTERVAL,
            BT_HFP_CONNECTED_MAX_BACKOFF,
        );
        assert_eq!(hfp_conn.failure_count(dev), 0);
        assert_eq!(hfp_conn.record_failure(dev, t0), Duration::from_secs(15));
        assert_eq!(hfp_conn.failure_count(dev), 1);
        assert_eq!(
            hfp_conn.record_failure(dev, t0 + Duration::from_secs(15)),
            Duration::from_secs(30)
        );
        assert_eq!(
            hfp_conn.record_failure(dev, t0 + Duration::from_secs(45)),
            Duration::from_secs(60)
        );
        assert_eq!(
            hfp_conn.record_failure(dev, t0 + Duration::from_secs(105)),
            Duration::from_secs(60)
        );

        let mut hfp_off = ConnectBackoffTracker::with_schedule(BT_HFP_OFFLINE_SCHEDULE_SECS);
        let mut cursor = t0;
        for &expected_s in &[3u64, 3, 4, 5, 5, 8, 10, 15, 20, 30, 30] {
            let step = hfp_off.record_failure(dev, cursor);
            assert_eq!(step, Duration::from_secs(expected_s));
            assert!(!hfp_off.should_try(
                dev,
                cursor + Duration::from_secs(expected_s.saturating_sub(1))
            ));
            cursor += step;
            assert!(hfp_off.should_try(dev, cursor));
        }
    }

    #[test]
    fn cert_guard_and_connect_profile_backoff_progression() {
        let mut st = AaStatus::default();
        assert!(!aa_wireless_certs_ready(&st));
        st.cert_installed = true;
        assert!(aa_wireless_certs_ready(&st));

        let mut tracker = ConnectBackoffTracker::default();
        let dev = "/org/bluez/hci0/dev_11_22_33_44_55_66";
        let t0 = Instant::now();
        assert!(tracker.should_try(dev, t0));

        assert_eq!(tracker.record_failure(dev, t0), Duration::from_secs(30));
        assert!(!tracker.should_try(dev, t0 + Duration::from_secs(29)));
        assert!(tracker.should_try(dev, t0 + Duration::from_secs(30)));

        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(tracker.record_failure(dev, t1), Duration::from_secs(60));
        assert_eq!(tracker.record_failure(dev, t1), Duration::from_secs(120));
        assert_eq!(tracker.record_failure(dev, t1), Duration::from_secs(240));
        assert_eq!(tracker.record_failure(dev, t1), Duration::from_secs(300));
        assert_eq!(tracker.record_failure(dev, t1), Duration::from_secs(300));

        // Success resets failure counter back to the 30s base cadence.
        let t2 = t1 + Duration::from_secs(300);
        tracker.record_success(dev, t2);
        assert!(!tracker.should_try(dev, t2 + Duration::from_secs(29)));
        assert!(tracker.should_try(dev, t2 + Duration::from_secs(30)));
        assert_eq!(
            tracker.record_failure(dev, t2 + Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn detect_bt_pan_iface_checks_bnep_operstate_and_carrier() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("cp2aa-bnep-test-{}-{nanos}", std::process::id()));

        // 1. Non-bnep `up` and `bnep0` down+carrier=0 -> None
        let dir1 = root.join("case1");
        std::fs::create_dir_all(dir1.join("eth0")).unwrap();
        std::fs::write(dir1.join("eth0/operstate"), "up\n").unwrap();
        std::fs::create_dir_all(dir1.join("bnep0")).unwrap();
        std::fs::write(dir1.join("bnep0/operstate"), "down\n").unwrap();
        std::fs::write(dir1.join("bnep0/carrier"), "0\n").unwrap();
        assert_eq!(super::detect_bt_pan_iface(&dir1), None);

        // 2. `bnep0` operstate=unknown with carrier=1 -> Some("bnep0")
        let dir2 = root.join("case2");
        std::fs::create_dir_all(dir2.join("bnep0")).unwrap();
        std::fs::write(dir2.join("bnep0/operstate"), "unknown\n").unwrap();
        std::fs::write(dir2.join("bnep0/carrier"), "1\n").unwrap();
        assert_eq!(super::detect_bt_pan_iface(&dir2).as_deref(), Some("bnep0"));

        // 3. `bnep0` down+carrier=0 alongside `bnep1` operstate=up -> Some("bnep1")
        let dir3 = root.join("case3");
        std::fs::create_dir_all(dir3.join("bnep0")).unwrap();
        std::fs::write(dir3.join("bnep0/operstate"), "down\n").unwrap();
        std::fs::write(dir3.join("bnep0/carrier"), "0\n").unwrap();
        std::fs::create_dir_all(dir3.join("bnep1")).unwrap();
        std::fs::write(dir3.join("bnep1/operstate"), "up\n").unwrap();
        assert_eq!(super::detect_bt_pan_iface(&dir3).as_deref(), Some("bnep1"));

        #[cfg(unix)]
        {
            // 4. `bnep0` enslaved to live `br-pan` (`master -> ../br-pan`) -> Some("br-pan")
            let dir4 = root.join("case4");
            std::fs::create_dir_all(dir4.join("br-pan")).unwrap();
            std::fs::write(dir4.join("br-pan/operstate"), "up\n").unwrap();
            std::fs::create_dir_all(dir4.join("bnep0")).unwrap();
            std::fs::write(dir4.join("bnep0/operstate"), "unknown\n").unwrap();
            std::fs::write(dir4.join("bnep0/carrier"), "1\n").unwrap();
            std::os::unix::fs::symlink("../br-pan", dir4.join("bnep0/master")).unwrap();
            assert_eq!(super::detect_bt_pan_iface(&dir4).as_deref(), Some("br-pan"));

            // 5. `br-pan` down while `bnep0` is up -> falls back to standalone `bnep0`
            std::fs::write(dir4.join("br-pan/operstate"), "down\n").unwrap();
            std::fs::write(dir4.join("br-pan/carrier"), "0\n").unwrap();
            assert_eq!(super::detect_bt_pan_iface(&dir4).as_deref(), Some("bnep0"));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bt_pan_nap_backoff_progression_and_reset() {
        let mut tracker = super::ConnectBackoffTracker::with_schedule(super::BT_NAP_SCHEDULE_SECS);
        let dev = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF";
        let t0 = std::time::Instant::now();

        // [5, 10, 15, 30]s backoff progression + steady 30s ceiling
        assert!(tracker.should_try(dev, t0));
        let mut cursor = t0;
        for &expected_s in &[5u64, 10, 15, 30, 30] {
            assert_eq!(
                tracker.record_failure(dev, cursor),
                Duration::from_secs(expected_s)
            );
            assert!(!tracker.should_try(
                dev,
                cursor + Duration::from_secs(expected_s.saturating_sub(1))
            ));
            cursor += Duration::from_secs(expected_s);
            assert!(tracker.should_try(dev, cursor));
        }
        assert_eq!(tracker.failure_count(dev), 5);

        // Exiting AA streaming (true -> false) resets paused (>= 4 failures) tracker immediately.
        assert!(!super::sync_nap_backoff_on_aa_streaming(
            true,
            true,
            &mut tracker
        ));
        assert_eq!(tracker.failure_count(dev), 5);
        assert!(super::sync_nap_backoff_on_aa_streaming(
            true,
            false,
            &mut tracker
        ));
        assert_eq!(tracker.failure_count(dev), 0);

        // Rebuild failures to verify 1s debounce on `consume_pan_retry_request`.
        let t_retry = cursor + Duration::from_secs(5);
        assert_eq!(tracker.record_failure(dev, t_retry), Duration::from_secs(5));
        let retry_flag = AtomicBool::new(false);
        let mut last_manual = None;
        assert!(!super::consume_pan_retry_request(
            &retry_flag,
            &mut tracker,
            &mut last_manual,
            t_retry,
        ));
        assert_eq!(tracker.failure_count(dev), 1);

        // First manual tap executes immediately and clears backoff.
        retry_flag.store(true, Ordering::Release);
        assert!(super::consume_pan_retry_request(
            &retry_flag,
            &mut tracker,
            &mut last_manual,
            t_retry + Duration::from_millis(100),
        ));
        assert!(!retry_flag.load(Ordering::Acquire));
        assert_eq!(tracker.failure_count(dev), 0);
        assert!(tracker.should_try(dev, t_retry + Duration::from_millis(100)));
        assert_eq!(
            tracker.record_failure(dev, t_retry + Duration::from_millis(100)),
            Duration::from_secs(5)
        );

        // Duplicate tap within 1s is debounced without clearing backoff or resetting attempts.
        retry_flag.store(true, Ordering::Release);
        assert!(!super::consume_pan_retry_request(
            &retry_flag,
            &mut tracker,
            &mut last_manual,
            t_retry + Duration::from_millis(900),
        ));
        assert!(!retry_flag.load(Ordering::Acquire));
        assert_eq!(tracker.failure_count(dev), 1);

        // Once >=1s has elapsed since last accepted manual tap, retry fires and resets backoff.
        retry_flag.store(true, Ordering::Release);
        assert!(super::consume_pan_retry_request(
            &retry_flag,
            &mut tracker,
            &mut last_manual,
            t_retry + Duration::from_millis(1100),
        ));
        assert_eq!(tracker.failure_count(dev), 0);

        assert!(super::is_invalid_args_dbus_error(
            "org.bluez.Error.InvalidArguments: Invalid arguments in method call"
        ));
        assert!(!super::is_invalid_args_dbus_error(
            "org.bluez.Error.Failed: Input/output error"
        ));
    }

    #[test]
    fn bt_pan_error_formatting_journal_filter_and_hfp_fallback() {
        assert_eq!(
            super::format_bt_pan_last_error("org.bluez.Error.Failed: Input/output error"),
            "Input/output error (enable Bluetooth Tethering + OPi-CP2AA Internet access on phone)"
        );
        assert_eq!(
            super::format_bt_pan_last_error(
                "bnep: Could not bring up bnep0: Cannot assign requested address(99)"
            ),
            "Local BT BNEP MAC invalid (Cannot assign requested address / EADDRNOTAVAIL 99; check unicast hci0 BD_ADDR)"
        );
        assert_eq!(
            super::format_bt_pan_last_error_with_journal(
                "org.bluez.Error.Failed: Input/output error",
                Some("Nov 20 11:46:03 opi-cp2aa bluetoothd[365]: profiles/network/bnep.c:bnep_if_up() bnep: Could not bring up bnep0: Cannot assign requested address(99)")
            ),
            "Local BT BNEP MAC invalid (Cannot assign requested address / EADDRNOTAVAIL 99; check unicast hci0 BD_ADDR)"
        );
        assert_eq!(
            super::format_bt_pan_last_error_with_journal(
                "org.bluez.Error.Failed: Input/output error",
                Some("Nov 20 11:46:03 opi-cp2aa bluetoothd[365]: profiles/network/connection.c:bnep_conn_cb() connect failed Input/output error")
            ),
            "Input/output error (enable Bluetooth Tethering + OPi-CP2AA Internet access on phone)"
        );
        assert_eq!(
            super::format_bt_pan_last_error("org.bluez.Error.NotReady: Resource Not Ready"),
            "org.bluez.Error.NotReady: Resource Not Ready"
        );

        assert_eq!(
            super::extract_bluetooth_pan_journal_lines(" unrelated log\nstarting bluetoothd\n"),
            "<none>"
        );
        let sample = "\
line 0 noise
bluetoothd: bnep0 disconnected
bluetoothd: network setup 1
bluetoothd: panu bridge 2
bluetoothd: unrelated line
bluetoothd: network setup 3
bluetoothd: bnep0 err 4
bluetoothd: pan failed 5
bluetoothd: network final 6
bluetoothd: bnep0 final 7
";
        assert_eq!(
            super::extract_bluetooth_pan_journal_lines(sample),
            "bluetoothd: panu bridge 2 | bluetoothd: network setup 3 | bluetoothd: bnep0 err 4 | bluetoothd: pan failed 5 | bluetoothd: network final 6 | bluetoothd: bnep0 final 7"
        );

        assert!(super::should_fallback_to_hfp_hf_uuid(
            "org.bluez.Error.NotAvailable: Operation currently not available"
        ));
        assert!(super::should_fallback_to_hfp_hf_uuid(
            "org.bluez.Error.DoesNotExist: Does Not Exist"
        ));
        assert!(super::should_fallback_to_hfp_hf_uuid(
            "org.bluez.Error.InvalidArguments: Invalid arguments in method call"
        ));
        assert!(!super::should_fallback_to_hfp_hf_uuid(
            "org.bluez.Error.Failed: Input/output error"
        ));
        assert!(!super::should_fallback_to_hfp_hf_uuid(
            "org.bluez.Error.AlreadyConnected: Already Connected"
        ));
    }

    #[test]
    fn hfp_offline_backoff_preserved_across_acl_flicker_until_link_ready() {
        let mut hfp_off =
            super::ConnectBackoffTracker::with_schedule(super::BT_HFP_OFFLINE_SCHEDULE_SECS);
        let dev = "/org/bluez/hci0/dev_11_22_33_44_55_66";
        let t0 = Instant::now();
        assert_eq!(hfp_off.record_failure(dev, t0), Duration::from_secs(3));
        assert_eq!(
            hfp_off.record_failure(dev, t0 + Duration::from_secs(3)),
            Duration::from_secs(3)
        );
        assert_eq!(
            hfp_off.record_failure(dev, t0 + Duration::from_secs(6)),
            Duration::from_secs(4)
        );
        assert_eq!(hfp_off.failure_count(dev), 3);

        // Next due time reflects the 4s backoff cleanly.
        assert_eq!(
            hfp_off.next_due_after(t0 + Duration::from_secs(7)),
            Some(Duration::from_secs(3))
        );

        // Transient ACL flicker (neither HFP SLC nor AA session up) preserves accumulated backoff.
        assert!(!super::sync_hfp_offline_backoff_with_link(
            &mut hfp_off,
            false,
            false
        ));
        assert_eq!(hfp_off.failure_count(dev), 3);

        // Reset occurs once HFP SLC comes up, or once AA session becomes active.
        assert!(super::sync_hfp_offline_backoff_with_link(
            &mut hfp_off,
            true,
            false
        ));
        assert_eq!(hfp_off.failure_count(dev), 0);

        assert_eq!(hfp_off.record_failure(dev, t0), Duration::from_secs(3));
        assert!(super::sync_hfp_offline_backoff_with_link(
            &mut hfp_off,
            false,
            true
        ));
        assert_eq!(hfp_off.failure_count(dev), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bluez_poll_state_next_wakeup_delay_avoids_overshoot() {
        let mut state = super::linux::BluezPollState::default();
        let dev = "/org/bluez/hci0/dev_11_22_33_44_55_66";
        let t0 = Instant::now();

        // With no active timers, default_poll is clamped inside 250ms..=5s.
        assert_eq!(
            state.next_wakeup_delay(t0, Duration::from_secs(5), false),
            Duration::from_secs(5)
        );
        assert_eq!(
            state.next_wakeup_delay(t0, Duration::from_millis(500), false),
            Duration::from_millis(500)
        );
        assert_eq!(
            state.next_wakeup_delay(t0, Duration::from_millis(100), false),
            Duration::from_millis(250)
        );

        // An HFP offline failure scheduling a 3s retry wakes at 3s rather than overshooting to 5s.
        assert_eq!(
            state.hfp_offline_backoff.record_failure(dev, t0),
            Duration::from_secs(3)
        );
        assert_eq!(
            state.next_wakeup_delay(t0, Duration::from_secs(5), false),
            Duration::from_secs(3)
        );
        assert_eq!(
            state.next_wakeup_delay(
                t0 + Duration::from_millis(2950),
                Duration::from_secs(5),
                false
            ),
            Duration::from_millis(250)
        );

        // Reset HFP offline timer to isolate NAP streaming cap wakeup suppression.
        state.hfp_offline_backoff.clear();
        let mut cursor = t0;
        for &step_s in &[5u64, 10, 15] {
            assert_eq!(
                state.nap_backoff.record_failure(dev, cursor),
                Duration::from_secs(step_s)
            );
            cursor += Duration::from_secs(step_s);
        }
        // Failure 3 (< 4) still wakes early while streaming when 2s remain before the 4th attempt.
        assert_eq!(state.nap_backoff.failure_count(dev), 3);
        assert_eq!(
            state.next_wakeup_delay(
                cursor - Duration::from_secs(2),
                Duration::from_secs(5),
                true
            ),
            Duration::from_secs(2)
        );

        // Failure 4 (>= BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING) suppresses early NAP wakeups while streaming.
        assert_eq!(
            state.nap_backoff.record_failure(dev, cursor),
            Duration::from_secs(30)
        );
        assert_eq!(state.nap_backoff.failure_count(dev), 4);
        assert_eq!(
            state.next_wakeup_delay(
                cursor + Duration::from_secs(28),
                Duration::from_secs(5),
                true
            ),
            Duration::from_secs(5)
        );
        // Once AA stops streaming, remaining NAP timer wakes promptly at 2s.
        assert_eq!(
            state.next_wakeup_delay(
                cursor + Duration::from_secs(28),
                Duration::from_secs(5),
                false
            ),
            Duration::from_secs(2)
        );

        // Stage 2 AA reconnect deadline schedules an early wakeup <= deadline without overshoot.
        state.nap_backoff.clear();
        let t_rec = cursor + Duration::from_secs(40);
        state.aa_reconnect_deadline = Some(t_rec + Duration::from_millis(1200));
        assert_eq!(
            state.next_wakeup_delay(t_rec, Duration::from_secs(5), false),
            Duration::from_millis(1200)
        );
        state.aa_reconnect_deadline = Some(t_rec);
        assert_eq!(
            state.next_wakeup_delay(
                t_rec + Duration::from_millis(50),
                Duration::from_secs(5),
                false
            ),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn aa_reconnect_stage1_retriggers_open_rfcomm_and_stage2_drops_all() {
        let aa_ret = Arc::new(AtomicBool::new(false));
        let hfp_ret = Arc::new(AtomicBool::new(false));
        let mut rmap = HashMap::new();
        rmap.insert(
            "aa:/org/bluez/hci0/dev_10_16_B1_CA_F4_BA".to_string(),
            aa_ret.clone(),
        );
        rmap.insert(
            "hfp:/org/bluez/hci0/dev_10_16_B1_CA_F4_BA".to_string(),
            hfp_ret.clone(),
        );

        let req = AtomicBool::new(false);
        assert!(!super::consume_aa_reconnect_request(&req));
        req.store(true, Ordering::Release);
        assert!(super::consume_aa_reconnect_request(&req));
        assert!(!super::consume_aa_reconnect_request(&req));

        assert_eq!(super::trigger_aa_rfcomm_retriggers(&rmap), 1);
        assert!(aa_ret.load(Ordering::Acquire));
        assert!(!hfp_ret.load(Ordering::Acquire));

        let aa_flag = Arc::new(AtomicBool::new(false));
        let hfp_flag = Arc::new(AtomicBool::new(false));
        let mut dmap = HashMap::new();
        dmap.insert(
            "aa:/org/bluez/hci0/dev_10_16_B1_CA_F4_BA".to_string(),
            aa_flag.clone(),
        );
        dmap.insert(
            "hfp:/org/bluez/hci0/dev_10_16_B1_CA_F4_BA".to_string(),
            hfp_flag.clone(),
        );
        assert_eq!(super::trigger_all_rfcomm_disconnects(&dmap), 2);
        assert!(aa_flag.load(Ordering::Relaxed));
        assert!(hfp_flag.load(Ordering::Relaxed));

        // Verify run_aa_rfcomm_loop_with_retrigger emits WifiStartRequest twice when triggered once.
        struct MockStream {
            reads_left: usize,
            tx: Vec<u8>,
        }
        impl Read for MockStream {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                if self.reads_left == 0 {
                    Ok(0)
                } else {
                    self.reads_left -= 1;
                    Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
                }
            }
        }
        impl Write for MockStream {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.tx.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut mock = MockStream {
            reads_left: 1,
            tx: Vec::new(),
        };
        let mut sess = AaWirelessBtSession::with_paths(
            "192.168.50.1",
            5288,
            "/nonexistent/hostapd",
            "/nonexistent/mac",
        );
        let retrigger_flag = AtomicBool::new(true);
        let mut stages = Vec::new();
        super::run_aa_rfcomm_loop_with_retrigger(
            &mut mock,
            &mut sess,
            &|| false,
            &|| retrigger_flag.swap(false, Ordering::AcqRel),
            &mut |s| stages.push(s.to_string()),
        )
        .unwrap();
        assert_eq!(stages, vec!["wifi_start_sent", "wifi_start_resent"]);
        let mut def = RfcommDeframer::default();
        def.push(&mock.tx);
        for _ in 0..2 {
            let (id, payload) = def.next_frame().unwrap().unwrap();
            assert_eq!(id, BT_MSG_WIFI_START_REQUEST);
            assert_eq!(
                WifiStartRequest::decode(payload.as_slice()).unwrap(),
                WifiStartRequest {
                    ip_address: "192.168.50.1".into(),
                    port: 5288
                }
            );
        }
        assert!(def.next_frame().unwrap().is_none());
    }

    #[test]
    fn bt_pan_nap_flap_escalates_backoff_while_stable_link_resets_it() {
        let mut nap_backoff =
            super::ConnectBackoffTracker::with_schedule(super::BT_NAP_SCHEDULE_SECS);
        let mut pending = HashMap::new();
        let dev = "/org/bluez/hci0/dev_10_16_B1_CA_F4_BA".to_string();
        let t0 = Instant::now();

        // Connect succeeded synchronously, then phone dropped BNEP 2s later (< BT_NAP_FLAP_WINDOW)
        pending.insert(dev.clone(), t0);
        assert!(super::reconcile_nap_stability(
            true,
            &mut pending,
            &mut nap_backoff,
            t0 + Duration::from_secs(2)
        )
        .is_empty());
        assert!(pending.contains_key(&dev));

        let flapped = super::reconcile_nap_stability(
            false,
            &mut pending,
            &mut nap_backoff,
            t0 + Duration::from_secs(3),
        );
        assert_eq!(flapped, vec![(dev.clone(), Duration::from_secs(5), 1)]);
        assert!(pending.is_empty());
        assert_eq!(nap_backoff.failure_count(&dev), 1);

        // Repeat flaps escalate through 10s -> 15s -> 30s -> auto-pause at 4 attempts
        for (idx, exp_wait) in [(2, 10u64), (3, 15), (4, 30)] {
            let ti = t0 + Duration::from_secs(idx * 20);
            pending.insert(dev.clone(), ti);
            let res = super::reconcile_nap_stability(
                false,
                &mut pending,
                &mut nap_backoff,
                ti + Duration::from_secs(1),
            );
            assert_eq!(
                res,
                vec![(dev.clone(), Duration::from_secs(exp_wait), idx as u32)]
            );
        }
        assert_eq!(nap_backoff.failure_count(&dev), 4);

        // Once interface stays up >= 15s, backoff resets to 0
        let t_ok = t0 + Duration::from_secs(100);
        pending.insert(dev.clone(), t_ok);
        assert!(super::reconcile_nap_stability(
            true,
            &mut pending,
            &mut nap_backoff,
            t_ok + super::BT_NAP_FLAP_WINDOW
        )
        .is_empty());
        assert!(pending.is_empty());
        assert_eq!(nap_backoff.failure_count(&dev), 0);
    }

    #[test]
    fn sanitize_sco_mtu_clamps_to_even_hci_range() {
        assert_eq!(super::sanitize_sco_mtu(0), 48);
        assert_eq!(super::sanitize_sco_mtu(24), 48);
        assert_eq!(super::sanitize_sco_mtu(48), 48);
        assert_eq!(super::sanitize_sco_mtu(121), 120);
        assert_eq!(super::sanitize_sco_mtu(240), 240);
        assert_eq!(super::sanitize_sco_mtu(512), 240);
    }

    #[test]
    fn bdaddr_le_formats_big_endian_mac() {
        assert_eq!(
            super::format_bdaddr_le(&[0x03, 0x3C, 0xB8, 0x5A, 0xB7, 0xAC]),
            "AC:B7:5A:B8:3C:03"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bluez_poll_state_wakes_for_retry_schedule() {
        let mut state = super::linux::BluezPollState::default();
        let now = Instant::now();
        state.aa_reconnect_next_retry = Some(now + Duration::from_millis(900));
        let wait = state.next_wakeup_delay(now, Duration::from_secs(5), false);
        assert!(wait <= Duration::from_millis(900));
    }

    #[test]
    fn sco_fallback_tx_samples_respects_mtu_bounds() {
        assert_eq!(super::sco_fallback_tx_samples(0), 24);
        assert_eq!(super::sco_fallback_tx_samples(48), 24);
        assert_eq!(super::sco_fallback_tx_samples(120), 60);
        assert_eq!(super::sco_fallback_tx_samples(240), 120);
        assert_eq!(super::sco_fallback_tx_samples(480), 120);
    }

    #[test]
    fn pcm_s16le_peak_handles_silence_positive_and_i16_min() {
        assert_eq!(super::pcm_s16le_peak(&[]), 0);
        assert_eq!(super::pcm_s16le_peak(&[0, 0, 0, 0]), 0);
        assert_eq!(super::pcm_s16le_peak(&[0x34, 0x12, 0x00, 0x80]), 32768);
        assert_eq!(
            super::pcm_s16le_peak(&[0x00, 0x01, 0xff, 0x7f, 0x55]),
            32767
        );
    }

    #[test]
    fn sco_endian_detector_identifies_s16le_vs_s16be_and_swaps_cleanly() {
        // Generate smooth 400 Hz sine @ 8 kHz (60 samples = 120 bytes per packet).
        let make_pkt = |big_endian: bool, phase_offset: usize| -> Vec<u8> {
            let mut out = Vec::with_capacity(120);
            for i in 0..60 {
                let angle =
                    2.0 * std::f64::consts::PI * 400.0 * ((phase_offset + i) as f64) / 8_000.0;
                let s = (angle.sin() * 6000.0) as i16;
                if big_endian {
                    out.extend_from_slice(&s.to_be_bytes());
                } else {
                    out.extend_from_slice(&s.to_le_bytes());
                }
            }
            out
        };

        // 1. Native S16LE -> swap_bytes == Some(false)
        let mut le_det = super::ScoEndianDetector::default();
        let silence = vec![0u8; 120];
        assert_eq!(le_det.feed(&silence), None);
        for k in 0..5 {
            assert_eq!(le_det.feed(&make_pkt(false, k * 60)), None);
        }
        assert_eq!(le_det.feed(&make_pkt(false, 300)), Some(false));

        // 2. Byte-swapped S16BE -> swap_bytes == Some(true)
        let mut be_det = super::ScoEndianDetector::default();
        for k in 0..5 {
            assert_eq!(be_det.feed(&make_pkt(true, k * 60)), None);
        }
        assert_eq!(be_det.feed(&make_pkt(true, 300)), Some(true));

        let mut pkt = make_pkt(true, 0);
        let le_expected = make_pkt(false, 0);
        super::swap_pcm_s16_bytes(&mut pkt);
        assert_eq!(pkt, le_expected);
    }

    #[test]
    fn aa_rfcomm_parks_without_wifi_start_when_tcp_healthy() {
        assert!(!super::should_send_initial_wifi_start(true, 10_000, 12_000));
        assert!(super::should_send_initial_wifi_start(
            true,
            10_000,
            10_000 + super::BT_RFCOMM_HEALTHY_TCP_GUARD_MS
        ));
        assert!(super::should_send_initial_wifi_start(false, 10_000, 12_000));
        assert!(super::should_send_initial_wifi_start(true, 0, 12_000));

        struct EmptyStream {
            tx: Vec<u8>,
        }
        impl Read for EmptyStream {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Ok(0)
            }
        }
        impl Write for EmptyStream {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.tx.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut parked = EmptyStream { tx: Vec::new() };
        let mut sess = AaWirelessBtSession::with_paths(
            "192.168.50.1",
            5288,
            "/nonexistent/hostapd",
            "/nonexistent/mac",
        );
        let mut stages = Vec::new();
        super::run_aa_rfcomm_loop_with_options(
            &mut parked,
            &mut sess,
            false,
            &|| false,
            &|| false,
            &mut |s| stages.push(s.to_string()),
        )
        .unwrap();
        assert!(parked.tx.is_empty());
        assert!(stages.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn msbc_controller_pcm16k_classifier_accepts_sine_and_rejects_silence_or_clipped() {
        let mut le_sine = Vec::with_capacity(240);
        let mut be_sine = Vec::with_capacity(240);
        for i in 0..120 {
            let s =
                ((2.0 * std::f64::consts::PI * 400.0 * i as f64 / 16000.0).sin() * 6000.0) as i16;
            le_sine.extend_from_slice(&s.to_le_bytes());
            be_sine.extend_from_slice(&s.to_be_bytes());
        }
        let (be_pk, le_pk, be_diff, le_diff) = pcm_s16_endian_stats(&le_sine);
        assert_eq!(
            super::linux::classify_controller_pcm16k_packet(
                &le_sine,
                be_pk,
                le_pk,
                be_diff,
                le_diff,
                sco_clipped_samples(&le_sine),
            ),
            Some(false)
        );
        let (be_pk, le_pk, be_diff, le_diff) = pcm_s16_endian_stats(&be_sine);
        assert_eq!(
            super::linux::classify_controller_pcm16k_packet(
                &be_sine,
                be_pk,
                le_pk,
                be_diff,
                le_diff,
                sco_clipped_samples(&be_sine),
            ),
            Some(true)
        );
        let zeros = vec![0u8; 240];
        let (be_pk, le_pk, be_diff, le_diff) = pcm_s16_endian_stats(&zeros);
        assert_eq!(
            super::linux::classify_controller_pcm16k_packet(
                &zeros,
                be_pk,
                le_pk,
                be_diff,
                le_diff,
                sco_clipped_samples(&zeros),
            ),
            None
        );
        let mut clipped = Vec::with_capacity(240);
        for _ in 0..120 {
            clipped.extend_from_slice(&[0xff, 0x7f]);
        }
        let (be_pk, le_pk, be_diff, le_diff) = pcm_s16_endian_stats(&clipped);
        assert_eq!(
            super::linux::classify_controller_pcm16k_packet(
                &clipped,
                be_pk,
                le_pk,
                be_diff,
                le_diff,
                sco_clipped_samples(&clipped),
            ),
            None
        );
        assert_eq!(
            super::linux::classify_controller_pcm16k_packet(&le_sine[..60], 1000, 1000, 500, 10, 0),
            None
        );
    }

    #[test]
    fn preferred_bt_adapters_picks_usb_dongle_and_demotes_onboard_uart() {
        let (pref, dem) =
            super::select_preferred_bt_adapters(&[("/org/bluez/hci0".to_string(), false)]);
        assert_eq!(pref, vec!["/org/bluez/hci0"]);
        assert!(dem.is_empty());

        let (pref, dem) = super::select_preferred_bt_adapters(&[
            ("/org/bluez/hci0".to_string(), false),
            ("/org/bluez/hci1".to_string(), true),
        ]);
        assert_eq!(pref, vec!["/org/bluez/hci1"]);
        assert_eq!(dem, vec!["/org/bluez/hci0"]);

        let (pref, dem) =
            super::select_preferred_bt_adapters(&[("/org/bluez/hci0".to_string(), true)]);
        assert_eq!(pref, vec!["/org/bluez/hci0"]);
        assert!(dem.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn msbc_tx_packetizer_rechunks_60_byte_frames_into_72_byte_alt3_packets() {
        let mut enc = crate::msbc::Codec::new().unwrap();
        let mut dec = crate::msbc::Codec::new().unwrap();
        let mut deframer = crate::msbc::Deframer::default();
        let mut tx = super::linux::MsbcTxPacketizer::default();
        let mut decoded_frames = 0usize;
        let mut decoded_peak = 0u16;
        // 6 mSBC frames (360 bytes) -> exact 5 × 72-byte USB Alt 3 SCO packets.
        for frame in 0..6 {
            let pcm = std::array::from_fn(|i| {
                ((2.0 * std::f64::consts::PI * 400.0 * (frame * 120 + i) as f64 / 16000.0).sin()
                    * 6000.0) as i16
            });
            tx.push_frame(&enc.encode(&pcm).unwrap());
        }
        let mut sent_pkts = 0usize;
        while let Some(pkt) = tx.pop_packet(72) {
            assert_eq!(pkt.len(), 72);
            sent_pkts += 1;
            for f in deframer.push(&pkt) {
                let pcm = dec.decode(&f).unwrap();
                decoded_frames += 1;
                decoded_peak =
                    decoded_peak.max(pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0));
            }
        }
        assert_eq!(sent_pkts, 5);
        assert_eq!(tx.len(), 0);
        assert_eq!(decoded_frames, 6);
        assert!((1000..15000).contains(&decoded_peak));
    }
}
