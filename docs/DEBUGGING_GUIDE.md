# OPi-CP2AA — Debugging Guide (`v0.8.1`)

Two ways in without Ethernet or UART:

| Where | Cable | Board address | Internet via |
|---|---|---|---|
| In the car (`AP` mode) | none (`OPi-CP2AA` Wi-Fi + BT) | `192.168.50.1` / `opi-cp2aa.local` | Phone **Bluetooth Tethering (`bnep0`)** (`RouteMetric=200`) |
| In the car (`Hotspot` mode) | external Wi-Fi router/hotspot | DHCP IP on hotspot (`mdns`) | Hotspot Wi-Fi (`wlan0` `RouteMetric=100`) |
| At the desk | USB-C cable (`dev` mode) | `192.168.66.1` | Laptop Wi-Fi as usual |

Default credentials: SSH `root` / `cp2aa`, Wi-Fi **`OPi-CP2AA`** / **`88888888`**, Bluetooth name **`OPi-CP2AA`**.

---

## 1. Zero-App Wireless Android Auto + Bluetooth Tethering (`bnep0`)

1. Enable **Bluetooth Tethering** (*Hotspot & Tethering -> Bluetooth tethering*) once in Android Settings.
2. Pair your Android phone with Bluetooth **`OPi-CP2AA`** (`Classic BR/EDR`, `Class = 0x240420` **Car Audio**, `JustWorks` auto-pairing, `PairableTimeout=0`).
   - *Upgrading from `v0.8.0`?* **Forget / Unpair `OPi-CP2AA` once** on your phone before pairing `v0.8.1` so Android drops any cached `0x240408` Headphones icon / `0x111F` SDP record and binds cleanly as a Car with `HFP_HF` (`0x111E`).
3. Every boot, `cp2aa-bt-init.service` (`After=bluetooth.service aw859a-bluetooth.service` + `/etc/modules-load.d/cp2aa-bt.conf`) loads `rfcomm` + `bnep`, enforces `bredr`/`0x240420` after `hci0` attaches, and `aa-sink::bt_wireless`:
   - exposes **`HFP_HF` (`0x111E`)** (with Car AT SLC `AT+BRSF`/`CIND`/`CMER`) + Wireless AA SPP (`4de17a00-52cb-11e6-bdf4-0800200c9a66`, `PublicBrowseRoot` `0x1002`), auto-trusts paired phones, and hands off cleanly to TCP `:5288`, AND
   - gates `Network1.Connect("nap")` strictly on **`Connected=true` NAP-capable devices** (`12 s` timeout, `15s -> 30s -> 60s` backoff) bringing up **`bnep0`** via `systemd-networkd` (`25-bnep.network`, `RouteMetric=200`) + `systemd-resolved` (`/etc/nsswitch.conf` `hosts: files dns`), sharing mobile data directly to the board while `wlan0` AP (`192.168.50.1`) runs simultaneously (`ConnectProfile(HFP_HF_UUID)` handles passive phone auto-reconnect without offline `NAP` paging collisions).
4. **Switching `2.4 GHz` <-> `5 GHz` (AP Mode):**
   - **Standby HUD Diagnostics** -> **Wi-Fi Band (2.4G / 5G)**, Web Remote **`http://192.168.50.1/`**, or SSH (`cp2aa-wifi-band set 5g 149` / `36` / `2.4g`; avoid DFS channels `52–144` on `UWE5622`).

---

## 2. Built-in YouTube Engine, Thai HUD & Optional Wi-Fi Hotspot Mode

1. **YouTube Playback (`cp2aa-daemon::youtube`, zero phone app):**
   - Open the **YouTube** tile on the CarPlay `800×480` HUD (or use any browser on **`http://192.168.50.1/`** -> YouTube Web Remote).
   - Quality defaults to `Auto` (`format_id == "18"` `360p` zero-copy over `bnep0` for low cellular/CPU load) and allows switching between `Auto`, `Smooth360p`, and `Sharp480p` in the `5 s` overlay.
   - Update `yt-dlp` anytime online via **Diagnostics -> `[ Update YouTube ]`** (or `POST /api/youtube/control` `{"cmd":"UpdateEngine"}` -> atomically updates `/data/bin/yt-dlp` without touching RO `/`).
