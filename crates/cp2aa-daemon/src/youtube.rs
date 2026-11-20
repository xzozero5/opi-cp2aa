//! Clean-room built-in YouTube engine (`youtubei/v1/search` + `yt-dlp` + `ffmpeg` + `zune-jpeg`)
//! for `OPi-CP2AA v0.8.0`.
//!
//! Zero companion APK required:
//! - Monitors `/proc/net/route` (`/proc/net/ipv6_route`) every `3s` for `BT Tethering` (`bnep*`) vs
//!   `Wi-Fi Hotspot` (`wlan0` STA) vs `Offline`.
//! - Searches YouTube via InnerTube (`youtubei/v1/search`, fallback `yt-dlp --js-runtimes node`) and
//!   decodes `mqdefault.jpg` thumbnails (`zune-jpeg`) into packed `144x81` RGB buffers.
//! - Extracts playback URLs (`yt-dlp --js-runtimes node --no-playlist -J`), preferring progressive
//!   `format_id == "18"` (`avc1.42` <= 360p) with `-c:v copy` (`360p Zero-Copy`) on `bnep0`/`Auto`/
//!   `360p`, or real-time `libx264` Baseline (`-bf 0 -g 50`) for `480p` / non-Baseline streams.
//! - Streams `-f flv pipe:1` + `-f s16le -ar 48000 -ac 2 unix:/run/cp2aa/yt_audio_<pid>.sock`,
//!   normalizing 1..4-byte AVCC NALs into 4-byte AVCC with cached `SPS`/`PPS` on every IDR, and
//!   performing atomic IDR-synchronized switches between the 5s HUD overlay (`TestPattern`) and
//!   fullscreen YouTube playback (`VideoSource::Youtube`).

