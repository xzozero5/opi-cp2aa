//! Live interactive 800x480 H.264 Baseline Standby HUD rendered via `ab_glyph`, `qrcode`,
//! and `openh264` whenever CarPlay is active on the head unit and no Android phone is streaming.

use crate::config::Config;
use crate::diag;
use crate::logbus::LogBus;
use crate::state::{count_wifi_clients, query_wifi_band, read_thermal_zones, SharedState};
use crate::web::first_dhcp_client_ip;
use crate::web::ControlCmd;
use crate::youtube::{YoutubeCmd, YoutubeHandle, YoutubeItem, YoutubeQuality, YoutubeState};
use aa_sink::{AaBridgeHandle, AaConfig, AaInputCmd};
use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont};
use anyhow::{anyhow, Result};
use bridge_core::ring::{Frame, VideoRing, VideoSource};
use bytes::Bytes;
use carplay_target::h264::{split_annexb, to_avcc, NalType};
use openh264::encoder::{Encoder, EncoderConfig, RateControlMode, SpsPpsStrategy, UsageType};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use openh264::OpenH264API;
use qrcode::{EcLevel, QrCode};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

pub const HUD_W: usize = 800;
pub const HUD_H: usize = 480;
pub const HUD_DEFAULT_FPS: u32 = 15;
pub const DEFAULT_HOSTAPD_CONF: &str = "/run/cp2aa/hostapd-wlan0.conf";
pub const DEFAULT_WEBUI_URL: &str = "http://192.168.50.1/";
pub const DEFAULT_SNAPSHOT_PATH: &str = "/data/logs/CP2AA-SNAPSHOT.txt";
const RESTART_CONFIRM_WINDOW: Duration = Duration::from_secs(5);
const FEEDBACK_DURATION: Duration = Duration::from_secs(4);
const YT_OVERLAY_DURATION: Duration = Duration::from_secs(5);
const YT_LAUNCH_GRACE: Duration = Duration::from_secs(2);
const DISPLAY_APPLY_DEBOUNCE: Duration = Duration::from_millis(2500);
const IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(1000);
const ANIM_FRAME_INTERVAL: Duration = Duration::from_millis(120);
const ACTIVE_UI_WINDOW: Duration = Duration::from_millis(1500);
const PERIODIC_IDR_INTERVAL: Duration = Duration::from_secs(5);
const YT_PAGE_SIZE: usize = 4;
const YT_INITIAL_QUERY: &str = "โหนกระแส";

// Tesla / XPeng Obsidian Minimal YouTube palette
const YT_BG: [u8; 3] = [0, 0, 0];
const YT_SURFACE: [u8; 3] = [18, 19, 23];
const YT_SURFACE_ALT: [u8; 3] = [28, 30, 36];
const YT_SURFACE_PRESSED: [u8; 3] = [44, 47, 56];
const YT_BORDER: [u8; 3] = [38, 40, 48];
const YT_TEXT_PRIMARY: [u8; 3] = [245, 245, 247];
const YT_TEXT_SECONDARY: [u8; 3] = [154, 159, 168];
const YT_RED: [u8; 3] = [229, 57, 53];
const YT_RED_PRESSED: [u8; 3] = [194, 42, 38];
pub const DISPLAY_PRESETS: [(u32, u32, u32, u32, u32); 4] = [
    (800, 480, 30, 140, 80),
    (800, 480, 30, 140, 0),
    (1280, 720, 30, 200, 100),
    (1280, 720, 30, 220, 0),
];

pub(crate) static ROBOTO_REGULAR: &[u8] = include_bytes!("../assets/Roboto-Regular.ttf");
pub(crate) static ROBOTO_BOLD: &[u8] = include_bytes!("../assets/Roboto-Bold.ttf");
pub(crate) static NOTO_THAI_REGULAR: &[u8] = include_bytes!("../assets/NotoSansThai-Regular.ttf");
pub(crate) static NOTO_THAI_BOLD: &[u8] = include_bytes!("../assets/NotoSansThai-Bold.ttf");
static MG3_HERO_JPEG: &[u8] = include_bytes!("../assets/mg3-2019-hero.jpg");
static MG3_HERO_DAY_JPEG: &[u8] = include_bytes!("../assets/mg3-2019-hero-day.jpg");
static MG3_SPIN_NIGHT_JPEGS: [&[u8]; 6] = [
    include_bytes!("../assets/mg3-2019-spin-night-0.jpg"),
    include_bytes!("../assets/mg3-2019-spin-night-1.jpg"),
    include_bytes!("../assets/mg3-2019-spin-night-2.jpg"),
    include_bytes!("../assets/mg3-2019-spin-night-3.jpg"),
    include_bytes!("../assets/mg3-2019-spin-night-4.jpg"),
    include_bytes!("../assets/mg3-2019-spin-night-5.jpg"),
];
static MG3_SPIN_DAY_JPEGS: [&[u8]; 6] = [
    include_bytes!("../assets/mg3-2019-spin-day-0.jpg"),
    include_bytes!("../assets/mg3-2019-spin-day-1.jpg"),
    include_bytes!("../assets/mg3-2019-spin-day-2.jpg"),
    include_bytes!("../assets/mg3-2019-spin-day-3.jpg"),
    include_bytes!("../assets/mg3-2019-spin-day-4.jpg"),
    include_bytes!("../assets/mg3-2019-spin-day-5.jpg"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrMode {
    Wifi,
    WebUi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudPage {
    Main,
    Diagnostics,
    Youtube,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyboardLang {
    #[default]
    Thai,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YoutubeView {
    Browse,
    Keyboard,
    Loading,
    Overlay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    ToggleWifi,
    ToggleWebUi,
    CardYoutube,
    CardDisplay,
    CardHealth,
    CardRestart,
    CarStage,
    DiagSaveSnapshot,
    DiagDone,
    DiagToggleWifiBand,
    DiagRetryBtPan,
    DiagUpdateYoutube,
    AaReturnBubble,
    YtBackHome,
    YtSearchBar,
    YtOpenPlayer,
    YtQuality,
    YtRetryNet,
    YtChip(u8),
    YtCard(u8),
    YtPrevPage,
    YtNextPage,
    YtLoadingCancel,
    KbKey(char),
    KbSpace,
    KbBackspace,
    KbClear,
    KbLang,
    KbShift,
    KbGo,
    KbCancel,
    OvPlayPause,
    OvSeekBack,
    OvSeekFwd,
    OvSearch,
    OvFullscreen,
    OvStop,
    OvHome,
    OvQuality,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HudAction {
    SwitchQr(QrMode),
    OpenYoutube,
    OpenHome,
    CycleDisplayPreset,
    OpenDiagnostics,
    CloseDiagnostics,
    SaveSnapshot,
    RestartBridge,
    ToggleWifiBand,
    UpdateYoutubeEngine,
    RetryBtPan,
    ReturnToAndroidAuto,
    YoutubeSearch(String),
    YoutubePlayIndex(usize),
    YoutubeCycleQuality,
    YoutubePlayPause,
    YoutubeSeekRel(i64),
    YoutubeEnterFullscreen,
    YoutubeStop,
    YoutubeHoldOverlay,
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    const fn contains_padded(self, px: i32, py: i32, pad: i32) -> bool {
        px >= self.x - pad
            && px < self.x + self.w + pad
            && py >= self.y - pad
            && py < self.y + self.h + pad
    }
}

const RECT_TOGGLE_WIFI: Rect = Rect {
    x: 28,
    y: 74,
    w: 75,
    h: 30,
};
const RECT_TOGGLE_WEB: Rect = Rect {
    x: 103,
    y: 74,
    w: 75,
    h: 30,
};
const RECT_CARD_YOUTUBE: Rect = Rect {
    x: 612,
    y: 62,
    w: 170,
    h: 300,
};
const RECT_CARD_DISPLAY: Rect = Rect {
    x: 18,
    y: 384,
    w: 244,
    h: 76,
};
const RECT_CARD_HEALTH: Rect = Rect {
    x: 278,
    y: 384,
    w: 244,
    h: 76,
};
const RECT_CARD_RESTART: Rect = Rect {
    x: 538,
    y: 384,
    w: 244,
    h: 76,
};
const RECT_CAR_STAGE: Rect = Rect {
    x: 204,
    y: 78,
    w: 392,
    h: 235,
};
const RECT_DIAG_SAVE: Rect = Rect {
    x: 504,
    y: 58,
    w: 152,
    h: 46,
};
const RECT_DIAG_DONE: Rect = Rect {
    x: 668,
    y: 58,
    w: 112,
    h: 46,
};
const RECT_DIAG_WIFI_BAND: Rect = Rect {
    x: 284,
    y: 394,
    w: 184,
    h: 36,
};
const RECT_DIAG_RETRY_PAN: Rect = Rect {
    x: 476,
    y: 394,
    w: 148,
    h: 36,
};
const RECT_DIAG_UPDATE_YT: Rect = Rect {
    x: 632,
    y: 394,
    w: 148,
    h: 36,
};
const RECT_AA_RETURN_BUBBLE: Rect = Rect {
    x: 572,
    y: 432,
    w: 212,
    h: 40,
};

// YouTube Browse & Loading rects (#0F0F0F dark full-screen; keeps y=432..472 x=572..784 free for AaReturnBubble)
const RECT_YT_BACK: Rect = Rect {
    x: 18,
    y: 12,
    w: 88,
    h: 36,
};
const RECT_YT_SEARCH_BAR: Rect = Rect {
    x: 222,
    y: 12,
    w: 256,
    h: 36,
};
const RECT_YT_OPEN_PLAYER: Rect = Rect {
    x: 486,
    y: 12,
    w: 158,
    h: 36,
};
const RECT_YT_QUALITY: Rect = Rect {
    x: 652,
    y: 12,
    w: 130,
    h: 36,
};
const RECT_YT_LOADING_CANCEL: Rect = Rect {
    x: 24,
    y: 18,
    w: 132,
    h: 40,
};
const RECT_YT_RETRY_NET: Rect = Rect {
    x: 280,
    y: 318,
    w: 240,
    h: 44,
};
const YT_CHIPS: [(&str, &str); 4] = [
    ("โหนกระแส", "โหนกระแส"),
    ("ข่าวสด", "ข่าวสด"),
    ("การ์ตูน", "การ์ตูน"),
    ("หนัง", "หนัง"),
];
const RECT_YT_CHIPS: [Rect; 4] = [
    Rect {
        x: 18,
        y: 58,
        w: 182,
        h: 34,
    },
    Rect {
        x: 212,
        y: 58,
        w: 182,
        h: 34,
    },
    Rect {
        x: 406,
        y: 58,
        w: 182,
        h: 34,
    },
    Rect {
        x: 600,
        y: 58,
        w: 182,
        h: 34,
    },
];
const RECT_YT_CARDS: [Rect; 4] = [
    Rect {
        x: 18,
        y: 104,
        w: 376,
        h: 150,
    },
    Rect {
        x: 406,
        y: 104,
        w: 376,
        h: 150,
    },
    Rect {
        x: 18,
        y: 266,
        w: 376,
        h: 150,
    },
    Rect {
        x: 406,
        y: 266,
        w: 376,
        h: 150,
    },
];
const RECT_YT_PREV_PAGE: Rect = Rect {
    x: 18,
    y: 432,
    w: 108,
    h: 40,
};
const RECT_YT_NEXT_PAGE: Rect = Rect {
    x: 244,
    y: 432,
    w: 108,
    h: 40,
};

// YouTube 4x12 Keyboard rects (Kedmanee Thai Normal/Shift + QWERTY EN Normal/Shift)
const RECT_KB_CANCEL: Rect = Rect {
    x: 18,
    y: 10,
    w: 102,
    h: 40,
};
const RECT_KB_INPUT: Rect = Rect {
    x: 130,
    y: 10,
    w: 530,
    h: 40,
};
const RECT_KB_GO: Rect = Rect {
    x: 670,
    y: 10,
    w: 112,
    h: 40,
};
const RECT_KB_SHIFT: Rect = Rect {
    x: 18,
    y: 356,
    w: 96,
    h: 58,
};
const RECT_KB_LANG: Rect = Rect {
    x: 122,
    y: 356,
    w: 96,
    h: 58,
};
const RECT_KB_CLEAR: Rect = Rect {
    x: 226,
    y: 356,
    w: 86,
    h: 58,
};
const RECT_KB_SPACE: Rect = Rect {
    x: 320,
    y: 356,
    w: 334,
    h: 58,
};
const RECT_KB_BKSP: Rect = Rect {
    x: 662,
    y: 356,
    w: 120,
    h: 58,
};

// YouTube 5s Cinema Player Overlay rects
const RECT_OV_QUALITY: Rect = Rect {
    x: 652,
    y: 24,
    w: 128,
    h: 44,
};
const RECT_OV_SEEK_BACK: Rect = Rect {
    x: 130,
    y: 174,
    w: 134,
    h: 72,
};
const RECT_OV_PLAY_PAUSE: Rect = Rect {
    x: 288,
    y: 164,
    w: 224,
    h: 92,
};
const RECT_OV_SEEK_FWD: Rect = Rect {
    x: 536,
    y: 174,
    w: 134,
    h: 72,
};
const RECT_OV_SEARCH: Rect = Rect {
    x: 20,
    y: 356,
    w: 176,
    h: 50,
};
const RECT_OV_FULLSCREEN: Rect = Rect {
    x: 208,
    y: 356,
    w: 204,
    h: 50,
};
const RECT_OV_STOP: Rect = Rect {
    x: 424,
    y: 356,
    w: 166,
    h: 50,
};
const RECT_OV_HOME: Rect = Rect {
    x: 602,
    y: 356,
    w: 178,
    h: 50,
};

const KB_THAI_NORMAL: [[char; 12]; 4] = [
    ['ๅ', '/', '-', 'ภ', 'ถ', 'ุ', 'ึ', 'ค', 'ต', 'จ', 'ข', 'ช'],
    ['ๆ', 'ไ', 'ำ', 'พ', 'ะ', 'ั', 'ี', 'ร', 'น', 'ย', 'บ', 'ล'],
    ['ฟ', 'ห', 'ก', 'ด', 'เ', '้', '่', 'า', 'ส', 'ว', 'ง', 'ฃ'],
    ['ผ', 'ป', 'แ', 'อ', 'ิ', 'ื', 'ท', 'ม', 'ใ', 'ฝ', '.', ','],
];
const KB_THAI_SHIFT: [[char; 12]; 4] = [
    ['+', '๑', '๒', '๓', '๔', 'ู', '฿', '๕', '๖', '๗', '๘', '๙'],
    ['๐', '"', 'ฎ', 'ฑ', 'ธ', 'ํ', '๊', 'ณ', 'ฯ', 'ญ', 'ฐ', ','],
    ['ฤ', 'ฆ', 'ฏ', 'โ', 'ฌ', '็', '๋', 'ษ', 'ศ', 'ซ', '.', 'ฅ'],
    ['(', ')', 'ฉ', 'ฮ', 'ฺ', '์', '?', 'ฒ', 'ฬ', 'ฦ', '_', '!'],
];
const KB_EN_NORMAL: [[char; 12]; 4] = [
    ['1', '2', '3', '4', '5', '6', '7', '8', '9', '0', '-', '='],
    ['q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p', '[', ']'],
    ['a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', ';', '\'', '/'],
    ['z', 'x', 'c', 'v', 'b', 'n', 'm', ',', '.', '!', '?', '&'],
];
const KB_EN_SHIFT: [[char; 12]; 4] = [
    ['!', '@', '#', '$', '%', '^', '&', '*', '(', ')', '_', '+'],
    ['Q', 'W', 'E', 'R', 'T', 'Y', 'U', 'I', 'O', 'P', '{', '}'],
    ['A', 'S', 'D', 'F', 'G', 'H', 'J', 'K', 'L', ':', '"', '|'],
    ['Z', 'X', 'C', 'V', 'B', 'N', 'M', '<', '>', '/', '?', '~'],
];

fn keyboard_key_rects(lang: KeyboardLang, shift: bool) -> Vec<(char, Rect)> {
    let rows = match (lang, shift) {
        (KeyboardLang::Thai, false) => &KB_THAI_NORMAL,
        (KeyboardLang::Thai, true) => &KB_THAI_SHIFT,
        (KeyboardLang::English, false) => &KB_EN_NORMAL,
        (KeyboardLang::English, true) => &KB_EN_SHIFT,
    };
    let mut keys = Vec::with_capacity(48);
    for (row_idx, row) in rows.iter().enumerate() {
        let y = 58 + row_idx as i32 * 74;
        for (col_idx, &ch) in row.iter().enumerate() {
            let x = 18 + col_idx as i32 * 64;
            keys.push((ch, Rect { x, y, w: 60, h: 66 }));
        }
    }
    keys
}

#[derive(Debug, Clone)]
pub struct HudSnapshot {
    pub ssid: String,
    pub password: String,
    pub webui_url: String,
    pub wifi_band: String,
    pub wifi_channel: u32,
    pub wifi_clients: u32,
    pub bt_ready: bool,
    pub bt_connected: bool,
    pub bt_pan_connected: bool,
    pub bt_pan_iface: Option<String>,
    pub bt_pan_last_error: Option<String>,
    pub dhcp_client_ip: Option<String>,
    pub aa_cert_installed: bool,
    pub aa_state: String,
    pub aa_frames: u64,
    pub aa_session_connected: bool,
    pub aa_native_paused: bool,
    pub carplay_stage: String,
    pub phase: String,
    pub raw_phase: crate::state::SessionPhase,
    pub usb_role: String,
    pub usb_mode: String,
    pub cpu_temp_c: Option<f32>,
    pub load_avg_1m: Option<f32>,
    pub screen_w: u32,
    pub screen_h: u32,
    pub aa_dpi: u32,
    pub margin_px: u32,
    pub fps: u32,
    pub ring_depth: usize,
    pub ring_dropped: u64,
    pub uptime_s: u64,
    pub yt_active: bool,
    pub yt_playing: bool,
    pub yt_loading: bool,
    pub yt_searching: bool,
    pub yt_fullscreen: bool,
    pub yt_video_id: Option<String>,
    pub yt_title: Option<String>,
    pub yt_channel: Option<String>,
    pub yt_duration_ms: u64,
    pub yt_position_ms: u64,
    pub yt_quality: YoutubeQuality,
    pub yt_codec_label: String,
    pub yt_online: bool,
    pub yt_net_source: String,
    pub yt_updating: bool,
    pub yt_update_status: Option<String>,
    pub yt_query: String,
    pub yt_results: Vec<YoutubeItem>,
    pub yt_thumb_seq: u64,
    pub yt_error: Option<String>,
}

impl Default for HudSnapshot {
    fn default() -> Self {
        Self {
            ssid: "OPi-CP2AA".into(),
            password: "88888888".into(),
            webui_url: DEFAULT_WEBUI_URL.into(),
            wifi_band: "2.4g".into(),
            wifi_channel: 6,
            wifi_clients: 0,
            bt_ready: false,
            bt_connected: false,
            bt_pan_connected: false,
            bt_pan_iface: None,
            bt_pan_last_error: None,
            dhcp_client_ip: None,
            aa_cert_installed: true,
            aa_state: "waiting_for_phone".into(),
            aa_frames: 0,
            aa_session_connected: false,
            aa_native_paused: false,
            carplay_stage: "idle".into(),
            phase: "test_pattern".into(),
            raw_phase: crate::state::SessionPhase::Idle,
            usb_role: "host".into(),
            usb_mode: "carplay".into(),
            cpu_temp_c: None,
            load_avg_1m: None,
            screen_w: 800,
            screen_h: 480,
            aa_dpi: 140,
            margin_px: 80,
            fps: 30,
            ring_depth: 0,
            ring_dropped: 0,
            uptime_s: 0,
            yt_active: false,
            yt_playing: false,
            yt_loading: false,
            yt_searching: false,
            yt_fullscreen: false,
            yt_video_id: None,
            yt_title: None,
            yt_channel: None,
            yt_duration_ms: 0,
            yt_position_ms: 0,
            yt_quality: YoutubeQuality::Auto,
            yt_codec_label: String::new(),
            yt_online: false,
            yt_net_source: "Offline".into(),
            yt_updating: false,
            yt_update_status: None,
            yt_query: String::new(),
            yt_results: Vec::new(),
            yt_thumb_seq: 0,
            yt_error: None,
        }
    }
}

/// Seasonal & living-cockpit visual theme for the center 2019 MG3 stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FestivalTheme {
    Auto,
    Christmas,
    NewYear,
    Songkran,
    LoyKrathong,
    Halloween,
    Clean,
}

impl FestivalTheme {
    pub const fn next(self) -> Self {
        match self {
            Self::Auto => Self::Christmas,
            Self::Christmas => Self::NewYear,
            Self::NewYear => Self::Songkran,
            Self::Songkran => Self::LoyKrathong,
            Self::LoyKrathong => Self::Halloween,
            Self::Halloween => Self::Clean,
            Self::Clean => Self::Auto,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Christmas => "Christmas",
            Self::NewYear => "New Year",
            Self::Songkran => "Songkran",
            Self::LoyKrathong => "Loy Krathong",
            Self::Halloween => "Halloween",
            Self::Clean => "Everyday",
        }
    }

    pub fn resolve(self) -> Self {
        match self {
            Self::Auto => {
                let (m, d) = current_bangkok_month_day();
                detect_festival_for_month_day(m, d)
            }
            other => other,
        }
    }
}

pub const fn detect_festival_for_month_day(month: u32, day: u32) -> FestivalTheme {
    match (month, day) {
        (12, 1..=28) => FestivalTheme::Christmas,
        (12, 29..=31) | (1, 1..=7) => FestivalTheme::NewYear,
        (4, 10..=18) => FestivalTheme::Songkran,
        (10, 24..=31) | (11, 1..=2) => FestivalTheme::Halloween,
        (11, 10..=25) => FestivalTheme::LoyKrathong,
        _ => FestivalTheme::Clean,
    }
}

fn current_bangkok_month_day() -> (u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // UTC+7 (Bangkok / Thailand)
    let local_days = ((secs + 7 * 3600) / 86_400) as i64;
    // Howard Hinnant civil_from_days algorithm
    let z = local_days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (month, day)
}

/// Interactive UI state for the Standby HUD & Built-in YouTube browser (day/night palette,
/// active QR view, diagnostics, YouTube Browse/Keyboard/Loading/5s Overlay, two-tap restart confirm).
#[derive(Debug, Clone)]
pub struct HudUiState {
    pub night_mode: bool,
    pub qr_mode: QrMode,
    pub page: HudPage,
    pub festival_override: FestivalTheme,
    pub car_rev_until: Option<Instant>,
    pub youtube_view: YoutubeView,
    pub kb_lang: KeyboardLang,
    pub kb_shift: bool,
    pub yt_page: usize,
    pub yt_query_input: String,
    pub overlay_until: Option<Instant>,
    pub yt_launch_grace_until: Option<Instant>,
    pub yt_loading_preview: Option<(String, String, String)>,
    pub yt_initial_search_done: bool,
    pub yt_hold_pending: bool,
    pub yt_active_or_loading: bool,
    pub show_yt_retry_net: bool,
    pub aa_session_connected: bool,
    pub yt_total_results: usize,
    pub pressed: Option<HitTarget>,
    pub restart_armed_until: Option<Instant>,
    pub display_apply_at: Option<Instant>,
    pub feedback: Option<(String, Instant)>,
}

impl Default for HudUiState {
    fn default() -> Self {
        Self {
            night_mode: true,
            qr_mode: QrMode::Wifi,
            page: HudPage::Main,
            festival_override: FestivalTheme::Auto,
            car_rev_until: None,
            youtube_view: YoutubeView::Browse,
            kb_lang: KeyboardLang::Thai,
            kb_shift: false,
            yt_page: 0,
            yt_query_input: String::new(),
            overlay_until: None,
            yt_launch_grace_until: None,
            yt_loading_preview: None,
            yt_initial_search_done: false,
            yt_hold_pending: false,
            yt_active_or_loading: false,
            show_yt_retry_net: false,
            aa_session_connected: false,
            yt_total_results: 0,
            pressed: None,
            restart_armed_until: None,
            display_apply_at: None,
            feedback: None,
        }
    }
}

impl HudUiState {
    pub fn set_night_mode(&mut self, night: bool) -> bool {
        if self.night_mode == night {
            return false;
        }
        self.night_mode = night;
        true
    }

    pub fn set_feedback(&mut self, msg: impl Into<String>, now: Instant) {
        self.feedback = Some((msg.into(), now + FEEDBACK_DURATION));
    }

    pub fn tick_timers(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(until) = self.restart_armed_until {
            if now >= until {
                self.restart_armed_until = None;
                changed = true;
            }
        }
        if let Some((_, until)) = &self.feedback {
            if now >= *until {
                self.feedback = None;
                changed = true;
            }
        }
        if let Some(until) = self.car_rev_until {
            if now >= until {
                self.car_rev_until = None;
                changed = true;
            }
        }
        changed
    }

    pub fn overlay_countdown_secs(&self, now: Instant) -> Option<u64> {
        self.overlay_until
            .filter(|&u| now < u)
            .map(|u| (u - now).as_secs().saturating_add(1).min(5))
    }

    pub fn take_expired_overlay(&mut self, now: Instant) -> bool {
        if self.overlay_until.is_some_and(|u| now >= u) {
            self.overlay_until = None;
            true
        } else {
            false
        }
    }

    pub fn display_apply_countdown_secs(&self, now: Instant) -> Option<u64> {
        self.display_apply_at
            .filter(|&u| now < u)
            .map(|u| (u - now).as_secs().saturating_add(1).min(3))
    }

    pub fn take_due_display_apply(&mut self, now: Instant) -> bool {
        if self.display_apply_at.is_some_and(|u| now >= u) {
            self.display_apply_at = None;
            true
        } else {
            false
        }
    }

    pub fn hit_test(&self, px: i32, py: i32) -> Option<HitTarget> {
        if self.aa_session_connected && RECT_AA_RETURN_BUBBLE.contains(px, py) {
            return Some(HitTarget::AaReturnBubble);
        }
        match self.page {
            HudPage::Main => {
                if RECT_TOGGLE_WIFI.contains(px, py) {
                    Some(HitTarget::ToggleWifi)
                } else if RECT_TOGGLE_WEB.contains(px, py) {
                    Some(HitTarget::ToggleWebUi)
                } else if RECT_CARD_YOUTUBE.contains(px, py) {
                    Some(HitTarget::CardYoutube)
                } else if RECT_CARD_DISPLAY.contains(px, py) {
                    Some(HitTarget::CardDisplay)
                } else if RECT_CARD_HEALTH.contains(px, py) {
                    Some(HitTarget::CardHealth)
                } else if RECT_CARD_RESTART.contains(px, py) {
                    Some(HitTarget::CardRestart)
                } else if RECT_CAR_STAGE.contains(px, py) {
                    Some(HitTarget::CarStage)
                } else {
                    None
                }
            }
            HudPage::Diagnostics => {
                if RECT_TOGGLE_WIFI.contains(px, py) {
                    Some(HitTarget::ToggleWifi)
                } else if RECT_TOGGLE_WEB.contains(px, py) {
                    Some(HitTarget::ToggleWebUi)
                } else if RECT_DIAG_SAVE.contains_padded(px, py, 6) {
                    Some(HitTarget::DiagSaveSnapshot)
                } else if RECT_DIAG_DONE.contains_padded(px, py, 6) {
                    Some(HitTarget::DiagDone)
                } else if RECT_DIAG_WIFI_BAND.contains(px, py) {
                    Some(HitTarget::DiagToggleWifiBand)
                } else if RECT_DIAG_RETRY_PAN.contains(px, py) {
                    Some(HitTarget::DiagRetryBtPan)
                } else if RECT_DIAG_UPDATE_YT.contains(px, py) {
                    Some(HitTarget::DiagUpdateYoutube)
                } else {
                    None
                }
            }
            HudPage::Youtube => match self.youtube_view {
                YoutubeView::Browse => {
                    if RECT_YT_BACK.contains_padded(px, py, 6) {
                        return Some(HitTarget::YtBackHome);
                    }
                    if RECT_YT_SEARCH_BAR.contains(px, py) {
                        return Some(HitTarget::YtSearchBar);
                    }
                    if self.yt_active_or_loading && RECT_YT_OPEN_PLAYER.contains(px, py) {
                        return Some(HitTarget::YtOpenPlayer);
                    }
                    if RECT_YT_QUALITY.contains(px, py) {
                        return Some(HitTarget::YtQuality);
                    }
                    for (idx, rect) in RECT_YT_CHIPS.iter().enumerate() {
                        if rect.contains(px, py) {
                            return Some(HitTarget::YtChip(idx as u8));
                        }
                    }
                    if self.show_yt_retry_net && RECT_YT_RETRY_NET.contains(px, py) {
                        return Some(HitTarget::YtRetryNet);
                    }
                    let page_start = self.yt_page.saturating_mul(YT_PAGE_SIZE);
                    for (slot, rect) in RECT_YT_CARDS.iter().enumerate() {
                        if rect.contains(px, py) && page_start + slot < self.yt_total_results {
                            return Some(HitTarget::YtCard(slot as u8));
                        }
                    }
                    if RECT_YT_PREV_PAGE.contains(px, py) {
                        return Some(HitTarget::YtPrevPage);
                    }
                    if RECT_YT_NEXT_PAGE.contains(px, py) {
                        return Some(HitTarget::YtNextPage);
                    }
                    None
                }
                YoutubeView::Keyboard => {
                    if RECT_KB_CANCEL.contains(px, py) {
                        return Some(HitTarget::KbCancel);
                    }
                    if RECT_KB_GO.contains(px, py) {
                        return Some(HitTarget::KbGo);
                    }
                    if RECT_KB_SHIFT.contains(px, py) {
                        return Some(HitTarget::KbShift);
                    }
                    if RECT_KB_LANG.contains(px, py) {
                        return Some(HitTarget::KbLang);
                    }
                    if RECT_KB_CLEAR.contains(px, py) {
                        return Some(HitTarget::KbClear);
                    }
                    if RECT_KB_SPACE.contains(px, py) {
                        return Some(HitTarget::KbSpace);
                    }
                    if RECT_KB_BKSP.contains(px, py) {
                        return Some(HitTarget::KbBackspace);
                    }
                    for (ch, rect) in keyboard_key_rects(self.kb_lang, self.kb_shift) {
                        if rect.contains(px, py) {
                            return Some(HitTarget::KbKey(ch));
                        }
                    }
                    None
                }
                YoutubeView::Loading => {
                    if RECT_YT_LOADING_CANCEL.contains(px, py) {
                        Some(HitTarget::YtLoadingCancel)
                    } else {
                        None
                    }
                }
                YoutubeView::Overlay => {
                    if RECT_OV_QUALITY.contains(px, py) {
                        Some(HitTarget::OvQuality)
                    } else if RECT_OV_SEEK_BACK.contains(px, py) {
                        Some(HitTarget::OvSeekBack)
                    } else if RECT_OV_PLAY_PAUSE.contains(px, py) {
                        Some(HitTarget::OvPlayPause)
                    } else if RECT_OV_SEEK_FWD.contains(px, py) {
                        Some(HitTarget::OvSeekFwd)
                    } else if RECT_OV_SEARCH.contains(px, py) {
                        Some(HitTarget::OvSearch)
                    } else if RECT_OV_FULLSCREEN.contains(px, py) {
                        Some(HitTarget::OvFullscreen)
                    } else if RECT_OV_STOP.contains(px, py) {
                        Some(HitTarget::OvStop)
                    } else if RECT_OV_HOME.contains(px, py) {
                        Some(HitTarget::OvHome)
                    } else {
                        None
                    }
                }
            },
        }
    }

    /// Process a CarPlay touch edge (`down=true/false`) scaled into the `800x480` HUD plane.
    pub fn on_touch(
        &mut self,
        down: bool,
        x: u32,
        y: u32,
        max_x: u32,
        max_y: u32,
        now: Instant,
    ) -> (bool, Option<HudAction>) {
        self.tick_timers(now);
        let (px, py) = scale_hud_coords(x, y, max_x, max_y);
        let hit = self.hit_test(px, py);

        if down {
            let changed = self.pressed != hit;
            self.pressed = hit;
            return (changed, None);
        }

        let prev_pressed = self.pressed.take();
        if prev_pressed != hit || hit.is_none() {
            let disarmed = self.restart_armed_until.take().is_some();
            return (prev_pressed.is_some() || disarmed, None);
        }

        let target = hit.unwrap();
        if target != HitTarget::CardRestart {
            self.restart_armed_until = None;
        }

        match target {
            HitTarget::ToggleWifi => {
                self.qr_mode = QrMode::Wifi;
                (true, Some(HudAction::SwitchQr(QrMode::Wifi)))
            }
            HitTarget::ToggleWebUi => {
                self.qr_mode = QrMode::WebUi;
                (true, Some(HudAction::SwitchQr(QrMode::WebUi)))
            }
            HitTarget::CardYoutube => {
                self.page = HudPage::Youtube;
                self.youtube_view = YoutubeView::Browse;
                self.overlay_until = None;
                self.yt_launch_grace_until = None;
                self.yt_loading_preview = None;
                (true, Some(HudAction::OpenYoutube))
            }
            HitTarget::CardDisplay => (true, Some(HudAction::CycleDisplayPreset)),
            HitTarget::CardHealth => {
                self.page = HudPage::Diagnostics;
                (true, Some(HudAction::OpenDiagnostics))
            }
            HitTarget::CardRestart => {
                if self.restart_armed_until.is_some_and(|until| now < until) {
                    self.restart_armed_until = None;
                    self.set_feedback("Restarting bridge...", now);
                    (true, Some(HudAction::RestartBridge))
                } else {
                    self.restart_armed_until = Some(now + RESTART_CONFIRM_WINDOW);
                    (true, None)
                }
            }
            HitTarget::CarStage => {
                self.car_rev_until = Some(now + Duration::from_secs(4));
                (true, None)
            }
            HitTarget::DiagSaveSnapshot => (true, Some(HudAction::SaveSnapshot)),
            HitTarget::DiagDone => {
                self.page = HudPage::Main;
                (true, Some(HudAction::CloseDiagnostics))
            }
            HitTarget::DiagToggleWifiBand => (true, Some(HudAction::ToggleWifiBand)),
            HitTarget::DiagRetryBtPan | HitTarget::YtRetryNet => {
                (true, Some(HudAction::RetryBtPan))
            }
            HitTarget::DiagUpdateYoutube => (true, Some(HudAction::UpdateYoutubeEngine)),
            HitTarget::AaReturnBubble => {
                self.page = HudPage::Main;
                self.overlay_until = None;
                self.yt_launch_grace_until = None;
                self.yt_loading_preview = None;
                (true, Some(HudAction::ReturnToAndroidAuto))
            }
            HitTarget::YtBackHome => {
                self.page = HudPage::Main;
                self.overlay_until = None;
                self.yt_launch_grace_until = None;
                self.yt_loading_preview = None;
                (true, Some(HudAction::OpenHome))
            }
            HitTarget::YtSearchBar => {
                self.youtube_view = YoutubeView::Keyboard;
                (true, None)
            }
            HitTarget::YtOpenPlayer => {
                self.youtube_view = YoutubeView::Loading;
                self.overlay_until = None;
                self.yt_launch_grace_until = Some(now + YT_LAUNCH_GRACE);
                self.yt_loading_preview = None;
                (true, Some(HudAction::YoutubeEnterFullscreen))
            }
            HitTarget::YtQuality => (true, Some(HudAction::YoutubeCycleQuality)),
            HitTarget::YtChip(idx) => {
                if let Some(&(_, query)) = YT_CHIPS.get(idx as usize) {
                    self.yt_page = 0;
                    self.yt_query_input = query.to_string();
                    (true, Some(HudAction::YoutubeSearch(query.to_string())))
                } else {
                    (false, None)
                }
            }
            HitTarget::YtCard(slot) => {
                let idx = self.yt_page.saturating_mul(YT_PAGE_SIZE) + slot as usize;
                self.youtube_view = YoutubeView::Loading;
                self.overlay_until = None;
                self.yt_launch_grace_until = Some(now + YT_LAUNCH_GRACE);
                self.yt_loading_preview = None;
                (true, Some(HudAction::YoutubePlayIndex(idx)))
            }
            HitTarget::YtLoadingCancel => {
                self.youtube_view = YoutubeView::Browse;
                self.overlay_until = None;
                self.yt_launch_grace_until = None;
                self.yt_loading_preview = None;
                (true, Some(HudAction::YoutubeStop))
            }
            HitTarget::YtPrevPage => {
                self.yt_page = self.yt_page.saturating_sub(1);
                (true, None)
            }
            HitTarget::YtNextPage => {
                let max_page = self.yt_total_results.saturating_sub(1) / YT_PAGE_SIZE;
                if self.yt_page < max_page {
                    self.yt_page += 1;
                }
                (true, None)
            }
            HitTarget::KbKey(ch) => {
                if self.yt_query_input.chars().count() < 64 {
                    self.yt_query_input.push(ch);
                }
                self.kb_shift = false;
                (true, None)
            }
            HitTarget::KbSpace => {
                if !self.yt_query_input.is_empty() && !self.yt_query_input.ends_with(' ') {
                    self.yt_query_input.push(' ');
                }
                (true, None)
            }
            HitTarget::KbBackspace => {
                self.yt_query_input.pop();
                (true, None)
            }
            HitTarget::KbClear => {
                self.yt_query_input.clear();
                (true, None)
            }
            HitTarget::KbShift => {
                self.kb_shift = !self.kb_shift;
                (true, None)
            }
            HitTarget::KbLang => {
                self.kb_lang = match self.kb_lang {
                    KeyboardLang::Thai => KeyboardLang::English,
                    KeyboardLang::English => KeyboardLang::Thai,
                };
                self.kb_shift = false;
                (true, None)
            }
            HitTarget::KbCancel => {
                self.youtube_view = YoutubeView::Browse;
                self.kb_shift = false;
                (true, None)
            }
            HitTarget::KbGo => {
                let q = self.yt_query_input.trim().to_string();
                if q.is_empty() {
                    self.set_feedback("กรุณาพิมพ์คำค้นหาก่อน", now);
                    (true, None)
                } else {
                    self.youtube_view = YoutubeView::Browse;
                    self.kb_shift = false;
                    self.yt_page = 0;
                    (true, Some(HudAction::YoutubeSearch(q)))
                }
            }
            HitTarget::OvPlayPause => {
                self.overlay_until = Some(now + YT_OVERLAY_DURATION);
                (true, Some(HudAction::YoutubePlayPause))
            }
            HitTarget::OvSeekBack => {
                self.overlay_until = Some(now + YT_OVERLAY_DURATION);
                (true, Some(HudAction::YoutubeSeekRel(-15_000)))
            }
            HitTarget::OvSeekFwd => {
                self.overlay_until = Some(now + YT_OVERLAY_DURATION);
                (true, Some(HudAction::YoutubeSeekRel(15_000)))
            }
            HitTarget::OvQuality => {
                self.overlay_until = Some(now + YT_OVERLAY_DURATION);
                (true, Some(HudAction::YoutubeCycleQuality))
            }
            HitTarget::OvSearch => {
                self.youtube_view = YoutubeView::Browse;
                self.overlay_until = None;
                self.yt_launch_grace_until = None;
                (true, Some(HudAction::YoutubeHoldOverlay))
            }
            HitTarget::OvFullscreen => {
                self.youtube_view = YoutubeView::Loading;
                self.overlay_until = None;
                self.yt_launch_grace_until = Some(now + YT_LAUNCH_GRACE);
                (true, Some(HudAction::YoutubeEnterFullscreen))
            }
            HitTarget::OvStop => {
                self.youtube_view = YoutubeView::Browse;
                self.overlay_until = None;
                self.yt_launch_grace_until = None;
                self.yt_loading_preview = None;
                (true, Some(HudAction::YoutubeStop))
            }
            HitTarget::OvHome => {
                self.page = HudPage::Main;
                self.overlay_until = None;
                self.yt_launch_grace_until = None;
                self.yt_loading_preview = None;
                (true, Some(HudAction::YoutubeHoldOverlay))
            }
        }
    }

    pub fn restart_countdown_secs(&self, now: Instant) -> Option<u64> {
        self.restart_armed_until
            .filter(|&u| now < u)
            .map(|u| (u - now).as_secs().saturating_add(1).min(5))
    }
}

pub fn scale_hud_coords(x: u32, y: u32, max_x: u32, max_y: u32) -> (i32, i32) {
    let sx = if max_x > 1 {
        ((u64::from(x.min(max_x)) * (HUD_W as u64 - 1)) + u64::from(max_x) / 2) / u64::from(max_x)
    } else {
        u64::from(x)
    };
    let sy = if max_y > 1 {
        ((u64::from(y.min(max_y)) * (HUD_H as u64 - 1)) + u64::from(max_y) / 2) / u64::from(max_y)
    } else {
        u64::from(y)
    };
    (
        (sx as i32).clamp(0, HUD_W as i32 - 1),
        (sy as i32).clamp(0, HUD_H as i32 - 1),
    )
}

/// Parse `ssid=` and `wpa_passphrase=` from `/run/cp2aa/hostapd-wlan0.conf`, falling back to the
/// baked-in default credentials when the AP config file is absent (e.g. unit tests / host runs).
pub fn read_hostapd_wifi(path: &Path) -> (String, String) {
    let mut ssid = "OPi-CP2AA".to_string();
    let mut pass = "88888888".to_string();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (ssid, pass);
    };
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "ssid" if !v.trim().is_empty() => ssid = v.trim().to_string(),
                "wpa_passphrase" if !v.trim().is_empty() => pass = v.trim().to_string(),
                _ => {}
            }
        }
    }
    (ssid, pass)
}

fn escape_wifi_qr_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | ';' | ',' | ':' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn format_wifi_qr(ssid: &str, password: &str) -> String {
    format!(
        "WIFI:T:WPA;S:{};P:{};;",
        escape_wifi_qr_field(ssid),
        escape_wifi_qr_field(password)
    )
}

pub fn read_loadavg_1m() -> Option<f32> {
    let raw = std::fs::read_to_string("/proc/loadavg").ok()?;
    raw.split_whitespace().next()?.parse::<f32>().ok()
}

pub fn cycle_display_preset(
    w: u32,
    h: u32,
    fps: u32,
    dpi: u32,
    margin_h: u32,
) -> (u32, u32, u32, u32, u32) {
    let idx = DISPLAY_PRESETS
        .iter()
        .position(|&(pw, ph, pf, pd, pm)| {
            pw == w && ph == h && pf == fps && pd == dpi && pm == margin_h
        })
        .map(|i| (i + 1) % DISPLAY_PRESETS.len())
        .unwrap_or(0);
    DISPLAY_PRESETS[idx]
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    bg: [u8; 3],
    header_bg: [u8; 3],
    card_bg: [u8; 3],
    card_pressed: [u8; 3],
    card_border: [u8; 3],
    pill_bg: [u8; 3],
    text_primary: [u8; 3],
    text_secondary: [u8; 3],
    text_muted: [u8; 3],
    accent: [u8; 3],
    accent_soft: [u8; 3],
    ok: [u8; 3],
    warn: [u8; 3],
    danger: [u8; 3],
    danger_bg: [u8; 3],
}

// Tesla OS / XPeng XOS obsidian-graphite night palette (pure OLED black canvas,
// matte graphite cards, hairline borders, restrained automotive telemetry accents).
const NIGHT_PALETTE: Palette = Palette {
    bg: [0, 0, 0],
    header_bg: [12, 13, 16],
    card_bg: [18, 19, 23],
    card_pressed: [32, 34, 40],
    card_border: [36, 38, 46],
    pill_bg: [26, 28, 33],
    text_primary: [245, 245, 247],
    text_secondary: [154, 159, 168],
    text_muted: [104, 110, 120],
    accent: [62, 132, 245],
    accent_soft: [24, 30, 42],
    ok: [48, 209, 88],
    warn: [255, 159, 10],
    danger: [255, 69, 58],
    danger_bg: [44, 18, 20],
};

// Tesla OS / XPeng XOS ceramic daylight palette (borderless floating surfaces).
const DAY_PALETTE: Palette = Palette {
    bg: [242, 243, 245],
    header_bg: [255, 255, 255],
    card_bg: [255, 255, 255],
    card_pressed: [232, 234, 238],
    card_border: [224, 226, 232],
    pill_bg: [236, 238, 242],
    text_primary: [17, 18, 21],
    text_secondary: [92, 97, 106],
    text_muted: [138, 143, 153],
    accent: [34, 98, 224],
    accent_soft: [232, 238, 250],
    ok: [22, 163, 74],
    warn: [217, 119, 6],
    danger: [220, 38, 38],
    danger_bg: [254, 226, 226],
};

struct HudFonts {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
    thai_regular: FontRef<'static>,
    thai_bold: FontRef<'static>,
}

#[derive(Clone, Copy)]
pub(crate) struct FontPair<'a> {
    pub primary: &'a FontRef<'static>,
    pub fallback: &'a FontRef<'static>,
}

