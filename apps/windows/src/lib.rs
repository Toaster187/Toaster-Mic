//! Toaster Mic for Windows: receives the phone microphone over WLAN and plays
//! it into VB-CABLE so that any program can use it as microphone.

pub mod link;
pub mod receiver;
pub mod settings;

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod monitor;
#[cfg(windows)]
pub mod system;

mod icon;
pub use icon::{app_icon_rgba, icon_rgba};
