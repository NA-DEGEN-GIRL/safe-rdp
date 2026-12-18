//! Sound on macOS: not shared yet. Capturing it takes ScreenCaptureKit's audio output, which is
//! left for later; the host then announces no sound and viewers here play none.

use crate::bail;
use crate::util::Result;

type OnPcm = Box<dyn FnMut(&[i16], u32, u8) + Send>;

pub struct AudioCapture;

impl AudioCapture {
    pub fn available() -> bool {
        false
    }

    pub fn start(_on_pcm: OnPcm) -> Result<AudioCapture> {
        bail!("sound is not shared from macOS yet")
    }
}

/// Wanted by the viewer half of `crate::audio`, which macOS does not run yet.
#[allow(dead_code)]
pub struct AudioPlayer;

#[allow(dead_code)]
impl AudioPlayer {
    pub fn new(_rate: u32, _channels: u8) -> Result<AudioPlayer> {
        bail!("sound playback is not available on macOS yet")
    }

    pub fn push(&mut self, _pcm: &[i16]) {}
}
