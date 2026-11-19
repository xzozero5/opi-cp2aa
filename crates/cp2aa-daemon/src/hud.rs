//! Live interactive 800x480 H.264 Baseline Standby HUD rendered via `ab_glyph`, `qrcode`,
//! and `openh264` whenever CarPlay is active on the head unit and no Android phone is streaming.

use crate::cast::CastHandle;
use crate::config::Config;
use crate::diag;
use crate::logbus::LogBus;
use crate::state::{count_wifi_clients, query_wifi_band, read_thermal_zones, SharedState};
use crate::web::{first_dhcp_client_ip, ControlCmd};
use aa_sink::{AaBridgeHandle, AaConfig, AaInputCmd};
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use anyhow::{anyhow, Result};
use bridge_core::ring::{Frame, VideoRing, VideoSource};
use bytes::Bytes;
use carplay_target::h264::{split_annexb, to_avcc, NalType};
use openh264::encoder::{Encoder, EncoderConfig, RateControlMode, SpsPpsStrategy, UsageType};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use openh264::OpenH264API;
use qrcode::{EcLevel, QrCode};
use std::net::SocketAddr;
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
const AA_HEAD_UNIT_SERVER_PORT: u16 = 5277;
const RESTART_CONFIRM_WINDOW: Duration = Duration::from_secs(5);
const FEEDBACK_DURATION: Duration = Duration::from_secs(4);
const IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(1000);
const ACTIVE_UI_WINDOW: Duration = Duration::from_millis(1500);
const PERIODIC_IDR_INTERVAL: Duration = Duration::from_secs(5);
pub const DISPLAY_PRESETS: [(u32, u32, u32); 3] =
    [(800, 480, 30), (1280, 720, 30), (1280, 720, 60)];

static ROBOTO_REGULAR: &[u8] = include_bytes!("../assets/Roboto-Regular.ttf");
static ROBOTO_BOLD: &[u8] = include_bytes!("../assets/Roboto-Bold.ttf");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrMode {
    Wifi,
    WebUi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudPage {
    Main,
    Diagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    ToggleWifi,
    ToggleWebUi,
    CardConnect,
    CardDisplay,
    CardHealth,
    CardRestart,
    DiagSaveSnapshot,
    DiagDone,
    DiagToggleWifiBand,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HudAction {
    SwitchQr(QrMode),
    ConnectWireless,
    CycleDisplayPreset,
    OpenDiagnostics,
    CloseDiagnostics,
    SaveSnapshot,
    RestartBridge,
    ToggleWifiBand,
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
}

const RECT_TOGGLE_WIFI: Rect = Rect {
    x: 34,
    y: 76,
    w: 110,
    h: 36,
};
const RECT_TOGGLE_WEB: Rect = Rect {
    x: 144,
    y: 76,
    w: 110,
    h: 36,
};
const RECT_CARD_CONNECT: Rect = Rect {
    x: 284,
    y: 62,
    w: 241,
    h: 177,
};
const RECT_CARD_DISPLAY: Rect = Rect {
    x: 539,
    y: 62,
    w: 241,
    h: 177,
};
const RECT_CARD_HEALTH: Rect = Rect {
    x: 284,
    y: 253,
    w: 241,
    h: 177,
};
const RECT_CARD_RESTART: Rect = Rect {
    x: 539,
    y: 253,
    w: 241,
    h: 177,
};
const RECT_DIAG_SAVE: Rect = Rect {
    x: 516,
    y: 62,
    w: 152,
    h: 38,
};
const RECT_DIAG_DONE: Rect = Rect {
    x: 680,
    y: 62,
    w: 100,
    h: 38,
};
const RECT_DIAG_WIFI_BAND: Rect = Rect {
    x: 284,
    y: 394,
    w: 496,
    h: 36,
};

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
    pub cast_streaming: bool,
    pub dhcp_client_ip: Option<String>,
    pub aa_cert_installed: bool,
    pub aa_state: String,
    pub aa_frames: u64,
    pub carplay_stage: String,
    pub phase: String,
    pub usb_role: String,
    pub usb_mode: String,
    pub cpu_temp_c: Option<f32>,
    pub load_avg_1m: Option<f32>,
    pub screen_w: u32,
    pub screen_h: u32,
    pub aa_dpi: u32,
    pub fps: u32,
    pub ring_depth: usize,
    pub ring_dropped: u64,
    pub uptime_s: u64,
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
            cast_streaming: false,
            dhcp_client_ip: None,
            aa_cert_installed: true,
            aa_state: "waiting_for_phone".into(),
            aa_frames: 0,
            carplay_stage: "idle".into(),
            phase: "test_pattern".into(),
            usb_role: "host".into(),
            usb_mode: "carplay".into(),
            cpu_temp_c: None,
            load_avg_1m: None,
            screen_w: 800,
            screen_h: 480,
            aa_dpi: 140,
            fps: 30,
            ring_depth: 0,
            ring_dropped: 0,
            uptime_s: 0,
        }
    }
}

/// Interactive UI state for the Standby HUD (day/night palette, active QR view, diagnostics
/// subpage, two-tap safety restart confirmation, and hit-testing).
#[derive(Debug, Clone)]
pub struct HudUiState {
    pub night_mode: bool,
    pub qr_mode: QrMode,
    pub page: HudPage,
    pub pressed: Option<HitTarget>,
    pub restart_armed_until: Option<Instant>,
    pub feedback: Option<(String, Instant)>,
}

