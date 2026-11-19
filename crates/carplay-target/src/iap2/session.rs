//! Sans-IO iAP2 state machine for the *device* (iPhone) side.
//!
//! The head unit is the MFi accessory: it sends iAP2 detect + link SYN; we answer, then drive
//! authentication (request its certificate and a challenge response) and identification. We cannot
//! validate Apple's MFi chain and forge no Apple secret, so the certificate and challenge response
//! are recorded and accepted. See the crate-level note.

use super::control::{self, ident, msg, Message, Param};
use super::link::{ctrl, Deframer, Frame, Packet, SyncPayload, DETECT};
use bytes::Bytes;
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Iap2State {
    Detect,
    SynReceived,
    Synced,
    AuthCertRequested,
    AuthChallengeSent,
    AuthOk,
    IdentificationStarted,
    IdentificationAccepted,
    Ready,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Iap2Event {
    State(Iap2State),
    LinkParams(SyncPayload),
    Certificate(Bytes),
    Identified(AccessoryInfo),
    ControlRx {
        id: u16,
        params_hex: Vec<(u16, String)>,
    },
    Message(Message),
    Warning(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AccessoryInfo {
    pub name: Option<String>,
    pub model: Option<String>,
    pub manufacturer: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub hardware: Option<String>,
    pub messages_sent: Vec<u16>,
    pub messages_received: Vec<u16>,
    pub raw_params: Vec<(u16, String)>,
}

impl AccessoryInfo {
    fn from_message(m: &Message) -> AccessoryInfo {
        let s = |id| m.param(id).and_then(|p| p.as_str()).map(str::to_owned);
        let ids = |id| {
            m.param(id)
                .map(|p| {
                    p.data
                        .chunks_exact(2)
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect()
                })
                .unwrap_or_default()
        };
        AccessoryInfo {
            name: s(ident::NAME),
            model: s(ident::MODEL_IDENTIFIER),
            manufacturer: s(ident::MANUFACTURER),
            serial: s(ident::SERIAL_NUMBER),
            firmware: s(ident::FIRMWARE_VERSION),
            hardware: s(ident::HARDWARE_VERSION),
            messages_sent: ids(ident::MESSAGES_SENT_BY_ACCESSORY),
            messages_received: ids(ident::MESSAGES_RECEIVED_FROM_DEVICE),
            raw_params: m.params.iter().map(|p| (p.id, hex(&p.data))).collect(),
        }
    }
}

pub fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter()
        .fold(String::with_capacity(b.len() * 2), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    Send(Bytes),
    Event(Iap2Event),
}

#[derive(Debug, Clone)]
pub struct TransportIdentity {
    pub ungated: bool,
    pub transport_only: bool,
    pub post_power_4e0e: bool,
    pub bt_mac: String,
    pub usb_serial: String,
    pub device_uuid: String,
}

pub const DEFAULT_DEVICE_UUID: &str = "3F2A9C71-8E4D-4B0A-9C1E-7A6F2D5B3E80";

pub struct Iap2Device {
    state: Iap2State,
    deframer: Deframer,
    our_seq: u8,
    their_seq: Option<u8>,
    control_session: u8,
    params: Option<SyncPayload>,
    challenge: [u8; 32],
    certificate: Option<Bytes>,
    auth_ok: bool,
    identified: bool,
    auth_first: bool,
    power_split: bool,
    transport_identity: Option<TransportIdentity>,
    auth_req_sent_at: Option<Instant>,
    control_buf: Vec<u8>,
    accepted_messages: Vec<u16>,
    pending: Vec<(Packet, Instant, u8)>,
    tx_queue: std::collections::VecDeque<(u8, Bytes)>,
    out: Vec<Output>,
    power_pending: bool,
    power_flushed: bool,
    post_power_4e0e_pending: bool,
    power_requested_params: Vec<u16>,
    available_current_ma: Option<u16>,
    max_power_ma: u16,
    nak_retry_at: Option<Instant>,
    ack_pending_since: Option<Instant>,
}

/// True when `frame` is a 9-byte link-level pure ACK packet (`FF 5A 00 09 40 ...`).
pub fn is_pure_ack_frame(frame: &[u8]) -> bool {
    frame.len() == 9 && frame[..2] == [0xff, 0x5a] && (frame[4] & ctrl::SYN == 0)
}

/// True when `frame` is an `FF 5A` link packet carrying `ctrl::ACK`.
pub fn frame_carries_ack(frame: &[u8]) -> bool {
    frame.len() >= 9 && frame[..2] == [0xff, 0x5a] && (frame[4] & ctrl::ACK != 0)
}

/// Drop any 9-byte pure ACK `Output::Send` when a subsequent `Output::Send` in the same batch
/// already carries cumulative `ctrl::ACK` with the latest `their_seq`.
pub fn coalesce_pure_acks(outputs: &mut Vec<Output>) {
    let mut seen_later_ack = false;
    let mut keep = vec![true; outputs.len()];
    for i in (0..outputs.len()).rev() {
        if let Output::Send(ref b) = outputs[i] {
            if is_pure_ack_frame(b) && seen_later_ack {
                keep[i] = false;
            } else if frame_carries_ack(b) {
                seen_later_ack = true;
            }
        }
    }
    let mut idx = 0;
    outputs.retain(|_| {
        let k = keep[idx];
        idx += 1;
        k
    });
}

/// ASN.1 DER OID `1.2.840.113549.1.1.1` (`rsaEncryption`) — MFi Authentication Coprocessor 2.0/2.0C.
const OID_RSA_ENCRYPTION: &[u8] = &[
    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01,
];
/// ASN.1 DER OID `1.2.840.113549.1.1.5` (`sha1WithRSAEncryption`) — MFi 2.0C leaf signature.
const OID_SHA1_WITH_RSA: &[u8] = &[
    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x05,
];
/// ASN.1 DER OID `1.2.840.10045.2.1` (`id-ecPublicKey`) — MFi Authentication Coprocessor 3.0.
const OID_EC_PUBLIC_KEY: &[u8] = &[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];

/// Select the `0xAA02` (`RequestAuthenticationChallengeResponse`) challenge byte length required by
/// the accessory's MFi authentication coprocessor:
/// - **20 bytes** (`0x0014`, SHA-1 digest size) for **Coprocessor 2.0 / 2.0C** (`RSA-1024` / `IPA_`
///   leaf cert, I2C Challenge Data register `0x21` = 20 bytes; 32 bytes is rejected by the chip!).
/// - **32 bytes** (`0x0020`, SHA-256 digest size) for **Coprocessor 3.0** (`ECDSA P-256`).
pub fn cert_challenge_spec(cert: &[u8]) -> (usize, &'static str) {
    let has = |needle: &[u8]| cert.windows(needle.len()).any(|w| w == needle);
    if has(OID_EC_PUBLIC_KEY) {
        (32, "MFi-3.0-ECDSA")
    } else if has(OID_RSA_ENCRYPTION) || has(OID_SHA1_WITH_RSA) || has(b"IPA_") {
        (20, "MFi-2.0C-RSA1024")
    } else {
        (32, "MFi-default-32B")
    }
}

impl Iap2Device {
    pub fn new(initial_seq: u8, challenge: [u8; 32]) -> Self {
        Self::with_options(initial_seq, challenge, 1000, true, false)
    }

    pub fn with_max_power_ma(initial_seq: u8, challenge: [u8; 32], max_power_ma: u16) -> Self {
        Self::with_options(initial_seq, challenge, max_power_ma, true, false)
    }

    pub fn with_options(
        initial_seq: u8,
        challenge: [u8; 32],
        max_power_ma: u16,
        auth_first: bool,
        power_split: bool,
    ) -> Self {
        Iap2Device {
            state: Iap2State::Detect,
            deframer: Deframer::default(),
            our_seq: initial_seq,
            their_seq: None,
            control_session: 10,
            params: None,
            challenge,
            certificate: None,
            auth_ok: false,
            identified: false,
            auth_first,
            power_split,
            transport_identity: None,
            auth_req_sent_at: None,
            control_buf: Vec::new(),
            accepted_messages: Vec::new(),
            pending: Vec::new(),
            tx_queue: std::collections::VecDeque::new(),
            out: Vec::new(),
            power_pending: false,
            power_flushed: false,
            post_power_4e0e_pending: false,
            power_requested_params: Vec::new(),
            available_current_ma: None,
            max_power_ma,
            nak_retry_at: None,
            ack_pending_since: None,
        }
    }

    pub fn with_transport_identity(
        self,
        ungated: bool,
        transport_only: bool,
        bt_mac: impl Into<String>,
        usb_serial: impl Into<String>,
    ) -> Self {
        self.with_transport_identity_ex(ungated, transport_only, false, bt_mac, usb_serial)
    }

    pub fn with_transport_identity_ex(
        mut self,
        ungated: bool,
        transport_only: bool,
        post_power_4e0e: bool,
        bt_mac: impl Into<String>,
        usb_serial: impl Into<String>,
    ) -> Self {
        self.transport_identity = Some(TransportIdentity {
            ungated,
            transport_only,
            post_power_4e0e,
            bt_mac: bt_mac.into(),
            usb_serial: usb_serial.into(),
            device_uuid: DEFAULT_DEVICE_UUID.into(),
        });
        self
    }

    pub fn state(&self) -> Iap2State {
        self.state
    }
    pub fn certificate(&self) -> Option<&Bytes> {
        self.certificate.as_ref()
    }
    pub fn has_unacked_tx(&self) -> bool {
        !self.pending.is_empty()
    }
    pub fn ack_spacing_ms(&self) -> u64 {
        self.params
            .as_ref()
            .map(|p| u64::from(p.cumulative_ack_timeout_ms).saturating_add(4))
            .unwrap_or(25)
            .clamp(20, 60)
    }

    fn set_state(&mut self, s: Iap2State) {
        if self.state != s {
            self.state = s;
            self.out.push(Output::Event(Iap2Event::State(s)));
        }
    }

    fn send_packet(&mut self, control: u8, session: u8, payload: Bytes) {
        let ack = self.their_seq.unwrap_or(0);
        let mut control = control;
        if self.their_seq.is_some() {
            control |= ctrl::ACK;
            self.ack_pending_since = None;
        }
        let seq = if payload.is_empty() && control & ctrl::SYN == 0 {
            self.our_seq
        } else {
            self.our_seq = self.our_seq.wrapping_add(1);
            self.our_seq
        };
        let p = Packet {
            control,
            seq,
            ack,
            session,
            payload,
        };
        if !p.payload.is_empty() || p.has(ctrl::SYN) {
            self.pending.push((p.clone(), Instant::now(), 0));
            self.nak_retry_at = None;
        }
        self.out.push(Output::Send(p.encode()));
    }

    fn flush_tx_queue(&mut self) {
        if !self.pending.is_empty() {
            return;
        }
        if let Some((session, payload)) = self.tx_queue.pop_front() {
            self.send_packet(ctrl::ACK, session, payload);
            return;
        }
        if self.state == Iap2State::Ready && self.power_flushed && self.post_power_4e0e_pending {
            self.post_power_4e0e_pending = false;
            if let Some(ti) = self.transport_identity.clone() {
                let msg = Message::new(msg::DEVICE_TRANSPORT_IDENTIFIER_NOTIFICATION)
                    .with(Param::string(0, &ti.bt_mac))
                    .with(Param::string(1, &ti.usb_serial));
                self.send_untracked_message(&msg);
            }
        }
    }

    fn send_untracked_message(&mut self, m: &Message) {
        let ack = self.their_seq.unwrap_or(0);
        let mut control = 0u8;
        if self.their_seq.is_some() {
            control |= ctrl::ACK;
            self.ack_pending_since = None;
        }
        self.our_seq = self.our_seq.wrapping_add(1);
        let p = Packet {
            control,
            seq: self.our_seq,
            ack,
            session: self.control_session,
            payload: m.encode(),
        };
        self.out.push(Output::Send(p.encode()));
    }

    pub fn send_message(&mut self, m: &Message) {
        let s = self.control_session;
        self.tx_queue.push_back((s, m.encode()));
        self.flush_tx_queue();
    }

    fn send_priority_message(&mut self, m: &Message) {
        let s = self.control_session;
        self.tx_queue.push_front((s, m.encode()));
        self.flush_tx_queue();
    }

    /// Record a transient USB Bulk OUT NAK (`Timeout` / `Pipe`) without failing the link:
    /// DATA/SYN packets schedule a fast 220 ms transport resend (carrying the freshest `ack`
    /// without burning a protocol retry), and pure ACKs schedule a 120 ms fallback ACK if no
    /// subsequent packet piggybacks the ACK first.
    pub fn on_send_nak(&mut self, frame: &[u8]) {
        if is_pure_ack_frame(frame) {
            self.ack_pending_since.get_or_insert_with(Instant::now);
        } else if !self.pending.is_empty() {
            self.nak_retry_at = Some(Instant::now() + Duration::from_millis(220));
        }
    }

    pub fn on_bytes(&mut self, data: &[u8]) -> Vec<Output> {
        self.deframer.push(data);
        while let Some(f) = self.deframer.next_frame() {
            match f {
                Frame::Detect => self.out.push(Output::Send(Bytes::from_static(&DETECT))),
                Frame::Garbage(g) => self.out.push(Output::Event(Iap2Event::Warning(format!(
                    "skipped {} bytes: {}",
                    g.len(),
                    hex(&g)
                )))),
                Frame::Packet(p) => self.on_packet(p),
            }
        }
        coalesce_pure_acks(&mut self.out);
        std::mem::take(&mut self.out)
    }

    /// Retransmit unacknowledged packets (or NAK-deferred frames) with the freshest `ack`.
    pub fn tick(&mut self) -> Vec<Output> {
        let Some(params) = &self.params else {
            return Vec::new();
        };
        if self.state == Iap2State::AuthCertRequested
            && !self.identified
            && self.certificate.is_none()
            && self
                .auth_req_sent_at
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(750))
        {
            self.auth_req_sent_at = None;
            let unacked = self.pending.len() as u8;
            self.our_seq = self.our_seq.wrapping_sub(unacked);
            self.pending.clear();
            self.tx_queue.clear();
            self.nak_retry_at = None;
            self.out.push(Output::Event(Iap2Event::Warning(
                "no 0xAA01 within 750ms of pre-ident 0xAA00; falling back to StartIdentification (0x1D00)"
                    .into(),
            )));
            self.start_identification();
            coalesce_pure_acks(&mut self.out);
            return std::mem::take(&mut self.out);
        }
        let latest_ack = self.their_seq;
        if let Some(due) = self.nak_retry_at {
            if Instant::now() >= due {
                self.nak_retry_at = None;
                if let Some((packet, _, _)) = self.pending.first_mut() {
                    if let Some(ack) = latest_ack {
                        packet.ack = ack;
                    }
                    self.ack_pending_since = None;
                    self.out.push(Output::Send(packet.encode()));
                }
            }
        }
        let timeout = Duration::from_millis(u64::from(params.retransmit_timeout_ms).max(50));
        let max_retries = if self.state == Iap2State::Ready {
            params.max_retransmissions.max(8)
        } else {
            params.max_retransmissions
        };
        let mut failed = false;
        for (packet, sent, retries) in &mut self.pending {
            if sent.elapsed() < timeout {
                continue;
            }
            if *retries >= max_retries {
                failed = true;
                break;
            }
            *retries += 1;
            *sent = Instant::now();
            self.nak_retry_at = None;
            if let Some(ack) = latest_ack {
                packet.ack = ack;
            }
            self.ack_pending_since = None;
            self.out.push(Output::Send(packet.encode()));
        }
        if failed {
            self.pending.clear();
            self.set_state(Iap2State::Failed);
        } else if let Some(since) = self.ack_pending_since {
            if since.elapsed() >= Duration::from_millis(120) && self.their_seq.is_some() {
                self.send_packet(ctrl::ACK, 0, Bytes::new());
            }
        }
        coalesce_pure_acks(&mut self.out);
        std::mem::take(&mut self.out)
    }

    fn on_packet(&mut self, p: Packet) {
        if p.has(ctrl::RST) {
            self.out.push(Output::Event(Iap2Event::Warning(
                "link reset by accessory".into(),
            )));
            self.their_seq = None;
            self.auth_ok = false;
            self.identified = false;
            self.auth_req_sent_at = None;
            self.certificate = None;
            self.control_buf.clear();
            self.accepted_messages.clear();
            self.pending.clear();
            self.tx_queue.clear();
            self.power_pending = false;
            self.power_flushed = false;
            self.post_power_4e0e_pending = false;
            self.power_requested_params.clear();
            self.available_current_ma = None;
            self.nak_retry_at = None;
            self.ack_pending_since = None;
            self.set_state(Iap2State::Detect);
            return;
        }
        if p.has(ctrl::SYN) {
            self.on_syn(p);
            return;
        }
        if p.has(ctrl::ACK) {
            if let Some(position) = self
                .pending
                .iter()
                .position(|(packet, _, _)| packet.seq == p.ack)
            {
                self.pending.drain(..=position);
                if self.pending.is_empty() {
                    self.nak_retry_at = None;
                }
            }
        }
        if self.their_seq.is_none() {
            self.out.push(Output::Event(Iap2Event::Warning(format!(
                "packet before SYN: ctrl={:02x}",
                p.control
            ))));
            return;
        }
        if self.state == Iap2State::SynReceived && p.has(ctrl::ACK) && p.ack == self.our_seq {
            self.set_state(Iap2State::Synced);
            if self.auth_first {
                self.start_authentication();
            } else {
                self.start_identification();
            }
        }
        if p.payload.is_empty() {
            self.flush_tx_queue();
            return;
        }
        let expected = self.their_seq.map(|s| s.wrapping_add(1));
        if Some(p.seq) != expected {
            if Some(p.seq) == self.their_seq {
                self.send_packet(ctrl::ACK, 0, Bytes::new());
            } else {
                self.out.push(Output::Event(Iap2Event::Warning(format!(
                    "out of order seq {} (expected {:?})",
                    p.seq, expected
                ))));
            }
            self.flush_tx_queue();
            return;
        }
        self.their_seq = Some(p.seq);
        let before = self.out.len();
        if p.session == self.control_session {
            // Control messages (notably certificates) can span several link packets.
            self.control_buf.extend_from_slice(&p.payload);
            while self.control_buf.len() >= 6 {
                let len = u16::from_be_bytes([self.control_buf[2], self.control_buf[3]]) as usize;
                if self.control_buf[..2] != control::SOM || len < 6 {
                    self.control_buf.clear();
                    self.set_state(Iap2State::Failed);
                    self.out.push(Output::Event(Iap2Event::Warning(
                        "malformed control message".into(),
                    )));
                    break;
                }
                if self.control_buf.len() < len {
                    break;
                }
                let message = Message::decode(&self.control_buf[..len]);
                self.control_buf.drain(..len);
                match message {
                    Ok(m) => self.on_message(m),
                    Err(e) => self.out.push(Output::Event(Iap2Event::Warning(format!(
                        "bad control message: {e}"
                    )))),
                }
            }
        } else {
            self.out.push(Output::Event(Iap2Event::Warning(format!(
                "data on session {} ({} bytes) ignored",
                p.session,
                p.payload.len()
            ))));
        }
        self.flush_tx_queue();
        if !self.out[before..]
            .iter()
            .any(|o| matches!(o, Output::Send(_)))
        {
            self.send_packet(ctrl::ACK, 0, Bytes::new());
        }
    }

    fn on_syn(&mut self, p: Packet) {
        if self.state == Iap2State::SynReceived && self.their_seq == Some(p.seq) {
            if let Some((syn, _, _)) = self
                .pending
                .iter()
                .find(|(packet, _, _)| packet.has(ctrl::SYN))
            {
                self.out.push(Output::Send(syn.encode()));
            }
            return;
        }
        self.pending.clear();
        self.tx_queue.clear();
        self.control_buf.clear();
        self.auth_ok = false;
        self.identified = false;
        self.auth_req_sent_at = None;
        self.certificate = None;
        self.accepted_messages.clear();
        self.power_pending = false;
        self.power_flushed = false;
        self.post_power_4e0e_pending = false;
        self.power_requested_params.clear();
        self.available_current_ma = None;
        self.nak_retry_at = None;
        self.ack_pending_since = None;
        let params = match SyncPayload::decode(&p.payload) {
            Ok(sp) => sp,
            Err(e) => {
                self.out.push(Output::Event(Iap2Event::Warning(format!(
                    "bad SYN payload: {e}"
                ))));
                return;
            }
        };
        if let Some(id) = params.control_session_id() {
            self.control_session = id;
        }
        self.their_seq = Some(p.seq);
        self.out
            .push(Output::Event(Iap2Event::LinkParams(params.clone())));
        // Keep timing/session values from the accessory; clamp receive limits to peer bounds.
        let mut counter = params.clone();
        counter.max_outstanding = params.max_outstanding.clamp(1, 127);
        counter.max_packet_len = params.max_packet_len.clamp(64, 65535);
        let payload = counter.encode();
        self.params = Some(params);
        self.send_packet(ctrl::SYN, 0, payload);
        self.set_state(Iap2State::SynReceived);
    }

    fn start_identification(&mut self) {
        self.send_message(&Message::new(msg::START_IDENTIFICATION));
        self.set_state(Iap2State::IdentificationStarted);
    }

    fn start_authentication(&mut self) {
        self.auth_req_sent_at = Some(Instant::now());
        self.send_message(&Message::new(msg::REQUEST_AUTHENTICATION_CERTIFICATE));
        self.set_state(Iap2State::AuthCertRequested);
    }

    fn enter_ready(&mut self) {
        self.set_state(Iap2State::Ready);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let dev_info =
            Message::new(msg::DEVICE_INFORMATION_UPDATE).with(Param::string(0, "iPhone"));
        let dev_lang = Message::new(msg::DEVICE_LANGUAGE_UPDATE).with(Param::string(0, "en"));
        let dev_time = Message::new(msg::DEVICE_TIME_UPDATE)
            .with(Param::new(0, now.to_be_bytes().to_vec()))
            .with(Param::new(1, vec![0, 0]))
            .with(Param::new(2, vec![0]));

        if let Some(ti) = self.transport_identity.clone() {
            if ti.post_power_4e0e {
                self.post_power_4e0e_pending = true;
            }
            let dev_uuid =
                Message::new(msg::DEVICE_UUID_UPDATE).with(Param::string(0, &ti.device_uuid));
            if ti.ungated && !ti.transport_only {
                for m in [&dev_uuid, &dev_info, &dev_lang, &dev_time] {
                    self.send_message(m);
                }
            } else if ti.ungated && ti.transport_only {
                self.send_message(&dev_uuid);
                for m in [&dev_info, &dev_lang, &dev_time] {
                    self.send_supported(m);
                }
            } else {
                for m in [&dev_uuid, &dev_info, &dev_lang, &dev_time] {
                    self.send_supported(m);
                }
            }
        } else {
            self.send_supported(&dev_info);
            self.send_supported(&dev_lang);
            self.send_supported(&dev_time);
        }
        if self.power_pending {
            self.flush_power_updates();
        }
    }

    fn build_power_update(&self) -> Message {
        let cap = self.max_power_ma;
        let max_ma = self.available_current_ma.unwrap_or(cap).min(cap);
        let will_charge = u8::from(max_ma > 0);
        let want = |id: u16| self.power_requested_params.contains(&id);
        let mut msg = Message::new(0xae01)
            .with(Param::new(0, max_ma.to_be_bytes().to_vec()))
            .with(Param::new(1, vec![will_charge]));
        if want(4) {
            msg = msg.with(Param::new(4, vec![0])); // IsExternalChargerConnected = false
        }
        if want(5) {
            msg = msg.with(Param::new(5, vec![will_charge])); // BatteryChargingState
        }
        if want(6) {
            msg = msg.with(Param::new(6, 85u16.to_be_bytes().to_vec())); // BatteryChargeLevel = 85%
        }
        msg
    }

    fn build_power_updates(&self) -> Vec<Message> {
        if !self.power_split {
            return vec![self.build_power_update()];
        }
        let cap = self.max_power_ma;
        let max_ma = self.available_current_ma.unwrap_or(cap).min(cap);
        let will_charge = u8::from(max_ma > 0);
        let want = |id: u16| self.power_requested_params.contains(&id);
        let mut msgs = vec![
            Message::new(0xae01).with(Param::new(0, max_ma.to_be_bytes().to_vec())),
            Message::new(0xae01).with(Param::new(1, vec![will_charge])),
        ];
        if want(4) {
            msgs.push(Message::new(0xae01).with(Param::new(4, vec![0])));
        }
        if want(5) {
            msgs.push(Message::new(0xae01).with(Param::new(5, vec![will_charge])));
        }
        if want(6) {
            msgs.push(Message::new(0xae01).with(Param::new(6, 85u16.to_be_bytes().to_vec())));
        }
        msgs
    }

    fn flush_power_updates(&mut self) {
        if self.power_flushed {
            return;
        }
        self.power_flushed = true;
        self.power_pending = false;
        let updates = self.build_power_updates();
        for msg in updates.iter().rev() {
            self.send_priority_supported(msg);
        }
    }

    fn on_message(&mut self, m: Message) {
        if !matches!(
            m.id,
            msg::IDENTIFICATION_INFORMATION
                | msg::AUTHENTICATION_CERTIFICATE
                | msg::AUTHENTICATION_RESPONSE
        ) {
            self.out.push(Output::Event(Iap2Event::ControlRx {
                id: m.id,
                params_hex: m
                    .params
                    .iter()
                    .map(|p| (p.id, hex(&p.data[..p.data.len().min(32)])))
                    .collect(),
            }));
        }
        match m.id {
            msg::AUTHENTICATION_CERTIFICATE if self.state == Iap2State::AuthCertRequested => {
                self.auth_req_sent_at = None;
                let cert = m.param(0).map(|p| p.data.clone()).unwrap_or_default();
                if cert.is_empty() {
                    self.set_state(Iap2State::Failed);
                    return;
                }
                let (challenge_len, mfi_kind) = cert_challenge_spec(&cert);
                self.certificate = Some(cert.clone());
                self.out.push(Output::Event(Iap2Event::Certificate(cert)));
                tracing::info!(
                    mfi_kind,
                    challenge_len,
                    "iap2 auth certificate classified; sending challenge"
                );
                let req = Message::new(msg::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE).with(
                    Param::new(0, Bytes::copy_from_slice(&self.challenge[..challenge_len])),
                );
                self.send_message(&req);
                self.set_state(Iap2State::AuthChallengeSent);
            }
            msg::AUTHENTICATION_RESPONSE if self.state == Iap2State::AuthChallengeSent => {
                self.auth_req_sent_at = None;
                let Some(sig) = m.param(0).filter(|p| !p.data.is_empty()) else {
                    self.set_state(Iap2State::Failed);
                    return;
                };
                tracing::info!(
                    sig_len = sig.data.len(),
                    "iap2 received AuthenticationResponse (0xAA03)"
                );
                // We are the source; we forge no Apple secret and enforce no accessory-licensing
                // check, so accept and continue.
                self.auth_ok = true;
                self.send_message(&Message::new(msg::AUTHENTICATION_SUCCEEDED));
                self.set_state(Iap2State::AuthOk);
                if self.identified {
                    self.enter_ready();
                } else {
                    self.start_identification();
                }
            }
            msg::IDENTIFICATION_INFORMATION if self.state == Iap2State::IdentificationStarted => {
                let info = AccessoryInfo::from_message(&m);
                self.accepted_messages = info.messages_received.clone();
                self.identified = true;
                self.out.push(Output::Event(Iap2Event::Identified(info)));
                self.send_message(&Message::new(msg::IDENTIFICATION_ACCEPTED));
                self.set_state(Iap2State::IdentificationAccepted);
                if self.auth_ok {
                    self.enter_ready();
                } else {
                    self.start_authentication();
                }
            }
            msg::AUTHENTICATION_FAILED => self.set_state(Iap2State::Failed),
            0xae00 => {
                self.power_requested_params = m.params.iter().map(|p| p.id).collect();
                if self.state == Iap2State::Ready {
                    self.flush_power_updates();
                } else {
                    self.power_pending = true;
                }
            }
            0xae03 => {
                let cap = self.max_power_ma;
                let prev_cap = self.available_current_ma.unwrap_or(cap).min(cap);
                if let Some(p) = m.param(0).filter(|p| p.data.len() >= 2) {
                    self.available_current_ma = Some(u16::from_be_bytes([p.data[0], p.data[1]]));
                }
                let new_cap = self.available_current_ma.unwrap_or(cap).min(cap);
                if self.state == Iap2State::Ready {
                    if !self.power_flushed {
                        self.flush_power_updates();
                    } else if new_cap != prev_cap {
                        // If the initial 0xAE01 is still sitting unsent in `tx_queue`, update it
                        // in-place so we never exceed `AvailableCurrentForDevice` on the wire.
                        let updated = self.build_power_update().encode();
                        let mut patched_in_place = false;
                        for (_, queued) in &mut self.tx_queue {
                            if queued.len() >= 6 && queued[4..6] == [0xae, 0x01] {
                                *queued = updated.clone();
                                patched_in_place = true;
                                break;
                            }
                        }
                        if !patched_in_place {
                            self.send_supported(
                                &Message::new(0xae01)
                                    .with(Param::new(0, new_cap.to_be_bytes().to_vec())),
                            );
                        }
                    }
                } else {
                    self.power_pending = true;
                }
            }
            0xae02 => {
                self.power_pending = false;
                self.power_flushed = false;
                self.power_requested_params.clear();
            }
            0x4e03 if self.state == Iap2State::Ready => {
                self.send_supported(
                    &Message::new(0x4e04)
                        .with(Param::new(0, vec![0, 1]))
                        .with(Param::new(1, vec![])),
                );
            }
            0x5000 if self.state == Iap2State::Ready => {
                self.send_supported(&Message::new(0x5001).with(Param::group(
                    1,
                    &[
                        Param::new(0, vec![0]),
                        Param::string(7, ""),
                        Param::string(16, ""),
                    ],
                )));
            }
            0x4c00 if self.state == Iap2State::Ready => {
                self.send_supported(&Message::new(0x4c01).with(Param::group(
                    0,
                    &[
                        Param::string(0, "iPhone"),
                        Param::string(1, "1"),
                        Param::new(2, vec![0]),
                    ],
                )));
            }
            msg::CANCEL_IDENTIFICATION => {
                self.out.push(Output::Event(Iap2Event::Warning(
                    "accessory cancelled identification".into(),
                )));
                self.set_state(Iap2State::Failed);
            }
            _ => self.out.push(Output::Event(Iap2Event::Message(m))),
        }
    }

    fn send_supported(&mut self, message: &Message) {
        if self.accepted_messages.is_empty() || self.accepted_messages.contains(&message.id) {
            self.send_message(message);
        }
    }

    fn send_priority_supported(&mut self, message: &Message) {
        if self.accepted_messages.is_empty() || self.accepted_messages.contains(&message.id) {
            self.send_priority_message(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iap2::link::SessionDef;

    struct Accessory {
        seq: u8,
        last_rx: u8,
        df: Deframer,
    }

    impl Accessory {
        fn packet(&mut self, control: u8, payload: Bytes) -> Bytes {
            self.seq = self.seq.wrapping_add(1);
            let session = if payload.is_empty() || control & ctrl::SYN != 0 {
                0
            } else {
                10
            };
            Packet {
                control,
                seq: self.seq,
                ack: self.last_rx,
                session,
                payload,
            }
            .encode()
        }
        fn rx(&mut self, outs: &[Output]) -> Vec<Packet> {
            let mut v = Vec::new();
            for o in outs {
                if let Output::Send(b) = o {
                    self.df.push(b);
                }
            }
            while let Some(f) = self.df.next_frame() {
                if let Frame::Packet(p) = f {
                    if !p.payload.is_empty() || p.has(ctrl::SYN) {
                        self.last_rx = p.seq;
                    }
                    v.push(p);
                }
            }
            v
        }
        /// Receive packets and send a pure link ACK for each DATA packet so stop-and-wait advances.
        fn rx_all(&mut self, dev: &mut Iap2Device, outs: &[Output]) -> Vec<Packet> {
            let mut all = Vec::new();
            let mut cur = self.rx(outs);
            loop {
                let data_count = cur.iter().filter(|p| !p.payload.is_empty()).count();
                assert!(
                    data_count <= 1,
                    "stop-and-wait violated: {data_count} DATA packets in one batch"
                );
                let had_data = data_count > 0;
                all.extend(cur);
                if !had_data {
                    break;
                }
                let ack = Packet {
                    control: ctrl::ACK,
                    seq: self.seq,
                    ack: self.last_rx,
                    session: 0,
                    payload: Bytes::new(),
                }
                .encode();
                let next_outs = dev.on_bytes(&ack);
                cur = self.rx(&next_outs);
            }
            all
        }
    }

    fn states(outs: &[Output]) -> Vec<Iap2State> {
        outs.iter()
            .filter_map(|o| {
                if let Output::Event(Iap2Event::State(s)) = o {
                    Some(*s)
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn full_handshake_ident_first_mode_reaches_ready() {
        let mut dev = Iap2Device::with_options(0x40, [7; 32], 1000, false, false);
        let mut acc = Accessory {
            seq: 0x10,
            last_rx: 0,
            df: Deframer::default(),
        };

        let o = dev.on_bytes(&DETECT);
        assert_eq!(o, vec![Output::Send(Bytes::from_static(&DETECT))]);

        let sp = SyncPayload {
            sessions: vec![SessionDef {
                id: 10,
                kind: 0,
                version: 2,
            }],
            ..Default::default()
        };
        let o = dev.on_bytes(&acc.packet(ctrl::SYN, sp.encode()));
        let p = acc.rx(&o);
        assert!(p[0].has(ctrl::SYN) && p[0].has(ctrl::ACK));
        assert_eq!(p[0].ack, 0x11);
        assert_eq!(states(&o), vec![Iap2State::SynReceived]);

        let ack = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        let o = dev.on_bytes(&ack);
        let p = acc.rx(&o);
        assert_eq!(
            Message::decode(&p[0].payload).unwrap().id,
            msg::START_IDENTIFICATION
        );
        assert_eq!(
            states(&o),
            vec![Iap2State::Synced, Iap2State::IdentificationStarted]
        );

        let info = Message::new(msg::IDENTIFICATION_INFORMATION)
            .with(Param::string(ident::NAME, "MG3 HU"))
            .with(Param::string(ident::MANUFACTURER, "SAIC"))
            .encode();
        let o = dev.on_bytes(&acc.packet(ctrl::ACK, info));
        let ids: Vec<u16> = acc
            .rx_all(&mut dev, &o)
            .iter()
            .filter(|p| !p.payload.is_empty())
            .map(|p| Message::decode(&p.payload).unwrap().id)
            .collect();
        assert_eq!(
            ids,
            vec![
                msg::IDENTIFICATION_ACCEPTED,
                msg::REQUEST_AUTHENTICATION_CERTIFICATE
            ]
        );
        assert_ne!(
            dev.state(),
            Iap2State::Ready,
            "identification alone is insufficient"
        );

        let cert = Message::new(msg::AUTHENTICATION_CERTIFICATE)
            .with(Param::new(0, vec![0x30, 0x82, 1, 2]))
            .encode();
        let o = dev.on_bytes(&acc.packet(ctrl::ACK, cert));
        let p = acc.rx_all(&mut dev, &o);
        let m = Message::decode(&p[0].payload).unwrap();
        assert_eq!(m.id, msg::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE);
        assert_eq!(m.param(0).unwrap().data.len(), 32);
        assert_eq!(dev.certificate().unwrap().as_ref(), &[0x30, 0x82, 1, 2]);

        let resp = Message::new(msg::AUTHENTICATION_RESPONSE)
            .with(Param::new(0, vec![1; 64]))
            .encode();
        let o = dev.on_bytes(&acc.packet(ctrl::ACK, resp));
        let ids: Vec<u16> = acc
            .rx_all(&mut dev, &o)
            .iter()
            .filter(|p| !p.payload.is_empty())
            .map(|p| Message::decode(&p.payload).unwrap().id)
            .collect();
        assert_eq!(
            ids,
            vec![msg::AUTHENTICATION_SUCCEEDED, 0x4e09, 0x4e0a, 0x4e0b]
        );
        assert_eq!(dev.state(), Iap2State::Ready);
    }

    #[test]
    fn duplicate_packet_is_reacked_not_reprocessed() {
        let mut dev = Iap2Device::new(0, [0; 32]);
        let mut acc = Accessory {
            seq: 0,
            last_rx: 0,
            df: Deframer::default(),
        };
        dev.on_bytes(&acc.packet(ctrl::SYN, SyncPayload::default().encode()));
        let pkt = acc.packet(ctrl::ACK, Message::new(0x4E09).encode());
        let o1 = dev.on_bytes(&pkt);
        assert!(o1
            .iter()
            .any(|o| matches!(o, Output::Event(Iap2Event::Message(_)))));
        let o2 = dev.on_bytes(&pkt);
        assert!(!o2
            .iter()
            .any(|o| matches!(o, Output::Event(Iap2Event::Message(_)))));
        assert!(o2.iter().any(|o| matches!(o, Output::Send(_))));
    }

    #[test]
    fn reset_returns_to_detect() {
        let mut dev = Iap2Device::new(0, [0; 32]);
        let mut acc = Accessory {
            seq: 0,
            last_rx: 0,
            df: Deframer::default(),
        };
        dev.on_bytes(&acc.packet(ctrl::SYN, SyncPayload::default().encode()));
        dev.on_bytes(
            &Packet {
                control: ctrl::RST,
                seq: 9,
                ack: 0,
                session: 0,
                payload: Bytes::new(),
            }
            .encode(),
        );
        assert_eq!(dev.state(), Iap2State::Detect);
    }

    #[test]
    fn fragmented_certificate_is_reassembled_before_authentication_challenge() {
        let mut dev = Iap2Device::with_options(0xff, [7; 32], 1000, false, false);
        let mut acc = Accessory {
            seq: 0,
            last_rx: 0,
            df: Deframer::default(),
        };
        let syn = dev.on_bytes(&acc.packet(ctrl::SYN, SyncPayload::default().encode()));
        acc.rx(&syn);
        let ack = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        acc.rx(&dev.on_bytes(&ack));
        let info = Message::new(msg::IDENTIFICATION_INFORMATION)
            .with(Param::string(ident::NAME, "MG3"))
            .encode();
        let packet = acc.packet(ctrl::ACK, info);
        let o = dev.on_bytes(&packet);
        acc.rx_all(&mut dev, &o);
        let certificate = Message::new(msg::AUTHENTICATION_CERTIFICATE)
            .with(Param::new(0, vec![0x30; 908]))
            .encode();
        let first = dev.on_bytes(&acc.packet(ctrl::ACK, certificate.slice(..400)));
        assert!(!first
            .iter()
            .any(|o| matches!(o, Output::Event(Iap2Event::Certificate(_)))));
        acc.rx(&first);
        let second = dev.on_bytes(&acc.packet(ctrl::ACK, certificate.slice(400..)));
        assert!(second
            .iter()
            .any(|o| matches!(o, Output::Event(Iap2Event::Certificate(c)) if c.len()==908)));
        assert_eq!(dev.state(), Iap2State::AuthChallengeSent);
    }

    #[test]
    fn retransmitted_syn_does_not_change_sequence_and_unacked_tx_is_retried() {
        let mut dev = Iap2Device::new(0xff, [0; 32]);
        let mut acc = Accessory {
            seq: 0x18,
            last_rx: 0,
            df: Deframer::default(),
        };
        let syn = acc.packet(ctrl::SYN, SyncPayload::default().encode());
        let first = dev.on_bytes(&syn);
        let second = dev.on_bytes(&syn);
        let bytes = |outputs: Vec<Output>| {
            outputs
                .into_iter()
                .find_map(|o| {
                    if let Output::Send(b) = o {
                        Some(b)
                    } else {
                        None
                    }
                })
                .unwrap()
        };
        assert_eq!(bytes(first), bytes(second));
        dev.pending[0].1 = Instant::now() - Duration::from_secs(2);
        assert!(dev.tick().iter().any(|o| matches!(o, Output::Send(_))));
        assert_eq!(dev.pending[0].0.seq, 0);
    }

    #[test]
    fn unsolicited_authentication_success_cannot_mark_session_ready() {
        let mut dev = Iap2Device::new(0xff, [0; 32]);
        dev.on_message(Message::new(msg::AUTHENTICATION_RESPONSE).with(Param::new(0, vec![1; 64])));
        assert_eq!(dev.state(), Iap2State::Detect);
    }

    #[test]
    fn post_auth_subscriptions_respect_receiver_supported_message_list() {
        let mut dev = Iap2Device::new(0, [0; 32]);
        dev.state = Iap2State::Ready;
        dev.accepted_messages = vec![0x5001];
        dev.on_message(Message::new(0x5000));
        let packet = dev
            .out
            .iter()
            .find_map(|o| {
                if let Output::Send(b) = o {
                    Some(Packet::decode(b).unwrap().0)
                } else {
                    None
                }
            })
            .unwrap();
        let message = Message::decode(&packet.payload).unwrap();
        assert_eq!(message.id, 0x5001);
        assert_eq!(
            message.param(1).unwrap().children().unwrap()[0],
            Param::new(0, vec![0])
        );
        dev.out.clear();
        dev.on_message(Message::new(0x4c00));
        assert!(!dev.out.iter().any(|o| matches!(o, Output::Send(_))));
    }

    #[test]
    fn mg3_mfi_20c_rsa_certificate_uses_20_byte_challenge_and_power_updates() {
        // Real PKCS#7 DER structure matching the 2019 MG3 (Desay SV AS22, CN=IPA_2222AA...):
        // rsaEncryption (1.2.840.113549.1.1.1) + sha1WithRSAEncryption (1.2.840.113549.1.1.5).
        let mut mg3_cert = vec![0x30, 0x82, 0x03, 0x88];
        mg3_cert.extend_from_slice(OID_SHA1_WITH_RSA);
        mg3_cert.extend_from_slice(b"Apple iPod Accessories Certification Authority");
        mg3_cert.extend_from_slice(b"IPA_2222AA180523AA04AA6206AA627292");
        mg3_cert.extend_from_slice(OID_RSA_ENCRYPTION);
        assert_eq!(cert_challenge_spec(&mg3_cert), (20, "MFi-2.0C-RSA1024"));

        // MFi 3.0 ECDSA P-256 uses 32 bytes.
        let mut ecdsa_cert = vec![0x30, 0x82, 0x02, 0x58];
        ecdsa_cert.extend_from_slice(OID_EC_PUBLIC_KEY);
        assert_eq!(cert_challenge_spec(&ecdsa_cert), (32, "MFi-3.0-ECDSA"));

        let mut challenge = [0u8; 32];
        for (i, b) in challenge.iter_mut().enumerate() {
            *b = (i as u8) + 1;
        }
        let mut dev = Iap2Device::with_options(0xff, challenge, 1000, false, false);
        let mut acc = Accessory {
            seq: 0x20,
            last_rx: 0,
            df: Deframer::default(),
        };
        let sp = SyncPayload {
            sessions: vec![SessionDef {
                id: 1,
                kind: 0,
                version: 2,
            }],
            ..Default::default()
        };
        let syn_pkt = acc.packet(ctrl::SYN, sp.encode());
        acc.rx(&dev.on_bytes(&syn_pkt));
        let ack = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        acc.rx(&dev.on_bytes(&ack));

        // Exact MG3 AS22 declaration: messages_sent=[0xAE00, 0xAE02, 0xAE03], messages_received=[0xAE01].
        let info = Message::new(msg::IDENTIFICATION_INFORMATION)
            .with(Param::string(ident::NAME, "AS22"))
            .with(Param::new(
                ident::MESSAGES_SENT_BY_ACCESSORY,
                vec![0xae, 0x00, 0xae, 0x02, 0xae, 0x03],
            ))
            .with(Param::new(
                ident::MESSAGES_RECEIVED_FROM_DEVICE,
                vec![0xae, 0x01],
            ))
            .encode();
        let info_pkt = Point::ctrl_pkt(&mut acc, 1, info);
        let o = dev.on_bytes(&info_pkt);
        acc.rx_all(&mut dev, &o);

        // If MG3 sends 0xAE00 during auth (before Ready), remember requested params and flush at Ready.
        let start_pwr = Message::new(0xae00)
            .with(Param::new(0, vec![]))
            .with(Param::new(1, vec![]))
            .with(Param::new(5, vec![]))
            .encode();
        let pwr_pkt = Point::ctrl_pkt(&mut acc, 1, start_pwr);
        let o = dev.on_bytes(&pwr_pkt);
        acc.rx_all(&mut dev, &o);

        let cert_msg = Message::new(msg::AUTHENTICATION_CERTIFICATE)
            .with(Param::new(0, mg3_cert))
            .encode();
        let out = dev.on_bytes(&Point::ctrl_pkt(&mut acc, 1, cert_msg));
        let pkts = acc.rx_all(&mut dev, &out);
        let req = Message::decode(&pkts[0].payload).unwrap();
        assert_eq!(req.id, msg::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE);
        assert_eq!(
            req.param(0).unwrap().data.as_ref(),
            &challenge[..20],
            "MFi 2.0C Coprocessor requires exact 20-byte SHA-1 challenge"
        );

        // 128-byte RSA-1024 signature in 0xAA03 -> Ready + 0xAA05 + single atomic 0xAE01!
        let resp = Message::new(msg::AUTHENTICATION_RESPONSE)
            .with(Param::new(0, vec![0xab; 128]))
            .encode();
        let out = dev.on_bytes(&Point::ctrl_pkt(&mut acc, 1, resp));
        let data_pkts: Vec<Packet> = acc
            .rx_all(&mut dev, &out)
            .into_iter()
            .filter(|p| !p.payload.is_empty())
            .collect();
        let sent_ids: Vec<u16> = data_pkts
            .iter()
            .map(|p| Message::decode(&p.payload).unwrap().id)
            .collect();
        assert_eq!(sent_ids, vec![msg::AUTHENTICATION_SUCCEEDED, 0xae01]);
        let pwr_msg = Message::decode(&data_pkts[1].payload).unwrap();
        assert_eq!(pwr_msg.param(0).unwrap().data.as_ref(), &[0x03, 0xe8]);
        assert_eq!(pwr_msg.param(1).unwrap().data.as_ref(), &[0x01]);
        assert_eq!(pwr_msg.param(5).unwrap().data.as_ref(), &[0x01]);
        assert_eq!(dev.state(), Iap2State::Ready);

        // Regression test for v0.4.0 MG3 post-auth burst: when MG3 sends 0xAE00 (with old ack
        // before 0xAA05) followed immediately by 0xAE03 (carrying the ACK + 500 mA budget) in one
        // drained RX batch, the stale 9-byte pure ACK is coalesced away so a single 0xAE01 packet
        // acknowledges BOTH messages atomically!
        dev.on_message(Message::new(0xae02));
        dev.out.clear();
        dev.send_message(&Message::new(msg::AUTHENTICATION_SUCCEEDED));
        let aa05_tx = acc.rx(&std::mem::take(&mut dev.out));
        assert_eq!(aa05_tx.len(), 1);
        let aa05_seq = aa05_tx[0].seq;

        acc.seq = acc.seq.wrapping_add(1);
        let pkt_ae00 = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: aa05_seq.wrapping_sub(1),
            session: 1,
            payload: Message::new(0xae00).encode(),
        }
        .encode();
        acc.seq = acc.seq.wrapping_add(1);
        let pkt_ae03 = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: aa05_seq,
            session: 1,
            payload: Message::new(0xae03)
                .with(Param::new(0, vec![0x01, 0xf4]))
                .encode(),
        }
        .encode();
        let mut combined_rx = pkt_ae00.to_vec();
        combined_rx.extend_from_slice(&pkt_ae03);
        let burst_out = dev.on_bytes(&combined_rx);
        let burst_sends: Vec<&Bytes> = burst_out
            .iter()
            .filter_map(|o| match o {
                Output::Send(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(
            burst_sends.len(),
            1,
            "stale 9-byte pure ACK must be coalesced into the promoted 0xAE01 DATA packet"
        );
        let (promoted, _) = Packet::decode(burst_sends[0]).unwrap();
        assert_eq!(promoted.ack, acc.seq);
        let promoted_msg = Message::decode(&promoted.payload).unwrap();
        assert_eq!(promoted_msg.id, 0xae01);
        assert_eq!(promoted_msg.param(0).unwrap().data.as_ref(), &[0x01, 0xf4]);
        assert_eq!(promoted_msg.param(1).unwrap().data.as_ref(), &[0x01]);

        // Verify transient Bulk OUT NAK schedules fast 220 ms resend with updated ack without failing.
        dev.on_send_nak(burst_sends[0]);
        dev.nak_retry_at = Some(Instant::now() - Duration::from_millis(1));
        let retry_out = dev.tick();
        assert_eq!(dev.state(), Iap2State::Ready);
        assert!(retry_out.iter().any(|o| matches!(o, Output::Send(_))));
        let ack_done = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: promoted.seq,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        dev.on_bytes(&ack_done);
        assert!(!dev.has_unacked_tx());
    }

    #[test]
    fn default_auth_first_mg3_handshake_completes_ais_12_then_13_and_power_updates() {
        let mut mg3_cert = vec![0x30, 0x82, 0x03, 0x88];
        mg3_cert.extend_from_slice(OID_SHA1_WITH_RSA);
        mg3_cert.extend_from_slice(b"IPA_2222AA180523AA04AA6206AA627292");
        mg3_cert.extend_from_slice(OID_RSA_ENCRYPTION);

        let mut dev = Iap2Device::new(0xff, [0x42; 32]);
        let mut acc = Accessory {
            seq: 0x59,
            last_rx: 0,
            df: Deframer::default(),
        };
        let sp = SyncPayload {
            sessions: vec![SessionDef {
                id: 1,
                kind: 0,
                version: 2,
            }],
            ..Default::default()
        };
        let syn_in = acc.packet(ctrl::SYN, sp.encode());
        let syn_out = dev.on_bytes(&syn_in);
        acc.rx(&syn_out);
        let ack_syn = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        let o = dev.on_bytes(&ack_syn);
        let p = acc.rx(&o);
        assert_eq!(
            Message::decode(&p[0].payload).unwrap().id,
            msg::REQUEST_AUTHENTICATION_CERTIFICATE,
            "default Apple AIS §12 order must request authentication certificate FIRST"
        );
        assert_eq!(
            states(&o),
            vec![Iap2State::Synced, Iap2State::AuthCertRequested]
        );

        let cert_msg = Message::new(msg::AUTHENTICATION_CERTIFICATE)
            .with(Param::new(0, mg3_cert))
            .encode();
        let o = dev.on_bytes(&Point::ctrl_pkt(&mut acc, 1, cert_msg));
        let p = acc.rx_all(&mut dev, &o);
        let chal = Message::decode(&p[0].payload).unwrap();
        assert_eq!(chal.id, msg::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE);
        assert_eq!(chal.param(0).unwrap().data.len(), 20);

        let resp_msg = Message::new(msg::AUTHENTICATION_RESPONSE)
            .with(Param::new(0, vec![0xcd; 128]))
            .encode();
        let o = dev.on_bytes(&Point::ctrl_pkt(&mut acc, 1, resp_msg));
        let p = acc.rx(&o);
        assert_eq!(
            Message::decode(&p[0].payload).unwrap().id,
            msg::AUTHENTICATION_SUCCEEDED
        );
        // AS22 sends ACK of 0xAA05 followed immediately by 0xAE00 + 0xAE03 while we send 0x1D00!
        let ack_aa05 = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        let o_id_start = dev.on_bytes(&ack_aa05);
        let p_id_start = acc.rx(&o_id_start);
        assert_eq!(
            Message::decode(&p_id_start[0].payload).unwrap().id,
            msg::START_IDENTIFICATION,
            "0x1D00 StartIdentification must follow 0xAA05 AuthenticationSucceeded"
        );

        let pwr_req = Message::new(0xae00)
            .with(Param::new(0, vec![]))
            .with(Param::new(1, vec![]))
            .encode();
        let pwr_src = Message::new(0xae03)
            .with(Param::new(0, vec![0x03, 0xe8]))
            .with(Param::new(1, vec![0x01]))
            .encode();
        let pwr_req_pkt = Point::ctrl_pkt(&mut acc, 1, pwr_req);
        let pwr_req_out = dev.on_bytes(&pwr_req_pkt);
        acc.rx(&pwr_req_out);
        let pwr_src_pkt = Point::ctrl_pkt(&mut acc, 1, pwr_src);
        let pwr_src_out = dev.on_bytes(&pwr_src_pkt);
        acc.rx(&pwr_src_out);
        assert_ne!(
            dev.state(),
            Iap2State::Ready,
            "must wait for 0x1D01 IdentificationInformation before Ready"
        );

        let info = Message::new(msg::IDENTIFICATION_INFORMATION)
            .with(Param::string(ident::NAME, "AS22"))
            .with(Param::new(
                ident::MESSAGES_RECEIVED_FROM_DEVICE,
                vec![0xae, 0x01],
            ))
            .encode();
        let o_ident = dev.on_bytes(&Point::ctrl_pkt(&mut acc, 1, info));
        let data_pkts: Vec<Packet> = acc
            .rx_all(&mut dev, &o_ident)
            .into_iter()
            .filter(|p| !p.payload.is_empty())
            .collect();
        let sent_ids: Vec<u16> = data_pkts
            .iter()
            .map(|p| Message::decode(&p.payload).unwrap().id)
            .collect();
        assert_eq!(sent_ids, vec![msg::IDENTIFICATION_ACCEPTED, 0xae01]);
        assert_eq!(dev.state(), Iap2State::Ready);
    }

    #[test]
    fn power_split_and_pre_ident_auth_fallback_work() {
        let mut dev = Iap2Device::with_options(0x10, [0x11; 32], 500, true, true);
        let mut acc = Accessory {
            seq: 0x30,
            last_rx: 0,
            df: Deframer::default(),
        };
        let sp = SyncPayload {
            sessions: vec![SessionDef {
                id: 1,
                kind: 0,
                version: 2,
            }],
            ..Default::default()
        };
        let syn_in = acc.packet(ctrl::SYN, sp.encode());
        let syn_out = dev.on_bytes(&syn_in);
        acc.rx(&syn_out);
        let ack_syn = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        let o_auth = dev.on_bytes(&ack_syn);
        let p_auth = acc.rx(&o_auth);
        assert_eq!(
            Message::decode(&p_auth[0].payload).unwrap().id,
            msg::REQUEST_AUTHENTICATION_CERTIFICATE
        );

        // Simulate an accessory that ignores pre-ident 0xAA00 for >750 ms -> automatic fallback to 0x1D00!
        dev.auth_req_sent_at = Some(Instant::now() - Duration::from_millis(800));
        let fb = dev.tick();
        let p_fb = acc.rx(&fb);
        assert_eq!(p_fb[0].seq, p_auth[0].seq);
        assert_eq!(
            Message::decode(&p_fb[0].payload).unwrap().id,
            msg::START_IDENTIFICATION
        );
        assert_eq!(dev.state(), Iap2State::IdentificationStarted);

        let info = Message::new(msg::IDENTIFICATION_INFORMATION)
            .with(Param::new(7, vec![0xae, 0x01]))
            .encode();
        let info_pkt = Point::ctrl_pkt(&mut acc, 1, info);
        let info_out = dev.on_bytes(&info_pkt);
        acc.rx_all(&mut dev, &info_out);

        let ae00_pkt = Point::ctrl_pkt(&mut acc, 1, Message::new(0xae00).encode());
        let ae00_out = dev.on_bytes(&ae00_pkt);
        acc.rx_all(&mut dev, &ae00_out);

        let cert_pkt = Point::ctrl_pkt(
            &mut acc,
            1,
            Message::new(msg::AUTHENTICATION_CERTIFICATE)
                .with(Param::new(0, vec![0x30, 0x82, 1, 2]))
                .encode(),
        );
        let cert_out = dev.on_bytes(&cert_pkt);
        acc.rx_all(&mut dev, &cert_out);
        let final_out = dev.on_bytes(&Point::ctrl_pkt(
            &mut acc,
            1,
            Message::new(msg::AUTHENTICATION_RESPONSE)
                .with(Param::new(0, vec![9; 64]))
                .encode(),
        ));
        let sent_ids: Vec<u16> = acc
            .rx_all(&mut dev, &final_out)
            .into_iter()
            .filter(|p| !p.payload.is_empty())
            .map(|p| Message::decode(&p.payload).unwrap().id)
            .collect();
        assert_eq!(
            sent_ids,
            vec![msg::AUTHENTICATION_SUCCEEDED, 0xae01, 0xae01],
            "power_split=true must emit two separate 0xAE01 messages"
        );
        assert_eq!(dev.state(), Iap2State::Ready);
    }

    #[test]
    fn transport_identity_modes_omit_unacked_0x4e0e_and_prioritize_0xae01_power_update() {
        for (ungated, transport_only, expected_after_ae00) in [
            (
                true,
                false,
                vec![
                    msg::IDENTIFICATION_ACCEPTED,
                    0xae01,
                    msg::DEVICE_UUID_UPDATE,
                    msg::DEVICE_INFORMATION_UPDATE,
                    msg::DEVICE_LANGUAGE_UPDATE,
                    msg::DEVICE_TIME_UPDATE,
                ],
            ),
            (
                true,
                true,
                vec![
                    msg::IDENTIFICATION_ACCEPTED,
                    0xae01,
                    msg::DEVICE_UUID_UPDATE,
                ],
            ),
            (false, false, vec![msg::IDENTIFICATION_ACCEPTED, 0xae01]),
        ] {
            let mut dev = Iap2Device::with_options(0x20, [0x22; 32], 1000, true, false)
                .with_transport_identity(
                    ungated,
                    transport_only,
                    "4E:4A:ED:1A:EE:59",
                    crate::runtime_config::UDID_40_HEX,
                );
            let mut acc = Accessory {
                seq: 0x50,
                last_rx: 0,
                df: Deframer::default(),
            };
            let sp = SyncPayload {
                sessions: vec![SessionDef {
                    id: 1,
                    kind: 0,
                    version: 2,
                }],
                ..Default::default()
            };
            let syn_in = acc.packet(ctrl::SYN, sp.encode());
            let syn_out = dev.on_bytes(&syn_in);
            acc.rx(&syn_out);
            let ack_syn = Packet {
                control: ctrl::ACK,
                seq: acc.seq,
                ack: acc.last_rx,
                session: 0,
                payload: Bytes::new(),
            }
            .encode();
            let o_auth = dev.on_bytes(&ack_syn);
            acc.rx(&o_auth);

            let cert_pkt = Point::ctrl_pkt(
                &mut acc,
                1,
                Message::new(msg::AUTHENTICATION_CERTIFICATE)
                    .with(Param::new(0, b"IPA_2222AA".to_vec()))
                    .encode(),
            );
            let o_cert = dev.on_bytes(&cert_pkt);
            acc.rx_all(&mut dev, &o_cert);

            let resp_pkt = Point::ctrl_pkt(
                &mut acc,
                1,
                Message::new(msg::AUTHENTICATION_RESPONSE)
                    .with(Param::new(0, vec![0xaa; 128]))
                    .encode(),
            );
            let o_resp = dev.on_bytes(&resp_pkt);
            acc.rx_all(&mut dev, &o_resp);

            let info_pkt = Point::ctrl_pkt(
                &mut acc,
                1,
                Message::new(msg::IDENTIFICATION_INFORMATION)
                    .with(Param::new(
                        ident::MESSAGES_RECEIVED_FROM_DEVICE,
                        vec![0xae, 0x01],
                    ))
                    .encode(),
            );
            // Receive 0x1D02 (IdentificationAccepted) first without ACKing the burst yet, then
            // inject AS22's post-ident 0xAE00 + 0xAE03 (carrying cumulative ACK for 0x1D02):
            // 0xAE01 MUST jump ahead of any queued 0x4E0x notifications, and 0x4E0E MUST NEVER appear!
            let o_info = dev.on_bytes(&info_pkt);
            let mut pkts = acc.rx(&o_info);
            let mut pwr_payload = Message::new(0xae00)
                .with(Param::new(0, vec![]))
                .with(Param::new(1, vec![]))
                .encode()
                .to_vec();
            pwr_payload.extend_from_slice(
                &Message::new(0xae03)
                    .with(Param::new(0, vec![0x05, 0xdc]))
                    .with(Param::new(1, vec![0x01]))
                    .encode(),
            );
            let o_pwr = dev.on_bytes(&Point::ctrl_pkt(&mut acc, 1, Bytes::from(pwr_payload)));
            pkts.extend(acc.rx_all(&mut dev, &o_pwr));
            let msgs: Vec<Message> = pkts
                .into_iter()
                .filter(|p| !p.payload.is_empty())
                .map(|p| Message::decode(&p.payload).unwrap())
                .collect();
            let got_ids: Vec<u16> = msgs.iter().map(|m| m.id).collect();
            assert_eq!(got_ids, expected_after_ae00);
            assert!(
                !got_ids.contains(&msg::DEVICE_TRANSPORT_IDENTIFIER_NOTIFICATION),
                "0x4E0E must never be emitted on wired USB"
            );
        }
    }

    #[test]
    fn post_power_4e0e_fires_untracked_strictly_after_0xae01_ack() {
        let mut dev = Iap2Device::with_options(0x20, [0x22; 32], 1000, true, false)
            .with_transport_identity_ex(
                true,
                false,
                true,
                "D0:81:7A:43:50:32",
                crate::runtime_config::UDID_24_HEX,
            );
        let mut acc = Accessory {
            seq: 0x50,
            last_rx: 0,
            df: Deframer::default(),
        };
        let sp = SyncPayload {
            sessions: vec![SessionDef {
                id: 1,
                kind: 0,
                version: 2,
            }],
            ..Default::default()
        };
        let syn_out = dev.on_bytes(&acc.packet(ctrl::SYN, sp.encode()));
        acc.rx(&syn_out);
        let ack_syn = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        acc.rx(&dev.on_bytes(&ack_syn));

        let cert_out = dev.on_bytes(&Point::ctrl_pkt(
            &mut acc,
            1,
            Message::new(msg::AUTHENTICATION_CERTIFICATE)
                .with(Param::new(0, b"IPA_2222AA".to_vec()))
                .encode(),
        ));
        acc.rx_all(&mut dev, &cert_out);

        let resp_out = dev.on_bytes(&Point::ctrl_pkt(
            &mut acc,
            1,
            Message::new(msg::AUTHENTICATION_RESPONSE)
                .with(Param::new(0, vec![0xaa; 128]))
                .encode(),
        ));
        acc.rx_all(&mut dev, &resp_out);

        let info_out = dev.on_bytes(&Point::ctrl_pkt(
            &mut acc,
            1,
            Message::new(msg::IDENTIFICATION_INFORMATION)
                .with(Param::new(
                    ident::MESSAGES_RECEIVED_FROM_DEVICE,
                    vec![0xae, 0x01],
                ))
                .encode(),
        ));
        let mut pkts = acc.rx(&info_out);
        let pwr_in = Message::new(0xae00)
            .with(Param::new(0, vec![]))
            .with(Param::new(1, vec![]))
            .encode();
        let o_pwr = dev.on_bytes(&Point::ctrl_pkt(&mut acc, 1, pwr_in));
        pkts.extend(acc.rx_all(&mut dev, &o_pwr));

        let ids: Vec<u16> = pkts
            .into_iter()
            .filter(|p| !p.payload.is_empty())
            .map(|p| Message::decode(&p.payload).unwrap().id)
            .collect();
        assert_eq!(
            ids,
            vec![
                msg::IDENTIFICATION_ACCEPTED,
                0xae01,
                msg::DEVICE_UUID_UPDATE,
                msg::DEVICE_INFORMATION_UPDATE,
                msg::DEVICE_LANGUAGE_UPDATE,
                msg::DEVICE_TIME_UPDATE,
                msg::DEVICE_TRANSPORT_IDENTIFIER_NOTIFICATION,
            ]
        );
        assert!(
            !dev.has_unacked_tx(),
            "untracked 0x4E0E must never leave un-ACKed pending packets"
        );
    }

    #[test]
    fn syn_ack_clamps_peer_limits_for_as22_and_extreme_bounds() {
        let mut dev = Iap2Device::new(0x5a, [0; 32]);
        let mut acc = Accessory {
            seq: 0x59,
            last_rx: 0,
            df: Deframer::default(),
        };
        let as22_syn = SyncPayload {
            version: 1,
            max_outstanding: 5,
            max_packet_len: 4086,
            retransmit_timeout_ms: 1000,
            cumulative_ack_timeout_ms: 22,
            max_retransmissions: 3,
            max_cumulative_acks: 3,
            sessions: vec![SessionDef {
                id: 1,
                kind: 0,
                version: 2,
            }],
        };
        let outs = dev.on_bytes(&acc.packet(ctrl::SYN, as22_syn.encode()));
        let pkts = acc.rx(&outs);
        assert_eq!(pkts.len(), 1);
        let reply = SyncPayload::decode(&pkts[0].payload).unwrap();
        assert_eq!(reply, as22_syn);

        let mut dev_low = Iap2Device::new(0x10, [0; 32]);
        let low_syn = SyncPayload {
            max_outstanding: 0,
            max_packet_len: 16,
            ..as22_syn.clone()
        };
        let low_outs = dev_low.on_bytes(&acc.packet(ctrl::SYN, low_syn.encode()));
        let low_pkts = acc.rx(&low_outs);
        let low_reply = SyncPayload::decode(&low_pkts[0].payload).unwrap();
        assert_eq!(low_reply.max_outstanding, 1);
        assert_eq!(low_reply.max_packet_len, 64);

        let mut dev_high = Iap2Device::new(0x10, [0; 32]);
        let high_syn = SyncPayload {
            max_outstanding: 250,
            max_packet_len: 65535,
            ..as22_syn
        };
        let high_outs = dev_high.on_bytes(&acc.packet(ctrl::SYN, high_syn.encode()));
        let high_pkts = acc.rx(&high_outs);
        let high_reply = SyncPayload::decode(&high_pkts[0].payload).unwrap();
        assert_eq!(high_reply.max_outstanding, 127);
        assert_eq!(high_reply.max_packet_len, 65535);
    }

    #[test]
    fn ignored_session_packet_emits_pure_ack_after_prior_tx_in_same_batch() {
        let mut dev = Iap2Device::with_options(0x10, [0; 32], 1000, false, false);
        let mut acc = Accessory {
            seq: 0x30,
            last_rx: 0,
            df: Deframer::default(),
        };
        let sp = SyncPayload {
            sessions: vec![SessionDef {
                id: 1,
                kind: 0,
                version: 2,
            }],
            ..Default::default()
        };
        let syn_out = dev.on_bytes(&acc.packet(ctrl::SYN, sp.encode()));
        acc.rx(&syn_out);
        let ack_syn = Packet {
            control: ctrl::ACK,
            seq: acc.seq,
            ack: acc.last_rx,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        acc.rx(&dev.on_bytes(&ack_syn));

        // Packet 1 triggers IDENTIFICATION_ACCEPTED (pushing Output::Send to self.out);
        // Packet 2 arrives in the same on_bytes batch on an ignored session (0) and
        // must still emit a pure ACK covering Packet 2's sequence number.
        let p1 = Point::ctrl_pkt(
            &mut acc,
            1,
            Message::new(msg::IDENTIFICATION_INFORMATION)
                .with(Param::string(ident::NAME, "AS22"))
                .encode(),
        );
        let p1_seq = acc.seq;
        let p2 = Point::ctrl_pkt(&mut acc, 0, Bytes::from_static(b"hello"));
        let p2_seq = acc.seq;

        let mut batch = Vec::with_capacity(p1.len() + p2.len());
        batch.extend_from_slice(&p1);
        batch.extend_from_slice(&p2);

        let outs = dev.on_bytes(&batch);
        assert!(outs.iter().any(|o| matches!(
            o,
            Output::Event(Iap2Event::Warning(w)) if w == "data on session 0 (5 bytes) ignored"
        )));
        let sent = acc.rx(&outs);
        assert_eq!(sent.len(), 2);
        assert!(!sent[0].payload.is_empty());
        assert_eq!(sent[0].ack, p1_seq);
        assert!(sent[1].payload.is_empty());
        assert!(sent[1].has(ctrl::ACK));
        assert_eq!(sent[1].ack, p2_seq);
    }

    struct Point;
    impl Point {
        fn ctrl_pkt(acc: &mut Accessory, session: u8, payload: Bytes) -> Bytes {
            acc.seq = acc.seq.wrapping_add(1);
            Packet {
                control: ctrl::ACK,
                seq: acc.seq,
                ack: acc.last_rx,
                session,
                payload,
            }
            .encode()
        }
    }
}
