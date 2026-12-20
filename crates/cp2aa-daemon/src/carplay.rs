//! Drive USB/iAP2 bring-up, then initiate a CarPlay AirPlay session to the car with automatic
//! recovery back to peripheral gadget mode if a session disconnects. Forwards MG3 touch + night
//! mode events directly into the Android Auto sink (`AaBridgeHandle`), and bridges live Android
//! Auto PCM audio into CarPlay `MainAudio` (`type=100` `S16BE` RTP).

use crate::hud::{HudAction, HudActionDeps, HudHandle};
use crate::state::{SessionPhase, SharedState, UsbRole};
use crate::youtube::{YoutubeCmd, YoutubeHandle, YoutubeQuality};
use crate::yt_overlay::YtOverlayAction;
use aa_sink::{AaBridgeHandle, AaInputCmd};
use bridge_core::ring::VideoRing;
use bridge_core::AudioRing;
use carplay_target::{
    airplay::client::{CarInputEvent, Client},
    bringup::BringUp,
    iap2::{Iap2Event, Iap2State},
    netif,
    role::{self, Role},
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

fn has_bound_carplay_udc(configfs_root: &Path) -> bool {
    let udc_path = configfs_root
        .join(carplay_target::gadget::GADGET_NAME)
        .join("UDC");
    std::fs::read_to_string(udc_path).is_ok_and(|s| !s.trim().is_empty())
}

fn should_switch_to_peripheral_on_exit(daemon_stop: bool, udc_bound: bool) -> bool {
    !daemon_stop && udc_bound
}

pub fn spawn(
    shared: SharedState,
    ring: VideoRing,
    audio_ring: AudioRing,
    aa: Option<AaBridgeHandle>,
    youtube: Option<YoutubeHandle>,
    hud: Option<(HudHandle, HudActionDeps)>,
    daemon_stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("cp2aa-carplay".into())
        .spawn(move || {
            while !daemon_stop.load(Ordering::Relaxed) {
                let session_stop = Arc::new(AtomicBool::new(false));
                let mut ncm_used: Option<String> = None;
                let res = run(
                    &shared,
                    &ring,
                    &audio_ring,
                    SessionSinks {
                        aa: aa.as_ref(),
                        youtube: youtube.as_ref(),
                        hud: hud.as_ref(),
                    },
                    &daemon_stop,
                    &session_stop,
                    &mut ncm_used,
                );
                session_stop.store(true, Ordering::Relaxed);
                if let Some(iface) = ncm_used.as_deref() {
                    netif::apply(&netif::teardown_plan(iface, netif::CARPLAY_TABLE));
                }
                if daemon_stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Err(error) = res {
                    let message = format!("{error:#}");
                    tracing::warn!("carplay session ended: {message}");
                    carplay_target::bringup::carplog(&format!("ERROR {message}"));
                    carplay_target::usb_diag::capture_async("CarPlay bring-up error");
                    shared.set_carplay_error(message);
                }
                shared.set_phase(SessionPhase::Idle);
                shared.set_role(UsbRole::Peripheral);
                let udc_bound = has_bound_carplay_udc(Path::new(carplay_target::gadget::CONFIGFS));
                if should_switch_to_peripheral_on_exit(
                    daemon_stop.load(Ordering::Relaxed),
                    udc_bound,
                ) {
                    let _ = role::switch_to(Role::Peripheral);
                }
                for _ in 0..20 {
                    if daemon_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .expect("spawn carplay thread")
}

struct ClearTouchGuard<'a> {
    aa: Option<&'a AaBridgeHandle>,
    down: bool,
}

impl ClearTouchGuard<'_> {
    fn clear_if_down(&mut self) {
        if self.down {
            self.down = false;
            if let Some(bridge) = self.aa {
                bridge.send_input(AaInputCmd::ClearTouch);
            }
        }
    }
}

impl Drop for ClearTouchGuard<'_> {
    fn drop(&mut self) {
        self.clear_if_down();
    }
}

#[derive(Clone, Copy)]
struct SessionSinks<'a> {
    aa: Option<&'a AaBridgeHandle>,
    youtube: Option<&'a YoutubeHandle>,
    hud: Option<&'a (HudHandle, HudActionDeps)>,
}

fn dispatch_car_inputs(
    car: &Client,
    sinks: SessionSinks<'_>,
    touch: &mut ClearTouchGuard<'_>,
    yt_wake_suppress_up: &mut bool,
) {
    let SessionSinks { aa, youtube, hud } = sinks;
    for ev in car.drain_inputs() {
        match ev {
            CarInputEvent::Touch {
                down,
                x,
                y,
                max_x,
                max_y,
            } => {
                let yt_full_now = youtube.is_some_and(YoutubeHandle::is_fullscreen_video);
                let yt_live_ov_now = youtube.is_some_and(YoutubeHandle::is_live_overlay_visible);
                let aa_streaming_now = aa.is_some_and(AaBridgeHandle::is_streaming);
                let screen_active_now = car.is_screen_active();
                match select_touch_route(
                    yt_full_now,
                    yt_live_ov_now,
                    aa_streaming_now,
                    screen_active_now,
                    down,
                    *yt_wake_suppress_up,
                ) {
                    TouchRoute::WakeYoutubeOverlay => {
                        touch.clear_if_down();
                        *yt_wake_suppress_up = true;
                        if let Some(yt) = youtube {
                            yt.show_live_overlay();
                        }
                    }
                    TouchRoute::SuppressWakeLift => {
                        *yt_wake_suppress_up = false;
                    }
                    TouchRoute::YoutubeLiveOverlay => {
                        touch.clear_if_down();
                        if let Some(yt) = youtube {
                            if let Some(act) = yt.on_overlay_touch(down, x, y, max_x, max_y) {
                                execute_live_overlay_action(yt, hud, act);
                            }
                        }
                    }
                    TouchRoute::AndroidAuto => {
                        *yt_wake_suppress_up = false;
                        if let Some(bridge) = aa {
                            touch.down = down;
                            bridge.send_input(AaInputCmd::Touch {
                                down,
                                x,
                                y,
                                max_x,
                                max_y,
                            });
                        }
                    }
                    TouchRoute::Hud => {
                        *yt_wake_suppress_up = false;
                        touch.clear_if_down();
                        if let Some((hud_h, hud_d)) = hud {
                            if let Some(action) = hud_h.on_touch(down, x, y, max_x, max_y) {
                                hud_h.execute_action(action, hud_d);
                            }
                        }
                    }
                    TouchRoute::Ignore => {}
                }
            }
            CarInputEvent::NightMode(night) => {
                if let Some((hud_h, _)) = hud {
                    hud_h.set_night_mode(night);
                }
                if let Some(bridge) = aa {
                    bridge.send_input(AaInputCmd::NightMode(night));
                }
            }
            CarInputEvent::MediaKey {
                usage_page,
                usage,
                down,
            } => {
                if let Some(yt) = youtube.filter(|y| y.is_active()) {
                    yt.handle_media_key(usage_page, usage, down);
                } else if let Some(bridge) = aa {
                    bridge.send_input(AaInputCmd::MediaKey {
                        usage_page,
                        usage,
                        down,
                    });
                }
            }
        }
    }
}

fn execute_live_overlay_action(
    yt: &YoutubeHandle,
    hud: Option<&(HudHandle, HudActionDeps)>,
    action: YtOverlayAction,
) {
    match action {
        YtOverlayAction::PlayPause => {
            let _ = yt.send_cmd(YoutubeCmd::PlayPause);
        }
        YtOverlayAction::SeekRel(delta_ms) => {
            let _ = yt.send_cmd(YoutubeCmd::SeekRel { delta_ms });
        }
        YtOverlayAction::SeekTo(position_ms) => {
            let _ = yt.send_cmd(YoutubeCmd::SeekTo { position_ms });
        }
        YtOverlayAction::CycleQuality => {
            let cur = yt.status().quality;
            let next = match cur {
                YoutubeQuality::Auto => YoutubeQuality::Smooth360p,
                YoutubeQuality::Smooth360p => YoutubeQuality::Sharp480p,
                YoutubeQuality::Sharp480p => YoutubeQuality::Auto,
            };
            let _ = yt.send_cmd(YoutubeCmd::SetQuality { quality: next });
        }
        YtOverlayAction::OpenBrowse => {
            yt.exit_to_hud_browse();
            if let Some((hud_h, _)) = hud {
                hud_h.open_youtube();
                hud_h.request_idr();
            }
        }
        YtOverlayAction::OpenHome => {
            yt.exit_to_hud_browse();
            if let Some((hud_h, _)) = hud {
                hud_h.open_home();
                hud_h.request_idr();
            }
        }
        YtOverlayAction::Stop => {
            let _ = yt.send_cmd(YoutubeCmd::Stop);
            if let Some((hud_h, _)) = hud {
                hud_h.open_youtube();
                hud_h.request_idr();
            }
        }
        YtOverlayAction::ReturnToAndroidAuto => {
            yt.exit_to_hud_browse();
            if let Some((hud_h, hud_d)) = hud {
                hud_h.open_home();
                hud_h.execute_action(HudAction::ReturnToAndroidAuto, hud_d);
            }
        }
        YtOverlayAction::Dismiss => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TouchRoute {
    WakeYoutubeOverlay,
    SuppressWakeLift,
    YoutubeLiveOverlay,
    AndroidAuto,
    Hud,
    Ignore,
}

fn select_touch_route(
    youtube_fullscreen: bool,
    youtube_live_overlay: bool,
    aa_streaming: bool,
    screen_active: bool,
    down: bool,
    wake_suppress_up: bool,
) -> TouchRoute {
    if youtube_fullscreen && screen_active {
        if down {
            TouchRoute::WakeYoutubeOverlay
        } else {
            TouchRoute::Ignore
        }
    } else if wake_suppress_up {
        if down {
            TouchRoute::Ignore
        } else {
            TouchRoute::SuppressWakeLift
        }
    } else if youtube_live_overlay && screen_active {
        TouchRoute::YoutubeLiveOverlay
    } else if aa_streaming {
        TouchRoute::AndroidAuto
    } else if screen_active {
        TouchRoute::Hud
    } else {
        TouchRoute::Ignore
    }
}

fn run(
    shared: &SharedState,
    ring: &VideoRing,
    audio_ring: &AudioRing,
    sinks: SessionSinks<'_>,
    daemon_stop: &Arc<AtomicBool>,
    session_stop: &Arc<AtomicBool>,
    ncm_out: &mut Option<String>,
) -> anyhow::Result<()> {
    let SessionSinks { aa, youtube, hud } = sinks;
    let bring = BringUp::default();
    let stop_watch = session_stop.clone();
    let d_stop = daemon_stop.clone();
    std::thread::spawn(move || {
        while !stop_watch.load(Ordering::Relaxed) {
            if d_stop.load(Ordering::Relaxed) {
                stop_watch.store(true, Ordering::Relaxed);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });

    let result = bring.run(
        session_stop.clone(),
        |stage| {
            shared.set_carplay_stage(format!("{stage:?}"));
            tracing::info!(?stage, "carplay bring-up");
        },
        |event| {
            if let Iap2Event::State(Iap2State::Ready) = event {
                shared.set_phase(SessionPhase::Iap2Ready);
                shared.set_role(UsbRole::Host);
            }
            tracing::info!("iap2: {event:?}");
        },
    )?;
    *ncm_out = Some(result.ncm_iface.clone());
    shared.set_role_switch_ms(result.role_switch.as_millis() as u64);
    shared.set_carplay_stage("AirPlaySetup".into());
    carplay_target::bringup::carplog_deferred(format!(
        "stage AirPlaySetup iface={}",
        result.ncm_iface
    ));
    let mut car = Client::discover_and_connect_full(
        &result.ncm_iface,
        &result.runtime_config,
        result.discovery,
        result.dhcp,
        Some(audio_ring.clone()),
    )?;
    car.set_event_waker({
        let r = ring.clone();
        Arc::new(move || r.wake())
    });
    let (width, height) = car.dimensions();
    tracing::info!(width, height, "CarPlay screen channel established");
    carplay_target::bringup::carplog_deferred(format!(
        "stage Streaming screen={}x{}",
        width, height
    ));
    shared.set_phase(SessionPhase::CarPlayActive);
    shared.set_carplay_stage("Streaming".into());

    let mut touch = ClearTouchGuard { aa, down: false };
    let mut yt_wake_suppress_up = false;
    let mut was_live_streaming = false;
    let mut last_video_delivery = std::time::Instant::now();
    let mut last_gap_log = std::time::Instant::now() - Duration::from_secs(2);
    while !session_stop.load(Ordering::Relaxed) && !daemon_stop.load(Ordering::Relaxed) {
        car.maintain()?;
        if aa.is_some_and(AaBridgeHandle::take_exited_to_native) {
            touch.clear_if_down();
            yt_wake_suppress_up = false;
            if let Some(bridge) = aa {
                if !bridge.status().bt_pan_connected {
                    bridge.nudge_bt_pan();
                }
            }
            if let Some((hud_h, _)) = hud {
                hud_h.open_home();
                hud_h.request_idr();
            }
        }
        let screen_active = car.is_screen_active();
        let aa_streaming = aa.is_some_and(AaBridgeHandle::is_streaming);
        if let Some(yt) = youtube {
            yt.set_aa_connected(aa.is_some_and(AaBridgeHandle::is_session_connected));
        }
        let yt_video_active = youtube.is_some_and(YoutubeHandle::is_video_output_active);
        let live_streaming = yt_video_active || aa_streaming;
        if was_live_streaming && !live_streaming {
            touch.clear_if_down();
            yt_wake_suppress_up = false;
            if let Some((hud_h, _)) = hud {
                hud_h.request_idr();
            }
        }
        was_live_streaming = live_streaming;

        dispatch_car_inputs(&car, sinks, &mut touch, &mut yt_wake_suppress_up);

        if screen_active {
            if car.take_needs_idr_prime() {
                if let Some(idr) = ring.take_idr_and_resync() {
                    car.send_frame(&idr.data, idr.pts_90khz, true)?;
                }
                if yt_video_active {
                    if let Some(yt) = youtube {
                        yt.request_idr();
                    }
                } else if aa_streaming {
                    if let Some(bridge) = aa {
                        bridge.send_input(AaInputCmd::RequestKeyframe);
                    }
                } else if let Some((hud_h, _)) = hud {
                    hud_h.request_idr();
                }
            }
            if car.take_force_keyframe_request() {
                if yt_video_active {
                    if let Some(yt) = youtube {
                        yt.request_idr();
                    }
                } else if !live_streaming {
                    if let Some((hud_h, _)) = hud {
                        hud_h.request_idr_only();
                    }
                }
            }
            if ring.take_idr_resync_requested() {
                tracing::info!("carplay: video ring overflowed; requesting immediate IDR resync");
                if yt_video_active {
                    if let Some(yt) = youtube {
                        yt.request_idr();
                    }
                } else if aa_streaming {
                    if let Some(bridge) = aa {
                        bridge.send_input(AaInputCmd::RequestKeyframe);
                    }
                } else if let Some((hud_h, _)) = hud {
                    hud_h.request_idr();
                }
            }
            if let Some(frame) = ring.wait_pop_or_wake(Duration::from_millis(100)) {
                car.send_frame(&frame.data, frame.pts_90khz, frame.is_idr)?;
                for _ in 0..7 {
                    dispatch_car_inputs(&car, sinks, &mut touch, &mut yt_wake_suppress_up);
                    let Some(next_frame) = ring.try_pop() else {
                        break;
                    };
                    car.send_frame(&next_frame.data, next_frame.pts_90khz, next_frame.is_idr)?;
                }
                last_video_delivery = std::time::Instant::now();
            } else {
                let expects_frames = match ring.active_source() {
                    bridge_core::ring::VideoSource::Youtube => {
                        youtube.is_some_and(|y| y.status().playing)
                    }
                    bridge_core::ring::VideoSource::AndroidAuto => aa_streaming,
                    _ => false,
                };
                if expects_frames
                    && last_video_delivery.elapsed() >= Duration::from_millis(250)
                    && last_gap_log.elapsed() >= Duration::from_secs(2)
                {
                    tracing::info!(
                        source = ?ring.active_source(),
                        gap_ms = last_video_delivery.elapsed().as_millis() as u64,
                        ring_depth = ring.stats().depth,
                        "video: no frame available for car delivery"
                    );
                    last_gap_log = std::time::Instant::now();
                }
            }
        } else {
            last_video_delivery = std::time::Instant::now();
            touch.clear_if_down();
            yt_wake_suppress_up = false;
            std::thread::sleep(Duration::from_millis(10));
        }

        dispatch_car_inputs(&car, sinks, &mut touch, &mut yt_wake_suppress_up);
        let aa_streaming_phase = aa.is_some_and(AaBridgeHandle::is_streaming);
        let youtube_active_phase = youtube.is_some_and(YoutubeHandle::is_active);
        shared.set_phase(if aa_streaming_phase {
            SessionPhase::AndroidAuto
        } else if youtube_active_phase {
            SessionPhase::Youtube
        } else {
            SessionPhase::CarPlayActive
        });
    }
    touch.clear_if_down();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_routing_has_zero_aa_corner_interception_and_handles_youtube_live_overlay() {
        // AA active: ALL touches (including any corner coordinates) go straight to Android Auto.
        assert_eq!(
            select_touch_route(false, false, true, true, true, false),
            TouchRoute::AndroidAuto
        );
        assert_eq!(
            select_touch_route(false, false, true, true, false, false),
            TouchRoute::AndroidAuto
        );

        // Fullscreen YouTube tap-down wakes live overlay; jitter move & matching lift suppressed cleanly.
        assert_eq!(
            select_touch_route(true, false, false, true, true, false),
            TouchRoute::WakeYoutubeOverlay
        );
        assert_eq!(
            select_touch_route(false, true, false, true, true, true),
            TouchRoute::Ignore
        );
        assert_eq!(
            select_touch_route(false, true, false, true, false, true),
            TouchRoute::SuppressWakeLift
        );

        // Once wake lift completed, subsequent taps & scrubber drags route to live overlay.
        assert_eq!(
            select_touch_route(false, true, false, true, true, false),
            TouchRoute::YoutubeLiveOverlay
        );
        assert_eq!(
            select_touch_route(false, true, false, true, false, false),
            TouchRoute::YoutubeLiveOverlay
        );

        // HUD tap when neither AA nor YouTube live overlay is active.
        assert_eq!(
            select_touch_route(false, false, false, true, true, false),
            TouchRoute::Hud
        );
        assert_eq!(
            select_touch_route(true, false, false, false, true, false),
            TouchRoute::Ignore
        );
    }

    #[test]
    fn peripheral_exit_switch_requires_live_udc_and_no_daemon_stop() {
        assert!(!should_switch_to_peripheral_on_exit(true, true));
        assert!(!should_switch_to_peripheral_on_exit(true, false));
        assert!(!should_switch_to_peripheral_on_exit(false, false));
        assert!(should_switch_to_peripheral_on_exit(false, true));
    }

    #[test]
    fn detects_bound_carplay_udc_attribute() {
        let dir = std::env::temp_dir().join(format!("cp2aa-udc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!has_bound_carplay_udc(&dir));

        let gdir = dir.join(carplay_target::gadget::GADGET_NAME);
        std::fs::create_dir_all(&gdir).unwrap();
        std::fs::write(gdir.join("UDC"), "\n").unwrap();
        assert!(!has_bound_carplay_udc(&dir));

        std::fs::write(gdir.join("UDC"), "musb-hdrc.4.auto\n").unwrap();
        assert!(has_bound_carplay_udc(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
