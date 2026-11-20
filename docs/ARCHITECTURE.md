# OPi-CP2AA — Architecture (`v0.8.1`)

Orange Pi Zero 2 (Allwinner H616) appliance that impersonates an **iPhone over wired CarPlay** toward a
2019 MG3 head unit (`Desay SV AS22`, USB0 Type-C OTG), acts as a **Wired & Wireless Android Auto head-unit sink**
toward an Android phone, pulls cellular internet over **Bluetooth Tethering (`bnep0`)** (or optional **Wi-Fi Hotspot Client**),
projects a **Thai + English `800×480` Standby HUD**, and runs a **Built-in YouTube engine** with **zero companion phone app**.

```
                        ┌── Wired USB-A (AOA2) / BT HFP_HF+RFCOMM + Wi-Fi :5288 ▶ [aa-sink] ────┐
  Android Phone ────────┤                                                                       ▼
  (Zero App Needed)     └── BT PAN Tethering (bnep0) / Hotspot ──▶ [daemon::youtube] ──▶ [bridge-core] ──▶ [carplay-target] ──▶ MG3 AS22
                                                                   (yt-dlp+deno+ffmpeg)         ▲  touch/NightMode/Keys  ◀───────────┘
                        cp2aa-daemon (tokio) ── axum Web Remote :80 ── Thai/EN 800×480 HUD ────┘
  ────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  OS layer: wlan0 AP (2.4G ch6 / 5G ch149|36) OR STA hotspot (cp2aa-wifi-mode) | bluetoothd (bredr 0x240420) | systemd-resolved | overlayroot RO
```

## 1. Process & Failure-Domain Isolation

| Layer | Owner | Survives daemon crash? |
|---|---|---|
| `wlan0` AP / Hotspot Client (`cp2aa-wifi-ap.service`, `cp2aa-wifi-mode`, `cp2aa-wifi-band`) | systemd / netd | **yes** |
| Bluetooth (`cp2aa-bt-init.service` `After=bluetooth.service aw859a-bluetooth.service` -> `0x240420`/`bredr` + `rfcomm`/`bnep`) | systemd | **yes** (`hci0` unblocked, `JustWorks`) |
| `bnep0` PAN DHCP + `systemd-resolved` (`25-bnep.network`, `10-cp2aa.conf`, `/etc/nsswitch.conf` `hosts: files dns`) | systemd-networkd / resolved | **yes** |
| `sshd` (`IPQoS 0x00`) & `dev` gadget (`cp2aa-usb-mode.service`) | systemd | **yes** |
| `carplay` gadget, role switch, iAP2, AirPlay, `aa-sink`, `youtube` (`yt-dlp`+`deno`+`ffmpeg`), HUD, Web UI | `cp2aa-daemon.service` | restarted by systemd (`Restart=always`, `TimeoutStopSec=5`) |

In `dev` mode (`/boot/cp2aa-mode.txt` = `dev`), `/sys/kernel/config/usb_gadget/cp2aa-dev` binds cleanly and the
daemon leaves USB0 untouched while serving the Web UI on `192.168.66.1`.

## 2. USB0 on the H616: Gadget -> Host Role Switch & `SoftUsbReset` Recovery

* `musb-hdrc` (`drivers/usb/musb/sunxi.c`) drives USB0 peripheral mode; `ehci0`/`ohci0` (`5101000.usb`/`5101400.usb`) drive host mode via `phy-sun4i-usb`.
* Writes `"host"` to `musb-hdrc.4.auto/mode` **while the gadget is still bound** (`SUNXI_MUSB_FL_ENABLED == 1`), triggers PHY reroute cleanly before UDC unbind, then checks `/sys/class/extcon/extcon0/state` (`USB-HOST=1`).
* `usbcore.quirks` applies `0789:0104:ak,8086:9999:ak` alongside `old_scheme_first=Y` for single-reset `0424:4501` + `0789:0104` enumeration.
* **Warm `SoftUsbReset` Recovery (`role.rs` / `bringup.rs`):** Zero overhead (`0 ms`) on clean cold boot (`role::needs_host_recovery` skips idle `b_peripheral`/`b_idle` and only fires on `USB-HOST=1`, `/sys/bus/usb/devices/1-1`, or `a_*`/`host` mode); when restarting over lingering host state, cleanly detaches `usb1-port1`, triggers `phy_set_mode(DEVICE)` while UDC is briefly bound, drops `SOFTCONN=0` Hi-Z across a `1500 ms` `stop`-cancellable dwell so `0424:4501` FlexConnect resets back to `AS22`, then re-binds cleanly.

