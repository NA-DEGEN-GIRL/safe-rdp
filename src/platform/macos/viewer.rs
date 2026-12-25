//! Viewer on macOS: an AppKit window that shows the remote screen through Core Animation
//! (scaled to fit, letterboxed, on the GPU) and forwards keyboard and mouse. The session itself
//! (connecting, reconnecting, decoding, files, sound) is the one the Linux viewer runs
//! (`unix::session`).
//!
//! Keys go by position. Command is Ctrl on the host and Control is Win, so the Mac's shortcuts
//! (Command+C, +V, +Z...) do there what they do here; Option is Alt and Right Command the Korean
//! Han/Eng key.
//!
//! Hotkeys (Command and Option alone held with the key, as Ctrl+Alt on the other viewers):
//!   Command+Option+Enter  toggle full screen
//!   Command+Option+End    send Ctrl+Alt+Del to the host (service mode only)
//!   Command+Option+1..9   show the host's monitor 1..9; +0 all of them (a host of several)
//!   Command+Option+P      get the files copied on the host (saved in Downloads/safe-rdp)
//!   Command+Option+S      sound on/off
//!   Command+Option+Q      next picture quality (lossless, balanced, low)
//!   Command+Option+B      privacy mode on/off (the host's screen blanked)
//! Files dropped on the window are sent once Return is pressed in it (Esc: not).

use super::app::{self, POLICY_REGULAR};
use super::cf::{CGPoint, CGRect, CGSize};
use super::keys::evdev_of;
use super::keymap::{self, KEY_ENTER, KEY_HANGEUL, KEY_KPENTER, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_RIGHTMETA};
use super::mem::LockedBuf;
use super::objc::{self, Block, BlockLiteral, Class, Id, NIL, Obj, Sel};
use crate::log;
use crate::platform::clipboard::{self, Clipboard};
use crate::platform::unix::session::*;
use crate::proto::*;
use crate::util::{Result, Secret};
use crate::viewer::{self as core, ViewerOptions};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

const KEY_ESC: u16 = 1;
const KEY_RIGHTSHIFT: u16 = 54;
/// How often notes that run out (toasts, questions) are looked at again.
const TICK: Duration = Duration::from_millis(250);

// Mac virtual keys that do not go by position.
const MAC_COMMAND: u16 = 0x37;
const MAC_RIGHT_COMMAND: u16 = 0x36;
const MAC_CONTROL: u16 = 0x3b;
const MAC_RIGHT_CONTROL: u16 = 0x3e;
const MAC_CAPS_LOCK: u16 = 0x39;
const MAC_FUNCTION: u16 = 0x3f;

/// Device-independent modifier flags, for events that do not tell the side.
const SHIFT_FLAG: usize = 1 << 17;
const CONTROL_FLAG: usize = 1 << 18;
const OPTION_FLAG: usize = 1 << 19;
const COMMAND_FLAG: usize = 1 << 20;
/// Device-dependent modifier bits of NSEvent's modifierFlags, by Mac key.
const SIDE_MASK: usize = 0x207f;
const SIDE_BITS: [(u16, usize); 8] = [
    (0x38, 0x02),   // Left Shift
    (0x3c, 0x04),   // Right Shift
    (0x3b, 0x01),   // Left Control
    (0x3e, 0x2000), // Right Control
    (0x3a, 0x20),   // Left Option
    (0x3d, 0x40),   // Right Option
    (0x37, 0x08),   // Left Command
    (0x36, 0x10),   // Right Command
];

// NSEvent types and masks.
const EV_KEY_DOWN: usize = 10;
const EV_KEY_UP: usize = 11;
const EV_FLAGS_CHANGED: usize = 12;
const KEY_EVENTS_MASK: u64 = (1 << EV_KEY_DOWN) | (1 << EV_KEY_UP) | (1 << EV_FLAGS_CHANGED);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateWithName(name: *const c_void) -> *const c_void;
    fn CGColorSpaceRelease(cs: *const c_void);
    fn CGDataProviderCreateWithData(
        info: *mut c_void,
        data: *const c_void,
        size: usize,
        release: extern "C" fn(*mut c_void, *const c_void, usize),
    ) -> *const c_void;
    fn CGDataProviderRelease(p: *const c_void);
    #[allow(clippy::too_many_arguments)]
    fn CGImageCreate(
        w: usize,
        h: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: *const c_void,
        info: u32,
        provider: *const c_void,
        decode: *const f64,
        interpolate: bool,
        intent: i32,
    ) -> *const c_void;
    fn CGImageRelease(i: *const c_void);
    fn CGColorGetConstantColor(name: *const c_void) -> *const c_void;
    static kCGColorSpaceSRGB: *const c_void;
    static kCGColorBlack: *const c_void;
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {
    static kCAGravityResizeAspect: Id;
    static kCAFilterTrilinear: Id;
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSPasteboardTypeFileURL: Id;
    static NSFontAttributeName: Id;
    static NSForegroundColorAttributeName: Id;
}

/// BGRX, little-endian: kCGImageAlphaNoneSkipFirst | kCGBitmapByteOrder32Little.
const BGRX: u32 = 6 | (2 << 12);

/// Pixel buffers the pictures shown were made from, back from Core Animation for reuse (wiped
/// when dropped).
static SPARE: Mutex<Vec<LockedBuf>> = Mutex::new(Vec::new());

