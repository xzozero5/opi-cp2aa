# OPi-CP2AA (`v0.8.12`)

Open-source, **zero-phone-app CarPlay-in to Wired & Wireless Android Auto + Built-in YouTube bridge** (`MIT OR Apache-2.0`) for **Orange Pi Zero 2 (Allwinner H616)** and wired-CarPlay head units (CarPlay/AA pipeline hardware-proven on **2019 MG3 Desay SV `AS22`** + **OPPO Find N6**).

Running on a power-cut-safe **Armbian `6.12.58` read-only rootfs** (`overlayroot=tmpfs` with BusyBox initramfs, read-only `/boot`, and `256 MiB` journaled `/data`), `OPi-CP2AA` (`v0.8.12`) pairs with your phone over standard **Classic BR/EDR Bluetooth (`Class = 0x260420` Car Audio + Networking + `HFP` `CVSD` Full-Duplex SCO-over-HCI Call Bridge + sequential `AT+VGS=15` -> `AT+VGM=15` -> `AT+NREC=0` + post-`bind()` `BT_VOICE` + `ScoEndianDetector` + call-active media suppression + Unicast-fixed BT PAN `br-pan`/`bnep0` + Wireless AA over `5 GHz ch 149`)** with **zero companion Android app**, defaults to **`800×480` `140 DPI` `margin_h=80` (`800×400` `2.00:1` widescreen Right-Rail RHD layout with viewport-accurate touch mapping)**, **816 MHz CPU floor**, **latched early CarPlay NightMode + stutter-free AA/CarPlay video drain & IDR resync**, **bidirectional same-port CarPlay `telephony` (`20 ms` / `320` samples @ `16 kHz mono`) + dynamic RTP PT mirroring + call/SCO X-ray telemetry**, and **self-healing Wireless AA TCP (`25 s` stale-RX / `15 s` `TCP_USER_TIMEOUT` / healthy-TCP RFCOMM park guard)**, serves a bilingual **Thai + English `800×480` Standby HUD**, and streams a **board-native YouTube player** featuring a **live translucent player overlay directly over playing/paused video** (`-15s`, `Play/Pause`, `+15s`, draggable YouTube Red progress scrubber, `-noaccurate_seek`/`-copyts`/`aresample` + unified `AvPacer` seek/rebuffer sync).

---

## Hardware & Features (`v0.8.12`)

- **SBC:** Orange Pi Zero 2 (`Allwinner H616` Quad-A53, `1 GB` DDR3, `UWE5622` / `AW859A` Wi-Fi + Bluetooth)
- **Head-Unit Side (`carplay-target`):**
  - ConfigFS + FunctionFS multi-config USB peripheral gadget (`05ac:12a8`), software OTG `musb` -> `ehci0` role switch (`usb0`), true `0 ms` cold-boot USB0 host recovery (`role.rs` triggers only on `1-1` hub or `a_*`/`host` MUSB mode, saving `~1.8 s`, while preserving `SoftUsbReset`), fast `cp2aa-data.service` boot (no `systemd-udev-settle`), `EventState` instant touch wakeup + move telemetry, `forceKeyFrame` without redundant `VideoConfig`, and isolated `cdc_ncm` link-local + DHCPv4 (`table 100`, `wlan0`/`bnep0` never disturbed)
  - Full-duplex iAP2 (`DETECT`, `SYN/ACK` clamp, MFi 2.0C 20 B / 3.0 32 B auth + AIS §12->§13, `0xAE01` power updates)
  - AirPlay RTSP `:5000`/`:7000` client, zero-transcode Annex-B -> AVCC + AES-128-CTR video (`type=110`), `48 kHz` stereo S16BE audio + dynamic `24 kHz` `speechRecognition` / `16 kHz` `telephony` (`VOICE_PHONE_CALL`) bidirectional car mic (`type=100`), non-destructive `forceKeyFrame` IDR wake, `Take`/`Untake`/`Borrow` screen lifecycle, HID touch/NightMode/Consumer/Telephony inputs
