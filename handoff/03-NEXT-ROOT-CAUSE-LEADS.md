# 03 — Next Root-Cause Leads & Exact Action Plan

## ข้อสังเกตสำคัญที่สุดทางคณิตศาสตร์จากข้อมูล 53 รอบการบูต

การที่ **`v0.3.4`** *(ซึ่ง MFi Auth ล้มเหลวที่ `0xAA02` และยังไม่เคยเปิด TCP `:5000` คุยกับ AirPlay แม้แต่ไบต์เดียว)* ถูกตัดที่ **`end - car_enum = 4.920 s` (`end - req51 = 5.85 s`)** เท่ากับ **`v0.5.2`** *(ซึ่งผ่านทั้ง MFi Auth, Identification, PowerUpdate, AirPlay Video, RTP Audio, RTCP Timing, และ Feedback ×3)* แบบเป๊ะระดับมิลลิวินาที บังคับด้วยตรรกะว่า:

> **ตัวจับเวลา `5.000 วินาที` ที่สั่งปลดพอร์ตไม่ได้ดูสถานะของ `AirPlayReceiverServer (:5000)` เลย แต่อยู่ในชั้นต่ำกว่านั้น — คือ (A) ชั้นผูกเซสชัน USB-to-iAP2 ของ `CarPlayManager` ในจอรถ หรือ (B) ชิปฮาร์ดแวร์ `0424:4501` Microchip FlexConnect Hub / ไดรเวอร์ USB ของรถ!**

ด้านล่างคือ **3 จุดที่ยังไม่เคยถูกทดสอบ** เรียงตามความน่าจะเป็นและวิธีพิสูจน์แบบฟันธง 100%

---

## Lead #1 (น่าสงสัยอันดับ 1 ด้านซอฟต์แวร์ — แก้โค้ดทดสอบได้ทันที): เราไม่เคยส่ง iAP2 `0x4E0E` (`DeviceTransportIdentifierNotification`) และ `0x4E09..0x4E0C` เลยแม้แต่ครั้งเดียว!

