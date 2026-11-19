//! Runtime-configurable CarPlay protocol knobs persisted at `/data/carplay.conf` (`key=value`)
//! and editable live from the Web UI (`http://192.168.50.1/`), plus crash-safe auto-stepping
//! profile state at `/data/carplay-auto.state` so a single in-car plug-in automatically walks
//! through all remaining CarPlay handshake profiles across `<12 s` cutoffs and permanently locks
//! onto the first profile that holds a continuous session.

use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;

pub const DEFAULT_CARPLAY_CONF_PATH: &str = "/data/carplay.conf";
pub const DEFAULT_AUTO_STEP_PATH: &str = "/data/carplay-auto.state";

/// Realistic 40-character lowercase hex iPhone UDID (`iPhone8,1` / pre-2018 USB `iSerialNumber`).
pub const UDID_40_HEX: &str = "a3f89c124d7e08b56c2190ef43a781bc9204de61";
/// Realistic 24-character uppercase hex iPhone USB `iSerialNumber` (`iPhone11+` / `usbTransportIdentifier`).
pub const UDID_24_HEX: &str = "000080200019211E21C1001E";
/// Number of automatic protocol profiles cycled by [`AutoStepState`].
pub const AUTO_PROFILE_COUNT: u8 = 4;
/// Schema version for `/data/carplay-auto.state`; bumped whenever profile definitions change so
/// upgrading via Web OTA automatically starts cleanly at `profile = 0` (`locked = false`).
pub const AUTO_STEP_SCHEMA: u32 = 56;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarPlayRuntimeConfig {
    /// Run Apple MFi AIS §12 Authentication (`0xAA00..0xAA05`) BEFORE §13 Identification
    /// (`0x1D00..0x1D02`), matching a real iPhone's wire order (with automatic 750 ms fallback to
    /// `0x1D00` if an accessory ignores pre-ident `0xAA00`).
    pub auth_first: bool,
    /// Emit iAP2 `0xAE01` (`PowerUpdate`) as two separate control messages (`param 0` max current,
    /// then `param 1` will charge) instead of one combined multi-TLV `0xAE01` message.
    pub power_split: bool,
    /// Push post-auth iPhone identity notifications (`0x4E0C`, `0x4E09`, `0x4E0A`, `0x4E0B`)
    /// even when the head unit's `0x1D01` `MessagesReceivedFromDevice` (`param 7`) omits them.
    pub ungated_identity: bool,
    /// When `ungated_identity` is true, emit ONLY `0x4E0C` (`DeviceUUIDUpdate`) unconditionally
    /// while keeping `0x4E09..0x4E0B` gated by `MessagesReceivedFromDevice`.
    pub transport_only_identity: bool,
    /// Use the 24-character uppercase hex UDID (`000080200019211E21C1001E`) instead of the
    /// 40-character lowercase hex UDID (`a3f89c124d7e08b56c2190ef43a781bc9204de61`) in both the
    /// USB `05ac:12a8` `iSerialNumber` descriptor and iAP2 `0x4E0E` `usbTransportIdentifier`.
    pub udid_24: bool,
    /// Send CarPlay MFi-SAP `POST /auth-setup` (`0x01 || X25519_pubkey`, 33 bytes) on RTSP `:5000`
    /// right before `SETUP /setup` (non-fatal if the head unit responds with 4xx).
    pub auth_setup: bool,
    /// Always emit initial `modesChanged` (`MainScreen=Accessory(2/2)` -> `Controller(1/1)`) even
    /// when `/info` reports `takeConstraint = 1000`.
    pub force_screen_sync: bool,
    /// Strictly honour `/info.modes` `MainScreen` `takeConstraint >= 1000` (`Never`) by sending
    /// `modesChanged(MainScreen = 2/2)` + `1 Hz /feedback` and deferring `MainScreen = 1/1` +
    /// `SETUP / (type=110)` until the head unit sends `requestUI` or `changeModes(Untake/Unborrow)`.
    pub defer_screen_until_ui: bool,
    /// Emit `0x4E0E` (`DeviceTransportIdentifierNotification`) fire-and-forget (untracked, zero
    /// retransmissions) strictly AFTER `0xAE01` (`PowerUpdate`) is link-ACKed.
    pub post_power_4e0e: bool,
    /// Automatically step across [`AUTO_PROFILE_COUNT`] handshake profiles when an actual CarPlay
    /// USB host session (`0789:0104`) disconnects within `<12 s`, and lock permanently onto the
    /// first profile that stays connected `>=12 s`.
    pub auto_step: bool,
    /// Run the built-in isolated CDC-NCM DHCPv4 + RFC 3927 IPv4LL (`169.254.x.y/16`) client and
    /// publish an IPv4 `A` record in `_carplay-ctrl._tcp.local.`.
    pub dhcp: bool,
    /// Claim `MainAudio = 1/1` (`Controller`) in `modesChanged` and open `SETUP /` `type=100`
    /// (`PCM 48kHz/44.1kHz stereo S16BE` over RTP `PT=100`).
    pub audio: bool,
    /// Dynamically switch `MainAudio` (`type=100`) to `input=true` (`speechRecognition`/`telephony`)
    /// whenever the Android phone opens `CH_MIC` (Google Assistant / voice search / calls), routing
    /// the car's physical microphone RTP stream into Android Auto `CH_MIC`.
    pub mic: bool,
    /// Maximum milliseconds to wait for the car to dial `:7100/ctrl-int/1/connect` once discovery
    /// starts (breaks immediately as soon as `invites > 0`).
    pub wait_invite_ms: u64,
    /// Maximum USB charging current (`mA`) advertised in iAP2 `0xAE01` (`PowerUpdate`).
    pub power_ma: u16,
    /// Dial the head unit's AirPlay receiver (`:5000` / `:7000`) directly if no `:7100` invite
    /// arrives within `wait_invite_ms`.
    pub dial_direct: bool,
    /// Use Linux `usbcore.old_scheme_first=Y` (single reset -> `SET_ADDRESS`) before host handover
    /// to avoid triggering a second port reset on `0424:4501` Multi-Host Endpoint Reflector.
    pub usb_old_scheme_first: bool,
    /// Cap CDC-NCM `rx_max`/`tx_max` via sysfs (`12288`/`15224`) while the netif is DOWN so stock
    /// Linux `cdc_ncm` issues `USB_CDC_SET_NTB_INPUT_SIZE` (`0x21/0x86`) with iPhone NTB sizes.
    pub ncm_ntb_iphone: bool,
    /// Hold `cdc_ncm` unloaded until iAP2 reaches `State::Ready` and the full-duplex `cp2aa-iap2`
    /// pump is running, then load `cdc_ncm` cleanly without contending with early iAP2 probes.
    pub ncm_defer_until_auth: bool,
    /// Apply minimal `usbcore.quirks` (`0789:0104:ak,8086:9999:ak` only, removing `0424:4501:ak`).
    pub hub_quirks_minimal: bool,
}

