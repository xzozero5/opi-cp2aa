//! Android Auto transport message framing.
//!
//! ```text
//!  0        1        2..3      [4..7 total_len if FIRST|LAST multi-frame]  payload
//!  channel  flags    length
//! ```
//! `flags`: bit0 FIRST, bit1 LAST, bit2 CONTROL, bit3 ENCRYPTED. A message split across frames
//! carries a 4-byte total length right after the 16-bit frame length on the FIRST frame only.

use bytes::{BufMut, Bytes, BytesMut};

pub const FRAME_HEADER_LEN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    Control = 0,
    Input = 1,
    Sensor = 2,
    Video = 3,
    MediaAudio = 4,
    SpeechAudio = 5,
    SystemAudio = 6,
    AvInput = 7,
    Bluetooth = 8,
    Unknown = 0xFF,
}

impl Channel {
    pub fn from_u8(v: u8) -> Channel {
        match v {
            0 => Channel::Control,
            1 => Channel::Input,
            2 => Channel::Sensor,
            3 => Channel::Video,
            4 => Channel::MediaAudio,
            5 => Channel::SpeechAudio,
            6 => Channel::SystemAudio,
            7 => Channel::AvInput,
            8 => Channel::Bluetooth,
            _ => Channel::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFlags(pub u8);

impl FrameFlags {
    pub const FIRST: u8 = 1 << 0;
    pub const LAST: u8 = 1 << 1;
    pub const CONTROL: u8 = 1 << 2;
    pub const ENCRYPTED: u8 = 1 << 3;

    pub fn first(self) -> bool {
        self.0 & Self::FIRST != 0
    }
    pub fn last(self) -> bool {
        self.0 & Self::LAST != 0
    }
    pub fn is_control(self) -> bool {
        self.0 & Self::CONTROL != 0
    }
    pub fn encrypted(self) -> bool {
        self.0 & Self::ENCRYPTED != 0
    }
    pub fn single(self) -> bool {
        self.first() && self.last()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("need more bytes")]
    Incomplete,
    #[error("frame length {len} exceeds max {max}")]
    TooLong { len: usize, max: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageFrame {
    pub channel: Channel,
    pub flags: FrameFlags,
    pub payload: Bytes,
    /// Present on the FIRST frame of a multi-frame message.
    pub total_len: Option<u32>,
}

impl MessageFrame {
    pub fn single(
        channel: Channel,
        control: bool,
        encrypted: bool,
        payload: impl Into<Bytes>,
    ) -> MessageFrame {
        let mut f = FrameFlags::FIRST | FrameFlags::LAST;
        if control {
            f |= FrameFlags::CONTROL;
        }
        if encrypted {
            f |= FrameFlags::ENCRYPTED;
        }
        MessageFrame {
            channel,
            flags: FrameFlags(f),
            payload: payload.into(),
            total_len: None,
        }
    }

    pub fn encode(&self) -> Bytes {
        let has_total = self.flags.first() && !self.flags.last();
        let mut b = BytesMut::with_capacity(FRAME_HEADER_LEN + 4 + self.payload.len());
        b.put_u8(self.channel as u8);
        b.put_u8(self.flags.0);
        b.put_u16(self.payload.len() as u16);
        if has_total {
            b.put_u32(self.total_len.unwrap_or(self.payload.len() as u32));
        }
        b.extend_from_slice(&self.payload);
        b.freeze()
    }

    /// Decode one frame; returns the frame and bytes consumed.
    pub fn decode(buf: &[u8]) -> Result<(MessageFrame, usize), FrameError> {
        if buf.len() < FRAME_HEADER_LEN {
            return Err(FrameError::Incomplete);
        }
        let channel = Channel::from_u8(buf[0]);
        let flags = FrameFlags(buf[1]);
        let frame_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        let has_total = flags.first() && !flags.last();
        let mut off = FRAME_HEADER_LEN;
        let total_len = if has_total {
            if buf.len() < off + 4 {
                return Err(FrameError::Incomplete);
            }
            let t = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            off += 4;
            Some(t)
        } else {
            None
        };
        if buf.len() < off + frame_len {
            return Err(FrameError::Incomplete);
        }
        let payload = Bytes::copy_from_slice(&buf[off..off + frame_len]);
        Ok((
            MessageFrame {
                channel,
                flags,
                payload,
                total_len,
            },
            off + frame_len,
        ))
    }
}

impl std::ops::BitOr for FrameFlags {
    type Output = u8;
    fn bitor(self, rhs: FrameFlags) -> u8 {
        self.0 | rhs.0
    }
}

/// Reassembles multi-frame messages per channel into complete payloads.
#[derive(Default)]
pub struct Reassembler {
    buf: BytesMut,
    partial: std::collections::HashMap<u8, (BytesMut, FrameFlags, u32)>,
    max_message: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub channel: Channel,
    pub flags: FrameFlags,
    pub payload: Bytes,
}

impl Reassembler {
    pub fn new(max_message: usize) -> Reassembler {
        Reassembler {
            max_message: max_message.max(4096),
            ..Default::default()
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Pull the next fully reassembled message, if one is ready.
    pub fn next_message(&mut self) -> Result<Option<Message>, FrameError> {
        loop {
            let (frame, n) = match MessageFrame::decode(&self.buf) {
                Ok(v) => v,
                Err(FrameError::Incomplete) => return Ok(None),
                Err(e) => return Err(e),
            };
            let _ = self.buf.split_to(n);

            if frame.flags.single() {
                return Ok(Some(Message {
                    channel: frame.channel,
                    flags: frame.flags,
                    payload: frame.payload,
                }));
            }

            let key = frame.channel as u8;
            if frame.flags.first() {
                let cap = frame.total_len.unwrap_or(0) as usize;
                if cap > self.max_message {
                    return Err(FrameError::TooLong {
                        len: cap,
                        max: self.max_message,
                    });
                }
                let mut acc = BytesMut::with_capacity(cap.min(self.max_message));
                acc.extend_from_slice(&frame.payload);
                self.partial
                    .insert(key, (acc, frame.flags, frame.total_len.unwrap_or(0)));
            } else if let Some((acc, _, _)) = self.partial.get_mut(&key) {
                acc.extend_from_slice(&frame.payload);
                if acc.len() > self.max_message {
                    return Err(FrameError::TooLong {
                        len: acc.len(),
                        max: self.max_message,
                    });
                }
                if frame.flags.last() {
                    let (acc, first_flags, _) = self.partial.remove(&key).unwrap();
                    // keep CONTROL/ENCRYPTED bits from the first frame, mark complete
                    let merged = FrameFlags(first_flags.0 | FrameFlags::LAST);
                    return Ok(Some(Message {
                        channel: frame.channel,
                        flags: merged,
                        payload: acc.freeze(),
                    }));
                }
            }
            // otherwise continue consuming frames
        }
    }
}

/// Maximum plaintext per GAL frame before chunking (`aasdk` `cMaxFramePayloadSize`).
pub const MAX_FRAME_PLAINTEXT: usize = 0x4000;
/// Maximum reassembled GAL message size (8 MiB safety cap).
pub const MAX_GAL_MESSAGE: usize = 8 << 20;

/// Per-frame TLS record protection (each GAL frame carries an independent TLS record).
pub trait RecordCipher {
    fn encrypt_record(&mut self, plaintext: &[u8]) -> anyhow::Result<Vec<u8>>;
    fn decrypt_record(&mut self, ciphertext: &[u8]) -> anyhow::Result<Vec<u8>>;
}

/// Complete reassembled (and decrypted, if `encrypted`) GAL message: `[msg_id u16 BE][body...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireMessage {
    pub channel: u8,
    pub control: bool,
    pub encrypted: bool,
    pub payload: Vec<u8>,
}

impl WireMessage {
    pub fn message_id(&self) -> Option<u16> {
        (self.payload.len() >= 2).then(|| u16::from_be_bytes([self.payload[0], self.payload[1]]))
    }

    pub fn body(&self) -> &[u8] {
        self.payload.get(2..).unwrap_or(&[])
    }
}

/// Encode one GAL message into one or more wire frames, encrypting each `<= 0x4000` plaintext
/// slice independently when `encrypted` is true.
pub fn encode_message(
    channel: u8,
    control: bool,
    encrypted: bool,
    payload: &[u8],
    mut cipher: Option<&mut dyn RecordCipher>,
) -> anyhow::Result<Vec<u8>> {
    let total = payload.len();
    let chunks: Vec<&[u8]> = if total >= MAX_FRAME_PLAINTEXT {
        let mut c: Vec<&[u8]> = payload.chunks(MAX_FRAME_PLAINTEXT).collect();
        if total % MAX_FRAME_PLAINTEXT == 0 {
            c.push(&[]);
        }
        c
    } else {
        vec![payload]
    };
    let count = chunks.len();
    let mut out = Vec::with_capacity(total + 32);
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let pos_flags = match (count, idx) {
            (1, _) => FrameFlags::FIRST | FrameFlags::LAST,
            (_, 0) => FrameFlags::FIRST,
            (_, i) if i + 1 == count => FrameFlags::LAST,
            _ => 0,
        };
        let frame_body = if encrypted {
            let c = cipher
                .as_deref_mut()
                .ok_or_else(|| anyhow::anyhow!("encrypted GAL frame requires a cipher"))?;
            c.encrypt_record(chunk)?
        } else {
            chunk.to_vec()
        };
        if frame_body.len() > usize::from(u16::MAX) {
            anyhow::bail!("GAL frame body {} exceeds u16::MAX", frame_body.len());
        }
        let mut flags = pos_flags;
        if control {
            flags |= FrameFlags::CONTROL;
        }
        if encrypted {
            flags |= FrameFlags::ENCRYPTED;
        }
        out.push(channel);
        out.push(flags);
        out.extend_from_slice(&(frame_body.len() as u16).to_be_bytes());
        if pos_flags == FrameFlags::FIRST {
            out.extend_from_slice(&(total as u32).to_be_bytes());
        }
        out.extend_from_slice(&frame_body);
    }
    Ok(out)
}

struct PartialChannel {
    control: bool,
    encrypted: bool,
    buf: Vec<u8>,
    declared_len: Option<usize>,
}

/// Streaming GAL deframer that decrypts encrypted frames per-frame BEFORE multi-frame reassembly.
#[derive(Default)]
pub struct EncryptedDeframer {
    rx: Vec<u8>,
    partial: std::collections::HashMap<u8, PartialChannel>,
}

impl EncryptedDeframer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.rx.extend_from_slice(bytes);
    }

    pub fn next_message(
        &mut self,
        mut cipher: Option<&mut dyn RecordCipher>,
    ) -> anyhow::Result<Option<WireMessage>> {
        loop {
            if self.rx.len() < FRAME_HEADER_LEN {
                return Ok(None);
            }
            let channel = self.rx[0];
            let flags = FrameFlags(self.rx[1]);
            let body_len = u16::from_be_bytes([self.rx[2], self.rx[3]]) as usize;
            let hdr_len = if flags.first() && !flags.last() { 8 } else { 4 };
            if self.rx.len() < hdr_len + body_len {
                return Ok(None);
            }
            let declared_len = (hdr_len == 8).then(|| {
                u32::from_be_bytes([self.rx[4], self.rx[5], self.rx[6], self.rx[7]]) as usize
            });
            let raw_body = self.rx[hdr_len..hdr_len + body_len].to_vec();
            self.rx.drain(..hdr_len + body_len);

            let plain = if flags.encrypted() {
                let c = cipher.as_deref_mut().ok_or_else(|| {
                    anyhow::anyhow!("encrypted GAL frame on ch {channel} before TLS ready")
                })?;
                c.decrypt_record(&raw_body)?
            } else {
                raw_body
            };

            if flags.first() {
                if let Some(d) = declared_len {
                    if d > MAX_GAL_MESSAGE {
                        anyhow::bail!("GAL ch {channel} declared {d}B > cap {MAX_GAL_MESSAGE}B");
                    }
                }
                self.partial.insert(
                    channel,
                    PartialChannel {
                        control: flags.is_control(),
                        encrypted: flags.encrypted(),
                        buf: plain,
                        declared_len,
                    },
                );
            } else {
                let Some(part) = self.partial.get_mut(&channel) else {
                    anyhow::bail!("GAL ch {channel}: continuation frame without FIRST");
                };
                part.buf.extend_from_slice(&plain);
                if part.buf.len() > MAX_GAL_MESSAGE
                    || part.declared_len.is_some_and(|d| part.buf.len() > d)
                {
                    let got = part.buf.len();
                    let dec = part.declared_len;
                    self.partial.remove(&channel);
                    anyhow::bail!("GAL ch {channel}: overflow {got}B (declared {dec:?})");
                }
            }

            if flags.last() {
                let part = self.partial.remove(&channel).expect("inserted above");
                return Ok(Some(WireMessage {
                    channel,
                    control: part.control,
                    encrypted: part.encrypted,
                    payload: part.buf,
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_frame_roundtrip() {
        let f = MessageFrame::single(
            Channel::Control,
            true,
            false,
            Bytes::from_static(&[0, 1, 2, 3]),
        );
        let e = f.encode();
        assert_eq!(&e[..4], &[0x00, 0b0000_0111, 0x00, 0x04]);
        let (d, n) = MessageFrame::decode(&e).unwrap();
        assert_eq!(n, e.len());
        assert_eq!(d, f);
        assert!(d.flags.single() && d.flags.is_control());
    }

    #[test]
    fn first_frame_carries_total_length() {
        let f = MessageFrame {
            channel: Channel::Video,
            flags: FrameFlags(FrameFlags::FIRST | FrameFlags::ENCRYPTED),
            payload: Bytes::from_static(&[9, 9]),
            total_len: Some(10),
        };
        let e = f.encode();
        // ch=3, flags=0b1001, len=2, total=10
        assert_eq!(&e[..8], &[0x03, 0b0000_1001, 0x00, 0x02, 0, 0, 0, 10]);
        let (d, n) = MessageFrame::decode(&e).unwrap();
        assert_eq!(n, e.len());
        assert_eq!(d.total_len, Some(10));
    }

    #[test]
    fn incomplete_is_reported() {
        let f = MessageFrame::single(
            Channel::Input,
            false,
            false,
            Bytes::from_static(&[1, 2, 3, 4, 5]),
        );
        let e = f.encode();
        assert_eq!(MessageFrame::decode(&e[..3]), Err(FrameError::Incomplete));
        assert_eq!(MessageFrame::decode(&e[..6]), Err(FrameError::Incomplete));
    }

    #[test]
    fn reassembles_three_frame_message() {
        let mut r = Reassembler::new(1 << 20);
        let first = MessageFrame {
            channel: Channel::Video,
            flags: FrameFlags(FrameFlags::FIRST),
            payload: Bytes::from_static(b"AAAA"),
            total_len: Some(10),
        };
        let mid = MessageFrame {
            channel: Channel::Video,
            flags: FrameFlags(0),
            payload: Bytes::from_static(b"BBBB"),
            total_len: None,
        };
        let last = MessageFrame {
            channel: Channel::Video,
            flags: FrameFlags(FrameFlags::LAST),
            payload: Bytes::from_static(b"CC"),
            total_len: None,
        };
        r.push(&first.encode());
        r.push(&mid.encode());
        assert_eq!(r.next_message().unwrap(), None); // not complete yet
        r.push(&last.encode());
        let m = r.next_message().unwrap().unwrap();
        assert_eq!(m.channel, Channel::Video);
        assert_eq!(&m.payload[..], b"AAAABBBBCC");
        assert!(m.flags.last());
    }

    #[test]
    fn interleaved_single_frames_and_backpressure() {
        let mut r = Reassembler::new(1 << 20);
        let a = MessageFrame::single(Channel::Control, true, false, Bytes::from_static(b"hi"));
        let e = a.encode();
        r.push(&e[..1]);
        assert_eq!(r.next_message().unwrap(), None);
        r.push(&e[1..]);
        assert_eq!(
            r.next_message().unwrap().unwrap().payload,
            Bytes::from_static(b"hi")
        );
    }

    #[test]
    fn oversized_message_rejected() {
        let mut r = Reassembler::new(4096); // floored minimum
        let first = MessageFrame {
            channel: Channel::Sensor,
            flags: FrameFlags(FrameFlags::FIRST),
            payload: Bytes::from_static(b"xx"),
            total_len: Some(100_000),
        };
        r.push(&first.encode());
        assert!(matches!(r.next_message(), Err(FrameError::TooLong { .. })));
    }
}
