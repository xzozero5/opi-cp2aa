//! iAP2 control-session messages: `40 40 | length(2) | message id(2) | parameters…`,
//! parameter = `length(2) | id(2) | data` (length includes its own 4-byte header).

use bytes::{BufMut, Bytes, BytesMut};

pub const SOM: [u8; 2] = [0x40, 0x40];

pub mod msg {
    pub const REQUEST_AUTHENTICATION_CERTIFICATE: u16 = 0xAA00;
    pub const AUTHENTICATION_CERTIFICATE: u16 = 0xAA01;
    pub const REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE: u16 = 0xAA02;
    pub const AUTHENTICATION_RESPONSE: u16 = 0xAA03;
    pub const AUTHENTICATION_FAILED: u16 = 0xAA04;
    pub const AUTHENTICATION_SUCCEEDED: u16 = 0xAA05;
    pub const START_IDENTIFICATION: u16 = 0x1D00;
    pub const IDENTIFICATION_INFORMATION: u16 = 0x1D01;
    pub const IDENTIFICATION_ACCEPTED: u16 = 0x1D02;
    pub const IDENTIFICATION_REJECTED: u16 = 0x1D03;
    pub const CANCEL_IDENTIFICATION: u16 = 0x1D05;
    pub const IDENTIFICATION_INFORMATION_UPDATE: u16 = 0x1D06;
    pub const DEVICE_INFORMATION_UPDATE: u16 = 0x4E09;
    pub const DEVICE_LANGUAGE_UPDATE: u16 = 0x4E0A;
    pub const DEVICE_TIME_UPDATE: u16 = 0x4E0B;
    pub const DEVICE_UUID_UPDATE: u16 = 0x4E0C;
    pub const WIRELESS_CARPLAY_UPDATE: u16 = 0x4E0D;
    pub const DEVICE_TRANSPORT_IDENTIFIER_NOTIFICATION: u16 = 0x4E0E;
    pub const START_POWER_UPDATES: u16 = 0xAE00;
    pub const POWER_UPDATE: u16 = 0xAE01;
    pub const STOP_POWER_UPDATES: u16 = 0xAE02;
    pub const POWER_SOURCE_UPDATE: u16 = 0xAE03;

    pub fn name(id: u16) -> &'static str {
        match id {
            REQUEST_AUTHENTICATION_CERTIFICATE => "RequestAuthenticationCertificate",
            AUTHENTICATION_CERTIFICATE => "AuthenticationCertificate",
            REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE => "RequestAuthenticationChallengeResponse",
            AUTHENTICATION_RESPONSE => "AuthenticationResponse",
            AUTHENTICATION_FAILED => "AuthenticationFailed",
            AUTHENTICATION_SUCCEEDED => "AuthenticationSucceeded",
            START_IDENTIFICATION => "StartIdentification",
            IDENTIFICATION_INFORMATION => "IdentificationInformation",
            IDENTIFICATION_ACCEPTED => "IdentificationAccepted",
            IDENTIFICATION_REJECTED => "IdentificationRejected",
            CANCEL_IDENTIFICATION => "CancelIdentification",
            IDENTIFICATION_INFORMATION_UPDATE => "IdentificationInformationUpdate",
            DEVICE_INFORMATION_UPDATE => "DeviceInformationUpdate",
            DEVICE_LANGUAGE_UPDATE => "DeviceLanguageUpdate",
            DEVICE_TIME_UPDATE => "DeviceTimeUpdate",
            DEVICE_UUID_UPDATE => "DeviceUUIDUpdate",
            WIRELESS_CARPLAY_UPDATE => "WirelessCarPlayUpdate",
            DEVICE_TRANSPORT_IDENTIFIER_NOTIFICATION => "DeviceTransportIdentifierNotification",
            START_POWER_UPDATES => "StartPowerUpdates",
            POWER_UPDATE => "PowerUpdate",
            STOP_POWER_UPDATES => "StopPowerUpdates",
            POWER_SOURCE_UPDATE => "PowerSourceUpdate",
            _ => "Unknown",
        }
    }
}

