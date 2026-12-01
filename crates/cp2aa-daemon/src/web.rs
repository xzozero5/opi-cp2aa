//! axum Web UI on `0.0.0.0:80`: live status, config, CarPlay runtime knobs (`/data/carplay.conf`),
//! persistent CarPlay handshake log viewer, WebSocket log stream, 1-click OTA upload, Android Auto
//! certificate upload & Wi-Fi dial, `.log` bundle download, USB mode switch and reset.

use crate::config::Config;
use crate::logbus::LogBus;
use crate::ota;
use crate::state::{query_wifi_band, SharedState, WifiBandInfo};
use crate::youtube::{YoutubeCmd, YoutubeHandle, YoutubeState};
use aa_sink::{AaBridgeHandle, AaConfig, AaIdentity, AaInputCmd, AaStatus};
use axum::{
    extract::{ws::Message, ws::WebSocket, DefaultBodyLimit, Multipart, State, WebSocketUpgrade},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use carplay_target::runtime_config::{
    AutoStepState, AUTO_PROFILE_COUNT, AUTO_STEP_SCHEMA, DEFAULT_AUTO_STEP_PATH,
    DEFAULT_CARPLAY_CONF_PATH,
};
use carplay_target::CarPlayRuntimeConfig;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

pub static INDEX_HTML: &str = include_str!("../assets/index.html");

#[derive(Clone)]
pub struct AppState {
    pub shared: SharedState,
    pub logs: LogBus,
    pub config: Arc<Mutex<Config>>,
    pub config_path: PathBuf,
    pub carplay_conf_path: PathBuf,
    pub ota_staging: PathBuf,
    pub ota_installer: PathBuf,
    pub aa: Option<AaBridgeHandle>,
    pub aa_cfg: Arc<std::sync::Mutex<AaConfig>>,
    pub youtube: Option<YoutubeHandle>,
    /// Commands to the control loop (USB reset, mode switch).
    pub control: mpsc::Sender<ControlCmd>,
}

#[derive(Debug, Clone)]
pub enum ControlCmd {
    SoftUsbReset,
    SetUsbMode(carplay_target::UsbMode),
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/api/status", get(status))
        .route("/api/config", get(get_config).post(post_config))
        .route(
            "/api/carplay/config",
            get(get_carplay_config).post(post_carplay_config),
        )
        .route("/api/carplay/autostep", get(get_carplay_autostep))
        .route("/api/carplay/log", get(get_carplay_log))
        .route("/api/carplay/usbmon", get(get_usbmon_log))
        .route("/api/aa/status", get(aa_status))
        .route("/api/aa/cert", post(aa_cert_upload))
        .route("/api/aa/connect", post(aa_connect))
        .route("/api/bt/pan-retry", post(bt_pan_retry))
        .route("/api/wifi/band", get(get_wifi_band).post(post_wifi_band))
        .route("/api/wifi/mode", get(get_wifi_mode).post(post_wifi_mode))
        .route("/api/youtube/status", get(youtube_status))
        .route("/api/youtube/control", post(youtube_control))
        .route("/api/logs/ws", get(logs_ws))
        .route("/api/ota", post(ota_upload))
        .route("/api/logbundle", get(log_bundle))
        .route("/api/logs/export-sd", post(export_sd))
        .route("/api/usb/reset", post(usb_reset))
        .route("/api/usb/mode", post(usb_mode))
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(state)
}

async fn status(State(s): State<AppState>) -> Json<crate::state::Telemetry> {
    Json(s.shared.telemetry())
}

async fn aa_status(State(s): State<AppState>) -> Json<AaStatus> {
    Json(
        s.aa.as_ref()
            .map(AaBridgeHandle::status)
            .unwrap_or_default(),
    )
}

async fn get_config(State(s): State<AppState>) -> Json<Config> {
    Json(s.config.lock().await.clone())
}

async fn post_config(State(s): State<AppState>, Json(patch): Json<serde_json::Value>) -> Response {
    let mut cfg = s.config.lock().await;
    let prev = cfg.clone();
    let mut next = prev.clone();
    match next
        .apply_patch(&patch)
        .and_then(|_| next.save(&s.config_path))
    {
        Ok(()) => {
            let aa_display_changed = prev.screen_w != next.screen_w
                || prev.screen_h != next.screen_h
                || prev.fps != next.fps
                || prev.aa_dpi != next.aa_dpi
                || prev.margin_px != next.margin_px;
            *cfg = next.clone();
            s.shared.set_fps(next.fps);
            {
                let mut ac = s.aa_cfg.lock().unwrap();
                ac.width = next.screen_w;
                ac.height = next.screen_h;
                ac.fps = next.fps;
                ac.density = next.aa_dpi;
                ac.margin_h = next.margin_px;
            }
            if aa_display_changed {
                if let Some(ref aa) = s.aa {
                    if aa.is_session_connected() {
                        aa.send_input(aa_sink::AaInputCmd::RestartSession);
                        tracing::info!(
                            width = next.screen_w,
                            height = next.screen_h,
                            fps = next.fps,
                            aa_dpi = next.aa_dpi,
                            margin_px = next.margin_px,
                            "aa: restarting session to apply updated display config"
                        );
                    } else if aa.status().bt_connected_device.is_some() {
                        aa.trigger_wireless_reconnect();
                        tracing::info!(
                            width = next.screen_w,
                            height = next.screen_h,
                            fps = next.fps,
                            aa_dpi = next.aa_dpi,
                            margin_px = next.margin_px,
                            "aa: triggering wireless AA reconnect for updated display config"
                        );
                    }
                }
            }
            tracing::info!("config updated via web ui");
            Json(next).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

fn auto_step_path_for(carplay_conf_path: &Path) -> PathBuf {
    if carplay_conf_path == Path::new(DEFAULT_CARPLAY_CONF_PATH) {
        PathBuf::from(DEFAULT_AUTO_STEP_PATH)
    } else {
        carplay_conf_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("carplay-auto.state"))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_AUTO_STEP_PATH))
    }
}

#[derive(Serialize)]
struct AutoProfileEntry {
    index: u8,
    name: &'static str,
}

#[derive(Serialize)]
struct AutoStepSnapshot {
    version: &'static str,
    schema: u32,
    profile: u8,
    profile_count: u8,
    profile_name: &'static str,
    in_flight: bool,
    locked: bool,
    profiles: Vec<AutoProfileEntry>,
}

async fn get_carplay_config(State(s): State<AppState>) -> Json<CarPlayRuntimeConfig> {
    Json(CarPlayRuntimeConfig::load(&s.carplay_conf_path))
}

async fn get_carplay_autostep(State(s): State<AppState>) -> Json<AutoStepSnapshot> {
    let st = AutoStepState::load(&auto_step_path_for(&s.carplay_conf_path));
    let profile = st.profile % AUTO_PROFILE_COUNT;
    let profiles = (0..AUTO_PROFILE_COUNT)
        .map(|index| AutoProfileEntry {
            index,
            name: CarPlayRuntimeConfig::auto_profile_name(index),
        })
        .collect();
    Json(AutoStepSnapshot {
        version: env!("CARGO_PKG_VERSION"),
        schema: AUTO_STEP_SCHEMA,
        profile,
        profile_count: AUTO_PROFILE_COUNT,
        profile_name: CarPlayRuntimeConfig::auto_profile_name(profile),
        in_flight: st.in_flight,
        locked: st.locked,
        profiles,
    })
}

async fn post_carplay_config(
    State(s): State<AppState>,
    Json(patch): Json<serde_json::Value>,
) -> Response {
    let mut cfg = CarPlayRuntimeConfig::load(&s.carplay_conf_path);
    cfg.apply_patch(&patch);
    if patch
        .get("reset_auto_step")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        AutoStepState::reset(&auto_step_path_for(&s.carplay_conf_path));
    }
    match cfg.save(&s.carplay_conf_path) {
        Ok(()) => {
            tracing::info!("carplay.conf updated via web ui: {}", cfg.summary());
            if patch
                .get("restart")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let _ = s.control.send(ControlCmd::SoftUsbReset).await;
            }
            Json(cfg).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn get_carplay_log() -> Response {
    let text = std::fs::read_to_string("/data/logs/CP2AA-CARPLAY.log")
        .unwrap_or_else(|_| "(no /data/logs/CP2AA-CARPLAY.log yet)\n".into());
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(250);
    let tail = lines[start..].join("\n");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        tail,
    )
        .into_response()
}

async fn get_usbmon_log() -> Response {
    let text = std::fs::read_to_string("/data/logs/CP2AA-USBMON.log")
        .unwrap_or_else(|_| "(no /data/logs/CP2AA-USBMON.log yet)\n".into());
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(250);
    let tail = lines[start..].join("\n");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        tail,
    )
        .into_response()
}

