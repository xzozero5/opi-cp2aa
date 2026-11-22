//! Live translucent YouTube Cinema Player Overlay rendered in-memory (`RGBA` -> cached `(w, h)`
//! `YUVA`) and alpha-composited directly onto live or frozen decoded H.264 frames via
//! `openh264`, with smooth touch/drag scrubbing (`SeekTo`), `-15s`, `Play/Pause`, and `+15s`.
//!
//! When the overlay is hidden (`Hidden`), `cp2aa-daemon` forwards raw `ffmpeg` AVCC frames with
//! zero decode/encode overhead while keeping only a bounded copy of the active GOP (`<= 240` AUs)
//! so tapping anywhere on the video freezes/overlays immediately with zero black flash.

use crate::hud::{
    is_thai_combining_mark, is_thai_tone_mark, is_thai_upper_mark, measure_text, resolve_glyph,
    scale_hud_coords, FontPair, NOTO_THAI_BOLD, NOTO_THAI_REGULAR, ROBOTO_BOLD, ROBOTO_REGULAR,
};
use crate::youtube::YoutubeQuality;
use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont};
use anyhow::{anyhow, Result};
use bridge_core::ring::Frame;
use bytes::Bytes;
use carplay_target::h264::{split_annexb, to_avcc, NalType};
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::encoder::{Encoder, EncoderConfig, RateControlMode, SpsPpsStrategy, UsageType};
use openh264::formats::{YUVSlices, YUVSource};
use openh264::OpenH264API;
use std::time::{Duration, Instant};

