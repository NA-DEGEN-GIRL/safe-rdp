//! Privacy mode on macOS: while a viewer is connected, blank the Mac's own screens and block its
//! local keyboard and mouse.
//!
//! * Every screen, also one that is connected later, gets a black, click-through window above
//!   everything but the shielding level (login and lock screens), on all Spaces, saying that a
//!   remote session is in progress. The capture leaves this program's windows out (`capture`),
//!   so the viewer still sees the desktop beneath them.
//! * An event tap at the HID level drops every keyboard, mouse and trackpad event that our
//!   `input::Injector` did not post. The injector marks its events with a random number, unknown
//!   to other programs, in the event's source user data. macOS disables a tap that is too slow;
//!   it is re-enabled at once.
//!
//! Needs the permission the injector needs anyway (from macOS 27.3: System & App Protection
//! Override). Dropping `Privacy` takes the windows and the tap away before it returns; if the
//! process ends, macOS removes both, so local input always comes back. The person at the Mac
//! can still lock it or switch it off with its power button (Touch ID), which no tap sees.
//!
//! Limits: the pointer stays visible; the menu bar's and Dock's own windows can show through for
//! a moment when they are summoned remotely, and so does the desktop on a screen just connected,
//! until macOS says that it is there.

use super::app;
use super::cf::{CFRelease, CGRect};
use super::objc::{self, Block, Id, NIL, Obj};
use crate::util::Result;
use crate::{bail, log};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, Once, OnceLock, PoisonError};

type CFMachPortRef = *const c_void;
type CFRunLoopRef = *const c_void;
type CGEventRef = *const c_void;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGShieldingWindowLevel() -> i32;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        mask: u64,
        callback: extern "C" fn(*const c_void, u32, CGEventRef, *mut c_void) -> CGEventRef,
        user: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(e: CGEventRef, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFMachPortCreateRunLoopSource(alloc: *const c_void, port: CFMachPortRef, order: isize) -> *const c_void;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: *const c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSApplicationDidChangeScreenParametersNotification: Id;
}

const HID_EVENT_TAP: u32 = 0;
const HEAD_INSERT: u32 = 0;
const TAP_DEFAULT: u32 = 0;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xffff_fffe;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xffff_ffff;
/// kCGEventSourceUserData.
pub const SOURCE_USER_DATA: u32 = 42;

const TEXT_KO: &str = "원격 세션 진행 중 - 이 화면은 가려져 있습니다";
const TEXT_EN: &str = "Remote session in progress";

/// The mark the injector puts on its events (`input_mark`).
static MARK: OnceLock<i64> = OnceLock::new();
/// Changes whenever the covers come, go or are made anew: the capture starts again then, to leave
/// them out. Odd while they are up.
pub static EPOCH: AtomicU64 = AtomicU64::new(0);
/// One privacy mode per process.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Events the tap saw, and those it dropped, while the privacy screen is on.
static SEEN: AtomicU64 = AtomicU64::new(0);
static BLOCKED: AtomicU64 = AtomicU64::new(0);

/// The random number the injector marks its events with, never 0.
pub fn input_mark() -> i64 {
    *MARK.get_or_init(|| {
        let mut b = [0u8; 8];
        let _ = crate::crypto::random(&mut b);
        (i64::from_ne_bytes(b) & i64::MAX) | 1
    })
}

extern "C" fn tap_callback(_proxy: *const c_void, kind: u32, event: CGEventRef, user: *mut c_void) -> CGEventRef {
    if kind == TAP_DISABLED_BY_TIMEOUT || kind == TAP_DISABLED_BY_USER_INPUT {
        let port = unsafe { *user.cast::<CFMachPortRef>() };
        if !port.is_null() {
            unsafe { CGEventTapEnable(port, true) };
        }
        return event;
    }
    SEEN.fetch_add(1, Ordering::Relaxed);
    if unsafe { CGEventGetIntegerValueField(event, SOURCE_USER_DATA) } == input_mark() {
        return event;
    }
    BLOCKED.fetch_add(1, Ordering::Relaxed);
    std::ptr::null()
}

