//! Target-hardware bring-up for the `carplay` path, as a staged sequence with per-stage callbacks
//! so the daemon can surface progress on the Web UI. Up to iAP2 identification this is a faithful
//! protocol bring-up; the AirPlay session (incl. the FairPlay boundary) is driven by the caller.
//!
//! This runs blocking (sysfs/configfs/usbfs I/O) and is meant to be launched on a dedicated thread.
//! On a machine without the gadget/UDC (e.g. a dev laptop) each stage fails cleanly with a logged
//! error instead of panicking.

use crate::dhcp::DhcpHandle;
use crate::ffs::{Ep0Set, FfsEvent};
use crate::gadget::{self, CarplayGadget};
use crate::iap2::{Iap2Device, Iap2Event, Iap2State};
use crate::role::{self, Role};
use crate::runtime_config::{AutoStepState, CarPlayRuntimeConfig, DEFAULT_AUTO_STEP_PATH};
use crate::sys;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const HOLD_NCM_CONF_PATH: &str = "/run/modprobe.d/cp2aa-hold-ncm.conf";
const OLDSCHEME_PATH: &str = "/sys/module/usbcore/parameters/old_scheme_first";

const CARPLAY_LOG_PATH: &str = "/data/logs/CP2AA-CARPLAY.log";
const DEFERRED_LOG_BUF_BYTES: usize = 4096;
const DEFERRED_LOG_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

fn format_carplog_line(line: &str) -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    format!("{t:.3} {line}\n")
}

/// Append and `sync_data()` on journaled /data for urgent faults and bring-up transitions.
pub fn carplog(line: &str) {
    let _ = crate::log_store::append(
        Path::new(CARPLAY_LOG_PATH),
        format_carplog_line(line).as_bytes(),
    );
}

struct DeferredLogEntry {
    formatted: String,
    urgent: bool,
}

struct DeferredLogSink {
    path: PathBuf,
    urgent: Arc<AtomicBool>,
    sync_flushes: u64,
    nosync_flushes: u64,
}

