//! Wireless Android Auto Bluetooth RFCOMM & BlueZ coordinator.
//!
//! Registers a clean-room `org.bluez.Agent1` (`NoInputNoOutput`) and two `org.bluez.Profile1`
//! RFCOMM servers on Linux (`bluetoothd`):
//! - Android Auto Wireless (`4de17a00-52cb-11e6-bdf4-0800200c9a66`, channel 8): exchanges
//!   `WifiStartRequest` (1) -> `WifiStartResponse` (7) / `WifiInfoRequest` (2) ->
//!   `WifiInfoResponse` (3) -> `WifiConnectStatus` (6) with live `wlan0` hostapd credentials.
//! - Hands-Free Profile AG (`0000111f-0000-1000-8000-00805f9b34fb`, channel 13): satisfies
//!   Android's HFP SLC prerequisite before AA launches wireless Wi-Fi projection onto TCP `:5288`.

use crate::runner::{AaStatus, DEFAULT_WIRELESS_AA_PORT};
use anyhow::{anyhow, Result};
use prost::Message as _;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const AA_WIRELESS_UUID: &str = "4de17a00-52cb-11e6-bdf4-0800200c9a66";
pub const HFP_AG_UUID: &str = "0000111f-0000-1000-8000-00805f9b34fb";
pub const BT_NAP_UUID: &str = "00001116-0000-1000-8000-00805f9b34fb";
pub const DEFAULT_HOSTAPD_CONF: &str = "/run/cp2aa/hostapd-wlan0.conf";
pub const DEFAULT_WLAN_MAC_PATH: &str = "/sys/class/net/wlan0/address";
pub const DEFAULT_BOARD_IP: &str = "192.168.50.1";
pub const AA_RFCOMM_CHANNEL: u16 = 8;
pub const HFP_RFCOMM_CHANNEL: u16 = 13;
pub const BT_CONNECT_BASE_INTERVAL: Duration = Duration::from_secs(30);
pub const BT_CONNECT_MAX_BACKOFF: Duration = Duration::from_secs(300);
pub const BT_NAP_BASE_INTERVAL: Duration = Duration::from_secs(15);
pub const BT_NAP_MAX_BACKOFF: Duration = Duration::from_secs(60);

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
    let init = session.initial_packet();
    stream.write_all(&init)?;
    stream.flush()?;
    on_stage("wifi_start_sent");

    let mut deframer = RfcommDeframer::default();
    let mut buf = [0u8; 4096];
    while !should_stop() {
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

#[derive(Default)]
pub struct HfpAtResponder {
    buf: Vec<u8>,
}

impl HfpAtResponder {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\r' || b == b'\n') {
            let raw = self.buf.drain(..=pos).collect::<Vec<u8>>();
            let line = String::from_utf8_lossy(&raw).trim().to_string();
            if line.is_empty() {
                continue;
            }
            out.extend_from_slice(&respond_hfp_at_command(&line));
        }
        out
    }
}

