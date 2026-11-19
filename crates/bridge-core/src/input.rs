//! Maps the MG3's CarPlay HID input (touch panel + steering-wheel consumer-control keys) into
//! the Android Auto input model. Pure arithmetic + enums so it is fully unit-testable.

use serde::Serialize;

/// The CarPlay panel geometry and the Android Auto surface may differ; we letterbox the AA surface
/// into the panel and scale touch coordinates accordingly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surface {
    /// CarPlay HID panel reports coordinates in 0..=panel_* (absolute).
    pub panel_w: u32,
    pub panel_h: u32,
    /// Android Auto display resolution advertised to the phone.
    pub aa_w: u32,
    pub aa_h: u32,
}

impl Surface {
    pub const MG3: Surface = Surface {
        panel_w: 800,
        panel_h: 480,
        aa_w: 800,
        aa_h: 480,
    };

    /// Map a panel coordinate to an AA coordinate, preserving aspect ratio (letterbox), clamped.
    pub fn map(&self, x: u32, y: u32) -> (u32, u32) {
        let sx = self.aa_w as f64 / self.panel_w as f64;
        let sy = self.aa_h as f64 / self.panel_h as f64;
        let s = sx.min(sy);
        let off_x = (self.aa_w as f64 - self.panel_w as f64 * s) / 2.0;
        let off_y = (self.aa_h as f64 - self.panel_h as f64 * s) / 2.0;
        let mx = (x as f64 * s + off_x)
            .round()
            .clamp(0.0, (self.aa_w - 1) as f64);
        let my = (y as f64 * s + off_y)
            .round()
            .clamp(0.0, (self.aa_h - 1) as f64);
        (mx as u32, my as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AaTouchAction {
    Down,
    Move,
    Up,
    PointerDown,
    PointerUp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AaTouchEvent {
    pub action: AaTouchAction,
    /// (pointer_id, x, y) for each active pointer.
    pub pointers: Vec<(u32, u32, u32)>,
    pub action_index: u32,
}

/// Android Auto `KeyCode`s we emit from steering-wheel consumer-control reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    Next,
    Prev,
    PlayPause,
    Play,
    Pause,
    Stop,
    VolumeUp,
    VolumeDown,
    Mute,
    VoiceAssist,
    Source,
    Call,
    EndCall,
    Home,
    Back,
}

impl KeyCode {
    /// Android `KeyEvent` / GAL `ButtonCode` integer advertised in `InputSourceService` and sent in
    /// `InputReport.key_event`.
    pub const fn android_keycode(self) -> i32 {
        match self {
            KeyCode::Source => 2,
            KeyCode::Home => 3,
            KeyCode::Back => 4,
            KeyCode::Call => 5,
            KeyCode::EndCall => 6,
            KeyCode::VolumeUp => 24,
            KeyCode::VolumeDown => 25,
            KeyCode::VoiceAssist => 84,
            KeyCode::PlayPause => 85,
            KeyCode::Stop => 86,
            KeyCode::Next => 87,
            KeyCode::Prev => 88,
            KeyCode::Play => 126,
            KeyCode::Pause => 127,
            KeyCode::Mute => 164,
        }
    }

    pub const SUPPORTED_ANDROID_KEYCODES: &'static [i32] =
        &[2, 3, 4, 5, 6, 24, 25, 84, 85, 86, 87, 88, 126, 127, 164];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AaKeyEvent {
    pub key: KeyCode,
    pub down: bool,
}

/// HID Consumer Control (0x0C) and Telephony (0x0B) usage codes seen on head-unit SWC reports.
pub mod consumer {
    pub const USAGE_PAGE_TELEPHONY: u16 = 0x000B;
    pub const USAGE_PAGE_CONSUMER: u16 = 0x000C;

    pub const PLAY: u16 = 0x00B0;
    pub const PAUSE: u16 = 0x00B1;
    pub const SCAN_NEXT: u16 = 0x00B5;
    pub const SCAN_PREV: u16 = 0x00B6;
    pub const STOP: u16 = 0x00B7;
    pub const PLAY_PAUSE: u16 = 0x00CD;
    pub const MUTE: u16 = 0x00E2;
    pub const VOLUME_UP: u16 = 0x00E9;
    pub const VOLUME_DOWN: u16 = 0x00EA;
    pub const VOICE_COMMAND: u16 = 0x00CF;
    pub const AC_SEARCH: u16 = 0x0221;
    pub const AC_HOME: u16 = 0x0223;
    pub const AC_BACK: u16 = 0x0224;
    pub const PHONE_CALL: u16 = 0x0074; // telephony page, vendor-mapped on MG3
    pub const SOURCE: u16 = 0x0083; // media select

    // HID Telephony Page (0x0B)
    pub const TELEPHONY_HOOK_SWITCH: u16 = 0x0020;
    pub const TELEPHONY_FLASH: u16 = 0x0021;
    pub const TELEPHONY_DROP: u16 = 0x0026;
    pub const TELEPHONY_PHONE_MUTE: u16 = 0x002F;
}

#[derive(Debug, Default)]
pub struct InputMapper {
    surface_cfg: Option<Surface>,
    active: Vec<(u32, u32, u32)>,
}

impl InputMapper {
    pub fn new(surface: Surface) -> InputMapper {
        InputMapper {
            surface_cfg: Some(surface),
            active: Vec::new(),
        }
    }

    fn surface(&self) -> Surface {
        self.surface_cfg.unwrap_or(Surface::MG3)
    }

    /// Clear any active touch pointer state (e.g. when the car screen loses focus).
    pub fn clear_active(&mut self) {
        self.active.clear();
    }

    /// Currently active pointers (`(pointer_id, x, y)`).
    pub fn active_pointers(&self) -> &[(u32, u32, u32)] {
        &self.active
    }

    /// Track a single-pointer touch event pre-scaled into the AA surface pixel grid `(mx, my)`.
    /// Preserves the lift coordinates on `down == false` before lifting and ignores orphan
    /// `down == false` events when no finger is active.
    pub fn on_panel_touch(&mut self, down: bool, mx: u16, my: u16) -> Option<AaTouchEvent> {
        let s = self.surface();
        let x = u32::from(mx).min(s.aa_w.saturating_sub(1));
        let y = u32::from(my).min(s.aa_h.saturating_sub(1));
        let idx = self.active.iter().position(|p| p.0 == 0);

        if down {
            if let Some(i) = idx {
                self.active[i] = (0, x, y);
                return Some(AaTouchEvent {
                    action: AaTouchAction::Move,
                    pointers: self.active.clone(),
                    action_index: 0,
                });
            }
            self.active.push((0, x, y));
            let action_index = (self.active.len() - 1) as u32;
            let action = if self.active.len() == 1 {
                AaTouchAction::Down
            } else {
                AaTouchAction::PointerDown
            };
            Some(AaTouchEvent {
                action,
                pointers: self.active.clone(),
                action_index,
            })
        } else {
            let i = idx?;
            self.active[i] = (0, x, y);
            if self.active.len() == 1 {
                let pointers = std::mem::take(&mut self.active);
                Some(AaTouchEvent {
                    action: AaTouchAction::Up,
                    pointers,
                    action_index: 0,
                })
            } else {
                let pointers = self.active.clone();
                self.active.remove(i);
                Some(AaTouchEvent {
                    action: AaTouchAction::PointerUp,
                    pointers,
                    action_index: i as u32,
                })
            }
        }
    }

    /// Feed a CarPlay touch report. `touches` is the set of pointers currently down, each
    /// (pointer_id, panel_x, panel_y). An empty set means all fingers lifted.
    pub fn on_touch(&mut self, touches: &[(u32, u32, u32)]) -> AaTouchEvent {
        let s = self.surface();
        let mapped: Vec<(u32, u32, u32)> = touches
            .iter()
            .map(|&(id, x, y)| {
                let (mx, my) = s.map(x, y);
                (id, mx, my)
            })
            .collect();

        let prev_ids: Vec<u32> = self.active.iter().map(|p| p.0).collect();
        let now_ids: Vec<u32> = mapped.iter().map(|p| p.0).collect();

        let action = if prev_ids.is_empty() && !now_ids.is_empty() {
            AaTouchAction::Down
        } else if !prev_ids.is_empty() && now_ids.is_empty() {
            AaTouchAction::Up
        } else if now_ids.len() > prev_ids.len() {
            AaTouchAction::PointerDown
        } else if now_ids.len() < prev_ids.len() {
            AaTouchAction::PointerUp
        } else {
            AaTouchAction::Move
        };

        let action_index = match action {
            AaTouchAction::PointerDown => now_ids
                .iter()
                .position(|id| !prev_ids.contains(id))
                .unwrap_or(0) as u32,
            AaTouchAction::PointerUp => prev_ids
                .iter()
                .position(|id| !now_ids.contains(id))
                .unwrap_or(0) as u32,
            _ => 0,
        };

        // On pointer-up AA still wants the lifted pointer in the report.
        let pointers = if action == AaTouchAction::Up {
            std::mem::take(&mut self.active)
        } else if action == AaTouchAction::PointerUp {
            let report = self.active.clone();
            self.active = mapped;
            report
        } else {
            self.active = mapped.clone();
            mapped
        };

        AaTouchEvent {
            action,
            pointers,
            action_index,
        }
    }

    pub fn on_consumer_key(&self, usage: u16, down: bool) -> Option<AaKeyEvent> {
        use consumer::*;
        let key = match usage {
            PLAY => KeyCode::Play,
            PAUSE => KeyCode::Pause,
            SCAN_NEXT => KeyCode::Next,
            SCAN_PREV => KeyCode::Prev,
            STOP => KeyCode::Stop,
            PLAY_PAUSE => KeyCode::PlayPause,
            VOLUME_UP => KeyCode::VolumeUp,
            VOLUME_DOWN => KeyCode::VolumeDown,
            MUTE => KeyCode::Mute,
            VOICE_COMMAND | AC_SEARCH => KeyCode::VoiceAssist,
            SOURCE => KeyCode::Source,
            PHONE_CALL => KeyCode::Call,
            AC_HOME => KeyCode::Home,
            AC_BACK => KeyCode::Back,
            _ => return None,
        };
        Some(AaKeyEvent { key, down })
    }

    pub fn on_media_key(&self, usage_page: u16, usage: u16, down: bool) -> Option<AaKeyEvent> {
        use consumer::*;
        match usage_page {
            USAGE_PAGE_CONSUMER => self.on_consumer_key(usage, down),
            USAGE_PAGE_TELEPHONY => {
                let key = match usage {
                    TELEPHONY_HOOK_SWITCH | TELEPHONY_FLASH => KeyCode::Call,
                    TELEPHONY_DROP => KeyCode::EndCall,
                    TELEPHONY_PHONE_MUTE => KeyCode::Mute,
                    _ => return None,
                };
                Some(AaKeyEvent { key, down })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_surface_maps_1to1() {
        let s = Surface::MG3;
        assert_eq!(s.map(0, 0), (0, 0));
        assert_eq!(s.map(400, 240), (400, 240));
        assert_eq!(s.map(799, 479), (799, 479));
        assert_eq!(s.map(5000, 5000), (799, 479)); // clamp
    }

    #[test]
    fn letterbox_scaling_preserves_aspect() {
        // panel wider aspect than AA surface -> fit to width, vertical centering
        let s = Surface {
            panel_w: 800,
            panel_h: 480,
            aa_w: 400,
            aa_h: 300,
        };
        assert_eq!(s.map(0, 0), (0, 30)); // scale 0.5, off_y = (300-240)/2 = 30
        assert_eq!(s.map(800, 480), (399, 270));
        assert_eq!(s.map(400, 240), (200, 150));
    }

    #[test]
    fn touch_lifecycle_down_move_up() {
        let mut m = InputMapper::new(Surface::MG3);
        let d = m.on_touch(&[(0, 100, 100)]);
        assert_eq!(d.action, AaTouchAction::Down);
        let mv = m.on_touch(&[(0, 150, 120)]);
        assert_eq!(mv.action, AaTouchAction::Move);
        assert_eq!(mv.pointers, vec![(0, 150, 120)]);
        let up = m.on_touch(&[]);
        assert_eq!(up.action, AaTouchAction::Up);
        assert_eq!(up.pointers, vec![(0, 150, 120)]); // lifted pointer still reported
    }

    #[test]
    fn multitouch_pointer_down_up_indices() {
        let mut m = InputMapper::new(Surface::MG3);
        m.on_touch(&[(0, 10, 10)]);
        let pd = m.on_touch(&[(0, 10, 10), (1, 20, 20)]);
        assert_eq!(pd.action, AaTouchAction::PointerDown);
        assert_eq!(pd.action_index, 1);
        assert_eq!(pd.pointers.len(), 2);
        let pu = m.on_touch(&[(1, 20, 20)]);
        assert_eq!(pu.action, AaTouchAction::PointerUp);
        assert_eq!(pu.action_index, 0); // pointer 0 lifted
    }

    #[test]
    fn steering_wheel_keys() {
        let m = InputMapper::new(Surface::MG3);
        assert_eq!(
            m.on_consumer_key(consumer::SCAN_NEXT, true),
            Some(AaKeyEvent {
                key: KeyCode::Next,
                down: true
            })
        );
        assert_eq!(
            m.on_consumer_key(consumer::VOICE_COMMAND, true)
                .unwrap()
                .key,
            KeyCode::VoiceAssist
        );
        assert_eq!(
            m.on_consumer_key(consumer::VOLUME_DOWN, false),
            Some(AaKeyEvent {
                key: KeyCode::VolumeDown,
                down: false
            })
        );
        assert_eq!(m.on_consumer_key(0xFFFF, true), None);
        assert_eq!(
            m.on_media_key(consumer::USAGE_PAGE_CONSUMER, consumer::PLAY_PAUSE, true),
            Some(AaKeyEvent {
                key: KeyCode::PlayPause,
                down: true
            })
        );
        assert_eq!(
            m.on_media_key(
                consumer::USAGE_PAGE_TELEPHONY,
                consumer::TELEPHONY_HOOK_SWITCH,
                true
            ),
            Some(AaKeyEvent {
                key: KeyCode::Call,
                down: true
            })
        );
        assert_eq!(
            m.on_media_key(
                consumer::USAGE_PAGE_TELEPHONY,
                consumer::TELEPHONY_DROP,
                false
            ),
            Some(AaKeyEvent {
                key: KeyCode::EndCall,
                down: false
            })
        );
        assert_eq!(KeyCode::PlayPause.android_keycode(), 85);
        assert_eq!(KeyCode::Next.android_keycode(), 87);
        assert!(KeyCode::SUPPORTED_ANDROID_KEYCODES.contains(&85));
    }

    #[test]
    fn panel_touch_preserves_lift_coords_and_ignores_orphan_up() {
        let mut m = InputMapper::new(Surface::MG3);
        assert!(m.on_panel_touch(false, 120, 240).is_none());

        let down = m.on_panel_touch(true, 100, 150).unwrap();
        assert_eq!(down.action, AaTouchAction::Down);
        assert_eq!(down.pointers, vec![(0, 100, 150)]);

        let mv = m.on_panel_touch(true, 140, 175).unwrap();
        assert_eq!(mv.action, AaTouchAction::Move);
        assert_eq!(mv.pointers, vec![(0, 140, 175)]);

        let up = m.on_panel_touch(false, 145, 180).unwrap();
        assert_eq!(up.action, AaTouchAction::Up);
        assert_eq!(up.pointers, vec![(0, 145, 180)]);
        assert!(m.active_pointers().is_empty());

        m.on_panel_touch(true, 10, 20).unwrap();
        assert_eq!(m.active_pointers().len(), 1);
        m.clear_active();
        assert!(m.active_pointers().is_empty());
        assert!(m.on_panel_touch(false, 10, 20).is_none());
    }
}