impl Default for HudUiState {
    fn default() -> Self {
        Self {
            night_mode: true,
            qr_mode: QrMode::Wifi,
            page: HudPage::Main,
            pressed: None,
            restart_armed_until: None,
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
        changed
    }

    pub fn hit_test(&self, px: i32, py: i32) -> Option<HitTarget> {
        if RECT_TOGGLE_WIFI.contains(px, py) {
            return Some(HitTarget::ToggleWifi);
        }
        if RECT_TOGGLE_WEB.contains(px, py) {
            return Some(HitTarget::ToggleWebUi);
        }
        match self.page {
            HudPage::Main => {
                if RECT_CARD_CONNECT.contains(px, py) {
                    Some(HitTarget::CardConnect)
                } else if RECT_CARD_DISPLAY.contains(px, py) {
                    Some(HitTarget::CardDisplay)
                } else if RECT_CARD_HEALTH.contains(px, py) {
                    Some(HitTarget::CardHealth)
                } else if RECT_CARD_RESTART.contains(px, py) {
                    Some(HitTarget::CardRestart)
                } else {
                    None
                }
            }
            HudPage::Diagnostics => {
                if RECT_DIAG_SAVE.contains(px, py) {
                    Some(HitTarget::DiagSaveSnapshot)
                } else if RECT_DIAG_DONE.contains(px, py) {
                    Some(HitTarget::DiagDone)
                } else if RECT_DIAG_WIFI_BAND.contains(px, py) {
                    Some(HitTarget::DiagToggleWifiBand)
                } else {
                    None
                }
            }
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

        let action = match target {
            HitTarget::ToggleWifi => {
                self.qr_mode = QrMode::Wifi;
                HudAction::SwitchQr(QrMode::Wifi)
            }
            HitTarget::ToggleWebUi => {
                self.qr_mode = QrMode::WebUi;
                HudAction::SwitchQr(QrMode::WebUi)
            }
            HitTarget::CardConnect => HudAction::ConnectWireless,
            HitTarget::CardDisplay => HudAction::CycleDisplayPreset,
            HitTarget::CardHealth => {
                self.page = HudPage::Diagnostics;
                HudAction::OpenDiagnostics
            }
            HitTarget::CardRestart => {
                if self.restart_armed_until.is_some_and(|until| now < until) {
                    self.restart_armed_until = None;
                    self.set_feedback("Restarting bridge...", now);
                    HudAction::RestartBridge
                } else {
                    self.restart_armed_until = Some(now + RESTART_CONFIRM_WINDOW);
                    return (true, None);
                }
            }
            HitTarget::DiagSaveSnapshot => HudAction::SaveSnapshot,
            HitTarget::DiagDone => {
                self.page = HudPage::Main;
                HudAction::CloseDiagnostics
            }
            HitTarget::DiagToggleWifiBand => HudAction::ToggleWifiBand,
        };
        (true, Some(action))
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

pub fn cycle_display_preset(w: u32, h: u32, fps: u32) -> (u32, u32, u32) {
    let idx = DISPLAY_PRESETS
        .iter()
        .position(|&(pw, ph, pf)| pw == w && ph == h && pf == fps)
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

const NIGHT_PALETTE: Palette = Palette {
    bg: [11, 17, 28],
    header_bg: [17, 24, 39],
    card_bg: [21, 32, 51],
    card_pressed: [30, 46, 74],
    card_border: [38, 53, 77],
    pill_bg: [30, 41, 59],
    text_primary: [248, 250, 252],
    text_secondary: [148, 163, 184],
    text_muted: [100, 116, 139],
    accent: [59, 130, 246],
    accent_soft: [28, 48, 82],
    ok: [16, 185, 129],
    warn: [245, 158, 11],
    danger: [239, 68, 68],
    danger_bg: [68, 25, 32],
};

const DAY_PALETTE: Palette = Palette {
    bg: [241, 245, 249],
    header_bg: [255, 255, 255],
    card_bg: [255, 255, 255],
    card_pressed: [226, 232, 240],
    card_border: [203, 213, 225],
    pill_bg: [226, 232, 240],
    text_primary: [15, 23, 42],
    text_secondary: [71, 85, 105],
    text_muted: [100, 116, 139],
    accent: [37, 99, 235],
    accent_soft: [219, 234, 254],
    ok: [5, 150, 105],
    warn: [217, 119, 6],
    danger: [220, 38, 38],
    danger_bg: [254, 226, 226],
};

struct HudFonts {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
}

pub struct HudRenderer {
    fonts: HudFonts,
    pub rgb: Vec<u8>,
}

impl HudRenderer {
    pub fn new() -> Result<Self> {
        let regular = FontRef::try_from_slice(ROBOTO_REGULAR)
            .map_err(|e| anyhow!("invalid Roboto-Regular font: {e}"))?;
        let bold = FontRef::try_from_slice(ROBOTO_BOLD)
            .map_err(|e| anyhow!("invalid Roboto-Bold font: {e}"))?;
        Ok(Self {
            fonts: HudFonts { regular, bold },
            rgb: vec![0u8; HUD_W * HUD_H * 3],
        })
    }

    pub fn render(&mut self, snap: &HudSnapshot, ui: &HudUiState, now: Instant) -> &[u8] {
        let pal = if ui.night_mode {
            &NIGHT_PALETTE
        } else {
            &DAY_PALETTE
        };

        let fonts = &self.fonts;
        let mut canvas = Canvas::new(&mut self.rgb, HUD_W, HUD_H, pal.bg);

        // 1. Top header bar
        canvas.fill_rect(0, 0, HUD_W as i32, 48, pal.header_bg);
        canvas.fill_rect(0, 48, HUD_W as i32, 1, pal.card_border);

        canvas.fill_rounded_rect(20, 13, 22, 22, 6.0, pal.accent);
        canvas.draw_text_centered(&fonts.bold, 14.0, 31, 29, [255, 255, 255], "C");
        canvas.draw_text(&fonts.bold, 19.0, 50, 31, pal.text_primary, "CP2AA");
        canvas.draw_text(
            &fonts.regular,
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
        let pill_w =
            (measure_text(&fonts.bold, 13.0, pill_label) + 28.0).clamp(120.0, 280.0) as i32;
        let pill_x = 185;
        canvas.fill_rounded_rect(pill_x, 10, pill_w, 28, 14.0, pill_fill);
        canvas.draw_text_centered(
            &fonts.bold,
            13.0,
            pill_x + pill_w / 2,
            29,
            pill_fg,
            pill_label,
        );

        let band_str = if snap.wifi_band.eq_ignore_ascii_case("5g") {
            "5G"
        } else {
            "2.4G"
        };
        let bt_str = if snap.bt_connected {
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
        let right_w = measure_text(&fonts.regular, 13.5, &right_info) as i32;
        canvas.draw_text(
            &fonts.regular,
            13.5,
            (HUD_W as i32 - 20 - right_w).max(455),
            30,
            pal.text_secondary,
            &right_info,
        );

        // 2. Left QR card
        let left_card = Rect {
            x: 20,
            y: 62,
            w: 248,
            h: 368,
        };
        canvas.fill_rounded_rect(
            left_card.x,
            left_card.y,
            left_card.w,
            left_card.h,
            14.0,
            pal.card_bg,
        );
        canvas.stroke_rounded_rect(
            left_card.x,
            left_card.y,
            left_card.w,
            left_card.h,
            14.0,
            1.2,
            pal.card_border,
        );

        // Segmented toggle [ Wi-Fi | Web UI ]
        canvas.fill_rounded_rect(34, 76, 220, 36, 9.0, pal.pill_bg);
        match ui.qr_mode {
            QrMode::Wifi => {
                canvas.fill_rounded_rect(
                    RECT_TOGGLE_WIFI.x + 2,
                    RECT_TOGGLE_WIFI.y + 2,
                    RECT_TOGGLE_WIFI.w - 4,
                    RECT_TOGGLE_WIFI.h - 4,
                    7.0,
                    pal.accent,
                );
                canvas.draw_text_centered(&fonts.bold, 14.0, 89, 99, [255, 255, 255], "Wi-Fi");
                canvas.draw_text_centered(&fonts.bold, 14.0, 199, 99, pal.text_secondary, "Web UI");
            }
            QrMode::WebUi => {
                canvas.fill_rounded_rect(
                    RECT_TOGGLE_WEB.x + 2,
                    RECT_TOGGLE_WEB.y + 2,
                    RECT_TOGGLE_WEB.w - 4,
                    RECT_TOGGLE_WEB.h - 4,
                    7.0,
                    pal.accent,
                );
                canvas.draw_text_centered(&fonts.bold, 14.0, 89, 99, pal.text_secondary, "Wi-Fi");
                canvas.draw_text_centered(&fonts.bold, 14.0, 199, 99, [255, 255, 255], "Web UI");
            }
        }

        let qr_payload = match ui.qr_mode {
            QrMode::Wifi => format_wifi_qr(&snap.ssid, &snap.password),
            QrMode::WebUi => snap.webui_url.clone(),
        };
        canvas.draw_qr_box(46, 124, 196, &qr_payload);

        match ui.qr_mode {
            QrMode::Wifi => {
                canvas.draw_text_centered(
                    &fonts.bold,
                    14.5,
                    144,
                    344,
                    pal.text_primary,
                    "Scan to Join Wi-Fi",
                );
                let ssid_line = truncate_chars(&format!("SSID: {}", snap.ssid), 28);
                let pass_line = truncate_chars(&format!("Pass: {}", snap.password), 28);
                canvas.draw_text_centered(
                    &fonts.regular,
                    13.5,
                    144,
                    372,
                    pal.text_secondary,
                    &ssid_line,
                );
                canvas.draw_text_centered(
                    &fonts.regular,
                    13.5,
                    144,
                    396,
                    pal.text_muted,
                    &pass_line,
                );
            }
            QrMode::WebUi => {
                canvas.draw_text_centered(
                    &fonts.bold,
                    14.5,
                    144,
                    344,
                    pal.text_primary,
                    "Open Setup Portal",
                );
                canvas.draw_text_centered(&fonts.bold, 14.5, 144, 373, pal.accent, &snap.webui_url);
                canvas.draw_text_centered(
                    &fonts.regular,
                    12.5,
                    144,
                    398,
                    pal.text_muted,
                    "Logs, Presets & OTA Updates",
                );
            }
        }

        // 3. Right area: Main 2x2 grid or 6-cell System Diagnostics page
        match ui.page {
            HudPage::Main => draw_main_cards(fonts, &mut canvas, snap, ui, pal, now),
            HudPage::Diagnostics => draw_diagnostics_page(fonts, &mut canvas, snap, ui, pal),
        }

        // 4. Unboxed bottom status hint directly on background
        let hint = if snap.aa_state == "connecting" || snap.aa_state == "handshaking" {
            "Android Auto handshake in progress — keep phone unlocked"
        } else {
            "Connect Android phone via USB or scan Wi-Fi QR for wireless setup"
        };
        canvas.draw_text_centered(
            &fonts.regular,
            13.5,
            (HUD_W / 2) as i32,
            462,
            pal.text_muted,
            hint,
        );

        &self.rgb
    }
}

fn draw_main_cards(
    fonts: &HudFonts,
    canvas: &mut Canvas<'_>,
    snap: &HudSnapshot,
    ui: &HudUiState,
    pal: &Palette,
    now: Instant,
) {
    // Card 1: Connect Wireless
    let aa_cert_missing = !snap.aa_cert_installed || snap.aa_state == "waiting_for_cert";
    let connect_sub1 = if aa_cert_missing {
        "Upload AA TLS cert in Web UI".into()
    } else if let Some(ref ip) = snap.dhcp_client_ip {
        format!("Client ready: {ip}")
    } else {
        format!("AP: {} ({} clients)", snap.ssid, snap.wifi_clients)
    };
    let connect_sub2 = if aa_cert_missing {
        "http://192.168.50.1/ (AA Cert)"
    } else if snap.dhcp_client_ip.is_some() {
        "Tap to connect Android Auto"
    } else {
        "Join Wi-Fi first, then tap to connect"
    };
    draw_card_chrome(
        canvas,
        RECT_CARD_CONNECT,
        ui.pressed == Some(HitTarget::CardConnect),
        false,
        pal,
    );
    draw_wifi_icon(
        canvas,
        320,
        102,
        if aa_cert_missing {
            pal.danger
        } else {
            pal.accent
        },
    );
    canvas.draw_text(
        &fonts.bold,
        18.0,
        356,
        108,
        pal.text_primary,
        "Connect Wireless",
    );
    canvas.draw_text(
        &fonts.regular,
        14.0,
        304,
        152,
        pal.text_secondary,
        &truncate_chars(&connect_sub1, 29),
    );
    canvas.draw_text(&fonts.regular, 13.0, 304, 178, pal.text_muted, connect_sub2);
    let (tag_bg, tag_fg, tag_text) = if aa_cert_missing {
        (pal.danger_bg, pal.danger, "CERT REQUIRED")
    } else {
        (pal.accent_soft, pal.accent, "WIRELESS AA")
    };
    draw_pill_tag(canvas, &fonts.bold, 304, 200, tag_bg, tag_fg, tag_text);

    // Card 2: Display Preset
    let disp_main = format!("{} x {}  @  {} fps", snap.screen_w, snap.screen_h, snap.fps);
    draw_card_chrome(
        canvas,
        RECT_CARD_DISPLAY,
        ui.pressed == Some(HitTarget::CardDisplay),
        false,
        pal,
    );
    draw_display_icon(canvas, 575, 102, pal.ok);
    canvas.draw_text(
        &fonts.bold,
        18.0,
        611,
        108,
        pal.text_primary,
        "Display Preset",
    );
    canvas.draw_text(&fonts.bold, 15.0, 559, 152, pal.text_primary, &disp_main);
    canvas.draw_text(
        &fonts.regular,
        13.0,
        559,
        178,
        pal.text_muted,
        "Tap to cycle resolution & rate",
    );
    draw_pill_tag(
        canvas,
        &fonts.bold,
        559,
        200,
        pal.pill_bg,
        pal.ok,
        &format!("{} DPI · ANDROID AUTO", snap.aa_dpi),
    );

    // Card 3: System Health -> opens Diagnostics
    let temp_txt = snap
        .cpu_temp_c
        .map(|t| format!("{t:.1}°C"))
        .unwrap_or_else(|| "n/a".into());
    let health_line1 = format!("USB: {}  ·  Temp: {temp_txt}", snap.usb_role);
    let health_line2 = format!("AirPlay: {}", snap.carplay_stage);
    draw_card_chrome(
        canvas,
        RECT_CARD_HEALTH,
        ui.pressed == Some(HitTarget::CardHealth),
        false,
        pal,
    );
    draw_pulse_icon(canvas, 320, 293, pal.ok);
    canvas.draw_text(
        &fonts.bold,
        18.0,
        356,
        299,
        pal.text_primary,
        "System Health",
    );
    canvas.draw_text(
        &fonts.regular,
        14.0,
        304,
        343,
        pal.text_secondary,
        &truncate_chars(&health_line1, 30),
    );
    canvas.draw_text(
        &fonts.regular,
        13.0,
        304,
        369,
        pal.text_muted,
        &truncate_chars(&health_line2, 30),
    );
    draw_pill_tag(
        canvas,
        &fonts.bold,
        304,
        391,
        pal.pill_bg,
        pal.text_secondary,
        "TAP FOR DIAGNOSTICS",
    );

    // Card 4: Restart Bridge (2-tap 5s safety confirm)
    let countdown = ui.restart_countdown_secs(now);
    let armed = countdown.is_some();
    draw_card_chrome(
        canvas,
        RECT_CARD_RESTART,
        ui.pressed == Some(HitTarget::CardRestart),
        armed,
        pal,
    );
    draw_restart_icon(canvas, 575, 293, if armed { pal.danger } else { pal.warn });
    if let Some(secs) = countdown {
        canvas.draw_text(&fonts.bold, 18.0, 611, 299, pal.danger, "Confirm Restart?");
        canvas.draw_text(
            &fonts.bold,
            14.5,
            559,
            343,
            pal.text_primary,
            &format!("Tap again within {secs}s to reset"),
        );
        canvas.draw_text(
            &fonts.regular,
            13.0,
            559,
            369,
            pal.text_secondary,
            "Resets USB gadget & bridge services",
        );
        draw_pill_tag(
            canvas,
            &fonts.bold,
            559,
            391,
            pal.danger,
            [255, 255, 255],
            "ARMED",
        );
    } else {
        canvas.draw_text(
            &fonts.bold,
            18.0,
            611,
            299,
            pal.text_primary,
            "Restart Bridge",
        );
        canvas.draw_text(
            &fonts.regular,
            14.0,
            559,
            343,
            pal.text_secondary,
            "Recover CarPlay or USB session",
        );
        canvas.draw_text(
            &fonts.regular,
            13.0,
            559,
            369,
            pal.text_muted,
            "Tap once to arm 5s confirmation",
        );
        draw_pill_tag(
            canvas,
            &fonts.bold,
            559,
            391,
            pal.pill_bg,
            pal.warn,
            "USB & BRIDGE",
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
    canvas.draw_text(
        &fonts.bold,
        19.0,
        286,
        88,
        pal.text_primary,
        "System Diagnostics",
    );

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
        &fonts.bold,
        13.5,
        RECT_DIAG_SAVE.x + RECT_DIAG_SAVE.w / 2,
        RECT_DIAG_SAVE.y + 24,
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
        &fonts.bold,
        14.0,
        RECT_DIAG_DONE.x + RECT_DIAG_DONE.w / 2,
        RECT_DIAG_DONE.y + 24,
        [255, 255, 255],
        "Done",
    );

    let cells: [(&str, String); 6] = [
        (
            "USB ROLE & MODE",
            format!("{} ({})", snap.usb_role, snap.usb_mode),
        ),
        (
            "CARPLAY STAGE",
            format!("{} · {}", snap.carplay_stage, snap.phase),
        ),
        (
            "ANDROID AUTO",
            format!("{} ({} frm)", snap.aa_state, snap.aa_frames),
        ),
        (
            "WI-FI AP CLIENTS",
            format!(
                "{} online ({})",
                snap.wifi_clients,
                snap.dhcp_client_ip.as_deref().unwrap_or("none")
            ),
        ),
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
        canvas.draw_text(&fonts.bold, 11.5, cx + 16, cy + 26, pal.text_muted, label);
        canvas.draw_text(
            &fonts.bold,
            15.0,
            cx + 16,
            cy + 56,
            pal.text_primary,
            &truncate_chars(val, 24),
        );
    }

    let band_pressed = ui.pressed == Some(HitTarget::DiagToggleWifiBand);
    let band_bg = if band_pressed {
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
        format!("Wi-Fi Band: 5G (ch {})  ·  Tap for 2.4G", snap.wifi_channel)
    } else {
        format!(
            "Wi-Fi Band: 2.4G (ch {})  ·  Tap for 5G (ch 149)",
            snap.wifi_channel
        )
    };
    canvas.draw_text_centered(
        &fonts.bold,
        13.5,
        RECT_DIAG_WIFI_BAND.x + RECT_DIAG_WIFI_BAND.w / 2,
        RECT_DIAG_WIFI_BAND.y + 23,
        pal.text_primary,
        &band_label,
    );
}

fn status_badge<'a>(snap: &'a HudSnapshot, pal: &'a Palette) -> (&'a str, [u8; 3], [u8; 3]) {
    if snap.cast_streaming {
        return ("CAST ACTIVE", pal.ok, [255, 255, 255]);
    }
    if !snap.aa_cert_installed || snap.aa_state == "waiting_for_cert" {
        return ("AA CERT MISSING", pal.danger_bg, pal.danger);
    }
    if snap.aa_state != "waiting_for_phone" && !snap.aa_state.is_empty() {
        return ("ANDROID AUTO LINKING", pal.ok, [255, 255, 255]);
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

fn draw_card_chrome(canvas: &mut Canvas<'_>, r: Rect, pressed: bool, danger: bool, pal: &Palette) {
    let bg = if danger {
        pal.danger_bg
    } else if pressed {
        pal.card_pressed
    } else {
        pal.card_bg
    };
    let border = if danger { pal.danger } else { pal.card_border };
    canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 14.0, bg);
    canvas.stroke_rounded_rect(
        r.x,
        r.y,
        r.w,
        r.h,
        14.0,
        if danger { 2.0 } else { 1.2 },
        border,
    );
}

fn draw_pill_tag(
    canvas: &mut Canvas<'_>,
    font: &FontRef<'static>,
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

fn draw_wifi_icon(canvas: &mut Canvas<'_>, cx: i32, cy: i32, color: [u8; 3]) {
    canvas.draw_arc(cx, cy + 8, 16.0, 2.6, -2.35, -0.79, color);
    canvas.draw_arc(cx, cy + 8, 10.0, 2.5, -2.35, -0.79, color);
    canvas.fill_circle(cx, cy + 9, 2.7, color);
}

fn draw_display_icon(canvas: &mut Canvas<'_>, cx: i32, cy: i32, color: [u8; 3]) {
    canvas.stroke_rounded_rect(cx - 14, cy - 11, 28, 19, 3.5, 2.2, color);
    canvas.fill_rect(cx - 3, cy + 9, 6, 4, color);
    canvas.fill_rect(cx - 9, cy + 12, 18, 2, color);
}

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
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.w as i32);
        let y1 = (y + h).min(self.h as i32);
        let hw = w as f32 * 0.5;
        let hh = h as f32 * 0.5;
        let cx = x as f32 + hw;
        let cy = y as f32 + hh;
        let r = r.min(hw).min(hh);
        let bx = hw - r;
        let by = hh - r;
        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r;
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
        let pad = thickness.ceil() as i32 + 1;
        let x0 = (x - pad).max(0);
        let y0 = (y - pad).max(0);
        let x1 = (x + w + pad).min(self.w as i32);
        let y1 = (y + h + pad).min(self.h as i32);
        let hw = w as f32 * 0.5;
        let hh = h as f32 * 0.5;
        let cx = x as f32 + hw;
        let cy = y as f32 + hh;
        let r = r.min(hw).min(hh);
        let bx = hw - r;
        let by = hh - r;
        let half_t = thickness * 0.5;
        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let sdf = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - r;
                let edge_dist = sdf.abs() - half_t;
                if edge_dist < 0.5 {
                    self.blend_px(px, py, color, (0.5 - edge_dist).clamp(0.0, 1.0));
                }
            }
        }
    }

    fn fill_circle(&mut self, cx: i32, cy: i32, radius: f32, color: [u8; 3]) {
        let ir = radius.ceil() as i32 + 1;
        for py in (cy - ir)..=(cy + ir) {
            for px in (cx - ir)..=(cx + ir) {
                let d = ((px - cx) as f32).hypot((py - cy) as f32) - radius;
                if d < 0.5 {
                    self.blend_px(px, py, color, (0.5 - d).clamp(0.0, 1.0));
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

    fn draw_qr_box(&mut self, x: i32, y: i32, box_px: i32, payload: &str) {
        self.fill_rounded_rect(x, y, box_px, box_px, 10.0, [255, 255, 255]);
        let Ok(code) = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M) else {
            return;
        };
        let modules = code.width() as i32;
        let quiet = 3;
        let total = modules + quiet * 2;
        let mod_px = (box_px / total).max(1);
        let used_px = total * mod_px;
        let ox = x + (box_px - used_px) / 2;
        let oy = y + (box_px - used_px) / 2;
        for my in 0..modules {
            for mx in 0..modules {
                if code[(mx as usize, my as usize)] == qrcode::Color::Dark {
                    self.fill_rect(
                        ox + (mx + quiet) * mod_px,
                        oy + (my + quiet) * mod_px,
                        mod_px,
                        mod_px,
                        [0, 0, 0],
                    );
                }
            }
        }
    }

    fn draw_text(
        &mut self,
        font: &FontRef<'static>,
        px_size: f32,
        x: i32,
        baseline_y: i32,
        color: [u8; 3],
        text: &str,
    ) {
        let scaled = font.as_scaled(PxScale::from(px_size));
        let mut cursor_x = x as f32;
        let mut prev_glyph = None;
        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(prev) = prev_glyph {
                cursor_x += scaled.kern(prev, gid);
            }
            let glyph = gid.with_scale_and_position(
                PxScale::from(px_size),
                ab_glyph::point(cursor_x, baseline_y as f32),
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
            cursor_x += scaled.h_advance(gid);
            prev_glyph = Some(gid);
        }
    }

    fn draw_text_centered(
        &mut self,
        font: &FontRef<'static>,
        px_size: f32,
        center_x: i32,
        baseline_y: i32,
        color: [u8; 3],
        text: &str,
    ) {
        let w = measure_text(font, px_size, text);
        self.draw_text(
            font,
            px_size,
            center_x - (w * 0.5).round() as i32,
            baseline_y,
            color,
            text,
        );
    }
}

fn measure_text(font: &FontRef<'static>, px_size: f32, text: &str) -> f32 {
    let scaled = font.as_scaled(PxScale::from(px_size));
    let mut w = 0.0;
    let mut prev = None;
    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        if let Some(p) = prev {
            w += scaled.kern(p, gid);
        }
        w += scaled.h_advance(gid);
        prev = Some(gid);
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

    pub fn set_feedback(&self, msg: impl Into<String>) {
        let (m, cv) = &*self.state;
        m.lock().unwrap().set_feedback(msg, Instant::now());
        self.render_dirty.store(true, Ordering::Relaxed);
        cv.notify_all();
    }

    pub fn execute_action(&self, action: HudAction, deps: &HudActionDeps) {
        match action {
            HudAction::SwitchQr(_) | HudAction::OpenDiagnostics | HudAction::CloseDiagnostics => {}
            HudAction::ConnectWireless => {
                if let Some(ref bridge) = deps.aa {
                    let st = bridge.status();
                    match evaluate_connect_wireless(
                        st.cert_installed,
                        &st.state,
                        first_dhcp_client_ip(),
                    ) {
                        ConnectOutcome::MissingCert => {
                            tracing::warn!(
                                "hud: Connect Wireless blocked — missing AA TLS headunit cert"
                            );
                            self.set_feedback("Upload AA TLS cert at 192.168.50.1");
                        }
                        ConnectOutcome::NoWifiClient => {
                            self.set_feedback("No phone on Wi-Fi yet");
                        }
                        ConnectOutcome::Dial(target) => {
                            bridge.send_input(AaInputCmd::ConnectTcp(target));
                            tracing::info!(%target, "hud: dialing wireless Android Auto Head Unit Server");
                            self.set_feedback(format!("Dialing {}...", target.ip()));
                        }
                    }
                } else {
                    self.set_feedback("AA bridge disabled in dev mode");
                }
            }
            HudAction::CycleDisplayPreset => {
                let (nw, nh, nfps) = {
                    let mut cfg = deps.config.blocking_lock();
                    let next = cycle_display_preset(cfg.screen_w, cfg.screen_h, cfg.fps);
                    cfg.screen_w = next.0;
                    cfg.screen_h = next.1;
                    cfg.fps = next.2;
                    if let Err(e) = cfg.save(&deps.config_path) {
                        tracing::warn!(
                            path = %deps.config_path.display(),
                            "hud: cannot save display preset: {e}"
                        );
                    }
                    next
                };
                deps.shared.set_fps(nfps);
                if let Ok(mut aac) = deps.aa_cfg.lock() {
                    aac.width = nw;
                    aac.height = nh;
                    aac.fps = nfps;
                }
                tracing::info!(
                    width = nw,
                    height = nh,
                    fps = nfps,
                    "hud: cycled AA display preset"
                );
                self.set_feedback(format!("Display: {nw}x{nh} @ {nfps}fps"));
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
            HudAction::RestartBridge => {
                tracing::warn!("hud: 2-tap Restart Bridge confirmed");
                let _ = deps.control.try_send(ControlCmd::SoftUsbReset);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectOutcome {
    MissingCert,
    NoWifiClient,
    Dial(SocketAddr),
}

fn evaluate_connect_wireless(
    cert_installed: bool,
    aa_state: &str,
    client_ip: Option<std::net::IpAddr>,
) -> ConnectOutcome {
    if !cert_installed || aa_state == "waiting_for_cert" {
        return ConnectOutcome::MissingCert;
    }
    match client_ip {
        Some(ip) => ConnectOutcome::Dial(SocketAddr::new(ip, AA_HEAD_UNIT_SERVER_PORT)),
        None => ConnectOutcome::NoWifiClient,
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
    cast_streaming: bool,
    dhcp_client_ip: Option<String>,
    aa_cert_installed: bool,
    aa_state: String,
    carplay_stage: String,
    phase: String,
    usb_role: String,
    usb_mode: String,
    temp_bucket: Option<i32>,
    diag_extra: Option<(u64, Option<i32>, usize, u64)>,
    screen_w: u32,
    screen_h: u32,
    aa_dpi: u32,
    fps: u32,
    night_mode: bool,
    qr_mode: QrMode,
    page: HudPage,
    pressed: Option<HitTarget>,
    restart_secs: Option<u64>,
    feedback: Option<String>,
}

impl HudRenderSig {
    fn from(snap: &HudSnapshot, ui: &HudUiState, now: Instant) -> Self {
        let diag = ui.page == HudPage::Diagnostics;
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
            cast_streaming: snap.cast_streaming,
            dhcp_client_ip: snap.dhcp_client_ip.clone(),
            aa_cert_installed: snap.aa_cert_installed,
            aa_state: snap.aa_state.clone(),
            carplay_stage: snap.carplay_stage.clone(),
            phase: snap.phase.clone(),
            usb_role: snap.usb_role.clone(),
            usb_mode: snap.usb_mode.clone(),
            temp_bucket,
            diag_extra,
            screen_w: snap.screen_w,
            screen_h: snap.screen_h,
            aa_dpi: snap.aa_dpi,
            fps: snap.fps,
            night_mode: ui.night_mode,
            qr_mode: ui.qr_mode,
            page: ui.page,
            pressed: ui.pressed,
            restart_secs: ui.restart_countdown_secs(now),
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
    pub cast: Option<CastHandle>,
    pub control: mpsc::Sender<ControlCmd>,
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

            tracing::info!(
                w = HUD_W,
                h = HUD_H,
                fps,
                "standby HUD H.264 encoder active"
            );

            while !stop.load(Ordering::Relaxed) {
                let aa_streaming = deps.aa.as_ref().is_some_and(AaBridgeHandle::is_streaming);
                let cast_streaming = deps.cast.as_ref().is_some_and(CastHandle::is_streaming);
                if aa_streaming || cast_streaming {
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
                let ui_copy = {
                    let (m, _) = &*hud_worker.state;
                    let mut ui = m.lock().unwrap();
                    let _ = ui.tick_timers(now);
                    ui_interactive |= ui.restart_armed_until.is_some();
                    ui.clone()
                };
                let sig = HudRenderSig::from(&snap, &ui_copy, now);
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
                let force_idr =
                    hud_worker.idr_requested.swap(false, Ordering::Relaxed) || periodic_idr;
                if force_idr {
                    last_idr_at = now;
                }
                let elapsed_90khz = ((started.elapsed().as_micros() as u64) * 90) / 1000;
                let pts = elapsed_90khz.max(last_pts.saturating_add(1));
                last_pts = pts;

                match encoder.encode_next(force_idr, pts) {
                    Ok(frame) => {
                        ring.push_from(VideoSource::TestPattern, frame);
                        deps.shared.count_frame();
                    }
                    Err(e) => tracing::warn!("hud h264 encode error: {e:#}"),
                }

                let wait_dt = if ui_interactive {
                    active_frame_dt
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
    let (sw, sh) = deps
        .aa_cfg
        .lock()
        .map(|c| (c.width, c.height))
        .unwrap_or((800, 480));
    let aa_live = deps.aa.as_ref().map(AaBridgeHandle::status);
    let (aa_cert_installed, aa_state, aa_frames) = match aa_live {
        Some(st) => (st.cert_installed, st.state, st.frames_forwarded),
        None => (
            telem.aa.cert_installed,
            telem.aa.state,
            telem.aa.frames_forwarded,
        ),
    };
    HudSnapshot {
        ssid,
        password,
        webui_url: DEFAULT_WEBUI_URL.into(),
        wifi_band: telem.wifi_band.band,
        wifi_channel: telem.wifi_band.channel,
        wifi_clients: count_wifi_clients(),
        bt_ready: telem.aa.bt_ready,
        bt_connected: telem.aa.bt_connected_device.is_some(),
        cast_streaming: deps.cast.as_ref().is_some_and(CastHandle::is_streaming)
            || telem.cast.streaming,
        dhcp_client_ip: first_dhcp_client_ip().map(|ip| ip.to_string()),
        aa_cert_installed,
        aa_state,
        aa_frames,
        carplay_stage: telem.carplay_stage.unwrap_or_else(|| "idle".into()),
        phase: format!("{:?}", telem.phase),
        usb_role: format!("{:?}", telem.usb_role).to_lowercase(),
        usb_mode: telem.usb_mode.to_string(),
        cpu_temp_c: max_temp.or(telem.cpu_temp_c),
        load_avg_1m: read_loadavg_1m(),
        screen_w: sw,
        screen_h: sh,
        aa_dpi: dpi,
        fps: telem.fps,
        ring_depth: telem.ring.depth,
        ring_dropped: telem.ring.dropped,
        uptime_s: telem.uptime_s,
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
        let chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.:/-_°·?() ";
        for ch in chars.chars() {
            assert_ne!(reg.glyph_id(ch).0, 0, "Regular missing glyph {ch:?}");
            assert_ne!(bold.glyph_id(ch).0, 0, "Bold missing glyph {ch:?}");
        }
    }

    #[test]
    fn touch_controls_qr_diagnostics_and_two_tap_restart_confirm() {
        let mut ui = HudUiState::default();
        let t0 = Instant::now();

        // Tap Web UI toggle
        let _ = ui.on_touch(true, 200, 95, 800, 480, t0);
        let (changed, act) = ui.on_touch(false, 200, 95, 800, 480, t0 + Duration::from_millis(40));
        assert!(changed);
        assert_eq!(act, Some(HudAction::SwitchQr(QrMode::WebUi)));
        assert_eq!(ui.qr_mode, QrMode::WebUi);

        // Tap Restart once -> arms 5s timer without firing RestartBridge
        let _ = ui.on_touch(true, 650, 340, 800, 480, t0 + Duration::from_millis(100));
        let (changed, act) =
            ui.on_touch(false, 650, 340, 800, 480, t0 + Duration::from_millis(140));
        assert!(changed);
        assert_eq!(act, None);
        assert!(ui
            .restart_countdown_secs(t0 + Duration::from_millis(200))
            .is_some());

        // Second tap within 5s -> triggers RestartBridge
        let _ = ui.on_touch(true, 650, 340, 800, 480, t0 + Duration::from_secs(2));
        let (_, act) = ui.on_touch(false, 650, 340, 800, 480, t0 + Duration::from_secs(2));
        assert_eq!(act, Some(HudAction::RestartBridge));

        // Expiry disarm check + Diagnostics roundtrip
        let _ = ui.on_touch(true, 650, 340, 800, 480, t0 + Duration::from_secs(10));
        let (_, _) = ui.on_touch(false, 650, 340, 800, 480, t0 + Duration::from_secs(10));
        assert!(ui.restart_armed_until.is_some());
        assert!(ui.tick_timers(t0 + Duration::from_secs(16)));
        assert!(ui.restart_armed_until.is_none());

        let _ = ui.on_touch(true, 400, 340, 800, 480, t0 + Duration::from_secs(17));
        let (_, act) = ui.on_touch(false, 400, 340, 800, 480, t0 + Duration::from_secs(17));
        assert_eq!(act, Some(HudAction::OpenDiagnostics));
        assert_eq!(ui.page, HudPage::Diagnostics);

        let _ = ui.on_touch(true, 730, 80, 800, 480, t0 + Duration::from_secs(18));
        let (_, act) = ui.on_touch(false, 730, 80, 800, 480, t0 + Duration::from_secs(18));
        assert_eq!(act, Some(HudAction::CloseDiagnostics));
        assert_eq!(ui.page, HudPage::Main);

        // Tap Display Preset -> emits CycleDisplayPreset; helper cycles 800x480@30 -> 1280x720@30 -> 1280x720@60
        let _ = ui.on_touch(true, 650, 150, 800, 480, t0 + Duration::from_secs(19));
        let (_, act) = ui.on_touch(false, 650, 150, 800, 480, t0 + Duration::from_secs(19));
        assert_eq!(act, Some(HudAction::CycleDisplayPreset));
        assert_eq!(cycle_display_preset(800, 480, 30), (1280, 720, 30));
        assert_eq!(cycle_display_preset(1280, 720, 30), (1280, 720, 60));
        assert_eq!(cycle_display_preset(1280, 720, 60), (800, 480, 30));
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

        // Day vs Night pixels differ cleanly
        ui.set_night_mode(true);
        let night_top_left = {
            let rgb = renderer.render(&snap, &ui, now);
            assert_eq!(rgb.len(), HUD_W * HUD_H * 3);
            [
                rgb[3 * 800 * 100 + 30],
                rgb[3 * 800 * 100 + 31],
                rgb[3 * 800 * 100 + 32],
            ]
        };
        ui.set_night_mode(false);
        let day_top_left = {
            let rgb = renderer.render(&snap, &ui, now);
            [
                rgb[3 * 800 * 100 + 30],
                rgb[3 * 800 * 100 + 31],
                rgb[3 * 800 * 100 + 32],
            ]
        };
        assert_ne!(night_top_left, day_top_left);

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
    fn diagnostics_wifi_band_toggle_and_cast_status_render() {
        let mut ui = HudUiState::default();
        let t0 = Instant::now();

        // Enter Diagnostics page
        let _ = ui.on_touch(true, 400, 340, 800, 480, t0);
        let (_, act) = ui.on_touch(false, 400, 340, 800, 480, t0 + Duration::from_millis(30));
        assert_eq!(act, Some(HudAction::OpenDiagnostics));
        assert_eq!(ui.page, HudPage::Diagnostics);

        // Tap Wi-Fi Band toggle button inside RECT_DIAG_WIFI_BAND (x: 284..780, y: 394..430)
        let _ = ui.on_touch(true, 500, 412, 800, 480, t0 + Duration::from_secs(1));
        let (changed, act) =
            ui.on_touch(false, 500, 412, 800, 480, t0 + Duration::from_millis(1040));
        assert!(changed);
        assert_eq!(act, Some(HudAction::ToggleWifiBand));
        assert_eq!(ui.page, HudPage::Diagnostics);

        let mut renderer = HudRenderer::new().unwrap();
        let base_snap = HudSnapshot::default();
        let active_snap = HudSnapshot {
            wifi_band: "5g".into(),
            wifi_channel: 149,
            bt_ready: true,
            bt_connected: true,
            cast_streaming: true,
            ..HudSnapshot::default()
        };
        let base_rgb = renderer
            .render(&base_snap, &ui, t0 + Duration::from_secs(2))
            .to_vec();
        let active_rgb = renderer
            .render(&active_snap, &ui, t0 + Duration::from_secs(2))
            .to_vec();
        assert_eq!(base_rgb.len(), HUD_W * HUD_H * 3);
        assert_ne!(base_rgb, active_rgb);
    }

    #[test]
    fn minute_uptime_cert_missing_badge_connect_guard_and_idr_only() {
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
        assert_eq!(status_badge(&snap, &NIGHT_PALETTE).0, "WI-FI CLIENT READY");

        let client_ip: std::net::IpAddr = "192.168.50.35".parse().unwrap();
        assert_eq!(
            evaluate_connect_wireless(false, "waiting_for_cert", Some(client_ip)),
            ConnectOutcome::MissingCert
        );
        assert_eq!(
            evaluate_connect_wireless(true, "waiting_for_phone", None),
            ConnectOutcome::NoWifiClient
        );
        assert_eq!(
            evaluate_connect_wireless(true, "waiting_for_phone", Some(client_ip)),
            ConnectOutcome::Dial(SocketAddr::new(client_ip, AA_HEAD_UNIT_SERVER_PORT))
        );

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
            HudRenderSig::from(&s1, &ui, now),
            HudRenderSig::from(&s2, &ui, now)
        );
        assert_ne!(
            HudRenderSig::from(&s2, &ui, now),
            HudRenderSig::from(&s3, &ui, now)
        );
    }
}
