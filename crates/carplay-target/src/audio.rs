//! Bidirectional low-latency PCM audio ring buffer and mixer bridging:
//! 1. **Phone -> Car Speakers (`MainAudio` `type=100` RTP `S16BE`):** mixes Android Auto's
//!    `CH_MEDIA_AUDIO` (`48 kHz` stereo `s16le`) + `CH_GUIDANCE_AUDIO` / `CH_SYSTEM_AUDIO`
//!    (`16 kHz` mono `s16le`, upsampled 3× with navigation ducking) into stereo or mono `S16BE`.
//! 2. **Car Microphone -> Phone (`CH_MIC` `16 kHz` mono `s16le`):** converts incoming CarPlay
//!    microphone RTP (`S16BE` at `8/16/24/32/44.1/48 kHz`, mono or stereo) into `16 kHz` mono
//!    `s16le` chunks whenever Android Auto opens `CH_MIC` (`MEDIA_MICROPHONE_REQUEST`).

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Cap per playback queue at 1,000 ms of 48 kHz stereo (`48_000` frames = `96_000` `i16` samples).
/// Sized above ~500 ms YouTube `itag 18` interleaved audio bursts so bursty media never truncates.
const MAX_SAMPLES_48K_STEREO: usize = 48_000 * 2;
/// Cap mic queue at 250 ms of 16 kHz mono (`4_000` `i16` samples = 8 KiB).
const MAX_MIC_SAMPLES_16K: usize = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub struct AudioStats {
    pub media_frames_buffered: usize,
    pub voice_frames_buffered: usize,
    pub mic_samples_buffered: usize,
    pub media_chunks_in: u64,
    pub voice_chunks_in: u64,
    pub rtp_packets_out: u64,
    pub active_packets_out: u64,
    pub mic_rtp_packets_in: u64,
    pub mic_chunks_out: u64,
}

struct Inner {
    media_48k: VecDeque<i16>,
    voice_48k: VecDeque<i16>,
    mic_16k: VecDeque<i16>,
    last_voice_sample: i16,
    last_sco_rx_sample: i16,
    resample_pos_q16: u64,
    prev_pair: [i16; 2],
    curr_pair: [i16; 2],
    has_curr: bool,
    mic_pos_q16: u64,
    mic_prev: i16,
    mic_has_prev: bool,
    call_mic_primed: bool,
    media_chunks_in: u64,
    voice_chunks_in: u64,
    rtp_packets_out: u64,
    active_packets_out: u64,
    mic_rtp_packets_in: u64,
    mic_chunks_out: u64,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            media_48k: VecDeque::with_capacity(MAX_SAMPLES_48K_STEREO),
            voice_48k: VecDeque::with_capacity(MAX_SAMPLES_48K_STEREO),
            mic_16k: VecDeque::with_capacity(MAX_MIC_SAMPLES_16K),
            last_voice_sample: 0,
            last_sco_rx_sample: 0,
            resample_pos_q16: 0,
            prev_pair: [0, 0],
            curr_pair: [0, 0],
            has_curr: false,
            mic_pos_q16: 0,
            mic_prev: 0,
            mic_has_prev: false,
            call_mic_primed: false,
            media_chunks_in: 0,
            voice_chunks_in: 0,
            rtp_packets_out: 0,
            active_packets_out: 0,
            mic_rtp_packets_in: 0,
            mic_chunks_out: 0,
        }
    }
}

#[derive(Clone, Default)]
pub struct AudioRing {
    inner: Arc<Mutex<Inner>>,
    mic_requested: Arc<AtomicBool>,
    call_active: Arc<AtomicBool>,
}