use aa_sink::{AaBridgeHandle, AaInputCmd};
use anyhow::{anyhow, bail, Context, Result};
use bridge_core::ring::{Frame, VideoRing, VideoSource};
use bridge_core::AudioRing;
use bytes::{BufMut, Bytes, BytesMut};
use carplay_target::h264::{parse_sps, NalType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{self, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use zune_jpeg::JpegDecoder;

pub const YT_THUMB_W: usize = 144;
pub const YT_THUMB_H: usize = 81;

const YT_DLP_RELEASE_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp";
const DATA_YT_DLP_PATH: &str = "/data/bin/yt-dlp";
const DATA_YT_DLP_TMP_PATH: &str = "/data/bin/yt-dlp.tmp";
const ROM_YT_DLP_PATH: &str = "/usr/share/cp2aa/yt-dlp";
const PYTHON3_PATH: &str = "/usr/bin/python3";
const INNERTUBE_SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const SEARCH_LIMIT: usize = 8;
const ROUTE_POLL_INTERVAL: Duration = Duration::from_secs(3);
const OVERLAY_AUTO_HIDE_DELAY: Duration = Duration::from_secs(5);
const MAX_FLV_TAG_BYTES: usize = 8 * 1024 * 1024;
const AUDIO_READ_CHUNK_BYTES: usize = 3840; // 20 ms of 48 kHz stereo s16le
const USER_AGENT_WEB: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DENO_BIN_PATH: &str = "/usr/local/bin/deno";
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedMedia {
    pub video_id: Option<String>,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub duration_ms: u64,
    pub stream: SelectedStream,
}

#[derive(Default)]
struct FullscreenSync {
    overlay_until: Option<Instant>,
    awaiting_idr: bool,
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

struct ActivePlayback {
    url: String,
    extracted: Option<ExtractedMedia>,
    extracted_at: Option<Instant>,
}

struct EngineCore {
    state: Mutex<YoutubeState>,
    fullscreen_flag: AtomicBool,
    fullscreen_sync: Mutex<FullscreenSync>,
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    stop: Arc<AtomicBool>,
    play_gen: AtomicU64,
    active_child: Mutex<ActiveChild>,
    playback: Mutex<Option<ActivePlayback>>,
    pts_base_90khz: AtomicU64,
    last_pts_90khz: AtomicU64,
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

    fn enter_overlay(&self, reset_timer: bool) {
        let mut sync = self.fullscreen_sync.lock().unwrap();
        sync.awaiting_idr = false;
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
        if self.ring.active_source() == VideoSource::Youtube {
            self.ring.set_active_source(VideoSource::TestPattern);
        }
    }

    fn request_fullscreen_on_next_idr(&self) {
        let mut sync = self.fullscreen_sync.lock().unwrap();
        sync.overlay_until = None;
        sync.awaiting_idr = true;
    }

    fn deliver_video_frame(&self, frame: Frame, position_ms: u64, width: u32, height: u32) {
        {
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
        }

        if self.fullscreen_flag.load(Ordering::Acquire) {
            self.ring.push_from(VideoSource::Youtube, frame);
            self.state.lock().unwrap().frames_forwarded += 1;
            return;
        }

        let mut sync = self.fullscreen_sync.lock().unwrap();
        if !sync.awaiting_idr {
            if let Some(deadline) = sync.overlay_until {
                if Instant::now() >= deadline && self.state.lock().unwrap().playing {
                    sync.overlay_until = None;
                    sync.awaiting_idr = true;
                }
            }
        }
        if sync.awaiting_idr && frame.is_idr {
            self.ring.set_active_source(VideoSource::Youtube);
            self.ring.push_from(VideoSource::Youtube, frame);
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
        self.kill_child_only();
        self.reap_child_and_socket();
        {
            let mut sync = self.fullscreen_sync.lock().unwrap();
            sync.awaiting_idr = false;
            sync.overlay_until = None;
        }
        self.fullscreen_flag.store(false, Ordering::Release);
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
    }
}

struct EngineDropGuard(Arc<EngineCore>);

impl Drop for EngineDropGuard {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.1.notify_all();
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
            fullscreen_sync: Mutex::new(FullscreenSync::default()),
            ring,
            audio_ring,
            aa,
            stop,
            play_gen: AtomicU64::new(0),
            active_child: Mutex::new(ActiveChild {
                owner_gen: 0,
                child: None,
                sock_path: None,
            }),
            playback: Mutex::new(None),
            pts_base_90khz: AtomicU64::new(0),
            last_pts_90khz: AtomicU64::new(0),
            wake: (Mutex::new(()), Condvar::new()),
        });

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<YoutubeCmd>(32);

        let net_core = core.clone();
        std::thread::Builder::new()
            .name("cp2aa-yt-net".into())
            .spawn(move || run_net_monitor(net_core))
            .expect("spawn cp2aa-yt-net");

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
}

pub(crate) fn detect_network_route() -> NetRouteInfo {
    let v4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let v6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let wifi_mode_hotspot = std::fs::read_to_string("/data/wifi_mode")
        .map(|s| s.trim() == "hotspot")
        .unwrap_or(false)
        || Path::new("/run/cp2aa/wpa_supplicant-wlan0.pid").exists();
    let (online, source, dev) = classify_net_route_with_v6(&v4, &v6, wifi_mode_hotspot);
    NetRouteInfo {
        online,
        net_source: source.to_string(),
        route_dev: dev,
    }
}

fn refresh_net_state(core: &EngineCore) -> NetRouteInfo {
    let net = detect_network_route();
    let mut st = core.state.lock().unwrap();
    st.online = net.online;
    st.net_source = net.net_source.clone();
    st.route_dev = net.route_dev.clone();
    net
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
                );
            }
            YoutubeCmd::PlayUrl { url } => match normalize_youtube_target(&url) {
                Ok((vid, normalized_url)) => {
                    start_or_seek_playback(&core, normalized_url, vid, None, None, 0, None, true);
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
                    resume_playback(&core, false);
                    core.enter_overlay(true);
                }
            }
            YoutubeCmd::Pause => {
                if core.state.lock().unwrap().active {
                    pause_playback(&core);
                }
            }
            YoutubeCmd::Resume => {
                if core.state.lock().unwrap().active && !core.state.lock().unwrap().playing {
                    resume_playback(&core, true);
                }
            }
            YoutubeCmd::Stop => {
                core.stop_all();
            }
            YoutubeCmd::SeekRel { delta_ms } => {
                let (active, playing, pos_ms, dur_ms) = {
                    let st = core.state.lock().unwrap();
                    (st.active, st.playing, st.position_ms, st.duration_ms)
                };
                if !active {
                    continue;
                }
                let target_ms = compute_seek_target(pos_ms, delta_ms, dur_ms);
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
                    continue;
                };
                if playing {
                    let (vid, title, channel) = {
                        let st = core.state.lock().unwrap();
                        (st.video_id.clone(), st.title.clone(), st.channel.clone())
                    };
                    start_or_seek_playback(
                        &core,
                        url,
                        vid,
                        title,
                        channel,
                        target_ms,
                        cached.map(|(_, ex)| ex),
                        false,
                    );
                    core.enter_overlay(true);
                } else {
                    core.state.lock().unwrap().position_ms = target_ms;
                }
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
                    resume_playback(&core, false);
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
                        if playing {
                            start_or_seek_playback(
                                &core, url, vid, title, channel, pos_ms, None, true,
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
    core.kill_child_only();
    core.reap_child_and_socket();
    core.enter_overlay(false);
    let mut st = core.state.lock().unwrap();
    st.playing = false;
    st.loading = false;
    st.fullscreen_video = false;
}

fn resume_playback(core: &Arc<EngineCore>, enter_fullscreen_on_ready: bool) {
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
) {
    let my_gen = core.play_gen.fetch_add(1, Ordering::AcqRel) + 1;
    core.kill_child_only();
    core.reap_child_and_socket();
    core.engage_aa_audio();

    {
        let mut pb = core.playback.lock().unwrap();
        *pb = Some(ActivePlayback {
            url: url.clone(),
            extracted: cached_extract.clone(),
            extracted_at: cached_extract.as_ref().map(|_| Instant::now()),
        });
    }

    {
        let mut sync = core.fullscreen_sync.lock().unwrap();
        sync.awaiting_idr = enter_fullscreen_on_ready;
        sync.overlay_until =
            (!enter_fullscreen_on_ready).then(|| Instant::now() + OVERLAY_AUTO_HIDE_DELAY);
    }
    core.fullscreen_flag.store(false, Ordering::Release);
    if core.ring.active_source() == VideoSource::Youtube {
        core.ring.set_active_source(VideoSource::TestPattern);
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

fn run_playback_worker(
    core: Arc<EngineCore>,
    my_gen: u64,
    url: String,
    start_ms: u64,
    cached_extract: Option<ExtractedMedia>,
) {
    let net = refresh_net_state(&core);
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
    if let Err(msg) = require_online_route(&net) {
        if is_gen_current(&core, my_gen) {
            tracing::warn!("youtube playback aborted: offline");
            core.state.lock().unwrap().last_error = Some(msg.into());
            core.stop_all();
        }
        return;
    }

    let quality = core.state.lock().unwrap().quality;
    let is_bnep = net
        .route_dev
        .as_deref()
        .is_some_and(|d| d.starts_with("bnep"));

    let extracted = match cached_extract {
        Some(ex) => ex,
        None => match extract_stream(&core, my_gen, &url, quality, is_bnep) {
            Ok(ex) => ex,
            Err(e) => {
                if is_gen_current(&core, my_gen) {
                    tracing::warn!("youtube extract failed: {e:#}");
                    core.state.lock().unwrap().last_error = Some(format!("{e:#}"));
                    core.stop_all();
                }
                return;
            }
        },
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

    let ffmpeg_args = build_ffmpeg_args(&extracted.stream, &sock_path, start_ms);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(&ffmpeg_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&sock_path);
            if is_gen_current(&core, my_gen) {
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
        std::thread::Builder::new()
            .name(format!("cp2aa-yt-audio-{my_gen}"))
            .spawn(move || run_audio_socket_reader(audio_core, my_gen, listener))
            .ok()
    };
    #[cfg(not(unix))]
    let audio_join: Option<std::thread::JoinHandle<()>> = None;

    let stderr_tail = stderr.map(|err_pipe| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err_pipe.take(8192).read_to_string(&mut s);
            s
        })
    });

    let stream_res = read_flv_stream(&core, my_gen, stdout, start_ms);
    if is_gen_current(&core, my_gen) {
        if let Err(e) = stream_res {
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
            tracing::warn!("youtube stream error: {msg}");
            core.state.lock().unwrap().last_error = Some(msg);
        }
        // Only the winning generation tears down active playback on EOF/error.
        core.stop_all();
    } else {
        core.reap_if_gen(my_gen);
    }
    if let Some(j) = audio_join {
        let _ = j.join();
    }
}

#[cfg(unix)]
fn run_audio_socket_reader(core: Arc<EngineCore>, my_gen: u64, listener: UnixListener) {
    let _ = listener.set_nonblocking(true);
    let stream = loop {
        if !is_gen_current(&core, my_gen) {
            return;
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return,
        }
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut reader = stream;
    let mut buf = [0u8; AUDIO_READ_CHUNK_BYTES];
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;

    while is_gen_current(&core, my_gen) {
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
                    core.audio_ring.push_media_48k_stereo_s16le(&carry);
                    carry_len = 0;
                    offset = need;
                }
                let rem = n - offset;
                let aligned = rem & !3;
                if aligned > 0 {
                    core.audio_ring
                        .push_media_48k_stereo_s16le(&buf[offset..offset + aligned]);
                }
                let tail = rem - aligned;
                if tail > 0 {
                    carry[..tail].copy_from_slice(&buf[offset + aligned..n]);
                    carry_len = tail;
                }
                core.state.lock().unwrap().audio_chunks_forwarded += 1;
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
}

fn read_flv_stream<R: Read>(
    core: &Arc<EngineCore>,
    my_gen: u64,
    reader: R,
    seek_start_ms: u64,
) -> Result<()> {
    let mut br = BufReader::with_capacity(64 * 1024, reader);
    read_flv_header(&mut br)?;
    let mut normalizer = AvcAuNormalizer::default();
    let prev_last = core.last_pts_90khz.load(Ordering::Acquire);
    let base_pts = prev_last.saturating_add(3_000);
    core.pts_base_90khz.store(base_pts, Ordering::Release);

    while is_gen_current(core, my_gen) {
        let Some((tag_type, tag_ms, payload)) = read_next_flv_tag(&mut br)? else {
            break;
        };
        if tag_type != 9 || payload.is_empty() {
            continue;
        }
        let pts_90khz = base_pts
            .saturating_add(u64::from(tag_ms).saturating_mul(90))
            .max(
                core.last_pts_90khz
                    .load(Ordering::Acquire)
                    .saturating_add(1),
            );
        if let Some(frame) = normalizer.on_video_tag(&payload, pts_90khz)? {
            core.last_pts_90khz.store(pts_90khz, Ordering::Release);
            let pos_ms = seek_start_ms.saturating_add(u64::from(tag_ms));
            core.deliver_video_frame(frame, pos_ms, normalizer.width, normalizer.height);
        }
    }
    Ok(())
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

fn spawn_search_worker(core: Arc<EngineCore>, query: String) {
    let net = refresh_net_state(&core);
    spawn_search_worker_with_net(core, query, net);
}

fn spawn_search_worker_with_net(core: Arc<EngineCore>, query: String, net: NetRouteInfo) {
    let q = query.trim().to_string();
    if q.is_empty() {
        return;
    }
    if let Err(msg) = require_online_route(&net) {
        let mut st = core.state.lock().unwrap();
        st.query = q;
        st.searching = false;
        st.last_error = Some(msg.into());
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
            let res = perform_youtube_search(&q, SEARCH_LIMIT);
            let mut st = core.state.lock().unwrap();
            st.searching = false;
            match res {
                Ok(items) => {
                    st.results = items;
                    st.last_error = None;
                }
                Err(e) => {
                    tracing::warn!("youtube search failed: {e:#}");
                    st.last_error = Some(format!("search failed: {e:#}"));
                }
            }
        })
        .ok();
}

fn spawn_update_worker(core: Arc<EngineCore>) {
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
            let res = update_yt_dlp_binary();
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

fn update_yt_dlp_binary() -> Result<String> {
    let tmp = Path::new(DATA_YT_DLP_TMP_PATH);
    let dst = Path::new(DATA_YT_DLP_PATH);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).context("create /data/bin")?;
    }
    let _ = std::fs::remove_file(tmp);

    let out = Command::new("curl")
        .args([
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
        ])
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

fn run_yt_dlp_json(core: &EngineCore, my_gen: u64, extra_args: &[&str]) -> Result<Value> {
    let (prog, mut prefix) = resolve_yt_dlp_invocation();
    let mut args = Vec::with_capacity(prefix.len() + extra_args.len());
    args.append(&mut prefix);
    for a in extra_args {
        args.push((*a).to_string());
    }

    let mut child = Command::new(&prog)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {prog}"))?;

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

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if !is_gen_current(core, my_gen) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("playback cancelled");
        }
        match child.try_wait()? {
            Some(st) => break st,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("yt-dlp timed out");
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    if !status.success() {
        let msg = String::from_utf8_lossy(&stderr);
        bail!("yt-dlp exited {}: {}", status, msg.trim());
    }
    serde_json::from_slice(&stdout).context("parse yt-dlp JSON output")
}

fn extract_stream(
    core: &EngineCore,
    my_gen: u64,
    url: &str,
    quality: YoutubeQuality,
    is_bnep: bool,
) -> Result<ExtractedMedia> {
    let js_runtime = resolve_js_runtime_arg();
    let info = run_yt_dlp_json(
        core,
        my_gen,
        &[
            "--js-runtimes",
            &js_runtime,
            "--no-playlist",
            "--no-warnings",
            "-J",
            "--",
            url,
        ],
    )?;
    let stream = select_stream_format(&info, quality, is_bnep)?;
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
    let duration_ms = info
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0 && d.is_finite())
        .map(|d| (d * 1000.0).round() as u64)
        .unwrap_or(0);
    Ok(ExtractedMedia {
        video_id,
        title,
        channel,
        duration_ms,
        stream,
    })
}

fn perform_youtube_search(query: &str, limit: usize) -> Result<Vec<YoutubeItem>> {
    let mut items = match innertube_search_curl(query, limit) {
        Ok(list) if !list.is_empty() => list,
        Ok(_) => {
            tracing::warn!("youtubei search returned 0 items, trying yt-dlp fallback");
            ytdlp_search_fallback(query, limit)?
        }
        Err(e) => {
            tracing::warn!("youtubei search failed, trying yt-dlp fallback: {e:#}");
            ytdlp_search_fallback(query, limit)?
        }
    };
    populate_thumbnails(&mut items);
    Ok(items)
}

fn innertube_search_curl(query: &str, limit: usize) -> Result<Vec<YoutubeItem>> {
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20241120.00.00",
                "hl": "en",
                "gl": "TH"
            }
        },
        "query": query
    });
    let body = serde_json::to_vec(&payload)?;
    let mut child = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "8",
            "--max-time",
            "12",
            "-H",
            "Content-Type: application/json",
            "-H",
            "X-YouTube-Client-Name: 1",
            "-H",
            "X-YouTube-Client-Version: 2.20241120.00.00",
            "-A",
            USER_AGENT_WEB,
            "-d",
            "@-",
            INNERTUBE_SEARCH_URL,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn curl for youtubei search")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&body)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("youtubei curl failed: {}", err.trim());
    }
    parse_innertube_search(&out.stdout, limit)
}