extern "C" fn release_pixels(info: *mut c_void, _data: *const c_void, _size: usize) {
    let buf = unsafe { Box::from_raw(info.cast::<LockedBuf>()) };
    let mut spare = SPARE.lock().unwrap_or_else(PoisonError::into_inner);
    if spare.len() < 3 {
        spare.push(*buf);
    }
}

fn pixel_buffer(len: usize) -> LockedBuf {
    let mut spare = SPARE.lock().unwrap_or_else(PoisonError::into_inner);
    spare.retain(|b| b.len() == len);
    spare.pop().unwrap_or_else(|| LockedBuf::new(len))
}

/// Wakes the window: the picture, cursor or notes changed, or the session ended.
struct MainWaker {
    queued: Arc<AtomicBool>,
}

impl Wakeup for MainWaker {
    fn wake(&self) {
        if !self.queued.swap(true, Ordering::SeqCst) {
            let q = self.queued.clone();
            app::main_async(move || {
                q.store(false, Ordering::SeqCst);
                with_ui(|ui| ui.refresh());
            });
        }
    }
}

/// The window's state, on the main thread.
struct Ui {
    shared: Arc<Shared>,
    window: Obj,
    view: Id,
    note_box: NoteBox,
    /// View only by the user's choice (`view_only` adds the host's).
    own_view_only: bool,
    note: Option<String>,
    /// The size of the view that the note was laid out for.
    note_room: CGSize,
    remote: (usize, usize),
    /// `Shared::connections` as last seen.
    connection: u32,
    /// Remote modifiers held (evdev codes), for the hotkeys.
    mods: HashSet<u16>,
    /// Keys pressed on the host: their repeats and release go there.
    sent: HashSet<u16>,
    /// Hotkey keys whose release must not reach the host either.
    swallowed: HashSet<u16>,
    buttons: u16,
    /// Dropped files waiting for Return, and since when.
    pending: Option<(Vec<PathBuf>, Instant)>,
    /// Scrolling not sent yet, in fractions of a wheel unit (vertical, horizontal).
    scroll: [f64; 2],
    cursor: Cursor,
    closed: bool,
}

/// The note over the picture: white text in a dark box at the top, also in full screen, where
/// the window has no title. Layers rather than a view, which would take the clicks on it.
struct NoteBox {
    back: Obj,
    text: Obj,
}

impl NoteBox {
    const FONT_SIZE: f64 = 15.0;
    /// Points around the text, and around the box.
    const PADDING: f64 = 10.0;

    /// Adds the (hidden) box to `view`, whose coordinates start at the top.
    fn new(view: Id) -> Result<NoteBox> {
        unsafe {
            let back = Obj::own(msg!(objc::class(c"CALayer"), c"new" => Id)).ok_or("CALayer")?;
            let text = Obj::own(msg!(objc::class(c"CATextLayer"), c"new" => Id)).ok_or("CATextLayer")?;
            let dark = msg!(objc::class(c"NSColor"), c"colorWithSRGBRed:green:blue:alpha:", 0.0; f64, 0.0; f64, 0.0; f64, 0.8; f64 => Id);
            msg!(back.get(), c"setBackgroundColor:", msg!(dark, c"CGColor" => Id); Id => ());
            msg!(back.get(), c"setCornerRadius:", Self::PADDING; f64 => ());
            msg!(back.get(), c"setHidden:", 1i8; i8 => ());
            msg!(text.get(), c"setWrapped:", 1i8; i8 => ());
            msg!(back.get(), c"addSublayer:", text.get(); Id => ());
            msg!(msg!(view, c"layer" => Id), c"addSublayer:", back.get(); Id => ());
            Ok(NoteBox { back, text })
        }
    }

    /// Shows `note` (`None`: nothing) in a view of `room`, on a screen of `scale` pixels a point.
    fn show(&self, note: Option<&str>, room: CGSize, scale: f64) {
        unsafe {
            let ca = objc::class(c"CATransaction");
            msg!(ca, c"begin" => ());
            msg!(ca, c"setDisableActions:", 1i8; i8 => ());
            msg!(self.back.get(), c"setHidden:", note.is_none() as i8; i8 => ());
            if let Some(string) = note.and_then(|n| white_text(n, Self::FONT_SIZE)) {
                let p = Self::PADDING;
                let most = CGSize { width: (room.width - 4.0 * p).max(100.0), height: room.height };
                // NSStringDrawingUsesLineFragmentOrigin: of all lines.
                let size = msg!(string.get(), c"boundingRectWithSize:options:context:", most; CGSize, 1isize; isize, NIL; Id => CGRect).size;
                let size = CGSize { width: size.width.ceil(), height: size.height.ceil() };
                let around = CGSize { width: size.width + 2.0 * p, height: size.height + 2.0 * p };
                let left = ((room.width - around.width) / 2.0).round();
                msg!(self.back.get(), c"setFrame:", CGRect { origin: CGPoint { x: left, y: p }, size: around }; CGRect => ());
                msg!(self.text.get(), c"setFrame:", CGRect { origin: CGPoint { x: p, y: p }, size }; CGRect => ());
                msg!(self.text.get(), c"setContentsScale:", scale; f64 => ());
                msg!(self.text.get(), c"setString:", string.get(); Id => ());
            }
            msg!(ca, c"commit" => ());
        }
    }
}

