# OPi-CP2AA — Hardware Capabilities & Phase 2 Engineering Notes

This document records hardware-verified radio/media boundaries on the **Orange Pi Zero 2 (`H616` / `UWE5622` / Armbian `6.12.58-current-sunxi64`)** and **2019 MG3 (`Desay SV AS22`)**, showing how **`v0.7.0`** solved `#7b` (Wireless AA) and `#7a` (YouTube & Direct Cast) and what optional future work remains.

---

## 1. `#7b` — Wireless Android Auto (Implemented in `v0.7.0`)

### Hardware Baseline (Verified on Board Logs & Kernel Config)
- **Bluetooth Controller (`hci0`):** `sprdbt_tty`, `uwe5622_bsp_sdio` (`chipid 0x2355b001`, firmware `MARLIN3_19B_W21.05.3`), unblocked `rfkill`, `bluetoothd`, `CONFIG_BT_RFCOMM=m`, `CONFIG_BT_RFCOMM_TTY=y`.
- **5 GHz Wi-Fi AP (`UWE5622`):** `fw_capa=0x120f7f` sets `SPRDWL_CAPA_5G=1` (1×1 VHT MCS 0–9). Country `TH` (`iw reg get`) exposes non-DFS **UNII-1 (`ch 36–48`, `17 dBm`)** and **UNII-3 (`ch 149–165`, `30 dBm`)** without `NO-IR`. DFS (`ch 52–144`) is skipped because `DFS_MASTER` / `11h.o` are disabled.

### `v0.7.0` Architecture
- `os-image`: `cp2aa-bt-init` + `bluetooth.service` (`--noplugin=sap,vcp,mcp,bap`, `JustWorksRepairing=always`) + `cp2aa-wifi-band` (`2.4g` `ch 6` <-> `5g` `ch 149 | 36` updating `/data/wifi.conf` & restarting `hostapd@wlan0`).
- `aa-sink::bt_wireless`: Registers BlueZ `org.bluez.Agent1` (`NoInputNoOutput`) and `org.bluez.Profile1` for Android Auto Wireless (`4de17a00-52cb-11e6-bdf4-0800200c9a66`) and HFP AG (`0000111f-...`), reading live `/run/cp2aa/hostapd-wlan0.conf` + `/sys/class/net/wlan0/address` and handing straight into TCP `:5288`.

---

## 2. `#7a` — YouTube Video & Audio Casting (Implemented in `v0.7.0`)

### Verified Hardware & Protocol Constraints
1. **AirPlay `type=110` (`DTS == PTS`, `bframes=0`) & Decode-Only VPU:** Each 128 B AirPlay `StreamHeader` carries one `u64` timestamp and `client.rs` enforces monotonic PTS; meanwhile `CONFIG_VIDEO_SUNXI_CEDRUS=m` (`sunxi-cedrus`) has no H.264 encoder, and software H.264 transcoding on H616 wastes CPU/thermals.
2. **PCM Audio (`type=100`):** `AS22` `GET /info` accepts LPCM `0x8000` (`48 kHz` stereo) only.
3. **No Concurrent `AP+STA` on `UWE5622` (`SPRDWL_CAPA_AP_STA=0`):** Single Wi-Fi interface serves `wlan0` AP cleanly while `cdc_ncm` remains isolated in policy `table 100`.

### How `v0.7.0` Solves All Three Cleanly (`android-companion` + `cast.rs` `:5290`)
- Instead of pulling video segments across limited `/data` (`64 MiB`) or transcoding on the H616, **`CP2AA Companion`** (`com.opicp2aa.companion`, Apache-2.0/MIT) uses Android's hardware `MediaCodec` (`KEY_MAX_B_FRAMES = 0`, Baseline profile) + `Media3 ExoPlayer` / `AudioPlaybackCapture` (`48 kHz` stereo `s16le` PCM) bound over **Dual-Network (`TRANSPORT_CELLULAR` + `TRANSPORT_WIFI`)**, streaming lightweight `0xC2AA` packets over `192.168.50.1:5290` with **Mode 1 (Screen-Off YouTube)** and **Mode 2 (Mirror + `#000000` Blackout + Accessibility Touch-Back)**.
- On the board, `cp2aa-daemon::cast` switches `VideoRing` cleanly (`VideoSource::DirectCast`), normalizes NALs zero-transcode, pushes `48 kHz` PCM into `AudioRing`, forwards MG3 touches/media keys back to `:5290`, and restores Android Auto or the Standby HUD on stop.

---

## 3. Future Post-`v0.7.0` Possibilities

- **Multi-phone Bluetooth profile switcher UI:** Select/forget among multiple paired phones directly on the Standby HUD and Web UI.
- **Standby Board-Native `bframes=0` HLS / Relay Mode:** Optional phone-free RAM-buffered `symphonia` AAC-LC + Baseline H.264 player using BT PAN (`CONFIG_BT_BNEP=m`) or USB-A tether (`CONFIG_USB_IPHETH=m`, `CONFIG_MT76x2U=m`, `CONFIG_RTL8821CU=m`, `CONFIG_RTW88_8822CU=m`) for standalone URL casting without the Companion app.
- **Custom Steering-Wheel Key Remapping:** Per-car configuration mapping HID Consumer/Telephony usages across CarPlay HUD, Android Auto, and Direct Cast seek/skip actions.
