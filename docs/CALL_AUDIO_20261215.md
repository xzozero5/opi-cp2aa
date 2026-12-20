# ผลตรวจเสียงโทรจาก SD — 15 ธันวาคม 2026

ตรวจ SD ที่ Windows แสดงเป็น E: โดยอ่านอย่างเดียว เก็บสำเนาพาร์ทิชันข้อมูลก่อนตรวจ และ replay journal เฉพาะสำเนาทำงาน ไม่มีการเขียน แฟลช หรือฟอร์แมต SD

## หลักฐาน

- รุ่นที่ทดสอบคือ **v0.8.13** ยืนยันจาก release manifest และ daemon startup
- กู้ล็อก 8 ไฟล์ รวม 105,436 บรรทัด: CarPlay, daemon, diagnostics, health ปัจจุบัน/ก่อนหน้า, USB และ USBMON ปัจจุบัน/ก่อนหน้า เก็บ hash ใน [evidence.json](../dist/MG3-logs/20261215-sd-v0813/evidence.json)
- พบ SCO 5 สาย: 3 สายรับข้อมูลศูนย์ทั้งหมด อีก 2 สายมี PCM ค้าง `ff7f` และตัวอย่างอิ่มตัว 61,708 / 103,634 samples ดู [calls.json](../dist/MG3-logs/20261215-sd-v0813/calls.json)
- CarPlay เปิด telephony และรับข้อมูลไมค์รถที่ไม่เป็นศูนย์ ส่งออก Bluetooth ได้ทุกสาย แต่จำนวน packet ไม่ยืนยันว่าปลายสายได้ยิน
- Controller-global voice setting และ socket setting ถูกต้องที่ `0x0060` และไม่มี deferred-accept failure จึงตัดสมมติฐานเดิมเรื่องตั้งค่านี้ไม่ทันสำหรับสายที่ตรวจได้
- ระบุจุดผิดปกติได้ในเส้นทางรับเสียง Bluetooth CVSD ก่อนเข้า mixer ลำโพงรถ ยังแยกไม่ได้ว่าเกิดจากโทรศัพท์ ชิป Bluetooth หรือเฟิร์มแวร์ และล็อกไม่ระบุว่าสายใดเป็น Discord

## การแก้ไข v0.8.14

เพิ่ม HFP codec negotiation และ software mSBC 16 kHz ทั้งรับและส่ง ใช้ transparent SCO เพื่อเลี่ยงเส้นทาง controller-decoded CVSD ที่ให้ข้อมูลผิดปกติ ไม่แก้ด้วยการเดาสลับ byte order รุ่นนี้ยังรองรับ CVSD หากโทรศัพท์ไม่เลือก mSBC ดังนั้นกรณี fallback ยังมีข้อจำกัดเดิม เพิ่มล็อก codec, จำนวน valid/invalid frames และระดับเสียงรับ/ส่ง โดยไม่บันทึกบทสนทนา

ผ่าน fmt, clippy, 267 tests, ARM64 release build และตรวจระบบไฟล์/manifest/binary ใน image ผ่าน QEMU ทดสอบ codec เทียบ FFmpeg ทั้งสองทิศทาง และ ARM64 ให้ผล byte-identical กับ native reference การทดสอบเหล่านี้ยังไม่ยืนยัน transparent SCO ของชิปจริงหรือเสียงในรถ

## วิธีทดสอบในรถ

1. ใช้อิมเมจ v0.8.14 จาก `dist` และตรวจ checksum ก่อนเขียนการ์ด
2. ลบคู่ Bluetooth `OPi-CP2AA` เดิมบนโทรศัพท์ แล้ว pair ใหม่หนึ่งครั้ง เพื่อโหลด wideband HFP features ใหม่ เปิด Call audio และเลือก OPi-CP2AA เป็นเส้นทางเสียงตอนโทร
3. ทดสอบโทรศัพท์และ Discord อย่างละอย่างน้อย 30 วินาที ให้ทั้งสองฝ่ายสลับกันพูด ตรวจลำโพงรถและให้ปลายสายยืนยันเสียงจากไมค์รถ
4. ถ้ายังไม่ได้ ส่ง log bundle จาก Web UI หรือปิดบอร์ดแล้วนำ SD กลับมาตรวจ พร้อมเวลาที่เกิดอาการ ล็อกควรเลือก `codec_id=2`, `mSBC transparent SCO connected` และมี valid RX frames หากยังเลือก CVSD หรือไม่มี valid H2 frames ต้องตรวจ transport ฮาร์ดแวร์ต่อ

การเก็บ health/network/USB และ buffer telemetry จาก v0.8.13 ยังคงอยู่ เรื่อง YouTube กระตุกหรือ PAN หลุดต้องเทียบช่วงอาการกับ telemetry ไม่ใช่สรุปจาก packet เสียงชุดนี้
