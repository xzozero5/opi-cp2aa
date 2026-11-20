# OPi-CP2AA (`v0.8.1`)

Open-source, **zero-phone-app CarPlay-in to Wired & Wireless Android Auto + Built-in YouTube bridge** (`MIT OR Apache-2.0`) for **Orange Pi Zero 2 (Allwinner H616)** and wired-CarPlay head units (CarPlay/AA pipeline hardware-proven on **2019 MG3 Desay SV `AS22`** + **OPPO Find N6**).

Running on a power-cut-safe **Armbian `6.12.58` read-only rootfs** (`overlayroot=tmpfs` with BusyBox initramfs, read-only `/boot`, and `256 MiB` journaled `/data`), `OPi-CP2AA` (`v0.8.1`) pairs with your phone over standard **Classic BR/EDR Bluetooth (`Class = 0x240420` Car Audio + `HFP_HF` `0x111E` + Wireless AA + BT Tethering PAN `bnep0`)** with **zero companion Android app**, projects a bilingual **Thai + English `800×480` Standby HUD**, switches seamlessly to **Wired or Wireless Android Auto**, and runs a **board-native YouTube player** right on the car screen and phone browser (`http://192.168.50.1/`).

---

## Hardware & Features (`v0.8.1`)

- **SBC:** Orange Pi Zero 2 (`Allwinner H616` Quad-A53, `1 GB` DDR3, `UWE5622` / `AW859A` Wi-Fi + Bluetooth)
- **Head-Unit Side (`carplay-target`):**
  - ConfigFS + FunctionFS multi-config USB peripheral gadget (`05ac:12a8`), software OTG `musb` -> `ehci0` role switch (`usb0`), gated `SoftUsbReset` host recovery (`role.rs` skips idle cold-boot `b_peripheral` for `0 ms` clean cold-boot overhead), and isolated `cdc_ncm` link-local + DHCPv4 (`table 100`, `wlan0`/`bnep0` never disturbed)
  - Full-duplex iAP2 (`DETECT`, `SYN/ACK` clamp, MFi 2.0C 20 B / 3.0 32 B auth + AIS §12->§13, `0xAE01` power updates)
  - AirPlay RTSP `:5000`/`:7000` client, zero-transcode Annex-B -> AVCC + AES-128-CTR video (`type=110`), `48 kHz` stereo S16BE audio + dynamic `24 kHz` car mic (`type=100`), non-destructive `forceKeyFrame` IDR wake, `Take`/`Untake`/`Borrow` screen lifecycle, HID touch/NightMode/Consumer/Telephony inputs
- **Wired & Wireless Android Auto Sink + BT Tethering (`aa-sink`):**
  - USB-A AOA2 host (`usb2..4`, strictly isolated from USB0) + TCP `:5288`/`:5277`, TLS 1.2 (`rustls`), GAL `1.7`, zero-copy H.264 pass-through (`bridge-core`), bidirectional `CH_MIC`, `CH_INPUT` touch + dynamic HID media keys
  - **Classic Bluetooth Car Identity (`Class = 0x240420`, `ControllerMode = bredr`), `HFP_HF` (`0x111E`), RFCOMM AA & BT PAN (`bnep0`):** Ordered `cp2aa-bt-init` (`After=bluetooth.service aw859a-bluetooth.service` + `rfcomm`/`bnep`), auto-trusted `JustWorks` pairing, Car Hands-Free `0x111E` AT SLC (`AT+BRSF`/`CIND`/`CMER`), `Profile1` SPP (`4de17a00-52cb-11e6-bdf4-0800200c9a66` with `PublicBrowseRoot` `0x1002`), and clean `Network1.Connect("nap")` gating (`Connected=true` only — no offline `NAP` paging collisions) keeping `bnep0` online via `systemd-networkd` (`RouteMetric=200`) + `systemd-resolved` (`/etc/nsswitch.conf` `hosts: files dns`)
  - **Native Car-Icon Exit & Resume (`VIDEO_FOCUS_NATIVE` <-> `VIDEO_FOCUS_PROJECTED`):** Zero invisible corner/edge gesture interception inside AA (`100%` of AA touches pass straight to Android Auto); tapping Android Auto's native **Car / Exit icon** pauses AA projection while keeping the TLS session alive and opens the YouTube/Standby HUD, where a floating translucent **`[ ◀ Android Auto ]`** pill resumes live AA on tap
- **Built-in Board-Native YouTube Engine (`cp2aa-daemon::youtube`, Zero Companion App):**
  - Fast-fail offline route detection (`No internet — turn on Bluetooth Tethering on phone`), search via InnerTube `youtubei/v1/search` (warning log on fallback + `yt-dlp --js-runtimes deno` fallback), decode `144×81` JPEG thumbnails in pure Rust (`zune-jpeg`), and extract/play via OS-bundled `yt-dlp` (`/data/bin/yt-dlp`, self-updatable) + `ffmpeg` + static **Deno** (`/usr/local/bin/deno`)
  - Streams **`format_id == "18"` (`360p` Baseline `-c:v copy` zero-transcode)** on BT Tethering / `Auto` / `360p` (and real-time `libx264 -preset ultrafast -tune zerolatency -profile:v baseline -bf 0` for `480p`), demuxed by a pure-Rust FLV/AVCC parser feeding `VideoSource::Youtube` + `48 kHz` stereo PCM (`AudioRing`) with atomic IDR handoff between the `5 s` Player Overlay and Fullscreen (`0` black flash), AA audio muting, and MG3 `MediaKey` transport controls
