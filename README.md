# OPi-CP2AA

Open-source **CarPlay-in to Wired & Wireless Android Auto + Direct Media Cast bridge** (`MIT OR Apache-2.0`) for **Orange Pi Zero 2 (Allwinner H616)** and wired-CarPlay head units (wired CarPlay bridge hardware-proven continuously on **2019 MG3 Desay SV `AS22`** + **OPPO Find N6**).

Running on a power-cut-safe **Armbian `6.12.58` read-only rootfs** (`overlayroot=tmpfs` + journaled `/data`), `OPi-CP2AA` (`v0.7.0`) projects an interactive **OEM `800×480` Standby HUD**, switches seamlessly to **Wired or Wireless Android Auto** (`Bluetooth RFCOMM` + `2.4 / 5 GHz` Wi-Fi AP), and includes an open-source **Android Companion APK** for **screen-off YouTube casting** and **OLED-blackout screen mirroring** with zero live H.264 transcoding on the H616.

---

## Hardware & Features (`v0.7.0`)

- **SBC:** Orange Pi Zero 2 (`Allwinner H616` Quad-A53, `1 GB` DDR3, `UWE5622` / `AW859A` Wi-Fi + Bluetooth)
- **Head-Unit Side (`carplay-target`):**
  - ConfigFS + FunctionFS multi-config USB peripheral gadget (`05ac:12a8`), software OTG `musb` -> `ehci0` role switch (`usb0`), and isolated `cdc_ncm` link-local + DHCPv4 (`table 100`, `wlan0` never disturbed)
  - Full-duplex iAP2 (`DETECT`, `SYN/ACK` clamp, MFi 2.0C 20 B / 3.0 32 B auth + AIS §12->§13, `0xAE01` power updates)
  - AirPlay RTSP `:5000`/`:7000` client, zero-transcode Annex-B -> AVCC + AES-128-CTR video (`type=110`), `48 kHz` stereo S16BE audio + dynamic `24 kHz` car mic (`type=100`), `Take`/`Untake`/`Borrow` screen lifecycle, HID touch/NightMode/Consumer/Telephony inputs
- **Wired & Wireless Android Auto Sink (`aa-sink`):**
  - USB-A AOA2 host (`usb2..4`, strictly isolated from USB0) + TCP `:5288`/`:5277`, TLS 1.2 (`rustls`), GAL `1.7`, zero-copy H.264 pass-through (`bridge-core`), bidirectional `CH_MIC`, `CH_INPUT` touch + dynamic HID media keys
  - **Bluetooth RFCOMM Wireless Bootstrap (`bt_wireless.rs`):** BlueZ `JustWorks` agent + `Profile1` SPP (`4de17a00-52cb-11e6-bdf4-0800200c9a66` + HFP AG `0000111f-0000-1000-8000-00805f9b34fb`) delivering live AP SSID/key/BSSID and auto-connecting into TCP `:5288`
  - **Switchable `2.4 GHz / 5 GHz` Wi-Fi AP (`cp2aa-wifi-band`):** Switch cleanly between `2.4 GHz (ch 6)` and non-DFS `5 GHz (ch 149 / 36)` from the Standby HUD, Web UI, or CLI
- **YouTube & Direct Cast (`cp2aa-daemon::cast` + `android-companion/`):**
  - Lightweight `0xC2AA` TCP protocol on `192.168.50.1:5290` with clean 3-way arbitration (`TestPattern` / `AndroidAuto` / `DirectCast`) and car-touch / steering-wheel media-key return
  - **Android Companion (`com.opicp2aa.companion`, Apache-2.0/MIT clean-room):** Install straight from **`http://192.168.50.1/api/companion.apk`** (pre-baked into the `v0.7.0` image):
    - **Mode 1 — Pocket Screen-Off YouTube Cast:** Dual-network binding (`TRANSPORT_CELLULAR` for 4G/5G media download + `TRANSPORT_WIFI` for `:5290` casting to the board), `Media3 ExoPlayer` hardware `MediaCodec` H.264 Baseline (`bframes=0`) + `48 kHz` stereo PCM; keeps playing continuously even with the phone locked in a pocket, controllable via Android Share, Web UI Search/Controller, or car touchscreen (`-10s` / `Play-Pause` / `+10s`)
    - **Mode 2 — Screen Mirror + OLED Blackout:** `MediaProjection` + `AudioPlaybackCapture` + full-screen `#000000` AMOLED power-saving blackout curtain + `Cp2aaAccessibilityService` car-to-phone touch-back