impl HudFonts {
    fn regular(&self) -> FontPair<'_> {
        FontPair {
            primary: &self.regular,
            fallback: &self.thai_regular,
        }
    }

    fn bold(&self) -> FontPair<'_> {
        FontPair {
            primary: &self.bold,
            fallback: &self.thai_bold,
        }
    }
}

struct QrCache {
    mode: QrMode,
    payload: String,
    modules: usize,
    dark: Vec<bool>,
}

fn build_qr_cache(mode: QrMode, payload: &str) -> Option<QrCache> {
    let code = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M).ok()?;
    let modules = code.width();
    let mut dark = Vec::with_capacity(modules * modules);
    for my in 0..modules {
        for mx in 0..modules {
            dark.push(code[(mx, my)] == qrcode::Color::Dark);
        }
    }
    Some(QrCache {
        mode,
        payload: payload.to_string(),
        modules,
        dark,
    })
}

pub struct HudRenderer {
    fonts: HudFonts,
    cached_qr: Option<QrCache>,
    mg3_hero: Option<(u32, u32, Vec<u8>)>,
    mg3_hero_day: Option<(u32, u32, Vec<u8>)>,
    mg3_spin_night: Vec<(u32, u32, Vec<u8>)>,
    mg3_spin_day: Vec<(u32, u32, Vec<u8>)>,
    started: Instant,
    pub rgb: Vec<u8>,
}

fn decode_jpeg_rgb(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut dec = zune_jpeg::JpegDecoder::new(bytes);
    let pixels = dec.decode().ok()?;
    let info = dec.info()?;
    Some((u32::from(info.width), u32::from(info.height), pixels))
}

impl HudRenderer {
    pub fn new() -> Result<Self> {
        let regular = FontRef::try_from_slice(ROBOTO_REGULAR)
            .map_err(|e| anyhow!("invalid Roboto-Regular font: {e}"))?;
        let bold = FontRef::try_from_slice(ROBOTO_BOLD)
            .map_err(|e| anyhow!("invalid Roboto-Bold font: {e}"))?;
        let thai_regular = FontRef::try_from_slice(NOTO_THAI_REGULAR)
            .map_err(|e| anyhow!("invalid NotoSansThai-Regular font: {e}"))?;
        let thai_bold = FontRef::try_from_slice(NOTO_THAI_BOLD)
            .map_err(|e| anyhow!("invalid NotoSansThai-Bold font: {e}"))?;
        Ok(Self {
            fonts: HudFonts {
                regular,
                bold,
                thai_regular,
                thai_bold,
            },
            cached_qr: None,
            mg3_hero: decode_jpeg_rgb(MG3_HERO_JPEG),
            mg3_hero_day: decode_jpeg_rgb(MG3_HERO_DAY_JPEG),
            mg3_spin_night: MG3_SPIN_NIGHT_JPEGS
                .iter()
                .filter_map(|b| decode_jpeg_rgb(b))
                .collect(),
            mg3_spin_day: MG3_SPIN_DAY_JPEGS
                .iter()
                .filter_map(|b| decode_jpeg_rgb(b))
                .collect(),
            started: Instant::now(),
            rgb: vec![0u8; HUD_W * HUD_H * 3],
        })
    }

    pub fn render(&mut self, snap: &HudSnapshot, ui: &HudUiState, now: Instant) -> &[u8] {
        let pal = if ui.night_mode {
            &NIGHT_PALETTE
        } else {
            &DAY_PALETTE
        };

        let show_qr = matches!(ui.page, HudPage::Main | HudPage::Diagnostics);
        if show_qr {
            let qr_payload = match ui.qr_mode {
                QrMode::Wifi => format_wifi_qr(&snap.ssid, &snap.password),
                QrMode::WebUi => snap.webui_url.clone(),
            };
            let hit = self
                .cached_qr
                .as_ref()
                .is_some_and(|c| c.mode == ui.qr_mode && c.payload == qr_payload);
            if !hit {
                self.cached_qr = build_qr_cache(ui.qr_mode, &qr_payload);
            }
        }

        let fonts = &self.fonts;
        let regular = fonts.regular();
        let bold = fonts.bold();
        let qr_slice = self
            .cached_qr
            .as_ref()
            .map(|c| (c.modules, c.dark.as_slice()));
        let base_bg = if ui.page == HudPage::Youtube {
            YT_BG
        } else {
            pal.bg
        };
        let mut canvas = Canvas::new(&mut self.rgb, HUD_W, HUD_H, base_bg);

        if ui.page == HudPage::Youtube {
            draw_youtube_page(fonts, &mut canvas, snap, ui, pal, now);
        } else {
            // 1. Top header bar (borderless floating bar)
            canvas.fill_rect(0, 0, HUD_W as i32, 48, pal.header_bg);

            canvas.fill_rounded_rect(20, 13, 22, 22, 6.0, pal.accent);
            canvas.draw_text_centered(bold, 14.0, 31, 29, [255, 255, 255], "C");
            canvas.draw_text(bold, 19.0, 50, 31, pal.text_primary, "CP2AA");
            canvas.draw_text(
                regular,
                13.0,
                116,
                30,
                pal.text_muted,
                concat!("v", env!("CARGO_PKG_VERSION")),
            );

            let (pill_label, pill_fill, pill_fg) = if let Some((msg, until)) = &ui.feedback {
                if now < *until {
                    (msg.as_str(), pal.accent, [255, 255, 255])
                } else {
                    status_badge(snap, pal)
                }
            } else {
                status_badge(snap, pal)
            };
            let pill_w = (measure_text(bold, 13.0, pill_label) + 28.0).clamp(120.0, 280.0) as i32;
            let pill_x = 185;
            canvas.fill_rounded_rect(pill_x, 10, pill_w, 28, 14.0, pill_fill);
            canvas.draw_text_centered(bold, 13.0, pill_x + pill_w / 2, 29, pill_fg, pill_label);

            let band_str = if snap.wifi_band.eq_ignore_ascii_case("5g") {
                "5G"
            } else {
                "2.4G"
            };
            let bt_str = if snap.bt_pan_connected {
                "BT PAN"
            } else if snap.bt_connected {
                "BT Linked"
            } else if snap.bt_ready {
                "BT Ready"
            } else {
                "BT Off"
            };
            let temp_str = snap
                .cpu_temp_c
                .map(|t| format!("{t:.1}°C"))
                .unwrap_or_else(|| "--°C".into());
            let uptime_str = format_uptime(snap.uptime_s);
            let right_info = format!(
                "{} ({})  ·  {}  ·  {}  ·  {}",
                snap.ssid, band_str, bt_str, temp_str, uptime_str
            );
            let right_w = measure_text(regular, 13.5, &right_info) as i32;
            canvas.draw_text(
                regular,
                13.5,
                (HUD_W as i32 - 20 - right_w).max(455),
                30,
                pal.text_secondary,
                &right_info,
            );

            // 2. Main content page
            draw_left_qr_card(fonts, &mut canvas, snap, ui, qr_slice, pal);
            if ui.page == HudPage::Main {
                let anim_t = now.saturating_duration_since(self.started).as_secs_f32();
                let revving = ui.car_rev_until.is_some_and(|u| now < u);
                let spin_pool = if ui.night_mode {
                    &self.mg3_spin_night
                } else {
                    &self.mg3_spin_day
                };
                let hero_src = if revving && !spin_pool.is_empty() {
                    let idx = ((anim_t * 10.0) as usize) % spin_pool.len();
                    Some(&spin_pool[idx])
                } else if ui.night_mode {
                    self.mg3_hero.as_ref()
                } else {
                    self.mg3_hero_day.as_ref().or(self.mg3_hero.as_ref())
                };
                let hero = hero_src.map(|(w, h, rgb)| (*w, *h, rgb.as_slice()));
                draw_main_cards(fonts, &mut canvas, snap, ui, pal, hero, anim_t, now);
            } else {
                draw_diagnostics_page(fonts, &mut canvas, snap, ui, pal);
                let hint = if snap.aa_state == "connecting" || snap.aa_state == "handshaking" {
                    "Android Auto handshake in progress — keep phone unlocked"
                } else {
                    "Enable BT Tethering for YouTube & Wireless Android Auto"
                };
                if snap.aa_session_connected {
                    canvas.draw_text(regular, 13.0, 24, 458, pal.text_muted, hint);
                } else {
                    canvas.draw_text_centered(
                        regular,
                        13.5,
                        (HUD_W / 2) as i32,
                        462,
                        pal.text_muted,
                        hint,
                    );
                }
            }
        }

        // 3. Floating translucent [ < Android Auto ] return bubble whenever AA session is live
        if snap.aa_session_connected {
            draw_aa_return_bubble(
                fonts,
                &mut canvas,
                ui.pressed == Some(HitTarget::AaReturnBubble),
                pal,
            );
        }

        &self.rgb
    }
}