impl Default for CarPlayRuntimeConfig {
    fn default() -> Self {
        Self {
            auth_first: true,
            power_split: false,
            ungated_identity: true,
            transport_only_identity: false,
            udid_24: false,
            auth_setup: false,
            force_screen_sync: false,
            defer_screen_until_ui: false,
            post_power_4e0e: false,
            auto_step: true,
            dhcp: true,
            audio: true,
            mic: true,
            wait_invite_ms: 0,
            power_ma: 1000,
            dial_direct: true,
            usb_old_scheme_first: true,
            ncm_ntb_iphone: true,
            ncm_defer_until_auth: true,
            hub_quirks_minimal: true,
        }
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

fn write_atomic_sync(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

impl CarPlayRuntimeConfig {
    pub fn load_default() -> Self {
        Self::load(Path::new(DEFAULT_CARPLAY_CONF_PATH))
    }

    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse_kv(&text)
    }

    pub fn usb_serial(&self) -> &'static str {
        if self.udid_24 {
            UDID_24_HEX
        } else {
            UDID_40_HEX
        }
    }

    pub fn auto_profile_name(profile: u8) -> &'static str {
        match profile % AUTO_PROFILE_COUNT {
            0 => "P0-carlinkitFull-singleReset-ntbIphone-ncmDefer",
            1 => "P1-singleReset-ntbIphone-fastNcm",
            2 => "P2-ncmDeferPostAuth-ntbIphone-stdReset",
            _ => "P3-ntbIphoneOnly-control",
        }
    }