/// `text` as an NSAttributedString in white.
fn white_text(text: &str, font_size: f64) -> Option<Obj> {
    unsafe {
        let attributes = msg!(objc::class(c"NSMutableDictionary"), c"dictionary" => Id);
        let font = msg!(objc::class(c"NSFont"), c"systemFontOfSize:", font_size; f64 => Id);
        let white = msg!(objc::class(c"NSColor"), c"whiteColor" => Id);
        msg!(attributes, c"setObject:forKey:", font; Id, NSFontAttributeName; Id => ());
        msg!(attributes, c"setObject:forKey:", white; Id, NSForegroundColorAttributeName; Id => ());
        let s = msg!(objc::class(c"NSAttributedString"), c"alloc" => Id);
        Obj::own(msg!(s, c"initWithString:attributes:", objc::ns_string(text).get(); Id, attributes; Id => Id))
    }
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f)))
}

/// The evdev code a Mac key sends: by position, but Command is Ctrl, Control is Win, and Right
/// Command the Han/Eng key.
fn remote_key(mac: u16) -> Option<u16> {
    match mac {
        MAC_COMMAND => Some(KEY_LEFTCTRL),
        MAC_RIGHT_COMMAND => Some(KEY_HANGEUL),
        MAC_CONTROL => Some(KEY_LEFTMETA),
        MAC_RIGHT_CONTROL => Some(KEY_RIGHTMETA),
        MAC_FUNCTION => None,
        m => evdev_of(m),
    }
}

/// Where a `fw*fh` picture shows in a `bw*bh` view (letterboxed, as Core Animation draws it).
fn dest(bw: f64, bh: f64, fw: usize, fh: usize) -> (f64, f64, f64, f64) {
    if bw <= 0.0 || bh <= 0.0 || fw == 0 || fh == 0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let s = (bw / fw as f64).min(bh / fh as f64);
    let (w, h) = (fw as f64 * s, fh as f64 * s);
    ((bw - w) / 2.0, (bh - h) / 2.0, w, h)
}

/// The wheel units (120 a notch) for what an event scrolled by `delta`. A trackpad's `precise`
/// deltas are points on this screen, `scale` of which show a remote pixel: one unit for each of
/// those pixels, so that the remote page about follows the fingers. A wheel's are lines, of 40
/// units, but a slow turn is only a fraction of one here: a notch is sent as such at least.
fn wheel_units(delta: f64, precise: bool, scale: f64) -> f64 {
    if delta == 0.0 {
        0.0
    } else if precise {
        delta / scale.max(0.01)
    } else {
        (delta.abs() * 40.0).max(120.0).copysign(delta)
    }
}

impl Ui {
    fn view_only(&self) -> bool {
        self.own_view_only || self.shared.flags() & F_VIEW_ONLY != 0
    }

    fn files_allowed(&self) -> bool {
        self.shared.flags() & F_FILES != 0 && !self.view_only()
    }

    fn send(&self, m: ClientMsg) {
        self.shared.send(m);
    }

    /// Changes a host setting, for the next hello too; the host confirms it with a `State`.
    fn set(&mut self, key: u8, value: u32) {
        {
            let mut o = self.shared.opts.lock().unwrap_or_else(PoisonError::into_inner);
            match key {
                SET_QUALITY => o.quality = value as u8,
                SET_MONITOR => o.monitor = value as u8,
                SET_AUDIO => o.audio = value == 1,
                SET_PRIVACY => o.privacy = value == 1,
                _ => {}
            }
        }
        self.send(ClientMsg::Set { key, value });
    }

    fn hotkey(&mut self, h: Hotkey) {
        let (flags, shared) = (self.shared.flags(), self.shared.clone());
        let toast = |t: String| shared.toast(t);
        match h {
            Hotkey::FullScreen => unsafe { msg!(self.window.get(), c"toggleFullScreen:", NIL; Id => ()) },
            Hotkey::Sas if flags & F_SAS != 0 && !self.view_only() => self.send(ClientMsg::Sas),
            Hotkey::Sas => toast("Ctrl+Alt+Del forwarding is not enabled on the host".into()),
            Hotkey::Monitor(m) => {
                toast(format!("showing {}", monitor_name(m)));
                self.set(SET_MONITOR, m as u32);
            }
            Hotkey::GetFiles if self.files_allowed() => {
                self.shared.pull.lock().unwrap_or_else(PoisonError::into_inner).request(self.shared.ms());
                toast("asking the host for the files copied there...".into());
                self.send(ClientMsg::FilePull);
            }
            Hotkey::GetFiles => toast("this session cannot transfer files".into()),
            Hotkey::Sound if flags & F_AUDIO != 0 => {
                let on = !self.shared.opts.lock().unwrap_or_else(PoisonError::into_inner).audio;
                toast(format!("sound {}", if on { "on" } else { "off" }));
                self.set(SET_AUDIO, on as u32);
            }
            Hotkey::Sound => toast("the host does not share its sound".into()),
            Hotkey::Quality => {
                let q = next_quality(self.shared.quality.load(Ordering::SeqCst));
                self.shared.quality.store(q as u8, Ordering::SeqCst);
                toast(format!("quality: {}", quality_name(q)));
                self.set(SET_QUALITY, q);
            }
            Hotkey::Privacy if flags & F_PRIVACY != 0 && !self.view_only() => {
                let on = !self.shared.opts.lock().unwrap_or_else(PoisonError::into_inner).privacy;
                toast(format!("privacy mode {}", if on { "on" } else { "off" }));
                self.set(SET_PRIVACY, on as u32);
            }
            Hotkey::Privacy => toast("the host does not offer privacy mode to this session".into()),
        }
    }

