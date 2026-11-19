//! AirPlay screen-stream packetizer: wraps each H.264 access unit in the AirPlay stream header the
//! CarPlay video channel expects, carrying AVCC-framed NAL units (GUARDRAIL 3: no decode/re-encode;
//! the bytes come straight from [`crate::h264`] / the bridge ring).

use crate::h264::{avcc_record, AccessUnit};
use bytes::{BufMut, Bytes, BytesMut};

pub const STREAM_HEADER_LEN: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum StreamPayloadType {
    /// A coded picture (AVCC NAL units).
    Video = 0,
    /// avcC codec configuration record (sent before the first IDR and on resolution change).
    CodecData = 1,
    /// Heartbeat / no payload.
    Heartbeat = 2,
}

/// The 128-byte AirPlay stream header. Layout follows the mirroring stream: a little-endian u32
/// payload length, a u16 payload type, a u16 flag word, then an NTP-style timestamp, the rest
/// reserved (zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamHeader {
    pub payload_len: u32,
    pub payload_type: StreamPayloadType,
    pub flags: u16,
    pub timestamp_ntp: u64,
}

impl StreamHeader {
    pub fn new(
        payload_type: StreamPayloadType,
        payload_len: u32,
        timestamp_ntp: u64,
    ) -> StreamHeader {
        StreamHeader {
            payload_len,
            payload_type,
            flags: 0,
            timestamp_ntp,
        }
    }

    pub fn encode(&self) -> [u8; STREAM_HEADER_LEN] {
        let mut h = [0u8; STREAM_HEADER_LEN];
        h[0..4].copy_from_slice(&self.payload_len.to_le_bytes());
        h[4..6].copy_from_slice(&(self.payload_type as u16).to_le_bytes());
        h[6..8].copy_from_slice(&self.flags.to_le_bytes());
        h[8..16].copy_from_slice(&self.timestamp_ntp.to_le_bytes());
        h
    }

    pub fn decode(b: &[u8]) -> Option<StreamHeader> {
        if b.len() < STREAM_HEADER_LEN {
            return None;
        }
        let payload_type = match u16::from_le_bytes([b[4], b[5]]) {
            0 => StreamPayloadType::Video,
            1 => StreamPayloadType::CodecData,
            _ => StreamPayloadType::Heartbeat,
        };
        Some(StreamHeader {
            payload_len: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            payload_type,
            flags: u16::from_le_bytes([b[6], b[7]]),
            timestamp_ntp: u64::from_le_bytes(b[8..16].try_into().ok()?),
        })
    }
}

/// Convert a 90 kHz PTS into the NTP-style fixed-point timestamp AirPlay uses (seconds.fraction).
pub fn pts90k_to_ntp(pts_90khz: u64) -> u64 {
    let secs = pts_90khz / 90_000;
    let rem = pts_90khz % 90_000;
    (secs << 32) | ((rem << 32) / 90_000)
}

/// Build a video stream packet (header + AVCC payload) for one access unit.
pub fn packetize_frame(avcc: &Bytes, pts_90khz: u64) -> Bytes {
    let hdr = StreamHeader::new(
        StreamPayloadType::Video,
        avcc.len() as u32,
        pts90k_to_ntp(pts_90khz),
    );
    let mut b = BytesMut::with_capacity(STREAM_HEADER_LEN + avcc.len());
    b.put_slice(&hdr.encode());
    b.extend_from_slice(avcc);
    b.freeze()
}

/// Build the codec-data packet (avcC record) from an access unit that carries SPS+PPS.
/// Per AirPlay CarPlay screen stream spec (`OP_VIDEO_CONFIG` = 1), `params[0]` (`h[8..16]`) is 0.
pub fn packetize_codec_data(au: &AccessUnit, _pts_90khz: u64) -> Option<Bytes> {
    let sps = au.sps()?;
    let pps = au.pps()?;
    let record = avcc_record(sps, pps);
    let hdr = StreamHeader::new(StreamPayloadType::CodecData, record.len() as u32, 0);
    let mut b = BytesMut::with_capacity(STREAM_HEADER_LEN + record.len());
    b.put_slice(&hdr.encode());
    b.extend_from_slice(&record);
    Some(b.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn header_roundtrip() {
        let h = StreamHeader::new(StreamPayloadType::Video, 1234, 0x0000_0001_8000_0000);
        let e = h.encode();
        assert_eq!(e.len(), 128);
        assert_eq!(&e[0..4], &1234u32.to_le_bytes());
        assert_eq!(&e[4..6], &0u16.to_le_bytes());
        let d = StreamHeader::decode(&e).unwrap();
        assert_eq!(d, h);
    }

    #[test]
    fn ntp_conversion() {
        assert_eq!(pts90k_to_ntp(90_000) >> 32, 1); // exactly 1 second
        assert_eq!(pts90k_to_ntp(0), 0);
        let half = pts90k_to_ntp(45_000);
        assert_eq!(half >> 32, 0);
        assert_eq!(half & 0xffff_ffff, 0x8000_0000); // .5
    }

    #[test]
    fn packetize_prefixes_header() {
        let avcc = Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]);
        let pkt = packetize_frame(&avcc, 90_000);
        assert_eq!(pkt.len(), 128 + avcc.len());
        let h = StreamHeader::decode(&pkt).unwrap();
        assert_eq!(h.payload_type, StreamPayloadType::Video);
        assert_eq!(h.payload_len, avcc.len() as u32);
        assert_eq!(&pkt[128..], avcc.as_ref());
    }

    #[test]
    fn codec_data_from_sps_pps() {
        let au = AccessUnit {
            nals: vec![
                Bytes::from_static(&[0x67, 0x42, 0xc0, 0x1f, 0xaa]),
                Bytes::from_static(&[0x68, 0xce, 0x38, 0x80]),
                Bytes::from_static(&[0x65, 0x88]),
            ],
        };
        let pkt = packetize_codec_data(&au, 0).unwrap();
        let h = StreamHeader::decode(&pkt).unwrap();
        assert_eq!(h.payload_type, StreamPayloadType::CodecData);
        assert_eq!(&pkt[128], &1); // avcC configurationVersion
                                   // AU without PPS yields nothing
        let np = AccessUnit {
            nals: vec![Bytes::from_static(&[0x65, 1])],
        };
        assert!(packetize_codec_data(&np, 0).is_none());
    }
}
