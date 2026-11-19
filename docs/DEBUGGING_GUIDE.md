# OPi-CP2AA — Debugging Guide (`v0.7.0`)

Two ways in without Ethernet or UART:

| Where | Cable | Board address | Internet via |
|---|---|---|---|
| In the car | none (Wi-Fi `OPi-CP2AA`) | `192.168.50.1` / `opi-cp2aa.local` | phone **cellular** (Companion dual-net) or **USB tethering** (laptop) |
| At the desk | USB-C cable (`dev` mode) | `192.168.66.1` | laptop home Wi-Fi as usual |

Default credentials: SSH `root` / `cp2aa`, Wi-Fi **`OPi-CP2AA`** / **`88888888`**, Bluetooth name **`OPi-CP2AA`**.

---

## 1. Wireless Android Auto (`Bluetooth RFCOMM` + `2.4 / 5 GHz` AP)

1. Pair your Android phone with Bluetooth device **`OPi-CP2AA`** (`JustWorks` auto-pairing, `PairableTimeout=0`).
2. `cp2aa-bt-init` + `bluetoothd` expose Google's Wireless AA SPP profile (`4de17a00-52cb-11e6-bdf4-0800200c9a66`)
   and HFP AG (`0000111f-...`). When paired, `aa-sink` pushes live Wi-Fi AP credentials (`WifiInfoResponse`)
   over RFCOMM and hands off cleanly to TCP `:5288`.
3. **Switching `2.4 GHz` <-> `5 GHz`:**
   - Default AP starts on `2.4 GHz (ch 6)` for broad compatibility; switch to non-DFS `5 GHz (ch 149` or `ch 36)`
     for higher wireless Android Auto / Cast throughput via:
     - **Standby HUD:** tap **System Health** -> **Wi-Fi Band (2.4G / 5G)**, or
     - **Web UI (`http://192.168.50.1`):** Wireless AA & Wi-Fi Band panel, or
     - **SSH CLI:**
       ```bash
       cp2aa-wifi-band status
       cp2aa-wifi-band set 5g 149   # or 36; reverts cleanly via `set 2.4g`
       ```
   - Avoid DFS channels (`52–144`) on `UWE5622` (`DFS_MASTER` disabled). Note Wi-Fi drops ~2 s while `hostapd` restarts.

---

## 2. Android Companion APK, Screen-Off YouTube Cast & Dual-Network

1. Connect phone Wi-Fi to **`OPi-CP2AA`** and download **`http://192.168.50.1/api/companion.apk`** (button in Web UI).
2. **Keeping 4G/5G Mobile Data Active While on `OPi-CP2AA` Wi-Fi:**
   - `OPi-CP2AA` `dnsmasq` advertises **no default gateway or DNS** (`dhcp-option=option:router`,
     `dhcp-option=option:dns-server`), so Android keeps cellular mobile data available.
   - Inside `CP2AA Companion`, `DualNetworkManager` binds TCP `192.168.50.1:5290` (`0xC2AA`) explicitly to
     `TRANSPORT_WIFI` while ExoPlayer/HTTP fetch binds to `TRANSPORT_CELLULAR`. If your Android skin prompts
     *"This Wi-Fi has no internet, stay connected?"*, tap **Keep / Stay connected**.
3. **Background / Screen-Off Playback & Accessibility Touch-Back:**
   - Grant Notification permission (Android 13+) for `CastForegroundService` (`mediaPlayback | mediaProjection`),
     and disable aggressive battery optimization for **`CP2AA Companion`** if your phone OEM kills background MediaCodec.
   - For **Mode 2 (Screen Mirror + OLED Blackout)** touch control from the car touchscreen, enable
     **`CP2AA Touch-Back`** under *Android Settings -> Accessibility*.
4. **Remote Control from Web UI:** Open `http://192.168.50.1/` -> **YouTube & Direct Cast Controller** to search,
   paste URLs, check live state (`GET /api/cast/status`), or send `Play/Pause`, `-10s`, `+10s`, and `Stop` (`POST /api/cast/control`).

---

## 3. Laptop Wi-Fi + Phone USB Tethering (In-Car Debugging)

`dnsmasq` never overrides your default route; if Windows or macOS still prefers Wi-Fi over USB tether:
* **Windows:** `Set-NetIPInterface -InterfaceAlias "Wi-Fi" -InterfaceMetric 100` and `"Ethernet N"` metric `10`.
* **macOS:** *System Settings -> Network -> Set Service Order* -> phone USB tether above Wi-Fi.
* **Linux:** `nmcli con mod OPi-CP2AA ipv4.never-default yes ipv4.ignore-auto-dns yes`.

---

## 4. Desk: Single-Cable USB-C `dev` Mode

1. Set `/boot/cp2aa-mode.txt` to `dev` (or run `cp2aa-ctl usb-mode dev && reboot`).
2. Plug USB-C into your laptop (`192.168.66.1`, `CDC-NCM`, `RNDIS`, `ttyGS0` serial console `115200`).
3. Switch back before in-car use: `cp2aa-ctl usb-mode carplay && reboot`.

---

## 5. Building & Deploying Updates Over OTA

```bash
make build-companion                # Builds & signs dist/cp2aa-companion*.apk via docker/Dockerfile.android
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

## 6. Bounded Wear-Safe Logs (`<= 16.2 MiB` on `/data/logs`) & Recovery

| File | Contents |
|---|---|
| `CP2AA-DAEMON.log` + `.previous` | Daemon lifecycle, AA wired/BT RFCOMM, `:5290` Direct Cast, HUD actions, `WARN`/`ERROR` |
| `CP2AA-CARPLAY.log` + `.previous` | USB gadget, role switch, iAP2 auth/ident, AirPlay RTSP/video/audio/touch/media keys |
| `CP2AA-USB.log` + `.previous` | USB sysfs topology, `extcon`, `dmesg` disconnect snapshots & H616 thermals |
| `CP2AA-USBMON.log` + `.previous` | Filtered bus-1 `usbmon` capture (`-2`/`-115` filtered out) |
| `CP2AA-DIAG.txt` | Per-boot system health, `df`, network rules, `thermal_zone*`, Bluetooth/systemd status |

* **One-click bundle:** `http://192.168.50.1/` -> **`Download .log bundle`**, or `ssh root@192.168.50.1 journalctl -fu cp2aa-daemon`.
* **Fallback recovery:** `eth0` static `192.168.77.1/24`, UART0 `ttyS0` `115200 8N1`, or `/boot/cp2aa-mode.txt = dev` on Windows (never run `chkdsk /f` or write logs to FAT `/boot`).