### ทำไมถึงสำคัญมาก:
1. ดูที่ [session.rs](file:///d:/Works/carplay/crates/carplay-target/src/iap2/session.rs#L765-L769) ฟังก์ชัน `send_supported()`:
   ```rust
   fn send_supported(&mut self, message: &Message) {
       if self.accepted_messages.is_empty() || self.accepted_messages.contains(&message.id) {
           self.send_message(message);
       }
   }
   ```
2. เนื่องจากจอ MG3 (`AS22`) ส่ง `0x1D01` `param 7` (`MessagesReceivedFromDevice`) มาแค่ `[0xAE01]` ตัวเดียว ทำให้ `send_supported()` **บล็อกข้อความแจ้งเตือนฝั่ง iPhone ทิ้งทั้งหมด** ในทุกเวอร์ชันตั้งแต่ `v0.3.3` ถึง `v0.5.2`!
3. โดยเฉพาะข้อความ **`0x4E0E` (`DeviceTransportIdentifierNotification`)** ซึ่งเรา **ยังไม่ได้เขียนส่งเลย**!
   - อ้างอิงจากโครงสร้างโปรโตคอล CarPlay จริงในรถยนต์ (เช่น `0x4E0E` Transport Binding):
     - iPhone จริงจะส่ง `0x4E0E` (`param 0` = Bluetooth MAC string, **`param 1` = `usbTransportIdentifier` ซึ่งคือค่า `iSerialNumber` 40 ตัวอักษรของ USB Gadget `05ac:12a8` ตอนก่อนสลับเป็น Host!**) พร้อมกับ `0x4E0C` (`DeviceUUIDUpdate`), `0x4E09` (`DeviceInformationUpdate`), `0x4E0A` (`DeviceLanguageUpdate`), `0x4E0B` (`DeviceTimeUpdate`) ทันทีหลัง Auth เสร็จ **แม้ว่าจอรถจะไม่ได้ประกาศ `0x4E0E` ใน `MessagesReceivedFromDevice` ก็ตาม!**
   - ในชุด CarPlay SDK รุ่นเก่า (เช่นปี 2017 บน `AS22` `AirPlay 210.81`):
     1. ตอนเสียบสายครั้งแรกในโหมด USB Device (`05ac:12a8`), `UsbRoleManager` ของจอรถอ่าน `iSerialNumber` (`"000000000000000000000000000000000000000a"`) เก็บไว้ แล้วส่ง `0x40/0x51/1` สั่งสลับเป็น Host พร้อมตั้งเวลา **`5000 ms` Role-Switch Completion Timer**
     2. พอสลับเป็น Host แล้ว จอรถกลายเป็น USB Device (`0789:0104`) จึงไม่สามารถอ่าน USB Descriptor ของฝั่งเราได้อีก! ทางเดียวที่ `UsbRoleManager` ของจอรถจะรู้ว่าอุปกรณ์ที่ต่อเข้ามาบน iAP2 คือ iPhone เครื่องเดียวกับที่เพิ่งสั่ง `0x40/0x51/1` ไปเมื่อกี้ คือต้องได้รับ **`0x4E0E` (`usbTransportIdentifier == <iSerialNumber>`)** (หรือชุด `0x4E09..0x4E0E` แบบไม่ติด gate `param 7`)!
     3. เมื่อไม่ได้รับ `0x4E0E` ภายใน `5000 ms` ตัว `UsbRoleManager` จึงคิดว่า Role Switch ล้มเหลว แล้วสั่งปลด `0789:0104` + รีเซ็ต VBUS ทั้งที่ `AirPlayReceiverServer` กำลังฉายภาพอยู่!

### วิธีทำต่อทันที:
- เพิ่มการส่ง `0x4E0C`, `0x4E09`, `0x4E0A`, `0x4E0B`, และ **`0x4E0E`** (`param 0` = NCM MAC `"XX:XX:XX:XX:XX:XX\0"`, `param 1` = ค่าเดียวกับ `AppleIdentity::default().serial` `"000000000000000000000000000000000000000a\0"` — แนะนำเปลี่ยน `serial` ใน `gadget.rs` เป็น UDID 40 hex สมจริง เช่น `"a3f89c124d7e08b56c2190ef43a781bc9204de61"` เผื่อรถเช็ก pattern `0000...`) โดยส่งตรงผ่าน `send_message()` แบบ **ไม่ถูก `accepted_messages` บล็อก** (เปิด-ปิดผ่าน knob ใน `/data/carplay.conf` ได้)

---

## Lead #2 (สำคัญที่สุดด้านฮาร์ดแวร์ — แยกไฟเลี้ยง 5V + ดัก `usbmon` ช่วงวินาทีตัด)

### ทำไมต้องแยกไฟ 5V ขณะดีบัก:
- ปัจจุบัน Orange Pi Zero 2 รับไฟ 5V จากช่อง USB ของรถ MG3 โดยตรง ทำให้ทุกครั้งที่รถตัด VBUS ที่วินาที `+5.4s` บอร์ดจะไฟดับทันที เราจึงไม่สามารถดู `usbmon` หรือ `dmesg` ช่วง `18.75s -> 20.0s` แบบต่อเนื่องได้ และต้องถอด SD Card มาเสียบคอมทุกครั้ง
- **วิธีทำสาย USB Data-Only Y-Splitter (ง่ายมาก):**
  - ใช้หัวแปลงแยกไฟ USB (หรือสาย USB ที่ตัดเส้นสีแดง `+5V` ฝั่งที่เสียบเข้าช่อง USB รถ MG3 ออก เหลือเฉพาะ **`D+` (เขียว), `D-` (ขาว), และ `GND` (ดำ)** ต่อเข้าจอรถ)
  - ส่วนไฟเลี้ยง `+5V` + `GND` ของบอร์ด Orange Pi Zero 2 ให้จ่ายแยกจากหัวชาร์จในรถ (ที่จุดบุหรี่ 12V -> 5V 2A+) เข้าที่ขา 5V/GND บน GPIO Header (Pin 2/4 = 5V, Pin 6 = GND) **คำเตือน: ถ้าจ่ายไฟเข้า GPIO 5V ต้องตัดเส้น +5V ในสาย USB ที่เสียบเข้าจอรถออกเสมอ ห้ามให้ไฟ 5V สองแหล่งชนกัน!**
- **สิ่งที่ได้ทันทีเมื่อแยกไฟ 5V:**
  1. บอร์ดจะไม่ดับอีกเลย สามารถเปิดหน้าเว็บ `http://192.168.50.1/` หรือ SSH ดู `journalctl -f` และสลับปุ่มตั้งค่าบนมือถือในรถได้สดๆ ตลอดเวลา!
  2. รัน `cat /sys/kernel/debug/usb/usbmon/1u > /data/logs/usbmon1.log` เพื่อดูระดับไมโครวินาทีเลยว่า ที่วินาที `4.916 s`:
     - **`1-1:1.0` (`0424:4501` Microchip Hub Interrupt IN)** ส่งแจ้งเตือน `PORT_CONNECTION=0` ออกมาก่อน (แปลว่าชิป Hub `0424:4501` ตั้งฮาร์ดแวร์ `ENUM_TIMEOUT` 5 วินาทีไว้ หรือเห็นสัญญาณ `D+/D-` ผิดปกติตอนสลับ PHY) **หรือ**
     - **`1-1.1` (`0789:0104`)** ตอบ `-EPROTO`/`STALL` ออกมาก่อนทั้งที่พอร์ต Hub ยังเปิดอยู่ (แปลว่าเป็นซอฟต์แวร์ใน `AS22` 100%)

---

## Lead #3 (ตรวจสอบเพิ่มเติมในชั้น USB Device Phase & AirPlay `210.81`)

1. **ตรวจสอบ Configuration ที่รถเลือกใน USB Device Phase (`ep0 config=1` vs `config=2`):**
   - ใน `CP2AA-CARPLAY.log` บรรทัด `2197`: `ep0 config=1 setup bmRequestType=0xc0 bRequest=0x53`
   - เนื่องจาก `ffs.rs` เปิด flag `CONFIG0_SETUP | ALL_CTRL_RECIP` ไว้ทั้ง 4 configs เคอร์เนล Linux จึงส่ง device-recipient vendor request เข้า `ep0` ตัวแรก (`config=1`) เสมอ แม้รถจะเลือก `SET_CONFIGURATION(2)` แล้วก็ตาม (สังเกตว่าไม่มี `Enable` บน `config=2` หรือมีแต่ยังไม่ถูก log แยกชัดเจน) ควรตรวจสอบด้วย `usbmon` หรือเช็ก `/sys/class/udc/musb-hdrc.4.auto/state` ว่าก่อน `0x40/0x51/1` รถส่ง `SET_CONFIGURATION` เบอร์อะไร และมีคำสั่ง HID `SET_REPORT` บน `config=2` หรือไม่
2. **`AirPlay 210.81` `POST /auth-setup` (`MFi-SAP`) และ `Initial Screen Sync`:**
   - ถึงแม้ `v0.3.4` (ซึ่งไม่ได้ต่อ AirPlay เลย) จะตัดที่ `4.920 s` เท่ากัน (ชี้ว่าต้นตอหลักไม่อยู่ใน AirPlay) แต่เมื่อแก้ตัวจับเวลา `5.000 s` ผ่านแล้ว:
     - สังเกตว่า `/info` ของ MG3 มี `MainScreen` `takeConstraint = 1000` (`UserInitiated`) ไม่ใช่ `100` (`Anytime`) ซึ่งทำงานแสดงภาพได้แล้วในปัจจุบัน
     - สำหรับไมค์รถ (`carMic`): `/info` ยืนยันว่ารถรองรับ `speechRecognition` ที่ `24000 Hz mono` (`fmt_bit=64`) และ `telephony` ที่ `8/16/32 kHz mono` (`276`) ซึ่งโค้ด `switch_audio_mode()` ใน [client.rs](file:///d:/Works/carplay/crates/carplay-target/src/airplay/client.rs#L1882-L1955) รองรับและแปลง `24 kHz S16BE -> 16 kHz S16LE` เข้า Android Auto `CH_MIC` รอไว้พร้อมแล้ว ทันทีที่เซสชันไม่หลุดที่ 5 วินาที จะสามารถกดปุ่มไมค์ใช้งานได้ทันที