    fn release_all(&mut self) {
        self.mods.clear();
        self.swallowed.clear();
        self.sent.clear();
        self.buttons = 0;
        if !self.view_only() {
            self.send(ClientMsg::ReleaseAll);
        }
    }

    /// A key (as the host knows it) pressed or let go here.
    fn on_key(&mut self, press: bool, evdev: u16) {
        if matches!(evdev, KEY_LEFTCTRL | KEY_RIGHTCTRL | KEY_LEFTALT | KEY_RIGHTALT | KEY_LEFTMETA | KEY_RIGHTMETA | KEY_LEFTSHIFT | KEY_RIGHTSHIFT) {
            if press {
                self.mods.insert(evdev);
            } else {
                self.mods.remove(&evdev);
            }
        }
        let held = |m: &HashSet<u16>, a, b| m.contains(&a) || m.contains(&b);
        let ctrl = held(&self.mods, KEY_LEFTCTRL, KEY_RIGHTCTRL);
        let alt = held(&self.mods, KEY_LEFTALT, KEY_RIGHTALT);
        let win = held(&self.mods, KEY_LEFTMETA, KEY_RIGHTMETA);
        let shift = held(&self.mods, KEY_LEFTSHIFT, KEY_RIGHTSHIFT);
        if !press && self.swallowed.remove(&evdev) {
            return;
        }
        if press && self.swallowed.contains(&evdev) {
            return;
        }
        let down = self.sent.contains(&evdev);
        if press && !down && ctrl && alt && !shift && !win
            && let Some(h) = local_hotkey(evdev, self.shared.monitors.load(Ordering::SeqCst))
        {
            self.swallowed.insert(evdev);
            return self.hotkey(h);
        }
        if self.pending.as_ref().is_some_and(|(_, since)| since.elapsed() >= ASK_FOR) {
            self.pending = None;
            self.shared.notes(|n| n.ask = None);
        }
        if press && !down && self.pending.is_some() && !(ctrl || alt || win)
            && let Some(send) = match evdev {
                KEY_ENTER | KEY_KPENTER => Some(true),
                KEY_ESC => Some(false),
                _ => None,
            }
        {
            self.swallowed.insert(evdev);
            let (paths, _) = self.pending.take().unwrap();
            self.shared.notes(|n| n.ask = None);
            if send {
                queue_upload(&self.shared, paths);
            }
            return;
        }
        if self.view_only() {
            return;
        }
        let Some((vk, scan, extended)) = keymap::from_evdev(evdev) else { return };
        if press {
            self.sent.insert(evdev);
        } else {
            self.sent.remove(&evdev);
        }
        let mut flags = if press { 0 } else { KEY_UP };
        if extended {
            flags |= KEY_EXTENDED;
        }
        self.send(ClientMsg::Key { vk, scan, flags });
    }

