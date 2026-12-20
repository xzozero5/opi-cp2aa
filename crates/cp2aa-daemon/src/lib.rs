//! Library half of the OPi-CP2AA daemon: config, in-RAM log bus, OTA gatekeeping, runtime state,
//! diagnostic bundle and the axum Web UI. The binaries (`cp2aa-daemon`, `cp2aa-ctl`) wire these to
//! the hardware.

pub mod carplay;
pub mod config;
pub mod diag;
pub mod health;
pub mod hud;
pub mod logbus;
pub mod ota;
pub mod state;
pub mod web;
pub mod youtube;
pub mod yt_overlay;

pub use config::Config;
pub use logbus::LogBus;
pub use state::SharedState;