pub const OV_W: i32 = 800;
pub const OV_H: i32 = 480;
pub const OVERLAY_AUTO_HIDE_DELAY: Duration = Duration::from_secs(5);
const MAX_GOP_CACHE_FRAMES: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OvRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl OvRect {
    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

pub const RECT_OV_BACK: OvRect = OvRect {
    x: 18,
    y: 14,
    w: 120,
    h: 42,
};
pub const RECT_OV_QUALITY: OvRect = OvRect {
    x: 582,
    y: 14,
    w: 96,
    h: 42,
};
pub const RECT_OV_HOME: OvRect = OvRect {
    x: 688,
    y: 14,
    w: 94,
    h: 42,
};
pub const RECT_OV_BACK15: OvRect = OvRect {
    x: 162,
    y: 174,
    w: 112,
    h: 108,
};
pub const RECT_OV_PLAY: OvRect = OvRect {
    x: 342,
    y: 166,
    w: 116,
    h: 116,
};
pub const RECT_OV_FWD15: OvRect = OvRect {
    x: 526,
    y: 174,
    w: 112,
    h: 108,
};
pub const RECT_SCRUB_HIT: OvRect = OvRect {
    x: 16,
    y: 360,
    w: 768,
    h: 68,
};
pub const RECT_OV_STOP: OvRect = OvRect {
    x: 24,
    y: 432,
    w: 114,
    h: 38,
};
pub const RECT_OV_AA: OvRect = OvRect {
    x: 602,
    y: 432,
    w: 174,
    h: 38,
};

pub const SCRUB_X0: i32 = 36;
pub const SCRUB_X1: i32 = 764;
const SCRUB_Y: i32 = 399;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YtOverlayHit {
    BackBrowse,
    Quality,
    Home,
    Back15,
    PlayPause,
    Fwd15,
    ScrubBar,
    Stop,
    ReturnAa,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YtOverlayAction {
    PlayPause,
    SeekRel(i64),
    SeekTo(u64),
    CycleQuality,
    OpenBrowse,
    OpenHome,
    Stop,
    ReturnToAndroidAuto,
    Dismiss,
}

#[derive(Debug, Clone, Default)]
pub struct YtOverlayUi {
    pub pressed: Option<YtOverlayHit>,
    pub dragging_scrub: bool,
    pub scrub_ms: Option<u64>,
    pub hide_until: Option<Instant>,
    pub hint: Option<(String, Instant)>,
    empty_tap_armed: bool,
}

pub fn scrub_x_to_ms(px: i32, duration_ms: u64) -> u64 {
    if duration_ms == 0 {
        return 0;
    }
    let span = (SCRUB_X1 - SCRUB_X0).max(1);
    let clamped = (px - SCRUB_X0).clamp(0, span) as u64;
    let raw = (clamped * duration_ms + (span as u64) / 2) / (span as u64);
    raw.min(duration_ms.saturating_sub(1_000))
}

impl YtOverlayUi {
    pub fn arm_auto_hide(&mut self, playing: bool, loading: bool, now: Instant) {
        self.hide_until = if playing && !loading && !self.dragging_scrub {
            Some(now + OVERLAY_AUTO_HIDE_DELAY)
        } else {
            None
        };
    }

    pub fn set_hint(&mut self, msg: impl Into<String>, now: Instant) {
        self.hint = Some((msg.into(), now + Duration::from_secs(2)));
    }

    pub fn check_auto_hide(&mut self, playing: bool, loading: bool, now: Instant) -> bool {
        if let Some((_, until)) = &self.hint {
            if now >= *until {
                self.hint = None;
            }
        }
        if !playing || loading || self.dragging_scrub {
            self.hide_until = None;
            return false;
        }
        if self.hide_until.is_some_and(|u| now >= u) {
            self.hide_until = None;
            self.pressed = None;
            self.empty_tap_armed = false;
            return true;
        }
        false
    }

    pub fn hit_test(
        px: i32,
        py: i32,
        allow_scrub: bool,
        aa_connected: bool,
    ) -> Option<YtOverlayHit> {
        if RECT_OV_BACK.contains(px, py) {
            Some(YtOverlayHit::BackBrowse)
        } else if RECT_OV_QUALITY.contains(px, py) {
            Some(YtOverlayHit::Quality)
        } else if RECT_OV_HOME.contains(px, py) {
            Some(YtOverlayHit::Home)
        } else if RECT_OV_BACK15.contains(px, py) {
            Some(YtOverlayHit::Back15)
        } else if RECT_OV_PLAY.contains(px, py) {
            Some(YtOverlayHit::PlayPause)
        } else if RECT_OV_FWD15.contains(px, py) {
            Some(YtOverlayHit::Fwd15)
        } else if allow_scrub && RECT_SCRUB_HIT.contains(px, py) {
            Some(YtOverlayHit::ScrubBar)
        } else if RECT_OV_STOP.contains(px, py) {
            Some(YtOverlayHit::Stop)
        } else if aa_connected && RECT_OV_AA.contains(px, py) {
            Some(YtOverlayHit::ReturnAa)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_touch(
        &mut self,
        down: bool,
        x: u32,
        y: u32,
        max_x: u32,
        max_y: u32,
        duration_ms: u64,
        playing: bool,
        loading: bool,
        is_live: bool,
        aa_connected: bool,
        now: Instant,
    ) -> (bool, Option<YtOverlayAction>) {
        let (px, py) = scale_hud_coords(x, y, max_x, max_y);
        let allow_scrub = !is_live && duration_ms > 0;

        if down {
            if self.dragging_scrub && allow_scrub {
                let target = scrub_x_to_ms(px, duration_ms);
                let changed = self.scrub_ms != Some(target);
                self.scrub_ms = Some(target);
                self.hide_until = None;
                return (changed, None);
            }
            let hit = Self::hit_test(px, py, allow_scrub, aa_connected);
            if hit == Some(YtOverlayHit::ScrubBar) && allow_scrub {
                self.dragging_scrub = true;
                self.empty_tap_armed = false;
                self.pressed = Some(YtOverlayHit::ScrubBar);
                self.scrub_ms = Some(scrub_x_to_ms(px, duration_ms));
                self.hide_until = None;
                return (true, None);
            }
            if hit.is_none() {
                let changed = self.pressed.take().is_some();
                if !changed && !self.dragging_scrub {
                    self.empty_tap_armed = true;
                }
                self.arm_auto_hide(playing, loading, now);
                return (changed, None);
            }
            self.empty_tap_armed = false;
            let changed = self.pressed != hit;
            self.pressed = hit;
            self.arm_auto_hide(playing, loading, now);
            return (changed, None);
        }

        // Touch release (`down == false`)
        if self.dragging_scrub {
            let target = self
                .scrub_ms
                .take()
                .unwrap_or_else(|| scrub_x_to_ms(px, duration_ms));
            self.dragging_scrub = false;
            self.pressed = None;
            self.empty_tap_armed = false;
            self.set_hint(format!("ข้ามไป {}", format_time_ms(target)), now);
            self.hide_until = Some(now + OVERLAY_AUTO_HIDE_DELAY);
            return (true, Some(YtOverlayAction::SeekTo(target)));
        }

        let prev = self.pressed.take();
        let was_empty_tap = self.empty_tap_armed;
        self.empty_tap_armed = false;
        let hit = Self::hit_test(px, py, allow_scrub, aa_connected);

        if prev.is_none() && hit.is_none() && was_empty_tap {
            if playing && !loading {
                self.hide_until = None;
                return (true, Some(YtOverlayAction::Dismiss));
            }
            return (false, None);
        }

        if prev != hit || hit.is_none() {
            return (prev.is_some(), None);
        }

        self.arm_auto_hide(playing, loading, now);
        let action = match hit.unwrap() {
            YtOverlayHit::BackBrowse => {
                self.hide_until = None;
                Some(YtOverlayAction::OpenBrowse)
            }
            YtOverlayHit::Quality => Some(YtOverlayAction::CycleQuality),
            YtOverlayHit::Home => {
                self.hide_until = None;
                Some(YtOverlayAction::OpenHome)
            }
            YtOverlayHit::Back15 => {
                self.set_hint("ถอยหลัง 15 วิ", now);
                Some(YtOverlayAction::SeekRel(-15_000))
            }
            YtOverlayHit::PlayPause => Some(YtOverlayAction::PlayPause),
            YtOverlayHit::Fwd15 => {
                self.set_hint("ข้าม 15 วิ", now);
                Some(YtOverlayAction::SeekRel(15_000))
            }
            YtOverlayHit::Stop => {
                self.hide_until = None;
                Some(YtOverlayAction::Stop)
            }
            YtOverlayHit::ReturnAa => {
                self.hide_until = None;
                Some(YtOverlayAction::ReturnToAndroidAuto)
            }
            YtOverlayHit::ScrubBar => None,
        };
        (true, action)
    }

    pub fn active_hint(&self, now: Instant) -> Option<&str> {
        self.hint
            .as_ref()
            .filter(|(_, until)| now < *until)
            .map(|(s, _)| s.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct OverlayRenderInfo {
    pub title: String,
    pub channel: String,
    pub codec_label: String,
    pub quality: YoutubeQuality,
    pub playing: bool,
    pub loading: bool,
    pub is_live: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub scrub_ms: Option<u64>,
    pub dragging_scrub: bool,
    pub pressed: Option<YtOverlayHit>,
    pub aa_connected: bool,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OverlaySig {
    vid_w: usize,
    vid_h: usize,
    title: String,
    channel: String,
    codec_label: String,
    quality: YoutubeQuality,
    playing: bool,
    loading: bool,
    is_live: bool,
    pos_bucket: u64,
    dur_s: u64,
    dragging_scrub: bool,
    pressed: Option<YtOverlayHit>,
    aa_connected: bool,
    hint: Option<String>,
}

impl OverlaySig {
    fn from_info(vid_w: usize, vid_h: usize, info: &OverlayRenderInfo) -> Self {
        let effective_ms = info.scrub_ms.unwrap_or(info.position_ms);
        let pos_bucket = if info.dragging_scrub {
            effective_ms / 150
        } else {
            effective_ms / 1000
        };
        Self {
            vid_w,
            vid_h,
            title: info.title.clone(),
            channel: info.channel.clone(),
            codec_label: info.codec_label.clone(),
            quality: info.quality,
            playing: info.playing,
            loading: info.loading,
            is_live: info.is_live,
            pos_bucket,
            dur_s: info.duration_ms / 1000,
            dragging_scrub: info.dragging_scrub,
            pressed: info.pressed,
            aa_connected: info.aa_connected,
            hint: info.hint.clone(),
        }
    }
}

pub struct CachedYuvaOverlay {
    pub w: usize,
    pub h: usize,
    pub y: Vec<u8>,
    pub a_y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub a_uv: Vec<u8>,
}

pub struct Yuv420Frame {
    pub w: usize,
    pub h: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

pub struct OverlayFonts {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
    thai_regular: FontRef<'static>,
    thai_bold: FontRef<'static>,
}

impl OverlayFonts {
    pub fn load() -> Result<Self> {
        Ok(Self {
            regular: FontRef::try_from_slice(ROBOTO_REGULAR)
                .map_err(|e| anyhow!("invalid Roboto-Regular font: {e}"))?,
            bold: FontRef::try_from_slice(ROBOTO_BOLD)
                .map_err(|e| anyhow!("invalid Roboto-Bold font: {e}"))?,
            thai_regular: FontRef::try_from_slice(NOTO_THAI_REGULAR)
                .map_err(|e| anyhow!("invalid NotoSansThai-Regular font: {e}"))?,
            thai_bold: FontRef::try_from_slice(NOTO_THAI_BOLD)
                .map_err(|e| anyhow!("invalid NotoSansThai-Bold font: {e}"))?,
        })
    }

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

/// Premultiplied RGBA 800x480 canvas for drawing translucent video overlays.
struct CanvasPremulRgba {
    buf: Vec<u8>, // [R*a, G*a, B*a, a] * 800 * 480
    w: usize,
    h: usize,
}

impl CanvasPremulRgba {
    fn new(w: usize, h: usize) -> Self {
        Self {
            buf: vec![0u8; w * h * 4],
            w,
            h,
        }
    }

    fn draw_scrim(&mut self) {
        for py in 0..self.h {
            let a_f = if py < 72 {
                // Top gradient: 0.72 down to 0.24
                let t = py as f32 / 72.0;
                0.72 * (1.0 - t) + 0.24 * t
            } else if py > 340 {
                // Bottom gradient: 0.24 up to 0.78
                let t = ((py - 340) as f32 / (self.h - 340) as f32).clamp(0.0, 1.0);
                0.24 * (1.0 - t) + 0.78 * t
            } else {
                0.24
            };
            let a_u8 = (a_f * 255.0).round() as u8;
            let row = py * self.w * 4;
            for px in 0..self.w {
                let i = row + px * 4;
                // Black scrim: premultiplied RGB = 0
                self.buf[i] = 0;
                self.buf[i + 1] = 0;
                self.buf[i + 2] = 0;
                self.buf[i + 3] = a_u8;
            }
        }
    }

    #[inline]
    fn blend_over(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || alpha <= 0.002 {
            return;
        }
        let alpha = alpha.min(1.0);
        let idx = (y as usize * self.w + x as usize) * 4;
        if alpha >= 0.998 {
            self.buf[idx] = rgb[0];
            self.buf[idx + 1] = rgb[1];
            self.buf[idx + 2] = rgb[2];
            self.buf[idx + 3] = 255;
            return;
        }
        let inv = 1.0 - alpha;
        self.buf[idx] = (rgb[0] as f32 * alpha + self.buf[idx] as f32 * inv)
            .round()
            .clamp(0.0, 255.0) as u8;
        self.buf[idx + 1] = (rgb[1] as f32 * alpha + self.buf[idx + 1] as f32 * inv)
            .round()
            .clamp(0.0, 255.0) as u8;
        self.buf[idx + 2] = (rgb[2] as f32 * alpha + self.buf[idx + 2] as f32 * inv)
            .round()
            .clamp(0.0, 255.0) as u8;
        self.buf[idx + 3] = (alpha * 255.0 + self.buf[idx + 3] as f32 * inv)
            .round()
            .clamp(0.0, 255.0) as u8;
    }

    fn fill_rounded_rect_rgba(&mut self, rect: OvRect, r: f32, rgb: [u8; 3], alpha: f32) {
        if alpha <= 0.002 || rect.w <= 0 || rect.h <= 0 {
            return;
        }
        let hw = rect.w as f32 * 0.5;
        let hh = rect.h as f32 * 0.5;
        let cx = rect.x as f32 + hw;
        let cy = rect.y as f32 + hh;
        let r = r.min(hw).min(hh);
        let bx = hw - r;
        let by = hh - r;
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = (rect.x + rect.w).min(self.w as i32);
        let y1 = (rect.y + rect.h).min(self.h as i32);
        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
                if dist < 0.5 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    self.blend_over(px, py, rgb, cov * alpha);
                }
            }
        }
    }

    fn stroke_rounded_rect_rgba(
        &mut self,
        rect: OvRect,
        r: f32,
        thickness: f32,
        rgb: [u8; 3],
        alpha: f32,
    ) {
        if alpha <= 0.002 || rect.w <= 0 || rect.h <= 0 || thickness <= 0.0 {
            return;
        }
        let hw = rect.w as f32 * 0.5;
        let hh = rect.h as f32 * 0.5;
        let cx = rect.x as f32 + hw;
        let cy = rect.y as f32 + hh;
        let r = r.min(hw).min(hh);
        let bx = hw - r;
        let by = hh - r;
        let pad = thickness.ceil() as i32 + 1;
        let x0 = (rect.x - pad).max(0);
        let y0 = (rect.y - pad).max(0);
        let x1 = (rect.x + rect.w + pad).min(self.w as i32);
        let y1 = (rect.y + rect.h + pad).min(self.h as i32);
        let half_t = thickness * 0.5;
        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - by;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - bx;
                let sdf = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
                let edge_dist = sdf.abs() - half_t;
                if edge_dist < 0.5 {
                    let cov = (0.5 - edge_dist).clamp(0.0, 1.0);
                    self.blend_over(px, py, rgb, cov * alpha);
                }
            }
        }
    }

    fn fill_circle(&mut self, cx: i32, cy: i32, radius: f32, rgb: [u8; 3], alpha: f32) {
        let ir = radius.ceil() as i32 + 1;
        for py in (cy - ir)..=(cy + ir) {
            for px in (cx - ir)..=(cx + ir) {
                let dist =
                    ((px as f32 + 0.5 - cx as f32).hypot(py as f32 + 0.5 - cy as f32)) - radius;
                if dist < 0.5 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    self.blend_over(px, py, rgb, cov * alpha);
                }
            }
        }
    }

    fn stroke_circle(
        &mut self,
        cx: i32,
        cy: i32,
        radius: f32,
        thickness: f32,
        rgb: [u8; 3],
        alpha: f32,
    ) {
        let ir = (radius + thickness).ceil() as i32 + 2;
        let half_t = thickness * 0.5;
        for py in (cy - ir)..=(cy + ir) {
            for px in (cx - ir)..=(cx + ir) {
                let dist = ((px as f32 + 0.5 - cx as f32).hypot(py as f32 + 0.5 - cy as f32)
                    - radius)
                    .abs()
                    - half_t;
                if dist < 0.5 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    self.blend_over(px, py, rgb, cov * alpha);
                }
            }
        }
    }

    fn draw_play_triangle(&mut self, cx: i32, cy: i32, width: f32, height: f32, rgb: [u8; 3]) {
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
                if sdf < 0.5 {
                    let cov = (0.5 - sdf).clamp(0.0, 1.0);
                    self.blend_over(px, py, rgb, cov);
                }
            }
        }
    }

    fn draw_text(
        &mut self,
        fonts: FontPair<'_>,
        px_size: f32,
        x: i32,
        baseline_y: i32,
        rgb: [u8; 3],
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
                    self.blend_over(
                        bounds.min.x as i32 + gx as i32,
                        bounds.min.y as i32 + gy as i32,
                        rgb,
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

    fn draw_text_centered(
        &mut self,
        fonts: FontPair<'_>,
        px_size: f32,
        center_x: i32,
        baseline_y: i32,
        rgb: [u8; 3],
        text: &str,
    ) {
        let w = measure_text(fonts, px_size, text);
        self.draw_text(
            fonts,
            px_size,
            center_x - (w * 0.5).round() as i32,
            baseline_y,
            rgb,
            text,
        );
    }

    fn draw_pill_button(
        &mut self,
        fonts: FontPair<'_>,
        rect: OvRect,
        pressed: bool,
        accent_red: bool,
        text: &str,
        font_px: f32,
    ) {
        let bg = if pressed {
            [225, 29, 46]
        } else if accent_red {
            [185, 24, 38]
        } else {
            [18, 18, 22]
        };
        let alpha = if pressed || accent_red { 0.88 } else { 0.72 };
        self.fill_rounded_rect_rgba(rect, 12.0, bg, alpha);
        self.stroke_rounded_rect_rgba(rect, 12.0, 1.3, [255, 255, 255], 0.28);
        self.draw_text_centered(
            fonts,
            font_px,
            rect.x + rect.w / 2,
            rect.y + rect.h / 2 + (font_px * 0.36).round() as i32,
            [248, 250, 252],
            text,
        );
    }
}

pub fn format_time_ms(ms: u64) -> String {
    let total_s = ms / 1000;
    let h = total_s / 3600;
    let m = (total_s % 3600) / 60;
    let s = total_s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() && max_chars >= 2 {
        let shortened: String = collected.chars().take(max_chars - 1).collect();
        format!("{shortened}…")
    } else {
        collected
    }
}

fn rasterize_overlay_yuva(
    fonts: &OverlayFonts,
    vid_w: usize,
    vid_h: usize,
    info: &OverlayRenderInfo,
) -> CachedYuvaOverlay {
    let bold = fonts.bold();
    let regular = fonts.regular();
    let mut c = CanvasPremulRgba::new(OV_W as usize, OV_H as usize);
    c.draw_scrim();

    // Top row: Back to Browse, Video Title/Sub, Quality, Home
    c.draw_pill_button(
        bold,
        RECT_OV_BACK,
        info.pressed == Some(YtOverlayHit::BackBrowse),
        false,
        "< รายการ",
        14.0,
    );
    c.draw_pill_button(
        bold,
        RECT_OV_QUALITY,
        info.pressed == Some(YtOverlayHit::Quality),
        false,
        info.quality.label(),
        13.5,
    );
    c.draw_pill_button(
        bold,
        RECT_OV_HOME,
        info.pressed == Some(YtOverlayHit::Home),
        false,
        "หน้าแรก",
        14.0,
    );

    let title = if info.title.is_empty() {
        "YouTube Player"
    } else {
        info.title.as_str()
    };
    c.draw_text(
        bold,
        16.5,
        154,
        34,
        [248, 250, 252],
        &truncate_chars(title, 34),
    );
    let sub = if let Some(ref hint) = info.hint {
        hint.clone()
    } else if info.loading {
        format!("กำลังโหลด / ข้าม...  ·  {}", info.channel)
    } else if !info.codec_label.is_empty() {
        format!("{}  ·  {}", info.channel, info.codec_label)
    } else {
        info.channel.clone()
    };
    c.draw_text(
        regular,
        12.5,
        154,
        54,
        [203, 213, 225],
        &truncate_chars(&sub, 44),
    );

    // Center Transport Controls: -15s, Play/Pause, +15s
    let cy = 224;
    let draw_skip_circle =
        |c: &mut CanvasPremulRgba, cx: i32, pressed: bool, label: &str, arrow: &str| {
            let bg = if pressed { [220, 38, 38] } else { [12, 14, 18] };
            let alpha = if pressed { 0.85 } else { 0.65 };
            c.fill_circle(cx, cy, 44.0, bg, alpha);
            c.stroke_circle(cx, cy, 44.0, 1.8, [255, 255, 255], 0.38);
            c.draw_text_centered(bold, 21.0, cx, cy + 4, [255, 255, 255], label);
            c.draw_text_centered(regular, 12.5, cx, cy + 24, [226, 232, 240], arrow);
        };
    draw_skip_circle(
        &mut c,
        218,
        info.pressed == Some(YtOverlayHit::Back15),
        "-15s",
        "<< 15 วิ",
    );
    draw_skip_circle(
        &mut c,
        582,
        info.pressed == Some(YtOverlayHit::Fwd15),
        "+15s",
        "15 วิ >>",
    );

    // Center Play/Pause circle
    let play_bg = if info.pressed == Some(YtOverlayHit::PlayPause) {
        [225, 29, 46]
    } else {
        [12, 14, 18]
    };
    let play_alpha = if info.pressed == Some(YtOverlayHit::PlayPause) {
        0.88
    } else {
        0.72
    };
    c.fill_circle(400, cy, 52.0, play_bg, play_alpha);
    c.stroke_circle(400, cy, 52.0, 2.2, [255, 255, 255], 0.45);
    if info.playing {
        // Two vertical pause bars
        c.fill_rounded_rect_rgba(
            OvRect {
                x: 382,
                y: cy - 19,
                w: 12,
                h: 38,
            },
            3.5,
            [255, 255, 255],
            0.98,
        );
        c.fill_rounded_rect_rgba(
            OvRect {
                x: 406,
                y: cy - 19,
                w: 12,
                h: 38,
            },
            3.5,
            [255, 255, 255],
            0.98,
        );
    } else {
        c.draw_play_triangle(405, cy, 34.0, 36.0, [255, 255, 255]);
    }

    // Bottom Progress / Draggable Scrubber Bar
    let active_ms = info.scrub_ms.unwrap_or(info.position_ms);
    if info.is_live {
        c.fill_rounded_rect_rgba(
            OvRect {
                x: SCRUB_X0,
                y: 372,
                w: 66,
                h: 24,
            },
            6.0,
            [225, 29, 46],
            0.92,
        );
        c.draw_text_centered(bold, 12.5, SCRUB_X0 + 33, 389, [255, 255, 255], "LIVE");
        c.fill_rounded_rect_rgba(
            OvRect {
                x: SCRUB_X0,
                y: SCRUB_Y - 2,
                w: SCRUB_X1 - SCRUB_X0,
                h: 4,
            },
            2.0,
            [239, 68, 68],
            0.80,
        );
    } else {
        let dur = info.duration_ms.max(1);
        let frac = (active_ms.min(dur) as f32 / dur as f32).clamp(0.0, 1.0);
        let track_w = (SCRUB_X1 - SCRUB_X0) as f32;
        let thumb_x = SCRUB_X0 + (frac * track_w).round() as i32;
        let bar_h = if info.dragging_scrub { 8 } else { 5 };
        let bar_y = SCRUB_Y - bar_h / 2;

        // Time labels above scrubber
        let cur_txt = format_time_ms(active_ms);
        let dur_txt = format_time_ms(info.duration_ms);
        c.draw_text(bold, 14.5, SCRUB_X0, 382, [248, 250, 252], &cur_txt);
        let dur_w = measure_text(regular, 14.5, &dur_txt).round() as i32;
        c.draw_text(
            regular,
            14.5,
            SCRUB_X1 - dur_w,
            382,
            [203, 213, 225],
            &dur_txt,
        );

        // Background track
        c.fill_rounded_rect_rgba(
            OvRect {
                x: SCRUB_X0,
                y: bar_y,
                w: SCRUB_X1 - SCRUB_X0,
                h: bar_h,
            },
            (bar_h as f32) * 0.5,
            [255, 255, 255],
            0.34,
        );
        // Played YouTube Red portion
        let played_w = (thumb_x - SCRUB_X0).max(bar_h);
        c.fill_rounded_rect_rgba(
            OvRect {
                x: SCRUB_X0,
                y: bar_y,
                w: played_w,
                h: bar_h,
            },
            (bar_h as f32) * 0.5,
            [255, 0, 0],
            0.96,
        );
        // Thumb halo + dot
        if info.dragging_scrub {
            c.fill_circle(thumb_x, SCRUB_Y, 20.0, [255, 0, 0], 0.36);
            c.fill_circle(thumb_x, SCRUB_Y, 12.5, [255, 0, 0], 1.0);
            c.stroke_circle(thumb_x, SCRUB_Y, 12.5, 2.0, [255, 255, 255], 0.95);

            // Floating scrub time preview pill right above the finger thumb
            let pw = (measure_text(bold, 15.0, &cur_txt) + 22.0).round() as i32;
            let px_pill = (thumb_x - pw / 2).clamp(SCRUB_X0, SCRUB_X1 - pw);
            c.fill_rounded_rect_rgba(
                OvRect {
                    x: px_pill,
                    y: 336,
                    w: pw,
                    h: 30,
                },
                10.0,
                [225, 29, 46],
                0.96,
            );
            c.draw_text_centered(bold, 15.0, px_pill + pw / 2, 356, [255, 255, 255], &cur_txt);
        } else {
            c.fill_circle(thumb_x, SCRUB_Y, 9.5, [255, 0, 0], 0.98);
            c.stroke_circle(thumb_x, SCRUB_Y, 9.5, 1.5, [255, 255, 255], 0.85);
        }
    }

    // Bottom action row: Stop & Return to Android Auto
    c.draw_pill_button(
        bold,
        RECT_OV_STOP,
        info.pressed == Some(YtOverlayHit::Stop),
        true,
        "■ หยุด",
        14.0,
    );
    if info.aa_connected {
        c.draw_pill_button(
            bold,
            RECT_OV_AA,
            info.pressed == Some(YtOverlayHit::ReturnAa),
            false,
            "< Android Auto",
            14.0,
        );
    } else {
        c.draw_text_centered(
            regular,
            12.0,
            400,
            456,
            [186, 198, 214],
            "ลากแถบสีแดงเพื่อกรอเวลา · แตะที่ว่างเพื่อซ่อน",
        );
    }

    downsample_premul_rgba_to_yuva(&c.buf, c.w, c.h, vid_w, vid_h)
}

#[inline]
fn rgb_to_bt601_yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let r = i32::from(r);
    let g = i32::from(g);
    let b = i32::from(b);
    let y = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
    let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
    let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
    (y, u, v)
}

fn downsample_premul_rgba_to_yuva(
    src_rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> CachedYuvaOverlay {
    let dst_w = (dst_w & !1).max(2);
    let dst_h = (dst_h & !1).max(2);
    let luma_len = dst_w * dst_h;
    let uv_len = (dst_w / 2) * (dst_h / 2);

    let mut oy = vec![0u8; luma_len];
    let mut oa_y = vec![0u8; luma_len];
    let mut u_acc = vec![0u32; uv_len];
    let mut v_acc = vec![0u32; uv_len];
    let mut a_uv_acc = vec![0u32; uv_len];

    for dy in 0..dst_h {
        let sy = ((dy * src_h + dst_h / 2) / dst_h).min(src_h - 1);
        let sy_row = sy * src_w * 4;
        let dy_row = dy * dst_w;
        let uv_row = (dy / 2) * (dst_w / 2);
        for dx in 0..dst_w {
            let sx = ((dx * src_w + dst_w / 2) / dst_w).min(src_w - 1);
            let si = sy_row + sx * 4;
            let a = src_rgba[si + 3];
            let di = dy_row + dx;
            oa_y[di] = a;
            if a == 0 {
                oy[di] = 16;
                let uvi = uv_row + (dx / 2);
                u_acc[uvi] += 128;
                v_acc[uvi] += 128;
                continue;
            }
            let (r, g, b) = if a == 255 {
                (src_rgba[si], src_rgba[si + 1], src_rgba[si + 2])
            } else {
                let af = u16::from(a);
                let r = ((u16::from(src_rgba[si]) * 255 + af / 2) / af).min(255) as u8;
                let g = ((u16::from(src_rgba[si + 1]) * 255 + af / 2) / af).min(255) as u8;
                let b = ((u16::from(src_rgba[si + 2]) * 255 + af / 2) / af).min(255) as u8;
                (r, g, b)
            };
            let (py, pu, pv) = rgb_to_bt601_yuv(r, g, b);
            oy[di] = py;
            let uvi = uv_row + (dx / 2);
            u_acc[uvi] += u32::from(pu);
            v_acc[uvi] += u32::from(pv);
            a_uv_acc[uvi] += u32::from(a);
        }
    }

    let mut ou = vec![128u8; uv_len];
    let mut ov = vec![128u8; uv_len];
    let mut oa_uv = vec![0u8; uv_len];
    for i in 0..uv_len {
        ou[i] = ((u_acc[i] + 2) >> 2) as u8;
        ov[i] = ((v_acc[i] + 2) >> 2) as u8;
        oa_uv[i] = ((a_uv_acc[i] + 2) >> 2) as u8;
    }

    CachedYuvaOverlay {
        w: dst_w,
        h: dst_h,
        y: oy,
        a_y: oa_y,
        u: ou,
        v: ov,
        a_uv: oa_uv,
    }
}

pub fn blend_yuva_onto_yuv420(
    dst_y: &mut [u8],
    dst_u: &mut [u8],
    dst_v: &mut [u8],
    ov: &CachedYuvaOverlay,
) {
    for (d, (&src, &oa)) in dst_y.iter_mut().zip(ov.y.iter().zip(ov.a_y.iter())) {
        if oa == 0 {
            continue;
        }
        if oa == 255 {
            *d = src;
            continue;
        }
        let a = u16::from(oa) + (u16::from(oa) >> 7);
        let inv = 256 - a;
        *d = ((u16::from(*d) * inv + u16::from(src) * a + 128) >> 8) as u8;
    }
    for i in 0..ov.a_uv.len().min(dst_u.len()).min(dst_v.len()) {
        let oa = ov.a_uv[i];
        if oa == 0 {
            continue;
        }
        if oa == 255 {
            dst_u[i] = ov.u[i];
            dst_v[i] = ov.v[i];
            continue;
        }
        let a = u16::from(oa) + (u16::from(oa) >> 7);
        let inv = 256 - a;
        dst_u[i] = ((u16::from(dst_u[i]) * inv + u16::from(ov.u[i]) * a + 128) >> 8) as u8;
        dst_v[i] = ((u16::from(dst_v[i]) * inv + u16::from(ov.v[i]) * a + 128) >> 8) as u8;
    }
}

pub fn avcc_to_annexb(avcc: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let mut off = 0usize;
    while off + 4 <= avcc.len() {
        let len = u32::from_be_bytes(avcc[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        if len == 0 || off + len > avcc.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[off..off + len]);
        off += len;
    }
}

struct OverlayH264Encoder {
    encoder: Encoder,
    w: usize,
    h: usize,
    cached_sps_pps: Vec<Bytes>,
}

impl OverlayH264Encoder {
    fn new(w: usize, h: usize) -> Result<Self> {
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Off)
            .max_frame_rate(30.0)
            .enable_skip_frame(false)
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .set_multiple_thread_idc(1)
            .debug(false);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| anyhow!("openh264 overlay encoder init failed: {e}"))?;
        Ok(Self {
            encoder,
            w,
            h,
            cached_sps_pps: Vec::new(),
        })
    }

    fn encode(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        force_idr: bool,
        pts_90khz: u64,
    ) -> Result<Frame> {
        if force_idr {
            self.encoder.force_intra_frame();
        }
        let slices = YUVSlices::new(
            (y, u, v),
            (self.w, self.h),
            (self.w, self.w / 2, self.w / 2),
        );
        let bs = self
            .encoder
            .encode(&slices)
            .map_err(|e| anyhow!("openh264 overlay encode failed: {e}"))?;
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
        let mut out_nals = Vec::with_capacity(nals.len() + 2);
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

pub struct LiveOverlayCompositor {
    fonts: Option<OverlayFonts>,
    last_gop_aus: Vec<Bytes>,
    gop_caught_up: bool,
    decoder: Option<Decoder>,
    last_decoded: Option<Yuv420Frame>,
    scratch_y: Vec<u8>,
    scratch_u: Vec<u8>,
    scratch_v: Vec<u8>,
    annexb_scratch: Vec<u8>,
    encoder: Option<OverlayH264Encoder>,
    cached_overlay: Option<(OverlaySig, CachedYuvaOverlay)>,
}

impl Default for LiveOverlayCompositor {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveOverlayCompositor {
    pub fn new() -> Self {
        Self {
            fonts: OverlayFonts::load().ok(),
            last_gop_aus: Vec::with_capacity(64),
            gop_caught_up: false,
            decoder: None,
            last_decoded: None,
            scratch_y: Vec::new(),
            scratch_u: Vec::new(),
            scratch_v: Vec::new(),
            annexb_scratch: Vec::with_capacity(64 * 1024),
            encoder: None,
            cached_overlay: None,
        }
    }

    pub fn has_frozen_frame(&self) -> bool {
        self.last_decoded.is_some() || !self.last_gop_aus.is_empty()
    }

    pub fn reset_stream(&mut self, clear_frozen_frame: bool) {
        self.last_gop_aus.clear();
        self.gop_caught_up = false;
        self.decoder = None;
        if clear_frozen_frame {
            self.last_decoded = None;
            self.encoder = None;
            self.cached_overlay = None;
        }
    }

    pub fn record_passthrough_au(&mut self, data: &Bytes, is_idr: bool) {
        if is_idr {
            self.last_gop_aus.clear();
        }
        if self.last_gop_aus.is_empty() && !is_idr {
            return;
        }
        if self.last_gop_aus.len() < MAX_GOP_CACHE_FRAMES {
            self.last_gop_aus.push(data.clone());
        }
        self.gop_caught_up = false;
    }

    fn ensure_decoder(&mut self) -> Option<&mut Decoder> {
        if self.decoder.is_none() {
            match Decoder::with_api_config(OpenH264API::from_source(), DecoderConfig::new()) {
                Ok(dec) => self.decoder = Some(dec),
                Err(e) => {
                    tracing::warn!("yt_overlay: openh264 decoder init failed: {e}");
                    return None;
                }
            }
        }
        self.decoder.as_mut()
    }

    fn decode_au_into_last(&mut self, avcc: &[u8]) -> bool {
        avcc_to_annexb(avcc, &mut self.annexb_scratch);
        if self.annexb_scratch.is_empty() {
            return false;
        }
        let mut annexb = std::mem::take(&mut self.annexb_scratch);
        let mut dst_slot = self.last_decoded.take();
        let mut updated = false;
        let dec_res = {
            if let Some(dec) = self.ensure_decoder() {
                match dec.decode(&annexb) {
                    Ok(Some(yuv)) => {
                        let (raw_w, raw_h) = yuv.dimensions();
                        let w = raw_w & !1;
                        let h = raw_h & !1;
                        if w >= 16 && h >= 16 {
                            let (sy, su, sv) = yuv.strides();
                            let luma_len = w * h;
                            let uv_w = w / 2;
                            let uv_h = h / 2;
                            let uv_len = uv_w * uv_h;
                            let mut dst = dst_slot.take().unwrap_or_else(|| Yuv420Frame {
                                w,
                                h,
                                y: vec![16u8; luma_len],
                                u: vec![128u8; uv_len],
                                v: vec![128u8; uv_len],
                            });
                            if dst.w != w || dst.h != h {
                                dst.w = w;
                                dst.h = h;
                                dst.y.resize(luma_len, 16);
                                dst.u.resize(uv_len, 128);
                                dst.v.resize(uv_len, 128);
                            }
                            let ys = yuv.y();
                            let us = yuv.u();
                            let vs = yuv.v();
                            for r in 0..h {
                                if let Some(row) = ys.get(r * sy..r * sy + w) {
                                    dst.y[r * w..(r + 1) * w].copy_from_slice(row);
                                }
                            }
                            for r in 0..uv_h {
                                if let Some(row) = us.get(r * su..r * su + uv_w) {
                                    dst.u[r * uv_w..(r + 1) * uv_w].copy_from_slice(row);
                                }
                                if let Some(row) = vs.get(r * sv..r * sv + uv_w) {
                                    dst.v[r * uv_w..(r + 1) * uv_w].copy_from_slice(row);
                                }
                            }
                            dst_slot = Some(dst);
                            updated = true;
                        }
                        Ok(())
                    }
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                }
            } else {
                Ok(())
            }
        };
        self.last_decoded = dst_slot;
        annexb.clear();
        self.annexb_scratch = annexb;
        if let Err(e) = dec_res {
            tracing::debug!("yt_overlay: openh264 decode transient error: {e}");
            self.decoder = None;
            return false;
        }
        updated
    }

    pub fn prime_from_gop_if_needed(&mut self) -> bool {
        if self.gop_caught_up || self.last_gop_aus.is_empty() {
            return self.last_decoded.is_some();
        }
        self.decoder = None;
        let aus = std::mem::take(&mut self.last_gop_aus);
        for au in &aus {
            self.decode_au_into_last(au);
        }
        self.last_gop_aus = aus;
        self.gop_caught_up = true;
        self.last_decoded.is_some()
    }

    pub fn composite_live_frame(
        &mut self,
        raw_avcc: &Bytes,
        is_idr: bool,
        pts_90khz: u64,
        force_idr: bool,
        info: &OverlayRenderInfo,
    ) -> Option<Frame> {
        if !self.gop_caught_up && !is_idr {
            self.prime_from_gop_if_needed();
        }
        self.record_passthrough_au(raw_avcc, is_idr);
        self.gop_caught_up = true;
        let _ = self.decode_au_into_last(raw_avcc);
        self.encode_composited_from_last(pts_90khz, force_idr, info)
    }

    pub fn composite_frozen_frame(
        &mut self,
        pts_90khz: u64,
        force_idr: bool,
        info: &OverlayRenderInfo,
    ) -> Option<Frame> {
        if !self.prime_from_gop_if_needed() && self.last_decoded.is_none() {
            return None;
        }
        self.encode_composited_from_last(pts_90khz, force_idr, info)
    }

    fn encode_composited_from_last(
        &mut self,
        pts_90khz: u64,
        force_idr: bool,
        info: &OverlayRenderInfo,
    ) -> Option<Frame> {
        let base = self.last_decoded.as_ref()?;
        let w = base.w;
        let h = base.h;
        let fonts = self.fonts.as_ref()?;

        let sig = OverlaySig::from_info(w, h, info);
        let cache_hit = self
            .cached_overlay
            .as_ref()
            .is_some_and(|(prev_sig, _)| *prev_sig == sig);
        if !cache_hit {
            let yuva = rasterize_overlay_yuva(fonts, w, h, info);
            self.cached_overlay = Some((sig, yuva));
        }
        let (_, ref yuva) = self.cached_overlay.as_ref()?;

        self.scratch_y.resize(base.y.len(), 16);
        self.scratch_u.resize(base.u.len(), 128);
        self.scratch_v.resize(base.v.len(), 128);
        self.scratch_y.copy_from_slice(&base.y);
        self.scratch_u.copy_from_slice(&base.u);
        self.scratch_v.copy_from_slice(&base.v);

        blend_yuva_onto_yuv420(
            &mut self.scratch_y,
            &mut self.scratch_u,
            &mut self.scratch_v,
            yuva,
        );

        let need_new_enc = self
            .encoder
            .as_ref()
            .is_none_or(|enc| enc.w != w || enc.h != h);
        if need_new_enc {
            match OverlayH264Encoder::new(w, h) {
                Ok(enc) => self.encoder = Some(enc),
                Err(e) => {
                    tracing::warn!("{e:#}");
                    return None;
                }
            }
        }
        let enc = self.encoder.as_mut()?;
        match enc.encode(
            &self.scratch_y,
            &self.scratch_u,
            &self.scratch_v,
            force_idr || need_new_enc,
            pts_90khz,
        ) {
            Ok(f) => Some(f),
            Err(e) => {
                tracing::warn!("yt_overlay: composite encode error: {e:#}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carplay_target::h264::parse_sps;

    #[test]
    fn scrub_bar_drag_and_release_commits_seek_to() {
        let mut ui = YtOverlayUi::default();
        let t0 = Instant::now();
        ui.arm_auto_hide(true, false, t0);
        assert!(ui.hide_until.is_some());

        // Touch down at midpoint of scrubber (x=400, y=399 -> ~50% of 120s = 60s)
        let (changed, act) = ui.on_touch(
            true,
            400,
            399,
            800,
            480,
            120_000,
            true,
            false,
            false,
            true,
            t0 + Duration::from_millis(50),
        );
        assert!(changed);
        assert_eq!(act, None);
        assert!(ui.dragging_scrub);
        assert!(
            ui.hide_until.is_none(),
            "auto-hide must suspend while dragging"
        );
        let mid_ms = ui.scrub_ms.unwrap();
        assert!((59_000..=61_000).contains(&mid_ms), "mid_ms={mid_ms}");

        // Drag right while finger drifts vertically outside bar (y=320, x=582 -> 75% = 90s)
        let (changed, act) = ui.on_touch(
            true,
            582,
            320,
            800,
            480,
            120_000,
            true,
            false,
            false,
            true,
            t0 + Duration::from_millis(120),
        );
        assert!(changed);
        assert_eq!(act, None);
        assert!(ui.dragging_scrub);
        let right_ms = ui.scrub_ms.unwrap();
        assert!((89_000..=91_000).contains(&right_ms), "right_ms={right_ms}");

        // Release finger -> commits SeekTo(right_ms) and re-arms 5s auto-hide
        let (changed, act) = ui.on_touch(
            false,
            582,
            320,
            800,
            480,
            120_000,
            true,
            false,
            false,
            true,
            t0 + Duration::from_millis(180),
        );
        assert!(changed);
        assert_eq!(act, Some(YtOverlayAction::SeekTo(right_ms)));
        assert!(!ui.dragging_scrub);
        assert!(ui.hide_until.is_some());
    }

    #[test]
    fn overlay_button_hitboxes_and_empty_space_dismiss() {
        let mut ui = YtOverlayUi::default();
        let t0 = Instant::now();

        let tap = |ui: &mut YtOverlayUi, x: u32, y: u32, playing: bool, aa_conn: bool| {
            let _ = ui.on_touch(
                true, x, y, 800, 480, 120_000, playing, false, false, aa_conn, t0,
            );
            ui.on_touch(
                false, x, y, 800, 480, 120_000, playing, false, false, aa_conn, t0,
            )
            .1
        };

        assert_eq!(
            tap(&mut ui, 218, 224, true, false),
            Some(YtOverlayAction::SeekRel(-15_000))
        );
        assert_eq!(
            tap(&mut ui, 400, 224, true, false),
            Some(YtOverlayAction::PlayPause)
        );
        assert_eq!(
            tap(&mut ui, 582, 224, true, false),
            Some(YtOverlayAction::SeekRel(15_000))
        );
        assert_eq!(
            tap(&mut ui, 70, 35, true, false),
            Some(YtOverlayAction::OpenBrowse)
        );
        assert_eq!(
            tap(&mut ui, 630, 35, true, false),
            Some(YtOverlayAction::CycleQuality)
        );
        assert_eq!(
            tap(&mut ui, 735, 35, true, false),
            Some(YtOverlayAction::OpenHome)
        );
        assert_eq!(
            tap(&mut ui, 80, 451, true, false),
            Some(YtOverlayAction::Stop)
        );

        // Return to AA pill only clickable when AA is connected
        assert_eq!(
            tap(&mut ui, 680, 451, true, false),
            Some(YtOverlayAction::Dismiss)
        );
        assert_eq!(
            tap(&mut ui, 680, 451, true, true),
            Some(YtOverlayAction::ReturnToAndroidAuto)
        );

        // Tapping empty space dismisses when playing, stays visible when paused
        assert_eq!(
            tap(&mut ui, 100, 120, true, false),
            Some(YtOverlayAction::Dismiss)
        );
        assert_eq!(tap(&mut ui, 100, 120, false, false), None);
    }

    #[test]
    fn yuv420_alpha_blend_exact_transparent_and_opaque() {
        let mut dy = vec![100u8; 4];
        let mut du = vec![120u8; 1];
        let mut dv = vec![140u8; 1];
        let ov = CachedYuvaOverlay {
            w: 2,
            h: 2,
            y: vec![200, 200, 50, 50],
            a_y: vec![0, 255, 128, 0],
            u: vec![180],
            v: vec![60],
            a_uv: vec![255],
        };
        blend_yuva_onto_yuv420(&mut dy, &mut du, &mut dv, &ov);
        assert_eq!(dy[0], 100); // transparent untouched
        assert_eq!(dy[1], 200); // opaque replaced
        assert!((74..=76).contains(&dy[2]), "dy[2]={}", dy[2]); // ~50% blend of 100 and 50
        assert_eq!(du[0], 180);
        assert_eq!(dv[0], 60);
    }

    #[test]
    fn openh264_roundtrip_decode_composite_encode_produces_valid_avcc_idr() {
        let w = 640usize;
        let h = 360usize;
        let y = vec![80u8; w * h];
        let u = vec![128u8; (w / 2) * (h / 2)];
        let v = vec![128u8; (w / 2) * (h / 2)];

        // Encode synthetic 640x360 Baseline IDR (just like ffmpeg YouTube output)
        let mut src_enc = OverlayH264Encoder::new(w, h).unwrap();
        let src_idr = src_enc.encode(&y, &u, &v, true, 9_000).unwrap();
        assert!(src_idr.is_idr);

        let mut comp = LiveOverlayCompositor::new();
        comp.record_passthrough_au(&src_idr.data, src_idr.is_idr);
        assert!(comp.has_frozen_frame());

        let info = OverlayRenderInfo {
            title: "โหนกระแส 22 พ.ย. 69".into(),
            channel: "CH3Thailand".into(),
            codec_label: "360p Baseline".into(),
            quality: YoutubeQuality::Auto,
            playing: true,
            loading: false,
            is_live: false,
            position_ms: 45_000,
            duration_ms: 120_000,
            scrub_ms: None,
            dragging_scrub: false,
            pressed: None,
            aa_connected: true,
            hint: None,
        };
        let out = comp
            .composite_frozen_frame(12_000, true, &info)
            .expect("composited frame produced");
        assert!(out.is_idr);
        assert_eq!(out.pts_90khz, 12_000);

        // Parse 4-byte AVCC NALs and verify SPS 640x360 + PPS + IDR + pixels visibly modified
        let mut off = 0usize;
        let mut saw_sps = false;
        let mut saw_pps = false;
        let mut saw_idr = false;
        while off + 4 <= out.data.len() {
            let len = u32::from_be_bytes(out.data[off..off + 4].try_into().unwrap()) as usize;
            off += 4;
            let nal = &out.data[off..off + len];
            match NalType::of(nal) {
                NalType::Sps => {
                    let sps = parse_sps(nal).expect("valid SPS");
                    assert_eq!((sps.width, sps.height), (640, 360));
                    saw_sps = true;
                }
                NalType::Pps => saw_pps = true,
                NalType::Idr => saw_idr = true,
                _ => {}
            }
            off += len;
        }
        assert_eq!(off, out.data.len());
        assert!(saw_sps && saw_pps && saw_idr);
        assert_ne!(out.data, src_idr.data, "overlay must modify video pixels");
    }
}
