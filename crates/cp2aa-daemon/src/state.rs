//! Shared runtime state surfaced on the Web UI status endpoint.

use crate::youtube::YoutubeState;
use aa_sink::AaStatus;
use bridge_core::ring::RingStats;
use carplay_target::UsbMode;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiBandInfo {
    pub band: String,
    pub channel: u32,
    pub ssid: String,
}

impl Default for WifiBandInfo {
    fn default() -> Self {
        Self {
            band: "2.4g".into(),
            channel: 6,
            ssid: "OPi-CP2AA".into(),
        }
    }
}

/// Read current AP band/channel/SSID from hostapd/wifi config files without spawning a subprocess.
pub fn read_wifi_band_from_files(hostapd_conf: &Path, wifi_conf: &Path) -> WifiBandInfo {
    let mut info = WifiBandInfo::default();
    let mut hw_mode: Option<String> = None;
    for path in [wifi_conf, hostapd_conf] {
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let val = v.trim();
            match k.trim() {
                "ssid" if !val.is_empty() => info.ssid = val.to_string(),
                "channel" => {
                    if let Ok(ch) = val.parse::<u32>() {
                        info.channel = ch;
                    }
                }
                "hw_mode" if !val.is_empty() => hw_mode = Some(val.to_ascii_lowercase()),
                _ => {}
            }
        }
    }
    if hw_mode.as_deref() == Some("a") || info.channel >= 36 {
        info.band = "5g".into();
        if info.channel < 36 {
            info.channel = 149;
        }
    } else {
        info.band = "2.4g".into();
        if info.channel == 0 || info.channel >= 36 {
            info.channel = 6;
        }
    }
    info
}