async fn aa_cert_upload(State(s): State<AppState>, mut mp: Multipart) -> Response {
    let target_dir =
        s.aa.as_ref()
            .map(|h| h.cert_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/data/aa"));
    let mut crt_bytes: Option<Vec<u8>> = None;
    let mut key_bytes: Option<Vec<u8>> = None;
    while let Ok(Some(field)) = mp.next_field().await {
        let name = field.name().unwrap_or_default().to_string();
        let file_name = field.file_name().unwrap_or_default().to_string();
        let data = match field.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => return (StatusCode::BAD_REQUEST, format!("read field: {e}")).into_response(),
        };
        if data.is_empty() {
            continue;
        }
        if name == "crt" || file_name.ends_with(".crt") || file_name.ends_with(".pem") {
            crt_bytes = Some(data);
        } else if name == "key" || file_name.ends_with(".key") {
            key_bytes = Some(data);
        }
    }
    let (Some(crt), Some(key)) = (crt_bytes, key_bytes) else {
        return (
            StatusCode::BAD_REQUEST,
            "provide both headunit.crt (crt) and headunit.key (key)",
        )
            .into_response();
    };
    let dir_clone = target_dir.clone();
    match tokio::task::spawn_blocking(move || AaIdentity::install_pem(&dir_clone, &crt, &key)).await
    {
        Ok(Ok(_)) => {
            if let Some(ref h) = s.aa {
                h.refresh_cert_status();
                s.shared.set_aa(h.status());
            }
            tracing::info!(
                "installed Android Auto TLS identity into {}",
                target_dir.display()
            );
            (
                StatusCode::OK,
                format!(
                    "installed headunit.crt + headunit.key into {}",
                    target_dir.display()
                ),
            )
                .into_response()
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("invalid cert/key: {e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

pub fn validate_aa_connect_status(st: &AaStatus) -> Result<(), &'static str> {
    if !st.cert_installed {
        return Err(
            "Android Auto TLS certificate missing: install headunit.crt + headunit.key first",
        );
    }
    Ok(())
}

async fn aa_connect(State(s): State<AppState>, Json(body): Json<serde_json::Value>) -> Response {
    let Some(ref bridge) = s.aa else {
        return (StatusCode::SERVICE_UNAVAILABLE, "AA bridge inactive").into_response();
    };
    let st = bridge.status();
    if let Err(msg) = validate_aa_connect_status(&st) {
        return (StatusCode::BAD_REQUEST, msg).into_response();
    }
    let target = if let Some(raw) = body
        .get("addr")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        let trimmed = raw.trim();
        let with_port = if trimmed.contains(':') {
            trimmed.to_string()
        } else {
            format!("{trimmed}:5277")
        };
        match with_port.parse::<SocketAddr>() {
            Ok(sa) => sa,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, format!("invalid addr: {e}")).into_response()
            }
        }
    } else if let Some(ip) = first_dhcp_client_ip() {
        SocketAddr::new(ip, 5277)
    } else {
        return (
            StatusCode::BAD_REQUEST,
            "no Wi-Fi client found in DHCP leases; pass {\"addr\":\"192.168.50.x:5277\"}",
        )
            .into_response();
    };
    bridge.send_input(AaInputCmd::ConnectTcp(target));
    (
        StatusCode::OK,
        format!("dialing Android Auto phone at {target}"),
    )
        .into_response()
}

