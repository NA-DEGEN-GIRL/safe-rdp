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
    fn CGEventSetFlags(e: CGEventRef, flags: u64);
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
const SCROLL_UNIT_LINE: u32 = 1;

const FLAG_SHIFT: u64 = 0x2_0000;
const FLAG_CONTROL: u64 = 0x4_0000;
const FLAG_OPTION: u64 = 0x8_0000;
const FLAG_COMMAND: u64 = 0x10_0000;

const WHEEL_STEP: i32 = 120;
const MAX_WHEEL_LINES: i32 = 20;
/// Presses closer than this in time and space make a double (triple) click.
const MULTI_CLICK: Duration = Duration::from_millis(500);
const MULTI_CLICK_POINTS: f64 = 4.0;
/// Characters in one text event (Quartz takes at most 20 UTF-16 units).
const TEXT_UNITS: usize = 20;

const VK_SPACE: u16 = 0x31;
const VK_CONTROL: u16 = 0x3b;

/// Mac virtual key codes (kVK_*) by evdev code, for an ANSI keyboard.
fn mac_key(evdev: u16) -> Option<u16> {
    Some(match evdev {
        1 => 0x35,  // Esc
        2 => 0x12,  // 1
        3 => 0x13,  // 2
        4 => 0x14,  // 3
        5 => 0x15,  // 4
        6 => 0x17,  // 5
        7 => 0x16,  // 6
        8 => 0x1a,  // 7
        9 => 0x1c,  // 8
        10 => 0x19, // 9
        11 => 0x1d, // 0
        12 => 0x1b, // -
        13 => 0x18, // =
        14 => 0x33, // Backspace
        15 => 0x30, // Tab
        16 => 0x0c, // Q
        17 => 0x0d, // W
        18 => 0x0e, // E
        19 => 0x0f, // R
        20 => 0x11, // T
        21 => 0x10, // Y
        22 => 0x20, // U
        23 => 0x22, // I
        24 => 0x1f, // O
        25 => 0x23, // P
        26 => 0x21, // [
        27 => 0x1e, // ]
        28 => 0x24, // Enter
        29 => 0x3b, // Left Ctrl: Control
        30 => 0x00, // A
        31 => 0x01, // S
        32 => 0x02, // D
        33 => 0x03, // F
        34 => 0x05, // G
        35 => 0x04, // H
        36 => 0x26, // J
        37 => 0x28, // K
        38 => 0x25, // L
        39 => 0x29, // ;
        40 => 0x27, // '
        41 => 0x32, // `
        42 => 0x38, // Left Shift
        43 => 0x2a, // \
        44 => 0x06, // Z
        45 => 0x07, // X
        46 => 0x08, // C
        47 => 0x09, // V
        48 => 0x0b, // B
        49 => 0x2d, // N
        50 => 0x2e, // M
        51 => 0x2b, // ,
        52 => 0x2f, // .
        53 => 0x2c, // /
        54 => 0x3c, // Right Shift
        55 => 0x43, // Keypad *
        56 => 0x3a, // Left Alt: Option
        57 => 0x31, // Space
        58 => 0x39, // Caps Lock
        59 => 0x7a, // F1
        60 => 0x78, // F2
        61 => 0x63, // F3
        62 => 0x76, // F4
        63 => 0x60, // F5
        64 => 0x61, // F6
        65 => 0x62, // F7
        66 => 0x64, // F8
        67 => 0x65, // F9
        68 => 0x6d, // F10
        69 => 0x47, // Num Lock: Keypad Clear
        70 => 0x6b, // Scroll Lock: F14, as Apple keyboards place it
        71 => 0x59, // Keypad 7
        72 => 0x5b, // Keypad 8
        73 => 0x5c, // Keypad 9
        74 => 0x4e, // Keypad -
        75 => 0x56, // Keypad 4
        76 => 0x57, // Keypad 5
        77 => 0x58, // Keypad 6
        78 => 0x45, // Keypad +
        79 => 0x53, // Keypad 1
        80 => 0x54, // Keypad 2
        81 => 0x55, // Keypad 3
        82 => 0x52, // Keypad 0
        83 => 0x41, // Keypad .
        86 => 0x0a, // ISO key beside Left Shift
        87 => 0x67, // F11
        88 => 0x6f, // F12
        96 => 0x4c, // Keypad Enter
        97 => 0x3e, // Right Ctrl
        98 => 0x4b, // Keypad /
        99 => 0x69, // Print Screen: F13
        100 => 0x3d, // Right Alt: Right Option
        102 => 0x73, // Home
        103 => 0x7e, // Up
        104 => 0x74, // Page Up
        105 => 0x7b, // Left
        106 => 0x7c, // Right
        107 => 0x77, // End
        108 => 0x7d, // Down
        109 => 0x79, // Page Down
        110 => 0x72, // Insert: Help
        111 => 0x75, // Delete (forward)
        113 => 0x4a, // Mute
        114 => 0x49, // Volume Down
        115 => 0x48, // Volume Up
        117 => 0x51, // Keypad =
        119 => 0x71, // Pause: F15
        125 => 0x37, // Left Win: Command
        126 => 0x36, // Right Win: Right Command
        183 => 0x69, // F13
        184 => 0x6b, // F14
        185 => 0x71, // F15
        186 => 0x6a, // F16
        187 => 0x40, // F17
        188 => 0x4f, // F18
        189 => 0x50, // F19
        190 => 0x5a, // F20
        _ => return None,
    })
}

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

/// Synthesises the remote user's keyboard and mouse.
pub struct Injector {
    area: Area,
    display: Option<Display>,
    source: CGEventSourceRef,
    /// Mac keys and mouse buttons the remote user holds down.
    keys: HashSet<u16>,
    buttons: [bool; 5],
    /// Where the pointer is, in global points.
    at: CGPoint,
    /// The last press: when, where, which button, and how many clicks it made.
    last_press: Option<(Instant, CGPoint, u8, i64)>,
    /// Partial wheel rotation per axis (vertical, horizontal), in 1/120 notches.
    wheel: [i32; 2],
    warned: bool,
}

unsafe impl Send for Injector {}

impl Default for Injector {
    fn default() -> Injector {
        Injector {
            area: Area::default(),
            display: None,
            source: unsafe { CGEventSourceCreate(HID_SYSTEM_STATE) },
            keys: HashSet::new(),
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
        if a != self.area || self.display.is_none() {
            self.area = a;
            self.display = display_for(a);
        }
    }

    fn flags(&self) -> u64 {
        self.keys.iter().filter_map(|&k| modifier_flag(k)).fold(0, |f, m| f | m)
    }

    /// Posts `e` (and releases it); false if there was none.
    fn post(&mut self, e: CGEventRef) -> bool {
        if e.is_null() {
            return false;
        }
        unsafe {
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
        let axis = horizontal as usize;
        self.wheel[axis] += delta as i32;
        let lines = (self.wheel[axis] / WHEEL_STEP).clamp(-MAX_WHEEL_LINES, MAX_WHEEL_LINES);
        self.wheel[axis] = (self.wheel[axis] - lines * WHEEL_STEP).clamp(1 - WHEEL_STEP, WHEEL_STEP - 1);
        if lines == 0 {
            return;
        }
        // Windows: positive is up or to the right. Quartz: positive is up or to the left.
        let (v, h) = if horizontal { (0, -lines) } else { (lines, 0) };
        let e = unsafe { CGEventCreateScrollWheelEvent2(self.source, SCROLL_UNIT_LINE, 2, v, h, 0) };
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
            unsafe { CGEventSetFlags(e, self.flags()) };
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
        if !down && !self.keys.contains(&key) {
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
}
