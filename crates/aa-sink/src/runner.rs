//! Background Android Auto Sink orchestrator (`AaBridge`):
//! - Polls the Orange Pi Zero 2 USB-A host port (excluding USB0 CarPlay!) via [`UsbProber`]
//! - Listens on TCP `0.0.0.0:5288` for wireless/Wi-Fi Android Auto connections (and supports
//!   outbound TCP connect to `<phone_ip>:5277` for Android Auto Head Unit Server mode)
//! - Streams zero-copy H.264 `AVCC` frames into [`VideoRing`] and forwards MG3 touch + night mode

use crate::aoa::AccessoryIdentity;
use crate::bt_wireless::spawn_bt_wireless;
use crate::proto::CH_MEDIA_AUDIO;
use crate::session::{AaConfig, AaEvent, AaPhase, AaSession, AaVideoConverter};
use crate::tls::{AaIdentity, AaTlsClient};
use crate::usb::{Accessory, ProbeOutcome, UsbProber};
use bridge_core::ring::{VideoRing, VideoSource};
use bridge_core::AudioRing;
use serde::Serialize;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_WIRELESS_AA_PORT: u16 = 5288;
const WIRELESS_AA_STALE_RX_TIMEOUT: Duration = Duration::from_secs(25);
const WIRELESS_AA_RECONNECT_GRACE: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, Serialize, Default)]
pub struct AaStatus {
    pub state: String,
    pub cert_installed: bool,
    pub cert_source: Option<String>,
    pub transport: Option<String>,
    pub phone_name: Option<String>,
    pub frames_forwarded: u64,
    pub audio_chunks_forwarded: u64,
    pub mic_chunks_forwarded: u64,
    pub last_error: Option<String>,
    pub bt_ready: bool,
    pub bt_connected_device: Option<String>,
    pub wireless_stage: Option<String>,
    pub session_connected: bool,
    pub native_paused: bool,
    pub bt_pan_connected: bool,
    pub bt_pan_iface: Option<String>,
    pub bt_pan_last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum AaInputCmd {
    Touch {
        down: bool,
        x: u32,
        y: u32,
        max_x: u32,
        max_y: u32,
    },
    ClearTouch,
    NightMode(bool),
    MediaKey {
        usage_page: u16,
        usage: u16,
        down: bool,
    },
    RequestKeyframe,
    SetVideoFocus {
        projected: bool,
    },
    PauseMediaAudio,
    SetYoutubeAudioActive(bool),
    ConnectTcp(SocketAddr),
    RestartSession,
}

#[derive(Clone, Default)]
struct AaCoordinatorWake {
    inner: Arc<(Mutex<u64>, Condvar)>,
}

impl AaCoordinatorWake {
    fn notify(&self) {
        let (lock, cv) = &*self.inner;
        let mut seq = lock.lock().unwrap();
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    fn snapshot(&self) -> u64 {
        *self.inner.0.lock().unwrap()
    }

    fn wait_from(&self, seen_seq: u64, timeout: Duration) {
        let (lock, cv) = &*self.inner;
        let guard = lock.lock().unwrap();
        if *guard == seen_seq {
            let _ = cv.wait_timeout(guard, timeout);
        }
    }
}

#[derive(Clone)]
pub struct AaBridgeHandle {
    status: Arc<Mutex<AaStatus>>,
    streaming: Arc<AtomicBool>,
    session_connected: Arc<AtomicBool>,
    exited_to_native: Arc<AtomicBool>,
    youtube_audio_active: Arc<AtomicBool>,
    night_mode: Arc<AtomicBool>,
    active_tx: Arc<Mutex<Option<ActiveSessionTx>>>,
    dial_tx: mpsc::Sender<SocketAddr>,
    dial_wake: AaCoordinatorWake,
    pan_retry_requested: Arc<AtomicBool>,
    aa_reconnect_requested: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    bt_notify: Arc<tokio::sync::Notify>,
    cert_dir: PathBuf,
}

#[derive(Debug, Clone)]
struct StampedInput {
    cmd: AaInputCmd,
    ts_ns: u64,
}

struct ActiveSessionTx {
    wake_tx: mpsc::SyncSender<ConnMsg>,
    input_tx: mpsc::Sender<StampedInput>,
}

struct ActiveTcpAbort {
    preempted: Arc<AtomicBool>,
    wake_tx: mpsc::SyncSender<ConnMsg>,
    stream: TcpStream,
}

impl ActiveTcpAbort {
    fn preempt(&self) {
        self.preempted.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
        let _ = self.wake_tx.try_send(ConnMsg::RxClosed(Some(
            "preempted by newer inbound wireless AA TCP connection".into(),
        )));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionOutcome {
    restart_requested: bool,
    was_connected: bool,
    clean_phone_byebye: bool,
    was_native_paused: bool,
}

fn should_auto_reconnect_after_tcp_drop(
    outcome: SessionOutcome,
    preempted: bool,
    pending_tcp: usize,
    youtube_active: bool,
    stop: bool,
) -> bool {
    if stop
        || preempted
        || pending_tcp > 0
        || outcome.clean_phone_byebye
        || outcome.was_native_paused
        || youtube_active
    {
        return false;
    }
    outcome.restart_requested || outcome.was_connected
}

fn dec_pending_tcp(counter: &AtomicUsize) {
    let _ = counter.fetch_update(Ordering::AcqRel, Ordering::Relaxed, |v| {
        Some(v.saturating_sub(1))
    });
}

enum ConnMsg {
    Rx(Vec<u8>),
    RxClosed(Option<String>),
    Wake,
}

impl AaBridgeHandle {
    pub fn status(&self) -> AaStatus {
        self.status.lock().unwrap().clone()
    }

    /// Re-scan certificate directories on disk and update cached status fields.
    pub fn refresh_cert_status(&self) {
        let mut s = self.status.lock().unwrap();
        if let Ok(id) = AaIdentity::discover(Some(&self.cert_dir)) {
            s.cert_installed = true;
            s.cert_source = Some(id.source.display().to_string());
            if s.state == "waiting_for_cert" || s.state.is_empty() {
                s.state = "waiting_for_phone".into();
            }
        } else {
            s.cert_installed = false;
            s.cert_source = None;
            if !self.streaming.load(Ordering::Relaxed)
                && !self.session_connected.load(Ordering::Relaxed)
            {
                s.state = "waiting_for_cert".into();
            }
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    pub fn is_session_connected(&self) -> bool {
        self.session_connected.load(Ordering::Relaxed)
    }

    pub fn take_exited_to_native(&self) -> bool {
        self.exited_to_native.swap(false, Ordering::AcqRel)
    }

    pub fn cert_dir(&self) -> &std::path::Path {
        &self.cert_dir
    }

    /// Wake the Bluetooth PAN NAP worker opportunistically without clearing retry backoff.
    pub fn nudge_bt_pan(&self) {
        #[cfg(target_os = "linux")]
        self.bt_notify.notify_one();
    }

    /// Wake the Bluetooth PAN NAP worker immediately and clear its failure backoff.
    pub fn trigger_bt_pan_connect(&self) {
        self.pan_retry_requested.store(true, Ordering::Release);
        #[cfg(target_os = "linux")]
        self.bt_notify.notify_one();
    }

    /// Trigger a Wireless Android Auto BT RFCOMM / HFP reconnect when no live session is active.
    pub fn trigger_wireless_reconnect(&self) {
        self.aa_reconnect_requested.store(true, Ordering::Release);
        #[cfg(target_os = "linux")]
        self.bt_notify.notify_one();
    }

    pub fn send_input(&self, cmd: AaInputCmd) {
        if let AaInputCmd::SetYoutubeAudioActive(active) = cmd {
            self.youtube_audio_active.store(active, Ordering::Relaxed);
            return;
        }
        if let AaInputCmd::ConnectTcp(addr) = cmd {
            let _ = self.dial_tx.send(addr);
            self.dial_wake.notify();
            return;
        }
        if let AaInputCmd::NightMode(night) = cmd {
            self.night_mode.store(night, Ordering::Release);
        }
        let ts_ns = monotonic_ns();
        if let Some(ref target) = *self.active_tx.lock().unwrap() {
            if let Err(e) = target.input_tx.send(StampedInput { cmd, ts_ns }) {
                tracing::warn!("aa: input channel closed, dropping input cmd: {e}");
                return;
            }
            let _ = target.wake_tx.try_send(ConnMsg::Wake);
        }
    }
}

pub fn spawn_aa_bridge(
    cert_dir: PathBuf,
    cfg: Arc<Mutex<AaConfig>>,
    ring: VideoRing,
    audio_ring: AudioRing,
    stop: Arc<AtomicBool>,
) -> AaBridgeHandle {
    // Auto-provision `/data/aa` from `/boot/CP2AA-AA` if user copied cert files onto SD boot FAT.
    let boot_aa = PathBuf::from("/boot/CP2AA-AA");
    if !cert_dir.join("headunit.crt").exists() && boot_aa.join("headunit.crt").exists() {
        if let (Ok(crt), Ok(key)) = (
            std::fs::read(boot_aa.join("headunit.crt")),
            std::fs::read(boot_aa.join("headunit.key")),
        ) {
            match AaIdentity::install_pem(&cert_dir, &crt, &key) {
                Ok(_) => tracing::info!(
                    "aa: provisioned headunit cert from /boot/CP2AA-AA -> {}",
                    cert_dir.display()
                ),
                Err(e) => tracing::warn!("aa: /boot/CP2AA-AA cert invalid: {e:#}"),
            }
        }
    }

    let initial_cert = AaIdentity::discover(Some(&cert_dir)).ok();
    let status = Arc::new(Mutex::new(AaStatus {
        state: if initial_cert.is_some() {
            "waiting_for_phone".into()
        } else {
            "waiting_for_cert".into()
        },
        cert_installed: initial_cert.is_some(),
        cert_source: initial_cert.map(|id| id.source.display().to_string()),
        ..Default::default()
    }));
    let streaming = Arc::new(AtomicBool::new(false));
    let session_connected = Arc::new(AtomicBool::new(false));
    let last_aa_rx_ms = Arc::new(AtomicU64::new(0));
    let exited_to_native = Arc::new(AtomicBool::new(false));
    let youtube_audio_active = Arc::new(AtomicBool::new(false));
    let night_mode = Arc::new(AtomicBool::new(false));
    let active_tx: Arc<Mutex<Option<ActiveSessionTx>>> = Arc::new(Mutex::new(None));
    let active_tcp: Arc<Mutex<Option<ActiveTcpAbort>>> = Arc::new(Mutex::new(None));
    let (dial_tx, dial_rx) = mpsc::channel::<SocketAddr>();
    let (tcp_conn_tx, tcp_conn_rx) = mpsc::sync_channel::<(TcpStream, String)>(2);
    let pending_tcp_count = Arc::new(AtomicUsize::new(0));
    let coord_wake = AaCoordinatorWake::default();
    let pan_retry_requested = Arc::new(AtomicBool::new(false));
    let aa_reconnect_requested = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let bt_notify = Arc::new(tokio::sync::Notify::new());

    spawn_bt_wireless(
        status.clone(),
        streaming.clone(),
        session_connected.clone(),
        last_aa_rx_ms.clone(),
        pan_retry_requested.clone(),
        aa_reconnect_requested.clone(),
        audio_ring.clone(),
        #[cfg(target_os = "linux")]
        bt_notify.clone(),
        stop.clone(),
    );

    // TCP listener on 0.0.0.0:5288 for Wireless Android Auto projection
    {
        let stop_tcp = stop.clone();
        let tx = tcp_conn_tx.clone();
        let tcp_wake = coord_wake.clone();
        let tcp_abort_slot = active_tcp.clone();
        let pending_counter = pending_tcp_count.clone();
        let _ = std::thread::Builder::new()
            .name("cp2aa-aa-tcp".into())
            .spawn(move || {
                let bind_addr = SocketAddr::from(([0, 0, 0, 0], DEFAULT_WIRELESS_AA_PORT));
                let Ok(listener) = TcpListener::bind(bind_addr) else {
                    tracing::warn!("aa: could not bind TCP {bind_addr}");
                    return;
                };
                let _ = listener.set_nonblocking(true);
                tracing::info!("aa: listening for wireless AA on {bind_addr}");
                while !stop_tcp.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_nodelay(true);
                            tune_wireless_aa_tcp_socket(&stream);
                            if let Some(prev) = tcp_abort_slot.lock().unwrap().as_ref() {
                                tracing::info!(
                                    "aa: incoming TCP {peer} preempting previous wireless session"
                                );
                                prev.preempt();
                            }
                            pending_counter.fetch_add(1, Ordering::AcqRel);
                            if tx.try_send((stream, format!("tcp:{peer}"))).is_err() {
                                dec_pending_tcp(&pending_counter);
                            }
                            tcp_wake.notify();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            wait_accept_poll(&listener, 50);
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(500)),
                    }
                }
            });
    }

    // Main AA coordinator thread (USB-A AOA2 + TCP sessions)
    {
        let status = status.clone();
        let streaming = streaming.clone();
        let session_connected = session_connected.clone();
        let last_aa_rx_ms = last_aa_rx_ms.clone();
        let exited_to_native = exited_to_native.clone();
        let youtube_audio_active = youtube_audio_active.clone();
        let night_mode = night_mode.clone();
        let active_tx = active_tx.clone();
        let cert_dir = cert_dir.clone();
        let loop_wake = coord_wake.clone();
        let loop_aa_reconnect = aa_reconnect_requested.clone();
        #[cfg(target_os = "linux")]
        let loop_bt_notify = bt_notify.clone();
        let _ = std::thread::Builder::new()
            .name("cp2aa-aa".into())
            .spawn(move || {
                let mut prober = UsbProber::default();
                let aoa_id = AccessoryIdentity::default();
                let mut logged_missing_cert = false;

                while !stop.load(Ordering::Relaxed) {
                    let identity = match AaIdentity::discover(Some(&cert_dir)) {
                        Ok(id) => {
                            logged_missing_cert = false;
                            let mut st = status.lock().unwrap();
                            st.cert_installed = true;
                            st.cert_source = Some(id.source.display().to_string());
                            if st.state == "starting" || st.state == "waiting_for_cert" {
                                st.state = "waiting_for_phone".into();
                            }
                            drop(st);
                            id
                        }
                        Err(e) => {
                            if !logged_missing_cert {
                                tracing::warn!(
                                    "aa: waiting for headunit.crt + headunit.key in {}: {e}",
                                    cert_dir.display()
                                );
                                logged_missing_cert = true;
                            }
                            {
                                let mut st = status.lock().unwrap();
                                st.cert_installed = false;
                                st.cert_source = None;
                                st.state = "waiting_for_cert".into();
                            }
                            for _ in 0..10 {
                                drain_pending_without_cert(
                                    &dial_rx,
                                    &tcp_conn_rx,
                                    &pending_tcp_count,
                                    &status,
                                );
                                if stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(200));
                            }
                            continue;
                        }
                    };

                    let wake_seq = loop_wake.snapshot();

                    // 1. Outbound TCP dial request (e.g. phone Head Unit Server :5277)
                    if let Ok(addr) = dial_rx.try_recv() {
                        tracing::info!("aa: dialing phone head-unit server at {addr}");
                        match TcpStream::connect_timeout(&addr, Duration::from_secs(4)) {
                            Ok(stream) => {
                                let _ = stream.set_nodelay(true);
                                tune_wireless_aa_tcp_socket(&stream);
                                let cur_cfg = cfg.lock().unwrap().clone();
                                run_tcp_session(
                                    stream,
                                    format!("tcp:{addr}"),
                                    &identity,
                                    cur_cfg,
                                    &ring,
                                    &audio_ring,
                                    &status,
                                    &streaming,
                                    &session_connected,
                                    &last_aa_rx_ms,
                                    &exited_to_native,
                                    &youtube_audio_active,
                                    &night_mode,
                                    &active_tx,
                                    &active_tcp,
                                    &pending_tcp_count,
                                    &loop_wake,
                                    &loop_aa_reconnect,
                                    #[cfg(target_os = "linux")]
                                    Some(&loop_bt_notify),
                                    &stop,
                                );
                                continue;
                            }
                            Err(e) => {
                                status.lock().unwrap().last_error =
                                    Some(format!("dial {addr}: {e}"));
                            }
                        }
                    }

                    // 2. Inbound Wireless AA TCP connection (:5288)
                    if let Ok((stream, label)) = tcp_conn_rx.try_recv() {
                        dec_pending_tcp(&pending_tcp_count);
                        let cur_cfg = cfg.lock().unwrap().clone();
                        run_tcp_session(
                            stream,
                            label,
                            &identity,
                            cur_cfg,
                            &ring,
                            &audio_ring,
                            &status,
                            &streaming,
                            &session_connected,
                            &last_aa_rx_ms,
                            &exited_to_native,
                            &youtube_audio_active,
                            &night_mode,
                            &active_tx,
                            &active_tcp,
                            &pending_tcp_count,
                            &loop_wake,
                            &loop_aa_reconnect,
                            #[cfg(target_os = "linux")]
                            Some(&loop_bt_notify),
                            &stop,
                        );
                        continue;
                    }

                    // 3. Wired USB-A AOA2 phone detection
                    match prober.poll(&aoa_id) {
                        Ok(ProbeOutcome::AccessoryOpen(acc)) => {
                            let cur_cfg = cfg.lock().unwrap().clone();
                            run_usb_session(
                                acc,
                                &identity,
                                cur_cfg,
                                &ring,
                                &audio_ring,
                                &status,
                                &streaming,
                                &session_connected,
                                &exited_to_native,
                                &youtube_audio_active,
                                &night_mode,
                                &active_tx,
                                &stop,
                            );
                        }
                        Ok(ProbeOutcome::SwitchingToAccessory) => {
                            status.lock().unwrap().state = "switching_aoa".into();
                            loop_wake.wait_from(wake_seq, Duration::from_millis(1200));
                        }
                        Ok(ProbeOutcome::NoPhone) => {
                            status.lock().unwrap().state = "waiting_for_phone".into();
                            loop_wake.wait_from(wake_seq, Duration::from_millis(800));
                        }
                        Err(e) => {
                            tracing::debug!("aa: usb poll transient: {e}");
                            loop_wake.wait_from(wake_seq, Duration::from_secs(1));
                        }
                    }
                }
            });
    }

