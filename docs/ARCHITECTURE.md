# OPi-CP2AA — Architecture (`v0.7.0`)

Orange Pi Zero 2 (Allwinner H616) appliance that impersonates an **iPhone over wired CarPlay** toward a
2019 MG3 head unit (`Desay SV AS22`, USB0 Type-C OTG), acts as a **Wired & Wireless Android Auto head-unit sink**
toward an Android phone, projects an interactive **800×480 Standby HUD** when idle, and receives **Direct Cast**
video/audio (`0xC2AA`) from the **Android Companion APK**.

```
                       ┌── Wired USB-A (AOA2) / BT RFCOMM + Wi-Fi :5288 ──▶ [aa-sink] ────┐
 Android Phone ────────┤                                                                  ▼
   (Dual Wi-Fi+Cell)   └── Mode 1/2 Companion (0xC2AA TCP :5290) ────▶ [daemon::cast] ─▶ [bridge-core] ─▶ [carplay-target] ─▶ MG3 AS22
                               ▲  touch/media controls ◀──────────────────────────────────┘  ▲  touch/NightMode/Keys  ◀─────────┘
                      cp2aa-daemon (tokio) ── axum Web UI :80 (/api/companion.apk) ── Standby 800×480 HUD ── OTA upload
 ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
 OS layer: hostapd (2.4G ch6 / 5G ch149|36) + dnsmasq on wlan0 192.168.50.1/24 | bluetoothd (RFCOMM/HFP) | overlayroot RO rootfs
```

## 1. Process & Failure-Domain Isolation

| Layer | Owner | Survives daemon crash? |
|---|---|---|
| `wlan0` AP (`cp2aa-wifi-ap.service` -> `hostapd@wlan0` + `dnsmasq-wlan0`) | systemd | **yes** (`cp2aa-wifi-band` switches band cleanly) |
| Bluetooth (`cp2aa-bt-init.service` -> `bluetoothd --noplugin=sap,vcp,mcp,bap`) | systemd | **yes** (`hci0` unblocked, `rfcomm` loaded, `JustWorks`) |
| `sshd` (`IPQoS 0x00`) | systemd | **yes** |
| `dev` gadget (`cp2aa-usb-mode.service` + on-demand `ttyGS0` / `br-dev` DHCP) | systemd oneshot | **yes** (starts only in `dev` mode) |
| `carplay` gadget, role switch, iAP2, AirPlay, AA sink, BT RFCOMM profile, `:5290` Cast, HUD, Web UI | `cp2aa-daemon.service` | restarted by systemd (`Restart=always`) |

In `dev` mode (`/boot/cp2aa-mode.txt` = `dev`), `/sys/kernel/config/usb_gadget/cp2aa-dev` binds cleanly and the
daemon leaves USB0 untouched while serving the Web UI on `192.168.66.1`. In `carplay` mode, `serial-getty@ttyGS0`
and `dnsmasq-cp2aa@br-dev` stay stopped so boot completes without 90 s systemd device timeouts.

## 2. USB0 on the H616: Gadget -> Host Role Switch

### Kernel Pieces
* `musb-hdrc` (`drivers/usb/musb/sunxi.c`) drives USB0 peripheral mode, and `ehci0`/`ohci0`
  (`5101000.usb` / `5101400.usb`) drive host mode via `phy-sun4i-usb`.
* Because the Orange Pi Zero 2 Type-C port has **no CC/ID wired**, software writes `"host"` to
  `musb-hdrc.4.auto/mode` **while the gadget is still bound** (`SUNXI_MUSB_FL_ENABLED == 1`), triggering the
  PHY reroute cleanly before UDC unbind, then verifying `/sys/class/extcon/extcon0/state` (`USB-HOST=1`).
* `usbcore.quirks` applies `0789:0104:ak,8086:9999:ak` alongside `old_scheme_first=Y` so Microchip
  FlexConnect SmartHub (`0424:4501`) and Desay SV `AS22` (`0789:0104`) enumerate with single-reset timing.
* VBUS: powered by the car's 5 V VBUS (`usb0_vbus-supply` disabled).

## 3. CarPlay Network Isolation

After enumeration, `80-cp2aa-carplay-ncm.rules` matches `cdc_ncm` on `5101000.usb` (`cpncm0`).
`carplay-target::netif` & `dhcp`:

