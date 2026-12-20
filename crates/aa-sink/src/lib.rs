//! Android Auto sink: switch an attached phone into AOA2 accessory mode (or accept wireless TCP
//! projection), run the GAL v1.6 Head-Unit protocol over TLS 1.2, and push zero-copy H.264 AVCC
//! access units straight into `bridge_core::ring::VideoRing`.

pub mod aoa;
pub mod bt_wireless;
pub mod frame;
pub mod msbc;
pub mod proto;
pub mod runner;
pub mod session;
pub mod tls;
pub mod usb;

pub use aoa::{AoaString, AOA_PID_ACCESSORY, AOA_PID_ACCESSORY_ADB, GOOGLE_VID};
pub use frame::{Channel, FrameFlags, MessageFrame, FRAME_HEADER_LEN};
pub use runner::{spawn_aa_bridge, AaBridgeHandle, AaInputCmd, AaStatus, DEFAULT_WIRELESS_AA_PORT};
pub use session::{AaConfig, AaEvent, AaPhase, AaSession, AaVideoConverter};
pub use tls::{AaIdentity, AaTlsClient};
