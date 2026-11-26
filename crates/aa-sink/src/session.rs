//! Sans-IO Android Auto (GAL v1.6) Head-Unit session state machine + zero-copy H.264 Annex-B ->
//! AVCC converter for `VideoRing`.

use crate::frame::{encode_message, EncryptedDeframer, RecordCipher, WireMessage};
use crate::proto::*;
use crate::tls::TlsEngine;
use anyhow::{anyhow, Result};
use bridge_core::input::{AaTouchAction, AaTouchEvent, InputMapper, KeyCode, Surface};
use bridge_core::ring::Frame;
use bytes::Bytes;
use carplay_target::h264::{split_annexb, AccessUnit, NalType};
use prost::Message as _;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AaPhase {
    Version,
    TlsHandshake,
    ServiceDiscovery,
    Streaming,
    Closed,
}

#[derive(Debug, Clone)]
pub struct AaConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub density: u32,
    pub margin_w: u32,
    pub margin_h: u32,
}

impl Default for AaConfig {
    fn default() -> Self {
        Self {
            width: 800,
            height: 480,
            fps: 30,
            density: 140,
            margin_w: 0,
            margin_h: 80,
        }
    }
}

impl AaConfig {
    pub fn normalized_resolution(&self) -> (i32, u32, u32) {
        if self.width >= 1920 || self.height >= 1080 {
            (VIDEO_RES_1920X1080, 1920, 1080)
        } else if self.width >= 1024 || self.height >= 600 {
            (VIDEO_RES_1280X720, 1280, 720)
        } else {
            (VIDEO_RES_800X480, 800, 480)
        }
    }

    /// Active content viewport `(active_w, active_h, off_x, off_y)` inside the full codec frame.
    pub fn active_viewport(&self) -> (u32, u32, u32, u32) {
        let (_, w, h) = self.normalized_resolution();
        let mw = self.margin_w.min(w.saturating_sub(64));
        let mh = self.margin_h.min(h.saturating_sub(64));
        (
            w.saturating_sub(mw).max(1),
            h.saturating_sub(mh).max(1),
            mw / 2,
            mh / 2,
        )
    }

    pub fn touch_dimensions(&self) -> (u32, u32) {
        let (aw, ah, _, _) = self.active_viewport();
        (aw, ah)
    }
}

fn scale_panel_coord(val: u32, max_val: u32, dim: u32) -> u16 {
    let span = u64::from(dim.saturating_sub(1));
    let max_v = u64::from(max_val.max(1));
    let clamped = u64::from(val.min(max_val));
    ((clamped * span + max_v / 2) / max_v).min(u64::from(u16::MAX)) as u16
}

/// Closed reason emitted when a live AA session closes cleanly so BT Wireless can re-trigger a
/// fresh session with updated display resolution, FPS, DPI, or margin settings without disconnecting
/// USB0/CarPlay (intentionally omits `ByeByeRequest`, since both `reason=1` and `reason=2`
/// suppress phone auto-reconnect).
pub const RESTART_SESSION_REASON: &str = "restarting AA session for display config";
pub const PHONE_BYEBYE_PREFIX: &str = "phone ended AA session (";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AaEvent {
    Write(Vec<u8>),
    Phase(AaPhase),
    PhoneIdentified { name: String, model_label: String },
    VideoStarted,
    VideoStopped,
    VideoFocusChanged { projected: bool },
    VideoCodecConfig(Vec<u8>),
    VideoFrame { timestamp_us: u64, annexb: Vec<u8> },
    AudioPcm { channel: u8, pcm_s16le: Vec<u8> },
    MicRequested(bool),
    Closed(String),
}

const OPEN_SERVICE_CHANNELS: [u8; 7] = [
    CH_SENSOR,
    CH_VIDEO,
    CH_MEDIA_AUDIO,
    CH_GUIDANCE_AUDIO,
    CH_SYSTEM_AUDIO,
    CH_MIC,
    CH_INPUT,
];

struct CipherBorrow<'a>(&'a mut dyn TlsEngine);
impl RecordCipher for CipherBorrow<'_> {
    fn encrypt_record(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        self.0.encrypt_record(plaintext)
    }
    fn decrypt_record(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        self.0.decrypt_record(ciphertext)
    }
}

pub struct AaSession {
    cfg: AaConfig,
    tls: Box<dyn TlsEngine>,
    tls_ready: bool,
    deframer: EncryptedDeframer,
    phase: AaPhase,
    opened: Vec<u8>,
    media_sessions: HashMap<u8, i32>,
    touch_mapper: InputMapper,
    input_drop_warned: bool,
    night_mode: bool,
    mic_open: bool,
}

impl AaSession {
    pub fn new(cfg: AaConfig, tls: Box<dyn TlsEngine>) -> Self {
        let (tw, th) = cfg.touch_dimensions();
        let mapper = InputMapper::new(Surface {
            panel_w: tw,
            panel_h: th,
            aa_w: tw,
            aa_h: th,
        });
        Self {
            cfg,
            tls,
            tls_ready: false,
            deframer: EncryptedDeframer::new(),
            phase: AaPhase::Version,
            opened: Vec::new(),
            media_sessions: HashMap::new(),
            touch_mapper: mapper,
            input_drop_warned: false,
            night_mode: false,
            mic_open: false,
        }
    }

    pub fn phase(&self) -> AaPhase {
        self.phase
    }

    pub fn set_initial_night_mode(&mut self, night: bool) {
        self.night_mode = night;
    }

    pub fn start(&mut self) -> Result<Vec<AaEvent>> {
        let mut out = vec![AaEvent::Phase(AaPhase::Version)];
        let mut ver = Vec::with_capacity(4);
        ver.extend_from_slice(&GAL_VERSION_MAJOR.to_be_bytes());
        ver.extend_from_slice(&GAL_VERSION_MINOR.to_be_bytes());
        self.emit_msg(
            &mut out,
            CH_CONTROL,
            false,
            false,
            MSG_VERSION_REQUEST,
            &ver,
        )?;
        Ok(out)
    }

    pub fn on_bytes(&mut self, bytes: &[u8]) -> Result<Vec<AaEvent>> {
        self.deframer.push(bytes);
        let mut out = Vec::new();
        loop {
            let next = if self.tls_ready {
                self.deframer
                    .next_message(Some(&mut CipherBorrow(self.tls.as_mut())))?
            } else {
                self.deframer.next_message(None)?
            };
            let Some(msg) = next else { break };
            self.dispatch(msg, &mut out)?;
            if self.phase == AaPhase::Closed {
                break;
            }
        }
        Ok(out)
    }