/// Query `/usr/local/sbin/cp2aa-wifi-band status` JSON, falling back cleanly to config files.
pub fn query_wifi_band() -> WifiBandInfo {
    if let Ok(out) = std::process::Command::new("/usr/local/sbin/cp2aa-wifi-band")
        .arg("status")
        .output()
    {
        if out.status.success() {
            if let Ok(parsed) = serde_json::from_slice::<WifiBandInfo>(&out.stdout) {
                return parsed;
            }
        }
    }
    read_wifi_band_from_files(
        Path::new("/run/cp2aa/hostapd-wlan0.conf"),
        Path::new("/data/wifi.conf"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UsbRole {
    #[default]
    Peripheral,
    Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    #[default]
    Idle,
    TestPattern,
    Iap2Ready,
    CarPlayActive,
    AndroidAuto,
    Youtube,
}

#[derive(Debug, Clone, Serialize)]
pub struct Telemetry {
    pub version: &'static str,
    pub carplay_stage: Option<String>,
    pub carplay_error: Option<String>,
    pub usb_mode: UsbMode,
    pub usb_role: UsbRole,
    pub phase: SessionPhase,
    pub role_switch_ms: Option<u64>,
    pub fps: u32,
    pub cpu_temp_c: Option<f32>,
    pub wifi_clients: u32,
    pub ring: RingStats,
    pub aa: AaStatus,
    pub youtube: YoutubeState,
    pub wifi_band: WifiBandInfo,
    pub uptime_s: u64,
}

#[derive(Clone)]
pub struct SharedState {
    inner: Arc<Mutex<Inner>>,
    started: std::time::Instant,
    frames: Arc<AtomicU64>,
}

struct Inner {
    carplay_stage: Option<String>,
    carplay_error: Option<String>,
    usb_mode: UsbMode,
    usb_role: UsbRole,
    phase: SessionPhase,
    role_switch_ms: Option<u64>,
    fps: u32,
    ring: RingStats,
    aa: AaStatus,
    youtube: YoutubeState,
    wifi_band: WifiBandInfo,
}

impl SharedState {
    pub fn new(usb_mode: UsbMode, fps: u32) -> SharedState {
        let wifi_band = read_wifi_band_from_files(
            Path::new("/run/cp2aa/hostapd-wlan0.conf"),
            Path::new("/data/wifi.conf"),
        );
        SharedState {
            inner: Arc::new(Mutex::new(Inner {
                carplay_stage: None,
                carplay_error: None,
                usb_mode,
                usb_role: UsbRole::Peripheral,
                phase: SessionPhase::Idle,
                role_switch_ms: None,
                fps,
                ring: RingStats::default(),
                aa: AaStatus::default(),
                youtube: YoutubeState::default(),
                wifi_band,
            })),
            started: std::time::Instant::now(),
            frames: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_phase(&self, phase: SessionPhase) {
        self.inner.lock().unwrap().phase = phase;
    }
    pub fn set_carplay_stage(&self, stage: String) {
        self.inner.lock().unwrap().carplay_stage = Some(stage);
    }
    pub fn set_carplay_error(&self, error: String) {
        self.inner.lock().unwrap().carplay_error = Some(error);
    }
    pub fn set_role(&self, role: UsbRole) {
        self.inner.lock().unwrap().usb_role = role;
    }
    pub fn set_role_switch_ms(&self, ms: u64) {
        self.inner.lock().unwrap().role_switch_ms = Some(ms);
    }
    pub fn set_ring(&self, ring: RingStats) {
        self.inner.lock().unwrap().ring = ring;
    }
    pub fn set_aa(&self, aa: AaStatus) {
        self.inner.lock().unwrap().aa = aa;
    }
    pub fn set_youtube(&self, youtube: YoutubeState) {
        self.inner.lock().unwrap().youtube = youtube;
    }
    pub fn set_wifi_band(&self, wifi_band: WifiBandInfo) {
        self.inner.lock().unwrap().wifi_band = wifi_band;
    }
    pub fn wifi_band(&self) -> WifiBandInfo {
        self.inner.lock().unwrap().wifi_band.clone()
    }
    pub fn set_fps(&self, fps: u32) {
        self.inner.lock().unwrap().fps = fps;
    }
    pub fn count_frame(&self) {
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn telemetry(&self) -> Telemetry {
        let g = self.inner.lock().unwrap();
        Telemetry {
            version: env!("CARGO_PKG_VERSION"),
            carplay_stage: g.carplay_stage.clone(),
            carplay_error: g.carplay_error.clone(),
            usb_mode: g.usb_mode,
            usb_role: g.usb_role,
            phase: g.phase,
            role_switch_ms: g.role_switch_ms,
            fps: g.fps,
            cpu_temp_c: read_cpu_temp(),
            wifi_clients: count_wifi_clients(),
            ring: g.ring,
            aa: g.aa.clone(),
            youtube: g.youtube.clone(),
            wifi_band: g.wifi_band.clone(),
            uptime_s: self.started.elapsed().as_secs(),
        }
    }
}

/// Read all `/sys/class/thermal/thermal_zone*/temp` sensors (in °C), sorted by zone name.
pub fn read_thermal_zones() -> Vec<(String, f32)> {
    read_thermal_zones_in(Path::new("/sys/class/thermal"))
}

pub fn read_thermal_zones_in(thermal_dir: &Path) -> Vec<(String, f32)> {
    let Ok(entries) = std::fs::read_dir(thermal_dir) else {
        return Vec::new();
    };
    let mut zones = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("thermal_zone") {
            continue;
        }
        let temp_path = entry.path().join("temp");
        let Ok(raw) = std::fs::read_to_string(&temp_path) else {
            continue;
        };
        let Ok(milli_c) = raw.trim().parse::<f32>() else {
            continue;
        };
        if !milli_c.is_finite() {
            continue;
        }
        let label = std::fs::read_to_string(entry.path().join("type"))
            .ok()
            .map(|t| format!("{} ({})", name, t.trim()))
            .unwrap_or(name);
        zones.push((label, milli_c / 1000.0));
    }
    zones.sort_by(|a, b| a.0.cmp(&b.0));
    zones
}

/// Read the highest H616/SoC thermal zone in °C across `/sys/class/thermal/thermal_zone*/temp`.
pub fn read_cpu_temp() -> Option<f32> {
    read_cpu_temp_in(Path::new("/sys/class/thermal"))
}

pub fn read_cpu_temp_in(thermal_dir: &Path) -> Option<f32> {
    read_thermal_zones_in(thermal_dir)
        .into_iter()
        .map(|(_, c)| c)
        .reduce(f32::max)
}

/// Count DHCP leases in the wlan0 lease file (one line per client).
pub fn count_wifi_clients() -> u32 {
    std::fs::read_to_string("/run/dnsmasq-wlan0.leases")
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count() as u32)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_reflects_updates() {
        let s = SharedState::new(UsbMode::CarPlay, 30);
        s.set_phase(SessionPhase::TestPattern);
        s.set_role(UsbRole::Host);
        s.set_role_switch_ms(312);
        let t = s.telemetry();
        assert_eq!(t.phase, SessionPhase::TestPattern);
        assert_eq!(t.usb_role, UsbRole::Host);
        assert_eq!(t.role_switch_ms, Some(312));
        assert_eq!(t.fps, 30);
        // serializes to the shape the Web UI expects
        let j = serde_json::to_value(&t).unwrap();
        assert_eq!(j["usb_mode"], "carplay");
        assert_eq!(j["usb_role"], "host");
        assert_eq!(j["phase"], "test_pattern");
    }

    #[test]
    fn thermal_scan_picks_max_zone_and_handles_missing_entries() {
        let dir = std::env::temp_dir().join(format!("cp2aa-thermal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("thermal_zone0")).unwrap();
        std::fs::create_dir_all(dir.join("thermal_zone1")).unwrap();
        std::fs::create_dir_all(dir.join("thermal_zone2")).unwrap();
        std::fs::create_dir_all(dir.join("cooling_device0")).unwrap();
        std::fs::write(dir.join("thermal_zone0/type"), "cpu-thermal\n").unwrap();
        std::fs::write(dir.join("thermal_zone0/temp"), "42100\n").unwrap();
        std::fs::write(dir.join("thermal_zone1/type"), "gpu-thermal\n").unwrap();
        std::fs::write(dir.join("thermal_zone1/temp"), "53800\n").unwrap();
        std::fs::write(dir.join("thermal_zone2/temp"), "bad-value\n").unwrap();
        std::fs::write(dir.join("cooling_device0/temp"), "99999\n").unwrap();

        let zones = read_thermal_zones_in(&dir);
        assert_eq!(zones.len(), 2);
        assert_eq!(zones[0].0, "thermal_zone0 (cpu-thermal)");
        assert!((zones[0].1 - 42.1).abs() < 0.05);
        assert_eq!(zones[1].0, "thermal_zone1 (gpu-thermal)");
        assert!((zones[1].1 - 53.8).abs() < 0.05);
        assert!((read_cpu_temp_in(&dir).unwrap() - 53.8).abs() < 0.05);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_wifi_band_from_files_detects_24g_and_5g_channels() {
        let dir = std::env::temp_dir().join(format!("cp2aa-wifi-band-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hostapd = dir.join("hostapd.conf");
        let wificonf = dir.join("wifi.conf");
        std::fs::write(&hostapd, "ssid=OPi-MG3\nhw_mode=a\nchannel=149\n").unwrap();
        std::fs::write(&wificonf, "channel=36\n").unwrap();

        let info = read_wifi_band_from_files(&hostapd, &wificonf);
        assert_eq!(info.band, "5g");
        assert_eq!(info.channel, 149);
        assert_eq!(info.ssid, "OPi-MG3");

        std::fs::write(&hostapd, "ssid=OPi-CP2AA\nhw_mode=g\nchannel=6\n").unwrap();
        let info2 = read_wifi_band_from_files(&hostapd, &dir.join("missing.conf"));
        assert_eq!(info2.band, "2.4g");
        assert_eq!(info2.channel, 6);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