/// Parameter ids inside IdentificationInformation (subset we log by name).
pub mod ident {
    pub const NAME: u16 = 0;
    pub const MODEL_IDENTIFIER: u16 = 1;
    pub const MANUFACTURER: u16 = 2;
    pub const SERIAL_NUMBER: u16 = 3;
    pub const FIRMWARE_VERSION: u16 = 4;
    pub const HARDWARE_VERSION: u16 = 5;
    pub const MESSAGES_SENT_BY_ACCESSORY: u16 = 6;
    pub const MESSAGES_RECEIVED_FROM_DEVICE: u16 = 7;
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ControlError {
    #[error("message too short ({0} bytes)")]
    Short(usize),
    #[error("bad start of message {0:02x}{1:02x}")]
    BadSom(u8, u8),
    #[error("length field {field} does not match buffer {actual}")]
    Length { field: usize, actual: usize },
    #[error("malformed parameter at offset {0}")]
    Param(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub id: u16,
    pub data: Bytes,
}

impl Param {
    pub fn group(id: u16, children: &[Param]) -> Param {
        let mut data = BytesMut::new();
        for child in children {
            data.put_u16((4 + child.data.len()) as u16);
            data.put_u16(child.id);
            data.extend_from_slice(&child.data);
        }
        Param::new(id, data.freeze())
    }
    pub fn new(id: u16, data: impl Into<Bytes>) -> Param {
        Param {
            id,
            data: data.into(),
        }
    }
    /// UTF-8 strings in iAP2 are NUL-terminated.
    pub fn string(id: u16, s: &str) -> Param {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        Param::new(id, v)
    }
    pub fn as_str(&self) -> Option<&str> {
        let d = self.data.strip_suffix(&[0]).unwrap_or(&self.data);
        std::str::from_utf8(d).ok()
    }
    pub fn children(&self) -> Result<Vec<Param>, ControlError> {
        parse_params(&self.data)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: u16,
    pub params: Vec<Param>,
}

impl Message {
    pub fn new(id: u16) -> Message {
        Message {
            id,
            params: Vec::new(),
        }
    }
    pub fn with(mut self, p: Param) -> Message {
        self.params.push(p);
        self
    }
    pub fn param(&self, id: u16) -> Option<&Param> {
        self.params.iter().find(|p| p.id == id)
    }

    pub fn encode(&self) -> Bytes {
        let plen: usize = self.params.iter().map(|p| 4 + p.data.len()).sum();
        let mut b = BytesMut::with_capacity(6 + plen);
        b.extend_from_slice(&SOM);
        b.put_u16((6 + plen) as u16);
        b.put_u16(self.id);
        for p in &self.params {
            b.put_u16((4 + p.data.len()) as u16);
            b.put_u16(p.id);
            b.extend_from_slice(&p.data);
        }
        b.freeze()
    }

    pub fn decode(buf: &[u8]) -> Result<Message, ControlError> {
        if buf.len() < 6 {
            return Err(ControlError::Short(buf.len()));
        }
        if buf[0..2] != SOM {
            return Err(ControlError::BadSom(buf[0], buf[1]));
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if len != buf.len() {
            return Err(ControlError::Length {
                field: len,
                actual: buf.len(),
            });
        }
        let id = u16::from_be_bytes([buf[4], buf[5]]);
        Ok(Message {
            id,
            params: parse_params(&buf[6..])?,
        })
    }

    pub fn name(&self) -> &'static str {
        msg::name(self.id)
    }
}

pub fn parse_params(mut p: &[u8]) -> Result<Vec<Param>, ControlError> {
    let mut out = Vec::new();
    let mut off = 0;
    while !p.is_empty() {
        if p.len() < 4 {
            return Err(ControlError::Param(off));
        }
        let len = u16::from_be_bytes([p[0], p[1]]) as usize;
        if len < 4 || len > p.len() {
            return Err(ControlError::Param(off));
        }
        out.push(Param {
            id: u16::from_be_bytes([p[2], p[3]]),
            data: Bytes::copy_from_slice(&p[4..len]),
        });
        p = &p[len..];
        off += len;
    }
    Ok(out)
}

/// Splits a control-session byte stream that may carry several messages back to back.
pub fn split_messages(mut buf: &[u8]) -> Result<Vec<Message>, ControlError> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        if buf.len() < 4 {
            return Err(ControlError::Short(buf.len()));
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if len < 6 || len > buf.len() {
            return Err(ControlError::Length {
                field: len,
                actual: buf.len(),
            });
        }
        out.push(Message::decode(&buf[..len])?);
        buf = &buf[len..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_message_encoding() {
        let m = Message::new(msg::START_IDENTIFICATION);
        assert_eq!(&m.encode()[..], &[0x40, 0x40, 0x00, 0x06, 0x1D, 0x00]);
        assert_eq!(Message::decode(&m.encode()).unwrap(), m);
    }

    #[test]
    fn params_roundtrip_and_strings() {
        let m = Message::new(msg::IDENTIFICATION_INFORMATION)
            .with(Param::string(ident::NAME, "MG3"))
            .with(Param::new(
                ident::MESSAGES_SENT_BY_ACCESSORY,
                vec![0xAA, 0x01, 0x1D, 0x01],
            ));
        let e = m.encode();
        assert_eq!(u16::from_be_bytes([e[2], e[3]]) as usize, e.len());
        assert_eq!(&e[6..10], &[0x00, 0x08, 0x00, 0x00]);
        let d = Message::decode(&e).unwrap();
        assert_eq!(d.param(ident::NAME).unwrap().as_str(), Some("MG3"));
        assert_eq!(d, m);
    }

    #[test]
    fn nested_group_params() {
        let inner = Message::new(0).with(Param::new(1, vec![7])).encode();
        let group = Param::new(9, inner.slice(6..));
        assert_eq!(group.children().unwrap(), vec![Param::new(1, vec![7])]);
    }

    #[test]
    fn errors() {
        assert_eq!(Message::decode(&[0x40]), Err(ControlError::Short(1)));
        assert_eq!(
            Message::decode(&[0x41, 0x40, 0, 6, 0, 0]),
            Err(ControlError::BadSom(0x41, 0x40))
        );
        assert!(matches!(
            Message::decode(&[0x40, 0x40, 0, 9, 0, 0]),
            Err(ControlError::Length { .. })
        ));
        assert_eq!(
            Message::decode(&[0x40, 0x40, 0, 8, 0, 0, 0, 9]),
            Err(ControlError::Param(0))
        );
    }

    #[test]
    fn split_back_to_back() {
        let a = Message::new(msg::AUTHENTICATION_SUCCEEDED).encode();
        let b = Message::new(msg::START_IDENTIFICATION).encode();
        let joined = [a.as_ref(), b.as_ref()].concat();
        let v = split_messages(&joined).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].name(), "StartIdentification");
    }
}