    /// A key event of this window's; whether it was this viewer's to take.
    fn on_key_event(&mut self, ev: Id) {
        unsafe {
            let kind = msg!(ev, c"type" => usize);
            let code = msg!(ev, c"keyCode" => u16);
            match kind {
                EV_KEY_DOWN | EV_KEY_UP => {
                    if let Some(e) = remote_key(code) {
                        self.on_key(kind == EV_KEY_DOWN, e);
                    }
                }
                EV_FLAGS_CHANGED => {
                    let flags = msg!(ev, c"modifierFlags" => usize);
                    if code == MAC_CAPS_LOCK {
                        // Caps Lock reports its state, not the key: each change is one press.
                        if let Some(e) = remote_key(code) {
                            self.on_key(true, e);
                            self.on_key(false, e);
                        }
                        return;
                    }
                    let Some(&(_, bit)) = SIDE_BITS.iter().find(|(k, _)| *k == code) else { return };
                    if let Some(e) = remote_key(code) {
                        // Events made by programs may carry only the flag of the kind.
                        let kind = match code {
                            0x38 | 0x3c => SHIFT_FLAG,
                            0x3b | 0x3e => CONTROL_FLAG,
                            0x3a | 0x3d => OPTION_FLAG,
                            _ => COMMAND_FLAG,
                        };
                        let down = if flags & SIDE_MASK != 0 { flags & bit != 0 } else { flags & kind != 0 };
                        // Right Command is Han/Eng: one tap.
                        if e == KEY_HANGEUL {
                            if down {
                                self.on_key(true, e);
                                self.on_key(false, e);
                            }
                        } else {
                            self.on_key(down, e);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The remote point under a mouse event.
    fn remote_point(&self, ev: Id) -> (u16, u16) {
        unsafe {
            let loc = msg!(ev, c"locationInWindow" => CGPoint);
            let p = msg!(self.view, c"convertPoint:fromView:", loc; CGPoint, NIL; Id => CGPoint);
            let b = msg!(self.view, c"bounds" => CGRect);
            let (fw, fh) = self.remote;
            let (dx, dy, dw, dh) = dest(b.size.width, b.size.height, fw, fh);
            let rx = (((p.x - dx) / dw.max(1.0)) * fw as f64).floor().clamp(0.0, fw.saturating_sub(1) as f64);
            let ry = (((p.y - dy) / dh.max(1.0)) * fh as f64).floor().clamp(0.0, fh.saturating_sub(1) as f64);
            (rx as u16, ry as u16)
        }
    }

    fn on_mouse(&mut self, ev: Id, button: Option<(u8, bool)>) {
        self.apply_cursor();
        if self.view_only() {
            return;
        }
        let (x, y) = self.remote_point(ev);
        self.send(ClientMsg::MouseMove { x, y });
        let Some((b, press)) = button else { return };
        let bit = 1u16 << b;
        if press == (self.buttons & bit != 0) {
            return;
        }
        self.buttons ^= bit;
        self.send(ClientMsg::MouseButton { button: b, down: press });
    }

    fn on_scroll(&mut self, ev: Id) {
        if self.view_only() {
            return;
        }
        unsafe {
            // A trackpad's scrolling runs on after the fingers left it. With Ctrl held by then, for
            // the next shortcut, the host would take it for zooming.
            if !self.mods.is_empty() && msg!(ev, c"momentumPhase" => usize) != 0 {
                return;
            }
            let b = msg!(self.view, c"bounds" => CGRect);
            let (_, _, shown, _) = dest(b.size.width, b.size.height, self.remote.0, self.remote.1);
            let scale = shown / self.remote.0.max(1) as f64;
            let precise = msg!(ev, c"hasPreciseScrollingDeltas" => i8) != 0;
            let (dx, dy) = (msg!(ev, c"scrollingDeltaX" => f64), msg!(ev, c"scrollingDeltaY" => f64));
            // Windows: positive is up or to the right; macOS: up or to the left.
            self.scroll[0] += wheel_units(dy, precise, scale);
            self.scroll[1] -= wheel_units(dx, precise, scale);
        }
        for (i, horizontal) in [(0, false), (1, true)] {
            let whole = self.scroll[i].trunc();
            if whole != 0.0 {
                self.scroll[i] -= whole;
                self.send(ClientMsg::Wheel { delta: whole.clamp(-30_000.0, 30_000.0) as i16, horizontal });
            }
        }
    }

    fn apply_cursor(&self) {
        let sel = match self.cursor {
            Cursor::IBeam => c"IBeamCursor",
            Cursor::Cross => c"crosshairCursor",
            Cursor::Hand => c"pointingHandCursor",
            Cursor::No => c"operationNotAllowedCursor",
            Cursor::SizeWe => c"resizeLeftRightCursor",
            Cursor::SizeNs => c"resizeUpDownCursor",
            Cursor::SizeAll => c"closedHandCursor",
            _ => c"arrowCursor",
        };
        unsafe { msg!(msg!(objc::class(c"NSCursor"), sel => Id), c"set" => ()) };
    }

    /// Shows what the other threads changed: the picture, the cursor, a new connection, notes.
    fn refresh(&mut self) {
        let shared = self.shared.clone();
        if shared.is_closed() {
            self.close();
            return;
        }
        let connection = shared.connections.load(Ordering::SeqCst);
        if connection != self.connection {
            self.connection = connection;
            self.sent.clear();
            self.buttons = 0;
        }
        self.present();
        if shared.cursor_changed.swap(false, Ordering::SeqCst) {
            self.cursor = Cursor::from_u8(shared.cursor.load(Ordering::SeqCst));
            self.apply_cursor();
        }
        let note = shared.notes.lock().unwrap_or_else(PoisonError::into_inner).current(Instant::now()).map(|n| n.replace("Ctrl+Alt+P", "Command+Option+P"));
        let room = unsafe { msg!(self.view, c"bounds" => CGRect) }.size;
        if note != self.note || note.is_some() && room != self.note_room {
            unsafe { self.note_box.show(note.as_deref(), room, msg!(self.window.get(), c"backingScaleFactor" => f64)) };
            (self.note, self.note_room) = (note, room);
        }
    }

    /// Hands the newest picture to Core Animation.
    fn present(&mut self) {
        let mut fb = self.shared.ui_fb();
        if fb.dirty.is_none() && !fb.resized {
            return;
        }
        let (w, h) = (fb.w, fb.h);
        if w == 0 || h == 0 {
            return;
        }
        let mut buf = pixel_buffer(w * h * 4);
        buf.as_mut_slice().copy_from_slice(fb.px.as_slice());
        fb.dirty = None;
        fb.resized = false;
        drop(fb);
        self.remote = (w, h);
        unsafe {
            let ptr = buf.as_slice().as_ptr();
            let info = Box::into_raw(Box::new(buf));
            let provider = CGDataProviderCreateWithData(info.cast(), ptr.cast(), w * h * 4, release_pixels);
            let space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
            let image = CGImageCreate(w, h, 8, 32, w * 4, space, BGRX, provider, std::ptr::null(), true, 0);
            CGColorSpaceRelease(space);
            CGDataProviderRelease(provider);
            if image.is_null() {
                return;
            }
            let layer = msg!(self.view, c"layer" => Id);
            let ca = objc::class(c"CATransaction");
            msg!(ca, c"begin" => ());
            msg!(ca, c"setDisableActions:", 1i8; i8 => ());
            msg!(layer, c"setContents:", image as Id; Id => ());
            msg!(ca, c"commit" => ());
            CGImageRelease(image);
        }
    }

    fn close(&mut self) {
        if !std::mem::replace(&mut self.closed, true) {
            unsafe { msg!(self.window.get(), c"close" => ()) };
            stop_app();
        }
    }
}

fn stop_app() {
    app::main_async(|| unsafe {
        let a = app::app();
        msg!(a, c"stop:", NIL; Id => ());
        let ev = msg!(objc::class(c"NSEvent"),
            c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:",
            15usize; usize, CGPoint::default(); CGPoint, 0usize; usize, 0f64; f64,
            0isize; isize, NIL; Id, 0i16; i16, 0isize; isize, 0isize; isize => Id);
        msg!(a, c"postEvent:atStart:", ev; Id, 1i8; i8 => ());
    });
}

// The view class: mouse, drops, layer. Keys come through the local event monitor instead, which
// also sees Command combinations and their releases.

extern "C" fn yes(_this: Id, _cmd: Sel) -> i8 {
    1
}

fn button_of(ev: Id) -> u8 {
    match unsafe { msg!(ev, c"buttonNumber" => isize) } {
        2 => BTN_MIDDLE,
        3 => BTN_X1,
        4 => BTN_X2,
        _ => BTN_MIDDLE,
    }
}

extern "C" fn mouse_down(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_mouse(ev, Some((BTN_LEFT, true))));
}
extern "C" fn mouse_up(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_mouse(ev, Some((BTN_LEFT, false))));
}
extern "C" fn right_down(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_mouse(ev, Some((BTN_RIGHT, true))));
}
extern "C" fn right_up(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_mouse(ev, Some((BTN_RIGHT, false))));
}
extern "C" fn other_down(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_mouse(ev, Some((button_of(ev), true))));
}
extern "C" fn other_up(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_mouse(ev, Some((button_of(ev), false))));
}
extern "C" fn moved(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_mouse(ev, None));
}
extern "C" fn scrolled(_this: Id, _cmd: Sel, ev: Id) {
    with_ui(|ui| ui.on_scroll(ev));
}