fn draw_left_qr_card(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    qr_cached: Option<(usize, &[bool])>,
    pal: &Palette,
) {
    let regular = fonts.regular();
    let bold = fonts.bold();
    let left_card = Rect {
        x: 18,
        y: 62,
        w: 170,
        h: 300,
    };
    canvas.fill_rounded_rect(
        left_card.x,
        left_card.y,
        left_card.w,
        left_card.h,
        16.0,
        pal.card_bg,
    );

    // Segmented toggle [ Wi-Fi | Web UI ] (Tesla pure-white / obsidian active pill)
    canvas.fill_rounded_rect(28, 74, 150, 30, 9.0, pal.pill_bg);
    let (seg_bg, seg_fg) = if ui.night_mode {
        ([245, 245, 247], [11, 12, 14])
    } else {
        ([20, 21, 25], [255, 255, 255])
    };
    match ui.qr_mode {
        QrMode::Wifi => {
            canvas.fill_rounded_rect(
                RECT_TOGGLE_WIFI.x + 2,
                RECT_TOGGLE_WIFI.y + 2,
                RECT_TOGGLE_WIFI.w - 4,
                RECT_TOGGLE_WIFI.h - 4,
                7.0,
                seg_bg,
            );
            canvas.draw_text_centered(bold, 12.0, 66, 93, seg_fg, "Wi-Fi");
            canvas.draw_text_centered(bold, 12.0, 140, 93, pal.text_secondary, "Web UI");
        }
        QrMode::WebUi => {
            canvas.fill_rounded_rect(
                RECT_TOGGLE_WEB.x + 2,
                RECT_TOGGLE_WEB.y + 2,
                RECT_TOGGLE_WEB.w - 4,
                RECT_TOGGLE_WEB.h - 4,
                7.0,
                seg_bg,
            );
            canvas.draw_text_centered(bold, 12.0, 66, 93, pal.text_secondary, "Wi-Fi");
            canvas.draw_text_centered(bold, 12.0, 140, 93, seg_fg, "Web UI");
        }
    }

    if let Some((modules, dark)) = qr_cached {
        canvas.draw_qr_modules(40, 118, 126, modules, dark);
    } else {
        let qr_payload = match ui.qr_mode {
            QrMode::Wifi => format_wifi_qr(&snap.ssid, &snap.password),
            QrMode::WebUi => snap.webui_url.clone(),
        };
        canvas.draw_qr_box(40, 118, 126, &qr_payload);
    }

    match ui.qr_mode {
        QrMode::Wifi => {
            canvas.draw_text_centered(
                bold,
                14.0,
                103,
                272,
                pal.text_primary,
                &truncate_chars(&snap.ssid, 16),
            );
            canvas.draw_text_centered(
                regular,
                12.5,
                103,
                294,
                pal.text_secondary,
                &truncate_chars(&snap.password, 16),
            );
            canvas.draw_text_centered(regular, 11.5, 103, 338, pal.text_muted, "Scan to connect");
        }
        QrMode::WebUi => {
            canvas.draw_text_centered(bold, 14.0, 103, 272, pal.text_primary, "Web Remote");
            canvas.draw_text_centered(
                bold,
                12.0,
                103,
                294,
                pal.accent,
                &truncate_chars(&snap.webui_url.replace("http://", ""), 18),
            );
            canvas.draw_text_centered(regular, 11.5, 103, 338, pal.text_muted, "Remote & Logs");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_center_vehicle_stage(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    pal: &Palette,
    hero: Option<(u32, u32, &[u8])>,
    anim_t: f32,
    now: Instant,
) {
    let regular = fonts.regular();
    let bold = fonts.bold();
    let stage_clip = Rect {
        x: 200,
        y: 56,
        w: 400,
        h: 262,
    };
    let festival = ui.festival_override.resolve();
    let revving = ui.car_rev_until.is_some_and(|u| now < u);

    // 1. Background festival ambiance (behind the MG3)
    match festival {
        FestivalTheme::NewYear => draw_newyear_fireworks(canvas, stage_clip, anim_t, ui.night_mode),
        FestivalTheme::LoyKrathong => {
            draw_loy_krathong_lanterns(canvas, stage_clip, anim_t, ui.night_mode)
        }
        FestivalTheme::Halloween => {
            draw_halloween_backdrop(canvas, stage_clip, anim_t, ui.night_mode)
        }
        _ => {}
    }

    // 2. Frameless 2019 MG3 Arctic White / Gloss Black Roof
    if let Some((w, h, rgb)) = hero {
        canvas.blit_rgb_rounded(
            Rect {
                x: 204,
                y: 90,
                w: 392,
                h: 220,
            },
            0.0,
            w,
            h,
            rgb,
        );
    }

    // 3. Living Headlights (Night: glowing xenon beams; Tap car: Nano Banana headlights + boost!)
    draw_mg3_headlights(canvas, stage_clip, ui.night_mode, revving, anim_t);

    // 4. Foreground festival elements (Santa hat, fairy lights, snow, droplets, confetti, bats)
    match festival {
        FestivalTheme::Christmas => {
            draw_christmas_fairy_lights(canvas, stage_clip, anim_t, ui.night_mode);
            draw_santa_hat_on_mg3(canvas, stage_clip, anim_t);
            draw_falling_snow(canvas, stage_clip, anim_t, ui.night_mode);
        }
        FestivalTheme::NewYear => draw_newyear_confetti(canvas, stage_clip, anim_t),
        FestivalTheme::Songkran => {
            draw_songkran_droplets(canvas, stage_clip, anim_t, ui.night_mode)
        }
        FestivalTheme::Halloween => draw_halloween_bats(canvas, stage_clip, anim_t),
        FestivalTheme::Clean | FestivalTheme::Auto => {
            draw_ambient_studio_motes(canvas, stage_clip, anim_t, ui.night_mode);
        }
        FestivalTheme::LoyKrathong => {}
    }

    // 5. Minimal vehicle caption (no frame)
    let caption = match festival {
        FestivalTheme::Christmas => "MG 3  ·  2019  ·  MERRY CHRISTMAS",
        FestivalTheme::NewYear => "MG 3  ·  2019  ·  HAPPY NEW YEAR",
        FestivalTheme::Songkran => "MG 3  ·  2019  ·  HAPPY SONGKRAN",
        FestivalTheme::LoyKrathong => "MG 3  ·  2019  ·  LOY KRATHONG",
        FestivalTheme::Halloween => "MG 3  ·  2019  ·  HAPPY HALLOWEEN",
        FestivalTheme::Clean | FestivalTheme::Auto => "MG 3  ·  2019  ·  ARCTIC WHITE",
    };
    canvas.draw_text_centered(bold, 10.5, 400, 68, pal.text_muted, caption);

    // 6. Borderless floating status pill below the car
    let pill = Rect {
        x: 280,
        y: 326,
        w: 240,
        h: 28,
    };
    canvas.fill_rounded_rect(
        pill.x,
        pill.y,
        pill.w,
        pill.h,
        14.0,
        if ui.night_mode {
            [18, 19, 23]
        } else {
            [255, 255, 255]
        },
    );
    let dot_col = if snap.aa_session_connected || snap.bt_connected {
        pal.ok
    } else if snap.aa_state == "connecting" || snap.aa_state == "handshaking" {
        pal.warn
    } else {
        pal.accent
    };
    canvas.fill_rounded_rect(pill.x + 14, pill.y + 11, 6, 6, 3.0, dot_col);
    let pill_txt = if snap.aa_session_connected {
        "Android Auto Active".to_string()
    } else if snap.bt_connected {
        "Bluetooth Linked · Ready".to_string()
    } else if snap.bt_ready {
        "Ready · Wireless AA".to_string()
    } else {
        "CarPlay Link Active".to_string()
    };
    canvas.draw_text_centered(regular, 12.0, 406, 344, pal.text_primary, &pill_txt);
}

#[inline]
fn hash01(seed: u32) -> f32 {
    let mut x = seed.wrapping_mul(0x9E37_79B9);
    x ^= x >> 16;
    x = x.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 13;
    (x & 0x00FF_FFFF) as f32 / 16_777_216.0
}

fn draw_mg3_headlights(
    canvas: &mut Canvas<'_>,
    clip: Rect,
    night_mode: bool,
    boosted: bool,
    t: f32,
) {
    // 2019 MG3 projector lens coordinates (when blitted at x=204, y=90, w=392, h=220)
    let right_lens = (368.0_f32, 206.0_f32); // closer headlight
    let left_lens = (238.0_f32, 202.0_f32); // far-side headlight

    if !night_mode && !boosted {
        // Subtle crisp white LED DRL signature in daytime
        canvas.fill_radial_glow(
            right_lens.0,
            right_lens.1,
            10.0,
            [255, 255, 255],
            0.28,
            clip,
        );
        canvas.fill_radial_glow(left_lens.0, left_lens.1, 8.0, [255, 255, 255], 0.22, clip);
        return;
    }

    // Gentle living breathing shimmer (brighter high-beam xenon boost when car is tapped!)
    let boost_mul = if boosted { 1.38 } else { 1.0 };
    let pulse = (0.90 + 0.10 * (t * 1.5).sin()) * boost_mul;

    // Volumetric xenon headlight cones projecting forward-left along (-0.91, +0.41)
    let dir_x = -0.91_f32;
    let dir_y = 0.41_f32;
    for &(ox, oy, max_len, spread, strength) in &[
        (
            right_lens.0,
            right_lens.1,
            175.0_f32,
            0.34_f32,
            0.46_f32 * pulse,
        ),
        (
            left_lens.0,
            left_lens.1,
            115.0_f32,
            0.36_f32,
            0.36_f32 * pulse,
        ),
    ] {
        let min_x = ((ox - max_len) as i32).max(clip.x);
        let max_x = ((ox + 12.0) as i32).min(clip.x + clip.w - 1);
        let min_y = ((oy - 24.0) as i32).max(clip.y);
        let max_y = ((oy + max_len * 0.72) as i32).min(clip.y + clip.h - 1);
        for py in min_y..=max_y {
            let dy = py as f32 - oy;
            for px in min_x..=max_x {
                let dx = px as f32 - ox;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist < 2.0 || dist > max_len {
                    continue;
                }
                let along = (dx * dir_x + dy * dir_y) / dist;
                if along <= 0.72 {
                    continue;
                }
                let ang = (1.0 - along) / spread;
                if ang >= 1.0 {
                    continue;
                }
                let angular_falloff = (1.0 - ang).powi(2);
                let dist_falloff = (1.0 - dist / max_len).powf(1.55);
                let v = strength * angular_falloff * dist_falloff;
                if v > 0.008 {
                    let col = if ang < 0.35 {
                        [255, 250, 232] // warm xenon core
                    } else {
                        [198, 224, 255] // crisp LED ice edge
                    };
                    canvas.add_px(px, py, col, v);
                }
            }
        }
    }

    // Bright LED projector bloom & DRL boomerang signature
    canvas.fill_radial_glow(
        right_lens.0,
        right_lens.1,
        24.0,
        [215, 234, 255],
        0.55 * pulse,
        clip,
    );
    canvas.fill_radial_glow(
        right_lens.0,
        right_lens.1,
        9.0,
        [255, 253, 242],
        0.92 * pulse,
        clip,
    );
    canvas.fill_radial_glow(
        left_lens.0,
        left_lens.1,
        18.0,
        [215, 234, 255],
        0.48 * pulse,
        clip,
    );
    canvas.fill_radial_glow(
        left_lens.0,
        left_lens.1,
        7.0,
        [255, 253, 242],
        0.85 * pulse,
        clip,
    );

    // Subtle LED DRL eyebrow sweep on closer headlight
    canvas.draw_line_alpha_clipped(
        332.0,
        214.0,
        368.0,
        213.0,
        1.8,
        [232, 244, 255],
        0.75 * pulse,
        clip,
    );
    canvas.draw_line_alpha_clipped(
        368.0,
        213.0,
        391.0,
        193.0,
        1.6,
        [232, 244, 255],
        0.65 * pulse,
        clip,
    );

    // Soft light reflection pool on the dark studio floor ahead of the bumper
    canvas.fill_radial_glow(244.0, 282.0, 56.0, [210, 228, 255], 0.16 * pulse, clip);
}

fn draw_christmas_fairy_lights(canvas: &mut Canvas<'_>, clip: Rect, t: f32, night_mode: bool) {
    // Graceful catenary wire across top of stage (x=206..594, y=74..86)
    let wire_col = if night_mode {
        [52, 56, 66]
    } else {
        [156, 162, 174]
    };
    let steps = 28;
    let mut prev = (206.0_f32, 74.0_f32);
    for i in 1..=steps {
        let u = i as f32 / steps as f32;
        let x = 206.0 + u * 388.0;
        let sag = (u * std::f32::consts::PI).sin() * 11.0;
        let y = 74.0 + sag;
        canvas.draw_line_alpha_clipped(prev.0, prev.1, x, y, 1.1, wire_col, 0.75, clip);
        prev = (x, y);
    }

    let palette: [[u8; 3]; 4] = [
        [255, 206, 84],  // warm gold
        [255, 74, 74],   // crimson red
        [56, 224, 134],  // emerald
        [116, 202, 255], // ice blue
    ];
    let bulbs = 13usize;
    for i in 0..bulbs {
        let u = (i as f32 + 0.5) / bulbs as f32;
        let bx = 206.0 + u * 388.0;
        let by = 74.0 + (u * std::f32::consts::PI).sin() * 11.0 + 3.0;
        let col = palette[i % palette.len()];
        let twinkle = 0.45 + 0.55 * (0.5 + 0.5 * (t * 2.8 + i as f32 * 1.35).sin());
        if night_mode {
            canvas.fill_radial_glow(bx, by, 13.0, col, 0.52 * twinkle, clip);
        } else {
            canvas.fill_circle_alpha(bx, by, 5.5, col, 0.22 * twinkle, clip);
        }
        canvas.fill_circle_alpha(bx, by, 2.6, col, 0.95, clip);
        canvas.fill_circle_alpha(
            bx - 0.6,
            by - 0.6,
            1.0,
            [255, 255, 255],
            0.85 * twinkle,
            clip,
        );
    }
}

fn draw_santa_hat_on_mg3(canvas: &mut Canvas<'_>, clip: Rect, t: f32) {
    // Perched cleanly on the 2019 MG3's black roof (x=388..466, y=84..122)
    let bob = (t * 2.4).sin() * 2.2;
    let tip = (464.0_f32, 96.0 + bob);

    // Subtle tight contact shadow directly under the fur brim along the roofline
    canvas.fill_rounded_rect_alpha(
        Rect {
            x: 390,
            y: 117,
            w: 60,
            h: 5,
        },
        2.5,
        [0, 0, 0],
        0.34,
    );

    // Main crimson velvet cone (left lit side + right shaded tail)
    canvas.fill_triangle_clipped(
        (392.0, 115.0),
        (446.0, 113.0),
        (423.0, 85.0),
        [218, 28, 38],
        1.0,
        clip,
    );
    // Warm highlight on left slope of hat
    canvas.fill_triangle_clipped(
        (394.0, 115.0),
        (418.0, 114.0),
        (422.0, 86.0),
        [242, 54, 62],
        0.75,
        clip,
    );
    // Flopping right tip curving toward pom-pom
    canvas.fill_triangle_clipped((422.0, 85.0), (442.0, 104.0), tip, [182, 20, 30], 1.0, clip);
    canvas.fill_circle_alpha(424.0, 88.0, 5.0, [224, 34, 44], 1.0, clip);

    // Fluffy white fur brim hugging the MG3 roofline
    let brim_puffs: [(f32, f32, f32); 7] = [
        (392.0, 116.0, 5.2),
        (401.0, 115.0, 5.8),
        (411.0, 114.5, 6.0),
        (421.0, 114.0, 6.0),
        (431.0, 114.0, 5.8),
        (440.0, 114.5, 5.5),
        (448.0, 115.0, 5.0),
    ];
    for &(px, py, r) in &brim_puffs {
        canvas.fill_circle_alpha(px, py + 1.2, r, [212, 218, 228], 0.95, clip);
        canvas.fill_circle_alpha(px, py - 0.3, r * 0.92, [248, 250, 253], 1.0, clip);
    }

    // Soft white bobbing pom-pom at hat tip
    canvas.fill_circle_alpha(tip.0, tip.1 + 1.0, 6.6, [212, 218, 228], 0.95, clip);
    canvas.fill_circle_alpha(tip.0 - 0.5, tip.1 - 0.5, 5.8, [252, 253, 255], 1.0, clip);
}

fn draw_falling_snow(canvas: &mut Canvas<'_>, clip: Rect, t: f32, night_mode: bool) {
    let flake_col = if night_mode {
        [240, 246, 255]
    } else {
        [168, 188, 214] // cool winter-blue tint so snow stays visible on ceramic Day bg
    };
    let h = (clip.h - 14) as f32;
    let w = clip.w as f32;
    for i in 0..36u32 {
        let sx = hash01(i * 17 + 3);
        let sy = hash01(i * 31 + 7);
        let layer = i % 3; // 0 = far, 1 = mid, 2 = near bokeh
        let speed = match layer {
            0 => 14.0 + hash01(i * 13 + 1) * 8.0,
            1 => 22.0 + hash01(i * 13 + 1) * 10.0,
            _ => 32.0 + hash01(i * 13 + 1) * 12.0,
        };
        let y_rel = (sy * h + t * speed) % h;
        let py = clip.y as f32 + 12.0 + y_rel;
        let sway = (t * (1.1 + 0.3 * layer as f32) + sx * 12.0).sin() * (5.0 + 3.0 * layer as f32);
        let px = clip.x as f32 + ((sx * w + sway).rem_euclid(w));

        let edge_fade = (y_rel / 22.0).min(1.0) * ((h - y_rel) / 26.0).min(1.0);
        let (rad, alpha) = match layer {
            0 => (1.1, 0.42 * edge_fade),
            1 => (1.7, 0.68 * edge_fade),
            _ => (2.4, 0.82 * edge_fade),
        };
        canvas.fill_circle_alpha(px, py, rad, flake_col, alpha, clip);
    }
}

fn draw_newyear_fireworks(canvas: &mut Canvas<'_>, clip: Rect, t: f32, night_mode: bool) {
    let bursts: [(f32, f32, f32, [u8; 3]); 3] = [
        (256.0, 114.0, 0.0, [255, 214, 102]),  // champagne gold
        (536.0, 106.0, 1.15, [152, 214, 255]), // silver-ice
        (404.0, 94.0, 2.25, [255, 146, 178]),  // rose gold
    ];
    for &(cx, cy, phase, col) in &bursts {
        let cycle = (t + phase) % 3.2;
        if cycle > 2.2 {
            continue;
        }
        let prog = cycle / 2.2;
        let radius = 12.0 + prog * 46.0;
        let fade = (1.0 - prog).powf(1.4);
        if night_mode {
            canvas.fill_radial_glow(cx, cy, radius * 0.7, col, 0.25 * fade, clip);
        }
        for s in 0..14u32 {
            let ang = (s as f32 / 14.0) * std::f32::consts::TAU + phase;
            let px = cx + ang.cos() * radius;
            let py = cy + ang.sin() * radius + prog * prog * 14.0;
            if night_mode {
                canvas.fill_radial_glow(px, py, 5.0, col, 0.55 * fade, clip);
            }
            canvas.fill_circle_alpha(px, py, 1.8, col, 0.9 * fade, clip);
        }
    }
}

fn draw_newyear_confetti(canvas: &mut Canvas<'_>, clip: Rect, t: f32) {
    let cols: [[u8; 3]; 4] = [
        [255, 212, 92],
        [255, 112, 148],
        [114, 206, 255],
        [248, 248, 252],
    ];
    let h = (clip.h - 14) as f32;
    let w = clip.w as f32;
    for i in 0..24u32 {
        let sx = hash01(i * 23 + 5);
        let sy = hash01(i * 41 + 9);
        let y_rel = (sy * h + t * (18.0 + (i % 4) as f32 * 5.0)) % h;
        let py = clip.y as f32 + 12.0 + y_rel;
        let px = clip.x as f32 + ((sx * w + (t * 1.8 + sx * 10.0).sin() * 9.0).rem_euclid(w));
        let edge_fade = (y_rel / 20.0).min(1.0) * ((h - y_rel) / 24.0).min(1.0);
        canvas.fill_circle_alpha(
            px,
            py,
            1.7,
            cols[(i as usize) % cols.len()],
            0.78 * edge_fade,
            clip,
        );
    }
}

fn draw_songkran_droplets(canvas: &mut Canvas<'_>, clip: Rect, t: f32, night_mode: bool) {
    let drop_col = if night_mode {
        [120, 218, 255]
    } else {
        [38, 152, 232]
    };
    let h = (clip.h - 16) as f32;
    let w = clip.w as f32;
    for i in 0..28u32 {
        let sx = hash01(i * 19 + 11);
        let sy = hash01(i * 37 + 3);
        let speed = 34.0 + hash01(i * 7 + 2) * 24.0;
        let y_rel = (sy * h + t * speed) % h;
        let py = clip.y as f32 + 12.0 + y_rel;
        let px = clip.x as f32 + ((sx * w - t * 14.0).rem_euclid(w));
        let fade = (y_rel / 18.0).min(1.0) * ((h - y_rel) / 22.0).min(1.0);
        canvas.draw_line_alpha_clipped(
            px,
            py,
            px + 3.0,
            py - 6.0,
            1.4,
            drop_col,
            0.72 * fade,
            clip,
        );
        canvas.fill_circle_alpha(px, py, 1.6, [230, 248, 255], 0.8 * fade, clip);
    }
}

fn draw_loy_krathong_lanterns(canvas: &mut Canvas<'_>, clip: Rect, t: f32, night_mode: bool) {
    let h = (clip.h - 24) as f32;
    let w = clip.w as f32;
    for i in 0..9u32 {
        let sx = hash01(i * 29 + 4);
        let sy = hash01(i * 43 + 7);
        let speed = 10.0 + (i % 3) as f32 * 4.5;
        let y_rel = (sy * h + t * speed) % h;
        // Drift gently UPWARD
        let py = (clip.y + clip.h - 18) as f32 - y_rel;
        let px = clip.x as f32 + 24.0 + sx * (w - 48.0) + (t * 0.9 + i as f32).sin() * 8.0;
        let fade = (y_rel / 26.0).min(1.0) * ((h - y_rel) / 28.0).min(1.0);
        let glow = 0.85 + 0.15 * (t * 3.1 + i as f32 * 1.7).sin();
        if night_mode {
            canvas.fill_radial_glow(px, py, 16.0, [255, 168, 56], 0.42 * fade * glow, clip);
        }
        canvas.fill_circle_alpha(px, py - 1.5, 4.2, [255, 188, 78], 0.88 * fade, clip);
        canvas.fill_circle_alpha(px, py + 1.5, 2.2, [255, 240, 182], 0.95 * fade, clip);
    }
}

fn draw_halloween_backdrop(canvas: &mut Canvas<'_>, clip: Rect, t: f32, night_mode: bool) {
    if !night_mode {
        return;
    }
    let pulse = 0.85 + 0.15 * (t * 1.2).sin();
    canvas.fill_radial_glow(398.0, 140.0, 140.0, [118, 48, 178], 0.16 * pulse, clip);
    canvas.fill_radial_glow(400.0, 294.0, 120.0, [255, 128, 32], 0.14 * pulse, clip);
}

fn draw_halloween_bats(canvas: &mut Canvas<'_>, clip: Rect, t: f32) {
    let w = clip.w as f32;
    for i in 0..5u32 {
        let sy = 80.0 + hash01(i * 19 + 2) * 58.0;
        let speed = 26.0 + (i % 3) as f32 * 9.0;
        let px = clip.x as f32 + ((hash01(i * 31 + 1) * w + t * speed) % w);
        let py = sy + (t * 2.4 + i as f32 * 1.6).sin() * 6.0;
        let flap = (t * 11.0 + i as f32 * 2.1).sin() * 4.0;
        let col = [26, 20, 34];
        canvas.draw_line_alpha_clipped(px - 7.0, py - flap, px, py, 1.8, col, 0.88, clip);
        canvas.draw_line_alpha_clipped(px, py, px + 7.0, py - flap, 1.8, col, 0.88, clip);
    }
}

fn draw_ambient_studio_motes(canvas: &mut Canvas<'_>, clip: Rect, t: f32, night_mode: bool) {
    let col = if night_mode {
        [185, 206, 235]
    } else {
        [168, 176, 190]
    };
    let h = (clip.h - 20) as f32;
    let w = clip.w as f32;
    for i in 0..12u32 {
        let sx = hash01(i * 29 + 13);
        let sy = hash01(i * 47 + 5);
        let y_rel = (sy * h + t * 5.5) % h;
        let py = (clip.y + clip.h - 14) as f32 - y_rel;
        let px = clip.x as f32 + ((sx * w + (t * 0.7 + i as f32).sin() * 6.0).rem_euclid(w));
        let fade = (y_rel / 28.0).min(1.0) * ((h - y_rel) / 28.0).min(1.0);
        canvas.fill_circle_alpha(px, py, 1.2, col, 0.28 * fade, clip);
    }
}

fn draw_youtube_hero_card(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    pal: &Palette,
) {
    let regular = fonts.regular();
    let bold = fonts.bold();
    let pressed = ui.pressed == Some(HitTarget::CardYoutube);

    let card_bg = if pressed {
        pal.card_pressed
    } else {
        pal.card_bg
    };
    let border_color = if snap.yt_active {
        pal.ok
    } else {
        pal.card_border
    };
    canvas.fill_rounded_rect(
        RECT_CARD_YOUTUBE.x,
        RECT_CARD_YOUTUBE.y,
        RECT_CARD_YOUTUBE.w,
        RECT_CARD_YOUTUBE.h,
        16.0,
        card_bg,
    );
    if snap.yt_active {
        canvas.stroke_rounded_rect(
            RECT_CARD_YOUTUBE.x,
            RECT_CARD_YOUTUBE.y,
            RECT_CARD_YOUTUBE.w,
            RECT_CARD_YOUTUBE.h,
            16.0,
            1.5,
            border_color,
        );
    }

    // Top minimal emblem stage inside Right Wing (x=626..768, y=76..168)
    let stage = Rect {
        x: 626,
        y: 76,
        w: 142,
        h: 92,
    };
    let stage_bg = if ui.night_mode {
        [24, 26, 31]
    } else {
        [242, 243, 247]
    };
    canvas.fill_rounded_rect(stage.x, stage.y, stage.w, stage.h, 12.0, stage_bg);
    canvas.fill_rounded_rect(663, 98, 68, 48, 12.0, [229, 57, 53]);
    canvas.draw_play_triangle_aa(699, 122, 20.0, 16.0, [255, 255, 255]);

    canvas.draw_text_centered(bold, 18.0, 697, 202, pal.text_primary, "YouTube");
    let yt_sub1 = if snap.yt_active {
        truncate_chars(snap.yt_title.as_deref().unwrap_or("Now Playing"), 17)
    } else if snap.yt_online {
        truncate_chars(&snap.yt_net_source, 17)
    } else if snap.bt_pan_connected {
        "Checking Net…".into()
    } else {
        "Offline".into()
    };
    let yt_sub2 = if snap.yt_active {
        if snap.yt_playing {
            "Playing now"
        } else {
            "Paused"
        }
    } else if snap.yt_online {
        "Thai & EN Search"
    } else {
        "Enable BT Net"
    };
    canvas.draw_text_centered(
        regular,
        12.0,
        697,
        226,
        if snap.yt_active || snap.yt_online {
            pal.ok
        } else {
            pal.text_secondary
        },
        &yt_sub1,
    );
    canvas.draw_text_centered(regular, 11.5, 697, 248, pal.text_muted, yt_sub2);

    // Pure White / Obsidian Tesla CTA Pill (x=628..766, y=302..344)
    let cta = Rect {
        x: 628,
        y: 302,
        w: 138,
        h: 42,
    };
    let (cta_bg, cta_fg) = if ui.night_mode {
        ([245, 245, 247], [11, 12, 14])
    } else {
        ([20, 21, 25], [255, 255, 255])
    };
    canvas.fill_rounded_rect(cta.x, cta.y, cta.w, cta.h, 11.0, cta_bg);
    canvas.draw_play_triangle_aa(662, 323, 12.0, 9.0, cta_fg);
    let cta_label = if snap.yt_active { "Player" } else { "Watch" };
    canvas.draw_text(bold, 13.5, 678, 328, cta_fg, cta_label);
}

#[allow(clippy::too_many_arguments)]
fn draw_main_cards(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    pal: &Palette,
    hero: Option<(u32, u32, &[u8])>,
    anim_t: f32,
    now: Instant,
) {
    let regular = fonts.regular();
    let bold = fonts.bold();

    // 1. Center Vehicle Showcase: 2019 MG3 Arctic White / Gloss Black Roof + Living Effects
    draw_center_vehicle_stage(fonts, canvas, snap, ui, pal, hero, anim_t, now);

    // 2. Right Wing: Built-in YouTube Media Card
    draw_youtube_hero_card(fonts, canvas, snap, ui, pal);

    // 3. Bottom Cockpit Dock — Tile 1: Display Preset (x=18..262, y=384..460)
    draw_card_chrome(
        canvas,
        RECT_CARD_DISPLAY,
        ui.pressed == Some(HitTarget::CardDisplay),
        false,
        pal,
    );
    canvas.fill_rounded_rect(34, 401, 7, 7, 3.5, pal.accent);
    canvas.draw_text(bold, 11.5, 48, 409, pal.text_secondary, "Display");
    let rail_tag = if snap.margin_px > 0 {
        "Right Rail"
    } else {
        "Full"
    };
    canvas.draw_text(
        bold,
        15.0,
        34,
        433,
        pal.text_primary,
        &format!("{}x{} · {rail_tag}", snap.screen_w, snap.screen_h),
    );
    let disp_sub = if let Some(secs) = ui.display_apply_countdown_secs(now) {
        format!("Applying in {secs}s…")
    } else {
        format!("{} DPI · Tap to cycle", snap.aa_dpi)
    };
    canvas.draw_text(
        regular,
        11.5,
        34,
        451,
        if ui.display_apply_countdown_secs(now).is_some() {
            pal.warn
        } else {
            pal.text_muted
        },
        &disp_sub,
    );

    // 4. Bottom Cockpit Dock — Tile 2: System Health -> Diagnostics (x=278..522, y=384..460)
    let temp_txt = snap
        .cpu_temp_c
        .map(|t| format!("{t:.1}°C"))
        .unwrap_or_else(|| "--°C".into());
    let pan_txt = if snap.bt_pan_connected {
        snap.bt_pan_iface.as_deref().unwrap_or("bnep0")
    } else if snap.bt_connected {
        "BT Linked"
    } else {
        "BT Standby"
    };
    draw_card_chrome(
        canvas,
        RECT_CARD_HEALTH,
        ui.pressed == Some(HitTarget::CardHealth),
        false,
        pal,
    );
    canvas.fill_rounded_rect(294, 401, 7, 7, 3.5, pal.ok);
    canvas.draw_text(bold, 11.5, 308, 409, pal.text_secondary, "System Health");
    canvas.draw_text(
        bold,
        15.0,
        294,
        433,
        pal.text_primary,
        &truncate_chars(&format!("{temp_txt} · {pan_txt}"), 24),
    );
    let band_lbl = format!("{} ch{}", snap.wifi_band.to_uppercase(), snap.wifi_channel);
    canvas.draw_text(
        regular,
        11.5,
        294,
        451,
        pal.text_muted,
        &truncate_chars(&format!("{band_lbl} · Tap Diagnostics"), 28),
    );

    // 5. Bottom Cockpit Dock — Tile 3: Restart Bridge (2-tap 5s safety confirm, x=538..782)
    let countdown = ui.restart_countdown_secs(now);
    let armed = countdown.is_some();
    draw_card_chrome(
        canvas,
        RECT_CARD_RESTART,
        ui.pressed == Some(HitTarget::CardRestart),
        armed,
        pal,
    );
    canvas.fill_rounded_rect(
        554,
        401,
        7,
        7,
        3.5,
        if armed { pal.danger } else { pal.warn },
    );
    if let Some(secs) = countdown {
        canvas.draw_text(bold, 11.5, 568, 409, pal.danger, "Confirm Restart");
        canvas.draw_text(
            bold,
            15.0,
            554,
            433,
            pal.text_primary,
            &format!("Tap again in {secs}s"),
        );
        canvas.draw_text(
            regular,
            11.5,
            554,
            451,
            pal.text_secondary,
            "Soft resets USB & bridge",
        );
    } else {
        canvas.draw_text(bold, 11.5, 568, 409, pal.text_secondary, "Restart Bridge");
        canvas.draw_text(bold, 15.0, 554, 433, pal.text_primary, "Tap Twice");
        canvas.draw_text(
            regular,
            11.5,
            554,
            451,
            pal.text_muted,
            "Safe 5s recovery confirm",
        );
    }
}

fn draw_diagnostics_page(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    pal: &Palette,
) {
    let bold = fonts.bold();
    canvas.draw_text(bold, 19.0, 286, 88, pal.text_primary, "System Diagnostics");

    // Save Snapshot button
    let save_bg = if ui.pressed == Some(HitTarget::DiagSaveSnapshot) {
        pal.card_pressed
    } else {
        pal.card_bg
    };
    canvas.fill_rounded_rect(
        RECT_DIAG_SAVE.x,
        RECT_DIAG_SAVE.y,
        RECT_DIAG_SAVE.w,
        RECT_DIAG_SAVE.h,
        9.0,
        save_bg,
    );
    canvas.stroke_rounded_rect(
        RECT_DIAG_SAVE.x,
        RECT_DIAG_SAVE.y,
        RECT_DIAG_SAVE.w,
        RECT_DIAG_SAVE.h,
        9.0,
        1.2,
        pal.card_border,
    );
    canvas.draw_text_centered(
        bold,
        13.5,
        RECT_DIAG_SAVE.x + RECT_DIAG_SAVE.w / 2,
        RECT_DIAG_SAVE.y + 28,
        pal.text_primary,
        "Save Snapshot",
    );

    // Done button
    let done_bg = if ui.pressed == Some(HitTarget::DiagDone) {
        pal.text_secondary
    } else {
        pal.accent
    };
    canvas.fill_rounded_rect(
        RECT_DIAG_DONE.x,
        RECT_DIAG_DONE.y,
        RECT_DIAG_DONE.w,
        RECT_DIAG_DONE.h,
        9.0,
        done_bg,
    );
    canvas.draw_text_centered(
        bold,
        14.0,
        RECT_DIAG_DONE.x + RECT_DIAG_DONE.w / 2,
        RECT_DIAG_DONE.y + 28,
        [255, 255, 255],
        "Done",
    );

    let aa_diag = if snap.aa_native_paused {
        format!("native_paused ({} frm)", snap.aa_frames)
    } else {
        format!("{} ({} frm)", snap.aa_state, snap.aa_frames)
    };
    let pan_diag = if snap.bt_pan_connected {
        format!(
            "{} · {}",
            snap.bt_pan_iface.as_deref().unwrap_or("bnep0"),
            snap.yt_net_source
        )
    } else {
        format!("Down · {} Wi-Fi cli", snap.wifi_clients)
    };
    let cells: [(&str, String); 6] = [
        (
            "USB ROLE & MODE",
            format!("{} ({})", snap.usb_role, snap.usb_mode),
        ),
        (
            "CARPLAY STAGE",
            format!("{} · {}", snap.carplay_stage, snap.phase),
        ),
        ("ANDROID AUTO", aa_diag),
        ("BT PAN & NET", pan_diag),
        (
            "THERMAL & LOAD",
            format!(
                "{} · load {}",
                snap.cpu_temp_c
                    .map(|t| format!("{t:.1}°C"))
                    .unwrap_or_else(|| "n/a".into()),
                snap.load_avg_1m
                    .map(|l| format!("{l:.2}"))
                    .unwrap_or_else(|| "n/a".into())
            ),
        ),
        (
            "VIDEO RING",
            format!(
                "depth {} · drop {} · {} dpi",
                snap.ring_depth, snap.ring_dropped, snap.aa_dpi
            ),
        ),
    ];

    for (i, (label, val)) in cells.iter().enumerate() {
        let col = (i % 2) as i32;
        let row = (i / 2) as i32;
        let cw = 241;
        let ch = 86;
        let cx = 284 + col * (cw + 14);
        let cy = 112 + row * (ch + 8);
        canvas.fill_rounded_rect(cx, cy, cw, ch, 12.0, pal.card_bg);
        canvas.stroke_rounded_rect(cx, cy, cw, ch, 12.0, 1.0, pal.card_border);
        canvas.draw_text(bold, 11.5, cx + 16, cy + 26, pal.text_muted, label);
        canvas.draw_text(
            bold,
            15.0,
            cx + 16,
            cy + 56,
            pal.text_primary,
            &truncate_chars(val, 24),
        );
    }

    // Bottom Left: Wi-Fi Band toggle
    let band_bg = if ui.pressed == Some(HitTarget::DiagToggleWifiBand) {
        pal.card_pressed
    } else {
        pal.card_bg
    };
    let band_border = if snap.wifi_band.eq_ignore_ascii_case("5g") {
        pal.accent
    } else {
        pal.card_border
    };
    canvas.fill_rounded_rect(
        RECT_DIAG_WIFI_BAND.x,
        RECT_DIAG_WIFI_BAND.y,
        RECT_DIAG_WIFI_BAND.w,
        RECT_DIAG_WIFI_BAND.h,
        10.0,
        band_bg,
    );
    canvas.stroke_rounded_rect(
        RECT_DIAG_WIFI_BAND.x,
        RECT_DIAG_WIFI_BAND.y,
        RECT_DIAG_WIFI_BAND.w,
        RECT_DIAG_WIFI_BAND.h,
        10.0,
        1.5,
        band_border,
    );
    let band_label = if snap.wifi_band.eq_ignore_ascii_case("5g") {
        format!("Wi-Fi: 5G ch{} -> 2.4G", snap.wifi_channel)
    } else {
        format!("Wi-Fi: 2.4G ch{} -> 5G", snap.wifi_channel)
    };
    canvas.draw_text_centered(
        bold,
        12.5,
        RECT_DIAG_WIFI_BAND.x + RECT_DIAG_WIFI_BAND.w / 2,
        RECT_DIAG_WIFI_BAND.y + 23,
        pal.text_primary,
        &band_label,
    );

    // Bottom Center: Retry BT Net
    draw_button_rect(
        canvas,
        bold,
        RECT_DIAG_RETRY_PAN,
        BtnStyle {
            pressed: ui.pressed == Some(HitTarget::DiagRetryBtPan),
            primary: false,
        },
        pal,
        if snap.bt_pan_connected {
            "BT PAN OK"
        } else {
            "Retry BT Net"
        },
        12.5,
    );

    // Bottom Right: Update YouTube (yt-dlp)
    let upd_bg = if ui.pressed == Some(HitTarget::DiagUpdateYoutube) {
        pal.card_pressed
    } else {
        pal.card_bg
    };
    canvas.fill_rounded_rect(
        RECT_DIAG_UPDATE_YT.x,
        RECT_DIAG_UPDATE_YT.y,
        RECT_DIAG_UPDATE_YT.w,
        RECT_DIAG_UPDATE_YT.h,
        10.0,
        upd_bg,
    );
    canvas.stroke_rounded_rect(
        RECT_DIAG_UPDATE_YT.x,
        RECT_DIAG_UPDATE_YT.y,
        RECT_DIAG_UPDATE_YT.w,
        RECT_DIAG_UPDATE_YT.h,
        10.0,
        1.5,
        if snap.yt_updating {
            pal.accent
        } else {
            pal.card_border
        },
    );
    let upd_label = if snap.yt_updating {
        "Updating..."
    } else {
        "Update YouTube"
    };
    canvas.draw_text_centered(
        bold,
        12.5,
        RECT_DIAG_UPDATE_YT.x + RECT_DIAG_UPDATE_YT.w / 2,
        RECT_DIAG_UPDATE_YT.y + 23,
        pal.text_primary,
        upd_label,
    );
}

fn draw_aa_return_bubble(fonts: &HudFonts, canvas: &mut Canvas<'_>, pressed: bool, pal: &Palette) {
    let bg = if pressed { pal.accent } else { [15, 23, 42] };
    canvas.draw_translucent_pill_rgba(RECT_AA_RETURN_BUBBLE, 20.0, bg, 0.84, pal.accent);
    canvas.draw_text_centered(
        fonts.bold(),
        14.0,
        RECT_AA_RETURN_BUBBLE.x + RECT_AA_RETURN_BUBBLE.w / 2,
        RECT_AA_RETURN_BUBBLE.y + 25,
        [248, 250, 252],
        "< Android Auto",
    );
}

fn channel_avatar_color(channel: &str) -> [u8; 3] {
    const PALETTE: [[u8; 3]; 6] = [
        [220, 38, 38],
        [37, 99, 235],
        [5, 150, 105],
        [217, 119, 6],
        [147, 51, 234],
        [219, 39, 119],
    ];
    let mut h = 0usize;
    for b in channel.as_bytes() {
        h = h.wrapping_mul(31).wrapping_add(*b as usize);
    }
    PALETTE[h % PALETTE.len()]
}

fn channel_avatar_initial(channel: &str) -> String {
    for ch in channel.chars() {
        if !ch.is_whitespace() && !is_thai_combining_mark(ch) {
            return ch.to_uppercase().collect();
        }
    }
    "Y".to_string()
}

fn draw_shift_arrow_icon(canvas: &mut Canvas<'_>, cx: i32, cy: i32, color: [u8; 3]) {
    // Crisp hollow-stem upward Shift arrow
    canvas.draw_line(cx, cy - 7, cx - 6, cy, 1.8, color);
    canvas.draw_line(cx, cy - 7, cx + 6, cy, 1.8, color);
    canvas.draw_line(cx - 6, cy, cx - 3, cy, 1.8, color);
    canvas.draw_line(cx + 3, cy, cx + 6, cy, 1.8, color);
    canvas.draw_line(cx - 3, cy, cx - 3, cy + 7, 1.8, color);
    canvas.draw_line(cx + 3, cy, cx + 3, cy + 7, 1.8, color);
    canvas.draw_line(cx - 3, cy + 7, cx + 3, cy + 7, 1.8, color);
}

fn draw_search_icon(canvas: &mut Canvas<'_>, cx: i32, cy: i32, color: [u8; 3]) {
    canvas.draw_arc(cx, cy, 5.2, 1.8, 0.0, std::f32::consts::TAU, color);
    canvas.draw_line(cx + 4, cy + 4, cx + 8, cy + 8, 2.0, color);
}

fn draw_yt_dark_button(
    canvas: &mut Canvas<'_>,
    fonts: FontPair<'_>,
    r: Rect,
    pressed: bool,
    primary: bool,
    label: &str,
    px_size: f32,
) {
    let bg = if primary {
        if pressed {
            YT_RED_PRESSED
        } else {
            YT_RED
        }
    } else if pressed {
        YT_SURFACE_PRESSED
    } else {
        YT_SURFACE_ALT
    };
    let fg = YT_TEXT_PRIMARY;
    canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 10.0, bg);
    if !primary {
        canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, 10.0, 1.0, YT_BORDER);
    }
    canvas.draw_text_centered(fonts, px_size, r.x + r.w / 2, r.y + r.h / 2 + 5, fg, label);
}

fn draw_yt_brand_mark(canvas: &mut Canvas<'_>, x: i32, y: i32, w: i32, h: i32) {
    canvas.fill_rounded_rect(x, y, w, h, 6.0, YT_RED);
    canvas.draw_play_triangle_aa(x + w / 2 + 1, y + h / 2, 10.0, 9.0, [255, 255, 255]);
}

fn draw_youtube_page(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    pal: &Palette,
    now: Instant,
) {
    match ui.youtube_view {
        YoutubeView::Browse => draw_youtube_browse(fonts, canvas, snap, ui),
        YoutubeView::Keyboard => draw_youtube_keyboard(fonts, canvas, ui),
        YoutubeView::Loading => draw_youtube_loading(fonts, canvas, snap, ui),
        YoutubeView::Overlay => draw_youtube_overlay(fonts, canvas, snap, ui, pal, now),
    }
}

#[derive(Clone, Copy)]
struct BtnStyle {
    pressed: bool,
    primary: bool,
}

fn draw_button_rect(
    canvas: &mut Canvas<'_>,
    fonts: FontPair<'_>,
    r: Rect,
    style: BtnStyle,
    pal: &Palette,
    label: &str,
    px_size: f32,
) {
    let bg = if style.primary {
        if style.pressed {
            pal.text_secondary
        } else {
            pal.accent
        }
    } else if style.pressed {
        pal.card_pressed
    } else {
        pal.card_bg
    };
    let fg = if style.primary {
        [255, 255, 255]
    } else {
        pal.text_primary
    };
    canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 10.0, bg);
    if !style.primary {
        canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, 10.0, 1.2, pal.card_border);
    }
    canvas.draw_text_centered(fonts, px_size, r.x + r.w / 2, r.y + r.h / 2 + 5, fg, label);
}

