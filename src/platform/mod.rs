//! Operating-system layer. Each platform module provides the same items:
//!
//! * `capture::{Capturer, CursorTracker, monitors, resolve}` — screen source
//! * `input::Injector` — synthesises keyboard/mouse events on the host
//! * `desktop::DesktopFollower` — follows the input desktop (no-op where meaningless)
//! * `clipboard::Clipboard` — text clipboard bridge
//! * `mem::{LockedBuf, lock_pages}` — RAM-pinned, wiped pixel buffers
//! * `keystore` — per-user key storage
//! * `viewer::run` — the interactive viewer window
//! * `audio::{AudioCapture, AudioPlayer}` — system sound loopback and playback
//! * `init_process`, `local_time`, `request_sas`, `stop_on_signals`, `read_secret`, `wait_key`, `hostname`

/// Playback jitter buffer shared by the platforms' `audio::AudioPlayer`s (none on macOS yet).
#[cfg(not(target_os = "macos"))]
mod jitter;
/// Remote clipboard text on its way to both platforms' `clipboard::Clipboard` bridge thread.
mod handover;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
mod unix;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
