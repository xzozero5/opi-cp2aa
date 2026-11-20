# OPi-CP2AA — Hardware Capabilities & Feature Evolution (`v0.6.1` -> `v0.7.0` -> `v0.8.5`)

This document records the hardware-verified radio/media boundaries on the **Orange Pi Zero 2 (`H616` / `UWE5622` / Armbian `6.12.58-current-sunxi64`)** and **2019 MG3 (`Desay SV AS22`)** that shaped `v0.6.1` (Phase 1 wired/TCP), `v0.7.0` (Phase 2 Companion APK), and **`v0.8.5` (`5 GHz ch 149` AA + Classic `0x260420` BT/`Privacy=off`/Unicast `addr_bt` Fix, Dual BT PAN `br-pan`/`bnep0` + Zero-Lag `CH_INPUT` + `Deno` YouTube Dark Theater & 4-Layer Thai/EN HUD)**.

---

## 1. Wireless Connectivity Evolution (`#7b` -> `v0.8.5`)

### Hardware Baseline (Verified on Board Logs & Kernel Config)
- **Bluetooth Controller (`hci0`):** `sprdbt_tty`, `uwe5622_bsp_sdio` (`chipid 0x2355b001`, firmware `MARLIN3_19B_W21.05.3`), `rfkill` unblocked, `bluetoothd`, `ControllerMode = bredr` (`Class = 0x260420`, `Privacy = off`), `CONFIG_BT_RFCOMM=m`, `CONFIG_BT_RFCOMM_TTY=y`, and `CONFIG_BT_BNEP=m` (`bnep` PAN). Single-antenna (`wifi_2355b001_1ant.ini`) radio shares `2.4 GHz` between Wi-Fi and BT; defaulting Wireless AA to `5 GHz ch 149` eliminates `2.4 GHz` RF contention. Note `sunxi_addr` `v1.0.9` masks bits `[1:0]` for Wi-Fi/Ethernet (`flag = 1`) but not Bluetooth (`flag = 0`), so `cp2aa-bt-addr-fix` normalizes `/sys/class/addr_mgt/addr_bt` (`(b0 & 0xFE) | 0x02`) pre-attach before `hciattach_opi` loads the address over VSC `0xFCA0`.
- **5 GHz Wi-Fi AP (`UWE5622`):** `fw_capa=0x120f7f` sets `SPRDWL_CAPA_5G=1` (1×1 VHT MCS 0–9). Country `TH` (`iw reg get`) exposes non-DFS **UNII-1 (`ch 36–48`, `17 dBm`)** and **UNII-3 (`ch 149–165`, `30 dBm`)** without `NO-IR` (`DFS_MASTER` omitted).
- **No Concurrent `AP+STA` (`SPRDWL_CAPA_AP_STA=0`):** Single `wlan0` interface cannot run `hostapd` AP and `wpa_supplicant` STA simultaneously.