impl AudioRing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set whether Android Auto (`CH_MIC`) currently wants live microphone capture from the car.
    pub fn set_mic_requested(&self, open: bool) {
        let prev = self.mic_requested.swap(open, Ordering::Relaxed);
        if prev != open {
            let mut g = self.inner.lock().unwrap();
            if !self.is_call_active() {
                g.mic_16k.clear();
                g.mic_pos_q16 = 0;
                g.mic_has_prev = false;
            }
        }
    }

    pub fn is_mic_requested(&self) -> bool {
        self.mic_requested.load(Ordering::Relaxed)
    }

    /// Set whether a Bluetooth HFP SCO VoIP/phone call (e.g. Discord, LINE, GSM) is active.
    pub fn set_call_active(&self, active: bool) {
        let mut g = self.inner.lock().unwrap();
        let prev = self.call_active.swap(active, Ordering::Relaxed);
        if prev != active {
            g.mic_16k.clear();
            g.mic_pos_q16 = 0;
            g.mic_has_prev = false;
            g.last_sco_rx_sample = 0;
            g.call_mic_primed = false;
        }
    }

    pub fn is_call_active(&self) -> bool {
        self.call_active.load(Ordering::Relaxed)
    }

    /// Push 48 kHz stereo signed 16-bit little-endian (`s16le`) PCM from Android Auto `CH_MEDIA_AUDIO`.
    pub fn push_media_48k_stereo_s16le(&self, pcm_le: &[u8]) {
        let frames = pcm_le.len() / 4;
        if frames == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        g.media_chunks_in += 1;
        let incoming_samples = frames * 2;
        if g.media_48k.len() + incoming_samples > MAX_SAMPLES_48K_STEREO {
            let drop_n = (g.media_48k.len() + incoming_samples - MAX_SAMPLES_48K_STEREO)
                .min(g.media_48k.len())
                & !1;
            g.media_48k.drain(..drop_n);
        }
        for chunk in pcm_le[..frames * 4].chunks_exact(4) {
            let l = i16::from_le_bytes([chunk[0], chunk[1]]);
            let r = i16::from_le_bytes([chunk[2], chunk[3]]);
            g.media_48k.push_back(l);
            g.media_48k.push_back(r);
        }
    }

    fn push_voice_upsampled(g: &mut Inner, incoming_stereo_samples: usize) {
        if g.voice_48k.len() + incoming_stereo_samples > MAX_SAMPLES_48K_STEREO {
            let drop_n = (g.voice_48k.len() + incoming_stereo_samples - MAX_SAMPLES_48K_STEREO)
                .min(g.voice_48k.len())
                & !1;
            g.voice_48k.drain(..drop_n);
        }
    }

    /// Push 16 kHz mono signed 16-bit little-endian (`s16le`) PCM from Android Auto
    /// `CH_GUIDANCE_AUDIO` / `CH_SYSTEM_AUDIO`, linearly upsampled 3× to 48 kHz stereo.
    pub fn push_voice_16k_mono_s16le(&self, pcm_le: &[u8]) {
        let samples = pcm_le.len() / 2;
        if samples == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        g.voice_chunks_in += 1;
        Self::push_voice_upsampled(&mut g, samples * 6);
        let mut prev = i32::from(g.last_voice_sample);
        for chunk in pcm_le[..samples * 2].chunks_exact(2) {
            let cur = i32::from(i16::from_le_bytes([chunk[0], chunk[1]]));
            let s0 = ((prev * 2 + cur) / 3) as i16;
            let s1 = ((prev + cur * 2) / 3) as i16;
            let s2 = cur as i16;
            for s in [s0, s1, s2] {
                g.voice_48k.push_back(s);
                g.voice_48k.push_back(s);
            }
            prev = cur;
        }
        g.last_voice_sample = prev as i16;
    }

    /// Push 8 kHz mono signed 16-bit little-endian (`s16le`) PCM from Bluetooth HFP SCO VoIP/calls
    /// (e.g. Discord, LINE, phone calls), linearly upsampled 6× to 48 kHz stereo.
    pub fn push_voice_8k_mono_s16le(&self, pcm_le: &[u8]) {
        let samples = pcm_le.len() / 2;
        if samples == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        g.voice_chunks_in += 1;
        Self::push_voice_upsampled(&mut g, samples * 12);
        let mut prev = i32::from(g.last_sco_rx_sample);
        for chunk in pcm_le[..samples * 2].chunks_exact(2) {
            let cur = i32::from(i16::from_le_bytes([chunk[0], chunk[1]]));
            for step in 1..=6 {
                let s = ((prev * (6 - step) + cur * step) / 6) as i16;
                g.voice_48k.push_back(s);
                g.voice_48k.push_back(s);
            }
            prev = cur;
        }
        g.last_sco_rx_sample = prev as i16;
    }

    /// Push incoming CarPlay microphone PCM (`S16BE`, `in_rate` Hz, `in_channels` 1 or 2),
    /// downmixing/resampling into `16_000 Hz` mono samples for Android Auto `CH_MIC`.
    pub fn push_mic_s16be(&self, pcm_be: &[u8], in_rate: u32, in_channels: u32) {
        let ch = in_channels.clamp(1, 2) as usize;
        let frame_bytes = ch * 2;
        let frames = pcm_be.len() / frame_bytes;
        if frames == 0 {
            return;
        }
        let rate = in_rate.clamp(8_000, 96_000);
        let mut g = self.inner.lock().unwrap();
        g.mic_rtp_packets_in += 1;

        let push_sample = |q: &mut VecDeque<i16>, s: i16| {
            if q.len() >= MAX_MIC_SAMPLES_16K {
                q.pop_front();
            }
            q.push_back(s);
        };

        let decode_mono = |frame: &[u8]| -> i16 {
            if ch == 1 {
                i16::from_be_bytes([frame[0], frame[1]])
            } else {
                let l = i32::from(i16::from_be_bytes([frame[0], frame[1]]));
                let r = i32::from(i16::from_be_bytes([frame[2], frame[3]]));
                ((l + r) / 2) as i16
            }
        };

        if rate == 16_000 {
            for frame in pcm_be[..frames * frame_bytes].chunks_exact(frame_bytes) {
                let s = decode_mono(frame);
                push_sample(&mut g.mic_16k, s);
            }
        } else {
            // Resample from `rate` -> 16_000 Hz using Q16 input step = `rate / 16_000`.
            let step_q16 = ((u64::from(rate) << 16) / 16_000).max(1);
            for frame in pcm_be[..frames * frame_bytes].chunks_exact(frame_bytes) {
                let cur = decode_mono(frame);
                if !g.mic_has_prev {
                    g.mic_prev = cur;
                    g.mic_has_prev = true;
                    g.mic_pos_q16 = 0;
                    push_sample(&mut g.mic_16k, cur);
                    g.mic_pos_q16 += step_q16;
                    continue;
                }
                while g.mic_pos_q16 < 65536 {
                    let frac = (g.mic_pos_q16 & 0xffff) as i32;
                    let inv = 65536 - frac;
                    let interp =
                        ((i32::from(g.mic_prev) * inv + i32::from(cur) * frac) >> 16) as i16;
                    push_sample(&mut g.mic_16k, interp);
                    g.mic_pos_q16 += step_q16;
                }
                g.mic_pos_q16 -= 65536;
                g.mic_prev = cur;
            }
        }
    }

    /// Pop up to `max_samples` of `16_000 Hz` mono `s16le` bytes (`max_samples * 2` bytes) for
    /// Android Auto `CH_MIC` (`MEDIA_DATA`). Returns `None` when empty.
    pub fn pull_mic_16k_mono_s16le(&self, max_samples: usize) -> Option<Vec<u8>> {
        let mut g = self.inner.lock().unwrap();
        // SCO and AA used to race to drain the same car-mic queue. During calls the
        // Bluetooth uplink owns it; AA voice recognition must not steal those samples.
        if self.is_call_active() {
            return None;
        }
        let n = g.mic_16k.len().min(max_samples.max(1));
        if n == 0 {
            return None;
        }
        g.mic_chunks_out += 1;
        let mut out = Vec::with_capacity(n * 2);
        for _ in 0..n {
            let s = g.mic_16k.pop_front().unwrap_or(0);
            out.extend_from_slice(&s.to_le_bytes());
        }
        Some(out)
    }

    /// Pull exactly `samples_8k` of `8_000 Hz` mono `s16le` bytes (`samples_8k * 2` bytes) for
    /// Bluetooth HFP SCO TX by 2× decimating the 16 kHz car microphone queue, padding any
    /// underrun tail with zeros so SCO packets always match the negotiated MTU.
    pub fn pull_mic_8k_mono_s16le(&self, samples_8k: usize) -> Vec<u8> {
        let count = samples_8k.max(1);
        let mut out = Vec::with_capacity(count * 2);
        let mut g = self.inner.lock().unwrap();
        let mut pulled = 0usize;
        while pulled < count && g.mic_16k.len() >= 2 {
            let s0 = i32::from(g.mic_16k.pop_front().unwrap_or(0));
            let s1 = i32::from(g.mic_16k.pop_front().unwrap_or(0));
            let avg = ((s0 + s1) / 2) as i16;
            out.extend_from_slice(&avg.to_le_bytes());
            pulled += 1;
        }
        if pulled < count && g.mic_16k.len() == 1 {
            let s0 = g.mic_16k.pop_front().unwrap_or(0);
            out.extend_from_slice(&s0.to_le_bytes());
            pulled += 1;
        }
        if pulled > 0 {
            g.mic_chunks_out += 1;
        }
        out.resize(count * 2, 0);
        out
    }

    /// Fixed-rate 16 kHz microphone capture owned by the negotiated mSBC SCO link.
    /// Uses a 30 ms (480-sample) jitter pre-roll so 20 ms CarPlay mic RTP bursts never
    /// inject mid-frame zero-padding into 7.5 ms (120-sample) mSBC frames, and trims
    /// excess backlog above 100 ms to keep duplex call latency low (~35 ms).
    pub fn pull_call_mic_16k(&self) -> [i16; 120] {
        const PREROLL_SAMPLES: usize = 480; // 30 ms @ 16 kHz (1.5 CarPlay 20 ms packets)
        const MAX_BACKLOG_SAMPLES: usize = 1_600; // 100 ms @ 16 kHz
        const TARGET_TRIM_SAMPLES: usize = 640; // 40 ms @ 16 kHz
        let mut g = self.inner.lock().unwrap();
        if g.mic_16k.len() > MAX_BACKLOG_SAMPLES {
            let drop_n = g.mic_16k.len() - TARGET_TRIM_SAMPLES;
            g.mic_16k.drain(..drop_n);
        }
        if !g.call_mic_primed {
            if g.mic_16k.len() < PREROLL_SAMPLES {
                return [0i16; 120];
            }
            g.call_mic_primed = true;
        }
        if g.mic_16k.len() < 120 {
            g.call_mic_primed = false;
            return [0i16; 120];
        }
        let mut pcm = [0i16; 120];
        for sample in &mut pcm {
            *sample = g.mic_16k.pop_front().unwrap_or(0);
        }
        g.mic_chunks_out += 1;
        pcm
    }

    /// Clear voice/microphone resampler queues at the start or end of a call without disturbing
    /// buffered stereo media PCM or `call_active` state.
    pub fn clear_call_buffers(&self) {
        let mut g = self.inner.lock().unwrap();
        g.voice_48k.clear();
        g.mic_16k.clear();
        g.last_voice_sample = 0;
        g.last_sco_rx_sample = 0;
        g.has_curr = false;
        g.resample_pos_q16 = 0;
        g.mic_has_prev = false;
        g.call_mic_primed = false;
    }

    pub fn clear(&self) {
        self.mic_requested.store(false, Ordering::Relaxed);
        let mut g = self.inner.lock().unwrap();
        g.media_48k.clear();
        g.voice_48k.clear();
        g.mic_16k.clear();
        g.last_voice_sample = 0;
        g.last_sco_rx_sample = 0;
        g.has_curr = false;
        g.mic_has_prev = false;
    }

    fn pop_mixed_48k_pair(g: &mut Inner, suppress_media: bool) -> ([i16; 2], bool) {
        let m = if g.media_48k.len() >= 2 {
            let l = g.media_48k.pop_front().unwrap_or(0);
            let r = g.media_48k.pop_front().unwrap_or(0);
            (!suppress_media).then_some([l, r])
        } else {
            None
        };
        let v = if g.voice_48k.len() >= 2 {
            Some([
                g.voice_48k.pop_front().unwrap_or(0),
                g.voice_48k.pop_front().unwrap_or(0),
            ])
        } else {
            None
        };
        match (m, v) {
            (Some([ml, mr]), Some([vl, vr])) => {
                let l = (i32::from(ml) / 2 + i32::from(vl)).clamp(-32768, 32767) as i16;
                let r = (i32::from(mr) / 2 + i32::from(vr)).clamp(-32768, 32767) as i16;
                ([l, r], true)
            }
            (Some(pair), None) | (None, Some(pair)) => (pair, true),
            (None, None) => ([0, 0], false),
        }
    }

    /// Fill `out` with `frames` stereo `S16BE` PCM frames (`frames * 4` bytes) at `out_rate` Hz.
    pub fn pull_s16be(&self, frames: usize, out_rate: u32, out: &mut Vec<u8>) -> bool {
        self.pull_pcm_s16be(frames, out_rate, 2, out)
    }

    /// Fill `out` with `frames` `S16BE` PCM frames (`out_channels` = `1` mono or `2` stereo) at
    /// `out_rate` Hz (`8_000..=48_000`). Pads underruns seamlessly with zero-PCM silence.
    pub fn pull_pcm_s16be(
        &self,
        frames: usize,
        out_rate: u32,
        out_channels: u32,
        out: &mut Vec<u8>,
    ) -> bool {
        let ch = out_channels.clamp(1, 2) as usize;
        out.clear();
        out.reserve(frames * ch * 2);
        let rate = out_rate.max(8_000);
        let suppress_media = self.call_active.load(Ordering::Relaxed);
        let mut g = self.inner.lock().unwrap();
        g.rtp_packets_out += 1;
        let mut had_any = false;

        let write_frame = |buf: &mut Vec<u8>, l: i16, r: i16| {
            if ch == 2 {
                buf.extend_from_slice(&l.to_be_bytes());
                buf.extend_from_slice(&r.to_be_bytes());
            } else {
                let mono = ((i32::from(l) + i32::from(r)) / 2) as i16;
                buf.extend_from_slice(&mono.to_be_bytes());
            }
        };

        if rate == 48_000 {
            for _ in 0..frames {
                let ([l, r], active) = Self::pop_mixed_48k_pair(&mut g, suppress_media);
                had_any |= active;
                write_frame(out, l, r);
            }
        } else {
            let step_q16 = ((48_000u64 << 16) / u64::from(rate)).max(1);
            if !g.has_curr {
                let (p0, a0) = Self::pop_mixed_48k_pair(&mut g, suppress_media);
                let (p1, a1) = Self::pop_mixed_48k_pair(&mut g, suppress_media);
                g.prev_pair = p0;
                g.curr_pair = p1;
                g.has_curr = true;
                g.resample_pos_q16 = 0;
                had_any |= a0 | a1;
            }
            for _ in 0..frames {
                let frac = (g.resample_pos_q16 & 0xffff) as i32;
                let inv = 65536 - frac;
                let l = ((i32::from(g.prev_pair[0]) * inv + i32::from(g.curr_pair[0]) * frac) >> 16)
                    as i16;
                let r = ((i32::from(g.prev_pair[1]) * inv + i32::from(g.curr_pair[1]) * frac) >> 16)
                    as i16;
                write_frame(out, l, r);
                g.resample_pos_q16 += step_q16;
                while g.resample_pos_q16 >= 65536 {
                    g.resample_pos_q16 -= 65536;
                    g.prev_pair = g.curr_pair;
                    let (next, active) = Self::pop_mixed_48k_pair(&mut g, suppress_media);
                    g.curr_pair = next;
                    had_any |= active;
                }
            }
        }

        if had_any {
            g.active_packets_out += 1;
        }
        had_any
    }

    pub fn stats(&self) -> AudioStats {
        let g = self.inner.lock().unwrap();
        AudioStats {
            media_frames_buffered: g.media_48k.len() / 2,
            voice_frames_buffered: g.voice_48k.len() / 2,
            mic_samples_buffered: g.mic_16k.len(),
            media_chunks_in: g.media_chunks_in,
            voice_chunks_in: g.voice_chunks_in,
            rtp_packets_out: g.rtp_packets_out,
            active_packets_out: g.active_packets_out,
            mic_rtp_packets_in: g.mic_rtp_packets_in,
            mic_chunks_out: g.mic_chunks_out,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_when_empty_and_big_endian_byte_order_on_media() {
        let ring = AudioRing::new();
        let mut out = Vec::new();
        assert!(!ring.pull_s16be(352, 48_000, &mut out));
        assert_eq!(out.len(), 352 * 4);
        assert!(out.iter().all(|&b| b == 0));

        let mut pcm_le = Vec::new();
        for _ in 0..2 {
            pcm_le.extend_from_slice(&0x1234i16.to_le_bytes());
            pcm_le.extend_from_slice(&(-2i16).to_le_bytes());
        }
        ring.push_media_48k_stereo_s16le(&pcm_le);
        assert!(ring.pull_s16be(4, 48_000, &mut out));
        assert_eq!(&out[0..4], &[0x12, 0x34, 0xff, 0xfe]);
        assert_eq!(&out[4..8], &[0x12, 0x34, 0xff, 0xfe]);
        assert_eq!(&out[8..16], &[0; 8]);
    }

    #[test]
    fn voice_16k_upsamples_3x_and_ducks_media() {
        let ring = AudioRing::new();
        let mut media = Vec::new();
        for _ in 0..3 {
            media.extend_from_slice(&1000i16.to_le_bytes());
            media.extend_from_slice(&1000i16.to_le_bytes());
        }
        ring.push_media_48k_stereo_s16le(&media);
        ring.push_voice_16k_mono_s16le(&3000i16.to_le_bytes());

        let mut out = Vec::new();
        assert!(ring.pull_s16be(3, 48_000, &mut out));
        let s2 = i16::from_be_bytes([out[8], out[9]]);
        assert_eq!(s2, 3500);
    }

    #[test]
    fn resamples_48k_to_44k1_cleanly() {
        let ring = AudioRing::new();
        let mut media = Vec::with_capacity(400 * 4);
        for _ in 0..400 {
            media.extend_from_slice(&2048i16.to_le_bytes());
            media.extend_from_slice(&(-2048i16).to_le_bytes());
        }
        ring.push_media_48k_stereo_s16le(&media);
        let mut out = Vec::new();
        assert!(ring.pull_s16be(352, 44_100, &mut out));
        assert_eq!(out.len(), 352 * 4);
        let l = i16::from_be_bytes([out[16], out[17]]);
        let r = i16::from_be_bytes([out[18], out[19]]);
        assert_eq!(l, 2048);
        assert_eq!(r, -2048);
    }

    #[test]
    fn car_mic_s16be_converts_16k_and_24k_to_16k_mono_s16le() {
        let ring = AudioRing::new();
        ring.set_mic_requested(true);
        assert!(ring.is_mic_requested());

        // 16 kHz mono S16BE -> exact S16LE byte-swap
        let mut in_be = Vec::new();
        for s in [0x1122i16, -300i16, 4200i16] {
            in_be.extend_from_slice(&s.to_be_bytes());
        }
        ring.push_mic_s16be(&in_be, 16_000, 1);
        let out_le = ring.pull_mic_16k_mono_s16le(320).unwrap();
        assert_eq!(out_le.len(), 6);
        assert_eq!(i16::from_le_bytes([out_le[0], out_le[1]]), 0x1122);
        assert_eq!(i16::from_le_bytes([out_le[2], out_le[3]]), -300);
        assert_eq!(i16::from_le_bytes([out_le[4], out_le[5]]), 4200);

        // 24 kHz mono S16BE (300 samples) -> ~200 samples @ 16 kHz S16LE
        let mut in_24k = Vec::with_capacity(600);
        for _ in 0..300 {
            in_24k.extend_from_slice(&1500i16.to_be_bytes());
        }
        ring.push_mic_s16be(&in_24k, 24_000, 1);
        let out_res = ring.pull_mic_16k_mono_s16le(500).unwrap();
        assert_eq!(out_res.len(), 200 * 2);
        assert_eq!(i16::from_le_bytes([out_res[20], out_res[21]]), 1500);
    }

    #[test]
    fn retains_500ms_media_burst_without_truncation() {
        let ring = AudioRing::new();
        // 500 ms at 48 kHz stereo = 24,000 frames (exceeds the old 250 ms cap that dropped YouTube itag 18 bursts).
        let frames = 24_000usize;
        let mut burst = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let sample = ((i % 200) as i16).wrapping_mul(100);
            burst.extend_from_slice(&sample.to_le_bytes());
            burst.extend_from_slice(&(-sample).to_le_bytes());
        }
        ring.push_media_48k_stereo_s16le(&burst);
        assert_eq!(ring.stats().media_frames_buffered, frames);

        let mut out = Vec::new();
        for chunk in 0..25 {
            assert!(
                ring.pull_s16be(960, 48_000, &mut out),
                "chunk {chunk} truncated before 500 ms drained"
            );
            assert_eq!(out.len(), 960 * 4);
        }
        assert_eq!(ring.stats().media_frames_buffered, 0);
    }

    #[test]
    fn call_active_toggle_and_clear_preservation() {
        let ring = AudioRing::new();
        assert!(!ring.is_call_active());

        ring.set_call_active(true);
        ring.set_mic_requested(true);
        ring.push_mic_s16be(&500i16.to_be_bytes(), 16_000, 1);
        ring.push_voice_8k_mono_s16le(&400i16.to_le_bytes());

        // clear() resets AA mic_requested and PCM buffers but keeps active SCO call intact.
        ring.clear();
        assert!(!ring.is_mic_requested());
        assert!(ring.is_call_active());
        assert_eq!(ring.stats().mic_samples_buffered, 0);

        ring.set_call_active(false);
        assert!(!ring.is_call_active());
    }

    #[test]
    fn voice_8k_upsample_and_mic_8k_decimation() {
        let ring = AudioRing::new();
        let mut sco_in = Vec::new();
        for s in [600i16, 1200i16] {
            sco_in.extend_from_slice(&s.to_le_bytes());
        }
        ring.push_voice_8k_mono_s16le(&sco_in);
        let mut out = Vec::new();
        assert!(ring.pull_s16be(12, 48_000, &mut out));
        assert_eq!(out.len(), 12 * 4);
        assert_eq!(i16::from_be_bytes([out[0], out[1]]), 100);
        assert_eq!(i16::from_be_bytes([out[20], out[21]]), 600);
        assert_eq!(i16::from_be_bytes([out[44], out[45]]), 1200);

        let mut mic_be = Vec::new();
        for s in [1000i16, 2000i16, -400i16, -800i16] {
            mic_be.extend_from_slice(&s.to_be_bytes());
        }
        ring.push_mic_s16be(&mic_be, 16_000, 1);
        let sco_tx = ring.pull_mic_8k_mono_s16le(4);
        assert_eq!(sco_tx.len(), 8);
        assert_eq!(i16::from_le_bytes([sco_tx[0], sco_tx[1]]), 1500);
        assert_eq!(i16::from_le_bytes([sco_tx[2], sco_tx[3]]), -600);
        assert_eq!(i16::from_le_bytes([sco_tx[4], sco_tx[5]]), 0);
        assert_eq!(i16::from_le_bytes([sco_tx[6], sco_tx[7]]), 0);
    }

    #[test]
    fn sco_call_owns_mic_even_when_aa_opens_and_closes_capture() {
        let ring = AudioRing::new();
        ring.set_call_active(true);
        ring.push_mic_s16be(&[0x12, 0x34, 0x12, 0x34, 0xed, 0xcc, 0xed, 0xcc], 16_000, 1);
        ring.set_mic_requested(true);
        assert!(ring.pull_mic_16k_mono_s16le(320).is_none());
        ring.set_mic_requested(false);
        assert_eq!(ring.pull_mic_8k_mono_s16le(2), [0x34, 0x12, 0xcc, 0xed]);
        ring.set_call_active(false);
        ring.set_mic_requested(true);
        ring.push_mic_s16be(&[0x12, 0x34], 16_000, 1);
        assert_eq!(ring.pull_mic_16k_mono_s16le(1).unwrap(), [0x34, 0x12]);
    }

    #[test]
    fn msbc_microphone_keeps_16k_samples_and_pads_only_underflow() {
        let ring = AudioRing::new();
        ring.set_call_active(true);
        // Below 30 ms (480-sample) jitter pre-roll -> outputs silence without draining prematurely
        ring.push_mic_s16be(&[0x12, 0x34, 0xed, 0xcc], 16_000, 1);
        assert!(ring.pull_mic_16k_mono_s16le(120).is_none());
        assert!(ring.pull_call_mic_16k().iter().all(|s| *s == 0));

        // Push enough samples to satisfy the 480-sample pre-roll
        let mut fill = Vec::with_capacity(478 * 2);
        for i in 0..478i16 {
            fill.extend_from_slice(&(i + 1).to_be_bytes());
        }
        ring.push_mic_s16be(&fill, 16_000, 1);
        let pcm = ring.pull_call_mic_16k();
        assert_eq!(&pcm[..4], &[0x1234, -0x1234, 1, 2]);
        // Drain remaining 3 full 120-sample frames, then underflow cleanly returns silence
        for _ in 0..3 {
            let f = ring.pull_call_mic_16k();
            assert!(f.iter().any(|&s| s != 0));
        }
        assert!(ring.pull_call_mic_16k().iter().all(|s| *s == 0));
    }

    #[test]
    fn clear_call_buffers_preserves_media_and_call_active() {
        let ring = AudioRing::new();
        ring.set_call_active(true);
        let mut media = Vec::new();
        for _ in 0..4 {
            media.extend_from_slice(&500i16.to_le_bytes());
            media.extend_from_slice(&(-500i16).to_le_bytes());
        }
        ring.push_media_48k_stereo_s16le(&media);
        ring.push_voice_8k_mono_s16le(&[100, 0, 200, 0]);
        ring.push_mic_s16be(&[0x12, 0x34, 0x56, 0x78], 16_000, 1);

        ring.clear_call_buffers();
        assert!(ring.is_call_active());
        assert_eq!(ring.stats().media_frames_buffered, 4);
        assert_eq!(ring.stats().voice_frames_buffered, 0);
        let sco_tx = ring.pull_mic_8k_mono_s16le(2);
        assert_eq!(sco_tx, vec![0, 0, 0, 0]);

        ring.set_call_active(false);
        let mut out = Vec::new();
        assert!(ring.pull_s16be(4, 48_000, &mut out));
        assert_eq!(i16::from_be_bytes([out[0], out[1]]), 500);
    }

    #[test]
    fn call_active_suppresses_media_during_telephony_output() {
        let ring = AudioRing::new();
        let mut media = Vec::new();
        for _ in 0..12 {
            media.extend_from_slice(&2000i16.to_le_bytes());
            media.extend_from_slice(&2000i16.to_le_bytes());
        }
        ring.push_media_48k_stereo_s16le(&media);
        ring.push_voice_8k_mono_s16le(&600i16.to_le_bytes());

        // Without call_active, media and voice mix together (2000/2 + 600 = 1600).
        let mut out = Vec::new();
        assert!(ring.pull_pcm_s16be(6, 48_000, 1, &mut out));
        assert_eq!(i16::from_be_bytes([out[10], out[11]]), 1600);

        // With call_active, media is suppressed & drained while voice plays cleanly.
        ring.clear();
        ring.set_call_active(true);
        ring.push_media_48k_stereo_s16le(&media);
        ring.push_voice_8k_mono_s16le(&600i16.to_le_bytes());
        assert!(ring.pull_pcm_s16be(6, 48_000, 1, &mut out));
        // 6th sample of 6x linear upsample from prev=0 -> cur=600 is exact 600.
        assert_eq!(i16::from_be_bytes([out[10], out[11]]), 600);
        assert_eq!(ring.stats().media_frames_buffered, 6);
        assert!(!ring.pull_pcm_s16be(6, 48_000, 1, &mut out));
        assert_eq!(ring.stats().media_frames_buffered, 0);
    }
}