* keeps `cpncm0` `DOWN` until post-auth iAP2 readiness (`NCM` `rx_max=12288, tx_max=15224`),
* configures IPv6 link-local (`fe80::/64`, `accept_ra=0`) + isolated `172.20.10.1/24` `AF_PACKET` DHCPv4
  server (`172.20.10.2` leased to `AS22`),
* pins `cpncm0` strictly to **policy routing table 100 (`cp2aa-carplay`)** with **no default route**, leaving
  `wlan0` (`192.168.50.1/24` in `main`), Wireless AA (`:5288`), Direct Cast (`:5290`), and SSH/Web UI uninterrupted.

## 4. iAP2, AirPlay / CarPlay & Interactive HID

* **iAP2 Control Session v2:** Peer `SYN+ACK` limit clamping (`max_outstanding=5, max_packet_len=4086` for `AS22`),
  Apple MFi AIS sequence (`0xAA00..0xAA05` 20 B / 32 B -> `0x1D00..0x1D02` -> `0xAE01`), verified 20+ min continuously on MG3.
* **AirPlay RTSP (`:5000`):** Plaintext/AES-128-CTR zero-key (`et=1`), `Take(1)` / `Untake(2)+requestUI` / `Borrow` /
  `10 s` `forceKeyFrame` lifecycle, `48 kHz` stereo `S16BE` audio + dynamic `24 kHz` mono `speechRecognition` car mic -> `CH_MIC`,
  and dynamic USB HID parser for `TouchScreen`, `NightMode`, and Consumer (`0x0C`) / Telephony (`0x0B`) buttons.

## 5. Wireless Android Auto (`BT RFCOMM` + `2.4 GHz / 5 GHz` AP)

* **Bluetooth Bootstrap (`aa-sink::bt_wireless`, `cp2aa-bt-init`):**
  * Registers BlueZ `org.bluez.Agent1` (`NoInputNoOutput` JustWorks auto-accept + trust), configures `Adapter1`
    (`Powered`, `Discoverable`, `Pairable`, `Alias="OPi-CP2AA"`), and exposes `org.bluez.Profile1` for **Android Auto
    Wireless (`4de17a00-52cb-11e6-bdf4-0800200c9a66`)** and **HFP AG (`0000111f-0000-1000-8000-00805f9b34fb`)**.
  * Speaks `[len:u16 BE][msg_id:u16 BE][protobuf]` (`WifiStartRequest`, `WifiInfoRequest`, `WifiInfoResponse`
    reading live `/run/cp2aa/hostapd-wlan0.conf` + `/sys/class/net/wlan0/address`, `WifiConnectStatus`, `WifiStartResponse`),
    then hands straight into `aa-sink`'s TCP `:5288` listener. Proactively triggers `ConnectProfile` on paired phones when idle.
* **Dual-Band AP Switcher (`cp2aa-wifi-band`):**
  * Single-radio `UWE5622` (`fw_capa=0x120f7f`, `SPRDWL_CAPA_5G=1`) supports non-DFS 5 GHz **UNII-3 (`ch 149`)** and
    **UNII-1 (`ch 36`)** under `country_code=TH` (`DFS_MASTER` omitted).
  * `cp2aa-wifi-band set 2.4g | 5g [149|36]` updates `/data/wifi.conf`, applies `/usr/local/sbin/cp2aa-wifi-ap-pre`,
    and restarts `hostapd@wlan0.service` (callable from HUD Diagnostics, Web UI `POST /api/wifi/band`, or SSH).

## 6. Direct Cast (`0xC2AA`), Video Arbitration & Standby `800×480` HUD

* **3-Way `VideoSource` Arbitration (`bridge-core::ring::VideoSource`):**
  * `VideoSource` isolates frames across **`TestPattern`** (Standby HUD), **`AndroidAuto`** (`aa-sink`), and **`DirectCast`**
    (`cp2aa-daemon::cast` TCP `0.0.0.0:5290`). Pushing from a new active producer atomically flushes stale frames and waits
    on `Condvar` (`VideoRing::wait_pop`) with `max_unacked: Some(4)`.
  * When `DirectCast` finishes or disconnects, `cast.rs` cleanly restores `VideoSource::AndroidAuto` (requesting a fresh IDR)
    if AA is streaming, or returns to `VideoSource::TestPattern` (Standby HUD).
