//! Building blocks for the USB-C (head-unit facing) side of OPi-CP2AA.
//!
//! The protocol layers here are an interoperability implementation for driving a wired-CarPlay
//! head unit from non-Apple hardware you own: USB gadget + Apple role switch, iAP2, CarPlay NCM
//! network isolation, and the AirPlay screen-stream + MainAudio RTP packetizer.
//!
//! **Cryptographic boundary.** This crate never embeds, extracts or forges Apple's secret keys.
//! iAP2 accessory-authentication certificates sent by the head unit are recorded and accepted
//! (we are the source and enforce no accessory-licensing check). The AirPlay FairPlay/`fp-setup`
//! step — which on some head units requires key material that only genuine Apple devices or a
//! licensed MFi coprocessor hold — is left as a documented integration point in
//! [`airplay::fairplay`]; no Apple secret is supplied. See that module for details.

pub mod airplay;
pub mod audio;
pub mod bringup;
pub mod device_profile;
pub mod dhcp;
pub mod ffs;
pub mod gadget;
pub mod h264;
pub mod iap2;
pub(crate) mod log_store;
pub mod mode;
pub mod netif;
pub mod role;
pub mod runtime_config;
pub mod sys;
pub mod test_pattern;
pub mod usb_diag;

pub use mode::UsbMode;
pub use runtime_config::CarPlayRuntimeConfig;