fn ytdlp_search_fallback(query: &str, limit: usize) -> Result<Vec<YoutubeItem>> {
    let (prog, mut prefix) = resolve_yt_dlp_invocation();
    let js_runtime = resolve_js_runtime_arg();
    let spec = format!("ytsearch{limit}:{query}");
    let mut args = Vec::new();
    args.append(&mut prefix);
    args.extend(
        [
            "--js-runtimes",
            &js_runtime,
            "--flat-playlist",
            "--no-warnings",
            "-J",
            "--",
            &spec,
        ]
        .into_iter()
        .map(String::from),
    );
    let out = Command::new(&prog)
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("spawn {prog} search fallback"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("yt-dlp search failed: {}", err.trim());
    }
    parse_ytdlp_search(&out.stdout, limit)
}

fn populate_thumbnails(items: &mut [YoutubeItem]) {
    std::thread::scope(|s| {
        let handles: Vec<_> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| is_valid_video_id(&item.video_id))
            .map(|(idx, item)| {
                let vid = item.video_id.clone();
                s.spawn(move || (idx, fetch_and_decode_thumb(&vid).ok()))
            })
            .collect();
        for h in handles {
            if let Ok((idx, Some(thumb))) = h.join() {
                if let Some(item) = items.get_mut(idx) {
                    item.thumb_rgb = Some(Arc::new(thumb));
                }
            }
        }
    });
}

