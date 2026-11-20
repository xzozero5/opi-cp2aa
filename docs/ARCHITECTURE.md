# OPi-CP2AA — Architecture (`v0.8.5`)

Orange Pi Zero 2 (Allwinner H616) appliance that impersonates an **iPhone over wired CarPlay** toward a
2019 MG3 head unit (`Desay SV AS22`, USB0 Type-C OTG), acts as a **Wired & Wireless Android Auto head-unit sink**
toward an Android phone, pulls cellular internet over **Dual-Direction Bluetooth Tethering (`br-pan` / `bnep0`)** (or optional **Wi-Fi Hotspot Client**),
projects a **Thai + English `800×480` Standby HUD**, and runs a **Built-in YouTube engine** with **zero companion phone app**.

```
                        ┌── Wired USB-A (AOA2) / BT HFP+RFCOMM + 5GHz :5288 ▶ [aa-sink] ────┐
  Android Phone ────────┤                                                                       ▼
  (Zero App Needed)     └── Dual BT PAN (br-pan / bnep0) / Hotspot ──▶ [daemon::youtube] ──▶ [bridge-core] ──▶ [carplay-target] ──▶ MG3 AS22
                                                                       (yt-dlp+deno+ffmpeg)         ▲  touch/NightMode/Keys  ◀───────────┘
                        cp2aa-daemon (tokio) ── axum Web Remote :80 ── Thai/EN 800×480 HUD ────────┘
  ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  OS layer: wlan0 AP (5G ch149 default | 2.4G ch6 fallback | STA cp2aa-wifi-mode) | bluetoothd (bredr 0x260420 Privacy=off) | resolved | overlayroot RO
```

## 1. Process & Failure-Domain Isolation

| Layer | Owner | Survives daemon crash? |
|---|---|---|
| `wlan0` AP (`5G ch 149` default) / STA Client (`cp2aa-wifi-ap.service`, `cp2aa-wifi-mode`, `cp2aa-wifi-band`) | systemd / netd | **yes** |
| Bluetooth (`cp2aa-bt-addr-fix` -> `aw859a-bluetooth` -> `cp2aa-bt-init` -> `0x260420`/`bredr`/`Privacy=off` + `rfcomm`/`bnep`) | systemd | **yes** (`hci0` unicast BD_ADDR, `JustWorks`) |
| Dual BT PAN DHCP (`24-br-pan.{netdev,network}` + `25-bnep.network`, `MTUBytes=1440`) + `systemd-resolved` (`10-cp2aa.conf`, `/etc/nsswitch.conf` `hosts: files dns`) | systemd-networkd / resolved | **yes** |
| `sshd` (`IPQoS 0x00`), `/data` (`cp2aa-data.service`, no `udev-settle`) & `dev` gadget (`cp2aa-usb-mode.service`) | systemd | **yes** |
| `carplay` gadget, role switch, iAP2, AirPlay, `aa-sink`, `youtube` (`yt-dlp`+`deno`+`ffmpeg`), HUD, Web UI | `cp2aa-daemon.service` | restarted by systemd (`Restart=always`, `TimeoutStopSec=5`) |

In `dev` mode (`/boot/cp2aa-mode.txt` = `dev`), `/sys/kernel/config/usb_gadget/cp2aa-dev` binds cleanly and the
daemon leaves USB0 untouched while serving the Web UI on `192.168.66.1`.

## 2. USB0 on the H616: Gadget -> Host Role Switch & `SoftUsbReset` Recovery

* `musb-hdrc` (`drivers/usb/musb/sunxi.c`) drives USB0 peripheral mode; `ehci0`/`ohci0` (`5101000.usb`/`5101400.usb`) drive host mode via `phy-sun4i-usb`.
* Writes `"host"` to `musb-hdrc.4.auto/mode` **while the gadget is still bound** (`SUNXI_MUSB_FL_ENABLED == 1`), triggers PHY reroute cleanly before UDC unbind, then checks `/sys/class/extcon/extcon0/state` (`USB-HOST=1`).
* `usbcore.quirks` applies `0789:0104:ak,8086:9999:ak` alongside `old_scheme_first=Y` for single-reset `0424:4501` + `0789:0104` enumeration.
* **Warm `SoftUsbReset` Recovery (`role.rs` / `bringup.rs`):** Zero overhead (`0 ms`) on clean cold boot (`role::needs_host_recovery` ignores cold-boot `USB-HOST=1` from `ehci_platform_probe` as well as idle `b_peripheral`/`b_idle`, firing ONLY when `/sys/bus/usb/devices/1-1` exists or MUSB `mode` reads `a_*`/`host` — saving `~1.8 s`); when restarting over lingering host state, cleanly detaches `usb1-port1`, triggers `phy_set_mode(DEVICE)` while UDC is briefly bound, drops `SOFTCONN=0` Hi-Z across a `1500 ms` `stop`-cancellable dwell so `0424:4501` FlexConnect resets back to `AS22`, then re-binds cleanly.