## 3. CarPlay Network Isolation & Internet Routing (`bnep0` vs `wlan0` vs `cpncm0`)

* `cpncm0` (`cdc_ncm` on `5101000.usb`, `172.20.10.1/24` + IPv6 link-local) stays pinned strictly to **policy routing table 100 (`cp2aa-carplay`)** with **no default route**, and `/etc/avahi/avahi-daemon.conf` locks `allow-interfaces=wlan0,br-dev`.
* **`bnep0` Bluetooth Tethering (`25-bnep.network`):** `RouteMetric=200` DHCPv4 + IPv6AcceptRA DNS/routes so the board reaches YouTube over the phone's cellular connection simultaneously while `wlan0` stays in **AP mode (`192.168.50.1/24`)** for Wireless Android Auto & Web UI!
* **Optional Wi-Fi Hotspot Client Mode (`cp2aa-wifi-mode`):** When switched via `set-hotspot <ssid> [psk]`, stops `hostapd`/`dnsmasq`, starts `wpa_supplicant` + `05-wlan0-sta.network` (`RouteMetric=100`), giving Wi-Fi internet priority over `bnep0` until reverted cleanly via `set-ap`.
* **`systemd-resolved` (`10-cp2aa.conf`) & `/etc/nsswitch.conf`:** `DNSStubListener=no`, fallback DNS `1.1.1.1 8.8.8.8 2606:4700:4700::1111`, `/etc/resolv.conf` -> `/run/systemd/resolve/resolv.conf`, and `hosts:          files dns` (removing missing `mymachines`/`myhostname` entries so offline DNS fails cleanly with `EAI_AGAIN` instead of `[Errno 16] Device or resource busy`).

## 4. Wireless Android Auto (`BT HFP_HF + RFCOMM`) + Independent `BT PAN` Tethering

* **Classic Car BT & `HFP_HF` SLC (`main.conf` + `aa-sink::bt_wireless`):** `Class = 0x240420` (`AUDIO_VIDEO_CAR_AUDIO`), `ControllerMode = bredr`, `Agent1` (`JustWorks`, proactively setting `Trusted = true`), Car Hands-Free **`HFP_HF_UUID` (`0x111E`, `HfpHfClient` AT SLC `AT+BRSF`/`CIND`/`CMER`)**, and `Profile1` SPP (`4de17a00-52cb-11e6-bdf4-0800200c9a66` with `PublicBrowseRoot` `0x0005`/`0x1002`) handing live `hostapd-wlan0.conf` credentials straight into `:5288`. Only dials `ConnectProfile(HFP_HF_UUID)` with `12 s` timeouts & backoff (never `ConnectProfile(AA_WIRELESS_UUID)`), and skips offline paging whenever `aa_busy` / `hfp_active`.
* **Gated `BT PAN NAP` Loop:** Checks `/sys/class/net/bnep0` (`operstate`/`carrier`) every `5 s` and calls `org.bluez.Network1.Connect("nap")` (`00001116-0000-1000-8000-00805f9b34fb`, `12 s` timeout) **strictly on `Connected=true && has_nap` devices** (`3 s` settle + `15s -> 30s -> 60s` backoff).

## 5. Native Car-Icon AA <-> YouTube UX & `VideoSource` Arbitration