    AaBridgeHandle {
        status,
        streaming,
        session_connected,
        exited_to_native,
        youtube_audio_active,
        night_mode,
        active_tx,
        dial_tx,
        dial_wake: coord_wake,
        pan_retry_requested,
        aa_reconnect_requested,
        #[cfg(target_os = "linux")]
        bt_notify,
        cert_dir,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_usb_session(
    acc: Accessory,
    identity: &AaIdentity,
    cfg: AaConfig,
    ring: &VideoRing,
    audio_ring: &AudioRing,
    status: &Arc<Mutex<AaStatus>>,
    streaming: &Arc<AtomicBool>,
    session_connected: &Arc<AtomicBool>,
    exited_to_native: &Arc<AtomicBool>,
    youtube_audio_active: &Arc<AtomicBool>,
    night_mode: &Arc<AtomicBool>,
    active_tx: &Arc<Mutex<Option<ActiveSessionTx>>>,
    stop: &Arc<AtomicBool>,
) {
    let desc = acc.describe().to_string();
    tracing::info!("aa: opened Android accessory {desc}");
    let (tx, rx) = mpsc::sync_channel::<ConnMsg>(256);
    let (input_tx, input_rx) = mpsc::channel::<StampedInput>();
    let reader_acc = acc.clone();
    let reader_stop = Arc::new(AtomicBool::new(false));
    let r_stop = reader_stop.clone();
    let r_tx = tx.clone();
    let _ = std::thread::Builder::new()
        .name("cp2aa-aa-rx".into())
        .spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            while !r_stop.load(Ordering::Relaxed) {
                match reader_acc.read(&mut buf, Duration::from_secs(10)) {
                    Ok(0) => continue,
                    Ok(n) => {
                        if r_tx.send(ConnMsg::Rx(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = r_tx.send(ConnMsg::RxClosed(Some(e.to_string())));
                        break;
                    }
                }
            }
        });

    let no_rx_ts = AtomicU64::new(0);
    let _ = drive_session(
        desc,
        identity,
        cfg,
        ring,
        audio_ring,
        status,
        streaming,
        session_connected,
        &no_rx_ts,
        exited_to_native,
        youtube_audio_active,
        night_mode,
        active_tx,
        #[cfg(target_os = "linux")]
        None,
        stop,
        tx,
        rx,
        input_tx,
        input_rx,
        |wire| acc.write(wire).map_err(anyhow::Error::from),
    );
    reader_stop.store(true, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
fn run_tcp_session(
    mut stream: TcpStream,
    label: String,
    identity: &AaIdentity,
    cfg: AaConfig,
    ring: &VideoRing,
    audio_ring: &AudioRing,
    status: &Arc<Mutex<AaStatus>>,
    streaming: &Arc<AtomicBool>,
    session_connected: &Arc<AtomicBool>,
    last_aa_rx_ms: &Arc<AtomicU64>,
    exited_to_native: &Arc<AtomicBool>,
    youtube_audio_active: &Arc<AtomicBool>,
    night_mode: &Arc<AtomicBool>,
    active_tx: &Arc<Mutex<Option<ActiveSessionTx>>>,
    active_tcp: &Arc<Mutex<Option<ActiveTcpAbort>>>,
    pending_tcp_count: &Arc<AtomicUsize>,
    coord_wake: &AaCoordinatorWake,
    aa_reconnect_requested: &Arc<AtomicBool>,
    #[cfg(target_os = "linux")] bt_notify: Option<&Arc<tokio::sync::Notify>>,
    stop: &Arc<AtomicBool>,
) {
    tracing::info!("aa: starting TCP Android Auto session on {label}");
    let Ok(mut reader_sock) = stream.try_clone() else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(8)));
    let (tx, rx) = mpsc::sync_channel::<ConnMsg>(256);
    let (input_tx, input_rx) = mpsc::channel::<StampedInput>();
    let preempted = Arc::new(AtomicBool::new(false));
    if let Ok(abort_sock) = stream.try_clone() {
        *active_tcp.lock().unwrap() = Some(ActiveTcpAbort {
            preempted: preempted.clone(),
            wake_tx: tx.clone(),
            stream: abort_sock,
        });
    }
    let reader_stop = Arc::new(AtomicBool::new(false));
    let r_stop = reader_stop.clone();
    let r_tx = tx.clone();
    let _ = std::thread::Builder::new()
        .name("cp2aa-aa-tcprx".into())
        .spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            while !r_stop.load(Ordering::Relaxed) {
                match reader_sock.read(&mut buf) {
                    Ok(0) => {
                        let _ = r_tx.send(ConnMsg::RxClosed(None));
                        break;
                    }
                    Ok(n) => {
                        if r_tx.send(ConnMsg::Rx(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = r_tx.send(ConnMsg::RxClosed(Some(e.to_string())));
                        break;
                    }
                }
            }
        });

    let outcome = drive_session(
        label,
        identity,
        cfg,
        ring,
        audio_ring,
        status,
        streaming,
        session_connected,
        last_aa_rx_ms,
        exited_to_native,
        youtube_audio_active,
        night_mode,
        active_tx,
        #[cfg(target_os = "linux")]
        bt_notify,
        stop,
        tx,
        rx,
        input_tx,
        input_rx,
        |wire| stream.write_all(wire).map_err(anyhow::Error::from),
    );
    *active_tcp.lock().unwrap() = None;
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
    drop(stream);
    reader_stop.store(true, Ordering::Relaxed);

    if outcome.restart_requested {
        std::thread::sleep(Duration::from_millis(250));
        aa_reconnect_requested.store(true, Ordering::Release);
    } else if should_auto_reconnect_after_tcp_drop(
        outcome,
        preempted.load(Ordering::Acquire),
        pending_tcp_count.load(Ordering::Acquire),
        youtube_audio_active.load(Ordering::Relaxed),
        stop.load(Ordering::Relaxed),
    ) {
        let deadline = Instant::now() + WIRELESS_AA_RECONNECT_GRACE;
        while Instant::now() < deadline
            && pending_tcp_count.load(Ordering::Acquire) == 0
            && !stop.load(Ordering::Relaxed)
        {
            let wake_seq = coord_wake.snapshot();
            if pending_tcp_count.load(Ordering::Acquire) > 0 || stop.load(Ordering::Relaxed) {
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            coord_wake.wait_from(wake_seq, rem);
        }
        if should_auto_reconnect_after_tcp_drop(
            outcome,
            preempted.load(Ordering::Acquire),
            pending_tcp_count.load(Ordering::Acquire),
            youtube_audio_active.load(Ordering::Relaxed),
            stop.load(Ordering::Relaxed),
        ) {
            tracing::info!(
                "aa: wireless TCP dropped without phone re-dial within {}ms; triggering BT AA reconnect",
                WIRELESS_AA_RECONNECT_GRACE.as_millis()
            );
            aa_reconnect_requested.store(true, Ordering::Release);
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(notify) = bt_notify {
        notify.notify_one();
    }
}

#[allow(clippy::too_many_arguments)]
fn drive_session(
    transport_label: String,
    identity: &AaIdentity,
    cfg: AaConfig,
    ring: &VideoRing,
    audio_ring: &AudioRing,
    status: &Arc<Mutex<AaStatus>>,
    streaming: &Arc<AtomicBool>,
    session_connected: &Arc<AtomicBool>,
    last_aa_rx_ms: &AtomicU64,
    exited_to_native: &Arc<AtomicBool>,
    youtube_audio_active: &Arc<AtomicBool>,
    night_mode: &Arc<AtomicBool>,
    active_tx: &Arc<Mutex<Option<ActiveSessionTx>>>,
    #[cfg(target_os = "linux")] bt_notify: Option<&Arc<tokio::sync::Notify>>,
    stop: &Arc<AtomicBool>,
    tx: mpsc::SyncSender<ConnMsg>,
    rx: mpsc::Receiver<ConnMsg>,
    input_tx: mpsc::Sender<StampedInput>,
    input_rx: mpsc::Receiver<StampedInput>,
    mut write_fn: impl FnMut(&[u8]) -> anyhow::Result<()>,
) -> SessionOutcome {
    if !youtube_audio_active.load(Ordering::Relaxed) {
        audio_ring.clear();
    }
    let tls = match AaTlsClient::new(identity) {
        Ok(t) => t,
        Err(e) => {
            status.lock().unwrap().last_error = Some(format!("TLS init: {e}"));
            return SessionOutcome {
                restart_requested: false,
                was_connected: false,
                clean_phone_byebye: false,
                was_native_paused: false,
            };
        }
    };
    let mut session = AaSession::new(cfg, Box::new(tls));
    session.set_initial_night_mode(night_mode.load(Ordering::Acquire));
    let mut converter = AaVideoConverter::default();
    let mut restart_requested = false;
    let mut clean_phone_byebye = false;
    let mut was_connected = false;
    let mut was_native_paused = false;
    let mut last_rx_at = Instant::now();
    let is_tcp_transport = transport_label.starts_with("tcp:");
    if is_tcp_transport {
        last_aa_rx_ms.store(0, Ordering::Release);
    }
    session_connected.store(false, Ordering::Relaxed);
    exited_to_native.store(false, Ordering::Relaxed);
    {
        let mut st = status.lock().unwrap();
        st.state = "handshaking".into();
        st.transport = Some(transport_label.clone());
        st.phone_name = None;
        st.session_connected = false;
        st.native_paused = false;
    }
    *active_tx.lock().unwrap() = Some(ActiveSessionTx {
        wake_tx: tx,
        input_tx,
    });

    let mut apply_events = |evs: Vec<AaEvent>| -> anyhow::Result<bool> {
        for ev in evs {
            match ev {
                AaEvent::Write(wire) => write_fn(&wire)?,
                AaEvent::Phase(p) => {
                    let mut st = status.lock().unwrap();
                    match p {
                        AaPhase::Version | AaPhase::TlsHandshake | AaPhase::ServiceDiscovery => {
                            st.state = "handshaking".into();
                        }
                        AaPhase::Streaming => {
                            session_connected.store(true, Ordering::Relaxed);
                            st.session_connected = true;
                            if transport_label.starts_with("tcp:") {
                                st.wireless_stage = Some("streaming".into());
                            }
                            if !st.native_paused {
                                st.state = "connected".into();
                            }
                        }
                        AaPhase::Closed => {
                            session_connected.store(false, Ordering::Relaxed);
                            st.session_connected = false;
                            st.native_paused = false;
                            st.state = "waiting_for_phone".into();
                        }
                    }
                }
                AaEvent::PhoneIdentified { name, model_label } => {
                    let full = if model_label.is_empty() || model_label == name {
                        name
                    } else {
                        format!("{name} ({model_label})")
                    };
                    status.lock().unwrap().phone_name = Some(full);
                }
                AaEvent::VideoStarted => {
                    exited_to_native.store(false, Ordering::Relaxed);
                    ring.set_active_source(VideoSource::AndroidAuto);
                    streaming.store(true, Ordering::Relaxed);
                    {
                        let mut st = status.lock().unwrap();
                        st.native_paused = false;
                        st.state = "streaming".into();
                    }
                    if transport_label.starts_with("tcp:") {
                        #[cfg(target_os = "linux")]
                        if let Some(notify) = bt_notify {
                            notify.notify_one();
                        }
                    }
                    tracing::info!("aa: live H.264 projection started on {transport_label}");
                }
                AaEvent::VideoStopped => {
                    streaming.store(false, Ordering::Relaxed);
                }
                AaEvent::VideoFocusChanged { projected } => {
                    if !projected {
                        streaming.store(false, Ordering::Relaxed);
                        exited_to_native.store(true, Ordering::Release);
                        {
                            let mut st = status.lock().unwrap();
                            st.native_paused = true;
                            st.state = "native_paused".into();
                        }
                        if ring.active_source() == VideoSource::AndroidAuto {
                            ring.set_active_source(VideoSource::TestPattern);
                        }
                        tracing::info!("aa: phone released video focus to native HUD");
                    } else {
                        exited_to_native.store(false, Ordering::Release);
                        let was_paused = {
                            let mut st = status.lock().unwrap();
                            let prev = st.native_paused;
                            st.native_paused = false;
                            if prev {
                                st.state = "streaming".into();
                            }
                            prev
                        };
                        if was_paused {
                            ring.set_active_source(VideoSource::AndroidAuto);
                            streaming.store(true, Ordering::Relaxed);
                            tracing::info!("aa: resumed projected AA video focus");
                        }
                    }
                }
                AaEvent::VideoCodecConfig(bytes) => {
                    converter.on_codec_config(&bytes);
                }
                AaEvent::VideoFrame {
                    timestamp_us,
                    annexb,
                } => {
                    if status.lock().unwrap().native_paused {
                        continue;
                    }
                    if let Some(frame) = converter.on_video_frame(timestamp_us, annexb) {
                        if !streaming.swap(true, Ordering::Relaxed)
                            || ring.active_source() != VideoSource::AndroidAuto
                        {
                            ring.set_active_source(VideoSource::AndroidAuto);
                        }
                        ring.push_from(VideoSource::AndroidAuto, frame);
                        let mut st = status.lock().unwrap();
                        st.frames_forwarded += 1;
                        st.state = "streaming".into();
                    }
                }
                AaEvent::AudioPcm { channel, pcm_s16le } => {
                    if forward_audio_event(
                        channel,
                        &pcm_s16le,
                        ring,
                        audio_ring,
                        youtube_audio_active.load(Ordering::Relaxed),
                    ) {
                        status.lock().unwrap().audio_chunks_forwarded += 1;
                    }
                }
                AaEvent::MicRequested(open) => {
                    audio_ring.set_mic_requested(open);
                }
                AaEvent::Closed(reason) => {
                    if reason == crate::session::RESTART_SESSION_REASON {
                        restart_requested = true;
                        tracing::info!(
                            "aa: closing session cleanly to reload updated display config"
                        );
                    } else {
                        if reason.starts_with(crate::session::PHONE_BYEBYE_PREFIX) {
                            clean_phone_byebye = true;
                        }
                        status.lock().unwrap().last_error = Some(reason);
                    }
                    return Ok(false);
                }
            }
        }
        Ok(true)
    };

    if let Err(e) = session.start().and_then(&mut apply_events) {
        status.lock().unwrap().last_error = Some(format!("start: {e}"));
        was_connected |= session_connected.load(Ordering::Relaxed);
        was_native_paused |= exited_to_native.load(Ordering::Relaxed);
        session_connected.store(false, Ordering::Relaxed);
        exited_to_native.store(false, Ordering::Relaxed);
        streaming.store(false, Ordering::Relaxed);
        audio_ring.set_mic_requested(false);
        *active_tx.lock().unwrap() = None;
        let mut st = status.lock().unwrap();
        st.session_connected = false;
        st.native_paused = false;
        return SessionOutcome {
            restart_requested,
            was_connected,
            clean_phone_byebye,
            was_native_paused,
        };
    }

    let mut last_mic_tx = Instant::now();
    let mic_silence_20ms = [0u8; 640]; // 320 samples @ 16 kHz mono s16le

    while !stop.load(Ordering::Relaxed) {
        if !drain_pending_inputs(&mut session, &input_rx, &mut apply_events) {
            break;
        }
        let poll_wait = if audio_ring.is_mic_requested() {
            Duration::from_millis(15)
        } else {
            Duration::from_millis(250)
        };
        match rx.recv_timeout(poll_wait) {
            Ok(ConnMsg::Wake) => {
                if !drain_pending_inputs(&mut session, &input_rx, &mut apply_events) {
                    break;
                }
            }
            Ok(ConnMsg::Rx(first)) => {
                let mut pending = Some(first);
                let mut drained = 0usize;
                let mut should_break = false;
                while let Some(bytes) = pending.take() {
                    last_rx_at = Instant::now();
                    if is_tcp_transport {
                        last_aa_rx_ms.store(monotonic_ms().max(1), Ordering::Release);
                    }
                    match session.on_bytes(&bytes).and_then(&mut apply_events) {
                        Ok(true) => {}
                        Ok(false) => {
                            should_break = true;
                            break;
                        }
                        Err(e) => {
                            tracing::warn!("aa: session error on {transport_label}: {e:#}");
                            status.lock().unwrap().last_error = Some(e.to_string());
                            should_break = true;
                            break;
                        }
                    }
                    if drained >= 15 {
                        break;
                    }
                    if !drain_pending_inputs(&mut session, &input_rx, &mut apply_events) {
                        should_break = true;
                        break;
                    }
                    match rx.try_recv() {
                        Ok(ConnMsg::Rx(more)) => {
                            drained += 1;
                            pending = Some(more);
                        }
                        Ok(ConnMsg::Wake) => {
                            if !drain_pending_inputs(&mut session, &input_rx, &mut apply_events) {
                                should_break = true;
                                break;
                            }
                        }
                        Ok(ConnMsg::RxClosed(err)) => {
                            match err {
                                Some(e) => {
                                    tracing::info!("aa: link closed on {transport_label}: {e}");
                                }
                                None => {
                                    tracing::info!(
                                        "aa: link closed cleanly (EOF) on {transport_label}"
                                    );
                                }
                            }
                            should_break = true;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if should_break {
                    break;
                }
            }
            Ok(ConnMsg::RxClosed(err)) => {
                match err {
                    Some(e) => tracing::info!("aa: link closed on {transport_label}: {e}"),
                    None => tracing::info!("aa: link closed cleanly (EOF) on {transport_label}"),
                }
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        was_connected |= session_connected.load(Ordering::Relaxed);
        was_native_paused |= exited_to_native.load(Ordering::Relaxed);
        if is_tcp_transport
            && session_connected.load(Ordering::Relaxed)
            && last_rx_at.elapsed() >= WIRELESS_AA_STALE_RX_TIMEOUT
        {
            let msg = format!(
                "no RX from phone for {}s on {transport_label}; resetting stale TCP session",
                WIRELESS_AA_STALE_RX_TIMEOUT.as_secs()
            );
            tracing::warn!("aa: {msg}");
            status.lock().unwrap().last_error = Some(msg);
            break;
        }

        if audio_ring.is_mic_requested() {
            let mut sent_mic = false;
            while let Some(pcm) = audio_ring.pull_mic_16k_mono_s16le(320) {
                match session
                    .on_car_mic_pcm(now_us(), &pcm)
                    .and_then(&mut apply_events)
                {
                    Ok(true) => {
                        sent_mic = true;
                        last_mic_tx = Instant::now();
                        status.lock().unwrap().mic_chunks_forwarded += 1;
                    }
                    _ => {
                        audio_ring.set_mic_requested(false);
                        break;
                    }
                }
            }
            // Keep Android Auto's voice recognizer smoothly clocked with 20 ms zero-PCM frames
            // while CarPlay transitions its MainAudio stream to `input=true` (or if mic=off).
            if !sent_mic
                && last_mic_tx.elapsed() >= Duration::from_millis(45)
                && matches!(
                    session
                        .on_car_mic_pcm(now_us(), &mic_silence_20ms)
                        .and_then(&mut apply_events),
                    Ok(true)
                )
            {
                last_mic_tx = Instant::now();
            }
        }
    }

    audio_ring.set_mic_requested(false);
    if ring.active_source() == VideoSource::AndroidAuto {
        ring.set_active_source(VideoSource::TestPattern);
    }

    was_connected |= session_connected.load(Ordering::Relaxed);
    was_native_paused |= exited_to_native.load(Ordering::Relaxed);
    streaming.store(false, Ordering::Relaxed);
    session_connected.store(false, Ordering::Relaxed);
    if is_tcp_transport {
        last_aa_rx_ms.store(0, Ordering::Release);
    }
    exited_to_native.store(false, Ordering::Relaxed);
    *active_tx.lock().unwrap() = None;
    let mut st = status.lock().unwrap();
    st.state = "waiting_for_phone".into();
    st.transport = None;
    st.phone_name = None;
    st.wireless_stage = None;
    st.session_connected = false;
    st.native_paused = false;
    SessionOutcome {
        restart_requested,
        was_connected,
        clean_phone_byebye,
        was_native_paused,
    }
}

fn drain_pending_without_cert(
    dial_rx: &mpsc::Receiver<SocketAddr>,
    tcp_conn_rx: &mpsc::Receiver<(TcpStream, String)>,
    pending_tcp_count: &AtomicUsize,
    status: &Arc<Mutex<AaStatus>>,
) {
    while let Ok(addr) = dial_rx.try_recv() {
        tracing::warn!("aa: cannot dial {addr}: waiting for headunit.crt + headunit.key");
        status.lock().unwrap().last_error =
            Some(format!("dial {addr}: missing headunit.crt + headunit.key"));
    }
    while let Ok((stream, label)) = tcp_conn_rx.try_recv() {
        dec_pending_tcp(pending_tcp_count);
        drop(stream);
        tracing::warn!(
            "aa: rejected inbound AA TCP {label}: waiting for headunit.crt + headunit.key"
        );
        status.lock().unwrap().last_error = Some(format!(
            "inbound {label}: missing headunit.crt + headunit.key"
        ));
    }
}

fn dispatch_stamped_input(
    session: &mut AaSession,
    item: StampedInput,
) -> anyhow::Result<Vec<AaEvent>> {
    match item.cmd {
        AaInputCmd::Touch {
            down,
            x,
            y,
            max_x,
            max_y,
        } => session.on_car_touch(down, x, y, max_x, max_y, item.ts_ns),
        AaInputCmd::ClearTouch => session.on_car_clear_touch(item.ts_ns),
        AaInputCmd::NightMode(night) => session.on_car_night_mode(night),
        AaInputCmd::MediaKey {
            usage_page,
            usage,
            down,
        } => session.on_car_media_key(usage_page, usage, down, item.ts_ns),
        AaInputCmd::RequestKeyframe => session.request_keyframe(),
        AaInputCmd::SetVideoFocus { projected } => session.set_video_focus(projected),
        AaInputCmd::PauseMediaAudio => session.release_media_audio_focus(),
        AaInputCmd::RestartSession => session.request_reload(),
        AaInputCmd::SetYoutubeAudioActive(_) | AaInputCmd::ConnectTcp(_) => Ok(Vec::new()),
    }
}

fn drain_pending_inputs(
    session: &mut AaSession,
    input_rx: &mpsc::Receiver<StampedInput>,
    apply_events: &mut impl FnMut(Vec<AaEvent>) -> anyhow::Result<bool>,
) -> bool {
    while let Ok(item) = input_rx.try_recv() {
        match dispatch_stamped_input(session, item).and_then(&mut *apply_events) {
            Ok(true) => {}
            _ => return false,
        }
    }
    true
}

fn forward_audio_event(
    channel: u8,
    pcm_s16le: &[u8],
    ring: &VideoRing,
    audio_ring: &AudioRing,
    youtube_audio_active: bool,
) -> bool {
    if channel == CH_MEDIA_AUDIO {
        if youtube_audio_active || ring.active_source() != VideoSource::AndroidAuto {
            return false;
        }
        audio_ring.push_media_48k_stereo_s16le(pcm_s16le);
    } else {
        audio_ring.push_voice_16k_mono_s16le(pcm_s16le);
    }
    true
}

fn wait_accept_poll(listener: &TcpListener, timeout_ms: u64) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = unsafe { libc::poll(&mut pfd, 1, timeout_ms as libc::c_int) };
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = listener;
        std::thread::sleep(Duration::from_millis(timeout_ms));
    }
}

fn tune_wireless_aa_tcp_socket(stream: &TcpStream) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd = stream.as_raw_fd();
        let rcvbuf: libc::c_int = 262_144;
        let keepalive: libc::c_int = 1;
        let keepidle: libc::c_int = 8;
        let keepintvl: libc::c_int = 3;
        let keepcnt: libc::c_int = 4;
        const TCP_USER_TIMEOUT: libc::c_int = 18;
        let user_timeout: libc::c_int = 15_000;
        unsafe {
            let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&rcvbuf as *const libc::c_int).cast::<libc::c_void>(),
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                (&keepalive as *const libc::c_int).cast::<libc::c_void>(),
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPIDLE,
                (&keepidle as *const libc::c_int).cast::<libc::c_void>(),
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPINTVL,
                (&keepintvl as *const libc::c_int).cast::<libc::c_void>(),
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPCNT,
                (&keepcnt as *const libc::c_int).cast::<libc::c_void>(),
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                TCP_USER_TIMEOUT,
                (&user_timeout as *const libc::c_int).cast::<libc::c_void>(),
                len,
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = stream;
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn monotonic_ns() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    1_000_000_000u64.saturating_add(EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64)
}

pub(crate) fn monotonic_ms() -> u64 {
    monotonic_ns() / 1_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_ns_advances_in_nanoseconds() {
        let t1 = monotonic_ns();
        std::thread::sleep(Duration::from_millis(2));
        let t2 = monotonic_ns();
        assert!(t1 >= 1_000_000_000);
        assert!(t2 >= t1 + 1_000_000);
    }

    #[test]
    fn aa_status_default_includes_bt_fields() {
        let st = AaStatus::default();
        assert!(!st.bt_ready);
        assert!(st.bt_connected_device.is_none());
        assert!(st.wireless_stage.is_none());
        assert!(!st.session_connected);
        assert!(!st.native_paused);
        assert!(!st.bt_pan_connected);
        assert!(st.bt_pan_iface.is_none());
        assert!(st.bt_pan_last_error.is_none());
    }

    #[test]
    fn waiting_for_cert_drains_dial_and_tcp_channels_with_last_error() {
        let (dial_tx, dial_rx) = mpsc::channel::<SocketAddr>();
        let (tcp_tx, tcp_rx) = mpsc::sync_channel::<(TcpStream, String)>(4);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_conn = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_stream, peer) = listener.accept().unwrap();

        let status = Arc::new(Mutex::new(AaStatus {
            state: "waiting_for_cert".into(),
            ..Default::default()
        }));

        let pending_tcp = AtomicUsize::new(0);
        let dial_addr: SocketAddr = "192.168.50.35:5277".parse().unwrap();
        dial_tx.send(dial_addr).unwrap();
        drain_pending_without_cert(&dial_rx, &tcp_rx, &pending_tcp, &status);
        assert_eq!(
            status.lock().unwrap().last_error.as_deref(),
            Some("dial 192.168.50.35:5277: missing headunit.crt + headunit.key")
        );

        pending_tcp.store(1, Ordering::Relaxed);
        tcp_tx.send((server_stream, format!("tcp:{peer}"))).unwrap();
        drain_pending_without_cert(&dial_rx, &tcp_rx, &pending_tcp, &status);
        assert_eq!(pending_tcp.load(Ordering::Relaxed), 0);
        let err = status.lock().unwrap().last_error.clone().unwrap();
        assert!(err.contains("missing headunit.crt + headunit.key"));

        // Dropping `server_stream` closed the peer socket rather than leaving it hanging.
        let mut buf = [0u8; 8];
        let _ = client_conn.set_read_timeout(Some(Duration::from_secs(1)));
        assert_eq!((&client_conn).read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn audio_ring_gates_media_pcm_on_active_video_source_and_youtube_flag() {
        let ring = VideoRing::new(8);
        let audio_ring = AudioRing::new();
        let pcm = [0x11u8, 0x22, 0x33, 0x44];

        let mut out = Vec::new();
        ring.set_active_source(VideoSource::Youtube);
        assert!(!forward_audio_event(
            CH_MEDIA_AUDIO,
            &pcm,
            &ring,
            &audio_ring,
            false
        ));
        assert!(!audio_ring.pull_s16be(1, 48_000, &mut out));

        ring.set_active_source(VideoSource::AndroidAuto);
        assert!(!forward_audio_event(
            CH_MEDIA_AUDIO,
            &pcm,
            &ring,
            &audio_ring,
            true
        ));
        assert!(!audio_ring.pull_s16be(1, 48_000, &mut out));

        assert!(forward_audio_event(
            CH_MEDIA_AUDIO,
            &pcm,
            &ring,
            &audio_ring,
            false
        ));
        assert!(audio_ring.pull_s16be(1, 48_000, &mut out));
    }

    #[test]
    fn handle_flags_and_youtube_audio_toggle_update_without_active_session() {
        let (dial_tx, _dial_rx) = mpsc::channel();
        let pan_retry_requested = Arc::new(AtomicBool::new(false));
        let h = AaBridgeHandle {
            status: Arc::new(Mutex::new(AaStatus::default())),
            streaming: Arc::new(AtomicBool::new(false)),
            session_connected: Arc::new(AtomicBool::new(true)),
            exited_to_native: Arc::new(AtomicBool::new(true)),
            youtube_audio_active: Arc::new(AtomicBool::new(false)),
            night_mode: Arc::new(AtomicBool::new(false)),
            active_tx: Arc::new(Mutex::new(None)),
            dial_tx,
            dial_wake: AaCoordinatorWake::default(),
            pan_retry_requested: pan_retry_requested.clone(),
            aa_reconnect_requested: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            bt_notify: Arc::new(tokio::sync::Notify::new()),
            cert_dir: PathBuf::from("/nonexistent"),
        };
        assert!(h.is_session_connected());
        assert!(h.take_exited_to_native());
        assert!(!h.take_exited_to_native());

        h.send_input(AaInputCmd::SetYoutubeAudioActive(true));
        assert!(h.youtube_audio_active.load(Ordering::Relaxed));
        h.send_input(AaInputCmd::SetYoutubeAudioActive(false));
        assert!(!h.youtube_audio_active.load(Ordering::Relaxed));

        assert!(!pan_retry_requested.load(Ordering::Relaxed));
        h.nudge_bt_pan();
        assert!(!pan_retry_requested.load(Ordering::Relaxed));
        h.trigger_bt_pan_connect();
        assert!(pan_retry_requested.load(Ordering::Relaxed));
    }

    #[test]
    fn status_returns_cached_cert_state_without_disk_discovery() {
        let (dial_tx, _dial_rx) = mpsc::channel();
        let h = AaBridgeHandle {
            status: Arc::new(Mutex::new(AaStatus {
                state: "waiting_for_phone".into(),
                cert_installed: true,
                cert_source: Some("/cached/custom-aa".into()),
                ..Default::default()
            })),
            streaming: Arc::new(AtomicBool::new(false)),
            session_connected: Arc::new(AtomicBool::new(false)),
            exited_to_native: Arc::new(AtomicBool::new(false)),
            youtube_audio_active: Arc::new(AtomicBool::new(false)),
            night_mode: Arc::new(AtomicBool::new(false)),
            active_tx: Arc::new(Mutex::new(None)),
            dial_tx,
            dial_wake: AaCoordinatorWake::default(),
            pan_retry_requested: Arc::new(AtomicBool::new(false)),
            aa_reconnect_requested: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            bt_notify: Arc::new(tokio::sync::Notify::new()),
            cert_dir: PathBuf::from("/nonexistent-cp2aa-cert-dir"),
        };

        let cached = h.status();
        assert!(cached.cert_installed);
        assert_eq!(cached.cert_source.as_deref(), Some("/cached/custom-aa"));
        assert_eq!(cached.state, "waiting_for_phone");
    }

    #[test]
    fn touch_inputs_deliver_lossless_and_ordered_when_rx_channel_saturated() {
        use crate::frame::{encode_message, EncryptedDeframer, RecordCipher};
        use crate::proto::{
            ChannelOpenRequest, InputReport, ServiceDiscoveryRequest, CH_INPUT, INPUT_REPORT,
            MSG_CHANNEL_OPEN_REQUEST, MSG_ENCAPSULATED_SSL, MSG_SERVICE_DISCOVERY_REQUEST,
            MSG_VERSION_RESPONSE, POINTER_ACTION_DOWN, POINTER_ACTION_UP,
        };
        use crate::tls::TlsEngine;
        use prost::Message as _;

        struct PlainTestTls {
            done: bool,
        }
        impl RecordCipher for PlainTestTls {
            fn encrypt_record(&mut self, p: &[u8]) -> anyhow::Result<Vec<u8>> {
                Ok(p.to_vec())
            }
            fn decrypt_record(&mut self, c: &[u8]) -> anyhow::Result<Vec<u8>> {
                Ok(c.to_vec())
            }
        }
        impl TlsEngine for PlainTestTls {
            fn client_hello(&mut self) -> anyhow::Result<Vec<u8>> {
                Ok(b"CHLO".to_vec())
            }
            fn feed_handshake(&mut self, _incoming: &[u8]) -> anyhow::Result<Vec<u8>> {
                self.done = true;
                Ok(b"FIN".to_vec())
            }
            fn is_handshaking(&self) -> bool {
                !self.done
            }
        }
        fn pkt(ch: u8, ctrl: bool, enc: bool, id: u16, body: &[u8]) -> Vec<u8> {
            let mut payload = id.to_be_bytes().to_vec();
            payload.extend_from_slice(body);
            let mut c = PlainTestTls { done: true };
            encode_message(ch, ctrl, enc, &payload, enc.then_some(&mut c)).unwrap()
        }

        let mut session =
            AaSession::new(AaConfig::default(), Box::new(PlainTestTls { done: false }));
        let _ = session.start().unwrap();
        let _ = session
            .on_bytes(&pkt(
                0,
                false,
                false,
                MSG_VERSION_RESPONSE,
                &[0, 1, 0, 7, 0, 0],
            ))
            .unwrap();
        let _ = session
            .on_bytes(&pkt(0, false, false, MSG_ENCAPSULATED_SSL, b"SHLO"))
            .unwrap();
        let sdr = ServiceDiscoveryRequest::default().encode_to_vec();
        let _ = session
            .on_bytes(&pkt(0, false, true, MSG_SERVICE_DISCOVERY_REQUEST, &sdr))
            .unwrap();
        let open_in = ChannelOpenRequest {
            priority: 0,
            service_id: i32::from(CH_INPUT),
        }
        .encode_to_vec();
        let _ = session
            .on_bytes(&pkt(
                CH_INPUT,
                true,
                true,
                MSG_CHANNEL_OPEN_REQUEST,
                &open_in,
            ))
            .unwrap();

        let (wake_tx, _wake_rx) = mpsc::sync_channel::<ConnMsg>(64);
        for _ in 0..64 {
            wake_tx.try_send(ConnMsg::Rx(vec![0xaa])).unwrap();
        }
        assert!(matches!(
            wake_tx.try_send(ConnMsg::Wake),
            Err(mpsc::TrySendError::Full(_))
        ));

        let (input_tx, input_rx) = mpsc::channel::<StampedInput>();
        let (dial_tx, _dial_rx) = mpsc::channel();
        let h = AaBridgeHandle {
            status: Arc::new(Mutex::new(AaStatus::default())),
            streaming: Arc::new(AtomicBool::new(false)),
            session_connected: Arc::new(AtomicBool::new(true)),
            exited_to_native: Arc::new(AtomicBool::new(false)),
            youtube_audio_active: Arc::new(AtomicBool::new(false)),
            night_mode: Arc::new(AtomicBool::new(false)),
            active_tx: Arc::new(Mutex::new(Some(ActiveSessionTx { wake_tx, input_tx }))),
            dial_tx,
            dial_wake: AaCoordinatorWake::default(),
            pan_retry_requested: Arc::new(AtomicBool::new(false)),
            aa_reconnect_requested: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            bt_notify: Arc::new(tokio::sync::Notify::new()),
            cert_dir: PathBuf::from("/nonexistent"),
        };

        h.send_input(AaInputCmd::Touch {
            down: true,
            x: 1000,
            y: 2000,
            max_x: 32767,
            max_y: 32767,
        });
        h.send_input(AaInputCmd::Touch {
            down: false,
            x: 1000,
            y: 2000,
            max_x: 32767,
            max_y: 32767,
        });
        h.send_input(AaInputCmd::Touch {
            down: true,
            x: 5000,
            y: 6000,
            max_x: 32767,
            max_y: 32767,
        });
        h.send_input(AaInputCmd::ClearTouch);

        let mut deframer = EncryptedDeframer::new();
        let mut cipher = PlainTestTls { done: true };
        let mut apply_capture = |evs: Vec<AaEvent>| -> anyhow::Result<bool> {
            for ev in evs {
                if let AaEvent::Write(wire) = ev {
                    deframer.push(&wire);
                }
            }
            Ok(true)
        };
        assert!(drain_pending_inputs(
            &mut session,
            &input_rx,
            &mut apply_capture
        ));

        let mut actions = Vec::new();
        let mut timestamps = Vec::new();
        while let Some(msg) = deframer.next_message(Some(&mut cipher)).unwrap() {
            if msg.channel == CH_INPUT && msg.message_id() == Some(INPUT_REPORT) {
                let rep = InputReport::decode(msg.body()).unwrap();
                timestamps.push(rep.timestamp);
                actions.push(rep.touch_event.unwrap().action.unwrap());
            }
        }
        assert_eq!(
            actions,
            vec![
                POINTER_ACTION_DOWN,
                POINTER_ACTION_UP,
                POINTER_ACTION_DOWN,
                POINTER_ACTION_UP,
            ]
        );
        assert!(timestamps.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn condvar_coordinator_wake_unblocks_immediately_and_handles_early_signal() {
        let wake = AaCoordinatorWake::default();
        let early_seq = wake.snapshot();
        wake.notify();
        let t0 = Instant::now();
        wake.wait_from(early_seq, Duration::from_millis(800));
        assert!(t0.elapsed() < Duration::from_millis(100));

        let wake_bg = wake.clone();
        let wait_seq = wake.snapshot();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            wake_bg.notify();
        });
        let t1 = Instant::now();
        wake.wait_from(wait_seq, Duration::from_millis(800));
        assert!(t1.elapsed() < Duration::from_millis(250));
        handle.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tune_wireless_aa_tcp_socket_sets_keepalive_and_rcvbuf() {
        use std::os::fd::AsRawFd;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = TcpStream::connect(addr).unwrap();
        let _accepted = listener.accept().unwrap();
        tune_wireless_aa_tcp_socket(&stream);

        let fd = stream.as_raw_fd();
        let get_opt = |level: libc::c_int, optname: libc::c_int| -> libc::c_int {
            let mut val: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    level,
                    optname,
                    (&mut val as *mut libc::c_int).cast::<libc::c_void>(),
                    &mut len,
                )
            };
            assert_eq!(rc, 0);
            val
        };
        assert_eq!(get_opt(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 1);
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE), 8);
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL), 3);
        assert_eq!(get_opt(libc::IPPROTO_TCP, libc::TCP_KEEPCNT), 4);
        assert!(get_opt(libc::SOL_SOCKET, libc::SO_RCVBUF) > 0);
    }

    #[test]
    fn restart_session_input_closes_cleanly_without_byebye_and_requests_reconnect() {
        use crate::frame::{encode_message, EncryptedDeframer, RecordCipher};
        use crate::proto::{
            ServiceDiscoveryRequest, MSG_ENCAPSULATED_SSL, MSG_SERVICE_DISCOVERY_REQUEST,
            MSG_VERSION_RESPONSE,
        };
        use crate::tls::TlsEngine;
        use prost::Message as _;

        struct DummyTls {
            done: bool,
        }
        impl RecordCipher for DummyTls {
            fn encrypt_record(&mut self, p: &[u8]) -> anyhow::Result<Vec<u8>> {
                Ok(p.to_vec())
            }
            fn decrypt_record(&mut self, c: &[u8]) -> anyhow::Result<Vec<u8>> {
                Ok(c.to_vec())
            }
        }
        impl TlsEngine for DummyTls {
            fn client_hello(&mut self) -> anyhow::Result<Vec<u8>> {
                Ok(b"CHLO".to_vec())
            }
            fn feed_handshake(&mut self, _: &[u8]) -> anyhow::Result<Vec<u8>> {
                self.done = true;
                Ok(b"FIN".to_vec())
            }
            fn is_handshaking(&self) -> bool {
                !self.done
            }
        }
        fn pkt(id: u16, enc: bool, body: &[u8]) -> Vec<u8> {
            let mut p = id.to_be_bytes().to_vec();
            p.extend_from_slice(body);
            let mut c = DummyTls { done: true };
            encode_message(0, false, enc, &p, enc.then_some(&mut c)).unwrap()
        }

        let mut session = AaSession::new(AaConfig::default(), Box::new(DummyTls { done: false }));
        let _ = session.start().unwrap();
        let _ = session
            .on_bytes(&pkt(MSG_VERSION_RESPONSE, false, &[0, 1, 0, 7, 0, 0]))
            .unwrap();
        let _ = session
            .on_bytes(&pkt(MSG_ENCAPSULATED_SSL, false, b"SHLO"))
            .unwrap();
        let _ = session
            .on_bytes(&pkt(
                MSG_SERVICE_DISCOVERY_REQUEST,
                true,
                &ServiceDiscoveryRequest::default().encode_to_vec(),
            ))
            .unwrap();

        let (wake_tx, _) = mpsc::sync_channel::<ConnMsg>(4);
        let (input_tx, input_rx) = mpsc::channel::<StampedInput>();
        let (dial_tx, _) = mpsc::channel();
        let aa_reconnect_requested = Arc::new(AtomicBool::new(false));
        let h = AaBridgeHandle {
            status: Arc::new(Mutex::new(AaStatus::default())),
            streaming: Arc::new(AtomicBool::new(false)),
            session_connected: Arc::new(AtomicBool::new(true)),
            exited_to_native: Arc::new(AtomicBool::new(false)),
            youtube_audio_active: Arc::new(AtomicBool::new(false)),
            night_mode: Arc::new(AtomicBool::new(false)),
            active_tx: Arc::new(Mutex::new(Some(ActiveSessionTx { wake_tx, input_tx }))),
            dial_tx,
            dial_wake: AaCoordinatorWake::default(),
            pan_retry_requested: Arc::new(AtomicBool::new(false)),
            aa_reconnect_requested: aa_reconnect_requested.clone(),
            #[cfg(target_os = "linux")]
            bt_notify: Arc::new(tokio::sync::Notify::new()),
            cert_dir: PathBuf::from("/nonexistent"),
        };
        h.send_input(AaInputCmd::RestartSession);

        let mut deframer = EncryptedDeframer::new();
        let mut cipher = DummyTls { done: true };
        let mut closed_reason = None;
        let mut apply_capture = |evs: Vec<AaEvent>| -> anyhow::Result<bool> {
            for ev in evs {
                match ev {
                    AaEvent::Write(wire) => deframer.push(&wire),
                    AaEvent::Closed(reason) => {
                        closed_reason = Some(reason);
                        return Ok(false);
                    }
                    _ => {}
                }
            }
            Ok(true)
        };
        assert!(!drain_pending_inputs(
            &mut session,
            &input_rx,
            &mut apply_capture
        ));
        assert_eq!(
            closed_reason.as_deref(),
            Some(crate::session::RESTART_SESSION_REASON)
        );
        assert!(deframer.next_message(Some(&mut cipher)).unwrap().is_none());

        h.trigger_wireless_reconnect();
        assert!(aa_reconnect_requested.load(Ordering::Acquire));
    }

    #[test]
    fn tcp_drop_auto_reconnect_and_preempt_policy() {
        let unexpected = SessionOutcome {
            restart_requested: false,
            was_connected: true,
            clean_phone_byebye: false,
            was_native_paused: false,
        };
        assert!(should_auto_reconnect_after_tcp_drop(
            unexpected, false, 0, false, false
        ));
        // Suppressed if preempted by newer TCP socket or another pending socket exists
        assert!(!should_auto_reconnect_after_tcp_drop(
            unexpected, true, 0, false, false
        ));
        assert!(!should_auto_reconnect_after_tcp_drop(
            unexpected, false, 1, false, false
        ));
        // Suppressed on clean phone ByeBye, native exit, YouTube mode, or shutdown
        assert!(!should_auto_reconnect_after_tcp_drop(
            SessionOutcome {
                clean_phone_byebye: true,
                ..unexpected
            },
            false,
            0,
            false,
            false
        ));
        assert!(!should_auto_reconnect_after_tcp_drop(
            SessionOutcome {
                was_native_paused: true,
                ..unexpected
            },
            false,
            0,
            false,
            false
        ));
        assert!(!should_auto_reconnect_after_tcp_drop(
            unexpected, false, 0, true, false
        ));
        assert!(!should_auto_reconnect_after_tcp_drop(
            unexpected, false, 0, false, true
        ));
        // Handshake-only failure without restart does not spam BT cycling
        assert!(!should_auto_reconnect_after_tcp_drop(
            SessionOutcome {
                restart_requested: false,
                was_connected: false,
                clean_phone_byebye: false,
                was_native_paused: false,
            },
            false,
            0,
            false,
            false
        ));
    }

    #[test]
    fn night_mode_persists_without_active_session_before_connect() {
        let (dial_tx, _dial_rx) = mpsc::channel();
        let night_mode = Arc::new(AtomicBool::new(false));
        let h = AaBridgeHandle {
            status: Arc::new(Mutex::new(AaStatus::default())),
            streaming: Arc::new(AtomicBool::new(false)),
            session_connected: Arc::new(AtomicBool::new(false)),
            exited_to_native: Arc::new(AtomicBool::new(false)),
            youtube_audio_active: Arc::new(AtomicBool::new(false)),
            night_mode: night_mode.clone(),
            active_tx: Arc::new(Mutex::new(None)),
            dial_tx,
            dial_wake: AaCoordinatorWake::default(),
            pan_retry_requested: Arc::new(AtomicBool::new(false)),
            aa_reconnect_requested: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            bt_notify: Arc::new(tokio::sync::Notify::new()),
            cert_dir: PathBuf::from("/nonexistent"),
        };

        h.send_input(AaInputCmd::NightMode(true));
        assert!(night_mode.load(Ordering::Acquire));

        h.send_input(AaInputCmd::NightMode(false));
        assert!(!night_mode.load(Ordering::Acquire));
    }
}
