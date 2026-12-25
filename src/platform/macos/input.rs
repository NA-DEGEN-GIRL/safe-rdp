//! Input injection on the host through Quartz events (CGEventPost), which needs the program to
//! be allowed under System Settings > Privacy & Security > Accessibility.
//!
//! Keys go by position: the wire's scancode becomes an evdev code (`keymap`), then the Mac's
//! virtual key code for the same place on an ANSI keyboard, so the Mac's own layout and input
//! source decide the character. Ctrl, Alt and Win are Control, Option and Command. The Korean
//! Han/Eng key becomes Control+Space, macOS's shortcut for the previous input source.

use super::capture::{Display, display_for};
use super::cf::{CFRelease, CGPoint};
use super::keymap;
use super::keys::mac_key;
use super::power;
use crate::log;
use crate::proto::*;
use crate::screen::Area;
use std::collections::HashSet;
use std::ffi::c_void;
use std::time::{Duration, Instant};

type CGEventRef = *const c_void;
type CGEventSourceRef = *const c_void;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state: i32) -> CGEventSourceRef;
    fn CGEventCreateMouseEvent(source: CGEventSourceRef, kind: u32, at: CGPoint, button: u32) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(source: CGEventSourceRef, key: u16, down: bool) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(source: CGEventSourceRef, units: u32, count: u32, w1: i32, w2: i32, w3: i32) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(e: CGEventRef, len: usize, s: *const u16);
    fn CGEventGetFlags(e: CGEventRef) -> u64;
    fn CGEventSetFlags(e: CGEventRef, flags: u64);
    fn CGEventSetType(e: CGEventRef, kind: u32);
    fn CGEventSetIntegerValueField(e: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, e: CGEventRef);
    fn CGWarpMouseCursorPosition(at: CGPoint) -> i32;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

const HID_SYSTEM_STATE: i32 = 1;
const HID_EVENT_TAP: u32 = 0;

const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const RIGHT_DRAGGED: u32 = 7;
const OTHER_DOWN: u32 = 25;
const OTHER_UP: u32 = 26;
const OTHER_DRAGGED: u32 = 27;
const CLICK_STATE: u32 = 1;
const SCROLL_UNIT_PIXEL: u32 = 0;

const FLAG_CAPS_LOCK: u64 = 0x1_0000;
const FLAG_SHIFT: u64 = 0x2_0000;
const FLAG_CONTROL: u64 = 0x4_0000;
const FLAG_OPTION: u64 = 0x8_0000;
const FLAG_COMMAND: u64 = 0x10_0000;
/// What a key is rather than what is held with it: one of the keypad, Help, one of the keys that
/// are Fn combinations on a small keyboard (arrows, Home, F1). Shortcuts such as Control+Left for
/// the next space are found by them.
const KEY_FLAGS: u64 = 0x20_0000 | 0x40_0000 | 0x80_0000;

const WHEEL_STEP: i32 = 120;
/// Points scrolled per notch of the wheel, about as far as on Windows.
const POINTS_PER_NOTCH: i32 = 70;
const MAX_NOTCHES: i32 = 20;
/// Presses closer than this in time and space make a double (triple) click.
const MULTI_CLICK: Duration = Duration::from_millis(500);
const MULTI_CLICK_POINTS: f64 = 4.0;
/// How often input looks whether the display still is as it was: awake, and at the same scale.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Characters in one text event (Quartz takes at most 20 UTF-16 units).
const TEXT_UNITS: usize = 20;

const VK_SPACE: u16 = 0x31;
const VK_CONTROL: u16 = 0x3b;
const VK_CAPS_LOCK: u16 = 0x39;

/// The modifier flag a Mac key sets, if it is a modifier.
fn modifier_flag(key: u16) -> Option<u64> {
    match key {
        0x38 | 0x3c => Some(FLAG_SHIFT),
        0x3b | 0x3e => Some(FLAG_CONTROL),
        0x3a | 0x3d => Some(FLAG_OPTION),
        0x37 | 0x36 => Some(FLAG_COMMAND),
        _ => None,
    }
}

/// The flag that tells which side's modifier is down (IOKit's NX_DEVICE*KEYMASK), which apps
/// read to tell left from right.
fn side_flag(key: u16) -> u64 {
    match key {
        0x3b => 0x01,   // Left Control
        0x38 => 0x02,   // Left Shift
        0x3c => 0x04,   // Right Shift
        0x37 => 0x08,   // Left Command
        0x36 => 0x10,   // Right Command
        0x3a => 0x20,   // Left Option
        0x3d => 0x40,   // Right Option
        0x3e => 0x2000, // Right Control
        _ => 0,
    }
}