- **Wired & Wireless Android Auto Sink, BT HFP SCO Call Bridge & BT Tethering (`aa-sink`):**
  - USB-A AOA2 host (`usb2..4`, strictly isolated from USB0) + self-healing TCP `:5288`/`:5277` (`Condvar` + `50 ms` accept poll, `100 ms` video wake poll, `SO_RCVBUF = 262 KiB`, `SO_KEEPALIVE`, `TCP_USER_TIMEOUT = 8 s`, `20 s` stale-RX watchdog, instant preemption on newer `:5288` dial, `1.5 s` unexpected-drop auto-reconnect grace with `3×` bounded `12 s` BT Stage-2 retries), relaxed Wireless AA pings (`12 s / 4 s / 1 s`), TLS 1.2 (`rustls`), GAL `1.7`, zero-copy H.264 pass-through (`bridge-core::wait_pop_or_wake`), cached cert status, lossless margin-compensated `CH_INPUT` viewport touch mapping (`(active_w, active_h, mw/2, mh/2)`), bidirectional `CH_MIC`, and **Bluetooth `BTPROTO_SCO` (`CVSD`) full-duplex call audio bridge** routing Discord/LINE/phone calls (`8 kHz` <-> `16/48 kHz` `AudioRing`) directly through the car's mic & speakers via CarPlay `telephony`
  - **`5 GHz (ch 149)` Default AP + Classic Car BT (`0x260420`, `Privacy = off`), Pre-Attach Unicast `addr_bt` Fix, `HFP` Auto-Reconnect, Dual BT PAN (`br-pan` / `bnep0`) & 2-Stage AA Display Reload:** `cp2aa-bt-addr-fix` runs `Before=aw859a-bluetooth.service` to normalize any odd multicast `sunxi_addr` `addr_bt` octet (`(b0 & 0xFE) | 0x02`) before `hciattach_opi` programs UWE5622 so `bnep0`/`br-pan` never fail with `EADDRNOTAVAIL(99)`. Default non-DFS `5 GHz ch 149` separates Wireless AA from single-antenna `UWE5622` Bluetooth (`2.4 GHz`, removing RF contention; `cp2aa-wifi-band set 2.4g` fallback included); `cp2aa-bt-init` settles cleanly post-`aw859a-bluetooth` (`--noplugin=...,hostname`, no `Busy`/`Rejected` races), auto-trusts phones, dials `HFP_AG` (`0x111F`) -> `HFP_HF` (`0x111E`) with `[3s..30s]` exact `sleep_until` pocket reconnect, registers inbound **`PANU` (`0x1115`)** on `br-pan`, and runs outbound **`NAP`** (capped at `4` attempts while Wireless AA actively streams with a `15 s` `BT_NAP_FLAP_WINDOW` link-stability guard before resetting backoff, resuming on AA exit/reconnect or `1 s`-debounced **`Retry BT Net`** / `trigger_bt_pan_connect` with exact `bt_pan_last_error` + `bluetoothd` journal capture). Display resolution/margin changes close TCP `:5288` cleanly without sending `ByeByeRequest` and trigger Stage 1 (`WifiStartRequest` over open `aa:*` RFCOMM) with automatic Stage 2 (`4 s` deadline -> `Device1.Disconnect()` -> `1.5 s` -> `connect_hfp_ag()`) fallback so Wireless AA reliably reconnects!
  - **Native Car-Icon -> Main Home (`VIDEO_FOCUS_NATIVE` <-> `VIDEO_FOCUS_PROJECTED`):** Zero invisible corner/edge gesture interception inside AA (`100%` of AA touches pass straight to Android Auto); tapping Android Auto's native **Car / Exit icon** pauses AA projection (keeping TLS alive) and lands on **OPi's Main Home screen (`HudPage::Main`)** (`1 + 3` YouTube Hero Bento + `Display`, `Health`, `Restart` utility tiles, QR, plus passive PAN nudge), where a floating translucent **`[ ◀ Android Auto ]`** pill resumes live AA on tap