    /// Derive the protocol knob combination for automatic profile `0..4`, preserving user audio,
    /// mic, DHCP, and power settings.
    pub fn with_auto_profile(&self, profile: u8) -> Self {
        let mut c = self.clone();
        c.auth_first = true;
        c.ungated_identity = true;
        c.transport_only_identity = false;
        c.udid_24 = false;
        c.power_split = false;
        c.auth_setup = false;
        c.force_screen_sync = true;
        c.defer_screen_until_ui = false;
        c.post_power_4e0e = false;
        c.wait_invite_ms = 0;
        c.dial_direct = true;
        match profile % AUTO_PROFILE_COUNT {
            0 => {
                c.usb_old_scheme_first = true;
                c.ncm_ntb_iphone = true;
                c.ncm_defer_until_auth = true;
                c.hub_quirks_minimal = true;
            }
            1 => {
                c.usb_old_scheme_first = true;
                c.ncm_ntb_iphone = true;
                c.ncm_defer_until_auth = false;
                c.hub_quirks_minimal = true;
            }
            2 => {
                c.usb_old_scheme_first = false;
                c.ncm_ntb_iphone = true;
                c.ncm_defer_until_auth = true;
                c.hub_quirks_minimal = false;
            }
            _ => {
                c.usb_old_scheme_first = false;
                c.ncm_ntb_iphone = true;
                c.ncm_defer_until_auth = false;
                c.hub_quirks_minimal = false;
            }
        }
        c
    }

