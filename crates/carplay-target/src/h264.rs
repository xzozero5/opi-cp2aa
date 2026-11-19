//! Zero-copy H.264 Annex-B helpers (GUARDRAIL 3: we only ever re-frame, never decode pixels).

use bytes::{BufMut, Bytes, BytesMut};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalType {
    Slice,
    Idr,
    Sei,
    Sps,
    Pps,
    Aud,
    Other(u8),
}

impl NalType {
    pub fn of(nal: &[u8]) -> NalType {
        match nal.first().map(|b| b & 0x1f) {
            Some(1) => NalType::Slice,
            Some(5) => NalType::Idr,
            Some(6) => NalType::Sei,
            Some(7) => NalType::Sps,
            Some(8) => NalType::Pps,
            Some(9) => NalType::Aud,
            Some(t) => NalType::Other(t),
            None => NalType::Other(0),
        }
    }
    pub fn is_vcl(self) -> bool {
        matches!(self, NalType::Slice | NalType::Idr)
    }
}

/// Split an Annex-B byte stream into NAL units (start codes removed). Slices share `data`'s buffer.
pub fn split_annexb(data: &Bytes) -> Vec<Bytes> {
    let b = &data[..];
    let mut starts = Vec::new(); // (start_code_pos, payload_pos)
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            let sc = if i > 0 && b[i - 1] == 0 { i - 1 } else { i };
            starts.push((sc, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &(_, p)) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map(|&(sc, _)| sc).unwrap_or(b.len());
        // trailing_zero_8bits belong to the next start code, strip them
        let mut e = end;
        while e > p && b[e - 1] == 0 && k + 1 < starts.len() {
            e -= 1;
        }
        if e > p {
            out.push(data.slice(p..e));
        }
    }
    out
}

/// One coded picture plus any parameter sets / SEI that precede it.
#[derive(Debug, Clone)]
pub struct AccessUnit {
    pub nals: Vec<Bytes>,
}

impl AccessUnit {
    pub fn is_idr(&self) -> bool {
        self.nals.iter().any(|n| NalType::of(n) == NalType::Idr)
    }
    pub fn sps(&self) -> Option<&Bytes> {
        self.nals.iter().find(|n| NalType::of(n) == NalType::Sps)
    }
    pub fn pps(&self) -> Option<&Bytes> {
        self.nals.iter().find(|n| NalType::of(n) == NalType::Pps)
    }
    /// AVCC framing: 4-byte big-endian length before every non-AUD NAL (AirPlay screen stream format).
    pub fn to_avcc(&self) -> Bytes {
        let len: usize = self
            .nals
            .iter()
            .filter(|n| NalType::of(n) != NalType::Aud)
            .map(|n| n.len() + 4)
            .sum();
        let mut out = BytesMut::with_capacity(len);
        for n in self.nals.iter().filter(|n| NalType::of(n) != NalType::Aud) {
            out.put_u32(n.len() as u32);
            out.extend_from_slice(n);
        }
        out.freeze()
    }
}

pub fn to_avcc(nals: &[Bytes]) -> Bytes {
    let len: usize = nals.iter().map(|n| n.len() + 4).sum();
    let mut out = BytesMut::with_capacity(len);
    for n in nals {
        out.put_u32(n.len() as u32);
        out.extend_from_slice(n);
    }
    out.freeze()
}

/// Group NAL units into access units (ITU-T H.264 7.4.1.2.3, simplified for single-slice streams
/// and multi-slice streams with first_mb_in_slice == 0 marking a new picture).
pub fn group_access_units(nals: Vec<Bytes>) -> Vec<AccessUnit> {
    let mut aus = Vec::new();
    let mut cur: Vec<Bytes> = Vec::new();
    let mut cur_has_vcl = false;
    for nal in nals {
        let t = NalType::of(&nal);
        let starts_new = if t.is_vcl() {
            // first_mb_in_slice is ue(v); value 0 is coded as a single '1' bit
            cur_has_vcl && nal.get(1).is_some_and(|b| b & 0x80 != 0)
        } else {
            cur_has_vcl && matches!(t, NalType::Aud | NalType::Sps | NalType::Pps | NalType::Sei)
        };
        if starts_new {
            aus.push(AccessUnit {
                nals: std::mem::take(&mut cur),
            });
            cur_has_vcl = false;
        }
        cur_has_vcl |= t.is_vcl();
        cur.push(nal);
    }
    if !cur.is_empty() {
        aus.push(AccessUnit { nals: cur });
    }
    aus
}