extern "C" fn dragging_entered(_this: Id, _cmd: Sel, _info: Id) -> usize {
    let ok = with_ui(|ui| ui.files_allowed()).unwrap_or(false);
    if ok { 1 } else { 0 } // NSDragOperationCopy
}

extern "C" fn perform_drag(_this: Id, _cmd: Sel, info: Id) -> i8 {
    let paths = clipboard::file_paths(unsafe { msg!(info, c"draggingPasteboard" => Id) }, MAX_BATCH);
    if paths.is_empty() {
        return 0;
    }
    with_ui(|ui| {
        if !ui.files_allowed() {
            ui.shared.toast("this session cannot transfer files".into());
            return;
        }
        let question = drop_question(&paths, false).replace("Enter: send", "Return: send");
        ui.pending = Some((paths, Instant::now()));
        ui.shared.notes(|n| n.ask = Some((question, Instant::now() + ASK_FOR)));
    });
    // The Return that answers goes to the program in front, still the one dragged from.
    if let Some(window) = with_ui(|ui| ui.window.get()) {
        unsafe {
            msg!(app::app(), c"activateIgnoringOtherApps:", 1i8; i8 => ());
            msg!(window, c"makeKeyAndOrderFront:", NIL; Id => ());
        }
    }
    1
}

fn view_class() -> Class {
    static ONCE: Once = Once::new();
    static mut CLASS: usize = 0;
    ONCE.call_once(|| unsafe {
        let cls = objc::objc_allocateClassPair(objc::class(c"NSView"), c"SafeRdpView".as_ptr(), 0);
        let add = |sel: &std::ffi::CStr, imp: *const c_void, types: &std::ffi::CStr| {
            objc::class_addMethod(cls, objc::sel(sel), imp, types.as_ptr());
        };
        add(c"acceptsFirstResponder", yes as *const c_void, c"c@:");
        add(c"isFlipped", yes as *const c_void, c"c@:");
        add(c"acceptsFirstMouse:", yes as *const c_void, c"c@:@");
        add(c"mouseDown:", mouse_down as *const c_void, c"v@:@");
        add(c"mouseUp:", mouse_up as *const c_void, c"v@:@");
        add(c"mouseDragged:", moved as *const c_void, c"v@:@");
        add(c"rightMouseDown:", right_down as *const c_void, c"v@:@");
        add(c"rightMouseUp:", right_up as *const c_void, c"v@:@");
        add(c"rightMouseDragged:", moved as *const c_void, c"v@:@");
        add(c"otherMouseDown:", other_down as *const c_void, c"v@:@");
        add(c"otherMouseUp:", other_up as *const c_void, c"v@:@");
        add(c"otherMouseDragged:", moved as *const c_void, c"v@:@");
        add(c"mouseMoved:", moved as *const c_void, c"v@:@");
        add(c"scrollWheel:", scrolled as *const c_void, c"v@:@");
        add(c"draggingEntered:", dragging_entered as *const c_void, c"Q@:@");
        add(c"draggingUpdated:", dragging_entered as *const c_void, c"Q@:@");
        add(c"prepareForDragOperation:", yes as *const c_void, c"c@:@");
        add(c"performDragOperation:", perform_drag as *const c_void, c"c@:@");
        objc::objc_registerClassPair(cls);
        CLASS = cls as usize;
    });
    unsafe { CLASS as Class }
}

// The window's delegate: closing, the focus and full screen.

extern "C" fn will_close(_this: Id, _cmd: Sel, _n: Id) {
    with_ui(|ui| {
        ui.closed = true;
        ui.shared.close("closed".into());
    });
    stop_app();
}

