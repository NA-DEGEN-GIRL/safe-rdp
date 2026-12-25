//! Screen capture through ScreenCaptureKit (macOS 12.3 on): one display streamed as BGRA at its
//! full pixel resolution, the pointer left out (viewers draw their own). Frames arrive on a
//! dispatch queue only when something changed and are copied into a page-locked buffer there.
//!
//! Areas are in pixels: a display's top-left corner is its position in points times its own
//! scale, its size the size of its current mode in pixels.

use super::cf::{self, CFArrayGetCount, CFArrayGetValueAtIndex, CFDictionaryGetValue, CFNumberGetValue, CFTypeRef, CGRect};
use super::mem::LockedBuf;
use super::objc::{self, Block, BlockLiteral, Class, Id, NIL, Obj, Sel};
use crate::msg;
use crate::proto::Cursor;
pub use crate::screen::{Area, MonitorSel};
use crate::util::{Error, Result};
use crate::{bail, log};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, PoisonError, mpsc};
use std::time::{Duration, Instant};

pub type DisplayId = u32;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(max: u32, displays: *mut DisplayId, count: *mut u32) -> i32;
    fn CGMainDisplayID() -> DisplayId;
    fn CGDisplayBounds(d: DisplayId) -> CGRect;
    fn CGDisplayCopyDisplayMode(d: DisplayId) -> *const c_void;
    fn CGDisplayModeGetPixelWidth(m: *const c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(m: *const c_void) -> usize;
    fn CGDisplayModeRelease(m: *const c_void);
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    static kCGColorSpaceSRGB: CFTypeRef;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetImageBuffer(sb: *const c_void) -> *const c_void;
    fn CMSampleBufferGetSampleAttachmentsArray(sb: *const c_void, create: u8) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferLockBaseAddress(pb: *const c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: *const c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: *const c_void) -> *const u8;
    fn CVPixelBufferGetBytesPerRow(pb: *const c_void) -> usize;
    fn CVPixelBufferGetWidth(pb: *const c_void) -> usize;
    fn CVPixelBufferGetHeight(pb: *const c_void) -> usize;
}

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {
    static SCStreamFrameInfoStatus: CFTypeRef;
}

const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
/// 'BGRA'
const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
const SC_STREAM_OUTPUT_TYPE_SCREEN: isize = 0;
const SC_FRAME_STATUS_COMPLETE: i64 = 0;
/// How long to wait for ScreenCaptureKit's answers.
const ANSWER: Duration = Duration::from_secs(5);

/// `CMTime`, passed by value.
#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

/// One display: its id, bounds in points and pixel area.
#[derive(Clone, Copy, Debug)]
pub struct Display {
    pub id: DisplayId,
    pub bounds: CGRect,
    pub area: Area,
}

impl Display {
    /// Pixels per point.
    pub fn scale(&self) -> f64 {
        if self.bounds.size.width > 0.0 { self.area.width as f64 / self.bounds.size.width } else { 1.0 }
    }
}

/// The active displays, the main one first, then left to right.
pub fn displays() -> Vec<Display> {
    let mut ids = [0 as DisplayId; 32];
    let mut n = 0u32;
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) } != 0 {
        return Vec::new();
    }
    let main = unsafe { CGMainDisplayID() };
    let mut out: Vec<Display> = ids[..n as usize]
        .iter()
        .filter_map(|&id| {
            let bounds = unsafe { CGDisplayBounds(id) };
            let mode = unsafe { CGDisplayCopyDisplayMode(id) };
            if mode.is_null() {
                return None;
            }
            let (pw, ph) = unsafe { (CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode)) };
            unsafe { CGDisplayModeRelease(mode) };
            if pw == 0 || ph == 0 || bounds.size.width <= 0.0 {
                return None;
            }
            let scale = pw as f64 / bounds.size.width;
            let area = Area {
                left: (bounds.origin.x * scale).round() as i32,
                top: (bounds.origin.y * scale).round() as i32,
                width: pw as i32,
                height: ph as i32,
            };
            Some(Display { id, bounds, area })
        })
        .collect();
    out.sort_by_key(|d| (d.id != main, d.area.left, d.area.top));
    out
}

/// The display showing `area` (as `displays` gives it).
pub fn display_for(area: Area) -> Option<Display> {
    displays().into_iter().find(|d| d.area == area)
}

/// Monitors with the primary first, then left-to-right.
pub fn monitors() -> Vec<Area> {
    displays().iter().map(|d| d.area).collect()
}

