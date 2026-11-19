//! Protobuf wire messages and channel/message IDs for the Android Auto (GAL v1.6) Head-Unit
//! protocol, declared cleanly with `prost::Message` (proto2 required/optional semantics).

#![allow(clippy::derive_partial_eq_without_eq)]

// ── Channel IDs advertised in `ServiceDiscoveryResponse` ────────────────────
pub const CH_CONTROL: u8 = 0;
pub const CH_SENSOR: u8 = 1;
pub const CH_VIDEO: u8 = 3;
pub const CH_MEDIA_AUDIO: u8 = 4;
pub const CH_GUIDANCE_AUDIO: u8 = 5;
pub const CH_SYSTEM_AUDIO: u8 = 6;
pub const CH_MIC: u8 = 7;
pub const CH_INPUT: u8 = 8;

pub const GAL_VERSION_MAJOR: u16 = 1;
pub const GAL_VERSION_MINOR: u16 = 6;

// ── Control channel message IDs ────────────────────────────────────────────
pub const MSG_VERSION_REQUEST: u16 = 0x0001;
pub const MSG_VERSION_RESPONSE: u16 = 0x0002;
pub const MSG_ENCAPSULATED_SSL: u16 = 0x0003;
pub const MSG_AUTH_COMPLETE: u16 = 0x0004;
pub const MSG_SERVICE_DISCOVERY_REQUEST: u16 = 0x0005;
pub const MSG_SERVICE_DISCOVERY_RESPONSE: u16 = 0x0006;
pub const MSG_CHANNEL_OPEN_REQUEST: u16 = 0x0007;
pub const MSG_CHANNEL_OPEN_RESPONSE: u16 = 0x0008;
pub const MSG_CHANNEL_CLOSE_NOTIFICATION: u16 = 0x0009;
pub const MSG_PING_REQUEST: u16 = 0x000B;
pub const MSG_PING_RESPONSE: u16 = 0x000C;
pub const MSG_NAV_FOCUS_REQUEST: u16 = 0x000D;
pub const MSG_NAV_FOCUS_NOTIFICATION: u16 = 0x000E;
pub const MSG_BYEBYE_REQUEST: u16 = 0x000F;
pub const MSG_BYEBYE_RESPONSE: u16 = 0x0010;
pub const MSG_VOICE_SESSION_NOTIFICATION: u16 = 0x0011;
pub const MSG_AUDIO_FOCUS_REQUEST: u16 = 0x0012;
pub const MSG_AUDIO_FOCUS_NOTIFICATION: u16 = 0x0013;
pub const MSG_BATTERY_STATUS_NOTIFICATION: u16 = 0x0017;

// ── Media / Input / Sensor channel message IDs ─────────────────────────────
pub const MEDIA_DATA: u16 = 0x0000;
pub const MEDIA_CODEC_CONFIG: u16 = 0x0001;
pub const MEDIA_SETUP: u16 = 0x8000;
pub const MEDIA_START: u16 = 0x8001;
pub const MEDIA_STOP: u16 = 0x8002;
pub const MEDIA_CONFIG: u16 = 0x8003;
pub const MEDIA_ACK: u16 = 0x8004;
pub const MEDIA_MICROPHONE_REQUEST: u16 = 0x8005;
pub const MEDIA_MICROPHONE_RESPONSE: u16 = 0x8006;
pub const MEDIA_VIDEO_FOCUS_REQUEST: u16 = 0x8007;
pub const MEDIA_VIDEO_FOCUS_NOTIFICATION: u16 = 0x8008;

pub const INPUT_REPORT: u16 = 0x8001;
pub const INPUT_KEY_BINDING_REQUEST: u16 = 0x8002;
pub const INPUT_KEY_BINDING_RESPONSE: u16 = 0x8003;

pub const SENSOR_REQUEST: u16 = 0x8001;
pub const SENSOR_RESPONSE: u16 = 0x8002;
pub const SENSOR_BATCH: u16 = 0x8003;

// ── Protocol enum constants ────────────────────────────────────────────────
pub const STATUS_SUCCESS: i32 = 0;
pub const STATUS_INVALID_CHANNEL: i32 = -5;
pub const STATUS_INVALID_SENSOR: i32 = -9;

