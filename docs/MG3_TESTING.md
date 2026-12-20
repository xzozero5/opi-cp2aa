# v0.8.14 mSBC call test

Forget/re-pair OPi-CP2AA once to refresh cached wideband HFP features. Select the Bluetooth car route. Test a normal phone call and Discord for at least 30 seconds in each direction. Confirm logs select codec 2 and report valid mSBC RX frames plus nonzero microphone TX. CVSD selection still uses the controller path that was unusable in the v0.8.13 evidence. This software candidate needs hardware acceptance.

# MG3 In-Car & Desk Testing Guide (`v0.8.14` candidate)

## v0.8.13 call audio and stutter evidence

The v0.8.14 candidate retains the v0.8.13 telemetry below and adds software mSBC. A passing image check does not establish in-car audio acceptance.

1. Verify the Web status version is 0.8.14. During a normal phone call, select OPi-CP2AA as the phone audio route. Have the remote caller speak while confirming car-speaker output, then speak toward the car microphone and have the remote caller confirm the return audio. Keep the call for at least 30 seconds. Repeat with Discord and repeat after hanging up/reconnecting.
2. Play YouTube at 360p and 480p, then pause/resume and seek. Note approximate clock times of visible stutters, freezes, unexpected disconnections and whether sound also stops. The signed-URL startup rejection now has a single yt-dlp fallback; playback success still depends on the upstream service and network.
3. Logs collect automatically on `/data`: `CP2AA-HEALTH.log` (+ `.previous`), daemon, CarPlay, USB snapshots and USBMON. Health records boot ID/kernel uptime to survive wall-clock correction, network byte/error/drop counters, Wi-Fi station retry/rate/signal, CPU/memory/temperature, USB enumeration and pipeline queue state. No conversation payload is recorded. Current plus previous health files are capped at 4 MiB total.
4. Download the Web diagnostic log bundle after reproducing, or run `./scripts/cp2aa.ps1 export-logs` while connected to the board. Explicit export copies health logs as `health.log` and `health.previous.log` into `CP2AA-TEST`. Removing the card also preserves `/data` logs for read-only extraction; no manual export is required for that method.
5. Correlate `youtube: input starvation; rebuffering` with health network counters/CPU; `video: no frame available for car delivery` with source/queue and intentional pauses; `VIDEO transport write slow` with USB/NCM status and USBMON completions. Static AA screens or source changes can naturally have frame gaps. Health sampling cannot capture the final instant of an abrupt power cut; existing synchronized USB fault snapshots remain useful.

Wireless AA video enters the board over Wi-Fi (wired AA uses USB-A). CarPlay video/audio travels to the head unit over USB0 NCM. Bluetooth carries HFP call audio and optional PAN internet; YouTube downloaded through PAN can be bandwidth constrained, but the old logs do not prove this caused the reported stutter.

## Historical v0.8.5 baseline

Hardware verification workflow for **Orange Pi Zero 2 (`Allwinner H616`)** -> **2019 MG3 (`Desay SV AS22`)** + **Android Phone** (Zero Phone App Needed).

---

## 1. Flashing & Pre-Car Setup (`v0.8.5`)

1. Flash `dist/OPi-CP2AA-v0.8.5-orangepizero2.img.xz` (after `xz -dk` decompressing to `.img`; verify `.sha256` first).
2. Confirm `/boot/cp2aa-mode.txt` is `carplay`.
3. **One-Time Forget `OPi-CP2AA` (Important if previously paired to `v0.8.0`/`v0.8.1` or an affected `v0.8.2`/`v0.8.3` multicast `addr_bt` board):** On your Android phone, open *Settings -> Connected devices / Bluetooth -> `OPi-CP2AA` -> Forget / Unpair* so Android refreshes the corrected unicast **`BD_ADDR`** (`cp2aa-bt-addr-fix`), **`Class = 0x260420` (Car Audio + Networking)**, and **`HFP_HF` (`0x111E`)**. Also **Forget saved `OPi-CP2AA` in Android Wi-Fi** after debugging so OS Wi-Fi auto-join doesn't contend with AA's `WifiNetworkSpecifier`.
4. **Enable BOTH Phone BT Tethering Controls (OPPO / ColorOS tip):**
   - Enable **Bluetooth Tethering** (*Settings -> Network / Hotspot -> Bluetooth tethering*).
   - After pairing `OPi-CP2AA`, open *Bluetooth -> `OPi-CP2AA` device details* and verify **Internet access** (*"Allow internet access"*) alongside **Call audio** is toggled **ON**.
5. Power the board on a steady `5 V >= 2 A` supply (note clean cold boot skips spurious USB0 host recovery `-1.8 s` and `udev-settle`):
   - Pair phone Bluetooth to **`OPi-CP2AA`** (`JustWorks`, Classic BR/EDR): confirm the phone shows a **Car icon** (not Headphones) with `Call audio` (`HFP`) + `Internet access` (`PAN` via `br-pan` or `bnep0`).
   - Connect to Wi-Fi **`OPi-CP2AA`** (`88888888`, defaults to **`5 GHz ch 149`**; switch via `cp2aa-wifi-band set 2.4g` or Web UI if needed) and open **`http://192.168.50.1/`**: confirm **`v0.8.5`**, H616 thermal telemetry, **`AA TLS Cert: Installed ✓`** (upload `headunit.{crt,key}` if absent), and **`BT PAN (br-pan / bnep0)`** coming online cleanly (or tap **`Retry Bluetooth Tethering`** if you enabled phone tethering after boot).
   - Optionally over SSH (`root` / `cp2aa`), confirm `mount` shows **`overlay` on `/`** (`overlayroot=tmpfs`), **`/boot` mounted `ro`**, `/etc/nsswitch.conf` `hosts: files dns`, `/usr/local/bin/deno` present, and **`cp2aa-wifi-mode status`** JSON reports `bnep_up` + `online`.