    /// Forward a CarPlay touchscreen event `(down, x, y)` in `0..=max_x` × `0..=max_y` coordinates
    /// onto Android Auto's `CH_INPUT` channel with monotonic nanosecond timestamps.
    pub fn on_car_touch(
        &mut self,
        down: bool,
        x: u32,
        y: u32,
        max_x: u32,
        max_y: u32,
        timestamp_ns: u64,
    ) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        if !self.tls_ready || !self.opened.contains(&CH_INPUT) {
            if !self.input_drop_warned {
                self.input_drop_warned = true;
                tracing::warn!(
                    tls_ready = self.tls_ready,
                    ch_input_open = self.opened.contains(&CH_INPUT),
                    down,
                    "aa: dropping touch event before CH_INPUT ready"
                );
            }
            return Ok(out);
        }
        let (_, pw, ph) = self.cfg.normalized_resolution();
        let (aw, ah, off_x, off_y) = self.cfg.active_viewport();
        let px = scale_panel_coord(x, max_x, pw.max(1));
        let py = scale_panel_coord(y, max_y, ph.max(1));
        let mx = u32::from(px).saturating_sub(off_x).min(aw - 1) as u16;
        let my = u32::from(py).saturating_sub(off_y).min(ah - 1) as u16;
        let Some(mapped) = self.touch_mapper.on_panel_touch(down, mx, my) else {
            return Ok(out);
        };
        self.emit_touch_report(&mut out, mapped, timestamp_ns)?;
        Ok(out)
    }

    /// Release any depressed pointer on focus loss / teardown and reset touch tracking state.
    pub fn on_car_clear_touch(&mut self, timestamp_ns: u64) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        if self.tls_ready && self.opened.contains(&CH_INPUT) {
            if let Some(&(_, lx, ly)) = self.touch_mapper.active_pointers().first() {
                if let Some(mapped) = self.touch_mapper.on_panel_touch(
                    false,
                    lx.min(u32::from(u16::MAX)) as u16,
                    ly.min(u32::from(u16::MAX)) as u16,
                ) {
                    self.emit_touch_report(&mut out, mapped, timestamp_ns)?;
                }
            }
        }
        self.touch_mapper.clear_active();
        Ok(out)
    }

    fn emit_touch_report(
        &mut self,
        out: &mut Vec<AaEvent>,
        mapped: AaTouchEvent,
        timestamp_ns: u64,
    ) -> Result<()> {
        let action = match mapped.action {
            AaTouchAction::Down => POINTER_ACTION_DOWN,
            AaTouchAction::Up => POINTER_ACTION_UP,
            AaTouchAction::Move => POINTER_ACTION_MOVED,
            AaTouchAction::PointerDown => POINTER_ACTION_POINTER_DOWN,
            AaTouchAction::PointerUp => POINTER_ACTION_POINTER_UP,
        };
        let (px0, py0) = mapped
            .pointers
            .first()
            .map(|&(_, px, py)| (px, py))
            .unwrap_or((0, 0));
        if matches!(
            mapped.action,
            AaTouchAction::Down
                | AaTouchAction::Up
                | AaTouchAction::PointerDown
                | AaTouchAction::PointerUp
        ) {
            tracing::info!(
                action = ?mapped.action,
                x = px0,
                y = py0,
                ts_ns = timestamp_ns,
                "aa: CH_INPUT touch event"
            );
        } else {
            tracing::debug!(
                action = ?mapped.action,
                x = px0,
                y = py0,
                ts_ns = timestamp_ns,
                "aa: CH_INPUT touch move"
            );
        }
        let report = InputReport {
            timestamp: timestamp_ns,
            disp_channel_id: None,
            touch_event: Some(TouchEvent {
                pointer_data: mapped
                    .pointers
                    .into_iter()
                    .map(|(id, px, py)| Pointer {
                        x: px,
                        y: py,
                        pointer_id: id,
                    })
                    .collect(),
                action_index: Some(mapped.action_index),
                action: Some(action),
            }),
            key_event: None,
        };
        self.emit_proto(out, CH_INPUT, false, INPUT_REPORT, &report)
    }

    /// Translate an AirPlay/CarPlay HID Consumer (`0x0C`) or Telephony (`0x0B`) button edge
    /// into a GAL `InputReport` containing a `KeyEvent` over `CH_INPUT`.
    pub fn on_car_media_key(
        &mut self,
        usage_page: u16,
        usage: u16,
        down: bool,
        timestamp_ns: u64,
    ) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        if !self.tls_ready || !self.opened.contains(&CH_INPUT) {
            tracing::debug!(
                tls_ready = self.tls_ready,
                ch_input_open = self.opened.contains(&CH_INPUT),
                usage_page,
                usage,
                down,
                "aa: dropping media key before CH_INPUT ready"
            );
            return Ok(out);
        }
        let Some(mapped) = self.touch_mapper.on_media_key(usage_page, usage, down) else {
            tracing::debug!(usage_page, usage, down, "aa: unmapped HID media key");
            return Ok(out);
        };
        let keycode = u32::try_from(mapped.key.android_keycode()).unwrap_or(0);
        tracing::info!(
            key = ?mapped.key,
            keycode,
            down = mapped.down,
            ts_ns = timestamp_ns,
            "aa: CH_INPUT key event"
        );
        let report = InputReport {
            timestamp: timestamp_ns,
            disp_channel_id: None,
            touch_event: None,
            key_event: Some(KeyEvent {
                keys: vec![Key {
                    keycode,
                    down: mapped.down,
                    metastate: 0,
                    longpress: Some(false),
                }],
            }),
        };
        self.emit_proto(&mut out, CH_INPUT, false, INPUT_REPORT, &report)?;
        Ok(out)
    }

    pub fn on_car_night_mode(&mut self, night: bool) -> Result<Vec<AaEvent>> {
        self.night_mode = night;
        let sent = self.tls_ready && self.opened.contains(&CH_SENSOR);
        tracing::info!(night, sent, "aa: car night mode updated");
        let mut out = Vec::new();
        if sent {
            let batch = SensorBatch {
                night_mode_data: vec![NightModeData {
                    night_mode: Some(night),
                }],
                driving_status_data: vec![],
            };
            self.emit_proto(&mut out, CH_SENSOR, false, SENSOR_BATCH, &batch)?;
        }
        Ok(out)
    }

    /// Forward 16 kHz mono signed 16-bit little-endian (`s16le`) microphone PCM captured from the
    /// CarPlay head unit onto Android Auto's `CH_MIC` channel (`MEDIA_DATA` with 8B µs timestamp).
    pub fn on_car_mic_pcm(
        &mut self,
        timestamp_us: u64,
        pcm_16k_s16le: &[u8],
    ) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        if !self.tls_ready
            || !self.mic_open
            || !self.opened.contains(&CH_MIC)
            || pcm_16k_s16le.is_empty()
        {
            return Ok(out);
        }
        let mut payload = Vec::with_capacity(8 + pcm_16k_s16le.len());
        payload.extend_from_slice(&timestamp_us.to_be_bytes());
        payload.extend_from_slice(pcm_16k_s16le);
        self.emit_msg(&mut out, CH_MIC, false, true, MEDIA_DATA, &payload)?;
        Ok(out)
    }

    /// Toggle video focus NATIVE -> PROJECTED to prompt the phone's H.264 encoder to emit SPS/PPS + IDR.
    pub fn request_keyframe(&mut self) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        if self.tls_ready && self.opened.contains(&CH_VIDEO) {
            let native = VideoFocusNotification {
                focus: Some(VIDEO_FOCUS_NATIVE),
                unsolicited: Some(true),
            };
            let proj = VideoFocusNotification {
                focus: Some(VIDEO_FOCUS_PROJECTED),
                unsolicited: Some(true),
            };
            self.emit_proto(
                &mut out,
                CH_VIDEO,
                false,
                MEDIA_VIDEO_FOCUS_NOTIFICATION,
                &native,
            )?;
            self.emit_proto(
                &mut out,
                CH_VIDEO,
                false,
                MEDIA_VIDEO_FOCUS_NOTIFICATION,
                &proj,
            )?;
        }
        Ok(out)
    }

    /// Notify the phone whether head-unit video focus is projected (AA) or native (HUD/YouTube).
    pub fn set_video_focus(&mut self, projected: bool) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        if self.tls_ready && self.opened.contains(&CH_VIDEO) {
            let focus = if projected {
                VIDEO_FOCUS_PROJECTED
            } else {
                VIDEO_FOCUS_NATIVE
            };
            self.emit_proto(
                &mut out,
                CH_VIDEO,
                false,
                MEDIA_VIDEO_FOCUS_NOTIFICATION,
                &VideoFocusNotification {
                    focus: Some(focus),
                    unsolicited: Some(true),
                },
            )?;
            out.push(AaEvent::VideoFocusChanged { projected });
        }
        Ok(out)
    }

    /// Send an unsolicited `AUDIO_FOCUS_STATE_LOSS` notification on `CH_CONTROL` so AA pauses
    /// phone media playback cleanly during local YouTube audio output.
    pub fn release_media_audio_focus(&mut self) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        if self.tls_ready {
            self.emit_proto(
                &mut out,
                CH_CONTROL,
                false,
                MSG_AUDIO_FOCUS_NOTIFICATION,
                &AudioFocusNotification {
                    focus_state: AUDIO_FOCUS_STATE_LOSS,
                    unsolicited: Some(true),
                },
            )?;
        }
        Ok(out)
    }

    /// Close the GAL session cleanly WITHOUT sending `MSG_BYEBYE_REQUEST` (both reason=1 and
    /// reason=2 signal the phone not to auto-reconnect). Closing TCP directly makes the phone treat
    /// it as a transient link drop ready for an immediate `WifiStartRequest` / HFP re-trigger with
    /// updated `AaConfig` discovery values.
    pub fn request_reload(&mut self) -> Result<Vec<AaEvent>> {
        let mut out = Vec::new();
        self.finish(&mut out, RESTART_SESSION_REASON.into());
        Ok(out)
    }

    fn dispatch(&mut self, msg: WireMessage, out: &mut Vec<AaEvent>) -> Result<()> {
        let Some(id) = msg.message_id() else {
            return Ok(());
        };
        let body = msg.body();
        if msg.channel != CH_CONTROL && id == MSG_CHANNEL_OPEN_REQUEST {
            let _ = ChannelOpenRequest::decode(body);
            let ok = OPEN_SERVICE_CHANNELS.contains(&msg.channel);
            let status = if ok {
                STATUS_SUCCESS
            } else {
                STATUS_INVALID_CHANNEL
            };
            self.emit_proto(
                out,
                msg.channel,
                true,
                MSG_CHANNEL_OPEN_RESPONSE,
                &ChannelOpenResponse { status },
            )?;
            if ok && !self.opened.contains(&msg.channel) {
                self.opened.push(msg.channel);
                if msg.channel == CH_INPUT {
                    self.input_drop_warned = false;
                    tracing::info!("aa: phone opened CH_INPUT (touchscreen enabled)");
                }
            }
            return Ok(());
        }

        match msg.channel {
            CH_CONTROL => self.on_control(id, body, out),
            CH_VIDEO => self.on_video(id, body, out),
            CH_MEDIA_AUDIO | CH_GUIDANCE_AUDIO | CH_SYSTEM_AUDIO => {
                self.on_audio(msg.channel, id, body, out)
            }
            CH_MIC => self.on_mic(id, body, out),
            CH_SENSOR => self.on_sensor(id, body, out),
            CH_INPUT => self.on_input(id, body, out),
            _ => Ok(()),
        }
    }

    fn on_control(&mut self, id: u16, body: &[u8], out: &mut Vec<AaEvent>) -> Result<()> {
        match id {
            MSG_VERSION_RESPONSE => {
                if body.len() < 6 {
                    return Err(anyhow!("AA VersionResponse too short ({}B)", body.len()));
                }
                let major = u16::from_be_bytes([body[0], body[1]]);
                let minor = u16::from_be_bytes([body[2], body[3]]);
                let status = i16::from_be_bytes([body[4], body[5]]);
                tracing::info!(major, minor, status, "aa: phone protocol version");
                if status == -1 {
                    self.finish(
                        out,
                        format!("incompatible Android Auto version {major}.{minor}"),
                    );
                    return Ok(());
                }
                self.transition(out, AaPhase::TlsHandshake);
                let hello = self.tls.client_hello()?;
                self.emit_msg(out, CH_CONTROL, false, false, MSG_ENCAPSULATED_SSL, &hello)?;
            }
            MSG_ENCAPSULATED_SSL => {
                if self.tls_ready {
                    return Ok(());
                }
                let reply = self.tls.feed_handshake(body)?;
                if !reply.is_empty() {
                    self.emit_msg(out, CH_CONTROL, false, false, MSG_ENCAPSULATED_SSL, &reply)?;
                }
                if !self.tls.is_handshaking() {
                    self.tls_ready = true;
                    // AuthComplete MUST be sent unencrypted immediately after TLS finishes.
                    let auth = AuthResponse {
                        status: STATUS_SUCCESS,
                    }
                    .encode_to_vec();
                    self.emit_msg(out, CH_CONTROL, false, false, MSG_AUTH_COMPLETE, &auth)?;
                    self.transition(out, AaPhase::ServiceDiscovery);
                }
            }
            MSG_SERVICE_DISCOVERY_REQUEST => {
                let req = ServiceDiscoveryRequest::decode(body).unwrap_or_default();
                let name = req.device_name.unwrap_or_else(|| "Android Phone".into());
                let model_label = req.label_text.unwrap_or_default();
                tracing::info!(%name, %model_label, "aa: service discovery");
                out.push(AaEvent::PhoneIdentified { name, model_label });
                let resp = build_discovery_response(&self.cfg);
                self.emit_proto(
                    out,
                    CH_CONTROL,
                    false,
                    MSG_SERVICE_DISCOVERY_RESPONSE,
                    &resp,
                )?;
                self.transition(out, AaPhase::Streaming);
            }
            MSG_PING_REQUEST => {
                let req = PingRequest::decode(body).unwrap_or_default();
                let resp = PingResponse {
                    timestamp: req.timestamp,
                    data: req.data,
                }
                .encode_to_vec();
                // GAL PingResponse MUST be sent in the clear (unencrypted).
                self.emit_msg(out, CH_CONTROL, false, false, MSG_PING_RESPONSE, &resp)?;
            }
            MSG_AUDIO_FOCUS_REQUEST => {
                let req = AudioFocusRequest::decode(body).unwrap_or_default();
                let focus_state = if req.audio_focus_type == AUDIO_FOCUS_REQ_RELEASE {
                    AUDIO_FOCUS_STATE_LOSS
                } else {
                    AUDIO_FOCUS_STATE_GAIN
                };
                self.emit_proto(
                    out,
                    CH_CONTROL,
                    false,
                    MSG_AUDIO_FOCUS_NOTIFICATION,
                    &AudioFocusNotification {
                        focus_state,
                        unsolicited: None,
                    },
                )?;
            }
            MSG_NAV_FOCUS_REQUEST => {
                self.emit_proto(
                    out,
                    CH_CONTROL,
                    false,
                    MSG_NAV_FOCUS_NOTIFICATION,
                    &NavFocusNotification {
                        focus_type: NAV_FOCUS_PROJECTED,
                    },
                )?;
            }
            MSG_BYEBYE_REQUEST => {
                let reason = ByeByeRequest::decode(body).map(|r| r.reason).unwrap_or(0);
                self.emit_proto(
                    out,
                    CH_CONTROL,
                    false,
                    MSG_BYEBYE_RESPONSE,
                    &ByeByeResponse {},
                )?;
                self.finish(out, format!("phone ended AA session (reason {reason})"));
            }
            MSG_BYEBYE_RESPONSE => {
                self.finish(out, "AA session closed".into());
            }
            _ => {}
        }
        Ok(())
    }

    fn on_video(&mut self, id: u16, body: &[u8], out: &mut Vec<AaEvent>) -> Result<()> {
        match id {
            MEDIA_SETUP => {
                let _ = Setup::decode(body);
                self.emit_media_ready(CH_VIDEO, out)?;
                self.emit_proto(
                    out,
                    CH_VIDEO,
                    false,
                    MEDIA_VIDEO_FOCUS_NOTIFICATION,
                    &VideoFocusNotification {
                        focus: Some(VIDEO_FOCUS_PROJECTED),
                        unsolicited: Some(false),
                    },
                )?;
            }
            MEDIA_START => {
                let s = Start::decode(body).unwrap_or_default();
                self.media_sessions.insert(CH_VIDEO, s.session_id);
                out.push(AaEvent::VideoStarted);
            }
            MEDIA_STOP => {
                out.push(AaEvent::VideoStopped);
            }
            MEDIA_CODEC_CONFIG => {
                out.push(AaEvent::VideoCodecConfig(body.to_vec()));
                self.emit_media_ack(CH_VIDEO, out)?;
            }
            MEDIA_DATA => {
                if body.len() >= 8 {
                    let ts = u64::from_be_bytes(body[..8].try_into().unwrap());
                    out.push(AaEvent::VideoFrame {
                        timestamp_us: ts,
                        annexb: body[8..].to_vec(),
                    });
                }
                self.emit_media_ack(CH_VIDEO, out)?;
            }
            MEDIA_VIDEO_FOCUS_REQUEST => {
                let req = VideoFocusRequestNotification::decode(body).unwrap_or_default();
                let projected = req.mode != Some(VIDEO_FOCUS_NATIVE);
                let focus = if projected {
                    VIDEO_FOCUS_PROJECTED
                } else {
                    VIDEO_FOCUS_NATIVE
                };
                self.emit_proto(
                    out,
                    CH_VIDEO,
                    false,
                    MEDIA_VIDEO_FOCUS_NOTIFICATION,
                    &VideoFocusNotification {
                        focus: Some(focus),
                        unsolicited: Some(false),
                    },
                )?;
                out.push(AaEvent::VideoFocusChanged { projected });
            }
            _ => {}
        }
        Ok(())
    }

    fn on_audio(&mut self, ch: u8, id: u16, body: &[u8], out: &mut Vec<AaEvent>) -> Result<()> {
        match id {
            MEDIA_SETUP => self.emit_media_ready(ch, out)?,
            MEDIA_START => {
                let s = Start::decode(body).unwrap_or_default();
                self.media_sessions.insert(ch, s.session_id);
            }
            MEDIA_DATA => {
                if body.len() > 8 {
                    out.push(AaEvent::AudioPcm {
                        channel: ch,
                        pcm_s16le: body[8..].to_vec(),
                    });
                }
                self.emit_media_ack(ch, out)?;
            }
            MEDIA_CODEC_CONFIG => {
                if body.len() >= 64 {
                    out.push(AaEvent::AudioPcm {
                        channel: ch,
                        pcm_s16le: body.to_vec(),
                    });
                }
                self.emit_media_ack(ch, out)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn on_mic(&mut self, id: u16, body: &[u8], out: &mut Vec<AaEvent>) -> Result<()> {
        match id {
            MEDIA_SETUP => self.emit_media_ready(CH_MIC, out)?,
            MEDIA_MICROPHONE_REQUEST => {
                let req = MicrophoneRequest::decode(body).unwrap_or(MicrophoneRequest {
                    open: false,
                    anc_enabled: None,
                    ec_enabled: None,
                    max_unacked: None,
                });
                self.mic_open = req.open;
                tracing::info!(open = req.open, "aa: phone microphone request");
                out.push(AaEvent::MicRequested(req.open));
                self.emit_proto(
                    out,
                    CH_MIC,
                    false,
                    MEDIA_MICROPHONE_RESPONSE,
                    &MicrophoneResponse {
                        status: STATUS_SUCCESS,
                        session_id: Some(0),
                    },
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn on_sensor(&mut self, id: u16, body: &[u8], out: &mut Vec<AaEvent>) -> Result<()> {
        if id == SENSOR_REQUEST {
            let req = SensorRequest::decode(body).unwrap_or_default();
            let supported = matches!(req.r#type, SENSOR_DRIVING_STATUS | SENSOR_NIGHT_MODE);
            let status = if supported {
                STATUS_SUCCESS
            } else {
                STATUS_INVALID_SENSOR
            };
            self.emit_proto(
                out,
                CH_SENSOR,
                false,
                SENSOR_RESPONSE,
                &SensorStartResponse { status },
            )?;
            if req.r#type == SENSOR_DRIVING_STATUS {
                self.emit_proto(
                    out,
                    CH_SENSOR,
                    false,
                    SENSOR_BATCH,
                    &SensorBatch {
                        night_mode_data: vec![],
                        driving_status_data: vec![DrivingStatusData {
                            status: DRIVING_UNRESTRICTED,
                        }],
                    },
                )?;
            } else if req.r#type == SENSOR_NIGHT_MODE {
                self.emit_proto(
                    out,
                    CH_SENSOR,
                    false,
                    SENSOR_BATCH,
                    &SensorBatch {
                        night_mode_data: vec![NightModeData {
                            night_mode: Some(self.night_mode),
                        }],
                        driving_status_data: vec![],
                    },
                )?;
            }
        }
        Ok(())
    }

    fn on_input(&mut self, id: u16, body: &[u8], out: &mut Vec<AaEvent>) -> Result<()> {
        if id == INPUT_KEY_BINDING_REQUEST {
            let req = KeyBindingRequest::decode(body).ok();
            let keycodes = req.as_ref().map(|r| r.keycodes.as_slice()).unwrap_or(&[]);
            tracing::info!(?keycodes, "aa: phone KeyBindingRequest");
            self.emit_proto(
                out,
                CH_INPUT,
                false,
                INPUT_KEY_BINDING_RESPONSE,
                &KeyBindingResponse {
                    status: STATUS_SUCCESS,
                },
            )?;
        }
        Ok(())
    }

    fn emit_media_ready(&mut self, ch: u8, out: &mut Vec<AaEvent>) -> Result<()> {
        self.emit_proto(
            out,
            ch,
            false,
            MEDIA_CONFIG,
            &MediaConfig {
                status: CONFIG_STATUS_READY,
                max_unacked: Some(8),
                configuration_indices: vec![0],
            },
        )
    }

    fn emit_media_ack(&mut self, ch: u8, out: &mut Vec<AaEvent>) -> Result<()> {
        let session_id = self.media_sessions.get(&ch).copied().unwrap_or(0);
        self.emit_proto(
            out,
            ch,
            false,
            MEDIA_ACK,
            &Ack {
                session_id,
                ack: Some(1),
            },
        )
    }

    fn emit_proto<M: prost::Message>(
        &mut self,
        out: &mut Vec<AaEvent>,
        ch: u8,
        control: bool,
        id: u16,
        msg: &M,
    ) -> Result<()> {
        let body = msg.encode_to_vec();
        self.emit_msg(out, ch, control, true, id, &body)
    }

    fn emit_msg(
        &mut self,
        out: &mut Vec<AaEvent>,
        ch: u8,
        control: bool,
        encrypted: bool,
        id: u16,
        body: &[u8],
    ) -> Result<()> {
        let mut payload = Vec::with_capacity(2 + body.len());
        payload.extend_from_slice(&id.to_be_bytes());
        payload.extend_from_slice(body);
        let wire = if encrypted {
            if !self.tls_ready {
                return Err(anyhow!("cannot encrypt GAL message before TLS ready"));
            }
            encode_message(
                ch,
                control,
                true,
                &payload,
                Some(&mut CipherBorrow(self.tls.as_mut())),
            )?
        } else {
            encode_message(ch, control, false, &payload, None)?
        };
        out.push(AaEvent::Write(wire));
        Ok(())
    }

    fn transition(&mut self, out: &mut Vec<AaEvent>, next: AaPhase) {
        if self.phase != next {
            self.phase = next;
            out.push(AaEvent::Phase(next));
        }
    }

    fn finish(&mut self, out: &mut Vec<AaEvent>, reason: String) {
        self.transition(out, AaPhase::Closed);
        out.push(AaEvent::Closed(reason));
    }
}

fn build_discovery_response(cfg: &AaConfig) -> ServiceDiscoveryResponse {
    let (res_enum, _w, _h) = cfg.normalized_resolution();
    let fps_enum = if cfg.fps >= 60 {
        VIDEO_FPS_60
    } else {
        VIDEO_FPS_30
    };
    let channels = vec![
        Service {
            id: i32::from(CH_SENSOR),
            sensor_source_service: Some(SensorSourceService {
                sensors: vec![
                    Sensor {
                        sensor_type: SENSOR_DRIVING_STATUS,
                    },
                    Sensor {
                        sensor_type: SENSOR_NIGHT_MODE,
                    },
                ],
            }),
            ..Default::default()
        },
        Service {
            id: i32::from(CH_VIDEO),
            media_sink_service: Some(MediaSinkService {
                available_type: Some(CODEC_VIDEO_H264_BP),
                available_while_in_call: Some(true),
                video_configs: vec![VideoConfiguration {
                    codec_resolution: Some(res_enum),
                    frame_rate: Some(fps_enum),
                    width_margin: Some(cfg.margin_w),
                    height_margin: Some(cfg.margin_h),
                    density: Some(cfg.density),
                    decoder_additional_depth: Some(0),
                    video_codec_type: Some(CODEC_VIDEO_H264_BP),
                }],
                ..Default::default()
            }),
            ..Default::default()
        },
        audio_sink_service(CH_MEDIA_AUDIO, AUDIO_STREAM_MEDIA, 48_000, 2),
        audio_sink_service(CH_GUIDANCE_AUDIO, AUDIO_STREAM_GUIDANCE, 16_000, 1),
        audio_sink_service(CH_SYSTEM_AUDIO, AUDIO_STREAM_SYSTEM, 16_000, 1),
        // Android 14–16 phones require a microphone source service to open media channels.
        Service {
            id: i32::from(CH_MIC),
            media_source_service: Some(MediaSourceService {
                available_type: Some(CODEC_AUDIO_PCM),
                audio_config: Some(AudioConfiguration {
                    sampling_rate: 16_000,
                    number_of_bits: 16,
                    number_of_channels: 1,
                }),
                available_while_in_call: Some(true),
            }),
            ..Default::default()
        },
        Service {
            id: i32::from(CH_INPUT),
            input_source_service: Some(InputSourceService {
                keycodes_supported: KeyCode::SUPPORTED_ANDROID_KEYCODES.to_vec(),
                touchscreen: vec![{
                    let (active_w, active_h, _, _) = cfg.active_viewport();
                    TouchScreen {
                        width: active_w as i32,
                        height: active_h as i32,
                        r#type: Some(TOUCHSCREEN_CAPACITIVE),
                    }
                }],
            }),
            ..Default::default()
        },
    ];

    ServiceDiscoveryResponse {
        channels,
        make: Some("MG".into()),
        model: Some("MG3".into()),
        year: Some("2019".into()),
        vehicle_id: Some("OPICP2AA-MG3".into()),
        driver_position: Some(1), // RHD (Thailand MG3); UI dock on driver side
        head_unit_make: Some("OPi-CP2AA".into()),
        head_unit_model: Some("Orange Pi Zero 2 Bridge".into()),
        head_unit_software_build: Some(env!("CARGO_PKG_VERSION").into()),
        head_unit_software_version: Some(env!("CARGO_PKG_VERSION").into()),
        can_play_native_media_during_vr: Some(false),
        display_name: Some("OPi-CP2AA".into()),
        probe_for_support: Some(false),
        connection_configuration: Some(ConnectionConfiguration {
            ping_configuration: Some(PingConfiguration {
                timeout_ms: Some(12_000),
                interval_ms: Some(4_000),
                high_latency_threshold_ms: Some(1_000),
                tracked_ping_count: Some(5),
            }),
        }),
        headunit_info: Some(HeadUnitInfo {
            make: Some("MG".into()),
            model: Some("MG3".into()),
            year: Some("2019".into()),
            vehicle_id: Some("OPICP2AA-MG3".into()),
            head_unit_make: Some("OPi-CP2AA".into()),
            head_unit_model: Some("Orange Pi Zero 2 Bridge".into()),
            head_unit_software_build: Some(env!("CARGO_PKG_VERSION").into()),
            head_unit_software_version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
    }
}

fn audio_sink_service(id: u8, stream_type: i32, rate: u32, channels: u32) -> Service {
    Service {
        id: i32::from(id),
        media_sink_service: Some(MediaSinkService {
            available_type: Some(CODEC_AUDIO_PCM),
            audio_type: Some(stream_type),
            audio_configs: vec![AudioConfiguration {
                sampling_rate: rate,
                number_of_bits: 16,
                number_of_channels: channels,
            }],
            available_while_in_call: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Zero-copy Annex-B -> AVCC converter for Android Auto's H.264 stream (GUARDRAIL 3: no pixel
/// decoding or re-encoding). Caches `SPS` + `PPS` from `MEDIA_CODEC_CONFIG` and prepends them onto
/// every IDR access unit so `carplay-target` always has codec headers ready.
#[derive(Default)]
pub struct AaVideoConverter {
    sps: Option<Bytes>,
    pps: Option<Bytes>,
}

impl AaVideoConverter {
    pub fn on_codec_config(&mut self, annexb: &[u8]) {
        let buf = Bytes::copy_from_slice(annexb);
        for nal in split_annexb(&buf) {
            match NalType::of(&nal) {
                NalType::Sps => self.sps = Some(nal),
                NalType::Pps => self.pps = Some(nal),
                _ => {}
            }
        }
    }

    pub fn on_video_frame(&mut self, timestamp_us: u64, annexb: Vec<u8>) -> Option<Frame> {
        let raw = Bytes::from(annexb);
        let nals = split_annexb(&raw);
        if nals.is_empty() {
            return None;
        }
        let mut has_sps = false;
        let mut has_pps = false;
        let mut is_idr = false;
        for nal in &nals {
            match NalType::of(nal) {
                NalType::Sps => {
                    self.sps = Some(nal.clone());
                    has_sps = true;
                }
                NalType::Pps => {
                    self.pps = Some(nal.clone());
                    has_pps = true;
                }
                NalType::Idr => is_idr = true,
                _ => {}
            }
        }
        let (Some(sps), Some(pps)) = (self.sps.as_ref(), self.pps.as_ref()) else {
            return None;
        };
        let mut out_nals = Vec::with_capacity(nals.len() + 2);
        if is_idr {
            if !has_sps {
                out_nals.push(sps.clone());
            }
            if !has_pps {
                out_nals.push(pps.clone());
            }
        }
        for nal in nals {
            if NalType::of(&nal) != NalType::Aud {
                out_nals.push(nal);
            }
        }
        let au = AccessUnit { nals: out_nals };
        let pts_90khz = timestamp_us.saturating_mul(9) / 100;
        Some(Frame {
            data: au.to_avcc(),
            is_idr,
            pts_90khz,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct XorTls {
        done: bool,
    }
    impl RecordCipher for XorTls {
        fn encrypt_record(&mut self, p: &[u8]) -> Result<Vec<u8>> {
            Ok(p.iter().map(|b| b ^ 0xA5).collect())
        }
        fn decrypt_record(&mut self, c: &[u8]) -> Result<Vec<u8>> {
            Ok(c.iter().map(|b| b ^ 0xA5).collect())
        }
    }
    impl TlsEngine for XorTls {
        fn client_hello(&mut self) -> Result<Vec<u8>> {
            Ok(b"CHLO".to_vec())
        }
        fn feed_handshake(&mut self, incoming: &[u8]) -> Result<Vec<u8>> {
            assert_eq!(incoming, b"SHLO");
            self.done = true;
            Ok(b"FIN".to_vec())
        }
        fn is_handshaking(&self) -> bool {
            !self.done
        }
    }

    fn phone_pkt(ch: u8, control: bool, encrypted: bool, id: u16, body: &[u8]) -> Vec<u8> {
        let mut p = id.to_be_bytes().to_vec();
        p.extend_from_slice(body);
        let mut c = XorTls { done: true };
        encode_message(ch, control, encrypted, &p, encrypted.then_some(&mut c)).unwrap()
    }

    #[test]
    fn full_aa_handshake_video_passthrough_and_touch_report() {
        let mut s = AaSession::new(AaConfig::default(), Box::new(XorTls { done: false }));
        let init = s.start().unwrap();
        assert!(init.contains(&AaEvent::Phase(AaPhase::Version)));

        // Phone VersionResponse 1.7 OK
        let evs = s
            .on_bytes(&phone_pkt(
                0,
                false,
                false,
                MSG_VERSION_RESPONSE,
                &[0, 1, 0, 7, 0, 0],
            ))
            .unwrap();
        assert!(evs.contains(&AaEvent::Phase(AaPhase::TlsHandshake)));

        // Phone TLS ServerHello -> HU emits FIN + unencrypted AuthComplete
        let evs = s
            .on_bytes(&phone_pkt(0, false, false, MSG_ENCAPSULATED_SSL, b"SHLO"))
            .unwrap();
        assert!(evs.contains(&AaEvent::Phase(AaPhase::ServiceDiscovery)));

        // ServiceDiscoveryRequest -> Streaming
        let sdr = ServiceDiscoveryRequest {
            device_name: Some("Pixel 8".into()),
            label_text: Some("Google".into()),
            ..Default::default()
        }
        .encode_to_vec();
        let evs = s
            .on_bytes(&phone_pkt(
                0,
                false,
                true,
                MSG_SERVICE_DISCOVERY_REQUEST,
                &sdr,
            ))
            .unwrap();
        assert!(evs.contains(&AaEvent::PhoneIdentified {
            name: "Pixel 8".into(),
            model_label: "Google".into(),
        }));
        assert_eq!(s.phase(), AaPhase::Streaming);

        // Open CH_VIDEO and CH_INPUT
        for ch in [CH_VIDEO, CH_INPUT] {
            let open = ChannelOpenRequest {
                priority: 0,
                service_id: i32::from(ch),
            }
            .encode_to_vec();
            s.on_bytes(&phone_pkt(ch, true, true, MSG_CHANNEL_OPEN_REQUEST, &open))
                .unwrap();
        }

        // Video Setup + Start + CodecConfig + IDR Frame
        let setup = Setup {
            r#type: CODEC_VIDEO_H264_BP,
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(CH_VIDEO, false, true, MEDIA_SETUP, &setup))
            .unwrap();
        let start = Start {
            session_id: 7,
            configuration_index: 0,
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(CH_VIDEO, false, true, MEDIA_START, &start))
            .unwrap();

        let mut conv = AaVideoConverter::default();
        let cfg_bytes = [
            0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80,
        ];
        let evs = s
            .on_bytes(&phone_pkt(
                CH_VIDEO,
                false,
                true,
                MEDIA_CODEC_CONFIG,
                &cfg_bytes,
            ))
            .unwrap();
        for e in &evs {
            if let AaEvent::VideoCodecConfig(b) = e {
                conv.on_codec_config(b);
            }
        }

        let mut media = 100_000u64.to_be_bytes().to_vec(); // 100 ms -> 9000 ticks @ 90kHz
        media.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        let evs = s
            .on_bytes(&phone_pkt(CH_VIDEO, false, true, MEDIA_DATA, &media))
            .unwrap();
        let mut ring_frame = None;
        for e in evs {
            if let AaEvent::VideoFrame {
                timestamp_us,
                annexb,
            } = e
            {
                ring_frame = conv.on_video_frame(timestamp_us, annexb);
            }
        }
        let rf = ring_frame.expect("IDR frame converted");
        assert!(rf.is_idr);
        assert_eq!(rf.pts_90khz, 9000);
        // First NAL in AVCC must be our prepended 4-byte SPS!
        assert_eq!(&rf.data[..5], &[0, 0, 0, 4, 0x67]);

        // Touch on MG3 1024x600 center -> 800x480 center
        let touch_out = s.on_car_touch(true, 512, 300, 1024, 600, 123_456).unwrap();
        assert_eq!(touch_out.len(), 1);

        // Open CH_MIC and verify MicrophoneRequest(open=true) + car mic PCM uplink
        let open_mic = ChannelOpenRequest {
            priority: 0,
            service_id: i32::from(CH_MIC),
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(
            CH_MIC,
            true,
            true,
            MSG_CHANNEL_OPEN_REQUEST,
            &open_mic,
        ))
        .unwrap();
        let mic_req = MicrophoneRequest {
            open: true,
            anc_enabled: Some(true),
            ec_enabled: Some(true),
            max_unacked: Some(2),
        }
        .encode_to_vec();
        let mic_evs = s
            .on_bytes(&phone_pkt(
                CH_MIC,
                false,
                true,
                MEDIA_MICROPHONE_REQUEST,
                &mic_req,
            ))
            .unwrap();
        assert!(mic_evs.contains(&AaEvent::MicRequested(true)));
        let mic_out = s
            .on_car_mic_pcm(200_000, &[0x12, 0x34, 0x56, 0x78])
            .unwrap();
        assert_eq!(mic_out.len(), 1);
    }

    fn decode_input_report(evs: &[AaEvent]) -> InputReport {
        let mut def = EncryptedDeframer::new();
        for e in evs {
            if let AaEvent::Write(w) = e {
                def.push(w);
            }
        }
        let mut c = XorTls { done: true };
        let mut cipher = CipherBorrow(&mut c);
        let msg = def.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(msg.channel, CH_INPUT);
        assert_eq!(msg.message_id(), Some(INPUT_REPORT));
        InputReport::decode(msg.body()).unwrap()
    }

    #[test]
    fn touch_preserves_ns_timestamp_lift_coords_margins_and_clear() {
        let cfg = AaConfig {
            width: 800,
            height: 480,
            fps: 30,
            density: 140,
            margin_w: 24,
            margin_h: 48,
        };
        let mut s = AaSession::new(cfg, Box::new(XorTls { done: false }));
        s.start().unwrap();
        s.on_bytes(&phone_pkt(
            0,
            false,
            false,
            MSG_VERSION_RESPONSE,
            &[0, 1, 0, 7, 0, 0],
        ))
        .unwrap();
        s.on_bytes(&phone_pkt(0, false, false, MSG_ENCAPSULATED_SSL, b"SHLO"))
            .unwrap();

        // Drops silently while CH_INPUT not open yet
        assert!(s
            .on_car_touch(true, 1000, 1000, 32767, 32767, 1_000_000_000)
            .unwrap()
            .is_empty());

        let open = ChannelOpenRequest {
            priority: 0,
            service_id: i32::from(CH_INPUT),
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(
            CH_INPUT,
            true,
            true,
            MSG_CHANNEL_OPEN_REQUEST,
            &open,
        ))
        .unwrap();

        // Orphan Up is ignored
        assert!(s
            .on_car_touch(false, 1000, 1000, 32767, 32767, 1_000_000_001)
            .unwrap()
            .is_empty());

        // Down -> max corner respects active viewport (776x432 with margin_w=24, margin_h=48)
        let evs = s
            .on_car_touch(true, 32767, 32767, 32767, 32767, 1_500_000_000)
            .unwrap();
        let rep = decode_input_report(&evs);
        assert_eq!(rep.timestamp, 1_500_000_000);
        let te = rep.touch_event.unwrap();
        assert_eq!(te.action, Some(POINTER_ACTION_DOWN));
        assert_eq!(
            te.pointer_data,
            vec![Pointer {
                x: 775,
                y: 431,
                pointer_id: 0
            }]
        );

        // Move -> monotonic ns timestamp + rounded single scale
        let evs = s
            .on_car_touch(true, 16384, 16384, 32767, 32767, 1_510_000_000)
            .unwrap();
        let rep = decode_input_report(&evs);
        assert_eq!(rep.timestamp, 1_510_000_000);
        assert_eq!(rep.touch_event.unwrap().action, Some(POINTER_ACTION_MOVED));

        // Up preserves updated lift coords instead of stale move coords
        let evs = s
            .on_car_touch(false, 0, 0, 32767, 32767, 1_520_000_000)
            .unwrap();
        let rep = decode_input_report(&evs);
        let te = rep.touch_event.unwrap();
        assert_eq!(te.action, Some(POINTER_ACTION_UP));
        assert_eq!(
            te.pointer_data,
            vec![Pointer {
                x: 0,
                y: 0,
                pointer_id: 0
            }]
        );

        // ClearTouch releases held pointer cleanly
        s.on_car_touch(true, 512, 300, 1024, 600, 2_000_000_000)
            .unwrap();
        let clr = s.on_car_clear_touch(2_005_000_000).unwrap();
        let rep = decode_input_report(&clr);
        assert_eq!(rep.timestamp, 2_005_000_000);
        assert_eq!(rep.touch_event.unwrap().action, Some(POINTER_ACTION_UP));
        assert!(s.on_car_clear_touch(2_010_000_000).unwrap().is_empty());

        // Media key down/up translates to GAL InputReport.key_event
        let key_evs = s
            .on_car_media_key(0x000C, 0x00B5, true, 2_100_000_000)
            .unwrap();
        let rep = decode_input_report(&key_evs);
        assert_eq!(rep.timestamp, 2_100_000_000);
        assert!(rep.touch_event.is_none());
        let ke = rep.key_event.unwrap();
        assert_eq!(ke.keys.len(), 1);
        assert_eq!(ke.keys[0].keycode, 87);
        assert!(ke.keys[0].down);
        assert_eq!(ke.keys[0].longpress, Some(false));
    }

    #[test]
    fn media_config_and_service_discovery_advertise_pipeline_4_and_keycodes() {
        let mut s = AaSession::new(
            AaConfig {
                width: 800,
                height: 480,
                fps: 30,
                density: 140,
                margin_w: 0,
                margin_h: 0,
            },
            Box::new(XorTls { done: false }),
        );
        s.start().unwrap();
        s.on_bytes(&phone_pkt(
            0,
            false,
            false,
            MSG_VERSION_RESPONSE,
            &[0, 1, 0, 7, 0, 0],
        ))
        .unwrap();
        s.on_bytes(&phone_pkt(0, false, false, MSG_ENCAPSULATED_SSL, b"SHLO"))
            .unwrap();

        let sdr_evs = s
            .on_bytes(&phone_pkt(
                CH_CONTROL,
                false,
                true,
                MSG_SERVICE_DISCOVERY_REQUEST,
                &[],
            ))
            .unwrap();
        let mut def = EncryptedDeframer::new();
        for e in &sdr_evs {
            if let AaEvent::Write(w) = e {
                def.push(w);
            }
        }
        let mut c = XorTls { done: true };
        let mut cipher = CipherBorrow(&mut c);
        let msg = def.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(msg.message_id(), Some(MSG_SERVICE_DISCOVERY_RESPONSE));
        let sdr = ServiceDiscoveryResponse::decode(msg.body()).unwrap();
        let input_svc = sdr
            .channels
            .iter()
            .find(|c| c.id == i32::from(CH_INPUT))
            .unwrap()
            .input_source_service
            .as_ref()
            .unwrap();
        assert_eq!(
            input_svc.keycodes_supported,
            KeyCode::SUPPORTED_ANDROID_KEYCODES
        );

        let open_video = ChannelOpenRequest {
            priority: 0,
            service_id: i32::from(CH_VIDEO),
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(
            CH_VIDEO,
            true,
            true,
            MSG_CHANNEL_OPEN_REQUEST,
            &open_video,
        ))
        .unwrap();
        let setup_evs = s
            .on_bytes(&phone_pkt(
                CH_VIDEO,
                false,
                true,
                MEDIA_SETUP,
                &Setup { r#type: 0 }.encode_to_vec(),
            ))
            .unwrap();
        let mut def = EncryptedDeframer::new();
        for e in &setup_evs {
            if let AaEvent::Write(w) = e {
                def.push(w);
            }
        }
        let cfg_msg = def.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(cfg_msg.message_id(), Some(MEDIA_CONFIG));
        let mc = MediaConfig::decode(cfg_msg.body()).unwrap();
        assert_eq!(mc.max_unacked, Some(8));
    }

    #[test]
    fn video_focus_request_native_and_session_helpers_emit_expected_frames() {
        let mut s = AaSession::new(AaConfig::default(), Box::new(XorTls { done: false }));
        let _ = s.start().unwrap();
        s.on_bytes(&phone_pkt(
            0,
            false,
            false,
            MSG_VERSION_RESPONSE,
            &[0, 1, 0, 7, 0, 0],
        ))
        .unwrap();
        s.on_bytes(&phone_pkt(0, false, false, MSG_ENCAPSULATED_SSL, b"SHLO"))
            .unwrap();
        let open_video = ChannelOpenRequest {
            priority: 0,
            service_id: i32::from(CH_VIDEO),
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(
            CH_VIDEO,
            true,
            true,
            MSG_CHANNEL_OPEN_REQUEST,
            &open_video,
        ))
        .unwrap();

        let mut c = XorTls { done: true };
        let mut cipher = CipherBorrow(&mut c);

        // Phone requests VIDEO_FOCUS_NATIVE (e.g. user tapped Car/Exit icon in Android Auto).
        let native_req = VideoFocusRequestNotification {
            disp_channel_id: Some(0),
            mode: Some(VIDEO_FOCUS_NATIVE),
            reason: None,
        }
        .encode_to_vec();
        let evs = s
            .on_bytes(&phone_pkt(
                CH_VIDEO,
                false,
                true,
                MEDIA_VIDEO_FOCUS_REQUEST,
                &native_req,
            ))
            .unwrap();
        assert!(evs
            .iter()
            .any(|e| matches!(e, AaEvent::VideoFocusChanged { projected: false })));
        let mut def = EncryptedDeframer::new();
        for e in &evs {
            if let AaEvent::Write(w) = e {
                def.push(w);
            }
        }
        let m = def.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(m.message_id(), Some(MEDIA_VIDEO_FOCUS_NOTIFICATION));
        let n = VideoFocusNotification::decode(m.body()).unwrap();
        assert_eq!(n.focus, Some(VIDEO_FOCUS_NATIVE));
        assert_eq!(n.unsolicited, Some(false));

        // Phone requests VIDEO_FOCUS_PROJECTED (or unspecified mode).
        let proj_req = VideoFocusRequestNotification {
            disp_channel_id: Some(0),
            mode: Some(VIDEO_FOCUS_PROJECTED),
            reason: None,
        }
        .encode_to_vec();
        let evs2 = s
            .on_bytes(&phone_pkt(
                CH_VIDEO,
                false,
                true,
                MEDIA_VIDEO_FOCUS_REQUEST,
                &proj_req,
            ))
            .unwrap();
        assert!(evs2
            .iter()
            .any(|e| matches!(e, AaEvent::VideoFocusChanged { projected: true })));

        // Unsolicited set_video_focus(true) restores VIDEO_FOCUS_PROJECTED.
        let evs3 = s.set_video_focus(true).unwrap();
        assert!(evs3
            .iter()
            .any(|e| matches!(e, AaEvent::VideoFocusChanged { projected: true })));
        let mut def3 = EncryptedDeframer::new();
        for e in &evs3 {
            if let AaEvent::Write(w) = e {
                def3.push(w);
            }
        }
        let m3 = def3.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(m3.message_id(), Some(MEDIA_VIDEO_FOCUS_NOTIFICATION));
        let n3 = VideoFocusNotification::decode(m3.body()).unwrap();
        assert_eq!(n3.focus, Some(VIDEO_FOCUS_PROJECTED));
        assert_eq!(n3.unsolicited, Some(true));

        // release_media_audio_focus notifies AUDIO_FOCUS_STATE_LOSS on CH_CONTROL.
        let evs4 = s.release_media_audio_focus().unwrap();
        let mut def4 = EncryptedDeframer::new();
        for e in &evs4 {
            if let AaEvent::Write(w) = e {
                def4.push(w);
            }
        }
        let m4 = def4.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(m4.channel, CH_CONTROL);
        assert_eq!(m4.message_id(), Some(MSG_AUDIO_FOCUS_NOTIFICATION));
        let a4 = AudioFocusNotification::decode(m4.body()).unwrap();
        assert_eq!(a4.focus_state, AUDIO_FOCUS_STATE_LOSS);
        assert_eq!(a4.unsolicited, Some(true));

        // request_reload closes cleanly without emitting ByeByeRequest so phone auto-reconnects.
        assert_eq!(
            (AaConfig::default().density, AaConfig::default().margin_h),
            (140, 80)
        );
        let evs5 = s.request_reload().unwrap();
        assert_eq!(s.phase(), AaPhase::Closed);
        assert!(evs5
            .iter()
            .any(|e| matches!(e, AaEvent::Closed(r) if r == RESTART_SESSION_REASON)));
        assert!(
            !evs5.iter().any(|e| matches!(e, AaEvent::Write(_))),
            "request_reload must not emit ByeByeRequest"
        );
    }

    #[test]
    fn touch_viewport_offsets_margin_h_80_and_zero_margins() {
        // 800x480 with margin_h=80 -> active viewport 800x400 with off_y=40
        let cfg80 = AaConfig {
            width: 800,
            height: 480,
            margin_w: 0,
            margin_h: 80,
            ..AaConfig::default()
        };
        assert_eq!(cfg80.active_viewport(), (800, 400, 0, 40));
        assert_eq!(cfg80.touch_dimensions(), (800, 400));

        let mut s = AaSession::new(cfg80, Box::new(XorTls { done: false }));
        s.start().unwrap();
        s.on_bytes(&phone_pkt(
            0,
            false,
            false,
            MSG_VERSION_RESPONSE,
            &[0, 1, 0, 7, 0, 0],
        ))
        .unwrap();
        s.on_bytes(&phone_pkt(0, false, false, MSG_ENCAPSULATED_SSL, b"SHLO"))
            .unwrap();
        let open = ChannelOpenRequest {
            priority: 0,
            service_id: i32::from(CH_INPUT),
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(
            CH_INPUT,
            true,
            true,
            MSG_CHANNEL_OPEN_REQUEST,
            &open,
        ))
        .unwrap();

        // Tap at y=40 on full 480p panel (top edge of active area) -> y=0
        let evs = s
            .on_car_touch(true, 16384, 2730, 32767, 32767, 1_000_000_000)
            .unwrap();
        let pt = decode_input_report(&evs).touch_event.unwrap().pointer_data[0].clone();
        assert_eq!((pt.x, pt.y), (400, 0));

        // Tap inside bottom dock around y=400 on 480p (raw 27306/32767) -> 400 - 40 = 360
        let evs = s
            .on_car_touch(true, 16384, 27306, 32767, 32767, 1_100_000_000)
            .unwrap();
        let pt = decode_input_report(&evs).touch_event.unwrap().pointer_data[0].clone();
        assert!((359..=361).contains(&pt.y), "got y={}", pt.y);

        // Tap inside top/bottom letterbox bars clamps cleanly to [0, 399]
        let evs = s
            .on_car_touch(true, 0, 0, 32767, 32767, 1_200_000_000)
            .unwrap();
        let pt = decode_input_report(&evs).touch_event.unwrap().pointer_data[0].clone();
        assert_eq!((pt.x, pt.y), (0, 0));
        let evs = s
            .on_car_touch(false, 32767, 32767, 32767, 32767, 1_300_000_000)
            .unwrap();
        let pt = decode_input_report(&evs).touch_event.unwrap().pointer_data[0].clone();
        assert_eq!((pt.x, pt.y), (799, 399));

        // margin_h=0 keeps full 800x480
        let cfg0 = AaConfig {
            width: 800,
            height: 480,
            margin_w: 0,
            margin_h: 0,
            ..AaConfig::default()
        };
        assert_eq!(cfg0.active_viewport(), (800, 480, 0, 0));

        // 1280x720 with margin_h=100 -> 1280x620, off_y=50
        let cfg_hd = AaConfig {
            width: 1280,
            height: 720,
            margin_w: 0,
            margin_h: 100,
            ..AaConfig::default()
        };
        assert_eq!(cfg_hd.active_viewport(), (1280, 620, 0, 50));
    }

    #[test]
    fn service_discovery_reports_active_touchscreen_and_relaxed_pings() {
        let cfg = AaConfig {
            width: 800,
            height: 480,
            margin_w: 0,
            margin_h: 80,
            ..AaConfig::default()
        };
        let resp = build_discovery_response(&cfg);
        let input = resp
            .channels
            .iter()
            .find(|s| s.id == i32::from(CH_INPUT))
            .and_then(|s| s.input_source_service.as_ref())
            .expect("input service");
        assert_eq!(input.touchscreen[0].width, 800);
        assert_eq!(input.touchscreen[0].height, 400);

        let ping = resp
            .connection_configuration
            .and_then(|c| c.ping_configuration)
            .expect("ping config");
        assert_eq!(ping.timeout_ms, Some(12_000));
        assert_eq!(ping.interval_ms, Some(4_000));
        assert_eq!(ping.high_latency_threshold_ms, Some(1_000));
        assert_eq!(ping.tracked_ping_count, Some(5));
    }

    #[test]
    fn initial_night_mode_sent_on_sensor_start_and_updated_live() {
        let mut s = AaSession::new(AaConfig::default(), Box::new(XorTls { done: false }));
        s.set_initial_night_mode(true);
        s.start().unwrap();
        s.on_bytes(&phone_pkt(
            0,
            false,
            false,
            MSG_VERSION_RESPONSE,
            &[0, 1, 0, 7, 0, 0],
        ))
        .unwrap();
        s.on_bytes(&phone_pkt(0, false, false, MSG_ENCAPSULATED_SSL, b"SHLO"))
            .unwrap();

        let open_sensor = ChannelOpenRequest {
            priority: 0,
            service_id: i32::from(CH_SENSOR),
        }
        .encode_to_vec();
        s.on_bytes(&phone_pkt(
            CH_SENSOR,
            true,
            true,
            MSG_CHANNEL_OPEN_REQUEST,
            &open_sensor,
        ))
        .unwrap();

        // Phone subscribes to SENSOR_NIGHT_MODE -> immediately receives cached night=true
        let sensor_req = SensorRequest {
            r#type: SENSOR_NIGHT_MODE,
            min_update_period: 0,
        }
        .encode_to_vec();
        let evs = s
            .on_bytes(&phone_pkt(
                CH_SENSOR,
                false,
                true,
                SENSOR_REQUEST,
                &sensor_req,
            ))
            .unwrap();
        let mut def = EncryptedDeframer::new();
        for e in &evs {
            if let AaEvent::Write(w) = e {
                def.push(w);
            }
        }
        let mut cipher = XorTls { done: true };
        let m1 = def.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(m1.message_id(), Some(SENSOR_RESPONSE));
        let m2 = def.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(m2.message_id(), Some(SENSOR_BATCH));
        let b1 = SensorBatch::decode(m2.body()).unwrap();
        assert_eq!(b1.night_mode_data[0].night_mode, Some(true));

        // Live toggle emits SENSOR_BATCH night=false
        let evs2 = s.on_car_night_mode(false).unwrap();
        for e in &evs2 {
            if let AaEvent::Write(w) = e {
                def.push(w);
            }
        }
        let m3 = def.next_message(Some(&mut cipher)).unwrap().unwrap();
        assert_eq!(m3.message_id(), Some(SENSOR_BATCH));
        let b2 = SensorBatch::decode(m3.body()).unwrap();
        assert_eq!(b2.night_mode_data[0].night_mode, Some(false));
    }
}
