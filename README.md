# OPi-CP2AA

**Open-source, zero-phone-app Wired CarPlay-in → Wireless Android Auto + Built-in YouTube + Wideband HFP Call Bridge for Orange Pi Zero 2 (Allwinner H616).**

[![Version](https://img.shields.io/badge/version-v0.8.20-0071e3.svg)](#)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green.svg)](#license)
[![Platform](https://img.shields.io/badge/board-Orange%20Pi%20Zero%202%20(H616)-orange.svg)](#hardware-specifications--bom)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-dea584.svg)](#build-from-source)

`OPi-CP2AA` turns an inexpensive **Orange Pi Zero 2** into a standalone, power-cut-safe automotive bridge appliance. Plug it into a **wired Apple CarPlay USB port** on your factory head unit, and get:

- **Wireless & Wired Android Auto** with **zero companion Android app** (standard Classic Bluetooth pairing + 5 GHz Wi-Fi AP)
- **Full-Duplex Wideband Call Audio (`HFP mSBC 16 kHz`)** over a USB Bluetooth 5.x dongle (`TP-Link UB500` / `RTL8761BU`), routing phone calls, Discord, LINE, and Messenger directly through the **car's factory microphone and speakers**
- **Built-in Board-Native YouTube Player** with a **Thai + English `4×12` on-screen keyboard**, live translucent playback overlay (`-15s` / `Play/Pause` / `+15s` / draggable scrubber), and Bluetooth Tethering (`bnep0`) internet
- **Living `800×480` Cockpit Standby HUD** with OLED Night / Ceramic Day themes, auto-seasonal animations (Christmas, New Year, Songkran, Loy Krathong, Halloween), and tap-to-cruise interactive vehicle animation
- **Minimal Web Remote & 1-Click OTA** at `http://192.168.50.1`
- **Power-Cut-Safe Read-Only OS** (`Armbian 6.12.58`, `overlayroot=tmpfs`, read-only `/boot`, journaled `/data` partition)

> **Hardware-Proven On:** 2019 MG3 (Desay SV `AS22`, `AirPlay/210.81`) + OPPO Find N6 + Orange Pi Zero 2 (H616) + TP-Link UB500 (`RTL8761BU`).

---

## Visual Preview

### Living `800×480` Cockpit HUD (Night OLED & Day Ceramic)

| Night Mode (OLED) | Day Mode (Ceramic) |
| :---: | :---: |
| ![Night OLED HUD](docs/images/hud-night.png) | ![Day Ceramic HUD](docs/images/hud-day.png) |

### Interactive Tap-to-Drive Animation (Full-Radius Wheels & Xenon Headlights)

| Night Cruise | Day Cruise |
| :---: | :---: |
| ![Night Drive Animation](docs/images/hud-drive-night.gif) | ![Day Drive Animation](docs/images/hud-drive-day.gif) |

---

## System Architecture

```mermaid
flowchart LR
    subgraph Car["Factory Car Head Unit (Wired CarPlay)"]
        HU["Desay SV / CarPlay HU\n800×480 Touch + Mic + Speakers"]
    end

    subgraph OPi["Orange Pi Zero 2 (Armbian RO + Rust cp2aa-daemon)"]
        CP["carplay-target\nUSB Gadget (05ac:12a8)\niAP2 + AirPlay RTSP/RTP\nHID Touch & Telephony Mic"]
        CORE["bridge-core\nZero-Copy H.264 Router\n48/16 kHz AudioRing\nLiving HUD + YouTube Engine"]
        AA["aa-sink\nWireless AA (5 GHz AP :5288)\nWired AOA2 USB-A Host\nHFP mSBC 16 kHz + BT PAN"]
    end

    subgraph Phone["Android Phone (No App Required)"]
        AND["Android Auto\nHFP Calls (Phone/Discord/LINE)\nBluetooth Tethering (NAP)"]
    end

    HU <-->|"USB-C OTG\n(iAP2 + NCM + AirPlay)"| CP
    CP <--> CORE
    CORE <--> AA
    AA <-->|"5 GHz Wi-Fi (ch 149)\n+ USB BT 5.3 (UB500)"| AND
```

---

## Hardware Specifications & BOM

| Component | Recommended Spec | Role |
| :--- | :--- | :--- |
| **SBC** | **Orange Pi Zero 2** (Allwinner H616 Quad-A53, 1 GB DDR3) | Runs Armbian Linux + `cp2aa-daemon` |
| **USB Bluetooth Dongle** | **TP-Link UB500** (`RTL8761BU`, BT 5.0/5.3) *(Recommended)* | Dedicated Bluetooth stack on USB-A for clean **16 kHz mSBC HFP calls** & **BT PAN Tethering** without 2.4 GHz Wi-Fi antenna contention (onboard `UWE5622` stays dedicated to 5 GHz Wi-Fi AP) |
| **microSD Card** | 8 GB+ Class 10 / A1 / High-Endurance | Holds the 3 GiB appliance image (`boot` + RO `rootfs` + journaled `256 MiB /data`) |
| **USB-C Data Cable** | Short, shielded USB-A → USB-C data cable (`15–30 cm`) | Connects Orange Pi USB-C OTG port to the car's **CarPlay USB port** (both power & data) |
| **Cooling** | Small aluminum heatsink on H616 SoC | Keeps SoC ~45–55 °C inside a hot cabin |

### Software Specifications (`v0.8.20`)

- **OS Base:** Armbian Linux `6.12.58` (`aarch64`), read-only `/boot`, `overlayroot=tmpfs` rootfs, `256 MiB` ext4 journaled `/data` partition for persistent settings/logs/YouTube cache
- **CarPlay Protocol (`carplay-target`):**
  - ConfigFS + FunctionFS USB peripheral gadget (`05ac:12a8`), software OTG `musb` role switch, isolated `cdc_ncm` (`table 100`)
  - Full-duplex iAP2 + MFi auth bridge + AirPlay RTSP `:5000`/`:7000`
  - Zero-transcode H.264 Annex-B → AVCC + AES-128-CTR video (`type=110`), `48 kHz` stereo S16BE audio, dynamic `16 kHz` `telephony` / `24 kHz` `speechRecognition` bidirectional car mic (`type=100`)
  - Non-blocking call handling: keeps `modesChanged` `phoneCall=0` while opening `telephony` input RTP so head-unit touch stays responsive during calls and never kicks back to the car home screen after hangup
- **Android Auto & Bluetooth (`aa-sink`):**
  - Wireless AA over `5 GHz ch 149` (`OPi-CP2AA`, default pass `88888888`) with `2.4 GHz` fallback, plus Wired AOA2 on USB-A
  - `TLS 1.2` (`rustls`), GAL `1.7`, zero-copy H.264 pass-through, margin-compensated touch mapping (`800×480` Right Rail `140 DPI margin 80` default; `1280×720` presets available)
  - **HFP Wideband (`mSBC` 16 kHz)** using vendored `google-libsbc` (Apache-2.0) with strict 1:1 RX-clocked TX pacing + 30 ms Car Mic Jitter Pre-Roll
  - **Bluetooth Tethering (`bnep0`)** protected from `systemd-udevd` `enx<MAC>` renaming via `10-bnep-keep-name.link` + `25-bnep.network` + `26-bnep-type.network`
- **Built-in YouTube Engine (`cp2aa-daemon::youtube`):**
  - InnerTube search (`< 0.5 s` incremental results) + `/data/bin/yt-dlp` + `ffmpeg` + static `deno` runtime
  - Constrained Baseline `libx264` + Rust `AvPacer` + `1,000 ms` `AudioRing` + live translucent `openh264` player overlay
  - Embedded `Roboto` + `NotoSansThai` (`OFL-1.1`) fonts with Thai tone-mark stacking

---

## Quick Start (Flashing & In-Car Setup)

### 1. Flash the SD Card Image
1. Build the ROM image (see [Build from Source](#build-from-source)) or grab your compiled `OPi-CP2AA-v0.8.20-orangepizero2.img`.
2. Flash it to a microSD card using **Rufus**, **Raspberry Pi Imager**, or **balenaEtcher**.
3. Insert the microSD card into the **Orange Pi Zero 2**, plug the **TP-Link UB500** into the USB-A port, and connect the **USB-C OTG port** to your car's wired CarPlay USB port.

### 2. First-Time Phone Pairing (Android — No App Needed)
1. Wait ~20–25 seconds until the **OPi-CP2AA Cockpit HUD** appears on your car screen.
2. On your Android phone, open **Bluetooth Settings** and pair with **`OPi-CP2AA`**.
3. To enable **in-car YouTube via Bluetooth Tethering**:
   - Enable **Settings → Hotspot & Tethering → Bluetooth tethering**.
   - In **Bluetooth → `OPi-CP2AA` → Details**, enable **Internet access** *(required on ColorOS / OPPO / OnePlus / Realme)*.
4. **Wireless Android Auto** starts automatically over the `5 GHz` Wi-Fi AP (`OPi-CP2AA`).
5. Tap Android Auto's native **Car / Exit icon** anytime to return to the OPi Cockpit HUD (YouTube, Display Presets, Diagnostics), and tap the floating **`◀ Android Auto`** pill to jump back into AA.

### 3. Web Remote & OTA Updates
Connect any phone or laptop to Wi-Fi **`OPi-CP2AA`** (password: `88888888`) and open:

```text
http://192.168.50.1
```

From the Web UI you can:
- Control YouTube (search, paste URL, play/pause, seek)
- Switch Wi-Fi band (`5 GHz` / `2.4 GHz`) or join a phone Wi-Fi hotspot (`Client Mode`)
- Upload Android Auto TLS certificates (`headunit.crt` / `headunit.key`)
- Inspect live health/BT PAN/audio telemetry & download logs
- Push **1-click ELF OTA updates** (`cp2aa-daemon`) without removing the SD card

---

## Build from Source

All cross-compilation (`aarch64-unknown-linux-gnu`, glibc 2.36) and Armbian image packaging run inside Docker.

### Prerequisites
- **Docker** (Linux, macOS, or Windows with Docker Desktop)
- **Rust `1.85+`** (for local `cargo test` / `cargo clippy`)

### Linux / macOS (`Makefile`)

```bash
# 1. Lint & run full unit test suite (269 tests)
make lint
make test

# 2. Cross-compile ARM64 cp2aa-daemon & cp2aa-ctl
make build-daemon

# 3. Build complete 3 GiB Armbian SD card image
make build-image

# 4. Deploy daemon OTA over Wi-Fi AP (192.168.50.1)
make deploy-ota
```

### Windows PowerShell (`scripts/cp2aa.ps1`)

```powershell
./scripts/cp2aa.ps1 lint
./scripts/cp2aa.ps1 test
./scripts/cp2aa.ps1 build-daemon
./scripts/cp2aa.ps1 fetch-aa-cert   # Fetches local dist/aa-cert/headunit.{crt,key} (gitignored)
./scripts/cp2aa.ps1 deploy-ota
```

### Fast ROM Repack (after base image exists)

```bash
docker run --rm --privileged -v "$(pwd):/work" -w /work opi-cp2aa-cross:v0813-gcc \
  bash scripts/repack-rom.sh dist/BASE.img dist/OPi-CP2AA-v0.8.20-orangepizero2.img /work
```

> **Android Auto TLS Certificates:** `dist/aa-cert/headunit.{crt,key}` are **never committed to git**. Run `./scripts/cp2aa.ps1 fetch-aa-cert` before building the ROM, or upload them later through the Web UI at `http://192.168.50.1`.

---

## Project Structure (For Contributors & Forks)

```text
opi-cp2aa/
├── crates/
│   ├── carplay-target/   # USB Gadget (05ac:12a8), iAP2, AirPlay RTSP/RTP, HID touch/mic
│   ├── aa-sink/          # Wireless/Wired Android Auto, GAL 1.7, HFP mSBC (libsbc), BT PAN
│   ├── bridge-core/      # Zero-copy H.264 frame router, AudioRing, shared telemetry state
│   └── cp2aa-daemon/     # Main daemon, 800×480 Living HUD, YouTube engine, Axum Web UI & OTA
├── os-image/
│   ├── build.sh          # Full Armbian 6.12.58 read-only appliance image builder
│   └── overlay/          # systemd units, udev/networkd rules (bnep0/UB500), hostapd, firmware
├── docker/               # Cross-compile (Rust + GCC for libsbc) & Armbian builder Dockerfiles
├── scripts/              # repack-rom.sh, verify-rom.sh, car-test.sh, cp2aa.ps1
└── docs/                 # Architecture, debugging, MG3 test checklist, roadmap, screenshots
```

### Ideas for Extending / Forking
- **Custom Car Model in HUD:** Replace `crates/cp2aa-daemon/assets/mg3-2019-*.jpg` with your own car's studio renders (`800×480` layout in `crates/cp2aa-daemon/src/hud.rs`).
- **Other H616 / Allwinner SBCs:** Adapt `os-image/build.sh` board target and `musb` OTG device paths in `crates/carplay-target/src/usb/role.rs`.
- **Other Head Units:** Capture AirPlay `/info` & `modesChanged` logs via `http://192.168.50.1` to tune resolution/DPI/telephony quirks for your car's infotainment unit.

---

## Documentation

- [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) — Hardware isolation, USB0 role switch, BT PAN, YouTube pipeline, and AA/CarPlay focus switching
- [`docs/DEBUGGING_GUIDE.md`](./docs/DEBUGGING_GUIDE.md) — BT Tethering troubleshooting, Wi-Fi band / client mode, `dev` mode (`192.168.66.1`), OTA, and logs
- [`docs/MG3_TESTING.md`](./docs/MG3_TESTING.md) — Real-car verification checklist
- [`docs/CALL_AUDIO_20261215.md`](./docs/CALL_AUDIO_20261215.md) — HFP / SCO wideband call audio architecture & engineering notes
- [`docs/PHASE2_ROADMAP.md`](./docs/PHASE2_ROADMAP.md) — Hardware boundaries and future directions

---

## License

Dual-licensed under either of:

- **MIT License** ([`LICENSE-MIT`](./LICENSE-MIT))
- **Apache License, Version 2.0** ([`LICENSE-APACHE`](./LICENSE-APACHE))

at your option. All Rust crates, vendored `google-libsbc` (`Apache-2.0`), and bundled fonts (`Roboto` `Apache-2.0`, `NotoSansThai` `OFL-1.1`) use permissive licenses (zero GPL/LGPL/AGPL Cargo dependencies). OS runtime utilities (`yt-dlp`, `deno`, `ffmpeg`, `bluez`, `wpa_supplicant`) are installed cleanly on the Armbian rootfs.
