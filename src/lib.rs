//! Internal session, media, and desktop support for the `skipper` binaries.
//!
//! This crate is distributed primarily for its executables (`skipper`,
//! `skipper-rtc`, and `skipper-wayland`). Its library modules are internal
//! and do not carry SemVer stability guarantees.

#[macro_use]
pub mod output;

mod actions;
pub mod audio_devices;
pub mod audio_recovery;
pub mod auth;
pub mod backend;
pub mod config;
mod cursor;
pub mod demo;
mod driver;
pub mod frame;
pub mod ice;
mod ink;
#[cfg(all(test, target_os = "linux"))]
#[path = "backend/input_fixture.rs"]
mod input_fixture;
pub mod mcp;
pub mod native;
pub mod options;
mod overlay;
#[cfg(target_os = "linux")]
pub use overlay::WaylandOutputs;
pub mod panel;
mod platform;
mod process;
pub mod protocol;
mod readback;
mod renderer;
mod sandbox;
pub mod session;
mod shield;
pub mod single_instance;
mod task_memory;
mod usage;
pub mod wake;

#[cfg(unix)]
async fn interrupt() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}