pub const CODEC_AUDIO_PCM: i32 = 1;
pub const CODEC_VIDEO_H264_BP: i32 = 3;

pub const AUDIO_STREAM_GUIDANCE: i32 = 1;
pub const AUDIO_STREAM_SYSTEM: i32 = 2;
pub const AUDIO_STREAM_MEDIA: i32 = 3;

pub const VIDEO_RES_800X480: i32 = 1;
pub const VIDEO_RES_1280X720: i32 = 2;
pub const VIDEO_RES_1920X1080: i32 = 3;

pub const VIDEO_FPS_60: i32 = 1;
pub const VIDEO_FPS_30: i32 = 2;

pub const VIDEO_FOCUS_PROJECTED: i32 = 1;
pub const VIDEO_FOCUS_NATIVE: i32 = 2;

pub const AUDIO_FOCUS_REQ_RELEASE: i32 = 4;
pub const AUDIO_FOCUS_STATE_GAIN: i32 = 1;
pub const AUDIO_FOCUS_STATE_LOSS: i32 = 3;

pub const NAV_FOCUS_PROJECTED: i32 = 2;
pub const CONFIG_STATUS_READY: i32 = 2;

pub const POINTER_ACTION_DOWN: i32 = 0;
pub const POINTER_ACTION_UP: i32 = 1;
pub const POINTER_ACTION_MOVED: i32 = 2;
pub const POINTER_ACTION_POINTER_DOWN: i32 = 5;
pub const POINTER_ACTION_POINTER_UP: i32 = 6;

pub const TOUCHSCREEN_CAPACITIVE: i32 = 1;
pub const SENSOR_NIGHT_MODE: i32 = 10;
pub const SENSOR_DRIVING_STATUS: i32 = 13;
pub const DRIVING_UNRESTRICTED: i32 = 0;

// ── Protobuf messages ──────────────────────────────────────────────────────

