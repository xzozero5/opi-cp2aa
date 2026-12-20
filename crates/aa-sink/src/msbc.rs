//! HFP mSBC: fixed 16 kHz/120-sample frames with H2 framing over transparent SCO.
use std::ffi::c_void;
use std::ptr::NonNull;

extern "C" {
    fn cp2aa_msbc_create() -> *mut c_void;
    fn cp2aa_msbc_free(codec: *mut c_void);
    fn cp2aa_msbc_encode(codec: *mut c_void, pcm: *const i16, frame: *mut u8) -> i32;
    fn cp2aa_msbc_decode(codec: *mut c_void, frame: *const u8, pcm: *mut i16) -> i32;
}

pub const H2: [u8; 4] = [0x08, 0x38, 0xc8, 0xf8];
pub struct Codec {
    inner: NonNull<c_void>,
    sequence: usize,
}
impl Codec {
    pub fn new() -> Option<Self> {
        NonNull::new(unsafe { cp2aa_msbc_create() }).map(|inner| Self { inner, sequence: 0 })
    }
    pub fn encode(&mut self, pcm: &[i16; 120]) -> Option<[u8; 60]> {
        let mut packet = [0u8; 60];
        packet[0] = 1;
        packet[1] = H2[self.sequence];
        if unsafe {
            cp2aa_msbc_encode(
                self.inner.as_ptr(),
                pcm.as_ptr(),
                packet[2..59].as_mut_ptr(),
            )
        } != 0
        {
            return None;
        }
        self.sequence = (self.sequence + 1) % 4;
        Some(packet)
    }
    pub fn decode(&mut self, packet: &[u8; 60]) -> Option<[i16; 120]> {
        if packet[0] != 1 || !H2.contains(&packet[1]) {
            return None;
        }
        let mut pcm = [0i16; 120];
        (unsafe {
            cp2aa_msbc_decode(
                self.inner.as_ptr(),
                packet[2..59].as_ptr(),
                pcm.as_mut_ptr(),
            )
        } == 0)
            .then_some(pcm)
    }
}
impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { cp2aa_msbc_free(self.inner.as_ptr()) };
    }
}

#[derive(Default)]
pub struct Deframer {
    bytes: Vec<u8>,
}
impl Deframer {
    pub fn push(&mut self, data: &[u8]) -> Vec<[u8; 60]> {
        let mut packets = Vec::new();
        // Process bounded chunks even if a caller hands us a large buffer of garbage.
        for chunk in data.chunks(256) {
            self.bytes.extend_from_slice(chunk);
            loop {
                let Some(pos) = self
                    .bytes
                    .windows(3)
                    .position(|h| h[0] == 1 && H2.contains(&h[1]) && h[2] == 0xad)
                else {
                    let keep = self.bytes.len().saturating_sub(2);
                    self.bytes.drain(..keep);
                    break;
                };
                self.bytes.drain(..pos);
                if self.bytes.len() < 60 {
                    break;
                }
                let mut packet = [0u8; 60];
                packet.copy_from_slice(&self.bytes[..60]);
                self.bytes.drain(..60);
                packets.push(packet);
            }
        }
        packets
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn h2_sequence_fragmentation_resync_and_tone_roundtrip() {
        let mut enc = Codec::new().unwrap();
        let mut dec = Codec::new().unwrap();
        let mut framer = Deframer::default();
        let mut decoded_peak = 0;
        for frame in 0..12 {
            let pcm = std::array::from_fn(|i| {
                ((2.0 * std::f64::consts::PI * 400.0 * (frame * 120 + i) as f64 / 16000.0).sin()
                    * 6000.0) as i16
            });
            let packet = enc.encode(&pcm).unwrap();
            assert_eq!(packet[1], H2[frame % 4]);
            assert_eq!(packet[2], 0xad);
            if frame == 0 {
                assert!(framer.push(&[0xff; 1000]).is_empty());
            }
            let mut received = Vec::new();
            for part in packet.chunks(17) {
                received.extend(framer.push(part));
            }
            assert_eq!(received, vec![packet]);
            let out = dec.decode(&received[0]).unwrap();
            decoded_peak = decoded_peak.max(out.iter().map(|x| x.unsigned_abs()).max().unwrap());
        }
        assert!((1000..15000).contains(&decoded_peak));
    }
    #[test]
    fn invalid_frame_does_not_decode_as_pcm() {
        let mut codec = Codec::new().unwrap();
        assert!(codec.decode(&[0; 60]).is_none());
    }
}