/// ScreenCaptureKit streams one display at a time: all of them only when there is one.
pub fn resolve(sel: MonitorSel) -> Option<Area> {
    let d = displays();
    match sel {
        MonitorSel::Primary => d.first().map(|d| d.area),
        MonitorSel::Index(i) => d.get(i).map(|d| d.area),
        MonitorSel::All => (d.len() == 1).then(|| d[0].area),
    }
}

/// Whether this program may record the screen; `ask` shows the system's prompt (once per
/// program) on the Mac's screen if not.
pub fn screen_recording_allowed(ask: bool) -> bool {
    unsafe { CGPreflightScreenCaptureAccess() || (ask && CGRequestScreenCaptureAccess()) }
}

/// The newest frame, filled on ScreenCaptureKit's queue.
struct Latest {
    pixels: LockedBuf,
    seq: u64,
}

struct Shared {
    width: usize,
    height: usize,
    latest: Mutex<Latest>,
    fresh: Condvar,
    stopped: AtomicBool,
    error: Mutex<Option<String>>,
}

/// The class whose instances receive frames and the stream's end.
fn sink_class() -> Class {
    static ONCE: Once = Once::new();
    static mut CLASS: usize = 0;
    ONCE.call_once(|| unsafe {
        let cls = objc::objc_allocateClassPair(objc::class(c"NSObject"), c"SafeRdpFrameSink".as_ptr(), 0);
        assert!(!cls.is_null(), "SafeRdpFrameSink exists already");
        objc::class_addIvar(cls, c"shared".as_ptr(), size_of::<usize>(), 3, c"^v".as_ptr());
        objc::class_addMethod(
            cls,
            objc::sel(c"stream:didOutputSampleBuffer:ofType:"),
            on_sample as *const c_void,
            c"v@:@^{opaqueCMSampleBuffer=}q".as_ptr(),
        );
        objc::class_addMethod(cls, objc::sel(c"stream:didStopWithError:"), on_stop as *const c_void, c"v@:@@".as_ptr());
        objc::class_addMethod(cls, objc::sel(c"dealloc"), sink_dealloc as *const c_void, c"v@:".as_ptr());
        for p in [c"SCStreamOutput", c"SCStreamDelegate"] {
            let proto = objc::objc_getProtocol(p.as_ptr());
            if !proto.is_null() {
                objc::class_addProtocol(cls, proto);
            }
        }
        objc::objc_registerClassPair(cls);
        CLASS = cls as usize;
    });
    unsafe { CLASS as Class }
}

/// Where a sink keeps its `Arc<Shared>` (as a raw pointer).
fn shared_slot(this: Id) -> *mut *const Shared {
    unsafe {
        let ivar = objc::class_getInstanceVariable(objc::object_getClass(this), c"shared".as_ptr());
        this.cast::<u8>().offset(objc::ivar_getOffset(ivar)).cast()
    }
}

fn shared_of<'a>(this: Id) -> Option<&'a Shared> {
    let p = unsafe { *shared_slot(this) };
    (!p.is_null()).then(|| unsafe { &*p })
}