fn draw_youtube_browse(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
) {
    let bold = fonts.bold();
    let regular = fonts.regular();

    // 1. Dark YouTube Header Bar (#0F0F0F)
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_YT_BACK,
        ui.pressed == Some(HitTarget::YtBackHome),
        false,
        "< หน้าแรก",
        13.0,
    );
    draw_yt_brand_mark(canvas, 114, 19, 30, 22);
    canvas.draw_text(bold, 16.0, 150, 35, YT_TEXT_PRIMARY, "YouTube");

    let sb_bg = if ui.pressed == Some(HitTarget::YtSearchBar) {
        YT_SURFACE_PRESSED
    } else {
        YT_SURFACE
    };
    canvas.fill_rounded_rect(
        RECT_YT_SEARCH_BAR.x,
        RECT_YT_SEARCH_BAR.y,
        RECT_YT_SEARCH_BAR.w,
        RECT_YT_SEARCH_BAR.h,
        18.0,
        sb_bg,
    );
    canvas.stroke_rounded_rect(
        RECT_YT_SEARCH_BAR.x,
        RECT_YT_SEARCH_BAR.y,
        RECT_YT_SEARCH_BAR.w,
        RECT_YT_SEARCH_BAR.h,
        18.0,
        1.1,
        YT_BORDER,
    );
    draw_search_icon(
        canvas,
        RECT_YT_SEARCH_BAR.x + 17,
        RECT_YT_SEARCH_BAR.y + 16,
        YT_TEXT_SECONDARY,
    );
    let search_txt = if !snap.yt_query.is_empty() {
        format!("ค้นหา: {}", snap.yt_query)
    } else if !ui.yt_query_input.is_empty() {
        format!("ค้นหา: {}", ui.yt_query_input)
    } else {
        "ค้นหา YouTube (ไทย / EN)...".into()
    };
    canvas.draw_text(
        regular,
        13.5,
        RECT_YT_SEARCH_BAR.x + 34,
        RECT_YT_SEARCH_BAR.y + 23,
        if snap.yt_query.is_empty() && ui.yt_query_input.is_empty() {
            YT_TEXT_SECONDARY
        } else {
            YT_TEXT_PRIMARY
        },
        &truncate_chars(&search_txt, 24),
    );

    if snap.yt_active || snap.yt_loading {
        let bg = if ui.pressed == Some(HitTarget::YtOpenPlayer) {
            YT_RED_PRESSED
        } else {
            YT_RED
        };
        canvas.fill_rounded_rect(
            RECT_YT_OPEN_PLAYER.x,
            RECT_YT_OPEN_PLAYER.y,
            RECT_YT_OPEN_PLAYER.w,
            RECT_YT_OPEN_PLAYER.h,
            10.0,
            bg,
        );
        canvas.draw_play_triangle_aa(
            RECT_YT_OPEN_PLAYER.x + 42,
            RECT_YT_OPEN_PLAYER.y + 18,
            12.0,
            11.0,
            [255, 255, 255],
        );
        canvas.draw_text(
            bold,
            13.5,
            RECT_YT_OPEN_PLAYER.x + 56,
            RECT_YT_OPEN_PLAYER.y + 23,
            YT_TEXT_PRIMARY,
            "เต็มจอ",
        );
    }
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_YT_QUALITY,
        ui.pressed == Some(HitTarget::YtQuality),
        false,
        snap.yt_quality.label(),
        12.5,
    );

    // 2. 5 YouTube-style Filter Chips
    for (idx, ((label, query), rect)) in YT_CHIPS.iter().zip(RECT_YT_CHIPS.iter()).enumerate() {
        let active = snap.yt_query.eq_ignore_ascii_case(query) || snap.yt_query == *query;
        let pressed = ui.pressed == Some(HitTarget::YtChip(idx as u8));
        let (bg, fg) = if active {
            if pressed {
                ([208, 208, 208], YT_BG)
            } else {
                (YT_TEXT_PRIMARY, YT_BG)
            }
        } else if pressed {
            (YT_SURFACE_PRESSED, YT_TEXT_PRIMARY)
        } else {
            (YT_SURFACE_ALT, YT_TEXT_PRIMARY)
        };
        canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 10.0, bg);
        canvas.draw_text_centered(bold, 13.0, rect.x + rect.w / 2, rect.y + 22, fg, label);
    }

    // 3. 2x2 Dark Video Cards Grid (y=104..416 — strictly clears bottom-right AaReturnBubble)
    let page_start = ui.yt_page.saturating_mul(YT_PAGE_SIZE);
    if snap.yt_searching {
        canvas.fill_rounded_rect(18, 104, 764, 312, 14.0, YT_SURFACE);
        canvas.stroke_rounded_rect(18, 104, 764, 312, 14.0, 1.0, YT_BORDER);
        canvas.draw_text_centered(bold, 18.0, 400, 246, YT_TEXT_PRIMARY, "กำลังค้นหา YouTube...");
        canvas.draw_text_centered(
            regular,
            14.0,
            400,
            278,
            YT_TEXT_SECONDARY,
            &truncate_chars(&snap.yt_query, 44),
        );
    } else if snap.yt_results.is_empty() {
        canvas.fill_rounded_rect(18, 104, 764, 312, 14.0, YT_SURFACE);
        canvas.stroke_rounded_rect(18, 104, 764, 312, 14.0, 1.0, YT_BORDER);
        let headline = if !snap.yt_online {
            "ออฟไลน์ — กรุณาเปิด Bluetooth Tethering บนมือถือ"
        } else {
            "แตะหมวดหมู่หรือช่องค้นหาเพื่อโหลดวิดีโอ"
        };
        canvas.draw_text_centered(bold, 16.5, 400, 218, YT_TEXT_PRIMARY, headline);
        let (sub, opt_tip) = youtube_empty_subtext(snap);
        canvas.draw_text_centered(
            regular,
            13.5,
            400,
            252,
            YT_TEXT_SECONDARY,
            &truncate_chars(&sub, 68),
        );
        if let Some(tip) = opt_tip {
            canvas.draw_text_centered(regular, 12.0, 400, 280, [148, 163, 184], tip);
        }
        if !snap.yt_online {
            draw_yt_dark_button(
                canvas,
                bold,
                RECT_YT_RETRY_NET,
                ui.pressed == Some(HitTarget::YtRetryNet),
                true,
                "ลองเชื่อมต่อ BT PAN ใหม่",
                14.0,
            );
        }
    } else {
        for (slot, rect) in RECT_YT_CARDS.iter().enumerate() {
            let Some(item) = snap.yt_results.get(page_start + slot) else {
                continue;
            };
            let is_playing = snap.yt_video_id.as_deref() == Some(item.video_id.as_str());
            let bg = if ui.pressed == Some(HitTarget::YtCard(slot as u8)) {
                [38, 38, 38]
            } else {
                YT_SURFACE
            };
            canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 12.0, bg);
            canvas.stroke_rounded_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                12.0,
                if is_playing { 1.8 } else { 1.0 },
                if is_playing { YT_RED } else { YT_BORDER },
            );

            // 184x104 crisp 16:9 rounded thumbnail (dynamically scales any Track 3 size)
            let thumb_x = rect.x + 12;
            let thumb_y = rect.y + 12;
            let thumb_rect = Rect {
                x: thumb_x,
                y: thumb_y,
                w: 184,
                h: 104,
            };
            if let Some(ref thumb) = item.thumb_rgb {
                canvas.blit_rgb_rounded(thumb_rect, 9.0, thumb.0, thumb.1, &thumb.2);
            } else {
                canvas.fill_rounded_rect(thumb_x, thumb_y, 184, 104, 9.0, YT_SURFACE_ALT);
                canvas.draw_play_triangle_aa(
                    thumb_x + 92,
                    thumb_y + 52,
                    24.0,
                    22.0,
                    [130, 130, 130],
                );
            }
            if is_playing {
                canvas.fill_rounded_rect(thumb_x + 4, thumb_y + 98, 176, 4, 2.0, YT_RED);
            }

            let dur_trimmed = item.duration_text.trim();
            let is_live = dur_trimmed.eq_ignore_ascii_case("live") || dur_trimmed == "สด";
            if !dur_trimmed.is_empty() {
                let dur_label = if is_live {
                    "LIVE".to_string()
                } else {
                    truncate_chars(dur_trimmed, 9)
                };
                let dw = (measure_text(bold, 11.0, &dur_label) + 12.0).clamp(32.0, 72.0) as i32;
                let badge_bg = if is_live {
                    YT_RED_PRESSED
                } else {
                    [12, 12, 12]
                };
                canvas.fill_rounded_rect_alpha(
                    Rect {
                        x: thumb_x + 178 - dw,
                        y: thumb_y + 78,
                        w: dw,
                        h: 18,
                    },
                    4.0,
                    badge_bg,
                    if is_live { 0.94 } else { 0.84 },
                );
                canvas.draw_text_centered(
                    bold,
                    11.0,
                    thumb_x + 178 - dw / 2,
                    thumb_y + 91,
                    [255, 255, 255],
                    &dur_label,
                );
            }

            let text_x = rect.x + 206;
            let (line1, line2) = wrap_two_lines(bold, 13.5, &item.title, 156.0);
            canvas.draw_text(bold, 13.5, text_x, rect.y + 30, YT_TEXT_PRIMARY, &line1);
            if !line2.is_empty() {
                canvas.draw_text(bold, 13.5, text_x, rect.y + 51, YT_TEXT_PRIMARY, &line2);
            }

            // Circular channel avatar initial + channel name
            let av_bg = channel_avatar_color(&item.channel);
            let av_txt = channel_avatar_initial(&item.channel);
            canvas.fill_rounded_rect(text_x, rect.y + 68, 22, 22, 11.0, av_bg);
            canvas.draw_text_centered(
                bold,
                11.5,
                text_x + 11,
                rect.y + 83,
                [255, 255, 255],
                &av_txt,
            );
            canvas.draw_text(
                regular,
                12.0,
                text_x + 28,
                rect.y + 83,
                YT_TEXT_SECONDARY,
                &truncate_chars(&item.channel, 18),
            );

            if is_playing {
                let px = rect.x + 12;
                let py = rect.y + 122;
                let w = (measure_text(bold, 11.0, "กำลังเล่น") + 30.0).round() as i32;
                canvas.fill_rounded_rect(px, py, w, 20, 6.0, YT_RED);
                canvas.fill_rounded_rect(px + 9, py + 7, 6, 6, 3.0, [255, 255, 255]);
                canvas.draw_text(bold, 11.0, px + 21, py + 14, [255, 255, 255], "กำลังเล่น");
                if is_live {
                    draw_pill_tag(
                        canvas,
                        bold,
                        px + w + 8,
                        py,
                        [68, 20, 20],
                        [255, 138, 138],
                        "ถ่ายทอดสด",
                    );
                }
            } else if is_live {
                draw_pill_tag(
                    canvas,
                    bold,
                    rect.x + 12,
                    rect.y + 122,
                    [68, 20, 20],
                    [255, 138, 138],
                    "ถ่ายทอดสด",
                );
                canvas.draw_text(
                    regular,
                    11.5,
                    rect.x + 92,
                    rect.y + 136,
                    YT_TEXT_SECONDARY,
                    "YouTube",
                );
            } else {
                canvas.draw_text(
                    regular,
                    11.5,
                    rect.x + 14,
                    rect.y + 136,
                    YT_TEXT_SECONDARY,
                    "YouTube · แตะเล่นเต็มจอ",
                );
            }
        }
    }

    // 4. Bottom footer bar (clears AaReturnBubble on x=572..784)
    let total_pages = snap.yt_results.len().max(1).div_ceil(YT_PAGE_SIZE);
    let cur_page = (ui.yt_page + 1).min(total_pages);
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_YT_PREV_PAGE,
        ui.pressed == Some(HitTarget::YtPrevPage),
        false,
        "< ก่อนหน้า",
        13.0,
    );
    canvas.draw_text_centered(
        bold,
        13.5,
        186,
        457,
        YT_TEXT_SECONDARY,
        &format!("หน้า {cur_page}/{total_pages}"),
    );
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_YT_NEXT_PAGE,
        ui.pressed == Some(HitTarget::YtNextPage),
        false,
        "ถัดไป >",
        13.0,
    );
    let net_label = if snap.yt_online {
        snap.yt_net_source.as_str()
    } else {
        "ออฟไลน์"
    };
    draw_pill_tag(
        canvas,
        bold,
        368,
        442,
        if snap.yt_online {
            [20, 48, 36]
        } else {
            [62, 24, 28]
        },
        if snap.yt_online {
            [52, 211, 153]
        } else {
            [252, 165, 165]
        },
        net_label,
    );
}

fn draw_youtube_loading(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
) {
    let bold = fonts.bold();
    let regular = fonts.regular();

    draw_yt_dark_button(
        canvas,
        bold,
        RECT_YT_LOADING_CANCEL,
        ui.pressed == Some(HitTarget::YtLoadingCancel),
        false,
        "< กลับรายการ",
        13.5,
    );
    draw_pill_right(
        canvas,
        bold,
        782,
        22,
        32,
        10.0,
        YT_SURFACE_ALT,
        YT_TEXT_PRIMARY,
        snap.yt_quality.label(),
    );

    // Center Theater Card (#181818 surface, zero animated spinner for minimal CPU)
    let card = Rect {
        x: 88,
        y: 82,
        w: 624,
        h: 318,
    };
    canvas.fill_rounded_rect(card.x, card.y, card.w, card.h, 16.0, YT_SURFACE);
    canvas.stroke_rounded_rect(card.x, card.y, card.w, card.h, 16.0, 1.2, YT_BORDER);

    let active_vid = snap
        .yt_video_id
        .as_deref()
        .or_else(|| ui.yt_loading_preview.as_ref().map(|(v, _, _)| v.as_str()));
    let title = snap
        .yt_title
        .as_deref()
        .or_else(|| {
            ui.yt_loading_preview
                .as_ref()
                .map(|(_, t, _)| t.as_str())
                .filter(|t| !t.is_empty())
        })
        .unwrap_or("กำลังเตรียมเล่น YouTube");
    let channel = snap
        .yt_channel
        .as_deref()
        .or_else(|| {
            ui.yt_loading_preview
                .as_ref()
                .map(|(_, _, c)| c.as_str())
                .filter(|c| !c.is_empty())
        })
        .unwrap_or("Built-in YouTube Player");

    let thumb_rect = Rect {
        x: 288,
        y: 102,
        w: 224,
        h: 126,
    };
    let preview_thumb = active_vid.and_then(|vid| {
        snap.yt_results
            .iter()
            .find(|it| it.video_id == vid)
            .and_then(|it| it.thumb_rgb.as_ref())
    });
    if let Some(thumb) = preview_thumb {
        canvas.blit_rgb_rounded(thumb_rect, 10.0, thumb.0, thumb.1, &thumb.2);
    } else {
        canvas.fill_rounded_rect(
            thumb_rect.x,
            thumb_rect.y,
            thumb_rect.w,
            thumb_rect.h,
            10.0,
            YT_SURFACE_ALT,
        );
    }
    canvas.draw_translucent_pill_rgba(
        Rect {
            x: 374,
            y: 145,
            w: 52,
            h: 40,
        },
        12.0,
        YT_RED,
        0.92,
        [255, 255, 255],
    );
    canvas.draw_play_triangle_aa(401, 165, 16.0, 14.0, [255, 255, 255]);

    canvas.draw_text_centered(
        bold,
        16.5,
        400,
        258,
        YT_TEXT_PRIMARY,
        &truncate_chars(title, 44),
    );
    canvas.draw_text_centered(
        regular,
        13.0,
        400,
        286,
        YT_TEXT_SECONDARY,
        &truncate_chars(channel, 42),
    );

    let (status_txt, status_fg) = if let Some(ref err) = snap.yt_error {
        (truncate_chars(err, 58), [252, 165, 165])
    } else if snap.yt_playing && !snap.yt_loading && !snap.yt_fullscreen {
        ("กำลังสลับเข้าสู่โหมดเต็มจอ...".to_string(), YT_TEXT_PRIMARY)
    } else {
        (
            "กำลังเตรียมสตรีมวิดีโอ + เสียงเต็มจอ...".to_string(),
            YT_TEXT_PRIMARY,
        )
    };
    canvas.draw_text_centered(bold, 13.5, 400, 320, status_fg, &status_txt);

    // Static YouTube red progress bar (no spinner / frame churn)
    canvas.fill_rounded_rect(220, 342, 360, 6, 3.0, YT_SURFACE_ALT);
    canvas.fill_rounded_rect(220, 342, 160, 6, 3.0, YT_RED);

    canvas.draw_text_centered(
        regular,
        12.0,
        400,
        378,
        YT_TEXT_SECONDARY,
        "ระบบจะเข้าสู่เต็มจออัตโนมัติทันทีที่ภาพพร้อม",
    );
}

fn draw_youtube_keyboard(fonts: &HudFonts, canvas: &mut Canvas<'_>, ui: &HudUiState) {
    let bold = fonts.bold();
    let regular = fonts.regular();

    draw_yt_dark_button(
        canvas,
        bold,
        RECT_KB_CANCEL,
        ui.pressed == Some(HitTarget::KbCancel),
        false,
        "< ยกเลิก",
        13.5,
    );
    canvas.fill_rounded_rect(
        RECT_KB_INPUT.x,
        RECT_KB_INPUT.y,
        RECT_KB_INPUT.w,
        RECT_KB_INPUT.h,
        10.0,
        YT_SURFACE,
    );
    canvas.stroke_rounded_rect(
        RECT_KB_INPUT.x,
        RECT_KB_INPUT.y,
        RECT_KB_INPUT.w,
        RECT_KB_INPUT.h,
        10.0,
        1.4,
        if ui.feedback.is_some() {
            YT_RED
        } else {
            YT_BORDER
        },
    );
    let prompt_txt = format!("{}_", ui.yt_query_input);
    canvas.draw_text(
        bold,
        16.0,
        RECT_KB_INPUT.x + 14,
        RECT_KB_INPUT.y + 26,
        YT_TEXT_PRIMARY,
        &truncate_chars(&prompt_txt, 38),
    );
    let lang_badge = match (ui.kb_lang, ui.kb_shift) {
        (KeyboardLang::Thai, false) => "ไทย",
        (KeyboardLang::Thai, true) => "ไทย (บน)",
        (KeyboardLang::English, false) => "EN",
        (KeyboardLang::English, true) => "EN (SHIFT)",
    };
    draw_pill_right(
        canvas,
        bold,
        RECT_KB_INPUT.x + RECT_KB_INPUT.w - 8,
        RECT_KB_INPUT.y + 8,
        24,
        7.0,
        YT_SURFACE_ALT,
        YT_TEXT_SECONDARY,
        lang_badge,
    );

    draw_yt_dark_button(
        canvas,
        bold,
        RECT_KB_GO,
        ui.pressed == Some(HitTarget::KbGo),
        true,
        "ค้นหา",
        14.5,
    );

    for (ch, rect) in keyboard_key_rects(ui.kb_lang, ui.kb_shift) {
        let pressed = ui.pressed == Some(HitTarget::KbKey(ch));
        let bg = if pressed {
            [82, 82, 82]
        } else {
            YT_SURFACE_ALT
        };
        canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 8.0, bg);
        canvas.stroke_rounded_rect(rect.x, rect.y, rect.w, rect.h, 8.0, 1.0, YT_BORDER);
        canvas.draw_keycap_glyph(bold, rect, ch, YT_TEXT_PRIMARY);
    }

    let shift_pressed = ui.pressed == Some(HitTarget::KbShift);
    let (shift_bg, shift_fg) = if ui.kb_shift {
        if shift_pressed {
            ([212, 212, 212], YT_BG)
        } else {
            (YT_TEXT_PRIMARY, YT_BG)
        }
    } else if shift_pressed {
        (YT_SURFACE_PRESSED, YT_TEXT_PRIMARY)
    } else {
        (YT_SURFACE, YT_TEXT_PRIMARY)
    };
    canvas.fill_rounded_rect(
        RECT_KB_SHIFT.x,
        RECT_KB_SHIFT.y,
        RECT_KB_SHIFT.w,
        RECT_KB_SHIFT.h,
        10.0,
        shift_bg,
    );
    canvas.stroke_rounded_rect(
        RECT_KB_SHIFT.x,
        RECT_KB_SHIFT.y,
        RECT_KB_SHIFT.w,
        RECT_KB_SHIFT.h,
        10.0,
        1.1,
        if ui.kb_shift { YT_RED } else { YT_BORDER },
    );
    draw_shift_arrow_icon(canvas, RECT_KB_SHIFT.x + 21, RECT_KB_SHIFT.y + 29, shift_fg);
    canvas.draw_text_centered(
        bold,
        13.5,
        RECT_KB_SHIFT.x + 60,
        RECT_KB_SHIFT.y + 34,
        shift_fg,
        if ui.kb_lang == KeyboardLang::Thai {
            "ยกแคร่"
        } else {
            "Shift"
        },
    );

    draw_yt_dark_button(
        canvas,
        bold,
        RECT_KB_LANG,
        ui.pressed == Some(HitTarget::KbLang),
        false,
        if ui.kb_lang == KeyboardLang::Thai {
            "ไทย / EN"
        } else {
            "EN / ไทย"
        },
        13.5,
    );
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_KB_CLEAR,
        ui.pressed == Some(HitTarget::KbClear),
        false,
        "ล้าง",
        14.5,
    );
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_KB_SPACE,
        ui.pressed == Some(HitTarget::KbSpace),
        false,
        "เว้นวรรค",
        14.5,
    );
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_KB_BKSP,
        ui.pressed == Some(HitTarget::KbBackspace),
        false,
        "< ลบ",
        14.5,
    );

    let msg = ui
        .feedback
        .as_ref()
        .map(|(m, _)| m.as_str())
        .unwrap_or("พิมพ์ไทย/อังกฤษบนเว็บ http://192.168.50.1/ ได้เช่นกัน");
    canvas.draw_text(
        regular,
        12.5,
        24,
        458,
        if ui.feedback.is_some() {
            [252, 165, 165]
        } else {
            YT_TEXT_SECONDARY
        },
        &truncate_chars(msg, 46),
    );
}

