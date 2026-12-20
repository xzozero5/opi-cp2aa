//! Clean-room built-in YouTube engine (`youtubei/v1/{search,player}` + HLS + `yt-dlp` + `ffmpeg`)
//! for `OPi-CP2AA`.
//!
//! Zero companion APK required:
//! - Monitors `/proc/net/route` (`/proc/net/ipv6_route`) every `3s` for `BT Tethering` (`bnep*`/`br-pan`)
//!   vs `Wi-Fi Hotspot` (`wlan0` STA) vs `Offline`.
//! - Searches YouTube via InnerTube (`youtubei/v1/search`, fallback `yt-dlp --js-runtimes deno`) and
//!   decodes `mqdefault.jpg` thumbnails (`zune-jpeg`) into packed `192x108` RGB buffers.
//! - Extracts playback URLs via fast native 3-tier pipeline: InnerTube `ANDROID` (`20.10.38`) ->
//!   `IOS` (`20.10.4`) + HLS `.m3u8` master selection -> hardened `yt-dlp` (`--js-runtimes deno`),
//!   preferring `format_id == "18"` (`avc1.42` <= 360p) with `-c:v copy` (`360p Zero-Copy`) on
//!   PAN/`Auto`/`360p`, or real-time `libx264` Baseline (`-bf 0 -g 50`) for `480p`/non-Baseline.
//! - Streams `-f flv pipe:1` + `-f s16le -ar 48000 -ac 2 unix:/run/cp2aa/yt_audio_<pid>.sock`,
//!   normalizing 1..4-byte AVCC NALs into 4-byte AVCC with cached `SPS`/`PPS` on every IDR, and
//!   performing atomic IDR-synchronized switches between the 5s HUD overlay (`TestPattern`) and
//!   fullscreen YouTube playback (`VideoSource::Youtube`).

use crate::yt_overlay::{LiveOverlayCompositor, OverlayRenderInfo, YtOverlayAction, YtOverlayUi};
use aa_sink::{AaBridgeHandle, AaInputCmd};
use anyhow::{anyhow, bail, Context, Result};
use bridge_core::ring::{Frame, VideoRing, VideoSource};
use bridge_core::AudioRing;
use bytes::{BufMut, Bytes, BytesMut};
use carplay_target::h264::{parse_sps, NalType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::io::{self, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zune_jpeg::JpegDecoder;

pub const YT_THUMB_W: usize = 192;
pub const YT_THUMB_H: usize = 108;

const YT_DLP_RELEASE_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp";
const DATA_YT_DLP_PATH: &str = "/data/bin/yt-dlp";
const DATA_YT_DLP_TMP_PATH: &str = "/data/bin/yt-dlp.tmp";
const ROM_YT_DLP_PATH: &str = "/usr/share/cp2aa/yt-dlp";
const PYTHON3_PATH: &str = "/usr/bin/python3";
const INNERTUBE_SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const INNERTUBE_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_CLIENT_VERSION: &str = "2.20250520.01.00";
const INNERTUBE_ANDROID_CLIENT_NAME: &str = "3";
const INNERTUBE_ANDROID_VERSION: &str = "20.10.38";
const INNERTUBE_ANDROID_UA: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 14) gzip";
const INNERTUBE_IOS_CLIENT_NAME: &str = "5";
const INNERTUBE_IOS_VERSION: &str = "20.10.4";
const INNERTUBE_IOS_UA: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iPhone OS 18_3_2 like Mac OS X;)";
const CLOCK_SYNC_HEAD_URL: &str = "http://connectivitycheck.gstatic.com/generate_204";
const MIN_BUILD_EPOCH_SECS: u64 = 1_795_132_800; // 2026-11-20T00:00:00Z
const CLOCK_SKEW_TOLERANCE_SECS: u64 = 600;
const SEARCH_LIMIT: usize = 8;
const ROUTE_POLL_INTERVAL: Duration = Duration::from_secs(3);
const OFFLINE_NO_PAN_BUDGET: Duration = Duration::from_millis(1_200);
const OFFLINE_PAN_DHCP_BUDGET: Duration = Duration::from_millis(5_500);
const OFFLINE_WAIT_POLL: Duration = Duration::from_millis(200);
const YT_DLP_TIMEOUT: Duration = Duration::from_secs(45);
const EXTRACT_CACHE_MAX_ENTRIES: usize = 16;
const EXTRACT_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const FFMPEG_RW_TIMEOUT_US: &str = "15000000";
const OVERLAY_AUTO_HIDE_DELAY: Duration = Duration::from_secs(5);
const MAX_FLV_TAG_BYTES: usize = 8 * 1024 * 1024;
const AUDIO_READ_CHUNK_BYTES: usize = 3840; // 20 ms of 48 kHz stereo s16le
const AUDIO_TICK_BYTES: usize = 3840; // 20 ms of 48 kHz stereo s16le
const AUDIO_BYTES_PER_MS: usize = 192; // 48_000 Hz * 2 ch * 2 B / 1000
const AUDIO_TICK_MS: u64 = 20;
const PREROLL_MS: u64 = 1_500;
const REBUFFER_MS: u64 = 1_500;
const SOFT_HIGH_WATER_MS: u64 = 3_500;
const HARD_HIGH_WATER_MS: u64 = 12_000;
const AUDIO_LEAD_MS: u64 = 80;
const AUDIO_CONNECT_GRACE_MS: u64 = 500;
const UNDERRUN_REBUFFER_MS: u64 = 150;
const USER_AGENT_WEB: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DENO_BIN_PATH: &str = "/usr/local/bin/deno";
const DENO_CACHE_DIR: &str = "/data/youtube/deno";
const YT_DLP_CACHE_DIR: &str = "/data/youtube/cache";
pub(crate) const OFFLINE_INTERNET_MSG: &str = "No internet — turn on Bluetooth Tethering on phone";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum YoutubeQuality {
    #[default]
    Auto,
    #[serde(rename = "360p", alias = "smooth360p", alias = "smooth_360p")]
    Smooth360p,
    #[serde(rename = "480p", alias = "sharp480p", alias = "sharp_480p")]
    Sharp480p,
}