## 3. CarPlay Network Isolation & Internet Routing (`br-pan`/`bnep0` vs `wlan0` vs `cpncm0`)

* `cpncm0` (`cdc_ncm` on `5101000.usb`, `172.20.10.1/24` + IPv6 link-local) stays pinned strictly to **policy routing table 100 (`cp2aa-carplay`)** with **no default route**, `05-eth0.network` covers `Name=end0 eth0`, and `/etc/avahi/avahi-daemon.conf` locks `allow-interfaces=wlan0,br-dev`.
* **Dual-Direction BT Tethering (`24-br-pan.{netdev,network}` + `25-bnep.network`):** `MTUBytes=1440`, `RouteMetric=200` DHCPv4 + IPv6AcceptRA DNS/routes (supporting both inbound `PANU` on `br-pan` and standalone outbound `bnep0`) so the board reaches YouTube over the phone's cellular connection simultaneously while `wlan0` stays in **`5 GHz` AP mode (`ch 149`, `192.168.50.1/24`)** (separating Wireless AA on `5 GHz` from single-antenna `UWE5622` Bluetooth on `2.4 GHz`, with `cp2aa-wifi-band set 2.4g` fallback)!
* **Optional Wi-Fi Hotspot Client Mode (`cp2aa-wifi-mode`):** When switched via `set-hotspot <ssid> [psk]`, stops `hostapd`/`dnsmasq`, starts `wpa_supplicant` + `05-wlan0-sta.network` (`RouteMetric=100`), giving Wi-Fi internet priority over BT PAN until reverted cleanly via `set-ap`.
* **`systemd-resolved` (`10-cp2aa.conf`) & `/etc/nsswitch.conf`:** `DNSStubListener=no`, IPv4 `FallbackDNS=1.1.1.1 8.8.8.8`, `/etc/resolv.conf` -> `/run/systemd/resolve/resolv.conf`, and `hosts:          files dns` (removing missing `mymachines`/`myhostname` entries so offline DNS fails cleanly with `EAI_AGAIN` instead of `[Errno 16] Device or resource busy`).

## 4. Wireless Android Auto (`BT HFP + RFCOMM`) + Dual-Direction `BT PAN` Tethering

* **Classic Car+Net BT & Fast Pocket Reconnect (`main.conf` + `cp2aa-bt-addr-fix` + `aa-sink::bt_wireless`):** `cp2aa-bt-addr-fix` (`Before=aw859a-bluetooth.service`, `ExecStartPre=` drop-in) masks any multicast `sunxi_addr` `/sys/class/addr_mgt/addr_bt` bit `[1:0]` to locally-administered unicast (`(b0 & 0xFE) | 0x02`) before `hciattach_opi` programs UWE5622 so kernel `eth_validate_addr()` never rejects `bnep0`/`br-pan` with `-EADDRNOTAVAIL(99)`. `Class = 0x260420` (`Audio|Rendering|Networking` + `AUDIO_VIDEO_CAR_AUDIO`), `ControllerMode = bredr`, `Privacy = off`, `--noplugin=sap,vcp,mcp,bap,hostname`, `cp2aa-bt-init` settles post-`bluetoothd` cleanly before `btmgmt --index 0 class 4 32` (`MAC`-synced with `br-pan`), `Agent1` (`JustWorks`, proactively setting `Trusted = true`), `HFP` pocket reconnect (`HFP_AG_UUID` `0x111F` -> `HFP_HF_UUID` `0x111E` fallback, `[3s..30s]` exact `sleep_until`, `500 ms` startup probe), and `Profile1` SPP (`4de17a00-52cb-11e6-bdf4-0800200c9a66` with `PublicBrowseRoot` `0x0005`/`0x1002`) handing live `hostapd-wlan0.conf` credentials into `:5288` (`Condvar` + `50 ms` TCP accept poll eliminating `~0.9 s` delay, `SO_RCVBUF = 262_144`, `SO_KEEPALIVE`).
* **Dual-Direction `BT PAN` (`PANU` + `NAP`, `bt_notify` + `Retry BT Net`):** Registers `NetworkServer1.Register("panu", "br-pan")` alongside outbound `Network1.Connect("nap")` (with `BT_NAP_UUID` fallback, `[5, 10, 15, 30]` capped at `4` attempts while AA actively streams, resuming on AA exit/reconnect or `1 s`-debounced `trigger_bt_pan_connect` on manual retry / backoff-preserving `nudge_bt_pan` on passive transitions), capturing exact `zbus::Error` + `bluetoothd` journal lines into `AaStatus::bt_pan_last_error`.

