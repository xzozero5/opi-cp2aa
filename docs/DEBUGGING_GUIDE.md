# OPi-CP2AA — Debugging Guide (`v0.8.5`)

Two ways in without Ethernet or UART:

| Where | Cable | Board address | Internet via |
|---|---|---|---|
| In the car (`AP` mode, `5 GHz ch 149` default) | none (`OPi-CP2AA` Wi-Fi + BT) | `192.168.50.1` / `opi-cp2aa.local` | Phone **BT PAN (`br-pan` / `bnep0`)** (`RouteMetric=200`) |
| In the car (`Hotspot` mode) | external Wi-Fi router/hotspot | DHCP IP on hotspot (`mdns`) | Hotspot Wi-Fi (`wlan0` `RouteMetric=100`) |
| At the desk | USB-C cable (`dev` mode) | `192.168.66.1` | Laptop Wi-Fi as usual |

Default credentials: SSH `root` / `cp2aa`, Wi-Fi **`OPi-CP2AA`** / **`88888888`**, Bluetooth name **`OPi-CP2AA`**.

---

## 1. Zero-App Wireless Android Auto + Dual Bluetooth Tethering (`br-pan` / `bnep0`)

1. **Enable BOTH Android BT Tethering Controls (OPPO / ColorOS tip):**
   - Enable **Bluetooth Tethering** (*Hotspot & Tethering -> Bluetooth tethering*).
   - Under *Bluetooth -> `OPi-CP2AA`*, ensure **"Allow internet access"** (`Internet access`) is enabled alongside *Call audio*, and **Forget saved `OPi-CP2AA` Wi-Fi** in Android Wi-Fi settings so OS auto-join doesn't contend with AA's `WifiNetworkSpecifier`.
2. Pair your Android phone with Bluetooth **`OPi-CP2AA`** (`Classic BR/EDR`, `Class = 0x260420` **Car Audio + Networking**, `Privacy = off`, `JustWorks` auto-pairing, `PairableTimeout=0`).
   - *Upgrading from `v0.8.0`/`v0.8.1`, or an earlier `v0.8.x` board with an odd multicast `addr_bt` (`v0.8.4+` normalizes bit `[1:0]` to locally-administered unicast via `cp2aa-bt-addr-fix`)?* **Forget / Unpair `OPi-CP2AA` once** on your phone before pairing `v0.8.5` so Android refreshes **`BD_ADDR`**, **`Class = 0x260420`**, and **`HFP` (`0x111E`)**.
3. Every boot, `cp2aa-bt-addr-fix.service` (`Before=aw859a-bluetooth.service`, `ExecStartPre=` drop-in) masks any multicast `/sys/class/addr_mgt/addr_bt` (`(b0 & 0xFE) | 0x02`) so `hciattach_opi` assigns a valid unicast BD_ADDR to `hci0`; then `cp2aa-bt-init.service` (`After=bluetooth.service aw859a-bluetooth.service` + `/etc/modules-load.d/cp2aa-bt.conf`) loads `rfcomm` + `bnep`, waits `1.5 s` for `bluetoothd` (`--noplugin=sap,vcp,mcp,bap,hostname`), syncs `br-pan` MAC with `hci0` (logging warnings if rejected), enforces `0x260420` (`class 4 32`), and `aa-sink::bt_wireless`:
   - exposes **`HFP_HF` (`0x111E`)** + Wireless AA SPP (`4de17a00-52cb-11e6-bdf4-0800200c9a66`, `PublicBrowseRoot` `0x1002`), auto-trusts phones, dials `HFP_AG` (`0x111F`) -> `HFP_HF` (`0x111E`) with `[3s..30s]` exact `sleep_until` pocket reconnect (`500 ms` startup probe), and hands off cleanly to fast-wake TCP `:5288` (`Condvar` + `50 ms` poll + `SO_KEEPALIVE`), AND
   - registers inbound **`PANU` (`0x1115`)** on `br-pan` alongside outbound **`NAP`** (`[5, 10, 15, 30]` capped at `4` attempts while AA actively streams, resuming on AA exit/reconnect or `1 s`-debounced **`Retry BT Net`** / `nudge_bt_pan` with exact `bt_pan_last_error` + `bluetoothd` journal capture) feeding **`br-pan`/`bnep0`** (`MTUBytes=1440`, `RouteMetric=200`) + `systemd-resolved` (`FallbackDNS=1.1.1.1 8.8.8.8`, `/etc/nsswitch.conf` `hosts: files dns`).
4. **Default `5 GHz` AP & Switching `5 GHz` <-> `2.4 GHz` (AP Mode):**
   - Defaults to non-DFS **`5 GHz` channel `149`** (`hw_mode=a`, `ieee80211ac=1`, `[SHORT-GI-20]`) so Wireless AA avoids single-antenna `UWE5622` Bluetooth (`2.4 GHz`) RF contention.
   - Switch anytime via **Standby HUD Diagnostics** -> **Wi-Fi Band**, Web Remote **`http://192.168.50.1/`**, or SSH (`cp2aa-wifi-band set 2.4g` fallback if your phone lacks 5 GHz hotspot compatibility, or `set 5g 149` / `36`; avoid DFS channels `52–144`).

---

## 2. Built-in YouTube Engine, Thai HUD & Optional Wi-Fi Hotspot Mode

1. **YouTube Playback (`cp2aa-daemon::youtube`, zero phone app):**
   - Open the **YouTube** tile on the OPi Main Home `800×480` HUD (or use any browser on **`http://192.168.50.1/`** -> YouTube Web Remote). Offline requests auto-trigger BT PAN (`1.2 s` early exit if no `bnep*`/carrier-up `br-pan`, up to `5.5 s` awaiting DHCP), prioritize live `bt_pan_last_error` + OPPO setup tips on HUD, sync wall clock once from HTTP `Date:`, render search text immediately while fetching thumbnails asynchronously (`curl -4` / `yt-dlp --force-ipv4`, `ExtractedMedia` LRU cache, `ffmpeg -rw_timeout 15000000`), and default Quality to `Auto` (`format_id == "18"` `360p` zero-copy; `Sharp480p` caps PAN `libx264` at `520k`).
   - Update `yt-dlp` anytime online via **Diagnostics -> `[ Update YouTube ]`** (or `POST /api/youtube/control` `{"cmd":"UpdateEngine"}` -> atomically updates `/data/bin/yt-dlp` without touching RO `/`).
2. **AA <-> OPi Home Switching:**
   - Inside Android Auto, tap **AA's native MG / Car / Exit icon** (`VIDEO_FOCUS_NATIVE`) to pause AA cleanly (keeping TLS alive) and open **OPi's Main Home screen** (`HudPage::Main`, with `[ YouTube ]`, `System Health`, QR, and auto BT PAN retry).
   - Tap the floating translucent **`[ ◀ Android Auto ]`** pill on Home/YouTube/overlay to stop YouTube and jump straight back into AA (`VIDEO_FOCUS_PROJECTED`).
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
make build-image                    # Builds dist/OPi-CP2AA-v0.8.5-orangepizero2.img.xz (3072 MiB)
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
* **Fallback recovery:** `end0` / `eth0` static `192.168.77.1/24` (`05-eth0.network`), UART0 `ttyS0` `115200 8N1`, or `/boot/cp2aa-mode.txt = dev`.