fn draw_youtube_overlay(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    _pal: &Palette,
    now: Instant,
) {
    let bold = fonts.bold();
    let regular = fonts.regular();

    // Top translucent dark cinema info card
    canvas.draw_translucent_pill_rgba(
        Rect {
            x: 20,
            y: 16,
            w: 620,
            h: 80,
        },
        14.0,
        YT_SURFACE,
        0.92,
        YT_BORDER,
    );
    if let Some(ref vid) = snap.yt_video_id {
        if let Some(thumb) = snap
            .yt_results
            .iter()
            .find(|it| it.video_id == *vid)
            .and_then(|it| it.thumb_rgb.as_ref())
        {
            canvas.blit_rgb_rounded(
                Rect {
                    x: 30,
                    y: 24,
                    w: 112,
                    h: 63,
                },
                8.0,
                thumb.0,
                thumb.1,
                &thumb.2,
            );
        }
    }

    let title = snap.yt_title.as_deref().unwrap_or("YouTube Player");
    let channel = snap.yt_channel.as_deref().unwrap_or("Built-in YouTube");
    let info_x = if snap.yt_video_id.is_some() { 154 } else { 36 };
    canvas.draw_text(
        bold,
        16.0,
        info_x,
        46,
        YT_TEXT_PRIMARY,
        &truncate_chars(title, 36),
    );
    let status_sub = if snap.yt_loading {
        format!("กำลังบัฟเฟอร์...  ·  {channel}")
    } else if !snap.yt_codec_label.is_empty() {
        format!("{channel}  ·  {}", snap.yt_codec_label)
    } else {
        channel.to_string()
    };
    canvas.draw_text(
        regular,
        12.5,
        info_x,
        74,
        YT_TEXT_SECONDARY,
        &truncate_chars(&status_sub, 44),
    );

    canvas.draw_translucent_pill_rgba(
        RECT_OV_QUALITY,
        12.0,
        if ui.pressed == Some(HitTarget::OvQuality) {
            YT_RED
        } else {
            YT_SURFACE_ALT
        },
        0.90,
        YT_BORDER,
    );
    canvas.draw_text_centered(
        bold,
        12.5,
        RECT_OV_QUALITY.x + RECT_OV_QUALITY.w / 2,
        RECT_OV_QUALITY.y + 27,
        YT_TEXT_PRIMARY,
        snap.yt_quality.label(),
    );

    // Center cinema transport controls
    let ov_note = if snap.yt_loading {
        snap.yt_error
            .as_deref()
            .unwrap_or("กำลังโหลดสตรีมเสียง/ภาพ...")
            .to_string()
    } else if snap.yt_playing {
        if let Some(secs) = ui.overlay_countdown_secs(now) {
            format!("จะเข้าสู่เต็มจอใน {secs} วิ")
        } else {
            "กำลังเล่น (เสียงสด)".into()
        }
    } else if let Some(ref err) = snap.yt_error {
        err.clone()
    } else {
        "หยุดชั่วคราว".into()
    };
    canvas.draw_text_centered(
        regular,
        13.5,
        400,
        138,
        YT_TEXT_SECONDARY,
        &truncate_chars(&ov_note, 60),
    );

    canvas.draw_translucent_pill_rgba(
        RECT_OV_SEEK_BACK,
        16.0,
        if ui.pressed == Some(HitTarget::OvSeekBack) {
            YT_SURFACE_PRESSED
        } else {
            YT_SURFACE_ALT
        },
        0.88,
        YT_BORDER,
    );
    canvas.draw_text_centered(
        bold,
        16.0,
        RECT_OV_SEEK_BACK.x + RECT_OV_SEEK_BACK.w / 2,
        RECT_OV_SEEK_BACK.y + 42,
        YT_TEXT_PRIMARY,
        "<< 15 วิ",
    );

    canvas.draw_translucent_pill_rgba(
        RECT_OV_PLAY_PAUSE,
        20.0,
        if ui.pressed == Some(HitTarget::OvPlayPause) {
            YT_RED_PRESSED
        } else {
            YT_RED
        },
        0.92,
        [255, 110, 110],
    );
    if snap.yt_playing {
        let bar_y = RECT_OV_PLAY_PAUSE.y + 36;
        canvas.fill_rounded_rect(
            RECT_OV_PLAY_PAUSE.x + 36,
            bar_y,
            5,
            20,
            2.0,
            [255, 255, 255],
        );
        canvas.fill_rounded_rect(
            RECT_OV_PLAY_PAUSE.x + 45,
            bar_y,
            5,
            20,
            2.0,
            [255, 255, 255],
        );
        canvas.draw_text(
            bold,
            19.5,
            RECT_OV_PLAY_PAUSE.x + 62,
            RECT_OV_PLAY_PAUSE.y + 53,
            [255, 255, 255],
            "หยุดชั่วคราว",
        );
    } else {
        canvas.draw_play_triangle_aa(
            RECT_OV_PLAY_PAUSE.x + 62,
            RECT_OV_PLAY_PAUSE.y + 46,
            16.0,
            16.0,
            [255, 255, 255],
        );
        canvas.draw_text(
            bold,
            20.0,
            RECT_OV_PLAY_PAUSE.x + 82,
            RECT_OV_PLAY_PAUSE.y + 53,
            [255, 255, 255],
            "เล่นต่อ",
        );
    }

    canvas.draw_translucent_pill_rgba(
        RECT_OV_SEEK_FWD,
        16.0,
        if ui.pressed == Some(HitTarget::OvSeekFwd) {
            YT_SURFACE_PRESSED
        } else {
            YT_SURFACE_ALT
        },
        0.88,
        YT_BORDER,
    );
    canvas.draw_text_centered(
        bold,
        16.0,
        RECT_OV_SEEK_FWD.x + RECT_OV_SEEK_FWD.w / 2,
        RECT_OV_SEEK_FWD.y + 42,
        YT_TEXT_PRIMARY,
        "15 วิ >>",
    );

    // YouTube crimson progress bar + timestamps
    let bar_x = 40;
    let bar_y = 290;
    let bar_w = 720;
    canvas.fill_rounded_rect(bar_x, bar_y, bar_w, 10, 5.0, YT_SURFACE_ALT);
    if snap.yt_duration_ms > 0 {
        let ratio = (snap.yt_position_ms as f64 / snap.yt_duration_ms as f64).clamp(0.0, 1.0);
        let fill_w = ((bar_w as f64) * ratio).round() as i32;
        if fill_w > 6 {
            canvas.fill_rounded_rect(bar_x, bar_y, fill_w, 10, 5.0, YT_RED);
        }
    }
    canvas.draw_text(
        regular,
        13.0,
        bar_x,
        324,
        YT_TEXT_SECONDARY,
        &format_ms(snap.yt_position_ms),
    );
    let dur_txt = if snap.yt_duration_ms > 0 {
        format_ms(snap.yt_duration_ms)
    } else {
        "LIVE".into()
    };
    let dw = measure_text(regular, 13.0, &dur_txt) as i32;
    canvas.draw_text(
        regular,
        13.0,
        bar_x + bar_w - dw,
        324,
        if snap.yt_duration_ms > 0 {
            YT_TEXT_SECONDARY
        } else {
            [255, 96, 96]
        },
        &dur_txt,
    );

    // Bottom overlay controls (y=356..406 clears AaReturnBubble cleanly)
    draw_yt_dark_button(
        canvas,
        bold,
        RECT_OV_SEARCH,
        ui.pressed == Some(HitTarget::OvSearch),
        false,
        "ค้นหา / รายการ",
        13.5,
    );
    let fs_bg = if ui.pressed == Some(HitTarget::OvFullscreen) {
        YT_RED_PRESSED
    } else {
        YT_RED
    };
    canvas.fill_rounded_rect(
        RECT_OV_FULLSCREEN.x,
        RECT_OV_FULLSCREEN.y,
        RECT_OV_FULLSCREEN.w,
        RECT_OV_FULLSCREEN.h,
        10.0,
        fs_bg,
    );
    canvas.draw_play_triangle_aa(
        RECT_OV_FULLSCREEN.x + 56,
        RECT_OV_FULLSCREEN.y + 25,
        13.0,
        12.0,
        [255, 255, 255],
    );
    canvas.draw_text(
        bold,
        14.0,
        RECT_OV_FULLSCREEN.x + 74,
        RECT_OV_FULLSCREEN.y + 30,
        YT_TEXT_PRIMARY,
        "เต็มจอ",
    );

    let stop_bg = if ui.pressed == Some(HitTarget::OvStop) {
        YT_SURFACE_PRESSED
    } else {
        YT_SURFACE_ALT
    };
    canvas.fill_rounded_rect(
        RECT_OV_STOP.x,
        RECT_OV_STOP.y,
        RECT_OV_STOP.w,
        RECT_OV_STOP.h,
        10.0,
        stop_bg,
    );
    canvas.stroke_rounded_rect(
        RECT_OV_STOP.x,
        RECT_OV_STOP.y,
        RECT_OV_STOP.w,
        RECT_OV_STOP.h,
        10.0,
        1.0,
        YT_BORDER,
    );
    canvas.fill_rect(
        RECT_OV_STOP.x + 42,
        RECT_OV_STOP.y + 20,
        10,
        10,
        YT_TEXT_PRIMARY,
    );
    canvas.draw_text(
        bold,
        13.5,
        RECT_OV_STOP.x + 62,
        RECT_OV_STOP.y + 30,
        YT_TEXT_PRIMARY,
        "หยุดเล่น",
    );

    draw_yt_dark_button(
        canvas,
        bold,
        RECT_OV_HOME,
        ui.pressed == Some(HitTarget::OvHome),
        false,
        "หน้าแรก",
        13.5,
    );

    canvas.draw_text(
        regular,
        12.5,
        24,
        458,
        YT_TEXT_SECONDARY,
        "แตะตรงไหนก็ได้ระหว่างเล่นเต็มจอเพื่อแสดงปุ่มควบคุม",
    );
}

fn status_badge<'a>(snap: &'a HudSnapshot, pal: &'a Palette) -> (&'a str, [u8; 3], [u8; 3]) {
    if snap.yt_active && snap.yt_playing {
        return ("YOUTUBE PLAYING", pal.ok, [255, 255, 255]);
    }
    if snap.yt_active && snap.yt_loading {
        return ("YOUTUBE LOADING", pal.accent, [255, 255, 255]);
    }
    if !snap.aa_cert_installed || snap.aa_state == "waiting_for_cert" {
        return ("AA CERT MISSING", pal.danger_bg, pal.danger);
    }
    if snap.aa_native_paused {
        return ("AA PAUSED (IN MENU)", pal.accent_soft, pal.accent);
    }
    if snap.aa_state != "waiting_for_phone" && !snap.aa_state.is_empty() {
        return ("ANDROID AUTO LINKING", pal.ok, [255, 255, 255]);
    }
    if snap.bt_pan_connected {
        return ("BT TETHERING READY", pal.accent_soft, pal.ok);
    }
    if snap.wifi_clients > 0 {
        return ("WI-FI CLIENT READY", pal.accent_soft, pal.accent);
    }
    ("STANDBY READY", pal.pill_bg, pal.text_secondary)
}

fn format_uptime(secs: u64) -> String {
    let total_mins = secs / 60;
    let h = total_mins / 60;
    let m = total_mins % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

fn format_ms(ms: u64) -> String {
    let total = ms / 1000;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx + 1 >= max_chars && s.chars().count() > max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn wrap_two_lines(font: FontPair<'_>, px_size: f32, text: &str, max_w: f32) -> (String, String) {
    let mut line1 = String::new();
    let mut rest_idx = text.len();
    for (byte_idx, ch) in text.char_indices() {
        line1.push(ch);
        if measure_text(font, px_size, &line1) > max_w {
            line1.pop();
            rest_idx = byte_idx;
            break;
        }
    }
    let rem = text[rest_idx..].trim_start();
    if rem.is_empty() {
        return (line1, String::new());
    }
    let mut line2 = String::new();
    let mut truncated = false;
    for ch in rem.chars() {
        line2.push(ch);
        if measure_text(font, px_size, &line2) > max_w - 14.0 {
            line2.pop();
            truncated = true;
            break;
        }
    }
    if truncated {
        line2.push_str("...");
    }
    (line1, line2)
}

fn draw_card_chrome(canvas: &mut Canvas<'_>, r: Rect, pressed: bool, danger: bool, pal: &Palette) {
    let bg = if danger {
        pal.danger_bg
    } else if pressed {
        pal.card_pressed
    } else {
        pal.card_bg
    };
    canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 14.0, bg);
    if danger {
        canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, 14.0, 1.8, pal.danger);
    }
}

fn draw_pill_tag(
    canvas: &mut Canvas<'_>,
    font: FontPair<'_>,
    x: i32,
    y: i32,
    bg: [u8; 3],
    fg: [u8; 3],
    label: &str,
) {
    let w = (measure_text(font, 11.0, label) + 18.0) as i32;
    canvas.fill_rounded_rect(x, y, w, 20, 6.0, bg);
    canvas.draw_text(font, 11.0, x + 9, y + 14, fg, label);
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_right(
    canvas: &mut Canvas<'_>,
    font: FontPair<'_>,
    right_x: i32,
    y: i32,
    h: i32,
    r: f32,
    bg: [u8; 3],
    fg: [u8; 3],
    label: &str,
) {
    let w = (measure_text(font, 11.0, label) + 20.0).round() as i32;
    let x = right_x - w;
    canvas.fill_rounded_rect(x, y, w, h, r, bg);
    canvas.draw_text_centered(font, 11.0, x + w / 2, y + h / 2 + 4, fg, label);
}

pub(crate) const fn is_thai_combining_mark(ch: char) -> bool {
    matches!(ch as u32, 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E)
}

pub(crate) const fn is_thai_upper_mark(ch: char) -> bool {
    matches!(ch as u32, 0x0E31 | 0x0E34..=0x0E37 | 0x0E47 | 0x0E4D)
}

pub(crate) const fn is_thai_tone_mark(ch: char) -> bool {
    matches!(ch as u32, 0x0E48..=0x0E4C)
}

pub(crate) fn resolve_glyph(fonts: FontPair<'_>, ch: char) -> (&FontRef<'static>, GlyphId, bool) {
    let p_gid = fonts.primary.glyph_id(ch);
    if p_gid.0 != 0 {
        return (fonts.primary, p_gid, false);
    }
    let f_gid = fonts.fallback.glyph_id(ch);
    if f_gid.0 != 0 {
        return (fonts.fallback, f_gid, true);
    }
    (fonts.primary, p_gid, false)
}

#[allow(dead_code)]
fn draw_display_icon(canvas: &mut Canvas<'_>, cx: i32, cy: i32, color: [u8; 3]) {
    canvas.stroke_rounded_rect(cx - 14, cy - 11, 28, 19, 3.5, 2.2, color);
    canvas.fill_rect(cx - 3, cy + 9, 6, 4, color);
    canvas.fill_rect(cx - 9, cy + 12, 18, 2, color);
}

#[allow(dead_code)]
fn draw_pulse_icon(canvas: &mut Canvas<'_>, cx: i32, cy: i32, color: [u8; 3]) {
    canvas.stroke_rounded_rect(cx - 14, cy - 12, 28, 24, 6.0, 2.0, color);
    let pts = [
        (cx - 10, cy + 1),
        (cx - 5, cy + 1),
        (cx - 2, cy - 6),
        (cx + 2, cy + 7),
        (cx + 6, cy - 2),
        (cx + 10, cy + 1),
    ];
    for w in pts.windows(2) {
        canvas.draw_line(w[0].0, w[0].1, w[1].0, w[1].1, 2.0, color);
    }
}

#[allow(dead_code)]
fn draw_restart_icon(canvas: &mut Canvas<'_>, cx: i32, cy: i32, color: [u8; 3]) {
    canvas.draw_arc(cx, cy, 12.0, 2.5, -0.4, 4.3, color);
    canvas.draw_line(cx + 11, cy - 7, cx + 11, cy - 1, 2.2, color);
    canvas.draw_line(cx + 5, cy - 1, cx + 11, cy - 1, 2.2, color);
}

struct Canvas<'a> {
    rgb: &'a mut [u8],
    w: usize,
    h: usize,
}

impl<'a> Canvas<'a> {
    fn new(rgb: &'a mut [u8], w: usize, h: usize, clear: [u8; 3]) -> Self {
        for px in rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&clear);
        }
        Self { rgb, w, h }
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, color: [u8; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || alpha <= 0.002 {
            return;
        }
        let idx = (y as usize * self.w + x as usize) * 3;
        if alpha >= 0.998 {
            self.rgb[idx..idx + 3].copy_from_slice(&color);
            return;
        }
        let inv = 1.0 - alpha;
        for (dst, &src) in self.rgb[idx..idx + 3].iter_mut().zip(&color) {
            let v = *dst as f32 * inv + src as f32 * alpha;
            *dst = v.round().clamp(0.0, 255.0) as u8;
        }
    }

    #[inline]
    fn add_px(&mut self, x: i32, y: i32, color: [u8; 3], intensity: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || intensity <= 0.002 {
            return;
        }
        let idx = (y as usize * self.w + x as usize) * 3;
        for (dst, &src) in self.rgb[idx..idx + 3].iter_mut().zip(&color) {
            let v = *dst as f32 + src as f32 * intensity;
            *dst = v.round().clamp(0.0, 255.0) as u8;
        }
    }

    fn fill_circle_alpha(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        color: [u8; 3],
        alpha: f32,
        clip: Rect,
    ) {
        if alpha <= 0.002 || r <= 0.0 {
            return;
        }
        let x0 = ((cx - r - 1.0).floor() as i32).max(clip.x).max(0);
        let y0 = ((cy - r - 1.0).floor() as i32).max(clip.y).max(0);
        let x1 = ((cx + r + 1.0).ceil() as i32)
            .min(clip.x + clip.w - 1)
            .min(self.w as i32 - 1);
        let y1 = ((cy + r + 1.0).ceil() as i32)
            .min(clip.y + clip.h - 1)
            .min(self.h as i32 - 1);
        for py in y0..=y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..=x1 {
                let dx = px as f32 + 0.5 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, color, alpha * cov);
                }
            }
        }
    }

    fn fill_radial_glow(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        color: [u8; 3],
        peak_intensity: f32,
        clip: Rect,
    ) {
        if peak_intensity <= 0.002 || r <= 0.5 {
            return;
        }
        let x0 = ((cx - r).floor() as i32).max(clip.x).max(0);
        let y0 = ((cy - r).floor() as i32).max(clip.y).max(0);
        let x1 = ((cx + r).ceil() as i32)
            .min(clip.x + clip.w - 1)
            .min(self.w as i32 - 1);
        let y1 = ((cy + r).ceil() as i32)
            .min(clip.y + clip.h - 1)
            .min(self.h as i32 - 1);
        let inv_r = 1.0 / r;
        for py in y0..=y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..=x1 {
                let dx = px as f32 + 0.5 - cx;
                let u = ((dx * dx + dy * dy).sqrt() * inv_r).min(1.0);
                if u < 1.0 {
                    let falloff = (1.0 - u) * (1.0 - u);
                    self.add_px(px, py, color, peak_intensity * falloff);
                }
            }
        }
    }

    fn fill_triangle_clipped(
        &mut self,
        p0: (f32, f32),
        p1: (f32, f32),
        p2: (f32, f32),
        color: [u8; 3],
        alpha: f32,
        clip: Rect,
    ) {
        if alpha <= 0.002 {
            return;
        }
        let min_x = (p0.0.min(p1.0).min(p2.0).floor() as i32).max(clip.x).max(0);
        let max_x = (p0.0.max(p1.0).max(p2.0).ceil() as i32)
            .min(clip.x + clip.w - 1)
            .min(self.w as i32 - 1);
        let min_y = (p0.1.min(p1.1).min(p2.1).floor() as i32).max(clip.y).max(0);
        let max_y = (p0.1.max(p1.1).max(p2.1).ceil() as i32)
            .min(clip.y + clip.h - 1)
            .min(self.h as i32 - 1);
        let edge = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| -> f32 {
            (c.0 - a.0) * (b.1 - a.1) - (c.1 - a.1) * (b.0 - a.0)
        };
        let area = edge(p0, p1, p2);
        if area.abs() < 1e-3 {
            return;
        }
        let sign = area.signum();
        for py in min_y..=max_y {
            let fy = py as f32 + 0.5;
            for px in min_x..=max_x {
                let fx = px as f32 + 0.5;
                let w0 = edge(p1, p2, (fx, fy)) * sign;
                let w1 = edge(p2, p0, (fx, fy)) * sign;
                let w2 = edge(p0, p1, (fx, fy)) * sign;
                if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                    self.blend_px(px, py, color, alpha);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_line_alpha_clipped(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        thickness: f32,
        color: [u8; 3],
        alpha: f32,
        clip: Rect,
    ) {
        let half = (thickness * 0.5).max(0.5);
        let min_x = (x0.min(x1) - half - 1.0).floor() as i32;
        let max_x = (x0.max(x1) + half + 1.0).ceil() as i32;
        let min_y = (y0.min(y1) - half - 1.0).floor() as i32;
        let max_y = (y0.max(y1) + half + 1.0).ceil() as i32;
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = (dx * dx + dy * dy).max(1e-4);
        for py in min_y.max(clip.y)..=max_y.min(clip.y + clip.h - 1) {
            for px in min_x.max(clip.x)..=max_x.min(clip.x + clip.w - 1) {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                let cx = x0 + t * dx;
                let cy = y0 + t * dy;
                let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                let cov = (half + 0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, color, alpha * cov);
                }
            }
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: [u8; 3]) {
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + w).clamp(0, self.w as i32) as usize;
        let y1 = (y + h).clamp(0, self.h as i32) as usize;
        for py in y0..y1 {
            let row = py * self.w * 3;
            for px in x0..x1 {
                let idx = row + px * 3;
                self.rgb[idx..idx + 3].copy_from_slice(&color);
            }
        }
    }

    fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: f32, color: [u8; 3]) {
        self.fill_rounded_rect_alpha(Rect { x, y, w, h }, r, color, 1.0);
    }

    fn fill_rounded_rect_alpha(&mut self, rect: Rect, r: f32, color: [u8; 3], alpha: f32) {
        if alpha <= 0.002 || rect.w <= 0 || rect.h <= 0 {
            return;
        }
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = (rect.x + rect.w).min(self.w as i32);
        let y1 = (rect.y + rect.h).min(self.h as i32);
        let (cx, cy, bx, by, r_clamped) = rounded_rect_params(rect, r);
        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r_clamped;
                if dist <= -0.5 && alpha >= 0.998 {
                    let idx = (py as usize * self.w + px as usize) * 3;
                    self.rgb[idx..idx + 3].copy_from_slice(&color);
                } else if dist < 0.5 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    self.blend_px(px, py, color, cov * alpha);
                }
            }
        }
    }

    #[allow(dead_code)]
    fn fill_rounded_rect_grad(
        &mut self,
        rect: Rect,
        r: f32,
        top_color: [u8; 3],
        bot_color: [u8; 3],
    ) {
        if rect.w <= 0 || rect.h <= 0 {
            return;
        }
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = (rect.x + rect.w).min(self.w as i32);
        let y1 = (rect.y + rect.h).min(self.h as i32);
        let (cx, cy, bx, by, r_clamped) = rounded_rect_params(rect, r);
        let span = (rect.h - 1).max(1) as f32;
        for py in y0..y1 {
            let t = ((py - rect.y) as f32 / span).clamp(0.0, 1.0);
            let color = lerp_rgb(top_color, bot_color, t);
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r_clamped;
                if dist <= -0.5 {
                    let idx = (py as usize * self.w + px as usize) * 3;
                    self.rgb[idx..idx + 3].copy_from_slice(&color);
                } else if dist < 0.5 {
                    self.blend_px(px, py, color, 0.5 - dist);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: f32,
        thickness: f32,
        color: [u8; 3],
    ) {
        self.stroke_rounded_rect_alpha(Rect { x, y, w, h }, r, thickness, color, 1.0);
    }

    fn stroke_rounded_rect_alpha(
        &mut self,
        rect: Rect,
        r: f32,
        thickness: f32,
        color: [u8; 3],
        alpha: f32,
    ) {
        if alpha <= 0.002 || rect.w <= 0 || rect.h <= 0 || thickness <= 0.0 {
            return;
        }
        let pad = thickness.ceil() as i32 + 1;
        let x0 = (rect.x - pad).max(0);
        let y0 = (rect.y - pad).max(0);
        let x1 = (rect.x + rect.w + pad).min(self.w as i32);
        let y1 = (rect.y + rect.h + pad).min(self.h as i32);
        let (cx, cy, bx, by, r_clamped) = rounded_rect_params(rect, r);
        let half_t = thickness * 0.5;
        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let sdf = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r_clamped;
                let edge_dist = sdf.abs() - half_t;
                if edge_dist < 0.5 {
                    self.blend_px(px, py, color, (0.5 - edge_dist).clamp(0.0, 1.0) * alpha);
                }
            }
        }
    }

    fn draw_play_triangle_aa(&mut self, cx: i32, cy: i32, width: f32, height: f32, color: [u8; 3]) {
        let hw = width * 0.5;
        let hh = height * 0.5;
        let cxf = cx as f32;
        let cyf = cy as f32;
        let verts = [(cxf - hw, cyf - hh), (cxf + hw, cyf), (cxf - hw, cyf + hh)];
        let x0 = (cxf - hw).floor() as i32 - 1;
        let x1 = (cxf + hw).ceil() as i32 + 1;
        let y0 = (cyf - hh).floor() as i32 - 1;
        let y1 = (cyf + hh).ceil() as i32 + 1;
        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let mut inside = true;
                let mut min_dist = f32::MAX;
                for i in 0..3 {
                    let (ax, ay) = verts[i];
                    let (bx, by) = verts[(i + 1) % 3];
                    let ex = bx - ax;
                    let ey = by - ay;
                    let vx = fx - ax;
                    let vy = fy - ay;
                    if ex * vy - ey * vx < 0.0 {
                        inside = false;
                    }
                    let len2 = (ex * ex + ey * ey).max(1e-6);
                    let t = ((vx * ex + vy * ey) / len2).clamp(0.0, 1.0);
                    let dist = (vx - ex * t).hypot(vy - ey * t);
                    if dist < min_dist {
                        min_dist = dist;
                    }
                }
                let sdf = if inside { -min_dist } else { min_dist };
                if sdf <= -0.5 {
                    self.blend_px(px, py, color, 1.0);
                } else if sdf < 0.5 {
                    self.blend_px(px, py, color, 0.5 - sdf);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_arc(
        &mut self,
        cx: i32,
        cy: i32,
        radius: f32,
        thickness: f32,
        a0: f32,
        a1: f32,
        color: [u8; 3],
    ) {
        let ir = (radius + thickness).ceil() as i32 + 2;
        let half_t = thickness * 0.5;
        for py in (cy - ir)..=(cy + ir) {
            for px in (cx - ir)..=(cx + ir) {
                let dx = (px - cx) as f32;
                let dy = (py - cy) as f32;
                let r = dx.hypot(dy);
                let d_rad = (r - radius).abs() - half_t;
                if d_rad >= 0.7 {
                    continue;
                }
                let mut ang = dy.atan2(dx);
                while ang < a0 {
                    ang += std::f32::consts::TAU;
                }
                if ang <= a1 {
                    self.blend_px(px, py, color, (0.5 - d_rad).clamp(0.0, 1.0));
                }
            }
        }
    }

    fn draw_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: f32, color: [u8; 3]) {
        let min_x = x0.min(x1) - 3;
        let max_x = x0.max(x1) + 3;
        let min_y = y0.min(y1) - 3;
        let max_y = y0.max(y1) + 3;
        let ax = x0 as f32;
        let ay = y0 as f32;
        let bx = x1 as f32 - ax;
        let by = y1 as f32 - ay;
        let len2 = (bx * bx + by * by).max(0.001);
        let half_t = thickness * 0.5;
        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let t = (((px as f32 - ax) * bx + (py as f32 - ay) * by) / len2).clamp(0.0, 1.0);
                let dist = ((px as f32 - (ax + bx * t)).hypot(py as f32 - (ay + by * t))) - half_t;
                if dist < 0.5 {
                    self.blend_px(px, py, color, (0.5 - dist).clamp(0.0, 1.0));
                }
            }
        }
    }

    fn draw_translucent_pill_rgba(
        &mut self,
        rect: Rect,
        r: f32,
        bg: [u8; 3],
        alpha: f32,
        border: [u8; 3],
    ) {
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = (rect.x + rect.w).min(self.w as i32);
        let y1 = (rect.y + rect.h).min(self.h as i32);
        let hw = rect.w as f32 * 0.5;
        let hh = rect.h as f32 * 0.5;
        let cx = rect.x as f32 + hw;
        let cy = rect.y as f32 + hh;
        let r = r.min(hw).min(hh);
        let bx = hw - r;
        let by = hh - r;
        let border_w = 1.4_f32;
        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r;
                if dist < 0.5 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    let border_cov = if dist > -border_w {
                        ((dist + border_w) / border_w).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    self.blend_px(px, py, bg, alpha * cov);
                    if border_cov > 0.01 {
                        self.blend_px(px, py, border, (alpha + 0.12).min(1.0) * cov * border_cov);
                    }
                }
            }
        }
    }

    fn blit_rgb_rounded(&mut self, dst: Rect, r: f32, src_w: u32, src_h: u32, src_rgb: &[u8]) {
        if src_w == 0 || src_h == 0 || dst.w <= 0 || dst.h <= 0 {
            return;
        }
        let expected = (src_w as usize)
            .saturating_mul(src_h as usize)
            .saturating_mul(3);
        if src_rgb.len() < expected {
            return;
        }
        let sw = src_w as usize;
        let sh = src_h as usize;
        let dw = dst.w as usize;
        let dh = dst.h as usize;
        let (cx, cy, bx, by, r_clamped) = rounded_rect_params(dst, r.max(0.0));
        let use_round = r > 0.0;
        let scale_x = sw as f32 / dw as f32;
        let scale_y = sh as f32 / dh as f32;
        for row in 0..dh {
            let py = dst.y + row as i32;
            if py < 0 || py >= self.h as i32 {
                continue;
            }
            let dy = if use_round {
                (py as f32 + 0.5 - cy).abs() - by
            } else {
                -1.0
            };
            let fy = ((row as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f32);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let wy1 = fy - y0 as f32;
            let wy0 = 1.0 - wy1;
            for col in 0..dw {
                let px = dst.x + col as i32;
                if px < 0 || px >= self.w as i32 {
                    continue;
                }
                let cov = if use_round {
                    let dx = (px as f32 + 0.5 - cx).abs() - bx;
                    let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r_clamped;
                    if dist >= 0.5 {
                        continue;
                    }
                    (0.5 - dist).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let fx = ((col as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f32);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(sw - 1);
                let wx1 = fx - x0 as f32;
                let wx0 = 1.0 - wx1;
                let i00 = (y0 * sw + x0) * 3;
                let i10 = (y0 * sw + x1) * 3;
                let i01 = (y1 * sw + x0) * 3;
                let i11 = (y1 * sw + x1) * 3;
                let w00 = wx0 * wy0;
                let w10 = wx1 * wy0;
                let w01 = wx0 * wy1;
                let w11 = wx1 * wy1;
                let sample = [
                    (src_rgb[i00] as f32 * w00
                        + src_rgb[i10] as f32 * w10
                        + src_rgb[i01] as f32 * w01
                        + src_rgb[i11] as f32 * w11)
                        .round()
                        .clamp(0.0, 255.0) as u8,
                    (src_rgb[i00 + 1] as f32 * w00
                        + src_rgb[i10 + 1] as f32 * w10
                        + src_rgb[i01 + 1] as f32 * w01
                        + src_rgb[i11 + 1] as f32 * w11)
                        .round()
                        .clamp(0.0, 255.0) as u8,
                    (src_rgb[i00 + 2] as f32 * w00
                        + src_rgb[i10 + 2] as f32 * w10
                        + src_rgb[i01 + 2] as f32 * w01
                        + src_rgb[i11 + 2] as f32 * w11)
                        .round()
                        .clamp(0.0, 255.0) as u8,
                ];
                if cov >= 0.999 {
                    let didx = (py as usize * self.w + px as usize) * 3;
                    self.rgb[didx..didx + 3].copy_from_slice(&sample);
                } else {
                    self.blend_px(px, py, sample, cov);
                }
            }
        }
    }

    fn draw_qr_modules(&mut self, x: i32, y: i32, box_px: i32, modules: usize, dark: &[bool]) {
        self.fill_rounded_rect(x, y, box_px, box_px, 10.0, [255, 255, 255]);
        if modules == 0 || dark.len() < modules * modules {
            return;
        }
        let quiet = 3;
        let total = modules as i32 + quiet * 2;
        let mod_px = (box_px / total).max(1);
        let used_px = total * mod_px;
        let ox = x + (box_px - used_px) / 2;
        let oy = y + (box_px - used_px) / 2;
        for my in 0..modules {
            for mx in 0..modules {
                if dark[my * modules + mx] {
                    self.fill_rect(
                        ox + (mx as i32 + quiet) * mod_px,
                        oy + (my as i32 + quiet) * mod_px,
                        mod_px,
                        mod_px,
                        [0, 0, 0],
                    );
                }
            }
        }
    }

    fn draw_qr_box(&mut self, x: i32, y: i32, box_px: i32, payload: &str) {
        if let Some(cache) = build_qr_cache(QrMode::Wifi, payload) {
            self.draw_qr_modules(x, y, box_px, cache.modules, &cache.dark);
        } else {
            self.fill_rounded_rect(x, y, box_px, box_px, 10.0, [255, 255, 255]);
        }
    }

    fn draw_text(
        &mut self,
        fonts: FontPair<'_>,
        px_size: f32,
        x: i32,
        baseline_y: i32,
        color: [u8; 3],
        text: &str,
    ) {
        let scale = PxScale::from(px_size);
        let scaled_p = fonts.primary.as_scaled(scale);
        let scaled_f = fonts.fallback.as_scaled(scale);
        let mut cursor_x = x as f32;
        let mut prev_glyph: Option<(bool, GlyphId)> = None;
        let mut prev_advance: f32 = 0.0;
        let mut has_upper_mark = false;
        let mut prev_sara_am = false;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            let (font, gid, is_fb) = resolve_glyph(fonts, ch);
            let scaled = if is_fb { &scaled_f } else { &scaled_p };
            let combining = is_thai_combining_mark(ch);
            if !combining {
                if let Some((prev_fb, prev_gid)) = prev_glyph {
                    if prev_fb == is_fb {
                        cursor_x += scaled.kern(prev_gid, gid);
                    }
                }
                has_upper_mark = false;
                prev_sara_am = ch == '\u{0E33}';
            }
            let sara_am_next = chars.peek() == Some(&'\u{0E33}');
            let (draw_x, draw_y) = if combining && is_thai_tone_mark(ch) && prev_sara_am {
                (
                    cursor_x - prev_advance * 0.42,
                    baseline_y as f32 - px_size * 0.24,
                )
            } else if combining && is_thai_tone_mark(ch) && (has_upper_mark || sara_am_next) {
                (cursor_x, baseline_y as f32 - px_size * 0.24)
            } else {
                (cursor_x, baseline_y as f32)
            };
            let glyph = gid.with_scale_and_position(scale, ab_glyph::point(draw_x, draw_y));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                outlined.draw(|gx, gy, cov| {
                    self.blend_px(
                        bounds.min.x as i32 + gx as i32,
                        bounds.min.y as i32 + gy as i32,
                        color,
                        cov,
                    );
                });
            }
            if combining {
                if is_thai_upper_mark(ch) {
                    has_upper_mark = true;
                }
            } else {
                let adv = scaled.h_advance(gid);
                cursor_x += adv;
                prev_advance = adv;
            }
            prev_glyph = Some((is_fb, gid));
        }
    }

    fn draw_keycap_glyph(&mut self, fonts: FontPair<'_>, rect: Rect, ch: char, color: [u8; 3]) {
        if !is_thai_combining_mark(ch) {
            let mut buf = [0u8; 4];
            let label = ch.encode_utf8(&mut buf);
            let px_size = if ch.is_ascii() { 18.0 } else { 19.5 };
            self.draw_text_centered(
                fonts,
                px_size,
                rect.x + rect.w / 2,
                rect.y + rect.h / 2 + 7,
                color,
                label,
            );
            return;
        }
        let cx = rect.x + rect.w / 2;
        let baseline_y = rect.y + 44;
        // Subtle 8-dot circular placeholder shows upper vs lower Thai vowel placement at a glance
        for step in 0..8 {
            let angle = (step as f32) * std::f32::consts::TAU / 8.0;
            let dx = (angle.cos() * 7.5).round() as i32;
            let dy = (angle.sin() * 7.5).round() as i32;
            self.blend_px(cx + dx, baseline_y - 7 + dy, [120, 120, 120], 0.85);
            self.blend_px(cx + dx + 1, baseline_y - 7 + dy, [120, 120, 120], 0.45);
        }
        let px_size = 26.0;
        let scale = PxScale::from(px_size);
        let (font, gid, _) = resolve_glyph(fonts, ch);
        let probe =
            gid.with_scale_and_position(scale, ab_glyph::point(cx as f32, baseline_y as f32));
        let shift_x = font
            .outline_glyph(probe)
            .map(|o| {
                let b = o.px_bounds();
                cx as f32 - (b.min.x + b.max.x) * 0.5
            })
            .unwrap_or(0.0);
        let glyph = gid.with_scale_and_position(
            scale,
            ab_glyph::point(cx as f32 + shift_x, baseline_y as f32),
        );
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                self.blend_px(
                    bounds.min.x as i32 + gx as i32,
                    bounds.min.y as i32 + gy as i32,
                    color,
                    cov,
                );
            });
        }
    }

    fn draw_text_centered(
        &mut self,
        fonts: FontPair<'_>,
        px_size: f32,
        center_x: i32,
        baseline_y: i32,
        color: [u8; 3],
        text: &str,
    ) {
        let w = measure_text(fonts, px_size, text);
        self.draw_text(
            fonts,
            px_size,
            center_x - (w * 0.5).round() as i32,
            baseline_y,
            color,
            text,
        );
    }
}