- **Thai + English `800×480` Standby HUD & Web Remote (`http://192.168.50.1`):**
  - Embedded `Roboto` + `NotoSansThai` (`OFL-1.1`) glyph fallback rendering Thai/English titles across the Home screen, `2×2` YouTube Browse grid, QWERTY Keyboard, `5 s` translucent Player Overlay, **System Diagnostics** (`BT PAN bnep0`, `[ Update YouTube ]`, snapshot trigger), Display Presets, and 2-tap **Restart Bridge** (`CameraVideoRealTime`, minute uptime, `1 fps` idle)
  - Sleek Web Remote (`http://192.168.50.1/`) usable from any phone/passenger browser without installing an app: YouTube search/URL paste/playback controls, `bnep0` & `2.4G / 5G` Wi-Fi Band controls, optional **Wi-Fi Hotspot Client Mode** (`cp2aa-wifi-mode`), AA TLS cert status/upload, bounded wear-safe logs (`<= 16.2 MiB`), and 1-click ELF OTA upload

> **Upgrading from `v0.8.0`? Important 1-Time Phone Step — Forget `OPi-CP2AA`:** If your Android phone previously paired with `v0.8.0` (which advertised `Class = 0x240408` Headphones + `0x111F` HFP AG), open Android **Settings -> Bluetooth -> `OPi-CP2AA` -> Forget / Unpair** once before pairing with `v0.8.1`. Android caches Class of Device and SDP service records per MAC address; forgetting clears the stale Headphones icon so it re-pairs cleanly as a **Car (`0x240420`)** with **`HFP_HF` (`0x111E`)**.

---

## Quick Start (Build & Deploy)

All Rust and Armbian OS builds run cleanly inside Docker:

```bash
# Rust format, lint, workspace tests, and ARM64 cross-compile (glibc 2.36)
make lint
make test
make build-daemon

# Build complete v0.8.1 Armbian SD card image (3072 MiB with yt-dlp, deno, ffmpeg, wpa_supplicant)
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
| **`main`** | **`v0.8.1`** | **Zero-App Wireless AA (`0x240420` Car + `0x111E` HFP_HF) + BT PAN Tethering (`bnep0`) + Built-in YouTube (`Deno`)** |
| `release/v0.7` | `v0.7.0` | Companion APK (`0xC2AA` `:5290` Direct Cast + Screen Mirror Blackout) + Wireless AA |
| `release/v0.6` | `v0.6.1` | Lean Phase 1 CarPlay <-> Wired/TCP AA + Standby HUD (`overlayroot` + `/boot ro` + `SoftUsbReset` fixed) |

---

## Documentation

- [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) — Hardware isolation, `bnep0` BT PAN + `systemd-resolved`, USB0 role switch, `cp2aa-daemon::youtube`, and AA `VIDEO_FOCUS_NATIVE` switching
- [`docs/DEBUGGING_GUIDE.md`](./docs/DEBUGGING_GUIDE.md) — BT Tethering setup, `2.4/5 GHz` AP vs Wi-Fi Hotspot Client mode (`cp2aa-wifi-mode`), `dev` mode (`192.168.66.1`), OTA updates, and logs
- [`docs/MG3_TESTING.md`](./docs/MG3_TESTING.md) — In-car verification checklist (`v0.8.1`: 1-time BT Forget/Re-pair as Car, HUD + Thai fonts, Wired/Wireless AA, Car-Icon Exit <-> Return Bubble, Built-in YouTube, BT Tethering / Hotspot Client)
- [`docs/PHASE2_ROADMAP.md`](./docs/PHASE2_ROADMAP.md) — Hardware boundaries (`UWE5622`, `sunxi-cedrus`, `AirPlay 210.81`) across `v0.6.1` -> `v0.7.0` -> `v0.8.1` and future directions
- [`HANDOFF.md`](./HANDOFF.md) — Release/build verification status and hardware investigation log

---

## License

Dual-licensed under either of:

- **MIT License** ([`LICENSE-MIT`](./LICENSE-MIT))
- **Apache License, Version 2.0** ([`LICENSE-APACHE`](./LICENSE-APACHE))

at your option. All Rust crates and bundled fonts (`Roboto`, `NotoSansThai` `OFL-1.1`) use permissive `MIT`, `Apache-2.0`, `BSD-2-Clause`, `Zlib`, `ISC`, `OFL-1.1`, or `Unicode-3.0` licenses (zero GPL/LGPL/AGPL Cargo dependencies). OS runtime utilities (`yt-dlp` `Unlicense`, `deno` `MIT`, `ffmpeg`, `bluez`, `wpa_supplicant`) are installed cleanly on the Armbian rootfs.