/// kCGEventFlagsChanged: what a modifier key makes, rather than a key press.
const FLAGS_CHANGED: u32 = 12;

/// The points to scroll for a wheel that turned by `delta` (in 1/120 notches), and in `rest` what
/// is too little for one (in 1/120 points): a touchpad's or a phone's small steps add up.
fn points(rest: &mut i32, delta: i16) -> i32 {
    let all = *rest + delta as i32 * POINTS_PER_NOTCH;
    *rest = all % WHEEL_STEP;
    (all / WHEEL_STEP).clamp(-MAX_NOTCHES * POINTS_PER_NOTCH, MAX_NOTCHES * POINTS_PER_NOTCH)
}

/// Synthesises the remote user's keyboard and mouse.
pub struct Injector {
    area: Area,
    display: Option<Display>,
    looked: Option<Instant>,
    source: CGEventSourceRef,
    /// Mac keys and mouse buttons the remote user holds down.
    keys: HashSet<u16>,
    /// Caps Lock is on. The Mac keeps this in the keyboard's driver, which events do not reach:
    /// it holds for the remote user's keys only.
    caps: bool,
    buttons: [bool; 5],
    /// Where the pointer is, in global points.
    at: CGPoint,
    /// The last press: when, where, which button, and how many clicks it made.
    last_press: Option<(Instant, CGPoint, u8, i64)>,
    /// What was too little to scroll so far per axis (vertical, horizontal), see `points`.
    wheel: [i32; 2],
    warned: bool,
}

unsafe impl Send for Injector {}

impl Default for Injector {
    /// For the thread that calls this: nothing else on the Mac is as urgent as its input.
    fn default() -> Injector {
        super::go_first();
        Injector {
            area: Area::default(),
            display: None,
            looked: None,
            source: unsafe { CGEventSourceCreate(HID_SYSTEM_STATE) },
            keys: HashSet::new(),
            caps: false,
            buttons: [false; 5],
            at: CGPoint::default(),
            last_press: None,
            wheel: [0, 0],
            warned: false,
        }
    }
}

impl Injector {
    pub fn set_area(&mut self, a: Area) {
        if a != self.area || self.looked.is_none_or(|t| t.elapsed() > LOOK_AGAIN) {
            // Someone at the Mac may have put it to sleep, or changed how large things are shown.
            power::wake_display();
            (self.area, self.display, self.looked) = (a, display_for(a), Some(Instant::now()));
        }
    }

    fn flags(&self) -> u64 {
        let caps = if self.caps { FLAG_CAPS_LOCK } else { 0 };
        self.keys.iter().filter_map(|&k| modifier_flag(k).map(|m| m | side_flag(k))).fold(caps, |f, m| f | m)
    }

    /// Posts `e` (and releases it); false if there was none.
    fn post(&mut self, e: CGEventRef) -> bool {
        if e.is_null() {
            return false;
        }
        unsafe {
            // The privacy screen's tap lets only events with this mark through.
            CGEventSetIntegerValueField(e, super::privacy::SOURCE_USER_DATA, super::privacy::input_mark());
            CGEventPost(HID_EVENT_TAP, e);
            CFRelease(e);
        }
        if !self.warned && !unsafe { AXIsProcessTrusted() } {
            self.warned = true;
            log!("input is not reaching the Mac: allow this program in System Settings > Privacy & Security > Accessibility, then restart it");
        }
        true
    }

    fn mouse_event(&mut self, kind: u32, button: u32, clicks: i64) {
        let e = unsafe { CGEventCreateMouseEvent(self.source, kind, self.at, button) };
        if e.is_null() {
            return;
        }
        unsafe {
            CGEventSetFlags(e, self.flags());
            if clicks > 0 {
                CGEventSetIntegerValueField(e, CLICK_STATE, clicks);
            }
        }
        self.post(e);
    }

    /// Mouse button index (BTN_*) to its Quartz down, up and dragged events and button number.
    fn button_events(b: usize) -> (u32, u32, u32, u32) {
        match b as u8 {
            BTN_LEFT => (LEFT_DOWN, LEFT_UP, LEFT_DRAGGED, 0),
            BTN_RIGHT => (RIGHT_DOWN, RIGHT_UP, RIGHT_DRAGGED, 1),
            BTN_MIDDLE => (OTHER_DOWN, OTHER_UP, OTHER_DRAGGED, 2),
            BTN_X1 => (OTHER_DOWN, OTHER_UP, OTHER_DRAGGED, 3),
            BTN_X2 => (OTHER_DOWN, OTHER_UP, OTHER_DRAGGED, 4),
            _ => (OTHER_DOWN, OTHER_UP, OTHER_DRAGGED, b as u32),
        }
    }