impl YoutubeQuality {
    pub fn label(self) -> &'static str {
        match self {
            YoutubeQuality::Auto => "Auto",
            YoutubeQuality::Smooth360p => "360p",
            YoutubeQuality::Sharp480p => "480p",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YoutubeItem {
    #[serde(default)]
    pub video_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub duration_text: String,
    #[serde(skip)]
    pub thumb_rgb: Option<Arc<(u32, u32, Vec<u8>)>>,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct YoutubeState {
    pub active: bool,
    pub playing: bool,
    pub loading: bool,
    pub searching: bool,
    pub fullscreen_video: bool,
    pub video_id: Option<String>,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub duration_ms: u64,
    pub position_ms: u64,
    pub quality: YoutubeQuality,
    pub width: u32,
    pub height: u32,
    pub codec_label: String,
    pub online: bool,
    pub net_source: String,
    pub route_dev: Option<String>,
    pub updating_engine: bool,
    pub update_status: Option<String>,
    pub query: String,
    pub results: Vec<YoutubeItem>,
    pub thumb_seq: u64,
    pub frames_forwarded: u64,
    pub audio_chunks_forwarded: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum YoutubeCmd {
    Search {
        query: String,
    },
    PlayVideo {
        video_id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        channel: String,
    },
    PlayUrl {
        url: String,
    },
    PlayPause,
    Pause,
    Resume,
    Stop,
    SeekRel {
        delta_ms: i64,
    },
    SeekTo {
        position_ms: u64,
    },
    ShowOverlay,
    HoldOverlay,
    EnterFullscreen,
    SetQuality {
        quality: YoutubeQuality,
    },
    UpdateEngine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedStream {
    pub video_url: String,
    pub audio_url: Option<String>,
    pub zero_copy: bool,
    pub width: u32,
    pub height: u32,
    pub codec_label: String,
    pub video_headers: Vec<(String, String)>,
    pub audio_headers: Vec<(String, String)>,
    pub is_live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedMedia {
    pub video_id: Option<String>,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub duration_ms: u64,
    pub stream: SelectedStream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LiveOverlayMode {
    #[default]
    Hidden,
    Visible,
    ExitingOnNextIdr,
}

#[derive(Default)]
struct FullscreenSync {
    overlay_until: Option<Instant>,
    awaiting_idr: bool,
    live_mode: LiveOverlayMode,
}

struct ActiveChild {
    owner_gen: u64,
    child: Option<Child>,
    sock_path: Option<PathBuf>,
}

impl ActiveChild {
    fn terminate_now(&mut self) {
        if let Some(ref mut c) = self.child {
            let _ = c.kill();
        }
    }

    fn reap_and_cleanup(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(p) = self.sock_path.take() {
            let _ = std::fs::remove_file(p);
        }
    }

    fn reap_if_gen(&mut self, gen_id: u64) {
        if self.owner_gen == gen_id {
            self.reap_and_cleanup();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtractCacheKey {
    pub video_id: String,
    pub quality: YoutubeQuality,
    pub ipv4_only: bool,
}

struct ExtractCacheEntry {
    key: ExtractCacheKey,
    media: ExtractedMedia,
    inserted_at: Instant,
    last_used_at: Instant,
}

#[derive(Default)]
pub(crate) struct ExtractCache {
    entries: Vec<ExtractCacheEntry>,
}

impl ExtractCache {
    pub fn get(&mut self, key: &ExtractCacheKey, now: Instant) -> Option<ExtractedMedia> {
        self.prune_expired(now);
        let entry = self.entries.iter_mut().find(|e| &e.key == key)?;
        entry.last_used_at = now;
        Some(entry.media.clone())
    }

    pub fn put(&mut self, key: ExtractCacheKey, media: ExtractedMedia, now: Instant) {
        self.prune_expired(now);
        self.entries.retain(|e| e.key != key);
        if self.entries.len() >= EXTRACT_CACHE_MAX_ENTRIES {
            if let Some((oldest_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_used_at)
            {
                self.entries.remove(oldest_idx);
            }
        }
        self.entries.push(ExtractCacheEntry {
            key,
            media,
            inserted_at: now,
            last_used_at: now,
        });
    }

    pub fn invalidate_video(&mut self, video_id: &str) {
        self.entries.retain(|e| e.key.video_id != video_id);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries
            .retain(|e| now.saturating_duration_since(e.inserted_at) < EXTRACT_CACHE_TTL);
    }
}

struct ActivePlayback {
    url: String,
    extracted: Option<ExtractedMedia>,
    extracted_at: Option<Instant>,
}

struct EngineCore {
    state: Mutex<YoutubeState>,
    fullscreen_flag: AtomicBool,
    live_overlay_flag: AtomicBool,
    aa_connected_flag: AtomicBool,
    fullscreen_sync: Mutex<FullscreenSync>,
    overlay_ui: Mutex<YtOverlayUi>,
    compositor: Mutex<LiveOverlayCompositor>,
    overlay_repaint_needed: AtomicBool,
    overlay_force_idr: AtomicBool,
    overlay_wake: (Mutex<()>, Condvar),
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    stop: Arc<AtomicBool>,
    play_gen: AtomicU64,
    search_gen: AtomicU64,
    active_child: Mutex<ActiveChild>,
    active_pacer: Mutex<Option<Arc<AvPacer>>>,
    playback: Mutex<Option<ActivePlayback>>,
    extract_cache: Mutex<ExtractCache>,
    clock_sync_started: AtomicBool,
    pts_base_90khz: AtomicU64,
    last_pts_90khz: AtomicU64,
    delivered_pts_90khz: AtomicU64,
    last_live_frame_at: Mutex<Option<Instant>>,
    wake: (Mutex<()>, Condvar),
}

impl EngineCore {
    fn kill_child_only(&self) {
        self.active_child.lock().unwrap().terminate_now();
    }

    fn reap_child_and_socket(&self) {
        self.active_child.lock().unwrap().reap_and_cleanup();
    }

    fn reap_if_gen(&self, gen_id: u64) {
        self.active_child.lock().unwrap().reap_if_gen(gen_id);
    }

    fn cancel_active_pacer(&self) {
        if let Some(pacer) = self.active_pacer.lock().unwrap().take() {
            pacer.cancel();
        }
    }

    fn release_aa_audio(&self) {
        if let Some(ref aa) = self.aa {
            aa.send_input(AaInputCmd::SetYoutubeAudioActive(false));
        }
    }

    fn engage_aa_audio(&self) {
        if let Some(ref aa) = self.aa {
            aa.send_input(AaInputCmd::SetYoutubeAudioActive(true));
            aa.send_input(AaInputCmd::PauseMediaAudio);
        }
    }

    fn alloc_output_pts(&self, hint: Option<u64>) -> u64 {
        let mut cur = self.delivered_pts_90khz.load(Ordering::Acquire);
        let chosen = loop {
            let next = match hint {
                Some(h) if h > cur => h,
                Some(_) | None => cur.saturating_add(3_000),
            };
            match self.delivered_pts_90khz.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break next,
                Err(actual) => cur = actual,
            }
        };
        self.last_pts_90khz.fetch_max(chosen, Ordering::AcqRel);
        chosen
    }

    fn wake_overlay_thread(&self) {
        self.overlay_wake.1.notify_all();
    }

    fn overlay_info_snapshot(&self, now: Instant) -> OverlayRenderInfo {
        let (title, channel, codec_label, quality, playing, loading, position_ms, duration_ms) = {
            let st = self.state.lock().unwrap();
            (
                st.title.clone().unwrap_or_default(),
                st.channel.clone().unwrap_or_default(),
                st.codec_label.clone(),
                st.quality,
                st.playing,
                st.loading,
                st.position_ms,
                st.duration_ms,
            )
        };
        let is_live = self
            .playback
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|p| p.extracted.as_ref())
            .is_some_and(|e| e.stream.is_live);
        let aa_connected = self.aa_connected_flag.load(Ordering::Acquire);
        let (scrub_ms, dragging_scrub, pressed, hint) = {
            let ui = self.overlay_ui.lock().unwrap();
            (
                ui.scrub_ms,
                ui.dragging_scrub,
                ui.pressed,
                ui.active_hint(now).map(str::to_string),
            )
        };
        OverlayRenderInfo {
            title,
            channel,
            codec_label,
            quality,
            playing,
            loading,
            is_live,
            position_ms,
            duration_ms,
            scrub_ms,
            dragging_scrub,
            pressed,
            aa_connected,
            hint,
        }
    }

    fn enter_overlay(&self, reset_timer: bool) {
        let mut sync = self.fullscreen_sync.lock().unwrap();
        sync.awaiting_idr = false;
        sync.live_mode = LiveOverlayMode::Hidden;
        let is_playing;
        let is_active;
        {
            let mut st = self.state.lock().unwrap();
            is_active = st.active;
            is_playing = st.playing;
            if is_active {
                st.fullscreen_video = false;
            }
        }
        sync.overlay_until = if reset_timer && is_active && is_playing {
            Some(Instant::now() + OVERLAY_AUTO_HIDE_DELAY)
        } else {
            None
        };
        self.fullscreen_flag.store(false, Ordering::Release);
        self.live_overlay_flag.store(false, Ordering::Release);
        if self.ring.active_source() == VideoSource::Youtube {
            self.ring.set_active_source(VideoSource::TestPattern);
        }
        self.wake_overlay_thread();
    }

    fn show_live_overlay_internal(&self) {
        let now = Instant::now();
        let (active, playing, loading) = {
            let mut st = self.state.lock().unwrap();
            if st.active {
                st.fullscreen_video = false;
            }
            (st.active, st.playing, st.loading)
        };
        if !active {
            return;
        }
        {
            let mut ui = self.overlay_ui.lock().unwrap();
            ui.pressed = None;
            ui.arm_auto_hide(playing, loading, now);
        }
        {
            let mut sync = self.fullscreen_sync.lock().unwrap();
            sync.awaiting_idr = false;
            sync.overlay_until = None;
            sync.live_mode = LiveOverlayMode::Visible;
        }
        self.fullscreen_flag.store(false, Ordering::Release);
        self.live_overlay_flag.store(true, Ordering::Release);
        self.overlay_repaint_needed.store(true, Ordering::Release);
        self.overlay_force_idr.store(true, Ordering::Release);
        self.wake_overlay_thread();
    }

    fn request_fullscreen_on_next_idr(&self) {
        let mut sync = self.fullscreen_sync.lock().unwrap();
        sync.overlay_until = None;
        sync.awaiting_idr = true;
        sync.live_mode = LiveOverlayMode::Hidden;
        self.live_overlay_flag.store(false, Ordering::Release);
    }

    fn deliver_video_frame(&self, frame: Frame, position_ms: u64, width: u32, height: u32) {
        let now = Instant::now();
        *self.last_live_frame_at.lock().unwrap() = Some(now);
        let (playing, loading) = {
            let mut st = self.state.lock().unwrap();
            st.loading = false;
            st.position_ms = if st.duration_ms > 0 {
                position_ms.min(st.duration_ms)
            } else {
                position_ms
            };
            if width > 0 && height > 0 {
                st.width = width;
                st.height = height;
            }
            (st.playing, st.loading)
        };

        let mode = self.fullscreen_sync.lock().unwrap().live_mode;
        match mode {
            LiveOverlayMode::Visible | LiveOverlayMode::ExitingOnNextIdr => {
                let effective_mode = if mode == LiveOverlayMode::Visible {
                    let expired = self
                        .overlay_ui
                        .lock()
                        .unwrap()
                        .check_auto_hide(playing, loading, now);
                    if expired {
                        self.fullscreen_sync.lock().unwrap().live_mode =
                            LiveOverlayMode::ExitingOnNextIdr;
                        LiveOverlayMode::ExitingOnNextIdr
                    } else {
                        LiveOverlayMode::Visible
                    }
                } else {
                    LiveOverlayMode::ExitingOnNextIdr
                };

                if effective_mode == LiveOverlayMode::ExitingOnNextIdr && frame.is_idr {
                    {
                        let mut comp = self.compositor.lock().unwrap();
                        comp.record_passthrough_au(&frame.data, true);
                    }
                    {
                        let mut sync = self.fullscreen_sync.lock().unwrap();
                        sync.live_mode = LiveOverlayMode::Hidden;
                        sync.awaiting_idr = false;
                        sync.overlay_until = None;
                    }
                    self.live_overlay_flag.store(false, Ordering::Release);
                    self.fullscreen_flag.store(true, Ordering::Release);
                    self.overlay_repaint_needed.store(false, Ordering::Release);
                    let pts = self.alloc_output_pts(Some(frame.pts_90khz));
                    let out = Frame {
                        pts_90khz: pts,
                        ..frame
                    };
                    if self.ring.active_source() != VideoSource::Youtube {
                        self.ring.set_active_source(VideoSource::Youtube);
                    }
                    self.ring.push_from(VideoSource::Youtube, out);
                    let mut st = self.state.lock().unwrap();
                    st.fullscreen_video = true;
                    st.frames_forwarded += 1;
                    return;
                }

                let info = self.overlay_info_snapshot(now);
                let force_idr = self.overlay_force_idr.swap(false, Ordering::AcqRel);
                let pts = self.alloc_output_pts(Some(frame.pts_90khz));
                let comp_frame = {
                    let mut comp = self.compositor.lock().unwrap();
                    comp.composite_live_frame(&frame.data, frame.is_idr, pts, force_idr, &info)
                };
                self.overlay_repaint_needed.store(false, Ordering::Release);
                if let Some(out) = comp_frame {
                    if self.ring.active_source() != VideoSource::Youtube {
                        self.ring.set_active_source(VideoSource::Youtube);
                    }
                    self.ring.push_from(VideoSource::Youtube, out);
                    self.state.lock().unwrap().frames_forwarded += 1;
                } else {
                    let out = Frame {
                        pts_90khz: pts,
                        ..frame
                    };
                    if self.ring.active_source() != VideoSource::Youtube {
                        self.ring.set_active_source(VideoSource::Youtube);
                    }
                    self.ring.push_from(VideoSource::Youtube, out);
                    self.state.lock().unwrap().frames_forwarded += 1;
                }
                return;
            }
            LiveOverlayMode::Hidden => {}
        }

        {
            let mut comp = self.compositor.lock().unwrap();
            comp.record_passthrough_au(&frame.data, frame.is_idr);
        }

        if self.fullscreen_flag.load(Ordering::Acquire) {
            let pts = self.alloc_output_pts(Some(frame.pts_90khz));
            let out = Frame {
                pts_90khz: pts,
                ..frame
            };
            self.ring.push_from(VideoSource::Youtube, out);
            self.state.lock().unwrap().frames_forwarded += 1;
            return;
        }

        let mut sync = self.fullscreen_sync.lock().unwrap();
        if !sync.awaiting_idr {
            if let Some(deadline) = sync.overlay_until {
                if now >= deadline && self.state.lock().unwrap().playing {
                    sync.overlay_until = None;
                    sync.awaiting_idr = true;
                }
            }
        }
        if sync.awaiting_idr && frame.is_idr {
            let pts = self.alloc_output_pts(Some(frame.pts_90khz));
            let out = Frame {
                pts_90khz: pts,
                ..frame
            };
            self.ring.set_active_source(VideoSource::Youtube);
            self.ring.push_from(VideoSource::Youtube, out);
            self.fullscreen_flag.store(true, Ordering::Release);
            sync.awaiting_idr = false;
            sync.overlay_until = None;
            let mut st = self.state.lock().unwrap();
            st.fullscreen_video = true;
            st.loading = false;
            st.frames_forwarded += 1;
        }
    }

    fn stop_all(&self) {
        self.play_gen.fetch_add(1, Ordering::AcqRel);
        self.cancel_active_pacer();
        self.kill_child_only();
        self.reap_child_and_socket();
        self.audio_ring.clear();
        {
            let mut sync = self.fullscreen_sync.lock().unwrap();
            sync.awaiting_idr = false;
            sync.overlay_until = None;
            sync.live_mode = LiveOverlayMode::Hidden;
        }
        self.fullscreen_flag.store(false, Ordering::Release);
        self.live_overlay_flag.store(false, Ordering::Release);
        self.overlay_repaint_needed.store(false, Ordering::Release);
        self.overlay_force_idr.store(false, Ordering::Release);
        *self.overlay_ui.lock().unwrap() = YtOverlayUi::default();
        self.compositor.lock().unwrap().reset_stream(true);
        *self.last_live_frame_at.lock().unwrap() = None;
        if self.ring.active_source() == VideoSource::Youtube {
            self.ring.set_active_source(VideoSource::TestPattern);
        }
        self.release_aa_audio();
        *self.playback.lock().unwrap() = None;
        let mut st = self.state.lock().unwrap();
        st.active = false;
        st.playing = false;
        st.loading = false;
        st.fullscreen_video = false;
        st.video_id = None;
        st.title = None;
        st.channel = None;
        st.duration_ms = 0;
        st.position_ms = 0;
        st.width = 0;
        st.height = 0;
        st.codec_label.clear();
        self.wake_overlay_thread();
    }
}

struct EngineDropGuard(Arc<EngineCore>);

impl Drop for EngineDropGuard {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.1.notify_all();
        self.0.wake_overlay_thread();
        self.0.stop_all();
    }
}

pub fn spawn_youtube_engine(
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    stop: Arc<AtomicBool>,
) -> YoutubeHandle {
    YoutubeHandle::spawn_youtube_engine(ring, audio_ring, aa, stop)
}

#[derive(Clone)]
pub struct YoutubeHandle {
    core: Arc<EngineCore>,
    cmd_tx: mpsc::SyncSender<YoutubeCmd>,
    _guard: Arc<EngineDropGuard>,
}

impl YoutubeHandle {
    pub fn spawn_youtube_engine(
        ring: VideoRing,
        audio_ring: AudioRing,
        aa: Option<AaBridgeHandle>,
        stop: Arc<AtomicBool>,
    ) -> YoutubeHandle {
        let initial_state = YoutubeState {
            net_source: "Offline".into(),
            ..YoutubeState::default()
        };
        let core = Arc::new(EngineCore {
            state: Mutex::new(initial_state),
            fullscreen_flag: AtomicBool::new(false),
            live_overlay_flag: AtomicBool::new(false),
            aa_connected_flag: AtomicBool::new(false),
            fullscreen_sync: Mutex::new(FullscreenSync::default()),
            overlay_ui: Mutex::new(YtOverlayUi::default()),
            compositor: Mutex::new(LiveOverlayCompositor::new()),
            overlay_repaint_needed: AtomicBool::new(false),
            overlay_force_idr: AtomicBool::new(false),
            overlay_wake: (Mutex::new(()), Condvar::new()),
            ring,
            audio_ring,
            aa,
            stop,
            play_gen: AtomicU64::new(0),
            search_gen: AtomicU64::new(0),
            active_child: Mutex::new(ActiveChild {
                owner_gen: 0,
                child: None,
                sock_path: None,
            }),
            active_pacer: Mutex::new(None),
            playback: Mutex::new(None),
            extract_cache: Mutex::new(ExtractCache::default()),
            clock_sync_started: AtomicBool::new(false),
            pts_base_90khz: AtomicU64::new(0),
            last_pts_90khz: AtomicU64::new(0),
            delivered_pts_90khz: AtomicU64::new(0),
            last_live_frame_at: Mutex::new(None),
            wake: (Mutex::new(()), Condvar::new()),
        });

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<YoutubeCmd>(32);

        let net_core = core.clone();
        std::thread::Builder::new()
            .name("cp2aa-yt-net".into())
            .spawn(move || run_net_monitor(net_core))
            .expect("spawn cp2aa-yt-net");

        let ov_core = core.clone();
        std::thread::Builder::new()
            .name("cp2aa-yt-ov".into())
            .spawn(move || run_live_overlay_loop(ov_core))
            .expect("spawn cp2aa-yt-ov");

        let ctrl_core = core.clone();
        std::thread::Builder::new()
            .name("cp2aa-yt-ctrl".into())
            .spawn(move || run_control_loop(ctrl_core, cmd_rx))
            .expect("spawn cp2aa-yt-ctrl");

        let guard = Arc::new(EngineDropGuard(core.clone()));
        YoutubeHandle {
            core,
            cmd_tx,
            _guard: guard,
        }
    }

    pub fn status(&self) -> YoutubeState {
        self.core.state.lock().unwrap().clone()
    }

    pub fn is_active(&self) -> bool {
        self.core.state.lock().unwrap().active
    }

    pub fn is_fullscreen_video(&self) -> bool {
        self.core.fullscreen_flag.load(Ordering::Acquire)
    }

    pub fn is_live_overlay_visible(&self) -> bool {
        self.core.live_overlay_flag.load(Ordering::Acquire)
    }

    pub fn is_video_output_active(&self) -> bool {
        self.core.fullscreen_flag.load(Ordering::Acquire)
            || self.core.live_overlay_flag.load(Ordering::Acquire)
    }

    pub fn set_aa_connected(&self, connected: bool) {
        let prev = self
            .core
            .aa_connected_flag
            .swap(connected, Ordering::AcqRel);
        if prev != connected && self.is_live_overlay_visible() {
            self.core
                .overlay_repaint_needed
                .store(true, Ordering::Release);
            self.core.wake_overlay_thread();
        }
    }

    pub fn show_live_overlay(&self) {
        self.core.show_live_overlay_internal();
    }

    pub fn exit_to_hud_browse(&self) {
        self.core.enter_overlay(false);
    }

    pub fn request_idr(&self) {
        if self.is_live_overlay_visible() {
            self.core.overlay_force_idr.store(true, Ordering::Release);
            self.core
                .overlay_repaint_needed
                .store(true, Ordering::Release);
            self.core.wake_overlay_thread();
        }
    }

    pub fn on_overlay_touch(
        &self,
        down: bool,
        x: u32,
        y: u32,
        max_x: u32,
        max_y: u32,
    ) -> Option<YtOverlayAction> {
        let now = Instant::now();
        let (playing, loading, duration_ms) = {
            let st = self.core.state.lock().unwrap();
            (st.playing, st.loading, st.duration_ms)
        };
        let is_live = self
            .core
            .playback
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|p| p.extracted.as_ref())
            .is_some_and(|e| e.stream.is_live);
        let aa_connected = self.core.aa_connected_flag.load(Ordering::Acquire);

        let (changed, action) = {
            let mut ui = self.core.overlay_ui.lock().unwrap();
            ui.on_touch(
                down,
                x,
                y,
                max_x,
                max_y,
                duration_ms,
                playing,
                loading,
                is_live,
                aa_connected,
                now,
            )
        };

        // Any interaction during ExitingOnNextIdr re-promotes back to Visible cleanly.
        {
            let mut sync = self.core.fullscreen_sync.lock().unwrap();
            if sync.live_mode == LiveOverlayMode::ExitingOnNextIdr {
                sync.live_mode = LiveOverlayMode::Visible;
            }
        }

        if let Some(YtOverlayAction::Dismiss) = action {
            self.core.fullscreen_sync.lock().unwrap().live_mode = LiveOverlayMode::ExitingOnNextIdr;
            self.core.wake_overlay_thread();
            return None;
        }

        if changed || action.is_some() {
            self.core
                .overlay_repaint_needed
                .store(true, Ordering::Release);
            self.core.wake_overlay_thread();
        }
        action
    }

    pub fn send_cmd(&self, cmd: YoutubeCmd) -> Result<(), String> {
        if self.core.stop.load(Ordering::Acquire) {
            return Err("youtube engine stopped".into());
        }
        match &cmd {
            YoutubeCmd::ShowOverlay => self.core.enter_overlay(true),
            YoutubeCmd::HoldOverlay | YoutubeCmd::Stop => self.core.enter_overlay(false),
            _ => {}
        }
        self.cmd_tx
            .try_send(cmd)
            .map_err(|e| format!("youtube cmd queue error: {e}"))
    }

    pub fn show_overlay(&self) {
        self.core.enter_overlay(true);
    }

    pub fn hold_overlay(&self) {
        self.core.enter_overlay(false);
    }

    pub fn handle_media_key(&self, usage_page: u16, usage: u16, down: bool) {
        if !down || usage_page != 0x0C || !self.is_active() {
            return;
        }
        let cmd = match usage {
            0xCD => YoutubeCmd::PlayPause,
            0xB0 => YoutubeCmd::Resume,
            0xB1 => YoutubeCmd::Pause,
            0xB7 => YoutubeCmd::Stop,
            0xB3 | 0xB5 => YoutubeCmd::SeekRel { delta_ms: 15_000 },
            0xB4 | 0xB6 => YoutubeCmd::SeekRel { delta_ms: -15_000 },
            _ => return,
        };
        let _ = self.send_cmd(cmd);
    }
}

fn run_net_monitor(core: Arc<EngineCore>) {
    loop {
        refresh_net_state(&core);
        if core.stop.load(Ordering::Acquire) {
            break;
        }
        let g = core.wake.0.lock().unwrap();
        let _ = core.wake.1.wait_timeout(g, ROUTE_POLL_INTERVAL);
        if core.stop.load(Ordering::Acquire) {
            break;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetRouteInfo {
    pub online: bool,
    pub net_source: String,
    pub route_dev: Option<String>,
    pub ipv4_only_bnep: bool,
}

pub(crate) fn detect_network_route() -> NetRouteInfo {
    let v4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let v6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let wifi_mode_hotspot = std::fs::read_to_string("/data/wifi_mode")
        .map(|s| s.trim() == "hotspot")
        .unwrap_or(false)
        || Path::new("/run/cp2aa/wpa_supplicant-wlan0.pid").exists();
    let (online, source, dev) = classify_net_route_with_v6(&v4, &v6, wifi_mode_hotspot);
    let ipv4_only_bnep = compute_ipv4_only_bnep(online, dev.as_deref(), &v6);
    NetRouteInfo {
        online,
        net_source: source.to_string(),
        route_dev: dev,
        ipv4_only_bnep,
    }
}

fn refresh_net_state(core: &EngineCore) -> NetRouteInfo {
    let net = detect_network_route();
    let became_online = {
        let mut st = core.state.lock().unwrap();
        let was_online = st.online;
        st.online = net.online;
        st.net_source = net.net_source.clone();
        st.route_dev = net.route_dev.clone();
        !was_online && net.online
    };
    if became_online && !core.clock_sync_started.swap(true, Ordering::AcqRel) {
        let ipv4_only = net.ipv4_only_bnep;
        std::thread::Builder::new()
            .name("cp2aa-yt-clocksync".into())
            .spawn(move || maybe_sync_clock_from_http_date(ipv4_only))
            .ok();
    }
    net
}

pub(crate) fn has_pan_netdev_in(sys_class_net: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(sys_class_net) else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with("bnep") {
            return true;
        }
        if name == "br-pan" {
            let carrier = std::fs::read_to_string(entry.path().join("carrier")).unwrap_or_default();
            if carrier.trim() == "1" {
                return true;
            }
        }
    }
    false
}

fn wait_for_online_route_with<P, H, T, C>(
    no_pan_budget: Duration,
    pan_dhcp_budget: Duration,
    poll_interval: Duration,
    mut poll_net: P,
    mut has_pan_netdev: H,
    mut trigger_pan: T,
    cancelled: C,
) -> NetRouteInfo
where
    P: FnMut() -> NetRouteInfo,
    H: FnMut() -> bool,
    T: FnMut(),
    C: Fn() -> bool,
{
    let mut net = poll_net();
    if net.online || no_pan_budget.is_zero() {
        return net;
    }
    trigger_pan();
    let start = Instant::now();
    while !cancelled() {
        let active_budget = if has_pan_netdev() {
            pan_dhcp_budget
        } else {
            no_pan_budget
        };
        let elapsed = start.elapsed();
        if elapsed >= active_budget {
            break;
        }
        std::thread::sleep(poll_interval.min(active_budget - elapsed));
        if cancelled() {
            break;
        }
        net = poll_net();
        if net.online {
            break;
        }
    }
    net
}

/// Wait smartly for BT PAN (`bnep*` / `br-pan`) when offline: 1.2s early abort if no PAN netdev,
/// or up to 5.5s when waiting for DHCP/RA default route.
fn wait_for_online_route<F>(core: &EngineCore, allow_wait: bool, cancelled: F) -> NetRouteInfo
where
    F: Fn() -> bool,
{
    let net = refresh_net_state(core);
    if net.online || !allow_wait {
        return net;
    }
    let Some(ref aa) = core.aa else {
        return net;
    };
    wait_for_online_route_with(
        OFFLINE_NO_PAN_BUDGET,
        OFFLINE_PAN_DHCP_BUDGET,
        OFFLINE_WAIT_POLL,
        || refresh_net_state(core),
        || has_pan_netdev_in(Path::new("/sys/class/net")),
        || {
            tracing::info!("youtube: triggering BT PAN connect and waiting for online route");
            aa.trigger_bt_pan_connect();
        },
        || core.stop.load(Ordering::Acquire) || cancelled(),
    )
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m64 = u64::from(m);
    let doy = (153 * (if m64 > 2 { m64 - 3 } else { m64 + 9 }) + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

pub(crate) fn parse_http_date_epoch(val: &str) -> Option<u64> {
    let body = val.split_once(',').map_or(val, |(_, rest)| rest).trim();
    let mut parts = body.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let mon_str = parts.next()?;
    let year: i64 = parts.next()?.parse().ok()?;
    let hms = parts.next()?;
    let mut t = hms.split(':');
    let hh: u64 = t.next()?.parse().ok()?;
    let mm: u64 = t.next()?.parse().ok()?;
    let ss: u64 = t.next()?.parse().ok()?;
    let mon = match mon_str {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    if !(1..=31).contains(&day) || year < 1970 || hh >= 24 || mm >= 60 || ss > 60 {
        return None;
    }
    let days = days_from_civil(year, mon, day);
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hh * 3600 + mm * 60 + ss)
}

pub(crate) fn format_utc_datetime(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

pub(crate) fn should_sync_clock(system_epoch: u64, server_epoch: u64) -> bool {
    server_epoch >= MIN_BUILD_EPOCH_SECS
        && (system_epoch < MIN_BUILD_EPOCH_SECS
            || system_epoch.abs_diff(server_epoch) > CLOCK_SKEW_TOLERANCE_SECS)
}

fn maybe_sync_clock_from_http_date(ipv4_only: bool) {
    let mut args = Vec::new();
    if ipv4_only {
        args.push("-4");
    }
    args.extend([
        "-fsSI",
        "--connect-timeout",
        "3",
        "--max-time",
        "5",
        CLOCK_SYNC_HEAD_URL,
    ]);
    let Ok(out) = Command::new("curl")
        .args(&args)
        .stdin(Stdio::null())
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let headers = String::from_utf8_lossy(&out.stdout);
    let server_epoch = headers.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("date")
            .then(|| parse_http_date_epoch(v.trim()))
            .flatten()
    });
    let Some(server_epoch) = server_epoch else {
        return;
    };
    let system_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if !should_sync_clock(system_epoch, server_epoch) {
        return;
    }
    let dt = format_utc_datetime(server_epoch);
    match Command::new("date")
        .args(["-u", "-s", &dt])
        .stdin(Stdio::null())
        .output()
    {
        Ok(res) if res.status.success() => {
            tracing::info!(
                utc = %dt,
                prev_epoch = system_epoch,
                new_epoch = server_epoch,
                "youtube: synchronized system clock from HTTP Date header"
            );
        }
        Ok(res) => {
            let err = String::from_utf8_lossy(&res.stderr);
            tracing::warn!(utc = %dt, stderr = %err.trim(), "youtube: date -u -s failed");
        }
        Err(e) => {
            tracing::warn!(utc = %dt, "youtube: failed to invoke date -u -s: {e}");
        }
    }
}

pub(crate) fn require_online_route(net: &NetRouteInfo) -> std::result::Result<(), &'static str> {
    if net.online {
        Ok(())
    } else {
        Err(OFFLINE_INTERNET_MSG)
    }
}

pub(crate) fn resolve_js_runtime_arg_at(deno_bin: &Path) -> String {
    if deno_bin.exists() {
        format!("deno:{}", deno_bin.display())
    } else {
        "deno".to_string()
    }
}

pub(crate) fn resolve_js_runtime_arg() -> String {
    resolve_js_runtime_arg_at(Path::new(DENO_BIN_PATH))
}

fn run_live_overlay_loop(core: Arc<EngineCore>) {
    while !core.stop.load(Ordering::Acquire) {
        let live_ov = core.live_overlay_flag.load(Ordering::Acquire);
        let (playing, loading) = {
            let st = core.state.lock().unwrap();
            (st.playing, st.loading)
        };
        let now = Instant::now();

        if live_ov {
            let expired = {
                let mut ui = core.overlay_ui.lock().unwrap();
                ui.check_auto_hide(playing, loading, now)
            };
            if expired {
                let mut sync = core.fullscreen_sync.lock().unwrap();
                if sync.live_mode == LiveOverlayMode::Visible {
                    sync.live_mode = LiveOverlayMode::ExitingOnNextIdr;
                }
            }

            let repaint = core.overlay_repaint_needed.load(Ordering::Acquire);
            let force_idr = core.overlay_force_idr.load(Ordering::Acquire);
            let recent_live = core
                .last_live_frame_at
                .lock()
                .unwrap()
                .is_some_and(|t| t.elapsed() < Duration::from_millis(45));
            let need_frozen_emit = force_idr || !playing || loading || (repaint && !recent_live);

            if need_frozen_emit && (!playing || loading || !recent_live || force_idr) {
                let info = core.overlay_info_snapshot(now);
                let idr_now = core.overlay_force_idr.swap(false, Ordering::AcqRel);
                let has_frame = {
                    let mut comp = core.compositor.lock().unwrap();
                    if comp.has_frozen_frame() {
                        let pts = core.alloc_output_pts(None);
                        comp.composite_frozen_frame(pts, idr_now, &info)
                    } else {
                        None
                    }
                };
                if let Some(frame) = has_frame {
                    core.overlay_repaint_needed.store(false, Ordering::Release);
                    if core.ring.active_source() != VideoSource::Youtube {
                        core.ring.set_active_source(VideoSource::Youtube);
                    }
                    core.ring.push_from(VideoSource::Youtube, frame);
                }
            }
        }

        let wait_for = if live_ov {
            if !playing || loading {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(120)
            }
        } else {
            Duration::from_secs(2)
        };
        let (m, cv) = &core.overlay_wake;
        let g = m.lock().unwrap();
        if !core.stop.load(Ordering::Acquire) {
            let _ = cv.wait_timeout(g, wait_for);
        }
    }
}

fn run_control_loop(core: Arc<EngineCore>, cmd_rx: mpsc::Receiver<YoutubeCmd>) {
    while !core.stop.load(Ordering::Acquire) {
        let cmd = match cmd_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(c) => c,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if core.stop.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            YoutubeCmd::Search { query } => {
                spawn_search_worker(core.clone(), query);
            }
            YoutubeCmd::UpdateEngine => {
                spawn_update_worker(core.clone());
            }
            YoutubeCmd::PlayVideo {
                video_id,
                title,
                channel,
            } => {
                let trimmed_id = video_id.trim().to_string();
                if !is_valid_video_id(&trimmed_id) {
                    core.state.lock().unwrap().last_error = Some("invalid YouTube video id".into());
                    continue;
                }
                let url = format!("https://www.youtube.com/watch?v={trimmed_id}");
                start_or_seek_playback(
                    &core,
                    url,
                    Some(trimmed_id),
                    (!title.trim().is_empty()).then(|| title.trim().to_string()),
                    (!channel.trim().is_empty()).then(|| channel.trim().to_string()),
                    0,
                    None,
                    true,
                    false,
                );
            }
            YoutubeCmd::PlayUrl { url } => match normalize_youtube_target(&url) {
                Ok((vid, normalized_url)) => {
                    start_or_seek_playback(
                        &core,
                        normalized_url,
                        vid,
                        None,
                        None,
                        0,
                        None,
                        true,
                        false,
                    );
                }
                Err(e) => {
                    core.state.lock().unwrap().last_error = Some(e.to_string());
                }
            },
            YoutubeCmd::PlayPause => {
                let (active, playing) = {
                    let st = core.state.lock().unwrap();
                    (st.active, st.playing)
                };
                if !active {
                    continue;
                }
                if playing {
                    pause_playback(&core);
                } else {
                    let preserve_ov = core.live_overlay_flag.load(Ordering::Acquire);
                    resume_playback(&core, !preserve_ov, preserve_ov);
                    if !preserve_ov {
                        core.enter_overlay(true);
                    }
                }
            }
            YoutubeCmd::Pause => {
                if core.state.lock().unwrap().active {
                    pause_playback(&core);
                }
            }
            YoutubeCmd::Resume => {
                if core.state.lock().unwrap().active && !core.state.lock().unwrap().playing {
                    let preserve_ov = core.live_overlay_flag.load(Ordering::Acquire);
                    resume_playback(&core, !preserve_ov, preserve_ov);
                }
            }
            YoutubeCmd::Stop => {
                core.stop_all();
            }
            YoutubeCmd::SeekRel { delta_ms } => {
                let (pos_ms, dur_ms) = {
                    let st = core.state.lock().unwrap();
                    (st.position_ms, st.duration_ms)
                };
                let target_ms = compute_seek_target(pos_ms, delta_ms, dur_ms);
                execute_seek(&core, target_ms);
            }
            YoutubeCmd::SeekTo { position_ms } => {
                let dur_ms = core.state.lock().unwrap().duration_ms;
                let target_ms = if dur_ms > 0 {
                    position_ms.min(dur_ms.saturating_sub(1_000))
                } else {
                    position_ms
                };
                execute_seek(&core, target_ms);
            }
            YoutubeCmd::ShowOverlay => {
                core.enter_overlay(true);
            }
            YoutubeCmd::HoldOverlay => {
                core.enter_overlay(false);
            }
            YoutubeCmd::EnterFullscreen => {
                let (active, playing) = {
                    let st = core.state.lock().unwrap();
                    (st.active, st.playing)
                };
                if active && playing {
                    core.request_fullscreen_on_next_idr();
                } else if active && !playing {
                    resume_playback(&core, true, false);
                    core.request_fullscreen_on_next_idr();
                }
            }
            YoutubeCmd::SetQuality { quality } => {
                let (prev, active, playing, pos_ms, vid, title, channel) = {
                    let mut st = core.state.lock().unwrap();
                    let prev = st.quality;
                    st.quality = quality;
                    (
                        prev,
                        st.active,
                        st.playing,
                        st.position_ms,
                        st.video_id.clone(),
                        st.title.clone(),
                        st.channel.clone(),
                    )
                };
                if prev != quality && active {
                    if let Some(url) = core
                        .playback
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|p| p.url.clone())
                    {
                        let preserve_ov = core.live_overlay_flag.load(Ordering::Acquire);
                        if playing {
                            start_or_seek_playback(
                                &core,
                                url,
                                vid,
                                title,
                                channel,
                                pos_ms,
                                None,
                                !preserve_ov,
                                preserve_ov,
                            );
                        } else if let Some(pb) = core.playback.lock().unwrap().as_mut() {
                            pb.extracted = None;
                            pb.extracted_at = None;
                        }
                    }
                }
            }
        }
    }
    core.stop_all();
}

fn execute_seek(core: &Arc<EngineCore>, target_ms: u64) {
    let (active, playing) = {
        let st = core.state.lock().unwrap();
        (st.active, st.playing)
    };
    let is_live = core
        .playback
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|p| p.extracted.as_ref())
        .is_some_and(|e| e.stream.is_live);
    if !active || is_live {
        return;
    }
    let cached = core.playback.lock().unwrap().as_ref().and_then(|p| {
        let fresh = p
            .extracted_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(4 * 3600));
        if fresh {
            p.extracted.clone().map(|ex| (p.url.clone(), ex))
        } else {
            None
        }
    });
    let fallback_url = core
        .playback
        .lock()
        .unwrap()
        .as_ref()
        .map(|p| p.url.clone());
    let Some(url) = cached.as_ref().map(|(u, _)| u.clone()).or(fallback_url) else {
        return;
    };
    let preserve_ov = core.live_overlay_flag.load(Ordering::Acquire);
    if playing {
        let (vid, title, channel) = {
            let st = core.state.lock().unwrap();
            (st.video_id.clone(), st.title.clone(), st.channel.clone())
        };
        start_or_seek_playback(
            core,
            url,
            vid,
            title,
            channel,
            target_ms,
            cached.map(|(_, ex)| ex),
            !preserve_ov,
            preserve_ov,
        );
        if !preserve_ov {
            core.enter_overlay(true);
        }
    } else {
        core.audio_ring.clear();
        core.state.lock().unwrap().position_ms = target_ms;
        if preserve_ov {
            core.overlay_repaint_needed.store(true, Ordering::Release);
            core.wake_overlay_thread();
        }
    }
}

fn compute_seek_target(pos_ms: u64, delta_ms: i64, dur_ms: u64) -> u64 {
    let shifted = if delta_ms >= 0 {
        pos_ms.saturating_add(delta_ms as u64)
    } else {
        pos_ms.saturating_sub(delta_ms.unsigned_abs())
    };
    if dur_ms > 0 {
        shifted.min(dur_ms.saturating_sub(1_000))
    } else {
        shifted
    }
}

fn pause_playback(core: &Arc<EngineCore>) {
    core.play_gen.fetch_add(1, Ordering::AcqRel);
    core.cancel_active_pacer();
    core.kill_child_only();
    core.reap_child_and_socket();
    core.audio_ring.clear();
    let keep_live_ov = core.live_overlay_flag.load(Ordering::Acquire)
        || core.compositor.lock().unwrap().has_frozen_frame();
    if keep_live_ov {
        {
            let mut st = core.state.lock().unwrap();
            st.playing = false;
            st.loading = false;
            st.fullscreen_video = false;
        }
        {
            let mut sync = core.fullscreen_sync.lock().unwrap();
            sync.awaiting_idr = false;
            sync.overlay_until = None;
            sync.live_mode = LiveOverlayMode::Visible;
        }
        core.overlay_ui.lock().unwrap().hide_until = None;
        core.fullscreen_flag.store(false, Ordering::Release);
        core.live_overlay_flag.store(true, Ordering::Release);
        core.overlay_repaint_needed.store(true, Ordering::Release);
        core.overlay_force_idr.store(true, Ordering::Release);
        if core.ring.active_source() != VideoSource::Youtube {
            core.ring.set_active_source(VideoSource::Youtube);
        }
        core.wake_overlay_thread();
    } else {
        core.enter_overlay(false);
        let mut st = core.state.lock().unwrap();
        st.playing = false;
        st.loading = false;
        st.fullscreen_video = false;
    }
}

fn resume_playback(
    core: &Arc<EngineCore>,
    enter_fullscreen_on_ready: bool,
    preserve_live_overlay: bool,
) {
    let Some(url) = core
        .playback
        .lock()
        .unwrap()
        .as_ref()
        .map(|p| p.url.clone())
    else {
        return;
    };
    let (vid, title, channel, pos_ms, cached) = {
        let st = core.state.lock().unwrap();
        let ex = core.playback.lock().unwrap().as_ref().and_then(|p| {
            let fresh = p
                .extracted_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(4 * 3600));
            if fresh {
                p.extracted.clone()
            } else {
                None
            }
        });
        (
            st.video_id.clone(),
            st.title.clone(),
            st.channel.clone(),
            st.position_ms,
            ex,
        )
    };
    start_or_seek_playback(
        core,
        url,
        vid,
        title,
        channel,
        pos_ms,
        cached,
        enter_fullscreen_on_ready,
        preserve_live_overlay,
    );
}

#[allow(clippy::too_many_arguments)]
fn start_or_seek_playback(
    core: &Arc<EngineCore>,
    url: String,
    video_id: Option<String>,
    title: Option<String>,
    channel: Option<String>,
    start_ms: u64,
    cached_extract: Option<ExtractedMedia>,
    enter_fullscreen_on_ready: bool,
    preserve_live_overlay: bool,
) {
    let my_gen = core.play_gen.fetch_add(1, Ordering::AcqRel) + 1;
    core.cancel_active_pacer();
    core.kill_child_only();
    core.reap_child_and_socket();
    core.audio_ring.clear();
    core.engage_aa_audio();
    core.compositor
        .lock()
        .unwrap()
        .reset_stream(!preserve_live_overlay);

    {
        let mut pb = core.playback.lock().unwrap();
        *pb = Some(ActivePlayback {
            url: url.clone(),
            extracted: cached_extract.clone(),
            extracted_at: cached_extract.as_ref().map(|_| Instant::now()),
        });
    }

    if preserve_live_overlay {
        {
            let mut sync = core.fullscreen_sync.lock().unwrap();
            sync.awaiting_idr = false;
            sync.overlay_until = None;
            sync.live_mode = LiveOverlayMode::Visible;
        }
        core.overlay_ui.lock().unwrap().hide_until = None;
        core.fullscreen_flag.store(false, Ordering::Release);
        core.live_overlay_flag.store(true, Ordering::Release);
        core.overlay_repaint_needed.store(true, Ordering::Release);
        if core.ring.active_source() != VideoSource::Youtube {
            core.ring.set_active_source(VideoSource::Youtube);
        }
    } else {
        {
            let mut sync = core.fullscreen_sync.lock().unwrap();
            sync.awaiting_idr = enter_fullscreen_on_ready;
            sync.overlay_until =
                (!enter_fullscreen_on_ready).then(|| Instant::now() + OVERLAY_AUTO_HIDE_DELAY);
            sync.live_mode = LiveOverlayMode::Hidden;
        }
        core.fullscreen_flag.store(false, Ordering::Release);
        core.live_overlay_flag.store(false, Ordering::Release);
        if core.ring.active_source() == VideoSource::Youtube {
            core.ring.set_active_source(VideoSource::TestPattern);
        }
    }

    {
        let mut st = core.state.lock().unwrap();
        st.active = true;
        st.playing = true;
        st.loading = true;
        st.fullscreen_video = false;
        st.video_id = video_id.or(cached_extract.as_ref().and_then(|e| e.video_id.clone()));
        st.title = title.or(cached_extract.as_ref().and_then(|e| e.title.clone()));
        st.channel = channel.or(cached_extract.as_ref().and_then(|e| e.channel.clone()));
        st.position_ms = start_ms;
        if let Some(ref ex) = cached_extract {
            st.duration_ms = ex.duration_ms;
            st.codec_label = ex.stream.codec_label.clone();
            st.width = ex.stream.width;
            st.height = ex.stream.height;
        }
        st.last_error = None;
    }
    if preserve_live_overlay {
        core.wake_overlay_thread();
    }

    let worker_core = core.clone();
    std::thread::Builder::new()
        .name(format!("cp2aa-yt-play-{my_gen}"))
        .spawn(move || {
            run_playback_worker(worker_core, my_gen, url, start_ms, cached_extract);
        })
        .ok();
}

fn is_gen_current(core: &EngineCore, my_gen: u64) -> bool {
    !core.stop.load(Ordering::Acquire) && core.play_gen.load(Ordering::Acquire) == my_gen
}

fn invalidate_playback_cache(core: &EngineCore, url_vid: Option<&str>, ex_vid: Option<&str>) {
    let mut cache = core.extract_cache.lock().unwrap();
    if let Some(v) = url_vid {
        cache.invalidate_video(v);
    }
    if let Some(v) = ex_vid {
        if Some(v) != url_vid {
            cache.invalidate_video(v);
        }
    }
}

fn run_playback_worker(
    core: Arc<EngineCore>,
    my_gen: u64,
    url: String,
    start_ms: u64,
    cached_extract: Option<ExtractedMedia>,
) {
    let net = wait_for_online_route(&core, true, || !is_gen_current(&core, my_gen));
    if !is_gen_current(&core, my_gen) {
        return;
    }
    run_playback_worker_with_net(core, my_gen, url, start_ms, cached_extract, net);
}

fn run_playback_worker_with_net(
    core: Arc<EngineCore>,
    my_gen: u64,
    url: String,
    start_ms: u64,
    cached_extract: Option<ExtractedMedia>,
    net: NetRouteInfo,
) {
    run_playback_attempt(core, my_gen, url, start_ms, cached_extract, net, false);
}

fn should_retry_rejected_stream(error: &str, already_retried: bool) -> bool {
    !already_retried
        && error.contains("read FLV header")
        && (error.contains("HTTP error 403") || error.contains("Server returned 403"))
}

fn run_playback_attempt(
    core: Arc<EngineCore>,
    my_gen: u64,
    url: String,
    start_ms: u64,
    cached_extract: Option<ExtractedMedia>,
    net: NetRouteInfo,
    force_ytdlp: bool,
) {
    if let Err(msg) = require_online_route(&net) {
        if is_gen_current(&core, my_gen) {
            tracing::warn!(
                url = %url,
                route_dev = ?net.route_dev,
                "youtube aborted: board offline (no bnep0/wlan0 default route)"
            );
            core.state.lock().unwrap().last_error = Some(msg.into());
            core.stop_all();
        }
        return;
    }

    let quality = core.state.lock().unwrap().quality;
    let is_bnep = net.route_dev.as_deref().is_some_and(is_pan_iface);
    let ipv4_only = net.ipv4_only_bnep;
    let url_vid = extract_video_id_from_url(&url);
    let cache_key = url_vid.as_ref().map(|vid| ExtractCacheKey {
        video_id: vid.clone(),
        quality,
        ipv4_only,
    });

    let extracted = if force_ytdlp {
        // Native player can report OK yet hand out an immediately rejected CDN URL.
        // Bypass both extraction caches and the native clients for this single retry.
        match extract_via_yt_dlp(&core, my_gen, &url, quality, is_bnep, ipv4_only) {
            Ok(ex) => ex,
            Err(e) => {
                if is_gen_current(&core, my_gen) {
                    core.state.lock().unwrap().last_error = Some(format!("{e:#}"));
                    core.stop_all();
                }
                return;
            }
        }
    } else {
        match cached_extract {
            Some(ex) => ex,
            None => {
                let hit = cache_key
                    .as_ref()
                    .and_then(|k| core.extract_cache.lock().unwrap().get(k, Instant::now()));
                match hit {
                    Some(ex) => ex,
                    None => {
                        match extract_stream(&core, my_gen, &url, quality, is_bnep, ipv4_only) {
                            Ok(ex) => {
                                if !ex.stream.is_live {
                                    if let Some(vid) =
                                        url_vid.clone().or_else(|| ex.video_id.clone())
                                    {
                                        let k = ExtractCacheKey {
                                            video_id: vid,
                                            quality,
                                            ipv4_only,
                                        };
                                        core.extract_cache.lock().unwrap().put(
                                            k,
                                            ex.clone(),
                                            Instant::now(),
                                        );
                                    }
                                }
                                ex
                            }
                            Err(e) => {
                                if is_gen_current(&core, my_gen) {
                                    tracing::warn!("youtube extract failed: {e:#}");
                                    core.state.lock().unwrap().last_error = Some(format!("{e:#}"));
                                    core.stop_all();
                                }
                                return;
                            }
                        }
                    }
                }
            }
        }
    };

    if !is_gen_current(&core, my_gen) {
        return;
    }

    {
        let mut pb = core.playback.lock().unwrap();
        if let Some(p) = pb.as_mut() {
            p.extracted = Some(extracted.clone());
            p.extracted_at = Some(Instant::now());
        }
    }
    {
        let mut st = core.state.lock().unwrap();
        if extracted.video_id.is_some() {
            st.video_id = extracted.video_id.clone();
        }
        if extracted.title.is_some() {
            st.title = extracted.title.clone();
        }
        if extracted.channel.is_some() {
            st.channel = extracted.channel.clone();
        }
        if extracted.duration_ms > 0 {
            st.duration_ms = extracted.duration_ms;
        }
        st.codec_label = extracted.stream.codec_label.clone();
        st.width = extracted.stream.width;
        st.height = extracted.stream.height;
    }

    let sock_path = prepare_audio_socket_path();
    let _ = std::fs::remove_file(&sock_path);

    #[cfg(unix)]
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => {
            let _ = l.set_nonblocking(false);
            l
        }
        Err(e) => {
            if is_gen_current(&core, my_gen) {
                core.state.lock().unwrap().last_error = Some(format!(
                    "youtube audio socket bind {}: {e}",
                    sock_path.display()
                ));
                core.stop_all();
            }
            return;
        }
    };

    let dual_copyts = uses_copyts_dual_seek(&extracted.stream, start_ms);
    let pacer = Arc::new(AvPacer::with_audio_origin(if dual_copyts {
        start_ms
    } else {
        0
    }));
    {
        let mut slot = core.active_pacer.lock().unwrap();
        if !is_gen_current(&core, my_gen) {
            pacer.cancel();
            return;
        }
        *slot = Some(pacer.clone());
    }

    let ffmpeg_args = build_ffmpeg_args_with_net(&extracted.stream, &sock_path, start_ms, is_bnep);
    tracing::info!(
        route = ?net.route_dev,
        is_bnep,
        width = extracted.stream.width,
        height = extracted.stream.height,
        zero_copy = extracted.stream.zero_copy,
        start_ms,
        "youtube: playback pipeline starting"
    );
    let mut cmd = Command::new("ffmpeg");
    cmd.args(&ffmpeg_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            pacer.cancel();
            let _ = std::fs::remove_file(&sock_path);
            if is_gen_current(&core, my_gen) {
                invalidate_playback_cache(&core, url_vid.as_deref(), extracted.video_id.as_deref());
                core.state.lock().unwrap().last_error = Some(format!("spawn ffmpeg: {e}"));
                core.stop_all();
            }
            return;
        }
    };

    let stdout = child.stdout.take().expect("ffmpeg stdout piped");
    let stderr = child.stderr.take();

    {
        let mut guard = core.active_child.lock().unwrap();
        if !is_gen_current(&core, my_gen) {
            pacer.cancel();
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&sock_path);
            return;
        }
        guard.reap_and_cleanup();
        guard.owner_gen = my_gen;
        guard.child = Some(child);
        guard.sock_path = Some(sock_path.clone());
    }

    #[cfg(unix)]
    let audio_join = {
        let audio_core = core.clone();
        let audio_pacer = pacer.clone();
        std::thread::Builder::new()
            .name(format!("cp2aa-yt-audio-{my_gen}"))
            .spawn(move || run_audio_socket_reader(audio_core, audio_pacer, my_gen, listener))
            .ok()
    };
    #[cfg(not(unix))]
    let audio_join: Option<std::thread::JoinHandle<()>> = None;

    core.audio_ring.clear();

    let pacer_join = {
        let pacer_core = core.clone();
        let pacer_copy = pacer.clone();
        std::thread::Builder::new()
            .name(format!("cp2aa-yt-pacer-{my_gen}"))
            .spawn(move || run_av_pacer(pacer_core, pacer_copy, my_gen))
            .ok()
    };

    let stderr_tail = stderr.map(|err_pipe| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err_pipe.take(8192).read_to_string(&mut s);
            s
        })
    });

    let stream_res = read_flv_stream(&core, &pacer, my_gen, stdout, start_ms, dual_copyts);
    let mut retry_rejected_stream = false;
    if let Err(ref e) = stream_res {
        pacer.cancel();
        if is_gen_current(&core, my_gen) {
            invalidate_playback_cache(&core, url_vid.as_deref(), extracted.video_id.as_deref());
            let extra = stderr_tail
                .and_then(|j| j.join().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            let msg = if extra.is_empty() {
                format!("{e:#}")
            } else {
                format!("{e:#} ({extra})")
            };
            retry_rejected_stream = should_retry_rejected_stream(&msg, force_ytdlp);
            tracing::warn!("youtube stream error: {msg}");
            core.state.lock().unwrap().last_error = Some(msg);
        }
    } else {
        pacer.mark_video_eof();
    }

    if let Some(j) = pacer_join {
        let _ = j.join();
    }
    pacer.cancel();
    if let Some(j) = audio_join {
        let _ = j.join();
    }
    if retry_rejected_stream && is_gen_current(&core, my_gen) {
        core.reap_if_gen(my_gen);
        core.state.lock().unwrap().last_error = None;
        tracing::info!("youtube: retrying rejected startup URL once via yt-dlp");
        run_playback_attempt(core, my_gen, url, start_ms, None, net, true);
        return;
    }
    if is_gen_current(&core, my_gen) {
        core.stop_all();
    } else {
        core.reap_if_gen(my_gen);
    }
}