fn rounded_rect_params(rect: Rect, r: f32) -> (f32, f32, f32, f32, f32) {
    let hw = rect.w as f32 * 0.5;
    let hh = rect.h as f32 * 0.5;
    let cx = rect.x as f32 + hw;
    let cy = rect.y as f32 + hh;
    let r = r.min(hw).min(hh);
    (cx, cy, hw - r, hh - r, r)
}

#[inline]
#[allow(dead_code)]
fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

pub(crate) fn measure_text(fonts: FontPair<'_>, px_size: f32, text: &str) -> f32 {
    let scale = PxScale::from(px_size);
    let scaled_p = fonts.primary.as_scaled(scale);
    let scaled_f = fonts.fallback.as_scaled(scale);
    let mut w = 0.0;
    let mut prev: Option<(bool, GlyphId)> = None;
    for ch in text.chars() {
        let (_, gid, is_fb) = resolve_glyph(fonts, ch);
        let scaled = if is_fb { &scaled_f } else { &scaled_p };
        if let Some((prev_fb, p)) = prev {
            if prev_fb == is_fb {
                w += scaled.kern(p, gid);
            }
        }
        if !is_thai_combining_mark(ch) {
            w += scaled.h_advance(gid);
        }
        prev = Some((is_fb, gid));
    }
    w
}

/// Baseline H.264 encoder for the 800x480 Standby HUD backed by `openh264` (`BSD-2-Clause`).
pub struct HudVideoEncoder {
    encoder: Encoder,
    cached_yuv: Option<YUVBuffer>,
    cached_sps_pps: Vec<Bytes>,
}

impl HudVideoEncoder {
    pub fn new(fps: u32) -> Result<Self> {
        let fps = fps.clamp(1, 30);
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Off)
            .max_frame_rate(fps as f32)
            .enable_skip_frame(false)
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .set_multiple_thread_idc(1)
            .debug(false);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| anyhow!("openh264 init failed: {e}"))?;
        Ok(Self {
            encoder,
            cached_yuv: None,
            cached_sps_pps: Vec::new(),
        })
    }

    pub fn update_rgb(&mut self, rgb: &[u8]) -> Result<()> {
        if rgb.len() != HUD_W * HUD_H * 3 {
            return Err(anyhow!("unexpected HUD RGB buffer size {}", rgb.len()));
        }
        self.cached_yuv = Some(YUVBuffer::from_rgb_source(RgbSliceU8::new(
            rgb,
            (HUD_W, HUD_H),
        )));
        Ok(())
    }

    pub fn encode_next(&mut self, force_idr: bool, pts_90khz: u64) -> Result<Frame> {
        let yuv = self
            .cached_yuv
            .as_ref()
            .ok_or_else(|| anyhow!("HUD YUV buffer not initialized"))?;
        if force_idr {
            self.encoder.force_intra_frame();
        }
        let bs = self
            .encoder
            .encode(yuv)
            .map_err(|e| anyhow!("openh264 encode failed: {e}"))?;
        let annexb = Bytes::from(bs.to_vec());

        let nals = split_annexb(&annexb);
        let mut has_sps = false;
        let mut has_pps = false;
        let mut is_idr = false;
        for nal in &nals {
            match NalType::of(nal) {
                NalType::Sps => has_sps = true,
                NalType::Pps => has_pps = true,
                NalType::Idr => is_idr = true,
                _ => {}
            }
        }
        if has_sps && has_pps {
            self.cached_sps_pps = nals
                .iter()
                .filter(|n| matches!(NalType::of(n), NalType::Sps | NalType::Pps))
                .cloned()
                .collect();
        }
        let mut out_nals: Vec<Bytes> = Vec::with_capacity(nals.len() + 2);
        if is_idr && (!has_sps || !has_pps) && !self.cached_sps_pps.is_empty() {
            out_nals.extend(self.cached_sps_pps.iter().cloned());
        }
        out_nals.extend(nals);

        Ok(Frame {
            data: to_avcc(&out_nals),
            is_idr,
            pts_90khz,
        })
    }
}

/// Shared handle linking `carplay.rs` input/prime events to the running Standby HUD thread.
#[derive(Clone)]
pub struct HudHandle {
    state: Arc<(StdMutex<HudUiState>, Condvar)>,
    idr_requested: Arc<AtomicBool>,
    render_dirty: Arc<AtomicBool>,
}