2. **AA <-> YouTube Switching:**
   - Inside Android Auto, tap **AA's native Car / Exit icon** (`VIDEO_FOCUS_NATIVE`) to pause AA cleanly (keeping TLS alive) and open the YouTube HUD.
   - Tap the floating translucent **`[ ◀ Android Auto ]`** pill on the HUD/overlay to stop YouTube and jump straight back into AA (`VIDEO_FOCUS_PROJECTED`).
3. **Optional Wi-Fi Hotspot Client Mode (`cp2aa-wifi-mode`):**
   - Switch between AP (`hostapd`) and Wi-Fi Client (`wpa_supplicant`) from Web Remote (`POST /api/wifi/mode`) or SSH:
     ```bash
     cp2aa-wifi-mode status
     cp2aa-wifi-mode set-hotspot "<SSID>" "<PSK>"   # omits PSK for open networks
     cp2aa-wifi-mode set-ap
     ```
   - Note: Switching `wlan0` to Hotspot Client pauses Wireless AA over `wlan0` AP until reverted (`set-ap`), while Wired USB-A Android Auto continues working.

---

## 3. Desk: Single-Cable USB-C `dev` Mode

1. Set `/boot/cp2aa-mode.txt` to `dev` (or run `cp2aa-ctl usb-mode dev && reboot`).
2. Plug USB-C into your laptop (`192.168.66.1`, `CDC-NCM`, `RNDIS`, `ttyGS0` serial console `115200`).
3. Switch back before in-car use: `cp2aa-ctl usb-mode carplay && reboot`.

---

## 4. Building & Deploying Updates Over OTA

```bash
make lint
make test
make build-daemon
make build-image                    # Builds dist/OPi-CP2AA-v0.8.1-orangepizero2.img.xz (3072 MiB)
make deploy-ota                     # Cross-compiles daemon (glibc 2.36) & uploads via SSH to 192.168.50.1
make deploy-ota BOARD_IP=192.168.66.1
```

On Windows PowerShell:

```powershell
./scripts/cp2aa.ps1 fetch-aa-cert   # Once while online (populates dist/aa-cert/headunit.{crt,key})
./scripts/cp2aa.ps1 deploy-ota -BoardIp 192.168.50.1
```

Rollback anytime: `ssh root@192.168.50.1 cp2aa-ctl ota-rollback`.

---

## 5. Bounded Wear-Safe Logs (`<= 16.2 MiB` on `/data/logs`) & Recovery

| File | Contents |
|---|---|
| `CP2AA-DAEMON.log` + `.previous` | Daemon lifecycle, AA wired/BT RFCOMM + `bnep0` PAN, `youtube` engine, HUD/Web actions, `WARN`/`ERROR` |
| `CP2AA-CARPLAY.log` + `.previous` | USB gadget, role switch, `SoftUsbReset` recovery, iAP2 auth/ident, AirPlay RTSP/video/audio/touch/media keys |
| `CP2AA-USB.log` + `.previous` | USB sysfs topology, `extcon`, `dmesg` disconnect snapshots & H616 thermals |
| `CP2AA-USBMON.log` + `.previous` | Filtered bus-1 `usbmon` capture (`-2`/`-115` filtered out) |
| `CP2AA-DIAG.txt` | Per-boot system health, `df`, `mount` (`overlayroot` + `/boot ro`), network rules (`table 100`, `bnep0`), `thermal_zone*`, Bluetooth/systemd status |

* **One-click bundle:** `http://192.168.50.1/` -> **`Download .log bundle`**, or `ssh root@192.168.50.1 journalctl -fu cp2aa-daemon`.
* **Offline Windows SD safety:** Never run `chkdsk /f` or write to `/boot` (`E:`); `/boot` stays mounted `ro` during normal operation.
* **Fallback recovery:** `eth0` static `192.168.77.1/24`, UART0 `ttyS0` `115200 8N1`, or `/boot/cp2aa-mode.txt = dev`.