#[cfg(unix)]
fn run_audio_socket_reader(
    core: Arc<EngineCore>,
    pacer: Arc<AvPacer>,
    my_gen: u64,
    listener: UnixListener,
) {
    let _ = listener.set_nonblocking(true);
    let stream = loop {
        if !is_gen_current(&core, my_gen) || pacer.is_cancelled() {
            pacer.mark_audio_eof();
            return;
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                pacer.mark_audio_eof();
                return;
            }
        }
    };
    pacer.mark_audio_connected();
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut reader = stream;
    let mut buf = [0u8; AUDIO_READ_CHUNK_BYTES];
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;

    while is_gen_current(&core, my_gen) && !pacer.is_cancelled() {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut offset = 0usize;
                if carry_len > 0 {
                    let need = 4 - carry_len;
                    if n < need {
                        carry[carry_len..carry_len + n].copy_from_slice(&buf[..n]);
                        carry_len += n;
                        continue;
                    }
                    carry[carry_len..4].copy_from_slice(&buf[..need]);
                    if !pacer.push_audio(&carry) {
                        break;
                    }
                    carry_len = 0;
                    offset = need;
                }
                let rem = n - offset;
                let aligned = rem & !3;
                if aligned > 0 && !pacer.push_audio(&buf[offset..offset + aligned]) {
                    break;
                }
                let tail = rem - aligned;
                if tail > 0 {
                    carry[..tail].copy_from_slice(&buf[offset + aligned..n]);
                    carry_len = tail;
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    pacer.mark_audio_eof();
}

fn flv_video_cts_ms(tag: &[u8]) -> i32 {
    if tag.len() < 5 || (tag[0] & 0x0F) != 7 || tag[1] != 1 {
        return 0;
    }
    let raw = ((tag[2] as u32) << 16) | ((tag[3] as u32) << 8) | (tag[4] as u32);
    ((raw << 8) as i32) >> 8
}

fn read_flv_stream<R: Read>(
    core: &Arc<EngineCore>,
    pacer: &Arc<AvPacer>,
    my_gen: u64,
    reader: R,
    seek_start_ms: u64,
    use_copyts: bool,
) -> Result<()> {
    let mut br = BufReader::with_capacity(64 * 1024, reader);
    read_flv_header(&mut br)?;
    let mut normalizer = AvcAuNormalizer::default();
    let prev_last = core.last_pts_90khz.load(Ordering::Acquire);
    let base_pts = prev_last.saturating_add(3_000);
    core.pts_base_90khz.store(base_pts, Ordering::Release);
    let mut prev_pts_ms = 0u64;

    while is_gen_current(core, my_gen) {
        let Some((tag_type, tag_ms, payload)) = read_next_flv_tag(&mut br)? else {
            break;
        };
        if tag_type != 9 || payload.is_empty() {
            continue;
        }
        let cts_ms = flv_video_cts_ms(&payload);
        let rel_ms = (i64::from(tag_ms) + i64::from(cts_ms)).max(0) as u64;
        let pts_ms = rel_ms.max(prev_pts_ms);
        prev_pts_ms = pts_ms;
        let pts_90khz = base_pts.saturating_add(pts_ms.saturating_mul(90)).max(
            core.last_pts_90khz
                .load(Ordering::Acquire)
                .saturating_add(1),
        );
        if let Some(frame) = normalizer.on_video_tag(&payload, pts_90khz)? {
            core.last_pts_90khz.store(pts_90khz, Ordering::Release);
            let pos_ms = if use_copyts {
                pts_ms
            } else {
                seek_start_ms.saturating_add(pts_ms)
            };
            if !pacer.push_video(PacedVideoFrame {
                pts_ms,
                pos_ms,
                frame,
                width: normalizer.width,
                height: normalizer.height,
            }) {
                break;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PacedVideoFrame {
    pts_ms: u64,
    pos_ms: u64,
    frame: Frame,
    width: u32,
    height: u32,
}

#[derive(Debug)]
struct AvPacerInner {
    video_frames: VecDeque<PacedVideoFrame>,
    audio_bytes: VecDeque<u8>,
    audio_connected: bool,
    audio_eof: bool,
    video_eof: bool,
    cancelled: bool,
}

impl AvPacerInner {
    fn video_span_ms(&self) -> u64 {
        if let (Some(first), Some(last)) = (self.video_frames.front(), self.video_frames.back()) {
            last.pts_ms.saturating_sub(first.pts_ms)
        } else {
            0
        }
    }

    fn audio_buffered_ms(&self) -> u64 {
        (self.audio_bytes.len() / AUDIO_BYTES_PER_MS) as u64
    }

    fn audio_pending_for_backpressure(&self) -> bool {
        self.audio_connected && !self.audio_eof
    }
}

#[derive(Debug)]
struct AvPacer {
    mu: Mutex<AvPacerInner>,
    cv: Condvar,
    soft_high_water_ms: u64,
    hard_high_water_ms: u64,
    preroll_ms: u64,
    rebuffer_ms: u64,
    audio_lead_ms: u64,
    audio_origin_ms: u64,
    audio_connect_grace: Duration,
    underrun_rebuffer: Duration,
}

impl Default for AvPacer {
    fn default() -> Self {
        Self::with_audio_origin(0)
    }
}

impl AvPacer {
    fn with_audio_origin(audio_origin_ms: u64) -> Self {
        Self::with_config(
            PREROLL_MS,
            REBUFFER_MS,
            SOFT_HIGH_WATER_MS,
            HARD_HIGH_WATER_MS,
            AUDIO_LEAD_MS,
            Duration::from_millis(AUDIO_CONNECT_GRACE_MS),
            Duration::from_millis(UNDERRUN_REBUFFER_MS),
        )
        .with_origin(audio_origin_ms)
    }

    fn with_origin(mut self, audio_origin_ms: u64) -> Self {
        self.audio_origin_ms = audio_origin_ms;
        self
    }

    fn with_config(
        preroll_ms: u64,
        rebuffer_ms: u64,
        soft_high_water_ms: u64,
        hard_high_water_ms: u64,
        audio_lead_ms: u64,
        audio_connect_grace: Duration,
        underrun_rebuffer: Duration,
    ) -> Self {
        Self {
            mu: Mutex::new(AvPacerInner {
                video_frames: VecDeque::new(),
                audio_bytes: VecDeque::new(),
                audio_connected: false,
                audio_eof: false,
                video_eof: false,
                cancelled: false,
            }),
            cv: Condvar::new(),
            soft_high_water_ms,
            hard_high_water_ms,
            preroll_ms,
            rebuffer_ms,
            audio_lead_ms,
            audio_origin_ms: 0,
            audio_connect_grace,
            underrun_rebuffer,
        }
    }

    fn cancel(&self) {
        let mut g = self.mu.lock().unwrap();
        g.cancelled = true;
        self.cv.notify_all();
    }

    fn is_cancelled(&self) -> bool {
        self.mu.lock().unwrap().cancelled
    }

    fn mark_audio_connected(&self) {
        let mut g = self.mu.lock().unwrap();
        g.audio_connected = true;
        self.cv.notify_all();
    }

    fn mark_audio_eof(&self) {
        let mut g = self.mu.lock().unwrap();
        g.audio_eof = true;
        self.cv.notify_all();
    }

    fn mark_video_eof(&self) {
        let mut g = self.mu.lock().unwrap();
        g.video_eof = true;
        self.cv.notify_all();
    }

    fn push_video(&self, mut item: PacedVideoFrame) -> bool {
        let mut g = self.mu.lock().unwrap();
        loop {
            if g.cancelled {
                return false;
            }
            let vid_ms = g.video_span_ms();
            let aud_ms = g.audio_buffered_ms();
            let soft_full = vid_ms >= self.soft_high_water_ms
                && (!g.audio_pending_for_backpressure() || aud_ms >= self.soft_high_water_ms);
            let hard_full = vid_ms >= self.hard_high_water_ms;
            if !soft_full && !hard_full {
                break;
            }
            g = self
                .cv
                .wait_timeout(g, Duration::from_millis(25))
                .unwrap()
                .0;
        }
        if let Some(last_pts) = g.video_frames.back().map(|f| f.pts_ms) {
            if item.pts_ms < last_pts {
                item.pts_ms = last_pts;
            }
        }
        g.video_frames.push_back(item);
        self.cv.notify_all();
        true
    }

    fn push_audio(&self, pcm_s16le: &[u8]) -> bool {
        let aligned = pcm_s16le.len() & !3;
        if aligned == 0 {
            return !self.mu.lock().unwrap().cancelled;
        }
        let mut g = self.mu.lock().unwrap();
        g.audio_connected = true;
        loop {
            if g.cancelled {
                return false;
            }
            let aud_ms = g.audio_buffered_ms();
            let vid_ms = g.video_span_ms();
            let soft_full = aud_ms >= self.soft_high_water_ms
                && (g.video_eof || vid_ms >= self.soft_high_water_ms);
            let hard_full = aud_ms >= self.hard_high_water_ms;
            if !soft_full && !hard_full {
                break;
            }
            g = self
                .cv
                .wait_timeout(g, Duration::from_millis(25))
                .unwrap()
                .0;
        }
        g.audio_bytes.extend(&pcm_s16le[..aligned]);
        self.cv.notify_all();
        true
    }

    fn is_preroll_ready(&self, g: &AvPacerInner, target_ms: u64, wait_started: Instant) -> bool {
        let has_video = !g.video_frames.is_empty();
        if !has_video {
            return g.video_eof;
        }
        let video_ready = g.video_eof || g.video_span_ms() >= target_ms;
        if !video_ready {
            return false;
        }
        if g.audio_eof {
            return true;
        }
        if g.audio_connected {
            return g.audio_buffered_ms() >= target_ms;
        }
        wait_started.elapsed() >= self.audio_connect_grace
    }

    fn audio_pts_ms(audio_origin_ms: u64, consumed_bytes: u64) -> u64 {
        audio_origin_ms.saturating_add(consumed_bytes / (AUDIO_BYTES_PER_MS as u64))
    }

    fn run_drain<FV, FA, FR>(&self, mut on_video: FV, mut on_audio: FA, mut on_rebuffer: FR)
    where
        FV: FnMut(PacedVideoFrame),
        FA: FnMut(&[u8]),
        FR: FnMut(bool),
    {
        #[derive(Clone, Copy)]
        enum Phase {
            Buffering {
                target_ms: u64,
                since: Instant,
            },
            Playing {
                wall_origin: Instant,
                media_origin_ms: u64,
                underrun_since: Option<Instant>,
            },
        }

        let mut phase = Phase::Buffering {
            target_ms: self.preroll_ms,
            since: Instant::now(),
        };
        let mut audio_consumed_bytes: u64 = 0;

        loop {
            let mut due_video = Vec::new();
            let mut due_audio: Vec<Vec<u8>> = Vec::new();
            let mut entered_rebuffer = false;
            let mut finished = false;
            let sleep_for;

            {
                let mut g = self.mu.lock().unwrap();
                match phase {
                    Phase::Buffering { target_ms, since } => {
                        while !g.cancelled && !self.is_preroll_ready(&g, target_ms, since) {
                            g = self
                                .cv
                                .wait_timeout(g, Duration::from_millis(25))
                                .unwrap()
                                .0;
                        }
                        if g.cancelled {
                            return;
                        }
                        if g.video_frames.is_empty() && g.video_eof {
                            while g.audio_bytes.len() >= AUDIO_TICK_BYTES {
                                let chunk: Vec<u8> =
                                    g.audio_bytes.drain(..AUDIO_TICK_BYTES).collect();
                                audio_consumed_bytes =
                                    audio_consumed_bytes.saturating_add(chunk.len() as u64);
                                due_audio.push(chunk);
                            }
                            if g.audio_eof && g.audio_bytes.len() >= 4 {
                                let rem = g.audio_bytes.len() & !3;
                                let chunk: Vec<u8> = g.audio_bytes.drain(..rem).collect();
                                audio_consumed_bytes =
                                    audio_consumed_bytes.saturating_add(chunk.len() as u64);
                                due_audio.push(chunk);
                            }
                            finished =
                                !g.audio_connected || g.audio_eof || g.audio_bytes.is_empty();
                            sleep_for = Duration::from_millis(10);
                        } else {
                            let media_origin_ms = g
                                .video_frames
                                .front()
                                .map(|f| f.pts_ms)
                                .unwrap_or(self.audio_origin_ms);
                            let cur_audio_ms =
                                Self::audio_pts_ms(self.audio_origin_ms, audio_consumed_bytes);
                            if cur_audio_ms.saturating_add(40) < media_origin_ms {
                                let gap_ms = media_origin_ms - cur_audio_ms;
                                let drop_bytes = ((gap_ms as usize)
                                    .saturating_mul(AUDIO_BYTES_PER_MS)
                                    .min(g.audio_bytes.len()))
                                    & !3;
                                if drop_bytes > 0 {
                                    g.audio_bytes.drain(..drop_bytes);
                                    audio_consumed_bytes =
                                        audio_consumed_bytes.saturating_add(drop_bytes as u64);
                                }
                            }
                            tracing::info!(
                                waited_ms = since.elapsed().as_millis() as u64,
                                video_frames = g.video_frames.len(),
                                video_buffer_ms = g.video_span_ms(),
                                audio_buffer_ms = g.audio_buffered_ms(),
                                "youtube: buffered playback ready"
                            );
                            phase = Phase::Playing {
                                wall_origin: Instant::now(),
                                media_origin_ms,
                                underrun_since: None,
                            };
                            self.cv.notify_all();
                            continue;
                        }
                    }
                    Phase::Playing {
                        wall_origin,
                        media_origin_ms,
                        mut underrun_since,
                    } => {
                        if g.cancelled {
                            return;
                        }
                        let now = Instant::now();
                        let elapsed_ms =
                            now.saturating_duration_since(wall_origin).as_millis() as u64;
                        let media_now_ms = media_origin_ms.saturating_add(elapsed_ms);
                        let audio_target_pts_ms = media_now_ms.saturating_add(self.audio_lead_ms);

                        while Self::audio_pts_ms(self.audio_origin_ms, audio_consumed_bytes)
                            .saturating_add(AUDIO_TICK_MS)
                            <= audio_target_pts_ms
                            && g.audio_bytes.len() >= AUDIO_TICK_BYTES
                        {
                            let chunk: Vec<u8> = g.audio_bytes.drain(..AUDIO_TICK_BYTES).collect();
                            due_audio.push(chunk);
                            audio_consumed_bytes =
                                audio_consumed_bytes.saturating_add(AUDIO_TICK_BYTES as u64);
                        }

                        if g.video_eof
                            && g.video_frames.is_empty()
                            && g.audio_eof
                            && g.audio_bytes.len() >= 4
                            && g.audio_bytes.len() < AUDIO_TICK_BYTES
                            && Self::audio_pts_ms(self.audio_origin_ms, audio_consumed_bytes)
                                <= audio_target_pts_ms
                        {
                            let rem = g.audio_bytes.len() & !3;
                            let chunk: Vec<u8> = g.audio_bytes.drain(..rem).collect();
                            audio_consumed_bytes =
                                audio_consumed_bytes.saturating_add(chunk.len() as u64);
                            due_audio.push(chunk);
                        }

                        while let Some(front) = g.video_frames.front() {
                            if front.pts_ms.saturating_sub(media_origin_ms) <= elapsed_ms {
                                due_video.push(g.video_frames.pop_front().unwrap());
                            } else {
                                break;
                            }
                        }

                        if !due_audio.is_empty() || !due_video.is_empty() {
                            self.cv.notify_all();
                        }

                        let all_video_done = g.video_eof && g.video_frames.is_empty();
                        let all_audio_done =
                            !g.audio_connected || (g.audio_eof && g.audio_bytes.len() < 4);
                        if all_video_done && all_audio_done {
                            finished = true;
                            sleep_for = Duration::from_millis(0);
                        } else {
                            let cur_audio_pts_ms =
                                Self::audio_pts_ms(self.audio_origin_ms, audio_consumed_bytes);
                            let video_starved = g.video_frames.is_empty() && !g.video_eof;
                            let audio_starved = g.audio_connected
                                && !g.audio_eof
                                && g.audio_bytes.len() < AUDIO_TICK_BYTES
                                && cur_audio_pts_ms.saturating_add(AUDIO_TICK_MS)
                                    <= audio_target_pts_ms;

                            if (video_starved || audio_starved)
                                && due_video.is_empty()
                                && due_audio.is_empty()
                            {
                                let start = *underrun_since.get_or_insert(now);
                                if now.duration_since(start) >= self.underrun_rebuffer {
                                    tracing::info!(
                                        video_starved,
                                        audio_starved,
                                        video_frames = g.video_frames.len(),
                                        video_buffer_ms = g.video_span_ms(),
                                        audio_buffer_ms = g.audio_buffered_ms(),
                                        "youtube: input starvation; rebuffering"
                                    );
                                    entered_rebuffer = true;
                                    phase = Phase::Buffering {
                                        target_ms: self.rebuffer_ms,
                                        since: now,
                                    };
                                    self.cv.notify_all();
                                    sleep_for = Duration::from_millis(0);
                                } else {
                                    phase = Phase::Playing {
                                        wall_origin,
                                        media_origin_ms,
                                        underrun_since,
                                    };
                                    sleep_for = Duration::from_millis(12);
                                }
                            } else {
                                underrun_since = None;
                                phase = Phase::Playing {
                                    wall_origin,
                                    media_origin_ms,
                                    underrun_since,
                                };
                                let next_vid_ms = g
                                    .video_frames
                                    .front()
                                    .map(|f| {
                                        f.pts_ms
                                            .saturating_sub(media_origin_ms)
                                            .saturating_sub(elapsed_ms)
                                            .clamp(2, 20)
                                    })
                                    .unwrap_or(20);
                                let next_aud_ms = if g.audio_connected && !g.audio_eof {
                                    cur_audio_pts_ms
                                        .saturating_add(AUDIO_TICK_MS)
                                        .saturating_sub(audio_target_pts_ms)
                                        .clamp(2, 20)
                                } else {
                                    20
                                };
                                sleep_for = Duration::from_millis(next_vid_ms.min(next_aud_ms));
                            }
                        }
                    }
                }
            }

            for chunk in due_audio {
                on_audio(&chunk);
            }
            for vf in due_video {
                on_video(vf);
            }
            if entered_rebuffer {
                on_rebuffer(true);
                continue;
            }
            if finished {
                return;
            }

            let g = self.mu.lock().unwrap();
            if g.cancelled {
                return;
            }
            let _ = self.cv.wait_timeout(g, sleep_for);
        }
    }
}

fn run_av_pacer(core: Arc<EngineCore>, pacer: Arc<AvPacer>, my_gen: u64) {
    pacer.run_drain(
        |vf| {
            if is_gen_current(&core, my_gen) {
                core.deliver_video_frame(vf.frame, vf.pos_ms, vf.width, vf.height);
            }
        },
        |pcm| {
            if is_gen_current(&core, my_gen) {
                core.audio_ring.push_media_48k_stereo_s16le(pcm);
                core.state.lock().unwrap().audio_chunks_forwarded += 1;
            }
        },
        |rebuffering| {
            if rebuffering && is_gen_current(&core, my_gen) {
                core.audio_ring.clear();
                core.state.lock().unwrap().loading = true;
            }
        },
    );
}

fn prepare_audio_socket_path() -> PathBuf {
    let pid = std::process::id();
    let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    let run_dir = Path::new("/run/cp2aa");
    if run_dir.is_dir() || std::fs::create_dir_all(run_dir).is_ok() {
        return run_dir.join(format!("yt_audio_{pid}_{seq}.sock"));
    }
    std::env::temp_dir().join(format!("yt_audio_{pid}_{seq}.sock"))
}

static SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);

fn abort_search_offline(
    core: &EngineCore,
    my_search_gen: u64,
    q: String,
    net: &NetRouteInfo,
    msg: &str,
) {
    tracing::warn!(
        query = %q,
        route_dev = ?net.route_dev,
        "youtube aborted: board offline (no bnep0/wlan0 default route)"
    );
    let mut st = core.state.lock().unwrap();
    if core.search_gen.load(Ordering::Acquire) == my_search_gen {
        st.query = q;
        st.searching = false;
        st.last_error = Some(msg.into());
    }
}

fn execute_search_and_thumbs(core: &EngineCore, my_search_gen: u64, q: &str, net: &NetRouteInfo) {
    let res = perform_youtube_search_with_cancel(q, SEARCH_LIMIT, net.ipv4_only_bnep, || {
        core.stop.load(Ordering::Acquire)
            || core.search_gen.load(Ordering::Acquire) != my_search_gen
    });
    let targets: Vec<(usize, String)> = {
        let mut st = core.state.lock().unwrap();
        if core.search_gen.load(Ordering::Acquire) != my_search_gen {
            return;
        }
        st.searching = false;
        match res {
            Ok(items) => {
                let list: Vec<(usize, String)> = items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| is_valid_video_id(&item.video_id))
                    .map(|(idx, item)| (idx, item.video_id.clone()))
                    .collect();
                st.results = items;
                st.thumb_seq = st.thumb_seq.saturating_add(1);
                st.last_error = None;
                list
            }
            Err(e) => {
                tracing::warn!("youtube search failed: {e:#}");
                st.last_error = Some(format!("search failed: {e:#}"));
                return;
            }
        }
    };
    let is_bnep = net.route_dev.as_deref().is_some_and(is_pan_iface);
    let batch_size = if is_bnep { 2 } else { 4 };
    let ipv4_only = net.ipv4_only_bnep;
    run_thumbnail_batches(core, my_search_gen, batch_size, &targets, |vid| {
        fetch_and_decode_thumb(vid, ipv4_only).ok()
    });
}

fn spawn_search_worker(core: Arc<EngineCore>, query: String) {
    let q = query.trim().to_string();
    if q.is_empty() {
        return;
    }
    let net = refresh_net_state(&core);
    if !net.online && core.aa.is_some() {
        let my_search_gen = core.search_gen.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut st = core.state.lock().unwrap();
            st.query = q.clone();
            st.searching = true;
            st.last_error = None;
        }
        std::thread::Builder::new()
            .name("cp2aa-yt-search".into())
            .spawn(move || {
                let waited = wait_for_online_route(&core, true, || {
                    core.search_gen.load(Ordering::Acquire) != my_search_gen
                });
                if core.stop.load(Ordering::Acquire)
                    || core.search_gen.load(Ordering::Acquire) != my_search_gen
                {
                    return;
                }
                if let Err(msg) = require_online_route(&waited) {
                    abort_search_offline(&core, my_search_gen, q, &waited, msg);
                    return;
                }
                execute_search_and_thumbs(&core, my_search_gen, &q, &waited);
            })
            .ok();
        return;
    }
    spawn_search_worker_with_net(core, q, net);
}

fn spawn_search_worker_with_net(core: Arc<EngineCore>, query: String, net: NetRouteInfo) {
    let q = query.trim().to_string();
    if q.is_empty() {
        return;
    }
    let my_search_gen = core.search_gen.fetch_add(1, Ordering::AcqRel) + 1;
    if let Err(msg) = require_online_route(&net) {
        abort_search_offline(&core, my_search_gen, q, &net, msg);
        return;
    }
    {
        let mut st = core.state.lock().unwrap();
        st.query = q.clone();
        st.searching = true;
        st.last_error = None;
    }
    std::thread::Builder::new()
        .name("cp2aa-yt-search".into())
        .spawn(move || {
            execute_search_and_thumbs(&core, my_search_gen, &q, &net);
        })
        .ok();
}

fn spawn_update_worker(core: Arc<EngineCore>) {
    let ipv4_only = refresh_net_state(&core).ipv4_only_bnep;
    {
        let mut st = core.state.lock().unwrap();
        if st.updating_engine {
            return;
        }
        st.updating_engine = true;
        st.update_status = Some("Downloading yt-dlp...".into());
        st.last_error = None;
    }
    std::thread::Builder::new()
        .name("cp2aa-yt-update".into())
        .spawn(move || {
            let res = update_yt_dlp_binary(ipv4_only);
            let mut st = core.state.lock().unwrap();
            st.updating_engine = false;
            match res {
                Ok(ver) => {
                    st.update_status = Some(format!("yt-dlp updated ({ver})"));
                    st.last_error = None;
                }
                Err(e) => {
                    tracing::warn!("yt-dlp update failed: {e:#}");
                    st.update_status = Some("Update failed".into());
                    st.last_error = Some(format!("update failed: {e:#}"));
                }
            }
        })
        .ok();
}

fn update_yt_dlp_binary(ipv4_only: bool) -> Result<String> {
    let tmp = Path::new(DATA_YT_DLP_TMP_PATH);
    let dst = Path::new(DATA_YT_DLP_PATH);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).context("create /data/bin")?;
    }
    let _ = std::fs::remove_file(tmp);

    let mut curl_args = Vec::new();
    if ipv4_only {
        curl_args.push("-4");
    }
    curl_args.extend([
        "-fL",
        "--retry",
        "2",
        "--connect-timeout",
        "15",
        "--max-time",
        "120",
        "-o",
        DATA_YT_DLP_TMP_PATH,
        YT_DLP_RELEASE_URL,
    ]);
    let out = Command::new("curl")
        .args(&curl_args)
        .output()
        .context("run curl to download yt-dlp")?;
    if !out.status.success() {
        let _ = std::fs::remove_file(tmp);
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("curl download yt-dlp failed: {}", err.trim());
    }

    #[cfg(unix)]
    {
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(tmp, perms).context("chmod yt-dlp.tmp")?;
    }

    let ver_out = Command::new(PYTHON3_PATH)
        .args([DATA_YT_DLP_TMP_PATH, "--version"])
        .output()
        .context("verify yt-dlp.tmp with python3")?;
    if !ver_out.status.success() {
        let _ = std::fs::remove_file(tmp);
        let err = String::from_utf8_lossy(&ver_out.stderr);
        bail!("yt-dlp verification failed: {}", err.trim());
    }
    let version = String::from_utf8_lossy(&ver_out.stdout).trim().to_string();
    if version.is_empty() {
        let _ = std::fs::remove_file(tmp);
        bail!("yt-dlp returned empty version");
    }

    std::fs::rename(tmp, dst).context("atomic rename yt-dlp")?;
    Ok(version)
}