- **Standby `800×480` HUD & Web UI (`http://192.168.50.1`):**
  - Day/Night auto-themed `800×480` HUD (`--test-pattern` / `--hud`) with `Wi-Fi` / `Web UI` QR toggle, **Connect Wireless**, **Display Preset** (`800×480@30` / `1280×720@30` / `1280×720@60`), **System Diagnostics** (incl. `Wi-Fi Band (2.4G / 5G)` toggle & snapshot trigger), and 2-tap **Restart Bridge**
  - Clean consumer Web UI with Wireless AA / Band toggle, Companion APK download, Direct Cast / YouTube search & transport controls, thermal readout, bounded wear-safe persistent logs (`<= 16.2 MiB`), 1-click ELF OTA upload, and collapsible R&D diagnostics

---

## Quick Start (Build & Deploy)

All Rust, Android APK, and Armbian OS builds run cleanly inside Docker:

```bash
# Rust format, lint, workspace tests, and ARM64 cross-compile (glibc 2.36)
make lint
make test
make build-daemon

# Build & sign Android Companion APK via docker/Dockerfile.android
make build-companion

# Build complete v0.7.0 Armbian SD card image (bakes cp2aa-daemon + cp2aa-companion.apk)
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

> **Note on Android Auto TLS Certificates & Keystores:** `dist/aa-cert/headunit.{crt,key}` and Android signing keystores (`*.keystore`, `*.jks`) are **never tracked in git**. Use `./scripts/cp2aa.ps1 fetch-aa-cert` (or upload via the Web UI) to populate `/data/aa/headunit.{crt,key}` locally before wired/wireless Android Auto.

---

## Installing the Android Companion APK

1. Flash `dist/OPi-CP2AA-v0.7.0-orangepizero2.img.xz` (or install `dist/cp2aa-companion.apk`).
2. Connect your Android phone to Wi-Fi **`OPi-CP2AA`** (`88888888`) and open **`http://192.168.50.1/`**.
3. Tap **`Download Companion APK`** (`GET /api/companion.apk`) to install **`CP2AA Companion`** cleanly from the board without external downloads.

---

## Documentation

- [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) — Hardware isolation, USB0 role switch, Bluetooth RFCOMM + `2.4/5 GHz` AP, `0xC2AA` Direct Cast, and Android Companion pipeline
- [`docs/DEBUGGING_GUIDE.md`](./docs/DEBUGGING_GUIDE.md) — Wireless AA + band switching, Companion dual-network (`Wi-Fi` + cellular) setup, `dev` mode (`192.168.66.1`), OTA updates, and logs
- [`docs/MG3_TESTING.md`](./docs/MG3_TESTING.md) — In-car verification checklist (`v0.7.0`: HUD, Wired AA, Wireless AA, Screen-Off YouTube Cast, Mirror + Blackout), log collection, and rollback
- [`docs/PHASE2_ROADMAP.md`](./docs/PHASE2_ROADMAP.md) — Hardware engineering boundaries (`UWE5622`, `sunxi-cedrus`, `AirPlay 210.81`) and post-`v0.7.0` ideas
- [`HANDOFF.md`](./HANDOFF.md) — Release/build verification status and hardware investigation log

---

## License

Dual-licensed under either of:

- **MIT License** ([`LICENSE-MIT`](./LICENSE-MIT))
- **Apache License, Version 2.0** ([`LICENSE-APACHE`](./LICENSE-APACHE))

at your option. All Rust crates, Android dependencies (`Media3 ExoPlayer`, `OkHttp`, `AndroidX`, `Coroutines`, `Material`), and bundled fonts use permissive `MIT`, `Apache-2.0`, `BSD-2-Clause`, `ISC`, or `Unicode-3.0` licenses (zero GPL/LGPL/AGPL dependencies).
