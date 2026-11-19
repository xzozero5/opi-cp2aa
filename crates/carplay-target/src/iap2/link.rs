//! iAP2 link layer: packet framing, checksums, link-synchronization payload.
//!
//! ```text
//!  0    1    2..3     4     5    6    7        8           9..n-1    n
//!  FF   5A   length   ctrl  seq  ack  session  hdr-cksum   payload   payload-cksum
//! ```
//! `length` counts the whole packet (header + payload + payload checksum).
//! Checksum = two's complement of the 8-bit sum of the covered bytes.

use bytes::{BufMut, Bytes, BytesMut};

pub const SOP: [u8; 2] = [0xFF, 0x5A];
pub const HEADER_LEN: usize = 9;
/// Sent by both ends before link sync to detect an iAP2-capable peer.
pub const DETECT: [u8; 6] = [0xFF, 0x55, 0x02, 0x00, 0xEE, 0x10];

pub mod ctrl {
    pub const SYN: u8 = 0x80;
    pub const ACK: u8 = 0x40;
    pub const EAK: u8 = 0x20;
    pub const RST: u8 = 0x10;
    pub const SLP: u8 = 0x08;
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LinkError {
    #[error("need more bytes")]
    Incomplete,
    #[error("bad start of packet {0:02x} {1:02x}")]
    BadSop(u8, u8),
    #[error("bad header checksum (got {got:02x}, want {want:02x})")]
    HeaderChecksum { got: u8, want: u8 },
    #[error("bad payload checksum (got {got:02x}, want {want:02x})")]
    PayloadChecksum { got: u8, want: u8 },
    #[error("bad length {0}")]
    BadLength(usize),
}

pub fn checksum(data: &[u8]) -> u8 {
    data.iter()
        .fold(0u8, |a, &b| a.wrapping_add(b))
        .wrapping_neg()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub control: u8,
    pub seq: u8,
    pub ack: u8,
    pub session: u8,
    pub payload: Bytes,
}

impl Packet {
    pub fn has(&self, flag: u8) -> bool {
        self.control & flag != 0
    }

    pub fn encoded_len(&self) -> usize {
        HEADER_LEN
            + if self.payload.is_empty() {
                0
            } else {
                self.payload.len() + 1
            }
    }

    pub fn encode(&self) -> Bytes {
        let len = self.encoded_len();
        let mut b = BytesMut::with_capacity(len);
        b.extend_from_slice(&SOP);
        b.put_u16(len as u16);
        b.put_u8(self.control);
        b.put_u8(self.seq);
        b.put_u8(self.ack);
        b.put_u8(self.session);
        let hc = checksum(&b[..8]);
        b.put_u8(hc);
        if !self.payload.is_empty() {
            b.extend_from_slice(&self.payload);
            b.put_u8(checksum(&self.payload));
        }
        b.freeze()
    }