* **Direct Cast Wire Framing (`0xC2AA` on `:5290`):**
  * Fixed 16-byte Big-Endian header: `magic: u16 (0xC2AA)`, `kind: u8` (`0x01` JSON metadata/state, `0x02` H.264 `bframes=0`
    Annex-B/AVCC with cached SPS/PPS prepended before IDRs, `0x03` `48 kHz` stereo `s16le` PCM -> `AudioRing`, `0x04` keepalive,
    `0x10` reverse JSON controls), `flags: u8` (`bit0=is_idr`, `bit1=is_codec_config`), `pts_us: u64`, `payload_len: u32 <= 2_097_152`.
  * While `cast.is_streaming()`, MG3 `Touch` (normalized `0.0..=1.0`) and `MediaKey` (`PlayPause`/`Play`/`Pause`/`Stop`)
    events route directly to `:5290` (`kind = 0x10`) instead of Android Auto.
* **Android Companion (`android-companion/`, `com.opicp2aa.companion`):**
  * **Dual-Network (`DualNetworkManager`):** Binds board TCP `:5290` to `TRANSPORT_WIFI` (`192.168.50.1`) while pinning
    YouTube/media downloads to `TRANSPORT_CELLULAR` (falling back cleanly if cellular is absent), keeping 4G/5G online while
    connected to the board AP.
  * **Mode 1 (`ExoPlayerCastPipeline`):** `Media3 ExoPlayer` -> Surface-to-Surface hardware `MediaCodec` H.264 Baseline
    (`KEY_MAX_B_FRAMES = 0`) + `TeeAudioProcessor` (`48 kHz` stereo `s16le`) inside a foreground service + wakelock so playback
    continues with the phone screen **OFF/locked**.
  * **Mode 2 (`MirrorCastPipeline`):** `MediaProjection` + `AudioPlaybackCapture` + `#000000` `BlackoutActivity` +
    `Cp2aaAccessibilityService` (`dispatchGesture`) for mirrored apps with touchscreen pass-back.
* **Standby `800×480` HUD (`cp2aa-daemon::hud`):**
  * Pauses pushing whenever `aa.is_streaming() || cast.is_streaming()`, shows `2.4G`/`5G` + `BT` status in the header, and exposes
    **`Wi-Fi Band (2.4G / 5G)`** inside the **System Diagnostics** screen alongside QR switching, Wireless connect, Display Preset,
    Diagnostic Snapshot, and 2-tap Restart Bridge.

## 7. Storage, Power-Cut Safety & Wear-Safe Bounded Logging

* `overlayroot=tmpfs` keeps `/` read-only; `/boot` (FAT) stays read-only outside explicit exports (`cp2aa-ctl` / Web UI).
* `/data` (`64 MiB` ext4, `noatime,commit=1,data=journal`) holds `/data/config.json`, `/data/carplay.conf`, `/data/wifi.conf`,
  `/data/aa/headunit.{crt,key}`, `/data/ota/cp2aa-daemon{.prev}`, and bounded `2+2 MiB` logs (`<= 16.2 MiB` total:
  `CP2AA-DAEMON.log`, `CP2AA-CARPLAY.log`, `CP2AA-USB.log`, `CP2AA-USBMON.log`, `CP2AA-DIAG.txt` with H616 thermals).

## 8. Repository & Crate Map

| Path / Crate | Purpose |
|---|---|
| `carplay-target` | USB0 gadget (`05ac:12a8`), MUSB role switch, NCM/DHCP, full-duplex iAP2, mDNS/RTSP/AirPlay, `usbmon` + diagnostics |
| `bridge-core` | Zero-copy Annex-B->AVCC, `Condvar` 3-source `VideoRing` (`TestPattern`/`AndroidAuto`/`DirectCast`), `AudioRing`, HID touch/keys |
| `aa-sink` | USB-A AOA2 + BlueZ RFCOMM/HFP Wireless AA bootstrap + TCP `:5288`/`:5277` + TLS 1.2 + GAL `1.7` |
| `cp2aa-daemon` | Orchestrator, `0xC2AA` `:5290` Direct Cast server (`cast.rs`), `800×480` Standby HUD (`hud.rs`), Web UI `:80` (`/api/companion.apk`), OTA |
| `android-companion` | Clean-room Apache-2.0/MIT Android app (`com.opicp2aa.companion`) for Dual-Network Pocket YouTube Cast & Mirror+Blackout |
| `os-image` | Armbian `6.12.58` H616 ROM builder (bakes `cp2aa-daemon`, `cp2aa-wifi-band`, `cp2aa-bt-init`, and `cp2aa-companion.apk`) |
