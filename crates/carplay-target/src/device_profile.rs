//! USB device-phase descriptors for the phone side of wired CarPlay.
//!
//! Reference layout: Apple CarPlay USB accessory device configuration descriptors.
//! These descriptors describe compatibility interfaces during enumeration;
//! they do not implement PTP, usbmux or ipheth data services.

use bytes::{BufMut, BytesMut};

pub const CONFIG_LABELS: [&str; 4] = [
    "PTP",
    "iPod USB Interface",
    "PTP + Apple Mobile Device",
    "PTP + Apple Mobile Device + Apple USB Ethernet",
];

/// Generate the vendor HID report schema: input IDs 1..12, output IDs 13..21.
pub fn hid_report() -> Vec<u8> {
    let mut b = vec![
        0x06, 0, 0xff, 0x09, 1, 0xa1, 1, 0x75, 8, 0x26, 0x80, 0, 0x15, 0,
    ];
    let sizes: [u16; 21] = [
        5, 9, 13, 17, 25, 49, 95, 193, 257, 385, 513, 767, 5, 9, 13, 17, 25, 49, 95, 193, 255,
    ];
    for (i, size) in sizes.iter().enumerate() {
        b.extend_from_slice(&[0x09, 1, 0x85, (i + 1) as u8]);
        if *size <= 255 {
            b.extend_from_slice(&[0x95, *size as u8]);
        } else {
            b.push(0x96);
            b.extend_from_slice(&size.to_le_bytes());
        }
        b.extend_from_slice(&[if i < 12 { 0x82 } else { 0x92 }, 2, 1]);
    }
    b.push(0xc0);
    b
}

struct Descriptors {
    bytes: BytesMut,
    count: u32,
    high_speed: bool,
}

impl Descriptors {
    fn add(&mut self, d: &[u8]) {
        self.count += 1;
        self.bytes.extend_from_slice(d);
    }

    fn interface(&mut self, n: u8, alt: u8, endpoints: u8, class: [u8; 3], string: u8) {
        self.add(&[
            9, 4, n, alt, endpoints, class[0], class[1], class[2], string,
        ]);
    }

    fn endpoint(&mut self, address: u8, interrupt: bool) {
        let size: u16 = if self.high_speed && !interrupt {
            512
        } else {
            64
        };
        let interval = if interrupt {
            if self.high_speed {
                7
            } else {
                8
            }
        } else {
            0
        };
        let s = size.to_le_bytes();
        self.add(&[
            7,
            5,
            address,
            if interrupt { 3 } else { 2 },
            s[0],
            s[1],
            interval,
        ]);
    }

    fn for_config(config: u8, high_speed: bool) -> Self {
        let mut d = Self {
            bytes: BytesMut::new(),
            count: 0,
            high_speed,
        };
        if config == 2 {
            // Kernel uac1 is linked first and occupies interfaces 0 and 1.
            // FunctionFS remaps this local interface number to wire interface 2.
            d.interface(0, 0, 1, [3, 0, 0], 0);
            let len = (hid_report().len() as u16).to_le_bytes();
            d.add(&[9, 0x21, 0x11, 1, 0, 1, 0x22, len[0], len[1]]);
            d.endpoint(0x83, true);
        } else {
            d.interface(0, 0, 3, [6, 1, 1], 0);
            d.endpoint(0x02, false);
            d.endpoint(0x81, false);
            d.endpoint(0x83, true);
            if config >= 3 {
                d.interface(1, 0, 2, [0xff, 0xfe, 2], 1);
                d.endpoint(0x04, false);
                d.endpoint(0x85, false);
            }
            if config == 4 {
                d.interface(2, 0, 0, [0xff, 0xfd, 1], 0);
                d.interface(2, 1, 2, [0xff, 0xfd, 1], 0);
                d.endpoint(0x86, false);
                d.endpoint(0x05, false);
            }
        }
        d
    }
}

pub fn descriptors_blob(config: u8) -> Vec<u8> {
    assert!((1..=4).contains(&config));
    let fs = Descriptors::for_config(config, false);
    let hs = Descriptors::for_config(config, true);
    let mut b = BytesMut::new();
    b.put_u32_le(3); // FunctionFS v2
    b.put_u32_le((20 + fs.bytes.len() + hs.bytes.len()) as u32);
    b.put_u32_le(0xc3); // FS, HS, all recipients, config-zero requests
    b.put_u32_le(fs.count);
    b.put_u32_le(hs.count);
    b.extend_from_slice(&fs.bytes);
    b.extend_from_slice(&hs.bytes);
    b.to_vec()
}

pub fn strings_blob() -> Vec<u8> {
    let name = b"Apple USB Multiplexor\0";
    let mut b = BytesMut::new();
    for value in [2, (18 + name.len()) as u32, 1, 1] {
        b.put_u32_le(value);
    }
    b.put_u16_le(0x409);
    b.extend_from_slice(name);
    b.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_descriptor_sets_have_valid_lengths_counts_and_endpoint_limits() {
        for config in 1..=4 {
            let b = descriptors_blob(config);
            assert_eq!(
                u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize,
                b.len()
            );
            let mut pos = 20;
            for speed in 0..2 {
                let count =
                    u32::from_le_bytes(b[12 + speed * 4..16 + speed * 4].try_into().unwrap());
                for _ in 0..count {
                    let size = b[pos] as usize;
                    assert!(size >= 2 && pos + size <= b.len());
                    if b[pos + 1] == 5 {
                        let mps = u16::from_le_bytes([b[pos + 4], b[pos + 5]]);
                        assert!(mps <= if speed == 0 { 64 } else { 512 });
                    }
                    pos += size;
                }
            }
            assert_eq!(pos, b.len());
        }
    }

    #[test]
    fn hid_descriptor_matches_report_and_all_ids_are_unique() {
        let report = hid_report();
        assert_eq!(report.len(), 208);
        let ids: Vec<_> = report
            .windows(2)
            .filter(|w| w[0] == 0x85)
            .map(|w| w[1])
            .collect();
        assert_eq!(ids, (1..=21).collect::<Vec<_>>());
        let cfg = descriptors_blob(2);
        assert_eq!(&cfg[29..38], &[9, 0x21, 0x11, 1, 0, 1, 0x22, 208, 0]);
    }
}
