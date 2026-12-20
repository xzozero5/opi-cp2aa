//! Bounded, low-rate evidence for correlating input starvation, CPU load and car-link faults.
use crate::{LogBus, SharedState};
use bridge_core::{ring::VideoRing, AudioRing};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn network(sys_net: &Path) -> serde_json::Value {
    let mut result = serde_json::Map::new();
    if let Ok(entries) = std::fs::read_dir(sys_net) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "lo" {
                continue;
            }
            let dir = entry.path();
            let mut values = serde_json::Map::new();
            for field in ["operstate", "carrier", "mtu"] {
                values.insert(field.into(), json!(read(dir.join(field))));
            }
            for field in [
                "rx_bytes",
                "tx_bytes",
                "rx_errors",
                "tx_errors",
                "rx_dropped",
                "tx_dropped",
            ] {
                values.insert(
                    field.into(),
                    json!(read(dir.join("statistics").join(field)).parse::<u64>().ok()),
                );
            }
            result.insert(name, values.into());
        }
    }
    result.into()
}

fn usb_devices(sys_usb: &Path) -> serde_json::Value {
    let mut devices = serde_json::Map::new();
    if let Ok(entries) = std::fs::read_dir(sys_usb) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.join("idVendor").exists() {
                continue;
            }
            devices.insert(entry.file_name().to_string_lossy().into_owned(), json!({
                "vid": read(dir.join("idVendor")), "pid": read(dir.join("idProduct")),
                "speed": read(dir.join("speed")), "configuration": read(dir.join("bConfigurationValue")),
            }));
        }
    }
    devices.into()
}

pub fn spawn(
    shared: SharedState,
    ring: VideoRing,
    audio: AudioRing,
    stop: Arc<AtomicBool>,
    log_path: PathBuf,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("cp2aa-health".into()).spawn(move || {
        let logs = LogBus::with_file(8, log_path);
        let boot_id = read("/proc/sys/kernel/random/boot_id");
        let mut previous_usb = serde_json::Value::Null;
        let mut previous_state = String::new();
        let mut last_sample = Instant::now() - Duration::from_secs(5);
        let mut last_radio = Instant::now() - Duration::from_secs(15);
        while !stop.load(Ordering::Relaxed) {
            let state = shared.telemetry();
            let usb = usb_devices(Path::new("/sys/bus/usb/devices"));
            let key = format!("{:?}/{:?}/{}/{}/{}/{:?}", state.phase, state.carplay_stage,
                state.aa.session_connected, state.aa.bt_pan_connected, audio.is_call_active(), ring.active_source());
            let changed = key != previous_state || usb != previous_usb;
            if changed || last_sample.elapsed() >= Duration::from_secs(5) {
                let snapshot = json!({
                    "boot_id": boot_id, "uptime": read("/proc/uptime"), "changed": changed,
                    "sample_interval_ms": last_sample.elapsed().as_millis() as u64,
                    "phase": state.phase, "carplay_stage": state.carplay_stage, "carplay_error": state.carplay_error,
                    "source": ring.active_source(), "ring": ring.stats(), "audio": audio.stats(),
                    "call_active": audio.is_call_active(), "aa_connected": state.aa.session_connected,
                    "aa_frames": state.aa.frames_forwarded, "aa_error": state.aa.last_error,
                    "pan_connected": state.aa.bt_pan_connected, "pan_iface": state.aa.bt_pan_iface,
                    "pan_error": state.aa.bt_pan_last_error,
                    "yt_playing": state.youtube.playing, "yt_loading": state.youtube.loading,
                    "yt_position_ms": state.youtube.position_ms, "yt_frames": state.youtube.frames_forwarded,
                    "yt_error": state.youtube.last_error, "route": read("/proc/net/route"),
                    "net": network(Path::new("/sys/class/net")), "usb": usb,
                    "load": read("/proc/loadavg"), "cpu_counters": read("/proc/stat").lines().next().unwrap_or(""),
                    "cpu_khz": read("/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq"),
                    "temp_c": state.cpu_temp_c,
                    "memory": read("/proc/meminfo").lines().filter(|l| l.starts_with("MemAvailable:") || l.starts_with("SwapFree:")).collect::<Vec<_>>(),
                    "cpu_pressure": read("/proc/pressure/cpu"), "io_pressure": read("/proc/pressure/io"),
                });
                logs.push("INFO", "health", snapshot.to_string());
                previous_state = key;
                previous_usb = usb;
                last_sample = Instant::now();
            }
            if last_radio.elapsed() >= Duration::from_secs(15) {
                // No shell; timeout bounds an unresponsive driver. No payload/audio capture.
                if let Ok(out) = std::process::Command::new("timeout").args(["2", "iw", "dev", "wlan0", "station", "dump"]).output() {
                    let text: String = String::from_utf8_lossy(&out.stdout).chars().take(4096).collect();
                    logs.push("INFO", "wifi", json!({"uptime": read("/proc/uptime"), "station": text}).to_string());
                }
                last_radio = Instant::now();
            }
            for _ in 0..10 {
                if stop.load(Ordering::Relaxed) { break; }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        logs.shutdown_file();
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absent_hardware_is_not_reported_as_zero_error_counters_or_usb_success() {
        assert_eq!(network(Path::new("/nonexistent/cp2aa")), json!({}));
        assert_eq!(usb_devices(Path::new("/nonexistent/cp2aa")), json!({}));
    }
}
