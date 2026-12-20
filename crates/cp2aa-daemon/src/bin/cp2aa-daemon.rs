//! OPi-CP2AA orchestrator daemon.
//!
//! Owns USB0 in `carplay` mode (driving CarPlay iAP2 + AirPlay video & audio to the MG3), runs the
//! Android Auto sink (`aa-sink`) on USB-A + Wireless TCP `:5288`, serves the Web UI, and — when
//! `--test-pattern` (`--hud`) is set — renders the live interactive `800×480` H.264 Standby HUD
//! whenever no Android phone is streaming, seamlessly switching to live Android Auto on connect.

use aa_sink::{spawn_aa_bridge, AaConfig};
use anyhow::Result;
use bridge_core::ring::VideoRing;
use bridge_core::AudioRing;
use carplay_target::UsbMode;
use clap::Parser;
use cp2aa_daemon::{
    config::Config,
    hud::{spawn_hud, HudActionDeps},
    logbus::{BusLayer, LogBus},
    state::{query_wifi_band, SharedState},
    web::{self, AppState, ControlCmd},
    youtube::spawn_youtube_engine,
};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tracing_subscriber::prelude::*;

#[derive(Parser, Debug)]
#[command(name = "cp2aa-daemon", version)]
struct Args {
    /// Stream the live interactive 800x480 H.264 Standby HUD whenever no phone is streaming AA.
    #[arg(long, alias = "hud")]
    test_pattern: bool,
    /// USB mode file.
    #[arg(long, default_value = carplay_target::mode::DEFAULT_MODE_FILE)]
    mode_file: PathBuf,
    /// Persistent config file.
    #[arg(long, default_value = "/data/config.json")]
    config: PathBuf,
    /// Writable data dir (OTA staging, `/data/aa` certificates, logs, `carplay.conf`).
    #[arg(long, default_value = "/data")]
    data_dir: PathBuf,
    /// Web UI bind address.
    #[arg(long, default_value = "0.0.0.0:80")]
    http: SocketAddr,
    /// OTA installer helper.
    #[arg(long, default_value = "/usr/local/sbin/cp2aa-ota-install")]
    ota_installer: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    cleanup_ota_upload(&args.data_dir.join("ota").join("upload"));