impl std::io::Write for DeferredLogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.urgent.load(Ordering::Relaxed) {
            crate::log_store::append(&self.path, buf)?;
            self.sync_flushes += 1;
        } else {
            crate::log_store::append_nosync(&self.path, buf)?;
            self.nosync_flushes += 1;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run_deferred_log_worker(
    rx: std::sync::mpsc::Receiver<DeferredLogEntry>,
    path: PathBuf,
    flush_interval: Duration,
) -> (u64, u64) {
    use std::io::Write as _;
    let urgent = Arc::new(AtomicBool::new(false));
    let mut writer = std::io::BufWriter::with_capacity(
        DEFERRED_LOG_BUF_BYTES,
        DeferredLogSink {
            path,
            urgent: urgent.clone(),
            sync_flushes: 0,
            nosync_flushes: 0,
        },
    );
    let mut dirty = false;
    let mut first_dirty_at = Instant::now();

    loop {
        let next = if !dirty {
            rx.recv()
                .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
        } else {
            let rem = flush_interval.saturating_sub(first_dirty_at.elapsed());
            rx.recv_timeout(rem)
        };
        match next {
            Ok(mut entry) => {
                loop {
                    if !dirty {
                        first_dirty_at = Instant::now();
                        dirty = true;
                    }
                    if entry.urgent {
                        urgent.store(true, Ordering::Relaxed);
                    }
                    let _ = writer.write_all(entry.formatted.as_bytes());
                    if entry.urgent {
                        let _ = writer.flush();
                        urgent.store(false, Ordering::Relaxed);
                        dirty = false;
                    } else if writer.buffer().is_empty() {
                        dirty = false;
                    }
                    match rx.try_recv() {
                        Ok(more) => entry = more,
                        Err(_) => break,
                    }
                }
                if dirty && first_dirty_at.elapsed() >= flush_interval {
                    let _ = writer.flush();
                    urgent.store(false, Ordering::Relaxed);
                    dirty = false;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if dirty {
                    let _ = writer.flush();
                    urgent.store(false, Ordering::Relaxed);
                    dirty = false;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if dirty {
                    let _ = writer.flush();
                }
                break;
            }
        }
    }
    match writer.into_inner() {
        Ok(sink) => (sink.sync_flushes, sink.nosync_flushes),
        Err(e) => {
            let w = e.into_inner();
            (w.get_ref().sync_flushes, w.get_ref().nosync_flushes)
        }
    }
}

/// Queue a log line onto the single ordered background `BufWriter` thread (`4 KiB` or `1 s`
/// buffered flush with `nosync`, upgrading to `sync_data()` immediately for `ERROR`/`WARN`).
pub fn carplog_deferred(line: String) {
    static WRITER: std::sync::OnceLock<std::sync::mpsc::SyncSender<DeferredLogEntry>> =
        std::sync::OnceLock::new();
    let sender = WRITER.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<DeferredLogEntry>(512);
        let _ = std::thread::Builder::new()
            .name("cp2aa-carplog".into())
            .spawn(move || {
                run_deferred_log_worker(
                    receiver,
                    PathBuf::from(CARPLAY_LOG_PATH),
                    DEFERRED_LOG_FLUSH_INTERVAL,
                );
            });
        sender
    });
    let urgent = line.contains("ERROR") || line.contains("WARN");
    let formatted = format_carplog_line(&line);
    if sender
        .try_send(DeferredLogEntry { formatted, urgent })
        .is_err()
    {
        tracing::warn!("persistent USB log queue full");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    MountConfigfs,
    CreateGadget,
    OpenEndpoint0,
    BindUdc,
    AwaitRoleSwitch,
    SwitchToHost,
    IsolateNcm,
    Iap2Handshake,
    Ready,
}

#[derive(Debug, thiserror::Error)]
pub enum BringUpError {
    #[error("stage {stage:?}: {source}")]
    Io {
        stage: Stage,
        source: std::io::Error,
    },
    #[error("stage {0:?}: timed out")]
    Timeout(Stage),
    #[error("no USB device controller present (not running on target hardware?)")]
    NoUdc,
    #[error("iap2 handshake did not reach identification")]
    Iap2Failed,
    #[error("cancelled")]
    Cancelled,
}

fn io(stage: Stage) -> impl Fn(std::io::Error) -> BringUpError {
    move |source| BringUpError::Io { stage, source }
}

pub struct BringUp {
    pub ffs_mount: PathBuf,
    pub role_switch_timeout: Duration,
}

impl Default for BringUp {
    fn default() -> Self {
        BringUp {
            ffs_mount: PathBuf::from(gadget::FFS_MOUNT),
            role_switch_timeout: Duration::from_secs(600),
        }
    }
}

impl BringUp {
    /// Run gadget creation through iAP2 identification. `on_stage` is called as each stage begins,
    /// `on_event` forwards iAP2 events. Returns the measured role-switch time, NCM interface name,
    /// active DHCP/IPv4LL worker handle, and runtime configuration.
    pub fn run(
        &self,
        stop: Arc<AtomicBool>,
        mut on_stage: impl FnMut(Stage),
        mut on_event: impl FnMut(Iap2Event),
    ) -> Result<RoleSwitchResult, BringUpError> {
        if stop.load(Ordering::Relaxed) {
            return Err(BringUpError::Cancelled);
        }
        macro_rules! checkpoint {
            ($s:expr) => {{
                if stop.load(Ordering::Relaxed) {
                    return Err(BringUpError::Cancelled);
                }
                carplog(&format!("stage {:?}", $s));
                on_stage($s);
            }};
        }

        let base_config = CarPlayRuntimeConfig::load_default();
        // Recover from any earlier abnormal exit or legacy hold config before configuring USB host state.
        cleanup_stale_ncm_hold_at(Path::new(HOLD_NCM_CONF_PATH));
        carplog(concat!(
            "===== cp2aa ",
            env!("CARGO_PKG_VERSION"),
            " four-config CarPlay bring-up ====="
        ));
        crate::usb_diag::start_usbmon_once();
        crate::usb_diag::schedule_boot_snapshots();
        crate::netif::install_networkd_unmanaged_guard();
        crate::netif::isolate_avahi_from_carplay();
        checkpoint!(Stage::MountConfigfs);
        gadget::ensure_configfs().map_err(io(Stage::MountConfigfs))?;

        let udc = sys::first_udc().map_err(|_| BringUpError::NoUdc)?;

        let (auto_state, runtime_config) = if base_config.auto_step {
            let st = AutoStepState::prepare_for_bringup(Path::new(DEFAULT_AUTO_STEP_PATH));
            let eff = base_config.with_auto_profile(st.profile);
            (st, eff)
        } else {
            (AutoStepState::default(), base_config)
        };
        carplog(&format!(
            "boot_id={} uptime={} auto_profile={}({}) locked={} cfg=[{}]",
            std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .unwrap_or_default()
                .trim(),
            std::fs::read_to_string("/proc/uptime")
                .unwrap_or_default()
                .trim(),
            auto_state.profile,
            CarPlayRuntimeConfig::auto_profile_name(auto_state.profile),
            auto_state.locked,
            runtime_config.summary()
        ));

        self.recover_lingering_host(&udc, runtime_config.usb_serial(), &stop)?;

        checkpoint!(Stage::CreateGadget);
        let g = CarplayGadget::with_serial(runtime_config.usb_serial());
        g.create(&udc).map_err(io(Stage::CreateGadget))?;
        checkpoint!(Stage::OpenEndpoint0);
        let mut ep0 = Ep0Set::open(&g, &self.ffs_mount).map_err(io(Stage::OpenEndpoint0))?;

        checkpoint!(Stage::BindUdc);
        g.bind(&udc).map_err(io(Stage::BindUdc))?;
        tracing::info!(
            serial = runtime_config.usb_serial(),
            "gadget: bound carplay gadget 05ac:12a8 to UDC {udc}"
        );
        carplog(&format!(
            "gadget bound 05ac:12a8 serial={} to {udc}",
            runtime_config.usb_serial()
        ));

        // Force peripheral so USB0 asserts D+ pull-up immediately even without hardware ID/VBUS sense.
        match role::discover() {
            Some(knob) => match role::set_role(&knob, Role::Peripheral) {
                Ok(_) => {
                    tracing::info!(?knob, "forced USB0 to peripheral for head-unit enumeration");
                    carplog(&format!("forced peripheral via {knob:?}"));
                }
                Err(e) => {
                    tracing::warn!("force peripheral failed on {:?}: {e}", knob);
                    carplog(&format!("force peripheral FAILED on {knob:?}: {e}"));
                }
            },
            None => {
                tracing::warn!(
                    "no USB role/mode knob found in sysfs/debugfs; musb may stay 'not attached'."
                );
                carplog("no USB role/mode knob found (need dr_mode=peripheral in DT)");
            }
        }

        checkpoint!(Stage::AwaitRoleSwitch);
        let t_switch = self.await_role_switch(&mut ep0, &stop)?;

        on_stage(Stage::SwitchToHost);
        carplog_deferred("stage SwitchToHost".into());
        // Allwinner H616 MUSB: switch USB0 PHY to Host BEFORE unbinding the gadget so
        // `sunxi_musb_work()` sees `SUNXI_MUSB_FL_ENABLED == 1` and reroutes PHY0 to EHCI0/OHCI0.
        let switch_start = Instant::now();
        apply_old_scheme_first(
            Path::new(OLDSCHEME_PATH),
            runtime_config.usb_old_scheme_first,
        );
        apply_usbcore_car_quirks(runtime_config.hub_quirks_minimal);
        crate::usb_diag::disable_usb_autosuspend();
        if !runtime_config.ncm_defer_until_auth {
            ensure_cdc_ncm_loaded();
        }
        role::reenable_usb1_port();
        role::switch_to(Role::Host).map_err(io(Stage::SwitchToHost))?;
        carplog_deferred("handover PHY switched to host; releasing MUSB gadget".into());
        g.unbind().map_err(io(Stage::SwitchToHost))?;
        carplog_deferred("handover UDC unbound".into());
        drop(ep0);
        carplog_deferred("handover all ep0 closed".into());
        g.remove().map_err(io(Stage::SwitchToHost))?;
        carplog_deferred("handover gadget removed; awaiting USB0 car enumeration".into());
        crate::usb_diag::capture_async("host handover completed; awaiting car enumeration");
        let elapsed = switch_start.elapsed();
        tracing::info!(
            "role: host handover command completed ({} ms); awaiting car enumeration",
            elapsed.as_millis()
        );

        on_stage(Stage::Iap2Handshake);
        carplog_deferred("stage Iap2Handshake; waiting for USB0 car".into());
        let PreIap2Net {
            early_ncm,
            pre_isolated,
            mut dhcp,
            mut discovery,
        } = self.run_iap2(&stop, &runtime_config, auto_state, &mut on_event)?;

        checkpoint!(Stage::IsolateNcm);
        let ncm_iface = early_ncm
            .or_else(|| crate::netif::discover_carplay_iface(Duration::from_secs(5)))
            .unwrap_or_else(|| crate::netif::CARPLAY_IF.to_string());
        if std::path::Path::new(&format!("/sys/class/net/{ncm_iface}")).exists() {
            if !pre_isolated {
                setup_ncm_network(
                    &ncm_iface,
                    &runtime_config,
                    &stop,
                    &mut dhcp,
                    &mut discovery,
                    "isolating car NCM interface",
                );
            } else if runtime_config.dhcp && dhcp.is_none() {
                dhcp = Some(DhcpHandle::start(&ncm_iface, stop.clone()));
            }
            let has_ll = if pre_isolated
                && crate::airplay::mdns::iface_link_local_v6(&ncm_iface).is_some()
            {
                true
            } else {
                crate::netif::ensure_link_local(&ncm_iface, Duration::from_secs(2))
            };
            if discovery.is_none() {
                discovery = Some(crate::airplay::mdns::CarPlayDiscovery::start(&ncm_iface));
            }
            let has_v4 = crate::airplay::mdns::iface_ipv4(&ncm_iface);
            let mac = crate::netif::iface_mac_address(&ncm_iface);
            carplog_deferred(format!(
                "car NCM interface {ncm_iface} mac={mac:?} pre_isolated={pre_isolated} link_local_ready={has_ll} ipv4={has_v4:?}"
            ));
        } else {
            tracing::warn!("netif: {ncm_iface} did not appear within 5s");
            carplog_deferred(format!("WARN netif {ncm_iface} missing"));
        }

        on_stage(Stage::Ready);
        Ok(RoleSwitchResult {
            role_switch: elapsed,
            since_request: t_switch.elapsed(),
            ncm_iface,
            dhcp,
            discovery,
            runtime_config,
        })
    }

    /// If a prior CarPlay session died or restarted while USB0 was still in Host mode (or left
    /// `0424:4501` dangling on `ehci0`), detach `ehci0`, briefly bind so `SUNXI_MUSB_FL_ENABLED`
    /// allows `phy_set_mode(Peripheral)`, then unbind/remove (`SOFTCONN=0` Hi-Z) for 1500 ms so
    /// `0424:4501` `HOST_DET` reverts FlexConnect to `AS22` before re-advertising `05ac:12a8`.
    fn recover_lingering_host(
        &self,
        udc: &str,
        serial: &str,
        stop: &Arc<AtomicBool>,
    ) -> Result<(), BringUpError> {
        let knob = role::discover();
        if !role::host_recovery_needed(knob.as_ref()) {
            return Ok(());
        }
        carplog("recovering USB0 from lingering Host state before peripheral bind");
        tracing::warn!(
            "USB0 recovery: detaching ehci0 downstream + 1500 ms Hi-Z FlexConnect dwell"
        );
        role::detach_usb1_downstream();

        let g = CarplayGadget::with_serial(serial);
        g.create(udc).map_err(io(Stage::CreateGadget))?;
        let ep0 = Ep0Set::open(&g, &self.ffs_mount).map_err(io(Stage::OpenEndpoint0))?;
        g.bind(udc).map_err(io(Stage::BindUdc))?;
        if let Some(ref k) = knob {
            if let Err(e) = role::set_role(k, Role::Peripheral) {
                tracing::warn!("recovery set_role(Peripheral) failed on {:?}: {e}", k);
                carplog(&format!("recovery set_role(Peripheral) failed: {e}"));
            }
        }
        let _ = g.unbind();
        drop(ep0);
        let _ = g.remove();

        // Hold USB1 VBUS Hi-Z without re-enabling the host port early so the MG3
        // FlexConnect hub (`0424:4501`) drops cleanly before the next host attach.
        if !sleep_cancellable(Duration::from_millis(2000), stop) {
            return Err(BringUpError::Cancelled);
        }
        Ok(())
    }

    fn await_role_switch(
        &self,
        ep0: &mut Ep0Set,
        stop: &Arc<AtomicBool>,
    ) -> Result<Instant, BringUpError> {
        let deadline = Instant::now() + self.role_switch_timeout;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(BringUpError::Cancelled);
            }
            if Instant::now() > deadline {
                return Err(BringUpError::Timeout(Stage::AwaitRoleSwitch));
            }
            let events = ep0.poll_events().map_err(io(Stage::AwaitRoleSwitch))?;
            for (config, ev) in events {
                match ev {
                    FfsEvent::Setup(s) => {
                        let line = format!(
                            "ep0 config={config} setup bmRequestType=0x{:02x} bRequest=0x{:02x} wValue=0x{:04x} wIndex=0x{:04x} wLength={}",
                            s.request_type, s.request, s.value, s.index, s.length
                        );
                        tracing::info!("ffs: {line}");
                        if let Err(error) = ep0.reply(config, &s) {
                            carplog_deferred(format!("{line}; reply failed: {error}"));
                            if matches!(error.raw_os_error(), Some(libc::EIDRM | libc::EINVAL)) {
                                continue;
                            }
                            return Err(io(Stage::AwaitRoleSwitch)(error));
                        }
                        let acknowledged = Instant::now();
                        carplog_deferred(line);
                        if s.is_apple_role_switch() {
                            tracing::info!("ffs: Apple role switch request (0x40/0x51/1) received");
                            carplog_deferred(
                                "Apple role switch (0x40/0x51/1) ACK completed".into(),
                            );
                            // Allow MUSB hardware to clock out the USB2 control Status-Stage ZLP IN
                            // onto the wire before flipping PHY0 to Host.
                            std::thread::sleep(Duration::from_millis(15));
                            return Ok(acknowledged);
                        }
                    }
                    other => {
                        tracing::info!("ffs: ep0 event {other:?}");
                        carplog_deferred(format!("ep0 event config={config} {other:?}"));
                    }
                }
            }
        }
    }

    fn run_iap2(
        &self,
        stop: &Arc<AtomicBool>,
        runtime_config: &CarPlayRuntimeConfig,
        mut auto_state: AutoStepState,
        on_event: &mut impl FnMut(Iap2Event),
    ) -> Result<PreIap2Net, BringUpError> {
        use crate::iap2::transport::{flush_outputs, pump, HostBulk, Iap2Io};
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut io_dev = loop {
            if stop.load(Ordering::Relaxed) {
                return Err(BringUpError::Cancelled);
            }
            match HostBulk::open_first() {
                Ok(device) => break device,
                Err(e) if Instant::now() >= deadline => {
                    return Err(BringUpError::Io {
                        stage: Stage::Iap2Handshake,
                        source: std::io::Error::other(e.to_string()),
                    })
                }
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        };
        crate::usb_diag::disable_usb_autosuspend();
        if runtime_config.auto_step {
            auto_state.mark_car_enumerated(Path::new(DEFAULT_AUTO_STEP_PATH));
            if !auto_state.locked {
                let lock_watch = stop.clone();
                let prof = auto_state.profile;
                let _ = std::thread::Builder::new()
                    .name("cp2aa-autolock".into())
                    .spawn(move || {
                        for _ in 0..48 {
                            std::thread::sleep(Duration::from_millis(250));
                            if lock_watch.load(Ordering::Relaxed) {
                                return;
                            }
                        }
                        AutoStepState::mark_locked(Path::new(DEFAULT_AUTO_STEP_PATH), prof);
                        let name = CarPlayRuntimeConfig::auto_profile_name(prof);
                        tracing::info!(prof, name, "auto-step locked onto stable CarPlay profile");
                        carplog(&format!(
                            "AUTO-STEP LOCKED winning profile={prof} ({name}) after >=12s stable CarPlay session!"
                        ));
                    });
            }
        }
        carplog_deferred(format!(
            "USB0 car enumerated and iAP2 interface claimed: {}",
            io_dev.describe()
        ));
        crate::usb_diag::capture_async("USB0 car iAP2 interface claimed");

        // When `ncm_defer_until_auth` is false, bring up CDC-NCM (`rx_max`/`tx_max` ->
        // `SET_INTERFACE(2, 1)`) + DHCPv4 + `:7100` discovery BEFORE iAP2 `DETECT`. When true,
        // keep the NCM interface DOWN until iAP2 reaches `Ready` and the `cp2aa-iap2` pump is
        // active (without writing modprobe hold files or unloading `cdc_ncm`).
        let mut early_ncm = None;
        let mut pre_isolated = false;
        let mut dhcp = None;
        let mut discovery = None;
        if !runtime_config.ncm_defer_until_auth {
            early_ncm = crate::netif::discover_carplay_iface(Duration::from_millis(900));
            if let Some(ref iface) = early_ncm {
                if std::path::Path::new(&format!("/sys/class/net/{iface}")).exists() {
                    pre_isolated = setup_ncm_network(
                        iface,
                        runtime_config,
                        stop,
                        &mut dhcp,
                        &mut discovery,
                        "pre-iap2 isolating NCM interface",
                    );
                }
            }
        } else {
            carplog_deferred(format!(
                "pre-iap2 NCM setup deferred until auth (cdc_ncm_present={})",
                Path::new("/sys/module/cdc_ncm").exists()
            ));
        }
        let bt_mac = early_ncm
            .as_deref()
            .and_then(crate::netif::iface_mac_address)
            .unwrap_or_else(|| crate::netif::STABLE_CARPLAY_MAC.to_ascii_uppercase());
        carplog_deferred(format!(
            "pre-iap2 NCM bind check: {early_ncm:?} bt_mac={bt_mac} usb_serial={} pre_isolated={pre_isolated} dhcp_started={} ctrl_started={} cfg=({})",
            runtime_config.usb_serial(),
            dhcp.is_some(),
            discovery.is_some(),
            runtime_config.summary()
        ));

        let mut dev = Iap2Device::with_options(
            0xff,
            sys::random32(),
            runtime_config.power_ma,
            runtime_config.auth_first,
            runtime_config.power_split,
        )
        .with_transport_identity_ex(
            runtime_config.ungated_identity,
            runtime_config.transport_only_identity,
            runtime_config.post_power_4e0e,
            bt_mac,
            runtime_config.usb_serial(),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut buffer = [0u8; 16384];
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(BringUpError::Cancelled);
            }
            let n = io_dev
                .read(&mut buffer, Duration::from_millis(50))
                .map_err(io(Stage::Iap2Handshake))?;
            let mut outputs = Vec::new();
            if n > 0 {
                outputs.extend(dev.on_bytes(&buffer[..n]));
                loop {
                    let extra_n = io_dev
                        .try_read(&mut buffer)
                        .map_err(io(Stage::Iap2Handshake))?;
                    if extra_n == 0 {
                        break;
                    }
                    outputs.extend(dev.on_bytes(&buffer[..extra_n]));
                }
            }
            outputs.extend(dev.tick());
            flush_outputs(&mut io_dev, &mut dev, &mut buffer, outputs, &mut |event| {
                carplog_deferred(format!("iap2 {event:?}"));
                on_event(event);
            })
            .map_err(io(Stage::Iap2Handshake))?;
            if dev.state() == Iap2State::Failed {
                return Err(BringUpError::Iap2Failed);
            }
            if dev.state() == Iap2State::Ready {
                break;
            }
            if Instant::now() >= deadline {
                return Err(BringUpError::Timeout(Stage::Iap2Handshake));
            }
        }
        let session_stop = stop.clone();
        let stop_on_err = stop.clone();
        std::thread::Builder::new()
            .name("cp2aa-iap2".into())
            .spawn(move || {
                let r = pump(&mut io_dev, &mut dev, session_stop, |event| {
                    tracing::info!("iap2: {event:?}");
                    carplog_deferred(format!("iap2 {event:?}"));
                });
                if let Err(e) = r {
                    carplog(&format!("iap2 transport ended: {e}"));
                    crate::usb_diag::capture_fast_sync("iap2 transport ended");
                    stop_on_err.store(true, Ordering::Relaxed);
                    tracing::warn!("iap2 transport ended: {e}");
                    crate::usb_diag::capture_async("iap2 transport ended");
                }
            })
            .map_err(io(Stage::Iap2Handshake))?;

        if runtime_config.ncm_defer_until_auth {
            ensure_cdc_ncm_loaded();
            carplog_deferred(format!(
                "post-auth NCM setup starting (cdc_ncm_present={})",
                Path::new("/sys/module/cdc_ncm").exists()
            ));
            early_ncm = crate::netif::discover_carplay_iface(Duration::from_millis(1200));
            if let Some(ref iface) = early_ncm {
                if std::path::Path::new(&format!("/sys/class/net/{iface}")).exists() {
                    pre_isolated = setup_ncm_network(
                        iface,
                        runtime_config,
                        stop,
                        &mut dhcp,
                        &mut discovery,
                        "post-auth isolating NCM interface",
                    );
                }
            }
            let post_mac = early_ncm
                .as_deref()
                .and_then(crate::netif::iface_mac_address)
                .unwrap_or_else(|| crate::netif::STABLE_CARPLAY_MAC.to_ascii_uppercase());
            carplog_deferred(format!(
                "post-auth NCM bind: {early_ncm:?} bt_mac={post_mac} pre_isolated={pre_isolated} dhcp_started={} ctrl_started={}",
                dhcp.is_some(),
                discovery.is_some()
            ));
        }

        Ok(PreIap2Net {
            early_ncm,
            pre_isolated,
            dhcp,
            discovery,
        })
    }
}

