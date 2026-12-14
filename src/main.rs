//! GamingLightsForHA: syncs a Home Assistant light with the game on screen.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Off Windows only the platform-independent modules are built (for their tests).
#![cfg_attr(not(windows), allow(dead_code))]

mod analyze;
mod color;
mod config;
mod ha;
mod logging;
mod mapper;
mod shared;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    win::app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("GamingLightsForHA runs on Windows only.");
}