* **2-Way Video Producer (`bridge-core::ring::VideoSource`):** Isolates **`TestPattern`** (Standby/YouTube HUD + Browse + Overlay), **`AndroidAuto`** (`aa-sink`), and **`Youtube`** (`cp2aa-daemon::youtube`) via atomic `set_active_source()` + `max_unacked: Some(4)`.
* **Exiting AA (`VIDEO_FOCUS_NATIVE`, ZERO hot-corner gestures):** `carplay.rs` forwards **100%** of touches during `aa_streaming` straight to `aa-sink`. When the user taps Android Auto's native **Car / Exit** icon, `session.rs` replies `VIDEO_FOCUS_NATIVE` (`exited_to_native = true`, `state = "native_paused"`), switches `VideoRing` to `TestPattern`, keeps the AA TLS session alive, and calls `hud_h.open_youtube()`.
* **Returning to AA (`[ ◀ Android Auto ]` Translucent Bubble):** Whenever `aa.is_session_connected()` is `true`, `hud.rs` blends an alpha-`0.82` translucent pill onto Home, YouTube Browse, Keyboard, and the `5 s` Player Overlay; tapping it stops YouTube and emits `AaInputCmd::SetVideoFocus { projected: true }`.
* **Built-in YouTube Engine (`crates/cp2aa-daemon/src/youtube.rs`):**
  * **Search, Offline Fast-Fail & Thumbnails:** Pre-flight `detect_network_route` fails fast offline (`No internet — turn on Bluetooth Tethering on phone`); online, queries `curl` InnerTube `youtubei/v1/search` (logs `warn` before `yt-dlp --js-runtimes deno --flat-playlist -J` fallback using `/usr/local/bin/deno`) + `zune_jpeg` decode/resize (`144×81` RGB).
  * **Zero-Copy vs 480p Transcode:** Prefers `format_id == "18"` (`-c:v copy` `360p` Baseline MP4) on `bnep0` / `Auto` / `Smooth360p`, or `libx264 -preset ultrafast -tune zerolatency -profile:v baseline -bf 0 -g 50` on `Sharp480p`.
  * **FLV/AVCC Pipeline & Audio Muting:** Single `ffmpeg` spawns `-f flv pipe:1` + `-f s16le -ar 48000 -ac 2 unix:/run/cp2aa/yt_audio_<pid>.sock`. Pure-Rust FLV demuxer prepends cached `SPS/PPS` before IDRs. Wait-for-IDR switch before `set_active_source(Youtube)` prevents broken P-frames on `5s` overlay <-> fullscreen transitions, while `PauseMediaAudio` + `SetYoutubeAudioActive(true)` suppresses AA phone music during YouTube playback.
* **Thai + English HUD (`hud.rs`):** `Roboto` + `NotoSansThai` (`OFL-1.1`) glyph-by-glyph fallback (preserving `0` advance for Thai combining marks), OpenH264 `CameraVideoRealTime` (`0` warnings), minute-precision uptime + `HudRenderSig` dirty gating.

## 6. Storage, Power-Cut Safety & Wear-Safe Bounded Logging

* `overlayroot=tmpfs` (`busybox` + `overlay.ko` in `/boot/uInitrd`) + `/boot` mounted `defaults,ro 0 0` (`armbian-{firstrun,firstrun-config,hardware-optimize}` disabled & masked).
* `/data` (`256 MiB` newly formatted, journaled ext4, `noatime,commit=1,data=journal`) holds `/data/bin/yt-dlp`, `/data/youtube`, `/data/config.json`, `/data/wifi.conf`, `/data/aa/headunit.{crt,key}`, `/data/bluetooth`, OTA backups, and bounded `<= 16.2 MiB` logs.

## 7. Repository & Crate Map

| Path / Crate | Purpose |
|---|---|
| `carplay-target` | USB0 gadget (`05ac:12a8`), MUSB role switch + `SoftUsbReset`, NCM/DHCP (`table 100`), iAP2, AirPlay RTSP, `usbmon` |
| `bridge-core` | Zero-copy Annex-B->AVCC, `Condvar` `VideoRing` (`TestPattern`/`AndroidAuto`/`Youtube`), `AudioRing`, HID touch/keys |
| `aa-sink` | USB-A AOA2 + BlueZ RFCOMM Wireless AA + BT PAN `NAP` (`bnep0`) + `VIDEO_FOCUS_NATIVE` pause/resume + TLS/GAL `1.7` |
| `cp2aa-daemon` | Orchestrator, built-in `youtube` (`yt-dlp`+`deno`+`ffmpeg` FLV), Thai/EN `800×480` HUD (`hud.rs`), Web Remote `:80`, OTA |
| `os-image` | Armbian `6.12.58` H616 ROM builder (`3072 MiB`, `busybox` `overlayroot`, `/boot ro`, `yt-dlp`, `deno`, `ffmpeg`, `nsswitch` `files dns`, `systemd-resolved`) |
