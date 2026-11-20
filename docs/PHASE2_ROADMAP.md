# OPi-CP2AA — Hardware Capabilities & Feature Evolution (`v0.6.1` -> `v0.7.0` -> `v0.8.1`)

This document records the hardware-verified radio/media boundaries on the **Orange Pi Zero 2 (`H616` / `UWE5622` / Armbian `6.12.58-current-sunxi64`)** and **2019 MG3 (`Desay SV AS22`)** that shaped `v0.6.1` (Phase 1 wired/TCP), `v0.7.0` (Phase 2 Companion APK), and **`v0.8.1` (Classic Car BT `0x240420`/`0x111E`, Zero-App BT Tethering + Built-in `Deno`-backed YouTube)**.

---

## 1. Wireless Connectivity Evolution (`#7b` -> `v0.8.1`)

### Hardware Baseline (Verified on Board Logs & Kernel Config)
- **Bluetooth Controller (`hci0`):** `sprdbt_tty`, `uwe5622_bsp_sdio` (`chipid 0x2355b001`, firmware `MARLIN3_19B_W21.05.3`), `rfkill` unblocked, `bluetoothd`, `ControllerMode = bredr` (`Class = 0x240420`), `CONFIG_BT_RFCOMM=m`, `CONFIG_BT_RFCOMM_TTY=y`, and `CONFIG_BT_BNEP=m` (`bnep` PAN).
- **5 GHz Wi-Fi AP (`UWE5622`):** `fw_capa=0x120f7f` sets `SPRDWL_CAPA_5G=1` (1×1 VHT MCS 0–9). Country `TH` (`iw reg get`) exposes non-DFS **UNII-1 (`ch 36–48`, `17 dBm`)** and **UNII-3 (`ch 149–165`, `30 dBm`)** without `NO-IR` (`DFS_MASTER` omitted).
- **No Concurrent `AP+STA` (`SPRDWL_CAPA_AP_STA=0`):** Single `wlan0` interface cannot run `hostapd` AP and `wpa_supplicant` STA simultaneously.

### How `v0.8.1` Solves Internet Access Without Losing `wlan0` AP
- **Primary (`bnep0` Bluetooth Tethering + `wlan0` AP simultaneously):** `cp2aa-bt-init` runs `After=bluetooth.service aw859a-bluetooth.service` alongside `/etc/modules-load.d/cp2aa-bt.conf` (`rfcomm` + `bnep`); `aa-sink::bt_wireless` exposes `HFP_HF` (`0x111E`) + Wireless AA SPP (`PublicBrowseRoot` `0x1002`), auto-trusts paired phones, and calls `Network1.Connect("nap")` strictly on connected NAP-capable devices (`bnep0` via `25-bnep.network`, `RouteMetric=200`) + `/etc/nsswitch.conf` (`hosts: files dns`) while keeping `wlan0` in `hostapd` AP mode (`192.168.50.1`).
- **Optional Hotspot Client Mode (`cp2aa-wifi-mode`):** Explicitly switches `wlan0` between `hostapd` AP (`set-ap`) and `wpa_supplicant` STA (`set-hotspot <ssid> [psk]`, `RouteMetric=100`) when higher Wi-Fi bandwidth from a phone/car router is preferred over BT PAN.

---

## 2. Media & Video Pipeline (`#7a` -> `v0.8.1`)

### Verified Hardware & Protocol Constraints
1. **AirPlay `type=110` (`DTS == PTS`, `bframes=0`) & Decode-Only VPU:** Each 128 B AirPlay `StreamHeader` carries one `u64` timestamp and `client.rs` enforces monotonic PTS; `CONFIG_VIDEO_SUNXI_CEDRUS=m` lacks H.264 encode, so `format_id == "18"` Baseline MP4 pass-through (`-c:v copy`) is essential on H616.
2. **PCM Audio (`type=100`):** `AS22` `GET /info` accepts LPCM `0x8000` (`48 kHz` stereo) only (`ffmpeg` outputs `-f s16le -ar 48000 -ac 2` over Unix socket).
3. **GOP Continuity:** Switching `VideoRing` sources cleanly on an IDR frame prevents broken P-frames across HUD <-> YouTube transitions (`VideoSource::Youtube` + wait-for-IDR gate).

### Evolution Across Branches
- **`release/v0.7` (`v0.7.0`):** Phone-side Android Companion APK (`0xC2AA` `:5290` Direct Cast + Screen Mirror Blackout).
- **`main` (`v0.8.1`):** Moves YouTube search (`youtubei/v1/search` + `yt-dlp --js-runtimes deno` with `/usr/local/bin/deno` + offline fast-fail), JPEG thumbnails (`zune-jpeg`), FLV/AVCC demuxing (`ffmpeg`), and Thai/English UI (`NotoSansThai` `OFL-1.1`) completely onto the Orange Pi Zero 2 — requiring **zero phone app** while switching smoothly between Android Auto (`VIDEO_FOCUS_NATIVE`) and YouTube (`[ ◀ Android Auto ]`).

---

## 3. Future Post-`v0.8.1` Possibilities

- **Multi-phone Bluetooth profile switcher UI:** Select/forget among multiple paired phones directly on the Standby HUD and Web Remote.
- **USB-A Phone Tether Fallback:** Optional `ipheth` / RNDIS USB-A internet detection alongside `bnep0` and `wlan0` STA.
- **Custom Steering-Wheel Key Remapping:** Per-car configuration mapping HID Consumer/Telephony usages across CarPlay HUD, Android Auto, and YouTube transport actions.
