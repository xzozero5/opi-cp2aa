//! Android Open Accessory 2.0 handshake control requests (USB vendor requests on EP0).
//!
//! Sequence: GET_PROTOCOL (51) -> SEND_STRING (52) x6 -> START (53). The phone re-enumerates as
//! Google 18d1:2d00/2d01. See https://source.android.com/docs/core/interaction/accessories/aoa2.

pub const GOOGLE_VID: u16 = 0x18D1;
pub const AOA_PID_ACCESSORY: u16 = 0x2D00;
pub const AOA_PID_ACCESSORY_ADB: u16 = 0x2D01;
pub const AOA_PID_AUDIO: u16 = 0x2D02;
pub const AOA_PID_RANGE: std::ops::RangeInclusive<u16> = 0x2D00..=0x2D05;

pub const REQ_GET_PROTOCOL: u8 = 51;
pub const REQ_SEND_STRING: u8 = 52;
pub const REQ_START: u8 = 53;

/// bmRequestType for the three steps.
pub const RT_GET_PROTOCOL: u8 = 0xC0; // vendor, device-to-host
pub const RT_SEND_STRING: u8 = 0x40; // vendor, host-to-device
pub const RT_START: u8 = 0x40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum AoaString {
    Manufacturer = 0,
    Model = 1,
    Description = 2,
    Version = 3,
    Uri = 4,
    Serial = 5,
}

/// The identity we present as a head unit. Android Auto keys off manufacturer/model = "Android".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessoryIdentity {
    pub manufacturer: String,
    pub model: String,
    pub description: String,
    pub version: String,
    pub uri: String,
    pub serial: String,
}

impl Default for AccessoryIdentity {
    fn default() -> Self {
        AccessoryIdentity {
            manufacturer: "Android".into(),
            model: "Android Auto".into(),
            description: "OPi-CP2AA".into(),
            version: "2.0.1".into(),
            uri: "https://www.android.com/auto".into(),
            serial: "0000000000000001".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlRequest {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    /// NUL-terminated payload for SEND_STRING; empty otherwise.
    pub data: Vec<u8>,
}

impl AccessoryIdentity {
    fn string(&self, which: AoaString) -> &str {
        match which {
            AoaString::Manufacturer => &self.manufacturer,
            AoaString::Model => &self.model,
            AoaString::Description => &self.description,
            AoaString::Version => &self.version,
            AoaString::Uri => &self.uri,
            AoaString::Serial => &self.serial,
        }
    }

    /// The full ordered control-request script to put a phone into accessory mode.
    pub fn handshake(&self) -> Vec<ControlRequest> {
        let mut v = Vec::with_capacity(7);
        v.push(ControlRequest {
            request_type: RT_GET_PROTOCOL,
            request: REQ_GET_PROTOCOL,
            value: 0,
            index: 0,
            data: vec![0, 0], // host reads 2 bytes (protocol version) back
        });
        for which in [
            AoaString::Manufacturer,
            AoaString::Model,
            AoaString::Description,
            AoaString::Version,
            AoaString::Uri,
            AoaString::Serial,
        ] {
            let mut data = self.string(which).as_bytes().to_vec();
            data.push(0);
            v.push(ControlRequest {
                request_type: RT_SEND_STRING,
                request: REQ_SEND_STRING,
                value: 0,
                index: which as u16,
                data,
            });
        }
        v.push(ControlRequest {
            request_type: RT_START,
            request: REQ_START,
            value: 0,
            index: 0,
            data: vec![],
        });
        v
    }
}

/// Protocol version from GET_PROTOCOL reply must be >= 2 for AOA2 features.
pub fn protocol_version(reply: &[u8]) -> Option<u16> {
    if reply.len() < 2 {
        return None;
    }
    Some(u16::from_le_bytes([reply[0], reply[1]]))
}

pub fn is_accessory_pid(pid: u16) -> bool {
    AOA_PID_RANGE.contains(&pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_is_get_then_six_strings_then_start() {
        let h = AccessoryIdentity::default().handshake();
        assert_eq!(h.len(), 8);
        assert_eq!(h[0].request, REQ_GET_PROTOCOL);
        assert_eq!(h[0].request_type, 0xC0);
        for (i, which) in [0u16, 1, 2, 3, 4, 5].iter().enumerate() {
            assert_eq!(h[i + 1].request, REQ_SEND_STRING);
            assert_eq!(h[i + 1].index, *which);
            assert_eq!(*h[i + 1].data.last().unwrap(), 0); // NUL terminated
        }
        assert_eq!(h[7].request, REQ_START);
        assert_eq!(h[1].data, b"Android\0");
    }

    #[test]
    fn protocol_and_pid_helpers() {
        assert_eq!(protocol_version(&[2, 0]), Some(2));
        assert_eq!(protocol_version(&[1]), None);
        assert!(is_accessory_pid(AOA_PID_ACCESSORY));
        assert!(is_accessory_pid(AOA_PID_ACCESSORY_ADB));
        assert!(!is_accessory_pid(0x4EE1));
    }
}