/// In full screen the menu bar and the Dock stay away: pushed out by the pointer at the edges,
/// they would cover what is there on the remote screen.
extern "C" fn full_screen_options(_this: Id, _cmd: Sel, _window: Id, _proposed: usize) -> usize {
    const HIDE_DOCK: usize = 1 << 1;
    const HIDE_MENU_BAR: usize = 1 << 3;
    const FULL_SCREEN: usize = 1 << 10;
    FULL_SCREEN | HIDE_DOCK | HIDE_MENU_BAR
}

extern "C" fn entered_full_screen(_this: Id, _cmd: Sel, _n: Id) {
    with_ui(|ui| ui.shared.toast("Command+Option+Return leaves full screen".into()));
}

extern "C" fn resigned_key(_this: Id, _cmd: Sel, _n: Id) {
    // Keys let go elsewhere would stay down on the host.
    with_ui(|ui| ui.release_all());
}

fn delegate_class() -> Class {
    static ONCE: Once = Once::new();
    static mut CLASS: usize = 0;
    ONCE.call_once(|| unsafe {
        let cls = objc::objc_allocateClassPair(objc::class(c"NSObject"), c"SafeRdpWindowDelegate".as_ptr(), 0);
        objc::class_addMethod(cls, objc::sel(c"windowWillClose:"), will_close as *const c_void, c"v@:@".as_ptr());
        objc::class_addMethod(cls, objc::sel(c"windowDidResignKey:"), resigned_key as *const c_void, c"v@:@".as_ptr());
        objc::class_addMethod(cls, objc::sel(c"windowDidEnterFullScreen:"), entered_full_screen as *const c_void, c"v@:@".as_ptr());
        objc::class_addMethod(cls, objc::sel(c"window:willUseFullScreenPresentationOptions:"), full_screen_options as *const c_void, c"Q@:@Q".as_ptr());
        let proto = objc::objc_getProtocol(c"NSWindowDelegate".as_ptr());
        if !proto.is_null() {
            objc::class_addProtocol(cls, proto);
        }
        objc::objc_registerClassPair(cls);
        CLASS = cls as usize;
    });
    unsafe { CLASS as Class }
}

/// The local monitor's block: key events of the viewer's window go to the host (or are
/// hotkeys) and stop here; others go on.
extern "C" fn key_monitor(_block: *mut BlockLiteral<()>, ev: Id) -> Id {
    let ours = with_ui(|ui| unsafe { msg!(ev, c"window" => Id) } == ui.window.get()).unwrap_or(false);
    if !ours {
        return ev;
    }
    with_ui(|ui| ui.on_key_event(ev));
    NIL
}

/// The window: about 80% of the screen it opens on, the remote screen's shape.
fn make_window(title: &str, rw: usize, rh: usize, allow_capture: bool) -> Result<(Obj, Id)> {
    unsafe {
        let screen = msg!(objc::class(c"NSScreen"), c"mainScreen" => Id);
        let visible = if screen.is_null() { CGRect { origin: CGPoint::default(), size: CGSize { width: 1280.0, height: 800.0 } } } else { msg!(screen, c"visibleFrame" => CGRect) };
        let scale = (visible.size.width * 0.8 / rw.max(1) as f64).min(visible.size.height * 0.8 / rh.max(1) as f64);
        let size = CGSize { width: (rw as f64 * scale).max(320.0), height: (rh as f64 * scale).max(200.0) };
        let frame = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size };
        // Titled, closable, miniaturizable, resizable; buffered.
        let w = msg!(objc::class(c"NSWindow"), c"alloc" => Id);
        let w = msg!(w, c"initWithContentRect:styleMask:backing:defer:", frame; CGRect, 15usize; usize, 2usize; usize, 0i8; i8 => Id);
        let window = Obj::own(w).ok_or("cannot make the window")?;
        let win = window.get();
        msg!(win, c"setReleasedWhenClosed:", 0i8; i8 => ());
        let t = objc::ns_string(title);
        msg!(win, c"setTitle:", t.get(); Id => ());
        msg!(win, c"setAcceptsMouseMovedEvents:", 1i8; i8 => ());
        msg!(win, c"setCollectionBehavior:", 128usize; usize => ()); // full-screen primary
        if !allow_capture {
            // NSWindowSharingNone: out of screenshots and recordings that go through the
            // window server's sharing.
            msg!(win, c"setSharingType:", 0usize; usize => ());
        }
        let view = msg!(view_class(), c"alloc" => Id);
        let view = msg!(view, c"initWithFrame:", frame; CGRect => Id);
        msg!(view, c"setWantsLayer:", 1i8; i8 => ());
        let layer = msg!(view, c"layer" => Id);
        msg!(layer, c"setContentsGravity:", kCAGravityResizeAspect; Id => ());
        msg!(layer, c"setMinificationFilter:", kCAFilterTrilinear; Id => ());
        msg!(layer, c"setBackgroundColor:", CGColorGetConstantColor(kCGColorBlack) as Id; Id => ());
        let types = msg!(objc::class(c"NSArray"), c"arrayWithObject:", NSPasteboardTypeFileURL; Id => Id);
        msg!(view, c"registerForDraggedTypes:", types; Id => ());
        msg!(win, c"setContentView:", view; Id => ());
        msg!(view, c"release" => ());
        let delegate = msg!(delegate_class(), c"new" => Id);
        // The window does not retain its delegate: it lives as long as the process.
        msg!(win, c"setDelegate:", delegate; Id => ());
        msg!(win, c"center" => ());
        msg!(win, c"makeKeyAndOrderFront:", NIL; Id => ());
        msg!(win, c"makeFirstResponder:", view; Id => i8);
        Ok((window, view))
    }
}