    /// Decode one packet from the front of `buf`. Returns the packet and bytes consumed.
    pub fn decode(buf: &[u8]) -> Result<(Packet, usize), LinkError> {
        if buf.len() < HEADER_LEN {
            return Err(LinkError::Incomplete);
        }
        if buf[0..2] != SOP {
            return Err(LinkError::BadSop(buf[0], buf[1]));
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if len < HEADER_LEN || len == HEADER_LEN + 1 {
            return Err(LinkError::BadLength(len));
        }
        let want = checksum(&buf[..8]);
        if buf[8] != want {
            return Err(LinkError::HeaderChecksum { got: buf[8], want });
        }
        if buf.len() < len {
            return Err(LinkError::Incomplete);
        }
        let payload = if len > HEADER_LEN {
            let p = &buf[HEADER_LEN..len - 1];
            let want = checksum(p);
            if buf[len - 1] != want {
                return Err(LinkError::PayloadChecksum {
                    got: buf[len - 1],
                    want,
                });
            }
            Bytes::copy_from_slice(p)
        } else {
            Bytes::new()
        };
        Ok((
            Packet {
                control: buf[4],
                seq: buf[5],
                ack: buf[6],
                session: buf[7],
                payload,
            },
            len,
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionDef {
    pub id: u8,
    /// 0 = control, 1 = file transfer, 2 = external accessory
    pub kind: u8,
    pub version: u8,
}

pub const SESSION_CONTROL: u8 = 0;
pub const SESSION_FILE_TRANSFER: u8 = 1;
pub const SESSION_EXTERNAL_ACCESSORY: u8 = 2;

/// Link Synchronization Payload carried in SYN / SYN+ACK packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPayload {
    pub version: u8,
    pub max_outstanding: u8,
    pub max_packet_len: u16,
    pub retransmit_timeout_ms: u16,
    pub cumulative_ack_timeout_ms: u16,
    pub max_retransmissions: u8,
    pub max_cumulative_acks: u8,
    pub sessions: Vec<SessionDef>,
}

impl Default for SyncPayload {
    fn default() -> Self {
        SyncPayload {
            version: 1,
            max_outstanding: 4,
            max_packet_len: 4096,
            retransmit_timeout_ms: 1500,
            cumulative_ack_timeout_ms: 22,
            max_retransmissions: 30,
            max_cumulative_acks: 3,
            sessions: vec![SessionDef {
                id: 10,
                kind: SESSION_CONTROL,
                version: 2,
            }],
        }
    }
}

impl SyncPayload {
    pub fn encode(&self) -> Bytes {
        let mut b = BytesMut::with_capacity(10 + 3 * self.sessions.len());
        b.put_u8(self.version);
        b.put_u8(self.max_outstanding);
        b.put_u16(self.max_packet_len);
        b.put_u16(self.retransmit_timeout_ms);
        b.put_u16(self.cumulative_ack_timeout_ms);
        b.put_u8(self.max_retransmissions);
        b.put_u8(self.max_cumulative_acks);
        for s in &self.sessions {
            b.put_u8(s.id);
            b.put_u8(s.kind);
            b.put_u8(s.version);
        }
        b.freeze()
    }

    pub fn decode(p: &[u8]) -> Result<SyncPayload, LinkError> {
        if p.len() < 10 || (p.len() - 10) % 3 != 0 {
            return Err(LinkError::BadLength(p.len()));
        }
        let sessions = p[10..]
            .chunks_exact(3)
            .map(|c| SessionDef {
                id: c[0],
                kind: c[1],
                version: c[2],
            })
            .collect();
        Ok(SyncPayload {
            version: p[0],
            max_outstanding: p[1],
            max_packet_len: u16::from_be_bytes([p[2], p[3]]),
            retransmit_timeout_ms: u16::from_be_bytes([p[4], p[5]]),
            cumulative_ack_timeout_ms: u16::from_be_bytes([p[6], p[7]]),
            max_retransmissions: p[8],
            max_cumulative_acks: p[9],
            sessions,
        })
    }

    pub fn control_session_id(&self) -> Option<u8> {
        self.sessions
            .iter()
            .find(|s| s.kind == SESSION_CONTROL)
            .map(|s| s.id)
    }
}

/// Incremental stream deframer: feeds raw USB bulk bytes, yields detect markers and packets,
/// resynchronising on garbage by scanning for the next `FF`.
#[derive(Default)]
pub struct Deframer {
    buf: BytesMut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Detect,
    Packet(Packet),
    /// Bytes skipped while resynchronising (logged by the caller).
    Garbage(Bytes),
}

impl Deframer {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_frame(&mut self) -> Option<Frame> {
        if self.buf.len() < 2 {
            return None;
        }
        if self.buf.starts_with(&DETECT[..2]) {
            if self.buf.len() < DETECT.len() {
                return None;
            }
            if self.buf[..DETECT.len()] == DETECT {
                let _ = self.buf.split_to(DETECT.len());
                return Some(Frame::Detect);
            }
        }
        if self.buf.starts_with(&SOP) {
            match Packet::decode(&self.buf) {
                Ok((p, n)) => {
                    let _ = self.buf.split_to(n);
                    return Some(Frame::Packet(p));
                }
                Err(LinkError::Incomplete) => return None,
                Err(_) => {
                    let g = self.buf.split_to(1).freeze();
                    return Some(Frame::Garbage(g));
                }
            }
        }
        let skip = self.buf[1..]
            .iter()
            .position(|&b| b == 0xFF)
            .map(|p| p + 1)
            .unwrap_or(self.buf.len());
        let g = self.buf.split_to(skip).freeze();
        Some(Frame::Garbage(g))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_is_twos_complement() {
        assert_eq!(checksum(&[]), 0);
        assert_eq!(checksum(&[0x01]), 0xFF);
        let d = [0xFF, 0x5A, 0x00, 0x1A, 0x80, 0x2B, 0x00, 0x00];
        let c = checksum(&d);
        assert_eq!(d.iter().fold(c, |a, &b| a.wrapping_add(b)), 0);
    }

    #[test]
    fn empty_ack_packet_roundtrip() {
        let p = Packet {
            control: ctrl::ACK,
            seq: 0x2C,
            ack: 0x11,
            session: 0,
            payload: Bytes::new(),
        };
        let e = p.encode();
        assert_eq!(e.len(), 9);
        assert_eq!(&e[..8], &[0xFF, 0x5A, 0x00, 0x09, 0x40, 0x2C, 0x11, 0x00]);
        let (d, n) = Packet::decode(&e).unwrap();
        assert_eq!(n, 9);
        assert_eq!(d, p);
    }

    #[test]
    fn syn_with_sync_payload_roundtrip() {
        let sp = SyncPayload::default();
        let p = Packet {
            control: ctrl::SYN,
            seq: 0x2B,
            ack: 0,
            session: 0,
            payload: sp.encode(),
        };
        let e = p.encode();
        assert_eq!(e.len(), 9 + 13 + 1);
        assert_eq!(u16::from_be_bytes([e[2], e[3]]) as usize, e.len());
        let (d, _) = Packet::decode(&e).unwrap();
        assert!(d.has(ctrl::SYN));
        let sp2 = SyncPayload::decode(&d.payload).unwrap();
        assert_eq!(sp2, sp);
        assert_eq!(sp2.control_session_id(), Some(10));
    }

    #[test]
    fn decode_rejects_corruption() {
        let p = Packet {
            control: ctrl::ACK,
            seq: 1,
            ack: 2,
            session: 10,
            payload: Bytes::from_static(b"hi"),
        };
        let mut e = p.encode().to_vec();
        assert_eq!(Packet::decode(&e[..5]), Err(LinkError::Incomplete));
        assert_eq!(Packet::decode(&e[..10]), Err(LinkError::Incomplete));
        e[10] ^= 1;
        assert!(matches!(
            Packet::decode(&e),
            Err(LinkError::PayloadChecksum { .. })
        ));
        e[10] ^= 1;
        e[5] ^= 1;
        assert!(matches!(
            Packet::decode(&e),
            Err(LinkError::HeaderChecksum { .. })
        ));
    }

    #[test]
    fn deframer_resyncs_and_detects() {
        let p = Packet {
            control: ctrl::ACK,
            seq: 5,
            ack: 6,
            session: 10,
            payload: Bytes::from_static(&[1, 2, 3]),
        };
        let mut d = Deframer::default();
        d.push(&[0x00, 0x13]);
        d.push(&DETECT);
        let e = p.encode();
        d.push(&e[..4]);
        assert!(matches!(d.next_frame(), Some(Frame::Garbage(_))));
        assert_eq!(d.next_frame(), Some(Frame::Detect));
        assert_eq!(d.next_frame(), None);
        d.push(&e[4..]);
        assert_eq!(d.next_frame(), Some(Frame::Packet(p)));
        assert_eq!(d.next_frame(), None);
    }
}