    let daemon_log_path = args.data_dir.join("logs").join("CP2AA-DAEMON.log");
    let logs = LogBus::with_file(4000, &daemon_log_path);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,cp2aa_daemon=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer().with_target(true))
        .with(BusLayer::new(logs.clone()))
        .init();

    let mode = carplay_target::mode::read_mode_file(&args.mode_file);
    let config = Config::load(&args.config);
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        ?mode,
        fps = config.fps,
        "cp2aa-daemon starting"
    );

    let shared = SharedState::new(mode, config.fps);
    shared.set_wifi_band(query_wifi_band());
    let ring = VideoRing::new(64);
    let audio_ring = AudioRing::new();
    let (control_tx, control_rx) = mpsc::channel(16);

    let aa_cfg = Arc::new(std::sync::Mutex::new(AaConfig {
        width: config.screen_w,
        height: config.screen_h,
        fps: config.fps,
        density: config.aa_dpi,
        margin_w: 0,
        margin_h: config.margin_px,
    }));

    let worker_stop = Arc::new(AtomicBool::new(false));
    let health_handle = cp2aa_daemon::health::spawn(
        shared.clone(),
        ring.clone(),
        audio_ring.clone(),
        worker_stop.clone(),
        args.data_dir.join("logs/CP2AA-HEALTH.log"),
    )?;
    let aa_handle = if mode == UsbMode::CarPlay {
        Some(spawn_aa_bridge(
            args.data_dir.join("aa"),
            aa_cfg.clone(),
            ring.clone(),
            audio_ring.clone(),
            worker_stop.clone(),
        ))
    } else {
        None
    };
    let youtube_handle = if mode == UsbMode::CarPlay {
        Some(spawn_youtube_engine(
            ring.clone(),
            audio_ring.clone(),
            aa_handle.clone(),
            worker_stop.clone(),
        ))
    } else {
        None
    };

    let config_arc = Arc::new(Mutex::new(config.clone()));
    let app = AppState {
        shared: shared.clone(),
        logs: logs.clone(),
        config: config_arc.clone(),
        config_path: args.config.clone(),
        carplay_conf_path: args.data_dir.join("carplay.conf"),
        ota_staging: args.data_dir.join("ota"),
        ota_installer: args.ota_installer.clone(),
        aa: aa_handle.clone(),
        aa_cfg: aa_cfg.clone(),
        youtube: youtube_handle.clone(),
        control: control_tx.clone(),
    };

    // Web UI
    let web_shared = shared.clone();
    let http = args.http;
    tokio::spawn(async move {
        match tokio::net::TcpListener::bind(http).await {
            Ok(listener) => {
                tracing::info!(%http, "web ui listening");
                if let Err(e) = axum::serve(listener, web::router(app)).await {
                    tracing::error!("web ui exited: {e}");
                }
            }
            Err(e) => tracing::error!("cannot bind {http}: {e} (is another cp2aa-daemon running?)"),
        }
        let _ = web_shared;
    });

    // Ring + Android Auto + Built-in YouTube + Wi-Fi band telemetry pump
    {
        let shared = shared.clone();
        let ring = ring.clone();
        let aa_telem = aa_handle.clone();
        let yt_telem = youtube_handle.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(std::time::Duration::from_millis(500));
            let mut ticks = 0u64;
            loop {
                iv.tick().await;
                ticks = ticks.wrapping_add(1);
                shared.set_ring(ring.stats());
                if let Some(ref h) = aa_telem {
                    shared.set_aa(h.status());
                }
                if let Some(ref yt) = yt_telem {
                    shared.set_youtube(yt.status());
                }
                if ticks % 10 == 0 {
                    if let Ok(info) = tokio::task::spawn_blocking(query_wifi_band).await {
                        shared.set_wifi_band(info);
                    }
                }
            }
        });
    }

    let hud_deps = HudActionDeps {
        shared: shared.clone(),
        logs: logs.clone(),
        config: config_arc,
        config_path: args.config.clone(),
        aa: aa_handle.clone(),
        aa_cfg: aa_cfg.clone(),
        youtube: youtube_handle.clone(),
        control: control_tx.clone(),
    };
    let hud = if args.test_pattern {
        Some((
            spawn_hud(hud_deps.clone(), ring.clone(), worker_stop.clone()),
            hud_deps,
        ))
    } else {
        None
    };

    let carplay_handle = if mode == UsbMode::CarPlay {
        Some(cp2aa_daemon::carplay::spawn(
            shared.clone(),
            ring.clone(),
            audio_ring.clone(),
            aa_handle.clone(),
            youtube_handle,
            hud,
            worker_stop.clone(),
        ))
    } else {
        tracing::info!("dev mode: USB0 is the desk gadget; not starting a carplay session");
        None
    };

    run_control_loop(control_rx, &args.mode_file).await;
    worker_stop.store(true, Ordering::Relaxed);
    ring.close();
    if let Some(handle) = carplay_handle {
        match tokio::task::spawn_blocking(move || handle.join()).await {
            Ok(Ok(())) => {}
            Ok(Err(panic)) => tracing::warn!("carplay thread panicked during shutdown: {panic:?}"),
            Err(join_err) => tracing::warn!("carplay shutdown join task failed: {join_err}"),
        }
    }
    let _ = tokio::task::spawn_blocking(move || health_handle.join()).await;
    logs.shutdown_file();
    Ok(())
}

fn cleanup_ota_upload(upload_dir: &Path) {
    if upload_dir.exists() {
        let _ = std::fs::remove_dir_all(upload_dir);
    }
}

async fn run_control_loop(mut rx: mpsc::Receiver<ControlCmd>, mode_file: &std::path::Path) {
    let mut sig = signal_stream();
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(ControlCmd::SoftUsbReset) => {
                    tracing::warn!("soft USB reset: restarting daemon service");
                    match tokio::process::Command::new("systemctl").args(["--no-block", "restart", "cp2aa-daemon.service"]).status().await {
                        Ok(status) if status.success() => {},
                        other => tracing::error!("USB reset could not restart service: {other:?}"),
                    }
                }
                Some(ControlCmd::SetUsbMode(mode)) => {
                    tracing::warn!(%mode, "USB mode switch requested");
                    if let Err(e) = carplay_target::mode::write_mode_file(mode_file, mode) {
                        tracing::error!("cannot write {}: {e}", mode_file.display());
                    } else if mode == UsbMode::Dev {
                        tracing::warn!("wrote dev mode; run `cp2aa-ctl apply` or reboot to rebuild the gadget");
                    }
                }
                None => break,
            },
            _ = &mut sig => { tracing::info!("signal received, shutting down"); break; }
        }
    }
}

fn signal_stream() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate()).expect("sigterm");
            let mut int = signal(SignalKind::interrupt()).expect("sigint");
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_accepts_both_test_pattern_and_hud_flags() {
        let a = Args::try_parse_from(["cp2aa-daemon", "--test-pattern"]).unwrap();
        assert!(a.test_pattern);
        let b = Args::try_parse_from(["cp2aa-daemon", "--hud"]).unwrap();
        assert!(b.test_pattern);
    }

    #[test]
    fn cleanup_ota_upload_removes_stale_staging_dir() {
        let dir = std::env::temp_dir().join(format!("cp2aa-ota-clean-{}", std::process::id()));
        let up = dir.join("upload");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&up).unwrap();
        std::fs::write(up.join("stale.bin"), b"123").unwrap();
        cleanup_ota_upload(&up);
        assert!(!up.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