/// AVCDecoderConfigurationRecord (ISO/IEC 14496-15 5.2.4.1) — sent as the AirPlay codec packet.
pub fn avcc_record(sps: &[u8], pps: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(11 + sps.len() + pps.len());
    b.put_u8(1); // configurationVersion
    b.put_u8(*sps.get(1).unwrap_or(&0x42)); // AVCProfileIndication
    b.put_u8(*sps.get(2).unwrap_or(&0)); // profile_compatibility
    b.put_u8(*sps.get(3).unwrap_or(&0x1f)); // AVCLevelIndication
    b.put_u8(0xFF); // reserved(6) + lengthSizeMinusOne = 3
    b.put_u8(0xE1); // reserved(3) + numOfSequenceParameterSets = 1
    b.put_u16(sps.len() as u16);
    b.extend_from_slice(sps);
    b.put_u8(1);
    b.put_u16(pps.len() as u16);
    b.extend_from_slice(pps);
    b.freeze()
}

/// Remove emulation-prevention bytes (00 00 03 -> 00 00).
pub fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let v = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(v as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 1 {
            k.div_ceil(2) as i32
        } else {
            -((k / 2) as i32)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
}

/// Minimal SPS parser — enough to verify that a stream matches the 800x480 CarPlay viewport.
pub fn parse_sps(nal: &[u8]) -> Option<SpsInfo> {
    if NalType::of(nal) != NalType::Sps {
        return None;
    }
    let rbsp = unescape_rbsp(&nal[1..]);
    let mut r = BitReader {
        data: &rbsp,
        pos: 0,
    };
    let profile_idc = r.bits(8)? as u8;
    r.bits(8)?; // constraint flags
    let level_idc = r.bits(8)? as u8;
    r.ue()?; // seq_parameter_set_id
    let mut chroma_format_idc = 1;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bit()?;
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? == 1 {
            // seq_scaling_matrix_present_flag
            let n = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..n {
                if r.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()? + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let poc_type = r.ue()?;
    if poc_type == 0 {
        r.ue()?;
    } else if poc_type == 1 {
        r.bit()?;
        r.se()?;
        r.se()?;
        let n = r.ue()?;
        for _ in 0..n {
            r.se()?;
        }
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed_flag
    let w_mbs = r.ue()? + 1;
    let h_map = r.ue()? + 1;
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.bit()?;
    }
    r.bit()?; // direct_8x8_inference_flag
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.bit()? == 1 {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let (sub_w, sub_h) = match chroma_format_idc {
        0 | 3 => (1, 1),
        2 => (2, 1),
        _ => (2, 2),
    };
    let crop_x = sub_w;
    let crop_y = sub_h * (2 - frame_mbs_only);
    let width = w_mbs * 16 - crop_x * (cl + cr);
    let height = (2 - frame_mbs_only) * h_map * 16 - crop_y * (ct + cb);
    Some(SpsInfo {
        profile_idc,
        level_idc,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_handles_3_and_4_byte_start_codes() {
        let s = Bytes::from_static(&[
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9,
        ]);
        let nals = split_annexb(&s);
        assert_eq!(nals.len(), 3);
        assert_eq!(&nals[0][..], &[0x67, 1, 2]);
        assert_eq!(&nals[1][..], &[0x68, 3]);
        assert_eq!(&nals[2][..], &[0x65, 9, 9]);
        // zero copy: slices point into the original allocation
        assert_eq!(nals[0].as_ptr(), unsafe { s.as_ptr().add(4) });
    }

    #[test]
    fn avcc_length_prefix() {
        let a = to_avcc(&[Bytes::from_static(&[0x65, 1]), Bytes::from_static(&[0x41])]);
        assert_eq!(&a[..], &[0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41]);
    }

    #[test]
    fn rbsp_unescape() {
        assert_eq!(
            unescape_rbsp(&[0, 0, 3, 1, 0, 0, 3, 0]),
            vec![0, 0, 1, 0, 0, 0]
        );
    }

    #[test]
    fn grouping_starts_new_au_on_sps_and_first_mb() {
        let nals = vec![
            Bytes::from_static(&[0x67, 0x42]),
            Bytes::from_static(&[0x68, 0xce]),
            Bytes::from_static(&[0x65, 0x88]), // IDR first_mb=0
            Bytes::from_static(&[0x41, 0x9a]), // P first_mb=0 -> new AU
            Bytes::from_static(&[0x41, 0x40]), // P second slice (first_mb != 0) -> same AU
            Bytes::from_static(&[0x67, 0x42]), // SPS -> new AU
            Bytes::from_static(&[0x65, 0x88]),
        ];
        let aus = group_access_units(nals);
        assert_eq!(aus.len(), 3);
        assert!(aus[0].is_idr());
        assert_eq!(aus[1].nals.len(), 2);
        assert!(aus[2].sps().is_some());
    }

    #[test]
    fn avcc_record_layout() {
        let sps = [0x67, 0x42, 0xc0, 0x1f, 0xaa];
        let pps = [0x68, 0xce];
        let r = avcc_record(&sps, &pps);
        assert_eq!(&r[..6], &[1, 0x42, 0xc0, 0x1f, 0xff, 0xe1]);
        assert_eq!(&r[6..8], &[0, 5]);
        assert_eq!(&r[13..16], &[1, 0, 2]);
        assert_eq!(r.len(), 11 + 5 + 2);
    }
}