extern "C" fn on_sample(this: Id, _cmd: Sel, _stream: Id, sample: *const c_void, kind: isize) {
    if kind != SC_STREAM_OUTPUT_TYPE_SCREEN || sample.is_null() {
        return;
    }
    let Some(shared) = shared_of(this) else { return };
    unsafe {
        // Frames that only say nothing changed (idle, blank, suspended) carry no new pixels.
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
        if !attachments.is_null() && CFArrayGetCount(attachments) > 0 {
            let info = CFArrayGetValueAtIndex(attachments, 0);
            let status = CFDictionaryGetValue(info, SCStreamFrameInfoStatus);
            let mut value: i64 = -1;
            if status.is_null() || CFNumberGetValue(status, cf::K_CF_NUMBER_SINT64, (&raw mut value).cast()) == 0 || value != SC_FRAME_STATUS_COMPLETE {
                return;
            }
        }
        let pb = CMSampleBufferGetImageBuffer(sample);
        if pb.is_null() || CVPixelBufferLockBaseAddress(pb, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
            return;
        }
        let base = CVPixelBufferGetBaseAddress(pb);
        let stride = CVPixelBufferGetBytesPerRow(pb);
        let (w, h) = (CVPixelBufferGetWidth(pb).min(shared.width), CVPixelBufferGetHeight(pb).min(shared.height));
        if !base.is_null() && stride >= w * 4 {
            let mut latest = shared.latest.lock().unwrap_or_else(PoisonError::into_inner);
            let row = shared.width * 4;
            let dst = latest.pixels.as_mut_slice();
            for y in 0..h {
                let src = std::slice::from_raw_parts(base.add(y * stride), w * 4);
                dst[y * row..y * row + w * 4].copy_from_slice(src);
            }
            latest.seq += 1;
            drop(latest);
            shared.fresh.notify_all();
        }
        CVPixelBufferUnlockBaseAddress(pb, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }
}

extern "C" fn on_stop(this: Id, _cmd: Sel, _stream: Id, error: Id) {
    let Some(shared) = shared_of(this) else { return };
    *shared.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(unsafe { objc::ns_error(error) });
    shared.stopped.store(true, Ordering::SeqCst);
    shared.fresh.notify_all();
}

/// The sink goes once the stream and its queue let go of it: its `Arc<Shared>` with it.
extern "C" fn sink_dealloc(this: Id, _cmd: Sel) {
    unsafe {
        let slot = shared_slot(this);
        let p = std::ptr::replace(slot, std::ptr::null());
        if !p.is_null() {
            drop(Arc::from_raw(p));
        }
        #[repr(C)]
        struct Super {
            receiver: Id,
            class: Class,
        }
        let sup = Super { receiver: this, class: objc::class(c"NSObject") };
        let f: unsafe extern "C" fn(*const Super, Sel) = std::mem::transmute(objc::objc_msgSendSuper as *const ());
        f(&sup, objc::sel(c"dealloc"));
    }
}

/// What a completion handler hands back: an object (retained) or an error text.
type Answer = std::result::Result<Option<Obj>, String>;

extern "C" fn answer_object(block: *mut BlockLiteral<mpsc::Sender<Answer>>, object: Id, error: Id) {
    let r = if object.is_null() { Err(unsafe { objc::ns_error(error) }) } else { Ok(Obj::retain(object)) };
    let _ = unsafe { &(*block).ctx }.send(r);
}

extern "C" fn answer_error(block: *mut BlockLiteral<mpsc::Sender<Answer>>, error: Id) {
    let r = if error.is_null() { Ok(None) } else { Err(unsafe { objc::ns_error(error) }) };
    let _ = unsafe { &(*block).ctx }.send(r);
}

/// Calls `start` with a completion handler and waits for its answer.
pub(super) fn ask(what: &str, object: bool, start: impl FnOnce(*const c_void)) -> Result<Option<Obj>> {
    let (tx, rx) = mpsc::channel::<Answer>();
    let invoke = if object { answer_object as *const c_void } else { answer_error as *const c_void };
    let block = Block::new(tx, invoke);
    start(block.as_ptr());
    let r = rx.recv_timeout(ANSWER);
    // The framework releases the handler after calling it, maybe after the answer arrived here;
    // one that never answered may still be called.
    block.leak();
    match r {
        Ok(Ok(o)) => Ok(o),
        Ok(Err(e)) => Err(Error::msg(format!("{what}: {e}"))),
        Err(_) => Err(Error::msg(format!("{what}: no answer from ScreenCaptureKit"))),
    }
}

/// What ScreenCaptureKit may capture now.
pub(super) fn shareable_content() -> Result<Obj> {
    ask("listing displays", true, |handler| unsafe {
        msg!(objc::class(c"SCShareableContent"), c"getShareableContentExcludingDesktopWindows:onScreenWindowsOnly:completionHandler:",
            0i8; i8, 1i8; i8, handler; *const c_void => ())
    })?
    .ok_or_else(|| Error::msg("no shareable content"))
}

/// The SCDisplay for display `id` (borrowed from `content`).
pub(super) fn sc_display(content: &Obj, id: DisplayId) -> Result<Id> {
    unsafe {
        let list = msg!(content.get(), c"displays" => Id);
        let n = msg!(list, c"count" => usize);
        (0..n).map(|i| msg!(list, c"objectAtIndex:", i; usize => Id)).find(|&d| msg!(d, c"displayID" => u32) == id)
    }
    .ok_or_else(|| Error::msg("ScreenCaptureKit does not offer this display"))
}

/// This process as ScreenCaptureKit lists it, to leave its own windows (the privacy screen) out.
pub(super) fn this_app(content: &Obj) -> Option<Id> {
    let pid = std::process::id() as i32;
    unsafe {
        let list = msg!(content.get(), c"applications" => Id);
        let n = msg!(list, c"count" => usize);
        (0..n).map(|i| msg!(list, c"objectAtIndex:", i; usize => Id)).find(|&a| msg!(a, c"processID" => i32) == pid)
    }
}

/// Screen source for one display.
pub struct Capturer {
    area: Area,
    shared: Arc<Shared>,
    stream: Obj,
    _sink: Obj,
    queue: *mut c_void,
    seq: u64,
    out: LockedBuf,
    /// `privacy::EPOCH` when the capture began: its filter knew of the covers then or not.
    epoch: u64,
}

unsafe impl Send for Capturer {}

impl Capturer {
    pub fn open(_sel: MonitorSel, area: Area) -> Result<Capturer> {
        if area.width <= 0 || area.height <= 0 || area.width > 0x7fff || area.height > 0x7fff {
            bail!("invalid capture area {}x{}", area.width, area.height);
        }
        let display = display_for(area).ok_or("the display is gone")?;
        let epoch = super::privacy::EPOCH.load(Ordering::SeqCst);
        if !screen_recording_allowed(false) {
            bail!("screen recording is not allowed for this program: allow it in System Settings > Privacy & Security > Screen & System Audio Recording, then restart it");
        }
        let _pool = objc::Pool::new();
        let content = shareable_content()?;
        let sc_display = sc_display(&content, display.id)?;

        let (w, h) = (area.width as usize, area.height as usize);
        let shared = Arc::new(Shared {
            width: w,
            height: h,
            latest: Mutex::new(Latest { pixels: LockedBuf::new(w * h * 4), seq: 0 }),
            fresh: Condvar::new(),
            stopped: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        unsafe {
            let empty = msg!(objc::class(c"NSArray"), c"array" => Id);
            let filter = msg!(objc::class(c"SCContentFilter"), c"alloc" => Id);
            // This program's own windows (the privacy screen's covers) are never in the picture.
            let ours = match this_app(&content) {
                Some(app) => msg!(objc::class(c"NSArray"), c"arrayWithObject:", app; Id => Id),
                None => empty,
            };
            let filter = Obj::own(msg!(filter, c"initWithDisplay:excludingApplications:exceptingWindows:", sc_display; Id, ours; Id, empty; Id => Id))
                .ok_or("SCContentFilter")?;
            let config = Obj::own(msg!(objc::class(c"SCStreamConfiguration"), c"new" => Id)).ok_or("SCStreamConfiguration")?;
            let c = config.get();
            msg!(c, c"setWidth:", w; usize => ());
            msg!(c, c"setHeight:", h; usize => ());
            msg!(c, c"setPixelFormat:", K_CV_PIXEL_FORMAT_32BGRA; u32 => ());
            msg!(c, c"setShowsCursor:", 0i8; i8 => ());
            msg!(c, c"setQueueDepth:", 4isize; isize => ());
            msg!(c, c"setMinimumFrameInterval:", CMTime { value: 1, timescale: 60, flags: 1, epoch: 0 }; CMTime => ());
            msg!(c, c"setColorSpaceName:", kCGColorSpaceSRGB; CFTypeRef => ());

            let sink = Obj::own(msg!(sink_class(), c"new" => Id)).ok_or("frame sink")?;
            *shared_slot(sink.get()) = Arc::into_raw(shared.clone());
            let stream = msg!(objc::class(c"SCStream"), c"alloc" => Id);
            let stream = Obj::own(msg!(stream, c"initWithFilter:configuration:delegate:", filter.get(); Id, c; Id, sink.get(); Id => Id)).ok_or("SCStream")?;
            let queue = objc::dispatch_queue_create(c"safe-rdp.capture".as_ptr(), std::ptr::null());
            let mut err: Id = NIL;
            let added = msg!(stream.get(), c"addStreamOutput:type:sampleHandlerQueue:error:",
                sink.get(); Id, SC_STREAM_OUTPUT_TYPE_SCREEN; isize, queue; *mut c_void, &mut err; *mut Id => i8);
            if added == 0 {
                objc::dispatch_release(queue);
                bail!("adding the stream output: {}", objc::ns_error(err));
            }
            let mut cap = Capturer { area, shared, stream, _sink: sink, queue, seq: 0, out: LockedBuf::new(w * h * 4), epoch };
            ask("starting the capture", false, |handler| msg!(cap.stream.get(), c"startCaptureWithCompletionHandler:", handler; *const c_void => ()))?;
            // The first frame, so that the first `pixels` show the screen.
            cap.next_frame(1000)?;
            Ok(cap)
        }
    }

    /// ScreenCaptureKit is already the best there is.
    pub fn try_upgrade(&mut self, _sel: MonitorSel) -> bool {
        false
    }

    pub fn backend(&self) -> &'static str {
        "ScreenCaptureKit"
    }

    pub fn area(&self) -> Area {
        self.area
    }

    /// Frames come only when the screen changes.
    pub fn waits_for_changes(&self) -> bool {
        true
    }

    /// Waits up to `timeout_ms` for a new frame; true if `pixels()` changed.
    pub fn next_frame(&mut self, timeout_ms: u32) -> Result<bool> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        // The privacy screen's covers came or went: a new capture leaves them out.
        if super::privacy::EPOCH.load(Ordering::SeqCst) != self.epoch {
            bail!("the privacy screen changed");
        }
        let mut latest = self.shared.latest.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if self.shared.stopped.load(Ordering::SeqCst) {
                let e = self.shared.error.lock().unwrap_or_else(PoisonError::into_inner).clone();
                bail!("the screen capture stopped: {}", e.unwrap_or_default());
            }
            if latest.seq != self.seq {
                self.seq = latest.seq;
                self.out.as_mut_slice().copy_from_slice(latest.pixels.as_slice());
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            latest = self.shared.fresh.wait_timeout(latest, deadline - now).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Where `pixels()` changed since the last call; None: anywhere.
    pub fn changes(&mut self) -> Option<Vec<crate::codec::Rect>> {
        None
    }

    /// The most recent image: BGRA, top-down, `width*height*4` bytes.
    pub fn pixels(&self) -> &[u8] {
        self.out.as_slice()
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        let _pool = objc::Pool::new();
        let stream = self.stream.get();
        if let Err(e) = ask("stopping the capture", false, |handler| unsafe {
            msg!(stream, c"stopCaptureWithCompletionHandler:", handler; *const c_void => ())
        }) && !self.shared.stopped.load(Ordering::SeqCst)
        {
            log!("{e}");
        }
        // The queue stays until the stream (released after this) has let go of it.
        unsafe { objc::dispatch_release(self.queue) };
    }
}

/// Follows the shape of the system's pointer: the current cursor is told apart from the standard
/// ones by its size, hot spot and number of representations, and by its picture where those
/// agree. Polled; nothing tells a program when another one changes the cursor.
pub struct CursorTracker {
    current: Arc<std::sync::atomic::AtomicU8>,
    stop: Arc<AtomicBool>,
}

/// How often the cursor is looked at.
const CURSOR_POLL: Duration = Duration::from_millis(80);

/// What a cursor looks like, cheaply: size and hot spot (points, rounded), representations.
type CursorKey = (i32, i32, i32, i32, usize);

fn cursor_key(c: Id) -> CursorKey {
    unsafe {
        let image = msg!(c, c"image" => Id);
        let size = msg!(image, c"size" => super::cf::CGSize);
        let hot = msg!(c, c"hotSpot" => super::cf::CGPoint);
        let reps = msg!(msg!(image, c"representations" => Id), c"count" => usize);
        (size.width.round() as i32, size.height.round() as i32, hot.x.round() as i32, hot.y.round() as i32, reps)
    }
}

/// The standard cursors that mean something to viewers, with what they mean.
fn standard_cursors() -> Vec<(Obj, CursorKey, Cursor)> {
    let mut out = Vec::new();
    let mut add = |c: Id, shape: Cursor| {
        if let Some(o) = Obj::retain(c) {
            let k = cursor_key(o.get());
            if k.0 > 0 {
                out.push((o, k, shape));
            }
        }
    };
    unsafe {
        let cls = objc::class(c"NSCursor");
        let named: [(&std::ffi::CStr, Cursor); 15] = [
            (c"arrowCursor", Cursor::Arrow),
            (c"IBeamCursor", Cursor::IBeam),
            (c"IBeamCursorForVerticalLayout", Cursor::IBeam),
            (c"pointingHandCursor", Cursor::Hand),
            (c"openHandCursor", Cursor::Hand),
            (c"closedHandCursor", Cursor::SizeAll),
            (c"crosshairCursor", Cursor::Cross),
            (c"operationNotAllowedCursor", Cursor::No),
            (c"resizeLeftRightCursor", Cursor::SizeWe),
            (c"resizeLeftCursor", Cursor::SizeWe),
            (c"resizeRightCursor", Cursor::SizeWe),
            (c"resizeUpDownCursor", Cursor::SizeNs),
            (c"resizeUpCursor", Cursor::SizeNs),
            (c"resizeDownCursor", Cursor::SizeNs),
            (c"dragCopyCursor", Cursor::Arrow),
        ];
        for (sel, shape) in named {
            if msg!(cls, c"respondsToSelector:", objc::sel(sel); Sel => i8) != 0 {
                add(msg!(cls, sel => Id), shape);
            }
        }
        // macOS 15: window edges and corners. Positions top 1, left 2, bottom 4, right 8;
        // both directions 3.
        if msg!(cls, c"respondsToSelector:", objc::sel(c"frameResizeCursorFromPosition:inDirections:"); Sel => i8) != 0 {
            for (position, shape) in [(3usize, Cursor::SizeNwse), (12, Cursor::SizeNwse), (9, Cursor::SizeNesw), (6, Cursor::SizeNesw), (2, Cursor::SizeWe), (1, Cursor::SizeNs)] {
                add(msg!(cls, c"frameResizeCursorFromPosition:inDirections:", position; usize, 3usize; usize => Id), shape);
            }
        }
        for (sel, shape) in [(c"columnResizeCursor", Cursor::SizeWe), (c"rowResizeCursor", Cursor::SizeNs)] {
            if msg!(cls, c"respondsToSelector:", objc::sel(sel); Sel => i8) != 0 {
                add(msg!(cls, sel => Id), shape);
            }
        }
    }
    out
}

fn tiff(c: Id) -> Option<Obj> {
    unsafe { Obj::retain(msg!(msg!(c, c"image" => Id), c"TIFFRepresentation" => Id)) }
}

/// The meaning of the cursor showing now.
fn classify(standard: &[(Obj, CursorKey, Cursor)], tiffs: &mut [Option<Option<Obj>>]) -> Cursor {
    unsafe {
        let current = msg!(objc::class(c"NSCursor"), c"currentSystemCursor" => Id);
        if current.is_null() {
            return Cursor::Arrow;
        }
        let key = cursor_key(current);
        let same: Vec<usize> = (0..standard.len()).filter(|&i| standard[i].1 == key).collect();
        match same.as_slice() {
            [] => Cursor::Arrow,
            [i] => standard[*i].2,
            many => {
                // Their pictures decide, compared only when needed (they are large).
                let Some(mine) = tiff(current) else { return Cursor::Arrow };
                for &i in many {
                    let theirs = tiffs[i].get_or_insert_with(|| tiff(standard[i].0.get()));
                    if theirs.as_ref().is_some_and(|t| msg!(t.get(), c"isEqualToData:", mine.get(); Id => i8) != 0) {
                        return standard[i].2;
                    }
                }
                standard[many[0]].2
            }
        }
    }
}

impl CursorTracker {
    pub fn new() -> CursorTracker {
        let current = Arc::new(std::sync::atomic::AtomicU8::new(Cursor::Arrow as u8));
        let stop = Arc::new(AtomicBool::new(false));
        let (c, s) = (current.clone(), stop.clone());
        let spawned = std::thread::Builder::new().name("cursor".into()).spawn(move || {
            let standard = {
                let _pool = objc::Pool::new();
                // Cursor pictures come from the window server, which a process meets through
                // the application object.
                super::app::app();
                standard_cursors()
            };
            let mut tiffs: Vec<Option<Option<Obj>>> = (0..standard.len()).map(|_| None).collect();
            while !s.load(Ordering::SeqCst) {
                let shape = {
                    let _pool = objc::Pool::new();
                    classify(&standard, &mut tiffs)
                };
                c.store(shape as u8, Ordering::SeqCst);
                std::thread::sleep(CURSOR_POLL);
            }
        });
        if let Err(e) = spawned {
            log!("cursor shapes are not followed: {e}");
        }
        CursorTracker { current, stop }
    }

    pub fn current(&self) -> Cursor {
        let v = self.current.load(Ordering::SeqCst);
        Cursor::ALL.iter().copied().find(|c| *c as u8 == v).unwrap_or(Cursor::Arrow)
    }
}

impl Drop for CursorTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}