fn fetch_and_decode_thumb(video_id: &str) -> Result<(u32, u32, Vec<u8>)> {
    if !is_valid_video_id(video_id) {
        bail!("invalid video_id for thumbnail");
    }
    let url = format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg");
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "5",
            "--max-time",
            "8",
            "-A",
            USER_AGENT_WEB,
            &url,
        ])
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
        if iface.starts_with("bnep") {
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

    for line in proc_net_ipv6_route.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        let dest = cols[0];
        let plen = cols[1];
        let flags = u32::from_str_radix(cols[8], 16).unwrap_or(0);
        let iface = cols[9];
        if dest == "00000000000000000000000000000000" && plen == "00" && (flags & 1) != 0 {
            if iface.starts_with("bnep") {
                return (true, "BT Tethering", Some(iface.to_string()));
            }
            if iface == "wlan0" && wifi_mode_hotspot {
                return (true, "Wi-Fi Hotspot", Some(iface.to_string()));
            }
        }
    }

    (false, "Offline", None)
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

    let prefer_zero_copy_360 = is_bnep && quality == YoutubeQuality::Auto
        || matches!(quality, YoutubeQuality::Auto | YoutubeQuality::Smooth360p);

    if prefer_zero_copy_360 {
        if let Some(f18) = candidates
            .iter()
            .find(|c| c.format_id == "18" && c.has_video() && c.has_audio())
        {
            return Ok(SelectedStream {
                video_url: f18.url.to_string(),
                audio_url: None,
                zero_copy: true,
                width: if f18.width > 0 { f18.width } else { 640 },
                height: if f18.height > 0 { f18.height } else { 360 },
                codec_label: "360p Zero-Copy".into(),
                video_headers: f18.headers.clone(),
                audio_headers: Vec::new(),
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
                zero_copy: true,
                width: bp.width,
                height: bp.height,
                codec_label: "360p Zero-Copy".into(),
                video_headers: bp.headers.clone(),
                audio_headers: Vec::new(),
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
            let zero_copy = m.is_h264_baseline();
            return Ok(SelectedStream {
                video_url: m.url.to_string(),
                audio_url: None,
                zero_copy,
                width: m.width,
                height: m.height,
                codec_label: if zero_copy {
                    "480p Zero-Copy".into()
                } else {
                    "480p x264".into()
                },
                video_headers: m.headers.clone(),
                audio_headers: Vec::new(),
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
            let zero_copy = vid.is_h264_baseline() && vid.height <= 480;
            let codec_label = if zero_copy {
                format!("{}p Zero-Copy", vid.height)
            } else {
                format!("{}p x264", vid.height)
            };
            return Ok(SelectedStream {
                video_url: vid.url.to_string(),
                audio_url: Some(aud.url.to_string()),
                zero_copy,
                width: vid.width,
                height: vid.height,
                codec_label,
                video_headers: vid.headers.clone(),
                audio_headers: aud.headers.clone(),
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
        let zero_copy =
            muxed.format_id == "18" || (muxed.is_h264_baseline() && muxed.height <= 480);
        let h = if muxed.height > 0 { muxed.height } else { 360 };
        let w = if muxed.width > 0 { muxed.width } else { 640 };
        return Ok(SelectedStream {
            video_url: muxed.url.to_string(),
            audio_url: None,
            zero_copy,
            width: w,
            height: h,
            codec_label: if zero_copy {
                format!("{h}p Zero-Copy")
            } else {
                format!("{h}p x264")
            },
            video_headers: muxed.headers.clone(),
            audio_headers: Vec::new(),
        });
    }

    if let Some(top_url) = info
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    {
        let vcodec = info.get("vcodec").and_then(Value::as_str).unwrap_or("");
        let h = info.get("height").and_then(Value::as_u64).unwrap_or(360) as u32;
        let w = info.get("width").and_then(Value::as_u64).unwrap_or(640) as u32;
        let zero_copy = vcodec.starts_with("avc1.42") && h <= 480;
        return Ok(SelectedStream {
            video_url: top_url.to_string(),
            audio_url: None,
            zero_copy,
            width: w,
            height: h,
            codec_label: if zero_copy {
                format!("{h}p Zero-Copy")
            } else {
                format!("{h}p x264")
            },
            video_headers: top_headers,
            audio_headers: Vec::new(),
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

fn push_input_args(args: &mut Vec<String>, url: &str, headers: &[(String, String)], seek_ms: u64) {
    let (ua, hdrs) = format_ffmpeg_headers(headers);
    if let Some(ua) = ua {
        args.push("-user_agent".into());
        args.push(ua);
    }
    if let Some(hdrs) = hdrs {
        args.push("-headers".into());
        args.push(hdrs);
    }
    if seek_ms > 0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", (seek_ms as f64) / 1000.0));
    }
    args.extend(
        [
            "-re",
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
    let mut args = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
    ];
    push_input_args(&mut args, &stream.video_url, &stream.video_headers, seek_ms);
    if let Some(ref audio_url) = stream.audio_url {
        push_input_args(&mut args, audio_url, &stream.audio_headers, seek_ms);
        args.extend(
            ["-map", "0:v:0", "-map", "1:a:0"]
                .into_iter()
                .map(String::from),
        );
    } else {
        args.extend(
            ["-map", "0:v:0", "-map", "0:a:0?"]
                .into_iter()
                .map(String::from),
        );
    }

    if stream.zero_copy {
        args.extend(
            ["-c:v", "copy", "-an", "-f", "flv", "pipe:1"]
                .into_iter()
                .map(String::from),
        );
    } else {
        args.extend(
            [
                "-vf",
                "scale='min(854,iw)':-2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "baseline",
                "-level",
                "3.1",
                "-bf",
                "0",
                "-g",
                "50",
                "-pix_fmt",
                "yuv420p",
                "-b:v",
                "1400k",
                "-maxrate",
                "1600k",
                "-bufsize",
                "3200k",
                "-an",
                "-f",
                "flv",
                "pipe:1",
            ]
            .into_iter()
            .map(String::from),
        );
    }

    args.extend(
        [
            "-vn",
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
    fn format_selector_prefers_format_18_zero_copy_on_auto_360p_and_480p_transcode() {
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
        assert!(auto_bnep.zero_copy);
        assert!(auto_bnep.audio_url.is_none());
        assert_eq!(auto_bnep.codec_label, "360p Zero-Copy");
        assert_eq!(auto_bnep.video_url, "https://cdn.example/18.mp4");

        let smooth_360 = select_stream_format(&info, YoutubeQuality::Smooth360p, false).unwrap();
        assert!(smooth_360.zero_copy);
        assert_eq!(smooth_360.height, 360);

        let sharp_480 = select_stream_format(&info, YoutubeQuality::Sharp480p, false).unwrap();
        assert!(!sharp_480.zero_copy);
        assert_eq!(sharp_480.video_url, "https://cdn.example/135.mp4");
        assert_eq!(
            sharp_480.audio_url.as_deref(),
            Some("https://cdn.example/140.m4a")
        );
        assert_eq!(sharp_480.codec_label, "480p x264");
    }

    #[test]
    fn ffmpeg_args_and_header_forwarding_sanitize_crlf_and_include_unix_audio() {
        let stream = SelectedStream {
            video_url: "https://cdn.example/v.mp4".into(),
            audio_url: None,
            zero_copy: true,
            width: 640,
            height: 360,
            codec_label: "360p Zero-Copy".into(),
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
        assert!(args.contains(&"-re".to_string()));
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
        assert!(t_args.windows(2).any(|w| w == ["-profile:v", "baseline"]));
        assert!(t_args.windows(2).any(|w| w == ["-bf", "0"]));
        assert!(t_args.windows(2).any(|w| w == ["-g", "50"]));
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
    fn thumbnail_box_resize_produces_exact_144x81_rgb() {
        let mut src = vec![0u8; 320 * 180 * 3];
        for px in src.chunks_exact_mut(3) {
            px[0] = 200;
            px[1] = 100;
            px[2] = 50;
        }
        let dst = resize_rgb_box(&src, 320, 180, YT_THUMB_W, YT_THUMB_H);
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

    #[test]
    fn offline_fast_fail_guard_sets_tethering_hint_without_spawning() {
        let offline = NetRouteInfo {
            online: false,
            net_source: "Offline".into(),
            route_dev: None,
        };
        assert_eq!(
            require_online_route(&offline),
            Err("No internet — turn on Bluetooth Tethering on phone")
        );

        let online = NetRouteInfo {
            online: true,
            net_source: "BT Tethering".into(),
            route_dev: Some("bnep0".into()),
        };
        assert_eq!(require_online_route(&online), Ok(()));

        let ring = VideoRing::new(8);
        let audio = AudioRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = YoutubeHandle::spawn_youtube_engine(ring, audio, None, stop.clone());

        // Search offline must fail fast cleanly without spawning curl/yt-dlp.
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

        // Playback worker offline must fail fast and clean up active/loading state.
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

        stop.store(true, Ordering::Release);
    }
}