## 5. Native Car-Icon -> OPi Main Home UX, Zero-Lag Touch & `VideoSource` Arbitration

* **2-Way Video Producer (`bridge-core::ring::VideoSource`):** Isolates **`TestPattern`** (Standby/Home/YouTube HUD + Browse + Overlay), **`AndroidAuto`** (`aa-sink`), and **`Youtube`** (`cp2aa-daemon::youtube`) via atomic `set_active_source()`, `wait_pop_or_wake()` (`wake()`), and `max_unacked: Some(4)`.
* **Exiting AA -> Main Home (`VIDEO_FOCUS_NATIVE`, ZERO hot-corner gestures) + Lossless Input Queue:** `EventState` notifies `VideoRing::wake()`, while `carplay.rs` drains **100%** of touches into `runner.rs`'s timestamped lossless priority `CH_INPUT` channel ahead of bulk GAL packets (`forceKeyFrame` no longer re-emits redundant `VideoConfig`). Tapping AA's native **MG / Car / Exit** icon pauses AA (`state = "native_paused"`), keeps TLS alive, calls `nudge_bt_pan()`, and calls **`hud_h.open_home()`** (`HudPage::Main`).
* **Returning to AA (`[ ◀ Android Auto ]` Translucent Bubble):** Whenever `aa.is_session_connected()` is `true`, `hud.rs` blends an alpha-`0.82` translucent pill onto Main Home, YouTube Browse, Keyboard, and the `5 s` Player Overlay; tapping it stops YouTube and emits `AaInputCmd::SetVideoFocus { projected: true }`.
* **Built-in YouTube Engine (`crates/cp2aa-daemon/src/youtube.rs`):**
  * **Smart PAN Wait, HTTP Clock Sync, IPv4 `-4` & Non-Blocking Thumbnails:** When offline, waits `1.2 s` if no `bnep*`/carrier-up `br-pan` exists or up to `5.5 s` when awaiting PAN DHCP before logging `warn!` fast-fail; prioritizes live `bt_pan_last_error` + OPPO guidance on HUD without `Overlay` error traps; syncs wall clock once from HTTP `Date:` on online transition; online, publishes `curl -4` InnerTube text search in `< 0.5 s` (`30 s` bounded `yt-dlp --js-runtimes deno --force-ipv4 -J` fallback + bounded `16`-entry/`10 min` `ExtractedMedia` LRU cache) while asynchronously decoding `144×81` `zune_jpeg` thumbnails (`thumb_seq`).
  * **Zero-Copy vs 480p Transcode:** Prefers `format_id == "18"` (`-c:v copy` `360p` Baseline MP4) on PAN (`bnep*`/`br-pan`) / `Auto` / `Smooth360p`, or `520k` PAN-capped `libx264 -preset ultrafast -tune zerolatency -profile:v baseline -bf 0 -g 50` on `Sharp480p`.
  * **FLV/AVCC Pipeline & Audio Muting:** Single `ffmpeg` (`-rw_timeout 15000000`) outputs `-f flv pipe:1` + `-f s16le -ar 48000 -ac 2 unix:/run/cp2aa/yt_audio_<pid>.sock` (`audio_ring.clear()` on pause/stop/seek). Pure-Rust FLV demuxer prepends cached `SPS/PPS` before IDRs. Wait-for-IDR switch before `set_active_source(Youtube)` prevents broken P-frames on `5s` overlay <-> fullscreen transitions, while `PauseMediaAudio` + `SetYoutubeAudioActive(true)` suppresses AA phone music during YouTube playback.
* **Thai + English HUD (`hud.rs`):** `1 + 3 Asymmetric Hero Bento` Home (`496×196` Crimson YouTube Hero Banner + `102×70` vector badge + `Browse & Watch` CTA above compact `Display` / `Health` / `Restart` tiles), full-screen `#0F0F0F` Dark YouTube Browse (`2×2` `184×104` rounded cards + circular avatars + Thai/EN chips, instant `YoutubeView::Loading` Theater launch with `2 s` async grace window via `hud_sync_youtube_view`), 4-layer Thai (`Kedmanee` Normal/Shift) + English (`QWERTY` Normal/Shift) `4×12` keyboard, `Roboto` + `NotoSansThai` (`OFL-1.1`) glyph fallback with Thai tone-mark stacking above upper vowels/`ำ`, cached `QrCode` matrix rendering, OpenH264 `CameraVideoRealTime` (`0` warnings), non-blocking `cp2aa-cfg-save` persistence, minute-precision uptime + `HudRenderSig` dirty gating.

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