    pub fn parse_kv(text: &str) -> Self {
        let mut cfg = Self::default();
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let k = k.trim();
            let v = v.trim();
            match k {
                "auth_first" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.auth_first = b;
                    }
                }
                "power_split" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.power_split = b;
                    }
                }
                "ungated_identity" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.ungated_identity = b;
                    }
                }
                "transport_only_identity" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.transport_only_identity = b;
                    }
                }
                "udid_24" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.udid_24 = b;
                    }
                }
                "auth_setup" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.auth_setup = b;
                    }
                }
                "force_screen_sync" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.force_screen_sync = b;
                    }
                }
                "defer_screen_until_ui" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.defer_screen_until_ui = b;
                    }
                }
                "post_power_4e0e" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.post_power_4e0e = b;
                    }
                }
                "auto_step" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.auto_step = b;
                    }
                }
                "dhcp" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.dhcp = b;
                    }
                }
                "audio" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.audio = b;
                    }
                }
                "mic" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.mic = b;
                    }
                }
                "wait_invite_ms" => {
                    if let Ok(ms) = v.parse::<u64>() {
                        cfg.wait_invite_ms = ms.min(5000);
                    }
                }
                "power_ma" => {
                    if let Ok(ma) = v.parse::<u16>() {
                        cfg.power_ma = ma.min(2400);
                    }
                }
                "dial_direct" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.dial_direct = b;
                    }
                }
                "usb_old_scheme_first" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.usb_old_scheme_first = b;
                    }
                }
                "ncm_ntb_iphone" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.ncm_ntb_iphone = b;
                    }
                }
                "ncm_defer_until_auth" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.ncm_defer_until_auth = b;
                    }
                }
                "hub_quirks_minimal" => {
                    if let Some(b) = parse_bool(v) {
                        cfg.hub_quirks_minimal = b;
                    }
                }
                _ => {}
            }
        }
        cfg
    }

    pub fn to_kv(&self) -> String {
        format!(
            "# OPi-CP2AA CarPlay runtime configuration\nauth_first={}\npower_split={}\nungated_identity={}\ntransport_only_identity={}\nudid_24={}\nauth_setup={}\nforce_screen_sync={}\ndefer_screen_until_ui={}\npost_power_4e0e={}\nauto_step={}\ndhcp={}\naudio={}\nmic={}\nwait_invite_ms={}\npower_ma={}\ndial_direct={}\nusb_old_scheme_first={}\nncm_ntb_iphone={}\nncm_defer_until_auth={}\nhub_quirks_minimal={}\n",
            self.auth_first,
            self.power_split,
            self.ungated_identity,
            self.transport_only_identity,
            self.udid_24,
            self.auth_setup,
            self.force_screen_sync,
            self.defer_screen_until_ui,
            self.post_power_4e0e,
            self.auto_step,
            self.dhcp,
            self.audio,
            self.mic,
            self.wait_invite_ms,
            self.power_ma,
            self.dial_direct,
            self.usb_old_scheme_first,
            self.ncm_ntb_iphone,
            self.ncm_defer_until_auth,
            self.hub_quirks_minimal
        )
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        write_atomic_sync(path, self.to_kv().as_bytes())
    }

    pub fn apply_patch(&mut self, patch: &serde_json::Value) {
        let Some(obj) = patch.as_object() else {
            return;
        };
        if let Some(b) = obj.get("auth_first").and_then(|v| v.as_bool()) {
            self.auth_first = b;
        }
        if let Some(b) = obj.get("power_split").and_then(|v| v.as_bool()) {
            self.power_split = b;
        }
        if let Some(b) = obj.get("ungated_identity").and_then(|v| v.as_bool()) {
            self.ungated_identity = b;
        }
        if let Some(b) = obj.get("transport_only_identity").and_then(|v| v.as_bool()) {
            self.transport_only_identity = b;
        }
        if let Some(b) = obj.get("udid_24").and_then(|v| v.as_bool()) {
            self.udid_24 = b;
        }
        if let Some(b) = obj.get("auth_setup").and_then(|v| v.as_bool()) {
            self.auth_setup = b;
        }
        if let Some(b) = obj.get("force_screen_sync").and_then(|v| v.as_bool()) {
            self.force_screen_sync = b;
        }
        if let Some(b) = obj.get("defer_screen_until_ui").and_then(|v| v.as_bool()) {
            self.defer_screen_until_ui = b;
        }
        if let Some(b) = obj.get("post_power_4e0e").and_then(|v| v.as_bool()) {
            self.post_power_4e0e = b;
        }
        if let Some(b) = obj.get("auto_step").and_then(|v| v.as_bool()) {
            self.auto_step = b;
        }
        if let Some(b) = obj.get("dhcp").and_then(|v| v.as_bool()) {
            self.dhcp = b;
        }
        if let Some(b) = obj.get("audio").and_then(|v| v.as_bool()) {
            self.audio = b;
        }
        if let Some(b) = obj.get("mic").and_then(|v| v.as_bool()) {
            self.mic = b;
        }
        if let Some(n) = obj.get("wait_invite_ms").and_then(|v| v.as_u64()) {
            self.wait_invite_ms = n.min(5000);
        }
        if let Some(n) = obj.get("power_ma").and_then(|v| v.as_u64()) {
            self.power_ma = (n.min(2400)) as u16;
        }
        if let Some(b) = obj.get("dial_direct").and_then(|v| v.as_bool()) {
            self.dial_direct = b;
        }
        if let Some(b) = obj.get("usb_old_scheme_first").and_then(|v| v.as_bool()) {
            self.usb_old_scheme_first = b;
        }
        if let Some(b) = obj.get("ncm_ntb_iphone").and_then(|v| v.as_bool()) {
            self.ncm_ntb_iphone = b;
        }
        if let Some(b) = obj.get("ncm_defer_until_auth").and_then(|v| v.as_bool()) {
            self.ncm_defer_until_auth = b;
        }
        if let Some(b) = obj.get("hub_quirks_minimal").and_then(|v| v.as_bool()) {
            self.hub_quirks_minimal = b;
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "auth_first={} power_split={} ungated_id={} transport_only={} udid_24={} auth_setup={} screen_sync={} defer_ui={} post_4e0e={} auto_step={} dhcp={} audio={} mic={} wait_invite_ms={} power_ma={} dial_direct={} old_scheme_first={} ncm_ntb_iphone={} ncm_defer={} hub_quirks_min={}",
            self.auth_first,
            self.power_split,
            self.ungated_identity,
            self.transport_only_identity,
            self.udid_24,
            self.auth_setup,
            self.force_screen_sync,
            self.defer_screen_until_ui,
            self.post_power_4e0e,
            self.auto_step,
            self.dhcp,
            self.audio,
            self.mic,
            self.wait_invite_ms,
            self.power_ma,
            self.dial_direct,
            self.usb_old_scheme_first,
            self.ncm_ntb_iphone,
            self.ncm_defer_until_auth,
            self.hub_quirks_minimal
        )
    }
}