struct PreIap2Net {
    early_ncm: Option<String>,
    pre_isolated: bool,
    dhcp: Option<DhcpHandle>,
    discovery: Option<crate::airplay::mdns::CarPlayDiscovery>,
}

fn setup_ncm_network(
    iface: &str,
    runtime_config: &CarPlayRuntimeConfig,
    stop: &Arc<AtomicBool>,
    dhcp: &mut Option<DhcpHandle>,
    discovery: &mut Option<crate::airplay::mdns::CarPlayDiscovery>,
    reason: &str,
) -> bool {
    crate::netif::configure_ncm_ntb_sizes(iface, runtime_config.ncm_ntb_iphone);
    crate::netif::ensure_stable_carplay_mac(iface);
    if runtime_config.dhcp && dhcp.is_none() {
        *dhcp = Some(DhcpHandle::start(iface, stop.clone()));
    }
    carplog_deferred(format!("{reason} {iface}"));
    crate::netif::apply(&crate::netif::isolation_plan(
        iface,
        crate::netif::CARPLAY_TABLE,
    ));
    if discovery.is_none() {
        *discovery = Some(crate::airplay::mdns::CarPlayDiscovery::start(iface));
    }
    true
}

/// Remove any leftover `/run/modprobe.d/cp2aa-hold-ncm.conf` written by older builds or
/// abnormal exits; ignore missing files.
fn cleanup_stale_ncm_hold_at(conf_path: &Path) {
    let _ = std::fs::remove_file(conf_path);
}