pub(crate) fn first_dhcp_client_ip() -> Option<std::net::IpAddr> {
    let txt = std::fs::read_to_string("/run/dnsmasq-wlan0.leases").ok()?;
    for line in txt.lines() {
        let mut parts = line.split_whitespace();
        let _exp = parts.next()?;
        let _mac = parts.next()?;
        if let Some(ip) = parts
            .next()
            .and_then(|s| s.parse::<std::net::IpAddr>().ok())
        {
            return Some(ip);
        }
    }
    None
}

async fn logs_ws(State(s): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| stream_logs(socket, s.logs.clone()))
}

async fn stream_logs(mut socket: WebSocket, logs: LogBus) {
    for line in logs.history() {
        if let Ok(txt) = serde_json::to_string(&line) {
            if socket.send(Message::Text(txt)).await.is_err() {
                return;
            }
        }
    }
    let mut rx = logs.subscribe();
    loop {
        match rx.recv().await {
            Ok(line) => {
                if let Ok(txt) = serde_json::to_string(&line) {
                    if socket.send(Message::Text(txt)).await.is_err() {
                        return;
                    }
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                let _ = socket
                    .send(Message::Text(format!("{{\"dropped\":{n}}}")))
                    .await;
            }
            Err(_) => return,
        }
    }
}

async fn ota_upload(State(s): State<AppState>, mut mp: Multipart) -> Response {
    while let Ok(Some(field)) = mp.next_field().await {
        let data = match field.bytes().await {
            Ok(b) => b,
            Err(e) => return (StatusCode::BAD_REQUEST, format!("read: {e}")).into_response(),
        };
        if data.is_empty() {
            continue;
        }
        if let Err(e) = ota::validate_aarch64_elf(&data) {
            return (StatusCode::BAD_REQUEST, format!("rejected: {e}")).into_response();
        }
        let staging = s.ota_staging.clone();
        let installer = s.ota_installer.clone();
        let res =
            tokio::task::spawn_blocking(move || ota::install(&data, &staging, &installer)).await;
        return match res {
            Ok(Ok(msg)) => {
                tracing::warn!("OTA installed via web ui: {msg}; restarting daemon");
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    std::process::exit(0);
                });
                (StatusCode::OK, format!("installed {msg}; restarting")).into_response()
            }
            Ok(Err(e)) => {
                (StatusCode::INTERNAL_SERVER_ERROR, format!("install: {e}")).into_response()
            }
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("join: {e}")).into_response(),
        };
    }
    (StatusCode::BAD_REQUEST, "no file field").into_response()
}

