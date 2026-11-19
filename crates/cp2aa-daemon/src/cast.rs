//! Direct Cast TCP receiver (`0xC2AA` wire framing on `0.0.0.0:5290`) for Android Companion
//! Mode 1 (Screen-Off YouTube Cast) and Mode 2 (Screen Mirror + OLED Blackout).
//!
//! Normalizes incoming H.264 Annex-B or AVCC NAL streams (`bframes=0`), caches latest `SPS`/`PPS`
//! parameter sets before IDRs, arbitrates [`VideoRing`] ownership via [`VideoSource::DirectCast`],
//! forwards `48 kHz` stereo `s16le` PCM into [`AudioRing`], and streams reverse JSON control
//! commands (`touch`, playback transport, `play_url`, `search`) back to the phone.

use aa_sink::{AaBridgeHandle, AaInputCmd};
use anyhow::{bail, Result};
use bridge_core::ring::{Frame, VideoRing, VideoSource};
use bridge_core::AudioRing;
use bytes::Bytes;
use carplay_target::h264::{split_annexb, to_avcc, NalType};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub const DEFAULT_DIRECT_CAST_PORT: u16 = 5290;
pub const CAST_MAGIC: u16 = 0xC2AA;
pub const CAST_HEADER_LEN: usize = 16;
pub const MAX_CAST_PAYLOAD: usize = 2_097_152;

pub const KIND_METADATA: u8 = 0x01;
pub const KIND_VIDEO_H264: u8 = 0x02;
pub const KIND_AUDIO_PCM: u8 = 0x03;
pub const KIND_KEEPALIVE: u8 = 0x04;
pub const KIND_CONTROL_CMD: u8 = 0x10;