fn ensure_cdc_ncm_loaded() {
    if Path::new("/sys/module/cdc_ncm").exists() {
        return;
    }
    let res = Command::new("modprobe").arg("cdc_ncm").output();
    tracing::debug!("modprobe cdc_ncm check: {res:?}");
}

/// Set `/sys/module/usbcore/parameters/old_scheme_first` to `"Y"` (single reset -> `SET_ADDRESS`)
/// or `"N"` (Linux `new_scheme` double reset) and log readback.
fn apply_old_scheme_first(path: &Path, enabled: bool) {
    let want = if enabled { "Y" } else { "N" };
    let pre = std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned());
    let write_res = sys::write_attr(path, want).err().map(|e| e.to_string());
    let post = std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned());
    carplog_deferred(format!(
        "usbcore old_scheme_first: {pre:?} -> want={want} post={post:?} err={write_res:?}"
    ));
}

/// Compute the updated `usbcore.quirks` string:
/// - Always ensures `0789:0104:ak` and `8086:9999:ak` are present (`STRING_FETCH_255` + `NO_LPM`).
/// - When `hub_quirks_minimal` is `true`, explicitly removes `0424:4501` entries; when `false`,
///   ensures `0424:4501:ak` is present. Returns `None` if already identical.
pub fn compute_usbcore_quirks(existing: &str, hub_quirks_minimal: bool) -> Option<String> {
    let orig_entries: Vec<String> = existing
        .trim()
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .collect();

    let mut entries = orig_entries.clone();
    if hub_quirks_minimal {
        entries.retain(|e| !e.to_ascii_lowercase().starts_with("0424:4501"));
    }

    let mut required: Vec<(&str, &str)> =
        vec![("0789:0104", "0789:0104:ak"), ("8086:9999", "8086:9999:ak")];
    if !hub_quirks_minimal {
        required.insert(1, ("0424:4501", "0424:4501:ak"));
    }

    for (prefix, full) in required {
        if let Some(pos) = entries
            .iter()
            .position(|e| e.to_ascii_lowercase().starts_with(prefix))
        {
            entries[pos] = full.to_string();
        } else {
            entries.push(full.to_string());
        }
    }

    if entries == orig_entries {
        None
    } else {
        Some(entries.join(","))
    }
}