fn resolve_yt_dlp_invocation() -> (String, Vec<String>) {
    let candidate = [DATA_YT_DLP_PATH, ROM_YT_DLP_PATH]
        .into_iter()
        .find(|p| Path::new(p).exists());
    match candidate {
        Some(path) if Path::new(PYTHON3_PATH).exists() => {
            (PYTHON3_PATH.to_string(), vec![path.to_string()])
        }
        Some(path) => (path.to_string(), Vec::new()),
        None => ("yt-dlp".to_string(), Vec::new()),
    }
}

fn run_command_bounded_io<F>(
    prog: &str,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
    envs: &[(&str, &str)],
    timeout: Duration,
    cancelled: F,
) -> Result<Vec<u8>>
where
    F: Fn() -> bool,
{
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().with_context(|| format!("spawn {prog}"))?;

    if let Some(bytes) = stdin_bytes {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(bytes);
            let _ = stdin.flush();
        }
    }

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();

    let out_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(ref mut r) = out_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(ref mut r) = err_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{prog} cancelled");
        }
        match child.try_wait()? {
            Some(st) => break st,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{prog} timed out");
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    if !status.success() {
        let msg = String::from_utf8_lossy(&stderr);
        bail!("{prog} exited {}: {}", status, msg.trim());
    }
    Ok(stdout)
}

fn run_command_bounded<F>(
    prog: &str,
    args: &[String],
    timeout: Duration,
    cancelled: F,
) -> Result<Vec<u8>>
where
    F: Fn() -> bool,
{
    run_command_bounded_io(prog, args, None, &[], timeout, cancelled)
}

fn run_yt_dlp_json_with_cancel<F>(
    args: &[String],
    envs: &[(&str, &str)],
    timeout: Duration,
    cancelled: F,
) -> Result<Value>
where
    F: Fn() -> bool,
{
    let (prog, mut prefix) = resolve_yt_dlp_invocation();
    let mut full_args = Vec::with_capacity(prefix.len() + args.len());
    full_args.append(&mut prefix);
    full_args.extend(args.iter().cloned());
    let stdout = run_command_bounded_io(&prog, &full_args, None, envs, timeout, cancelled)?;
    serde_json::from_slice(&stdout).context("parse yt-dlp JSON output")
}

pub(crate) fn build_yt_dlp_extract_args(
    js_runtime: &str,
    url: &str,
    ipv4_only: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    if ipv4_only {
        args.push("--force-ipv4".into());
    }
    args.extend(
        [
            "--js-runtimes",
            js_runtime,
            "--no-playlist",
            "--no-warnings",
            "--no-check-formats",
            "--cache-dir",
            YT_DLP_CACHE_DIR,
            "--extractor-args",
            "youtube:player_client=android,ios,web",
            "-J",
            "--",
            url,
        ]
        .into_iter()
        .map(String::from),
    );
    args
}

pub(crate) fn build_yt_dlp_search_args(
    js_runtime: &str,
    spec: &str,
    ipv4_only: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    if ipv4_only {
        args.push("--force-ipv4".into());
    }
    args.extend(
        [
            "--js-runtimes",
            js_runtime,
            "--flat-playlist",
            "--no-warnings",
            "-J",
            "--",
            spec,
        ]
        .into_iter()
        .map(String::from),
    );
    args
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InnertubePlayerClient {
    Android,
    Ios,
}

impl InnertubePlayerClient {
    const fn label(self) -> &'static str {
        match self {
            InnertubePlayerClient::Android => "ANDROID",
            InnertubePlayerClient::Ios => "IOS",
        }
    }

    const fn client_name_header(self) -> &'static str {
        match self {
            InnertubePlayerClient::Android => INNERTUBE_ANDROID_CLIENT_NAME,
            InnertubePlayerClient::Ios => INNERTUBE_IOS_CLIENT_NAME,
        }
    }

    const fn client_version(self) -> &'static str {
        match self {
            InnertubePlayerClient::Android => INNERTUBE_ANDROID_VERSION,
            InnertubePlayerClient::Ios => INNERTUBE_IOS_VERSION,
        }
    }

    const fn user_agent(self) -> &'static str {
        match self {
            InnertubePlayerClient::Android => INNERTUBE_ANDROID_UA,
            InnertubePlayerClient::Ios => INNERTUBE_IOS_UA,
        }
    }

    fn player_payload(self, video_id: &str) -> Value {
        let client = match self {
            InnertubePlayerClient::Android => serde_json::json!({
                "clientName": "ANDROID",
                "clientVersion": INNERTUBE_ANDROID_VERSION,
                "androidSdkVersion": 34,
                "osName": "Android",
                "osVersion": "14",
                "hl": "th",
                "gl": "TH"
            }),
            InnertubePlayerClient::Ios => serde_json::json!({
                "clientName": "IOS",
                "clientVersion": INNERTUBE_IOS_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
                "hl": "th",
                "gl": "TH"
            }),
        };
        serde_json::json!({
            "context": { "client": client },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true
        })
    }
}

pub(crate) fn build_innertube_player_curl_args(
    client: InnertubePlayerClient,
    ipv4_only: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    if ipv4_only {
        args.push("-4".into());
    }
    args.extend([
        "-fsSL".into(),
        "--compressed".into(),
        "--connect-timeout".into(),
        "6".into(),
        "--max-time".into(),
        "12".into(),
        "-H".into(),
        "Content-Type: application/json".into(),
        "-H".into(),
        format!("User-Agent: {}", client.user_agent()),
        "-H".into(),
        format!("X-YouTube-Client-Name: {}", client.client_name_header()),
        "-H".into(),
        format!("X-YouTube-Client-Version: {}", client.client_version()),
        "-d".into(),
        "@-".into(),
        INNERTUBE_PLAYER_URL.into(),
    ]);
    args
}

pub(crate) fn build_hls_curl_args(url: &str, client_ua: &str, ipv4_only: bool) -> Vec<String> {
    let mut args = Vec::new();
    if ipv4_only {
        args.push("-4".into());
    }
    args.extend([
        "-fsSL".into(),
        "--compressed".into(),
        "--connect-timeout".into(),
        "5".into(),
        "--max-time".into(),
        "8".into(),
    ]);
    if !client_ua.is_empty() {
        args.push("-A".into());
        args.push(client_ua.into());
    }
    args.push(url.into());
    args
}