#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthResponse {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PhoneInfo {
    #[prost(string, optional, tag = "1")]
    pub instance_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub connectivity_lifetime_id: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ServiceDiscoveryRequest {
    #[prost(bytes = "vec", optional, tag = "1")]
    pub small_icon: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub medium_icon: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub large_icon: Option<Vec<u8>>,
    #[prost(string, optional, tag = "4")]
    pub label_text: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub device_name: Option<String>,
    #[prost(message, optional, tag = "6")]
    pub phone_info: Option<PhoneInfo>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PingConfiguration {
    #[prost(uint32, optional, tag = "1")]
    pub timeout_ms: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub interval_ms: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub high_latency_threshold_ms: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub tracked_ping_count: Option<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ConnectionConfiguration {
    #[prost(message, optional, tag = "1")]
    pub ping_configuration: Option<PingConfiguration>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HeadUnitInfo {
    #[prost(string, optional, tag = "1")]
    pub make: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub model: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub year: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub vehicle_id: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub head_unit_make: Option<String>,
    #[prost(string, optional, tag = "6")]
    pub head_unit_model: Option<String>,
    #[prost(string, optional, tag = "7")]
    pub head_unit_software_build: Option<String>,
    #[prost(string, optional, tag = "8")]
    pub head_unit_software_version: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AudioConfiguration {
    #[prost(uint32, required, tag = "1")]
    pub sampling_rate: u32,
    #[prost(uint32, required, tag = "2")]
    pub number_of_bits: u32,
    #[prost(uint32, required, tag = "3")]
    pub number_of_channels: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct VideoConfiguration {
    #[prost(int32, optional, tag = "1")]
    pub codec_resolution: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub frame_rate: Option<i32>,
    #[prost(uint32, optional, tag = "3")]
    pub width_margin: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub height_margin: Option<u32>,
    #[prost(uint32, optional, tag = "5")]
    pub density: Option<u32>,
    #[prost(uint32, optional, tag = "6")]
    pub decoder_additional_depth: Option<u32>,
    #[prost(int32, optional, tag = "10")]
    pub video_codec_type: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MediaSinkService {
    #[prost(int32, optional, tag = "1")]
    pub available_type: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub audio_type: Option<i32>,
    #[prost(message, repeated, tag = "3")]
    pub audio_configs: Vec<AudioConfiguration>,
    #[prost(message, repeated, tag = "4")]
    pub video_configs: Vec<VideoConfiguration>,
    #[prost(bool, optional, tag = "5")]
    pub available_while_in_call: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MediaSourceService {
    #[prost(int32, optional, tag = "1")]
    pub available_type: Option<i32>,
    #[prost(message, optional, tag = "2")]
    pub audio_config: Option<AudioConfiguration>,
    #[prost(bool, optional, tag = "3")]
    pub available_while_in_call: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TouchScreen {
    #[prost(int32, required, tag = "1")]
    pub width: i32,
    #[prost(int32, required, tag = "2")]
    pub height: i32,
    #[prost(int32, optional, tag = "3")]
    pub r#type: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct InputSourceService {
    #[prost(int32, repeated, packed = "true", tag = "1")]
    pub keycodes_supported: Vec<i32>,
    #[prost(message, repeated, tag = "2")]
    pub touchscreen: Vec<TouchScreen>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Sensor {
    #[prost(int32, required, tag = "1")]
    pub sensor_type: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SensorSourceService {
    #[prost(message, repeated, tag = "1")]
    pub sensors: Vec<Sensor>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Service {
    #[prost(int32, required, tag = "1")]
    pub id: i32,
    #[prost(message, optional, tag = "2")]
    pub sensor_source_service: Option<SensorSourceService>,
    #[prost(message, optional, tag = "3")]
    pub media_sink_service: Option<MediaSinkService>,
    #[prost(message, optional, tag = "4")]
    pub input_source_service: Option<InputSourceService>,
    #[prost(message, optional, tag = "5")]
    pub media_source_service: Option<MediaSourceService>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ServiceDiscoveryResponse {
    #[prost(message, repeated, tag = "1")]
    pub channels: Vec<Service>,
    #[prost(string, optional, tag = "2")]
    pub make: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub model: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub year: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub vehicle_id: Option<String>,
    #[prost(int32, optional, tag = "6")]
    pub driver_position: Option<i32>,
    #[prost(string, optional, tag = "7")]
    pub head_unit_make: Option<String>,
    #[prost(string, optional, tag = "8")]
    pub head_unit_model: Option<String>,
    #[prost(string, optional, tag = "9")]
    pub head_unit_software_build: Option<String>,
    #[prost(string, optional, tag = "10")]
    pub head_unit_software_version: Option<String>,
    #[prost(bool, optional, tag = "11")]
    pub can_play_native_media_during_vr: Option<bool>,
    #[prost(string, optional, tag = "14")]
    pub display_name: Option<String>,
    #[prost(bool, optional, tag = "15")]
    pub probe_for_support: Option<bool>,
    #[prost(message, optional, tag = "16")]
    pub connection_configuration: Option<ConnectionConfiguration>,
    #[prost(message, optional, tag = "17")]
    pub headunit_info: Option<HeadUnitInfo>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChannelOpenRequest {
    #[prost(sint32, required, tag = "1")]
    pub priority: i32,
    #[prost(int32, required, tag = "2")]
    pub service_id: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChannelOpenResponse {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PingRequest {
    #[prost(int64, required, tag = "1")]
    pub timestamp: i64,
    #[prost(bool, optional, tag = "2")]
    pub bug_report: Option<bool>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub data: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PingResponse {
    #[prost(int64, required, tag = "1")]
    pub timestamp: i64,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub data: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AudioFocusRequest {
    #[prost(int32, required, tag = "1")]
    pub audio_focus_type: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AudioFocusNotification {
    #[prost(int32, required, tag = "1")]
    pub focus_state: i32,
    #[prost(bool, optional, tag = "2")]
    pub unsolicited: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct NavFocusNotification {
    #[prost(int32, required, tag = "1")]
    pub focus_type: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ByeByeRequest {
    #[prost(int32, required, tag = "1")]
    pub reason: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ByeByeResponse {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Setup {
    #[prost(int32, required, tag = "1")]
    pub r#type: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MediaConfig {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
    #[prost(uint32, optional, tag = "2")]
    pub max_unacked: Option<u32>,
    #[prost(uint32, repeated, packed = "false", tag = "3")]
    pub configuration_indices: Vec<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Start {
    #[prost(int32, required, tag = "1")]
    pub session_id: i32,
    #[prost(uint32, required, tag = "2")]
    pub configuration_index: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Ack {
    #[prost(int32, required, tag = "1")]
    pub session_id: i32,
    #[prost(uint32, optional, tag = "2")]
    pub ack: Option<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MicrophoneRequest {
    #[prost(bool, required, tag = "1")]
    pub open: bool,
    #[prost(bool, optional, tag = "2")]
    pub anc_enabled: Option<bool>,
    #[prost(bool, optional, tag = "3")]
    pub ec_enabled: Option<bool>,
    #[prost(int32, optional, tag = "4")]
    pub max_unacked: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MicrophoneResponse {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
    #[prost(int32, optional, tag = "2")]
    pub session_id: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct VideoFocusRequestNotification {
    #[prost(int32, optional, tag = "1")]
    pub disp_channel_id: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub mode: Option<i32>,
    #[prost(int32, optional, tag = "3")]
    pub reason: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct VideoFocusNotification {
    #[prost(int32, optional, tag = "1")]
    pub focus: Option<i32>,
    #[prost(bool, optional, tag = "2")]
    pub unsolicited: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Pointer {
    #[prost(uint32, required, tag = "1")]
    pub x: u32,
    #[prost(uint32, required, tag = "2")]
    pub y: u32,
    #[prost(uint32, required, tag = "3")]
    pub pointer_id: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TouchEvent {
    #[prost(message, repeated, tag = "1")]
    pub pointer_data: Vec<Pointer>,
    #[prost(uint32, optional, tag = "2")]
    pub action_index: Option<u32>,
    #[prost(int32, optional, tag = "3")]
    pub action: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Key {
    #[prost(uint32, required, tag = "1")]
    pub keycode: u32,
    #[prost(bool, required, tag = "2")]
    pub down: bool,
    #[prost(uint32, required, tag = "3")]
    pub metastate: u32,
    #[prost(bool, optional, tag = "4")]
    pub longpress: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct KeyEvent {
    #[prost(message, repeated, tag = "1")]
    pub keys: Vec<Key>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct InputReport {
    #[prost(uint64, required, tag = "1")]
    pub timestamp: u64,
    #[prost(int32, optional, tag = "2")]
    pub disp_channel_id: Option<i32>,
    #[prost(message, optional, tag = "3")]
    pub touch_event: Option<TouchEvent>,
    #[prost(message, optional, tag = "4")]
    pub key_event: Option<KeyEvent>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct KeyBindingRequest {
    #[prost(int32, repeated, packed = "true", tag = "1")]
    pub keycodes: Vec<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct KeyBindingResponse {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SensorRequest {
    #[prost(int32, required, tag = "1")]
    pub r#type: i32,
    #[prost(int64, required, tag = "2")]
    pub min_update_period: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SensorStartResponse {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DrivingStatusData {
    #[prost(int32, required, tag = "1")]
    pub status: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct NightModeData {
    #[prost(bool, optional, tag = "1")]
    pub night_mode: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SensorBatch {
    #[prost(message, repeated, tag = "10")]
    pub night_mode_data: Vec<NightModeData>,
    #[prost(message, repeated, tag = "13")]
    pub driving_status_data: Vec<DrivingStatusData>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn input_report_key_event_encodes_tag4_and_roundtrips() {
        let rep = InputReport {
            timestamp: 123_456,
            disp_channel_id: None,
            touch_event: None,
            key_event: Some(KeyEvent {
                keys: vec![Key {
                    keycode: 87,
                    down: true,
                    metastate: 0,
                    longpress: Some(false),
                }],
            }),
        };
        let wire = rep.encode_to_vec();
        // Tag 1 varint (0x08), later tag 4 length-delimited KeyEvent ((4 << 3) | 2 = 0x22)
        assert!(wire.starts_with(&[0x08]));
        assert!(wire.contains(&0x22));
        let decoded = InputReport::decode(wire.as_slice()).unwrap();
        assert_eq!(decoded, rep);
    }
}