async fn log_bundle(State(s): State<AppState>) -> Response {
    let logs = s.logs.clone();
    let telem = s.shared.telemetry();
    let bundle =
        tokio::task::spawn_blocking(move || crate::diag::build_bundle(&logs, &telem)).await;
    match bundle {
        Ok(text) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"cp2aa-diag.log\"",
                ),
            ],
            text,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn usb_reset(State(s): State<AppState>) -> Response {
    match s.control.send(ControlCmd::SoftUsbReset).await {
        Ok(()) => (StatusCode::OK, "usb reset requested").into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "control loop gone").into_response(),
    }
}

async fn export_sd() -> Response {
    match tokio::process::Command::new("/usr/local/sbin/cp2aa-car-test")
        .arg("export")
        .output()
        .await
    {
        Ok(output) if output.status.success() => (
            StatusCode::OK,
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
            .into_response(),
        Ok(output) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

async fn usb_mode(State(s): State<AppState>, Json(body): Json<serde_json::Value>) -> Response {
    let Some(m) = body.get("mode").and_then(|v| v.as_str()) else {
        return (StatusCode::BAD_REQUEST, "missing mode").into_response();
    };
    match m.parse::<carplay_target::UsbMode>() {
        Ok(mode) => {
            let _ = s.control.send(ControlCmd::SetUsbMode(mode)).await;
            (StatusCode::OK, format!("switching to {mode}")).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct WifiBandRequest {
    band: String,
    channel: Option<u32>,
}

#[derive(Deserialize)]
pub struct WifiModeRequest {
    pub mode: String,
    pub ssid: Option<String>,
    pub psk: Option<String>,
}

/// Strictly validate `/api/wifi/mode` switching inputs before calling `cp2aa-wifi-mode`.
pub fn parse_wifi_mode_request(req: &WifiModeRequest) -> Result<Vec<String>, String> {
    match req.mode.trim().to_ascii_lowercase().as_str() {
        "ap" => Ok(vec!["set-ap".into()]),
        "hotspot" => {
            let ssid = req.ssid.as_deref().unwrap_or("").trim();
            if ssid.is_empty() || ssid.len() > 32 {
                return Err("hotspot ssid must be 1..=32 bytes".into());
            }
            if ssid.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err("hotspot ssid must not contain control characters".into());
            }
            match req.psk.as_deref() {
                None | Some("") => Ok(vec!["set-hotspot".into(), ssid.to_string()]),
                Some(psk) => {
                    if psk.len() < 8 || psk.len() > 63 {
                        return Err("hotspot psk must be empty (open) or 8..=63 bytes".into());
                    }
                    if psk.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        return Err("hotspot psk must not contain control characters".into());
                    }
                    Ok(vec![
                        "set-hotspot".into(),
                        ssid.to_string(),
                        psk.to_string(),
                    ])
                }
            }
        }
        other => Err(format!(
            "unsupported wifi mode '{other}' (expected 'ap' or 'hotspot')"
        )),
    }
}

pub fn parse_wifi_band_request(
    band: &str,
    channel: Option<u32>,
) -> Result<(&'static str, Vec<&'static str>), String> {
    match band.trim().to_ascii_lowercase().as_str() {
        "2.4g" => {
            if let Some(ch) = channel {
                if ch != 6 {
                    return Err(format!("unsupported 2.4g channel {ch} (expected 6)"));
                }
            }
            Ok(("2.4g", vec!["set", "2.4g"]))
        }
        "5g" => match channel {
            None => Ok(("5g", vec!["set", "5g"])),
            Some(149) => Ok(("5g", vec!["set", "5g", "149"])),
            Some(36) => Ok(("5g", vec!["set", "5g", "36"])),
            Some(ch) => Err(format!("unsupported 5g channel {ch} (expected 36 or 149)")),
        },
        other => Err(format!(
            "unsupported wifi band '{other}' (expected 2.4g or 5g)"
        )),
    }
}

async fn get_wifi_band(State(s): State<AppState>) -> Json<WifiBandInfo> {
    let info = tokio::task::spawn_blocking(query_wifi_band)
        .await
        .unwrap_or_else(|_| s.shared.wifi_band());
    s.shared.set_wifi_band(info.clone());
    Json(info)
}

async fn post_wifi_band(State(s): State<AppState>, Json(req): Json<WifiBandRequest>) -> Response {
    let args = match parse_wifi_band_request(&req.band, req.channel) {
        Ok((_, args)) => args,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    match tokio::process::Command::new("/usr/local/sbin/cp2aa-wifi-band")
        .args(&args)
        .output()
        .await
    {
        Ok(out) if out.status.success() => {
            let info = tokio::task::spawn_blocking(query_wifi_band)
                .await
                .unwrap_or_else(|_| s.shared.wifi_band());
            s.shared.set_wifi_band(info.clone());
            (StatusCode::OK, Json(info)).into_response()
        }
        Ok(out) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn get_wifi_mode(State(s): State<AppState>) -> Json<serde_json::Value> {
    if let Ok(out) = tokio::process::Command::new("/usr/local/sbin/cp2aa-wifi-mode")
        .arg("status")
        .output()
        .await
    {
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                return Json(val);
            }
        }
    }
    let telem = s.shared.telemetry();
    Json(serde_json::json!({
        "mode": "ap",
        "ssid": telem.wifi_band.ssid,
        "ip": "192.168.50.1",
        "bnep_up": telem.aa.bt_pan_connected,
        "bnep_ip": serde_json::Value::Null,
        "online": telem.youtube.online,
        "route_dev": telem.youtube.route_dev,
    }))
}

async fn post_wifi_mode(Json(req): Json<WifiModeRequest>) -> Response {
    let args = match parse_wifi_mode_request(&req) {
        Ok(a) => a,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    match tokio::process::Command::new("/usr/local/sbin/cp2aa-wifi-mode")
        .args(&args)
        .output()
        .await
    {
        Ok(out) if out.status.success() => {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                (StatusCode::OK, Json(val)).into_response()
            } else {
                (
                    StatusCode::OK,
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                )
                    .into_response()
            }
        }
        Ok(out) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn youtube_status(State(s): State<AppState>) -> Json<YoutubeState> {
    Json(
        s.youtube
            .as_ref()
            .map(YoutubeHandle::status)
            .unwrap_or_else(|| s.shared.telemetry().youtube),
    )
}

async fn youtube_control(State(s): State<AppState>, Json(cmd): Json<YoutubeCmd>) -> Response {
    let Some(ref handle) = s.youtube else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "youtube engine unavailable when not in carplay mode",
        )
            .into_response();
    };
    match handle.send_cmd(cmd) {
        Ok(()) => (StatusCode::OK, Json(handle.status())).into_response(),
        Err(e) => (StatusCode::CONFLICT, e).into_response(),
    }
}

async fn bt_pan_retry(State(s): State<AppState>) -> Response {
    let Some(ref aa) = s.aa else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "android auto bridge unavailable",
        )
            .into_response();
    };
    aa.trigger_bt_pan_connect();
    (StatusCode::OK, "Requested Bluetooth PAN Tethering connect").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::youtube::spawn_youtube_engine;
    use bridge_core::ring::VideoRing;
    use bridge_core::AudioRing;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_state(
        dir: &Path,
        youtube: Option<YoutubeHandle>,
    ) -> (AppState, mpsc::Receiver<ControlCmd>) {
        let (tx, rx) = mpsc::channel(4);
        let state = AppState {
            shared: SharedState::new(carplay_target::UsbMode::CarPlay, 30),
            logs: LogBus::new(16),
            config: Arc::new(Mutex::new(Config::default())),
            config_path: dir.join("config.json"),
            carplay_conf_path: dir.join("carplay.conf"),
            ota_staging: dir.join("ota"),
            ota_installer: dir.join("install"),
            aa: None,
            aa_cfg: Arc::new(std::sync::Mutex::new(AaConfig::default())),
            youtube,
            control: tx,
        };
        (state, rx)
    }

    #[test]
    fn index_html_is_embedded() {
        assert_eq!(env!("CARGO_PKG_VERSION"), "0.8.11");
        assert!(INDEX_HTML.contains("OPi-CP2AA"));
        assert!(INDEX_HTML.contains("v0.8.11"));
        assert!(INDEX_HTML.contains("Auto-Step 4 Profiles"));
        assert!(INDEX_HTML.contains("/api/logs/ws"));
        assert!(INDEX_HTML.contains("/api/aa/cert"));
        assert!(INDEX_HTML.contains("/api/bt/pan-retry"));
        assert!(INDEX_HTML.contains("/api/carplay/config"));
        assert!(INDEX_HTML.contains("/api/carplay/autostep"));
        assert!(INDEX_HTML.contains("/api/ota"));
        assert!(INDEX_HTML.contains("/api/wifi/band"));
        assert!(INDEX_HTML.contains("/api/wifi/mode"));
        assert!(INDEX_HTML.contains("/api/youtube/status"));
        assert!(INDEX_HTML.contains("/api/youtube/control"));
        assert!(!INDEX_HTML.contains("/api/companion.apk"));
        assert!(!INDEX_HTML.contains("/api/cast/"));
        for field in [
            "usb_old_scheme_first",
            "ncm_ntb_iphone",
            "ncm_defer_until_auth",
            "hub_quirks_minimal",
        ] {
            assert!(
                INDEX_HTML.contains(field),
                "index.html missing runtime config binding for {field}"
            );
        }
    }

    #[tokio::test]
    async fn control_commands_reach_loop() {
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(ControlCmd::SoftUsbReset).await.unwrap();
        tx.send(ControlCmd::SetUsbMode(carplay_target::UsbMode::Dev))
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(ControlCmd::SoftUsbReset)));
        assert!(matches!(
            rx.recv().await,
            Some(ControlCmd::SetUsbMode(carplay_target::UsbMode::Dev))
        ));
    }

    #[tokio::test]
    async fn carplay_config_and_autostep_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cp2aa-web-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (state, mut rx) = test_state(&dir, None);

        let auto_path = auto_step_path_for(&state.carplay_conf_path);
        assert_eq!(auto_path, dir.join("carplay-auto.state"));
        AutoStepState::mark_locked(&auto_path, AUTO_PROFILE_COUNT.saturating_sub(1));

        let Json(snap) = get_carplay_autostep(State(state.clone())).await;
        assert_eq!(snap.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(snap.schema, AUTO_STEP_SCHEMA);
        assert_eq!(snap.profile_count, AUTO_PROFILE_COUNT);
        assert_eq!(snap.profiles.len(), usize::from(AUTO_PROFILE_COUNT));
        assert!(snap.locked);

        let resp = post_carplay_config(
            State(state.clone()),
            Json(serde_json::json!({
                "usb_old_scheme_first": false,
                "ncm_ntb_iphone": true,
                "ncm_defer_until_auth": false,
                "hub_quirks_minimal": true,
                "reset_auto_step": true,
                "restart": true,
            })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let patched: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(patched["usb_old_scheme_first"], false);
        assert_eq!(patched["ncm_ntb_iphone"], true);
        assert_eq!(patched["ncm_defer_until_auth"], false);
        assert_eq!(patched["hub_quirks_minimal"], true);

        assert!(matches!(rx.try_recv(), Ok(ControlCmd::SoftUsbReset)));

        let Json(snap_after) = get_carplay_autostep(State(state.clone())).await;
        assert_eq!(snap_after.profile, 0);
        assert!(!snap_after.locked);

        let Json(reloaded) = get_carplay_config(State(state)).await;
        let reloaded_json = serde_json::to_value(reloaded).unwrap();
        assert_eq!(reloaded_json["usb_old_scheme_first"], false);
        assert_eq!(reloaded_json["ncm_ntb_iphone"], true);
        assert_eq!(reloaded_json["ncm_defer_until_auth"], false);
        assert_eq!(reloaded_json["hub_quirks_minimal"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wifi_band_and_mode_validation_and_youtube_routes() {
        assert_eq!(
            parse_wifi_band_request("2.4g", None).unwrap(),
            ("2.4g", vec!["set", "2.4g"])
        );
        assert_eq!(
            parse_wifi_band_request("5g", Some(149)).unwrap(),
            ("5g", vec!["set", "5g", "149"])
        );
        assert_eq!(
            parse_wifi_band_request("5g", Some(36)).unwrap(),
            ("5g", vec!["set", "5g", "36"])
        );
        assert!(parse_wifi_band_request("6g", None).is_err());
        assert!(parse_wifi_band_request("2.4g", Some(36)).is_err());
        assert!(parse_wifi_band_request("5g", Some(6)).is_err());

        assert_eq!(
            parse_wifi_mode_request(&WifiModeRequest {
                mode: "ap".into(),
                ssid: None,
                psk: None,
            })
            .unwrap(),
            vec!["set-ap"]
        );
        assert_eq!(
            parse_wifi_mode_request(&WifiModeRequest {
                mode: "hotspot".into(),
                ssid: Some("PhoneHotspot".into()),
                psk: Some("12345678".into()),
            })
            .unwrap(),
            vec!["set-hotspot", "PhoneHotspot", "12345678"]
        );
        assert_eq!(
            parse_wifi_mode_request(&WifiModeRequest {
                mode: "hotspot".into(),
                ssid: Some("OpenCar".into()),
                psk: Some("".into()),
            })
            .unwrap(),
            vec!["set-hotspot", "OpenCar"]
        );
        assert!(parse_wifi_mode_request(&WifiModeRequest {
            mode: "hotspot".into(),
            ssid: Some("".into()),
            psk: None,
        })
        .is_err());
        assert!(parse_wifi_mode_request(&WifiModeRequest {
            mode: "hotspot".into(),
            ssid: Some("Net".into()),
            psk: Some("short".into()),
        })
        .is_err());
        assert!(parse_wifi_mode_request(&WifiModeRequest {
            mode: "hotspot".into(),
            ssid: Some("Bad\nSSID".into()),
            psk: None,
        })
        .is_err());
        assert!(parse_wifi_mode_request(&WifiModeRequest {
            mode: "mesh".into(),
            ssid: None,
            psk: None,
        })
        .is_err());

        let dir = std::env::temp_dir().join(format!("cp2aa-web-yt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let ring = VideoRing::new(8);
        let audio = AudioRing::new();
        let yt = spawn_youtube_engine(ring, audio, None, stop.clone());
        let (state, _rx) = test_state(&dir, Some(yt));

        let bad_band = post_wifi_band(
            State(state.clone()),
            Json(WifiBandRequest {
                band: "5g".into(),
                channel: Some(6),
            }),
        )
        .await;
        assert_eq!(bad_band.status(), StatusCode::BAD_REQUEST);

        let bad_mode = post_wifi_mode(Json(WifiModeRequest {
            mode: "hotspot".into(),
            ssid: Some("X".into()),
            psk: Some("1234".into()),
        }))
        .await;
        assert_eq!(bad_mode.status(), StatusCode::BAD_REQUEST);

        let Json(yt_st) = youtube_status(State(state.clone())).await;
        assert!(!yt_st.active);

        let resp = youtube_control(State(state), Json(YoutubeCmd::Stop)).await;
        assert_eq!(resp.status(), StatusCode::OK);

        stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn aa_connect_rejects_missing_cert_with_400() {
        assert!(validate_aa_connect_status(&AaStatus {
            cert_installed: false,
            ..Default::default()
        })
        .is_err());
        assert!(validate_aa_connect_status(&AaStatus {
            cert_installed: true,
            ..Default::default()
        })
        .is_ok());

        let dir = std::env::temp_dir().join(format!("cp2aa-web-aacert-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let ring = VideoRing::new(4);
        let audio = AudioRing::new();
        let cfg = Arc::new(std::sync::Mutex::new(AaConfig::default()));
        let bridge =
            aa_sink::spawn_aa_bridge(dir.join("missing-aa"), cfg, ring, audio, stop.clone());
        let (mut state, _rx) = test_state(&dir, None);
        state.aa = Some(bridge.clone());

        if !bridge.status().cert_installed {
            let resp = aa_connect(
                State(state),
                Json(serde_json::json!({ "addr": "192.168.50.35:5277" })),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            let text = std::str::from_utf8(&body).unwrap();
            assert!(text.contains("headunit.crt"));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bt_pan_retry_endpoint_handles_missing_and_live_bridge() {
        let dir = std::env::temp_dir().join(format!("cp2aa-web-pan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (mut state, _rx) = test_state(&dir, None);
        let err_resp = bt_pan_retry(State(state.clone())).await;
        assert_eq!(err_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        let stop = Arc::new(AtomicBool::new(false));
        let ring = VideoRing::new(4);
        let audio = AudioRing::new();
        let cfg = Arc::new(std::sync::Mutex::new(AaConfig::default()));
        let bridge =
            aa_sink::spawn_aa_bridge(dir.join("missing-aa"), cfg, ring, audio, stop.clone());
        state.aa = Some(bridge);

        let ok_resp = bt_pan_retry(State(state)).await;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ok_resp.into_body(), 1024)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&body)
            .unwrap()
            .contains("Bluetooth PAN"));

        stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