pub(crate) fn parse_innertube_mime(mime: &str) -> (&'static str, String, String) {
    let media_type = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ext = match media_type.as_str() {
        "video/mp4" => "mp4",
        "audio/mp4" => "m4a",
        "video/webm" | "audio/webm" => "webm",
        "video/3gpp" => "3gp",
        _ => "",
    };

    let lower = mime.to_ascii_lowercase();
    let codecs_raw = lower.find("codecs=").map(|pos| {
        let rest = mime[pos + "codecs=".len()..].trim_start();
        if let Some(after_q) = rest.strip_prefix('"') {
            after_q.split('"').next().unwrap_or("")
        } else if let Some(after_q) = rest.strip_prefix('\'') {
            after_q.split('\'').next().unwrap_or("")
        } else {
            rest.split(';').next().unwrap_or("")
        }
    });

    let mut vcodec = String::new();
    let mut acodec = String::new();
    if let Some(codecs) = codecs_raw {
        for raw_tok in codecs.split(',') {
            let tok = raw_tok.trim();
            if tok.is_empty() {
                continue;
            }
            let lc = tok.to_ascii_lowercase();
            if lc.starts_with("avc1")
                || lc.starts_with("vp9")
                || lc.starts_with("vp09")
                || lc.starts_with("av01")
                || lc.starts_with("hev1")
                || lc.starts_with("hvc1")
                || lc.starts_with("mp4v")
                || lc.starts_with("vp8")
            {
                if vcodec.is_empty() {
                    vcodec = tok.to_string();
                }
            } else if lc.starts_with("mp4a")
                || lc.starts_with("opus")
                || lc.starts_with("vorbis")
                || lc.starts_with("ec-3")
                || lc.starts_with("ac-3")
                || lc.starts_with("flac")
            {
                if acodec.is_empty() {
                    acodec = tok.to_string();
                }
            } else if media_type.starts_with("video/") && vcodec.is_empty() {
                vcodec = tok.to_string();
            } else if media_type.starts_with("audio/") && acodec.is_empty() {
                acodec = tok.to_string();
            }
        }
    }

    if vcodec.is_empty() {
        vcodec = "none".into();
    }
    if acodec.is_empty() {
        acodec = "none".into();
    }
    (ext, vcodec, acodec)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlayerExtractOutcome {
    Direct(ExtractedMedia),
    Hls {
        manifest_url: String,
        video_id: Option<String>,
        title: Option<String>,
        channel: Option<String>,
        duration_ms: u64,
        is_live: bool,
        user_agent: String,
    },
}

fn json_u64_or_str(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

pub(crate) fn parse_innertube_player(
    json_bytes: &[u8],
    client_ua: &str,
    quality: YoutubeQuality,
    is_bnep: bool,
) -> Result<PlayerExtractOutcome> {
    let root: Value = serde_json::from_slice(json_bytes).context("parse youtubei player JSON")?;

    let status = root
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status != "OK" {
        let reason = root
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                root.pointer("/playabilityStatus/errorScreen/playerErrorMessageRenderer/reason")
                    .map(extract_yt_text)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| {
                if status.is_empty() {
                    "unknown playability status".to_string()
                } else {
                    status.to_string()
                }
            });
        bail!("player unplayable ({status}): {reason}");
    }

    let details = root.get("videoDetails");
    let video_id = details
        .and_then(|d| d.get("videoId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = details
        .and_then(|d| d.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let channel = details
        .and_then(|d| d.get("author"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let length_secs = json_u64_or_str(details.and_then(|d| d.get("lengthSeconds"))).unwrap_or(0);

    let hls_manifest_url = root
        .pointer("/streamingData/hlsManifestUrl")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .map(str::to_string);

    let is_live_flag = details
        .and_then(|d| d.get("isLive"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_live = is_live_flag || (length_secs == 0 && hls_manifest_url.is_some());
    let duration_ms = if is_live {
        0
    } else {
        length_secs.saturating_mul(1000)
    };

    if is_live {
        if let Some(manifest_url) = hls_manifest_url {
            return Ok(PlayerExtractOutcome::Hls {
                manifest_url,
                video_id,
                title,
                channel,
                duration_ms: 0,
                is_live: true,
                user_agent: client_ua.to_string(),
            });
        }
    }

    let mut synth_formats = Vec::new();
    for key in ["/streamingData/formats", "/streamingData/adaptiveFormats"] {
        let Some(arr) = root.pointer(key).and_then(Value::as_array) else {
            continue;
        };
        for f in arr {
            let Some(url) = f
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            else {
                continue;
            };
            let format_id = f
                .get("itag")
                .and_then(|v| {
                    v.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(str::to_string))
                })
                .unwrap_or_default();
            let mime = f.get("mimeType").and_then(Value::as_str).unwrap_or("");
            let (ext, vcodec, acodec) = parse_innertube_mime(mime);
            let width = f.get("width").and_then(Value::as_u64).unwrap_or(0);
            let height = f.get("height").and_then(Value::as_u64).unwrap_or(0);
            let bitrate_bps = f
                .get("averageBitrate")
                .or_else(|| f.get("bitrate"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            synth_formats.push(serde_json::json!({
                "format_id": format_id,
                "url": url,
                "ext": ext,
                "vcodec": vcodec,
                "acodec": acodec,
                "width": width,
                "height": height,
                "tbr": bitrate_bps / 1000.0,
            }));
        }
    }

    let synth_info = serde_json::json!({
        "http_headers": { "User-Agent": client_ua },
        "formats": synth_formats,
    });

    match select_stream_format(&synth_info, quality, is_bnep) {
        Ok(mut stream) => {
            stream.is_live = is_live;
            Ok(PlayerExtractOutcome::Direct(ExtractedMedia {
                video_id,
                title,
                channel,
                duration_ms,
                stream,
            }))
        }
        Err(err) => {
            if let Some(manifest_url) = hls_manifest_url {
                Ok(PlayerExtractOutcome::Hls {
                    manifest_url,
                    video_id,
                    title,
                    channel,
                    duration_ms,
                    is_live,
                    user_agent: client_ua.to_string(),
                })
            } else {
                Err(err)
            }
        }
    }
}

fn parse_hls_attrs(attr_str: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let bytes = attr_str.as_bytes();
    for i in 0..=bytes.len() {
        if i < bytes.len() && bytes[i] == b'"' {
            in_quotes = !in_quotes;
        } else if i == bytes.len() || (bytes[i] == b',' && !in_quotes) {
            let token = attr_str[start..i].trim();
            if let Some((k, v)) = token.split_once('=') {
                let key = k.trim().to_ascii_uppercase();
                let mut val = v.trim();
                if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                    val = &val[1..val.len() - 1];
                }
                out.push((key, val.to_string()));
            }
            start = i + 1;
        }
    }
    out
}

fn resolve_hls_url(base_url: &str, raw_uri: &str) -> String {
    let uri = raw_uri.trim();
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return uri.to_string();
    }
    if uri.starts_with("//") {
        let scheme = base_url.split("://").next().unwrap_or("https");
        return format!("{scheme}:{uri}");
    }
    if let Some((scheme, rest)) = base_url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or("");
        if uri.starts_with('/') {
            return format!("{scheme}://{authority}{uri}");
        }
        let path_part = base_url.split('?').next().unwrap_or(base_url);
        if let Some(last_slash) = path_part.rfind('/') {
            if last_slash >= scheme.len() + 3 {
                return format!("{}{uri}", &path_part[..=last_slash]);
            }
        }
        return format!("{scheme}://{authority}/{uri}");
    }
    uri.to_string()
}

pub(crate) fn parse_hls_master_playlist(
    m3u8: &str,
    base_url: &str,
    quality: YoutubeQuality,
    is_bnep: bool,
    is_live: bool,
    user_agent: &str,
) -> Result<SelectedStream> {
    #[derive(Clone)]
    struct HlsVariant {
        url: String,
        bandwidth: u64,
        width: u32,
        height: u32,
        codecs: String,
    }

    let mut variants = Vec::new();
    let mut pending_inf: Option<(u64, u32, u32, String)> = None;

    for raw_line in m3u8.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attr_str) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let mut bw = 0u64;
            let mut w = 0u32;
            let mut h = 0u32;
            let mut codecs = String::new();
            for (k, v) in parse_hls_attrs(attr_str) {
                match k.as_str() {
                    "BANDWIDTH" => {
                        bw = v.parse::<u64>().unwrap_or(0);
                    }
                    "RESOLUTION" => {
                        if let Some((ws, hs)) = v.split_once(['x', 'X']) {
                            w = ws.parse::<u32>().unwrap_or(0);
                            h = hs.parse::<u32>().unwrap_or(0);
                        }
                    }
                    "CODECS" => codecs = v,
                    _ => {}
                }
            }
            pending_inf = Some((bw, w, h, codecs));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some((bandwidth, width, height, codecs)) = pending_inf.take() {
            let resolved = resolve_hls_url(base_url, line);
            if resolved.starts_with("http://") || resolved.starts_with("https://") {
                variants.push(HlsVariant {
                    url: resolved,
                    bandwidth,
                    width,
                    height,
                    codecs,
                });
            }
        }
    }

    if variants.is_empty() {
        bail!("no playable HLS variants found in playlist");
    }

    let max_h = if is_bnep || quality == YoutubeQuality::Smooth360p {
        360
    } else {
        480
    };

    let within_cap = variants
        .iter()
        .filter(|v| v.height > 0 && v.height <= max_h)
        .max_by(|a, b| {
            a.height
                .cmp(&b.height)
                .then_with(|| {
                    a.codecs
                        .contains("avc1.42")
                        .cmp(&b.codecs.contains("avc1.42"))
                })
                .then_with(|| a.bandwidth.cmp(&b.bandwidth))
        });

    let chosen = within_cap
        .or_else(|| {
            variants
                .iter()
                .filter(|v| v.height > 0)
                .min_by_key(|v| (v.height, v.bandwidth))
        })
        .or_else(|| variants.iter().min_by_key(|v| v.bandwidth))
        .expect("variants is non-empty");

    let h = if chosen.height > 0 {
        chosen.height
    } else {
        360
    };
    let w = if chosen.width > 0 { chosen.width } else { 640 };
    // Always normalize via constrained Baseline transcode + AvPacer so Apple CarPlay never
    // receives mislabeled Main/CABAC/B-frame bitstreams.
    let zero_copy = false;
    let codec_label = format!("{h}p Baseline");
    let video_headers = if !user_agent.is_empty() {
        vec![("User-Agent".into(), user_agent.to_string())]
    } else {
        Vec::new()
    };

    Ok(SelectedStream {
        video_url: chosen.url.clone(),
        audio_url: None,
        zero_copy,
        width: w,
        height: h,
        codec_label,
        video_headers,
        audio_headers: Vec::new(),
        is_live,
    })
}

fn extract_via_innertube_client(
    core: &EngineCore,
    my_gen: u64,
    video_id: &str,
    client: InnertubePlayerClient,
    quality: YoutubeQuality,
    is_bnep: bool,
    ipv4_only: bool,
) -> Result<ExtractedMedia> {
    let body = serde_json::to_vec(&client.player_payload(video_id))?;
    let args = build_innertube_player_curl_args(client, ipv4_only);
    let json_bytes = run_command_bounded_io(
        "curl",
        &args,
        Some(&body),
        &[],
        Duration::from_secs(12),
        || !is_gen_current(core, my_gen),
    )?;
    match parse_innertube_player(&json_bytes, client.user_agent(), quality, is_bnep)? {
        PlayerExtractOutcome::Direct(media) => Ok(media),
        PlayerExtractOutcome::Hls {
            manifest_url,
            video_id,
            title,
            channel,
            duration_ms,
            is_live,
            user_agent,
        } => {
            let hls_args = build_hls_curl_args(&manifest_url, &user_agent, ipv4_only);
            let m3u8_bytes =
                run_command_bounded("curl", &hls_args, Duration::from_secs(8), || {
                    !is_gen_current(core, my_gen)
                })?;
            let m3u8_text = String::from_utf8_lossy(&m3u8_bytes);
            let stream = parse_hls_master_playlist(
                &m3u8_text,
                &manifest_url,
                quality,
                is_bnep,
                is_live,
                &user_agent,
            )?;
            Ok(ExtractedMedia {
                video_id,
                title,
                channel,
                duration_ms,
                stream,
            })
        }
    }
}

fn extract_via_yt_dlp(
    core: &EngineCore,
    my_gen: u64,
    url: &str,
    quality: YoutubeQuality,
    is_bnep: bool,
    ipv4_only: bool,
) -> Result<ExtractedMedia> {
    let _ = std::fs::create_dir_all(DENO_CACHE_DIR);
    let _ = std::fs::create_dir_all(YT_DLP_CACHE_DIR);
    let js_runtime = resolve_js_runtime_arg();
    let args = build_yt_dlp_extract_args(&js_runtime, url, ipv4_only);
    let info = run_yt_dlp_json_with_cancel(
        &args,
        &[("HOME", "/tmp"), ("DENO_DIR", DENO_CACHE_DIR)],
        YT_DLP_TIMEOUT,
        || !is_gen_current(core, my_gen),
    )?;
    let mut stream = select_stream_format(&info, quality, is_bnep)?;
    let is_live = info
        .get("is_live")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    stream.is_live = is_live;
    let video_id = info
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let title = info
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let channel = info
        .get("channel")
        .or_else(|| info.get("uploader"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let duration_ms = if is_live {
        0
    } else {
        info.get("duration")
            .and_then(Value::as_f64)
            .filter(|d| *d > 0.0 && d.is_finite())
            .map(|d| (d * 1000.0).round() as u64)
            .unwrap_or(0)
    };
    Ok(ExtractedMedia {
        video_id,
        title,
        channel,
        duration_ms,
        stream,
    })
}

fn extract_stream(
    core: &EngineCore,
    my_gen: u64,
    url: &str,
    quality: YoutubeQuality,
    is_bnep: bool,
    ipv4_only: bool,
) -> Result<ExtractedMedia> {
    if let Some(vid) = extract_video_id_from_url(url) {
        let mut last_err = None;
        for client in [InnertubePlayerClient::Android, InnertubePlayerClient::Ios] {
            if !is_gen_current(core, my_gen) {
                bail!("youtube extract cancelled");
            }
            match extract_via_innertube_client(
                core, my_gen, &vid, client, quality, is_bnep, ipv4_only,
            ) {
                Ok(media) => {
                    tracing::info!(
                        video_id = %vid,
                        client = client.label(),
                        codec = %media.stream.codec_label,
                        live = media.stream.is_live,
                        "youtube: extracted stream via InnerTube player"
                    );
                    return Ok(media);
                }
                Err(e) => {
                    if !is_gen_current(core, my_gen) {
                        return Err(e);
                    }
                    tracing::debug!(
                        video_id = %vid,
                        client = client.label(),
                        "youtube: InnerTube player attempt failed: {e:#}"
                    );
                    last_err = Some(e);
                }
            }
        }
        if let Some(err) = last_err {
            tracing::warn!(
                video_id = %vid,
                "youtube: InnerTube ANDROID/IOS failed ({err:#}), falling back to yt-dlp"
            );
        }
    }
    extract_via_yt_dlp(core, my_gen, url, quality, is_bnep, ipv4_only)
}

pub(crate) fn build_innertube_curl_args(ipv4_only: bool) -> Vec<&'static str> {
    let mut args = Vec::new();
    if ipv4_only {
        args.push("-4");
    }
    args.extend([
        "-fsSL",
        "--compressed",
        "--connect-timeout",
        "8",
        "--max-time",
        "12",
        "-H",
        "Content-Type: application/json",
        "-H",
        "X-YouTube-Client-Name: 1",
        "-H",
        concat!("X-YouTube-Client-Version: ", "2.20250520.01.00"),
        "-A",
        USER_AGENT_WEB,
        "-d",
        "@-",
        INNERTUBE_SEARCH_URL,
    ]);
    args
}

pub(crate) fn build_thumb_curl_args(url: &str, ipv4_only: bool) -> Vec<String> {
    let mut args = Vec::new();
    if ipv4_only {
        args.push("-4".into());
    }
    args.extend(
        [
            "-fsSL",
            "--connect-timeout",
            "3",
            "--max-time",
            "5",
            "-A",
            USER_AGENT_WEB,
            url,
        ]
        .into_iter()
        .map(String::from),
    );
    args
}

fn perform_youtube_search_with_cancel<F>(
    query: &str,
    limit: usize,
    ipv4_only: bool,
    cancelled: F,
) -> Result<Vec<YoutubeItem>>
where
    F: Fn() -> bool,
{
    match innertube_search_curl_with_cancel(query, limit, ipv4_only, &cancelled) {
        Ok(list) if !list.is_empty() => Ok(list),
        Ok(_) => {
            if cancelled() {
                bail!("youtube search cancelled");
            }
            tracing::warn!("youtubei search returned 0 items, trying yt-dlp fallback");
            ytdlp_search_fallback(query, limit, ipv4_only, cancelled)
        }
        Err(e) => {
            if cancelled() {
                return Err(e);
            }
            tracing::warn!("youtubei search failed, trying yt-dlp fallback: {e:#}");
            ytdlp_search_fallback(query, limit, ipv4_only, cancelled)
        }
    }
}

fn innertube_search_curl_with_cancel<F>(
    query: &str,
    limit: usize,
    ipv4_only: bool,
    cancelled: F,
) -> Result<Vec<YoutubeItem>>
where
    F: Fn() -> bool,
{
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": INNERTUBE_CLIENT_VERSION,
                "hl": "th",
                "gl": "TH"
            }
        },
        "query": query
    });
    let body = serde_json::to_vec(&payload)?;
    let args: Vec<String> = build_innertube_curl_args(ipv4_only)
        .into_iter()
        .map(String::from)
        .collect();
    let stdout = run_command_bounded_io(
        "curl",
        &args,
        Some(&body),
        &[],
        Duration::from_secs(12),
        cancelled,
    )?;
    parse_innertube_search(&stdout, limit)
}

fn ytdlp_search_fallback<F>(
    query: &str,
    limit: usize,
    ipv4_only: bool,
    cancelled: F,
) -> Result<Vec<YoutubeItem>>
where
    F: Fn() -> bool,
{
    let _ = std::fs::create_dir_all(DENO_CACHE_DIR);
    let js_runtime = resolve_js_runtime_arg();
    let spec = format!("ytsearch{limit}:{query}");
    let args = build_yt_dlp_search_args(&js_runtime, &spec, ipv4_only);
    let (prog, mut prefix) = resolve_yt_dlp_invocation();
    let mut full_args = Vec::with_capacity(prefix.len() + args.len());
    full_args.append(&mut prefix);
    full_args.extend(args);
    let stdout = run_command_bounded_io(
        &prog,
        &full_args,
        None,
        &[("HOME", "/tmp"), ("DENO_DIR", DENO_CACHE_DIR)],
        YT_DLP_TIMEOUT,
        cancelled,
    )?;
    parse_ytdlp_search(&stdout, limit)
}

fn run_thumbnail_batches<F>(
    core: &EngineCore,
    my_search_gen: u64,
    batch_size: usize,
    targets: &[(usize, String)],
    fetcher: F,
) where
    F: Fn(&str) -> Option<(u32, u32, Vec<u8>)> + Sync,
{
    if targets.is_empty() {
        return;
    }
    let batch = batch_size.max(1);
    let fetcher_ref = &fetcher;
    for chunk in targets.chunks(batch) {
        if core.stop.load(Ordering::Acquire)
            || core.search_gen.load(Ordering::Acquire) != my_search_gen
        {
            break;
        }
        struct DecodedThumb<'a> {
            idx: usize,
            vid: &'a str,
            thumb: Option<(u32, u32, Vec<u8>)>,
        }
        let decoded: Vec<DecodedThumb<'_>> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(idx, vid)| {
                    let idx = *idx;
                    let vid_s = vid.as_str();
                    s.spawn(move || DecodedThumb {
                        idx,
                        vid: vid_s,
                        thumb: fetcher_ref(vid_s),
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        if core.stop.load(Ordering::Acquire)
            || core.search_gen.load(Ordering::Acquire) != my_search_gen
        {
            break;
        }
        let mut st = core.state.lock().unwrap();
        if core.search_gen.load(Ordering::Acquire) != my_search_gen {
            break;
        }
        let mut any_updated = false;
        for entry in decoded {
            if let Some(thumb) = entry.thumb {
                if let Some(item) = st.results.get_mut(entry.idx) {
                    if item.video_id == entry.vid {
                        item.thumb_rgb = Some(Arc::new(thumb));
                        any_updated = true;
                    }
                }
            }
        }
        if any_updated {
            st.thumb_seq = st.thumb_seq.saturating_add(1);
        }
    }
}

fn fetch_and_decode_thumb(video_id: &str, ipv4_only: bool) -> Result<(u32, u32, Vec<u8>)> {
    if !is_valid_video_id(video_id) {
        bail!("invalid video_id for thumbnail");
    }
    let url = format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg");
    let args = build_thumb_curl_args(&url, ipv4_only);
    let out = Command::new("curl")
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .context("curl thumbnail")?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!("thumbnail HTTP fetch failed");
    }
    decode_and_resize_thumb(&out.stdout)
}

pub fn decode_and_resize_thumb(jpeg_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut decoder = JpegDecoder::new(jpeg_bytes);
    decoder
        .decode_headers()
        .map_err(|e| anyhow!("jpeg headers: {e:?}"))?;
    let info = decoder
        .info()
        .ok_or_else(|| anyhow!("jpeg missing header info"))?;
    let src_w = usize::from(info.width);
    let src_h = usize::from(info.height);
    if src_w == 0 || src_h == 0 || src_w > 4096 || src_h > 4096 {
        bail!("invalid thumbnail dimensions {src_w}x{src_h}");
    }
    let pixels = decoder
        .decode()
        .map_err(|e| anyhow!("jpeg decode: {e:?}"))?;
    let expected_px = src_w * src_h;
    let rgb = if pixels.len() == expected_px * 3 {
        pixels
    } else if pixels.len() == expected_px {
        let mut out = Vec::with_capacity(expected_px * 3);
        for &y in &pixels {
            out.extend_from_slice(&[y, y, y]);
        }
        out
    } else if pixels.len() == expected_px * 4 {
        let mut out = Vec::with_capacity(expected_px * 3);
        for px in pixels.chunks_exact(4) {
            out.extend_from_slice(&[px[0], px[1], px[2]]);
        }
        out
    } else {
        bail!(
            "unexpected decoded pixel count {} for {}x{}",
            pixels.len(),
            src_w,
            src_h
        );
    };
    let resized = resize_rgb_box(&rgb, src_w, src_h, YT_THUMB_W, YT_THUMB_H);
    Ok((YT_THUMB_W as u32, YT_THUMB_H as u32, resized))
}

pub fn resize_rgb_box(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || src.len() < src_w * src_h * 3 {
        return vec![0u8; dst_w * dst_h * 3];
    }
    let mut out = Vec::with_capacity(dst_w * dst_h * 3);
    for dy in 0..dst_h {
        let y0 = (dy * src_h) / dst_h;
        let y1 = (((dy + 1) * src_h) / dst_h).max(y0 + 1).min(src_h);
        for dx in 0..dst_w {
            let x0 = (dx * src_w) / dst_w;
            let x1 = (((dx + 1) * src_w) / dst_w).max(x0 + 1).min(src_w);
            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = sy * src_w * 3;
                for sx in x0..x1 {
                    let i = row + sx * 3;
                    sum_r += u64::from(src[i]);
                    sum_g += u64::from(src[i + 1]);
                    sum_b += u64::from(src[i + 2]);
                    count += 1;
                }
            }
            out.push((sum_r / count) as u8);
            out.push((sum_g / count) as u8);
            out.push((sum_b / count) as u8);
        }
    }
    out
}

pub(crate) fn is_pan_iface(iface: &str) -> bool {
    iface.starts_with("bnep") || iface == "br-pan"
}

pub fn classify_net_route(
    proc_net_route: &str,
    wifi_mode_hotspot: bool,
) -> (bool, &'static str, Option<String>) {
    classify_net_route_with_v6(proc_net_route, "", wifi_mode_hotspot)
}

pub fn classify_net_route_with_v6(
    proc_net_route: &str,
    proc_net_ipv6_route: &str,
    wifi_mode_hotspot: bool,
) -> (bool, &'static str, Option<String>) {
    let mut candidates: Vec<(u32, u32, String)> = Vec::new();
    for (idx, line) in proc_net_route.lines().enumerate() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if idx == 0 && cols.first().is_some_and(|c| *c == "Iface") {
            continue;
        }
        if cols.len() < 8 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        let metric = cols[6].parse::<u32>().unwrap_or(0);
        let mask = cols[7];
        if dest == "00000000"
            && mask == "00000000"
            && (flags & 1) != 0
            && !iface.starts_with("enx")
            && iface != "br-dev"
            && iface != "lo"
        {
            candidates.push((metric, flags, iface.to_string()));
        }
    }
    candidates.sort_by_key(|(metric, _, _)| *metric);
    for (_, flags, iface) in candidates {
        if is_pan_iface(&iface) {
            return (true, "BT Tethering", Some(iface));
        }
        if iface == "wlan0" && (wifi_mode_hotspot || (flags & 2) != 0) {
            return (true, "Wi-Fi Hotspot", Some(iface));
        }
        if (iface.starts_with("eth")
            || iface.starts_with("end")
            || iface.starts_with("enp")
            || iface.starts_with("usb"))
            && (flags & 2) != 0
        {
            return (true, "Ethernet", Some(iface));
        }
    }

    for iface in iter_default_v6_ifaces(proc_net_ipv6_route) {
        if is_pan_iface(iface) {
            return (true, "BT Tethering", Some(iface.to_string()));
        }
        if iface == "wlan0" && wifi_mode_hotspot {
            return (true, "Wi-Fi Hotspot", Some(iface.to_string()));
        }
    }

    (false, "Offline", None)
}

fn iter_default_v6_ifaces(proc_net_ipv6_route: &str) -> impl Iterator<Item = &str> {
    proc_net_ipv6_route.lines().filter_map(|line| {
        let mut cols = line.split_whitespace();
        let dest = cols.next()?;
        let plen = cols.next()?;
        let flags_col = cols.nth(6)?;
        let iface = cols.next()?;
        let flags = u32::from_str_radix(flags_col, 16).unwrap_or(0);
        (dest == "00000000000000000000000000000000"
            && plen == "00"
            && (flags & 1) != 0
            && (flags & 0x200) == 0)
            .then_some(iface)
    })
}

pub fn has_bnep_v6_default_route(proc_net_ipv6_route: &str) -> bool {
    iter_default_v6_ifaces(proc_net_ipv6_route).any(is_pan_iface)
}

pub(crate) fn compute_ipv4_only_bnep(
    online: bool,
    route_dev: Option<&str>,
    proc_net_ipv6_route: &str,
) -> bool {
    online && route_dev.is_some_and(is_pan_iface) && !has_bnep_v6_default_route(proc_net_ipv6_route)
}

pub fn is_valid_video_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn normalize_youtube_target(raw: &str) -> Result<(Option<String>, String)> {
    let s = raw.trim();
    if s.is_empty()
        || s.starts_with('-')
        || s.bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        bail!("invalid YouTube URL or video ID");
    }
    if is_valid_video_id(s) {
        return Ok((
            Some(s.to_string()),
            format!("https://www.youtube.com/watch?v={s}"),
        ));
    }
    if !s.starts_with("http://") && !s.starts_with("https://") {
        bail!("URL must start with http:// or https://");
    }
    Ok((extract_video_id_from_url(s), s.to_string()))
}

fn extract_video_id_from_url(url: &str) -> Option<String> {
    if let Some(idx) = url.find("v=") {
        let rest = &url[idx + 2..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if is_valid_video_id(&id) {
            return Some(id);
        }
    }
    for prefix in ["youtu.be/", "/shorts/", "/live/"] {
        if let Some(idx) = url.find(prefix) {
            let rest = &url[idx + prefix.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if is_valid_video_id(&id) {
                return Some(id);
            }
        }
    }
    None
}

fn extract_yt_text(v: &Value) -> String {
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return s.trim().to_string();
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for r in runs {
            if let Some(t) = r.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
        return out.trim().to_string();
    }
    String::new()
}

fn walk_innertube_renderers<'a>(val: &'a Value, out: &mut Vec<&'a Value>) {
    match val {
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer") {
                out.push(vr);
            }
            for (k, v) in map {
                if k != "videoRenderer" {
                    walk_innertube_renderers(v, out);
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                walk_innertube_renderers(v, out);
            }
        }
        _ => {}
    }
}

pub fn parse_innertube_search(json_bytes: &[u8], limit: usize) -> Result<Vec<YoutubeItem>> {
    let root: Value = serde_json::from_slice(json_bytes).context("parse youtubei search JSON")?;
    let mut renderers = Vec::new();
    walk_innertube_renderers(&root, &mut renderers);
    let mut seen = HashSet::new();
    let mut items = Vec::with_capacity(limit.min(renderers.len()));
    for vr in renderers {
        let Some(video_id) = vr.get("videoId").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_video_id(video_id) || !seen.insert(video_id.to_string()) {
            continue;
        }
        let title = vr.get("title").map(extract_yt_text).unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let channel = vr
            .get("ownerText")
            .or_else(|| vr.get("longBylineText"))
            .or_else(|| vr.get("shortBylineText"))
            .map(extract_yt_text)
            .unwrap_or_default();
        let mut duration_text = vr
            .get("lengthText")
            .map(extract_yt_text)
            .unwrap_or_default();
        if duration_text.is_empty() {
            duration_text = "LIVE".to_string();
        }
        items.push(YoutubeItem {
            video_id: video_id.to_string(),
            title,
            channel,
            duration_text,
            thumb_rgb: None,
        });
        if items.len() >= limit {
            break;
        }
    }
    Ok(items)
}

pub fn parse_ytdlp_search(json_bytes: &[u8], limit: usize) -> Result<Vec<YoutubeItem>> {
    let root: Value = serde_json::from_slice(json_bytes).context("parse yt-dlp search JSON")?;
    let entries = root
        .get("entries")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect::<Vec<_>>())
        .unwrap_or_else(|| vec![&root]);
    let mut seen = HashSet::new();
    let mut items = Vec::with_capacity(limit.min(entries.len()));
    for e in entries {
        let Some(video_id) = e.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_video_id(video_id) || !seen.insert(video_id.to_string()) {
            continue;
        }
        let title = e
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let channel = e
            .get("channel")
            .or_else(|| e.get("uploader"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let duration_text = e
            .get("duration_string")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .or_else(|| {
                e.get("duration")
                    .and_then(Value::as_f64)
                    .map(|secs| format_duration_secs(secs.max(0.0) as u64))
            })
            .unwrap_or_else(|| "LIVE".to_string());
        items.push(YoutubeItem {
            video_id: video_id.to_string(),
            title,
            channel,
            duration_text,
            thumb_rgb: None,
        });
        if items.len() >= limit {
            break;
        }
    }
    Ok(items)
}

fn format_duration_secs(total: u64) -> String {
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[derive(Clone)]
struct FormatCandidate<'a> {
    format_id: &'a str,
    url: &'a str,
    ext: &'a str,
    vcodec: &'a str,
    acodec: &'a str,
    width: u32,
    height: u32,
    tbr: f64,
    headers: Vec<(String, String)>,
}

impl FormatCandidate<'_> {
    fn has_video(&self) -> bool {
        !self.vcodec.is_empty() && !self.vcodec.eq_ignore_ascii_case("none")
    }
    fn has_audio(&self) -> bool {
        !self.acodec.is_empty() && !self.acodec.eq_ignore_ascii_case("none")
    }
    fn is_h264_baseline(&self) -> bool {
        self.vcodec.starts_with("avc1.42")
    }
    fn is_h264(&self) -> bool {
        self.vcodec.starts_with("avc1") || self.vcodec.eq_ignore_ascii_case("h264")
    }
}