/// The tap's thread, with its run loop.
struct Tap {
    run_loop: Mutex<Option<usize>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Tap {
    fn start() -> Result<Tap> {
        input_mark();
        let (tx, rx) = std::sync::mpsc::channel::<std::result::Result<usize, String>>();
        let thread = std::thread::Builder::new().name("privacy-tap".into()).spawn(move || unsafe {
            // Where the callback finds the port to re-enable; lives as long as this thread.
            let port_slot: Box<CFMachPortRef> = Box::new(std::ptr::null());
            let slot = Box::into_raw(port_slot);
            let port = CGEventTapCreate(HID_EVENT_TAP, HEAD_INSERT, TAP_DEFAULT, u64::MAX, tap_callback, slot.cast());
            if port.is_null() {
                let _ = tx.send(Err("macOS refused the input tap (is safe-rdp allowed under System & App Protection Override, or Accessibility?)".into()));
                drop(Box::from_raw(slot));
                return;
            }
            *slot = port;
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            let rl = CFRunLoopGetCurrent();
            CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
            CGEventTapEnable(port, true);
            let _ = tx.send(Ok(rl as usize));
            CFRunLoopRun();
            CGEventTapEnable(port, false);
            CFMachPortInvalidate(port);
            CFRelease(source);
            CFRelease(port);
            drop(Box::from_raw(slot));
        })?;
        match rx.recv() {
            Ok(Ok(rl)) => Ok(Tap { run_loop: Mutex::new(Some(rl)), thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                bail!("{e}")
            }
            Err(_) => bail!("the input tap thread ended"),
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        if let Some(rl) = self.run_loop.lock().unwrap_or_else(PoisonError::into_inner).take() {
            unsafe { CFRunLoopStop(rl as CFRunLoopRef) };
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

thread_local! {
    /// The covers, each with the place of its screen. They live on the main thread.
    static COVERS: RefCell<Vec<(CGRect, Obj)>> = const { RefCell::new(Vec::new()) };
}

fn label(text: &str, size: f64, frame: CGRect) -> Id {
    unsafe {
        let s = objc::ns_string(text);
        let l = msg!(objc::class(c"NSTextField"), c"labelWithString:", s.get(); Id => Id);
        msg!(l, c"setTextColor:", msg!(objc::class(c"NSColor"), c"whiteColor" => Id); Id => ());
        msg!(l, c"setFont:", msg!(objc::class(c"NSFont"), c"systemFontOfSize:", size; f64 => Id); Id => ());
        msg!(l, c"setAlignment:", 2isize; isize => ()); // NSTextAlignmentCenter
        msg!(l, c"setFrame:", frame; CGRect => ());
        l
    }
}

/// The places of the screens there are now.
fn screens() -> Vec<CGRect> {
    unsafe {
        let list = msg!(objc::class(c"NSScreen"), c"screens" => Id);
        let n = msg!(list, c"count" => usize);
        (0..n).map(|i| msg!(msg!(list, c"objectAtIndex:", i; usize => Id), c"frame" => CGRect)).collect()
    }
}

/// Covers the screen at `frame`.
fn cover(frame: CGRect) -> Option<Obj> {
    unsafe {
        let w = msg!(objc::class(c"NSWindow"), c"alloc" => Id);
        // Borderless, buffered, made now.
        let w = Obj::own(msg!(w, c"initWithContentRect:styleMask:backing:defer:", frame; CGRect, 0usize; usize, 2usize; usize, 0i8; i8 => Id))?;
        let win = w.get();
        msg!(win, c"setReleasedWhenClosed:", 0i8; i8 => ());
        msg!(win, c"setBackgroundColor:", msg!(objc::class(c"NSColor"), c"blackColor" => Id); Id => ());
        msg!(win, c"setOpaque:", 1i8; i8 => ());
        msg!(win, c"setLevel:", CGShieldingWindowLevel() as isize - 1; isize => ());
        msg!(win, c"setIgnoresMouseEvents:", 1i8; i8 => ());
        msg!(win, c"setHasShadow:", 0i8; i8 => ());
        // All Spaces, staying put, over full-screen apps, out of the window cycle.
        msg!(win, c"setCollectionBehavior:", 1usize | 16 | 64 | 256; usize => ());
        // NSWindowSharingNone: out of other programs' screenshots too.
        msg!(win, c"setSharingType:", 0usize; usize => ());
        let content = msg!(win, c"contentView" => Id);
        let (cw, ch) = (frame.size.width, frame.size.height);
        let mid = ch / 2.0;
        let line = |y: f64, h: f64| CGRect { origin: super::cf::CGPoint { x: 0.0, y }, size: super::cf::CGSize { width: cw, height: h } };
        msg!(content, c"addSubview:", label(TEXT_KO, 28.0, line(mid, 40.0)); Id => ());
        msg!(content, c"addSubview:", label(TEXT_EN, 18.0, line(mid - 36.0, 28.0)); Id => ());
        msg!(win, c"orderFrontRegardless" => ());
        Some(w)
    }
}

/// Covers the screens there are now, all of them or none. New covers are up before the old ones
/// go, so nothing shows in between.
fn cover_screens() {
    let (old, places) = (COVERS.take(), screens());
    let new = if old.iter().map(|c| c.0).eq(places.iter().copied()) {
        Vec::new()
    } else {
        places.into_iter().map(|p| Some((p, cover(p)?))).collect::<Option<Vec<_>>>().unwrap_or_default()
    };
    if new.is_empty() {
        // The same screens, or none for now: macOS may have moved the windows of one that went.
        for (place, w) in &old {
            unsafe {
                msg!(w.get(), c"setFrame:display:", *place; CGRect, 1i8; i8 => ());
                msg!(w.get(), c"orderFrontRegardless" => ());
            }
        }
        COVERS.set(old);
        return;
    }
    COVERS.set(new);
    let up = if old.is_empty() { 1 } else { 2 };
    take_down(old);
    EPOCH.fetch_add(up, Ordering::SeqCst);
}

fn take_down(covers: Vec<(CGRect, Obj)>) {
    for (_, w) in &covers {
        unsafe { msg!(w.get(), c"orderOut:", NIL; Id => ()) };
    }
}

fn uncover() {
    let covers = COVERS.take();
    if !covers.is_empty() {
        take_down(covers);
        EPOCH.fetch_add(1, Ordering::SeqCst);
    }
}

/// A display came, went or changed its size.
extern "C" fn screens_changed(_block: *const c_void, _notification: Id) {
    if !COVERS.with_borrow(Vec::is_empty) {
        cover_screens();
    }
}

/// Has macOS call `screens_changed` from now on.
fn watch_screens() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let center = msg!(objc::class(c"NSNotificationCenter"), c"defaultCenter" => Id);
        let block = Block::new((), screens_changed as *const c_void);
        msg!(center, c"addObserverForName:object:queue:usingBlock:",
            NSApplicationDidChangeScreenParametersNotification; Id, NIL; Id, NIL; Id, block.as_ptr(); *const c_void => Id);
        block.leak();
    });
}

pub struct Privacy {
    _tap: Tap,
}

impl Privacy {
    /// Whether this host can provide privacy mode at all: the input tap needs the program to be
    /// allowed to control the Mac.
    pub fn available() -> bool {
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        unsafe { AXIsProcessTrusted() }
    }

    /// Turns privacy mode on; dropping the returned value turns it off again.
    pub fn enable() -> Result<Privacy> {
        if ACTIVE.swap(true, Ordering::SeqCst) {
            bail!("the privacy screen is already on");
        }
        let tap = match Tap::start() {
            Ok(t) => t,
            Err(e) => {
                ACTIVE.store(false, Ordering::SeqCst);
                return Err(e);
            }
        };
        let on = Privacy { _tap: tap };
        app::main_sync(|| {
            watch_screens();
            cover_screens();
        });
        if EPOCH.load(Ordering::SeqCst).is_multiple_of(2) {
            bail!("no screen could be covered");
        }
        Ok(on)
    }
}

impl Drop for Privacy {
    fn drop(&mut self) {
        app::main_sync(uncover);
        ACTIVE.store(false, Ordering::SeqCst);
        log!("privacy screen: {} local input events blocked ({} seen)", BLOCKED.swap(0, Ordering::Relaxed), SEEN.swap(0, Ordering::Relaxed));
    }
}