pub const FLAG_IDR: u8 = 0x01;
pub const FLAG_CODEC_CONFIG: u8 = 0x02;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CastResultItem {
    #[serde(default)]
    pub video_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub duration: String,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct CastState {
    pub streaming: bool,
    pub mode: Option<String>,
    pub peer: Option<String>,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub duration_ms: u64,
    pub position_ms: u64,
    pub playing: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames_forwarded: u64,
    pub audio_chunks_forwarded: u64,
    pub results: Vec<CastResultItem>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct CastMetaUpdate {
    mode: Option<String>,
    title: Option<String>,
    channel: Option<String>,
    duration_ms: Option<u64>,
    position_ms: Option<u64>,
    playing: Option<bool>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
    results: Option<Vec<CastResultItem>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TouchAction {
    Down,
    Move,
    Up,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum CastCmd {
    Touch { action: TouchAction, x: f64, y: f64 },
    PlayPause,
    Play,
    Pause,
    Stop,
    SeekRel { delta_ms: i64 },
    SeekTo { position_ms: u64 },
    PlayUrl { url: String },
    Search { query: String },
}

#[derive(Clone)]
pub struct CastHandle {
    state: Arc<Mutex<CastState>>,
    streaming: Arc<AtomicBool>,
    active_conn_id: Arc<AtomicU64>,
    next_conn_id: Arc<AtomicU64>,
    active_tx: Arc<Mutex<Option<mpsc::SyncSender<Vec<u8>>>>>,
    bound_addr: SocketAddr,
}

impl CastHandle {
    pub fn status(&self) -> CastState {
        self.state.lock().unwrap().clone()
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn send_cmd(&self, cmd: CastCmd) -> Result<(), String> {
        let json = serde_json::to_vec(&cmd).map_err(|e| format!("encode cast cmd: {e}"))?;
        let pkt = encode_frame(KIND_CONTROL_CMD, 0, 0, &json)
            .map_err(|e| format!("frame cast cmd: {e:#}"))?;
        let tx = self.active_tx.lock().unwrap().clone();
        match tx {
            Some(sender) => sender
                .try_send(pkt)
                .map_err(|_| "cast control queue full".to_string()),
            None => Err("no companion cast client connected".to_string()),
        }
    }
}

/// Encode a single 16-byte Big-Endian `0xC2AA` wire frame.
pub fn encode_frame(kind: u8, flags: u8, pts_us: u64, payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > MAX_CAST_PAYLOAD {
        bail!(
            "cast payload {} exceeds max {}",
            payload.len(),
            MAX_CAST_PAYLOAD
        );
    }
    let mut out = Vec::with_capacity(CAST_HEADER_LEN + payload.len());
    out.extend_from_slice(&CAST_MAGIC.to_be_bytes());
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Read one `0xC2AA` wire frame from `stream`. Returns `Ok(None)` on clean EOF.
pub fn read_frame(
    stream: &mut TcpStream,
    stop: &AtomicBool,
) -> io::Result<Option<(u8, u8, u64, Bytes)>> {
    read_frame_until(stream, || stop.load(Ordering::Relaxed))
}

fn read_frame_until<F>(
    stream: &mut TcpStream,
    should_stop: F,
) -> io::Result<Option<(u8, u8, u64, Bytes)>>
where
    F: Fn() -> bool + Copy,
{
    let mut hdr = [0u8; CAST_HEADER_LEN];
    if !read_exact_interruptible(stream, &mut hdr, should_stop)? {
        return Ok(None);
    }
    let magic = u16::from_be_bytes([hdr[0], hdr[1]]);
    if magic != CAST_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid cast magic 0x{magic:04x}"),
        ));
    }
    let kind = hdr[2];
    let flags = hdr[3];
    let pts_us = u64::from_be_bytes(hdr[4..12].try_into().unwrap());
    let len = u32::from_be_bytes(hdr[12..16].try_into().unwrap()) as usize;
    if len > MAX_CAST_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cast payload len {len} exceeds {MAX_CAST_PAYLOAD}"),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 && !read_exact_interruptible(stream, &mut payload, should_stop)? {
        return Ok(None);
    }
    Ok(Some((kind, flags, pts_us, Bytes::from(payload))))
}

fn read_exact_interruptible<F>(
    stream: &mut TcpStream,
    mut dst: &mut [u8],
    should_stop: F,
) -> io::Result<bool>
where
    F: Fn() -> bool,
{
    let initial_len = dst.len();
    while !dst.is_empty() {
        if should_stop() {
            return Ok(false);
        }
        match stream.read(dst) {
            Ok(0) => {
                if dst.len() == initial_len {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated cast frame",
                ));
            }
            Ok(n) => dst = &mut dst[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn split_avcc_exact(data: &Bytes) -> Option<Vec<Bytes>> {
    let mut nals = Vec::new();
    let mut off = 0usize;
    while off + 4 <= data.len() {
        let len = u32::from_be_bytes(data[off..off + 4].try_into().ok()?) as usize;
        off += 4;
        if len == 0 || off + len > data.len() {
            return None;
        }
        nals.push(data.slice(off..off + len));
        off += len;
    }
    (off == data.len() && !nals.is_empty()).then_some(nals)
}

fn normalize_h264_nals(payload: &Bytes) -> Vec<Bytes> {
    if payload.starts_with(&[0, 0, 1]) || payload.starts_with(&[0, 0, 0, 1]) {
        split_annexb(payload)
    } else if let Some(nals) = split_avcc_exact(payload) {
        nals
    } else {
        split_annexb(payload)
    }
}

struct H264ParamCache {
    sps: Option<Bytes>,
    pps: Option<Bytes>,
}

impl H264ParamCache {
    fn new() -> Self {
        Self {
            sps: None,
            pps: None,
        }
    }

    /// Normalize a `KIND_VIDEO_H264` payload into an AVCC [`Frame`] for [`VideoRing`], caching
    /// latest `SPS`/`PPS` NALs and prepending them whenever an IDR lacks inline parameter sets.
    fn process(&mut self, flags: u8, pts_us: u64, payload: &Bytes) -> Option<Frame> {
        let nals = normalize_h264_nals(payload);
        if nals.is_empty() {
            return None;
        }
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_vcl = false;
        let mut has_idr = false;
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
                NalType::Idr => {
                    has_vcl = true;
                    has_idr = true;
                }
                NalType::Slice => has_vcl = true,
                NalType::Aud | NalType::Sei | NalType::Other(_) => {}
            }
        }
        let is_idr = (flags & FLAG_IDR != 0) || has_idr;
        if !has_vcl {
            return None;
        }

        let mut out_nals = Vec::with_capacity(nals.len() + 2);
        if is_idr {
            if !has_sps {
                if let Some(ref sps) = self.sps {
                    out_nals.push(sps.clone());
                }
            }
            if !has_pps {
                if let Some(ref pps) = self.pps {
                    out_nals.push(pps.clone());
                }
            }
        }
        for nal in nals {
            if NalType::of(&nal) != NalType::Aud {
                out_nals.push(nal);
            }
        }
        if out_nals.is_empty() {
            return None;
        }
        let pts_90khz = ((u128::from(pts_us) * 9) / 100) as u64;
        Some(Frame {
            data: to_avcc(&out_nals),
            is_idr,
            pts_90khz,
        })
    }
}

pub fn spawn_cast_server(
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    stop: Arc<AtomicBool>,
) -> CastHandle {
    let addr = SocketAddr::from(([0, 0, 0, 0], DEFAULT_DIRECT_CAST_PORT));
    spawn_cast_server_on(addr, ring, audio_ring, aa, stop)
}

pub fn spawn_cast_server_on(
    bind_addr: SocketAddr,
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    stop: Arc<AtomicBool>,
) -> CastHandle {
    let listener = TcpListener::bind(bind_addr).ok();
    let bound_addr = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .unwrap_or(bind_addr);
    if let Some(ref l) = listener {
        let _ = l.set_nonblocking(true);
        tracing::info!(%bound_addr, "direct cast TCP server listening");
    } else {
        tracing::error!(%bind_addr, "failed to bind direct cast TCP server");
    }

    let handle = CastHandle {
        state: Arc::new(Mutex::new(CastState::default())),
        streaming: Arc::new(AtomicBool::new(false)),
        active_conn_id: Arc::new(AtomicU64::new(0)),
        next_conn_id: Arc::new(AtomicU64::new(0)),
        active_tx: Arc::new(Mutex::new(None)),
        bound_addr,
    };

    let accept_handle = handle.clone();
    if let Some(listener) = listener {
        let _ = std::thread::Builder::new()
            .name("cp2aa-cast-accept".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let h = accept_handle.clone();
                            let r = ring.clone();
                            let ar = audio_ring.clone();
                            let a = aa.clone();
                            let st = stop.clone();
                            let _ = std::thread::Builder::new()
                                .name("cp2aa-cast-conn".into())
                                .spawn(move || handle_connection(stream, peer, h, r, ar, a, st));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(e) => {
                            tracing::warn!("cast accept error: {e}");
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                }
            });
    }

    handle
}

struct ConnGuard {
    conn_id: u64,
    handle: CastHandle,
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    conn_stop: Arc<AtomicBool>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.conn_stop.store(true, Ordering::Relaxed);
        if self
            .handle
            .active_conn_id
            .compare_exchange(self.conn_id, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            *self.handle.active_tx.lock().unwrap() = None;
            self.handle.streaming.store(false, Ordering::Relaxed);
            {
                let mut g = self.handle.state.lock().unwrap();
                g.streaming = false;
                g.playing = false;
                g.peer = None;
            }
            self.audio_ring.clear();
            if self.aa.as_ref().is_some_and(AaBridgeHandle::is_streaming) {
                self.ring.set_active_source(VideoSource::AndroidAuto);
                if let Some(ref bridge) = self.aa {
                    bridge.send_input(AaInputCmd::RequestKeyframe);
                }
            } else {
                self.ring.set_active_source(VideoSource::TestPattern);
            }
            tracing::info!(conn_id = self.conn_id, "direct cast session ended");
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    handle: CastHandle,
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    daemon_stop: Arc<AtomicBool>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let conn_id = handle.next_conn_id.fetch_add(1, Ordering::SeqCst) + 1;
    handle.active_conn_id.store(conn_id, Ordering::SeqCst);

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
    *handle.active_tx.lock().unwrap() = Some(tx.clone());

    let conn_stop = Arc::new(AtomicBool::new(false));
    let guard = ConnGuard {
        conn_id,
        handle: handle.clone(),
        ring: ring.clone(),
        audio_ring: audio_ring.clone(),
        aa,
        conn_stop: conn_stop.clone(),
    };

    if let Ok(mut write_stream) = stream.try_clone() {
        let tx_stop = conn_stop.clone();
        let d_stop = daemon_stop.clone();
        let h_active = handle.active_conn_id.clone();
        let _ = std::thread::Builder::new()
            .name("cp2aa-cast-tx".into())
            .spawn(move || {
                while !tx_stop.load(Ordering::Relaxed)
                    && !d_stop.load(Ordering::Relaxed)
                    && h_active.load(Ordering::Relaxed) == conn_id
                {
                    match rx.recv_timeout(Duration::from_millis(150)) {
                        Ok(pkt) => {
                            if write_stream.write_all(&pkt).is_err() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
    }

    ring.set_active_source(VideoSource::DirectCast);
    audio_ring.clear();
    handle.streaming.store(true, Ordering::Relaxed);
    {
        let mut g = handle.state.lock().unwrap();
        *g = CastState {
            streaming: true,
            peer: Some(peer.to_string()),
            ..CastState::default()
        };
    }
    tracing::info!(conn_id, %peer, "direct cast client connected");

    let mut params = H264ParamCache::new();
    while !daemon_stop.load(Ordering::Relaxed)
        && !conn_stop.load(Ordering::Relaxed)
        && handle.active_conn_id.load(Ordering::Relaxed) == conn_id
    {
        let should_stop = || {
            daemon_stop.load(Ordering::Relaxed)
                || conn_stop.load(Ordering::Relaxed)
                || handle.active_conn_id.load(Ordering::Relaxed) != conn_id
        };
        match read_frame_until(&mut stream, should_stop) {
            Ok(Some((kind, flags, pts_us, payload))) => match kind {
                KIND_METADATA => match serde_json::from_slice::<CastMetaUpdate>(&payload) {
                    Ok(meta) => {
                        let mut g = handle.state.lock().unwrap();
                        if meta.mode.is_some() {
                            g.mode = meta.mode;
                        }
                        if meta.title.is_some() {
                            g.title = meta.title;
                        }
                        if meta.channel.is_some() {
                            g.channel = meta.channel;
                        }
                        if let Some(d) = meta.duration_ms {
                            g.duration_ms = d;
                        }
                        if let Some(p) = meta.position_ms {
                            g.position_ms = p;
                        }
                        if let Some(playing) = meta.playing {
                            g.playing = playing;
                        }
                        if let Some(w) = meta.width {
                            g.width = w;
                        }
                        if let Some(h) = meta.height {
                            g.height = h;
                        }
                        if let Some(fps) = meta.fps {
                            g.fps = fps;
                        }
                        if let Some(results) = meta.results {
                            g.results = results;
                        }
                        g.last_error = None;
                    }
                    Err(e) => {
                        handle.state.lock().unwrap().last_error =
                            Some(format!("invalid cast metadata json: {e}"));
                    }
                },
                KIND_VIDEO_H264 => {
                    if let Some(frame) = params.process(flags, pts_us, &payload) {
                        ring.push_from(VideoSource::DirectCast, frame);
                        handle.state.lock().unwrap().frames_forwarded += 1;
                    }
                }
                KIND_AUDIO_PCM => {
                    if !payload.is_empty()
                        && handle.active_conn_id.load(Ordering::Relaxed) == conn_id
                        && ring.active_source() == VideoSource::DirectCast
                    {
                        audio_ring.push_media_48k_stereo_s16le(&payload);
                        handle.state.lock().unwrap().audio_chunks_forwarded += 1;
                    }
                }
                KIND_KEEPALIVE => {
                    if let Ok(pong) = encode_frame(KIND_KEEPALIVE, 0, pts_us, &[]) {
                        let _ = tx.try_send(pong);
                    }
                }
                other => {
                    tracing::debug!(kind = other, "ignoring unknown cast frame kind");
                }
            },
            Ok(None) => break,
            Err(e) => {
                handle.state.lock().unwrap().last_error = Some(e.to_string());
                tracing::warn!(conn_id, %peer, "direct cast read error: {e}");
                break;
            }
        }
    }

    drop(guard);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_wire_encoding_and_decoding_roundtrip() {
        let pkt = encode_frame(
            KIND_VIDEO_H264,
            FLAG_IDR | FLAG_CODEC_CONFIG,
            1_234_567,
            &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88],
        )
        .unwrap();
        assert_eq!(&pkt[0..2], &[0xC2, 0xAA]);
        assert_eq!(pkt[2], KIND_VIDEO_H264);
        assert_eq!(pkt[3], FLAG_IDR | FLAG_CODEC_CONFIG);
        assert_eq!(
            u64::from_be_bytes(pkt[4..12].try_into().unwrap()),
            1_234_567
        );
        assert_eq!(u32::from_be_bytes(pkt[12..16].try_into().unwrap()), 6);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut tx = TcpStream::connect(addr).unwrap();
        let (mut rx, _) = listener.accept().unwrap();
        tx.write_all(&pkt).unwrap();
        drop(tx);

        let stop = AtomicBool::new(false);
        let (kind, flags, pts_us, payload) = read_frame(&mut rx, &stop).unwrap().unwrap();
        assert_eq!(kind, KIND_VIDEO_H264);
        assert_eq!(flags, FLAG_IDR | FLAG_CODEC_CONFIG);
        assert_eq!(pts_us, 1_234_567);
        assert_eq!(&payload[..], &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88]);
        assert!(read_frame(&mut rx, &stop).unwrap().is_none());
    }

    #[test]
    fn h264_cache_converts_annexb_caches_sps_pps_and_prepends_on_idr() {
        let mut cache = H264ParamCache::new();
        let sps_pps_annexb = Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1e, //
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
        ]);
        // Config-only packet populates cache without pushing a non-VCL frame.
        assert!(cache
            .process(FLAG_CODEC_CONFIG, 0, &sps_pps_annexb)
            .is_none());

        // Subsequent IDR without inline SPS/PPS gets cached SPS+PPS prepended as AVCC.
        let idr_only = Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]);
        let frame = cache.process(FLAG_IDR, 100_000, &idr_only).unwrap();
        assert!(frame.is_idr);
        assert_eq!(frame.pts_90khz, 9_000);
        let parsed = split_avcc_exact(&frame.data).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(NalType::of(&parsed[0]), NalType::Sps);
        assert_eq!(NalType::of(&parsed[1]), NalType::Pps);
        assert_eq!(NalType::of(&parsed[2]), NalType::Idr);

        // P-frame stays non-IDR AVCC without duplicating SPS/PPS.
        let p_frame = Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x22]);
        let f_p = cache.process(0, 133_333, &p_frame).unwrap();
        assert!(!f_p.is_idr);
        let p_nals = split_avcc_exact(&f_p.data).unwrap();
        assert_eq!(p_nals.len(), 1);
        assert_eq!(NalType::of(&p_nals[0]), NalType::Slice);
    }

    #[test]
    fn cast_server_streams_metadata_video_audio_commands_and_restores_ring() {
        let ring = VideoRing::new(16);
        let audio_ring = AudioRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = spawn_cast_server_on(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            ring.clone(),
            audio_ring.clone(),
            None,
            stop.clone(),
        );

        let mut client = TcpStream::connect(handle.bound_addr()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // Wait briefly for server accept -> VideoSource::DirectCast preemption.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !handle.is_streaming() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_streaming());
        assert_eq!(ring.active_source(), VideoSource::DirectCast);

        let meta_json = serde_json::json!({
            "mode": "youtube",
            "title": "Test Video",
            "channel": "Demo",
            "duration_ms": 120_000,
            "position_ms": 5_000,
            "playing": true,
            "width": 800,
            "height": 480,
            "fps": 30,
            "results": [{"video_id": "abc", "title": "Res 1", "channel": "Ch", "duration": "2:00"}]
        });
        let meta_pkt = encode_frame(
            KIND_METADATA,
            0,
            0,
            serde_json::to_vec(&meta_json).unwrap().as_slice(),
        )
        .unwrap();
        client.write_all(&meta_pkt).unwrap();

        let idr_pkt = encode_frame(
            KIND_VIDEO_H264,
            FLAG_IDR | FLAG_CODEC_CONFIG,
            1_000_000,
            &[
                0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, //
                0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, //
                0, 0, 0, 1, 0x65, 0x88, 0x84,
            ],
        )
        .unwrap();
        client.write_all(&idr_pkt).unwrap();

        let pcm = [0x10u8, 0x00, 0x20, 0x00, 0x30, 0x00, 0x40, 0x00];
        let aud_pkt = encode_frame(KIND_AUDIO_PCM, 0, 1_000_000, &pcm).unwrap();
        client.write_all(&aud_pkt).unwrap();

        let frame = ring.wait_pop(Duration::from_secs(2)).unwrap();
        assert!(frame.is_idr);
        assert_eq!(frame.pts_90khz, 90_000);

        // Board -> Phone JSON control command roundtrip
        handle
            .send_cmd(CastCmd::Touch {
                action: TouchAction::Down,
                x: 0.25,
                y: 0.75,
            })
            .unwrap();
        let (kind, _, _, cmd_bytes) = read_frame(&mut client, &stop).unwrap().unwrap();
        assert_eq!(kind, KIND_CONTROL_CMD);
        let parsed: serde_json::Value = serde_json::from_slice(&cmd_bytes).unwrap();
        assert_eq!(parsed["cmd"], "touch");
        assert_eq!(parsed["action"], "down");
        assert_eq!(parsed["x"], 0.25);

        let st = handle.status();
        assert_eq!(st.mode.as_deref(), Some("youtube"));
        assert_eq!(st.title.as_deref(), Some("Test Video"));
        assert_eq!(st.frames_forwarded, 1);
        assert_eq!(st.audio_chunks_forwarded, 1);
        assert_eq!(st.results.len(), 1);

        // Disconnect restores TestPattern cleanly.
        drop(client);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while handle.is_streaming() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!handle.is_streaming());
        assert_eq!(ring.active_source(), VideoSource::TestPattern);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn superseded_cast_connection_exits_and_respects_active_source_audio_gate() {
        let ring = VideoRing::new(16);
        let audio_ring = AudioRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = spawn_cast_server_on(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            ring.clone(),
            audio_ring.clone(),
            None,
            stop.clone(),
        );

        let mut c1 = TcpStream::connect(handle.bound_addr()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !handle.is_streaming() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_streaming());

        // Superseding client takes over active_conn_id; c1 must drop cleanly without hanging.
        let c2 = TcpStream::connect(handle.bound_addr()).unwrap();
        c1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut probe = [0u8; 4];
        let eof_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < eof_deadline {
            match c1.read(&mut probe) {
                Ok(0) => break,
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert_eq!(c1.read(&mut probe).unwrap_or(0), 0);

        // If another active source owns VideoRing, Cast PCM does not bleed into AudioRing.
        ring.set_active_source(VideoSource::AndroidAuto);
        let pcm = [0x01u8, 0x02, 0x03, 0x04];
        let aud_pkt = encode_frame(KIND_AUDIO_PCM, 0, 1000, &pcm).unwrap();
        (&c2).write_all(&aud_pkt).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let mut out = Vec::new();
        assert!(!audio_ring.pull_s16be(1, 48_000, &mut out));

        drop(c2);
        stop.store(true, Ordering::Relaxed);
    }
}
