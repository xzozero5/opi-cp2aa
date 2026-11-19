//! The bridge between the Android Auto sink (northbound) and the CarPlay/AirPlay packetizer
//! (southbound). Pure, sans-IO data structures so they can be unit tested on any host.

pub mod input;
pub mod ring;

pub use carplay_target::audio::{AudioRing, AudioStats};
pub use input::{AaKeyEvent, AaTouchAction, AaTouchEvent, InputMapper, Surface};
pub use ring::{VideoRing, VideoSource};