/// Apply `USB_QUIRK_STRING_FETCH_255` (`a`) + `USB_QUIRK_NO_LPM` (`k`) to CarPlay head units
/// (`0789:0104` MG3 Desay SV AS22 + `8086:9999` Harman), optionally omitting `0424:4501:ak` on the
/// Microchip SmartHub when `hub_quirks_minimal` is `true`.
fn apply_usbcore_car_quirks(hub_quirks_minimal: bool) {
    apply_usbcore_car_quirks_at(
        Path::new("/sys/module/usbcore/parameters/quirks"),
        hub_quirks_minimal,
    );
}

fn apply_usbcore_car_quirks_at(quirks_path: &Path, hub_quirks_minimal: bool) {
    let existing = std::fs::read_to_string(quirks_path).unwrap_or_default();
    if let Some(val) = compute_usbcore_quirks(&existing, hub_quirks_minimal) {
        if let Err(e) = sys::write_attr(quirks_path, &val) {
            tracing::debug!("usbcore quirks write skipped: {e}");
        }
        carplog_deferred(format!(
            "usbcore quirks (minimal={hub_quirks_minimal}): {:?} -> {val}",
            existing.trim()
        ));
    } else {
        carplog_deferred(format!(
            "usbcore quirks unchanged (minimal={hub_quirks_minimal}): {:?}",
            existing.trim()
        ));
    }
}