---

## 2. Thai + English `800×480` Standby HUD & `SoftUsbReset` Acceptance (`USB-C -> MG3`)

1. Enter CarPlay on `AS22` -> verify crisp **`800×480` Standby HUD** featuring the **`1 + 3` YouTube Hero Bento** (`496×196` Crimson Hero Banner + **`CAR THEATRE`** emblem + **`Browse & Watch`** CTA above compact **`Display`**, **`Health`**, **`Restart`** tiles), `5G` / `2.4G` + `BT` status, `br-pan`/`bnep0` state, SSID, H616 `°C`, and QR toggle (`Wi-Fi` | `Web UI`).
2. Verify **Day/Night** switching, **Display Preset** cycling (non-blocking background save), **System Diagnostics** (`[ Update YouTube ]`, `BT PAN` / `Retry BT Net`, `Wi-Fi Band`, `Save Snapshot`), and **2-tap Restart Bridge** (`SoftUsbReset` recovers cleanly back to CarPlay HUD without hanging at `AwaitRoleSwitch`).

---

## 3. Wired & Wireless Android Auto + Native Car-Icon Exit (`v0.8.5`)

1. **Wired (`USB-A`) & Wireless (`Classic BT HFP + RFCOMM + 5 GHz ch 149`):** Verify AA launches onto `AS22` smoothly (`-0.9 s` faster TCP accept, no 2.4 GHz BT/Wi-Fi RF contention, instant lossless `CH_INPUT` touches with zero dropped `Up` edges), audio (`48 kHz`), car mic (`speechRecognition`), and steering-wheel media keys (and verify fast `[3s..30s]` `HFP_AG`/`HFP_HF` pocket auto-reconnect across car restarts).
2. **Car-Icon Exit (`VIDEO_FOCUS_NATIVE`) -> OPi Main Home Screen:** Tap Android Auto's native **MG / Car / Exit** icon on the screen:
   - Confirm AA pauses cleanly (`state == "native_paused"`, TLS stays connected) and opens **OPi's Main Home screen (`HudPage::Main`)** (showing the **YouTube Hero Banner**, **`Display`**, **`Health`**, **`Restart`**, Wi-Fi/WebUI QR, plus **`[ ◀ Android Auto ]`** pill — NOT jumping straight into YouTube!).
   - Also verify tapping **`YouTube`** card passively nudges BT PAN without wiping backoff (`Retry BT Net` banner prioritizes `bt_pan_last_error` + OPPO setup hint without trapping `Now Playing` overlay).
3. **Return Bubble (`VIDEO_FOCUS_PROJECTED`):** Tap **`[ ◀ Android Auto ]`** -> confirm YouTube stops cleanly and live Android Auto projection resumes immediately!

---

## 4. Built-in YouTube Engine (HUD + Web Remote, Zero Companion App)

1. From the HUD **YouTube** card (or Web Remote `http://192.168.50.1/`):
   - Browse the full-screen `#0F0F0F` Dark YouTube grid (`2×2` `184×104` rounded cards, Thai/EN filter chips), search Thai and English queries on the 4-layer **Thai (`Kedmanee` Normal/Shift) + English (`QWERTY` Normal/Shift)** `4×12` keyboard (verify clean **`NotoSansThai` + `Roboto`** rendering including stacked upper vowels/tone marks), and tap a card to enter instant **Theater `Loading`** -> live Fullscreen playback.
2. Confirm **`360p Zero-Copy` (`format 18`)** starts cleanly over **`br-pan` / `bnep0`**, plays video + `48 kHz` stereo audio (muting AA phone music cleanly), and supports **`5 s` Translucent Cinema Overlay** (`Play/Pause`, `-15s`, `+15s`, `Search`, `[ ▶ เต็มจอ ]`, `Auto`/`360p`/`480p`, and **`[ ◀ Android Auto ]`**) with zero black-flash/P-frame glitch on overlay <-> fullscreen transitions.
3. Test tapping anywhere in Fullscreen to bring back the `5 s` overlay, test MG3 steering-wheel media keys, and optionally verify Web Remote **Wi-Fi Hotspot Client** mode (`set-hotspot` -> `set-ap`).

---

## 5. Collecting Logs & Rollback

* **Preferred (Wi-Fi):** `http://192.168.50.1/` -> **`Download .log bundle`** (or `Export logs to SD boot` -> `/boot/CP2AA-TEST/`).
* **Offline Windows SD Extraction (100% Read-Only):** Never run `chkdsk /f` or write to `E:`. Dump Partition 3 read-only in Python (`\\.\GLOBALROOT\Device\Harddisk1\Partition3`) and extract via `e2fsck -fy` + `debugfs`.
* **Rollback:** `ssh root@192.168.50.1 cp2aa-ctl ota-rollback` (or flash preserved `dist/OPi-CP2AA-v0.7.0-orangepizero2.img.xz` / `v0.6.1`).