    fn move_to(&mut self, x: u16, y: u16) {
        let Some(d) = self.display else { return };
        let a = self.area;
        if a.width <= 0 || a.height <= 0 {
            return;
        }
        let s = d.scale();
        let px = (x as i32).min(a.width - 1) as f64 + 0.5;
        let py = (y as i32).min(a.height - 1) as f64 + 0.5;
        self.at = CGPoint { x: d.bounds.origin.x + px / s, y: d.bounds.origin.y + py / s };
        // With a button held a move is a drag, or the app under it would not follow.
        match self.buttons.iter().position(|&b| b) {
            Some(b) => {
                let (_, _, dragged, number) = Self::button_events(b);
                self.mouse_event(dragged, number, 0);
            }
            None => {
                self.mouse_event(MOVED, 0, 0);
                // Moves alone do not always bring the pointer along (a full-screen app).
                unsafe { CGWarpMouseCursorPosition(self.at) };
            }
        }
    }

    fn button(&mut self, b: usize, down: bool) {
        if b >= self.buttons.len() || self.buttons[b] == down {
            return;
        }
        self.buttons[b] = down;
        let (down_kind, up_kind, _, number) = Self::button_events(b);
        let clicks = if down {
            let now = Instant::now();
            let n = match self.last_press {
                Some((t, p, pb, n))
                    if pb as usize == b
                        && now.duration_since(t) < MULTI_CLICK
                        && (p.x - self.at.x).abs() <= MULTI_CLICK_POINTS
                        && (p.y - self.at.y).abs() <= MULTI_CLICK_POINTS =>
                {
                    n + 1
                }
                _ => 1,
            };
            self.last_press = Some((now, self.at, b as u8, n));
            n
        } else {
            self.last_press.map_or(1, |(.., n)| n)
        };
        self.mouse_event(if down { down_kind } else { up_kind }, number, clicks);
    }

    fn wheel(&mut self, delta: i16, horizontal: bool) {
        let points = points(&mut self.wheel[horizontal as usize], delta);
        if points == 0 {
            return;
        }
        // Windows: positive is up or to the right. Quartz: positive is up or to the left.
        let (v, h) = if horizontal { (0, -points) } else { (points, 0) };
        let e = unsafe { CGEventCreateScrollWheelEvent2(self.source, SCROLL_UNIT_PIXEL, 2, v, h, 0) };
        if !e.is_null() {
            unsafe { CGEventSetFlags(e, self.flags()) };
        }
        self.post(e);
    }

    fn key_event(&mut self, key: u16, down: bool) {
        if down {
            self.keys.insert(key);
        } else {
            self.keys.remove(&key);
        }
        let e = unsafe { CGEventCreateKeyboardEvent(self.source, key, down) };
        if !e.is_null() {
            unsafe {
                // A modifier changes the flags; apps see no key press for it.
                if modifier_flag(key).is_some() {
                    CGEventSetType(e, FLAGS_CHANGED);
                }
                CGEventSetFlags(e, self.flags() | CGEventGetFlags(e) & KEY_FLAGS);
            }
        }
        self.post(e);
    }

    fn key(&mut self, vk: u16, scan: u16, flags: u8) {
        let Some(evdev) = keymap::to_evdev(vk, scan, flags & KEY_EXTENDED != 0) else { return };
        let down = flags & KEY_UP == 0;
        if evdev == keymap::KEY_HANGEUL {
            if down {
                let held = self.keys.contains(&VK_CONTROL);
                if !held {
                    self.key_event(VK_CONTROL, true);
                }
                self.key_event(VK_SPACE, true);
                self.key_event(VK_SPACE, false);
                if !held {
                    self.key_event(VK_CONTROL, false);
                }
            }
            return;
        }
        let Some(key) = mac_key(evdev) else { return };
        let held = self.keys.contains(&key);
        if !down && !held {
            return;
        }
        if key == VK_CAPS_LOCK {
            // On or off once per press, which is all that makes an event.
            if !down {
                self.keys.remove(&key);
            } else if !held {
                self.caps = !self.caps;
                self.key_event(key, true);
            }
            return;
        }
        // Held keys repeat as repeated presses, as from a local keyboard.
        self.key_event(key, down);
    }

