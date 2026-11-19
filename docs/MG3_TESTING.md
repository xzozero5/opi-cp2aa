# MG3 In-Car & Desk Testing Guide (`v0.7.0`)

Hardware verification workflow for **Orange Pi Zero 2 (`Allwinner H616`)** -> **2019 MG3 (`Desay SV AS22`)** + **Android Phone**.

---

## 1. Flashing & Pre-Car Setup (`v0.7.0`)

1. Flash `dist/OPi-CP2AA-v0.7.0-orangepizero2.img.xz` (after `xz -dk` decompressing to `.img`; verify `.sha256` first).
2. Confirm `/boot/cp2aa-mode.txt` is `carplay`.
3. Power the board on a steady `5 V >= 2 A` supply, connect to Wi-Fi **`OPi-CP2AA`** (`88888888`), and open **`http://192.168.50.1/`**:
   - Confirm **`v0.7.0`**, H616 thermal telemetry, and **`AA TLS Cert: Installed ✓`** (if missing, run
     `./scripts/cp2aa.ps1 setup-aa-cert` or upload `headunit.{crt,key}` in Web UI).
   - Tap **`Download Companion APK`** (`http://192.168.50.1/api/companion.apk`) on your Android phone and install
     **`CP2AA Companion`** (`v0.7.0`).

---

## 2. Standby `800×480` HUD Acceptance (`USB-C -> MG3 CarPlay USB`)

1. CarPlay tile activates on `AS22`; enter CarPlay -> verify crisp **`800×480` Standby HUD** showing `CP2AA`,
   live `2.4G` / `5G` + `BT` status, SSID, H616 `°C`, and QR code card.
2. Verify **Day/Night** switching (car headlights on/off), **QR toggle** (`Wi-Fi` | `Web UI`), **Display Preset**
   (`800×480@30` -> `1280×720@30` -> `1280×720@60`), **System Diagnostics** (`Save Snapshot` + **`Wi-Fi Band (2.4G / 5G)`**
   toggle + `Done`), and 2-tap **Restart Bridge** confirmation window.

---

## 3. Wired Android Auto Acceptance (`USB-A -> Android Phone`)

1. Plug Android phone into USB-A -> HUD hands over smoothly to live Android Auto projection (zero H.264 corruption).
2. Test taps + drags, 48 kHz audio, car microphone (`speechRecognition`), steering-wheel media keys, MG3 `Home/Radio` ->
   `CarPlay` switching (`Take`/`Untake`), and unplug recovery back to the Standby HUD.

---

## 4. Wireless Android Auto (`BT RFCOMM + 5 GHz`) Acceptance

1. Unplug USB-A from the phone. Switch AP band to **`5 GHz`** via HUD Diagnostics or Web UI (`ch 149` / `36`) and rejoin **`OPi-CP2AA`** if prompted.
2. Pair phone Bluetooth to **`OPi-CP2AA`** -> confirm `JustWorks` pairing completes without PIN errors and `aa-sink`
   bootstraps wireless AA into TCP `:5288`, bringing Android Auto onto the MG3 screen wirelessly with touch + audio + mic.

---

## 5. YouTube & Direct Cast (`CP2AA Companion`, `:5290`) Acceptance

### Mode 1: Pocket Screen-Off YouTube Cast
1. Keep phone connected to `OPi-CP2AA` Wi-Fi with mobile data (`4G/5G`) active.
2. In **YouTube** app, tap **Share -> `CP2AA Companion`** (or search/paste URL inside `CP2AA Companion` or Web UI
   **YouTube & Direct Cast Controller**).
3. Verify video + `48 kHz` stereo audio preempt the MG3 screen cleanly; **press phone Power button to turn screen OFF and lock phone** -> confirm smooth playback continues with zero stalls!
4. Tap MG3 touchscreen / steering-wheel media keys (`-10s` / `Play-Pause` / `+10s`) and confirm instant response; tap **Stop** -> confirm clean return to Android Auto (if active) or Standby HUD.

### Mode 2: Screen Mirror + OLED Blackout + Accessibility Touch-Back
1. Enable **`CP2AA Touch-Back`** in Android Accessibility settings.
2. In `CP2AA Companion`, tap **Screen Mirror + OLED Blackout** and accept `MediaProjection`.
3. Confirm `#000000` blackout curtain engages on the phone while mirrored content + audio play on the MG3 screen, and tapping the MG3 touchscreen dispatches taps back into the mirrored phone app.

---

## 6. Collecting Logs & Rollback

* **Preferred (Wi-Fi):** `http://192.168.50.1/` -> **`Download .log bundle`** (or `Export logs to SD boot` -> `/boot/CP2AA-TEST/`).
* **Offline Windows SD Extraction (100% Read-Only):** Never run `chkdsk /f` or write to `E:`. Dump Partition 3 read-only in Python (`\\.\GLOBALROOT\Device\Harddisk1\Partition3`, `67,108,864 B`) and extract via `e2fsck -fy` + `debugfs`.
* **Rollback:** `ssh root@192.168.50.1 cp2aa-ctl ota-rollback` (or flash preserved `dist/OPi-CP2AA-v0.6.0-orangepizero2.img.xz` if needed).
