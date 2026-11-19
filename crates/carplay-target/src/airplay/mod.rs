//! CarPlay AirPlay session: mDNS advertisement, RTSP control, the screen-stream packetizer and
//! the FairPlay integration point.
//!
//! The RTSP parsing/building and the stream packetization are a protocol implementation. The
//! FairPlay/`fp-setup` step is the point where some head units require key material held only by
//! genuine Apple devices or a licensed MFi coprocessor; [`fairplay`] documents that boundary and
//! supplies no Apple secret.

pub mod client;
pub mod fairplay;
pub mod mdns;
pub mod rtsp;
pub mod video;

pub use rtsp::{Request, Response, RtspParseError};
pub use video::{StreamHeader, StreamPayloadType};