fn extract_headers_from_val(v: Option<&Value>) -> Vec<(String, String)> {
    let Some(map) = v.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut pairs: Vec<(String, String)> = map
        .iter()
        .filter_map(|(k, val)| {
            let s = val.as_str()?;
            let clean_k: String = k
                .chars()
                .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
                .collect();
            let clean_v: String = s
                .chars()
                .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
                .collect();
            if clean_k.is_empty() || clean_v.is_empty() {
                None
            } else {
                Some((clean_k, clean_v))
            }
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs
}

pub fn select_stream_format(
    info: &Value,
    quality: YoutubeQuality,
    is_bnep: bool,
) -> Result<SelectedStream> {
    let top_headers = extract_headers_from_val(info.get("http_headers"));
    let mut candidates = Vec::new();
    if let Some(arr) = info.get("formats").and_then(Value::as_array) {
        for f in arr {
            let Some(url) = f
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            else {
                continue;
            };
            let proto = f.get("protocol").and_then(Value::as_str).unwrap_or("");
            if proto == "mhtml" || f.get("ext").and_then(Value::as_str) == Some("mhtml") {
                continue;
            }
            let headers = {
                let h = extract_headers_from_val(f.get("http_headers"));
                if h.is_empty() {
                    top_headers.clone()
                } else {
                    h
                }
            };
            candidates.push(FormatCandidate {
                format_id: f.get("format_id").and_then(Value::as_str).unwrap_or(""),
                url,
                ext: f.get("ext").and_then(Value::as_str).unwrap_or(""),
                vcodec: f.get("vcodec").and_then(Value::as_str).unwrap_or(""),
                acodec: f.get("acodec").and_then(Value::as_str).unwrap_or(""),
                width: f.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
                height: f.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
                tbr: f.get("tbr").and_then(Value::as_f64).unwrap_or(0.0),
                headers,
            });
        }
    }

    let prefer_baseline_360 = is_bnep && quality == YoutubeQuality::Auto
        || matches!(quality, YoutubeQuality::Auto | YoutubeQuality::Smooth360p);

    if prefer_baseline_360 {
        if let Some(f18) = candidates
            .iter()
            .find(|c| c.format_id == "18" && c.has_video() && c.has_audio())
        {
            return Ok(SelectedStream {
                video_url: f18.url.to_string(),
                audio_url: None,
                zero_copy: false,
                width: if f18.width > 0 { f18.width } else { 640 },
                height: if f18.height > 0 { f18.height } else { 360 },
                codec_label: "360p Baseline".into(),
                video_headers: f18.headers.clone(),
                audio_headers: Vec::new(),
                is_live: false,
            });
        }
        if let Some(bp) = candidates.iter().find(|c| {
            c.has_video()
                && c.has_audio()
                && c.ext.eq_ignore_ascii_case("mp4")
                && c.is_h264_baseline()
                && c.height > 0
                && c.height <= 360
        }) {
            return Ok(SelectedStream {
                video_url: bp.url.to_string(),
                audio_url: None,
                zero_copy: false,
                width: bp.width,
                height: bp.height,
                codec_label: "360p Baseline".into(),
                video_headers: bp.headers.clone(),
                audio_headers: Vec::new(),
                is_live: false,
            });
        }
    }

    let max_h = match quality {
        YoutubeQuality::Smooth360p => 360,
        YoutubeQuality::Auto | YoutubeQuality::Sharp480p => 480,
    };

    if quality == YoutubeQuality::Sharp480p {
        let muxed_480 = candidates
            .iter()
            .filter(|c| c.has_video() && c.has_audio() && c.height > 360 && c.height <= 480)
            .max_by(|a, b| {
                a.height
                    .cmp(&b.height)
                    .then_with(|| a.tbr.total_cmp(&b.tbr))
            });
        if let Some(m) = muxed_480 {
            return Ok(SelectedStream {
                video_url: m.url.to_string(),
                audio_url: None,
                zero_copy: false,
                width: m.width,
                height: m.height,
                codec_label: "480p Baseline".into(),
                video_headers: m.headers.clone(),
                audio_headers: Vec::new(),
                is_live: false,
            });
        }
    }

    let best_audio = candidates
        .iter()
        .filter(|c| !c.has_video() && c.has_audio())
        .max_by(|a, b| {
            let score = |c: &FormatCandidate| {
                let codec_rank = if c.acodec.starts_with("mp4a") {
                    2u8
                } else {
                    1u8
                };
                (codec_rank, (c.tbr * 10.0) as u64)
            };
            score(a).cmp(&score(b))
        });

    if let Some(aud) = best_audio {
        let best_vid = candidates
            .iter()
            .filter(|c| c.has_video() && !c.has_audio() && c.height > 0 && c.height <= max_h)
            .max_by(|a, b| {
                let h_rank = a.height.cmp(&b.height);
                let codec_rank = (a.is_h264_baseline() as u8)
                    .cmp(&(b.is_h264_baseline() as u8))
                    .then_with(|| (a.is_h264() as u8).cmp(&(b.is_h264() as u8)));
                h_rank
                    .then(codec_rank)
                    .then_with(|| a.tbr.total_cmp(&b.tbr))
            });
        if let Some(vid) = best_vid {
            return Ok(SelectedStream {
                video_url: vid.url.to_string(),
                audio_url: Some(aud.url.to_string()),
                zero_copy: false,
                width: vid.width,
                height: vid.height,
                codec_label: format!("{}p Baseline", vid.height),
                video_headers: vid.headers.clone(),
                audio_headers: aud.headers.clone(),
                is_live: false,
            });
        }
    }

    if let Some(muxed) = candidates
        .iter()
        .filter(|c| c.has_video() && c.has_audio())
        .min_by_key(|c| {
            let penalty = if c.height > max_h {
                c.height - max_h + 1000
            } else {
                max_h - c.height
            };
            (penalty, (!c.is_h264_baseline()) as u8)
        })
    {
        let h = if muxed.height > 0 { muxed.height } else { 360 };
        let w = if muxed.width > 0 { muxed.width } else { 640 };
        return Ok(SelectedStream {
            video_url: muxed.url.to_string(),
            audio_url: None,
            zero_copy: false,
            width: w,
            height: h,
            codec_label: format!("{h}p Baseline"),
            video_headers: muxed.headers.clone(),
            audio_headers: Vec::new(),
            is_live: false,
        });
    }

    if let Some(top_url) = info
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    {
        let h = info.get("height").and_then(Value::as_u64).unwrap_or(360) as u32;
        let w = info.get("width").and_then(Value::as_u64).unwrap_or(640) as u32;
        return Ok(SelectedStream {
            video_url: top_url.to_string(),
            audio_url: None,
            zero_copy: false,
            width: w,
            height: h,
            codec_label: format!("{h}p Baseline"),
            video_headers: top_headers,
            audio_headers: Vec::new(),
            is_live: false,
        });
    }

    bail!("no playable YouTube stream URL found")
}

pub fn format_ffmpeg_headers(headers: &[(String, String)]) -> (Option<String>, Option<String>) {
    let mut user_agent: Option<String> = None;
    let mut header_blob = String::new();
    for (k, v) in headers {
        let clean_k: String = k
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
            .collect();
        let clean_v: String = v
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
            .collect();
        if clean_k.is_empty() || clean_v.is_empty() {
            continue;
        }
        if clean_k.eq_ignore_ascii_case("user-agent") {
            user_agent = Some(clean_v);
        } else {
            header_blob.push_str(&clean_k);
            header_blob.push_str(": ");
            header_blob.push_str(&clean_v);
            header_blob.push_str("\r\n");
        }
    }
    (user_agent, (!header_blob.is_empty()).then_some(header_blob))
}

pub fn uses_copyts_dual_seek(stream: &SelectedStream, seek_ms: u64) -> bool {
    seek_ms > 0 && !stream.is_live && stream.audio_url.is_some() && stream.zero_copy
}

fn push_input_args(
    args: &mut Vec<String>,
    url: &str,
    headers: &[(String, String)],
    seek_ms: u64,
    is_live: bool,
    no_accurate_seek: bool,
) {
    let (ua, hdrs) = format_ffmpeg_headers(headers);
    if let Some(ua) = ua {
        args.push("-user_agent".into());
        args.push(ua);
    }
    if let Some(hdrs) = hdrs {
        args.push("-headers".into());
        args.push(hdrs);
    }
    if seek_ms > 0 && !is_live {
        if no_accurate_seek {
            args.push("-noaccurate_seek".into());
        }
        args.push("-ss".into());
        args.push(format!("{:.3}", (seek_ms as f64) / 1000.0));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        args.push("-rw_timeout".into());
        args.push(FFMPEG_RW_TIMEOUT_US.into());
    }
    args.extend(
        [
            "-fflags",
            "+genpts",
            "-analyzeduration",
            "1000000",
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "2",
            "-i",
        ]
        .into_iter()
        .map(String::from),
    );
    args.push(url.to_string());
}

pub fn build_ffmpeg_args(stream: &SelectedStream, sock_path: &Path, seek_ms: u64) -> Vec<String> {
    build_ffmpeg_args_with_net(stream, sock_path, seek_ms, false)
}

pub fn build_ffmpeg_args_with_net(
    stream: &SelectedStream,
    sock_path: &Path,
    seek_ms: u64,
    is_bnep: bool,
) -> Vec<String> {
    let dual_copyts = uses_copyts_dual_seek(stream, seek_ms);
    let single_zero_copy_seek =
        seek_ms > 0 && !stream.is_live && stream.audio_url.is_none() && stream.zero_copy;
    let mut args = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
    ];
    if dual_copyts {
        args.push("-copyts".into());
    }
    push_input_args(
        &mut args,
        &stream.video_url,
        &stream.video_headers,
        seek_ms,
        stream.is_live,
        single_zero_copy_seek || dual_copyts,
    );
    if let Some(ref audio_url) = stream.audio_url {
        push_input_args(
            &mut args,
            audio_url,
            &stream.audio_headers,
            seek_ms,
            stream.is_live,
            false,
        );
    }

    // Output 1: Video FLV stream -> stdout pipe (explicit -map 0:v:0).
    args.extend(["-map".into(), "0:v:0".into()]);
    if stream.zero_copy {
        args.extend(["-c:v".into(), "copy".into(), "-an".into()]);
        if !stream.is_live && !dual_copyts {
            args.extend(["-avoid_negative_ts".into(), "make_zero".into()]);
        }
        args.extend(["-f".into(), "flv".into(), "pipe:1".into()]);
    } else {
        let vf_scale = if is_bnep || stream.height <= 360 {
            "scale='min(640,iw)':-2"
        } else {
            "scale='min(854,iw)':-2"
        };
        let (bv, maxrate, bufsize) = if is_bnep {
            ("420k", "550k", "1100k")
        } else {
            ("1200k", "1500k", "3000k")
        };
        args.extend(
            [
                "-vf",
                vf_scale,
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "baseline",
                "-level",
                "3.0",
                "-bf",
                "0",
                "-g",
                "30",
                "-x264-params",
                "ref=1:cabac=0:bframes=0:scenecut=0",
                "-pix_fmt",
                "yuv420p",
                "-b:v",
                bv,
                "-maxrate",
                maxrate,
                "-bufsize",
                bufsize,
            ]
            .into_iter()
            .map(String::from),
        );
        if is_bnep {
            args.push("-threads".into());
            args.push("2".into());
        }
        args.push("-an".into());
        if !stream.is_live && !dual_copyts {
            args.extend(["-avoid_negative_ts".into(), "make_zero".into()]);
        }
        args.extend(["-f".into(), "flv".into(), "pipe:1".into()]);
    }

    // Output 2: Audio 48 kHz stereo PCM -> Unix domain socket (explicit -map per input).
    if stream.audio_url.is_some() {
        args.extend(["-map".into(), "1:a:0".into()]);
    } else {
        args.extend(["-map".into(), "0:a:0?".into()]);
    }
    args.push("-vn".into());
    if !stream.is_live {
        args.push("-af".into());
        args.push(if dual_copyts {
            "aresample=async=1".into()
        } else {
            "aresample=async=1:first_pts=0".into()
        });
    }
    args.extend(
        [
            "-acodec",
            "pcm_s16le",
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-y",
        ]
        .into_iter()
        .map(String::from),
    );
    args.push(format!("unix:{}", sock_path.display()));
    args
}

pub fn read_flv_header<R: Read>(r: &mut R) -> Result<()> {
    let mut hdr = [0u8; 9];
    r.read_exact(&mut hdr).context("read FLV header")?;
    if &hdr[..3] != b"FLV" {
        bail!("invalid FLV magic {:?}", &hdr[..3]);
    }
    let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if !(9..=4096).contains(&data_offset) {
        bail!("invalid FLV DataOffset {data_offset}");
    }
    if data_offset > 9 {
        let mut extra = vec![0u8; data_offset - 9];
        r.read_exact(&mut extra).context("skip extra FLV header")?;
    }
    let mut prev_sz = [0u8; 4];
    r.read_exact(&mut prev_sz)
        .context("read FLV PreviousTagSize0")?;
    Ok(())
}

pub fn read_next_flv_tag<R: Read>(r: &mut R) -> Result<Option<(u8, u32, Vec<u8>)>> {
    let mut hdr = [0u8; 11];
    match r.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("read FLV tag header"),
    }
    let tag_type = hdr[0] & 0x1F;
    let data_size = ((hdr[1] as usize) << 16) | ((hdr[2] as usize) << 8) | (hdr[3] as usize);
    if data_size > MAX_FLV_TAG_BYTES {
        bail!("FLV tag payload {data_size} exceeds limit {MAX_FLV_TAG_BYTES}");
    }
    let ts_ms = ((hdr[7] as u32) << 24)
        | ((hdr[4] as u32) << 16)
        | ((hdr[5] as u32) << 8)
        | (hdr[6] as u32);
    let mut payload = vec![0u8; data_size];
    r.read_exact(&mut payload).context("read FLV tag payload")?;
    let mut prev_sz = [0u8; 4];
    match r.read_exact(&mut prev_sz) {
        Ok(()) => {}
        Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(e) => return Err(e).context("read FLV PreviousTagSize"),
    }
    Ok(Some((tag_type, ts_ms, payload)))
}

pub fn parse_avcc_decoder_config(avcc: &[u8]) -> Result<(usize, Option<Bytes>, Option<Bytes>)> {
    if avcc.len() < 7 {
        bail!("avcC record too short ({} bytes)", avcc.len());
    }
    let nal_len_size = ((avcc[4] & 0x03) + 1) as usize;
    let num_sps = (avcc[5] & 0x1F) as usize;
    let mut off = 6usize;
    let mut first_sps: Option<Bytes> = None;
    for _ in 0..num_sps {
        if off + 2 > avcc.len() {
            bail!("truncated SPS length in avcC");
        }
        let len = u16::from_be_bytes([avcc[off], avcc[off + 1]]) as usize;
        off += 2;
        if off + len > avcc.len() {
            bail!("truncated SPS body in avcC");
        }
        if first_sps.is_none() && len > 0 {
            first_sps = Some(Bytes::copy_from_slice(&avcc[off..off + len]));
        }
        off += len;
    }
    if off >= avcc.len() {
        return Ok((nal_len_size, first_sps, None));
    }
    let num_pps = avcc[off] as usize;
    off += 1;
    let mut first_pps: Option<Bytes> = None;
    for _ in 0..num_pps {
        if off + 2 > avcc.len() {
            bail!("truncated PPS length in avcC");
        }
        let len = u16::from_be_bytes([avcc[off], avcc[off + 1]]) as usize;
        off += 2;
        if off + len > avcc.len() {
            bail!("truncated PPS body in avcC");
        }
        if first_pps.is_none() && len > 0 {
            first_pps = Some(Bytes::copy_from_slice(&avcc[off..off + len]));
        }
        off += len;
    }
    Ok((nal_len_size, first_sps, first_pps))
}

pub fn split_avcc_nals(payload: &[u8], nal_len_size: usize) -> Result<Vec<Bytes>> {
    if !(1..=4).contains(&nal_len_size) {
        bail!("unsupported AVCC NAL length size {nal_len_size}");
    }
    let mut nals = Vec::new();
    let mut off = 0usize;
    while off < payload.len() {
        if off + nal_len_size > payload.len() {
            bail!("truncated AVCC NAL length prefix");
        }
        let mut nal_len = 0usize;
        for &b in &payload[off..off + nal_len_size] {
            nal_len = (nal_len << 8) | (b as usize);
        }
        off += nal_len_size;
        if off + nal_len > payload.len() {
            bail!(
                "truncated AVCC NAL unit (need {nal_len}, have {})",
                payload.len() - off
            );
        }
        if nal_len > 0 {
            nals.push(Bytes::copy_from_slice(&payload[off..off + nal_len]));
        }
        off += nal_len;
    }
    Ok(nals)
}

#[derive(Debug, Clone)]
pub struct AvcAuNormalizer {
    pub sps: Option<Bytes>,
    pub pps: Option<Bytes>,
    pub nal_len_size: usize,
    pub width: u32,
    pub height: u32,
}

impl Default for AvcAuNormalizer {
    fn default() -> Self {
        Self {
            sps: None,
            pps: None,
            nal_len_size: 4,
            width: 0,
            height: 0,
        }
    }
}

impl AvcAuNormalizer {
    pub fn on_avcc_config(&mut self, avcc: &[u8]) -> Result<()> {
        let (nal_len_size, sps, pps) = parse_avcc_decoder_config(avcc)?;
        self.nal_len_size = nal_len_size;
        if let Some(s) = sps {
            if let Some(info) = parse_sps(&s) {
                self.width = info.width;
                self.height = info.height;
            }
            self.sps = Some(s);
        }
        if let Some(p) = pps {
            self.pps = Some(p);
        }
        Ok(())
    }

    pub fn on_video_tag(&mut self, tag: &[u8], pts_90khz: u64) -> Result<Option<Frame>> {
        if tag.len() < 5 {
            return Ok(None);
        }
        let codec_id = tag[0] & 0x0F;
        if codec_id != 7 {
            return Ok(None);
        }
        let avc_packet_type = tag[1];
        match avc_packet_type {
            0 => {
                self.on_avcc_config(&tag[5..])?;
                Ok(None)
            }
            1 => {
                let nals = split_avcc_nals(&tag[5..], self.nal_len_size)?;
                if nals.is_empty() {
                    return Ok(None);
                }
                let mut has_sps = false;
                let mut has_pps = false;
                let mut is_idr = false;
                for nal in &nals {
                    match NalType::of(nal) {
                        NalType::Sps => {
                            if let Some(info) = parse_sps(nal) {
                                self.width = info.width;
                                self.height = info.height;
                            }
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
                    return Ok(None);
                };
                let mut total_bytes = 0usize;
                let prepend_sps = is_idr && !has_sps;
                let prepend_pps = is_idr && !has_pps;
                if prepend_sps {
                    total_bytes += 4 + sps.len();
                }
                if prepend_pps {
                    total_bytes += 4 + pps.len();
                }
                for nal in &nals {
                    if NalType::of(nal) != NalType::Aud {
                        total_bytes += 4 + nal.len();
                    }
                }
                if total_bytes == 0 {
                    return Ok(None);
                }
                let mut out = BytesMut::with_capacity(total_bytes);
                if prepend_sps {
                    out.put_u32(sps.len() as u32);
                    out.extend_from_slice(sps);
                }
                if prepend_pps {
                    out.put_u32(pps.len() as u32);
                    out.extend_from_slice(pps);
                }
                for nal in nals {
                    if NalType::of(&nal) != NalType::Aud {
                        out.put_u32(nal.len() as u32);
                        out.extend_from_slice(&nal);
                    }
                }
                Ok(Some(Frame {
                    data: out.freeze(),
                    is_idr,
                    pts_90khz,
                }))
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recorded_cdn_rejection_retries_once_without_retrying_other_failures() {
        let recorded = "read FLV header: failed to fill whole buffer ([https] HTTP error 403 Forbidden: Server returned 403 Forbidden (access denied))";
        assert!(super::should_retry_rejected_stream(recorded, false));
        assert!(!super::should_retry_rejected_stream(recorded, true));
        assert!(!super::should_retry_rejected_stream(
            "read FLV header: connection timed out",
            false
        ));
        assert!(!super::should_retry_rejected_stream(
            "read FLV tag: HTTP error 403",
            false
        ));
    }

    use super::*;
    use std::io::Cursor;

    fn make_flv_tag(tag_type: u8, ts_ms: u32, payload: &[u8]) -> Vec<u8> {
        let size = payload.len() as u32;
        let mut out = Vec::with_capacity(11 + payload.len() + 4);
        out.push(tag_type);
        out.push(((size >> 16) & 0xFF) as u8);
        out.push(((size >> 8) & 0xFF) as u8);
        out.push((size & 0xFF) as u8);
        out.push(((ts_ms >> 16) & 0xFF) as u8);
        out.push(((ts_ms >> 8) & 0xFF) as u8);
        out.push((ts_ms & 0xFF) as u8);
        out.push(((ts_ms >> 24) & 0xFF) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(payload);
        out.extend_from_slice(&(11 + size).to_be_bytes());
        out
    }

    fn make_avcc_record(nal_len_size: u8, sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let mut b = vec![
            1,
            *sps.get(1).unwrap_or(&0x42),
            *sps.get(2).unwrap_or(&0xC0),
            *sps.get(3).unwrap_or(&0x1E),
            0xFC | ((nal_len_size - 1) & 0x03),
            0xE1,
        ];
        b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        b.extend_from_slice(sps);
        b.push(1);
        b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        b.extend_from_slice(pps);
        b
    }

    #[test]
    fn route_classifier_distinguishes_bnep_hotspot_and_offline() {
        let ap_only = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wlan0\t0032A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
enx0200\t00000000\t010AA8C0\t0003\t0\t0\t10\t00000000\t0\t0\t0
";
        assert_eq!(classify_net_route(ap_only, false), (false, "Offline", None));

        let bnep_up = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
bnep0\t00000000\t012BA8C0\t0003\t0\t0\t200\t00000000\t0\t0\t0
wlan0\t0032A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";
        assert_eq!(
            classify_net_route(bnep_up, false),
            (true, "BT Tethering", Some("bnep0".into()))
        );

        let wlan_sta = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
bnep0\t00000000\t012BA8C0\t0003\t0\t0\t200\t00000000\t0\t0\t0
";
        assert_eq!(
            classify_net_route(wlan_sta, true),
            (true, "Wi-Fi Hotspot", Some("wlan0".into()))
        );

        let v6_bnep = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 000000c8 00000001 00000000 00030003 bnep0\n";
        assert_eq!(
            classify_net_route_with_v6(ap_only, v6_bnep, false),
            (true, "BT Tethering", Some("bnep0".into()))
        );
    }

    #[test]
    fn innertube_and_ytdlp_search_parsers_extract_thai_and_english_items() {
        let innertube_json = serde_json::json!({
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "itemSectionRenderer": {
                                    "contents": [
                                        {
                                            "videoRenderer": {
                                                "videoId": "dQw4w9WgXcQ",
                                                "title": { "runs": [{ "text": "เพลงไทย Lo-fi ขับรถกลางคืน" }] },
                                                "ownerText": { "runs": [{ "text": "OPi Music TH" }] },
                                                "lengthText": { "simpleText": "12:34" }
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "dQw4w9WgXcQ",
                                                "title": { "runs": [{ "text": "Duplicate should be skipped" }] }
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "liveNews999",
                                                "title": { "simpleText": "Bangkok Traffic Live" },
                                                "shortBylineText": { "simpleText": "BKK Cam" }
                                            }
                                        }
                                    ]
                                }
                            }]
                        }
                    }
                }
            }
        });
        let items =
            parse_innertube_search(&serde_json::to_vec(&innertube_json).unwrap(), 8).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(items[0].title, "เพลงไทย Lo-fi ขับรถกลางคืน");
        assert_eq!(items[0].channel, "OPi Music TH");
        assert_eq!(items[0].duration_text, "12:34");
        assert_eq!(items[1].video_id, "liveNews999");
        assert_eq!(items[1].duration_text, "LIVE");

        let ytdlp_json = serde_json::json!({
            "entries": [{
                "id": "abc123XYZ_0",
                "title": "Car Review 2026",
                "uploader": "AutoTH",
                "duration": 3665.0
            }]
        });
        let ytdlp_items = parse_ytdlp_search(&serde_json::to_vec(&ytdlp_json).unwrap(), 8).unwrap();
        assert_eq!(ytdlp_items.len(), 1);
        assert_eq!(ytdlp_items[0].channel, "AutoTH");
        assert_eq!(ytdlp_items[0].duration_text, "1:01:05");
    }

    #[test]
    fn format_selector_prefers_format_18_baseline_on_auto_360p_and_480p_transcode() {
        let info = serde_json::json!({
            "http_headers": { "Accept-Language": "en-US", "User-Agent": "yt-ua" },
            "formats": [
                {
                    "format_id": "18",
                    "url": "https://cdn.example/18.mp4",
                    "ext": "mp4",
                    "vcodec": "avc1.42001E",
                    "acodec": "mp4a.40.2",
                    "width": 640,
                    "height": 360,
                    "tbr": 420.0
                },
                {
                    "format_id": "135",
                    "url": "https://cdn.example/135.mp4",
                    "ext": "mp4",
                    "vcodec": "avc1.4d401e",
                    "acodec": "none",
                    "width": 854,
                    "height": 480,
                    "tbr": 780.0
                },
                {
                    "format_id": "140",
                    "url": "https://cdn.example/140.m4a",
                    "ext": "m4a",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "tbr": 129.0
                }
            ]
        });

        let auto_bnep = select_stream_format(&info, YoutubeQuality::Auto, true).unwrap();
        assert!(!auto_bnep.zero_copy);
        assert!(auto_bnep.audio_url.is_none());
        assert_eq!(auto_bnep.codec_label, "360p Baseline");
        assert_eq!(auto_bnep.video_url, "https://cdn.example/18.mp4");

        let smooth_360 = select_stream_format(&info, YoutubeQuality::Smooth360p, false).unwrap();
        assert!(!smooth_360.zero_copy);
        assert_eq!(smooth_360.codec_label, "360p Baseline");
        assert_eq!(smooth_360.height, 360);

        let sharp_480 = select_stream_format(&info, YoutubeQuality::Sharp480p, false).unwrap();
        assert!(!sharp_480.zero_copy);
        assert_eq!(sharp_480.video_url, "https://cdn.example/135.mp4");
        assert_eq!(
            sharp_480.audio_url.as_deref(),
            Some("https://cdn.example/140.m4a")
        );
        assert_eq!(sharp_480.codec_label, "480p Baseline");
    }

    #[test]
    fn ffmpeg_args_and_header_forwarding_sanitize_crlf_and_include_unix_audio() {
        let stream = SelectedStream {
            video_url: "https://cdn.example/v.mp4".into(),
            audio_url: None,
            zero_copy: true,
            width: 640,
            height: 360,
            codec_label: "360p Baseline".into(),
            is_live: false,
            video_headers: vec![
                ("User-Agent".into(), "Mozilla/5.0\r\nInjected: bad".into()),
                ("Referer".into(), "https://www.youtube.com/".into()),
            ],
            audio_headers: Vec::new(),
        };
        let (ua, hdrs) = format_ffmpeg_headers(&stream.video_headers);
        assert_eq!(ua.as_deref(), Some("Mozilla/5.0Injected: bad"));
        assert_eq!(
            hdrs.as_deref(),
            Some("Referer: https://www.youtube.com/\r\n")
        );

        let args = build_ffmpeg_args(&stream, Path::new("/run/cp2aa/yt_audio_42.sock"), 15_000);
        assert!(args.windows(2).any(|w| w == ["-ss", "15.000"]));
        assert!(!args.contains(&"-re".to_string()));
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-f", "flv"]));
        assert!(args.contains(&"pipe:1".to_string()));
        assert!(args.contains(&"unix:/run/cp2aa/yt_audio_42.sock".to_string()));

        let transcode_stream = SelectedStream {
            zero_copy: false,
            audio_url: Some("https://cdn.example/a.m4a".into()),
            ..stream
        };
        let t_args = build_ffmpeg_args(&transcode_stream, Path::new("/tmp/a.sock"), 0);
        assert!(!t_args.contains(&"-re".to_string()));
        assert!(t_args.windows(2).any(|w| w == ["-profile:v", "baseline"]));
        assert!(t_args.windows(2).any(|w| w == ["-level", "3.0"]));
        assert!(t_args.windows(2).any(|w| w == ["-bf", "0"]));
        assert!(t_args.windows(2).any(|w| w == ["-g", "30"]));
        assert!(t_args
            .windows(2)
            .any(|w| w == ["-x264-params", "ref=1:cabac=0:bframes=0:scenecut=0"]));
        assert!(t_args.windows(2).any(|w| w == ["-map", "1:a:0"]));
    }