### How `v0.8.5` Solves Internet Access Without Losing `wlan0` AP
- **Primary (Dual BT Tethering `br-pan`/`bnep0` + `5 GHz wlan0` AP simultaneously):** `cp2aa-bt-addr-fix` (`Before=aw859a-bluetooth.service`) guarantees a valid unicast `hci0` `BD_ADDR` so Linux `bnep_if_up()` (`eth_validate_addr()`) never fails with `-EADDRNOTAVAIL(99)`. `cp2aa-bt-init` runs post-`aw859a-bluetooth` (`1.5 s` settle after `hci0` attach, `MAC`-synced `br-pan`, clean `btmgmt --index 0 class 4 32`) alongside `/etc/modules-load.d/cp2aa-bt.conf` (`rfcomm` + `bnep`); `aa-sink::bt_wireless` exposes `HFP_HF` (`0x111E`), dials `[3s..30s]` `HFP_AG`/`HFP_HF` fast pocket reconnect, auto-trusts paired phones, registers inbound **`PANU` (`0x1115`)** on `br-pan` (`24-br-pan.{netdev,network}`), and runs outbound **`NAP`** (`[5, 10, 15, 30]` capped at `4` attempts while AA streams, resuming on AA exit/reconnect or `1 s`-debounced **`Retry BT Net`** / `nudge_bt_pan` with exact `bt_pan_last_error` + `bluetoothd` journal capture) onto `br-pan`/`bnep0` (`MTUBytes=1440`, `RouteMetric=200`) + IPv4 `FallbackDNS=1.1.1.1 8.8.8.8` + `/etc/nsswitch.conf` (`hosts: files dns`) while `wlan0` runs **`5 GHz ch 149` AP** (`192.168.50.1`, `2.4 GHz` fallback available).
- **Optional Hotspot Client Mode (`cp2aa-wifi-mode`):** Explicitly switches `wlan0` between `hostapd` AP (`set-ap`) and `wpa_supplicant` STA (`set-hotspot <ssid> [psk]`, `RouteMetric=100`) when higher Wi-Fi bandwidth from a phone/car router is preferred over BT PAN.

---

## 2. Media & Video Pipeline (`#7a` -> `v0.8.5`)

### Verified Hardware & Protocol Constraints
1. **AirPlay `type=110` (`DTS == PTS`, `bframes=0`) & Decode-Only VPU:** Each 128 B AirPlay `StreamHeader` carries one `u64` timestamp and `client.rs` enforces monotonic PTS; `CONFIG_VIDEO_SUNXI_CEDRUS=m` lacks H.264 encode, so `format_id == "18"` Baseline MP4 pass-through (`-c:v copy`) is essential on H616.
2. **PCM Audio (`type=100`):** `AS22` `GET /info` accepts LPCM `0x8000` (`48 kHz` stereo) only (`ffmpeg` outputs `-f s16le -ar 48000 -ac 2` over Unix socket).
3. **GOP Continuity:** Switching `VideoRing` sources cleanly on an IDR frame prevents broken P-frames across HUD <-> YouTube transitions (`VideoSource::Youtube` + wait-for-IDR gate).

### Evolution Across Branches
- **`release/v0.7` (`v0.7.0`):** Phone-side Android Companion APK (`0xC2AA` `:5290` Direct Cast + Screen Mirror Blackout).
- **`main` (`v0.8.5`):** Moves YouTube search (`curl -4` InnerTube + bounded `30 s` `yt-dlp --js-runtimes deno --force-ipv4` + `ExtractedMedia` LRU cache + HTTP `Date:` clock sync, non-blocking async thumbnails, smart `1.2s`/`5.5s` BT PAN wait), FLV/AVCC demuxing (`ffmpeg -rw_timeout 15000000` + audio flush), fast-wake `:5288` AA (`Condvar` + `SO_KEEPALIVE` + lossless `CH_INPUT` + `EventState` waker), `-1.8 s` cold-boot `role.rs` fix, unicast `addr_bt` BNEP fix, and Thai/English UI (`1 + 3` YouTube Hero Bento Main Home exit on Car icon + `[ ◀ Android Auto ]` return, `#0F0F0F` Dark YouTube Browse with instant Theater `Loading` -> Fullscreen launch, and 4-layer Thai Kedmanee / English QWERTY keyboard) completely onto the Orange Pi Zero 2 with **zero phone app**.

---

## 3. Future Post-`v0.8.5` Possibilities

- **Multi-phone Bluetooth profile switcher UI:** Select/forget among multiple paired phones directly on the Standby HUD and Web Remote.
- **USB-A Phone Tether Fallback:** Optional `ipheth` / RNDIS USB-A internet detection alongside `bnep0` and `wlan0` STA.
- **Custom Steering-Wheel Key Remapping:** Per-car configuration mapping HID Consumer/Telephony usages across CarPlay HUD, Android Auto, and YouTube transport actions.
