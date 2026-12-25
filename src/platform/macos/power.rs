//! The Mac's display while a viewer is connected: awake. A display that sleeps is none to
//! programs (`capture::displays` leaves it out and nothing can be captured), so it is woken for a
//! viewer that connects, and kept from going to sleep until the last one has gone.
//!
//! This wakes the display only: a Mac that sleeps itself answers no connection.

use super::capture::displays;
use super::cf::CFStringRef;
use super::objc;
use crate::log;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayIsAsleep(d: u32) -> u32;
}

const ASSERTION_LEVEL_ON: u32 = 255;
/// Wakes the display when it is made, which is all it is made for here.
const USER_IS_ACTIVE: &str = "UserIsActive";
const PREVENT_IDLE_DISPLAY_SLEEP: &str = "PreventUserIdleDisplaySleep";
/// How long a viewer that connects waits for the display to wake.
const WAKE_FOR: Duration = Duration::from_secs(3);

/// A power assertion (`pmset -g assertions` lists them), in effect until it is dropped.
struct Assertion(u32);

impl Assertion {
    fn new(kind: &str) -> Option<Assertion> {
        let (kind_text, name) = (objc::ns_string(kind), objc::ns_string("safe-rdp: a viewer is connected"));
        let mut id = 0;
        let r = unsafe { IOPMAssertionCreateWithName(kind_text.get(), ASSERTION_LEVEL_ON, name.get(), &mut id) };
        if r != 0 {
            log!("macOS refused the power assertion {kind} ({r:#x})");
        }
        (r == 0).then_some(Assertion(id))
    }
}

impl Drop for Assertion {
    fn drop(&mut self) {
        unsafe { IOPMAssertionRelease(self.0) };
    }
}

/// Keeps the display awake while a viewer is connected.
static AWAKE: Mutex<Option<Assertion>> = Mutex::new(None);

fn display_awake() -> bool {
    !displays().is_empty() && unsafe { CGDisplayIsAsleep(CGMainDisplayID()) } == 0
}

/// Wakes the display if it sleeps, as a hand on the mouse would: a program's input does not.
pub fn wake_display() {
    if !display_awake() {
        drop(Assertion::new(USER_IS_ACTIVE));
    }
}

/// Keeps the display awake from now on, and wakes it first if need be: once this returns, there
/// is one to capture, unless it takes longer than `WAKE_FOR`.
pub fn keep_display_awake() {
    {
        let mut awake = AWAKE.lock().unwrap_or_else(PoisonError::into_inner);
        if awake.is_none() {
            *awake = Assertion::new(PREVENT_IDLE_DISPLAY_SLEEP);
        }
    }
    if display_awake() {
        return;
    }
    log!("waking the display");
    wake_display();
    let until = Instant::now() + WAKE_FOR;
    while !display_awake() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Lets the display sleep again as the Mac's own settings have it.
pub fn let_display_sleep() {
    *AWAKE.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_accepts_the_assertion() {
        assert!(Assertion::new(PREVENT_IDLE_DISPLAY_SLEEP).is_some());
    }
}