/// Persistent state for automatic CarPlay protocol stepping across `<12 s` car power-cut loops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoStepState {
    pub profile: u8,
    pub in_flight: bool,
    pub locked: bool,
}

impl AutoStepState {
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut schema = 0u32;
        let mut st = Self::default();
        for raw in text.lines() {
            let Some((k, v)) = raw.trim().split_once('=') else {
                continue;
            };
            match k.trim() {
                "schema" => {
                    if let Ok(s) = v.trim().parse::<u32>() {
                        schema = s;
                    }
                }
                "profile" => {
                    if let Ok(p) = v.trim().parse::<u8>() {
                        st.profile = p % AUTO_PROFILE_COUNT;
                    }
                }
                "in_flight" => {
                    if let Some(b) = parse_bool(v) {
                        st.in_flight = b;
                    }
                }
                "locked" => {
                    if let Some(b) = parse_bool(v) {
                        st.locked = b;
                    }
                }
                _ => {}
            }
        }
        if schema != AUTO_STEP_SCHEMA {
            let fresh = Self::default();
            let _ = fresh.save(path);
            return fresh;
        }
        st
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = format!(
            "schema={}\nprofile={}\nin_flight={}\nlocked={}\n",
            AUTO_STEP_SCHEMA,
            self.profile % AUTO_PROFILE_COUNT,
            u8::from(self.in_flight),
            u8::from(self.locked)
        );
        write_atomic_sync(path, text.as_bytes())
    }

    /// Called at the start of `BringUp::run` BEFORE `CreateGadget`:
    /// - If the previous CarPlay session enumerated `0789:0104` (`in_flight == true`) and died
    ///   before `12 s` (`locked == false`), advances `profile = (profile + 1) % 4` and persists.
    /// - Desk / Wi-Fi restarts never set `in_flight`, so they never advance `profile`.
    pub fn prepare_for_bringup(path: &Path) -> Self {
        let mut st = Self::load(path);
        if st.in_flight && !st.locked {
            st.profile = (st.profile + 1) % AUTO_PROFILE_COUNT;
            st.in_flight = false;
            let _ = st.save(path);
        }
        st
    }

    /// Called immediately when `0789:0104` enumerates in USB Host mode (`t_enum + 0 ms`), `fsync`ing
    /// `in_flight=1` well before any ~5 s cutoff can cut VBUS power.
    pub fn mark_car_enumerated(&mut self, path: &Path) {
        if !self.locked {
            self.in_flight = true;
            let _ = self.save(path);
        }
    }

    /// Called once a CarPlay session stays alive `>= 12 s` after `0789:0104` enumeration,
    /// permanently locking onto the winning profile.
    pub fn mark_locked(path: &Path, profile: u8) -> Self {
        let st = Self {
            profile: profile % AUTO_PROFILE_COUNT,
            in_flight: false,
            locked: true,
        };
        let _ = st.save(path);
        st
    }

    pub fn reset(path: &Path) -> Self {
        let st = Self::default();
        let _ = st.save(path);
        st
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_patch() {
        let mut c = CarPlayRuntimeConfig::parse_kv(
            "auth_first=false\npower_split=true\nungated_identity=false\ntransport_only_identity=true\nudid_24=true\nauth_setup=true\nforce_screen_sync=true\nauto_step=false\ndhcp=on\naudio=false\nmic=off\nwait_invite_ms=900\npower_ma=500\nusb_old_scheme_first=false\nncm_ntb_iphone=false\nncm_defer_until_auth=false\nhub_quirks_minimal=false\n",
        );
        assert!(!c.auth_first);
        assert!(c.power_split);
        assert!(!c.ungated_identity);
        assert!(c.transport_only_identity);
        assert!(c.udid_24);
        assert_eq!(c.usb_serial(), UDID_24_HEX);
        assert!(c.auth_setup);
        assert!(c.force_screen_sync);
        assert!(!c.auto_step);
        assert!(c.dhcp);
        assert!(!c.audio);
        assert!(!c.mic);
        assert_eq!(c.wait_invite_ms, 900);
        assert_eq!(c.power_ma, 500);
        assert!(c.dial_direct);
        assert!(!c.usb_old_scheme_first);
        assert!(!c.ncm_ntb_iphone);
        assert!(!c.ncm_defer_until_auth);
        assert!(!c.hub_quirks_minimal);

        c.apply_patch(&serde_json::json!({
            "auth_first": true,
            "power_split": false,
            "ungated_identity": true,
            "transport_only_identity": false,
            "udid_24": false,
            "auth_setup": false,
            "force_screen_sync": false,
            "auto_step": true,
            "audio": true,
            "mic": true,
            "power_ma": 1000,
            "usb_old_scheme_first": true,
            "ncm_ntb_iphone": true,
            "ncm_defer_until_auth": true,
            "hub_quirks_minimal": true
        }));
        assert_eq!(c.usb_serial(), UDID_40_HEX);
        assert!(!c.auth_setup);
        assert!(c.usb_old_scheme_first);
        assert!(c.ncm_ntb_iphone);
        assert!(c.ncm_defer_until_auth);
        assert!(c.hub_quirks_minimal);
        let parsed = CarPlayRuntimeConfig::parse_kv(&c.to_kv());
        assert_eq!(parsed, c);
        assert!(parsed.summary().contains("old_scheme_first=true"));
        assert!(parsed.summary().contains("ncm_ntb_iphone=true"));
        assert!(parsed.summary().contains("ncm_defer=true"));
        assert!(parsed.summary().contains("hub_quirks_min=true"));
    }

    #[test]
    fn auto_profiles_cover_four_stage3_experiment_arms() {
        let base = CarPlayRuntimeConfig::default();
        assert!(base.usb_old_scheme_first);
        assert!(base.ncm_ntb_iphone);
        assert!(base.ncm_defer_until_auth);
        assert!(base.hub_quirks_minimal);
        assert!(!base.auth_setup);
        assert!(!base.post_power_4e0e);

        let p0 = base.with_auto_profile(0);
        assert_eq!(
            CarPlayRuntimeConfig::auto_profile_name(0),
            "P0-carlinkitFull-singleReset-ntbIphone-ncmDefer"
        );
        assert!(
            (
                p0.usb_old_scheme_first,
                p0.ncm_ntb_iphone,
                p0.ncm_defer_until_auth,
                p0.hub_quirks_minimal
            ) == (true, true, true, true)
        );

        let p1 = base.with_auto_profile(1);
        assert_eq!(
            CarPlayRuntimeConfig::auto_profile_name(1),
            "P1-singleReset-ntbIphone-fastNcm"
        );
        assert!(
            (
                p1.usb_old_scheme_first,
                p1.ncm_ntb_iphone,
                p1.ncm_defer_until_auth,
                p1.hub_quirks_minimal
            ) == (true, true, false, true)
        );

        let p2 = base.with_auto_profile(2);
        assert_eq!(
            CarPlayRuntimeConfig::auto_profile_name(2),
            "P2-ncmDeferPostAuth-ntbIphone-stdReset"
        );
        assert!(
            (
                p2.usb_old_scheme_first,
                p2.ncm_ntb_iphone,
                p2.ncm_defer_until_auth,
                p2.hub_quirks_minimal
            ) == (false, true, true, false)
        );

        let p3 = base.with_auto_profile(3);
        assert_eq!(
            CarPlayRuntimeConfig::auto_profile_name(3),
            "P3-ntbIphoneOnly-control"
        );
        assert!(
            (
                p3.usb_old_scheme_first,
                p3.ncm_ntb_iphone,
                p3.ncm_defer_until_auth,
                p3.hub_quirks_minimal
            ) == (false, true, false, false)
        );

        for p in [p0, p1, p2, p3] {
            assert!(p.auth_first);
            assert!(p.ungated_identity);
            assert!(!p.transport_only_identity);
            assert!(!p.udid_24);
            assert!(!p.power_split);
            assert!(!p.auth_setup);
            assert!(p.force_screen_sync);
            assert!(!p.defer_screen_until_ui);
            assert!(!p.post_power_4e0e);
            assert_eq!(p.wait_invite_ms, 0);
            assert!(p.dial_direct);
        }
    }

    #[test]
    fn auto_step_advances_only_on_aborted_car_sessions_and_locks_on_success() {
        let dir = std::env::temp_dir().join(format!("cp2aa-autostep-{}", std::process::id()));
        let path = dir.join("carplay-auto.state");
        let _ = std::fs::remove_dir_all(&dir);

        // Desk reboots (car never enumerated -> in_flight=0) never advance profile 0.
        let s0 = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(
            s0,
            AutoStepState {
                profile: 0,
                in_flight: false,
                locked: false
            }
        );
        let s0_again = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(s0_again.profile, 0);

        // Attempt 1 in car enumerates, then loses power <12s -> next boot steps to profile 1.
        let mut s = s0_again;
        s.mark_car_enumerated(&path);
        let s1 = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(
            s1,
            AutoStepState {
                profile: 1,
                in_flight: false,
                locked: false
            }
        );

        // Attempt 2 in car enumerates, loses power <12s -> next boot steps to profile 2.
        let mut s = s1;
        s.mark_car_enumerated(&path);
        let s2 = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(s2.profile, 2);

        // Attempt 3 in car enumerates, loses power <12s -> next boot steps to profile 3.
        let mut s = s2;
        s.mark_car_enumerated(&path);
        let s3 = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(s3.profile, 3);

        // Attempt 4 wraps cleanly back to profile 0!
        let mut s = s3;
        s.mark_car_enumerated(&path);
        let s_wrap = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(s_wrap.profile, 0);

        // Surviving >=12s -> locks permanently onto winning profile even across future reboots!
        let mut s = s3;
        s.mark_car_enumerated(&path);
        let locked = AutoStepState::mark_locked(&path, s.profile);
        assert!(locked.locked);
        assert_eq!(locked.profile, 3);
        let next_boot = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(
            next_boot,
            AutoStepState {
                profile: 3,
                in_flight: false,
                locked: true
            }
        );

        // Stale v0.5.5 state (schema=55) resets cleanly to profile 0 under schema=56!
        std::fs::write(&path, "schema=55\nprofile=2\nin_flight=1\nlocked=1\n").unwrap();
        let migrated = AutoStepState::prepare_for_bringup(&path);
        assert_eq!(
            migrated,
            AutoStepState {
                profile: 0,
                in_flight: false,
                locked: false
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
