# 01 — Hardware & Protocol Facts (Verified from Wire Logs)

ข้อมูลทั้งหมดในไฟล์นี้ได้จากการดักจับแพ็กเก็ตและ Log จริงบนฮาร์ดแวร์ ไม่มีการคาดเดา

---

## 1. บอร์ดตัวกลาง: Orange Pi Zero 2
- **SoC / RAM:** Allwinner H616 (Quad-core Cortex-A53), 1 GB DDR3
- **Wi-Fi / BT:** Unisoc UWE5622 (`sprdwl_ng`, `wlan0` AP `OPi-CP2AA` ch6 2.4 GHz `192.168.50.1/24`)
- **Kernel:** Armbian `6.12.58-current-sunxi64`
- **พอร์ต USB:**
  - **USB0 (Type-C OTG — ต่อเข้าช่อง USB ของรถ MG3):**
    - Device controller: `musb-hdrc.4.auto` (`5100000.usb`)
    - Host controllers (หลังสลับ PHY): `5101000.usb` (`ehci0`, `usb1`) และ `5101400.usb` (`ohci0`, `usb5`)
    - PHY Role Switch sysfs knob: `/sys/bus/platform/devices/musb-hdrc.4.auto/mode` (`peripheral` <-> `host`) และตรวจสอบสถานะจริงได้ที่ `/sys/class/extcon/extcon0/state` (`USB=1`, `USB-HOST=1`)
    - **ข้อควรระวังสำคัญใน `sunxi.c`:** ต้องเขียน `"host"` ลง `musb-hdrc.4.auto/mode` **ขณะที่ Gadget ยัง bind อยู่กับ UDC** (`SUNXI_MUSB_FL_ENABLED == 1`) มิฉะนั้น `sunxi_musb_work()` จะข้ามการสลับ `phy-sun4i-usb` ไปยัง `ehci0` (แก้ไขและยืนยันผลแล้วตั้งแต่ `v0.3.3`)
    - **ข้อควรระวังด้านไฟเลี้ยง:** Type-C VBUS ของ Orange Pi Zero 2 เชื่อมถึงรางไฟ 5V ของบอร์ดโดยตรง เมื่อบอร์ดได้รับไฟจากพอร์ต USB รถยนต์ หากรถยนต์สั่งตัด VBUS นานเกิน ~50 ms บอร์ดจะดับและรีบูตทันที
  - **USB1..3 (Type-A Host — ต่อสายชาร์จเข้ามือถือ Android):**
    - `5200000.usb` (`usb2`), `5310000.usb` (`usb3`), `5311000.usb` (`usb4`) — แยกอิสระจาก `USB0` 100%

---

## 2. จอรถยนต์: 2019 MG3 (`Desay SV AS22`)
- **ผู้ผลิต / รุ่น:** `Huizhou Desay SV Automotive Co.,Ltd.` / Name `AS22` / Model `TR6226/58`
- **Firmware / Hardware:** `ZP11_TT_MP5_02_31.01_171212_R` / `HW001`
- **สถาปัตยกรรม USB ภายในจอรถ (เมื่อสลับเป็น CarPlay):**
  1. เมื่อเสียบบอร์ดในโหมด USB Device (`05ac:12a8`), จอรถส่ง USB Control Request บน `config=1`:
     - `bmRequestType=0xc0, bRequest=0x53, wValue=0, wIndex=0, wLength=4` -> เราตอบ `01 00 00 00`
     - `bmRequestType=0x40, bRequest=0x51, wValue=1, wIndex=0, wLength=0` -> เรา ACK (ห่างจาก `0x53` ~`7–67 ms`)
  2. เมื่อเราสลับ `USB0` เป็น Host, บนบัส `ehci0` (`usb1`) จะพบอุปกรณ์ 2 ชั้น:
     - **ชั้นที่ 1 (`usb 1-1`):** `0424:4501` (`bcdDevice=1.85`, 1-port High-Speed Hub = **Microchip FlexConnect SmartHub**)
     - **ชั้นที่ 2 (`usb 1-1.1`):** `0789:0104` (`Product: CarPlay Accessory`, `Manufacturer: Accessory OEM`, `SerialNumber: 0123456789A`, `bcdDevice=0.00`)
       - *หมายเหตุ Kernel Warning:* `[13.579] usb 1-1.1: config 1 has 3 interfaces, different from the descriptor's value: 4`
       - `Interface 0` (`ff/f0/00`): iAP2 Bulk IN `0x81`, Bulk OUT `0x01`
       - `Interface 1` (`02/0d/00`): CDC-NCM Communications (MAC สุ่มใหม่ทุกครั้งที่บูต, Linux `cdc_ncm` จับคู่ได้ทันทีโดยไม่ต้อง patch kernel)
       - `Interface 2` (`0a/00/01`): CDC-NCM Data (alt 0 = 0 ep, alt 1 = Bulk IN/OUT)