    /// Types `text` as itself, whatever the layout and input source (control characters left
    /// out), with no modifier on it.
    fn text(&mut self, text: &str) {
        let units: Vec<u16> = text.chars().filter(|c| !c.is_control()).flat_map(|c| c.encode_utf16(&mut [0; 2]).to_vec()).collect();
        let mut rest = &units[..];
        while !rest.is_empty() {
            let mut n = rest.len().min(TEXT_UNITS);
            // A surrogate pair stays together.
            if n < rest.len() && (0xd800..0xdc00).contains(&rest[n - 1]) {
                n -= 1;
            }
            for down in [true, false] {
                let e = unsafe { CGEventCreateKeyboardEvent(self.source, 0, down) };
                if e.is_null() {
                    return;
                }
                unsafe {
                    CGEventSetFlags(e, 0);
                    CGEventKeyboardSetUnicodeString(e, n, rest.as_ptr());
                }
                self.post(e);
            }
            rest = &rest[n..];
        }
    }

    pub fn handle(&mut self, m: &ClientMsg) {
        match *m {
            ClientMsg::MouseMove { x, y } => self.move_to(x, y),
            ClientMsg::MouseButton { button, down } => self.button(button as usize, down),
            ClientMsg::Wheel { delta, horizontal } => self.wheel(delta, horizontal),
            ClientMsg::Key { vk, scan, flags } => self.key(vk, scan, flags),
            ClientMsg::Text(ref t) => self.text(t),
            ClientMsg::ReleaseAll => self.release_all(),
            _ => {}
        }
    }

    /// Releases every key and button the remote user still holds down.
    pub fn release_all(&mut self) {
        self.wheel = [0, 0];
        self.keys.remove(&VK_CAPS_LOCK);
        for b in 0..self.buttons.len() {
            if self.buttons[b] {
                self.button(b, false);
            }
        }
        let keys: Vec<u16> = self.keys.iter().copied().collect();
        // Modifiers last, so the other keys' releases carry no stray modifier.
        let (mods, others): (Vec<u16>, Vec<u16>) = keys.into_iter().partition(|&k| modifier_flag(k).is_some());
        for k in others.into_iter().chain(mods) {
            self.key_event(k, false);
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
        if std::mem::take(&mut self.caps) {
            self.key_event(VK_CAPS_LOCK, false);
        }
        if !self.source.is_null() {
            unsafe { CFRelease(self.source) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_of_the_wire_has_a_mac_key_or_is_left_out_on_purpose() {
        // The letters and digits, by position.
        for (evdev, mac) in [(30, 0x00), (16, 0x0c), (44, 0x06), (2, 0x12), (11, 0x1d), (28, 0x24), (57, 0x31)] {
            assert_eq!(mac_key(evdev), Some(mac), "evdev {evdev}");
        }
        // No two keys of the main block share a Mac key.
        let mut seen = HashSet::new();
        for evdev in 1..=126u16 {
            if let Some(k) = mac_key(evdev) {
                assert!(seen.insert(k), "evdev {evdev} repeats Mac key {k:#x}");
            }
        }
        assert_eq!(modifier_flag(mac_key(125).unwrap()), Some(FLAG_COMMAND));
        assert_eq!(modifier_flag(mac_key(56).unwrap()), Some(FLAG_OPTION));
    }

    #[test]
    fn wheels_scroll_by_points() {
        let mut rest = 0;
        assert_eq!((points(&mut rest, 120), rest), (70, 0));
        assert_eq!((points(&mut rest, -240), rest), (-140, 0));
        // Steps too small for a point add up to as much, either way.
        assert_eq!(points(&mut rest, 1), 0);
        assert_eq!((1..120).map(|_| points(&mut rest, 1)).sum::<i32>(), 70);
        assert_eq!((0..120).map(|_| points(&mut rest, -1)).sum::<i32>(), -70);
        assert_eq!(rest, 0);
        // However fast it turns, a page or so at once, and nothing left over.
        assert_eq!(points(&mut rest, i16::MIN), -1400);
        assert_eq!(points(&mut rest, i16::MAX), 1400);
        assert!(rest.abs() < WHEEL_STEP);
    }

    /// Quartz knows them; that it does is checked here (nothing is posted).
    #[test]
    fn keys_carry_what_they_are() {
        let flags = |key| unsafe {
            let e = CGEventCreateKeyboardEvent(std::ptr::null(), key, true);
            let f = CGEventGetFlags(e) & KEY_FLAGS;
            CFRelease(e);
            f
        };
        let (keypad, help, function) = (0x20_0000, 0x40_0000, 0x80_0000);
        for (key, expected) in [
            (0x00, 0),                 // A
            (VK_CONTROL, 0),           // Control
            (0x7b, keypad | function), // Left
            (0x7a, function),          // F1
            (0x73, function),          // Home
            (0x75, function),          // Delete (forward)
            (0x72, help | function),   // Help
            (0x53, keypad),            // Keypad 1
        ] {
            assert_eq!(flags(key), expected, "key {key:#x}");
        }
    }
}
