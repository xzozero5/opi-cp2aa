//! Drive USB/iAP2 bring-up, then initiate a CarPlay AirPlay session to the car with automatic
//! recovery back to peripheral gadget mode if a session disconnects. Forwards MG3 touch + night
//! mode events directly into the Android Auto sink (`AaBridgeHandle`), and bridges live Android
//! Auto PCM audio into CarPlay `MainAudio` (`type=100` `S16BE` RTP).

use crate::cast::{CastCmd, CastHandle, TouchAction};
use crate::hud::{HudActionDeps, HudHandle};
use crate::state::{SessionPhase, SharedState, UsbRole};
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
    cast: Option<CastHandle>,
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
                        cast: cast.as_ref(),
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

struct SessionSinks<'a> {
    aa: Option<&'a AaBridgeHandle>,
    cast: Option<&'a CastHandle>,
    hud: Option<&'a (HudHandle, HudActionDeps)>,
}

fn normalize_touch_coords(x: u32, y: u32, max_x: u32, max_y: u32) -> (f64, f64) {
    let nx = if max_x > 0 {
        (f64::from(x.min(max_x)) / f64::from(max_x)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ny = if max_y > 0 {
        (f64::from(y.min(max_y)) / f64::from(max_y)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (nx, ny)
}

fn map_cast_media_key(usage_page: u16, usage: u16, down: bool) -> Option<CastCmd> {
    if !down || usage_page != 0x0c {
        return None;
    }
    match usage {
        0x00CD => Some(CastCmd::PlayPause),
        0x00B0 => Some(CastCmd::Play),
        0x00B1 => Some(CastCmd::Pause),
        0x00B7 => Some(CastCmd::Stop),
        _ => None,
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
    let SessionSinks { aa, cast, hud } = sinks;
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
    let (width, height) = car.dimensions();
    tracing::info!(width, height, "CarPlay screen channel established");
    carplay_target::bringup::carplog_deferred(format!(
        "stage Streaming screen={}x{}",
        width, height
    ));
    shared.set_phase(SessionPhase::CarPlayActive);
    shared.set_carplay_stage("Streaming".into());

    let mut touch = ClearTouchGuard { aa, down: false };
    let mut cast_touch_down = false;
    let mut last_cast_xy = (0.5f64, 0.5f64);
    let mut was_live_streaming = false;
    while !session_stop.load(Ordering::Relaxed) && !daemon_stop.load(Ordering::Relaxed) {
        car.maintain()?;
        let screen_active = car.is_screen_active();
        let aa_streaming = aa.is_some_and(AaBridgeHandle::is_streaming);
        let cast_streaming = cast.is_some_and(CastHandle::is_streaming);
        let live_streaming = cast_streaming || aa_streaming;
        if was_live_streaming && !live_streaming {
            touch.clear_if_down();
            cast_touch_down = false;
            if let Some((hud_h, _)) = hud {
                hud_h.request_idr();
            }
        }
        if !cast_streaming {
            cast_touch_down = false;
        }
        was_live_streaming = live_streaming;

        if screen_active {
            if car.take_needs_idr_prime() {
                if let Some(idr) = ring.take_idr_and_resync() {
                    car.send_frame(&idr.data, idr.pts_90khz, true)?;
                }
                if !cast_streaming && aa_streaming {
                    if let Some(bridge) = aa {
                        bridge.send_input(AaInputCmd::RequestKeyframe);
                    }
                } else if !live_streaming {
                    if let Some((hud_h, _)) = hud {
                        hud_h.request_idr();
                    }
                }
            }
            if car.take_force_keyframe_request() && !live_streaming {
                if let Some((hud_h, _)) = hud {
                    hud_h.request_idr_only();
                }
            }
            if let Some(frame) = ring.wait_pop(Duration::from_millis(200)) {
                car.send_frame(&frame.data, frame.pts_90khz, frame.is_idr)?;
            }
        } else {
            touch.clear_if_down();
            if cast_touch_down {
                cast_touch_down = false;
                if let Some(ch) = cast {
                    let _ = ch.send_cmd(CastCmd::Touch {
                        action: TouchAction::Up,
                        x: last_cast_xy.0,
                        y: last_cast_xy.1,
                    });
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for ev in car.drain_inputs() {
            match ev {
                CarInputEvent::Touch {
                    down,
                    x,
                    y,
                    max_x,
                    max_y,
                } => {
                    if cast_streaming && screen_active {
                        touch.clear_if_down();
                        let (nx, ny) = normalize_touch_coords(x, y, max_x, max_y);
                        last_cast_xy = (nx, ny);
                        let action = if down {
                            let act = if cast_touch_down {
                                TouchAction::Move
                            } else {
                                TouchAction::Down
                            };
                            cast_touch_down = true;
                            act
                        } else {
                            cast_touch_down = false;
                            TouchAction::Up
                        };
                        if let Some(ch) = cast {
                            let _ = ch.send_cmd(CastCmd::Touch {
                                action,
                                x: nx,
                                y: ny,
                            });
                        }
                    } else if aa_streaming {
                        cast_touch_down = false;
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
                    } else if screen_active {
                        touch.clear_if_down();
                        cast_touch_down = false;
                        if let Some((hud_h, hud_d)) = hud {
                            if let Some(action) = hud_h.on_touch(down, x, y, max_x, max_y) {
                                hud_h.execute_action(action, hud_d);
                            }
                        }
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
                    if cast_streaming {
                        if let Some(cmd) = map_cast_media_key(usage_page, usage, down) {
                            if let Some(ch) = cast {
                                let _ = ch.send_cmd(cmd);
                            }
                        }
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
        shared.set_phase(if cast_streaming {
            SessionPhase::DirectCast
        } else if aa_streaming {
            SessionPhase::AndroidAuto
        } else {
            SessionPhase::CarPlayActive
        });
    }
    touch.clear_if_down();
    if cast_touch_down {
        if let Some(ch) = cast {
            let _ = ch.send_cmd(CastCmd::Touch {
                action: TouchAction::Up,
                x: last_cast_xy.0,
                y: last_cast_xy.1,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_touch_normalization_and_media_key_mapping() {
        let (x0, y0) = normalize_touch_coords(0, 0, 32767, 32767);
        assert_eq!((x0, y0), (0.0, 0.0));
        let (x1, y1) = normalize_touch_coords(40000, 16384, 32767, 32767);
        assert_eq!(x1, 1.0);
        assert!((y1 - 0.5).abs() < 0.001);

        assert_eq!(
            map_cast_media_key(0x0c, 0x00CD, true),
            Some(CastCmd::PlayPause)
        );
        assert_eq!(map_cast_media_key(0x0c, 0x00B0, true), Some(CastCmd::Play));
        assert_eq!(map_cast_media_key(0x0c, 0x00B1, true), Some(CastCmd::Pause));
        assert_eq!(map_cast_media_key(0x0c, 0x00B7, true), Some(CastCmd::Stop));
        assert_eq!(map_cast_media_key(0x0c, 0x00CD, false), None);
        assert_eq!(map_cast_media_key(0x0b, 0x0020, true), None);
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
