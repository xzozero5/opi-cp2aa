//! Software iAP2: link layer, control session, device-side state machine and USB transports.
//!
//! The accessory-authentication certificate the head unit presents is recorded and accepted — we
//! are the source side and perform no accessory-licensing enforcement, and no Apple secret is
//! forged. See the crate-level documentation.

pub mod control;
pub mod link;
pub mod session;
pub mod transport;

pub use session::{AccessoryInfo, Iap2Device, Iap2Event, Iap2State, Output};