impl HudHandle {
    fn new() -> Self {
        Self {
            state: Arc::new((StdMutex::new(HudUiState::default()), Condvar::new())),
            idr_requested: Arc::new(AtomicBool::new(true)),
            render_dirty: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn set_night_mode(&self, night: bool) {
        let (m, cv) = &*self.state;
        let changed = m.lock().unwrap().set_night_mode(night);
        if changed {
            self.render_dirty.store(true, Ordering::Relaxed);
            cv.notify_all();
        }
    }

    pub fn request_idr(&self) {
        self.idr_requested.store(true, Ordering::Relaxed);
        self.render_dirty.store(true, Ordering::Relaxed);
        self.state.1.notify_all();
    }

    /// Wake the encoder to emit an IDR from the already-cached frame without forcing a UI redraw.
    pub fn request_idr_only(&self) {
        self.idr_requested.store(true, Ordering::Relaxed);
        self.state.1.notify_all();
    }

    pub fn on_touch(
        &self,
        down: bool,
        x: u32,
        y: u32,
        max_x: u32,
        max_y: u32,
    ) -> Option<HudAction> {
        let now = Instant::now();
        let (m, cv) = &*self.state;
        let (changed, action) = m.lock().unwrap().on_touch(down, x, y, max_x, max_y, now);
        if changed || action.is_some() {
            self.render_dirty.store(true, Ordering::Relaxed);
            cv.notify_all();
        }
        action
    }

    pub fn open_home(&self) {
        let (m, cv) = &*self.state;
        {
            let mut ui = m.lock().unwrap();
            ui.page = HudPage::Main;
            ui.youtube_view = YoutubeView::Browse;
            ui.overlay_until = None;
            ui.yt_launch_grace_until = None;
            ui.yt_loading_preview = None;
            ui.yt_hold_pending = true;
            ui.restart_armed_until = None;
            ui.pressed = None;
        }
        self.render_dirty.store(true, Ordering::Relaxed);
        cv.notify_all();
    }

    pub fn open_youtube(&self) {
        let (m, cv) = &*self.state;
        {
            let mut ui = m.lock().unwrap();
            ui.page = HudPage::Youtube;
            ui.youtube_view = YoutubeView::Browse;
            ui.overlay_until = None;
            ui.yt_launch_grace_until = None;
            ui.yt_loading_preview = None;
            ui.yt_hold_pending = true;
            ui.restart_armed_until = None;
            ui.pressed = None;
        }
        self.render_dirty.store(true, Ordering::Relaxed);
        cv.notify_all();
    }

    pub fn open_youtube_overlay(&self) {
        let now = Instant::now();
        let (m, cv) = &*self.state;
        {
            let mut ui = m.lock().unwrap();
            ui.page = HudPage::Youtube;
            ui.youtube_view = YoutubeView::Overlay;
            ui.overlay_until = Some(now + YT_OVERLAY_DURATION);
            ui.yt_launch_grace_until = None;
            ui.yt_loading_preview = None;
            ui.yt_hold_pending = false;
            ui.restart_armed_until = None;
            ui.pressed = None;
        }
        self.render_dirty.store(true, Ordering::Relaxed);
        cv.notify_all();
    }

    pub fn set_feedback(&self, msg: impl Into<String>) {
        let (m, cv) = &*self.state;
        m.lock().unwrap().set_feedback(msg, Instant::now());
        self.render_dirty.store(true, Ordering::Relaxed);
        cv.notify_all();
    }

    pub fn execute_action(&self, action: HudAction, deps: &HudActionDeps) {
        match action {
            HudAction::SwitchQr(_) | HudAction::OpenDiagnostics | HudAction::CloseDiagnostics => {}
            HudAction::OpenHome => {
                if let Some(ref yt) = deps.youtube {
                    if yt.is_active() {
                        yt.hold_overlay();
                    }
                }
            }
            HudAction::OpenYoutube => {
                let mut should_search = false;
                let yt_online = deps.youtube.as_ref().is_some_and(|yt| yt.status().online);
                if !yt_online {
                    if let Some(ref bridge) = deps.aa {
                        if !bridge.status().bt_pan_connected {
                            bridge.trigger_bt_pan_connect();
                        }
                    }
                }
                if let Some(ref yt) = deps.youtube {
                    if yt.is_active() {
                        yt.hold_overlay();
                    }
                    let st = yt.status();
                    if st.online && !st.searching && st.results.is_empty() {
                        let (m, _) = &*self.state;
                        let mut ui = m.lock().unwrap();
                        if !ui.yt_initial_search_done {
                            ui.yt_initial_search_done = true;
                            should_search = true;
                        }
                    }
                    if should_search {
                        let _ = yt.send_cmd(YoutubeCmd::Search {
                            query: YT_INITIAL_QUERY.to_string(),
                        });
                    }
                }
            }
            HudAction::RetryBtPan => {
                if let Some(ref bridge) = deps.aa {
                    bridge.trigger_bt_pan_connect();
                    self.set_feedback("Connecting Bluetooth Tethering...");
                } else {
                    self.set_feedback("Bluetooth bridge unavailable");
                }
            }
            HudAction::CycleDisplayPreset => {
                let (nw, nh, nfps, ndpi, nmargin, cfg_snapshot, cfg_path) = {
                    let mut cfg = deps.config.blocking_lock();
                    let next = cycle_display_preset(
                        cfg.screen_w,
                        cfg.screen_h,
                        cfg.fps,
                        cfg.aa_dpi,
                        cfg.margin_px,
                    );
                    cfg.screen_w = next.0;
                    cfg.screen_h = next.1;
                    cfg.fps = next.2;
                    cfg.aa_dpi = next.3;
                    cfg.margin_px = next.4;
                    (
                        next.0,
                        next.1,
                        next.2,
                        next.3,
                        next.4,
                        cfg.clone(),
                        deps.config_path.clone(),
                    )
                };
                std::thread::Builder::new()
                    .name("cp2aa-cfg-save".into())
                    .spawn(move || {
                        if let Err(e) = cfg_snapshot.save(&cfg_path) {
                            tracing::warn!(
                                path = %cfg_path.display(),
                                "hud: cannot save display preset: {e}"
                            );
                        }
                    })
                    .ok();
                deps.shared.set_fps(nfps);
                if let Ok(mut aac) = deps.aa_cfg.lock() {
                    aac.width = nw;
                    aac.height = nh;
                    aac.fps = nfps;
                    aac.density = ndpi;
                    aac.margin_h = nmargin;
                }
                let can_reconnect = deps.aa.as_ref().is_some_and(|aa| {
                    aa.is_session_connected() || aa.status().bt_connected_device.is_some()
                });
                let now = Instant::now();
                {
                    let (m, cv) = &*self.state;
                    let mut ui = m.lock().unwrap();
                    ui.display_apply_at = if can_reconnect {
                        Some(now + DISPLAY_APPLY_DEBOUNCE)
                    } else {
                        None
                    };
                    cv.notify_all();
                }
                self.render_dirty.store(true, Ordering::Relaxed);
                let tag = if nmargin > 0 { "Right Rail" } else { "Full" };
                tracing::info!(
                    width = nw,
                    height = nh,
                    fps = nfps,
                    aa_dpi = ndpi,
                    margin_px = nmargin,
                    debounce_apply = can_reconnect,
                    "hud: cycled AA display preset"
                );
                if can_reconnect {
                    self.set_feedback(format!(
                        "Display: {nw}x{nh} {tag} ({ndpi}dpi) — applying in 2.5s"
                    ));
                } else {
                    self.set_feedback(format!("Display: {nw}x{nh} {tag} ({ndpi}dpi)"));
                }
            }
            HudAction::SaveSnapshot => {
                let logs = deps.logs.clone();
                let shared = deps.shared.clone();
                let hud = self.clone();
                std::thread::Builder::new()
                    .name("cp2aa-hud-snapshot".into())
                    .spawn(move || {
                        let bundle = diag::build_bundle(&logs, &shared.telemetry());
                        match std::fs::write(DEFAULT_SNAPSHOT_PATH, bundle) {
                            Ok(()) => {
                                tracing::info!(
                                    path = DEFAULT_SNAPSHOT_PATH,
                                    "hud: saved diagnostic snapshot"
                                );
                                hud.set_feedback("Saved CP2AA-SNAPSHOT.txt");
                            }
                            Err(e) => {
                                tracing::warn!(
                                    path = DEFAULT_SNAPSHOT_PATH,
                                    "hud: snapshot save failed: {e}"
                                );
                                hud.set_feedback("Snapshot write failed");
                            }
                        }
                    })
                    .ok();
            }
            HudAction::ToggleWifiBand => {
                let current = deps.shared.wifi_band();
                let next_band = if current.band.eq_ignore_ascii_case("5g") {
                    "2.4g"
                } else {
                    "5g"
                };
                self.set_feedback(format!("Switching Wi-Fi to {next_band}..."));
                let shared = deps.shared.clone();
                let hud = self.clone();
                std::thread::Builder::new()
                    .name("cp2aa-hud-band".into())
                    .spawn(move || {
                        let out = std::process::Command::new("/usr/local/sbin/cp2aa-wifi-band")
                            .args(["set", next_band])
                            .output();
                        match out {
                            Ok(res) if res.status.success() => {
                                let info = query_wifi_band();
                                shared.set_wifi_band(info.clone());
                                hud.set_feedback(format!(
                                    "Wi-Fi: {} (ch {})",
                                    info.band.to_uppercase(),
                                    info.channel
                                ));
                            }
                            Ok(res) => {
                                let err = String::from_utf8_lossy(&res.stderr);
                                tracing::warn!(
                                    band = next_band,
                                    status = %res.status,
                                    stderr = %err.trim(),
                                    "hud: wifi band switch failed"
                                );
                                hud.set_feedback("Wi-Fi band switch failed");
                            }
                            Err(e) => {
                                tracing::warn!(
                                    band = next_band,
                                    "hud: wifi band switch error: {e}"
                                );
                                hud.set_feedback("Wi-Fi band switch unavailable");
                            }
                        }
                    })
                    .ok();
            }
            HudAction::UpdateYoutubeEngine => {
                if let Some(ref yt) = deps.youtube {
                    match yt.send_cmd(YoutubeCmd::UpdateEngine) {
                        Ok(()) => self.set_feedback("Updating YouTube engine..."),
                        Err(e) => self.set_feedback(format!("Update failed: {e}")),
                    }
                } else {
                    self.set_feedback("YouTube engine unavailable");
                }
            }
            HudAction::ReturnToAndroidAuto => {
                if let Some(ref yt) = deps.youtube {
                    let _ = yt.send_cmd(YoutubeCmd::Stop);
                }
                let pending_apply = {
                    let (m, _) = &*self.state;
                    m.lock().unwrap().display_apply_at.take().is_some()
                };
                if let Some(ref bridge) = deps.aa {
                    bridge.send_input(AaInputCmd::SetYoutubeAudioActive(false));
                    if pending_apply && bridge.is_session_connected() {
                        bridge.send_input(AaInputCmd::RestartSession);
                        self.set_feedback("Applying display preset & returning to AA");
                    } else if pending_apply && bridge.status().bt_connected_device.is_some() {
                        bridge.trigger_wireless_reconnect();
                        self.set_feedback("Applying display preset & reconnecting AA");
                    } else {
                        bridge.send_input(AaInputCmd::SetVideoFocus { projected: true });
                        self.set_feedback("Returning to Android Auto");
                    }
                }
            }
            HudAction::YoutubeSearch(query) => {
                if let Some(ref yt) = deps.youtube {
                    if let Err(e) = yt.send_cmd(YoutubeCmd::Search { query }) {
                        self.set_feedback(format!("Search failed: {e}"));
                    }
                }
            }
            HudAction::YoutubePlayIndex(idx) => {
                if let Some(ref yt) = deps.youtube {
                    let st = yt.status();
                    if let Some(item) = st.results.get(idx) {
                        {
                            let (m, cv) = &*self.state;
                            let mut ui = m.lock().unwrap();
                            ui.yt_loading_preview = Some((
                                item.video_id.clone(),
                                item.title.clone(),
                                item.channel.clone(),
                            ));
                            self.render_dirty.store(true, Ordering::Relaxed);
                            cv.notify_all();
                        }
                        if let Err(e) = yt.send_cmd(YoutubeCmd::PlayVideo {
                            video_id: item.video_id.clone(),
                            title: item.title.clone(),
                            channel: item.channel.clone(),
                        }) {
                            self.set_feedback(format!("Play failed: {e}"));
                        }
                    } else {
                        let (m, cv) = &*self.state;
                        let mut ui = m.lock().unwrap();
                        ui.youtube_view = YoutubeView::Browse;
                        ui.overlay_until = None;
                        ui.yt_launch_grace_until = None;
                        ui.yt_loading_preview = None;
                        self.render_dirty.store(true, Ordering::Relaxed);
                        cv.notify_all();
                    }
                }
            }
            HudAction::YoutubeCycleQuality => {
                if let Some(ref yt) = deps.youtube {
                    let cur = yt.status().quality;
                    let next = match cur {
                        YoutubeQuality::Auto => YoutubeQuality::Smooth360p,
                        YoutubeQuality::Smooth360p => YoutubeQuality::Sharp480p,
                        YoutubeQuality::Sharp480p => YoutubeQuality::Auto,
                    };
                    if let Err(e) = yt.send_cmd(YoutubeCmd::SetQuality { quality: next }) {
                        self.set_feedback(format!("Quality change failed: {e}"));
                    } else {
                        self.set_feedback(format!("Quality: {}", next.label()));
                    }
                }
            }
            HudAction::YoutubePlayPause => {
                if let Some(ref yt) = deps.youtube {
                    let _ = yt.send_cmd(YoutubeCmd::PlayPause);
                }
            }
            HudAction::YoutubeSeekRel(delta_ms) => {
                if let Some(ref yt) = deps.youtube {
                    let _ = yt.send_cmd(YoutubeCmd::SeekRel { delta_ms });
                }
            }
            HudAction::YoutubeEnterFullscreen => {
                if let Some(ref yt) = deps.youtube {
                    let st = yt.status();
                    if st.active {
                        if let (Some(vid), Some(title), Some(channel)) =
                            (st.video_id, st.title, st.channel)
                        {
                            let (m, cv) = &*self.state;
                            let mut ui = m.lock().unwrap();
                            if ui.yt_loading_preview.is_none() {
                                ui.yt_loading_preview = Some((vid, title, channel));
                                self.render_dirty.store(true, Ordering::Relaxed);
                                cv.notify_all();
                            }
                        }
                        let _ = yt.send_cmd(YoutubeCmd::EnterFullscreen);
                    } else {
                        let (m, cv) = &*self.state;
                        let mut ui = m.lock().unwrap();
                        if ui.youtube_view == YoutubeView::Loading {
                            ui.youtube_view = YoutubeView::Browse;
                        }
                        ui.yt_launch_grace_until = None;
                        ui.yt_loading_preview = None;
                        self.render_dirty.store(true, Ordering::Relaxed);
                        cv.notify_all();
                    }
                }
            }
            HudAction::YoutubeStop => {
                if let Some(ref yt) = deps.youtube {
                    let _ = yt.send_cmd(YoutubeCmd::Stop);
                }
            }
            HudAction::YoutubeHoldOverlay => {
                if let Some(ref yt) = deps.youtube {
                    yt.hold_overlay();
                }
            }
            HudAction::RestartBridge => {
                tracing::warn!("hud: 2-tap Restart Bridge confirmed");
                let _ = deps.control.try_send(ControlCmd::SoftUsbReset);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct HudRenderSig {
    uptime_m: u64,
    ssid: String,
    password: String,
    webui_url: String,
    wifi_band: String,
    wifi_channel: u32,
    wifi_clients: u32,
    bt_ready: bool,
    bt_connected: bool,
    bt_pan_connected: bool,
    bt_pan_iface: Option<String>,
    bt_pan_last_error: Option<String>,
    dhcp_client_ip: Option<String>,
    aa_cert_installed: bool,
    aa_state: String,
    aa_session_connected: bool,
    aa_native_paused: bool,
    carplay_stage: String,
    phase: String,
    usb_role: String,
    usb_mode: String,
    temp_bucket: Option<i32>,
    diag_extra: Option<(u64, Option<i32>, usize, u64)>,
    screen_w: u32,
    screen_h: u32,
    aa_dpi: u32,
    margin_px: u32,
    fps: u32,
    night_mode: bool,
    qr_mode: QrMode,
    page: HudPage,
    youtube_view: YoutubeView,
    kb_lang: KeyboardLang,
    kb_shift: bool,
    yt_page: usize,
    yt_query_input: String,
    yt_loading_preview: Option<(String, String, String)>,
    yt_active: bool,
    yt_playing: bool,
    yt_loading: bool,
    yt_fullscreen: bool,
    yt_searching: bool,
    yt_video_id: Option<String>,
    yt_title: Option<String>,
    yt_quality: YoutubeQuality,
    yt_codec_label: String,
    yt_online: bool,
    yt_net_source: String,
    yt_updating: bool,
    yt_error: Option<String>,
    yt_pos_s: Option<u64>,
    yt_ov_secs: Option<u64>,
    yt_thumb_seq: u64,
    yt_results_sig: Vec<(String, bool)>,
    pressed: Option<HitTarget>,
    festival: FestivalTheme,
    anim_tick: u64,
    restart_secs: Option<u64>,
    display_apply_secs: Option<u64>,
    feedback: Option<String>,
}

impl HudRenderSig {
    fn from(snap: &HudSnapshot, ui: &HudUiState, now: Instant, started: Instant) -> Self {
        let diag = ui.page == HudPage::Diagnostics;
        let on_yt = ui.page == HudPage::Youtube;
        let on_ov = on_yt && ui.youtube_view == YoutubeView::Overlay;
        let temp_bucket = snap.cpu_temp_c.map(|c| {
            let scale = if diag { 10.0 } else { 2.0 };
            (c * scale).round() as i32
        });
        let diag_extra = diag.then(|| {
            (
                snap.aa_frames,
                snap.load_avg_1m.map(|l| (l * 100.0).round() as i32),
                snap.ring_depth,
                snap.ring_dropped,
            )
        });
        let feedback = ui
            .feedback
            .as_ref()
            .filter(|(_, until)| now < *until)
            .map(|(msg, _)| msg.clone());
        let yt_results_sig = if on_yt {
            snap.yt_results
                .iter()
                .map(|it| (it.video_id.clone(), it.thumb_rgb.is_some()))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            uptime_m: snap.uptime_s / 60,
            ssid: snap.ssid.clone(),
            password: snap.password.clone(),
            webui_url: snap.webui_url.clone(),
            wifi_band: snap.wifi_band.clone(),
            wifi_channel: snap.wifi_channel,
            wifi_clients: snap.wifi_clients,
            bt_ready: snap.bt_ready,
            bt_connected: snap.bt_connected,
            bt_pan_connected: snap.bt_pan_connected,
            bt_pan_iface: snap.bt_pan_iface.clone(),
            bt_pan_last_error: snap.bt_pan_last_error.clone(),
            dhcp_client_ip: snap.dhcp_client_ip.clone(),
            aa_cert_installed: snap.aa_cert_installed,
            aa_state: snap.aa_state.clone(),
            aa_session_connected: snap.aa_session_connected,
            aa_native_paused: snap.aa_native_paused,
            carplay_stage: snap.carplay_stage.clone(),
            phase: snap.phase.clone(),
            usb_role: snap.usb_role.clone(),
            usb_mode: snap.usb_mode.clone(),
            temp_bucket,
            diag_extra,
            screen_w: snap.screen_w,
            screen_h: snap.screen_h,
            aa_dpi: snap.aa_dpi,
            margin_px: snap.margin_px,
            fps: snap.fps,
            night_mode: ui.night_mode,
            qr_mode: ui.qr_mode,
            page: ui.page,
            youtube_view: ui.youtube_view,
            kb_lang: ui.kb_lang,
            kb_shift: ui.kb_shift,
            yt_page: ui.yt_page,
            yt_query_input: if on_yt {
                ui.yt_query_input.clone()
            } else {
                String::new()
            },
            yt_loading_preview: if on_yt && ui.youtube_view == YoutubeView::Loading {
                ui.yt_loading_preview.clone()
            } else {
                None
            },
            yt_active: snap.yt_active,
            yt_playing: snap.yt_playing,
            yt_loading: snap.yt_loading,
            yt_fullscreen: snap.yt_fullscreen,
            yt_searching: snap.yt_searching,
            yt_video_id: snap.yt_video_id.clone(),
            yt_title: snap.yt_title.clone(),
            yt_quality: snap.yt_quality,
            yt_codec_label: snap.yt_codec_label.clone(),
            yt_online: snap.yt_online,
            yt_net_source: snap.yt_net_source.clone(),
            yt_updating: snap.yt_updating,
            yt_error: snap.yt_error.clone(),
            yt_pos_s: on_ov.then_some(snap.yt_position_ms / 1000),
            yt_ov_secs: on_ov.then(|| ui.overlay_countdown_secs(now)).flatten(),
            yt_thumb_seq: if on_yt { snap.yt_thumb_seq } else { 0 },
            yt_results_sig,
            pressed: ui.pressed,
            festival: ui.festival_override,
            anim_tick: if ui.page == HudPage::Main {
                now.saturating_duration_since(started).as_millis() as u64
                    / ANIM_FRAME_INTERVAL.as_millis() as u64
            } else {
                0
            },
            restart_secs: ui.restart_countdown_secs(now),
            display_apply_secs: ui.display_apply_countdown_secs(now),
            feedback,
        }
    }
}

#[derive(Clone)]
pub struct HudActionDeps {
    pub shared: SharedState,
    pub logs: LogBus,
    pub config: Arc<AsyncMutex<Config>>,
    pub config_path: PathBuf,
    pub aa: Option<AaBridgeHandle>,
    pub aa_cfg: Arc<StdMutex<AaConfig>>,
    pub youtube: Option<YoutubeHandle>,
    pub control: mpsc::Sender<ControlCmd>,
}

const OFFLINE_OPPO_TIP: &str =
    "OPPO: Forget Wi-Fi OPi-CP2AA; enable BT Tethering + Internet access";

fn youtube_empty_subtext(snap: &HudSnapshot) -> (String, Option<&'static str>) {
    if !snap.yt_online {
        if let Some(ref pan_err) = snap.bt_pan_last_error {
            (format!("BT PAN: {pan_err}"), Some(OFFLINE_OPPO_TIP))
        } else if let Some(ref err) = snap.yt_error {
            (err.clone(), Some(OFFLINE_OPPO_TIP))
        } else {
            (OFFLINE_OPPO_TIP.into(), None)
        }
    } else if let Some(ref err) = snap.yt_error {
        (err.clone(), None)
    } else {
        (
            "Remote control & Thai typing also at http://192.168.50.1/".into(),
            None,
        )
    }
}

fn hud_should_encode_frame(
    phase: crate::state::SessionPhase,
    initial_idr_pushed: bool,
    ui_dirty: bool,
    idr_requested: bool,
) -> bool {
    matches!(
        phase,
        crate::state::SessionPhase::CarPlayActive | crate::state::SessionPhase::Youtube
    ) || !initial_idr_pushed
        || ui_dirty
        || idr_requested
}

fn hud_browse_auto_search(
    ui: &mut HudUiState,
    snap: &HudSnapshot,
    prev_yt_online: bool,
) -> Option<String> {
    if ui.page != HudPage::Youtube
        || ui.youtube_view != YoutubeView::Browse
        || !snap.yt_online
        || snap.yt_searching
        || !snap.yt_results.is_empty()
    {
        return None;
    }
    let just_came_online = !prev_yt_online;
    if just_came_online || !ui.yt_initial_search_done {
        ui.yt_initial_search_done = true;
        let q = if snap.yt_query.trim().is_empty() {
            YT_INITIAL_QUERY.to_string()
        } else {
            snap.yt_query.clone()
        };
        return Some(q);
    }
    None
}

fn hud_sync_youtube_view(ui: &mut HudUiState, snap: &HudSnapshot, now: Instant) -> bool {
    if ui.page != HudPage::Youtube {
        return false;
    }
    match ui.youtube_view {
        YoutubeView::Loading => {
            if snap.yt_active || snap.yt_loading {
                ui.yt_launch_grace_until = None;
            }
            if !snap.yt_active && !snap.yt_loading {
                if ui.yt_launch_grace_until.is_some_and(|u| now < u) {
                    return false;
                }
                ui.youtube_view = YoutubeView::Browse;
                ui.overlay_until = None;
                ui.yt_launch_grace_until = None;
                ui.yt_loading_preview = None;
                if let Some(ref err) = snap.yt_error {
                    ui.set_feedback(err.clone(), now);
                }
                return false;
            }
            if snap.yt_fullscreen {
                ui.yt_loading_preview = None;
            }
            false
        }
        YoutubeView::Overlay => {
            if !snap.yt_active && !snap.yt_loading {
                ui.youtube_view = YoutubeView::Browse;
                ui.overlay_until = None;
                ui.yt_launch_grace_until = None;
                ui.yt_loading_preview = None;
                if let Some(ref err) = snap.yt_error {
                    ui.set_feedback(err.clone(), now);
                }
                return false;
            }
            if snap.yt_loading && snap.yt_active {
                ui.overlay_until = Some(now + YT_OVERLAY_DURATION);
                return false;
            }
            snap.yt_active && snap.yt_playing && !snap.yt_loading && ui.take_expired_overlay(now)
        }
        YoutubeView::Browse | YoutubeView::Keyboard => false,
    }
}

pub fn spawn_hud(deps: HudActionDeps, ring: VideoRing, stop: Arc<AtomicBool>) -> HudHandle {
    let hud = HudHandle::new();
    let hud_worker = hud.clone();

    std::thread::Builder::new()
        .name("cp2aa-hud".into())
        .spawn(move || {
            let mut renderer = match HudRenderer::new() {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!("hud renderer init failed: {e:#}");
                    return;
                }
            };
            let fps = HUD_DEFAULT_FPS;
            let mut encoder = match HudVideoEncoder::new(fps) {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!("hud h264 encoder init failed: {e:#}");
                    return;
                }
            };

            let hostapd_path = Path::new(DEFAULT_HOSTAPD_CONF);
            deps.shared
                .set_phase(crate::state::SessionPhase::TestPattern);
            let started = Instant::now();
            let active_frame_dt = Duration::from_secs(1) / fps;
            let mut active_until = started;
            let mut last_idr_at = started - PERIODIC_IDR_INTERVAL;
            let mut last_sig: Option<HudRenderSig> = None;
            let mut last_pts = 0u64;
            let mut was_paused = false;
            let mut initial_idr_pushed = false;
            let mut prev_yt_online = false;

            tracing::info!(
                w = HUD_W,
                h = HUD_H,
                fps,
                "standby HUD H.264 encoder active"
            );

            while !stop.load(Ordering::Relaxed) {
                let aa_streaming = deps.aa.as_ref().is_some_and(AaBridgeHandle::is_streaming);
                let yt_video_active = deps
                    .youtube
                    .as_ref()
                    .is_some_and(YoutubeHandle::is_video_output_active);
                if aa_streaming || yt_video_active {
                    was_paused = true;
                    let (m, cv) = &*hud_worker.state;
                    let g = m.lock().unwrap();
                    let _ = cv.wait_timeout(g, Duration::from_millis(200));
                    continue;
                }
                if was_paused {
                    was_paused = false;
                    ring.set_active_source(VideoSource::TestPattern);
                    hud_worker.request_idr();
                }

                let now = Instant::now();
                let ui_dirty = hud_worker.render_dirty.swap(false, Ordering::Relaxed);
                if ui_dirty {
                    active_until = now + ACTIVE_UI_WINDOW;
                }

                let snap = collect_snapshot(&deps, hostapd_path);
                let mut ui_interactive = now < active_until;
                let mut trigger_hold_overlay = false;
                let auto_search_query;
                let trigger_enter_fullscreen;
                let trigger_display_apply;
                let ui_copy = {
                    let (m, _) = &*hud_worker.state;
                    let mut ui = m.lock().unwrap();
                    let _ = ui.tick_timers(now);
                    if ui.yt_hold_pending {
                        ui.yt_hold_pending = false;
                        trigger_hold_overlay = true;
                    }
                    trigger_display_apply = ui.take_due_display_apply(now);
                    ui.aa_session_connected = snap.aa_session_connected;
                    ui.yt_total_results = snap.yt_results.len();
                    ui.yt_active_or_loading = snap.yt_active || snap.yt_loading;
                    ui.show_yt_retry_net =
                        snap.yt_results.is_empty() && !snap.yt_searching && !snap.yt_online;
                    let max_page = snap.yt_results.len().saturating_sub(1) / YT_PAGE_SIZE;
                    ui.yt_page = ui.yt_page.min(max_page);

                    auto_search_query = hud_browse_auto_search(&mut ui, &snap, prev_yt_online);
                    trigger_enter_fullscreen = hud_sync_youtube_view(&mut ui, &snap, now);

                    ui_interactive |= ui.restart_armed_until.is_some();
                    ui_interactive |= ui.display_apply_at.is_some();
                    ui_interactive |= ui.page == HudPage::Youtube
                        && ui.youtube_view == YoutubeView::Overlay
                        && ui.overlay_until.is_some()
                        && snap.yt_playing
                        && !snap.yt_loading;
                    ui.clone()
                };
                prev_yt_online = snap.yt_online;

                if trigger_hold_overlay {
                    if let Some(ref yt) = deps.youtube {
                        if yt.is_active() {
                            yt.hold_overlay();
                        }
                    }
                }
                if let Some(query) = auto_search_query {
                    if let Some(ref yt) = deps.youtube {
                        let _ = yt.send_cmd(YoutubeCmd::Search { query });
                    }
                }
                if trigger_enter_fullscreen {
                    if let Some(ref yt) = deps.youtube {
                        let _ = yt.send_cmd(YoutubeCmd::EnterFullscreen);
                    }
                }
                if trigger_display_apply {
                    if let Some(ref aa) = deps.aa {
                        if aa.is_session_connected() {
                            aa.send_input(AaInputCmd::RestartSession);
                            hud_worker.set_feedback("Reconnecting AA with new display...");
                        } else if aa.status().bt_connected_device.is_some() {
                            aa.trigger_wireless_reconnect();
                            hud_worker.set_feedback("Connecting AA with new display...");
                        }
                    }
                }

                let idr_pending = hud_worker.idr_requested.load(Ordering::Relaxed);
                if !hud_should_encode_frame(
                    snap.raw_phase,
                    initial_idr_pushed,
                    ui_dirty,
                    idr_pending,
                ) {
                    let (m, cv) = &*hud_worker.state;
                    let g = m.lock().unwrap();
                    let _ = cv.wait_timeout(g, IDLE_FRAME_INTERVAL);
                    continue;
                }

                let sig = HudRenderSig::from(&snap, &ui_copy, now, started);
                let dirty =
                    ui_dirty || last_sig.as_ref() != Some(&sig) || encoder.cached_yuv.is_none();

                if dirty {
                    last_sig = Some(sig);
                    let rgb = renderer.render(&snap, &ui_copy, now);
                    if let Err(e) = encoder.update_rgb(rgb) {
                        tracing::warn!("hud yuv update error: {e:#}");
                    }
                }

                let periodic_idr = now.duration_since(last_idr_at) >= PERIODIC_IDR_INTERVAL;
                let force_idr = hud_worker.idr_requested.swap(false, Ordering::Relaxed)
                    || periodic_idr
                    || !initial_idr_pushed;
                if force_idr {
                    last_idr_at = now;
                }
                let elapsed_90khz = ((started.elapsed().as_micros() as u64) * 90) / 1000;
                let pts = elapsed_90khz.max(last_pts.saturating_add(1));
                last_pts = pts;

                match encoder.encode_next(force_idr, pts) {
                    Ok(frame) => {
                        initial_idr_pushed = true;
                        ring.push_from(VideoSource::TestPattern, frame);
                        deps.shared.count_frame();
                    }
                    Err(e) => tracing::warn!("hud h264 encode error: {e:#}"),
                }

                let wait_dt = if ui_interactive {
                    active_frame_dt
                } else if ui_copy.page == HudPage::Main {
                    ANIM_FRAME_INTERVAL
                } else {
                    IDLE_FRAME_INTERVAL
                };
                let (m, cv) = &*hud_worker.state;
                let g = m.lock().unwrap();
                let _ = cv.wait_timeout(g, wait_dt);
            }
        })
        .expect("spawn cp2aa-hud thread");

    hud
}

fn collect_snapshot(deps: &HudActionDeps, hostapd_path: &Path) -> HudSnapshot {
    let telem = deps.shared.telemetry();
    let (ssid, password) = read_hostapd_wifi(hostapd_path);
    let zones = read_thermal_zones();
    let max_temp = zones.into_iter().map(|(_, c)| c).reduce(f32::max);
    let dpi = deps.aa_cfg.lock().map(|c| c.density).unwrap_or(140);
    let (sw, sh, margin_px) = deps
        .aa_cfg
        .lock()
        .map(|c| (c.width, c.height, c.margin_h))
        .unwrap_or((800, 480, 80));
    let aa_live = deps.aa.as_ref().map(AaBridgeHandle::status);
    let (
        aa_cert_installed,
        aa_state,
        aa_frames,
        aa_session_connected,
        aa_native_paused,
        bt_pan_connected,
        bt_pan_iface,
        bt_pan_last_error,
    ) = match aa_live {
        Some(st) => (
            st.cert_installed,
            st.state,
            st.frames_forwarded,
            st.session_connected,
            st.native_paused,
            st.bt_pan_connected,
            st.bt_pan_iface,
            st.bt_pan_last_error,
        ),
        None => (
            telem.aa.cert_installed,
            telem.aa.state,
            telem.aa.frames_forwarded,
            telem.aa.session_connected,
            telem.aa.native_paused,
            telem.aa.bt_pan_connected,
            telem.aa.bt_pan_iface,
            telem.aa.bt_pan_last_error,
        ),
    };
    let yt: YoutubeState = deps
        .youtube
        .as_ref()
        .map(YoutubeHandle::status)
        .unwrap_or(telem.youtube);
    HudSnapshot {
        ssid,
        password,
        webui_url: DEFAULT_WEBUI_URL.into(),
        wifi_band: telem.wifi_band.band,
        wifi_channel: telem.wifi_band.channel,
        wifi_clients: count_wifi_clients(),
        bt_ready: telem.aa.bt_ready,
        bt_connected: telem.aa.bt_connected_device.is_some(),
        bt_pan_connected,
        bt_pan_iface,
        bt_pan_last_error,
        dhcp_client_ip: first_dhcp_client_ip().map(|ip| ip.to_string()),
        aa_cert_installed,
        aa_state,
        aa_frames,
        aa_session_connected,
        aa_native_paused,
        carplay_stage: telem.carplay_stage.unwrap_or_else(|| "idle".into()),
        phase: format!("{:?}", telem.phase),
        raw_phase: telem.phase,
        usb_role: format!("{:?}", telem.usb_role).to_lowercase(),
        usb_mode: telem.usb_mode.to_string(),
        cpu_temp_c: max_temp.or(telem.cpu_temp_c),
        load_avg_1m: read_loadavg_1m(),
        screen_w: sw,
        screen_h: sh,
        aa_dpi: dpi,
        margin_px,
        fps: telem.fps,
        ring_depth: telem.ring.depth,
        ring_dropped: telem.ring.dropped,
        uptime_s: telem.uptime_s,
        yt_active: yt.active,
        yt_playing: yt.playing,
        yt_loading: yt.loading,
        yt_searching: yt.searching,
        yt_fullscreen: yt.fullscreen_video,
        yt_video_id: yt.video_id,
        yt_title: yt.title,
        yt_channel: yt.channel,
        yt_duration_ms: yt.duration_ms,
        yt_position_ms: yt.position_ms,
        yt_quality: yt.quality,
        yt_codec_label: yt.codec_label,
        yt_online: yt.online,
        yt_net_source: yt.net_source,
        yt_updating: yt.updating_engine,
        yt_update_status: yt.update_status,
        yt_query: yt.query,
        yt_results: yt.results,
        yt_thumb_seq: yt.thumb_seq,
        yt_error: yt.last_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carplay_target::h264::parse_sps;

    #[test]
    fn hostapd_wifi_and_qr_escaping() {
        let dir = std::env::temp_dir().join(format!("cp2aa-hud-wifi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("hostapd.conf");
        std::fs::write(
            &conf,
            "# generated\ninterface=wlan0\nssid=MG3;Car:1\nwpa_passphrase=pass\\word\"1\n",
        )
        .unwrap();

        let (s, p) = read_hostapd_wifi(&conf);
        assert_eq!(s, "MG3;Car:1");
        assert_eq!(p, "pass\\word\"1");
        assert_eq!(
            format_wifi_qr(&s, &p),
            "WIFI:T:WPA;S:MG3\\;Car\\:1;P:pass\\\\word\\\"1;;"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn embedded_roboto_covers_all_hud_characters() {
        let reg = FontRef::try_from_slice(ROBOTO_REGULAR).unwrap();
        let bold = FontRef::try_from_slice(ROBOTO_BOLD).unwrap();
        let chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.:/-_&—°·?() ";
        for ch in chars.chars() {
            assert_ne!(reg.glyph_id(ch).0, 0, "Regular missing glyph {ch:?}");
            assert_ne!(bold.glyph_id(ch).0, 0, "Bold missing glyph {ch:?}");
        }
    }

    #[test]
    fn touch_controls_qr_diagnostics_and_two_tap_restart_confirm() {
        let mut ui = HudUiState::default();
        let t0 = Instant::now();

        // Tap Web UI toggle (x=103..178, y=74..104)
        let _ = ui.on_touch(true, 140, 88, 800, 480, t0);
        let (changed, act) = ui.on_touch(false, 140, 88, 800, 480, t0 + Duration::from_millis(40));
        assert!(changed);
        assert_eq!(act, Some(HudAction::SwitchQr(QrMode::WebUi)));
        assert_eq!(ui.qr_mode, QrMode::WebUi);

        // Tap Restart once (x=538..782, y=384..460) -> arms 5s timer without firing RestartBridge
        let _ = ui.on_touch(true, 660, 420, 800, 480, t0 + Duration::from_millis(100));
        let (changed, act) =
            ui.on_touch(false, 660, 420, 800, 480, t0 + Duration::from_millis(140));
        assert!(changed);
        assert_eq!(act, None);
        assert!(ui
            .restart_countdown_secs(t0 + Duration::from_millis(200))
            .is_some());

        // Second tap within 5s -> triggers RestartBridge
        let _ = ui.on_touch(true, 660, 420, 800, 480, t0 + Duration::from_secs(2));
        let (_, act) = ui.on_touch(false, 660, 420, 800, 480, t0 + Duration::from_secs(2));
        assert_eq!(act, Some(HudAction::RestartBridge));

        // Expiry disarm check + Diagnostics roundtrip (Health tile at x=278..522, y=384..460)
        let _ = ui.on_touch(true, 660, 420, 800, 480, t0 + Duration::from_secs(10));
        let (_, _) = ui.on_touch(false, 660, 420, 800, 480, t0 + Duration::from_secs(10));
        assert!(ui.restart_armed_until.is_some());
        assert!(ui.tick_timers(t0 + Duration::from_secs(16)));
        assert!(ui.restart_armed_until.is_none());

        let _ = ui.on_touch(true, 400, 420, 800, 480, t0 + Duration::from_secs(17));
        let (_, act) = ui.on_touch(false, 400, 420, 800, 480, t0 + Duration::from_secs(17));
        assert_eq!(act, Some(HudAction::OpenDiagnostics));
        assert_eq!(ui.page, HudPage::Diagnostics);

        // Near-miss tap observed in v0.8.6 car log (736, 105) must still hit DiagDone
        assert_eq!(ui.hit_test(730, 80), Some(HitTarget::DiagDone));
        let _ = ui.on_touch(true, 736, 105, 800, 480, t0 + Duration::from_secs(18));
        let (_, act) = ui.on_touch(false, 736, 105, 800, 480, t0 + Duration::from_secs(18));
        assert_eq!(act, Some(HudAction::CloseDiagnostics));
        assert_eq!(ui.page, HudPage::Main);

        // Tap Display Preset (x=18..262, y=384..460) -> emits CycleDisplayPreset
        let _ = ui.on_touch(true, 140, 420, 800, 480, t0 + Duration::from_secs(19));
        let (_, act) = ui.on_touch(false, 140, 420, 800, 480, t0 + Duration::from_secs(19));
        assert_eq!(act, Some(HudAction::CycleDisplayPreset));
        assert_eq!(
            cycle_display_preset(800, 480, 30, 140, 80),
            (800, 480, 30, 140, 0)
        );
        assert_eq!(
            cycle_display_preset(800, 480, 30, 140, 0),
            (1280, 720, 30, 200, 100)
        );
        assert_eq!(
            cycle_display_preset(1280, 720, 30, 200, 100),
            (1280, 720, 30, 220, 0)
        );
        assert_eq!(
            cycle_display_preset(1280, 720, 30, 220, 0),
            (800, 480, 30, 140, 80)
        );

        // Display apply debounce countdown + expiry
        let t_arm = t0 + Duration::from_secs(20);
        ui.display_apply_at = Some(t_arm + DISPLAY_APPLY_DEBOUNCE);
        assert_eq!(ui.display_apply_countdown_secs(t_arm), Some(3));
        assert!(!ui.take_due_display_apply(t_arm + Duration::from_secs(1)));
        assert_eq!(
            ui.display_apply_countdown_secs(t_arm + Duration::from_secs(2)),
            Some(1)
        );
        assert!(ui.take_due_display_apply(t_arm + DISPLAY_APPLY_DEBOUNCE));
        assert!(ui.display_apply_at.is_none());
    }

    #[test]
    fn renderer_and_openh264_produce_valid_800x480_baseline_avcc_frames() {
        let mut renderer = HudRenderer::new().unwrap();
        let snap = HudSnapshot {
            cpu_temp_c: Some(46.5),
            wifi_clients: 1,
            dhcp_client_ip: Some("192.168.50.101".into()),
            ..HudSnapshot::default()
        };
        let mut ui = HudUiState::default();
        let now = Instant::now();

        // Day vs Night pixels differ cleanly, MG3 hero decodes, and Right-Wing YouTube emblem renders crimson + white Play
        assert!(renderer.mg3_hero.is_some());
        assert!(renderer.mg3_hero_day.is_some());
        ui.set_night_mode(true);
        let night_top_left = {
            let rgb = renderer.render(&snap, &ui, now);
            assert_eq!(rgb.len(), HUD_W * HUD_H * 3);
            if std::env::var_os("CP2AA_DUMP_HUD_PPM").is_some() {
                let mut ppm = format!("P6\n{HUD_W} {HUD_H}\n255\n").into_bytes();
                ppm.extend_from_slice(rgb);
                let _ = std::fs::write("dist/hud-v0.8.17-night.ppm", ppm);
            }
            let crim_idx = (122 * HUD_W + 673) * 3;
            assert!(
                rgb[crim_idx] > 180 && rgb[crim_idx + 1] < 80 && rgb[crim_idx + 2] < 80,
                "expected crimson emblem at (673,122), got {:?}",
                &rgb[crim_idx..crim_idx + 3]
            );
            let play_idx = (122 * HUD_W + 699) * 3;
            assert_eq!(
                &rgb[play_idx..play_idx + 3],
                &[255, 255, 255],
                "expected crisp white Play triangle center at (699,122)"
            );
            [
                rgb[3 * 800 * 100 + 30],
                rgb[3 * 800 * 100 + 31],
                rgb[3 * 800 * 100 + 32],
            ]
        };
        ui.set_night_mode(false);
        let day_top_left = {
            let rgb = renderer.render(&snap, &ui, now);
            if std::env::var_os("CP2AA_DUMP_HUD_PPM").is_some() {
                let mut ppm = format!("P6\n{HUD_W} {HUD_H}\n255\n").into_bytes();
                ppm.extend_from_slice(rgb);
                let _ = std::fs::write("dist/hud-v0.8.17-day.ppm", ppm);
            }
            let crim_idx = (122 * HUD_W + 673) * 3;
            assert!(
                rgb[crim_idx] > 180 && rgb[crim_idx + 1] < 80 && rgb[crim_idx + 2] < 80,
                "expected crimson emblem in Day theme at (673,122), got {:?}",
                &rgb[crim_idx..crim_idx + 3]
            );
            let play_idx = (122 * HUD_W + 699) * 3;
            assert_eq!(
                &rgb[play_idx..play_idx + 3],
                &[255, 255, 255],
                "expected crisp white Play triangle center in Day theme at (699,122)"
            );
            [
                rgb[3 * 800 * 100 + 30],
                rgb[3 * 800 * 100 + 31],
                rgb[3 * 800 * 100 + 32],
            ]
        };
        assert_ne!(night_top_left, day_top_left);

        // Optional animated Christmas sequence dump (16 frames Night + 16 frames Day) for visual inspection
        if std::env::var_os("CP2AA_DUMP_HUD_PPM").is_some() {
            ui.festival_override = FestivalTheme::Christmas;
            for (tag, night) in [("night", true), ("day", false)] {
                ui.set_night_mode(night);
                for f in 0..16u64 {
                    let t = now + Duration::from_millis(f * 160);
                    let rgb = renderer.render(&snap, &ui, t);
                    let mut ppm = format!("P6\n{HUD_W} {HUD_H}\n255\n").into_bytes();
                    ppm.extend_from_slice(rgb);
                    let _ = std::fs::write(format!("dist/hud-anim-{tag}-{f:02}.ppm"), ppm);
                }
            }
            ui.festival_override = FestivalTheme::Auto;
            ui.set_night_mode(true);
            let _ = renderer.render(&snap, &ui, now);
        }

        let mut enc = HudVideoEncoder::new(15).unwrap();
        enc.update_rgb(&renderer.rgb).unwrap();
        let f0 = enc.encode_next(true, 0).unwrap();
        assert!(f0.is_idr);

        // Parse 4-byte BE AVCC length prefixes and validate SPS dimensions + profile
        let mut offset = 0usize;
        let mut sps_info = None;
        let mut nal_types = Vec::new();
        while offset + 4 <= f0.data.len() {
            let len = u32::from_be_bytes(f0.data[offset..offset + 4].try_into().unwrap()) as usize;
            offset += 4;
            let nal = &f0.data[offset..offset + len];
            let nt = NalType::of(nal);
            nal_types.push(nt);
            if nt == NalType::Sps {
                sps_info = parse_sps(nal);
            }
            offset += len;
        }
        assert_eq!(offset, f0.data.len());
        assert!(nal_types.contains(&NalType::Sps));
        assert!(nal_types.contains(&NalType::Pps));
        assert!(nal_types.contains(&NalType::Idr));
        let info = sps_info.expect("SPS parsed");
        assert_eq!(info.profile_idc, 66);
        assert_eq!(info.width, 800);
        assert_eq!(info.height, 480);

        // Subsequent non-forced P-frame works monotonically
        let f1 = enc.encode_next(false, 6000).unwrap();
        assert!(!f1.is_idr);
        assert!(!f1.data.is_empty());
    }

    #[test]
    fn diagnostics_wifi_band_toggle_and_youtube_status_render() {
        let mut ui = HudUiState::default();
        let t0 = Instant::now();

        // Enter Diagnostics page (Health tile x=278..522, y=384..460)
        let _ = ui.on_touch(true, 400, 420, 800, 480, t0);
        let (_, act) = ui.on_touch(false, 400, 420, 800, 480, t0 + Duration::from_millis(30));
        assert_eq!(act, Some(HudAction::OpenDiagnostics));
        assert_eq!(ui.page, HudPage::Diagnostics);

        // Tap Wi-Fi Band toggle button inside RECT_DIAG_WIFI_BAND (x: 284..468, y: 394..430)
        let _ = ui.on_touch(true, 420, 412, 800, 480, t0 + Duration::from_secs(1));
        let (changed, act) =
            ui.on_touch(false, 420, 412, 800, 480, t0 + Duration::from_millis(1040));
        assert!(changed);
        assert_eq!(act, Some(HudAction::ToggleWifiBand));
        assert_eq!(ui.page, HudPage::Diagnostics);

        // Tap Retry BT Net inside RECT_DIAG_RETRY_PAN (x: 476..624, y: 394..430)
        let _ = ui.on_touch(true, 550, 412, 800, 480, t0 + Duration::from_millis(1100));
        let (changed, act) =
            ui.on_touch(false, 550, 412, 800, 480, t0 + Duration::from_millis(1140));
        assert!(changed);
        assert_eq!(act, Some(HudAction::RetryBtPan));

        // Tap Update YouTube inside RECT_DIAG_UPDATE_YT (x: 632..780, y: 394..430)
        let _ = ui.on_touch(true, 680, 412, 800, 480, t0 + Duration::from_millis(1200));
        let (changed, act) =
            ui.on_touch(false, 680, 412, 800, 480, t0 + Duration::from_millis(1240));
        assert!(changed);
        assert_eq!(act, Some(HudAction::UpdateYoutubeEngine));

        let mut renderer = HudRenderer::new().unwrap();
        let base_snap = HudSnapshot::default();
        let active_snap = HudSnapshot {
            wifi_band: "5g".into(),
            wifi_channel: 149,
            bt_ready: true,
            bt_connected: true,
            bt_pan_connected: true,
            bt_pan_iface: Some("bnep0".into()),
            yt_online: true,
            yt_net_source: "BT Tethering".into(),
            yt_active: true,
            yt_playing: true,
            ..HudSnapshot::default()
        };
        let base_rgb = renderer
            .render(&base_snap, &ui, t0 + Duration::from_secs(2))
            .to_vec();
        assert!(renderer
            .cached_qr
            .as_ref()
            .is_some_and(|c| c.mode == QrMode::Wifi));
        let active_rgb = renderer
            .render(&active_snap, &ui, t0 + Duration::from_secs(2))
            .to_vec();
        assert_eq!(base_rgb.len(), HUD_W * HUD_H * 3);
        assert_ne!(base_rgb, active_rgb);
    }

    #[test]
    fn minute_uptime_cert_missing_badge_and_idr_only() {
        assert_eq!(format_uptime(0), "0m");
        assert_eq!(format_uptime(59), "0m");
        assert_eq!(format_uptime(65), "1m");
        assert_eq!(format_uptime(3665), "1h 01m");

        let mut snap = HudSnapshot {
            wifi_clients: 1,
            aa_cert_installed: false,
            aa_state: "waiting_for_cert".into(),
            ..HudSnapshot::default()
        };
        assert_eq!(status_badge(&snap, &NIGHT_PALETTE).0, "AA CERT MISSING");

        snap.aa_cert_installed = true;
        snap.aa_state = "waiting_for_phone".into();
        snap.bt_pan_connected = true;
        assert_eq!(status_badge(&snap, &NIGHT_PALETTE).0, "BT TETHERING READY");

        snap.bt_pan_connected = false;
        assert_eq!(status_badge(&snap, &NIGHT_PALETTE).0, "WI-FI CLIENT READY");

        snap.aa_native_paused = true;
        assert_eq!(status_badge(&snap, &NIGHT_PALETTE).0, "AA PAUSED (IN MENU)");

        let handle = HudHandle::new();
        handle.render_dirty.store(false, Ordering::Relaxed);
        handle.idr_requested.store(false, Ordering::Relaxed);
        handle.request_idr_only();
        assert!(handle.idr_requested.load(Ordering::Relaxed));
        assert!(!handle.render_dirty.load(Ordering::Relaxed));

        let now = Instant::now();
        let ui = HudUiState::default();
        let s1 = HudSnapshot {
            uptime_s: 61,
            ..snap.clone()
        };
        let s2 = HudSnapshot {
            uptime_s: 119,
            ..snap.clone()
        };
        let s3 = HudSnapshot {
            uptime_s: 120,
            ..snap
        };
        assert_eq!(
            HudRenderSig::from(&s1, &ui, now, now),
            HudRenderSig::from(&s2, &ui, now, now)
        );
        assert_ne!(
            HudRenderSig::from(&s2, &ui, now, now),
            HudRenderSig::from(&s3, &ui, now, now)
        );
    }

    #[test]
    fn thai_font_fallback_combining_marks_and_translucent_pill_blit() {
        let mut renderer = HudRenderer::new().unwrap();
        let bold = renderer.fonts.bold();
        let (_, gid_a, fb_a) = resolve_glyph(bold, 'A');
        assert!(!fb_a);
        assert_ne!(gid_a.0, 0);

        let (_, gid_ko, fb_ko) = resolve_glyph(bold, 'ก');
        assert!(fb_ko);
        assert_ne!(gid_ko.0, 0);

        let w_base = measure_text(bold, 16.0, "ก");
        let w_marks = measure_text(bold, 16.0, "กี้");
        assert!(
            (w_base - w_marks).abs() < 0.01,
            "Thai combining marks must consume zero horizontal advance (base={w_base}, marks={w_marks})"
        );

        let thumb_bytes = vec![220u8; 192 * 108 * 3];
        let snap = HudSnapshot {
            aa_session_connected: true,
            yt_online: true,
            yt_net_source: "BT Tethering".into(),
            yt_results: vec![YoutubeItem {
                video_id: "dQw4w9WgXcQ".into(),
                title: "เพลงไทย กี้ น้ำ ฟังสบาย".into(),
                channel: "ช่องเพลงไทย".into(),
                duration_text: "LIVE".into(),
                thumb_rgb: Some(Arc::new((192, 108, thumb_bytes))),
            }],
            ..HudSnapshot::default()
        };
        let ui = HudUiState {
            page: HudPage::Youtube,
            youtube_view: YoutubeView::Browse,
            aa_session_connected: true,
            yt_total_results: 1,
            ..HudUiState::default()
        };
        let rgb = renderer.render(&snap, &ui, Instant::now());

        // 0) YouTube page uses #0F0F0F dark backdrop without generic OPi header
        let hdr_idx = (10 * HUD_W + 6) * 3;
        assert_eq!(&rgb[hdr_idx..hdr_idx + 3], &YT_BG);

        // 1) Blitted 192x108 thumbnail dynamically scales into 184x104 at RECT_YT_CARDS[0]+(12,12) -> (30, 116)
        let t_idx = ((116 + 20) * HUD_W + (30 + 20)) * 3;
        assert_eq!(&rgb[t_idx..t_idx + 3], &[220, 220, 220]);

        // 2) Translucent [ < Android Auto ] pill at bottom-right (x=600, y=452) blends above #0F0F0F backdrop
        let p_idx = (452 * HUD_W + 600) * 3;
        assert!(rgb[p_idx + 2] > YT_BG[2]);

        // 3) Thai title region at text_x = 18 + 206 = 224 (x=224..380, y=116..158) contains lit text pixels
        let mut lit = 0usize;
        for py in 116..158 {
            for px in 224..380 {
                let i = (py * HUD_W + px) * 3;
                if rgb[i] > 120 {
                    lit += 1;
                }
            }
        }
        assert!(lit > 10, "expected rendered Thai title pixels, found {lit}");

        // 4) Loading Theater renders 224x126 rounded preview thumbnail at (288, 102)
        let loading_ui = HudUiState {
            page: HudPage::Youtube,
            youtube_view: YoutubeView::Loading,
            yt_loading_preview: Some((
                "dQw4w9WgXcQ".into(),
                "เพลงไทย กี้ น้ำ ฟังสบาย".into(),
                "ช่องเพลงไทย".into(),
            )),
            ..HudUiState::default()
        };
        let loading_rgb = renderer.render(&snap, &loading_ui, Instant::now());
        let l_idx = ((102 + 12) * HUD_W + (288 + 12)) * 3;
        assert_eq!(&loading_rgb[l_idx..l_idx + 3], &[220, 220, 220]);

        // 5) Overlay Cinema renders cleanly with 112x63 thumbnail at (30, 24)
        let mut ov_snap = snap.clone();
        ov_snap.yt_active = true;
        ov_snap.yt_playing = true;
        ov_snap.yt_video_id = Some("dQw4w9WgXcQ".into());
        ov_snap.yt_title = Some("เพลงไทย กี้ น้ำ ฟังสบาย".into());
        ov_snap.yt_duration_ms = 252_000;
        ov_snap.yt_position_ms = 84_000;
        let ov_ui = HudUiState {
            page: HudPage::Youtube,
            youtube_view: YoutubeView::Overlay,
            ..HudUiState::default()
        };
        let ov_rgb = renderer.render(&ov_snap, &ov_ui, Instant::now());
        let o_idx = ((24 + 12) * HUD_W + (30 + 12)) * 3;
        assert_eq!(&ov_rgb[o_idx..o_idx + 3], &[220, 220, 220]);
    }

    #[test]
    fn youtube_browse_keyboard_loading_overlay_and_aa_return_bubble_touch_routing() {
        let mut ui = HudUiState::default();
        let t0 = Instant::now();

        // Bottom-right should NOT hit AaReturnBubble when aa_session_connected == false
        let _ = ui.on_touch(true, 678, 452, 800, 480, t0);
        let (_, act) = ui.on_touch(false, 678, 452, 800, 480, t0 + Duration::from_millis(20));
        assert_eq!(act, None);

        // Tap CardYoutube CTA (697, 323) and emblem (697, 122) on Home -> both open HudPage::Youtube (Browse)
        let _ = ui.on_touch(true, 697, 323, 800, 480, t0 + Duration::from_millis(35));
        let (_, act) = ui.on_touch(false, 697, 323, 800, 480, t0 + Duration::from_millis(45));
        assert_eq!(act, Some(HudAction::OpenYoutube));
        assert_eq!(ui.page, HudPage::Youtube);
        ui.page = HudPage::Main;

        let _ = ui.on_touch(true, 697, 122, 800, 480, t0 + Duration::from_millis(50));
        let (_, act) = ui.on_touch(false, 697, 122, 800, 480, t0 + Duration::from_millis(70));
        assert_eq!(act, Some(HudAction::OpenYoutube));
        assert_eq!(ui.page, HudPage::Youtube);
        assert_eq!(ui.youtube_view, YoutubeView::Browse);

        // Tap chip 1 ("ข่าวสด" at x=303, y=75) -> YoutubeSearch("ข่าวสด")
        let _ = ui.on_touch(true, 303, 75, 800, 480, t0 + Duration::from_millis(100));
        let (_, act) = ui.on_touch(false, 303, 75, 800, 480, t0 + Duration::from_millis(120));
        assert_eq!(act, Some(HudAction::YoutubeSearch("ข่าวสด".into())));

        // Tap Search Bar (340, 30) -> switches to Keyboard (defaults to Thai)
        let _ = ui.on_touch(true, 340, 30, 800, 480, t0 + Duration::from_millis(150));
        let (_, act) = ui.on_touch(false, 340, 30, 800, 480, t0 + Duration::from_millis(170));
        assert_eq!(act, None);
        assert_eq!(ui.youtube_view, YoutubeView::Keyboard);
        assert_eq!(ui.kb_lang, KeyboardLang::Thai);
        assert!(!ui.kb_shift);

        // Clear (269, 385)
        let _ = ui.on_touch(true, 269, 385, 800, 480, t0 + Duration::from_millis(200));
        let (_, _) = ui.on_touch(false, 269, 385, 800, 480, t0 + Duration::from_millis(205));
        assert!(ui.yt_query_input.is_empty());

        // Thai Normal row 2 col 2 = 'ก' at center (176, 239)
        let _ = ui.on_touch(true, 176, 239, 800, 480, t0 + Duration::from_millis(210));
        let (_, _) = ui.on_touch(false, 176, 239, 800, 480, t0 + Duration::from_millis(215));
        assert_eq!(ui.yt_query_input, "ก");

        // KbShift (66, 385) -> row 2 col 2 becomes 'ฏ', then Shift auto-unshifts
        let _ = ui.on_touch(true, 66, 385, 800, 480, t0 + Duration::from_millis(220));
        let (_, _) = ui.on_touch(false, 66, 385, 800, 480, t0 + Duration::from_millis(225));
        assert!(ui.kb_shift);
        let _ = ui.on_touch(true, 176, 239, 800, 480, t0 + Duration::from_millis(230));
        let (_, _) = ui.on_touch(false, 176, 239, 800, 480, t0 + Duration::from_millis(235));
        assert_eq!(ui.yt_query_input, "กฏ");
        assert!(!ui.kb_shift);

        // KbLang (170, 385) -> English QWERTY Normal + Shift
        let _ = ui.on_touch(true, 170, 385, 800, 480, t0 + Duration::from_millis(240));
        let (_, _) = ui.on_touch(false, 170, 385, 800, 480, t0 + Duration::from_millis(245));
        assert_eq!(ui.kb_lang, KeyboardLang::English);
        // English row 2 col 0 = 'a' at center (48, 239)
        let _ = ui.on_touch(true, 48, 239, 800, 480, t0 + Duration::from_millis(250));
        let (_, _) = ui.on_touch(false, 48, 239, 800, 480, t0 + Duration::from_millis(255));
        let _ = ui.on_touch(true, 66, 385, 800, 480, t0 + Duration::from_millis(260));
        let (_, _) = ui.on_touch(false, 66, 385, 800, 480, t0 + Duration::from_millis(265));
        let _ = ui.on_touch(true, 48, 239, 800, 480, t0 + Duration::from_millis(270));
        let (_, _) = ui.on_touch(false, 48, 239, 800, 480, t0 + Duration::from_millis(275));
        assert_eq!(ui.yt_query_input, "กฏaA");

        // Go button at (726, 30) -> triggers search
        let _ = ui.on_touch(true, 726, 30, 800, 480, t0 + Duration::from_millis(280));
        let (_, act) = ui.on_touch(false, 726, 30, 800, 480, t0 + Duration::from_millis(285));
        assert_eq!(act, Some(HudAction::YoutubeSearch("กฏaA".into())));
        assert_eq!(ui.youtube_view, YoutubeView::Browse);

        // Populate 6 results -> paginate + tap card 0 on page 2 (= index 4) -> enters Loading immediately!
        ui.yt_total_results = 6;
        let _ = ui.on_touch(true, 298, 452, 800, 480, t0 + Duration::from_millis(290));
        let (_, _) = ui.on_touch(false, 298, 452, 800, 480, t0 + Duration::from_millis(295));
        assert_eq!(ui.yt_page, 1);

        let _ = ui.on_touch(true, 200, 179, 800, 480, t0 + Duration::from_millis(300));
        let (_, act) = ui.on_touch(false, 200, 179, 800, 480, t0 + Duration::from_millis(305));
        assert_eq!(act, Some(HudAction::YoutubePlayIndex(4)));
        assert_eq!(ui.youtube_view, YoutubeView::Loading);
        assert!(ui.yt_launch_grace_until.is_some());

        // Tap Loading Cancel (< กลับรายการ at (90, 38)) -> Browse + YoutubeStop
        let _ = ui.on_touch(true, 90, 38, 800, 480, t0 + Duration::from_millis(320));
        let (_, act) = ui.on_touch(false, 90, 38, 800, 480, t0 + Duration::from_millis(330));
        assert_eq!(act, Some(HudAction::YoutubeStop));
        assert_eq!(ui.youtube_view, YoutubeView::Browse);
        assert!(ui.yt_launch_grace_until.is_none());

        // Tapping YtOpenPlayer (560, 30) does nothing when yt_active_or_loading == false;
        // when true -> enters Loading + emits YoutubeEnterFullscreen
        let _ = ui.on_touch(true, 560, 30, 800, 480, t0 + Duration::from_secs(1));
        let (_, act) = ui.on_touch(false, 560, 30, 800, 480, t0 + Duration::from_secs(1));
        assert_eq!(act, None);

        ui.yt_active_or_loading = true;
        let _ = ui.on_touch(true, 560, 30, 800, 480, t0 + Duration::from_secs(1));
        let (_, act) = ui.on_touch(false, 560, 30, 800, 480, t0 + Duration::from_secs(1));
        assert_eq!(act, Some(HudAction::YoutubeEnterFullscreen));
        assert_eq!(ui.youtube_view, YoutubeView::Loading);

        // From Overlay: OvSearch (108, 381) -> Browse + HoldOverlay; OvFullscreen (310, 381) -> Loading + EnterFullscreen
        ui.youtube_view = YoutubeView::Overlay;
        ui.overlay_until = Some(t0 + Duration::from_secs(6));
        assert!(ui
            .overlay_countdown_secs(t0 + Duration::from_secs(2))
            .is_some());
        let _ = ui.on_touch(true, 108, 381, 800, 480, t0 + Duration::from_secs(2));
        let (_, act) = ui.on_touch(false, 108, 381, 800, 480, t0 + Duration::from_secs(2));
        assert_eq!(act, Some(HudAction::YoutubeHoldOverlay));
        assert_eq!(ui.youtube_view, YoutubeView::Browse);
        assert!(ui.overlay_until.is_none());

        ui.youtube_view = YoutubeView::Overlay;
        ui.overlay_until = Some(t0 + Duration::from_secs(6));
        let _ = ui.on_touch(true, 310, 381, 800, 480, t0 + Duration::from_secs(2));
        let (_, act) = ui.on_touch(false, 310, 381, 800, 480, t0 + Duration::from_secs(2));
        assert_eq!(act, Some(HudAction::YoutubeEnterFullscreen));
        assert_eq!(ui.youtube_view, YoutubeView::Loading);

        ui.youtube_view = YoutubeView::Overlay;
        let _ = ui.on_touch(true, 691, 381, 800, 480, t0 + Duration::from_secs(3));
        let (_, act) = ui.on_touch(false, 691, 381, 800, 480, t0 + Duration::from_secs(3));
        assert_eq!(act, Some(HudAction::YoutubeHoldOverlay));
        assert_eq!(ui.page, HudPage::Main);
        assert!(ui.overlay_until.is_none());

        // HudHandle::open_home returns to Main & sets hold flag; open_youtube goes to Youtube Browse
        let h = HudHandle::new();
        h.open_youtube();
        {
            let guard = h.state.0.lock().unwrap();
            assert_eq!(guard.page, HudPage::Youtube);
            assert_eq!(guard.youtube_view, YoutubeView::Browse);
            assert!(guard.yt_hold_pending);
        }
        h.open_home();
        {
            let guard = h.state.0.lock().unwrap();
            assert_eq!(guard.page, HudPage::Main);
            assert_eq!(guard.youtube_view, YoutubeView::Browse);
            assert!(guard.yt_hold_pending);
            assert!(guard.overlay_until.is_none());
        }

        // Empty KbGo stays on Keyboard with feedback toast
        ui.page = HudPage::Youtube;
        ui.youtube_view = YoutubeView::Keyboard;
        ui.yt_query_input.clear();
        let _ = ui.on_touch(true, 726, 30, 800, 480, t0 + Duration::from_secs(6));
        let (changed, act) = ui.on_touch(false, 726, 30, 800, 480, t0 + Duration::from_secs(6));
        assert!(changed);
        assert_eq!(act, None);
        assert_eq!(ui.youtube_view, YoutubeView::Keyboard);
        assert_eq!(
            ui.feedback.as_ref().map(|(m, _)| m.as_str()),
            Some("กรุณาพิมพ์คำค้นหาก่อน")
        );

        // YtRetryNet hits at (400, 340) when offline empty banner is active
        ui.youtube_view = YoutubeView::Browse;
        ui.show_yt_retry_net = true;
        let _ = ui.on_touch(true, 400, 340, 800, 480, t0 + Duration::from_secs(6));
        let (_, act) = ui.on_touch(false, 400, 340, 800, 480, t0 + Duration::from_secs(6));
        assert_eq!(act, Some(HudAction::RetryBtPan));

        // When aa_session_connected == true, tapping AaReturnBubble triggers ReturnToAndroidAuto
        ui.aa_session_connected = true;
        let _ = ui.on_touch(true, 678, 452, 800, 480, t0 + Duration::from_secs(6));
        let (_, act) = ui.on_touch(false, 678, 452, 800, 480, t0 + Duration::from_secs(6));
        assert_eq!(act, Some(HudAction::ReturnToAndroidAuto));
        assert_eq!(ui.page, HudPage::Main);
    }

    #[test]
    fn loading_grace_and_overlay_sync_retry_on_online_and_gate_standby_encode() {
        let now = Instant::now();
        let mut loading_ui = HudUiState {
            page: HudPage::Youtube,
            youtube_view: YoutubeView::Loading,
            yt_launch_grace_until: Some(now + YT_LAUNCH_GRACE),
            yt_loading_preview: Some(("vid1".into(), "เพลงฮิต".into(), "Ch".into())),
            ..HudUiState::default()
        };
        let idle_snap = HudSnapshot {
            yt_active: false,
            yt_loading: false,
            yt_error: Some("stream failed".into()),
            ..HudSnapshot::default()
        };
        // Within 2s launch grace window, async worker lag must NOT drop Loading back to Browse
        assert!(!hud_sync_youtube_view(
            &mut loading_ui,
            &idle_snap,
            now + Duration::from_millis(500)
        ));
        assert_eq!(loading_ui.youtube_view, YoutubeView::Loading);

        // Once grace window elapses with still-inactive playback, fall back to Browse + show error toast
        assert!(!hud_sync_youtube_view(
            &mut loading_ui,
            &idle_snap,
            now + YT_LAUNCH_GRACE
        ));
        assert_eq!(loading_ui.youtube_view, YoutubeView::Browse);
        assert!(loading_ui.yt_loading_preview.is_none());
        assert_eq!(
            loading_ui.feedback.as_ref().map(|(m, _)| m.as_str()),
            Some("stream failed")
        );

        // HudRenderSig stays invariant on position ticks during Loading (no spinner CPU churn)
        loading_ui.youtube_view = YoutubeView::Loading;
        let p1 = HudSnapshot {
            yt_loading: true,
            yt_position_ms: 1_000,
            ..HudSnapshot::default()
        };
        let p2 = HudSnapshot {
            yt_loading: true,
            yt_position_ms: 2_000,
            ..HudSnapshot::default()
        };
        assert_eq!(
            HudRenderSig::from(&p1, &loading_ui, now, now),
            HudRenderSig::from(&p2, &loading_ui, now, now)
        );

        let mut ui = HudUiState {
            page: HudPage::Youtube,
            youtube_view: YoutubeView::Overlay,
            overlay_until: Some(now + YT_OVERLAY_DURATION),
            ..HudUiState::default()
        };
        let err_snap = HudSnapshot {
            yt_active: false,
            yt_loading: false,
            yt_error: Some("No internet — turn on Bluetooth Tethering on phone".into()),
            ..HudSnapshot::default()
        };
        assert!(!hud_sync_youtube_view(&mut ui, &err_snap, now));
        assert_eq!(ui.youtube_view, YoutubeView::Browse);
        assert!(ui.overlay_until.is_none());
        assert_eq!(
            ui.feedback.as_ref().map(|(m, _)| m.as_str()),
            Some("No internet — turn on Bluetooth Tethering on phone")
        );

        // When yt_online flips false -> true with existing non-empty query, retry it verbatim
        ui.yt_initial_search_done = true;
        let retry_snap = HudSnapshot {
            yt_online: true,
            yt_query: "jazz chill".into(),
            ..HudSnapshot::default()
        };
        assert_eq!(
            hud_browse_auto_search(&mut ui, &retry_snap, false).as_deref(),
            Some("jazz chill")
        );

        // When yt_online flips false -> true with empty query after initial attempt, run YT_INITIAL_QUERY
        ui.yt_initial_search_done = true;
        let empty_retry_snap = HudSnapshot {
            yt_online: true,
            yt_query: String::new(),
            ..HudSnapshot::default()
        };
        assert_eq!(
            hud_browse_auto_search(&mut ui, &empty_retry_snap, false).as_deref(),
            Some(YT_INITIAL_QUERY)
        );

        // Standby encode gating: 1 initial IDR on TestPattern, pause steady-state until CarPlayActive
        assert!(hud_should_encode_frame(
            crate::state::SessionPhase::TestPattern,
            false,
            false,
            false
        ));
        assert!(!hud_should_encode_frame(
            crate::state::SessionPhase::TestPattern,
            true,
            false,
            false
        ));
        assert!(hud_should_encode_frame(
            crate::state::SessionPhase::CarPlayActive,
            true,
            false,
            false
        ));
        assert!(hud_should_encode_frame(
            crate::state::SessionPhase::Youtube,
            true,
            false,
            false
        ));

        // HudRenderSig detects yt_thumb_seq increments on Youtube page cleanly
        ui.page = HudPage::Youtube;
        let ts1 = HudSnapshot {
            yt_thumb_seq: 1,
            ..HudSnapshot::default()
        };
        let ts2 = HudSnapshot {
            yt_thumb_seq: 2,
            ..HudSnapshot::default()
        };
        assert_ne!(
            HudRenderSig::from(&ts1, &ui, now, now),
            HudRenderSig::from(&ts2, &ui, now, now)
        );
    }

    #[test]
    fn thai_and_english_keyboard_all_layers_glyphs_and_tone_stacking() {
        let mut renderer = HudRenderer::new().unwrap();
        let fonts_bold = renderer.fonts.bold();
        let fonts_reg = renderer.fonts.regular();

        for (lang, shift) in [
            (KeyboardLang::Thai, false),
            (KeyboardLang::Thai, true),
            (KeyboardLang::English, false),
            (KeyboardLang::English, true),
        ] {
            let keys = keyboard_key_rects(lang, shift);
            assert_eq!(keys.len(), 48);
            for (ch, rect) in &keys {
                let (_, gid_b, _) = resolve_glyph(fonts_bold, *ch);
                let (_, gid_r, _) = resolve_glyph(fonts_reg, *ch);
                assert_ne!(
                    gid_b.0, 0,
                    "missing bold glyph for key '{ch}' ({lang:?} shift={shift})"
                );
                assert_ne!(
                    gid_r.0, 0,
                    "missing regular glyph for key '{ch}' ({lang:?} shift={shift})"
                );
                assert!(
                    rect.y + rect.h <= 420,
                    "keycap exceeds AaReturnBubble safety zone"
                );
            }
        }

        // Verify ZERO missing glyphs across ALL YouTube Browse/Keyboard/Loading/Overlay UI labels
        let ui_labels = [
            "< หน้าแรก",
            "YouTube",
            "ค้นหา YouTube (ไทย / EN)...",
            "เต็มจอ",
            "กำลังค้นหา YouTube...",
            "ออฟไลน์ — กรุณาเปิด Bluetooth Tethering บนมือถือ",
            "แตะหมวดหมู่หรือช่องค้นหาเพื่อโหลดวิดีโอ",
            "ลองเชื่อมต่อ BT PAN ใหม่",
            "กำลังเล่น",
            "ถ่ายทอดสด",
            "YouTube · แตะเล่นเต็มจอ",
            "< ก่อนหน้า",
            "หน้า 1/2",
            "ถัดไป >",
            "ออฟไลน์",
            "< กลับรายการ",
            "กำลังเตรียมเล่น YouTube",
            "กำลังสลับเข้าสู่โหมดเต็มจอ...",
            "กำลังเตรียมสตรีมวิดีโอ + เสียงเต็มจอ...",
            "ระบบจะเข้าสู่เต็มจออัตโนมัติทันทีที่ภาพพร้อม",
            "< ยกเลิก",
            "ไทย",
            "ไทย (บน)",
            "EN",
            "EN (SHIFT)",
            "ค้นหา",
            "ยกแคร่",
            "Shift",
            "ไทย / EN",
            "EN / ไทย",
            "ล้าง",
            "เว้นวรรค",
            "< ลบ",
            "พิมพ์ไทย/อังกฤษบนเว็บ http://192.168.50.1/ ได้เช่นกัน",
            "กรุณาพิมพ์คำค้นหาก่อน",
            "กำลังบัฟเฟอร์...",
            "จะเข้าสู่เต็มจอใน 5 วิ",
            "กำลังเล่น (เสียงสด)",
            "หยุดชั่วคราว",
            "<< 15 วิ",
            "เล่นต่อ",
            "15 วิ >>",
            "LIVE",
            "ค้นหา / รายการ",
            "หยุดเล่น",
            "หน้าแรก",
            "แตะตรงไหนก็ได้ระหว่างเล่นเต็มจอเพื่อแสดงปุ่มควบคุม",
        ];
        for label in ui_labels
            .iter()
            .copied()
            .chain(YT_CHIPS.iter().flat_map(|(a, b)| [*a, *b]))
        {
            for ch in label.chars() {
                let (_, gid_b, _) = resolve_glyph(fonts_bold, ch);
                let (_, gid_r, _) = resolve_glyph(fonts_reg, ch);
                assert_ne!(
                    gid_b.0, 0,
                    "missing bold glyph for UI label char {ch:?} in {label:?}"
                );
                assert_ne!(
                    gid_r.0, 0,
                    "missing regular glyph for UI label char {ch:?} in {label:?}"
                );
            }
        }

        // Render Thai Normal keyboard and verify standalone combining-mark keycap '้' (row 2 col 5) renders inside box
        let snap = HudSnapshot {
            aa_session_connected: true,
            ..HudSnapshot::default()
        };
        let ui = HudUiState {
            page: HudPage::Youtube,
            youtube_view: YoutubeView::Keyboard,
            kb_lang: KeyboardLang::Thai,
            kb_shift: false,
            aa_session_connected: true,
            ..HudUiState::default()
        };
        let rgb = renderer.render(&snap, &ui, Instant::now());
        let mai_tho_rect = keyboard_key_rects(KeyboardLang::Thai, false)[2 * 12 + 5].1;
        let mut mark_lit = 0usize;
        for py in (mai_tho_rect.y + 4)..(mai_tho_rect.y + mai_tho_rect.h - 4) {
            for px in (mai_tho_rect.x + 8)..(mai_tho_rect.x + mai_tho_rect.w - 8) {
                let i = (py as usize * HUD_W + px as usize) * 3;
                if rgb[i] > 180 {
                    mark_lit += 1;
                }
            }
        }
        assert!(
            mark_lit > 8,
            "standalone Thai tone mark keycap '้' must render visibly centered inside key rect, found {mark_lit}"
        );

        // Verify Canvas::draw_text stacks upper tone mark '้' above 'ี' in "กี้" and above NIKHAHIT in "น้ำ"
        let fonts_bold = renderer.fonts.bold();
        let mut buf_plain = vec![0u8; 160 * 80 * 3];
        let mut buf_stacked = vec![0u8; 160 * 80 * 3];
        let mut c1 = Canvas::new(&mut buf_plain, 160, 80, [0, 0, 0]);
        c1.draw_text(fonts_bold, 22.0, 20, 56, [255, 255, 255], "กี");
        let mut c2 = Canvas::new(&mut buf_stacked, 160, 80, [0, 0, 0]);
        c2.draw_text(fonts_bold, 22.0, 20, 56, [255, 255, 255], "กี้");

        let min_lit_y = |buf: &[u8]| -> i32 {
            for y in 0..80 {
                for x in 0..160 {
                    if buf[(y * 160 + x) * 3] > 60 {
                        return y as i32;
                    }
                }
            }
            80
        };
        assert!(
            min_lit_y(&buf_stacked) < min_lit_y(&buf_plain),
            "tone mark in 'กี้' must stack above vowel 'ี' (กี={}, กี้={})",
            min_lit_y(&buf_plain),
            min_lit_y(&buf_stacked)
        );

        let mut buf_nam_plain = vec![0u8; 160 * 80 * 3];
        let mut c3 = Canvas::new(&mut buf_nam_plain, 160, 80, [0, 0, 0]);
        c3.draw_text(fonts_bold, 22.0, 20, 56, [255, 255, 255], "นำ");

        let mut buf_am_logical = vec![0u8; 160 * 80 * 3];
        let mut c4 = Canvas::new(&mut buf_am_logical, 160, 80, [0, 0, 0]);
        c4.draw_text(fonts_bold, 22.0, 20, 56, [255, 255, 255], "น้ำ");
        assert!(
            min_lit_y(&buf_am_logical) < min_lit_y(&buf_nam_plain),
            "logical-order 'น้ำ' must stack tone mark above 'ำ' circle (นำ={}, น้ำ={})",
            min_lit_y(&buf_nam_plain),
            min_lit_y(&buf_am_logical)
        );

        let mut buf_am_visual = vec![0u8; 160 * 80 * 3];
        let mut c5 = Canvas::new(&mut buf_am_visual, 160, 80, [0, 0, 0]);
        c5.draw_text(
            fonts_bold,
            22.0,
            20,
            56,
            [255, 255, 255],
            "\u{0E19}\u{0E33}\u{0E49}",
        );
        assert!(
            min_lit_y(&buf_am_visual) < min_lit_y(&buf_nam_plain),
            "visual-order 'นำ้' must stack tone mark above 'ำ' circle"
        );
    }

    #[test]
    fn offline_youtube_prioritizes_bt_pan_last_error_over_yt_error() {
        let both_err = HudSnapshot {
            yt_online: false,
            bt_pan_last_error: Some("Input/output error".into()),
            yt_error: Some("No internet — turn on Bluetooth Tethering on phone".into()),
            ..HudSnapshot::default()
        };
        let (sub, tip) = youtube_empty_subtext(&both_err);
        assert_eq!(sub, "BT PAN: Input/output error");
        assert_eq!(tip, Some(OFFLINE_OPPO_TIP));

        let yt_only_err = HudSnapshot {
            yt_online: false,
            bt_pan_last_error: None,
            yt_error: Some("No internet — turn on Bluetooth Tethering on phone".into()),
            ..HudSnapshot::default()
        };
        let (sub2, tip2) = youtube_empty_subtext(&yt_only_err);
        assert_eq!(sub2, "No internet — turn on Bluetooth Tethering on phone");
        assert_eq!(tip2, Some(OFFLINE_OPPO_TIP));

        let online_err = HudSnapshot {
            yt_online: true,
            bt_pan_last_error: Some("stale pan error".into()),
            yt_error: Some("search failed: timeout".into()),
            ..HudSnapshot::default()
        };
        let (sub3, tip3) = youtube_empty_subtext(&online_err);
        assert_eq!(sub3, "search failed: timeout");
        assert_eq!(tip3, None);
    }

    #[test]
    fn living_hud_festival_detection_and_animations_change_frames() {
        assert_eq!(
            detect_festival_for_month_day(12, 19),
            FestivalTheme::Christmas
        );
        assert_eq!(
            detect_festival_for_month_day(12, 31),
            FestivalTheme::NewYear
        );
        assert_eq!(detect_festival_for_month_day(1, 2), FestivalTheme::NewYear);
        assert_eq!(
            detect_festival_for_month_day(4, 13),
            FestivalTheme::Songkran
        );
        assert_eq!(
            detect_festival_for_month_day(10, 31),
            FestivalTheme::Halloween
        );
        assert_eq!(
            detect_festival_for_month_day(11, 15),
            FestivalTheme::LoyKrathong
        );
        assert_eq!(detect_festival_for_month_day(7, 4), FestivalTheme::Clean);

        let mut ui = HudUiState::default();
        let t0 = Instant::now();
        assert_eq!(ui.festival_override, FestivalTheme::Auto);
        // Tap center of the 2019 MG3 car stage to trigger wheel-spin + headlights-on drive animation
        let _ = ui.on_touch(true, 400, 190, 800, 480, t0);
        let (changed, act) = ui.on_touch(false, 400, 190, 800, 480, t0 + Duration::from_millis(40));
        assert!(changed);
        assert_eq!(act, None);
        assert!(ui.car_rev_until.is_some());

        // Two frames separated in time must differ (spinning wheels, headlights, snow, fairy lights)
        let mut renderer = HudRenderer::new().unwrap();
        let snap = HudSnapshot::default();
        let f0 = renderer
            .render(&snap, &ui, t0 + Duration::from_millis(100))
            .to_vec();
        let f1 = renderer
            .render(&snap, &ui, t0 + Duration::from_millis(800))
            .to_vec();
        assert_ne!(f0, f1);
    }
}