- **Built-in Board-Native YouTube Engine (`cp2aa-daemon::youtube`, Zero Companion App):**
  - Auto-triggers BT PAN (`trigger_bt_pan_connect`) with smart PAN-aware timing (`1.2 s` fast exit if no `bnep*`/carrier-up `br-pan`, up to `5.5 s` when awaiting PAN DHCP); one-shot HTTP `Date:` wall-clock sync and automatic browse search retry on offline -> online transition; non-blocking incremental search publishes InnerTube `youtubei/v1/search` text in `< 0.5 s` while `144×81` JPEG thumbnails (`zune-jpeg`) fill asynchronously (`--js-runtimes deno` + `30 s` bounded `yt-dlp` fallback + IPv4 `-4`/`--force-ipv4` on IPv4-only `bnep*`/`br-pan` + bounded `ExtractedMedia` LRU cache); extracts/plays via `/data/bin/yt-dlp` + `ffmpeg` (`-rw_timeout 15000000`) + static **Deno** (`/usr/local/bin/deno`)
  - Streams **`format_id == "18"` + HLS normalized via Constrained Baseline `libx264` (`level 3.0 -bf 0 -g 30 ref=1:cabac=0`, `420k` BNEP / `1200k` Wi-Fi) without `-re`**, buffered by Rust **`AvPacer`** (`1.5 s` preroll/rebuffer, `3.5 s` soft / `12 s` hard high-water, `80 ms` audio lead) into a **`1,000 ms` `AudioRing`** and pure-Rust FLV/AVCC CTS demuxer feeding `VideoSource::Youtube` + `48 kHz` stereo PCM (`AudioRing` flushed on pause/stop/seek), **live translucent `openh264` YUV420 player overlay (`yt_overlay.rs`) directly over the playing/paused video** (`-15s`, `Play/Pause`, `+15s`, draggable red progress scrubber committing `SeekTo` on finger lift, `5 s` auto-hide, IDR-synchronized return to zero-overhead raw `ffmpeg` passthrough), AA audio muting, and MG3 `MediaKey` transport controls
- **Thai + English `800×480` Standby HUD & Web Remote (`http://192.168.50.1`):**
  - Embedded `Roboto` + `NotoSansThai` (`OFL-1.1`) glyph fallback with Thai tone-mark stacking across the **`1 + 3 Asymmetric Hero Bento`** Main Home screen (`496×196` Crimson YouTube Hero Banner + `102×70` emblem + `CAR THEATRE` stage + CTA above `Display` / `Health` / `Restart` tiles), **YouTube `#0F0F0F` Dark Browse** (`2×2` rounded `184×104` cards, circular channel avatars, 4 wide Thai preset chips `โหนกระแส` · `ข่าวสด` · `การ์ตูน` · `หนัง`, instant **Theater `Loading`** -> fullscreen launch on card tap or `[ ▶ เต็มจอ ]`), **4-layer Thai (`Kedmanee` Normal/Shift) + English (`QWERTY` Normal/Shift) `4×12` Keyboard**, **System Diagnostics** (`BT PAN`, `Retry BT Net`, `[ Update YouTube ]`, enlarged `46 px` `Save`/`Done` padded hitboxes), non-blocking **Display Preset** (`800×480` Right Rail `140dpi margin 80` / Full `140dpi margin 0`, `1280×720` Right Rail `200dpi margin 100` / Full `220dpi margin 0` @ `30 fps`) with `2.5 s` debounced live 2-stage Wireless AA reload, cached QR rendering, and 2-tap **Restart Bridge**
  - Sleek Web Remote (`http://192.168.50.1/`) usable from any phone/passenger browser without installing an app: YouTube search/URL paste/playback controls, `bnep0` live status + **`Retry Bluetooth Tethering`** (`POST /api/bt/pan-retry`, showing `bt_pan_last_error`), `5G / 2.4G` Wi-Fi Band controls, optional **Wi-Fi Hotspot Client Mode** (`cp2aa-wifi-mode`), AA TLS cert status/upload, bounded wear-safe logs (`<= 16.2 MiB`), and 1-click ELF OTA upload

> **Phone Setup / Upgrade Tip (`OPPO` / `ColorOS` & Prior Pairings):** On Android, enable **both** *Hotspot & Tethering -> Bluetooth tethering* **and** *Bluetooth -> `OPi-CP2AA` -> **Allow internet access*** (`Internet access` toggle) so BT PAN `bnep0` connects cleanly. If upgrading from `v0.8.0`/`v0.8.1` (stale Class) or an H616 board whose `v0.8.2`/`v0.8.3` `addr_bt` began with an odd multicast byte (`v0.8.4+` normalizes bit `[1:0]` to locally-administered unicast), **Forget / Unpair `OPi-CP2AA`** once so Android bonds to the corrected unicast `BD_ADDR`, **`Class = 0x260420` (Car + Networking)**, and **`HFP_HF` (`0x111E`)**.

---

## Quick Start (Build & Deploy)

All Rust and Armbian OS builds run cleanly inside Docker:

```bash
# Rust format, lint, workspace tests, and ARM64 cross-compile (glibc 2.36)
make lint
make test
make build-daemon

# Build complete v0.8.12 Armbian SD card image (3072 MiB with yt-dlp, deno, ffmpeg, wpa_supplicant)
make build-image

# Push daemon OTA over Wi-Fi AP (192.168.50.1, Wi-Fi password default: 88888888)
make deploy-ota
```

On Windows PowerShell (no `make` required for Rust/OTA/certs):

```powershell
./scripts/cp2aa.ps1 lint
./scripts/cp2aa.ps1 test
./scripts/cp2aa.ps1 build-daemon
./scripts/cp2aa.ps1 fetch-aa-cert   # Fetches & SHA-256 checks local dist/aa-cert/headunit.{crt,key}
./scripts/cp2aa.ps1 deploy-ota
```

> **Note on Android Auto TLS Certificates:** `dist/aa-cert/headunit.{crt,key}` are **never tracked in git**. Run `./scripts/cp2aa.ps1 fetch-aa-cert` before building the ROM (or upload via the Web UI at `http://192.168.50.1`) so `/etc/cp2aa/aa/` or `/data/aa/` contains `headunit.{crt,key}` for Wired/Wireless Android Auto.

---

## Repository Branches

| Branch | Release | Target Use Case |
|---|---|---|
| **`main`** | **`v0.8.12`** | **Zero-App `5 GHz` Wireless AA Call/Stability + Post-Bind `BT_VOICE`, Sequential `AT+VGS/VGM/NREC`, `ScoEndianDetector`, Call-Active Media Suppression, YouTube Scrub `-noaccurate_seek`/`-copyts`/`AvPacer` A/V Sync & Healthy-TCP RFCOMM Coex Guard** |
| `release/v0.7` | `v0.7.0` | Companion APK (`0xC2AA` `:5290` Direct Cast + Screen Mirror Blackout) + Wireless AA |
| `release/v0.6` | `v0.6.1` | Lean Phase 1 CarPlay <-> Wired/TCP AA + Standby HUD (`overlayroot` + `/boot ro` + `SoftUsbReset` fixed) |

---

## Documentation

- [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) — Hardware isolation, `cp2aa-bt-addr-fix` + dual BT PAN (`br-pan`/`bnep0`) + `systemd-resolved`, USB0 role switch, `cp2aa-daemon::youtube`, Hero HUD, and lossless AA `CH_INPUT` / `VIDEO_FOCUS_NATIVE` switching
- [`docs/DEBUGGING_GUIDE.md`](./docs/DEBUGGING_GUIDE.md) — Unicast `addr_bt` / BT Tethering (`Retry BT Net` / `br-pan`), `5 GHz` default vs `2.4 GHz` AP fallback / Wi-Fi Hotspot Client mode (`cp2aa-wifi-mode`), `dev` mode (`192.168.66.1`), OTA updates, and logs
- [`docs/MG3_TESTING.md`](./docs/MG3_TESTING.md) — In-car verification checklist (`v0.8.5`: BT Car+Net Forget/Re-pair & Allow Internet Access, `5 GHz` Wireless AA, Car-Icon -> Hero Main Home <-> Return Bubble, Instant Fullscreen Dark YouTube & 4-Layer Thai/EN Keyboard, BT Tethering / Hotspot Client)
- [`docs/PHASE2_ROADMAP.md`](./docs/PHASE2_ROADMAP.md) — Hardware boundaries (`UWE5622`, `sunxi-cedrus`, `AirPlay 210.81`) across `v0.6.1` -> `v0.7.0` -> `v0.8.5` and future directions
- [`HANDOFF.md`](./HANDOFF.md) — Release/build verification status and hardware investigation log

---

## License

Dual-licensed under either of:

- **MIT License** ([`LICENSE-MIT`](./LICENSE-MIT))
- **Apache License, Version 2.0** ([`LICENSE-APACHE`](./LICENSE-APACHE))

at your option. All Rust crates and bundled fonts (`Roboto`, `NotoSansThai` `OFL-1.1`) use permissive `MIT`, `Apache-2.0`, `BSD-2-Clause`, `Zlib`, `ISC`, `OFL-1.1`, or `Unicode-3.0` licenses (zero GPL/LGPL/AGPL Cargo dependencies). OS runtime utilities (`yt-dlp` `Unlicense`, `deno` `MIT`, `ffmpeg`, `bluez`, `wpa_supplicant`) are installed cleanly on the Armbian rootfs.