pub struct RoleSwitchResult {
    pub role_switch: Duration,
    pub since_request: Duration,
    pub ncm_iface: String,
    pub dhcp: Option<DhcpHandle>,
    pub discovery: Option<crate::airplay::mdns::CarPlayDiscovery>,
    pub runtime_config: CarPlayRuntimeConfig,
}

fn sleep_cancellable(dur: Duration, stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + dur;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        if rem.is_zero() {
            return true;
        }
        std::thread::sleep(rem.min(Duration::from_millis(25)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_before_start_returns_cancelled() {
        let b = BringUp::default();
        let stop = Arc::new(AtomicBool::new(true));
        let r = b.run(stop, |_| {}, |_| {});
        assert!(matches!(r, Err(BringUpError::Cancelled)));
    }

    #[test]
    fn stage_order_is_monotonic_enum() {
        let order = [
            Stage::MountConfigfs,
            Stage::CreateGadget,
            Stage::OpenEndpoint0,
            Stage::BindUdc,
            Stage::AwaitRoleSwitch,
            Stage::SwitchToHost,
            Stage::IsolateNcm,
            Stage::Iap2Handshake,
            Stage::Ready,
        ];
        assert_eq!(order.len(), 9);
        assert_eq!(order.first(), Some(&Stage::MountConfigfs));
        assert_eq!(order.last(), Some(&Stage::Ready));
    }

    #[test]
    fn compute_usbcore_quirks_handles_minimal_and_full_modes() {
        assert_eq!(
            compute_usbcore_quirks("", true),
            Some("0789:0104:ak,8086:9999:ak".into())
        );
        assert_eq!(
            compute_usbcore_quirks("", false),
            Some("0789:0104:ak,0424:4501:ak,8086:9999:ak".into())
        );
        // Switching from full -> minimal explicitly removes 0424:4501:ak while keeping unrelated quirks.
        assert_eq!(
            compute_usbcore_quirks("1234:5678:b,0789:0104:ak,0424:4501:ak,8086:9999:ak", true),
            Some("1234:5678:b,0789:0104:ak,8086:9999:ak".into())
        );
        // Idempotent when already matching.
        assert_eq!(
            compute_usbcore_quirks("0789:0104:ak,8086:9999:ak", true),
            None
        );
        assert_eq!(
            compute_usbcore_quirks("0789:0104:ak,0424:4501:ak,8086:9999:ak", false),
            None
        );
    }

    #[test]
    fn cleanup_stale_ncm_hold_removes_leftover_file() {
        let dir = std::env::temp_dir().join(format!("cp2aa-ncm-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("cp2aa-hold-ncm.conf");
        std::fs::write(&conf, "install cdc_ncm /bin/true\n").unwrap();
        assert!(conf.exists());

        cleanup_stale_ncm_hold_at(&conf);
        assert!(
            !conf.exists(),
            "startup cleanup must remove stale hold conf"
        );

        // Idempotent when already absent.
        cleanup_stale_ncm_hold_at(&conf);
        assert!(!conf.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_old_scheme_first_and_quirks_write_sysfs_attrs() {
        let dir = std::env::temp_dir().join(format!("cp2aa-usbcore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old_p = dir.join("old_scheme_first");
        let quirks_p = dir.join("quirks");
        std::fs::write(&old_p, "N\n").unwrap();
        std::fs::write(&quirks_p, "0789:0104:ak,0424:4501:ak,8086:9999:ak\n").unwrap();

        apply_old_scheme_first(&old_p, true);
        assert_eq!(std::fs::read_to_string(&old_p).unwrap(), "Y");
        apply_old_scheme_first(&old_p, false);
        assert_eq!(std::fs::read_to_string(&old_p).unwrap(), "N");

        apply_usbcore_car_quirks_at(&quirks_p, true);
        assert_eq!(
            std::fs::read_to_string(&quirks_p).unwrap(),
            "0789:0104:ak,8086:9999:ak"
        );
        apply_usbcore_car_quirks_at(&quirks_p, false);
        assert_eq!(
            std::fs::read_to_string(&quirks_p).unwrap(),
            "0789:0104:ak,8086:9999:ak,0424:4501:ak"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deferred_log_worker_batches_normal_writes_and_syncs_warn_error() {
        let dir = std::env::temp_dir().join(format!("cp2aa-carplog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("CP2AA-CARPLAY.log");
        let (tx, rx) = std::sync::mpsc::sync_channel(32);
        let log_path = path.clone();
        let worker = std::thread::spawn(move || {
            run_deferred_log_worker(rx, log_path, Duration::from_millis(60))
        });

        tx.send(DeferredLogEntry {
            formatted: "1.000 normal line 1\n".into(),
            urgent: false,
        })
        .unwrap();
        tx.send(DeferredLogEntry {
            formatted: "1.001 normal line 2\n".into(),
            urgent: false,
        })
        .unwrap();
        let expected_mid = "1.000 normal line 1\n1.001 normal line 2\n";
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut mid = String::new();
        while Instant::now() < deadline {
            if let Ok(contents) = std::fs::read_to_string(&path) {
                mid = contents;
                if mid == expected_mid {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(mid, expected_mid);

        tx.send(DeferredLogEntry {
            formatted: "1.002 WARN immediate\n".into(),
            urgent: true,
        })
        .unwrap();
        tx.send(DeferredLogEntry {
            formatted: "1.003 ERROR immediate\n".into(),
            urgent: true,
        })
        .unwrap();
        drop(tx);
        let (sync_flushes, nosync_flushes) = worker.join().unwrap();
        assert_eq!(nosync_flushes, 1);
        assert_eq!(sync_flushes, 2);
        let full = std::fs::read_to_string(&path).unwrap();
        assert!(full.contains("WARN immediate"));
        assert!(full.contains("ERROR immediate"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_cancellable_aborts_immediately_when_stopped() {
        let stop = AtomicBool::new(true);
        let t = Instant::now();
        assert!(!sleep_cancellable(Duration::from_secs(5), &stop));
        assert!(t.elapsed() < Duration::from_millis(200));

        let run = AtomicBool::new(false);
        assert!(sleep_cancellable(Duration::from_millis(10), &run));
    }
}