pub fn respond_hfp_at_command(cmd: &str) -> Vec<u8> {
    let upper = cmd.trim().to_ascii_uppercase();
    if upper.starts_with("AT+BRSF") {
        b"\r\n+BRSF: 0\r\n\r\nOK\r\n".to_vec()
    } else if upper.starts_with("AT+CIND=?") {
        b"\r\n+CIND: (\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),(\"callheld\",(0-2)),(\"signal\",(0-5)),(\"roam\",(0,1)),(\"battchg\",(0-5))\r\n\r\nOK\r\n".to_vec()
    } else if upper.starts_with("AT+CIND?") {
        b"\r\n+CIND: 1,0,0,0,5,0,5\r\n\r\nOK\r\n".to_vec()
    } else if upper.starts_with("AT+CHLD=?") {
        b"\r\n+CHLD: (0,1,2)\r\n\r\nOK\r\n".to_vec()
    } else {
        // Covers AT+CMER, AT+VGS, AT+BIA, AT+CLIP, AT+NREC, etc.
        b"\r\nOK\r\n".to_vec()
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

/// Per-device exponential backoff for `ConnectProfile` (`30s..300s`) and BT PAN `NAP`
/// (`15s..60s`) so unreachable devices do not churn BlueZ/HCI every poll tick.
#[derive(Debug)]
pub struct ConnectBackoffTracker {
    base: Duration,
    max: Duration,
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
            per_device: HashMap::new(),
        }
    }

    pub fn should_try(&self, device_path: &str, now: Instant) -> bool {
        self.per_device
            .get(device_path)
            .is_none_or(|e| now >= e.next_try_at)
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
            .map_or(1, |e| e.failures.saturating_add(1).min(10));
        let shift = (failures - 1).min(4);
        let delay = self.base.saturating_mul(1u32 << shift).min(self.max);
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

/// Detect whether any BlueZ PAN `bnep*` interface exists and has link/up state in `sys_class_net`.
pub fn detect_bt_pan_iface(sys_class_net: &Path) -> Option<String> {
    let Ok(entries) = std::fs::read_dir(sys_class_net) else {
        return None;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("bnep"))
        .collect();
    names.sort();
    for name in names {
        let dir = sys_class_net.join(&name);
        let oper = std::fs::read_to_string(dir.join("operstate"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let carrier = std::fs::read_to_string(dir.join("carrier"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if oper != "down" && (carrier == "1" || oper == "up") {
            return Some(name);
        }
    }
    None
}

// ── Linux BlueZ D-Bus Coordinator & Poll-Based RFCOMM Workers ────────────────

pub fn spawn_bt_wireless(
    status: Arc<Mutex<AaStatus>>,
    streaming: Arc<AtomicBool>,
    session_connected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(target_os = "linux")]
    {
        linux::spawn_bluez_worker(status, streaming, session_connected, stop);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (status, streaming, session_connected, stop);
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

    const AA_SDP_RECORD: &str = concat!(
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
        "  <attribute id=\"0x0100\"><text value=\"Android Auto\"/></attribute>\n",
        "</record>"
    );

    #[derive(Clone)]
    struct BluezShared {
        conn: zbus::Connection,
        status: Arc<Mutex<AaStatus>>,
        stop: Arc<AtomicBool>,
        aa_active: Arc<AtomicBool>,
        disconnects: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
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
        HfpAg,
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
                    shared.aa_active.store(true, Ordering::Relaxed);
                    {
                        let mut st = shared.status.lock().unwrap();
                        st.bt_connected_device = Some(dev_label.clone());
                        st.wireless_stage = Some("bt_rfcomm_connected".into());
                    }
                    tracing::info!(device = %dev_label, "bt: AA Wireless RFCOMM connected");
                    let _ = std::thread::Builder::new()
                        .name("cp2aa-bt-aa".into())
                        .spawn(move || {
                            let mut stream = PollFdStream { file };
                            let mut session = AaWirelessBtSession::default();
                            let stop_check = || {
                                shared.stop.load(Ordering::Relaxed)
                                    || disconn.load(Ordering::Relaxed)
                            };
                            let status_ref = shared.status.clone();
                            let res = run_aa_rfcomm_loop(
                                &mut stream,
                                &mut session,
                                &stop_check,
                                &mut |stage| {
                                    status_ref.lock().unwrap().wireless_stage =
                                        Some(stage.to_string());
                                },
                            );
                            if let Err(e) = res {
                                tracing::info!(device = %dev_label, "bt: AA RFCOMM ended: {e:#}");
                            }
                            shared.aa_active.store(false, Ordering::Relaxed);
                            shared.clear_disconnect(&key);
                        });
                }
                ProfileKind::HfpAg => {
                    let key = format!("hfp:{dev_path}");
                    let disconn = shared.disconnect_flag(&key);
                    tracing::info!(device = %dev_label, "bt: HFP AG RFCOMM connected");
                    {
                        let mut st = shared.status.lock().unwrap();
                        if st.bt_connected_device.is_none() {
                            st.bt_connected_device = Some(dev_label.clone());
                        }
                    }
                    let _ = std::thread::Builder::new()
                        .name("cp2aa-bt-hfp".into())
                        .spawn(move || {
                            let mut stream = PollFdStream { file };
                            let mut at = HfpAtResponder::default();
                            let mut buf = [0u8; 512];
                            while !shared.stop.load(Ordering::Relaxed)
                                && !disconn.load(Ordering::Relaxed)
                            {
                                match stream.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        let reply = at.feed(&buf[..n]);
                                        if !reply.is_empty() && stream.write_all(&reply).is_err() {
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
                ProfileKind::HfpAg => "hfp:",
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

    pub fn spawn_bluez_worker(
        status: Arc<Mutex<AaStatus>>,
        streaming: Arc<AtomicBool>,
        session_connected: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    ) {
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

    async fn run_bluez_session(
        status: Arc<Mutex<AaStatus>>,
        streaming: Arc<AtomicBool>,
        session_connected: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    ) -> Result<()> {
        let conn = zbus::Connection::system().await?;
        let shared = BluezShared {
            conn: conn.clone(),
            status: status.clone(),
            stop: stop.clone(),
            aa_active: Arc::new(AtomicBool::new(false)),
            disconnects: Arc::new(Mutex::new(HashMap::new())),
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
                    kind: ProfileKind::HfpAg,
                    shared: shared.clone(),
                },
            )
            .await?;

        register_agent_and_profiles(&conn).await?;
        configure_adapters(&conn).await?;
        status.lock().unwrap().bt_ready = true;
        tracing::info!("bt: BlueZ Agent1 + AA Wireless, HFP AG & BT PAN NAP maintainer ready");

        let mut aa_backoff = ConnectBackoffTracker::default();
        let mut nap_backoff =
            ConnectBackoffTracker::with_limits(BT_NAP_BASE_INTERVAL, BT_NAP_MAX_BACKOFF);
        let mut was_connected: HashMap<String, bool> = HashMap::new();
        let mut last_poll = Instant::now() - Duration::from_secs(10);
        let mut was_paused_no_cert = false;
        while !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if last_poll.elapsed() < Duration::from_secs(5) {
                continue;
            }
            last_poll = Instant::now();

            let aa_busy = streaming.load(Ordering::Relaxed)
                || session_connected.load(Ordering::Relaxed)
                || shared.aa_active.load(Ordering::Relaxed);
            let certs_ready = aa_wireless_certs_ready(&status.lock().unwrap());
            if !certs_ready {
                was_paused_no_cert = true;
            } else if was_paused_no_cert {
                was_paused_no_cert = false;
                aa_backoff.clear();
            }
            let _ = poll_devices_and_connect(
                &conn,
                &status,
                certs_ready,
                aa_busy,
                &mut aa_backoff,
                &mut nap_backoff,
                &mut was_connected,
            )
            .await;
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
        hfp_opts.insert("Name", Value::from("Handsfree Gateway"));
        hfp_opts.insert("Role", Value::from("server"));
        hfp_opts.insert("Channel", Value::from(HFP_RFCOMM_CHANNEL));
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
                &(&hfp_path, HFP_AG_UUID, hfp_opts),
            )
            .await
        {
            tracing::warn!("bt: RegisterProfile HFP AG warning (continuing): {e}");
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

    async fn configure_adapters(conn: &zbus::Connection) -> Result<()> {
        let mut adapters = Vec::new();
        if let Ok(objs) = get_managed_objects(conn).await {
            for (path, ifaces) in objs {
                if ifaces.contains_key("org.bluez.Adapter1") {
                    adapters.push(path.to_string());
                }
            }
        }
        if adapters.is_empty() {
            adapters.push("/org/bluez/hci0".to_string());
        }
        for path in adapters {
            let _ = set_dbus_prop(
                conn,
                "org.bluez",
                &path,
                "org.bluez.Adapter1",
                "Powered",
                Value::from(true),
            )
            .await;
            let _ = set_dbus_prop(
                conn,
                "org.bluez",
                &path,
                "org.bluez.Adapter1",
                "Alias",
                Value::from("OPi-CP2AA"),
            )
            .await;
            let _ = set_dbus_prop(
                conn,
                "org.bluez",
                &path,
                "org.bluez.Adapter1",
                "PairableTimeout",
                Value::from(0u32),
            )
            .await;
            let _ = set_dbus_prop(
                conn,
                "org.bluez",
                &path,
                "org.bluez.Adapter1",
                "Pairable",
                Value::from(true),
            )
            .await;
            let _ = set_dbus_prop(
                conn,
                "org.bluez",
                &path,
                "org.bluez.Adapter1",
                "DiscoverableTimeout",
                Value::from(0u32),
            )
            .await;
            let _ = set_dbus_prop(
                conn,
                "org.bluez",
                &path,
                "org.bluez.Adapter1",
                "Discoverable",
                Value::from(true),
            )
            .await;
        }
        Ok(())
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
    }

    async fn poll_devices_and_connect(
        conn: &zbus::Connection,
        status: &Arc<Mutex<AaStatus>>,
        certs_ready: bool,
        aa_busy: bool,
        aa_backoff: &mut ConnectBackoffTracker,
        nap_backoff: &mut ConnectBackoffTracker,
        was_connected: &mut HashMap<String, bool>,
    ) -> Result<()> {
        let pan_iface = detect_bt_pan_iface(Path::new("/sys/class/net"));
        let objs = get_managed_objects(conn).await?;
        let mut connected_name = None;
        let mut candidates = Vec::new();
        for (path, ifaces) in objs {
            let Some(dev) = ifaces.get("org.bluez.Device1") else {
                continue;
            };
            let paired = prop_bool(dev, "Paired");
            let connected = prop_bool(dev, "Connected");
            let label = prop_str(dev, "Alias")
                .or_else(|| prop_str(dev, "Name"))
                .or_else(|| prop_str(dev, "Address"));
            let path_str = path.to_string();
            let prev_connected = was_connected
                .insert(path_str.clone(), connected)
                .unwrap_or(false);
            if !prev_connected && connected {
                nap_backoff.reset_device(&path_str);
            }
            if connected {
                connected_name = label.clone().or(connected_name);
            }
            if paired {
                let has_nap =
                    ifaces.contains_key("org.bluez.Network1") || prop_has_uuid(dev, BT_NAP_UUID);
                candidates.push(BtCandidate {
                    path: path_str,
                    label,
                    connected,
                    has_nap,
                });
            }
        }
        candidates.sort_by_key(|c| !c.connected);

        {
            let mut st = status.lock().unwrap();
            st.bt_connected_device = connected_name;
            st.bt_pan_connected = pan_iface.is_some();
            st.bt_pan_iface = pan_iface.clone();
        }

        let now = Instant::now();
        if pan_iface.is_none() {
            for dev in candidates.iter().filter(|c| c.has_nap) {
                if !nap_backoff.should_try(&dev.path, now) {
                    continue;
                }
                let fut = conn.call_method(
                    Some("org.bluez"),
                    dev.path.as_str(),
                    Some("org.bluez.Network1"),
                    "Connect",
                    &("nap",),
                );
                if let Ok(Ok(reply)) = tokio::time::timeout(Duration::from_secs(4), fut).await {
                    let iface = reply.body().deserialize::<String>().ok();
                    nap_backoff.record_success(&dev.path, Instant::now());
                    {
                        let mut st = status.lock().unwrap();
                        st.bt_pan_connected = true;
                        st.bt_pan_iface = iface
                            .clone()
                            .or_else(|| detect_bt_pan_iface(Path::new("/sys/class/net")));
                    }
                    tracing::info!(device = ?dev.label, ?iface, "bt: Network1 NAP connected");
                    break;
                } else {
                    let next_wait = nap_backoff.record_failure(&dev.path, Instant::now());
                    tracing::debug!(
                        device = ?dev.label,
                        retry_in_s = next_wait.as_secs(),
                        "bt: Network1 NAP deferred by backoff"
                    );
                }
            }
        }

        if aa_busy || !certs_ready {
            return Ok(());
        }

        for dev in candidates {
            if !aa_backoff.should_try(&dev.path, now) {
                continue;
            }
            let fut = conn.call_method(
                Some("org.bluez"),
                dev.path.as_str(),
                Some("org.bluez.Device1"),
                "ConnectProfile",
                &(AA_WIRELESS_UUID,),
            );
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(4), fut).await {
                aa_backoff.record_success(&dev.path, Instant::now());
                tracing::info!(device = ?dev.label, "bt: ConnectProfile AA Wireless succeeded");
                break;
            } else {
                let next_wait = aa_backoff.record_failure(&dev.path, Instant::now());
                tracing::debug!(
                    device = ?dev.label,
                    retry_in_s = next_wait.as_secs(),
                    "bt: ConnectProfile AA Wireless deferred by backoff"
                );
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
    fn hfp_at_responder_replies_to_slc_sequence() {
        let mut at = HfpAtResponder::default();
        let mut replies = Vec::new();
        for cmd in [
            "AT+BRSF=255\r",
            "AT+CIND=?\r",
            "AT+CIND?\r",
            "AT+CMER=3,0,0,1\r",
            "AT+CHLD=?\r",
            "AT+VGS=12\r",
        ] {
            replies.extend_from_slice(&at.feed(cmd.as_bytes()));
        }
        let text = String::from_utf8(replies).unwrap();
        assert!(text.contains("+BRSF: 0\r\n\r\nOK\r\n"));
        assert!(text.contains("+CIND: (\"service\",(0,1))"));
        assert!(text.contains("+CIND: 1,0,0,0,5,0,5"));
        assert!(text.contains("+CHLD: (0,1,2)"));
        assert_eq!(text.matches("OK\r\n").count(), 6);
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

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bt_pan_nap_backoff_progression_and_reset() {
        let mut tracker = super::ConnectBackoffTracker::with_limits(
            super::BT_NAP_BASE_INTERVAL,
            super::BT_NAP_MAX_BACKOFF,
        );
        let dev = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF";
        let t0 = std::time::Instant::now();

        assert!(tracker.should_try(dev, t0));
        assert_eq!(tracker.record_failure(dev, t0), Duration::from_secs(15));
        assert!(!tracker.should_try(dev, t0 + Duration::from_secs(14)));
        assert!(tracker.should_try(dev, t0 + Duration::from_secs(15)));

        let t1 = t0 + Duration::from_secs(15);
        assert_eq!(tracker.record_failure(dev, t1), Duration::from_secs(30));
        assert_eq!(
            tracker.record_failure(dev, t1 + Duration::from_secs(30)),
            Duration::from_secs(60)
        );
        assert_eq!(
            tracker.record_failure(dev, t1 + Duration::from_secs(90)),
            Duration::from_secs(60)
        );

        tracker.reset_device(dev);
        assert!(tracker.should_try(dev, t1 + Duration::from_secs(91)));
        assert_eq!(
            tracker.record_failure(dev, t1 + Duration::from_secs(91)),
            Duration::from_secs(15)
        );
    }
}