pub fn run(target: &str, mut opts: ViewerOptions, psk: Secret<32>) -> Result<()> {
    assert!(app::is_main_thread(), "the viewer runs on the main thread");
    opts.instance = core::new_instance()?;
    let first = core::connect(target, &opts, &psk)?;
    check_size(first.width, first.height)?;
    let (w, h, flags) = (first.width, first.height, first.flags);
    let view_only = opts.view_only;
    let (fullscreen, clipboard, allow_capture) = (opts.fullscreen, opts.clipboard, opts.allow_capture);
    let title = title(&first.host_name, target);

    let shared = Arc::new(Shared::new(w, h, MainWaker { queued: Arc::new(AtomicBool::new(false)) }));
    shared.quality.store(opts.quality, Ordering::SeqCst);
    *shared.opts.lock().unwrap_or_else(PoisonError::into_inner) = opts;

    let clip = if clipboard && flags & F_CLIPBOARD != 0 {
        let s = shared.clone();
        match Clipboard::spawn(move |t| {
            if !view_only && s.flags() & (F_VIEW_ONLY | F_CLIPBOARD) == F_CLIPBOARD {
                s.send(ClientMsg::Clipboard(t));
            }
        }) {
            Ok(c) => Some(c),
            Err(e) => {
                log!("clipboard sharing unavailable: {e}");
                None
            }
        }
    } else {
        if clipboard {
            log!("host has clipboard sharing disabled");
        }
        None
    };

    let _pool = objc::Pool::new();
    let a = app::app();
    unsafe {
        msg!(a, c"setActivationPolicy:", POLICY_REGULAR; isize => i8);
        msg!(a, c"finishLaunching" => ());
    }
    let (window, view) = make_window(&title, w, h, allow_capture)?;
    let note_box = NoteBox::new(view)?;
    UI.with(|u| {
        *u.borrow_mut() = Some(Ui {
            shared: shared.clone(),
            window,
            view,
            note_box,
            own_view_only: view_only,
            note: None,
            note_room: CGSize::default(),
            remote: (w, h),
            connection: 0,
            mods: HashSet::new(),
            sent: HashSet::new(),
            swallowed: HashSet::new(),
            buttons: 0,
            pending: None,
            scroll: [0.0; 2],
            cursor: Cursor::Arrow,
            closed: false,
        })
    });
    // Keys reach the window through this before AppKit's own handling (menus, key equivalents).
    let monitor_block = Block::new((), key_monitor as *const c_void);
    let monitor = unsafe {
        let m = msg!(objc::class(c"NSEvent"), c"addLocalMonitorForEventsMatchingMask:handler:", KEY_EVENTS_MASK; u64, monitor_block.as_ptr(); *const c_void => Id);
        Obj::retain(m)
    };
    unsafe {
        msg!(a, c"activateIgnoringOtherApps:", 1i8; i8 => ());
    }
    if fullscreen {
        with_ui(|ui| ui.hotkey(Hotkey::FullScreen));
    }

    let session = {
        let shared = shared.clone();
        let target = target.to_string();
        std::thread::Builder::new().name("session".into()).spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| control(&shared, &target, &psk, first, clip.as_ref())));
            if r.is_err() {
                shared.close("the viewer failed while handling the host's data (out of memory?)".into());
            }
        })?
    };
    // Notes that run out by themselves, and the first picture.
    let ticker = {
        let shared = shared.clone();
        std::thread::Builder::new().name("tick".into()).spawn(move || {
            while !shared.is_closed() {
                shared.waker.wake();
                std::thread::sleep(TICK);
            }
            shared.waker.wake();
        })?
    };

    unsafe { msg!(a, c"run" => ()) };

    if let Some(m) = monitor {
        unsafe { msg!(objc::class(c"NSEvent"), c"removeMonitor:", m.get(); Id => ()) };
    }
    monitor_block.leak();
    shared.close("closed".into());
    let until = Instant::now() + CLOSE_WAIT;
    while !session.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = ticker.join();
    // Wipe the remote screen contents before returning, the window's last picture included.
    UI.with(|u| {
        if let Some(ui) = u.borrow_mut().take() {
            unsafe { msg!(msg!(ui.view, c"layer" => Id), c"setContents:", NIL; Id => ()) };
        }
    });
    shared.ui_fb().clear();
    SPARE.lock().unwrap_or_else(PoisonError::into_inner).clear();
    match shared.closed.lock().unwrap_or_else(PoisonError::into_inner).take() {
        Some(reason) if reason != "closed" => Err(reason.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wheel_and_the_trackpad_scroll_as_they_feel() {
        // Trackpad: a 4K screen in a window 1536 points wide shows 2.5 pixels per point.
        assert_eq!(wheel_units(100.0, true, 1536.0 / 3840.0), 250.0);
        assert_eq!(wheel_units(-0.5, true, 1.0), -0.5);
        // Wheel: a slow notch is a tenth of a line here, a fast one many.
        assert_eq!(wheel_units(0.1, false, 0.4), 120.0);
        assert_eq!(wheel_units(-1.0, false, 0.4), -120.0);
        assert_eq!(wheel_units(12.0, false, 0.4), 480.0);
        assert_eq!(wheel_units(0.0, false, 0.4), 0.0);
        // Before there is a picture.
        assert!(wheel_units(1.0, true, 0.0).is_finite());
    }
}