    #[test]
    fn flv_demuxer_normalizes_2_and_4_byte_avcc_and_prepends_sps_pps_on_idr() {
        let sps = [0x67, 0x42, 0xC0, 0x1E];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let idr = [0x65, 0x88, 0x84, 0x21];
        let aud = [0x09, 0xF0];
        let pframe = [0x41, 0x9A, 0x22];

        // Tag 1: FLV AVC Sequence Header specifying 2-byte NAL length size
        let mut seq_tag = vec![0x17, 0x00, 0x00, 0x00, 0x00];
        seq_tag.extend_from_slice(&make_avcc_record(2, &sps, &pps));

        // Tag 2: Keyframe tag (AUD + IDR) using 2-byte AVCC prefixes (no inline SPS/PPS)
        let mut idr_tag = vec![0x17, 0x01, 0x00, 0x00, 0x00];
        idr_tag.extend_from_slice(&(aud.len() as u16).to_be_bytes());
        idr_tag.extend_from_slice(&aud);
        idr_tag.extend_from_slice(&(idr.len() as u16).to_be_bytes());
        idr_tag.extend_from_slice(&idr);

        // Tag 3: Inter-frame tag using 2-byte AVCC prefix
        let mut p_tag = vec![0x27, 0x01, 0x00, 0x00, 0x00];
        p_tag.extend_from_slice(&(pframe.len() as u16).to_be_bytes());
        p_tag.extend_from_slice(&pframe);

        let mut flv = Vec::new();
        flv.extend_from_slice(b"FLV\x01\x01\x00\x00\x00\x09");
        flv.extend_from_slice(&0u32.to_be_bytes());
        flv.extend_from_slice(&make_flv_tag(9, 0, &seq_tag));
        flv.extend_from_slice(&make_flv_tag(9, 100, &idr_tag));
        flv.extend_from_slice(&make_flv_tag(9, 133, &p_tag));

        let mut cursor = Cursor::new(flv);
        read_flv_header(&mut cursor).unwrap();
        let mut norm = AvcAuNormalizer::default();

        let (t1, ms1, pay1) = read_next_flv_tag(&mut cursor).unwrap().unwrap();
        assert_eq!(t1, 9);
        assert!(norm
            .on_video_tag(&pay1, u64::from(ms1) * 90)
            .unwrap()
            .is_none());
        assert_eq!(norm.nal_len_size, 2);

        let (_, ms2, pay2) = read_next_flv_tag(&mut cursor).unwrap().unwrap();
        let f_idr = norm
            .on_video_tag(&pay2, u64::from(ms2) * 90)
            .unwrap()
            .expect("IDR frame emitted");
        assert!(f_idr.is_idr);
        assert_eq!(f_idr.pts_90khz, 9000);
        // Normalized output must be 4-byte AVCC: SPS (4) + PPS (4) + IDR (4); AUD stripped!
        assert_eq!(
            &f_idr.data[..],
            &[
                0, 0, 0, 4, 0x67, 0x42, 0xC0, 0x1E, //
                0, 0, 0, 4, 0x68, 0xCE, 0x3C, 0x80, //
                0, 0, 0, 4, 0x65, 0x88, 0x84, 0x21,
            ]
        );

        let (_, ms3, pay3) = read_next_flv_tag(&mut cursor).unwrap().unwrap();
        let f_p = norm
            .on_video_tag(&pay3, u64::from(ms3) * 90)
            .unwrap()
            .expect("P-frame emitted");
        assert!(!f_p.is_idr);
        assert_eq!(&f_p.data[..], &[0, 0, 0, 3, 0x41, 0x9A, 0x22]);

        // Tag 4: verify 4-byte AVCC config also normalizes cleanly
        let mut seq4 = vec![0x17, 0x00, 0x00, 0x00, 0x00];
        seq4.extend_from_slice(&make_avcc_record(4, &sps, &pps));
        assert!(norm.on_video_tag(&seq4, 0).unwrap().is_none());
        assert_eq!(norm.nal_len_size, 4);
        let mut idr4 = vec![0x17, 0x01, 0x00, 0x00, 0x00];
        idr4.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        idr4.extend_from_slice(&idr);
        let f_idr4 = norm.on_video_tag(&idr4, 18_000).unwrap().unwrap();
        assert!(f_idr4.is_idr);
        assert_eq!(f_idr4.data.len(), 24);
    }

    #[test]
    fn thumbnail_box_resize_produces_exact_192x108_rgb() {
        assert_eq!(YT_THUMB_W, 192);
        assert_eq!(YT_THUMB_H, 108);
        let mut src = vec![0u8; 320 * 180 * 3];
        for px in src.chunks_exact_mut(3) {
            px[0] = 200;
            px[1] = 100;
            px[2] = 50;
        }
        let dst = resize_rgb_box(&src, 320, 180, YT_THUMB_W, YT_THUMB_H);
        assert_eq!(dst.len(), 192 * 108 * 3);
        assert_eq!(dst.len(), YT_THUMB_W * YT_THUMB_H * 3);
        assert_eq!(&dst[..3], &[200, 100, 50]);
        assert!(decode_and_resize_thumb(b"not-a-jpeg").is_err());
    }

