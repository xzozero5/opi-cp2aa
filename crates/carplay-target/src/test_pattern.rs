//! Pre-encoded 800x480 H.264 Baseline test stream (2 s @ 30 fps, IDR every 30 frames,
//! SPS/PPS before each IDR). Regenerate with `scripts/gen-test-pattern.sh`.

use crate::h264::{group_access_units, parse_sps, split_annexb, AccessUnit, SpsInfo};
use bytes::Bytes;
use serde::Serialize;
use std::time::Duration;

pub static TEST_PATTERN_H264: &[u8] = include_bytes!("../assets/test_pattern_800x480.h264");
pub const FPS: u32 = 30;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TestPatternInfo {
    pub bytes: usize,
    pub frames: usize,
    pub idr_frames: usize,
    pub width: u32,
    pub height: u32,
    pub profile_idc: u8,
    pub level_idc: u8,
    pub fps: u32,
}

pub struct TestPattern {
    aus: Vec<AccessUnit>,
    sps: SpsInfo,
}

impl TestPattern {
    pub fn load() -> TestPattern {
        let data = Bytes::from_static(TEST_PATTERN_H264);
        let aus = group_access_units(split_annexb(&data));
        let sps = aus
            .iter()
            .find_map(|au| au.sps().and_then(|s| parse_sps(s)))
            .expect("embedded test pattern has an SPS");
        TestPattern { aus, sps }
    }

    pub fn info(&self) -> TestPatternInfo {
        TestPatternInfo {
            bytes: TEST_PATTERN_H264.len(),
            frames: self.aus.len(),
            idr_frames: self.aus.iter().filter(|a| a.is_idr()).count(),
            width: self.sps.width,
            height: self.sps.height,
            profile_idc: self.sps.profile_idc,
            level_idc: self.sps.level_idc,
            fps: FPS,
        }
    }

    pub fn access_units(&self) -> &[AccessUnit] {
        &self.aus
    }

    /// Endless iterator of (presentation time, access unit), looping the 2 s clip.
    pub fn looped(&self) -> impl Iterator<Item = (Duration, &AccessUnit)> {
        self.aus.iter().cycle().enumerate().map(|(i, au)| {
            (
                Duration::from_nanos(i as u64 * 1_000_000_000 / FPS as u64),
                au,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_stream_matches_carplay_viewport() {
        let tp = TestPattern::load();
        let info = tp.info();
        assert_eq!((info.width, info.height), (800, 480));
        assert_eq!(info.profile_idc, 66); // Baseline
        assert_eq!(info.frames, 60);
        assert_eq!(info.idr_frames, 2);
        assert!(tp.access_units()[0].is_idr());
        assert!(tp.access_units()[0].pps().is_some());
    }

    #[test]
    fn loop_timestamps_are_monotonic() {
        let tp = TestPattern::load();
        let ts: Vec<Duration> = tp.looped().take(125).map(|(t, _)| t).collect();
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        assert_eq!(ts[30], Duration::from_secs(1));
    }
}
