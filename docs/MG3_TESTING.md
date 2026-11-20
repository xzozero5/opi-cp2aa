# MG3 In-Car & Desk Testing Guide (`v0.8.1`)

Hardware verification workflow for **Orange Pi Zero 2 (`Allwinner H616`)** -> **2019 MG3 (`Desay SV AS22`)** + **Android Phone** (Zero Phone App Needed).

---

## 1. Flashing & Pre-Car Setup (`v0.8.1`)

1. Flash `dist/OPi-CP2AA-v0.8.1-orangepizero2.img.xz` (after `xz -dk` decompressing to `.img`; verify `.sha256` first).
2. Confirm `/boot/cp2aa-mode.txt` is `carplay`.
3. **One-Time Forget `OPi-CP2AA` (Important if previously paired to `v0.8.0`):** On your Android phone, open *Settings -> Connected devices / Bluetooth -> `OPi-CP2AA` -> Forget / Unpair*. Leaving an old `v0.8.0` bond cached keeps Android's stale `0x240408` Headphones icon and `0x111F` HFP AG SDP cache instead of refreshing **`Class = 0x240420` (Car)** and **`HFP_HF` (`0x111E`)**.
4. Enable **Bluetooth Tethering** on your Android phone (*Settings -> Network / Hotspot -> Bluetooth tethering*).
5. Power the board on a steady `5 V >= 2 A` supply (note clean cold boot no longer burns `~1.8 s` in spurious USB0 host recovery):
   - Pair phone Bluetooth to **`OPi-CP2AA`** (`JustWorks`, Classic BR/EDR): confirm the phone displays a **Car icon** (not Headphones) and `Call audio` (`HFP_HF`) + `Internet access` (`PAN`) toggles.
   - Connect to Wi-Fi **`OPi-CP2AA`** (`88888888`) and open **`http://192.168.50.1/`**: confirm **`v0.8.1`**, H616 thermal telemetry, **`AA TLS Cert: Installed ✓`** (upload `headunit.{crt,key}` if absent), and **`BT PAN (bnep0)`** coming online cleanly.
   - Optionally over SSH (`root` / `cp2aa`), confirm `mount` shows **`overlay` on `/`** (`overlayroot=tmpfs`), **`/boot` mounted `ro`**, `/etc/nsswitch.conf` `hosts: files dns`, `/usr/local/bin/deno` present, and **`cp2aa-wifi-mode status`** JSON reports `bnep_up` + `online`.

---

## 2. Thai + English `800×480` Standby HUD & `SoftUsbReset` Acceptance (`USB-C -> MG3`)

1. Enter CarPlay on `AS22` -> verify crisp **`800×480` Standby HUD** showing **`YouTube`** (`Built-in Video`), `2.4G` / `5G` + `BT` status, `bnep0` state, SSID, H616 `°C`, and QR toggle (`Wi-Fi` | `Web UI`).
2. Verify **Day/Night** switching, **Display Preset** cycling, **System Diagnostics** (`[ Update YouTube ]`, `BT PAN bnep0`, `Wi-Fi Band`, `Save Snapshot`), and **2-tap Restart Bridge** (`SoftUsbReset` recovers cleanly back to CarPlay HUD without hanging at `AwaitRoleSwitch`).

---

## 3. Wired & Wireless Android Auto + Native Car-Icon Exit (`v0.8.1`)

1. **Wired (`USB-A`) & Wireless (`Classic BT HFP_HF 0x111E + RFCOMM + 5 GHz`):** Verify AA launches onto `AS22` (`100%` of screen touches pass straight to AA with zero corner-gesture interference), audio (`48 kHz`), car mic (`speechRecognition`), and steering-wheel media keys (and verify pocket auto-reconnect when Bluetooth connects).
2. **Car-Icon Exit (`VIDEO_FOCUS_NATIVE`):** Tap Android Auto's native **Car / Exit** icon on the MG3 screen:
   - Confirm AA exits smoothly to the `800×480` YouTube HUD (`state == "native_paused"`), AA TLS stays connected, `bt_wireless` does NOT fight/re-dial AA over YouTube, and the floating translucent **`[ ◀ Android Auto ]`** pill renders on Home / Browse / Keyboard / Overlay.
3. **Return Bubble (`VIDEO_FOCUS_PROJECTED`):** Tap **`[ ◀ Android Auto ]`** -> confirm YouTube stops cleanly and live Android Auto projection resumes immediately!

---

## 4. Built-in YouTube Engine (HUD + Web Remote, Zero Companion App)

1. From the HUD **YouTube** card (or Web Remote `http://192.168.50.1/`):
   - Search Thai and English queries (verify clean **`NotoSansThai` + `Roboto`** rendering across `2×2` video cards with `144×81` thumbnails) and launch playback.
2. Confirm **`360p Zero-Copy` (`format 18`)** starts cleanly over **`bnep0`**, plays video + `48 kHz` stereo audio (muting AA phone music cleanly), and supports **`5 s` Translucent Player Overlay** (`Play/Pause`, `-15s`, `+15s`, `Search`, `Full Screen`, `Auto`/`360p`/`480p`, and **`[ ◀ Android Auto ]`**) with zero black-flash/P-frame glitch on overlay <-> fullscreen transitions.
3. Test tapping anywhere in Fullscreen to bring back the `5 s` overlay, test MG3 steering-wheel media keys, and optionally verify Web Remote **Wi-Fi Hotspot Client** mode (`set-hotspot` -> `set-ap`).

---

## 5. Collecting Logs & Rollback

* **Preferred (Wi-Fi):** `http://192.168.50.1/` -> **`Download .log bundle`** (or `Export logs to SD boot` -> `/boot/CP2AA-TEST/`).
* **Offline Windows SD Extraction (100% Read-Only):** Never run `chkdsk /f` or write to `E:`. Dump Partition 3 read-only in Python (`\\.\GLOBALROOT\Device\Harddisk1\Partition3`) and extract via `e2fsck -fy` + `debugfs`.
* **Rollback:** `ssh root@192.168.50.1 cp2aa-ctl ota-rollback` (or flash preserved `dist/OPi-CP2AA-v0.7.0-orangepizero2.img.xz` / `v0.6.1`).