    #[test]
    fn youtube_cmd_and_quality_serde_roundtrip() {
        let q: YoutubeCmd =
            serde_json::from_str(r#"{"cmd":"set_quality","quality":"360p"}"#).unwrap();
        assert_eq!(
            q,
            YoutubeCmd::SetQuality {
                quality: YoutubeQuality::Smooth360p
            }
        );
        let q2: YoutubeCmd =
            serde_json::from_str(r#"{"cmd":"set_quality","quality":"sharp480p"}"#).unwrap();
        assert_eq!(
            q2,
            YoutubeCmd::SetQuality {
                quality: YoutubeQuality::Sharp480p
            }
        );
        let play: YoutubeCmd =
            serde_json::from_str(r#"{"cmd":"play_video","video_id":"dQw4w9WgXcQ"}"#).unwrap();
        assert!(
            matches!(play, YoutubeCmd::PlayVideo { video_id, .. } if video_id == "dQw4w9WgXcQ")
        );
    }

    #[test]
    fn overlay_switch_drops_fullscreen_and_awaits_next_idr_for_youtube_source() {
        let ring = VideoRing::new(8);
        let audio = AudioRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = YoutubeHandle::spawn_youtube_engine(ring.clone(), audio, None, stop.clone());

        {
            let mut st = handle.core.state.lock().unwrap();
            st.active = true;
            st.playing = true;
        }
        handle.core.request_fullscreen_on_next_idr();

        // P-frame must NOT flip ring to VideoSource::Youtube
        handle.core.deliver_video_frame(
            Frame {
                data: Bytes::from_static(&[0, 0, 0, 2, 0x41, 0x01]),
                is_idr: false,
                pts_90khz: 100,
            },
            10,
            640,
            360,
        );
        assert!(!handle.is_fullscreen_video());
        assert_eq!(ring.active_source(), VideoSource::TestPattern);

        // Next IDR atomically owns VideoSource::Youtube and enters fullscreen
        handle.core.deliver_video_frame(
            Frame {
                data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
                is_idr: true,
                pts_90khz: 200,
            },
            20,
            640,
            360,
        );
        assert!(handle.is_fullscreen_video());
        assert_eq!(ring.active_source(), VideoSource::Youtube);
        assert_eq!(ring.try_pop().unwrap().pts_90khz, 200);

        // show_overlay drops back to TestPattern immediately
        handle.show_overlay();
        assert!(!handle.is_fullscreen_video());
        assert_eq!(ring.active_source(), VideoSource::TestPattern);

        // Even if the 5s overlay timer has elapsed, hold_overlay pins HUD cleanly and prevents
        // auto-fullscreen from hijacking Browse/Keyboard/Home on subsequent IDRs.
        {
            let mut sync = handle.core.fullscreen_sync.lock().unwrap();
            sync.overlay_until = Some(Instant::now() - Duration::from_secs(1));
        }
        handle.hold_overlay();
        handle.core.deliver_video_frame(
            Frame {
                data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
                is_idr: true,
                pts_90khz: 300,
            },
            30,
            640,
            360,
        );
        assert!(!handle.is_fullscreen_video());
        assert_eq!(ring.active_source(), VideoSource::TestPattern);

        // Re-entering fullscreen via EnterFullscreen works, and send_cmd(Stop) clears it
        // synchronously without waiting for the control loop.
        handle.core.request_fullscreen_on_next_idr();
        handle.core.deliver_video_frame(
            Frame {
                data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
                is_idr: true,
                pts_90khz: 400,
            },
            40,
            640,
            360,
        );
        assert!(handle.is_fullscreen_video());
        assert_eq!(ring.active_source(), VideoSource::Youtube);

        handle.send_cmd(YoutubeCmd::Stop).unwrap();
        assert!(!handle.is_fullscreen_video());
        assert_eq!(ring.active_source(), VideoSource::TestPattern);

        stop.store(true, Ordering::Release);
    }

    #[test]
    fn resolve_js_runtime_prefers_deno_path_when_present() {
        let dir = std::env::temp_dir().join(format!("cp2aa-deno-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("deno");

        assert_eq!(resolve_js_runtime_arg_at(&bin), "deno");

        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        assert_eq!(
            resolve_js_runtime_arg_at(&bin),
            format!("deno:{}", bin.display())
        );

        let runtime = resolve_js_runtime_arg();
        assert!(runtime == "deno" || runtime == "deno:/usr/local/bin/deno");

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct SharedLogBuf(Arc<Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogBuf {
        type Writer = SharedLogWriter;
        fn make_writer(&'a self) -> Self::Writer {
            SharedLogWriter(self.0.clone())
        }
    }

    struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedLogWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn offline_fast_fail_guard_sets_tethering_hint_and_logs_warn_without_spawning() {
        let offline = NetRouteInfo {
            online: false,
            net_source: "Offline".into(),
            route_dev: None,
            ipv4_only_bnep: false,
        };
        assert_eq!(
            require_online_route(&offline),
            Err("No internet — turn on Bluetooth Tethering on phone")
        );

        let online = NetRouteInfo {
            online: true,
            net_source: "BT Tethering".into(),
            route_dev: Some("bnep0".into()),
            ipv4_only_bnep: true,
        };
        assert_eq!(require_online_route(&online), Ok(()));

        let logs = Arc::new(Mutex::new(Vec::new()));
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(SharedLogBuf(logs.clone()))
            .finish();

        let ring = VideoRing::new(8);
        let audio = AudioRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = YoutubeHandle::spawn_youtube_engine(ring, audio, None, stop.clone());

        tracing::subscriber::with_default(sub, || {
            // Search offline must fail fast cleanly without spawning curl/yt-dlp, logging warn!.
            let t0 = Instant::now();
            spawn_search_worker_with_net(
                handle.core.clone(),
                "  Lo-fi Thai  ".into(),
                offline.clone(),
            );
            assert!(t0.elapsed() < Duration::from_millis(200));
            let st = handle.status();
            assert!(!st.searching);
            assert_eq!(st.query, "Lo-fi Thai");
            assert_eq!(
                st.last_error.as_deref(),
                Some("No internet — turn on Bluetooth Tethering on phone")
            );

            // Playback worker offline must fail fast, clean up state, and log warn!.
            {
                let mut st = handle.core.state.lock().unwrap();
                st.active = true;
                st.playing = true;
                st.loading = true;
                st.last_error = None;
            }
            let my_gen = handle.core.play_gen.load(Ordering::Acquire);
            let t1 = Instant::now();
            run_playback_worker_with_net(
                handle.core.clone(),
                my_gen,
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                0,
                None,
                offline,
            );
            assert!(t1.elapsed() < Duration::from_millis(200));
            let st2 = handle.status();
            assert!(!st2.active);
            assert!(!st2.playing);
            assert!(!st2.loading);
            assert_eq!(
                st2.last_error.as_deref(),
                Some("No internet — turn on Bluetooth Tethering on phone")
            );
        });

        let logged = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        let warn_hits = logged
            .matches("youtube aborted: board offline (no bnep0/wlan0 default route)")
            .count();
        assert_eq!(
            warn_hits, 2,
            "expected warn! on search and playback: {logged}"
        );

        stop.store(true, Ordering::Release);
    }

    #[test]
    fn ipv4_only_bnep_route_detection_and_flag_selection() {
        let link_local_only_v6 = "\
fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000000 00000000 00000001 bnep0\n";
        assert!(compute_ipv4_only_bnep(
            true,
            Some("bnep0"),
            link_local_only_v6
        ));

        let global_v6_bnep = "\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 000000c8 00000001 00000000 00030003 bnep0\n";
        assert!(!compute_ipv4_only_bnep(true, Some("bnep0"), global_v6_bnep));
        assert!(!compute_ipv4_only_bnep(
            true,
            Some("wlan0"),
            link_local_only_v6
        ));
        assert!(!compute_ipv4_only_bnep(false, None, ""));

        assert!(build_innertube_curl_args(true).contains(&"-4"));
        assert!(!build_innertube_curl_args(false).contains(&"-4"));

        let t_args_v4 = build_thumb_curl_args("https://i.ytimg.com/vi/abc/mqdefault.jpg", true);
        assert!(t_args_v4.contains(&"-4".to_string()));
        assert!(t_args_v4
            .windows(2)
            .any(|w| w == ["--connect-timeout", "3"]));
        assert!(t_args_v4.windows(2).any(|w| w == ["--max-time", "5"]));
        assert!(
            !build_thumb_curl_args("https://i.ytimg.com/vi/abc/mqdefault.jpg", false)
                .contains(&"-4".to_string())
        );

        assert!(
            build_yt_dlp_extract_args("deno", "https://youtu.be/abc", true)
                .contains(&"--force-ipv4".to_string())
        );
        assert!(
            !build_yt_dlp_extract_args("deno", "https://youtu.be/abc", false)
                .contains(&"--force-ipv4".to_string())
        );
        assert!(build_yt_dlp_search_args("deno", "ytsearch8:test", true)
            .contains(&"--force-ipv4".to_string()));
        assert!(!build_yt_dlp_search_args("deno", "ytsearch8:test", false)
            .contains(&"--force-ipv4".to_string()));
    }

    #[test]
    fn bnep_transcode_args_cap_bitrate_and_threads() {
        let stream = SelectedStream {
            video_url: "https://cdn.example/v.mp4".into(),
            audio_url: Some("https://cdn.example/a.m4a".into()),
            zero_copy: false,
            width: 854,
            height: 480,
            codec_label: "480p x264".into(),
            is_live: false,
            video_headers: Vec::new(),
            audio_headers: Vec::new(),
        };
        let bnep_args =
            build_ffmpeg_args_with_net(&stream, Path::new("/tmp/yt_bnep.sock"), 0, true);
        assert!(bnep_args
            .windows(2)
            .any(|w| w == ["-vf", "scale='min(640,iw)':-2"]));
        assert!(bnep_args.windows(2).any(|w| w == ["-b:v", "420k"]));
        assert!(bnep_args.windows(2).any(|w| w == ["-maxrate", "550k"]));
        assert!(bnep_args.windows(2).any(|w| w == ["-bufsize", "1100k"]));
        assert!(bnep_args.windows(2).any(|w| w == ["-threads", "2"]));

        let wifi_args =
            build_ffmpeg_args_with_net(&stream, Path::new("/tmp/yt_wifi.sock"), 0, false);
        assert!(wifi_args
            .windows(2)
            .any(|w| w == ["-vf", "scale='min(854,iw)':-2"]));
        assert!(wifi_args.windows(2).any(|w| w == ["-b:v", "1200k"]));
        assert!(wifi_args.windows(2).any(|w| w == ["-maxrate", "1500k"]));
        assert!(wifi_args.windows(2).any(|w| w == ["-bufsize", "3000k"]));
        assert!(!wifi_args.contains(&"-threads".to_string()));
    }

    #[test]
    fn incremental_thumbnail_batches_bump_thumb_seq_and_cancel_on_new_search() {
        let ring = VideoRing::new(8);
        let audio = AudioRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = YoutubeHandle::spawn_youtube_engine(ring, audio, None, stop.clone());

        let items: Vec<YoutubeItem> = (0..5)
            .map(|i| YoutubeItem {
                video_id: format!("vid_{i}"),
                title: format!("Title {i}"),
                channel: "Chan".into(),
                duration_text: "1:00".into(),
                thumb_rgb: None,
            })
            .collect();
        let targets: Vec<(usize, String)> = items
            .iter()
            .enumerate()
            .map(|(i, it)| (i, it.video_id.clone()))
            .collect();

        handle.core.search_gen.store(1, Ordering::Release);
        {
            let mut st = handle.core.state.lock().unwrap();
            st.results = items.clone();
            st.thumb_seq = 1;
        }

        let seq_after_batches = Arc::new(Mutex::new(Vec::new()));
        let core_ref = &handle.core;
        let seen = &seq_after_batches;
        run_thumbnail_batches(core_ref, 1, 2, &targets, |vid| {
            // Capture thumb_seq visible before later batches mutate it.
            let cur_seq = core_ref.state.lock().unwrap().thumb_seq;
            seen.lock().unwrap().push((vid.to_string(), cur_seq));
            Some((1, 1, vec![10, 20, 30]))
        });

        let st = handle.status();
        // 5 targets in batches of 2 => 3 batches => thumb_seq bumped 1 -> 2 -> 3 -> 4
        assert_eq!(st.thumb_seq, 4);
        assert!(st.results.iter().all(|it| it.thumb_rgb.is_some()));
        let seqs: Vec<u64> = seq_after_batches
            .lock()
            .unwrap()
            .iter()
            .map(|(_, s)| *s)
            .collect();
        assert!(seqs.contains(&1) && seqs.contains(&2) && seqs.contains(&3));

        // Verify superseding search_gen stops remaining batches cleanly without bumping thumb_seq.
        handle.core.search_gen.store(2, Ordering::Release);
        {
            let mut st = handle.core.state.lock().unwrap();
            st.results = items;
            st.thumb_seq = 10;
        }
        run_thumbnail_batches(&handle.core, 2, 2, &targets, |vid| {
            if vid == "vid_0" {
                handle.core.search_gen.store(3, Ordering::Release);
            }
            Some((1, 1, vec![99, 99, 99]))
        });
        let st_cancelled = handle.status();
        assert_eq!(st_cancelled.thumb_seq, 10);
        assert!(st_cancelled.results.iter().all(|it| it.thumb_rgb.is_none()));

        stop.store(true, Ordering::Release);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_runner_kills_stalled_fallback_child() {
        let t0 = Instant::now();
        let err = run_command_bounded(
            "sh",
            &["-c".into(), "sleep 5".into()],
            Duration::from_millis(80),
            || false,
        )
        .unwrap_err();
        let elapsed = t0.elapsed();
        assert!(
            format!("{err:#}").contains("timed out"),
            "unexpected err: {err:#}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "bounded fallback should abort promptly, took {elapsed:?}"
        );
    }

    #[test]
    fn pause_stop_and_seek_rel_clear_audio_ring() {
        let ring = VideoRing::new(8);
        let audio = AudioRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = YoutubeHandle::spawn_youtube_engine(ring, audio.clone(), None, stop.clone());

        let sample_pcm = vec![0x12u8; 3840];
        audio.push_media_48k_stereo_s16le(&sample_pcm);
        assert!(audio.stats().media_frames_buffered > 0);
        pause_playback(&handle.core);
        assert_eq!(audio.stats().media_frames_buffered, 0);

        audio.push_media_48k_stereo_s16le(&sample_pcm);
        assert!(audio.stats().media_frames_buffered > 0);
        handle.core.stop_all();
        assert_eq!(audio.stats().media_frames_buffered, 0);

        {
            let mut pb = handle.core.playback.lock().unwrap();
            *pb = Some(ActivePlayback {
                url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                extracted: None,
                extracted_at: None,
            });
            let mut st = handle.core.state.lock().unwrap();
            st.active = true;
            st.playing = false;
            st.duration_ms = 120_000;
            st.position_ms = 10_000;
        }
        audio.push_media_48k_stereo_s16le(&sample_pcm);
        assert!(audio.stats().media_frames_buffered > 0);
        handle
            .send_cmd(YoutubeCmd::SeekRel { delta_ms: 15_000 })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && handle.status().position_ms != 25_000 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle.status().position_ms, 25_000);
        assert_eq!(audio.stats().media_frames_buffered, 0);

        handle
            .send_cmd(YoutubeCmd::SeekTo {
                position_ms: 82_500,
            })
            .unwrap();
        let deadline2 = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline2 && handle.status().position_ms != 82_500 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle.status().position_ms, 82_500);

        stop.store(true, Ordering::Release);
    }

    #[test]
    fn br_pan_route_detection_and_smart_pan_wait_behavior() {
        let br_pan_v4 = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
br-pan\t00000000\t012BA8C0\t0003\t0\t0\t200\t00000000\t0\t0\t0
wlan0\t0032A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";
        assert_eq!(
            classify_net_route(br_pan_v4, false),
            (true, "BT Tethering", Some("br-pan".into()))
        );
        let ll_only = "fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000000 00000000 00000001 br-pan\n";
        assert!(compute_ipv4_only_bnep(true, Some("br-pan"), ll_only));
        let v6_br_pan = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 000000c8 00000001 00000000 00030003 br-pan\n";
        assert!(!compute_ipv4_only_bnep(true, Some("br-pan"), v6_br_pan));
        assert_eq!(
            classify_net_route_with_v6("", v6_br_pan, false),
            (true, "BT Tethering", Some("br-pan".into()))
        );

        let dir = std::env::temp_dir().join(format!("cp2aa-pan-sysnet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("br-pan")).unwrap();
        std::fs::write(dir.join("br-pan/carrier"), "0\n").unwrap();
        assert!(!has_pan_netdev_in(&dir));

        std::fs::write(dir.join("br-pan/carrier"), "1\n").unwrap();
        assert!(has_pan_netdev_in(&dir));

        std::fs::write(dir.join("br-pan/carrier"), "0\n").unwrap();
        std::fs::create_dir_all(dir.join("bnep0")).unwrap();
        assert!(has_pan_netdev_in(&dir));
        let _ = std::fs::remove_dir_all(&dir);

        // Fast no-PAN exit stops at no_pan_budget; PAN-present stretches up to pan_dhcp_budget.
        let offline = NetRouteInfo {
            online: false,
            net_source: "Offline".into(),
            route_dev: None,
            ipv4_only_bnep: false,
        };
        let mut triggers = 0usize;
        let t0 = Instant::now();
        let res = wait_for_online_route_with(
            Duration::from_millis(45),
            Duration::from_millis(250),
            Duration::from_millis(15),
            || offline.clone(),
            || false,
            || triggers += 1,
            || false,
        );
        assert!(!res.online);
        assert_eq!(triggers, 1);
        assert!(t0.elapsed() < Duration::from_millis(140));

        let mut polls = 0usize;
        let res2 = wait_for_online_route_with(
            Duration::from_millis(30),
            Duration::from_millis(300),
            Duration::from_millis(15),
            || {
                polls += 1;
                if polls >= 5 {
                    NetRouteInfo {
                        online: true,
                        net_source: "BT Tethering".into(),
                        route_dev: Some("br-pan".into()),
                        ipv4_only_bnep: true,
                    }
                } else {
                    offline.clone()
                }
            },
            || true,
            || {},
            || false,
        );
        assert!(res2.online);
        assert_eq!(res2.route_dev.as_deref(), Some("br-pan"));
    }

    #[test]
    fn extracted_media_cache_hits_evicts_lru_expires_and_invalidates() {
        let mk_media = |id: &str| ExtractedMedia {
            video_id: Some(id.into()),
            title: Some(format!("Video {id}")),
            channel: None,
            duration_ms: 60_000,
            stream: SelectedStream {
                video_url: format!("https://cdn.example/{id}.mp4"),
                audio_url: None,
                zero_copy: true,
                width: 640,
                height: 360,
                codec_label: "360p Zero-Copy".into(),
                is_live: false,
                video_headers: Vec::new(),
                audio_headers: Vec::new(),
            },
        };
        let mk_key = |id: &str| ExtractCacheKey {
            video_id: id.into(),
            quality: YoutubeQuality::Auto,
            ipv4_only: true,
        };

        let mut cache = ExtractCache::default();
        let t0 = Instant::now();
        for i in 0..EXTRACT_CACHE_MAX_ENTRIES {
            let id = format!("v{i}");
            cache.put(
                mk_key(&id),
                mk_media(&id),
                t0 + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(cache.len(), EXTRACT_CACHE_MAX_ENTRIES);

        // Touch v0 so v1 becomes least recently used before inserting v16.
        let hit = cache
            .get(&mk_key("v0"), t0 + Duration::from_secs(1))
            .unwrap();
        assert_eq!(hit.video_id.as_deref(), Some("v0"));

        cache.put(mk_key("v16"), mk_media("v16"), t0 + Duration::from_secs(2));
        assert_eq!(cache.len(), EXTRACT_CACHE_MAX_ENTRIES);
        assert!(cache
            .get(&mk_key("v0"), t0 + Duration::from_secs(3))
            .is_some());
        assert!(cache
            .get(&mk_key("v1"), t0 + Duration::from_secs(3))
            .is_none());

        // Invalidating a failing playback removes it immediately.
        cache.invalidate_video("v0");
        assert!(cache
            .get(&mk_key("v0"), t0 + Duration::from_secs(4))
            .is_none());

        // TTL expires entries >= 10 minutes old.
        assert!(cache
            .get(
                &mk_key("v2"),
                t0 + EXTRACT_CACHE_TTL + Duration::from_secs(1)
            )
            .is_none());
    }

    #[test]
    fn ffmpeg_rw_timeout_innertube_version_and_http_date_clock_sync() {
        let stream = SelectedStream {
            video_url: "https://cdn.example/v.mp4".into(),
            audio_url: None,
            zero_copy: true,
            width: 640,
            height: 360,
            codec_label: "360p Zero-Copy".into(),
            is_live: false,
            video_headers: Vec::new(),
            audio_headers: Vec::new(),
        };
        let args = build_ffmpeg_args_with_net(&stream, Path::new("/tmp/a.sock"), 0, true);
        assert!(args.windows(2).any(|w| w == ["-rw_timeout", "15000000"]));
        // seek_ms == 0 omits -ss and emits -fflags +genpts -analyzeduration 1000000 before -i.
        assert!(!args.iter().any(|a| a == "-ss"));
        let i_pos = args.iter().position(|a| a == "-i").unwrap();
        let genpts_pos = args
            .windows(2)
            .position(|w| w == ["-fflags", "+genpts"])
            .unwrap();
        let analyze_pos = args
            .windows(2)
            .position(|w| w == ["-analyzeduration", "1000000"])
            .unwrap();
        assert!(genpts_pos < i_pos && analyze_pos < i_pos);

        // Seek > 0 emits -noaccurate_seek + -ss + -avoid_negative_ts make_zero + async first_pts=0 on single-input zero-copy VOD.
        let seek_vod = build_ffmpeg_args_with_net(&stream, Path::new("/tmp/a.sock"), 12_500, true);
        assert!(seek_vod
            .windows(2)
            .any(|w| w == ["-noaccurate_seek", "-ss"]));
        assert!(seek_vod.windows(2).any(|w| w == ["-ss", "12.500"]));
        assert!(!seek_vod.contains(&"-copyts".to_string()));
        assert!(seek_vod
            .windows(2)
            .any(|w| w == ["-avoid_negative_ts", "make_zero"]));
        assert!(seek_vod
            .windows(2)
            .any(|w| w == ["-af", "aresample=async=1:first_pts=0"]));

        // Dual-input zero-copy seek uses -copyts + -noaccurate_seek on video input only + async without first_pts=0.
        let dual_zc = SelectedStream {
            audio_url: Some("https://cdn.example/a.m4a".into()),
            ..stream.clone()
        };
        let dual_args =
            build_ffmpeg_args_with_net(&dual_zc, Path::new("/tmp/a.sock"), 12_500, true);
        assert!(dual_args.contains(&"-copyts".to_string()));
        assert_eq!(
            dual_args
                .iter()
                .filter(|a| *a == "-noaccurate_seek")
                .count(),
            1
        );
        assert!(!dual_args.contains(&"-avoid_negative_ts".to_string()));
        assert!(dual_args
            .windows(2)
            .any(|w| w == ["-af", "aresample=async=1"]));

        // Transcode seek does not use -noaccurate_seek or -copyts, keeping accurate sync + first_pts=0.
        let transcode_seek = SelectedStream {
            zero_copy: false,
            audio_url: Some("https://cdn.example/a.m4a".into()),
            ..stream.clone()
        };
        let tr_args =
            build_ffmpeg_args_with_net(&transcode_seek, Path::new("/tmp/a.sock"), 12_500, true);
        assert!(!tr_args.contains(&"-copyts".to_string()));
        assert!(!tr_args.contains(&"-noaccurate_seek".to_string()));
        assert!(tr_args
            .windows(2)
            .any(|w| w == ["-avoid_negative_ts", "make_zero"]));
        assert!(tr_args
            .windows(2)
            .any(|w| w == ["-af", "aresample=async=1:first_pts=0"]));

        let mut live_stream = stream.clone();
        live_stream.is_live = true;
        let seek_live =
            build_ffmpeg_args_with_net(&live_stream, Path::new("/tmp/a.sock"), 12_500, true);
        assert!(!seek_live.iter().any(|a| a == "-ss"));
        assert!(!seek_live.iter().any(|a| a == "-noaccurate_seek"));
        assert!(!seek_live.iter().any(|a| a == "-af"));

        let curl_args = build_innertube_curl_args(true);
        assert!(curl_args.contains(&"--compressed"));
        assert!(curl_args.iter().any(|a| a.contains("2.20250520.01.00")));

        let parsed = parse_http_date_epoch("Fri, 20 Nov 2026 09:15:00 GMT").unwrap();
        assert_eq!(parsed, 1_795_166_100);
        assert_eq!(format_utc_datetime(parsed), "2026-11-20 09:15:00");
        assert!(parse_http_date_epoch("bad date").is_none());

        // Skewed / pre-build system clocks trigger sync; accurate or ancient server dates do not.
        assert!(should_sync_clock(1_000_000, parsed));
        assert!(should_sync_clock(parsed - 601, parsed));
        assert!(!should_sync_clock(parsed - 120, parsed));
        assert!(!should_sync_clock(1_000_000, 1_000_000));
    }

    #[test]
    fn yt_dlp_extract_args_and_innertube_player_client_headers() {
        let args =
            build_yt_dlp_extract_args("deno:/usr/bin/deno", "https://youtu.be/dQw4w9WgXcQ", true);
        assert!(args.contains(&"--no-check-formats".to_string()));
        assert!(args
            .windows(2)
            .any(|w| w == ["--cache-dir", YT_DLP_CACHE_DIR]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--extractor-args", "youtube:player_client=android,ios,web"]));
        assert!(args.contains(&"--force-ipv4".to_string()));

        let android_args = build_innertube_player_curl_args(InnertubePlayerClient::Android, true);
        assert!(android_args.contains(&"--compressed".to_string()));
        assert!(android_args.contains(&INNERTUBE_PLAYER_URL.to_string()));
        assert!(android_args.iter().any(|a| a == "X-YouTube-Client-Name: 3"));
        assert!(android_args
            .iter()
            .any(|a| a == "X-YouTube-Client-Version: 20.10.38"));

        let ios_args = build_innertube_player_curl_args(InnertubePlayerClient::Ios, false);
        assert!(!ios_args.contains(&"-4".to_string()));
        assert!(ios_args.iter().any(|a| a == "X-YouTube-Client-Name: 5"));
        assert!(ios_args
            .iter()
            .any(|a| a == "X-YouTube-Client-Version: 20.10.4"));

        let payload = InnertubePlayerClient::Android.player_payload("abc123XYZ09");
        assert_eq!(payload["videoId"], "abc123XYZ09");
        assert_eq!(payload["context"]["client"]["clientName"], "ANDROID");
        assert_eq!(payload["context"]["client"]["hl"], "th");
        assert_eq!(payload["context"]["client"]["gl"], "TH");
    }

    #[test]
    fn parse_innertube_mime_extracts_ext_and_codecs() {
        assert_eq!(
            parse_innertube_mime("video/mp4; codecs=\"avc1.42001e, mp4a.40.2\""),
            ("mp4", "avc1.42001e".into(), "mp4a.40.2".into())
        );
        assert_eq!(
            parse_innertube_mime("audio/mp4; codecs=\"mp4a.40.2\""),
            ("m4a", "none".into(), "mp4a.40.2".into())
        );
        assert_eq!(
            parse_innertube_mime("video/webm; codecs=\"vp9\""),
            ("webm", "vp9".into(), "none".into())
        );
    }

    #[test]
    fn parse_innertube_player_handles_android_vod_adaptive_blocked_and_live_hls() {
        let android_json = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "vid12345678",
                "title": "Bangkok Lo-Fi",
                "author": "TH Chill",
                "lengthSeconds": "245",
                "isLive": false
            },
            "streamingData": {
                "formats": [
                    {
                        "itag": 18,
                        "url": "https://rr1.example/itag18.mp4",
                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                        "width": 640,
                        "height": 360,
                        "bitrate": 500000
                    }
                ],
                "adaptiveFormats": [
                    {
                        "itag": 135,
                        "url": "https://rr1.example/v480.mp4",
                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                        "width": 854,
                        "height": 480,
                        "bitrate": 900000
                    },
                    {
                        "itag": 140,
                        "url": "https://rr1.example/a140.m4a",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128000
                    }
                ]
            }
        });
        let bytes = serde_json::to_vec(&android_json).unwrap();
        let ua = InnertubePlayerClient::Android.user_agent();

        // Sharp480p picks the 480p H.264 video + 140 audio pair with UA forwarded.
        let sharp = parse_innertube_player(&bytes, ua, YoutubeQuality::Sharp480p, false).unwrap();
        match sharp {
            PlayerExtractOutcome::Direct(media) => {
                assert_eq!(media.video_id.as_deref(), Some("vid12345678"));
                assert_eq!(media.title.as_deref(), Some("Bangkok Lo-Fi"));
                assert_eq!(media.channel.as_deref(), Some("TH Chill"));
                assert_eq!(media.duration_ms, 245_000);
                assert!(!media.stream.is_live);
                assert_eq!(media.stream.height, 480);
                assert_eq!(media.stream.video_url, "https://rr1.example/v480.mp4");
                assert_eq!(
                    media.stream.audio_url.as_deref(),
                    Some("https://rr1.example/a140.m4a")
                );
                assert!(media
                    .stream
                    .video_headers
                    .iter()
                    .any(|(k, v)| k == "User-Agent" && v == ua));
            }
            PlayerExtractOutcome::Hls { .. } => panic!("expected Direct outcome"),
        }

        // Smooth360p picks muxed itag 18 360p stream normalized via Baseline transcode.
        let smooth = parse_innertube_player(&bytes, ua, YoutubeQuality::Smooth360p, false).unwrap();
        match smooth {
            PlayerExtractOutcome::Direct(media) => {
                assert_eq!(media.stream.height, 360);
                assert!(!media.stream.zero_copy);
                assert_eq!(media.stream.codec_label, "360p Baseline");
                assert!(media.stream.audio_url.is_none());
                assert_eq!(media.stream.video_url, "https://rr1.example/itag18.mp4");
            }
            PlayerExtractOutcome::Hls { .. } => panic!("expected Direct outcome"),
        }

        // Blocked player returns explicit reason error.
        let blocked = serde_json::json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "Sign in to confirm you're not a bot"
            }
        });
        let err = parse_innertube_player(
            &serde_json::to_vec(&blocked).unwrap(),
            ua,
            YoutubeQuality::Auto,
            false,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("LOGIN_REQUIRED"));
        assert!(msg.contains("not a bot"));

        // Live iOS player returns Hls outcome with is_live = true and duration_ms = 0.
        let ios_live = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "live9999999",
                "title": "Thai News Live",
                "author": "Channel Live",
                "lengthSeconds": "0",
                "isLive": true
            },
            "streamingData": {
                "hlsManifestUrl": "https://manifest.googlevideo.com/api/manifest/hls_variant/live.m3u8"
            }
        });
        let ios_ua = InnertubePlayerClient::Ios.user_agent();
        let live_out = parse_innertube_player(
            &serde_json::to_vec(&ios_live).unwrap(),
            ios_ua,
            YoutubeQuality::Auto,
            false,
        )
        .unwrap();
        assert_eq!(
            live_out,
            PlayerExtractOutcome::Hls {
                manifest_url: "https://manifest.googlevideo.com/api/manifest/hls_variant/live.m3u8"
                    .into(),
                video_id: Some("live9999999".into()),
                title: Some("Thai News Live".into()),
                channel: Some("Channel Live".into()),
                duration_ms: 0,
                is_live: true,
                user_agent: ios_ua.into(),
            }
        );
    }

    #[test]
    fn parse_hls_master_playlist_selects_resolution_and_profile() {
        let playlist = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=350000,RESOLUTION=426x240,CODECS=\"avc1.42c015,mp4a.40.2\"
240p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=750000,RESOLUTION=640x360,CODECS=\"avc1.42001e,mp4a.40.2\"
360p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1400000,RESOLUTION=854x480,CODECS=\"avc1.4d401f,mp4a.40.2\"
480p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"
https://cdn.example/720p/index.m3u8
";
        let base = "https://manifest.googlevideo.com/api/manifest/hls_variant/master.m3u8";
        let ua = InnertubePlayerClient::Ios.user_agent();

        // Sharp480p picks 480p with avc1.4d (not Baseline zero_copy) and resolves relative URI.
        let s480 =
            parse_hls_master_playlist(playlist, base, YoutubeQuality::Sharp480p, false, false, ua)
                .unwrap();
        assert_eq!(s480.height, 480);
        assert!(!s480.zero_copy);
        assert!(!s480.is_live);
        assert_eq!(
            s480.video_url,
            "https://manifest.googlevideo.com/api/manifest/hls_variant/480p/index.m3u8"
        );
        assert_eq!(
            s480.video_headers,
            vec![("User-Agent".into(), ua.to_string())]
        );

        // Smooth360p and BNEP cap at 360p and transcode cleanly to Baseline.
        let s360 =
            parse_hls_master_playlist(playlist, base, YoutubeQuality::Smooth360p, false, true, ua)
                .unwrap();
        assert_eq!(s360.height, 360);
        assert!(!s360.zero_copy);
        assert_eq!(s360.codec_label, "360p Baseline");
        assert!(s360.is_live);

        let sbnep =
            parse_hls_master_playlist(playlist, base, YoutubeQuality::Sharp480p, true, false, ua)
                .unwrap();
        assert_eq!(sbnep.height, 360);
        assert!(!sbnep.zero_copy);

        // Auto caps at 480p (never picks 720p).
        let sauto =
            parse_hls_master_playlist(playlist, base, YoutubeQuality::Auto, false, false, ua)
                .unwrap();
        assert!(sauto.height <= 480);
        assert_eq!(sauto.height, 480);
        assert!(!sauto.zero_copy);
    }

    #[test]
    fn av_pacer_default_constants_and_flv_cts_decoding() {
        let pacer = AvPacer::default();
        assert_eq!(pacer.preroll_ms, 1_500);
        assert_eq!(pacer.rebuffer_ms, 1_500);
        assert_eq!(pacer.soft_high_water_ms, 3_500);
        assert_eq!(pacer.hard_high_water_ms, 12_000);
        assert_eq!(pacer.audio_lead_ms, 80);
        assert_eq!(pacer.audio_connect_grace, Duration::from_millis(500));
        assert_eq!(pacer.underrun_rebuffer, Duration::from_millis(150));

        // Positive +67 ms CTS on AVC NALU tag (`0x17, 0x01, 0x00, 0x00, 0x43`)
        assert_eq!(flv_video_cts_ms(&[0x17, 0x01, 0x00, 0x00, 0x43, 0x65]), 67);
        // Sequence header (`0x00`) -> CTS ignored (0)
        assert_eq!(flv_video_cts_ms(&[0x17, 0x00, 0x00, 0x00, 0x43]), 0);
        // Negative 24-bit signed CTS (-33 ms = 0xFF_FF_DF)
        assert_eq!(flv_video_cts_ms(&[0x27, 0x01, 0xFF, 0xFF, 0xDF, 0x41]), -33);
    }

    #[test]
    fn av_pacer_absorbs_500ms_interleaved_bursts_without_deadlock_or_audio_loss() {
        let pacer = Arc::new(AvPacer::with_config(
            120,
            120,
            250,
            2_500,
            60,
            Duration::from_millis(150),
            Duration::from_millis(100),
        ));
        let total_cycles = 4usize; // 4 * 500 ms = 2,000 ms interleaved bursts (> soft_high_water skew)
        let audio_burst_bytes = 500 * AUDIO_BYTES_PER_MS; // 96,000 B (500 ms @ 48k stereo s16le)
        let frames_per_burst = 15u64; // 15 * 33 ms ~= 500 ms

        let vid_out = Arc::new(Mutex::new(Vec::<u64>::new()));
        let aud_bytes_out = Arc::new(Mutex::new(0usize));

        let p_drain = pacer.clone();
        let v_cap = vid_out.clone();
        let a_cap = aud_bytes_out.clone();
        let drain_handle = std::thread::spawn(move || {
            p_drain.run_drain(
                |vf| v_cap.lock().unwrap().push(vf.pts_ms),
                |pcm| *a_cap.lock().unwrap() += pcm.len(),
                |_| {},
            );
        });

        let p_vid = pacer.clone();
        let vid_prod = std::thread::spawn(move || {
            for c in 0..total_cycles {
                for f in 0..frames_per_burst {
                    let pts_ms = (c as u64) * 500 + f * 33;
                    assert!(p_vid.push_video(PacedVideoFrame {
                        pts_ms,
                        pos_ms: pts_ms,
                        frame: Frame {
                            data: Bytes::from_static(&[0, 0, 0, 4, 0x65, 1, 2, 3]),
                            is_idr: f == 0,
                            pts_90khz: pts_ms * 90 + 1,
                        },
                        width: 640,
                        height: 360,
                    }));
                }
            }
            p_vid.mark_video_eof();
        });

        let p_aud = pacer.clone();
        let aud_prod = std::thread::spawn(move || {
            p_aud.mark_audio_connected();
            let burst = vec![0x22u8; audio_burst_bytes];
            for _ in 0..total_cycles {
                assert!(p_aud.push_audio(&burst));
            }
            p_aud.mark_audio_eof();
        });

        vid_prod.join().unwrap();
        aud_prod.join().unwrap();
        drain_handle.join().unwrap();

        assert_eq!(
            *aud_bytes_out.lock().unwrap(),
            total_cycles * audio_burst_bytes
        );
        assert_eq!(
            vid_out.lock().unwrap().len(),
            total_cycles * (frames_per_burst as usize)
        );
    }

    #[test]
    fn av_pacer_prerolls_before_emitting_and_cancels_immediately() {
        let pacer = Arc::new(AvPacer::with_config(
            180,
            180,
            400,
            600,
            80,
            Duration::from_millis(150),
            Duration::from_millis(100),
        ));
        let vid_count = Arc::new(Mutex::new(0usize));
        let aud_bytes = Arc::new(Mutex::new(0usize));

        let p_drain = pacer.clone();
        let v_cnt = vid_count.clone();
        let a_cnt = aud_bytes.clone();
        let drain = std::thread::spawn(move || {
            p_drain.run_drain(
                |_| *v_cnt.lock().unwrap() += 1,
                |pcm| *a_cnt.lock().unwrap() += pcm.len(),
                |_| {},
            );
        });

        // Push only 100 ms (< 180 ms preroll): nothing should emit yet.
        pacer.mark_audio_connected();
        assert!(pacer.push_audio(&vec![1u8; 100 * AUDIO_BYTES_PER_MS]));
        for pts_ms in [0u64, 50, 100] {
            assert!(pacer.push_video(PacedVideoFrame {
                pts_ms,
                pos_ms: pts_ms,
                frame: Frame {
                    data: Bytes::from_static(&[0, 0, 0, 4, 0x65, 1, 2, 3]),
                    is_idr: pts_ms == 0,
                    pts_90khz: pts_ms * 90 + 1,
                },
                width: 640,
                height: 360,
            }));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(*vid_count.lock().unwrap(), 0);
        assert_eq!(*aud_bytes.lock().unwrap(), 0);

        // Push up to >= 180 ms -> preroll releases audio lead (>= 80 ms) + initial frames.
        assert!(pacer.push_audio(&vec![2u8; 120 * AUDIO_BYTES_PER_MS]));
        assert!(pacer.push_video(PacedVideoFrame {
            pts_ms: 200,
            pos_ms: 200,
            frame: Frame {
                data: Bytes::from_static(&[0, 0, 0, 4, 0x41, 1, 2, 3]),
                is_idr: false,
                pts_90khz: 18_001,
            },
            width: 640,
            height: 360,
        }));
        std::thread::sleep(Duration::from_millis(70));
        assert!(*vid_count.lock().unwrap() >= 1);
        assert!(*aud_bytes.lock().unwrap() >= 80 * AUDIO_BYTES_PER_MS);
        pacer.cancel();
        drain.join().unwrap();

        // Real-constant default pacer saturating past HARD_HIGH_WATER_MS (12 s) unblocks <100 ms on cancel.
        let full_pacer = Arc::new(AvPacer::default());
        full_pacer.mark_audio_connected();
        let big_audio = vec![0x33u8; (HARD_HIGH_WATER_MS as usize + 500) * AUDIO_BYTES_PER_MS];
        assert!(full_pacer.push_audio(&big_audio)); // pushes 12.5s when buffer was initially empty
        let p_block = full_pacer.clone();
        let blocker = std::thread::spawn(move || {
            let extra = vec![0x44u8; AUDIO_TICK_BYTES];
            assert!(!p_block.push_audio(&extra));
        });
        std::thread::sleep(Duration::from_millis(25));
        let t0 = Instant::now();
        full_pacer.cancel();
        blocker.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn av_pacer_preserves_sync_across_rebuffer_and_dual_copyts_offset() {
        // 1. Dual-input -copyts seek: video starts at earlier keyframe 9_000 ms, audio starts at 10_000 ms.
        let pacer = Arc::new(
            AvPacer::with_config(
                100,
                100,
                4_000,
                8_000,
                40,
                Duration::from_millis(100),
                Duration::from_millis(50),
            )
            .with_origin(10_000),
        );
        pacer.mark_audio_connected();
        // Audio provides 300 ms tagged 0x55 starting at audio_origin_ms = 10_000 ms.
        assert!(pacer.push_audio(&vec![0x55u8; 300 * AUDIO_BYTES_PER_MS]));
        // Video keyframe at 9_000 ms .. 10_200 ms.
        for ms in [9_000u64, 9_500, 10_000, 10_150, 10_300] {
            assert!(pacer.push_video(PacedVideoFrame {
                pts_ms: ms,
                pos_ms: ms,
                frame: Frame {
                    data: Bytes::from_static(&[0, 0, 0, 4, 0x65, 1, 2, 3]),
                    is_idr: ms == 9_000,
                    pts_90khz: ms * 90 + 1,
                },
                width: 640,
                height: 360,
            }));
        }
        pacer.mark_video_eof();
        pacer.mark_audio_eof();

        let events = Arc::new(Mutex::new(Vec::<(&'static str, u64)>::new()));
        let ev_v = events.clone();
        let ev_a = events.clone();
        pacer.run_drain(
            |vf| ev_v.lock().unwrap().push(("v", vf.pts_ms)),
            |pcm| {
                let mut g = ev_a.lock().unwrap();
                let ms = (pcm.len() / AUDIO_BYTES_PER_MS) as u64;
                g.push(("a", ms));
            },
            |_| {},
        );
        let log = events.lock().unwrap();
        let first_audio_idx = log.iter().position(|(k, _)| *k == "a").unwrap();
        let v_at_10000_idx = log
            .iter()
            .position(|(k, ms)| *k == "v" && *ms == 10_000)
            .unwrap();
        let v_at_9500_idx = log
            .iter()
            .position(|(k, ms)| *k == "v" && *ms == 9_500)
            .unwrap();
        // Audio at 10_000 ms must NOT emit while playing 9_000..9_500 ms video!
        assert!(first_audio_idx > v_at_9500_idx);
        assert!(first_audio_idx <= v_at_10000_idx + 2);

        // 2. Rebuffer snapping: if audio lagged behind video PTS across a stall, re-buffering drops stale audio bytes.
        let rebuf_pacer = Arc::new(AvPacer::with_config(
            100,
            100,
            4_000,
            8_000,
            0,
            Duration::from_millis(50),
            Duration::from_millis(30),
        ));
        rebuf_pacer.mark_audio_connected();
        // Push >= 100 ms preroll so Playing begins, then starve to trigger rebuffer.
        assert!(rebuf_pacer.push_audio(&vec![0x11u8; 100 * AUDIO_BYTES_PER_MS]));
        for ms in [0u64, 100, 120] {
            assert!(rebuf_pacer.push_video(PacedVideoFrame {
                pts_ms: ms,
                pos_ms: ms,
                frame: Frame {
                    data: Bytes::from_static(&[0, 0, 0, 4, 0x65, 1, 2, 3]),
                    is_idr: ms == 0,
                    pts_90khz: ms * 90 + 1,
                },
                width: 640,
                height: 360,
            }));
        }
        let saw_rebuf = Arc::new(AtomicBool::new(false));
        let aud_bytes_total = Arc::new(Mutex::new(0usize));
        let sr = saw_rebuf.clone();
        let ab = aud_bytes_total.clone();
        let rp = rebuf_pacer.clone();
        let h = std::thread::spawn(move || {
            rp.run_drain(
                |_| {},
                |pcm| *ab.lock().unwrap() += pcm.len(),
                |flag| {
                    if flag {
                        sr.store(true, Ordering::Release);
                    }
                },
            );
        });
        // Trigger rebuffer due to audio/video starvation, then push a jump: video at 600 ms and audio covering 100..800 ms.
        for _ in 0..40 {
            if sr_wait(&saw_rebuf) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_rebuf.load(Ordering::Acquire));
        assert!(rebuf_pacer.push_video(PacedVideoFrame {
            pts_ms: 600,
            pos_ms: 600,
            frame: Frame {
                data: Bytes::from_static(&[0, 0, 0, 4, 0x65, 1, 2, 3]),
                is_idr: true,
                pts_90khz: 54_001,
            },
            width: 640,
            height: 360,
        }));
        assert!(rebuf_pacer.push_video(PacedVideoFrame {
            pts_ms: 720,
            pos_ms: 720,
            frame: Frame {
                data: Bytes::from_static(&[0, 0, 0, 4, 0x41, 1, 2, 3]),
                is_idr: false,
                pts_90khz: 64_801,
            },
            width: 640,
            height: 360,
        }));
        assert!(rebuf_pacer.push_audio(&vec![0x22u8; 700 * AUDIO_BYTES_PER_MS]));
        rebuf_pacer.mark_video_eof();
        rebuf_pacer.mark_audio_eof();
        h.join().unwrap();
        // ~500 ms of stale audio before 600 ms should have been skipped (total pushed 800 ms; emitted <= 350 ms).
        let emitted = *aud_bytes_total.lock().unwrap();
        assert!(emitted <= 350 * AUDIO_BYTES_PER_MS, "emitted={emitted}");
    }

    fn sr_wait(flag: &AtomicBool) -> bool {
        flag.load(Ordering::Acquire)
    }
}