- **รายละเอียด iAP2 ของ MG3 (`AS22`):**
  - `LinkParams` (จาก `SYN` ของรถ): `version=1, max_outstanding=5, max_packet_len=4086, retransmit_timeout_ms=1000, cumulative_ack_timeout_ms=22, max_retransmissions=3, max_cumulative_acks=3, session=[{id:1, kind:0 (Control), version:2}]` (ไม่มี External Accessory session, ไม่มี File Transfer session)
  - **MFi Chip:** **Apple Authentication Coprocessor 2.0C** (`RSA-1024` + `SHA-1`, Leaf Subject `CN=IPA_2222AA180523AA04AA6206AA627292`, ใบรับรองยาว 908 ไบต์)
    - **สำคัญมาก:** ชิป MFi 2.0C บังคับขนาด Challenge ใน `0xAA02` เท่ากับ **20 ไบต์เป๊ะ** (`0x0014`, ขนาด SHA-1) หากส่ง 32 ไบต์ (ขนาดของ MFi 3.0 ECDSA) รถจะไม่ตอบ `0xAA03` เลย! (เมื่อส่ง 20 ไบต์ รถตอบ `0xAA03` ลายเซ็น 128 ไบต์กลับมาใน ~`200–280 ms` ทุกครั้ง)
  - **`0x1D01 IdentificationInformation` ของรถ:**
    - `param 6` (`MessagesSentByAccessory`): `[0xAE00, 0xAE02, 0xAE03]` (เฉพาะกลุ่ม Power เท่านั้น!)
    - `param 7` (`MessagesReceivedFromDevice`): `[0xAE01]` (ประกาศรับเฉพาะ `PowerUpdate` เท่านั้น!)
    - `param 8` (`PowerProvidingCapability`): `0x02` (จ่ายไฟขั้นสูง), `0xAE03` แจ้งจ่ายกระแส `0x03E8` (`1000 mA`), `IsBatteryCharging = 1`
    - `param 12/13` (Language): Current `zh`, Supported `["zh", "en"]`
    - `param 16` (`UsbHostTransportComponent`): `id=0`, `name="UsbHostTrans"`, `supports_iap2`, `carplay_interface_num=1`
    - `param 20` (`VehicleInformationComponent`): `id=1`, `name="VehicleInfo"`, `display_name="MG"`

- **รายละเอียดเครือข่าย CDC-NCM & AirPlay ของ MG3 (`sourceVersion = 210.81`):**
  - **ไม่มี DHCPv4 Server และไม่ส่ง IPv4 เลย** (`AF_PACKET` ดักได้ 0 แพ็กเก็ต IPv4) — ใช้ **IPv6 Link-Local (`fe80::...`)** ล้วน
  - **ไม่ถาม `_carplay-ctrl._tcp` และไม่ยิง `:7100/ctrl-int/1/connect` invite** (`invites=0`, ตรงกับ `features` bit 37 = `0`)
  - โฆษณา `_airplay._tcp.local.` บนพอร์ต **TCP `5000`**:
    - TXT: `deviceid=23:24:07:19:08:24`, `features=0x444C0B80,0x1` (`5440801664`), `flags=0x4`, `fv=ZP11_TT_MP5_02_31.01_171212_R`, `model=TR6226/58`, `srcvers=210.81`
  - รับ `SETUP /setup` แบบ `et=1` (ไม่ต้อง HomeKit pair, Video เข้ารหัส AES-128-CTR zero-key, Audio ส่ง PCM S16BE ไม่เข้ารหัส):
    - คืนค่า `eventPort=49154..49174`, `keepAlivePort=None`
  - ค่า `GET /info` เต็มๆ (ดึงได้ใน `v0.5.2`):
    - จอแสดงผล: `1024×600`, `uuid="00000001-0003-0031-2015-04f8c24247f9"`, `keepAliveSendStatsAsBody=true`, `statusFlags=4`
    - `modes.resources`:
      - `resourceID=1` (`MainScreen`): `transferType=1 (Take)`, `takeConstraint=1000`, `borrowConstraint=1000`, `transferPriority=500`
      - `resourceID=2` (`MainAudio`): `transferType=1 (Take)`, `takeConstraint=100`, `borrowConstraint=100`, `transferPriority=500`
    - `audioFormats`:
      - `media` (`type=100`): `out=0x8000` (`48 kHz 16-bit stereo`)
      - `telephony` (`type=100`): `in=0x0114` (`8/16/32 kHz mono`), `out=0x0114`
      - `speechRecognition` (`type=100`): `in=0x0040` (`24 kHz mono`), `out=0x0040`
      - `alert` (`type=100`): `out=0x8000` (`48 kHz 16-bit stereo`)
    - `hidDevices`:
      - `Buttons` (`31B`), `Telephony` (`29B`), `TouchScreen` (`report_id=false`, พิกัด `0..32767 × 0..32767`)
  - ยิง RTCP Time-Sync `0xD2` เข้า `timingPort` ของเราจริง และตอบ `POST /feedback` เป็น `200 OK` พร้อม `{"streams": [{"sr": 48000.0, "type": 100}]}`

---

## 3. โทรศัพท์ Android ที่ใช้ทดสอบ: OPPO Find N6 (`CPH2765`)
- **USB Normal ID:** `22d9:2764` -> สลับเข้า **AOA2 ID:** `18d1:2d00` ภายใน `<150 ms`
- **Android Auto Protocol:** `v1.7`, TLS 1.2 ผ่านด้วยใบรับรอง `/data/aa/headunit.{crt,key}` ใน `~30 ms`, ส่งสตรีม H.264 `800×480` Baseline + Media PCM `48 kHz stereo` ทันทีหลังบูตเสร็จ
