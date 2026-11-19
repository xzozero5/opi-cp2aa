//! FairPlay (`fp-setup`) integration point — the authentication boundary.
//!
//! Some CarPlay head units require a FairPlay SAP exchange during `SETUP` whose responses can only
//! be produced with key material held by genuine Apple devices or a licensed MFi coprocessor. This
//! module **recognises** the FairPlay messages and routes them to a pluggable [`FairPlayProvider`],
//! but ships **no Apple secret and fabricates no response**. The built-in [`UnprovisionedProvider`]
//! returns [`FpError::NotProvisioned`], which the session surfaces as a clear log line telling you
//! exactly where the handshake stopped.
//!
//! If you have a legitimate key source you are entitled to use (e.g. a licensed MFi coprocessor on
//! an I²C bus, or a genuine Apple device acting as the source), implement [`FairPlayProvider`]
//! against it and pass it to the session. This crate will not generate that material for you.

use bytes::Bytes;

/// FairPlay setup messages are tagged with this ASCII marker at the start of the body.
pub const FPLY_MAGIC: &[u8; 4] = b"FPLY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpStage {
    /// First client message (mode/version negotiation).
    Setup1,
    /// Second client message (carries the challenge to sign).
    Setup2,
    Unknown,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FpError {
    #[error("not a FairPlay message")]
    NotFairPlay,
    #[error(
        "FairPlay authentication required by this head unit but no legitimate key provider is \
         configured; a licensed MFi coprocessor or genuine Apple source is needed (no Apple secret \
         is bundled)"
    )]
    NotProvisioned,
    #[error("provider error: {0}")]
    Provider(String),
}

/// Classify a SETUP body as a FairPlay message without interpreting Apple-proprietary key fields.
pub fn classify(body: &[u8]) -> Result<FpStage, FpError> {
    if body.len() < 5 || &body[0..4] != FPLY_MAGIC {
        return Err(FpError::NotFairPlay);
    }
    // byte 4 is a message/stage discriminator in observed fp-setup traffic
    Ok(match body.get(6) {
        Some(1) => FpStage::Setup1,
        Some(3) => FpStage::Setup2,
        _ => FpStage::Unknown,
    })
}

/// Supplies FairPlay responses from a legitimate key source you provide. Not implemented here.
pub trait FairPlayProvider: Send {
    /// Given a classified client FairPlay message, return the response bytes, or an error.
    fn respond(&mut self, stage: FpStage, request: &[u8]) -> Result<Bytes, FpError>;
}

/// Default provider: recognises FairPlay but produces nothing (no Apple secret is bundled).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnprovisionedProvider;

impl FairPlayProvider for UnprovisionedProvider {
    fn respond(&mut self, _stage: FpStage, _request: &[u8]) -> Result<Bytes, FpError> {
        Err(FpError::NotProvisioned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_fairplay_stages() {
        assert_eq!(
            classify(&[b'F', b'P', b'L', b'Y', 3, 1, 1, 0, 0, 0]),
            Ok(FpStage::Setup1)
        );
        assert_eq!(
            classify(&[b'F', b'P', b'L', b'Y', 3, 1, 3, 0, 0, 0]),
            Ok(FpStage::Setup2)
        );
        assert_eq!(classify(b"FPLY\x03\x01\x09"), Ok(FpStage::Unknown));
        assert_eq!(classify(b"hello"), Err(FpError::NotFairPlay));
        assert_eq!(classify(b"FPL"), Err(FpError::NotFairPlay));
    }

    #[test]
    fn default_provider_refuses_without_fabricating() {
        let mut p = UnprovisionedProvider;
        // The point of this test: the default path returns an error, never invented key bytes.
        assert_eq!(
            p.respond(FpStage::Setup2, b"FPLY...").unwrap_err(),
            FpError::NotProvisioned
        );
    }
}
