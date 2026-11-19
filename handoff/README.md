# OPi-CP2AA — Complete Technical Handoff Package (`v0.5.2`)

เอกสารชุดนี้จัดทำขึ้นเพื่อให้วิศวกรหรือ AI ตัวถัดไปสามารถรับช่วงโปรเจกต์ **OPi-CP2AA** (`d:\Works\carplay`) ต่อได้ทันทีโดยไม่ต้องเริ่มวิเคราะห์ใหม่ตั้งแต่ศูนย์ รวมข้อเท็จจริงจากฮาร์ดแวร์จริง ข้อมูล Log ทั้ง 53 รอบการบูต (`v0.3.2`–`v0.5.2`) สิ่งที่ทำงานสำเร็จแล้ว สมมติฐานที่พิสูจน์แล้วว่าไม่ใช่ (เพื่อไม่ให้เสียเวลาซ้ำ) และจุดต้องสงสัยลำดับถัดไปที่ยังไม่เคยถูกทดสอบ

---

## 1. สารบัญเอกสารในโฟลเดอร์ `handoff/`

1. **[README.md](file:///d:/Works/carplay/handoff/README.md)** *(ไฟล์นี้)* — ภาพรวมสถาปัตยกรรม โครงสร้างโค้ด กฎเหล็ก (Guardrails) คำสั่ง Build / Web OTA / การดึง Log จาก SD Card แบบ Read-Only
2. **[01-HARDWARE-AND-PROTOCOL-FACTS.md](file:///d:/Works/carplay/handoff/01-HARDWARE-AND-PROTOCOL-FACTS.md)** — ข้อมูลจำเพาะระดับไบต์ของฮาร์ดแวร์ทั้ง 3 ฝั่ง: Orange Pi Zero 2 (`Allwinner H616`), จอรถ 2019 MG3 (`Desay SV AS22` `TR6226/58`, ชิป Hub `0424:4501`, CarPlay Gadget `0789:0104`, MFi 2.0C, `AirPlay 210.81`), และมือถือ `OPPO Find N6` (`CPH2765`)
3. **[02-EXPERIMENTS-AND-TIMING-MATRIX.md](file:///d:/Works/carplay/handoff/02-EXPERIMENTS-AND-TIMING-MATRIX.md)** — ตารางสรุปผลการทดลองจริงบนรถทุกเวอร์ชัน (`v0.3.2`–`v0.5.2`), ตัวเลขเวลาตัดระดับมิลลิวินาที และสมมติฐานทั้ง **8 ข้อ** ที่ถูกพิสูจน์หักล้างด้วย Log จริงแล้ว
4. **[03-NEXT-ROOT-CAUSE-LEADS.md](file:///d:/Works/carplay/handoff/03-NEXT-ROOT-CAUSE-LEADS.md)** — วิเคราะห์เจาะจงว่าทำไมตัวจับเวลา `5.000 วินาที` (`end - car_enum ≈ 4.916 s`, `end - req51 ≈ 5.86 s`) จึงไม่ขยับเลยแม้เปลี่ยนทั้ง iAP2 และ AirPlay พร้อมแนวทางแก้และวิธีแยกตัวแปรลำดับถัดไปแบบตรงเป้าที่สุด

---

## 2. สถานะปัจจุบันของระบบ (Current State at `v0.5.2`)

### สิ่งที่ทำงานสมบูรณ์แล้วบนฮาร์ดแวร์จริง 100%
- **OS Image & Wi-Fi AP (`Armbian 6.12.58-current-sunxi64`):**
  - บูตเข้าบริการ `cp2aa-daemon` ใน ~10.5 วินาที, `/boot` เป็น Read-Only (`armbianEnv.txt` ปลอดภัย 100% แม้ไฟตัดกระทันหัน)
  - Wi-Fi AP `wlan0` (`SSID: OPi-CP2AA`, รหัส `88888888`, IP `192.168.50.1/24`), SSH (`root` / `cp2aa`), และหน้าเว็บควบคุม + **1-Click Web OTA** (`http://192.168.50.1/`) ทำงานเสถียร 100%
  - เมื่อเสียบบนพอร์ต USB คอมพิวเตอร์พร้อมต่อมือถือ `OPPO Find N6`: รันต่อเนื่อง `206+ วินาที` โดยไม่มีอาการรีบูตหรือไฟตก
- **Android Auto Sink (`crates/aa-sink`):**
  - สลับมือถือ `OPPO Find N6` (`22d9:2764` -> AOA2 `18d1:2d00` บน USB-A `bus 2`) อัตโนมัติ, ทำ TLS 1.2 + Android Auto `v1.7`, รับภาพ H.264 `800×480` แบบ Zero-Transcode (Annex-B -> AVCC), รับเสียง PCM Media/Guidance, ส่งพิกัดทัชสกรีน + Night Mode ย้อนกลับเข้ามือถือ และรองรับการดึงเสียงไมค์ `CH_MIC` (`16 kHz mono`)
- **CarPlay Device -> Host Role Switch + iAP2 + CDC-NCM + AirPlay (`crates/carplay-target`):**
  - จำลอง iPhone `05ac:12a8` (4 configurations) บน USB0 (`musb-hdrc.4.auto`), ตอบ `0xc0/0x53` และรับคำสั่งสลับโหมด `0x40/0x51 wValue=1` จากจอ MG3
  - สลับ Allwinner H616 `USB0` เป็น Host (`phy-5100400.phy.0` -> `ehci0`), พบ `0424:4501` (Microchip FlexConnect Hub) -> `0789:0104` (`CarPlay Accessory`)
  - ผ่าน iAP2 Link Sync + MFi 2.0C 20-byte RSA-1024 Challenge (`0xAA05`) + Identification (`0x1D02`) + PowerUpdate (`0xAE01`) ครบทั้งสองลำดับ (`Ident->Auth` และ `Auth->Ident`)
  - เชื่อมต่อ AirPlay `:5000` ผ่าน IPv6 Link-Local บน `cdc_ncm` (`enx...`), ตอบ `TIMING 0xD2->0xD3`, ส่ง **ภาพสด Android Auto ขึ้นจอ MG3 จริง** (`30+ frames`), ส่ง **เสียงสเตอริโอ 48 kHz ขึ้นลำโพงรถจริง** (`200 RTP packets`, รถตอบ `FEEDBACK 200 OK` ยืนยัน `sr: 48000.0`), และรับทัชสกรีนจากจอ MG3 (`32767×32767`) ได้จริง

### ปัญหาเดียวที่ยังเหลืออยู่ (The Single Remaining Blocker)
- **อาการ:** หลังจากจอ MG3 สลับพอร์ตเป็น CarPlay Device (`0789:0104`) ภาพและเสียง Android Auto จะแสดงบนจอรถประมาณ ~3 วินาที แล้วที่เวลา **`4.916 วินาที` หลัง `0789:0104` enumerate** (**`5.86 วินาที` หลังคำสั่ง Role Switch `0x40/0x51/1`**) พอร์ต `0789:0104` จะหลุด (`iap2 transport ended: Input/Output Error`) และอีกราว `80–450 ms` ถัดมา จอรถจะสลับพอร์ต USB กลับเป็น Host พร้อมตัด-ต่อไฟ 5V VBUS ทำให้ Orange Pi Zero 2 (ซึ่งรับไฟจากพอร์ต USB รถ) ดับและบูตใหม่วนลูป

---

## 3. โครงสร้างโปรเจกต์ (Workspace Map)

- `Cargo.toml` — Rust Workspace (`v0.5.2`, `MIT OR Apache-2.0`)
- `crates/carplay-target/` — ฝั่งคุยกับจอรถยนต์ (CarPlay Phone Role):
  - `src/gadget.rs`, `src/device_profile.rs`, `src/ffs.rs` — ConfigFS + FunctionFS 4-config iPhone `05ac:12a8` USB gadget & `ep0` vendor requests (`0xc0/0x53`, `0x40/0x51`)
  - `src/role.rs`, `src/bringup.rs` — Allwinner H616 USB0 Peripheral <-> Host handover, `usbcore.quirks`, orchestration
  - `src/iap2/{link.rs, control.rs, session.rs, transport.rs}` — Full-duplex `rusb` iAP2 Device-side stack (`DETECT`, `SYN/ACK`, MFi 2.0C/3.0 Auth, Identification, `0xAE00..0xAE03` Power)
  - `src/netif.rs`, `src/dhcp.rs` — Isolated CDC-NCM (`table 100`) IPv6 link-local + `AF_PACKET` DHCPv4 / RFC 3927 IPv4LL
  - `src/airplay/{mdns.rs, rtsp.rs, client.rs, video.rs}` — `_carplay-ctrl._tcp` mDNS, RTSP `:5000`/`:7000` client, AES-128-CTR H.264 video (`type=110`), `S16BE` RTP audio + car mic (`type=100`), HID touch/night-mode event channel
  - `src/runtime_config.rs` — Runtime protocol knobs (`/data/carplay.conf`)
- `crates/aa-sink/` — ฝั่งคุยกับโทรศัพท์ Android (Android Auto Head-Unit Sink over USB-A AOA2 & TCP `:5288`/`:5277`)
- `crates/bridge-core/` — Zero-copy `VideoRing` (`Bytes`), `AudioRing` (48k/44.1k resampler, ducking, 24k->16k mic converter), touch coordinate mapper
- `crates/cp2aa-daemon/` — Main binary (`cp2aa-daemon` + `cp2aa-ctl`), `axum` Web UI (`0.0.0.0:80`, `assets/index.html`), 1-click Web OTA (`src/ota.rs`)
- `os-image/` — Armbian H616 image builder, custom OTG device-tree overlay (`config/dts/sun50i-h616-opi-zero2-carplay-otg.dts`), systemd units
- `dist/` — Cross-compiled ARM64 binaries (`dist/cp2aa-daemon`, `dist/cp2aa-ctl`) & archived hardware logs (`dist/MG3-logs/20261118-sd-v032` .. `20261119-sd-v052`)
- `docs/` — สถาปัตยกรรม ระบบดีบัก คู่มือทดสอบ MG3 และ Roadmap Phase 2 (`MIT OR Apache-2.0` clean-room)

---

## 4. กฎเหล็กที่ห้ามละเมิด (Hard Guardrails)

1. **ห้ามเขียนข้อมูลลง SD Card (`E:` / `Harddisk1`) บน Windows เด็ดขาด:** Windows มักทำ FAT32 `/boot` (`armbianEnv.txt`) พังหากมีการเขียน ให้ดูด Log จาก Partition 3 (`\\.\GLOBALROOT\Device\Harddisk1\Partition3`) แบบ Read-Only เท่านั้น
2. **รักษา Wi-Fi AP & Web OTA เสมอ:** ห้ามใส่ default route บนอินเทอร์เฟซ `cdc_ncm` (`enx...`) เด็ดขาด ต้องบังคับให้อยู่ใน routing table แยก (`table 100`) เพื่อให้ `wlan0` (`192.168.50.1`) และ Web OTA ใช้งานได้ตลอดเวลา
3. **Zero Video Transcoding:** ห้าม decode/encode H.264 ใหม่บน H616 ให้แปลงเฉพาะ framing `Annex-B -> AVCC` + `AES-128-CTR` เท่านั้น
4. **License & Secrets:** รักษาไลเซนส์ `MIT OR Apache-2.0` และห้าม commit ไฟล์ `headunit.crt` / `headunit.key` หรือไฟล์ภายใต้ `dist/`

---

## 5. คำสั่งสำคัญ (Build, Test, OTA, ดึง Log จาก SD Card)

### 5.1 Format + Clippy + Run 116 Unit Tests + Cross-Compile ARM64 Binary (`glibc 2.36`)
*(รันผ่าน Docker Desktop บน Windows ไม่ต้องติดตั้ง Rust บนเครื่องโฮสต์)*
```powershell
docker run --rm -v "d:/Works/carplay:/work" -w /work `
  -v opi-cp2aa-cargo-registry:/usr/local/cargo/registry `
  -v opi-cp2aa-target:/work/target opi-cp2aa-cross:latest `
  sh -c "cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.36 -p cp2aa-daemon && mkdir -p dist && cp target/aarch64-unknown-linux-gnu/release/cp2aa-daemon target/aarch64-unknown-linux-gnu/release/cp2aa-ctl dist/"
```

### 5.2 อัปเดตบอร์ดแบบ 1-Click Web OTA (ไม่ต้องใช้ SSH Password)
1. เสียบบอร์ดเข้าพอร์ต USB คอมพิวเตอร์ (เพื่อให้ไฟนิ่ง)
2. ต่อ Wi-Fi `OPi-CP2AA` (รหัสผ่าน `88888888`)
3. เปิดเบราว์เซอร์ไปที่ `http://192.168.50.1/` -> เลือกไฟล์ `d:\Works\carplay\dist\cp2aa-daemon` -> กด **Upload & Restart**

### 5.3 ดึง Log จาก SD Card (`Partition3` `/data`) แบบ Read-Only 100% บน Windows
```powershell
$OutDir = "d:\Works\carplay\dist\MG3-logs\latest-sd"
New-Item -ItemType Directory -Force "$OutDir\extracted" | Out-Null
@"
src = r'\\.\GLOBALROOT\Device\Harddisk1\Partition3'
dst = r'$OutDir\data.ext4'
with open(src, 'rb', buffering=0) as f, open(dst, 'wb') as o:
    rem = 67108864
    while rem > 0:
        b = f.read(min(1048576, rem))
        if not b: break
        o.write(b); rem -= len(b)
print('copied', 67108864 - rem)
"@ | python -
docker run --rm -v "${OutDir}:/mnt" opi-cp2aa-armbian:build-v0.3.0 bash -c "cp /mnt/data.ext4 /tmp/data_replay.ext4 && e2fsck -fy /tmp/data_replay.ext4 >/dev/null 2>&1 || true && debugfs -R 'rdump /logs /mnt/extracted' /tmp/data_replay.ext4 && ls -lh /mnt/extracted/logs"
```
